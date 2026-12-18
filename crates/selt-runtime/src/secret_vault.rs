//! Ephemeral, RAM-only blind secret broker for Selt.
//!
//! Stores secrets captured from Web Preview DOM elements or the OS clipboard under
//! opaque handles (`sec_<8hex>` / `{{secret:sec_<8hex>}}`) so agents can copy, paste
//! into preview inputs, write `.env` files, save provider API keys, or inject env vars
//! into shell commands without the raw secret value ever entering LLM context, session
//! JSONL, trace logs, or command output.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{Ordering, compiler_fence};

use base64::Engine as _;
use selt_shared::durable_write::durable_atomic_write;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use uuid::Uuid;

pub const MAX_VAULT_SECRETS: usize = 64;
pub const MAX_REDACTION_TOMBSTONES: usize = 256;
pub const MAX_SECRET_BYTES: usize = 16 * 1024;
pub const MAX_SECRET_LABEL_CHARS: usize = 80;
pub const MIN_REDACT_LEN: usize = 4;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SecretMeta {
    pub handle: String,
    pub token: String,
    pub label: String,
    pub source: String,
    pub length: usize,
    pub sha256_prefix: String,
    pub created_at_ms: u64,
}

fn volatile_zero_bytes(bytes: &mut [u8]) {
    for b in bytes.iter_mut() {
        // SAFETY: `b` points to an initialized, aligned, uniquely owned byte in `bytes`.
        unsafe {
            core::ptr::write_volatile(b, 0);
        }
    }
    compiler_fence(Ordering::SeqCst);
}

struct SecretEntry {
    meta: SecretMeta,
    value: String,
}

impl Drop for SecretEntry {
    fn drop(&mut self) {
        let mut bytes = std::mem::take(&mut self.value).into_bytes();
        volatile_zero_bytes(&mut bytes);
    }
}

#[derive(Default)]
struct SecretRedactorInner {
    /// `(needle, replacement)` sorted longest-needle first so substrings never shadow longer secrets.
    pairs: Vec<(String, String)>,
}

impl Drop for SecretRedactorInner {
    fn drop(&mut self) {
        for (needle, _) in &mut self.pairs {
            let mut bytes = std::mem::take(needle).into_bytes();
            volatile_zero_bytes(&mut bytes);
        }
    }
}

/// Cloneable redactor snapshot safe to move into background threads (e.g. `secret exec`).
/// Zeroes all stored needle bytes on drop via volatile writes + compiler fence.
#[derive(Clone, Default)]
pub struct SecretRedactor {
    inner: Arc<SecretRedactorInner>,
}

impl SecretRedactor {
    pub fn is_empty(&self) -> bool {
        self.inner.pairs.is_empty()
    }

    pub fn max_needle_len(&self) -> usize {
        self.inner.pairs.first().map_or(0, |(n, _)| n.len())
    }

    pub fn redact_str(&self, input: &str) -> String {
        if self.inner.pairs.is_empty() || input.is_empty() {
            return input.to_string();
        }
        let mut out = input.to_string();
        for (needle, replacement) in &self.inner.pairs {
            if !needle.is_empty() && out.contains(needle.as_str()) {
                out = out.replace(needle.as_str(), replacement);
            }
        }
        out
    }

    pub fn redact_json(&self, val: &mut Value) {
        if self.inner.pairs.is_empty() {
            return;
        }
        match val {
            Value::String(s) => {
                let next = self.redact_str(s);
                if next != *s {
                    *s = next;
                }
            }
            Value::Array(items) => {
                for item in items {
                    self.redact_json(item);
                }
            }
            Value::Object(map) => {
                for v in map.values_mut() {
                    self.redact_json(v);
                }
            }
            _ => {}
        }
    }
}

#[derive(Default)]
pub struct SecretVault {
    entries: BTreeMap<String, SecretEntry>,
    /// Session-lifetime tombstones of every secret ever stored, evicted, deleted,
    /// or cleared so `secret delete`/`clear` can never un-redact a prior secret.
    redaction_tombstones: Vec<String>,
    cached_redactor: Arc<SecretRedactor>,
}

impl Drop for SecretVault {
    fn drop(&mut self) {
        for tombstone in &mut self.redaction_tombstones {
            let mut bytes = std::mem::take(tombstone).into_bytes();
            volatile_zero_bytes(&mut bytes);
        }
    }
}

impl SecretVault {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn has_redactions(&self) -> bool {
        !self.cached_redactor.is_empty()
    }

    /// Store a secret in RAM and return ONLY safe metadata (never the raw value).
    pub fn store(
        &mut self,
        label: impl Into<String>,
        source: impl Into<String>,
        raw_value: &str,
        now_ms: u64,
    ) -> Result<SecretMeta, String> {
        let trimmed = raw_value.trim();
        if trimmed.is_empty() {
            return Err("Captured secret is empty".into());
        }
        if trimmed.len() > MAX_SECRET_BYTES {
            return Err(format!(
                "Captured secret exceeds maximum size of {MAX_SECRET_BYTES} bytes"
            ));
        }
        self.record_tombstone(trimmed);
        if self.entries.len() >= MAX_VAULT_SECRETS {
            // Evict oldest secret to stay bounded.
            if let Some(oldest_handle) = self
                .entries
                .values()
                .min_by_key(|e| e.meta.created_at_ms)
                .map(|e| e.meta.handle.clone())
                && let Some(evicted) = self.entries.remove(&oldest_handle)
            {
                self.record_tombstone(&evicted.value);
            }
        }

        let short = Uuid::new_v4().simple().to_string();
        let handle = format!("sec_{}", &short[..8]);
        let token = format!("{{{{secret:{handle}}}}}");
        let clean_label: String = {
            let raw = label.into();
            let t = raw.trim();
            if t.is_empty() {
                "secret".to_string()
            } else {
                t.chars().take(MAX_SECRET_LABEL_CHARS).collect()
            }
        };
        let digest = Sha256::digest(trimmed.as_bytes());
        let sha256_prefix = format!(
            "{:02x}{:02x}{:02x}{:02x}",
            digest[0], digest[1], digest[2], digest[3]
        );
        let meta = SecretMeta {
            handle: handle.clone(),
            token,
            label: clean_label,
            source: source.into(),
            length: trimmed.chars().count(),
            sha256_prefix,
            created_at_ms: now_ms,
        };
        self.entries.insert(
            handle,
            SecretEntry {
                meta: meta.clone(),
                value: trimmed.to_string(),
            },
        );
        self.rebuild_redactor();
        Ok(meta)
    }

    pub fn list(&self) -> Vec<SecretMeta> {
        let mut out: Vec<SecretMeta> = self.entries.values().map(|e| e.meta.clone()).collect();
        out.sort_by_key(|m| m.created_at_ms);
        out
    }

    pub fn meta(&self, handle: &str) -> Option<&SecretMeta> {
        self.entries.get(normalize_handle(handle)).map(|e| &e.meta)
    }

    pub fn get_value(&self, handle: &str) -> Option<&str> {
        self.entries
            .get(normalize_handle(handle))
            .map(|e| e.value.as_str())
    }

    pub fn remove(&mut self, handle: &str) -> bool {
        let Some(removed) = self.entries.remove(normalize_handle(handle)) else {
            return false;
        };
        self.record_tombstone(&removed.value);
        self.rebuild_redactor();
        true
    }

    pub fn clear(&mut self) -> usize {
        let n = self.entries.len();
        if n > 0 {
            let drained: Vec<SecretEntry> =
                std::mem::take(&mut self.entries).into_values().collect();
            for entry in drained {
                self.record_tombstone(&entry.value);
            }
            self.rebuild_redactor();
        }
        n
    }

    /// Resolve any `{{secret:sec_xxxxxxxx}}` tokens inside `input`.
    /// Returns `(resolved_text, handles_used)` or an error if an unknown handle is referenced.
    pub fn resolve_tokens(&self, input: &str) -> Result<(String, Vec<String>), String> {
        if !input.contains("{{secret:") {
            return Ok((input.to_string(), Vec::new()));
        }
        let mut out = String::with_capacity(input.len());
        let mut used = Vec::new();
        let mut rest = input;
        while let Some(start) = rest.find("{{secret:") {
            out.push_str(&rest[..start]);
            let after_prefix = &rest[start + "{{secret:".len()..];
            let Some(end) = after_prefix.find("}}") else {
                return Err("Unclosed {{secret:...}} token (missing '}}')".into());
            };
            let handle = after_prefix[..end].trim();
            let Some(entry) = self.entries.get(handle) else {
                return Err(format!("Unknown or expired secret handle '{handle}'"));
            };
            out.push_str(&entry.value);
            if !used.iter().any(|h| h == handle) {
                used.push(handle.to_string());
            }
            rest = &after_prefix[end + 2..];
        }
        out.push_str(rest);
        Ok((out, used))
    }

    /// Snapshot a standalone redactor covering raw, base64, URL-encoded, JSON-escaped,
    /// hex, and multiline body-line forms of every secret. Backed by the cached snapshot
    /// rebuilt only on vault mutation.
    pub fn redactor(&self) -> SecretRedactor {
        (*self.cached_redactor).clone()
    }

    /// Return the cached shared `Arc<SecretRedactor>` directly without rebuilding.
    pub fn redactor_arc(&self) -> Arc<SecretRedactor> {
        Arc::clone(&self.cached_redactor)
    }

    fn record_tombstone(&mut self, raw: &str) {
        if raw.len() < MIN_REDACT_LEN {
            return;
        }
        if !self.redaction_tombstones.iter().any(|t| t == raw) {
            while self.redaction_tombstones.len() >= MAX_REDACTION_TOMBSTONES {
                let mut evicted = self.redaction_tombstones.remove(0).into_bytes();
                volatile_zero_bytes(&mut evicted);
            }
            self.redaction_tombstones.push(raw.to_string());
        }
    }

    fn rebuild_redactor(&mut self) {
        let mut pairs = Vec::new();
        for entry in self.entries.values() {
            if entry.value.len() < MIN_REDACT_LEN {
                continue;
            }
            let repl = format!("[REDACTED:{}]", entry.meta.handle);
            push_redaction_variants(&mut pairs, &entry.value, &repl);
        }
        for tombstone in &self.redaction_tombstones {
            if tombstone.len() < MIN_REDACT_LEN {
                continue;
            }
            if self.entries.values().any(|e| e.value == *tombstone) {
                continue;
            }
            push_redaction_variants(&mut pairs, tombstone, "[REDACTED]");
        }
        pairs.sort_by(|a, b| {
            std::cmp::Reverse(a.0.len())
                .cmp(&std::cmp::Reverse(b.0.len()))
                .then_with(|| a.0.as_str().cmp(b.0.as_str()))
        });
        pairs.dedup_by(|a, b| {
            if a.0 == b.0 {
                let mut bytes = std::mem::take(&mut a.0).into_bytes();
                volatile_zero_bytes(&mut bytes);
                true
            } else {
                false
            }
        });
        self.cached_redactor = Arc::new(SecretRedactor {
            inner: Arc::new(SecretRedactorInner { pairs }),
        });
    }

    pub fn redact_str(&self, input: &str) -> String {
        if self.cached_redactor.is_empty() || input.is_empty() {
            return input.to_string();
        }
        self.cached_redactor.redact_str(input)
    }

    pub fn redact_json(&self, val: &mut Value) {
        if self.cached_redactor.is_empty() {
            return;
        }
        self.cached_redactor.redact_json(val);
    }
}

fn push_redaction_variants(pairs: &mut Vec<(String, String)>, raw: &str, repl: &str) {
    let b64_std = base64::engine::general_purpose::STANDARD.encode(raw.as_bytes());
    let b64_nopad = base64::engine::general_purpose::STANDARD_NO_PAD.encode(raw.as_bytes());
    let b64_url = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(raw.as_bytes());
    let mut raw_nl = raw.to_string();
    raw_nl.push('\n');
    let b64_nl = base64::engine::general_purpose::STANDARD.encode(raw_nl.as_bytes());
    let pct_upper = percent_encode_secret(raw, true);
    let pct_lower = percent_encode_secret(raw, false);

    pairs.push((raw.to_string(), repl.to_string()));
    for variant in [b64_std, b64_nopad, b64_url, b64_nl, pct_upper, pct_lower] {
        if variant != raw && variant.len() >= MIN_REDACT_LEN {
            pairs.push((variant, repl.to_string()));
        }
    }
    if let Ok(json_quoted) = serde_json::to_string(raw)
        && json_quoted.len() >= 2
    {
        let json_escaped = &json_quoted[1..json_quoted.len() - 1];
        if json_escaped != raw && json_escaped.len() >= MIN_REDACT_LEN {
            pairs.push((json_escaped.to_string(), repl.to_string()));
        }
    }
    if raw.len() <= 512 {
        let mut hex_lower = String::with_capacity(raw.len() * 2);
        for &b in raw.as_bytes() {
            hex_lower.push_str(&format!("{b:02x}"));
        }
        let hex_upper = hex_lower.to_ascii_uppercase();
        pairs.push((hex_lower, repl.to_string()));
        pairs.push((hex_upper, repl.to_string()));
    }
    if raw.contains('\n') {
        for line in raw.lines() {
            let trimmed = line.trim();
            if trimmed.len() >= 12
                && !trimmed.starts_with("-----BEGIN ")
                && !trimmed.starts_with("-----END ")
            {
                pairs.push((trimmed.to_string(), repl.to_string()));
            }
        }
    }
}

/// Normalize `"sec_12345678"` or `"{{secret:sec_12345678}}"` to `"sec_12345678"`.
pub fn normalize_handle(raw: &str) -> &str {
    let trimmed = raw.trim();
    if let Some(inner) = trimmed
        .strip_prefix("{{secret:")
        .and_then(|s| s.strip_suffix("}}"))
    {
        inner.trim()
    } else {
        trimmed
    }
}

fn percent_encode_secret(input: &str, uppercase: bool) -> String {
    let mut out = String::with_capacity(input.len());
    for &b in input.as_bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else if uppercase {
            out.push_str(&format!("%{b:02X}"));
        } else {
            out.push_str(&format!("%{b:02x}"));
        }
    }
    out
}

// ---------------------------------------------------------------------------
// Canonical `.env` file secret upsert (strictly inside project root, 0600 mode)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EnvUpsertReport {
    pub file: String,
    pub key: String,
    pub updated_existing: bool,
    pub value_length: usize,
    pub gitignored: bool,
}

pub fn is_valid_env_var_name(key: &str) -> bool {
    let bytes = key.as_bytes();
    if bytes.is_empty() || bytes.len() > 128 {
        return false;
    }
    (bytes[0].is_ascii_alphabetic() || bytes[0] == b'_')
        && bytes
            .iter()
            .all(|&b| b.is_ascii_alphanumeric() || b == b'_')
}

fn has_forbidden_repo_meta_component(path: &Path) -> bool {
    path.components().any(|comp| {
        matches!(comp, Component::Normal(seg) if {
            let s = seg.to_string_lossy();
            s.eq_ignore_ascii_case(".git") || s.eq_ignore_ascii_case(".husky")
        })
    })
}

fn resolve_safe_project_file(project_root: &Path, rel_path: &str) -> Result<PathBuf, String> {
    let trimmed = rel_path.trim();
    if trimmed.is_empty() || trimmed.contains('\0') {
        return Err("Target file path must not be empty".into());
    }
    let rel = Path::new(trimmed);
    if rel.is_absolute() {
        return Err("Target file path must be relative to the project root".into());
    }
    for comp in rel.components() {
        match comp {
            Component::Normal(seg) => {
                let s = seg.to_string_lossy();
                if s.eq_ignore_ascii_case(".git") || s.eq_ignore_ascii_case(".husky") {
                    return Err("Refusing to write secret inside .git or .husky".into());
                }
            }
            Component::CurDir => {}
            _ => return Err("Target file path must not escape the project root".into()),
        }
    }
    let canon_root = fs::canonicalize(project_root)
        .map_err(|e| format!("Failed to resolve project root: {e}"))?;
    let candidate = canon_root.join(rel);
    if let Ok(meta) = fs::symlink_metadata(&candidate) {
        if meta.file_type().is_symlink() {
            return Err("Refusing to write secret through a symlink".into());
        }
        let canon_cand = fs::canonicalize(&candidate)
            .map_err(|e| format!("Failed to resolve target file: {e}"))?;
        let Ok(rel_canon) = canon_cand.strip_prefix(&canon_root) else {
            return Err("Target file escapes project root".into());
        };
        if has_forbidden_repo_meta_component(rel_canon) {
            return Err("Refusing to write secret inside .git or .husky".into());
        }
    }
    // Verify deepest existing ancestor (via symlink_metadata so dangling symlinks are caught)
    // stays inside `canon_root` and does not traverse `.git` or `.husky`.
    let mut cur = candidate.parent();
    while let Some(dir) = cur {
        if let Ok(meta) = fs::symlink_metadata(dir) {
            if meta.file_type().is_symlink() {
                return Err("Refusing to write secret through a symlink directory".into());
            }
            let canon_dir =
                fs::canonicalize(dir).map_err(|e| format!("Failed to resolve parent dir: {e}"))?;
            let Ok(rel_canon) = canon_dir.strip_prefix(&canon_root) else {
                return Err("Target parent directory escapes project root".into());
            };
            if has_forbidden_repo_meta_component(rel_canon) {
                return Err("Refusing to write secret inside .git or .husky".into());
            }
            break;
        }
        if dir == canon_root {
            break;
        }
        cur = dir.parent();
    }
    Ok(candidate)
}

fn format_dotenv_value(value: &str) -> String {
    let simple = !value.is_empty()
        && value.bytes().all(|b| {
            b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.' | b'@' | b'/' | b':' | b'+')
        });
    if simple {
        return value.to_string();
    }
    let mut quoted = String::with_capacity(value.len() + 2);
    quoted.push('"');
    for ch in value.chars() {
        match ch {
            '\\' => quoted.push_str("\\\\"),
            '"' => quoted.push_str("\\\""),
            '\n' => quoted.push_str("\\n"),
            '\r' => quoted.push_str("\\r"),
            '$' => quoted.push_str("\\$"),
            other => quoted.push(other),
        }
    }
    quoted.push('"');
    quoted
}

fn is_probably_gitignored(project_root: &Path, rel_path: &str) -> bool {
    let Ok(raw) = fs::read_to_string(project_root.join(".gitignore")) else {
        return false;
    };
    let norm = rel_path.trim().trim_start_matches("./");
    let file_name = Path::new(norm)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or(norm);
    for line in raw.lines() {
        let pat = line.trim();
        if pat.is_empty() || pat.starts_with('#') || pat.starts_with('!') {
            continue;
        }
        let pat = pat.trim_start_matches('/');
        if pat == norm || pat == file_name {
            return true;
        }
        if pat == ".env*" && file_name.starts_with(".env") {
            return true;
        }
        if pat == ".env.*" && file_name.starts_with(".env.") {
            return true;
        }
        if pat == "*.local" && file_name.ends_with(".local") {
            return true;
        }
    }
    false
}

/// Atomically upsert `KEY=<value>` in a project-relative `.env` file with mode `0600`.
pub fn upsert_env_file(
    project_root: &Path,
    rel_path: &str,
    key: &str,
    value: &str,
) -> Result<EnvUpsertReport, String> {
    if !is_valid_env_var_name(key) {
        return Err(format!(
            "Invalid environment variable name '{key}' (expected [A-Za-z_][A-Za-z0-9_]*)"
        ));
    }
    let target = resolve_safe_project_file(project_root, rel_path)?;
    let existing = if target.exists() {
        fs::read_to_string(&target).map_err(|e| format!("Failed to read {rel_path}: {e}"))?
    } else {
        String::new()
    };

    let line_ending = if existing.contains("\r\n") {
        "\r\n"
    } else {
        "\n"
    };
    let existing_no_bom = existing.strip_prefix('\u{feff}').unwrap_or(&existing);
    let formatted_val = format_dotenv_value(value);
    let mut updated_existing = false;
    let mut out_lines: Vec<String> = Vec::new();

    let raw_lines: Vec<&str> = existing_no_bom.lines().collect();
    let mut idx = 0usize;
    while idx < raw_lines.len() {
        let raw_line = raw_lines[idx];
        let trimmed = raw_line.trim_start();
        let (prefix, rest) = if let Some(after) = trimmed.strip_prefix("export ") {
            ("export ", after.trim_start())
        } else {
            ("", trimmed)
        };
        if !rest.starts_with('#')
            && let Some((lhs, rhs)) = rest.split_once('=')
            && lhs.trim() == key
        {
            let mut end_idx = idx;
            let rhs_trim = rhs.trim_start();
            if rhs_trim.starts_with('"') && !dotenv_quote_closed(rhs_trim) {
                while end_idx + 1 < raw_lines.len() {
                    end_idx += 1;
                    if dotenv_continuation_closes(raw_lines[end_idx]) {
                        break;
                    }
                }
            }
            if !updated_existing {
                out_lines.push(format!("{prefix}{key}={formatted_val}"));
                updated_existing = true;
            }
            idx = end_idx + 1;
            continue;
        }
        out_lines.push(raw_line.to_string());
        idx += 1;
    }
    if !updated_existing {
        out_lines.push(format!("{key}={formatted_val}"));
    }

    let mut next_content = out_lines.join(line_ending);
    next_content.push_str(line_ending);
    if let Some(parent) = target.parent() {
        fs::create_dir_all(parent)
            .map_err(|e| format!("Failed to create parent directory for {rel_path}: {e}"))?;
    }
    durable_atomic_write(&target, next_content.as_bytes())
        .map_err(|e| format!("Failed to write {rel_path}: {e}"))?;

    Ok(EnvUpsertReport {
        file: rel_path.trim().to_string(),
        key: key.to_string(),
        updated_existing,
        value_length: value.chars().count(),
        gitignored: is_probably_gitignored(project_root, rel_path),
    })
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SecretFileReport {
    pub file: String,
    pub bytes_written: usize,
    pub replacements: usize,
    pub gitignored: bool,
}

fn dotenv_quote_closed(rhs_starting_with_quote: &str) -> bool {
    let mut escaped = false;
    for ch in rhs_starting_with_quote.chars().skip(1) {
        if escaped {
            escaped = false;
            continue;
        }
        if ch == '\\' {
            escaped = true;
        } else if ch == '"' {
            return true;
        }
    }
    false
}

fn dotenv_continuation_closes(line: &str) -> bool {
    let mut escaped = false;
    for ch in line.chars() {
        if escaped {
            escaped = false;
            continue;
        }
        if ch == '\\' {
            escaped = true;
        } else if ch == '"' {
            return true;
        }
    }
    false
}

fn unquote_dotenv_value(raw: &str) -> String {
    let trimmed = raw.trim();
    if let Some(after_open) = trimmed.strip_prefix('"') {
        let mut out = String::with_capacity(after_open.len());
        let mut chars = after_open.chars();
        while let Some(ch) = chars.next() {
            if ch == '"' {
                return out;
            }
            if ch == '\\'
                && let Some(esc) = chars.next()
            {
                match esc {
                    'n' => out.push('\n'),
                    'r' => out.push('\r'),
                    't' => out.push('\t'),
                    '\\' => out.push('\\'),
                    '"' => out.push('"'),
                    '$' => out.push('$'),
                    other => {
                        out.push('\\');
                        out.push(other);
                    }
                }
                continue;
            }
            out.push(ch);
        }
        return out;
    }
    if let Some(after_open) = trimmed.strip_prefix('\'')
        && let Some(end_idx) = after_open.find('\'')
    {
        return after_open[..end_idx].to_string();
    }
    // Strip inline `# comment` on unquoted values when preceded by whitespace.
    if let Some(idx) = trimmed.find(" #").or_else(|| trimmed.find("\t#")) {
        return trimmed[..idx].trim_end().to_string();
    }
    trimmed.to_string()
}

/// Read a single variable's value from a project-relative `.env` file strictly inside `project_root`.
pub fn read_env_file_value(
    project_root: &Path,
    rel_path: &str,
    key: &str,
) -> Result<String, String> {
    if !is_valid_env_var_name(key) {
        return Err(format!(
            "Invalid environment variable name '{key}' (expected [A-Za-z_][A-Za-z0-9_]*)"
        ));
    }
    let target = resolve_safe_project_file(project_root, rel_path)?;
    let raw = fs::read_to_string(&target).map_err(|e| format!("Failed to read {rel_path}: {e}"))?;
    let raw_no_bom = raw.strip_prefix('\u{feff}').unwrap_or(&raw);
    let lines: Vec<&str> = raw_no_bom.lines().collect();
    let mut idx = 0usize;
    while idx < lines.len() {
        let trimmed = lines[idx].trim_start();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            idx += 1;
            continue;
        }
        let rest = trimmed
            .strip_prefix("export ")
            .map(str::trim_start)
            .unwrap_or(trimmed);
        if let Some((lhs, rhs)) = rest.split_once('=')
            && lhs.trim() == key
        {
            let mut combined = rhs.trim_start().to_string();
            if combined.starts_with('"') && !dotenv_quote_closed(&combined) {
                while idx + 1 < lines.len() {
                    idx += 1;
                    combined.push('\n');
                    combined.push_str(lines[idx]);
                    if dotenv_continuation_closes(lines[idx]) {
                        break;
                    }
                }
            }
            let val = unquote_dotenv_value(&combined);
            if val.is_empty() {
                return Err(format!("Variable '{key}' in {rel_path} is empty"));
            }
            return Ok(val);
        }
        idx += 1;
    }
    Err(format!("Variable '{key}' not found in {rel_path}"))
}

/// Atomically write any project-relative file containing resolved secrets with mode `0600`.
pub fn write_secret_file(
    project_root: &Path,
    rel_path: &str,
    resolved_content: &str,
) -> Result<SecretFileReport, String> {
    let target = resolve_safe_project_file(project_root, rel_path)?;
    if let Some(parent) = target.parent() {
        fs::create_dir_all(parent)
            .map_err(|e| format!("Failed to create parent directory for {rel_path}: {e}"))?;
    }
    durable_atomic_write(&target, resolved_content.as_bytes())
        .map_err(|e| format!("Failed to write {rel_path}: {e}"))?;
    Ok(SecretFileReport {
        file: rel_path.trim().to_string(),
        bytes_written: resolved_content.len(),
        replacements: 1,
        gitignored: is_probably_gitignored(project_root, rel_path),
    })
}

/// Replace occurrences of `needle` with `resolved_replacement` inside any existing project-relative file.
/// Fails if `needle` matches more than once unless `replace_all` is true. Preserves owner `+x` bit.
pub fn replace_in_secret_file(
    project_root: &Path,
    rel_path: &str,
    needle: &str,
    resolved_replacement: &str,
    replace_all: bool,
) -> Result<SecretFileReport, String> {
    if needle.is_empty() {
        return Err("target string must not be empty".into());
    }
    let target = resolve_safe_project_file(project_root, rel_path)?;
    #[cfg(unix)]
    let prev_exec = {
        use std::os::unix::fs::PermissionsExt as _;
        fs::metadata(&target)
            .map(|m| m.permissions().mode() & 0o100)
            .unwrap_or(0)
    };
    let existing =
        fs::read_to_string(&target).map_err(|e| format!("Failed to read {rel_path}: {e}"))?;
    let count = existing.matches(needle).count();
    if count == 0 {
        return Err(format!("Target placeholder not found in {rel_path}"));
    }
    if count > 1 && !replace_all {
        return Err(format!(
            "Target placeholder matched {count} times in {rel_path}; make target more specific or pass replace_all=true"
        ));
    }
    let next = existing.replace(needle, resolved_replacement);
    durable_atomic_write(&target, next.as_bytes())
        .map_err(|e| format!("Failed to write {rel_path}: {e}"))?;
    #[cfg(unix)]
    if prev_exec != 0 {
        use std::os::unix::fs::PermissionsExt as _;
        let _ = fs::set_permissions(&target, fs::Permissions::from_mode(0o600 | prev_exec));
    }
    Ok(SecretFileReport {
        file: rel_path.trim().to_string(),
        bytes_written: next.len(),
        replacements: count,
        gitignored: is_probably_gitignored(project_root, rel_path),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn vault_stores_resolves_and_redacts_raw_base64_and_urlencoded_forms() {
        let mut vault = SecretVault::new();
        let secret = "selt_test_51AbCdEfGhIjKlMnOpQrStUv+WxYz/1234=";
        let meta = vault
            .store("Stripe test key", "preview", secret, 1_000)
            .unwrap();
        assert!(meta.handle.starts_with("sec_"));
        assert_eq!(meta.token, format!("{{{{secret:{}}}}}", meta.handle));
        assert_eq!(meta.length, secret.chars().count());
        assert_eq!(meta.sha256_prefix.len(), 8);

        // Token resolution works cleanly and errors on unknown handle.
        let (resolved, used) = vault
            .resolve_tokens(&format!("Bearer {}", meta.token))
            .unwrap();
        assert_eq!(resolved, format!("Bearer {secret}"));
        assert_eq!(used, vec![meta.handle.clone()]);
        assert!(vault.resolve_tokens("{{secret:sec_deadbeef}}").is_err());

        // Redactor catches raw, base64, and URL-encoded leaks in text and JSON.
        let b64 = base64::engine::general_purpose::STANDARD.encode(secret.as_bytes());
        let pct = percent_encode_secret(secret, true);
        let pct_low = percent_encode_secret(secret, false);
        let leaky = format!("raw={secret} b64={b64} pct={pct} pct_low={pct_low}");
        let scrubbed = vault.redact_str(&leaky);
        assert!(!scrubbed.contains(secret));
        assert!(!scrubbed.contains(&b64));
        assert!(!scrubbed.contains(&pct));
        assert!(!scrubbed.contains(&pct_low));
        assert!(scrubbed.contains(&format!("[REDACTED:{}]", meta.handle)));

        let mut doc = serde_json::json!({
            "snapshot": format!("API Key: {secret}"),
            "nested": [b64]
        });
        vault.redact_json(&mut doc);
        assert!(!doc.to_string().contains(secret));
        assert!(!doc.to_string().contains(&b64));

        assert!(vault.remove(&meta.handle));
        assert!(vault.is_empty());
    }

    #[test]
    fn upsert_env_file_preserves_comments_quotes_safely_and_blocks_traversal() {
        let dir = std::env::temp_dir().join(format!("selt-env-upsert-{}", Uuid::new_v4()));
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join(".gitignore"), ".env*\n").unwrap();
        fs::write(
            dir.join(".env.local"),
            "# Local secrets\nEXISTING=1\nSTRIPE_SECRET_KEY=old_val\n",
        )
        .unwrap();

        let rep =
            upsert_env_file(&dir, ".env.local", "STRIPE_SECRET_KEY", "sk_live_abc123").unwrap();
        assert!(rep.updated_existing);
        assert!(rep.gitignored);
        let raw = fs::read_to_string(dir.join(".env.local")).unwrap();
        assert_eq!(
            raw,
            "# Local secrets\nEXISTING=1\nSTRIPE_SECRET_KEY=sk_live_abc123\n"
        );

        // Append a key with special characters -> safely quoted & escaped.
        let rep2 = upsert_env_file(&dir, ".env.local", "APP_SECRET", "a$b \"c\"\nline2").unwrap();
        assert!(!rep2.updated_existing);
        let raw2 = fs::read_to_string(dir.join(".env.local")).unwrap();
        assert!(raw2.contains(r#"APP_SECRET="a\$b \"c\"\nline2""#));

        // Traversal and invalid var names are refused.
        assert!(upsert_env_file(&dir, "../escape.env", "KEY", "val").is_err());
        assert!(upsert_env_file(&dir, "/tmp/escape.env", "KEY", "val").is_err());
        assert!(upsert_env_file(&dir, ".env.local", "BAD-KEY", "val").is_err());

        // `read_env_file_value` round-trips both bare and quoted/escaped values.
        assert_eq!(
            read_env_file_value(&dir, ".env.local", "STRIPE_SECRET_KEY").unwrap(),
            "sk_live_abc123"
        );
        assert_eq!(
            read_env_file_value(&dir, ".env.local", "APP_SECRET").unwrap(),
            "a$b \"c\"\nline2"
        );

        // Generic file write & placeholder replacement work for any file format (`.npmrc`, JSON, PEM, etc.).
        let wr = write_secret_file(&dir, ".npmrc", "//registry.npmjs.org/:_authToken=tok_xyz\n")
            .unwrap();
        assert_eq!(wr.file, ".npmrc");
        let rep =
            replace_in_secret_file(&dir, ".npmrc", "tok_xyz", "tok_rotated_999", false).unwrap();
        assert_eq!(rep.replacements, 1);
        assert_eq!(
            fs::read_to_string(dir.join(".npmrc")).unwrap(),
            "//registry.npmjs.org/:_authToken=tok_rotated_999\n"
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn hardens_tokens_git_paths_env_comments_and_redactor_variants() {
        let mut vault = SecretVault::new();
        let secret = "sk_live_0123456789/\"quote\"";
        let meta = vault.store("api", "test", secret, 100).unwrap();

        // Unclosed token is rejected.
        assert!(
            vault
                .resolve_tokens("Bearer {{secret:sec_unclosed")
                .is_err()
        );

        // Redactor scrubs JSON-escaped, hex, and URL-encoded variants.
        let json_esc = serde_json::to_string(secret).unwrap();
        let hex: String = secret
            .as_bytes()
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        let scrubbed = vault.redact_str(&format!("j={json_esc} h={hex}"));
        assert!(!scrubbed.contains(&json_esc[1..json_esc.len() - 1]));
        assert!(!scrubbed.contains(&hex));

        // `.git` and `.husky` writes are refused; BOM + quoted trailing comment `.env` round-trips.
        let dir = std::env::temp_dir().join(format!("selt-sec-audit-{}", Uuid::new_v4()));
        fs::create_dir_all(dir.join(".git")).unwrap();
        assert!(write_secret_file(&dir, ".git/config", "bad").is_err());
        assert!(write_secret_file(&dir, ".husky/pre-commit", "bad").is_err());

        fs::write(
            dir.join(".env"),
            "\u{feff}TOKEN=\"val#123\" # inline comment\n",
        )
        .unwrap();
        assert_eq!(
            read_env_file_value(&dir, ".env", "TOKEN").unwrap(),
            "val#123"
        );

        // Ambiguous replace_in_secret_file fails unless replace_all = true.
        fs::write(dir.join("cfg.txt"), "PLACEHOLDER and PLACEHOLDER\n").unwrap();
        assert!(replace_in_secret_file(&dir, "cfg.txt", "PLACEHOLDER", "x", false).is_err());
        let rep = replace_in_secret_file(&dir, "cfg.txt", "PLACEHOLDER", "x", true).unwrap();
        assert_eq!(rep.replacements, 2);

        let _ = meta;
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn redactor_arc_is_cached_until_vault_mutation() {
        let mut vault = SecretVault::new();
        let meta = vault.store("k", "test", "super-secret-value", 1).unwrap();
        let r1 = vault.redactor_arc();
        let r2 = vault.redactor_arc();
        assert!(Arc::ptr_eq(&r1, &r2), "redactor_arc must reuse cached Arc");

        vault.remove(&meta.handle);
        let r3 = vault.redactor_arc();
        assert!(!Arc::ptr_eq(&r1, &r3), "mutation must rebuild cached Arc");
        assert!(
            !r3.is_empty(),
            "tombstone must keep previously vaulted secret redacted"
        );
        assert_eq!(r3.redact_str("super-secret-value"), "[REDACTED]");

        vault.store("k2", "test", "second-secret-value", 2).unwrap();
        assert_eq!(vault.clear(), 1);
        assert!(vault.is_empty());
        assert_eq!(vault.redact_str("second-secret-value"), "[REDACTED]");
        let mut doc = serde_json::json!({ "leaked": "second-secret-value" });
        vault.redact_json(&mut doc);
        assert_eq!(doc["leaked"], "[REDACTED]");
    }

    #[test]
    fn tombstones_capped_no_duplicate_needles_and_symlink_git_blocked() {
        let mut vault = SecretVault::new();
        for i in 0..300usize {
            let val = format!("secret-value-item-{i:04}");
            vault.store("k", "test", &val, i as u64).unwrap();
        }
        assert_eq!(vault.redaction_tombstones.len(), MAX_REDACTION_TOMBSTONES);
        assert!(
            !vault
                .redaction_tombstones
                .iter()
                .any(|t| t == "secret-value-item-0000")
        );
        assert!(
            vault
                .redaction_tombstones
                .iter()
                .any(|t| t == "secret-value-item-0299")
        );

        // Verify no duplicate needles exist in the compiled redactor.
        let mut seen = std::collections::HashSet::new();
        for (needle, _) in &vault.cached_redactor.inner.pairs {
            assert!(seen.insert(needle.as_str()), "duplicate needle: {needle}");
        }
        // Preserve required signatures.
        assert!(vault.has_redactions());
        assert!(vault.redactor().max_needle_len() > 0);

        #[cfg(unix)]
        {
            let dir = std::env::temp_dir().join(format!("selt-sec-sym-{}", Uuid::new_v4()));
            fs::create_dir_all(dir.join(".git")).unwrap();
            std::os::unix::fs::symlink(dir.join(".git"), dir.join("gitlink")).unwrap();
            assert!(write_secret_file(&dir, "gitlink/config", "bad").is_err());
            let _ = fs::remove_dir_all(&dir);
        }
    }
}
