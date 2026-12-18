//! Chromium Embedded Framework (`cef-rs`) off-screen rendering backend.
//!
//! Preserves the line-delimited JSONL `BrowserEngineCommand` / `BrowserEngineEvent`
//! protocol while running Chromium multi-process OSR inside `SeltBrowserEngine.app`.

#![cfg(feature = "cef")]

use std::collections::HashMap;
use std::io::{self, BufRead};
use std::path::PathBuf;
use std::sync::atomic::AtomicU64;
use std::sync::mpsc::{self, Receiver};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use cef::args::Args;
use cef::{
    Browser, BrowserSettings, ImplBrowser, ImplBrowserHost, ImplCookieManager, ImplFrame,
    ImplRequestContext, KeyEvent, KeyEventType, LogSeverity, MouseButtonType, MouseEvent,
    PaintElementType, RequestContext, Settings, WindowInfo,
};
use selt_shared::web_preview::{
    BrowserEngineCommand, BrowserEngineEvent, PreviewDomAction, PreviewEditAction,
    PreviewErrorSource, PreviewPointerPhase, WebPreviewViewport, is_preview_paste_chord,
};

use crate::cef_app::create_cef_app;
use crate::cef_dom::{
    CLEAR_INSPECT_OVERLAY_JS, DOM_MSG_NAME, INSTALL_INSPECT_HOVER_JS, PICK_MSG_NAME,
    build_dom_action_js, build_hover_call_js, build_pick_at_js, parse_key_spec,
};
use crate::cef_handlers::create_selt_client;
use crate::cef_requests::validate_navigation_url;
use crate::cef_scheduler::{PUMP_IDLE_INTERVAL, next_pump_wait, tick_pending_work};
use crate::cef_state::{
    CefSessionState, EventEmitter, PendingDomEntry, PendingHistoryFallback, PendingWait,
    SharedState, browser_for, create_private_temp_dir, ensure_private_dir, send_frame_message,
};

const WAIT_TIMEOUT: Duration = Duration::from_secs(20);
static CACHE_SEQ: AtomicU64 = AtomicU64::new(1);

fn spawn_browser_for_session(
    shared: &Arc<Mutex<SharedState>>,
    preview_id: &str,
    browser_gen: u64,
    mut req_ctx: RequestContext,
) {
    #[cfg(target_os = "linux")]
    let window_info = WindowInfo::default().set_as_windowless(0);
    #[cfg(not(target_os = "linux"))]
    let window_info = WindowInfo::default().set_as_windowless(std::ptr::null_mut());
    let mut client = create_selt_client(preview_id.to_string(), browser_gen, Arc::clone(shared));
    let browser_settings = BrowserSettings {
        windowless_frame_rate: 60,
        background_color: 0xff0f121a,
        ..BrowserSettings::default()
    };
    cef::browser_host_create_browser(
        Some(&window_info),
        Some(&mut client),
        Some(&cef::CefString::from("about:blank")),
        Some(&browser_settings),
        None,
        Some(&mut req_ctx),
    );
}

fn dispatch_pointer_event(
    shared: &Arc<Mutex<SharedState>>,
    preview_id: &str,
    phase: PreviewPointerPhase,
    x: i32,
    y: i32,
    clicks: u32,
) {
    let (inspect, browser) = shared
        .lock()
        .ok()
        .and_then(|mut s| {
            s.note_input();
            s.sessions
                .get(preview_id)
                .map(|sess| (sess.inspect, sess.browser.clone()))
        })
        .unwrap_or((false, None));
    let Some(browser) = browser else {
        return;
    };
    if inspect {
        if phase == PreviewPointerPhase::Up {
            let js = build_pick_at_js(x, y);
            let _ = send_frame_message(&browser, PICK_MSG_NAME, "pick", &js);
        }
        return;
    }
    if let Some(host) = browser.host() {
        let click_count = clicks.max(1) as i32;
        const LEFT_BTN_FLAG: u32 = 1 << 4;
        match phase {
            PreviewPointerPhase::Down => {
                host.set_focus(1);
                let move_ev = MouseEvent { x, y, modifiers: 0 };
                let down_ev = MouseEvent {
                    x,
                    y,
                    modifiers: LEFT_BTN_FLAG,
                };
                host.send_mouse_move_event(Some(&move_ev), 0);
                host.send_mouse_click_event(Some(&down_ev), MouseButtonType::LEFT, 0, click_count);
            }
            PreviewPointerPhase::Move => {
                let move_ev = MouseEvent {
                    x,
                    y,
                    modifiers: LEFT_BTN_FLAG,
                };
                host.send_mouse_move_event(Some(&move_ev), 0);
            }
            PreviewPointerPhase::Up => {
                let up_ev = MouseEvent { x, y, modifiers: 0 };
                host.send_mouse_click_event(Some(&up_ev), MouseButtonType::LEFT, 1, click_count);
            }
        }
    }
}

fn handle_command(shared: &Arc<Mutex<SharedState>>, cmd: BrowserEngineCommand) -> bool {
    if let Ok(mut s) = shared.lock() {
        s.note_activity();
    }
    match cmd {
        BrowserEngineCommand::CreateSession {
            preview_id,
            project_id,
            viewport,
            persistent,
        } => {
            let (browser_gen, req_ctx) = {
                let mut guard = shared.lock().unwrap();
                let mut sess = CefSessionState::new(project_id.clone(), viewport, persistent);
                let ctx = guard.context_for(&project_id, persistent);
                sess.context = Some(ctx.clone());
                let browser_gen = sess.browser_gen;
                guard.sessions.insert(preview_id.clone(), sess);
                guard.emit(BrowserEngineEvent::SessionCreated {
                    preview_id: preview_id.clone(),
                    project_id,
                });
                (browser_gen, ctx)
            };
            spawn_browser_for_session(shared, &preview_id, browser_gen, req_ctx);
            false
        }
        BrowserEngineCommand::CloseSession { preview_id } => {
            let removed = shared.lock().ok().and_then(|mut s| {
                let sess = s.sessions.remove(&preview_id)?;
                if !sess.persistent
                    && !s
                        .sessions
                        .values()
                        .any(|other| other.project_id == sess.project_id && !other.persistent)
                {
                    s.ephemeral_contexts.remove(&sess.project_id);
                }
                Some(sess)
            });
            if let Some(sess) = removed {
                if sess.persistent
                    && let Some(ctx) = &sess.context
                    && let Some(mgr) = ctx.cookie_manager(None)
                {
                    let _ = mgr.flush_store(None);
                }
                if let Some(host) = sess.browser.and_then(|b| b.host()) {
                    host.close_browser(1);
                }
                if let Ok(s) = shared.lock() {
                    s.emit(BrowserEngineEvent::SessionClosed { preview_id });
                }
            }
            false
        }
        BrowserEngineCommand::Navigate { preview_id, url } => {
            let validated = match validate_navigation_url(&url) {
                Ok(u) => u,
                Err(err) => {
                    if let Ok(mut guard) = shared.lock() {
                        let s = &mut *guard;
                        s.emit_error(&preview_id, PreviewErrorSource::Load, &err, Some(&url));
                        if let Some(sess) = s.sessions.get_mut(&preview_id) {
                            sess.loading = false;
                            let ev = BrowserEngineEvent::Navigated {
                                preview_id: preview_id.clone(),
                                url: sess.url.clone(),
                                title: sess.title.clone(),
                                loading: false,
                                can_go_back: sess.can_go_back,
                                can_go_forward: sess.can_go_forward,
                            };
                            let _ = s.emitter.send(Some(ev));
                            s.republish_current_frame(&preview_id);
                        }
                    }
                    return false;
                }
            };
            let browser = {
                let Ok(mut s) = shared.lock() else {
                    return false;
                };
                if let Some(sess) = s.sessions.get_mut(&preview_id) {
                    sess.loading = true;
                    if sess.browser.is_some() {
                        sess.pending_url = None;
                        sess.browser.clone()
                    } else {
                        sess.pending_url = Some(validated.clone());
                        None
                    }
                } else {
                    None
                }
            };
            if let Some(browser) = browser
                && let Some(frame) = browser.main_frame()
            {
                frame.load_url(Some(&cef::CefString::from(validated.as_str())));
            }
            false
        }
        BrowserEngineCommand::Reload { preview_id } => {
            if let Some(browser) = browser_for(shared, &preview_id) {
                browser.reload_ignore_cache();
            }
            false
        }
        BrowserEngineCommand::Back { preview_id } => {
            let (browser, sess_can_back) = {
                let Ok(mut s) = shared.lock() else {
                    return false;
                };
                if let Some(sess) = s.sessions.get_mut(&preview_id) {
                    if sess.can_go_back {
                        sess.pending_history_fallback = Some(PendingHistoryFallback {
                            script: "history.back()",
                            initial_url: sess.url.clone(),
                            deadline: Instant::now() + Duration::from_millis(60),
                        });
                    }
                    (sess.browser.clone(), sess.can_go_back)
                } else {
                    (None, false)
                }
            };
            if let Some(browser) = browser {
                if browser.can_go_back() != 0 {
                    browser.go_back();
                } else if sess_can_back && let Some(frame) = browser.main_frame() {
                    if let Ok(mut s) = shared.lock()
                        && let Some(sess) = s.sessions.get_mut(&preview_id)
                    {
                        sess.pending_history_fallback = None;
                    }
                    frame.execute_java_script(
                        Some(&cef::CefString::from("history.back()")),
                        None,
                        1,
                    );
                }
            }
            false
        }
        BrowserEngineCommand::Forward { preview_id } => {
            let (browser, sess_can_fwd) = {
                let Ok(mut s) = shared.lock() else {
                    return false;
                };
                if let Some(sess) = s.sessions.get_mut(&preview_id) {
                    if sess.can_go_forward {
                        sess.pending_history_fallback = Some(PendingHistoryFallback {
                            script: "history.forward()",
                            initial_url: sess.url.clone(),
                            deadline: Instant::now() + Duration::from_millis(60),
                        });
                    }
                    (sess.browser.clone(), sess.can_go_forward)
                } else {
                    (None, false)
                }
            };
            if let Some(browser) = browser {
                if browser.can_go_forward() != 0 {
                    browser.go_forward();
                } else if sess_can_fwd && let Some(frame) = browser.main_frame() {
                    if let Ok(mut s) = shared.lock()
                        && let Some(sess) = s.sessions.get_mut(&preview_id)
                    {
                        sess.pending_history_fallback = None;
                    }
                    frame.execute_java_script(
                        Some(&cef::CefString::from("history.forward()")),
                        None,
                        1,
                    );
                }
            }
            false
        }
        BrowserEngineCommand::SetViewport {
            preview_id,
            viewport,
        } => {
            let browser = {
                let Ok(mut s) = shared.lock() else {
                    return false;
                };
                if let Some(sess) = s.sessions.get_mut(&preview_id) {
                    sess.viewport = viewport;
                    sess.browser.clone()
                } else {
                    None
                }
            };
            if let Some(host) = browser.and_then(|b| b.host()) {
                host.was_resized();
                host.invalidate(PaintElementType::VIEW);
            }
            false
        }
        BrowserEngineCommand::Resize {
            preview_id,
            width,
            height,
            scale_millis,
        } => {
            let w = width.clamp(320, 3840);
            let h = height.clamp(240, 2160);
            let next_scale = scale_millis.map(|m| (m as f32 / 1000.0).clamp(1.0, 4.0));
            let (browser, scale_changed) = {
                let Ok(mut s) = shared.lock() else {
                    return false;
                };
                let res = if let Some(sess) = s.sessions.get_mut(&preview_id) {
                    let prev_size = sess.custom_size;
                    sess.custom_size = Some((w, h));
                    let sc = if let Some(scale) = next_scale {
                        let changed = (sess.device_scale_factor - scale).abs() > 0.01;
                        sess.device_scale_factor = scale;
                        changed
                    } else {
                        false
                    };
                    let size_changed =
                        prev_size != Some((w, h)) && sess.viewport == WebPreviewViewport::Desktop;
                    if sc || size_changed {
                        (sess.browser.clone(), sc)
                    } else {
                        (None, false)
                    }
                } else {
                    (None, false)
                };
                if res.0.is_some() {
                    s.note_input();
                }
                res
            };
            if let Some(host) = browser.and_then(|b| b.host()) {
                if scale_changed {
                    host.notify_screen_info_changed();
                }
                host.was_resized();
                host.invalidate(PaintElementType::VIEW);
            }
            false
        }
        BrowserEngineCommand::Hover {
            preview_id,
            x,
            y,
            leave,
        } => {
            let (inspect, need_install, browser) = shared
                .lock()
                .ok()
                .and_then(|mut s| {
                    s.note_input();
                    s.sessions.get_mut(&preview_id).map(|sess| {
                        let need_install = if sess.inspect && !leave {
                            if sess.hover_js_url.as_deref() != Some(sess.url.as_str()) {
                                sess.hover_js_url = Some(sess.url.clone());
                                true
                            } else {
                                false
                            }
                        } else {
                            false
                        };
                        (sess.inspect, need_install, sess.browser.clone())
                    })
                })
                .unwrap_or((false, false, None));
            if let Some(browser) = browser {
                if inspect {
                    if let Some(frame) = browser.main_frame() {
                        if leave {
                            frame.execute_java_script(
                                Some(&cef::CefString::from(CLEAR_INSPECT_OVERLAY_JS)),
                                None,
                                1,
                            );
                        } else {
                            if need_install {
                                frame.execute_java_script(
                                    Some(&cef::CefString::from(INSTALL_INSPECT_HOVER_JS)),
                                    None,
                                    1,
                                );
                            }
                            let js = build_hover_call_js(x, y);
                            frame.execute_java_script(
                                Some(&cef::CefString::from(js.as_str())),
                                None,
                                1,
                            );
                        }
                    }
                } else if let Some(host) = browser.host() {
                    let move_ev = MouseEvent { x, y, modifiers: 0 };
                    host.send_mouse_move_event(Some(&move_ev), i32::from(leave));
                }
            }
            false
        }
        BrowserEngineCommand::PointerClick { preview_id, x, y } => {
            dispatch_pointer_event(shared, &preview_id, PreviewPointerPhase::Down, x, y, 1);
            dispatch_pointer_event(shared, &preview_id, PreviewPointerPhase::Up, x, y, 1);
            false
        }
        BrowserEngineCommand::Pointer {
            preview_id,
            phase,
            x,
            y,
            clicks,
        } => {
            dispatch_pointer_event(shared, &preview_id, phase, x, y, clicks);
            false
        }
        BrowserEngineCommand::EditAction { preview_id, action } => {
            if let Some(browser) = browser_for(shared, &preview_id)
                && let Some(frame) = browser.focused_frame().or_else(|| browser.main_frame())
            {
                match action {
                    PreviewEditAction::Copy => frame.copy(),
                    PreviewEditAction::Cut => frame.cut(),
                    PreviewEditAction::Paste => frame.paste(),
                    PreviewEditAction::SelectAll => frame.select_all(),
                }
            }
            false
        }
        BrowserEngineCommand::KeyPress { preview_id, key } => {
            if let Ok(mut s) = shared.lock() {
                s.note_input();
            }
            if let Some(spec) = parse_key_spec(&key)
                && let Some(host) = browser_for(shared, &preview_id).and_then(|b| b.host())
            {
                let down = KeyEvent {
                    type_: KeyEventType::RAWKEYDOWN,
                    modifiers: spec.modifiers,
                    windows_key_code: spec.windows_key_code,
                    native_key_code: spec.native_key_code,
                    character: spec.character,
                    unmodified_character: spec.unmodified_character,
                    ..KeyEvent::default()
                };
                host.send_key_event(Some(&down));
                if spec.is_char_input && spec.character != 0 {
                    let ch = KeyEvent {
                        type_: KeyEventType::CHAR,
                        modifiers: spec.modifiers,
                        windows_key_code: spec.windows_key_code,
                        native_key_code: spec.native_key_code,
                        character: spec.character,
                        unmodified_character: spec.unmodified_character,
                        ..KeyEvent::default()
                    };
                    host.send_key_event(Some(&ch));
                }
                let up = KeyEvent {
                    type_: KeyEventType::KEYUP,
                    modifiers: spec.modifiers,
                    windows_key_code: spec.windows_key_code,
                    native_key_code: spec.native_key_code,
                    character: spec.character,
                    unmodified_character: spec.unmodified_character,
                    ..KeyEvent::default()
                };
                host.send_key_event(Some(&up));
            }
            false
        }
        BrowserEngineCommand::Scroll {
            preview_id,
            dx,
            dy,
            x,
            y,
        } => {
            let (browser, dims) = shared
                .lock()
                .ok()
                .and_then(|mut s| {
                    s.note_input();
                    s.sessions
                        .get(&preview_id)
                        .map(|sess| (sess.browser.clone(), sess.effective_dimensions()))
                })
                .unwrap_or((None, (1280, 800)));
            if let Some(host) = browser.and_then(|b| b.host()) {
                let mouse = MouseEvent {
                    x: x.unwrap_or((dims.0 / 2) as i32),
                    y: y.unwrap_or((dims.1 / 2) as i32),
                    modifiers: 0,
                };
                // Invert dy so positive dy scrolls down cleanly like the UI wheel.
                host.send_mouse_wheel_event(Some(&mouse), -dx, -dy);
            }
            false
        }
        BrowserEngineCommand::SetInspect {
            preview_id,
            enabled,
        } => {
            let browser = {
                let Ok(mut s) = shared.lock() else {
                    return false;
                };
                if let Some(sess) = s.sessions.get_mut(&preview_id) {
                    sess.inspect = enabled;
                    if enabled {
                        sess.hover_js_url = Some(sess.url.clone());
                    }
                    sess.browser.clone()
                } else {
                    None
                }
            };
            if let Some(browser) = browser {
                if let Some(frame) = browser.main_frame() {
                    let script = if enabled {
                        INSTALL_INSPECT_HOVER_JS
                    } else {
                        CLEAR_INSPECT_OVERLAY_JS
                    };
                    frame.execute_java_script(Some(&cef::CefString::from(script)), None, 1);
                }
                if !enabled && let Some(host) = browser.host() {
                    host.invalidate(PaintElementType::VIEW);
                }
            }
            false
        }
        BrowserEngineCommand::PickAt { preview_id, x, y } => {
            if let Some(browser) = browser_for(shared, &preview_id) {
                let js = build_pick_at_js(x, y);
                let _ = send_frame_message(&browser, PICK_MSG_NAME, "pick", &js);
            }
            false
        }
        BrowserEngineCommand::DomAction {
            request_id,
            preview_id,
            action,
        } => {
            handle_dom_action(shared, request_id, preview_id, action);
            false
        }
        BrowserEngineCommand::ClearSession { preview_id } => {
            let (persistent, ctx, browsers): (bool, Option<RequestContext>, Vec<Browser>) = shared
                .lock()
                .ok()
                .and_then(|s| {
                    let target = s.sessions.get(&preview_id)?;
                    let proj = target.project_id.clone();
                    let persistent = target.persistent;
                    let ctx = target.context.clone();
                    let browsers = s
                        .sessions
                        .values()
                        .filter(|other| other.project_id == proj && other.persistent == persistent)
                        .filter_map(|other| other.browser.clone())
                        .collect();
                    Some((persistent, ctx, browsers))
                })
                .unwrap_or((false, None, Vec::new()));
            if let Some(ctx) = ctx
                && let Some(mgr) = ctx.cookie_manager(None)
            {
                mgr.delete_cookies(None, None, None);
                if persistent {
                    let _ = mgr.flush_store(None);
                }
            }
            for browser in browsers {
                if let Some(frame) = browser.main_frame() {
                    frame.execute_java_script(
                        Some(&cef::CefString::from(
                            "(function(){ try{localStorage.clear();sessionStorage.clear();}catch(_){} })()",
                        )),
                        None,
                        1,
                    );
                }
            }
            false
        }
        BrowserEngineCommand::SetPersistent {
            preview_id,
            persistent,
        } => {
            let switch = if let Ok(mut s) = shared.lock() {
                let meta = s.sessions.get(&preview_id).and_then(|sess| {
                    if sess.persistent == persistent {
                        None
                    } else {
                        let target_url = if sess.url != "about:blank" {
                            Some(sess.url.clone())
                        } else {
                            sess.pending_url.clone()
                        };
                        Some((sess.project_id.clone(), target_url))
                    }
                });
                if let Some((project_id, target_url)) = meta {
                    let new_ctx = s.context_for(&project_id, persistent);
                    let sess = s.sessions.get_mut(&preview_id).unwrap();
                    sess.persistent = persistent;
                    sess.browser_gen += 1;
                    let next_gen = sess.browser_gen;
                    let old_browser = sess.browser.take();
                    sess.context = Some(new_ctx.clone());
                    sess.pending_url = target_url.clone();
                    sess.loading = target_url.is_some();
                    sess.pending_history_fallback = None;
                    Some((next_gen, new_ctx, old_browser))
                } else {
                    None
                }
            } else {
                None
            };
            if let Some((next_gen, new_ctx, old_browser)) = switch {
                if let Some(host) = old_browser.and_then(|b| b.host()) {
                    host.close_browser(1);
                }
                spawn_browser_for_session(shared, &preview_id, next_gen, new_ctx);
            }
            false
        }
        BrowserEngineCommand::Shutdown => true,
    }
}

fn handle_dom_action(
    shared: &Arc<Mutex<SharedState>>,
    request_id: String,
    preview_id: String,
    action: PreviewDomAction,
) {
    let action_kind = match &action {
        PreviewDomAction::Click { .. } => "click",
        PreviewDomAction::Get { .. } => "get",
        PreviewDomAction::Wait { .. } => "wait",
        _ => "other",
    };

    if let PreviewDomAction::Press { key, .. } = &action
        && is_preview_paste_chord(key)
    {
        shared
            .lock()
            .unwrap()
            .emit(BrowserEngineEvent::DomActionResult {
                request_id,
                preview_id,
                ok: false,
                data: None,
                error: Some(selt_shared::web_preview::PREVIEW_PASTE_CHORD_ERROR.to_string()),
            });
        return;
    }

    let Some(browser) = browser_for(shared, &preview_id) else {
        shared
            .lock()
            .unwrap()
            .emit(BrowserEngineEvent::DomActionResult {
                request_id,
                preview_id,
                ok: false,
                data: None,
                error: Some("Preview session not found".to_string()),
            });
        return;
    };

    if let PreviewDomAction::Wait { ms, selector, text } = &action {
        if let Some(delay) = ms {
            let deadline = Instant::now() + Duration::from_millis((*delay).min(20_000));
            shared.lock().unwrap().pending_waits.push(PendingWait {
                request_id,
                preview_id,
                js: None,
                deadline,
                next_probe: deadline,
                probe_id: None,
                probe_sent_at: None,
            });
            return;
        }
        if selector.is_some() || text.is_some() {
            let js = match build_dom_action_js(&action) {
                Ok(j) => j,
                Err(err) => {
                    shared
                        .lock()
                        .unwrap()
                        .emit(BrowserEngineEvent::DomActionResult {
                            request_id,
                            preview_id,
                            ok: false,
                            data: None,
                            error: Some(err),
                        });
                    return;
                }
            };
            shared.lock().unwrap().pending_waits.push(PendingWait {
                request_id,
                preview_id,
                js: Some(js),
                deadline: Instant::now() + WAIT_TIMEOUT,
                next_probe: Instant::now(),
                probe_id: None,
                probe_sent_at: None,
            });
            return;
        }
        shared
            .lock()
            .unwrap()
            .emit(BrowserEngineEvent::DomActionResult {
                request_id,
                preview_id,
                ok: true,
                data: Some(serde_json::json!({ "waited": true })),
                error: None,
            });
        return;
    }

    let js = match build_dom_action_js(&action) {
        Ok(j) => j,
        Err(err) => {
            shared
                .lock()
                .unwrap()
                .emit(BrowserEngineEvent::DomActionResult {
                    request_id,
                    preview_id,
                    ok: false,
                    data: None,
                    error: Some(err),
                });
            return;
        }
    };

    {
        let mut guard = shared.lock().unwrap();
        guard.pending_dom.insert(
            request_id.clone(),
            PendingDomEntry {
                preview_id: preview_id.clone(),
                action_kind,
                ok: false,
                data: None,
                error: None,
                deferred_click: None,
            },
        );
    }
    if !send_frame_message(&browser, DOM_MSG_NAME, &request_id, &js) {
        let mut guard = shared.lock().unwrap();
        guard.pending_dom.remove(&request_id);
        guard.emit(BrowserEngineEvent::DomActionResult {
            request_id,
            preview_id,
            ok: false,
            data: None,
            error: Some("Page frame is not ready".to_string()),
        });
    }
}

pub(crate) fn run_cef_main() -> io::Result<()> {
    #[cfg(target_os = "macos")]
    let exe = std::env::current_exe()?;
    #[cfg(target_os = "macos")]
    let is_helper = std::env::args().any(|a| a.starts_with("--type="));

    #[cfg(target_os = "macos")]
    let (_fw_guard, fallback_fw_dir) =
        crate::cef_mac::FrameworkGuard::load(&exe, is_helper).map_err(io::Error::other)?;

    let _ = cef::api_hash(cef::sys::CEF_API_VERSION_LAST, 0);
    let args = Args::new();
    let mut app = create_cef_app();

    let exit_code = cef::execute_process(
        Some(args.as_main_args()),
        Some(&mut app),
        std::ptr::null_mut(),
    );
    if exit_code >= 0 {
        std::process::exit(exit_code);
    }

    #[cfg(target_os = "macos")]
    crate::cef_mac::init_ns_application();

    let (raw_cache_dir, cleanup_cache_on_exit) =
        match std::env::var_os("SELT_PREVIEW_CACHE_DIR").filter(|v| !v.is_empty()) {
            Some(dir) => {
                let p = PathBuf::from(dir);
                ensure_private_dir(&p)?;
                (p, false)
            }
            None => (create_private_temp_dir("selt-cef-cache", &CACHE_SEQ)?, true),
        };
    let root_cache_dir = raw_cache_dir.canonicalize().unwrap_or(raw_cache_dir);

    #[cfg_attr(not(target_os = "macos"), allow(unused_mut))]
    let mut settings = Settings {
        no_sandbox: 1,
        windowless_rendering_enabled: 1,
        multi_threaded_message_loop: 0,
        external_message_pump: 0,
        log_severity: LogSeverity::ERROR,
        root_cache_path: cef::CefString::from(root_cache_dir.to_string_lossy().as_ref()),
        ..Settings::default()
    };

    #[cfg(target_os = "macos")]
    {
        let (main_bundle, helper_path, fw_dir) =
            crate::cef_mac::detect_bundle_paths(&exe, fallback_fw_dir.as_deref());
        if let Some(bundle) = main_bundle {
            settings.main_bundle_path = cef::CefString::from(bundle.to_string_lossy().as_ref());
        }
        if let Some(helper) = helper_path {
            settings.browser_subprocess_path =
                cef::CefString::from(helper.to_string_lossy().as_ref());
        }
        if let Some(fw) = fw_dir {
            settings.framework_dir_path = cef::CefString::from(fw.to_string_lossy().as_ref());
        }
    }

    if cef::initialize(
        Some(args.as_main_args()),
        Some(&settings),
        Some(&mut app),
        std::ptr::null_mut(),
    ) == 0
    {
        return Err(io::Error::other("cef::initialize returned 0"));
    }

    let (emitter_guard, emitter_tx) = EventEmitter::new()?;
    let fallback_frames_dir = create_private_temp_dir("selt-frames", &CACHE_SEQ)?;
    let idle_init = Instant::now() - Duration::from_secs(5);
    let shared = Arc::new(Mutex::new(SharedState {
        emitter: emitter_tx,
        root_cache_dir: root_cache_dir.clone(),
        fallback_frames_dir: fallback_frames_dir.clone(),
        sessions: HashMap::new(),
        ephemeral_contexts: HashMap::new(),
        persistent_contexts: HashMap::new(),
        pending_dom: HashMap::new(),
        pending_waits: Vec::new(),
        wait_probe_seq: 0,
        wait_probe_results: HashMap::new(),
        last_input_at: idle_init,
        last_paint_at: idle_init,
        last_activity_at: idle_init,
    }));

    let (cmd_tx, cmd_rx) = mpsc::channel::<BrowserEngineCommand>();
    let cmd_emitter = shared.lock().unwrap().emitter.clone();
    thread::Builder::new()
        .name("selt-cef-stdin".to_string())
        .spawn(move || {
            let stdin = io::stdin();
            for line in stdin.lock().lines() {
                let Ok(raw) = line else {
                    break;
                };
                let trimmed = raw.trim();
                if trimmed.is_empty() {
                    continue;
                }
                match serde_json::from_str::<BrowserEngineCommand>(trimmed) {
                    Ok(cmd) => {
                        let is_shutdown = matches!(cmd, BrowserEngineCommand::Shutdown);
                        if cmd_tx.send(cmd).is_err() || is_shutdown {
                            break;
                        }
                    }
                    Err(err) => {
                        let _ = cmd_emitter.send(Some(BrowserEngineEvent::Fault {
                            preview_id: None,
                            message: format!("Invalid command JSON: {err}"),
                        }));
                    }
                }
            }
            let _ = cmd_tx.send(BrowserEngineCommand::Shutdown);
        })
        .map_err(io::Error::other)?;

    shared.lock().unwrap().emit(BrowserEngineEvent::Ready {
        backend: "cef-osr".to_string(),
    });

    pump_until_shutdown(&shared, &cmd_rx);

    let (browsers, persistent_ctxs): (Vec<Browser>, Vec<RequestContext>) =
        if let Ok(mut s) = shared.lock() {
            let browsers = s
                .sessions
                .drain()
                .filter_map(|(_, sess)| sess.browser)
                .collect();
            let ctxs = s.persistent_contexts.drain().map(|(_, c)| c).collect();
            s.ephemeral_contexts.clear();
            (browsers, ctxs)
        } else {
            (Vec::new(), Vec::new())
        };
    for ctx in &persistent_ctxs {
        if let Some(mgr) = ctx.cookie_manager(None) {
            let _ = mgr.flush_store(None);
        }
    }
    for b in browsers {
        if let Some(host) = b.host() {
            host.close_browser(1);
        }
    }
    drop(persistent_ctxs);

    let close_deadline = Instant::now() + Duration::from_millis(800);
    while Instant::now() < close_deadline {
        cef::do_message_loop_work();
        thread::sleep(Duration::from_millis(10));
    }

    cef::shutdown();
    drop(emitter_guard);
    if cleanup_cache_on_exit {
        let _ = std::fs::remove_dir_all(&root_cache_dir);
    }
    let _ = std::fs::remove_dir_all(&fallback_frames_dir);
    Ok(())
}

fn coalesce_commands(raw: Vec<BrowserEngineCommand>) -> Vec<BrowserEngineCommand> {
    let mut out: Vec<BrowserEngineCommand> = Vec::with_capacity(raw.len());
    for cmd in raw {
        match (out.last_mut(), cmd) {
            (
                Some(BrowserEngineCommand::Hover {
                    preview_id: pid_a,
                    x: ax,
                    y: ay,
                    leave: false,
                }),
                BrowserEngineCommand::Hover {
                    preview_id: pid_b,
                    x: bx,
                    y: by,
                    leave: false,
                },
            ) if *pid_a == pid_b => {
                *ax = bx;
                *ay = by;
            }
            (
                Some(BrowserEngineCommand::Scroll {
                    preview_id: pid_a,
                    dx: adx,
                    dy: ady,
                    x: ax,
                    y: ay,
                }),
                BrowserEngineCommand::Scroll {
                    preview_id: pid_b,
                    dx: bdx,
                    dy: bdy,
                    x: bx,
                    y: by,
                },
            ) if *pid_a == pid_b => {
                *adx = adx.saturating_add(bdx);
                *ady = ady.saturating_add(bdy);
                *ax = bx.or(*ax);
                *ay = by.or(*ay);
            }
            (
                Some(BrowserEngineCommand::Resize {
                    preview_id: pid_a,
                    width: aw,
                    height: ah,
                    scale_millis: asc,
                }),
                BrowserEngineCommand::Resize {
                    preview_id: pid_b,
                    width: bw,
                    height: bh,
                    scale_millis: bsc,
                },
            ) if *pid_a == pid_b => {
                *aw = bw;
                *ah = bh;
                *asc = bsc.or(*asc);
            }
            (_, cmd) => out.push(cmd),
        }
    }
    out
}

fn pump_until_shutdown(shared: &Arc<Mutex<SharedState>>, cmd_rx: &Receiver<BrowserEngineCommand>) {
    let mut batch = Vec::new();
    loop {
        while let Ok(cmd) = cmd_rx.try_recv() {
            batch.push(cmd);
        }
        if !batch.is_empty() {
            let drained = std::mem::take(&mut batch);
            for cmd in coalesce_commands(drained) {
                if handle_command(shared, cmd) {
                    return;
                }
            }
        }
        cef::do_message_loop_work();
        tick_pending_work(shared);
        let wait = shared
            .lock()
            .ok()
            .map(|s| next_pump_wait(&s, Instant::now()))
            .unwrap_or(PUMP_IDLE_INTERVAL);
        match cmd_rx.recv_timeout(wait) {
            Ok(first) => batch.push(first),
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => return,
        }
    }
}
