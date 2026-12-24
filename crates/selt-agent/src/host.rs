//! Selt host adapter for `selt-agent` (`v0.1.80:agent-core/host/*`).
//!
//! Reads bounded host context files (`verify`, `edits`, `mailbox`, `project`,
//! `diagnostics`), machine-only protected paths (`mine-<tid>.json`), and
//! one-shot `startup-control` files without blocking on FIFOs or oversized files.

use std::collections::BTreeSet;
use std::fs::{self, File};
use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use selt_shared::durable_write::durable_atomic_write;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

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
    read_context_files_inner(events_dir, terminal_id, None)
}

/// Read host context files while omitting `<mailbox>` when its content hash matches
/// `last_mailbox_hash`. Updates `*last_mailbox_hash` to the current mailbox digest hash.
pub fn read_context_files_dedup_mailbox(
    events_dir: &Path,
    terminal_id: &str,
    last_mailbox_hash: &mut Option<String>,
) -> ContextFilesResult {
    let result = read_context_files_inner(events_dir, terminal_id, last_mailbox_hash.as_deref());
    *last_mailbox_hash = result
        .digests
        .iter()
        .find(|d| d.kind == "mailbox")
        .and_then(|d| d.content_hash.clone());
    result
}

fn read_context_files_inner(
    events_dir: &Path,
    terminal_id: &str,
    skip_mailbox_hash: Option<&str>,
) -> ContextFilesResult {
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
        if kind == "mailbox" && skip_mailbox_hash == Some(hash.as_str()) {
            digests.push(ContextFileDigest {
                kind: kind.to_string(),
                present: true,
                size: Some(size),
                consumed_bytes: 0,
                content_hash: Some(hash),
            });
            continue;
        }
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

static PREFLIGHT_SEQ: AtomicU64 = AtomicU64::new(0);

/// Fail-closed host mutation admission (`v0.1.80:agent-core/host/mutation.ts`).
///
/// 1. Refuses any path marked Mine (`protected_paths` from `mine-<tid>.json`).
/// 2. When the host activates a preflight gate (`preflight-gate-<tid>.json`),
///    writes `preflight-request-<tid>-<id>.json` and waits for
///    `preflight-response-<tid>-<id>.json` (`{ "admitted": bool, "reason"?: string }`).
pub fn admit_host_mutation(
    events_dir: Option<&Path>,
    terminal_id: Option<&str>,
    cwd: &Path,
    tool_name: &str,
    raw_path: &str,
    protected_paths: &BTreeSet<PathBuf>,
    cancel: &AtomicBool,
) -> Result<(), String> {
    let trimmed = raw_path.trim();
    if trimmed.is_empty() {
        return Ok(());
    }
    let expanded = selt_shared::expand_tilde_path(trimmed);
    let abs = if expanded.is_absolute() {
        expanded
    } else {
        cwd.join(expanded)
    };
    let canon = fs::canonicalize(&abs).unwrap_or(abs);
    if protected_paths
        .iter()
        .any(|prot| canon == *prot || canon.starts_with(prot))
    {
        return Err(format!(
            "error: '{trimmed}' is marked Mine by the user; ask before editing it"
        ));
    }

    let (Some(dir), Some(tid)) = (events_dir, terminal_id.filter(|s| !s.is_empty())) else {
        return Ok(());
    };
    let gate_path = dir.join(format!("preflight-gate-{tid}.json"));
    if !gate_path.is_file() {
        return Ok(());
    }
    let req_id = format!(
        "pf-{}-{}",
        std::process::id(),
        PREFLIGHT_SEQ.fetch_add(1, Ordering::Relaxed) + 1
    );
    let req_path = dir.join(format!("preflight-request-{tid}-{req_id}.json"));
    let resp_path = dir.join(format!("preflight-response-{tid}-{req_id}.json"));
    let payload = json!({
        "requestId": req_id,
        "terminalId": tid,
        "tool": tool_name,
        "path": trimmed,
    });
    let bytes = serde_json::to_vec(&payload).map_err(|e| e.to_string())?;
    durable_atomic_write(&req_path, &bytes).map_err(|e| e.to_string())?;

    let timeout_ms = std::env::var("SELT_PREFLIGHT_TIMEOUT_MS")
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
        .unwrap_or(15_000);
    let deadline = Instant::now() + Duration::from_millis(timeout_ms);
    while Instant::now() < deadline {
        if cancel.load(Ordering::Relaxed) {
            let _ = fs::remove_file(&req_path);
            return Err("error: mutation cancelled while awaiting host preflight".into());
        }
        if let Ok(raw) = fs::read(&resp_path)
            && let Ok(val) = serde_json::from_slice::<Value>(&raw)
        {
            let _ = fs::remove_file(&resp_path);
            let _ = fs::remove_file(&req_path);
            if val.get("admitted").and_then(Value::as_bool) == Some(true) {
                return Ok(());
            }
            let reason = val
                .get("reason")
                .and_then(Value::as_str)
                .unwrap_or("host preflight denied mutation");
            return Err(format!("error: {reason}"));
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    let _ = fs::remove_file(&req_path);
    Err("error: timed out awaiting host mutation preflight".into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dedup_mailbox_omits_unchanged_and_reincludes_updated() {
        let dir = std::env::temp_dir().join(format!(
            "selt-host-mailbox-dedup-{}",
            uuid::Uuid::new_v4().simple()
        ));
        fs::create_dir_all(&dir).unwrap();
        let tid = "term-1";
        let mailbox_path = dir.join(format!("mailbox-{tid}.txt"));
        fs::write(&mailbox_path, "first note").unwrap();

        let mut last_hash = None;
        let first = read_context_files_dedup_mailbox(&dir, tid, &mut last_hash);
        assert!(first.text.contains("<mailbox>\nfirst note\n</mailbox>"));
        assert!(last_hash.is_some());
        let first_hash = last_hash.clone();

        let second = read_context_files_dedup_mailbox(&dir, tid, &mut last_hash);
        assert!(!second.text.contains("<mailbox>"));
        assert_eq!(last_hash, first_hash);
        let mb_digest = second
            .digests
            .iter()
            .find(|d| d.kind == "mailbox")
            .expect("mailbox digest present");
        assert!(mb_digest.present);
        assert_eq!(mb_digest.consumed_bytes, 0);
        assert_eq!(mb_digest.content_hash, first_hash);

        fs::write(&mailbox_path, "first note\nsecond note").unwrap();
        let third = read_context_files_dedup_mailbox(&dir, tid, &mut last_hash);
        assert!(
            third
                .text
                .contains("<mailbox>\nfirst note\nsecond note\n</mailbox>")
        );
        assert_ne!(last_hash, first_hash);

        let _ = fs::remove_dir_all(&dir);
    }
}
