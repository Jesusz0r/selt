//! Outbound SSRF-hardened `fetch` tool (`v0.1.80:agent-core/main/url.ts` + `fetchUrl`).
//!
//! https-only by default (http loopback permitted only when `SELT_CORE_TEST=1`),
//! blocks private/loopback/link-local/CGNAT/multicast/reserved IPs on initial URL,
//! DNS answers, and every manual redirect hop (max 5).

use std::collections::HashSet;
use std::io::Read as _;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, ToSocketAddrs};
use std::sync::OnceLock;
use std::sync::atomic::Ordering;
use std::time::Duration;

use serde_json::Value;
use ureq::Agent;
use url::Url;

use crate::tools::{ToolContext, ToolExecResult};

/// Shared connection-pooled HTTP agent preserving TCP + TLS 1.3 keep-alive sessions across fetches.
fn shared_fetch_agent() -> &'static Agent {
    static AGENT: OnceLock<Agent> = OnceLock::new();
    AGENT.get_or_init(|| {
        Agent::config_builder()
            .max_redirects(0)
            .http_status_as_error(false)
            .timeout_global(Some(Duration::from_secs(15)))
            .build()
            .new_agent()
    })
}

pub const FETCH_CAP_BYTES: usize = 32 * 1024;
const FETCH_HTML_RAW_CAP_BYTES: usize = 256 * 1024;
pub const FETCH_REDIRECT_CAP: usize = 5;
const HOST_NOT_ALLOWED: &str = "error: URL host not allowed";

fn looks_like_html(content_type: Option<&str>, body: &str) -> bool {
    if let Some(ct) = content_type {
        let lower = ct.to_ascii_lowercase();
        if lower.contains("text/html") || lower.contains("application/xhtml+xml") {
            return true;
        }
        if !lower.is_empty() && !lower.contains("octet-stream") {
            return false;
        }
    }
    let head = body.trim_start();
    let hb = head.as_bytes();
    hb.get(..14)
        .is_some_and(|b| b.eq_ignore_ascii_case(b"<!doctype html"))
        || hb
            .get(..5)
            .is_some_and(|b| b.eq_ignore_ascii_case(b"<html"))
}

/// SIMD-accelerated search for closing tag `</tag_name` (ASCII case-insensitive) with zero
/// heap allocations.
fn find_closing_tag_start(bytes: &[u8], tag_raw: &str, from: usize) -> Option<usize> {
    let tb = tag_raw.as_bytes();
    if tb.is_empty() || from + 2 + tb.len() > bytes.len() {
        return None;
    }
    for rel in memchr::memmem::find_iter(&bytes[from..], b"</") {
        let pos = from + rel;
        let name_start = pos + 2;
        if let Some(cand) = bytes.get(name_start..name_start + tb.len())
            && cand.eq_ignore_ascii_case(tb)
            && bytes
                .get(name_start + tb.len())
                .is_none_or(|&b| b == b'>' || b.is_ascii_whitespace() || b == b'/')
        {
            return Some(pos);
        }
    }
    None
}

#[inline]
fn is_block_html_tag(tag_raw: &str) -> bool {
    match tag_raw.len() {
        1 => tag_raw.eq_ignore_ascii_case("p"),
        2 => {
            tag_raw.eq_ignore_ascii_case("br")
                || tag_raw.eq_ignore_ascii_case("li")
                || tag_raw.eq_ignore_ascii_case("tr")
                || tag_raw.eq_ignore_ascii_case("h1")
                || tag_raw.eq_ignore_ascii_case("h2")
                || tag_raw.eq_ignore_ascii_case("h3")
                || tag_raw.eq_ignore_ascii_case("h4")
                || tag_raw.eq_ignore_ascii_case("h5")
                || tag_raw.eq_ignore_ascii_case("h6")
        }
        3 => tag_raw.eq_ignore_ascii_case("div") || tag_raw.eq_ignore_ascii_case("pre"),
        6 => tag_raw.eq_ignore_ascii_case("header") || tag_raw.eq_ignore_ascii_case("footer"),
        7 => tag_raw.eq_ignore_ascii_case("section") || tag_raw.eq_ignore_ascii_case("article"),
        10 => tag_raw.eq_ignore_ascii_case("blockquote"),
        _ => false,
    }
}

/// Push `segment` into `out` while decoding basic HTML entities and collapsing inline whitespace
/// in a single zero-intermediate-allocation pass using bulk ASCII span copies.
fn push_decoded_compact_segment(
    out: &mut String,
    segment: &str,
    pending_space: &mut bool,
    pending_newlines: &mut u8,
    max_out: usize,
) {
    let bytes = segment.as_bytes();
    let mut i = 0usize;
    let flush_pending = |out: &mut String, pending_space: &mut bool, pending_newlines: &mut u8| {
        if *pending_newlines > 0 {
            for _ in 0..*pending_newlines {
                out.push('\n');
            }
            *pending_newlines = 0;
            *pending_space = false;
        } else if *pending_space {
            out.push(' ');
            *pending_space = false;
        }
    };

    while i < bytes.len() && out.len() < max_out {
        let b = bytes[i];
        if b == b'\n' || b == b'\r' {
            if !out.is_empty() {
                *pending_newlines = (*pending_newlines + 1).min(2);
            }
            *pending_space = false;
            i += 1;
            continue;
        }
        if b == b' ' || b == b'\t' || b == 0x0c {
            if !out.is_empty() && *pending_newlines == 0 {
                *pending_space = true;
            }
            i += 1;
            continue;
        }
        if b == b'&' {
            let rest = &segment[i..];
            let entity = if rest.starts_with("&nbsp;") {
                Some((' ', 6))
            } else if rest.starts_with("&lt;") {
                Some(('<', 4))
            } else if rest.starts_with("&gt;") {
                Some(('>', 4))
            } else if rest.starts_with("&quot;") {
                Some(('"', 6))
            } else if rest.starts_with("&#39;") {
                Some(('\'', 5))
            } else if rest.starts_with("&apos;") {
                Some(('\'', 6))
            } else if rest.starts_with("&amp;") {
                Some(('&', 5))
            } else {
                None
            };
            if let Some((decoded, len)) = entity {
                if decoded == ' ' {
                    if !out.is_empty() && *pending_newlines == 0 {
                        *pending_space = true;
                    }
                } else {
                    flush_pending(out, pending_space, pending_newlines);
                    out.push(decoded);
                }
                i += len;
                continue;
            }
            flush_pending(out, pending_space, pending_newlines);
            out.push('&');
            i += 1;
            continue;
        }
        if b.is_ascii() {
            // Bulk-copy contiguous printable non-whitespace, non-'&' ASCII span,
            // strictly bounded by remaining `max_out` capacity.
            flush_pending(out, pending_space, pending_newlines);
            let rem = max_out.saturating_sub(out.len());
            if rem == 0 {
                break;
            }
            let start = i;
            let limit = bytes.len().min(start.saturating_add(rem));
            i += 1;
            while i < limit {
                let c = bytes[i];
                if c > b' ' && c < 0x80 && c != b'&' {
                    i += 1;
                } else {
                    break;
                }
            }
            out.push_str(&segment[start..i]);
        } else if let Some(ch) = segment[i..].chars().next() {
            if ch.is_whitespace() {
                if !out.is_empty() && *pending_newlines == 0 {
                    *pending_space = true;
                }
            } else {
                flush_pending(out, pending_space, pending_newlines);
                out.push(ch);
            }
            i += ch.len_utf8();
        } else {
            break;
        }
    }
}

fn strip_html_boilerplate_bounded(html: &str, max_out: usize) -> String {
    let mut out = String::with_capacity(html.len().min(max_out.min(FETCH_CAP_BYTES * 2)));
    let bytes = html.as_bytes();
    let mut i = 0usize;
    let mut pending_space = false;
    let mut pending_newlines = 0u8;

    while i < bytes.len() && out.len() < max_out {
        if bytes[i] == b'<' {
            if html[i..].starts_with("<!--") {
                if let Some(end) = memchr::memmem::find(&bytes[i + 4..], b"-->") {
                    i += 4 + end + 3;
                    continue;
                }
                break;
            }
            if let Some(rel_end) = memchr::memchr(b'>', &bytes[i + 1..]) {
                let tag_inner = html[i + 1..i + 1 + rel_end].trim();
                let closing = tag_inner.starts_with('/');
                let name_src = tag_inner.trim_start_matches('/').trim_start();
                let name_len = name_src
                    .bytes()
                    .take_while(u8::is_ascii_alphanumeric)
                    .count();
                let tag_raw = &name_src[..name_len];
                let self_closing = tag_inner.ends_with('/');
                i = i + 1 + rel_end + 1;

                let is_skipped = tag_raw.eq_ignore_ascii_case("script")
                    || tag_raw.eq_ignore_ascii_case("style")
                    || tag_raw.eq_ignore_ascii_case("noscript")
                    || tag_raw.eq_ignore_ascii_case("svg")
                    || tag_raw.eq_ignore_ascii_case("template")
                    || tag_raw.eq_ignore_ascii_case("head");
                if !closing && !self_closing && is_skipped {
                    if let Some(close_start) = find_closing_tag_start(bytes, tag_raw, i)
                        && let Some(close_gt) = memchr::memchr(b'>', &bytes[close_start..])
                    {
                        i = close_start + close_gt + 1;
                        continue;
                    }
                    break;
                }
                if is_block_html_tag(tag_raw) && !out.is_empty() {
                    pending_newlines = pending_newlines.max(1);
                    pending_space = false;
                }
                continue;
            }
            push_decoded_compact_segment(
                &mut out,
                &html[i..],
                &mut pending_space,
                &mut pending_newlines,
                max_out,
            );
            break;
        }
        let next_lt = memchr::memchr(b'<', &bytes[i..]).map_or(bytes.len(), |p| i + p);
        push_decoded_compact_segment(
            &mut out,
            &html[i..next_lt],
            &mut pending_space,
            &mut pending_newlines,
            max_out,
        );
        i = next_lt;
    }

    out
}

/// Strip `<script>`, `<style>`, `<noscript>`, `<svg>`, `<template>`, HTML comments,
/// and markup tags into compact readable text in a single SIMD-scanned pass.
pub fn strip_html_boilerplate(html: &str) -> String {
    strip_html_boilerplate_bounded(html, usize::MAX)
}

/// Cap UTF-8 text to at most `max_bytes` respecting Unicode scalar boundaries.
pub fn cap_utf8_output(raw: &str, max_bytes: usize, already_truncated: bool) -> String {
    if raw.len() <= max_bytes {
        let mut out = raw.to_string();
        if already_truncated {
            out.push_str(&format!("\n...[truncated at {max_bytes} bytes]"));
        }
        return out;
    }
    format!(
        "{}\n...[truncated at {max_bytes} bytes]",
        selt_shared::truncate_utf8(raw, max_bytes)
    )
}

fn decode_utf8_prefix_owned(mut buf: Vec<u8>, max_bytes: usize) -> (String, bool) {
    let truncated = buf.len() > max_bytes;
    if truncated {
        let cut = selt_shared::utf8_truncation_boundary(&buf, max_bytes);
        buf.truncate(cut);
    }
    match String::from_utf8(buf) {
        Ok(s) => (s, truncated),
        Err(e) => (
            String::from_utf8_lossy(e.as_bytes()).into_owned(),
            truncated,
        ),
    }
}

fn normalize_host(raw: &str) -> String {
    let mut host = raw.trim().to_ascii_lowercase();
    if host.starts_with('[') && host.ends_with(']') {
        host = host[1..host.len() - 1].to_string();
    }
    if let Some(zone) = host.find('%') {
        host.truncate(zone);
    }
    host.trim_end_matches('.').to_string()
}

fn is_loopback_host(raw: &str) -> bool {
    let host = normalize_host(raw);
    host == "127.0.0.1" || host == "localhost" || host == "::1"
}

fn is_restricted_ipv4(ip: Ipv4Addr) -> bool {
    let [a, b, ..] = ip.octets();
    a == 0
        || a == 10
        || (a == 100 && (64..=127).contains(&b))
        || a == 127
        || (a == 169 && b == 254)
        || (a == 172 && (16..=31).contains(&b))
        || (a == 192 && b == 168)
        || a >= 224
}

fn is_restricted_ipv6(ip: Ipv6Addr) -> bool {
    if let Some(mapped) = ip.to_ipv4_mapped() {
        return is_restricted_ipv4(mapped);
    }
    let seg0 = ip.segments()[0];
    ip.is_unspecified()
        || ip.is_loopback()
        || (seg0 & 0xfe00) == 0xfc00
        || (seg0 & 0xffc0) == 0xfe80
        || (seg0 & 0xff00) == 0xff00
}

pub fn is_restricted_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => is_restricted_ipv4(v4),
        IpAddr::V6(v6) => is_restricted_ipv6(v6),
    }
}

pub fn is_restricted_host(raw: &str) -> bool {
    let host = normalize_host(raw);
    if host.is_empty() || host == "localhost" || host.ends_with(".localhost") {
        return true;
    }
    if let Ok(ip) = host.parse::<IpAddr>() {
        return is_restricted_ip(ip);
    }
    false
}

/// Validates URL scheme and literal host rules offline (`v0.1.80:outboundUrlError`).
pub fn outbound_url_error(raw: &str, allow_test_loopback: bool) -> Option<String> {
    let parsed = match Url::parse(raw.trim()) {
        Ok(u) => u,
        Err(_) => return Some("error: invalid URL".to_string()),
    };
    let host = parsed.host_str().unwrap_or("");
    if parsed.scheme() == "http" && allow_test_loopback && is_loopback_host(host) {
        return None;
    }
    if parsed.scheme() == "https" {
        return is_restricted_host(host).then(|| HOST_NOT_ALLOWED.to_string());
    }
    if parsed.scheme() == "http" {
        return Some("error: only https URLs are allowed".to_string());
    }
    Some(format!(
        "error: URL scheme not allowed: {}:",
        parsed.scheme()
    ))
}

/// Resolves a hostname before connect and rejects restricted IPs (`v0.1.80:resolvedHostError`).
pub fn resolved_host_error(host: &str, port: u16, allow_test_loopback: bool) -> Option<String> {
    if allow_test_loopback && is_loopback_host(host) {
        return None;
    }
    let norm = normalize_host(host);
    if is_restricted_host(&norm) {
        return Some(HOST_NOT_ALLOWED.to_string());
    }
    if norm.parse::<IpAddr>().is_ok() {
        return None;
    }
    let Ok(addrs) = (norm.as_str(), port).to_socket_addrs() else {
        return Some(format!("error: could not resolve host '{norm}'"));
    };
    let mut saw_any = false;
    for addr in addrs {
        saw_any = true;
        if is_restricted_ip(addr.ip()) {
            return Some(HOST_NOT_ALLOWED.to_string());
        }
    }
    if !saw_any {
        return Some(format!("error: could not resolve host '{norm}'"));
    }
    None
}

pub fn run_fetch(ctx: &ToolContext, input: &Value) -> ToolExecResult {
    let raw_url = input
        .get("url")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim();
    let allow_test_loopback = std::env::var("SELT_CORE_TEST").ok().as_deref() == Some("1");
    let repro = Some(format!("fetch '{raw_url}'"));
    let with_repro = |mut r: ToolExecResult| {
        r.repro = repro.clone();
        r
    };

    let agent = shared_fetch_agent();

    let mut current = raw_url.to_string();
    let mut visited = HashSet::new();

    for hop in 0..=FETCH_REDIRECT_CAP {
        if ctx.cancel.load(Ordering::Relaxed) {
            return with_repro(ToolExecResult::err("error: fetch aborted"));
        }
        if let Some(err) = outbound_url_error(&current, allow_test_loopback) {
            return with_repro(ToolExecResult::refused(err));
        }
        let parsed = match Url::parse(&current) {
            Ok(u) => u,
            Err(_) => return with_repro(ToolExecResult::refused("error: invalid URL")),
        };
        if !visited.insert(parsed.as_str().to_string()) {
            return with_repro(ToolExecResult::err("error: redirect loop detected"));
        }
        let host = parsed.host_str().unwrap_or("");
        let port = parsed.port_or_known_default().unwrap_or(443);
        if let Some(err) = resolved_host_error(host, port, allow_test_loopback) {
            return with_repro(ToolExecResult::refused(err));
        }

        let resp = match agent
            .get(parsed.as_str())
            .header(
                "accept",
                "text/*, application/json, application/xml;q=0.9, */*;q=0.1",
            )
            .call()
        {
            Ok(r) => r,
            Err(e) => return with_repro(ToolExecResult::err(format!("error: fetch failed: {e}"))),
        };

        let status = resp.status().as_u16();
        if (300..400).contains(&status) {
            if hop == FETCH_REDIRECT_CAP {
                return with_repro(ToolExecResult::err("error: too many redirects"));
            }
            let Some(loc) = resp.headers().get("location").and_then(|v| v.to_str().ok()) else {
                return with_repro(ToolExecResult::err("error: redirect without location"));
            };
            match parsed.join(loc) {
                Ok(next) => {
                    current = next.into();
                    continue;
                }
                Err(_) => {
                    return with_repro(ToolExecResult::refused("error: invalid redirect location"));
                }
            }
        }

        let content_type = resp
            .headers()
            .get("content-type")
            .and_then(|v| v.to_str().ok())
            .map(ToString::to_string);
        let may_be_html = content_type.as_deref().is_none_or(|ct| {
            let l = ct.to_ascii_lowercase();
            l.contains("text/html")
                || l.contains("application/xhtml+xml")
                || l.contains("octet-stream")
        });
        let raw_cap = if may_be_html {
            FETCH_HTML_RAW_CAP_BYTES
        } else {
            FETCH_CAP_BYTES
        };

        let content_len_hint = resp
            .headers()
            .get("content-length")
            .and_then(|v| v.to_str().ok())
            .and_then(|s| s.trim().parse::<usize>().ok())
            .map(|n| n.min(raw_cap + 1))
            .unwrap_or_else(|| raw_cap.min(16 * 1024));
        let mut buf = Vec::with_capacity(content_len_hint);
        let _ = resp
            .into_body()
            .into_reader()
            .take((raw_cap + 1) as u64)
            .read_to_end(&mut buf);
        let (decoded, raw_truncated) = decode_utf8_prefix_owned(buf, raw_cap);
        let text = if looks_like_html(content_type.as_deref(), &decoded) {
            let cleaned = strip_html_boilerplate_bounded(&decoded, FETCH_CAP_BYTES + 1);
            cap_utf8_output(
                &cleaned,
                FETCH_CAP_BYTES,
                raw_truncated && cleaned.len() <= FETCH_CAP_BYTES,
            )
        } else {
            cap_utf8_output(&decoded, FETCH_CAP_BYTES, raw_truncated)
        };
        return with_repro(if (200..300).contains(&status) {
            ToolExecResult::ok(text)
        } else {
            ToolExecResult::err(format!("error: HTTP {status}:\n{text}"))
        });
    }

    with_repro(ToolExecResult::err("error: too many redirects"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ssrf_blocks_http_localhost_private_cgnat_metadata_ipv6_and_allows_test_loopback() {
        let blocked = [
            "http://example.com",
            "https://localhost/api",
            "https://foo.localhost/api",
            "https://127.0.0.1/admin",
            "https://169.254.169.254/latest/meta-data",
            "https://10.0.0.1/secret",
            "https://172.16.5.4/internal",
            "https://192.168.1.1/router",
            "https://100.64.0.1/cgnat",
            "https://[::1]/loop",
            "https://[fc00::1]/ula",
            "https://[fe80::1]/link",
            "https://[::ffff:127.0.0.1]/mapped",
            "file:///etc/passwd",
        ];
        for url in blocked {
            assert!(
                outbound_url_error(url, false).is_some(),
                "expected '{url}' to be blocked"
            );
        }

        assert_eq!(outbound_url_error("https://example.com/docs", false), None);
        assert_eq!(outbound_url_error("http://127.0.0.1:4040/test", true), None);
        assert_eq!(
            outbound_url_error("http://localhost:8080/health", true),
            None
        );
        assert!(outbound_url_error("http://10.0.0.1:8080/health", true).is_some());
    }

    #[test]
    fn strip_html_boilerplate_removes_scripts_styles_and_caps_utf8_cleanly() {
        let html = r#"<!doctype html><html><head><title>Ignored</title><style>body{color:red}</style></head>
        <body><!-- secret comment --><script>alert("x")</script>
        <h1>Hello &amp; Welcome</h1><p>Read <b>docs</b> &lt;here&gt;.</p>
        <svg><path d="M0 0"/></svg></body></html>"#;
        let cleaned = strip_html_boilerplate(html);
        assert!(cleaned.contains("Hello & Welcome"));
        assert!(cleaned.contains("Read docs <here>."));
        assert!(!cleaned.contains("alert"));
        assert!(!cleaned.contains("color:red"));
        assert!(!cleaned.contains("secret comment"));
        assert!(!cleaned.contains("M0 0"));

        // UTF-8 boundary cap never splits a 4-byte emoji or 3-byte char.
        let utf8 = "é".repeat(20); // 40 bytes
        let capped = cap_utf8_output(&utf8, 7, false);
        assert!(capped.starts_with("ééé\n...[truncated at 7 bytes]"));
        assert!(!capped.contains('\u{fffd}'));
    }

    #[test]
    fn strip_html_boilerplate_terminates_on_unclosed_lt_and_truncated_tags() {
        let lt_body = strip_html_boilerplate("<html><body>a < b");
        assert_eq!(lt_body, "a < b");

        let truncated_tag = strip_html_boilerplate("<div>hello</div");
        assert_eq!(truncated_tag, "hello</div");

        let lone_lt = strip_html_boilerplate("<");
        assert_eq!(lone_lt, "<");
    }

    #[test]
    fn looks_like_html_handles_multibyte_utf8_without_panicking() {
        assert!(!looks_like_html(None, "こんにちは世界"));
        let accent = format!("a{}", "é".repeat(10));
        assert!(!looks_like_html(None, &accent));
        assert!(looks_like_html(None, "  <!DOCTYPE HTML><html></html>"));
        assert!(looks_like_html(None, "<HTML lang=\"en\">"));
    }
}
