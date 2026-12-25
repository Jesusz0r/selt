//! Safe Rust wrapper around the ARC-managed macOS Objective-C bridge (`bridge.m`).

#![cfg(target_os = "macos")]

use std::ffi::{CStr, CString, c_char, c_int, c_void};

use selt_computer::{MenuGraph, OcrTextSpan, ScreenRect, SemanticNode};
use selt_shared::desktop_use::{DesktopExecutionPlane, DesktopWindowInfo};
use selt_shared::web_preview::{PreviewMouseButton, PreviewScrollDirection};

unsafe extern "C" {
    fn selt_mac_free(ptr: *mut c_void);
    fn selt_mac_is_ax_trusted() -> c_int;
    fn selt_mac_is_secure_input_enabled() -> c_int;
    fn selt_mac_frontmost_bundle_id() -> *mut c_char;
    fn selt_mac_list_windows_json() -> *mut c_char;
    fn selt_mac_extract_menu_graph_json(pid: i32, bundle_id: *const c_char) -> *mut c_char;
    fn selt_mac_invoke_menu_command(pid: i32, indices: *const u16, len: usize) -> c_int;
    fn selt_mac_scan_ax_nodes_json(
        pid: i32,
        window_id: u32,
        win_x: i32,
        win_y: i32,
        win_w: u32,
        win_h: u32,
        interactive_only: c_int,
        timeout_ms: u64,
    ) -> *mut c_char;
    fn selt_mac_ax_press(pid: i32, ax_selector: *const c_char) -> c_int;
    fn selt_mac_ax_set_value(pid: i32, ax_selector: *const c_char, value: *const c_char) -> c_int;
    fn selt_mac_capture_window_rgba(window_id: u32, out_w: *mut u32, out_h: *mut u32) -> *mut u8;
    fn selt_mac_ocr_rgba_region_json(
        rgba: *const u8,
        frame_w: u32,
        frame_h: u32,
        cx: i32,
        cy: i32,
        cw: u32,
        ch: u32,
        logical_w: u32,
        logical_h: u32,
    ) -> *mut c_char;
    fn selt_mac_post_click(
        pid: i32,
        screen_x: i32,
        screen_y: i32,
        button: c_int,
        clicks: u32,
        allow_foreground: c_int,
    ) -> c_int;
    fn selt_mac_post_text(pid: i32, utf8_text: *const c_char, allow_foreground: c_int) -> c_int;
    fn selt_mac_post_key(pid: i32, keycode: u16, flags: u64, allow_foreground: c_int) -> c_int;
    fn selt_mac_post_scroll(
        pid: i32,
        screen_x: i32,
        screen_y: i32,
        dx: i32,
        dy: i32,
        allow_foreground: c_int,
    ) -> c_int;
    fn selt_mac_post_drag(
        pid: i32,
        from_x: i32,
        from_y: i32,
        to_x: i32,
        to_y: i32,
        steps: u8,
        allow_foreground: c_int,
    ) -> c_int;
}

use crate::backend::DesktopBackend;

fn take_c_string(ptr: *mut c_char) -> Option<String> {
    if ptr.is_null() {
        return None;
    }
    // SAFETY: `ptr` was allocated by `malloc`/`strdup` in `bridge.m` and is NUL-terminated.
    let s = unsafe { CStr::from_ptr(ptr).to_string_lossy().into_owned() };
    unsafe { selt_mac_free(ptr.cast()) };
    Some(s)
}

fn plane_from_code(code: c_int) -> Result<DesktopExecutionPlane, String> {
    match code {
        2 => Ok(DesktopExecutionPlane::TargetedPid),
        3 => Ok(DesktopExecutionPlane::MicroLeaseTeleport),
        _ => Err("macOS CGEvent dispatch failed (check Accessibility permission)".into()),
    }
}

/// Parses a human key chord (`"Enter"`, `"Escape"`, `"Cmd+S"`, `"Shift+Tab"`) into macOS `(keycode, CGEventFlags)`.
fn parse_macos_key_chord(spec: &str) -> Option<(u16, u64)> {
    const FLAG_SHIFT: u64 = 0x0002_0000;
    const FLAG_CTRL: u64 = 0x0004_0000;
    const FLAG_ALT: u64 = 0x0008_0000;
    const FLAG_CMD: u64 = 0x0010_0000;

    let mut flags = 0u64;
    let mut main_key = "";
    for raw in spec.split('+') {
        let part = raw.trim();
        match part.to_ascii_lowercase().as_str() {
            "shift" => flags |= FLAG_SHIFT,
            "ctrl" | "control" => flags |= FLAG_CTRL,
            "alt" | "option" => flags |= FLAG_ALT,
            "cmd" | "command" | "meta" | "super" => flags |= FLAG_CMD,
            _ => main_key = part,
        }
    }
    let keycode = match main_key.to_ascii_lowercase().as_str() {
        "enter" | "return" => 36,
        "tab" => 48,
        "space" => 49,
        "backspace" | "delete" => 51,
        "escape" | "esc" => 53,
        "left" | "arrowleft" => 123,
        "right" | "arrowright" => 124,
        "down" | "arrowdown" => 125,
        "up" | "arrowup" => 126,
        "a" => 0,
        "s" => 1,
        "d" => 2,
        "f" => 3,
        "h" => 4,
        "g" => 5,
        "z" => 6,
        "x" => 7,
        "c" => 8,
        "v" => 9,
        "b" => 11,
        "q" => 12,
        "w" => 13,
        "e" => 14,
        "r" => 15,
        "y" => 16,
        "t" => 17,
        "1" => 18,
        "2" => 19,
        "3" => 20,
        "4" => 21,
        "6" => 22,
        "5" => 23,
        "9" => 25,
        "7" => 26,
        "8" => 28,
        "0" => 29,
        "o" => 31,
        "u" => 32,
        "i" => 34,
        "p" => 35,
        "l" => 37,
        "j" => 38,
        "k" => 40,
        "n" => 45,
        "m" => 46,
        _ => return None,
    };
    Some((keycode, flags))
}

pub struct MacosDesktopBackend;

impl MacosDesktopBackend {
    pub fn new() -> Self {
        Self
    }

    fn require_ax_trusted(&self) -> Result<(), String> {
        // SAFETY: pure C call to `AXIsProcessTrusted()`.
        if unsafe { selt_mac_is_ax_trusted() } == 0 {
            return Err(
                "macOS Accessibility permission not granted (enable Selt in System Settings -> Privacy & Security -> Accessibility)"
                    .into(),
            );
        }
        Ok(())
    }

    /// Blocks Plane-3 global HID events whenever a denylisted app (password manager,
    /// SecurityAgent, CoreAuthUI, Keychain Access) currently owns foreground focus.
    fn ensure_foreground_allowed(&self, allow_foreground: bool) -> Result<(), String> {
        if allow_foreground && let Some(front) = self.frontmost_bundle_id() {
            selt_shared::desktop_use::check_desktop_app_allowed(&front, "")?;
        }
        Ok(())
    }
}

impl DesktopBackend for MacosDesktopBackend {
    fn backend_name(&self) -> &'static str {
        "macos-native"
    }

    fn list_windows(&mut self) -> Result<Vec<DesktopWindowInfo>, String> {
        let json = take_c_string(unsafe { selt_mac_list_windows_json() })
            .ok_or_else(|| "Failed to query macOS window list".to_string())?;
        serde_json::from_str(&json).map_err(|e| format!("Invalid window list JSON: {e}"))
    }

    fn is_secure_input_enabled(&self) -> bool {
        unsafe { selt_mac_is_secure_input_enabled() != 0 }
    }

    fn frontmost_bundle_id(&self) -> Option<String> {
        take_c_string(unsafe { selt_mac_frontmost_bundle_id() })
    }

    fn extract_menu_graph(&mut self, pid: i32, bundle_id: &str) -> Result<MenuGraph, String> {
        self.require_ax_trusted()?;
        let c_bid = CString::new(bundle_id).map_err(|_| "Invalid bundle_id".to_string())?;
        let json = take_c_string(unsafe { selt_mac_extract_menu_graph_json(pid, c_bid.as_ptr()) })
            .ok_or_else(|| "Failed to extract AXMenuBar".to_string())?;
        serde_json::from_str(&json).map_err(|e| format!("Invalid MenuGraph JSON: {e}"))
    }

    fn invoke_menu_command(&mut self, pid: i32, ax_index_path: &[u16]) -> Result<(), String> {
        self.require_ax_trusted()?;
        if ax_index_path.is_empty() {
            return Err("Empty menu ax_index_path".into());
        }
        let ok = unsafe {
            selt_mac_invoke_menu_command(pid, ax_index_path.as_ptr(), ax_index_path.len())
        };
        if ok != 0 {
            Ok(())
        } else {
            Err("AXPress on menu item failed".into())
        }
    }

    fn scan_ax_nodes(
        &mut self,
        pid: i32,
        window_id: u32,
        window_bounds: ScreenRect,
        interactive_only: bool,
        timeout_ms: u64,
    ) -> Result<(Vec<SemanticNode>, bool), String> {
        self.require_ax_trusted()?;
        let json = take_c_string(unsafe {
            selt_mac_scan_ax_nodes_json(
                pid,
                window_id,
                window_bounds.x,
                window_bounds.y,
                window_bounds.width,
                window_bounds.height,
                c_int::from(interactive_only),
                timeout_ms,
            )
        })
        .ok_or_else(|| "AX scan failed".to_string())?;
        let val: serde_json::Value =
            serde_json::from_str(&json).map_err(|e| format!("Invalid AX JSON: {e}"))?;
        let has_sheet = val
            .get("hasSheet")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        let nodes: Vec<SemanticNode> = val
            .get("nodes")
            .cloned()
            .and_then(|v| serde_json::from_value(v).ok())
            .unwrap_or_default();
        Ok((nodes, has_sheet))
    }

    fn ax_press(&mut self, pid: i32, _window_id: u32, ax_selector: &str) -> Result<bool, String> {
        self.require_ax_trusted()?;
        let c_sel = CString::new(ax_selector).map_err(|_| "Invalid ax_selector".to_string())?;
        Ok(unsafe { selt_mac_ax_press(pid, c_sel.as_ptr()) != 0 })
    }

    fn ax_set_value(
        &mut self,
        pid: i32,
        _window_id: u32,
        ax_selector: &str,
        value: &str,
    ) -> Result<bool, String> {
        self.require_ax_trusted()?;
        let c_sel = CString::new(ax_selector).map_err(|_| "Invalid ax_selector".to_string())?;
        let c_val = CString::new(value).map_err(|_| "Value contains NUL".to_string())?;
        Ok(unsafe { selt_mac_ax_set_value(pid, c_sel.as_ptr(), c_val.as_ptr()) != 0 })
    }

    fn ax_scroll(
        &mut self,
        pid: i32,
        _window_id: u32,
        window_bounds: ScreenRect,
        direction: PreviewScrollDirection,
        amount: i32,
        allow_foreground: bool,
    ) -> Result<DesktopExecutionPlane, String> {
        self.require_ax_trusted()?;
        self.ensure_foreground_allowed(allow_foreground)?;
        let (dx, dy) = match direction {
            PreviewScrollDirection::Down => (0, -amount.abs()),
            PreviewScrollDirection::Up => (0, amount.abs()),
            PreviewScrollDirection::Right => (-amount.abs(), 0),
            PreviewScrollDirection::Left => (amount.abs(), 0),
            PreviewScrollDirection::Top => (0, 2000),
            PreviewScrollDirection::Bottom => (0, -2000),
        };
        let (cx, cy) = window_bounds.center();
        let code =
            unsafe { selt_mac_post_scroll(pid, cx, cy, dx, dy, c_int::from(allow_foreground)) };
        plane_from_code(code)
    }

    fn capture_window_rgba(&mut self, window_id: u32) -> Result<(u32, u32, Vec<u8>), String> {
        let mut w = 0u32;
        let mut h = 0u32;
        let ptr = unsafe { selt_mac_capture_window_rgba(window_id, &mut w, &mut h) };
        if ptr.is_null() || w == 0 || h == 0 {
            return Err(
                "ScreenCaptureKit capture failed (check Screen Recording permission for Selt)"
                    .into(),
            );
        }
        let byte_len = (w as usize).saturating_mul(h as usize).saturating_mul(4);
        // SAFETY: `ptr` was allocated with `calloc(1, w * h * 4)` in `bridge.m`.
        let rgba = unsafe { std::slice::from_raw_parts(ptr, byte_len).to_vec() };
        unsafe { selt_mac_free(ptr.cast()) };
        Ok((w, h, rgba))
    }

    fn ocr_rgba_region(
        &mut self,
        rgba: &[u8],
        frame_w: u32,
        frame_h: u32,
        crop_rect_px: ScreenRect,
        logical_w: u32,
        logical_h: u32,
    ) -> Result<Vec<OcrTextSpan>, String> {
        let expected = (frame_w as usize)
            .saturating_mul(frame_h as usize)
            .saturating_mul(4);
        if rgba.len() < expected || crop_rect_px.is_empty() {
            return Ok(Vec::new());
        }
        let json = take_c_string(unsafe {
            selt_mac_ocr_rgba_region_json(
                rgba.as_ptr(),
                frame_w,
                frame_h,
                crop_rect_px.x,
                crop_rect_px.y,
                crop_rect_px.width,
                crop_rect_px.height,
                logical_w,
                logical_h,
            )
        })
        .ok_or_else(|| "Apple Vision OCR failed".to_string())?;
        serde_json::from_str(&json).map_err(|e| format!("Invalid Vision OCR JSON: {e}"))
    }

    fn post_targeted_click(
        &mut self,
        pid: i32,
        window_bounds: ScreenRect,
        x: i32,
        y: i32,
        button: PreviewMouseButton,
        clicks: u32,
        allow_foreground: bool,
    ) -> Result<DesktopExecutionPlane, String> {
        self.require_ax_trusted()?;
        self.ensure_foreground_allowed(allow_foreground)?;
        let btn_code = match button {
            PreviewMouseButton::Left => 0,
            PreviewMouseButton::Middle => 1,
            PreviewMouseButton::Right => 2,
        };
        let sx = window_bounds.x.saturating_add(x);
        let sy = window_bounds.y.saturating_add(y);
        let code = unsafe {
            selt_mac_post_click(
                pid,
                sx,
                sy,
                btn_code,
                clicks.clamp(1, 3),
                c_int::from(allow_foreground),
            )
        };
        plane_from_code(code)
    }

    fn post_targeted_key(
        &mut self,
        pid: i32,
        key: &str,
        allow_foreground: bool,
    ) -> Result<DesktopExecutionPlane, String> {
        self.require_ax_trusted()?;
        self.ensure_foreground_allowed(allow_foreground)?;
        let (kc, flags) = parse_macos_key_chord(key)
            .ok_or_else(|| format!("Unsupported or blocked macOS key spec: {key}"))?;
        let code = unsafe { selt_mac_post_key(pid, kc, flags, c_int::from(allow_foreground)) };
        plane_from_code(code)
    }

    fn post_targeted_text(
        &mut self,
        pid: i32,
        text: &str,
        allow_foreground: bool,
    ) -> Result<DesktopExecutionPlane, String> {
        self.require_ax_trusted()?;
        self.ensure_foreground_allowed(allow_foreground)?;
        let c_txt = CString::new(text).map_err(|_| "Text contains NUL".to_string())?;
        let code =
            unsafe { selt_mac_post_text(pid, c_txt.as_ptr(), c_int::from(allow_foreground)) };
        plane_from_code(code)
    }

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
    ) -> Result<DesktopExecutionPlane, String> {
        self.require_ax_trusted()?;
        self.ensure_foreground_allowed(allow_foreground)?;
        let code = unsafe {
            selt_mac_post_drag(
                pid,
                window_bounds.x.saturating_add(from_x),
                window_bounds.y.saturating_add(from_y),
                window_bounds.x.saturating_add(to_x),
                window_bounds.y.saturating_add(to_y),
                steps,
                c_int::from(allow_foreground),
            )
        };
        plane_from_code(code)
    }
}
