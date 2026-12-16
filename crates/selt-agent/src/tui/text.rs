//! TUI text primitives (`v0.1.80:agent-core/tui-text.ts` + `tui/transcript.ts`):
//! terminal escape sanitization, ANSI-aware truncation, display-cell width,
//! lightweight markdown rendering with OSC 8 links, paste normalization,
//! and `@file` mention detection.

use std::path::Path;

use ignore::WalkBuilder;

pub const EMPTY_STATE_LINES: [&str; 2] = [
    "⌖  Type a task and press Enter — the agent runs in this terminal.",
    "   @ file  ·  / command  ·  /help lists keys  ·  /login  /models",
];

const RESET: &str = "\x1b[0m";
const DIM: &str = "\x1b[90m";
const BOLD: &str = "\x1b[1m";
const ITALIC: &str = "\x1b[3m";
const AMBER_BOLD: &str = "\x1b[1;33m";
const CYAN: &str = "\x1b[36m";

/// Strip untrusted ESC/CSI/OSC/DCS/C1 escape sequences and control characters `< 0x20`
/// (preserving `\n` and `\t`) so model/tool output cannot inject raw TTY escapes.
pub fn sanitize_terminal_text(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut chars = raw.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\x1b' {
            match chars.peek().copied() {
                Some('[') => {
                    chars.next();
                    // CSI: parameter bytes 0x30..=0x3f, intermediate 0x20..=0x2f, final 0x40..=0x7e
                    for c in chars.by_ref() {
                        if ('@'..='~').contains(&c) {
                            break;
                        }
                    }
                }
                Some(']') | Some('P') | Some('_') | Some('^') | Some('X') => {
                    chars.next();
                    // OSC / DCS / APC / PM / SOS terminated by BEL or ST (ESC \)
                    let mut prev_esc = false;
                    for c in chars.by_ref() {
                        if c == '\x07' || (prev_esc && c == '\\') {
                            break;
                        }
                        prev_esc = c == '\x1b';
                    }
                }
                Some(_) => {
                    chars.next();
                }
                None => {}
            }
            continue;
        }
        let code = ch as u32;
        if (0x80..=0x9f).contains(&code) {
            continue;
        }
        if ch == '\n' || ch == '\t' || (code >= 0x20 && code != 0x7f) {
            out.push(ch);
        }
    }
    out
}

/// Normalize pasted terminal text: collapse `\r\n`, `\n\r`, and lone `\r` to `\n`,
/// and strip control characters `< 0x20` except `\t` and `\n`.
pub fn normalize_paste_text(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut chars = raw.chars().peekable();
    while let Some(ch) = chars.next() {
        match ch {
            '\r' => {
                if chars.peek() == Some(&'\n') {
                    chars.next();
                }
                out.push('\n');
            }
            '\n' => {
                if chars.peek() == Some(&'\r') {
                    chars.next();
                }
                out.push('\n');
            }
            '\t' => out.push('\t'),
            c if (c as u32) >= 0x20 && c != '\x7f' => out.push(c),
            _ => {}
        }
    }
    out
}

/// Approximate terminal cell width for a single Unicode scalar (0 for combining, 2 for wide/CJK/emoji).
pub fn char_display_width(ch: char) -> usize {
    let cp = ch as u32;
    if cp < 0x20 || cp == 0x7f || (0x0300..=0x036f).contains(&cp) || cp == 0x200d || cp == 0xfe0f {
        return 0;
    }
    let wide = (0x1100..=0x115f).contains(&cp)
        || (0x2329..=0x232a).contains(&cp)
        || (0x2e80..=0xa4cf).contains(&cp)
        || (0xac00..=0xd7a3).contains(&cp)
        || (0xf900..=0xfaff).contains(&cp)
        || (0xfe10..=0xfe6f).contains(&cp)
        || (0xff01..=0xff60).contains(&cp)
        || (0xffe0..=0xffe6).contains(&cp)
        || (0x1f300..=0x1faff).contains(&cp)
        || (0x20000..=0x3fffd).contains(&cp);
    if wide { 2 } else { 1 }
}

/// Measure visible terminal columns of `s`, ignoring ANSI CSI/OSC escape sequences.
pub fn visible_width(s: &str) -> usize {
    let mut cols = 0usize;
    let mut chars = s.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\x1b' {
            match chars.peek().copied() {
                Some('[') => {
                    chars.next();
                    for c in chars.by_ref() {
                        if ('@'..='~').contains(&c) {
                            break;
                        }
                    }
                }
                Some(']') => {
                    chars.next();
                    let mut prev_esc = false;
                    for c in chars.by_ref() {
                        if c == '\x07' || (prev_esc && c == '\\') {
                            break;
                        }
                        prev_esc = c == '\x1b';
                    }
                }
                _ => {}
            }
            continue;
        }
        cols += char_display_width(ch);
    }
    cols
}

/// Truncate an ANSI-styled line to at most `max_cols` visible terminal cells,
/// preserving active escape sequences and closing with `\x1b[0m` if truncated.
pub fn truncate_ansi_line(s: &str, max_cols: usize) -> String {
    if max_cols == 0 {
        return String::new();
    }
    let mut out = String::with_capacity(s.len());
    let mut cols = 0usize;
    let mut saw_ansi = false;
    let mut in_osc8 = false;
    let mut truncated = false;
    let mut chars = s.chars().peekable();

    while let Some(ch) = chars.next() {
        if ch == '\x1b' {
            saw_ansi = true;
            out.push(ch);
            match chars.peek().copied() {
                Some('[') => {
                    out.push(chars.next().unwrap());
                    for c in chars.by_ref() {
                        out.push(c);
                        if ('@'..='~').contains(&c) {
                            break;
                        }
                    }
                }
                Some(']') => {
                    out.push(chars.next().unwrap());
                    let mut osc_body = String::new();
                    let mut prev_esc = false;
                    for c in chars.by_ref() {
                        out.push(c);
                        osc_body.push(c);
                        if c == '\x07' || (prev_esc && c == '\\') {
                            break;
                        }
                        prev_esc = c == '\x1b';
                    }
                    if let Some(rest) = osc_body.strip_prefix("8;;") {
                        let trimmed = rest.trim_end_matches('\x07').trim_end_matches("\x1b\\");
                        in_osc8 = !trimmed.is_empty();
                    }
                }
                _ => {}
            }
            continue;
        }
        let w = char_display_width(ch);
        if cols + w > max_cols {
            truncated = true;
            break;
        }
        out.push(ch);
        cols += w;
    }

    if truncated && in_osc8 {
        out.push_str("\x1b]8;;\x1b\\");
    }
    if truncated && saw_ansi {
        out.push_str(RESET);
    }
    out
}

/// Middle-truncate `s` to `max_cols` visible cells using `…`.
pub fn truncate_middle(s: &str, max_cols: usize) -> String {
    if max_cols == 0 {
        return String::new();
    }
    if visible_width(s) <= max_cols {
        return s.to_string();
    }
    if max_cols == 1 {
        return "…".to_string();
    }
    let head_budget = (max_cols - 1).div_ceil(2);
    let tail_budget = (max_cols - 1) / 2;
    let mut head = String::new();
    let mut h_cols = 0usize;
    for ch in s.chars() {
        let w = char_display_width(ch);
        if h_cols + w > head_budget {
            break;
        }
        head.push(ch);
        h_cols += w;
    }
    let mut tail_rev = Vec::new();
    let mut t_cols = 0usize;
    for ch in s.chars().rev() {
        let w = char_display_width(ch);
        if t_cols + w > tail_budget {
            break;
        }
        tail_rev.push(ch);
        t_cols += w;
    }
    tail_rev.reverse();
    let tail: String = tail_rev.into_iter().collect();
    format!("{head}…{tail}")
}

/// Wrap plain (already sanitized) text to `max_w` terminal columns per line.
pub fn wrap_plain_cols(text: &str, max_w: usize) -> Vec<String> {
    let limit = max_w.max(8);
    let mut out = Vec::new();
    for raw_line in text.split('\n') {
        if raw_line.is_empty() {
            out.push(String::new());
            continue;
        }
        let mut cur = String::new();
        let mut cols = 0usize;
        for ch in raw_line.chars() {
            let w = if ch == '\t' {
                2
            } else {
                char_display_width(ch)
            };
            if cols + w > limit && !cur.is_empty() {
                out.push(std::mem::take(&mut cur));
                cols = 0;
            }
            if ch == '\t' {
                cur.push_str("  ");
            } else {
                cur.push(ch);
            }
            cols += w;
        }
        if !cur.is_empty() {
            out.push(cur);
        }
    }
    if out.is_empty() {
        out.push(String::new());
    }
    out
}

/// Format inline markdown (`**bold**`, `*italic*`, `` `code` ``, and `https://` OSC 8 links).
fn format_inline_md(line: &str) -> String {
    let mut out = String::with_capacity(line.len() + 16);
    let chars: Vec<char> = line.chars().collect();
    let mut i = 0usize;
    while i < chars.len() {
        // Inline code: `...`
        if chars[i] == '`'
            && let Some(end) = chars[i + 1..].iter().position(|&c| c == '`')
        {
            let body: String = chars[i + 1..i + 1 + end].iter().collect();
            out.push_str(CYAN);
            out.push_str(&body);
            out.push_str(RESET);
            i += end + 2;
            continue;
        }
        // Bold: **...**
        if i + 1 < chars.len()
            && chars[i] == '*'
            && chars[i + 1] == '*'
            && let Some(end) = chars[i + 2..].windows(2).position(|w| w == ['*', '*'])
        {
            let body: String = chars[i + 2..i + 2 + end].iter().collect();
            out.push_str(BOLD);
            out.push_str(&body);
            out.push_str(RESET);
            i += end + 4;
            continue;
        }
        // Italic: *...*
        if chars[i] == '*'
            && let Some(end) = chars[i + 1..].iter().position(|&c| c == '*')
            && end > 0
        {
            let body: String = chars[i + 1..i + 1 + end].iter().collect();
            out.push_str(ITALIC);
            out.push_str(&body);
            out.push_str(RESET);
            i += end + 2;
            continue;
        }
        // Markdown link: [label](https://...) -> clickable OSC 8 hyperlink.
        if chars[i] == '['
            && let Some(close_b) = chars[i + 1..].iter().position(|&c| c == ']')
            && chars.get(i + 1 + close_b + 1) == Some(&'(')
            && let Some(close_p) = chars[i + close_b + 3..].iter().position(|&c| c == ')')
        {
            let label: String = chars[i + 1..i + 1 + close_b].iter().collect();
            let url: String = chars[i + close_b + 3..i + close_b + 3 + close_p]
                .iter()
                .collect();
            if !label.is_empty() && (url.starts_with("https://") || url.starts_with("http://")) {
                out.push_str(&format!(
                    "\x1b]8;;{url}\x1b\\{CYAN}{label}{RESET}\x1b]8;;\x1b\\"
                ));
                i = i + close_b + 3 + close_p + 1;
                continue;
            }
        }
        // HTTP(S) URL -> clickable OSC 8 hyperlink.
        if chars[i] == 'h' {
            let rest: String = chars[i..].iter().collect();
            if rest.starts_with("https://") || rest.starts_with("http://") {
                let url_len = rest
                    .chars()
                    .take_while(|c| {
                        !c.is_whitespace() && !matches!(c, ')' | ']' | '>' | '"' | '\'')
                    })
                    .count();
                if url_len > 8 {
                    let url: String = chars[i..i + url_len].iter().collect();
                    out.push_str(&format!(
                        "\x1b]8;;{url}\x1b\\{CYAN}{url}{RESET}\x1b]8;;\x1b\\"
                    ));
                    i += url_len;
                    continue;
                }
            }
        }
        out.push(chars[i]);
        i += 1;
    }
    out
}

/// Render sanitized assistant markdown into wrapped, styled terminal lines.
pub fn render_markdown_lines(raw: &str, max_w: usize) -> Vec<String> {
    let clean = sanitize_terminal_text(raw);
    let limit = max_w.max(12);
    let mut lines = Vec::new();
    let mut in_fence = false;

    for raw_line in clean.split('\n') {
        let trimmed = raw_line.trim_start();
        if let Some(lang) = trimmed.strip_prefix("```") {
            in_fence = !in_fence;
            if in_fence {
                let tag = lang.trim();
                let label = if tag.is_empty() {
                    "───".to_string()
                } else {
                    format!("─── {tag} ───")
                };
                lines.push(format!("{DIM}{label}{RESET}"));
            } else {
                lines.push(format!("{DIM}───{RESET}"));
            }
            continue;
        }
        if in_fence {
            for wrapped in wrap_plain_cols(raw_line, limit.saturating_sub(2)) {
                lines.push(format!("  {CYAN}{wrapped}{RESET}"));
            }
            continue;
        }
        if raw_line.trim().is_empty() {
            lines.push(String::new());
            continue;
        }
        if let Some(rest) = trimmed
            .strip_prefix("### ")
            .or_else(|| trimmed.strip_prefix("## "))
            .or_else(|| trimmed.strip_prefix("# "))
        {
            for wrapped in wrap_plain_cols(rest, limit) {
                lines.push(format!("{AMBER_BOLD}{wrapped}{RESET}"));
            }
            continue;
        }
        if let Some(rest) = trimmed.strip_prefix("> ") {
            for wrapped in wrap_plain_cols(rest, limit.saturating_sub(2)) {
                lines.push(format!("{DIM}│ {RESET}{}", format_inline_md(&wrapped)));
            }
            continue;
        }
        if let Some(rest) = trimmed
            .strip_prefix("- ")
            .or_else(|| trimmed.strip_prefix("* "))
        {
            let indent_len = raw_line.len() - trimmed.len();
            let indent = " ".repeat(indent_len.min(6));
            for (idx, wrapped) in wrap_plain_cols(rest, limit.saturating_sub(indent.len() + 2))
                .into_iter()
                .enumerate()
            {
                let bullet = if idx == 0 { "• " } else { "  " };
                lines.push(format!("{indent}{bullet}{}", format_inline_md(&wrapped)));
            }
            continue;
        }
        for wrapped in wrap_plain_cols(raw_line, limit) {
            lines.push(format_inline_md(&wrapped));
        }
    }
    if lines.is_empty() {
        lines.push(String::new());
    }
    lines
}

/// Detect active `@file` mention immediately preceding `cursor_chars`.
/// Returns `(at_char_index, query_after_at)` when inside an `@...` token.
pub fn file_mention_at(text: &str, cursor_chars: usize) -> Option<(usize, String)> {
    let chars: Vec<char> = text.chars().collect();
    let cur = cursor_chars.min(chars.len());
    let mut start = cur;
    while start > 0 && !chars[start - 1].is_whitespace() {
        start -= 1;
    }
    if start >= cur || chars[start] != '@' {
        return None;
    }
    let query: String = chars[start + 1..cur].iter().collect();
    if query.contains("://") {
        return None;
    }
    Some((start, query))
}

/// List up to `limit` project-relative file paths matching `query` for `@file` completion.
pub fn list_tagged_files(cwd: &Path, query: &str, limit: usize) -> Vec<String> {
    let q = query.trim().to_ascii_lowercase();
    let mut exact = Vec::new();
    let mut fuzzy = Vec::new();
    let walker = WalkBuilder::new(cwd)
        .hidden(false)
        .max_depth(Some(6))
        .build();
    for (visits, entry) in walker.flatten().enumerate() {
        if visits >= 1_000 {
            break;
        }
        let p = entry.path();
        if !p.is_file() {
            continue;
        }
        let Ok(rel) = p.strip_prefix(cwd) else {
            continue;
        };
        let rel_str = rel.to_string_lossy().replace('\\', "/");
        if rel_str.starts_with(".git/") {
            continue;
        }
        let lower = rel_str.to_ascii_lowercase();
        if q.is_empty() || lower.starts_with(&q) || lower.contains(&format!("/{q}")) {
            exact.push(rel_str);
        } else if lower.contains(&q) {
            fuzzy.push(rel_str);
        }
    }
    exact.sort();
    fuzzy.sort();
    exact.extend(fuzzy);
    exact.truncate(limit);
    exact
}

/// Extract `in=<N>` token count from a `[meter] ...` summary line.
pub fn parse_meter_input_tokens(meter: &str) -> Option<u64> {
    let idx = meter.find("in=")?;
    let rest = &meter[idx + 3..];
    let digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
    digits.parse().ok()
}
