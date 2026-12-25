//! Non-blocking per-tick scheduler for frames, deferred clicks, history fallbacks, and waits.

#![cfg(feature = "cef")]

use std::collections::HashMap;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use cef::{Browser, ImplBrowser, ImplFrame};
use selt_shared::computer_use::{
    ComputerBatchAbortReason, DEFAULT_SETTLE_MAX_MS, DEFAULT_SETTLE_QUIET_MS,
};
use selt_shared::web_preview::{
    PreviewBatchStep, PreviewDomAction, PreviewMouseButton, PreviewPointerPhase,
};

use crate::cef_backend::{
    dispatch_dom_action, dispatch_drag_step, emit_settled_navigated_if_idle, verify_live_origin,
};
use crate::cef_dom::DOM_MSG_NAME;
use crate::cef_state::{
    BATCH_INNER_PREFIX, BatchPhase, DRAG_STEP_INTERVAL, FRAME_MIN_INTERVAL, PendingBatch,
    PendingClearSession, SharedState, browser_for, send_frame_message,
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

    for d in &state.pending_drags {
        consider_deadline(d.next_tick);
    }

    for b in &state.pending_batches {
        consider_deadline(b.deadline);
        match &b.phase {
            BatchPhase::ReadyNextStep => consider_deadline(now),
            BatchPhase::WaitingStepDom { inner_req_id, .. } => {
                if state.batch_inner_results.contains_key(inner_req_id) {
                    consider_deadline(now);
                }
            }
            BatchPhase::SettlingStep {
                settle_started_at,
                settle_max_deadline,
                quiet_ms,
                ..
            } => {
                consider_deadline(*settle_max_deadline);
                if let Some(sess) = state.sessions.get(&b.preview_id) {
                    let quiet_at = sess.last_paint_at.max(*settle_started_at)
                        + Duration::from_millis(*quiet_ms);
                    consider_deadline(quiet_at.min(*settle_max_deadline));
                }
            }
            BatchPhase::ObservingDom {
                inner_req_id,
                deadline,
            } => {
                consider_deadline(*deadline);
                if state.batch_inner_results.contains_key(inner_req_id) {
                    consider_deadline(now);
                }
            }
        }
    }

    let has_active_session_work = !state.pending_clears.is_empty()
        || !state.pending_drags.is_empty()
        || !state.pending_batches.is_empty()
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
                s.complete_dom_action(req_id, entry.preview_id, entry.ok, entry.data, entry.error);
            }
        }
        for req_id in expired_dom {
            if let Some(entry) = s.pending_dom.remove(&req_id) {
                s.complete_dom_action(
                    req_id,
                    entry.preview_id,
                    false,
                    None,
                    Some("DOM action timed out".to_string()),
                );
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
                    s.complete_dom_action(
                        w.request_id,
                        w.preview_id,
                        true,
                        Some(serde_json::json!({ "waited": true })),
                        None,
                    );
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
                    s.complete_dom_action(w.request_id, w.preview_id, true, data, None);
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
                s.complete_dom_action(
                    w.request_id,
                    w.preview_id,
                    false,
                    None,
                    w.last_error
                        .or_else(|| Some("Timed out waiting for condition".to_string())),
                );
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

    // 4. Advance paced Drag gestures (~16ms per interpolated step).
    tick_pending_drags(shared, now);

    // 5. Advance speculative Batch state machines (step -> adaptive settle -> observe).
    tick_pending_batches(shared, now);
}

fn tick_pending_drags(shared: &Arc<Mutex<SharedState>>, now: Instant) {
    let mut drags = {
        let Ok(mut s) = shared.lock() else {
            return;
        };
        if s.pending_drags.is_empty() {
            return;
        }
        std::mem::take(&mut s.pending_drags)
    };
    let mut remaining = Vec::with_capacity(drags.len());
    for mut d in drags.drain(..) {
        if now < d.next_tick {
            remaining.push(d);
            continue;
        }
        let Some(browser) = browser_for(shared, &d.preview_id) else {
            if let Ok(mut s) = shared.lock() {
                s.complete_dom_action(
                    d.request_id,
                    d.preview_id,
                    false,
                    None,
                    Some("Preview session closed during drag".to_string()),
                );
            }
            continue;
        };
        if d.current_step == 0 {
            dispatch_drag_step(&browser, PreviewPointerPhase::Down, d.from_x, d.from_y);
            d.current_step = 1;
            d.next_tick = now + DRAG_STEP_INTERVAL;
            remaining.push(d);
        } else if d.current_step <= d.total_steps {
            let t = f64::from(d.current_step) / f64::from(d.total_steps);
            let ix = (f64::from(d.from_x) + f64::from(d.to_x - d.from_x) * t).round() as i32;
            let iy = (f64::from(d.from_y) + f64::from(d.to_y - d.from_y) * t).round() as i32;
            dispatch_drag_step(&browser, PreviewPointerPhase::Move, ix, iy);
            d.current_step += 1;
            d.next_tick = now + DRAG_STEP_INTERVAL;
            remaining.push(d);
        } else {
            dispatch_drag_step(&browser, PreviewPointerPhase::Up, d.to_x, d.to_y);
            if let Ok(mut s) = shared.lock() {
                s.note_input();
                s.complete_dom_action(
                    d.request_id,
                    d.preview_id,
                    true,
                    Some(serde_json::json!({
                        "dragged": {
                            "from": { "x": d.from_x, "y": d.from_y },
                            "to": { "x": d.to_x, "y": d.to_y },
                            "steps": d.total_steps,
                        }
                    })),
                    None,
                );
            }
        }
    }
    if !remaining.is_empty()
        && let Ok(mut s) = shared.lock()
    {
        s.pending_drags.extend(remaining);
    }
}

fn batch_step_to_dom_action(step: &PreviewBatchStep) -> (PreviewDomAction, bool, bool) {
    match step {
        PreviewBatchStep::Click {
            selector,
            x,
            y,
            button,
            clicks,
        } => {
            let btn = button.unwrap_or(PreviewMouseButton::Left);
            let count = clicks.unwrap_or(1).clamp(1, 3);
            if let Some(sel) = selector.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                (
                    PreviewDomAction::Click {
                        selector: sel.to_string(),
                        button: btn,
                        clicks: count,
                    },
                    true,
                    false,
                )
            } else {
                (
                    PreviewDomAction::ClickAt {
                        x: x.unwrap_or(0),
                        y: y.unwrap_or(0),
                        button: btn,
                        clicks: count,
                    },
                    true,
                    false,
                )
            }
        }
        PreviewBatchStep::Fill { selector, text } => (
            PreviewDomAction::Fill {
                selector: selector.clone(),
                text: text.clone(),
            },
            true,
            false,
        ),
        PreviewBatchStep::Type { selector, text } => (
            PreviewDomAction::Type {
                selector: selector.clone(),
                text: text.clone(),
            },
            true,
            false,
        ),
        PreviewBatchStep::Press { key, selector } => (
            PreviewDomAction::Press {
                key: key.clone(),
                selector: selector.clone(),
            },
            true,
            false,
        ),
        PreviewBatchStep::SelectOption {
            selector,
            value,
            label,
        } => (
            PreviewDomAction::SelectOption {
                selector: selector.clone(),
                value: value.clone(),
                label: label.clone(),
            },
            true,
            false,
        ),
        PreviewBatchStep::Hover { selector, x, y } => {
            if let Some(sel) = selector.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                (
                    PreviewDomAction::Hover {
                        selector: sel.to_string(),
                    },
                    false,
                    false,
                )
            } else {
                (
                    PreviewDomAction::HoverAt {
                        x: x.unwrap_or(0),
                        y: y.unwrap_or(0),
                    },
                    false,
                    false,
                )
            }
        }
        PreviewBatchStep::Scroll {
            direction,
            amount,
            selector,
        } => (
            PreviewDomAction::Scroll {
                direction: *direction,
                amount: *amount,
                selector: selector.clone(),
            },
            true,
            false,
        ),
        PreviewBatchStep::Drag {
            from_x,
            from_y,
            to_x,
            to_y,
            steps,
        } => (
            PreviewDomAction::Drag {
                from_x: *from_x,
                from_y: *from_y,
                to_x: *to_x,
                to_y: *to_y,
                steps: *steps,
            },
            true,
            false,
        ),
        PreviewBatchStep::Wait {
            ms,
            selector,
            text,
            timeout_ms,
            state,
            url_contains,
        } => (
            PreviewDomAction::Wait {
                ms: *ms,
                selector: selector.clone(),
                text: text.clone(),
                timeout_ms: *timeout_ms,
                state: state.clone(),
                url_contains: url_contains.clone(),
            },
            false,
            true,
        ),
    }
}

fn finish_batch(
    shared: &Arc<Mutex<SharedState>>,
    batch: PendingBatch,
    semantic_obs: Option<serde_json::Value>,
) {
    let Ok(mut s) = shared.lock() else {
        return;
    };
    // Ensure the latest rendered pixels are flushed to SHM BEFORE emitting DomActionResult
    // so `selt-runtime` sees the up-to-date `paint_seq` immediately when taking a screenshot.
    s.flush_dirty_frame(&batch.preview_id, true);
    let (url, title, paint_seq, logical_w, logical_h) = s
        .sessions
        .get(&batch.preview_id)
        .map(|sess| {
            let (lw, lh) = sess.effective_dimensions();
            (sess.url.clone(), sess.title.clone(), sess.paint_seq, lw, lh)
        })
        .unwrap_or_default();
    let completed = batch.aborted_reason.is_none() && batch.next_index >= batch.steps.len();
    let mut payload = serde_json::json!({
        "completed": completed,
        "completedSteps": batch.step_results.iter().filter(|r| r["ok"].as_bool().unwrap_or(false)).count(),
        "totalSteps": batch.steps.len(),
        "steps": batch.step_results,
        "aborted": batch.aborted_reason.is_some(),
        "url": url,
        "title": title,
        "paintSeq": paint_seq,
        "logicalWidth": logical_w,
        "logicalHeight": logical_h,
    });
    if let Some(reason) = batch.aborted_reason {
        payload["abortReason"] = serde_json::json!(reason);
    }
    if let Some(detail) = batch.abort_detail {
        payload["abortDetail"] = detail;
    }
    if let Some(step_idx) = batch.failed_step {
        payload["failedStep"] = serde_json::json!(step_idx);
    }
    if let Some(err) = batch.error_message {
        payload["error"] = serde_json::json!(err);
    }
    if let Some(obs) = semantic_obs {
        if let Some(mode) = obs.get("mode").and_then(serde_json::Value::as_str) {
            payload["observeMode"] = serde_json::json!(mode);
        }
        if let Some(delta) = obs.get("delta") {
            payload["delta"] = delta.clone();
            if let Some(n) = obs.get("addedCount") {
                payload["addedCount"] = n.clone();
            }
            if let Some(n) = obs.get("removedCount") {
                payload["removedCount"] = n.clone();
            }
            if let Some(n) = obs.get("changedCount") {
                payload["changedCount"] = n.clone();
            }
        }
        if let Some(snap) = obs.get("snapshot") {
            payload["snapshot"] = snap.clone();
        }
        if let Some(refs) = obs.get("refs") {
            payload["refs"] = refs.clone();
        }
        if let Some(fallback) = obs.get("deltaFallback") {
            payload["deltaFallback"] = fallback.clone();
        }
        if let Some(truncated) = obs.get("truncated") {
            payload["truncated"] = truncated.clone();
        }
    }
    s.complete_dom_action(
        batch.request_id,
        batch.preview_id,
        true,
        Some(payload),
        None,
    );
}

fn start_batch_observe_or_finish(
    shared: &Arc<Mutex<SharedState>>,
    mut batch: PendingBatch,
    now: Instant,
) -> Option<PendingBatch> {
    let allow_semantic = batch.observe.wants_semantic()
        && batch.aborted_reason != Some(ComputerBatchAbortReason::CrossOriginNavigation);
    if !allow_semantic {
        finish_batch(shared, batch, None);
        return None;
    }
    let Some(browser) = browser_for(shared, &batch.preview_id) else {
        finish_batch(shared, batch, None);
        return None;
    };
    let sess_url = shared
        .lock()
        .ok()
        .and_then(|s| {
            s.sessions
                .get(&batch.preview_id)
                .map(|sess| sess.url.clone())
        })
        .unwrap_or_default();
    if verify_live_origin(&browser, &sess_url, batch.expected_origin.as_deref()).is_err() {
        batch.aborted_reason = Some(ComputerBatchAbortReason::CrossOriginNavigation);
        finish_batch(shared, batch, None);
        return None;
    }
    let inner_req_id = {
        let Ok(mut s) = shared.lock() else {
            return None;
        };
        s.batch_inner_seq = s.batch_inner_seq.saturating_add(1);
        format!("{BATCH_INNER_PREFIX}obs:{}", s.batch_inner_seq)
    };
    let delta_since_last = batch.observe == selt_shared::computer_use::ComputerObserveMode::Delta;
    dispatch_dom_action(
        shared,
        inner_req_id.clone(),
        batch.preview_id.clone(),
        PreviewDomAction::Snapshot {
            interactive: true,
            compact: true,
            urls: false,
            selector: None,
            delta_since_last,
        },
        batch.expected_origin.clone(),
    );
    batch.phase = BatchPhase::ObservingDom {
        inner_req_id,
        deadline: now + Duration::from_secs(3),
    };
    Some(batch)
}

#[allow(clippy::too_many_arguments)]
fn apply_post_step_guards(
    shared: &Arc<Mutex<SharedState>>,
    batch: &mut PendingBatch,
    step_index: usize,
    pre_url: &str,
    cur_url: &str,
    navigated: bool,
    dialog_opened: bool,
    last_dialog: Option<(String, String)>,
    popup_opened: bool,
    last_popup: Option<(String, String)>,
    no_effect: bool,
) -> bool {
    let has_more_steps = batch.next_index < batch.steps.len();
    let origin_ok = if batch
        .expected_origin
        .as_deref()
        .map(str::trim)
        .is_some_and(|s| !s.is_empty())
    {
        browser_for(shared, &batch.preview_id).is_some_and(|b| {
            verify_live_origin(&b, cur_url, batch.expected_origin.as_deref()).is_ok()
        })
    } else {
        true
    };
    if !origin_ok {
        batch.aborted_reason = Some(ComputerBatchAbortReason::CrossOriginNavigation);
        batch.abort_detail = Some(serde_json::json!({ "url": cur_url }));
    } else if batch.stop_on_dialog && dialog_opened {
        batch.aborted_reason = Some(ComputerBatchAbortReason::Dialog);
        if let Some((kind, msg)) = last_dialog {
            batch.abort_detail = Some(serde_json::json!({ "kind": kind, "message": msg }));
        }
    } else if batch.stop_on_popup && popup_opened {
        batch.aborted_reason = Some(ComputerBatchAbortReason::Popup);
        if let Some((child_id, url)) = last_popup {
            batch.abort_detail = Some(serde_json::json!({ "previewId": child_id, "url": url }));
        }
    } else if batch.stop_on_navigation && navigated && has_more_steps {
        batch.aborted_reason = Some(ComputerBatchAbortReason::Navigation);
        batch.abort_detail = Some(serde_json::json!({ "from": pre_url, "to": cur_url }));
    } else if batch.abort_on_no_effect && no_effect && has_more_steps {
        batch.aborted_reason = Some(ComputerBatchAbortReason::NoEffect);
        batch.abort_detail = Some(serde_json::json!({ "stepIndex": step_index }));
    }
    has_more_steps
}

fn tick_pending_batches(shared: &Arc<Mutex<SharedState>>, now: Instant) {
    let batches = {
        let Ok(mut s) = shared.lock() else {
            return;
        };
        if s.pending_batches.is_empty() {
            return;
        }
        std::mem::take(&mut s.pending_batches)
    };
    let mut remaining = Vec::with_capacity(batches.len());

    for mut batch in batches {
        let session_exists = shared
            .lock()
            .ok()
            .is_some_and(|s| s.sessions.contains_key(&batch.preview_id));
        if !session_exists {
            if let Ok(mut s) = shared.lock() {
                s.complete_dom_action(
                    batch.request_id,
                    batch.preview_id,
                    false,
                    None,
                    Some("Preview session closed".to_string()),
                );
            }
            continue;
        }

        match std::mem::replace(&mut batch.phase, BatchPhase::ReadyNextStep) {
            BatchPhase::ReadyNextStep => {
                if batch.aborted_reason.is_some() || batch.next_index >= batch.steps.len() {
                    if let Some(b) = start_batch_observe_or_finish(shared, batch, now) {
                        remaining.push(b);
                    }
                    continue;
                }
                if now >= batch.deadline {
                    batch.aborted_reason = Some(ComputerBatchAbortReason::Timeout);
                    batch.error_message = Some("Batch execution budget exceeded".to_string());
                    if let Some(b) = start_batch_observe_or_finish(shared, batch, now) {
                        remaining.push(b);
                    }
                    continue;
                }
                let Some(browser) = browser_for(shared, &batch.preview_id) else {
                    batch.aborted_reason = Some(ComputerBatchAbortReason::StepFailed);
                    batch.error_message = Some("Preview browser is unavailable".to_string());
                    finish_batch(shared, batch, None);
                    continue;
                };
                let pre_snap = {
                    let Ok(mut s) = shared.lock() else {
                        continue;
                    };
                    let net_seq = s
                        .net_tracker
                        .lock()
                        .map(|t| t.session_seq(&batch.preview_id))
                        .unwrap_or(0);
                    s.batch_inner_seq = s.batch_inner_seq.saturating_add(1);
                    let inner_req_id = format!("{BATCH_INNER_PREFIX}{}", s.batch_inner_seq);
                    s.sessions.get(&batch.preview_id).map(|sess| {
                        (
                            inner_req_id,
                            sess.url.clone(),
                            sess.url_change_seq,
                            sess.paint_seq,
                            net_seq,
                            sess.dialog_seq,
                            sess.popup_opened_seq,
                        )
                    })
                };
                let Some((
                    inner_req_id,
                    pre_url,
                    pre_url_seq,
                    pre_paint_seq,
                    pre_net_seq,
                    pre_dialog_seq,
                    pre_popup_seq,
                )) = pre_snap
                else {
                    continue;
                };
                if let Err(err) =
                    verify_live_origin(&browser, &pre_url, batch.expected_origin.as_deref())
                {
                    batch.aborted_reason = Some(ComputerBatchAbortReason::CrossOriginNavigation);
                    batch.error_message = Some(err);
                    finish_batch(shared, batch, None);
                    continue;
                }
                let step_index = batch.next_index;
                let step = &batch.steps[step_index];
                let step_action = step.action_name();
                let (dom_action, is_mutating, skip_settle) = batch_step_to_dom_action(step);
                dispatch_dom_action(
                    shared,
                    inner_req_id.clone(),
                    batch.preview_id.clone(),
                    dom_action,
                    batch.expected_origin.clone(),
                );
                batch.phase = BatchPhase::WaitingStepDom {
                    inner_req_id,
                    step_index,
                    step_action,
                    step_started_at: now,
                    pre_url,
                    pre_url_seq,
                    pre_paint_seq,
                    pre_net_seq,
                    pre_dialog_seq,
                    pre_popup_seq,
                    is_mutating,
                    skip_settle,
                };
                remaining.push(batch);
            }
            BatchPhase::WaitingStepDom {
                inner_req_id,
                step_index,
                step_action,
                step_started_at,
                pre_url,
                pre_url_seq,
                pre_paint_seq,
                pre_net_seq,
                pre_dialog_seq,
                pre_popup_seq,
                is_mutating,
                skip_settle,
            } => {
                let maybe_res = shared
                    .lock()
                    .ok()
                    .and_then(|mut s| s.batch_inner_results.remove(&inner_req_id));
                let Some((ok, data, err)) = maybe_res else {
                    if now >= batch.deadline {
                        let aborted_drags = if let Ok(mut s) = shared.lock() {
                            s.pending_dom.remove(&inner_req_id);
                            let old_waits = std::mem::take(&mut s.pending_waits);
                            for w in old_waits {
                                if w.request_id == inner_req_id {
                                    if let Some(pid) = w.probe_id {
                                        s.wait_probe_results.remove(&pid);
                                    }
                                } else {
                                    s.pending_waits.push(w);
                                }
                            }
                            let old_drags = std::mem::take(&mut s.pending_drags);
                            let mut to_release = Vec::new();
                            for d in old_drags {
                                if d.request_id == inner_req_id {
                                    if d.current_step > 0 {
                                        let done = d.current_step.saturating_sub(1);
                                        let (rx, ry) = if done == 0 {
                                            (d.from_x, d.from_y)
                                        } else {
                                            let t = f64::from(done.min(d.total_steps))
                                                / f64::from(d.total_steps);
                                            (
                                                (f64::from(d.from_x)
                                                    + f64::from(d.to_x - d.from_x) * t)
                                                    .round()
                                                    as i32,
                                                (f64::from(d.from_y)
                                                    + f64::from(d.to_y - d.from_y) * t)
                                                    .round()
                                                    as i32,
                                            )
                                        };
                                        to_release.push((d.preview_id, rx, ry));
                                    }
                                } else {
                                    s.pending_drags.push(d);
                                }
                            }
                            to_release
                        } else {
                            Vec::new()
                        };
                        for (pid, tx, ty) in aborted_drags {
                            if let Some(browser) = browser_for(shared, &pid) {
                                dispatch_drag_step(&browser, PreviewPointerPhase::Up, tx, ty);
                            }
                        }
                        batch.aborted_reason = Some(ComputerBatchAbortReason::Timeout);
                        batch.failed_step = Some(step_index);
                        batch.error_message = Some("Batch execution budget exceeded".to_string());
                        if let Some(b) = start_batch_observe_or_finish(shared, batch, now) {
                            remaining.push(b);
                        }
                    } else {
                        batch.phase = BatchPhase::WaitingStepDom {
                            inner_req_id,
                            step_index,
                            step_action,
                            step_started_at,
                            pre_url,
                            pre_url_seq,
                            pre_paint_seq,
                            pre_net_seq,
                            pre_dialog_seq,
                            pre_popup_seq,
                            is_mutating,
                            skip_settle,
                        };
                        remaining.push(batch);
                    }
                    continue;
                };
                if !ok {
                    let msg = err.unwrap_or_else(|| "Step failed".to_string());
                    let is_origin = msg.starts_with("Origin mismatch:");
                    batch.step_results.push(serde_json::json!({
                        "index": step_index,
                        "action": step_action,
                        "ok": false,
                        "error": msg,
                    }));
                    batch.failed_step = Some(step_index);
                    batch.error_message = Some(msg);
                    batch.aborted_reason = Some(if is_origin {
                        ComputerBatchAbortReason::CrossOriginNavigation
                    } else {
                        ComputerBatchAbortReason::StepFailed
                    });
                    if let Some(b) = start_batch_observe_or_finish(shared, batch, now) {
                        remaining.push(b);
                    }
                    continue;
                }
                let step_data = data.unwrap_or_else(|| serde_json::json!({}));
                if skip_settle {
                    batch.step_results.push(serde_json::json!({
                        "index": step_index,
                        "action": step_action,
                        "ok": true,
                        "data": step_data,
                    }));
                    batch.next_index = step_index + 1;
                    let post_snap = shared.lock().ok().and_then(|s| {
                        s.sessions.get(&batch.preview_id).map(|sess| {
                            (
                                sess.url.clone(),
                                sess.url_change_seq,
                                sess.dialog_seq,
                                sess.last_dialog.clone(),
                                sess.popup_opened_seq,
                                sess.last_popup.clone(),
                            )
                        })
                    });
                    let has_more_steps = if let Some((
                        cur_url,
                        cur_url_seq,
                        cur_dialog_seq,
                        last_dialog,
                        cur_popup_seq,
                        last_popup,
                    )) = post_snap
                    {
                        let dialog_opened = cur_dialog_seq > pre_dialog_seq;
                        let popup_opened = cur_popup_seq > pre_popup_seq;
                        let expects_nav = matches!(
                            batch.steps.get(step_index),
                            Some(PreviewBatchStep::Wait {
                                url_contains: Some(_),
                                ..
                            })
                        );
                        let navigated =
                            !expects_nav && cur_url_seq > pre_url_seq && cur_url != pre_url;
                        apply_post_step_guards(
                            shared,
                            &mut batch,
                            step_index,
                            &pre_url,
                            &cur_url,
                            navigated,
                            dialog_opened,
                            last_dialog,
                            popup_opened,
                            last_popup,
                            false,
                        )
                    } else {
                        batch.next_index < batch.steps.len()
                    };
                    if batch.aborted_reason.is_some() || !has_more_steps {
                        if let Some(b) = start_batch_observe_or_finish(shared, batch, now) {
                            remaining.push(b);
                        }
                    } else {
                        batch.phase = BatchPhase::ReadyNextStep;
                        remaining.push(batch);
                    }
                } else {
                    let max_ms = if is_mutating {
                        DEFAULT_SETTLE_MAX_MS
                    } else {
                        250
                    };
                    let quiet_ms = if is_mutating {
                        DEFAULT_SETTLE_QUIET_MS
                    } else {
                        40
                    };
                    let settle_max_deadline =
                        (now + Duration::from_millis(max_ms)).min(batch.deadline);
                    batch.phase = BatchPhase::SettlingStep {
                        step_index,
                        step_action,
                        step_data,
                        step_started_at,
                        settle_started_at: now,
                        settle_max_deadline,
                        quiet_ms,
                        pre_url,
                        pre_url_seq,
                        pre_paint_seq,
                        pre_net_seq,
                        pre_dialog_seq,
                        pre_popup_seq,
                        is_mutating,
                    };
                    remaining.push(batch);
                }
            }
            BatchPhase::SettlingStep {
                step_index,
                step_action,
                step_data,
                step_started_at,
                settle_started_at,
                settle_max_deadline,
                quiet_ms,
                pre_url,
                pre_url_seq,
                pre_paint_seq,
                pre_net_seq,
                pre_dialog_seq,
                pre_popup_seq,
                is_mutating,
            } => {
                let probe = {
                    let Ok(s) = shared.lock() else {
                        continue;
                    };
                    let in_flight = s
                        .net_tracker
                        .lock()
                        .map(|mut t| {
                            t.in_flight_since(
                                &batch.preview_id,
                                step_started_at,
                                now,
                                Duration::from_millis(DEFAULT_SETTLE_MAX_MS),
                            )
                        })
                        .unwrap_or(0);
                    let net_seq = s
                        .net_tracker
                        .lock()
                        .map(|t| t.session_seq(&batch.preview_id))
                        .unwrap_or(0);
                    s.sessions.get(&batch.preview_id).map(|sess| {
                        (
                            sess.loading,
                            sess.url.clone(),
                            sess.url_change_seq,
                            sess.paint_seq,
                            sess.last_paint_at,
                            sess.dialog_seq,
                            sess.last_dialog.clone(),
                            sess.popup_opened_seq,
                            sess.last_popup.clone(),
                            in_flight,
                            net_seq,
                        )
                    })
                };
                let Some((
                    loading,
                    cur_url,
                    cur_url_seq,
                    cur_paint_seq,
                    last_paint_at,
                    cur_dialog_seq,
                    last_dialog,
                    cur_popup_seq,
                    last_popup,
                    in_flight,
                    cur_net_seq,
                )) = probe
                else {
                    continue;
                };

                let dialog_opened = cur_dialog_seq > pre_dialog_seq;
                let popup_opened = cur_popup_seq > pre_popup_seq;
                let navigated = cur_url_seq > pre_url_seq && cur_url != pre_url;
                let quiet_anchor = last_paint_at.max(settle_started_at);
                let quiet_elapsed =
                    now.saturating_duration_since(quiet_anchor) >= Duration::from_millis(quiet_ms);
                let settled = now >= settle_max_deadline
                    || now >= batch.deadline
                    || (batch.stop_on_dialog && dialog_opened)
                    || (batch.stop_on_popup && popup_opened)
                    || (!loading && in_flight == 0 && quiet_elapsed);

                if !settled {
                    batch.phase = BatchPhase::SettlingStep {
                        step_index,
                        step_action,
                        step_data,
                        step_started_at,
                        settle_started_at,
                        settle_max_deadline,
                        quiet_ms,
                        pre_url,
                        pre_url_seq,
                        pre_paint_seq,
                        pre_net_seq,
                        pre_dialog_seq,
                        pre_popup_seq,
                        is_mutating,
                    };
                    remaining.push(batch);
                    continue;
                }

                let no_effect = is_mutating
                    && !navigated
                    && !dialog_opened
                    && !popup_opened
                    && cur_paint_seq == pre_paint_seq
                    && cur_net_seq == pre_net_seq;
                let mut step_entry = serde_json::json!({
                    "index": step_index,
                    "action": step_action,
                    "ok": true,
                    "data": step_data,
                });
                if no_effect {
                    step_entry["noEffect"] = serde_json::json!(true);
                }
                batch.step_results.push(step_entry);
                batch.next_index = step_index + 1;

                let has_more_steps = apply_post_step_guards(
                    shared,
                    &mut batch,
                    step_index,
                    &pre_url,
                    &cur_url,
                    navigated,
                    dialog_opened,
                    last_dialog,
                    popup_opened,
                    last_popup,
                    no_effect,
                );

                if batch.aborted_reason.is_some() || !has_more_steps {
                    if let Some(b) = start_batch_observe_or_finish(shared, batch, now) {
                        remaining.push(b);
                    }
                } else {
                    batch.phase = BatchPhase::ReadyNextStep;
                    remaining.push(batch);
                }
            }
            BatchPhase::ObservingDom {
                inner_req_id,
                deadline,
            } => {
                let maybe_res = shared
                    .lock()
                    .ok()
                    .and_then(|mut s| s.batch_inner_results.remove(&inner_req_id));
                if let Some((ok, data, err)) = maybe_res {
                    if !ok
                        && err
                            .as_deref()
                            .is_some_and(|m| m.starts_with("Origin mismatch:"))
                    {
                        batch.aborted_reason =
                            Some(ComputerBatchAbortReason::CrossOriginNavigation);
                        batch.error_message = err;
                        finish_batch(shared, batch, None);
                    } else {
                        finish_batch(shared, batch, if ok { data } else { None });
                    }
                } else if now >= deadline {
                    if let Ok(mut s) = shared.lock() {
                        s.pending_dom.remove(&inner_req_id);
                    }
                    finish_batch(shared, batch, None);
                } else {
                    batch.phase = BatchPhase::ObservingDom {
                        inner_req_id,
                        deadline,
                    };
                    remaining.push(batch);
                }
            }
        }
    }

    if !remaining.is_empty()
        && let Ok(mut s) = shared.lock()
    {
        s.pending_batches.extend(remaining);
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::sync::atomic::AtomicUsize;
    use std::sync::mpsc;

    use selt_shared::web_preview::WebPreviewViewport;

    use super::*;
    use crate::cef_state::{CefSessionState, InFlightNetTracker, PendingWait};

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
            pending_drags: Vec::new(),
            pending_batches: Vec::new(),
            batch_inner_seq: 0,
            batch_inner_results: HashMap::new(),
            net_tracker: Arc::new(Mutex::new(InFlightNetTracker::default())),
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
