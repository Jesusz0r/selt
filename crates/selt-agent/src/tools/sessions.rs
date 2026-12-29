//! `sessions` tool allowing the agent to list, search, read, or message
//! Selt sessions belonging to the current project.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs::{self, File};
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::{OnceLock, RwLock};
use std::time::Duration;

use aho_corasick::{AhoCorasick, AhoCorasickBuilder, MatchKind};
use selt_shared::plan_task::{
    MAX_BOARD_NOTE_BODY_CHARS, MAX_BOARD_NOTE_TOPIC_CHARS, MAX_TASK_INVARIANT_CHARS,
    MAX_TASK_INVARIANTS,
};
use selt_shared::project_claims::{MAX_CLAIM_REASON_CHARS, normalize_claim_path};
use selt_shared::session_inbox::{MAX_NO_PROGRESS_HOPS, MAX_SESSION_INBOX_BODY_CHARS};
use selt_shared::session_meta::{
    derive_session_name_from_prompt, read_first_user_prompt_from_bundle, read_session_meta,
};
use selt_shared::subagent_wire::is_valid_terminal_id;
use serde_json::{Value, json};

use crate::session::{MessageRole, ReplayContent, ReplayMessage, SessionBundle};
use crate::skills::FileStamp;
use crate::tool_dispatch::{SchemaType, ToolSchema};
use crate::tools::fs_index::search_worker_threads;
use crate::tools::preview::{CliDiscoveryTarget, discover_cli_target, send_cli_request};
use crate::tools::{BuiltinToolDef, ToolContext, ToolExecResult};

pub const SESSIONS_TOOL_NAME: &str = "sessions";

const MAX_LIST_SESSIONS: usize = 50;
const DEFAULT_LIST_LIMIT: usize = 20;
const MAX_READ_MESSAGES: usize = 50;
const DEFAULT_READ_LIMIT: usize = 20;
const MAX_SEARCH_HITS: usize = 50;
const MAX_SEARCH_FILE_BYTES: u64 = 10 * 1024 * 1024;
const MAX_SEARCH_LINES: usize = 10_000;
const MAX_QUERY_CHARS: usize = 256;
const MAX_SESSION_ID_CHARS: usize = 160;
pub(crate) const MAX_OUTPUT_BYTES: usize = 48 * 1024;
const SNIPPET_CHARS: usize = 160;
const TOOL_RESULT_PREVIEW_CHARS: usize = 800;
const TOOL_SEARCH_KEYS: [&str; 5] = ["command", "pattern", "query", "url", "path"];

pub fn sessions_tool_definition() -> BuiltinToolDef {
    let mut props = BTreeMap::new();
    props.insert(
        "action".to_string(),
        ToolSchema {
            kind: SchemaType::String,
            min_length: Some(1),
            ..Default::default()
        },
    );
    props.insert(
        "session_id".to_string(),
        ToolSchema {
            kind: SchemaType::String,
            min_length: Some(1),
            ..Default::default()
        },
    );
    props.insert(
        "query".to_string(),
        ToolSchema {
            kind: SchemaType::String,
            min_length: Some(1),
            ..Default::default()
        },
    );
    props.insert(
        "limit".to_string(),
        ToolSchema {
            kind: SchemaType::Integer,
            minimum: Some(1.0),
            maximum: Some(50.0),
            ..Default::default()
        },
    );
    props.insert(
        "offset".to_string(),
        ToolSchema {
            kind: SchemaType::Integer,
            minimum: Some(0.0),
            ..Default::default()
        },
    );
    props.insert(
        "include_tool_results".to_string(),
        ToolSchema {
            kind: SchemaType::Boolean,
            ..Default::default()
        },
    );
    props.insert(
        "terminal_id".to_string(),
        ToolSchema {
            kind: SchemaType::String,
            min_length: Some(1),
            ..Default::default()
        },
    );
    props.insert(
        "message".to_string(),
        ToolSchema {
            kind: SchemaType::String,
            min_length: Some(1),
            ..Default::default()
        },
    );
    props.insert(
        "notify_on_done".to_string(),
        ToolSchema {
            kind: SchemaType::Boolean,
            ..Default::default()
        },
    );
    props.insert(
        "topic".to_string(),
        ToolSchema {
            kind: SchemaType::String,
            ..Default::default()
        },
    );
    props.insert(
        "broadcast".to_string(),
        ToolSchema {
            kind: SchemaType::Boolean,
            ..Default::default()
        },
    );
    props.insert(
        "force".to_string(),
        ToolSchema {
            kind: SchemaType::Boolean,
            ..Default::default()
        },
    );
    props.insert(
        "paths".to_string(),
        ToolSchema {
            kind: SchemaType::Array,
            items: Some(Box::new(ToolSchema {
                kind: SchemaType::String,
                min_length: Some(1),
                ..Default::default()
            })),
            ..Default::default()
        },
    );
    props.insert(
        "reason".to_string(),
        ToolSchema {
            kind: SchemaType::String,
            ..Default::default()
        },
    );
    props.insert(
        "note_id".to_string(),
        ToolSchema {
            kind: SchemaType::String,
            min_length: Some(1),
            ..Default::default()
        },
    );
    props.insert(
        "expected_revision".to_string(),
        ToolSchema {
            kind: SchemaType::Integer,
            minimum: Some(0.0),
            ..Default::default()
        },
    );
    props.insert(
        "kind".to_string(),
        ToolSchema {
            kind: SchemaType::String,
            min_length: Some(1),
            ..Default::default()
        },
    );
    props.insert(
        "task_index".to_string(),
        ToolSchema {
            kind: SchemaType::Integer,
            minimum: Some(0.0),
            ..Default::default()
        },
    );
    props.insert(
        "task_text".to_string(),
        ToolSchema {
            kind: SchemaType::String,
            min_length: Some(1),
            ..Default::default()
        },
    );
    props.insert(
        "reviewer_terminal_id".to_string(),
        ToolSchema {
            kind: SchemaType::String,
            min_length: Some(1),
            ..Default::default()
        },
    );
    props.insert(
        "outcome".to_string(),
        ToolSchema {
            kind: SchemaType::String,
            min_length: Some(1),
            ..Default::default()
        },
    );
    props.insert(
        "task_id".to_string(),
        ToolSchema {
            kind: SchemaType::String,
            min_length: Some(1),
            ..Default::default()
        },
    );
    props.insert(
        "task_ids".to_string(),
        ToolSchema {
            kind: SchemaType::Array,
            items: Some(Box::new(ToolSchema {
                kind: SchemaType::String,
                min_length: Some(1),
                ..Default::default()
            })),
            ..Default::default()
        },
    );
    props.insert(
        "mode".to_string(),
        ToolSchema {
            kind: SchemaType::String,
            min_length: Some(1),
            ..Default::default()
        },
    );
    props.insert(
        "until".to_string(),
        ToolSchema {
            kind: SchemaType::String,
            min_length: Some(1),
            ..Default::default()
        },
    );
    let mut task_item_props = BTreeMap::new();
    task_item_props.insert(
        "text".to_string(),
        ToolSchema {
            kind: SchemaType::String,
            min_length: Some(1),
            ..Default::default()
        },
    );
    task_item_props.insert(
        "id".to_string(),
        ToolSchema {
            kind: SchemaType::String,
            min_length: Some(1),
            ..Default::default()
        },
    );
    task_item_props.insert(
        "paths".to_string(),
        ToolSchema {
            kind: SchemaType::Array,
            items: Some(Box::new(ToolSchema {
                kind: SchemaType::String,
                min_length: Some(1),
                ..Default::default()
            })),
            ..Default::default()
        },
    );
    task_item_props.insert(
        "depends_on".to_string(),
        ToolSchema {
            kind: SchemaType::Array,
            items: Some(Box::new(ToolSchema {
                kind: SchemaType::String,
                min_length: Some(1),
                ..Default::default()
            })),
            ..Default::default()
        },
    );
    task_item_props.insert(
        "invariants".to_string(),
        ToolSchema {
            kind: SchemaType::Array,
            items: Some(Box::new(ToolSchema {
                kind: SchemaType::String,
                min_length: Some(1),
                ..Default::default()
            })),
            ..Default::default()
        },
    );
    task_item_props.insert(
        "model".to_string(),
        ToolSchema {
            kind: SchemaType::String,
            min_length: Some(1),
            ..Default::default()
        },
    );
    task_item_props.insert(
        "reviewer_target".to_string(),
        ToolSchema {
            kind: SchemaType::String,
            min_length: Some(1),
            ..Default::default()
        },
    );
    task_item_props.insert(
        "reviewer_model".to_string(),
        ToolSchema {
            kind: SchemaType::String,
            min_length: Some(1),
            ..Default::default()
        },
    );
    props.insert(
        "tasks".to_string(),
        ToolSchema {
            kind: SchemaType::Array,
            items: Some(Box::new(ToolSchema {
                kind: SchemaType::Object,
                additional_properties: Some(false),
                required: vec!["text".to_string()],
                properties: task_item_props,
                ..Default::default()
            })),
            ..Default::default()
        },
    );
    props.insert(
        "replace".to_string(),
        ToolSchema {
            kind: SchemaType::Boolean,
            ..Default::default()
        },
    );
    props.insert(
        "notify_terminals".to_string(),
        ToolSchema {
            kind: SchemaType::Array,
            items: Some(Box::new(ToolSchema {
                kind: SchemaType::String,
                min_length: Some(1),
                ..Default::default()
            })),
            ..Default::default()
        },
    );

    BuiltinToolDef {
        name: SESSIONS_TOOL_NAME,
        wire_definition: json!({
            "name": SESSIONS_TOOL_NAME,
            "description": "Inspect, message, or close existing Selt sessions/tabs, read/post/delete Plan Board notes/contracts (with optional kind and expected_revision CAS; board_post with kind=\"contract\" is the canonical source of truth for cross-session contracts, and plan_claim_next/plan_claim automatically include published contracts), coordinate multi-session Plan Board tasks (plan_add, plan_claim, plan_claim_next, plan_wait, plan_submit_review, plan_complete), or manage project-wide file claims (does not spawn tabs: use handoff to open a tab or spawn_subagent for silent background workers). Use plan_add/plan_claim_next/plan_wait to coordinate multi-layer or multi-branch work (2+ independent branches) across worker tabs; keep trivial single-file work direct. list/search/read/board_read/claims_list are /plan-safe; mutating actions coordinate live tabs.",
            "input_schema": {
                "type": "object",
                "additionalProperties": false,
                "required": ["action"],
                "properties": {
                    "action": {
                        "type": "string",
                        "enum": ["list", "search", "read", "send", "board_read", "board_post", "board_delete", "close", "claims_list", "claims_acquire", "claims_release", "plan_add", "plan_claim", "plan_claim_next", "plan_wait", "plan_submit_review", "plan_complete"]
                    },
                    "note_id": {
                        "type": "string",
                        "minLength": 1,
                        "description": "Note ID for board_delete (required when deleting a 'general' note)."
                    },
                    "expected_revision": {
                        "type": "integer",
                        "minimum": 0,
                        "description": "Optimistic concurrency revision for named topics on board_post (0 to create only if missing)."
                    },
                    "kind": {
                        "type": "string",
                        "enum": ["contract", "decision", "question", "status", "blocker"],
                        "description": "Optional note classification for board_post or filter for board_read. Updating a 'contract' note (v2+) automatically broadcasts CONTRACT UPDATED to active peers; 'question' broadcasts contract/spec questions so workers do not guess."
                    },
                    "task_index": {
                        "type": "integer",
                        "minimum": 0,
                        "description": "0-based Plan Board task index for plan_claim / plan_submit_review / plan_complete."
                    },
                    "task_text": {
                        "type": "string",
                        "minLength": 1,
                        "description": "Exact Plan Board task text (alternative to task_id/task_index)."
                    },
                    "task_id": {
                        "type": "string",
                        "minLength": 1,
                        "description": "Stable Plan Board task ID (alternative to task_index/task_text)."
                    },
                    "task_ids": {
                        "type": "array",
                        "items": { "type": "string", "minLength": 1 },
                        "description": "Plan Board task IDs to wait on for plan_wait (1..=8)."
                    },
                    "mode": {
                        "type": "string",
                        "enum": ["all", "any"],
                        "description": "Fan-in mode for plan_wait: 'all' (default) waits for every listed task and wakes once with a consolidated summary (suppressing intermediate sibling wakes); 'any' wakes as soon as any task reaches the target state. Both modes wake early if a waited task becomes blocked or its worker exits/fails."
                    },
                    "until": {
                        "type": "string",
                        "enum": ["done", "review"],
                        "description": "Target task state for plan_wait: 'done' (default, for workers waiting on prerequisite tasks) or 'review' (satisfies on review or done, for coordinators batch-waiting on parallel worker reviews)."
                    },
                    "tasks": {
                        "type": "array",
                        "items": {
                            "type": "object",
                            "additionalProperties": false,
                            "required": ["text"],
                            "properties": {
                                "text": { "type": "string", "minLength": 1 },
                                "id": { "type": "string", "minLength": 1 },
                                "paths": { "type": "array", "items": { "type": "string", "minLength": 1 } },
                                "depends_on": { "type": "array", "items": { "type": "string", "minLength": 1 } },
                                "invariants": { "type": "array", "items": { "type": "string", "minLength": 1 }, "description": "Optional concrete invariants (1..=8) that must hold before review/done; surfaced automatically on claim, dispatch, review, and reopen." },
                                "model": { "type": "string", "minLength": 1 },
                                "reviewer_target": { "type": "string", "enum": ["agent", "claude", "codex", "grok", "gemini", "agy", "muse"], "description": "Optional distinct reviewer CLI/runtime target; when plan_submit_review runs without an explicit reviewer_terminal_id or batch review waiter, Selt automatically routes/spawns a cross-model reviewer tab." },
                                "reviewer_model": { "type": "string", "minLength": 1, "description": "Optional preferred model for the cross-model reviewer tab (defaults reviewer_target to 'agent' if omitted)." }
                            }
                        },
                        "description": "Plan Board tasks to append or replace for plan_add (1..=20)."
                    },
                    "replace": {
                        "type": "boolean",
                        "description": "When true on plan_add, replace existing Plan Board tasks instead of appending."
                    },
                    "notify_terminals": {
                        "type": "array",
                        "items": { "type": "string", "minLength": 1 },
                        "description": "Optional specific live terminal IDs to notify on board_post (max 16)."
                    },
                    "reviewer_terminal_id": {
                        "type": "string",
                        "minLength": 1,
                        "description": "Optional live reviewer agent terminal ID for plan_submit_review."
                    },
                    "outcome": {
                        "type": "string",
                        "enum": ["done", "reopen", "blocked"],
                        "description": "Completion outcome for plan_complete (default 'done'). On 'reopen' with 'message', atomically re-acquires task file claims, re-arms settle notification for this reviewer, and delivers the feedback to the owning worker tab."
                    },
                    "session_id": {
                        "type": "string",
                        "minLength": 1,
                        "description": "Session ID from list/search/handoff (read/send/close)."
                    },
                    "terminal_id": {
                        "type": "string",
                        "minLength": 1,
                        "description": "Target live terminal ID (e.g. 'term-2') for read/send/close (supports both Selt agent and external CLI tabs)."
                    },
                    "force": {
                        "type": "boolean",
                        "description": "Force-close a currently running tab on action='close' (default false)."
                    },
                    "paths": {
                        "type": "array",
                        "items": { "type": "string", "minLength": 1 },
                        "description": "Project-relative file or directory paths for claims_acquire / claims_release."
                    },
                    "reason": {
                        "type": "string",
                        "description": "Optional short reason when acquiring file claims."
                    },
                    "message": {
                        "type": "string",
                        "minLength": 1,
                        "description": "Message text to deliver to the target live session (send) or note body for board_post."
                    },
                    "topic": {
                        "type": "string",
                        "description": "Optional short contract/note key for board_post (e.g. 'contract:POST /api/signup'; default 'general'). Named topics upsert case-insensitively; 'general' appends."
                    },
                    "broadcast": {
                        "type": "boolean",
                        "description": "Broadcast board_post note to active sibling sessions in this project (default true, except kind=status defaults to false)."
                    },
                    "notify_on_done": {
                        "type": "boolean",
                        "description": "Automatically notify this session when the target finishes responding (send: default false; plan_complete with outcome='reopen' and message: default true)."
                    },
                    "query": {
                        "type": "string",
                        "minLength": 1,
                        "description": "Space-separated terms (search)."
                    },
                    "limit": {
                        "type": "integer",
                        "minimum": 1,
                        "maximum": 50,
                        "description": "Max results/messages (default 20)."
                    },
                    "offset": {
                        "type": "integer",
                        "minimum": 0,
                        "description": "0-based message index for read (omit for latest)."
                    },
                    "include_tool_results": {
                        "type": "boolean",
                        "description": "Include truncated tool outputs in read (default false)."
                    }
                }
            }
        }),
        schema: ToolSchema {
            kind: SchemaType::Object,
            additional_properties: Some(false),
            required: vec!["action".to_string()],
            properties: props,
            ..Default::default()
        },
    }
}

#[derive(Debug, Clone)]
struct DiscoveredSession {
    session_id: String,
    bundle_dir: PathBuf,
    segments: Vec<PathBuf>,
    segment_stamps: Vec<(PathBuf, FileStamp)>,
    mtime_ms: u64,
    is_bundle_dir: bool,
}

fn is_valid_session_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= MAX_SESSION_ID_CHARS
        && !id.contains('/')
        && !id.contains('\\')
        && !id.contains('\0')
        && id != "."
        && id != ".."
        && !id.contains("..")
}

fn read_jsonl_lines_lossy(file: File, max_lines: usize, mut on_line: impl FnMut(&str) -> bool) {
    let mut reader = BufReader::with_capacity(64 * 1024, file);
    let mut buf = Vec::new();
    let mut count = 0usize;
    while count < max_lines {
        buf.clear();
        match reader.read_until(b'\n', &mut buf) {
            Ok(0) | Err(_) => break,
            Ok(_) => {
                count += 1;
                if let Ok(line) = std::str::from_utf8(&buf)
                    && !on_line(line)
                {
                    break;
                }
            }
        }
    }
}

fn tool_result_text(block: &Value) -> String {
    match block.get("content") {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Array(items)) => items
            .iter()
            .filter_map(|item| {
                (item.get("type").and_then(Value::as_str) == Some("text"))
                    .then(|| item.get("text").and_then(Value::as_str))
                    .flatten()
            })
            .collect::<Vec<_>>()
            .join("\n"),
        _ => String::new(),
    }
}

/// Inspect one direct child of canonical `canon_root` (either bundle dir or flat `.jsonl`)
/// using single `lstat` calls and zero redundant `fs::canonicalize` on non-symlinks.
fn inspect_session_entry(
    canon_root: &Path,
    path: PathBuf,
    name: &str,
) -> Option<DiscoveredSession> {
    let meta = fs::symlink_metadata(&path).ok()?;
    if meta.file_type().is_symlink() || !path.starts_with(canon_root) {
        return None;
    }
    if meta.is_dir() {
        if !is_valid_session_id(name) {
            return None;
        }
        let current_dir = path.join("current");
        let scan_dir = match fs::symlink_metadata(&current_dir) {
            Ok(cm) => {
                if cm.file_type().is_symlink() || !cm.is_dir() {
                    return None;
                }
                current_dir
            }
            Err(_) => path.clone(),
        };
        let segs_rd = fs::read_dir(&scan_dir).ok()?;
        let mut stamped: Vec<(PathBuf, FileStamp)> = Vec::new();
        for item in segs_rd.flatten() {
            let p = item.path();
            if p.extension().and_then(|s| s.to_str()) != Some("jsonl") {
                continue;
            }
            let Ok(sm) = fs::symlink_metadata(&p) else {
                continue;
            };
            if sm.file_type().is_symlink() || !sm.is_file() {
                continue;
            }
            stamped.push((p, FileStamp::from_meta(&sm)));
        }
        if stamped.is_empty() {
            return None;
        }
        stamped.sort_unstable_by(|a, b| a.0.cmp(&b.0));
        let newest = stamped
            .iter()
            .map(|(_, st)| st.mtime_ms())
            .max()
            .unwrap_or(0);
        let segments = stamped.iter().map(|(p, _)| p.clone()).collect();
        Some(DiscoveredSession {
            session_id: name.to_string(),
            bundle_dir: path,
            segments,
            segment_stamps: stamped,
            mtime_ms: newest,
            is_bundle_dir: true,
        })
    } else if meta.is_file() && path.extension().and_then(|s| s.to_str()) == Some("jsonl") {
        let sid = name.strip_suffix(".jsonl").unwrap_or(name);
        if !is_valid_session_id(sid) {
            return None;
        }
        let st = FileStamp::from_meta(&meta);
        let mtime = st.mtime_ms();
        Some(DiscoveredSession {
            session_id: sid.to_string(),
            bundle_dir: path.clone(),
            segments: vec![path.clone()],
            segment_stamps: vec![(path, st)],
            mtime_ms: mtime,
            is_bundle_dir: false,
        })
    } else {
        None
    }
}

/// Direct $O(1)$ lookup for a single session by `sid` without scanning the whole sessions directory.
fn discover_single_session(root: &Path, sid: &str) -> Option<DiscoveredSession> {
    if !is_valid_session_id(sid) || !root.is_dir() {
        return None;
    }
    let canon_root = fs::canonicalize(root).ok()?;
    let bundle_path = canon_root.join(sid);
    if let Some(found) = inspect_session_entry(&canon_root, bundle_path, sid) {
        return Some(found);
    }
    let flat_name = format!("{sid}.jsonl");
    let flat_path = canon_root.join(&flat_name);
    inspect_session_entry(&canon_root, flat_path, &flat_name)
}

fn discover_project_sessions(root: &Path) -> Vec<DiscoveredSession> {
    if !root.is_dir() {
        return Vec::new();
    }
    let Ok(canon_root) = fs::canonicalize(root) else {
        return Vec::new();
    };
    let Ok(entries) = fs::read_dir(&canon_root) else {
        return Vec::new();
    };
    let mut found = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        let name = entry.file_name().to_string_lossy().to_string();
        if let Some(sess) = inspect_session_entry(&canon_root, path, &name) {
            found.push(sess);
        }
    }
    found.sort_unstable_by(|a, b| {
        b.mtime_ms
            .cmp(&a.mtime_ms)
            .then_with(|| a.session_id.cmp(&b.session_id))
    });
    found
}

fn collapse_ws(raw: &str) -> String {
    raw.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn truncate_chars(raw: &str, max_chars: usize) -> String {
    if raw.chars().count() <= max_chars {
        raw.to_string()
    } else {
        let mut s: String = raw.chars().take(max_chars.saturating_sub(1)).collect();
        s.push('…');
        s
    }
}

pub(crate) fn bound_utf8(raw: &str, max_bytes: usize) -> String {
    if raw.len() <= max_bytes {
        return raw.to_string();
    }
    format!(
        "{}\n[truncated session output]",
        selt_shared::truncate_utf8(raw, max_bytes)
    )
}

fn extract_record_text(record: &Value) -> Option<(String, String, u64)> {
    let seq = record
        .get("storageSeq")
        .or_else(|| record.get("storage_seq"))
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let msg = record.get("message").unwrap_or(record);
    let role = msg
        .get("role")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    if role.is_empty() {
        return None;
    }
    let content = msg.get("content")?;
    let mut texts = Vec::new();
    match content {
        Value::String(s) => {
            if !s.trim().is_empty() {
                texts.push(truncate_chars(s, 2_000));
            }
        }
        Value::Array(blocks) => {
            for block in blocks {
                let ty = block.get("type").and_then(Value::as_str).unwrap_or("");
                if matches!(ty, "thinking" | "redacted_thinking" | "reasoning") {
                    continue;
                }
                match ty {
                    "text" => {
                        if let Some(t) = block.get("text").and_then(Value::as_str)
                            && !t.trim_start().starts_with("[meter] ")
                        {
                            texts.push(truncate_chars(t, 2_000));
                        }
                    }
                    "tool_use" => {
                        if let Some(name) = block.get("name").and_then(Value::as_str) {
                            texts.push(format!("[{name}]"));
                        }
                        if let Some(inp) = block.get("input").and_then(Value::as_object) {
                            for key in TOOL_SEARCH_KEYS {
                                if let Some(val) = inp.get(key).and_then(Value::as_str) {
                                    texts.push(truncate_chars(val, 400));
                                }
                            }
                        }
                    }
                    "tool_result" => {
                        let c = tool_result_text(block);
                        if !c.is_empty() {
                            texts.push(truncate_chars(&c, 1_000));
                        }
                    }
                    _ => {}
                }
            }
        }
        _ => return None,
    }
    let joined = collapse_ws(&texts.join(" "));
    if joined.is_empty() {
        None
    } else {
        Some((role, joined, seq))
    }
}

#[derive(Clone)]
struct CachedSessionSummary {
    segment_stamps: Vec<(PathBuf, FileStamp)>,
    model: Option<String>,
    effort: Option<String>,
    msg_count: usize,
    first_user: String,
}

const MAX_CACHED_SESSION_SUMMARIES: usize = 512;

fn session_summary_cache() -> &'static RwLock<HashMap<PathBuf, CachedSessionSummary>> {
    static CACHE: OnceLock<RwLock<HashMap<PathBuf, CachedSessionSummary>>> = OnceLock::new();
    CACHE.get_or_init(|| RwLock::new(HashMap::new()))
}

/// Zero-allocation predicate checking whether `val` would produce non-empty text from
/// `extract_record_text` (used once `first_user` has already been captured during `list`).
/// Mirrors `extract_record_text` for both wrapped `{"message": ...}` and flat legacy records.
fn has_non_empty_record_text(val: &Value) -> bool {
    let msg = val.get("message").unwrap_or(val);
    let role = msg.get("role").and_then(Value::as_str).unwrap_or("");
    if role.is_empty() {
        return false;
    }
    match msg.get("content") {
        Some(Value::String(s)) => !s.trim().is_empty(),
        Some(Value::Array(blocks)) => blocks.iter().any(|b| {
            let ty = b.get("type").and_then(Value::as_str).unwrap_or("");
            match ty {
                "text" => b.get("text").and_then(Value::as_str).is_some_and(|t| {
                    !t.trim().is_empty() && !t.trim_start().starts_with("[meter] ")
                }),
                "tool_use" => true,
                "tool_result" => !tool_result_text(b).trim().is_empty(),
                _ => false,
            }
        }),
        _ => false,
    }
}

fn summarize_session_meta(
    s: &DiscoveredSession,
) -> (Option<String>, Option<String>, usize, String) {
    let now_secs = selt_shared::now_secs();
    let any_coarse_recent = s
        .segment_stamps
        .iter()
        .any(|(_, st)| st.is_coarse_recent(now_secs));
    if !any_coarse_recent
        && let Ok(guard) = session_summary_cache().read()
        && let Some(hit) = guard.get(&s.bundle_dir)
        && hit.segment_stamps == s.segment_stamps
    {
        return (
            hit.model.clone(),
            hit.effort.clone(),
            hit.msg_count,
            hit.first_user.clone(),
        );
    }

    let mut model: Option<String> = None;
    let mut effort: Option<String> = None;
    let mut msg_count = 0usize;
    let mut first_user = String::new();
    let mut lines_read = 0usize;

    for (seg, stamp) in &s.segment_stamps {
        if stamp.len > MAX_SEARCH_FILE_BYTES {
            continue;
        }
        let Ok(file) = File::open(seg) else {
            continue;
        };
        read_jsonl_lines_lossy(file, MAX_SEARCH_LINES.saturating_sub(lines_read), |line| {
            lines_read += 1;
            let trimmed = line.trim();
            if trimmed.is_empty() {
                return true;
            }
            let tb = trimmed.as_bytes();
            let maybe_msg = memchr::memmem::find(tb, b"\"message\"").is_some();
            let maybe_set = !maybe_msg && memchr::memmem::find(tb, b"\"settings\"").is_some();
            if !maybe_msg && !maybe_set {
                return true;
            }
            let Ok(val) = serde_json::from_str::<Value>(trimmed) else {
                return true;
            };
            let ty = val.get("type").and_then(Value::as_str).unwrap_or("");
            if ty == "settings" {
                if let Some(m) = val.get("model").and_then(Value::as_str) {
                    model = Some(m.to_string());
                }
                if let Some(e) = val.get("effort").and_then(Value::as_str) {
                    effort = Some(e.to_string());
                }
            } else if ty == "message" {
                if first_user.is_empty() {
                    if let Some((role, text, _)) = extract_record_text(&val) {
                        msg_count += 1;
                        if role == "user" {
                            first_user = truncate_chars(&text, 140);
                        }
                    }
                } else if has_non_empty_record_text(&val) {
                    msg_count += 1;
                }
            }
            true
        });
    }

    if let Ok(mut guard) = session_summary_cache().write() {
        if guard.len() >= MAX_CACHED_SESSION_SUMMARIES && !guard.contains_key(&s.bundle_dir) {
            guard.clear();
        }
        guard.insert(
            s.bundle_dir.clone(),
            CachedSessionSummary {
                segment_stamps: s.segment_stamps.clone(),
                model: model.clone(),
                effort: effort.clone(),
                msg_count,
                first_user: first_user.clone(),
            },
        );
    }

    (model, effort, msg_count, first_user)
}

fn centered_snippet_with_lower(haystack: &str, lower: &str, needle_lower: &str) -> String {
    let Some(byte_idx) = lower.find(needle_lower) else {
        return truncate_chars(haystack, SNIPPET_CHARS);
    };
    let char_idx = lower[..byte_idx].chars().count();
    let total_chars = haystack.chars().count();
    if total_chars <= SNIPPET_CHARS {
        return haystack.to_string();
    }
    let half = SNIPPET_CHARS / 2;
    let start = char_idx.saturating_sub(half);
    let end = (start + SNIPPET_CHARS).min(total_chars);
    let start = end.saturating_sub(SNIPPET_CHARS);
    let mut out = String::with_capacity(SNIPPET_CHARS + 8);
    if start > 0 {
        out.push('…');
    }
    for ch in haystack.chars().skip(start).take(end - start) {
        out.push(ch);
    }
    if end < total_chars {
        out.push('…');
    }
    out
}

fn format_replay_message(msg: &ReplayMessage, include_tool_results: bool) -> Option<String> {
    let role = match msg.role {
        MessageRole::User => "user",
        MessageRole::Assistant => "assistant",
    };
    let mut parts = Vec::new();
    match &msg.content {
        ReplayContent::Text(t) => {
            let trimmed = t.trim();
            if !trimmed.is_empty() {
                parts.push(truncate_chars(trimmed, 3_000));
            }
        }
        ReplayContent::Blocks(blocks) => {
            for block in blocks {
                let ty = block.get("type").and_then(Value::as_str).unwrap_or("");
                if matches!(ty, "thinking" | "redacted_thinking" | "reasoning") {
                    continue;
                }
                match ty {
                    "text" => {
                        if let Some(t) = block.get("text").and_then(Value::as_str) {
                            let trimmed = t.trim();
                            if !trimmed.is_empty() && !trimmed.starts_with("[meter] ") {
                                parts.push(truncate_chars(trimmed, 3_000));
                            }
                        }
                    }
                    "tool_use" => {
                        let name = block.get("name").and_then(Value::as_str).unwrap_or("tool");
                        let summary_arg =
                            block
                                .get("input")
                                .and_then(Value::as_object)
                                .and_then(|obj| {
                                    TOOL_SEARCH_KEYS
                                        .iter()
                                        .find_map(|k| {
                                            obj.get(*k)
                                                .and_then(Value::as_str)
                                                .map(|v| format!("{k}={}", truncate_chars(v, 100)))
                                        })
                                        .or_else(|| {
                                            obj.get("action")
                                                .and_then(Value::as_str)
                                                .map(|v| format!("action={v}"))
                                        })
                                });
                        match summary_arg {
                            Some(arg) => parts.push(format!("[tool_use: {name}({arg})]")),
                            None => parts.push(format!("[tool_use: {name}]")),
                        }
                    }
                    "tool_result" => {
                        let is_err = block
                            .get("is_error")
                            .and_then(Value::as_bool)
                            .unwrap_or(false);
                        let raw = tool_result_text(block);
                        let tag = if is_err { "error" } else { "ok" };
                        if include_tool_results && !raw.trim().is_empty() {
                            parts.push(format!(
                                "[tool_result ({tag})]: {}",
                                truncate_chars(raw.trim(), TOOL_RESULT_PREVIEW_CHARS)
                            ));
                        } else {
                            parts.push(format!(
                                "[tool_result ({tag}, {} chars)]",
                                raw.chars().count()
                            ));
                        }
                    }
                    _ => {}
                }
            }
        }
    }
    if parts.is_empty() {
        return None;
    }
    Some(format!(
        "#{seq} [{role}]\n{}",
        parts.join("\n"),
        seq = msg.sseq
    ))
}

fn load_messages_fallback(segments: &[PathBuf]) -> Vec<ReplayMessage> {
    let mut out = Vec::new();
    for seg in segments {
        if fs::metadata(seg)
            .map(|m| m.len() > MAX_SEARCH_FILE_BYTES)
            .unwrap_or(true)
        {
            continue;
        }
        let Ok(file) = File::open(seg) else {
            continue;
        };
        read_jsonl_lines_lossy(file, MAX_SEARCH_LINES, |line| {
            let trimmed = line.trim();
            if trimmed.is_empty() {
                return true;
            }
            let Ok(val) = serde_json::from_str::<Value>(trimmed) else {
                return true;
            };
            if val.get("type").and_then(Value::as_str) != Some("message") {
                return true;
            }
            let seq = val.get("storageSeq").and_then(Value::as_u64).unwrap_or(0);
            if let Some(msg_val) = val.get("message")
                && let Ok(mut msg) = serde_json::from_value::<ReplayMessage>(msg_val.clone())
            {
                if msg.sseq == 0 {
                    msg.sseq = seq;
                }
                out.push(msg);
            }
            true
        });
    }
    out
}

const LIVE_LIST_TIMEOUT: Duration = Duration::from_secs(2);
const SESSION_SEND_TIMEOUT: Duration = Duration::from_secs(15);
const PLAN_BOARD_READ_TIMEOUT: Duration = Duration::from_secs(10);
const PLAN_BOARD_POST_TIMEOUT: Duration = Duration::from_secs(15);

fn non_empty_env(name: &str) -> Option<String> {
    std::env::var(name)
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

pub(crate) fn fetch_live_sessions_from_env() -> Vec<Value> {
    let Some(target) = discover_cli_target() else {
        return Vec::new();
    };
    fetch_live_sessions(&target)
}

pub(crate) fn read_live_session_from_env(
    target_tid: Option<&str>,
    target_sid: Option<&str>,
) -> Result<String, String> {
    let Some(target) = discover_cli_target() else {
        return Err("host session socket is unavailable".to_string());
    };
    send_host_session_read(&target, target_tid, target_sid, None, Some(30), true)
}

fn fetch_live_sessions(target: &CliDiscoveryTarget) -> Vec<Value> {
    let mut cmd = json!({ "type": "session_list_live" });
    if let Some(obj) = cmd.as_object_mut() {
        if let Some(tid) = non_empty_env("SELT_TERMINAL_ID") {
            obj.insert("terminalId".into(), json!(tid));
        }
        if let Some(pkey) = non_empty_env("SELT_PROJECT_KEY") {
            obj.insert("projectKey".into(), json!(pkey));
        }
        if std::env::var("SELT_WORLDLINE_CANDIDATE").as_deref() == Ok("1") {
            obj.insert("worldlineCandidate".into(), json!(true));
        }
    }
    let Ok(resp) = send_cli_request(target, &cmd, LIVE_LIST_TIMEOUT) else {
        return Vec::new();
    };
    if !resp.ok {
        return Vec::new();
    }
    resp.data
        .as_ref()
        .and_then(|d| d.get("sessions"))
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default()
}

#[derive(Debug, Clone)]
pub struct SessionReadOutput {
    pub session_id: String,
    pub model: Option<String>,
    pub effort: Option<String>,
    pub total_messages: usize,
    pub start: usize,
    pub end: usize,
    pub text: String,
}

fn search_one_discovered_session(
    s: &DiscoveredSession,
    terms: &[String],
    prefilter_ac: Option<&(AhoCorasick, u64)>,
    max_hits: usize,
) -> Vec<Value> {
    let mut local_hits = Vec::new();
    let mut lines_scanned = 0usize;
    let mut session_name = s
        .is_bundle_dir
        .then(|| read_session_meta(&s.bundle_dir).map(|m| m.name))
        .flatten();
    let mut matched_session = false;
    for (seg, stamp) in &s.segment_stamps {
        if stamp.len > MAX_SEARCH_FILE_BYTES {
            continue;
        }
        let Ok(file) = File::open(seg) else {
            continue;
        };
        let mut hit_limit = false;
        read_jsonl_lines_lossy(
            file,
            MAX_SEARCH_LINES.saturating_sub(lines_scanned),
            |line| {
                lines_scanned += 1;
                let trimmed = line.trim();
                if trimmed.is_empty() {
                    return true;
                }
                if let Some((ac, target_mask)) = prefilter_ac
                    && memchr::memmem::find(trimmed.as_bytes(), b"\\u").is_none()
                {
                    let mut seen = 0u64;
                    for m in ac.find_overlapping_iter(trimmed.as_bytes()) {
                        seen |= 1u64 << m.pattern().as_usize();
                        if seen == *target_mask {
                            break;
                        }
                    }
                    if seen != *target_mask {
                        return true;
                    }
                }
                let Ok(val) = serde_json::from_str::<Value>(trimmed) else {
                    return true;
                };
                let Some((role, text, seq)) = extract_record_text(&val) else {
                    return true;
                };
                let lower = text.to_lowercase();
                if terms.iter().all(|t| lower.contains(t.as_str())) {
                    if session_name.is_none() {
                        session_name = read_first_user_prompt_from_bundle(&s.bundle_dir)
                            .and_then(|p| derive_session_name_from_prompt(&p));
                    }
                    matched_session = true;
                    local_hits.push(json!({
                        "session_id": s.session_id,
                        "name": session_name,
                        "storage_seq": seq,
                        "role": role,
                        "updated_at_ms": s.mtime_ms,
                        "snippet": centered_snippet_with_lower(&text, &lower, &terms[0]),
                    }));
                    if local_hits.len() >= max_hits {
                        hit_limit = true;
                        return false;
                    }
                }
                true
            },
        );
        if hit_limit {
            break;
        }
    }
    if !matched_session
        && local_hits.len() < max_hits
        && let Some(ref name) = session_name
        && {
            let lower_name = name.to_lowercase();
            terms.iter().all(|t| lower_name.contains(t.as_str()))
        }
    {
        local_hits.push(json!({
            "session_id": s.session_id,
            "name": name,
            "storage_seq": 0,
            "role": "session",
            "updated_at_ms": s.mtime_ms,
            "snippet": name,
        }));
    }
    local_hits
}

/// Search saved Selt agent session transcripts under `sessions_root`.
pub fn search_project_sessions(
    root: &Path,
    raw_query: &str,
    limit: Option<usize>,
) -> Result<Value, String> {
    let raw_query = raw_query.trim();
    if raw_query.is_empty() {
        return Err("error: sessions search requires non-empty query".to_string());
    }
    let capped_q: String = raw_query.chars().take(MAX_QUERY_CHARS).collect();
    let terms: Vec<String> = capped_q
        .split_whitespace()
        .map(str::to_lowercase)
        .filter(|t| !t.is_empty())
        .collect();
    if terms.is_empty() {
        return Err("error: sessions search requires non-empty query".to_string());
    }
    let limit = limit
        .map(|n| n.clamp(1, MAX_SEARCH_HITS))
        .unwrap_or(DEFAULT_LIST_LIMIT);

    let prefilter_terms: Vec<&str> = terms
        .iter()
        .map(String::as_str)
        .filter(|t| !t.is_empty() && t.is_ascii() && !t.contains(['"', '\\', '/', '[', ']']))
        .take(64)
        .collect();
    let prefilter_ac: Option<(AhoCorasick, u64)> = if prefilter_terms.is_empty() {
        None
    } else {
        AhoCorasickBuilder::new()
            .ascii_case_insensitive(true)
            .match_kind(MatchKind::Standard)
            .build(&prefilter_terms)
            .ok()
            .map(|ac| {
                let mask = if prefilter_terms.len() == 64 {
                    u64::MAX
                } else {
                    (1u64 << prefilter_terms.len()) - 1
                };
                (ac, mask)
            })
    };
    let discovered = discover_project_sessions(root);
    let mut hits = Vec::new();
    if discovered.len() <= 2 {
        for s in &discovered {
            let rem = limit.saturating_sub(hits.len());
            if rem == 0 {
                break;
            }
            hits.extend(search_one_discovered_session(
                s,
                &terms,
                prefilter_ac.as_ref(),
                rem,
            ));
        }
    } else {
        // Scan sessions in parallel wave batches preserving exact newest-first order and
        // exiting as soon as `limit` hits are collected.
        let batch_size = search_worker_threads().min(discovered.len());
        let terms_ref = &terms;
        let ac_ref = prefilter_ac.as_ref();
        for batch in discovered.chunks(batch_size) {
            let rem = limit.saturating_sub(hits.len());
            if rem == 0 {
                break;
            }
            let batch_results: Vec<Vec<Value>> = std::thread::scope(|scope| {
                let handles: Vec<_> = batch
                    .iter()
                    .map(|s| {
                        scope
                            .spawn(move || search_one_discovered_session(s, terms_ref, ac_ref, rem))
                    })
                    .collect();
                handles
                    .into_iter()
                    .map(|h| h.join().unwrap_or_default())
                    .collect()
            });
            for part in batch_results {
                for h in part {
                    hits.push(h);
                    if hits.len() >= limit {
                        break;
                    }
                }
                if hits.len() >= limit {
                    break;
                }
            }
            if hits.len() >= limit {
                break;
            }
        }
    }
    Ok(json!({
        "query": capped_q,
        "hits": hits,
    }))
}

struct WindowedSessionRead {
    model: Option<String>,
    effort: Option<String>,
    total: usize,
    start: usize,
    end: usize,
    messages: Vec<ReplayMessage>,
}

/// Fast windowed transcript reader when segments have no `"revision"` records and no trailing
/// orphan `tool_use` recovery needed: scans byte spans without JSON-parsing non-window messages,
/// and parses ONLY the `limit` messages inside `start..end` plus the latest `settings` record.
fn try_read_windowed_session(
    target: &DiscoveredSession,
    offset: Option<usize>,
    limit: usize,
) -> Option<WindowedSessionRead> {
    let mut raw_segs: Vec<Vec<u8>> = Vec::with_capacity(target.segment_stamps.len());
    let mut msg_spans: Vec<(usize, usize, usize)> = Vec::new();
    let mut settings_spans: Vec<(usize, usize, usize)> = Vec::new();

    for (seg_idx, (seg_path, stamp)) in target.segment_stamps.iter().enumerate() {
        if stamp.len > MAX_SEARCH_FILE_BYTES {
            return None;
        }
        let bytes = fs::read(seg_path).ok()?;
        // Any revision record (`Prune`/`Truncate`/`Summarize`) must replay in full for exactness.
        if memchr::memmem::find(&bytes, b"\"revision\"").is_some() {
            return None;
        }
        #[derive(serde::Deserialize)]
        struct TopLevelRecordType<'a> {
            #[serde(rename = "type", default)]
            ty: Option<&'a str>,
        }

        let mut line_start = 0usize;
        while line_start < bytes.len() {
            let line_end = memchr::memchr(b'\n', &bytes[line_start..])
                .map_or(bytes.len(), |off| line_start + off);
            let trimmed = bytes[line_start..line_end].trim_ascii();
            if !trimmed.is_empty() {
                if !trimmed.ends_with(b"}") {
                    // Truncated/corrupt trailing line: fall back to full replay.
                    return None;
                }
                // Fast O(1) prefix classification for canonical `StoredSessionRecord` JSONL
                // (`#[serde(tag = "type")]` serializes `"type"` first); falls back to exact
                // top-level `"type"` deserialization for arbitrary key orderings (never fooled
                // by nested `"type":"message"` fields).
                if trimmed.starts_with(b"{\"type\":\"message\",")
                    || trimmed.starts_with(b"{\"type\": \"message\",")
                {
                    msg_spans.push((seg_idx, line_start, line_end));
                } else if trimmed.starts_with(b"{\"type\":\"settings\",")
                    || trimmed.starts_with(b"{\"type\": \"settings\",")
                {
                    settings_spans.push((seg_idx, line_start, line_end));
                } else if trimmed.starts_with(b"{\"type\":\"checkpoint\"")
                    || trimmed.starts_with(b"{\"type\": \"checkpoint\"")
                    || trimmed.starts_with(b"{\"type\":\"usage\"")
                    || trimmed.starts_with(b"{\"type\": \"usage\"")
                {
                    // Known non-message metadata record; safe to skip.
                } else {
                    let parsed: TopLevelRecordType<'_> = serde_json::from_slice(trimmed).ok()?;
                    match parsed.ty {
                        Some("message") => msg_spans.push((seg_idx, line_start, line_end)),
                        Some("settings") => settings_spans.push((seg_idx, line_start, line_end)),
                        Some("checkpoint" | "usage") => {}
                        _ => return None,
                    }
                }
            }
            line_start = if line_end < bytes.len() {
                line_end + 1
            } else {
                bytes.len()
            };
        }
        raw_segs.push(bytes);
    }

    // If the final message may carry trailing orphan `tool_use` blocks (crashed turn), fall back
    // to full `replay_without_blobs` so synthetic orphan `tool_result` recovery runs identically.
    if target.is_bundle_dir
        && let Some(&(seg_idx, ls, le)) = msg_spans.last()
        && memchr::memmem::find(&raw_segs[seg_idx][ls..le], b"\"tool_use\"").is_some()
    {
        return None;
    }

    let mut model: Option<String> = None;
    let mut effort: Option<String> = None;
    for &(seg_idx, ls, le) in &settings_spans {
        if let Ok(line) = std::str::from_utf8(&raw_segs[seg_idx][ls..le])
            && let Ok(val) = serde_json::from_str::<Value>(line.trim())
            && val.get("type").and_then(Value::as_str) == Some("settings")
        {
            if let Some(m) = val.get("model").and_then(Value::as_str) {
                model = Some(m.to_string());
            }
            if let Some(e) = val.get("effort").and_then(Value::as_str) {
                effort = Some(e.to_string());
            }
        }
    }

    let total = msg_spans.len();
    let start = match offset {
        Some(off) => off.min(total),
        None => total.saturating_sub(limit),
    };
    let end = (start + limit).min(total);

    let mut window_msgs = Vec::with_capacity(end.saturating_sub(start));
    for &(seg_idx, ls, le) in &msg_spans[start..end] {
        let line = std::str::from_utf8(&raw_segs[seg_idx][ls..le]).ok()?;
        let val: Value = serde_json::from_str(line.trim()).ok()?;
        if val.get("type").and_then(Value::as_str) != Some("message") {
            return None;
        }
        let seq = val.get("storageSeq").and_then(Value::as_u64).unwrap_or(0);
        let msg_val = val.get("message")?;
        let mut msg: ReplayMessage = serde_json::from_value(msg_val.clone()).ok()?;
        if seq > 0 {
            msg.sseq = seq;
        }
        window_msgs.push(msg);
    }

    Some(WindowedSessionRead {
        model,
        effort,
        total,
        start,
        end,
        messages: window_msgs,
    })
}

/// Read a saved Selt agent session transcript under `sessions_root`.
pub fn read_project_session(
    root: &Path,
    sid: &str,
    offset: Option<usize>,
    limit: Option<usize>,
    include_tool_results: bool,
) -> Result<SessionReadOutput, String> {
    let sid = sid.trim();
    if !is_valid_session_id(sid) {
        return Err("error: invalid or missing session_id".to_string());
    }
    let Some(target) = discover_single_session(root, sid) else {
        return Err(format!(
            "error: session '{sid}' not found in current project"
        ));
    };
    let limit = limit
        .map(|n| n.clamp(1, MAX_READ_MESSAGES))
        .unwrap_or(DEFAULT_READ_LIMIT);

    let WindowedSessionRead {
        model,
        effort,
        total,
        start,
        end,
        messages: window_msgs,
    } = if let Some(fast) = try_read_windowed_session(&target, offset, limit) {
        fast
    } else {
        let (model, effort, messages) = if target.is_bundle_dir {
            match SessionBundle::new(&target.bundle_dir).replay_without_blobs(None) {
                Ok(replayed)
                    if !(replayed.messages.is_empty()
                        && replayed.last_seq == 0
                        && !target.segments.is_empty()) =>
                {
                    (replayed.model, replayed.effort, replayed.messages)
                }
                _ => {
                    let (m, e, _, _) = summarize_session_meta(&target);
                    (m, e, load_messages_fallback(&target.segments))
                }
            }
        } else {
            let (m, e, _, _) = summarize_session_meta(&target);
            (m, e, load_messages_fallback(&target.segments))
        };
        let total = messages.len();
        let start = match offset {
            Some(off) => off.min(total),
            None => total.saturating_sub(limit),
        };
        let end = (start + limit).min(total);
        WindowedSessionRead {
            model,
            effort,
            total,
            start,
            end,
            messages: messages[start..end].to_vec(),
        }
    };

    let formatted: Vec<String> = window_msgs
        .iter()
        .filter_map(|m| format_replay_message(m, include_tool_results))
        .collect();

    let header = format!(
        "[Session {sid} — historical transcript | model={} | effort={} | messages {start}..{end} of {total}]",
        model.as_deref().unwrap_or("unknown"),
        effort.as_deref().unwrap_or("unknown"),
    );
    let body = if formatted.is_empty() {
        format!("{header}\n(no messages in range)")
    } else {
        format!("{header}\n\n{}", formatted.join("\n\n"))
    };
    Ok(SessionReadOutput {
        session_id: sid.to_string(),
        model,
        effort,
        total_messages: total,
        start,
        end,
        text: bound_utf8(&body, MAX_OUTPUT_BYTES),
    })
}

pub fn run_sessions(ctx: &ToolContext, input: &Value) -> ToolExecResult {
    run_sessions_with_options(ctx, input, discover_cli_target(), 0)
}

pub fn run_sessions_with_hop(ctx: &ToolContext, input: &Value, current_hop: u8) -> ToolExecResult {
    run_sessions_with_options(ctx, input, discover_cli_target(), current_hop)
}

fn run_sessions_with_options(
    ctx: &ToolContext,
    input: &Value,
    cli_target: Option<CliDiscoveryTarget>,
    current_hop: u8,
) -> ToolExecResult {
    if ctx.cancel.load(Ordering::Relaxed) {
        return ToolExecResult::err("error: sessions cancelled");
    }
    let action = input
        .get("action")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim();

    match action {
        "send" => {
            return run_sessions_send(
                ctx,
                input,
                cli_target,
                current_hop,
                non_empty_env("SELT_TERMINAL_ID").as_deref(),
            );
        }
        "board_read" => {
            return run_sessions_board_read(
                Some(input),
                cli_target,
                non_empty_env("SELT_TERMINAL_ID").as_deref(),
            );
        }
        "board_post" => {
            return run_sessions_board_post(
                ctx,
                input,
                cli_target,
                current_hop,
                non_empty_env("SELT_TERMINAL_ID").as_deref(),
            );
        }
        "board_delete" => {
            return run_sessions_board_delete(
                ctx,
                input,
                cli_target,
                non_empty_env("SELT_TERMINAL_ID").as_deref(),
            );
        }
        "plan_add" => {
            return run_sessions_plan_add(
                ctx,
                input,
                cli_target,
                non_empty_env("SELT_TERMINAL_ID").as_deref(),
            );
        }
        "plan_claim" => {
            return run_sessions_plan_claim(
                ctx,
                input,
                cli_target,
                non_empty_env("SELT_TERMINAL_ID").as_deref(),
            );
        }
        "plan_claim_next" => {
            return run_sessions_plan_claim_next(
                ctx,
                cli_target,
                non_empty_env("SELT_TERMINAL_ID").as_deref(),
            );
        }
        "plan_wait" => {
            return run_sessions_plan_wait(
                ctx,
                input,
                cli_target,
                non_empty_env("SELT_TERMINAL_ID").as_deref(),
            );
        }
        "plan_submit_review" => {
            return run_sessions_plan_submit_review(
                ctx,
                input,
                cli_target,
                current_hop,
                non_empty_env("SELT_TERMINAL_ID").as_deref(),
            );
        }
        "plan_complete" => {
            return run_sessions_plan_complete(
                ctx,
                input,
                cli_target,
                current_hop,
                non_empty_env("SELT_TERMINAL_ID").as_deref(),
            );
        }
        "close" => {
            return run_sessions_close(
                ctx,
                input,
                cli_target,
                non_empty_env("SELT_TERMINAL_ID").as_deref(),
            );
        }
        "claims_list" => {
            return run_claims_list(cli_target, non_empty_env("SELT_TERMINAL_ID").as_deref());
        }
        "claims_acquire" => {
            return run_claims_acquire(
                ctx,
                input,
                cli_target,
                non_empty_env("SELT_TERMINAL_ID").as_deref(),
            );
        }
        "claims_release" => {
            return run_claims_release(
                ctx,
                input,
                cli_target,
                non_empty_env("SELT_TERMINAL_ID").as_deref(),
            );
        }
        "read" => {
            return run_sessions_read(ctx, input, cli_target);
        }
        _ => {}
    }

    let Some(root) = ctx.sessions_root.as_deref() else {
        return ToolExecResult::err("error: project sessions directory is unavailable");
    };

    match action {
        "list" => {
            if ctx.worldline_candidate {
                return ToolExecResult::refused(
                    "error: sessions list is disabled in worldline candidates",
                );
            }
            let limit = input
                .get("limit")
                .and_then(Value::as_u64)
                .map(|n| (n as usize).clamp(1, MAX_LIST_SESSIONS))
                .unwrap_or(DEFAULT_LIST_LIMIT);
            let live_entries = cli_target
                .as_ref()
                .map(fetch_live_sessions)
                .unwrap_or_default();
            let mut live_by_sid: BTreeMap<String, Value> = BTreeMap::new();
            for entry in &live_entries {
                if let Some(sid) = entry
                    .get("sessionId")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    live_by_sid.insert(sid.to_string(), entry.clone());
                }
            }

            let discovered = discover_project_sessions(root);
            let disk_sids: BTreeSet<String> =
                discovered.iter().map(|s| s.session_id.clone()).collect();

            let env_tid = non_empty_env("SELT_TERMINAL_ID");
            let mut items: Vec<Value> = Vec::new();
            let mut unseen_live_count = 0usize;
            for entry in &live_entries {
                let kind = entry.get("kind").and_then(Value::as_str);
                if kind == Some("shell") {
                    continue;
                }
                let sid = entry
                    .get("sessionId")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty());
                if let Some(s) = sid
                    && disk_sids.contains(s)
                {
                    continue;
                }
                let tid = entry
                    .get("terminalId")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty());
                // Include live external CLI tabs even before they report a session_id so
                // selt-agent can discover and address them by terminal_id immediately.
                if sid.is_none() && tid.is_none() {
                    continue;
                }
                unseen_live_count += 1;
                if items.len() >= limit {
                    continue;
                }
                let is_current = entry
                    .get("isSelf")
                    .and_then(Value::as_bool)
                    .unwrap_or(false)
                    || sid.is_some_and(|s| ctx.current_session_id.as_deref() == Some(s))
                    || tid.is_some_and(|t| env_tid.as_deref() == Some(t));
                let mut item = json!({
                    "session_id": sid,
                    "name": entry.get("title").and_then(Value::as_str),
                    "is_current": is_current,
                    "live": true,
                    "terminal_id": tid,
                    "busy": entry.get("busy").and_then(Value::as_bool),
                    "handoff_parent_terminal_id": entry
                        .get("parentTerminalId")
                        .or_else(|| entry.get("handoffParentTerminalId"))
                        .and_then(Value::as_str),
                });
                if let Some(obj) = item.as_object_mut() {
                    if let Some(k) = kind {
                        obj.insert("kind".into(), json!(k));
                    }
                    if let Some(cli) = entry.get("cli").and_then(Value::as_str) {
                        obj.insert("cli".into(), json!(cli));
                    }
                    if let Some(msgable) = entry.get("messageable").and_then(Value::as_bool) {
                        obj.insert("messageable".into(), json!(msgable));
                    }
                    if let Some(seen) = entry.get("hooksSeen").and_then(Value::as_bool) {
                        obj.insert("hooks_seen".into(), json!(seen));
                    }
                    if let Some(exited) = entry.get("exited").and_then(Value::as_bool)
                        && exited
                    {
                        obj.insert("exited".into(), json!(true));
                    }
                    if let Some(m) = entry.get("model").and_then(Value::as_str) {
                        obj.insert("model".into(), json!(m));
                    }
                }
                items.push(item);
            }

            let disk_slice = &discovered[..discovered.len().min(limit.saturating_sub(items.len()))];
            let summaries: Vec<(Option<String>, Option<String>, usize, String)> =
                if disk_slice.len() >= 4 {
                    let workers = search_worker_threads().min(disk_slice.len());
                    let chunk_size = disk_slice.len().div_ceil(workers);
                    std::thread::scope(|scope| {
                        let handles: Vec<_> = disk_slice
                            .chunks(chunk_size)
                            .map(|chunk| {
                                scope.spawn(move || {
                                    chunk.iter().map(summarize_session_meta).collect::<Vec<_>>()
                                })
                            })
                            .collect();
                        let mut all = Vec::with_capacity(disk_slice.len());
                        for h in handles {
                            if let Ok(part) = h.join() {
                                all.extend(part);
                            }
                        }
                        all
                    })
                } else {
                    disk_slice.iter().map(summarize_session_meta).collect()
                };

            for (s, (model, effort, msg_count, preview)) in disk_slice.iter().zip(summaries) {
                let name = s
                    .is_bundle_dir
                    .then(|| read_session_meta(&s.bundle_dir).map(|m| m.name))
                    .flatten()
                    .or_else(|| derive_session_name_from_prompt(&preview));
                let is_current = ctx
                    .current_session_id
                    .as_deref()
                    .is_some_and(|cur| cur == s.session_id);
                let mut item = json!({
                    "session_id": s.session_id,
                    "name": name,
                    "is_current": is_current,
                    "updated_at_ms": s.mtime_ms,
                    "model": model,
                    "effort": effort,
                    "messages": msg_count,
                    "preview": preview,
                });
                if let Some(live) = live_by_sid.get(&s.session_id)
                    && let Some(obj) = item.as_object_mut()
                {
                    obj.insert("live".into(), json!(true));
                    if let Some(tid) = live.get("terminalId").and_then(Value::as_str) {
                        obj.insert("terminal_id".into(), json!(tid));
                    }
                    if let Some(busy) = live.get("busy").and_then(Value::as_bool) {
                        obj.insert("busy".into(), json!(busy));
                    }
                    if let Some(k) = live.get("kind").and_then(Value::as_str) {
                        obj.insert("kind".into(), json!(k));
                    }
                    if let Some(cli) = live.get("cli").and_then(Value::as_str) {
                        obj.insert("cli".into(), json!(cli));
                    }
                    if let Some(msgable) = live.get("messageable").and_then(Value::as_bool) {
                        obj.insert("messageable".into(), json!(msgable));
                    }
                    if let Some(seen) = live.get("hooksSeen").and_then(Value::as_bool) {
                        obj.insert("hooks_seen".into(), json!(seen));
                    }
                    if let Some(exited) = live.get("exited").and_then(Value::as_bool)
                        && exited
                    {
                        obj.insert("exited".into(), json!(true));
                    }
                    if let Some(parent_tid) = live
                        .get("parentTerminalId")
                        .or_else(|| live.get("handoffParentTerminalId"))
                        .and_then(Value::as_str)
                    {
                        obj.insert("handoff_parent_terminal_id".into(), json!(parent_tid));
                    }
                }
                items.push(item);
            }

            let payload = json!({
                "total": discovered.len() + unseen_live_count,
                "sessions": items,
            });
            ToolExecResult::ok(bound_utf8(
                &serde_json::to_string(&payload).unwrap_or_default(),
                MAX_OUTPUT_BYTES,
            ))
        }
        "search" => {
            if ctx.worldline_candidate {
                return ToolExecResult::refused(
                    "error: sessions search is disabled in worldline candidates",
                );
            }
            let raw_query = input
                .get("query")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim();
            if raw_query.is_empty() {
                return ToolExecResult::refused("error: sessions search requires non-empty query");
            }
            let limit = input
                .get("limit")
                .and_then(Value::as_u64)
                .map(|n| n as usize);
            match search_project_sessions(root, raw_query, limit) {
                Ok(payload) => ToolExecResult::ok(bound_utf8(
                    &serde_json::to_string(&payload).unwrap_or_default(),
                    MAX_OUTPUT_BYTES,
                )),
                Err(err) => ToolExecResult::refused(err),
            }
        }
        other => ToolExecResult::refused(format!(
            "error: unsupported sessions action '{other}' (expected list, search, read, send, close, board_read, board_post, board_delete, claims_list, claims_acquire, claims_release, plan_add, plan_claim, plan_claim_next, plan_wait, plan_submit_review, or plan_complete)"
        )),
    }
}

fn run_sessions_read(
    ctx: &ToolContext,
    input: &Value,
    cli_target: Option<CliDiscoveryTarget>,
) -> ToolExecResult {
    let sid = input
        .get("session_id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let tid = input
        .get("terminal_id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let include_tool_results = input
        .get("include_tool_results")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let limit = input
        .get("limit")
        .and_then(Value::as_u64)
        .map(|n| n as usize);
    let offset = input
        .get("offset")
        .and_then(Value::as_u64)
        .map(|n| n as usize);
    match (sid, tid) {
        (Some(_), Some(_)) => {
            ToolExecResult::refused("error: specify either session_id or terminal_id, not both")
        }
        (None, None) => ToolExecResult::refused("error: invalid or missing session_id"),
        (None, Some(target_tid)) => {
            if !is_valid_terminal_id(target_tid) {
                return ToolExecResult::refused("error: invalid terminal_id");
            }
            if ctx.worldline_candidate {
                return ToolExecResult::refused(
                    "error: reading sibling live terminals is disabled in worldline candidates",
                );
            }
            let Some(target) = cli_target else {
                return ToolExecResult::err(
                    "error: Selt desktop host socket unavailable for live terminal read",
                );
            };
            match send_host_session_read(
                &target,
                Some(target_tid),
                None,
                offset,
                limit,
                include_tool_results,
            ) {
                Ok(text) => ToolExecResult::ok(text),
                Err(err) => ToolExecResult::err(err),
            }
        }
        (Some(sid), None) => {
            if !is_valid_session_id(sid) {
                return ToolExecResult::refused("error: invalid or missing session_id");
            }
            let local_res = match ctx.sessions_root.as_deref() {
                Some(root) => read_project_session(root, sid, offset, limit, include_tool_results),
                None => Err("error: project sessions directory is unavailable".to_string()),
            };
            match local_res {
                Ok(out) => ToolExecResult::ok(out.text),
                Err(local_err) => {
                    if !ctx.worldline_candidate
                        && let Some(target) = cli_target
                        && let Ok(text) = send_host_session_read(
                            &target,
                            None,
                            Some(sid),
                            offset,
                            limit,
                            include_tool_results,
                        )
                    {
                        return ToolExecResult::ok(text);
                    }
                    ToolExecResult::err(local_err)
                }
            }
        }
    }
}

fn send_host_session_read(
    target: &CliDiscoveryTarget,
    target_tid: Option<&str>,
    target_sid: Option<&str>,
    offset: Option<usize>,
    limit: Option<usize>,
    include_tool_results: bool,
) -> Result<String, String> {
    let mut cmd = serde_json::Map::new();
    cmd.insert("type".into(), json!("session_read"));
    if let Some(tid) = target_tid {
        cmd.insert("targetTerminalId".into(), json!(tid));
    }
    if let Some(sid) = target_sid {
        cmd.insert("targetSessionId".into(), json!(sid));
    }
    if let Some(src_tid) = non_empty_env("SELT_TERMINAL_ID") {
        cmd.insert("sourceTerminalId".into(), json!(src_tid));
    }
    if let Some(pkey) = non_empty_env("SELT_PROJECT_KEY") {
        cmd.insert("projectKey".into(), json!(pkey));
    }
    if let Some(off) = offset {
        cmd.insert("offset".into(), json!(off));
    }
    if let Some(lim) = limit {
        cmd.insert("limit".into(), json!(lim));
    }
    if include_tool_results {
        cmd.insert("includeToolResults".into(), json!(true));
    }
    match send_cli_request(target, &Value::Object(cmd), PLAN_BOARD_READ_TIMEOUT) {
        Ok(resp) if resp.ok => {
            let text = resp
                .data
                .as_ref()
                .and_then(|d| d.get("text"))
                .and_then(Value::as_str)
                .unwrap_or("");
            Ok(bound_utf8(text, MAX_OUTPUT_BYTES))
        }
        Ok(resp) => Err(resp
            .error
            .unwrap_or_else(|| "error: session_read failed".to_string())),
        Err(err) => Err(format!("error: session_read: {err}")),
    }
}

fn run_sessions_send(
    ctx: &ToolContext,
    input: &Value,
    cli_target: Option<CliDiscoveryTarget>,
    current_hop: u8,
    env_tid: Option<&str>,
) -> ToolExecResult {
    if ctx.worldline_candidate {
        return ToolExecResult::refused("error: sessions send is disabled in worldline candidates");
    }

    let message = input
        .get("message")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("");
    if message.is_empty() {
        return ToolExecResult::refused("error: sessions send requires non-empty message");
    }
    if message.contains('\0') {
        return ToolExecResult::refused("error: sessions send message must not contain NUL bytes");
    }
    if message.chars().count() > MAX_SESSION_INBOX_BODY_CHARS {
        return ToolExecResult::refused(format!(
            "error: sessions send message exceeds {MAX_SESSION_INBOX_BODY_CHARS} chars"
        ));
    }

    let session_id = match input
        .get("session_id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        Some(sid) => {
            if !is_valid_session_id(sid) {
                return ToolExecResult::refused("error: invalid session_id");
            }
            Some(sid)
        }
        None => None,
    };

    let terminal_id = match input
        .get("terminal_id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        Some(tid) => {
            if !is_valid_terminal_id(tid) {
                return ToolExecResult::refused("error: invalid terminal_id");
            }
            Some(tid)
        }
        None => None,
    };

    if session_id.is_none() && terminal_id.is_none() {
        return ToolExecResult::refused("error: sessions send requires session_id or terminal_id");
    }

    let notify_on_done = input
        .get("notify_on_done")
        .and_then(Value::as_bool)
        .unwrap_or(false);

    if (session_id.is_some() && session_id == ctx.current_session_id.as_deref())
        || (terminal_id.is_some() && terminal_id == env_tid)
    {
        return ToolExecResult::refused("error: cannot send a message to the current session");
    }

    let next_hop = current_hop.saturating_add(1);
    let Some(target) = cli_target else {
        if next_hop > MAX_NO_PROGRESS_HOPS {
            return ToolExecResult::refused(format!(
                "Loop guard: {MAX_NO_PROGRESS_HOPS} consecutive inter-session messages occurred with no local file edits. Do not send pure acknowledgments; proceed with your own edits or summarize status for the user."
            ));
        }
        return ToolExecResult::err(
            "error: sessions send requires the Selt desktop app (SELT_CLI_SOCK is unavailable)",
        );
    };
    let hop_to_send = next_hop.min(MAX_NO_PROGRESS_HOPS.saturating_add(1));

    let mut cmd = json!({
        "type": "session_send",
        "message": message,
        "hop": hop_to_send,
        "notifyOnDone": notify_on_done,
    });
    if let Some(obj) = cmd.as_object_mut() {
        if let Some(sid) = session_id {
            obj.insert("targetSessionId".into(), json!(sid));
        }
        if let Some(tid) = terminal_id {
            obj.insert("targetTerminalId".into(), json!(tid));
        }
        if let Some(src_sid) = &ctx.current_session_id {
            obj.insert("sourceSessionId".into(), json!(src_sid));
        }
        if let Some(src_tid) = env_tid {
            obj.insert("sourceTerminalId".into(), json!(src_tid));
        }
        if let Some(pkey) = non_empty_env("SELT_PROJECT_KEY") {
            obj.insert("projectKey".into(), json!(pkey));
        }
        if std::env::var("SELT_WORLDLINE_CANDIDATE").as_deref() == Ok("1") {
            obj.insert("worldlineCandidate".into(), json!(true));
        }
    }

    match send_cli_request(&target, &cmd, SESSION_SEND_TIMEOUT) {
        Ok(resp) if resp.ok => {
            let msg = resp
                .message
                .unwrap_or_else(|| "Delivered message to target session".to_string());
            let details = resp
                .data
                .map(|d| format!("\n{}", serde_json::to_string(&d).unwrap_or_default()))
                .unwrap_or_default();
            ToolExecResult::ok(format!("{msg}{details}"))
        }
        Ok(resp) => {
            let err = resp
                .error
                .or(resp.message)
                .unwrap_or_else(|| format!("sessions send failed (exit {})", resp.exit_code));
            ToolExecResult::err(format!("error: {err}"))
        }
        Err(err) => ToolExecResult::err(format!("error: {err}")),
    }
}

pub(crate) fn bound_board_read_json(raw: &str, max_bytes: usize) -> String {
    if raw.len() <= max_bytes {
        return raw.to_string();
    }
    let Ok(mut val) = serde_json::from_str::<Value>(raw) else {
        return bound_utf8(raw, max_bytes);
    };
    let in_data = if val.get("notes").and_then(Value::as_array).is_some() {
        false
    } else if val
        .get("data")
        .and_then(|d| d.get("notes"))
        .and_then(Value::as_array)
        .is_some()
    {
        true
    } else {
        return bound_utf8(raw, max_bytes);
    };

    // Check compact serialized size first so pretty-printed JSON that already fits is never truncated.
    let compact = serde_json::to_string(&val).unwrap_or_default();
    if compact.len() <= max_bytes {
        return compact;
    }

    // Estimate excess bytes in O(N) once and drain the oldest prefix in a single shift
    // instead of O(N^2) `notes.remove(0)` + full `serde_json::to_string` per dropped note.
    let obj = if in_data {
        val.get_mut("data").and_then(Value::as_object_mut)
    } else {
        val.as_object_mut()
    };
    if let Some(obj) = obj {
        let overhead = if obj.contains_key("truncatedNotes") {
            0
        } else {
            22
        };
        let excess = compact
            .len()
            .saturating_sub(max_bytes)
            .saturating_add(overhead);
        if let Some(notes) = obj.get_mut("notes").and_then(Value::as_array_mut)
            && !notes.is_empty()
        {
            let mut drop_count = 0usize;
            let mut freed = 0usize;
            for note in notes.iter() {
                if freed >= excess {
                    break;
                }
                freed += serde_json::to_string(note).map_or(0, |s| s.len() + 1);
                drop_count += 1;
            }
            if drop_count > 0 {
                notes.drain(0..drop_count);
                obj.insert("truncatedNotes".into(), json!(true));
            }
        }
    }

    // Fine-tune if serialized framing differed by a few bytes (at most 1-2 iterations).
    loop {
        let serialized = serde_json::to_string(&val).unwrap_or_default();
        if serialized.len() <= max_bytes {
            return serialized;
        }
        let obj = if in_data {
            val.get_mut("data").and_then(Value::as_object_mut)
        } else {
            val.as_object_mut()
        };
        let Some(obj) = obj else {
            break;
        };
        let Some(notes) = obj.get_mut("notes").and_then(Value::as_array_mut) else {
            break;
        };
        if notes.is_empty() {
            break;
        }
        notes.remove(0);
        obj.insert("truncatedNotes".into(), json!(true));
    }

    let final_str = serde_json::to_string(&val).unwrap_or_default();
    if final_str.len() <= max_bytes {
        final_str
    } else {
        bound_utf8(&final_str, max_bytes)
    }
}

fn run_sessions_board_read(
    input: Option<&Value>,
    cli_target: Option<CliDiscoveryTarget>,
    env_tid: Option<&str>,
) -> ToolExecResult {
    let Some(target) = cli_target else {
        return ToolExecResult::err(
            "error: sessions board_read requires the Selt desktop app (SELT_CLI_SOCK is unavailable)",
        );
    };

    let mut cmd = json!({ "type": "plan_board_read" });
    if let Some(obj) = cmd.as_object_mut() {
        if let Some(tid) = env_tid {
            obj.insert("terminalId".into(), json!(tid));
        }
        if let Some(pkey) = non_empty_env("SELT_PROJECT_KEY") {
            obj.insert("projectKey".into(), json!(pkey));
        }
        if let Some(inp) = input {
            if let Some(t) = inp
                .get("topic")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                obj.insert("topic".into(), json!(t));
            }
            if let Some(k) = inp
                .get("kind")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                obj.insert("kind".into(), json!(k));
            }
        }
    }

    match send_cli_request(&target, &cmd, PLAN_BOARD_READ_TIMEOUT) {
        Ok(resp) if resp.ok => {
            let body = resp
                .data
                .as_ref()
                .map(|d| serde_json::to_string(d).unwrap_or_default())
                .unwrap_or_else(|| "{}".to_string());
            ToolExecResult::ok(bound_board_read_json(&body, MAX_OUTPUT_BYTES))
        }
        Ok(resp) => {
            let err = resp
                .error
                .or(resp.message)
                .unwrap_or_else(|| format!("sessions board_read failed (exit {})", resp.exit_code));
            ToolExecResult::err(format!("error: {err}"))
        }
        Err(err) => ToolExecResult::err(format!("error: {err}")),
    }
}

fn run_sessions_board_post(
    ctx: &ToolContext,
    input: &Value,
    cli_target: Option<CliDiscoveryTarget>,
    current_hop: u8,
    env_tid: Option<&str>,
) -> ToolExecResult {
    if ctx.worldline_candidate {
        return ToolExecResult::refused(
            "error: sessions board_post is disabled in worldline candidates",
        );
    }

    let message = input
        .get("message")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("");
    if message.is_empty() {
        return ToolExecResult::refused("error: sessions board_post requires non-empty message");
    }
    if message.contains('\0') {
        return ToolExecResult::refused(
            "error: sessions board_post message must not contain NUL bytes",
        );
    }
    if message.chars().count() > MAX_BOARD_NOTE_BODY_CHARS {
        return ToolExecResult::refused(format!(
            "error: sessions board_post message exceeds {MAX_BOARD_NOTE_BODY_CHARS} chars"
        ));
    }

    let topic = match input.get("topic").and_then(Value::as_str) {
        Some(raw) => {
            if raw.contains('\0') {
                return ToolExecResult::refused(
                    "error: sessions board_post topic must not contain NUL bytes",
                );
            }
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                None
            } else if trimmed.chars().count() > MAX_BOARD_NOTE_TOPIC_CHARS {
                return ToolExecResult::refused(format!(
                    "error: sessions board_post topic exceeds {MAX_BOARD_NOTE_TOPIC_CHARS} chars"
                ));
            } else {
                Some(trimmed)
            }
        }
        None => None,
    };

    let kind: Option<&'static str> = match input
        .get("kind")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        Some(raw) => match raw.to_ascii_lowercase().as_str() {
            "contract" => Some("contract"),
            "decision" => Some("decision"),
            "question" => Some("question"),
            "status" => Some("status"),
            "blocker" => Some("blocker"),
            _ => {
                return ToolExecResult::refused(format!(
                    "error: invalid kind '{raw}' (expected contract, decision, question, status, or blocker)"
                ));
            }
        },
        None => None,
    };

    let broadcast = input
        .get("broadcast")
        .and_then(Value::as_bool)
        .unwrap_or(kind != Some("status"));

    let notify_terminals = match input.get("notify_terminals") {
        None | Some(Value::Null) => Vec::new(),
        Some(raw_val) => {
            let Some(arr) = raw_val.as_array() else {
                return ToolExecResult::refused(
                    "error: sessions board_post notify_terminals must be an array of terminal IDs",
                );
            };
            if arr.len() > 16 {
                return ToolExecResult::refused(
                    "error: sessions board_post notify_terminals exceeds 16 entries",
                );
            }
            let mut out = Vec::with_capacity(arr.len());
            for item in arr {
                let Some(tid) = item.as_str().map(str::trim) else {
                    return ToolExecResult::refused(
                        "error: sessions board_post notify_terminals entries must be strings",
                    );
                };
                if !is_valid_terminal_id(tid) {
                    return ToolExecResult::refused(format!(
                        "error: invalid terminal_id '{tid}' in notify_terminals"
                    ));
                }
                if !out.iter().any(|existing: &String| existing == tid) {
                    out.push(tid.to_string());
                }
            }
            out
        }
    };

    let hop_to_send = if broadcast || !notify_terminals.is_empty() {
        let next_hop = current_hop.saturating_add(1);
        if next_hop > MAX_NO_PROGRESS_HOPS {
            return ToolExecResult::refused(format!(
                "Loop guard: {MAX_NO_PROGRESS_HOPS} consecutive inter-session messages occurred with no local file edits. Do not send pure acknowledgments; proceed with your own edits or summarize status for the user."
            ));
        }
        next_hop
    } else {
        0
    };

    let Some(target) = cli_target else {
        return ToolExecResult::err(
            "error: sessions board_post requires the Selt desktop app (SELT_CLI_SOCK is unavailable)",
        );
    };

    let mut cmd = json!({
        "type": "plan_board_post",
        "message": message,
        "broadcast": broadcast,
        "hop": hop_to_send,
    });
    if let Some(obj) = cmd.as_object_mut() {
        if let Some(t) = topic {
            obj.insert("topic".into(), json!(t));
        }
        if let Some(k) = kind {
            obj.insert("kind".into(), json!(k));
        }
        if !notify_terminals.is_empty() {
            obj.insert("notifyTerminals".into(), json!(notify_terminals));
        }
        if let Some(rev) = input.get("expected_revision").and_then(Value::as_u64) {
            obj.insert("expectedRevision".into(), json!(rev));
        }
        if let Some(src_tid) = env_tid {
            obj.insert("sourceTerminalId".into(), json!(src_tid));
        }
        if let Some(src_sid) = &ctx.current_session_id {
            obj.insert("sourceSessionId".into(), json!(src_sid));
        }
        if let Some(pkey) = non_empty_env("SELT_PROJECT_KEY") {
            obj.insert("projectKey".into(), json!(pkey));
        }
        if std::env::var("SELT_WORLDLINE_CANDIDATE").as_deref() == Ok("1") {
            obj.insert("worldlineCandidate".into(), json!(true));
        }
    }

    match send_cli_request(&target, &cmd, PLAN_BOARD_POST_TIMEOUT) {
        Ok(resp) if resp.ok => {
            let msg = resp
                .message
                .unwrap_or_else(|| "Posted note to Plan Board".to_string());
            let details = resp
                .data
                .map(|d| format!("\n{}", serde_json::to_string(&d).unwrap_or_default()))
                .unwrap_or_default();
            ToolExecResult::ok(format!("{msg}{details}"))
        }
        Ok(resp) => {
            let err = resp
                .error
                .or(resp.message)
                .unwrap_or_else(|| format!("sessions board_post failed (exit {})", resp.exit_code));
            let details = resp
                .data
                .map(|d| format!("\n{}", serde_json::to_string(&d).unwrap_or_default()))
                .unwrap_or_default();
            ToolExecResult::err(format!("error: {err}{details}"))
        }
        Err(err) => ToolExecResult::err(format!("error: {err}")),
    }
}

fn run_sessions_board_delete(
    ctx: &ToolContext,
    input: &Value,
    cli_target: Option<CliDiscoveryTarget>,
    env_tid: Option<&str>,
) -> ToolExecResult {
    if ctx.worldline_candidate {
        return ToolExecResult::refused(
            "error: sessions board_delete is disabled in worldline candidates",
        );
    }
    let note_id = input
        .get("note_id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let topic = input
        .get("topic")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    if note_id.is_none() && topic.is_none() {
        return ToolExecResult::refused("error: sessions board_delete requires note_id or topic");
    }
    if note_id.is_some_and(|s| s.contains('\0')) || topic.is_some_and(|s| s.contains('\0')) {
        return ToolExecResult::refused(
            "error: sessions board_delete arguments must not contain NUL bytes",
        );
    }
    let Some(target) = cli_target else {
        return ToolExecResult::err(
            "error: sessions board_delete requires the Selt desktop app (SELT_CLI_SOCK is unavailable)",
        );
    };
    let mut cmd = json!({ "type": "plan_board_delete" });
    if let Some(obj) = cmd.as_object_mut() {
        if let Some(id) = note_id {
            obj.insert("noteId".into(), json!(id));
        }
        if let Some(t) = topic {
            obj.insert("topic".into(), json!(t));
        }
        if let Some(src_tid) = env_tid {
            obj.insert("sourceTerminalId".into(), json!(src_tid));
        }
        if let Some(pkey) = non_empty_env("SELT_PROJECT_KEY") {
            obj.insert("projectKey".into(), json!(pkey));
        }
        if std::env::var("SELT_WORLDLINE_CANDIDATE").as_deref() == Ok("1") {
            obj.insert("worldlineCandidate".into(), json!(true));
        }
    }
    match send_cli_request(&target, &cmd, PLAN_BOARD_POST_TIMEOUT) {
        Ok(resp) if resp.ok => {
            let msg = resp
                .message
                .unwrap_or_else(|| "Deleted note from Plan Board".to_string());
            let details = resp
                .data
                .map(|d| format!("\n{}", serde_json::to_string(&d).unwrap_or_default()))
                .unwrap_or_default();
            ToolExecResult::ok(format!("{msg}{details}"))
        }
        Ok(resp) => {
            let err = resp.error.or(resp.message).unwrap_or_else(|| {
                format!("sessions board_delete failed (exit {})", resp.exit_code)
            });
            ToolExecResult::err(format!("error: {err}"))
        }
        Err(err) => ToolExecResult::err(format!("error: {err}")),
    }
}

fn insert_plan_task_selector(
    obj: &mut serde_json::Map<String, Value>,
    input: &Value,
) -> Result<(), String> {
    let task_id = input
        .get("task_id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let task_index = input.get("task_index").and_then(Value::as_u64);
    let task_text = input
        .get("task_text")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    if task_id.is_none() && task_index.is_none() && task_text.is_none() {
        return Err("provide task_id, task_index, or task_text".to_string());
    }
    if let Some(id) = task_id {
        if id.contains('\0') {
            return Err("task_id must not contain NUL bytes".to_string());
        }
        obj.insert("taskId".into(), json!(id));
    }
    if let Some(idx) = task_index {
        obj.insert("taskIndex".into(), json!(idx));
    }
    if let Some(txt) = task_text {
        obj.insert("taskText".into(), json!(txt));
    }
    Ok(())
}

fn run_sessions_plan_add(
    ctx: &ToolContext,
    input: &Value,
    cli_target: Option<CliDiscoveryTarget>,
    env_tid: Option<&str>,
) -> ToolExecResult {
    if ctx.worldline_candidate {
        return ToolExecResult::refused(
            "error: sessions plan_add is disabled in worldline candidates",
        );
    }
    let Some(arr) = input.get("tasks").and_then(Value::as_array) else {
        return ToolExecResult::refused(
            "error: sessions plan_add requires a non-empty tasks array",
        );
    };
    if arr.is_empty() || arr.len() > 20 {
        return ToolExecResult::refused("error: sessions plan_add tasks must contain 1..=20 items");
    }
    let mut normalized_tasks = Vec::with_capacity(arr.len());
    for (idx, item) in arr.iter().enumerate() {
        let Some(task_obj) = item.as_object() else {
            return ToolExecResult::refused(format!(
                "error: sessions plan_add task[{idx}] must be an object"
            ));
        };
        let text = task_obj
            .get("text")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("");
        if text.is_empty() {
            return ToolExecResult::refused(format!(
                "error: sessions plan_add task[{idx}] requires non-empty text"
            ));
        }
        if text.contains('\0') {
            return ToolExecResult::refused(format!(
                "error: sessions plan_add task[{idx}] text must not contain NUL bytes"
            ));
        }
        let mut out_task = serde_json::Map::new();
        out_task.insert("text".to_string(), json!(text));

        if let Some(id_val) = task_obj.get("id") {
            let Some(id) = id_val.as_str().map(str::trim) else {
                return ToolExecResult::refused(format!(
                    "error: sessions plan_add task[{idx}] id must be a string"
                ));
            };
            if id.is_empty() || id.contains('\0') {
                return ToolExecResult::refused(format!(
                    "error: sessions plan_add task[{idx}] id must be non-empty without NUL bytes"
                ));
            }
            out_task.insert("id".to_string(), json!(id));
        }
        if let Some(paths_val) = task_obj.get("paths") {
            let Some(paths_arr) = paths_val.as_array() else {
                return ToolExecResult::refused(format!(
                    "error: sessions plan_add task[{idx}] paths must be an array of strings"
                ));
            };
            let mut paths = Vec::with_capacity(paths_arr.len());
            for p in paths_arr {
                let Some(raw) = p.as_str() else {
                    return ToolExecResult::refused(format!(
                        "error: sessions plan_add task[{idx}] paths entries must be strings"
                    ));
                };
                match normalize_claim_path(raw) {
                    Ok(norm) => {
                        if !paths.contains(&norm) {
                            paths.push(norm);
                        }
                    }
                    Err(err) => return ToolExecResult::refused(format!("error: {err}")),
                }
            }
            out_task.insert("paths".to_string(), json!(paths));
        }
        if let Some(deps_val) = task_obj.get("depends_on") {
            let Some(deps_arr) = deps_val.as_array() else {
                return ToolExecResult::refused(format!(
                    "error: sessions plan_add task[{idx}] depends_on must be an array of strings"
                ));
            };
            let mut deps = Vec::with_capacity(deps_arr.len());
            for d in deps_arr {
                let Some(dep) = d.as_str().map(str::trim) else {
                    return ToolExecResult::refused(format!(
                        "error: sessions plan_add task[{idx}] depends_on entries must be strings"
                    ));
                };
                if dep.is_empty() || dep.contains('\0') {
                    return ToolExecResult::refused(format!(
                        "error: sessions plan_add task[{idx}] depends_on entries must be non-empty without NUL bytes"
                    ));
                }
                if !deps.iter().any(|existing: &String| existing == dep) {
                    deps.push(dep.to_string());
                }
            }
            out_task.insert("depends_on".to_string(), json!(deps));
        }
        if let Some(inv_val) = task_obj.get("invariants").filter(|v| !v.is_null()) {
            let Some(inv_arr) = inv_val.as_array() else {
                return ToolExecResult::refused(format!(
                    "error: sessions plan_add task[{idx}] invariants must be an array of strings"
                ));
            };
            let mut seen_inv = BTreeSet::new();
            let mut invariants = Vec::with_capacity(inv_arr.len());
            for raw in inv_arr {
                let Some(s) = raw.as_str() else {
                    return ToolExecResult::refused(format!(
                        "error: sessions plan_add task[{idx}] invariants entries must be strings"
                    ));
                };
                if s.contains('\0') {
                    return ToolExecResult::refused(format!(
                        "error: sessions plan_add task[{idx}] invariants entries must not contain NUL bytes"
                    ));
                }
                let cleaned: String = s
                    .chars()
                    .map(|c| if c.is_control() { ' ' } else { c })
                    .collect::<String>()
                    .split_whitespace()
                    .collect::<Vec<_>>()
                    .join(" ");
                if cleaned.is_empty() {
                    return ToolExecResult::refused(format!(
                        "error: sessions plan_add task[{idx}] invariants entries must not be empty"
                    ));
                }
                if cleaned.chars().count() > MAX_TASK_INVARIANT_CHARS {
                    return ToolExecResult::refused(format!(
                        "error: sessions plan_add task[{idx}] invariant exceeds {MAX_TASK_INVARIANT_CHARS} chars"
                    ));
                }
                if seen_inv.insert(cleaned.to_ascii_lowercase()) {
                    if invariants.len() >= MAX_TASK_INVARIANTS {
                        return ToolExecResult::refused(format!(
                            "error: sessions plan_add task[{idx}] exceeds {MAX_TASK_INVARIANTS} invariants"
                        ));
                    }
                    invariants.push(cleaned);
                }
            }
            if !invariants.is_empty() {
                out_task.insert("invariants".to_string(), json!(invariants));
            }
        }
        if let Some(model_val) = task_obj.get("model") {
            let Some(model) = model_val.as_str().map(str::trim) else {
                return ToolExecResult::refused(format!(
                    "error: sessions plan_add task[{idx}] model must be a string"
                ));
            };
            if model.is_empty() || model.contains('\0') {
                return ToolExecResult::refused(format!(
                    "error: sessions plan_add task[{idx}] model must be non-empty without NUL bytes"
                ));
            }
            out_task.insert("model".to_string(), json!(model));
        }
        if let Some(rt_val) = task_obj.get("reviewer_target").filter(|v| !v.is_null()) {
            let Some(raw) = rt_val.as_str().map(str::trim) else {
                return ToolExecResult::refused(format!(
                    "error: sessions plan_add task[{idx}] reviewer_target must be a string"
                ));
            };
            let norm = match raw.to_ascii_lowercase().as_str() {
                "agent" | "selt" | "core" => "agent",
                "claude" => "claude",
                "codex" => "codex",
                "grok" => "grok",
                "gemini" | "agy" => "gemini",
                "muse" => "muse",
                _ => {
                    return ToolExecResult::refused(format!(
                        "error: sessions plan_add task[{idx}] unsupported reviewer_target '{raw}' (expected agent, claude, codex, grok, gemini/agy, or muse)"
                    ));
                }
            };
            out_task.insert("reviewerTarget".to_string(), json!(norm));
        }
        if let Some(rm_val) = task_obj.get("reviewer_model").filter(|v| !v.is_null()) {
            let Some(rm) = rm_val.as_str().map(str::trim) else {
                return ToolExecResult::refused(format!(
                    "error: sessions plan_add task[{idx}] reviewer_model must be a string"
                ));
            };
            if rm.is_empty()
                || rm.len() > 128
                || rm.starts_with('-')
                || !rm
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | ':' | '/' | '-'))
            {
                return ToolExecResult::refused(format!(
                    "error: sessions plan_add task[{idx}] reviewer_model must be 1..=128 safe CLI characters ([A-Za-z0-9._:/-], not starting with '-')"
                ));
            }
            out_task.insert("reviewerModel".to_string(), json!(rm));
        }
        normalized_tasks.push(Value::Object(out_task));
    }

    let replace = input
        .get("replace")
        .and_then(Value::as_bool)
        .unwrap_or(false);

    let Some(target) = cli_target else {
        return ToolExecResult::err(
            "error: sessions plan_add requires the Selt desktop app (SELT_CLI_SOCK is unavailable)",
        );
    };
    let mut cmd = json!({
        "type": "plan_task_add",
        "tasks": normalized_tasks,
        "replace": replace,
    });
    if let Some(obj) = cmd.as_object_mut() {
        if let Some(src_tid) = env_tid {
            obj.insert("sourceTerminalId".into(), json!(src_tid));
        }
        if let Some(src_sid) = &ctx.current_session_id {
            obj.insert("sourceSessionId".into(), json!(src_sid));
        }
        if let Some(pkey) = non_empty_env("SELT_PROJECT_KEY") {
            obj.insert("projectKey".into(), json!(pkey));
        }
        if std::env::var("SELT_WORLDLINE_CANDIDATE").as_deref() == Ok("1") {
            obj.insert("worldlineCandidate".into(), json!(true));
        }
    }
    match send_cli_request(&target, &cmd, SESSION_SEND_TIMEOUT) {
        Ok(resp) if resp.ok => {
            let msg = resp
                .message
                .unwrap_or_else(|| "Added plan tasks".to_string());
            let details = resp
                .data
                .map(|d| format!("\n{}", serde_json::to_string(&d).unwrap_or_default()))
                .unwrap_or_default();
            ToolExecResult::ok(format!("{msg}{details}"))
        }
        Ok(resp) => {
            let err = resp
                .error
                .or(resp.message)
                .unwrap_or_else(|| format!("sessions plan_add failed (exit {})", resp.exit_code));
            ToolExecResult::err(format!("error: {err}"))
        }
        Err(err) => ToolExecResult::err(format!("error: {err}")),
    }
}

fn run_sessions_plan_claim_next(
    ctx: &ToolContext,
    cli_target: Option<CliDiscoveryTarget>,
    env_tid: Option<&str>,
) -> ToolExecResult {
    if ctx.worldline_candidate {
        return ToolExecResult::refused(
            "error: sessions plan_claim_next is disabled in worldline candidates",
        );
    }
    let Some(target) = cli_target else {
        return ToolExecResult::err(
            "error: sessions plan_claim_next requires the Selt desktop app (SELT_CLI_SOCK is unavailable)",
        );
    };
    let mut cmd = json!({ "type": "plan_task_claim_next" });
    if let Some(obj) = cmd.as_object_mut() {
        if let Some(src_tid) = env_tid {
            obj.insert("sourceTerminalId".into(), json!(src_tid));
        }
        if let Some(src_sid) = &ctx.current_session_id {
            obj.insert("sourceSessionId".into(), json!(src_sid));
        }
        if let Some(pkey) = non_empty_env("SELT_PROJECT_KEY") {
            obj.insert("projectKey".into(), json!(pkey));
        }
        if std::env::var("SELT_WORLDLINE_CANDIDATE").as_deref() == Ok("1") {
            obj.insert("worldlineCandidate".into(), json!(true));
        }
    }
    match send_cli_request(&target, &cmd, SESSION_SEND_TIMEOUT) {
        Ok(resp) if resp.ok => {
            let msg = resp
                .message
                .unwrap_or_else(|| "Claimed next plan task".to_string());
            let details = resp
                .data
                .map(|d| format!("\n{}", serde_json::to_string(&d).unwrap_or_default()))
                .unwrap_or_default();
            ToolExecResult::ok(format!("{msg}{details}"))
        }
        Ok(resp) => {
            let err = resp.error.or(resp.message).unwrap_or_else(|| {
                format!("sessions plan_claim_next failed (exit {})", resp.exit_code)
            });
            ToolExecResult::err(format!("error: {err}"))
        }
        Err(err) => ToolExecResult::err(format!("error: {err}")),
    }
}

fn run_sessions_plan_wait(
    ctx: &ToolContext,
    input: &Value,
    cli_target: Option<CliDiscoveryTarget>,
    env_tid: Option<&str>,
) -> ToolExecResult {
    if ctx.worldline_candidate {
        return ToolExecResult::refused(
            "error: sessions plan_wait is disabled in worldline candidates",
        );
    }
    let Some(arr) = input.get("task_ids").and_then(Value::as_array) else {
        return ToolExecResult::refused(
            "error: sessions plan_wait requires a non-empty task_ids array",
        );
    };
    if arr.is_empty() || arr.len() > 8 {
        return ToolExecResult::refused(
            "error: sessions plan_wait task_ids must contain 1..=8 items",
        );
    }
    let mut task_ids = Vec::with_capacity(arr.len());
    for item in arr {
        let Some(id) = item.as_str().map(str::trim) else {
            return ToolExecResult::refused(
                "error: sessions plan_wait task_ids entries must be strings",
            );
        };
        if id.is_empty() || id.contains('\0') {
            return ToolExecResult::refused(
                "error: sessions plan_wait task_ids entries must be non-empty without NUL bytes",
            );
        }
        if !task_ids.iter().any(|existing: &String| existing == id) {
            task_ids.push(id.to_string());
        }
    }
    let reason = input
        .get("reason")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    if reason.is_some_and(|r| r.contains('\0')) {
        return ToolExecResult::refused(
            "error: sessions plan_wait reason must not contain NUL bytes",
        );
    }
    let mode = match input.get("mode") {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) => {
            let norm = s.trim().to_ascii_lowercase();
            if norm.is_empty() {
                None
            } else if matches!(norm.as_str(), "all" | "any") {
                Some(norm)
            } else {
                return ToolExecResult::refused(format!(
                    "error: invalid sessions plan_wait mode '{s}' (expected all or any)"
                ));
            }
        }
        Some(_) => {
            return ToolExecResult::refused("error: sessions plan_wait mode must be a string");
        }
    };
    let until = match input.get("until") {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) => {
            let norm = s.trim().to_ascii_lowercase();
            if norm.is_empty() {
                None
            } else if matches!(norm.as_str(), "done" | "review") {
                Some(norm)
            } else {
                return ToolExecResult::refused(format!(
                    "error: invalid sessions plan_wait until '{s}' (expected done or review)"
                ));
            }
        }
        Some(_) => {
            return ToolExecResult::refused("error: sessions plan_wait until must be a string");
        }
    };

    let Some(target) = cli_target else {
        return ToolExecResult::err(
            "error: sessions plan_wait requires the Selt desktop app (SELT_CLI_SOCK is unavailable)",
        );
    };
    let mut cmd = json!({
        "type": "plan_task_wait",
        "taskIds": task_ids,
    });
    if let Some(obj) = cmd.as_object_mut() {
        if let Some(m) = mode {
            obj.insert("mode".into(), json!(m));
        }
        if let Some(u) = until {
            obj.insert("until".into(), json!(u));
        }
        if let Some(r) = reason {
            obj.insert("reason".into(), json!(r));
        }
        if let Some(src_tid) = env_tid {
            obj.insert("sourceTerminalId".into(), json!(src_tid));
        }
        if let Some(src_sid) = &ctx.current_session_id {
            obj.insert("sourceSessionId".into(), json!(src_sid));
        }
        if let Some(pkey) = non_empty_env("SELT_PROJECT_KEY") {
            obj.insert("projectKey".into(), json!(pkey));
        }
        if std::env::var("SELT_WORLDLINE_CANDIDATE").as_deref() == Ok("1") {
            obj.insert("worldlineCandidate".into(), json!(true));
        }
    }
    match send_cli_request(&target, &cmd, SESSION_SEND_TIMEOUT) {
        Ok(resp) if resp.ok => {
            let msg = resp
                .message
                .unwrap_or_else(|| "Registered plan task wait".to_string());
            let details = resp
                .data
                .map(|d| format!("\n{}", serde_json::to_string(&d).unwrap_or_default()))
                .unwrap_or_default();
            ToolExecResult::ok(format!("{msg}{details}"))
        }
        Ok(resp) => {
            let err = resp
                .error
                .or(resp.message)
                .unwrap_or_else(|| format!("sessions plan_wait failed (exit {})", resp.exit_code));
            ToolExecResult::err(format!("error: {err}"))
        }
        Err(err) => ToolExecResult::err(format!("error: {err}")),
    }
}

fn run_sessions_plan_claim(
    ctx: &ToolContext,
    input: &Value,
    cli_target: Option<CliDiscoveryTarget>,
    env_tid: Option<&str>,
) -> ToolExecResult {
    if ctx.worldline_candidate {
        return ToolExecResult::refused(
            "error: sessions plan_claim is disabled in worldline candidates",
        );
    }
    let mut cmd = json!({ "type": "plan_task_claim" });
    if let Some(obj) = cmd.as_object_mut() {
        if let Err(err) = insert_plan_task_selector(obj, input) {
            return ToolExecResult::refused(format!("error: {err}"));
        }
        if let Some(src_tid) = env_tid {
            obj.insert("sourceTerminalId".into(), json!(src_tid));
        }
        if let Some(src_sid) = &ctx.current_session_id {
            obj.insert("sourceSessionId".into(), json!(src_sid));
        }
        if let Some(pkey) = non_empty_env("SELT_PROJECT_KEY") {
            obj.insert("projectKey".into(), json!(pkey));
        }
        if std::env::var("SELT_WORLDLINE_CANDIDATE").as_deref() == Ok("1") {
            obj.insert("worldlineCandidate".into(), json!(true));
        }
    }
    let Some(target) = cli_target else {
        return ToolExecResult::err(
            "error: sessions plan_claim requires the Selt desktop app (SELT_CLI_SOCK is unavailable)",
        );
    };
    match send_cli_request(&target, &cmd, SESSION_SEND_TIMEOUT) {
        Ok(resp) if resp.ok => {
            let msg = resp
                .message
                .unwrap_or_else(|| "Claimed plan task".to_string());
            let details = resp
                .data
                .map(|d| format!("\n{}", serde_json::to_string(&d).unwrap_or_default()))
                .unwrap_or_default();
            ToolExecResult::ok(format!("{msg}{details}"))
        }
        Ok(resp) => {
            let err = resp
                .error
                .or(resp.message)
                .unwrap_or_else(|| format!("sessions plan_claim failed (exit {})", resp.exit_code));
            let details = resp
                .data
                .map(|d| format!("\n{}", serde_json::to_string(&d).unwrap_or_default()))
                .unwrap_or_default();
            ToolExecResult::err(format!("error: {err}{details}"))
        }
        Err(err) => ToolExecResult::err(format!("error: {err}")),
    }
}

fn run_sessions_plan_submit_review(
    ctx: &ToolContext,
    input: &Value,
    cli_target: Option<CliDiscoveryTarget>,
    current_hop: u8,
    env_tid: Option<&str>,
) -> ToolExecResult {
    if ctx.worldline_candidate {
        return ToolExecResult::refused(
            "error: sessions plan_submit_review is disabled in worldline candidates",
        );
    }
    let reviewer_tid = input
        .get("reviewer_terminal_id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    if let Some(rtid) = reviewer_tid
        && !is_valid_terminal_id(rtid)
    {
        return ToolExecResult::refused("error: invalid reviewer_terminal_id");
    }
    let next_hop = current_hop.saturating_add(1);
    if cli_target.is_none() && reviewer_tid.is_some() && next_hop > MAX_NO_PROGRESS_HOPS {
        return ToolExecResult::refused(format!(
            "Loop guard: {MAX_NO_PROGRESS_HOPS} consecutive inter-session messages occurred with no local file edits."
        ));
    }
    let hop_to_send = next_hop.min(MAX_NO_PROGRESS_HOPS.saturating_add(1));
    let mut cmd = json!({
        "type": "plan_task_submit_review",
        "hop": hop_to_send,
    });
    if let Some(obj) = cmd.as_object_mut() {
        if let Err(err) = insert_plan_task_selector(obj, input) {
            return ToolExecResult::refused(format!("error: {err}"));
        }
        if let Some(rtid) = reviewer_tid {
            obj.insert("reviewerTerminalId".into(), json!(rtid));
        }
        if let Some(msg) = input
            .get("message")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            obj.insert("summary".into(), json!(msg));
        }
        if let Some(src_tid) = env_tid {
            obj.insert("sourceTerminalId".into(), json!(src_tid));
        }
        if let Some(src_sid) = &ctx.current_session_id {
            obj.insert("sourceSessionId".into(), json!(src_sid));
        }
        if let Some(pkey) = non_empty_env("SELT_PROJECT_KEY") {
            obj.insert("projectKey".into(), json!(pkey));
        }
        if std::env::var("SELT_WORLDLINE_CANDIDATE").as_deref() == Ok("1") {
            obj.insert("worldlineCandidate".into(), json!(true));
        }
    }
    let Some(target) = cli_target else {
        return ToolExecResult::err(
            "error: sessions plan_submit_review requires the Selt desktop app (SELT_CLI_SOCK is unavailable)",
        );
    };
    match send_cli_request(&target, &cmd, SESSION_SEND_TIMEOUT) {
        Ok(resp) if resp.ok => {
            let msg = resp
                .message
                .unwrap_or_else(|| "Submitted plan task for review".to_string());
            let details = resp
                .data
                .map(|d| format!("\n{}", serde_json::to_string(&d).unwrap_or_default()))
                .unwrap_or_default();
            ToolExecResult::ok(format!("{msg}{details}"))
        }
        Ok(resp) => {
            let err = resp.error.or(resp.message).unwrap_or_else(|| {
                format!(
                    "sessions plan_submit_review failed (exit {})",
                    resp.exit_code
                )
            });
            ToolExecResult::err(format!("error: {err}"))
        }
        Err(err) => ToolExecResult::err(format!("error: {err}")),
    }
}

fn run_sessions_plan_complete(
    ctx: &ToolContext,
    input: &Value,
    cli_target: Option<CliDiscoveryTarget>,
    current_hop: u8,
    env_tid: Option<&str>,
) -> ToolExecResult {
    if ctx.worldline_candidate {
        return ToolExecResult::refused(
            "error: sessions plan_complete is disabled in worldline candidates",
        );
    }
    let outcome = input
        .get("outcome")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("done");
    if !matches!(outcome, "done" | "reopen" | "blocked") {
        return ToolExecResult::refused(format!(
            "error: invalid outcome '{outcome}' (expected done, reopen, or blocked)"
        ));
    }
    let message = input
        .get("message")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    if let Some(m) = message {
        if m.contains('\0') {
            return ToolExecResult::refused("error: message must not contain NUL bytes");
        }
        if m.chars().count() > MAX_SESSION_INBOX_BODY_CHARS {
            return ToolExecResult::refused(format!(
                "error: message exceeds {MAX_SESSION_INBOX_BODY_CHARS} characters"
            ));
        }
    }
    let reason = input
        .get("reason")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let notify_on_done = match input.get("notify_on_done") {
        None | Some(Value::Null) => None,
        Some(Value::Bool(b)) => Some(*b),
        Some(_) => {
            return ToolExecResult::refused("error: notify_on_done must be a boolean");
        }
    };
    if outcome == "blocked" && reason.is_none() {
        return ToolExecResult::refused("error: blocked outcome requires a non-empty reason");
    }
    let counts_hop = outcome == "reopen" && message.is_some();
    let hop_to_send = if counts_hop {
        let next_hop = current_hop.saturating_add(1);
        if cli_target.is_none() && next_hop > MAX_NO_PROGRESS_HOPS {
            return ToolExecResult::refused(format!(
                "Loop guard: {MAX_NO_PROGRESS_HOPS} consecutive inter-session messages occurred with no local file edits."
            ));
        }
        next_hop.min(MAX_NO_PROGRESS_HOPS.saturating_add(1))
    } else {
        1
    };
    let mut cmd = json!({
        "type": "plan_task_complete",
        "outcome": outcome,
        "hop": hop_to_send,
    });
    if let Some(obj) = cmd.as_object_mut() {
        if let Err(err) = insert_plan_task_selector(obj, input) {
            return ToolExecResult::refused(format!("error: {err}"));
        }
        if let Some(r) = reason {
            obj.insert("reason".into(), json!(r));
        }
        if let Some(m) = message {
            obj.insert("message".into(), json!(m));
        }
        if let Some(notify) = notify_on_done {
            obj.insert("notifyOnDone".into(), json!(notify));
        }
        if let Some(src_tid) = env_tid {
            obj.insert("sourceTerminalId".into(), json!(src_tid));
        }
        if let Some(src_sid) = &ctx.current_session_id {
            obj.insert("sourceSessionId".into(), json!(src_sid));
        }
        if let Some(pkey) = non_empty_env("SELT_PROJECT_KEY") {
            obj.insert("projectKey".into(), json!(pkey));
        }
        if std::env::var("SELT_WORLDLINE_CANDIDATE").as_deref() == Ok("1") {
            obj.insert("worldlineCandidate".into(), json!(true));
        }
    }
    let Some(target) = cli_target else {
        return ToolExecResult::err(
            "error: sessions plan_complete requires the Selt desktop app (SELT_CLI_SOCK is unavailable)",
        );
    };
    match send_cli_request(&target, &cmd, SESSION_SEND_TIMEOUT) {
        Ok(resp) if resp.ok => {
            let msg = resp
                .message
                .unwrap_or_else(|| format!("Updated plan task ({outcome})"));
            let details = resp
                .data
                .map(|d| format!("\n{}", serde_json::to_string(&d).unwrap_or_default()))
                .unwrap_or_default();
            ToolExecResult::ok(format!("{msg}{details}"))
        }
        Ok(resp) => {
            let err = resp.error.or(resp.message).unwrap_or_else(|| {
                format!("sessions plan_complete failed (exit {})", resp.exit_code)
            });
            ToolExecResult::err(format!("error: {err}"))
        }
        Err(err) => ToolExecResult::err(format!("error: {err}")),
    }
}

fn run_sessions_close(
    ctx: &ToolContext,
    input: &Value,
    cli_target: Option<CliDiscoveryTarget>,
    env_tid: Option<&str>,
) -> ToolExecResult {
    if ctx.worldline_candidate {
        return ToolExecResult::refused(
            "error: sessions close is disabled in worldline candidates",
        );
    }

    let session_id = match input
        .get("session_id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        Some(sid) => {
            if !is_valid_session_id(sid) {
                return ToolExecResult::refused("error: invalid session_id");
            }
            Some(sid)
        }
        None => None,
    };

    let terminal_id = match input
        .get("terminal_id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        Some(tid) => {
            if !is_valid_terminal_id(tid) {
                return ToolExecResult::refused("error: invalid terminal_id");
            }
            Some(tid)
        }
        None => None,
    };

    if session_id.is_none() && terminal_id.is_none() {
        return ToolExecResult::refused("error: sessions close requires session_id or terminal_id");
    }

    if (session_id.is_some() && session_id == ctx.current_session_id.as_deref())
        || (terminal_id.is_some() && terminal_id == env_tid)
    {
        return ToolExecResult::refused("error: cannot close the current session");
    }

    let force = input.get("force").and_then(Value::as_bool).unwrap_or(false);

    let Some(target) = cli_target else {
        return ToolExecResult::err(
            "error: sessions close requires the Selt desktop app (SELT_CLI_SOCK is unavailable)",
        );
    };

    let mut cmd = json!({
        "type": "session_close",
        "force": force,
    });
    if let Some(obj) = cmd.as_object_mut() {
        if let Some(src_tid) = env_tid {
            obj.insert("terminalId".into(), json!(src_tid));
            obj.insert("sourceTerminalId".into(), json!(src_tid));
        }
        if let Some(src_sid) = &ctx.current_session_id {
            obj.insert("sourceSessionId".into(), json!(src_sid));
        }
        if let Some(tid) = terminal_id {
            obj.insert("targetTerminalId".into(), json!(tid));
        }
        if let Some(sid) = session_id {
            obj.insert("targetSessionId".into(), json!(sid));
        }
        if let Some(pkey) = non_empty_env("SELT_PROJECT_KEY") {
            obj.insert("projectKey".into(), json!(pkey));
        }
        if std::env::var("SELT_WORLDLINE_CANDIDATE").as_deref() == Ok("1") {
            obj.insert("worldlineCandidate".into(), json!(true));
        }
    }

    match send_cli_request(&target, &cmd, SESSION_SEND_TIMEOUT) {
        Ok(resp) if resp.ok => {
            let msg = resp
                .message
                .unwrap_or_else(|| "Closed target session".to_string());
            let details = resp
                .data
                .map(|d| format!("\n{}", serde_json::to_string(&d).unwrap_or_default()))
                .unwrap_or_default();
            ToolExecResult::ok(format!("{msg}{details}"))
        }
        Ok(resp) => {
            let err = resp
                .error
                .or(resp.message)
                .unwrap_or_else(|| format!("sessions close failed (exit {})", resp.exit_code));
            ToolExecResult::err(format!("error: {err}"))
        }
        Err(err) => ToolExecResult::err(format!("error: {err}")),
    }
}

fn run_claims_list(
    cli_target: Option<CliDiscoveryTarget>,
    env_tid: Option<&str>,
) -> ToolExecResult {
    let Some(target) = cli_target else {
        return ToolExecResult::err("error: Selt desktop IPC is unavailable for claims_list");
    };
    let mut payload = serde_json::Map::new();
    payload.insert("type".to_string(), json!("claims_list"));
    if let Some(tid) = env_tid {
        payload.insert("terminalId".to_string(), json!(tid));
    }
    if let Some(pkey) = non_empty_env("SELT_PROJECT_KEY") {
        payload.insert("projectKey".to_string(), json!(pkey));
    }
    match send_cli_request(&target, &Value::Object(payload), SESSION_SEND_TIMEOUT) {
        Ok(resp) if resp.ok => {
            let body = resp
                .data
                .map(|d| serde_json::to_string_pretty(&d).unwrap_or_default())
                .or(resp.message)
                .unwrap_or_else(|| "{}".to_string());
            ToolExecResult::ok(bound_utf8(&body, MAX_OUTPUT_BYTES))
        }
        Ok(resp) => {
            let err = resp
                .error
                .or(resp.message)
                .unwrap_or_else(|| format!("claims_list failed (exit {})", resp.exit_code));
            ToolExecResult::err(format!("error: {err}"))
        }
        Err(err) => ToolExecResult::err(format!("error: {err}")),
    }
}

fn run_claims_acquire(
    ctx: &ToolContext,
    input: &Value,
    cli_target: Option<CliDiscoveryTarget>,
    env_tid: Option<&str>,
) -> ToolExecResult {
    if ctx.worldline_candidate {
        return ToolExecResult::refused(
            "error: sessions claims_acquire is disabled in worldline candidates",
        );
    }
    let Some(arr) = input.get("paths").and_then(Value::as_array) else {
        return ToolExecResult::refused("error: claims_acquire requires non-empty paths array");
    };
    let mut paths = Vec::new();
    for item in arr {
        let Some(raw) = item.as_str() else {
            return ToolExecResult::refused("error: claims_acquire paths must be strings");
        };
        match normalize_claim_path(raw) {
            Ok(norm) => paths.push(norm),
            Err(err) => return ToolExecResult::refused(format!("error: {err}")),
        }
    }
    if paths.is_empty() {
        return ToolExecResult::refused("error: claims_acquire requires at least one path");
    }
    let Some(target) = cli_target else {
        return ToolExecResult::err("error: Selt desktop IPC is unavailable for claims_acquire");
    };
    let mut payload = serde_json::Map::new();
    payload.insert("type".to_string(), json!("claims_acquire"));
    payload.insert("paths".to_string(), json!(paths));
    if let Some(reason) = input
        .get("reason")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        if reason.contains('\0') {
            return ToolExecResult::refused(
                "error: claims_acquire reason must not contain NUL bytes",
            );
        }
        if reason.chars().count() > MAX_CLAIM_REASON_CHARS {
            return ToolExecResult::refused(format!(
                "error: claims_acquire reason exceeds {MAX_CLAIM_REASON_CHARS} characters"
            ));
        }
        payload.insert("reason".to_string(), json!(reason));
    }
    if let Some(tid) = env_tid {
        payload.insert("terminalId".to_string(), json!(tid));
        payload.insert("sourceTerminalId".to_string(), json!(tid));
    }
    if let Some(pkey) = non_empty_env("SELT_PROJECT_KEY") {
        payload.insert("projectKey".to_string(), json!(pkey));
    }
    match send_cli_request(&target, &Value::Object(payload), SESSION_SEND_TIMEOUT) {
        Ok(resp) if resp.ok => {
            let msg = resp
                .message
                .unwrap_or_else(|| "File claims acquired".to_string());
            let details = resp
                .data
                .map(|d| format!("\n{}", serde_json::to_string(&d).unwrap_or_default()))
                .unwrap_or_default();
            ToolExecResult::ok(format!("{msg}{details}"))
        }
        Ok(resp) => {
            let err = resp
                .error
                .or(resp.message)
                .unwrap_or_else(|| format!("claims_acquire failed (exit {})", resp.exit_code));
            let details = resp
                .data
                .map(|d| format!("\n{}", serde_json::to_string(&d).unwrap_or_default()))
                .unwrap_or_default();
            ToolExecResult::err(format!("error: {err}{details}"))
        }
        Err(err) => ToolExecResult::err(format!("error: {err}")),
    }
}

fn run_claims_release(
    ctx: &ToolContext,
    input: &Value,
    cli_target: Option<CliDiscoveryTarget>,
    env_tid: Option<&str>,
) -> ToolExecResult {
    if ctx.worldline_candidate {
        return ToolExecResult::refused(
            "error: sessions claims_release is disabled in worldline candidates",
        );
    }
    let Some(target) = cli_target else {
        return ToolExecResult::err("error: Selt desktop IPC is unavailable for claims_release");
    };
    let mut payload = serde_json::Map::new();
    payload.insert("type".to_string(), json!("claims_release"));
    if let Some(raw_val) = input.get("paths")
        && !raw_val.is_null()
    {
        let Some(arr) = raw_val.as_array() else {
            return ToolExecResult::refused("error: claims_release paths must be an array");
        };
        let mut paths = Vec::new();
        for item in arr {
            let Some(raw) = item.as_str() else {
                return ToolExecResult::refused("error: claims_release paths must be strings");
            };
            match normalize_claim_path(raw) {
                Ok(norm) => paths.push(norm),
                Err(err) => return ToolExecResult::refused(format!("error: {err}")),
            }
        }
        payload.insert("paths".to_string(), json!(paths));
    }
    if let Some(tid) = env_tid {
        payload.insert("terminalId".to_string(), json!(tid));
        payload.insert("sourceTerminalId".to_string(), json!(tid));
    }
    if let Some(pkey) = non_empty_env("SELT_PROJECT_KEY") {
        payload.insert("projectKey".to_string(), json!(pkey));
    }
    match send_cli_request(&target, &Value::Object(payload), SESSION_SEND_TIMEOUT) {
        Ok(resp) if resp.ok => {
            let msg = resp
                .message
                .unwrap_or_else(|| "File claims released".to_string());
            let details = resp
                .data
                .map(|d| format!("\n{}", serde_json::to_string(&d).unwrap_or_default()))
                .unwrap_or_default();
            ToolExecResult::ok(format!("{msg}{details}"))
        }
        Ok(resp) => {
            let err = resp
                .error
                .or(resp.message)
                .unwrap_or_else(|| format!("claims_release failed (exit {})", resp.exit_code));
            ToolExecResult::err(format!("error: {err}"))
        }
        Err(err) => ToolExecResult::err(format!("error: {err}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeSet;
    use std::sync::Arc;
    use std::sync::atomic::AtomicBool;

    use selt_shared::permissions::{AgentPermissionMode, ProjectPermissionRules};

    use crate::session::StoredSessionRecord;
    use crate::tool_eligibility::{plan_turn_rejects_tool, read_only_rejects_tool};

    fn test_ctx(root: PathBuf, current: Option<&str>) -> ToolContext {
        ToolContext {
            cwd: root.clone(),
            allow_paths: BTreeSet::new(),
            protected_paths: BTreeSet::new(),
            skills: Vec::new(),
            permission_mode: AgentPermissionMode::Ask,
            permission_rules: ProjectPermissionRules::default(),
            cancel: Arc::new(AtomicBool::new(false)),
            approve_bash: None,
            subagent_claims_ctx: None,
            sessions_root: Some(root),
            current_session_id: current.map(ToString::to_string),
            provider: None,
            worldline_candidate: false,
            project_key: None,
            memory_root: None,
        }
    }

    #[test]
    fn sessions_list_search_read_and_guards_work() {
        assert!(!plan_turn_rejects_tool(SESSIONS_TOOL_NAME));
        assert!(!read_only_rejects_tool(SESSIONS_TOOL_NAME));

        let root = std::env::temp_dir().join(format!(
            "selt-sessions-tool-{}",
            uuid::Uuid::new_v4().simple()
        ));
        let b1 = SessionBundle::new(root.join("core-100"));
        b1.append_record(&StoredSessionRecord::Settings {
            storage_seq: 1,
            effort: "high".into(),
            model: Some("anthropic/claude-opus-4-6".into()),
        })
        .unwrap();
        b1.append_record(&StoredSessionRecord::Message {
            storage_seq: 2,
            message: ReplayMessage {
                role: MessageRole::User,
                content: ReplayContent::Text("Refactor OAuth PKCE flow".into()),
                sseq: 2,
                tokens: None,
            },
        })
        .unwrap();
        b1.append_record(&StoredSessionRecord::Message {
            storage_seq: 3,
            message: ReplayMessage {
                role: MessageRole::Assistant,
                content: ReplayContent::Blocks(vec![
                    json!({"type": "thinking", "thinking": "secret internal thought"}),
                    json!({"type": "text", "text": "Updated oauth.rs with PKCE verifier."}),
                    json!({"type": "tool_use", "id": "t1", "name": "edit", "input": {"path": "src/oauth.rs"}}),
                ]),
                sseq: 3,
                tokens: None,
            },
        })
        .unwrap();
        b1.append_record(&StoredSessionRecord::Message {
            storage_seq: 4,
            message: ReplayMessage {
                role: MessageRole::User,
                content: ReplayContent::Blocks(vec![
                    json!({"type": "tool_result", "tool_use_id": "t1", "content": "EDIT_OK_MARKER"}),
                ]),
                sseq: 4,
                tokens: None,
            },
        })
        .unwrap();

        let ctx = test_ctx(root.clone(), Some("core-current"));

        // list
        let listed = run_sessions(&ctx, &json!({ "action": "list" }));
        assert!(!listed.is_error, "list failed: {}", listed.content);
        let parsed: Value = serde_json::from_str(&listed.content).unwrap();
        assert_eq!(parsed["total"], 1);
        assert_eq!(parsed["sessions"][0]["session_id"], "core-100");
        assert_eq!(parsed["sessions"][0]["is_current"], false);
        assert_eq!(parsed["sessions"][0]["model"], "anthropic/claude-opus-4-6");
        assert!(
            parsed["sessions"][0]["preview"]
                .as_str()
                .unwrap()
                .contains("OAuth PKCE")
        );

        // search skips thinking blocks and matches text
        let miss_thinking = run_sessions(
            &ctx,
            &json!({ "action": "search", "query": "secret internal" }),
        );
        assert!(!miss_thinking.is_error);
        let miss_val: Value = serde_json::from_str(&miss_thinking.content).unwrap();
        assert_eq!(miss_val["hits"].as_array().unwrap().len(), 0);

        let hit = run_sessions(
            &ctx,
            &json!({ "action": "search", "query": "PKCE verifier" }),
        );
        assert!(!hit.is_error);
        let hit_val: Value = serde_json::from_str(&hit.content).unwrap();
        assert_eq!(hit_val["hits"].as_array().unwrap().len(), 1);
        assert_eq!(hit_val["hits"][0]["session_id"], "core-100");

        // read omits tool result body by default, includes when requested, rejects traversal
        let read_default =
            run_sessions(&ctx, &json!({ "action": "read", "session_id": "core-100" }));
        assert!(!read_default.is_error);
        assert!(
            read_default
                .content
                .contains("[Session core-100 — historical transcript")
        );
        assert!(
            read_default
                .content
                .contains("Updated oauth.rs with PKCE verifier.")
        );
        assert!(!read_default.content.contains("secret internal thought"));
        assert!(!read_default.content.contains("EDIT_OK_MARKER"));

        let read_tools = run_sessions(
            &ctx,
            &json!({ "action": "read", "session_id": "core-100", "include_tool_results": true }),
        );
        assert!(!read_tools.is_error);
        assert!(read_tools.content.contains("EDIT_OK_MARKER"));

        let bad_id = run_sessions(
            &ctx,
            &json!({ "action": "read", "session_id": "../etc/passwd" }),
        );
        assert!(bad_id.is_error && !bad_id.executed);

        // Pagination via offset + limit, and is_current flag when listing own session.
        let paged = run_sessions(
            &ctx,
            &json!({ "action": "read", "session_id": "core-100", "offset": 0, "limit": 1 }),
        );
        assert!(!paged.is_error);
        assert!(paged.content.contains("messages 0..1 of 3"));
        assert!(paged.content.contains("Refactor OAuth PKCE flow"));
        assert!(
            !paged
                .content
                .contains("Updated oauth.rs with PKCE verifier.")
        );

        let cur_ctx = test_ctx(root.clone(), Some("core-100"));
        let listed_cur = run_sessions(&cur_ctx, &json!({ "action": "list" }));
        let parsed_cur: Value = serde_json::from_str(&listed_cur.content).unwrap();
        assert_eq!(parsed_cur["sessions"][0]["is_current"], true);
        assert_eq!(
            parsed_cur["sessions"][0]["name"],
            "Refactor OAuth PKCE flow"
        );

        // Search matching a later line (assistant reply, skipping line 1 via prefilter)
        // still derives `name` from the first user prompt.
        let later_hit = run_sessions(
            &ctx,
            &json!({ "action": "search", "query": "Updated verifier" }),
        );
        let parsed_later: Value = serde_json::from_str(&later_hit.content).unwrap();
        assert_eq!(parsed_later["hits"][0]["name"], "Refactor OAuth PKCE flow");

        // Custom `meta.json` name is searchable even when not in message text.
        selt_shared::session_meta::write_session_meta(
            &root.join("core-100"),
            &selt_shared::session_meta::SessionMeta {
                name: "Auth Overhaul".to_string(),
                custom: true,
            },
        )
        .unwrap();
        let by_name = run_sessions(&ctx, &json!({ "action": "search", "query": "overhaul" }));
        let parsed_name: Value = serde_json::from_str(&by_name.content).unwrap();
        assert_eq!(parsed_name["hits"][0]["session_id"], "core-100");
        assert_eq!(parsed_name["hits"][0]["name"], "Auth Overhaul");

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn sessions_send_validates_target_message_guards_and_hop_limit() {
        let root = std::env::temp_dir().join(format!(
            "selt-sessions-send-{}",
            uuid::Uuid::new_v4().simple()
        ));
        let mut ctx = test_ctx(root.clone(), Some("core-self"));
        ctx.sessions_root = None;

        // Worldline refusal
        let mut wl_ctx = ctx.clone();
        wl_ctx.worldline_candidate = true;
        let wl = run_sessions_send(
            &wl_ctx,
            &json!({ "action": "send", "session_id": "core-other", "message": "hi" }),
            None,
            0,
            Some("term-1"),
        );
        assert!(wl.is_error && !wl.executed);
        assert!(wl.content.contains("worldline"));

        // Missing target
        let no_target = run_sessions_send(
            &ctx,
            &json!({ "action": "send", "message": "hi" }),
            None,
            0,
            Some("term-1"),
        );
        assert!(no_target.is_error && !no_target.executed);
        assert!(no_target.content.contains("session_id or terminal_id"));

        // Empty, NUL, oversized message
        let empty = run_sessions_send(
            &ctx,
            &json!({ "action": "send", "session_id": "core-other", "message": "   " }),
            None,
            0,
            Some("term-1"),
        );
        assert!(empty.is_error && !empty.executed);
        assert!(empty.content.contains("non-empty message"));

        let nul = run_sessions_send(
            &ctx,
            &json!({ "action": "send", "session_id": "core-other", "message": "a\0b" }),
            None,
            0,
            Some("term-1"),
        );
        assert!(nul.is_error && !nul.executed);
        assert!(nul.content.contains("NUL"));

        let oversized = run_sessions_send(
            &ctx,
            &json!({
                "action": "send",
                "session_id": "core-other",
                "message": "x".repeat(MAX_SESSION_INBOX_BODY_CHARS + 1)
            }),
            None,
            0,
            Some("term-1"),
        );
        assert!(oversized.is_error && !oversized.executed);
        assert!(oversized.content.contains("exceeds"));

        // Self-send refusal by session_id and terminal_id
        let self_sid = run_sessions_send(
            &ctx,
            &json!({ "action": "send", "session_id": "core-self", "message": "ping" }),
            None,
            0,
            Some("term-1"),
        );
        assert!(self_sid.is_error && !self_sid.executed);
        assert!(self_sid.content.contains("current session"));

        let self_tid = run_sessions_send(
            &ctx,
            &json!({ "action": "send", "terminal_id": "term-1", "message": "ping" }),
            None,
            0,
            Some("term-1"),
        );
        assert!(self_tid.is_error && !self_tid.executed);
        assert!(self_tid.content.contains("current session"));

        // Hop cap refusal
        let hop_cap = run_sessions_send(
            &ctx,
            &json!({ "action": "send", "session_id": "core-other", "message": "ping" }),
            None,
            MAX_NO_PROGRESS_HOPS,
            Some("term-1"),
        );
        assert!(hop_cap.is_error && !hop_cap.executed);
        assert!(hop_cap.content.contains("Loop guard:"));

        // Missing socket error (even when sessions_root is None)
        let no_sock = run_sessions_with_options(
            &ctx,
            &json!({ "action": "send", "session_id": "core-other", "message": "ping" }),
            None,
            0,
        );
        assert!(no_sock.is_error);
        assert!(no_sock.content.contains("SELT_CLI_SOCK is unavailable"));
    }

    #[cfg(unix)]
    #[test]
    fn sessions_send_and_list_live_round_trip_over_unix_socket() {
        use std::io::{BufRead, BufReader, Write};
        use std::os::unix::net::UnixListener;

        // 1. session_send round-trip
        let short_id = &uuid::Uuid::new_v4().simple().to_string()[..8];
        let sock_path = std::path::PathBuf::from(format!("/tmp/selt-ss-{short_id}.sock"));
        let _ = std::fs::remove_file(&sock_path);
        let listener = UnixListener::bind(&sock_path).unwrap();

        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut line = String::new();
            BufReader::new(stream.try_clone().unwrap())
                .read_line(&mut line)
                .unwrap();
            let envelope: Value = serde_json::from_str(line.trim()).unwrap();
            let resp = json!({
                "ok": true,
                "exitCode": 0,
                "message": "Queued message for term-2",
                "data": { "targetTerminalId": "term-2", "hop": 3 }
            });
            writeln!(stream, "{resp}").unwrap();
            let _ = stream.flush();
            envelope
        });

        let root = std::env::temp_dir().join(format!(
            "selt-sessions-live-{}",
            uuid::Uuid::new_v4().simple()
        ));
        let ctx_no_root = {
            let mut c = test_ctx(root.clone(), Some("core-origin"));
            c.sessions_root = None;
            c
        };
        let target = CliDiscoveryTarget {
            socket_path: sock_path.clone(),
            token: "tok-sess-1".into(),
        };
        let res = run_sessions_send(
            &ctx_no_root,
            &json!({
                "action": "send",
                "session_id": "core-dest",
                "terminal_id": "term-2",
                "message": "Please check the test failures",
                "notify_on_done": true
            }),
            Some(target),
            2,
            Some("term-1"),
        );
        assert!(!res.is_error, "send failed: {}", res.content);
        let received = server.join().unwrap();
        let _ = std::fs::remove_file(&sock_path);
        assert!(res.content.contains("Queued message for term-2"));
        assert_eq!(received["token"], "tok-sess-1");
        assert_eq!(received["command"]["type"], "session_send");
        assert_eq!(received["command"]["targetSessionId"], "core-dest");
        assert_eq!(received["command"]["targetTerminalId"], "term-2");
        assert_eq!(received["command"]["sourceSessionId"], "core-origin");
        assert_eq!(received["command"]["sourceTerminalId"], "term-1");
        assert_eq!(
            received["command"]["message"],
            "Please check the test failures"
        );
        assert_eq!(received["command"]["hop"], 3);
        assert_eq!(received["command"]["notifyOnDone"], true);

        // 2. session_list_live enrichment
        let bundle = SessionBundle::new(root.join("core-disk"));
        bundle
            .append_record(&StoredSessionRecord::Message {
                storage_seq: 1,
                message: ReplayMessage {
                    role: MessageRole::User,
                    content: ReplayContent::Text("Disk session prompt".into()),
                    sseq: 1,
                    tokens: None,
                },
            })
            .unwrap();

        let short_id2 = &uuid::Uuid::new_v4().simple().to_string()[..8];
        let sock_path2 = std::path::PathBuf::from(format!("/tmp/selt-sl-{short_id2}.sock"));
        let _ = std::fs::remove_file(&sock_path2);
        let listener2 = UnixListener::bind(&sock_path2).unwrap();

        let server2 = std::thread::spawn(move || {
            let (mut stream, _) = listener2.accept().unwrap();
            let mut line = String::new();
            BufReader::new(stream.try_clone().unwrap())
                .read_line(&mut line)
                .unwrap();
            let envelope: Value = serde_json::from_str(line.trim()).unwrap();
            let resp = json!({
                "ok": true,
                "exitCode": 0,
                "data": {
                    "sessions": [
                        {
                            "sessionId": "core-fresh",
                            "terminalId": "term-5",
                            "title": "Fresh tab",
                            "kind": "agent",
                            "messageable": true,
                            "busy": true,
                            "parentTerminalId": "term-1"
                        },
                        {
                            "sessionId": null,
                            "terminalId": "term-9",
                            "title": "Codex · Handoff",
                            "kind": "external_cli",
                            "cli": "codex",
                            "messageable": true,
                            "hooksSeen": false,
                            "busy": false,
                            "parentTerminalId": "term-1"
                        },
                        {
                            "sessionId": null,
                            "terminalId": "term-10",
                            "title": "zsh",
                            "kind": "shell",
                            "messageable": false,
                            "busy": false
                        },
                        {
                            "sessionId": "core-disk",
                            "terminalId": "term-2",
                            "kind": "agent",
                            "messageable": true,
                            "busy": false,
                            "parentTerminalId": "term-1"
                        }
                    ]
                }
            });
            writeln!(stream, "{resp}").unwrap();
            let _ = stream.flush();
            envelope
        });

        let ctx = test_ctx(root.clone(), Some("core-origin"));
        let target2 = CliDiscoveryTarget {
            socket_path: sock_path2.clone(),
            token: "tok-sess-2".into(),
        };
        let listed =
            run_sessions_with_options(&ctx, &json!({ "action": "list" }), Some(target2), 0);
        assert!(!listed.is_error, "list failed: {}", listed.content);
        let req2 = server2.join().unwrap();
        let _ = std::fs::remove_file(&sock_path2);
        assert_eq!(req2["command"]["type"], "session_list_live");

        let parsed: Value = serde_json::from_str(&listed.content).unwrap();
        assert_eq!(parsed["total"], 3);
        let arr = parsed["sessions"].as_array().unwrap();
        assert_eq!(arr[0]["session_id"], "core-fresh");
        assert_eq!(arr[0]["live"], true);
        assert_eq!(arr[0]["terminal_id"], "term-5");
        assert_eq!(arr[0]["kind"], "agent");
        assert_eq!(arr[0]["messageable"], true);
        assert_eq!(arr[0]["busy"], true);
        assert_eq!(arr[0]["handoff_parent_terminal_id"], "term-1");
        // Live external CLI without a sessionId yet is still listed with full metadata (shells excluded).
        assert!(arr[1]["session_id"].is_null());
        assert_eq!(arr[1]["terminal_id"], "term-9");
        assert_eq!(arr[1]["kind"], "external_cli");
        assert_eq!(arr[1]["cli"], "codex");
        assert_eq!(arr[1]["messageable"], true);
        assert_eq!(arr[1]["hooks_seen"], false);
        assert_eq!(arr[2]["session_id"], "core-disk");
        assert_eq!(arr[2]["live"], true);
        assert_eq!(arr[2]["terminal_id"], "term-2");
        assert_eq!(arr[2]["kind"], "agent");
        assert_eq!(arr[2]["busy"], false);
        assert_eq!(arr[2]["handoff_parent_terminal_id"], "term-1");

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn sessions_board_validates_worldline_message_topic_hop_and_socket() {
        let root = std::env::temp_dir().join(format!(
            "selt-sessions-board-val-{}",
            uuid::Uuid::new_v4().simple()
        ));
        let mut ctx = test_ctx(root.clone(), Some("core-self"));
        ctx.sessions_root = None;

        // board_read requires desktop socket
        let read_no_sock =
            run_sessions_with_options(&ctx, &json!({ "action": "board_read" }), None, 0);
        assert!(read_no_sock.is_error);
        assert!(
            read_no_sock
                .content
                .contains("SELT_CLI_SOCK is unavailable")
        );

        // board_post disabled in worldline candidates
        let mut wl_ctx = ctx.clone();
        wl_ctx.worldline_candidate = true;
        let wl = run_sessions_board_post(
            &wl_ctx,
            &json!({ "action": "board_post", "message": "contract note" }),
            None,
            0,
            Some("term-1"),
        );
        assert!(wl.is_error && !wl.executed);
        assert!(wl.content.contains("worldline"));

        // Empty, NUL, oversized message
        let empty = run_sessions_board_post(
            &ctx,
            &json!({ "action": "board_post", "message": "   " }),
            None,
            0,
            Some("term-1"),
        );
        assert!(empty.is_error && !empty.executed);
        assert!(empty.content.contains("non-empty message"));

        let nul_msg = run_sessions_board_post(
            &ctx,
            &json!({ "action": "board_post", "message": "a\0b" }),
            None,
            0,
            Some("term-1"),
        );
        assert!(nul_msg.is_error && !nul_msg.executed);
        assert!(nul_msg.content.contains("NUL"));

        let big_msg = run_sessions_board_post(
            &ctx,
            &json!({
                "action": "board_post",
                "message": "x".repeat(MAX_BOARD_NOTE_BODY_CHARS + 1)
            }),
            None,
            0,
            Some("term-1"),
        );
        assert!(big_msg.is_error && !big_msg.executed);
        assert!(big_msg.content.contains("exceeds"));

        // NUL and oversized topic
        let nul_topic = run_sessions_board_post(
            &ctx,
            &json!({ "action": "board_post", "message": "ok", "topic": "bad\0topic" }),
            None,
            0,
            Some("term-1"),
        );
        assert!(nul_topic.is_error && !nul_topic.executed);
        assert!(nul_topic.content.contains("NUL"));

        let big_topic = run_sessions_board_post(
            &ctx,
            &json!({
                "action": "board_post",
                "message": "ok",
                "topic": "t".repeat(MAX_BOARD_NOTE_TOPIC_CHARS + 1)
            }),
            None,
            0,
            Some("term-1"),
        );
        assert!(big_topic.is_error && !big_topic.executed);
        assert!(big_topic.content.contains("exceeds"));

        // Hop cap refusal
        let hop_cap = run_sessions_board_post(
            &ctx,
            &json!({ "action": "board_post", "message": "ok" }),
            None,
            MAX_NO_PROGRESS_HOPS,
            Some("term-1"),
        );
        assert!(hop_cap.is_error && !hop_cap.executed);
        assert!(hop_cap.content.contains("Loop guard:"));

        // status kind with omitted broadcast defaults to non-broadcast, so it
        // is not hop-capped (it proceeds to the missing-socket error instead).
        let status_post = run_sessions_board_post(
            &ctx,
            &json!({ "action": "board_post", "message": "ok", "kind": "status" }),
            None,
            MAX_NO_PROGRESS_HOPS,
            Some("term-1"),
        );
        assert!(status_post.is_error);
        assert!(
            status_post.content.contains("SELT_CLI_SOCK is unavailable"),
            "status post should skip the hop guard, got: {}",
            status_post.content
        );

        // Missing socket error (even when sessions_root is None)
        let post_no_sock = run_sessions_with_options(
            &ctx,
            &json!({ "action": "board_post", "message": "ok" }),
            None,
            0,
        );
        assert!(post_no_sock.is_error);
        assert!(
            post_no_sock
                .content
                .contains("SELT_CLI_SOCK is unavailable")
        );
    }

    #[cfg(unix)]
    #[test]
    fn sessions_board_round_trips_over_unix_socket() {
        use std::io::{BufRead, BufReader, Write};
        use std::os::unix::net::UnixListener;

        let root = std::env::temp_dir().join(format!(
            "selt-sessions-board-ipc-{}",
            uuid::Uuid::new_v4().simple()
        ));
        let mut ctx = test_ctx(root.clone(), Some("core-origin"));
        ctx.sessions_root = None;

        // 1. plan_board_read
        let short_id = &uuid::Uuid::new_v4().simple().to_string()[..8];
        let sock_read = std::path::PathBuf::from(format!("/tmp/selt-br-{short_id}.sock"));
        let _ = std::fs::remove_file(&sock_read);
        let listener_read = UnixListener::bind(&sock_read).unwrap();

        let server_read = std::thread::spawn(move || {
            let (mut stream, _) = listener_read.accept().unwrap();
            let mut line = String::new();
            BufReader::new(stream.try_clone().unwrap())
                .read_line(&mut line)
                .unwrap();
            let envelope: Value = serde_json::from_str(line.trim()).unwrap();
            let resp = json!({
                "ok": true,
                "exitCode": 0,
                "data": {
                    "notes": [{ "topic": "contract:POST /api/signup", "message": "returns 201" }]
                }
            });
            writeln!(stream, "{resp}").unwrap();
            let _ = stream.flush();
            envelope
        });

        let target_read = CliDiscoveryTarget {
            socket_path: sock_read.clone(),
            token: "tok-br-1".into(),
        };
        let res_read = run_sessions_board_read(None, Some(target_read), Some("term-3"));
        assert!(
            !res_read.is_error,
            "board_read failed: {}",
            res_read.content
        );
        let req_read = server_read.join().unwrap();
        let _ = std::fs::remove_file(&sock_read);
        assert_eq!(req_read["token"], "tok-br-1");
        assert_eq!(req_read["command"]["type"], "plan_board_read");
        assert_eq!(req_read["command"]["terminalId"], "term-3");
        let parsed_read: Value = serde_json::from_str(&res_read.content).unwrap();
        assert_eq!(
            parsed_read["notes"][0]["topic"],
            "contract:POST /api/signup"
        );

        // 2. plan_board_post
        let short_id2 = &uuid::Uuid::new_v4().simple().to_string()[..8];
        let sock_post = std::path::PathBuf::from(format!("/tmp/selt-bp-{short_id2}.sock"));
        let _ = std::fs::remove_file(&sock_post);
        let listener_post = UnixListener::bind(&sock_post).unwrap();

        let server_post = std::thread::spawn(move || {
            let (mut stream, _) = listener_post.accept().unwrap();
            let mut line = String::new();
            BufReader::new(stream.try_clone().unwrap())
                .read_line(&mut line)
                .unwrap();
            let envelope: Value = serde_json::from_str(line.trim()).unwrap();
            let resp = json!({
                "ok": true,
                "exitCode": 0,
                "message": "Posted note to Plan Board",
                "data": { "topic": "contract:POST /api/signup", "notified": 2 }
            });
            writeln!(stream, "{resp}").unwrap();
            let _ = stream.flush();
            envelope
        });

        let target_post = CliDiscoveryTarget {
            socket_path: sock_post.clone(),
            token: "tok-bp-1".into(),
        };
        let res_post = run_sessions_board_post(
            &ctx,
            &json!({
                "action": "board_post",
                "topic": "contract:POST /api/signup",
                "message": "returns { id, email }",
                "broadcast": false
            }),
            Some(target_post),
            1,
            Some("term-3"),
        );
        assert!(
            !res_post.is_error,
            "board_post failed: {}",
            res_post.content
        );
        let req_post = server_post.join().unwrap();
        let _ = std::fs::remove_file(&sock_post);
        assert_eq!(req_post["token"], "tok-bp-1");
        assert_eq!(req_post["command"]["type"], "plan_board_post");
        assert_eq!(req_post["command"]["topic"], "contract:POST /api/signup");
        assert_eq!(req_post["command"]["message"], "returns { id, email }");
        assert_eq!(req_post["command"]["broadcast"], false);
        assert_eq!(req_post["command"]["hop"], 0);
        assert_eq!(req_post["command"]["sourceTerminalId"], "term-3");
        assert_eq!(req_post["command"]["sourceSessionId"], "core-origin");
        assert!(res_post.content.contains("Posted note to Plan Board"));
    }

    #[cfg(unix)]
    #[test]
    fn sessions_board_post_non_broadcast_skips_hop_guard_and_sends_zero() {
        use std::io::{BufRead, BufReader, Write};
        use std::os::unix::net::UnixListener;

        let root = std::env::temp_dir().join(format!(
            "selt-sessions-board-hop-{}",
            uuid::Uuid::new_v4().simple()
        ));
        let mut ctx = test_ctx(root, Some("core-origin"));
        ctx.sessions_root = None;

        let short_id = &uuid::Uuid::new_v4().simple().to_string()[..8];
        let sock_post = std::path::PathBuf::from(format!("/tmp/selt-bph-{short_id}.sock"));
        let _ = std::fs::remove_file(&sock_post);
        let listener_post = UnixListener::bind(&sock_post).unwrap();

        let server_post = std::thread::spawn(move || {
            let (mut stream, _) = listener_post.accept().unwrap();
            let mut line = String::new();
            BufReader::new(stream.try_clone().unwrap())
                .read_line(&mut line)
                .unwrap();
            let envelope: Value = serde_json::from_str(line.trim()).unwrap();
            let resp = json!({
                "ok": true,
                "exitCode": 0,
                "message": "Posted note to Plan Board",
                "data": { "topic": "general", "notified": 0 }
            });
            writeln!(stream, "{resp}").unwrap();
            let _ = stream.flush();
            envelope
        });

        let target_post = CliDiscoveryTarget {
            socket_path: sock_post.clone(),
            token: "tok-bph-1".into(),
        };
        let res_post = run_sessions_board_post(
            &ctx,
            &json!({
                "action": "board_post",
                "topic": "",
                "message": "record final note",
                "broadcast": false
            }),
            Some(target_post),
            MAX_NO_PROGRESS_HOPS,
            Some("term-3"),
        );
        assert!(
            !res_post.is_error,
            "non-broadcast board_post failed: {}",
            res_post.content
        );
        let req_post = server_post.join().unwrap();
        let _ = std::fs::remove_file(&sock_post);
        assert_eq!(req_post["command"]["type"], "plan_board_post");
        assert_eq!(req_post["command"]["broadcast"], false);
        assert_eq!(req_post["command"]["hop"], 0);
        assert!(req_post["command"].get("topic").is_none());
    }

    #[test]
    fn board_read_json_truncation_drops_oldest_and_preserves_newest() {
        let notes: Vec<Value> = (0..20)
            .map(|i| {
                json!({
                    "topic": format!("topic-{i}"),
                    "message": format!("note-{i}-{}", "x".repeat(3_000)),
                })
            })
            .collect();
        let payload = json!({ "notes": notes });
        let raw = serde_json::to_string(&payload).unwrap();
        assert!(raw.len() > MAX_OUTPUT_BYTES);

        let bounded = bound_board_read_json(&raw, MAX_OUTPUT_BYTES);
        assert!(bounded.len() <= MAX_OUTPUT_BYTES);
        let parsed: Value = serde_json::from_str(&bounded).unwrap();
        assert_eq!(parsed["truncatedNotes"], true);
        let kept = parsed["notes"].as_array().unwrap();
        assert!(!kept.is_empty());
        assert_eq!(kept.last().unwrap()["topic"], "topic-19");
        assert_ne!(kept.first().unwrap()["topic"], "topic-0");
    }

    #[cfg(unix)]
    #[test]
    fn sessions_close_round_trips_over_ipc_and_rejects_missing_target() {
        use std::io::{BufRead, BufReader, Write};
        use std::os::unix::net::UnixListener;

        let root = std::env::temp_dir().join(format!(
            "selt-sessions-close-{}",
            uuid::Uuid::new_v4().simple()
        ));
        let mut ctx = test_ctx(root, Some("core-origin"));
        ctx.sessions_root = None;

        // Missing target rejected before IPC.
        let missing = run_sessions_close(&ctx, &json!({ "action": "close" }), None, Some("term-1"));
        assert!(missing.is_error);
        assert!(
            missing
                .content
                .contains("requires session_id or terminal_id"),
            "unexpected error: {}",
            missing.content
        );

        // Self-close rejected locally before IPC (both session_id and terminal_id).
        let self_sid = run_sessions_close(
            &ctx,
            &json!({ "action": "close", "session_id": "core-origin" }),
            None,
            Some("term-1"),
        );
        assert!(self_sid.is_error);
        assert!(
            self_sid
                .content
                .contains("cannot close the current session")
        );

        let self_tid = run_sessions_close(
            &ctx,
            &json!({ "action": "close", "terminal_id": "term-1" }),
            None,
            Some("term-1"),
        );
        assert!(self_tid.is_error);
        assert!(
            self_tid
                .content
                .contains("cannot close the current session")
        );

        // Default force: false
        let short_id = &uuid::Uuid::new_v4().simple().to_string()[..8];
        let sock_default = std::path::PathBuf::from(format!("/tmp/selt-sc-{short_id}.sock"));
        let _ = std::fs::remove_file(&sock_default);
        let listener_default = UnixListener::bind(&sock_default).unwrap();

        let server_default = std::thread::spawn(move || {
            let (mut stream, _) = listener_default.accept().unwrap();
            let mut line = String::new();
            BufReader::new(stream.try_clone().unwrap())
                .read_line(&mut line)
                .unwrap();
            let envelope: Value = serde_json::from_str(line.trim()).unwrap();
            let resp = json!({
                "ok": true,
                "exitCode": 0,
                "message": "Closed tab term-7",
                "data": { "terminalId": "term-7", "closed": true }
            });
            writeln!(stream, "{resp}").unwrap();
            let _ = stream.flush();
            envelope
        });

        let target_default = CliDiscoveryTarget {
            socket_path: sock_default.clone(),
            token: "tok-sc-1".into(),
        };
        let res_default = run_sessions_close(
            &ctx,
            &json!({ "action": "close", "terminal_id": "term-7" }),
            Some(target_default),
            Some("term-1"),
        );
        assert!(
            !res_default.is_error,
            "close (default force) failed: {}",
            res_default.content
        );
        let req_default = server_default.join().unwrap();
        let _ = std::fs::remove_file(&sock_default);
        assert_eq!(req_default["token"], "tok-sc-1");
        assert_eq!(req_default["command"]["type"], "session_close");
        assert_eq!(req_default["command"]["terminalId"], "term-1");
        assert_eq!(req_default["command"]["sourceTerminalId"], "term-1");
        assert_eq!(req_default["command"]["sourceSessionId"], "core-origin");
        assert_eq!(req_default["command"]["targetTerminalId"], "term-7");
        assert!(req_default["command"].get("targetSessionId").is_none());
        assert_eq!(req_default["command"]["force"], false);
        assert!(res_default.content.contains("Closed tab term-7"));

        // Explicit force: true with session_id
        let short_id2 = &uuid::Uuid::new_v4().simple().to_string()[..8];
        let sock_force = std::path::PathBuf::from(format!("/tmp/selt-scf-{short_id2}.sock"));
        let _ = std::fs::remove_file(&sock_force);
        let listener_force = UnixListener::bind(&sock_force).unwrap();

        let server_force = std::thread::spawn(move || {
            let (mut stream, _) = listener_force.accept().unwrap();
            let mut line = String::new();
            BufReader::new(stream.try_clone().unwrap())
                .read_line(&mut line)
                .unwrap();
            let envelope: Value = serde_json::from_str(line.trim()).unwrap();
            let resp = json!({
                "ok": true,
                "exitCode": 0,
                "message": "Closed session core-target-9"
            });
            writeln!(stream, "{resp}").unwrap();
            let _ = stream.flush();
            envelope
        });

        let target_force = CliDiscoveryTarget {
            socket_path: sock_force.clone(),
            token: "tok-sc-2".into(),
        };
        let res_force = run_sessions_close(
            &ctx,
            &json!({
                "action": "close",
                "session_id": "core-target-9",
                "force": true
            }),
            Some(target_force),
            Some("term-1"),
        );
        assert!(
            !res_force.is_error,
            "close (force=true) failed: {}",
            res_force.content
        );
        let req_force = server_force.join().unwrap();
        let _ = std::fs::remove_file(&sock_force);
        assert_eq!(req_force["token"], "tok-sc-2");
        assert_eq!(req_force["command"]["type"], "session_close");
        assert_eq!(req_force["command"]["targetSessionId"], "core-target-9");
        assert!(req_force["command"].get("targetTerminalId").is_none());
        assert_eq!(req_force["command"]["force"], true);
        assert!(res_force.content.contains("Closed session core-target-9"));
    }

    #[test]
    fn claims_actions_validate_paths_and_refuse_worldline_candidate() {
        let root = std::env::temp_dir().join(format!(
            "selt-sessions-claims-{}",
            uuid::Uuid::new_v4().simple()
        ));
        let mut ctx = test_ctx(root.clone(), Some("sess-1"));
        ctx.worldline_candidate = true;
        let refused_acq = run_claims_acquire(
            &ctx,
            &json!({ "action": "claims_acquire", "paths": ["src/a.rs"] }),
            None,
            Some("term-1"),
        );
        assert!(refused_acq.is_error);
        assert!(refused_acq.content.contains("worldline"));

        let refused_rel = run_claims_release(
            &ctx,
            &json!({ "action": "claims_release" }),
            None,
            Some("term-1"),
        );
        assert!(refused_rel.is_error);

        ctx.worldline_candidate = false;
        let bad_path = run_claims_acquire(
            &ctx,
            &json!({ "action": "claims_acquire", "paths": ["../escape"] }),
            None,
            Some("term-1"),
        );
        assert!(bad_path.is_error);

        let empty_paths = run_claims_acquire(
            &ctx,
            &json!({ "action": "claims_acquire", "paths": [] }),
            None,
            Some("term-1"),
        );
        assert!(empty_paths.is_error);

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn collab_phase3_actions_validate_worldline_kind_and_hop_guard() {
        let root = std::env::temp_dir().join(format!(
            "selt-sessions-p3-{}",
            uuid::Uuid::new_v4().simple()
        ));
        let mut ctx = test_ctx(root.clone(), Some("sess-1"));

        // Invalid kind refused before IPC.
        let bad_kind = run_sessions_board_post(
            &ctx,
            &json!({ "action": "board_post", "topic": "api", "message": "ok", "kind": "invalid" }),
            None,
            0,
            Some("term-1"),
        );
        assert!(bad_kind.is_error);
        assert!(bad_kind.content.contains("invalid kind"));

        // board_delete requires note_id or topic.
        let empty_del = run_sessions_board_delete(
            &ctx,
            &json!({ "action": "board_delete" }),
            None,
            Some("term-1"),
        );
        assert!(empty_del.is_error);

        // Worldline candidates refuse all mutating Phase 3 actions.
        ctx.worldline_candidate = true;
        assert!(
            run_sessions_board_delete(
                &ctx,
                &json!({ "action": "board_delete", "topic": "api" }),
                None,
                Some("term-1"),
            )
            .is_error
        );
        assert!(
            run_sessions_plan_claim(
                &ctx,
                &json!({ "action": "plan_claim", "task_index": 0 }),
                None,
                Some("term-1"),
            )
            .is_error
        );
        assert!(
            run_sessions_plan_submit_review(
                &ctx,
                &json!({ "action": "plan_submit_review", "task_index": 0 }),
                None,
                0,
                Some("term-1"),
            )
            .is_error
        );
        assert!(
            run_sessions_plan_complete(
                &ctx,
                &json!({ "action": "plan_complete", "task_index": 0 }),
                None,
                0,
                Some("term-1"),
            )
            .is_error
        );

        ctx.worldline_candidate = false;
        // plan_complete blocked requires reason.
        let missing_reason = run_sessions_plan_complete(
            &ctx,
            &json!({ "action": "plan_complete", "task_index": 0, "outcome": "blocked" }),
            None,
            0,
            Some("term-1"),
        );
        assert!(missing_reason.is_error);
        assert!(missing_reason.content.contains("reason"));

        // plan_complete rejects non-boolean notify_on_done and NUL bytes in message.
        let bad_notify = run_sessions_plan_complete(
            &ctx,
            &json!({ "action": "plan_complete", "task_index": 0, "outcome": "reopen", "message": "fix", "notify_on_done": "yes" }),
            None,
            0,
            Some("term-1"),
        );
        assert!(bad_notify.is_error);
        assert!(bad_notify.content.contains("notify_on_done"));

        let nul_msg = run_sessions_plan_complete(
            &ctx,
            &json!({ "action": "plan_complete", "task_index": 0, "outcome": "reopen", "message": "bad\0msg" }),
            None,
            0,
            Some("term-1"),
        );
        assert!(nul_msg.is_error);
        assert!(nul_msg.content.contains("NUL"));

        // plan_submit_review with reviewer enforces hop guard.
        let hop_guard = run_sessions_plan_submit_review(
            &ctx,
            &json!({ "action": "plan_submit_review", "task_index": 0, "reviewer_terminal_id": "term-2" }),
            None,
            MAX_NO_PROGRESS_HOPS,
            Some("term-1"),
        );
        assert!(hop_guard.is_error);
        assert!(hop_guard.content.contains("Loop guard"));

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn collab_phase4_actions_validate_task_id_plan_add_wait_and_notify_terminals() {
        let root = std::env::temp_dir().join(format!(
            "selt-sessions-p4-{}",
            uuid::Uuid::new_v4().simple()
        ));
        let mut ctx = test_ctx(root.clone(), Some("sess-p4"));

        // Selector accepts task_id and refuses missing/NUL.
        let mut sel_obj = serde_json::Map::new();
        insert_plan_task_selector(&mut sel_obj, &json!({ "task_id": "t-api" })).unwrap();
        assert_eq!(sel_obj.get("taskId"), Some(&json!("t-api")));
        assert!(insert_plan_task_selector(&mut sel_obj, &json!({})).is_err());
        assert!(insert_plan_task_selector(&mut sel_obj, &json!({ "task_id": "bad\0id" })).is_err());

        // Worldline refusal for new actions.
        ctx.worldline_candidate = true;
        assert!(
            run_sessions_plan_add(
                &ctx,
                &json!({ "action": "plan_add", "tasks": [{ "text": "Build API" }] }),
                None,
                Some("term-1"),
            )
            .is_error
        );
        assert!(run_sessions_plan_claim_next(&ctx, None, Some("term-1")).is_error);
        assert!(
            run_sessions_plan_wait(
                &ctx,
                &json!({ "action": "plan_wait", "task_ids": ["t-1"] }),
                None,
                Some("term-1"),
            )
            .is_error
        );

        ctx.worldline_candidate = false;
        // plan_add validation.
        assert!(
            run_sessions_plan_add(
                &ctx,
                &json!({ "action": "plan_add", "tasks": [] }),
                None,
                Some("term-1"),
            )
            .is_error
        );
        let too_many_tasks: Vec<Value> = (0..21)
            .map(|i| json!({ "text": format!("T{i}") }))
            .collect();
        assert!(
            run_sessions_plan_add(
                &ctx,
                &json!({ "action": "plan_add", "tasks": too_many_tasks }),
                None,
                Some("term-1"),
            )
            .is_error
        );
        assert!(
            run_sessions_plan_add(
                &ctx,
                &json!({ "action": "plan_add", "tasks": [{ "text": "   " }] }),
                None,
                Some("term-1"),
            )
            .is_error
        );
        assert!(
            run_sessions_plan_add(
                &ctx,
                &json!({ "action": "plan_add", "tasks": [{ "text": "A", "paths": ["../bad"] }] }),
                None,
                Some("term-1"),
            )
            .is_error
        );

        // plan_wait validation.
        assert!(
            run_sessions_plan_wait(
                &ctx,
                &json!({ "action": "plan_wait", "task_ids": [] }),
                None,
                Some("term-1"),
            )
            .is_error
        );
        let too_many_wait: Vec<String> = (0..9).map(|i| format!("t-{i}")).collect();
        assert!(
            run_sessions_plan_wait(
                &ctx,
                &json!({ "action": "plan_wait", "task_ids": too_many_wait }),
                None,
                Some("term-1"),
            )
            .is_error
        );
        assert!(
            run_sessions_plan_wait(
                &ctx,
                &json!({ "action": "plan_wait", "task_ids": ["t-\0"] }),
                None,
                Some("term-1"),
            )
            .is_error
        );
        assert!(
            run_sessions_plan_wait(
                &ctx,
                &json!({ "action": "plan_wait", "task_ids": ["t-1"], "mode": "bogus" }),
                None,
                Some("term-1"),
            )
            .is_error
        );
        assert!(
            run_sessions_plan_wait(
                &ctx,
                &json!({ "action": "plan_wait", "task_ids": ["t-1"], "until": "bogus" }),
                None,
                Some("term-1"),
            )
            .is_error
        );

        // board_post notify_terminals validation.
        assert!(
            run_sessions_board_post(
                &ctx,
                &json!({ "action": "board_post", "message": "hi", "notify_terminals": ["../bad"] }),
                None,
                0,
                Some("term-1"),
            )
            .is_error
        );
        let too_many_notify: Vec<String> = (0..17).map(|i| format!("term-{i}")).collect();
        assert!(
            run_sessions_board_post(
                &ctx,
                &json!({ "action": "board_post", "message": "hi", "notify_terminals": too_many_notify }),
                None,
                0,
                Some("term-1"),
            )
            .is_error
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    #[cfg(unix)]
    #[test]
    fn collab_phase4_actions_send_expected_ipc_payloads() {
        use std::io::{BufRead, BufReader, Write};
        use std::os::unix::net::UnixListener;

        fn spawn_one_shot(prefix: &str, reply: Value) -> (PathBuf, std::thread::JoinHandle<Value>) {
            let short_id = &uuid::Uuid::new_v4().simple().to_string()[..8];
            let sock = std::path::PathBuf::from(format!("/tmp/selt-{prefix}-{short_id}.sock"));
            let _ = std::fs::remove_file(&sock);
            let listener = UnixListener::bind(&sock).unwrap();
            let handle = std::thread::spawn(move || {
                let (mut stream, _) = listener.accept().unwrap();
                let mut line = String::new();
                BufReader::new(stream.try_clone().unwrap())
                    .read_line(&mut line)
                    .unwrap();
                let env: Value = serde_json::from_str(line.trim()).unwrap();
                writeln!(stream, "{reply}").unwrap();
                let _ = stream.flush();
                env
            });
            (sock, handle)
        }

        let root = std::env::temp_dir().join(format!(
            "selt-sessions-p4-ipc-{}",
            uuid::Uuid::new_v4().simple()
        ));
        let ctx = test_ctx(root.clone(), Some("sess-p4"));

        // plan_add
        let (sock_add, srv_add) = spawn_one_shot(
            "p4-add",
            json!({ "ok": true, "exitCode": 0, "message": "Added 1 task" }),
        );
        let res_add = run_sessions_plan_add(
            &ctx,
            &json!({
                "action": "plan_add",
                "replace": true,
                "tasks": [{
                    "id": "t-api",
                    "text": "Implement API",
                    "paths": ["./src/api.rs"],
                    "depends_on": ["t-core"],
                    "model": "openai/gpt-5.4"
                }]
            }),
            Some(CliDiscoveryTarget {
                socket_path: sock_add.clone(),
                token: "tok-add".into(),
            }),
            Some("term-1"),
        );
        assert!(!res_add.is_error, "plan_add failed: {}", res_add.content);
        let env_add = srv_add.join().unwrap();
        let _ = std::fs::remove_file(&sock_add);
        assert_eq!(env_add["command"]["type"], "plan_task_add");
        assert_eq!(env_add["command"]["replace"], true);
        assert_eq!(env_add["command"]["sourceTerminalId"], "term-1");
        assert_eq!(env_add["command"]["sourceSessionId"], "sess-p4");
        assert_eq!(env_add["command"]["tasks"][0]["id"], "t-api");
        assert_eq!(
            env_add["command"]["tasks"][0]["paths"],
            json!(["src/api.rs"])
        );
        assert_eq!(
            env_add["command"]["tasks"][0]["depends_on"],
            json!(["t-core"])
        );

        // plan_claim_next
        let (sock_next, srv_next) = spawn_one_shot(
            "p4-next",
            json!({ "ok": true, "exitCode": 0, "message": "Claimed t-api" }),
        );
        let res_next = run_sessions_plan_claim_next(
            &ctx,
            Some(CliDiscoveryTarget {
                socket_path: sock_next.clone(),
                token: "tok-next".into(),
            }),
            Some("term-2"),
        );
        assert!(
            !res_next.is_error,
            "plan_claim_next failed: {}",
            res_next.content
        );
        let env_next = srv_next.join().unwrap();
        let _ = std::fs::remove_file(&sock_next);
        assert_eq!(env_next["command"]["type"], "plan_task_claim_next");
        assert_eq!(env_next["command"]["sourceTerminalId"], "term-2");
        assert_eq!(env_next["command"]["sourceSessionId"], "sess-p4");

        // plan_wait
        let (sock_wait, srv_wait) = spawn_one_shot(
            "p4-wait",
            json!({ "ok": true, "exitCode": 0, "message": "Waiting on t-api" }),
        );
        let res_wait = run_sessions_plan_wait(
            &ctx,
            &json!({
                "action": "plan_wait",
                "task_ids": ["t-api", "t-api", "t-ui"],
                "reason": "Need contract"
            }),
            Some(CliDiscoveryTarget {
                socket_path: sock_wait.clone(),
                token: "tok-wait".into(),
            }),
            Some("term-3"),
        );
        assert!(!res_wait.is_error, "plan_wait failed: {}", res_wait.content);
        let env_wait = srv_wait.join().unwrap();
        let _ = std::fs::remove_file(&sock_wait);
        assert_eq!(env_wait["command"]["type"], "plan_task_wait");
        assert_eq!(env_wait["command"]["taskIds"], json!(["t-api", "t-ui"]));
        assert_eq!(env_wait["command"]["reason"], "Need contract");
        assert_eq!(env_wait["command"]["sourceTerminalId"], "term-3");

        // board_post with notify_terminals
        let (sock_bp, srv_bp) = spawn_one_shot(
            "p4-bp",
            json!({ "ok": true, "exitCode": 0, "message": "Posted" }),
        );
        let res_bp = run_sessions_board_post(
            &ctx,
            &json!({
                "action": "board_post",
                "topic": "contract:api",
                "kind": "contract",
                "message": "POST /items -> 201",
                "notify_terminals": ["term-2", "term-2", "term-3"]
            }),
            Some(CliDiscoveryTarget {
                socket_path: sock_bp.clone(),
                token: "tok-bp".into(),
            }),
            0,
            Some("term-1"),
        );
        assert!(!res_bp.is_error, "board_post failed: {}", res_bp.content);
        let env_bp = srv_bp.join().unwrap();
        let _ = std::fs::remove_file(&sock_bp);
        assert_eq!(
            env_bp["command"]["notifyTerminals"],
            json!(["term-2", "term-3"])
        );

        // board_post with kind=question + plan_add with invariants.
        let (sock_q, srv_q) = spawn_one_shot(
            "p4-q",
            json!({ "ok": true, "exitCode": 0, "message": "Posted" }),
        );
        let res_q = run_sessions_board_post(
            &ctx,
            &json!({
                "action": "board_post",
                "topic": "question:wal",
                "kind": "question",
                "message": "Should truncated frames return EOF or CorruptFrame?",
            }),
            Some(CliDiscoveryTarget {
                socket_path: sock_q.clone(),
                token: "tok-q".into(),
            }),
            0,
            Some("term-2"),
        );
        assert!(!res_q.is_error, "question post failed: {}", res_q.content);
        let env_q = srv_q.join().unwrap();
        let _ = std::fs::remove_file(&sock_q);
        assert_eq!(env_q["command"]["kind"], "question");
        assert_eq!(env_q["command"]["broadcast"], true);

        let (sock_inv, srv_inv) = spawn_one_shot(
            "p4-inv",
            json!({ "ok": true, "exitCode": 0, "message": "Added" }),
        );
        let res_inv = run_sessions_plan_add(
            &ctx,
            &json!({
                "action": "plan_add",
                "tasks": [{
                    "id": "wal",
                    "text": "Build WAL",
                    "invariants": ["fsync before index", "FSYNC BEFORE INDEX", "no partial writes"],
                    "reviewer_target": "Claude",
                    "reviewer_model": "claude-opus-4-6",
                }],
            }),
            Some(CliDiscoveryTarget {
                socket_path: sock_inv.clone(),
                token: "tok-inv".into(),
            }),
            Some("term-1"),
        );
        assert!(
            !res_inv.is_error,
            "invariants plan_add failed: {}",
            res_inv.content
        );
        let env_inv = srv_inv.join().unwrap();
        let _ = std::fs::remove_file(&sock_inv);
        assert_eq!(
            env_inv["command"]["tasks"][0]["invariants"],
            json!(["fsync before index", "no partial writes"])
        );
        assert_eq!(env_inv["command"]["tasks"][0]["reviewerTarget"], "claude");
        assert_eq!(
            env_inv["command"]["tasks"][0]["reviewerModel"],
            "claude-opus-4-6"
        );
        let bad_rt = run_sessions_plan_add(
            &ctx,
            &json!({ "action": "plan_add", "tasks": [{ "text": "Bad", "reviewer_target": "unknown" }] }),
            None,
            Some("term-1"),
        );
        assert!(bad_rt.is_error);
        let bad_rm = run_sessions_plan_add(
            &ctx,
            &json!({ "action": "plan_add", "tasks": [{ "text": "Bad", "reviewer_model": "-bad model" }] }),
            None,
            Some("term-1"),
        );
        assert!(bad_rm.is_error);
        let bad_inv = run_sessions_plan_add(
            &ctx,
            &json!({ "action": "plan_add", "tasks": [{ "text": "Bad", "invariants": ["x\0y"] }] }),
            None,
            Some("term-1"),
        );
        assert!(bad_inv.is_error);

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn windowed_session_read_preserves_multi_settings_and_handles_false_positives_and_board_cap() {
        let root = std::env::temp_dir().join(format!(
            "selt-sessions-window-edge-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        let cur = root.join("sess-multi").join("current");
        std::fs::create_dir_all(&cur).unwrap();
        let seg = cur.join("session.jsonl");
        let lines = [
            json!({"type": "settings", "model": "claude-sonnet-4-5", "effort": "medium"}),
            json!({"type": "settings", "model": Value::Null, "effort": "high"}),
            json!({"type": "message", "storageSeq": 1, "message": {"role": "user", "content": "first message"}}),
            json!({"type": "message", "storageSeq": 2, "message": {"role": "assistant", "content": "second message"}}),
        ];
        let body = lines
            .iter()
            .map(|v| serde_json::to_string(v).unwrap())
            .collect::<Vec<_>>()
            .join("\n")
            + "\n";
        std::fs::write(&seg, &body).unwrap();

        let out = read_project_session(&root, "sess-multi", None, Some(10), false).unwrap();
        assert_eq!(out.model.as_deref(), Some("claude-sonnet-4-5"));
        assert_eq!(out.effort.as_deref(), Some("high"));
        assert_eq!(out.total_messages, 2);
        assert!(out.text.contains("first message"));
        assert!(out.text.contains("second message"));

        // Non-message record containing a nested `{"type":"message"}` object OUTSIDE the
        // requested tail window (`limit=1` on 3 messages) must never skew `total_messages` or offsets.
        let cur_fp = root.join("sess-fp").join("current");
        std::fs::create_dir_all(&cur_fp).unwrap();
        let seg_fp = cur_fp.join("session.jsonl");
        let fp_body = format!(
            "{}\n{}\n{}\n{}\n",
            json!({"type": "meta", "nested": {"type": "message"}}),
            json!({"type": "message", "storageSeq": 1, "message": {"role": "user", "content": "msg one"}}),
            json!({"type": "message", "storageSeq": 2, "message": {"role": "assistant", "content": "msg two"}}),
            json!({"type": "message", "storageSeq": 3, "message": {"role": "user", "content": "msg three"}}),
        );
        std::fs::write(&seg_fp, fp_body).unwrap();
        let out_fp = read_project_session(&root, "sess-fp", None, Some(1), false).unwrap();
        assert_eq!(out_fp.total_messages, 3);
        assert!(out_fp.text.contains("msg three"));
        assert!(!out_fp.text.contains("msg two"));

        // Pretty-printed board JSON whose compact form already fits must not be truncated.
        let pretty_board = serde_json::to_string_pretty(&json!({
            "notes": [{"id": "n-1", "body": "short"}]
        }))
        .unwrap();
        let compact_len = serde_json::to_string(&json!({
            "notes": [{"id": "n-1", "body": "short"}]
        }))
        .unwrap()
        .len();
        assert!(pretty_board.len() > compact_len);
        let kept_pretty = bound_board_read_json(&pretty_board, compact_len + 2);
        let kept_parsed: Value = serde_json::from_str(&kept_pretty).unwrap();
        assert!(kept_parsed.get("truncatedNotes").is_none());
        assert_eq!(kept_parsed["notes"].as_array().unwrap().len(), 1);

        // `bound_board_read_json` must drop oldest notes in O(N) and set `truncated: true`.
        let notes: Vec<Value> = (0..200)
            .map(|i| {
                json!({
                    "id": format!("n-{i:03}"),
                    "topic": "general",
                    "body": format!("note payload #{i} {}", "x".repeat(80)),
                })
            })
            .collect();
        let raw_board = serde_json::to_string(&json!({ "notes": notes })).unwrap();
        let bounded = bound_board_read_json(&raw_board, 2_048);
        assert!(bounded.len() <= 2_048);
        let parsed: Value = serde_json::from_str(&bounded).unwrap();
        assert_eq!(parsed["truncatedNotes"], json!(true));
        let kept = parsed["notes"].as_array().unwrap();
        assert!(!kept.is_empty());
        assert_eq!(kept.last().unwrap()["id"], json!("n-199"));

        let _ = std::fs::remove_dir_all(&root);
    }
}
