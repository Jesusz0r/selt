//! Canonical read-only subagent run listing and detail/trace loader.
//!
//! Pure Rust with zero UI dependencies, shared by `selt-agent` TUI and `apps/selt`
//! Desktop UI so both surfaces inspect the exact same subagent task, sidecar,
//! inbox/outbox, trace, and result artifacts without duplicate parsers.

use std::collections::BTreeSet;
use std::fs;
use std::io::{Read as _, Seek as _, SeekFrom};
use std::path::Path;

use serde_json::Value;

use crate::subagent_wire::{
    BoundedRead, MAX_SUBAGENT_INBOX_MSGS, MAX_SUBAGENT_QUEUE_FILE_BYTES, MAX_SUBAGENT_TOUCHED,
    MAX_SUBAGENT_TRACE_FILE_BYTES, SubagentCancelRead, SubagentDecisionRead, SubagentOutcome,
    is_valid_run_id, is_valid_terminal_id, open_regular_readonly_nofollow, read_bounded_file,
    read_subagent_cancel_marker, read_subagent_decision_file, read_subagent_result_or_settled,
    read_subagent_task_file, subagent_child_tid, subagent_inbox_file_name, subagent_live_file_name,
    subagent_marker_exists, subagent_outbox_file_name, subagent_settling_file_name,
    subagent_task_file_name, subagent_trace_file_name,
};
use crate::truncate_utf8;
use crate::usage::UsageTotals;

const SUMMARY_SIDECAR_TAIL_BYTES: usize = 32 * 1024;
const DETAIL_SIDECAR_TAIL_BYTES: usize = 256 * 1024;
const MAX_INSPECTOR_EVENTS: usize = 200;
const MAX_SUMMARY_RUNS: usize = 64;
const FRESH_ADMISSION_GRACE_MS: u64 = 15_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SubagentInspectStatus {
    Running,
    Settling,
    Settled,
    Failed,
    Killed,
}

impl SubagentInspectStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Running => "running",
            Self::Settling => "settling",
            Self::Settled => "settled",
            Self::Failed => "failed",
            Self::Killed => "killed",
        }
    }

    pub fn is_active(self) -> bool {
        matches!(self, Self::Running | Self::Settling)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SubagentInspectSummary {
    pub parent_terminal_id: String,
    pub run_id: String,
    pub task: String,
    pub provider: String,
    pub model: String,
    pub effort: String,
    pub read_only: bool,
    pub paths: Vec<String>,
    pub status: SubagentInspectStatus,
    pub created_at: u64,
    pub settled_at: Option<u64>,
    pub latest_activity: Option<String>,
    pub touched_count: usize,
    pub error: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SubagentTraceKind {
    Start,
    ToolStart,
    ToolEnd,
    ToolOutput,
    Assistant,
    Outbox,
    Inbox,
    Intervention,
    Settled,
}

impl SubagentTraceKind {
    pub fn label(self) -> &'static str {
        match self {
            Self::Start => "start",
            Self::ToolStart => "tool",
            Self::ToolEnd => "tool",
            Self::ToolOutput => "output",
            Self::Assistant => "assistant",
            Self::Outbox => "progress",
            Self::Inbox => "parent",
            Self::Intervention => "approval",
            Self::Settled => "settled",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SubagentTraceEvent {
    pub kind: SubagentTraceKind,
    pub label: String,
    pub detail: String,
    pub ok: Option<bool>,
    pub ts_ms: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SubagentInspectDetail {
    pub summary: SubagentInspectSummary,
    pub brief: String,
    pub touched: Vec<String>,
    pub events: Vec<SubagentTraceEvent>,
    pub result: Option<String>,
    pub error: Option<String>,
    pub usage: Option<UsageTotals>,
}

fn read_bounded_tail(path: &Path, max_bytes: usize) -> Option<String> {
    let mut f = open_regular_readonly_nofollow(path).ok()?;
    let meta = f.metadata().ok()?;
    let len = meta.len();
    let max_u64 = max_bytes as u64;
    let skipped = if len > max_u64 {
        let start = len - max_u64;
        f.seek(SeekFrom::Start(start)).ok()?;
        true
    } else {
        false
    };
    let mut buf = Vec::new();
    f.take(max_u64.saturating_add(1))
        .read_to_end(&mut buf)
        .ok()?;
    if skipped && let Some(nl) = buf.iter().position(|&b| b == b'\n') {
        buf.drain(..=nl);
    }
    Some(String::from_utf8_lossy(&buf).into_owned())
}

fn single_line_excerpt(raw: &str, max_chars: usize) -> String {
    let collapsed: String = raw.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut out: String = collapsed.chars().take(max_chars).collect();
    if collapsed.chars().count() > max_chars {
        out.push('…');
    }
    out
}

fn is_mutating_tool_name(name: &str) -> bool {
    matches!(
        name,
        "edit" | "edit_file" | "write_file" | "patch" | "delete_file" | "rename_file"
    )
}

fn parse_sidecar_events(raw: &str) -> Vec<SubagentTraceEvent> {
    let mut events: Vec<SubagentTraceEvent> = Vec::new();
    for line in raw.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Ok(val) = serde_json::from_str::<Value>(trimmed) else {
            continue;
        };
        let Some(kind) = val.get("type").and_then(Value::as_str) else {
            continue;
        };
        let ts_ms = val.get("ts").and_then(Value::as_u64).filter(|&t| t > 0);
        match kind {
            "agent_start" => {
                events.push(SubagentTraceEvent {
                    kind: SubagentTraceKind::Start,
                    label: "Started".to_string(),
                    detail: String::new(),
                    ok: Some(true),
                    ts_ms,
                });
            }
            "tool_start" => {
                let name = val.get("name").and_then(Value::as_str).unwrap_or("tool");
                let path = val
                    .get("path")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .unwrap_or("");
                events.push(SubagentTraceEvent {
                    kind: SubagentTraceKind::ToolStart,
                    label: name.to_string(),
                    detail: path.to_string(),
                    ok: None,
                    ts_ms,
                });
            }
            "tool_end" => {
                let name = val.get("name").and_then(Value::as_str).unwrap_or("tool");
                let ok = val.get("ok").and_then(Value::as_bool);
                let path = val
                    .get("path")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .unwrap_or("");
                // Collapse the most recent matching open `ToolStart` (handles parallel read-only
                // tool batches where `tool_start A`, `tool_start B`, `tool_end A`, `tool_end B`
                // interleave instead of closing strictly LIFO).
                let matched_idx = events
                    .iter()
                    .rposition(|e| {
                        e.kind == SubagentTraceKind::ToolStart
                            && e.label == name
                            && (path.is_empty() || e.detail.is_empty() || e.detail == path)
                    })
                    .or_else(|| {
                        events.iter().rposition(|e| {
                            e.kind == SubagentTraceKind::ToolStart && e.label == name
                        })
                    });
                if let Some(idx) = matched_idx {
                    let target = &mut events[idx];
                    target.kind = SubagentTraceKind::ToolEnd;
                    target.ok = ok;
                    if target.detail.is_empty() && !path.is_empty() {
                        target.detail = path.to_string();
                    }
                    if target.ts_ms.is_none() {
                        target.ts_ms = ts_ms;
                    }
                } else {
                    events.push(SubagentTraceEvent {
                        kind: SubagentTraceKind::ToolEnd,
                        label: name.to_string(),
                        detail: path.to_string(),
                        ok,
                        ts_ms,
                    });
                }
            }
            "intervention_requested" => {
                let summary = val
                    .get("promptSummary")
                    .and_then(Value::as_str)
                    .unwrap_or("Approval requested");
                events.push(SubagentTraceEvent {
                    kind: SubagentTraceKind::Intervention,
                    label: "Approval requested".to_string(),
                    detail: single_line_excerpt(summary, 180),
                    ok: None,
                    ts_ms,
                });
            }
            "agent_settled" => {
                let outcome = val
                    .get("outcome")
                    .and_then(Value::as_str)
                    .unwrap_or("settled");
                let err = val
                    .get("error")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty());
                let detail = match err {
                    Some(e) => format!("{outcome}: {}", single_line_excerpt(e, 180)),
                    None => outcome.to_string(),
                };
                events.push(SubagentTraceEvent {
                    kind: SubagentTraceKind::Settled,
                    label: "Settled".to_string(),
                    detail,
                    ok: Some(outcome == "success"),
                    ts_ms,
                });
            }
            _ => {}
        }
    }
    events
}

fn collect_live_touched_from_sidecar(events: &[SubagentTraceEvent]) -> Vec<String> {
    let mut touched = Vec::new();
    for ev in events {
        if ev.kind == SubagentTraceKind::ToolEnd
            && ev.ok == Some(true)
            && is_mutating_tool_name(&ev.label)
            && !ev.detail.trim().is_empty()
            && !touched.iter().any(|p| p == &ev.detail)
        {
            touched.push(ev.detail.clone());
            if touched.len() >= MAX_SUBAGENT_TOUCHED {
                break;
            }
        }
    }
    touched
}

fn parse_trace_file(raw: &str) -> Vec<SubagentTraceEvent> {
    let mut events = Vec::new();
    for line in raw.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Ok(val) = serde_json::from_str::<Value>(trimmed) else {
            continue;
        };
        let kind_raw = val.get("kind").and_then(Value::as_str).unwrap_or("");
        let text = val
            .get("text")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("");
        if text.is_empty() {
            continue;
        }
        let title = val
            .get("title")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let ok = val.get("ok").and_then(Value::as_bool);
        let ts_ms = val.get("ts").and_then(Value::as_u64);
        let (kind, label) = match kind_raw {
            "assistant" => (SubagentTraceKind::Assistant, "Assistant".to_string()),
            "tool_output" => (
                SubagentTraceKind::ToolOutput,
                title.unwrap_or("tool").to_string(),
            ),
            _ => continue,
        };
        events.push(SubagentTraceEvent {
            kind,
            label,
            detail: text.to_string(),
            ok,
            ts_ms,
        });
    }
    events
}

fn read_queue_messages(
    events_dir: &Path,
    file_name: Option<String>,
    expected_run_id: &str,
    kind: SubagentTraceKind,
    label: &str,
) -> Vec<SubagentTraceEvent> {
    let Some(name) = file_name else {
        return Vec::new();
    };
    let BoundedRead::Ok(raw) =
        read_bounded_file(&events_dir.join(name), MAX_SUBAGENT_QUEUE_FILE_BYTES)
    else {
        return Vec::new();
    };
    let Ok(val) = serde_json::from_str::<Value>(&raw) else {
        return Vec::new();
    };
    if val.get("version").and_then(Value::as_u64) != Some(1) {
        return Vec::new();
    }
    if val.get("runId").and_then(Value::as_str) != Some(expected_run_id) {
        return Vec::new();
    }
    let Some(msgs) = val.get("messages").and_then(Value::as_array) else {
        return Vec::new();
    };
    msgs.iter()
        .take(MAX_SUBAGENT_INBOX_MSGS)
        .filter_map(|m| {
            let text = m.get("text").and_then(Value::as_str)?.trim();
            if text.is_empty() {
                return None;
            }
            let ts_ms = m.get("at").and_then(Value::as_u64).filter(|&t| t > 0);
            Some(SubagentTraceEvent {
                kind,
                label: label.to_string(),
                detail: truncate_utf8(text, 2_048),
                ok: None,
                ts_ms,
            })
        })
        .collect()
}

fn parse_task_filename(file_name: &str) -> Option<(String, String)> {
    let rest = file_name
        .strip_prefix("subagent-")?
        .strip_suffix(".task.json")?;
    let sep = rest.rfind("-bg-")?;
    let parent_tid = &rest[..sep];
    let run_id = &rest[sep + 1..];
    if is_valid_terminal_id(parent_tid) && is_valid_run_id(run_id) {
        Some((parent_tid.to_string(), run_id.to_string()))
    } else {
        None
    }
}

fn read_result_or_settled(
    events_dir: &Path,
    parent_tid: &str,
    run_id: &str,
) -> Option<crate::subagent_wire::SubagentResultFile> {
    read_subagent_result_or_settled(events_dir, parent_tid, run_id)
        .ok()
        .flatten()
}

fn latest_activity_from_events(events: &[SubagentTraceEvent]) -> Option<String> {
    events
        .iter()
        .rev()
        .find(|e| {
            matches!(
                e.kind,
                SubagentTraceKind::ToolStart
                    | SubagentTraceKind::ToolEnd
                    | SubagentTraceKind::Outbox
                    | SubagentTraceKind::Intervention
            )
        })
        .map(|e| {
            if e.detail.is_empty() {
                e.label.clone()
            } else {
                format!("{} {}", e.label, single_line_excerpt(&e.detail, 72))
            }
        })
}

fn resolve_status(
    events_dir: &Path,
    parent_tid: &str,
    run_id: &str,
    created_at: u64,
    result: Option<&crate::subagent_wire::SubagentResultFile>,
    sidecar_events: &[SubagentTraceEvent],
) -> (SubagentInspectStatus, Option<String>) {
    if let Some(res) = result {
        let status = match res.outcome {
            SubagentOutcome::Settled => SubagentInspectStatus::Settled,
            SubagentOutcome::Failed => SubagentInspectStatus::Failed,
            SubagentOutcome::Killed => SubagentInspectStatus::Killed,
        };
        return (status, res.error.clone());
    }
    if subagent_marker_exists(
        events_dir,
        subagent_settling_file_name(parent_tid, run_id).as_deref(),
    ) {
        return (SubagentInspectStatus::Settling, None);
    }
    if subagent_marker_exists(
        events_dir,
        subagent_live_file_name(parent_tid, run_id).as_deref(),
    ) {
        return (SubagentInspectStatus::Running, None);
    }
    match read_subagent_decision_file(events_dir, parent_tid, run_id, Some(created_at)) {
        SubagentDecisionRead::Rejected(reason) | SubagentDecisionRead::Invalid(reason) => {
            return (SubagentInspectStatus::Failed, Some(reason));
        }
        SubagentDecisionRead::Missing
        | SubagentDecisionRead::Stale
        | SubagentDecisionRead::Admitted => {}
    }
    if read_subagent_cancel_marker(events_dir, parent_tid, run_id, created_at)
        == SubagentCancelRead::Cancelled
    {
        return (
            SubagentInspectStatus::Killed,
            Some("Subagent cancelled".to_string()),
        );
    }
    if let Some(settled) = sidecar_events
        .iter()
        .rev()
        .find(|e| e.kind == SubagentTraceKind::Settled)
    {
        if settled.ok == Some(true) {
            return (SubagentInspectStatus::Settled, None);
        }
        if settled.detail.starts_with("interrupted") {
            return (SubagentInspectStatus::Killed, Some(settled.detail.clone()));
        }
        return (SubagentInspectStatus::Failed, Some(settled.detail.clone()));
    }
    if created_at > 0 && crate::now_ms().saturating_sub(created_at) <= FRESH_ADMISSION_GRACE_MS {
        return (SubagentInspectStatus::Running, None);
    }
    (
        SubagentInspectStatus::Failed,
        Some("Exited unexpectedly without recording a result".to_string()),
    )
}

fn event_tie_rank(kind: SubagentTraceKind) -> u8 {
    match kind {
        SubagentTraceKind::Start => 0,
        // Keep `ToolStart` and `ToolEnd` at the same rank so `seq` preserves exact
        // sidecar arrival order for legacy untimestamped or same-millisecond tool calls.
        SubagentTraceKind::ToolStart | SubagentTraceKind::ToolEnd => 1,
        SubagentTraceKind::Inbox => 2,
        SubagentTraceKind::Assistant => 3,
        SubagentTraceKind::ToolOutput => 4,
        SubagentTraceKind::Outbox => 5,
        SubagentTraceKind::Intervention => 6,
        SubagentTraceKind::Settled => 7,
    }
}

fn merge_events_chronologically(
    created_at: u64,
    sidecar_events: Vec<SubagentTraceEvent>,
    inbox_events: Vec<SubagentTraceEvent>,
    outbox_events: Vec<SubagentTraceEvent>,
    trace_events: Vec<SubagentTraceEvent>,
) -> Vec<SubagentTraceEvent> {
    struct TaggedEvent {
        eff_ts: u64,
        rank: u8,
        seq: usize,
        event: SubagentTraceEvent,
    }

    let mut tagged = Vec::with_capacity(
        sidecar_events.len() + inbox_events.len() + outbox_events.len() + trace_events.len(),
    );
    let mut seq = 0usize;
    let mut push_stream = |stream: Vec<SubagentTraceEvent>| {
        let mut cursor_ts = created_at;
        for ev in stream {
            let eff_ts = match ev.ts_ms {
                Some(ts) => {
                    cursor_ts = cursor_ts.max(ts);
                    ts
                }
                None => match ev.kind {
                    SubagentTraceKind::Start => 0,
                    SubagentTraceKind::Settled => u64::MAX,
                    _ => cursor_ts,
                },
            };
            let rank = event_tie_rank(ev.kind);
            tagged.push(TaggedEvent {
                eff_ts,
                rank,
                seq,
                event: ev,
            });
            seq += 1;
        }
    };

    push_stream(sidecar_events);
    push_stream(inbox_events);
    push_stream(outbox_events);
    push_stream(trace_events);

    tagged.sort_by(|a, b| {
        a.eff_ts
            .cmp(&b.eff_ts)
            .then_with(|| a.rank.cmp(&b.rank))
            .then_with(|| a.seq.cmp(&b.seq))
    });

    if tagged.len() > MAX_INSPECTOR_EVENTS {
        let drop_n = tagged.len() - MAX_INSPECTOR_EVENTS;
        tagged.drain(..drop_n);
    }
    tagged.into_iter().map(|t| t.event).collect()
}

fn run_number(run_id: &str) -> u64 {
    run_id
        .strip_prefix("bg-")
        .and_then(|d| d.parse::<u64>().ok())
        .unwrap_or(0)
}

/// List background subagent runs from `events_dir`, optionally filtered to a set of
/// parent terminal IDs BEFORE reading per-run files or applying `MAX_SUMMARY_RUNS`.
///
/// When `allowed_parent_tids` is `Some(set)` and `set` is empty, returns an empty list
/// (preventing cross-project leakage when a project has zero open terminals).
pub fn list_subagent_runs_for_terminals(
    events_dir: &Path,
    allowed_parent_tids: Option<&BTreeSet<String>>,
) -> Vec<SubagentInspectSummary> {
    if let Some(allowed) = allowed_parent_tids
        && allowed.is_empty()
    {
        return Vec::new();
    }
    let Ok(entries) = fs::read_dir(events_dir) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for entry in entries.flatten() {
        let name_os = entry.file_name();
        let Some(name) = name_os.to_str() else {
            continue;
        };
        let Some((file_parent, file_run_id)) = parse_task_filename(name) else {
            continue;
        };
        if let Some(allowed) = allowed_parent_tids
            && !allowed.contains(&file_parent)
        {
            continue;
        }
        let Ok(task) = read_subagent_task_file(&entry.path()) else {
            continue;
        };
        if task.parent_terminal_id != file_parent || task.run_id != file_run_id {
            continue;
        }
        let result = read_result_or_settled(events_dir, &file_parent, &file_run_id);
        let child_tid = subagent_child_tid(&file_parent, &file_run_id);
        let sidecar_events = if result.is_none() {
            read_bounded_tail(
                &events_dir.join(format!("{child_tid}.jsonl")),
                SUMMARY_SIDECAR_TAIL_BYTES,
            )
            .map(|raw| parse_sidecar_events(&raw))
            .unwrap_or_default()
        } else {
            Vec::new()
        };
        let (status, fallback_err) = resolve_status(
            events_dir,
            &file_parent,
            &file_run_id,
            task.created_at,
            result.as_ref(),
            &sidecar_events,
        );
        let error = result
            .as_ref()
            .and_then(|r| r.error.clone())
            .or(fallback_err);
        let latest_activity = if !status.is_active() {
            error
                .as_deref()
                .map(|e| single_line_excerpt(e, 96))
                .or_else(|| {
                    result
                        .as_ref()
                        .map(|r| r.result.trim())
                        .filter(|s| !s.is_empty())
                        .map(|s| single_line_excerpt(s, 96))
                })
        } else {
            latest_activity_from_events(&sidecar_events).or_else(|| {
                let outbox = read_queue_messages(
                    events_dir,
                    subagent_outbox_file_name(&file_parent, &file_run_id),
                    &file_run_id,
                    SubagentTraceKind::Outbox,
                    "Progress",
                );
                outbox.last().map(|m| single_line_excerpt(&m.detail, 88))
            })
        };
        let touched_count = result
            .as_ref()
            .map(|r| r.touched.len())
            .unwrap_or_else(|| collect_live_touched_from_sidecar(&sidecar_events).len());
        out.push(SubagentInspectSummary {
            parent_terminal_id: task.parent_terminal_id,
            run_id: task.run_id,
            task: single_line_excerpt(&task.task, 140),
            provider: task.provider,
            model: task.model,
            effort: task.effort,
            read_only: task.read_only,
            paths: task.paths,
            status,
            created_at: task.created_at,
            settled_at: result.as_ref().map(|r| r.settled_at).filter(|&t| t > 0),
            latest_activity,
            touched_count,
            error,
        });
    }

    out.sort_by(|a, b| {
        b.status
            .is_active()
            .cmp(&a.status.is_active())
            .then_with(|| b.created_at.cmp(&a.created_at))
            .then_with(|| run_number(&b.run_id).cmp(&run_number(&a.run_id)))
            .then_with(|| a.parent_terminal_id.cmp(&b.parent_terminal_id))
    });
    out.truncate(MAX_SUMMARY_RUNS);
    out
}

/// List background subagent runs from `events_dir` (optionally scoped to `parent_tid`).
/// Active runs sort first, followed by newest runs (`created_at` desc, then `bg-N` desc).
pub fn list_subagent_runs(
    events_dir: &Path,
    parent_tid: Option<&str>,
) -> Vec<SubagentInspectSummary> {
    match parent_tid {
        Some(pid) => {
            if !is_valid_terminal_id(pid) {
                return Vec::new();
            }
            let mut set = BTreeSet::new();
            set.insert(pid.to_string());
            list_subagent_runs_for_terminals(events_dir, Some(&set))
        }
        None => list_subagent_runs_for_terminals(events_dir, None),
    }
}

/// Load full bounded inspection detail (task, brief, live sidecar tool calls, trace output,
/// inbox/outbox messages, touched files, and final result/error) for one subagent run.
pub fn load_subagent_detail(
    events_dir: &Path,
    parent_tid: &str,
    run_id: &str,
) -> Result<SubagentInspectDetail, String> {
    let task_name = subagent_task_file_name(parent_tid, run_id)
        .ok_or_else(|| "invalid subagent identifier".to_string())?;
    let task = read_subagent_task_file(&events_dir.join(task_name))?;
    if task.parent_terminal_id != parent_tid || task.run_id != run_id {
        return Err("subagent task identity mismatch".to_string());
    }
    let result = read_result_or_settled(events_dir, parent_tid, run_id);

    let child_tid = subagent_child_tid(parent_tid, run_id);
    let sidecar_events = read_bounded_tail(
        &events_dir.join(format!("{child_tid}.jsonl")),
        DETAIL_SIDECAR_TAIL_BYTES,
    )
    .map(|raw| parse_sidecar_events(&raw))
    .unwrap_or_default();

    let (status, fallback_err) = resolve_status(
        events_dir,
        parent_tid,
        run_id,
        task.created_at,
        result.as_ref(),
        &sidecar_events,
    );

    let trace_events = subagent_trace_file_name(parent_tid, run_id)
        .and_then(|name| read_bounded_tail(&events_dir.join(name), MAX_SUBAGENT_TRACE_FILE_BYTES))
        .map(|raw| parse_trace_file(&raw))
        .unwrap_or_default();

    let inbox_events = read_queue_messages(
        events_dir,
        subagent_inbox_file_name(parent_tid, run_id),
        run_id,
        SubagentTraceKind::Inbox,
        "Parent message",
    );
    let outbox_events = read_queue_messages(
        events_dir,
        subagent_outbox_file_name(parent_tid, run_id),
        run_id,
        SubagentTraceKind::Outbox,
        "Progress",
    );

    let touched = result
        .as_ref()
        .map(|r| r.touched.clone())
        .unwrap_or_else(|| collect_live_touched_from_sidecar(&sidecar_events));

    let events = merge_events_chronologically(
        task.created_at,
        sidecar_events,
        inbox_events,
        outbox_events,
        trace_events,
    );

    let usage = result.as_ref().and_then(|r| r.usage);
    let final_result = result
        .as_ref()
        .map(|r| r.result.trim())
        .filter(|s| !s.is_empty())
        .map(ToString::to_string);
    let final_error = result
        .as_ref()
        .and_then(|r| r.error.as_deref())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string)
        .or(fallback_err);

    let latest_activity = if !status.is_active() {
        final_error
            .as_deref()
            .map(|e| single_line_excerpt(e, 96))
            .or_else(|| final_result.as_deref().map(|s| single_line_excerpt(s, 96)))
    } else {
        latest_activity_from_events(&events)
    };

    let summary = SubagentInspectSummary {
        parent_terminal_id: task.parent_terminal_id,
        run_id: task.run_id,
        task: single_line_excerpt(&task.task, 140),
        provider: task.provider,
        model: task.model,
        effort: task.effort,
        read_only: task.read_only,
        paths: task.paths,
        status,
        created_at: task.created_at,
        settled_at: result.as_ref().map(|r| r.settled_at).filter(|&t| t > 0),
        latest_activity,
        touched_count: touched.len(),
        error: final_error.clone(),
    };

    Ok(SubagentInspectDetail {
        summary,
        brief: task.brief,
        touched,
        events,
        result: final_result,
        error: final_error,
        usage,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::subagent_wire::{
        SUBAGENT_RESULT_VERSION, SUBAGENT_TASK_VERSION, SubagentResultFile, SubagentTaskFile,
        append_subagent_trace_event, write_subagent_marker, write_subagent_result_file,
        write_subagent_task_file,
    };

    fn sample_task(
        parent_tid: &str,
        run_id: &str,
        task: &str,
        created_at: u64,
    ) -> SubagentTaskFile {
        SubagentTaskFile {
            version: SUBAGENT_TASK_VERSION,
            run_id: run_id.to_string(),
            task: task.to_string(),
            brief: format!("Detailed brief for {task}"),
            resume_run_id: None,
            provider: "anthropic".to_string(),
            model: "claude-sonnet-4-5".to_string(),
            protocol: "anthropic-messages".to_string(),
            effort: "medium".to_string(),
            paths: vec!["src/lib.rs".to_string()],
            permission_mode: "ask".to_string(),
            read_only: false,
            parent_terminal_id: parent_tid.to_string(),
            cwd: "/tmp/demo".to_string(),
            depth: 1,
            user_requested: false,
            created_at,
        }
    }

    #[test]
    fn list_and_load_detail_orders_active_first_and_reads_sidecar_and_trace() {
        let dir = std::env::temp_dir().join(format!(
            "selt-sub-inspect-{}",
            uuid::Uuid::new_v4().simple()
        ));
        fs::create_dir_all(&dir).unwrap();

        // Settled older run bg-1
        write_subagent_task_file(&dir, &sample_task("term-1", "bg-1", "Audit auth", 1000)).unwrap();
        write_subagent_result_file(
            &dir,
            "term-1",
            &SubagentResultFile {
                version: SUBAGENT_RESULT_VERSION,
                run_id: "bg-1".to_string(),
                outcome: SubagentOutcome::Settled,
                result: "All auth checks passed".to_string(),
                error: None,
                flags: Vec::new(),
                touched: vec!["src/auth.rs".to_string()],
                settled_at: 2500,
                usage: None,
            },
        )
        .unwrap();

        // Active run bg-2 with sidecar tool calls + trace output
        write_subagent_task_file(
            &dir,
            &sample_task("term-1", "bg-2", "Refactor parser", 1500),
        )
        .unwrap();
        write_subagent_marker(&dir, subagent_live_file_name("term-1", "bg-2").as_deref());
        fs::write(
            dir.join("term-1-bg-2.jsonl"),
            concat!(
                r#"{"type":"agent_start","runId":"r1"}"#,
                "\n",
                r#"{"type":"tool_start","name":"read_file","path":"src/parser.rs"}"#,
                "\n",
                r#"{"type":"tool_end","name":"read_file","ok":true,"path":"src/parser.rs"}"#,
                "\n",
                r#"{"type":"tool_start","name":"edit_file","path":"src/parser.rs"}"#,
                "\n"
            ),
        )
        .unwrap();
        append_subagent_trace_event(
            &dir,
            "term-1",
            "bg-2",
            "assistant",
            None,
            "Inspecting parser edge cases before editing.",
            None,
        );
        append_subagent_trace_event(
            &dir,
            "term-1",
            "bg-2",
            "tool_output",
            Some("read_file"),
            "120 lines read",
            Some(true),
        );

        // Other terminal's run should be filtered out when parent_tid is specified
        write_subagent_task_file(&dir, &sample_task("term-2", "bg-1", "Other task", 2000)).unwrap();

        let scoped = list_subagent_runs(&dir, Some("term-1"));
        assert_eq!(scoped.len(), 2);
        assert_eq!(scoped[0].run_id, "bg-2");
        assert_eq!(scoped[0].status, SubagentInspectStatus::Running);
        assert_eq!(
            scoped[0].latest_activity.as_deref(),
            Some("edit_file src/parser.rs")
        );
        assert_eq!(scoped[1].run_id, "bg-1");
        assert_eq!(scoped[1].status, SubagentInspectStatus::Settled);
        assert_eq!(scoped[1].touched_count, 1);

        let all = list_subagent_runs(&dir, None);
        assert_eq!(all.len(), 3);

        let detail = load_subagent_detail(&dir, "term-1", "bg-2").unwrap();
        assert_eq!(detail.summary.status, SubagentInspectStatus::Running);
        assert!(detail.brief.contains("Detailed brief for Refactor parser"));
        assert!(
            detail
                .events
                .iter()
                .any(|e| e.kind == SubagentTraceKind::ToolEnd && e.label == "read_file")
        );
        assert!(
            detail
                .events
                .iter()
                .any(|e| e.kind == SubagentTraceKind::Assistant
                    && e.detail.contains("Inspecting parser edge cases"))
        );
        assert!(
            detail
                .events
                .iter()
                .any(|e| e.kind == SubagentTraceKind::ToolOutput && e.label == "read_file")
        );

        // Empty allowed_parent_tids must never leak runs from other projects.
        let empty = BTreeSet::new();
        assert!(list_subagent_runs_for_terminals(&dir, Some(&empty)).is_empty());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn archived_settled_runs_and_orphaned_cancelled_rejected_statuses_and_chronology() {
        use crate::subagent_wire::{
            SubagentDecisionFile, archive_subagent_result_file, subagent_decision_file_name,
            write_subagent_cancel_marker,
        };

        let dir = std::env::temp_dir().join(format!(
            "selt-sub-inspect-status-{}",
            uuid::Uuid::new_v4().simple()
        ));
        fs::create_dir_all(&dir).unwrap();

        // 1. Archived settled run (result.json renamed to settled.json) stays Settled with result.
        write_subagent_task_file(&dir, &sample_task("term-1", "bg-1", "Done task", 1_000)).unwrap();
        write_subagent_result_file(
            &dir,
            "term-1",
            &SubagentResultFile {
                version: SUBAGENT_RESULT_VERSION,
                run_id: "bg-1".into(),
                outcome: SubagentOutcome::Settled,
                result: "Persisted result".into(),
                error: None,
                flags: Vec::new(),
                touched: vec!["src/a.rs".into()],
                settled_at: 2_000,
                usage: None,
            },
        )
        .unwrap();
        assert!(archive_subagent_result_file(&dir, "term-1", "bg-1"));

        // 2. Rejected decision resolves as Failed with rejection reason.
        write_subagent_task_file(&dir, &sample_task("term-1", "bg-2", "Rejected task", 1_100))
            .unwrap();
        let dec = SubagentDecisionFile {
            version: 1,
            run_id: "bg-2".into(),
            admitted: false,
            error: Some("path claim conflict".into()),
            created_at: Some(1_100),
        };
        fs::write(
            dir.join(subagent_decision_file_name("term-1", "bg-2").unwrap()),
            serde_json::to_string(&dec).unwrap(),
        )
        .unwrap();

        // 3. Cancelled pre-admission run resolves as Killed (never ghost Running).
        write_subagent_task_file(
            &dir,
            &sample_task("term-1", "bg-3", "Cancelled task", 1_200),
        )
        .unwrap();
        assert!(write_subagent_cancel_marker(&dir, "term-1", "bg-3", 1_200));

        // 4. Orphaned old task with no live/settling/result resolves as Failed (never ghost Running).
        write_subagent_task_file(&dir, &sample_task("term-1", "bg-4", "Crashed task", 1_300))
            .unwrap();

        // 5. Parallel tool batch + chronological interleaving + live touched fallback.
        write_subagent_task_file(&dir, &sample_task("term-1", "bg-5", "Live parallel", 1_400))
            .unwrap();
        write_subagent_marker(&dir, subagent_live_file_name("term-1", "bg-5").as_deref());
        fs::write(
            dir.join("term-1-bg-5.jsonl"),
            concat!(
                r#"{"type":"agent_start","runId":"r5","ts":1400}"#,
                "\n",
                r#"{"type":"tool_start","name":"read_file","path":"src/a.rs","ts":1410}"#,
                "\n",
                r#"{"type":"tool_start","name":"read_file","path":"src/b.rs","ts":1411}"#,
                "\n",
                r#"{"type":"tool_end","name":"read_file","ok":true,"path":"src/a.rs","ts":1420}"#,
                "\n",
                r#"{"type":"tool_end","name":"read_file","ok":true,"path":"src/b.rs","ts":1425}"#,
                "\n",
                r#"{"type":"tool_end","name":"edit_file","ok":true,"path":"src/c.rs","ts":1450}"#,
                "\n",
                r#"{"type":"agent_settled","outcome":"success","ts":1500}"#,
                "\n"
            ),
        )
        .unwrap();
        fs::write(
            dir.join(subagent_trace_file_name("term-1", "bg-5").unwrap()),
            concat!(
                r#"{"ts":1430,"kind":"assistant","text":"Applying fix to src/c.rs"}"#,
                "\n"
            ),
        )
        .unwrap();

        let runs = list_subagent_runs(&dir, Some("term-1"));
        assert_eq!(runs.len(), 5);
        assert_eq!(runs[0].run_id, "bg-5");
        assert_eq!(runs[0].status, SubagentInspectStatus::Running);
        assert_eq!(runs[0].touched_count, 1);

        let by_id = |id: &str| runs.iter().find(|r| r.run_id == id).unwrap();
        assert_eq!(by_id("bg-1").status, SubagentInspectStatus::Settled);
        assert_eq!(by_id("bg-2").status, SubagentInspectStatus::Failed);
        assert_eq!(by_id("bg-2").error.as_deref(), Some("path claim conflict"));
        assert_eq!(by_id("bg-3").status, SubagentInspectStatus::Killed);
        assert_eq!(by_id("bg-4").status, SubagentInspectStatus::Failed);

        let detail = load_subagent_detail(&dir, "term-1", "bg-5").unwrap();
        assert_eq!(detail.touched, vec!["src/c.rs".to_string()]);
        // Parallel ToolStart A and B both folded into ToolEnd (zero stuck ToolStart rows).
        assert!(
            !detail
                .events
                .iter()
                .any(|e| e.kind == SubagentTraceKind::ToolStart)
        );
        // Assistant (ts=1430) appears strictly BEFORE edit_file (ts=1450) and Settled (ts=1500).
        let pos_assistant = detail
            .events
            .iter()
            .position(|e| e.kind == SubagentTraceKind::Assistant)
            .unwrap();
        let pos_edit = detail
            .events
            .iter()
            .position(|e| e.label == "edit_file")
            .unwrap();
        let pos_settled = detail
            .events
            .iter()
            .position(|e| e.kind == SubagentTraceKind::Settled)
            .unwrap();
        assert!(pos_assistant < pos_edit && pos_edit < pos_settled);

        let _ = fs::remove_dir_all(&dir);
    }
}
