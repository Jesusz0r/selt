//! Safe POSIX TTY raw-mode wrapper (`stty`, zero `unsafe`) and ANSI key/paste decoder.

use std::io::{self, IsTerminal as _};
use std::process::{Command, Stdio};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TuiKey {
    Char(char),
    Enter,
    Backspace,
    Delete,
    Tab,
    Esc,
    Up,
    Down,
    Left,
    Right,
    Home,
    End,
    PageUp,
    PageDown,
    CtrlC,
    CtrlD,
    ModelPicker,
    ToggleThinking,
    Paste(String),
}

/// RAII guard switching stdin to raw/no-echo mode via POSIX `stty` and restoring on drop.
pub struct RawTerminalGuard {
    saved_state: Option<String>,
}

impl RawTerminalGuard {
    pub fn enter() -> Self {
        if !io::stdin().is_terminal() || !io::stdout().is_terminal() {
            return Self { saved_state: None };
        }
        let saved = Command::new("stty")
            .arg("-g")
            .stdin(Stdio::inherit())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .output()
            .ok()
            .filter(|o| o.status.success())
            .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
            .filter(|s| !s.is_empty());
        if saved.is_some() {
            let _ = Command::new("stty")
                .args(["raw", "-echo", "-isig"])
                .stdin(Stdio::inherit())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
        }
        Self { saved_state: saved }
    }

    pub fn is_tty(&self) -> bool {
        self.saved_state.is_some()
    }
}

impl Drop for RawTerminalGuard {
    fn drop(&mut self) {
        if let Some(state) = &self.saved_state {
            let _ = Command::new("stty")
                .arg(state)
                .stdin(Stdio::inherit())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
        }
    }
}

/// Query terminal dimensions `(cols, rows)` cleanly via `stty size` or env fallback.
pub fn terminal_size() -> (usize, usize) {
    if let Ok(out) = Command::new("stty")
        .arg("size")
        .stdin(Stdio::inherit())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .output()
        && out.status.success()
    {
        let text = String::from_utf8_lossy(&out.stdout);
        let mut parts = text.split_whitespace();
        if let (Some(r), Some(c)) = (parts.next(), parts.next())
            && let (Ok(rows), Ok(cols)) = (r.parse::<usize>(), c.parse::<usize>())
            && rows >= 6
            && cols >= 20
        {
            return (cols, rows);
        }
    }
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

/// Incremental byte-stream decoder for ANSI keyboard, bracketed paste, and UTF-8 input.
#[derive(Debug, Default)]
pub struct KeyDecoder {
    buf: Vec<u8>,
    in_paste: bool,
    paste_buf: String,
}

impl KeyDecoder {
    pub fn push_bytes(&mut self, bytes: &[u8]) -> Vec<TuiKey> {
        self.buf.extend_from_slice(bytes);
        let mut keys = Vec::new();
        loop {
            if self.in_paste {
                if let Some(end_idx) = find_subslice(&self.buf, b"\x1b[201~") {
                    let chunk = String::from_utf8_lossy(&self.buf[..end_idx]).into_owned();
                    self.paste_buf.push_str(&chunk);
                    self.buf.drain(..end_idx + 6);
                    self.in_paste = false;
                    let pasted = std::mem::take(&mut self.paste_buf);
                    keys.push(TuiKey::Paste(pasted));
                    continue;
                }
                // Wait for full UTF-8 suffix if incomplete sequence sits at tail.
                if !self.buf.is_empty() {
                    let text = String::from_utf8_lossy(&self.buf).into_owned();
                    self.paste_buf.push_str(&text);
                    self.buf.clear();
                }
                break;
            }

            if self.buf.is_empty() {
                break;
            }
            if self.buf.starts_with(b"\x1b[200~") {
                self.buf.drain(..6);
                self.in_paste = true;
                self.paste_buf.clear();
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
                b'\r' | b'\n' => {
                    self.buf.drain(..1);
                    keys.push(TuiKey::Enter);
                }
                0x7f | 0x08 => {
                    self.buf.drain(..1);
                    if b == 0x08 {
                        // Ctrl+H toggles thinking visibility when distinct from Backspace (0x7f).
                        keys.push(TuiKey::ToggleThinking);
                    } else {
                        keys.push(TuiKey::Backspace);
                    }
                }
                b'\t' => {
                    self.buf.drain(..1);
                    keys.push(TuiKey::Tab);
                }
                0x03 => {
                    self.buf.drain(..1);
                    keys.push(TuiKey::CtrlC);
                }
                0x04 => {
                    self.buf.drain(..1);
                    keys.push(TuiKey::CtrlD);
                }
                0x10 => {
                    self.buf.drain(..1);
                    keys.push(TuiKey::ModelPicker);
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
                // Check simple CSI sequences and tilde-terminated ones (e.g., \x1b[5~, \x1b[72;6u).
                let max_scan = self.buf.len().min(24);
                for idx in 2..max_scan {
                    let ch = self.buf[idx];
                    if (0x40..=0x7e).contains(&ch) {
                        let seq = &self.buf[2..=idx];
                        let key = match seq {
                            b"A" => Some(TuiKey::Up),
                            b"B" => Some(TuiKey::Down),
                            b"C" => Some(TuiKey::Right),
                            b"D" => Some(TuiKey::Left),
                            b"H" | b"1~" => Some(TuiKey::Home),
                            b"F" | b"4~" => Some(TuiKey::End),
                            b"3~" => Some(TuiKey::Delete),
                            b"5~" => Some(TuiKey::PageUp),
                            b"6~" => Some(TuiKey::PageDown),
                            b"72;6u" | b"104;6u" => Some(TuiKey::ToggleThinking),
                            _ => None,
                        };
                        return match key {
                            Some(k) => EscapeOutcome::Key(k, idx + 1),
                            None => EscapeOutcome::Key(TuiKey::Esc, idx + 1),
                        };
                    }
                }
                if self.buf.len() >= 24 {
                    EscapeOutcome::ConsumeEsc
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
                    None => EscapeOutcome::ConsumeEsc,
                }
            }
            _ => EscapeOutcome::ConsumeEsc,
        }
    }
}

enum EscapeOutcome {
    Key(TuiKey, usize),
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
