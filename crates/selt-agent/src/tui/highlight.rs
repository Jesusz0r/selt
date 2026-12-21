//! Zero-dependency ANSI syntax highlighter and whitespace-preserving code wrapper
//! for `selt-agent`'s TUI markdown renderer.

use crate::tui::text::{
    StyledToken, close_active_styles, reopen_active_styles, tokenize_ansi, visible_width,
};

const RESET: &str = "\x1b[0m";
const DIM: &str = "\x1b[90m";
const BOLD: &str = "\x1b[1m";
const RED: &str = "\x1b[31m";
const GREEN: &str = "\x1b[32m";
const YELLOW: &str = "\x1b[33m";
const MAGENTA: &str = "\x1b[35m";
const CYAN: &str = "\x1b[36m";

/// Returns true when the fence language denotes plain unhighlighted text.
pub(super) fn is_plain_text_lang(lang: &str) -> bool {
    matches!(
        lang.trim().to_ascii_lowercase().as_str(),
        "" | "text" | "txt" | "plaintext" | "plain"
    )
}

fn is_block_chart_glyph(ch: char) -> bool {
    matches!(
        ch,
        '█' | '▓'
            | '▒'
            | '░'
            | '▇'
            | '▆'
            | '▅'
            | '▄'
            | '▃'
            | '▂'
            | '▁'
            | '▌'
            | '▍'
            | '▎'
            | '▏'
            | '■'
            | '▪'
    )
}

fn highlight_plaintext_line(line: &str) -> String {
    if !line.chars().any(is_block_chart_glyph) {
        return line.to_string();
    }
    let mut out = String::with_capacity(line.len() + 16);
    let mut in_bars = false;
    for ch in line.chars() {
        let is_bar = is_block_chart_glyph(ch);
        if is_bar && !in_bars {
            out.push_str(CYAN);
            in_bars = true;
        } else if !is_bar && in_bars {
            out.push_str(RESET);
            in_bars = false;
        }
        out.push(ch);
    }
    if in_bars {
        out.push_str(RESET);
    }
    out
}

fn scan_quoted(chars: &[char], start: usize, quote: char) -> usize {
    let mut i = start + 1;
    while i < chars.len() {
        if chars[i] == '\\' && i + 1 < chars.len() {
            i += 2;
            continue;
        }
        if chars[i] == quote {
            return i + 1;
        }
        i += 1;
    }
    chars.len()
}

fn scan_number(chars: &[char], start: usize) -> usize {
    let mut i = start;
    if chars[i] == '-' {
        i += 1;
    }
    if i + 1 < chars.len()
        && chars[i] == '0'
        && matches!(chars[i + 1], 'x' | 'X' | 'b' | 'B' | 'o' | 'O')
    {
        i += 2;
        while i < chars.len() && (chars[i].is_ascii_hexdigit() || chars[i] == '_') {
            i += 1;
        }
        return i;
    }
    while i < chars.len() && (chars[i].is_ascii_digit() || matches!(chars[i], '.' | '_')) {
        i += 1;
    }
    if i < chars.len() && matches!(chars[i], 'e' | 'E') {
        let exp_start = i;
        i += 1;
        if i < chars.len() && matches!(chars[i], '+' | '-') {
            i += 1;
        }
        if i < chars.len() && chars[i].is_ascii_digit() {
            while i < chars.len() && chars[i].is_ascii_digit() {
                i += 1;
            }
        } else {
            i = exp_start;
        }
    }
    i
}

fn is_ident_start(ch: char) -> bool {
    ch.is_ascii_alphabetic() || ch == '_'
}

fn is_ident_continue(ch: char) -> bool {
    ch.is_ascii_alphanumeric() || ch == '_'
}

fn push_range(out: &mut String, color: &str, chars: &[char], start: usize, end: usize) {
    out.push_str(color);
    for &ch in &chars[start..end] {
        out.push(ch);
    }
    out.push_str(RESET);
}

fn highlight_json_line(line: &str) -> String {
    let chars: Vec<char> = line.chars().collect();
    let mut out = String::with_capacity(line.len() + 32);
    let mut i = 0usize;
    while i < chars.len() {
        let ch = chars[i];
        if ch == '/' && chars.get(i + 1) == Some(&'/') {
            push_range(&mut out, DIM, &chars, i, chars.len());
            break;
        }
        if ch == '"' {
            let end = scan_quoted(&chars, i, '"');
            let mut look = end;
            while look < chars.len() && chars[look].is_whitespace() {
                look += 1;
            }
            let color = if chars.get(look) == Some(&':') {
                CYAN
            } else {
                GREEN
            };
            push_range(&mut out, color, &chars, i, end);
            i = end;
            continue;
        }
        if matches!(ch, '{' | '}' | '[' | ']' | ':' | ',') {
            out.push_str(DIM);
            out.push(ch);
            out.push_str(RESET);
            i += 1;
            continue;
        }
        if ch.is_ascii_digit() || (ch == '-' && chars.get(i + 1).is_some_and(char::is_ascii_digit))
        {
            let end = scan_number(&chars, i);
            push_range(&mut out, YELLOW, &chars, i, end);
            i = end;
            continue;
        }
        if is_ident_start(ch) {
            let mut end = i + 1;
            while end < chars.len() && is_ident_continue(chars[end]) {
                end += 1;
            }
            let word: String = chars[i..end].iter().collect();
            if matches!(word.as_str(), "true" | "false" | "null") {
                push_range(&mut out, MAGENTA, &chars, i, end);
            } else {
                out.push_str(&word);
            }
            i = end;
            continue;
        }
        out.push(ch);
        i += 1;
    }
    out
}

fn highlight_diff_line(line: &str) -> String {
    if line.starts_with("+++") || line.starts_with("---") || line.starts_with("diff ") {
        format!("{BOLD}{line}{RESET}")
    } else if line.starts_with("@@") {
        format!("{CYAN}{line}{RESET}")
    } else if line.starts_with('+') {
        format!("{GREEN}{line}{RESET}")
    } else if line.starts_with('-') {
        format!("{RED}{line}{RESET}")
    } else {
        line.to_string()
    }
}

fn highlight_yaml_toml_line(line: &str) -> String {
    let trimmed = line.trim_start();
    if trimmed.is_empty() {
        return line.to_string();
    }
    let indent_len = line.len() - trimmed.len();
    let indent = &line[..indent_len];
    if trimmed.starts_with('#') {
        return format!("{indent}{DIM}{trimmed}{RESET}");
    }
    if trimmed.starts_with('[') {
        let comment_pos = trimmed.find('#').filter(|&p| {
            p > 0
                && trimmed[..p]
                    .chars()
                    .next_back()
                    .is_some_and(char::is_whitespace)
        });
        let (head, comment) = match comment_pos {
            Some(pos) => (trimmed[..pos].trim_end(), &trimmed[pos..]),
            None => (trimmed, ""),
        };
        if head.ends_with(']') && !head.contains(',') {
            let ws_len = trimmed.len() - head.len() - comment.len();
            let gap = &trimmed[head.len()..head.len() + ws_len];
            return if comment.is_empty() {
                format!("{indent}{BOLD}{CYAN}{head}{RESET}")
            } else {
                format!("{indent}{BOLD}{CYAN}{head}{RESET}{gap}{DIM}{comment}{RESET}")
            };
        }
    }

    let chars: Vec<char> = trimmed.chars().collect();
    let mut out = String::from(indent);
    let mut i = 0usize;
    let mut after_sep = false;

    // Detect leading key before `:` or `=` (ignoring list marker `- `).
    if let Some(rest) = trimmed.strip_prefix("- ") {
        out.push_str(DIM);
        out.push_str("- ");
        out.push_str(RESET);
        let rest_chars: Vec<char> = rest.chars().collect();
        return format!("{out}{}", highlight_yaml_toml_value(&rest_chars, 0));
    }

    let mut in_quote: Option<char> = None;
    while i < chars.len() {
        let ch = chars[i];
        if let Some(q) = in_quote {
            if ch == '\\' && i + 1 < chars.len() {
                i += 2;
                continue;
            }
            if ch == q {
                in_quote = None;
            }
            i += 1;
            continue;
        }
        if ch == '"' || ch == '\'' {
            in_quote = Some(ch);
            i += 1;
            continue;
        }
        if ch == '#' && i > 0 && chars[i - 1].is_whitespace() {
            push_range(&mut out, DIM, &chars, i, chars.len());
            return out;
        }
        let is_key_colon = ch == ':' && chars.get(i + 1).is_none_or(|c| c.is_whitespace());
        if !after_sep && (is_key_colon || ch == '=') {
            let key_end = i;
            let key: String = chars[..key_end].iter().collect();
            out.push_str(CYAN);
            out.push_str(&key);
            out.push_str(RESET);
            out.push_str(DIM);
            out.push(ch);
            out.push_str(RESET);
            i += 1;
            after_sep = true;
            break;
        }
        i += 1;
    }

    if !after_sep {
        return format!("{indent}{}", highlight_yaml_toml_value(&chars, 0));
    }
    out.push_str(&highlight_yaml_toml_value(&chars, i));
    out
}

fn highlight_yaml_toml_value(chars: &[char], start: usize) -> String {
    let mut out = String::new();
    let mut i = start;
    while i < chars.len() {
        let ch = chars[i];
        if ch == '#' && (i == start || chars[i - 1].is_whitespace()) {
            push_range(&mut out, DIM, chars, i, chars.len());
            break;
        }
        if ch == '"' || ch == '\'' {
            let end = scan_quoted(chars, i, ch);
            push_range(&mut out, GREEN, chars, i, end);
            i = end;
            continue;
        }
        if ch.is_ascii_digit()
            || (ch == '-'
                && (i == start
                    || chars[i - 1].is_whitespace()
                    || matches!(chars[i - 1], '[' | ','))
                && chars.get(i + 1).is_some_and(char::is_ascii_digit))
        {
            let end = scan_number(chars, i);
            push_range(&mut out, YELLOW, chars, i, end);
            i = end;
            continue;
        }
        if is_ident_start(ch) {
            let mut end = i + 1;
            while end < chars.len() && is_ident_continue(chars[end]) {
                end += 1;
            }
            let word: String = chars[i..end].iter().collect();
            if matches!(
                word.as_str(),
                "true" | "false" | "null" | "True" | "False" | "None"
            ) {
                push_range(&mut out, MAGENTA, chars, i, end);
            } else {
                out.push_str(&word);
            }
            i = end;
            continue;
        }
        out.push(ch);
        i += 1;
    }
    out
}

#[derive(Clone, Copy)]
struct LangSpec {
    slash_comment: bool,
    hash_comment: bool,
    dash_comment: bool,
    backtick_string: bool,
    rust_lifetimes: bool,
    case_insensitive_kw: bool,
    keywords: &'static [&'static str],
}

const RUST_KW: &[&str] = &[
    "as", "async", "await", "break", "const", "continue", "crate", "dyn", "else", "enum", "extern",
    "false", "fn", "for", "if", "impl", "in", "let", "loop", "match", "mod", "move", "mut", "pub",
    "ref", "return", "self", "Self", "static", "struct", "super", "trait", "true", "type",
    "unsafe", "use", "where", "while",
];

const JS_KW: &[&str] = &[
    "as",
    "async",
    "await",
    "break",
    "case",
    "catch",
    "class",
    "const",
    "continue",
    "default",
    "delete",
    "do",
    "else",
    "enum",
    "export",
    "extends",
    "false",
    "finally",
    "for",
    "from",
    "function",
    "if",
    "import",
    "in",
    "instanceof",
    "interface",
    "let",
    "new",
    "null",
    "of",
    "readonly",
    "return",
    "static",
    "super",
    "switch",
    "this",
    "throw",
    "true",
    "try",
    "type",
    "typeof",
    "undefined",
    "var",
    "void",
    "while",
    "yield",
];

const PY_KW: &[&str] = &[
    "and", "as", "assert", "async", "await", "break", "class", "continue", "def", "del", "elif",
    "else", "except", "False", "finally", "for", "from", "global", "if", "import", "in", "is",
    "lambda", "None", "nonlocal", "not", "or", "pass", "raise", "return", "True", "try", "while",
    "with", "yield",
];

const SH_KW: &[&str] = &[
    "case", "do", "done", "elif", "else", "esac", "export", "fi", "for", "function", "if", "in",
    "local", "readonly", "return", "select", "then", "unset", "until", "while",
];

const GO_KW: &[&str] = &[
    "break",
    "case",
    "chan",
    "const",
    "continue",
    "default",
    "defer",
    "else",
    "fallthrough",
    "false",
    "for",
    "func",
    "go",
    "goto",
    "if",
    "import",
    "interface",
    "map",
    "nil",
    "package",
    "range",
    "return",
    "select",
    "struct",
    "switch",
    "true",
    "type",
    "var",
];

const SQL_KW: &[&str] = &[
    "and", "as", "asc", "between", "by", "case", "create", "delete", "desc", "distinct", "drop",
    "else", "end", "false", "from", "group", "having", "in", "inner", "insert", "into", "is",
    "join", "left", "like", "limit", "not", "null", "on", "or", "order", "outer", "right",
    "select", "set", "table", "then", "true", "union", "update", "values", "when", "where",
];

const GENERIC_KW: &[&str] = &[
    "class", "const", "else", "enum", "false", "fn", "for", "func", "function", "if", "import",
    "let", "null", "return", "struct", "true", "type", "var", "while",
];

fn lang_spec(lang: &str) -> LangSpec {
    match lang.trim().to_ascii_lowercase().as_str() {
        "rust" | "rs" => LangSpec {
            slash_comment: true,
            hash_comment: false,
            dash_comment: false,
            backtick_string: false,
            rust_lifetimes: true,
            case_insensitive_kw: false,
            keywords: RUST_KW,
        },
        "ts" | "tsx" | "js" | "jsx" | "mjs" | "cjs" | "typescript" | "javascript" => LangSpec {
            slash_comment: true,
            hash_comment: false,
            dash_comment: false,
            backtick_string: true,
            rust_lifetimes: false,
            case_insensitive_kw: false,
            keywords: JS_KW,
        },
        "py" | "python" => LangSpec {
            slash_comment: false,
            hash_comment: true,
            dash_comment: false,
            backtick_string: false,
            rust_lifetimes: false,
            case_insensitive_kw: false,
            keywords: PY_KW,
        },
        "sh" | "bash" | "zsh" | "shell" => LangSpec {
            slash_comment: false,
            hash_comment: true,
            dash_comment: false,
            backtick_string: true,
            rust_lifetimes: false,
            case_insensitive_kw: false,
            keywords: SH_KW,
        },
        "go" | "golang" => LangSpec {
            slash_comment: true,
            hash_comment: false,
            dash_comment: false,
            backtick_string: true,
            rust_lifetimes: false,
            case_insensitive_kw: false,
            keywords: GO_KW,
        },
        "sql" => LangSpec {
            slash_comment: false,
            hash_comment: false,
            dash_comment: true,
            backtick_string: false,
            rust_lifetimes: false,
            case_insensitive_kw: true,
            keywords: SQL_KW,
        },
        _ => LangSpec {
            slash_comment: true,
            hash_comment: true,
            dash_comment: false,
            backtick_string: false,
            rust_lifetimes: false,
            case_insensitive_kw: false,
            keywords: GENERIC_KW,
        },
    }
}

fn scan_rust_char_literal(chars: &[char], start: usize) -> Option<usize> {
    let next = *chars.get(start + 1)?;
    if next == '\'' {
        return None;
    }
    if next != '\\' {
        return (chars.get(start + 2) == Some(&'\'')).then_some(start + 3);
    }
    let limit = chars.len().min(start + 12);
    for (idx, &c) in chars.iter().enumerate().take(limit).skip(start + 2) {
        if c.is_whitespace() {
            return None;
        }
        if c == '\'' {
            return Some(idx + 1);
        }
    }
    None
}

fn is_keyword(word: &str, spec: LangSpec) -> bool {
    if spec.case_insensitive_kw {
        spec.keywords.iter().any(|kw| kw.eq_ignore_ascii_case(word))
    } else {
        spec.keywords.contains(&word)
    }
}

fn highlight_generic_code_line(line: &str, spec: LangSpec) -> String {
    let chars: Vec<char> = line.chars().collect();
    let mut out = String::with_capacity(line.len() + 24);
    let mut i = 0usize;
    while i < chars.len() {
        let ch = chars[i];
        if spec.slash_comment && ch == '/' && chars.get(i + 1) == Some(&'/') {
            push_range(&mut out, DIM, &chars, i, chars.len());
            break;
        }
        if spec.dash_comment && ch == '-' && chars.get(i + 1) == Some(&'-') {
            push_range(&mut out, DIM, &chars, i, chars.len());
            break;
        }
        if spec.hash_comment && ch == '#' {
            push_range(&mut out, DIM, &chars, i, chars.len());
            break;
        }
        if spec.rust_lifetimes && ch == '\'' {
            if let Some(end) = scan_rust_char_literal(&chars, i) {
                push_range(&mut out, GREEN, &chars, i, end);
                i = end;
                continue;
            }
            if chars.get(i + 1).is_some_and(|&c| is_ident_start(c)) {
                let mut end = i + 2;
                while end < chars.len() && is_ident_continue(chars[end]) {
                    end += 1;
                }
                push_range(&mut out, CYAN, &chars, i, end);
                i = end;
                continue;
            }
            out.push('\'');
            i += 1;
            continue;
        }
        if ch == '"'
            || (ch == '\'' && chars.get(i + 1) != Some(&'\''))
            || (spec.backtick_string && ch == '`')
        {
            let end = scan_quoted(&chars, i, ch);
            push_range(&mut out, GREEN, &chars, i, end);
            i = end;
            continue;
        }
        if ch.is_ascii_digit() && (i == 0 || !is_ident_continue(chars[i - 1])) {
            let end = scan_number(&chars, i);
            push_range(&mut out, YELLOW, &chars, i, end);
            i = end;
            continue;
        }
        if is_ident_start(ch) {
            let mut end = i + 1;
            while end < chars.len() && is_ident_continue(chars[end]) {
                end += 1;
            }
            let word: String = chars[i..end].iter().collect();
            if is_keyword(&word, spec) {
                push_range(&mut out, MAGENTA, &chars, i, end);
            } else {
                out.push_str(&word);
            }
            i = end;
            continue;
        }
        out.push(ch);
        i += 1;
    }
    out
}

/// Apply lightweight, theme-safe ANSI syntax highlighting to a single code-fence line.
pub(super) fn highlight_code_line(lang: &str, line: &str) -> String {
    if is_plain_text_lang(lang) {
        return highlight_plaintext_line(line);
    }
    match lang.trim().to_ascii_lowercase().as_str() {
        "json" | "jsonc" | "jsonl" => highlight_json_line(line),
        "diff" | "patch" => highlight_diff_line(line),
        "yaml" | "yml" | "toml" => highlight_yaml_toml_line(line),
        _ => highlight_generic_code_line(line, lang_spec(lang)),
    }
}

/// Wrap an ANSI-styled code line strictly at `max_w` visible columns while preserving
/// every leading and internal space verbatim and keeping SGR styles balanced across breaks.
pub(super) fn wrap_code_ansi_line(styled: &str, max_w: usize) -> Vec<String> {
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

    for tok in tokens {
        match tok {
            StyledToken::Sgr(seq) => {
                cur.push_str(&seq);
                if seq == RESET || seq == "\x1b[m" {
                    active_sgr.clear();
                } else {
                    active_sgr.push(seq);
                }
            }
            StyledToken::Osc8(opt_url) => match opt_url {
                Some(url) => {
                    cur.push_str("\x1b]8;;");
                    cur.push_str(&url);
                    cur.push_str("\x1b\\");
                    active_osc8 = Some(url);
                }
                None => {
                    cur.push_str("\x1b]8;;\x1b\\");
                    active_osc8 = None;
                }
            },
            StyledToken::Char(ch, w) => {
                if cols + w > limit && cols > 0 {
                    close_active_styles(&mut cur, &active_sgr, &active_osc8);
                    lines.push(std::mem::take(&mut cur));
                    cols = 0;
                    reopen_active_styles(&mut cur, &active_sgr, &active_osc8);
                }
                cur.push(ch);
                cols += w;
            }
        }
    }

    if cols > 0 || lines.is_empty() {
        close_active_styles(&mut cur, &active_sgr, &active_osc8);
        lines.push(cur);
    }
    lines
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tui::selection::strip_ansi;

    #[test]
    fn highlights_user_json_block_cleanly() {
        let key_val = highlight_code_line("json", r#"  "status": "unknown","#);
        assert!(key_val.contains(&format!("{CYAN}\"status\"{RESET}")));
        assert!(key_val.contains(&format!("{GREEN}\"unknown\"{RESET}")));
        assert_eq!(strip_ansi(&key_val), r#"  "status": "unknown","#);

        let bool_line = highlight_code_line("json", r#"  "success": false,"#);
        assert!(bool_line.contains(&format!("{CYAN}\"success\"{RESET}")));
        assert!(bool_line.contains(&format!("{MAGENTA}false{RESET}")));

        let num_line = highlight_code_line("json", r#"  "code": 503"#);
        assert!(num_line.contains(&format!("{YELLOW}503{RESET}")));
    }

    #[test]
    fn highlights_plaintext_bar_chart_without_coloring_labels() {
        let line = "Antes   ██████████████████████████  10.221 B";
        let rendered = highlight_code_line("text", line);
        assert!(rendered.starts_with("Antes   "));
        assert!(rendered.contains(&format!("{CYAN}██████████████████████████{RESET}")));
        assert!(rendered.ends_with("  10.221 B"));
        assert_eq!(strip_ansi(&rendered), line);

        // Plain prose without block chars stays unstyled.
        assert_eq!(highlight_code_line("text", "plain output"), "plain output");
    }

    #[test]
    fn highlights_rust_ts_bash_yaml_and_diff() {
        let rs = highlight_code_line("rust", "let x = 42; // note");
        assert!(rs.contains(&format!("{MAGENTA}let{RESET}")));
        assert!(rs.contains(&format!("{YELLOW}42{RESET}")));
        assert!(rs.contains(&format!("{DIM}// note{RESET}")));

        let ts = highlight_code_line("ts", "const msg = 'hi';");
        assert!(ts.contains(&format!("{MAGENTA}const{RESET}")));
        assert!(ts.contains(&format!("{GREEN}'hi'{RESET}")));

        let sh = highlight_code_line("bash", "export FOO=1 # env");
        assert!(sh.contains(&format!("{MAGENTA}export{RESET}")));
        assert!(sh.contains(&format!("{DIM}# env{RESET}")));

        let yml = highlight_code_line("yaml", "enabled: true # flag");
        assert!(yml.contains(&format!("{CYAN}enabled{RESET}")));
        assert!(yml.contains(&format!("{MAGENTA}true{RESET}")));
        assert!(yml.contains(&format!("{DIM}# flag{RESET}")));

        assert!(highlight_code_line("diff", "+added").starts_with(GREEN));
        assert!(highlight_code_line("diff", "-removed").starts_with(RED));
        assert!(highlight_code_line("diff", "@@ -1,2 +1,2 @@").starts_with(CYAN));
    }

    #[test]
    fn wrap_code_ansi_line_preserves_spaces_and_reopens_sgr() {
        let styled = format!("    {GREEN}\"abcdef123456\"{RESET}");
        let wrapped = wrap_code_ansi_line(&styled, 10);
        assert_eq!(wrapped.len(), 2);
        assert!(strip_ansi(&wrapped[0]).starts_with("    \"abcde"));
        assert!(wrapped[1].starts_with(GREEN));
        assert_eq!(
            wrapped.iter().map(|l| strip_ansi(l)).collect::<String>(),
            "    \"abcdef123456\""
        );
    }

    #[test]
    fn highlights_rust_lifetimes_char_literals_and_yaml_toml_edges() {
        let rs = highlight_code_line(
            "rust",
            r"fn foo<'a>(x: &'a str, c: char) -> &'static str { let _ = '\n'; x }",
        );
        assert!(rs.contains(&format!("{CYAN}'a{RESET}")));
        assert!(rs.contains(&format!("{CYAN}'static{RESET}")));
        assert!(rs.contains(&format!("{GREEN}'\\n'{RESET}")));
        assert!(rs.contains(&format!("{MAGENTA}let{RESET}")));
        assert!(!rs.contains(&format!("{GREEN}'a str")));

        // Bare URL value should not split at `https:`.
        let url_line = highlight_code_line("yaml", "url: https://example.com");
        assert!(url_line.contains(&format!("{CYAN}url{RESET}")));
        assert!(url_line.contains("https://example.com"));

        // Inline YAML array must not be styled as a bold cyan section header.
        let arr_line = highlight_code_line("yaml", "[1, 2, 3]");
        assert!(!arr_line.contains(BOLD));
        assert!(arr_line.contains(&format!("{YELLOW}1{RESET}")));

        // TOML section with trailing comment keeps both styles distinct.
        let sec = highlight_code_line("toml", "[dependencies] # deps");
        assert!(sec.contains(&format!("{BOLD}{CYAN}[dependencies]{RESET}")));
        assert!(sec.contains(&format!("{DIM}# deps{RESET}")));
    }
}
