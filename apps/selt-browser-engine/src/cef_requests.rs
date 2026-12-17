//! CEF navigation, subresource SSRF policy, and HTTP request logging handlers.

#![cfg(feature = "cef")]

use std::collections::HashMap;
use std::net::IpAddr;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use cef::rc::Rc;
use cef::{
    Browser, Callback, Frame, ImplBrowser, ImplFrame, ImplRequest, ImplRequestHandler,
    ImplResourceRequestHandler, ImplResponse, Request, RequestHandler, ResourceRequestHandler,
    ResourceType, Response, ReturnValue, UrlrequestStatus, WrapRequestHandler,
    WrapResourceRequestHandler, wrap_request_handler, wrap_resource_request_handler,
};
use selt_shared::web_preview::{
    BrowserEngineEvent, PreviewErrorSource, format_preview_error_line,
    format_preview_network_log_line, is_restricted_ip, normalize_preview_url,
};

use crate::cef_state::SharedState;

const DNS_CACHE_OK_TTL: Duration = Duration::from_secs(2);
const DNS_CACHE_ERR_TTL: Duration = Duration::from_secs(5);
const DNS_CACHE_MAX_ENTRIES: usize = 512;

#[derive(Clone)]
struct DnsCacheEntry {
    result: Result<(), String>,
    expires_at: Instant,
    inserted_at: Instant,
}

struct DnsGuardCache {
    entries: HashMap<String, DnsCacheEntry>,
    max_entries: usize,
    ok_ttl: Duration,
    err_ttl: Duration,
}

impl DnsGuardCache {
    fn new(max_entries: usize, ok_ttl: Duration, err_ttl: Duration) -> Self {
        Self {
            entries: HashMap::new(),
            max_entries: max_entries.max(1),
            ok_ttl,
            err_ttl,
        }
    }

    fn get(&mut self, key: &str, now: Instant) -> Option<Result<(), String>> {
        if let Some(entry) = self.entries.get(key) {
            if now < entry.expires_at {
                return Some(entry.result.clone());
            }
            self.entries.remove(key);
        }
        None
    }

    fn insert(&mut self, key: String, result: Result<(), String>, now: Instant) {
        let ttl = if result.is_ok() {
            self.ok_ttl
        } else {
            self.err_ttl
        };
        if !self.entries.contains_key(&key) && self.entries.len() >= self.max_entries {
            self.entries.retain(|_, entry| now < entry.expires_at);
            if self.entries.len() >= self.max_entries
                && let Some(oldest_key) = self
                    .entries
                    .iter()
                    .min_by_key(|(_, entry)| (entry.inserted_at, entry.expires_at))
                    .map(|(k, _)| k.clone())
            {
                self.entries.remove(&oldest_key);
            }
        }
        self.entries.insert(
            key,
            DnsCacheEntry {
                result,
                expires_at: now + ttl,
                inserted_at: now,
            },
        );
    }
}

fn global_dns_cache() -> &'static Mutex<DnsGuardCache> {
    static DNS_CACHE: OnceLock<Mutex<DnsGuardCache>> = OnceLock::new();
    DNS_CACHE.get_or_init(|| {
        Mutex::new(DnsGuardCache::new(
            DNS_CACHE_MAX_ENTRIES,
            DNS_CACHE_OK_TTL,
            DNS_CACHE_ERR_TTL,
        ))
    })
}

fn system_resolve_host(host: &str) -> std::io::Result<Vec<IpAddr>> {
    use std::net::ToSocketAddrs as _;
    Ok((host, 443u16)
        .to_socket_addrs()?
        .map(|addr| addr.ip())
        .collect())
}

fn check_dns_rebinding_with_resolver<F>(
    cache: &Mutex<DnsGuardCache>,
    host: &str,
    is_localhost: bool,
    now: Instant,
    resolve: F,
) -> Result<(), String>
where
    F: FnOnce(&str) -> std::io::Result<Vec<IpAddr>>,
{
    if is_localhost {
        return Ok(());
    }
    let trimmed = host.trim();
    let unbracketed = trimmed
        .strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .unwrap_or(trimmed);
    let unzoned = unbracketed.split('%').next().unwrap_or(unbracketed);

    // Literal IP addresses require no DNS syscall and do not consume cache capacity.
    if let Ok(ip) = unzoned.parse::<IpAddr>() {
        return if is_restricted_ip(ip) {
            Err(format!(
                "Blocked DNS rebinding to private/loopback IP for {host}"
            ))
        } else {
            Ok(())
        };
    }

    let key = unbracketed.to_ascii_lowercase();
    if let Ok(mut guard) = cache.lock()
        && let Some(cached) = guard.get(&key, now)
    {
        return cached;
    }

    // Never hold the cache lock across blocking OS DNS resolution.
    let verdict = match resolve(unbracketed) {
        Ok(ips) if !ips.is_empty() => {
            if ips.into_iter().any(is_restricted_ip) {
                Err(format!(
                    "Blocked DNS rebinding to private/loopback IP for {host}"
                ))
            } else {
                Ok(())
            }
        }
        _ => Err(format!("Blocked navigation: DNS lookup failed for {host}")),
    };

    if let Ok(mut guard) = cache.lock() {
        guard.insert(key, verdict.clone(), now);
    }
    verdict
}

fn check_dns_rebinding_guard(host: &str, is_localhost: bool) -> Result<(), String> {
    check_dns_rebinding_with_resolver(
        global_dns_cache(),
        host,
        is_localhost,
        Instant::now(),
        system_resolve_host,
    )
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
        preview_id: Arc<str>,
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
                    preview_id: self.preview_id.to_string(),
                    line,
                    status: code,
                });
                let is_main = frame.as_ref().is_some_and(|f| f.is_main() != 0);
                if let Some(c) = code
                    && c >= 400
                    && is_main
                {
                    shared.emit(BrowserEngineEvent::Error {
                        preview_id: self.preview_id.to_string(),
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
        preview_id: Arc<str>,
        shared: Arc<Mutex<SharedState>>,
        resource_request_handler: ResourceRequestHandler,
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
            Some(self.resource_request_handler.clone())
        }
    }
}

pub(crate) fn create_request_handler(
    preview_id: Arc<str>,
    shared: Arc<Mutex<SharedState>>,
) -> RequestHandler {
    let resource_request_handler =
        SeltResourceRequestHandler::new(Arc::clone(&preview_id), Arc::clone(&shared));
    SeltRequestHandler::new(preview_id, shared, resource_request_handler)
}

#[cfg(test)]
mod tests {
    use std::net::{Ipv4Addr, Ipv6Addr};
    use std::sync::atomic::{AtomicUsize, Ordering};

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

        // Public HTTPS assets (literal IP keeps unit tests offline-deterministic) and
        // inline data/blob URLs stay permitted; unresolved hosts fail closed.
        assert!(validate_subresource_url("https://93.184.216.34/app.js", false).is_ok());
        assert!(validate_subresource_url("https://nonexistent.invalid/app.js", false).is_err());
        assert!(validate_subresource_url("data:image/png;base64,AA==", false).is_ok());
        assert!(validate_subresource_url("blob:https://example.com/1", false).is_ok());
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
