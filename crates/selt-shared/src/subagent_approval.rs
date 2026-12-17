//! File-based child-to-parent permission approval relay for background subagents.
//!
//! Child subagent processes cannot read from the parent TUI's stdin; instead they
//! atomically write `subagent-approval-req-<parent>-<run_id>-<req_id>.json` in
//! `SELT_EVENTS_DIR` and poll for `subagent-approval-resp-<parent>-<run_id>-<req_id>.json`.

use std::fs;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use crate::durable_write::durable_atomic_write;
use crate::now_ms;
use crate::subagent_wire::{BoundedRead, is_valid_run_id, is_valid_terminal_id, read_bounded_file};

pub const APPROVAL_REQ_PREFIX: &str = "subagent-approval-req-";
pub const APPROVAL_RESP_PREFIX: &str = "subagent-approval-resp-";
const MAX_APPROVAL_FILE_BYTES: usize = 32 * 1024;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SubagentApprovalRequest {
    pub request_id: String,
    pub parent_terminal_id: String,
    pub run_id: String,
    pub command: String,
    pub reason: String,
    pub created_at: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SubagentApprovalResponse {
    pub request_id: String,
    pub approved: bool,
    pub decided_at: u64,
}

fn is_valid_req_id(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 64
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

pub fn approval_req_file_name(parent_tid: &str, run_id: &str, req_id: &str) -> Option<String> {
    if !is_valid_terminal_id(parent_tid) || !is_valid_run_id(run_id) || !is_valid_req_id(req_id) {
        return None;
    }
    Some(format!(
        "{APPROVAL_REQ_PREFIX}{parent_tid}-{run_id}-{req_id}.json"
    ))
}

pub fn approval_resp_file_name(parent_tid: &str, run_id: &str, req_id: &str) -> Option<String> {
    if !is_valid_terminal_id(parent_tid) || !is_valid_run_id(run_id) || !is_valid_req_id(req_id) {
        return None;
    }
    Some(format!(
        "{APPROVAL_RESP_PREFIX}{parent_tid}-{run_id}-{req_id}.json"
    ))
}

pub fn write_approval_request(
    events_dir: &Path,
    req: &SubagentApprovalRequest,
) -> Result<String, String> {
    let name = approval_req_file_name(&req.parent_terminal_id, &req.run_id, &req.request_id)
        .ok_or_else(|| "invalid approval request identity".to_string())?;
    let bytes = serde_json::to_vec(req).map_err(|e| e.to_string())?;
    durable_atomic_write(&events_dir.join(&name), &bytes).map_err(|e| e.to_string())?;
    Ok(name)
}

pub fn write_approval_response(
    events_dir: &Path,
    parent_tid: &str,
    run_id: &str,
    req_id: &str,
    approved: bool,
) -> Result<(), String> {
    let name = approval_resp_file_name(parent_tid, run_id, req_id)
        .ok_or_else(|| "invalid approval response identity".to_string())?;
    let resp = SubagentApprovalResponse {
        request_id: req_id.to_string(),
        approved,
        decided_at: now_ms(),
    };
    let bytes = serde_json::to_vec(&resp).map_err(|e| e.to_string())?;
    durable_atomic_write(&events_dir.join(&name), &bytes).map_err(|e| e.to_string())?;
    if let Some(req_name) = approval_req_file_name(parent_tid, run_id, req_id) {
        let _ = fs::remove_file(events_dir.join(req_name));
    }
    Ok(())
}

pub fn list_pending_approvals(
    events_dir: &Path,
    parent_tid: Option<&str>,
) -> Vec<SubagentApprovalRequest> {
    let Ok(entries) = fs::read_dir(events_dir) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for entry in entries.flatten() {
        let fname = entry.file_name().to_string_lossy().into_owned();
        if !fname.starts_with(APPROVAL_REQ_PREFIX) || !fname.ends_with(".json") {
            continue;
        }
        let BoundedRead::Ok(raw) = read_bounded_file(&entry.path(), MAX_APPROVAL_FILE_BYTES) else {
            continue;
        };
        let Ok(req) = serde_json::from_str::<SubagentApprovalRequest>(&raw) else {
            continue;
        };
        if let Some(tid) = parent_tid
            && req.parent_terminal_id != tid
        {
            continue;
        }
        out.push(req);
    }
    out.sort_by_key(|r| r.created_at);
    out
}

pub fn poll_approval_response(
    events_dir: &Path,
    parent_tid: &str,
    run_id: &str,
    req_id: &str,
    timeout: Duration,
    cancel: &AtomicBool,
) -> Option<bool> {
    let resp_name = approval_resp_file_name(parent_tid, run_id, req_id)?;
    let resp_path = events_dir.join(&resp_name);
    let req_path = approval_req_file_name(parent_tid, run_id, req_id).map(|n| events_dir.join(n));
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if cancel.load(Ordering::Relaxed) {
            if let Some(p) = &req_path {
                let _ = fs::remove_file(p);
            }
            return Some(false);
        }
        if let BoundedRead::Ok(raw) = read_bounded_file(&resp_path, MAX_APPROVAL_FILE_BYTES)
            && let Ok(resp) = serde_json::from_str::<SubagentApprovalResponse>(&raw)
            && resp.request_id == req_id
        {
            let _ = fs::remove_file(&resp_path);
            if let Some(p) = &req_path {
                let _ = fs::remove_file(p);
            }
            return Some(resp.approved);
        }
        std::thread::sleep(Duration::from_millis(30));
    }
    if let Some(p) = &req_path {
        let _ = fs::remove_file(p);
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicU64;

    static SEQ: AtomicU64 = AtomicU64::new(0);

    #[test]
    fn approval_request_and_response_round_trip() {
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("selt-appr-{}-{n}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        let req = SubagentApprovalRequest {
            request_id: "req-1".into(),
            parent_terminal_id: "term-1".into(),
            run_id: "bg-1".into(),
            command: "cargo test".into(),
            reason: "bash tool requires approval".into(),
            created_at: 100,
        };
        write_approval_request(&dir, &req).unwrap();
        let pending = list_pending_approvals(&dir, Some("term-1"));
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].command, "cargo test");

        write_approval_response(&dir, "term-1", "bg-1", "req-1", true).unwrap();
        assert!(list_pending_approvals(&dir, Some("term-1")).is_empty());

        let cancel = AtomicBool::new(false);
        let decided = poll_approval_response(
            &dir,
            "term-1",
            "bg-1",
            "req-1",
            Duration::from_millis(200),
            &cancel,
        );
        assert_eq!(decided, Some(true));

        // Oversized approval request files must be skipped without unbounded reads.
        let big_name = approval_req_file_name("term-1", "bg-2", "req-big").unwrap();
        fs::write(
            dir.join(&big_name),
            vec![b'a'; MAX_APPROVAL_FILE_BYTES + 64],
        )
        .unwrap();
        assert!(list_pending_approvals(&dir, Some("term-1")).is_empty());

        let _ = fs::remove_dir_all(&dir);
    }
}
