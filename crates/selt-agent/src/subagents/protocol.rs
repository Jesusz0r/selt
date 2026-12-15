//! Child approval requests and parent<->child inbox/outbox JSON queues
//! (`v0.1.80:agent-core/subagents/approval.ts`).

use std::fs;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use selt_shared::subagent_wire::{
    BoundedRead, MAX_SUBAGENT_FILE_BYTES, MAX_SUBAGENT_INBOX_MSGS, MAX_SUBAGENT_MESSAGE_CHARS,
    MAX_SUBAGENT_QUEUE_FILE_BYTES, atomic_write_json_0600, is_valid_run_id, is_valid_terminal_id,
    read_bounded_file, subagent_inbox_file_name, subagent_outbox_file_name,
};
use serde::{Deserialize, Serialize};
use serde_json::json;

pub const SUBAGENT_APPROVAL_TIMEOUT_MS: u64 = 120_000;

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SubagentApprovalKind {
    Bash,
    Protected,
    Action,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SubagentApprovalRequest {
    pub version: u32,
    pub run_id: String,
    pub kind: SubagentApprovalKind,
    pub text: String,
    pub created_at: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SubagentInboxMessage {
    pub seq: u64,
    pub text: String,
    #[serde(default)]
    pub at: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SubagentQueueFile {
    pub version: u32,
    pub run_id: String,
    pub next_seq: u64,
    pub messages: Vec<SubagentInboxMessage>,
}

fn is_valid_req_id(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 64
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

pub fn subagent_approval_request_name(
    parent_tid: &str,
    run_id: &str,
    req_id: &str,
) -> Option<String> {
    if !is_valid_terminal_id(parent_tid) || !is_valid_run_id(run_id) || !is_valid_req_id(req_id) {
        return None;
    }
    Some(format!(
        "subagent-{parent_tid}-{run_id}.approval-{req_id}.json"
    ))
}

pub fn parse_subagent_approval_name(tid: &str, name: &str) -> Option<(String, String)> {
    let prefix = format!("subagent-{tid}-");
    let rest = name.strip_prefix(&prefix)?;
    let (run_id, tail) = rest.split_once(".approval-")?;
    let req_id = tail.strip_suffix(".json")?;
    if is_valid_run_id(run_id) && is_valid_req_id(req_id) {
        Some((run_id.to_string(), req_id.to_string()))
    } else {
        None
    }
}

pub fn clear_subagent_approval_files(events_dir: &Path, tid: &str) -> usize {
    if !is_valid_terminal_id(tid) {
        return 0;
    }
    let Ok(entries) = fs::read_dir(events_dir) else {
        return 0;
    };
    let mut removed = 0usize;
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if parse_subagent_approval_name(tid, &name).is_some()
            && fs::remove_file(entry.path()).is_ok()
        {
            removed += 1;
        }
    }
    removed
}

pub fn write_subagent_approval_request(
    events_dir: &Path,
    parent_tid: &str,
    run_id: &str,
    req_id: &str,
    kind: SubagentApprovalKind,
    text: &str,
) -> Result<String, String> {
    let name = subagent_approval_request_name(parent_tid, run_id, req_id)
        .ok_or_else(|| "bad subagent approval identity".to_string())?;
    if text.trim().is_empty() {
        return Err("empty approval text".to_string());
    }
    let truncated: String = text.chars().take(1000).collect();
    let payload = SubagentApprovalRequest {
        version: 1,
        run_id: run_id.to_string(),
        kind,
        text: truncated,
        created_at: now_ms(),
    };
    let body = serde_json::to_string(&payload).map_err(|e| e.to_string())?;
    atomic_write_json_0600(events_dir, &name, &body)?;
    Ok(name)
}

pub fn read_subagent_approval_request(path: &Path) -> Result<SubagentApprovalRequest, String> {
    let raw = match read_bounded_file(path, 8192) {
        BoundedRead::Ok(s) => s,
        BoundedRead::Missing => return Err("unreadable".to_string()),
        BoundedRead::Invalid(e) => return Err(e),
    };
    let req: SubagentApprovalRequest = serde_json::from_str(&raw).map_err(|_| "not JSON")?;
    if req.version != 1 || !is_valid_run_id(&req.run_id) || req.text.trim().is_empty() {
        return Err("malformed approval request".to_string());
    }
    Ok(req)
}

pub fn write_subagent_ack_file(
    events_dir: &Path,
    waiter_tid: &str,
    req_id: &str,
    ok: bool,
) -> Result<(), String> {
    if !is_valid_terminal_id(waiter_tid) || !is_valid_req_id(req_id) {
        return Err("bad ack identity".to_string());
    }
    let name = format!("ack-{waiter_tid}-{req_id}.json");
    atomic_write_json_0600(events_dir, &name, &json!({ "ok": ok }).to_string())
}

pub fn wait_for_subagent_ack(
    events_dir: &Path,
    waiter_tid: &str,
    req_id: &str,
    timeout_ms: u64,
    cancel: &AtomicBool,
) -> bool {
    if !is_valid_terminal_id(waiter_tid) || !is_valid_req_id(req_id) {
        return false;
    }
    let ack_path = events_dir.join(format!("ack-{waiter_tid}-{req_id}.json"));
    let deadline = Instant::now() + Duration::from_millis(timeout_ms);
    while Instant::now() < deadline {
        if cancel.load(Ordering::Relaxed) {
            return false;
        }
        if let BoundedRead::Ok(raw) = read_bounded_file(&ack_path, MAX_SUBAGENT_FILE_BYTES) {
            let _ = fs::remove_file(&ack_path);
            let ok = serde_json::from_str::<serde_json::Value>(&raw)
                .ok()
                .and_then(|v| v.get("ok").and_then(serde_json::Value::as_bool))
                .unwrap_or(false);
            return ok;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    false
}

fn read_queue(
    events_dir: &Path,
    name: Option<&str>,
    run_id: &str,
    kind: &str,
) -> Result<Option<SubagentQueueFile>, String> {
    let Some(name) = name else {
        return Ok(None);
    };
    let raw = match read_bounded_file(&events_dir.join(name), MAX_SUBAGENT_QUEUE_FILE_BYTES) {
        BoundedRead::Missing => return Ok(None),
        BoundedRead::Invalid(e) => return Err(format!("{kind} error: {e}")),
        BoundedRead::Ok(s) => s,
    };
    let q: SubagentQueueFile =
        serde_json::from_str(&raw).map_err(|_| format!("{kind} is not JSON"))?;
    if q.version != 1 || q.run_id != run_id || q.messages.len() > MAX_SUBAGENT_INBOX_MSGS {
        return Err(format!("{kind} is malformed"));
    }
    Ok(Some(q))
}

fn append_queue(
    events_dir: &Path,
    name: Option<&str>,
    run_id: &str,
    text: &str,
    kind: &str,
) -> Result<u64, String> {
    let Some(name) = name else {
        return Err(format!("bad subagent {kind} identity"));
    };
    let clean = text.trim();
    if clean.is_empty() {
        return Err("empty message".to_string());
    }
    if clean.chars().count() > MAX_SUBAGENT_MESSAGE_CHARS {
        return Err(format!(
            "message exceeds {MAX_SUBAGENT_MESSAGE_CHARS} chars"
        ));
    }
    let existing = read_queue(events_dir, Some(name), run_id, kind)?;
    let (mut messages, seq) = match existing {
        Some(q) => {
            if q.messages.len() >= MAX_SUBAGENT_INBOX_MSGS {
                return Err(format!(
                    "{kind} is full ({MAX_SUBAGENT_INBOX_MSGS} messages)"
                ));
            }
            let max_s = q.messages.iter().map(|m| m.seq).max().unwrap_or(0);
            let next = q.next_seq.max(max_s + 1);
            (q.messages, next)
        }
        None => (Vec::new(), 1),
    };
    messages.push(SubagentInboxMessage {
        seq,
        text: clean.to_string(),
        at: now_ms(),
    });
    let file = SubagentQueueFile {
        version: 1,
        run_id: run_id.to_string(),
        next_seq: seq + 1,
        messages,
    };
    let body = serde_json::to_string(&file).map_err(|e| e.to_string())?;
    atomic_write_json_0600(events_dir, name, &body)?;
    Ok(seq)
}

pub fn append_subagent_inbox_message(
    events_dir: &Path,
    parent_tid: &str,
    run_id: &str,
    text: &str,
) -> Result<u64, String> {
    let name = subagent_inbox_file_name(parent_tid, run_id);
    append_queue(events_dir, name.as_deref(), run_id, text, "inbox")
}

pub fn read_subagent_inbox(
    events_dir: &Path,
    parent_tid: &str,
    run_id: &str,
) -> Result<Option<SubagentQueueFile>, String> {
    let name = subagent_inbox_file_name(parent_tid, run_id);
    read_queue(events_dir, name.as_deref(), run_id, "inbox")
}

pub fn rewind_subagent_inbox_message(
    events_dir: &Path,
    parent_tid: &str,
    run_id: &str,
    seq: u64,
) -> bool {
    let Some(name) = subagent_inbox_file_name(parent_tid, run_id) else {
        return false;
    };
    let Ok(Some(mut q)) = read_queue(events_dir, Some(&name), run_id, "inbox") else {
        return false;
    };
    if q.messages.last().map(|m| m.seq) != Some(seq) {
        return false;
    }
    q.messages.pop();
    let Ok(body) = serde_json::to_string(&q) else {
        return false;
    };
    atomic_write_json_0600(events_dir, &name, &body).is_ok()
}

pub fn append_subagent_outbox_message(
    events_dir: &Path,
    parent_tid: &str,
    run_id: &str,
    text: &str,
) -> Result<u64, String> {
    let name = subagent_outbox_file_name(parent_tid, run_id);
    append_queue(events_dir, name.as_deref(), run_id, text, "outbox")
}

pub fn read_subagent_outbox(
    events_dir: &Path,
    parent_tid: &str,
    run_id: &str,
) -> Result<Option<SubagentQueueFile>, String> {
    let name = subagent_outbox_file_name(parent_tid, run_id);
    read_queue(events_dir, name.as_deref(), run_id, "outbox")
}

pub fn take_subagent_outbox_lines(
    events_dir: &Path,
    parent_tid: &str,
    seen: &mut std::collections::BTreeMap<String, u64>,
) -> Vec<String> {
    if !is_valid_terminal_id(parent_tid) {
        return Vec::new();
    }
    let Ok(entries) = fs::read_dir(events_dir) else {
        return Vec::new();
    };
    let prefix = format!("subagent-{parent_tid}-");
    let mut run_ids: Vec<(u64, String)> = entries
        .flatten()
        .filter_map(|e| {
            let name = e.file_name().to_string_lossy().into_owned();
            let rest = name.strip_prefix(&prefix)?;
            let run_id = rest.strip_suffix(".outbox.json")?;
            let num: u64 = run_id.strip_prefix("bg-")?.parse().ok()?;
            Some((num, run_id.to_string()))
        })
        .collect();
    run_ids.sort_by_key(|(n, _)| *n);

    let mut lines = Vec::new();
    for (_, run_id) in run_ids {
        let Ok(Some(q)) = read_subagent_outbox(events_dir, parent_tid, &run_id) else {
            continue;
        };
        let last_seen = seen.get(&run_id).copied().unwrap_or(0);
        for msg in q.messages {
            if msg.seq <= last_seen {
                continue;
            }
            seen.insert(run_id.clone(), msg.seq);
            lines.push(format!("[{run_id}] {}", msg.text));
        }
    }
    lines
}
