//! Cross-platform `DesktopBackend` abstraction implemented by `macos` (native AppKit/AX/SCK/Vision)
//! and `mock` (deterministic offline/CI engine).

use selt_computer::{MenuGraph, OcrTextSpan, ScreenRect, SemanticNode};
use selt_shared::desktop_use::{DesktopExecutionPlane, DesktopWindowInfo};
use selt_shared::web_preview::{PreviewMouseButton, PreviewScrollDirection};

fn normalize_app_token(s: &str) -> String {
    s.chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .map(|c| c.to_ascii_lowercase())
        .collect()
}

/// Captured RGBA8 framebuffer along with the exact logical screen rectangle that the
/// frame represents (e.g. `SCContentFilter.contentRect` on macOS, which covers the full
/// composited window including Immersive Fullscreen tab/toolbar strips across any display).
#[derive(Clone, Debug)]
pub struct CapturedWindowFrame {
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
    pub logical_bounds: Option<ScreenRect>,
}

/// Reconciles a previously captured composited logical rect (`SCContentFilter.contentRect`)
/// when `CGWindowList` reports updated raw window bounds (e.g. window moved horizontally or
/// settled from a Space-switch slide). Preserves fullscreen header offsets while tracking
/// translations, and invalidates when the raw window size changes.
pub(crate) fn reconcile_capture_bounds(
    old_window_bounds: ScreenRect,
    new_window_bounds: ScreenRect,
    prev_capture: Option<ScreenRect>,
) -> Option<ScreenRect> {
    let prev = prev_capture?;
    if old_window_bounds.width != new_window_bounds.width
        || old_window_bounds.height != new_window_bounds.height
    {
        return None;
    }
    let dx = new_window_bounds.x.saturating_sub(old_window_bounds.x);
    let dy = new_window_bounds.y.saturating_sub(old_window_bounds.y);
    Some(ScreenRect::new(
        prev.x.saturating_add(dx),
        prev.y.saturating_add(dy),
        prev.width,
        prev.height,
    ))
}

/// Prefer real content windows over thin auxiliary strips/overlays (e.g. Chrome's
/// 41px fullscreen toolbar window): non-minimized, >= 120x120, titled, on-screen, largest area.
pub(crate) fn select_best_window(
    mut candidates: Vec<DesktopWindowInfo>,
) -> Option<DesktopWindowInfo> {
    candidates.sort_by_key(|w| {
        let area = u64::from(w.bounds.width).saturating_mul(u64::from(w.bounds.height));
        let substantial = w.bounds.width >= 120 && w.bounds.height >= 120;
        let titled = !w.title.trim().is_empty();
        (!w.is_minimized, substantial, titled, w.is_on_screen, area)
    });
    candidates.pop()
}

/// Backend interface isolating all OS-specific calls behind a clean, testable trait.
pub trait DesktopBackend {
    fn backend_name(&self) -> &'static str;

    fn list_windows(&mut self) -> Result<Vec<DesktopWindowInfo>, String>;

    fn find_window(
        &mut self,
        app: Option<&str>,
        bundle_id: Option<&str>,
        window_id: Option<u32>,
    ) -> Result<DesktopWindowInfo, String> {
        let windows = self.list_windows()?;
        if let Some(wid) = window_id {
            return windows
                .into_iter()
                .find(|w| w.window_id == wid)
                .ok_or_else(|| format!("Window {wid} not found"));
        }
        let bid_q = bundle_id
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_ascii_lowercase);
        let app_q = app
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_ascii_lowercase);
        let app_norm = app_q.as_deref().map(normalize_app_token);
        let candidates: Vec<DesktopWindowInfo> = windows
            .into_iter()
            .filter(|w| {
                let bid_ok = bid_q
                    .as_ref()
                    .is_none_or(|q| w.bundle_id.to_ascii_lowercase() == *q);
                let app_ok = app_q.as_ref().is_none_or(|q| {
                    let an = w.app_name.to_ascii_lowercase();
                    let ti = w.title.to_ascii_lowercase();
                    if an == *q || an.contains(q.as_str()) || ti.contains(q.as_str()) {
                        return true;
                    }
                    // Localized macOS display names (e.g. "Calculadora" / "Editor de Texto") still
                    // carry stable English bundle identifiers (`com.apple.calculator`,
                    // `com.apple.TextEdit`). Match the normalized last dot-segment so
                    // `attach(app="Calculator")` or `attach(app="TextEdit")` works in any locale.
                    if let Some(ref norm_q) = app_norm
                        && norm_q.len() >= 3
                        && let Some(last_seg) = w.bundle_id.rsplit('.').next()
                        && normalize_app_token(last_seg) == *norm_q
                    {
                        return true;
                    }
                    false
                });
                bid_ok && app_ok
            })
            .collect();
        select_best_window(candidates).ok_or_else(|| {
            format!("No matching visible desktop window (app={app:?}, bundle_id={bundle_id:?})")
        })
    }

    /// Launches or activates an application when `attach` finds no open window.
    /// Returns `Ok(true)` if an app was launched or activated and callers should retry `find_window`.
    fn launch_or_activate_app(
        &mut self,
        _app: Option<&str>,
        _bundle_id: Option<&str>,
    ) -> Result<bool, String> {
        Ok(false)
    }

    /// Waits briefly for an activated window to finish moving (e.g. macOS Space-switch slide
    /// animation) before reading its bounds or posting pointer events.
    fn wait_window_settled(&mut self, _pid: i32, _window_id: u32) {}

    fn is_secure_input_enabled(&self) -> bool;

    /// Best-effort diagnostic identifying which OS process currently holds Secure Event Input.
    fn secure_input_holder(&self) -> Option<String> {
        None
    }

    fn frontmost_bundle_id(&self) -> Option<String>;

    /// Breakthrough #1: Extract the full structured `MenuGraph` from `AXMenuBar`.
    fn extract_menu_graph(&mut self, pid: i32, bundle_id: &str) -> Result<MenuGraph, String>;

    /// Plane 0: Invoke a menu item directly via `AXPress` on its `ax_index_path` (0 focus, 0 mouse).
    fn invoke_menu_command(&mut self, pid: i32, ax_index_path: &[u16]) -> Result<(), String>;

    /// Scan AX nodes using batched `AXUIElementCopyMultipleAttributeValues` (bounded by node cap + timeout).
    /// Returns `(nodes, has_sheet)` in window-relative logical coordinates.
    fn scan_ax_nodes(
        &mut self,
        pid: i32,
        window_id: u32,
        window_bounds: ScreenRect,
        interactive_only: bool,
        timeout_ms: u64,
    ) -> Result<(Vec<SemanticNode>, bool), String>;

    /// Plane 1 Shadow-AX: Press an element by its `ax_selector` without raising the window or moving the cursor.
    /// Returns `Ok(true)` if handled in background, `Ok(false)` if caller should escalate to Plane 2/3.
    fn ax_press(&mut self, pid: i32, window_id: u32, ax_selector: &str) -> Result<bool, String>;

    /// Plane 1 Shadow-AX: Set a text/control value directly in background.
    fn ax_set_value(
        &mut self,
        pid: i32,
        window_id: u32,
        ax_selector: &str,
        value: &str,
    ) -> Result<bool, String>;

    /// Scroll a window or AX container.
    fn ax_scroll(
        &mut self,
        pid: i32,
        window_id: u32,
        window_bounds: ScreenRect,
        direction: PreviewScrollDirection,
        amount: i32,
        allow_foreground: bool,
    ) -> Result<DesktopExecutionPlane, String>;

    /// Capture the target window's RGBA8 framebuffer in place (`SCContentFilter(desktopIndependentWindow:)`).
    fn capture_window_rgba(&mut self, window_id: u32) -> Result<CapturedWindowFrame, String>;

    /// Breakthrough #2: Run Apple Vision OCR (`VNRecognizeTextRequest`) on ONLY the dirty crop rect.
    /// Returned `OcrTextSpan` rects are in window-relative logical coordinates `(0..logical_w, 0..logical_h)`.
    #[allow(clippy::too_many_arguments)]
    fn ocr_rgba_region(
        &mut self,
        rgba: &[u8],
        frame_w: u32,
        frame_h: u32,
        crop_rect_px: ScreenRect,
        logical_w: u32,
        logical_h: u32,
    ) -> Result<Vec<OcrTextSpan>, String>;

    /// Plane 2 (`CGEventPostToPid`) -> Plane 3 (`MicroLeaseTeleport` with 250ms idle guard).
    #[allow(clippy::too_many_arguments)]
    fn post_targeted_click(
        &mut self,
        pid: i32,
        window_bounds: ScreenRect,
        x: i32,
        y: i32,
        button: PreviewMouseButton,
        clicks: u32,
        allow_foreground: bool,
    ) -> Result<DesktopExecutionPlane, String>;

    fn post_targeted_key(
        &mut self,
        pid: i32,
        key: &str,
        allow_foreground: bool,
    ) -> Result<DesktopExecutionPlane, String>;

    fn post_targeted_text(
        &mut self,
        pid: i32,
        text: &str,
        allow_foreground: bool,
    ) -> Result<DesktopExecutionPlane, String>;

    #[allow(clippy::too_many_arguments)]
    fn post_drag(
        &mut self,
        pid: i32,
        window_bounds: ScreenRect,
        from_x: i32,
        from_y: i32,
        to_x: i32,
        to_y: i32,
        steps: u8,
        allow_foreground: bool,
    ) -> Result<DesktopExecutionPlane, String>;
}
