//! Chromium Embedded Framework (`cef-rs`) off-screen rendering backend.
//!
//! Preserves the line-delimited JSONL `BrowserEngineCommand` / `BrowserEngineEvent`
//! protocol while running Chromium multi-process OSR inside `SeltBrowserEngine.app`.

#![cfg(feature = "cef")]

use std::collections::HashMap;
use std::io::{self, BufRead};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use cef::args::Args;
use cef::rc::Rc;
use cef::{
    Browser, BrowserSettings, CefStringList, CompletionCallback, Cookie, CookieManager,
    CookieVisitor, DevToolsMessageObserver, ImplBrowser, ImplBrowserHost, ImplCompletionCallback,
    ImplCookieManager, ImplCookieVisitor, ImplDevToolsMessageObserver, ImplDictionaryValue,
    ImplFrame, ImplRequestContext, KeyEvent, KeyEventType, LogSeverity, MouseButtonType,
    MouseEvent, PaintElementType, Range, RequestContext, Settings, WindowInfo,
    WrapCompletionCallback, WrapCookieVisitor, WrapDevToolsMessageObserver,
    wrap_completion_callback, wrap_cookie_visitor, wrap_dev_tools_message_observer,
};
use selt_computer::{DEFAULT_BATCH_BUDGET_MS, DEFAULT_SETTLE_NAVIGATION_MAX_MS};
use selt_shared::web_preview::{
    BrowserEngineCommand, BrowserEngineEvent, MAX_OPEN_PREVIEWS, PreviewBatchStep,
    PreviewDomAction, PreviewEditAction, PreviewErrorSource, PreviewMouseButton,
    PreviewPointerPhase, WebPreviewViewport, cookie_domain_matches_host, host_matches_site,
    normalize_preview_url, preview_url_origin, validate_preview_batch_steps, verify_preview_origin,
};
use std::collections::VecDeque;

use crate::cef_app::create_cef_app;
use crate::cef_dom::{
    CLEAR_INSPECT_OVERLAY_JS, DOM_MSG_NAME, INSTALL_INSPECT_HOVER_JS, PICK_MSG_NAME,
    build_dom_action_js, build_hover_call_js, build_pick_at_js,
};
use crate::cef_handlers::create_selt_client;
use crate::cef_keys::{
    EVENTFLAG_LEFT_MOUSE_BUTTON, EVENTFLAG_MIDDLE_MOUSE_BUTTON, EVENTFLAG_RIGHT_MOUSE_BUTTON,
    cef_modifiers_from_preview, parse_key_spec,
};
use crate::cef_requests::validate_navigation_url_nonblocking;
use crate::cef_scheduler::{
    HISTORY_FALLBACK_SETTLE_DELAY, PUMP_IDLE_INTERVAL, next_pump_wait, tick_pending_work,
};
use crate::cef_state::{
    BATCH_INNER_PREFIX, BatchPhase, CLICK_SETTLE_GRACE, CLICK_SETTLE_MAX, CefSessionState,
    DOM_ACTION_TIMEOUT, EventEmitter, InFlightNetTracker, MAX_FRAMEBUFFER_DIM,
    NATIVE_ACTION_SETTLE_GRACE, PendingBatch, PendingClearSession, PendingClick, PendingDomEntry,
    PendingDrag, PendingHistoryFallback, PendingNativeAction, PendingWait, SHUTTING_DOWN,
    SharedState, browser_for, build_private_request_context, create_private_temp_dir,
    ensure_private_dir, get_or_create_context, send_frame_message,
};

const WAIT_TIMEOUT: Duration = Duration::from_secs(20);
const COOKIE_CLEAR_TIMEOUT: Duration = Duration::from_millis(500);
const CLEAR_SESSION_STORAGE_JS: &str =
    "(function(){try{localStorage.clear();}catch(_){}try{sessionStorage.clear();}catch(_){}})()";
static CACHE_SEQ: AtomicU64 = AtomicU64::new(1);
static NEXT_DEVTOOLS_MSG_ID: AtomicI32 = AtomicI32::new(1);

wrap_dev_tools_message_observer! {
    struct ClearStorageObserver {
        expected_id: i32,
        done: Arc<AtomicBool>,
    }

    impl DevToolsMessageObserver {
        fn on_dev_tools_method_result(
            &self,
            _browser: Option<&mut Browser>,
            message_id: ::std::os::raw::c_int,
            _success: ::std::os::raw::c_int,
            _result: Option<&[u8]>,
        ) {
            if message_id == self.expected_id {
                self.done.store(true, Ordering::Release);
            }
        }

        fn on_dev_tools_agent_detached(&self, _browser: Option<&mut Browser>) {
            self.done.store(true, Ordering::Release);
        }
    }
}

wrap_completion_callback! {
    struct FlushDoneCallback {
        done: Arc<AtomicBool>,
    }

    impl CompletionCallback {
        fn on_complete(&self) {
            self.done.store(true, Ordering::Release);
        }
    }
}

struct SiteDeleteGuard {
    mgr: CookieManager,
    deleted: AtomicBool,
    done: Arc<AtomicBool>,
}

impl Drop for SiteDeleteGuard {
    fn drop(&mut self) {
        if SHUTTING_DOWN.load(Ordering::Acquire) {
            self.done.store(true, Ordering::Release);
            return;
        }
        if self.deleted.load(Ordering::Acquire) {
            let mut cb = FlushDoneCallback::new(Arc::clone(&self.done));
            if self.mgr.flush_store(Some(&mut cb)) == 0 {
                self.done.store(true, Ordering::Release);
            }
        } else {
            self.done.store(true, Ordering::Release);
        }
    }
}

wrap_cookie_visitor! {
    struct SiteCookieDeleterVisitor {
        target_host: String,
        guard: Arc<SiteDeleteGuard>,
    }

    impl CookieVisitor {
        fn visit(
            &self,
            cookie: Option<&Cookie>,
            _count: ::std::os::raw::c_int,
            _total: ::std::os::raw::c_int,
            delete_cookie: Option<&mut ::std::os::raw::c_int>,
        ) -> ::std::os::raw::c_int {
            if let Some(c) = cookie {
                let domain = c.domain.to_string();
                if cookie_domain_matches_host(&domain, &self.target_host)
                    || host_matches_site(&domain, &self.target_host)
                {
                    if let Some(flag) = delete_cookie {
                        *flag = 1;
                    }
                    self.guard.deleted.store(true, Ordering::Release);
                }
            }
            1
        }
    }
}

fn mouse_button_mapping(button: PreviewMouseButton) -> (MouseButtonType, u32) {
    match button {
        PreviewMouseButton::Left => (MouseButtonType::LEFT, EVENTFLAG_LEFT_MOUSE_BUTTON),
        PreviewMouseButton::Middle => (MouseButtonType::MIDDLE, EVENTFLAG_MIDDLE_MOUSE_BUTTON),
        PreviewMouseButton::Right => (MouseButtonType::RIGHT, EVENTFLAG_RIGHT_MOUSE_BUTTON),
    }
}

pub(crate) fn zoom_factor(browser: &Browser) -> f64 {
    let level = browser.host().map(|h| h.zoom_level()).unwrap_or(0.0);
    1.2_f64.powf(level)
}

pub(crate) fn dispatch_native_click_ex(
    browser: &Browser,
    x: i32,
    y: i32,
    button: PreviewMouseButton,
    clicks: u32,
) {
    if let Some(host) = browser.host() {
        host.set_focus(1);
        let (cef_btn, btn_flag) = mouse_button_mapping(button);
        let total_clicks = clicks.clamp(1, 3);
        let move_ev = MouseEvent { x, y, modifiers: 0 };
        host.send_mouse_move_event(Some(&move_ev), 0);
        for count in 1..=total_clicks {
            let down_ev = MouseEvent {
                x,
                y,
                modifiers: btn_flag,
            };
            let up_ev = MouseEvent { x, y, modifiers: 0 };
            host.send_mouse_click_event(Some(&down_ev), cef_btn, 0, count as i32);
            host.send_mouse_click_event(Some(&up_ev), cef_btn, 1, count as i32);
        }
    }
}

pub(crate) fn dispatch_drag_step(browser: &Browser, phase: PreviewPointerPhase, vx: i32, vy: i32) {
    let Some(host) = browser.host() else {
        return;
    };
    match phase {
        PreviewPointerPhase::Down => {
            host.set_focus(1);
            let move_ev = MouseEvent {
                x: vx,
                y: vy,
                modifiers: 0,
            };
            let down_ev = MouseEvent {
                x: vx,
                y: vy,
                modifiers: EVENTFLAG_LEFT_MOUSE_BUTTON,
            };
            host.send_mouse_move_event(Some(&move_ev), 0);
            host.send_mouse_click_event(Some(&down_ev), MouseButtonType::LEFT, 0, 1);
        }
        PreviewPointerPhase::Move => {
            let move_ev = MouseEvent {
                x: vx,
                y: vy,
                modifiers: EVENTFLAG_LEFT_MOUSE_BUTTON,
            };
            host.send_mouse_move_event(Some(&move_ev), 0);
        }
        PreviewPointerPhase::Up => {
            let move_ev = MouseEvent {
                x: vx,
                y: vy,
                modifiers: EVENTFLAG_LEFT_MOUSE_BUTTON,
            };
            let up_ev = MouseEvent {
                x: vx,
                y: vy,
                modifiers: 0,
            };
            host.send_mouse_move_event(Some(&move_ev), 0);
            host.send_mouse_click_event(Some(&up_ev), MouseButtonType::LEFT, 1, 1);
        }
    }
}

pub(crate) fn verify_live_origin(
    browser: &Browser,
    sess_url: &str,
    expected_origin: Option<&str>,
) -> Result<(), String> {
    let Some(expected_raw) = expected_origin.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(());
    };
    let expected = preview_url_origin(expected_raw)
        .ok_or_else(|| format!("Invalid expected_origin: {expected_raw}"))?;
    let live_url = browser
        .main_frame()
        .map(|f| cef::CefString::from(&f.url()).to_string())
        .filter(|u| !u.is_empty())
        .unwrap_or_else(|| sess_url.to_string());
    verify_preview_origin(&live_url, Some(&expected))
}

pub(crate) fn dispatch_native_hover(browser: &Browser, x: i32, y: i32) {
    if let Some(host) = browser.host() {
        let move_ev = MouseEvent { x, y, modifiers: 0 };
        host.send_mouse_move_event(Some(&move_ev), 0);
    }
}

pub(crate) fn dispatch_native_key(browser: &Browser, key: &str) {
    let Some(spec) = parse_key_spec(key) else {
        return;
    };
    let Some(host) = browser.host() else {
        return;
    };
    host.set_focus(1);
    #[cfg(target_os = "macos")]
    {
        let mod_mask = crate::cef_keys::EVENTFLAG_COMMAND_DOWN
            | crate::cef_keys::EVENTFLAG_CONTROL_DOWN
            | crate::cef_keys::EVENTFLAG_ALT_DOWN;
        let cmd_no_ctrl_alt =
            (spec.modifiers & mod_mask) == crate::cef_keys::EVENTFLAG_COMMAND_DOWN;
        let cmd_only =
            cmd_no_ctrl_alt && (spec.modifiers & crate::cef_keys::EVENTFLAG_SHIFT_DOWN) == 0;
        if let Some(frame) = browser.focused_frame().or_else(|| browser.main_frame()) {
            if cmd_no_ctrl_alt && spec.windows_key_code == b'V' as i32 {
                frame.paste();
                return;
            }
            if cmd_only {
                if spec.windows_key_code == b'C' as i32 {
                    frame.copy();
                    return;
                }
                if spec.windows_key_code == b'X' as i32 {
                    frame.cut();
                    return;
                }
                if spec.windows_key_code == b'A' as i32 {
                    frame.select_all();
                    return;
                }
            }
        }
    }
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
            windows_key_code: spec.character as i32,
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

pub(crate) fn dispatch_native_text(browser: &Browser, text: &str) {
    let Some(host) = browser.host() else {
        return;
    };
    host.set_focus(1);
    let invalid_range = Range {
        from: u32::MAX,
        to: u32::MAX,
    };
    let mut buf = [0u8; 4];
    let mut chars = text.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\r' {
            if chars.peek() == Some(&'\n') {
                chars.next();
            }
            dispatch_native_key(browser, "Enter");
        } else if ch == '\n' {
            dispatch_native_key(browser, "Enter");
        } else if ch == '\t' {
            dispatch_native_key(browser, "Tab");
        } else if ch == ' ' {
            dispatch_native_key(browser, "Space");
        } else if ch.is_ascii() {
            let s: &str = ch.encode_utf8(&mut buf);
            if s == "+" {
                dispatch_native_key(browser, "Plus");
            } else if parse_key_spec(s).is_some() {
                dispatch_native_key(browser, s);
            } else {
                host.ime_commit_text(Some(&cef::CefString::from(s)), Some(&invalid_range), 0);
            }
        } else {
            let s: &str = ch.encode_utf8(&mut buf);
            host.ime_commit_text(Some(&cef::CefString::from(s)), Some(&invalid_range), 0);
        }
    }
}

pub(crate) fn emit_settled_navigated_if_idle(shared: &Arc<Mutex<SharedState>>, preview_id: &str) {
    let mut browser_for_invalidate: Option<Browser> = None;
    if let Ok(mut guard) = shared.lock() {
        let s = &mut *guard;
        let ev = s.sessions.get(preview_id).and_then(|sess| {
            (!sess.loading).then(|| {
                let ev = BrowserEngineEvent::Navigated {
                    preview_id: preview_id.to_string(),
                    url: sess.url.clone(),
                    title: sess.title.clone(),
                    loading: false,
                    can_go_back: sess.can_go_back,
                    can_go_forward: sess.can_go_forward,
                    nav_seq: sess.nav_seq,
                };
                (ev, sess.browser.clone())
            })
        });
        if let Some((ev, browser)) = ev {
            let _ = s.emitter.send(Some(ev));
            if !s.republish_current_frame(preview_id) {
                browser_for_invalidate = browser;
            }
        }
    }
    if let Some(host) = browser_for_invalidate.and_then(|b| b.host()) {
        host.invalidate(PaintElementType::VIEW);
    }
}

pub(crate) fn spawn_browser_for_session(
    shared: &Arc<Mutex<SharedState>>,
    preview_id: &str,
    browser_gen: u64,
    main_is_localhost: Arc<AtomicBool>,
    mut req_ctx: RequestContext,
) {
    #[cfg(target_os = "linux")]
    let window_info = WindowInfo::default().set_as_windowless(0);
    #[cfg(not(target_os = "linux"))]
    let window_info = WindowInfo::default().set_as_windowless(std::ptr::null_mut());
    let mut client = create_selt_client(
        preview_id.to_string(),
        browser_gen,
        main_is_localhost,
        Arc::clone(shared),
    );
    let browser_settings = BrowserSettings {
        windowless_frame_rate: 60,
        background_color: 0xffffffff,
        ..BrowserSettings::default()
    };
    let pending_counter = shared
        .lock()
        .ok()
        .map(|s| Arc::clone(&s.pending_browser_creations));
    if let Some(ref counter) = pending_counter {
        counter.fetch_add(1, Ordering::AcqRel);
    }
    let started = cef::browser_host_create_browser(
        Some(&window_info),
        Some(&mut client),
        Some(&cef::CefString::from("about:blank")),
        Some(&browser_settings),
        None,
        Some(&mut req_ctx),
    );
    if started == 0
        && let Some(counter) = pending_counter
    {
        let _ = counter.try_update(Ordering::AcqRel, Ordering::Acquire, |n| {
            Some(n.saturating_sub(1))
        });
    }
}

#[allow(clippy::too_many_arguments)]
fn dispatch_pointer_event(
    shared: &Arc<Mutex<SharedState>>,
    preview_id: &str,
    phase: PreviewPointerPhase,
    x: i32,
    y: i32,
    clicks: u32,
    button: PreviewMouseButton,
    modifiers: u32,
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
            let zf = zoom_factor(&browser);
            let px = (x as f64 / zf).round() as i32;
            let py = (y as f64 / zf).round() as i32;
            let js = build_pick_at_js(px, py);
            let _ = send_frame_message(&browser, PICK_MSG_NAME, "pick", &js);
        }
        return;
    }
    if let Some(host) = browser.host() {
        let click_count = clicks.max(1) as i32;
        let (cef_btn, btn_flag) = mouse_button_mapping(button);
        let key_mods = cef_modifiers_from_preview(modifiers);
        match phase {
            PreviewPointerPhase::Down => {
                host.set_focus(1);
                let move_ev = MouseEvent {
                    x,
                    y,
                    modifiers: key_mods,
                };
                let down_ev = MouseEvent {
                    x,
                    y,
                    modifiers: key_mods | btn_flag,
                };
                host.send_mouse_move_event(Some(&move_ev), 0);
                host.send_mouse_click_event(Some(&down_ev), cef_btn, 0, click_count);
            }
            PreviewPointerPhase::Move => {
                let move_ev = MouseEvent {
                    x,
                    y,
                    modifiers: key_mods | btn_flag,
                };
                host.send_mouse_move_event(Some(&move_ev), 0);
            }
            PreviewPointerPhase::Up => {
                let up_ev = MouseEvent {
                    x,
                    y,
                    modifiers: key_mods,
                };
                host.send_mouse_click_event(Some(&up_ev), cef_btn, 1, click_count);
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
            private,
            width,
            height,
            scale_millis,
        } => {
            let can_create = {
                let guard = shared.lock().unwrap_or_else(|e| e.into_inner());
                if !guard.sessions.contains_key(&preview_id)
                    && guard.sessions.len() >= MAX_OPEN_PREVIEWS
                {
                    guard.emit(BrowserEngineEvent::Fault {
                        preview_id: Some(preview_id.clone()),
                        message: format!("Maximum of {MAX_OPEN_PREVIEWS} open previews reached"),
                    });
                    false
                } else {
                    true
                }
            };
            if !can_create {
                return false;
            }
            let Some(ctx) = get_or_create_context(shared, private) else {
                shared
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .emit(BrowserEngineEvent::Fault {
                        preview_id: Some(preview_id),
                        message: "Failed to create browser RequestContext".to_string(),
                    });
                return false;
            };
            let (browser_gen, main_local, old_sess, drained_clears) = {
                let mut guard = shared.lock().unwrap_or_else(|e| e.into_inner());
                let mut old_sess = guard.sessions.remove(&preview_id);
                let mut drained = Vec::new();
                if let Some(ref mut old) = old_sess {
                    if old.private {
                        let old_ctx = old.context.take();
                        guard.retire_private_context(&preview_id, old_ctx);
                    }
                    drained = guard.purge_session_pending(&preview_id, "Preview session recreated");
                }
                let mut sess = CefSessionState::new(project_id.clone(), viewport, private);
                if let Some(old) = &old_sess {
                    sess.browser_gen = old.browser_gen + 1;
                }
                if let Some((w, h)) = width.zip(height) {
                    let cw = w.clamp(320, MAX_FRAMEBUFFER_DIM);
                    let ch = h.clamp(240, MAX_FRAMEBUFFER_DIM);
                    sess.custom_size = Some((cw, ch));
                }
                if let Some(sm) = scale_millis {
                    sess.host_scale_factor = (sm as f32 / 1000.0).clamp(1.0, 4.0);
                }
                sess.recompute_device_scale();
                if private {
                    guard
                        .private_contexts
                        .insert(preview_id.clone(), ctx.clone());
                }
                sess.context = Some(ctx.clone());
                let browser_gen = sess.browser_gen;
                let main_local = Arc::clone(&sess.main_is_localhost);
                guard.sessions.insert(preview_id.clone(), sess);
                guard.emit(BrowserEngineEvent::SessionCreated {
                    preview_id: preview_id.clone(),
                    project_id,
                });
                (browser_gen, main_local, old_sess, drained)
            };
            drop(drained_clears);
            if let Some(mut old) = old_sess {
                if let Some(host) = old.browser.take().and_then(|b| b.host()) {
                    host.close_browser(1);
                }
                drop(old);
            }
            spawn_browser_for_session(shared, &preview_id, browser_gen, main_local, ctx);
            false
        }
        BrowserEngineCommand::CloseSession { preview_id } => {
            let (removed, drained_clears) = shared
                .lock()
                .ok()
                .map(|mut s| {
                    let drained = s.purge_session_pending(&preview_id, "Preview session closed");
                    let mut sess = s.sessions.remove(&preview_id);
                    if let Some(ref mut removed_sess) = sess {
                        removed_sess.closed = true;
                        if removed_sess.private {
                            let old_ctx = removed_sess.context.take();
                            s.retire_private_context(&preview_id, old_ctx);
                        }
                    }
                    (sess, drained)
                })
                .unwrap_or((None, Vec::new()));
            drop(drained_clears);
            if let Some(sess) = removed {
                if !sess.private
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
        BrowserEngineCommand::Navigate {
            preview_id,
            url,
            nav_seq,
        } => {
            let validated = match validate_navigation_url_nonblocking(&url) {
                Ok(u) => u,
                Err(err) => {
                    if let Ok(mut guard) = shared.lock() {
                        let s = &mut *guard;
                        s.emit_error(&preview_id, PreviewErrorSource::Load, &err, Some(&url));
                        if let Some(sess) = s.sessions.get_mut(&preview_id) {
                            sess.nav_seq = sess.nav_seq.max(nav_seq);
                            sess.loading = false;
                            sess.pending_url = None;
                            sess.requested_url = None;
                            sess.pending_reload = false;
                            sess.browser_history_nav_until = None;
                            let cur_url = sess.url.clone();
                            sess.update_main_is_localhost(&cur_url);
                            let ev = BrowserEngineEvent::Navigated {
                                preview_id: preview_id.clone(),
                                url: sess.url.clone(),
                                title: sess.title.clone(),
                                loading: false,
                                can_go_back: sess.can_go_back,
                                can_go_forward: sess.can_go_forward,
                                nav_seq: sess.nav_seq,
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
                let clearing = s.pending_clears.iter().any(|c| c.preview_id == preview_id);
                if let Some(sess) = s.sessions.get_mut(&preview_id) {
                    sess.nav_seq = sess.nav_seq.max(nav_seq);
                    sess.loading = true;
                    sess.painted_for_nav = false;
                    sess.pending_reload = false;
                    sess.pending_history_fallback = None;
                    sess.pending_history_settle = None;
                    sess.browser_history_nav_until = None;
                    sess.update_main_is_localhost(&validated);
                    if sess.main_is_localhost.load(Ordering::Acquire) {
                        sess.opener_is_external = false;
                    }
                    let req_url = (validated != "about:blank").then(|| validated.clone());
                    sess.requested_url = req_url;
                    if !clearing && sess.browser.is_some() {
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
        BrowserEngineCommand::Reload {
            preview_id,
            nav_seq,
        } => {
            let (browser, load_requested_url, should_ack_idle) = shared
                .lock()
                .ok()
                .and_then(|mut s| {
                    let clearing = s.pending_clears.iter().any(|c| c.preview_id == preview_id);
                    s.sessions.get_mut(&preview_id).map(|sess| {
                        sess.nav_seq = sess.nav_seq.max(nav_seq);
                        if clearing {
                            sess.loading = true;
                            sess.painted_for_nav = false;
                            sess.pending_history_fallback = None;
                            sess.pending_history_settle = None;
                            if sess.pending_url.is_none() {
                                if sess.url == "about:blank"
                                    && let Some(req) = sess.requested_url.clone()
                                {
                                    sess.pending_url = Some(req);
                                } else {
                                    sess.pending_reload = true;
                                }
                            }
                            (None, None, false)
                        } else if sess.browser.is_some() {
                            sess.loading = true;
                            sess.painted_for_nav = false;
                            sess.pending_reload = false;
                            sess.pending_history_fallback = None;
                            sess.pending_history_settle = None;
                            let load_req = if sess.url == "about:blank" {
                                sess.requested_url.clone()
                            } else {
                                None
                            };
                            (sess.browser.clone(), load_req, false)
                        } else {
                            let idle = sess.pending_url.is_none() && !sess.loading;
                            if !idle {
                                sess.loading = true;
                                sess.painted_for_nav = false;
                            }
                            (None, None, idle)
                        }
                    })
                })
                .unwrap_or((None, None, false));
            if let Some(browser) = browser {
                if let Some(u) = load_requested_url
                    && let Some(frame) = browser.main_frame()
                {
                    frame.load_url(Some(&cef::CefString::from(u.as_str())));
                } else {
                    browser.reload_ignore_cache();
                }
            } else if should_ack_idle {
                emit_settled_navigated_if_idle(shared, &preview_id);
            }
            false
        }
        BrowserEngineCommand::Back {
            preview_id,
            nav_seq,
        } => {
            let (browser, sess_can_back) = {
                let Ok(mut s) = shared.lock() else {
                    return false;
                };
                if let Some(sess) = s.sessions.get_mut(&preview_id) {
                    sess.nav_seq = sess.nav_seq.max(nav_seq);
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
            let mut dispatched = false;
            if let Some(browser) = browser {
                if browser.can_go_back() != 0 {
                    if let Ok(mut s) = shared.lock()
                        && let Some(sess) = s.sessions.get_mut(&preview_id)
                    {
                        sess.loading = true;
                        sess.painted_for_nav = false;
                        sess.browser_history_nav_until =
                            Some(Instant::now() + Duration::from_secs(2));
                    }
                    browser.go_back();
                    dispatched = true;
                } else if sess_can_back && let Some(frame) = browser.main_frame() {
                    if let Ok(mut s) = shared.lock()
                        && let Some(sess) = s.sessions.get_mut(&preview_id)
                    {
                        sess.loading = true;
                        sess.painted_for_nav = false;
                        sess.pending_history_fallback = None;
                        sess.pending_history_settle =
                            Some(Instant::now() + HISTORY_FALLBACK_SETTLE_DELAY);
                        sess.browser_history_nav_until =
                            Some(Instant::now() + Duration::from_secs(2));
                    }
                    frame.execute_java_script(
                        Some(&cef::CefString::from("history.back()")),
                        None,
                        1,
                    );
                    dispatched = true;
                }
            }
            if !dispatched {
                emit_settled_navigated_if_idle(shared, &preview_id);
            }
            false
        }
        BrowserEngineCommand::Forward {
            preview_id,
            nav_seq,
        } => {
            let (browser, sess_can_fwd) = {
                let Ok(mut s) = shared.lock() else {
                    return false;
                };
                if let Some(sess) = s.sessions.get_mut(&preview_id) {
                    sess.nav_seq = sess.nav_seq.max(nav_seq);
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
            let mut dispatched = false;
            if let Some(browser) = browser {
                if browser.can_go_forward() != 0 {
                    if let Ok(mut s) = shared.lock()
                        && let Some(sess) = s.sessions.get_mut(&preview_id)
                    {
                        sess.loading = true;
                        sess.painted_for_nav = false;
                        sess.browser_history_nav_until =
                            Some(Instant::now() + Duration::from_secs(2));
                    }
                    browser.go_forward();
                    dispatched = true;
                } else if sess_can_fwd && let Some(frame) = browser.main_frame() {
                    if let Ok(mut s) = shared.lock()
                        && let Some(sess) = s.sessions.get_mut(&preview_id)
                    {
                        sess.loading = true;
                        sess.painted_for_nav = false;
                        sess.pending_history_fallback = None;
                        sess.pending_history_settle =
                            Some(Instant::now() + HISTORY_FALLBACK_SETTLE_DELAY);
                        sess.browser_history_nav_until =
                            Some(Instant::now() + Duration::from_secs(2));
                    }
                    frame.execute_java_script(
                        Some(&cef::CefString::from("history.forward()")),
                        None,
                        1,
                    );
                    dispatched = true;
                }
            }
            if !dispatched {
                emit_settled_navigated_if_idle(shared, &preview_id);
            }
            false
        }
        BrowserEngineCommand::SetViewport {
            preview_id,
            viewport,
        } => {
            let (browser, scale_changed) = {
                let Ok(mut s) = shared.lock() else {
                    return false;
                };
                if let Some(sess) = s.sessions.get_mut(&preview_id) {
                    sess.viewport = viewport;
                    let sc = sess.recompute_device_scale();
                    sess.pending_viewport_applied = true;
                    (sess.browser.clone(), sc)
                } else {
                    (None, false)
                }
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
        BrowserEngineCommand::Resize {
            preview_id,
            width,
            height,
            scale_millis,
        } => {
            let w = width.clamp(320, MAX_FRAMEBUFFER_DIM);
            let h = height.clamp(240, MAX_FRAMEBUFFER_DIM);
            let (browser, scale_changed) = {
                let Ok(mut s) = shared.lock() else {
                    return false;
                };
                let res = if let Some(sess) = s.sessions.get_mut(&preview_id) {
                    let prev_size = sess.custom_size;
                    sess.custom_size = Some((w, h));
                    if let Some(m) = scale_millis {
                        sess.host_scale_factor = (m as f32 / 1000.0).clamp(1.0, 4.0);
                    }
                    let sc = sess.recompute_device_scale();
                    let size_changed =
                        prev_size != Some((w, h)) && sess.viewport == WebPreviewViewport::Desktop;
                    if sc || size_changed {
                        sess.pending_viewport_applied = true;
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
            modifiers,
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
                            let zf = zoom_factor(&browser);
                            let hx = (x as f64 / zf).round() as i32;
                            let hy = (y as f64 / zf).round() as i32;
                            let js = build_hover_call_js(hx, hy);
                            frame.execute_java_script(
                                Some(&cef::CefString::from(js.as_str())),
                                None,
                                1,
                            );
                        }
                    }
                } else if let Some(host) = browser.host() {
                    let move_ev = MouseEvent {
                        x,
                        y,
                        modifiers: cef_modifiers_from_preview(modifiers),
                    };
                    host.send_mouse_move_event(Some(&move_ev), i32::from(leave));
                }
            }
            false
        }
        BrowserEngineCommand::PointerClick { preview_id, x, y } => {
            dispatch_pointer_event(
                shared,
                &preview_id,
                PreviewPointerPhase::Down,
                x,
                y,
                1,
                PreviewMouseButton::Left,
                0,
            );
            dispatch_pointer_event(
                shared,
                &preview_id,
                PreviewPointerPhase::Up,
                x,
                y,
                1,
                PreviewMouseButton::Left,
                0,
            );
            false
        }
        BrowserEngineCommand::Pointer {
            preview_id,
            phase,
            x,
            y,
            clicks,
            button,
            modifiers,
        } => {
            dispatch_pointer_event(shared, &preview_id, phase, x, y, clicks, button, modifiers);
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
                    PreviewEditAction::Undo => frame.undo(),
                    PreviewEditAction::Redo => frame.redo(),
                }
            }
            false
        }
        BrowserEngineCommand::KeyPress { preview_id, key } => {
            if let Ok(mut s) = shared.lock() {
                s.note_input();
            }
            if let Some(browser) = browser_for(shared, &preview_id) {
                dispatch_native_key(&browser, &key);
            }
            false
        }
        BrowserEngineCommand::Scroll {
            preview_id,
            dx,
            dy,
            x,
            y,
            modifiers,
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
                    modifiers: cef_modifiers_from_preview(modifiers),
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
                let zf = zoom_factor(&browser);
                let px = (x as f64 / zf).round() as i32;
                let py = (y as f64 / zf).round() as i32;
                let js = build_pick_at_js(px, py);
                let _ = send_frame_message(&browser, PICK_MSG_NAME, "pick", &js);
            }
            false
        }
        BrowserEngineCommand::DomAction {
            request_id,
            preview_id,
            action,
            expected_origin,
        } => {
            dispatch_dom_action(shared, request_id, preview_id, action, expected_origin);
            false
        }
        BrowserEngineCommand::ClearSession {
            preview_id,
            nav_seq,
        } => {
            enum ClearPlan {
                None,
                PrivateSwap {
                    next_gen: u64,
                    main_local: Arc<AtomicBool>,
                    new_ctx: RequestContext,
                    old_browser: Option<Browser>,
                    drained_clears: Vec<PendingClearSession>,
                },
                SharedSite {
                    ctx: Option<RequestContext>,
                    target_browser: Option<Browser>,
                    target_url: Option<String>,
                    target_origin: Option<String>,
                    same_origin_browsers: Vec<Browser>,
                    has_other_shared_sessions: bool,
                },
            }
            let is_private_opt = shared.lock().ok().and_then(|mut s| {
                let sess = s.sessions.get_mut(&preview_id)?;
                sess.nav_seq = sess.nav_seq.max(nav_seq);
                Some(sess.private)
            });
            let prebuilt_private_ctx = if is_private_opt == Some(true) {
                build_private_request_context()
            } else {
                None
            };
            let mut unused_ctx: Option<RequestContext> = None;
            let plan = shared
                .lock()
                .ok()
                .and_then(|mut s| {
                    let is_private = s.sessions.get(&preview_id)?.private;
                    if is_private {
                        let new_ctx = prebuilt_private_ctx?;
                        let target_url = s.sessions.get(&preview_id)?.effective_url();
                        let drained_clears =
                            s.purge_session_pending(&preview_id, "Private session cleared");
                        let old_ctx = s
                            .sessions
                            .get_mut(&preview_id)
                            .and_then(|sess| sess.context.take());
                        s.retire_private_context(&preview_id, old_ctx);
                        s.private_contexts
                            .insert(preview_id.clone(), new_ctx.clone());
                        let sess = s.sessions.get_mut(&preview_id)?;
                        sess.browser_gen += 1;
                        let next_gen = sess.browser_gen;
                        let old_browser = sess.browser.take();
                        sess.context = Some(new_ctx.clone());
                        sess.reset_for_context_swap(target_url);
                        let main_local = Arc::clone(&sess.main_is_localhost);
                        Some(ClearPlan::PrivateSwap {
                            next_gen,
                            main_local,
                            new_ctx,
                            old_browser,
                            drained_clears,
                        })
                    } else {
                        unused_ctx = prebuilt_private_ctx;
                        let has_other_shared_sessions = s.sessions.iter().any(|(id, other)| {
                            id != &preview_id && !other.private && !other.closed
                        });
                        let target = s.sessions.get_mut(&preview_id)?;
                        target.paint_seq = 0;
                        target.tile_grid.clear();
                        let ctx = target.context.clone();
                        let target_browser = target.browser.clone();
                        let target_url = target.effective_url();
                        let target_origin = target_url.as_deref().and_then(preview_url_origin);
                        let same_origin_browsers = if let Some(ref origin) = target_origin {
                            s.sessions
                                .values()
                                .filter(|other| {
                                    !other.private
                                        && other
                                            .effective_url()
                                            .as_deref()
                                            .and_then(preview_url_origin)
                                            .as_deref()
                                            == Some(origin.as_str())
                                })
                                .filter_map(|other| other.browser.clone())
                                .collect()
                        } else {
                            Vec::new()
                        };
                        Some(ClearPlan::SharedSite {
                            ctx,
                            target_browser,
                            target_url,
                            target_origin,
                            same_origin_browsers,
                            has_other_shared_sessions,
                        })
                    }
                })
                .unwrap_or(ClearPlan::None);
            drop(unused_ctx);

            match plan {
                ClearPlan::None => {}
                ClearPlan::PrivateSwap {
                    next_gen,
                    main_local,
                    new_ctx,
                    old_browser,
                    drained_clears,
                } => {
                    drop(drained_clears);
                    if let Some(host) = old_browser.and_then(|b| b.host()) {
                        host.close_browser(1);
                    }
                    spawn_browser_for_session(shared, &preview_id, next_gen, main_local, new_ctx);
                }
                ClearPlan::SharedSite {
                    ctx,
                    target_browser,
                    target_url,
                    target_origin,
                    same_origin_browsers,
                    has_other_shared_sessions,
                } => {
                    let has_origin = target_origin.is_some();
                    // Clear `sessionStorage`/`localStorage` across all frames of same-origin browsers.
                    for browser in same_origin_browsers {
                        let mut frame_ids = CefStringList::default();
                        browser.frame_identifiers(Some(&mut frame_ids));
                        let mut cleared_any = false;
                        for fid in frame_ids {
                            if let Some(frame) = browser
                                .frame_by_identifier(Some(&cef::CefString::from(fid.as_str())))
                            {
                                frame.execute_java_script(
                                    Some(&cef::CefString::from(CLEAR_SESSION_STORAGE_JS)),
                                    None,
                                    1,
                                );
                                cleared_any = true;
                            }
                        }
                        if !cleared_any && let Some(frame) = browser.main_frame() {
                            frame.execute_java_script(
                                Some(&cef::CefString::from(CLEAR_SESSION_STORAGE_JS)),
                                None,
                                1,
                            );
                        }
                    }
                    let mut queued_pending_clear = false;
                    if let Some(origin) = target_origin
                        && let Some(host) = target_browser.and_then(|b| b.host())
                        && let Some(mut params) = cef::dictionary_value_create()
                    {
                        params.set_string(
                            Some(&cef::CefString::from("origin")),
                            Some(&cef::CefString::from(origin.as_str())),
                        );
                        params.set_string(
                            Some(&cef::CefString::from("storageTypes")),
                            Some(&cef::CefString::from(
                                "cookies,local_storage,indexeddb,cache_storage,service_workers,websql,storage_buckets,shared_storage,interest_groups",
                            )),
                        );
                        let msg_id = NEXT_DEVTOOLS_MSG_ID.fetch_add(1, Ordering::Relaxed).max(1);
                        let storage_done = Arc::new(AtomicBool::new(false));
                        let mut obs = ClearStorageObserver::new(msg_id, Arc::clone(&storage_done));
                        let reg = host.add_dev_tools_message_observer(Some(&mut obs));
                        drop(obs);
                        if reg.is_some() {
                            let sent = host.execute_dev_tools_method(
                                msg_id,
                                Some(&cef::CefString::from("Storage.clearDataForOrigin")),
                                Some(&mut params),
                            );
                            if sent != 0
                                && let Ok(mut s) = shared.lock()
                            {
                                s.pending_clears.push(PendingClearSession {
                                    preview_id: preview_id.clone(),
                                    done: storage_done,
                                    _registration: reg,
                                    deadline: Instant::now() + COOKIE_CLEAR_TIMEOUT,
                                });
                                queued_pending_clear = true;
                            }
                        }
                    }
                    if let Some(ctx) = ctx {
                        if has_origin {
                            let auth_done = Arc::new(AtomicBool::new(false));
                            let mut auth_cb = FlushDoneCallback::new(Arc::clone(&auth_done));
                            ctx.clear_http_auth_credentials(Some(&mut auth_cb));
                            if let Ok(mut s) = shared.lock() {
                                s.pending_clears.push(PendingClearSession {
                                    preview_id: preview_id.clone(),
                                    done: auth_done,
                                    _registration: None,
                                    deadline: Instant::now() + COOKIE_CLEAR_TIMEOUT,
                                });
                                queued_pending_clear = true;
                            }
                            if !has_other_shared_sessions {
                                let close_done = Arc::new(AtomicBool::new(false));
                                let mut close_cb = FlushDoneCallback::new(Arc::clone(&close_done));
                                ctx.close_all_connections(Some(&mut close_cb));
                                if let Ok(mut s) = shared.lock() {
                                    s.pending_clears.push(PendingClearSession {
                                        preview_id: preview_id.clone(),
                                        done: close_done,
                                        _registration: None,
                                        deadline: Instant::now() + COOKIE_CLEAR_TIMEOUT,
                                    });
                                    queued_pending_clear = true;
                                }
                            }
                        }
                        if let Some(mgr) = ctx.cookie_manager(None)
                            && let Some(host) = target_url
                                .as_deref()
                                .and_then(|u| normalize_preview_url(u).ok())
                                .map(|n| n.host)
                        {
                            let done = Arc::new(AtomicBool::new(false));
                            let guard = Arc::new(SiteDeleteGuard {
                                mgr: mgr.clone(),
                                deleted: AtomicBool::new(false),
                                done: Arc::clone(&done),
                            });
                            let mut visitor = SiteCookieDeleterVisitor::new(host, guard);
                            let started = mgr.visit_all_cookies(Some(&mut visitor)) != 0;
                            drop(visitor);
                            if started && let Ok(mut s) = shared.lock() {
                                s.pending_clears.push(PendingClearSession {
                                    preview_id: preview_id.clone(),
                                    done,
                                    _registration: None,
                                    deadline: Instant::now() + COOKIE_CLEAR_TIMEOUT,
                                });
                                queued_pending_clear = true;
                            }
                        }
                    }
                    if !queued_pending_clear {
                        emit_settled_navigated_if_idle(shared, &preview_id);
                    }
                }
            }
            false
        }
        BrowserEngineCommand::SetPrivate {
            preview_id,
            private,
            nav_seq,
        } => {
            let (exists, needs_switch) = shared
                .lock()
                .ok()
                .map(|mut s| {
                    if let Some(sess) = s.sessions.get_mut(&preview_id) {
                        sess.nav_seq = sess.nav_seq.max(nav_seq);
                        (true, sess.private != private)
                    } else {
                        (false, false)
                    }
                })
                .unwrap_or((false, false));
            if !needs_switch {
                if exists {
                    emit_settled_navigated_if_idle(shared, &preview_id);
                }
                return false;
            }
            let Some(new_ctx) = get_or_create_context(shared, private) else {
                return false;
            };
            let mut unused_ctx: Option<RequestContext> = None;
            let mut leftover_clears = Vec::new();
            let (switch, ack_idle) = if let Ok(mut s) = shared.lock() {
                let target_url = if let Some(sess) = s.sessions.get(&preview_id) {
                    if sess.private == private {
                        None
                    } else if private {
                        Some(sess.effective_url())
                    } else {
                        // Leaving private mode resets directly to `about:blank` so private URLs never leak.
                        Some(None)
                    }
                } else {
                    None
                };
                if let Some(target_url) = target_url {
                    let drained_clears =
                        s.purge_session_pending(&preview_id, "Session privacy mode changed");
                    let old_ctx = s
                        .sessions
                        .get_mut(&preview_id)
                        .and_then(|sess| sess.context.take());
                    if !private {
                        s.retire_private_context(&preview_id, old_ctx);
                    } else if let Some(ctx) = old_ctx {
                        unused_ctx = Some(ctx);
                    }
                    let flush_ctx = if private {
                        s.shared_context.clone()
                    } else {
                        None
                    };
                    if let Some(sess) = s.sessions.get_mut(&preview_id) {
                        sess.private = private;
                        sess.browser_gen += 1;
                        let next_gen = sess.browser_gen;
                        let old_browser = sess.browser.take();
                        sess.context = Some(new_ctx.clone());
                        sess.reset_for_context_swap(target_url);
                        let main_local = Arc::clone(&sess.main_is_localhost);
                        if private {
                            s.private_contexts
                                .insert(preview_id.clone(), new_ctx.clone());
                        }
                        (
                            Some((
                                next_gen,
                                main_local,
                                new_ctx,
                                old_browser,
                                flush_ctx,
                                drained_clears,
                            )),
                            false,
                        )
                    } else {
                        leftover_clears = drained_clears;
                        unused_ctx = Some(new_ctx);
                        (None, false)
                    }
                } else {
                    unused_ctx = Some(new_ctx);
                    (None, s.sessions.contains_key(&preview_id))
                }
            } else {
                unused_ctx = Some(new_ctx);
                (None, false)
            };
            drop(leftover_clears);
            drop(unused_ctx);
            if let Some((next_gen, main_local, new_ctx, old_browser, flush_ctx, drained_clears)) =
                switch
            {
                drop(drained_clears);
                if let Some(ctx) = flush_ctx
                    && let Some(mgr) = ctx.cookie_manager(None)
                {
                    let _ = mgr.flush_store(None);
                }
                if let Some(host) = old_browser.and_then(|b| b.host()) {
                    host.close_browser(1);
                }
                spawn_browser_for_session(shared, &preview_id, next_gen, main_local, new_ctx);
            } else if ack_idle {
                emit_settled_navigated_if_idle(shared, &preview_id);
            }
            false
        }
        BrowserEngineCommand::Stop { preview_id } => {
            let browser = shared.lock().ok().and_then(|mut s| {
                let sess = s.sessions.get_mut(&preview_id)?;
                sess.loading = false;
                sess.pending_url = None;
                sess.requested_url = None;
                sess.pending_reload = false;
                sess.pending_history_fallback = None;
                sess.pending_history_settle = None;
                sess.browser_history_nav_until = None;
                sess.last_progress_pct = None;
                let cur_url = sess.url.clone();
                sess.update_main_is_localhost(&cur_url);
                sess.browser.clone()
            });
            if let Some(browser) = browser {
                browser.stop_load();
            }
            emit_settled_navigated_if_idle(shared, &preview_id);
            false
        }
        BrowserEngineCommand::CommitText { preview_id, text } => {
            if let Ok(mut s) = shared.lock() {
                s.note_input();
            }
            if let Some(host) = browser_for(shared, &preview_id).and_then(|b| b.host()) {
                let invalid_range = Range {
                    from: u32::MAX,
                    to: u32::MAX,
                };
                host.set_focus(1);
                host.ime_commit_text(
                    Some(&cef::CefString::from(text.as_str())),
                    Some(&invalid_range),
                    0,
                );
            }
            false
        }
        BrowserEngineCommand::SetTabVisibility {
            preview_id,
            visible,
            muted,
        } => {
            if let Some(host) = browser_for(shared, &preview_id).and_then(|b| b.host()) {
                host.was_hidden(i32::from(!visible));
                host.set_audio_muted(i32::from(muted));
                if visible {
                    host.invalidate(PaintElementType::VIEW);
                }
            }
            false
        }
        BrowserEngineCommand::SetZoom {
            preview_id,
            level_hundredths,
        } => {
            if let Some(host) = browser_for(shared, &preview_id).and_then(|b| b.host()) {
                host.set_zoom_level(level_hundredths as f64 / 100.0);
            }
            false
        }
        BrowserEngineCommand::Shutdown => true,
    }
}

fn validate_cef_batch_keys(steps: &[PreviewBatchStep]) -> Result<(), String> {
    for (idx, step) in steps.iter().enumerate() {
        match step {
            PreviewBatchStep::Press { key, .. } if parse_key_spec(key).is_none() => {
                return Err(format!("Step {idx}: unsupported or disallowed key: {key}"));
            }
            PreviewBatchStep::IfPresent { then, .. } => {
                validate_cef_batch_keys(then)?;
            }
            _ => {}
        }
    }
    Ok(())
}

fn check_viewport_point(x: i32, y: i32, vw: u32, vh: u32, label: &str) -> Result<(), String> {
    if x < 0 || y < 0 || x >= vw as i32 || y >= vh as i32 {
        return Err(format!(
            "{label} ({x}, {y}) is outside viewport bounds ({vw}x{vh})"
        ));
    }
    Ok(())
}

pub(crate) fn dispatch_dom_action(
    shared: &Arc<Mutex<SharedState>>,
    request_id: String,
    preview_id: String,
    action: PreviewDomAction,
    expected_origin: Option<String>,
) {
    let action_kind = match &action {
        PreviewDomAction::Click { .. } | PreviewDomAction::ClickAt { .. } => "click",
        PreviewDomAction::Hover { .. } | PreviewDomAction::HoverAt { .. } => "hover",
        PreviewDomAction::Press { .. } => "press",
        PreviewDomAction::Type { .. } => "type",
        PreviewDomAction::Get { .. } => "get",
        PreviewDomAction::Rect { .. } => "rect",
        PreviewDomAction::Snapshot { .. } => "snapshot",
        PreviewDomAction::Wait { .. } => "wait",
        PreviewDomAction::Drag { .. } => "drag",
        PreviewDomAction::Batch { .. } => "batch",
        _ => "other",
    };

    if let PreviewDomAction::Press { key, .. } = &action
        && parse_key_spec(key).is_none()
    {
        let err = format!("Unsupported or disallowed key: {key}");
        shared
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .complete_dom_action(request_id, preview_id, false, None, Some(err));
        return;
    }

    let Some(browser) = browser_for(shared, &preview_id) else {
        let mut guard = shared.lock().unwrap_or_else(|e| e.into_inner());
        let err = if guard.sessions.contains_key(&preview_id) {
            "Preview session is still initializing; retry after page loads"
        } else {
            "Preview session not found"
        };
        guard.complete_dom_action(request_id, preview_id, false, None, Some(err.to_string()));
        return;
    };

    let (sess_url, logical_w, logical_h, was_inspect) = shared
        .lock()
        .ok()
        .and_then(|mut s| {
            let sess = s.sessions.get_mut(&preview_id)?;
            let (lw, lh) = sess.effective_dimensions();
            let clear_inspect = sess.inspect
                && matches!(
                    action,
                    PreviewDomAction::Click { .. }
                        | PreviewDomAction::ClickAt { .. }
                        | PreviewDomAction::Drag { .. }
                        | PreviewDomAction::Batch { .. }
                );
            if clear_inspect {
                sess.inspect = false;
            }
            Some((sess.url.clone(), lw, lh, clear_inspect))
        })
        .unwrap_or_else(|| (String::new(), 1280, 800, false));
    if was_inspect && let Some(frame) = browser.main_frame() {
        frame.execute_java_script(
            Some(&cef::CefString::from(CLEAR_INSPECT_OVERLAY_JS)),
            None,
            1,
        );
    }

    match &action {
        PreviewDomAction::ClickAt {
            x,
            y,
            button,
            clicks,
        } => {
            if let Err(err) = check_viewport_point(*x, *y, logical_w, logical_h, "click_at")
                .and_then(|()| verify_live_origin(&browser, &sess_url, expected_origin.as_deref()))
            {
                shared
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .complete_dom_action(request_id, preview_id, false, None, Some(err));
                return;
            }
            let click_count = (*clicks).clamp(1, 3);
            dispatch_native_click_ex(&browser, *x, *y, *button, click_count);
            let data = serde_json::json!({
                "clickedAt": { "x": x, "y": y },
                "button": button,
                "clicks": click_count,
                "native": true,
            });
            let mut guard = shared.lock().unwrap_or_else(|e| e.into_inner());
            guard.note_input();
            if request_id.starts_with(BATCH_INNER_PREFIX) {
                guard.complete_dom_action(request_id, preview_id, true, Some(data), None);
            } else {
                let loading = guard.sessions.get(&preview_id).is_some_and(|s| s.loading);
                let now = Instant::now();
                guard.pending_dom.insert(
                    request_id,
                    PendingDomEntry {
                        preview_id,
                        action_kind: "click",
                        ok: true,
                        data: Some(data),
                        error: None,
                        deferred_click: Some(PendingClick {
                            saw_loading: loading,
                            settled_deadline: now + CLICK_SETTLE_GRACE,
                            max_deadline: now + CLICK_SETTLE_MAX,
                        }),
                        native_action: None,
                        deadline: now + CLICK_SETTLE_MAX,
                    },
                );
            }
            return;
        }
        PreviewDomAction::HoverAt { x, y } => {
            if let Err(err) = check_viewport_point(*x, *y, logical_w, logical_h, "hover_at")
                .and_then(|()| verify_live_origin(&browser, &sess_url, expected_origin.as_deref()))
            {
                shared
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .complete_dom_action(request_id, preview_id, false, None, Some(err));
                return;
            }
            dispatch_native_hover(&browser, *x, *y);
            let data = serde_json::json!({
                "hoveredAt": { "x": x, "y": y },
                "native": true,
            });
            let mut guard = shared.lock().unwrap_or_else(|e| e.into_inner());
            guard.note_input();
            if request_id.starts_with(BATCH_INNER_PREFIX) {
                guard.complete_dom_action(request_id, preview_id, true, Some(data), None);
            } else {
                let now = Instant::now();
                guard.pending_dom.insert(
                    request_id,
                    PendingDomEntry {
                        preview_id,
                        action_kind: "hover",
                        ok: true,
                        data: Some(data),
                        error: None,
                        deferred_click: Some(PendingClick {
                            saw_loading: false,
                            settled_deadline: now + NATIVE_ACTION_SETTLE_GRACE,
                            max_deadline: now + NATIVE_ACTION_SETTLE_GRACE,
                        }),
                        native_action: None,
                        deadline: now + NATIVE_ACTION_SETTLE_GRACE,
                    },
                );
            }
            return;
        }
        PreviewDomAction::Drag {
            from_x,
            from_y,
            to_x,
            to_y,
            steps,
        } => {
            if let Err(err) =
                check_viewport_point(*from_x, *from_y, logical_w, logical_h, "drag from")
                    .and_then(|()| {
                        check_viewport_point(*to_x, *to_y, logical_w, logical_h, "drag to")
                    })
                    .and_then(|()| {
                        verify_live_origin(&browser, &sess_url, expected_origin.as_deref())
                    })
            {
                shared
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .complete_dom_action(request_id, preview_id, false, None, Some(err));
                return;
            }
            let mut guard = shared.lock().unwrap_or_else(|e| e.into_inner());
            let is_batch_inner = request_id.starts_with(BATCH_INNER_PREFIX);
            let busy = guard
                .pending_drags
                .iter()
                .any(|d| d.preview_id == preview_id)
                || (!is_batch_inner
                    && guard
                        .pending_batches
                        .iter()
                        .any(|b| b.preview_id == preview_id));
            if busy {
                guard.complete_dom_action(
                    request_id,
                    preview_id,
                    false,
                    None,
                    Some(
                        "Another drag or batch is already running on this preview session"
                            .to_string(),
                    ),
                );
                return;
            }
            guard.note_input();
            guard.pending_drags.push(PendingDrag {
                request_id,
                preview_id,
                expected_origin,
                from_x: *from_x,
                from_y: *from_y,
                to_x: *to_x,
                to_y: *to_y,
                total_steps: steps.unwrap_or(10).clamp(2, 30),
                current_step: 0,
                next_tick: Instant::now(),
            });
            return;
        }
        PreviewDomAction::Batch {
            steps,
            stop_on_navigation,
            stop_on_dialog,
            stop_on_popup,
            abort_on_no_effect,
            observe,
        } => {
            if let Err(err) = validate_preview_batch_steps(steps)
                .and_then(|()| validate_cef_batch_keys(steps))
                .and_then(|()| verify_live_origin(&browser, &sess_url, expected_origin.as_deref()))
            {
                shared
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .complete_dom_action(request_id, preview_id, false, None, Some(err));
                return;
            }
            let mut guard = shared.lock().unwrap_or_else(|e| e.into_inner());
            if guard
                .pending_batches
                .iter()
                .any(|b| b.preview_id == preview_id)
                || guard
                    .pending_drags
                    .iter()
                    .any(|d| d.preview_id == preview_id)
            {
                guard.complete_dom_action(
                    request_id,
                    preview_id,
                    false,
                    None,
                    Some(
                        "Another batch or drag is already running on this preview session"
                            .to_string(),
                    ),
                );
                return;
            }
            let now = Instant::now();
            let batch_deadline = now + Duration::from_millis(DEFAULT_BATCH_BUDGET_MS);
            let is_loading = guard
                .sessions
                .get_mut(&preview_id)
                .map(|sess| {
                    sess.tile_grid.reset_accumulated_bbox();
                    sess.loading
                })
                .unwrap_or(false);
            let initial_phase = if is_loading {
                BatchPhase::WaitingInitialLoad {
                    deadline: (now + Duration::from_millis(DEFAULT_SETTLE_NAVIGATION_MAX_MS))
                        .min(batch_deadline),
                }
            } else {
                BatchPhase::ReadyNextStep
            };
            guard.note_input();
            guard.pending_batches.push(PendingBatch {
                request_id,
                preview_id,
                expected_origin,
                steps: steps.clone(),
                reactive_queue: VecDeque::new(),
                scroll_until_resume: None,
                cached_probe_nodes: None,
                skip_memory_for_step: None,
                stop_on_navigation: *stop_on_navigation,
                stop_on_dialog: *stop_on_dialog,
                stop_on_popup: *stop_on_popup,
                abort_on_no_effect: *abort_on_no_effect,
                observe: *observe,
                started_at: now,
                deadline: batch_deadline,
                next_index: 0,
                phase: initial_phase,
                step_results: Vec::with_capacity(steps.len()),
                aborted_reason: None,
                abort_detail: None,
                failed_step: None,
                error_message: None,
                observe_error: None,
            });
            return;
        }
        _ => {}
    }

    if let PreviewDomAction::Wait {
        ms,
        selector,
        text,
        timeout_ms,
        state,
        url_contains,
    } = &action
    {
        let has_condition =
            selector.is_some() || text.is_some() || state.is_some() || url_contains.is_some();
        if !has_condition {
            if let Some(delay) = ms.or(*timeout_ms) {
                let deadline = Instant::now() + Duration::from_millis(delay.min(20_000));
                shared
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .pending_waits
                    .push(PendingWait {
                        request_id,
                        preview_id,
                        js: None,
                        deadline,
                        next_probe: deadline,
                        probe_id: None,
                        probe_sent_at: None,
                        last_error: None,
                    });
                return;
            }
            shared
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .complete_dom_action(
                    request_id,
                    preview_id,
                    true,
                    Some(serde_json::json!({ "waited": true })),
                    None,
                );
            return;
        }
        let js = match build_dom_action_js(&action, expected_origin.as_deref()) {
            Ok(j) => j,
            Err(err) => {
                shared
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .complete_dom_action(request_id, preview_id, false, None, Some(err));
                return;
            }
        };
        let timeout = timeout_ms
            .or(*ms)
            .map(|m| Duration::from_millis(m.min(60_000)))
            .unwrap_or(WAIT_TIMEOUT);
        let now = Instant::now();
        shared
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .pending_waits
            .push(PendingWait {
                request_id,
                preview_id,
                js: Some(js),
                deadline: now + timeout,
                next_probe: now,
                probe_id: None,
                probe_sent_at: None,
                last_error: None,
            });
        return;
    }

    let native_action = match &action {
        PreviewDomAction::Click { button, clicks, .. } => Some(PendingNativeAction::Click {
            button: *button,
            clicks: *clicks,
        }),
        PreviewDomAction::Hover { .. } => Some(PendingNativeAction::Hover),
        PreviewDomAction::Press { key, .. } => {
            Some(PendingNativeAction::Press { key: key.clone() })
        }
        PreviewDomAction::Type { text, .. } => {
            Some(PendingNativeAction::Type { text: text.clone() })
        }
        _ => None,
    };

    let js = match build_dom_action_js(&action, expected_origin.as_deref()) {
        Ok(j) => j,
        Err(err) => {
            shared
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .complete_dom_action(request_id, preview_id, false, None, Some(err));
            return;
        }
    };

    {
        let mut guard = shared.lock().unwrap_or_else(|e| e.into_inner());
        guard.pending_dom.insert(
            request_id.clone(),
            PendingDomEntry {
                preview_id: preview_id.clone(),
                action_kind,
                ok: false,
                data: None,
                error: None,
                deferred_click: None,
                native_action,
                deadline: Instant::now() + DOM_ACTION_TIMEOUT,
            },
        );
    }
    if !send_frame_message(&browser, DOM_MSG_NAME, &request_id, &js) {
        let mut guard = shared.lock().unwrap_or_else(|e| e.into_inner());
        guard.pending_dom.remove(&request_id);
        guard.complete_dom_action(
            request_id,
            preview_id,
            false,
            None,
            Some("Page frame is not ready".to_string()),
        );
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
        selt_shared::println_stderr_safe(&format!(
            "cef::initialize failed for cache dir {} (profile may be locked by another Selt instance)",
            root_cache_dir.display()
        ));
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
        shared_context: None,
        private_contexts: HashMap::new(),
        pending_dom: HashMap::new(),
        pending_waits: Vec::new(),
        pending_drags: Vec::new(),
        pending_batches: Vec::new(),
        batch_inner_seq: 0,
        batch_inner_results: HashMap::new(),
        ui_memory: selt_computer::UiMemory::new(),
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
        last_input_at: idle_init,
        last_paint_at: idle_init,
        last_activity_at: idle_init,
    }));

    let (cmd_tx, cmd_rx) = mpsc::channel::<BrowserEngineCommand>();
    let cmd_emitter = shared
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .emitter
        .clone();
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

    shared
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .emit(BrowserEngineEvent::Ready {
            backend: "cef-osr".to_string(),
        });

    pump_until_shutdown(&shared, &cmd_rx);

    SHUTTING_DOWN.store(true, Ordering::Release);
    crate::cef_dns::shutdown_dns_pool();

    let (open_browsers, pending_browser_creations) = shared
        .lock()
        .ok()
        .map(|s| {
            (
                Arc::clone(&s.open_browsers),
                Arc::clone(&s.pending_browser_creations),
            )
        })
        .unwrap_or_else(|| (Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0))));
    let (browsers, shared_ctx, mut contexts_to_drop, drained_clears) =
        if let Ok(mut s) = shared.lock() {
            let drained_clears = std::mem::take(&mut s.pending_clears);
            let mut browsers: Vec<Browser> = Vec::new();
            let mut contexts: Vec<RequestContext> = Vec::new();
            for (_, mut sess) in s.sessions.drain() {
                if let Some(b) = sess.browser.take() {
                    browsers.push(b);
                }
                if let Some(c) = sess.context.take() {
                    contexts.push(c);
                }
            }
            browsers.append(&mut s.pending_stale_closes);
            let shared_ctx = s.shared_context.take();
            contexts.extend(s.private_contexts.drain().map(|(_, c)| c));
            contexts.extend(s.retired_contexts.drain(..).map(|(c, _)| c));
            (browsers, shared_ctx, contexts, drained_clears)
        } else {
            (Vec::new(), None, Vec::new(), Vec::new())
        };
    drop(drained_clears);
    let flush_done = Arc::new(AtomicBool::new(false));
    let mut flush_started = false;
    if let Some(ctx) = &shared_ctx
        && let Some(mgr) = ctx.cookie_manager(None)
    {
        let mut cb = FlushDoneCallback::new(Arc::clone(&flush_done));
        flush_started = mgr.flush_store(Some(&mut cb)) != 0;
    }
    if !flush_started {
        flush_done.store(true, Ordering::Release);
    }
    for b in browsers {
        if let Some(host) = b.host() {
            host.close_browser(1);
        }
    }

    let close_deadline = Instant::now() + Duration::from_millis(1500);
    while Instant::now() < close_deadline
        && (!flush_done.load(Ordering::Acquire)
            || open_browsers.load(Ordering::Acquire) > 0
            || pending_browser_creations.load(Ordering::Acquire) > 0)
    {
        let stale: Vec<Browser> = shared
            .lock()
            .ok()
            .map(|mut s| std::mem::take(&mut s.pending_stale_closes))
            .unwrap_or_default();
        for b in stale {
            if let Some(host) = b.host() {
                host.close_browser(1);
            }
        }
        cef::do_message_loop_work();
        thread::sleep(Duration::from_millis(5));
    }

    // Drain any final stale closes and contexts after browsers have closed, before `cef::shutdown()`.
    let final_stale: Vec<Browser> = shared
        .lock()
        .ok()
        .map(|mut s| {
            contexts_to_drop.extend(s.private_contexts.drain().map(|(_, c)| c));
            contexts_to_drop.extend(s.retired_contexts.drain(..).map(|(c, _)| c));
            std::mem::take(&mut s.pending_stale_closes)
        })
        .unwrap_or_default();
    drop(final_stale);
    drop(contexts_to_drop);
    drop(shared_ctx);

    drop(shared);
    drop(app);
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
                    modifiers: ma,
                }),
                BrowserEngineCommand::Hover {
                    preview_id: pid_b,
                    x: bx,
                    y: by,
                    leave: false,
                    modifiers: mb,
                },
            ) if *pid_a == pid_b && *ma == mb => {
                *ax = bx;
                *ay = by;
            }
            (
                Some(BrowserEngineCommand::Pointer {
                    preview_id: pid_a,
                    phase: PreviewPointerPhase::Move,
                    x: ax,
                    y: ay,
                    button: ba,
                    modifiers: ma,
                    ..
                }),
                BrowserEngineCommand::Pointer {
                    preview_id: pid_b,
                    phase: PreviewPointerPhase::Move,
                    x: bx,
                    y: by,
                    button: bb,
                    modifiers: mb,
                    ..
                },
            ) if *pid_a == pid_b && *ba == bb && *ma == mb => {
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
                    modifiers: ma,
                }),
                BrowserEngineCommand::Scroll {
                    preview_id: pid_b,
                    dx: bdx,
                    dy: bdy,
                    x: bx,
                    y: by,
                    modifiers: mb,
                },
            ) if *pid_a == pid_b && *ma == mb => {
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
            // Only coalesce identical consecutive `SetPrivate` states; never collapse toggles
            // (`true -> false -> true` must still discard the old private cookie jar).
            (
                Some(BrowserEngineCommand::SetPrivate {
                    preview_id: pid_a,
                    private: priv_a,
                    nav_seq: seq_a,
                }),
                BrowserEngineCommand::SetPrivate {
                    preview_id: pid_b,
                    private: priv_b,
                    nav_seq: seq_b,
                },
            ) if *pid_a == pid_b && *priv_a == priv_b => {
                *seq_a = (*seq_a).max(seq_b);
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
        let (stale_closes, expired_contexts): (Vec<Browser>, Vec<RequestContext>) = shared
            .lock()
            .ok()
            .map(|mut s| {
                let now = Instant::now();
                let mut expired = Vec::new();
                let old = std::mem::take(&mut s.retired_contexts);
                for (ctx, retired_at) in old {
                    if now.duration_since(retired_at) >= Duration::from_secs(2) {
                        expired.push(ctx);
                    } else {
                        s.retired_contexts.push((ctx, retired_at));
                    }
                }
                (std::mem::take(&mut s.pending_stale_closes), expired)
            })
            .unwrap_or_default();
        drop(expired_contexts);
        for b in stale_closes {
            if let Some(host) = b.host() {
                host.close_browser(1);
            }
        }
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn set_private_toggle_is_not_coalesced_and_pointer_move_is_coalesced() {
        let cmds = vec![
            BrowserEngineCommand::SetPrivate {
                preview_id: "p1".into(),
                private: true,
                nav_seq: 1,
            },
            BrowserEngineCommand::SetPrivate {
                preview_id: "p1".into(),
                private: false,
                nav_seq: 2,
            },
            BrowserEngineCommand::SetPrivate {
                preview_id: "p1".into(),
                private: true,
                nav_seq: 3,
            },
            BrowserEngineCommand::SetPrivate {
                preview_id: "p1".into(),
                private: true,
                nav_seq: 4,
            },
            BrowserEngineCommand::Pointer {
                preview_id: "p1".into(),
                phase: PreviewPointerPhase::Move,
                x: 10,
                y: 20,
                clicks: 0,
                button: PreviewMouseButton::Left,
                modifiers: 0,
            },
            BrowserEngineCommand::Pointer {
                preview_id: "p1".into(),
                phase: PreviewPointerPhase::Move,
                x: 30,
                y: 40,
                clicks: 0,
                button: PreviewMouseButton::Left,
                modifiers: 0,
            },
        ];
        let out = coalesce_commands(cmds);
        // true, false, true (coalesced 3+4 -> 4), Pointer::Move (30, 40)
        assert_eq!(out.len(), 4);
        assert!(matches!(
            &out[0],
            BrowserEngineCommand::SetPrivate {
                private: true,
                nav_seq: 1,
                ..
            }
        ));
        assert!(matches!(
            &out[1],
            BrowserEngineCommand::SetPrivate {
                private: false,
                nav_seq: 2,
                ..
            }
        ));
        assert!(matches!(
            &out[2],
            BrowserEngineCommand::SetPrivate {
                private: true,
                nav_seq: 4,
                ..
            }
        ));
        assert!(matches!(
            &out[3],
            BrowserEngineCommand::Pointer {
                phase: PreviewPointerPhase::Move,
                x: 30,
                y: 40,
                ..
            }
        ));
    }
}
