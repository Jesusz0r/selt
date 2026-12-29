//! External CLI hook payloads -> shared `SidecarEvent` / activity signals.
//!
//! 1:1 port of `v0.1.80:electron/external-cli/activity.ts` and
//! `muse.ts:museNotificationFacts`. Observational only.

use std::collections::HashSet;
use std::path::{Component, PathBuf};

use regex::Regex;
use serde_json::{Map, Value, json};

use crate::sidecar::{SidecarEvent, SidecarEventKind};

use super::ExternalCli;

const FILE_PATH_KEYS: &[&str] = &[
    "file_path",
    "filePath",
    "TargetFile",
    "AbsolutePath",
    "Path",
    "target_file",
    "notebook_path",
    "old_path",
    "oldPath",
    "new_path",
    "newPath",
    "source_path",
    "sourcePath",
    "destination_path",
    "destinationPath",
    "from_path",
    "to_path",
    "path",
    "filename",
];

const PATCH_CONTENT_KEYS: &[&str] = &["input", "patch", "diff"];
const MAX_PATCH_PATHS: usize = 32;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HookFact {
    ExternalReady,
    ExternalTurn,
    ExternalStop,
    ExternalStopFailure,
    ExternalInterrupt,
    ExternalSessionEnd,
    ExternalPermission {
        request_id: String,
        reason: Option<String>,
    },
    ExternalPermissionClear {
        request_id: String,
    },
    ExternalTool {
        target: String,
    },
    ExternalToolEnd {
        target: String,
        tool_name: Option<String>,
        path: Option<String>,
        is_error: bool,
    },
    ExternalSubagentStart {
        id: Option<String>,
        agent_type: Option<String>,
        description: Option<String>,
        transcript_path: Option<PathBuf>,
    },
    ExternalSubagentStop {
        id: Option<String>,
    },
}

fn text_field(map: &Map<String, Value>, keys: &[&str]) -> String {
    for &key in keys {
        if let Some(val) = map.get(key).and_then(Value::as_str) {
            let trimmed = val.trim();
            if !trimmed.is_empty() {
                return trimmed.to_string();
            }
        }
    }
    String::new()
}

fn tool_call_record(map: &Map<String, Value>) -> Option<&Map<String, Value>> {
    map.get("toolCall")
        .or_else(|| map.get("tool_call"))
        .and_then(Value::as_object)
}

fn tool_name(map: &Map<String, Value>) -> String {
    let direct = text_field(map, &["tool_name", "toolName"]);
    if !direct.is_empty() {
        return direct;
    }
    tool_call_record(map)
        .map(|call| text_field(call, &["name"]))
        .unwrap_or_default()
}

fn step_target(map: &Map<String, Value>) -> String {
    let step = map.get("stepIdx").or_else(|| map.get("step_idx"));
    if let Some(n) = step.and_then(Value::as_i64)
        && n >= 0
    {
        return format!("step:{n}");
    }
    String::new()
}

fn tool_target(map: &Map<String, Value>) -> String {
    let id = text_field(map, &["tool_use_id", "toolUseId"]);
    if !id.is_empty() {
        return id;
    }
    let step = step_target(map);
    if !step.is_empty() {
        return step;
    }
    tool_name(map)
}

fn permission_id(cli: ExternalCli, map: &Map<String, Value>) -> String {
    let name = tool_name(map);
    if name.is_empty() {
        format!("{}:permission", cli.id())
    } else {
        format!("{}:{name}", cli.id())
    }
}

fn normalize_event_name(raw: &str) -> Option<&'static str> {
    let key: String = raw
        .chars()
        .filter(|&c| c != '_')
        .flat_map(char::to_lowercase)
        .collect();
    match key.as_str() {
        "userpromptsubmit" => Some("UserPromptSubmit"),
        "pretooluse" => Some("PreToolUse"),
        "toolusestart" => Some("ToolUseStart"),
        "posttooluse" => Some("PostToolUse"),
        "posttoolusefailure" => Some("PostToolUseFailure"),
        "permissionrequest" => Some("PermissionRequest"),
        "permissiondenied" => Some("PermissionDenied"),
        "elicitation" => Some("Elicitation"),
        "elicitationresult" => Some("ElicitationResult"),
        "stop" => Some("Stop"),
        "stopfailure" => Some("StopFailure"),
        "interrupt" | "stopcancelled" | "stopcanceled" => Some("Interrupt"),
        "sessionstart" => Some("SessionStart"),
        "sessionend" => Some("SessionEnd"),
        "subagentstart" => Some("SubagentStart"),
        "subagentstop" => Some("SubagentStop"),
        "notification" => Some("Notification"),
        "preinvocation" => Some("PreInvocation"),
        "postinvocation" => Some("PostInvocation"),
        _ => None,
    }
}

fn event_name(map: &Map<String, Value>) -> Option<&'static str> {
    let raw = text_field(
        map,
        &[
            "hook_event_name",
            "hookEventName",
            "event_name",
            "eventName",
        ],
    );
    normalize_event_name(&raw)
}

/// Return the canonical normalized hook event name from a hook payload.
pub fn hook_event_name(payload: &Value) -> Option<&'static str> {
    payload.as_object().and_then(event_name)
}

/// Return the normalized tool name from a hook payload when present.
pub fn hook_tool_name(payload: &Value) -> Option<String> {
    let map = payload.as_object()?;
    let name = tool_name(map);
    (!name.is_empty()).then_some(name)
}

/// Return all extracted tool file paths from a hook payload.
pub fn hook_tool_paths(payload: &Value) -> Vec<String> {
    payload.as_object().map(tool_paths).unwrap_or_default()
}

/// Return a validated absolute working directory (`cwd`) from a hook payload when present.
pub fn hook_cwd(payload: &Value) -> Option<PathBuf> {
    let map = payload.as_object()?;
    let raw = text_field(map, &["cwd"]);
    validate_abs_dir_str(&raw)
}

fn validate_abs_dir_str(raw: &str) -> Option<PathBuf> {
    let cleaned = clean_path_str(raw)?;
    let path = PathBuf::from(cleaned);
    if !path.is_absolute() || path.components().any(|c| matches!(c, Component::ParentDir)) {
        return None;
    }
    Some(path)
}

/// Return the `turn_id` / `turnId` field from a hook payload when present.
pub fn hook_turn_id(payload: &Value) -> Option<String> {
    let map = payload.as_object()?;
    let id = text_field(map, &["turn_id", "turnId"]);
    (!id.is_empty()).then_some(id)
}

fn subagent_tracking_id_from_map(map: &Map<String, Value>) -> Option<String> {
    let id = text_field(
        map,
        &[
            "child_session_id",
            "childSessionId",
            "agent_id",
            "agentId",
            "subagent_id",
            "subagentId",
        ],
    );
    (!id.is_empty()).then_some(id)
}

/// Return the tracking ID for a `SubagentStart` / `SubagentStop` hook payload.
pub fn subagent_tracking_id(payload: &Value) -> Option<String> {
    payload.as_object().and_then(subagent_tracking_id_from_map)
}

fn is_internal_observer_tool(name: &str) -> bool {
    matches!(
        name.trim().to_ascii_lowercase().as_str(),
        "submit_reminder_decision"
    )
}

fn is_interactive_user_input_tool(cli: ExternalCli, name: &str) -> bool {
    let lower = name.trim().to_ascii_lowercase();
    match lower.as_str() {
        "askuserquestion"
        | "ask_user_question"
        | "exitplanmode"
        | "exit_plan_mode"
        | "ask_question"
        | "ask_custom_permission" => true,
        // Muse's `request_user_input` can be asynchronous and signals waiting via
        // `Stop { pending_async_questions: true }` + `Notification(question_prompt)`.
        "request_user_input" => cli != ExternalCli::Muse,
        _ => false,
    }
}

fn is_subagent_tool_map(map: &Map<String, Value>) -> bool {
    let explicit_subagent = !text_field(
        map,
        &[
            "subagent_id",
            "subagentId",
            "child_session_id",
            "childSessionId",
            "parent_session_id",
            "parentSessionId",
            "agent_id",
            "agentId",
        ],
    )
    .is_empty();
    let root_conv = text_field(map, &["rootConversationId", "root_conversation_id"]);
    let conv = text_field(map, &["conversationId", "conversation_id"]);
    let agy_subagent = !root_conv.is_empty() && !conv.is_empty() && root_conv != conv;
    explicit_subagent || agy_subagent || is_internal_observer_tool(&tool_name(map))
}

fn bool_true_field(map: &Map<String, Value>, keys: &[&str]) -> bool {
    keys.iter()
        .any(|&key| map.get(key) == Some(&Value::Bool(true)))
}

fn is_post_stop_map(map: &Map<String, Value>) -> bool {
    bool_true_field(map, &["post_stop", "postStop"])
}

fn has_pending_async_questions_map(map: &Map<String, Value>) -> bool {
    bool_true_field(map, &["pending_async_questions", "pendingAsyncQuestions"])
}

/// Returns `true` when a hook payload is stamped `post_stop: true` (Muse's
/// authoritative marker for episode-stale post-turn events such as background
/// reminder tools or late completions after root `Stop`).
pub fn is_post_stop_payload(payload: &Value) -> bool {
    payload.as_object().is_some_and(is_post_stop_map)
}

/// Returns `true` when a `Stop` or `Interrupt` payload indicates unanswered
/// async questions (`pending_async_questions: true`, e.g. Muse `request_user_input`).
pub fn has_pending_async_questions(payload: &Value) -> bool {
    payload
        .as_object()
        .is_some_and(has_pending_async_questions_map)
}

/// Returns `true` when a tool hook payload explicitly identifies a background
/// subagent or an internal post-turn observer tool (e.g. Muse's `goal-reminder`
/// calling `submit_reminder_decision`).
pub fn is_subagent_tool_payload(payload: &Value) -> bool {
    payload.as_object().is_some_and(is_subagent_tool_map)
}

/// Returns `true` when a hook payload belongs to a background/tracked subagent
/// by explicit subagent fields, internal observer tool name, or matching
/// `turn_id` / `session_id` against `active_subagents`.
pub fn is_tracked_subagent_payload(
    cli: ExternalCli,
    payload: &Value,
    active_subagents: &HashSet<String>,
) -> bool {
    if is_subagent_tool_payload(payload) {
        return true;
    }
    if active_subagents.is_empty() {
        return false;
    }
    if hook_turn_id(payload)
        .as_deref()
        .is_some_and(|tid| active_subagents.contains(tid))
    {
        return true;
    }
    super::session::hook_session_id(cli, payload)
        .as_deref()
        .is_some_and(|sid| active_subagents.contains(sid))
}

fn clean_path_str(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.contains('\0') {
        return None;
    }
    Some(trimmed.to_string())
}

fn push_unique_path(out: &mut Vec<String>, p: String) {
    if out.len() < MAX_PATCH_PATHS && !out.contains(&p) {
        out.push(p);
    }
}

fn extract_patch_file_paths(patch: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut prev_minus: Option<Option<String>> = None;
    for line in patch.lines() {
        let col0 = line.trim_end();
        for prefix in [
            "*** Update File:",
            "*** Add File:",
            "*** Delete File:",
            "*** Move to:",
        ] {
            if let Some(rest) = col0.strip_prefix(prefix)
                && let Some(p) = clean_path_str(rest)
            {
                push_unique_path(&mut out, p);
            }
        }
        if let Some(rest) = col0.strip_prefix("--- ") {
            let head = rest.split('\t').next().unwrap_or(rest).trim();
            let candidate = head.strip_prefix("a/").unwrap_or(head).trim();
            let parsed = if candidate != "/dev/null" {
                clean_path_str(candidate)
            } else {
                None
            };
            prev_minus = Some(parsed);
        } else if let Some(prev) = prev_minus.take()
            && let Some(rest) = col0.strip_prefix("+++ ")
        {
            let head = rest.split('\t').next().unwrap_or(rest).trim();
            let candidate = head.strip_prefix("b/").unwrap_or(head).trim();
            if candidate == "/dev/null" {
                if let Some(deleted) = prev {
                    push_unique_path(&mut out, deleted);
                }
            } else {
                if let Some(old) = prev {
                    push_unique_path(&mut out, old);
                }
                if let Some(p) = clean_path_str(candidate) {
                    push_unique_path(&mut out, p);
                }
            }
        } else {
            prev_minus = None;
        }
    }
    out
}

fn paths_from_input_value(val: &Value) -> Vec<String> {
    match val {
        Value::Object(obj) => {
            let mut out = Vec::new();
            for &key in FILE_PATH_KEYS {
                if let Some(s) = obj
                    .get(key)
                    .and_then(Value::as_str)
                    .and_then(clean_path_str)
                {
                    push_unique_path(&mut out, s);
                }
            }
            if let Some(edits) = obj.get("edits").and_then(Value::as_array) {
                for edit in edits {
                    if let Some(edit_obj) = edit.as_object() {
                        for &key in FILE_PATH_KEYS {
                            if let Some(s) = edit_obj
                                .get(key)
                                .and_then(Value::as_str)
                                .and_then(clean_path_str)
                            {
                                push_unique_path(&mut out, s);
                            }
                        }
                    }
                }
            }
            if !out.is_empty() {
                return out;
            }
            for &key in PATCH_CONTENT_KEYS {
                if let Some(s) = obj.get(key).and_then(Value::as_str) {
                    let paths = extract_patch_file_paths(s);
                    if !paths.is_empty() {
                        return paths;
                    }
                }
            }
            Vec::new()
        }
        Value::String(raw) => {
            if let Ok(Value::Object(parsed)) = serde_json::from_str::<Value>(raw) {
                return paths_from_input_value(&Value::Object(parsed));
            }
            extract_patch_file_paths(raw)
        }
        _ => Vec::new(),
    }
}

fn tool_paths(map: &Map<String, Value>) -> Vec<String> {
    if let Some(arr) = map.get("tool_paths").and_then(Value::as_array) {
        let mut out = Vec::new();
        for item in arr {
            if let Some(s) = item.as_str().and_then(clean_path_str) {
                push_unique_path(&mut out, s);
            }
        }
        if !out.is_empty() {
            return out;
        }
    }
    if let Some(p) = map
        .get("tool_path")
        .and_then(Value::as_str)
        .and_then(clean_path_str)
    {
        return vec![p];
    }
    for key in ["tool_input", "toolInput", "input"] {
        if let Some(val) = map.get(key) {
            let paths = paths_from_input_value(val);
            if !paths.is_empty() {
                return paths;
            }
        }
    }
    if let Some(call) = tool_call_record(map) {
        for key in ["args", "arguments", "input"] {
            if let Some(val) = call.get(key) {
                let paths = paths_from_input_value(val);
                if !paths.is_empty() {
                    return paths;
                }
            }
        }
    }
    let mut top_out = Vec::new();
    for &key in FILE_PATH_KEYS {
        if let Some(s) = map
            .get(key)
            .and_then(Value::as_str)
            .and_then(clean_path_str)
        {
            push_unique_path(&mut top_out, s);
        }
    }
    top_out
}

fn validate_transcript_path_str(raw: &str) -> Option<PathBuf> {
    let cleaned = clean_path_str(raw)?;
    let path = PathBuf::from(cleaned);
    if !path.is_absolute() {
        return None;
    }
    if path.components().any(|c| matches!(c, Component::ParentDir)) {
        return None;
    }
    let ext = path.extension().and_then(|e| e.to_str())?;
    if !ext.eq_ignore_ascii_case("jsonl") {
        return None;
    }
    Some(path)
}

/// Extract a validated absolute `.jsonl` `transcript_path` / `transcriptPath`
/// reported by an external CLI hook payload (rejecting `..` and non-JSONL paths).
pub fn hook_transcript_path(payload: &Value) -> Option<PathBuf> {
    let map = payload.as_object()?;
    let raw = text_field(map, &["transcript_path", "transcriptPath"]);
    validate_transcript_path_str(&raw)
}

fn find_json_string_value_start(raw: &str, name: &str, search_from: &mut usize) -> Option<usize> {
    let needle = format!("\"{name}\"");
    let bytes = raw.as_bytes();
    while let Some(rel) = raw[*search_from..].find(&needle) {
        let key_start = *search_from + rel;
        *search_from = key_start + needle.len();
        if key_start > 0 {
            let prev = bytes[key_start - 1];
            if !matches!(prev, b'{' | b',' | b' ' | b'\t' | b'\r' | b'\n') {
                continue;
            }
        }
        let mut i = key_start + needle.len();
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if bytes.get(i) != Some(&b':') {
            continue;
        }
        i += 1;
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if bytes.get(i) == Some(&b'"') {
            return Some(i);
        }
    }
    None
}

fn extract_all_json_string_fields(raw: &str, name: &str, max_bytes: usize) -> Vec<String> {
    let bytes = raw.as_bytes();
    let mut out = Vec::new();
    let mut search_from = 0usize;
    while let Some(str_start) = find_json_string_value_start(raw, name, &mut search_from) {
        let mut i = str_start + 1;
        let limit = (str_start + max_bytes + 2).min(bytes.len());
        let mut escaped = false;
        while i < limit {
            let b = bytes[i];
            if escaped {
                escaped = false;
            } else if b == b'\\' {
                escaped = true;
            } else if b == b'"' {
                if let Ok(decoded) = serde_json::from_str::<String>(&raw[str_start..=i])
                    && !decoded.trim().is_empty()
                {
                    out.push(decoded);
                    if out.len() >= MAX_PATCH_PATHS {
                        return out;
                    }
                }
                break;
            }
            i += 1;
        }
    }
    out
}

fn extract_json_string_field(raw: &str, name: &str, max_bytes: usize) -> Option<String> {
    extract_all_json_string_fields(raw, name, max_bytes)
        .into_iter()
        .next()
}

/// Extract a bounded JSON string prefix even when the closing quote was cut off
/// by `head`/`tail` truncation (e.g. >32 KiB `apply_patch` payloads). When the
/// closing quote is not reached, drops the incomplete trailing line so partial
/// filenames at the cut boundary are never emitted.
fn extract_json_string_prefix(raw: &str, name: &str, max_bytes: usize) -> Option<String> {
    let mut search_from = 0usize;
    while let Some(str_start) = find_json_string_value_start(raw, name, &mut search_from) {
        let content_start = str_start + 1;
        let mut end = (content_start + max_bytes).min(raw.len());
        while end > content_start && !raw.is_char_boundary(end) {
            end -= 1;
        }
        let slice = &raw[content_start..end];
        let mut out = String::with_capacity(slice.len().min(max_bytes));
        let mut chars = slice.chars();
        let mut closed = false;
        while let Some(ch) = chars.next() {
            match ch {
                '"' => {
                    closed = true;
                    break;
                }
                '\n' | '\r' => break,
                '\\' => match chars.next() {
                    Some('n') => out.push('\n'),
                    Some('r') => out.push('\r'),
                    Some('t') => out.push('\t'),
                    Some('\\') => out.push('\\'),
                    Some('"') => out.push('"'),
                    Some('/') => out.push('/'),
                    Some(other) => out.push(other),
                    None => break,
                },
                other => out.push(other),
            }
        }
        if !closed {
            if let Some(last_nl) = out.rfind('\n') {
                out.truncate(last_nl);
            } else {
                out.clear();
            }
        }
        if !out.trim().is_empty() {
            return Some(out);
        }
    }
    None
}

fn extract_str_field(raw: &str, name: &str) -> Option<String> {
    extract_json_string_field(raw, name, 200)
}

fn extract_any_field(raw: &str, names: &[&str]) -> Option<String> {
    names.iter().find_map(|n| extract_str_field(raw, n))
}

fn extract_any_path_field(raw: &str, names: &[&str]) -> Option<String> {
    names
        .iter()
        .find_map(|n| extract_json_string_field(raw, n, 1024).and_then(|s| clean_path_str(&s)))
}

fn extract_response(raw: &str) -> Option<Value> {
    let exit_re = Regex::new(r#""(?:exit_code|exitCode)"\s*:\s*(-?\d+)"#).ok()?;
    let err_re = Regex::new(r#""(?:is_error|isError)"\s*:\s*true"#).ok()?;
    let code = exit_re
        .captures(raw)
        .and_then(|c| c.get(1))
        .and_then(|m| m.as_str().parse::<i64>().ok());
    let is_error = err_re.is_match(raw);
    if code.is_none() && !is_error {
        return None;
    }
    let mut obj = Map::new();
    if let Some(c) = code {
        obj.insert("exit_code".into(), json!(c));
    }
    if is_error {
        obj.insert("is_error".into(), Value::Bool(true));
    }
    Some(Value::Object(obj))
}

fn normalized_from_map(map: &Map<String, Value>) -> Option<Value> {
    let event = event_name(map)?;
    let mut out = Map::new();
    out.insert("hook_event_name".into(), Value::String(event.to_string()));
    let name = tool_name(map);
    if !name.is_empty() {
        out.insert("tool_name".into(), Value::String(name));
    }
    let id = {
        let direct = text_field(map, &["tool_use_id", "toolUseId"]);
        if direct.is_empty() {
            step_target(map)
        } else {
            direct
        }
    };
    if !id.is_empty() {
        out.insert("tool_use_id".into(), Value::String(id));
    }
    let typ = text_field(map, &["type", "notification_type", "notificationType"]);
    if !typ.is_empty() {
        out.insert("type".into(), Value::String(typ));
    }
    let message = text_field(map, &["message", "reason"]);
    if !message.is_empty() {
        out.insert("message".into(), Value::String(message));
    }
    if let Some(resp) = map
        .get("tool_response")
        .or_else(|| map.get("toolResponse"))
        .or_else(|| map.get("result"))
    {
        out.insert("tool_response".into(), resp.clone());
    }
    if let Some(err) = map.get("error").filter(|v| v.is_string() || v.is_object()) {
        out.insert("error".into(), err.clone());
    }
    let term_reason = text_field(map, &["terminationReason", "termination_reason"]);
    if !term_reason.is_empty() {
        out.insert("terminationReason".into(), Value::String(term_reason));
    }
    if is_post_stop_map(map) {
        out.insert("post_stop".into(), Value::Bool(true));
    }
    if has_pending_async_questions_map(map) {
        out.insert("pending_async_questions".into(), Value::Bool(true));
    }
    if let Some(inv_num) = map
        .get("invocationNum")
        .or_else(|| map.get("invocation_num"))
        .and_then(Value::as_i64)
    {
        out.insert("invocationNum".into(), json!(inv_num));
    }
    for key in ["session_id", "sessionId", "conversationId"] {
        let v = text_field(map, &[key]);
        if !v.is_empty() {
            out.insert(key.into(), Value::String(v));
        }
    }
    let root_conv = text_field(map, &["rootConversationId", "root_conversation_id"]);
    if !root_conv.is_empty() {
        out.insert("rootConversationId".into(), Value::String(root_conv));
    }
    for (canonical, aliases) in [
        ("turn_id", &["turn_id", "turnId"][..]),
        ("subagent_id", &["subagent_id", "subagentId"][..]),
        (
            "child_session_id",
            &["child_session_id", "childSessionId"][..],
        ),
        (
            "parent_session_id",
            &["parent_session_id", "parentSessionId"][..],
        ),
        ("agent_id", &["agent_id", "agentId"][..]),
    ] {
        let v = text_field(map, aliases);
        if !v.is_empty() {
            out.insert(canonical.into(), Value::String(v));
        }
    }
    if event == "SubagentStart" {
        let raw_type = text_field(
            map,
            &[
                "agent_type",
                "agentType",
                "subagent_type",
                "subagentType",
                "subagent_name",
                "subagentName",
            ],
        );
        if !raw_type.is_empty() {
            out.insert(
                "agent_type".into(),
                Value::String(selt_shared::truncate_utf8(&raw_type, 80)),
            );
        }
        let raw_desc = text_field(map, &["description", "task", "prompt"]);
        let desc_collapsed: String = raw_desc.split_whitespace().collect::<Vec<_>>().join(" ");
        if !desc_collapsed.is_empty() {
            out.insert(
                "description".into(),
                Value::String(selt_shared::truncate_utf8(&desc_collapsed, 200)),
            );
        }
        let raw_agent_tp = text_field(map, &["agent_transcript_path", "agentTranscriptPath"]);
        if let Some(tp) = validate_transcript_path_str(&raw_agent_tp) {
            out.insert(
                "agent_transcript_path".into(),
                Value::String(tp.to_string_lossy().into_owned()),
            );
        }
    }
    let paths = tool_paths(map);
    if let Some(first) = paths.first() {
        out.insert("tool_path".into(), Value::String(first.clone()));
    }
    if paths.len() > 1 {
        out.insert(
            "tool_paths".into(),
            Value::Array(paths.into_iter().map(Value::String).collect()),
        );
    }
    let transcript = text_field(map, &["transcript_path", "transcriptPath"]);
    if let Some(tp) = validate_transcript_path_str(&transcript) {
        out.insert(
            "transcript_path".into(),
            Value::String(tp.to_string_lossy().into_owned()),
        );
    }
    let cwd_raw = text_field(map, &["cwd"]);
    if let Some(cwd_path) = validate_abs_dir_str(&cwd_raw) {
        out.insert(
            "cwd".into(),
            Value::String(cwd_path.to_string_lossy().into_owned()),
        );
    }
    Some(Value::Object(out))
}

/// Parse a full JSON payload or bounded `head` + `tail` slices into a normalized
/// hook object.
pub fn parse_hook_payload(
    payload: Option<&str>,
    head: Option<&str>,
    tail: Option<&str>,
) -> Option<Value> {
    if let Some(raw) = payload
        && let Ok(Value::Object(map)) = serde_json::from_str::<Value>(raw)
    {
        return normalized_from_map(&map);
    }

    let head = head.unwrap_or("");
    let tail = tail.unwrap_or("");
    let both = format!("{head}\n{tail}");
    let raw_event = extract_any_field(
        &both,
        &[
            "hook_event_name",
            "hookEventName",
            "event_name",
            "eventName",
        ],
    )?;
    let event = normalize_event_name(&raw_event)?;
    let mut out = Map::new();
    out.insert("hook_event_name".into(), Value::String(event.to_string()));
    if let Some(name) = extract_any_field(&both, &["tool_name", "toolName", "name"]) {
        out.insert("tool_name".into(), Value::String(name));
    }
    if let Some(id) = extract_any_field(&both, &["tool_use_id", "toolUseId"]) {
        out.insert("tool_use_id".into(), Value::String(id));
    } else if let Some(step) = Regex::new(r#""(?:stepIdx|step_idx)"\s*:\s*(\d+)"#)
        .ok()
        .and_then(|re| re.captures(&both))
        .and_then(|c| c.get(1))
    {
        out.insert("stepIdx".into(), json!(step.as_str().parse::<i64>().ok()?));
    }
    if let Some(typ) = extract_any_field(&both, &["type", "notification_type", "notificationType"])
    {
        out.insert("type".into(), Value::String(typ));
    }
    if let Some(message) = extract_any_field(&both, &["message", "reason"]) {
        out.insert("message".into(), Value::String(message));
    }
    if let Some(resp) = extract_response(head).or_else(|| extract_response(tail)) {
        out.insert("tool_response".into(), resp);
    }
    if let Some(err) = extract_str_field(&both, "error") {
        out.insert("error".into(), Value::String(err));
    }
    if let Some(reason) = extract_any_field(&both, &["terminationReason", "termination_reason"]) {
        out.insert("terminationReason".into(), Value::String(reason));
    }
    if Regex::new(r#""(?:post_stop|postStop)"\s*:\s*true"#)
        .ok()
        .is_some_and(|re| re.is_match(&both))
    {
        out.insert("post_stop".into(), Value::Bool(true));
    }
    if Regex::new(r#""(?:pending_async_questions|pendingAsyncQuestions)"\s*:\s*true"#)
        .ok()
        .is_some_and(|re| re.is_match(&both))
    {
        out.insert("pending_async_questions".into(), Value::Bool(true));
    }
    if let Some(inv_num) = Regex::new(r#""(?:invocationNum|invocation_num)"\s*:\s*(\d+)"#)
        .ok()
        .and_then(|re| re.captures(&both))
        .and_then(|c| c.get(1))
        .and_then(|m| m.as_str().parse::<i64>().ok())
    {
        out.insert("invocationNum".into(), json!(inv_num));
    }
    for key in ["session_id", "sessionId", "conversationId"] {
        if let Some(val) = extract_str_field(&both, key) {
            out.insert(key.into(), Value::String(val));
        }
    }
    if let Some(root_conv) =
        extract_any_field(&both, &["rootConversationId", "root_conversation_id"])
    {
        out.insert("rootConversationId".into(), Value::String(root_conv));
    }
    for (canonical, aliases) in [
        ("turn_id", &["turn_id", "turnId"][..]),
        ("subagent_id", &["subagent_id", "subagentId"][..]),
        (
            "child_session_id",
            &["child_session_id", "childSessionId"][..],
        ),
        (
            "parent_session_id",
            &["parent_session_id", "parentSessionId"][..],
        ),
        ("agent_id", &["agent_id", "agentId"][..]),
    ] {
        if let Some(val) = extract_any_field(&both, aliases) {
            out.insert(canonical.into(), Value::String(val));
        }
    }
    if event == "SubagentStart" {
        if let Some(raw_type) = extract_any_field(
            &both,
            &[
                "agent_type",
                "agentType",
                "subagent_type",
                "subagentType",
                "subagent_name",
                "subagentName",
            ],
        ) {
            out.insert(
                "agent_type".into(),
                Value::String(selt_shared::truncate_utf8(&raw_type, 80)),
            );
        }
        if let Some(raw_desc) = extract_any_field(&both, &["description", "task", "prompt"]) {
            let desc_collapsed: String = raw_desc.split_whitespace().collect::<Vec<_>>().join(" ");
            if !desc_collapsed.is_empty() {
                out.insert(
                    "description".into(),
                    Value::String(selt_shared::truncate_utf8(&desc_collapsed, 200)),
                );
            }
        }
        if let Some(tp_raw) =
            extract_any_path_field(&both, &["agent_transcript_path", "agentTranscriptPath"])
            && let Some(tp) = validate_transcript_path_str(&tp_raw)
        {
            out.insert(
                "agent_transcript_path".into(),
                Value::String(tp.to_string_lossy().into_owned()),
            );
        }
    }
    let mut trunc_paths = Vec::new();
    for &key in FILE_PATH_KEYS {
        for raw_p in extract_all_json_string_fields(&both, key, 1024) {
            if let Some(p) = clean_path_str(&raw_p) {
                push_unique_path(&mut trunc_paths, p);
            }
        }
    }
    if trunc_paths.is_empty() {
        for k in PATCH_CONTENT_KEYS
            .iter()
            .chain(["tool_input", "toolInput"].iter())
        {
            if let Some(prefix) = extract_json_string_prefix(head, k, head.len()) {
                for p in extract_patch_file_paths(&prefix) {
                    push_unique_path(&mut trunc_paths, p);
                }
            }
        }
        if !tail.is_empty() {
            let unescaped_tail = tail
                .replace("\\r\\n", "\n")
                .replace("\\n", "\n")
                .replace("\\t", "\t");
            // Drop potentially partial first line at the tail cut boundary.
            let tail_body = unescaped_tail
                .split_once('\n')
                .map(|(_, rest)| rest)
                .unwrap_or(&unescaped_tail);
            for p in extract_patch_file_paths(tail_body) {
                push_unique_path(&mut trunc_paths, p);
            }
        }
    }
    if let Some(first) = trunc_paths.first() {
        out.insert("tool_path".into(), Value::String(first.clone()));
    }
    if trunc_paths.len() > 1 {
        out.insert(
            "tool_paths".into(),
            Value::Array(trunc_paths.into_iter().map(Value::String).collect()),
        );
    }
    if let Some(tp_raw) = extract_any_path_field(&both, &["transcript_path", "transcriptPath"])
        && let Some(tp) = validate_transcript_path_str(&tp_raw)
    {
        out.insert(
            "transcript_path".into(),
            Value::String(tp.to_string_lossy().into_owned()),
        );
    }
    if let Some(cwd_raw) = extract_any_path_field(&both, &["cwd"])
        && let Some(cwd_path) = validate_abs_dir_str(&cwd_raw)
    {
        out.insert(
            "cwd".into(),
            Value::String(cwd_path.to_string_lossy().into_owned()),
        );
    }
    Some(Value::Object(out))
}

fn tool_failed(resp: Option<&Value>) -> bool {
    let Some(map) = resp.and_then(Value::as_object) else {
        return false;
    };
    if map.get("is_error") == Some(&Value::Bool(true))
        || map.get("isError") == Some(&Value::Bool(true))
    {
        return true;
    }
    map.get("exit_code")
        .or_else(|| map.get("exitCode"))
        .and_then(Value::as_i64)
        .is_some_and(|code| code != 0)
}

fn tool_errored(map: &Map<String, Value>, force: bool) -> bool {
    if force {
        return true;
    }
    if tool_failed(
        map.get("tool_response")
            .or_else(|| map.get("toolResponse"))
            .or_else(|| map.get("result")),
    ) {
        return true;
    }
    match map.get("error") {
        Some(Value::String(s)) => !s.trim().is_empty(),
        Some(Value::Object(_)) => true,
        _ => false,
    }
}

/// Map an external CLI file-mutating tool name to Selt's canonical sidecar tool
/// name (`edit_file`, `write_file`, `delete_file`, or `rename_file`).
pub fn canonical_external_mutating_tool_name(raw: &str) -> Option<&'static str> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "write" | "write_file" | "write_to_file" | "create_file" => Some("write_file"),
        "delete_file" | "remove_file" => Some("delete_file"),
        "rename_file" | "move_file" => Some("rename_file"),
        "edit"
        | "multiedit"
        | "notebookedit"
        | "edit_file"
        | "apply_patch"
        | "patch"
        | "str_replace"
        | "str_replace_editor"
        | "replace_file_content"
        | "multi_replace_file_content" => Some("edit_file"),
        _ => None,
    }
}

/// Returns `true` when an external CLI tool name represents a shell command tool.
pub fn is_external_shell_tool_name(raw: &str) -> bool {
    matches!(
        raw.trim().to_ascii_lowercase().as_str(),
        "bash"
            | "shell"
            | "shell_command"
            | "local_shell_call"
            | "run_command"
            | "run_shell_command"
            | "execute_command"
            | "exec_command"
            | "terminal"
    )
}

/// Returns `true` when an external CLI hook reports a successful file-mutating
/// tool call (inspecting `tool_name` before `tool_target` replaces it with `tool_use_id`).
pub fn is_external_file_mutating_tool_success(payload: &Value) -> bool {
    let Some(map) = payload.as_object() else {
        return false;
    };
    if is_post_stop_map(map)
        || is_subagent_tool_map(map)
        || event_name(map) != Some("PostToolUse")
        || tool_errored(map, false)
    {
        return false;
    }
    canonical_external_mutating_tool_name(&tool_name(map)).is_some()
}

fn tool_end_facts(cli: ExternalCli, map: &Map<String, Value>, force_error: bool) -> Vec<HookFact> {
    let mut facts = vec![
        HookFact::ExternalTurn,
        HookFact::ExternalPermissionClear {
            request_id: permission_id(cli, map),
        },
    ];
    let target = tool_target(map);
    if !target.is_empty() {
        let name = tool_name(map);
        let opt_name = (!name.is_empty()).then_some(name);
        let is_error = tool_errored(map, force_error);
        let is_mutating = opt_name
            .as_deref()
            .and_then(canonical_external_mutating_tool_name)
            .is_some();
        let paths = tool_paths(map);
        if !is_error && is_mutating && paths.len() > 1 {
            for p in paths {
                facts.push(HookFact::ExternalToolEnd {
                    target: target.clone(),
                    tool_name: opt_name.clone(),
                    path: Some(p),
                    is_error: false,
                });
            }
        } else {
            facts.push(HookFact::ExternalToolEnd {
                target,
                tool_name: opt_name,
                path: paths.into_iter().next(),
                is_error,
            });
        }
    }
    facts
}

/// Returns `true` when an external CLI hook payload represents a turn start
/// (`UserPromptSubmit` for Claude/Codex/Muse/Grok, or `PreInvocation` with
/// `invocationNum == 0` / omitted for Gemini/`agy`).
pub fn is_turn_start_hook(cli: ExternalCli, payload: &Value) -> bool {
    let Some(map) = payload.as_object() else {
        return false;
    };
    if is_subagent_tool_map(map) {
        return false;
    }
    match event_name(map) {
        Some("UserPromptSubmit") => true,
        Some("PreInvocation") => {
            cli == ExternalCli::Gemini
                && map
                    .get("invocationNum")
                    .or_else(|| map.get("invocation_num"))
                    .and_then(Value::as_i64)
                    .is_none_or(|n| n == 0)
        }
        _ => false,
    }
}

fn notification_reason(map: &Map<String, Value>) -> Option<String> {
    let msg = text_field(map, &["message", "reason"]);
    (!msg.is_empty()).then_some(msg)
}

fn notification_facts(cli: ExternalCli, map: &Map<String, Value>) -> Vec<HookFact> {
    if is_subagent_tool_map(map) {
        return Vec::new();
    }
    let raw_type = text_field(map, &["type", "notification_type", "notificationType"]);
    let norm_type: String = raw_type
        .chars()
        .filter(|&c| c != '_' && c != '-' && !c.is_whitespace())
        .flat_map(char::to_lowercase)
        .collect();
    let reason = notification_reason(map);
    match norm_type.as_str() {
        "idleprompt" | "idle" => Vec::new(),
        "permissionprompt" | "approvalrequired" | "permissionrequired" | "permission"
        | "questionprompt" | "elicitationdialog" | "elicitation" | "userinput"
        | "inputrequired" => vec![
            HookFact::ExternalTurn,
            HookFact::ExternalPermission {
                request_id: permission_id(cli, map),
                reason,
            },
        ],
        "" => match cli {
            ExternalCli::Muse => vec![
                HookFact::ExternalTurn,
                HookFact::ExternalPermission {
                    request_id: permission_id(cli, map),
                    reason,
                },
            ],
            ExternalCli::Grok => {
                let needs_focus = reason.as_deref().is_some_and(|m| {
                    let lower = m.to_ascii_lowercase();
                    lower.contains("permission")
                        || lower.contains("approv")
                        || lower.contains("confirm")
                        || lower.contains("allow")
                        || lower.contains("input")
                        || lower.contains("question")
                });
                if needs_focus {
                    vec![
                        HookFact::ExternalTurn,
                        HookFact::ExternalPermission {
                            request_id: permission_id(cli, map),
                            reason,
                        },
                    ]
                } else {
                    Vec::new()
                }
            }
            _ => Vec::new(),
        },
        _ => Vec::new(),
    }
}

fn pending_question_fact(cli: ExternalCli) -> HookFact {
    HookFact::ExternalPermission {
        request_id: format!("{}:question", cli.id()),
        reason: Some("Waiting for your input".to_string()),
    }
}

fn stop_fact(cli: ExternalCli, map: &Map<String, Value>) -> HookFact {
    let raw_reason = text_field(map, &["terminationReason", "termination_reason"]);
    let norm_reason: String = raw_reason
        .chars()
        .filter(|&c| c != '_' && c != '-' && !c.is_whitespace())
        .flat_map(char::to_lowercase)
        .collect();
    match norm_reason.as_str() {
        "usercanceled" | "usercancelled" | "canceled" | "cancelled" | "interrupted" | "abort"
        | "aborted" => {
            return if has_pending_async_questions_map(map) {
                pending_question_fact(cli)
            } else {
                HookFact::ExternalInterrupt
            };
        }
        "error" | "failed" | "failure" => return HookFact::ExternalStopFailure,
        _ => {}
    }
    let has_error = match map.get("error") {
        Some(Value::String(s)) => !s.trim().is_empty(),
        Some(Value::Object(_)) => true,
        _ => false,
    };
    if has_error {
        HookFact::ExternalStopFailure
    } else if has_pending_async_questions_map(map) {
        pending_question_fact(cli)
    } else {
        HookFact::ExternalStop
    }
}

/// Derive canonical observational `HookFact`s from one external CLI hook payload.
pub fn hook_facts(cli: ExternalCli, payload: &Value) -> Vec<HookFact> {
    let Some(map) = payload.as_object() else {
        return Vec::new();
    };
    match event_name(map) {
        Some("UserPromptSubmit") => {
            if is_subagent_tool_map(map) {
                Vec::new()
            } else {
                vec![HookFact::ExternalTurn]
            }
        }
        Some("SessionStart") => {
            if is_subagent_tool_map(map) {
                Vec::new()
            } else {
                vec![HookFact::ExternalReady]
            }
        }
        Some("PostInvocation") | None => Vec::new(),
        Some("SubagentStart") => {
            let raw_type = text_field(
                map,
                &[
                    "agent_type",
                    "agentType",
                    "subagent_type",
                    "subagentType",
                    "subagent_name",
                    "subagentName",
                ],
            );
            let agent_type =
                (!raw_type.is_empty()).then(|| selt_shared::truncate_utf8(&raw_type, 80));
            let raw_desc = text_field(map, &["description", "task", "prompt"]);
            let desc_collapsed: String = raw_desc.split_whitespace().collect::<Vec<_>>().join(" ");
            let description = (!desc_collapsed.is_empty())
                .then(|| selt_shared::truncate_utf8(&desc_collapsed, 200));
            let raw_tp = text_field(map, &["agent_transcript_path", "agentTranscriptPath"]);
            let transcript_path = validate_transcript_path_str(&raw_tp);
            vec![HookFact::ExternalSubagentStart {
                id: subagent_tracking_id_from_map(map),
                agent_type,
                description,
                transcript_path,
            }]
        }
        Some("SubagentStop") => vec![HookFact::ExternalSubagentStop {
            id: subagent_tracking_id_from_map(map),
        }],
        Some("PreInvocation") => {
            if cli == ExternalCli::Gemini && !is_subagent_tool_map(map) {
                vec![HookFact::ExternalTurn]
            } else {
                Vec::new()
            }
        }
        Some("PreToolUse") => {
            if is_post_stop_map(map) || is_subagent_tool_map(map) {
                return Vec::new();
            }
            let target = tool_target(map);
            let mut facts = vec![HookFact::ExternalTurn];
            if !target.is_empty() {
                facts.push(HookFact::ExternalTool { target });
            }
            if is_interactive_user_input_tool(cli, &tool_name(map)) {
                facts.push(HookFact::ExternalPermission {
                    request_id: permission_id(cli, map),
                    reason: Some("Waiting for your input".to_string()),
                });
            }
            facts
        }
        Some("ToolUseStart") => {
            if is_post_stop_map(map) || is_subagent_tool_map(map) {
                return Vec::new();
            }
            let mut facts = vec![
                HookFact::ExternalTurn,
                HookFact::ExternalPermissionClear {
                    request_id: permission_id(cli, map),
                },
            ];
            let target = tool_target(map);
            if !target.is_empty() {
                facts.push(HookFact::ExternalTool { target });
            }
            facts
        }
        Some("PermissionRequest") => {
            if is_post_stop_map(map) || is_subagent_tool_map(map) {
                return Vec::new();
            }
            vec![
                HookFact::ExternalTurn,
                HookFact::ExternalPermission {
                    request_id: permission_id(cli, map),
                    reason: notification_reason(map),
                },
            ]
        }
        Some("PermissionDenied") => {
            if is_post_stop_map(map) || is_subagent_tool_map(map) {
                return Vec::new();
            }
            vec![HookFact::ExternalPermissionClear {
                request_id: permission_id(cli, map),
            }]
        }
        Some("Elicitation") => {
            if is_post_stop_map(map) || is_subagent_tool_map(map) {
                return Vec::new();
            }
            vec![
                HookFact::ExternalTurn,
                HookFact::ExternalPermission {
                    request_id: format!("{}:elicitation", cli.id()),
                    reason: notification_reason(map)
                        .or_else(|| Some("Waiting for your input".to_string())),
                },
            ]
        }
        Some("ElicitationResult") => {
            if is_post_stop_map(map) || is_subagent_tool_map(map) {
                return Vec::new();
            }
            vec![HookFact::ExternalPermissionClear {
                request_id: format!("{}:elicitation", cli.id()),
            }]
        }
        Some("Notification") => notification_facts(cli, map),
        Some("PostToolUse") => {
            if is_post_stop_map(map) || is_subagent_tool_map(map) {
                Vec::new()
            } else {
                tool_end_facts(cli, map, false)
            }
        }
        Some("PostToolUseFailure") => {
            if is_post_stop_map(map) || is_subagent_tool_map(map) {
                Vec::new()
            } else {
                tool_end_facts(cli, map, true)
            }
        }
        Some("Stop") => {
            if is_post_stop_map(map) || is_subagent_tool_map(map) {
                Vec::new()
            } else {
                vec![stop_fact(cli, map)]
            }
        }
        Some("StopFailure") => {
            if is_post_stop_map(map) || is_subagent_tool_map(map) {
                Vec::new()
            } else {
                vec![HookFact::ExternalStopFailure]
            }
        }
        Some("Interrupt") => {
            if is_post_stop_map(map) || is_subagent_tool_map(map) {
                Vec::new()
            } else if has_pending_async_questions_map(map) {
                vec![pending_question_fact(cli)]
            } else {
                vec![HookFact::ExternalInterrupt]
            }
        }
        Some("SessionEnd") => {
            if is_subagent_tool_map(map) {
                Vec::new()
            } else {
                vec![HookFact::ExternalSessionEnd]
            }
        }
        Some(_) => Vec::new(),
    }
}

/// Map `HookFact`s to `SidecarEvent`s consumed by `ActivityReducer`.
pub fn hook_facts_to_sidecar_events(
    terminal_id: &str,
    generation: u64,
    facts: &[HookFact],
) -> Vec<SidecarEvent> {
    let mut events = Vec::with_capacity(facts.len());
    for fact in facts {
        let kind = match fact {
            HookFact::ExternalReady => SidecarEventKind::SessionReady { session_id: None },
            HookFact::ExternalTurn => SidecarEventKind::AgentStart { run_id: None },
            HookFact::ExternalTool { target } => SidecarEventKind::ToolStart {
                name: target.clone(),
                path: None,
            },
            HookFact::ExternalToolEnd {
                target,
                tool_name,
                path,
                is_error,
            } => {
                let canonical = tool_name
                    .as_deref()
                    .and_then(canonical_external_mutating_tool_name)
                    .map(str::to_string)
                    .or_else(|| {
                        tool_name
                            .as_deref()
                            .filter(|n| is_external_shell_tool_name(n))
                            .map(|_| "bash".to_string())
                    })
                    .unwrap_or_else(|| target.clone());
                SidecarEventKind::ToolEnd {
                    name: canonical,
                    ok: !*is_error,
                    path: path.clone(),
                }
            }
            HookFact::ExternalPermission { request_id, reason } => {
                SidecarEventKind::InterventionRequested {
                    request_id: request_id.clone(),
                    reason: reason
                        .clone()
                        .filter(|s| !s.trim().is_empty())
                        .unwrap_or_else(|| format!("Approval requested ({request_id})")),
                }
            }
            HookFact::ExternalPermissionClear { request_id } => {
                SidecarEventKind::InterventionResolved {
                    request_id: request_id.clone(),
                }
            }
            HookFact::ExternalStop => SidecarEventKind::AgentSettled {
                outcome: Some("success".to_string()),
                critical_class: None,
            },
            HookFact::ExternalStopFailure => SidecarEventKind::AgentSettled {
                outcome: Some("failure".to_string()),
                critical_class: None,
            },
            HookFact::ExternalInterrupt => SidecarEventKind::AgentSettled {
                outcome: Some("interrupted".to_string()),
                critical_class: None,
            },
            HookFact::ExternalSessionEnd
            | HookFact::ExternalSubagentStart { .. }
            | HookFact::ExternalSubagentStop { .. } => continue,
        };
        events.push(SidecarEvent {
            terminal_id: terminal_id.to_string(),
            generation,
            kind,
        });
    }
    events
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_all_cli_hook_events_and_truncated_head_tail() {
        let claude_pre = parse_hook_payload(
            Some(r#"{"hook_event_name":"PreToolUse","tool_name":"Bash","tool_use_id":"u1"}"#),
            None,
            None,
        )
        .unwrap();
        assert_eq!(
            hook_facts(ExternalCli::Claude, &claude_pre),
            vec![
                HookFact::ExternalTurn,
                HookFact::ExternalTool {
                    target: "u1".into()
                }
            ]
        );

        let claude_perm = parse_hook_payload(
            Some(r#"{"hookEventName":"permission_request","toolName":"Write"}"#),
            None,
            None,
        )
        .unwrap();
        assert_eq!(
            hook_facts(ExternalCli::Claude, &claude_perm),
            vec![
                HookFact::ExternalTurn,
                HookFact::ExternalPermission {
                    request_id: "claude:Write".into(),
                    reason: None,
                }
            ]
        );

        let truncated = parse_hook_payload(
            None,
            Some(
                r#"{"hook_event_name":"PostToolUse","tool_name":"Bash","tool_use_id":"u9","big":"#,
            ),
            Some(r#""exit_code":2}"#),
        )
        .unwrap();
        assert_eq!(
            hook_facts(ExternalCli::Codex, &truncated),
            vec![
                HookFact::ExternalTurn,
                HookFact::ExternalPermissionClear {
                    request_id: "codex:Bash".into()
                },
                HookFact::ExternalToolEnd {
                    target: "u9".into(),
                    tool_name: Some("Bash".into()),
                    path: None,
                    is_error: true,
                }
            ]
        );

        let muse_notif =
            parse_hook_payload(Some(r#"{"hook_event_name":"Notification"}"#), None, None).unwrap();
        assert_eq!(
            hook_facts(ExternalCli::Muse, &muse_notif),
            vec![
                HookFact::ExternalTurn,
                HookFact::ExternalPermission {
                    request_id: "muse:permission".into(),
                    reason: None,
                }
            ]
        );
        assert!(hook_facts(ExternalCli::Claude, &muse_notif).is_empty());

        let gem_pre =
            parse_hook_payload(Some(r#"{"hook_event_name":"PreInvocation"}"#), None, None).unwrap();
        assert_eq!(
            hook_facts(ExternalCli::Gemini, &gem_pre),
            vec![HookFact::ExternalTurn]
        );
        assert!(hook_facts(ExternalCli::Grok, &gem_pre).is_empty());
    }

    #[test]
    fn detects_successful_external_file_mutating_tools_by_tool_name() {
        let edit_ok = parse_hook_payload(
            Some(r#"{"hook_event_name":"PostToolUse","tool_name":"Edit","tool_use_id":"u1"}"#),
            None,
            None,
        )
        .unwrap();
        assert!(is_external_file_mutating_tool_success(&edit_ok));

        let edit_err = parse_hook_payload(
            Some(
                r#"{"hook_event_name":"PostToolUse","tool_name":"write_file","tool_use_id":"u2","tool_response":{"is_error":true}}"#,
            ),
            None,
            None,
        )
        .unwrap();
        assert!(!is_external_file_mutating_tool_success(&edit_err));

        let read_ok = parse_hook_payload(
            Some(r#"{"hook_event_name":"PostToolUse","tool_name":"Read","tool_use_id":"u3"}"#),
            None,
            None,
        )
        .unwrap();
        assert!(!is_external_file_mutating_tool_success(&read_ok));

        let pre_edit = parse_hook_payload(
            Some(r#"{"hook_event_name":"PreToolUse","tool_name":"Edit","tool_use_id":"u4"}"#),
            None,
            None,
        )
        .unwrap();
        assert!(!is_external_file_mutating_tool_success(&pre_edit));
    }

    #[test]
    fn splits_lifecycle_hooks_and_enables_all_five_external_clis() {
        for cli in ExternalCli::ALL {
            assert!(
                cli.supports_idle_pty_injection(),
                "{cli:?} should support bidirectional inbox delivery"
            );
        }

        let prompt_submit = parse_hook_payload(
            Some(r#"{"hook_event_name":"UserPromptSubmit"}"#),
            None,
            None,
        )
        .unwrap();
        assert!(is_turn_start_hook(ExternalCli::Claude, &prompt_submit));
        let pre_inv = parse_hook_payload(
            Some(r#"{"hookEventName":"PreInvocation","invocationNum":0}"#),
            None,
            None,
        )
        .unwrap();
        assert!(is_turn_start_hook(ExternalCli::Gemini, &pre_inv));
        assert!(!is_turn_start_hook(ExternalCli::Claude, &pre_inv));
        let mid_turn_inv = parse_hook_payload(
            Some(r#"{"hookEventName":"PreInvocation","invocationNum":1}"#),
            None,
            None,
        )
        .unwrap();
        assert!(!is_turn_start_hook(ExternalCli::Gemini, &mid_turn_inv));
        assert_eq!(
            hook_facts(ExternalCli::Claude, &prompt_submit),
            vec![HookFact::ExternalTurn]
        );
        assert_eq!(
            hook_facts_to_sidecar_events("term-1", 1, &[HookFact::ExternalTurn])[0].kind,
            SidecarEventKind::AgentStart { run_id: None }
        );

        let session_start =
            parse_hook_payload(Some(r#"{"hook_event_name":"SessionStart"}"#), None, None).unwrap();
        assert!(!is_turn_start_hook(ExternalCli::Claude, &session_start));
        assert_eq!(
            hook_facts(ExternalCli::Claude, &session_start),
            vec![HookFact::ExternalReady]
        );
        assert_eq!(
            hook_facts_to_sidecar_events("term-1", 1, &[HookFact::ExternalReady])[0].kind,
            SidecarEventKind::SessionReady { session_id: None }
        );

        let stop_ok =
            parse_hook_payload(Some(r#"{"hook_event_name":"Stop"}"#), None, None).unwrap();
        assert_eq!(
            hook_facts(ExternalCli::Claude, &stop_ok),
            vec![HookFact::ExternalStop]
        );
        assert_eq!(
            hook_facts_to_sidecar_events("term-1", 1, &[HookFact::ExternalStop])[0].kind,
            SidecarEventKind::AgentSettled {
                outcome: Some("success".to_string()),
                critical_class: None,
            }
        );

        let stop_fail =
            parse_hook_payload(Some(r#"{"hook_event_name":"StopFailure"}"#), None, None).unwrap();
        assert_eq!(
            hook_facts(ExternalCli::Claude, &stop_fail),
            vec![HookFact::ExternalStopFailure]
        );
        assert_eq!(
            hook_facts_to_sidecar_events("term-1", 1, &[HookFact::ExternalStopFailure])[0].kind,
            SidecarEventKind::AgentSettled {
                outcome: Some("failure".to_string()),
                critical_class: None,
            }
        );

        let raw_snake_pre =
            serde_json::json!({"hook_event_name": "PreInvocation", "invocation_num": 1});
        assert!(!is_turn_start_hook(ExternalCli::Gemini, &raw_snake_pre));

        let session_end =
            parse_hook_payload(Some(r#"{"hook_event_name":"SessionEnd"}"#), None, None).unwrap();
        assert_eq!(
            hook_facts(ExternalCli::Claude, &session_end),
            vec![HookFact::ExternalSessionEnd]
        );
        assert!(
            hook_facts_to_sidecar_events("term-1", 1, &[HookFact::ExternalSessionEnd]).is_empty()
        );
    }

    #[test]
    fn extracts_file_paths_and_transcript_paths_across_all_external_clis() {
        let tmp = std::env::temp_dir();
        let claude_tp = tmp.join("claude-sess.jsonl");
        let agy_tp = tmp.join("agy-transcript.jsonl");
        let trunc_tp = tmp.join("trunc.jsonl");

        // Claude PostToolUse with tool_input.file_path + transcript_path.
        let claude_raw = json!({
            "hook_event_name": "PostToolUse",
            "tool_name": "Edit",
            "tool_use_id": "u1",
            "tool_input": { "file_path": "/repo/src/app.rs" },
            "transcript_path": claude_tp.to_string_lossy(),
        })
        .to_string();
        let claude = parse_hook_payload(Some(&claude_raw), None, None).unwrap();
        assert_eq!(hook_transcript_path(&claude), Some(claude_tp));
        let claude_events =
            hook_facts_to_sidecar_events("term-1", 1, &hook_facts(ExternalCli::Claude, &claude));
        assert!(claude_events.iter().any(|ev| {
            ev.kind
                == SidecarEventKind::ToolEnd {
                    name: "edit_file".into(),
                    ok: true,
                    path: Some("/repo/src/app.rs".into()),
                }
        }));

        // Codex multi-file apply_patch emits a ToolEnd for every touched file.
        let codex = parse_hook_payload(
            Some(
                r#"{"hook_event_name":"PostToolUse","tool_name":"apply_patch","tool_input":{"input":"*** Begin Patch\n*** Update File: src/lib.rs\n@@\n*** Add File: src/extra.rs\n"}}"#,
            ),
            None,
            None,
        )
        .unwrap();
        let codex_events =
            hook_facts_to_sidecar_events("term-2", 1, &hook_facts(ExternalCli::Codex, &codex));
        assert!(codex_events.iter().any(|ev| {
            ev.kind
                == SidecarEventKind::ToolEnd {
                    name: "edit_file".into(),
                    ok: true,
                    path: Some("src/lib.rs".into()),
                }
        }));
        assert!(codex_events.iter().any(|ev| {
            ev.kind
                == SidecarEventKind::ToolEnd {
                    name: "edit_file".into(),
                    ok: true,
                    path: Some("src/extra.rs".into()),
                }
        }));

        // Truncated >32 KiB apply_patch (no closing quote in head) still extracts file path.
        let trunc_patch = parse_hook_payload(
            None,
            Some(
                r#"{"hook_event_name":"PostToolUse","tool_name":"apply_patch","tool_input":{"input":"*** Begin Patch\n*** Update File: src/big_patch.rs\n@@\n+huge-content-without-closing-quote"#,
            ),
            Some(r#"tail"}"#),
        )
        .unwrap();
        let trunc_patch_events = hook_facts_to_sidecar_events(
            "term-2b",
            1,
            &hook_facts(ExternalCli::Codex, &trunc_patch),
        );
        assert!(trunc_patch_events.iter().any(|ev| {
            ev.kind
                == SidecarEventKind::ToolEnd {
                    name: "edit_file".into(),
                    ok: true,
                    path: Some("src/big_patch.rs".into()),
                }
        }));

        // Antigravity (`agy`) PostToolUse with toolCall.args.Path and transcriptPath.
        let agy_raw = json!({
            "hookEventName": "PostToolUse",
            "stepIdx": 4,
            "transcriptPath": agy_tp.to_string_lossy(),
            "toolCall": { "name": "write_to_file", "args": { "Path": "/repo/src/new.rs" } },
        })
        .to_string();
        let agy = parse_hook_payload(Some(&agy_raw), None, None).unwrap();
        assert_eq!(hook_transcript_path(&agy), Some(agy_tp));
        let agy_events =
            hook_facts_to_sidecar_events("term-3", 1, &hook_facts(ExternalCli::Gemini, &agy));
        assert!(agy_events.iter().any(|ev| {
            ev.kind
                == SidecarEventKind::ToolEnd {
                    name: "write_file".into(),
                    ok: true,
                    path: Some("/repo/src/new.rs".into()),
                }
        }));

        // Truncated head+tail payload with empty earlier key still extracts path, transcript_path, and camelCase exitCode.
        let trunc_tail = format!(
            r#"tail"}},"transcript_path":{},"exitCode":1}}"#,
            serde_json::to_string(&trunc_tp.to_string_lossy()).unwrap()
        );
        let trunc = parse_hook_payload(
            None,
            Some(
                r#"{"hook_event_name":"PostToolUse","tool_name":"Write","tool_use_id":"u7","tool_input":{"file_path":"","path":"/repo/src/trunc.rs","content":"huge"#,
            ),
            Some(&trunc_tail),
        )
        .unwrap();
        assert_eq!(hook_transcript_path(&trunc), Some(trunc_tp));
        let trunc_events =
            hook_facts_to_sidecar_events("term-4", 1, &hook_facts(ExternalCli::Muse, &trunc));
        assert!(trunc_events.iter().any(|ev| {
            ev.kind
                == SidecarEventKind::ToolEnd {
                    name: "write_file".into(),
                    ok: false,
                    path: Some("/repo/src/trunc.rs".into()),
                }
        }));

        // Rejects traversal (`..`) and non-`.jsonl` transcript paths.
        let bad_ext = json!({
            "hook_event_name": "SessionStart",
            "transcript_path": tmp.join("secrets.txt").to_string_lossy(),
        });
        assert!(hook_transcript_path(&bad_ext).is_none());
        let bad_dotdot = json!({
            "hook_event_name": "SessionStart",
            "transcript_path": tmp.join("sub/../escape.jsonl").to_string_lossy(),
        });
        assert!(hook_transcript_path(&bad_dotdot).is_none());
    }

    #[test]
    fn filters_subagent_observer_tools_and_maps_notifications_interrupts_and_agy_stops() {
        // Muse post-Stop `goal-reminder` subagent lifecycle and internal observer tool.
        let sub_start = parse_hook_payload(
            Some(
                r#"{"hook_event_name":"SubagentStart","subagent_id":"goal-reminder","child_session_id":"child-42"}"#,
            ),
            None,
            None,
        )
        .unwrap();
        assert_eq!(
            hook_facts(ExternalCli::Muse, &sub_start),
            vec![HookFact::ExternalSubagentStart {
                id: Some("child-42".into()),
                agent_type: None,
                description: None,
                transcript_path: None,
            }]
        );
        assert_eq!(
            subagent_tracking_id(&sub_start).as_deref(),
            Some("child-42")
        );

        let sub_rich = parse_hook_payload(
            Some(
                r#"{"hook_event_name":"SubagentStart","agent_id":"sub-9","agent_type":"Explore","description":"Scan   auth\nfiles","agent_transcript_path":"/tmp/claude/sub-9.jsonl"}"#,
            ),
            None,
            None,
        )
        .unwrap();
        assert_eq!(
            hook_facts(ExternalCli::Claude, &sub_rich),
            vec![HookFact::ExternalSubagentStart {
                id: Some("sub-9".into()),
                agent_type: Some("Explore".into()),
                description: Some("Scan auth files".into()),
                transcript_path: Some(PathBuf::from("/tmp/claude/sub-9.jsonl")),
            }]
        );

        let sub_bad_tp = parse_hook_payload(
            Some(
                r#"{"hook_event_name":"SubagentStart","agent_id":"sub-10","agent_transcript_path":"/tmp/../etc/passwd.jsonl"}"#,
            ),
            None,
            None,
        )
        .unwrap();
        assert_eq!(
            hook_facts(ExternalCli::Claude, &sub_bad_tp),
            vec![HookFact::ExternalSubagentStart {
                id: Some("sub-10".into()),
                agent_type: None,
                description: None,
                transcript_path: None,
            }]
        );

        let reminder_pre = parse_hook_payload(
            Some(
                r#"{"hook_event_name":"PreToolUse","tool_name":"submit_reminder_decision","turn_id":"child-42"}"#,
            ),
            None,
            None,
        )
        .unwrap();
        assert!(is_subagent_tool_payload(&reminder_pre));
        assert!(hook_facts(ExternalCli::Muse, &reminder_pre).is_empty());
        assert_eq!(hook_turn_id(&reminder_pre).as_deref(), Some("child-42"));

        let subagent_edit = parse_hook_payload(
            Some(
                r#"{"hook_event_name":"PostToolUse","tool_name":"Edit","subagent_id":"worker-1"}"#,
            ),
            None,
            None,
        )
        .unwrap();
        assert!(is_subagent_tool_payload(&subagent_edit));
        assert!(!is_external_file_mutating_tool_success(&subagent_edit));
        assert!(hook_facts(ExternalCli::Muse, &subagent_edit).is_empty());

        let sub_stop = parse_hook_payload(
            Some(
                r#"{"hook_event_name":"SubagentStop","subagent_id":"goal-reminder","child_session_id":"child-42"}"#,
            ),
            None,
            None,
        )
        .unwrap();
        assert_eq!(
            hook_facts(ExternalCli::Muse, &sub_stop),
            vec![HookFact::ExternalSubagentStop {
                id: Some("child-42".into()),
            }]
        );

        // Notifications across Claude, Muse, and Grok.
        let claude_elicit = parse_hook_payload(
            Some(
                r#"{"hook_event_name":"Notification","notification_type":"elicitation_dialog","message":"Claude needs your input"}"#,
            ),
            None,
            None,
        )
        .unwrap();
        let claude_elicit_facts = hook_facts(ExternalCli::Claude, &claude_elicit);
        assert_eq!(
            claude_elicit_facts,
            vec![
                HookFact::ExternalTurn,
                HookFact::ExternalPermission {
                    request_id: "claude:permission".into(),
                    reason: Some("Claude needs your input".into()),
                }
            ]
        );
        let claude_events = hook_facts_to_sidecar_events("term-1", 1, &claude_elicit_facts);
        assert!(claude_events.iter().any(|ev| {
            ev.kind
                == SidecarEventKind::InterventionRequested {
                    request_id: "claude:permission".into(),
                    reason: "Claude needs your input".into(),
                }
        }));

        let idle_notif = parse_hook_payload(
            Some(r#"{"hook_event_name":"Notification","notification_type":"idle_prompt"}"#),
            None,
            None,
        )
        .unwrap();
        assert!(hook_facts(ExternalCli::Muse, &idle_notif).is_empty());
        assert!(hook_facts(ExternalCli::Claude, &idle_notif).is_empty());

        let subagent_notif = parse_hook_payload(
            Some(
                r#"{"hook_event_name":"Notification","notification_type":"permission_prompt","subagent_id":"worker-1"}"#,
            ),
            None,
            None,
        )
        .unwrap();
        assert!(hook_facts(ExternalCli::Muse, &subagent_notif).is_empty());

        let subagent_stop = parse_hook_payload(
            Some(r#"{"hook_event_name":"Stop","child_session_id":"child-42"}"#),
            None,
            None,
        )
        .unwrap();
        assert!(hook_facts(ExternalCli::Muse, &subagent_stop).is_empty());

        let mut active_subs = HashSet::new();
        active_subs.insert("child-42".to_string());
        let child_sess_tool = parse_hook_payload(
            Some(
                r#"{"hook_event_name":"PostToolUse","tool_name":"read_file","session_id":"child-42"}"#,
            ),
            None,
            None,
        )
        .unwrap();
        assert!(is_tracked_subagent_payload(
            ExternalCli::Muse,
            &child_sess_tool,
            &active_subs
        ));

        let auth_notif = parse_hook_payload(
            Some(r#"{"hook_event_name":"Notification","notification_type":"auth_success"}"#),
            None,
            None,
        )
        .unwrap();
        assert!(hook_facts(ExternalCli::Claude, &auth_notif).is_empty());

        let grok_perm_notif = parse_hook_payload(
            Some(
                r#"{"hook_event_name":"Notification","message":"Permission required to run shell command"}"#,
            ),
            None,
            None,
        )
        .unwrap();
        assert_eq!(
            hook_facts(ExternalCli::Grok, &grok_perm_notif),
            vec![
                HookFact::ExternalTurn,
                HookFact::ExternalPermission {
                    request_id: "grok:permission".into(),
                    reason: Some("Permission required to run shell command".into()),
                }
            ]
        );

        // PermissionDenied clears pending approval without forcing ExternalTurn.
        let grok_denied = parse_hook_payload(
            Some(r#"{"hook_event_name":"PermissionDenied","tool_name":"Bash"}"#),
            None,
            None,
        )
        .unwrap();
        assert_eq!(
            hook_facts(ExternalCli::Grok, &grok_denied),
            vec![HookFact::ExternalPermissionClear {
                request_id: "grok:Bash".into(),
            }]
        );

        // Interrupt (Muse / Codex) settles as interrupted.
        let interrupt =
            parse_hook_payload(Some(r#"{"hook_event_name":"Interrupt"}"#), None, None).unwrap();
        assert_eq!(
            hook_facts(ExternalCli::Muse, &interrupt),
            vec![HookFact::ExternalInterrupt]
        );
        assert_eq!(
            hook_facts_to_sidecar_events("term-1", 1, &[HookFact::ExternalInterrupt])[0].kind,
            SidecarEventKind::AgentSettled {
                outcome: Some("interrupted".to_string()),
                critical_class: None,
            }
        );

        // Antigravity (`agy`) Stop terminationReason variants.
        let agy_cancel = parse_hook_payload(
            Some(r#"{"hookEventName":"Stop","terminationReason":"USER_CANCELED","error":"canceled"}"#),
            None,
            None,
        )
        .unwrap();
        assert_eq!(
            hook_facts(ExternalCli::Gemini, &agy_cancel),
            vec![HookFact::ExternalInterrupt]
        );

        let agy_err = parse_hook_payload(
            Some(r#"{"hookEventName":"Stop","terminationReason":"ERROR"}"#),
            None,
            None,
        )
        .unwrap();
        assert_eq!(
            hook_facts(ExternalCli::Gemini, &agy_err),
            vec![HookFact::ExternalStopFailure]
        );

        let agy_ok = parse_hook_payload(
            Some(r#"{"hookEventName":"Stop","terminationReason":"NO_TOOL_CALL"}"#),
            None,
            None,
        )
        .unwrap();
        assert_eq!(
            hook_facts(ExternalCli::Gemini, &agy_ok),
            vec![HookFact::ExternalStop]
        );

        // Muse `post_stop: true` suppresses stale tool/permission/stop hooks,
        // while `Notification` still surfaces live human attention needs.
        let post_stop_tool = parse_hook_payload(
            Some(r#"{"hook_event_name":"PostToolUse","tool_name":"Write","post_stop":true}"#),
            None,
            None,
        )
        .unwrap();
        assert!(is_post_stop_payload(&post_stop_tool));
        assert!(hook_facts(ExternalCli::Muse, &post_stop_tool).is_empty());
        assert!(!is_external_file_mutating_tool_success(&post_stop_tool));

        let post_stop_notif = parse_hook_payload(
            Some(
                r#"{"hook_event_name":"Notification","notification_type":"permission_prompt","message":"Muse Code needs approval","post_stop":true}"#,
            ),
            None,
            None,
        )
        .unwrap();
        assert_eq!(
            hook_facts(ExternalCli::Muse, &post_stop_notif),
            vec![
                HookFact::ExternalTurn,
                HookFact::ExternalPermission {
                    request_id: "muse:permission".into(),
                    reason: Some("Muse Code needs approval".into()),
                }
            ]
        );

        // Muse `ToolUseStart` clears pending approval immediately when execution begins.
        let tool_start = parse_hook_payload(
            Some(r#"{"hook_event_name":"ToolUseStart","tool_name":"shell","tool_use_id":"t9"}"#),
            None,
            None,
        )
        .unwrap();
        assert_eq!(
            hook_facts(ExternalCli::Muse, &tool_start),
            vec![
                HookFact::ExternalTurn,
                HookFact::ExternalPermissionClear {
                    request_id: "muse:shell".into(),
                },
                HookFact::ExternalTool {
                    target: "t9".into(),
                }
            ]
        );

        // Muse `Stop` / `Interrupt` with `pending_async_questions: true` keeps tab Blocked.
        let stop_pending_q = parse_hook_payload(
            Some(r#"{"hook_event_name":"Stop","pending_async_questions":true}"#),
            None,
            None,
        )
        .unwrap();
        assert!(has_pending_async_questions(&stop_pending_q));
        assert_eq!(
            hook_facts(ExternalCli::Muse, &stop_pending_q),
            vec![HookFact::ExternalPermission {
                request_id: "muse:question".into(),
                reason: Some("Waiting for your input".into()),
            }]
        );
        let int_pending_q = parse_hook_payload(
            Some(r#"{"hook_event_name":"Interrupt","pending_async_questions":true}"#),
            None,
            None,
        )
        .unwrap();
        assert_eq!(
            hook_facts(ExternalCli::Muse, &int_pending_q),
            vec![HookFact::ExternalPermission {
                request_id: "muse:question".into(),
                reason: Some("Waiting for your input".into()),
            }]
        );

        // Claude Elicitation / ElicitationResult and interactive user-input tools across CLIs.
        let claude_elicit_ev = parse_hook_payload(
            Some(
                r#"{"hook_event_name":"Elicitation","message":"MCP server asks for credentials"}"#,
            ),
            None,
            None,
        )
        .unwrap();
        assert_eq!(
            hook_facts(ExternalCli::Claude, &claude_elicit_ev),
            vec![
                HookFact::ExternalTurn,
                HookFact::ExternalPermission {
                    request_id: "claude:elicitation".into(),
                    reason: Some("MCP server asks for credentials".into()),
                }
            ]
        );
        let claude_elicit_done = parse_hook_payload(
            Some(r#"{"hook_event_name":"ElicitationResult"}"#),
            None,
            None,
        )
        .unwrap();
        assert_eq!(
            hook_facts(ExternalCli::Claude, &claude_elicit_done),
            vec![HookFact::ExternalPermissionClear {
                request_id: "claude:elicitation".into(),
            }]
        );

        let claude_ask = parse_hook_payload(
            Some(r#"{"hook_event_name":"PreToolUse","tool_name":"AskUserQuestion","tool_use_id":"q1"}"#),
            None,
            None,
        )
        .unwrap();
        assert_eq!(
            hook_facts(ExternalCli::Claude, &claude_ask),
            vec![
                HookFact::ExternalTurn,
                HookFact::ExternalTool {
                    target: "q1".into()
                },
                HookFact::ExternalPermission {
                    request_id: "claude:AskUserQuestion".into(),
                    reason: Some("Waiting for your input".into()),
                }
            ]
        );

        let agy_ask = parse_hook_payload(
            Some(r#"{"hookEventName":"PreToolUse","stepIdx":3,"conversationId":"c1","rootConversationId":"c1","toolCall":{"name":"ask_question"}}"#),
            None,
            None,
        )
        .unwrap();
        assert_eq!(
            hook_facts(ExternalCli::Gemini, &agy_ask),
            vec![
                HookFact::ExternalTurn,
                HookFact::ExternalTool {
                    target: "step:3".into()
                },
                HookFact::ExternalPermission {
                    request_id: "gemini:ask_question".into(),
                    reason: Some("Waiting for your input".into()),
                }
            ]
        );

        // Antigravity (`agy`) subagent (`rootConversationId != conversationId`) is filtered out.
        let agy_sub = parse_hook_payload(
            Some(r#"{"hookEventName":"PreInvocation","conversationId":"sub-1","rootConversationId":"root-1"}"#),
            None,
            None,
        )
        .unwrap();
        assert!(is_subagent_tool_payload(&agy_sub));
        assert!(hook_facts(ExternalCli::Gemini, &agy_sub).is_empty());

        let codex_ask = parse_hook_payload(
            Some(r#"{"hook_event_name":"PreToolUse","tool_name":"request_user_input","tool_use_id":"c-q1"}"#),
            None,
            None,
        )
        .unwrap();
        assert!(matches!(
            hook_facts(ExternalCli::Codex, &codex_ask).last(),
            Some(HookFact::ExternalPermission { request_id, .. }) if request_id == "codex:request_user_input"
        ));
        // Muse `request_user_input` stays Working on PreToolUse (signals via pending_async_questions/Notification).
        assert!(
            !hook_facts(ExternalCli::Muse, &codex_ask)
                .iter()
                .any(|f| matches!(f, HookFact::ExternalPermission { .. }))
        );

        // Multi-path rename_file and cwd extraction for PreToolUse claim checks.
        let rename_payload = parse_hook_payload(
            Some(r#"{"hook_event_name":"PreToolUse","tool_name":"rename_file","cwd":"/repo/sub","tool_input":{"old_path":"src/a.rs","new_path":"src/b.rs"}}"#),
            None,
            None,
        )
        .unwrap();
        assert_eq!(
            hook_tool_name(&rename_payload).as_deref(),
            Some("rename_file")
        );
        assert_eq!(
            hook_tool_paths(&rename_payload),
            vec!["src/a.rs".to_string(), "src/b.rs".to_string()]
        );
        assert_eq!(hook_cwd(&rename_payload), Some(PathBuf::from("/repo/sub")));

        // Unified-diff rename preserves BOTH old and new paths.
        let diff_rename = parse_hook_payload(
            Some(r#"{"hook_event_name":"PreToolUse","tool_name":"patch","tool_input":{"patch":"--- a/src/auth/jwt.rs\n+++ b/src/other.rs\n@@ -1 +1 @@\n-a\n+b\n"}}"#),
            None,
            None,
        )
        .unwrap();
        assert_eq!(
            hook_tool_paths(&diff_rename),
            vec!["src/auth/jwt.rs".to_string(), "src/other.rs".to_string()]
        );

        // Truncated >4 KiB head + tail MultiEdit & apply_patch extract paths across full head and tail.
        let big_pad = "x".repeat(6_000);
        let trunc_head = format!(
            r#"{{"hook_event_name":"PreToolUse","tool_name":"apply_patch","tool_input":{{"patch":"*** Update File: src/other.rs\n+{big_pad}\n*** Update File: src/auth/head.rs\n+ok"#
        );
        let trunc_tail = r#"tail-cut\n*** Update File: src/auth/tail.rs\n+end"}}"#.to_string();
        let trunc_parsed = parse_hook_payload(None, Some(&trunc_head), Some(&trunc_tail)).unwrap();
        let trunc_paths = hook_tool_paths(&trunc_parsed);
        assert!(trunc_paths.contains(&"src/other.rs".to_string()));
        assert!(trunc_paths.contains(&"src/auth/head.rs".to_string()));
        assert!(trunc_paths.contains(&"src/auth/tail.rs".to_string()));

        let multi_head = r#"{"hook_event_name":"PreToolUse","tool_name":"MultiEdit","tool_input":{"edits":[{"file_path":"src/a.rs"},{"file_path":"src/b.rs"}]}"#;
        let multi_parsed = parse_hook_payload(None, Some(multi_head), Some("}")).unwrap();
        assert_eq!(
            hook_tool_paths(&multi_parsed),
            vec!["src/a.rs".to_string(), "src/b.rs".to_string()]
        );
    }
}
