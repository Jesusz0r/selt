//! Non-blocking per-tick scheduler for frames, deferred clicks, history fallbacks, and waits.

#![cfg(feature = "cef")]

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use cef::{Browser, ImplBrowser, ImplFrame};
use selt_shared::web_preview::BrowserEngineEvent;

use crate::cef_dom::DOM_MSG_NAME;
use crate::cef_state::{SharedState, browser_for, send_frame_message};

const WAIT_PROBE_INTERVAL: Duration = Duration::from_millis(50);
const WAIT_PROBE_STALL_RETRY: Duration = Duration::from_millis(400);

pub(crate) fn tick_pending_work(shared: &Arc<Mutex<SharedState>>) {
    let now = Instant::now();

    // 0. Fallback to `history.back()`/`history.forward()` if `browser.go_back/forward` was skipped.
    let history_fallbacks: Vec<(Browser, &'static str)> = {
        let Ok(mut s) = shared.lock() else {
            return;
        };
        let mut out = Vec::new();
        for sess in s.sessions.values_mut() {
            let due = sess
                .pending_history_fallback
                .as_ref()
                .is_some_and(|f| now >= f.deadline);
            if due
                && let Some(fb) = sess.pending_history_fallback.take()
                && !sess.loading
                && sess.url == fb.initial_url
                && let Some(b) = &sess.browser
            {
                out.push((b.clone(), fb.script));
            }
        }
        out
    };
    for (browser, script) in history_fallbacks {
        if let Some(frame) = browser.main_frame() {
            frame.execute_java_script(Some(&cef::CefString::from(script)), None, 1);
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

    // 2. Settle deferred Click actions once navigation settles or grace window expires.
    let ready_clicks: Vec<String> = {
        let Ok(mut s) = shared.lock() else {
            return;
        };
        let mut out = Vec::new();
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
                    out.push(req_id.clone());
                }
            }
        }
        out
    };
    if !ready_clicks.is_empty()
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

            let mut last_probe_err: Option<String> = None;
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
                last_probe_err = err;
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
                    error: last_probe_err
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
