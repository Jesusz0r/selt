//! External CLI hook payloads -> shared `SidecarEvent` / activity signals.
//!
//! 1:1 port of `v0.1.80:electron/external-cli/activity.ts` and
//! `muse.ts:museNotificationFacts`. Observational only.

use regex::Regex;
use serde_json::{Map, Value, json};

use crate::sidecar::{SidecarEvent, SidecarEventKind};

use super::ExternalCli;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HookFact {
    ExternalReady,
    ExternalTurn,
    ExternalStop,
    ExternalStopFailure,
    ExternalSessionEnd,
    ExternalPermission { request_id: String },
    ExternalPermissionClear { request_id: String },
    ExternalTool { target: String },
    ExternalToolEnd { target: String, is_error: bool },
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

fn extract_str_field(raw: &str, name: &str) -> Option<String> {
    let pat = format!(r#""{}"\s*:\s*"([^"\\]{{1,200}})""#, regex::escape(name));
    let re = Regex::new(&pat).ok()?;
    re.captures(raw)
        .and_then(|caps| caps.get(1))
        .map(|m| m.as_str().to_string())
}

fn extract_any_field(raw: &str, names: &[&str]) -> Option<String> {
    names.iter().find_map(|n| extract_str_field(raw, n))
}

fn extract_response(raw: &str) -> Option<Value> {
    let exit_re = Regex::new(r#""exit_code"\s*:\s*(-?\d+)"#).ok()?;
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

/// Returns `true` when an external CLI hook reports a successful file-mutating
/// tool call (inspecting `tool_name` before `tool_target` replaces it with `tool_use_id`).
pub fn is_external_file_mutating_tool_success(payload: &Value) -> bool {
    let Some(map) = payload.as_object() else {
        return false;
    };
    if event_name(map) != Some("PostToolUse") || tool_errored(map, false) {
        return false;
    }
    matches!(
        tool_name(map).to_ascii_lowercase().as_str(),
        "edit"
            | "multiedit"
            | "write"
            | "notebookedit"
            | "edit_file"
            | "write_file"
            | "apply_patch"
            | "patch"
            | "str_replace"
            | "str_replace_editor"
            | "replace_file_content"
            | "multi_replace_file_content"
            | "write_to_file"
            | "create_file"
            | "delete_file"
            | "rename_file"
    )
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
        facts.push(HookFact::ExternalToolEnd {
            target,
            is_error: tool_errored(map, force_error),
        });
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
            HookFact::ExternalToolEnd { target, is_error } => SidecarEventKind::ToolEnd {
                name: target.clone(),
                ok: !*is_error,
                path: None,
            },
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
}
