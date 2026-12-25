//! Per-session CEF `Client`, render/load/display/lifecycle/permission handlers.

#![cfg(feature = "cef")]

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use cef::rc::Rc;
use cef::{
    BeforeDownloadCallback, Browser, BrowserSettings, Client, CursorInfo, CursorType,
    DialogHandler, DictionaryValue, DisplayHandler, DownloadHandler, DownloadItem,
    DownloadItemCallback, Errorcode, FileDialogCallback, FileDialogMode, Frame, ImplBrowser,
    ImplBrowserHost, ImplClient, ImplDialogHandler, ImplDisplayHandler, ImplDownloadHandler,
    ImplDownloadItemCallback, ImplFrame, ImplJsdialogHandler, ImplLifeSpanHandler, ImplListValue,
    ImplLoadHandler, ImplMediaAccessCallback, ImplNavigationEntry, ImplPermissionHandler,
    ImplPermissionPromptCallback, ImplProcessMessage, ImplRenderHandler, JsdialogCallback,
    JsdialogHandler, JsdialogType, LifeSpanHandler, LoadHandler, LogSeverity, MediaAccessCallback,
    PaintElementType, PermissionHandler, PermissionPromptCallback, PermissionRequestResult,
    PopupFeatures, ProcessId, ProcessMessage, Rect, RenderHandler, RequestHandler, ScreenInfo,
    WindowInfo, WindowOpenDisposition, WrapClient, WrapDialogHandler, WrapDisplayHandler,
    WrapDownloadHandler, WrapJsdialogHandler, WrapLifeSpanHandler, WrapLoadHandler,
    WrapPermissionHandler, WrapRenderHandler, wrap_client, wrap_dialog_handler,
    wrap_display_handler, wrap_download_handler, wrap_jsdialog_handler, wrap_life_span_handler,
    wrap_load_handler, wrap_permission_handler, wrap_render_handler,
};
use selt_shared::web_preview::{
    BrowserEngineEvent, MAX_OPEN_PREVIEWS, PreviewCursor, PreviewErrorSource,
    WebPreviewPickedElement, WebPreviewViewport, format_preview_console_log_line,
    normalize_preview_url, sanitize_preview_text,
};

use crate::cef_backend::{
    dispatch_native_click_ex, dispatch_native_hover, dispatch_native_key, dispatch_native_text,
    spawn_browser_for_session, zoom_factor,
};
use crate::cef_dom::{
    DOM_RESULT_MSG_NAME, INSTALL_INSPECT_HOVER_JS, PICK_RESULT_MSG_NAME, clamp_get_value_json,
};
use crate::cef_requests::{
    create_request_handler, is_url_external, validate_navigation_url_nonblocking,
};
use crate::cef_state::{
    BATCH_INNER_PREFIX, CLICK_SETTLE_GRACE, CLICK_SETTLE_MAX, CefSessionState, MAX_FRAMEBUFFER_DIM,
    MAX_TRACKED_DIRTY_RECTS, NATIVE_ACTION_SETTLE_GRACE, PendingClick, PendingNativeAction,
    SharedState, get_or_create_context,
};

#[cfg(target_os = "macos")]
type CefCursorHandle = *mut u8;
#[cfg(target_os = "linux")]
type CefCursorHandle = ::std::os::raw::c_ulong;
#[cfg(target_os = "windows")]
type CefCursorHandle = cef::sys::HCURSOR;

fn map_cursor_type(ct: CursorType) -> PreviewCursor {
    if ct == CursorType::HAND {
        PreviewCursor::Pointer
    } else if ct == CursorType::IBEAM || ct == CursorType::VERTICALTEXT {
        PreviewCursor::Text
    } else if ct == CursorType::CROSS {
        PreviewCursor::Crosshair
    } else if ct == CursorType::MOVE {
        PreviewCursor::Move
    } else if ct == CursorType::GRAB {
        PreviewCursor::Grab
    } else if ct == CursorType::GRABBING {
        PreviewCursor::Grabbing
    } else if ct == CursorType::NOTALLOWED || ct == CursorType::NODROP {
        PreviewCursor::NotAllowed
    } else if ct == CursorType::WAIT {
        PreviewCursor::Wait
    } else if ct == CursorType::PROGRESS {
        PreviewCursor::Progress
    } else if ct == CursorType::EASTRESIZE
        || ct == CursorType::WESTRESIZE
        || ct == CursorType::EASTWESTRESIZE
        || ct == CursorType::COLUMNRESIZE
    {
        PreviewCursor::EwResize
    } else if ct == CursorType::NORTHRESIZE
        || ct == CursorType::SOUTHRESIZE
        || ct == CursorType::NORTHSOUTHRESIZE
        || ct == CursorType::ROWRESIZE
    {
        PreviewCursor::NsResize
    } else if ct == CursorType::NORTHEASTRESIZE
        || ct == CursorType::SOUTHWESTRESIZE
        || ct == CursorType::NORTHEASTSOUTHWESTRESIZE
    {
        PreviewCursor::NeswResize
    } else if ct == CursorType::NORTHWESTRESIZE
        || ct == CursorType::SOUTHEASTRESIZE
        || ct == CursorType::NORTHWESTSOUTHEASTRESIZE
    {
        PreviewCursor::NwseResize
    } else if ct == CursorType::ZOOMIN {
        PreviewCursor::ZoomIn
    } else if ct == CursorType::ZOOMOUT {
        PreviewCursor::ZoomOut
    } else {
        PreviewCursor::Default
    }
}

fn urls_match_loosely(a: &str, b: &str) -> bool {
    a.trim_end_matches('/') == b.trim_end_matches('/')
}

fn session_is_external(sess: &CefSessionState, live_frame_ext: bool) -> bool {
    if sess.opener_is_external {
        return true;
    }
    if sess.main_is_localhost.load(Ordering::Acquire) {
        return false;
    }
    live_frame_ext
        || is_url_external(&sess.url)
        || sess.requested_url.as_deref().is_some_and(is_url_external)
}

/// Creates a new independent session for `NEW_FOREGROUND_TAB` / `NEW_BACKGROUND_TAB` / `on_open_urlfrom_tab`
/// instead of clobbering the opener tab, respecting `MAX_OPEN_PREVIEWS`.
pub(crate) fn open_popup_tab_session(
    shared: &Arc<Mutex<SharedState>>,
    parent_preview_id: &str,
    parent_browser_gen: u64,
    live_frame_ext: bool,
    url: &str,
) {
    let target_is_localhost =
        url != "about:blank" && normalize_preview_url(url).is_ok_and(|n| n.is_localhost);
    let private = {
        let Ok(s) = shared.lock() else {
            return;
        };
        if s.sessions.len() >= MAX_OPEN_PREVIEWS {
            return;
        }
        let Some(p) = s.sessions.get(parent_preview_id) else {
            return;
        };
        if p.browser_gen != parent_browser_gen {
            return;
        }
        if target_is_localhost && session_is_external(p, live_frame_ext) {
            s.emit_error(
                parent_preview_id,
                PreviewErrorSource::Load,
                "External page cannot open localhost tab",
                Some(url),
            );
            return;
        }
        p.private
    };
    let Some(ctx) = get_or_create_context(shared, private) else {
        return;
    };
    let mut unused_ctx: Option<cef::RequestContext> = None;
    let spawn_info = {
        let Ok(mut s) = shared.lock() else {
            drop(ctx);
            return;
        };
        if s.sessions.len() >= MAX_OPEN_PREVIEWS {
            unused_ctx = Some(ctx);
            None
        } else if let Some((project_id, p_private, host_scale, custom_size)) = s
            .sessions
            .get(parent_preview_id)
            .filter(|p| p.browser_gen == parent_browser_gen && p.private == private)
            .map(|p| {
                (
                    p.project_id.clone(),
                    p.private,
                    p.host_scale_factor,
                    p.custom_size,
                )
            })
        {
            s.popup_seq += 1;
            let child_id = format!("{parent_preview_id}-tab-{}", s.popup_seq);
            s.record_popup_opened(
                parent_preview_id,
                parent_browser_gen,
                child_id.clone(),
                url.to_string(),
            );
            if p_private {
                s.private_contexts.insert(child_id.clone(), ctx.clone());
            }
            let mut sess =
                CefSessionState::new(project_id.clone(), WebPreviewViewport::Desktop, p_private);
            sess.nav_seq = 1;
            sess.host_scale_factor = host_scale;
            sess.custom_size = custom_size;
            sess.recompute_device_scale();
            sess.context = Some(ctx.clone());
            sess.pending_url = Some(url.to_string());
            sess.requested_url = Some(url.to_string());
            sess.loading = true;
            sess.update_main_is_localhost(url);
            let main_local = Arc::clone(&sess.main_is_localhost);
            let browser_gen = sess.browser_gen;
            s.sessions.insert(child_id.clone(), sess);
            s.emit(BrowserEngineEvent::SessionCreated {
                preview_id: child_id.clone(),
                project_id,
            });
            s.emit(BrowserEngineEvent::PopupOpened {
                parent_preview_id: parent_preview_id.to_string(),
                preview_id: child_id.clone(),
                url: url.to_string(),
            });
            s.note_activity();
            Some((child_id, browser_gen, main_local, ctx))
        } else {
            unused_ctx = Some(ctx);
            None
        }
    };
    drop(unused_ctx);
    if let Some((child_id, browser_gen, main_local, ctx)) = spawn_info {
        spawn_browser_for_session(shared, &child_id, browser_gen, main_local, ctx);
    }
}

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

        fn screen_point(
            &self,
            _browser: Option<&mut Browser>,
            view_x: ::std::os::raw::c_int,
            view_y: ::std::os::raw::c_int,
            screen_x: Option<&mut ::std::os::raw::c_int>,
            screen_y: Option<&mut ::std::os::raw::c_int>,
        ) -> ::std::os::raw::c_int {
            #[cfg(not(target_os = "macos"))]
            let scale = self
                .shared
                .lock()
                .ok()
                .and_then(|s| s.sessions.get(self.preview_id.as_ref()).map(|sess| sess.device_scale_factor))
                .unwrap_or(1.0)
                .max(1.0);
            #[cfg(not(target_os = "macos"))]
            let (out_x, out_y) = (
                (view_x as f32 * scale).round() as i32,
                (view_y as f32 * scale).round() as i32,
            );
            #[cfg(target_os = "macos")]
            let (out_x, out_y) = (view_x, view_y);
            if let Some(sx) = screen_x {
                *sx = out_x;
            }
            if let Some(sy) = screen_y {
                *sy = out_y;
            }
            1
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

        fn on_popup_show(&self, _browser: Option<&mut Browser>, show: ::std::os::raw::c_int) {
            let visible = show != 0;
            if let Ok(mut shared) = self.shared.lock() {
                let need_flush = if let Some(sess) = shared.sessions.get_mut(self.preview_id.as_ref())
                    && sess.browser_gen == self.browser_gen
                {
                    if visible {
                        sess.popup_visible = true;
                        false
                    } else {
                        sess.hide_popup()
                    }
                } else {
                    false
                };
                if need_flush {
                    shared.note_paint();
                    shared.flush_dirty_frame(&self.preview_id, true);
                }
            }
        }

        fn on_popup_size(&self, _browser: Option<&mut Browser>, rect: Option<&Rect>) {
            let Some(r) = rect else {
                return;
            };
            if let Ok(mut shared) = self.shared.lock()
                && let Some(sess) = shared.sessions.get_mut(self.preview_id.as_ref())
                && sess.browser_gen == self.browser_gen
            {
                sess.set_popup_rect([r.x, r.y, r.width, r.height]);
            }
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
            if buffer.is_null() || width <= 0 || height <= 0 {
                return;
            }
            let w = width as u32;
            let h = height as u32;
            if w > MAX_FRAMEBUFFER_DIM || h > MAX_FRAMEBUFFER_DIM {
                return;
            }
            let len = (w as usize).saturating_mul(h as usize).saturating_mul(4);
            // SAFETY: CEF guarantees `buffer` points to `width * height * 4` BGRA bytes for this callback.
            let bgra = unsafe { std::slice::from_raw_parts(buffer, len) };
            let (clamped, clamped_len, overflowed) = if type_ == PaintElementType::VIEW {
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
                (clamped, clamped_len, overflowed)
            } else {
                ([[0u32; 4]; MAX_TRACKED_DIRTY_RECTS], 0, false)
            };

            let Ok(mut shared) = self.shared.lock() else {
                return;
            };

            if type_ == PaintElementType::POPUP {
                let updated = if let Some(sess) = shared.sessions.get_mut(self.preview_id.as_ref())
                    && sess.browser_gen == self.browser_gen
                {
                    sess.record_popup_bgra(bgra, w, h)
                } else {
                    false
                };
                if updated {
                    shared.note_paint();
                    shared.flush_dirty_frame(&self.preview_id, true);
                }
                return;
            }

            if type_ != PaintElementType::VIEW {
                return;
            }

            let rect_slice = if overflowed {
                &[][..]
            } else {
                &clamped[..clamped_len]
            };
            let paint_result = if let Some(sess) = shared.sessions.get_mut(self.preview_id.as_ref())
                && sess.browser_gen == self.browser_gen
            {
                // Suppress blank `about:blank` paints while a navigation target is pending/requested.
                if sess.url == "about:blank"
                    && (sess.pending_url.is_some() || sess.requested_url.is_some())
                {
                    return;
                }
                let same_size = sess.record_bgra_paint(bgra, w, h, rect_slice);
                let vp_applied = if sess.pending_viewport_applied {
                    let (ew, eh) = sess.effective_dimensions();
                    let scale = sess.device_scale_factor.clamp(1.0, 4.0);
                    let pw = (ew as f32 * scale).round() as u32;
                    let ph = (eh as f32 * scale).round() as u32;
                    let matches_size = (w.abs_diff(ew) <= 2 && h.abs_diff(eh) <= 2)
                        || (w.abs_diff(pw) <= 2 && h.abs_diff(ph) <= 2);
                    if matches_size {
                        sess.pending_viewport_applied = false;
                        let scale_millis = (scale * 1000.0).round() as u32;
                        Some((ew, eh, scale_millis))
                    } else {
                        None
                    }
                } else {
                    None
                };
                Some((same_size, vp_applied))
            } else {
                None
            };
            if let Some((same_size, vp_applied)) = paint_result {
                shared.note_paint();
                shared.flush_dirty_frame(&self.preview_id, !same_size);
                if let Some((ew, eh, scale_millis)) = vp_applied {
                    shared.emit(BrowserEngineEvent::ViewportApplied {
                        preview_id: self.preview_id.to_string(),
                        width: ew,
                        height: eh,
                        scale_millis,
                    });
                }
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
                        if u != "about:blank" {
                            if let Some(ref req) = sess.requested_url {
                                if urls_match_loosely(&u, req) {
                                    sess.requested_url = None;
                                } else if !loading && u == sess.url {
                                    // Stale load-end from the previous page before the newer Navigate commits.
                                    sess.loading = true;
                                    return;
                                } else if u != sess.url {
                                    // Committed a different URL (e.g. redirect of `requested_url`).
                                    sess.requested_url = None;
                                }
                            }
                            if sess.url != u {
                                sess.hover_js_url = None;
                                sess.painted_for_nav = false;
                                sess.url_change_seq = sess.url_change_seq.saturating_add(1);
                            }
                            sess.url = u;
                            sess.update_main_is_localhost(&sess.url);
                            if sess.main_is_localhost.load(Ordering::Acquire) {
                                sess.opener_is_external = false;
                            }
                        } else if sess.requested_url.is_none() {
                            if sess.url != u {
                                sess.hover_js_url = None;
                                sess.painted_for_nav = false;
                                sess.url_change_seq = sess.url_change_seq.saturating_add(1);
                            }
                            sess.url = u;
                            sess.update_main_is_localhost(&sess.url);
                        }
                    }
                    if let Some(t) = live_title {
                        sess.title = t;
                    }
                    if !loading && (sess.pending_url.is_some() || sess.requested_url.is_some()) {
                        sess.loading = true;
                        return;
                    }
                    if loading {
                        sess.hover_js_url = None;
                        sess.last_progress_pct = Some(0);
                    } else {
                        sess.last_progress_pct = Some(100);
                        sess.browser_history_nav_until = None;
                    }
                    sess.loading = loading;
                    sess.pending_history_fallback = None;
                    sess.pending_history_settle = None;
                    sess.can_go_back = can_go_back != 0;
                    sess.can_go_forward = can_go_forward != 0;
                    let ev = BrowserEngineEvent::Navigated {
                        preview_id: self.preview_id.to_string(),
                        url: sess.url.clone(),
                        title: sess.title.clone(),
                        loading,
                        can_go_back: sess.can_go_back,
                        can_go_forward: sess.can_go_forward,
                        nav_seq: sess.nav_seq,
                    };
                    let _ = shared.emitter.send(Some(ev));

                    if !loading {
                        if sess.inspect {
                            sess.hover_js_url = Some(sess.url.clone());
                            need_install_hover_js = true;
                        }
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
            let failed = failed_url.map(ToString::to_string);
            let is_aborted = error_code == Errorcode::ABORTED;
            let err_msg = error_text
                .map(ToString::to_string)
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| "Navigation failed".to_string());

            if let Ok(mut guard) = self.shared.lock() {
                let shared = &mut *guard;
                shared.note_activity();
                let should_handle = shared
                    .sessions
                    .get(self.preview_id.as_ref())
                    .is_some_and(|sess| {
                        if sess.browser_gen != self.browser_gen {
                            return false;
                        }
                        if is_aborted {
                            sess.pending_url.is_none()
                                && sess.requested_url.as_deref().is_some_and(|req| {
                                    failed
                                        .as_deref()
                                        .is_some_and(|f| urls_match_loosely(f, req))
                                })
                        } else {
                            true
                        }
                    });
                if !should_handle {
                    return;
                }
                if !is_aborted {
                    shared.emit_error(
                        &self.preview_id,
                        PreviewErrorSource::Load,
                        &err_msg,
                        failed.as_deref(),
                    );
                }
                if let Some(sess) = shared.sessions.get_mut(self.preview_id.as_ref()) {
                    sess.loading = false;
                    sess.requested_url = None;
                    sess.pending_history_fallback = None;
                    sess.pending_history_settle = None;
                    sess.browser_history_nav_until = None;
                    sess.last_progress_pct = None;
                    let cur_url = sess.url.clone();
                    sess.update_main_is_localhost(&cur_url);
                    let ev = BrowserEngineEvent::Navigated {
                        preview_id: self.preview_id.to_string(),
                        url: sess.url.clone(),
                        title: sess.title.clone(),
                        loading: false,
                        can_go_back: sess.can_go_back,
                        can_go_forward: sess.can_go_forward,
                        nav_seq: sess.nav_seq,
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
            browser: Option<&mut Browser>,
            frame: Option<&mut Frame>,
            url: Option<&cef::CefString>,
        ) {
            if frame.as_ref().is_some_and(|f| f.is_main() == 0) {
                return;
            }
            let Some(url) = url.map(ToString::to_string) else {
                return;
            };
            let browser_nav_flags = browser
                .as_ref()
                .map(|b| (b.can_go_back() != 0, b.can_go_forward() != 0));
            let mut need_invalidate = false;
            if let Ok(mut guard) = self.shared.lock() {
                let shared = &mut *guard;
                let mut should_emit_spa = false;
                if let Some(sess) = shared.sessions.get_mut(self.preview_id.as_ref())
                    && sess.browser_gen == self.browser_gen
                {
                    let prev_url = sess.url.clone();
                    if url != "about:blank" {
                        if !sess.loading
                            && let Some(ref req) = sess.requested_url
                            && (urls_match_loosely(&url, req) || url != prev_url)
                        {
                            sess.requested_url = None;
                        }
                        sess.url = url;
                        sess.update_main_is_localhost(&sess.url);
                        if sess.main_is_localhost.load(Ordering::Acquire) {
                            sess.opener_is_external = false;
                        }
                    } else if sess.requested_url.is_none() {
                        sess.url = url;
                        sess.update_main_is_localhost(&sess.url);
                    }
                    let changed = sess.url != prev_url;
                    if changed {
                        sess.hover_js_url = None;
                        sess.painted_for_nav = false;
                        sess.url_change_seq = sess.url_change_seq.saturating_add(1);
                        sess.pending_history_fallback = None;
                        sess.pending_history_settle = None;
                    }
                    if changed && !sess.loading {
                        if let Some((back, fwd)) = browser_nav_flags {
                            sess.can_go_back = back;
                            sess.can_go_forward = fwd;
                        }
                        let ev = BrowserEngineEvent::Navigated {
                            preview_id: self.preview_id.to_string(),
                            url: sess.url.clone(),
                            title: sess.title.clone(),
                            loading: false,
                            can_go_back: sess.can_go_back,
                            can_go_forward: sess.can_go_forward,
                            nav_seq: sess.nav_seq,
                        };
                        let _ = shared.emitter.send(Some(ev));
                        should_emit_spa = true;
                    }
                    shared.note_activity();
                }
                if should_emit_spa && !shared.republish_current_frame(&self.preview_id) {
                    need_invalidate = true;
                }
            }
            if need_invalidate
                && let Some(host) = browser.and_then(|b| b.host())
            {
                host.invalidate(PaintElementType::VIEW);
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
                        nav_seq: sess.nav_seq,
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
            let loc = src
                .as_deref()
                .filter(|s| !s.is_empty())
                .map(|s| format!("{s}:{line}"));
            let msg_with_loc = match &loc {
                Some(l) => format!("{msg} ({l})"),
                None => msg.clone(),
            };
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
                    line: format_preview_console_log_line(level_name, &msg_with_loc),
                });
                if is_error {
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

        fn on_loading_progress_change(&self, _browser: Option<&mut Browser>, progress: f64) {
            let pct = (progress.clamp(0.0, 1.0) * 100.0).round() as u8;
            if let Ok(mut shared) = self.shared.lock()
                && let Some(sess) = shared.sessions.get_mut(self.preview_id.as_ref())
                && sess.browser_gen == self.browser_gen
                && sess.last_progress_pct != Some(pct)
            {
                sess.last_progress_pct = Some(pct);
                shared.emit(BrowserEngineEvent::LoadingProgress {
                    preview_id: self.preview_id.to_string(),
                    progress_pct: pct,
                });
            }
        }

        fn on_cursor_change(
            &self,
            _browser: Option<&mut Browser>,
            _cursor: CefCursorHandle,
            type_: CursorType,
            _custom_cursor_info: Option<&CursorInfo>,
        ) -> ::std::os::raw::c_int {
            let next = map_cursor_type(type_);
            if let Ok(mut shared) = self.shared.lock()
                && let Some(sess) = shared.sessions.get_mut(self.preview_id.as_ref())
                && sess.browser_gen == self.browser_gen
                && sess.cursor != next
            {
                sess.cursor = next;
                shared.emit(BrowserEngineEvent::CursorChanged {
                    preview_id: self.preview_id.to_string(),
                    cursor: next,
                });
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
            popup_id: ::std::os::raw::c_int,
            target_url: Option<&cef::CefString>,
            _target_frame_name: Option<&cef::CefString>,
            target_disposition: WindowOpenDisposition,
            user_gesture: ::std::os::raw::c_int,
            popup_features: Option<&PopupFeatures>,
            window_info: Option<&mut WindowInfo>,
            client: Option<&mut Option<Client>>,
            settings: Option<&mut BrowserSettings>,
            _extra_info: Option<&mut Option<DictionaryValue>>,
            _no_javascript_access: Option<&mut ::std::os::raw::c_int>,
        ) -> ::std::os::raw::c_int {
            if user_gesture == 0 {
                return 1;
            }
            let raw_url = target_url.map(ToString::to_string).unwrap_or_default();
            let valid_url = if raw_url.is_empty() || raw_url == "about:blank" {
                "about:blank".to_string()
            } else {
                match validate_navigation_url_nonblocking(&raw_url) {
                    Ok(u) => u,
                    Err(_) => return 1,
                }
            };
            let live_frame_ext = browser
                .as_ref()
                .and_then(|b| b.main_frame())
                .map(|f| cef::CefString::from(&f.url()).to_string())
                .is_some_and(|u| is_url_external(&u));
            let target_is_localhost = valid_url != "about:blank"
                && normalize_preview_url(&valid_url).is_ok_and(|n| n.is_localhost);

            if target_disposition == WindowOpenDisposition::NEW_POPUP {
                let (Some(win_info), Some(client_slot)) = (window_info, client) else {
                    return 1;
                };
                let created = {
                    let Ok(mut s) = self.shared.lock() else {
                        return 1;
                    };
                    if s.sessions.len() >= MAX_OPEN_PREVIEWS {
                        return 1;
                    }
                    let Some((project_id, private, host_scale, ctx, parent_is_external)) = s
                        .sessions
                        .get(self.preview_id.as_ref())
                        .filter(|p| p.browser_gen == self.browser_gen)
                        .map(|p| {
                            (
                                p.project_id.clone(),
                                p.private,
                                p.host_scale_factor,
                                p.context.clone(),
                                session_is_external(p, live_frame_ext),
                            )
                        })
                    else {
                        return 1;
                    };
                    if target_is_localhost && parent_is_external {
                        s.emit_error(
                            &self.preview_id,
                            PreviewErrorSource::Load,
                            "External page cannot open localhost popup",
                            Some(&valid_url),
                        );
                        return 1;
                    }
                    s.popup_seq += 1;
                    let child_id = format!("{}-popup-{}", self.preview_id, s.popup_seq);
                    s.record_popup_opened(
                        self.preview_id.as_ref(),
                        self.browser_gen,
                        child_id.clone(),
                        valid_url.clone(),
                    );
                    let mut sess = CefSessionState::new(project_id.clone(), WebPreviewViewport::Desktop, private);
                    sess.nav_seq = 1;
                    sess.opener_is_external = parent_is_external;
                    sess.host_scale_factor = host_scale;
                    if let Some(pf) = popup_features {
                        let pw = if pf.width_set != 0 && pf.width > 0 {
                            (pf.width as u32).clamp(320, 1920)
                        } else {
                            640
                        };
                        let ph = if pf.height_set != 0 && pf.height > 0 {
                            (pf.height as u32).clamp(240, 1200)
                        } else {
                            720
                        };
                        sess.custom_size = Some((pw, ph));
                    } else {
                        sess.custom_size = Some((640, 720));
                    }
                    sess.recompute_device_scale();
                    sess.context = ctx;
                    if valid_url != "about:blank" {
                        sess.requested_url = Some(valid_url.clone());
                        sess.loading = true;
                        sess.update_main_is_localhost(&valid_url);
                    }
                    let main_local = Arc::clone(&sess.main_is_localhost);
                    let browser_gen = sess.browser_gen;
                    s.sessions.insert(child_id.clone(), sess);
                    s.pending_browser_creations.fetch_add(1, Ordering::AcqRel);
                    s.pending_popups
                        .insert((self.preview_id.to_string(), popup_id), child_id.clone());
                    s.emit(BrowserEngineEvent::SessionCreated {
                        preview_id: child_id.clone(),
                        project_id,
                    });
                    s.emit(BrowserEngineEvent::PopupOpened {
                        parent_preview_id: self.preview_id.to_string(),
                        preview_id: child_id.clone(),
                        url: valid_url,
                    });
                    s.note_activity();
                    (child_id, browser_gen, main_local)
                };
                #[cfg(target_os = "linux")]
                {
                    *win_info = WindowInfo::default().set_as_windowless(0);
                }
                #[cfg(not(target_os = "linux"))]
                {
                    *win_info = WindowInfo::default().set_as_windowless(std::ptr::null_mut());
                }
                *client_slot = Some(create_selt_client(
                    created.0,
                    created.1,
                    created.2,
                    Arc::clone(&self.shared),
                ));
                if let Some(st) = settings {
                    *st = BrowserSettings {
                        windowless_frame_rate: 60,
                        background_color: 0xffffffff,
                        ..BrowserSettings::default()
                    };
                }
                // Return 0 so CEF creates the real OSR child popup and preserves `window.opener.postMessage`.
                return 0;
            }

            if matches!(
                target_disposition,
                WindowOpenDisposition::NEW_FOREGROUND_TAB
                    | WindowOpenDisposition::NEW_BACKGROUND_TAB
                    | WindowOpenDisposition::NEW_WINDOW
            ) && valid_url != "about:blank"
            {
                open_popup_tab_session(
                    &self.shared,
                    &self.preview_id,
                    self.browser_gen,
                    live_frame_ext,
                    &valid_url,
                );
            }
            1
        }

        fn on_before_popup_aborted(
            &self,
            _browser: Option<&mut Browser>,
            popup_id: ::std::os::raw::c_int,
        ) {
            let cleanup = if let Ok(mut shared) = self.shared.lock() {
                if let Some(child_id) = shared
                    .pending_popups
                    .remove(&(self.preview_id.to_string(), popup_id))
                {
                    let _ = shared.pending_browser_creations.try_update(
                        Ordering::AcqRel,
                        Ordering::Acquire,
                        |n| Some(n.saturating_sub(1)),
                    );
                    let drained = shared.purge_session_pending(&child_id, "Popup aborted");
                    let removed = shared.sessions.remove(&child_id);
                    if let Some(mut sess) = removed {
                        if sess.private {
                            let ctx = sess.context.take();
                            shared.retire_private_context(&child_id, ctx);
                        }
                        shared.emit(BrowserEngineEvent::SessionClosed {
                            preview_id: child_id,
                        });
                        shared.note_activity();
                        Some((Some(sess), drained))
                    } else {
                        Some((None, drained))
                    }
                } else {
                    None
                }
            } else {
                None
            };
            drop(cleanup);
        }

        fn on_after_created(&self, browser: Option<&mut Browser>) {
            let Some(browser) = browser else {
                return;
            };
            let b = browser.clone();
            let mut is_stale = false;
            let pending_url = if let Ok(mut shared) = self.shared.lock() {
                let _ = shared.pending_browser_creations.try_update(
                    Ordering::AcqRel,
                    Ordering::Acquire,
                    |n| Some(n.saturating_sub(1)),
                );
                shared.open_browsers.fetch_add(1, Ordering::AcqRel);
                shared
                    .pending_popups
                    .retain(|_, v| v != self.preview_id.as_ref());
                shared.note_activity();
                let clearing = shared
                    .pending_clears
                    .iter()
                    .any(|c| c.preview_id == self.preview_id.as_ref());
                if let Some(sess) = shared.sessions.get_mut(self.preview_id.as_ref()) {
                    if sess.browser_gen == self.browser_gen {
                        sess.browser = Some(b.clone());
                        if clearing {
                            None
                        } else {
                            sess.pending_url.take()
                        }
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
                if let Ok(mut shared) = self.shared.lock() {
                    shared.pending_stale_closes.push(b);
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
            let cleanup = if let Ok(mut shared) = self.shared.lock() {
                let _ = shared.open_browsers.try_update(
                    Ordering::AcqRel,
                    Ordering::Acquire,
                    |n| Some(n.saturating_sub(1)),
                );
                let is_live_gen = shared
                    .sessions
                    .get(self.preview_id.as_ref())
                    .is_some_and(|sess| sess.browser_gen == self.browser_gen);
                if is_live_gen {
                    let drained = shared
                        .purge_session_pending(&self.preview_id, "Preview session closed");
                    let mut removed = shared.sessions.remove(self.preview_id.as_ref());
                    if let Some(ref mut sess) = removed {
                        sess.closed = true;
                        if sess.private {
                            let ctx = sess.context.take();
                            shared.retire_private_context(&self.preview_id, ctx);
                        }
                    }
                    shared.emit(BrowserEngineEvent::SessionClosed {
                        preview_id: self.preview_id.to_string(),
                    });
                    shared.note_activity();
                    Some((removed, drained))
                } else {
                    None
                }
            } else {
                None
            };
            // Drop removed session (`Browser`, `RequestContext`) and `Registration` handles outside lock.
            drop(cleanup);
        }
    }
}

wrap_jsdialog_handler! {
    struct SeltJsdialogHandler {
        preview_id: Arc<str>,
        browser_gen: u64,
        shared: Arc<Mutex<SharedState>>,
    }

    impl JsdialogHandler {
        fn on_jsdialog(
            &self,
            _browser: Option<&mut Browser>,
            _origin_url: Option<&cef::CefString>,
            _dialog_type: JsdialogType,
            message_text: Option<&cef::CefString>,
            _default_prompt_text: Option<&cef::CefString>,
            callback: Option<&mut JsdialogCallback>,
            suppress_message: Option<&mut ::std::os::raw::c_int>,
        ) -> ::std::os::raw::c_int {
            let msg = sanitize_preview_text(
                &message_text.map(ToString::to_string).unwrap_or_default(),
                200,
            );
            if let Ok(mut shared) = self.shared.lock() {
                shared.record_dialog(self.preview_id.as_ref(), self.browser_gen, "js_dialog", msg);
            }
            if let Some(suppress) = suppress_message {
                *suppress = 1;
            }
            let _ = callback;
            0
        }

        fn on_before_unload_dialog(
            &self,
            _browser: Option<&mut Browser>,
            message_text: Option<&cef::CefString>,
            _is_reload: ::std::os::raw::c_int,
            callback: Option<&mut JsdialogCallback>,
        ) -> ::std::os::raw::c_int {
            let msg = sanitize_preview_text(
                &message_text.map(ToString::to_string).unwrap_or_default(),
                200,
            );
            if let Ok(mut shared) = self.shared.lock() {
                shared.record_dialog(
                    self.preview_id.as_ref(),
                    self.browser_gen,
                    "beforeunload",
                    msg,
                );
            }
            if let Some(cb) = callback {
                cef::ImplJsdialogCallback::cont(cb, 1, None);
                return 1;
            }
            0
        }
    }
}

wrap_dialog_handler! {
    struct SeltDialogHandler {
        preview_id: Arc<str>,
        browser_gen: u64,
        shared: Arc<Mutex<SharedState>>,
    }

    impl DialogHandler {
        fn on_file_dialog(
            &self,
            _browser: Option<&mut Browser>,
            _mode: FileDialogMode,
            title: Option<&cef::CefString>,
            _default_file_path: Option<&cef::CefString>,
            _accept_filters: Option<&mut cef::CefStringList>,
            _accept_extensions: Option<&mut cef::CefStringList>,
            _accept_descriptions: Option<&mut cef::CefStringList>,
            callback: Option<&mut FileDialogCallback>,
        ) -> ::std::os::raw::c_int {
            let msg = sanitize_preview_text(
                &title.map(ToString::to_string).unwrap_or_default(),
                200,
            );
            if let Ok(mut shared) = self.shared.lock() {
                shared.record_dialog(
                    self.preview_id.as_ref(),
                    self.browser_gen,
                    "file_dialog",
                    msg,
                );
            }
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

        fn on_before_download(
            &self,
            _browser: Option<&mut Browser>,
            _download_item: Option<&mut DownloadItem>,
            _suggested_name: Option<&cef::CefString>,
            _callback: Option<&mut BeforeDownloadCallback>,
        ) -> ::std::os::raw::c_int {
            // Return 1 without continuing callback to fail closed and suppress dialogs/writes.
            1
        }

        fn on_download_updated(
            &self,
            _browser: Option<&mut Browser>,
            _download_item: Option<&mut DownloadItem>,
            callback: Option<&mut DownloadItemCallback>,
        ) {
            if let Some(cb) = callback {
                cb.cancel();
            }
        }
    }
}

wrap_permission_handler! {
    struct SeltPermissionHandler;

    impl PermissionHandler {
        fn on_request_media_access_permission(
            &self,
            _browser: Option<&mut Browser>,
            _frame: Option<&mut Frame>,
            _requesting_origin: Option<&cef::CefString>,
            _requested_permissions: u32,
            callback: Option<&mut MediaAccessCallback>,
        ) -> ::std::os::raw::c_int {
            if let Some(cb) = callback {
                cb.cancel();
            }
            1
        }

        fn on_show_permission_prompt(
            &self,
            _browser: Option<&mut Browser>,
            _prompt_id: u64,
            _requesting_origin: Option<&cef::CefString>,
            _requested_permissions: u32,
            callback: Option<&mut PermissionPromptCallback>,
        ) -> ::std::os::raw::c_int {
            if let Some(cb) = callback {
                cb.cont(PermissionRequestResult::DENY);
            }
            1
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
    permission: PermissionHandler,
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

        fn permission_handler(&self) -> Option<PermissionHandler> {
            Some(self.handlers.permission.clone())
        }

        fn on_process_message_received(
            &self,
            browser: Option<&mut Browser>,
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
                let zf = browser.as_deref().map(zoom_factor).unwrap_or(1.0);
                if eval_ok
                    && let Ok(parsed) = serde_json::from_str::<serde_json::Value>(&raw_payload)
                    && parsed["ok"].as_bool().unwrap_or(false)
                    && let Ok(mut element) =
                        serde_json::from_value::<WebPreviewPickedElement>(parsed["element"].clone())
                    && let Ok(mut shared) = self.shared.lock()
                    && shared
                        .sessions
                        .get(self.preview_id.as_ref())
                        .is_some_and(|s| s.browser_gen == self.browser_gen)
                {
                    if (zf - 1.0).abs() > 0.001 {
                        element.rect.x = (f64::from(element.rect.x) * zf).round() as i32;
                        element.rect.y = (f64::from(element.rect.y) * zf).round() as i32;
                        element.rect.width =
                            (f64::from(element.rect.width) * zf).round().max(0.0) as u32;
                        element.rect.height =
                            (f64::from(element.rect.height) * zf).round().max(0.0) as u32;
                    }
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

            let mut entry = {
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
                    let is_active_probe = shared.pending_waits.iter().any(|w| {
                        w.preview_id == self.preview_id.as_ref()
                            && w.probe_id.as_deref() == Some(req_id.as_str())
                    });
                    if is_active_probe {
                        shared.wait_probe_results.insert(req_id, (ok, data, err));
                    }
                    return 1;
                }
                let Some(entry) = shared.pending_dom.remove(&req_id) else {
                    return 1;
                };
                entry
            };
            if entry.action_kind == "get"
                && let Some(ref mut d) = data
            {
                clamp_get_value_json(d);
            }
            let zf = browser.as_deref().map(zoom_factor).unwrap_or(1.0);
            let native_to_run = if ok { entry.native_action.take() } else { None };
            let mut dispatched_native = false;
            if let (Some(native), Some(b)) = (native_to_run, browser) {
                match native {
                    PendingNativeAction::Click { button, clicks } => {
                        if let Some(ref d) = data
                            && d["native"].as_bool().unwrap_or(false)
                            && let (Some(x), Some(y)) = (d["x"].as_i64(), d["y"].as_i64())
                        {
                            let vx = (x as f64 * zf).round() as i32;
                            let vy = (y as f64 * zf).round() as i32;
                            dispatch_native_click_ex(b, vx, vy, button, clicks);
                            dispatched_native = true;
                        }
                    }
                    PendingNativeAction::Hover => {
                        if let Some(ref d) = data
                            && d["native"].as_bool().unwrap_or(false)
                            && let (Some(x), Some(y)) = (d["x"].as_i64(), d["y"].as_i64())
                        {
                            let vx = (x as f64 * zf).round() as i32;
                            let vy = (y as f64 * zf).round() as i32;
                            dispatch_native_hover(b, vx, vy);
                            dispatched_native = true;
                        }
                    }
                    PendingNativeAction::Press { key } => {
                        dispatch_native_key(b, &key);
                        dispatched_native = true;
                    }
                    PendingNativeAction::Type { text } => {
                        if data
                            .as_ref()
                            .is_some_and(|d| d["native"].as_bool().unwrap_or(false))
                        {
                            dispatch_native_text(b, &text);
                            dispatched_native = true;
                        }
                    }
                }
            }
            // Convert DOM CSS rects/points returned to callers into unified post-zoom viewport DIPs.
            if ok
                && (zf - 1.0).abs() > 0.001
                && let Some(d) = data.as_mut()
            {
                let scale_rect = |rect: &mut serde_json::Value| {
                    for key in ["x", "y", "width", "height"] {
                        if let Some(v) = rect.get(key).and_then(|v| v.as_f64()) {
                            rect[key] = serde_json::json!((v * zf).round() as i64);
                        }
                    }
                };
                match entry.action_kind {
                    "rect" | "hover" => {
                        if let Some(rect) = d.get_mut("rect") {
                            scale_rect(rect);
                        }
                        if entry.action_kind == "hover" {
                            for key in ["x", "y"] {
                                if let Some(v) = d.get(key).and_then(|v| v.as_f64()) {
                                    d[key] = serde_json::json!((v * zf).round() as i64);
                                }
                            }
                        }
                    }
                    "click" => {
                        for key in ["x", "y"] {
                            if let Some(v) = d.get(key).and_then(|v| v.as_f64()) {
                                d[key] = serde_json::json!((v * zf).round() as i64);
                            }
                        }
                    }
                    "snapshot" | "probe" => {
                        if let Some(refs) = d.get_mut("refs").and_then(|r| r.as_array_mut()) {
                            for item in refs {
                                if let Some(rect) = item.get_mut("rect") {
                                    scale_rect(rect);
                                }
                            }
                        }
                    }
                    _ => {}
                }
            }
            if let Ok(mut shared) = self.shared.lock() {
                if !shared
                    .sessions
                    .get(self.preview_id.as_ref())
                    .is_some_and(|s| s.browser_gen == self.browser_gen)
                {
                    return 1;
                }
                let is_batch_inner = req_id.starts_with(BATCH_INNER_PREFIX);
                let defer_window = if is_batch_inner {
                    // `PendingBatch::SettlingStep` handles adaptive quiescence for batch steps.
                    None
                } else if ok && entry.action_kind == "click" {
                    Some((CLICK_SETTLE_GRACE, CLICK_SETTLE_MAX))
                } else if ok && dispatched_native && entry.action_kind == "press" {
                    Some((NATIVE_ACTION_SETTLE_GRACE, CLICK_SETTLE_MAX))
                } else if ok
                    && dispatched_native
                    && matches!(entry.action_kind, "hover" | "type")
                {
                    Some((NATIVE_ACTION_SETTLE_GRACE, NATIVE_ACTION_SETTLE_GRACE))
                } else {
                    None
                };
                if let Some((grace, max_wait)) = defer_window {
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
                        settled_deadline: now + grace,
                        max_deadline: now + max_wait,
                    });
                    shared.pending_dom.insert(req_id, entry);
                } else {
                    shared.complete_dom_action(req_id, entry.preview_id, ok, data, err);
                }
            }
            1
        }
    }
}

pub(crate) fn create_selt_client(
    preview_id: String,
    browser_gen: u64,
    main_is_localhost: Arc<AtomicBool>,
    shared: Arc<Mutex<SharedState>>,
) -> Client {
    let preview_id: Arc<str> = Arc::from(preview_id);
    let net_tracker = shared
        .lock()
        .map(|s| Arc::clone(&s.net_tracker))
        .unwrap_or_else(|e| Arc::clone(&e.into_inner().net_tracker));
    let handlers = SeltClientHandlers {
        render: SeltRenderHandler::new(Arc::clone(&preview_id), browser_gen, Arc::clone(&shared)),
        load: SeltLoadHandler::new(Arc::clone(&preview_id), browser_gen, Arc::clone(&shared)),
        display: SeltDisplayHandler::new(Arc::clone(&preview_id), browser_gen, Arc::clone(&shared)),
        request: create_request_handler(
            Arc::clone(&preview_id),
            browser_gen,
            main_is_localhost,
            Arc::clone(&shared),
            net_tracker,
        ),
        life_span: SeltLifeSpanHandler::new(
            Arc::clone(&preview_id),
            browser_gen,
            Arc::clone(&shared),
        ),
        jsdialog: SeltJsdialogHandler::new(
            Arc::clone(&preview_id),
            browser_gen,
            Arc::clone(&shared),
        ),
        dialog: SeltDialogHandler::new(Arc::clone(&preview_id), browser_gen, Arc::clone(&shared)),
        download: SeltDownloadHandler::new(),
        permission: SeltPermissionHandler::new(),
    };
    SeltClient::new(preview_id, browser_gen, shared, handlers)
}
