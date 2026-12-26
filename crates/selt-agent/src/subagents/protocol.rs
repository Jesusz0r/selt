//! Parent<->child inbox/outbox JSON queues (`v0.1.80:agent-core/subagents/`).
//!
//! Child permission approvals live exclusively in `selt_shared::subagent_approval`.

use std::fs;
use std::path::Path;

use selt_shared::now_ms;

use selt_shared::subagent_wire::{
    BoundedRead, MAX_SUBAGENT_INBOX_MSGS, MAX_SUBAGENT_MESSAGE_CHARS,
    MAX_SUBAGENT_QUEUE_FILE_BYTES, atomic_write_json_0600, is_valid_terminal_id, read_bounded_file,
    subagent_inbox_file_name, subagent_outbox_file_name,
};
use serde::{Deserialize, Serialize};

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
    let mut stamps = std::collections::HashMap::new();
    take_subagent_outbox_lines_cached(events_dir, parent_tid, None, seen, &mut stamps)
}

/// Read newly appended subagent outbox progress lines strictly for `known_run_ids` owned by this
/// session so orphaned `.outbox.json` files left on disk by an earlier session reusing `parent_tid`
/// can never leak into a fresh session.
pub fn take_subagent_outbox_lines_for_runs(
    events_dir: &Path,
    parent_tid: &str,
    known_run_ids: &[String],
    seen: &mut std::collections::BTreeMap<String, u64>,
) -> Vec<String> {
    if known_run_ids.is_empty() {
        return Vec::new();
    }
    let mut stamps = std::collections::HashMap::new();
    take_subagent_outbox_lines_cached(
        events_dir,
        parent_tid,
        Some(known_run_ids),
        seen,
        &mut stamps,
    )
}

/// Read newly appended subagent outbox progress lines without re-scanning `events_dir` when
/// `known_run_ids` is supplied, and without opening/JSON-parsing unchanged `.outbox.json` files
/// (verified via `FileStamp`).
pub(crate) fn take_subagent_outbox_lines_cached(
    events_dir: &Path,
    parent_tid: &str,
    known_run_ids: Option<&[String]>,
    seen: &mut std::collections::BTreeMap<String, u64>,
    stamp_cache: &mut std::collections::HashMap<String, crate::skills::FileStamp>,
) -> Vec<String> {
    if !is_valid_terminal_id(parent_tid) {
        return Vec::new();
    }

    let mut run_ids: Vec<(u64, String)> = if let Some(ids) = known_run_ids {
        ids.iter()
            .filter_map(|run_id| {
                let num: u64 = run_id.strip_prefix("bg-")?.parse().ok()?;
                Some((num, run_id.clone()))
            })
            .collect()
    } else {
        let Ok(entries) = fs::read_dir(events_dir) else {
            return Vec::new();
        };
        let prefix = format!("subagent-{parent_tid}-");
        entries
            .flatten()
            .filter_map(|e| {
                let name = e.file_name().to_string_lossy().into_owned();
                let rest = name.strip_prefix(&prefix)?;
                let run_id = rest.strip_suffix(".outbox.json")?;
                let num: u64 = run_id.strip_prefix("bg-")?.parse().ok()?;
                Some((num, run_id.to_string()))
            })
            .collect()
    };
    run_ids.sort_unstable_by_key(|(n, _)| *n);

    let mut lines = Vec::new();
    for (_, run_id) in run_ids {
        let Some(fname) = subagent_outbox_file_name(parent_tid, &run_id) else {
            continue;
        };
        let path = events_dir.join(&fname);
        let Some(stamp) = crate::skills::file_freshness_stamp(&path) else {
            continue;
        };
        if stamp_cache.get(&run_id).copied() == Some(stamp) {
            continue;
        }
        let Ok(Some(q)) = read_queue(events_dir, Some(&fname), &run_id, "outbox") else {
            continue;
        };
        stamp_cache.insert(run_id.clone(), stamp);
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
