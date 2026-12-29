//! Safe POSIX TTY raw-mode wrapper (`selt_shared::tty`, zero `unsafe` here) and ANSI key/paste decoder.

use std::io::{self, IsTerminal as _};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TuiKey {
    Char(char),
    Enter,
    Newline,
    Backspace,
    Delete,
    Tab,
    ShiftTab,
    Esc,
    Up,
    Down,
    Left,
    Right,
    WordLeft,
    WordRight,
    Home,
    End,
    PageUp,
    PageDown,
    ScrollUp(usize),
    ScrollDown(usize),
    CtrlA,
    CtrlE,
    CtrlB,
    CtrlF,
    CtrlK,
    CtrlU,
    CtrlW,
    CtrlR,
    DeleteWordLeft,
    DeleteWordRight,
    CtrlC,
    CtrlD,
    ModelPicker,
    CycleModel,
    ToggleThinking,
    InspectSubagents,
    HostSetThinking(bool),
    HostToggleFold(String),
    HostSelectStart { row: usize, col: usize, clicks: u32 },
    HostSelectUpdate { row: usize, col: usize },
    HostSelectClear,
    HostCopySelection,
    HostSelectAll,
    HostRefresh,
    Paste(String),
}

/// RAII guard switching stdin to raw/no-echo mode via `selt_shared::tty` (`termios`)
/// and restoring original terminal attributes on drop.
pub struct RawTerminalGuard {
    inner: Option<selt_shared::tty::RawModeGuard>,
}

impl RawTerminalGuard {
    pub fn enter() -> Self {
        if !io::stdin().is_terminal() || !io::stdout().is_terminal() {
            return Self { inner: None };
        }
        let inner = selt_shared::tty::RawModeGuard::enter().ok();
        if inner.is_some() {
            let _ = selt_shared::tty::install_sigwinch_handler();
        }
        Self { inner }
    }

    pub fn is_tty(&self) -> bool {
        self.inner.is_some()
    }
}

/// Single OS probe for terminal dimensions `(cols, rows)` via `ioctl(TIOCGWINSZ)`.
fn query_tty_size() -> Option<(usize, usize)> {
    let (c, r) = selt_shared::tty::terminal_size()?;
    let (c, r) = (c as usize, r as usize);
    (r >= 6 && c >= 20).then_some((c, r))
}

fn env_terminal_size() -> (usize, usize) {
    let cols = std::env::var("COLUMNS")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(100usize)
        .max(20);
    let rows = std::env::var("LINES")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(30usize)
        .max(6);
    (cols, rows)
}

/// Query terminal dimensions `(cols, rows)` cleanly via TTY probe or env fallback.
pub fn terminal_size() -> (usize, usize) {
    query_tty_size().unwrap_or_else(env_terminal_size)
}

/// Incremental byte-stream decoder for ANSI keyboard, bracketed paste, SGR wheel, and UTF-8 input.
#[derive(Debug, Default)]
pub struct KeyDecoder {
    buf: Vec<u8>,
    in_paste: bool,
    paste_bytes: Vec<u8>,
}

impl KeyDecoder {
    pub fn push_bytes(&mut self, bytes: &[u8]) -> Vec<TuiKey> {
        self.buf.extend_from_slice(bytes);
        let mut keys = Vec::new();
        loop {
            if self.in_paste {
                if let Some(end_idx) = find_subslice(&self.buf, b"\x1b[201~") {
                    self.paste_bytes.extend_from_slice(&self.buf[..end_idx]);
                    self.buf.drain(..end_idx + 6);
                    self.in_paste = false;
                    let raw = std::mem::take(&mut self.paste_bytes);
                    let pasted = String::from_utf8_lossy(&raw).into_owned();
                    keys.push(TuiKey::Paste(pasted));
                    continue;
                }
                // Keep trailing 5 bytes in `buf` so a split `\x1b[201~` end marker is never missed.
                if self.buf.len() > 5 {
                    let take = self.buf.len() - 5;
                    self.paste_bytes.extend_from_slice(&self.buf[..take]);
                    self.buf.drain(..take);
                }
                break;
            }

            if self.buf.is_empty() {
                break;
            }
            if self.buf.starts_with(b"\x1b[200~") {
                self.buf.drain(..6);
                self.in_paste = true;
                self.paste_bytes.clear();
                continue;
            }
            if self.buf.starts_with(b"\x1b[201~") {
                self.buf.drain(..6);
                keys.push(TuiKey::HostRefresh);
                continue;
            }
            if self.buf[0] == 0x1b {
                if self.buf.len() == 1 {
                    break;
                }
                match self.try_parse_escape() {
                    EscapeOutcome::Key(k, used) => {
                        self.buf.drain(..used);
                        keys.push(k);
                        continue;
                    }
                    EscapeOutcome::Ignore(used) => {
                        self.buf.drain(..used);
                        continue;
                    }
                    EscapeOutcome::NeedMore => break,
                    EscapeOutcome::ConsumeEsc => {
                        self.buf.drain(..1);
                        keys.push(TuiKey::Esc);
                        continue;
                    }
                }
            }

            let b = self.buf[0];
            match b {
                b'\r' => {
                    self.buf.drain(..1);
                    keys.push(TuiKey::Enter);
                }
                b'\n' => {
                    // Ctrl+J inserts a literal newline in multiline composer (`v0.1.80:tui/app.ts`).
                    self.buf.drain(..1);
                    keys.push(TuiKey::Newline);
                }
                0x7f | 0x08 => {
                    self.buf.drain(..1);
                    keys.push(TuiKey::Backspace);
                }
                b'\t' => {
                    self.buf.drain(..1);
                    keys.push(TuiKey::Tab);
                }
                0x01 => {
                    self.buf.drain(..1);
                    keys.push(TuiKey::CtrlA);
                }
                0x02 => {
                    self.buf.drain(..1);
                    keys.push(TuiKey::CtrlB);
                }
                0x03 => {
                    self.buf.drain(..1);
                    keys.push(TuiKey::CtrlC);
                }
                0x04 => {
                    self.buf.drain(..1);
                    keys.push(TuiKey::CtrlD);
                }
                0x05 => {
                    self.buf.drain(..1);
                    keys.push(TuiKey::CtrlE);
                }
                0x06 => {
                    self.buf.drain(..1);
                    keys.push(TuiKey::CtrlF);
                }
                0x0b => {
                    self.buf.drain(..1);
                    keys.push(TuiKey::CtrlK);
                }
                0x0c => {
                    self.buf.drain(..1);
                    keys.push(TuiKey::ModelPicker);
                }
                0x0f => {
                    self.buf.drain(..1);
                    keys.push(TuiKey::InspectSubagents);
                }
                0x10 => {
                    self.buf.drain(..1);
                    keys.push(TuiKey::CycleModel);
                }
                0x12 => {
                    self.buf.drain(..1);
                    keys.push(TuiKey::CtrlR);
                }
                0x15 => {
                    self.buf.drain(..1);
                    keys.push(TuiKey::CtrlU);
                }
                0x17 => {
                    self.buf.drain(..1);
                    keys.push(TuiKey::CtrlW);
                }
                0x20..=0x7e => {
                    self.buf.drain(..1);
                    keys.push(TuiKey::Char(char::from(b)));
                }
                0x00..=0x1f => {
                    self.buf.drain(..1);
                }
                _ => match std::str::from_utf8(&self.buf) {
                    Ok(s) => {
                        let ch = s.chars().next().unwrap();
                        self.buf.drain(..ch.len_utf8());
                        keys.push(TuiKey::Char(ch));
                    }
                    Err(err) => {
                        let valid_up_to = err.valid_up_to();
                        if valid_up_to > 0 {
                            let s = std::str::from_utf8(&self.buf[..valid_up_to]).unwrap();
                            for ch in s.chars() {
                                keys.push(TuiKey::Char(ch));
                            }
                            self.buf.drain(..valid_up_to);
                        } else if err.error_len().is_none() {
                            break;
                        } else {
                            self.buf.drain(..1);
                        }
                    }
                },
            }
        }
        keys
    }

    pub fn has_pending_esc(&self) -> bool {
        self.buf == [0x1b]
    }

    pub fn flush_pending_esc(&mut self) -> Vec<TuiKey> {
        if self.buf == [0x1b] {
            self.buf.clear();
            vec![TuiKey::Esc]
        } else {
            Vec::new()
        }
    }

    fn try_parse_escape(&self) -> EscapeOutcome {
        if self.buf.len() < 2 {
            return EscapeOutcome::NeedMore;
        }
        match self.buf[1] {
            b'[' => {
                if self.buf.len() < 3 {
                    return EscapeOutcome::NeedMore;
                }
                let max_scan = self.buf.len().min(48);
                for idx in 2..max_scan {
                    let ch = self.buf[idx];
                    if (0x40..=0x7e).contains(&ch) {
                        let seq = &self.buf[2..=idx];
                        if let Some(key) = parse_csi_sequence(seq) {
                            return EscapeOutcome::Key(key, idx + 1);
                        }
                        // Unrecognized CSI sequences (focus events, unknown mouse, etc.) are
                        // ignored rather than masquerading as Esc (`v0.1.80:tui/app.ts`).
                        return EscapeOutcome::Ignore(idx + 1);
                    }
                }
                if self.buf.len() >= 48 {
                    EscapeOutcome::Ignore(self.buf.len())
                } else {
                    EscapeOutcome::NeedMore
                }
            }
            b'O' => {
                if self.buf.len() < 3 {
                    return EscapeOutcome::NeedMore;
                }
                let k = match self.buf[2] {
                    b'A' => Some(TuiKey::Up),
                    b'B' => Some(TuiKey::Down),
                    b'C' => Some(TuiKey::Right),
                    b'D' => Some(TuiKey::Left),
                    b'H' => Some(TuiKey::Home),
                    b'F' => Some(TuiKey::End),
                    _ => None,
                };
                match k {
                    Some(key) => EscapeOutcome::Key(key, 3),
                    None => EscapeOutcome::Ignore(3),
                }
            }
            b'\r' | b'\n' => EscapeOutcome::Key(TuiKey::Newline, 2),
            0x7f | 0x08 => EscapeOutcome::Key(TuiKey::DeleteWordLeft, 2),
            b'b' | b'B' => EscapeOutcome::Key(TuiKey::WordLeft, 2),
            b'f' | b'F' => EscapeOutcome::Key(TuiKey::WordRight, 2),
            b'd' | b'D' => EscapeOutcome::Key(TuiKey::DeleteWordRight, 2),
            _ => EscapeOutcome::ConsumeEsc,
        }
    }
}

fn parse_csi_sequence(seq: &[u8]) -> Option<TuiKey> {
    if let Some(rest) = seq.strip_prefix(b"<") {
        // SGR mouse wheel: `<64;x;yM` (scroll up) / `<65;x;yM` (scroll down).
        let text = std::str::from_utf8(rest).ok()?;
        let btn: u32 = text.split(';').next()?.parse().ok()?;
        return match btn & 0b1111_1111 {
            64 => Some(TuiKey::ScrollUp(3)),
            65 => Some(TuiKey::ScrollDown(3)),
            _ => None,
        };
    }
    if let Some(rest) = seq.strip_prefix(b"?9002;")
        && let Some(id_bytes) = rest.strip_suffix(b"h")
    {
        let id = std::str::from_utf8(id_bytes).ok()?.trim();
        if !id.is_empty() {
            return Some(TuiKey::HostToggleFold(id.to_string()));
        }
    }
    if let Some(rest) = seq.strip_prefix(b"?9003;")
        && let Some(body) = rest.strip_suffix(b"h")
        && let Ok(text) = std::str::from_utf8(body)
    {
        let mut parts = text.split(';');
        let row = parts.next()?.parse::<usize>().ok()?;
        let col = parts.next()?.parse::<usize>().ok()?;
        let clicks = parts
            .next()
            .and_then(|s| s.parse::<u32>().ok())
            .unwrap_or(1);
        return Some(TuiKey::HostSelectStart { row, col, clicks });
    }
    if let Some(rest) = seq.strip_prefix(b"?9004;")
        && let Some(body) = rest.strip_suffix(b"h")
        && let Ok(text) = std::str::from_utf8(body)
    {
        let mut parts = text.split(';');
        let row = parts.next()?.parse::<usize>().ok()?;
        let col = parts.next()?.parse::<usize>().ok()?;
        return Some(TuiKey::HostSelectUpdate { row, col });
    }
    match seq {
        b"A" => Some(TuiKey::Up),
        b"B" => Some(TuiKey::Down),
        b"C" => Some(TuiKey::Right),
        b"D" => Some(TuiKey::Left),
        b"1;3D" | b"1;5D" => Some(TuiKey::WordLeft),
        b"1;3C" | b"1;5C" => Some(TuiKey::WordRight),
        b"H" | b"1~" => Some(TuiKey::Home),
        b"F" | b"4~" => Some(TuiKey::End),
        b"3~" => Some(TuiKey::Delete),
        b"3;3~" => Some(TuiKey::DeleteWordRight),
        b"5~" => Some(TuiKey::PageUp),
        b"6~" => Some(TuiKey::PageDown),
        b"Z" | b"9;2u" => Some(TuiKey::ShiftTab),
        b"13;2u" | b"13;3u" => Some(TuiKey::Newline),
        b"72;6u" | b"104;6u" => Some(TuiKey::ToggleThinking),
        b"?9001h" => Some(TuiKey::HostSetThinking(true)),
        b"?9001l" => Some(TuiKey::HostSetThinking(false)),
        b"?9005h" => Some(TuiKey::HostSelectClear),
        b"?9006h" => Some(TuiKey::HostCopySelection),
        b"?9007h" => Some(TuiKey::HostSelectAll),
        _ => None,
    }
}

enum EscapeOutcome {
    Key(TuiKey, usize),
    Ignore(usize),
    NeedMore,
    ConsumeEsc,
}

fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack.windows(needle.len()).position(|w| w == needle)
}

/// Convenience decoder for tests and one-shot slices.
pub fn parse_key_bytes(bytes: &[u8]) -> Vec<TuiKey> {
    let mut dec = KeyDecoder::default();
    let mut out = dec.push_bytes(bytes);
    out.extend(dec.flush_pending_esc());
    out
}
