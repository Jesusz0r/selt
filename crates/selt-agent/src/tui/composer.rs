//! Multiline composer editing & cursor geometry helpers (`v0.1.80:tui/app.ts`).

use crate::tui::text::char_display_width;

pub fn char_to_byte(s: &str, char_idx: usize) -> usize {
    s.char_indices()
        .nth(char_idx)
        .map(|(b, _)| b)
        .unwrap_or(s.len())
}

/// Move cursor to start of the current line (after previous `\n`, or 0).
pub fn line_start(s: &str, cursor_chars: usize) -> usize {
    let chars: Vec<char> = s.chars().collect();
    let mut i = cursor_chars.min(chars.len());
    while i > 0 && chars[i - 1] != '\n' {
        i -= 1;
    }
    i
}

/// Move cursor to end of the current line (before next `\n`, or `len`).
pub fn line_end(s: &str, cursor_chars: usize) -> usize {
    let chars: Vec<char> = s.chars().collect();
    let mut i = cursor_chars.min(chars.len());
    while i < chars.len() && chars[i] != '\n' {
        i += 1;
    }
    i
}

/// Move cursor one word left (`Alt+B` / `Ctrl+Left` / `Alt+Left`).
pub fn word_left(s: &str, cursor_chars: usize) -> usize {
    let chars: Vec<char> = s.chars().collect();
    let mut i = cursor_chars.min(chars.len());
    while i > 0 && chars[i - 1].is_whitespace() {
        i -= 1;
    }
    while i > 0 && !chars[i - 1].is_whitespace() {
        i -= 1;
    }
    i
}

/// Move cursor one word right (`Alt+F` / `Ctrl+Right` / `Alt+Right`).
pub fn word_right(s: &str, cursor_chars: usize) -> usize {
    let chars: Vec<char> = s.chars().collect();
    let mut i = cursor_chars.min(chars.len());
    while i < chars.len() && chars[i].is_whitespace() {
        i += 1;
    }
    while i < chars.len() && !chars[i].is_whitespace() {
        i += 1;
    }
    i
}

/// Delete from cursor to end of current line (`Ctrl+K`), or delete `\n` if already at line end.
pub fn kill_to_line_end(s: &mut String, cursor_chars: usize) -> bool {
    let end = line_end(s, cursor_chars);
    let target = if end == cursor_chars {
        let len = s.chars().count();
        (cursor_chars + 1).min(len)
    } else {
        end
    };
    if target <= cursor_chars {
        return false;
    }
    let b0 = char_to_byte(s, cursor_chars);
    let b1 = char_to_byte(s, target);
    s.drain(b0..b1);
    true
}

/// Delete from start of current line to cursor (`Ctrl+U`).
pub fn kill_to_line_start(s: &mut String, cursor_chars: &mut usize) -> bool {
    let start = line_start(s, *cursor_chars);
    if start >= *cursor_chars {
        return false;
    }
    let b0 = char_to_byte(s, start);
    let b1 = char_to_byte(s, *cursor_chars);
    s.drain(b0..b1);
    *cursor_chars = start;
    true
}

/// Delete previous word (`Ctrl+W` / `Alt+Backspace`).
pub fn delete_word_left(s: &mut String, cursor_chars: &mut usize) -> bool {
    let target = word_left(s, *cursor_chars);
    if target >= *cursor_chars {
        return false;
    }
    let b0 = char_to_byte(s, target);
    let b1 = char_to_byte(s, *cursor_chars);
    s.drain(b0..b1);
    *cursor_chars = target;
    true
}

/// Delete next word (`Alt+D` / `Alt+Delete`).
pub fn delete_word_right(s: &mut String, cursor_chars: usize) -> bool {
    let target = word_right(s, cursor_chars);
    if target <= cursor_chars {
        return false;
    }
    let b0 = char_to_byte(s, cursor_chars);
    let b1 = char_to_byte(s, target);
    s.drain(b0..b1);
    true
}

/// Attempt vertical cursor navigation within a multiline draft (`Up`/`Down`).
/// Returns `Some(new_cursor_chars)` if movement stayed within the multiline draft, or `None`
/// if cursor was already on the first/last line (allowing history navigation).
pub fn move_vertical(s: &str, cursor_chars: usize, delta_lines: isize) -> Option<usize> {
    if !s.contains('\n') {
        return None;
    }
    let cur_start = line_start(s, cursor_chars);
    let col = cursor_chars - cur_start;
    if delta_lines < 0 {
        if cur_start == 0 {
            return None;
        }
        let prev_end = cur_start - 1;
        let prev_start = line_start(s, prev_end);
        let prev_len = prev_end - prev_start;
        Some(prev_start + col.min(prev_len))
    } else {
        let cur_end = line_end(s, cursor_chars);
        let total = s.chars().count();
        if cur_end >= total {
            return None;
        }
        let next_start = cur_end + 1;
        let next_end = line_end(s, next_start);
        let next_len = next_end - next_start;
        Some(next_start + col.min(next_len))
    }
}

/// Wrap composer text into display lines of at most `inner_width` cells and compute
/// the `(row_idx, col_offset)` of `cursor_chars` within those wrapped lines.
pub fn wrap_composer_with_cursor(
    text: &str,
    cursor_chars: usize,
    inner_width: usize,
) -> (Vec<String>, usize, usize) {
    let max_w = inner_width.max(8);
    let mut rows: Vec<String> = Vec::new();
    let mut cur = String::new();
    let mut cur_cols = 0usize;
    let mut cursor_row = 0usize;
    let mut cursor_col = 0usize;
    let mut found_cursor = false;

    for (idx, ch) in text.chars().enumerate() {
        if idx == cursor_chars {
            cursor_row = rows.len();
            cursor_col = cur_cols;
            found_cursor = true;
        }
        if ch == '\n' {
            rows.push(std::mem::take(&mut cur));
            cur_cols = 0;
            continue;
        }
        let w = if ch == '\t' {
            2
        } else {
            char_display_width(ch)
        };
        if cur_cols + w > max_w && !cur.is_empty() {
            rows.push(std::mem::take(&mut cur));
            cur_cols = 0;
        }
        if ch == '\t' {
            cur.push_str("  ");
        } else {
            cur.push(ch);
        }
        cur_cols += w;
    }
    if !found_cursor {
        cursor_row = rows.len();
        cursor_col = cur_cols;
    }
    rows.push(cur);
    (rows, cursor_row, cursor_col)
}
