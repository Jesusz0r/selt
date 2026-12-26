//! Model-facing `preview` tool over Selt's live Web Preview IPC control socket.
//!
//! 1:1 port of `v0.1.80:agent-core/main/preview.ts` and `shared/cli-transport.ts`.

use std::collections::{HashMap, HashSet};
use std::io::{BufRead, BufReader, ErrorKind, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use base64::Engine as _;
use selt_computer::{
    BATCH_AGENT_TOOL_TIMEOUT_MS, ComputerObserveMode, MAX_COMPUTER_BATCH_STEPS,
    batch_result_is_hard_error,
};
use selt_shared::permissions::{AgentPermissionMode, normalize_preview_origin_rule};
use selt_shared::web_preview::{
    MAX_OPEN_PREVIEWS, PreviewBatchStep, normalize_preview_url, sanitize_preview_multiline_text,
    validate_preview_batch_steps,
};
use serde_json::{Map, Value, json};

use crate::tools::{ToolContext, ToolExecResult};

pub const PREVIEW_TOOL_NAME: &str = "preview";
pub const PREVIEW_OUTPUT_BYTES: usize = 32 * 1024;
pub const MAX_CLI_MESSAGE_BYTES: usize = 1024 * 1024;
pub const PREVIEW_OUTPUT_HEADER: &str = "[Web Preview output — untrusted page data]";
pub const PREVIEW_OUTPUT_FOOTER: &str = "[/Web Preview output]";

const PREVIEW_REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
const CLI_CANCEL_POLL_SLICE: Duration = Duration::from_millis(200);
const MAX_SCREENSHOT_BYTES: usize = 8 * 1024 * 1024;
const MAX_APPROVED_ORIGIN_SESSIONS: usize = 128;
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
    "drag",
    "batch",
    "fill",
    "type",
    "press",
    "wait",
    "select_option",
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
const WAIT_STATES: &[&str] = &["visible", "hidden", "detached"];
const SCREENSHOT_FORMATS: &[&str] = &["jpeg", "png"];
const MOUSE_BUTTONS: &[&str] = &["left", "middle", "right"];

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
        "screenshot" => Some(&[
            "action",
            "selector",
            "ref",
            "rect",
            "format",
            "full_scale",
            "preview_id",
            "expected_origin",
        ]),
        "hover" => Some(&[
            "action",
            "selector",
            "ref",
            "x",
            "y",
            "preview_id",
            "expected_origin",
        ]),
        "click" => Some(&[
            "action",
            "selector",
            "ref",
            "x",
            "y",
            "button",
            "clicks",
            "preview_id",
            "expected_origin",
        ]),
        "drag" => Some(&[
            "action",
            "from_x",
            "from_y",
            "to_x",
            "to_y",
            "drag_steps",
            "preview_id",
            "expected_origin",
        ]),
        "batch" => Some(&[
            "action",
            "steps",
            "stop_on_navigation",
            "stop_on_dialog",
            "stop_on_popup",
            "abort_on_no_effect",
            "observe",
            "preview_id",
            "expected_origin",
        ]),
        "viewport" => Some(&["action", "viewport", "preview_id", "expected_origin"]),
        "close" => Some(&["action", "preview_id", "all"]),
        "back" | "forward" => Some(&["action", "preview_id", "expected_origin"]),
        "snapshot" => Some(&[
            "action",
            "interactive",
            "compact",
            "urls",
            "selector",
            "ref",
            "delta_since_last",
            "preview_id",
            "expected_origin",
        ]),
        "fill" | "type" => Some(&[
            "action",
            "selector",
            "ref",
            "text",
            "preview_id",
            "expected_origin",
        ]),
        "press" => Some(&[
            "action",
            "key",
            "selector",
            "ref",
            "preview_id",
            "expected_origin",
        ]),
        "wait" => Some(&[
            "action",
            "ms",
            "selector",
            "ref",
            "text",
            "timeout_ms",
            "state",
            "url_contains",
            "preview_id",
            "expected_origin",
        ]),
        "select_option" => Some(&[
            "action",
            "selector",
            "ref",
            "value",
            "label",
            "preview_id",
            "expected_origin",
        ]),
        "get" => Some(&[
            "action",
            "property",
            "selector",
            "ref",
            "preview_id",
            "expected_origin",
        ]),
        "scroll" => Some(&[
            "action",
            "direction",
            "amount",
            "selector",
            "ref",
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

fn has_disallowed_text_control_char(s: &str) -> bool {
    s.chars().any(|c| c.is_control() && c != '\n' && c != '\t')
}

fn optional_input_text(
    obj: &Map<String, Value>,
    key: &str,
    max_chars: usize,
    allow_empty: bool,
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
    if !allow_empty && raw.is_empty() {
        return Err(format!("{key} must be a non-empty string"));
    }
    if raw.chars().count() > max_chars {
        return Err(format!("{key} must be <= {max_chars} chars"));
    }
    if has_disallowed_text_control_char(raw) {
        return Err(format!("{key} cannot contain control characters"));
    }
    Ok(Some(raw.to_string()))
}

fn required_input_text(
    obj: &Map<String, Value>,
    key: &str,
    max_chars: usize,
    allow_empty: bool,
) -> Result<String, String> {
    optional_input_text(obj, key, max_chars, allow_empty)?
        .ok_or_else(|| format!("{key} is required for action"))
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

/// Reads `selector` or its snapshot alias `ref`; specifying both is an error.
fn optional_selector_or_ref(
    obj: &Map<String, Value>,
    action: &str,
) -> Result<Option<String>, String> {
    let selector = optional_bounded_string(obj, "selector", MAX_SELECTOR_CHARS)?;
    let ref_alias = optional_bounded_string(obj, "ref", MAX_SELECTOR_CHARS)?;
    if selector.is_some() && ref_alias.is_some() {
        return Err(format!("{action} cannot specify both selector and ref"));
    }
    Ok(selector.or(ref_alias))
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

/// Canonical JSON Schema for the `preview` tool's input parameters.
/// Shared by `selt-agent` (`input_schema`) and the stdio MCP bridge (`inputSchema`).
pub(crate) fn preview_input_schema() -> Value {
    let mut props = serde_json::Map::new();
    let core_props = json!({
        "action": {
            "type": "string",
            "enum": [
                "open",
                "reload",
                "status",
                "screenshot",
                "viewport",
                "close",
                "snapshot",
                "click",
                "drag",
                "batch",
                "fill",
                "type",
                "press",
                "wait",
                "select_option",
                "get",
                "scroll",
                "hover",
                "back",
                "forward",
                "logs",
                "handoff"
            ]
        },
        "url": {
            "type": "string",
            "description": "Target http(s) URL (open)."
        },
        "viewport": {
            "type": "string",
            "enum": ["desktop", "tablet", "mobile"]
        },
        "selector": {
            "type": "string",
            "description": "CSS selector or snapshot @ref."
        },
        "ref": {
            "type": "string",
            "description": "Alias for selector (e.g. '@e12' from snapshot)."
        },
        "text": {
            "type": "string",
            "description": "Text for fill/type ('' clears fill) or wait."
        },
        "key": {
            "type": "string",
            "description": "Key name/chord for press (e.g. Enter, Escape, Cmd+C, Cmd+V)."
        },
        "value": {
            "type": "string",
            "description": "Option value (select_option)."
        },
        "label": {
            "type": "string",
            "description": "Option visible label (select_option)."
        },
        "property": {
            "type": "string",
            "enum": ["text", "html", "value", "title", "url"]
        },
        "direction": {
            "type": "string",
            "enum": ["up", "down", "left", "right", "top", "bottom"],
            "description": "Scroll direction; omit with selector to scroll into view."
        },
        "kind": {
            "type": "string",
            "enum": ["all", "console", "network", "errors"]
        },
        "format": {
            "type": "string",
            "enum": ["jpeg", "png"]
        },
        "state": {
            "type": "string",
            "enum": ["visible", "hidden", "detached"]
        },
        "url_contains": {
            "type": "string",
            "description": "URL substring (wait)."
        },
        "reason": {
            "type": "string",
            "description": "Short handoff reason shown to user."
        },
        "preview_id": {
            "type": "string",
            "description": "Tab ID (e.g. preview-1); omit for active tab."
        },
        "expected_origin": {
            "type": "string",
            "description": "Origin guard checked before action."
        },
        "ms": {
            "type": "integer",
            "minimum": 1,
            "maximum": 20000,
            "description": "Fixed wait ms (1-20000)."
        },
        "timeout_ms": {
            "type": "integer",
            "minimum": 1,
            "maximum": 20000,
            "description": "Condition wait timeout ms (1-20000)."
        },
        "amount": {
            "type": "integer",
            "minimum": 1,
            "maximum": 10000,
            "description": "Scroll px (1-10000)."
        },
        "interactive": {
            "type": "boolean",
            "description": "Snapshot interactive elements + @refs (snapshot only, default true; set false to include non-interactive copy, headings, and badges)."
        },
        "compact": {
            "type": "boolean",
            "description": "Omit empty wrappers in snapshot (snapshot only, default true; not used by batch)."
        },
        "urls": {
            "type": "boolean",
            "description": "Include link/media URLs in snapshot (default false)."
        },
        "delta_since_last": {
            "type": "boolean",
            "description": "Return a compact semantic delta since the previous snapshot when churn <= 40% (default false)."
        },
        "full_scale": {
            "type": "boolean",
            "description": "Native-res screenshot (default false)."
        },
        "clear": {
            "type": "boolean",
            "description": "Clear buffered logs after read (default false)."
        },
        "clear_errors": {
            "type": "boolean",
            "description": "Clear page errors (open/reload/status)."
        },
        "new_tab": {
            "type": "boolean",
            "description": "Open in new tab instead of reusing (default false)."
        },
        "all": {
            "type": "boolean",
            "description": "Close all non-handoff project tabs (default false)."
        }
    });
    let computer_props = json!({
        "x": {
            "type": "integer",
            "minimum": 0,
            "maximum": 4096,
            "description": "Logical CSS viewport X coordinate (click)."
        },
        "y": {
            "type": "integer",
            "minimum": 0,
            "maximum": 4096,
            "description": "Logical CSS viewport Y coordinate (click)."
        },
        "button": {
            "type": "string",
            "enum": ["left", "middle", "right"],
            "description": "Mouse button (click, default left)."
        },
        "clicks": {
            "type": "integer",
            "minimum": 1,
            "maximum": 3,
            "description": "Click count 1-3 (click, default 1)."
        },
        "from_x": {
            "type": "integer",
            "minimum": 0,
            "maximum": 4096,
            "description": "Drag start X in logical CSS viewport px."
        },
        "from_y": {
            "type": "integer",
            "minimum": 0,
            "maximum": 4096,
            "description": "Drag start Y in logical CSS viewport px."
        },
        "to_x": {
            "type": "integer",
            "minimum": 0,
            "maximum": 4096,
            "description": "Drag end X in logical CSS viewport px."
        },
        "to_y": {
            "type": "integer",
            "minimum": 0,
            "maximum": 4096,
            "description": "Drag end Y in logical CSS viewport px."
        },
        "rect": {
            "type": "object",
            "additionalProperties": false,
            "required": ["x", "y", "width", "height"],
            "description": "Logical CSS viewport crop rectangle for screenshot (defaults full_scale=true).",
            "properties": {
                "x": { "type": "integer", "minimum": 0, "maximum": 4096 },
                "y": { "type": "integer", "minimum": 0, "maximum": 4096 },
                "width": { "type": "integer", "minimum": 1, "maximum": 4096 },
                "height": { "type": "integer", "minimum": 1, "maximum": 4096 }
            }
        },
        "steps": {
            "type": "array",
            "maxItems": 12,
            "items": { "type": "object" },
            "description": "Batch step objects (1-12): click(selector|intent|x,y), fill(selector|intent, text), type(text, optional selector|intent to type into focused element), press(key, optional selector|intent), select_option(selector|intent, value|label), hover, scroll, drag, wait(ms|selector|text|url_contains|state|timeout_ms), if_present(selector|intent, then), scroll_until, assert(selector|intent|text|url_contains|absent). Selectors support CSS, @refs, and Playwright text (:has-text, :text-is, text=)."
        },
        "drag_steps": {
            "type": "integer",
            "minimum": 2,
            "maximum": 30,
            "description": "Interpolation steps for drag (2-30, default 10)."
        },
        "observe": {
            "type": "string",
            "enum": ["delta", "snapshot", "screenshot", "foveated", "snapshot_and_screenshot", "none"],
            "description": "Post-batch observation mode (default delta; foveated returns delta + cropped changed region <=45% area)."
        },
        "stop_on_navigation": {
            "type": "boolean",
            "description": "Abort remaining batch steps on URL change (default true)."
        },
        "stop_on_dialog": {
            "type": "boolean",
            "description": "Abort remaining batch steps on JS/file dialog (default true)."
        },
        "stop_on_popup": {
            "type": "boolean",
            "description": "Abort remaining batch steps when a popup opens (default true)."
        },
        "abort_on_no_effect": {
            "type": "boolean",
            "description": "Abort batch if a mutating step has no observable effect (default false)."
        }
    });
    if let Value::Object(m) = core_props {
        props.extend(m);
    }
    if let Value::Object(m) = computer_props {
        props.extend(m);
    }
    json!({
        "type": "object",
        "additionalProperties": false,
        "required": ["action"],
        "properties": Value::Object(props)
    })
}

/// Validate raw model `preview` arguments and return canonical CLI IPC command JSON.
pub fn parse_preview_request(input: &Value) -> Result<Value, String> {
    parse_preview_request_with_env(input, &|k| std::env::var(k).ok())
}

/// Validate raw model `preview` arguments using an injectable env lookup (used by tests & MCP bridge).
pub(crate) fn parse_preview_request_with_env<F: Fn(&str) -> Option<String>>(
    input: &Value,
    env_lookup: &F,
) -> Result<Value, String> {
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
    if let Some(project_key) = env_lookup("SELT_PROJECT_KEY") {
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
            let selector = optional_selector_or_ref(obj, action)?;
            let has_rect = if let Some(rect_val) = obj.get("rect").filter(|v| !v.is_null()) {
                if selector.is_some() {
                    return Err("screenshot cannot specify both selector and rect".to_string());
                }
                let rect_obj = rect_val
                    .as_object()
                    .ok_or_else(|| "rect must be an object with x, y, width, height".to_string())?;
                for (rk, rv) in rect_obj {
                    if !rv.is_null() && !matches!(rk.as_str(), "x" | "y" | "width" | "height") {
                        return Err(format!("rect.{rk} is not supported"));
                    }
                }
                let rx = optional_int(rect_obj, "x", 0, 4096)?
                    .ok_or_else(|| "rect.x is required".to_string())?;
                let ry = optional_int(rect_obj, "y", 0, 4096)?
                    .ok_or_else(|| "rect.y is required".to_string())?;
                let rw = optional_int(rect_obj, "width", 1, 4096)?
                    .ok_or_else(|| "rect.width is required".to_string())?;
                let rh = optional_int(rect_obj, "height", 1, 4096)?
                    .ok_or_else(|| "rect.height is required".to_string())?;
                cmd.insert(
                    "rect".into(),
                    json!({ "x": rx, "y": ry, "width": rw, "height": rh }),
                );
                true
            } else {
                false
            };
            insert_opt_str(&mut cmd, "selector", selector);
            let format = match obj.get("format") {
                None | Some(Value::Null) => None,
                Some(v) => Some(
                    v.as_str()
                        .filter(|f| SCREENSHOT_FORMATS.contains(f))
                        .ok_or_else(|| {
                            format!("format must be one of: {}", SCREENSHOT_FORMATS.join(", "))
                        })?,
                ),
            };
            if let Some(f) = format {
                cmd.insert("format".into(), json!(f));
            }
            if let Some(full_scale) = optional_bool(obj, "full_scale")? {
                cmd.insert("fullScale".into(), json!(full_scale));
            } else if has_rect {
                cmd.insert("fullScale".into(), json!(true));
            }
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
            let delta_since_last = optional_bool(obj, "delta_since_last")?.unwrap_or(false);
            cmd.insert("interactive".into(), json!(interactive));
            cmd.insert("compact".into(), json!(compact));
            cmd.insert("urls".into(), json!(urls));
            if delta_since_last {
                cmd.insert("deltaSinceLast".into(), json!(true));
            }
            insert_opt_str(&mut cmd, "selector", optional_selector_or_ref(obj, action)?);
        }
        "hover" => {
            let sel = optional_selector_or_ref(obj, action)?;
            let x = optional_int(obj, "x", 0, 4096)?;
            let y = optional_int(obj, "y", 0, 4096)?;
            if sel.is_some() && (x.is_some() || y.is_some()) {
                return Err("hover accepts either selector or (x, y), not both".to_string());
            }
            if x.is_some() != y.is_some() {
                return Err("hover requires both x and y when hovering by coordinates".to_string());
            }
            if sel.is_none() && x.is_none() {
                return Err("hover requires either selector or both x and y".to_string());
            }
            insert_opt_str(&mut cmd, "selector", sel);
            if let (Some(cx), Some(cy)) = (x, y) {
                cmd.insert("x".into(), json!(cx));
                cmd.insert("y".into(), json!(cy));
            }
        }
        "click" => {
            let sel = optional_selector_or_ref(obj, action)?;
            let x = optional_int(obj, "x", 0, 4096)?;
            let y = optional_int(obj, "y", 0, 4096)?;
            if sel.is_some() && (x.is_some() || y.is_some()) {
                return Err("click accepts either selector or (x, y), not both".to_string());
            }
            if sel.is_none() && (x.is_none() || y.is_none()) {
                return Err("click requires either selector or both x and y".to_string());
            }
            if x.is_some() != y.is_some() {
                return Err("click requires both x and y when clicking by coordinates".to_string());
            }
            insert_opt_str(&mut cmd, "selector", sel);
            if let (Some(cx), Some(cy)) = (x, y) {
                cmd.insert("x".into(), json!(cx));
                cmd.insert("y".into(), json!(cy));
            }
            if let Some(btn_val) = obj.get("button").filter(|v| !v.is_null()) {
                let btn = btn_val
                    .as_str()
                    .filter(|b| MOUSE_BUTTONS.contains(b))
                    .ok_or_else(|| {
                        format!("button must be one of: {}", MOUSE_BUTTONS.join(", "))
                    })?;
                cmd.insert("button".into(), json!(btn));
            }
            if let Some(clicks) = optional_int(obj, "clicks", 1, 3)? {
                cmd.insert("clicks".into(), json!(clicks));
            }
        }
        "drag" => {
            let from_x = optional_int(obj, "from_x", 0, 4096)?
                .ok_or_else(|| "from_x is required for action=drag".to_string())?;
            let from_y = optional_int(obj, "from_y", 0, 4096)?
                .ok_or_else(|| "from_y is required for action=drag".to_string())?;
            let to_x = optional_int(obj, "to_x", 0, 4096)?
                .ok_or_else(|| "to_x is required for action=drag".to_string())?;
            let to_y = optional_int(obj, "to_y", 0, 4096)?
                .ok_or_else(|| "to_y is required for action=drag".to_string())?;
            cmd.insert("fromX".into(), json!(from_x));
            cmd.insert("fromY".into(), json!(from_y));
            cmd.insert("toX".into(), json!(to_x));
            cmd.insert("toY".into(), json!(to_y));
            if let Some(steps) = optional_int(obj, "drag_steps", 2, 30)? {
                cmd.insert("steps".into(), json!(steps));
            }
        }
        "batch" => {
            let raw_steps = obj
                .get("steps")
                .and_then(Value::as_array)
                .ok_or_else(|| "steps must be a non-empty array for action=batch".to_string())?;
            if raw_steps.is_empty() {
                return Err("batch requires at least one step".to_string());
            }
            if raw_steps.len() > MAX_COMPUTER_BATCH_STEPS {
                return Err(format!(
                    "batch supports at most {MAX_COMPUTER_BATCH_STEPS} steps (got {})",
                    raw_steps.len()
                ));
            }
            let parsed_steps: Vec<PreviewBatchStep> =
                serde_json::from_value(Value::Array(raw_steps.clone()))
                    .map_err(|e| format!("Invalid batch steps: {e}"))?;
            validate_preview_batch_steps(&parsed_steps)?;
            fn validate_agent_batch_steps(steps: &[PreviewBatchStep]) -> Result<(), String> {
                let check_str =
                    |idx: usize, field: &str, val: &str, max: usize| -> Result<(), String> {
                        let trimmed = val.trim();
                        if trimmed.is_empty() {
                            return Err(format!("Step {idx}: {field} must be a non-empty string"));
                        }
                        if trimmed.chars().count() > max {
                            return Err(format!("Step {idx}: {field} must be <= {max} chars"));
                        }
                        if has_control_char(trimmed) {
                            return Err(format!(
                                "Step {idx}: {field} cannot contain control characters"
                            ));
                        }
                        Ok(())
                    };
                let check_coord = |idx: usize, field: &str, v: i32| -> Result<(), String> {
                    if !(0..=4096).contains(&v) {
                        return Err(format!(
                            "Step {idx}: {field} must be an integer from 0 to 4096"
                        ));
                    }
                    Ok(())
                };
                for (idx, step) in steps.iter().enumerate() {
                    match step {
                        PreviewBatchStep::Press { key, selector, .. } => {
                            check_str(idx, "key", key, MAX_KEY_CHARS)?;
                            if let Some(sel) = selector {
                                check_str(idx, "selector", sel, MAX_SELECTOR_CHARS)?;
                            }
                        }
                        PreviewBatchStep::Fill { selector, text, .. } => {
                            if let Some(sel) = selector {
                                check_str(idx, "selector", sel, MAX_SELECTOR_CHARS)?;
                            }
                            if text.contains("{{secret:") {
                                return Err(
                                    "Vaulted {{secret:...}} handles are not allowed inside batch steps; use standalone fill or type"
                                        .to_string(),
                                );
                            }
                            if text.chars().count() > MAX_TEXT_CHARS {
                                return Err(format!(
                                    "Step {idx}: text must be <= {MAX_TEXT_CHARS} chars"
                                ));
                            }
                            if has_disallowed_text_control_char(text) {
                                return Err(format!(
                                    "Step {idx}: text cannot contain control characters"
                                ));
                            }
                        }
                        PreviewBatchStep::Type { selector, text, .. } => {
                            if let Some(sel) = selector {
                                check_str(idx, "selector", sel, MAX_SELECTOR_CHARS)?;
                            }
                            if text.is_empty() {
                                return Err(format!("Step {idx}: text must be a non-empty string"));
                            }
                            if text.contains("{{secret:") {
                                return Err(
                                    "Vaulted {{secret:...}} handles are not allowed inside batch steps; use standalone fill or type"
                                        .to_string(),
                                );
                            }
                            if text.chars().count() > MAX_TEXT_CHARS {
                                return Err(format!(
                                    "Step {idx}: text must be <= {MAX_TEXT_CHARS} chars"
                                ));
                            }
                            if has_disallowed_text_control_char(text) {
                                return Err(format!(
                                    "Step {idx}: text cannot contain control characters"
                                ));
                            }
                        }
                        PreviewBatchStep::Click { selector, x, y, .. }
                        | PreviewBatchStep::Hover { selector, x, y, .. } => {
                            if let Some(sel) = selector {
                                check_str(idx, "selector", sel, MAX_SELECTOR_CHARS)?;
                            }
                            if let (Some(cx), Some(cy)) = (x, y) {
                                check_coord(idx, "x", *cx)?;
                                check_coord(idx, "y", *cy)?;
                            }
                        }
                        PreviewBatchStep::Drag {
                            from_x,
                            from_y,
                            to_x,
                            to_y,
                            steps,
                        } => {
                            check_coord(idx, "from_x", *from_x)?;
                            check_coord(idx, "from_y", *from_y)?;
                            check_coord(idx, "to_x", *to_x)?;
                            check_coord(idx, "to_y", *to_y)?;
                            if let Some(n) = steps
                                && !(2..=30).contains(n)
                            {
                                return Err(format!("Step {idx}: drag steps must be from 2 to 30"));
                            }
                        }
                        PreviewBatchStep::SelectOption {
                            selector,
                            value,
                            label,
                            ..
                        } => {
                            if let Some(sel) = selector {
                                check_str(idx, "selector", sel, MAX_SELECTOR_CHARS)?;
                            }
                            if let Some(v) = value
                                && (v.chars().count() > MAX_TEXT_CHARS
                                    || has_disallowed_text_control_char(v))
                            {
                                return Err(format!("Step {idx}: invalid select_option value"));
                            }
                            if let Some(l) = label {
                                check_str(idx, "label", l, MAX_TEXT_CHARS)?;
                            }
                        }
                        PreviewBatchStep::Scroll {
                            direction,
                            amount,
                            selector,
                        } => {
                            if direction.is_none() && selector.is_none() {
                                return Err(format!(
                                    "Step {idx}: scroll requires direction or selector"
                                ));
                            }
                            if let Some(sel) = selector {
                                check_str(idx, "selector", sel, MAX_SELECTOR_CHARS)?;
                            }
                            if let Some(amt) = amount
                                && !(1..=MAX_SCROLL_AMOUNT as i32).contains(amt)
                            {
                                return Err(format!(
                                    "Step {idx}: scroll amount must be from 1 to {MAX_SCROLL_AMOUNT}"
                                ));
                            }
                        }
                        PreviewBatchStep::Wait {
                            ms,
                            selector,
                            text,
                            timeout_ms,
                            state,
                            url_contains,
                        } => {
                            if let Some(m) = ms
                                && !(1..=MAX_WAIT_MS).contains(m)
                            {
                                return Err(format!(
                                    "Step {idx}: wait ms must be from 1 to {MAX_WAIT_MS}"
                                ));
                            }
                            if let Some(t) = timeout_ms
                                && !(1..=MAX_WAIT_MS).contains(t)
                            {
                                return Err(format!(
                                    "Step {idx}: wait timeout_ms must be from 1 to {MAX_WAIT_MS}"
                                ));
                            }
                            if let Some(sel) = selector {
                                check_str(idx, "selector", sel, MAX_SELECTOR_CHARS)?;
                            }
                            if let Some(txt) = text {
                                check_str(idx, "text", txt, MAX_TEXT_CHARS)?;
                            }
                            if let Some(u) = url_contains {
                                check_str(idx, "url_contains", u, MAX_SELECTOR_CHARS)?;
                            }
                            if let Some(st) = state {
                                if selector.is_none() {
                                    return Err(format!(
                                        "Step {idx}: wait state requires selector"
                                    ));
                                }
                                if !WAIT_STATES.contains(&st.as_str()) {
                                    return Err(format!(
                                        "Step {idx}: wait state must be one of: {}",
                                        WAIT_STATES.join(", ")
                                    ));
                                }
                            }
                        }
                        PreviewBatchStep::IfPresent { selector, then, .. } => {
                            if let Some(sel) = selector {
                                check_str(idx, "selector", sel, MAX_SELECTOR_CHARS)?;
                            }
                            validate_agent_batch_steps(then)?;
                        }
                        PreviewBatchStep::ScrollUntil {
                            selector,
                            text,
                            container,
                            ..
                        } => {
                            if let Some(sel) = selector {
                                check_str(idx, "selector", sel, MAX_SELECTOR_CHARS)?;
                            }
                            if let Some(txt) = text {
                                check_str(idx, "text", txt, MAX_TEXT_CHARS)?;
                            }
                            if let Some(c) = container {
                                check_str(idx, "container", c, MAX_SELECTOR_CHARS)?;
                            }
                        }
                        PreviewBatchStep::Assert {
                            selector,
                            text,
                            url_contains,
                            ..
                        } => {
                            if let Some(sel) = selector {
                                check_str(idx, "selector", sel, MAX_SELECTOR_CHARS)?;
                            }
                            if let Some(txt) = text {
                                check_str(idx, "text", txt, MAX_TEXT_CHARS)?;
                            }
                            if let Some(u) = url_contains {
                                check_str(idx, "url_contains", u, MAX_SELECTOR_CHARS)?;
                            }
                        }
                    }
                }
                Ok(())
            }
            validate_agent_batch_steps(&parsed_steps)?;
            let normalized_steps =
                serde_json::to_value(&parsed_steps).map_err(|e| e.to_string())?;
            cmd.insert("steps".into(), normalized_steps);
            if let Some(obs_val) = obj.get("observe").filter(|v| !v.is_null()) {
                let raw_obs = obs_val
                    .as_str()
                    .ok_or_else(|| "observe must be a string".to_string())?;
                if ComputerObserveMode::parse(raw_obs).is_none() {
                    return Err(format!(
                        "observe must be one of: {}",
                        ComputerObserveMode::ALL.join(", ")
                    ));
                }
                cmd.insert("observe".into(), json!(raw_obs));
            }
            if let Some(v) = optional_bool(obj, "stop_on_navigation")? {
                cmd.insert("stopOnNavigation".into(), json!(v));
            }
            if let Some(v) = optional_bool(obj, "stop_on_dialog")? {
                cmd.insert("stopOnDialog".into(), json!(v));
            }
            if let Some(v) = optional_bool(obj, "stop_on_popup")? {
                cmd.insert("stopOnPopup".into(), json!(v));
            }
            if let Some(v) = optional_bool(obj, "abort_on_no_effect")? {
                cmd.insert("abortOnNoEffect".into(), json!(v));
            }
        }
        "fill" | "type" => {
            let sel = optional_selector_or_ref(obj, action)?
                .ok_or_else(|| "selector is required for action".to_string())?;
            let text = required_input_text(obj, "text", MAX_TEXT_CHARS, action == "fill")?;
            cmd.insert("selector".into(), json!(sel));
            cmd.insert("text".into(), json!(text));
        }
        "press" => {
            let key = required_bounded_string(obj, "key", MAX_KEY_CHARS)?;
            cmd.insert("key".into(), json!(key));
            insert_opt_str(&mut cmd, "selector", optional_selector_or_ref(obj, action)?);
        }
        "wait" => {
            let ms = optional_int(obj, "ms", 1, MAX_WAIT_MS as i64)?;
            let timeout_ms = optional_int(obj, "timeout_ms", 1, MAX_WAIT_MS as i64)?;
            let selector = optional_selector_or_ref(obj, action)?;
            let text = optional_bounded_string(obj, "text", MAX_TEXT_CHARS)?;
            let url_contains = optional_bounded_string(obj, "url_contains", MAX_SELECTOR_CHARS)?;
            let state =
                match obj.get("state") {
                    None | Some(Value::Null) => None,
                    Some(v) => Some(v.as_str().filter(|s| WAIT_STATES.contains(s)).ok_or_else(
                        || format!("state must be one of: {}", WAIT_STATES.join(", ")),
                    )?),
                };
            if state.is_some() && selector.is_none() {
                return Err("wait state requires selector".to_string());
            }
            if ms.is_none() && selector.is_none() && text.is_none() && url_contains.is_none() {
                return Err("wait requires ms, selector, text, or url_contains".to_string());
            }
            if let Some(ms) = ms {
                cmd.insert("ms".into(), json!(ms));
            }
            if let Some(timeout_ms) = timeout_ms {
                cmd.insert("timeoutMs".into(), json!(timeout_ms));
            }
            insert_opt_str(&mut cmd, "selector", selector);
            insert_opt_str(&mut cmd, "text", text);
            if let Some(state) = state {
                cmd.insert("state".into(), json!(state));
            }
            insert_opt_str(&mut cmd, "urlContains", url_contains);
        }
        "select_option" => {
            let sel = optional_selector_or_ref(obj, action)?
                .ok_or_else(|| "selector is required for action".to_string())?;
            let value = optional_input_text(obj, "value", MAX_TEXT_CHARS, true)?;
            let label = optional_bounded_string(obj, "label", MAX_TEXT_CHARS)?;
            if value.is_none() && label.is_none() {
                return Err("select_option requires value or label".to_string());
            }
            cmd.insert("selector".into(), json!(sel));
            insert_opt_str(&mut cmd, "value", value);
            insert_opt_str(&mut cmd, "label", label);
        }
        "get" => {
            let prop = obj
                .get("property")
                .and_then(Value::as_str)
                .filter(|p| GET_PROPERTIES.contains(p))
                .ok_or_else(|| format!("property must be one of: {}", GET_PROPERTIES.join(", ")))?;
            cmd.insert("property".into(), json!(prop));
            insert_opt_str(&mut cmd, "selector", optional_selector_or_ref(obj, action)?);
        }
        "scroll" => {
            let direction = match obj.get("direction") {
                None | Some(Value::Null) => None,
                Some(v) => Some(
                    v.as_str()
                        .filter(|d| SCROLL_DIRECTIONS.contains(d))
                        .ok_or_else(|| {
                            format!("direction must be one of: {}", SCROLL_DIRECTIONS.join(", "))
                        })?,
                ),
            };
            let amount = optional_int(obj, "amount", 1, MAX_SCROLL_AMOUNT)?;
            let selector = optional_selector_or_ref(obj, action)?;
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
                None | Some(Value::Null) => "all",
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

pub fn send_cli_request(
    target: &CliDiscoveryTarget,
    command: &Value,
    timeout: Duration,
) -> Result<CliResponseEnvelope, String> {
    send_cli_request_with_cancel(target, command, timeout, None)
}

#[cfg(unix)]
pub fn send_cli_request_with_cancel(
    target: &CliDiscoveryTarget,
    command: &Value,
    timeout: Duration,
    cancel: Option<&AtomicBool>,
) -> Result<CliResponseEnvelope, String> {
    use std::os::unix::net::UnixStream;

    if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
        return Err("CLI request cancelled".to_string());
    }

    let mut stream =
        UnixStream::connect(&target.socket_path).map_err(|e| format!("CLI connect failed: {e}"))?;
    let _ = stream.set_write_timeout(Some(timeout));

    #[derive(serde::Serialize)]
    struct CliWireRequest<'a> {
        token: &'a str,
        command: &'a Value,
    }
    let mut wire = serde_json::to_vec(&CliWireRequest {
        token: &target.token,
        command,
    })
    .map_err(|e| e.to_string())?;
    wire.push(b'\n');
    stream
        .write_all(&wire)
        .map_err(|e| format!("CLI write failed: {e}"))?;
    stream
        .flush()
        .map_err(|e| format!("CLI flush failed: {e}"))?;

    let deadline = Instant::now() + timeout;
    let mut reader = BufReader::new((&mut stream).take((MAX_CLI_MESSAGE_BYTES + 1) as u64));
    let mut buf = Vec::new();
    loop {
        if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
            return Err("CLI request cancelled".to_string());
        }
        let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
            return Err("CLI read failed: timed out".to_string());
        };
        let slice = if remaining.is_zero() {
            return Err("CLI read failed: timed out".to_string());
        } else if cancel.is_some() {
            remaining.min(CLI_CANCEL_POLL_SLICE)
        } else {
            remaining
        };
        let _ = reader.get_mut().get_mut().set_read_timeout(Some(slice));
        match reader.read_until(b'\n', &mut buf) {
            Ok(0) => {
                if buf.is_empty() {
                    return Err("Selt closed the connection without a response".to_string());
                }
                break;
            }
            Ok(_) => {
                if buf.len() > MAX_CLI_MESSAGE_BYTES {
                    return Err("Response too large".to_string());
                }
                if buf.ends_with(b"\n") {
                    break;
                }
            }
            Err(e) if e.kind() == ErrorKind::WouldBlock || e.kind() == ErrorKind::TimedOut => {
                if buf.len() > MAX_CLI_MESSAGE_BYTES {
                    return Err("Response too large".to_string());
                }
                continue;
            }
            Err(e) => return Err(format!("CLI read failed: {e}")),
        }
    }
    if buf.len() > MAX_CLI_MESSAGE_BYTES {
        return Err("Response too large".to_string());
    }
    let line = std::str::from_utf8(&buf).map_err(|_| "Invalid response from Selt".to_string())?;
    parse_cli_response(line.trim_end_matches(['\r', '\n']))
}

#[cfg(not(unix))]
pub fn send_cli_request_with_cancel(
    _target: &CliDiscoveryTarget,
    _command: &Value,
    _timeout: Duration,
    _cancel: Option<&AtomicBool>,
) -> Result<CliResponseEnvelope, String> {
    Err("Web Preview IPC requires Unix domain sockets".to_string())
}

pub(crate) fn bound_preview_output(raw: &str) -> String {
    // Request 4 extra bytes so we can detect truncation even across a 4-byte UTF-8 boundary.
    let probe = sanitize_preview_multiline_text(raw, PREVIEW_OUTPUT_BYTES.saturating_add(4));
    if probe.len() <= PREVIEW_OUTPUT_BYTES {
        return probe;
    }
    let mut end = PREVIEW_OUTPUT_BYTES;
    while end > 0 && !probe.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}\n[truncated preview output]", &probe[..end])
}

pub(crate) fn frame_preview_output(body: &str) -> String {
    format!("{PREVIEW_OUTPUT_HEADER}\n{body}\n{PREVIEW_OUTPUT_FOOTER}")
}

#[derive(Default)]
struct ApprovedOriginCache {
    next_seq: u64,
    entries: HashMap<String, (u64, HashSet<String>)>,
}

impl ApprovedOriginCache {
    fn contains(&self, sid: &str, origin: &str) -> bool {
        self.entries
            .get(sid)
            .is_some_and(|(_, set)| set.contains(origin))
    }

    fn insert(&mut self, sid: &str, origin: &str) {
        if self.entries.len() >= MAX_APPROVED_ORIGIN_SESSIONS
            && !self.entries.contains_key(sid)
            && let Some(oldest) = self
                .entries
                .iter()
                .min_by_key(|(_, (seq, _))| *seq)
                .map(|(k, _)| k.clone())
        {
            self.entries.remove(&oldest);
        }
        self.next_seq = self.next_seq.wrapping_add(1);
        let seq = self.next_seq;
        self.entries
            .entry(sid.to_string())
            .or_insert_with(|| (seq, HashSet::new()))
            .1
            .insert(origin.to_string());
    }

    fn clear(&mut self, session_id: Option<&str>) {
        match session_id {
            Some(sid) => {
                self.entries.remove(sid);
            }
            None => {
                self.entries.clear();
            }
        }
    }
}

fn session_approved_origins() -> &'static Mutex<ApprovedOriginCache> {
    static CACHE: OnceLock<Mutex<ApprovedOriginCache>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(ApprovedOriginCache::default()))
}

fn is_origin_approved_for_session(session_id: Option<&str>, origin: &str) -> bool {
    let Some(sid) = session_id else {
        return false;
    };
    session_approved_origins()
        .lock()
        .ok()
        .is_some_and(|cache| cache.contains(sid, origin))
}

pub(crate) fn record_origin_approved_for_session(session_id: Option<&str>, origin: &str) {
    let Some(sid) = session_id else {
        return;
    };
    if let Ok(mut cache) = session_approved_origins().lock() {
        cache.insert(sid, origin);
    }
}

/// Clear session-scoped external preview origin approvals (e.g. on `/clear`, `/permissions reset`,
/// or engine reset). Passing `None` clears all cached sessions.
pub fn clear_session_approved_origins(session_id: Option<&str>) {
    if let Ok(mut cache) = session_approved_origins().lock() {
        cache.clear(session_id);
    }
}

pub(crate) fn is_external_origin_allowed(ctx: &ToolContext, origin: &str) -> bool {
    ctx.permission_rules
        .preview_origins
        .iter()
        .any(|r| r == origin)
        || is_origin_approved_for_session(ctx.current_session_id.as_deref(), origin)
}

fn attach_preview_runtime_context(obj: &mut Map<String, Value>, cwd: &std::path::Path) {
    obj.insert("cwd".into(), json!(cwd.to_string_lossy().to_string()));
    if !obj.contains_key("projectId")
        && let Ok(project_key) = std::env::var("SELT_PROJECT_KEY")
    {
        let trimmed = project_key.trim();
        if !trimmed.is_empty() {
            obj.insert("projectId".into(), json!(trimmed));
        }
    }
    if let Ok(tid) = std::env::var("SELT_TERMINAL_ID") {
        let trimmed = tid.trim();
        if !trimmed.is_empty() {
            obj.insert("terminalId".into(), json!(trimmed));
        }
    }
}

pub(crate) fn extract_sidecar_crash_error(resp: &CliResponseEnvelope) -> Option<String> {
    let parsed_msg;
    let data = if let Some(d) = resp.data.as_ref() {
        Some(d)
    } else {
        parsed_msg = resp
            .message
            .as_deref()
            .and_then(|m| serde_json::from_str::<Value>(m).ok());
        parsed_msg.as_ref()
    }?;
    if data.get("sidecarCrashed").and_then(Value::as_bool) != Some(true) {
        return None;
    }
    let detail = data
        .get("sidecarCrashMessage")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .unwrap_or("Web Preview browser engine exited unexpectedly");
    Some(format!(
        "error: Web Preview engine is stopped ({detail}). Do not retry preview until the user restarts the Preview Engine."
    ))
}

fn extract_status_origin(resp: &CliResponseEnvelope) -> Option<(String, bool)> {
    let data_url = resp
        .data
        .as_ref()
        .and_then(|d| d.get("url"))
        .and_then(Value::as_str);
    let parsed_msg;
    let msg_url = if data_url.is_none() {
        parsed_msg = resp
            .message
            .as_deref()
            .and_then(|m| serde_json::from_str::<Value>(m).ok());
        parsed_msg
            .as_ref()
            .and_then(|d| d.get("url"))
            .and_then(Value::as_str)
    } else {
        None
    };
    let url = data_url.or(msg_url)?;
    let norm = normalize_preview_url(url).ok()?;
    let origin = normalize_preview_origin_rule(&norm.url)?;
    Some((origin, norm.is_localhost))
}

/// Issue a preflight `preview status` IPC call to discover the target tab's real origin when the
/// caller omitted `expected_origin`. Never passes `clearErrors` so denied calls stay read-only.
pub(crate) fn preflight_preview_status(
    target: &CliDiscoveryTarget,
    cwd: &std::path::Path,
    preview_id: Option<&str>,
    cancel: &AtomicBool,
) -> Result<(CliResponseEnvelope, Option<(String, bool)>), String> {
    let mut status_cmd = Map::new();
    status_cmd.insert("type".into(), json!("preview"));
    status_cmd.insert("action".into(), json!("status"));
    if let Some(pid) = preview_id {
        status_cmd.insert("previewId".into(), json!(pid));
    }
    attach_preview_runtime_context(&mut status_cmd, cwd);
    let resp = send_cli_request_with_cancel(
        target,
        &Value::Object(status_cmd),
        PREVIEW_REQUEST_TIMEOUT,
        Some(cancel),
    )?;
    let origin = if resp.ok {
        extract_status_origin(&resp)
    } else {
        None
    };
    Ok((resp, origin))
}

pub(crate) fn preview_cmd_uses_secret_handle(action: &str, cmd: &Value) -> bool {
    matches!(action, "fill" | "type")
        && cmd
            .get("text")
            .and_then(Value::as_str)
            .is_some_and(|t| t.contains("{{secret:"))
}

pub(crate) fn preview_request_timeout(action: &str, cmd: &Value) -> Duration {
    match action {
        "handoff" => Duration::from_secs(305),
        "batch" => Duration::from_millis(BATCH_AGENT_TOOL_TIMEOUT_MS),
        "wait" => {
            let ms = cmd.get("ms").and_then(Value::as_u64).unwrap_or(0);
            let timeout_ms = cmd.get("timeoutMs").and_then(Value::as_u64).unwrap_or(0);
            let wait_ms = ms.max(timeout_ms).clamp(0, 60_000);
            Duration::from_millis(wait_ms.saturating_add(11_000)).max(PREVIEW_REQUEST_TIMEOUT)
        }
        _ => PREVIEW_REQUEST_TIMEOUT,
    }
}

struct TempFileGuard(Option<PathBuf>);

impl Drop for TempFileGuard {
    fn drop(&mut self) {
        if let Some(path) = self.0.take() {
            let _ = std::fs::remove_file(path);
        }
    }
}

fn read_bounded_screenshot(path: &std::path::Path) -> std::io::Result<Vec<u8>> {
    let file = std::fs::File::open(path)?;
    let cap_hint = file
        .metadata()
        .map(|m| m.len().min((MAX_SCREENSHOT_BYTES + 1) as u64) as usize)
        .unwrap_or(0);
    let mut bytes = Vec::with_capacity(cap_hint);
    file.take((MAX_SCREENSHOT_BYTES + 1) as u64)
        .read_to_end(&mut bytes)?;
    Ok(bytes)
}

pub(crate) struct EncodedScreenshot {
    pub media_type: String,
    pub data_base64: String,
}

/// Read, bound-check, base64-encode, and unconditionally unlink a temporary screenshot
/// file. The unlink guard is created BEFORE checking cancel so the temp file is never
/// leaked, even on cancel/error paths. Shared by `preview` and `desktop` tools.
pub(crate) fn read_and_unlink_temp_screenshot(
    path: &Path,
    media_type: &str,
    cancel: Option<&AtomicBool>,
    tool_label: &str,
) -> Result<EncodedScreenshot, String> {
    let _screenshot_guard = TempFileGuard(Some(path.to_path_buf()));
    if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
        return Err(format!("error: {tool_label} cancelled"));
    }
    match read_bounded_screenshot(path) {
        Ok(bytes) if bytes.len() > MAX_SCREENSHOT_BYTES => Err(format!(
            "error: screenshot exceeds the {} MiB limit",
            MAX_SCREENSHOT_BYTES / (1024 * 1024)
        )),
        Ok(bytes) if bytes.is_empty() => Err("error: screenshot file was empty".to_string()),
        Ok(bytes) => Ok(EncodedScreenshot {
            media_type: media_type.to_string(),
            data_base64: base64::engine::general_purpose::STANDARD.encode(&bytes),
        }),
        Err(e) => Err(format!("error: failed to read screenshot file: {e}")),
    }
}

/// Read, bound-check, base64-encode, and unconditionally unlink the temporary screenshot file
/// returned by `WebPreviewManager` for `action == "screenshot"`.
pub(crate) fn read_and_unlink_screenshot(
    resp: &CliResponseEnvelope,
    cancel: Option<&AtomicBool>,
) -> Result<Option<EncodedScreenshot>, String> {
    let screenshot_path = resp
        .data
        .as_ref()
        .and_then(|d| d.get("imagePath"))
        .and_then(Value::as_str)
        .map(PathBuf::from);
    let Some(img_path) = screenshot_path.as_deref() else {
        if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
            return Err("error: preview cancelled".to_string());
        }
        return Ok(None);
    };
    let media_type = resp
        .data
        .as_ref()
        .and_then(|d| d.get("mediaType"))
        .and_then(Value::as_str)
        .unwrap_or("image/png");
    read_and_unlink_temp_screenshot(img_path, media_type, cancel, "preview").map(Some)
}

/// Unlink any temporary `imagePath` attached to a response without reading it
/// (e.g. on error envelopes so temp screenshots never leak on disk).
pub(crate) fn unlink_response_screenshot(resp: &CliResponseEnvelope) {
    if let Some(path) = resp
        .data
        .as_ref()
        .and_then(|d| d.get("imagePath"))
        .and_then(Value::as_str)
    {
        let _ = std::fs::remove_file(path);
    }
}

pub(crate) struct ConsumedPreviewResponse {
    pub text: String,
    pub screenshot: Option<EncodedScreenshot>,
    pub is_error: bool,
}

/// Canonical preview response consumer shared by `tools/preview.rs` and `mcp/bridge.rs`.
/// Always unlinks any temporary screenshot file before crash/error checks and preserves
/// partial batch payloads + foveated crops while flagging hard batch aborts as `is_error: true`.
pub(crate) fn consume_preview_response(
    action: &str,
    resp: CliResponseEnvelope,
    cancel: Option<&AtomicBool>,
) -> ConsumedPreviewResponse {
    let has_partial_batch =
        !resp.ok && resp.data.as_ref().is_some_and(|d| d.get("steps").is_some());
    if !resp.ok && !has_partial_batch {
        unlink_response_screenshot(&resp);
        let msg = resp
            .error
            .or(resp.message)
            .unwrap_or_else(|| format!("preview failed (exit {})", resp.exit_code));
        return ConsumedPreviewResponse {
            text: bound_preview_output(&msg),
            screenshot: None,
            is_error: true,
        };
    }
    let has_image_path = resp
        .data
        .as_ref()
        .and_then(|d| d.get("imagePath"))
        .and_then(Value::as_str)
        .is_some();
    let screenshot = if has_image_path {
        match read_and_unlink_screenshot(&resp, cancel) {
            Ok(shot) => shot,
            Err(err) => {
                return ConsumedPreviewResponse {
                    text: bound_preview_output(&err),
                    screenshot: None,
                    is_error: true,
                };
            }
        }
    } else if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
        return ConsumedPreviewResponse {
            text: "error: preview cancelled".to_string(),
            screenshot: None,
            is_error: true,
        };
    } else {
        None
    };

    if action != "status"
        && let Some(crash_err) = extract_sidecar_crash_error(&resp)
    {
        return ConsumedPreviewResponse {
            text: crash_err,
            screenshot: None,
            is_error: true,
        };
    }

    let is_hard_batch_err =
        has_partial_batch || resp.data.as_ref().is_some_and(batch_result_is_hard_error);
    let raw_text = resp
        .message
        .or_else(|| {
            resp.data.map(|mut d| {
                if let Some(map) = d.as_object_mut() {
                    map.remove("imagePath");
                }
                serde_json::to_string(&d).unwrap_or_default()
            })
        })
        .unwrap_or_else(|| "ok".to_string());
    ConsumedPreviewResponse {
        text: bound_preview_output(&raw_text),
        screenshot,
        is_error: is_hard_batch_err,
    }
}

fn format_preview_error_response(resp: CliResponseEnvelope) -> ToolExecResult {
    let consumed = consume_preview_response("error", resp, None);
    ToolExecResult::err(consumed.text)
}

fn format_preview_ok_response(
    action: &str,
    resp: CliResponseEnvelope,
    cancel: &AtomicBool,
) -> ToolExecResult {
    let consumed = consume_preview_response(action, resp, Some(cancel));
    let mut result = if consumed.is_error {
        ToolExecResult::err(consumed.text)
    } else {
        ToolExecResult::ok(consumed.text)
    };
    if let Some(shot) = consumed.screenshot {
        result.images.push(json!({
            "type": "image",
            "source": {
                "type": "base64",
                "media_type": shot.media_type,
                "data": shot.data_base64,
            }
        }));
    }
    result
}

pub fn run_preview(ctx: &ToolContext, input: &Value) -> ToolExecResult {
    run_preview_with_target(ctx, input, discover_cli_target())
}

fn run_preview_with_target(
    ctx: &ToolContext,
    input: &Value,
    target: Option<CliDiscoveryTarget>,
) -> ToolExecResult {
    let mut res = run_preview_inner(ctx, input, target);
    res.content = frame_preview_output(&res.content);
    res
}

fn run_preview_inner(
    ctx: &ToolContext,
    input: &Value,
    target: Option<CliDiscoveryTarget>,
) -> ToolExecResult {
    if ctx.cancel.load(Ordering::Relaxed) {
        return ToolExecResult::err("error: preview cancelled");
    }
    let mut cmd = match parse_preview_request(input) {
        Ok(c) => c,
        Err(err) => return ToolExecResult::refused(format!("error: {err}")),
    };
    let Some(target) = target else {
        return ToolExecResult::err("error: Web Preview is unavailable outside Selt desktop");
    };
    let action = cmd
        .get("action")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    if let Some(obj) = cmd.as_object_mut() {
        attach_preview_runtime_context(obj, &ctx.cwd);
    }

    let mut preflight_resp: Option<CliResponseEnvelope> = None;
    let origin_to_gate: Option<String> = if !matches!(action.as_str(), "open" | "close") {
        if let Some(exp) = cmd.get("expectedOrigin").and_then(Value::as_str) {
            normalize_preview_url(exp)
                .ok()
                .filter(|n| !n.is_localhost)
                .and_then(|n| normalize_preview_origin_rule(&n.url))
        } else {
            let preview_id = cmd
                .get("previewId")
                .and_then(Value::as_str)
                .map(str::to_string);
            match preflight_preview_status(&target, &ctx.cwd, preview_id.as_deref(), &ctx.cancel) {
                Err(err) => return ToolExecResult::err(format!("error: {err}")),
                Ok((resp, origin_info)) => {
                    if !resp.ok {
                        return format_preview_error_response(resp);
                    }
                    if action != "status"
                        && let Some(err) = extract_sidecar_crash_error(&resp)
                    {
                        return ToolExecResult::err(err);
                    }
                    let gate = if let Some((origin, is_localhost)) = origin_info {
                        if !origin.is_empty()
                            && let Some(obj) = cmd.as_object_mut()
                        {
                            obj.insert("expectedOrigin".into(), json!(origin));
                        }
                        (!is_localhost && !origin.is_empty()).then_some(origin)
                    } else {
                        None
                    };
                    preflight_resp = Some(resp);
                    gate
                }
            }
        }
    } else {
        None
    };
    let needs_secret_approval = preview_cmd_uses_secret_handle(&action, &cmd)
        && ctx.permission_mode != AgentPermissionMode::Always;
    if needs_secret_approval {
        let unapproved_origin =
            origin_to_gate.filter(|origin| !is_external_origin_allowed(ctx, origin));
        let selector = cmd.get("selector").and_then(Value::as_str).unwrap_or("?");
        if let Some(origin) = unapproved_origin {
            let approved = ctx.approve_bash.as_ref().is_some_and(|hook| {
                hook(
                    &format!("secret {action}_preview -> {selector} on {origin}"),
                    "injects a vaulted secret handle into a Web Preview input on an external origin not in project previewOrigins",
                )
            });
            if !approved {
                return ToolExecResult::refused(format!(
                    "error: injecting a vaulted secret into Web Preview on {origin} requires approval"
                ));
            }
            record_origin_approved_for_session(ctx.current_session_id.as_deref(), &origin);
        } else {
            let origin_suffix = cmd
                .get("expectedOrigin")
                .and_then(Value::as_str)
                .map(|o| format!(" on {o}"))
                .unwrap_or_default();
            let approved = ctx.approve_bash.as_ref().is_some_and(|hook| {
                hook(
                    &format!("secret {action}_preview -> {selector}{origin_suffix}"),
                    "injects a vaulted secret handle into a Web Preview input",
                )
            });
            if !approved {
                return ToolExecResult::refused(
                    "error: injecting a vaulted secret into Web Preview requires approval",
                );
            }
        }
    }

    let wants_clear_errors = cmd.get("clearErrors").and_then(Value::as_bool) == Some(true);
    if action == "status"
        && !wants_clear_errors
        && let Some(resp) = preflight_resp
    {
        return format_preview_ok_response(&action, resp, &ctx.cancel);
    }

    let timeout = preview_request_timeout(&action, &cmd);
    match send_cli_request_with_cancel(&target, &cmd, timeout, Some(&ctx.cancel)) {
        Ok(resp) => format_preview_ok_response(&action, resp, &ctx.cancel),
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

/// Extract open non-handoff, non-private `previewId`s from a host-assembled `preview` tool result containing `openTabs`.
/// Returns `None` if the tool result does not carry an `openTabs` array.
pub(crate) fn extract_open_preview_ids(content: &str) -> Option<Vec<String>> {
    let trimmed = content.trim();
    let stripped = trimmed
        .strip_prefix(PREVIEW_OUTPUT_HEADER)
        .unwrap_or(trimmed);
    let body = stripped
        .strip_suffix(PREVIEW_OUTPUT_FOOTER)
        .unwrap_or(stripped)
        .trim();
    let parsed: Value = serde_json::from_str(body).ok()?;
    let tabs = parsed.get("openTabs")?.as_array()?;
    let ids = tabs
        .iter()
        .filter(|t| t.get("handoff").and_then(Value::as_bool) != Some(true))
        .filter(|t| t.get("private").and_then(Value::as_bool) != Some(true))
        .filter(|t| t.get("ownedByYou").and_then(Value::as_bool) != Some(false))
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
        } else if action == "close" {
            if input.get("all").and_then(Value::as_bool) == Some(true) {
                open_tabs.clear();
            } else if let Some(pid) = input
                .get("preview_id")
                .and_then(Value::as_str)
                .filter(|id| is_canonical_preview_id(id))
            {
                open_tabs.retain(|id| id != pid);
            }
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
    if action == "handoff" && res.executed {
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
            extract_open_preview_ids(&frame_preview_output(
                "{\"openTabs\":[{\"previewId\":\"preview-1\",\"handoff\":false},{\"previewId\":\"preview-2\",\"handoff\":true},{\"previewId\":\"SPOOFED\",\"handoff\":false}]}"
            )),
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
        let paste_cmd =
            parse_preview_request(&json!({ "action": "press", "key": "Cmd+V" })).unwrap();
        assert_eq!(paste_cmd["key"], "Cmd+V");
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

    #[test]
    fn parse_preview_request_accepts_ref_as_selector_alias() {
        // Standalone actions: `ref` canonicalizes to `selector` in the wire command.
        let click = parse_preview_request(&json!({ "action": "click", "ref": "@e12" })).unwrap();
        assert_eq!(click["selector"], "@e12");
        assert!(click.get("ref").is_none());

        let fill = parse_preview_request(&json!({
            "action": "fill", "ref": "@e3", "text": "a@b.com"
        }))
        .unwrap();
        assert_eq!(fill["selector"], "@e3");

        let shot = parse_preview_request(&json!({ "action": "screenshot", "ref": "@e9" })).unwrap();
        assert_eq!(shot["selector"], "@e9");

        for cmd in [
            json!({ "action": "hover", "ref": "@e1" }),
            json!({ "action": "type", "ref": "@e1", "text": "x" }),
            json!({ "action": "press", "key": "Enter", "ref": "@e1" }),
            json!({ "action": "wait", "ref": "@e1" }),
            json!({ "action": "get", "property": "text", "ref": "@e1" }),
            json!({ "action": "scroll", "ref": "@e1" }),
            json!({ "action": "snapshot", "ref": "@e1" }),
            json!({ "action": "select_option", "ref": "@e1", "value": "us" }),
        ] {
            let parsed = parse_preview_request(&cmd).unwrap();
            assert_eq!(parsed["selector"], "@e1", "{cmd}");
            assert!(parsed.get("ref").is_none(), "{cmd}");
        }

        // Both spellings at once fail closed.
        let err = parse_preview_request(&json!({
            "action": "click", "selector": "#btn", "ref": "@e12"
        }))
        .unwrap_err();
        assert!(
            err.contains("cannot specify both selector and ref"),
            "{err}"
        );
        assert!(
            parse_preview_request(&json!({
                "action": "fill", "selector": "#q", "ref": "@e3", "text": "x"
            }))
            .is_err()
        );

        // Batch steps accept `ref` via the serde alias and normalize to `selector`.
        let batch = parse_preview_request(&json!({
            "action": "batch",
            "steps": [
                { "action": "click", "ref": "@e3" },
                { "action": "fill", "ref": "@e4", "text": "hi" }
            ]
        }))
        .unwrap();
        assert_eq!(batch["steps"][0]["selector"], "@e3");
        assert!(batch["steps"][0].get("ref").is_none());
        assert_eq!(batch["steps"][1]["selector"], "@e4");

        // Batch step with both spellings is rejected by serde (duplicate field).
        assert!(
            parse_preview_request(&json!({
                "action": "batch",
                "steps": [{ "action": "click", "selector": "#a", "ref": "@e1" }]
            }))
            .is_err()
        );

        // Schema advertises the alias.
        let schema = preview_input_schema();
        assert_eq!(schema["properties"]["ref"]["type"], "string");
    }

    #[test]
    fn extract_open_preview_ids_excludes_private_and_handoff_tabs() {
        let payload = frame_preview_output(
            r#"{"openTabs":[{"previewId":"preview-1","handoff":false,"private":false},{"previewId":"preview-2","handoff":true,"private":false},{"previewId":"preview-3","handoff":false,"private":true}]}"#,
        );
        assert_eq!(
            extract_open_preview_ids(&payload),
            Some(vec!["preview-1".to_string()])
        );
    }

    #[test]
    fn bound_preview_output_preserves_newlines_and_marks_truncation() {
        let multiline = "line 1\n\tline 2\nline 3";
        assert_eq!(bound_preview_output(multiline), multiline);

        let exact = "a".repeat(PREVIEW_OUTPUT_BYTES);
        assert_eq!(bound_preview_output(&exact), exact);

        let over = "a".repeat(PREVIEW_OUTPUT_BYTES + 1);
        let bounded = bound_preview_output(&over);
        assert!(bounded.ends_with("\n[truncated preview output]"));
        assert!(bounded.len() <= PREVIEW_OUTPUT_BYTES + "\n[truncated preview output]".len());

        // 4-byte UTF-8 boundary right across PREVIEW_OUTPUT_BYTES.
        let mut utf8_over = "a".repeat(PREVIEW_OUTPUT_BYTES - 1);
        utf8_over.push('🦀');
        let bounded_utf8 = bound_preview_output(&utf8_over);
        assert!(bounded_utf8.ends_with("\n[truncated preview output]"));
    }

    #[test]
    fn parse_preview_request_handles_fill_type_whitespace_nulls_and_new_actions() {
        // fill allows empty string and preserves whitespace, \n, \t.
        let fill_empty = parse_preview_request(&json!({
            "action": "fill",
            "selector": "#q",
            "text": ""
        }))
        .unwrap();
        assert_eq!(fill_empty["text"], "");

        let fill_ws = parse_preview_request(&json!({
            "action": "fill",
            "selector": "#bio",
            "text": "  hello\n\tworld  "
        }))
        .unwrap();
        assert_eq!(fill_ws["text"], "  hello\n\tworld  ");

        let type_ws = parse_preview_request(&json!({
            "action": "type",
            "selector": "#bio",
            "text": "  hi\tthere\n"
        }))
        .unwrap();
        assert_eq!(type_ws["text"], "  hi\tthere\n");

        // type rejects empty string; both reject other C0 controls.
        assert!(
            parse_preview_request(&json!({ "action": "type", "selector": "#q", "text": "" }))
                .is_err()
        );
        assert!(
            parse_preview_request(&json!({ "action": "fill", "selector": "#q", "text": "a\x00b" }))
                .is_err()
        );
        assert!(
            parse_preview_request(&json!({ "action": "type", "selector": "#q", "text": "a\x07b" }))
                .is_err()
        );

        // Value::Null treated identically to omitted fields.
        let scroll = parse_preview_request(&json!({
            "action": "scroll",
            "direction": null,
            "amount": null,
            "selector": "#footer"
        }))
        .unwrap();
        assert!(scroll.get("direction").is_none());
        assert_eq!(scroll["selector"], "#footer");

        let logs = parse_preview_request(&json!({
            "action": "logs",
            "kind": null,
            "clear": null
        }))
        .unwrap();
        assert_eq!(logs["kind"], "all");
        assert_eq!(logs["clear"], false);

        // select_option
        let sel_val = parse_preview_request(&json!({
            "action": "select_option",
            "selector": "#country",
            "value": "us"
        }))
        .unwrap();
        assert_eq!(sel_val["action"], "select_option");
        assert_eq!(sel_val["value"], "us");
        let sel_empty = parse_preview_request(&json!({
            "action": "select_option",
            "selector": "#country",
            "value": ""
        }))
        .unwrap();
        assert_eq!(sel_empty["value"], "");
        let sel_label = parse_preview_request(&json!({
            "action": "select_option",
            "selector": "#country",
            "label": "United States"
        }))
        .unwrap();
        assert_eq!(sel_label["label"], "United States");
        assert!(
            parse_preview_request(&json!({
                "action": "select_option",
                "selector": "#country",
                "value": null,
                "label": null
            }))
            .is_err()
        );

        // wait with timeout_ms, state, url_contains
        let wait_url = parse_preview_request(&json!({
            "action": "wait",
            "url_contains": "/dashboard",
            "timeout_ms": 5000,
            "state": null
        }))
        .unwrap();
        assert_eq!(wait_url["urlContains"], "/dashboard");
        assert_eq!(wait_url["timeoutMs"], 5000);
        let wait_state = parse_preview_request(&json!({
            "action": "wait",
            "selector": "#spinner",
            "state": "hidden"
        }))
        .unwrap();
        assert_eq!(wait_state["state"], "hidden");
        assert!(
            parse_preview_request(&json!({
                "action": "wait",
                "state": "visible"
            }))
            .is_err()
        );

        // screenshot with full_scale and format
        let shot = parse_preview_request(&json!({
            "action": "screenshot",
            "format": "jpeg",
            "full_scale": true
        }))
        .unwrap();
        assert_eq!(shot["format"], "jpeg");
        assert_eq!(shot["fullScale"], true);
        let shot_null = parse_preview_request(&json!({
            "action": "screenshot",
            "format": null,
            "full_scale": null
        }))
        .unwrap();
        assert!(shot_null.get("format").is_none());
        assert!(shot_null.get("fullScale").is_none());
    }

    #[cfg(unix)]
    #[test]
    fn send_cli_request_polls_cancel_and_bounds_oversized_response() {
        use std::os::unix::net::UnixListener;
        use std::sync::Arc;

        let short = &uuid::Uuid::new_v4().simple().to_string()[..8];
        let dir = PathBuf::from("/tmp").join(format!("selt-pi-{short}"));
        std::fs::create_dir_all(&dir).unwrap();
        let sock = dir.join("c.sock");
        let listener = UnixListener::bind(&sock).unwrap();

        let server = std::thread::spawn(move || {
            // 1. Stall until client drops (cancel polling test).
            let (mut s1, _) = listener.accept().unwrap();
            let mut req = String::new();
            let _ = BufReader::new(&mut s1).read_line(&mut req);
            std::thread::sleep(Duration::from_secs(2));
            drop(s1);

            // 2. Oversized response without newline.
            let (mut s2, _) = listener.accept().unwrap();
            let mut req2 = String::new();
            let _ = BufReader::new(&mut s2).read_line(&mut req2);
            let chunk = vec![b'x'; 64 * 1024];
            for _ in 0..((MAX_CLI_MESSAGE_BYTES / chunk.len()) + 2) {
                if s2.write_all(&chunk).is_err() {
                    break;
                }
            }
        });

        let target = CliDiscoveryTarget {
            socket_path: sock,
            token: "tok-1".into(),
        };
        let cancel = Arc::new(AtomicBool::new(false));
        let trigger = Arc::clone(&cancel);
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(120));
            trigger.store(true, Ordering::Relaxed);
        });
        let started = Instant::now();
        let err = send_cli_request_with_cancel(
            &target,
            &json!({"type": "preview", "action": "status"}),
            Duration::from_secs(10),
            Some(&cancel),
        )
        .unwrap_err();
        assert!(err.contains("cancelled"), "got: {err}");
        assert!(started.elapsed() < Duration::from_secs(2));

        let big_err = send_cli_request_with_cancel(
            &target,
            &json!({"type": "preview", "action": "status"}),
            Duration::from_secs(5),
            None,
        )
        .unwrap_err();
        assert!(big_err.contains("Response too large"), "got: {big_err}");

        server.join().unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn run_preview_frames_all_responses_and_caches_origin_approval() {
        use std::collections::BTreeSet;
        use std::os::unix::net::UnixListener;
        use std::sync::Arc;
        use std::sync::atomic::AtomicUsize;

        let short = &uuid::Uuid::new_v4().simple().to_string()[..8];
        let dir = PathBuf::from("/tmp").join(format!("selt-pg-{short}"));
        std::fs::create_dir_all(&dir).unwrap();
        let sock = dir.join("c.sock");
        let listener = UnixListener::bind(&sock).unwrap();
        let server = std::thread::spawn(move || {
            for i in 0..3 {
                let (mut s, _) = listener.accept().unwrap();
                let mut line = String::new();
                let _ = BufReader::new(&mut s).read_line(&mut line);
                let resp = if i == 2 {
                    json!({"ok": false, "exitCode": 1, "error": "boom"})
                } else {
                    json!({"ok": true, "exitCode": 0, "message": format!("ok-{i}")})
                };
                writeln!(s, "{resp}").unwrap();
            }
        });

        let prompts = Arc::new(AtomicUsize::new(0));
        let prompts_ref = Arc::clone(&prompts);
        let sid = format!("sess-preview-{}", uuid::Uuid::new_v4().simple());
        let ctx = ToolContext {
            cwd: dir.clone(),
            allow_paths: BTreeSet::new(),
            protected_paths: BTreeSet::new(),
            skills: Vec::new(),
            permission_mode: AgentPermissionMode::Ask,
            permission_rules: Default::default(),
            cancel: Arc::new(AtomicBool::new(false)),
            approve_bash: Some(Arc::new(move |cmd, _| {
                prompts_ref.fetch_add(1, Ordering::Relaxed);
                cmd.contains("https://example.com")
            })),
            subagent_claims_ctx: None,
            sessions_root: None,
            current_session_id: Some(sid),
            provider: None,
            worldline_candidate: false,
            project_key: None,
            memory_root: None,
        };
        let target = CliDiscoveryTarget {
            socket_path: sock,
            token: "tok".into(),
        };

        // 1. fill with {{secret:...}} on external origin triggers ONE combined prompt.
        let r1 = run_preview_with_target(
            &ctx,
            &json!({
                "action": "fill",
                "selector": "#pw",
                "text": "{{secret:sec_12345678}}",
                "expected_origin": "https://example.com"
            }),
            Some(target.clone()),
        );
        assert!(!r1.is_error, "got: {}", r1.content);
        assert!(r1.content.starts_with(PREVIEW_OUTPUT_HEADER));
        assert!(r1.content.ends_with(PREVIEW_OUTPUT_FOOTER));
        assert_eq!(prompts.load(Ordering::Relaxed), 1);

        // 2. Subsequent read (snapshot) on the same external origin reuses session approval (no prompt).
        let r2 = run_preview_with_target(
            &ctx,
            &json!({
                "action": "snapshot",
                "expected_origin": "https://example.com"
            }),
            Some(target.clone()),
        );
        assert!(!r2.is_error, "got: {}", r2.content);
        assert_eq!(prompts.load(Ordering::Relaxed), 1);

        // 3. Error response is also framed.
        let r3 = run_preview_with_target(
            &ctx,
            &json!({
                "action": "click",
                "selector": "#missing",
                "expected_origin": "https://example.com"
            }),
            Some(target),
        );
        assert!(r3.is_error);
        assert!(r3.content.starts_with(PREVIEW_OUTPUT_HEADER));
        assert!(r3.content.contains("boom"));
        assert!(r3.content.ends_with(PREVIEW_OUTPUT_FOOTER));

        server.join().unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn reconcile_open_preview_tabs_clears_on_close_without_open_tabs() {
        let mut tracked = vec!["preview-1".to_string(), "preview-2".to_string()];
        reconcile_open_preview_tabs(
            &mut tracked,
            &json!({"action": "close", "preview_id": "preview-1"}),
            &ToolExecResult::ok(frame_preview_output("{\"closed\":true}")),
        );
        assert_eq!(tracked, vec!["preview-2".to_string()]);
        reconcile_open_preview_tabs(
            &mut tracked,
            &json!({"action": "close", "all": true}),
            &ToolExecResult::ok(frame_preview_output("{\"closed\":true}")),
        );
        assert!(tracked.is_empty());
    }

    #[test]
    fn extract_open_preview_ids_excludes_unowned_tabs_and_reconcile_guards_refused_handoff() {
        let payload = frame_preview_output(
            r#"{"openTabs":[{"previewId":"preview-1","ownedByYou":true},{"previewId":"preview-2","ownedByYou":false},{"previewId":"preview-3"}]}"#,
        );
        assert_eq!(
            extract_open_preview_ids(&payload),
            Some(vec!["preview-1".to_string(), "preview-3".to_string()])
        );

        let mut tracked = vec!["preview-1".to_string(), "preview-2".to_string()];
        reconcile_open_preview_tabs(
            &mut tracked,
            &json!({"action": "handoff", "preview_id": "preview-2", "reason": "login"}),
            &ToolExecResult::refused("error: external preview origin requires approval"),
        );
        assert_eq!(
            tracked,
            vec!["preview-1".to_string(), "preview-2".to_string()]
        );

        reconcile_open_preview_tabs(
            &mut tracked,
            &json!({"action": "handoff", "preview_id": "preview-2", "reason": "login"}),
            &ToolExecResult::err("error: preview handoff timed out"),
        );
        assert_eq!(tracked, vec!["preview-1".to_string()]);
    }

    #[test]
    fn preview_request_timeouts_match_headroom_contract() {
        assert_eq!(
            preview_request_timeout("status", &json!({})),
            Duration::from_secs(30)
        );
        assert_eq!(
            preview_request_timeout("handoff", &json!({})),
            Duration::from_secs(305)
        );
        assert_eq!(
            preview_request_timeout("wait", &json!({"ms": 1_000})),
            Duration::from_secs(30)
        );
        assert_eq!(
            preview_request_timeout("wait", &json!({"ms": 20_000})),
            Duration::from_secs(31)
        );
        assert_eq!(
            preview_request_timeout("wait", &json!({"timeoutMs": 60_000})),
            Duration::from_secs(71)
        );
        assert_eq!(
            preview_request_timeout("wait", &json!({"ms": 99_999})),
            Duration::from_secs(71)
        );
    }

    #[test]
    fn approved_origin_cache_clears_and_evicts_oldest_only() {
        let mut cache = ApprovedOriginCache::default();
        for i in 0..MAX_APPROVED_ORIGIN_SESSIONS {
            cache.insert(&format!("s-{i}"), "https://a.example");
        }
        assert!(cache.contains("s-0", "https://a.example"));
        // Inserting one more evicts only the oldest entry (0), keeping 1..MAX.
        cache.insert(
            &format!("s-{MAX_APPROVED_ORIGIN_SESSIONS}"),
            "https://a.example",
        );
        assert!(!cache.contains("s-0", "https://a.example"));
        assert!(cache.contains("s-1", "https://a.example"));
        assert!(cache.contains(
            &format!("s-{MAX_APPROVED_ORIGIN_SESSIONS}"),
            "https://a.example"
        ));

        cache.clear(Some("s-1"));
        assert!(!cache.contains("s-1", "https://a.example"));
        assert!(cache.contains("s-2", "https://a.example"));

        cache.clear(None);
        assert!(cache.entries.is_empty());

        // Exercise global clear_session_approved_origins for a single unique session ID.
        let sid = format!("global-clear-{}", uuid::Uuid::new_v4().simple());
        record_origin_approved_for_session(Some(&sid), "https://b.example");
        assert!(is_origin_approved_for_session(
            Some(&sid),
            "https://b.example"
        ));
        clear_session_approved_origins(Some(&sid));
        assert!(!is_origin_approved_for_session(
            Some(&sid),
            "https://b.example"
        ));
    }

    #[test]
    fn screenshot_guard_unlinks_on_cancel_and_reads_bounded() {
        let dir = PathBuf::from("/tmp").join(format!(
            "selt-shot-guard-{}",
            &uuid::Uuid::new_v4().simple().to_string()[..8]
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let shot = dir.join("s.png");
        std::fs::write(&shot, b"png-bytes").unwrap();

        let cancel = AtomicBool::new(true);
        let resp = CliResponseEnvelope {
            ok: true,
            exit_code: 0,
            message: None,
            error: None,
            data: Some(json!({ "imagePath": shot.to_string_lossy(), "mediaType": "image/png" })),
        };
        let res = format_preview_ok_response("screenshot", resp, &cancel);
        assert!(res.is_error);
        assert!(
            !shot.exists(),
            "screenshot temp file must be unlinked on cancel"
        );

        let big = dir.join("big.png");
        let file = std::fs::File::create(&big).unwrap();
        file.set_len((MAX_SCREENSHOT_BYTES + 4096) as u64).unwrap();
        let bytes = read_bounded_screenshot(&big).unwrap();
        assert_eq!(bytes.len(), MAX_SCREENSHOT_BYTES + 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn run_preview_preflights_status_when_expected_origin_omitted() {
        use std::collections::BTreeSet;
        use std::os::unix::net::UnixListener;
        use std::sync::Arc;
        use std::sync::atomic::AtomicUsize;

        let short = &uuid::Uuid::new_v4().simple().to_string()[..8];
        let dir = PathBuf::from("/tmp").join(format!("selt-pf-{short}"));
        std::fs::create_dir_all(&dir).unwrap();
        let sock = dir.join("c.sock");
        let listener = UnixListener::bind(&sock).unwrap();

        let server = std::thread::spawn(move || {
            let accept_one = |listener: &UnixListener| -> Value {
                let (mut s, _) = listener.accept().unwrap();
                let mut line = String::new();
                let _ = BufReader::new(&mut s).read_line(&mut line);
                let req: Value = serde_json::from_str(&line).unwrap();
                let cmd = &req["command"];
                let resp = match cmd["action"].as_str().unwrap_or("") {
                    "status" => json!({
                        "ok": true,
                        "exitCode": 0,
                        "data": { "previewId": "preview-1", "url": "https://ext.example.com/app", "openTabs": [] }
                    }),
                    "reload" => {
                        assert_eq!(cmd["expectedOrigin"], "https://ext.example.com");
                        json!({"ok": true, "exitCode": 0, "message": "reloaded"})
                    }
                    "fill" => {
                        assert_eq!(cmd["expectedOrigin"], "https://ext.example.com");
                        json!({"ok": true, "exitCode": 0, "message": "filled"})
                    }
                    "close" => {
                        assert!(cmd.get("expectedOrigin").is_none());
                        json!({"ok": true, "exitCode": 0, "message": "closed"})
                    }
                    other => panic!("unexpected action: {other}"),
                };
                writeln!(s, "{resp}").unwrap();
                req
            };
            // 1. status -> 1 IPC call (no prompt, returned directly)
            let r1 = accept_one(&listener);
            assert_eq!(r1["command"]["action"], "status");
            // 2. reload -> preflight status + reload with pinned expectedOrigin (no prompt)
            let r2 = accept_one(&listener);
            assert_eq!(r2["command"]["action"], "status");
            let r3 = accept_one(&listener);
            assert_eq!(r3["command"]["action"], "reload");
            // 3. fill with secret (denied) -> preflight status only (fill refused before IPC)
            let r4 = accept_one(&listener);
            assert_eq!(r4["command"]["action"], "status");
            // 4. fill with secret (approved) -> preflight status + fill with pinned expectedOrigin
            let r5 = accept_one(&listener);
            assert_eq!(r5["command"]["action"], "status");
            let r6 = accept_one(&listener);
            assert_eq!(r6["command"]["action"], "fill");
            // 5. close -> 1 IPC call (no preflight)
            let r7 = accept_one(&listener);
            assert_eq!(r7["command"]["action"], "close");
        });

        let target = CliDiscoveryTarget {
            socket_path: sock,
            token: "tok".into(),
        };
        let sid = format!("sess-pf-{}", uuid::Uuid::new_v4().simple());
        let prompts = Arc::new(AtomicUsize::new(0));
        let prompts_ref = Arc::clone(&prompts);
        let deny_ctx = ToolContext {
            cwd: dir.clone(),
            allow_paths: BTreeSet::new(),
            protected_paths: BTreeSet::new(),
            skills: Vec::new(),
            permission_mode: AgentPermissionMode::Ask,
            permission_rules: Default::default(),
            cancel: Arc::new(AtomicBool::new(false)),
            approve_bash: Some(Arc::new(move |cmd, _| {
                prompts_ref.fetch_add(1, Ordering::Relaxed);
                assert!(cmd.contains("https://ext.example.com"), "got: {cmd}");
                false
            })),
            subagent_claims_ctx: None,
            sessions_root: None,
            current_session_id: Some(sid.clone()),
            provider: None,
            worldline_candidate: false,
            project_key: None,
            memory_root: None,
        };
        let ok_status = run_preview_with_target(
            &deny_ctx,
            &json!({"action": "status"}),
            Some(target.clone()),
        );
        assert!(!ok_status.is_error, "{}", ok_status.content);
        assert!(ok_status.content.contains("https://ext.example.com/app"));
        assert_eq!(prompts.load(Ordering::Relaxed), 0);

        let ok_reload = run_preview_with_target(
            &deny_ctx,
            &json!({"action": "reload"}),
            Some(target.clone()),
        );
        assert!(!ok_reload.is_error, "{}", ok_reload.content);
        assert_eq!(prompts.load(Ordering::Relaxed), 0);

        let denied_secret = run_preview_with_target(
            &deny_ctx,
            &json!({
                "action": "fill",
                "selector": "#pw",
                "text": "{{secret:sec_12345678}}"
            }),
            Some(target.clone()),
        );
        assert!(denied_secret.is_error && !denied_secret.executed);
        assert_eq!(prompts.load(Ordering::Relaxed), 1);

        let prompts_ref2 = Arc::clone(&prompts);
        let allow_ctx = ToolContext {
            approve_bash: Some(Arc::new(move |cmd, _| {
                prompts_ref2.fetch_add(1, Ordering::Relaxed);
                cmd.contains("https://ext.example.com")
            })),
            ..deny_ctx
        };
        let ok_fill = run_preview_with_target(
            &allow_ctx,
            &json!({
                "action": "fill",
                "selector": "#pw",
                "text": "{{secret:sec_12345678}}"
            }),
            Some(target.clone()),
        );
        assert!(!ok_fill.is_error, "{}", ok_fill.content);
        assert_eq!(prompts.load(Ordering::Relaxed), 2);

        let ok_close =
            run_preview_with_target(&allow_ctx, &json!({"action": "close"}), Some(target));
        assert!(!ok_close.is_error, "{}", ok_close.content);

        server.join().unwrap();
        clear_session_approved_origins(Some(&sid));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn run_preview_fails_fast_before_approval_when_sidecar_crashed() {
        use std::collections::BTreeSet;
        use std::os::unix::net::UnixListener;
        use std::sync::Arc;
        use std::sync::atomic::AtomicUsize;

        let short = &uuid::Uuid::new_v4().simple().to_string()[..8];
        let dir = PathBuf::from("/tmp").join(format!("selt-sc-{short}"));
        std::fs::create_dir_all(&dir).unwrap();
        let sock = dir.join("c.sock");
        let listener = UnixListener::bind(&sock).unwrap();

        let server = std::thread::spawn(move || {
            let (mut s, _) = listener.accept().unwrap();
            let mut line = String::new();
            let _ = BufReader::new(&mut s).read_line(&mut line);
            let resp = json!({
                "ok": true,
                "exitCode": 0,
                "data": {
                    "previewId": "preview-1",
                    "url": "https://ext.example.com/app",
                    "openTabs": [],
                    "sidecarCrashed": true,
                    "sidecarCrashMessage": "cef::initialize returned 0"
                }
            });
            writeln!(s, "{resp}").unwrap();
        });

        let target = CliDiscoveryTarget {
            socket_path: sock,
            token: "tok".into(),
        };
        let prompts = Arc::new(AtomicUsize::new(0));
        let prompts_ref = Arc::clone(&prompts);
        let ctx = ToolContext {
            cwd: dir.clone(),
            allow_paths: BTreeSet::new(),
            protected_paths: BTreeSet::new(),
            skills: Vec::new(),
            permission_mode: AgentPermissionMode::Ask,
            permission_rules: Default::default(),
            cancel: Arc::new(AtomicBool::new(false)),
            approve_bash: Some(Arc::new(move |_, _| {
                prompts_ref.fetch_add(1, Ordering::Relaxed);
                true
            })),
            subagent_claims_ctx: None,
            sessions_root: None,
            current_session_id: None,
            provider: None,
            worldline_candidate: false,
            project_key: None,
            memory_root: None,
        };

        let res = run_preview_with_target(
            &ctx,
            &json!({"action": "click", "selector": "#btn"}),
            Some(target),
        );
        assert!(res.is_error, "expected error, got: {}", res.content);
        assert!(
            res.content.contains("Web Preview engine is stopped"),
            "unexpected content: {}",
            res.content
        );
        assert_eq!(
            prompts.load(Ordering::Relaxed),
            0,
            "approve_bash must not be called when the preview engine is stopped"
        );

        server.join().unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn parse_preview_supports_batch_click_xy_drag_rect_and_blocks_batch_secrets() {
        let env = |_: &str| None;

        // Coordinate click with button & double-click.
        let click_xy = parse_preview_request_with_env(
            &json!({"action": "click", "x": 120, "y": 240, "button": "right", "clicks": 2}),
            &env,
        )
        .unwrap();
        assert_eq!(click_xy["x"], 120);
        assert_eq!(click_xy["y"], 240);
        assert_eq!(click_xy["button"], "right");
        assert_eq!(click_xy["clicks"], 2);

        // Drag with drag_steps.
        let drag = parse_preview_request_with_env(
            &json!({"action": "drag", "from_x": 10, "from_y": 20, "to_x": 300, "to_y": 400, "drag_steps": 8}),
            &env,
        )
        .unwrap();
        assert_eq!(drag["fromX"], 10);
        assert_eq!(drag["toY"], 400);
        assert_eq!(drag["steps"], 8);

        // Screenshot rect defaults fullScale=true.
        let shot = parse_preview_request_with_env(
            &json!({"action": "screenshot", "rect": {"x": 10, "y": 20, "width": 100, "height": 50}}),
            &env,
        )
        .unwrap();
        assert_eq!(shot["fullScale"], true);
        assert_eq!(shot["rect"]["width"], 100);

        // Batch accepts valid steps and rejects vaulted secrets / paste chords.
        let batch = parse_preview_request_with_env(
            &json!({
                "action": "batch",
                "steps": [
                    {"action": "fill", "selector": "#email", "text": "a@b.com"},
                    {"action": "click", "x": 50, "y": 60}
                ],
                "observe": "snapshot_and_screenshot"
            }),
            &env,
        )
        .unwrap();
        assert_eq!(batch["observe"], "snapshot_and_screenshot");
        assert_eq!(batch["steps"].as_array().unwrap().len(), 2);

        assert!(
            parse_preview_request_with_env(
                &json!({
                    "action": "batch",
                    "steps": [{"action": "fill", "selector": "#pw", "text": "{{secret:sec_abc}}"}]
                }),
                &env
            )
            .is_err()
        );
        assert!(
            parse_preview_request_with_env(
                &json!({
                    "action": "batch",
                    "steps": [{"action": "press", "key": "Meta+v"}]
                }),
                &env
            )
            .is_ok()
        );
        assert!(!is_host_assembled_preview_action("batch"));
        assert_eq!(
            preview_request_timeout("batch", &batch),
            Duration::from_millis(BATCH_AGENT_TOOL_TIMEOUT_MS)
        );
    }
}
