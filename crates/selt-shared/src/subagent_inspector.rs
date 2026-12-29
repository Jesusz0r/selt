//! Canonical read-only subagent run listing and detail/trace loader.
//!
//! Pure Rust with zero UI dependencies, shared by `selt-agent` TUI and `apps/selt`
//! Desktop UI so both surfaces inspect the exact same subagent task, sidecar,
//! inbox/outbox, trace, and result artifacts without duplicate parsers.

use std::fs::{self, OpenOptions};
use std::io::{Read as _, Seek as _, SeekFrom};
use std::path::Path;

use serde_json::Value;

use crate::subagent_wire::{
    BoundedRead, MAX_SUBAGENT_QUEUE_FILE_BYTES, MAX_SUBAGENT_TRACE_FILE_BYTES, SubagentOutcome,
    is_valid_run_id, is_valid_terminal_id, read_bounded_file, read_subagent_result_file,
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
    let mut opts = OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        opts.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    let mut f = opts.open(path).ok()?;
    let meta = f.metadata().ok()?;
    if !meta.is_file() {
        return None;
    }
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

fn parse_sidecar_events(raw: &str) -> Vec<SubagentTraceEvent> {
    let mut events = Vec::new();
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
        match kind {
            "agent_start" => {
                events.push(SubagentTraceEvent {
                    kind: SubagentTraceKind::Start,
                    label: "Started".to_string(),
                    detail: String::new(),
                    ok: Some(true),
                    ts_ms: None,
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
                    ts_ms: None,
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
                // Collapse immediately preceding matching `ToolStart` into one crisp `ToolEnd` row.
                if let Some(last) = events.last_mut()
                    && last.kind == SubagentTraceKind::ToolStart
                    && last.label == name
                {
                    last.kind = SubagentTraceKind::ToolEnd;
                    last.ok = ok;
                    if last.detail.is_empty() && !path.is_empty() {
                        last.detail = path.to_string();
                    }
                } else {
                    events.push(SubagentTraceEvent {
                        kind: SubagentTraceKind::ToolEnd,
                        label: name.to_string(),
                        detail: path.to_string(),
                        ok,
                        ts_ms: None,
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
                    ts_ms: None,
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
                    ts_ms: None,
                });
            }
            _ => {}
        }
    }
    events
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
    let Some(msgs) = val.get("messages").and_then(Value::as_array) else {
        return Vec::new();
    };
    msgs.iter()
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

fn latest_sidecar_activity(events_dir: &Path, parent_tid: &str, run_id: &str) -> Option<String> {
    let child_tid = subagent_child_tid(parent_tid, run_id);
    let sidecar_path = events_dir.join(format!("{child_tid}.jsonl"));
    if let Some(raw) = read_bounded_tail(&sidecar_path, SUMMARY_SIDECAR_TAIL_BYTES) {
        let events = parse_sidecar_events(&raw);
        if let Some(last) = events.iter().rev().find(|e| {
            matches!(
                e.kind,
                SubagentTraceKind::ToolStart
                    | SubagentTraceKind::ToolEnd
                    | SubagentTraceKind::Intervention
            )
        }) {
            if last.detail.is_empty() {
                return Some(last.label.clone());
            }
            return Some(format!(
                "{} {}",
                last.label,
                single_line_excerpt(&last.detail, 72)
            ));
        }
    }
    let outbox = read_queue_messages(
        events_dir,
        subagent_outbox_file_name(parent_tid, run_id),
        SubagentTraceKind::Outbox,
        "Progress",
    );
    outbox.last().map(|m| single_line_excerpt(&m.detail, 88))
}

fn resolve_status(
    events_dir: &Path,
    parent_tid: &str,
    run_id: &str,
    result: Option<&crate::subagent_wire::SubagentResultFile>,
) -> SubagentInspectStatus {
    if let Some(res) = result {
        return match res.outcome {
            SubagentOutcome::Settled => SubagentInspectStatus::Settled,
            SubagentOutcome::Failed => SubagentInspectStatus::Failed,
            SubagentOutcome::Killed => SubagentInspectStatus::Killed,
        };
    }
    if subagent_marker_exists(
        events_dir,
        subagent_settling_file_name(parent_tid, run_id).as_deref(),
    ) {
        return SubagentInspectStatus::Settling;
    }
    if subagent_marker_exists(
        events_dir,
        subagent_live_file_name(parent_tid, run_id).as_deref(),
    ) {
        return SubagentInspectStatus::Running;
    }
    // Task written before host admission marker or crashed without result.
    SubagentInspectStatus::Running
}

fn run_number(run_id: &str) -> u64 {
    run_id
        .strip_prefix("bg-")
        .and_then(|d| d.parse::<u64>().ok())
        .unwrap_or(0)
}

/// List background subagent runs from `events_dir` (optionally scoped to `parent_tid`).
/// Active runs sort first, followed by newest runs (`created_at` desc, then `bg-N` desc).
pub fn list_subagent_runs(
    events_dir: &Path,
    parent_tid: Option<&str>,
) -> Vec<SubagentInspectSummary> {
    if let Some(pid) = parent_tid
        && !is_valid_terminal_id(pid)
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
        if let Some(filter_pid) = parent_tid
            && file_parent != filter_pid
        {
            continue;
        }
        let Ok(task) = read_subagent_task_file(&entry.path()) else {
            continue;
        };
        if task.parent_terminal_id != file_parent || task.run_id != file_run_id {
            continue;
        }
        let result = read_subagent_result_file(events_dir, &file_parent, &file_run_id)
            .ok()
            .flatten();
        let status = resolve_status(events_dir, &file_parent, &file_run_id, result.as_ref());
        let latest_activity = if !status.is_active()
            && let Some(ref res) = result
        {
            res.error
                .as_deref()
                .map(|e| single_line_excerpt(e, 96))
                .or_else(|| {
                    let trimmed = res.result.trim();
                    (!trimmed.is_empty()).then(|| single_line_excerpt(trimmed, 96))
                })
        } else {
            latest_sidecar_activity(events_dir, &file_parent, &file_run_id)
        };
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
            touched_count: result.as_ref().map(|r| r.touched.len()).unwrap_or(0),
            error: result.as_ref().and_then(|r| r.error.clone()),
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
    let result = read_subagent_result_file(events_dir, parent_tid, run_id)
        .ok()
        .flatten();
    let status = resolve_status(events_dir, parent_tid, run_id, result.as_ref());

    let child_tid = subagent_child_tid(parent_tid, run_id);
    let sidecar_events = read_bounded_tail(
        &events_dir.join(format!("{child_tid}.jsonl")),
        DETAIL_SIDECAR_TAIL_BYTES,
    )
    .map(|raw| parse_sidecar_events(&raw))
    .unwrap_or_default();

    let trace_events = subagent_trace_file_name(parent_tid, run_id)
        .and_then(|name| read_bounded_tail(&events_dir.join(name), MAX_SUBAGENT_TRACE_FILE_BYTES))
        .map(|raw| parse_trace_file(&raw))
        .unwrap_or_default();

    let inbox_events = read_queue_messages(
        events_dir,
        subagent_inbox_file_name(parent_tid, run_id),
        SubagentTraceKind::Inbox,
        "Parent message",
    );
    let outbox_events = read_queue_messages(
        events_dir,
        subagent_outbox_file_name(parent_tid, run_id),
        SubagentTraceKind::Outbox,
        "Progress",
    );

    let mut events = Vec::with_capacity(
        sidecar_events.len() + trace_events.len() + inbox_events.len() + outbox_events.len(),
    );
    events.extend(sidecar_events);
    events.extend(inbox_events);
    events.extend(outbox_events);
    events.extend(trace_events);
    if events.len() > MAX_INSPECTOR_EVENTS {
        let drop_n = events.len() - MAX_INSPECTOR_EVENTS;
        events.drain(..drop_n);
    }

    let latest_activity = events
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
        });

    let touched = result
        .as_ref()
        .map(|r| r.touched.clone())
        .unwrap_or_default();
    let usage = result.as_ref().and_then(|r| r.usage.clone());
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
        .map(ToString::to_string);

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

        let _ = fs::remove_dir_all(&dir);
    }
}
