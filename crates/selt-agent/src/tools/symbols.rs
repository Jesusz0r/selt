//! Ultra-fast multi-language code intelligence tool (`symbols`):
//! - `outline`: zero-allocation lexical symbol extraction with comment/string/raw-string
//!   state machines and brace/indentation line-span tracking.
//! - `search`: workspace-wide fuzzy symbol definition search with CamelCase/snake_case boundary
//!   scoring backed by a freshness-stamped per-file symbol cache.
//! - `repo_map`: Personalized Sparse Power-Iteration PageRank over the IDF-weighted cross-file
//!   symbol reference graph, surfacing the architecturally central files and symbols of any repo.

use std::collections::{BTreeMap, HashSet};
use std::fs::{self, File};
use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::{Arc, OnceLock, RwLock};

use globset::{GlobBuilder, GlobMatcher};
use selt_shared::permissions::AgentPermissionMode;
use serde_json::{Value, json};

use crate::permissions::{is_blocked_external_read_path, is_secret_credential_read_path};
use crate::skills::{FileStamp, is_under_root};
use crate::tool_dispatch::{SchemaType, ToolSchema};
use crate::tools::fs_index::{
    FxHashMap, RefreshMode, get_or_refresh_workspace_index, search_worker_threads,
};
use crate::tools::fs_search::{SEARCH_GLOB_SYNTAX_ERROR, is_valid_search_glob};
use crate::tools::fs_tools::{gate_secret_read, resolve_read_path};
use crate::tools::{BuiltinToolDef, ToolContext, ToolExecResult};

pub const SYMBOLS_TOOL_NAME: &str = "symbols";
const MAX_SYMBOL_FILE_BYTES: u64 = 1024 * 1024;
const MAX_OUTLINE_BYTES: usize = 32 * 1024;
const DEFAULT_REPO_MAP_BYTES: usize = 16 * 1024;
const MAX_REPO_MAP_BYTES: usize = 32 * 1024;
const DEFAULT_SEARCH_LIMIT: usize = 30;
const MAX_SEARCH_LIMIT: usize = 100;
const DEFAULT_REPO_MAP_FILES: usize = 25;
const MAX_REPO_MAP_FILES: usize = 80;
const MAX_CACHED_SYMBOL_FILES: usize = 8_192;
const PAGERANK_DAMPING: f64 = 0.85;
const PAGERANK_MAX_ITERS: usize = 30;
const PAGERANK_EPS: f64 = 1e-6;
const MAX_SIGNATURE_CHARS: usize = 140;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Language {
    Rust,
    TypeScript,
    Python,
    Go,
    CFamily,
    JvmDotNetSwift,
    Ruby,
    Blood,
    Markdown,
}

impl Language {
    fn from_path(path: &Path) -> Option<Self> {
        let ext = path.extension()?.to_str()?;
        if ext.eq_ignore_ascii_case("rs") {
            Some(Self::Rust)
        } else if ext.eq_ignore_ascii_case("ts")
            || ext.eq_ignore_ascii_case("tsx")
            || ext.eq_ignore_ascii_case("js")
            || ext.eq_ignore_ascii_case("jsx")
            || ext.eq_ignore_ascii_case("mjs")
            || ext.eq_ignore_ascii_case("cjs")
            || ext.eq_ignore_ascii_case("mts")
            || ext.eq_ignore_ascii_case("cts")
        {
            Some(Self::TypeScript)
        } else if ext.eq_ignore_ascii_case("py") || ext.eq_ignore_ascii_case("pyi") {
            Some(Self::Python)
        } else if ext.eq_ignore_ascii_case("go") {
            Some(Self::Go)
        } else if ext.eq_ignore_ascii_case("c")
            || ext.eq_ignore_ascii_case("h")
            || ext.eq_ignore_ascii_case("cc")
            || ext.eq_ignore_ascii_case("cpp")
            || ext.eq_ignore_ascii_case("cxx")
            || ext.eq_ignore_ascii_case("hpp")
            || ext.eq_ignore_ascii_case("hh")
            || ext.eq_ignore_ascii_case("hxx")
        {
            Some(Self::CFamily)
        } else if ext.eq_ignore_ascii_case("java")
            || ext.eq_ignore_ascii_case("kt")
            || ext.eq_ignore_ascii_case("kts")
            || ext.eq_ignore_ascii_case("cs")
            || ext.eq_ignore_ascii_case("swift")
        {
            Some(Self::JvmDotNetSwift)
        } else if ext.eq_ignore_ascii_case("rb") {
            Some(Self::Ruby)
        } else if ext.eq_ignore_ascii_case("blood") {
            Some(Self::Blood)
        } else if ext.eq_ignore_ascii_case("md") || ext.eq_ignore_ascii_case("mdx") {
            Some(Self::Markdown)
        } else {
            None
        }
    }

    fn is_code(self) -> bool {
        self != Self::Markdown
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExtractedSymbol {
    pub kind: &'static str,
    pub name: String,
    pub parent: Option<String>,
    pub signature: String,
    pub start_line: usize,
    pub end_line: usize,
}

pub fn symbols_tool_definition() -> BuiltinToolDef {
    let mut props = BTreeMap::new();
    for k in ["action", "path", "query", "glob", "kind"] {
        props.insert(
            k.to_string(),
            ToolSchema {
                kind: SchemaType::String,
                min_length: Some(1),
                ..Default::default()
            },
        );
    }
    for (k, min, max) in [
        ("start_line", 1.0, 1_000_000.0),
        ("end_line", 1.0, 1_000_000.0),
        ("limit", 1.0, MAX_SEARCH_LIMIT as f64),
        ("max_files", 1.0, MAX_REPO_MAP_FILES as f64),
        ("max_bytes", 512.0, MAX_REPO_MAP_BYTES as f64),
    ] {
        props.insert(
            k.to_string(),
            ToolSchema {
                kind: SchemaType::Integer,
                minimum: Some(min),
                maximum: Some(max),
                ..Default::default()
            },
        );
    }
    props.insert(
        "focus_files".to_string(),
        ToolSchema {
            kind: SchemaType::Array,
            min_items: Some(1),
            max_items: Some(32),
            items: Some(Box::new(ToolSchema {
                kind: SchemaType::String,
                min_length: Some(1),
                ..Default::default()
            })),
            ..Default::default()
        },
    );

    BuiltinToolDef {
        name: SYMBOLS_TOOL_NAME,
        wire_definition: json!({
            "name": SYMBOLS_TOOL_NAME,
            "description": "Fast structural code intelligence (read-only, /plan-safe). action='outline' extracts functions/structs/classes/traits/impls/headings with line spans from a file without reading the full file; action='search' fuzzy-searches symbol definitions across the workspace; action='repo_map' builds a PageRank-ranked architectural map of the most central files and symbols (optionally personalized around focus_files).",
            "input_schema": {
                "type": "object",
                "additionalProperties": false,
                "required": ["action"],
                "properties": {
                    "action": { "type": "string", "enum": ["outline", "search", "repo_map"] },
                    "path": { "type": "string", "minLength": 1, "description": "File path (outline) or directory scope (search/repo_map)." },
                    "query": { "type": "string", "minLength": 1, "description": "Symbol name query for action='search'." },
                    "glob": { "type": "string", "minLength": 1, "description": "Optional glob filter (e.g. '*.rs', 'src/**')." },
                    "kind": { "type": "string", "minLength": 1, "description": "Optional symbol kind filter (fn, struct, enum, trait, impl, class, interface, type, const, mod, heading)." },
                    "start_line": { "type": "integer", "minimum": 1 },
                    "end_line": { "type": "integer", "minimum": 1 },
                    "limit": { "type": "integer", "minimum": 1, "maximum": MAX_SEARCH_LIMIT },
                    "focus_files": {
                        "type": "array",
                        "minItems": 1,
                        "maxItems": 32,
                        "items": { "type": "string", "minLength": 1 },
                        "description": "Project-relative files to personalize PageRank around (repo_map)."
                    },
                    "max_files": { "type": "integer", "minimum": 1, "maximum": MAX_REPO_MAP_FILES },
                    "max_bytes": { "type": "integer", "minimum": 512, "maximum": MAX_REPO_MAP_BYTES }
                }
            }
        }),
        schema: ToolSchema {
            kind: SchemaType::Object,
            additional_properties: Some(false),
            required: vec!["action".to_string()],
            properties: props,
            ..Default::default()
        },
    }
}

#[inline]
fn is_ident_start(b: u8) -> bool {
    b.is_ascii_alphabetic() || b == b'_' || b == b'$'
}

#[inline]
fn is_ident_continue(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_' || b == b'$'
}

fn clean_signature(raw: &str) -> String {
    let trimmed = raw.trim();
    let cut = trimmed
        .find('{')
        .or_else(|| trimmed.find("=>"))
        .unwrap_or(trimmed.len());
    let head = trimmed[..cut].trim().trim_end_matches(';').trim();
    let compact: String = head.split_whitespace().collect::<Vec<_>>().join(" ");
    if compact.chars().count() <= MAX_SIGNATURE_CHARS {
        compact
    } else {
        let mut s: String = compact.chars().take(MAX_SIGNATURE_CHARS - 1).collect();
        s.push('…');
        s
    }
}

/// Strip string literals and comments from one code line while carrying multi-line block-comment
/// and triple-quote state across lines, returning the code-only line and net brace delta.
struct LineLexState {
    block_comment_depth: usize,
    in_triple_quote: Option<u8>,
    in_backtick_string: bool,
    in_raw_string_hashes: Option<usize>,
    nested_block_comments: bool,
    hash_comments: bool,
    backtick_multiline: bool,
}

impl LineLexState {
    fn for_lang(lang: Language) -> Self {
        Self {
            block_comment_depth: 0,
            in_triple_quote: None,
            in_backtick_string: false,
            in_raw_string_hashes: None,
            nested_block_comments: matches!(lang, Language::Rust | Language::Blood),
            hash_comments: matches!(lang, Language::Python | Language::Ruby),
            backtick_multiline: matches!(lang, Language::TypeScript | Language::Go),
        }
    }

    /// Scan `line` into caller-reused `out`, returning `(brace_opens, brace_closes)`.
    fn scan_line_into(&mut self, line: &str, out: &mut String) -> (usize, usize) {
        out.clear();
        let bytes = line.as_bytes();
        let mut i = 0usize;
        let mut opens = 0usize;
        let mut closes = 0usize;
        let mut in_quote: Option<u8> = None;

        while i < bytes.len() {
            let b = bytes[i];
            if let Some(hashes) = self.in_raw_string_hashes {
                if b == b'"' {
                    let mut matched = 0usize;
                    while matched < hashes && bytes.get(i + 1 + matched) == Some(&b'#') {
                        matched += 1;
                    }
                    if matched == hashes {
                        self.in_raw_string_hashes = None;
                        i += 1 + hashes;
                        continue;
                    }
                }
                i += 1;
                continue;
            }
            if let Some(tq) = self.in_triple_quote {
                if i + 2 < bytes.len() && bytes[i] == tq && bytes[i + 1] == tq && bytes[i + 2] == tq
                {
                    self.in_triple_quote = None;
                    i += 3;
                } else {
                    i += 1;
                }
                continue;
            }
            if self.in_backtick_string {
                if b == b'\\' && i + 1 < bytes.len() {
                    i += 2;
                    continue;
                }
                if b == b'`' {
                    self.in_backtick_string = false;
                }
                i += 1;
                continue;
            }
            if self.block_comment_depth > 0 {
                if self.nested_block_comments && b == b'/' && bytes.get(i + 1) == Some(&b'*') {
                    self.block_comment_depth += 1;
                    i += 2;
                    continue;
                }
                if b == b'*' && bytes.get(i + 1) == Some(&b'/') {
                    self.block_comment_depth -= 1;
                    i += 2;
                    continue;
                }
                i += 1;
                continue;
            }
            if let Some(q) = in_quote {
                if b == b'\\' && i + 1 < bytes.len() {
                    i += 2;
                    continue;
                }
                if b == q {
                    in_quote = None;
                }
                i += 1;
                continue;
            }

            if self.hash_comments && b == b'#' {
                break;
            }
            if !self.hash_comments && b == b'/' && bytes.get(i + 1) == Some(&b'/') {
                break;
            }
            if !self.hash_comments && b == b'/' && bytes.get(i + 1) == Some(&b'*') {
                self.block_comment_depth = 1;
                i += 2;
                continue;
            }
            if self.hash_comments
                && (b == b'"' || b == b'\'')
                && i + 2 < bytes.len()
                && bytes[i + 1] == b
                && bytes[i + 2] == b
            {
                self.in_triple_quote = Some(b);
                i += 3;
                continue;
            }
            if self.backtick_multiline && b == b'`' {
                self.in_backtick_string = true;
                i += 1;
                continue;
            }
            if self.nested_block_comments && b == b'r' {
                let mut hashes = 0usize;
                let mut k = i + 1;
                while bytes.get(k) == Some(&b'#') {
                    hashes += 1;
                    k += 1;
                }
                if bytes.get(k) == Some(&b'"')
                    && (hashes > 0 || i == 0 || !is_ident_continue(bytes[i - 1]))
                {
                    self.in_raw_string_hashes = Some(hashes);
                    i = k + 1;
                    continue;
                }
            }
            if b == b'"' {
                in_quote = Some(b'"');
                i += 1;
                continue;
            }
            // In Rust/Blood, single quotes can be lifetimes (`'a`, `'static`), so only treat `'x'`
            // char literals as quotes.
            if b == b'\'' {
                if self.nested_block_comments {
                    if bytes.get(i + 1) == Some(&b'\\') {
                        if let Some(end) = memchr::memchr(b'\'', &bytes[(i + 2).min(bytes.len())..])
                        {
                            i = i + 2 + end + 1;
                            continue;
                        }
                    } else if bytes.get(i + 2) == Some(&b'\'') {
                        i += 3;
                        continue;
                    }
                } else {
                    in_quote = Some(b'\'');
                    i += 1;
                    continue;
                }
            }

            // Bulk-copy contiguous plain-code spans (including UTF-8) until next special byte.
            let seg_start = i;
            while i < bytes.len() {
                let c = bytes[i];
                if c == b'{' {
                    opens += 1;
                    i += 1;
                } else if c == b'}' {
                    closes += 1;
                    i += 1;
                } else if c == b'"'
                    || c == b'\''
                    || (self.hash_comments && c == b'#')
                    || (!self.hash_comments && c == b'/')
                    || (self.backtick_multiline && c == b'`')
                    || (self.nested_block_comments && c == b'r')
                {
                    break;
                } else {
                    i += 1;
                }
            }
            if i > seg_start {
                out.push_str(&line[seg_start..i]);
            } else if i < bytes.len() {
                // Single special byte that didn't open a comment/string (e.g., standalone `/` or `r`).
                out.push(bytes[i] as char);
                i += 1;
            }
        }
        (opens, closes)
    }
}

fn take_ident(s: &str) -> Option<&str> {
    let trimmed = s.trim_start();
    let bytes = trimmed.as_bytes();
    if bytes.is_empty() || !is_ident_start(bytes[0]) {
        return None;
    }
    let len = bytes.iter().take_while(|&&b| is_ident_continue(b)).count();
    Some(&trimmed[..len])
}

fn strip_rust_vis_and_quals(mut s: &str) -> &str {
    loop {
        s = s.trim_start();
        if let Some(rest) = s.strip_prefix("pub") {
            if rest.starts_with('(') {
                if let Some(close) = rest.find(')') {
                    s = &rest[close + 1..];
                    continue;
                }
            } else if rest.starts_with(char::is_whitespace) {
                s = rest;
                continue;
            }
        }
        let mut stripped = false;
        for kw in ["default ", "async ", "unsafe ", "extern "] {
            if let Some(rest) = s.strip_prefix(kw) {
                s = rest;
                if kw == "extern " {
                    let t = s.trim_start();
                    if let Some(after_q) = t.strip_prefix('"')
                        && let Some(end_q) = after_q.find('"')
                    {
                        s = &after_q[end_q + 1..];
                    }
                }
                stripped = true;
                break;
            }
        }
        if !stripped
            && let Some(rest) = s.strip_prefix("const ")
            && (rest.trim_start().starts_with("fn ")
                || rest.trim_start().starts_with("unsafe ")
                || rest.trim_start().starts_with("extern "))
        {
            s = rest;
            stripped = true;
        }
        if !stripped {
            break;
        }
    }
    s.trim_start()
}

fn parse_rust_or_blood_line(code: &str, lang: Language) -> Option<(&'static str, String, bool)> {
    let trimmed = code.trim();
    if trimmed.is_empty() || trimmed.starts_with('#') || trimmed.starts_with("use ") {
        return None;
    }
    if let Some(rest) = trimmed.strip_prefix("macro_rules!")
        && let Some(name) = take_ident(rest)
    {
        return Some(("macro", name.to_string(), false));
    }
    let s = strip_rust_vis_and_quals(trimmed);
    for (kw, kind, is_container) in [
        ("fn ", "fn", false),
        ("struct ", "struct", true),
        ("enum ", "enum", true),
        ("trait ", "trait", true),
        ("type ", "type", false),
        ("mod ", "mod", true),
        ("static ", "const", false),
        ("const ", "const", false),
    ] {
        if let Some(rest) = s.strip_prefix(kw)
            && let Some(name) = take_ident(rest)
        {
            return Some((kind, name.to_string(), is_container));
        }
    }
    if lang == Language::Blood {
        for (kw, kind, is_container) in [("effect ", "trait", true), ("handler ", "impl", true)] {
            if let Some(rest) = s.strip_prefix(kw)
                && let Some(name) = take_ident(rest)
            {
                return Some((kind, name.to_string(), is_container));
            }
        }
    }
    if let Some(rest) = s.strip_prefix("impl")
        && (rest.starts_with(char::is_whitespace) || rest.starts_with('<'))
    {
        // Extract target type name (skip optional generics `<...>` and `Trait for `).
        let mut r = rest.trim_start();
        if r.starts_with('<') {
            let mut depth = 0usize;
            for (idx, b) in r.bytes().enumerate() {
                if b == b'<' {
                    depth += 1;
                } else if b == b'>' {
                    depth = depth.saturating_sub(1);
                    if depth == 0 {
                        r = r[idx + 1..].trim_start();
                        break;
                    }
                }
            }
        }
        if let Some((_, after_for)) = r.split_once(" for ") {
            r = after_for.trim_start();
        }
        let target: String = r
            .chars()
            .take_while(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | ':'))
            .collect();
        if !target.is_empty() {
            return Some(("impl", target, true));
        }
    }
    None
}

fn parse_ts_line(code: &str, depth: usize) -> Option<(&'static str, String, bool)> {
    let mut s = code.trim();
    if s.is_empty() || s.starts_with("import ") || s.starts_with("return ") {
        return None;
    }
    for prefix in [
        "export default ",
        "export ",
        "declare ",
        "abstract ",
        "async ",
    ] {
        if let Some(rest) = s.strip_prefix(prefix) {
            s = rest.trim_start();
        }
    }
    for (kw, kind, is_container) in [
        ("function ", "fn", false),
        ("function* ", "fn", false),
        ("class ", "class", true),
        ("interface ", "interface", true),
        ("type ", "type", false),
        ("enum ", "enum", true),
        ("namespace ", "mod", true),
    ] {
        if let Some(rest) = s.strip_prefix(kw)
            && let Some(name) = take_ident(rest)
        {
            return Some((kind, name.to_string(), is_container));
        }
    }
    if depth == 0
        && let Some(rest) = s.strip_prefix("const ").or_else(|| s.strip_prefix("let "))
        && let Some(name) = take_ident(rest)
        && (rest.contains("=>") || rest.contains("= function") || rest.contains("= async "))
    {
        return Some(("fn", name.to_string(), false));
    }
    // Class/interface methods at depth 1 (e.g. `async fetchUser(id: string) {`).
    if depth == 1 {
        let mut m = s;
        for mod_kw in [
            "public ",
            "private ",
            "protected ",
            "static ",
            "readonly ",
            "override ",
            "async ",
            "get ",
            "set ",
        ] {
            if let Some(rest) = m.strip_prefix(mod_kw) {
                m = rest.trim_start();
            }
        }
        if let Some(name) = take_ident(m)
            && !matches!(
                name,
                "if" | "for" | "while" | "switch" | "catch" | "return" | "new" | "throw"
            )
            && m[name.len()..].trim_start().starts_with('(')
            && (m.contains('{') || m.ends_with(';') || m.contains("):"))
        {
            return Some(("fn", name.to_string(), false));
        }
    }
    None
}

fn parse_go_line(code: &str) -> Option<(&'static str, String, bool)> {
    let s = code.trim();
    if let Some(rest) = s.strip_prefix("func ") {
        let r = rest.trim_start();
        if r.starts_with('(') {
            if let Some(close) = r.find(')')
                && let Some(name) = take_ident(&r[close + 1..])
            {
                return Some(("fn", name.to_string(), false));
            }
        } else if let Some(name) = take_ident(r) {
            return Some(("fn", name.to_string(), false));
        }
    }
    if let Some(rest) = s.strip_prefix("type ") {
        let rest = rest.trim_start();
        if let Some(name) = take_ident(rest) {
            let after = rest[name.len()..].trim_start();
            let kind = if after.starts_with("struct") {
                "struct"
            } else if after.starts_with("interface") {
                "interface"
            } else {
                "type"
            };
            return Some((
                kind,
                name.to_string(),
                matches!(kind, "struct" | "interface"),
            ));
        }
    }
    None
}

fn parse_c_or_jvm_line(
    code: &str,
    depth: usize,
    lang: Language,
) -> Option<(&'static str, String, bool)> {
    let mut s = code.trim();
    if s.is_empty() || s.starts_with('#') || s.starts_with("import ") || s.starts_with("package ") {
        return None;
    }
    for kw in [
        "public ",
        "private ",
        "protected ",
        "internal ",
        "fileprivate ",
        "open ",
        "final ",
        "abstract ",
        "sealed ",
        "data ",
        "static ",
        "inline ",
        "extern ",
        "virtual ",
        "override ",
        "suspend ",
        "async ",
    ] {
        while let Some(rest) = s.strip_prefix(kw) {
            s = rest.trim_start();
        }
    }
    for (kw, kind, is_container) in [
        ("class ", "class", true),
        ("struct ", "struct", true),
        ("interface ", "interface", true),
        ("protocol ", "interface", true),
        ("enum ", "enum", true),
        ("record ", "struct", true),
        ("namespace ", "mod", true),
        ("actor ", "class", true),
        ("extension ", "impl", true),
        ("object ", "class", true),
        ("fun ", "fn", false),
        ("func ", "fn", false),
    ] {
        if let Some(rest) = s.strip_prefix(kw)
            && let Some(name) = take_ident(rest)
        {
            return Some((kind, name.to_string(), is_container));
        }
    }
    // C/C++/Java/C# function/method heuristic: `<ret> <name>(...) {`
    if depth <= 1
        && s.contains('(')
        && s.contains('{')
        && !s.contains('=')
        && let Some(paren_pos) = s.find('(')
    {
        let before = s[..paren_pos].trim_end();
        let name_start = before
            .bytes()
            .rposition(|b| !is_ident_continue(b) && b != b':')
            .map_or(0, |p| p + 1);
        if !before.is_char_boundary(name_start) {
            return None;
        }
        let candidate = &before[name_start..];
        let short_name = candidate.rsplit("::").next().unwrap_or(candidate);
        if !short_name.is_empty()
            && is_ident_start(short_name.as_bytes()[0])
            && !matches!(
                short_name,
                "if" | "for" | "while" | "switch" | "catch" | "return" | "sizeof" | "else"
            )
            && (lang == Language::CFamily || before.contains(' '))
        {
            return Some(("fn", candidate.to_string(), false));
        }
    }
    None
}

fn extract_python_symbols(content: &str) -> Vec<ExtractedSymbol> {
    let mut state = LineLexState::for_lang(Language::Python);
    let mut symbols: Vec<ExtractedSymbol> = Vec::new();
    let mut stack: Vec<(usize, usize, String, bool)> = Vec::new(); // (sym_idx, indent, name, is_class)
    let mut total_lines = 0usize;
    let mut code = String::with_capacity(256);

    for (idx, raw_line) in content.lines().enumerate() {
        let line_no = idx + 1;
        total_lines = line_no;
        let _ = state.scan_line_into(raw_line, &mut code);
        let trimmed = code.trim();
        if trimmed.is_empty() {
            continue;
        }
        let indent = raw_line
            .bytes()
            .take_while(|&b| b == b' ' || b == b'\t')
            .count();

        while let Some(&(sym_idx, sym_indent, _, _)) = stack.last() {
            if indent <= sym_indent {
                symbols[sym_idx].end_line =
                    line_no.saturating_sub(1).max(symbols[sym_idx].start_line);
                stack.pop();
            } else {
                break;
            }
        }

        let parsed = if let Some(rest) = trimmed.strip_prefix("async def ") {
            take_ident(rest).map(|n| ("fn", n.to_string(), false))
        } else if let Some(rest) = trimmed.strip_prefix("def ") {
            take_ident(rest).map(|n| ("fn", n.to_string(), false))
        } else if let Some(rest) = trimmed.strip_prefix("class ") {
            take_ident(rest).map(|n| ("class", n.to_string(), true))
        } else {
            None
        };

        if let Some((kind, name, is_class)) = parsed {
            let parent = stack
                .iter()
                .rev()
                .find(|(_, _, _, ic)| *ic)
                .map(|(_, _, n, _)| n.clone());
            let sym_idx = symbols.len();
            symbols.push(ExtractedSymbol {
                kind,
                name: name.clone(),
                parent,
                signature: clean_signature(trimmed),
                start_line: line_no,
                end_line: line_no,
            });
            stack.push((sym_idx, indent, name, is_class));
        }
    }

    for (sym_idx, _, _, _) in stack {
        symbols[sym_idx].end_line = total_lines.max(symbols[sym_idx].start_line);
    }
    symbols
}

fn extract_ruby_symbols(content: &str) -> Vec<ExtractedSymbol> {
    let mut state = LineLexState::for_lang(Language::Ruby);
    let mut symbols = Vec::new();
    let mut containers: Vec<String> = Vec::new();
    let mut code = String::with_capacity(256);
    for (idx, raw_line) in content.lines().enumerate() {
        let line_no = idx + 1;
        let _ = state.scan_line_into(raw_line, &mut code);
        let trimmed = code.trim();
        if trimmed == "end" {
            containers.pop();
            continue;
        }
        let parsed = if let Some(rest) = trimmed.strip_prefix("class ") {
            take_ident(rest).map(|n| ("class", n.to_string(), true))
        } else if let Some(rest) = trimmed.strip_prefix("module ") {
            take_ident(rest).map(|n| ("mod", n.to_string(), true))
        } else if let Some(rest) = trimmed.strip_prefix("def ") {
            let r = rest
                .trim_start()
                .strip_prefix("self.")
                .unwrap_or(rest.trim_start());
            take_ident(r).map(|n| ("fn", n.to_string(), false))
        } else {
            None
        };
        if let Some((kind, name, is_container)) = parsed {
            let parent = containers.last().cloned();
            symbols.push(ExtractedSymbol {
                kind,
                name: name.clone(),
                parent,
                signature: clean_signature(trimmed),
                start_line: line_no,
                end_line: line_no,
            });
            if is_container {
                containers.push(name);
            }
        }
    }
    symbols
}

fn extract_markdown_symbols(content: &str) -> Vec<ExtractedSymbol> {
    let mut symbols: Vec<ExtractedSymbol> = Vec::new();
    let mut stack: Vec<(usize, usize)> = Vec::new(); // (sym_idx, heading_level)
    let mut in_fence = false;
    let mut total_lines = 0usize;

    for (idx, raw_line) in content.lines().enumerate() {
        let line_no = idx + 1;
        total_lines = line_no;
        let trimmed = raw_line.trim_start();
        if trimmed.starts_with("```") || trimmed.starts_with("~~~") {
            in_fence = !in_fence;
            continue;
        }
        if in_fence {
            continue;
        }
        let hashes = trimmed.bytes().take_while(|&b| b == b'#').count();
        if (1..=4).contains(&hashes) && trimmed.as_bytes().get(hashes) == Some(&b' ') {
            let title = trimmed[hashes + 1..].trim().trim_end_matches('#').trim();
            if title.is_empty() {
                continue;
            }
            while let Some(&(sym_idx, lvl)) = stack.last() {
                if lvl >= hashes {
                    symbols[sym_idx].end_line =
                        line_no.saturating_sub(1).max(symbols[sym_idx].start_line);
                    stack.pop();
                } else {
                    break;
                }
            }
            let sym_idx = symbols.len();
            symbols.push(ExtractedSymbol {
                kind: "heading",
                name: title.to_string(),
                parent: None,
                signature: clean_signature(trimmed),
                start_line: line_no,
                end_line: line_no,
            });
            stack.push((sym_idx, hashes));
        }
    }
    for (sym_idx, _) in stack {
        symbols[sym_idx].end_line = total_lines.max(symbols[sym_idx].start_line);
    }
    symbols
}

fn extract_brace_language_symbols(content: &str, lang: Language) -> Vec<ExtractedSymbol> {
    let mut state = LineLexState::for_lang(lang);
    let mut symbols: Vec<ExtractedSymbol> = Vec::new();
    // Active symbol spans: (sym_idx, depth_before_body_open, container_name_if_any, awaiting_open_brace)
    let mut active: Vec<(usize, usize, Option<String>, bool)> = Vec::new();
    let mut brace_depth = 0usize;
    let mut code = String::with_capacity(256);

    for (idx, raw_line) in content.lines().enumerate() {
        let line_no = idx + 1;
        let (opens, closes) = state.scan_line_into(raw_line, &mut code);
        let depth_at_start = brace_depth;

        let parsed = match lang {
            Language::Rust | Language::Blood => parse_rust_or_blood_line(&code, lang),
            Language::TypeScript => parse_ts_line(&code, depth_at_start),
            Language::Go => parse_go_line(&code),
            Language::CFamily | Language::JvmDotNetSwift => {
                parse_c_or_jvm_line(&code, depth_at_start, lang)
            }
            _ => None,
        };

        if let Some((kind, name, is_container)) = parsed {
            let parent = active
                .iter()
                .rev()
                .find_map(|(_, _, cname, _)| cname.clone());
            let sym_idx = symbols.len();
            let ends_with_semi = code.trim_end().ends_with(';') && opens == 0;
            symbols.push(ExtractedSymbol {
                kind,
                name: name.clone(),
                parent,
                signature: clean_signature(&code),
                start_line: line_no,
                end_line: line_no,
            });
            if !ends_with_semi {
                let cname = is_container.then_some(name);
                let awaiting = opens == 0;
                active.push((sym_idx, depth_at_start, cname, awaiting));
            }
        }

        // Resolve multi-line signatures whose opening `{` appeared on a later line.
        if opens > 0 {
            for item in active.iter_mut().rev() {
                if item.3 {
                    item.3 = false;
                    break;
                }
            }
        }
        // If a pending declaration terminates with `;` before any `{` (e.g. trait fn stub), close it.
        if opens == 0 && code.trim_end().ends_with(';') {
            while let Some(&(sym_idx, _, _, awaiting)) = active.last() {
                if awaiting {
                    symbols[sym_idx].end_line = line_no;
                    active.pop();
                } else {
                    break;
                }
            }
        }

        brace_depth = brace_depth.saturating_add(opens).saturating_sub(closes);

        // Close any active symbol whose brace scope just finished.
        while let Some(&(sym_idx, open_depth, _, awaiting)) = active.last() {
            if !awaiting && brace_depth <= open_depth {
                symbols[sym_idx].end_line = line_no;
                active.pop();
            } else {
                break;
            }
        }
    }

    symbols
}

/// Extract structural symbols from `content` for `path`.
pub fn extract_symbols_for_path(path: &Path, content: &str) -> Vec<ExtractedSymbol> {
    let Some(lang) = Language::from_path(path) else {
        return Vec::new();
    };
    match lang {
        Language::Python => extract_python_symbols(content),
        Language::Ruby => extract_ruby_symbols(content),
        Language::Markdown => extract_markdown_symbols(content),
        other => extract_brace_language_symbols(content, other),
    }
}

/// Zero-allocation fuzzy symbol score combining exact, prefix, substring, CamelCase/snake_case
/// boundary bonuses, consecutive run bonuses, and affine gap penalties.
pub fn fuzzy_symbol_score(name: &str, query: &str) -> Option<i32> {
    if query.is_empty() {
        return Some(0);
    }
    if name == query {
        return Some(1_000);
    }
    if name.eq_ignore_ascii_case(query) {
        return Some(850);
    }

    let nb = name.as_bytes();
    let qb = query.as_bytes();
    if qb.len() > nb.len() {
        return None;
    }

    let mut qi = 0usize;
    let mut score = 0i32;
    let mut prev_match: Option<usize> = None;

    for (ni, &ch) in nb.iter().enumerate() {
        if qi >= qb.len() {
            break;
        }
        if ch.eq_ignore_ascii_case(&qb[qi]) {
            score += 12;
            if ch == qb[qi] {
                score += 2;
            }
            if let Some(prev) = prev_match {
                if ni == prev + 1 {
                    score += 18;
                } else {
                    score -= ((ni - prev - 1) as i32).min(12) * 2;
                }
            } else if ni == 0 {
                score += 40;
            }
            // Word / CamelCase / snake_case boundary bonus.
            let is_boundary = ni == 0
                || matches!(nb[ni - 1], b'_' | b':' | b'.' | b'-' | b'/')
                || (ch.is_ascii_uppercase() && nb[ni - 1].is_ascii_lowercase());
            if is_boundary {
                score += 28;
            }
            prev_match = Some(ni);
            qi += 1;
        }
    }
    if qi < qb.len() {
        return None;
    }

    // Prefix & contiguous substring boosts.
    if nb.len() >= qb.len() && nb[..qb.len()].eq_ignore_ascii_case(qb) {
        score += 360;
    } else if nb.windows(qb.len()).any(|w| w.eq_ignore_ascii_case(qb)) {
        score += 180;
    }

    score -= (nb.len() as i32).min(80);
    Some(score)
}

struct CachedFileSymbols {
    stamp: FileStamp,
    is_binary: bool,
    symbols: Vec<ExtractedSymbol>,
    has_refs: bool,
    /// Unique non-keyword identifier tokens (len >= 3) appearing in the file for PageRank edges.
    ref_counts: Vec<(String, u16)>,
}

fn symbol_cache() -> &'static RwLock<FxHashMap<PathBuf, Arc<CachedFileSymbols>>> {
    static CACHE: OnceLock<RwLock<FxHashMap<PathBuf, Arc<CachedFileSymbols>>>> = OnceLock::new();
    CACHE.get_or_init(|| RwLock::new(FxHashMap::default()))
}

#[inline]
fn is_common_code_keyword(tok: &str) -> bool {
    matches!(
        tok,
        "let"
            | "mut"
            | "pub"
            | "use"
            | "mod"
            | "for"
            | "while"
            | "loop"
            | "match"
            | "else"
            | "return"
            | "self"
            | "Self"
            | "super"
            | "crate"
            | "where"
            | "impl"
            | "trait"
            | "struct"
            | "enum"
            | "type"
            | "const"
            | "static"
            | "async"
            | "await"
            | "move"
            | "ref"
            | "true"
            | "false"
            | "Some"
            | "None"
            | "Err"
            | "str"
            | "usize"
            | "isize"
            | "bool"
            | "var"
            | "function"
            | "class"
            | "import"
            | "export"
            | "from"
            | "default"
            | "new"
            | "this"
            | "null"
            | "undefined"
            | "void"
            | "def"
            | "elif"
            | "pass"
            | "with"
            | "try"
            | "except"
            | "finally"
            | "raise"
            | "yield"
            | "lambda"
            | "not"
            | "and"
            | "func"
            | "package"
            | "interface"
            | "defer"
            | "range"
            | "switch"
            | "case"
            | "break"
            | "continue"
            | "end"
    )
}

fn extract_identifier_counts(content: &str) -> Vec<(String, u16)> {
    let bytes = content.as_bytes();
    let mut counts: FxHashMap<&str, u16> = FxHashMap::default();
    let mut i = 0usize;
    while i < bytes.len() {
        if is_ident_start(bytes[i]) {
            let start = i;
            i += 1;
            while i < bytes.len() && is_ident_continue(bytes[i]) {
                i += 1;
            }
            let len = i - start;
            if (3..=64).contains(&len)
                && let Ok(tok) = std::str::from_utf8(&bytes[start..i])
                && !is_common_code_keyword(tok)
            {
                let entry = counts.entry(tok).or_insert(0);
                *entry = entry.saturating_add(1);
            }
        } else {
            i += 1;
        }
    }
    counts
        .into_iter()
        .map(|(k, v)| (k.to_string(), v))
        .collect()
}

fn load_cached_file_symbols(
    path: &Path,
    stamp: FileStamp,
    need_refs: bool,
    now_secs: u64,
) -> Option<Arc<CachedFileSymbols>> {
    if !stamp.is_coarse_recent(now_secs)
        && let Ok(guard) = symbol_cache().read()
        && let Some(hit) = guard.get(path)
        && hit.stamp == stamp
        && (hit.is_binary || !need_refs || hit.has_refs)
    {
        return (!hit.is_binary).then(|| Arc::clone(hit));
    }

    if stamp.len == 0 || stamp.len > MAX_SYMBOL_FILE_BYTES {
        return None;
    }
    let mut buf = Vec::with_capacity(stamp.len as usize);
    File::open(path)
        .ok()?
        .take(MAX_SYMBOL_FILE_BYTES + 1)
        .read_to_end(&mut buf)
        .ok()?;
    if buf.len() as u64 > MAX_SYMBOL_FILE_BYTES {
        return None;
    }
    if memchr::memchr(0, &buf[..buf.len().min(512)]).is_some() {
        let entry = Arc::new(CachedFileSymbols {
            stamp,
            is_binary: true,
            symbols: Vec::new(),
            has_refs: true,
            ref_counts: Vec::new(),
        });
        if let Ok(mut guard) = symbol_cache().write() {
            if guard.len() >= MAX_CACHED_SYMBOL_FILES && !guard.contains_key(path) {
                guard.clear();
            }
            guard.insert(path.to_path_buf(), entry);
        }
        return None;
    }
    let text = String::from_utf8_lossy(&buf);
    let symbols = extract_symbols_for_path(path, &text);
    let ref_counts = if need_refs {
        extract_identifier_counts(&text)
    } else {
        Vec::new()
    };
    let entry = Arc::new(CachedFileSymbols {
        stamp,
        is_binary: false,
        symbols,
        has_refs: need_refs,
        ref_counts,
    });

    if let Ok(mut guard) = symbol_cache().write() {
        if guard.len() >= MAX_CACHED_SYMBOL_FILES && !guard.contains_key(path) {
            guard.clear();
        }
        guard.insert(path.to_path_buf(), Arc::clone(&entry));
    }
    Some(entry)
}

fn compile_optional_glob(input: &Value) -> Result<Option<(GlobMatcher, bool)>, String> {
    let Some(raw) = input
        .get("glob")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    else {
        return Ok(None);
    };
    if !is_valid_search_glob(raw) {
        return Err(SEARCH_GLOB_SYNTAX_ERROR.to_string());
    }
    let matcher = GlobBuilder::new(raw)
        .literal_separator(true)
        .build()
        .map_err(|e| format!("error: invalid glob: {e}"))?
        .compile_matcher();
    Ok(Some((matcher, !raw.contains('/'))))
}

fn glob_matches(glob: Option<&(GlobMatcher, bool)>, rel: &str) -> bool {
    let Some((matcher, is_basename)) = glob else {
        return true;
    };
    let target = if *is_basename {
        rel.rsplit('/').next().unwrap_or(rel)
    } else {
        rel
    };
    matcher.is_match(target)
}

/// Personalized Sparse Power-Iteration PageRank over a weighted directed graph.
///
/// `outgoing[u]` contains `(v, weight)` edges from node `u` to node `v`.
/// `personalization` must sum to `1.0` and have length `n`.
pub fn compute_personalized_pagerank(
    n: usize,
    outgoing: &[Vec<(usize, f64)>],
    personalization: &[f64],
) -> Vec<f64> {
    if n == 0 {
        return Vec::new();
    }
    let inv_out_sums: Vec<f64> = outgoing
        .iter()
        .map(|edges| {
            let s: f64 = edges.iter().map(|(_, w)| *w).sum();
            if s > 0.0 { PAGERANK_DAMPING / s } else { 0.0 }
        })
        .collect();

    let mut rank = personalization.to_vec();
    let mut next = vec![0.0f64; n];

    for _ in 0..PAGERANK_MAX_ITERS {
        let mut dangling_mass = 0.0f64;
        for (u, &inv) in inv_out_sums.iter().enumerate() {
            if inv == 0.0 {
                dangling_mass += rank[u];
            }
        }
        let base_factor = 1.0 - PAGERANK_DAMPING + PAGERANK_DAMPING * dangling_mass;
        for (i, slot) in next.iter_mut().enumerate() {
            *slot = base_factor * personalization[i];
        }
        for (u, edges) in outgoing.iter().enumerate() {
            let inv = inv_out_sums[u];
            if inv == 0.0 || rank[u] == 0.0 {
                continue;
            }
            let contrib = rank[u] * inv;
            for &(v, w) in edges {
                next[v] += contrib * w;
            }
        }

        let l1_diff: f64 = next.iter().zip(&rank).map(|(a, b)| (a - b).abs()).sum();
        std::mem::swap(&mut rank, &mut next);
        if l1_diff < PAGERANK_EPS {
            break;
        }
    }
    rank
}

fn format_symbol_line(sym: &ExtractedSymbol) -> String {
    let qualified = match &sym.parent {
        Some(p) => format!("{p}::{}", sym.name),
        None => sym.name.clone(),
    };
    let span = if sym.end_line > sym.start_line {
        format!("L{}-L{}", sym.start_line, sym.end_line)
    } else {
        format!("L{}", sym.start_line)
    };
    format!(
        "{span:<11} {:<9} {qualified}  |  {}",
        sym.kind, sym.signature
    )
}

fn run_outline(ctx: &ToolContext, input: &Value) -> ToolExecResult {
    let Some(raw_path) = input
        .get("path")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    else {
        return ToolExecResult::err("error: symbols(outline) requires non-empty 'path'");
    };
    let (root, canon) = match resolve_read_path(ctx, raw_path) {
        Ok(pair) => pair,
        Err(e) => return ToolExecResult::err(e),
    };
    if let Err(e) = gate_secret_read(ctx, &root, &canon) {
        let mut res = ToolExecResult::refused(e);
        res.secret_approval_refused = true;
        return res;
    }
    let meta = match fs::metadata(&canon) {
        Ok(m) => m,
        Err(e) => return ToolExecResult::err(format!("error: cannot stat '{raw_path}': {e}")),
    };
    if !meta.is_file() {
        return ToolExecResult::err(format!("error: '{raw_path}' is not a regular file"));
    }
    if meta.len() > MAX_SYMBOL_FILE_BYTES {
        return ToolExecResult::err(format!(
            "error: '{raw_path}' exceeds 1 MiB symbol outline cap"
        ));
    }

    let kind_filter = input
        .get("kind")
        .and_then(Value::as_str)
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty());
    let start_line = input
        .get("start_line")
        .and_then(Value::as_u64)
        .map(|n| n as usize);
    let end_line = input
        .get("end_line")
        .and_then(Value::as_u64)
        .map(|n| n as usize);
    let limit = input
        .get("limit")
        .and_then(Value::as_u64)
        .map(|n| (n as usize).clamp(1, 500))
        .unwrap_or(200);

    if meta.len() == 0 {
        return ToolExecResult::ok(format!("{raw_path}: no symbols found"));
    }
    let stamp = FileStamp::from_meta(&meta);
    let now_secs = selt_shared::now_secs();
    let cached = match load_cached_file_symbols(&canon, stamp, false, now_secs) {
        Some(c) => c,
        None => {
            // Confirm whether it's binary vs unreadable so we return the exact canonical error.
            let mut probe = [0u8; 512];
            match File::open(&canon).and_then(|mut f| f.read(&mut probe)) {
                Ok(n) if memchr::memchr(0, &probe[..n]).is_some() => {
                    return ToolExecResult::err(format!(
                        "error: '{raw_path}' appears to be binary"
                    ));
                }
                Ok(_) => return ToolExecResult::ok(format!("{raw_path}: no symbols found")),
                Err(e) => {
                    return ToolExecResult::err(format!("error: cannot read '{raw_path}': {e}"));
                }
            }
        }
    };

    let symbols: Vec<&ExtractedSymbol> = cached
        .symbols
        .iter()
        .filter(|s| {
            kind_filter
                .as_deref()
                .is_none_or(|k| s.kind.eq_ignore_ascii_case(k))
        })
        .filter(|s| start_line.is_none_or(|sl| s.end_line >= sl))
        .filter(|s| end_line.is_none_or(|el| s.start_line <= el))
        .collect();

    if symbols.is_empty() {
        return ToolExecResult::ok(format!("{raw_path}: no symbols found"));
    }

    let total = symbols.len();
    let mut out = format!("{raw_path} ({total} symbols)\n");
    let mut emitted = 0usize;
    for sym in symbols.into_iter().take(limit) {
        let line = format_symbol_line(sym);
        if out.len() + line.len() + 1 > MAX_OUTLINE_BYTES {
            out.push_str("...[truncated — narrow with kind/start_line/end_line]");
            break;
        }
        out.push_str(&line);
        out.push('\n');
        emitted += 1;
    }
    if emitted < total && !out.ends_with(']') {
        out.push_str(&format!("...[{} more symbols omitted]", total - emitted));
    }

    let mut res = ToolExecResult::ok(out.trim_end().to_string());
    res.touched_path = Some(canon.display().to_string());
    res.repro = Some(format!("symbols outline {raw_path}"));
    res
}

/// Collect symbol-extraction targets as `(abs_path, match_rel, display_path, stamp)`.
/// Handles in-workspace scopes, external directories, and single external files (without
/// indexing the external file's parent directory). External targets emit absolute display paths
/// so follow-up `read_file`/`edit` calls target the right file.
fn collect_symbol_targets(
    ctx: &ToolContext,
    input: &Value,
    glob_filter: Option<&(GlobMatcher, bool)>,
    code_only: bool,
) -> Result<Vec<(PathBuf, String, String, FileStamp)>, String> {
    let sub_path = input.get("path").and_then(Value::as_str).unwrap_or(".");
    let (root, scope_dir) = resolve_read_path(ctx, sub_path)?;
    let in_workspace = is_under_root(&scope_dir, &root);
    let skip_secrets = ctx.permission_mode != AgentPermissionMode::Always;

    if !in_workspace && scope_dir.is_file() {
        let lang_ok = Language::from_path(&scope_dir).is_some_and(|l| !code_only || l.is_code());
        if !lang_ok || is_blocked_external_read_path(&scope_dir) {
            return Ok(Vec::new());
        }
        let Ok(meta) = fs::metadata(&scope_dir) else {
            return Ok(Vec::new());
        };
        if !meta.is_file() || meta.len() > MAX_SYMBOL_FILE_BYTES {
            return Ok(Vec::new());
        }
        let display = scope_dir.to_string_lossy().replace('\\', "/");
        let name = scope_dir
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| display.clone());
        if (skip_secrets && is_secret_credential_read_path(&display))
            || !glob_matches(glob_filter, &name)
        {
            return Ok(Vec::new());
        }
        return Ok(vec![(
            scope_dir,
            name,
            display,
            FileStamp::from_meta(&meta),
        )]);
    }

    let index_root = if in_workspace {
        root
    } else {
        scope_dir.clone()
    };
    let Some(index_lock) =
        get_or_refresh_workspace_index(&index_root, &ctx.cancel, RefreshMode::StampsFresh)
    else {
        return Err("error: workspace symbol index unavailable or cancelled".to_string());
    };
    let Ok(index) = index_lock.read() else {
        return Err("error: workspace symbol index unavailable or cancelled".to_string());
    };

    let targets = index
        .docs
        .iter()
        .filter(|d| !d.is_binary && !d.is_oversized)
        .filter(|d| Language::from_path(&d.abs_path).is_some_and(|l| !code_only || l.is_code()))
        .filter(|d| is_under_root(&d.abs_path, &scope_dir))
        .filter(|d| in_workspace || !is_blocked_external_read_path(&d.abs_path))
        .filter(|d| !(skip_secrets && is_secret_credential_read_path(&d.rel_path)))
        .filter(|d| glob_matches(glob_filter, &d.rel_path))
        .map(|d| {
            let display = if in_workspace {
                d.rel_path.clone()
            } else {
                d.abs_path.to_string_lossy().replace('\\', "/")
            };
            (d.abs_path.clone(), d.rel_path.clone(), display, d.stamp)
        })
        .collect();
    Ok(targets)
}

fn run_symbol_search(ctx: &ToolContext, input: &Value) -> ToolExecResult {
    let Some(query) = input
        .get("query")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    else {
        return ToolExecResult::err("error: symbols(search) requires non-empty 'query'");
    };
    let glob_filter = match compile_optional_glob(input) {
        Ok(g) => g,
        Err(e) => return ToolExecResult::err(e),
    };
    let targets = match collect_symbol_targets(ctx, input, glob_filter.as_ref(), false) {
        Ok(t) => t,
        Err(e) => return ToolExecResult::err(e),
    };
    let kind_filter = input
        .get("kind")
        .and_then(Value::as_str)
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty());
    let limit = input
        .get("limit")
        .and_then(Value::as_u64)
        .map(|n| (n as usize).clamp(1, MAX_SEARCH_LIMIT))
        .unwrap_or(DEFAULT_SEARCH_LIMIT);

    struct ScoredHit {
        score: i32,
        target_idx: usize,
        cached: Arc<CachedFileSymbols>,
        sym_idx: usize,
    }

    let now_secs = selt_shared::now_secs();
    let scan_chunk =
        |base: usize, chunk: &[(PathBuf, String, String, FileStamp)]| -> Vec<ScoredHit> {
            let mut local = Vec::new();
            let kind_ref = kind_filter.as_deref();
            let mut qual_buf = String::with_capacity(128);
            for (off, (path, _rel, _display, stamp)) in chunk.iter().enumerate() {
                if ctx.cancel.load(Ordering::Relaxed) {
                    break;
                }
                let Some(cached) = load_cached_file_symbols(path, *stamp, false, now_secs) else {
                    continue;
                };
                for (sym_idx, sym) in cached.symbols.iter().enumerate() {
                    if let Some(kf) = kind_ref
                        && !sym.kind.eq_ignore_ascii_case(kf)
                    {
                        continue;
                    }
                    let mut best_score = fuzzy_symbol_score(&sym.name, query);
                    if let Some(ref p) = sym.parent {
                        qual_buf.clear();
                        qual_buf.push_str(p);
                        qual_buf.push_str("::");
                        qual_buf.push_str(&sym.name);
                        if let Some(qs) = fuzzy_symbol_score(&qual_buf, query) {
                            best_score = Some(best_score.map_or(qs, |s| s.max(qs)));
                        }
                    }
                    if let Some(score) = best_score {
                        local.push(ScoredHit {
                            score,
                            target_idx: base + off,
                            cached: Arc::clone(&cached),
                            sym_idx,
                        });
                    }
                }
            }
            local
        };

    let workers = search_worker_threads().min(targets.len().max(1));

    let mut hits: Vec<ScoredHit> = if targets.len() <= 16 {
        scan_chunk(0, &targets)
    } else {
        let chunk_size = targets.len().div_ceil(workers);
        std::thread::scope(|scope| {
            let scan_ref = &scan_chunk;
            let mut handles = Vec::with_capacity(workers);
            for (ci, chunk) in targets.chunks(chunk_size).enumerate() {
                let base = ci * chunk_size;
                handles.push(scope.spawn(move || scan_ref(base, chunk)));
            }
            let mut merged = Vec::new();
            for h in handles {
                if let Ok(part) = h.join() {
                    merged.extend(part);
                }
            }
            merged
        })
    };

    if hits.is_empty() {
        return ToolExecResult::ok(format!("No symbol definitions matched '{query}'"));
    }

    let total = hits.len();
    let cmp_hit = |a: &ScoredHit, b: &ScoredHit| {
        b.score
            .cmp(&a.score)
            .then_with(|| targets[a.target_idx].2.cmp(&targets[b.target_idx].2))
            .then_with(|| {
                a.cached.symbols[a.sym_idx]
                    .start_line
                    .cmp(&b.cached.symbols[b.sym_idx].start_line)
            })
    };
    if hits.len() > limit {
        hits.select_nth_unstable_by(limit, cmp_hit);
        hits.truncate(limit);
    }
    hits.sort_unstable_by(cmp_hit);

    let mut out = format!(
        "{} symbol hits (showing {} of {total})\n",
        hits.len(),
        hits.len()
    );
    for h in hits {
        let sym = &h.cached.symbols[h.sym_idx];
        let display_path = targets[h.target_idx].2.as_str();
        let qualified = match &sym.parent {
            Some(p) => format!("{p}::{}", sym.name),
            None => sym.name.clone(),
        };
        let line = format!(
            "{}:{:<5} {:<9} {qualified}  |  {}",
            display_path, sym.start_line, sym.kind, sym.signature
        );
        if out.len() + line.len() + 1 > MAX_OUTLINE_BYTES {
            out.push_str("...[truncated]");
            break;
        }
        out.push_str(&line);
        out.push('\n');
    }

    let mut res = ToolExecResult::ok(out.trim_end().to_string());
    res.repro = Some(format!("symbols search {query}"));
    res
}

fn run_repo_map(ctx: &ToolContext, input: &Value) -> ToolExecResult {
    let glob_filter = match compile_optional_glob(input) {
        Ok(g) => g,
        Err(e) => return ToolExecResult::err(e),
    };
    let files = match collect_symbol_targets(ctx, input, glob_filter.as_ref(), true) {
        Ok(f) => f,
        Err(e) => return ToolExecResult::err(e),
    };
    let max_files = input
        .get("max_files")
        .and_then(Value::as_u64)
        .map(|n| (n as usize).clamp(1, MAX_REPO_MAP_FILES))
        .unwrap_or(DEFAULT_REPO_MAP_FILES);
    let max_bytes = input
        .get("max_bytes")
        .and_then(Value::as_u64)
        .map(|n| (n as usize).clamp(512, MAX_REPO_MAP_BYTES))
        .unwrap_or(DEFAULT_REPO_MAP_BYTES);
    let focus_set: HashSet<String> = input
        .get("focus_files")
        .and_then(Value::as_array)
        .map(|arr| {
            let mut set = HashSet::new();
            for s in arr.iter().filter_map(Value::as_str) {
                let trimmed = s.trim();
                if trimmed.is_empty() {
                    continue;
                }
                let normalized = trimmed.trim_start_matches("./").replace('\\', "/");
                if !normalized.is_empty() {
                    set.insert(normalized);
                }
                if trimmed.starts_with("~/") || Path::new(trimmed).is_absolute() {
                    let expanded = selt_shared::expand_tilde_path(trimmed);
                    let resolved = fs::canonicalize(&expanded).unwrap_or(expanded);
                    set.insert(resolved.to_string_lossy().replace('\\', "/"));
                }
            }
            set
        })
        .unwrap_or_default();

    if files.is_empty() {
        return ToolExecResult::ok("No source files found for repo_map");
    }

    // Parallel extraction of symbols and identifier reference counts (Arc-backed, zero clone on hit).
    let now_secs = selt_shared::now_secs();
    let workers = search_worker_threads().min(files.len());
    let chunk_size = files.len().div_ceil(workers);
    let extracted: Vec<Option<Arc<CachedFileSymbols>>> = std::thread::scope(|scope| {
        let mut handles = Vec::with_capacity(workers);
        for chunk in files.chunks(chunk_size) {
            let cancel_ref = &ctx.cancel;
            let chunk_len = chunk.len();
            handles.push((
                chunk_len,
                scope.spawn(move || {
                    chunk
                        .iter()
                        .map(|(p, _, _, st)| {
                            if cancel_ref.load(Ordering::Relaxed) {
                                None
                            } else {
                                load_cached_file_symbols(p, *st, true, now_secs)
                            }
                        })
                        .collect::<Vec<_>>()
                }),
            ));
        }
        let mut all = Vec::with_capacity(files.len());
        for (chunk_len, h) in handles {
            match h.join() {
                Ok(part) => all.extend(part),
                Err(_) => all.resize_with(all.len() + chunk_len, || None),
            }
        }
        all
    });

    let n = files.len();
    // Map symbol_name -> defining file indices; prune ultra-generic names defined in > 8 files once.
    let mut defs_by_name: FxHashMap<&str, Vec<usize>> = FxHashMap::default();
    let mut seen_in_file: HashSet<&str> = HashSet::new();
    for (file_idx, entry) in extracted.iter().enumerate() {
        let Some(c) = entry else {
            continue;
        };
        seen_in_file.clear();
        for sym in &c.symbols {
            if sym.name.len() >= 3 && seen_in_file.insert(sym.name.as_str()) {
                defs_by_name
                    .entry(sym.name.as_str())
                    .or_default()
                    .push(file_idx);
            }
        }
    }
    defs_by_name.retain(|_, v| v.len() <= 8);

    // Precompute exact IDF / df weights for df in 1..=8 (eliminates `f64::ln()` from inner loop).
    let n_f64 = n as f64;
    let mut idf_div_df = [0.0f64; 9];
    for (df, slot) in idf_div_df.iter_mut().enumerate().skip(1) {
        *slot = (((n_f64 + 1.0) / (df as f64 + 1.0)).ln() + 1.0) / (df as f64);
    }

    // Build IDF-weighted directed reference graph: edge u -> v when file u references a symbol
    // defined in file v (v != u). Reuse `edge_weights` across iterations.
    let mut outgoing: Vec<Vec<(usize, f64)>> = vec![Vec::new(); n];
    let mut edge_weights: FxHashMap<usize, f64> = FxHashMap::default();
    for (u, entry) in extracted.iter().enumerate() {
        let Some(c) = entry else {
            continue;
        };
        edge_weights.clear();
        for (ident, count) in &c.ref_counts {
            let Some(definers) = defs_by_name.get(ident.as_str()) else {
                continue;
            };
            let w = idf_div_df[definers.len()] * ((*count).min(4) as f64);
            for &v in definers {
                if v != u {
                    *edge_weights.entry(v).or_insert(0.0) += w;
                }
            }
        }
        let mut edges: Vec<(usize, f64)> = edge_weights.iter().map(|(&v, &w)| (v, w)).collect();
        edges.sort_unstable_by_key(|(v, _)| *v);
        outgoing[u] = edges;
    }

    // Build personalized teleportation vector (8x weight on focus_files).
    let mut personalization = vec![1.0f64; n];
    if !focus_set.is_empty() {
        for (idx, (_, rel, display, _)) in files.iter().enumerate() {
            if focus_set.contains(rel.as_str()) || focus_set.contains(display.as_str()) {
                personalization[idx] = 8.0;
            }
        }
    }
    let p_sum: f64 = personalization.iter().sum();
    for p in &mut personalization {
        *p /= p_sum;
    }

    let ranks = compute_personalized_pagerank(n, &outgoing, &personalization);

    let mut ranked: Vec<(usize, f64)> = ranks
        .into_iter()
        .enumerate()
        .filter(|(i, _)| {
            extracted[*i]
                .as_ref()
                .is_some_and(|c| !c.symbols.is_empty())
        })
        .collect();
    ranked.sort_by(|a, b| {
        b.1.total_cmp(&a.1)
            .then_with(|| files[a.0].2.cmp(&files[b.0].2))
    });
    let total_ranked = ranked.len();
    ranked.truncate(max_files);

    let mut out = format!(
        "Repo Map (PageRank top {} of {} symbol-bearing files)\n",
        ranked.len(),
        total_ranked
    );
    for (file_idx, score) in ranked {
        let display = files[file_idx].2.as_str();
        let Some(c) = &extracted[file_idx] else {
            continue;
        };
        let header = format!(
            "\n{display} (rank={:.4}, {} symbols)\n",
            score,
            c.symbols.len()
        );
        if out.len() + header.len() > max_bytes {
            out.push_str("\n...[truncated at byte budget]");
            break;
        }
        out.push_str(&header);
        for sym in c.symbols.iter().take(12) {
            let qualified = match &sym.parent {
                Some(p) => format!("{p}::{}", sym.name),
                None => sym.name.clone(),
            };
            let line = format!("  L{:<4} {:<8} {qualified}\n", sym.start_line, sym.kind);
            if out.len() + line.len() > max_bytes {
                out.push_str("  ...[truncated at byte budget]\n");
                let mut res = ToolExecResult::ok(out.trim_end().to_string());
                res.repro = Some("symbols repo_map".to_string());
                return res;
            }
            out.push_str(&line);
        }
        if c.symbols.len() > 12 {
            let more = format!("  ... (+{} more symbols)\n", c.symbols.len() - 12);
            if out.len() + more.len() <= max_bytes {
                out.push_str(&more);
            }
        }
    }

    let mut res = ToolExecResult::ok(out.trim_end().to_string());
    res.repro = Some("symbols repo_map".to_string());
    res
}

pub fn run_symbols(ctx: &ToolContext, input: &Value) -> ToolExecResult {
    let action = input
        .get("action")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("");
    match action {
        "outline" => run_outline(ctx, input),
        "search" => run_symbol_search(ctx, input),
        "repo_map" => run_repo_map(ctx, input),
        other => ToolExecResult::err(format!(
            "error: unknown symbols action '{other}' (use outline, search, or repo_map)"
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeSet;
    use std::sync::Arc;
    use std::sync::atomic::AtomicBool;

    fn test_ctx(cwd: PathBuf) -> ToolContext {
        ToolContext {
            cwd,
            allow_paths: BTreeSet::new(),
            protected_paths: BTreeSet::new(),
            skills: Vec::new(),
            permission_mode: AgentPermissionMode::Always,
            permission_rules: Default::default(),
            cancel: Arc::new(AtomicBool::new(false)),
            approve_bash: None,
            subagent_claims_ctx: None,
            sessions_root: None,
            current_session_id: None,
            provider: None,
            worldline_candidate: false,
            project_key: None,
            memory_root: None,
        }
    }

    #[test]
    fn rust_outline_ignores_comments_and_strings_and_tracks_impl_methods() {
        let src = r##"
// fn fake_in_comment() {}
/*
  struct FakeInBlockComment {
      /* nested fn still_fake() {} */
  }
*/
pub const MAX_TURNS: usize = 32;

pub struct Engine {
    id: u32,
}

impl Engine {
    pub async fn run_turn(&self) -> bool {
        let s = r#"
            fn fake_in_raw_string() {}
        "#;
        !s.is_empty()
    }
}
"##;
        let syms = extract_symbols_for_path(Path::new("engine.rs"), src);
        let names: Vec<(&str, &str, Option<&str>)> = syms
            .iter()
            .map(|s| (s.kind, s.name.as_str(), s.parent.as_deref()))
            .collect();
        assert_eq!(
            names,
            vec![
                ("const", "MAX_TURNS", None),
                ("struct", "Engine", None),
                ("impl", "Engine", None),
                ("fn", "run_turn", Some("Engine")),
            ]
        );
        assert!(syms[3].end_line > syms[3].start_line);
    }

    #[test]
    fn python_outline_tracks_indentation_spans_and_class_parents() {
        let src = r#"
class Planner:
    """def fake_in_docstring(): pass"""
    async def plan(self, x):
        return x + 1

def helper():
    return 42
"#;
        let syms = extract_symbols_for_path(Path::new("planner.py"), src);
        assert_eq!(syms.len(), 3);
        assert_eq!(syms[0].kind, "class");
        assert_eq!(syms[0].name, "Planner");
        assert_eq!(syms[1].name, "plan");
        assert_eq!(syms[1].parent.as_deref(), Some("Planner"));
        assert_eq!(syms[2].name, "helper");
        assert_eq!(syms[2].parent, None);
    }

    #[test]
    fn personalized_pagerank_ranks_central_hub_highest() {
        // Node 0 is referenced by nodes 1, 2, 3 -> node 0 must have the highest PageRank.
        let outgoing = vec![
            vec![],
            vec![(0, 2.0)],
            vec![(0, 2.0)],
            vec![(0, 2.0), (1, 0.5)],
        ];
        let pers = vec![0.25, 0.25, 0.25, 0.25];
        let ranks = compute_personalized_pagerank(4, &outgoing, &pers);
        assert!(ranks[0] > ranks[1]);
        assert!(ranks[0] > ranks[2]);
        assert!(ranks[0] > ranks[3]);
        let total: f64 = ranks.iter().sum();
        assert!((total - 1.0).abs() < 1e-4, "total={total}");
    }

    #[test]
    fn fuzzy_symbol_score_prefers_exact_and_camel_case_boundaries() {
        let exact = fuzzy_symbol_score("ToolContext", "ToolContext").unwrap();
        let prefix = fuzzy_symbol_score("ToolContextBuilder", "ToolContext").unwrap();
        let camel = fuzzy_symbol_score("ToolContext", "TC").unwrap();
        let scattered = fuzzy_symbol_score("a_t_x_y_z_c_w", "tc").unwrap();
        assert!(exact > prefix);
        assert!(camel > scattered);
    }

    #[test]
    fn symbols_tool_outline_search_and_repo_map_end_to_end() {
        let dir = std::env::temp_dir().join(format!("selt-sym-e2e-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(dir.join("src")).unwrap();
        fs::write(
            dir.join("src/core.rs"),
            "pub struct CoreGraph {}\nimpl CoreGraph {\n    pub fn compute_rank(&self) -> f64 { 1.0 }\n}\n",
        )
        .unwrap();
        fs::write(
            dir.join("src/app.rs"),
            "use crate::core::CoreGraph;\npub fn boot() { let g = CoreGraph {}; g.compute_rank(); }\n",
        )
        .unwrap();
        fs::write(
            dir.join("src/cli.rs"),
            "use crate::core::CoreGraph;\npub fn main_cli() { let g = CoreGraph {}; g.compute_rank(); }\n",
        )
        .unwrap();

        let ctx = test_ctx(dir.clone());

        let outline = run_symbols(&ctx, &json!({ "action": "outline", "path": "src/core.rs" }));
        assert!(!outline.is_error, "{}", outline.content);
        assert!(outline.content.contains("CoreGraph::compute_rank"));

        let search = run_symbols(&ctx, &json!({ "action": "search", "query": "compRank" }));
        assert!(!search.is_error, "{}", search.content);
        assert!(search.content.contains("src/core.rs"));
        assert!(search.content.contains("compute_rank"));

        let map = run_symbols(&ctx, &json!({ "action": "repo_map" }));
        assert!(!map.is_error, "{}", map.content);
        let core_pos = map.content.find("src/core.rs").unwrap();
        let app_pos = map.content.find("src/app.rs").unwrap();
        assert!(
            core_pos < app_pos,
            "hub src/core.rs should outrank leaf src/app.rs:\n{}",
            map.content
        );

        // Editing src/core.rs must immediately invalidate the cached outline.
        fs::write(
            dir.join("src/core.rs"),
            "pub struct CoreGraph {}\nimpl CoreGraph {\n    pub fn compute_rank_v2(&self) -> f64 { 2.0 }\n}\n",
        )
        .unwrap();
        let updated_outline =
            run_symbols(&ctx, &json!({ "action": "outline", "path": "src/core.rs" }));
        assert!(!updated_outline.is_error, "{}", updated_outline.content);
        assert!(
            updated_outline
                .content
                .contains("CoreGraph::compute_rank_v2")
        );
        assert!(!updated_outline.content.contains("compute_rank("));

        // Go type parser must handle leading Unicode whitespace and multiple spaces safely.
        assert_eq!(
            parse_go_line("type \u{00A0}T struct {}"),
            Some(("struct", "T".to_string(), true))
        );
        assert_eq!(
            parse_go_line("type  Foo struct {}"),
            Some(("struct", "Foo".to_string(), true))
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn compile_optional_glob_supports_brace_expansion() {
        let ok = compile_optional_glob(&json!({ "glob": "*.{rs,toml}" })).unwrap();
        assert!(ok.is_some());
        for bad in ["src/{..,a}/x", "{a,{b,c}}"] {
            match compile_optional_glob(&json!({ "glob": bad })) {
                Err(err) => assert_eq!(err, crate::tools::fs_search::SEARCH_GLOB_SYNTAX_ERROR),
                Ok(_) => panic!("expected glob rejection for {bad}"),
            }
        }
    }
}
