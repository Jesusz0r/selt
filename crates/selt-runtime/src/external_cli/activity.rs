//! External CLI hook payloads -> shared `SidecarEvent` / activity signals.
//!
//! 1:1 port of `v0.1.80:electron/external-cli/activity.ts` and
//! `muse.ts:museNotificationFacts`. Observational only.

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
    "new_path",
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
    ExternalSessionEnd,
    ExternalPermission {
        request_id: String,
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
    ExternalSubagentStop,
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
        "posttooluse" => Some("PostToolUse"),
        "posttoolusefailure" => Some("PostToolUseFailure"),
        "permissionrequest" => Some("PermissionRequest"),
        "stop" => Some("Stop"),
        "stopfailure" => Some("StopFailure"),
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

fn clean_path_str(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.contains('\0') {
        return None;
    }
    Some(trimmed.to_string())
}

fn push_unique_path(out: &mut Vec<String>, p: String) {
    if out.len() < MAX_PATCH_PATHS && !out.iter().any(|existing| existing == &p) {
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
            } else if let Some(p) = clean_path_str(candidate) {
                push_unique_path(&mut out, p);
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
                    break;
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
    for &key in FILE_PATH_KEYS {
        if let Some(s) = map
            .get(key)
            .and_then(Value::as_str)
            .and_then(clean_path_str)
        {
            return vec![s];
        }
    }
    Vec::new()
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

fn extract_json_string_field(raw: &str, name: &str, max_bytes: usize) -> Option<String> {
    let bytes = raw.as_bytes();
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
                    return Some(decoded);
                }
                break;
            }
            i += 1;
        }
    }
    None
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
    if let Some(resp) = extract_response(head).or_else(|| extract_response(tail)) {
        out.insert("tool_response".into(), resp);
    }
    if let Some(err) = extract_str_field(&both, "error") {
        out.insert("error".into(), Value::String(err));
    }
    if let Some(reason) = extract_any_field(&both, &["terminationReason", "termination_reason"]) {
        out.insert("terminationReason".into(), Value::String(reason));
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
    let trunc_paths = if let Some(p) = extract_any_path_field(&both, FILE_PATH_KEYS) {
        vec![p]
    } else {
        PATCH_CONTENT_KEYS
            .iter()
            .chain(["tool_input", "toolInput"].iter())
            .find_map(|k| {
                let prefix = extract_json_string_prefix(head, k, 4096)?;
                let paths = extract_patch_file_paths(&prefix);
                (!paths.is_empty()).then_some(paths)
            })
            .unwrap_or_default()
    };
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
    if event_name(map) != Some("PostToolUse") || tool_errored(map, false) {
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

/// Derive canonical observational `HookFact`s from one external CLI hook payload.
pub fn hook_facts(cli: ExternalCli, payload: &Value) -> Vec<HookFact> {
    let Some(map) = payload.as_object() else {
        return Vec::new();
    };
    match event_name(map) {
        Some("UserPromptSubmit") => vec![HookFact::ExternalTurn],
        Some("SessionStart") => vec![HookFact::ExternalReady],
        Some("SubagentStart" | "PostInvocation") | None => Vec::new(),
        Some("PreInvocation") => {
            if cli == ExternalCli::Gemini {
                vec![HookFact::ExternalTurn]
            } else {
                Vec::new()
            }
        }
        Some("PreToolUse") => {
            let target = tool_target(map);
            if target.is_empty() {
                vec![HookFact::ExternalTurn]
            } else {
                vec![HookFact::ExternalTurn, HookFact::ExternalTool { target }]
            }
        }
        Some("PermissionRequest") => vec![
            HookFact::ExternalTurn,
            HookFact::ExternalPermission {
                request_id: permission_id(cli, map),
            },
        ],
        Some("Notification") => {
            if cli == ExternalCli::Muse {
                vec![
                    HookFact::ExternalTurn,
                    HookFact::ExternalPermission {
                        request_id: permission_id(cli, map),
                    },
                ]
            } else {
                Vec::new()
            }
        }
        Some("PostToolUse") => tool_end_facts(cli, map, false),
        Some("PostToolUseFailure") => tool_end_facts(cli, map, true),
        Some("Stop") => vec![HookFact::ExternalStop],
        Some("StopFailure") => vec![HookFact::ExternalStopFailure],
        Some("SessionEnd") => vec![HookFact::ExternalSessionEnd],
        Some("SubagentStop") => vec![HookFact::ExternalSubagentStop],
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
            HookFact::ExternalPermission { request_id } => {
                SidecarEventKind::InterventionRequested {
                    request_id: request_id.clone(),
                    reason: format!("Approval requested ({request_id})"),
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
            HookFact::ExternalSessionEnd | HookFact::ExternalSubagentStop => continue,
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
                    request_id: "claude:Write".into()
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
                    request_id: "muse:permission".into()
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
}
