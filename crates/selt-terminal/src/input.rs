//! Rune `KeyEvent`, copy/paste, and keyboard-mode encoder targeting `v0.1.80` parity
//! (`v0.1.80:src/terminal-keys.ts` + `src/pty-view.ts`).

use alacritty_terminal::term::TermMode;
use rune::{Key, KeyEvent};

/// Hard cap matching `v0.1.80:electron/main.ts` (`MAX_CLIPBOARD_BYTES`).
pub const MAX_CLIPBOARD_BYTES: usize = 4 * 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct KeyboardEncodeContext {
    pub mode: TermMode,
    pub modifier_reporting: bool,
    pub app_cursor: bool,
}

impl KeyboardEncodeContext {
    pub fn effective_app_cursor(self) -> bool {
        self.app_cursor || self.mode.contains(TermMode::APP_CURSOR)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum KeyEncodeResult {
    Bytes(Vec<u8>),
    Swallow,
    ScrollPage(i32),
    Bubble,
}

fn xterm_mod_code(ev: &KeyEvent) -> Option<u8> {
    let shift = u8::from(ev.mods.shift);
    let alt = u8::from(ev.mods.alt);
    let ctrl = u8::from(ev.mods.ctrl);
    let mask = shift | (alt << 1) | (ctrl << 2);
    if mask == 0 { None } else { Some(mask + 1) }
}

fn encode_csi_tilde(num: u8, mods: Option<u8>) -> Vec<u8> {
    match mods {
        Some(m) => format!("\x1b[{num};{m}~").into_bytes(),
        None => format!("\x1b[{num}~").into_bytes(),
    }
}

fn encode_cursor_key(letter: char, app_cursor: bool, mods: Option<u8>) -> Vec<u8> {
    if let Some(m) = mods {
        return format!("\x1b[1;{m}{letter}").into_bytes();
    }
    if app_cursor {
        format!("\x1bO{letter}").into_bytes()
    } else {
        format!("\x1b[{letter}").into_bytes()
    }
}

fn encode_fn_key(n: u8, mods: Option<u8>) -> Option<Vec<u8>> {
    match n {
        1 => Some(encode_cursor_key('P', true, mods)),
        2 => Some(encode_cursor_key('Q', true, mods)),
        3 => Some(encode_cursor_key('R', true, mods)),
        4 => Some(encode_cursor_key('S', true, mods)),
        5 => Some(encode_csi_tilde(15, mods)),
        6 => Some(encode_csi_tilde(17, mods)),
        7 => Some(encode_csi_tilde(18, mods)),
        8 => Some(encode_csi_tilde(19, mods)),
        9 => Some(encode_csi_tilde(20, mods)),
        10 => Some(encode_csi_tilde(21, mods)),
        11 => Some(encode_csi_tilde(23, mods)),
        12 => Some(encode_csi_tilde(24, mods)),
        _ => None,
    }
}

fn encode_ctrl_char(ch: char) -> Option<u8> {
    match ch.to_ascii_lowercase() {
        'a'..='z' => Some((ch.to_ascii_lowercase() as u8) - b'a' + 1),
        '@' | ' ' => Some(0x00),
        '[' => Some(0x1b),
        '\\' => Some(0x1c),
        ']' => Some(0x1d),
        '^' => Some(0x1e),
        '_' => Some(0x1f),
        '?' => Some(0x7f),
        _ => None,
    }
}

fn has_command_mod(ev: &KeyEvent, is_mac: bool) -> bool {
    if is_mac {
        ev.mods.cmd || ev.mods.logo || (matches!(ev.key, Key::Command(_)) && !ev.mods.ctrl)
    } else {
        ev.mods.logo || ev.mods.cmd
    }
}

/// Encodes a Rune `KeyEvent` into VT bytes or a terminal-local action (`v0.1.80:src/terminal-keys.ts` + `pty-view.ts`).
pub fn encode_key_event(event: &KeyEvent, ctx: KeyboardEncodeContext) -> KeyEncodeResult {
    encode_key_event_for_platform(event, ctx, cfg!(target_os = "macos"))
}

pub fn encode_key_event_for_platform(
    event: &KeyEvent,
    ctx: KeyboardEncodeContext,
    is_mac: bool,
) -> KeyEncodeResult {
    let is_cmd = has_command_mod(event, is_mac);

    // Reserved emergency-stop chord: swallow before encoding ESC to PTY.
    if matches!(event.key, Key::Escape)
        && event.mods.ctrl
        && event.mods.alt
        && is_cmd
        && !event.mods.shift
    {
        return KeyEncodeResult::Swallow;
    }

    // Shift+PageUp / Shift+PageDown scrolls local viewport without transmitting to PTY.
    if (matches!(event.key, Key::PageUp | Key::PageDown))
        && event.mods.shift
        && !event.mods.ctrl
        && !event.mods.alt
        && !is_cmd
    {
        return match event.key {
            Key::PageUp => KeyEncodeResult::ScrollPage(-1),
            Key::PageDown => KeyEncodeResult::ScrollPage(1),
            _ => unreachable!(),
        };
    }

    // Ctrl+Shift+P -> agent-core model cycle back chord.
    if event.mods.ctrl
        && event.mods.shift
        && !event.mods.alt
        && !is_cmd
        && (matches!(&event.key, Key::Text(s) if s.eq_ignore_ascii_case("p"))
            || matches!(event.key, Key::Command(c) if c.eq_ignore_ascii_case(&'p')))
    {
        return KeyEncodeResult::Bytes(b"\x1b[112;6u".to_vec());
    }

    // Enter newline chords (Shift+Enter, Ctrl+Enter, macOS Cmd+Enter) & Option+Enter follow-up.
    if matches!(event.key, Key::Enter) {
        if !event.mods.alt && (event.mods.shift || event.mods.ctrl || (is_mac && is_cmd)) {
            return KeyEncodeResult::Bytes(b"\x1b[13;2u".to_vec());
        }
        if event.mods.alt && !is_cmd && !event.mods.ctrl {
            return KeyEncodeResult::Bytes(b"\x1b\r".to_vec());
        }
        if !is_cmd {
            return KeyEncodeResult::Bytes(vec![b'\r']);
        }
    }

    // Command-held chords: navigation + delete stay terminal-local on macOS, everything else bubbles.
    if is_cmd {
        if is_mac && !event.mods.alt && !event.mods.ctrl {
            match &event.key {
                Key::Backspace => return KeyEncodeResult::Bytes(vec![0x15]),
                Key::Delete => return KeyEncodeResult::Bytes(vec![0x0b]),
                Key::Left | Key::Home => return KeyEncodeResult::Bytes(vec![0x01]),
                Key::Right | Key::End => return KeyEncodeResult::Bytes(vec![0x05]),
                Key::Up => return KeyEncodeResult::Bytes(vec![0x10]),
                Key::Down => return KeyEncodeResult::Bytes(vec![0x0e]),
                _ => {}
            }
        }
        return KeyEncodeResult::Bubble;
    }

    // Global tab-switch / project-switch chords bubble to app shell.
    if event.mods.ctrl && matches!(event.key, Key::Tab) {
        return KeyEncodeResult::Bubble;
    }
    if event.mods.ctrl
        && !event.mods.alt
        && matches!(&event.key, Key::Text(s) if s.len() == 1 && matches!(s.as_bytes()[0], b'1'..=b'9'))
    {
        return KeyEncodeResult::Bubble;
    }

    let app_cursor = ctx.effective_app_cursor();
    let mods = xterm_mod_code(event);
    let gated_mods = if ctx.modifier_reporting { mods } else { None };

    // Legacy Option word-edit chords when modifier reporting is off (`shellLineEdit`).
    if !ctx.modifier_reporting && event.mods.alt && !event.mods.ctrl {
        match event.key {
            Key::Left => return KeyEncodeResult::Bytes(b"\x1bb".to_vec()),
            Key::Right => return KeyEncodeResult::Bytes(b"\x1bf".to_vec()),
            Key::Delete => return KeyEncodeResult::Bytes(b"\x1bd".to_vec()),
            _ => {}
        }
    }

    match &event.key {
        Key::Backspace => {
            if event.mods.alt {
                KeyEncodeResult::Bytes(vec![0x17])
            } else {
                KeyEncodeResult::Bytes(vec![0x7f])
            }
        }
        Key::Tab => {
            if event.mods.shift {
                KeyEncodeResult::Bytes(b"\x1b[Z".to_vec())
            } else {
                KeyEncodeResult::Bytes(vec![b'\t'])
            }
        }
        Key::Escape => KeyEncodeResult::Bytes(vec![0x1b]),
        Key::Up => KeyEncodeResult::Bytes(encode_cursor_key('A', app_cursor, gated_mods)),
        Key::Down => KeyEncodeResult::Bytes(encode_cursor_key('B', app_cursor, gated_mods)),
        Key::Right => KeyEncodeResult::Bytes(encode_cursor_key('C', app_cursor, gated_mods)),
        Key::Left => KeyEncodeResult::Bytes(encode_cursor_key('D', app_cursor, gated_mods)),
        Key::Home => KeyEncodeResult::Bytes(encode_cursor_key('H', app_cursor, gated_mods)),
        Key::End => KeyEncodeResult::Bytes(encode_cursor_key('F', app_cursor, gated_mods)),
        Key::Insert => KeyEncodeResult::Bytes(encode_csi_tilde(2, gated_mods)),
        Key::Delete => KeyEncodeResult::Bytes(encode_csi_tilde(3, gated_mods)),
        Key::PageUp => KeyEncodeResult::Bytes(encode_csi_tilde(5, gated_mods)),
        Key::PageDown => KeyEncodeResult::Bytes(encode_csi_tilde(6, gated_mods)),
        Key::Function(n) => encode_fn_key(*n, gated_mods)
            .map(KeyEncodeResult::Bytes)
            .unwrap_or(KeyEncodeResult::Bubble),
        Key::Command(ch) if !is_mac && event.mods.ctrl && !event.mods.shift => {
            if let Some(ctrl_byte) = encode_ctrl_char(*ch) {
                if event.mods.alt {
                    return KeyEncodeResult::Bytes(vec![0x1b, ctrl_byte]);
                }
                return KeyEncodeResult::Bytes(vec![ctrl_byte]);
            }
            KeyEncodeResult::Bubble
        }
        Key::Text(s) => {
            if event.mods.ctrl
                && let Some(ch) = s.chars().next()
                && s.chars().count() == 1
                && let Some(ctrl_byte) = encode_ctrl_char(ch)
            {
                if event.mods.alt {
                    return KeyEncodeResult::Bytes(vec![0x1b, ctrl_byte]);
                }
                return KeyEncodeResult::Bytes(vec![ctrl_byte]);
            }
            if event.mods.alt {
                // Non-ASCII characters (Option/AltGr/dead-key composed like á, ñ, €, ´) and
                // macOS Option-produced symbols (@, #, ~, [, ], {, }, \, |) must pass through
                // verbatim instead of getting an ESC (0x1b) prefix.
                if !s.is_ascii() || (is_mac && !s.chars().all(|c| c.is_ascii_alphanumeric())) {
                    return KeyEncodeResult::Bytes(s.as_bytes().to_vec());
                }
                let mut out = Vec::with_capacity(1 + s.len());
                out.push(0x1b);
                out.extend_from_slice(s.as_bytes());
                return KeyEncodeResult::Bytes(out);
            }
            KeyEncodeResult::Bytes(s.as_bytes().to_vec())
        }
        _ => KeyEncodeResult::Bubble,
    }
}

/// Encodes SGR mouse press/release/motion/wheel sequence (`ESC [ < btn ; col ; row M/m`).
pub fn encode_sgr_mouse(btn: u8, col: usize, row: usize, release: bool) -> Vec<u8> {
    let suffix = if release { 'm' } else { 'M' };
    format!("\x1b[<{btn};{};{}{suffix}", col + 1, row + 1).into_bytes()
}

/// Normalizes CR/LF line endings from copied terminal text (`v0.1.80:shared/terminal-control.ts`).
pub fn normalize_copied_terminal_text(text: &str) -> String {
    text.replace("\r\n", "\n")
        .replace("\n\r", "\n")
        .replace('\r', "\n")
}

/// Strips all bracketed-paste control sequences (`ESC[201~`, `ESC[200~`, and C1 `CSI 201~`/`200~`)
/// in a single O(N) pass so nested or crafted payloads (e.g. `\x1b[\x1b[201~201~`) can never
/// reassemble into an escape sequence that breaks out of bracketed paste mode.
fn strip_bracketed_paste_markers(input: &str) -> String {
    const MARKERS: &[&[u8]] = &[
        b"\x1b[201~",
        b"\x1b[200~",
        "\u{9b}201~".as_bytes(),
        "\u{9b}200~".as_bytes(),
    ];
    let mut out = Vec::with_capacity(input.len());
    for &b in input.as_bytes() {
        out.push(b);
        if b == b'~' {
            while let Some(matched) = MARKERS.iter().find(|m| out.ends_with(m)) {
                out.truncate(out.len() - matched.len());
            }
        }
    }
    String::from_utf8(out).unwrap_or_else(|e| String::from_utf8_lossy(e.as_bytes()).into_owned())
}

/// Clamps pasted text at `MAX_CLIPBOARD_BYTES` on a UTF-8 boundary, normalizes line endings,
/// strips embedded/nested bracketed-paste markers, and wraps in bracketed paste markers when enabled.
pub fn encode_paste(text: &str, bracketed: bool) -> Vec<u8> {
    let mut end = text.len().min(MAX_CLIPBOARD_BYTES);
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    let normalized = normalize_copied_terminal_text(&text[..end]);
    let cleaned = strip_bracketed_paste_markers(&normalized);
    if bracketed {
        let mut out = Vec::with_capacity(cleaned.len() + 12);
        out.extend_from_slice(b"\x1b[200~");
        out.extend_from_slice(cleaned.as_bytes());
        out.extend_from_slice(b"\x1b[201~");
        out
    } else {
        cleaned.into_bytes()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rune::Mods;

    fn ev(key: Key, mods: Mods) -> KeyEvent {
        KeyEvent { key, mods }
    }

    fn ctx(modifier_reporting: bool, app_cursor: bool) -> KeyboardEncodeContext {
        KeyboardEncodeContext {
            mode: TermMode::empty(),
            modifier_reporting,
            app_cursor,
        }
    }

    #[test]
    fn encodes_arrows_ctrl_c_shift_tab_and_bracketed_paste() {
        assert_eq!(
            encode_key_event(&ev(Key::Up, Mods::NONE), ctx(false, false)),
            KeyEncodeResult::Bytes(b"\x1b[A".to_vec())
        );
        assert_eq!(
            encode_key_event(&ev(Key::Up, Mods::NONE), ctx(false, true)),
            KeyEncodeResult::Bytes(b"\x1bOA".to_vec())
        );

        let mut shift = Mods::NONE;
        shift.shift = true;
        assert_eq!(
            encode_key_event(&ev(Key::Tab, shift), ctx(false, false)),
            KeyEncodeResult::Bytes(b"\x1b[Z".to_vec())
        );
        assert_eq!(
            encode_key_event(&ev(Key::PageUp, shift), ctx(false, false)),
            KeyEncodeResult::ScrollPage(-1)
        );
        assert_eq!(
            encode_key_event(&ev(Key::Enter, shift), ctx(false, false)),
            KeyEncodeResult::Bytes(b"\x1b[13;2u".to_vec())
        );

        let mut ctrl = Mods::NONE;
        ctrl.ctrl = true;
        assert_eq!(
            encode_key_event(&ev(Key::Text("c".into()), ctrl), ctx(false, false)),
            KeyEncodeResult::Bytes(vec![0x03])
        );

        let mut ctrl_shift = ctrl;
        ctrl_shift.shift = true;
        assert_eq!(
            encode_key_event(&ev(Key::Text("p".into()), ctrl_shift), ctx(false, false)),
            KeyEncodeResult::Bytes(b"\x1b[112;6u".to_vec())
        );

        let mut alt = Mods::NONE;
        alt.alt = true;
        assert_eq!(
            encode_key_event(&ev(Key::Backspace, alt), ctx(false, false)),
            KeyEncodeResult::Bytes(vec![0x17])
        );
        assert_eq!(
            encode_key_event(&ev(Key::Left, alt), ctx(false, false)),
            KeyEncodeResult::Bytes(b"\x1bb".to_vec())
        );
        // When modifier reporting is active, Option+Left emits CSI 1;3D.
        assert_eq!(
            encode_key_event(&ev(Key::Left, alt), ctx(true, false)),
            KeyEncodeResult::Bytes(b"\x1b[1;3D".to_vec())
        );

        let mut cmd = Mods::NONE;
        cmd.cmd = true;
        cmd.logo = true;
        assert_eq!(
            encode_key_event_for_platform(&ev(Key::Command('k'), cmd), ctx(false, false), true),
            KeyEncodeResult::Bubble
        );
        assert_eq!(
            encode_key_event_for_platform(&ev(Key::Enter, cmd), ctx(false, false), true),
            KeyEncodeResult::Bytes(b"\x1b[13;2u".to_vec())
        );
        assert_eq!(
            encode_key_event_for_platform(&ev(Key::Backspace, cmd), ctx(false, false), true),
            KeyEncodeResult::Bytes(vec![0x15])
        );
        assert_eq!(
            encode_key_event_for_platform(&ev(Key::Left, cmd), ctx(false, false), true),
            KeyEncodeResult::Bytes(vec![0x01])
        );

        let emergency = Mods {
            ctrl: true,
            alt: true,
            cmd: true,
            logo: true,
            shift: false,
        };
        assert_eq!(
            encode_key_event(&ev(Key::Escape, emergency), ctx(false, false)),
            KeyEncodeResult::Swallow
        );

        assert_eq!(normalize_copied_terminal_text("a\r\nb\nc\rd"), "a\nb\nc\nd");
        assert_eq!(
            encode_paste("echo ok\x1b[201~!", true),
            b"\x1b[200~echo ok!\x1b[201~".to_vec()
        );
    }

    #[test]
    fn preserves_composed_accents_and_macos_option_symbols_without_esc_prefix() {
        let mut alt = Mods::NONE;
        alt.alt = true;

        // Composed non-ASCII characters (accents, dead-key symbols, Euro) pass verbatim.
        for ch in ["á", "é", "ñ", "ü", "´", "€"] {
            assert_eq!(
                encode_key_event_for_platform(
                    &ev(Key::Text(ch.into()), alt),
                    ctx(false, false),
                    true
                ),
                KeyEncodeResult::Bytes(ch.as_bytes().to_vec()),
                "macOS Option-composed {ch:?} must not gain an ESC prefix"
            );
            assert_eq!(
                encode_key_event_for_platform(
                    &ev(Key::Text(ch.into()), alt),
                    ctx(false, false),
                    false
                ),
                KeyEncodeResult::Bytes(ch.as_bytes().to_vec()),
                "AltGr-composed {ch:?} must not gain an ESC prefix"
            );
        }

        // macOS Spanish/European Option-produced ASCII symbols (@, #, ~, [, ], |) pass verbatim.
        for sym in ["@", "#", "~", "[", "]", "{", "}", "\\", "|"] {
            assert_eq!(
                encode_key_event_for_platform(
                    &ev(Key::Text(sym.into()), alt),
                    ctx(false, false),
                    true
                ),
                KeyEncodeResult::Bytes(sym.as_bytes().to_vec()),
                "macOS Option symbol {sym:?} must not gain an ESC prefix"
            );
        }

        // Non-macOS Alt+b still sends ESC b for readline backward-word.
        assert_eq!(
            encode_key_event_for_platform(
                &ev(Key::Text("b".into()), alt),
                ctx(false, false),
                false
            ),
            KeyEncodeResult::Bytes(b"\x1bb".to_vec())
        );
    }

    #[test]
    fn encodes_non_macos_ctrl_command_keys_as_control_bytes() {
        let mut ctrl = Mods::NONE;
        ctrl.ctrl = true;
        assert_eq!(
            encode_key_event_for_platform(&ev(Key::Command('c'), ctrl), ctx(false, false), false),
            KeyEncodeResult::Bytes(vec![0x03])
        );
        assert_eq!(
            encode_key_event_for_platform(&ev(Key::Command('d'), ctrl), ctx(false, false), false),
            KeyEncodeResult::Bytes(vec![0x04])
        );
        let mut ctrl_shift = ctrl;
        ctrl_shift.shift = true;
        assert_eq!(
            encode_key_event_for_platform(
                &ev(Key::Command('p'), ctrl_shift),
                ctx(false, false),
                false
            ),
            KeyEncodeResult::Bytes(b"\x1b[112;6u".to_vec())
        );
    }

    #[test]
    fn bracketed_paste_strips_nested_and_c1_breakout_sequences_in_single_pass() {
        let nested = "safe\x1b[\x1b[201~201~evil\x1b[20\x1b[201~1~more\u{9b}201~end";
        let encoded = encode_paste(nested, true);
        assert_eq!(encoded, b"\x1b[200~safeevilmoreend\x1b[201~".to_vec());
        // Inner payload must never contain ESC[201~ or C1 CSI 201~.
        let inner = &encoded[6..encoded.len() - 6];
        assert!(!inner.windows(6).any(|w| w == b"\x1b[201~"));
        assert!(!inner.windows(6).any(|w| w == "\u{9b}201~".as_bytes()));
    }
}
