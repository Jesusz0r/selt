//! Tracks whether the PTY child enabled modifyOtherKeys, kitty keyboard protocol,
//! application cursor keys (DECSET 1), or bracketed paste (DECSET 2004)
//! (`v0.1.80:electron/pty-keyboard-mode.ts`).

const MAX_REMNANT: usize = 64;
const MAX_KITTY_STACK: usize = 8;

#[derive(Clone, Debug, Default)]
pub struct PtyKeyboardModeTracker {
    modify_other_keys: u8,
    kitty_stack: Vec<u32>,
    application_cursor: bool,
    bracketed_paste: bool,
    remnant: Vec<u8>,
}

struct ParsedCsi {
    private_mark: u8,
    params: Vec<u32>,
    final_byte: u8,
    next: usize,
}

enum CsiScan {
    Parsed(ParsedCsi),
    Incomplete,
    Invalid,
}

impl PtyKeyboardModeTracker {
    pub fn modifier_reporting(&self) -> bool {
        if self.modify_other_keys > 0 {
            return true;
        }
        matches!(self.kitty_stack.last().copied(), Some(flags) if flags != 0)
    }

    pub fn application_cursor(&self) -> bool {
        self.application_cursor
    }

    pub fn bracketed_paste(&self) -> bool {
        self.bracketed_paste
    }

    pub fn feed(&mut self, chunk: &[u8]) {
        if chunk.is_empty() {
            return;
        }
        let owned: Vec<u8>;
        let text = if self.remnant.is_empty() {
            chunk
        } else {
            let mut merged = std::mem::take(&mut self.remnant);
            merged.extend_from_slice(chunk);
            owned = merged;
            &owned
        };

        let mut i = 0;
        while i < text.len() {
            let Some(rel) = text[i..].iter().position(|&b| b == 0x1b) else {
                return;
            };
            let esc = i + rel;
            if esc + 2 >= text.len() {
                self.hold(&text[esc..]);
                return;
            }
            if text[esc + 1] != b'[' {
                i = esc + 1;
                continue;
            }
            let mark = text[esc + 2];
            if !matches!(mark, b'?' | b'>' | b'<' | b'=') {
                let mut j = esc + 2;
                while j < text.len() && (0x20..=0x3f).contains(&text[j]) {
                    j += 1;
                }
                if j >= text.len() {
                    self.hold(&text[esc..]);
                    return;
                }
                let final_b = text[j];
                i = if (0x40..=0x7e).contains(&final_b) {
                    j + 1
                } else {
                    esc + 2
                };
                continue;
            }
            match parse_private_csi(text, esc + 2, mark) {
                CsiScan::Incomplete => {
                    self.hold(&text[esc..]);
                    return;
                }
                CsiScan::Invalid => {
                    i = esc + 2;
                }
                CsiScan::Parsed(seq) => {
                    i = seq.next;
                    self.apply(&seq);
                }
            }
        }
    }

    fn apply(&mut self, seq: &ParsedCsi) {
        if seq.private_mark == b'?' && matches!(seq.final_byte, b'h' | b'l') {
            let enabled = seq.final_byte == b'h';
            if seq.params.contains(&1) {
                self.application_cursor = enabled;
            }
            if seq.params.contains(&2004) {
                self.bracketed_paste = enabled;
            }
            return;
        }
        if seq.private_mark == b'>'
            && seq.final_byte == b'm'
            && seq.params.first() == Some(&4)
            && seq.params.len() >= 2
        {
            let level = seq.params[1];
            self.modify_other_keys = if level == 1 || level == 2 {
                level as u8
            } else {
                0
            };
            return;
        }
        if seq.final_byte != b'u' {
            return;
        }
        match seq.private_mark {
            b'>' => {
                let flags = seq.params.first().copied().unwrap_or(1);
                self.kitty_stack.push(flags);
                if self.kitty_stack.len() > MAX_KITTY_STACK {
                    self.kitty_stack.remove(0);
                }
            }
            b'<' => {
                self.kitty_stack.pop();
            }
            b'=' => {
                let flags = seq.params.first().copied().unwrap_or(0);
                self.kitty_stack.clear();
                if flags != 0 {
                    self.kitty_stack.push(flags);
                }
            }
            _ => {}
        }
    }

    fn hold(&mut self, partial: &[u8]) {
        if partial.len() <= MAX_REMNANT {
            self.remnant = partial.to_vec();
        } else {
            self.remnant.clear();
        }
    }
}

fn parse_private_csi(text: &[u8], start: usize, private_mark: u8) -> CsiScan {
    let mut i = start + 1;
    let mut params = Vec::new();
    let mut n = 0u32;
    let mut digits = 0usize;
    let mut saw_param = false;
    while i < text.len() {
        let b = text[i];
        if b.is_ascii_digit() {
            n = n.saturating_mul(10).saturating_add(u32::from(b - b'0'));
            digits += 1;
            saw_param = true;
            i += 1;
            continue;
        }
        if b == b';' {
            params.push(if digits > 0 { n } else { 0 });
            n = 0;
            digits = 0;
            saw_param = true;
            i += 1;
            continue;
        }
        break;
    }
    if i >= text.len() {
        return CsiScan::Incomplete;
    }
    let final_byte = text[i];
    if !(0x40..=0x7e).contains(&final_byte) {
        return CsiScan::Invalid;
    }
    if saw_param {
        params.push(if digits > 0 { n } else { 0 });
    }
    CsiScan::Parsed(ParsedCsi {
        private_mark,
        params,
        final_byte,
        next: i + 1,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tracks_modify_other_keys_kitty_stack_and_split_csi() {
        let mut tracker = PtyKeyboardModeTracker::default();
        assert!(!tracker.modifier_reporting());

        tracker.feed(b"\x1b[?1h\x1b[?2004h");
        assert!(tracker.application_cursor());
        assert!(tracker.bracketed_paste());

        // Split CSI > 4 ; 2 m across chunks.
        tracker.feed(b"\x1b[>4;");
        assert!(!tracker.modifier_reporting());
        tracker.feed(b"2m");
        assert!(tracker.modifier_reporting());
        tracker.feed(b"\x1b[>4;0m");
        assert!(!tracker.modifier_reporting());

        // Kitty push/pop stack.
        tracker.feed(b"\x1b[>1u");
        assert!(tracker.modifier_reporting());
        tracker.feed(b"\x1b[<u");
        assert!(!tracker.modifier_reporting());
    }
}
