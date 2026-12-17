//! Per-session CEF `Client`, render/load/display/lifecycle handlers.

#![cfg(feature = "cef")]

use std::sync::{Arc, Mutex};
use std::time::Instant;

use cef::rc::Rc;
use cef::{
    Browser, BrowserSettings, Client, DialogHandler, DictionaryValue, DisplayHandler,
    DownloadHandler, Errorcode, FileDialogCallback, FileDialogMode, Frame, ImplBrowser,
    ImplBrowserHost, ImplClient, ImplDialogHandler, ImplDisplayHandler, ImplDownloadHandler,
    ImplFrame, ImplJsdialogHandler, ImplLifeSpanHandler, ImplListValue, ImplLoadHandler,
    ImplNavigationEntry, ImplProcessMessage, ImplRenderHandler, JsdialogCallback, JsdialogHandler,
    JsdialogType, LifeSpanHandler, LoadHandler, LogSeverity, PaintElementType, PopupFeatures,
    ProcessId, ProcessMessage, Rect, RenderHandler, RequestHandler, ScreenInfo, WindowInfo,
    WindowOpenDisposition, WrapClient, WrapDialogHandler, WrapDisplayHandler, WrapDownloadHandler,
    WrapJsdialogHandler, WrapLifeSpanHandler, WrapLoadHandler, WrapRenderHandler, wrap_client,
    wrap_dialog_handler, wrap_display_handler, wrap_download_handler, wrap_jsdialog_handler,
    wrap_life_span_handler, wrap_load_handler, wrap_render_handler,
};
use selt_shared::web_preview::{
    BrowserEngineEvent, PreviewErrorSource, WebPreviewPickedElement, WebPreviewViewport,
    format_preview_console_log_line, sanitize_preview_text,
};

use crate::cef_dom::{
    DOM_RESULT_MSG_NAME, INSTALL_INSPECT_HOVER_JS, PICK_RESULT_MSG_NAME, clamp_get_value_json,
};
use crate::cef_requests::{create_request_handler, validate_navigation_url};
use crate::cef_state::{
    CLICK_SETTLE_GRACE, CLICK_SETTLE_MAX, MAX_TRACKED_DIRTY_RECTS, PendingClick, SharedState,
};

wrap_render_handler! {
    struct SeltRenderHandler {
        preview_id: Arc<str>,
        browser_gen: u64,
        shared: Arc<Mutex<SharedState>>,
    }

    impl RenderHandler {
        fn view_rect(&self, _browser: Option<&mut Browser>, rect: Option<&mut Rect>) {
            let Some(rect) = rect else {
                return;
            };
            let (w, h) = self
                .shared
                .lock()
                .ok()
                .and_then(|s| s.sessions.get(self.preview_id.as_ref()).map(|sess| sess.effective_dimensions()))
                .unwrap_or_else(|| WebPreviewViewport::Desktop.dimensions());
            rect.x = 0;
            rect.y = 0;
            rect.width = w as i32;
            rect.height = h as i32;
        }

        fn screen_info(
            &self,
            _browser: Option<&mut Browser>,
            screen_info: Option<&mut ScreenInfo>,
        ) -> ::std::os::raw::c_int {
            let Some(info) = screen_info else {
                return 0;
            };
            let (w, h, scale) = self
                .shared
                .lock()
                .ok()
                .and_then(|s| {
                    s.sessions.get(self.preview_id.as_ref()).map(|sess| {
                        let (w, h) = sess.effective_dimensions();
                        (w, h, sess.device_scale_factor)
                    })
                })
                .unwrap_or_else(|| {
                    let (w, h) = WebPreviewViewport::Desktop.dimensions();
                    (w, h, 1.0)
                });
            let bounds = Rect {
                x: 0,
                y: 0,
                width: w as i32,
                height: h as i32,
            };
            info.device_scale_factor = scale;
            info.depth = 32;
            info.depth_per_component = 8;
            info.is_monochrome = 0;
            info.rect = bounds.clone();
            info.available_rect = bounds;
            1
        }

        fn on_paint(
            &self,
            _browser: Option<&mut Browser>,
            type_: PaintElementType,
            dirty_rects: Option<&[Rect]>,
            buffer: *const u8,
            width: ::std::os::raw::c_int,
            height: ::std::os::raw::c_int,
        ) {
            if type_ != PaintElementType::VIEW || buffer.is_null() || width <= 0 || height <= 0 {
                return;
            }
            let w = width as u32;
            let h = height as u32;
            let len = (w as usize).saturating_mul(h as usize).saturating_mul(4);
            // SAFETY: CEF guarantees `buffer` points to `width * height * 4` BGRA bytes for this callback.
            let bgra = unsafe { std::slice::from_raw_parts(buffer, len) };
            let Ok(mut shared) = self.shared.lock() else {
                return;
            };
            let mut clamped = [[0u32; 4]; MAX_TRACKED_DIRTY_RECTS];
            let mut clamped_len = 0usize;
            let mut overflowed = false;
            if let Some(rects) = dirty_rects {
                for r in rects {
                    let x0 = (r.x.max(0) as u32).min(w);
                    let y0 = (r.y.max(0) as u32).min(h);
                    let x1 = (r.x.saturating_add(r.width).max(0) as u32).min(w);
                    let y1 = (r.y.saturating_add(r.height).max(0) as u32).min(h);
                    if x1 > x0 && y1 > y0 {
                        if clamped_len < MAX_TRACKED_DIRTY_RECTS {
                            clamped[clamped_len] = [x0, y0, x1 - x0, y1 - y0];
                            clamped_len += 1;
                        } else {
                            overflowed = true;
                            break;
                        }
                    }
                }
            }
            let rect_slice = if overflowed {
                &[][..]
            } else {
                &clamped[..clamped_len]
            };
            let same_size = if let Some(sess) = shared.sessions.get_mut(self.preview_id.as_ref())
                && sess.browser_gen == self.browser_gen
            {
                Some(sess.record_bgra_paint(bgra, w, h, rect_slice))
            } else {
                None
            };
            if let Some(same_size) = same_size {
                shared.note_paint();
                shared.flush_dirty_frame(&self.preview_id, !same_size);
            }
        }
    }
}

wrap_load_handler! {
    struct SeltLoadHandler {
        preview_id: Arc<str>,
        browser_gen: u64,
        shared: Arc<Mutex<SharedState>>,
    }

    impl LoadHandler {
        fn on_loading_state_change(
            &self,
            browser: Option<&mut Browser>,
            is_loading: ::std::os::raw::c_int,
            can_go_back: ::std::os::raw::c_int,
            can_go_forward: ::std::os::raw::c_int,
        ) {
            let loading = is_loading != 0;
            let live_url = browser
                .as_ref()
                .and_then(|b| b.main_frame())
                .map(|f| cef::CefString::from(&f.url()).to_string())
                .filter(|u| !u.is_empty());
            let live_title = browser
                .as_ref()
                .and_then(|b| b.host())
                .and_then(|h| h.visible_navigation_entry())
                .map(|e| cef::CefString::from(&e.title()).to_string())
                .filter(|t| !t.is_empty())
                .map(|t| sanitize_preview_text(&t, 160));

            let host_for_invalidate = if !loading {
                browser.as_ref().and_then(|b| b.host())
            } else {
                None
            };

            let mut need_invalidate = false;
            let mut need_install_hover_js = false;
            if let Ok(mut guard) = self.shared.lock() {
                let shared = &mut *guard;
                shared.note_activity();
                if let Some(sess) = shared.sessions.get_mut(self.preview_id.as_ref())
                    && sess.browser_gen == self.browser_gen
                {
                    if let Some(u) = live_url {
                        if sess.url != u {
                            sess.hover_js_url = None;
                        }
                        sess.url = u;
                    }
                    if let Some(t) = live_title {
                        sess.title = t;
                    }
                    if !loading && (sess.pending_url.is_some() || sess.url == "about:blank") {
                        sess.loading = true;
                        return;
                    }
                    if loading {
                        sess.hover_js_url = None;
                    }
                    sess.loading = loading;
                    sess.pending_history_fallback = None;
                    sess.can_go_back = can_go_back != 0;
                    sess.can_go_forward = can_go_forward != 0;
                    let ev = BrowserEngineEvent::Navigated {
                        preview_id: self.preview_id.to_string(),
                        url: sess.url.clone(),
                        title: sess.title.clone(),
                        loading,
                        can_go_back: sess.can_go_back,
                        can_go_forward: sess.can_go_forward,
                    };
                    let _ = shared.emitter.send(Some(ev));

                    if !loading {
                        if sess.inspect {
                            sess.hover_js_url = Some(sess.url.clone());
                            need_install_hover_js = true;
                        }
                        // `WebPreviewManager` clears `awaiting_nav_frame` only on a `Frame` arriving after `!loading`.
                        if !shared.republish_current_frame(&self.preview_id) {
                            need_invalidate = true;
                        }
                    }
                }
            }

            if need_install_hover_js
                && let Some(frame) = browser.as_ref().and_then(|b| b.main_frame())
            {
                frame.execute_java_script(
                    Some(&cef::CefString::from(INSTALL_INSPECT_HOVER_JS)),
                    None,
                    1,
                );
            }
            if need_invalidate && let Some(host) = host_for_invalidate {
                host.invalidate(PaintElementType::VIEW);
            }
        }

        fn on_load_error(
            &self,
            _browser: Option<&mut Browser>,
            frame: Option<&mut Frame>,
            error_code: Errorcode,
            error_text: Option<&cef::CefString>,
            failed_url: Option<&cef::CefString>,
        ) {
            if frame.as_ref().is_some_and(|f| f.is_main() == 0) {
                return;
            }
            if error_code == Errorcode::ABORTED {
                return;
            }
            let err_msg = error_text
                .map(ToString::to_string)
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| "Navigation failed".to_string());
            let failed = failed_url.map(ToString::to_string);

            if let Ok(mut guard) = self.shared.lock() {
                let shared = &mut *guard;
                shared.note_activity();
                let matches_gen = shared
                    .sessions
                    .get(self.preview_id.as_ref())
                    .is_some_and(|sess| sess.browser_gen == self.browser_gen);
                if !matches_gen {
                    return;
                }
                shared.emit_error(
                    &self.preview_id,
                    PreviewErrorSource::Load,
                    &err_msg,
                    failed.as_deref(),
                );
                if let Some(sess) = shared.sessions.get_mut(self.preview_id.as_ref()) {
                    sess.loading = false;
                    let ev = BrowserEngineEvent::Navigated {
                        preview_id: self.preview_id.to_string(),
                        url: sess.url.clone(),
                        title: sess.title.clone(),
                        loading: false,
                        can_go_back: sess.can_go_back,
                        can_go_forward: sess.can_go_forward,
                    };
                    let _ = shared.emitter.send(Some(ev));
                    shared.republish_current_frame(&self.preview_id);
                }
            }
        }
    }
}

wrap_display_handler! {
    struct SeltDisplayHandler {
        preview_id: Arc<str>,
        browser_gen: u64,
        shared: Arc<Mutex<SharedState>>,
    }

    impl DisplayHandler {
        fn on_address_change(
            &self,
            _browser: Option<&mut Browser>,
            frame: Option<&mut Frame>,
            url: Option<&cef::CefString>,
        ) {
            if frame.as_ref().is_some_and(|f| f.is_main() == 0) {
                return;
            }
            let Some(url) = url.map(ToString::to_string) else {
                return;
            };
            if let Ok(mut shared) = self.shared.lock()
                && let Some(sess) = shared.sessions.get_mut(self.preview_id.as_ref())
                && sess.browser_gen == self.browser_gen
            {
                sess.url = url;
                shared.note_activity();
            }
        }

        fn on_title_change(
            &self,
            _browser: Option<&mut Browser>,
            title: Option<&cef::CefString>,
        ) {
            let next_title = sanitize_preview_text(
                &title.map(ToString::to_string).unwrap_or_default(),
                160,
            );
            if let Ok(mut shared) = self.shared.lock()
                && let Some(sess) = shared.sessions.get_mut(self.preview_id.as_ref())
                && sess.browser_gen == self.browser_gen
                && sess.title != next_title
            {
                sess.title = next_title.clone();
                if !sess.loading {
                    let ev = BrowserEngineEvent::Navigated {
                        preview_id: self.preview_id.to_string(),
                        url: sess.url.clone(),
                        title: next_title,
                        loading: sess.loading,
                        can_go_back: sess.can_go_back,
                        can_go_forward: sess.can_go_forward,
                    };
                    let _ = shared.emitter.send(Some(ev));
                }
                shared.note_activity();
            }
        }

        fn on_console_message(
            &self,
            _browser: Option<&mut Browser>,
            level: LogSeverity,
            message: Option<&cef::CefString>,
            source: Option<&cef::CefString>,
            line: ::std::os::raw::c_int,
        ) -> ::std::os::raw::c_int {
            let msg = message.map(ToString::to_string).unwrap_or_default();
            if msg.is_empty() {
                return 0;
            }
            let (level_name, is_error) = if level == LogSeverity::ERROR || level == LogSeverity::FATAL
            {
                ("error", true)
            } else if level == LogSeverity::WARNING {
                ("warning", false)
            } else {
                ("log", false)
            };
            let src = source.map(ToString::to_string);
            if let Ok(shared) = self.shared.lock() {
                if !shared
                    .sessions
                    .get(self.preview_id.as_ref())
                    .is_some_and(|sess| sess.browser_gen == self.browser_gen)
                {
                    return 0;
                }
                shared.emit(BrowserEngineEvent::ConsoleLog {
                    preview_id: self.preview_id.to_string(),
                    level: level_name.to_string(),
                    line: format_preview_console_log_line(level_name, &msg),
                });
                if is_error {
                    let loc = src
                        .as_deref()
                        .filter(|s| !s.is_empty())
                        .map(|s| format!("{s}:{line}"));
                    shared.emit_error(
                        &self.preview_id,
                        PreviewErrorSource::Console,
                        &msg,
                        loc.as_deref(),
                    );
                }
            }
            0
        }
    }
}

wrap_life_span_handler! {
    struct SeltLifeSpanHandler {
        preview_id: Arc<str>,
        browser_gen: u64,
        shared: Arc<Mutex<SharedState>>,
    }

    impl LifeSpanHandler {
        fn on_before_popup(
            &self,
            browser: Option<&mut Browser>,
            _frame: Option<&mut Frame>,
            _popup_id: ::std::os::raw::c_int,
            target_url: Option<&cef::CefString>,
            _target_frame_name: Option<&cef::CefString>,
            _target_disposition: WindowOpenDisposition,
            _user_gesture: ::std::os::raw::c_int,
            _popup_features: Option<&PopupFeatures>,
            _window_info: Option<&mut WindowInfo>,
            _client: Option<&mut Option<Client>>,
            _settings: Option<&mut BrowserSettings>,
            _extra_info: Option<&mut Option<DictionaryValue>>,
            _no_javascript_access: Option<&mut ::std::os::raw::c_int>,
        ) -> ::std::os::raw::c_int {
            if let Some(url) = target_url.map(ToString::to_string)
                && let Ok(valid) = validate_navigation_url(&url)
                && valid != "about:blank"
                && let Some(frame) = browser.and_then(|b| b.main_frame())
            {
                frame.load_url(Some(&cef::CefString::from(valid.as_str())));
            }
            1
        }

        fn on_after_created(&self, browser: Option<&mut Browser>) {
            let Some(browser) = browser else {
                return;
            };
            let b = browser.clone();
            let mut is_stale = false;
            let pending_url = if let Ok(mut shared) = self.shared.lock() {
                shared.note_activity();
                if let Some(sess) = shared.sessions.get_mut(self.preview_id.as_ref()) {
                    if sess.browser_gen == self.browser_gen {
                        sess.browser = Some(b.clone());
                        sess.pending_url.take()
                    } else {
                        is_stale = true;
                        None
                    }
                } else {
                    is_stale = true;
                    None
                }
            } else {
                is_stale = true;
                None
            };
            if is_stale {
                if let Some(host) = b.host() {
                    host.close_browser(1);
                }
                return;
            }
            if let Some(host) = b.host() {
                host.notify_screen_info_changed();
                host.was_resized();
            }
            if let Some(url) = pending_url
                && let Some(frame) = b.main_frame()
            {
                frame.load_url(Some(&cef::CefString::from(url.as_str())));
            }
        }

        fn on_before_close(&self, _browser: Option<&mut Browser>) {
            if let Ok(mut shared) = self.shared.lock()
                && let Some(sess) = shared.sessions.get_mut(self.preview_id.as_ref())
                && sess.browser_gen == self.browser_gen
            {
                sess.closed = true;
                sess.browser = None;
                shared.note_activity();
            }
        }
    }
}

wrap_jsdialog_handler! {
    struct SeltJsdialogHandler;

    impl JsdialogHandler {
        fn on_jsdialog(
            &self,
            _browser: Option<&mut Browser>,
            _origin_url: Option<&cef::CefString>,
            _dialog_type: JsdialogType,
            _message_text: Option<&cef::CefString>,
            _default_prompt_text: Option<&cef::CefString>,
            callback: Option<&mut JsdialogCallback>,
            suppress_message: Option<&mut ::std::os::raw::c_int>,
        ) -> ::std::os::raw::c_int {
            if let Some(suppress) = suppress_message {
                *suppress = 1;
            }
            let _ = callback;
            0
        }

        fn on_before_unload_dialog(
            &self,
            _browser: Option<&mut Browser>,
            _message_text: Option<&cef::CefString>,
            _is_reload: ::std::os::raw::c_int,
            callback: Option<&mut JsdialogCallback>,
        ) -> ::std::os::raw::c_int {
            if let Some(cb) = callback {
                cef::ImplJsdialogCallback::cont(cb, 1, None);
                return 1;
            }
            0
        }
    }
}

wrap_dialog_handler! {
    struct SeltDialogHandler;

    impl DialogHandler {
        fn on_file_dialog(
            &self,
            _browser: Option<&mut Browser>,
            _mode: FileDialogMode,
            _title: Option<&cef::CefString>,
            _default_file_path: Option<&cef::CefString>,
            _accept_filters: Option<&mut cef::CefStringList>,
            _accept_extensions: Option<&mut cef::CefStringList>,
            _accept_descriptions: Option<&mut cef::CefStringList>,
            callback: Option<&mut FileDialogCallback>,
        ) -> ::std::os::raw::c_int {
            if let Some(cb) = callback {
                cef::ImplFileDialogCallback::cancel(cb);
            }
            1
        }
    }
}

wrap_download_handler! {
    struct SeltDownloadHandler;

    impl DownloadHandler {
        fn can_download(
            &self,
            _browser: Option<&mut Browser>,
            _url: Option<&cef::CefString>,
            _request_method: Option<&cef::CefString>,
        ) -> ::std::os::raw::c_int {
            0
        }
    }
}

#[derive(Clone)]
struct SeltClientHandlers {
    render: RenderHandler,
    load: LoadHandler,
    display: DisplayHandler,
    request: RequestHandler,
    life_span: LifeSpanHandler,
    jsdialog: JsdialogHandler,
    dialog: DialogHandler,
    download: DownloadHandler,
}

wrap_client! {
    pub(crate) struct SeltClient {
        preview_id: Arc<str>,
        browser_gen: u64,
        shared: Arc<Mutex<SharedState>>,
        handlers: SeltClientHandlers,
    }

    impl Client {
        fn render_handler(&self) -> Option<RenderHandler> {
            Some(self.handlers.render.clone())
        }

        fn load_handler(&self) -> Option<LoadHandler> {
            Some(self.handlers.load.clone())
        }

        fn display_handler(&self) -> Option<DisplayHandler> {
            Some(self.handlers.display.clone())
        }

        fn request_handler(&self) -> Option<RequestHandler> {
            Some(self.handlers.request.clone())
        }

        fn life_span_handler(&self) -> Option<LifeSpanHandler> {
            Some(self.handlers.life_span.clone())
        }

        fn jsdialog_handler(&self) -> Option<JsdialogHandler> {
            Some(self.handlers.jsdialog.clone())
        }

        fn dialog_handler(&self) -> Option<DialogHandler> {
            Some(self.handlers.dialog.clone())
        }

        fn download_handler(&self) -> Option<DownloadHandler> {
            Some(self.handlers.download.clone())
        }

        fn on_process_message_received(
            &self,
            _browser: Option<&mut Browser>,
            _frame: Option<&mut Frame>,
            _source_process: ProcessId,
            message: Option<&mut ProcessMessage>,
        ) -> ::std::os::raw::c_int {
            let Some(msg) = message else {
                return 0;
            };
            let name = cef::CefString::from(&msg.name()).to_string();
            if name != DOM_RESULT_MSG_NAME && name != PICK_RESULT_MSG_NAME {
                return 0;
            }
            let Some(args) = msg.argument_list() else {
                return 1;
            };
            let req_id = cef::CefString::from(&args.string(0)).to_string();
            let eval_ok = args.bool(1) != 0;
            let raw_payload = cef::CefString::from(&args.string(2)).to_string();

            if name == PICK_RESULT_MSG_NAME {
                if eval_ok
                    && let Ok(parsed) = serde_json::from_str::<serde_json::Value>(&raw_payload)
                    && parsed["ok"].as_bool().unwrap_or(false)
                    && let Ok(element) =
                        serde_json::from_value::<WebPreviewPickedElement>(parsed["element"].clone())
                    && let Ok(mut shared) = self.shared.lock()
                    && shared
                        .sessions
                        .get(self.preview_id.as_ref())
                        .is_some_and(|s| s.browser_gen == self.browser_gen)
                {
                    shared.note_activity();
                    shared.emit(BrowserEngineEvent::Picked {
                        preview_id: self.preview_id.to_string(),
                        element,
                    });
                }
                return 1;
            }

            let (ok, mut data, err) = if !eval_ok {
                (false, None, Some(raw_payload))
            } else if let Ok(parsed) = serde_json::from_str::<serde_json::Value>(&raw_payload) {
                if parsed["ok"].as_bool().unwrap_or(false) {
                    (true, Some(parsed["data"].clone()), None)
                } else {
                    (
                        false,
                        None,
                        Some(
                            parsed["error"]
                                .as_str()
                                .unwrap_or("DOM action failed")
                                .to_string(),
                        ),
                    )
                }
            } else {
                (false, None, Some("Invalid DOM response JSON".to_string()))
            };

            let Ok(mut shared) = self.shared.lock() else {
                return 1;
            };
            if !shared
                .sessions
                .get(self.preview_id.as_ref())
                .is_some_and(|s| s.browser_gen == self.browser_gen)
            {
                return 1;
            }
            shared.note_activity();
            if req_id.starts_with("__wait_probe__:") {
                shared.wait_probe_results.insert(req_id, (ok, data, err));
                return 1;
            }
            let Some(mut entry) = shared.pending_dom.remove(&req_id) else {
                return 1;
            };
            if entry.action_kind == "get"
                && let Some(ref mut d) = data
            {
                clamp_get_value_json(d);
            }
            if ok && entry.action_kind == "click" {
                let loading = shared
                    .sessions
                    .get(self.preview_id.as_ref())
                    .is_some_and(|s| s.loading);
                let now = Instant::now();
                entry.ok = true;
                entry.data = data;
                entry.error = None;
                entry.deferred_click = Some(PendingClick {
                    saw_loading: loading,
                    settled_deadline: now + CLICK_SETTLE_GRACE,
                    max_deadline: now + CLICK_SETTLE_MAX,
                });
                shared.pending_dom.insert(req_id, entry);
                return 1;
            }

            shared.emit(BrowserEngineEvent::DomActionResult {
                request_id: req_id,
                preview_id: entry.preview_id,
                ok,
                data,
                error: err,
            });
            1
        }
    }
}

pub(crate) fn create_selt_client(
    preview_id: String,
    browser_gen: u64,
    shared: Arc<Mutex<SharedState>>,
) -> Client {
    let preview_id: Arc<str> = Arc::from(preview_id);
    let handlers = SeltClientHandlers {
        render: SeltRenderHandler::new(Arc::clone(&preview_id), browser_gen, Arc::clone(&shared)),
        load: SeltLoadHandler::new(Arc::clone(&preview_id), browser_gen, Arc::clone(&shared)),
        display: SeltDisplayHandler::new(Arc::clone(&preview_id), browser_gen, Arc::clone(&shared)),
        request: create_request_handler(Arc::clone(&preview_id), Arc::clone(&shared)),
        life_span: SeltLifeSpanHandler::new(
            Arc::clone(&preview_id),
            browser_gen,
            Arc::clone(&shared),
        ),
        jsdialog: SeltJsdialogHandler::new(),
        dialog: SeltDialogHandler::new(),
        download: SeltDownloadHandler::new(),
    };
    SeltClient::new(preview_id, browser_gen, shared, handlers)
}
