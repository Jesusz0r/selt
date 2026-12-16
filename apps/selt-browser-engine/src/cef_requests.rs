//! CEF navigation, subresource SSRF policy, and HTTP request logging handlers.

#![cfg(feature = "cef")]

use std::sync::{Arc, Mutex};

use cef::rc::Rc;
use cef::{
    Browser, Callback, Frame, ImplBrowser, ImplFrame, ImplRequest, ImplRequestHandler,
    ImplResourceRequestHandler, ImplResponse, Request, RequestHandler, ResourceRequestHandler,
    ResourceType, Response, ReturnValue, UrlrequestStatus, WrapRequestHandler,
    WrapResourceRequestHandler, wrap_request_handler, wrap_resource_request_handler,
};
use selt_shared::web_preview::{
    BrowserEngineEvent, PreviewErrorSource, format_preview_error_line,
    format_preview_network_log_line, normalize_preview_url,
};

use crate::cef_state::SharedState;

fn is_private_or_loopback_ip(ip: std::net::IpAddr) -> bool {
    match ip {
        std::net::IpAddr::V4(v4) => {
            v4.is_loopback()
                || v4.is_private()
                || v4.is_link_local()
                || v4.is_unspecified()
                || v4.is_broadcast()
                || (v4.octets()[0] == 100 && (v4.octets()[1] & 0b1100_0000) == 64)
        }
        std::net::IpAddr::V6(v6) => {
            v6.is_loopback()
                || v6.is_unspecified()
                || ((v6.segments()[0] & 0xfe00) == 0xfc00)
                || ((v6.segments()[0] & 0xffc0) == 0xfe80)
        }
    }
}

fn check_dns_rebinding_guard(host: &str, is_localhost: bool) -> Result<(), String> {
    if is_localhost {
        return Ok(());
    }
    use std::net::ToSocketAddrs as _;
    let Ok(addrs) = (host, 443u16).to_socket_addrs() else {
        return Err(format!("Blocked navigation: DNS lookup failed for {host}"));
    };
    for addr in addrs {
        if is_private_or_loopback_ip(addr.ip()) {
            return Err(format!(
                "Blocked DNS rebinding to private/loopback IP for {host}"
            ));
        }
    }
    Ok(())
}

pub(crate) fn validate_navigation_url(raw: &str) -> Result<String, String> {
    if raw == "about:blank" {
        return Ok("about:blank".to_string());
    }
    let norm = normalize_preview_url(raw)?;
    check_dns_rebinding_guard(&norm.host, norm.is_localhost)?;
    Ok(norm.url)
}

pub(crate) fn validate_subresource_url(raw: &str, main_is_localhost: bool) -> Result<(), String> {
    let trimmed = raw.trim();
    if trimmed == "about:blank" || trimmed.starts_with("data:") || trimmed.starts_with("blob:") {
        return Ok(());
    }
    let parsed = normalize_preview_url(trimmed)?;
    if parsed.is_localhost && !main_is_localhost {
        return Err("External page cannot access localhost subresources".to_string());
    }
    check_dns_rebinding_guard(&parsed.host, parsed.is_localhost)?;
    Ok(())
}

fn is_main_document_localhost(
    shared: &Arc<Mutex<SharedState>>,
    preview_id: &str,
    browser: Option<&Browser>,
) -> bool {
    if let Some(url) = browser
        .and_then(|b| b.main_frame())
        .map(|f| cef::CefString::from(&f.url()).to_string())
        .filter(|u| !u.is_empty() && u != "about:blank")
    {
        return normalize_preview_url(&url).is_ok_and(|n| n.is_localhost);
    }
    let session_url = shared
        .lock()
        .ok()
        .and_then(|s| s.sessions.get(preview_id).map(|sess| sess.url.clone()));
    session_url
        .filter(|u| !u.is_empty() && u != "about:blank")
        .is_some_and(|u| normalize_preview_url(&u).is_ok_and(|n| n.is_localhost))
}

wrap_resource_request_handler! {
    struct SeltResourceRequestHandler {
        preview_id: String,
        shared: Arc<Mutex<SharedState>>,
    }

    impl ResourceRequestHandler {
        fn on_before_resource_load(
            &self,
            browser: Option<&mut Browser>,
            _frame: Option<&mut Frame>,
            request: Option<&mut Request>,
            _callback: Option<&mut Callback>,
        ) -> ReturnValue {
            let Some(req) = request else {
                return ReturnValue::CONTINUE;
            };
            let url = cef::CefString::from(&req.url()).to_string();
            let is_main_frame_req = matches!(
                req.resource_type(),
                ResourceType::MAIN_FRAME | ResourceType::NAVIGATION_PRELOAD_MAIN_FRAME
            );
            let check = if is_main_frame_req {
                validate_navigation_url(&url).map(|_| ())
            } else {
                let main_is_localhost =
                    is_main_document_localhost(&self.shared, &self.preview_id, browser.as_deref());
                validate_subresource_url(&url, main_is_localhost)
            };
            if check.is_err() {
                return ReturnValue::CANCEL;
            }
            ReturnValue::CONTINUE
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
            let check = if is_main_frame_req {
                validate_navigation_url(&target).map(|_| ())
            } else {
                let main_is_localhost =
                    is_main_document_localhost(&self.shared, &self.preview_id, browser.as_deref());
                validate_subresource_url(&target, main_is_localhost)
            };
            if let Err(err) = check {
                if let Ok(shared) = self.shared.lock() {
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

        fn on_resource_load_complete(
            &self,
            _browser: Option<&mut Browser>,
            frame: Option<&mut Frame>,
            request: Option<&mut Request>,
            response: Option<&mut Response>,
            status: UrlrequestStatus,
            _received_content_length: i64,
        ) {
            let Some(req) = request else {
                return;
            };
            let url = cef::CefString::from(&req.url()).to_string();
            if url == "about:blank" || url.starts_with("data:") || url.starts_with("blob:") {
                return;
            }
            let method = cef::CefString::from(&req.method()).to_string();
            let code = response
                .as_ref()
                .map(|r| r.status())
                .filter(|&c| c > 0)
                .map(|c| c as u16);
            let err_note =
                if status == UrlrequestStatus::FAILED || status == UrlrequestStatus::CANCELED {
                    Some("request failed")
                } else {
                    None
                };
            let line = format_preview_network_log_line(&method, &url, code, err_note);
            if let Ok(shared) = self.shared.lock() {
                shared.emit(BrowserEngineEvent::NetworkLog {
                    preview_id: self.preview_id.clone(),
                    line,
                    status: code,
                });
                let is_main = frame.as_ref().is_some_and(|f| f.is_main() != 0);
                if let Some(c) = code
                    && c >= 400
                    && is_main
                {
                    shared.emit(BrowserEngineEvent::Error {
                        preview_id: self.preview_id.clone(),
                        line: format_preview_error_line(
                            PreviewErrorSource::Network,
                            "HTTP error response",
                            Some(&url),
                            Some(c),
                        ),
                    });
                }
            }
        }
    }
}

wrap_request_handler! {
    pub(crate) struct SeltRequestHandler {
        preview_id: String,
        shared: Arc<Mutex<SharedState>>,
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
            let check = if is_subframe {
                let main_is_localhost =
                    is_main_document_localhost(&self.shared, &self.preview_id, browser.as_deref());
                validate_subresource_url(&url, main_is_localhost)
            } else {
                validate_navigation_url(&url).map(|_| ())
            };
            if let Err(err) = check {
                if is_redirect == 0
                    && let Ok(shared) = self.shared.lock()
                {
                    shared.emit_error(
                        &self.preview_id,
                        PreviewErrorSource::Load,
                        &err,
                        Some(&url),
                    );
                }
                return 1;
            }
            0
        }

        fn resource_request_handler(
            &self,
            _browser: Option<&mut Browser>,
            _frame: Option<&mut Frame>,
            _request: Option<&mut Request>,
            _is_navigation: ::std::os::raw::c_int,
            _is_download: ::std::os::raw::c_int,
            _request_initiator: Option<&cef::CefString>,
            _disable_default_handling: Option<&mut ::std::os::raw::c_int>,
        ) -> Option<ResourceRequestHandler> {
            Some(SeltResourceRequestHandler::new(
                self.preview_id.clone(),
                Arc::clone(&self.shared),
            ))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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

        // External documents must not probe localhost subresources/iframes, while localhost pages can.
        assert!(validate_subresource_url("http://localhost:3000/api", false).is_err());
        assert!(validate_subresource_url("http://127.0.0.1:8080/health", false).is_err());
        assert!(validate_subresource_url("http://localhost:3000/api", true).is_ok());

        // Public HTTPS assets (literal IP keeps unit tests offline-deterministic) and
        // inline data/blob URLs stay permitted; unresolved hosts fail closed.
        assert!(validate_subresource_url("https://93.184.216.34/app.js", false).is_ok());
        assert!(validate_subresource_url("https://nonexistent.invalid/app.js", false).is_err());
        assert!(validate_subresource_url("data:image/png;base64,AA==", false).is_ok());
        assert!(validate_subresource_url("blob:https://example.com/1", false).is_ok());
    }
}
