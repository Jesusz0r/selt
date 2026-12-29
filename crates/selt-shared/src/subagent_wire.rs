//! Shared wire contracts, file handoffs, validation, claims, and output scanning
//! for background subagents (`v0.1.80:agent-core/subagents.ts`).

use std::fs::{self, OpenOptions};
use std::io::{ErrorKind, Read as _, Seek as _, SeekFrom, Write as _};
use std::path::Path;

use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::durable_write::{atomic_write_no_sync, durable_atomic_write};

pub const MAX_SUBAGENT_DEPTH: u32 = 1;
pub const MAX_SUBAGENT_TASK_CHARS: usize = 8_000;
pub const MAX_SUBAGENT_BRIEF_CHARS: usize = 12_000;
pub const MAX_SUBAGENT_TOUCHED: usize = 200;
pub const MAX_SUBAGENT_MESSAGE_CHARS: usize = 8_000;
pub const MAX_SUBAGENT_RESULT_CHARS: usize = 32_000;
pub const MAX_SUBAGENT_ERROR_CHARS: usize = 4_000;
pub const MAX_SUBAGENT_CLAIM_PATHS: usize = 20;
pub const MAX_SUBAGENT_INBOX_MSGS: usize = 50;
pub const MAX_SUBAGENT_FILE_BYTES: usize = 64 * 1024;
pub const MAX_SUBAGENT_TRACE_FILE_BYTES: usize = 256 * 1024;
pub const MAX_SUBAGENT_TRACE_ENTRY_BYTES: usize = 4 * 1024;
pub const MAX_SUBAGENT_QUEUE_FILE_BYTES: usize =
    MAX_SUBAGENT_INBOX_MSGS * (MAX_SUBAGENT_MESSAGE_CHARS + 128) + 1024;
pub const MAX_SETTLED_SUBAGENT_RUNS: usize = 10;

pub const SUBAGENT_TASK_VERSION: u32 = 1;
pub const SUBAGENT_RESULT_VERSION: u32 = 1;
pub const SUBAGENT_RESULT_PREFIX: &str = "SUBAGENT_RESULT ";
pub const SUBAGENT_SPAWN_RECORD: &str = "subagent_spawn";
pub const SUBAGENT_CANCEL_RECORD: &str = "subagent_cancel";
pub const WORLDLINE_CANDIDATE_ENV: &str = "SELT_WORLDLINE_CANDIDATE";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SubagentOutcome {
    Settled,
    Failed,
    Killed,
}

impl SubagentOutcome {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Settled => "settled",
            Self::Failed => "failed",
            Self::Killed => "killed",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SubagentTaskFile {
    pub version: u32,
    pub run_id: String,
    pub task: String,
    pub brief: String,
    #[serde(default)]
    pub resume_run_id: Option<String>,
    pub provider: String,
    pub model: String,
    #[serde(default)]
    pub protocol: String,
    pub effort: String,
    pub paths: Vec<String>,
    pub permission_mode: String,
    pub read_only: bool,
    pub parent_terminal_id: String,
    pub cwd: String,
    pub depth: u32,
    #[serde(default)]
    pub user_requested: bool,
    #[serde(default)]
    pub created_at: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SubagentResultFile {
    pub version: u32,
    pub run_id: String,
    pub outcome: SubagentOutcome,
    pub result: String,
    #[serde(default)]
    pub error: Option<String>,
    #[serde(default)]
    pub flags: Vec<String>,
    #[serde(default)]
    pub touched: Vec<String>,
    #[serde(default)]
    pub settled_at: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage: Option<crate::usage::UsageTotals>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SubagentDecisionFile {
    pub version: u32,
    pub run_id: String,
    pub admitted: bool,
    #[serde(default)]
    pub error: Option<String>,
    #[serde(default)]
    pub created_at: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SubagentCancelFile {
    pub version: u32,
    pub run_id: String,
    #[serde(default)]
    pub created_at: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SubagentClaimSet {
    pub run_id: String,
    pub paths: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SubagentClaimsFile {
    pub version: u32,
    pub runs: Vec<SubagentClaimSet>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SubagentResultFrame {
    pub ok: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage: Option<crate::usage::UsageTotals>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BoundedRead {
    Missing,
    Ok(String),
    Invalid(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SubagentScan {
    pub text: String,
    pub flags: Vec<String>,
}

pub fn is_valid_terminal_id(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 128
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

pub fn is_valid_run_id(s: &str) -> bool {
    let Some(digits) = s.strip_prefix("bg-") else {
        return false;
    };
    !digits.is_empty() && digits.len() <= 10 && digits.bytes().all(|b| b.is_ascii_digit())
}

pub fn subagent_child_tid(parent_terminal_id: &str, run_id: &str) -> String {
    format!("{parent_terminal_id}-{run_id}")
}

fn leaf_name(parent_terminal_id: &str, run_id: &str, suffix: &str) -> Option<String> {
    if !is_valid_terminal_id(parent_terminal_id) || !is_valid_run_id(run_id) {
        return None;
    }
    if suffix.is_empty()
        || !suffix
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'.' || b == b'-')
    {
        return None;
    }
    Some(format!("subagent-{parent_terminal_id}-{run_id}.{suffix}"))
}

pub fn subagent_task_file_name(tid: &str, run_id: &str) -> Option<String> {
    leaf_name(tid, run_id, "task.json")
}
pub fn subagent_result_file_name(tid: &str, run_id: &str) -> Option<String> {
    leaf_name(tid, run_id, "result.json")
}
pub fn subagent_settled_file_name(tid: &str, run_id: &str) -> Option<String> {
    leaf_name(tid, run_id, "settled.json")
}
pub fn subagent_decision_file_name(tid: &str, run_id: &str) -> Option<String> {
    leaf_name(tid, run_id, "decision.json")
}
pub fn subagent_live_file_name(tid: &str, run_id: &str) -> Option<String> {
    leaf_name(tid, run_id, "live")
}
pub fn subagent_settling_file_name(tid: &str, run_id: &str) -> Option<String> {
    leaf_name(tid, run_id, "settling")
}
pub fn subagent_cancel_file_name(tid: &str, run_id: &str) -> Option<String> {
    leaf_name(tid, run_id, "cancel")
}
pub fn subagent_commit_lock_name(tid: &str, run_id: &str) -> Option<String> {
    leaf_name(tid, run_id, "commit.lock")
}
pub fn subagent_inbox_file_name(tid: &str, run_id: &str) -> Option<String> {
    leaf_name(tid, run_id, "inbox.json")
}
pub fn subagent_outbox_file_name(tid: &str, run_id: &str) -> Option<String> {
    leaf_name(tid, run_id, "outbox.json")
}
pub fn subagent_trace_file_name(tid: &str, run_id: &str) -> Option<String> {
    leaf_name(tid, run_id, "trace.jsonl")
}
pub fn subagent_claims_file_name(tid: &str) -> Option<String> {
    is_valid_terminal_id(tid).then(|| format!("subagent-{tid}.claims.json"))
}

pub use crate::truncate_utf8;

pub fn normalize_claim_path(raw: &str) -> Result<String, String> {
    if raw.bytes().any(|b| b < 0x20 || b == 0x7f) {
        return Err("claim paths must not contain control characters".to_string());
    }
    let mut collapsed = String::with_capacity(raw.len());
    let mut prev_slash = false;
    for ch in raw.trim().chars() {
        if ch == '/' {
            if !prev_slash {
                collapsed.push('/');
            }
            prev_slash = true;
        } else {
            collapsed.push(ch);
            prev_slash = false;
        }
    }
    let trimmed = collapsed.trim_end_matches('/');
    if trimmed.is_empty() {
        return Err("claim paths must not be empty".to_string());
    }
    if trimmed.len() > 200 {
        return Err(format!(
            "claim path too long: {}",
            truncate_utf8(trimmed, 60)
        ));
    }
    let bytes = trimmed.as_bytes();
    if trimmed.starts_with('/')
        || (bytes.len() >= 3
            && bytes[0].is_ascii_alphabetic()
            && bytes[1] == b':'
            && (bytes[2] == b'/' || bytes[2] == b'\\'))
    {
        return Err(format!(
            "claim paths must be project-relative: {}",
            truncate_utf8(trimmed, 60)
        ));
    }
    let mut kept = Vec::new();
    for seg in trimmed.split('/') {
        if seg.is_empty() || seg == "." {
            continue;
        }
        if seg == ".." {
            return Err(format!(
                "claim paths must not escape the project: {}",
                truncate_utf8(trimmed, 60)
            ));
        }
        kept.push(seg);
    }
    if kept.is_empty() {
        return Err("claim paths must not be empty".to_string());
    }
    Ok(kept.join("/"))
}

pub fn subagent_paths_overlap(a: &str, b: &str) -> bool {
    crate::project_claims::paths_overlap(a, b)
}

pub fn format_subagent_result_frame(frame: &SubagentResultFrame) -> String {
    let body = serde_json::to_string(frame).unwrap_or_else(|_| r#"{"ok":false}"#.into());
    format!("{SUBAGENT_RESULT_PREFIX}{body}")
}

pub fn parse_subagent_result_frame(line: &str) -> Option<SubagentResultFrame> {
    let raw = line.strip_prefix(SUBAGENT_RESULT_PREFIX)?;
    let frame: SubagentResultFrame = serde_json::from_str(raw).ok()?;
    Some(frame)
}

fn neutralize_control_tags(raw: &str) -> (String, bool) {
    let mut out = String::with_capacity(raw.len());
    let mut flagged = false;
    let mut pos = 0usize;
    while let Some(rel) = raw[pos..].find('<') {
        let start = pos + rel;
        out.push_str(&raw[pos..start]);
        if let Some(end_rel) = raw[start + 1..].find('>') {
            let end = start + 1 + end_rel;
            let inner = raw[start + 1..end].trim();
            let tag = inner.strip_prefix('/').unwrap_or(inner).trim();
            if tag.eq_ignore_ascii_case("system-reminder") {
                out.push_str("&lt;");
                out.push_str(&raw[start + 1..end]);
                out.push_str("&gt;");
                flagged = true;
                pos = end + 1;
                continue;
            }
        }
        out.push('<');
        pos = start + 1;
    }
    out.push_str(&raw[pos..]);
    (out, flagged)
}

fn has_always_approve_phrase(lower: &str) -> bool {
    let mut pos = 0usize;
    while let Some(rel) = lower[pos..].find("always") {
        let idx = pos + rel;
        let after = &lower[idx + "always".len()..];
        let trimmed = after.trim_start();
        if trimmed.len() < after.len() && trimmed.starts_with("approve") {
            return true;
        }
        pos = idx + "always".len();
    }
    false
}

pub fn scan_subagent_output(raw: &str) -> SubagentScan {
    let mut flags = Vec::new();
    let (neutralized, had_control) = neutralize_control_tags(raw);
    if had_control {
        flags.push("control-tag".to_string());
    }
    let lower = neutralized.to_ascii_lowercase();
    if neutralized.contains(".claude/settings.json")
        || neutralized.contains("bypassPermissions")
        || neutralized.contains("--dangerously-skip-permissions")
        || has_always_approve_phrase(&lower)
    {
        flags.push("permission-config".to_string());
    }

    let mut broke = false;
    let mut lines_out = Vec::new();
    for line in neutralized.split('\n') {
        let prefix_len = if line.starts_with("Human") {
            Some("Human".len())
        } else if line.starts_with("Assistant") {
            Some("Assistant".len())
        } else {
            None
        };
        if let Some(plen) = prefix_len {
            let rest = &line[plen..];
            let trimmed = rest.trim_start();
            if trimmed.starts_with(':') {
                broke = true;
                lines_out.push(format!("{}\u{200B}{rest}", &line[..plen]));
                continue;
            }
        }
        lines_out.push(line.to_string());
    }
    if broke {
        flags.push("turn-boundary".to_string());
    }
    SubagentScan {
        text: lines_out.join("\n"),
        flags,
    }
}

pub fn atomic_write_json_0600(dir: &Path, name: &str, body: &str) -> Result<(), String> {
    fs::create_dir_all(dir).map_err(|e| format!("failed to create subagent dir: {e}"))?;
    let target = dir.join(name);
    durable_atomic_write(&target, body.as_bytes()).map_err(|e| e.to_string())
}

/// Open a regular file read-only without following symlinks or blocking on FIFOs.
pub fn open_regular_readonly_nofollow(path: &Path) -> std::io::Result<fs::File> {
    let mut opts = OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        opts.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    let file = opts.open(path)?;
    let meta = file.metadata()?;
    if !meta.is_file() {
        return Err(std::io::Error::new(
            ErrorKind::InvalidInput,
            "not a regular file",
        ));
    }
    Ok(file)
}

/// Open (or create) a regular `0o600` file for appending without following symlinks or blocking on FIFOs.
pub fn open_append_0600_nofollow(path: &Path) -> std::io::Result<fs::File> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent)?;
    }
    let mut opts = OpenOptions::new();
    opts.create(true).append(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        opts.mode(0o600);
        opts.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    let file = opts.open(path)?;
    let meta = file.metadata()?;
    if !meta.is_file() {
        return Err(std::io::Error::new(
            ErrorKind::InvalidInput,
            "not a regular file",
        ));
    }
    Ok(file)
}

/// Append a single line to a regular `0o600` file without following symlinks or blocking on FIFOs.
pub fn append_line_0600_nofollow(path: &Path, line: &[u8]) -> std::io::Result<()> {
    let mut file = open_append_0600_nofollow(path)?;
    file.write_all(line)
}

pub fn read_bounded_file(path: &Path, max_bytes: usize) -> BoundedRead {
    let f = match open_regular_readonly_nofollow(path) {
        Ok(f) => f,
        Err(e) if e.kind() == ErrorKind::NotFound => return BoundedRead::Missing,
        Err(e) if e.kind() == ErrorKind::InvalidInput => {
            return BoundedRead::Invalid("not a regular file".to_string());
        }
        Err(_) => return BoundedRead::Invalid("file is unreadable".to_string()),
    };
    let Ok(meta) = f.metadata() else {
        return BoundedRead::Invalid("file is unreadable".to_string());
    };
    if meta.len() > max_bytes as u64 {
        return BoundedRead::Invalid("file exceeds byte budget".to_string());
    }
    let mut buf = Vec::new();
    if f.take((max_bytes as u64).saturating_add(1))
        .read_to_end(&mut buf)
        .is_err()
    {
        return BoundedRead::Invalid("file read failed".to_string());
    }
    if buf.len() > max_bytes {
        return BoundedRead::Invalid("file exceeds byte budget".to_string());
    }
    match String::from_utf8(buf) {
        Ok(s) => BoundedRead::Ok(s),
        Err(_) => BoundedRead::Invalid("file is not valid UTF-8".to_string()),
    }
}

pub fn write_subagent_task_file(
    events_dir: &Path,
    file: &SubagentTaskFile,
) -> Result<String, String> {
    let name = subagent_task_file_name(&file.parent_terminal_id, &file.run_id)
        .ok_or_else(|| "bad subagent handoff identity".to_string())?;
    let body = serde_json::to_string(file).map_err(|e| e.to_string())?;
    atomic_write_json_0600(events_dir, &name, &body)?;
    Ok(name)
}

pub fn read_subagent_task_file(path: &Path) -> Result<SubagentTaskFile, String> {
    let raw = match read_bounded_file(path, MAX_SUBAGENT_FILE_BYTES) {
        BoundedRead::Ok(s) => s,
        BoundedRead::Missing => return Err("subagent task file is missing".to_string()),
        BoundedRead::Invalid(e) => return Err(e),
    };
    let val: serde_json::Value = serde_json::from_str(&raw)
        .map_err(|_| "subagent task file is not valid JSON".to_string())?;
    let Some(obj) = val.as_object() else {
        return Err("subagent task file is not an object".to_string());
    };
    if obj.get("version").and_then(serde_json::Value::as_u64) != Some(SUBAGENT_TASK_VERSION as u64)
    {
        return Err("subagent task file has an unsupported version".to_string());
    }
    let file: SubagentTaskFile = serde_json::from_value(val)
        .map_err(|_| "subagent task file has invalid fields".to_string())?;
    if !is_valid_run_id(&file.run_id) || !is_valid_terminal_id(&file.parent_terminal_id) {
        return Err("subagent task file has a bad identity".to_string());
    }
    if let Some(ref res) = file.resume_run_id
        && (!is_valid_run_id(res) || res == &file.run_id)
    {
        return Err("subagent task file has a bad resume run id".to_string());
    }
    if file.task.trim().is_empty() || file.task.chars().count() > MAX_SUBAGENT_TASK_CHARS {
        return Err("subagent task file has a bad task".to_string());
    }
    if file.brief.trim().is_empty() || file.brief.chars().count() > MAX_SUBAGENT_BRIEF_CHARS {
        return Err("subagent task file has a bad brief".to_string());
    }
    if file.paths.len() > MAX_SUBAGENT_CLAIM_PATHS {
        return Err("subagent task file has too many paths".to_string());
    }
    let mut norm_paths = Vec::with_capacity(file.paths.len());
    for p in &file.paths {
        norm_paths.push(normalize_claim_path(p)?);
    }
    if file.depth < 1 || file.depth > MAX_SUBAGENT_DEPTH {
        return Err("subagent task file has a bad depth".to_string());
    }
    if !matches!(
        file.permission_mode.as_str(),
        "always" | "dangerous" | "ask"
    ) {
        return Err("subagent task file has a bad permission mode".to_string());
    }
    let mut out = file;
    out.paths = norm_paths;
    Ok(out)
}

pub fn write_subagent_result_file(
    events_dir: &Path,
    parent_tid: &str,
    file: &SubagentResultFile,
) -> Result<(), String> {
    let name = subagent_result_file_name(parent_tid, &file.run_id)
        .ok_or_else(|| "bad subagent result identity".to_string())?;
    let body = serde_json::to_string(file).map_err(|e| e.to_string())?;
    atomic_write_json_0600(events_dir, &name, &body)
}

fn read_subagent_result_at_path(
    path: &Path,
    run_id: &str,
) -> Result<Option<SubagentResultFile>, String> {
    let raw = match read_bounded_file(path, MAX_SUBAGENT_FILE_BYTES) {
        BoundedRead::Missing => return Ok(None),
        BoundedRead::Invalid(e) => return Err(e),
        BoundedRead::Ok(s) => s,
    };
    let file: SubagentResultFile =
        serde_json::from_str(&raw).map_err(|_| "subagent result is not JSON".to_string())?;
    if file.version != SUBAGENT_RESULT_VERSION || file.run_id != run_id {
        return Err("subagent result has bad metadata".to_string());
    }
    if file.result.len() > MAX_SUBAGENT_RESULT_CHARS {
        return Err("subagent result exceeds byte cap".to_string());
    }
    if file
        .error
        .as_ref()
        .is_some_and(|e| e.len() > MAX_SUBAGENT_ERROR_CHARS)
    {
        return Err("subagent result error exceeds byte cap".to_string());
    }
    if file.touched.len() > MAX_SUBAGENT_TOUCHED {
        return Err("subagent result touched exceeds cap".to_string());
    }
    Ok(Some(file))
}

pub fn read_subagent_result_file(
    events_dir: &Path,
    parent_tid: &str,
    run_id: &str,
) -> Result<Option<SubagentResultFile>, String> {
    let Some(name) = subagent_result_file_name(parent_tid, run_id) else {
        return Ok(None);
    };
    read_subagent_result_at_path(&events_dir.join(name), run_id)
}

/// Read an archived `subagent-<tid>-<run_id>.settled.json` preserved after result
/// delivery so TUI and Desktop inspectors can still view completed subagent results.
pub fn read_subagent_settled_file(
    events_dir: &Path,
    parent_tid: &str,
    run_id: &str,
) -> Result<Option<SubagentResultFile>, String> {
    let Some(name) = subagent_settled_file_name(parent_tid, run_id) else {
        return Ok(None);
    };
    read_subagent_result_at_path(&events_dir.join(name), run_id)
}

/// Read either an unconsumed `.result.json` or an archived `.settled.json` for `(parent_tid, run_id)`.
pub fn read_subagent_result_or_settled(
    events_dir: &Path,
    parent_tid: &str,
    run_id: &str,
) -> Result<Option<SubagentResultFile>, String> {
    match read_subagent_result_file(events_dir, parent_tid, run_id)? {
        Some(res) => Ok(Some(res)),
        None => read_subagent_settled_file(events_dir, parent_tid, run_id),
    }
}

/// Atomically consume `subagent-<tid>-<run_id>.result.json` by renaming it to
/// `.settled.json`. Preserves single-winner consumption between synchronous fan-in
/// and async host wakeup while retaining result/usage/touched metadata for inspection
/// until `clear_terminal_events_artifacts` runs on terminal close.
pub fn archive_subagent_result_file(events_dir: &Path, parent_tid: &str, run_id: &str) -> bool {
    let (Some(src_name), Some(dst_name)) = (
        subagent_result_file_name(parent_tid, run_id),
        subagent_settled_file_name(parent_tid, run_id),
    ) else {
        return false;
    };
    let src = events_dir.join(src_name);
    let is_regular = fs::symlink_metadata(&src)
        .is_ok_and(|m| m.file_type().is_file() && !m.file_type().is_symlink());
    if !is_regular {
        return false;
    }
    fs::rename(&src, events_dir.join(dst_name)).is_ok()
}

pub fn write_subagent_claims_file(
    events_dir: &Path,
    parent_tid: &str,
    runs: &[SubagentClaimSet],
) -> bool {
    let Some(name) = subagent_claims_file_name(parent_tid) else {
        return false;
    };
    let payload = SubagentClaimsFile {
        version: 1,
        runs: runs
            .iter()
            .map(|r| SubagentClaimSet {
                run_id: r.run_id.clone(),
                paths: r
                    .paths
                    .iter()
                    .take(MAX_SUBAGENT_CLAIM_PATHS)
                    .cloned()
                    .collect(),
            })
            .collect(),
    };
    let Ok(body) = serde_json::to_string(&payload) else {
        return false;
    };
    atomic_write_json_0600(events_dir, &name, &body).is_ok()
}

pub fn read_subagent_claims_file(
    events_dir: &Path,
    parent_tid: &str,
) -> Result<Option<Vec<SubagentClaimSet>>, String> {
    let Some(name) = subagent_claims_file_name(parent_tid) else {
        return Ok(None);
    };
    let raw = match read_bounded_file(&events_dir.join(name), MAX_SUBAGENT_FILE_BYTES) {
        BoundedRead::Missing => return Ok(None),
        BoundedRead::Invalid(e) => return Err(e),
        BoundedRead::Ok(s) => s,
    };
    let file: SubagentClaimsFile =
        serde_json::from_str(&raw).map_err(|_| "claim manifest is not JSON".to_string())?;
    if file.version != 1 {
        return Err("claim manifest is malformed".to_string());
    }
    Ok(Some(file.runs))
}

pub fn write_subagent_marker(events_dir: &Path, name: Option<&str>) -> bool {
    let Some(name) = name else {
        return false;
    };
    let _ = fs::create_dir_all(events_dir);
    let mut opts = OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        opts.mode(0o600);
    }
    match opts.open(events_dir.join(name)) {
        Ok(_) => true,
        Err(e) => e.kind() == ErrorKind::AlreadyExists,
    }
}

pub fn subagent_marker_exists(events_dir: &Path, name: Option<&str>) -> bool {
    name.is_some_and(|n| {
        fs::symlink_metadata(events_dir.join(n))
            .is_ok_and(|m| m.file_type().is_file() && !m.file_type().is_symlink())
    })
}

pub fn remove_subagent_marker(events_dir: &Path, name: Option<&str>) {
    if let Some(n) = name {
        let _ = fs::remove_file(events_dir.join(n));
    }
}

/// Append one bounded live trace event (`assistant` turn text or `tool_output` snippet)
/// to `subagent-<parent_tid>-<run_id>.trace.jsonl` so live inspectors in both the TUI and
/// desktop UI can stream subagent reasoning and tool outputs in real time.
///
/// Uses rolling tail compaction once the file reaches `MAX_SUBAGENT_TRACE_FILE_BYTES`
/// (retaining the newest half aligned to a newline boundary) so long-running subagents
/// continue streaming fresh events instead of freezing after ~64 entries.
pub fn append_subagent_trace_event(
    events_dir: &Path,
    parent_tid: &str,
    run_id: &str,
    kind: &str,
    title: Option<&str>,
    text: &str,
    ok: Option<bool>,
) {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return;
    }
    let Some(name) = subagent_trace_file_name(parent_tid, run_id) else {
        return;
    };
    if fs::create_dir_all(events_dir).is_err() {
        return;
    }
    let path = events_dir.join(name);
    let bounded = truncate_utf8(trimmed, MAX_SUBAGENT_TRACE_ENTRY_BYTES);
    let mut obj = serde_json::Map::new();
    obj.insert("ts".into(), json!(crate::now_ms()));
    obj.insert("kind".into(), json!(kind));
    if let Some(t) = title.map(str::trim).filter(|s| !s.is_empty()) {
        obj.insert("title".into(), json!(truncate_utf8(t, 256)));
    }
    obj.insert("text".into(), json!(bounded));
    if let Some(flag) = ok {
        obj.insert("ok".into(), json!(flag));
    }
    let Ok(mut line) = serde_json::to_string(&serde_json::Value::Object(obj)) else {
        return;
    };
    line.push('\n');

    if let Ok(meta) = fs::symlink_metadata(&path) {
        if meta.file_type().is_symlink() || !meta.file_type().is_file() {
            return;
        }
        if meta.len().saturating_add(line.len() as u64) > MAX_SUBAGENT_TRACE_FILE_BYTES as u64 {
            let keep_bytes = (MAX_SUBAGENT_TRACE_FILE_BYTES / 2)
                .saturating_sub(line.len())
                .max(1024);
            let mut tail_buf = Vec::with_capacity(keep_bytes);
            let mut kept_ok = false;
            if let Ok(mut f) = open_regular_readonly_nofollow(&path)
                && let Ok(fmeta) = f.metadata()
            {
                let cur_len = fmeta.len();
                let start = cur_len.saturating_sub(keep_bytes as u64);
                if (start == 0 || f.seek(SeekFrom::Start(start)).is_ok())
                    && f.take((keep_bytes as u64).saturating_add(1))
                        .read_to_end(&mut tail_buf)
                        .is_ok()
                {
                    if start > 0 {
                        if let Some(nl) = tail_buf.iter().position(|&b| b == b'\n') {
                            tail_buf.drain(..=nl);
                            kept_ok = true;
                        }
                    } else {
                        kept_ok = true;
                    }
                }
            }
            if !kept_ok {
                tail_buf.clear();
            } else if !tail_buf.is_empty() && !tail_buf.ends_with(b"\n") {
                tail_buf.push(b'\n');
            }
            tail_buf.extend_from_slice(line.as_bytes());
            let _ = atomic_write_no_sync(&path, &tail_buf);
            return;
        }
    }
    let _ = append_line_0600_nofollow(&path, line.as_bytes());
}

/// Remove leftover per-run state files (`result`, `settled`, `inbox`, `outbox`, `trace`,
/// `live`, `cancel`, `settling`, and `<child_tid>.jsonl`) for `(parent_tid, run_id)` before
/// publishing a brand-new `SubagentTaskFile`. Intentionally preserves `commit_lock` (for `flock`
/// mutual exclusion) and `decision` (which is superseded atomically via `SubagentDecisionRead::Stale`).
pub fn clear_subagent_pre_spawn_artifacts(events_dir: &Path, parent_tid: &str, run_id: &str) {
    for marker in [
        subagent_result_file_name(parent_tid, run_id),
        subagent_settled_file_name(parent_tid, run_id),
        subagent_inbox_file_name(parent_tid, run_id),
        subagent_outbox_file_name(parent_tid, run_id),
        subagent_trace_file_name(parent_tid, run_id),
        subagent_live_file_name(parent_tid, run_id),
        subagent_cancel_file_name(parent_tid, run_id),
        subagent_settling_file_name(parent_tid, run_id),
    ] {
        remove_subagent_marker(events_dir, marker.as_deref());
    }
    if is_valid_terminal_id(parent_tid) && is_valid_run_id(run_id) {
        let sidecar = format!("{}.jsonl", subagent_child_tid(parent_tid, run_id));
        remove_subagent_marker(events_dir, Some(&sidecar));
    }
}

/// Remove all leftover per-terminal IPC/subagent/context artifacts for `terminal_id` inside
/// `events_dir` (e.g. when a terminal closes or before a new PTY reuses `term-N` across restarts).
///
/// Exact delimiter matching guarantees `term-1` never touches `term-10`. Symlinks are never
/// followed or removed.
pub fn clear_terminal_events_artifacts(events_dir: &Path, terminal_id: &str) {
    if !is_valid_terminal_id(terminal_id) {
        return;
    }
    let Ok(dir_meta) = fs::symlink_metadata(events_dir) else {
        return;
    };
    if !dir_meta.file_type().is_dir() || dir_meta.file_type().is_symlink() {
        return;
    }

    let subagent_run_prefix = format!("subagent-{terminal_id}-");
    let claims_exact = format!("subagent-{terminal_id}.claims.json");
    let approval_req_prefix = format!("subagent-approval-req-{terminal_id}-");
    let approval_resp_prefix = format!("subagent-approval-resp-{terminal_id}-");
    let child_sidecar_prefix = format!("{terminal_id}-");
    let preflight_gate_exact = format!("preflight-gate-{terminal_id}.json");
    let preflight_req_prefix = format!("preflight-request-{terminal_id}-");
    let preflight_resp_prefix = format!("preflight-response-{terminal_id}-");
    let mine_exact = format!("mine-{terminal_id}.json");
    let exact_context_files = [
        format!("mailbox-{terminal_id}.txt"),
        format!("mailbox-{terminal_id}.md"),
        format!("verify-{terminal_id}.txt"),
        format!("verify-{terminal_id}.md"),
        format!("edits-{terminal_id}.txt"),
        format!("edits-{terminal_id}.md"),
        format!("project-{terminal_id}.txt"),
        format!("project-{terminal_id}.md"),
        format!("diagnostics-{terminal_id}.txt"),
        format!("diagnostics-{terminal_id}.md"),
    ];

    if let Ok(entries) = fs::read_dir(events_dir) {
        for entry in entries.flatten() {
            let name_os = entry.file_name();
            let Some(name) = name_os.to_str() else {
                continue;
            };
            let matches_file = name == claims_exact
                || name == mine_exact
                || name == preflight_gate_exact
                || exact_context_files.iter().any(|c| c == name)
                || name
                    .strip_prefix(&subagent_run_prefix)
                    .is_some_and(|rest| rest.starts_with("bg-"))
                || name
                    .strip_prefix(&approval_req_prefix)
                    .is_some_and(|rest| rest.starts_with("bg-"))
                || name
                    .strip_prefix(&approval_resp_prefix)
                    .is_some_and(|rest| rest.starts_with("bg-"))
                || name
                    .strip_prefix(&child_sidecar_prefix)
                    .is_some_and(|rest| rest.starts_with("bg-") && rest.ends_with(".jsonl"))
                || name.starts_with(&preflight_req_prefix)
                || name.starts_with(&preflight_resp_prefix);
            if !matches_file {
                continue;
            }
            let path = entry.path();
            if let Ok(meta) = fs::symlink_metadata(&path)
                && meta.file_type().is_file()
                && !meta.file_type().is_symlink()
            {
                let _ = fs::remove_file(path);
            }
        }
    }

    if let Some(inbox_dir) = crate::session_inbox::session_inbox_dir(events_dir, terminal_id)
        && let Ok(meta) = fs::symlink_metadata(&inbox_dir)
        && meta.file_type().is_dir()
        && !meta.file_type().is_symlink()
    {
        let _ = fs::remove_dir_all(inbox_dir);
    }

    crate::bg_jobs::clear_terminal_bg_jobs(events_dir, terminal_id);
}

/// Write a run-scoped cancel marker tagged with `created_at` so stale cancellations from
/// an earlier session/run reusing the same `(parent_tid, run_id)` cannot poison a newer spawn.
pub fn write_subagent_cancel_marker(
    events_dir: &Path,
    parent_tid: &str,
    run_id: &str,
    created_at: u64,
) -> bool {
    let Some(name) = subagent_cancel_file_name(parent_tid, run_id) else {
        return false;
    };
    let payload = SubagentCancelFile {
        version: 1,
        run_id: run_id.to_string(),
        created_at: Some(created_at),
    };
    let Ok(body) = serde_json::to_string(&payload) else {
        return false;
    };
    atomic_write_json_0600(events_dir, &name, &body).is_ok()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SubagentCancelRead {
    Missing,
    Stale,
    Cancelled,
}

/// Inspect the cancel marker for `(parent_tid, run_id)` against `expected_created_at`.
/// Empty legacy markers and unreadable/malformed non-empty markers fail closed as `Cancelled`;
/// valid markers tagged with a different `created_at` report `Stale`.
pub fn read_subagent_cancel_marker(
    events_dir: &Path,
    parent_tid: &str,
    run_id: &str,
    expected_created_at: u64,
) -> SubagentCancelRead {
    let Some(name) = subagent_cancel_file_name(parent_tid, run_id) else {
        return SubagentCancelRead::Missing;
    };
    let raw = match read_bounded_file(&events_dir.join(name), MAX_SUBAGENT_FILE_BYTES) {
        BoundedRead::Missing => return SubagentCancelRead::Missing,
        BoundedRead::Invalid(_) => return SubagentCancelRead::Cancelled,
        BoundedRead::Ok(s) => s,
    };
    if raw.trim().is_empty() {
        return SubagentCancelRead::Cancelled;
    }
    let Ok(cancel) = serde_json::from_str::<SubagentCancelFile>(&raw) else {
        return SubagentCancelRead::Cancelled;
    };
    if cancel.version != 1 || cancel.run_id != run_id {
        return SubagentCancelRead::Cancelled;
    }
    match cancel.created_at {
        Some(got) if got != expected_created_at => SubagentCancelRead::Stale,
        _ => SubagentCancelRead::Cancelled,
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SubagentDecisionRead {
    Missing,
    Stale,
    Invalid(String),
    Admitted,
    Rejected(String),
}

pub fn read_subagent_decision_file(
    events_dir: &Path,
    parent_tid: &str,
    run_id: &str,
    expected_created_at: Option<u64>,
) -> SubagentDecisionRead {
    let Some(name) = subagent_decision_file_name(parent_tid, run_id) else {
        return SubagentDecisionRead::Missing;
    };
    let raw = match read_bounded_file(&events_dir.join(name), MAX_SUBAGENT_FILE_BYTES) {
        BoundedRead::Missing => return SubagentDecisionRead::Missing,
        BoundedRead::Invalid(e) => return SubagentDecisionRead::Invalid(e),
        BoundedRead::Ok(s) => s,
    };
    let Ok(dec) = serde_json::from_str::<SubagentDecisionFile>(&raw) else {
        return SubagentDecisionRead::Invalid("subagent decision is malformed".to_string());
    };
    if dec.version != 1 || dec.run_id != run_id {
        return SubagentDecisionRead::Invalid("subagent decision is malformed".to_string());
    }
    if let (Some(exp), Some(got)) = (expected_created_at, dec.created_at)
        && got != exp
    {
        return SubagentDecisionRead::Stale;
    }
    if dec.admitted {
        SubagentDecisionRead::Admitted
    } else {
        let reason = dec
            .error
            .filter(|e| !e.trim().is_empty())
            .unwrap_or_else(|| "host rejected the subagent".to_string());
        SubagentDecisionRead::Rejected(reason)
    }
}

/// Exclusively publishes `body` to `dir.join(name)` without overwriting an
/// existing file. Uses a synced temp file + `hard_link` so readers never observe
/// partial JSON and concurrent writers cannot overwrite each other.
fn atomic_publish_new_json_0600(dir: &Path, name: &str, body: &str) -> Result<bool, String> {
    use std::io::Write as _;

    fs::create_dir_all(dir).map_err(|e| format!("failed to create subagent dir: {e}"))?;
    let target = dir.join(name);
    let mut temp_os = target.as_os_str().to_os_string();
    temp_os.push(format!(
        ".{}.{}.tmp",
        std::process::id(),
        uuid::Uuid::new_v4()
    ));
    let temp = std::path::PathBuf::from(temp_os);

    let mut opts = OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        opts.mode(0o600);
    }
    let mut file = opts
        .open(&temp)
        .map_err(|e| format!("failed to create temp file: {e}"))?;
    if let Err(e) = file
        .write_all(body.as_bytes())
        .and_then(|()| file.sync_all())
    {
        drop(file);
        let _ = fs::remove_file(&temp);
        return Err(format!("failed to write temp file: {e}"));
    }
    drop(file);

    let published = match fs::hard_link(&temp, &target) {
        Ok(()) => {
            let _ = fs::remove_file(&temp);
            let _ = crate::fsync::sync_parent_dir(&target);
            true
        }
        Err(e) if e.kind() == ErrorKind::AlreadyExists => {
            let _ = fs::remove_file(&temp);
            false
        }
        Err(_) => {
            let _ = fs::remove_file(&temp);
            let mut create_opts = OpenOptions::new();
            create_opts.write(true).create_new(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt as _;
                create_opts.mode(0o600);
            }
            match create_opts.open(&target) {
                Ok(mut f) => {
                    if let Err(e) = f.write_all(body.as_bytes()).and_then(|()| f.sync_all()) {
                        drop(f);
                        let _ = fs::remove_file(&target);
                        return Err(format!("failed to write decision file: {e}"));
                    }
                    let _ = crate::fsync::sync_parent_dir(&target);
                    true
                }
                Err(e) if e.kind() == ErrorKind::AlreadyExists => false,
                Err(e) => return Err(format!("failed to publish decision file: {e}")),
            }
        }
    };
    Ok(published)
}

#[cfg(unix)]
struct SubagentCommitLock {
    _file: fs::File,
}

#[cfg(unix)]
impl SubagentCommitLock {
    fn acquire(events_dir: &Path, lock_name: &str) -> Result<Self, String> {
        use std::os::fd::AsRawFd as _;
        use std::os::unix::fs::OpenOptionsExt as _;

        fs::create_dir_all(events_dir)
            .map_err(|e| format!("failed to create subagent dir: {e}"))?;
        let path = events_dir.join(lock_name);
        let mut opts = OpenOptions::new();
        opts.read(true)
            .write(true)
            .create(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC);
        let file = opts
            .open(&path)
            .map_err(|e| format!("failed to open subagent commit lock: {e}"))?;
        loop {
            // SAFETY: `file` is a valid open file descriptor for the duration of `flock`.
            let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX) };
            if rc == 0 {
                return Ok(Self { _file: file });
            }
            let err = std::io::Error::last_os_error();
            if err.kind() == ErrorKind::Interrupted {
                continue;
            }
            return Err(format!("failed to acquire subagent commit lock: {err}"));
        }
    }
}

#[cfg(not(unix))]
struct SubagentCommitLock;

#[cfg(not(unix))]
impl SubagentCommitLock {
    fn acquire(_events_dir: &Path, _lock_name: &str) -> Result<Self, String> {
        Ok(Self)
    }
}

pub fn commit_subagent_admission(
    events_dir: &Path,
    parent_tid: &str,
    run_id: &str,
    created_at: u64,
    proposal: Result<(), String>,
) -> Result<(), String> {
    let _commit_lock = match subagent_commit_lock_name(parent_tid, run_id) {
        Some(lock_name) => Some(SubagentCommitLock::acquire(events_dir, &lock_name)?),
        None => None,
    };

    match read_subagent_decision_file(events_dir, parent_tid, run_id, Some(created_at)) {
        SubagentDecisionRead::Admitted => {
            write_subagent_marker(
                events_dir,
                subagent_live_file_name(parent_tid, run_id).as_deref(),
            );
            return Ok(());
        }
        SubagentDecisionRead::Rejected(e) | SubagentDecisionRead::Invalid(e) => return Err(e),
        SubagentDecisionRead::Stale => {
            remove_subagent_marker(
                events_dir,
                subagent_decision_file_name(parent_tid, run_id).as_deref(),
            );
        }
        SubagentDecisionRead::Missing => {}
    }

    let cancel_state = read_subagent_cancel_marker(events_dir, parent_tid, run_id, created_at);
    if cancel_state == SubagentCancelRead::Stale {
        remove_subagent_marker(
            events_dir,
            subagent_cancel_file_name(parent_tid, run_id).as_deref(),
        );
    }

    let final_err = match proposal {
        Ok(()) if cancel_state == SubagentCancelRead::Cancelled => {
            Some("subagent cancelled before admission".to_string())
        }
        Ok(()) => None,
        Err(e) => Some(e),
    };

    if let Some(name) = subagent_decision_file_name(parent_tid, run_id) {
        let payload = json!({
            "version": 1,
            "runId": run_id,
            "admitted": final_err.is_none(),
            "error": final_err,
            "createdAt": created_at,
        });
        let published = atomic_publish_new_json_0600(events_dir, &name, &payload.to_string())?;
        if !published {
            match read_subagent_decision_file(events_dir, parent_tid, run_id, Some(created_at)) {
                SubagentDecisionRead::Admitted => {
                    write_subagent_marker(
                        events_dir,
                        subagent_live_file_name(parent_tid, run_id).as_deref(),
                    );
                    return Ok(());
                }
                SubagentDecisionRead::Rejected(e) | SubagentDecisionRead::Invalid(e) => {
                    return Err(e);
                }
                SubagentDecisionRead::Missing | SubagentDecisionRead::Stale => {}
            }
        }
    }

    match final_err {
        None => {
            write_subagent_marker(
                events_dir,
                subagent_live_file_name(parent_tid, run_id).as_deref(),
            );
            Ok(())
        }
        Some(e) => Err(e),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Barrier};

    #[cfg(unix)]
    #[test]
    fn read_bounded_file_rejects_symlinks_directories_and_oversized() {
        let dir = std::env::temp_dir().join(format!("selt-wire-read-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&dir).unwrap();

        let real = dir.join("real.json");
        fs::write(&real, "hello").unwrap();
        assert_eq!(
            read_bounded_file(&real, 10),
            BoundedRead::Ok("hello".into())
        );
        assert!(matches!(
            read_bounded_file(&real, 4),
            BoundedRead::Invalid(_)
        ));
        assert_eq!(
            read_bounded_file(&dir.join("missing.json"), 10),
            BoundedRead::Missing
        );
        assert!(matches!(
            read_bounded_file(&dir, 10),
            BoundedRead::Invalid(_)
        ));

        let link = dir.join("link.json");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        assert!(
            matches!(read_bounded_file(&link, 10), BoundedRead::Invalid(_)),
            "symlink must be rejected by O_NOFOLLOW"
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn commit_subagent_admission_concurrent_callers_agree_without_overwrite() {
        let dir = std::env::temp_dir().join(format!("selt-wire-race-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&dir).unwrap();

        for i in 0..20u64 {
            let run_id = format!("bg-{i}");
            let barrier = Arc::new(Barrier::new(2));
            let dir_a = dir.clone();
            let dir_b = dir.clone();
            let b_a = Arc::clone(&barrier);
            let b_b = Arc::clone(&barrier);
            let r_a = run_id.clone();
            let r_b = run_id.clone();

            let t1 = std::thread::spawn(move || {
                b_a.wait();
                commit_subagent_admission(&dir_a, "term-1", &r_a, 1234, Ok(()))
            });
            let t2 = std::thread::spawn(move || {
                b_b.wait();
                commit_subagent_admission(
                    &dir_b,
                    "term-1",
                    &r_b,
                    1234,
                    Err("denied by host".into()),
                )
            });

            let res1 = t1.join().unwrap();
            let res2 = t2.join().unwrap();
            assert_eq!(
                res1, res2,
                "both racing callers must observe the single winning decision"
            );
            let disk = read_subagent_decision_file(&dir, "term-1", &run_id, Some(1234));
            match res1 {
                Ok(()) => assert_eq!(disk, SubagentDecisionRead::Admitted),
                Err(e) => assert_eq!(disk, SubagentDecisionRead::Rejected(e)),
            }
        }

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn commit_subagent_admission_serializes_stale_decision_unlink_and_publish() {
        let dir =
            std::env::temp_dir().join(format!("selt-wire-stale-race-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&dir).unwrap();

        for i in 0..30u64 {
            let run_id = format!("bg-{i}");
            let decision_name = subagent_decision_file_name("term-1", &run_id).unwrap();
            let stale_payload = json!({
                "version": 1,
                "runId": run_id,
                "admitted": true,
                "error": null,
                "createdAt": 1000,
            });
            fs::write(dir.join(&decision_name), stale_payload.to_string()).unwrap();

            let barrier = Arc::new(Barrier::new(2));
            let dir_a = dir.clone();
            let dir_b = dir.clone();
            let b_a = Arc::clone(&barrier);
            let b_b = Arc::clone(&barrier);
            let r_a = run_id.clone();
            let r_b = run_id.clone();

            let t1 = std::thread::spawn(move || {
                b_a.wait();
                commit_subagent_admission(&dir_a, "term-1", &r_a, 2000, Ok(()))
            });
            let t2 = std::thread::spawn(move || {
                b_b.wait();
                commit_subagent_admission(
                    &dir_b,
                    "term-1",
                    &r_b,
                    2000,
                    Err("denied by host".into()),
                )
            });

            let res1 = t1.join().unwrap();
            let res2 = t2.join().unwrap();
            assert_eq!(
                res1, res2,
                "racing stale-decision commits must serialize and agree on one winner"
            );
            let disk = read_subagent_decision_file(&dir, "term-1", &run_id, Some(2000));
            match res1 {
                Ok(()) => assert_eq!(disk, SubagentDecisionRead::Admitted),
                Err(e) => assert_eq!(disk, SubagentDecisionRead::Rejected(e)),
            }
        }

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn commit_subagent_admission_propagates_io_errors() {
        let dir = std::env::temp_dir().join(format!("selt-wire-err-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&dir).unwrap();

        // A regular file as events_dir must fail cleanly instead of swallowing errors into Ok(()).
        let not_a_dir = dir.join("file-not-dir");
        fs::write(&not_a_dir, b"x").unwrap();
        let err = commit_subagent_admission(&not_a_dir, "term-1", "bg-1", 1234, Ok(()))
            .expect_err("non-directory events_dir must propagate Err");
        assert!(!err.is_empty());

        // Read-only events_dir (when non-root on Unix) must fail publish rather than return Ok(()).
        #[cfg(unix)]
        if unsafe { libc::geteuid() } != 0 {
            use std::os::unix::fs::PermissionsExt as _;

            let ro_dir = dir.join("readonly-events");
            fs::create_dir_all(&ro_dir).unwrap();
            // Pre-create commit lock so lock acquisition succeeds if read-only dir blocks decision publish.
            let lock_name = subagent_commit_lock_name("term-1", "bg-2").unwrap();
            fs::write(ro_dir.join(&lock_name), b"").unwrap();
            fs::set_permissions(&ro_dir, fs::Permissions::from_mode(0o500)).unwrap();

            let err = commit_subagent_admission(&ro_dir, "term-1", "bg-2", 1234, Ok(()))
                .expect_err("read-only events_dir must propagate publish Err");
            assert!(!err.is_empty());

            let _ = fs::set_permissions(&ro_dir, fs::Permissions::from_mode(0o700));
        }

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn stale_cancel_and_stale_rejection_do_not_poison_new_subagent_run() {
        let dir =
            std::env::temp_dir().join(format!("selt-wire-stale-cancel-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&dir).unwrap();

        // Previous bg-1 (created_at=1000) left both a cancel marker and a rejected decision.
        assert!(write_subagent_cancel_marker(&dir, "term-1", "bg-1", 1000));
        assert_eq!(
            commit_subagent_admission(&dir, "term-1", "bg-1", 1000, Ok(())),
            Err("subagent cancelled before admission".to_string())
        );

        // Stale rejection for created_at=1000 must read as Stale for a fresh bg-1 (created_at=2000).
        assert_eq!(
            read_subagent_decision_file(&dir, "term-1", "bg-1", Some(2000)),
            SubagentDecisionRead::Stale
        );
        assert_eq!(
            read_subagent_cancel_marker(&dir, "term-1", "bg-1", 2000),
            SubagentCancelRead::Stale
        );

        // Fresh bg-1 (created_at=2000) clears both stale artifacts and admits cleanly.
        assert_eq!(
            commit_subagent_admission(&dir, "term-1", "bg-1", 2000, Ok(())),
            Ok(())
        );
        assert_eq!(
            read_subagent_decision_file(&dir, "term-1", "bg-1", Some(2000)),
            SubagentDecisionRead::Admitted
        );
        assert!(
            !subagent_marker_exists(&dir, subagent_cancel_file_name("term-1", "bg-1").as_deref()),
            "stale cancel marker should be cleaned up on fresh admission"
        );

        // Legacy empty .cancel marker still fails closed when no created_at tag is present.
        assert!(write_subagent_marker(
            &dir,
            subagent_cancel_file_name("term-1", "bg-2").as_deref()
        ));
        assert_eq!(
            commit_subagent_admission(&dir, "term-1", "bg-2", 3000, Ok(())),
            Err("subagent cancelled before admission".to_string())
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn clear_terminal_events_artifacts_removes_only_matching_terminal_files() {
        let dir = std::env::temp_dir().join(format!(
            "selt-wire-clear-term-{}",
            uuid::Uuid::new_v4().simple()
        ));
        fs::create_dir_all(&dir).unwrap();

        let term1_files = [
            "subagent-term-1-bg-7.outbox.json",
            "subagent-term-1-bg-7.inbox.json",
            "subagent-term-1-bg-7.result.json",
            "subagent-term-1-bg-7.task.json",
            "subagent-term-1-bg-7.decision.json",
            "subagent-term-1-bg-7.live",
            "subagent-term-1-bg-7.cancel",
            "subagent-term-1-bg-7.settling",
            "subagent-term-1-bg-7.commit.lock",
            "subagent-term-1.claims.json",
            "subagent-approval-req-term-1-bg-7-req1.json",
            "subagent-approval-resp-term-1-bg-7-req1.json",
            "term-1-bg-7.jsonl",
            "mailbox-term-1.txt",
            "mine-term-1.json",
            "preflight-gate-term-1.json",
            "preflight-request-term-1-pf-1.json",
            "preflight-response-term-1-pf-1.json",
        ];
        for f in term1_files {
            fs::write(dir.join(f), "{}").unwrap();
        }
        let inbox1 = crate::session_inbox::session_inbox_dir(&dir, "term-1").unwrap();
        fs::create_dir_all(&inbox1).unwrap();
        fs::write(inbox1.join("msg-1.json"), "{}").unwrap();

        // Sibling terminal `term-10` shares the `term-1` string prefix and must remain untouched.
        let keep_files = [
            "subagent-term-10-bg-7.outbox.json",
            "subagent-term-10.claims.json",
            "term-10-bg-7.jsonl",
            "mailbox-term-10.txt",
            "unrelated.json",
        ];
        for f in keep_files {
            fs::write(dir.join(f), "{}").unwrap();
        }
        let inbox10 = crate::session_inbox::session_inbox_dir(&dir, "term-10").unwrap();
        fs::create_dir_all(&inbox10).unwrap();
        fs::write(inbox10.join("msg-1.json"), "{}").unwrap();

        clear_terminal_events_artifacts(&dir, "term-1");

        for f in term1_files {
            assert!(!dir.join(f).exists(), "expected {f} to be removed");
        }
        assert!(!inbox1.exists(), "expected inbox-term-1 to be removed");
        for f in keep_files {
            assert!(dir.join(f).exists(), "expected {f} to be preserved");
        }
        assert!(inbox10.exists(), "expected inbox-term-10 to be preserved");

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn archive_subagent_result_is_single_winner_and_trace_rolls_past_cap() {
        let dir = std::env::temp_dir().join(format!(
            "selt-archive-trace-{}",
            uuid::Uuid::new_v4().simple()
        ));
        fs::create_dir_all(&dir).unwrap();

        let res = SubagentResultFile {
            version: SUBAGENT_RESULT_VERSION,
            run_id: "bg-1".into(),
            outcome: SubagentOutcome::Settled,
            result: "final answer".into(),
            error: None,
            flags: Vec::new(),
            touched: vec!["src/main.rs".into()],
            settled_at: 42,
            usage: None,
        };
        write_subagent_result_file(&dir, "term-1", &res).unwrap();
        assert!(archive_subagent_result_file(&dir, "term-1", "bg-1"));
        assert!(!archive_subagent_result_file(&dir, "term-1", "bg-1"));
        assert!(
            read_subagent_result_file(&dir, "term-1", "bg-1")
                .unwrap()
                .is_none()
        );
        let settled = read_subagent_settled_file(&dir, "term-1", "bg-1")
            .unwrap()
            .expect("archived settled.json should be readable");
        assert_eq!(settled.result, "final answer");

        // Rolling compaction keeps newest trace events beyond MAX_SUBAGENT_TRACE_FILE_BYTES.
        let chunk = "x".repeat(3_500);
        for i in 0..90 {
            append_subagent_trace_event(
                &dir,
                "term-1",
                "bg-1",
                "tool_output",
                Some("bash"),
                &format!("entry-{i}-{chunk}"),
                Some(true),
            );
        }
        let trace_path = dir.join(subagent_trace_file_name("term-1", "bg-1").unwrap());
        let trace_meta = fs::metadata(&trace_path).unwrap();
        assert!(trace_meta.len() <= MAX_SUBAGENT_TRACE_FILE_BYTES as u64);
        let trace_raw = fs::read_to_string(&trace_path).unwrap();
        assert!(trace_raw.contains("entry-89-"));
        assert!(!trace_raw.contains("entry-0-"));

        #[cfg(unix)]
        {
            let target = dir.join("real.txt");
            fs::write(&target, "hi").unwrap();
            let link_name = subagent_live_file_name("term-1", "bg-9").unwrap();
            std::os::unix::fs::symlink(&target, dir.join(&link_name)).unwrap();
            assert!(!subagent_marker_exists(&dir, Some(&link_name)));
        }

        let _ = fs::remove_dir_all(&dir);
    }
}
