//! Shared wire contracts, file handoffs, validation, claims, and output scanning
//! for background subagents (`v0.1.80:agent-core/subagents.ts`).

use std::fs::{self, OpenOptions};
use std::io::{ErrorKind, Read as _};
use std::path::Path;

use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::durable_write::durable_atomic_write;

pub const MAX_SUBAGENT_RUNS: usize = 4;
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
pub fn subagent_claims_file_name(tid: &str) -> Option<String> {
    is_valid_terminal_id(tid).then(|| format!("subagent-{tid}.claims.json"))
}

pub fn truncate_utf8(s: &str, max_bytes: usize) -> String {
    if s.len() <= max_bytes {
        return s.to_string();
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    s[..end].to_string()
}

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
    a == b
        || a.strip_prefix(b).is_some_and(|r| r.starts_with('/'))
        || b.strip_prefix(a).is_some_and(|r| r.starts_with('/'))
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
    let bytes = raw.as_bytes();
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
        let _ = bytes;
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

pub fn read_bounded_file(path: &Path, max_bytes: usize) -> BoundedRead {
    let meta = match fs::metadata(path) {
        Ok(m) => m,
        Err(e) if e.kind() == ErrorKind::NotFound => return BoundedRead::Missing,
        Err(_) => return BoundedRead::Invalid("file is unreadable".to_string()),
    };
    if !meta.is_file() {
        return BoundedRead::Invalid("not a regular file".to_string());
    }
    let Ok(f) = fs::File::open(path) else {
        return BoundedRead::Invalid("file is unreadable".to_string());
    };
    let mut buf = Vec::new();
    if f.take((max_bytes + 1) as u64)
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

pub fn read_subagent_result_file(
    events_dir: &Path,
    parent_tid: &str,
    run_id: &str,
) -> Result<Option<SubagentResultFile>, String> {
    let Some(name) = subagent_result_file_name(parent_tid, run_id) else {
        return Ok(None);
    };
    let raw = match read_bounded_file(&events_dir.join(name), MAX_SUBAGENT_FILE_BYTES) {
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
    name.is_some_and(|n| events_dir.join(n).exists())
}

pub fn remove_subagent_marker(events_dir: &Path, name: Option<&str>) {
    if let Some(n) = name {
        let _ = fs::remove_file(events_dir.join(n));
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
        && dec.admitted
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

pub fn commit_subagent_admission(
    events_dir: &Path,
    parent_tid: &str,
    run_id: &str,
    created_at: u64,
    proposal: Result<(), String>,
) -> Result<(), String> {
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

    let final_err = match proposal {
        Ok(())
            if subagent_marker_exists(
                events_dir,
                subagent_cancel_file_name(parent_tid, run_id).as_deref(),
            ) =>
        {
            Some("subagent cancelled before admission".to_string())
        }
        Ok(()) => None,
        Err(e) => Some(e),
    };

    if let Some(name) = subagent_decision_file_name(parent_tid, run_id)
        && !events_dir.join(&name).exists()
    {
        let payload = json!({
            "version": 1,
            "runId": run_id,
            "admitted": final_err.is_none(),
            "error": final_err,
            "createdAt": created_at,
        });
        let _ = atomic_write_json_0600(events_dir, &name, &payload.to_string());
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
