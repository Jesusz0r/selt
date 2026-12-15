//! Selt host adapter for `selt-agent` (`v0.1.80:agent-core/host/*`).
//!
//! Reads bounded host context files (`verify`, `edits`, `mailbox`, `project`,
//! `diagnostics`), machine-only protected paths (`mine-<tid>.json`), and
//! one-shot `startup-control` files without blocking on FIFOs or oversized files.

use std::collections::BTreeSet;
use std::fs::{self, File};
use std::io::Read as _;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::hash::sha256_hex;

pub const HOST_CONTEXT_BYTES: usize = 64 * 1024;
const PROTECTED_PATHS_BYTES: usize = 64 * 1024;
const CONTEXT_FILES: [&str; 5] = ["verify", "edits", "mailbox", "project", "diagnostics"];

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ContextFileDigest {
    pub kind: String,
    pub present: bool,
    pub size: Option<u64>,
    pub consumed_bytes: usize,
    pub content_hash: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ContextFilesResult {
    pub text: String,
    pub bytes: usize,
    pub digests: Vec<ContextFileDigest>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct StartupControl {
    pub action: String,
    #[serde(default)]
    pub text: Option<String>,
    #[serde(default)]
    pub content: Option<Value>,
}

fn read_regular_bounded(path: &Path, max_bytes: usize) -> Option<(Vec<u8>, u64)> {
    let meta = fs::metadata(path).ok()?;
    if !meta.is_file() {
        return None;
    }
    let file = File::open(path).ok()?;
    let mut buf = Vec::new();
    file.take(max_bytes as u64).read_to_end(&mut buf).ok()?;
    Some((buf, meta.len()))
}

fn find_context_file(events_dir: &Path, kind: &str, terminal_id: &str) -> Option<PathBuf> {
    let candidates = [
        events_dir.join(format!("{kind}-{terminal_id}.txt")),
        events_dir.join(format!("{kind}-{terminal_id}.md")),
        events_dir.join(format!("{kind}.txt")),
    ];
    candidates.into_iter().find(|p| p.is_file())
}

/// Read up to `HOST_CONTEXT_BYTES` across host context files with per-file digests.
pub fn read_context_files(events_dir: &Path, terminal_id: &str) -> ContextFilesResult {
    if terminal_id.trim().is_empty() || !events_dir.is_dir() {
        return ContextFilesResult::default();
    }
    let mut remaining = HOST_CONTEXT_BYTES;
    let mut sections = Vec::new();
    let mut digests = Vec::with_capacity(CONTEXT_FILES.len());

    for kind in CONTEXT_FILES {
        let Some(path) = find_context_file(events_dir, kind, terminal_id) else {
            digests.push(ContextFileDigest {
                kind: kind.to_string(),
                present: false,
                size: None,
                consumed_bytes: 0,
                content_hash: None,
            });
            continue;
        };
        if remaining == 0 {
            let size = fs::metadata(&path).ok().map(|m| m.len());
            digests.push(ContextFileDigest {
                kind: kind.to_string(),
                present: true,
                size,
                consumed_bytes: 0,
                content_hash: None,
            });
            continue;
        }
        let Some((bytes, size)) = read_regular_bounded(&path, remaining) else {
            digests.push(ContextFileDigest {
                kind: kind.to_string(),
                present: false,
                size: None,
                consumed_bytes: 0,
                content_hash: None,
            });
            continue;
        };
        let text = String::from_utf8_lossy(&bytes).trim().to_string();
        if text.is_empty() {
            digests.push(ContextFileDigest {
                kind: kind.to_string(),
                present: true,
                size: Some(size),
                consumed_bytes: 0,
                content_hash: None,
            });
            continue;
        }
        let hash = sha256_hex(text.as_bytes());
        let consumed = text.len().min(remaining);
        remaining = remaining.saturating_sub(consumed);
        sections.push(format!("<{kind}>\n{text}\n</{kind}>"));
        digests.push(ContextFileDigest {
            kind: kind.to_string(),
            present: true,
            size: Some(size),
            consumed_bytes: consumed,
            content_hash: Some(hash),
        });
    }

    let text = sections.join("\n\n");
    let bytes = text.len();
    ContextFilesResult {
        text,
        bytes,
        digests,
    }
}

/// Read host-protected paths (`mine-<tid>.json`), canonicalizing existing entries.
pub fn read_protected_paths(events_dir: &Path, terminal_id: &str) -> BTreeSet<PathBuf> {
    let mut out = BTreeSet::new();
    if terminal_id.trim().is_empty() {
        return out;
    }
    let path = events_dir.join(format!("mine-{terminal_id}.json"));
    let Some((bytes, _)) = read_regular_bounded(&path, PROTECTED_PATHS_BYTES) else {
        return out;
    };
    let Ok(val) = serde_json::from_slice::<Value>(&bytes) else {
        return out;
    };
    let arr = val
        .as_array()
        .or_else(|| val.get("paths").and_then(Value::as_array));
    let Some(items) = arr else {
        return out;
    };
    for item in items {
        if let Some(raw) = item.as_str()
            && !raw.trim().is_empty()
        {
            let p = PathBuf::from(raw.trim());
            let resolved = fs::canonicalize(&p).unwrap_or(p);
            out.insert(resolved);
        }
    }
    out
}

fn claim_control_file(path: &Path, bridge_id: &str) -> Option<StartupControl> {
    let claimed = PathBuf::from(format!("{}.claimed-{bridge_id}", path.display()));
    fs::rename(path, &claimed).ok()?;
    let raw = fs::read_to_string(&claimed).ok();
    let _ = fs::remove_file(&claimed);
    let parsed: Value = serde_json::from_str(raw.as_deref()?).ok()?;
    let action = parsed.get("action").and_then(Value::as_str)?.to_string();
    let text = parsed
        .get("text")
        .and_then(Value::as_str)
        .map(ToString::to_string);
    let content = parsed.get("content").cloned();
    Some(StartupControl {
        action,
        text,
        content,
    })
}

/// Atomically claim and consume `startup-control-<tid>.json` or `startup-control.json`.
pub fn consume_startup_control(
    events_dir: &Path,
    terminal_id: &str,
    bridge_id: &str,
) -> Option<StartupControl> {
    if terminal_id.trim().is_empty() || bridge_id.trim().is_empty() {
        return None;
    }
    claim_control_file(
        &events_dir.join(format!("startup-control-{terminal_id}.json")),
        bridge_id,
    )
    .or_else(|| claim_control_file(&events_dir.join("startup-control.json"), bridge_id))
}

/// Extract visible prompt text from a structured `StartupControl` payload.
pub fn structured_startup_text(control: &StartupControl) -> String {
    if let Some(Value::Array(items)) = &control.content {
        let mut parts = Vec::new();
        for item in items {
            if let Some(s) = item.as_str()
                && !s.is_empty()
            {
                parts.push(s.to_string());
            } else if let Some(t) = item.get("text").and_then(Value::as_str)
                && !t.is_empty()
            {
                parts.push(t.to_string());
            }
        }
        return parts.join("\n");
    }
    control.text.clone().unwrap_or_default()
}

/// Join visible assistant text blocks while excluding thinking/reasoning blocks.
pub fn visible_assistant_text(blocks: &[Value]) -> String {
    blocks
        .iter()
        .filter(|b| {
            !matches!(
                b.get("type").and_then(Value::as_str),
                Some("thinking" | "reasoning" | "redacted_thinking")
            )
        })
        .filter_map(|b| b.get("text").and_then(Value::as_str))
        .collect::<Vec<_>>()
        .join("\n")
}
