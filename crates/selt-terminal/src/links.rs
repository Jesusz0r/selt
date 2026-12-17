//! Terminal hyperlink parser (`v0.1.80:shared/terminal-link.ts` + `src/terminal-links.ts`).

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TerminalLinkTarget {
    WebUrl(String),
    File {
        path: String,
        line: Option<usize>,
        column: Option<usize>,
    },
    TranscriptFold(u64),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TerminalLink {
    pub start_col: usize,
    pub end_col: usize,
    pub target: TerminalLinkTarget,
}

const KNOWN_EXTENSIONS: &[&str] = &[
    "ts", "tsx", "js", "jsx", "mjs", "cjs", "rs", "py", "go", "java", "c", "cpp", "cc", "cxx", "h",
    "hpp", "cs", "rb", "php", "swift", "kt", "scala", "sh", "bash", "zsh", "fish", "ps1", "bat",
    "cmd", "json", "jsonl", "json5", "yaml", "yml", "toml", "html", "htm", "css", "scss", "sass",
    "less", "sql", "md", "markdown", "mdx", "txt", "xml", "svg", "env", "lock", "vue", "svelte",
    "astro", "graphql", "gql", "proto", "ini", "cfg", "conf", "diff", "patch", "log", "csv", "tsv",
    "png", "jpg", "jpeg", "gif", "webp", "pdf",
];

const KNOWN_FILENAMES: &[&str] = &[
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

fn strip_trailing_punctuation(raw: &str) -> &str {
    let mut opens = raw.bytes().filter(|&b| b == b'(').count();
    let mut closes = raw.bytes().filter(|&b| b == b')').count();
    let mut s = raw;
    while !s.is_empty() && !s.ends_with("://") {
        let last = s.as_bytes()[s.len() - 1];
        if matches!(last, b'.' | b',' | b';' | b'!' | b'?' | b':') {
            s = &s[..s.len() - 1];
        } else if last == b')' && closes > opens {
            s = &s[..s.len() - 1];
            closes -= 1;
        } else {
            let _ = opens;
            break;
        }
    }
    let _ = &mut opens;
    s
}

#[inline]
fn starts_with_ignore_ascii_case(s: &str, prefix: &str) -> bool {
    s.len() >= prefix.len() && s.as_bytes()[..prefix.len()].eq_ignore_ascii_case(prefix.as_bytes())
}

fn is_host_port_prefix(s: &str) -> bool {
    for prefix in ["localhost:", "127.0.0.1:", "0.0.0.0:", "[::1]:"] {
        if starts_with_ignore_ascii_case(s, prefix) {
            let rest = &s[prefix.len()..];
            let port_end = rest
                .as_bytes()
                .iter()
                .position(|b| !b.is_ascii_digit())
                .unwrap_or(rest.len());
            if (2..=5).contains(&port_end)
                && (port_end == rest.len() || rest.as_bytes()[port_end] == b'/')
            {
                return true;
            }
        }
    }
    false
}

/// Validates and normalizes an http(s) terminal URL, rejecting embedded credentials.
pub fn terminal_web_url(raw: &str) -> Option<String> {
    let trimmed = strip_trailing_punctuation(raw.trim());
    if trimmed.is_empty() || trimmed.bytes().any(|b| b < 0x20 || b == 0x7f) {
        return None;
    }
    let (candidate, after_scheme) = if is_host_port_prefix(trimmed) {
        let with_scheme = format!("http://{trimmed}");
        let authority_start = "http://".len();
        (with_scheme, authority_start)
    } else if starts_with_ignore_ascii_case(trimmed, "https://") {
        ("https://".len() < trimmed.len()).then(|| (trimmed.to_string(), "https://".len()))?
    } else if starts_with_ignore_ascii_case(trimmed, "http://") {
        ("http://".len() < trimmed.len()).then(|| (trimmed.to_string(), "http://".len()))?
    } else {
        return None;
    };
    let authority = candidate[after_scheme..].split(['/', '?', '#']).next()?;
    if authority.is_empty() || authority.contains('@') {
        return None;
    }
    Some(candidate)
}

/// Returns true when `clean_path` looks like a source file or config openable in the editor.
pub fn is_recognized_terminal_path(clean_path: &str) -> bool {
    let base_name = clean_path.rsplit(['/', '\\']).next().unwrap_or("");
    if base_name.is_empty() {
        return false;
    }
    let ext = base_name
        .rfind('.')
        .filter(|&dot| dot > 0)
        .map(|dot| &base_name[dot + 1..])
        .unwrap_or("");
    let has_dir = clean_path.contains('/') || clean_path.contains('\\');
    (!ext.is_empty()
        && KNOWN_EXTENSIONS
            .iter()
            .any(|known| ext.eq_ignore_ascii_case(known)))
        || KNOWN_FILENAMES
            .iter()
            .any(|known| base_name.eq_ignore_ascii_case(known))
        || (has_dir
            && (1..=10).contains(&ext.len())
            && ext.bytes().all(|b| b.is_ascii_alphanumeric()))
}

fn percent_decode(raw: &str) -> String {
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let (Some(h), Some(l)) = (
                (bytes[i + 1] as char).to_digit(16),
                (bytes[i + 2] as char).to_digit(16),
            )
        {
            out.push(((h << 4) | l) as u8);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn parse_line_col_suffix(s: &str) -> (&str, Option<usize>, Option<usize>) {
    // `#L42` or `#L42-L50`
    if let Some(hash) = s.rfind("#L") {
        let rest = &s[hash + 2..];
        let digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
        if !digits.is_empty()
            && let Ok(line) = digits.parse::<usize>()
        {
            return (&s[..hash], Some(line), None);
        }
    }
    // Strip markdown heading fragments such as `docs/seo/README.md#fase-1`.
    let s = if let Some(hash) = s.find('#')
        && hash > 0
    {
        &s[..hash]
    } else {
        s
    };
    // `path(line[, col])`
    if s.ends_with(')')
        && let Some(open) = s.rfind('(')
    {
        let inside = &s[open + 1..s.len() - 1];
        let mut parts = inside.split(',');
        if let Some(l_raw) = parts.next()
            && let Ok(line) = l_raw.trim().parse::<usize>()
        {
            let col = parts.next().and_then(|c| c.trim().parse::<usize>().ok());
            if parts.next().is_none() {
                return (&s[..open], Some(line), col);
            }
        }
    }
    // `path:line[:col]` (careful not to strip Windows `C:\`)
    let parts: Vec<&str> = s.rsplitn(3, ':').collect();
    if parts.len() >= 2 && parts[0].bytes().all(|b| b.is_ascii_digit()) && !parts[0].is_empty() {
        if parts.len() == 3
            && parts[1].bytes().all(|b| b.is_ascii_digit())
            && !parts[1].is_empty()
            && let (Ok(line), Ok(col)) = (parts[1].parse::<usize>(), parts[0].parse::<usize>())
        {
            return (parts[2], Some(line), Some(col));
        }
        if let Ok(line) = parts[0].parse::<usize>() {
            let cut = s.len() - parts[0].len() - 1;
            return (&s[..cut], Some(line), None);
        }
    }
    (s, None, None)
}

fn parse_target_reference(target: &str, diff_header: bool) -> Option<TerminalLinkTarget> {
    let mut cleaned = strip_trailing_punctuation(target.trim()).to_string();
    if cleaned.is_empty() {
        return None;
    }
    if let Some(scheme_pos) = cleaned.find("://") {
        let scheme = &cleaned[..scheme_pos];
        if !scheme.eq_ignore_ascii_case("file") {
            return None;
        }
        cleaned = cleaned["file://".len()..].to_string();
        if let Some(rest) = cleaned.strip_prefix("localhost/") {
            cleaned = format!("/{rest}");
        }
    }
    cleaned = percent_decode(&cleaned);
    let (base, line, column) = parse_line_col_suffix(&cleaned);
    let clean_path = if diff_header {
        base.strip_prefix("a/")
            .or_else(|| base.strip_prefix("b/"))
            .unwrap_or(base)
    } else {
        base
    };
    if !is_recognized_terminal_path(clean_path) {
        return None;
    }
    Some(TerminalLinkTarget::File {
        path: clean_path.to_string(),
        line,
        column,
    })
}

fn is_diff_header_target(line: &str, byte_start: usize) -> bool {
    let prefix = &line[..byte_start];
    let p_trim = prefix.trim_end_matches([' ', '\t']);
    prefix.len() > p_trim.len()
        && (p_trim == "---"
            || p_trim == "+++"
            || p_trim == "diff --git"
            || (p_trim.starts_with("diff --git ") && p_trim.split_whitespace().count() == 3))
}

fn push_if_non_overlapping(
    links: &mut Vec<(usize, usize, TerminalLinkTarget)>,
    start: usize,
    end: usize,
    target: TerminalLinkTarget,
) {
    if start >= end {
        return;
    }
    if links.iter().any(|(s, e, _)| start < *e && end > *s) {
        return;
    }
    links.push((start, end, target));
}

fn paren_col_suffix_len(rest: &str) -> Option<usize> {
    let after_comma = rest.strip_prefix(',')?;
    let trimmed = after_comma.trim_start();
    let ws = after_comma.len() - trimmed.len();
    let close = trimmed.find(')')?;
    let digits = &trimmed[..close];
    (!digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit())).then_some(1 + ws + close + 1)
}

fn byte_to_char_col(line: &str, byte_idx: usize) -> usize {
    line[..byte_idx.min(line.len())].chars().count()
}

/// Scans one rendered terminal line for URLs, Markdown links, `file://` URIs, quoted paths, and file references.
pub fn parse_terminal_links(line: &str) -> Vec<TerminalLink> {
    if line.is_empty() {
        return Vec::new();
    }
    let mut raw_links: Vec<(usize, usize, TerminalLinkTarget)> = Vec::new();
    let bytes = line.as_bytes();

    // 1. Web URLs (`http://`, `https://`, `localhost:PORT`, `127.0.0.1:PORT`, etc.)
    let mut i = 0;
    while i < bytes.len() {
        let rest = &line[i..];
        let b = bytes[i];
        if matches!(b, b'h' | b'H' | b'l' | b'L' | b'1' | b'0' | b'[')
            && (starts_with_ignore_ascii_case(rest, "https://")
                || starts_with_ignore_ascii_case(rest, "http://")
                || is_host_port_prefix(rest))
        {
            let token_len = rest.find(char::is_whitespace).unwrap_or(rest.len());
            let clean = strip_trailing_punctuation(&rest[..token_len]);
            if let Some(url) = terminal_web_url(clean) {
                push_if_non_overlapping(
                    &mut raw_links,
                    i,
                    i + clean.len(),
                    TerminalLinkTarget::WebUrl(url),
                );
                i += token_len;
                continue;
            }
        }
        let step = rest.chars().next().map_or(1, char::len_utf8);
        i += step;
    }

    // 2. Markdown `[label](target)`
    i = 0;
    while i < bytes.len() {
        if bytes[i] == b'['
            && let Some(close_br) = line[i + 1..].find(']')
        {
            let after_br = i + 1 + close_br + 1;
            if line[after_br..].starts_with('(')
                && let Some(close_p) = line[after_br + 1..].find(')')
            {
                let target_str = &line[after_br + 1..after_br + 1 + close_p];
                let end = after_br + 1 + close_p + 1;
                if let Some(url) = terminal_web_url(target_str) {
                    push_if_non_overlapping(
                        &mut raw_links,
                        i,
                        end,
                        TerminalLinkTarget::WebUrl(url),
                    );
                } else if let Some(file) = parse_target_reference(target_str, false) {
                    push_if_non_overlapping(&mut raw_links, i, end, file);
                }
                i = end;
                continue;
            }
        }
        i += line[i..].chars().next().map_or(1, char::len_utf8);
    }

    // 3. `file://` URIs
    let mut search_from = 0;
    while let Some(rel) = line[search_from..].find("file://") {
        let start = search_from + rel;
        let rest = &line[start..];
        let token_len = rest
            .find(|c: char| {
                c.is_whitespace() || matches!(c, '"' | '\'' | '`' | '[' | ']' | '{' | '}')
            })
            .unwrap_or(rest.len());
        let trimmed = strip_trailing_punctuation(&rest[..token_len]);
        if let Some(target) = parse_target_reference(trimmed, false) {
            push_if_non_overlapping(&mut raw_links, start, start + trimmed.len(), target);
        }
        search_from = start + token_len.max(7);
    }

    // 4. Quoted paths `"..."`, `'...'`, `` `...` ``
    i = 0;
    while i < bytes.len() {
        let q = bytes[i];
        if matches!(q, b'"' | b'\'' | b'`')
            && let Some(close_rel) = line[i + 1..].find(q as char)
        {
            let inner = &line[i + 1..i + 1 + close_rel];
            let end = i + 1 + close_rel + 1;
            if let Some(target) = parse_target_reference(inner, false) {
                push_if_non_overlapping(&mut raw_links, i, end, target);
            }
            i = end;
            continue;
        }
        i += line[i..].chars().next().map_or(1, char::len_utf8);
    }

    // 5. Unquoted file tokens
    i = 0;
    while i < bytes.len() {
        let Some(ch) = line[i..].chars().next() else {
            break;
        };
        let is_delim = ch.is_whitespace()
            || matches!(
                ch,
                '"' | '\'' | '`' | '(' | '[' | '{' | '<' | '>' | '=' | ',' | ':'
            );
        if is_delim {
            i += ch.len_utf8();
            continue;
        }
        let mut end = i;
        while end < bytes.len() {
            let Some(c) = line[end..].chars().next() else {
                break;
            };
            if c == ','
                && line[i..end].contains('(')
                && let Some(ext_len) = paren_col_suffix_len(&line[end..])
            {
                end += ext_len;
                break;
            }
            if c.is_whitespace()
                || matches!(
                    c,
                    '"' | '\'' | '`' | '[' | ']' | '{' | '}' | '<' | '>' | ','
                )
            {
                break;
            }
            end += c.len_utf8();
        }
        let token = strip_trailing_punctuation(&line[i..end]);
        if !token.is_empty()
            && let Some(target) = parse_target_reference(token, is_diff_header_target(line, i))
        {
            push_if_non_overlapping(&mut raw_links, i, i + token.len(), target);
        }
        i = end.max(i + ch.len_utf8());
    }

    raw_links.sort_by_key(|(s, _, _)| *s);
    raw_links
        .into_iter()
        .map(|(s, e, target)| TerminalLink {
            start_col: byte_to_char_col(line, s),
            end_col: byte_to_char_col(line, e),
            target,
        })
        .collect()
}

pub fn link_at_col(line: &str, col: usize) -> Option<TerminalLinkTarget> {
    parse_terminal_links(line)
        .into_iter()
        .find(|link| col >= link.start_col && col < link.end_col)
        .map(|link| link.target)
}

/// Parses an OSC 8 terminal hyperlink URI (`v0.1.80:shared/terminal-link.ts` + `pty-view.ts`).
pub fn parse_osc8_hyperlink(uri: &str) -> Option<TerminalLinkTarget> {
    let trimmed = uri.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Some(rest) = trimmed
        .strip_prefix("selt-transcript://")
        .or_else(|| trimmed.strip_prefix("selt-transcript:"))
    {
        let digits = rest.trim_end_matches('/');
        if let Ok(id) = digits.parse::<u64>() {
            return Some(TerminalLinkTarget::TranscriptFold(id));
        }
        return None;
    }
    if let Some(after) = trimmed.strip_prefix("file://selt.local/") {
        let query = after.trim_start_matches('?');
        for pair in query.split('&') {
            if let Some(val) = pair.strip_prefix("target=") {
                let decoded = percent_decode(val);
                if let Some(target) = parse_target_reference(&decoded, false) {
                    return Some(target);
                }
                return Some(TerminalLinkTarget::File {
                    path: decoded,
                    line: None,
                    column: None,
                });
            }
        }
        return None;
    }
    if let Some(target) = parse_target_reference(trimmed, false) {
        return Some(target);
    }
    terminal_web_url(trimmed).map(TerminalLinkTarget::WebUrl)
}

/// Returns true for local dev-server URLs that open inside the built-in Web Preview first
/// (`v0.1.80:shared/preview.ts:isAllowedPreviewUrl`).
pub fn is_allowed_preview_url(url: &str) -> bool {
    let lower = url.trim().to_ascii_lowercase();
    let rest = if let Some(r) = lower.strip_prefix("http://") {
        r
    } else if let Some(r) = lower.strip_prefix("https://") {
        r
    } else {
        return false;
    };
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    if authority.is_empty() || authority.contains('@') {
        return false;
    }
    let host = if let Some(after_bracket) = authority.strip_prefix('[') {
        after_bracket.split(']').next().unwrap_or("")
    } else {
        authority.split(':').next().unwrap_or("")
    };
    host == "localhost" || host == "127.0.0.1" || host == "::1" || host.ends_with(".localhost")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_file_line_col_diff_markdown_and_web_links_matching_v0180() {
        assert_eq!(
            link_at_col("error at src/main.rs:42:7 in build", 12),
            Some(TerminalLinkTarget::File {
                path: "src/main.rs".into(),
                line: Some(42),
                column: Some(7),
            })
        );
        assert_eq!(
            link_at_col("see Cargo.toml(10, 2) or src/app.rs#L12", 6),
            Some(TerminalLinkTarget::File {
                path: "Cargo.toml".into(),
                line: Some(10),
                column: Some(2),
            })
        );
        assert_eq!(
            link_at_col("see Cargo.toml(10, 2) or src/app.rs#L12", 28),
            Some(TerminalLinkTarget::File {
                path: "src/app.rs".into(),
                line: Some(12),
                column: None,
            })
        );
        assert_eq!(
            link_at_col("open file:///tmp/demo.rs:5 now", 10),
            Some(TerminalLinkTarget::File {
                path: "/tmp/demo.rs".into(),
                line: Some(5),
                column: None,
            })
        );
        assert_eq!(
            link_at_col("--- a/src/lib.rs", 6),
            Some(TerminalLinkTarget::File {
                path: "src/lib.rs".into(),
                line: None,
                column: None,
            })
        );
        assert_eq!(
            link_at_col("click [docs](src/lib.rs:9) for details", 10),
            Some(TerminalLinkTarget::File {
                path: "src/lib.rs".into(),
                line: Some(9),
                column: None,
            })
        );
        assert_eq!(
            link_at_col("visit https://example.com/a(b).", 10),
            Some(TerminalLinkTarget::WebUrl(
                "https://example.com/a(b)".into()
            ))
        );
        assert_eq!(
            link_at_col("server on localhost:3000/api ready", 14),
            Some(TerminalLinkTarget::WebUrl(
                "http://localhost:3000/api".into()
            ))
        );
        assert_eq!(terminal_web_url("https://user:pass@example.com"), None);

        assert_eq!(
            parse_osc8_hyperlink("selt-transcript://42"),
            Some(TerminalLinkTarget::TranscriptFold(42))
        );
        assert_eq!(
            parse_osc8_hyperlink("file://selt.local/?target=src%2Fmain.rs%3A10"),
            Some(TerminalLinkTarget::File {
                path: "src/main.rs".into(),
                line: Some(10),
                column: None,
            })
        );
        assert_eq!(
            parse_osc8_hyperlink("file://selt.local/?target=docs%2Fseo%2F01-base-tecnica.md"),
            Some(TerminalLinkTarget::File {
                path: "docs/seo/01-base-tecnica.md".into(),
                line: None,
                column: None,
            })
        );
        assert_eq!(
            parse_osc8_hyperlink("file://selt.local/?target=docs%2Fseo%2FREADME.md%23fase-1"),
            Some(TerminalLinkTarget::File {
                path: "docs/seo/README.md".into(),
                line: None,
                column: None,
            })
        );
        assert!(is_allowed_preview_url("http://localhost:5173/app"));
        assert!(is_allowed_preview_url("http://127.0.0.1:3000"));
        assert!(!is_allowed_preview_url("https://example.com"));
    }

    #[test]
    fn parses_case_insensitive_urls_on_large_wrapped_lines_without_quadratic_scan() {
        let mut long_line = "x".repeat(16_000);
        long_line.push_str(" HTTPS://Example.COM/path LOCALHOST:8080/api");
        let links = parse_terminal_links(&long_line);
        assert_eq!(links.len(), 2);
        assert_eq!(
            links[0].target,
            TerminalLinkTarget::WebUrl("HTTPS://Example.COM/path".into())
        );
        assert_eq!(
            links[1].target,
            TerminalLinkTarget::WebUrl("http://LOCALHOST:8080/api".into())
        );
    }

    #[test]
    fn push_if_non_overlapping_rejects_strict_containment() {
        let mut raw = Vec::new();
        push_if_non_overlapping(
            &mut raw,
            5,
            15,
            TerminalLinkTarget::WebUrl("https://a.test".into()),
        );
        // Strictly containing span [0, 20) must be rejected as overlapping [5, 15).
        push_if_non_overlapping(
            &mut raw,
            0,
            20,
            TerminalLinkTarget::File {
                path: "src/lib.rs".into(),
                line: None,
                column: None,
            },
        );
        assert_eq!(raw.len(), 1);
        assert_eq!((raw[0].0, raw[0].1), (5, 15));
    }
}
