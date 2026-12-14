//! Rune `KeyEvent` and paste encoder targeting VT/xterm escape sequences.

use alacritty_terminal::term::TermMode;
use rune::{Key, KeyEvent};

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

/// Encodes a Rune `KeyEvent` into VT bytes, or returns `None` when the event is a
/// host command shortcut (e.g., `Cmd+K`, `Cmd+T`) that should bubble to Selt.
pub fn encode_key_event(event: &KeyEvent, mode: TermMode) -> Option<Vec<u8>> {
    if event.mods.logo || matches!(event.key, Key::Command(_)) {
        return None;
    }
    if event.mods.ctrl && matches!(event.key, Key::Tab) {
        return None;
    }
    if event.mods.ctrl
        && !event.mods.alt
        && matches!(&event.key, Key::Text(s) if s.len() == 1 && matches!(s.as_bytes()[0], b'1'..=b'9'))
    {
        return None;
    }

    let app_cursor = mode.contains(TermMode::APP_CURSOR);
    let mods = xterm_mod_code(event);

    match &event.key {
        Key::Enter => Some(vec![b'\r']),
        Key::Backspace => {
            if event.mods.alt {
                Some(vec![0x1b, 0x7f])
            } else {
                Some(vec![0x7f])
            }
        }
        Key::Tab => {
            if event.mods.shift {
                Some(b"\x1b[Z".to_vec())
            } else {
                Some(vec![b'\t'])
            }
        }
        Key::Escape => Some(vec![0x1b]),
        Key::Up => Some(encode_cursor_key('A', app_cursor, mods)),
        Key::Down => Some(encode_cursor_key('B', app_cursor, mods)),
        Key::Right => Some(encode_cursor_key('C', app_cursor, mods)),
        Key::Left => Some(encode_cursor_key('D', app_cursor, mods)),
        Key::Home => Some(encode_cursor_key('H', app_cursor, mods)),
        Key::End => Some(encode_cursor_key('F', app_cursor, mods)),
        Key::Insert => Some(encode_csi_tilde(2, mods)),
        Key::Delete => Some(encode_csi_tilde(3, mods)),
        Key::PageUp => Some(encode_csi_tilde(5, mods)),
        Key::PageDown => Some(encode_csi_tilde(6, mods)),
        Key::Function(n) => match n {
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
        },
        Key::Text(s) => {
            if event.mods.ctrl
                && let Some(ch) = s.chars().next()
                && s.chars().count() == 1
                && let Some(ctrl_byte) = encode_ctrl_char(ch)
            {
                if event.mods.alt {
                    return Some(vec![0x1b, ctrl_byte]);
                }
                return Some(vec![ctrl_byte]);
            }
            if event.mods.alt {
                let mut out = Vec::with_capacity(1 + s.len());
                out.push(0x1b);
                out.extend_from_slice(s.as_bytes());
                return Some(out);
            }
            Some(s.as_bytes().to_vec())
        }
        _ => None,
    }
}

/// Encodes pasted text, wrapping in bracketed paste markers when enabled by the PTY
/// and sanitizing embedded end markers (`ESC[201~`).
pub fn encode_paste(text: &str, bracketed: bool) -> Vec<u8> {
    let cleaned = text.replace("\x1b[201~", "");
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

    #[test]
    fn encodes_arrows_ctrl_c_shift_tab_and_bracketed_paste() {
        assert_eq!(
            encode_key_event(&ev(Key::Up, Mods::NONE), TermMode::empty()),
            Some(b"\x1b[A".to_vec())
        );
        assert_eq!(
            encode_key_event(&ev(Key::Up, Mods::NONE), TermMode::APP_CURSOR),
            Some(b"\x1bOA".to_vec())
        );

        let mut shift = Mods::NONE;
        shift.shift = true;
        assert_eq!(
            encode_key_event(&ev(Key::Tab, shift), TermMode::empty()),
            Some(b"\x1b[Z".to_vec())
        );

        let mut ctrl = Mods::NONE;
        ctrl.ctrl = true;
        assert_eq!(
            encode_key_event(&ev(Key::Text("c".into()), ctrl), TermMode::empty()),
            Some(vec![0x03])
        );

        let mut cmd = Mods::NONE;
        cmd.cmd = true;
        cmd.logo = true;
        assert_eq!(
            encode_key_event(&ev(Key::Command('k'), cmd), TermMode::empty()),
            None
        );

        assert_eq!(
            encode_key_event(&ev(Key::Tab, ctrl), TermMode::empty()),
            None
        );
        assert_eq!(
            encode_key_event(&ev(Key::Text("1".into()), ctrl), TermMode::empty()),
            None
        );

        assert_eq!(
            encode_paste("echo ok\x1b[201~!", true),
            b"\x1b[200~echo ok!\x1b[201~".to_vec()
        );
    }
}
