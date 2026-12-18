//! Non-blocking per-tick scheduler for frames, deferred clicks, history fallbacks, and waits.

#![cfg(feature = "cef")]

use std::collections::HashMap;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use cef::{Browser, ImplBrowser, ImplFrame};
use selt_shared::web_preview::BrowserEngineEvent;

use crate::cef_backend::emit_settled_navigated_if_idle;
use crate::cef_dom::DOM_MSG_NAME;
use crate::cef_state::{
    FRAME_MIN_INTERVAL, PendingClearSession, SharedState, browser_for, send_frame_message,
};

const WAIT_PROBE_INTERVAL: Duration = Duration::from_millis(50);
const WAIT_PROBE_STALL_RETRY: Duration = Duration::from_millis(400);
pub(crate) const HISTORY_FALLBACK_SETTLE_DELAY: Duration = Duration::from_millis(120);

pub(crate) const PUMP_MIN_INTERVAL: Duration = Duration::from_millis(1);
pub(crate) const PUMP_ACTIVE_INTERVAL: Duration = Duration::from_millis(4);
pub(crate) const PUMP_ANIMATING_INTERVAL: Duration = Duration::from_millis(8);
pub(crate) const PUMP_COOLDOWN_INTERVAL: Duration = Duration::from_millis(16);
pub(crate) const PUMP_IDLE_INTERVAL: Duration = Duration::from_millis(50);
pub(crate) const PUMP_DEEP_IDLE_INTERVAL: Duration = Duration::from_millis(100);
pub(crate) const PUMP_NO_SESSION_IDLE_INTERVAL: Duration = Duration::from_millis(250);

const ACTIVE_INPUT_WINDOW: Duration = Duration::from_millis(250);
const ACTIVE_PAINT_WINDOW: Duration = Duration::from_millis(250);
const COOLDOWN_WINDOW: Duration = Duration::from_secs(2);
const DEEP_IDLE_AFTER: Duration = Duration::from_secs(10);

/// Computes the maximum wait duration before the next CEF message-loop pump.
/// Incoming IPC commands wake `cmd_rx.recv_timeout` immediately, so idle states
/// can back off cleanly without sacrificing command latency.
pub(crate) fn next_pump_wait(state: &SharedState, now: Instant) -> Duration {
    let mut earliest_deadline: Option<Instant> = None;
    let mut consider_deadline = |deadline: Instant| {
        earliest_deadline = Some(match earliest_deadline {
            Some(cur) => cur.min(deadline),
            None => deadline,
        });
    };

    for sess in state.sessions.values() {
        if sess.closed {
            continue;
        }
        if sess.frame_dirty && !sess.latest_rgba.is_empty() && sess.frame_w > 0 && sess.frame_h > 0
        {
            consider_deadline(sess.last_frame_sent + FRAME_MIN_INTERVAL);
        }
        if let Some(fb) = &sess.pending_history_fallback {
            consider_deadline(fb.deadline);
        }
        if let Some(settle) = sess.pending_history_settle {
            consider_deadline(settle);
        }
    }

    for c in &state.pending_clears {
        if c.done.load(Ordering::Acquire) {
            consider_deadline(now);
        } else {
            consider_deadline(c.deadline);
        }
    }

    for entry in state.pending_dom.values() {
        if let Some(click) = &entry.deferred_click {
            let is_loading = state
                .sessions
                .get(&entry.preview_id)
                .is_some_and(|sess| sess.loading);
            if click.saw_loading && !is_loading {
                consider_deadline(now);
            } else if click.saw_loading {
                consider_deadline(click.max_deadline);
            } else {
                consider_deadline(click.settled_deadline.min(click.max_deadline));
            }
        } else {
            consider_deadline(entry.deadline);
        }
    }

    for w in &state.pending_waits {
        consider_deadline(w.deadline);
        if w.js.is_some() {
            if let Some(sent) = w.probe_sent_at {
                if w.probe_id
                    .as_ref()
                    .is_some_and(|pid| state.wait_probe_results.contains_key(pid))
                {
                    consider_deadline(now);
                } else {
                    consider_deadline(sent + WAIT_PROBE_STALL_RETRY);
                }
            } else {
                consider_deadline(w.next_probe);
            }
        }
    }

    let has_active_session_work = !state.pending_clears.is_empty()
        || state.sessions.values().any(|sess| {
            !sess.closed
                && (sess.loading
                    || sess.browser.is_none()
                    || sess.pending_history_fallback.is_some()
                    || sess.pending_history_settle.is_some())
        });
    let has_pending_dom = !state.pending_dom.is_empty();
    let since_input = now.saturating_duration_since(state.last_input_at);
    let since_paint = now.saturating_duration_since(state.last_paint_at);
    let since_activity = now.saturating_duration_since(state.last_activity_at);

    let base = if has_active_session_work || has_pending_dom || since_input < ACTIVE_INPUT_WINDOW {
        PUMP_ACTIVE_INTERVAL
    } else if since_paint < ACTIVE_PAINT_WINDOW {
        PUMP_ANIMATING_INTERVAL
    } else if since_activity < COOLDOWN_WINDOW {
        PUMP_COOLDOWN_INTERVAL
    } else if state.sessions.values().all(|s| s.closed) && state.pending_waits.is_empty() {
        PUMP_NO_SESSION_IDLE_INTERVAL
    } else if since_activity < DEEP_IDLE_AFTER {
        PUMP_IDLE_INTERVAL
    } else {
        PUMP_DEEP_IDLE_INTERVAL
    };

    let wait = match earliest_deadline {
        Some(deadline) => base.min(deadline.saturating_duration_since(now)),
        None => base,
    };
    wait.max(PUMP_MIN_INTERVAL)
}

pub(crate) fn tick_pending_work(shared: &Arc<Mutex<SharedState>>) {
    let now = Instant::now();

    // 0. Fallback to `history.back()`/`history.forward()` if `browser.go_back/forward` was skipped.
    let history_fallbacks: Vec<(String, Browser, &'static str)> = {
        let Ok(mut s) = shared.lock() else {
            return;
        };
        let mut out = Vec::new();
        for (id, sess) in &mut s.sessions {
            let due = sess
                .pending_history_fallback
                .as_ref()
                .is_some_and(|f| now >= f.deadline);
            if due
                && let Some(fb) = sess.pending_history_fallback.take()
                && sess.url == fb.initial_url
                && let Some(b) = &sess.browser
            {
                sess.pending_history_settle = Some(now + HISTORY_FALLBACK_SETTLE_DELAY);
                sess.browser_history_nav_until = Some(now + Duration::from_secs(2));
                out.push((id.clone(), b.clone(), fb.script));
            }
        }
        out
    };
    for (id, browser, script) in history_fallbacks {
        if let Some(frame) = browser.main_frame() {
            frame.execute_java_script(Some(&cef::CefString::from(script)), None, 1);
        } else {
            if let Ok(mut s) = shared.lock()
                && let Some(sess) = s.sessions.get_mut(&id)
            {
                sess.loading = false;
                sess.pending_history_settle = None;
                sess.browser_history_nav_until = None;
            }
            emit_settled_navigated_if_idle(shared, &id);
        }
    }

    // 0b. Bounded settle ack after JS `history.back()`/`history.forward()` fallback.
    let history_settles: Vec<String> = {
        let Ok(mut s) = shared.lock() else {
            return;
        };
        let mut out = Vec::new();
        for (id, sess) in &mut s.sessions {
            if sess
                .pending_history_settle
                .is_some_and(|deadline| now >= deadline)
            {
                sess.pending_history_settle = None;
                let browser_loading = sess.browser.as_ref().is_some_and(|b| b.is_loading() != 0);
                if !browser_loading && sess.pending_url.is_none() && sess.requested_url.is_none() {
                    sess.loading = false;
                    out.push(id.clone());
                }
            }
        }
        out
    };
    for id in history_settles {
        emit_settled_navigated_if_idle(shared, &id);
    }

    // 0c. Retire completed or timed-out non-blocking `ClearSession` tasks.
    let (completed_clears, finished_clears): (Vec<String>, Vec<PendingClearSession>) = {
        let Ok(mut s) = shared.lock() else {
            return;
        };
        let mut out = Vec::new();
        let mut finished = Vec::new();
        let old = std::mem::take(&mut s.pending_clears);
        for c in old {
            if c.done.load(Ordering::Acquire) || now >= c.deadline {
                if !out.contains(&c.preview_id) {
                    out.push(c.preview_id.clone());
                }
                finished.push(c);
            } else {
                s.pending_clears.push(c);
            }
        }
        out.retain(|id| !s.pending_clears.iter().any(|c| &c.preview_id == id));
        (out, finished)
    };
    // Drop `Registration` handles outside `shared.lock()`.
    drop(finished_clears);
    for id in completed_clears {
        let deferred = shared.lock().ok().and_then(|mut s| {
            let sess = s.sessions.get_mut(&id)?;
            let browser = sess.browser.clone()?;
            if let Some(url) = sess.pending_url.take() {
                sess.pending_reload = false;
                Some((browser, Some(url)))
            } else if sess.pending_reload {
                sess.pending_reload = false;
                Some((browser, None))
            } else {
                None
            }
        });
        match deferred {
            Some((browser, Some(url))) => {
                if let Some(frame) = browser.main_frame() {
                    frame.load_url(Some(&cef::CefString::from(url.as_str())));
                } else {
                    if let Ok(mut s) = shared.lock()
                        && let Some(sess) = s.sessions.get_mut(&id)
                    {
                        sess.loading = false;
                        sess.requested_url = None;
                        let cur = sess.url.clone();
                        sess.update_main_is_localhost(&cur);
                    }
                    emit_settled_navigated_if_idle(shared, &id);
                }
            }
            Some((browser, None)) => {
                browser.reload_ignore_cache();
            }
            None => {
                emit_settled_navigated_if_idle(shared, &id);
            }
        }
    }

    // 1. Flush any throttled dirty frames whose 50ms window expired.
    let ids: Vec<String> = {
        let Ok(s) = shared.lock() else {
            return;
        };
        s.sessions
            .iter()
            .filter(|&(_, sess)| sess.frame_dirty)
            .map(|(id, _)| id.clone())
            .collect()
    };
    if !ids.is_empty()
        && let Ok(mut s) = shared.lock()
    {
        for id in ids {
            s.flush_dirty_frame(&id, false);
        }
    }

    // 2. Settle deferred Click actions and expire timed-out pending DOM actions.
    let (ready_clicks, expired_dom): (Vec<String>, Vec<String>) = {
        let Ok(mut s) = shared.lock() else {
            return;
        };
        let mut ready = Vec::new();
        let mut expired = Vec::new();
        let loading_map: HashMap<String, bool> = s
            .sessions
            .iter()
            .map(|(k, v)| (k.clone(), v.loading))
            .collect();
        for (req_id, entry) in &mut s.pending_dom {
            if let Some(ref mut click) = entry.deferred_click {
                let is_loading = loading_map.get(&entry.preview_id).copied().unwrap_or(false);
                if is_loading {
                    click.saw_loading = true;
                }
                let done = if now >= click.max_deadline {
                    true
                } else if click.saw_loading {
                    !is_loading
                } else {
                    now >= click.settled_deadline
                };
                if done {
                    ready.push(req_id.clone());
                }
            } else if now >= entry.deadline {
                expired.push(req_id.clone());
            }
        }
        (ready, expired)
    };
    if (!ready_clicks.is_empty() || !expired_dom.is_empty())
        && let Ok(mut s) = shared.lock()
    {
        for req_id in ready_clicks {
            if let Some(entry) = s.pending_dom.remove(&req_id) {
                s.emit(BrowserEngineEvent::DomActionResult {
                    request_id: req_id,
                    preview_id: entry.preview_id,
                    ok: entry.ok,
                    data: entry.data,
                    error: entry.error,
                });
            }
        }
        for req_id in expired_dom {
            if let Some(entry) = s.pending_dom.remove(&req_id) {
                s.emit(BrowserEngineEvent::DomActionResult {
                    request_id: req_id,
                    preview_id: entry.preview_id,
                    ok: false,
                    data: None,
                    error: Some("DOM action timed out".to_string()),
                });
            }
        }
    }

    // 3. Advance non-blocking Wait actions.
    let mut to_send: Vec<(String, String, String)> = Vec::new();
    {
        let Ok(mut s) = shared.lock() else {
            return;
        };
        let mut remaining = Vec::with_capacity(s.pending_waits.len());
        let old_waits = std::mem::take(&mut s.pending_waits);
        for mut w in old_waits {
            if w.js.is_none() {
                if now >= w.deadline {
                    s.emit(BrowserEngineEvent::DomActionResult {
                        request_id: w.request_id,
                        preview_id: w.preview_id,
                        ok: true,
                        data: Some(serde_json::json!({ "waited": true })),
                        error: None,
                    });
                } else {
                    remaining.push(w);
                }
                continue;
            }

            if let Some(ref pid) = w.probe_id
                && let Some((ok, data, err)) = s.wait_probe_results.remove(pid)
            {
                w.probe_id = None;
                w.probe_sent_at = None;
                if ok {
                    s.emit(BrowserEngineEvent::DomActionResult {
                        request_id: w.request_id,
                        preview_id: w.preview_id,
                        ok: true,
                        data,
                        error: None,
                    });
                    continue;
                }
                if err.is_some() {
                    w.last_error = err;
                }
            }

            if now >= w.deadline {
                if let Some(stale_pid) = w.probe_id.take() {
                    s.wait_probe_results.remove(&stale_pid);
                }
                s.emit(BrowserEngineEvent::DomActionResult {
                    request_id: w.request_id,
                    preview_id: w.preview_id,
                    ok: false,
                    data: None,
                    error: w
                        .last_error
                        .or_else(|| Some("Timed out waiting for condition".to_string())),
                });
                continue;
            }

            if w.probe_id.is_some()
                && w.probe_sent_at
                    .is_some_and(|sent| now.duration_since(sent) >= WAIT_PROBE_STALL_RETRY)
            {
                if let Some(stale_pid) = w.probe_id.take() {
                    s.wait_probe_results.remove(&stale_pid);
                }
                w.probe_sent_at = None;
            }

            if w.probe_id.is_none() && now >= w.next_probe {
                s.wait_probe_seq += 1;
                let probe_id = format!("__wait_probe__:{}", s.wait_probe_seq);
                w.probe_id = Some(probe_id.clone());
                w.probe_sent_at = Some(now);
                w.next_probe = now + WAIT_PROBE_INTERVAL;
                if let Some(js) = &w.js {
                    to_send.push((w.preview_id.clone(), probe_id, js.clone()));
                }
            }
            remaining.push(w);
        }
        s.pending_waits = remaining;
    }

    for (preview_id, probe_id, js) in to_send {
        if let Some(browser) = browser_for(shared, &preview_id) {
            let _ = send_frame_message(&browser, DOM_MSG_NAME, &probe_id, &js);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::sync::atomic::AtomicUsize;
    use std::sync::mpsc;

    use selt_shared::web_preview::WebPreviewViewport;

    use super::*;
    use crate::cef_state::{CefSessionState, PendingWait};

    fn make_idle_state(now: Instant, idle_for: Duration) -> SharedState {
        let (tx, _rx) = mpsc::channel();
        SharedState {
            emitter: tx,
            root_cache_dir: PathBuf::from("/tmp/selt-test"),
            fallback_frames_dir: PathBuf::from("/tmp/selt-test-frames"),
            sessions: HashMap::new(),
            shared_context: None,
            private_contexts: HashMap::new(),
            pending_dom: HashMap::new(),
            pending_waits: Vec::new(),
            wait_probe_seq: 0,
            wait_probe_results: HashMap::new(),
            pending_clears: Vec::new(),
            pending_stale_closes: Vec::new(),
            retired_contexts: Vec::new(),
            open_browsers: Arc::new(AtomicUsize::new(0)),
            pending_browser_creations: Arc::new(AtomicUsize::new(0)),
            pending_popups: HashMap::new(),
            popup_seq: 0,
            last_input_at: now - idle_for,
            last_paint_at: now - idle_for,
            last_activity_at: now - idle_for,
        }
    }

    #[test]
    fn pump_wait_backs_off_when_idle_and_respects_deadlines() {
        let now = Instant::now();

        // No sessions and long idle -> 250ms.
        let mut state = make_idle_state(now, Duration::from_secs(30));
        assert_eq!(next_pump_wait(&state, now), PUMP_NO_SESSION_IDLE_INTERVAL);

        // Recent input -> 4ms active cadence.
        state.last_input_at = now - Duration::from_millis(50);
        state.last_activity_at = state.last_input_at;
        assert_eq!(next_pump_wait(&state, now), PUMP_ACTIVE_INTERVAL);

        // Recent paint only -> 8ms animating cadence.
        state.last_input_at = now - Duration::from_secs(5);
        state.last_paint_at = now - Duration::from_millis(100);
        state.last_activity_at = state.last_paint_at;
        assert_eq!(next_pump_wait(&state, now), PUMP_ANIMATING_INTERVAL);

        // Cooldown window -> 16ms.
        state.last_paint_at = now - Duration::from_millis(800);
        state.last_activity_at = state.last_paint_at;
        assert_eq!(next_pump_wait(&state, now), PUMP_COOLDOWN_INTERVAL);

        // Pending timer wait clamps long idle wait down to exact deadline.
        state.last_paint_at = now - Duration::from_secs(30);
        state.last_activity_at = now - Duration::from_secs(30);
        state.pending_waits.push(PendingWait {
            request_id: "r1".to_string(),
            preview_id: "p1".to_string(),
            js: None,
            deadline: now + Duration::from_millis(12),
            next_probe: now + Duration::from_millis(12),
            probe_id: None,
            probe_sent_at: None,
            last_error: None,
        });
        assert_eq!(next_pump_wait(&state, now), Duration::from_millis(12));

        // Open session still initializing (`browser: None`) -> active 4ms cadence.
        state.pending_waits.clear();
        let mut sess = CefSessionState::new("proj".to_string(), WebPreviewViewport::Desktop, false);
        sess.loading = false;
        state.sessions.insert("p1".to_string(), sess);
        assert_eq!(next_pump_wait(&state, now), PUMP_ACTIVE_INTERVAL);

        // Closed session is ignored by `next_pump_wait`.
        state.sessions.get_mut("p1").unwrap().closed = true;
        assert_eq!(next_pump_wait(&state, now), PUMP_NO_SESSION_IDLE_INTERVAL);
        state.sessions.get_mut("p1").unwrap().closed = false;

        // Dirty frame throttled by FRAME_MIN_INTERVAL clamps wait to remaining flush window.
        if let Some(s) = state.sessions.get_mut("p1") {
            s.latest_rgba = vec![0; 16];
            s.frame_w = 2;
            s.frame_h = 2;
            s.frame_dirty = true;
            s.last_frame_sent = now - Duration::from_millis(10);
        }
        assert_eq!(next_pump_wait(&state, now), Duration::from_millis(2));
    }
}
