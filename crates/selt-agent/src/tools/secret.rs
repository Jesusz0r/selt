//! Model-facing `secret` tool for blind secret capture, storage, and injection.
//!
//! Raw secret values never leave Selt desktop's RAM-only `SecretVault`. This tool
//! sends requests over the authenticated `SELT_CLI_SOCK` IPC socket and receives
//! only opaque handles (`sec_<8hex>` / `{{secret:sec_<8hex>}}`), safe metadata,
//! or redacted command output.

use std::collections::BTreeMap;
use std::sync::atomic::Ordering;
use std::time::Duration;

use selt_shared::permissions::AgentPermissionMode;
use serde_json::{Map, Value, json};

use crate::tool_dispatch::{SchemaType, ToolSchema};
use crate::tools::preview::{
    CliDiscoveryTarget, discover_cli_target, is_external_origin_allowed, preflight_preview_status,
    record_origin_approved_for_session, send_cli_request_with_cancel,
};
use crate::tools::{BuiltinToolDef, ToolContext, ToolExecResult};

pub const SECRET_TOOL_NAME: &str = "secret";

const DEFAULT_TIMEOUT: Duration = Duration::from_secs(30);
const MAX_EXEC_TIMEOUT_S: u64 = 300;
const ALLOWED_ACTIONS: &[&str] = &[
    "list",
    "capture_preview",
    "capture_clipboard",
    "capture_env",
    "fill_preview",
    "set_env",
    "write_file",
    "replace_in_file",
    "save_provider_key",
    "exec",
    "copy_to_clipboard",
    "delete",
    "clear",
];

pub fn secret_tool_definition() -> BuiltinToolDef {
    let mut props = BTreeMap::new();
    for k in [
        "action",
        "handle",
        "label",
        "selector",
        "property",
        "preview_id",
        "expected_origin",
        "mode",
        "file",
        "key",
        "content",
        "target",
        "replacement",
        "provider",
        "command",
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
        "clear_clipboard".to_string(),
        ToolSchema {
            kind: SchemaType::Boolean,
            ..Default::default()
        },
    );
    props.insert(
        "replace_all".to_string(),
        ToolSchema {
            kind: SchemaType::Boolean,
            ..Default::default()
        },
    );
    props.insert(
        "env".to_string(),
        ToolSchema {
            kind: SchemaType::Object,
            additional_properties: Some(true),
            ..Default::default()
        },
    );
    props.insert(
        "timeout_s".to_string(),
        ToolSchema {
            kind: SchemaType::Integer,
            minimum: Some(1.0),
            maximum: Some(MAX_EXEC_TIMEOUT_S as f64),
            ..Default::default()
        },
    );

    BuiltinToolDef {
        name: SECRET_TOOL_NAME,
        wire_definition: json!({
            "name": SECRET_TOOL_NAME,
            "description": "Blindly capture, store in Selt's RAM-only vault, and use ANY secret (API keys, auth tokens, passwords, webhook signing secrets, database URLs, PEM/private keys, OAuth client secrets, etc.) from ANY website, clipboard, or .env file WITHOUT ever reading its raw value into conversation context. Workflow: (1) Capture blindly with action='capture_preview' (from any Web Preview DOM selector), action='capture_clipboard' (immediately after clicking any page's Copy button — stores in RAM and clears the OS clipboard), or action='capture_env' (reads a variable from a project .env file directly into RAM). Do NOT call `preview get`, `read_file`, or screenshot a revealed secret. (2) Use the returned opaque handle ('sec_xxxxxxxx' or '{{secret:sec_xxxxxxxx}}') anywhere: action='fill_preview' (or `preview fill`/`type` with '{{secret:sec_...}}'), action='set_env' (upsert into any .env file, mode 0600), action='write_file' (write any file such as .npmrc, config.json, *.pem, *.toml with '{{secret:sec_...}}' tokens, mode 0600), action='replace_in_file' (replace a placeholder in any file with '{{secret:sec_...}}'), action='exec' (run any CLI/command with secrets injected as env vars and stdout/stderr scrubbed), action='save_provider_key' (save into Selt's auth.json), or action='copy_to_clipboard'.",
            "input_schema": {
                "type": "object",
                "additionalProperties": false,
                "required": ["action"],
                "properties": {
                    "action": {
                        "type": "string",
                        "enum": [
                            "list",
                            "capture_preview",
                            "capture_clipboard",
                            "capture_env",
                            "fill_preview",
                            "set_env",
                            "write_file",
                            "replace_in_file",
                            "save_provider_key",
                            "exec",
                            "copy_to_clipboard",
                            "delete",
                            "clear"
                        ],
                        "description": "Blind secret operation to perform."
                    },
                    "handle": {
                        "type": "string",
                        "minLength": 1,
                        "description": "Opaque secret handle ('sec_xxxxxxxx' or '{{secret:sec_xxxxxxxx}}')."
                    },
                    "label": {
                        "type": "string",
                        "minLength": 1,
                        "description": "Human-readable label for captured secret (e.g. 'API key', 'Database URL', 'Signing secret')."
                    },
                    "selector": {
                        "type": "string",
                        "minLength": 1,
                        "description": "CSS selector or snapshot @ref for capture_preview or fill_preview."
                    },
                    "property": {
                        "type": "string",
                        "enum": ["value", "text"],
                        "description": "For capture_preview: DOM property to read (omit to auto-try input value then text)."
                    },
                    "preview_id": {
                        "type": "string",
                        "minLength": 1,
                        "description": "Optional Web Preview tab ID."
                    },
                    "expected_origin": {
                        "type": "string",
                        "minLength": 1,
                        "description": "Optional origin check for preview operations."
                    },
                    "mode": {
                        "type": "string",
                        "enum": ["fill", "type"],
                        "description": "For fill_preview: 'fill' (default) or 'type'."
                    },
                    "clear_clipboard": {
                        "type": "boolean",
                        "description": "For capture_clipboard: clear the system clipboard immediately after capturing (default true)."
                    },
                    "file": {
                        "type": "string",
                        "minLength": 1,
                        "description": "Project-relative file path for set_env/capture_env (default '.env'), write_file, or replace_in_file."
                    },
                    "key": {
                        "type": "string",
                        "minLength": 1,
                        "description": "For set_env / capture_env: environment variable name."
                    },
                    "content": {
                        "type": "string",
                        "minLength": 1,
                        "description": "For write_file: full file template containing one or more '{{secret:sec_xxxxxxxx}}' tokens."
                    },
                    "target": {
                        "type": "string",
                        "minLength": 1,
                        "description": "For replace_in_file: exact placeholder string to replace inside 'file'."
                    },
                    "replacement": {
                        "type": "string",
                        "minLength": 1,
                        "description": "For replace_in_file: replacement text containing one or more '{{secret:sec_xxxxxxxx}}' tokens."
                    },
                    "replace_all": {
                        "type": "boolean",
                        "description": "For replace_in_file: replace every occurrence of target (default false; fails if target matches more than once)."
                    },
                    "provider": {
                        "type": "string",
                        "minLength": 1,
                        "description": "For save_provider_key: Selt LLM provider id."
                    },
                    "command": {
                        "type": "string",
                        "minLength": 1,
                        "description": "For exec: shell command to run with secrets injected as environment variables (reference them as $VAR_NAME)."
                    },
                    "env": {
                        "type": "object",
                        "additionalProperties": { "type": "string" },
                        "description": "For exec: map of ENV_VAR_NAME -> secret handle (e.g. {\"API_TOKEN\": \"sec_7f9a2b4c\"})."
                    },
                    "timeout_s": {
                        "type": "integer",
                        "minimum": 1,
                        "maximum": 300,
                        "description": "For exec: command timeout in seconds (default 60, max 300)."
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

pub fn build_secret_cli_payload(
    input: &Value,
    cwd: &std::path::Path,
) -> Result<(String, Value, Duration), String> {
    let Some(obj) = input.as_object() else {
        return Err("secret arguments must be a JSON object".into());
    };
    let action = obj
        .get("action")
        .and_then(Value::as_str)
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "secret requires 'action'".to_string())?;
    if !ALLOWED_ACTIONS.contains(&action.as_str()) {
        return Err(format!("unsupported secret action '{action}'"));
    }

    let mut payload = Map::new();
    payload.insert("type".into(), json!("secret"));
    payload.insert("action".into(), json!(action));
    payload.insert("cwd".into(), json!(cwd.to_string_lossy()));
    if let Ok(tid) = std::env::var("SELT_TERMINAL_ID") {
        let trimmed = tid.trim();
        if !trimmed.is_empty() {
            payload.insert("terminalId".into(), json!(trimmed));
        }
    }

    let mut timeout = DEFAULT_TIMEOUT;
    match action.as_str() {
        "list" | "clear" => {}
        "capture_preview" => {
            let selector = req_str(obj, "selector", "capture_preview")?;
            payload.insert("selector".into(), json!(selector));
            copy_opt_str(obj, &mut payload, "label", "label");
            copy_opt_str(obj, &mut payload, "property", "property");
            copy_opt_str(obj, &mut payload, "preview_id", "previewId");
            copy_opt_str(obj, &mut payload, "expected_origin", "expectedOrigin");
        }
        "capture_clipboard" => {
            copy_opt_str(obj, &mut payload, "label", "label");
            if let Some(clear) = obj.get("clear_clipboard").and_then(Value::as_bool) {
                payload.insert("clearClipboard".into(), json!(clear));
            }
        }
        "capture_env" => {
            payload.insert("key".into(), json!(req_str(obj, "key", "capture_env")?));
            copy_opt_str(obj, &mut payload, "file", "file");
            copy_opt_str(obj, &mut payload, "label", "label");
        }
        "write_file" => {
            payload.insert("file".into(), json!(req_str(obj, "file", "write_file")?));
            let content = obj
                .get("content")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| "secret write_file requires non-empty 'content'".to_string())?;
            payload.insert("content".into(), json!(content));
        }
        "replace_in_file" => {
            payload.insert(
                "file".into(),
                json!(req_str(obj, "file", "replace_in_file")?),
            );
            let target = obj
                .get("target")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| "secret replace_in_file requires non-empty 'target'".to_string())?;
            let replacement = obj
                .get("replacement")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| {
                    "secret replace_in_file requires non-empty 'replacement'".to_string()
                })?;
            payload.insert("target".into(), json!(target));
            payload.insert("replacement".into(), json!(replacement));
            if let Some(all) = obj.get("replace_all").and_then(Value::as_bool) {
                payload.insert("replaceAll".into(), json!(all));
            }
        }
        "fill_preview" => {
            payload.insert(
                "handle".into(),
                json!(req_str(obj, "handle", "fill_preview")?),
            );
            payload.insert(
                "selector".into(),
                json!(req_str(obj, "selector", "fill_preview")?),
            );
            copy_opt_str(obj, &mut payload, "mode", "mode");
            copy_opt_str(obj, &mut payload, "preview_id", "previewId");
            copy_opt_str(obj, &mut payload, "expected_origin", "expectedOrigin");
        }
        "set_env" => {
            payload.insert("handle".into(), json!(req_str(obj, "handle", "set_env")?));
            payload.insert("key".into(), json!(req_str(obj, "key", "set_env")?));
            copy_opt_str(obj, &mut payload, "file", "file");
        }
        "save_provider_key" => {
            payload.insert(
                "handle".into(),
                json!(req_str(obj, "handle", "save_provider_key")?),
            );
            payload.insert(
                "provider".into(),
                json!(req_str(obj, "provider", "save_provider_key")?),
            );
        }
        "exec" => {
            let command = req_str(obj, "command", "exec")?;
            let Some(env_map) = obj.get("env").and_then(Value::as_object) else {
                return Err("secret exec requires 'env' object mapping ENV_VAR -> handle".into());
            };
            if env_map.is_empty() {
                return Err("secret exec 'env' must contain at least one entry".into());
            }
            for (k, v) in env_map {
                if k.trim().is_empty() {
                    return Err("secret exec env variable name must not be empty".into());
                }
                if v.as_str().map(str::trim).unwrap_or("").is_empty() {
                    return Err(format!(
                        "secret exec handle for '{k}' must be a non-empty string"
                    ));
                }
            }
            payload.insert("command".into(), json!(command));
            payload.insert("env".into(), Value::Object(env_map.clone()));
            let timeout_s = obj
                .get("timeout_s")
                .and_then(Value::as_u64)
                .unwrap_or(60)
                .clamp(1, MAX_EXEC_TIMEOUT_S);
            payload.insert("timeoutS".into(), json!(timeout_s));
            timeout = Duration::from_secs(timeout_s + 20);
        }
        "copy_to_clipboard" | "delete" => {
            payload.insert("handle".into(), json!(req_str(obj, "handle", &action)?));
        }
        _ => {}
    }

    Ok((action, Value::Object(payload), timeout))
}

fn req_str<'a>(obj: &'a Map<String, Value>, key: &str, action: &str) -> Result<&'a str, String> {
    obj.get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| format!("secret {action} requires non-empty '{key}'"))
}

fn copy_opt_str(src: &Map<String, Value>, dst: &mut Map<String, Value>, from: &str, to: &str) {
    if let Some(s) = src
        .get(from)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        dst.insert(to.to_string(), json!(s));
    }
}

fn approval_summary(action: &str, payload: &Value) -> Option<(String, &'static str)> {
    match action {
        "list" | "delete" | "clear" => None,
        "capture_preview" => {
            let sel = payload
                .get("selector")
                .and_then(Value::as_str)
                .unwrap_or("?");
            let label = payload
                .get("label")
                .and_then(Value::as_str)
                .unwrap_or("secret");
            let origin_suffix = payload
                .get("expectedOrigin")
                .and_then(Value::as_str)
                .filter(|o| !o.trim().is_empty())
                .map(|o| format!(" on {o}"))
                .unwrap_or_default();
            Some((
                format!("capture_preview '{label}' from {sel}{origin_suffix}"),
                "captures a secret from Web Preview into Selt's RAM vault without exposing it to the model",
            ))
        }
        "capture_clipboard" => {
            let label = payload
                .get("label")
                .and_then(Value::as_str)
                .unwrap_or("secret");
            let keep_clipboard =
                payload.get("clearClipboard").and_then(Value::as_bool) == Some(false);
            if keep_clipboard {
                Some((
                    format!("capture_clipboard '{label}' (clear_clipboard=false)"),
                    "reads the system clipboard into Selt's RAM vault without exposing it to the model (WARNING: clipboard will NOT be cleared after capture)",
                ))
            } else {
                Some((
                    format!("capture_clipboard '{label}'"),
                    "reads the system clipboard into Selt's RAM vault without exposing it to the model",
                ))
            }
        }
        "capture_env" => {
            let k = payload.get("key").and_then(Value::as_str).unwrap_or("?");
            let f = payload
                .get("file")
                .and_then(Value::as_str)
                .unwrap_or(".env");
            Some((
                format!("capture_env {k} from {f}"),
                "loads an env secret into Selt's RAM vault without exposing it to the model",
            ))
        }
        "write_file" => {
            let f = payload.get("file").and_then(Value::as_str).unwrap_or("?");
            Some((
                format!("write_file {f}"),
                "writes a project file containing vaulted secret handles (mode 0600)",
            ))
        }
        "replace_in_file" => {
            let f = payload.get("file").and_then(Value::as_str).unwrap_or("?");
            Some((
                format!("replace_in_file {f}"),
                "injects vaulted secret handles into a project file (mode 0600)",
            ))
        }
        "fill_preview" => {
            let h = payload.get("handle").and_then(Value::as_str).unwrap_or("?");
            let sel = payload
                .get("selector")
                .and_then(Value::as_str)
                .unwrap_or("?");
            let origin_suffix = payload
                .get("expectedOrigin")
                .and_then(Value::as_str)
                .filter(|o| !o.trim().is_empty())
                .map(|o| format!(" on {o}"))
                .unwrap_or_default();
            Some((
                format!("fill_preview {h} -> {sel}{origin_suffix}"),
                "injects a vaulted secret into a Web Preview input",
            ))
        }
        "set_env" => {
            let h = payload.get("handle").and_then(Value::as_str).unwrap_or("?");
            let k = payload.get("key").and_then(Value::as_str).unwrap_or("?");
            let f = payload
                .get("file")
                .and_then(Value::as_str)
                .unwrap_or(".env");
            Some((
                format!("set_env {k}={h} in {f}"),
                "writes a vaulted secret into a project .env file (mode 0600)",
            ))
        }
        "save_provider_key" => {
            let h = payload.get("handle").and_then(Value::as_str).unwrap_or("?");
            let p = payload
                .get("provider")
                .and_then(Value::as_str)
                .unwrap_or("?");
            Some((
                format!("save_provider_key {p} <- {h}"),
                "saves a vaulted secret into ~/.selt/agent/auth.json (mode 0600)",
            ))
        }
        "exec" => {
            let cmd = payload
                .get("command")
                .and_then(Value::as_str)
                .unwrap_or("?");
            let vars: Vec<&str> = payload
                .get("env")
                .and_then(Value::as_object)
                .map(|m| m.keys().map(String::as_str).collect())
                .unwrap_or_default();
            Some((
                format!("exec [{}] {cmd}", vars.join(", ")),
                "runs a shell command with vaulted secrets injected as env vars (output scrubbed)",
            ))
        }
        "copy_to_clipboard" => {
            let h = payload.get("handle").and_then(Value::as_str).unwrap_or("?");
            Some((
                format!("copy_to_clipboard {h}"),
                "copies a vaulted secret to the system clipboard",
            ))
        }
        _ => None,
    }
}

pub fn run_secret(ctx: &ToolContext, input: &Value) -> ToolExecResult {
    run_secret_with_target(ctx, input, discover_cli_target())
}

fn run_secret_with_target(
    ctx: &ToolContext,
    input: &Value,
    target: Option<CliDiscoveryTarget>,
) -> ToolExecResult {
    if ctx.cancel.load(Ordering::Relaxed) {
        return ToolExecResult::err("error: secret operation cancelled");
    }
    let (action, mut payload, timeout) = match build_secret_cli_payload(input, &ctx.cwd) {
        Ok(v) => v,
        Err(e) => return ToolExecResult::refused(format!("error: {e}")),
    };

    let Some(cli_target) = target else {
        return ToolExecResult::refused(
            "error: secret requires the Selt desktop app (SELT_CLI_SOCK is unavailable)",
        );
    };

    // For preview-backed secret actions, resolve the real active tab origin when omitted so the
    // approval prompt covers it and `expectedOrigin` is pinned on the dispatched IPC request.
    let mut resolved_external_origin: Option<String> = None;
    if matches!(action.as_str(), "capture_preview" | "fill_preview") {
        let existing_origin = payload
            .get("expectedOrigin")
            .and_then(Value::as_str)
            .map(str::to_string);
        if let Some(exp) = existing_origin {
            if let Ok(norm) = selt_shared::web_preview::normalize_preview_url(&exp)
                && !norm.is_localhost
                && let Some(rule) =
                    selt_shared::permissions::normalize_preview_origin_rule(&norm.url)
            {
                resolved_external_origin = Some(rule);
            }
        } else {
            let preview_id = payload
                .get("previewId")
                .and_then(Value::as_str)
                .map(str::to_string);
            match preflight_preview_status(
                &cli_target,
                &ctx.cwd,
                preview_id.as_deref(),
                &ctx.cancel,
            ) {
                Err(err) => return ToolExecResult::err(format!("error: {err}")),
                Ok((resp, origin_info)) => {
                    if !resp.ok {
                        let err = resp.error.or(resp.message).unwrap_or_else(|| {
                            format!("preview status failed (exit {})", resp.exit_code)
                        });
                        return ToolExecResult::err(format!("error: {err}"));
                    }
                    if let Some((origin, is_localhost)) = origin_info
                        && !origin.is_empty()
                    {
                        if let Some(obj) = payload.as_object_mut() {
                            obj.insert("expectedOrigin".into(), json!(origin));
                        }
                        if !is_localhost {
                            resolved_external_origin = Some(origin);
                        }
                    }
                }
            }
        }
    }

    if ctx.permission_mode != AgentPermissionMode::Always
        && let Some((summary, base_reason)) = approval_summary(&action, &payload)
    {
        let unapproved_external = resolved_external_origin
            .as_deref()
            .filter(|o| !is_external_origin_allowed(ctx, o));
        let reason = match (action.as_str(), unapproved_external) {
            ("capture_preview", Some(_)) => {
                "captures a secret from Web Preview on an external origin not in project previewOrigins into Selt's RAM vault without exposing it to the model"
            }
            ("fill_preview", Some(_)) => {
                "injects a vaulted secret into a Web Preview input on an external origin not in project previewOrigins"
            }
            _ => base_reason,
        };
        let approved = ctx
            .approve_bash
            .as_ref()
            .is_some_and(|hook| hook(&format!("secret {summary}"), reason));
        if !approved {
            return ToolExecResult::refused(format!("error: secret ({summary}) was not approved"));
        }
        if let Some(origin) = unapproved_external {
            record_origin_approved_for_session(ctx.current_session_id.as_deref(), origin);
        }
    }

    match send_cli_request_with_cancel(&cli_target, &payload, timeout, Some(&ctx.cancel)) {
        Ok(resp) => {
            if resp.ok {
                let msg = resp
                    .message
                    .unwrap_or_else(|| "Secret operation succeeded".into());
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
                    .unwrap_or_else(|| format!("secret {action} failed (exit {})", resp.exit_code));
                ToolExecResult::err(format!("error: {err}"))
            }
        }
        Err(err) => ToolExecResult::err(format!("error: {err}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tool_eligibility::{
        SessionToolScope, plan_turn_rejects_tool, read_only_rejects_tool, session_omits_tool,
    };

    #[test]
    fn secret_tool_validates_payloads_and_eligibility() {
        assert!(plan_turn_rejects_tool(SECRET_TOOL_NAME));
        assert!(read_only_rejects_tool(SECRET_TOOL_NAME));
        assert!(session_omits_tool(
            SECRET_TOOL_NAME,
            SessionToolScope {
                worldline_candidate: true,
                subagent_tools_visible: true,
            }
        ));
        assert!(!session_omits_tool(
            SECRET_TOOL_NAME,
            SessionToolScope {
                worldline_candidate: false,
                subagent_tools_visible: true,
            }
        ));

        let (action, payload, _) = build_secret_cli_payload(
            &json!({
                "action": "set_env",
                "handle": "sec_12345678",
                "key": "STRIPE_SECRET_KEY",
                "file": ".env.local"
            }),
            std::path::Path::new("/tmp"),
        )
        .unwrap();
        assert_eq!(action, "set_env");
        assert_eq!(payload["type"], "secret");
        assert_eq!(payload["key"], "STRIPE_SECRET_KEY");
        assert_eq!(payload["file"], ".env.local");

        assert!(
            build_secret_cli_payload(
                &json!({ "action": "exec", "command": "echo hi", "env": {} }),
                std::path::Path::new("/tmp"),
            )
            .is_err()
        );
    }

    #[test]
    fn secret_tool_enforces_approval_and_sends_authenticated_ipc() {
        use std::collections::BTreeSet;
        use std::io::{BufRead, BufReader, Write};
        use std::os::unix::net::UnixListener;
        use std::sync::Arc;
        use std::sync::atomic::AtomicBool;

        let dir = std::env::temp_dir().join(format!("selt-secret-ipc-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let sock = dir.join("cli.sock");
        let _ = std::fs::remove_file(&sock);

        let listener = UnixListener::bind(&sock).unwrap();
        let handle = std::thread::spawn(move || {
            // Expect 3 preflight status calls (denied, headless, approved) + 1 capture_preview.
            for _ in 0..3 {
                let (mut stream, _) = listener.accept().unwrap();
                let mut line = String::new();
                BufReader::new(&stream).read_line(&mut line).unwrap();
                let req: Value = serde_json::from_str(&line).unwrap();
                assert_eq!(req["token"], "tok-sec");
                assert_eq!(req["command"]["type"], "preview");
                assert_eq!(req["command"]["action"], "status");
                let resp = json!({
                    "ok": true,
                    "exitCode": 0,
                    "data": { "previewId": "preview-1", "url": "https://vault.example.com/keys" }
                });
                writeln!(stream, "{resp}").unwrap();
            }
            let (mut stream, _) = listener.accept().unwrap();
            let mut line = String::new();
            BufReader::new(&stream).read_line(&mut line).unwrap();
            let req: Value = serde_json::from_str(&line).unwrap();
            assert_eq!(req["token"], "tok-sec");
            assert_eq!(req["command"]["type"], "secret");
            assert_eq!(req["command"]["action"], "capture_preview");
            assert_eq!(req["command"]["selector"], "#api-key-input");
            assert_eq!(
                req["command"]["expectedOrigin"],
                "https://vault.example.com"
            );
            let resp = json!({
                "ok": true,
                "exitCode": 0,
                "message": "Captured secret blindly as sec_aabbccdd",
                "data": { "handle": "sec_aabbccdd", "token": "{{secret:sec_aabbccdd}}", "length": 42 }
            });
            writeln!(stream, "{resp}").unwrap();
        });

        let target = CliDiscoveryTarget {
            socket_path: sock.clone(),
            token: "tok-sec".into(),
        };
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
        let input = json!({
            "action": "capture_preview",
            "selector": "#api-key-input",
            "label": "OpenCode Go key"
        });
        let denied = run_secret_with_target(&denied_ctx, &input, Some(target.clone()));
        assert!(denied.is_error && !denied.executed);

        // Fail-closed when no approval callback is wired in non-Always mode.
        let headless_ctx = ToolContext {
            approve_bash: None,
            ..denied_ctx.clone()
        };
        let headless_denied = run_secret_with_target(&headless_ctx, &input, Some(target.clone()));
        assert!(headless_denied.is_error && !headless_denied.executed);

        let approved_ctx = ToolContext {
            approve_bash: Some(Arc::new(|summary, reason| {
                summary.contains("https://vault.example.com") && reason.contains("external origin")
            })),
            ..denied_ctx
        };
        let ok = run_secret_with_target(&approved_ctx, &input, Some(target));
        assert!(!ok.is_error && ok.executed, "got: {}", ok.content);
        assert!(ok.content.contains("sec_aabbccdd"));

        handle.join().unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn secret_approval_summary_includes_origin_and_clipboard_warning() {
        let (cap_summary, _) = approval_summary(
            "capture_preview",
            &json!({
                "selector": "#tok",
                "label": "API",
                "expectedOrigin": "https://dashboard.example.com"
            }),
        )
        .unwrap();
        assert!(cap_summary.contains("https://dashboard.example.com"));

        let (fill_summary, _) = approval_summary(
            "fill_preview",
            &json!({
                "handle": "sec_11223344",
                "selector": "#pw",
                "expectedOrigin": "https://app.example.com"
            }),
        )
        .unwrap();
        assert!(fill_summary.contains("https://app.example.com"));

        let (clip_keep_summary, clip_keep_reason) = approval_summary(
            "capture_clipboard",
            &json!({ "label": "Token", "clearClipboard": false }),
        )
        .unwrap();
        assert!(clip_keep_summary.contains("clear_clipboard=false"));
        assert!(clip_keep_reason.contains("NOT be cleared"));

        let (clip_default_summary, clip_default_reason) =
            approval_summary("capture_clipboard", &json!({ "label": "Token" })).unwrap();
        assert!(!clip_default_summary.contains("clear_clipboard=false"));
        assert!(!clip_default_reason.contains("NOT be cleared"));
    }

    #[test]
    fn secret_timeouts_have_server_headroom() {
        let (_, _, default_t) =
            build_secret_cli_payload(&json!({ "action": "list" }), std::path::Path::new("/tmp"))
                .unwrap();
        assert_eq!(default_t, Duration::from_secs(30));

        let (_, _, exec_t) = build_secret_cli_payload(
            &json!({
                "action": "exec",
                "command": "echo ok",
                "env": { "TOK": "sec_12345678" },
                "timeout_s": 45
            }),
            std::path::Path::new("/tmp"),
        )
        .unwrap();
        assert_eq!(exec_t, Duration::from_secs(65));
    }
}
