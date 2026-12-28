//! Safe Rust wrapper around the ARC-managed macOS Objective-C bridge (`bridge.m`).

#![cfg(target_os = "macos")]

use std::ffi::{CStr, CString, c_char, c_int, c_void};

use selt_computer::{MenuGraph, OcrTextSpan, ScreenRect, SemanticNode};
use selt_shared::desktop_use::{DesktopExecutionPlane, DesktopWindowInfo};
use selt_shared::web_preview::{PreviewMouseButton, PreviewScrollDirection};

unsafe extern "C" {
    fn selt_mac_free(ptr: *mut c_void);
    fn selt_mac_init_background_process();
    fn selt_mac_is_ax_trusted() -> c_int;
    fn selt_mac_is_secure_input_enabled() -> c_int;
    fn selt_mac_secure_input_holder() -> *mut c_char;
    fn selt_mac_launch_or_activate_app(app_name: *const c_char, bundle_id: *const c_char) -> c_int;
    fn selt_mac_wait_window_settled(pid: i32, window_id: u32);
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
    fn selt_mac_capture_window_rgba(
        window_id: u32,
        out_w: *mut u32,
        out_h: *mut u32,
        out_lx: *mut i32,
        out_ly: *mut i32,
        out_lw: *mut u32,
        out_lh: *mut u32,
        out_err: *mut *mut c_char,
    ) -> *mut u8;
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
    fn selt_mac_resolve_char_key(
        codepoint: u32,
        out_keycode: *mut u16,
        out_flags: *mut u64,
    ) -> c_int;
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

use crate::backend::{CapturedWindowFrame, DesktopBackend};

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
        -2 => Err(
            "Target pointer coordinate is outside all active displays (window may be off-screen or mid-Space-switch)"
                .into(),
        ),
        _ => Err("macOS CGEvent dispatch failed (check Accessibility permission)".into()),
    }
}

const FLAG_SHIFT: u64 = 0x0002_0000;
const FLAG_CTRL: u64 = 0x0004_0000;
const FLAG_ALT: u64 = 0x0008_0000;
const FLAG_CMD: u64 = 0x0010_0000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ParsedKeyTarget {
    /// Hardware virtual keycode identical across every macOS keyboard layout (Enter, Tab,
    /// Space, Escape, Backspace, Arrows, Home/End, PageUp/PageDown, F1..F12).
    VirtualKey(u16),
    /// Character key resolved dynamically against the active macOS keyboard layout via Carbon
    /// `TISCopyCurrentKeyboardLayoutInputSource` + `UCKeyTranslate` (works across all languages
    /// and layouts: US, Spanish ISO/LatAm, AZERTY, QWERTZ, Dvorak, Cyrillic, Arabic, Greek,
    /// Hebrew, CJK IME, etc.).
    Character(char),
}

/// Parses a human key chord (`"Enter"`, `"Escape"`, `"Cmd+S"`, `"Shift+Tab"`, `":"`, `"+"`,
/// `"Cmd++"`, `"D"`, `"ñ"`, `"я"`) into `(ParsedKeyTarget, CGEventFlags)`.
fn parse_macos_key_chord(spec: &str) -> Option<(ParsedKeyTarget, u64)> {
    let trimmed = if spec == " " { " " } else { spec.trim() };
    if trimmed.is_empty() {
        return None;
    }

    let mut flags = 0u64;
    let mut rest = trimmed;
    // Strip modifier prefixes separated by `+`, keeping literal `+` intact as the final key
    // (e.g. `"+"` or `"Cmd++"`).
    while let Some(pos) = rest.find('+') {
        let prefix = rest[..pos].trim();
        let next_flag = match prefix.to_ascii_lowercase().as_str() {
            "shift" => FLAG_SHIFT,
            "ctrl" | "control" => FLAG_CTRL,
            "alt" | "option" => FLAG_ALT,
            "cmd" | "command" | "meta" | "super" => FLAG_CMD,
            _ => break,
        };
        let tail = &rest[pos + 1..];
        if tail.is_empty() {
            break;
        }
        flags |= next_flag;
        rest = if tail == " " { " " } else { tail.trim() };
    }

    let lower = rest.to_ascii_lowercase();
    let target = match lower.as_str() {
        "enter" | "return" => ParsedKeyTarget::VirtualKey(36),
        "tab" => ParsedKeyTarget::VirtualKey(48),
        "space" | " " => ParsedKeyTarget::VirtualKey(49),
        "backspace" | "delete" => ParsedKeyTarget::VirtualKey(51),
        "escape" | "esc" => ParsedKeyTarget::VirtualKey(53),
        "forwarddelete" | "del" => ParsedKeyTarget::VirtualKey(117),
        "home" => ParsedKeyTarget::VirtualKey(115),
        "end" => ParsedKeyTarget::VirtualKey(119),
        "pageup" => ParsedKeyTarget::VirtualKey(116),
        "pagedown" => ParsedKeyTarget::VirtualKey(121),
        "left" | "arrowleft" => ParsedKeyTarget::VirtualKey(123),
        "right" | "arrowright" => ParsedKeyTarget::VirtualKey(124),
        "down" | "arrowdown" => ParsedKeyTarget::VirtualKey(125),
        "up" | "arrowup" => ParsedKeyTarget::VirtualKey(126),
        "f1" => ParsedKeyTarget::VirtualKey(122),
        "f2" => ParsedKeyTarget::VirtualKey(120),
        "f3" => ParsedKeyTarget::VirtualKey(99),
        "f4" => ParsedKeyTarget::VirtualKey(118),
        "f5" => ParsedKeyTarget::VirtualKey(96),
        "f6" => ParsedKeyTarget::VirtualKey(97),
        "f7" => ParsedKeyTarget::VirtualKey(98),
        "f8" => ParsedKeyTarget::VirtualKey(100),
        "f9" => ParsedKeyTarget::VirtualKey(101),
        "f10" => ParsedKeyTarget::VirtualKey(109),
        "f11" => ParsedKeyTarget::VirtualKey(103),
        "f12" => ParsedKeyTarget::VirtualKey(111),
        // Named punctuation/symbol aliases resolve through the active keyboard layout too.
        "equal" | "equals" => ParsedKeyTarget::Character('='),
        "minus" | "hyphen" => ParsedKeyTarget::Character('-'),
        "rightbracket" => ParsedKeyTarget::Character(']'),
        "leftbracket" => ParsedKeyTarget::Character('['),
        "quote" | "apostrophe" => ParsedKeyTarget::Character('\''),
        "semicolon" => ParsedKeyTarget::Character(';'),
        "backslash" => ParsedKeyTarget::Character('\\'),
        "comma" => ParsedKeyTarget::Character(','),
        "slash" => ParsedKeyTarget::Character('/'),
        "period" | "dot" => ParsedKeyTarget::Character('.'),
        "grave" | "backquote" => ParsedKeyTarget::Character('`'),
        "exclam" => ParsedKeyTarget::Character('!'),
        "at" => ParsedKeyTarget::Character('@'),
        "hash" => ParsedKeyTarget::Character('#'),
        "dollar" => ParsedKeyTarget::Character('$'),
        "caret" => ParsedKeyTarget::Character('^'),
        "percent" => ParsedKeyTarget::Character('%'),
        "plus" => ParsedKeyTarget::Character('+'),
        "leftparen" => ParsedKeyTarget::Character('('),
        "ampersand" => ParsedKeyTarget::Character('&'),
        "underscore" => ParsedKeyTarget::Character('_'),
        "asterisk" => ParsedKeyTarget::Character('*'),
        "rightparen" => ParsedKeyTarget::Character(')'),
        "rightbrace" => ParsedKeyTarget::Character('}'),
        "leftbrace" => ParsedKeyTarget::Character('{'),
        "doublequote" => ParsedKeyTarget::Character('"'),
        "colon" => ParsedKeyTarget::Character(':'),
        "pipe" => ParsedKeyTarget::Character('|'),
        "less" => ParsedKeyTarget::Character('<'),
        "question" => ParsedKeyTarget::Character('?'),
        "greater" => ParsedKeyTarget::Character('>'),
        "tilde" => ParsedKeyTarget::Character('~'),
        _ => {
            let mut chars = rest.chars();
            let ch = match (chars.next(), chars.next()) {
                (Some(c), None) if !c.is_control() && !c.is_whitespace() => c,
                _ => return None,
            };
            // In modifier chords (e.g. "Cmd+C", "Cmd+Shift+L", "Shift+Ñ"), normalize letters
            // to lowercase so the layout returns the base keycode and `flags` controls Shift.
            // For bare characters (e.g. "D", "Ñ", "Я"), preserve exact case so UCKeyTranslate
            // resolves the shifted key cleanly on the active layout.
            let resolved = if flags != 0 && ch.is_uppercase() {
                let mut lo = ch.to_lowercase();
                match (lo.next(), lo.next()) {
                    (Some(lc), None) => lc,
                    _ => ch,
                }
            } else {
                ch
            };
            ParsedKeyTarget::Character(resolved)
        }
    };
    Some((target, flags))
}

pub struct MacosDesktopBackend;

impl MacosDesktopBackend {
    pub fn new() -> Self {
        // SAFETY: Configures AppKit activation policy as Prohibited before any AppKit/SCK call
        // so macOS never shows a duplicate Selt Dock icon for this sidecar process.
        unsafe { selt_mac_init_background_process() };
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

    fn launch_or_activate_app(
        &mut self,
        app: Option<&str>,
        bundle_id: Option<&str>,
    ) -> Result<bool, String> {
        let c_app = app
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(CString::new)
            .transpose()
            .map_err(|_| "Invalid app name".to_string())?;
        let c_bid = bundle_id
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(CString::new)
            .transpose()
            .map_err(|_| "Invalid bundle_id".to_string())?;
        let app_ptr = c_app.as_ref().map_or(std::ptr::null(), |s| s.as_ptr());
        let bid_ptr = c_bid.as_ref().map_or(std::ptr::null(), |s| s.as_ptr());
        Ok(unsafe { selt_mac_launch_or_activate_app(app_ptr, bid_ptr) != 0 })
    }

    fn wait_window_settled(&mut self, pid: i32, window_id: u32) {
        unsafe { selt_mac_wait_window_settled(pid, window_id) };
    }

    fn is_secure_input_enabled(&self) -> bool {
        unsafe { selt_mac_is_secure_input_enabled() != 0 }
    }

    fn secure_input_holder(&self) -> Option<String> {
        take_c_string(unsafe { selt_mac_secure_input_holder() })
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
        let nodes: Vec<SemanticNode> = match val.get("nodes") {
            Some(v) => serde_json::from_value(v.clone())
                .map_err(|e| format!("Invalid AX nodes JSON: {e}"))?,
            None => Vec::new(),
        };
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

    fn capture_window_rgba(&mut self, window_id: u32) -> Result<CapturedWindowFrame, String> {
        let mut w = 0u32;
        let mut h = 0u32;
        let mut lx = 0i32;
        let mut ly = 0i32;
        let mut lw = 0u32;
        let mut lh = 0u32;
        let mut err_ptr: *mut c_char = std::ptr::null_mut();
        let ptr = unsafe {
            selt_mac_capture_window_rgba(
                window_id,
                &mut w,
                &mut h,
                &mut lx,
                &mut ly,
                &mut lw,
                &mut lh,
                &mut err_ptr,
            )
        };
        let err_detail = take_c_string(err_ptr);
        if ptr.is_null() || w == 0 || h == 0 {
            let msg = match err_detail {
                Some(detail) if !detail.trim().is_empty() => format!(
                    "ScreenCaptureKit capture failed: {detail} (verify Screen Recording permission for Selt if persistent)"
                ),
                _ => "ScreenCaptureKit capture failed (check Screen Recording permission for Selt)"
                    .into(),
            };
            return Err(msg);
        }
        let byte_len = (w as usize).saturating_mul(h as usize).saturating_mul(4);
        // SAFETY: `ptr` was allocated with `calloc(1, w * h * 4)` in `bridge.m`.
        let rgba = unsafe { std::slice::from_raw_parts(ptr, byte_len).to_vec() };
        unsafe { selt_mac_free(ptr.cast()) };
        let logical_bounds = if lw > 0 && lh > 0 {
            Some(ScreenRect::new(lx, ly, lw, lh))
        } else {
            None
        };
        Ok(CapturedWindowFrame {
            width: w,
            height: h,
            rgba,
            logical_bounds,
        })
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
        let (target, flags) = parse_macos_key_chord(key)
            .ok_or_else(|| format!("Unsupported or blocked macOS key spec: {key}"))?;
        let (kc, final_flags) = match target {
            ParsedKeyTarget::VirtualKey(kc) => (kc, flags),
            ParsedKeyTarget::Character(ch) => {
                let mut kc = 0u16;
                let mut layout_flags = 0u64;
                // SAFETY: `selt_mac_resolve_char_key` writes valid `u16`/`u64` on success using
                // the active macOS keyboard layout (with ASCII-capable fallback for non-Latin/IME).
                let ok = unsafe {
                    selt_mac_resolve_char_key(u32::from(ch), &mut kc, &mut layout_flags) != 0
                };
                if ok {
                    (kc, flags | layout_flags)
                } else if (flags & (FLAG_CMD | FLAG_CTRL | FLAG_ALT)) == 0 {
                    // Dead-key or IME-only characters (e.g. accented vowels, CJK, emoji) that do
                    // not map to a single non-dead physical key fall back cleanly to Unicode text.
                    let mut buf = [0u8; 4];
                    let s = ch.encode_utf8(&mut buf);
                    return self.post_targeted_text(pid, s, allow_foreground);
                } else {
                    return Err(format!(
                        "Cannot resolve active macOS keyboard layout keycode for '{key}'"
                    ));
                }
            }
        };
        let code =
            unsafe { selt_mac_post_key(pid, kc, final_flags, c_int::from(allow_foreground)) };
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

#[cfg(test)]
mod tests {
    use super::{FLAG_CMD, FLAG_SHIFT, ParsedKeyTarget, parse_macos_key_chord};

    #[test]
    fn parses_punctuation_symbols_unicode_and_chords() {
        use ParsedKeyTarget::{Character as Ch, VirtualKey as Vk};

        assert_eq!(parse_macos_key_chord("Cmd+L"), Some((Ch('l'), FLAG_CMD)));
        assert_eq!(parse_macos_key_chord("Cmd+C"), Some((Ch('c'), FLAG_CMD)));
        assert_eq!(parse_macos_key_chord("D"), Some((Ch('D'), 0)));
        assert_eq!(parse_macos_key_chord("d"), Some((Ch('d'), 0)));
        assert_eq!(
            parse_macos_key_chord("Shift+D"),
            Some((Ch('d'), FLAG_SHIFT))
        );
        assert_eq!(parse_macos_key_chord("."), Some((Ch('.'), 0)));
        assert_eq!(parse_macos_key_chord("period"), Some((Ch('.'), 0)));
        assert_eq!(parse_macos_key_chord(":"), Some((Ch(':'), 0)));
        assert_eq!(parse_macos_key_chord("colon"), Some((Ch(':'), 0)));
        assert_eq!(parse_macos_key_chord("/"), Some((Ch('/'), 0)));
        assert_eq!(parse_macos_key_chord("-"), Some((Ch('-'), 0)));
        assert_eq!(parse_macos_key_chord("_"), Some((Ch('_'), 0)));
        assert_eq!(parse_macos_key_chord("+"), Some((Ch('+'), 0)));
        assert_eq!(parse_macos_key_chord("plus"), Some((Ch('+'), 0)));
        assert_eq!(parse_macos_key_chord("Cmd++"), Some((Ch('+'), FLAG_CMD)));
        assert_eq!(
            parse_macos_key_chord("Cmd+Shift+."),
            Some((Ch('.'), FLAG_CMD | FLAG_SHIFT))
        );
        // Non-ASCII international characters across scripts parse cleanly for active-layout /
        // Unicode dispatch.
        assert_eq!(parse_macos_key_chord("ñ"), Some((Ch('ñ'), 0)));
        assert_eq!(parse_macos_key_chord("Ñ"), Some((Ch('Ñ'), 0)));
        assert_eq!(
            parse_macos_key_chord("Shift+Ñ"),
            Some((Ch('ñ'), FLAG_SHIFT))
        );
        assert_eq!(parse_macos_key_chord("я"), Some((Ch('я'), 0)));
        assert_eq!(parse_macos_key_chord("Ω"), Some((Ch('Ω'), 0)));
        assert_eq!(parse_macos_key_chord("ع"), Some((Ch('ع'), 0)));
        assert_eq!(parse_macos_key_chord("日"), Some((Ch('日'), 0)));
        // Fixed layout-independent virtual keys.
        assert_eq!(parse_macos_key_chord("F5"), Some((Vk(96), 0)));
        assert_eq!(parse_macos_key_chord("Home"), Some((Vk(115), 0)));
        assert_eq!(parse_macos_key_chord(" "), Some((Vk(49), 0)));
        assert_eq!(parse_macos_key_chord("Enter"), Some((Vk(36), 0)));
        assert_eq!(parse_macos_key_chord(""), None);
        assert_eq!(parse_macos_key_chord("shift"), None);
    }
}
