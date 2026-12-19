//! Absolute-line transcript selection, ANSI-preserving reverse-video highlight,
//! plain-text extraction, and OSC 52 clipboard encoding for `selt-agent`'s TUI.

use base64::Engine as _;

use crate::tui::text::char_display_width;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct TranscriptPos {
    pub line: usize,
    pub col: usize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TranscriptSelectionMode {
    Char,
    Word,
    Line,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TranscriptSelection {
    pub anchor: TranscriptPos,
    pub focus: TranscriptPos,
    pub mode: TranscriptSelectionMode,
    pub width: usize,
}

impl TranscriptSelection {
    pub fn ordered(&self) -> (TranscriptPos, TranscriptPos) {
        if self.anchor <= self.focus {
            (self.anchor, self.focus)
        } else {
            (self.focus, self.anchor)
        }
    }

    pub fn is_empty(&self) -> bool {
        self.mode == TranscriptSelectionMode::Char && self.anchor == self.focus
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TranscriptViewportMeta {
    pub width: usize,
    pub start: usize,
    pub height: usize,
    pub total: usize,
}

impl TranscriptViewportMeta {
    pub fn max_scroll(&self) -> usize {
        self.total.saturating_sub(self.height)
    }

    pub fn clamp_viewport_pos(&self, row: usize, col: usize) -> Option<TranscriptPos> {
        if self.total == 0 || self.height == 0 {
            return None;
        }
        let max_line = self.total.saturating_sub(1);
        if row >= self.height {
            let bottom_vis = (self.start + self.height).saturating_sub(1).min(max_line);
            return Some(TranscriptPos {
                line: bottom_vis,
                col: usize::MAX / 2,
            });
        }
        let abs_line = (self.start + row).min(max_line);
        Some(TranscriptPos {
            line: abs_line,
            col,
        })
    }
}

/// Strip CSI (`\x1b[...<final>`) and OSC (`\x1b]...\x07` / `\x1b]...\x1b\\`) escape sequences.
pub fn strip_ansi(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = String::with_capacity(input.len());
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == 0x1b && i + 1 < bytes.len() {
            match bytes[i + 1] {
                b'[' => {
                    i += 2;
                    while i < bytes.len() && !(0x40..=0x7e).contains(&bytes[i]) {
                        i += 1;
                    }
                    if i < bytes.len() {
                        i += 1;
                    }
                    continue;
                }
                b']' => {
                    i += 2;
                    while i < bytes.len() {
                        if bytes[i] == 0x07 {
                            i += 1;
                            break;
                        }
                        if bytes[i] == 0x1b && i + 1 < bytes.len() && bytes[i + 1] == b'\\' {
                            i += 2;
                            break;
                        }
                        i += 1;
                    }
                    continue;
                }
                _ => {
                    i += 1;
                    if let Some(ch) = input[i..].chars().next() {
                        i += ch.len_utf8();
                    }
                    continue;
                }
            }
        }
        let ch = input[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn is_word_char(ch: char) -> bool {
    ch.is_alphanumeric() || matches!(ch, '_' | '-' | '.' | '/' | ':')
}

fn display_width(s: &str) -> usize {
    s.chars().map(char_display_width).sum()
}

pub fn word_bounds_at(plain: &str, target_col: usize) -> (usize, usize) {
    let chars: Vec<(usize, usize, char)> = {
        let mut out = Vec::new();
        let mut col = 0usize;
        for ch in plain.chars() {
            let w = char_display_width(ch);
            if w == 0 {
                // Combining marks / VS16 / ZWJ attach to the preceding base cell.
                continue;
            }
            out.push((col, col + w, ch));
            col += w;
        }
        out
    };
    if chars.is_empty() {
        return (0, 0);
    }
    let idx = chars
        .iter()
        .position(|&(s, e, _)| target_col >= s && target_col < e)
        .unwrap_or(chars.len() - 1);
    let target_is_word = is_word_char(chars[idx].2);
    let mut start = idx;
    while start > 0 && is_word_char(chars[start - 1].2) == target_is_word {
        start -= 1;
    }
    let mut end = idx;
    while end + 1 < chars.len() && is_word_char(chars[end + 1].2) == target_is_word {
        end += 1;
    }
    (chars[start].0, chars[end].1)
}

/// Returns the half-open visible column range `[start_col, end_col_excl)` selected on `line_idx`.
pub fn selection_range_on_line(
    sel: &TranscriptSelection,
    line_idx: usize,
    plain_line: &str,
) -> Option<(usize, usize)> {
    if sel.is_empty() {
        return None;
    }
    let (start, end) = sel.ordered();
    if line_idx < start.line || line_idx > end.line {
        return None;
    }
    let line_w = display_width(plain_line);
    if line_w == 0 {
        return None;
    }
    match sel.mode {
        TranscriptSelectionMode::Line => Some((0, line_w)),
        TranscriptSelectionMode::Word => {
            let sc = if line_idx == start.line {
                word_bounds_at(plain_line, start.col).0
            } else {
                0
            };
            let ec = if line_idx == end.line {
                word_bounds_at(plain_line, end.col).1
            } else {
                line_w
            };
            (sc < ec).then_some((sc, ec.min(line_w)))
        }
        TranscriptSelectionMode::Char => {
            let sc = if line_idx == start.line {
                start.col.min(line_w)
            } else {
                0
            };
            let ec = if line_idx == end.line {
                end.col.min(line_w)
            } else {
                line_w
            };
            (sc < ec).then_some((sc, ec))
        }
    }
}

fn slice_by_display_cols(plain: &str, start_col: usize, end_col_excl: usize) -> String {
    let mut out = String::new();
    let mut col = 0usize;
    let mut last_included = false;
    for ch in plain.chars() {
        let w = char_display_width(ch);
        if w == 0 {
            if last_included {
                out.push(ch);
            }
            continue;
        }
        let next = col + w;
        let include = next > start_col && col < end_col_excl;
        if include {
            out.push(ch);
        }
        last_included = include;
        col = next;
        if col >= end_col_excl && !include {
            break;
        }
    }
    out
}

/// Apply reverse-video (`\x1b[7m` .. `\x1b[27m`) over visible columns `[start_col, end_col_excl)`
/// while preserving all ANSI CSI/OSC sequences in `ansi_line`.
pub fn highlight_ansi_range(ansi_line: &str, start_col: usize, end_col_excl: usize) -> String {
    if start_col >= end_col_excl {
        return ansi_line.to_string();
    }
    let bytes = ansi_line.as_bytes();
    let mut out = String::with_capacity(ansi_line.len() + 16);
    let mut i = 0usize;
    let mut col = 0usize;
    let mut active = false;

    while i < bytes.len() {
        if bytes[i] == 0x1b && i + 1 < bytes.len() {
            let esc_start = i;
            match bytes[i + 1] {
                b'[' => {
                    i += 2;
                    while i < bytes.len() && !(0x40..=0x7e).contains(&bytes[i]) {
                        i += 1;
                    }
                    if i < bytes.len() {
                        i += 1;
                    }
                    let seq = &ansi_line[esc_start..i];
                    out.push_str(seq);
                    // Re-apply reverse-video if an SGR reset occurred inside the highlight span.
                    if active && seq.ends_with('m') {
                        out.push_str("\x1b[7m");
                    }
                    continue;
                }
                b']' => {
                    i += 2;
                    while i < bytes.len() {
                        if bytes[i] == 0x07 {
                            i += 1;
                            break;
                        }
                        if bytes[i] == 0x1b && i + 1 < bytes.len() && bytes[i + 1] == b'\\' {
                            i += 2;
                            break;
                        }
                        i += 1;
                    }
                    out.push_str(&ansi_line[esc_start..i]);
                    continue;
                }
                _ => {
                    i += 1;
                    if let Some(ch) = ansi_line[i..].chars().next() {
                        i += ch.len_utf8();
                    }
                    out.push_str(&ansi_line[esc_start..i]);
                    continue;
                }
            }
        }
        let ch = ansi_line[i..].chars().next().unwrap();
        let w = char_display_width(ch);
        let in_span = if w == 0 {
            active
        } else {
            (col >= start_col && col < end_col_excl) || (col < start_col && col + w > start_col)
        };
        if in_span && !active {
            out.push_str("\x1b[7m");
            active = true;
        } else if !in_span && active {
            out.push_str("\x1b[27m");
            active = false;
        }
        out.push(ch);
        col += w;
        i += ch.len_utf8();
    }
    if active {
        out.push_str("\x1b[27m");
    }
    out
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum LineWrapKind {
    #[default]
    Hard,
    SoftSpace,
    SoftDirect,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RenderedTranscriptLine {
    pub text: String,
    pub wrap_kind: LineWrapKind,
    pub continuation_prefix_cols: usize,
}

impl RenderedTranscriptLine {
    pub fn hard(text: String) -> Self {
        Self {
            text,
            wrap_kind: LineWrapKind::Hard,
            continuation_prefix_cols: 0,
        }
    }
}

/// Extract clean plain text across all transcript lines covered by `sel`, rejoining
/// soft-wrapped lines into logical paragraphs and stripping continuation prefixes.
pub fn extract_selected_text_with_wraps(
    lines: &[RenderedTranscriptLine],
    sel: &TranscriptSelection,
) -> Option<String> {
    if sel.is_empty() || lines.is_empty() {
        return None;
    }
    let (start, end) = sel.ordered();
    let last_idx = lines.len() - 1;
    let from = start.line.min(last_idx);
    let to = end.line.min(last_idx);
    let mut out = String::new();
    let mut pending_wrap: Option<LineWrapKind> = None;

    for (idx, line) in lines.iter().enumerate().take(to + 1).skip(from) {
        let plain = strip_ansi(&line.text);
        let line_w = display_width(&plain);
        let mut piece_owned = String::new();
        let mut reached_eol = false;
        if let Some((mut sc, ec)) = selection_range_on_line(sel, idx, &plain) {
            if pending_wrap.is_some_and(|w| w != LineWrapKind::Hard)
                && sc == 0
                && line.continuation_prefix_cols > 0
            {
                sc = line.continuation_prefix_cols.min(ec);
            }
            piece_owned = slice_by_display_cols(&plain, sc, ec).trim_end().to_string();
            reached_eol = ec >= line_w;
        }
        match pending_wrap {
            None => {}
            Some(LineWrapKind::Hard) => out.push('\n'),
            Some(LineWrapKind::SoftSpace) => {
                if !piece_owned.is_empty() && !out.is_empty() && !out.ends_with([' ', '\n']) {
                    out.push(' ');
                }
            }
            Some(LineWrapKind::SoftDirect) => {}
        }
        out.push_str(&piece_owned);
        pending_wrap = if idx < to {
            Some(if reached_eol {
                line.wrap_kind
            } else {
                LineWrapKind::Hard
            })
        } else {
            None
        };
    }
    let trimmed = out.trim_end_matches('\n');
    (!trimmed.is_empty()).then(|| trimmed.to_string())
}

/// Extract clean plain text across all transcript lines covered by `sel`.
pub fn extract_selected_text(ansi_lines: &[String], sel: &TranscriptSelection) -> Option<String> {
    let wrapped: Vec<RenderedTranscriptLine> = ansi_lines
        .iter()
        .cloned()
        .map(RenderedTranscriptLine::hard)
        .collect();
    extract_selected_text_with_wraps(&wrapped, sel)
}

/// Encode `text` into an OSC 52 clipboard write escape sequence (`\x1b]52;c;<base64>\x07`).
pub fn osc52_copy_sequence(text: &str) -> String {
    let encoded = base64::engine::general_purpose::STANDARD.encode(text.as_bytes());
    format!("\x1b]52;c;{encoded}\x07")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extracts_multi_line_selection_across_ansi_and_scroll() {
        let lines = vec![
            "\x1b[1mLine zero\x1b[0m alpha".to_string(),
            "  \x1b[36mLine one\x1b[0m beta  ".to_string(),
            "Line two gamma".to_string(),
        ];
        let sel = TranscriptSelection {
            anchor: TranscriptPos { line: 0, col: 5 },
            focus: TranscriptPos { line: 2, col: 8 },
            mode: TranscriptSelectionMode::Char,
            width: 80,
        };
        let copied = extract_selected_text(&lines, &sel).unwrap();
        assert_eq!(copied, "zero alpha\n  Line one beta\nLine two");

        let rev = TranscriptSelection {
            anchor: sel.focus,
            focus: sel.anchor,
            ..sel
        };
        assert_eq!(extract_selected_text(&lines, &rev).unwrap(), copied);
    }

    #[test]
    fn word_and_line_selection_and_highlight_preserve_ansi() {
        let lines = vec!["\x1b[32mhello\x1b[0m foo_bar baz".to_string()];
        let word_sel = TranscriptSelection {
            anchor: TranscriptPos { line: 0, col: 8 },
            focus: TranscriptPos { line: 0, col: 8 },
            mode: TranscriptSelectionMode::Word,
            width: 80,
        };
        assert_eq!(
            extract_selected_text(&lines, &word_sel).as_deref(),
            Some("foo_bar")
        );

        let highlighted = highlight_ansi_range(&lines[0], 0, 10);
        assert!(highlighted.contains("\x1b[7m"));
        assert!(highlighted.contains("\x1b[27m"));
        assert_eq!(strip_ansi(&highlighted), "hello foo_bar baz");
    }

    #[test]
    fn osc52_encodes_utf8_cleanly() {
        let seq = osc52_copy_sequence("hola áéíóú");
        assert!(seq.starts_with("\x1b]52;c;"));
        assert!(seq.ends_with('\x07'));
    }

    #[test]
    fn combining_marks_and_esc_multibyte_preserve_boundaries() {
        // Decomposed `e` + combining acute accent (`\u{0301}`) occupies 1 display cell.
        let decomposed = "cafe\u{0301} ok";
        assert_eq!(word_bounds_at(decomposed, 1), (0, 4));
        assert_eq!(slice_by_display_cols(decomposed, 0, 4), "cafe\u{0301}");

        let hl = highlight_ansi_range(decomposed, 0, 4);
        assert_eq!(strip_ansi(&hl), decomposed);
        assert!(hl.contains("\x1b[7mcafe\u{0301}\x1b[27m"));

        // ESC followed by a multibyte UTF-8 char must not panic on char boundary.
        let weird = "\x1béok";
        assert_eq!(strip_ansi(weird), "ok");
        assert_eq!(strip_ansi(&highlight_ansi_range(weird, 0, 2)), "ok");
    }

    #[test]
    fn extract_selected_text_with_wraps_rejoins_paragraphs_and_urls() {
        let lines = vec![
            RenderedTranscriptLine {
                text: "First line of".to_string(),
                wrap_kind: LineWrapKind::SoftSpace,
                continuation_prefix_cols: 0,
            },
            RenderedTranscriptLine {
                text: "  a wrapped paragraph.".to_string(),
                wrap_kind: LineWrapKind::Hard,
                continuation_prefix_cols: 2,
            },
            RenderedTranscriptLine::hard(String::new()),
            RenderedTranscriptLine {
                text: "https://example.com/".to_string(),
                wrap_kind: LineWrapKind::SoftDirect,
                continuation_prefix_cols: 0,
            },
            RenderedTranscriptLine {
                text: "very-long-path".to_string(),
                wrap_kind: LineWrapKind::Hard,
                continuation_prefix_cols: 0,
            },
        ];
        let sel = TranscriptSelection {
            anchor: TranscriptPos { line: 0, col: 0 },
            focus: TranscriptPos { line: 4, col: 14 },
            mode: TranscriptSelectionMode::Char,
            width: 40,
        };
        assert_eq!(
            extract_selected_text_with_wraps(&lines, &sel).as_deref(),
            Some("First line of a wrapped paragraph.\n\nhttps://example.com/very-long-path")
        );
    }
}
