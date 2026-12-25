//! Offline localhost HTTP + HTML/DOM browser backend for the isolated sidecar.

use std::collections::{HashMap, VecDeque};
use std::io::{Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::time::{Duration, Instant};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use selt_computer::{
    ComputerBatchAbortReason, ComputerObserveMode, IntentResolution, resolve_intent,
};
use selt_shared::web_preview::{
    BatchResultEnvelope, BrowserEngineCommand, BrowserEngineEvent, MAX_OPEN_PREVIEWS,
    PreviewBatchStep, PreviewDomAction, PreviewErrorSource, PreviewPointerPhase,
    PreviewScrollDirection, WebPreviewRect, WebPreviewViewport, build_batch_result_json,
    format_preview_console_log_line, format_preview_error_line, format_preview_network_log_line,
    normalize_preview_url, preview_url_origin, validate_preview_batch_steps, verify_preview_origin,
};

use crate::backend::BrowserBackend;
use crate::dom::{DomDocument, resolve_href};
use crate::raster::render_viewport;

const HTTP_TIMEOUT: Duration = Duration::from_secs(3);
const MAX_HTTP_BODY_BYTES: usize = 2 * 1024 * 1024;
const MAX_REDIRECTS: usize = 5;

struct PageState {
    #[allow(dead_code)]
    project_id: String,
    viewport: WebPreviewViewport,
    custom_size: Option<(u32, u32)>,
    scale_millis: u32,
    private: bool,
    inspect: bool,
    scroll_y: i32,
    highlighted: Option<WebPreviewRect>,
    history: Vec<String>,
    history_index: Option<usize>,
    url: String,
    nav_seq: u64,
    paint_seq: u64,
    doc: DomDocument,
}

impl PageState {
    fn effective_dimensions(&self) -> (u32, u32) {
        if self.viewport == WebPreviewViewport::Desktop
            && let Some(sz) = self.custom_size
        {
            return sz;
        }
        self.viewport.dimensions()
    }

    fn can_go_back(&self) -> bool {
        self.history_index.is_some_and(|idx| idx > 0)
    }

    fn can_go_forward(&self) -> bool {
        self.history_index
            .is_some_and(|idx| idx + 1 < self.history.len())
    }

    fn settled_events(&self, preview_id: &str) -> Vec<BrowserEngineEvent> {
        vec![
            BrowserEngineEvent::Navigated {
                preview_id: preview_id.to_string(),
                url: self.url.clone(),
                title: self.doc.title.clone(),
                loading: false,
                can_go_back: self.can_go_back(),
                can_go_forward: self.can_go_forward(),
                nav_seq: self.nav_seq,
            },
            self.render_frame_event(preview_id),
        ]
    }

    fn render_frame_event(&self, preview_id: &str) -> BrowserEngineEvent {
        let (width, height) = self.effective_dimensions();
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
            paint_seq: self.paint_seq,
        }
    }
}

#[derive(Default)]
pub(crate) struct LocalHttpBackend {
    pages: HashMap<String, PageState>,
    // Shared cookie jars keyed by `origin`.
    shared_cookies: HashMap<String, HashMap<String, String>>,
    // Isolated per-tab private cookie jars keyed by `(preview_id, origin)`.
    private_cookies: HashMap<(String, String), HashMap<String, String>>,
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
                private,
                width,
                height,
                scale_millis,
            } => {
                if !self.pages.contains_key(&preview_id) && self.pages.len() >= MAX_OPEN_PREVIEWS {
                    return vec![BrowserEngineEvent::Fault {
                        preview_id: Some(preview_id),
                        message: format!("Maximum of {MAX_OPEN_PREVIEWS} open previews reached"),
                    }];
                }
                let custom_size = width
                    .zip(height)
                    .map(|(w, h)| (w.clamp(320, 3840), h.clamp(240, 2160)));
                let scale = scale_millis.unwrap_or(1000).clamp(1000, 4000);
                self.pages.insert(
                    preview_id.clone(),
                    PageState {
                        project_id: project_id.clone(),
                        viewport,
                        custom_size,
                        scale_millis: scale,
                        private,
                        inspect: false,
                        scroll_y: 0,
                        highlighted: None,
                        history: Vec::new(),
                        history_index: None,
                        url: "about:blank".to_string(),
                        nav_seq: 0,
                        paint_seq: 1,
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
                    && removed.private
                {
                    self.private_cookies
                        .retain(|(pid, _), _| pid != &preview_id);
                }
                vec![BrowserEngineEvent::SessionClosed { preview_id }]
            }
            BrowserEngineCommand::Navigate {
                preview_id,
                url,
                nav_seq,
            } => {
                if let Some(page) = self.pages.get_mut(&preview_id) {
                    page.nav_seq = page.nav_seq.max(nav_seq);
                }
                self.navigate_into(&preview_id, &url, true)
            }
            BrowserEngineCommand::Reload {
                preview_id,
                nav_seq,
            } => {
                let Some(page) = self.pages.get_mut(&preview_id) else {
                    return missing_session(&preview_id);
                };
                page.nav_seq = page.nav_seq.max(nav_seq);
                let url = page.url.clone();
                if url == "about:blank" {
                    return page.settled_events(&preview_id);
                }
                self.navigate_into(&preview_id, &url, false)
            }
            BrowserEngineCommand::Back {
                preview_id,
                nav_seq,
            } => {
                let Some(page) = self.pages.get_mut(&preview_id) else {
                    return missing_session(&preview_id);
                };
                page.nav_seq = page.nav_seq.max(nav_seq);
                let Some(idx) = page.history_index else {
                    return page.settled_events(&preview_id);
                };
                if idx == 0 {
                    return page.settled_events(&preview_id);
                }
                let next_idx = idx - 1;
                page.history_index = Some(next_idx);
                let target = page.history[next_idx].clone();
                self.navigate_into(&preview_id, &target, false)
            }
            BrowserEngineCommand::Forward {
                preview_id,
                nav_seq,
            } => {
                let Some(page) = self.pages.get_mut(&preview_id) else {
                    return missing_session(&preview_id);
                };
                page.nav_seq = page.nav_seq.max(nav_seq);
                let Some(idx) = page.history_index else {
                    return page.settled_events(&preview_id);
                };
                if idx + 1 >= page.history.len() {
                    return page.settled_events(&preview_id);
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
                let (ew, eh) = page.effective_dimensions();
                page.doc.relayout(ew);
                vec![
                    BrowserEngineEvent::ViewportApplied {
                        preview_id: preview_id.clone(),
                        width: ew,
                        height: eh,
                        scale_millis: page.scale_millis,
                    },
                    page.render_frame_event(&preview_id),
                ]
            }
            BrowserEngineCommand::Resize {
                preview_id,
                width,
                height,
                scale_millis,
            } => {
                let Some(page) = self.pages.get_mut(&preview_id) else {
                    return missing_session(&preview_id);
                };
                let w = width.clamp(320, 3840);
                let h = height.clamp(240, 2160);
                page.custom_size = Some((w, h));
                if let Some(sc) = scale_millis {
                    page.scale_millis = sc.clamp(1000, 4000);
                }
                let (ew, eh) = page.effective_dimensions();
                page.doc.relayout(ew);
                vec![
                    BrowserEngineEvent::ViewportApplied {
                        preview_id: preview_id.clone(),
                        width: ew,
                        height: eh,
                        scale_millis: page.scale_millis,
                    },
                    page.render_frame_event(&preview_id),
                ]
            }
            BrowserEngineCommand::Hover { .. } => Vec::new(),
            BrowserEngineCommand::PointerClick { preview_id, x, y } => {
                let (picked, href, onclick, inspect) = {
                    let Some(page) = self.pages.get_mut(&preview_id) else {
                        return missing_session(&preview_id);
                    };
                    let (vw, vh) = page.effective_dimensions();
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
                let (vw, vh) = page.effective_dimensions();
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
                expected_origin,
            } => self.run_dom_action(request_id, preview_id, action, expected_origin.as_deref()),
            BrowserEngineCommand::ClearSession {
                preview_id,
                nav_seq,
            } => {
                let Some(page) = self.pages.get_mut(&preview_id) else {
                    return missing_session(&preview_id);
                };
                page.nav_seq = page.nav_seq.max(nav_seq);
                let is_private = page.private;
                let current_url = page.url.clone();
                page.scroll_y = 0;
                page.highlighted = None;
                if is_private {
                    self.private_cookies
                        .retain(|(pid, _), _| pid != &preview_id);
                    page.history.clear();
                    page.history_index = None;
                    if current_url != "about:blank" {
                        return self.navigate_into(&preview_id, &current_url, true);
                    }
                    return page.settled_events(&preview_id);
                } else if let Some(origin) = preview_url_origin(&current_url) {
                    self.shared_cookies.remove(&origin);
                }
                self.pages[&preview_id].settled_events(&preview_id)
            }
            BrowserEngineCommand::SetPrivate {
                preview_id,
                private,
                nav_seq,
            } => {
                let Some(page) = self.pages.get_mut(&preview_id) else {
                    return missing_session(&preview_id);
                };
                page.nav_seq = page.nav_seq.max(nav_seq);
                if page.private == private {
                    return page.settled_events(&preview_id);
                }
                if !private {
                    self.private_cookies
                        .retain(|(pid, _), _| pid != &preview_id);
                    page.private = false;
                    page.history.clear();
                    page.history_index = None;
                    page.scroll_y = 0;
                    page.highlighted = None;
                    page.url = "about:blank".to_string();
                    page.doc = DomDocument::empty("Web Preview");
                    return page.settled_events(&preview_id);
                }
                page.private = true;
                page.history.clear();
                page.history_index = None;
                let url = page.url.clone();
                if url != "about:blank" {
                    self.navigate_into(&preview_id, &url, true)
                } else {
                    page.settled_events(&preview_id)
                }
            }
            BrowserEngineCommand::SetTabVisibility {
                preview_id,
                visible,
                ..
            } => {
                if visible && let Some(page) = self.pages.get(&preview_id) {
                    vec![page.render_frame_event(&preview_id)]
                } else {
                    Vec::new()
                }
            }
            BrowserEngineCommand::Stop { .. }
            | BrowserEngineCommand::CommitText { .. }
            | BrowserEngineCommand::SetZoom { .. }
            | BrowserEngineCommand::Shutdown => Vec::new(),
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
        if raw_url.trim().eq_ignore_ascii_case("about:blank") {
            let Some(page) = self.pages.get_mut(preview_id) else {
                return missing_session(preview_id);
            };
            page.url = "about:blank".to_string();
            page.scroll_y = 0;
            page.highlighted = None;
            page.doc = DomDocument::empty("Web Preview");
            if push_history && !page.history.is_empty() {
                push_url(page, "about:blank".to_string());
            }
            return page.settled_events(preview_id);
        }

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
                        nav_seq: page.nav_seq,
                    });
                    events.push(page.render_frame_event(preview_id));
                }
                return events;
            }
        };

        let Some(is_private) = self.pages.get(preview_id).map(|p| p.private) else {
            return missing_session(preview_id);
        };

        let mut events = Vec::new();

        if !parsed.is_localhost || parsed.is_https {
            let (heading, msg) = if !parsed.is_localhost {
                (
                    "External Preview",
                    "External HTTPS rendering requires the CEF backend (`cef` feature)",
                )
            } else {
                (
                    "HTTPS Preview",
                    "Localhost HTTPS rendering requires the CEF backend (`cef` feature); the local engine only supports plain HTTP",
                )
            };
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
                page.scroll_y = 0;
                page.highlighted = None;
                if push_history {
                    push_url(page, parsed.url.clone());
                }
                let (vw, _) = page.effective_dimensions();
                page.doc = DomDocument::from_html(
                    &format!(
                        "<html><head><title>Preview notice</title></head><body><h1>{heading}</h1><p>{msg}</p></body></html>"
                    ),
                    vw,
                );
                events.extend(page.settled_events(preview_id));
            }
            return events;
        }

        let mut jar = if is_private {
            CookieJarRef::Private {
                preview_id,
                cookies: &mut self.private_cookies,
            }
        } else {
            CookieJarRef::Shared(&mut self.shared_cookies)
        };
        match fetch_localhost_with_redirects(&parsed.url, &mut jar) {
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
                page.paint_seq = page.paint_seq.saturating_add(1);
                if push_history {
                    push_url(page, resp.final_url.clone());
                }
                let (vw, _) = page.effective_dimensions();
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
                    nav_seq: page.nav_seq,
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
                    let (vw, _) = page.effective_dimensions();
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
                        nav_seq: page.nav_seq,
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
        expected_origin: Option<&str>,
    ) -> Vec<BrowserEngineEvent> {
        if let PreviewDomAction::Batch {
            steps,
            stop_on_navigation,
            abort_on_no_effect,
            observe,
            ..
        } = action
        {
            return self.run_batch_action(
                request_id,
                preview_id,
                steps,
                stop_on_navigation,
                abort_on_no_effect,
                observe,
                expected_origin,
            );
        }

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
            if let Some(expected_raw) = expected_origin.map(str::trim).filter(|s| !s.is_empty()) {
                let Some(expected) = preview_url_origin(expected_raw) else {
                    return vec![BrowserEngineEvent::DomActionResult {
                        request_id,
                        preview_id,
                        ok: false,
                        data: None,
                        error: Some(format!("Invalid expected_origin: {expected_raw}")),
                    }];
                };
                if let Err(err) = verify_preview_origin(&current_url, Some(&expected)) {
                    return vec![BrowserEngineEvent::DomActionResult {
                        request_id,
                        preview_id,
                        ok: false,
                        data: None,
                        error: Some(err),
                    }];
                }
            }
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
            if let Some(page) = self.pages.get_mut(&preview_id) {
                page.paint_seq = page.paint_seq.saturating_add(1);
            }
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

    #[allow(clippy::too_many_arguments)]
    fn run_batch_action(
        &mut self,
        request_id: String,
        preview_id: String,
        steps: Vec<PreviewBatchStep>,
        stop_on_navigation: bool,
        abort_on_no_effect: bool,
        observe: ComputerObserveMode,
        expected_origin: Option<&str>,
    ) -> Vec<BrowserEngineEvent> {
        if let Err(err) = validate_preview_batch_steps(&steps) {
            return vec![BrowserEngineEvent::DomActionResult {
                request_id,
                preview_id,
                ok: false,
                data: None,
                error: Some(err),
            }];
        }
        if !self.pages.contains_key(&preview_id) {
            return vec![BrowserEngineEvent::DomActionResult {
                request_id,
                preview_id,
                ok: false,
                data: None,
                error: Some("Preview session not found".to_string()),
            }];
        }
        let normalized_expected = match expected_origin.map(str::trim).filter(|s| !s.is_empty()) {
            Some(raw) => match preview_url_origin(raw) {
                Some(norm) => Some(norm),
                None => {
                    return vec![BrowserEngineEvent::DomActionResult {
                        request_id,
                        preview_id,
                        ok: false,
                        data: None,
                        error: Some(format!("Invalid expected_origin: {raw}")),
                    }];
                }
            },
            None => None,
        };
        let check_origin = |url: &str| verify_preview_origin(url, normalized_expected.as_deref());
        if let Err(err) = check_origin(&self.pages[&preview_id].url) {
            return vec![BrowserEngineEvent::DomActionResult {
                request_id,
                preview_id,
                ok: false,
                data: None,
                error: Some(err),
            }];
        }

        let started_at = Instant::now();
        let mut events = Vec::new();
        let mut step_results = Vec::with_capacity(steps.len());
        let mut aborted_reason: Option<ComputerBatchAbortReason> = None;
        let mut abort_detail: Option<serde_json::Value> = None;
        let mut failed_step: Option<usize> = None;
        let mut error_message: Option<String> = None;
        let total_steps = steps.len();
        let mut queue: VecDeque<(usize, PreviewBatchStep)> =
            steps.into_iter().enumerate().collect();

        while let Some((idx, raw_step)) = queue.pop_front() {
            let pre_url = self.pages[&preview_id].url.clone();
            if let Err(err) = check_origin(&pre_url) {
                aborted_reason = Some(ComputerBatchAbortReason::CrossOriginNavigation);
                error_message = Some(err);
                break;
            }
            let action_name = raw_step.action_name();

            // Handle reactive micro-program steps natively.
            match raw_step {
                PreviewBatchStep::IfPresent {
                    selector,
                    intent,
                    then,
                } => {
                    let matched = {
                        let page = self.pages.get_mut(&preview_id).expect("checked");
                        if let Some(ref q) = intent {
                            let nodes = page.doc.semantic_nodes();
                            matches!(resolve_intent(&nodes, q), IntentResolution::Resolved { .. })
                        } else {
                            page.doc.has_match(selector.as_deref(), None)
                        }
                    };
                    step_results.push(serde_json::json!({
                        "index": idx,
                        "action": "if_present",
                        "ok": true,
                        "data": { "matched": matched, "queued": if matched { then.len() } else { 0 } },
                    }));
                    if matched {
                        for sub in then.into_iter().rev() {
                            queue.push_front((idx, sub));
                        }
                    }
                    continue;
                }
                PreviewBatchStep::ScrollUntil {
                    selector,
                    intent,
                    text,
                    direction,
                    amount,
                    max_scrolls,
                    container,
                } => {
                    let limit = max_scrolls.unwrap_or(8).clamp(1, 12);
                    let mut found = false;
                    for attempt in 0..=limit {
                        let matched = {
                            let page = self.pages.get_mut(&preview_id).expect("checked");
                            let mut ok = true;
                            if let Some(ref q) = intent {
                                let nodes = page.doc.semantic_nodes();
                                ok &= matches!(
                                    resolve_intent(&nodes, q),
                                    IntentResolution::Resolved { .. }
                                );
                            }
                            if let Some(ref sel) = selector {
                                ok &= page.doc.has_match(Some(sel), None);
                            }
                            if let Some(ref txt) = text {
                                ok &= page.doc.has_match(None, Some(txt));
                            }
                            ok
                        };
                        if matched {
                            found = true;
                            break;
                        }
                        if attempt < limit {
                            let page = self.pages.get_mut(&preview_id).expect("checked");
                            let cur = page.url.clone();
                            let _ = page.doc.run_action(
                                &cur,
                                &mut page.scroll_y,
                                PreviewDomAction::Scroll {
                                    direction: Some(
                                        direction.unwrap_or(PreviewScrollDirection::Down),
                                    ),
                                    amount: Some(amount.unwrap_or(700)),
                                    selector: container.clone(),
                                },
                            );
                        }
                    }
                    if found {
                        step_results.push(serde_json::json!({
                            "index": idx,
                            "action": "scroll_until",
                            "ok": true,
                            "data": { "found": true },
                        }));
                        continue;
                    }
                    let err =
                        "scroll_until exhausted max_scrolls without finding target".to_string();
                    step_results.push(serde_json::json!({
                        "index": idx,
                        "action": "scroll_until",
                        "ok": false,
                        "error": err,
                    }));
                    failed_step = Some(idx);
                    error_message = Some(err);
                    aborted_reason = Some(ComputerBatchAbortReason::StepFailed);
                    break;
                }
                PreviewBatchStep::Assert {
                    selector,
                    intent,
                    text,
                    url_contains,
                    absent,
                } => {
                    let present = {
                        let page = self.pages.get_mut(&preview_id).expect("checked");
                        let mut ok = true;
                        if let Some(ref q) = intent {
                            let nodes = page.doc.semantic_nodes();
                            ok &= match resolve_intent(&nodes, q) {
                                IntentResolution::Resolved { .. } => true,
                                IntentResolution::Ambiguous { .. } => absent,
                                IntentResolution::NotFound => false,
                            };
                        }
                        if let Some(ref sel) = selector {
                            ok &= page.doc.has_match(Some(sel), None);
                        }
                        if let Some(ref txt) = text {
                            ok &= page.doc.has_match(None, Some(txt));
                        }
                        if let Some(ref sub) = url_contains {
                            ok &= page.url.contains(sub.as_str());
                        }
                        ok
                    };
                    let passed = if absent { !present } else { present };
                    if passed {
                        step_results.push(serde_json::json!({
                            "index": idx,
                            "action": "assert",
                            "ok": true,
                            "data": { "passed": true, "absent": absent },
                        }));
                        continue;
                    }
                    let err = "Assertion failed".to_string();
                    step_results.push(serde_json::json!({
                        "index": idx,
                        "action": "assert",
                        "ok": false,
                        "error": err,
                    }));
                    failed_step = Some(idx);
                    error_message = Some(err);
                    aborted_reason = Some(ComputerBatchAbortReason::AssertionFailed);
                    break;
                }
                step => {
                    let concrete_step = if let Some(query) = step.intent() {
                        let nodes = self
                            .pages
                            .get_mut(&preview_id)
                            .expect("checked")
                            .doc
                            .semantic_nodes();
                        match resolve_intent(&nodes, query) {
                            IntentResolution::Resolved { candidate, .. } => {
                                let target = if !candidate.node.ref_id.is_empty() {
                                    candidate.node.ref_id
                                } else {
                                    candidate.node.selector
                                };
                                step.with_resolved_selector(target)
                            }
                            IntentResolution::Ambiguous {
                                candidates,
                                union_bbox,
                            } => {
                                let err = format!(
                                    "Ambiguous intent matched {} candidates",
                                    candidates.len()
                                );
                                step_results.push(serde_json::json!({
                                    "index": idx,
                                    "action": action_name,
                                    "ok": false,
                                    "error": err,
                                }));
                                failed_step = Some(idx);
                                error_message = Some(err);
                                aborted_reason = Some(ComputerBatchAbortReason::AmbiguousTarget);
                                abort_detail = Some(serde_json::json!({
                                    "candidates": candidates,
                                    "unionBbox": union_bbox,
                                }));
                                break;
                            }
                            IntentResolution::NotFound => {
                                let err = format!("Intent target not found for step {idx}");
                                step_results.push(serde_json::json!({
                                    "index": idx,
                                    "action": action_name,
                                    "ok": false,
                                    "error": err,
                                }));
                                failed_step = Some(idx);
                                error_message = Some(err);
                                aborted_reason = Some(ComputerBatchAbortReason::StepFailed);
                                break;
                            }
                        }
                    } else {
                        step
                    };

                    let Some(dom_action) = concrete_step.to_dom_action() else {
                        failed_step = Some(idx);
                        error_message = Some(format!("Step {idx} ({action_name}) missing target"));
                        aborted_reason = Some(ComputerBatchAbortReason::StepFailed);
                        break;
                    };
                    let outcome = {
                        let page = self.pages.get_mut(&preview_id).expect("checked");
                        let cur = page.url.clone();
                        page.doc.run_action(&cur, &mut page.scroll_y, dom_action)
                    };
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
                    if !outcome.ok {
                        let err = outcome.error.unwrap_or_else(|| "Step failed".to_string());
                        step_results.push(serde_json::json!({
                            "index": idx,
                            "action": action_name,
                            "ok": false,
                            "error": err,
                        }));
                        failed_step = Some(idx);
                        error_message = Some(err);
                        aborted_reason = Some(ComputerBatchAbortReason::StepFailed);
                        break;
                    }
                    let navigated = if let Some(nav_url) = outcome.navigate_to {
                        events.extend(self.navigate_into(&preview_id, &nav_url, true));
                        self.pages[&preview_id].url != pre_url
                    } else {
                        if outcome.dirty_frame
                            && let Some(page) = self.pages.get_mut(&preview_id)
                        {
                            page.paint_seq = page.paint_seq.saturating_add(1);
                        }
                        false
                    };
                    let no_effect = !navigated
                        && !outcome.dirty_frame
                        && !matches!(action_name, "wait" | "hover");
                    let mut entry = serde_json::json!({
                        "index": idx,
                        "action": action_name,
                        "ok": true,
                        "data": outcome.data.unwrap_or_else(|| serde_json::json!({})),
                    });
                    if no_effect {
                        entry["noEffect"] = serde_json::json!(true);
                    }
                    step_results.push(entry);

                    let has_more = !queue.is_empty();
                    let post_url = self.pages[&preview_id].url.clone();
                    if check_origin(&post_url).is_err() {
                        aborted_reason = Some(ComputerBatchAbortReason::CrossOriginNavigation);
                        abort_detail = Some(serde_json::json!({ "url": post_url }));
                        break;
                    }
                    if stop_on_navigation && navigated && has_more {
                        aborted_reason = Some(ComputerBatchAbortReason::Navigation);
                        abort_detail = Some(serde_json::json!({ "from": pre_url, "to": post_url }));
                        break;
                    }
                    if abort_on_no_effect && no_effect && has_more {
                        aborted_reason = Some(ComputerBatchAbortReason::NoEffect);
                        abort_detail = Some(serde_json::json!({ "stepIndex": idx }));
                        break;
                    }
                }
            }
        }

        // Publish final settled frame before DomActionResult.
        events.push(self.pages[&preview_id].render_frame_event(&preview_id));

        let semantic_obs = if observe.wants_semantic()
            && aborted_reason != Some(ComputerBatchAbortReason::CrossOriginNavigation)
            && check_origin(&self.pages[&preview_id].url).is_ok()
        {
            let page = self.pages.get_mut(&preview_id).expect("checked");
            let cur = page.url.clone();
            let snap_out = page.doc.run_action(
                &cur,
                &mut page.scroll_y,
                PreviewDomAction::Snapshot {
                    interactive: true,
                    compact: true,
                    urls: false,
                    selector: None,
                    delta_since_last: matches!(
                        observe,
                        ComputerObserveMode::Delta | ComputerObserveMode::Foveated
                    ),
                },
            );
            snap_out.ok.then_some(snap_out.data).flatten()
        } else {
            None
        };

        let page = &self.pages[&preview_id];
        let (lw, lh) = page.effective_dimensions();
        let mut payload = build_batch_result_json(BatchResultEnvelope {
            steps: &step_results,
            total: total_steps,
            aborted_reason,
            abort_detail: abort_detail.as_ref(),
            failed_step,
            error_message: error_message.as_deref(),
            url: &page.url,
            title: &page.doc.title,
            observe,
            observe_data: semantic_obs.as_ref(),
            observe_error: None,
            changed_bbox: None,
            foveated_crop: None,
            elapsed_ms: started_at.elapsed().as_millis() as u64,
        });
        payload["paintSeq"] = serde_json::json!(page.paint_seq);
        payload["logicalWidth"] = serde_json::json!(lw);
        payload["logicalHeight"] = serde_json::json!(lh);
        if let Some(obs) = semantic_obs {
            if let Some(mode) = obs.get("mode") {
                payload["observeMode"] = mode.clone();
            }
            if let Some(n) = obs.get("addedCount") {
                payload["addedCount"] = n.clone();
            }
            if let Some(n) = obs.get("removedCount") {
                payload["removedCount"] = n.clone();
            }
            if let Some(n) = obs.get("changedCount") {
                payload["changedCount"] = n.clone();
            }
            if let Some(fallback) = obs.get("deltaFallback") {
                payload["deltaFallback"] = fallback.clone();
            }
        }

        events.push(BrowserEngineEvent::DomActionResult {
            request_id,
            preview_id,
            ok: true,
            data: Some(payload),
            error: None,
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

enum CookieJarRef<'a> {
    Shared(&'a mut HashMap<String, HashMap<String, String>>),
    Private {
        preview_id: &'a str,
        cookies: &'a mut HashMap<(String, String), HashMap<String, String>>,
    },
}

impl CookieJarRef<'_> {
    fn get_origin(&self, origin: &str) -> Option<&HashMap<String, String>> {
        match self {
            Self::Shared(map) => map.get(origin),
            Self::Private {
                preview_id,
                cookies,
            } => cookies.get(&((*preview_id).to_string(), origin.to_string())),
        }
    }

    fn insert(&mut self, origin: &str, name: String, value: String) {
        match self {
            Self::Shared(map) => {
                map.entry(origin.to_string())
                    .or_default()
                    .insert(name, value);
            }
            Self::Private {
                preview_id,
                cookies,
            } => {
                cookies
                    .entry(((*preview_id).to_string(), origin.to_string()))
                    .or_default()
                    .insert(name, value);
            }
        }
    }
}

fn fetch_localhost_with_redirects(
    start_url: &str,
    cookies: &mut CookieJarRef<'_>,
) -> Result<FetchOutcome, String> {
    let mut current = start_url.to_string();
    let mut logs = Vec::new();

    for hop in 0..=MAX_REDIRECTS {
        let parsed = normalize_preview_url(&current)?;
        if !parsed.is_localhost {
            return Err("Redirect to non-localhost URL blocked in offline engine".to_string());
        }
        if parsed.is_https {
            return Err(
                "Localhost HTTPS rendering requires the CEF backend (`cef` feature); the local engine only supports plain HTTP"
                    .to_string(),
            );
        }
        let origin = preview_url_origin(&parsed.url).unwrap_or_else(|| parsed.url.clone());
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
            .get_origin(&origin)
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

        let raw = read_http_response(&mut stream, HTTP_TIMEOUT)?;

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
                cookies.insert(&origin, k.trim().to_string(), v.trim().to_string());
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

enum BodyFraming {
    ContentLength(usize),
    Chunked,
    UntilEof,
}

fn detect_body_framing(raw: &[u8]) -> Option<(usize, BodyFraming)> {
    let header_end = raw.windows(4).position(|w| w == b"\r\n\r\n")?;
    let body_start = header_end + 4;
    let head = std::str::from_utf8(&raw[..header_end]).ok()?;
    let mut lines = head.split("\r\n");
    let status: Option<u16> = lines
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .and_then(|code| code.parse().ok());
    if matches!(status, Some(204 | 304)) {
        return Some((body_start, BodyFraming::ContentLength(0)));
    }
    let mut content_length = None;
    let mut is_chunked = false;
    for line in lines {
        if let Some((name, value)) = line.split_once(':') {
            if name.eq_ignore_ascii_case("transfer-encoding")
                && value.to_ascii_lowercase().contains("chunked")
            {
                is_chunked = true;
            } else if name.eq_ignore_ascii_case("content-length")
                && let Ok(len) = value.trim().parse::<usize>()
            {
                content_length = Some(len);
            }
        }
    }
    let framing = if is_chunked {
        BodyFraming::Chunked
    } else if let Some(len) = content_length {
        BodyFraming::ContentLength(len)
    } else {
        BodyFraming::UntilEof
    };
    Some((body_start, framing))
}

fn is_chunked_complete(body: &[u8]) -> bool {
    let mut i = 0usize;
    while i < body.len() {
        let Some(crlf_rel) = body[i..].windows(2).position(|w| w == b"\r\n") else {
            return false;
        };
        let Ok(size_line) = std::str::from_utf8(&body[i..i + crlf_rel]) else {
            return false;
        };
        let hex_part = size_line.split(';').next().unwrap_or("").trim();
        let Ok(size) = usize::from_str_radix(hex_part, 16) else {
            return false;
        };
        i += crlf_rel + 2;
        if size == 0 {
            return body[i..].starts_with(b"\r\n")
                || body[i..].windows(4).any(|w| w == b"\r\n\r\n");
        }
        let Some(next) = i.checked_add(size).and_then(|v| v.checked_add(2)) else {
            return false;
        };
        if next > body.len() {
            return false;
        }
        i = next;
    }
    false
}

fn read_http_response(stream: &mut TcpStream, timeout: Duration) -> Result<Vec<u8>, String> {
    let deadline = Instant::now() + timeout;
    let mut raw = Vec::new();
    let mut chunk = [0u8; 8192];
    let mut framing: Option<(usize, BodyFraming)> = None;

    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err("Read timed out before receiving complete HTTP response".to_string());
        }
        let _ = stream.set_read_timeout(Some(remaining));
        match stream.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => {
                if raw.len() + n > MAX_HTTP_BODY_BYTES + 32_768 {
                    return Err("Preview HTTP response exceeded size cap".to_string());
                }
                raw.extend_from_slice(&chunk[..n]);
                if framing.is_none() {
                    framing = detect_body_framing(&raw);
                }
                match framing {
                    Some((body_start, BodyFraming::ContentLength(len)))
                        if raw.len().saturating_sub(body_start) >= len =>
                    {
                        raw.truncate(body_start + len);
                        break;
                    }
                    Some((body_start, BodyFraming::Chunked))
                        if is_chunked_complete(&raw[body_start..]) =>
                    {
                        break;
                    }
                    _ => {}
                }
            }
            Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(err)
                if matches!(
                    err.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                ) =>
            {
                return Err(format!(
                    "Read timed out before receiving complete HTTP response: {err}"
                ));
            }
            Err(err) => return Err(format!("Read failed: {err}")),
        }
    }
    Ok(raw)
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
    let has_port = if let Some(after_bracket) = authority.strip_prefix('[') {
        after_bracket
            .find(']')
            .is_some_and(|end| after_bracket[end + 1..].starts_with(':'))
    } else {
        authority.contains(':')
    };
    let host_port = if has_port {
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
            private: false,
            width: None,
            height: None,
            scale_millis: None,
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
                delta_since_last: false,
            },
            expected_origin: None,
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
            expected_origin: None,
        });
        let Some(BrowserEngineEvent::DomActionResult { ok, data, .. }) = pw_get.last() else {
            panic!("expected DomActionResult");
        };
        assert!(*ok);
        assert_eq!(data.as_ref().unwrap()["value"], "[redacted]");
        assert_eq!(data.as_ref().unwrap()["masked"], true);
    }

    #[test]
    fn shares_cookies_across_projects_isolates_private_tabs_and_scopes_clear() {
        fn spawn_cookie_server(cookie_value: &'static str) -> (u16, std::thread::JoinHandle<()>) {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let port = listener.local_addr().unwrap().port();
            let handle = std::thread::spawn(move || {
                for stream in listener.incoming() {
                    let Ok(mut stream) = stream else { break };
                    let mut buf = [0u8; 2048];
                    let n = stream.read(&mut buf).unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]);
                    if req.starts_with("GET /set-cookie") {
                        let body = "<h1>Cookie Set</h1>";
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nSet-Cookie: sid={cookie_value}; Path=/\r\nContent-Length: {}\r\n\r\n{body}",
                            body.len()
                        );
                        let _ = stream.write_all(resp.as_bytes());
                    } else if req.starts_with("GET /redirect-ssrf") {
                        let resp = "HTTP/1.1 302 Found\r\nLocation: http://169.254.169.254/latest/meta-data\r\nContent-Length: 0\r\n\r\n";
                        let _ = stream.write_all(resp.as_bytes());
                    } else if req.starts_with("GET /quit") {
                        let _ = stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok");
                        break;
                    } else {
                        let expected = format!("sid={cookie_value}");
                        let body = if req.contains(&expected) {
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
            (port, handle)
        }

        let title_of = |events: &[BrowserEngineEvent]| -> Option<String> {
            events.iter().find_map(|e| match e {
                BrowserEngineEvent::Navigated { title, .. } => Some(title.clone()),
                _ => None,
            })
        };

        let nav_seq_of = |events: &[BrowserEngineEvent]| -> Option<u64> {
            events.iter().find_map(|e| match e {
                BrowserEngineEvent::Navigated { nav_seq, .. } => Some(*nav_seq),
                _ => None,
            })
        };

        let (port1, handle1) = spawn_cookie_server("alpha");
        let (port2, handle2) = spawn_cookie_server("beta");

        let mut backend = LocalHttpBackend::default();
        for (id, proj, private) in [
            ("a", "proj-a", false),
            ("b", "proj-b", false),
            ("priv1", "proj-a", true),
            ("priv2", "proj-a", true),
        ] {
            backend.handle(BrowserEngineCommand::CreateSession {
                preview_id: id.into(),
                project_id: proj.into(),
                viewport: WebPreviewViewport::Desktop,
                private,
                width: None,
                height: None,
                scale_millis: None,
            });
        }

        // 1. Default shared profile shares cookies across projects, isolated by origin/port.
        backend.handle(BrowserEngineCommand::Navigate {
            preview_id: "a".into(),
            url: format!("http://127.0.0.1:{port1}/set-cookie"),
            nav_seq: 1,
        });
        let nav_b = backend.handle(BrowserEngineCommand::Navigate {
            preview_id: "b".into(),
            url: format!("http://127.0.0.1:{port1}/check"),
            nav_seq: 1,
        });
        assert_eq!(title_of(&nav_b).as_deref(), Some("Has Cookie"));
        assert_eq!(nav_seq_of(&nav_b), Some(1));

        let other_port = backend.handle(BrowserEngineCommand::Navigate {
            preview_id: "a".into(),
            url: format!("http://127.0.0.1:{port2}/check"),
            nav_seq: 2,
        });
        assert_eq!(title_of(&other_port).as_deref(), Some("Anonymous"));
        assert_eq!(nav_seq_of(&other_port), Some(2));

        // 2. Private tabs are isolated from shared cookies AND from each other.
        let p1_before = backend.handle(BrowserEngineCommand::Navigate {
            preview_id: "priv1".into(),
            url: format!("http://127.0.0.1:{port1}/check"),
            nav_seq: 1,
        });
        assert_eq!(title_of(&p1_before).as_deref(), Some("Anonymous"));

        backend.handle(BrowserEngineCommand::Navigate {
            preview_id: "priv1".into(),
            url: format!("http://127.0.0.1:{port2}/set-cookie"),
            nav_seq: 2,
        });
        let p1_own = backend.handle(BrowserEngineCommand::Navigate {
            preview_id: "priv1".into(),
            url: format!("http://127.0.0.1:{port2}/check"),
            nav_seq: 3,
        });
        assert_eq!(title_of(&p1_own).as_deref(), Some("Has Cookie"));

        let p2_check = backend.handle(BrowserEngineCommand::Navigate {
            preview_id: "priv2".into(),
            url: format!("http://127.0.0.1:{port2}/check"),
            nav_seq: 1,
        });
        assert_eq!(title_of(&p2_check).as_deref(), Some("Anonymous"));

        let shared_p2 = backend.handle(BrowserEngineCommand::Navigate {
            preview_id: "a".into(),
            url: format!("http://127.0.0.1:{port2}/check"),
            nav_seq: 3,
        });
        assert_eq!(title_of(&shared_p2).as_deref(), Some("Anonymous"));

        // Switching priv1 back to shared discards its private jar and resets to about:blank.
        let back_shared = backend.handle(BrowserEngineCommand::SetPrivate {
            preview_id: "priv1".into(),
            private: false,
            nav_seq: 4,
        });
        assert!(back_shared.iter().any(|e| matches!(
            e,
            BrowserEngineEvent::Navigated { url, loading: false, can_go_back: false, .. } if url == "about:blank"
        )));
        assert_eq!(title_of(&back_shared).as_deref(), Some("Web Preview"));
        assert_eq!(nav_seq_of(&back_shared), Some(4));
        let noop_shared = backend.handle(BrowserEngineCommand::SetPrivate {
            preview_id: "priv1".into(),
            private: false,
            nav_seq: 5,
        });
        assert_eq!(nav_seq_of(&noop_shared), Some(5));
        backend.handle(BrowserEngineCommand::SetPrivate {
            preview_id: "priv1".into(),
            private: true,
            nav_seq: 6,
        });
        let p1_after_reprivate = backend.handle(BrowserEngineCommand::Navigate {
            preview_id: "priv1".into(),
            url: format!("http://127.0.0.1:{port2}/check"),
            nav_seq: 7,
        });
        assert_eq!(title_of(&p1_after_reprivate).as_deref(), Some("Anonymous"));

        // 3. Site-scoped ClearSession on shared tab clears only that origin.
        backend.handle(BrowserEngineCommand::Navigate {
            preview_id: "a".into(),
            url: format!("http://127.0.0.1:{port2}/set-cookie"),
            nav_seq: 4,
        });
        backend.handle(BrowserEngineCommand::ClearSession {
            preview_id: "b".into(), // b is currently on port1
            nav_seq: 1,
        });
        let port1_after_clear = backend.handle(BrowserEngineCommand::Navigate {
            preview_id: "b".into(),
            url: format!("http://127.0.0.1:{port1}/check"),
            nav_seq: 2,
        });
        assert_eq!(title_of(&port1_after_clear).as_deref(), Some("Anonymous"));
        let port2_after_clear = backend.handle(BrowserEngineCommand::Navigate {
            preview_id: "a".into(),
            url: format!("http://127.0.0.1:{port2}/check"),
            nav_seq: 5,
        });
        assert_eq!(title_of(&port2_after_clear).as_deref(), Some("Has Cookie"));

        // 4. SSRF redirect blocking remains enforced.
        let ssrf = backend.handle(BrowserEngineCommand::Navigate {
            preview_id: "a".into(),
            url: format!("http://127.0.0.1:{port1}/redirect-ssrf"),
            nav_seq: 6,
        });
        assert!(ssrf.iter().any(|e| matches!(
            e,
            BrowserEngineEvent::Error { line, .. } if line.contains("Blocked redirect target")
        )));

        let _ = backend.handle(BrowserEngineCommand::Navigate {
            preview_id: "a".into(),
            url: format!("http://127.0.0.1:{port1}/quit"),
            nav_seq: 7,
        });
        let _ = backend.handle(BrowserEngineCommand::Navigate {
            preview_id: "a".into(),
            url: format!("http://127.0.0.1:{port2}/quit"),
            nav_seq: 8,
        });
        let _ = handle1.join();
        let _ = handle2.join();
    }

    #[test]
    fn ipv6_port_detection_noop_acks_and_new_dom_actions() {
        assert_eq!(
            split_http_parts("http://[::1]/app").unwrap(),
            ("[::1]:80".to_string(), "/app".to_string())
        );
        assert_eq!(
            split_http_parts("https://[::1]/app").unwrap(),
            ("[::1]:443".to_string(), "/app".to_string())
        );
        assert_eq!(
            split_http_parts("http://[::1]:3000/app").unwrap(),
            ("[::1]:3000".to_string(), "/app".to_string())
        );

        let mut backend = LocalHttpBackend::default();
        let created = backend.handle(BrowserEngineCommand::CreateSession {
            preview_id: "p1".into(),
            project_id: "proj".into(),
            viewport: WebPreviewViewport::Desktop,
            private: false,
            width: Some(640),
            height: Some(480),
            scale_millis: Some(2000),
        });
        assert!(created.iter().any(|e| matches!(
            e,
            BrowserEngineEvent::Frame {
                width: 640,
                height: 480,
                ..
            }
        )));

        // No-op Reload / Back / Forward / ClearSession / SetPrivate emit Navigated + Frame.
        for (seq, cmd) in [
            (
                10,
                BrowserEngineCommand::Reload {
                    preview_id: "p1".into(),
                    nav_seq: 10,
                },
            ),
            (
                11,
                BrowserEngineCommand::Back {
                    preview_id: "p1".into(),
                    nav_seq: 11,
                },
            ),
            (
                12,
                BrowserEngineCommand::Forward {
                    preview_id: "p1".into(),
                    nav_seq: 12,
                },
            ),
            (
                13,
                BrowserEngineCommand::ClearSession {
                    preview_id: "p1".into(),
                    nav_seq: 13,
                },
            ),
            (
                14,
                BrowserEngineCommand::SetPrivate {
                    preview_id: "p1".into(),
                    private: false,
                    nav_seq: 14,
                },
            ),
        ] {
            let evs = backend.handle(cmd);
            assert!(evs.iter().any(|e| matches!(
                e,
                BrowserEngineEvent::Navigated { loading: false, nav_seq, .. } if *nav_seq == seq
            )));
            assert!(
                evs.iter()
                    .any(|e| matches!(e, BrowserEngineEvent::Frame { .. }))
            );
        }

        let page = backend.pages.get_mut("p1").unwrap();
        page.url = "http://localhost:3000/form".to_string();
        page.doc = DomDocument::from_html(
            "<html><body><input id=\"pw\" type=\"password\" value=\"topsecret\"/><select id=\"c\"><option value=\"a\">Alpha</option><option value=\"b\">Beta</option></select><div id=\"h\" hidden>Hidden</div></body></html>",
            640,
        );

        // Password redaction in Get(Html).
        let html_evs = backend.handle(BrowserEngineCommand::DomAction {
            request_id: "h1".into(),
            preview_id: "p1".into(),
            action: PreviewDomAction::Get {
                property: selt_shared::web_preview::PreviewGetProperty::Html,
                selector: None,
            },
            expected_origin: Some("http://localhost:3000".into()),
        });
        let Some(BrowserEngineEvent::DomActionResult {
            ok: true,
            data: Some(d),
            ..
        }) = html_evs.last()
        else {
            panic!("expected ok html result");
        };
        assert!(!d["value"].as_str().unwrap().contains("topsecret"));
        assert!(d["value"].as_str().unwrap().contains("[redacted]"));

        // expected_origin mismatch fails closed.
        let mismatch = backend.handle(BrowserEngineCommand::DomAction {
            request_id: "m1".into(),
            preview_id: "p1".into(),
            action: PreviewDomAction::Get {
                property: selt_shared::web_preview::PreviewGetProperty::Title,
                selector: None,
            },
            expected_origin: Some("https://evil.example".into()),
        });
        assert!(matches!(
            mismatch.last(),
            Some(BrowserEngineEvent::DomActionResult { ok: false, .. })
        ));

        // SelectOption by label.
        let sel = backend.handle(BrowserEngineCommand::DomAction {
            request_id: "s1".into(),
            preview_id: "p1".into(),
            action: PreviewDomAction::SelectOption {
                selector: "#c".into(),
                value: None,
                label: Some("Beta".into()),
            },
            expected_origin: None,
        });
        let Some(BrowserEngineEvent::DomActionResult {
            ok: true,
            data: Some(d),
            ..
        }) = sel.last()
        else {
            panic!("expected ok select_option");
        };
        assert_eq!(d["value"], "b");

        // Wait with state=hidden and url_contains.
        let w = backend.handle(BrowserEngineCommand::DomAction {
            request_id: "w1".into(),
            preview_id: "p1".into(),
            action: PreviewDomAction::Wait {
                ms: None,
                selector: Some("#h".into()),
                text: None,
                timeout_ms: Some(100),
                state: Some("hidden".into()),
                url_contains: Some("/form".into()),
            },
            expected_origin: None,
        });
        assert!(matches!(
            w.last(),
            Some(BrowserEngineEvent::DomActionResult { ok: true, .. })
        ));

        // Scroll without direction scrolls selector into view.
        let sc = backend.handle(BrowserEngineCommand::DomAction {
            request_id: "sc1".into(),
            preview_id: "p1".into(),
            action: PreviewDomAction::Scroll {
                direction: None,
                amount: None,
                selector: Some("#c".into()),
            },
            expected_origin: None,
        });
        let Some(BrowserEngineEvent::DomActionResult {
            ok: true,
            data: Some(d),
            ..
        }) = sc.last()
        else {
            panic!("expected ok scroll");
        };
        assert_eq!(d["intoView"], true);
    }

    #[test]
    fn about_blank_set_viewport_https_rejection_and_origin_normalization() {
        let mut backend = LocalHttpBackend::default();
        backend.handle(BrowserEngineCommand::CreateSession {
            preview_id: "p1".into(),
            project_id: "proj".into(),
            viewport: WebPreviewViewport::Desktop,
            private: true,
            width: Some(900),
            height: Some(600),
            scale_millis: Some(1500),
        });

        // SetViewport emits ViewportApplied using effective_dimensions() and preserves scale.
        let mobile = backend.handle(BrowserEngineCommand::SetViewport {
            preview_id: "p1".into(),
            viewport: WebPreviewViewport::Mobile,
        });
        let (mw, mh) = WebPreviewViewport::Mobile.dimensions();
        assert!(mobile.iter().any(|e| matches!(
            e,
            BrowserEngineEvent::ViewportApplied { width, height, scale_millis: 1500, .. }
                if *width == mw && *height == mh
        )));

        // Switching back to Desktop restores custom_size (900x600) instead of raw 1280x800.
        let desktop = backend.handle(BrowserEngineCommand::SetViewport {
            preview_id: "p1".into(),
            viewport: WebPreviewViewport::Desktop,
        });
        assert!(desktop.iter().any(|e| matches!(
            e,
            BrowserEngineEvent::ViewportApplied {
                width: 900,
                height: 600,
                ..
            }
        )));

        // Localhost HTTPS is rejected cleanly with an informative error.
        let https_evs = backend.handle(BrowserEngineCommand::Navigate {
            preview_id: "p1".into(),
            url: "https://localhost:3000/app".into(),
            nav_seq: 1,
        });
        assert!(https_evs.iter().any(|e| matches!(
            e,
            BrowserEngineEvent::Error { line, .. } if line.contains("plain HTTP") && line.contains("CEF")
        )));
        assert!(
            https_evs
                .iter()
                .any(|e| matches!(e, BrowserEngineEvent::Navigated { loading: false, .. }))
        );

        // about:blank clears page state without network I/O or error events.
        let page = backend.pages.get_mut("p1").unwrap();
        page.scroll_y = 120;
        let blank = backend.handle(BrowserEngineCommand::Navigate {
            preview_id: "p1".into(),
            url: "about:blank".into(),
            nav_seq: 2,
        });
        assert!(
            !blank
                .iter()
                .any(|e| matches!(e, BrowserEngineEvent::Error { .. }))
        );
        assert!(blank.iter().any(|e| matches!(
            e,
            BrowserEngineEvent::Navigated { url, title, loading: false, .. }
                if url == "about:blank" && title == "Web Preview"
        )));
        assert!(
            blank
                .iter()
                .any(|e| matches!(e, BrowserEngineEvent::Frame { .. }))
        );
        assert_eq!(backend.pages["p1"].scroll_y, 0);
        assert!(backend.pages["p1"].doc.elements.is_empty());

        // SetPrivate(false) resets directly to about:blank without reloading.
        let page = backend.pages.get_mut("p1").unwrap();
        page.url = "http://localhost:3000/secret".to_string();
        page.doc = DomDocument::from_html("<h1>Private</h1>", 900);
        let left_private = backend.handle(BrowserEngineCommand::SetPrivate {
            preview_id: "p1".into(),
            private: false,
            nav_seq: 3,
        });
        assert!(left_private.iter().any(|e| matches!(
            e,
            BrowserEngineEvent::Navigated { url, loading: false, can_go_back: false, .. }
                if url == "about:blank"
        )));
        assert!(!backend.pages["p1"].private);
        assert!(backend.pages["p1"].doc.elements.is_empty());

        // expected_origin is normalized via preview_url_origin.
        let page = backend.pages.get_mut("p1").unwrap();
        page.url = "http://localhost/page".to_string();
        page.doc = DomDocument::from_html("<title>Home</title>", 900);
        let normalized_ok = backend.handle(BrowserEngineCommand::DomAction {
            request_id: "o1".into(),
            preview_id: "p1".into(),
            action: PreviewDomAction::Get {
                property: selt_shared::web_preview::PreviewGetProperty::Title,
                selector: None,
            },
            expected_origin: Some("HTTP://LOCALHOST:80/".into()),
        });
        assert!(matches!(
            normalized_ok.last(),
            Some(BrowserEngineEvent::DomActionResult { ok: true, .. })
        ));
    }

    #[test]
    fn http_read_stops_on_framing_and_errors_on_incomplete_timeout() {
        // Content-Length stops immediately without waiting for peer to close socket.
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            let (mut s, _) = listener.accept().unwrap();
            let _ = s.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 5\r\n\r\nhello");
            std::thread::sleep(Duration::from_secs(2));
        });
        let mut client = TcpStream::connect(addr).unwrap();
        let start = Instant::now();
        let raw = read_http_response(&mut client, Duration::from_secs(1)).unwrap();
        assert!(start.elapsed() < Duration::from_millis(500));
        assert!(raw.ends_with(b"hello"));
        let _ = server.join();

        // Incomplete response times out with an error instead of returning truncated HTML.
        let listener2 = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr2 = listener2.local_addr().unwrap();
        let server2 = std::thread::spawn(move || {
            let (mut s, _) = listener2.accept().unwrap();
            let _ = s.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 100\r\n\r\n<h1>partial");
            std::thread::sleep(Duration::from_millis(400));
        });
        let mut client2 = TcpStream::connect(addr2).unwrap();
        let err = read_http_response(&mut client2, Duration::from_millis(120)).unwrap_err();
        assert!(err.contains("timed out"));
        let _ = server2.join();
    }
}
