//! CEF navigation, subresource SSRF policy, and HTTP request logging handlers.

#![cfg(feature = "cef")]

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use cef::rc::Rc;
use cef::sys::cef_transition_type_t;
use cef::{
    Browser, Callback, Frame, ImplBrowser, ImplFrame, ImplRequest, ImplRequestContextHandler,
    ImplRequestHandler, ImplResourceRequestHandler, ImplResponse,
    ImplSelectClientCertificateCallback, Request, RequestContextHandler, RequestHandler,
    ResourceRequestHandler, ResourceType, Response, ReturnValue, SelectClientCertificateCallback,
    TerminationStatus, UrlrequestStatus, WindowOpenDisposition, WrapRequestContextHandler,
    WrapRequestHandler, WrapResourceRequestHandler, X509Certificate, wrap_request_context_handler,
    wrap_request_handler, wrap_resource_request_handler,
};
use selt_shared::web_preview::{
    BrowserEngineEvent, NormalizedPreviewUrl, PreviewErrorSource, format_preview_error_line,
    format_preview_network_log_line, normalize_preview_url,
};

#[cfg(test)]
use crate::cef_dns::check_dns_rebinding_guard;
use crate::cef_dns::{
    DnsDenyContext, NetTrackStart, check_dns_cached_or_literal, prefetch_dns, resolve_async,
};
use crate::cef_state::{InFlightNetTracker, SharedState};

const TT_SOURCE_MASK: u32 = cef_transition_type_t::TT_SOURCE_MASK as u32;
const TT_LINK: u32 = cef_transition_type_t::TT_LINK as u32;
const TT_FORM_SUBMIT: u32 = cef_transition_type_t::TT_FORM_SUBMIT as u32;
const TT_FORWARD_BACK_FLAG: u32 = cef_transition_type_t::TT_FORWARD_BACK_FLAG as u32;
const TT_DIRECT_LOAD_FLAG: u32 = cef_transition_type_t::TT_DIRECT_LOAD_FLAG as u32;
const TT_CLIENT_REDIRECT_FLAG: u32 = cef_transition_type_t::TT_CLIENT_REDIRECT_FLAG as u32;
const TT_SERVER_REDIRECT_FLAG: u32 = cef_transition_type_t::TT_SERVER_REDIRECT_FLAG as u32;

/// Non-blocking navigation URL validation (syntax/scheme/host + cached DNS/IP literal only).
/// Returns `Ok(normalized_url)` when allowed or awaiting async DNS resolution in `on_before_resource_load`.
pub(crate) fn validate_navigation_url_nonblocking(raw: &str) -> Result<String, String> {
    if raw == "about:blank" {
        return Ok("about:blank".to_string());
    }
    let norm = normalize_preview_url(raw)?;
    match check_dns_cached_or_literal(&norm.host, norm.is_localhost) {
        Some(Err(err)) => Err(err),
        Some(Ok(())) => Ok(norm.url),
        None => {
            prefetch_dns(norm.host);
            Ok(norm.url)
        }
    }
}

#[derive(Debug)]
enum UrlPolicyVerdict {
    Allow,
    NeedsAsyncDns(String),
    Deny(String),
}

fn check_navigation_policy(
    raw: &str,
    current_is_localhost: bool,
    current_is_external: bool,
    renderer_initiated: bool,
) -> UrlPolicyVerdict {
    if raw == "about:blank" {
        return UrlPolicyVerdict::Allow;
    }
    let norm = match normalize_preview_url(raw) {
        Ok(n) => n,
        Err(err) => return UrlPolicyVerdict::Deny(err),
    };
    if norm.is_localhost && !current_is_localhost && current_is_external && renderer_initiated {
        return UrlPolicyVerdict::Deny(
            "External page cannot initiate navigation to localhost".to_string(),
        );
    }
    verdict_from_dns(norm)
}

fn check_subresource_policy(raw: &str, initiator_is_localhost: bool) -> UrlPolicyVerdict {
    let trimmed = raw.trim();
    if trimmed == "about:blank"
        || trimmed == "about:srcdoc"
        || trimmed.starts_with("data:")
        || trimmed.starts_with("blob:")
    {
        return UrlPolicyVerdict::Allow;
    }
    let parsed = match normalize_preview_url(trimmed) {
        Ok(n) => n,
        Err(err) => return UrlPolicyVerdict::Deny(err),
    };
    if parsed.is_localhost && !initiator_is_localhost {
        return UrlPolicyVerdict::Deny(
            "External page cannot access localhost subresources".to_string(),
        );
    }
    verdict_from_dns(parsed)
}

fn verdict_from_dns(norm: NormalizedPreviewUrl) -> UrlPolicyVerdict {
    match check_dns_cached_or_literal(&norm.host, norm.is_localhost) {
        Some(Ok(())) => UrlPolicyVerdict::Allow,
        Some(Err(err)) => UrlPolicyVerdict::Deny(err),
        None => UrlPolicyVerdict::NeedsAsyncDns(norm.host),
    }
}

#[cfg(test)]
pub(crate) fn validate_subresource_url(raw: &str, main_is_localhost: bool) -> Result<(), String> {
    let trimmed = raw.trim();
    if trimmed == "about:blank"
        || trimmed == "about:srcdoc"
        || trimmed.starts_with("data:")
        || trimmed.starts_with("blob:")
    {
        return Ok(());
    }
    let parsed = normalize_preview_url(trimmed)?;
    if parsed.is_localhost && !main_is_localhost {
        return Err("External page cannot access localhost subresources".to_string());
    }
    check_dns_rebinding_guard(&parsed.host, parsed.is_localhost)?;
    Ok(())
}

fn initiator_str_is_localhost(raw: &str) -> Option<bool> {
    let trimmed = raw.trim();
    if trimmed == "null" {
        return Some(false);
    }
    if trimmed.is_empty() || trimmed == "about:blank" {
        return None;
    }
    Some(normalize_preview_url(trimmed).is_ok_and(|n| n.is_localhost))
}

fn initiator_string_is_localhost(initiator: Option<&cef::CefString>) -> Option<bool> {
    let raw = initiator.map(ToString::to_string)?;
    initiator_str_is_localhost(&raw)
}

pub(crate) fn is_url_external(raw: &str) -> bool {
    let trimmed = raw.trim();
    !trimmed.is_empty()
        && trimmed != "about:blank"
        && normalize_preview_url(trimmed).is_ok_and(|n| !n.is_localhost)
}

pub(crate) fn is_renderer_initiated_transition(
    method: &str,
    raw: u32,
    browser_history_nav_active: bool,
) -> bool {
    if method.eq_ignore_ascii_case("POST") {
        return true;
    }
    // Check redirects before `TT_DIRECT_LOAD_FLAG` because a direct `load_url` that
    // redirects retains `TT_DIRECT_LOAD_FLAG` in Chromium's transition bitmask.
    if (raw & (TT_CLIENT_REDIRECT_FLAG | TT_SERVER_REDIRECT_FLAG)) != 0 {
        return true;
    }
    if (raw & TT_FORWARD_BACK_FLAG) != 0 {
        return !browser_history_nav_active;
    }
    if (raw & TT_DIRECT_LOAD_FLAG) != 0 {
        return false;
    }
    let source = raw & TT_SOURCE_MASK;
    source == TT_LINK || source == TT_FORM_SUBMIT
}

fn is_renderer_initiated_request(req: &Request, browser_history_nav_active: bool) -> bool {
    let method = cef::CefString::from(&req.method()).to_string();
    let raw = req.transition_type().get_raw();
    is_renderer_initiated_transition(&method, raw, browser_history_nav_active)
}

fn session_nav_flags(
    shared: &Arc<Mutex<SharedState>>,
    preview_id: &str,
    browser_gen: u64,
) -> (bool, bool, Option<String>) {
    let now = Instant::now();
    shared
        .lock()
        .ok()
        .and_then(|s| {
            let sess = s.sessions.get(preview_id)?;
            if sess.browser_gen != browser_gen {
                return None;
            }
            Some((
                sess.is_browser_history_nav_active(now),
                sess.opener_is_external,
                sess.requested_url.clone(),
            ))
        })
        .unwrap_or((false, false, None))
}

fn is_current_doc_external(browser: Option<&Browser>, main_is_localhost: bool) -> bool {
    if main_is_localhost {
        return false;
    }
    let Some(url) = browser
        .and_then(|b| b.main_frame())
        .map(|f| cef::CefString::from(&f.url()).to_string())
        .filter(|u| !u.is_empty() && u != "about:blank")
    else {
        return false;
    };
    normalize_preview_url(&url).is_ok_and(|n| !n.is_localhost)
}

fn resource_type_label(rt: ResourceType) -> &'static str {
    if rt == ResourceType::MAIN_FRAME {
        "document"
    } else if rt == ResourceType::SUB_FRAME {
        "iframe"
    } else if rt == ResourceType::STYLESHEET {
        "stylesheet"
    } else if rt == ResourceType::SCRIPT {
        "script"
    } else if rt == ResourceType::IMAGE {
        "image"
    } else if rt == ResourceType::FONT_RESOURCE {
        "font"
    } else if rt == ResourceType::XHR {
        "xhr"
    } else if rt == ResourceType::MEDIA {
        "media"
    } else if rt == ResourceType::WORKER {
        "worker"
    } else if rt == ResourceType::SHARED_WORKER {
        "shared_worker"
    } else if rt == ResourceType::SERVICE_WORKER {
        "service_worker"
    } else if rt == ResourceType::PREFETCH {
        "prefetch"
    } else if rt == ResourceType::FAVICON {
        "favicon"
    } else if rt == ResourceType::PING {
        "ping"
    } else if rt == ResourceType::CSP_REPORT {
        "csp"
    } else {
        "other"
    }
}

fn termination_status_label(status: TerminationStatus) -> &'static str {
    if status == TerminationStatus::ABNORMAL_TERMINATION {
        "abnormal_termination"
    } else if status == TerminationStatus::PROCESS_WAS_KILLED {
        "killed"
    } else if status == TerminationStatus::PROCESS_CRASHED {
        "crashed"
    } else if status == TerminationStatus::PROCESS_OOM {
        "oom"
    } else if status == TerminationStatus::LAUNCH_FAILED {
        "launch_failed"
    } else if status == TerminationStatus::INTEGRITY_FAILURE {
        "integrity_failure"
    } else if status == TerminationStatus::EVICTED_FOR_MEMORY {
        "evicted_for_memory"
    } else {
        "unknown"
    }
}

fn should_track_in_flight(rt: ResourceType, url: &str) -> bool {
    if url.is_empty()
        || url == "about:blank"
        || url == "about:srcdoc"
        || url.starts_with("data:")
        || url.starts_with("blob:")
        || url.starts_with("ws:")
        || url.starts_with("wss:")
    {
        return false;
    }
    rt != ResourceType::PING
        && rt != ResourceType::FAVICON
        && rt != ResourceType::CSP_REPORT
        && rt != ResourceType::PREFETCH
        && rt != ResourceType::MEDIA
}

fn apply_verdict(
    verdict: UrlPolicyVerdict,
    callback: Option<&mut Callback>,
    deny_ctx: Option<DnsDenyContext>,
    net_track: Option<NetTrackStart>,
) -> ReturnValue {
    match verdict {
        UrlPolicyVerdict::Allow => {
            if let Some(track) = net_track
                && let Ok(mut guard) = track.tracker.lock()
            {
                guard.record_start(&track.preview_id, &track.url, Instant::now());
            }
            ReturnValue::CONTINUE
        }
        UrlPolicyVerdict::Deny(_) => ReturnValue::CANCEL,
        UrlPolicyVerdict::NeedsAsyncDns(host) => {
            if let Some(cb) = callback {
                let overflow_ctx = deny_ctx.as_ref().map(|c| {
                    (
                        Arc::clone(&c.shared),
                        Arc::clone(&c.preview_id),
                        c.browser_gen,
                        c.url.clone(),
                    )
                });
                let overflow_track = net_track.clone();
                if let Some(track) = &net_track
                    && let Ok(mut guard) = track.tracker.lock()
                {
                    guard.record_start(&track.preview_id, &track.url, Instant::now());
                }
                if resolve_async(host.clone(), cb.clone(), deny_ctx, net_track) {
                    ReturnValue::CONTINUE_ASYNC
                } else {
                    if let Some(track) = overflow_track
                        && let Ok(mut guard) = track.tracker.lock()
                    {
                        guard.record_finish(&track.preview_id, &track.url);
                    }
                    if let Some((shared, preview_id, browser_gen, url)) = overflow_ctx
                        && let Ok(s) = shared.lock()
                        && s.sessions
                            .get(preview_id.as_ref())
                            .is_some_and(|sess| sess.browser_gen == browser_gen)
                    {
                        s.emit_error(
                            &preview_id,
                            PreviewErrorSource::Load,
                            &format!("Blocked navigation: DNS lookup queue saturated for {host}"),
                            Some(&url),
                        );
                    }
                    ReturnValue::CANCEL
                }
            } else {
                ReturnValue::CANCEL
            }
        }
    }
}

wrap_resource_request_handler! {
    struct SeltResourceRequestHandler {
        preview_id: Arc<str>,
        browser_gen: u64,
        main_is_localhost: Arc<AtomicBool>,
        initiator_is_localhost: Option<bool>,
        shared: Arc<Mutex<SharedState>>,
        net_tracker: Arc<Mutex<InFlightNetTracker>>,
    }

    impl ResourceRequestHandler {
        fn on_before_resource_load(
            &self,
            browser: Option<&mut Browser>,
            _frame: Option<&mut Frame>,
            request: Option<&mut Request>,
            callback: Option<&mut Callback>,
        ) -> ReturnValue {
            let Some(req) = request else {
                return ReturnValue::CANCEL;
            };
            let url = cef::CefString::from(&req.url()).to_string();
            let rt = req.resource_type();
            let net_track = should_track_in_flight(rt, &url).then(|| NetTrackStart {
                tracker: Arc::clone(&self.net_tracker),
                preview_id: Arc::clone(&self.preview_id),
                url: url.clone(),
            });
            let is_main_frame_req = matches!(
                rt,
                ResourceType::MAIN_FRAME | ResourceType::NAVIGATION_PRELOAD_MAIN_FRAME
            );
            let main_local = self.main_is_localhost.load(Ordering::Acquire);
            let (verdict, deny_ctx) = if is_main_frame_req {
                let (history_active, opener_ext, requested_url) =
                    session_nav_flags(&self.shared, &self.preview_id, self.browser_gen);
                let req_ext = requested_url.as_deref().is_some_and(is_url_external);
                let current_ext =
                    opener_ext || req_ext || is_current_doc_external(browser.as_deref(), main_local);
                let effective_main_local = main_local && !req_ext;
                let renderer_init = is_renderer_initiated_request(req, history_active);
                let v = check_navigation_policy(&url, effective_main_local, current_ext, renderer_init);
                let ctx = Some(DnsDenyContext {
                    preview_id: Arc::clone(&self.preview_id),
                    browser_gen: self.browser_gen,
                    url,
                    shared: Arc::clone(&self.shared),
                });
                (v, ctx)
            } else {
                let init_local = self.initiator_is_localhost.unwrap_or(main_local);
                (check_subresource_policy(&url, init_local), None)
            };
            apply_verdict(verdict, callback, deny_ctx, net_track)
        }

        fn on_resource_redirect(
            &self,
            browser: Option<&mut Browser>,
            frame: Option<&mut Frame>,
            request: Option<&mut Request>,
            _response: Option<&mut Response>,
            new_url: Option<&mut cef::CefString>,
        ) {
            let Some(new_url) = new_url else {
                return;
            };
            let target = new_url.to_string();
            let is_main_frame_req = frame.as_ref().is_none_or(|f| f.is_main() != 0)
                && request.as_ref().is_none_or(|r| {
                    matches!(
                        r.resource_type(),
                        ResourceType::MAIN_FRAME | ResourceType::NAVIGATION_PRELOAD_MAIN_FRAME
                    )
                });
            let main_local = self.main_is_localhost.load(Ordering::Acquire);
            let verdict = if is_main_frame_req {
                let (history_active, opener_ext, _) =
                    session_nav_flags(&self.shared, &self.preview_id, self.browser_gen);
                let redirecting_ext = request
                    .as_ref()
                    .is_some_and(|r| is_url_external(&cef::CefString::from(&r.url()).to_string()));
                let effective_main_local = main_local && !redirecting_ext;
                let current_ext = redirecting_ext
                    || opener_ext
                    || is_current_doc_external(browser.as_deref(), effective_main_local);
                let renderer_init = request
                    .as_ref()
                    .is_some_and(|r| is_renderer_initiated_request(r, history_active));
                check_navigation_policy(
                    &target,
                    effective_main_local,
                    current_ext,
                    redirecting_ext || renderer_init || current_ext,
                )
            } else {
                let init_local = self.initiator_is_localhost.unwrap_or(main_local);
                check_subresource_policy(&target, init_local)
            };
            let old_url = request
                .as_ref()
                .map(|r| cef::CefString::from(&r.url()).to_string());
            if let Some(prev) = old_url
                && let Ok(mut guard) = self.net_tracker.lock()
            {
                // Always close out the pre-redirect URL: allowed/async hops re-enter
                // `on_before_resource_load` with the target URL, and denied redirects cancel.
                guard.record_finish(&self.preview_id, &prev);
            }
            match verdict {
                UrlPolicyVerdict::Allow => {}
                UrlPolicyVerdict::NeedsAsyncDns(host) => {
                    // Kick off async resolution; `on_before_resource_load` gates the redirected hop.
                    prefetch_dns(host);
                }
                UrlPolicyVerdict::Deny(err) => {
                    if let Ok(shared) = self.shared.lock()
                        && shared
                            .sessions
                            .get(self.preview_id.as_ref())
                            .is_some_and(|sess| sess.browser_gen == self.browser_gen)
                    {
                        shared.emit_error(
                            &self.preview_id,
                            PreviewErrorSource::Load,
                            &format!("Blocked redirect target: {err}"),
                            Some(&target),
                        );
                    }
                    let _ = new_url.try_set("chrome-error://blocked");
                }
            }
        }

        fn on_protocol_execution(
            &self,
            _browser: Option<&mut Browser>,
            _frame: Option<&mut Frame>,
            _request: Option<&mut Request>,
            allow_os_execution: Option<&mut ::std::os::raw::c_int>,
        ) {
            if let Some(allow) = allow_os_execution {
                *allow = 0;
            }
        }

        fn on_resource_load_complete(
            &self,
            _browser: Option<&mut Browser>,
            frame: Option<&mut Frame>,
            request: Option<&mut Request>,
            response: Option<&mut Response>,
            status: UrlrequestStatus,
            received_content_length: i64,
        ) {
            let Some(req) = request else {
                return;
            };
            let url = cef::CefString::from(&req.url()).to_string();
            if url == "about:blank"
                || url == "about:srcdoc"
                || url.starts_with("data:")
                || url.starts_with("blob:")
            {
                return;
            }
            if let Ok(mut guard) = self.net_tracker.lock() {
                guard.record_finish(&self.preview_id, &url);
            }
            let method = cef::CefString::from(&req.method()).to_string();
            let rt = req.resource_type();
            let rt_label = resource_type_label(rt);
            let code = response
                .as_ref()
                .map(|r| r.status())
                .filter(|&c| c > 0)
                .map(|c| c as u16);
            let is_failed = status == UrlrequestStatus::FAILED || status == UrlrequestStatus::CANCELED;
            let bytes_part = if received_content_length >= 0 {
                format!("{received_content_length}B")
            } else {
                String::new()
            };
            let note_str = match (is_failed, bytes_part.is_empty()) {
                (true, true) => format!("request failed [{rt_label}]"),
                (true, false) => format!("request failed [{rt_label}, {bytes_part}]"),
                (false, true) => format!("[{rt_label}]"),
                (false, false) => format!("[{rt_label}, {bytes_part}]"),
            };
            let line = format_preview_network_log_line(&method, &url, code, Some(&note_str));
            if let Ok(shared) = self.shared.lock()
                && shared
                    .sessions
                    .get(self.preview_id.as_ref())
                    .is_some_and(|sess| sess.browser_gen == self.browser_gen)
            {
                shared.emit(BrowserEngineEvent::NetworkLog {
                    preview_id: self.preview_id.to_string(),
                    line,
                    status: code,
                });
                let is_main = frame.as_ref().is_some_and(|f| f.is_main() != 0);
                let is_xhr = rt == ResourceType::XHR;
                if let Some(c) = code
                    && c >= 400
                    && (is_main || is_xhr)
                {
                    shared.emit(BrowserEngineEvent::Error {
                        preview_id: self.preview_id.to_string(),
                        line: format_preview_error_line(
                            PreviewErrorSource::Network,
                            if is_xhr {
                                "HTTP fetch/XHR error response"
                            } else {
                                "HTTP error response"
                            },
                            Some(&url),
                            Some(c),
                        ),
                    });
                } else if is_failed && is_xhr {
                    shared.emit(BrowserEngineEvent::Error {
                        preview_id: self.preview_id.to_string(),
                        line: format_preview_error_line(
                            PreviewErrorSource::Network,
                            "fetch/XHR request failed",
                            Some(&url),
                            None,
                        ),
                    });
                }
            }
        }
    }
}

// Context-level resource handler for requests without a `Browser` (Service Workers, Shared Workers).
wrap_resource_request_handler! {
    struct SeltContextResourceRequestHandler {
        initiator_is_localhost: bool,
    }

    impl ResourceRequestHandler {
        fn on_before_resource_load(
            &self,
            _browser: Option<&mut Browser>,
            _frame: Option<&mut Frame>,
            request: Option<&mut Request>,
            callback: Option<&mut Callback>,
        ) -> ReturnValue {
            let Some(req) = request else {
                return ReturnValue::CANCEL;
            };
            let url = cef::CefString::from(&req.url()).to_string();
            let verdict = check_subresource_policy(&url, self.initiator_is_localhost);
            apply_verdict(verdict, callback, None, None)
        }

        fn on_resource_redirect(
            &self,
            _browser: Option<&mut Browser>,
            _frame: Option<&mut Frame>,
            _request: Option<&mut Request>,
            _response: Option<&mut Response>,
            new_url: Option<&mut cef::CefString>,
        ) {
            let Some(new_url) = new_url else {
                return;
            };
            let target = new_url.to_string();
            match check_subresource_policy(&target, self.initiator_is_localhost) {
                UrlPolicyVerdict::Allow => {}
                UrlPolicyVerdict::NeedsAsyncDns(host) => prefetch_dns(host),
                UrlPolicyVerdict::Deny(_) => {
                    let _ = new_url.try_set("chrome-error://blocked");
                }
            }
        }

        fn on_protocol_execution(
            &self,
            _browser: Option<&mut Browser>,
            _frame: Option<&mut Frame>,
            _request: Option<&mut Request>,
            allow_os_execution: Option<&mut ::std::os::raw::c_int>,
        ) {
            if let Some(allow) = allow_os_execution {
                *allow = 0;
            }
        }
    }
}

wrap_request_context_handler! {
    struct SeltRequestContextHandler;

    impl RequestContextHandler {
        fn resource_request_handler(
            &self,
            _browser: Option<&mut Browser>,
            _frame: Option<&mut Frame>,
            _request: Option<&mut Request>,
            _is_navigation: ::std::os::raw::c_int,
            _is_download: ::std::os::raw::c_int,
            request_initiator: Option<&cef::CefString>,
            _disable_default_handling: Option<&mut ::std::os::raw::c_int>,
        ) -> Option<ResourceRequestHandler> {
            // Fail closed: if initiator is unknown/opaque, treat as non-localhost.
            let init_local = initiator_string_is_localhost(request_initiator).unwrap_or(false);
            Some(SeltContextResourceRequestHandler::new(init_local))
        }
    }
}

pub(crate) fn create_request_context_handler() -> RequestContextHandler {
    SeltRequestContextHandler::new()
}

wrap_request_handler! {
    pub(crate) struct SeltRequestHandler {
        preview_id: Arc<str>,
        browser_gen: u64,
        main_is_localhost: Arc<AtomicBool>,
        shared: Arc<Mutex<SharedState>>,
        net_tracker: Arc<Mutex<InFlightNetTracker>>,
    }

    impl RequestHandler {
        fn on_before_browse(
            &self,
            browser: Option<&mut Browser>,
            frame: Option<&mut Frame>,
            request: Option<&mut Request>,
            _user_gesture: ::std::os::raw::c_int,
            is_redirect: ::std::os::raw::c_int,
        ) -> ::std::os::raw::c_int {
            let Some(req) = request else {
                return 0;
            };
            let url = cef::CefString::from(&req.url()).to_string();
            let is_subframe = frame.as_ref().is_some_and(|f| f.is_main() == 0);
            let main_local = self.main_is_localhost.load(Ordering::Acquire);
            let verdict = if is_subframe {
                check_subresource_policy(&url, main_local)
            } else {
                let (history_active, opener_ext, requested_url) =
                    session_nav_flags(&self.shared, &self.preview_id, self.browser_gen);
                let req_ext = requested_url.as_deref().is_some_and(is_url_external);
                let effective_main_local = main_local && !req_ext;
                let current_ext = opener_ext
                    || req_ext
                    || is_current_doc_external(browser.as_deref(), effective_main_local);
                let renderer_init =
                    is_renderer_initiated_request(req, history_active) || is_redirect != 0;
                check_navigation_policy(&url, effective_main_local, current_ext, renderer_init)
            };
            match verdict {
                UrlPolicyVerdict::Allow => 0,
                UrlPolicyVerdict::NeedsAsyncDns(host) => {
                    // Never block CEF's UI thread on DNS; `on_before_resource_load` gates asynchronously.
                    prefetch_dns(host);
                    0
                }
                UrlPolicyVerdict::Deny(err) => {
                    if is_redirect == 0
                        && let Ok(shared) = self.shared.lock()
                        && shared
                            .sessions
                            .get(self.preview_id.as_ref())
                            .is_some_and(|sess| sess.browser_gen == self.browser_gen)
                    {
                        shared.emit_error(
                            &self.preview_id,
                            PreviewErrorSource::Load,
                            &err,
                            Some(&url),
                        );
                    }
                    1
                }
            }
        }

        fn on_open_urlfrom_tab(
            &self,
            browser: Option<&mut Browser>,
            _frame: Option<&mut Frame>,
            target_url: Option<&cef::CefString>,
            target_disposition: WindowOpenDisposition,
            user_gesture: ::std::os::raw::c_int,
        ) -> ::std::os::raw::c_int {
            if target_disposition == WindowOpenDisposition::CURRENT_TAB {
                return 0;
            }
            if user_gesture != 0
                && matches!(
                    target_disposition,
                    WindowOpenDisposition::NEW_FOREGROUND_TAB
                        | WindowOpenDisposition::NEW_BACKGROUND_TAB
                        | WindowOpenDisposition::NEW_WINDOW
                        | WindowOpenDisposition::NEW_POPUP
                )
                && let Some(raw_url) = target_url.map(ToString::to_string)
                && let Ok(valid) = validate_navigation_url_nonblocking(&raw_url)
                && valid != "about:blank"
            {
                let live_frame_ext = is_current_doc_external(
                    browser.as_deref(),
                    self.main_is_localhost.load(Ordering::Acquire),
                );
                crate::cef_handlers::open_popup_tab_session(
                    &self.shared,
                    &self.preview_id,
                    self.browser_gen,
                    live_frame_ext,
                    &valid,
                );
            }
            1
        }

        fn resource_request_handler(
            &self,
            _browser: Option<&mut Browser>,
            _frame: Option<&mut Frame>,
            _request: Option<&mut Request>,
            _is_navigation: ::std::os::raw::c_int,
            _is_download: ::std::os::raw::c_int,
            request_initiator: Option<&cef::CefString>,
            _disable_default_handling: Option<&mut ::std::os::raw::c_int>,
        ) -> Option<ResourceRequestHandler> {
            let initiator_is_localhost = initiator_string_is_localhost(request_initiator);
            Some(SeltResourceRequestHandler::new(
                Arc::clone(&self.preview_id),
                self.browser_gen,
                Arc::clone(&self.main_is_localhost),
                initiator_is_localhost,
                Arc::clone(&self.shared),
                Arc::clone(&self.net_tracker),
            ))
        }

        fn on_select_client_certificate(
            &self,
            _browser: Option<&mut Browser>,
            _is_proxy: ::std::os::raw::c_int,
            _host: Option<&cef::CefString>,
            _port: ::std::os::raw::c_int,
            _certificates: Option<&[Option<X509Certificate>]>,
            callback: Option<&mut SelectClientCertificateCallback>,
        ) -> ::std::os::raw::c_int {
            if let Some(cb) = callback {
                cb.select(None);
            }
            1
        }

        fn on_render_process_terminated(
            &self,
            _browser: Option<&mut Browser>,
            status: TerminationStatus,
            _error_code: ::std::os::raw::c_int,
            error_string: Option<&cef::CefString>,
        ) {
            let status_str = termination_status_label(status);
            let detail = error_string
                .map(ToString::to_string)
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| format!("Renderer process terminated ({status_str})"));
            let drained_clears = if let Ok(mut shared) = self.shared.lock() {
                let matches = shared
                    .sessions
                    .get(self.preview_id.as_ref())
                    .is_some_and(|sess| sess.browser_gen == self.browser_gen);
                if !matches {
                    return;
                }
                if let Some(sess) = shared.sessions.get_mut(self.preview_id.as_ref()) {
                    sess.loading = false;
                    sess.pending_url = None;
                    sess.requested_url = None;
                    sess.pending_reload = false;
                    sess.pending_history_fallback = None;
                    sess.pending_history_settle = None;
                    sess.browser_history_nav_until = None;
                    sess.last_progress_pct = None;
                    // Keep `sess.browser` intact so the user can reload or close cleanly.
                }
                shared.emit(BrowserEngineEvent::RenderProcessCrashed {
                    preview_id: self.preview_id.to_string(),
                    status: status_str.to_string(),
                });
                shared.emit_error(&self.preview_id, PreviewErrorSource::Load, &detail, None);
                let drained = shared.purge_session_pending(&self.preview_id, &detail);
                shared.note_activity();
                drained
            } else {
                Vec::new()
            };
            drop(drained_clears);
        }
    }
}

pub(crate) fn create_request_handler(
    preview_id: Arc<str>,
    browser_gen: u64,
    main_is_localhost: Arc<AtomicBool>,
    shared: Arc<Mutex<SharedState>>,
    net_tracker: Arc<Mutex<InFlightNetTracker>>,
) -> RequestHandler {
    SeltRequestHandler::new(
        preview_id,
        browser_gen,
        main_is_localhost,
        shared,
        net_tracker,
    )
}

#[cfg(test)]
mod tests {
    use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
    use std::sync::atomic::AtomicUsize;
    use std::time::{Duration, Instant};

    use super::*;
    use crate::cef_dns::{DNS_CACHE_OK_TTL, DnsGuardCache, check_dns_rebinding_with_resolver};

    #[test]
    fn validates_subresource_ssrf_and_devtools_policy() {
        assert!(
            validate_subresource_url("devtools://devtools/bundled/inspector.html", false).is_err()
        );
        assert!(
            validate_subresource_url("devtools://devtools/bundled/inspector.html", true).is_err()
        );
        assert!(validate_subresource_url("file:///etc/passwd", true).is_err());
        assert!(validate_subresource_url("http://169.254.169.254/latest", true).is_err());

        // IPv4-mapped IPv6 and NAT64 restricted addresses must be blocked.
        assert!(validate_subresource_url("http://[::ffff:127.0.0.1]/admin", true).is_err());
        assert!(validate_subresource_url("http://[::ffff:169.254.169.254]/latest", true).is_err());
        assert!(
            validate_subresource_url("http://[64:ff9b::169.254.169.254]/latest", true).is_err()
        );
        assert!(validate_subresource_url("http://[64:ff9b::127.0.0.1]/admin", true).is_err());

        // External documents must not probe localhost subresources/iframes, while localhost pages can.
        assert!(validate_subresource_url("http://localhost:3000/api", false).is_err());
        assert!(validate_subresource_url("http://127.0.0.1:8080/health", false).is_err());
        assert!(validate_subresource_url("http://localhost:3000/api", true).is_ok());

        // `about:srcdoc` subframes are permitted.
        assert!(validate_subresource_url("about:srcdoc", false).is_ok());
        assert!(validate_subresource_url("about:srcdoc", true).is_ok());

        // Public HTTPS assets (literal IP keeps unit tests offline-deterministic) and
        // inline data/blob URLs stay permitted; unresolved hosts fail closed.
        assert!(validate_subresource_url("https://93.184.216.34/app.js", false).is_ok());
        assert!(validate_subresource_url("https://nonexistent.invalid/app.js", false).is_err());
        assert!(validate_subresource_url("data:image/png;base64,AA==", false).is_ok());
        assert!(validate_subresource_url("blob:https://example.com/1", false).is_ok());
    }

    #[test]
    fn blocks_renderer_initiated_external_to_localhost_navigation() {
        assert!(matches!(
            check_navigation_policy("http://localhost:3000/", false, true, true),
            UrlPolicyVerdict::Deny(_)
        ));
        // Browser-initiated (not renderer-initiated) navigation from external to localhost is allowed.
        assert!(matches!(
            check_navigation_policy("http://localhost:3000/", false, true, false),
            UrlPolicyVerdict::Allow
        ));
        // Already on localhost -> allowed.
        assert!(matches!(
            check_navigation_policy("http://localhost:3000/next", true, false, true),
            UrlPolicyVerdict::Allow
        ));
        // Non-blocking check still lets through valid uncached HTTPS hosts (gates asynchronously).
        assert!(validate_navigation_url_nonblocking("https://93.184.216.34/").is_ok());
        assert!(validate_navigation_url_nonblocking("file:///etc/passwd").is_err());
    }

    #[test]
    fn transition_flags_distinguish_redirects_history_and_direct_loads() {
        // Direct load is browser-initiated unless redirected or POST.
        assert!(!is_renderer_initiated_transition(
            "GET",
            TT_DIRECT_LOAD_FLAG,
            false
        ));
        assert!(is_renderer_initiated_transition(
            "GET",
            TT_DIRECT_LOAD_FLAG | TT_SERVER_REDIRECT_FLAG,
            false
        ));
        assert!(is_renderer_initiated_transition(
            "GET",
            TT_DIRECT_LOAD_FLAG | TT_CLIENT_REDIRECT_FLAG,
            false
        ));
        assert!(is_renderer_initiated_transition(
            "POST",
            TT_DIRECT_LOAD_FLAG,
            false
        ));
        // Forward/back is browser-initiated only when chrome initiated it.
        assert!(is_renderer_initiated_transition(
            "GET",
            TT_FORWARD_BACK_FLAG | TT_DIRECT_LOAD_FLAG,
            false
        ));
        assert!(!is_renderer_initiated_transition(
            "GET",
            TT_FORWARD_BACK_FLAG | TT_DIRECT_LOAD_FLAG,
            true
        ));
        // Redirects override even browser-initiated history nav.
        assert!(is_renderer_initiated_transition(
            "GET",
            TT_FORWARD_BACK_FLAG | TT_SERVER_REDIRECT_FLAG,
            true
        ));
        // Link and form submit without direct load are renderer-initiated.
        assert!(is_renderer_initiated_transition("GET", TT_LINK, false));
        assert!(is_renderer_initiated_transition(
            "GET",
            TT_FORM_SUBMIT,
            false
        ));
        // `null` opaque initiator fails closed as non-localhost.
        assert_eq!(initiator_str_is_localhost("null"), Some(false));
        assert_eq!(initiator_str_is_localhost(""), None);
        assert_eq!(initiator_str_is_localhost("about:blank"), None);
        assert_eq!(
            initiator_str_is_localhost("http://localhost:3000"),
            Some(true)
        );
        assert_eq!(
            initiator_str_is_localhost("https://example.com"),
            Some(false)
        );
    }

    #[test]
    fn dns_guard_blocks_ipv4_mapped_and_nat64_rebinding_answers() {
        let cache = Mutex::new(DnsGuardCache::new(
            16,
            Duration::from_secs(30),
            Duration::from_secs(5),
        ));
        let now = Instant::now();

        let mapped_loopback: IpAddr = IpAddr::V6("::ffff:127.0.0.1".parse::<Ipv6Addr>().unwrap());
        let mapped_imds: IpAddr = IpAddr::V6("::ffff:169.254.169.254".parse::<Ipv6Addr>().unwrap());
        let nat64_imds: IpAddr = IpAddr::V6("64:ff9b::a9fe:a9fe".parse::<Ipv6Addr>().unwrap());
        let public_v4: IpAddr = IpAddr::V4(Ipv4Addr::new(93, 184, 216, 34));

        assert!(
            check_dns_rebinding_with_resolver(&cache, "rebind-v6-loop.test", false, now, |_| {
                Ok(vec![mapped_loopback])
            })
            .is_err()
        );
        assert!(
            check_dns_rebinding_with_resolver(&cache, "rebind-v6-imds.test", false, now, |_| {
                Ok(vec![public_v4, mapped_imds])
            })
            .is_err()
        );
        assert!(
            check_dns_rebinding_with_resolver(&cache, "rebind-nat64.test", false, now, |_| {
                Ok(vec![nat64_imds])
            })
            .is_err()
        );
        assert!(
            check_dns_rebinding_with_resolver(&cache, "empty-answer.test", false, now, |_| {
                Ok(Vec::new())
            })
            .is_err()
        );
    }

    #[test]
    fn dns_guard_ok_ttl_is_tightened_against_rebinding() {
        assert_eq!(DNS_CACHE_OK_TTL, Duration::from_secs(2));
    }

    #[test]
    fn dns_guard_caches_with_ttl_and_bounded_capacity() {
        let cache = Mutex::new(DnsGuardCache::new(
            2,
            Duration::from_secs(30),
            Duration::from_secs(5),
        ));
        let lookups = AtomicUsize::new(0);
        let public_ip = IpAddr::V4(Ipv4Addr::new(93, 184, 216, 34));
        let t0 = Instant::now();

        let resolve_ok = |_: &str| {
            lookups.fetch_add(1, Ordering::Relaxed);
            Ok(vec![public_ip])
        };

        assert!(
            check_dns_rebinding_with_resolver(&cache, "CDN.Example.COM", false, t0, resolve_ok)
                .is_ok()
        );
        assert_eq!(lookups.load(Ordering::Relaxed), 1);

        // Case-insensitive cache hit within TTL avoids resolver syscall.
        assert!(
            check_dns_rebinding_with_resolver(
                &cache,
                "cdn.example.com",
                false,
                t0 + Duration::from_secs(10),
                resolve_ok,
            )
            .is_ok()
        );
        assert_eq!(lookups.load(Ordering::Relaxed), 1);

        // Expired entry re-resolves.
        assert!(
            check_dns_rebinding_with_resolver(
                &cache,
                "cdn.example.com",
                false,
                t0 + Duration::from_secs(31),
                resolve_ok,
            )
            .is_ok()
        );
        assert_eq!(lookups.load(Ordering::Relaxed), 2);

        // Bounded capacity evicts oldest entry when full.
        assert!(
            check_dns_rebinding_with_resolver(
                &cache,
                "b.example.com",
                false,
                t0 + Duration::from_secs(32),
                resolve_ok,
            )
            .is_ok()
        );
        assert!(
            check_dns_rebinding_with_resolver(
                &cache,
                "c.example.com",
                false,
                t0 + Duration::from_secs(33),
                resolve_ok,
            )
            .is_ok()
        );
        assert_eq!(cache.lock().unwrap().entries.len(), 2);
        assert!(
            !cache
                .lock()
                .unwrap()
                .entries
                .contains_key("cdn.example.com")
        );

        // IP literals bypass resolver and cache completely.
        assert!(
            check_dns_rebinding_with_resolver(
                &cache,
                "[::ffff:127.0.0.1]",
                false,
                t0 + Duration::from_secs(34),
                resolve_ok,
            )
            .is_err()
        );
        assert_eq!(lookups.load(Ordering::Relaxed), 4);
        assert_eq!(cache.lock().unwrap().entries.len(), 2);
    }
}
