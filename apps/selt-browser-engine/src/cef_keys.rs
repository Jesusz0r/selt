//! Keyboard and modifier translation helpers for the CEF backend.

#![cfg(feature = "cef")]

use selt_shared::web_preview::{
    PREVIEW_MOD_ALT, PREVIEW_MOD_CTRL, PREVIEW_MOD_META, PREVIEW_MOD_SHIFT, is_preview_paste_chord,
};

pub(crate) const EVENTFLAG_SHIFT_DOWN: u32 = 1 << 1;
pub(crate) const EVENTFLAG_CONTROL_DOWN: u32 = 1 << 2;
pub(crate) const EVENTFLAG_ALT_DOWN: u32 = 1 << 3;
pub(crate) const EVENTFLAG_LEFT_MOUSE_BUTTON: u32 = 1 << 4;
pub(crate) const EVENTFLAG_MIDDLE_MOUSE_BUTTON: u32 = 1 << 5;
pub(crate) const EVENTFLAG_RIGHT_MOUSE_BUTTON: u32 = 1 << 6;
pub(crate) const EVENTFLAG_COMMAND_DOWN: u32 = 1 << 7;
pub(crate) const EVENTFLAG_IS_KEY_PAD: u32 = 1 << 9;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct CefKeySpec {
    pub windows_key_code: i32,
    pub native_key_code: i32,
    pub character: u16,
    pub unmodified_character: u16,
    pub modifiers: u32,
    pub is_char_input: bool,
}

pub(crate) fn cef_modifiers_from_preview(mods: u32) -> u32 {
    let mut out = 0u32;
    if (mods & PREVIEW_MOD_SHIFT) != 0 {
        out |= EVENTFLAG_SHIFT_DOWN;
    }
    if (mods & PREVIEW_MOD_CTRL) != 0 {
        out |= EVENTFLAG_CONTROL_DOWN;
    }
    if (mods & PREVIEW_MOD_ALT) != 0 {
        out |= EVENTFLAG_ALT_DOWN;
    }
    if (mods & PREVIEW_MOD_META) != 0 {
        out |= EVENTFLAG_COMMAND_DOWN;
    }
    out
}

fn oem_vk_for_ascii(c: char) -> Option<i32> {
    match c {
        ';' | ':' => Some(0xBA),
        '=' | '+' => Some(0xBB),
        ',' | '<' => Some(0xBC),
        '-' | '_' => Some(0xBD),
        '.' | '>' => Some(0xBE),
        '/' | '?' => Some(0xBF),
        '`' | '~' => Some(0xC0),
        '[' | '{' => Some(0xDB),
        '\\' | '|' => Some(0xDC),
        ']' | '}' => Some(0xDD),
        '\'' | '"' => Some(0xDE),
        _ => None,
    }
}

fn shifted_ascii(c: char) -> Option<char> {
    match c {
        'a'..='z' => Some(c.to_ascii_uppercase()),
        '1' => Some('!'),
        '2' => Some('@'),
        '3' => Some('#'),
        '4' => Some('$'),
        '5' => Some('%'),
        '6' => Some('^'),
        '7' => Some('&'),
        '8' => Some('*'),
        '9' => Some('('),
        '0' => Some(')'),
        '-' => Some('_'),
        '=' => Some('+'),
        '[' => Some('{'),
        ']' => Some('}'),
        '\\' => Some('|'),
        ';' => Some(':'),
        '\'' => Some('"'),
        ',' => Some('<'),
        '.' => Some('>'),
        '/' => Some('?'),
        '`' => Some('~'),
        _ => None,
    }
}

fn unshifted_ascii(c: char) -> Option<char> {
    match c {
        'A'..='Z' => Some(c.to_ascii_lowercase()),
        '!' => Some('1'),
        '@' => Some('2'),
        '#' => Some('3'),
        '$' => Some('4'),
        '%' => Some('5'),
        '^' => Some('6'),
        '&' => Some('7'),
        '*' => Some('8'),
        '(' => Some('9'),
        ')' => Some('0'),
        '_' => Some('-'),
        '+' => Some('='),
        '{' => Some('['),
        '}' => Some(']'),
        '|' => Some('\\'),
        ':' => Some(';'),
        '"' => Some('\''),
        '<' => Some(','),
        '>' => Some('.'),
        '?' => Some('/'),
        '~' => Some('`'),
        _ => None,
    }
}

#[cfg(target_os = "macos")]
fn mac_native_key_code_for_ascii(c: char) -> i32 {
    match c.to_ascii_lowercase() {
        'a' => 0x00,
        's' => 0x01,
        'd' => 0x02,
        'f' => 0x03,
        'h' => 0x04,
        'g' => 0x05,
        'z' => 0x06,
        'x' => 0x07,
        'c' => 0x08,
        'v' => 0x09,
        'b' => 0x0B,
        'q' => 0x0C,
        'w' => 0x0D,
        'e' => 0x0E,
        'r' => 0x0F,
        'y' => 0x10,
        't' => 0x11,
        '1' | '!' => 0x12,
        '2' | '@' => 0x13,
        '3' | '#' => 0x14,
        '4' | '$' => 0x15,
        '6' | '^' => 0x16,
        '5' | '%' => 0x17,
        '=' | '+' => 0x18,
        '9' | '(' => 0x19,
        '7' | '&' => 0x1A,
        '-' | '_' => 0x1B,
        '8' | '*' => 0x1C,
        '0' | ')' => 0x1D,
        ']' | '}' => 0x1E,
        'o' => 0x1F,
        'u' => 0x20,
        '[' | '{' => 0x21,
        'i' => 0x22,
        'p' => 0x23,
        'l' => 0x25,
        'j' => 0x26,
        '\'' | '"' => 0x27,
        'k' => 0x28,
        ';' | ':' => 0x29,
        '\\' | '|' => 0x2A,
        ',' | '<' => 0x2B,
        '/' | '?' => 0x2C,
        'n' => 0x2D,
        'm' => 0x2E,
        '.' | '>' => 0x2F,
        '`' | '~' => 0x32,
        _ => 0xFF,
    }
}

pub(crate) fn is_paste_chord_modifiers(vk: i32, modifiers: u32) -> bool {
    let has_ctrl_or_cmd = (modifiers & (EVENTFLAG_CONTROL_DOWN | EVENTFLAG_COMMAND_DOWN)) != 0;
    let has_shift = (modifiers & EVENTFLAG_SHIFT_DOWN) != 0;
    (vk == b'V' as i32 && has_ctrl_or_cmd) || (vk == 0x2D && has_shift)
}

pub(crate) fn parse_key_spec(key: &str) -> Option<CefKeySpec> {
    if is_preview_paste_chord(key) {
        return None;
    }
    let (mod_parts, main): (Vec<&str>, &str) = if key == " " || key == "+" {
        (Vec::new(), key)
    } else if let Some(prefix) = key.strip_suffix('+') {
        let before_sep = prefix.strip_suffix('+')?;
        let mods: Vec<&str> = before_sep.split('+').map(str::trim).collect();
        if mods.is_empty() || mods.iter().any(|p| p.is_empty()) {
            return None;
        }
        (mods, "+")
    } else {
        let mut raw_parts: Vec<&str> = key.split('+').collect();
        let raw_main = raw_parts.pop()?;
        let main = if raw_main == " " {
            " "
        } else {
            let trimmed = raw_main.trim();
            if trimmed.is_empty() {
                return None;
            }
            trimmed
        };
        let mods: Vec<&str> = raw_parts.into_iter().map(str::trim).collect();
        if mods.iter().any(|p| p.is_empty()) {
            return None;
        }
        (mods, main)
    };
    let mut modifiers = 0u32;
    for part in mod_parts {
        match part.to_ascii_lowercase().as_str() {
            "shift" => modifiers |= EVENTFLAG_SHIFT_DOWN,
            "ctrl" | "control" => modifiers |= EVENTFLAG_CONTROL_DOWN,
            "alt" | "option" => modifiers |= EVENTFLAG_ALT_DOWN,
            "meta" | "cmd" | "command" | "super" => modifiers |= EVENTFLAG_COMMAND_DOWN,
            _ => return None,
        }
    }
    let has_shortcut_mod = (modifiers & (EVENTFLAG_CONTROL_DOWN | EVENTFLAG_COMMAND_DOWN)) != 0;
    let lower = main.to_ascii_lowercase();

    let (vk, mac_nk, ch, unmod_ch, is_char) = match lower.as_str() {
        "enter" | "return" => (0x0D, 0x24, b'\r' as u16, b'\r' as u16, !has_shortcut_mod),
        "tab" => (0x09, 0x30, b'\t' as u16, b'\t' as u16, false),
        "backspace" => {
            #[cfg(target_os = "macos")]
            let ch = 0x007F_u16;
            #[cfg(not(target_os = "macos"))]
            let ch = 0x0008_u16;
            (0x08, 0x33, ch, ch, false)
        }
        "escape" | "esc" => (0x1B, 0x35, 0x001B, 0x001B, false),
        "space" | " " => (0x20, 0x31, b' ' as u16, b' ' as u16, !has_shortcut_mod),
        "plus" => {
            modifiers |= EVENTFLAG_SHIFT_DOWN;
            (0xBB, 0x18, b'+' as u16, b'=' as u16, !has_shortcut_mod)
        }
        "insert" | "ins" => {
            #[cfg(target_os = "macos")]
            let ch = 0xF746_u16;
            #[cfg(not(target_os = "macos"))]
            let ch = 0x0000_u16;
            (0x2D, 0x72, ch, ch, false)
        }
        "delete" | "del" => {
            #[cfg(target_os = "macos")]
            let ch = 0xF728_u16;
            #[cfg(not(target_os = "macos"))]
            let ch = 0x0000_u16;
            (0x2E, 0x75, ch, ch, false)
        }
        "home" => {
            #[cfg(target_os = "macos")]
            let ch = 0xF729_u16;
            #[cfg(not(target_os = "macos"))]
            let ch = 0x0000_u16;
            (0x24, 0x73, ch, ch, false)
        }
        "end" => {
            #[cfg(target_os = "macos")]
            let ch = 0xF72B_u16;
            #[cfg(not(target_os = "macos"))]
            let ch = 0x0000_u16;
            (0x23, 0x77, ch, ch, false)
        }
        "pageup" => {
            #[cfg(target_os = "macos")]
            let ch = 0xF72C_u16;
            #[cfg(not(target_os = "macos"))]
            let ch = 0x0000_u16;
            (0x21, 0x74, ch, ch, false)
        }
        "pagedown" => {
            #[cfg(target_os = "macos")]
            let ch = 0xF72D_u16;
            #[cfg(not(target_os = "macos"))]
            let ch = 0x0000_u16;
            (0x22, 0x79, ch, ch, false)
        }
        "arrowleft" | "left" => {
            #[cfg(target_os = "macos")]
            let ch = 0xF702_u16;
            #[cfg(not(target_os = "macos"))]
            let ch = 0x0000_u16;
            (0x25, 0x7B, ch, ch, false)
        }
        "arrowup" | "up" => {
            #[cfg(target_os = "macos")]
            let ch = 0xF700_u16;
            #[cfg(not(target_os = "macos"))]
            let ch = 0x0000_u16;
            (0x26, 0x7E, ch, ch, false)
        }
        "arrowright" | "right" => {
            #[cfg(target_os = "macos")]
            let ch = 0xF703_u16;
            #[cfg(not(target_os = "macos"))]
            let ch = 0x0000_u16;
            (0x27, 0x7C, ch, ch, false)
        }
        "arrowdown" | "down" => {
            #[cfg(target_os = "macos")]
            let ch = 0xF701_u16;
            #[cfg(not(target_os = "macos"))]
            let ch = 0x0000_u16;
            (0x28, 0x7D, ch, ch, false)
        }
        "f1" | "f2" | "f3" | "f4" | "f5" | "f6" | "f7" | "f8" | "f9" | "f10" | "f11" | "f12" => {
            let n: usize = lower[1..].parse().ok()?;
            let idx = n - 1;
            const MAC_FN_NK: [i32; 12] = [
                0x7A, 0x78, 0x63, 0x76, 0x60, 0x61, 0x62, 0x64, 0x65, 0x6D, 0x67, 0x6F,
            ];
            let vk = 0x70 + idx as i32;
            #[cfg(target_os = "macos")]
            let ch = 0xF704_u16 + idx as u16;
            #[cfg(not(target_os = "macos"))]
            let ch = 0x0000_u16;
            (vk, MAC_FN_NK[idx], ch, ch, false)
        }
        "numpadenter" => {
            modifiers |= EVENTFLAG_IS_KEY_PAD;
            (0x0D, 0x4C, b'\r' as u16, b'\r' as u16, !has_shortcut_mod)
        }
        "numpadadd" => {
            modifiers |= EVENTFLAG_IS_KEY_PAD;
            (0x6B, 0x45, b'+' as u16, b'+' as u16, !has_shortcut_mod)
        }
        "numpadsubtract" => {
            modifiers |= EVENTFLAG_IS_KEY_PAD;
            (0x6D, 0x4E, b'-' as u16, b'-' as u16, !has_shortcut_mod)
        }
        "numpadmultiply" => {
            modifiers |= EVENTFLAG_IS_KEY_PAD;
            (0x6A, 0x43, b'*' as u16, b'*' as u16, !has_shortcut_mod)
        }
        "numpaddivide" => {
            modifiers |= EVENTFLAG_IS_KEY_PAD;
            (0x6F, 0x4B, b'/' as u16, b'/' as u16, !has_shortcut_mod)
        }
        "numpaddecimal" => {
            modifiers |= EVENTFLAG_IS_KEY_PAD;
            (0x6E, 0x41, b'.' as u16, b'.' as u16, !has_shortcut_mod)
        }
        _ if lower.starts_with("numpad") && lower.len() == 7 => {
            let d = lower.as_bytes()[6];
            if !d.is_ascii_digit() {
                return None;
            }
            modifiers |= EVENTFLAG_IS_KEY_PAD;
            const MAC_NP_NK: [i32; 10] =
                [0x52, 0x53, 0x54, 0x55, 0x56, 0x57, 0x58, 0x59, 0x5B, 0x5C];
            let idx = (d - b'0') as usize;
            let vk = 0x60 + idx as i32;
            (vk, MAC_NP_NK[idx], d as u16, d as u16, !has_shortcut_mod)
        }
        _ => {
            let mut chars = main.chars();
            let raw_c = chars.next()?;
            if chars.next().is_some() || (raw_c as u32) > 0xFFFF {
                return None;
            }
            let (out_c, base_c) = if (modifiers & EVENTFLAG_SHIFT_DOWN) != 0 {
                if let Some(sh) = shifted_ascii(raw_c) {
                    (sh, raw_c)
                } else if let Some(un) = unshifted_ascii(raw_c) {
                    (raw_c, un)
                } else {
                    (raw_c, raw_c)
                }
            } else if let Some(un) = unshifted_ascii(raw_c) {
                modifiers |= EVENTFLAG_SHIFT_DOWN;
                (raw_c, un)
            } else {
                (raw_c, raw_c)
            };
            let vk = if base_c.is_ascii_alphanumeric() {
                base_c.to_ascii_uppercase() as i32
            } else if let Some(oem) = oem_vk_for_ascii(base_c).or_else(|| oem_vk_for_ascii(out_c)) {
                oem
            } else {
                out_c as i32
            };
            #[cfg(target_os = "macos")]
            let nk = mac_native_key_code_for_ascii(base_c);
            #[cfg(not(target_os = "macos"))]
            let nk = vk;
            (vk, nk, out_c as u16, base_c as u16, !has_shortcut_mod)
        }
    };

    // Re-check paste chord using parsed modifiers and VK code.
    if is_paste_chord_modifiers(vk, modifiers) {
        return None;
    }

    #[cfg(target_os = "macos")]
    let native_key_code = mac_nk;
    #[cfg(not(target_os = "macos"))]
    let native_key_code = {
        let _ = mac_nk;
        vk
    };

    Some(CefKeySpec {
        windows_key_code: vk,
        native_key_code,
        character: ch,
        unmodified_character: unmod_ch,
        modifiers,
        is_char_input: is_char,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_paste_chords_and_parses_enter_and_oem_keys() {
        assert!(parse_key_spec("Cmd+V").is_none());
        assert!(parse_key_spec("Ctrl+V").is_none());
        assert!(parse_key_spec("Shift+Insert").is_none());
        assert!(parse_key_spec("Shift+Ins").is_none());
        assert!(parse_key_spec("Ctrl+Shift+V").is_none());

        let enter = parse_key_spec("Enter").unwrap();
        assert_eq!(enter.windows_key_code, 0x0D);
        assert!(enter.is_char_input);

        let cmd_enter = parse_key_spec("Cmd+Enter").unwrap();
        assert_eq!(cmd_enter.windows_key_code, 0x0D);
        assert!(!cmd_enter.is_char_input);

        let ctrl_enter = parse_key_spec("Ctrl+Enter").unwrap();
        assert!(!ctrl_enter.is_char_input);

        assert_eq!(parse_key_spec(".").unwrap().windows_key_code, 0xBE);
        assert_eq!(parse_key_spec("'").unwrap().windows_key_code, 0xDE);
        assert_eq!(parse_key_spec(";").unwrap().windows_key_code, 0xBA);
        assert_eq!(parse_key_spec("/").unwrap().windows_key_code, 0xBF);
        assert_eq!(parse_key_spec("[").unwrap().windows_key_code, 0xDB);
        assert_eq!(parse_key_spec("]").unwrap().windows_key_code, 0xDD);

        let f12 = parse_key_spec("F12").unwrap();
        assert_eq!(f12.windows_key_code, 0x7B);
        assert!(!f12.is_char_input);

        let ins = parse_key_spec("Insert").unwrap();
        assert_eq!(ins.windows_key_code, 0x2D);
        assert!(!ins.is_char_input);

        let np5 = parse_key_spec("Numpad5").unwrap();
        assert_eq!(np5.windows_key_code, 0x65);
        assert_ne!(np5.modifiers & EVENTFLAG_IS_KEY_PAD, 0);
        assert!(np5.is_char_input);

        let sh_a = parse_key_spec("Shift+a").unwrap();
        assert_eq!(sh_a.character, b'A' as u16);
        assert_eq!(sh_a.unmodified_character, b'a' as u16);
        assert_ne!(sh_a.modifiers & EVENTFLAG_SHIFT_DOWN, 0);

        let plus = parse_key_spec("Plus").unwrap();
        assert_eq!(plus.character, b'+' as u16);
        assert_eq!(plus.windows_key_code, 0xBB);
        assert!(plus.is_char_input);
    }

    #[test]
    fn parses_space_plus_chords_and_rejects_invalid_modifiers_or_non_bmp() {
        let space = parse_key_spec(" ").unwrap();
        assert_eq!(space.windows_key_code, 0x20);
        assert_eq!(space.character, b' ' as u16);
        assert_eq!(space.modifiers, 0);
        assert!(space.is_char_input);

        let shift_space = parse_key_spec("Shift+ ").unwrap();
        assert_eq!(shift_space.windows_key_code, 0x20);
        assert_eq!(shift_space.character, b' ' as u16);
        assert_ne!(shift_space.modifiers & EVENTFLAG_SHIFT_DOWN, 0);

        let plus = parse_key_spec("+").unwrap();
        assert_eq!(plus.windows_key_code, 0xBB);
        assert_eq!(plus.character, b'+' as u16);
        assert_eq!(plus.unmodified_character, b'=' as u16);
        assert_ne!(plus.modifiers & EVENTFLAG_SHIFT_DOWN, 0);
        assert!(plus.is_char_input);

        let cmd_plus = parse_key_spec("Cmd++").unwrap();
        assert_eq!(cmd_plus.windows_key_code, 0xBB);
        assert_eq!(cmd_plus.character, b'+' as u16);
        assert_ne!(cmd_plus.modifiers & EVENTFLAG_COMMAND_DOWN, 0);
        assert_ne!(cmd_plus.modifiers & EVENTFLAG_SHIFT_DOWN, 0);
        assert!(!cmd_plus.is_char_input);

        let ctrl_shift_plus = parse_key_spec("Ctrl+Shift++").unwrap();
        assert_eq!(ctrl_shift_plus.windows_key_code, 0xBB);
        assert_ne!(ctrl_shift_plus.modifiers & EVENTFLAG_CONTROL_DOWN, 0);
        assert_ne!(ctrl_shift_plus.modifiers & EVENTFLAG_SHIFT_DOWN, 0);

        assert!(parse_key_spec("").is_none());
        assert!(parse_key_spec("   ").is_none());
        assert!(parse_key_spec("Cmd+").is_none());
        assert!(parse_key_spec("+a").is_none());
        assert!(parse_key_spec("++").is_none());
        assert!(parse_key_spec("Bogus+a").is_none());
        assert!(parse_key_spec("😀").is_none());
        assert!(parse_key_spec("Shift+😀").is_none());
    }
}
