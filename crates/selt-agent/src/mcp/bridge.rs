//! Thin, zero-disk-mutation stdio MCP bridge for Selt's Plan Board, sessions, and Web Preview.
//!
//! Invoked via `selt-agent --mcp-bridge` (preferred for auto-injected external CLIs)
//! or `selt mcp-bridge` (PATH alias delegating to the same entry point).
//! Strictly env-only (`SELT_CLI_SOCK` + `SELT_CLI_TOKEN`); never reads `cli-control.json`.

use std::io::{self, BufRead, ErrorKind, Write};
use std::sync::atomic::AtomicBool;
use std::time::Duration;

use selt_shared::external_tools::{find_external_tool, mcp_bridge_instructions};
use selt_shared::project_keys::canonicalize_project_key;
use selt_shared::subagent_wire::WORLDLINE_CANDIDATE_ENV;
use serde_json::{Value, json};

use crate::tools::BuiltinToolDef;
use crate::tools::desktop::{
    DESKTOP_TOOL_NAME, desktop_tool_definition, frame_desktop_output, parse_desktop_request,
    resolve_desktop_engine_binary, run_desktop_with_binary, shutdown_desktop_engine,
};
use crate::tools::handoff::{
    HANDOFF_TOOL_NAME, handoff_tool_definition, parse_handoff_request, verify_provider_credentials,
};
use crate::tools::preview::{
    CliResponseEnvelope, PREVIEW_TOOL_NAME, consume_preview_response, discover_cli_target,
    frame_preview_output, parse_preview_request_with_env, preview_cmd_uses_secret_handle,
    preview_input_schema, preview_request_timeout, send_cli_request,
};
use crate::tools::schedule::{
    SCHEDULE_TOOL_NAME, build_schedule_cli_payload, schedule_tool_definition,
};
use crate::tools::sessions::{MAX_OUTPUT_BYTES, bound_board_read_json, bound_utf8};

const MAX_BRIDGE_LINE_BYTES: usize = 1024 * 1024;
const BRIDGE_CLIENT_TIMEOUT: Duration = Duration::from_secs(28);
const VERIFY_WAIT_BRIDGE_TIMEOUT: Duration = Duration::from_secs(305);
const SUPPORTED_PROTOCOL_VERSIONS: &[&str] = &["2024-11-05", "2025-03-26", "2025-06-18"];
const DEFAULT_PROTOCOL_VERSION: &str = "2025-03-26";

enum LineRead {
    Eof,
    Line(Vec<u8>),
    TooLong,
}

fn read_bounded_line<R: BufRead>(reader: &mut R, max_bytes: usize) -> io::Result<LineRead> {
    let mut out = Vec::new();
    let mut overflowed = false;
    loop {
        let chunk = reader.fill_buf()?;
        if chunk.is_empty() {
            return if overflowed {
                Ok(LineRead::TooLong)
            } else if out.is_empty() {
                Ok(LineRead::Eof)
            } else {
                Ok(LineRead::Line(out))
            };
        }
        if let Some(pos) = chunk.iter().position(|&b| b == b'\n') {
            if !overflowed {
                if out.len().saturating_add(pos) > max_bytes {
                    overflowed = true;
                } else {
                    out.extend_from_slice(&chunk[..pos]);
                }
            }
            reader.consume(pos + 1);
            return if overflowed {
                Ok(LineRead::TooLong)
            } else {
                Ok(LineRead::Line(out))
            };
        }
        let len = chunk.len();
        if !overflowed {
            if out.len().saturating_add(len) > max_bytes {
                overflowed = true;
                out.clear();
            } else {
                out.extend_from_slice(chunk);
            }
        }
        reader.consume(len);
    }
}

fn write_json_line<W: Write>(writer: &mut W, payload: &Value) -> io::Result<()> {
    let encoded = serde_json::to_vec(payload)
        .map_err(|e| io::Error::new(ErrorKind::InvalidData, e.to_string()))?;
    writer.write_all(&encoded)?;
    writer.write_all(b"\n")?;
    writer.flush()
}

fn jsonrpc_ok(id: Value, result: Value) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "result": result,
    })
}

fn jsonrpc_err(id: Value, code: i64, message: impl Into<String>) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": {
            "code": code,
            "message": message.into(),
        },
    })
}

fn mcp_tool_ok(text: String) -> Value {
    json!({
        "content": [{ "type": "text", "text": text }],
        "isError": false,
    })
}

fn mcp_tool_err(text: impl Into<String>) -> Value {
    json!({
        "content": [{ "type": "text", "text": text.into() }],
        "isError": true,
    })
}

struct BridgeScope {
    project_key: Option<String>,
    terminal_id: Option<String>,
    worldline_candidate: bool,
}

impl BridgeScope {
    fn from_env<E: Fn(&str) -> Option<String>>(env_lookup: &E) -> Self {
        let get = |key: &str| {
            env_lookup(key)
                .map(|v| v.trim().to_string())
                .filter(|v| !v.is_empty())
        };
        Self {
            project_key: get("SELT_PROJECT_KEY"),
            terminal_id: get("SELT_TERMINAL_ID"),
            worldline_candidate: get(WORLDLINE_CANDIDATE_ENV).as_deref() == Some("1"),
        }
    }

    fn require_mutating(&self, worldline_msg: &str, unscoped_msg: &str) -> Result<(), String> {
        if self.worldline_candidate {
            return Err(worldline_msg.to_string());
        }
        if self.project_key.is_none() && self.terminal_id.is_none() {
            return Err(unscoped_msg.to_string());
        }
        Ok(())
    }
}

fn builtin_tool_mcp_entry(def: BuiltinToolDef, read_only: bool, open_world: bool) -> Value {
    let desc = def
        .wire_definition
        .get("description")
        .and_then(Value::as_str)
        .unwrap_or(def.name);
    let schema = def
        .wire_definition
        .get("input_schema")
        .cloned()
        .unwrap_or_else(|| json!({ "type": "object" }));
    json!({
        "name": def.name,
        "description": desc,
        "inputSchema": schema,
        "annotations": {
            "readOnlyHint": read_only,
            "openWorldHint": open_world,
        }
    })
}

fn tool_definitions() -> Value {
    let handoff_entry = builtin_tool_mcp_entry(handoff_tool_definition(), false, false);
    let schedule_entry = builtin_tool_mcp_entry(schedule_tool_definition(), false, false);
    let desktop_entry = builtin_tool_mcp_entry(desktop_tool_definition(), false, true);
    json!({
        "tools": [
            {
                "name": "board_read",
                "description": "Read the current project's Selt Plan Board (active peer sessions, open tasks, and shared notes).",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "topic": { "type": "string", "description": "Optional case-insensitive topic substring filter." },
                        "kind": { "type": "string", "enum": ["contract", "decision", "question", "status", "blocker"], "description": "Optional note kind filter." }
                    },
                    "additionalProperties": false
                },
                "annotations": {
                    "readOnlyHint": true,
                    "openWorldHint": false
                }
            },
            {
                "name": "board_post",
                "description": "Post or upsert a shared note on the current project's Selt Plan Board. Named topics upsert case-insensitively (updating a 'contract' note at v2+ automatically broadcasts CONTRACT UPDATED to active peers; use kind='question' to escalate contract ambiguities); 'general' appends.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "topic": { "type": "string", "description": "Note topic (default: 'general')." },
                        "kind": { "type": "string", "enum": ["contract", "decision", "question", "status", "blocker"], "description": "Optional note kind." },
                        "message": { "type": "string", "description": "Note body text." },
                        "broadcast": { "type": "boolean", "description": "Whether to notify active peers (default: true, except kind=status defaults to false). Pass false for passive status notes." },
                        "expected_revision": { "type": "integer", "minimum": 0, "description": "Optional optimistic concurrency revision check (CAS)." },
                        "notify_terminals": { "type": "array", "items": { "type": "string" }, "description": "Optional list of specific terminal IDs to notify instead of broadcasting to all peers." }
                    },
                    "required": ["message"],
                    "additionalProperties": false
                },
                "annotations": {
                    "readOnlyHint": false,
                    "openWorldHint": false
                }
            },
            {
                "name": "sessions_list",
                "description": "List live Selt agent, external CLI, and shell sessions in the current project.",
                "inputSchema": {
                    "type": "object",
                    "properties": {},
                    "additionalProperties": false
                },
                "annotations": {
                    "readOnlyHint": true,
                    "openWorldHint": false
                }
            },
            {
                "name": "sessions_read",
                "description": "Read a Selt agent or live external CLI session transcript in the current project by session_id or live terminal_id (with terminal buffer fallback when an external CLI has no transcript file yet; defaults to the most recent messages; pass offset to paginate and include_tool_results=true to inspect tool outputs).",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "session_id": { "type": "string", "description": "Target session ID (mutually exclusive with terminal_id)." },
                        "terminal_id": { "type": "string", "description": "Target live Selt agent or external CLI terminal ID (mutually exclusive with session_id)." },
                        "limit": { "type": "integer", "minimum": 1, "maximum": 50, "description": "Max messages to return (default 20)." },
                        "offset": { "type": "integer", "minimum": 0, "description": "0-based message index (omit for latest messages)." },
                        "include_tool_results": { "type": "boolean", "description": "Include truncated tool outputs (default false)." }
                    },
                    "additionalProperties": false
                },
                "annotations": {
                    "readOnlyHint": true,
                    "openWorldHint": false
                }
            },
            {
                "name": "sessions_search",
                "description": "Search saved Selt agent session transcripts in the current project for space-separated terms.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "query": { "type": "string", "description": "Space-separated search terms." },
                        "limit": { "type": "integer", "minimum": 1, "maximum": 50, "description": "Max hits to return (default 20)." }
                    },
                    "required": ["query"],
                    "additionalProperties": false
                },
                "annotations": {
                    "readOnlyHint": true,
                    "openWorldHint": false
                }
            },
            {
                "name": "sessions_send",
                "description": "Send a message to a live Selt agent or hook-backed external CLI session (e.g. Claude) in the current project.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "terminal_id": { "type": "string", "description": "Target terminal ID (mutually exclusive with session_id)." },
                        "session_id": { "type": "string", "description": "Target session ID (mutually exclusive with terminal_id)." },
                        "message": { "type": "string", "description": "Message body to send." },
                        "notify_on_done": { "type": "boolean", "description": "Ask to be notified when the target settles (requires an inbox-capable caller)." }
                    },
                    "required": ["message"],
                    "additionalProperties": false
                },
                "annotations": {
                    "readOnlyHint": false,
                    "openWorldHint": false
                }
            },
            {
                "name": "sessions_close",
                "description": "Close a descendant or orphaned session tab in the current project.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "terminal_id": { "type": "string", "description": "Target terminal ID." },
                        "session_id": { "type": "string", "description": "Target session ID." },
                        "force": { "type": "boolean", "description": "Force close even if running or holding unread mail (default: false)." }
                    },
                    "additionalProperties": false
                },
                "annotations": {
                    "readOnlyHint": false,
                    "openWorldHint": false
                }
            },
            handoff_entry,
            {
                "name": PREVIEW_TOOL_NAME,
                "description": "Control Selt's isolated Web Preview pane (open, status, reload, screenshot, snapshot, click, drag, batch, fill, type, press, wait, select_option, get, scroll, hover, back, forward, logs, viewport, handoff, close). Prefer action='batch' for multi-step UI flows with adaptive settle and observe='delta'|'screenshot'. action='open' reuses an open project tab by default (pass new_tab=true to keep existing tabs). Close unneeded tabs when done.",
                "inputSchema": preview_input_schema(),
                "annotations": {
                    "readOnlyHint": false,
                    "openWorldHint": true
                }
            },
            {
                "name": "board_delete",
                "description": "Delete a shared note from the current project's Selt Plan Board by note_id or topic.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "note_id": { "type": "string", "description": "Exact note ID to delete." },
                        "topic": { "type": "string", "description": "Topic name to delete (case-insensitive)." }
                    },
                    "additionalProperties": false
                },
                "annotations": { "readOnlyHint": false, "openWorldHint": false }
            },
            {
                "name": "plan_add",
                "description": "Add (or replace) structured DAG tasks on the current project's Selt Plan Board.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "tasks": {
                            "type": "array",
                            "minItems": 1,
                            "items": {
                                "type": "object",
                                "properties": {
                                    "text": { "type": "string", "description": "Task description." },
                                    "id": { "type": "string", "description": "Optional stable DAG task ID." },
                                    "paths": { "type": "array", "items": { "type": "string" }, "description": "Optional file/directory paths this task owns." },
                                    "depends_on": { "type": "array", "items": { "type": "string" }, "description": "Optional prerequisite task IDs." },
                                    "invariants": { "type": "array", "items": { "type": "string" }, "description": "Optional concrete invariants (1..=8) that must hold before review/done; surfaced on claim, dispatch, review, and reopen." },
                                    "model": { "type": "string", "description": "Optional preferred model for dispatch." },
                                    "reviewer_target": { "type": "string", "enum": ["agent", "claude", "codex", "grok", "gemini", "agy", "muse"], "description": "Optional distinct reviewer runtime/CLI target; auto-routes/spawns a cross-model reviewer tab on plan_submit_review." },
                                    "reviewer_model": { "type": "string", "description": "Optional preferred model for the cross-model reviewer tab." }
                                },
                                "required": ["text"],
                                "additionalProperties": false
                            }
                        },
                        "replace": { "type": "boolean", "description": "Replace existing non-external tasks instead of appending (default: false)." }
                    },
                    "required": ["tasks"],
                    "additionalProperties": false
                },
                "annotations": { "readOnlyHint": false, "openWorldHint": false }
            },
            {
                "name": "plan_claim",
                "description": "Claim a specific pending Plan Board task (acquiring its file claims and returning published contracts).",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "task_id": { "type": "string", "description": "Task DAG ID." },
                        "task_index": { "type": "integer", "minimum": 0, "description": "0-based task index." },
                        "task_text": { "type": "string", "description": "Task text substring." }
                    },
                    "additionalProperties": false
                },
                "annotations": { "readOnlyHint": false, "openWorldHint": false }
            },
            {
                "name": "plan_claim_next",
                "description": "Claim the next ready, unclaimed Plan Board DAG task (returns contracts or blocking dependencies).",
                "inputSchema": {
                    "type": "object",
                    "properties": {},
                    "additionalProperties": false
                },
                "annotations": { "readOnlyHint": false, "openWorldHint": false }
            },
            {
                "name": "plan_wait",
                "description": "Enter StandBy waiting on Plan Board task IDs with fan-in mode ('all' or 'any') and target ('done' or 'review'); suppresses redundant intermediate sibling wakes and wakes once with a consolidated summary (or early on blocked/failed tasks).",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "task_ids": { "type": "array", "items": { "type": "string" }, "minItems": 1, "description": "Task IDs to wait on (1..=8)." },
                        "mode": { "type": "string", "enum": ["all", "any"], "description": "Batch fan-in mode: 'all' (default) waits for every task; 'any' wakes on the first satisfied task." },
                        "until": { "type": "string", "enum": ["done", "review"], "description": "Target state: 'done' (default) or 'review' (satisfies on review or done; use after parallel worker dispatch)." },
                        "reason": { "type": "string", "description": "Optional human-readable wait reason." }
                    },
                    "required": ["task_ids"],
                    "additionalProperties": false
                },
                "annotations": { "readOnlyHint": false, "openWorldHint": false }
            },
            {
                "name": "plan_submit_review",
                "description": "Submit a claimed Plan Board task for review, releasing its file claims, attaching host-verified evidence (modified files, observed shell checks, unverified-edit warning, and review round), and optionally notifying a reviewer session.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "task_id": { "type": "string" },
                        "task_index": { "type": "integer", "minimum": 0 },
                        "task_text": { "type": "string" },
                        "reviewer_terminal_id": { "type": "string", "description": "Optional peer terminal ID to notify for review." },
                        "summary": { "type": "string", "description": "Short review summary." },
                        "message": { "type": "string", "description": "Alias for summary." }
                    },
                    "additionalProperties": false
                },
                "annotations": { "readOnlyHint": false, "openWorldHint": false }
            },
            {
                "name": "plan_complete",
                "description": "Mark a Plan Board task done, reopen it with reviewer feedback (atomically re-acquiring file claims, re-arming settle wake notification, and notifying the owning worker in one call), or mark it blocked; wakes waiting peers on done.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "task_id": { "type": "string" },
                        "task_index": { "type": "integer", "minimum": 0 },
                        "task_text": { "type": "string" },
                        "outcome": { "type": "string", "enum": ["done", "reopen", "blocked"], "description": "Task transition outcome (default: done)." },
                        "reason": { "type": "string", "description": "Optional reason (required/helpful for blocked)." },
                        "message": { "type": "string", "description": "Feedback message delivered to the owning worker tab when outcome='reopen' (no separate sessions_send needed)." },
                        "notify_on_done": { "type": "boolean", "description": "When outcome='reopen' with message, re-arm settle wake notification for this reviewer (default: true)." }
                    },
                    "additionalProperties": false
                },
                "annotations": { "readOnlyHint": false, "openWorldHint": false }
            },
            {
                "name": "plan_dispatch",
                "description": "Dispatch one Plan Board task (by selector) or the next non-overlapping ready batch as live worker tab(s) using Selt agent or an external CLI.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "target": { "type": "string", "enum": ["agent", "claude", "codex", "grok", "gemini", "agy", "muse"], "description": "Worker runtime target (defaults to Plan Board target setting)." },
                        "task_id": { "type": "string", "description": "Optional single task ID to dispatch (omit to dispatch a ready batch)." },
                        "task_index": { "type": "integer", "minimum": 0, "description": "Optional 0-based task index." },
                        "task_text": { "type": "string", "description": "Optional task text." },
                        "model": { "type": "string", "description": "Optional model override for dispatched worker(s)." },
                        "effort": { "type": "string", "enum": ["off", "low", "medium", "high", "max"], "description": "Optional reasoning effort override." },
                        "focus": { "type": "boolean", "description": "Whether to focus the spawned tab (default: false)." }
                    },
                    "additionalProperties": false
                },
                "annotations": { "readOnlyHint": false, "openWorldHint": false }
            },
            {
                "name": "claims_list",
                "description": "List active project file/directory ownership claims held by live sessions.",
                "inputSchema": {
                    "type": "object",
                    "properties": {},
                    "additionalProperties": false
                },
                "annotations": { "readOnlyHint": true, "openWorldHint": false }
            },
            {
                "name": "claims_acquire",
                "description": "Acquire exclusive project file/directory ownership claims for this session before editing.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "paths": { "type": "array", "items": { "type": "string" }, "minItems": 1, "description": "Relative file or directory paths to claim." },
                        "reason": { "type": "string", "description": "Optional claim reason." }
                    },
                    "required": ["paths"],
                    "additionalProperties": false
                },
                "annotations": { "readOnlyHint": false, "openWorldHint": false }
            },
            {
                "name": "claims_release",
                "description": "Release project file/directory claims held by this session (omit paths to release all).",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "paths": { "type": "array", "items": { "type": "string" }, "description": "Optional specific paths to release; omit to release all." }
                    },
                    "additionalProperties": false
                },
                "annotations": { "readOnlyHint": false, "openWorldHint": false }
            },
            {
                "name": "inbox_read",
                "description": "Read (and optionally drain) unread peer messages, Plan Board broadcasts, handoff completions, and task-unblocked notifications queued for this session.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "drain": { "type": "boolean", "description": "Consume messages after reading (default: true). Pass false to peek without draining." }
                    },
                    "additionalProperties": false
                },
                "annotations": { "readOnlyHint": false, "openWorldHint": false }
            },
            {
                "name": "open",
                "description": "Open a file (optionally at line and column) or project directory in the Selt desktop editor.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "path": { "type": "string", "minLength": 1, "description": "Absolute or workspace-relative file or directory path." },
                        "line": { "type": "integer", "minimum": 1, "description": "Optional 1-based line number to jump to." },
                        "col": { "type": "integer", "minimum": 1, "description": "Optional 1-based column number (default: 1)." },
                        "no_focus": { "type": "boolean", "description": "Open without stealing focus from the current pane (default: false)." }
                    },
                    "required": ["path"],
                    "additionalProperties": false
                },
                "annotations": { "readOnlyHint": false, "openWorldHint": false }
            },
            {
                "name": "verify",
                "description": "Run Selt's configured Verify checks for the active terminal (optionally waiting up to 5 minutes for completion).",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "wait": { "type": "boolean", "description": "Wait for Verify to finish before returning (default: false)." },
                        "json": { "type": "boolean", "description": "Return structured Verify status JSON (default: true)." }
                    },
                    "additionalProperties": false
                },
                "annotations": { "readOnlyHint": false, "openWorldHint": false }
            },
            {
                "name": "attention",
                "description": "List active attention items across open Selt projects (blocked runs, failed checks, pending approvals, missed schedules).",
                "inputSchema": {
                    "type": "object",
                    "properties": {},
                    "additionalProperties": false
                },
                "annotations": { "readOnlyHint": true, "openWorldHint": false }
            },
            schedule_entry,
            desktop_entry
        ]
    })
}

fn non_empty_trimmed(val: Option<&Value>) -> Option<&str> {
    val.and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

fn parse_opt_string<'a>(args: &'a Value, field: &str) -> Result<Option<&'a str>, String> {
    match args.get(field) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) => {
            let trimmed = s.trim();
            Ok((!trimmed.is_empty()).then_some(trimmed))
        }
        Some(_) => Err(format!("'{field}' must be a string")),
    }
}

fn parse_opt_u64(args: &Value, field: &str) -> Result<Option<u64>, String> {
    match args.get(field) {
        None | Some(Value::Null) => Ok(None),
        Some(v) => v
            .as_u64()
            .map(Some)
            .ok_or_else(|| format!("'{field}' must be a non-negative integer")),
    }
}

fn parse_opt_bool(args: &Value, field: &str) -> Result<Option<bool>, String> {
    match args.get(field) {
        None | Some(Value::Null) => Ok(None),
        Some(v) => v
            .as_bool()
            .map(Some)
            .ok_or_else(|| format!("'{field}' must be a boolean")),
    }
}

fn parse_opt_string_array(args: &Value, field: &str) -> Result<Option<Vec<String>>, String> {
    match args.get(field) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Array(arr)) => {
            let mut out = Vec::with_capacity(arr.len());
            for item in arr {
                let Some(s) = item.as_str().map(str::trim).filter(|s| !s.is_empty()) else {
                    return Err(format!("'{field}' must be an array of non-empty strings"));
                };
                out.push(s.to_string());
            }
            Ok(Some(out))
        }
        Some(_) => Err(format!("'{field}' must be an array of strings")),
    }
}

fn insert_plan_task_selector(
    cmd: &mut serde_json::Map<String, Value>,
    args: &Value,
    tool_name: &str,
    required: bool,
) -> Result<(), String> {
    let task_id = parse_opt_string(args, "task_id")?;
    let task_index = parse_opt_u64(args, "task_index")?;
    let task_text = parse_opt_string(args, "task_text")?;
    if required && task_id.is_none() && task_index.is_none() && task_text.is_none() {
        return Err(format!(
            "{tool_name} requires one of task_id, task_index, or task_text"
        ));
    }
    if let Some(id) = task_id {
        cmd.insert("taskId".into(), json!(id));
    }
    if let Some(idx) = task_index {
        cmd.insert("taskIndex".into(), json!(idx));
    }
    if let Some(t) = task_text {
        cmd.insert("taskText".into(), json!(t));
    }
    Ok(())
}

fn build_tool_command<E: Fn(&str) -> Option<String>>(
    tool_name: &str,
    args: &Value,
    env_lookup: &E,
) -> Result<Value, String> {
    let scope = BridgeScope::from_env(env_lookup);
    let is_schedule_list = tool_name == SCHEDULE_TOOL_NAME
        && args
            .get("action")
            .and_then(Value::as_str)
            .map(str::trim)
            .is_some_and(|a| a.eq_ignore_ascii_case("list"));
    let is_mutating = find_external_tool(tool_name).is_some_and(|spec| spec.mutating)
        && !(tool_name == SCHEDULE_TOOL_NAME && is_schedule_list);
    if is_mutating {
        scope.require_mutating(
            "Cannot mutate the Plan Board or sibling sessions from an isolated Worldline candidate terminal.",
            "Refusing unscoped mutating tool call: missing SELT_PROJECT_KEY and SELT_TERMINAL_ID.",
        )?;
    }
    let project_key = scope.project_key;
    let terminal_id = scope.terminal_id;
    let worldline_candidate = scope.worldline_candidate;

    let mut cmd = serde_json::Map::new();
    match tool_name {
        "board_read" => {
            cmd.insert("type".into(), json!("plan_board_read"));
            if let Some(topic) = parse_opt_string(args, "topic")? {
                cmd.insert("topic".into(), json!(topic));
            }
            if let Some(kind) = parse_opt_string(args, "kind")? {
                cmd.insert("kind".into(), json!(kind));
            }
        }
        "board_post" => {
            let Some(message) = parse_opt_string(args, "message")? else {
                return Err("board_post requires non-empty 'message'".to_string());
            };
            let topic = parse_opt_string(args, "topic")?.unwrap_or("general");
            let kind_arg = parse_opt_string(args, "kind")?;
            let broadcast = parse_opt_bool(args, "broadcast")?
                .unwrap_or(!kind_arg.is_some_and(|k| k.eq_ignore_ascii_case("status")));
            cmd.insert("type".into(), json!("plan_board_post"));
            cmd.insert("topic".into(), json!(topic));
            cmd.insert("message".into(), json!(message));
            cmd.insert("broadcast".into(), json!(broadcast));
            if let Some(kind) = kind_arg {
                cmd.insert("kind".into(), json!(kind));
            }
            if let Some(rev) = parse_opt_u64(args, "expected_revision")? {
                cmd.insert("expectedRevision".into(), json!(rev));
            }
            if let Some(clean) = parse_opt_string_array(args, "notify_terminals")?
                && !clean.is_empty()
            {
                cmd.insert("notifyTerminals".into(), json!(clean));
            }
            // Deliberately omit `hop` so broadcast:false stays uncounted and broadcast:true
            // lets the host stamp from `external_no_progress_hops`.
        }
        "board_delete" => {
            let note_id = parse_opt_string(args, "note_id")?;
            let topic = parse_opt_string(args, "topic")?;
            if note_id.is_none() && topic.is_none() {
                return Err("board_delete requires either note_id or topic".to_string());
            }
            cmd.insert("type".into(), json!("plan_board_delete"));
            if let Some(id) = note_id {
                cmd.insert("noteId".into(), json!(id));
            }
            if let Some(t) = topic {
                cmd.insert("topic".into(), json!(t));
            }
        }
        "plan_add" => {
            let Some(tasks) = args.get("tasks").and_then(Value::as_array) else {
                return Err("plan_add requires a non-empty 'tasks' array".to_string());
            };
            if tasks.is_empty() {
                return Err("plan_add requires at least one task".to_string());
            }
            cmd.insert("type".into(), json!("plan_task_add"));
            cmd.insert("tasks".into(), Value::Array(tasks.clone()));
            if let Some(replace) = parse_opt_bool(args, "replace")? {
                cmd.insert("replace".into(), json!(replace));
            }
        }
        "plan_claim" => {
            cmd.insert("type".into(), json!("plan_task_claim"));
            insert_plan_task_selector(&mut cmd, args, "plan_claim", true)?;
        }
        "plan_claim_next" => {
            cmd.insert("type".into(), json!("plan_task_claim_next"));
        }
        "plan_wait" => {
            let Some(ids) = parse_opt_string_array(args, "task_ids")? else {
                return Err("plan_wait requires a non-empty 'task_ids' array".to_string());
            };
            if ids.is_empty() {
                return Err("plan_wait requires at least one task_id".to_string());
            }
            cmd.insert("type".into(), json!("plan_task_wait"));
            cmd.insert("taskIds".into(), json!(ids));
            if let Some(mode) = parse_opt_string(args, "mode")? {
                let norm = mode.to_ascii_lowercase();
                if !matches!(norm.as_str(), "all" | "any") {
                    return Err(format!("Invalid 'mode' '{mode}' (expected all or any)"));
                }
                cmd.insert("mode".into(), json!(norm));
            }
            if let Some(until) = parse_opt_string(args, "until")? {
                let norm = until.to_ascii_lowercase();
                if !matches!(norm.as_str(), "done" | "review") {
                    return Err(format!(
                        "Invalid 'until' '{until}' (expected done or review)"
                    ));
                }
                cmd.insert("until".into(), json!(norm));
            }
            if let Some(reason) = parse_opt_string(args, "reason")? {
                cmd.insert("reason".into(), json!(reason));
            }
        }
        "plan_submit_review" => {
            cmd.insert("type".into(), json!("plan_task_submit_review"));
            insert_plan_task_selector(&mut cmd, args, "plan_submit_review", true)?;
            if let Some(rtid) = parse_opt_string(args, "reviewer_terminal_id")? {
                cmd.insert("reviewerTerminalId".into(), json!(rtid));
            }
            let summary = match parse_opt_string(args, "summary")? {
                Some(s) => Some(s),
                None => parse_opt_string(args, "message")?,
            };
            if let Some(s) = summary {
                cmd.insert("summary".into(), json!(s));
            }
        }
        "plan_complete" => {
            cmd.insert("type".into(), json!("plan_task_complete"));
            insert_plan_task_selector(&mut cmd, args, "plan_complete", true)?;
            if let Some(o) = parse_opt_string(args, "outcome")? {
                cmd.insert("outcome".into(), json!(o));
            }
            if let Some(r) = parse_opt_string(args, "reason")? {
                cmd.insert("reason".into(), json!(r));
            }
            if let Some(m) = parse_opt_string(args, "message")? {
                cmd.insert("message".into(), json!(m));
            }
            if let Some(notify) = parse_opt_bool(args, "notify_on_done")? {
                cmd.insert("notifyOnDone".into(), json!(notify));
            }
        }
        "plan_dispatch" => {
            cmd.insert("type".into(), json!("plan_task_dispatch"));
            if let Some(t) = parse_opt_string(args, "target")? {
                cmd.insert("target".into(), json!(t));
            }
            insert_plan_task_selector(&mut cmd, args, "plan_dispatch", false)?;
            if let Some(m) = parse_opt_string(args, "model")? {
                cmd.insert("model".into(), json!(m));
            }
            if let Some(e) = parse_opt_string(args, "effort")? {
                let norm = e.to_ascii_lowercase();
                if !matches!(norm.as_str(), "off" | "low" | "medium" | "high" | "max") {
                    return Err(format!(
                        "Invalid 'effort' '{e}' (expected off, low, medium, high, or max)"
                    ));
                }
                cmd.insert("effort".into(), json!(norm));
            }
            if let Some(f) = parse_opt_bool(args, "focus")? {
                cmd.insert("focus".into(), json!(f));
            }
        }
        "claims_list" => {
            cmd.insert("type".into(), json!("claims_list"));
        }
        "claims_acquire" => {
            let Some(paths) = parse_opt_string_array(args, "paths")? else {
                return Err("claims_acquire requires a non-empty 'paths' array".to_string());
            };
            if paths.is_empty() {
                return Err("claims_acquire requires at least one path".to_string());
            }
            cmd.insert("type".into(), json!("claims_acquire"));
            cmd.insert("paths".into(), json!(paths));
            if let Some(r) = parse_opt_string(args, "reason")? {
                cmd.insert("reason".into(), json!(r));
            }
        }
        "claims_release" => {
            cmd.insert("type".into(), json!("claims_release"));
            if let Some(paths) = parse_opt_string_array(args, "paths")? {
                cmd.insert("paths".into(), json!(paths));
            }
        }
        "inbox_read" => {
            cmd.insert("type".into(), json!("inbox_read"));
            let drain = parse_opt_bool(args, "drain")?.unwrap_or(true);
            cmd.insert("drain".into(), json!(drain));
        }
        "sessions_list" => {
            cmd.insert("type".into(), json!("session_list_live"));
        }
        "sessions_read" => {
            let target_tid = non_empty_trimmed(args.get("terminal_id"));
            let target_sid = non_empty_trimmed(args.get("session_id"));
            match (target_tid, target_sid) {
                (Some(_), Some(_)) => {
                    return Err("Specify either terminal_id or session_id, not both".to_string());
                }
                (None, None) => {
                    return Err(
                        "sessions_read requires either terminal_id or session_id".to_string()
                    );
                }
                (Some(tid), None) => {
                    cmd.insert("targetTerminalId".into(), json!(tid));
                }
                (None, Some(sid)) => {
                    cmd.insert("targetSessionId".into(), json!(sid));
                }
            }
            cmd.insert("type".into(), json!("session_read"));
            if let Some(limit) = args.get("limit").and_then(Value::as_u64) {
                cmd.insert("limit".into(), json!(limit));
            }
            if let Some(offset) = args.get("offset").and_then(Value::as_u64) {
                cmd.insert("offset".into(), json!(offset));
            }
            if let Some(inc) = args.get("include_tool_results").and_then(Value::as_bool) {
                cmd.insert("includeToolResults".into(), json!(inc));
            }
            if worldline_candidate {
                cmd.insert("worldlineCandidate".into(), json!(true));
            }
        }
        "sessions_search" => {
            let Some(query) = non_empty_trimmed(args.get("query")) else {
                return Err("sessions_search requires non-empty 'query'".to_string());
            };
            cmd.insert("type".into(), json!("session_search"));
            cmd.insert("query".into(), json!(query));
            if let Some(limit) = args.get("limit").and_then(Value::as_u64) {
                cmd.insert("limit".into(), json!(limit));
            }
        }
        "sessions_send" => {
            let Some(message) = non_empty_trimmed(args.get("message")) else {
                return Err("sessions_send requires non-empty 'message'".to_string());
            };
            let target_tid = non_empty_trimmed(args.get("terminal_id"));
            let target_sid = non_empty_trimmed(args.get("session_id"));
            match (target_tid, target_sid) {
                (Some(_), Some(_)) => {
                    return Err("Specify either terminal_id or session_id, not both".to_string());
                }
                (None, None) => {
                    return Err(
                        "sessions_send requires either terminal_id or session_id".to_string()
                    );
                }
                (Some(tid), None) => {
                    cmd.insert("targetTerminalId".into(), json!(tid));
                }
                (None, Some(sid)) => {
                    cmd.insert("targetSessionId".into(), json!(sid));
                }
            }
            cmd.insert("type".into(), json!("session_send"));
            cmd.insert("message".into(), json!(message));
            if let Some(notify) = args.get("notify_on_done").and_then(Value::as_bool) {
                cmd.insert("notifyOnDone".into(), json!(notify));
            }
        }
        "sessions_close" => {
            let target_tid = non_empty_trimmed(args.get("terminal_id"));
            let target_sid = non_empty_trimmed(args.get("session_id"));
            if target_tid.is_none() && target_sid.is_none() {
                return Err(
                    "sessions_close requires at least one of terminal_id or session_id".to_string(),
                );
            }
            cmd.insert("type".into(), json!("session_close"));
            cmd.insert(
                "force".into(),
                json!(args.get("force").and_then(Value::as_bool).unwrap_or(false)),
            );
            if let Some(tid) = target_tid {
                cmd.insert("targetTerminalId".into(), json!(tid));
            }
            if let Some(sid) = target_sid {
                cmd.insert("targetSessionId".into(), json!(sid));
            }
        }
        HANDOFF_TOOL_NAME => {
            let req = parse_handoff_request(args, None)?;
            if req.target == "agent" {
                verify_provider_credentials(req.provider.as_deref(), None)?;
            }
            cmd.insert("type".into(), json!("handoff"));
            cmd.insert("target".into(), json!(req.target));
            cmd.insert("prompt".into(), json!(req.prompt));
            cmd.insert("focus".into(), json!(req.focus));
            cmd.insert("notifyParent".into(), json!(req.notify_parent));
            if let Ok(cwd) = std::env::current_dir() {
                cmd.insert("cwd".into(), json!(cwd.to_string_lossy().to_string()));
            }
            if let Some(p) = req.provider {
                cmd.insert("provider".into(), json!(p));
            }
            if let Some(m) = req.model {
                cmd.insert("model".into(), json!(m));
            }
            if let Some(e) = req.effort {
                cmd.insert("effort".into(), json!(e));
            }
            if let Some(t) = req.title {
                cmd.insert("title".into(), json!(t));
            }
            if !req.paths.is_empty() {
                cmd.insert("paths".into(), json!(req.paths));
            }
        }
        "open" => {
            let Some(raw_path) = parse_opt_string(args, "path")? else {
                return Err("open requires non-empty 'path'".to_string());
            };
            let line = parse_opt_u64(args, "line")?;
            if line == Some(0) {
                return Err("'line' must be >= 1".to_string());
            }
            let col = parse_opt_u64(args, "col")?;
            if col == Some(0) {
                return Err("'col' must be >= 1".to_string());
            }
            let no_focus = parse_opt_bool(args, "no_focus")?;
            let expanded = selt_shared::expand_tilde_path(raw_path);
            let abs = if expanded.is_absolute() {
                expanded
            } else if let Ok(dir) = std::env::current_dir() {
                dir.join(expanded)
            } else {
                expanded
            };
            cmd.insert("type".into(), json!("open"));
            cmd.insert("path".into(), json!(abs.to_string_lossy().to_string()));
            if let Some(l) = line {
                cmd.insert("line".into(), json!(l));
            }
            if let Some(c) = col {
                cmd.insert("col".into(), json!(c));
            }
            if let Some(nf) = no_focus {
                cmd.insert("noFocus".into(), json!(nf));
            }
        }
        "verify" => {
            let wait = parse_opt_bool(args, "wait")?.unwrap_or(false);
            let want_json = parse_opt_bool(args, "json")?.unwrap_or(true);
            cmd.insert("type".into(), json!("verify"));
            cmd.insert("wait".into(), json!(wait));
            cmd.insert("json".into(), json!(want_json));
        }
        "attention" => {
            cmd.insert("type".into(), json!("attention"));
        }
        SCHEDULE_TOOL_NAME => {
            let cwd = std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from("."));
            let (_, payload) = build_schedule_cli_payload(args, &cwd)?;
            if let Value::Object(mut map) = payload {
                // Strip process-env terminalId so canonical scope is stamped strictly from `env_lookup`.
                map.remove("terminalId");
                cmd = map;
            }
        }
        other => return Err(format!("Unknown tool: {other}")),
    }

    if let Some(pk) = project_key {
        cmd.insert("projectKey".into(), json!(canonicalize_project_key(&pk)));
    }
    if let Some(tid) = terminal_id {
        cmd.insert("terminalId".into(), json!(tid));
        cmd.insert("sourceTerminalId".into(), json!(tid));
    }
    Ok(Value::Object(cmd))
}

fn handle_preview_tool_call<E, D>(args: &Value, env_lookup: &E, dispatch: &D) -> Value
where
    E: Fn(&str) -> Option<String>,
    D: Fn(&Value, Duration) -> Result<CliResponseEnvelope, String>,
{
    let scope = BridgeScope::from_env(env_lookup);
    if let Err(err) = scope.require_mutating(
        "Cannot control Web Preview from an isolated Worldline candidate terminal.",
        "Refusing unscoped preview tool call: missing SELT_PROJECT_KEY and SELT_TERMINAL_ID.",
    ) {
        return mcp_tool_err(err);
    }
    let mut cmd = match parse_preview_request_with_env(args, env_lookup) {
        Ok(c) => c,
        Err(err) => return mcp_tool_err(err),
    };
    let action = cmd
        .get("action")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    if preview_cmd_uses_secret_handle(&action, &cmd) {
        return mcp_tool_err(
            "Vaulted {{secret:...}} handles are not supported via the external CLI MCP bridge.",
        );
    }
    if let Some(obj) = cmd.as_object_mut() {
        if let Some(pk) = obj
            .get("projectId")
            .and_then(Value::as_str)
            .map(canonicalize_project_key)
        {
            obj.insert("projectId".into(), json!(pk));
        }
        if let Some(tid) = env_lookup("SELT_TERMINAL_ID") {
            let trimmed = tid.trim();
            if !trimmed.is_empty() {
                obj.insert("terminalId".into(), json!(trimmed));
            }
        }
        if let Ok(cwd) = std::env::current_dir() {
            obj.insert("cwd".into(), json!(cwd.to_string_lossy().to_string()));
        }
        obj.insert("mcpBridge".into(), json!(true));
    }

    let timeout = preview_request_timeout(&action, &cmd);
    match dispatch(&cmd, timeout) {
        Ok(resp) => {
            let consumed = consume_preview_response(&action, resp, None);
            let mut content = vec![json!({
                "type": "text",
                "text": frame_preview_output(&consumed.text),
            })];
            if let Some(encoded) = consumed.screenshot {
                content.push(json!({
                    "type": "image",
                    "data": encoded.data_base64,
                    "mimeType": encoded.media_type,
                }));
            }
            json!({
                "content": content,
                "isError": consumed.is_error,
            })
        }
        Err(err) => mcp_tool_err(err),
    }
}

fn handle_desktop_tool_call<E>(args: &Value, env_lookup: &E) -> Value
where
    E: Fn(&str) -> Option<String>,
{
    let scope = BridgeScope::from_env(env_lookup);
    if let Err(err) = scope.require_mutating(
        "Cannot run desktop Computer Use from an isolated Worldline candidate terminal.",
        "Refusing unscoped desktop tool call: missing SELT_PROJECT_KEY and SELT_TERMINAL_ID.",
    ) {
        return mcp_tool_err(err);
    }
    let req = match parse_desktop_request(args) {
        Ok(r) => r,
        Err(err) => return mcp_tool_err(err),
    };
    let Some(bin) = resolve_desktop_engine_binary() else {
        return mcp_tool_err(
            "'selt-desktop-engine' binary is unavailable on this host (Desktop Computer Use requires macOS or SELT_DESKTOP_ENGINE_BIN).",
        );
    };
    let mock = env_lookup("SELT_DESKTOP_MOCK")
        .map(|v| v.trim().to_string())
        .is_some_and(|v| v == "1" || v.eq_ignore_ascii_case("true"));
    let cancel = AtomicBool::new(false);
    let res = run_desktop_with_binary(&bin, mock, req, &cancel);
    let mut content = vec![json!({
        "type": "text",
        "text": frame_desktop_output(&res.content),
    })];
    for img in res.images {
        if let (Some(data), Some(mime)) = (
            img.pointer("/source/data").and_then(Value::as_str),
            img.pointer("/source/media_type").and_then(Value::as_str),
        ) {
            content.push(json!({
                "type": "image",
                "data": data,
                "mimeType": mime,
            }));
        }
    }
    json!({
        "content": content,
        "isError": res.is_error,
    })
}

fn handle_tool_call<E, D>(params: Option<&Value>, env_lookup: &E, dispatch: &D) -> Value
where
    E: Fn(&str) -> Option<String>,
    D: Fn(&Value, Duration) -> Result<CliResponseEnvelope, String>,
{
    let Some(name) = params.and_then(|p| p.get("name")).and_then(Value::as_str) else {
        return mcp_tool_err("tools/call missing tool name");
    };
    let empty_args = json!({});
    let args = params
        .and_then(|p| p.get("arguments"))
        .unwrap_or(&empty_args);
    if name == PREVIEW_TOOL_NAME {
        return handle_preview_tool_call(args, env_lookup, dispatch);
    }
    if name == DESKTOP_TOOL_NAME {
        return handle_desktop_tool_call(args, env_lookup);
    }
    let cmd = match build_tool_command(name, args, env_lookup) {
        Ok(c) => c,
        Err(err) => return mcp_tool_err(err),
    };
    let timeout = if name == "verify" && cmd.get("wait").and_then(Value::as_bool) == Some(true) {
        VERIFY_WAIT_BRIDGE_TIMEOUT
    } else {
        BRIDGE_CLIENT_TIMEOUT
    };
    match dispatch(&cmd, timeout) {
        Ok(resp) if resp.ok => {
            let text = if matches!(
                name,
                HANDOFF_TOOL_NAME
                    | "plan_claim"
                    | "plan_claim_next"
                    | SCHEDULE_TOOL_NAME
                    | "attention"
            ) {
                let msg = resp.message.unwrap_or_else(|| "ok".to_string());
                match resp.data {
                    Some(data) => bound_utf8(
                        &format!(
                            "{msg}\n{}",
                            serde_json::to_string(&data).unwrap_or_else(|_| data.to_string())
                        ),
                        MAX_OUTPUT_BYTES,
                    ),
                    None => bound_utf8(&msg, MAX_OUTPUT_BYTES),
                }
            } else if name == "inbox_read" {
                let formatted = resp
                    .data
                    .as_ref()
                    .and_then(|d| d.get("formatted"))
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty());
                match formatted {
                    Some(text) => bound_utf8(text, MAX_OUTPUT_BYTES),
                    None => resp
                        .message
                        .unwrap_or_else(|| "Inbox is empty.".to_string()),
                }
            } else if name == "board_read" {
                let raw = resp
                    .data
                    .as_ref()
                    .map(|d| serde_json::to_string(d).unwrap_or_default())
                    .unwrap_or_else(|| "{}".to_string());
                bound_board_read_json(&raw, MAX_OUTPUT_BYTES)
            } else if name == "sessions_read"
                && let Some(transcript) = resp
                    .data
                    .as_ref()
                    .and_then(|d| d.get("text"))
                    .and_then(Value::as_str)
            {
                bound_utf8(transcript, MAX_OUTPUT_BYTES)
            } else if let Some(data) = resp.data {
                let raw = serde_json::to_string(&data).unwrap_or_else(|_| data.to_string());
                bound_utf8(&raw, MAX_OUTPUT_BYTES)
            } else {
                resp.message.unwrap_or_else(|| "ok".to_string())
            };
            mcp_tool_ok(text)
        }
        Ok(resp) => {
            let err = resp
                .error
                .or(resp.message)
                .unwrap_or_else(|| format!("{name} failed (exit {})", resp.exit_code));
            mcp_tool_err(err)
        }
        Err(err) => mcp_tool_err(err),
    }
}

fn handle_request<E, D>(req: &Value, env_lookup: &E, dispatch: &D) -> Option<Value>
where
    E: Fn(&str) -> Option<String>,
    D: Fn(&Value, Duration) -> Result<CliResponseEnvelope, String>,
{
    let Some(obj) = req.as_object() else {
        return Some(jsonrpc_err(Value::Null, -32600, "Invalid Request"));
    };
    // Notifications omit `id` and must never receive a response.
    let id = obj.get("id").cloned()?;
    let Some(method) = obj.get("method").and_then(Value::as_str) else {
        return Some(jsonrpc_err(id, -32600, "Invalid Request: missing method"));
    };
    let params = obj.get("params");
    match method {
        "initialize" => {
            let requested = params
                .and_then(|p| p.get("protocolVersion"))
                .and_then(Value::as_str);
            let negotiated = requested
                .filter(|v| SUPPORTED_PROTOCOL_VERSIONS.contains(v))
                .unwrap_or(DEFAULT_PROTOCOL_VERSION);
            Some(jsonrpc_ok(
                id,
                json!({
                    "protocolVersion": negotiated,
                    "capabilities": { "tools": {} },
                    "serverInfo": {
                        "name": "selt",
                        "version": env!("CARGO_PKG_VERSION"),
                    },
                    "instructions": mcp_bridge_instructions(),
                }),
            ))
        }
        "ping" => Some(jsonrpc_ok(id, json!({}))),
        "tools/list" => Some(jsonrpc_ok(id, tool_definitions())),
        "tools/call" => Some(jsonrpc_ok(
            id,
            handle_tool_call(params, env_lookup, dispatch),
        )),
        _ => Some(jsonrpc_err(
            id,
            -32601,
            format!("Method not found: {method}"),
        )),
    }
}

/// Core testable stdio MCP loop. Exits `0` on stdin EOF or stdout `BrokenPipe`.
pub fn run_mcp_bridge_io<R, W, E, D>(
    mut reader: R,
    mut writer: W,
    env_lookup: E,
    dispatch: D,
) -> i32
where
    R: BufRead,
    W: Write,
    E: Fn(&str) -> Option<String>,
    D: Fn(&Value, Duration) -> Result<CliResponseEnvelope, String>,
{
    loop {
        let line = match read_bounded_line(&mut reader, MAX_BRIDGE_LINE_BYTES) {
            Ok(LineRead::Eof) => return 0,
            Ok(LineRead::TooLong) => {
                let err = jsonrpc_err(
                    Value::Null,
                    -32600,
                    format!("Request exceeds {MAX_BRIDGE_LINE_BYTES} bytes"),
                );
                if let Err(e) = write_json_line(&mut writer, &err) {
                    return if e.kind() == ErrorKind::BrokenPipe {
                        0
                    } else {
                        1
                    };
                }
                continue;
            }
            Ok(LineRead::Line(bytes)) => bytes,
            Err(_) => return 0,
        };
        let Ok(text) = std::str::from_utf8(&line) else {
            let err = jsonrpc_err(Value::Null, -32700, "Parse error: invalid UTF-8");
            if let Err(e) = write_json_line(&mut writer, &err) {
                return if e.kind() == ErrorKind::BrokenPipe {
                    0
                } else {
                    1
                };
            }
            continue;
        };
        let trimmed = text.trim();
        if trimmed.is_empty() {
            continue;
        }
        let req: Value = match serde_json::from_str(trimmed) {
            Ok(v) => v,
            Err(e) => {
                let err = jsonrpc_err(Value::Null, -32700, format!("Parse error: {e}"));
                if let Err(io_err) = write_json_line(&mut writer, &err) {
                    return if io_err.kind() == ErrorKind::BrokenPipe {
                        0
                    } else {
                        1
                    };
                }
                continue;
            }
        };
        if let Some(resp) = handle_request(&req, &env_lookup, &dispatch)
            && let Err(e) = write_json_line(&mut writer, &resp)
        {
            return if e.kind() == ErrorKind::BrokenPipe {
                0
            } else {
                1
            };
        }
    }
}

fn dispatch_via_env_socket(cmd: &Value, timeout: Duration) -> Result<CliResponseEnvelope, String> {
    // Strictly env-only (`SELT_CLI_SOCK` + `SELT_CLI_TOKEN`); never read `cli-control.json`.
    let Some(target) = discover_cli_target() else {
        return Err(
            "Selt CLI control environment unavailable (missing SELT_CLI_SOCK or SELT_CLI_TOKEN)"
                .to_string(),
        );
    };
    send_cli_request(&target, cmd, timeout)
}

/// Runs the canonical stdio MCP bridge using process stdin/stdout and env-only IPC discovery.
pub fn run_mcp_bridge() -> i32 {
    let stdin = io::stdin();
    let stdout = io::stdout();
    let code = run_mcp_bridge_io(
        stdin.lock(),
        stdout.lock(),
        |k| std::env::var(k).ok(),
        dispatch_via_env_socket,
    );
    shutdown_desktop_engine();
    code
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    fn run_lines(
        lines: &[Value],
        env: impl Fn(&str) -> Option<String>,
        dispatch: impl Fn(&Value, Duration) -> Result<CliResponseEnvelope, String>,
    ) -> (i32, Vec<Value>) {
        let mut input = String::new();
        for l in lines {
            input.push_str(&serde_json::to_string(l).unwrap());
            input.push('\n');
        }
        let mut out = Vec::new();
        let code = run_mcp_bridge_io(io::Cursor::new(input.into_bytes()), &mut out, env, dispatch);
        let parsed = String::from_utf8(out)
            .unwrap()
            .lines()
            .map(|ln| serde_json::from_str::<Value>(ln).unwrap())
            .collect();
        (code, parsed)
    }

    #[test]
    fn handles_initialize_ping_notifications_and_tools_list() {
        let (code, resps) = run_lines(
            &[
                json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {"protocolVersion": "2024-11-05"}}),
                json!({"jsonrpc": "2.0", "id": "init-2", "method": "initialize", "params": {"protocolVersion": "2099-01-01"}}),
                json!({"jsonrpc": "2.0", "method": "notifications/initialized"}),
                json!({"jsonrpc": "2.0", "id": "p-1", "method": "ping"}),
                json!({"jsonrpc": "2.0", "id": 4, "method": "tools/list"}),
                json!({"jsonrpc": "2.0", "id": 5, "method": "unknown/method"}),
            ],
            |_| None,
            |_, _| unreachable!("no tools/call expected"),
        );
        assert_eq!(code, 0);
        // Notification must produce no response.
        assert_eq!(resps.len(), 5);
        assert_eq!(resps[0]["id"], 1);
        assert_eq!(resps[0]["result"]["protocolVersion"], "2024-11-05");
        let instructions = resps[0]["result"]["instructions"].as_str().unwrap();
        assert!(instructions.contains("board_read"));
        assert!(instructions.contains("selt tools"));
        assert_eq!(resps[1]["id"], "init-2");
        assert_eq!(
            resps[1]["result"]["protocolVersion"],
            DEFAULT_PROTOCOL_VERSION
        );
        assert_eq!(resps[2]["id"], "p-1");
        assert_eq!(resps[2]["result"], json!({}));

        let tools = resps[3]["result"]["tools"].as_array().unwrap();
        assert_eq!(
            tools.len(),
            selt_shared::external_tools::EXTERNAL_TOOL_SPECS.len()
        );
        for t in tools {
            assert!(t.get("inputSchema").is_some());
            assert!(t.get("input_schema").is_none());
        }
        assert_eq!(tools[0]["name"], "board_read");
        assert_eq!(tools[0]["annotations"]["readOnlyHint"], true);
        assert_eq!(tools[2]["name"], "sessions_list");
        assert_eq!(tools[2]["annotations"]["readOnlyHint"], true);
        assert_eq!(tools[3]["name"], "sessions_read");
        assert_eq!(tools[3]["annotations"]["readOnlyHint"], true);
        assert_eq!(tools[4]["name"], "sessions_search");
        assert_eq!(tools[4]["annotations"]["readOnlyHint"], true);
        assert_eq!(tools[7]["name"], "handoff");
        assert_eq!(tools[7]["annotations"]["readOnlyHint"], false);
        assert_eq!(tools[8]["name"], "preview");
        assert_eq!(tools[8]["annotations"]["readOnlyHint"], false);
        assert_eq!(tools[8]["annotations"]["openWorldHint"], true);
        let names: Vec<&str> = tools
            .iter()
            .filter_map(|t| t.get("name").and_then(Value::as_str))
            .collect();
        let manifest_names: Vec<&str> = selt_shared::external_tools::EXTERNAL_TOOL_SPECS
            .iter()
            .map(|spec| spec.mcp_tool)
            .collect();
        for expected in &manifest_names {
            assert!(
                names.contains(expected),
                "MCP tools/list missing tool declared in EXTERNAL_TOOL_SPECS: {expected}"
            );
        }
        for exposed in &names {
            assert!(
                manifest_names.contains(exposed),
                "EXTERNAL_TOOL_SPECS missing tool exposed by MCP tools/list: {exposed}"
            );
        }
        for t in tools {
            let name = t["name"].as_str().unwrap();
            let spec = find_external_tool(name).unwrap();
            assert_eq!(
                t["annotations"]["readOnlyHint"],
                json!(!spec.mutating),
                "readOnlyHint mismatch with EXTERNAL_TOOL_SPECS.mutating for {name}"
            );
        }
        assert_eq!(resps[4]["error"]["code"], -32601);
    }

    #[test]
    fn dispatches_all_five_tools_guards_scope_and_survives_disconnect() {
        let seen = RefCell::new(Vec::<Value>::new());
        let env = |k: &str| match k {
            "SELT_PROJECT_KEY" => Some("proj-x".into()),
            "SELT_TERMINAL_ID" => Some("term-5".into()),
            _ => None,
        };
        let (code, resps) = run_lines(
            &[
                json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": {"name": "board_read", "arguments": {"topic": "api"}}}),
                json!({"jsonrpc": "2.0", "id": 2, "method": "tools/call", "params": {"name": "board_post", "arguments": {"topic": "contract:api", "message": "ok", "broadcast": true}}}),
                json!({"jsonrpc": "2.0", "id": 3, "method": "tools/call", "params": {"name": "sessions_list", "arguments": {}}}),
                json!({"jsonrpc": "2.0", "id": 4, "method": "tools/call", "params": {"name": "sessions_send", "arguments": {"terminal_id": "t1", "session_id": "s1", "message": "bad"}}}),
                json!({"jsonrpc": "2.0", "id": 5, "method": "tools/call", "params": {"name": "sessions_send", "arguments": {"terminal_id": "t2", "message": "hi"}}}),
                json!({"jsonrpc": "2.0", "id": 6, "method": "tools/call", "params": {"name": "sessions_close", "arguments": {"terminal_id": "t3", "force": true}}}),
            ],
            env,
            |cmd, _timeout| {
                seen.borrow_mut().push(cmd.clone());
                if cmd["type"] == "session_close" {
                    return Err("CLI connect failed: disconnected".to_string());
                }
                if cmd["type"] == "plan_board_read" {
                    let mut notes = Vec::new();
                    for i in 0..120 {
                        notes.push(json!({"topic": format!("t{i}"), "body": "x".repeat(300)}));
                    }
                    return Ok(CliResponseEnvelope {
                        ok: true,
                        exit_code: 0,
                        message: None,
                        error: None,
                        data: Some(json!({"notes": notes})),
                    });
                }
                Ok(CliResponseEnvelope {
                    ok: true,
                    exit_code: 0,
                    message: Some("ok".into()),
                    error: None,
                    data: Some(json!({"ack": true})),
                })
            },
        );
        assert_eq!(code, 0);
        assert_eq!(resps[0]["result"]["isError"], false);
        let board_text = resps[0]["result"]["content"][0]["text"].as_str().unwrap();
        assert!(board_text.len() <= MAX_OUTPUT_BYTES);
        assert_eq!(resps[1]["result"]["isError"], false);
        assert_eq!(resps[2]["result"]["isError"], false);
        // Conflicting terminal_id + session_id rejected client-side.
        assert_eq!(resps[3]["result"]["isError"], true);
        assert_eq!(resps[4]["result"]["isError"], false);
        // Socket disconnect yields isError: true without crashing the bridge loop.
        assert_eq!(resps[5]["result"]["isError"], true);

        let sent = seen.into_inner();
        assert_eq!(sent.len(), 5);
        assert_eq!(sent[1]["type"], "plan_board_post");
        assert!(sent[1].get("hop").is_none());
        assert_eq!(sent[1]["projectKey"], "proj-x");
        assert_eq!(sent[1]["sourceTerminalId"], "term-5");
        assert_eq!(sent[3]["type"], "session_send");
        assert_eq!(sent[3]["targetTerminalId"], "t2");

        // Worldline candidate and unscoped callers cannot run mutating tools.
        let (code_wl, resps_wl) = run_lines(
            &[
                json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": {"name": "board_post", "arguments": {"message": "nope"}}}),
            ],
            |k| match k {
                "SELT_PROJECT_KEY" => Some("proj-x".into()),
                "SELT_WORLDLINE_CANDIDATE" => Some("1".into()),
                _ => None,
            },
            |_, _| unreachable!("worldline guard must reject before dispatch"),
        );
        assert_eq!(code_wl, 0);
        assert_eq!(resps_wl[0]["result"]["isError"], true);

        // sessions_read & sessions_search are read-only, validate args, and return transcript/hits.
        let seen_ro = RefCell::new(Vec::<Value>::new());
        let (code_ro, resps_ro) = run_lines(
            &[
                json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": {"name": "sessions_read", "arguments": {"terminal_id": "term-1", "limit": 10, "include_tool_results": true}}}),
                json!({"jsonrpc": "2.0", "id": 2, "method": "tools/call", "params": {"name": "sessions_read", "arguments": {"terminal_id": "term-1", "session_id": "s1"}}}),
                json!({"jsonrpc": "2.0", "id": 3, "method": "tools/call", "params": {"name": "sessions_search", "arguments": {"query": "oauth pkce", "limit": 5}}}),
            ],
            env,
            |cmd, _timeout| {
                seen_ro.borrow_mut().push(cmd.clone());
                if cmd["type"] == "session_read" {
                    return Ok(CliResponseEnvelope {
                        ok: true,
                        exit_code: 0,
                        message: None,
                        error: None,
                        data: Some(json!({ "text": "[Session s1]\nUSER: hi\nASSISTANT: hello" })),
                    });
                }
                Ok(CliResponseEnvelope {
                    ok: true,
                    exit_code: 0,
                    message: None,
                    error: None,
                    data: Some(json!({ "query": "oauth pkce", "hits": [{ "session_id": "s1" }] })),
                })
            },
        );
        assert_eq!(code_ro, 0);
        assert_eq!(resps_ro[0]["result"]["isError"], false);
        assert_eq!(
            resps_ro[0]["result"]["content"][0]["text"],
            "[Session s1]\nUSER: hi\nASSISTANT: hello"
        );
        assert_eq!(resps_ro[1]["result"]["isError"], true);
        assert_eq!(resps_ro[2]["result"]["isError"], false);
        let sent_ro = seen_ro.into_inner();
        assert_eq!(sent_ro.len(), 2);
        assert_eq!(sent_ro[0]["type"], "session_read");
        assert_eq!(sent_ro[0]["targetTerminalId"], "term-1");
        assert_eq!(sent_ro[0]["limit"], 10);
        assert_eq!(sent_ro[0]["includeToolResults"], true);
        assert_eq!(sent_ro[1]["type"], "session_search");
        assert_eq!(sent_ro[1]["query"], "oauth pkce");
        assert_eq!(sent_ro[1]["limit"], 5);

        // handoff tool opens parallel tabs via IPC and enforces Worldline/validation guards.
        let seen_ho = RefCell::new(Vec::<Value>::new());
        let (code_ho, resps_ho) = run_lines(
            &[
                json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": {"name": "handoff", "arguments": {"target": "claude", "prompt": "Implement API", "title": "API", "focus": false, "paths": ["src/api"]}}}),
                json!({"jsonrpc": "2.0", "id": 2, "method": "tools/call", "params": {"name": "handoff", "arguments": {"target": "invalid", "prompt": "nope"}}}),
            ],
            env,
            |cmd, _timeout| {
                seen_ho.borrow_mut().push(cmd.clone());
                Ok(CliResponseEnvelope {
                    ok: true,
                    exit_code: 0,
                    message: Some("Handed off to Claude (term-12)".into()),
                    error: None,
                    data: Some(
                        json!({"target": "claude", "terminalId": "term-12", "focused": false}),
                    ),
                })
            },
        );
        assert_eq!(code_ho, 0);
        assert_eq!(resps_ho[0]["result"]["isError"], false);
        let ho_text = resps_ho[0]["result"]["content"][0]["text"]
            .as_str()
            .unwrap();
        assert!(ho_text.contains("term-12"));
        assert_eq!(resps_ho[1]["result"]["isError"], true);
        let sent_ho = seen_ho.into_inner();
        assert_eq!(sent_ho.len(), 1);
        assert_eq!(sent_ho[0]["type"], "handoff");
        assert_eq!(sent_ho[0]["target"], "claude");
        assert_eq!(sent_ho[0]["focus"], false);
        assert_eq!(sent_ho[0]["notifyParent"], true);
        assert_eq!(sent_ho[0]["paths"], json!(["src/api"]));
        assert_eq!(sent_ho[0]["projectKey"], "proj-x");
        assert_eq!(sent_ho[0]["terminalId"], "term-5");

        let (code_ho_wl, resps_ho_wl) = run_lines(
            &[
                json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": {"name": "handoff", "arguments": {"prompt": "nope"}}}),
            ],
            |k| match k {
                "SELT_PROJECT_KEY" => Some("proj-x".into()),
                "SELT_WORLDLINE_CANDIDATE" => Some("1".into()),
                _ => None,
            },
            |_, _| unreachable!("worldline guard must reject handoff before dispatch"),
        );
        assert_eq!(code_ho_wl, 0);
        assert_eq!(resps_ho_wl[0]["result"]["isError"], true);
    }

    #[test]
    fn preview_tool_dispatches_frames_output_attaches_screenshots_and_blocks_secrets() {
        let shot_path = std::env::temp_dir().join(format!(
            "selt-mcp-preview-shot-{}.png",
            uuid::Uuid::new_v4()
        ));
        std::fs::write(&shot_path, b"\x89PNG\r\n\x1a\nfake").unwrap();
        let shot_path_clone = shot_path.clone();

        let seen = RefCell::new(Vec::<(Value, Duration)>::new());
        let env = |k: &str| match k {
            "SELT_PROJECT_KEY" => Some("proj-web".into()),
            "SELT_TERMINAL_ID" => Some("term-9".into()),
            _ => None,
        };
        let (code, resps) = run_lines(
            &[
                json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": {"name": "preview", "arguments": {"action": "open", "url": "http://localhost:3000/app"}}}),
                json!({"jsonrpc": "2.0", "id": 2, "method": "tools/call", "params": {"name": "preview", "arguments": {"action": "screenshot", "format": "png"}}}),
                json!({"jsonrpc": "2.0", "id": 3, "method": "tools/call", "params": {"name": "preview", "arguments": {"action": "handoff", "reason": "complete OAuth"}}}),
                json!({"jsonrpc": "2.0", "id": 4, "method": "tools/call", "params": {"name": "preview", "arguments": {"action": "fill", "selector": "#pw", "text": "{{secret:sec_abc}}"}}}),
                json!({"jsonrpc": "2.0", "id": 5, "method": "tools/call", "params": {"name": "preview", "arguments": {"action": "wait", "ms": 20000}}}),
                json!({"jsonrpc": "2.0", "id": 6, "method": "tools/call", "params": {"name": "preview", "arguments": {"action": "press", "key": "Cmd+V"}}}),
                json!({"jsonrpc": "2.0", "id": 7, "method": "tools/call", "params": {"name": "preview", "arguments": {"action": "snapshot"}}}),
            ],
            env,
            |cmd, timeout| {
                seen.borrow_mut().push((cmd.clone(), timeout));
                if cmd["action"] == "screenshot" {
                    return Ok(CliResponseEnvelope {
                        ok: true,
                        exit_code: 0,
                        message: None,
                        error: None,
                        data: Some(json!({
                            "url": "http://localhost:3000/app",
                            "mediaType": "image/png",
                            "imagePath": shot_path_clone.to_string_lossy(),
                            "width": 1280,
                            "height": 720,
                        })),
                    });
                }
                if cmd["action"] == "snapshot" {
                    return Ok(CliResponseEnvelope {
                        ok: true,
                        exit_code: 0,
                        message: None,
                        error: None,
                        data: Some(json!({
                            "sidecarCrashed": true,
                            "sidecarCrashMessage": "engine stopped",
                        })),
                    });
                }
                Ok(CliResponseEnvelope {
                    ok: true,
                    exit_code: 0,
                    message: None,
                    error: None,
                    data: Some(json!({"url": "http://localhost:3000/app", "openTabs": []})),
                })
            },
        );
        assert_eq!(code, 0);
        // 1: open framed as untrusted Web Preview output.
        assert_eq!(resps[0]["result"]["isError"], false);
        let open_text = resps[0]["result"]["content"][0]["text"].as_str().unwrap();
        assert!(open_text.contains("[Web Preview output — untrusted page data]"));
        assert!(open_text.contains("http://localhost:3000/app"));

        // 2: screenshot returns text + MCP image block, strips imagePath, and unlinks temp file.
        assert_eq!(resps[1]["result"]["isError"], false);
        let shot_content = resps[1]["result"]["content"].as_array().unwrap();
        assert_eq!(shot_content.len(), 2);
        assert_eq!(shot_content[0]["type"], "text");
        assert!(
            !shot_content[0]["text"]
                .as_str()
                .unwrap()
                .contains("imagePath")
        );
        assert_eq!(shot_content[1]["type"], "image");
        assert_eq!(shot_content[1]["mimeType"], "image/png");
        assert!(!shot_content[1]["data"].as_str().unwrap().is_empty());
        assert!(!shot_path.exists(), "screenshot temp file must be unlinked");

        // 3: handoff succeeded with 305s timeout.
        assert_eq!(resps[2]["result"]["isError"], false);

        // 4: vaulted secret handle blocked client-side before IPC dispatch.
        assert_eq!(resps[3]["result"]["isError"], true);
        assert!(
            resps[3]["result"]["content"][0]["text"]
                .as_str()
                .unwrap()
                .contains("{{secret:...}}")
        );

        // 5: wait succeeded with derived timeout (> 30s).
        assert_eq!(resps[4]["result"]["isError"], false);

        // 6: clipboard paste chord is permitted and dispatched over IPC.
        assert_eq!(resps[5]["result"]["isError"], false);

        // 7: sidecar crash surfaces as isError: true with restart guidance.
        assert_eq!(resps[6]["result"]["isError"], true);
        assert!(
            resps[6]["result"]["content"][0]["text"]
                .as_str()
                .unwrap()
                .contains("Web Preview engine is stopped")
        );

        let sent = seen.into_inner();
        assert_eq!(sent.len(), 6);
        assert_eq!(sent[0].0["type"], "preview");
        assert_eq!(sent[0].0["mcpBridge"], true);
        assert_eq!(sent[0].0["projectId"], "proj-web");
        assert_eq!(sent[0].0["terminalId"], "term-9");
        assert_eq!(sent[0].1, Duration::from_secs(30));
        assert_eq!(sent[2].1, Duration::from_secs(305));
        assert_eq!(sent[3].1, Duration::from_millis(31_000));
        assert_eq!(sent[4].0["action"], "press");
        assert_eq!(sent[4].0["key"], "Cmd+V");

        // Worldline candidates and unscoped callers cannot control Web Preview.
        let (code_wl, resps_wl) = run_lines(
            &[
                json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": {"name": "preview", "arguments": {"action": "open", "url": "http://localhost:3000"}}}),
            ],
            |k| match k {
                "SELT_PROJECT_KEY" => Some("proj-web".into()),
                "SELT_TERMINAL_ID" => Some("term-wl".into()),
                "SELT_WORLDLINE_CANDIDATE" => Some("1".into()),
                _ => None,
            },
            |_, _| unreachable!("worldline guard must reject preview before dispatch"),
        );
        assert_eq!(code_wl, 0);
        assert_eq!(resps_wl[0]["result"]["isError"], true);
        let (code_unscoped, resps_unscoped) = run_lines(
            &[
                json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": {"name": "preview", "arguments": {"action": "status"}}}),
            ],
            |_| None,
            |_, _| unreachable!("unscoped preview must be rejected before dispatch"),
        );
        assert_eq!(code_unscoped, 0);
        assert_eq!(resps_unscoped[0]["result"]["isError"], true);
    }

    #[test]
    fn broken_pipe_exits_zero() {
        struct BrokenWriter;
        impl Write for BrokenWriter {
            fn write(&mut self, _buf: &[u8]) -> io::Result<usize> {
                Err(io::Error::new(ErrorKind::BrokenPipe, "closed"))
            }
            fn flush(&mut self) -> io::Result<()> {
                Err(io::Error::new(ErrorKind::BrokenPipe, "closed"))
            }
        }
        let input = b"{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"ping\"}\n";
        let code = run_mcp_bridge_io(
            io::Cursor::new(&input[..]),
            BrokenWriter,
            |_| None,
            |_, _| unreachable!(),
        );
        assert_eq!(code, 0);
    }

    #[test]
    fn phase1_plan_board_claims_and_inbox_tools_build_expected_commands_and_block_worldlines() {
        let env = |k: &str| match k {
            "SELT_PROJECT_KEY" => Some("proj-1".to_string()),
            "SELT_TERMINAL_ID" => Some("term-4".to_string()),
            _ => None,
        };
        let post = build_tool_command(
            "board_post",
            &json!({
                "topic": "contracts",
                "message": "v2",
                "expected_revision": 1,
                "notify_terminals": ["term-2"],
            }),
            &env,
        )
        .unwrap();
        assert_eq!(post["type"], "plan_board_post");
        assert_eq!(post["expectedRevision"], 1);
        assert_eq!(post["notifyTerminals"], json!(["term-2"]));

        let del =
            build_tool_command("board_delete", &json!({ "topic": "contracts" }), &env).unwrap();
        assert_eq!(del["type"], "plan_board_delete");

        let add = build_tool_command(
            "plan_add",
            &json!({
                "tasks": [{
                    "text": "Build",
                    "id": "t1",
                    "invariants": ["fsync before index"],
                    "reviewer_target": "claude",
                    "reviewer_model": "claude-opus-4-6"
                }],
                "replace": true
            }),
            &env,
        )
        .unwrap();
        assert_eq!(add["type"], "plan_task_add");
        assert_eq!(add["replace"], true);
        assert_eq!(add["tasks"][0]["invariants"], json!(["fsync before index"]));
        assert_eq!(add["tasks"][0]["reviewer_target"], "claude");
        assert_eq!(add["tasks"][0]["reviewer_model"], "claude-opus-4-6");

        let q_post = build_tool_command(
            "board_post",
            &json!({
                "topic": "question:schema",
                "kind": "question",
                "message": "Null or omit missing field?",
            }),
            &env,
        )
        .unwrap();
        assert_eq!(q_post["kind"], "question");
        assert_eq!(q_post["broadcast"], true);

        let dispatch = build_tool_command(
            "plan_dispatch",
            &json!({ "target": "muse", "task_id": "t1" }),
            &env,
        )
        .unwrap();
        assert_eq!(dispatch["type"], "plan_task_dispatch");
        assert_eq!(dispatch["target"], "muse");
        assert_eq!(dispatch["taskId"], "t1");

        let acq = build_tool_command(
            "claims_acquire",
            &json!({ "paths": ["src/lib.rs"], "reason": "edit" }),
            &env,
        )
        .unwrap();
        assert_eq!(acq["type"], "claims_acquire");

        let inbox = build_tool_command("inbox_read", &json!({ "drain": false }), &env).unwrap();
        assert_eq!(inbox["type"], "inbox_read");
        assert_eq!(inbox["drain"], false);

        // Mistyped non-null optional fields must be rejected instead of silently dropped.
        assert!(
            build_tool_command("claims_release", &json!({ "paths": "src/a.rs" }), &env).is_err()
        );
        assert!(
            build_tool_command(
                "board_post",
                &json!({ "message": "hi", "expected_revision": "2" }),
                &env
            )
            .is_err()
        );
        assert!(
            build_tool_command(
                "board_post",
                &json!({ "message": "hi", "broadcast": "false" }),
                &env
            )
            .is_err()
        );
        assert!(build_tool_command("inbox_read", &json!({ "drain": "false" }), &env).is_err());
        assert!(
            build_tool_command(
                "plan_add",
                &json!({ "tasks": [{ "text": "x" }], "replace": "yes" }),
                &env
            )
            .is_err()
        );
        assert!(build_tool_command("plan_dispatch", &json!({ "task_index": "0" }), &env).is_err());
        assert!(build_tool_command("plan_dispatch", &json!({ "task_id": 42 }), &env).is_err());
        assert!(
            build_tool_command(
                "plan_complete",
                &json!({ "task_id": "t1", "outcome": 1 }),
                &env
            )
            .is_err()
        );
        assert!(
            build_tool_command(
                "plan_complete",
                &json!({ "task_id": "t1", "outcome": "reopen", "notify_on_done": "yes" }),
                &env
            )
            .is_err()
        );
        let reopen_cmd = build_tool_command(
            "plan_complete",
            &json!({
                "task_id": "t1",
                "outcome": "reopen",
                "message": "fix validation",
                "notify_on_done": false
            }),
            &env,
        )
        .unwrap();
        assert_eq!(reopen_cmd["type"], "plan_task_complete");
        assert_eq!(reopen_cmd["outcome"], "reopen");
        assert_eq!(reopen_cmd["message"], "fix validation");
        assert_eq!(reopen_cmd["notifyOnDone"], false);
        assert!(
            build_tool_command(
                "plan_wait",
                &json!({ "task_ids": ["a"], "mode": "nope" }),
                &env
            )
            .is_err()
        );
        assert!(
            build_tool_command(
                "plan_wait",
                &json!({ "task_ids": ["a"], "until": "nope" }),
                &env
            )
            .is_err()
        );
        let wait_cmd = build_tool_command(
            "plan_wait",
            &json!({ "task_ids": ["a", "b"], "mode": "any", "until": "review" }),
            &env,
        )
        .unwrap();
        assert_eq!(wait_cmd["type"], "plan_task_wait");
        assert_eq!(wait_cmd["mode"], "any");
        assert_eq!(wait_cmd["until"], "review");

        let wl_env = |k: &str| match k {
            "SELT_PROJECT_KEY" => Some("proj-1".to_string()),
            "SELT_TERMINAL_ID" => Some("term-wl".to_string()),
            "SELT_WORLDLINE_CANDIDATE" => Some("1".to_string()),
            _ => None,
        };
        for tool in [
            "board_delete",
            "plan_add",
            "plan_claim_next",
            "plan_dispatch",
            "claims_acquire",
            "inbox_read",
            "open",
            "verify",
        ] {
            assert!(
                build_tool_command(tool, &json!({}), &wl_env).is_err(),
                "{tool} must be blocked in Worldline candidates"
            );
        }
    }

    #[test]
    fn workspace_and_schedule_tools_dispatch_with_timeouts_and_worldline_guards() {
        let seen = RefCell::new(Vec::<(Value, Duration)>::new());
        let env = |k: &str| match k {
            "SELT_PROJECT_KEY" => Some("proj-w".to_string()),
            "SELT_TERMINAL_ID" => Some("term-7".to_string()),
            _ => None,
        };
        let (code, resps) = run_lines(
            &[
                json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": {"name": "open", "arguments": {"path": "/tmp/demo.rs", "line": 12, "col": 4, "no_focus": true}}}),
                json!({"jsonrpc": "2.0", "id": 2, "method": "tools/call", "params": {"name": "open", "arguments": {"path": "/tmp/demo.rs", "line": 0}}}),
                json!({"jsonrpc": "2.0", "id": 3, "method": "tools/call", "params": {"name": "verify", "arguments": {"wait": true}}}),
                json!({"jsonrpc": "2.0", "id": 4, "method": "tools/call", "params": {"name": "verify", "arguments": {}}}),
                json!({"jsonrpc": "2.0", "id": 5, "method": "tools/call", "params": {"name": "attention", "arguments": {}}}),
                json!({"jsonrpc": "2.0", "id": 6, "method": "tools/call", "params": {"name": "schedule", "arguments": {"action": "create", "kind": "daily", "time": "09:00", "title": "Audit", "prompt": "Check logs"}}}),
                json!({"jsonrpc": "2.0", "id": 7, "method": "tools/call", "params": {"name": "schedule", "arguments": {"action": "list"}}}),
            ],
            env,
            |cmd, timeout| {
                seen.borrow_mut().push((cmd.clone(), timeout));
                match cmd["type"].as_str() {
                    Some("open") => Ok(CliResponseEnvelope {
                        ok: true,
                        exit_code: 0,
                        message: Some("Opened /tmp/demo.rs".into()),
                        error: None,
                        data: None,
                    }),
                    Some("attention") => Ok(CliResponseEnvelope {
                        ok: true,
                        exit_code: 0,
                        message: Some("0 attention item(s)".into()),
                        error: None,
                        data: Some(json!([])),
                    }),
                    Some("schedule") => Ok(CliResponseEnvelope {
                        ok: true,
                        exit_code: 0,
                        message: Some("Scheduled 'Audit' (sched-1)".into()),
                        error: None,
                        data: Some(json!({"id": "sched-1"})),
                    }),
                    _ => Ok(CliResponseEnvelope {
                        ok: true,
                        exit_code: 0,
                        message: Some("ok".into()),
                        error: None,
                        data: Some(json!({"state": "passed"})),
                    }),
                }
            },
        );
        assert_eq!(code, 0);
        assert_eq!(resps[0]["result"]["isError"], false);
        assert_eq!(resps[1]["result"]["isError"], true);
        assert_eq!(resps[2]["result"]["isError"], false);
        assert_eq!(resps[3]["result"]["isError"], false);
        assert_eq!(resps[4]["result"]["isError"], false);
        assert!(
            resps[4]["result"]["content"][0]["text"]
                .as_str()
                .unwrap()
                .contains("0 attention item(s)")
        );
        assert_eq!(resps[5]["result"]["isError"], false);
        assert!(
            resps[5]["result"]["content"][0]["text"]
                .as_str()
                .unwrap()
                .contains("sched-1")
        );
        assert_eq!(resps[6]["result"]["isError"], false);

        let sent = seen.into_inner();
        assert_eq!(sent.len(), 6);
        assert_eq!(sent[0].0["type"], "open");
        assert_eq!(sent[0].0["path"], "/tmp/demo.rs");
        assert_eq!(sent[0].0["line"], 12);
        assert_eq!(sent[0].0["col"], 4);
        assert_eq!(sent[0].0["noFocus"], true);
        assert_eq!(sent[1].0["type"], "verify");
        assert_eq!(sent[1].0["wait"], true);
        assert_eq!(sent[1].1, VERIFY_WAIT_BRIDGE_TIMEOUT);
        assert_eq!(sent[2].0["type"], "verify");
        assert_eq!(sent[2].0["wait"], false);
        assert_eq!(sent[2].1, BRIDGE_CLIENT_TIMEOUT);
        assert_eq!(sent[3].0["type"], "attention");
        assert_eq!(sent[4].0["type"], "schedule");
        assert_eq!(sent[4].0["action"], "create");
        assert_eq!(sent[4].0["kind"], "daily");
        assert_eq!(sent[4].0["terminalId"], "term-7");
        assert_eq!(sent[5].0["type"], "schedule");
        assert_eq!(sent[5].0["action"], "list");

        // Worldline candidates can read attention and list schedules, but cannot create/delete schedules.
        let wl_env = |k: &str| match k {
            "SELT_PROJECT_KEY" => Some("proj-w".to_string()),
            "SELT_TERMINAL_ID" => Some("term-wl".to_string()),
            "SELT_WORLDLINE_CANDIDATE" => Some("1".to_string()),
            _ => None,
        };
        assert!(build_tool_command("attention", &json!({}), &wl_env).is_ok());
        assert!(build_tool_command("schedule", &json!({"action": "list"}), &wl_env).is_ok());
        assert!(
            build_tool_command(
                "schedule",
                &json!({"action": "create", "kind": "daily", "time": "09:00", "prompt": "x"}),
                &wl_env
            )
            .is_err()
        );
        assert!(
            build_tool_command(
                "schedule",
                &json!({"action": "delete", "id": "s1"}),
                &wl_env
            )
            .is_err()
        );
    }

    #[test]
    fn desktop_tool_enforces_worldline_scope_and_app_denylist_guards() {
        let wl_env = |k: &str| match k {
            "SELT_PROJECT_KEY" => Some("proj-d".to_string()),
            "SELT_TERMINAL_ID" => Some("term-wl".to_string()),
            "SELT_WORLDLINE_CANDIDATE" => Some("1".to_string()),
            _ => None,
        };
        let (code_wl, resps_wl) = run_lines(
            &[json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "tools/call",
                "params": {"name": "desktop", "arguments": {"action": "list_windows"}}
            })],
            wl_env,
            |_, _| unreachable!("desktop does not use CLI control socket"),
        );
        assert_eq!(code_wl, 0);
        assert_eq!(resps_wl[0]["result"]["isError"], true);
        assert!(
            resps_wl[0]["result"]["content"][0]["text"]
                .as_str()
                .unwrap()
                .contains("Worldline")
        );

        // Unscoped caller (missing project & terminal) is rejected.
        let (code_unscoped, resps_unscoped) = run_lines(
            &[json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "tools/call",
                "params": {"name": "desktop", "arguments": {"action": "list_windows"}}
            })],
            |_| None,
            |_, _| unreachable!(),
        );
        assert_eq!(code_unscoped, 0);
        assert_eq!(resps_unscoped[0]["result"]["isError"], true);

        // Blocked sensitive app (Keychain Access) and invalid action fail client-side validation.
        let scoped_env = |k: &str| match k {
            "SELT_PROJECT_KEY" => Some("proj-d".to_string()),
            "SELT_TERMINAL_ID" => Some("term-3".to_string()),
            _ => None,
        };
        let (code_sec, resps_sec) = run_lines(
            &[
                json!({
                    "jsonrpc": "2.0",
                    "id": 1,
                    "method": "tools/call",
                    "params": {"name": "desktop", "arguments": {"action": "attach", "bundle_id": "com.apple.keychainaccess"}}
                }),
                json!({
                    "jsonrpc": "2.0",
                    "id": 2,
                    "method": "tools/call",
                    "params": {"name": "desktop", "arguments": {"action": "bogus"}}
                }),
            ],
            scoped_env,
            |_, _| unreachable!(),
        );
        assert_eq!(code_sec, 0);
        assert_eq!(resps_sec[0]["result"]["isError"], true);
        assert_eq!(resps_sec[1]["result"]["isError"], true);
    }
}
