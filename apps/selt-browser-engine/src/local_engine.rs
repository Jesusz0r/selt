//! Offline localhost HTTP + HTML/DOM browser backend for the isolated sidecar.

use std::collections::HashMap;
use std::io::{Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::time::Duration;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use selt_shared::web_preview::{
    BrowserEngineCommand, BrowserEngineEvent, MAX_OPEN_PREVIEWS, PreviewDomAction,
    PreviewErrorSource, WebPreviewRect, WebPreviewViewport, format_preview_console_log_line,
    format_preview_error_line, format_preview_network_log_line, normalize_preview_url,
};

use selt_shared::web_preview::PreviewPointerPhase;

use crate::backend::BrowserBackend;
use crate::dom::{DomDocument, resolve_href};
use crate::raster::render_viewport;

const HTTP_TIMEOUT: Duration = Duration::from_secs(3);
const MAX_HTTP_BODY_BYTES: usize = 2 * 1024 * 1024;
const MAX_REDIRECTS: usize = 5;

struct PageState {
    project_id: String,
    viewport: WebPreviewViewport,
    persistent: bool,
    inspect: bool,
    scroll_y: i32,
    highlighted: Option<WebPreviewRect>,
    history: Vec<String>,
    history_index: Option<usize>,
    url: String,
    doc: DomDocument,
}

impl PageState {
    fn can_go_back(&self) -> bool {
        self.history_index.is_some_and(|idx| idx > 0)
    }

    fn can_go_forward(&self) -> bool {
        self.history_index
            .is_some_and(|idx| idx + 1 < self.history.len())
    }

    fn render_frame_event(&self, preview_id: &str) -> BrowserEngineEvent {
        let (width, height) = self.viewport.dimensions();
        let rgba = render_viewport(
            width,
            height,
            self.scroll_y,
            &self.url,
            &self.doc.title,
            &self.doc.elements,
            if self.inspect { self.highlighted } else { None },
        );
        BrowserEngineEvent::Frame {
            preview_id: preview_id.to_string(),
            width,
            height,
            rgba_b64: STANDARD.encode(rgba),
        }
    }
}

#[derive(Default)]
pub(crate) struct LocalHttpBackend {
    pages: HashMap<String, PageState>,
    // Isolated in-memory cookie jars keyed by `(project_id, origin)`.
    project_cookies: HashMap<(String, String), HashMap<String, String>>,
}

impl BrowserBackend for LocalHttpBackend {
    fn backend_name(&self) -> &'static str {
        "local-http"
    }

    fn handle(&mut self, cmd: BrowserEngineCommand) -> Vec<BrowserEngineEvent> {
        match cmd {
            BrowserEngineCommand::CreateSession {
                preview_id,
                project_id,
                viewport,
                persistent,
            } => {
                if !self.pages.contains_key(&preview_id) && self.pages.len() >= MAX_OPEN_PREVIEWS {
                    return vec![BrowserEngineEvent::Fault {
                        preview_id: Some(preview_id),
                        message: format!("Maximum of {MAX_OPEN_PREVIEWS} open previews reached"),
                    }];
                }
                self.pages.insert(
                    preview_id.clone(),
                    PageState {
                        project_id: project_id.clone(),
                        viewport,
                        persistent,
                        inspect: false,
                        scroll_y: 0,
                        highlighted: None,
                        history: Vec::new(),
                        history_index: None,
                        url: "about:blank".to_string(),
                        doc: DomDocument::empty("Web Preview"),
                    },
                );
                let frame = self.pages[&preview_id].render_frame_event(&preview_id);
                vec![
                    BrowserEngineEvent::SessionCreated {
                        preview_id,
                        project_id,
                    },
                    frame,
                ]
            }
            BrowserEngineCommand::CloseSession { preview_id } => {
                if let Some(removed) = self.pages.remove(&preview_id)
                    && !removed.persistent
                    && !self
                        .pages
                        .values()
                        .any(|p| p.project_id == removed.project_id)
                {
                    self.project_cookies
                        .retain(|(pid, _), _| pid != &removed.project_id);
                }
                vec![BrowserEngineEvent::SessionClosed { preview_id }]
            }
            BrowserEngineCommand::Navigate { preview_id, url } => {
                self.navigate_into(&preview_id, &url, true)
            }
            BrowserEngineCommand::Reload { preview_id } => {
                let Some(url) = self.pages.get(&preview_id).map(|p| p.url.clone()) else {
                    return missing_session(&preview_id);
                };
                if url == "about:blank" {
                    return Vec::new();
                }
                self.navigate_into(&preview_id, &url, false)
            }
            BrowserEngineCommand::Back { preview_id } => {
                let Some(page) = self.pages.get_mut(&preview_id) else {
                    return missing_session(&preview_id);
                };
                let Some(idx) = page.history_index else {
                    return Vec::new();
                };
                if idx == 0 {
                    return Vec::new();
                }
                let next_idx = idx - 1;
                page.history_index = Some(next_idx);
                let target = page.history[next_idx].clone();
                self.navigate_into(&preview_id, &target, false)
            }
            BrowserEngineCommand::Forward { preview_id } => {
                let Some(page) = self.pages.get_mut(&preview_id) else {
                    return missing_session(&preview_id);
                };
                let Some(idx) = page.history_index else {
                    return Vec::new();
                };
                if idx + 1 >= page.history.len() {
                    return Vec::new();
                }
                let next_idx = idx + 1;
                page.history_index = Some(next_idx);
                let target = page.history[next_idx].clone();
                self.navigate_into(&preview_id, &target, false)
            }
            BrowserEngineCommand::SetViewport {
                preview_id,
                viewport,
            } => {
                let Some(page) = self.pages.get_mut(&preview_id) else {
                    return missing_session(&preview_id);
                };
                page.viewport = viewport;
                let (vw, _) = viewport.dimensions();
                page.doc.relayout(vw);
                vec![page.render_frame_event(&preview_id)]
            }
            BrowserEngineCommand::Resize { .. } | BrowserEngineCommand::Hover { .. } => Vec::new(),
            BrowserEngineCommand::PointerClick { preview_id, x, y } => {
                let (picked, href, onclick, inspect) = {
                    let Some(page) = self.pages.get_mut(&preview_id) else {
                        return missing_session(&preview_id);
                    };
                    let (vw, vh) = page.viewport.dimensions();
                    let picked = page.doc.pick_at(&page.url, x, y, page.scroll_y, vw, vh);
                    let mut href = None;
                    let mut onclick = None;
                    if let Some(idx) = page.doc.resolve_selector(&picked.selector) {
                        href = page.doc.elements[idx].href.clone();
                        onclick = page.doc.elements[idx].onclick.clone();
                    }
                    if page.inspect {
                        page.highlighted = Some(picked.rect);
                    }
                    (picked, href, onclick, page.inspect)
                };

                if inspect {
                    let frame = self.pages[&preview_id].render_frame_event(&preview_id);
                    return vec![
                        BrowserEngineEvent::Picked {
                            preview_id,
                            element: picked,
                        },
                        frame,
                    ];
                }

                let mut events = Vec::new();
                if let Some(code) = onclick {
                    let action_outcome = self
                        .pages
                        .get(&preview_id)
                        .map(|_| {
                            let mut temp =
                                DomDocument::from_html(&format!("<script>{code}</script>"), 800);
                            std::mem::take(&mut temp.script_logs)
                        })
                        .unwrap_or_default();
                    for log in action_outcome {
                        let line = format_preview_console_log_line(&log.level, &log.message);
                        events.push(BrowserEngineEvent::ConsoleLog {
                            preview_id: preview_id.clone(),
                            level: log.level,
                            line: line.clone(),
                        });
                        if log.is_error {
                            events.push(BrowserEngineEvent::Error {
                                preview_id: preview_id.clone(),
                                line: format_preview_error_line(
                                    PreviewErrorSource::Console,
                                    &log.message,
                                    self.pages.get(&preview_id).map(|p| p.url.as_str()),
                                    None,
                                ),
                            });
                        }
                    }
                }
                if let Some(target_href) = href {
                    let base = self.pages[&preview_id].url.clone();
                    let next_url = resolve_href(&base, &target_href);
                    events.extend(self.navigate_into(&preview_id, &next_url, true));
                }
                events
            }
            BrowserEngineCommand::Pointer {
                preview_id,
                phase,
                x,
                y,
                ..
            } => {
                if !self.pages.contains_key(&preview_id) {
                    return missing_session(&preview_id);
                }
                if phase == PreviewPointerPhase::Up {
                    return self.handle(BrowserEngineCommand::PointerClick { preview_id, x, y });
                }
                Vec::new()
            }
            BrowserEngineCommand::EditAction { preview_id, .. } => {
                if !self.pages.contains_key(&preview_id) {
                    return missing_session(&preview_id);
                }
                Vec::new()
            }
            BrowserEngineCommand::KeyPress { preview_id, .. } => {
                if !self.pages.contains_key(&preview_id) {
                    return missing_session(&preview_id);
                }
                Vec::new()
            }
            BrowserEngineCommand::Scroll { preview_id, dy, .. } => {
                let Some(page) = self.pages.get_mut(&preview_id) else {
                    return missing_session(&preview_id);
                };
                page.scroll_y = (page.scroll_y + dy).max(0);
                vec![page.render_frame_event(&preview_id)]
            }
            BrowserEngineCommand::SetInspect {
                preview_id,
                enabled,
            } => {
                let Some(page) = self.pages.get_mut(&preview_id) else {
                    return missing_session(&preview_id);
                };
                page.inspect = enabled;
                if !enabled {
                    page.highlighted = None;
                }
                vec![page.render_frame_event(&preview_id)]
            }
            BrowserEngineCommand::PickAt { preview_id, x, y } => {
                let Some(page) = self.pages.get_mut(&preview_id) else {
                    return missing_session(&preview_id);
                };
                let (vw, vh) = page.viewport.dimensions();
                let picked = page.doc.pick_at(&page.url, x, y, page.scroll_y, vw, vh);
                page.highlighted = Some(picked.rect);
                let frame = page.render_frame_event(&preview_id);
                vec![
                    BrowserEngineEvent::Picked {
                        preview_id,
                        element: picked,
                    },
                    frame,
                ]
            }
            BrowserEngineCommand::DomAction {
                request_id,
                preview_id,
                action,
            } => self.run_dom_action(request_id, preview_id, action),
            BrowserEngineCommand::ClearSession { preview_id } => {
                let Some(page) = self.pages.get_mut(&preview_id) else {
                    return missing_session(&preview_id);
                };
                let project_id = page.project_id.clone();
                page.scroll_y = 0;
                page.highlighted = None;
                self.project_cookies
                    .retain(|(pid, _), _| pid != &project_id);
                Vec::new()
            }
            BrowserEngineCommand::SetPersistent {
                preview_id,
                persistent,
            } => {
                let Some(page) = self.pages.get_mut(&preview_id) else {
                    return missing_session(&preview_id);
                };
                page.persistent = persistent;
                Vec::new()
            }
            BrowserEngineCommand::Shutdown => Vec::new(),
        }
    }
}

impl LocalHttpBackend {
    fn navigate_into(
        &mut self,
        preview_id: &str,
        raw_url: &str,
        push_history: bool,
    ) -> Vec<BrowserEngineEvent> {
        let parsed = match normalize_preview_url(raw_url) {
            Ok(p) => p,
            Err(err) => {
                let mut events = vec![BrowserEngineEvent::Error {
                    preview_id: preview_id.to_string(),
                    line: format_preview_error_line(
                        PreviewErrorSource::Load,
                        &err,
                        Some(raw_url),
                        None,
                    ),
                }];
                if let Some(page) = self.pages.get(preview_id) {
                    events.push(BrowserEngineEvent::Navigated {
                        preview_id: preview_id.to_string(),
                        url: page.url.clone(),
                        title: page.doc.title.clone(),
                        loading: false,
                        can_go_back: page.can_go_back(),
                        can_go_forward: page.can_go_forward(),
                    });
                    events.push(page.render_frame_event(preview_id));
                }
                return events;
            }
        };

        let Some(project_id) = self.pages.get(preview_id).map(|p| p.project_id.clone()) else {
            return missing_session(preview_id);
        };

        let mut events = Vec::new();

        if !parsed.is_localhost {
            let msg = "External HTTPS rendering requires the CEF backend (`cef` feature)";
            events.push(BrowserEngineEvent::Error {
                preview_id: preview_id.to_string(),
                line: format_preview_error_line(
                    PreviewErrorSource::Load,
                    msg,
                    Some(&parsed.url),
                    None,
                ),
            });
            if let Some(page) = self.pages.get_mut(preview_id) {
                page.url = parsed.url.clone();
                if push_history {
                    push_url(page, parsed.url.clone());
                }
                let (vw, _) = page.viewport.dimensions();
                page.doc = DomDocument::from_html(
                    &format!(
                        "<html><head><title>Preview notice</title></head><body><h1>External Preview</h1><p>{msg}</p></body></html>"
                    ),
                    vw,
                );
                events.push(BrowserEngineEvent::Navigated {
                    preview_id: preview_id.to_string(),
                    url: page.url.clone(),
                    title: page.doc.title.clone(),
                    loading: false,
                    can_go_back: page.can_go_back(),
                    can_go_forward: page.can_go_forward(),
                });
                events.push(page.render_frame_event(preview_id));
            }
            return events;
        }

        match fetch_localhost_with_redirects(&parsed.url, &project_id, &mut self.project_cookies) {
            Ok(resp) => {
                for entry in &resp.network_logs {
                    events.push(BrowserEngineEvent::NetworkLog {
                        preview_id: preview_id.to_string(),
                        line: entry.line.clone(),
                        status: entry.status,
                    });
                    if let Some(code) = entry.status
                        && code >= 400
                    {
                        events.push(BrowserEngineEvent::Error {
                            preview_id: preview_id.to_string(),
                            line: format_preview_error_line(
                                PreviewErrorSource::Network,
                                "HTTP error response",
                                Some(&entry.url),
                                Some(code),
                            ),
                        });
                    }
                }

                let page = self.pages.get_mut(preview_id).expect("checked");
                page.url = resp.final_url.clone();
                page.scroll_y = 0;
                page.highlighted = None;
                if push_history {
                    push_url(page, resp.final_url.clone());
                }
                let (vw, _) = page.viewport.dimensions();
                page.doc = DomDocument::from_html(&resp.body, vw);

                for log in &page.doc.script_logs {
                    let line = format_preview_console_log_line(&log.level, &log.message);
                    events.push(BrowserEngineEvent::ConsoleLog {
                        preview_id: preview_id.to_string(),
                        level: log.level.clone(),
                        line,
                    });
                    if log.is_error {
                        events.push(BrowserEngineEvent::Error {
                            preview_id: preview_id.to_string(),
                            line: format_preview_error_line(
                                PreviewErrorSource::Console,
                                &log.message,
                                Some(&page.url),
                                None,
                            ),
                        });
                    }
                }

                events.push(BrowserEngineEvent::Navigated {
                    preview_id: preview_id.to_string(),
                    url: page.url.clone(),
                    title: page.doc.title.clone(),
                    loading: false,
                    can_go_back: page.can_go_back(),
                    can_go_forward: page.can_go_forward(),
                });
                events.push(page.render_frame_event(preview_id));
            }
            Err(err) => {
                let net_line =
                    format_preview_network_log_line("GET", &parsed.url, None, Some(&err));
                events.push(BrowserEngineEvent::NetworkLog {
                    preview_id: preview_id.to_string(),
                    line: net_line,
                    status: None,
                });
                events.push(BrowserEngineEvent::Error {
                    preview_id: preview_id.to_string(),
                    line: format_preview_error_line(
                        PreviewErrorSource::Load,
                        &err,
                        Some(&parsed.url),
                        None,
                    ),
                });
                if let Some(page) = self.pages.get_mut(preview_id) {
                    let (vw, _) = page.viewport.dimensions();
                    page.doc = DomDocument::from_html(
                        &format!(
                            "<html><head><title>Load Error</title></head><body><h1>Preview Unavailable</h1><p>{err}</p></body></html>"
                        ),
                        vw,
                    );
                    events.push(BrowserEngineEvent::Navigated {
                        preview_id: preview_id.to_string(),
                        url: page.url.clone(),
                        title: page.doc.title.clone(),
                        loading: false,
                        can_go_back: page.can_go_back(),
                        can_go_forward: page.can_go_forward(),
                    });
                    events.push(page.render_frame_event(preview_id));
                }
            }
        }
        events
    }

    fn run_dom_action(
        &mut self,
        request_id: String,
        preview_id: String,
        action: PreviewDomAction,
    ) -> Vec<BrowserEngineEvent> {
        let outcome = {
            let Some(page) = self.pages.get_mut(&preview_id) else {
                return vec![BrowserEngineEvent::DomActionResult {
                    request_id,
                    preview_id,
                    ok: false,
                    data: None,
                    error: Some("Preview session not found".to_string()),
                }];
            };
            let current_url = page.url.clone();
            page.doc
                .run_action(&current_url, &mut page.scroll_y, action)
        };

        let mut events = Vec::new();
        let current_url = self.pages[&preview_id].url.clone();
        for log in outcome.emitted_logs {
            let line = format_preview_console_log_line(&log.level, &log.message);
            events.push(BrowserEngineEvent::ConsoleLog {
                preview_id: preview_id.clone(),
                level: log.level,
                line,
            });
            if log.is_error {
                events.push(BrowserEngineEvent::Error {
                    preview_id: preview_id.clone(),
                    line: format_preview_error_line(
                        PreviewErrorSource::Console,
                        &log.message,
                        Some(&current_url),
                        None,
                    ),
                });
            }
        }
        if let Some(nav_url) = outcome.navigate_to {
            events.extend(self.navigate_into(&preview_id, &nav_url, true));
        } else if outcome.dirty_frame {
            events.push(self.pages[&preview_id].render_frame_event(&preview_id));
        }
        events.push(BrowserEngineEvent::DomActionResult {
            request_id,
            preview_id,
            ok: outcome.ok,
            data: outcome.data,
            error: outcome.error,
        });
        events
    }
}

fn push_url(page: &mut PageState, url: String) {
    if let Some(idx) = page.history_index {
        page.history.truncate(idx + 1);
    }
    if page.history.last() != Some(&url) {
        page.history.push(url);
    }
    page.history_index = Some(page.history.len() - 1);
}

fn missing_session(preview_id: &str) -> Vec<BrowserEngineEvent> {
    vec![BrowserEngineEvent::Fault {
        preview_id: Some(preview_id.to_string()),
        message: "Preview session not found".to_string(),
    }]
}

struct LoggedNet {
    url: String,
    line: String,
    status: Option<u16>,
}

struct FetchOutcome {
    final_url: String,
    body: String,
    network_logs: Vec<LoggedNet>,
}

fn url_origin(url: &str) -> String {
    let Some((scheme, rest)) = url.split_once("://") else {
        return url.to_string();
    };
    let end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    format!("{scheme}://{}", &rest[..end])
}

fn fetch_localhost_with_redirects(
    start_url: &str,
    project_id: &str,
    cookies: &mut HashMap<(String, String), HashMap<String, String>>,
) -> Result<FetchOutcome, String> {
    let mut current = start_url.to_string();
    let mut logs = Vec::new();

    for hop in 0..=MAX_REDIRECTS {
        let parsed = normalize_preview_url(&current)?;
        if !parsed.is_localhost {
            return Err("Redirect to non-localhost URL blocked in offline engine".to_string());
        }
        let origin = url_origin(&parsed.url);
        let (host_port, path_query) = split_http_parts(&parsed.url)?;
        let addrs: Vec<_> = host_port
            .to_socket_addrs()
            .map_err(|e| format!("DNS resolution failed: {e}"))?
            .collect();
        let addr = addrs
            .into_iter()
            .find(|a| a.ip().is_loopback())
            .ok_or_else(|| {
                "Localhost preview host must resolve to a loopback address".to_string()
            })?;

        let mut stream = TcpStream::connect_timeout(&addr, HTTP_TIMEOUT)
            .map_err(|e| format!("Connection failed: {e}"))?;
        let _ = stream.set_read_timeout(Some(HTTP_TIMEOUT));
        let _ = stream.set_write_timeout(Some(HTTP_TIMEOUT));

        let cookie_header = cookies
            .get(&(project_id.to_string(), origin.clone()))
            .filter(|jar| !jar.is_empty())
            .map(|jar| {
                let pairs: Vec<String> = jar.iter().map(|(k, v)| format!("{k}={v}")).collect();
                format!("Cookie: {}\r\n", pairs.join("; "))
            })
            .unwrap_or_default();
        let req = format!(
            "GET {path_query} HTTP/1.1\r\nHost: {host_port}\r\nUser-Agent: SeltPreview/0.2\r\nAccept: text/html,*/*\r\nConnection: close\r\n{cookie_header}\r\n"
        );
        stream
            .write_all(req.as_bytes())
            .map_err(|e| format!("Write failed: {e}"))?;

        let mut raw = Vec::new();
        let mut chunk = [0u8; 8192];
        loop {
            match stream.read(&mut chunk) {
                Ok(0) => break,
                Ok(n) => {
                    if raw.len() + n > MAX_HTTP_BODY_BYTES + 32_768 {
                        return Err("Preview HTTP response exceeded size cap".to_string());
                    }
                    raw.extend_from_slice(&chunk[..n]);
                }
                Err(err)
                    if matches!(
                        err.kind(),
                        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                    ) =>
                {
                    break;
                }
                Err(err) => return Err(format!("Read failed: {err}")),
            }
        }

        let parsed = parse_http_response(&raw)?;
        let status = parsed.status;
        let headers = parsed.headers;
        let raw_body = parsed.body;
        logs.push(LoggedNet {
            url: current.clone(),
            line: format_preview_network_log_line("GET", &current, Some(status), None),
            status: Some(status),
        });

        for (name, value) in &headers {
            if name.eq_ignore_ascii_case("set-cookie")
                && let Some(nv) = value.split(';').next()
                && let Some((k, v)) = nv.split_once('=')
            {
                cookies
                    .entry((project_id.to_string(), origin.clone()))
                    .or_default()
                    .insert(k.trim().to_string(), v.trim().to_string());
            }
        }

        if matches!(status, 301 | 302 | 303 | 307 | 308)
            && let Some((_, location)) = headers
                .iter()
                .find(|(k, _)| k.eq_ignore_ascii_case("location"))
        {
            if hop == MAX_REDIRECTS {
                return Err("Too many redirects".to_string());
            }
            let target = resolve_href(&current, location.trim());
            // Re-validate redirect target against canonical SSRF / scheme policy!
            let validated = normalize_preview_url(&target)
                .map_err(|e| format!("Blocked redirect target: {e}"))?;
            current = validated.url;
            continue;
        }

        let is_chunked = headers.iter().any(|(k, v)| {
            k.eq_ignore_ascii_case("transfer-encoding")
                && v.to_ascii_lowercase().contains("chunked")
        });
        let decoded_body = if is_chunked {
            decode_chunked_body(raw_body)
        } else {
            raw_body.to_vec()
        };
        let clamped_len = decoded_body.len().min(MAX_HTTP_BODY_BYTES);
        let body = String::from_utf8_lossy(&decoded_body[..clamped_len]).to_string();

        return Ok(FetchOutcome {
            final_url: current,
            body,
            network_logs: logs,
        });
    }
    Err("Too many redirects".to_string())
}

fn split_http_parts(url: &str) -> Result<(String, String), String> {
    let (_, after_scheme) = url
        .split_once("://")
        .ok_or_else(|| "Invalid HTTP URL".to_string())?;
    let without_hash = after_scheme.split('#').next().unwrap_or(after_scheme);
    let (authority, path_query) = match without_hash.find('/') {
        Some(idx) => (&without_hash[..idx], &without_hash[idx..]),
        None => (without_hash, "/"),
    };
    let host_port = if authority.contains(':') {
        authority.to_string()
    } else if url.starts_with("https://") {
        format!("{authority}:443")
    } else {
        format!("{authority}:80")
    };
    Ok((host_port, path_query.to_string()))
}

struct ParsedHttpResponse<'a> {
    status: u16,
    headers: Vec<(String, String)>,
    body: &'a [u8],
}

fn parse_http_response(raw: &[u8]) -> Result<ParsedHttpResponse<'_>, String> {
    let header_end = raw
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .ok_or_else(|| "Malformed HTTP response headers".to_string())?;
    let head = std::str::from_utf8(&raw[..header_end])
        .map_err(|_| "Non-UTF8 HTTP response headers".to_string())?;
    let mut lines = head.split("\r\n");
    let status_line = lines
        .next()
        .ok_or_else(|| "Missing HTTP status line".to_string())?;
    let status: u16 = status_line
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .ok_or_else(|| "Invalid HTTP status code".to_string())?;

    let mut headers = Vec::new();
    for line in lines {
        if let Some((name, value)) = line.split_once(':') {
            headers.push((name.trim().to_string(), value.trim().to_string()));
        }
    }
    Ok(ParsedHttpResponse {
        status,
        headers,
        body: &raw[header_end + 4..],
    })
}

fn decode_chunked_body(raw: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    let mut i = 0usize;
    while i < raw.len() {
        let Some(crlf_rel) = raw[i..].windows(2).position(|w| w == b"\r\n") else {
            break;
        };
        let size_line = std::str::from_utf8(&raw[i..i + crlf_rel]).unwrap_or("");
        let hex_part = size_line.split(';').next().unwrap_or("").trim();
        let Ok(size) = usize::from_str_radix(hex_part, 16) else {
            break;
        };
        i += crlf_rel + 2;
        if size == 0 || i + size > raw.len() {
            break;
        }
        out.extend_from_slice(&raw[i..i + size]);
        i += size + 2;
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;

    #[test]
    fn renders_viewport_and_picks_elements() {
        let mut backend = LocalHttpBackend::default();
        let created = backend.handle(BrowserEngineCommand::CreateSession {
            preview_id: "p1".into(),
            project_id: "proj-a".into(),
            viewport: WebPreviewViewport::Desktop,
            persistent: false,
        });
        assert!(created.iter().any(|e| matches!(
            e,
            BrowserEngineEvent::Frame {
                width: 1280,
                height: 800,
                ..
            }
        )));

        let page = backend.pages.get_mut("p1").unwrap();
        page.doc = DomDocument::from_html(
            "<html><head><title>App</title></head><body><h1>Hello</h1><button id=\"go\">Save</button><input id=\"pw\" type=\"password\" value=\"secret\"/></body></html>",
            1280,
        );

        let snap = backend.handle(BrowserEngineCommand::DomAction {
            request_id: "r1".into(),
            preview_id: "p1".into(),
            action: PreviewDomAction::Snapshot {
                interactive: true,
                compact: true,
                urls: false,
                selector: None,
            },
        });
        let Some(BrowserEngineEvent::DomActionResult { ok, data, .. }) = snap.last() else {
            panic!("expected DomActionResult");
        };
        assert!(*ok);
        let text = data.as_ref().unwrap()["snapshot"].as_str().unwrap();
        assert!(text.contains("button \"Save\""));

        let pw_get = backend.handle(BrowserEngineCommand::DomAction {
            request_id: "r2".into(),
            preview_id: "p1".into(),
            action: PreviewDomAction::Get {
                property: selt_shared::web_preview::PreviewGetProperty::Value,
                selector: Some("#pw".into()),
            },
        });
        let Some(BrowserEngineEvent::DomActionResult { ok, .. }) = pw_get.last() else {
            panic!("expected DomActionResult");
        };
        assert!(!*ok);
    }

    #[test]
    fn enforces_project_session_isolation_and_blocks_ssrf_redirect() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let handle = std::thread::spawn(move || {
            for stream in listener.incoming().take(3) {
                let mut stream = stream.unwrap();
                let mut buf = [0u8; 2048];
                let n = stream.read(&mut buf).unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]);
                if req.starts_with("GET /set-cookie") {
                    let body = "<h1>Cookie Set</h1>";
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nSet-Cookie: sid=alpha; Path=/\r\nContent-Length: {}\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = stream.write_all(resp.as_bytes());
                } else if req.starts_with("GET /redirect-ssrf") {
                    let resp = "HTTP/1.1 302 Found\r\nLocation: http://169.254.169.254/latest/meta-data\r\nContent-Length: 0\r\n\r\n";
                    let _ = stream.write_all(resp.as_bytes());
                } else {
                    let has_cookie = req.contains("sid=alpha");
                    let body = if has_cookie {
                        "<h1>Has Cookie</h1>"
                    } else {
                        "<h1>Anonymous</h1>"
                    };
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = stream.write_all(resp.as_bytes());
                }
            }
        });

        let mut backend = LocalHttpBackend::default();
        backend.handle(BrowserEngineCommand::CreateSession {
            preview_id: "a".into(),
            project_id: "proj-a".into(),
            viewport: WebPreviewViewport::Desktop,
            persistent: false,
        });
        backend.handle(BrowserEngineCommand::CreateSession {
            preview_id: "b".into(),
            project_id: "proj-b".into(),
            viewport: WebPreviewViewport::Desktop,
            persistent: false,
        });

        backend.handle(BrowserEngineCommand::Navigate {
            preview_id: "a".into(),
            url: format!("http://127.0.0.1:{port}/set-cookie"),
        });
        let nav_b = backend.handle(BrowserEngineCommand::Navigate {
            preview_id: "b".into(),
            url: format!("http://127.0.0.1:{port}/check"),
        });
        assert!(
            nav_b.iter().any(|e| matches!(
                e,
                BrowserEngineEvent::Navigated { title, .. } if title == "Anonymous"
            )),
            "unexpected nav_b events: {nav_b:?}"
        );

        let ssrf = backend.handle(BrowserEngineCommand::Navigate {
            preview_id: "a".into(),
            url: format!("http://127.0.0.1:{port}/redirect-ssrf"),
        });
        assert!(ssrf.iter().any(|e| matches!(
            e,
            BrowserEngineEvent::Error { line, .. } if line.contains("Blocked redirect target")
        )));

        // Cross-origin (different port on same project) cookies do not leak.
        let listener2 = TcpListener::bind("127.0.0.1:0").unwrap();
        let port2 = listener2.local_addr().unwrap().port();
        let handle2 = std::thread::spawn(move || {
            let mut stream = listener2.incoming().next().unwrap().unwrap();
            let mut buf = [0u8; 2048];
            let n = stream.read(&mut buf).unwrap_or(0);
            let req = String::from_utf8_lossy(&buf[..n]);
            let body = if req.contains("sid=alpha") {
                "<h1>Leaked</h1>"
            } else {
                "<h1>Origin Isolated</h1>"
            };
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{body}",
                body.len()
            );
            let _ = stream.write_all(resp.as_bytes());
        });
        let same_proj_other_port = backend.handle(BrowserEngineCommand::Navigate {
            preview_id: "a".into(),
            url: format!("http://127.0.0.1:{port2}/check"),
        });
        assert!(same_proj_other_port.iter().any(|e| matches!(
            e,
            BrowserEngineEvent::Navigated { title, .. } if title == "Origin Isolated"
        )));

        let _ = handle.join();
        let _ = handle2.join();
    }
}
