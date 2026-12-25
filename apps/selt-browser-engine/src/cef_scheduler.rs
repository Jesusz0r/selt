//! Non-blocking per-tick scheduler for frames, deferred clicks, history fallbacks, and waits.

#![cfg(feature = "cef")]

use std::collections::HashMap;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use cef::{Browser, ImplBrowser, ImplFrame};
use selt_computer::{
    CausalSettleConfig, CausalSettleMachine, ComputerBatchAbortReason, ComputerObserveMode,
    DEFAULT_MAGNETIC_SNAP_RADIUS, DEFAULT_SETTLE_MAX_MS, DEFAULT_SETTLE_NAVIGATION_MAX_MS,
    FoveatedDecision, IntentQuery, IntentResolution, LocatorFingerprint, MagneticSnapResult,
    PREVIEW_ORIGIN_MISMATCH_PREFIX, ScreenRect, SemanticNode, SettleDecision, SettleSignals,
    UiMemory, magnetic_snap, resolve_intent,
};
use selt_shared::web_preview::{
    BatchResultEnvelope, PreviewBatchStep, PreviewDomAction, PreviewPointerPhase,
    PreviewScrollDirection, build_batch_result_json,
};

use crate::cef_backend::{
    dispatch_dom_action, dispatch_drag_step, emit_settled_navigated_if_idle, verify_live_origin,
};
use crate::cef_dom::{DOM_MSG_NAME, build_semantic_probe_js};
use crate::cef_state::{
    ActiveBatchStep, BATCH_INNER_PREFIX, BatchPhase, DOM_ACTION_TIMEOUT, DRAG_STEP_INTERVAL,
    FRAME_MIN_INTERVAL, PendingBatch, PendingClearSession, PendingDomEntry, SharedState,
    browser_for, send_frame_message,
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
            BatchPhase::WaitingInitialLoad { deadline } => {
                if state
                    .sessions
                    .get(&b.preview_id)
                    .is_some_and(|sess| !sess.loading)
                {
                    consider_deadline(now);
                } else {
                    consider_deadline((*deadline).min(now + Duration::from_millis(20)));
                }
            }
            BatchPhase::ReadyNextStep => consider_deadline(now),
            BatchPhase::ResolvingStep {
                inner_req_id,
                deadline,
                ..
            } => {
                consider_deadline(*deadline);
                if state.batch_inner_results.contains_key(inner_req_id) {
                    consider_deadline(now);
                }
            }
            BatchPhase::WaitingStepDom { inner_req_id, .. } => {
                if state.batch_inner_results.contains_key(inner_req_id) {
                    consider_deadline(now);
                }
            }
            BatchPhase::SettlingStep { .. } => {
                consider_deadline(now + Duration::from_millis(4));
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
        let sess_url = shared
            .lock()
            .ok()
            .and_then(|s| s.sessions.get(&d.preview_id).map(|sess| sess.url.clone()))
            .unwrap_or_default();
        if let Err(err) = verify_live_origin(&browser, &sess_url, d.expected_origin.as_deref()) {
            if d.current_step > 0 {
                let done = d.current_step.saturating_sub(1);
                let (rx, ry) = if done == 0 {
                    (d.from_x, d.from_y)
                } else {
                    let t = f64::from(done.min(d.total_steps)) / f64::from(d.total_steps);
                    (
                        (f64::from(d.from_x) + f64::from(d.to_x - d.from_x) * t).round() as i32,
                        (f64::from(d.from_y) + f64::from(d.to_y - d.from_y) * t).round() as i32,
                    )
                };
                dispatch_drag_step(&browser, PreviewPointerPhase::Up, rx, ry);
            }
            if let Ok(mut s) = shared.lock() {
                s.complete_dom_action(d.request_id, d.preview_id, false, None, Some(err));
            }
            continue;
        }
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

fn parse_semantic_nodes(obs: &serde_json::Value) -> Vec<SemanticNode> {
    obs.get("refs")
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|item| serde_json::from_value::<SemanticNode>(item.clone()).ok())
                .collect()
        })
        .unwrap_or_default()
}

fn intent_is_interactive_only(query: &IntentQuery) -> bool {
    let Some(role) = query.role.as_deref().map(str::trim) else {
        return true;
    };
    if role.is_empty() {
        return true;
    }
    matches!(
        role.to_ascii_lowercase().as_str(),
        "button"
            | "link"
            | "textbox"
            | "input"
            | "searchbox"
            | "checkbox"
            | "radio"
            | "combobox"
            | "select"
            | "switch"
            | "tab"
            | "menuitem"
            | "option"
            | "slider"
            | "spinbutton"
            | "treeitem"
    )
}

fn step_needs_semantic_resolution(step: &PreviewBatchStep) -> bool {
    step.intent().is_some()
        || matches!(
            step,
            PreviewBatchStep::IfPresent { .. }
                | PreviewBatchStep::ScrollUntil { .. }
                | PreviewBatchStep::Assert { .. }
        )
        || matches!(
            step,
            PreviewBatchStep::Click {
                x: Some(_),
                y: Some(_),
                snap,
                ..
            } if *snap != Some(false)
        )
}

fn selector_matches_nodes(nodes: &[SemanticNode], selector: &str) -> bool {
    let trimmed = selector.trim();
    if trimmed.is_empty() {
        return false;
    }
    nodes.iter().any(|n| {
        n.ref_id == trimmed
            || n.selector == trimmed
            || (trimmed.starts_with('#') && n.selector.ends_with(trimmed))
    })
}

fn text_matches_nodes(nodes: &[SemanticNode], text: &str) -> bool {
    let needle = text.trim().to_ascii_lowercase();
    if needle.is_empty() {
        return false;
    }
    nodes.iter().any(|n| {
        n.name.to_ascii_lowercase().contains(&needle)
            || n.text.to_ascii_lowercase().contains(&needle)
            || n.ancestor_text.to_ascii_lowercase().contains(&needle)
    })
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
    let (url, title, logical_w, logical_h, changed_bbox, net_foveated) = s
        .sessions
        .get(&batch.preview_id)
        .map(|sess| {
            let (lw, lh) = sess.effective_dimensions();
            let net_decision = sess.tile_grid.plan_net_foveated_crop(lw, lh);
            let net_bbox = match net_decision {
                FoveatedDecision::Crop(r) => Some(r),
                _ => sess.signal_changed_bbox_logical(),
            };
            (
                sess.url.clone(),
                sess.title.clone(),
                lw,
                lh,
                net_bbox,
                net_decision,
            )
        })
        .unwrap_or_else(|| {
            (
                String::new(),
                String::new(),
                0,
                0,
                None,
                FoveatedDecision::Unchanged,
            )
        });

    let foveated_crop = if batch.aborted_reason == Some(ComputerBatchAbortReason::AmbiguousTarget) {
        batch
            .abort_detail
            .as_ref()
            .and_then(|d| d.get("unionBbox"))
            .and_then(|v| serde_json::from_value::<ScreenRect>(v.clone()).ok())
            .filter(|r| !r.is_empty())
            .map(|r| r.expand_clamped(48, logical_w, logical_h))
            .filter(|r| !r.is_empty())
    } else if batch.observe.wants_foveated() {
        match net_foveated {
            FoveatedDecision::Crop(crop) => Some(crop),
            FoveatedDecision::Unchanged | FoveatedDecision::FullViewport => None,
        }
    } else {
        None
    };

    let visual_unchanged = batch.observe.wants_foveated()
        && foveated_crop.is_none()
        && matches!(net_foveated, FoveatedDecision::Unchanged);

    let elapsed_ms = batch.started_at.elapsed().as_millis() as u64;
    let mut payload = build_batch_result_json(BatchResultEnvelope {
        steps: &batch.step_results,
        total: batch.steps.len(),
        aborted_reason: batch.aborted_reason,
        abort_detail: batch.abort_detail.as_ref(),
        failed_step: batch.failed_step,
        error_message: batch.error_message.as_deref(),
        url: &url,
        title: &title,
        observe: batch.observe,
        observe_data: semantic_obs.as_ref(),
        observe_error: batch.observe_error.as_deref(),
        changed_bbox,
        foveated_crop,
        visual_unchanged,
        elapsed_ms,
    });
    if foveated_crop.is_some() || batch.observe.wants_foveated() {
        payload["logicalWidth"] = serde_json::json!(logical_w);
        payload["logicalHeight"] = serde_json::json!(logical_h);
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
    let delta_since_last = matches!(
        batch.observe,
        ComputerObserveMode::Delta | ComputerObserveMode::Foveated
    );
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
fn dispatch_concrete_batch_step(
    shared: &Arc<Mutex<SharedState>>,
    batch: &mut PendingBatch,
    step_index: usize,
    step: &PreviewBatchStep,
    now: Instant,
    memory_fallback: Option<(String, IntentQuery, PreviewBatchStep)>,
    resolved_memory: Option<(String, IntentQuery, String, LocatorFingerprint)>,
) -> Result<(), String> {
    let Some(dom_action) = step.to_dom_action() else {
        return Err(format!(
            "Step {step_index} ({}) could not be converted to a concrete DOM action",
            step.action_name()
        ));
    };
    let pre_snap = {
        let Ok(mut s) = shared.lock() else {
            return Err("Preview engine lock poisoned".to_string());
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
                sess.tile_grid.signal_paint_seq(),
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
        pre_signal_paint_seq,
        pre_net_seq,
        pre_dialog_seq,
        pre_popup_seq,
    )) = pre_snap
    else {
        return Err("Preview session not found".to_string());
    };
    let expects_nav = matches!(
        step,
        PreviewBatchStep::Wait {
            url_contains: Some(_),
            ..
        }
    );
    let is_wait_step = matches!(step, PreviewBatchStep::Wait { .. });
    let active = ActiveBatchStep {
        step_index,
        step_action: step.action_name(),
        step_started_at: now,
        pre_url,
        pre_url_seq,
        pre_signal_paint_seq,
        pre_net_seq,
        pre_dialog_seq,
        pre_popup_seq,
        is_mutating: step.is_mutating(),
        skip_settle: step.skips_adaptive_settle(),
        expects_nav,
        is_wait_step,
        memory_fallback,
        resolved_memory,
    };
    dispatch_dom_action(
        shared,
        inner_req_id.clone(),
        batch.preview_id.clone(),
        dom_action,
        batch.expected_origin.clone(),
    );
    batch.phase = BatchPhase::WaitingStepDom {
        inner_req_id,
        active,
    };
    Ok(())
}

fn has_remaining_batch_work(batch: &PendingBatch) -> bool {
    batch.scroll_until_resume.is_some()
        || !batch.reactive_queue.is_empty()
        || batch.next_index < batch.steps.len()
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
    let has_more_steps = has_remaining_batch_work(batch);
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

enum BatchStepProgress {
    Done,
    Dispatched(PendingBatch),
    Waiting(PendingBatch),
    Chain(PendingBatch),
}

fn observe_or_finish_progress(
    shared: &Arc<Mutex<SharedState>>,
    batch: PendingBatch,
    now: Instant,
) -> BatchStepProgress {
    match start_batch_observe_or_finish(shared, batch, now) {
        Some(b) => BatchStepProgress::Dispatched(b),
        None => BatchStepProgress::Done,
    }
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

    for batch in batches {
        let mut cur = Some(batch);
        for _ in 0..8 {
            let Some(b) = cur.take() else {
                break;
            };
            match advance_batch_once(shared, b, now) {
                BatchStepProgress::Done => break,
                BatchStepProgress::Dispatched(next) | BatchStepProgress::Waiting(next) => {
                    remaining.push(next);
                    break;
                }
                BatchStepProgress::Chain(next) => {
                    cur = Some(next);
                }
            }
        }
        if let Some(left) = cur {
            remaining.push(left);
        }
    }

    if !remaining.is_empty()
        && let Ok(mut s) = shared.lock()
    {
        s.pending_batches.extend(remaining);
    }
}

fn advance_batch_once(
    shared: &Arc<Mutex<SharedState>>,
    mut batch: PendingBatch,
    now: Instant,
) -> BatchStepProgress {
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
        return BatchStepProgress::Done;
    }

    match std::mem::replace(&mut batch.phase, BatchPhase::ReadyNextStep) {
        BatchPhase::WaitingInitialLoad { deadline } => {
            let loading = shared
                .lock()
                .ok()
                .and_then(|s| s.sessions.get(&batch.preview_id).map(|sess| sess.loading))
                .unwrap_or(false);
            if !loading || now >= deadline || now >= batch.deadline {
                batch.phase = BatchPhase::ReadyNextStep;
                BatchStepProgress::Chain(batch)
            } else {
                batch.phase = BatchPhase::WaitingInitialLoad { deadline };
                BatchStepProgress::Waiting(batch)
            }
        }
        BatchPhase::ReadyNextStep => {
            if batch.aborted_reason.is_some() || !has_remaining_batch_work(&batch) {
                return observe_or_finish_progress(shared, batch, now);
            }
            if now >= batch.deadline {
                batch.aborted_reason = Some(ComputerBatchAbortReason::Timeout);
                batch.error_message = Some("Batch execution budget exceeded".to_string());
                return observe_or_finish_progress(shared, batch, now);
            }
            let Some(browser) = browser_for(shared, &batch.preview_id) else {
                batch.aborted_reason = Some(ComputerBatchAbortReason::StepFailed);
                batch.error_message = Some("Preview browser is unavailable".to_string());
                finish_batch(shared, batch, None);
                return BatchStepProgress::Done;
            };
            let pre_url = shared
                .lock()
                .ok()
                .and_then(|s| {
                    s.sessions
                        .get(&batch.preview_id)
                        .map(|sess| sess.url.clone())
                })
                .unwrap_or_default();
            if let Err(err) =
                verify_live_origin(&browser, &pre_url, batch.expected_origin.as_deref())
            {
                batch.aborted_reason = Some(ComputerBatchAbortReason::CrossOriginNavigation);
                batch.error_message = Some(err);
                finish_batch(shared, batch, None);
                return BatchStepProgress::Done;
            }

            // Pop next step: resume active ScrollUntil loop, then reactive_queue, then main list.
            let (step_index, step, scroll_remaining) =
                if let Some((idx, su_step, rem)) = batch.scroll_until_resume.take() {
                    (idx, su_step, rem)
                } else if let Some((idx, r_step)) = batch.reactive_queue.pop_front() {
                    (idx, r_step, 0)
                } else {
                    let idx = batch.next_index;
                    batch.next_index += 1;
                    let st = batch.steps[idx].clone();
                    let rem = match &st {
                        PreviewBatchStep::ScrollUntil { max_scrolls, .. } => {
                            max_scrolls.unwrap_or(8).clamp(1, 12)
                        }
                        _ => 0,
                    };
                    (idx, st, rem)
                };

            // Fast paths for pure `IntentQuery` steps:
            // 1. Reuse in-batch cached semantic nodes when URL/DOM structure hasn't changed.
            // 2. Reuse verified per-route `UiMemory` CSS selector (self-healing on miss).
            let is_pure_intent_step = step.intent().is_some()
                && !matches!(
                    step,
                    PreviewBatchStep::IfPresent { .. }
                        | PreviewBatchStep::ScrollUntil { .. }
                        | PreviewBatchStep::Assert { .. }
                );
            if is_pure_intent_step && let Some(query) = step.intent() {
                let cur_meta = shared.lock().ok().and_then(|s| {
                    s.sessions.get(&batch.preview_id).map(|sess| {
                        let (lw, lh) = sess.effective_dimensions();
                        let scope = UiMemory::scope_from_url(&sess.url);
                        let mem_sel = if batch.skip_memory_for_step == Some(step_index) {
                            None
                        } else {
                            scope
                                .as_deref()
                                .and_then(|sc| s.ui_memory.lookup_intent(sc, query))
                                .map(|r| r.selector.clone())
                        };
                        (
                            sess.url_change_seq,
                            sess.url.clone(),
                            lw,
                            lh,
                            scope,
                            mem_sel,
                        )
                    })
                });
                if let Some((cur_seq, cur_url, lw, lh, scope, mem_sel)) = cur_meta {
                    if let Some((c_seq, ref c_url, ref cached_nodes)) = batch.cached_probe_nodes
                        && c_seq == cur_seq
                        && *c_url == cur_url
                        && let IntentResolution::Resolved { candidate, .. } =
                            resolve_intent(cached_nodes, query)
                    {
                        let css_sel = candidate.node.selector.clone();
                        let fp = LocatorFingerprint::from_node(&candidate.node, lw, lh);
                        let resolved_mem = scope.map(|sc| (sc, query.clone(), css_sel, fp));
                        let target = if !candidate.node.ref_id.is_empty() {
                            candidate.node.ref_id
                        } else {
                            candidate.node.selector
                        };
                        let concrete = step.with_resolved_selector(target);
                        return match dispatch_concrete_batch_step(
                            shared,
                            &mut batch,
                            step_index,
                            &concrete,
                            now,
                            None,
                            resolved_mem,
                        ) {
                            Ok(()) => BatchStepProgress::Dispatched(batch),
                            Err(err) => {
                                batch.failed_step = Some(step_index);
                                batch.error_message = Some(err);
                                batch.aborted_reason = Some(ComputerBatchAbortReason::StepFailed);
                                observe_or_finish_progress(shared, batch, now)
                            }
                        };
                    }
                    if let (Some(sc), Some(remembered_sel)) = (scope, mem_sel) {
                        let concrete = step.with_resolved_selector(remembered_sel);
                        let fallback = Some((sc, query.clone(), step.clone()));
                        return match dispatch_concrete_batch_step(
                            shared, &mut batch, step_index, &concrete, now, fallback, None,
                        ) {
                            Ok(()) => BatchStepProgress::Dispatched(batch),
                            Err(err) => {
                                batch.failed_step = Some(step_index);
                                batch.error_message = Some(err);
                                batch.aborted_reason = Some(ComputerBatchAbortReason::StepFailed);
                                observe_or_finish_progress(shared, batch, now)
                            }
                        };
                    }
                }
            }
            if batch.skip_memory_for_step == Some(step_index) {
                batch.skip_memory_for_step = None;
            }

            if step_needs_semantic_resolution(&step) {
                let inner_req_id = {
                    let Ok(mut s) = shared.lock() else {
                        return BatchStepProgress::Done;
                    };
                    s.batch_inner_seq = s.batch_inner_seq.saturating_add(1);
                    format!("{BATCH_INNER_PREFIX}res:{}", s.batch_inner_seq)
                };
                let (interactive_only, skip_refs) = match &step {
                    PreviewBatchStep::Click { .. }
                    | PreviewBatchStep::Fill { .. }
                    | PreviewBatchStep::Type { .. }
                    | PreviewBatchStep::Press { .. }
                    | PreviewBatchStep::SelectOption { .. }
                    | PreviewBatchStep::Hover { .. } => (true, false),
                    PreviewBatchStep::IfPresent { intent, .. }
                    | PreviewBatchStep::ScrollUntil { intent, .. }
                    | PreviewBatchStep::Assert { intent, .. } => match intent {
                        Some(q) => (intent_is_interactive_only(q), false),
                        None => (true, true),
                    },
                    _ => (true, false),
                };
                let probe_selector = match &step {
                    PreviewBatchStep::IfPresent { selector, .. }
                    | PreviewBatchStep::ScrollUntil { selector, .. }
                    | PreviewBatchStep::Assert { selector, .. } => selector.as_deref(),
                    _ => None,
                };
                let probe_text = match &step {
                    PreviewBatchStep::ScrollUntil { text, .. }
                    | PreviewBatchStep::Assert { text, .. } => text.as_deref(),
                    _ => None,
                };
                match build_semantic_probe_js(
                    interactive_only,
                    skip_refs,
                    probe_selector,
                    probe_text,
                    batch.expected_origin.as_deref(),
                ) {
                    Ok(js) => {
                        let sent = {
                            if let Ok(mut s) = shared.lock() {
                                s.pending_dom.insert(
                                    inner_req_id.clone(),
                                    PendingDomEntry {
                                        preview_id: batch.preview_id.clone(),
                                        action_kind: "probe",
                                        ok: false,
                                        data: None,
                                        error: None,
                                        deferred_click: None,
                                        native_action: None,
                                        deadline: now + DOM_ACTION_TIMEOUT,
                                    },
                                );
                            }
                            send_frame_message(&browser, DOM_MSG_NAME, &inner_req_id, &js)
                        };
                        if sent {
                            batch.phase = BatchPhase::ResolvingStep {
                                inner_req_id,
                                step_index,
                                step,
                                deadline: (now + Duration::from_secs(3)).min(batch.deadline),
                                scroll_remaining,
                            };
                            BatchStepProgress::Dispatched(batch)
                        } else {
                            if let Ok(mut s) = shared.lock() {
                                s.pending_dom.remove(&inner_req_id);
                            }
                            batch.failed_step = Some(step_index);
                            batch.error_message = Some("Page frame is not ready".to_string());
                            batch.aborted_reason = Some(ComputerBatchAbortReason::StepFailed);
                            observe_or_finish_progress(shared, batch, now)
                        }
                    }
                    Err(err) => {
                        batch.failed_step = Some(step_index);
                        batch.error_message = Some(err);
                        batch.aborted_reason = Some(ComputerBatchAbortReason::StepFailed);
                        observe_or_finish_progress(shared, batch, now)
                    }
                }
            } else {
                match dispatch_concrete_batch_step(
                    shared, &mut batch, step_index, &step, now, None, None,
                ) {
                    Ok(()) => BatchStepProgress::Dispatched(batch),
                    Err(err) => {
                        batch.failed_step = Some(step_index);
                        batch.error_message = Some(err);
                        batch.aborted_reason = Some(ComputerBatchAbortReason::StepFailed);
                        observe_or_finish_progress(shared, batch, now)
                    }
                }
            }
        }
        BatchPhase::ResolvingStep {
            inner_req_id,
            step_index,
            step,
            deadline,
            scroll_remaining,
        } => {
            let maybe_res = shared
                .lock()
                .ok()
                .and_then(|mut s| s.batch_inner_results.remove(&inner_req_id));
            let Some((ok, data, err)) = maybe_res else {
                if now >= deadline || now >= batch.deadline {
                    if let Ok(mut s) = shared.lock() {
                        s.pending_dom.remove(&inner_req_id);
                    }
                    batch.failed_step = Some(step_index);
                    batch.error_message = Some("Timed out resolving semantic target".to_string());
                    batch.aborted_reason = Some(ComputerBatchAbortReason::Timeout);
                    return observe_or_finish_progress(shared, batch, now);
                }
                batch.phase = BatchPhase::ResolvingStep {
                    inner_req_id,
                    step_index,
                    step,
                    deadline,
                    scroll_remaining,
                };
                return BatchStepProgress::Waiting(batch);
            };
            if !ok {
                let msg = err.unwrap_or_else(|| "Semantic resolution snapshot failed".to_string());
                let is_origin = msg.starts_with(PREVIEW_ORIGIN_MISMATCH_PREFIX);
                batch.failed_step = Some(step_index);
                batch.error_message = Some(msg);
                batch.aborted_reason = Some(if is_origin {
                    ComputerBatchAbortReason::CrossOriginNavigation
                } else {
                    ComputerBatchAbortReason::StepFailed
                });
                return observe_or_finish_progress(shared, batch, now);
            }

            let nodes = data.as_ref().map(parse_semantic_nodes).unwrap_or_default();
            let dom_selector_matched = data
                .as_ref()
                .and_then(|d| d.get("selectorMatched"))
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            let dom_text_matched = data
                .as_ref()
                .and_then(|d| d.get("textMatched"))
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            let (cur_url, cur_url_seq, logical_w, logical_h) = shared
                .lock()
                .ok()
                .and_then(|s| {
                    s.sessions.get(&batch.preview_id).map(|sess| {
                        let (lw, lh) = sess.effective_dimensions();
                        (sess.url.clone(), sess.url_change_seq, lw, lh)
                    })
                })
                .unwrap_or_else(|| (String::new(), 0, 1280, 800));
            if !nodes.is_empty() {
                batch.cached_probe_nodes = Some((cur_url_seq, cur_url.clone(), nodes.clone()));
            }

            match step {
                PreviewBatchStep::IfPresent {
                    selector,
                    intent,
                    then,
                } => {
                    let matched = if let Some(ref q) = intent {
                        matches!(resolve_intent(&nodes, q), IntentResolution::Resolved { .. })
                    } else if let Some(ref sel) = selector {
                        dom_selector_matched || selector_matches_nodes(&nodes, sel)
                    } else {
                        false
                    };
                    batch.step_results.push(serde_json::json!({
                        "index": step_index,
                        "action": "if_present",
                        "ok": true,
                        "data": { "matched": matched, "queued": if matched { then.len() } else { 0 } },
                    }));
                    if matched {
                        for sub in then.into_iter().rev() {
                            batch.reactive_queue.push_front((step_index, sub));
                        }
                    }
                    batch.phase = BatchPhase::ReadyNextStep;
                    BatchStepProgress::Chain(batch)
                }
                PreviewBatchStep::ScrollUntil {
                    ref selector,
                    ref intent,
                    ref text,
                    direction,
                    amount,
                    ref container,
                    ..
                } => {
                    let mut matched_all = true;
                    let mut matched_label: Option<String> = None;
                    if let Some(q) = intent {
                        match resolve_intent(&nodes, q) {
                            IntentResolution::Resolved { candidate, .. } => {
                                matched_label = Some(candidate.node.ref_id);
                            }
                            _ => matched_all = false,
                        }
                    }
                    if let Some(sel) = selector {
                        if dom_selector_matched || selector_matches_nodes(&nodes, sel) {
                            matched_label.get_or_insert_with(|| sel.clone());
                        } else {
                            matched_all = false;
                        }
                    }
                    if let Some(txt) = text {
                        if dom_text_matched || text_matches_nodes(&nodes, txt) {
                            matched_label.get_or_insert_with(|| txt.clone());
                        } else {
                            matched_all = false;
                        }
                    }
                    let found_ref = matched_all.then_some(matched_label).flatten();

                    if let Some(matched) = found_ref {
                        batch.step_results.push(serde_json::json!({
                            "index": step_index,
                            "action": "scroll_until",
                            "ok": true,
                            "data": { "found": true, "match": matched },
                        }));
                        batch.phase = BatchPhase::ReadyNextStep;
                        BatchStepProgress::Chain(batch)
                    } else if scroll_remaining == 0 {
                        let err =
                            "scroll_until exhausted max_scrolls without finding target".to_string();
                        batch.step_results.push(serde_json::json!({
                            "index": step_index,
                            "action": "scroll_until",
                            "ok": false,
                            "error": err,
                        }));
                        batch.failed_step = Some(step_index);
                        batch.error_message = Some(err);
                        batch.aborted_reason = Some(ComputerBatchAbortReason::StepFailed);
                        observe_or_finish_progress(shared, batch, now)
                    } else {
                        let scroll_step = PreviewBatchStep::Scroll {
                            direction: Some(direction.unwrap_or(PreviewScrollDirection::Down)),
                            amount: Some(amount.unwrap_or(700)),
                            selector: container.clone(),
                        };
                        batch.scroll_until_resume =
                            Some((step_index, step.clone(), scroll_remaining - 1));
                        if let Err(err) = dispatch_concrete_batch_step(
                            shared,
                            &mut batch,
                            step_index,
                            &scroll_step,
                            now,
                            None,
                            None,
                        ) {
                            batch.scroll_until_resume = None;
                            batch.failed_step = Some(step_index);
                            batch.error_message = Some(err);
                            batch.aborted_reason = Some(ComputerBatchAbortReason::StepFailed);
                            observe_or_finish_progress(shared, batch, now)
                        } else {
                            BatchStepProgress::Dispatched(batch)
                        }
                    }
                }
                PreviewBatchStep::Assert {
                    selector,
                    intent,
                    text,
                    url_contains,
                    absent,
                } => {
                    let mut present = true;
                    if let Some(ref q) = intent {
                        present &= match resolve_intent(&nodes, q) {
                            IntentResolution::Resolved { .. } => true,
                            IntentResolution::Ambiguous { .. } => absent,
                            IntentResolution::NotFound => false,
                        };
                    }
                    if let Some(ref sel) = selector {
                        present &= dom_selector_matched || selector_matches_nodes(&nodes, sel);
                    }
                    if let Some(ref txt) = text {
                        present &= dom_text_matched || text_matches_nodes(&nodes, txt);
                    }
                    if let Some(ref sub) = url_contains {
                        present &= cur_url.contains(sub.as_str());
                    }
                    let passed = if absent { !present } else { present };
                    if passed {
                        batch.step_results.push(serde_json::json!({
                            "index": step_index,
                            "action": "assert",
                            "ok": true,
                            "data": { "passed": true, "absent": absent },
                        }));
                        batch.phase = BatchPhase::ReadyNextStep;
                        BatchStepProgress::Chain(batch)
                    } else {
                        let err = if absent {
                            "Assertion failed: expected target to be absent".to_string()
                        } else {
                            "Assertion failed: expected target/text/url condition was not met"
                                .to_string()
                        };
                        batch.step_results.push(serde_json::json!({
                            "index": step_index,
                            "action": "assert",
                            "ok": false,
                            "error": err,
                        }));
                        batch.failed_step = Some(step_index);
                        batch.error_message = Some(err);
                        batch.aborted_reason = Some(ComputerBatchAbortReason::AssertionFailed);
                        observe_or_finish_progress(shared, batch, now)
                    }
                }
                PreviewBatchStep::Click {
                    selector: None,
                    intent: None,
                    x: Some(px),
                    y: Some(py),
                    button,
                    clicks,
                    snap,
                } => {
                    let resolved_step = if snap != Some(false) {
                        match magnetic_snap(&nodes, px, py, DEFAULT_MAGNETIC_SNAP_RADIUS) {
                            MagneticSnapResult::Snapped {
                                target_x, target_y, ..
                            } => {
                                let in_view = target_x >= 0
                                    && target_y >= 0
                                    && target_x < logical_w as i32
                                    && target_y < logical_h as i32;
                                let (fx, fy) = if in_view {
                                    (target_x, target_y)
                                } else {
                                    (px, py)
                                };
                                PreviewBatchStep::Click {
                                    selector: None,
                                    intent: None,
                                    x: Some(fx),
                                    y: Some(fy),
                                    button,
                                    clicks,
                                    snap: Some(false),
                                }
                            }
                            MagneticSnapResult::Ambiguous {
                                candidates,
                                union_bbox,
                            } => {
                                let err = format!(
                                    "Ambiguous coordinate ({px}, {py}) near {} interactive targets",
                                    candidates.len()
                                );
                                batch.step_results.push(serde_json::json!({
                                    "index": step_index,
                                    "action": "click",
                                    "ok": false,
                                    "error": err,
                                }));
                                batch.failed_step = Some(step_index);
                                batch.error_message = Some(err);
                                batch.aborted_reason =
                                    Some(ComputerBatchAbortReason::AmbiguousTarget);
                                batch.abort_detail = Some(serde_json::json!({
                                    "candidates": candidates,
                                    "unionBbox": union_bbox,
                                }));
                                return observe_or_finish_progress(shared, batch, now);
                            }
                            MagneticSnapResult::RawPoint { x, y } => PreviewBatchStep::Click {
                                selector: None,
                                intent: None,
                                x: Some(x),
                                y: Some(y),
                                button,
                                clicks,
                                snap: Some(false),
                            },
                        }
                    } else {
                        PreviewBatchStep::Click {
                            selector: None,
                            intent: None,
                            x: Some(px),
                            y: Some(py),
                            button,
                            clicks,
                            snap: Some(false),
                        }
                    };
                    match dispatch_concrete_batch_step(
                        shared,
                        &mut batch,
                        step_index,
                        &resolved_step,
                        now,
                        None,
                        None,
                    ) {
                        Ok(()) => BatchStepProgress::Dispatched(batch),
                        Err(err) => {
                            batch.failed_step = Some(step_index);
                            batch.error_message = Some(err);
                            batch.aborted_reason = Some(ComputerBatchAbortReason::StepFailed);
                            observe_or_finish_progress(shared, batch, now)
                        }
                    }
                }
                other_step => {
                    let Some(query) = other_step.intent() else {
                        return match dispatch_concrete_batch_step(
                            shared,
                            &mut batch,
                            step_index,
                            &other_step,
                            now,
                            None,
                            None,
                        ) {
                            Ok(()) => BatchStepProgress::Dispatched(batch),
                            Err(err) => {
                                batch.failed_step = Some(step_index);
                                batch.error_message = Some(err);
                                batch.aborted_reason = Some(ComputerBatchAbortReason::StepFailed);
                                observe_or_finish_progress(shared, batch, now)
                            }
                        };
                    };
                    match resolve_intent(&nodes, query) {
                        IntentResolution::Resolved { candidate, .. } => {
                            let css_sel = candidate.node.selector.clone();
                            let fp = LocatorFingerprint::from_node(
                                &candidate.node,
                                logical_w,
                                logical_h,
                            );
                            let resolved_mem = UiMemory::scope_from_url(&cur_url)
                                .map(|sc| (sc, query.clone(), css_sel, fp));
                            let target = if !candidate.node.ref_id.is_empty() {
                                candidate.node.ref_id
                            } else {
                                candidate.node.selector
                            };
                            let concrete = other_step.with_resolved_selector(target);
                            match dispatch_concrete_batch_step(
                                shared,
                                &mut batch,
                                step_index,
                                &concrete,
                                now,
                                None,
                                resolved_mem,
                            ) {
                                Ok(()) => BatchStepProgress::Dispatched(batch),
                                Err(err) => {
                                    batch.failed_step = Some(step_index);
                                    batch.error_message = Some(err);
                                    batch.aborted_reason =
                                        Some(ComputerBatchAbortReason::StepFailed);
                                    observe_or_finish_progress(shared, batch, now)
                                }
                            }
                        }
                        IntentResolution::Ambiguous {
                            candidates,
                            union_bbox,
                        } => {
                            let err = format!(
                                "Ambiguous intent matched {} candidates; disambiguate with inside/near/index",
                                candidates.len()
                            );
                            batch.step_results.push(serde_json::json!({
                                "index": step_index,
                                "action": other_step.action_name(),
                                "ok": false,
                                "error": err,
                            }));
                            batch.failed_step = Some(step_index);
                            batch.error_message = Some(err);
                            batch.aborted_reason = Some(ComputerBatchAbortReason::AmbiguousTarget);
                            batch.abort_detail = Some(serde_json::json!({
                                "candidates": candidates,
                                "unionBbox": union_bbox,
                            }));
                            observe_or_finish_progress(shared, batch, now)
                        }
                        IntentResolution::NotFound => {
                            let err = format!(
                                "Intent target not found for step {step_index} ({})",
                                other_step.action_name()
                            );
                            batch.step_results.push(serde_json::json!({
                                "index": step_index,
                                "action": other_step.action_name(),
                                "ok": false,
                                "error": err,
                            }));
                            batch.failed_step = Some(step_index);
                            batch.error_message = Some(err);
                            batch.aborted_reason = Some(ComputerBatchAbortReason::StepFailed);
                            observe_or_finish_progress(shared, batch, now)
                        }
                    }
                }
            }
        }
        BatchPhase::WaitingStepDom {
            inner_req_id,
            active,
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
                                            (f64::from(d.from_x) + f64::from(d.to_x - d.from_x) * t)
                                                .round()
                                                as i32,
                                            (f64::from(d.from_y) + f64::from(d.to_y - d.from_y) * t)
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
                    batch.failed_step = Some(active.step_index);
                    batch.error_message = Some("Batch execution budget exceeded".to_string());
                    return observe_or_finish_progress(shared, batch, now);
                }
                batch.phase = BatchPhase::WaitingStepDom {
                    inner_req_id,
                    active,
                };
                return BatchStepProgress::Waiting(batch);
            };
            if !ok {
                let msg = err.unwrap_or_else(|| "Step failed".to_string());
                let is_origin = msg.starts_with(PREVIEW_ORIGIN_MISMATCH_PREFIX);
                if !is_origin && let Some((scope, query, original_step)) = active.memory_fallback {
                    // Transparent self-healing: forget stale `UiMemory` selector and fall back
                    // immediately to semantic resolution without failing the batch.
                    if let Ok(mut s) = shared.lock() {
                        s.ui_memory.forget_intent(&scope, &query);
                    }
                    batch.skip_memory_for_step = Some(active.step_index);
                    batch
                        .reactive_queue
                        .push_front((active.step_index, original_step));
                    batch.phase = BatchPhase::ReadyNextStep;
                    return BatchStepProgress::Chain(batch);
                }
                batch.step_results.push(serde_json::json!({
                    "index": active.step_index,
                    "action": active.step_action,
                    "ok": false,
                    "error": msg,
                }));
                batch.failed_step = Some(active.step_index);
                batch.error_message = Some(msg);
                batch.aborted_reason = Some(if is_origin {
                    ComputerBatchAbortReason::CrossOriginNavigation
                } else {
                    ComputerBatchAbortReason::StepFailed
                });
                return observe_or_finish_progress(shared, batch, now);
            }
            let step_data = data.unwrap_or_else(|| serde_json::json!({}));
            if active.skip_settle {
                batch.step_results.push(serde_json::json!({
                    "index": active.step_index,
                    "action": active.step_action,
                    "ok": true,
                    "data": step_data,
                }));
                batch.phase = BatchPhase::ReadyNextStep;
                BatchStepProgress::Chain(batch)
            } else {
                let is_fast_dom_step = matches!(
                    active.step_action,
                    "fill" | "type" | "select_option" | "scroll"
                );
                let has_more = has_remaining_batch_work(&batch);
                let cfg = if active.is_wait_step {
                    CausalSettleConfig {
                        ack_window_ms: 0,
                        quiet_ms: 12,
                        max_ms: 150,
                        animation_cap_ms: 120,
                        navigation_max_ms: 300,
                    }
                } else if is_fast_dom_step && has_more && !batch.abort_on_no_effect {
                    // Intermediate synchronous form/scroll mutations inside a multi-step batch:
                    // yield briefly to detect any immediate fetch/navigation, else advance fast.
                    CausalSettleConfig {
                        ack_window_ms: 0,
                        quiet_ms: if batch.scroll_until_resume.is_some() {
                            6
                        } else {
                            2
                        },
                        max_ms: 400,
                        animation_cap_ms: 120,
                        navigation_max_ms: DEFAULT_SETTLE_NAVIGATION_MAX_MS,
                    }
                } else if is_fast_dom_step {
                    CausalSettleConfig {
                        ack_window_ms: if batch.abort_on_no_effect { 24 } else { 6 },
                        quiet_ms: 14,
                        max_ms: 400,
                        animation_cap_ms: 160,
                        navigation_max_ms: DEFAULT_SETTLE_NAVIGATION_MAX_MS,
                    }
                } else if active.is_mutating && has_more {
                    CausalSettleConfig {
                        ack_window_ms: 28,
                        quiet_ms: 16,
                        max_ms: DEFAULT_SETTLE_MAX_MS,
                        animation_cap_ms: 160,
                        navigation_max_ms: DEFAULT_SETTLE_NAVIGATION_MAX_MS,
                    }
                } else if active.is_mutating {
                    CausalSettleConfig {
                        ack_window_ms: 36,
                        quiet_ms: 24,
                        max_ms: DEFAULT_SETTLE_MAX_MS,
                        animation_cap_ms: 180,
                        navigation_max_ms: DEFAULT_SETTLE_NAVIGATION_MAX_MS,
                    }
                } else {
                    CausalSettleConfig {
                        ack_window_ms: 8,
                        quiet_ms: 16,
                        max_ms: 250,
                        animation_cap_ms: 140,
                        navigation_max_ms: 500,
                    }
                };
                let hard_budget_ms =
                    batch.deadline.saturating_duration_since(now).as_millis() as u64;
                let settle = CausalSettleMachine::new(
                    cfg,
                    0,
                    hard_budget_ms,
                    active.pre_signal_paint_seq,
                    active.pre_net_seq,
                );
                batch.phase = BatchPhase::SettlingStep {
                    active,
                    step_data,
                    settle,
                    settle_origin_ms: now,
                };
                BatchStepProgress::Waiting(batch)
            }
        }
        BatchPhase::SettlingStep {
            active,
            step_data,
            mut settle,
            settle_origin_ms,
        } => {
            let probe = {
                let Ok(s) = shared.lock() else {
                    return BatchStepProgress::Done;
                };
                let loading_now = s
                    .sessions
                    .get(&batch.preview_id)
                    .is_some_and(|sess| sess.loading);
                let max_net_age = Duration::from_millis(if loading_now {
                    DEFAULT_SETTLE_NAVIGATION_MAX_MS
                } else {
                    DEFAULT_SETTLE_MAX_MS
                });
                let in_flight = s
                    .net_tracker
                    .lock()
                    .map(|mut t| {
                        t.in_flight_since(
                            &batch.preview_id,
                            active.step_started_at,
                            now,
                            max_net_age,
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
                        sess.tile_grid.signal_paint_seq(),
                        sess.tile_grid.raw_paint_seq(),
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
                cur_signal_paint_seq,
                cur_raw_paint_seq,
                cur_dialog_seq,
                last_dialog,
                cur_popup_seq,
                last_popup,
                in_flight,
                cur_net_seq,
            )) = probe
            else {
                return BatchStepProgress::Done;
            };

            let dialog_opened = cur_dialog_seq > active.pre_dialog_seq;
            let popup_opened = cur_popup_seq > active.pre_popup_seq;
            let navigated = !active.expects_nav
                && cur_url_seq > active.pre_url_seq
                && cur_url != active.pre_url;
            let signals = SettleSignals {
                now_ms: now.saturating_duration_since(settle_origin_ms).as_millis() as u64,
                loading,
                in_flight_requests: in_flight,
                signal_paint_seq: cur_signal_paint_seq,
                raw_paint_seq: cur_raw_paint_seq,
                net_seq: cur_net_seq,
                navigated,
                dialog_or_popup: (batch.stop_on_dialog && dialog_opened)
                    || (batch.stop_on_popup && popup_opened),
            };

            let report = match settle.tick(signals) {
                SettleDecision::Pending { .. } if now < batch.deadline => {
                    batch.phase = BatchPhase::SettlingStep {
                        active,
                        step_data,
                        settle,
                        settle_origin_ms,
                    };
                    return BatchStepProgress::Waiting(batch);
                }
                SettleDecision::Pending { .. } => None,
                SettleDecision::Settled(rep) => Some(rep),
            };

            let is_sync_dom_write = matches!(active.step_action, "fill" | "type" | "select_option");
            let no_effect = active.is_mutating
                && !is_sync_dom_write
                && !active.is_wait_step
                && !navigated
                && !dialog_opened
                && !popup_opened
                && cur_signal_paint_seq == active.pre_signal_paint_seq
                && cur_net_seq == active.pre_net_seq;
            if !no_effect
                && let Some((scope, query, css_sel, fp)) = active.resolved_memory
                && let Ok(mut s) = shared.lock()
            {
                s.ui_memory.remember_intent(&scope, &query, &css_sel, fp);
            }
            // Keep cached probe nodes warm across form inputs (`fill`/`type`/`select_option`/`hover`)
            // and `<input>` checkbox/radio clicks; invalidate after steps that may alter DOM layout.
            let clicked_input_control = active.step_action == "click"
                && step_data.get("tag").and_then(|v| v.as_str()) == Some("input");
            if navigated
                || dialog_opened
                || popup_opened
                || (!matches!(
                    active.step_action,
                    "fill" | "type" | "select_option" | "hover"
                ) && !clicked_input_control)
            {
                batch.cached_probe_nodes = None;
            }
            // Do not clutter step_results with intermediate scroll_until scroll ticks.
            if batch.scroll_until_resume.is_none() {
                let mut step_entry = serde_json::json!({
                    "index": active.step_index,
                    "action": active.step_action,
                    "ok": true,
                });
                if no_effect {
                    step_entry["noEffect"] = serde_json::json!(true);
                    step_entry["data"] = step_data;
                }
                if let Some(rep) = report
                    && rep.elapsed_ms >= 150
                {
                    step_entry["settleMs"] = serde_json::json!(rep.elapsed_ms);
                }
                batch.step_results.push(step_entry);
            }

            let has_more_steps = apply_post_step_guards(
                shared,
                &mut batch,
                active.step_index,
                &active.pre_url,
                &cur_url,
                navigated,
                dialog_opened,
                last_dialog,
                popup_opened,
                last_popup,
                no_effect,
            );

            if batch.aborted_reason.is_some() || !has_more_steps {
                observe_or_finish_progress(shared, batch, now)
            } else {
                batch.phase = BatchPhase::ReadyNextStep;
                BatchStepProgress::Chain(batch)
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
                        .is_some_and(|m| m.starts_with(PREVIEW_ORIGIN_MISMATCH_PREFIX))
                {
                    batch.aborted_reason = Some(ComputerBatchAbortReason::CrossOriginNavigation);
                    batch.error_message = err;
                    finish_batch(shared, batch, None);
                } else {
                    if !ok {
                        batch.observe_error =
                            Some(err.unwrap_or_else(|| "Post-batch observe failed".to_string()));
                    }
                    finish_batch(shared, batch, if ok { data } else { None });
                }
                BatchStepProgress::Done
            } else if now >= deadline {
                if let Ok(mut s) = shared.lock() {
                    s.pending_dom.remove(&inner_req_id);
                }
                batch.observe_error = Some("Post-batch observe timed out".to_string());
                finish_batch(shared, batch, None);
                BatchStepProgress::Done
            } else {
                batch.phase = BatchPhase::ObservingDom {
                    inner_req_id,
                    deadline,
                };
                BatchStepProgress::Waiting(batch)
            }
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
            ui_memory: UiMemory::new(),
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
