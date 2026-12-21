//! TUI text primitives (`v0.1.80:agent-core/tui-text.ts` + `tui/transcript.ts`):
//! terminal escape sanitization, ANSI-aware truncation, display-cell width,
//! lightweight markdown rendering with OSC 8 links, paste normalization,
//! and `@file` mention detection.

use std::ffi::OsStr;
use std::path::Path;

use ignore::WalkBuilder;

use crate::tui::selection::{LineWrapKind, RenderedTranscriptLine};

pub const EMPTY_STATE_LINES: [&str; 2] = [
    "⌖  Type a task and press Enter — the agent runs in this terminal.",
    "   @ file  ·  / command  ·  /help lists keys  ·  /login  /models",
];

const RESET: &str = "\x1b[0m";
const DIM: &str = "\x1b[90m";
const BOLD: &str = "\x1b[1m";
const ITALIC: &str = "\x1b[3m";
const UNDERLINE: &str = "\x1b[4m";
const STRIKE: &str = "\x1b[9m";
const AMBER_BOLD: &str = "\x1b[1;33m";
const CYAN: &str = "\x1b[36m";
const CYAN_BOLD: &str = "\x1b[1;36m";
const GREEN: &str = "\x1b[32m";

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

const HTTPS_PREFIX: [char; 8] = ['h', 't', 't', 'p', 's', ':', '/', '/'];
const HTTP_PREFIX: [char; 7] = ['h', 't', 't', 'p', ':', '/', '/'];

const FILE_LINK_KNOWN_EXTENSIONS: &[&str] = &[
    "ts", "tsx", "js", "jsx", "mjs", "cjs", "rs", "py", "go", "java", "c", "cpp", "cc", "cxx", "h",
    "hpp", "cs", "rb", "php", "swift", "kt", "scala", "sh", "bash", "zsh", "fish", "ps1", "bat",
    "cmd", "json", "jsonl", "json5", "yaml", "yml", "toml", "html", "htm", "css", "scss", "sass",
    "less", "sql", "md", "markdown", "mdx", "txt", "xml", "svg", "env", "lock", "vue", "svelte",
    "astro", "graphql", "gql", "proto", "ini", "cfg", "conf", "diff", "patch", "log", "csv", "tsv",
    "png", "jpg", "jpeg", "gif", "webp", "pdf",
];

const FILE_LINK_KNOWN_FILENAMES: &[&str] = &[
    "dockerfile",
    "makefile",
    "gemfile",
    "rakefile",
    "cmakelists.txt",
    "license",
    "licence",
    "readme",
    ".gitignore",
    ".gitattributes",
    ".editorconfig",
    ".env",
    ".npmrc",
    ".prettierrc",
    ".eslintrc",
    "cargo.toml",
    "cargo.lock",
    "package.json",
    "pnpm-lock.yaml",
    "tsconfig.json",
];

fn percent_encode_query_value(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len() + 16);
    for b in raw.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

fn strip_file_target_suffix(raw: &str) -> &str {
    let mut s = raw;
    if let Some(hash) = s.find('#') {
        s = &s[..hash];
    }
    if s.ends_with(')')
        && let Some(open) = s.rfind('(')
    {
        let inside = &s[open + 1..s.len() - 1];
        let mut parts = inside.split(',');
        if let Some(line) = parts.next()
            && !line.trim().is_empty()
            && line.trim().bytes().all(|b| b.is_ascii_digit())
            && parts.next().is_none_or(|c| {
                !c.trim().is_empty() && c.trim().bytes().all(|b| b.is_ascii_digit())
            })
            && parts.next().is_none()
        {
            s = &s[..open];
        }
    }
    let parts: Vec<&str> = s.rsplitn(3, ':').collect();
    if parts.len() >= 2 && !parts[0].is_empty() && parts[0].bytes().all(|b| b.is_ascii_digit()) {
        if parts.len() == 3 && !parts[1].is_empty() && parts[1].bytes().all(|b| b.is_ascii_digit())
        {
            return parts[2];
        }
        return &s[..s.len() - parts[0].len() - 1];
    }
    s
}

fn looks_like_file_link_target(raw: &str) -> bool {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed.starts_with('#')
        || trimmed.bytes().any(|b| b < 0x20 || b == 0x7f)
        || trimmed.chars().any(char::is_whitespace)
    {
        return false;
    }
    let path_part = if let Some(scheme_pos) = trimmed.find("://") {
        let scheme = &trimmed[..scheme_pos];
        if !scheme.eq_ignore_ascii_case("file") {
            return false;
        }
        &trimmed["file://".len()..]
    } else if let Some(colon) = trimmed.find(':') {
        // Reject non-file URI schemes such as `mailto:` or `javascript:`.
        let prefix = &trimmed[..colon];
        if prefix.len() > 1
            && prefix
                .bytes()
                .all(|b| b.is_ascii_alphabetic() || matches!(b, b'+' | b'-' | b'.'))
            && !prefix.contains('/')
            && !prefix.contains('\\')
            && !trimmed[colon + 1..]
                .chars()
                .next()
                .is_some_and(|c| c.is_ascii_digit())
        {
            return false;
        }
        trimmed
    } else {
        trimmed
    };
    let clean = strip_file_target_suffix(path_part);
    let base_name = clean.rsplit(['/', '\\']).next().unwrap_or("");
    if base_name.is_empty() {
        return false;
    }
    let ext = base_name
        .rfind('.')
        .filter(|&dot| dot > 0)
        .map(|dot| &base_name[dot + 1..])
        .unwrap_or("");
    let has_dir = clean.contains('/') || clean.contains('\\');
    (!ext.is_empty()
        && FILE_LINK_KNOWN_EXTENSIONS
            .iter()
            .any(|known| ext.eq_ignore_ascii_case(known)))
        || FILE_LINK_KNOWN_FILENAMES
            .iter()
            .any(|known| base_name.eq_ignore_ascii_case(known))
        || (has_dir
            && (1..=10).contains(&ext.len())
            && ext.bytes().all(|b| b.is_ascii_alphanumeric()))
}

fn selt_file_osc8_uri(target: &str) -> String {
    format!(
        "file://selt.local/?target={}",
        percent_encode_query_value(target.trim())
    )
}

fn is_escaped(chars: &[char], i: usize) -> bool {
    let mut backslashes = 0usize;
    let mut j = i;
    while j > 0 && chars[j - 1] == '\\' {
        backslashes += 1;
        j -= 1;
    }
    backslashes % 2 == 1
}

fn find_closing_single_dollar(chars: &[char], start: usize) -> Option<usize> {
    let mut k = start;
    while k < chars.len() {
        if chars[k] == '\\' {
            k += 2;
            continue;
        }
        if chars[k] == '`' {
            return None;
        }
        if chars[k] == '$' {
            return Some(k - start);
        }
        k += 1;
    }
    None
}

fn find_double_dollar_close(chars: &[char], start: usize) -> Option<usize> {
    let mut k = start;
    while k + 1 < chars.len() {
        if chars[k] == '\\' {
            k += 2;
            continue;
        }
        if chars[k] == '`' {
            return None;
        }
        if chars[k] == '$' && chars[k + 1] == '$' {
            return Some(k - start);
        }
        k += 1;
    }
    None
}

fn inline_dollar_span_len(chars: &[char], i: usize) -> Option<usize> {
    if chars[i] != '$' {
        return None;
    }
    if i > 0 && (chars[i - 1].is_alphanumeric() || chars[i - 1] == '$' || is_escaped(chars, i)) {
        return None;
    }
    if !chars
        .get(i + 1)
        .is_some_and(|&c| c != '$' && !c.is_whitespace())
    {
        return None;
    }
    let end = find_closing_single_dollar(chars, i + 1)?;
    if end == 0 || chars[i + end].is_whitespace() {
        return None;
    }
    // Guard against shell expansions such as `$VAR`, `${VAR}`, `$(cmd)`, `$?`, and `$$`.
    if chars
        .get(i + end + 2)
        .is_some_and(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '{' | '(' | '?' | '$'))
    {
        return None;
    }
    let inner_raw: String = chars[i + 1..i + 1 + end].iter().collect();
    super::math::looks_like_inline_dollar_math(&inner_raw).then_some(end)
}

fn is_ascii_word_or_path_sep(c: char) -> bool {
    c.is_ascii_alphanumeric() || matches!(c, '_' | '/' | '\\')
}

fn star_run_len(chars: &[char], start: usize) -> usize {
    chars[start..].iter().take_while(|&&c| c == '*').count()
}

fn is_emphasis_run_opener(chars: &[char], start: usize, run: usize) -> bool {
    if run == 0 || run > 3 || is_escaped(chars, start) {
        return false;
    }
    let prev = start.checked_sub(1).and_then(|idx| chars.get(idx)).copied();
    let Some(&next) = chars.get(start + run) else {
        return false;
    };
    if next.is_whitespace() || next == '*' || prev == Some('*') {
        return false;
    }
    // Guard path globs such as `**/*.rs`, `*/foo`, `*.rs`, and `foo*.toml`.
    if matches!(next, '/' | '\\') {
        return false;
    }
    if next == '.'
        && chars
            .get(start + run + 1)
            .is_some_and(|c| c.is_ascii_alphanumeric())
    {
        return false;
    }
    // Guard intra-word globs and arithmetic (e.g., `src/**/*.rs`, `2*3*4`, `2*(x+1)*3`).
    // Uses ASCII alphanumeric so CJK emphasis like `这是**重要**的` stays allowed.
    if prev.is_some_and(is_ascii_word_or_path_sep)
        && (is_ascii_word_or_path_sep(next) || matches!(next, '.' | '(' | '[' | '{'))
    {
        return false;
    }
    true
}

fn is_emphasis_run_closer(chars: &[char], pos: usize, run: usize) -> bool {
    let Some(&prev) = pos.checked_sub(1).and_then(|idx| chars.get(idx)) else {
        return false;
    };
    if prev.is_whitespace() || is_escaped(chars, pos) {
        return false;
    }
    if let Some(&next) = chars.get(pos + run) {
        if is_ascii_word_or_path_sep(prev) && is_ascii_word_or_path_sep(next) {
            return false;
        }
        if matches!(prev, '/' | '\\') && next == '.' {
            return false;
        }
        if is_ascii_word_or_path_sep(prev)
            && next == '.'
            && chars
                .get(pos + run + 1)
                .is_some_and(|c| c.is_ascii_alphanumeric())
        {
            return false;
        }
        if matches!(prev, ')' | ']' | '}') && next.is_ascii_alphanumeric() {
            return false;
        }
    }
    true
}

fn find_closing_stars(chars: &[char], start: usize, delim_len: usize) -> Option<usize> {
    let other = match delim_len {
        1 => 2,
        2 => 1,
        _ => 0,
    };
    let mut k = start;
    let mut inner_open = false;
    let mut started_in_triple = false;
    if other > 0 && k < chars.len() && chars[k] == '*' && start > 0 && chars[start - 1] == '*' {
        let rem = star_run_len(chars, k);
        if rem == other {
            inner_open = true;
            started_in_triple = true;
            k += rem;
        }
    }
    let mut fallback: Option<usize> = None;
    while k < chars.len() {
        // Skip inline code spans (single or multi-backtick) so `*` inside backticks does not close emphasis.
        if chars[k] == '`' {
            let tick_len = chars[k..].iter().take_while(|&&c| c == '`').count();
            if let Some(end) = find_closing_backticks(chars, k + tick_len, tick_len) {
                k += tick_len + end + tick_len;
                continue;
            }
            k += tick_len;
            continue;
        }
        // Skip inline LaTeX `\(...\)` and `\[...\]` so `*` inside math does not close emphasis.
        if chars[k] == '\\' && k + 1 < chars.len() && matches!(chars[k + 1], '(' | '[') {
            let close_ch = if chars[k + 1] == '(' { ')' } else { ']' };
            if let Some(end) = chars[k + 2..]
                .windows(2)
                .position(|w| w == ['\\', close_ch])
            {
                k += end + 4;
                continue;
            }
        }
        // Skip escaped characters (e.g., `\*`, `\$`).
        if chars[k] == '\\' {
            k += 2;
            continue;
        }
        // Skip inline `$$...$$` and `$...$` math spans so `*` inside math does not close emphasis.
        if chars[k] == '$' {
            if chars.get(k + 1) == Some(&'$')
                && let Some(end) = find_double_dollar_close(chars, k + 2)
                && end > 0
            {
                let inner_raw: String = chars[k + 2..k + 2 + end].iter().collect();
                if looks_like_inline_double_dollar_math(&inner_raw) {
                    k += end + 4;
                    continue;
                }
            }
            if let Some(end) = inline_dollar_span_len(chars, k) {
                k += end + 2;
                continue;
            }
        }
        if chars[k] == '*' {
            let run = star_run_len(chars, k);
            if run <= 3 && k > start {
                let can_open = is_emphasis_run_opener(chars, k, run);
                let can_close = is_emphasis_run_closer(chars, k, run);
                if delim_len == 3 {
                    if run == 3 && can_close {
                        return Some(k - start);
                    }
                } else if run == 3 && can_close {
                    if inner_open {
                        // Closes the nested span first, then the outer span (e.g. `**bold *italic***`).
                        return Some(k + other - start);
                    }
                    return Some(k - start);
                } else if run == delim_len && can_close {
                    if !inner_open {
                        return Some(k - start);
                    }
                    if !started_in_triple && fallback.is_none() {
                        fallback = Some(k - start);
                    }
                } else if run == other {
                    if inner_open && can_close {
                        inner_open = false;
                    } else if !inner_open && can_open {
                        inner_open = true;
                    }
                }
            }
            k += run;
            continue;
        }
        k += 1;
    }
    fallback
}

fn is_underscore_open_boundary(ch: Option<char>) -> bool {
    match ch {
        None => true,
        Some(c) => {
            c.is_whitespace()
                || matches!(
                    c,
                    '(' | '[' | '{' | '"' | '\'' | '—' | '–' | '«' | '¿' | '¡' | ':' | ';' | ','
                )
        }
    }
}

fn is_underscore_close_boundary(ch: Option<char>) -> bool {
    match ch {
        None => true,
        Some(c) => {
            c.is_whitespace()
                || matches!(
                    c,
                    ')' | ']'
                        | '}'
                        | '"'
                        | '\''
                        | ','
                        | '.'
                        | ';'
                        | ':'
                        | '!'
                        | '?'
                        | '—'
                        | '–'
                        | '»'
                )
        }
    }
}

fn is_common_dunder(inner: &str) -> bool {
    matches!(
        inner,
        "init"
            | "new"
            | "del"
            | "repr"
            | "str"
            | "len"
            | "iter"
            | "next"
            | "call"
            | "enter"
            | "exit"
            | "eq"
            | "ne"
            | "lt"
            | "le"
            | "gt"
            | "ge"
            | "hash"
            | "main"
            | "name"
            | "file"
            | "doc"
            | "dict"
            | "class"
            | "init_subclass"
            | "post_init"
            | "getattr"
            | "setattr"
            | "getitem"
            | "setitem"
            | "contains"
            | "all"
            | "path"
            | "version"
            | "future"
    )
}

fn underscore_run_len(chars: &[char], start: usize) -> usize {
    chars[start..].iter().take_while(|&&c| c == '_').count()
}

fn find_closing_underscores(chars: &[char], start: usize, delim_len: usize) -> Option<usize> {
    let mut k = start;
    while k < chars.len() {
        if chars[k] == '`' {
            let run = chars[k..].iter().take_while(|&&c| c == '`').count();
            if let Some(end) = find_closing_backticks(chars, k + run, run) {
                k = k + run + end + run;
                continue;
            }
        }
        if chars[k] == '\\' {
            k += 2;
            continue;
        }
        if chars[k] == '_' {
            let run = underscore_run_len(chars, k);
            if run == delim_len
                && k > start
                && !chars[k - 1].is_whitespace()
                && !is_escaped(chars, k)
                && is_underscore_close_boundary(chars.get(k + run).copied())
            {
                return Some(k - start);
            }
            k += run;
            continue;
        }
        k += 1;
    }
    None
}

fn find_closing_backticks(chars: &[char], start: usize, tick_len: usize) -> Option<usize> {
    let mut k = start;
    while k < chars.len() {
        if chars[k] == '`' {
            let run = chars[k..].iter().take_while(|&&c| c == '`').count();
            if run == tick_len {
                return Some(k - start);
            }
            k += run;
            continue;
        }
        k += 1;
    }
    None
}

/// Format inline markdown (`**bold**`, `*italic*`, `__bold__`, `_italic_`, `` `code` ``,
/// `~~strike~~`, inline LaTeX math, and clickable OSC 8 web/file links).
pub(super) fn format_inline_md(line: &str) -> String {
    let mut out = String::with_capacity(line.len() + 16);
    let chars: Vec<char> = line.chars().collect();
    let mut i = 0usize;
    while i < chars.len() {
        // Inline code: single or multi-backtick spans (file paths also receive an OSC 8 link).
        if chars[i] == '`' {
            let tick_len = chars[i..].iter().take_while(|&&c| c == '`').count();
            if let Some(end) = find_closing_backticks(&chars, i + tick_len, tick_len) {
                let mut code: String = chars[i + tick_len..i + tick_len + end].iter().collect();
                if code.len() >= 2
                    && code.starts_with(' ')
                    && code.ends_with(' ')
                    && !code.trim().is_empty()
                {
                    code = code[1..code.len() - 1].to_string();
                }
                if looks_like_file_link_target(&code) {
                    let uri = selt_file_osc8_uri(&code);
                    out.push_str(&format!(
                        "\x1b]8;;{uri}\x1b\\{CYAN}{code}{RESET}\x1b]8;;\x1b\\"
                    ));
                } else {
                    out.push_str(CYAN);
                    out.push_str(&code);
                    out.push_str(RESET);
                }
                i += tick_len + end + tick_len;
                continue;
            }
            for _ in 0..tick_len {
                out.push('`');
            }
            i += tick_len;
            continue;
        }
        // Inline LaTeX math: \(...\) or single-line \[...\] embedded mid-line.
        if chars[i] == '\\' && i + 1 < chars.len() && matches!(chars[i + 1], '(' | '[') {
            let close_ch = if chars[i + 1] == '(' { ')' } else { ']' };
            if let Some(end) = chars[i + 2..]
                .windows(2)
                .position(|w| w == ['\\', close_ch])
            {
                let inner_raw: String = chars[i + 2..i + 2 + end].iter().collect();
                let formatted = super::math::format_latex_math(&inner_raw).replace('\n', "; ");
                if !formatted.is_empty() {
                    out.push_str(CYAN);
                    out.push_str(&formatted);
                    out.push_str(RESET);
                }
                i += end + 4;
                continue;
            }
        }
        // Escaped markdown punctuation in prose (e.g. `\$0.0768` -> `$0.0768`, `\*foo\*` -> `*foo*`).
        if chars[i] == '\\'
            && matches!(
                chars.get(i + 1),
                Some('$' | '*' | '_' | '`' | '|' | '~' | '[' | ']' | '\\')
            )
        {
            out.push(chars[i + 1]);
            i += 2;
            continue;
        }
        // Mid-line `$$expr$$` math without leaving stray `$` characters (guarding empty/prose `$$`).
        if i + 1 < chars.len()
            && chars[i] == '$'
            && chars[i + 1] == '$'
            && (i == 0 || chars[i - 1] != '$')
            && !is_escaped(&chars, i)
            && let Some(end) = find_double_dollar_close(&chars, i + 2)
        {
            let inner_raw: String = chars[i + 2..i + 2 + end].iter().collect();
            if looks_like_inline_double_dollar_math(&inner_raw) {
                let formatted = super::math::format_latex_math(&inner_raw).replace('\n', "; ");
                if !formatted.is_empty() {
                    out.push_str(CYAN);
                    out.push_str(&formatted);
                    out.push_str(RESET);
                }
                i += end + 4;
                continue;
            }
        }
        // Inline `$...$` math (strictly guarded so currency like `$5 and $10` stays literal).
        if let Some(end) = inline_dollar_span_len(&chars, i) {
            let inner_raw: String = chars[i + 1..i + 1 + end].iter().collect();
            let formatted = super::math::format_latex_math(&inner_raw).replace('\n', "; ");
            out.push_str(CYAN);
            out.push_str(&formatted);
            out.push_str(RESET);
            i += end + 2;
            continue;
        }
        // Emphasis: ***bold+italic***, **bold**, *italic* (supports nesting; guarded against
        // whitespace, globs, arithmetic, and `*` inside code/math).
        if chars[i] == '*' && (i == 0 || chars[i - 1] != '*') && !is_escaped(&chars, i) {
            let run = star_run_len(&chars, i);
            if run <= 3 && is_emphasis_run_opener(&chars, i, run) {
                let candidate_lens: &[usize] = match run {
                    3 => &[3, 2, 1],
                    2 => &[2],
                    _ => &[1],
                };
                let mut matched = false;
                for &dlen in candidate_lens {
                    if let Some(end) = find_closing_stars(&chars, i + dlen, dlen)
                        && end > 0
                    {
                        let inner_raw: String = chars[i + dlen..i + dlen + end].iter().collect();
                        let prefix = match dlen {
                            3 => "\x1b[1m\x1b[3m",
                            2 => BOLD,
                            _ => ITALIC,
                        };
                        let inner = format_inline_md(&inner_raw)
                            .replace(RESET, &format!("{RESET}{prefix}"));
                        out.push_str(prefix);
                        out.push_str(&inner);
                        out.push_str(RESET);
                        i += dlen + end + dlen;
                        matched = true;
                        break;
                    }
                }
                if matched {
                    continue;
                }
            }
        }
        // Emphasis with underscores: `__bold__` or `_italic_` (strict outer boundaries so
        // `snake_case`, `__init__`, and `${A}_${B}_${C}` stay literal).
        if chars[i] == '_'
            && (i == 0 || chars[i - 1] != '_')
            && !is_escaped(&chars, i)
            && is_underscore_open_boundary(i.checked_sub(1).and_then(|idx| chars.get(idx)).copied())
        {
            let run = underscore_run_len(&chars, i);
            if matches!(run, 1 | 2)
                && chars
                    .get(i + run)
                    .is_some_and(|c| !c.is_whitespace() && *c != '_')
                && let Some(end) = find_closing_underscores(&chars, i + run, run)
                && end > 0
            {
                let inner_raw: String = chars[i + run..i + run + end].iter().collect();
                if run == 2 && is_common_dunder(&inner_raw) {
                    out.push_str("__");
                    out.push_str(&inner_raw);
                    out.push_str("__");
                    i += run + end + run;
                    continue;
                }
                let prefix = if run == 2 { BOLD } else { ITALIC };
                let inner =
                    format_inline_md(&inner_raw).replace(RESET, &format!("{RESET}{prefix}"));
                out.push_str(prefix);
                out.push_str(&inner);
                out.push_str(RESET);
                i += run + end + run;
                continue;
            }
        }
        // Strikethrough: ~~...~~
        if i + 1 < chars.len()
            && chars[i] == '~'
            && chars[i + 1] == '~'
            && let Some(end) = chars[i + 2..].windows(2).position(|w| w == ['~', '~'])
            && end > 0
        {
            let inner_raw: String = chars[i + 2..i + 2 + end].iter().collect();
            let inner = format_inline_md(&inner_raw).replace(RESET, &format!("{RESET}{STRIKE}"));
            out.push_str(STRIKE);
            out.push_str(&inner);
            out.push_str(RESET);
            i += end + 4;
            continue;
        }
        // Markdown link: [label](https://...) or [label](path/to/file.md) -> clickable OSC 8 hyperlink.
        if chars[i] == '['
            && let Some(close_b) = chars[i + 1..].iter().position(|&c| c == ']')
            && !chars[i + 1..i + 1 + close_b].contains(&'[')
            && chars.get(i + 1 + close_b + 1) == Some(&'(')
            && let Some(close_p) = chars[i + close_b + 3..].iter().position(|&c| c == ')')
        {
            let url_slice = &chars[i + close_b + 3..i + close_b + 3 + close_p];
            if close_b > 0 {
                let raw_target: String = url_slice.iter().collect();
                let osc8_uri = if (url_slice.starts_with(&HTTPS_PREFIX)
                    || url_slice.starts_with(&HTTP_PREFIX))
                    && !raw_target.bytes().any(|b| b < 0x20 || b == 0x7f)
                {
                    Some(raw_target)
                } else if looks_like_file_link_target(&raw_target) {
                    Some(selt_file_osc8_uri(&raw_target))
                } else {
                    None
                };
                if let Some(uri) = osc8_uri {
                    let raw_label: String = chars[i + 1..i + 1 + close_b].iter().collect();
                    let label = raw_label
                        .strip_prefix('`')
                        .and_then(|s| s.strip_suffix('`'))
                        .unwrap_or(&raw_label);
                    out.push_str(&format!(
                        "\x1b]8;;{uri}\x1b\\{CYAN}{UNDERLINE}{label}{RESET}\x1b]8;;\x1b\\"
                    ));
                    i = i + close_b + 3 + close_p + 1;
                    continue;
                }
            }
        }
        // HTTP(S) URL -> clickable OSC 8 hyperlink (O(1) prefix check, zero per-'h' alloc).
        if chars[i] == 'h'
            && (chars[i..].starts_with(&HTTPS_PREFIX) || chars[i..].starts_with(&HTTP_PREFIX))
        {
            let url_len = chars[i..]
                .iter()
                .take_while(|&&c| !c.is_whitespace() && !matches!(c, ')' | ']' | '>' | '"' | '\''))
                .count();
            if url_len > 8 {
                let url: String = chars[i..i + url_len].iter().collect();
                out.push_str(&format!(
                    "\x1b]8;;{url}\x1b\\{CYAN}{UNDERLINE}{url}{RESET}\x1b]8;;\x1b\\"
                ));
                i += url_len;
                continue;
            }
        }
        out.push(chars[i]);
        i += 1;
    }
    out
}

pub(super) enum StyledToken {
    Sgr(String),
    Osc8(Option<String>),
    Char(char, usize),
}

pub(super) fn tokenize_ansi(styled: &str) -> Vec<StyledToken> {
    let mut tokens = Vec::with_capacity(styled.len());
    let mut chars = styled.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\x1b' {
            match chars.peek().copied() {
                Some('[') => {
                    let mut seq = String::from("\x1b");
                    seq.push(chars.next().unwrap());
                    for c in chars.by_ref() {
                        seq.push(c);
                        if ('@'..='~').contains(&c) {
                            break;
                        }
                    }
                    tokens.push(StyledToken::Sgr(seq));
                }
                Some(']') => {
                    chars.next();
                    let mut body = String::new();
                    let mut prev_esc = false;
                    for c in chars.by_ref() {
                        if c == '\x07' {
                            break;
                        }
                        if prev_esc && c == '\\' {
                            body.pop();
                            break;
                        }
                        prev_esc = c == '\x1b';
                        body.push(c);
                    }
                    if let Some(url) = body.strip_prefix("8;;") {
                        if url.is_empty() {
                            tokens.push(StyledToken::Osc8(None));
                        } else {
                            tokens.push(StyledToken::Osc8(Some(url.to_string())));
                        }
                    }
                }
                _ => {}
            }
            continue;
        }
        if ch == '\t' {
            tokens.push(StyledToken::Char(' ', 1));
            tokens.push(StyledToken::Char(' ', 1));
        } else {
            tokens.push(StyledToken::Char(ch, char_display_width(ch)));
        }
    }
    tokens
}

pub(super) fn close_active_styles(
    line: &mut String,
    active_sgr: &[String],
    active_osc8: &Option<String>,
) {
    if !active_sgr.is_empty() {
        line.push_str(RESET);
    }
    if active_osc8.is_some() {
        line.push_str("\x1b]8;;\x1b\\");
    }
}

pub(super) fn reopen_active_styles(
    line: &mut String,
    active_sgr: &[String],
    active_osc8: &Option<String>,
) {
    if let Some(url) = active_osc8 {
        line.push_str("\x1b]8;;");
        line.push_str(url);
        line.push_str("\x1b\\");
    }
    for sgr in active_sgr {
        line.push_str(sgr);
    }
}

/// Word-wrap an already ANSI/OSC8-styled single line to `max_w` visible columns,
/// closing and reopening active SGR and OSC 8 spans across wrapped lines.
pub fn wrap_ansi_cols_with_meta(styled: &str, max_w: usize) -> Vec<(String, LineWrapKind)> {
    wrap_ansi_cols_inner(styled, max_w.max(8), true)
}

pub(super) fn wrap_ansi_cols_inner(
    styled: &str,
    limit: usize,
    preserve_first_leading_space: bool,
) -> Vec<(String, LineWrapKind)> {
    let limit = limit.max(1);
    if styled.is_empty() {
        return vec![(String::new(), LineWrapKind::Hard)];
    }
    if visible_width(styled) <= limit {
        return vec![(styled.to_string(), LineWrapKind::Hard)];
    }

    let tokens = tokenize_ansi(styled);
    let mut lines: Vec<(String, LineWrapKind)> = Vec::new();
    let mut cur = String::new();
    let mut cols = 0usize;
    let mut active_sgr: Vec<String> = Vec::new();
    let mut active_osc8: Option<String> = None;

    let mut i = 0usize;
    while i < tokens.len() {
        match &tokens[i] {
            StyledToken::Sgr(seq) => {
                cur.push_str(seq);
                if seq == RESET || seq == "\x1b[m" {
                    active_sgr.clear();
                } else {
                    active_sgr.push(seq.clone());
                }
                i += 1;
            }
            StyledToken::Osc8(opt_url) => {
                match opt_url {
                    Some(url) => {
                        cur.push_str("\x1b]8;;");
                        cur.push_str(url);
                        cur.push_str("\x1b\\");
                        active_osc8 = Some(url.clone());
                    }
                    None => {
                        cur.push_str("\x1b]8;;\x1b\\");
                        active_osc8 = None;
                    }
                }
                i += 1;
            }
            StyledToken::Char(ch, w) if *ch == ' ' => {
                if cols == 0 {
                    // Preserve leading indentation only on the very first line of the paragraph.
                    if preserve_first_leading_space && lines.is_empty() && cols + *w <= limit {
                        cur.push(' ');
                        cols += *w;
                    }
                    i += 1;
                    continue;
                }
                if cols + *w <= limit {
                    cur.push(' ');
                    cols += *w;
                    i += 1;
                } else {
                    close_active_styles(&mut cur, &active_sgr, &active_osc8);
                    lines.push((std::mem::take(&mut cur), LineWrapKind::SoftSpace));
                    cols = 0;
                    reopen_active_styles(&mut cur, &active_sgr, &active_osc8);
                    i += 1;
                }
            }
            StyledToken::Char(_, _) => {
                // Measure the contiguous non-space word (spanning inline styles cleanly).
                let start = i;
                let mut word_cols = 0usize;
                let mut j = i;
                while j < tokens.len() {
                    match &tokens[j] {
                        StyledToken::Char(' ', _) => break,
                        StyledToken::Char(_, w) => {
                            word_cols += *w;
                            j += 1;
                        }
                        StyledToken::Sgr(_) | StyledToken::Osc8(_) => {
                            j += 1;
                        }
                    }
                }
                // If the word fits on a fresh line but not the remainder of this line, wrap first.
                if cols > 0 && cols + word_cols > limit && word_cols <= limit {
                    close_active_styles(&mut cur, &active_sgr, &active_osc8);
                    lines.push((std::mem::take(&mut cur), LineWrapKind::SoftSpace));
                    cols = 0;
                    reopen_active_styles(&mut cur, &active_sgr, &active_osc8);
                }
                // Emit tokens of the word (falling back to char-wrap if `word_cols > limit`).
                for tok in &tokens[start..j] {
                    match tok {
                        StyledToken::Sgr(seq) => {
                            cur.push_str(seq);
                            if seq == RESET || seq == "\x1b[m" {
                                active_sgr.clear();
                            } else {
                                active_sgr.push(seq.clone());
                            }
                        }
                        StyledToken::Osc8(opt_url) => match opt_url {
                            Some(url) => {
                                cur.push_str("\x1b]8;;");
                                cur.push_str(url);
                                cur.push_str("\x1b\\");
                                active_osc8 = Some(url.clone());
                            }
                            None => {
                                cur.push_str("\x1b]8;;\x1b\\");
                                active_osc8 = None;
                            }
                        },
                        StyledToken::Char(c, w) => {
                            if cols + *w > limit && cols > 0 {
                                close_active_styles(&mut cur, &active_sgr, &active_osc8);
                                lines.push((std::mem::take(&mut cur), LineWrapKind::SoftDirect));
                                cols = 0;
                                reopen_active_styles(&mut cur, &active_sgr, &active_osc8);
                            }
                            cur.push(*c);
                            cols += *w;
                        }
                    }
                }
                i = j;
            }
        }
    }

    if cols > 0 || lines.is_empty() {
        close_active_styles(&mut cur, &active_sgr, &active_osc8);
        lines.push((cur, LineWrapKind::Hard));
    } else if let Some((_, last_wrap)) = lines.last_mut() {
        *last_wrap = LineWrapKind::Hard;
    }
    lines
}

pub fn wrap_ansi_cols(styled: &str, max_w: usize) -> Vec<String> {
    wrap_ansi_cols_with_meta(styled, max_w)
        .into_iter()
        .map(|(line, _)| line)
        .collect()
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum MathBlockDelim {
    Bracket,
    Dollar,
}

impl MathBlockDelim {
    const fn closer(self) -> &'static str {
        match self {
            Self::Bracket => r"\]",
            Self::Dollar => "$$",
        }
    }
}

fn push_display_math_lines(lines: &mut Vec<RenderedTranscriptLine>, raw_math: &str, limit: usize) {
    let formatted = super::math::format_latex_math(raw_math);
    for mline in formatted.split('\n') {
        if mline.trim().is_empty() {
            continue;
        }
        for wrapped in wrap_plain_cols(mline, limit.saturating_sub(2)) {
            lines.push(RenderedTranscriptLine::hard(format!(
                "  {CYAN}{wrapped}{RESET}"
            )));
        }
    }
}

fn push_trailing_prose(lines: &mut Vec<RenderedTranscriptLine>, trailing: &str, limit: usize) {
    let t = trailing.trim();
    if t.is_empty() {
        return;
    }
    let styled = format_inline_md(t);
    for (wrapped, wrap_kind) in wrap_ansi_cols_with_meta(&styled, limit) {
        lines.push(RenderedTranscriptLine {
            text: wrapped,
            wrap_kind,
            continuation_prefix_cols: 0,
        });
    }
}

fn has_display_math_signal(s: &str) -> bool {
    s.chars().any(|c| {
        matches!(
            c,
            '\\' | '^'
                | '_'
                | '='
                | '<'
                | '>'
                | '+'
                | '-'
                | '*'
                | '/'
                | '×'
                | '÷'
                | '±'
                | '≈'
                | '≠'
                | '≤'
                | '≥'
        )
    })
}

fn looks_like_display_math_rest(rest: &str) -> bool {
    let t = rest.trim();
    t.is_empty() || has_display_math_signal(t)
}

fn looks_like_inline_double_dollar_math(inner: &str) -> bool {
    let t = inner.trim();
    if t.is_empty() {
        return false;
    }
    has_display_math_signal(t) || (t.len() == 1 && t.as_bytes()[0].is_ascii_alphabetic())
}

/// Find the byte offset of the first unescaped `$$` in `s` (skipping `\$$`,
/// matching `\\$$`). When `stop_on_backtick` is true, returns `None` if an
/// unescaped backtick is encountered before `$$`.
fn find_unescaped_double_dollar(s: &str, stop_on_backtick: bool) -> Option<usize> {
    let bytes = s.as_bytes();
    let mut i = 0usize;
    while i + 1 < bytes.len() {
        if bytes[i] == b'\\' {
            i += 2;
            continue;
        }
        if stop_on_backtick && bytes[i] == b'`' {
            return None;
        }
        if bytes[i] == b'$' && bytes[i + 1] == b'$' {
            return Some(i);
        }
        i += 1;
    }
    None
}

pub(super) fn is_horizontal_rule(trimmed: &str) -> bool {
    let t = trimmed.trim_end();
    if t.len() < 3 {
        return false;
    }
    let mut marker: Option<char> = None;
    let mut count = 0usize;
    for c in t.chars() {
        if c == ' ' || c == '\t' {
            continue;
        }
        if !matches!(c, '-' | '*' | '_') {
            return false;
        }
        if let Some(m) = marker {
            if c != m {
                return false;
            }
        } else {
            marker = Some(c);
        }
        count += 1;
    }
    count >= 3
}

struct ActiveFence {
    fence_char: char,
    fence_len: usize,
    lang: String,
    is_diagram: bool,
    lines: Vec<String>,
}

pub(super) fn parse_fence_opener(trimmed: &str) -> Option<(char, usize, &str)> {
    let first = trimmed.chars().next()?;
    if first != '`' && first != '~' {
        return None;
    }
    let count = trimmed.chars().take_while(|&c| c == first).count();
    if count < 3 {
        return None;
    }
    let info = trimmed[count..].trim();
    if first == '`' && info.contains('`') {
        return None;
    }
    Some((first, count, info))
}

fn is_fence_closer(trimmed: &str, ch: char, min_len: usize) -> bool {
    let count = trimmed.chars().take_while(|&c| c == ch).count();
    count >= min_len && trimmed[count..].trim().is_empty()
}

fn extract_fence_lang(info: &str) -> &str {
    info.split(|c: char| c.is_whitespace() || matches!(c, ':' | '{' | ','))
        .next()
        .unwrap_or("")
        .trim()
}

fn push_highlighted_code_line(
    lines: &mut Vec<RenderedTranscriptLine>,
    lang: &str,
    raw_line: &str,
    limit: usize,
) {
    let styled = super::highlight::highlight_code_line(lang, raw_line);
    let wrapped = super::highlight::wrap_code_ansi_line(&styled, limit.saturating_sub(2));
    let last_idx = wrapped.len().saturating_sub(1);
    for (idx, part) in wrapped.into_iter().enumerate() {
        lines.push(RenderedTranscriptLine {
            text: format!("  {part}"),
            wrap_kind: if idx < last_idx {
                LineWrapKind::SoftDirect
            } else {
                LineWrapKind::Hard
            },
            continuation_prefix_cols: if idx > 0 { 2 } else { 0 },
        });
    }
}

fn flush_code_fence(
    lines: &mut Vec<RenderedTranscriptLine>,
    fence: ActiveFence,
    closed: bool,
    limit: usize,
) {
    if closed && fence.lines.iter().all(|l| l.trim().is_empty()) {
        return;
    }
    if closed && fence.is_diagram {
        let is_flowchart_tag = fence.lang.eq_ignore_ascii_case("flowchart");
        if let Some(diagram_lines) = crate::tui::flowchart::render_mermaid_flowchart_for_tag(
            &fence.lines.join("\n"),
            limit,
            is_flowchart_tag,
        ) {
            for dline in diagram_lines {
                lines.push(RenderedTranscriptLine::hard(dline));
            }
            return;
        }
    }
    if !super::highlight::is_plain_text_lang(&fence.lang) {
        let label = truncate_middle(&fence.lang, limit.saturating_sub(2).max(8));
        lines.push(RenderedTranscriptLine::hard(format!(
            "  {DIM}{label}{RESET}"
        )));
    }
    for line in &fence.lines {
        push_highlighted_code_line(lines, &fence.lang, line, limit);
    }
}

fn parse_blockquote_prefix(trimmed: &str) -> Option<(usize, &str)> {
    if !trimmed.starts_with('>') {
        return None;
    }
    let mut depth = 0usize;
    let mut rest = trimmed;
    while let Some(after) = rest.strip_prefix('>') {
        if after.is_empty() {
            depth += 1;
            rest = "";
            break;
        }
        if let Some(after_sp) = after.strip_prefix(' ') {
            depth += 1;
            rest = after_sp;
            continue;
        }
        if after.starts_with('>') {
            depth += 1;
            rest = after;
            continue;
        }
        return None;
    }
    (depth > 0).then_some((depth.min(6), rest))
}

fn parse_ordered_list_item(trimmed: &str) -> Option<(&str, &str)> {
    let digit_len = trimmed.bytes().take_while(|b| b.is_ascii_digit()).count();
    if !(1..=4).contains(&digit_len) {
        return None;
    }
    let after_digits = &trimmed[digit_len..];
    if after_digits.starts_with(". ") || after_digits.starts_with(") ") {
        let marker = &trimmed[..digit_len + 1];
        let rest = &trimmed[digit_len + 2..];
        return Some((marker, rest));
    }
    None
}

/// Render sanitized assistant markdown into wrapped, styled terminal lines with wrap metadata.
pub fn render_markdown_lines_with_meta(raw: &str, max_w: usize) -> Vec<RenderedTranscriptLine> {
    let clean = sanitize_terminal_text(raw);
    let limit = max_w.max(12);
    let mut lines: Vec<RenderedTranscriptLine> = Vec::new();
    let mut active_fence: Option<ActiveFence> = None;
    let mut in_math: Option<MathBlockDelim> = None;
    let mut math_buf: Vec<String> = Vec::new();

    let raw_lines: Vec<&str> = clean.split('\n').collect();
    let mut idx = 0usize;
    while idx < raw_lines.len() {
        let raw_line = raw_lines[idx];
        let trimmed = raw_line.trim_start();

        if let Some(fence) = active_fence.as_mut() {
            if is_fence_closer(trimmed, fence.fence_char, fence.fence_len) {
                let finished = active_fence.take().unwrap();
                flush_code_fence(&mut lines, finished, true, limit);
            } else {
                fence.lines.push(raw_line.to_string());
            }
            idx += 1;
            continue;
        }

        if in_math.is_some() && parse_fence_opener(trimmed).is_some() {
            for buf_line in math_buf.drain(..) {
                for wrapped in wrap_plain_cols(&buf_line, limit) {
                    lines.push(RenderedTranscriptLine::hard(wrapped));
                }
            }
            in_math = None;
        }
        if in_math.is_none()
            && let Some((fence_char, fence_len, info)) = parse_fence_opener(trimmed)
        {
            let lang = extract_fence_lang(info);
            let is_diagram =
                lang.eq_ignore_ascii_case("mermaid") || lang.eq_ignore_ascii_case("flowchart");
            active_fence = Some(ActiveFence {
                fence_char,
                fence_len,
                lang: lang.to_string(),
                is_diagram,
                lines: Vec::new(),
            });
            idx += 1;
            continue;
        }
        if let Some(delim) = in_math {
            let closer = delim.closer();
            let trimmed_both = raw_line.trim();
            let close_pos = match delim {
                MathBlockDelim::Dollar => find_unescaped_double_dollar(trimmed_both, false),
                MathBlockDelim::Bracket => trimmed_both.find(closer),
            };
            if let Some(pos) = close_pos {
                let before = &trimmed_both[..pos];
                let after = &trimmed_both[pos + closer.len()..];
                if !before.trim().is_empty() {
                    math_buf.push(before.to_string());
                }
                push_display_math_lines(&mut lines, &math_buf.join("\n"), limit);
                math_buf.clear();
                in_math = None;
                push_trailing_prose(&mut lines, after, limit);
                idx += 1;
                continue;
            }
            math_buf.push(raw_line.to_string());
            idx += 1;
            continue;
        }

        // GFM pipe tables outside fences and display math.
        if let Some((consumed, table_lines)) =
            super::table::try_render_markdown_table(&raw_lines[idx..], limit)
        {
            lines.extend(table_lines);
            idx += consumed;
            continue;
        }

        let trimmed_both = trimmed.trim_end();
        // Single-line or multi-line display math blocks: `\[ ... \]` or `$$ ... $$`.
        if let Some(rest) = trimmed_both.strip_prefix(r"\[") {
            if let Some(pos) = rest.find(r"\]") {
                push_display_math_lines(&mut lines, &rest[..pos], limit);
                push_trailing_prose(&mut lines, &rest[pos + 2..], limit);
            } else {
                in_math = Some(MathBlockDelim::Bracket);
                if !rest.trim().is_empty() {
                    math_buf.push(rest.to_string());
                }
            }
            idx += 1;
            continue;
        }
        if let Some(rest) = trimmed_both.strip_prefix("$$") {
            if let Some(pos) = find_unescaped_double_dollar(rest, true) {
                let inner = &rest[..pos];
                if looks_like_inline_double_dollar_math(inner) {
                    push_display_math_lines(&mut lines, inner, limit);
                    push_trailing_prose(&mut lines, &rest[pos + 2..], limit);
                    idx += 1;
                    continue;
                }
            } else if looks_like_display_math_rest(rest) {
                in_math = Some(MathBlockDelim::Dollar);
                if !rest.trim().is_empty() {
                    math_buf.push(rest.to_string());
                }
                idx += 1;
                continue;
            }
        }
        if trimmed_both.is_empty() {
            lines.push(RenderedTranscriptLine::hard(String::new()));
            idx += 1;
            continue;
        }
        if is_horizontal_rule(trimmed_both) {
            lines.push(RenderedTranscriptLine::hard(format!(
                "{DIM}{}{RESET}",
                "─".repeat(limit.min(48))
            )));
            idx += 1;
            continue;
        }
        let hashes = trimmed.bytes().take_while(|&b| b == b'#').count();
        if (1..=6).contains(&hashes) && trimmed.as_bytes().get(hashes) == Some(&b' ') {
            let rest = &trimmed[hashes + 1..];
            let heading_style = match hashes {
                1 => format!("{AMBER_BOLD}{UNDERLINE}"),
                2 => AMBER_BOLD.to_string(),
                3 => CYAN_BOLD.to_string(),
                _ => BOLD.to_string(),
            };
            let styled = format_inline_md(rest).replace(RESET, &format!("{RESET}{heading_style}"));
            for (wrapped, wrap_kind) in
                wrap_ansi_cols_with_meta(&format!("{heading_style}{styled}{RESET}"), limit)
            {
                lines.push(RenderedTranscriptLine {
                    text: wrapped,
                    wrap_kind,
                    continuation_prefix_cols: 0,
                });
            }
            idx += 1;
            continue;
        }
        if let Some((depth, rest)) = parse_blockquote_prefix(trimmed) {
            let prefix = format!("{DIM}{}{RESET}", "│ ".repeat(depth));
            let prefix_cols = depth * 2;
            if rest.trim().is_empty() {
                lines.push(RenderedTranscriptLine::hard(prefix));
            } else {
                let styled = format_inline_md(rest);
                for (w_idx, (wrapped, wrap_kind)) in
                    wrap_ansi_cols_with_meta(&styled, limit.saturating_sub(prefix_cols))
                        .into_iter()
                        .enumerate()
                {
                    lines.push(RenderedTranscriptLine {
                        text: format!("{prefix}{wrapped}"),
                        wrap_kind,
                        continuation_prefix_cols: if w_idx > 0 { prefix_cols } else { 0 },
                    });
                }
            }
            idx += 1;
            continue;
        }
        if let Some(rest) = trimmed
            .strip_prefix("- ")
            .or_else(|| trimmed.strip_prefix("* "))
            .or_else(|| trimmed.strip_prefix("+ "))
        {
            let indent_len = raw_line.len() - trimmed.len();
            let indent = " ".repeat(indent_len.min(6));
            let (marker, body) = if let Some(after) = rest.strip_prefix("[ ] ") {
                (format!("{DIM}☐{RESET} "), after)
            } else if let Some(after) = rest
                .strip_prefix("[x] ")
                .or_else(|| rest.strip_prefix("[X] "))
            {
                (format!("{GREEN}☑{RESET} "), after)
            } else {
                ("• ".to_string(), rest)
            };
            let styled = format_inline_md(body);
            let cont_cols = indent.len() + 2;
            for (w_idx, (wrapped, wrap_kind)) in
                wrap_ansi_cols_with_meta(&styled, limit.saturating_sub(cont_cols))
                    .into_iter()
                    .enumerate()
            {
                let lead = if w_idx == 0 { &marker } else { "  " };
                lines.push(RenderedTranscriptLine {
                    text: format!("{indent}{lead}{wrapped}"),
                    wrap_kind,
                    continuation_prefix_cols: if w_idx > 0 { cont_cols } else { 0 },
                });
            }
            idx += 1;
            continue;
        }
        if let Some((marker, body)) = parse_ordered_list_item(trimmed) {
            let indent_len = raw_line.len() - trimmed.len();
            let indent = " ".repeat(indent_len.min(6));
            let marker_cols = marker.len() + 1;
            let cont_cols = indent.len() + marker_cols;
            let styled = format_inline_md(body);
            let pad_marker = " ".repeat(marker_cols);
            for (w_idx, (wrapped, wrap_kind)) in
                wrap_ansi_cols_with_meta(&styled, limit.saturating_sub(cont_cols))
                    .into_iter()
                    .enumerate()
            {
                let lead = if w_idx == 0 {
                    format!("{DIM}{marker}{RESET} ")
                } else {
                    pad_marker.clone()
                };
                lines.push(RenderedTranscriptLine {
                    text: format!("{indent}{lead}{wrapped}"),
                    wrap_kind,
                    continuation_prefix_cols: if w_idx > 0 { cont_cols } else { 0 },
                });
            }
            idx += 1;
            continue;
        }
        let styled = format_inline_md(raw_line);
        for (wrapped, wrap_kind) in wrap_ansi_cols_with_meta(&styled, limit) {
            lines.push(RenderedTranscriptLine {
                text: wrapped,
                wrap_kind,
                continuation_prefix_cols: 0,
            });
        }
        idx += 1;
    }
    if let Some(fence) = active_fence.take() {
        flush_code_fence(&mut lines, fence, false, limit);
    }
    if in_math.is_some() && !math_buf.is_empty() {
        push_display_math_lines(&mut lines, &math_buf.join("\n"), limit);
    }
    if lines.is_empty() {
        lines.push(RenderedTranscriptLine::hard(String::new()));
    }
    lines
}

/// Render sanitized assistant markdown into wrapped, styled terminal lines.
pub fn render_markdown_lines(raw: &str, max_w: usize) -> Vec<String> {
    render_markdown_lines_with_meta(raw, max_w)
        .into_iter()
        .map(|l| l.text)
        .collect()
}

/// Detect active `@file` mention immediately preceding `cursor_chars`.
/// Returns `(at_char_index, query_after_at)` when inside an `@...` token.
pub fn file_mention_at(text: &str, cursor_chars: usize) -> Option<(usize, String)> {
    let chars: Vec<char> = text.chars().collect();
    let cur = cursor_chars.min(chars.len());
    let mut start = cur;
    while start > 0
        && !chars[start - 1].is_whitespace()
        && !matches!(chars[start - 1], '(' | '[' | '{' | ',' | ';')
    {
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

const MAX_FILE_INDEX_ENTRIES: usize = 4_000;

/// Index project-relative file paths for `@file` completion, skipping `.git/`, `target/`,
/// and `node_modules/`. Intended to run off the main TUI thread.
pub fn index_project_files(cwd: &Path) -> Vec<String> {
    let mut files = Vec::new();
    let walker = WalkBuilder::new(cwd)
        .hidden(false)
        .max_depth(Some(6))
        .filter_entry(|e| {
            e.depth() == 0
                || !matches!(
                    e.file_name().to_str(),
                    Some(".git" | "target" | "node_modules")
                )
        })
        .build();
    for entry in walker.flatten() {
        if files.len() >= MAX_FILE_INDEX_ENTRIES {
            break;
        }
        let p = entry.path();
        if !p.is_file() {
            continue;
        }
        let Ok(rel) = p.strip_prefix(cwd) else {
            continue;
        };
        if rel
            .components()
            .any(|c| c.as_os_str() == OsStr::new(".git"))
        {
            continue;
        }
        files.push(rel.to_string_lossy().replace('\\', "/"));
    }
    files.sort();
    files
}

/// Filter a pre-indexed list of project-relative file paths in memory for `@file` completion.
pub fn filter_tagged_files(indexed: &[String], query: &str, limit: usize) -> Vec<String> {
    let q = query.trim().to_ascii_lowercase();
    let mut exact = Vec::new();
    let mut fuzzy = Vec::new();
    let slash_q = if q.is_empty() {
        String::new()
    } else {
        format!("/{q}")
    };
    for rel_str in indexed {
        let lower = rel_str.to_ascii_lowercase();
        if q.is_empty() || lower.starts_with(&q) || lower.contains(&slash_q) {
            exact.push(rel_str.clone());
        } else if lower.contains(&q) {
            fuzzy.push(rel_str.clone());
        }
    }
    exact.extend(fuzzy);
    exact.truncate(limit);
    exact
}

/// List up to `limit` project-relative file paths matching `query` for `@file` completion.
pub fn list_tagged_files(cwd: &Path, query: &str, limit: usize) -> Vec<String> {
    let indexed = index_project_files(cwd);
    filter_tagged_files(&indexed, query, limit)
}

/// Extract `in=<N>` token count from a `[meter] ...` summary line.
pub fn parse_meter_input_tokens(meter: &str) -> Option<u64> {
    let idx = meter.find("in=")?;
    let rest = &meter[idx + 3..];
    let digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
    digits.parse().ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wrap_ansi_cols_avoids_phantom_blank_line_on_trailing_space_reset() {
        let wrapped = wrap_ansi_cols("\x1b[1m12345678 \x1b[0m", 8);
        assert_eq!(wrapped, vec!["\x1b[1m12345678\x1b[0m"]);

        let unclosed = wrap_ansi_cols("\x1b[1m12345678 abc", 8);
        assert_eq!(
            unclosed,
            vec!["\x1b[1m12345678\x1b[0m", "\x1b[1mabc\x1b[0m"]
        );
    }

    #[test]
    fn renders_latex_math_blocks_inline_math_and_markdown_fixes_safely() {
        let block = "\\[\n  4.15 \\times 0.0185 = 0.0768\\ USD\n  \\]";
        let rendered = render_markdown_lines(block, 80);
        assert_eq!(rendered.len(), 1);
        assert_eq!(
            rendered[0],
            format!("  {CYAN}4.15 × 0.0185 = 0.0768 USD{RESET}")
        );

        let dollar_block = "$$\n\\frac{a + b}{2} = c\n$$";
        let rendered_dollar = render_markdown_lines(dollar_block, 80);
        assert_eq!(
            rendered_dollar,
            vec![format!("  {CYAN}(a + b) / 2 = c{RESET}")]
        );

        let inline = render_markdown_lines(
            r"Total \(4.15 \times 0.0185\) and $x^2 + 1$ costs \$0.0768.",
            120,
        )
        .join("\n");
        assert!(inline.contains("4.15 × 0.0185"));
        assert!(inline.contains("x² + 1"));
        assert!(inline.contains("$0.0768"));
        assert!(!inline.contains(r"\(") && !inline.contains(r"\$"));

        // Currency prose and multiplication asterisks must stay literal.
        let prose = render_markdown_lines(
            "Costs $5 and $10 (or $4.15 to $0.0768 USD); compute 4.15 * 0.0185 * 100.",
            120,
        )
        .join("\n");
        assert!(prose.contains("$5 and $10"));
        assert!(prose.contains("4.15 * 0.0185 * 100"));

        // Fenced code blocks and inline backticks must never transform LaTeX.
        let fenced =
            render_markdown_lines("```\n\\[ a \\times b \\]\n```\n`\\[ c \\times d \\]`", 80)
                .join("\n");
        assert!(fenced.contains(r"\[ a \times b \]"));
        assert!(fenced.contains(r"\[ c \times d \]"));

        // Level-4 heading, horizontal rule, and strikethrough.
        let extras = render_markdown_lines("#### Detalles\n---\n~~viejo~~", 80);
        assert!(extras[0].contains("Detalles") && !extras[0].contains("####"));
        assert!(extras[1].contains("────────────"));
        assert!(extras[2].contains(STRIKE) && extras[2].contains("viejo"));
    }

    #[test]
    fn handles_display_math_trailing_prose_guards_and_fence_escape() {
        // Trailing prose on display math closer lines must not enter unbounded math mode.
        let bracket = render_markdown_lines("\\[ x^2 + y^2 = r^2 \\].\nNext line", 80);
        assert_eq!(bracket[0], format!("  {CYAN}x² + y² = r²{RESET}"));
        assert_eq!(bracket[1], ".");
        assert_eq!(bracket[2], "Next line");

        let dollar = render_markdown_lines("$$ E = mc^2 $$, where $c$ is speed.\nDone", 80);
        assert_eq!(dollar[0], format!("  {CYAN}E = mc²{RESET}"));
        assert!(dollar[1].contains(", where ") && dollar[1].contains("c"));
        assert_eq!(dollar[2], "Done");

        let multi = render_markdown_lines("$$\nx^2\n$$, hence positive.\nAfter", 80);
        assert_eq!(multi[0], format!("  {CYAN}x²{RESET}"));
        assert_eq!(multi[1], ", hence positive.");
        assert_eq!(multi[2], "After");

        // Prose `$$` lines must not swallow the rest of the message.
        let prose_pid = render_markdown_lines("$$ is the PID\nUse $$ for display math\n**ok**", 80);
        assert_eq!(prose_pid[0], "$$ is the PID");
        assert_eq!(prose_pid[1], "Use $$ for display math");
        assert!(prose_pid[2].contains(BOLD) && prose_pid[2].contains("ok"));

        // Fenced code block inside unclosed math flushes buffer as plain text and opens fence.
        let unclosed = render_markdown_lines("$$\nx = 1\n```rust\nlet y = 2;\n```", 80);
        assert_eq!(unclosed[0], "x = 1");
        assert!(!unclosed[0].contains(CYAN));
        assert_eq!(crate::tui::selection::strip_ansi(&unclosed[1]), "  rust");
        assert_eq!(
            crate::tui::selection::strip_ansi(&unclosed[2]),
            "  let y = 2;"
        );
        assert_eq!(unclosed.len(), 3);

        // Mid-line inline `$$expr$$` without stray `$`.
        let mid = render_markdown_lines("The formula $$E = mc^2$$ is famous.", 80).join("\n");
        assert!(mid.contains(&format!("{CYAN}E = mc²{RESET}")));
        assert!(!mid.contains('$'));
    }

    #[test]
    fn handles_escaped_dollars_env_vars_and_emphasis_guards() {
        // Escaped `\$` inside inline `$...$` math.
        let escaped =
            render_markdown_lines(r"Cost: $\$4.15 \times 0.0185 = \$0.0768$.", 120).join("\n");
        assert!(escaped.contains(&format!("{CYAN}$4.15 × 0.0185 = $0.0768{RESET}")));

        // Env vars must not be treated as inline math.
        let envs = render_markdown_lines(
            "Check $HOME/.local/bin:$PATH, $app_name/$env_name, and $USER_ID:$API_KEY.",
            120,
        )
        .join("\n");
        assert!(envs.contains("$HOME/.local/bin:$PATH"));
        assert!(envs.contains("$app_name/$env_name"));
        assert!(envs.contains("$USER_ID:$API_KEY"));
        assert!(!envs.contains(CYAN));

        // Empty `****` must stay literal.
        let stars = render_markdown_lines("Keep **** literal.", 80).join("\n");
        assert_eq!(stars, "Keep **** literal.");

        // Skip backticks and `$...$` when scanning for closing `*`/`**`.
        let code_in_bold = render_markdown_lines("**use `a*b` and `c**d` here**", 80).join("\n");
        assert!(code_in_bold.starts_with(BOLD));
        assert!(code_in_bold.contains("a*b") && code_in_bold.contains("c**d"));
        assert!(code_in_bold.ends_with(&format!("here{RESET}")));

        let math_in_italic = render_markdown_lines("*note $2*x$ works*", 80).join("\n");
        assert!(math_in_italic.starts_with(ITALIC));
        assert!(math_in_italic.ends_with(&format!("works{RESET}")));

        // Intra-word and path globs must stay literal.
        let globs =
            render_markdown_lines("Match src/**/*.rs and target/*/deps/*.rlib and 2*3*4.", 120)
                .join("\n");
        assert_eq!(
            globs,
            "Match src/**/*.rs and target/*/deps/*.rlib and 2*3*4."
        );
        assert!(!globs.contains(BOLD) && !globs.contains(ITALIC));
    }

    #[test]
    fn handles_nested_emphasis_cjk_escaped_stars_and_extended_globs() {
        // Bold + italic (`***foo***`).
        let bi = render_markdown_lines("***foo***", 80).join("\n");
        assert_eq!(bi, format!("{BOLD}{ITALIC}foo{RESET}"));

        // Nested bold inside italic.
        let nested_b = render_markdown_lines("*italic **bold** text*", 80).join("\n");
        assert_eq!(
            nested_b,
            format!("{ITALIC}italic {BOLD}bold{RESET}{ITALIC} text{RESET}")
        );
        assert!(!nested_b.contains('*'));

        // Nested italic ending inside bold (`**bold *italic***`) and vice versa.
        let nested_i = render_markdown_lines("**bold *italic***", 80).join("\n");
        assert!(nested_i.starts_with(BOLD) && nested_i.contains(ITALIC));
        assert!(nested_i.contains("bold ") && nested_i.contains("italic"));
        assert!(!nested_i.contains('*'));

        let nested_b_end = render_markdown_lines("*italic **bold***", 80).join("\n");
        assert!(nested_b_end.starts_with(ITALIC) && nested_b_end.contains(BOLD));
        assert!(!nested_b_end.contains('*'));

        let triple_split =
            render_markdown_lines("***both* bold** and ***both** italic*", 80).join("\n");
        assert!(!triple_split.contains('*'));
        assert!(triple_split.contains(BOLD) && triple_split.contains(ITALIC));

        // CJK emphasis with and without surrounding spaces.
        let cjk = render_markdown_lines("这是**重要**的和*斜体*，还有**重要**。", 80).join("\n");
        assert!(cjk.contains(&format!("这是{BOLD}重要{RESET}的")));
        assert!(cjk.contains(&format!("{ITALIC}斜体{RESET}")));
        assert!(!cjk.contains('*'));

        // Escaped `\*` stays literal without triggering emphasis.
        let esc = render_markdown_lines(r"Keep \*literal\* and **bold \*star\***.", 80).join("\n");
        assert!(esc.contains("Keep *literal*"));
        assert!(esc.contains(&format!("{BOLD}bold *star*{RESET}")));
        assert!(!esc.contains(r"\*"));

        // Globs and arithmetic must stay literal.
        let globs = render_markdown_lines(
            "Match **/*.rs, *.rs, foo*.toml, and 2*(x+1)*3 literally.",
            120,
        )
        .join("\n");
        assert_eq!(
            globs,
            "Match **/*.rs, *.rs, foo*.toml, and 2*(x+1)*3 literally."
        );
        assert!(!globs.contains(BOLD) && !globs.contains(ITALIC));

        // `\(...\)` and `\[...\]` inside emphasis must not close the outer span.
        let latex_in_em = render_markdown_lines(r"*note \(a * b\) works*", 80).join("\n");
        assert!(latex_in_em.starts_with(ITALIC));
        assert!(latex_in_em.contains(&format!("{CYAN}a * b{RESET}")));
        assert!(latex_in_em.ends_with(&format!("works{RESET}")));

        let latex_in_bold = render_markdown_lines(r"**bold \[a ** b\] end**", 80).join("\n");
        assert!(latex_in_bold.starts_with(BOLD));
        assert!(latex_in_bold.contains(&format!("{CYAN}a ** b{RESET}")));
        assert!(latex_in_bold.ends_with(&format!("end{RESET}")));
    }

    #[test]
    fn handles_shell_expansions_backticks_and_double_dollar_edge_cases() {
        // Shell expansions must not be parsed as inline math.
        let shell = render_markdown_lines(
            "Run $MY_DIR/${OTHER} and $FOO=$(cmd) and $a=$? and $x=$$ and ${A}_${B}.",
            120,
        )
        .join("\n");
        assert_eq!(
            shell,
            "Run $MY_DIR/${OTHER} and $FOO=$(cmd) and $a=$? and $x=$$ and ${A}_${B}."
        );
        assert!(!shell.contains(CYAN));

        // Backticks must not open or close math spans.
        let bt = render_markdown_lines("Use `$` and $x_1=`echo hi`$ ok.", 120).join("\n");
        assert!(bt.contains("$x_1="));
        assert!(bt.contains("echo hi"));

        // Empty `$$$$` stays literal (not swallowed).
        assert_eq!(render_markdown_lines("$$$$", 80), vec!["$$$$"]);
        assert_eq!(
            render_markdown_lines("Keep $$$$ literal.", 80),
            vec!["Keep $$$$ literal."]
        );

        // Paired `$$...$$` in prose without math operators stays literal.
        let prose_dd = render_markdown_lines(
            "$$ is PID and $$ is also PID\nRun echo $$ and echo $$ here.",
            120,
        );
        assert_eq!(prose_dd[0], "$$ is PID and $$ is also PID");
        assert_eq!(prose_dd[1], "Run echo $$ and echo $$ here.");

        // Multi-line `$$` with `-`, `*`, `/` operators on the opening line.
        let sub = render_markdown_lines("$$ a - b\n+ c\n$$", 80);
        assert_eq!(
            sub,
            vec![
                format!("  {CYAN}a - b{RESET}"),
                format!("  {CYAN}+ c{RESET}")
            ]
        );
        let mul = render_markdown_lines("$$ a * b\n/ c\n$$", 80);
        assert_eq!(
            mul,
            vec![
                format!("  {CYAN}a * b{RESET}"),
                format!("  {CYAN}/ c{RESET}")
            ]
        );
        let div = render_markdown_lines("$$ a / b\n+ 1\n$$", 80);
        assert_eq!(
            div,
            vec![
                format!("  {CYAN}a / b{RESET}"),
                format!("  {CYAN}+ 1{RESET}")
            ]
        );

        // Escape-aware `find_unescaped_double_dollar`.
        assert_eq!(find_unescaped_double_dollar(r"\$$", false), None);
        assert_eq!(find_unescaped_double_dollar(r"\\$$", false), Some(2));
        assert_eq!(find_unescaped_double_dollar(r"\\\$$", false), None);
        assert_eq!(find_unescaped_double_dollar(r"x \$$ y $$", false), Some(8));
        assert_eq!(find_unescaped_double_dollar("x `$$` y $$", true), None);
    }

    #[test]
    fn markdown_renders_mermaid_flowchart_and_falls_back_cleanly() {
        let md = "```mermaid\nflowchart TD\n  A[Start] --> B{OK?}\n  B -->|yes| C(Done)\n```";
        let rendered = render_markdown_lines(md, 80).join("\n");
        let plain = crate::tui::selection::strip_ansi(&rendered);
        assert!(!plain.contains("─── flowchart ───"));
        assert!(plain.contains("Start"));
        assert!(plain.contains("OK?"));
        assert!(plain.contains("Done"));
        assert!(plain.contains('▼'));
        assert!(plain.contains('╭'));

        // Empty closed flowchart fence emits nothing (no empty box borders).
        let empty_fc = render_markdown_lines("```flowchart\n   \n```", 80);
        assert_eq!(empty_fc, vec![""]);

        // Unclosed streaming mermaid fence renders raw code without crashing or `───` chrome.
        let streaming = "```mermaid\nflowchart TD\n  A[Start] --> B[Next]";
        let stream_plain =
            crate::tui::selection::strip_ansi(&render_markdown_lines(streaming, 80).join("\n"));
        assert!(stream_plain.contains("  mermaid"));
        assert!(!stream_plain.contains("───"));
        assert!(stream_plain.contains("A[Start] --> B[Next]"));

        // Unsupported Mermaid diagram type falls back cleanly to labeled code block.
        let seq = "```mermaid\nsequenceDiagram\n  Alice->>Bob: Hello\n```";
        let seq_plain =
            crate::tui::selection::strip_ansi(&render_markdown_lines(seq, 80).join("\n"));
        assert!(seq_plain.contains("  mermaid"));
        assert!(!seq_plain.contains("───"));
        assert!(seq_plain.contains("Alice->>Bob: Hello"));
    }

    #[test]
    fn renders_user_reported_table_json_barchart_and_extended_markdown() {
        let sample = "\
| Situación | Comportamiento |
|---|---|
| Timeout de una escritura semántica | Resultado desconocido |
| Error lógico oculto por responsePick | Devolver un error seguro |

```json
{
  \"status\": \"unknown\",
  \"success\": false
}
```

```text
Antes   ██████████████████████████  10.221 B
Ahora   ████████████████████         7.977 B
```

```flowchart
```";
        let lines = render_markdown_lines(sample, 80);
        let joined = lines.join("\n");
        let plain = crate::tui::selection::strip_ansi(&joined);

        assert!(plain.contains('┌') && plain.contains('│') && plain.contains('┘'));
        assert!(plain.contains("Situación") && plain.contains("Comportamiento"));
        assert!(!plain.contains("─── json ───"));
        assert!(!plain.contains("─── text ───"));
        assert!(!plain.contains("─── flowchart ───"));
        assert!(plain.contains("  json"));
        assert!(joined.contains("\x1b[36m\"status\"\x1b[0m"));
        assert!(joined.contains("\x1b[32m\"unknown\"\x1b[0m"));
        assert!(joined.contains("\x1b[35mfalse\x1b[0m"));
        assert!(plain.contains("Antes   ██████████████████████████  10.221 B"));
        assert!(plain.contains("Ahora   ████████████████████         7.977 B"));

        // Nested 4-backtick fence and tilde fence.
        let nested = "````md\n```rust\nlet x = 1;\n```\n````\n~~~sh\necho ok\n~~~";
        let nested_plain =
            crate::tui::selection::strip_ansi(&render_markdown_lines(nested, 80).join("\n"));
        assert!(nested_plain.contains("```rust"));
        assert!(nested_plain.contains("echo ok"));

        // Ordered lists, task checkboxes, nested/bare blockquotes, heading hierarchy.
        let blocks = "# H1\n## H2\n### H3\n#### H4\n> > nested\n>\n1. first\n2) second\n- [ ] todo\n- [x] done\n+ plus";
        let b_lines = render_markdown_lines(blocks, 80);
        let b_joined = b_lines.join("\n");
        let b_plain = crate::tui::selection::strip_ansi(&b_joined);
        assert!(b_lines[0].contains(UNDERLINE) && b_lines[0].contains(AMBER_BOLD));
        assert!(b_lines[1].contains(AMBER_BOLD));
        assert!(b_lines[2].contains(CYAN_BOLD));
        assert!(b_lines[3].contains(BOLD));
        assert!(b_plain.contains("│ │ nested"));
        assert!(b_plain.contains("│ "));
        assert!(b_plain.contains("1. first") && b_plain.contains("2) second"));
        assert!(b_plain.contains("☐ todo") && b_plain.contains("☑ done"));
        assert!(b_plain.contains("• plus"));

        // Underscore emphasis guards and multi-backtick code.
        let inline = render_markdown_lines(
            "Keep snake_case, __init__, and ${A}_${B}_${C}; render _em_, __strong__, and ``a `b` c``.",
            120,
        )
        .join("\n");
        assert!(inline.contains("snake_case"));
        assert!(inline.contains("__init__"));
        assert!(inline.contains("${A}_${B}_${C}"));
        assert!(inline.contains(&format!("{ITALIC}em{RESET}")));
        assert!(inline.contains(&format!("{BOLD}strong{RESET}")));
        assert!(inline.contains(&format!("{CYAN}a `b` c{RESET}")));

        // Blockquote false-positive guards (`>100ms`, `>= 10`) and depth capping.
        let bq_guards = render_markdown_lines(
            ">100ms latency\n>= 10 retries\n>\n> quote\n>> nested\n>>>>>>>>>> deep",
            24,
        );
        let bq_plain: Vec<String> = bq_guards
            .iter()
            .map(|l| crate::tui::selection::strip_ansi(l))
            .collect();
        assert_eq!(bq_plain[0], ">100ms latency");
        assert_eq!(bq_plain[1], ">= 10 retries");
        assert_eq!(bq_plain[2], "│ ");
        assert_eq!(bq_plain[3], "│ quote");
        assert_eq!(bq_plain[4], "│ │ nested");
        assert!(bq_guards.iter().all(|l| visible_width(l) <= 24));

        // Multi-backtick code span containing `*` inside bold emphasis.
        let multi_bt_bold = render_markdown_lines("**bold ``a * b`` end**", 80).join("\n");
        assert!(multi_bt_bold.starts_with(BOLD));
        assert!(multi_bt_bold.contains("a * b"));
        assert!(multi_bt_bold.ends_with(&format!("end{RESET}")));

        // Overly long fence language tag stays bounded within `limit`.
        let long_lang = format!("```{}\nx\n```", "lang".repeat(20));
        let long_lines = render_markdown_lines(&long_lang, 24);
        assert!(long_lines.iter().all(|l| visible_width(l) <= 24));
    }
}
