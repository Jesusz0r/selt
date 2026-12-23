//! Canonical 2-scope persistent agent memory store (`user` and `project`).
//!
//! Stores human-editable Markdown files outside project Git trees:
//! - `user`: `<memory_root>/user/<slug>.md`
//! - `project`: `<memory_root>/projects/<project_key>/<slug>.md`
//!
//! Reuses `durable_atomic_write`, `reap_write_temps`, and `FileLockGuard` from
//! `selt-shared` so concurrent tabs/sessions serialize writes safely.

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock, RwLock};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use crate::durable_write::{durable_atomic_write, reap_write_temps};
use crate::project_keys::{FileLockGuard, GENERAL_WORKSPACE_KEY, canonicalize_project_key};

pub const MAX_MEMORIES_PER_SCOPE: usize = 50;
pub const MAX_MEMORY_BODY_BYTES: usize = 8 * 1024;
pub const MAX_MEMORY_SLUG_CHARS: usize = 64;
pub const MAX_MEMORY_TITLE_CHARS: usize = 80;
pub const MAX_MEMORY_SUMMARY_CHARS: usize = 160;
pub const MEMORY_INDEX_CAP_BYTES: usize = 4 * 1024;
pub const MAX_MEMORY_SEARCH_RESULTS: usize = 50;
const MAX_READ_FILE_BYTES: u64 = 64 * 1024;
const LOCK_FILE_NAME: &str = ".memory.lock";

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum MemoryScope {
    User,
    Project,
}

impl MemoryScope {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::User => "user",
            Self::Project => "project",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "user" => Some(Self::User),
            "project" => Some(Self::Project),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MemoryEntry {
    pub scope: MemoryScope,
    pub slug: String,
    pub title: String,
    pub summary: String,
    pub content: String,
    pub updated_at: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MemorySaveInput {
    pub scope: MemoryScope,
    pub slug: String,
    pub title: String,
    pub summary: String,
    pub content: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MemoryIndexOutput {
    pub text: String,
    pub included: usize,
    pub omitted: usize,
}

/// Validates a memory slug: 1..=64 ASCII lowercase `[a-z0-9-]`, starting and ending
/// with `[a-z0-9]`. Rejects separators, traversal, and uppercase/Unicode characters.
pub fn is_valid_slug(slug: &str) -> bool {
    let bytes = slug.as_bytes();
    if bytes.is_empty() || bytes.len() > MAX_MEMORY_SLUG_CHARS {
        return false;
    }
    let is_alnum = |b: u8| b.is_ascii_lowercase() || b.is_ascii_digit();
    if !is_alnum(bytes[0]) || !is_alnum(bytes[bytes.len() - 1]) {
        return false;
    }
    bytes.iter().all(|&b| is_alnum(b) || b == b'-')
}

/// Validates a project storage key for use as a single directory segment under
/// `<memory_root>/projects/`. Rejects the General workspace (`__general__`).
pub fn is_valid_project_key(key: &str) -> bool {
    let trimmed = key.trim();
    if trimmed.is_empty() || trimmed.len() > 256 {
        return false;
    }
    let canon = canonicalize_project_key(trimmed);
    if canon == GENERAL_WORKSPACE_KEY {
        return false;
    }
    !canon.contains('/')
        && !canon.contains('\\')
        && !canon.contains('\0')
        && !canon.contains("..")
        && canon != "."
}

fn scope_dir(
    memory_root: &Path,
    scope: MemoryScope,
    project_key: Option<&str>,
) -> Result<PathBuf, String> {
    match scope {
        MemoryScope::User => Ok(memory_root.join("user")),
        MemoryScope::Project => {
            let Some(raw_key) = project_key.map(str::trim).filter(|k| !k.is_empty()) else {
                return Err(
                    "project scope requires an active project folder (use scope='user' in General workspace)"
                        .to_string(),
                );
            };
            let canon = canonicalize_project_key(raw_key);
            if !is_valid_project_key(&canon) {
                return Err(format!(
                    "project scope is unavailable for workspace '{raw_key}' (use scope='user' instead)"
                ));
            }
            Ok(memory_root.join("projects").join(canon))
        }
    }
}

fn ensure_not_symlink(path: &Path) -> Result<(), String> {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_symlink() => {
            Err(format!("refusing to access symlink: {}", path.display()))
        }
        Ok(_) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(format!("stat failed for {}: {e}", path.display())),
    }
}

fn ensure_dir_no_symlinks(memory_root: &Path, dir: &Path) -> Result<(), String> {
    ensure_not_symlink(memory_root)?;
    if let Ok(rel) = dir.strip_prefix(memory_root) {
        let mut cur = memory_root.to_path_buf();
        for comp in rel.components() {
            cur.push(comp);
            ensure_not_symlink(&cur)?;
        }
    } else {
        ensure_not_symlink(dir)?;
    }
    Ok(())
}

fn sanitize_single_line(raw: &str, max_chars: usize) -> String {
    if max_chars == 0 {
        return String::new();
    }
    let mut out = String::with_capacity(raw.len().min(max_chars.saturating_mul(2)));
    let mut count = 0usize;
    let mut pending_space = false;
    for ch in raw.chars() {
        if ch.is_control() || ch.is_whitespace() {
            if count > 0 {
                pending_space = true;
            }
            continue;
        }
        if pending_space {
            if count >= max_chars {
                break;
            }
            out.push(' ');
            count += 1;
            pending_space = false;
        }
        if count >= max_chars {
            break;
        }
        out.push(ch);
        count += 1;
    }
    out
}

fn current_utc_iso8601() -> String {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let days = secs / 86_400;
    let sod = secs % 86_400;
    let hour = sod / 3_600;
    let min = (sod % 3_600) / 60;
    let sec = sod % 60;

    // Howard Hinnant civil-from-days algorithm (1970-01-01 = day 0).
    let z = days as i64 + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = y + i64::from(m <= 2);
    format!("{year:04}-{m:02}-{d:02}T{hour:02}:{min:02}:{sec:02}Z")
}

/// Deterministic secret guard rejecting private keys, vault placeholders, JWTs,
/// Bearer tokens, and common provider API token shapes while allowing benign
/// mentions of environment variable names such as `ANTHROPIC_API_KEY`.
pub fn detect_secret_in_memory(title: &str, summary: &str, content: &str) -> Option<&'static str> {
    for hay in [title, summary, content] {
        if hay.contains("PRIVATE KEY-----") {
            return Some("private key block");
        }
        if hay.contains("{{secret:") {
            return Some("secret placeholder");
        }
        let lower = hay.to_ascii_lowercase();
        let bytes = hay.as_bytes();
        // Check `bearer <token>` where token is >= 20 URL-safe/token characters.
        let mut search_from = 0usize;
        while let Some(rel) = lower[search_from..].find("bearer ") {
            let start = search_from + rel + 7;
            let rest = &bytes[start..];
            let tok_len = rest
                .iter()
                .take_while(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
                .count();
            if tok_len >= 20 {
                return Some("bearer token");
            }
            search_from = start;
        }
        for tok in hay.split(|c: char| {
            c.is_whitespace()
                || matches!(
                    c,
                    '"' | '\''
                        | '`'
                        | ','
                        | ';'
                        | ')'
                        | '('
                        | '['
                        | ']'
                        | '{'
                        | '}'
                        | '='
                        | ':'
                        | '&'
                        | '?'
                        | '/'
                        | '<'
                        | '>'
                )
        }) {
            if tok.is_empty() {
                continue;
            }
            if is_known_token_shape(tok) {
                return Some("API token or credential");
            }
            if is_jwt_shape(tok) {
                return Some("JWT token");
            }
        }
    }
    None
}

fn is_known_token_shape(tok: &str) -> bool {
    let rest_is_tok = |s: &str, min_len: usize| {
        s.len() >= min_len
            && s.bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
    };
    if let Some(rest) = tok
        .strip_prefix("sk-ant-")
        .or_else(|| tok.strip_prefix("sk-proj-"))
    {
        return rest_is_tok(rest, 12);
    }
    if let Some(rest) = tok.strip_prefix("sk-") {
        return rest_is_tok(rest, 20);
    }
    for prefix in ["ghp_", "gho_", "ghu_", "ghs_", "xoxb-", "xoxp-", "xoxa-"] {
        if let Some(rest) = tok.strip_prefix(prefix) {
            return rest_is_tok(rest, 16);
        }
    }
    if let Some(rest) = tok.strip_prefix("github_pat_") {
        return rest_is_tok(rest, 20);
    }
    if let Some(rest) = tok.strip_prefix("AKIA") {
        return rest.len() == 16
            && rest
                .bytes()
                .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit());
    }
    if let Some(rest) = tok.strip_prefix("AIza") {
        return rest_is_tok(rest, 20);
    }
    false
}

fn is_jwt_shape(tok: &str) -> bool {
    if !tok.starts_with("eyJ") {
        return false;
    }
    let mut parts = tok.split('.');
    let (Some(h), Some(p), Some(s), None) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        return false;
    };
    let ok = |part: &str, min: usize| {
        part.len() >= min
            && part
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    };
    ok(h, 8) && ok(p, 8) && ok(s, 8)
}

fn format_memory_markdown(entry: &MemoryEntry) -> String {
    format!(
        "---\ntitle: {}\nsummary: {}\nupdated_at: {}\n---\n{}\n",
        sanitize_single_line(&entry.title, MAX_MEMORY_TITLE_CHARS),
        sanitize_single_line(&entry.summary, MAX_MEMORY_SUMMARY_CHARS),
        sanitize_single_line(&entry.updated_at, 40),
        entry.content.trim_end()
    )
}

fn parse_memory_markdown(scope: MemoryScope, slug: &str, raw: &str) -> MemoryEntry {
    let trimmed = raw.trim_start_matches('\u{feff}');
    let mut title = None;
    let mut summary = None;
    let mut updated_at = String::new();
    let mut body = trimmed;

    if let Some(rest) = trimmed
        .strip_prefix("---\n")
        .or_else(|| trimmed.strip_prefix("---\r\n"))
    {
        let mut lines = rest.split_inclusive('\n');
        let mut consumed = 0usize;
        let mut closed = false;
        let mut header_lines = Vec::new();
        for line in &mut lines {
            consumed += line.len();
            let clean = line.trim_end_matches(['\r', '\n']);
            if clean == "---" {
                closed = true;
                break;
            }
            header_lines.push(clean);
        }
        if closed {
            body = &rest[consumed..];
            for h in header_lines {
                if let Some((k, v)) = h.split_once(':') {
                    let key = k.trim();
                    let val = v.trim();
                    if val.is_empty() {
                        continue;
                    }
                    match key {
                        "title" => title = Some(sanitize_single_line(val, MAX_MEMORY_TITLE_CHARS)),
                        "summary" => {
                            summary = Some(sanitize_single_line(val, MAX_MEMORY_SUMMARY_CHARS))
                        }
                        "updated_at" => updated_at = sanitize_single_line(val, 40),
                        _ => {}
                    }
                }
            }
        }
    }

    let content = body.trim().to_string();
    let title = title.filter(|t| !t.is_empty()).unwrap_or_else(|| {
        content
            .lines()
            .find_map(|l| l.trim().strip_prefix("# ").map(str::trim))
            .filter(|t| !t.is_empty())
            .map(|t| sanitize_single_line(t, MAX_MEMORY_TITLE_CHARS))
            .unwrap_or_else(|| slug.to_string())
    });
    let summary = summary.filter(|s| !s.is_empty()).unwrap_or_else(|| {
        content
            .lines()
            .map(str::trim)
            .find(|l| !l.is_empty() && !l.starts_with('#'))
            .map(|l| sanitize_single_line(l, MAX_MEMORY_SUMMARY_CHARS))
            .unwrap_or_else(|| title.clone())
    });

    MemoryEntry {
        scope,
        slug: slug.to_string(),
        title,
        summary,
        content,
        updated_at,
    }
}

struct CachedMemoryDoc {
    stamp: crate::FileStamp,
    entry: MemoryEntry,
    title_l: String,
    summary_l: String,
    content_l: String,
    doc_len: f64,
}

const MAX_CACHED_MEMORY_DOCS: usize = 512;
const MAX_MEMORY_QUERY_CHARS: usize = 256;
const MAX_MEMORY_QUERY_TERMS: usize = 32;

fn memory_doc_cache() -> &'static RwLock<HashMap<PathBuf, Arc<CachedMemoryDoc>>> {
    static CACHE: OnceLock<RwLock<HashMap<PathBuf, Arc<CachedMemoryDoc>>>> = OnceLock::new();
    CACHE.get_or_init(|| RwLock::new(HashMap::new()))
}

fn evict_cached_doc(path: &Path) {
    if let Ok(mut guard) = memory_doc_cache().write() {
        guard.remove(path);
    }
}

fn evict_cached_dir(dir: &Path) {
    if let Ok(mut guard) = memory_doc_cache().write() {
        guard.retain(|k, _| !k.starts_with(dir));
    }
}

fn read_cached_doc(
    scope_root_canon: &Path,
    path: &Path,
    scope: MemoryScope,
    slug: &str,
) -> Option<Arc<CachedMemoryDoc>> {
    let meta = fs::symlink_metadata(path).ok()?;
    if meta.file_type().is_symlink() || !meta.is_file() || meta.len() > MAX_READ_FILE_BYTES {
        return None;
    }
    let stamp = crate::FileStamp::from_meta(&meta);
    // `path` is a verified non-symlink file directly under canonical `scope_root_canon`,
    // so skip redundant `fs::canonicalize` syscall when parent matches `scope_root_canon`.
    let readable = if path.parent() == Some(scope_root_canon) {
        path.to_path_buf()
    } else {
        let canon = fs::canonicalize(path).ok()?;
        if !canon.starts_with(scope_root_canon) {
            return None;
        }
        canon
    };
    let coarse_recent = stamp.is_coarse_recent(crate::now_secs());
    if !coarse_recent
        && let Ok(guard) = memory_doc_cache().read()
        && let Some(hit) = guard.get(&readable)
        && hit.stamp == stamp
        && hit.entry.scope == scope
        && hit.entry.slug == slug
    {
        return Some(Arc::clone(hit));
    }
    let file = fs::File::open(&readable).ok()?;
    let fmeta = file.metadata().ok()?;
    if !fmeta.is_file() || fmeta.len() > MAX_READ_FILE_BYTES {
        return None;
    }
    let fd_stamp = crate::FileStamp::from_meta(&fmeta);
    #[cfg(unix)]
    if fd_stamp.dev != stamp.dev || fd_stamp.ino != stamp.ino {
        return None;
    }
    let mut raw_bytes =
        Vec::with_capacity((fmeta.len() as usize).min(MAX_READ_FILE_BYTES as usize));
    if std::io::Read::read_to_end(
        &mut std::io::Read::take(file, MAX_READ_FILE_BYTES + 1),
        &mut raw_bytes,
    )
    .is_err()
        || raw_bytes.len() as u64 > MAX_READ_FILE_BYTES
    {
        return None;
    }
    let raw = String::from_utf8(raw_bytes).ok()?;
    let entry = parse_memory_markdown(scope, slug, &raw);
    let title_l = entry.title.to_lowercase();
    let summary_l = entry.summary.to_lowercase();
    let content_l = entry.content.to_lowercase();
    let doc_len =
        (entry.slug.len() + title_l.len() + summary_l.len() + content_l.len()).max(1) as f64;
    let doc = Arc::new(CachedMemoryDoc {
        stamp: fd_stamp,
        entry,
        title_l,
        summary_l,
        content_l,
        doc_len,
    });
    if let Ok(mut guard) = memory_doc_cache().write() {
        if guard.len() >= MAX_CACHED_MEMORY_DOCS && !guard.contains_key(&readable) {
            guard.clear();
        }
        guard.insert(readable, Arc::clone(&doc));
    }
    Some(doc)
}

fn read_entry_file(
    scope_root_canon: &Path,
    path: &Path,
    scope: MemoryScope,
    slug: &str,
) -> Option<MemoryEntry> {
    read_cached_doc(scope_root_canon, path, scope, slug).map(|d| d.entry.clone())
}

fn list_scope_docs(
    memory_root: &Path,
    scope: MemoryScope,
    project_key: Option<&str>,
) -> Vec<Arc<CachedMemoryDoc>> {
    let Ok(dir) = scope_dir(memory_root, scope, project_key) else {
        return Vec::new();
    };
    if ensure_dir_no_symlinks(memory_root, &dir).is_err() || !dir.is_dir() {
        return Vec::new();
    }
    let Ok(dir_canon) = fs::canonicalize(&dir) else {
        return Vec::new();
    };
    let Ok(rd) = fs::read_dir(&dir_canon) else {
        return Vec::new();
    };
    let mut docs = Vec::new();
    for item in rd.flatten() {
        let name = item.file_name().to_string_lossy().to_string();
        if name.starts_with('.') {
            continue;
        }
        let Some(slug) = name.strip_suffix(".md") else {
            continue;
        };
        if !is_valid_slug(slug) {
            continue;
        }
        if let Some(doc) = read_cached_doc(&dir_canon, &item.path(), scope, slug) {
            docs.push(doc);
        }
    }
    docs.sort_unstable_by(|a, b| a.entry.slug.cmp(&b.entry.slug));
    docs
}

fn list_all_docs(
    memory_root: &Path,
    scope: Option<MemoryScope>,
    project_key: Option<&str>,
) -> Vec<Arc<CachedMemoryDoc>> {
    let mut out = Vec::new();
    if scope.is_none() || scope == Some(MemoryScope::User) {
        out.extend(list_scope_docs(memory_root, MemoryScope::User, None));
    }
    if scope.is_none() || scope == Some(MemoryScope::Project) {
        out.extend(list_scope_docs(
            memory_root,
            MemoryScope::Project,
            project_key,
        ));
    }
    out
}

/// List saved memories ordered deterministically: `User` (slug asc), then `Project` (slug asc).
pub fn list_memories(
    memory_root: &Path,
    scope: Option<MemoryScope>,
    project_key: Option<&str>,
) -> Vec<MemoryEntry> {
    list_all_docs(memory_root, scope, project_key)
        .into_iter()
        .map(|d| d.entry.clone())
        .collect()
}

/// Read one saved memory by scope and slug.
pub fn read_memory(
    memory_root: &Path,
    scope: MemoryScope,
    project_key: Option<&str>,
    slug: &str,
) -> Result<MemoryEntry, String> {
    if !is_valid_slug(slug) {
        return Err(format!(
            "invalid memory slug '{slug}' (use 1..=64 lowercase ASCII letters, digits, and hyphens)"
        ));
    }
    let dir = scope_dir(memory_root, scope, project_key)?;
    ensure_dir_no_symlinks(memory_root, &dir)?;
    if !dir.is_dir() {
        return Err(format!(
            "memory '{slug}' not found in {} scope",
            scope.as_str()
        ));
    }
    let dir_canon = fs::canonicalize(&dir).map_err(|e| format!("memory dir failed: {e}"))?;
    let path = dir_canon.join(format!("{slug}.md"));
    ensure_not_symlink(&path)?;
    read_entry_file(&dir_canon, &path, scope, slug)
        .ok_or_else(|| format!("memory '{slug}' not found in {} scope", scope.as_str()))
}

/// Save or update one memory atomically under a per-scope file lock.
pub fn save_memory(
    memory_root: &Path,
    project_key: Option<&str>,
    input: &MemorySaveInput,
) -> Result<MemoryEntry, String> {
    if !is_valid_slug(&input.slug) {
        return Err(format!(
            "invalid memory slug '{}' (use 1..=64 lowercase ASCII letters, digits, and hyphens)",
            input.slug
        ));
    }
    let title = sanitize_single_line(&input.title, MAX_MEMORY_TITLE_CHARS);
    if title.is_empty() {
        return Err("memory title must not be empty".to_string());
    }
    let summary = sanitize_single_line(&input.summary, MAX_MEMORY_SUMMARY_CHARS);
    if summary.is_empty() {
        return Err("memory summary must not be empty".to_string());
    }
    let content = input.content.trim().to_string();
    if content.is_empty() {
        return Err("memory content must not be empty".to_string());
    }
    if content.len() > MAX_MEMORY_BODY_BYTES {
        return Err(format!(
            "memory content exceeds {MAX_MEMORY_BODY_BYTES} bytes (got {})",
            content.len()
        ));
    }
    if let Some(kind) = detect_secret_in_memory(&title, &summary, &content) {
        return Err(format!(
            "refusing to save memory containing apparent secret ({kind})"
        ));
    }

    let dir = scope_dir(memory_root, input.scope, project_key)?;
    ensure_dir_no_symlinks(memory_root, &dir)?;
    fs::create_dir_all(&dir).map_err(|e| format!("create memory dir failed: {e}"))?;
    let dir_canon = fs::canonicalize(&dir).map_err(|e| format!("memory dir failed: {e}"))?;
    let _lock = FileLockGuard::acquire(&dir_canon.join(LOCK_FILE_NAME))
        .map_err(|e| format!("lock memory dir failed: {e}"))?;

    let target = dir_canon.join(format!("{}.md", input.slug));
    ensure_not_symlink(&target)?;
    let is_upsert = target.exists();
    if !is_upsert {
        let existing_count = fs::read_dir(&dir_canon)
            .map_err(|e| format!("read memory dir failed: {e}"))?
            .flatten()
            .filter(|e| {
                let name = e.file_name().to_string_lossy().to_string();
                !name.starts_with('.') && name.strip_suffix(".md").is_some_and(is_valid_slug)
            })
            .count();
        if existing_count >= MAX_MEMORIES_PER_SCOPE {
            return Err(format!(
                "{} memory scope is at capacity ({MAX_MEMORIES_PER_SCOPE}); delete or update an existing memory first",
                input.scope.as_str()
            ));
        }
    }

    let entry = MemoryEntry {
        scope: input.scope,
        slug: input.slug.clone(),
        title,
        summary,
        content,
        updated_at: current_utc_iso8601(),
    };
    let payload = format_memory_markdown(&entry);
    reap_write_temps(&target);
    durable_atomic_write(&target, payload.as_bytes())
        .map_err(|e| format!("write memory failed: {}", e.source))?;
    evict_cached_doc(&target);
    Ok(entry)
}

/// Delete one memory file under a per-scope lock. Returns `true` if a file was removed.
pub fn delete_memory(
    memory_root: &Path,
    scope: MemoryScope,
    project_key: Option<&str>,
    slug: &str,
) -> Result<bool, String> {
    if !is_valid_slug(slug) {
        return Err(format!(
            "invalid memory slug '{slug}' (use 1..=64 lowercase ASCII letters, digits, and hyphens)"
        ));
    }
    let dir = scope_dir(memory_root, scope, project_key)?;
    ensure_dir_no_symlinks(memory_root, &dir)?;
    if !dir.is_dir() {
        return Ok(false);
    }
    let dir_canon = fs::canonicalize(&dir).map_err(|e| format!("memory dir failed: {e}"))?;
    let _lock = FileLockGuard::acquire(&dir_canon.join(LOCK_FILE_NAME))
        .map_err(|e| format!("lock memory dir failed: {e}"))?;
    let target = dir_canon.join(format!("{slug}.md"));
    ensure_not_symlink(&target)?;
    match fs::remove_file(&target) {
        Ok(()) => {
            evict_cached_doc(&target);
            Ok(true)
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            evict_cached_doc(&target);
            Ok(false)
        }
        Err(e) => Err(format!("delete memory failed: {e}")),
    }
}

/// Remove all valid non-symlink memory files in `scope`. Returns removed count.
pub fn clear_memories(
    memory_root: &Path,
    scope: MemoryScope,
    project_key: Option<&str>,
) -> Result<usize, String> {
    let dir = scope_dir(memory_root, scope, project_key)?;
    ensure_dir_no_symlinks(memory_root, &dir)?;
    if !dir.is_dir() {
        return Ok(0);
    }
    let dir_canon = fs::canonicalize(&dir).map_err(|e| format!("memory dir failed: {e}"))?;
    let _lock = FileLockGuard::acquire(&dir_canon.join(LOCK_FILE_NAME))
        .map_err(|e| format!("lock memory dir failed: {e}"))?;
    let rd = fs::read_dir(&dir_canon).map_err(|e| format!("read memory dir failed: {e}"))?;
    let mut removed = 0usize;
    for item in rd.flatten() {
        let name = item.file_name().to_string_lossy().to_string();
        if name.starts_with('.') {
            continue;
        }
        let Some(slug) = name.strip_suffix(".md") else {
            continue;
        };
        if !is_valid_slug(slug) {
            continue;
        }
        let path = item.path();
        if let Ok(meta) = fs::symlink_metadata(&path)
            && !meta.file_type().is_symlink()
            && meta.is_file()
            && fs::remove_file(&path).is_ok()
        {
            removed += 1;
        }
    }
    evict_cached_dir(&dir_canon);
    Ok(removed)
}

fn count_substring_occurrences(haystack: &str, needle: &str) -> usize {
    if needle.is_empty() || needle.len() > haystack.len() {
        return 0;
    }
    haystack.matches(needle).count()
}

/// Case-insensitive AND-term search over `slug`, `title`, `summary`, and `content`,
/// ranked by field-weighted Okapi BM25 ($k_1 = 1.2, b = 0.75$) so the most relevant
/// memories surface first while preserving exact AND-term filtering.
pub fn search_memories(
    memory_root: &Path,
    scope: Option<MemoryScope>,
    project_key: Option<&str>,
    query: &str,
    limit: usize,
) -> Vec<MemoryEntry> {
    let capped_query: String = query.chars().take(MAX_MEMORY_QUERY_CHARS).collect();
    let mut terms: Vec<String> = Vec::new();
    for raw_t in capped_query.split_whitespace() {
        let t = raw_t.to_lowercase();
        if !t.is_empty() && !terms.contains(&t) {
            terms.push(t);
            if terms.len() >= MAX_MEMORY_QUERY_TERMS {
                break;
            }
        }
    }
    let cap = limit.clamp(1, MAX_MEMORY_SEARCH_RESULTS);
    let docs = list_all_docs(memory_root, scope, project_key);
    if docs.is_empty() {
        return Vec::new();
    }
    if terms.is_empty() {
        return docs
            .into_iter()
            .take(cap)
            .map(|d| d.entry.clone())
            .collect();
    }

    let n = docs.len() as f64;
    let avgdl = (docs.iter().map(|d| d.doc_len).sum::<f64>() / n).max(1.0);
    let num_terms = terms.len();

    // Single-pass DF + TF accumulation: computes exact weighted_tf once per (doc, term)
    // and accumulates `df[ti]` simultaneously (halves substring scanning, zero lowercase allocs).
    let mut dfs = vec![0usize; num_terms];
    let mut doc_tfs = vec![0.0f64; docs.len() * num_terms];
    let mut all_present_flags = vec![true; docs.len()];

    for (di, doc) in docs.iter().enumerate() {
        let base = di * num_terms;
        for (ti, term) in terms.iter().enumerate() {
            let t = term.as_str();
            let tf_slug = count_substring_occurrences(&doc.entry.slug, t) as f64;
            let tf_title = count_substring_occurrences(&doc.title_l, t) as f64;
            let tf_summary = count_substring_occurrences(&doc.summary_l, t) as f64;
            let tf_content = count_substring_occurrences(&doc.content_l, t) as f64;
            let weighted_tf = tf_slug * 3.5 + tf_title * 3.0 + tf_summary * 2.0 + tf_content;
            if weighted_tf > 0.0 {
                dfs[ti] += 1;
                doc_tfs[base + ti] = weighted_tf;
            } else {
                all_present_flags[di] = false;
            }
        }
    }

    let idfs: Vec<f64> = dfs
        .iter()
        .map(|&df| {
            let df_f = df as f64;
            (((n - df_f + 0.5) / (df_f + 0.5)) + 1.0).ln()
        })
        .collect();

    const K1: f64 = 1.2;
    const B: f64 = 0.75;

    let mut scored: Vec<(f64, usize)> = Vec::new();
    for (di, doc) in docs.iter().enumerate() {
        if !all_present_flags[di] {
            continue;
        }
        let base = di * num_terms;
        let norm_factor = K1 * (1.0 - B + B * (doc.doc_len / avgdl));
        let mut total_score = 0.0f64;
        for ti in 0..num_terms {
            let wtf = doc_tfs[base + ti];
            total_score += idfs[ti] * (wtf * (K1 + 1.0)) / (wtf + norm_factor);
        }
        scored.push((total_score, di));
    }

    scored.sort_unstable_by(|a, b| {
        b.0.total_cmp(&a.0)
            .then_with(|| docs[a.1].entry.scope.cmp(&docs[b.1].entry.scope))
            .then_with(|| docs[a.1].entry.slug.cmp(&docs[b.1].entry.slug))
    });
    scored
        .into_iter()
        .take(cap)
        .map(|(_, di)| docs[di].entry.clone())
        .collect()
}

fn escape_xml(raw: &str, escape_quotes: bool) -> String {
    let mut out = String::with_capacity(raw.len());
    for ch in raw.chars() {
        if ch.is_control() {
            out.push(' ');
            continue;
        }
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' if escape_quotes => out.push_str("&quot;"),
            _ => out.push(ch),
        }
    }
    out
}

/// Format a deterministic, XML-escaped, byte-bounded `<memory_index>` block for Zone 1.
/// Returns empty `text` when `entries` is empty so unused workspaces pay 0 bytes.
pub fn format_memory_index(entries: &[MemoryEntry], max_bytes: usize) -> MemoryIndexOutput {
    if entries.is_empty() || max_bytes == 0 {
        return MemoryIndexOutput::default();
    }
    const GUIDE: &str = "Use `memory` tool to read full entries or save durable user/project learnings (never secrets or temporary task state).";
    const CLOSE: &str = "\n</memory_index>";

    let mut lines: Vec<String> = Vec::with_capacity(entries.len());
    for e in entries {
        lines.push(format!(
            "<memory scope=\"{}\" slug=\"{}\" title=\"{}\">{}</memory>",
            e.scope.as_str(),
            escape_xml(&e.slug, true),
            escape_xml(&e.title, true),
            escape_xml(&e.summary, false),
        ));
    }

    let total = lines.len();
    for include in (0..=total).rev() {
        let omitted = total - include;
        let open = if omitted > 0 {
            format!("<memory_index omitted=\"{omitted}\">\n{GUIDE}")
        } else {
            format!("<memory_index>\n{GUIDE}")
        };
        let mut candidate = String::with_capacity(open.len() + CLOSE.len() + 64);
        candidate.push_str(&open);
        for line in &lines[..include] {
            candidate.push('\n');
            candidate.push_str(line);
        }
        candidate.push_str(CLOSE);
        if candidate.len() <= max_bytes {
            return MemoryIndexOutput {
                text: candidate,
                included: include,
                omitted,
            };
        }
    }

    MemoryIndexOutput {
        text: String::new(),
        included: 0,
        omitted: total,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_root(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("selt-mem-{tag}-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn memory_crud_search_upsert_and_caps() {
        let root = temp_root("crud");
        let pkey = "--tmp-my-app--";

        let saved_u = save_memory(
            &root,
            None,
            &MemorySaveInput {
                scope: MemoryScope::User,
                slug: "no-local-compile".into(),
                title: "No local compile".into(),
                summary: "Run fmt and no-git-cli only locally".into(),
                content: "Defer cargo check and test to CI.".into(),
            },
        )
        .unwrap();
        assert_eq!(saved_u.scope, MemoryScope::User);

        save_memory(
            &root,
            Some(pkey),
            &MemorySaveInput {
                scope: MemoryScope::Project,
                slug: "review-scope".into(),
                title: "Change Review scope".into(),
                summary: "Owned via ReviewScope".into(),
                content: "Resolve Worldline roots via tab.cwd.".into(),
            },
        )
        .unwrap();

        let all = list_memories(&root, None, Some(pkey));
        assert_eq!(all.len(), 2);
        assert_eq!(all[0].scope, MemoryScope::User);
        assert_eq!(all[1].scope, MemoryScope::Project);

        let hits = search_memories(&root, None, Some(pkey), "worldline cwd", 10);
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].slug, "review-scope");

        let read = read_memory(&root, MemoryScope::Project, Some(pkey), "review-scope").unwrap();
        assert_eq!(read.content, "Resolve Worldline roots via tab.cwd.");

        // Reject General workspace for project scope.
        let err = save_memory(
            &root,
            Some(GENERAL_WORKSPACE_KEY),
            &MemorySaveInput {
                scope: MemoryScope::Project,
                slug: "bad-proj".into(),
                title: "Bad".into(),
                summary: "Bad".into(),
                content: "Body".into(),
            },
        )
        .unwrap_err();
        assert!(err.contains("scope='user'"));

        // Fill user scope to capacity (50); allow upsert, reject 51st new slug.
        for i in 1..MAX_MEMORIES_PER_SCOPE {
            save_memory(
                &root,
                None,
                &MemorySaveInput {
                    scope: MemoryScope::User,
                    slug: format!("mem-{i:02}"),
                    title: format!("Title {i}"),
                    summary: format!("Summary {i}"),
                    content: "Body".into(),
                },
            )
            .unwrap();
        }
        assert!(
            save_memory(
                &root,
                None,
                &MemorySaveInput {
                    scope: MemoryScope::User,
                    slug: "mem-overflow".into(),
                    title: "Overflow".into(),
                    summary: "Overflow".into(),
                    content: "Body".into(),
                },
            )
            .is_err()
        );
        save_memory(
            &root,
            None,
            &MemorySaveInput {
                scope: MemoryScope::User,
                slug: "no-local-compile".into(),
                title: "No local compile v2".into(),
                summary: "Updated summary".into(),
                content: "Updated body.".into(),
            },
        )
        .unwrap();

        assert!(delete_memory(&root, MemoryScope::Project, Some(pkey), "review-scope").unwrap());
        assert!(!delete_memory(&root, MemoryScope::Project, Some(pkey), "review-scope").unwrap());
        assert_eq!(clear_memories(&root, MemoryScope::User, None).unwrap(), 50);
        assert!(list_memories(&root, None, Some(pkey)).is_empty());

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn secret_guard_rejects_tokens_and_allows_env_var_names() {
        assert!(detect_secret_in_memory("t", "s", "ANTHROPIC_API_KEY is read from env").is_none());
        assert!(
            detect_secret_in_memory("t", "s", "creds live in ~/.selt/agent/auth.json").is_none()
        );
        assert!(detect_secret_in_memory("t", "s", "sk-ant-api03-abcdefghijklmnopqrst").is_some());
        assert!(detect_secret_in_memory("t", "s", "ghp_1234567890abcdefghijklmnop").is_some());
        assert!(detect_secret_in_memory("t", "s", "-----BEGIN RSA PRIVATE KEY-----").is_some());
        assert!(detect_secret_in_memory("t", "s", "use {{secret:sec_abc}}").is_some());
        assert!(
            detect_secret_in_memory("t", "s", "Authorization: Bearer abcdefghijklmnopqrstuv")
                .is_some()
        );
        assert!(
            detect_secret_in_memory(
                "t",
                "s",
                "eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxMjM0NSJ9.abcdefgh"
            )
            .is_some()
        );
        for leaked in [
            "OPENAI_API_KEY=sk-1234567890abcdefghijklmnop",
            "GITHUB_TOKEN=ghp_1234567890abcdefghijklmnop",
            "AWS_ACCESS_KEY_ID=AKIA1234567890ABCDEF",
            "token:sk-ant-api03-abcdefghijklmnopqrst",
            "https://api.example.com/v1?key=AIzaSyAbCdEfGhIjKlMnOpQrStUvWx",
            "{\"jwt\":\"eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxMjM0NSJ9.abcdefgh\"}",
        ] {
            assert!(
                detect_secret_in_memory("t", "s", leaked).is_some(),
                "expected secret rejection for: {leaked}"
            );
        }
        assert!(detect_secret_in_memory("t", "s", "OPENAI_API_KEY=$OPENAI_API_KEY").is_none());
        assert!(detect_secret_in_memory("t", "s", "https://example.com/api/v1").is_none());
    }

    #[test]
    fn validates_slugs_symlinks_manual_markdown_and_index_cap() {
        assert!(is_valid_slug("a"));
        assert!(is_valid_slug("rust-2024-notes"));
        assert!(!is_valid_slug("-leading"));
        assert!(!is_valid_slug("trailing-"));
        assert!(!is_valid_slug("../escape"));
        assert!(!is_valid_slug("UpperCase"));

        let root = temp_root("edge");
        let user_dir = root.join("user");
        fs::create_dir_all(&user_dir).unwrap();
        fs::write(
            user_dir.join("manual-note.md"),
            "# Manual Title\nFirst line summary.\nSecond line.\n",
        )
        .unwrap();

        #[cfg(unix)]
        {
            let outside = root.join("outside.md");
            fs::write(&outside, "secret outside").unwrap();
            std::os::unix::fs::symlink(&outside, user_dir.join("symlink-note.md")).unwrap();
        }

        let listed = list_memories(&root, Some(MemoryScope::User), None);
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].slug, "manual-note");
        assert_eq!(listed[0].title, "Manual Title");
        assert_eq!(listed[0].summary, "First line summary.");

        assert!(
            format_memory_index(&[], MEMORY_INDEX_CAP_BYTES)
                .text
                .is_empty()
        );

        let xml_entry = MemoryEntry {
            scope: MemoryScope::User,
            slug: "xml-test".into(),
            title: "A & \"B\" <C>".into(),
            summary: "use <foo> & bar".into(),
            content: "body".into(),
            updated_at: "2026-12-21T00:00:00Z".into(),
        };
        let idx = format_memory_index(&[xml_entry], MEMORY_INDEX_CAP_BYTES);
        assert_eq!(idx.included, 1);
        assert_eq!(idx.omitted, 0);
        assert!(idx.text.contains("A &amp; &quot;B&quot; &lt;C&gt;"));
        assert!(idx.text.contains("use &lt;foo&gt; &amp; bar"));

        let many: Vec<MemoryEntry> = (0..10)
            .map(|i| MemoryEntry {
                scope: MemoryScope::User,
                slug: format!("entry-{i:02}"),
                title: format!("Title {i}"),
                summary: "x".repeat(120),
                content: "body".into(),
                updated_at: "2026-12-21T00:00:00Z".into(),
            })
            .collect();
        let capped = format_memory_index(&many, 512);
        assert!(capped.text.len() <= 512);
        assert!(capped.omitted > 0);
        assert!(
            capped
                .text
                .contains(&format!("omitted=\"{}\"", capped.omitted))
        );

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn search_memories_ranks_title_and_slug_matches_above_incidental_mentions() {
        let root = temp_root("bm25");
        save_memory(
            &root,
            None,
            &MemorySaveInput {
                scope: MemoryScope::User,
                slug: "aaa-general-notes".into(),
                title: "General Notes".into(),
                summary: "Misc workspace reminders".into(),
                content:
                    "Various notes about formatting, testing, and one passing mention of pagerank."
                        .into(),
            },
        )
        .unwrap();
        save_memory(
            &root,
            None,
            &MemorySaveInput {
                scope: MemoryScope::User,
                slug: "zzz-pagerank-guide".into(),
                title: "PageRank Tuning".into(),
                summary: "PageRank damping and convergence rules".into(),
                content: "Use PageRank damping 0.85 for repo map symbol graphs.".into(),
            },
        )
        .unwrap();

        let hits = search_memories(&root, Some(MemoryScope::User), None, "pagerank", 10);
        assert_eq!(hits.len(), 2);
        // Even though `aaa-general-notes` sorts first alphabetically, BM25 ranks
        // `zzz-pagerank-guide` #1 due to title/slug/summary field weighting and term density.
        assert_eq!(hits[0].slug, "zzz-pagerank-guide");

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn memory_cache_invalidates_immediately_on_external_overwrite() {
        let root = temp_root("cache-inv");
        save_memory(
            &root,
            None,
            &MemorySaveInput {
                scope: MemoryScope::User,
                slug: "cache-note".into(),
                title: "Before Edit".into(),
                summary: "Original summary".into(),
                content: "Alpha token present.".into(),
            },
        )
        .unwrap();
        let before = search_memories(&root, Some(MemoryScope::User), None, "alpha", 5);
        assert_eq!(before.len(), 1);

        // External overwrite replaces file on disk.
        let file = root.join("user/cache-note.md");
        fs::write(
            &file,
            "---\ntitle: After Edit\nsummary: Updated summary\nupdated_at: 2026-12-23T00:00:00Z\n---\nBeta token only.\n",
        )
        .unwrap();

        let after_alpha = search_memories(&root, Some(MemoryScope::User), None, "alpha", 5);
        assert!(after_alpha.is_empty());
        let after_beta = search_memories(&root, Some(MemoryScope::User), None, "beta", 5);
        assert_eq!(after_beta.len(), 1);
        assert_eq!(after_beta[0].title, "After Edit");

        // Unicode case-insensitive search and cache eviction on delete.
        save_memory(
            &root,
            None,
            &MemorySaveInput {
                scope: MemoryScope::User,
                slug: "unicode-note".into(),
                title: "Migración de Sesión".into(),
                summary: "Guía práctica".into(),
                content: "Configuración en español.".into(),
            },
        )
        .unwrap();
        let uni = search_memories(&root, Some(MemoryScope::User), None, "sesión sesión", 5);
        assert_eq!(uni.len(), 1);
        assert_eq!(uni[0].slug, "unicode-note");
        assert!(delete_memory(&root, MemoryScope::User, None, "unicode-note").unwrap());
        assert!(search_memories(&root, Some(MemoryScope::User), None, "sesión", 5).is_empty());

        let _ = fs::remove_dir_all(&root);
    }
}
