//! Model-facing `schedule` tool and `/schedule` IPC helper for creating and managing
//! recurring or one-shot scheduled agent tasks in Selt desktop.

use std::collections::BTreeMap;
use std::sync::atomic::Ordering;
use std::time::Duration;

use selt_shared::permissions::AgentPermissionMode;
use serde_json::{Value, json};

use crate::tool_dispatch::{SchemaType, ToolSchema};
use crate::tools::preview::{CliDiscoveryTarget, discover_cli_target, send_cli_request};
use crate::tools::{BuiltinToolDef, ToolContext, ToolExecResult};

pub const SCHEDULE_TOOL_NAME: &str = "schedule";

const SCHEDULE_REQUEST_TIMEOUT: Duration = Duration::from_secs(15);
const MAX_PROMPT_CHARS: usize = 16_000;
const MAX_TITLE_CHARS: usize = 80;
const ALLOWED_ACTIONS: &[&str] = &["list", "create", "pause", "resume", "run_now", "delete"];
const ALLOWED_KINDS: &[&str] = &["once", "interval", "daily", "weekly"];
const ALLOWED_EFFORTS: &[&str] = &["off", "low", "medium", "high", "max"];

pub fn schedule_tool_definition() -> BuiltinToolDef {
    let mut props = BTreeMap::new();
    for k in [
        "action", "id", "title", "prompt", "kind", "run_at", "interval", "time", "weekdays",
        "model", "effort",
    ] {
        props.insert(
            k.to_string(),
            ToolSchema {
                kind: SchemaType::String,
                min_length: Some(1),
                ..Default::default()
            },
        );
    }
    props.insert(
        "in_minutes".to_string(),
        ToolSchema {
            kind: SchemaType::Integer,
            minimum: Some(1.0),
            maximum: Some(525_600.0),
            ..Default::default()
        },
    );
    props.insert(
        "every_minutes".to_string(),
        ToolSchema {
            kind: SchemaType::Integer,
            minimum: Some(1.0),
            maximum: Some(43_200.0),
            ..Default::default()
        },
    );
    props.insert(
        "all".to_string(),
        ToolSchema {
            kind: SchemaType::Boolean,
            ..Default::default()
        },
    );

    BuiltinToolDef {
        name: SCHEDULE_TOOL_NAME,
        wire_definition: json!({
            "name": SCHEDULE_TOOL_NAME,
            "description": "Create, list, pause, resume, run now, or delete persistent scheduled tasks in Selt. Each scheduled task automatically opens a fresh background Selt agent tab in the project when its date/time or recurrence arrives and sends a notification. Supports one-shot date/time ('once' via run_at 'YYYY-MM-DD HH:MM' local time or in_minutes), repeating intervals ('interval' via every_minutes or '30m'/'2h'/'1d'), daily ('daily' via time 'HH:MM'), and weekday recurrences ('weekly' via weekdays 'mon,wed,fri'/'weekdays' + time 'HH:MM'). Call action='list' first if you need the exact current local date/time ('localNow') or existing task IDs.",
            "input_schema": {
                "type": "object",
                "additionalProperties": false,
                "required": ["action"],
                "properties": {
                    "action": {
                        "type": "string",
                        "enum": ["list", "create", "pause", "resume", "run_now", "delete"],
                        "description": "Operation to perform."
                    },
                    "id": {
                        "type": "string",
                        "minLength": 1,
                        "description": "Task ID (required for pause, resume, run_now, delete)."
                    },
                    "title": {
                        "type": "string",
                        "minLength": 1,
                        "description": "Short task title for create (optional, max 80 chars)."
                    },
                    "prompt": {
                        "type": "string",
                        "minLength": 1,
                        "description": "Self-contained prompt the scheduled agent session will execute (required for create)."
                    },
                    "kind": {
                        "type": "string",
                        "enum": ["once", "interval", "daily", "weekly"],
                        "description": "Schedule cadence for create."
                    },
                    "run_at": {
                        "type": "string",
                        "minLength": 1,
                        "description": "For kind='once': local date/time 'YYYY-MM-DD HH:MM' or 'HH:MM'."
                    },
                    "in_minutes": {
                        "type": "integer",
                        "minimum": 1,
                        "maximum": 525600,
                        "description": "For kind='once': fire this many minutes from now."
                    },
                    "every_minutes": {
                        "type": "integer",
                        "minimum": 1,
                        "maximum": 43200,
                        "description": "For kind='interval': repeat every N minutes (1..43200)."
                    },
                    "interval": {
                        "type": "string",
                        "minLength": 1,
                        "description": "For kind='interval': shorthand duration like '15m', '2h', or '1d'."
                    },
                    "time": {
                        "type": "string",
                        "minLength": 1,
                        "description": "For kind='daily' or 'weekly': local 24h time 'HH:MM'."
                    },
                    "weekdays": {
                        "type": "string",
                        "minLength": 1,
                        "description": "For kind='weekly': comma-separated days like 'mon,wed,fri', 'weekdays', 'weekends', or Spanish day names."
                    },
                    "model": {
                        "type": "string",
                        "minLength": 1,
                        "description": "Optional 'provider/model' override for the scheduled agent."
                    },
                    "effort": {
                        "type": "string",
                        "enum": ["off", "low", "medium", "high", "max"],
                        "description": "Optional reasoning effort level."
                    },
                    "all": {
                        "type": "boolean",
                        "description": "For action='list': list tasks across all projects (default false)."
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

pub fn build_schedule_cli_payload(
    input: &Value,
    cwd: &std::path::Path,
) -> Result<(String, Value), String> {
    let Some(obj) = input.as_object() else {
        return Err("schedule arguments must be a JSON object".into());
    };
    let action = obj
        .get("action")
        .and_then(Value::as_str)
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "schedule requires 'action'".to_string())?;
    if !ALLOWED_ACTIONS.contains(&action.as_str()) {
        return Err(format!(
            "unsupported schedule action '{action}' (expected list, create, pause, resume, run_now, or delete)"
        ));
    }

    let mut payload = serde_json::Map::new();
    payload.insert("type".into(), json!("schedule"));
    payload.insert("action".into(), json!(action));
    payload.insert("cwd".into(), json!(cwd.to_string_lossy()));
    if let Ok(tid) = std::env::var("SELT_TERMINAL_ID") {
        let trimmed = tid.trim();
        if !trimmed.is_empty() {
            payload.insert("terminalId".into(), json!(trimmed));
        }
    }

    match action.as_str() {
        "list" => {
            if let Some(all) = obj.get("all").and_then(Value::as_bool) {
                payload.insert("all".into(), json!(all));
            }
        }
        "create" => {
            let prompt = obj
                .get("prompt")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| "schedule create requires non-empty 'prompt'".to_string())?;
            if prompt.chars().count() > MAX_PROMPT_CHARS {
                return Err(format!("schedule prompt exceeds {MAX_PROMPT_CHARS} chars"));
            }
            payload.insert("prompt".into(), json!(prompt));

            if let Some(title) = obj
                .get("title")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                let clamped: String = title.chars().take(MAX_TITLE_CHARS).collect();
                payload.insert("title".into(), json!(clamped));
            }

            let kind = obj
                .get("kind")
                .and_then(Value::as_str)
                .map(|s| s.trim().to_ascii_lowercase())
                .filter(|s| !s.is_empty())
                .ok_or_else(|| {
                    "schedule create requires 'kind' (once, interval, daily, or weekly)".to_string()
                })?;
            if !ALLOWED_KINDS.contains(&kind.as_str()) {
                return Err(format!(
                    "unsupported schedule kind '{kind}' (expected once, interval, daily, or weekly)"
                ));
            }
            payload.insert("kind".into(), json!(kind));

            if let Some(v) = obj.get("run_at").and_then(Value::as_str) {
                payload.insert("runAt".into(), json!(v.trim()));
            }
            if let Some(v) = obj.get("in_minutes").and_then(Value::as_u64) {
                payload.insert("inMinutes".into(), json!(v));
            }
            if let Some(v) = obj.get("every_minutes").and_then(Value::as_u64) {
                payload.insert("everyMinutes".into(), json!(v));
            }
            if let Some(v) = obj.get("interval").and_then(Value::as_str) {
                payload.insert("interval".into(), json!(v.trim()));
            }
            if let Some(v) = obj.get("time").and_then(Value::as_str) {
                payload.insert("time".into(), json!(v.trim()));
            }
            if let Some(v) = obj.get("weekdays").and_then(Value::as_str) {
                payload.insert("weekdays".into(), json!(v.trim()));
            }
            if let Some(v) = obj
                .get("model")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                payload.insert("model".into(), json!(v));
            }
            if let Some(v) = obj
                .get("effort")
                .and_then(Value::as_str)
                .map(|s| s.trim().to_ascii_lowercase())
            {
                if !ALLOWED_EFFORTS.contains(&v.as_str()) {
                    return Err(format!("invalid effort '{v}'"));
                }
                payload.insert("effort".into(), json!(v));
            }
        }
        "pause" | "resume" | "run_now" | "delete" => {
            let id = obj
                .get("id")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| format!("schedule {action} requires 'id'"))?;
            payload.insert("id".into(), json!(id));
        }
        _ => {}
    }

    Ok((action, Value::Object(payload)))
}

pub fn run_schedule(ctx: &ToolContext, input: &Value) -> ToolExecResult {
    run_schedule_with_target(ctx, input, discover_cli_target())
}

fn run_schedule_with_target(
    ctx: &ToolContext,
    input: &Value,
    target: Option<CliDiscoveryTarget>,
) -> ToolExecResult {
    if ctx.cancel.load(Ordering::Relaxed) {
        return ToolExecResult::err("error: schedule cancelled");
    }
    let (action, payload) = match build_schedule_cli_payload(input, &ctx.cwd) {
        Ok(v) => v,
        Err(e) => return ToolExecResult::refused(format!("error: {e}")),
    };

    if action != "list" && ctx.permission_mode != AgentPermissionMode::Always {
        let summary = match action.as_str() {
            "create" => {
                let kind = payload
                    .get("kind")
                    .and_then(Value::as_str)
                    .unwrap_or("task");
                let title = payload
                    .get("title")
                    .and_then(Value::as_str)
                    .or_else(|| payload.get("prompt").and_then(Value::as_str))
                    .unwrap_or("scheduled task");
                format!("create {kind} schedule: {title}")
            }
            _ => {
                let id = payload.get("id").and_then(Value::as_str).unwrap_or("");
                format!("{action} schedule {id}")
            }
        };
        let approved = ctx.approve_bash.as_ref().is_some_and(|hook| {
            hook(
                &format!("schedule {summary}"),
                "modifies persistent scheduled agent tasks in Selt",
            )
        });
        if !approved {
            return ToolExecResult::refused(format!(
                "error: schedule ({summary}) was not approved"
            ));
        }
    }

    let Some(cli_target) = target else {
        return ToolExecResult::refused(
            "error: schedule requires the Selt desktop app (SELT_CLI_SOCK is unavailable)",
        );
    };

    match send_cli_request(&cli_target, &payload, SCHEDULE_REQUEST_TIMEOUT) {
        Ok(resp) => {
            if resp.ok {
                let msg = resp.message.unwrap_or_else(|| "Schedule updated".into());
                let details = resp
                    .data
                    .and_then(|d| serde_json::to_string(&d).ok())
                    .map(|s| format!("\n{s}"))
                    .unwrap_or_default();
                ToolExecResult::ok(format!("{msg}{details}"))
            } else {
                let err = resp
                    .error
                    .or(resp.message)
                    .unwrap_or_else(|| format!("schedule failed (exit {})", resp.exit_code));
                ToolExecResult::err(format!("error: {err}"))
            }
        }
        Err(err) => ToolExecResult::err(format!("error: {err}")),
    }
}

/// Execute a `/schedule ...` slash command directly from `selt-agent`'s TUI against Selt desktop.
pub fn run_slash_schedule(args: &[&str], cwd: &std::path::Path) -> Result<String, String> {
    let Some(cli_target) = discover_cli_target() else {
        return Err(
            "Scheduled tasks require the Selt desktop app (SELT_CLI_SOCK is unavailable).".into(),
        );
    };
    let input = parse_slash_schedule_args(args)?;
    let (action, payload) = build_schedule_cli_payload(&input, cwd)?;
    let resp = send_cli_request(&cli_target, &payload, SCHEDULE_REQUEST_TIMEOUT)?;
    if !resp.ok {
        return Err(resp
            .error
            .or(resp.message)
            .unwrap_or_else(|| format!("schedule {action} failed")));
    }
    if action == "list"
        && let Some(data) = &resp.data
    {
        let local_now = data.get("localNow").and_then(Value::as_str).unwrap_or("");
        let enabled = data
            .get("globalEnabled")
            .and_then(Value::as_bool)
            .unwrap_or(true);
        let tasks = data
            .get("tasks")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        if tasks.is_empty() {
            return Ok(format!(
                "No scheduled tasks (local {local_now}).\nExamples:\n  /schedule in 30m check the build\n  /schedule every 1h run cargo test\n  /schedule daily 09:00 audit dependencies\n  /schedule weekly mon,fri 09:30 summarize git log\n  /schedule at 2026-12-20 14:30 prepare release"
            ));
        }
        let mut lines = vec![format!(
            "Scheduled tasks ({}, local {local_now}):",
            if enabled { "active" } else { "paused" }
        )];
        for t in tasks {
            let id = t.get("id").and_then(Value::as_str).unwrap_or("?");
            let title = t.get("title").and_then(Value::as_str).unwrap_or("");
            let sched = t.get("scheduleLabel").and_then(Value::as_str).unwrap_or("");
            let next_in = t.get("nextRunIn").and_then(Value::as_str).unwrap_or("—");
            let state = if t.get("missedAtMs").and_then(Value::as_u64).is_some() {
                "missed"
            } else if t.get("completed").and_then(Value::as_bool).unwrap_or(false) {
                "done"
            } else if t.get("enabled").and_then(Value::as_bool).unwrap_or(false) {
                "active"
            } else {
                "paused"
            };
            lines.push(format!(
                "  [{id}] ({state}) {title} · {sched} · next {next_in}"
            ));
        }
        return Ok(lines.join("\n"));
    }
    Ok(resp.message.unwrap_or_else(|| "Schedule updated.".into()))
}

pub fn parse_slash_schedule_args(args: &[&str]) -> Result<Value, String> {
    if args.is_empty() || args[0].eq_ignore_ascii_case("list") {
        let all = args.get(1).is_some_and(|a| a.eq_ignore_ascii_case("all"));
        return Ok(json!({ "action": "list", "all": all }));
    }
    let sub = args[0].to_ascii_lowercase();
    match sub.as_str() {
        "pause" | "resume" | "delete" | "remove" | "run" | "run_now" => {
            let Some(id) = args.get(1).copied().filter(|s| !s.is_empty()) else {
                return Err(format!("Usage: /schedule {sub} <task-id>"));
            };
            let action = match sub.as_str() {
                "remove" => "delete",
                "run" => "run_now",
                other => other,
            };
            Ok(json!({ "action": action, "id": id }))
        }
        "every" => {
            if args.len() < 3 {
                return Err("Usage: /schedule every <30m|2h|1d> <prompt>".into());
            }
            let interval = args[1];
            let prompt = args[2..].join(" ");
            Ok(json!({
                "action": "create",
                "kind": "interval",
                "interval": interval,
                "prompt": prompt,
            }))
        }
        "daily" => {
            if args.len() < 3 {
                return Err("Usage: /schedule daily <HH:MM> <prompt>".into());
            }
            let time = args[1];
            let prompt = args[2..].join(" ");
            Ok(json!({
                "action": "create",
                "kind": "daily",
                "time": time,
                "prompt": prompt,
            }))
        }
        "weekly" => {
            if args.len() < 4 {
                return Err("Usage: /schedule weekly <mon,wed,fri|weekdays> <HH:MM> <prompt>".into());
            }
            let weekdays = args[1];
            let time = args[2];
            let prompt = args[3..].join(" ");
            Ok(json!({
                "action": "create",
                "kind": "weekly",
                "weekdays": weekdays,
                "time": time,
                "prompt": prompt,
            }))
        }
        "in" => {
            if args.len() < 3 {
                return Err("Usage: /schedule in <15m|2h|1d> <prompt>".into());
            }
            let raw = args[1].to_ascii_lowercase();
            let mins = parse_duration_minutes(&raw)
                .ok_or_else(|| format!("Invalid duration '{raw}': use e.g. 15m, 2h, or 1d"))?;
            let prompt = args[2..].join(" ");
            Ok(json!({
                "action": "create",
                "kind": "once",
                "in_minutes": mins,
                "prompt": prompt,
            }))
        }
        "at" | "on" | "once" => {
            if args.len() < 3 {
                return Err("Usage: /schedule at <YYYY-MM-DD HH:MM | HH:MM> <prompt>".into());
            }
            // Check whether args[1] is a date (`YYYY-MM-DD`) followed by time (`HH:MM`).
            if args.len() >= 4 && args[1].len() == 10 && args[1].contains('-') && args[2].contains(':') {
                let run_at = format!("{} {}", args[1], args[2]);
                let prompt = args[3..].join(" ");
                Ok(json!({
                    "action": "create",
                    "kind": "once",
                    "run_at": run_at,
                    "prompt": prompt,
                }))
            } else {
                let run_at = args[1];
                let prompt = args[2..].join(" ");
                Ok(json!({
                    "action": "create",
                    "kind": "once",
                    "run_at": run_at,
                    "prompt": prompt,
                }))
            }
        }
        _ => Err(
            "Usage:\n  /schedule [list [all]]\n  /schedule in <15m|2h> <prompt>\n  /schedule at <YYYY-MM-DD HH:MM | HH:MM> <prompt>\n  /schedule every <15m|1h|1d> <prompt>\n  /schedule daily <HH:MM> <prompt>\n  /schedule weekly <mon,wed,fri|weekdays> <HH:MM> <prompt>\n  /schedule pause|resume|run|delete <id>"
                .into(),
        ),
    }
}

fn parse_duration_minutes(raw: &str) -> Option<u64> {
    let (num, mult) = if let Some(s) = raw.strip_suffix('m') {
        (s, 1u64)
    } else if let Some(s) = raw.strip_suffix('h') {
        (s, 60u64)
    } else if let Some(s) = raw.strip_suffix('d') {
        (s, 1440u64)
    } else {
        (raw, 1u64)
    };
    let n: u64 = num.trim().parse().ok()?;
    let mins = n.checked_mul(mult)?;
    (1..=525_600).contains(&mins).then_some(mins)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tool_eligibility::{
        SessionToolScope, plan_turn_rejects_tool, read_only_rejects_tool, session_omits_tool,
    };

    #[test]
    fn schedule_tool_parses_slash_and_validates_eligibility() {
        assert!(plan_turn_rejects_tool(SCHEDULE_TOOL_NAME));
        assert!(read_only_rejects_tool(SCHEDULE_TOOL_NAME));
        assert!(session_omits_tool(
            SCHEDULE_TOOL_NAME,
            SessionToolScope {
                worldline_candidate: true,
                subagent_tools_visible: true,
            }
        ));
        assert!(!session_omits_tool(
            SCHEDULE_TOOL_NAME,
            SessionToolScope {
                worldline_candidate: false,
                subagent_tools_visible: true,
            }
        ));

        let v1 =
            parse_slash_schedule_args(&["at", "2026-12-20", "14:30", "ship", "release"]).unwrap();
        assert_eq!(v1["kind"], "once");
        assert_eq!(v1["run_at"], "2026-12-20 14:30");
        assert_eq!(v1["prompt"], "ship release");

        let v2 =
            parse_slash_schedule_args(&["weekly", "mon,fri", "09:30", "audit", "deps"]).unwrap();
        assert_eq!(v2["kind"], "weekly");
        assert_eq!(v2["weekdays"], "mon,fri");
        assert_eq!(v2["time"], "09:30");
        assert_eq!(v2["prompt"], "audit deps");

        let v3 = parse_slash_schedule_args(&["in", "2h", "check", "deploy"]).unwrap();
        assert_eq!(v3["kind"], "once");
        assert_eq!(v3["in_minutes"], 120);
        assert_eq!(v3["prompt"], "check deploy");

        let v4 = parse_slash_schedule_args(&["every", "30m", "run", "tests"]).unwrap();
        assert_eq!(v4["kind"], "interval");
        assert_eq!(v4["interval"], "30m");

        let (action, payload) =
            build_schedule_cli_payload(&v2, std::path::Path::new("/tmp")).unwrap();
        assert_eq!(action, "create");
        assert_eq!(payload["type"], "schedule");
        assert_eq!(payload["weekdays"], "mon,fri");
    }

    #[test]
    fn schedule_tool_enforces_approval_and_sends_authenticated_ipc() {
        use std::collections::BTreeSet;
        use std::io::{BufRead, BufReader, Write};
        use std::os::unix::net::UnixListener;
        use std::sync::Arc;
        use std::sync::atomic::AtomicBool;

        let dir = std::env::temp_dir().join(format!("selt-sched-ipc-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let sock = dir.join("cli.sock");
        let _ = std::fs::remove_file(&sock);

        let listener = UnixListener::bind(&sock).unwrap();
        let handle = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut line = String::new();
            BufReader::new(&stream).read_line(&mut line).unwrap();
            let req: Value = serde_json::from_str(&line).unwrap();
            assert_eq!(req["token"], "tok-sched");
            assert_eq!(req["command"]["type"], "schedule");
            assert_eq!(req["command"]["action"], "create");
            assert_eq!(req["command"]["kind"], "daily");
            assert_eq!(req["command"]["time"], "09:00");
            let resp = json!({
                "ok": true,
                "exitCode": 0,
                "message": "Scheduled 'Morning check' (sched-12345678)",
                "data": { "id": "sched-12345678", "enabled": true }
            });
            writeln!(stream, "{resp}").unwrap();
        });

        let target = CliDiscoveryTarget {
            socket_path: sock.clone(),
            token: "tok-sched".into(),
        };

        // Denied approval blocks mutating create.
        let denied_ctx = ToolContext {
            cwd: dir.clone(),
            allow_paths: BTreeSet::new(),
            protected_paths: BTreeSet::new(),
            skills: Vec::new(),
            permission_mode: AgentPermissionMode::Ask,
            permission_rules: Default::default(),
            cancel: Arc::new(AtomicBool::new(false)),
            approve_bash: Some(Arc::new(|_, _| false)),
            subagent_claims_ctx: None,
            sessions_root: None,
            current_session_id: None,
            provider: None,
            worldline_candidate: false,
        };
        let create_input = json!({
            "action": "create",
            "title": "Morning check",
            "prompt": "Check CI status",
            "kind": "daily",
            "time": "09:00"
        });
        let denied = run_schedule_with_target(&denied_ctx, &create_input, Some(target.clone()));
        assert!(denied.is_error && !denied.executed);

        // Approved call completes over IPC.
        let approved_ctx = ToolContext {
            approve_bash: Some(Arc::new(|_, _| true)),
            ..denied_ctx
        };
        let ok = run_schedule_with_target(&approved_ctx, &create_input, Some(target));
        assert!(!ok.is_error && ok.executed, "got: {}", ok.content);
        assert!(ok.content.contains("sched-12345678"));

        handle.join().unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }
}
