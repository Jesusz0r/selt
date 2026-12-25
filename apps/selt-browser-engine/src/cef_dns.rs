//! Bounded async DNS rebinding guard and TTL cache for CEF request handlers.
//!
//! Keeps blocking OS DNS lookups off CEF's UI and IO threads.

#![cfg(feature = "cef")]

use std::collections::HashMap;
use std::net::IpAddr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, SyncSender, TrySendError};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread;
use std::time::{Duration, Instant};

use cef::rc::Rc;
use cef::{Callback, ImplCallback, ImplTask, Task, ThreadId, WrapTask, wrap_task};
use selt_shared::web_preview::{PreviewErrorSource, is_restricted_ip};

use crate::cef_state::{InFlightNetTracker, SharedState};

pub(crate) const DNS_CACHE_OK_TTL: Duration = Duration::from_secs(2);
pub(crate) const DNS_CACHE_ERR_TTL: Duration = Duration::from_secs(5);
const DNS_CACHE_MAX_ENTRIES: usize = 512;
const DNS_WORKER_COUNT: usize = 4;
const DNS_QUEUE_CAPACITY: usize = 128;

#[derive(Clone)]
pub(crate) struct DnsCacheEntry {
    result: Result<(), String>,
    expires_at: Instant,
    inserted_at: Instant,
}

pub(crate) struct DnsGuardCache {
    pub(crate) entries: HashMap<String, DnsCacheEntry>,
    max_entries: usize,
    ok_ttl: Duration,
    err_ttl: Duration,
}

impl DnsGuardCache {
    pub(crate) fn new(max_entries: usize, ok_ttl: Duration, err_ttl: Duration) -> Self {
        Self {
            entries: HashMap::new(),
            max_entries: max_entries.max(1),
            ok_ttl,
            err_ttl,
        }
    }

    pub(crate) fn get(&mut self, key: &str, now: Instant) -> Option<Result<(), String>> {
        if let Some(entry) = self.entries.get(key) {
            if now < entry.expires_at {
                return Some(entry.result.clone());
            }
            self.entries.remove(key);
        }
        None
    }

    pub(crate) fn insert(&mut self, key: String, result: Result<(), String>, now: Instant) {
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

pub(crate) fn global_dns_cache() -> &'static Mutex<DnsGuardCache> {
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

fn normalize_dns_host(host: &str) -> (&str, &str) {
    let trimmed = host.trim();
    let unbracketed = trimmed
        .strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .unwrap_or(trimmed);
    let unzoned = unbracketed.split('%').next().unwrap_or(unbracketed);
    (unbracketed, unzoned)
}

/// Non-blocking check for localhost, IP literals, and fresh cache entries.
/// Returns `None` when a blocking OS DNS lookup is required.
pub(crate) fn check_dns_cached_or_literal(
    host: &str,
    is_localhost: bool,
) -> Option<Result<(), String>> {
    if is_localhost {
        return Some(Ok(()));
    }
    let (unbracketed, unzoned) = normalize_dns_host(host);
    if let Ok(ip) = unzoned.parse::<IpAddr>() {
        return Some(if is_restricted_ip(ip) {
            Err(format!(
                "Blocked DNS rebinding to private/loopback IP for {host}"
            ))
        } else {
            Ok(())
        });
    }
    let key = unbracketed.to_ascii_lowercase();
    let now = Instant::now();
    if let Ok(mut guard) = global_dns_cache().lock() {
        return guard.get(&key, now);
    }
    None
}

pub(crate) fn check_dns_rebinding_with_resolver<F>(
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
    let (unbracketed, unzoned) = normalize_dns_host(host);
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

pub(crate) fn check_dns_rebinding_guard(host: &str, is_localhost: bool) -> Result<(), String> {
    check_dns_rebinding_with_resolver(
        global_dns_cache(),
        host,
        is_localhost,
        Instant::now(),
        system_resolve_host,
    )
}

#[derive(Clone)]
pub(crate) struct NetTrackStart {
    pub(crate) tracker: Arc<Mutex<InFlightNetTracker>>,
    pub(crate) preview_id: Arc<str>,
    pub(crate) url: String,
}

#[derive(Clone)]
pub(crate) struct DnsDenyContext {
    pub(crate) preview_id: Arc<str>,
    pub(crate) browser_gen: u64,
    pub(crate) url: String,
    pub(crate) shared: Arc<Mutex<SharedState>>,
}

struct IoCallback(Option<Callback>);

impl IoCallback {
    fn new(cb: Callback) -> Self {
        Self(Some(cb))
    }

    fn take(&mut self) -> Option<Callback> {
        self.0.take()
    }
}

impl Drop for IoCallback {
    fn drop(&mut self) {
        if let Some(cb) = self.0.take() {
            // Every normal path explicitly takes `cb` on `ThreadId::IO` (in
            // `ResumeCallbackTask::execute` or in `resolve_async` on `try_send`
            // error). Any untaken handle reaching `Drop` occurs during shutdown
            // drain, worker unwind, or a torn-down task where releasing off-thread
            // crashes Chromium.
            std::mem::forget(cb);
        }
    }
}

wrap_task! {
    struct ResumeCallbackTask {
        callback: Arc<Mutex<IoCallback>>,
        verdict: Result<(), String>,
        deny_ctx: Option<DnsDenyContext>,
        net_track: Option<NetTrackStart>,
    }

    impl Task {
        fn execute(&self) {
            let Some(cb) = self.callback.lock().ok().and_then(|mut g| g.take()) else {
                return;
            };
            match &self.verdict {
                Ok(()) => {
                    if let Some(track) = &self.net_track
                        && let Ok(mut guard) = track.tracker.lock()
                    {
                        guard.record_start(&track.preview_id, &track.url, Instant::now());
                    }
                    cb.cont();
                }
                Err(err) => {
                    if let Some(ctx) = &self.deny_ctx
                        && let Ok(shared) = ctx.shared.lock()
                        && shared
                            .sessions
                            .get(ctx.preview_id.as_ref())
                            .is_some_and(|sess| sess.browser_gen == ctx.browser_gen)
                    {
                        shared.emit_error(
                            &ctx.preview_id,
                            PreviewErrorSource::Load,
                            err,
                            Some(&ctx.url),
                        );
                    }
                    cb.cancel();
                }
            }
            // `cb` drops right here on `ThreadId::IO`.
        }
    }
}

struct DnsJob {
    host: String,
    callback: Option<IoCallback>,
    deny_ctx: Option<DnsDenyContext>,
    net_track: Option<NetTrackStart>,
}

struct DnsPool {
    tx: SyncSender<DnsJob>,
    rx: Arc<Mutex<Receiver<DnsJob>>>,
}

static DNS_SHUTTING_DOWN: AtomicBool = AtomicBool::new(false);
static DNS_POOL: Mutex<Option<DnsPool>> = Mutex::new(None);

fn dns_worker_tx() -> Option<SyncSender<DnsJob>> {
    if DNS_SHUTTING_DOWN.load(Ordering::Acquire) {
        return None;
    }
    let mut guard = DNS_POOL.lock().ok()?;
    if DNS_SHUTTING_DOWN.load(Ordering::Acquire) {
        return None;
    }
    if let Some(pool) = guard.as_ref() {
        return Some(pool.tx.clone());
    }
    let (tx, rx) = mpsc::sync_channel::<DnsJob>(DNS_QUEUE_CAPACITY);
    let shared_rx = Arc::new(Mutex::new(rx));
    for idx in 0..DNS_WORKER_COUNT {
        let rx_clone = Arc::clone(&shared_rx);
        let _ = thread::Builder::new()
            .name(format!("selt-cef-dns-{idx}"))
            .spawn(move || {
                loop {
                    if DNS_SHUTTING_DOWN.load(Ordering::Acquire) {
                        break;
                    }
                    let job = match rx_clone.lock() {
                        Ok(guard) => guard.recv(),
                        Err(_) => break,
                    };
                    let Ok(job) = job else {
                        break;
                    };
                    if DNS_SHUTTING_DOWN.load(Ordering::Acquire) {
                        // Dropping `job` invokes `IoCallback::drop`, which forgets the
                        // handle so it is never cancelled or released off-thread.
                        break;
                    }
                    let verdict = check_dns_rebinding_guard(&job.host, false);
                    let Some(callback) = job.callback else {
                        continue;
                    };
                    if DNS_SHUTTING_DOWN.load(Ordering::Acquire) {
                        break;
                    }
                    let mut task = ResumeCallbackTask::new(
                        Arc::new(Mutex::new(callback)),
                        verdict,
                        job.deny_ctx,
                        job.net_track,
                    );
                    if cef::post_task(ThreadId::IO, Some(&mut task)) == 0 {
                        // `post_task` fails when CEF's IO thread is tearing down; never call
                        // `callback.cancel()` or drop it from a DNS worker thread.
                        std::mem::forget(task);
                    }
                }
            });
    }
    let cloned = tx.clone();
    *guard = Some(DnsPool { tx, rx: shared_rx });
    Some(cloned)
}

/// Stops accepting new DNS jobs and drains any queued callbacks before `cef::shutdown()`.
pub(crate) fn shutdown_dns_pool() {
    DNS_SHUTTING_DOWN.store(true, Ordering::Release);
    let pool = DNS_POOL.lock().ok().and_then(|mut g| g.take());
    if let Some(pool) = pool {
        drop(pool.tx);
        if let Ok(rx) = pool.rx.try_lock() {
            while rx.try_recv().is_ok() {}
        }
    }
}

/// Enqueues an asynchronous DNS rebinding check for `host` on the bounded worker pool.
/// Returns `true` when enqueued, or `false` when the queue is full or shutting down.
/// The caller must return `ReturnValue::CANCEL` directly when this returns `false`.
pub(crate) fn resolve_async(
    host: String,
    callback: Callback,
    deny_ctx: Option<DnsDenyContext>,
    net_track: Option<NetTrackStart>,
) -> bool {
    let Some(tx) = dns_worker_tx() else {
        return false;
    };
    match tx.try_send(DnsJob {
        host,
        callback: Some(IoCallback::new(callback)),
        deny_ctx,
        net_track,
    }) {
        Ok(()) => true,
        Err(TrySendError::Full(mut job)) | Err(TrySendError::Disconnected(mut job)) => {
            if let Some(mut io_cb) = job.callback.take() {
                drop(io_cb.take());
            }
            false
        }
    }
}

/// Warms the DNS cache for `host` through the bounded worker pool without blocking the caller.
pub(crate) fn prefetch_dns(host: String) {
    let Some(tx) = dns_worker_tx() else {
        return;
    };
    let _ = tx.try_send(DnsJob {
        host,
        callback: None,
        deny_ctx: None,
        net_track: None,
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn host_normalization_and_literal_checks_work() {
        // Verify normalize_dns_host and literal checks are unaffected.
        assert_eq!(normalize_dns_host("  [::1%lo0] "), ("::1%lo0", "::1"));
        assert!(
            check_dns_cached_or_literal("127.0.0.1", false)
                .unwrap()
                .is_err()
        );
        assert!(
            check_dns_cached_or_literal("127.0.0.1", true)
                .unwrap()
                .is_ok()
        );
        assert!(
            check_dns_cached_or_literal("93.184.216.34", false)
                .unwrap()
                .is_ok()
        );
    }
}
