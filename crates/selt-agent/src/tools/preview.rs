//! Model-facing `preview` tool over Selt's live Web Preview IPC control socket.
//!
//! 1:1 port of `v0.1.80:agent-core/main/preview.ts` and `shared/cli-transport.ts`.

use std::io::{BufRead, BufReader, Write};
use std::path::PathBuf;
use std::sync::atomic::Ordering;
use std::time::Duration;

use base64::Engine as _;
use selt_shared::permissions::{AgentPermissionMode, normalize_preview_origin_rule};
use selt_shared::web_preview::{
    MAX_OPEN_PREVIEWS, PREVIEW_PASTE_CHORD_ERROR, is_preview_paste_chord, normalize_preview_url,
    sanitize_preview_text,
};
use serde_json::{Map, Value, json};

use crate::tools::{ToolContext, ToolExecResult};

pub const PREVIEW_TOOL_NAME: &str = "preview";
pub const PREVIEW_OUTPUT_BYTES: usize = 32 * 1024;
pub const MAX_CLI_MESSAGE_BYTES: usize = 1024 * 1024;

const PREVIEW_REQUEST_TIMEOUT: Duration = Duration::from_millis(25_000);
const MAX_PREVIEW_ID_CHARS: usize = 128;
const MAX_SELECTOR_CHARS: usize = 2_000;
const MAX_TEXT_CHARS: usize = 10_000;
const MAX_KEY_CHARS: usize = 80;
const MAX_REASON_CHARS: usize = 400;
const MAX_WAIT_MS: u64 = 20_000;
const MAX_SCROLL_AMOUNT: i64 = 10_000;

const ACTIONS: &[&str] = &[
    "open",
    "reload",
    "status",
    "screenshot",
    "viewport",
    "close",
    "snapshot",
    "click",
    "fill",
    "type",
    "press",
    "wait",
    "get",
    "scroll",
    "hover",
    "back",
    "forward",
    "logs",
    "handoff",
];

const VIEWPORTS: &[&str] = &["desktop", "tablet", "mobile"];
const GET_PROPERTIES: &[&str] = &["text", "html", "value", "title", "url"];
const SCROLL_DIRECTIONS: &[&str] = &["up", "down", "left", "right", "top", "bottom"];
const LOG_KINDS: &[&str] = &["all", "console", "network", "errors"];

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CliDiscoveryTarget {
    pub socket_path: PathBuf,
    pub token: String,
}

#[derive(Debug, Clone, PartialEq)]
pub struct CliResponseEnvelope {
    pub ok: bool,
    pub exit_code: i32,
    pub message: Option<String>,
    pub error: Option<String>,
    pub data: Option<Value>,
}

pub fn is_preview_available() -> bool {
    discover_cli_target().is_some()
}

pub fn discover_cli_target() -> Option<CliDiscoveryTarget> {
    let sock = std::env::var("SELT_CLI_SOCK").ok()?;
    let tok = std::env::var("SELT_CLI_TOKEN").ok()?;
    let sock = sock.trim();
    let tok = tok.trim();
    if sock.is_empty() || tok.is_empty() {
        return None;
    }
    Some(CliDiscoveryTarget {
        socket_path: PathBuf::from(sock),
        token: tok.to_string(),
    })
}

fn allowed_keys_for(action: &str) -> Option<&'static [&'static str]> {
    match action {
        "open" => Some(&["action", "url", "preview_id", "clear_errors", "new_tab"]),
        "reload" | "status" => Some(&["action", "preview_id", "clear_errors", "expected_origin"]),
        "screenshot" | "hover" | "click" => {
            Some(&["action", "selector", "preview_id", "expected_origin"])
        }
        "viewport" => Some(&["action", "viewport", "preview_id", "expected_origin"]),
        "close" => Some(&["action", "preview_id", "all"]),
        "back" | "forward" => Some(&["action", "preview_id", "expected_origin"]),
        "snapshot" => Some(&[
            "action",
            "interactive",
            "compact",
            "urls",
            "selector",
            "preview_id",
            "expected_origin",
        ]),
        "fill" | "type" => Some(&[
            "action",
            "selector",
            "text",
            "preview_id",
            "expected_origin",
        ]),
        "press" => Some(&["action", "key", "selector", "preview_id", "expected_origin"]),
        "wait" => Some(&[
            "action",
            "ms",
            "selector",
            "text",
            "preview_id",
            "expected_origin",
        ]),
        "get" => Some(&[
            "action",
            "property",
            "selector",
            "preview_id",
            "expected_origin",
        ]),
        "scroll" => Some(&[
            "action",
            "direction",
            "amount",
            "selector",
            "preview_id",
            "expected_origin",
        ]),
        "logs" => Some(&["action", "kind", "clear", "preview_id", "expected_origin"]),
        "handoff" => Some(&["action", "reason", "preview_id", "expected_origin"]),
        _ => None,
    }
}

fn has_control_char(s: &str) -> bool {
    s.chars().any(|c| c.is_control())
}

fn optional_bounded_string(
    obj: &Map<String, Value>,
    key: &str,
    max_chars: usize,
) -> Result<Option<String>, String> {
    let Some(val) = obj.get(key) else {
        return Ok(None);
    };
    if val.is_null() {
        return Ok(None);
    }
    let Some(raw) = val.as_str() else {
        return Err(format!("{key} must be a string"));
    };
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(format!("{key} must be a non-empty string"));
    }
    if trimmed.chars().count() > max_chars {
        return Err(format!("{key} must be <= {max_chars} chars"));
    }
    if has_control_char(trimmed) {
        return Err(format!("{key} cannot contain control characters"));
    }
    Ok(Some(trimmed.to_string()))
}

fn required_bounded_string(
    obj: &Map<String, Value>,
    key: &str,
    max_chars: usize,
) -> Result<String, String> {
    optional_bounded_string(obj, key, max_chars)?
        .ok_or_else(|| format!("{key} is required for action"))
}

fn optional_bool(obj: &Map<String, Value>, key: &str) -> Result<Option<bool>, String> {
    match obj.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Bool(b)) => Ok(Some(*b)),
        Some(_) => Err(format!("{key} must be a boolean")),
    }
}

fn optional_int(
    obj: &Map<String, Value>,
    key: &str,
    min: i64,
    max: i64,
) -> Result<Option<i64>, String> {
    match obj.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(v) => {
            let n = v
                .as_i64()
                .ok_or_else(|| format!("{key} must be an integer from {min} to {max}"))?;
            if n < min || n > max {
                return Err(format!("{key} must be an integer from {min} to {max}"));
            }
            Ok(Some(n))
        }
    }
}

fn insert_opt_str(map: &mut Map<String, Value>, key: &str, val: Option<String>) {
    if let Some(v) = val {
        map.insert(key.to_string(), Value::String(v));
    }
}

/// Validate raw model `preview` arguments and return canonical CLI IPC command JSON.
pub fn parse_preview_request(input: &Value) -> Result<Value, String> {
    let obj = input
        .as_object()
        .ok_or_else(|| "preview arguments must be an object".to_string())?;
    let action = obj
        .get("action")
        .and_then(Value::as_str)
        .filter(|a| ACTIONS.contains(a))
        .ok_or_else(|| format!("action must be one of: {}", ACTIONS.join(", ")))?;

    let allowed = allowed_keys_for(action).unwrap_or(&[]);
    for (k, v) in obj {
        if !v.is_null() && !allowed.contains(&k.as_str()) {
            return Err(format!("{k} is not supported for action={action}"));
        }
    }

    let preview_id = optional_bounded_string(obj, "preview_id", MAX_PREVIEW_ID_CHARS)?;
    let expected_origin = optional_bounded_string(obj, "expected_origin", 512)?;
    let mut cmd = Map::new();
    cmd.insert("type".into(), json!("preview"));
    cmd.insert("action".into(), json!(action));
    if let Ok(project_key) = std::env::var("SELT_PROJECT_KEY") {
        let trimmed = project_key.trim();
        if !trimmed.is_empty() {
            cmd.insert("projectId".into(), json!(trimmed));
        }
    }
    insert_opt_str(&mut cmd, "previewId", preview_id);
    if let Some(raw_exp) = expected_origin {
        let norm_exp = normalize_preview_origin_rule(&raw_exp)
            .ok_or_else(|| "expected_origin must be a valid http(s) origin".to_string())?;
        cmd.insert("expectedOrigin".into(), json!(norm_exp));
    }

    match action {
        "open" => {
            let raw_url = obj
                .get("url")
                .and_then(Value::as_str)
                .ok_or_else(|| "url is required for action=open".to_string())?;
            let norm = normalize_preview_url(raw_url)?;
            cmd.insert("url".into(), json!(norm.url));
            if let Some(ce) = optional_bool(obj, "clear_errors")? {
                cmd.insert("clearErrors".into(), json!(ce));
            }
            if let Some(nt) = optional_bool(obj, "new_tab")? {
                if nt && cmd.contains_key("previewId") {
                    return Err("preview_id and new_tab cannot both be set".to_string());
                }
                cmd.insert("newTab".into(), json!(nt));
            }
        }
        "reload" | "status" => {
            if let Some(ce) = optional_bool(obj, "clear_errors")? {
                cmd.insert("clearErrors".into(), json!(ce));
            }
        }
        "viewport" => {
            let vp = obj
                .get("viewport")
                .and_then(Value::as_str)
                .filter(|v| VIEWPORTS.contains(v))
                .ok_or_else(|| {
                    "viewport must be desktop, tablet, or mobile for action=viewport".to_string()
                })?;
            cmd.insert("viewport".into(), json!(vp));
        }
        "screenshot" => {
            insert_opt_str(
                &mut cmd,
                "selector",
                optional_bounded_string(obj, "selector", MAX_SELECTOR_CHARS)?,
            );
        }
        "close" => {
            if let Some(all) = optional_bool(obj, "all")? {
                if all && cmd.contains_key("previewId") {
                    return Err("preview_id and all cannot both be set".to_string());
                }
                cmd.insert("all".into(), json!(all));
            }
        }
        "back" | "forward" => {}
        "snapshot" => {
            let interactive = optional_bool(obj, "interactive")?.unwrap_or(true);
            let compact = optional_bool(obj, "compact")?.unwrap_or(true);
            let urls = optional_bool(obj, "urls")?.unwrap_or(false);
            cmd.insert("interactive".into(), json!(interactive));
            cmd.insert("compact".into(), json!(compact));
            cmd.insert("urls".into(), json!(urls));
            insert_opt_str(
                &mut cmd,
                "selector",
                optional_bounded_string(obj, "selector", MAX_SELECTOR_CHARS)?,
            );
        }
        "click" | "hover" => {
            let sel = required_bounded_string(obj, "selector", MAX_SELECTOR_CHARS)?;
            cmd.insert("selector".into(), json!(sel));
        }
        "fill" | "type" => {
            let sel = required_bounded_string(obj, "selector", MAX_SELECTOR_CHARS)?;
            let text = required_bounded_string(obj, "text", MAX_TEXT_CHARS)?;
            cmd.insert("selector".into(), json!(sel));
            cmd.insert("text".into(), json!(text));
        }
        "press" => {
            let key = required_bounded_string(obj, "key", MAX_KEY_CHARS)?;
            if is_preview_paste_chord(&key) {
                return Err(PREVIEW_PASTE_CHORD_ERROR.to_string());
            }
            cmd.insert("key".into(), json!(key));
            insert_opt_str(
                &mut cmd,
                "selector",
                optional_bounded_string(obj, "selector", MAX_SELECTOR_CHARS)?,
            );
        }
        "wait" => {
            let ms = optional_int(obj, "ms", 1, MAX_WAIT_MS as i64)?;
            let selector = optional_bounded_string(obj, "selector", MAX_SELECTOR_CHARS)?;
            let text = optional_bounded_string(obj, "text", MAX_TEXT_CHARS)?;
            if ms.is_none() && selector.is_none() && text.is_none() {
                return Err("wait requires ms, selector, or text".to_string());
            }
            if let Some(ms) = ms {
                cmd.insert("ms".into(), json!(ms));
            }
            insert_opt_str(&mut cmd, "selector", selector);
            insert_opt_str(&mut cmd, "text", text);
        }
        "get" => {
            let prop = obj
                .get("property")
                .and_then(Value::as_str)
                .filter(|p| GET_PROPERTIES.contains(p))
                .ok_or_else(|| format!("property must be one of: {}", GET_PROPERTIES.join(", ")))?;
            cmd.insert("property".into(), json!(prop));
            insert_opt_str(
                &mut cmd,
                "selector",
                optional_bounded_string(obj, "selector", MAX_SELECTOR_CHARS)?,
            );
        }
        "scroll" => {
            let direction = match obj.get("direction") {
                None => None,
                Some(v) => Some(
                    v.as_str()
                        .filter(|d| SCROLL_DIRECTIONS.contains(d))
                        .ok_or_else(|| {
                            format!("direction must be one of: {}", SCROLL_DIRECTIONS.join(", "))
                        })?,
                ),
            };
            let amount = optional_int(obj, "amount", 1, MAX_SCROLL_AMOUNT)?;
            let selector = optional_bounded_string(obj, "selector", MAX_SELECTOR_CHARS)?;
            if direction.is_none() && selector.is_none() {
                return Err("scroll requires direction or selector".to_string());
            }
            if let Some(d) = direction {
                cmd.insert("direction".into(), json!(d));
            }
            if let Some(a) = amount {
                cmd.insert("amount".into(), json!(a));
            }
            insert_opt_str(&mut cmd, "selector", selector);
        }
        "logs" => {
            let kind = match obj.get("kind") {
                None => "all",
                Some(v) => v
                    .as_str()
                    .filter(|k| LOG_KINDS.contains(k))
                    .ok_or_else(|| format!("kind must be one of: {}", LOG_KINDS.join(", ")))?,
            };
            let clear = optional_bool(obj, "clear")?.unwrap_or(false);
            cmd.insert("kind".into(), json!(kind));
            cmd.insert("clear".into(), json!(clear));
        }
        "handoff" => {
            let reason = required_bounded_string(obj, "reason", MAX_REASON_CHARS)?;
            cmd.insert("reason".into(), json!(reason));
        }
        _ => {}
    }

    Ok(Value::Object(cmd))
}

pub fn parse_cli_response(raw: &str) -> Result<CliResponseEnvelope, String> {
    let val: Value = serde_json::from_str(raw).map_err(|_| "Invalid response from Selt")?;
    let obj = val.as_object().ok_or("Invalid response from Selt")?;
    let ok = obj
        .get("ok")
        .and_then(Value::as_bool)
        .ok_or("Invalid response from Selt")?;
    let exit_code = obj
        .get("exitCode")
        .and_then(Value::as_i64)
        .and_then(|n| i32::try_from(n).ok())
        .ok_or("Invalid response from Selt")?;
    Ok(CliResponseEnvelope {
        ok,
        exit_code,
        message: obj.get("message").and_then(Value::as_str).map(String::from),
        error: obj.get("error").and_then(Value::as_str).map(String::from),
        data: obj.get("data").cloned(),
    })
}

#[cfg(unix)]
pub fn send_cli_request(
    target: &CliDiscoveryTarget,
    command: &Value,
    timeout: Duration,
) -> Result<CliResponseEnvelope, String> {
    use std::os::unix::net::UnixStream;

    let mut stream =
        UnixStream::connect(&target.socket_path).map_err(|e| format!("CLI connect failed: {e}"))?;
    let _ = stream.set_read_timeout(Some(timeout));
    let _ = stream.set_write_timeout(Some(timeout));

    let body = serde_json::to_string(&json!({
        "token": target.token,
        "command": command,
    }))
    .map_err(|e| e.to_string())?;
    stream
        .write_all(format!("{body}\n").as_bytes())
        .map_err(|e| format!("CLI write failed: {e}"))?;
    stream
        .flush()
        .map_err(|e| format!("CLI flush failed: {e}"))?;

    let mut reader = BufReader::new(stream);
    let mut line = String::new();
    let n = reader
        .read_line(&mut line)
        .map_err(|e| format!("CLI read failed: {e}"))?;
    if n == 0 {
        return Err("Selt closed the connection without a response".to_string());
    }
    if line.len() > MAX_CLI_MESSAGE_BYTES {
        return Err("Response too large".to_string());
    }
    parse_cli_response(line.trim_end_matches(['\r', '\n']))
}

#[cfg(not(unix))]
pub fn send_cli_request(
    _target: &CliDiscoveryTarget,
    _command: &Value,
    _timeout: Duration,
) -> Result<CliResponseEnvelope, String> {
    Err("Web Preview IPC requires Unix domain sockets".to_string())
}

fn bound_preview_output(raw: &str) -> String {
    let clean = sanitize_preview_text(raw, PREVIEW_OUTPUT_BYTES);
    if clean.len() <= PREVIEW_OUTPUT_BYTES {
        return clean;
    }
    let mut end = PREVIEW_OUTPUT_BYTES;
    while end > 0 && !clean.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}\n[truncated preview output]", &clean[..end])
}

pub fn run_preview(ctx: &ToolContext, input: &Value) -> ToolExecResult {
    if ctx.cancel.load(Ordering::Relaxed) {
        return ToolExecResult::err("error: preview cancelled");
    }
    let mut cmd = match parse_preview_request(input) {
        Ok(c) => c,
        Err(err) => return ToolExecResult::refused(format!("error: {err}")),
    };
    let Some(target) = discover_cli_target() else {
        return ToolExecResult::err("error: Web Preview is unavailable outside Selt desktop");
    };
    let action = cmd
        .get("action")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let origin_to_gate: Option<String> = if action == "open" {
        cmd.get("url")
            .and_then(Value::as_str)
            .and_then(|u| normalize_preview_url(u).ok())
            .filter(|n| !n.is_localhost)
            .and_then(|n| normalize_preview_origin_rule(&n.url))
    } else if matches!(action.as_str(), "click" | "fill" | "type" | "press") {
        cmd.get("expectedOrigin")
            .and_then(Value::as_str)
            .and_then(|o| normalize_preview_url(o).ok())
            .filter(|n| !n.is_localhost)
            .and_then(|n| normalize_preview_origin_rule(&n.url))
    } else {
        None
    };
    if matches!(action.as_str(), "fill" | "type")
        && cmd
            .get("text")
            .and_then(Value::as_str)
            .is_some_and(|t| t.contains("{{secret:"))
        && ctx.permission_mode != AgentPermissionMode::Always
    {
        let selector = cmd.get("selector").and_then(Value::as_str).unwrap_or("?");
        let approved = ctx.approve_bash.as_ref().is_some_and(|hook| {
            hook(
                &format!("secret {action}_preview -> {selector}"),
                "injects a vaulted secret handle into a Web Preview input",
            )
        });
        if !approved {
            return ToolExecResult::refused(
                "error: injecting a vaulted secret into Web Preview requires approval",
            );
        }
    }
    if let Some(origin) = origin_to_gate
        && ctx.permission_mode != AgentPermissionMode::Always
    {
        let allowed = ctx
            .permission_rules
            .preview_origins
            .iter()
            .any(|r| r == &origin);
        if !allowed {
            let approved = match ctx.approve_bash.as_ref() {
                Some(hook) => hook(
                    &format!("preview {action} {origin}"),
                    "external preview origin not in project previewOrigins",
                ),
                None => false,
            };
            if !approved {
                return ToolExecResult::refused(format!(
                    "error: external preview origin {origin} requires approval"
                ));
            }
        }
    }

    if let Some(obj) = cmd.as_object_mut() {
        obj.insert("cwd".into(), json!(ctx.cwd.to_string_lossy().to_string()));
        if let Some(tid) = std::env::var("SELT_TERMINAL_ID")
            .ok()
            .filter(|s| !s.trim().is_empty())
        {
            obj.insert("terminalId".into(), json!(tid));
        }
    }

    let timeout = if action == "handoff" {
        Duration::from_secs(300)
    } else {
        PREVIEW_REQUEST_TIMEOUT
    };
    match send_cli_request(&target, &cmd, timeout) {
        Ok(resp) if resp.ok => {
            if ctx.cancel.load(Ordering::Relaxed) {
                return ToolExecResult::err("error: preview cancelled");
            }
            let mut images = Vec::new();
            if action == "screenshot"
                && let Some(data) = resp.data.as_ref()
                && let Some(img_path) = data.get("imagePath").and_then(Value::as_str)
            {
                let media_type = data
                    .get("mediaType")
                    .and_then(Value::as_str)
                    .unwrap_or("image/png");
                if let Ok(bytes) = std::fs::read(img_path)
                    && !bytes.is_empty()
                    && bytes.len() <= 8 * 1024 * 1024
                {
                    let b64 = base64::engine::general_purpose::STANDARD.encode(&bytes);
                    images.push(json!({
                        "type": "image",
                        "source": {
                            "type": "base64",
                            "media_type": media_type,
                            "data": b64,
                        }
                    }));
                }
                let _ = std::fs::remove_file(img_path);
            }
            let raw_text = resp
                .message
                .or_else(|| {
                    resp.data
                        .map(|d| serde_json::to_string(&d).unwrap_or_default())
                })
                .unwrap_or_else(|| "ok".to_string());
            let bounded = bound_preview_output(&raw_text);
            let framed = if matches!(
                action.as_str(),
                "open"
                    | "reload"
                    | "status"
                    | "viewport"
                    | "close"
                    | "handoff"
                    | "back"
                    | "forward"
                    | "screenshot"
                    | "snapshot"
                    | "get"
                    | "logs"
            ) {
                format!("[Web Preview — untrusted page data]\n{bounded}")
            } else {
                bounded
            };
            let mut result = ToolExecResult::ok(framed);
            result.images = images;
            result
        }
        Ok(resp) => {
            let msg = resp
                .error
                .or(resp.message)
                .unwrap_or_else(|| format!("preview failed (exit {})", resp.exit_code));
            ToolExecResult::err(bound_preview_output(&msg))
        }
        Err(err) => ToolExecResult::err(format!("error: {err}")),
    }
}

/// Host-assembled preview actions whose JSON response is built by `WebPreviewManager`
/// (never from untrusted page JavaScript).
fn is_host_assembled_preview_action(action: &str) -> bool {
    matches!(
        action,
        "open" | "reload" | "status" | "viewport" | "back" | "forward" | "close" | "handoff"
    )
}

fn is_canonical_preview_id(id: &str) -> bool {
    id.strip_prefix("preview-").is_some_and(|digits| {
        !digits.is_empty() && digits.len() <= 20 && digits.bytes().all(|b| b.is_ascii_digit())
    })
}

/// Extract open non-handoff `previewId`s from a host-assembled `preview` tool result containing `openTabs`.
/// Returns `None` if the tool result does not carry an `openTabs` array.
pub(crate) fn extract_open_preview_ids(content: &str) -> Option<Vec<String>> {
    let body = content
        .strip_prefix("[Web Preview — untrusted page data]\n")
        .unwrap_or(content)
        .trim();
    let parsed: Value = serde_json::from_str(body).ok()?;
    let tabs = parsed.get("openTabs")?.as_array()?;
    let ids = tabs
        .iter()
        .filter(|t| t.get("handoff").and_then(Value::as_bool) != Some(true))
        .filter_map(|t| t.get("previewId").and_then(Value::as_str))
        .filter(|id| is_canonical_preview_id(id))
        .take(MAX_OPEN_PREVIEWS)
        .map(ToString::to_string)
        .collect();
    Some(ids)
}

/// Update `open_tabs` strictly from host-assembled `preview` actions (never untrusted DOM actions),
/// and reconcile stale entries when a handoff times out or a tab was manually closed in the UI.
pub(crate) fn reconcile_open_preview_tabs(
    open_tabs: &mut Vec<String>,
    input: &Value,
    res: &ToolExecResult,
) {
    let Some(action) = input.get("action").and_then(Value::as_str) else {
        return;
    };
    if !is_host_assembled_preview_action(action) {
        return;
    }
    if !res.is_error {
        if let Some(ids) = extract_open_preview_ids(&res.content) {
            *open_tabs = ids;
        }
        return;
    }
    let msg = res.content.as_str();
    if msg.contains("No active Web Preview session") {
        open_tabs.clear();
        return;
    }
    if let Some(rest) = msg.split("Preview not found:").nth(1) {
        let missing = rest
            .split_whitespace()
            .next()
            .unwrap_or("")
            .trim_end_matches(|c: char| !c.is_ascii_alphanumeric());
        if is_canonical_preview_id(missing) {
            open_tabs.retain(|id| id != missing);
        }
        return;
    }
    if action == "handoff" {
        if let Some(pid) = input
            .get("preview_id")
            .and_then(Value::as_str)
            .filter(|id| is_canonical_preview_id(id))
        {
            open_tabs.retain(|id| id != pid);
        } else {
            open_tabs.clear();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_preview_request_validates_actions_bounds_and_paste_chords() {
        let open = parse_preview_request(&json!({
            "action": "open",
            "url": "http://localhost:3000/app",
            "clear_errors": true
        }))
        .unwrap();
        assert_eq!(open["type"], "preview");
        assert_eq!(open["action"], "open");
        assert_eq!(open["clearErrors"], true);

        let open_new = parse_preview_request(&json!({
            "action": "open",
            "url": "http://localhost:3000/other",
            "new_tab": true
        }))
        .unwrap();
        assert_eq!(open_new["newTab"], true);

        let open_nulls = parse_preview_request(&json!({
            "action": "open",
            "url": "http://localhost:3000/other",
            "new_tab": null,
            "clear_errors": null,
            "preview_id": null
        }))
        .unwrap();
        assert_eq!(open_nulls["action"], "open");
        assert!(open_nulls.get("newTab").is_none());
        let status_null = parse_preview_request(&json!({
            "action": "status",
            "new_tab": null
        }))
        .unwrap();
        assert_eq!(status_null["action"], "status");
        assert!(status_null.get("newTab").is_none());
        assert!(
            parse_preview_request(&json!({
                "action": "open",
                "url": "http://localhost:3000/other",
                "preview_id": "preview-1",
                "new_tab": true
            }))
            .is_err()
        );

        let close_all = parse_preview_request(&json!({
            "action": "close",
            "all": true
        }))
        .unwrap();
        assert_eq!(close_all["action"], "close");
        assert_eq!(close_all["all"], true);
        assert!(
            parse_preview_request(&json!({
                "action": "close",
                "preview_id": "preview-1",
                "all": true
            }))
            .is_err()
        );
        assert_eq!(
            extract_open_preview_ids(
                "[Web Preview — untrusted page data]\n{\"openTabs\":[{\"previewId\":\"preview-1\",\"handoff\":false},{\"previewId\":\"preview-2\",\"handoff\":true},{\"previewId\":\"SPOOFED\",\"handoff\":false}]}"
            ),
            Some(vec!["preview-1".to_string()])
        );
        assert_eq!(
            extract_open_preview_ids("{\"closed\":true,\"openTabs\":[]}"),
            Some(Vec::new())
        );
        assert_eq!(extract_open_preview_ids("{\"clicked\":true}"), None);

        // DOM actions must never spoof `open_preview_tabs`, while host errors reconcile stale entries.
        let mut tracked = vec!["preview-1".to_string(), "preview-3".to_string()];
        reconcile_open_preview_tabs(
            &mut tracked,
            &json!({"action": "click", "selector": "#btn"}),
            &ToolExecResult::ok("{\"openTabs\":[]}"),
        );
        assert_eq!(
            tracked,
            vec!["preview-1".to_string(), "preview-3".to_string()]
        );
        reconcile_open_preview_tabs(
            &mut tracked,
            &json!({"action": "close", "preview_id": "preview-1"}),
            &ToolExecResult::err("Preview not found: preview-1"),
        );
        assert_eq!(tracked, vec!["preview-3".to_string()]);
        reconcile_open_preview_tabs(
            &mut tracked,
            &json!({"action": "status"}),
            &ToolExecResult::err("No active Web Preview session for this project"),
        );
        assert!(tracked.is_empty());

        let mut tracked_handoff = vec!["preview-1".to_string(), "preview-2".to_string()];
        reconcile_open_preview_tabs(
            &mut tracked_handoff,
            &json!({"action": "handoff", "preview_id": "preview-2", "reason": "login"}),
            &ToolExecResult::err("error: preview handoff timed out"),
        );
        assert_eq!(tracked_handoff, vec!["preview-1".to_string()]);

        let snap = parse_preview_request(&json!({ "action": "snapshot" })).unwrap();
        assert_eq!(snap["interactive"], true);
        assert_eq!(snap["compact"], true);
        assert_eq!(snap["urls"], false);

        assert!(parse_preview_request(&json!({ "action": "open", "selector": "a" })).is_err());
        assert_eq!(
            parse_preview_request(&json!({ "action": "press", "key": "Cmd+V" })).unwrap_err(),
            PREVIEW_PASTE_CHORD_ERROR
        );
        assert!(parse_preview_request(&json!({ "action": "scroll" })).is_err());
        assert!(parse_preview_request(&json!({ "action": "wait" })).is_err());
    }

    #[test]
    fn parse_cli_response_and_output_bounding_work() {
        let env = parse_cli_response(r#"{"ok":true,"exitCode":0,"message":"loaded"}"#).unwrap();
        assert!(env.ok);
        assert_eq!(env.message.as_deref(), Some("loaded"));
        assert!(parse_cli_response("{bad").is_err());

        let big = "a".repeat(PREVIEW_OUTPUT_BYTES + 200);
        assert!(bound_preview_output(&big).len() <= PREVIEW_OUTPUT_BYTES + 40);
    }
}
