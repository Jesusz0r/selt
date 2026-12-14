//! Outbound SSRF-hardened `fetch` tool (`v0.1.80:agent-core/main/url.ts` + `fetchUrl`).
//!
//! https-only by default (http loopback permitted only when `SELT_CORE_TEST=1`),
//! blocks private/loopback/link-local/CGNAT/multicast/reserved IPs on initial URL,
//! DNS answers, and every manual redirect hop (max 5).

use std::collections::HashSet;
use std::io::Read as _;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, ToSocketAddrs};
use std::sync::atomic::Ordering;
use std::time::Duration;

use serde_json::Value;
use ureq::Agent;
use url::Url;

use crate::tools::{ToolContext, ToolExecResult};

pub const FETCH_CAP_BYTES: usize = 32 * 1024;
pub const FETCH_REDIRECT_CAP: usize = 5;
const HOST_NOT_ALLOWED: &str = "error: URL host not allowed";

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

    let agent = Agent::config_builder()
        .max_redirects(0)
        .http_status_as_error(false)
        .timeout_global(Some(Duration::from_secs(15)))
        .build()
        .new_agent();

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

        let mut buf = Vec::new();
        let _ = resp
            .into_body()
            .into_reader()
            .take((FETCH_CAP_BYTES + 1) as u64)
            .read_to_end(&mut buf);
        let truncated = buf.len() > FETCH_CAP_BYTES;
        if truncated {
            buf.truncate(FETCH_CAP_BYTES);
        }
        let mut text = String::from_utf8_lossy(&buf).into_owned();
        if truncated {
            text.push_str(&format!("\n...[truncated at {FETCH_CAP_BYTES} bytes]"));
        }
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
}
