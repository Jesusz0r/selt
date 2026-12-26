//! Ultra-fast `grep` and `glob` filesystem search tools for `selt-agent`.
//!
//! Algorithmic layers:
//! 1. **Single-file zero-thread-spawn fast path** for direct `grep(path="file")` queries.
//! 2. **Always-fresh Trigram Inverted Index** (`fs_index`) with Hwang–Lin galloping intersection
//!    and zero-staleness directory/file stamp verification.
//! 3. **SIMD Matcher Dispatch**:
//!    - `memchr::memmem::Finder` for single pure literal patterns,
//!    - `aho_corasick::AhoCorasick` (SIMD Teddy) for literal alternations and ASCII case-insensitive
//!      literals,
//!    - whole-buffer `regex::bytes::Regex` without redundant line re-matching for single-line UTF-8
//!      hits, with SIMD `memchr`/`memrchr`/`memchr_iter` line boundary and newline counting.
//! 4. **Compiled `GlobSet` automata + excluded-directory pruning + lock-free thread-local worker
//!    accumulation** for the fallback parallel `ignore::WalkBuilder` path.

use std::collections::HashSet;
use std::ffi::OsStr;
use std::fs::{self, File};
use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use aho_corasick::{AhoCorasick, AhoCorasickBuilder, MatchKind};
use globset::{GlobBuilder, GlobSet, GlobSetBuilder};
use ignore::{WalkBuilder, WalkState};
use memchr::memmem;
use regex::bytes::RegexBuilder as BytesRegexBuilder;
use regex::{Regex, RegexBuilder};
use selt_shared::permissions::AgentPermissionMode;
use serde_json::Value;

use crate::permissions::{
    is_blocked_external_read_path, is_blocked_selt_internal_path, is_secret_credential_read_path,
};
use crate::skills::is_under_root;
use crate::stall::GREP_NO_MATCHES_PREFIX;
use crate::tools::fs_index::{
    RefreshMode, extract_trigram_query, get_or_refresh_workspace_index, search_worker_threads,
};
use crate::tools::fs_tools::{
    GREP_CAP_BYTES, MAX_GREP_VISITS, resolve_read_path, resolve_read_path_with_root,
};
use crate::tools::{ToolContext, ToolExecResult};

const MAX_GLOB_RESULTS: usize = 200;
const MAX_GREP_FILE_BYTES: u64 = 2 * 1024 * 1024;
const GREP_MAX_HITS_PER_FILE: usize = 20;
const GREP_MAX_HITS_EXPLICIT_FILE: usize = 64;
const GREP_MAX_LINE_CHARS: usize = 240;
const MAX_GREP_PATHS: usize = 16;
const MAX_GREP_GLOBS: usize = 16;
const MAX_GREP_CONTEXT_LINES: usize = 10;
const BINARY_PROBE_BYTES: usize = 512;
const SEARCH_WALL_BUDGET: Duration = Duration::from_secs(2);
const MAX_TEDDY_LITERALS: usize = 64;

/// Canonical syntax error returned by every search tool when a glob fails
/// [`is_valid_search_glob`]. The stall classifier matches this string exactly.
pub(crate) const SEARCH_GLOB_SYNTAX_ERROR: &str = "error: glob only supports * ** ? {a,b}";

/// Expand single-level `{a,b}` brace alternatives (the caller has already bounded the
/// product to <= 64 groups/alternatives, so the result stays small).
fn expand_search_glob(raw: &str) -> Vec<String> {
    let mut expansions = vec![String::new()];
    let mut iter = raw.char_indices();
    while let Some((_, ch)) = iter.next() {
        if ch == '{' {
            let mut content = String::new();
            let mut closed = false;
            for (_, c) in iter.by_ref() {
                if c == '}' {
                    closed = true;
                    break;
                }
                content.push(c);
            }
            if !closed {
                return expansions;
            }
            let alts: Vec<&str> = content.split(',').collect();
            let mut next = Vec::with_capacity(expansions.len() * alts.len().max(1));
            for prefix in &expansions {
                for alt in &alts {
                    let mut expanded = prefix.clone();
                    expanded.push_str(alt);
                    next.push(expanded);
                }
            }
            expansions = next;
        } else {
            for expanded in &mut expansions {
                expanded.push(ch);
            }
        }
    }
    expansions
}

/// Validate a search glob (`grep`/`glob`/`symbols`): `*`, `**`, `?`, and single-level
/// `{a,b}` alternation with a bounded (<= 64) expansion product. Unlike
/// `crate::skills::is_valid_path_rule` (skill front-matter, braces forbidden), brace
/// expansion is supported here so model-emitted patterns such as `*.{ts,tsx}` work.
/// Path traversal is rejected on every brace-expanded path segment, so forms like
/// `{..,a}` or `.{.,a}` that would expand to a `..` segment are refused.
pub(crate) fn is_valid_search_glob(raw: &str) -> bool {
    if raw.is_empty() || raw.len() > crate::skills::MAX_PATH_RULE_LEN || raw.starts_with('/') {
        return false;
    }
    if raw.contains('\\') || raw.contains('\0') || raw.contains('[') || raw.contains(']') {
        return false;
    }
    let mut depth = 0usize;
    let mut group_start: Option<usize> = None;
    let mut product = 1usize;
    for (idx, ch) in raw.char_indices() {
        match ch {
            '{' => {
                if depth == 1 {
                    return false;
                }
                depth = 1;
                group_start = Some(idx);
            }
            '}' => {
                if depth == 0 {
                    return false;
                }
                let start = group_start.unwrap_or(0);
                let content = &raw[start + 1..idx];
                if content.is_empty() {
                    return false;
                }
                let alts: Vec<&str> = content.split(',').collect();
                if alts.len() < 2 || alts.iter().any(|alt| alt.is_empty()) {
                    return false;
                }
                product = product.saturating_mul(alts.len());
                if product > 64 {
                    return false;
                }
                depth = 0;
                group_start = None;
            }
            _ => {}
        }
    }
    if depth != 0 {
        return false;
    }
    for expanded in expand_search_glob(raw) {
        if expanded.starts_with('/') || expanded.split('/').any(|seg| seg == "..") {
            return false;
        }
    }
    true
}

#[inline]
fn count_newlines(slice: &[u8]) -> usize {
    memchr::memchr_iter(b'\n', slice).count()
}

fn is_pure_regex_literal(s: &str) -> bool {
    !s.is_empty()
        && !s.bytes().any(|b| {
            matches!(
                b,
                b'\\'
                    | b'.'
                    | b'+'
                    | b'*'
                    | b'?'
                    | b'('
                    | b')'
                    | b'|'
                    | b'['
                    | b']'
                    | b'{'
                    | b'}'
                    | b'^'
                    | b'$'
            )
        })
}

enum CompiledMatcher {
    /// Single case-sensitive literal via SIMD `memchr::memmem::Finder`.
    SingleLiteral(Box<memmem::Finder<'static>>),
    /// Single ASCII case-insensitive literal or 2..=64 literal alternation via SIMD Teddy.
    MultiLiteral(AhoCorasick),
    /// General whole-buffer byte regex with lazily compiled line-level fallback verification only
    /// if a match spans across a newline boundary.
    WholeBufferRegex {
        bytes_re: regex::bytes::Regex,
        pattern: String,
        case_insensitive: bool,
        str_re: OnceLock<Option<Regex>>,
    },
    /// Patterns requiring per-line evaluation (`\A`, `\z`, `(?-m`).
    LineRegex(Regex),
}

impl CompiledMatcher {
    fn compile(pattern: &str, case_insensitive: bool) -> Result<Self, String> {
        // Pure literals and pure-literal alternations are always valid regex syntax, so skip
        // compiling and immediately discarding a `regex::Regex` for the common fast path.
        if !pattern.is_empty() && !pattern.contains('\n') && !pattern.contains('\r') {
            if is_pure_regex_literal(pattern) {
                if !case_insensitive {
                    return Ok(Self::SingleLiteral(Box::new(
                        memmem::Finder::new(pattern.as_bytes()).into_owned(),
                    )));
                }
                if pattern.is_ascii()
                    && let Ok(ac) = AhoCorasickBuilder::new()
                        .ascii_case_insensitive(true)
                        .match_kind(MatchKind::LeftmostFirst)
                        .build([pattern])
                {
                    return Ok(Self::MultiLiteral(ac));
                }
            } else if pattern.contains('|') {
                let parts: Vec<&str> = pattern.split('|').collect();
                if parts.len() >= 2
                    && parts.len() <= MAX_TEDDY_LITERALS
                    && parts
                        .iter()
                        .all(|p| is_pure_regex_literal(p) && (!case_insensitive || p.is_ascii()))
                    && let Ok(ac) = AhoCorasickBuilder::new()
                        .ascii_case_insensitive(case_insensitive)
                        .match_kind(MatchKind::LeftmostFirst)
                        .build(&parts)
                {
                    return Ok(Self::MultiLiteral(ac));
                }
            }
        }

        if pattern_needs_line_scan(pattern) {
            let str_re = RegexBuilder::new(pattern)
                .case_insensitive(case_insensitive)
                .build()
                .map_err(|e| format!("error: invalid regex '{pattern}': {e}"))?;
            return Ok(Self::LineRegex(str_re));
        }

        let bytes_re = BytesRegexBuilder::new(pattern)
            .multi_line(true)
            .crlf(true)
            .case_insensitive(case_insensitive)
            .build()
            .map_err(|e| format!("error: invalid regex '{pattern}': {e}"))?;
        Ok(Self::WholeBufferRegex {
            bytes_re,
            pattern: pattern.to_string(),
            case_insensitive,
            str_re: OnceLock::new(),
        })
    }

    #[inline]
    fn find_at(&self, buf: &[u8], pos: usize) -> Option<(usize, usize)> {
        match self {
            Self::SingleLiteral(finder) => {
                let off = finder.find(&buf[pos..])?;
                let start = pos + off;
                Some((start, start + finder.needle().len()))
            }
            Self::MultiLiteral(ac) => {
                let m = ac.find(&buf[pos..])?;
                Some((pos + m.start(), pos + m.end()))
            }
            Self::WholeBufferRegex { bytes_re, .. } => {
                let m = bytes_re.find_at(buf, pos)?;
                Some((m.start(), m.end()))
            }
            Self::LineRegex(_) => None,
        }
    }
}

/// Resolve an `ignore::DirEntry` to `(readable_path, display_path)` while confining symlinks
/// under `confine_root`, blocking Selt-internal paths, and blocking sensitive external paths
/// outside `workspace_root`. Regular non-symlink entries skip `fs::canonicalize` because
/// `walk_start` is canonical and `follow_links(false)` never traverses directory symlinks.
fn resolve_walked_file(
    entry: &ignore::DirEntry,
    confine_root: &Path,
    workspace_root: &Path,
    max_file_bytes: Option<u64>,
) -> Option<(PathBuf, String)> {
    let p = entry.path();
    let in_workspace = is_under_root(confine_root, workspace_root);
    if entry.path_is_symlink() {
        let canon = fs::canonicalize(p).ok()?;
        let meta = fs::metadata(&canon).ok()?;
        if !meta.is_file() || max_file_bytes.is_some_and(|cap| meta.len() > cap) {
            return None;
        }
        if !is_under_root(&canon, confine_root)
            || is_blocked_selt_internal_path(&canon)
            || (!in_workspace && is_blocked_external_read_path(&canon))
        {
            return None;
        }
        let display = canon
            .strip_prefix(workspace_root)
            .map(|r| r.to_string_lossy().replace('\\', "/"))
            .unwrap_or_else(|_| canon.to_string_lossy().replace('\\', "/"));
        return Some((canon, display));
    }

    if !entry.file_type().is_some_and(|ft| ft.is_file()) {
        return None;
    }
    if is_blocked_selt_internal_path(p) || (!in_workspace && is_blocked_external_read_path(p)) {
        return None;
    }
    let display = p
        .strip_prefix(workspace_root)
        .map(|r| r.to_string_lossy().replace('\\', "/"))
        .unwrap_or_else(|_| p.to_string_lossy().replace('\\', "/"));
    Some((p.to_path_buf(), display))
}

fn build_confined_walker(
    start: &Path,
    workspace_root: PathBuf,
    pruned_dirs: Vec<PathBuf>,
) -> WalkBuilder {
    let mut builder = WalkBuilder::new(start);
    builder
        .hidden(false)
        .threads(search_worker_threads())
        .filter_entry(move |e| {
            if e.depth() == 0 {
                return true;
            }
            let p = e.path();
            if e.file_name() == OsStr::new(".git")
                || is_blocked_selt_internal_path(p)
                || (!is_under_root(p, &workspace_root) && is_blocked_external_read_path(p))
            {
                return false;
            }
            if !pruned_dirs.is_empty()
                && e.file_type().is_some_and(|ft| ft.is_dir())
                && pruned_dirs.iter().any(|dir| p == dir || p.starts_with(dir))
            {
                return false;
            }
            true
        });
    builder
}

struct GrepGlobFilter {
    inc_basename: Option<GlobSet>,
    inc_path: Option<GlobSet>,
    exc_basename: Option<GlobSet>,
    exc_path: Option<GlobSet>,
    pruned_dir_rel_prefixes: Vec<String>,
}

impl GrepGlobFilter {
    fn compile(raw_globs: &[&str]) -> Result<Option<Self>, String> {
        if raw_globs.is_empty() {
            return Ok(None);
        }
        let mut inc_base_b = GlobSetBuilder::new();
        let mut inc_path_b = GlobSetBuilder::new();
        let mut exc_base_b = GlobSetBuilder::new();
        let mut exc_path_b = GlobSetBuilder::new();
        let mut has_inc_base = false;
        let mut has_inc_path = false;
        let mut has_exc_base = false;
        let mut has_exc_path = false;
        let mut pruned_dir_rel_prefixes = Vec::new();

        for &raw in raw_globs {
            let (negated, pattern) = match raw.strip_prefix('!') {
                Some(inner) => (true, inner),
                None => (false, raw),
            };
            if !is_valid_search_glob(pattern) {
                return Err(SEARCH_GLOB_SYNTAX_ERROR.to_string());
            }
            let glob = GlobBuilder::new(pattern)
                .literal_separator(true)
                .build()
                .map_err(|e| format!("error: invalid glob: {e}"))?;
            let is_basename = !pattern.contains('/');
            if negated {
                if let Some(dir_prefix) = pattern.strip_suffix("/**")
                    && !dir_prefix.is_empty()
                    && !dir_prefix.contains('*')
                    && !dir_prefix.contains('?')
                    && !dir_prefix.contains('{')
                    && !dir_prefix.contains('}')
                {
                    pruned_dir_rel_prefixes.push(dir_prefix.to_string());
                }
                if is_basename {
                    exc_base_b.add(glob);
                    has_exc_base = true;
                } else {
                    exc_path_b.add(glob);
                    has_exc_path = true;
                }
            } else if is_basename {
                inc_base_b.add(glob);
                has_inc_base = true;
            } else {
                inc_path_b.add(glob);
                has_inc_path = true;
            }
        }

        let build_opt = |has: bool, b: GlobSetBuilder| -> Result<Option<GlobSet>, String> {
            if has {
                b.build()
                    .map(Some)
                    .map_err(|e| format!("error: invalid glob: {e}"))
            } else {
                Ok(None)
            }
        };

        Ok(Some(Self {
            inc_basename: build_opt(has_inc_base, inc_base_b)?,
            inc_path: build_opt(has_inc_path, inc_path_b)?,
            exc_basename: build_opt(has_exc_base, exc_base_b)?,
            exc_path: build_opt(has_exc_path, exc_path_b)?,
            pruned_dir_rel_prefixes,
        }))
    }

    #[inline]
    fn matches(&self, rel: &str) -> bool {
        let basename = rel.rsplit('/').next().unwrap_or(rel);
        if self.inc_basename.is_some() || self.inc_path.is_some() {
            let inc_hit = self
                .inc_basename
                .as_ref()
                .is_some_and(|s| s.is_match(basename))
                || self.inc_path.as_ref().is_some_and(|s| s.is_match(rel));
            if !inc_hit {
                return false;
            }
        }
        if self
            .exc_basename
            .as_ref()
            .is_some_and(|s| s.is_match(basename))
            || self.exc_path.as_ref().is_some_and(|s| s.is_match(rel))
        {
            return false;
        }
        true
    }

    fn pruned_abs_dirs(&self, workspace_root: &Path, search_roots: &[PathBuf]) -> Vec<PathBuf> {
        let mut bases: Vec<&Path> = vec![workspace_root];
        for sr in search_roots {
            if !is_under_root(sr, workspace_root) && sr.is_dir() && !bases.contains(&sr.as_path()) {
                bases.push(sr.as_path());
            }
        }
        let mut out = Vec::with_capacity(self.pruned_dir_rel_prefixes.len() * bases.len());
        for base in bases {
            for rel in &self.pruned_dir_rel_prefixes {
                out.push(base.join(rel));
            }
        }
        out
    }
}

struct ResolvedGrepRoots {
    workspace_root: PathBuf,
    search_roots: Vec<PathBuf>,
    skipped_missing: Vec<String>,
}

fn resolve_grep_roots(ctx: &ToolContext, input: &Value) -> Result<ResolvedGrepRoots, String> {
    let single_path = input.get("path").filter(|v| !v.is_null());
    let multi_paths = input.get("paths").filter(|v| !v.is_null());
    if single_path.is_some() && multi_paths.is_some() {
        return Err("error: cannot combine path with paths".to_string());
    }

    let raw_paths: Vec<&str> = if let Some(val) = multi_paths {
        let Some(arr) = val.as_array() else {
            return Err("error: grep.paths must be an array of strings".to_string());
        };
        if arr.is_empty() {
            return Err("error: grep.paths must contain at least 1 path".to_string());
        }
        if arr.len() > MAX_GREP_PATHS {
            return Err(format!(
                "error: grep.paths supports at most {MAX_GREP_PATHS} paths"
            ));
        }
        let mut out = Vec::with_capacity(arr.len());
        for item in arr {
            let Some(s) = item.as_str().filter(|s| !s.is_empty()) else {
                return Err("error: grep.paths entries must be non-empty strings".to_string());
            };
            out.push(s);
        }
        out
    } else if let Some(val) = single_path {
        let Some(s) = val.as_str().filter(|s| !s.is_empty()) else {
            return Err("error: grep.path must be a non-empty string".to_string());
        };
        vec![s]
    } else {
        vec!["."]
    };

    let workspace_root = fs::canonicalize(&ctx.cwd).unwrap_or_else(|_| ctx.cwd.clone());
    let allow_partial_missing = raw_paths.len() >= 2;
    let mut search_roots: Vec<PathBuf> = Vec::with_capacity(raw_paths.len());
    let mut skipped_missing: Vec<String> = Vec::new();
    let mut first_missing_err: Option<String> = None;
    for raw in raw_paths {
        match resolve_read_path_with_root(ctx, &workspace_root, raw) {
            Ok(canon) => {
                if !search_roots.contains(&canon) {
                    search_roots.push(canon);
                }
            }
            Err(err) if allow_partial_missing && err.starts_with("error: cannot resolve ") => {
                if first_missing_err.is_none() {
                    first_missing_err = Some(err);
                }
                skipped_missing.push(raw.to_string());
            }
            Err(err) => return Err(err),
        }
    }
    if search_roots.is_empty() {
        return Err(first_missing_err.unwrap_or_else(|| "error: no valid grep paths".to_string()));
    }
    Ok(ResolvedGrepRoots {
        workspace_root,
        search_roots,
        skipped_missing,
    })
}

fn parse_grep_globs(input: &Value) -> Result<Option<GrepGlobFilter>, String> {
    let mut raw_globs: Vec<&str> = Vec::new();
    if let Some(val) = input.get("glob").filter(|v| !v.is_null()) {
        let Some(g) = val.as_str() else {
            return Err("error: grep.glob must be a string".to_string());
        };
        raw_globs.push(g);
    }
    if let Some(val) = input.get("globs").filter(|v| !v.is_null()) {
        let Some(arr) = val.as_array() else {
            return Err("error: grep.globs must be an array of strings".to_string());
        };
        if arr.is_empty() {
            return Err("error: grep.globs must contain at least 1 glob".to_string());
        }
        if arr.len() > MAX_GREP_GLOBS {
            return Err(format!(
                "error: grep.globs supports at most {MAX_GREP_GLOBS} globs"
            ));
        }
        for item in arr {
            let Some(g) = item.as_str() else {
                return Err("error: grep.globs entries must be strings".to_string());
            };
            raw_globs.push(g);
        }
    }
    GrepGlobFilter::compile(&raw_globs)
}

fn pattern_needs_line_scan(pattern: &str) -> bool {
    crate::tools::fs_index::pattern_disables_multiline(pattern)
}

fn read_searchable_file(path: &Path, buf: &mut Vec<u8>) -> bool {
    let Ok(file) = File::open(path) else {
        return false;
    };
    buf.clear();
    if let Ok(meta) = file.metadata() {
        let len = meta.len();
        if len == 0 || len > MAX_GREP_FILE_BYTES {
            return false;
        }
        buf.reserve((len as usize).min(MAX_GREP_FILE_BYTES as usize));
    }
    if file.take(MAX_GREP_FILE_BYTES + 1).read_to_end(buf).is_err()
        || buf.is_empty()
        || buf.len() as u64 > MAX_GREP_FILE_BYTES
    {
        return false;
    }
    let probe_len = buf.len().min(BINARY_PROBE_BYTES);
    memchr::memchr(0, &buf[..probe_len]).is_none()
}

fn find_matching_lines(
    buf: &[u8],
    matcher: &CompiledMatcher,
    max_matches: usize,
    collect_text: bool,
) -> Vec<(usize, String)> {
    if let CompiledMatcher::LineRegex(str_re) = matcher {
        let mut matches = Vec::new();
        let mut start = 0usize;
        let mut line_no = 0usize;
        while start < buf.len() {
            line_no += 1;
            let end = memchr::memchr(b'\n', &buf[start..]).map_or(buf.len(), |off| start + off);
            let raw_line = &buf[start..end];
            let trimmed_bytes = raw_line.strip_suffix(b"\r").unwrap_or(raw_line);
            if let Ok(line_str) = std::str::from_utf8(trimmed_bytes)
                && str_re.is_match(line_str)
            {
                let text = if collect_text {
                    line_str.chars().take(GREP_MAX_LINE_CHARS).collect()
                } else {
                    String::new()
                };
                matches.push((line_no, text));
                if matches.len() >= max_matches {
                    break;
                }
            }
            start = if end < buf.len() { end + 1 } else { buf.len() };
        }
        return matches;
    }

    // Fast whole-file SIMD prefilter: return immediately when the file has zero matches.
    let Some(first) = matcher.find_at(buf, 0) else {
        return Vec::new();
    };

    let mut matches = Vec::new();
    let mut next_match = Some(first);
    let mut line_no = 1usize;
    let mut counted_up_to = 0usize;

    while let Some((m_start, m_end)) = next_match {
        let line_start = memchr::memrchr(b'\n', &buf[..m_start]).map_or(0, |pos| pos + 1);
        // Never emit a phantom empty line past a trailing `\n`.
        if line_start == buf.len() {
            break;
        }
        let line_end =
            memchr::memchr(b'\n', &buf[m_start..]).map_or(buf.len(), |off| m_start + off);

        let raw_line = &buf[line_start..line_end];
        let trimmed_bytes = raw_line.strip_suffix(b"\r").unwrap_or(raw_line);
        let trimmed_end = line_start + trimmed_bytes.len();

        if let Ok(line_str) = std::str::from_utf8(trimmed_bytes) {
            let line_ok = match matcher {
                CompiledMatcher::SingleLiteral(_) | CompiledMatcher::MultiLiteral(_) => true,
                CompiledMatcher::WholeBufferRegex {
                    pattern,
                    case_insensitive,
                    str_re,
                    ..
                } => {
                    if m_start >= line_start && m_end <= trimmed_end {
                        true
                    } else {
                        str_re
                            .get_or_init(|| {
                                RegexBuilder::new(pattern)
                                    .case_insensitive(*case_insensitive)
                                    .build()
                                    .ok()
                            })
                            .as_ref()
                            .is_some_and(|re| re.is_match(line_str))
                    }
                }
                CompiledMatcher::LineRegex(_) => unreachable!(),
            };
            if line_ok {
                if collect_text || max_matches > 1 {
                    line_no += count_newlines(&buf[counted_up_to..line_start]);
                    counted_up_to = line_start;
                }
                let text = if collect_text {
                    line_str.chars().take(GREP_MAX_LINE_CHARS).collect()
                } else {
                    String::new()
                };
                matches.push((line_no, text));
                if matches.len() >= max_matches {
                    break;
                }
            }
        }

        let search_from = if line_end < buf.len() {
            line_end + 1
        } else {
            break;
        };
        next_match = matcher.find_at(buf, search_from);
    }

    matches
}

fn format_matches_with_context(
    buf: &[u8],
    rel: &str,
    match_line_nos: &[usize],
    context: usize,
) -> Vec<(bool, String)> {
    let mut windows: Vec<(usize, usize)> = Vec::with_capacity(match_line_nos.len());
    for &ln in match_line_nos {
        let start = ln.saturating_sub(context).max(1);
        let end = ln.saturating_add(context);
        if let Some(last) = windows.last_mut()
            && start <= last.1.saturating_add(1)
        {
            last.1 = last.1.max(end);
        } else {
            windows.push((start, end));
        }
    }
    let Some(&(_, max_needed_line)) = windows.last() else {
        return Vec::new();
    };

    let mut out = Vec::new();
    let mut win_idx = 0usize;
    let mut match_idx = 0usize;
    let mut emitted_any_window = false;
    let mut start = 0usize;
    let mut line_no = 0usize;

    while start < buf.len() && win_idx < windows.len() {
        line_no += 1;
        if line_no > max_needed_line {
            break;
        }
        let end = memchr::memchr(b'\n', &buf[start..]).map_or(buf.len(), |off| start + off);

        while win_idx < windows.len() && line_no > windows[win_idx].1 {
            win_idx += 1;
        }
        if win_idx >= windows.len() {
            break;
        }
        let (win_start, win_end) = windows[win_idx];
        if line_no >= win_start && line_no <= win_end {
            if line_no == win_start && emitted_any_window {
                out.push((false, "--".to_string()));
            }
            emitted_any_window = true;

            while match_idx < match_line_nos.len() && match_line_nos[match_idx] < line_no {
                match_idx += 1;
            }
            let is_match = match_line_nos.get(match_idx) == Some(&line_no);
            let raw_line = &buf[start..end];
            let trimmed_bytes = raw_line.strip_suffix(b"\r").unwrap_or(raw_line);
            let line_str = String::from_utf8_lossy(trimmed_bytes);
            let clipped: String = line_str.chars().take(GREP_MAX_LINE_CHARS).collect();
            let rendered = if is_match {
                format!("{rel}:{line_no}: {clipped}")
            } else {
                format!("{rel}:{line_no}- {clipped}")
            };
            out.push((is_match, rendered));
        }

        start = if end < buf.len() { end + 1 } else { buf.len() };
    }

    out
}

fn scan_file_for_grep(
    path: &Path,
    rel: &str,
    matcher: &CompiledMatcher,
    files_only: bool,
    context: usize,
    max_hits_per_file: usize,
    buf: &mut Vec<u8>,
) -> Vec<(bool, String)> {
    if !read_searchable_file(path, buf) {
        return Vec::new();
    }
    if files_only {
        let matched = find_matching_lines(buf, matcher, 1, false);
        return if matched.is_empty() {
            Vec::new()
        } else {
            vec![(true, rel.to_string())]
        };
    }
    let probe_cap = max_hits_per_file.saturating_add(1);
    if context == 0 {
        let mut matched = find_matching_lines(buf, matcher, probe_cap, true);
        let hit_cap = matched.len() > max_hits_per_file;
        if hit_cap {
            matched.truncate(max_hits_per_file);
        }
        let mut lines: Vec<(bool, String)> = matched
            .into_iter()
            .map(|(line_no, clipped)| (true, format!("{rel}:{line_no}: {clipped}")))
            .collect();
        if hit_cap {
            lines.push((
                false,
                format!(
                    "...[{rel}: per-file cap of {max_hits_per_file} hits reached — narrow pattern]"
                ),
            ));
        }
        return lines;
    }
    let mut matched = find_matching_lines(buf, matcher, probe_cap, false);
    if matched.is_empty() {
        return Vec::new();
    }
    let hit_cap = matched.len() > max_hits_per_file;
    if hit_cap {
        matched.truncate(max_hits_per_file);
    }
    let match_line_nos: Vec<usize> = matched.into_iter().map(|(ln, _)| ln).collect();
    let mut lines = format_matches_with_context(buf, rel, &match_line_nos, context);
    if hit_cap {
        lines.push((
            false,
            format!(
                "...[{rel}: per-file cap of {max_hits_per_file} hits reached — narrow pattern]"
            ),
        ));
    }
    lines
}

type GrepFileHits = (String, Vec<(bool, String)>);

fn format_grep_output(
    mut groups: Vec<GrepFileHits>,
    pattern: &str,
    files_only: bool,
    was_truncated: bool,
) -> ToolExecResult {
    groups.sort_by(|a, b| a.0.cmp(&b.0));
    groups.dedup_by(|a, b| a.0 == b.0);

    let mut out_lines = Vec::new();
    let mut bytes_used = 0usize;
    let mut total_matches = 0usize;
    let mut files_with_hits = 0usize;
    let mut is_truncated = was_truncated;
    'assemble: for (_, file_lines) in groups {
        let file_start_len = out_lines.len();
        let mut counted_file = false;
        for (is_match, line) in file_lines {
            if bytes_used + line.len() > GREP_CAP_BYTES {
                is_truncated = true;
                if !counted_file {
                    out_lines.truncate(file_start_len);
                }
                break 'assemble;
            }
            if is_match {
                total_matches += 1;
                if !counted_file {
                    files_with_hits += 1;
                    counted_file = true;
                }
            }
            bytes_used += line.len() + 1;
            out_lines.push(line);
        }
    }
    while out_lines.last().is_some_and(|l| l == "--") {
        out_lines.pop();
    }

    if out_lines.is_empty() {
        let mut res = ToolExecResult::ok(GREP_NO_MATCHES_PREFIX);
        res.repro = Some(format!("grep {pattern}"));
        return res;
    }
    let mut header = if files_only {
        format!("{files_with_hits} matching files")
    } else {
        format!("{total_matches} hits in {files_with_hits} files")
    };
    if is_truncated {
        header.push_str(" (truncated — narrow path or glob)");
    }
    let mut out = Vec::with_capacity(out_lines.len() + 1);
    out.push(header);
    out.extend(out_lines);
    let mut res = ToolExecResult::ok(out.join("\n"));
    res.repro = Some(format!("grep {pattern}"));
    res
}

#[allow(clippy::too_many_arguments)]
fn try_run_grep_indexed(
    root: &Path,
    search_roots: &[PathBuf],
    pattern: &str,
    case_insensitive: bool,
    matcher: &CompiledMatcher,
    glob_filter: Option<&GrepGlobFilter>,
    files_only: bool,
    context: usize,
    skip_secrets: bool,
    cancel: &AtomicBool,
) -> Option<ToolExecResult> {
    let index_lock = get_or_refresh_workspace_index(root, cancel, RefreshMode::TrigramsFresh)?;
    let index = index_lock.read().ok()?;
    if !index.complete {
        return None;
    }

    let started = Instant::now();
    let tq = extract_trigram_query(pattern, case_insensitive);
    let candidate_ids = index.query_candidates(&tq);
    let search_all_root = search_roots.len() == 1 && search_roots[0] == root;

    let mut targets: Vec<(&Path, &str)> = Vec::new();
    let is_eligible = |doc_idx: usize| -> Option<(&Path, &str)> {
        let doc = index.docs.get(doc_idx)?;
        if doc.is_binary || doc.is_oversized {
            return None;
        }
        if !search_all_root
            && !search_roots
                .iter()
                .any(|sr| is_under_root(&doc.abs_path, sr))
        {
            return None;
        }
        if skip_secrets && is_secret_credential_read_path(&doc.rel_path) {
            return None;
        }
        if let Some(filter) = glob_filter
            && !filter.matches(&doc.rel_path)
        {
            return None;
        }
        Some((doc.abs_path.as_path(), doc.rel_path.as_str()))
    };

    match candidate_ids {
        Some(ids) => {
            targets.reserve(ids.len());
            for id in ids {
                if let Some(pair) = is_eligible(id as usize) {
                    targets.push(pair);
                }
            }
        }
        None => {
            let range = if search_roots.len() == 1 {
                index.doc_range_for_target(&search_roots[0])
            } else {
                0..index.docs.len()
            };
            targets.reserve(range.len());
            for idx in range {
                if let Some(pair) = is_eligible(idx) {
                    targets.push(pair);
                }
            }
        }
    }

    if targets.is_empty() {
        return Some(format_grep_output(Vec::new(), pattern, files_only, false));
    }

    let approx_bytes = AtomicUsize::new(0);
    let truncated = AtomicBool::new(false);

    // Inline fast path for narrow trigram candidate sets (zero thread-spawn overhead!).
    let groups: Vec<GrepFileHits> = if targets.len() <= 8 {
        let mut buf = Vec::new();
        let mut local = Vec::new();
        for (path, rel) in targets {
            if cancel.load(Ordering::Relaxed) || started.elapsed() >= SEARCH_WALL_BUDGET {
                truncated.store(true, Ordering::Relaxed);
                break;
            }
            let file_lines = scan_file_for_grep(
                path,
                rel,
                matcher,
                files_only,
                context,
                GREP_MAX_HITS_PER_FILE,
                &mut buf,
            );
            if !file_lines.is_empty() {
                let added: usize = file_lines.iter().map(|(_, h)| h.len() + 1).sum();
                local.push((rel.to_string(), file_lines));
                if approx_bytes.fetch_add(added, Ordering::Relaxed) + added >= GREP_CAP_BYTES {
                    truncated.store(true, Ordering::Relaxed);
                    break;
                }
            }
        }
        local
    } else {
        let workers = search_worker_threads().min(targets.len());
        let cursor = AtomicUsize::new(0);
        let targets_ref = &targets;
        let cursor_ref = &cursor;
        let approx_ref = &approx_bytes;
        let trunc_ref = &truncated;
        std::thread::scope(|scope| {
            let mut handles = Vec::with_capacity(workers);
            for _ in 0..workers {
                handles.push(scope.spawn(move || {
                    let mut buf = Vec::new();
                    let mut local = Vec::new();
                    let mut iter_count = 0usize;
                    loop {
                        if iter_count & 15 == 0
                            && (cancel.load(Ordering::Relaxed)
                                || started.elapsed() >= SEARCH_WALL_BUDGET)
                        {
                            trunc_ref.store(true, Ordering::Relaxed);
                            break;
                        }
                        if approx_ref.load(Ordering::Relaxed) >= GREP_CAP_BYTES {
                            trunc_ref.store(true, Ordering::Relaxed);
                            break;
                        }
                        let idx = cursor_ref.fetch_add(1, Ordering::Relaxed);
                        let Some(&(path, rel)) = targets_ref.get(idx) else {
                            break;
                        };
                        iter_count += 1;
                        let file_lines = scan_file_for_grep(
                            path,
                            rel,
                            matcher,
                            files_only,
                            context,
                            GREP_MAX_HITS_PER_FILE,
                            &mut buf,
                        );
                        if !file_lines.is_empty() {
                            let added: usize = file_lines.iter().map(|(_, h)| h.len() + 1).sum();
                            let prev = approx_ref.fetch_add(added, Ordering::Relaxed);
                            local.push((rel.to_string(), file_lines));
                            if prev + added >= GREP_CAP_BYTES {
                                trunc_ref.store(true, Ordering::Relaxed);
                                break;
                            }
                        }
                    }
                    local
                }));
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

    Some(format_grep_output(
        groups,
        pattern,
        files_only,
        truncated.load(Ordering::Relaxed),
    ))
}

pub fn run_grep(ctx: &ToolContext, input: &Value) -> ToolExecResult {
    let pattern = input.get("pattern").and_then(Value::as_str).unwrap_or("");
    let case_insensitive = input
        .get("case_insensitive")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let files_only = input
        .get("files_only")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let context = match input.get("context").filter(|v| !v.is_null()) {
        None => 0usize,
        Some(v) => match v.as_u64() {
            Some(n) if n <= MAX_GREP_CONTEXT_LINES as u64 => n as usize,
            _ => {
                return ToolExecResult::err(format!(
                    "error: grep.context must be an integer between 0 and {MAX_GREP_CONTEXT_LINES}"
                ));
            }
        },
    };

    let matcher = match CompiledMatcher::compile(pattern, case_insensitive) {
        Ok(m) => m,
        Err(e) => return ToolExecResult::err(e),
    };

    let glob_filter = match parse_grep_globs(input) {
        Ok(f) => f,
        Err(e) => return ToolExecResult::err(e),
    };

    let ResolvedGrepRoots {
        workspace_root: root,
        search_roots,
        skipped_missing,
    } = match resolve_grep_roots(ctx, input) {
        Ok(resolved) => resolved,
        Err(e) => return ToolExecResult::err(e),
    };
    let attach_skipped_missing = |mut res: ToolExecResult| -> ToolExecResult {
        if !skipped_missing.is_empty() {
            res.content.push_str(&format!(
                "\n...[skipped missing paths: {}]",
                skipped_missing.join(", ")
            ));
        }
        res
    };
    let Some((first_root, extra_roots)) = search_roots.split_first() else {
        return attach_skipped_missing(ToolExecResult::ok(GREP_NO_MATCHES_PREFIX));
    };

    if ctx.cancel.load(Ordering::Relaxed) {
        let mut res = ToolExecResult::ok(GREP_NO_MATCHES_PREFIX);
        res.repro = Some(format!("grep {pattern}"));
        return res;
    }

    let skip_secrets = ctx.permission_mode != AgentPermissionMode::Always;

    // Fast path 1: direct explicit file search (1..=16 files) — zero index/walker overhead
    // and higher per-file hit cap so targeted searches do not silently truncate at 20 lines.
    if search_roots.iter().all(|p| p.is_file()) {
        let mut buf = Vec::new();
        let mut groups = Vec::new();
        let mut seen = HashSet::new();
        for file_path in &search_roots {
            if ctx.cancel.load(Ordering::Relaxed) {
                break;
            }
            let rel = file_path
                .strip_prefix(&root)
                .map(|r| r.to_string_lossy().replace('\\', "/"))
                .unwrap_or_else(|_| file_path.to_string_lossy().replace('\\', "/"));
            if !seen.insert(rel.clone()) {
                continue;
            }
            if (skip_secrets && is_secret_credential_read_path(&rel))
                || glob_filter.as_ref().is_some_and(|f| !f.matches(&rel))
            {
                continue;
            }
            let file_lines = scan_file_for_grep(
                file_path,
                &rel,
                &matcher,
                files_only,
                context,
                GREP_MAX_HITS_EXPLICIT_FILE,
                &mut buf,
            );
            if !file_lines.is_empty() {
                groups.push((rel, file_lines));
            }
        }
        return attach_skipped_missing(format_grep_output(groups, pattern, files_only, false));
    }

    let all_in_workspace = search_roots.iter().all(|p| is_under_root(p, &root));

    // Fast path 2: always-fresh Trigram Inverted Index with galloping intersection.
    if all_in_workspace
        && let Some(res) = try_run_grep_indexed(
            &root,
            &search_roots,
            pattern,
            case_insensitive,
            &matcher,
            glob_filter.as_ref(),
            files_only,
            context,
            skip_secrets,
            &ctx.cancel,
        )
    {
        return attach_skipped_missing(res);
    }

    // Fallback path: streaming parallel walk for gigantic monorepos exceeding index limits.
    let has_overlapping_roots = search_roots.len() > 1
        && search_roots.iter().enumerate().any(|(i, a)| {
            search_roots
                .iter()
                .enumerate()
                .any(|(j, b)| i != j && b.starts_with(a))
        });
    let seen_files: Option<Mutex<HashSet<String>>> =
        has_overlapping_roots.then(|| Mutex::new(HashSet::new()));

    let started = Instant::now();
    let visits = AtomicUsize::new(0);
    let approx_bytes = AtomicUsize::new(0);
    let truncated = AtomicBool::new(false);
    let grouped_hits: Mutex<Vec<GrepFileHits>> = Mutex::new(Vec::new());

    let pruned_dirs = glob_filter
        .as_ref()
        .map(|f| f.pruned_abs_dirs(&root, &search_roots))
        .unwrap_or_default();
    let mut builder = build_confined_walker(first_root, root.clone(), pruned_dirs);
    for extra in extra_roots {
        builder.add(extra);
    }

    let root_ref = &root;
    let search_roots_ref = &search_roots;
    let glob_filter_ref = glob_filter.as_ref();
    let seen_files_ref = seen_files.as_ref();
    let matcher_ref = &matcher;
    let cancel_ref = &ctx.cancel;
    let visits_ref = &visits;
    let approx_bytes_ref = &approx_bytes;
    let truncated_ref = &truncated;
    let grouped_hits_ref = &grouped_hits;

    struct LocalHitsFlush<'a> {
        local: Vec<GrepFileHits>,
        out: &'a Mutex<Vec<GrepFileHits>>,
    }

    impl Drop for LocalHitsFlush<'_> {
        fn drop(&mut self) {
            if !self.local.is_empty()
                && let Ok(mut guard) = self.out.lock()
            {
                guard.append(&mut self.local);
            }
        }
    }

    builder.build_parallel().run(|| {
        let mut buf: Vec<u8> = Vec::new();
        let mut local_visits = 0usize;
        let mut collector = LocalHitsFlush {
            local: Vec::new(),
            out: grouped_hits_ref,
        };
        Box::new(move |entry_res| {
            local_visits += 1;
            if local_visits & 63 == 0
                && (cancel_ref.load(Ordering::Relaxed) || started.elapsed() >= SEARCH_WALL_BUDGET)
            {
                truncated_ref.store(true, Ordering::Relaxed);
                return WalkState::Quit;
            }
            if visits_ref.fetch_add(1, Ordering::Relaxed) >= MAX_GREP_VISITS {
                truncated_ref.store(true, Ordering::Relaxed);
                return WalkState::Quit;
            }
            if approx_bytes_ref.load(Ordering::Relaxed) >= GREP_CAP_BYTES {
                truncated_ref.store(true, Ordering::Relaxed);
                return WalkState::Quit;
            }
            let Ok(entry) = entry_res else {
                return WalkState::Continue;
            };
            let confine_root: &Path = if all_in_workspace || is_under_root(entry.path(), root_ref) {
                root_ref.as_path()
            } else {
                search_roots_ref
                    .iter()
                    .filter(|sr| !is_under_root(sr, root_ref) && entry.path().starts_with(sr))
                    .min_by_key(|sr| sr.as_os_str().len())
                    .map(PathBuf::as_path)
                    .unwrap_or(root_ref.as_path())
            };
            let Some((path, rel)) =
                resolve_walked_file(&entry, confine_root, root_ref, Some(MAX_GREP_FILE_BYTES))
            else {
                return WalkState::Continue;
            };
            if skip_secrets && is_secret_credential_read_path(&rel) {
                return WalkState::Continue;
            }
            if let Some(filter) = glob_filter_ref {
                let glob_rel = if is_under_root(confine_root, root_ref) {
                    std::borrow::Cow::Borrowed(rel.as_str())
                } else if let Ok(stripped) = path.strip_prefix(confine_root)
                    && !stripped.as_os_str().is_empty()
                {
                    std::borrow::Cow::Owned(stripped.to_string_lossy().replace('\\', "/"))
                } else {
                    std::borrow::Cow::Borrowed(rel.as_str())
                };
                if !filter.matches(&glob_rel) {
                    return WalkState::Continue;
                }
            }
            if let Some(seen) = seen_files_ref {
                let is_new = seen
                    .lock()
                    .map(|mut guard| guard.insert(rel.clone()))
                    .unwrap_or(true);
                if !is_new {
                    return WalkState::Continue;
                }
            }

            let file_lines = scan_file_for_grep(
                &path,
                &rel,
                matcher_ref,
                files_only,
                context,
                GREP_MAX_HITS_PER_FILE,
                &mut buf,
            );
            if !file_lines.is_empty() {
                let added_bytes: usize = file_lines.iter().map(|(_, h)| h.len() + 1).sum();
                let prev = approx_bytes_ref.fetch_add(added_bytes, Ordering::Relaxed);
                collector.local.push((rel, file_lines));
                if prev + added_bytes >= GREP_CAP_BYTES {
                    truncated_ref.store(true, Ordering::Relaxed);
                    return WalkState::Quit;
                }
            }
            WalkState::Continue
        })
    });

    let groups = grouped_hits.into_inner().unwrap_or_else(|e| e.into_inner());
    attach_skipped_missing(format_grep_output(
        groups,
        pattern,
        files_only,
        truncated.load(Ordering::Relaxed),
    ))
}

fn literal_glob_prefix(pattern: &str) -> PathBuf {
    let mut prefix = PathBuf::new();
    for seg in pattern.split('/') {
        if seg.contains('*') || seg.contains('?') || seg.contains('{') || seg.contains('}') {
            break;
        }
        if !seg.is_empty() && seg != "." {
            prefix.push(seg);
        }
    }
    prefix
}

pub fn run_glob(ctx: &ToolContext, input: &Value) -> ToolExecResult {
    let pattern = input.get("pattern").and_then(Value::as_str).unwrap_or("");
    if !is_valid_search_glob(pattern) {
        return ToolExecResult::err(SEARCH_GLOB_SYNTAX_ERROR);
    }
    let matcher = match GlobBuilder::new(pattern).literal_separator(true).build() {
        Ok(g) => g.compile_matcher(),
        Err(e) => return ToolExecResult::err(format!("error: invalid glob: {e}")),
    };

    let sub_path = input.get("path").and_then(Value::as_str).unwrap_or(".");
    let (root, base_dir) = match resolve_read_path(ctx, sub_path) {
        Ok(pair) => pair,
        Err(e) => return ToolExecResult::err(e),
    };
    let in_workspace = is_under_root(&base_dir, &root);
    let confine_root = if in_workspace {
        root.as_path()
    } else {
        base_dir.as_path()
    };
    let prefix = literal_glob_prefix(pattern);
    let walk_start = if prefix.as_os_str().is_empty() {
        base_dir.clone()
    } else {
        let joined = base_dir.join(&prefix);
        match fs::canonicalize(&joined) {
            Ok(canon)
                if is_under_root(&canon, confine_root)
                    && !is_blocked_selt_internal_path(&canon)
                    && (in_workspace || !is_blocked_external_read_path(&canon))
                    && canon.starts_with(&base_dir) =>
            {
                canon
            }
            // If the literal prefix itself is a symlink escaping `confine_root` or pointing at a
            // blocked path, return no matches instead of walking an unconfined root.
            Ok(_) => return ToolExecResult::ok(GREP_NO_MATCHES_PREFIX),
            Err(_) => base_dir.clone(),
        }
    };

    if ctx.cancel.load(Ordering::Relaxed) {
        return ToolExecResult::ok(GREP_NO_MATCHES_PREFIX);
    }

    // Fast path: match in-memory against always-fresh indexed file list (paths-only, zero file
    // reads or trigram extraction on cold workspaces, zero String allocations when base_dir == root).
    if in_workspace
        && let Some(index_lock) =
            get_or_refresh_workspace_index(&root, &ctx.cancel, RefreshMode::PathsOnly)
        && let Ok(index) = index_lock.read()
        && index.complete
    {
        let base_is_root = base_dir == root;
        let base_rel_prefix: Option<String> = if base_is_root {
            None
        } else {
            base_dir.strip_prefix(&root).ok().map(|r| {
                let mut s = r.to_string_lossy().replace('\\', "/");
                if !s.is_empty() && !s.ends_with('/') {
                    s.push('/');
                }
                s
            })
        };
        let range = index.doc_range_for_target(&walk_start);
        let docs_slice = &index.docs[range];

        let mut matched = Vec::new();
        for doc in docs_slice {
            let rel_for_match: &str = if let Some(ref bp) = base_rel_prefix {
                let Some(stripped) = doc.rel_path.strip_prefix(bp.as_str()) else {
                    continue;
                };
                stripped
            } else {
                doc.rel_path.as_str()
            };
            if matcher.is_match(rel_for_match) {
                matched.push(doc.rel_path.clone());
                if matched.len() >= MAX_GLOB_RESULTS {
                    break;
                }
            }
        }
        if matched.is_empty() {
            return ToolExecResult::ok(GREP_NO_MATCHES_PREFIX);
        }
        let mut res = ToolExecResult::ok(matched.join("\n"));
        res.repro = Some(format!("glob {pattern}"));
        return res;
    }

    let started = Instant::now();
    let visits = AtomicUsize::new(0);
    let matched_count = AtomicUsize::new(0);
    let matched: Mutex<Vec<String>> = Mutex::new(Vec::new());

    let builder = build_confined_walker(&walk_start, root.clone(), Vec::new());

    let root_ref = &root;
    let base_dir_ref = &base_dir;
    let matcher_ref = &matcher;
    let cancel_ref = &ctx.cancel;
    let visits_ref = &visits;
    let matched_count_ref = &matched_count;
    let matched_ref = &matched;

    struct LocalGlobFlush<'a> {
        local: Vec<String>,
        out: &'a Mutex<Vec<String>>,
    }

    impl Drop for LocalGlobFlush<'_> {
        fn drop(&mut self) {
            if !self.local.is_empty()
                && let Ok(mut guard) = self.out.lock()
            {
                guard.append(&mut self.local);
            }
        }
    }

    builder.build_parallel().run(|| {
        let mut local_visits = 0usize;
        let mut collector = LocalGlobFlush {
            local: Vec::new(),
            out: matched_ref,
        };
        Box::new(move |entry_res| {
            local_visits += 1;
            if local_visits & 63 == 0
                && (cancel_ref.load(Ordering::Relaxed) || started.elapsed() >= SEARCH_WALL_BUDGET)
            {
                return WalkState::Quit;
            }
            if visits_ref.fetch_add(1, Ordering::Relaxed) >= MAX_GREP_VISITS {
                return WalkState::Quit;
            }
            if matched_count_ref.load(Ordering::Relaxed) >= MAX_GLOB_RESULTS {
                return WalkState::Quit;
            }
            let Ok(entry) = entry_res else {
                return WalkState::Continue;
            };
            let Some((path, rel_root)) = resolve_walked_file(&entry, confine_root, root_ref, None)
            else {
                return WalkState::Continue;
            };
            let Ok(rel_base) = path.strip_prefix(base_dir_ref) else {
                return WalkState::Continue;
            };
            let rel_str = rel_base.to_string_lossy().replace('\\', "/");
            if matcher_ref.is_match(&rel_str) {
                let prev = matched_count_ref.fetch_add(1, Ordering::Relaxed);
                if prev < MAX_GLOB_RESULTS {
                    collector.local.push(rel_root);
                    if prev + 1 >= MAX_GLOB_RESULTS {
                        return WalkState::Quit;
                    }
                } else {
                    return WalkState::Quit;
                }
            }
            WalkState::Continue
        })
    });

    let mut matched = matched.into_inner().unwrap_or_else(|e| e.into_inner());
    if matched.is_empty() {
        return ToolExecResult::ok(GREP_NO_MATCHES_PREFIX);
    }
    matched.sort();
    matched.dedup();
    matched.truncate(MAX_GLOB_RESULTS);
    let mut res = ToolExecResult::ok(matched.join("\n"));
    res.repro = Some(format!("glob {pattern}"));
    res
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeSet;
    use std::sync::Arc;
    use std::sync::atomic::AtomicBool;

    fn test_ctx(cwd: PathBuf, cancel: Arc<AtomicBool>) -> ToolContext {
        ToolContext {
            cwd,
            allow_paths: BTreeSet::new(),
            protected_paths: BTreeSet::new(),
            skills: Vec::new(),
            permission_mode: AgentPermissionMode::Always,
            permission_rules: Default::default(),
            cancel,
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
    fn parallel_grep_handles_crlf_empty_lines_and_cancel() {
        let dir =
            std::env::temp_dir().join(format!("selt-fs-search-{}", uuid::Uuid::new_v4().simple()));
        fs::create_dir_all(dir.join("src")).unwrap();
        fs::write(
            dir.join("src/crlf.txt"),
            "alpha\r\n\r\nbeta_target\r\ngamma\r\n",
        )
        .unwrap();
        fs::write(dir.join("src/bin.dat"), b"\x00beta_target\x00").unwrap();

        let ctx = test_ctx(dir.clone(), Arc::new(AtomicBool::new(false)));

        // Anchored CRLF match strips `\r` and reports exact 1-based line number.
        let anchored = run_grep(&ctx, &serde_json::json!({ "pattern": "^beta_target$" }));
        assert!(!anchored.is_error, "{}", anchored.content);
        assert!(anchored.content.contains("src/crlf.txt:3: beta_target"));
        assert!(!anchored.content.contains("bin.dat"));

        // Empty-line anchor `^$` matches line 2 and does NOT emit a phantom line 5 after final `\n`.
        let empty = run_grep(&ctx, &serde_json::json!({ "pattern": "^$" }));
        assert!(
            empty.content.contains("1 hits in 1 files"),
            "{}",
            empty.content
        );
        assert!(empty.content.contains("src/crlf.txt:2:"));

        // `\A` and `(?-m)` fall back to line-level scanning and match every matching line.
        let line_anchor = run_grep(&ctx, &serde_json::json!({ "pattern": r"\Abeta_target\z" }));
        assert!(line_anchor.content.contains("src/crlf.txt:3: beta_target"));

        // Pre-cancelled context stops immediately without matching.
        let cancelled_ctx = test_ctx(dir.clone(), Arc::new(AtomicBool::new(true)));
        let cancelled = run_grep(&cancelled_ctx, &serde_json::json!({ "pattern": "alpha" }));
        assert!(cancelled.content.starts_with(GREP_NO_MATCHES_PREFIX));

        let _ = fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn parallel_grep_and_glob_block_escaping_symlinks_but_allow_in_repo_symlinks() {
        use std::os::unix::fs::symlink;

        let base = std::env::temp_dir().join(format!(
            "selt-fs-search-sym-{}",
            uuid::Uuid::new_v4().simple()
        ));
        let repo = base.join("repo");
        let outside = base.join("outside");
        fs::create_dir_all(repo.join("src")).unwrap();
        fs::create_dir_all(&outside).unwrap();
        fs::write(repo.join("src/real.rs"), "INSIDE_NEEDLE\n").unwrap();
        fs::write(outside.join("secret.rs"), "OUTSIDE_NEEDLE\n").unwrap();
        symlink(repo.join("src/real.rs"), repo.join("src/in_link.rs")).unwrap();
        symlink(outside.join("secret.rs"), repo.join("src/out_link.rs")).unwrap();
        symlink(&outside, repo.join("src/out_dir_link")).unwrap();

        let ctx = test_ctx(repo.clone(), Arc::new(AtomicBool::new(false)));
        let grep_out = run_grep(&ctx, &serde_json::json!({ "pattern": "OUTSIDE_NEEDLE" }));
        assert!(grep_out.content.starts_with(GREP_NO_MATCHES_PREFIX));

        let grep_in = run_grep(&ctx, &serde_json::json!({ "pattern": "INSIDE_NEEDLE" }));
        assert!(
            grep_in.content.contains("1 hits in 1 files"),
            "{}",
            grep_in.content
        );
        assert!(grep_in.content.contains("src/real.rs:1:"));

        let glob_rs = run_glob(&ctx, &serde_json::json!({ "pattern": "**/*.rs" }));
        assert_eq!(glob_rs.content.trim(), "src/real.rs");

        // Directory-symlink literal prefix in glob must not escape `root`.
        let glob_escape = run_glob(
            &ctx,
            &serde_json::json!({ "pattern": "src/out_dir_link/**/*.rs" }),
        );
        assert!(glob_escape.content.starts_with(GREP_NO_MATCHES_PREFIX));

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn grep_supports_multiple_paths_overlapping_dedup_and_multi_globs() {
        let dir = std::env::temp_dir().join(format!(
            "selt-fs-search-multi-{}",
            uuid::Uuid::new_v4().simple()
        ));
        fs::create_dir_all(dir.join("docs/archive")).unwrap();
        fs::create_dir_all(dir.join("src")).unwrap();
        fs::create_dir_all(dir.join("vendor")).unwrap();
        fs::write(dir.join("docs/guide.md"), "Estado actualizado\n").unwrap();
        fs::write(dir.join("docs/archive/old.md"), "Estado actualizado\n").unwrap();
        fs::write(dir.join("src/lib.rs"), "estabilizacion listo\n").unwrap();
        fs::write(dir.join("vendor/dep.rs"), "estabilizacion dep\n").unwrap();
        fs::write(dir.join("notes.txt"), "estabilizacion txt\n").unwrap();

        let ctx = test_ctx(dir.clone(), Arc::new(AtomicBool::new(false)));

        // Multiple disjoint paths in one call.
        let disjoint = run_grep(
            &ctx,
            &serde_json::json!({
                "pattern": "Estado actualizado|estabilizacion",
                "paths": ["docs", "src"],
                "globs": ["*.md", "*.rs", "!docs/archive/**"]
            }),
        );
        assert!(!disjoint.is_error, "{}", disjoint.content);
        assert!(
            disjoint.content.starts_with("2 hits in 2 files\n"),
            "{}",
            disjoint.content
        );
        assert!(disjoint.content.contains("docs/guide.md:1:"));
        assert!(disjoint.content.contains("src/lib.rs:1:"));
        assert!(!disjoint.content.contains("docs/archive/old.md"));
        assert!(!disjoint.content.contains("vendor/dep.rs"));
        assert!(!disjoint.content.contains("notes.txt"));

        // Overlapping paths (`docs` + `.`) deduplicate files and never double-count hits,
        // and exclude-before-include glob order behaves identically.
        let overlapping = run_grep(
            &ctx,
            &serde_json::json!({
                "pattern": "Estado actualizado|estabilizacion",
                "paths": ["docs", "."],
                "globs": ["!vendor/**", "!docs/archive/**", "*.md", "*.rs"]
            }),
        );
        assert!(!overlapping.is_error, "{}", overlapping.content);
        assert!(
            overlapping.content.starts_with("2 hits in 2 files\n"),
            "{}",
            overlapping.content
        );
        assert!(overlapping.content.contains("docs/guide.md:1:"));
        assert!(overlapping.content.contains("src/lib.rs:1:"));

        // Combining `path` and `paths` fails fast.
        let conflict = run_grep(
            &ctx,
            &serde_json::json!({
                "pattern": "Estado",
                "path": ".",
                "paths": ["docs"]
            }),
        );
        assert!(conflict.is_error);
        assert!(conflict.content.contains("cannot combine path with paths"));

        // Escaping path inside `paths` is rejected for Worldline candidates, and sensitive
        // external paths remain rejected for primary sessions.
        let mut wl_ctx = ctx.clone();
        wl_ctx.worldline_candidate = true;
        let escaped = run_grep(
            &wl_ctx,
            &serde_json::json!({
                "pattern": "Estado",
                "paths": ["docs", "../"]
            }),
        );
        assert!(escaped.is_error);

        let ssh_dir = dir
            .parent()
            .unwrap()
            .join(format!("selt-grep-ssh-{}", uuid::Uuid::new_v4().simple()));
        let fake_ssh = ssh_dir.join(".ssh");
        fs::create_dir_all(&fake_ssh).unwrap();
        fs::write(fake_ssh.join("id_rsa"), "Estado\n").unwrap();
        let blocked_ext = run_grep(
            &ctx,
            &serde_json::json!({
                "pattern": "Estado",
                "paths": ["docs", fake_ssh.to_string_lossy()]
            }),
        );
        assert!(blocked_ext.is_error);
        let _ = fs::remove_dir_all(&ssh_dir);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn grep_supports_case_insensitive_files_only_and_context_windows() {
        let dir = std::env::temp_dir().join(format!(
            "selt-fs-search-opts-{}",
            uuid::Uuid::new_v4().simple()
        ));
        fs::create_dir_all(dir.join("src")).unwrap();
        fs::write(
            dir.join("src/doc.txt"),
            "line1\nESTADO ACTUALIZADO\nline3\nline4\nline5\nline6\nline7\nestabilizacion\nline9\n",
        )
        .unwrap();
        fs::write(dir.join("src/other.txt"), "nada aqui\nEstabilizacion!\n").unwrap();

        let ctx = test_ctx(dir.clone(), Arc::new(AtomicBool::new(false)));

        // Case-insensitive match finds mixed-case hits.
        let ci = run_grep(
            &ctx,
            &serde_json::json!({
                "pattern": "estado actualizado|estabilizacion",
                "case_insensitive": true
            }),
        );
        assert!(!ci.is_error, "{}", ci.content);
        assert!(
            ci.content.starts_with("3 hits in 2 files\n"),
            "{}",
            ci.content
        );
        assert!(ci.content.contains("src/doc.txt:2: ESTADO ACTUALIZADO"));
        assert!(ci.content.contains("src/doc.txt:8: estabilizacion"));
        assert!(ci.content.contains("src/other.txt:2: Estabilizacion!"));

        // files_only emits one path per matching file and ignores context.
        let files = run_grep(
            &ctx,
            &serde_json::json!({
                "pattern": "estado actualizado|estabilizacion",
                "case_insensitive": true,
                "files_only": true,
                "context": 2
            }),
        );
        assert!(!files.is_error, "{}", files.content);
        assert_eq!(
            files.content,
            "2 matching files\nsrc/doc.txt\nsrc/other.txt"
        );

        // Context lines render `:` for matches, `-` for context, and `--` between disjoint hunks.
        let ctx_res = run_grep(
            &ctx,
            &serde_json::json!({
                "pattern": "ESTADO|estabilizacion",
                "path": "src/doc.txt",
                "context": 1
            }),
        );
        assert!(!ctx_res.is_error, "{}", ctx_res.content);
        assert_eq!(
            ctx_res.content,
            concat!(
                "2 hits in 1 files\n",
                "src/doc.txt:1- line1\n",
                "src/doc.txt:2: ESTADO ACTUALIZADO\n",
                "src/doc.txt:3- line3\n",
                "--\n",
                "src/doc.txt:7- line7\n",
                "src/doc.txt:8: estabilizacion\n",
                "src/doc.txt:9- line9"
            )
        );

        // Wider context merges overlapping/adjacent hunks with no `--` separator.
        let merged = run_grep(
            &ctx,
            &serde_json::json!({
                "pattern": "ESTADO|estabilizacion",
                "path": "src/doc.txt",
                "context": 3
            }),
        );
        assert!(!merged.is_error, "{}", merged.content);
        assert!(merged.content.starts_with("2 hits in 1 files\n"));
        assert!(!merged.content.contains("\n--\n"), "{}", merged.content);
        assert!(merged.content.contains("src/doc.txt:5- line5"));

        // Out-of-range context fails cleanly.
        let bad_ctx = run_grep(
            &ctx,
            &serde_json::json!({
                "pattern": "ESTADO",
                "context": 99
            }),
        );
        assert!(bad_ctx.is_error);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn trigram_index_stays_fresh_across_external_edits_and_new_files() {
        let dir = std::env::temp_dir().join(format!(
            "selt-fs-search-fresh-{}",
            uuid::Uuid::new_v4().simple()
        ));
        fs::create_dir_all(dir.join("src")).unwrap();
        fs::write(dir.join("src/a.rs"), "fn alpha_original() {}\n").unwrap();

        let ctx = test_ctx(dir.clone(), Arc::new(AtomicBool::new(false)));

        // Warm the workspace index.
        let r1 = run_grep(&ctx, &serde_json::json!({ "pattern": "alpha_original" }));
        assert!(r1.content.contains("src/a.rs:1:"));

        // External in-place edit (different length) is immediately observed.
        fs::write(dir.join("src/a.rs"), "fn alpha_mutated_token() {}\n").unwrap();
        let r2 = run_grep(
            &ctx,
            &serde_json::json!({ "pattern": "alpha_mutated_token" }),
        );
        assert!(r2.content.contains("src/a.rs:1:"), "{}", r2.content);
        let r3 = run_grep(&ctx, &serde_json::json!({ "pattern": "alpha_original" }));
        assert!(r3.content.starts_with(GREP_NO_MATCHES_PREFIX));

        // Brand-new file created externally is immediately observed by both grep and glob.
        fs::write(dir.join("src/b.rs"), "fn brand_new_symbol() {}\n").unwrap();
        let r4 = run_grep(&ctx, &serde_json::json!({ "pattern": "brand_new_symbol" }));
        assert!(r4.content.contains("src/b.rs:1:"), "{}", r4.content);
        let g1 = run_glob(&ctx, &serde_json::json!({ "pattern": "src/*.rs" }));
        assert!(g1.content.contains("src/a.rs"));
        assert!(g1.content.contains("src/b.rs"));

        // Exact literal file paths (no wildcards) must also match via `run_glob`.
        let g_exact = run_glob(&ctx, &serde_json::json!({ "pattern": "src/a.rs" }));
        assert!(g_exact.content.contains("src/a.rs"), "{}", g_exact.content);

        // Combined inline `(?i-m)^...` must scan per-line, matching line 2.
        fs::write(dir.join("src/lines.txt"), "first\nFOO_LINE\n").unwrap();
        let r_im = run_grep(&ctx, &serde_json::json!({ "pattern": "(?i-m)^foo_line" }));
        assert!(
            r_im.content.contains("src/lines.txt:2:"),
            "expected (?i-m)^foo_line to match line 2: {}",
            r_im.content
        );

        // Partial missing paths in multi-path `grep` search existing paths instead of failing.
        let partial = run_grep(
            &ctx,
            &serde_json::json!({
                "pattern": "brand_new_symbol",
                "paths": ["src/does_not_exist.rs", "src/b.rs"]
            }),
        );
        assert!(!partial.is_error, "{}", partial.content);
        assert!(partial.content.contains("src/b.rs:1:"));
        assert!(
            partial
                .content
                .contains("skipped missing paths: src/does_not_exist.rs")
        );

        // If every path in `paths` is missing, `grep` still errors.
        let all_missing = run_grep(
            &ctx,
            &serde_json::json!({
                "pattern": "brand_new_symbol",
                "paths": ["src/nope1.rs", "src/nope2.rs"]
            }),
        );
        assert!(all_missing.is_error);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn search_glob_validator_supports_braces_and_rejects_traversal_and_explosion() {
        for valid in [
            "*.{rs,toml}",
            "src/**/*.{ts,tsx}",
            "*.{lock,min.js}",
            "src/{a,b}/*.rs",
            "*.rs",
            "src/**/*.rs",
            "{a,b}.{c,d}",
            "{a,b}{c,d}{e,f}{g,h}{i,j}{k,l}",
        ] {
            assert!(is_valid_search_glob(valid), "{valid}");
        }
        for invalid in [
            "",
            "../foo",
            "a/../b",
            "src/{..,a}/x",
            "src/.{.,a}/x",
            "src/{b,../c}",
            "{/,a}etc/passwd",
            "{/etc,src}/foo",
            "[abc].rs",
            "{a,b",
            "a}b",
            "{a,{b,c}}",
            "{}",
            "{a,}",
            "{,b}",
            "{a,,b}",
            "{a}",
            "/abs/*.rs",
            "src\\*.rs",
            "{a,b}{a,b}{a,b}{a,b}{a,b}{a,b}{a,b}",
        ] {
            assert!(!is_valid_search_glob(invalid), "{invalid}");
        }
        // Skill front-matter rules stay brace-free; only search globs gained alternation.
        assert!(!crate::skills::is_valid_path_rule("src/{a,b}.rs"));
        assert!(crate::skills::is_valid_path_rule("src/**/*.rs"));
        // The literal prefix stops at a brace segment so walking stays confined to `src`.
        assert_eq!(literal_glob_prefix("src/{a,b}/*.rs"), PathBuf::from("src"));
    }

    #[test]
    fn grep_and_glob_support_brace_expansion() {
        let dir = std::env::temp_dir().join(format!(
            "selt-fs-search-brace-{}",
            uuid::Uuid::new_v4().simple()
        ));
        fs::create_dir_all(dir.join("src/a")).unwrap();
        fs::create_dir_all(dir.join("src/b")).unwrap();
        fs::create_dir_all(dir.join("src/c")).unwrap();
        fs::write(dir.join("src/a/one.rs"), "BRACE_NEEDLE\n").unwrap();
        fs::write(dir.join("src/b/two.rs"), "BRACE_NEEDLE\n").unwrap();
        fs::write(dir.join("src/c/three.rs"), "BRACE_NEEDLE\n").unwrap();
        fs::write(dir.join("src/a/note.toml"), "BRACE_NEEDLE\n").unwrap();
        fs::write(dir.join("src/a/skip.lock"), "BRACE_NEEDLE\n").unwrap();

        let ctx = test_ctx(dir.clone(), Arc::new(AtomicBool::new(false)));

        let grep_brace = run_grep(
            &ctx,
            &serde_json::json!({ "pattern": "BRACE_NEEDLE", "glob": "*.{rs,toml}" }),
        );
        assert!(!grep_brace.is_error, "{}", grep_brace.content);
        assert!(
            grep_brace.content.contains("src/a/one.rs:1:"),
            "{}",
            grep_brace.content
        );
        assert!(
            grep_brace.content.contains("src/a/note.toml:1:"),
            "{}",
            grep_brace.content
        );
        assert!(
            !grep_brace.content.contains("skip.lock"),
            "{}",
            grep_brace.content
        );

        let grep_negated = run_grep(
            &ctx,
            &serde_json::json!({
                "pattern": "BRACE_NEEDLE",
                "globs": ["*.rs", "!*.{lock,min.js}"]
            }),
        );
        assert!(!grep_negated.is_error, "{}", grep_negated.content);
        assert!(
            grep_negated.content.contains("one.rs"),
            "{}",
            grep_negated.content
        );
        assert!(
            !grep_negated.content.contains("skip.lock"),
            "{}",
            grep_negated.content
        );

        let nested = run_grep(
            &ctx,
            &serde_json::json!({
                "pattern": "BRACE_NEEDLE",
                "glob": "src/**/*.{ts,tsx}"
            }),
        );
        assert!(!nested.is_error, "{}", nested.content);
        assert!(nested.content.starts_with(GREP_NO_MATCHES_PREFIX));

        let glob_brace = run_glob(&ctx, &serde_json::json!({ "pattern": "src/{a,b}/*.rs" }));
        assert!(!glob_brace.is_error, "{}", glob_brace.content);
        assert!(
            glob_brace.content.contains("src/a/one.rs"),
            "{}",
            glob_brace.content
        );
        assert!(
            glob_brace.content.contains("src/b/two.rs"),
            "{}",
            glob_brace.content
        );
        assert!(
            !glob_brace.content.contains("three.rs"),
            "{}",
            glob_brace.content
        );

        let bad = run_glob(&ctx, &serde_json::json!({ "pattern": "src/{..,a}/x" }));
        assert!(bad.is_error);
        assert_eq!(bad.content, SEARCH_GLOB_SYNTAX_ERROR);

        let _ = fs::remove_dir_all(&dir);
    }
}
