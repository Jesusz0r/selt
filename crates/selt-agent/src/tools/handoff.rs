//! Model-facing `handoff` tool for creating a new interactive Selt agent
//! session or handing off work to another model or installed external CLI agent.

use std::collections::BTreeMap;
use std::sync::atomic::Ordering;
use std::time::Duration;

use selt_shared::permissions::AgentPermissionMode;
use selt_shared::project_claims::normalize_claim_path;
use serde_json::{Value, json};

use crate::auth::{AuthStore, default_auth_path};
use crate::providers::ProviderId;
use crate::tool_dispatch::{SchemaType, ToolSchema};
use crate::tools::preview::{CliDiscoveryTarget, discover_cli_target, send_cli_request};
use crate::tools::{BuiltinToolDef, ToolContext, ToolExecResult};

pub const HANDOFF_TOOL_NAME: &str = "handoff";

const HANDOFF_REQUEST_TIMEOUT: Duration = Duration::from_secs(20);
const MAX_PROMPT_CHARS: usize = 16_000;
const MAX_TITLE_CHARS: usize = 60;
const MAX_MODEL_CHARS: usize = 128;
const MAX_HANDOFF_PATHS: usize = 8;

const ALLOWED_EFFORTS: &[&str] = &["off", "low", "medium", "high", "max"];

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedHandoffRequest {
    pub target: String,
    pub prompt: String,
    pub provider: Option<String>,
    pub model: Option<String>,
    pub effort: Option<String>,
    pub title: Option<String>,
    pub focus: bool,
    pub notify_parent: bool,
    pub paths: Vec<String>,
}

pub fn handoff_tool_definition() -> BuiltinToolDef {
    let mut props = BTreeMap::new();
    props.insert(
        "prompt".to_string(),
        ToolSchema {
            kind: SchemaType::String,
            min_length: Some(1),
            ..Default::default()
        },
    );
    props.insert(
        "target".to_string(),
        ToolSchema {
            kind: SchemaType::String,
            min_length: Some(1),
            ..Default::default()
        },
    );
    props.insert(
        "model".to_string(),
        ToolSchema {
            kind: SchemaType::String,
            min_length: Some(1),
            ..Default::default()
        },
    );
    props.insert(
        "effort".to_string(),
        ToolSchema {
            kind: SchemaType::String,
            min_length: Some(1),
            ..Default::default()
        },
    );
    props.insert(
        "title".to_string(),
        ToolSchema {
            kind: SchemaType::String,
            min_length: Some(1),
            ..Default::default()
        },
    );
    props.insert(
        "focus".to_string(),
        ToolSchema {
            kind: SchemaType::Boolean,
            ..Default::default()
        },
    );
    props.insert(
        "notify_parent".to_string(),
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

    BuiltinToolDef {
        name: HANDOFF_TOOL_NAME,
        wire_definition: json!({
            "name": HANDOFF_TOOL_NAME,
            "description": "Open a visible, interactive Selt terminal tab for an independent or long-running workstream (native Selt agent or external CLI: claude, codex, grok, gemini/agy, muse). Use proactively for multi-layer features with parallelizable branches (2+ independent modules/layers), long-running workstreams that benefit from their own live tab or sibling Plan Board/message coordination (sessions action=\"send\"|\"board_read\"|\"board_post\"), switching models/CLIs, or when the user asks for separate sessions. For quick silent subtasks, prefer spawn_subagent; skip both for trivial 1-2 file edits. Before parallel tabs touch shared APIs/types, publish contracts via sessions(action=\"board_post\", kind=\"contract\", ...) (or inline them verbatim). Pass focus=false and optional paths for parallel workers; notify_parent defaults to true—review touched files and run an integration check once siblings finish.",
            "input_schema": {
                "type": "object",
                "additionalProperties": false,
                "required": ["prompt"],
                "properties": {
                    "prompt": {
                        "type": "string",
                        "minLength": 1,
                        "description": "Self-contained handoff brief (goal, status, files, next steps)."
                    },
                    "target": {
                        "type": "string",
                        "enum": ["agent", "claude", "codex", "grok", "gemini", "agy", "muse"],
                        "description": "Destination agent (default 'agent')."
                    },
                    "model": {
                        "type": "string",
                        "minLength": 1,
                        "description": "Model override ('provider/model' or bare id for agent; CLI id for external)."
                    },
                    "effort": {
                        "type": "string",
                        "enum": ["off", "low", "medium", "high", "max"],
                        "description": "Optional effort (agent/gemini/agy)."
                    },
                    "title": {
                        "type": "string",
                        "minLength": 1,
                        "description": "Optional tab title (max 60 chars)."
                    },
                    "focus": {
                        "type": "boolean",
                        "description": "Focus new tab immediately (default true)."
                    },
                    "notify_parent": {
                        "type": "boolean",
                        "description": "Notify this session automatically when the handed-off session finishes (default true)."
                    },
                    "paths": {
                        "type": "array",
                        "items": { "type": "string", "minLength": 1 },
                        "description": "Optional project-relative file or directory paths (max 8) to claim upfront for the handed-off worker."
                    }
                }
            }
        }),
        schema: ToolSchema {
            kind: SchemaType::Object,
            additional_properties: Some(false),
            required: vec!["prompt".to_string()],
            properties: props,
            ..Default::default()
        },
    }
}

fn is_safe_model_token(raw: &str) -> bool {
    !raw.is_empty()
        && raw.len() <= MAX_MODEL_CHARS
        && !raw.starts_with('-')
        && raw
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | ':' | '/' | '-'))
}

pub fn parse_handoff_request(
    input: &Value,
    current_provider: Option<ProviderId>,
) -> Result<ParsedHandoffRequest, String> {
    let Some(obj) = input.as_object() else {
        return Err("handoff arguments must be a JSON object".to_string());
    };

    let prompt = obj
        .get("prompt")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("");
    if prompt.is_empty() {
        return Err("handoff prompt must not be empty".to_string());
    }
    if prompt.contains('\0') {
        return Err("handoff prompt must not contain NUL bytes".to_string());
    }
    if prompt.chars().count() > MAX_PROMPT_CHARS {
        return Err(format!("handoff prompt exceeds {MAX_PROMPT_CHARS} chars"));
    }

    let raw_target = obj
        .get("target")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("agent")
        .to_ascii_lowercase();
    let target = match raw_target.as_str() {
        "agent" | "selt" | "core" => "agent".to_string(),
        "claude" => "claude".to_string(),
        "codex" => "codex".to_string(),
        "grok" => "grok".to_string(),
        "gemini" | "agy" => "gemini".to_string(),
        "muse" => "muse".to_string(),
        other => {
            return Err(format!(
                "unsupported handoff target '{other}' (expected agent, claude, codex, grok, gemini/agy, or muse)"
            ));
        }
    };

    let (provider, model) = match obj
        .get("model")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        None => (None, None),
        Some(raw) => {
            if !is_safe_model_token(raw) {
                return Err(format!("invalid handoff model identifier '{raw}'"));
            }
            if target == "agent" {
                if let Some((prov_str, model_id)) = raw.split_once('/') {
                    if let Some(prov) = ProviderId::from_id(prov_str.trim()) {
                        let model_id = model_id.trim();
                        if model_id.is_empty() {
                            return Err("handoff model id after '/' must not be empty".to_string());
                        }
                        (Some(prov.as_str().to_string()), Some(model_id.to_string()))
                    } else if current_provider == Some(ProviderId::OpenRouter) {
                        (
                            Some(ProviderId::OpenRouter.as_str().to_string()),
                            Some(raw.to_string()),
                        )
                    } else {
                        return Err(format!("unknown provider '{}' in handoff model", prov_str));
                    }
                } else {
                    (
                        current_provider.map(|p| p.as_str().to_string()),
                        Some(raw.to_string()),
                    )
                }
            } else {
                (None, Some(raw.to_string()))
            }
        }
    };

    let effort = match obj
        .get("effort")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        None => None,
        Some(raw) => {
            let lower = raw.to_ascii_lowercase();
            if !ALLOWED_EFFORTS.contains(&lower.as_str()) {
                return Err(format!(
                    "invalid handoff effort '{raw}' (expected off, low, medium, high, or max)"
                ));
            }
            Some(lower)
        }
    };

    let title = obj
        .get("title")
        .and_then(Value::as_str)
        .map(|s| {
            s.chars()
                .filter(|c| !c.is_control())
                .collect::<String>()
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(" ")
        })
        .filter(|s| !s.is_empty())
        .map(|s| {
            if s.chars().count() <= MAX_TITLE_CHARS {
                s
            } else {
                s.chars().take(MAX_TITLE_CHARS).collect()
            }
        });

    let focus = obj.get("focus").and_then(Value::as_bool).unwrap_or(true);
    let notify_parent = obj
        .get("notify_parent")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    let paths = match obj.get("paths") {
        None => Vec::new(),
        Some(raw_val) => {
            let Some(arr) = raw_val.as_array() else {
                return Err("handoff paths must be an array of strings".to_string());
            };
            if arr.len() > MAX_HANDOFF_PATHS {
                return Err(format!("handoff paths exceeds {MAX_HANDOFF_PATHS} entries"));
            }
            let mut out = Vec::with_capacity(arr.len());
            for item in arr {
                let Some(raw) = item.as_str() else {
                    return Err("handoff paths must be strings".to_string());
                };
                let norm = normalize_claim_path(raw)?;
                if !out.contains(&norm) {
                    out.push(norm);
                }
            }
            out
        }
    };

    Ok(ParsedHandoffRequest {
        target,
        prompt: prompt.to_string(),
        provider,
        model,
        effort,
        title,
        focus,
        notify_parent,
        paths,
    })
}

pub(crate) fn verify_provider_credentials(
    target_provider: Option<&str>,
    current_provider: Option<ProviderId>,
) -> Result<(), String> {
    let Some(prov_str) = target_provider else {
        return Ok(());
    };
    let Some(prov) = ProviderId::from_id(prov_str) else {
        return Err(format!("unknown provider '{prov_str}'"));
    };
    if current_provider == Some(prov) {
        return Ok(());
    }
    let Some(auth_path) = default_auth_path() else {
        return Ok(());
    };
    let store = AuthStore::new(auth_path);
    store
        .resolve_or_refresh_credential(prov, |k| std::env::var(k).ok(), false)
        .map(|_| ())
        .map_err(|_| {
            format!(
                "no credentials configured for provider '{}' (configure it in Settings → Auth or /login first)",
                prov.as_str()
            )
        })
}

fn approval_summary(req: &ParsedHandoffRequest) -> String {
    let mut parts = vec![req.target.clone()];
    match (&req.provider, &req.model) {
        (Some(p), Some(m)) => parts.push(format!("{p}/{m}")),
        (None, Some(m)) => parts.push(m.clone()),
        _ => {}
    }
    if let Some(ref eff) = req.effort {
        parts.push(format!("effort={eff}"));
    }
    if let Some(ref title) = req.title {
        parts.push(format!("\"{title}\""));
    }
    parts.join(" · ")
}

pub fn run_handoff(ctx: &ToolContext, input: &Value) -> ToolExecResult {
    run_handoff_with_target(ctx, input, discover_cli_target())
}

fn run_handoff_with_target(
    ctx: &ToolContext,
    input: &Value,
    cli_target: Option<CliDiscoveryTarget>,
) -> ToolExecResult {
    if ctx.cancel.load(Ordering::Relaxed) {
        return ToolExecResult::err("error: handoff cancelled");
    }
    let req = match parse_handoff_request(input, ctx.provider) {
        Ok(r) => r,
        Err(err) => return ToolExecResult::refused(format!("error: {err}")),
    };

    if req.target == "agent"
        && let Err(err) = verify_provider_credentials(req.provider.as_deref(), ctx.provider)
    {
        return ToolExecResult::refused(format!("error: {err}"));
    }

    if ctx.permission_mode != AgentPermissionMode::Always {
        let summary = approval_summary(&req);
        let approved = match ctx.approve_bash.as_ref() {
            Some(hook) => hook(
                &format!("handoff {summary}"),
                "opens a new terminal session and runs the handoff prompt",
            ),
            None => false,
        };
        if !approved {
            return ToolExecResult::refused(format!("error: handoff ({summary}) was not approved"));
        }
    }

    let Some(target) = cli_target else {
        return ToolExecResult::err(
            "error: handoff requires the Selt desktop app (SELT_CLI_SOCK is unavailable; use spawn_subagent for background delegation)",
        );
    };

    let env_tid = std::env::var("SELT_TERMINAL_ID")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());

    let effective_prompt = if req.target == "agent" {
        if let Some(ref sid) = ctx.current_session_id
            && !req.prompt.contains(sid)
        {
            if req.notify_parent {
                format!(
                    "{}\n\n[Handoff from session {sid} — use sessions(action=\"read\"|\"send\", session_id=\"{sid}\") to coordinate with the parent, or sessions(action=\"board_read\"|\"board_post\") to share contracts/notes with sibling sessions on the Plan Board. Your final response will automatically be reported back to session {sid} when you finish.]",
                    req.prompt
                )
            } else {
                format!(
                    "{}\n\n[Handoff from session {sid} — use sessions(action=\"read\", session_id=\"{sid}\") for earlier context, sessions(action=\"send\", session_id=\"{sid}\", message=\"...\") to message it, or sessions(action=\"board_read\"|\"board_post\") to share contracts/notes with sibling sessions on the Plan Board.]",
                    req.prompt
                )
            }
        } else {
            req.prompt.clone()
        }
    } else if let Some(ref parent_ref) = env_tid.as_ref().or(ctx.current_session_id.as_ref())
        && !req.prompt.contains(parent_ref.as_str())
    {
        let target_flag = if let Some(ref tid) = env_tid {
            format!("--terminal {tid}")
        } else {
            format!("--session {parent_ref}")
        };
        let parent_desc = match (&env_tid, &ctx.current_session_id) {
            (Some(tid), Some(sid)) => format!("terminal {tid} (session {sid})"),
            (Some(tid), None) => format!("terminal {tid}"),
            (None, Some(sid)) => format!("session {sid}"),
            (None, None) => unreachable!(),
        };
        if req.notify_parent {
            format!(
                "{}\n\n[Handoff from Selt {parent_desc} — coordinate via Selt MCP tools (`sessions_read`/`sessions_send`/`board_read`/`board_post`) or CLI (`selt sessions send {target_flag} \"...\"`, `selt board read|post`). Your final response will automatically be reported back when you finish.]",
                req.prompt
            )
        } else {
            format!(
                "{}\n\n[Handoff from Selt {parent_desc} — coordinate via Selt MCP tools (`sessions_read`/`sessions_send`/`board_read`/`board_post`) or CLI (`selt sessions send {target_flag} \"...\"`, `selt board read|post`).]",
                req.prompt
            )
        }
    } else {
        req.prompt.clone()
    };

    let mut cmd = json!({
        "type": "handoff",
        "target": req.target,
        "prompt": effective_prompt,
        "focus": req.focus,
        "notifyParent": req.notify_parent,
        "cwd": ctx.cwd.to_string_lossy().to_string(),
    });
    if let Some(obj) = cmd.as_object_mut() {
        if let Some(p) = &req.provider {
            obj.insert("provider".into(), json!(p));
        }
        if let Some(m) = &req.model {
            obj.insert("model".into(), json!(m));
        }
        if let Some(e) = &req.effort {
            obj.insert("effort".into(), json!(e));
        }
        if let Some(t) = &req.title {
            obj.insert("title".into(), json!(t));
        }
        if !req.paths.is_empty() {
            obj.insert("paths".into(), json!(req.paths));
        }
        if let Some(sid) = &ctx.current_session_id {
            obj.insert("sourceSessionId".into(), json!(sid));
        }
        if let Some(tid) = env_tid {
            obj.insert("terminalId".into(), json!(tid));
        }
        if let Some(pkey) = std::env::var("SELT_PROJECT_KEY")
            .ok()
            .filter(|s| !s.trim().is_empty())
        {
            obj.insert("projectKey".into(), json!(pkey.trim()));
        }
    }

    match send_cli_request(&target, &cmd, HANDOFF_REQUEST_TIMEOUT) {
        Ok(resp) if resp.ok => {
            let msg = resp
                .message
                .unwrap_or_else(|| format!("Handed off to {}", req.target));
            let details = resp
                .data
                .map(|d| format!("\n{}", serde_json::to_string(&d).unwrap_or_default()))
                .unwrap_or_default();
            let suffix = if req.notify_parent {
                "The new session has been started and will automatically notify this session when it finishes. You can launch more sessions in parallel or conclude this turn and wait for completion notifications."
            } else {
                "The new session has been started; summarize the handoff briefly for the user and conclude this turn."
            };
            ToolExecResult::ok(format!("{msg}{details}\n{suffix}"))
        }
        Ok(resp) => {
            let err = resp
                .error
                .or(resp.message)
                .unwrap_or_else(|| format!("handoff failed (exit {})", resp.exit_code));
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

    use selt_shared::permissions::ProjectPermissionRules;

    use crate::tool_eligibility::{
        SessionToolScope, plan_turn_rejects_tool, read_only_rejects_tool, session_omits_tool,
    };

    #[test]
    fn parse_handoff_validates_targets_models_effort_and_eligibility() {
        assert!(plan_turn_rejects_tool(HANDOFF_TOOL_NAME));
        assert!(read_only_rejects_tool(HANDOFF_TOOL_NAME));
        assert!(session_omits_tool(
            HANDOFF_TOOL_NAME,
            SessionToolScope {
                worldline_candidate: true,
                subagent_tools_visible: true,
            }
        ));
        assert!(session_omits_tool(
            HANDOFF_TOOL_NAME,
            SessionToolScope {
                worldline_candidate: false,
                subagent_tools_visible: false,
            }
        ));
        assert!(!session_omits_tool(
            HANDOFF_TOOL_NAME,
            SessionToolScope {
                worldline_candidate: false,
                subagent_tools_visible: true,
            }
        ));

        let native = parse_handoff_request(
            &json!({
                "prompt": "Continue migrating settings",
                "target": "agent",
                "model": "openai/gpt-5.4",
                "effort": "high",
                "title": "Settings migration"
            }),
            Some(ProviderId::Anthropic),
        )
        .unwrap();
        assert_eq!(native.target, "agent");
        assert_eq!(native.provider.as_deref(), Some("openai"));
        assert_eq!(native.model.as_deref(), Some("gpt-5.4"));
        assert_eq!(native.effort.as_deref(), Some("high"));
        assert_eq!(native.title.as_deref(), Some("Settings migration"));
        assert!(native.focus);
        assert!(native.notify_parent);

        let agy = parse_handoff_request(
            &json!({
                "prompt": "Review UI",
                "target": "agy",
                "focus": false,
                "notify_parent": false
            }),
            Some(ProviderId::Anthropic),
        )
        .unwrap();
        assert_eq!(agy.target, "gemini");
        assert!(!agy.focus);
        assert!(!agy.notify_parent);

        assert!(parse_handoff_request(&json!({ "prompt": "   " }), None).is_err());
        assert!(parse_handoff_request(&json!({ "prompt": "hi", "target": "vim" }), None).is_err());
        assert!(
            parse_handoff_request(
                &json!({ "prompt": "hi", "target": "claude", "model": "--bad" }),
                None
            )
            .is_err()
        );
        assert!(
            parse_handoff_request(
                &json!({ "prompt": "hi", "effort": "ultra" }),
                Some(ProviderId::Anthropic)
            )
            .is_err()
        );
    }

    #[test]
    fn handoff_respects_permission_mode_and_approval_hook() {
        let seen = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let seen_clone = Arc::clone(&seen);
        let ctx_deny = ToolContext {
            cwd: std::env::temp_dir(),
            allow_paths: BTreeSet::new(),
            protected_paths: BTreeSet::new(),
            skills: Vec::new(),
            permission_mode: AgentPermissionMode::Ask,
            permission_rules: ProjectPermissionRules::default(),
            cancel: Arc::new(AtomicBool::new(false)),
            approve_bash: Some(Arc::new(move |cmd, _reason| {
                seen_clone.lock().unwrap().push(cmd.to_string());
                false
            })),
            subagent_claims_ctx: None,
            sessions_root: None,
            current_session_id: Some("core-src-1".into()),
            provider: Some(ProviderId::Anthropic),
            worldline_candidate: false,
            project_key: None,
            memory_root: None,
        };
        let res = run_handoff(
            &ctx_deny,
            &json!({ "prompt": "Take over tests", "target": "claude" }),
        );
        assert!(res.is_error && !res.executed);
        assert!(res.content.contains("not approved"));
        let recorded = seen.lock().unwrap();
        assert_eq!(recorded.len(), 1);
        assert!(recorded[0].starts_with("handoff claude"));
    }

    #[cfg(unix)]
    #[test]
    fn handoff_sends_authenticated_ipc_and_injects_source_session_hint() {
        use std::io::{BufRead, BufReader, Write};
        use std::os::unix::net::UnixListener;

        let short_id = &uuid::Uuid::new_v4().simple().to_string()[..8];
        let sock_path = std::path::PathBuf::from(format!("/tmp/selt-ho-{short_id}.sock"));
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
                "message": "Opened new Selt agent session (term-9)",
                "data": {
                    "target": "agent",
                    "terminalId": "term-9",
                    "sessionId": "core-new-9",
                    "focused": true
                }
            });
            writeln!(stream, "{resp}").unwrap();
            let _ = stream.flush();
            envelope
        });

        let ctx = ToolContext {
            cwd: std::env::temp_dir(),
            allow_paths: BTreeSet::new(),
            protected_paths: BTreeSet::new(),
            skills: Vec::new(),
            permission_mode: AgentPermissionMode::Always,
            permission_rules: ProjectPermissionRules::default(),
            cancel: Arc::new(AtomicBool::new(false)),
            approve_bash: None,
            subagent_claims_ctx: None,
            sessions_root: None,
            current_session_id: Some("core-origin-42".into()),
            provider: Some(ProviderId::Anthropic),
            worldline_candidate: false,
            project_key: None,
            memory_root: None,
        };
        let target = CliDiscoveryTarget {
            socket_path: sock_path.clone(),
            token: "tok-handoff-1".into(),
        };
        let res = run_handoff_with_target(
            &ctx,
            &json!({
                "prompt": "Finish writing unit tests for auth.rs",
                "target": "agent",
                "model": "claude-opus-4-6",
                "effort": "high",
                "title": "Auth tests"
            }),
            Some(target),
        );
        assert!(!res.is_error, "handoff failed: {}", res.content);
        let received = server.join().unwrap();
        let _ = std::fs::remove_file(&sock_path);
        assert!(res.content.contains("term-9"));
        assert!(res.content.contains("core-new-9"));
        assert_eq!(received["token"], "tok-handoff-1");
        assert_eq!(received["command"]["type"], "handoff");
        assert_eq!(received["command"]["target"], "agent");
        assert_eq!(received["command"]["provider"], "anthropic");
        assert_eq!(received["command"]["model"], "claude-opus-4-6");
        assert_eq!(received["command"]["effort"], "high");
        assert_eq!(received["command"]["title"], "Auth tests");
        assert_eq!(received["command"]["focus"], true);
        assert_eq!(received["command"]["notifyParent"], true);
        assert_eq!(received["command"]["sourceSessionId"], "core-origin-42");
        let sent_prompt = received["command"]["prompt"].as_str().unwrap();
        assert!(sent_prompt.contains("Finish writing unit tests for auth.rs"));
        assert!(sent_prompt.contains("core-origin-42"));
        assert!(
            sent_prompt
                .contains("sessions(action=\"read\"|\"send\", session_id=\"core-origin-42\")")
        );
        assert!(sent_prompt.contains("sessions(action=\"board_read\"|\"board_post\")"));
        assert!(sent_prompt.contains("automatically be reported back to session core-origin-42"));
        assert!(
            res.content
                .contains("automatically notify this session when it finishes")
        );
    }

    #[cfg(unix)]
    #[test]
    fn handoff_with_notify_parent_false_sends_flag_and_omits_auto_report_hint() {
        use std::io::{BufRead, BufReader, Write};
        use std::os::unix::net::UnixListener;

        let short_id = &uuid::Uuid::new_v4().simple().to_string()[..8];
        let sock_path = std::path::PathBuf::from(format!("/tmp/selt-ho-np-{short_id}.sock"));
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
                "message": "Opened new Selt agent session (term-10)"
            });
            writeln!(stream, "{resp}").unwrap();
            let _ = stream.flush();
            envelope
        });

        let ctx = ToolContext {
            cwd: std::env::temp_dir(),
            allow_paths: BTreeSet::new(),
            protected_paths: BTreeSet::new(),
            skills: Vec::new(),
            permission_mode: AgentPermissionMode::Always,
            permission_rules: ProjectPermissionRules::default(),
            cancel: Arc::new(AtomicBool::new(false)),
            approve_bash: None,
            subagent_claims_ctx: None,
            sessions_root: None,
            current_session_id: Some("core-origin-99".into()),
            provider: Some(ProviderId::Anthropic),
            worldline_candidate: false,
            project_key: None,
            memory_root: None,
        };
        let target = CliDiscoveryTarget {
            socket_path: sock_path.clone(),
            token: "tok-handoff-2".into(),
        };
        let res = run_handoff_with_target(
            &ctx,
            &json!({
                "prompt": "Explore architecture options",
                "target": "agent",
                "notify_parent": false
            }),
            Some(target),
        );
        assert!(!res.is_error, "handoff failed: {}", res.content);
        let received = server.join().unwrap();
        let _ = std::fs::remove_file(&sock_path);
        assert_eq!(received["command"]["notifyParent"], false);
        let sent_prompt = received["command"]["prompt"].as_str().unwrap();
        assert!(sent_prompt.contains("sessions(action=\"send\""));
        assert!(!sent_prompt.contains("automatically be reported back"));
        assert!(
            res.content
                .contains("summarize the handoff briefly for the user and conclude this turn.")
        );
    }

    #[cfg(unix)]
    #[test]
    fn handoff_validates_normalizes_and_forwards_paths() {
        use std::io::{BufRead, BufReader, Write};
        use std::os::unix::net::UnixListener;

        let parsed = parse_handoff_request(
            &json!({
                "prompt": "Implement API slice",
                "target": "agent",
                "focus": false,
                "paths": ["./src/api.rs", "src\\api.rs", "crates/core/"]
            }),
            Some(ProviderId::Anthropic),
        )
        .unwrap();
        assert!(!parsed.focus);
        assert_eq!(parsed.paths, vec!["src/api.rs", "crates/core"]);

        // Rejects non-array, non-string, invalid traversal, and >8 entries.
        assert!(
            parse_handoff_request(&json!({ "prompt": "x", "paths": "src/a.rs" }), None).is_err()
        );
        assert!(parse_handoff_request(&json!({ "prompt": "x", "paths": [123] }), None).is_err());
        assert!(
            parse_handoff_request(&json!({ "prompt": "x", "paths": ["../escape.rs"] }), None)
                .is_err()
        );
        let too_many: Vec<String> = (0..9).map(|i| format!("src/f{i}.rs")).collect();
        assert!(parse_handoff_request(&json!({ "prompt": "x", "paths": too_many }), None).is_err());

        let short_id = &uuid::Uuid::new_v4().simple().to_string()[..8];
        let sock_path = std::path::PathBuf::from(format!("/tmp/selt-ho-paths-{short_id}.sock"));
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
                "message": "Opened new Selt agent session (term-11)"
            });
            writeln!(stream, "{resp}").unwrap();
            let _ = stream.flush();
            envelope
        });

        let ctx = ToolContext {
            cwd: std::env::temp_dir(),
            allow_paths: BTreeSet::new(),
            protected_paths: BTreeSet::new(),
            skills: Vec::new(),
            permission_mode: AgentPermissionMode::Always,
            permission_rules: ProjectPermissionRules::default(),
            cancel: Arc::new(AtomicBool::new(false)),
            approve_bash: None,
            subagent_claims_ctx: None,
            sessions_root: None,
            current_session_id: Some("core-origin-55".into()),
            provider: Some(ProviderId::Anthropic),
            worldline_candidate: false,
            project_key: None,
            memory_root: None,
        };
        let target = CliDiscoveryTarget {
            socket_path: sock_path.clone(),
            token: "tok-handoff-3".into(),
        };
        let res = run_handoff_with_target(
            &ctx,
            &json!({
                "prompt": "Work on backend slice",
                "target": "agent",
                "focus": false,
                "paths": ["./src/api.rs", "src/models/"]
            }),
            Some(target),
        );
        assert!(!res.is_error, "handoff failed: {}", res.content);
        let received = server.join().unwrap();
        let _ = std::fs::remove_file(&sock_path);
        assert_eq!(received["command"]["focus"], false);
        assert_eq!(
            received["command"]["paths"],
            json!(["src/api.rs", "src/models"])
        );
    }

    #[cfg(unix)]
    #[test]
    fn handoff_to_external_cli_appends_parent_coordination_footer() {
        use std::io::{BufRead, BufReader, Write};
        use std::os::unix::net::UnixListener;

        let short_id = &uuid::Uuid::new_v4().simple().to_string()[..8];
        let sock_path = std::path::PathBuf::from(format!("/tmp/selt-ho-ext-{short_id}.sock"));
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
                "message": "Handed off to Claude (term-12)"
            });
            writeln!(stream, "{resp}").unwrap();
            let _ = stream.flush();
            envelope
        });

        let ctx = ToolContext {
            cwd: std::env::temp_dir(),
            allow_paths: BTreeSet::new(),
            protected_paths: BTreeSet::new(),
            skills: Vec::new(),
            permission_mode: AgentPermissionMode::Always,
            permission_rules: ProjectPermissionRules::default(),
            cancel: Arc::new(AtomicBool::new(false)),
            approve_bash: None,
            subagent_claims_ctx: None,
            sessions_root: None,
            current_session_id: Some("core-origin-77".into()),
            provider: Some(ProviderId::Anthropic),
            worldline_candidate: false,
            project_key: None,
            memory_root: None,
        };
        let target = CliDiscoveryTarget {
            socket_path: sock_path.clone(),
            token: "tok-ext".into(),
        };
        let res = run_handoff_with_target(
            &ctx,
            &json!({
                "target": "claude",
                "prompt": "Audit the external CLI bridge",
                "notify_parent": true
            }),
            Some(target),
        );
        assert!(!res.is_error, "handoff failed: {}", res.content);
        let received = server.join().unwrap();
        let _ = std::fs::remove_file(&sock_path);
        let sent_prompt = received["command"]["prompt"].as_str().unwrap();
        assert!(sent_prompt.contains("core-origin-77"));
        assert!(sent_prompt.contains("selt sessions send"));
        assert!(sent_prompt.contains("automatically be reported back"));
    }
}
