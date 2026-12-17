//! TUI text primitives (`v0.1.80:agent-core/tui-text.ts` + `tui/transcript.ts`):
//! terminal escape sanitization, ANSI-aware truncation, display-cell width,
//! lightweight markdown rendering with OSC 8 links, paste normalization,
//! and `@file` mention detection.

use std::ffi::OsStr;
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
const UNDERLINE: &str = "\x1b[4m";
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

/// Format inline markdown (`**bold**`, `*italic*`, `` `code` ``, and clickable OSC 8 web/file links).
fn format_inline_md(line: &str) -> String {
    let mut out = String::with_capacity(line.len() + 16);
    let chars: Vec<char> = line.chars().collect();
    let mut i = 0usize;
    while i < chars.len() {
        // Inline code: `...` (file paths also receive an OSC 8 link so wrapped paths stay clickable).
        if chars[i] == '`'
            && let Some(end) = chars[i + 1..].iter().position(|&c| c == '`')
        {
            let code: String = chars[i + 1..i + 1 + end].iter().collect();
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
            i += end + 2;
            continue;
        }
        // Bold: **...** (recursively formats nested links/code while preserving bold).
        if i + 1 < chars.len()
            && chars[i] == '*'
            && chars[i + 1] == '*'
            && let Some(end) = chars[i + 2..].windows(2).position(|w| w == ['*', '*'])
        {
            let inner_raw: String = chars[i + 2..i + 2 + end].iter().collect();
            let inner = format_inline_md(&inner_raw).replace(RESET, &format!("{RESET}{BOLD}"));
            out.push_str(BOLD);
            out.push_str(&inner);
            out.push_str(RESET);
            i += end + 4;
            continue;
        }
        // Italic: *...* (recursively formats nested links/code while preserving italic).
        if chars[i] == '*'
            && let Some(end) = chars[i + 1..].iter().position(|&c| c == '*')
            && end > 0
        {
            let inner_raw: String = chars[i + 1..i + 1 + end].iter().collect();
            let inner = format_inline_md(&inner_raw).replace(RESET, &format!("{RESET}{ITALIC}"));
            out.push_str(ITALIC);
            out.push_str(&inner);
            out.push_str(RESET);
            i += end + 2;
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

enum StyledToken {
    Sgr(String),
    Osc8(Option<String>),
    Char(char, usize),
}

fn tokenize_ansi(styled: &str) -> Vec<StyledToken> {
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

fn close_active_styles(line: &mut String, active_sgr: &[String], active_osc8: &Option<String>) {
    if !active_sgr.is_empty() {
        line.push_str(RESET);
    }
    if active_osc8.is_some() {
        line.push_str("\x1b]8;;\x1b\\");
    }
}

fn reopen_active_styles(line: &mut String, active_sgr: &[String], active_osc8: &Option<String>) {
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
pub fn wrap_ansi_cols(styled: &str, max_w: usize) -> Vec<String> {
    let limit = max_w.max(8);
    if styled.is_empty() {
        return vec![String::new()];
    }
    if visible_width(styled) <= limit {
        return vec![styled.to_string()];
    }

    let tokens = tokenize_ansi(styled);
    let mut lines: Vec<String> = Vec::new();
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
                    if lines.is_empty() && cols + *w <= limit {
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
                    lines.push(std::mem::take(&mut cur));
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
                    lines.push(std::mem::take(&mut cur));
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
                                lines.push(std::mem::take(&mut cur));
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
        lines.push(cur);
    }
    lines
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
            let styled = format_inline_md(rest).replace(RESET, &format!("{RESET}{AMBER_BOLD}"));
            for wrapped in wrap_ansi_cols(&format!("{AMBER_BOLD}{styled}{RESET}"), limit) {
                lines.push(wrapped);
            }
            continue;
        }
        if let Some(rest) = trimmed.strip_prefix("> ") {
            let styled = format_inline_md(rest);
            for wrapped in wrap_ansi_cols(&styled, limit.saturating_sub(2)) {
                lines.push(format!("{DIM}│ {RESET}{wrapped}"));
            }
            continue;
        }
        if let Some(rest) = trimmed
            .strip_prefix("- ")
            .or_else(|| trimmed.strip_prefix("* "))
        {
            let indent_len = raw_line.len() - trimmed.len();
            let indent = " ".repeat(indent_len.min(6));
            let styled = format_inline_md(rest);
            for (idx, wrapped) in wrap_ansi_cols(&styled, limit.saturating_sub(indent.len() + 2))
                .into_iter()
                .enumerate()
            {
                let bullet = if idx == 0 { "• " } else { "  " };
                lines.push(format!("{indent}{bullet}{wrapped}"));
            }
            continue;
        }
        let styled = format_inline_md(raw_line);
        for wrapped in wrap_ansi_cols(&styled, limit) {
            lines.push(wrapped);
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
}
