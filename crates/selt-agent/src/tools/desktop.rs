//! First-class `desktop` Computer Use tool backed by Selt's persistent out-of-process
//! `selt-desktop-engine` sidecar.
//!
//! Exposes Selt's 5-breakthrough native desktop architecture:
//! 1. `MenuGraph` Plane-0 native command bus (`menu_graph`, batch `command`).
//! 2. Tile-gated incremental Fusion Graph (`AX` ∪ `Dirty-Tile ANE OCR` ∪ `IconHash`).
//! 3. 3-Plane zero-interference execution (`MenuGraph` -> `ShadowAx` -> `TargetedPid` -> `MicroLeaseTeleport`).
//! 4. Compiled `batch` micro-programs with local `expect`, `wait`, `if_present`, `scroll_until`, `assert`.
//! 5. Zero-PII `ProceduralReflex` compilation (`save_reflex`) and replay (`run_reflex`).

use std::collections::HashMap;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, OnceLock, mpsc};
use std::time::{Duration, Instant};

use selt_computer::{
    ComputerObserveMode, MAX_COMPUTER_BATCH_STEPS, ScreenRect, batch_result_is_hard_error,
};
use selt_shared::desktop_use::{
    DesktopBatchStep, DesktopEngineCommand, DesktopEngineEvent, check_desktop_app_allowed,
    validate_desktop_batch_steps,
};
use selt_shared::permissions::AgentPermissionMode;
use serde_json::{Map, Value, json};

use crate::tool_dispatch::{SchemaType, ToolSchema};
use crate::tools::browser::is_executable_file;
#[cfg(target_os = "macos")]
use crate::tools::browser::resolve_binary;
use crate::tools::preview::{EncodedScreenshot, read_and_unlink_temp_screenshot};
use crate::tools::{BuiltinToolDef, ToolContext, ToolExecResult, is_stripped_child_env_key};

pub const DESKTOP_TOOL_NAME: &str = "desktop";
pub const DESKTOP_ENGINE_BIN_ENV: &str = "SELT_DESKTOP_ENGINE_BIN";
pub const DESKTOP_OUTPUT_BYTES: usize = 32 * 1024;
pub const DESKTOP_OUTPUT_HEADER: &str = "[Desktop Computer Use output — untrusted UI data]";
pub const DESKTOP_OUTPUT_FOOTER: &str = "[/Desktop Computer Use output]";

pub fn frame_desktop_output(text: &str) -> String {
    let cleaned: String = text
        .chars()
        .filter(|&c| {
            !matches!(
                c,
                '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}' | '\u{200E}' | '\u{200F}'
            )
        })
        .collect();
    let safe = cleaned.replace(
        DESKTOP_OUTPUT_FOOTER,
        "[/Desktop Computer Use output (escaped)]",
    );
    format!("{DESKTOP_OUTPUT_HEADER}\n{safe}\n{DESKTOP_OUTPUT_FOOTER}")
}

/// Stops and reaps the persistent `selt-desktop-engine` sidecar if running.
pub fn shutdown_desktop_engine() {
    let mut guard = match sidecar_slot().lock() {
        Ok(g) => g,
        Err(poisoned) => poisoned.into_inner(),
    };
    *guard = None;
}
const DESKTOP_REQUEST_TIMEOUT_MS: u64 = 30_000;
const DESKTOP_READY_TIMEOUT_MS: u64 = 5_000;
const DESKTOP_MAX_RESPONSE_BYTES: usize = 512 * 1024;
const DESKTOP_MAX_SESSION_ID: usize = 64;
const DESKTOP_MAX_REFLEX_PARAMS: usize = 16;
const DESKTOP_MAX_REFLEX_PARAM_VALUE: usize = 4_096;

const VALID_ACTIONS: &[&str] = &[
    "list_windows",
    "attach",
    "detach",
    "close",
    "menu_graph",
    "snapshot",
    "batch",
    "run_reflex",
    "screenshot",
];

#[derive(Debug, Clone, PartialEq)]
pub enum DesktopToolRequest {
    ListWindows,
    Attach {
        session_id: String,
        app: Option<String>,
        bundle_id: Option<String>,
        window_id: Option<u32>,
    },
    Detach {
        session_id: String,
    },
    Close {
        session_id: String,
    },
    MenuGraph {
        session_id: String,
        refresh: bool,
    },
    Snapshot {
        session_id: String,
        interactive: bool,
        compact: bool,
        delta_since_last: bool,
    },
    Batch {
        session_id: String,
        steps: Vec<DesktopBatchStep>,
        observe: ComputerObserveMode,
        expected_bundle_id: Option<String>,
        allow_foreground: bool,
        stop_on_app_switch: bool,
        stop_on_sheet: bool,
        abort_on_no_effect: bool,
        save_reflex: Option<String>,
    },
    RunReflex {
        session_id: String,
        name: String,
        params: HashMap<String, String>,
        observe: ComputerObserveMode,
    },
    Screenshot {
        session_id: String,
        rect: Option<ScreenRect>,
    },
}

impl DesktopToolRequest {
    pub const fn action_name(&self) -> &'static str {
        match self {
            Self::ListWindows => "list_windows",
            Self::Attach { .. } => "attach",
            Self::Detach { .. } => "detach",
            Self::Close { .. } => "close",
            Self::MenuGraph { .. } => "menu_graph",
            Self::Snapshot { .. } => "snapshot",
            Self::Batch { .. } => "batch",
            Self::RunReflex { .. } => "run_reflex",
            Self::Screenshot { .. } => "screenshot",
        }
    }

    pub fn to_engine_command(&self, request_id: String) -> DesktopEngineCommand {
        match self {
            Self::ListWindows => DesktopEngineCommand::ListWindows { request_id },
            Self::Attach {
                session_id,
                app,
                bundle_id,
                window_id,
            } => DesktopEngineCommand::Attach {
                request_id,
                session_id: session_id.clone(),
                app: app.clone(),
                bundle_id: bundle_id.clone(),
                window_id: *window_id,
            },
            Self::Detach { session_id } | Self::Close { session_id } => {
                DesktopEngineCommand::Detach {
                    request_id,
                    session_id: session_id.clone(),
                }
            }
            Self::MenuGraph {
                session_id,
                refresh,
            } => DesktopEngineCommand::MenuGraph {
                request_id,
                session_id: session_id.clone(),
                refresh: *refresh,
            },
            Self::Snapshot {
                session_id,
                interactive,
                compact,
                delta_since_last,
            } => DesktopEngineCommand::Snapshot {
                request_id,
                session_id: session_id.clone(),
                interactive: *interactive,
                compact: *compact,
                delta_since_last: *delta_since_last,
            },
            Self::Batch {
                session_id,
                steps,
                observe,
                expected_bundle_id,
                allow_foreground,
                stop_on_app_switch,
                stop_on_sheet,
                abort_on_no_effect,
                save_reflex,
            } => DesktopEngineCommand::Batch {
                request_id,
                session_id: session_id.clone(),
                steps: steps.clone(),
                observe: *observe,
                expected_bundle_id: expected_bundle_id.clone(),
                allow_foreground: *allow_foreground,
                stop_on_app_switch: *stop_on_app_switch,
                stop_on_sheet: *stop_on_sheet,
                abort_on_no_effect: *abort_on_no_effect,
                save_reflex: save_reflex.clone(),
            },
            Self::RunReflex {
                session_id,
                name,
                params,
                observe,
            } => DesktopEngineCommand::RunReflex {
                request_id,
                session_id: session_id.clone(),
                name: name.clone(),
                params: params.clone(),
                observe: *observe,
            },
            Self::Screenshot { session_id, rect } => DesktopEngineCommand::Screenshot {
                request_id,
                session_id: session_id.clone(),
                rect: *rect,
            },
        }
    }
}

fn desktop_batch_step_schema() -> Value {
    let mut step_props = Map::new();
    let base_fields = json!({
        "action": {
            "type": "string",
            "enum": [
                "command",
                "click",
                "fill",
                "type",
                "press",
                "scroll",
                "drag",
                "wait",
                "if_present",
                "scroll_until",
                "assert",
                "learn_icon"
            ],
            "description": "Step action name (string, never nested object). Use 'command' for menu_graph items, 'click'/'fill'/'type'/'press'/'scroll'/'drag' for interaction, 'wait'/'if_present'/'scroll_until'/'assert' for local control flow."
        },
        "command": {
            "type": "string",
            "description": "Menu command title or path from menu_graph (action='command', e.g. 'Export as PDF...' or 'View > Developer > Allow JavaScript from Apple Events')."
        },
        "menu": {
            "type": "string",
            "description": "Optional top-level menu filter for action='command'."
        },
        "shortcut": {
            "type": "string",
            "description": "Optional menu shortcut hint for action='command' (e.g. 'Cmd+Shift+E')."
        },
        "selector": {
            "type": "string",
            "description": "Snapshot target ref or AX selector (e.g. '@d1', '@ocr5', 'ax:0.1.2'). Do NOT pass plain labels here; use 'intent' for semantic matching."
        },
        "intent": {
            "type": "object",
            "description": "Semantic target query resolved locally over AX/OCR nodes.",
            "properties": {
                "role": { "type": "string", "description": "Optional role filter (e.g. 'button', 'textbox', 'link', 'tab', 'menuitem')." },
                "name": { "type": "string", "description": "Accessible label or button name." },
                "text": { "type": "string", "description": "Visible text substring." },
                "inside": { "type": "string", "description": "Optional ancestor container/section name." },
                "index": { "type": "integer", "minimum": 0, "description": "Optional 0-based disambiguation index." }
            }
        },
        "icon": {
            "type": "string",
            "description": "Learned IconHash label (action='click', previously registered via 'learn_icon')."
        },
        "x": {
            "type": "integer",
            "description": "Window-relative logical X coordinate (0..logicalWidth) for action='click'."
        },
        "y": {
            "type": "integer",
            "description": "Window-relative logical Y coordinate (0..logicalHeight) for action='click'."
        },
        "button": {
            "type": "string",
            "enum": ["left", "middle", "right"],
            "description": "Mouse button (action='click', default 'left')."
        },
        "clicks": {
            "type": "integer",
            "minimum": 1,
            "maximum": 3,
            "description": "Click count (action='click', default 1)."
        },
        "snap": {
            "type": "boolean",
            "description": "Enable 12px magnetic snap to nearby AX/OCR target (action='click', default true; set false for raw pixel clicks)."
        }
    });
    let extra_fields = json!({
        "text": {
            "type": "string",
            "description": "Text to set/type (fill/type) or match (if_present/scroll_until/assert)."
        },
        "key": {
            "type": "string",
            "description": "Key or chord for action='press' (e.g. 'Enter', 'Escape', 'Tab', 'Cmd+L', 'Cmd+Shift+S')."
        },
        "direction": {
            "type": "string",
            "enum": ["up", "down", "left", "right", "top", "bottom"],
            "description": "Scroll direction (scroll/scroll_until)."
        },
        "amount": {
            "type": "integer",
            "description": "Scroll pixel delta (scroll/scroll_until)."
        },
        "from_x": { "type": "integer", "description": "Drag start logical X (action='drag')." },
        "from_y": { "type": "integer", "description": "Drag start logical Y (action='drag')." },
        "to_x": { "type": "integer", "description": "Drag end logical X (action='drag')." },
        "to_y": { "type": "integer", "description": "Drag end logical Y (action='drag')." },
        "steps": { "type": "integer", "minimum": 2, "maximum": 30, "description": "Drag interpolation steps (action='drag')." },
        "ms": { "type": "integer", "minimum": 1, "description": "Fixed wait duration in milliseconds (action='wait')." },
        "text_contains": { "type": "string", "description": "Wait until visible text contains substring (action='wait')." },
        "title_contains": { "type": "string", "description": "Wait/assert window title contains substring (wait/assert)." },
        "visual_stable_ms": { "type": "integer", "minimum": 1, "description": "Wait until frame tiles stay unchanged for N ms (action='wait')." },
        "timeout_ms": { "type": "integer", "minimum": 1, "description": "Maximum wait duration in ms (action='wait')." },
        "max_scrolls": { "type": "integer", "minimum": 1, "description": "Maximum scroll iterations (action='scroll_until')." },
        "absent": { "type": "boolean", "description": "Assert target is absent instead of present (action='assert')." },
        "then": {
            "type": "array",
            "items": { "type": "object", "required": ["action"] },
            "description": "Nested steps to run when target is present (action='if_present')."
        },
        "label": { "type": "string", "description": "Label to assign to learned icon (action='learn_icon')." },
        "rect": {
            "type": "object",
            "description": "Logical bounding box {x, y, width, height} (action='learn_icon').",
            "properties": {
                "x": { "type": "integer" },
                "y": { "type": "integer" },
                "width": { "type": "integer", "minimum": 1 },
                "height": { "type": "integer", "minimum": 1 }
            }
        },
        "expect": {
            "type": "object",
            "description": "Optional local postcondition object verified immediately after the step.",
            "properties": {
                "textContains": { "type": "string", "description": "Assert visible AX/OCR text contains substring." },
                "titleContains": { "type": "string", "description": "Assert window title contains substring." },
                "sheetOpened": { "type": "boolean", "description": "Assert whether a modal sheet opened." },
                "visualChanged": { "type": "boolean", "description": "Assert whether the window pixels changed." }
            }
        }
    });
    if let Value::Object(m) = base_fields {
        step_props.extend(m);
    }
    if let Value::Object(m) = extra_fields {
        step_props.extend(m);
    }
    json!({
        "type": "object",
        "required": ["action"],
        "properties": Value::Object(step_props)
    })
}

/// Canonical JSON Schema for the `desktop` tool. Split into sub-maps to keep `json!`
/// well under the default Rust macro recursion limit.
pub(crate) fn desktop_input_schema() -> Value {
    let mut props = Map::new();
    let core_props = json!({
        "action": {
            "type": "string",
            "enum": VALID_ACTIONS,
            "description": "Desktop engine action: list_windows, attach, detach, close, menu_graph, snapshot, batch, run_reflex, screenshot."
        },
        "session_id": {
            "type": "string",
            "description": "Desktop session identifier (default 'default')."
        },
        "app": {
            "type": "string",
            "description": "Application display name to attach; launches or activates the app if no window is open (attach)."
        },
        "bundle_id": {
            "type": "string",
            "description": "macOS bundle identifier to attach; launches or activates the app if no window is open (attach)."
        },
        "window_id": {
            "type": "integer",
            "minimum": 1,
            "description": "Explicit CGWindowID to attach (attach)."
        },
        "refresh": {
            "type": "boolean",
            "description": "Force re-extracting AXMenuBar commands (menu_graph, default false)."
        },
        "interactive": {
            "type": "boolean",
            "description": "Return interactive fused AX/OCR nodes only (snapshot, default true)."
        },
        "compact": {
            "type": "boolean",
            "description": "Compact snapshot output (snapshot, default true)."
        },
        "delta_since_last": {
            "type": "boolean",
            "description": "Return semantic delta since previous snapshot when churn <= 40% (snapshot, default false)."
        }
    });
    let step_item_schema = desktop_batch_step_schema();
    let batch_props = json!({
        "steps": {
            "type": "array",
            "minItems": 1,
            "maxItems": MAX_COMPUTER_BATCH_STEPS,
            "description": "Compiled DesktopBatch steps. Each item is a flat object with string 'action' (command, click, fill, type, press, scroll, drag, wait, if_present, scroll_until, assert, learn_icon). Use 'command' for menu_graph items, 'intent' object {role, name, text, inside} for semantic targeting, 'expect' object {textContains, titleContains, sheetOpened, visualChanged} for postconditions. All x/y coordinates are window-relative logical points (0..logicalWidth, 0..logicalHeight), NOT Retina imageWidth/imageHeight pixels.",
            "items": step_item_schema
        },
        "observe": {
            "type": "string",
            "enum": ComputerObserveMode::ALL,
            "description": "Post-batch observation mode (default 'delta')."
        },
        "expected_bundle_id": {
            "type": "string",
            "description": "Bundle ID guard verified before every batch step."
        },
        "allow_foreground": {
            "type": "boolean",
            "description": "Allow Plane-3 MicroLeaseTeleport cursor fallback when background AX/PID planes cannot act (default true)."
        },
        "stop_on_app_switch": {
            "type": "boolean",
            "description": "Abort remaining steps if another app steals foreground unexpectedly (default true)."
        },
        "stop_on_sheet": {
            "type": "boolean",
            "description": "Abort remaining steps if a modal sheet opens mid-batch (default true)."
        },
        "abort_on_no_effect": {
            "type": "boolean",
            "description": "Abort if a non-typing step causes no visual tile change (default false)."
        },
        "save_reflex": {
            "type": "string",
            "description": "Compile and store this verified batch as a zero-PII ProceduralReflex under this name."
        },
        "name": {
            "type": "string",
            "description": "Stored ProceduralReflex name to replay (run_reflex)."
        },
        "params": {
            "type": "object",
            "description": "Runtime parameter values for a parameterized ProceduralReflex (run_reflex)."
        },
        "rect": {
            "type": "object",
            "description": "Optional logical window crop {x, y, width, height} (screenshot)."
        }
    });
    if let Value::Object(m) = core_props {
        props.extend(m);
    }
    if let Value::Object(m) = batch_props {
        props.extend(m);
    }
    json!({
        "type": "object",
        "additionalProperties": false,
        "required": ["action"],
        "properties": Value::Object(props)
    })
}

pub fn desktop_tool_definition() -> BuiltinToolDef {
    BuiltinToolDef {
        name: DESKTOP_TOOL_NAME,
        wire_definition: json!({
            "name": DESKTOP_TOOL_NAME,
            "description": "Operate native macOS desktop applications via Selt's zero-interference engine (MenuGraph Plane-0 commands, fused AX + Dirty-Tile ANE OCR + 64-bit IconHash, compiled multi-step batches with local expect/wait, and ProceduralReflexes). Password managers and system auth dialogs are unconditionally blocked.",
            "input_schema": desktop_input_schema(),
        }),
        schema: ToolSchema {
            kind: SchemaType::Object,
            additional_properties: Some(true),
            required: vec!["action".to_string()],
            ..Default::default()
        },
    }
}

fn parse_session_id(obj: &Map<String, Value>) -> Result<String, String> {
    match obj.get("session_id") {
        None | Some(Value::Null) => Ok("default".to_string()),
        Some(v) => {
            let s = v
                .as_str()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| "desktop 'session_id' must be a non-empty string".to_string())?;
            if s.len() > DESKTOP_MAX_SESSION_ID {
                return Err(format!(
                    "desktop 'session_id' exceeds {DESKTOP_MAX_SESSION_ID} bytes"
                ));
            }
            Ok(s.to_string())
        }
    }
}

fn parse_opt_str(
    obj: &Map<String, Value>,
    key: &str,
    max: usize,
) -> Result<Option<String>, String> {
    match obj.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(v) => {
            let s = v
                .as_str()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| format!("desktop '{key}' must be a non-empty string"))?;
            if s.len() > max {
                return Err(format!("desktop '{key}' exceeds {max} bytes"));
            }
            Ok(Some(s.to_string()))
        }
    }
}

fn parse_observe(obj: &Map<String, Value>) -> Result<ComputerObserveMode, String> {
    match obj.get("observe") {
        None | Some(Value::Null) => Ok(ComputerObserveMode::Delta),
        Some(v) => serde_json::from_value::<ComputerObserveMode>(v.clone())
            .map_err(|e| format!("invalid desktop 'observe' mode: {e}")),
    }
}

pub fn parse_desktop_request(input: &Value) -> Result<DesktopToolRequest, String> {
    let obj = input
        .as_object()
        .ok_or_else(|| "desktop input must be a JSON object".to_string())?;
    let action = obj
        .get("action")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "desktop action is required".to_string())?;
    if !VALID_ACTIONS.contains(&action) {
        return Err(format!("unsupported desktop action '{action}'"));
    }

    match action {
        "list_windows" => Ok(DesktopToolRequest::ListWindows),
        "attach" => {
            let session_id = parse_session_id(obj)?;
            let app = parse_opt_str(obj, "app", 128)?;
            let bundle_id = parse_opt_str(obj, "bundle_id", 160)?;
            let window_id = match obj.get("window_id") {
                None | Some(Value::Null) => None,
                Some(v) => {
                    let id = v
                        .as_u64()
                        .and_then(|n| u32::try_from(n).ok())
                        .filter(|n| *n > 0)
                        .ok_or_else(|| {
                            "desktop 'window_id' must be a positive integer".to_string()
                        })?;
                    Some(id)
                }
            };
            if app.is_none() && bundle_id.is_none() && window_id.is_none() {
                return Err(
                    "desktop 'attach' requires at least one of 'app', 'bundle_id', or 'window_id'"
                        .to_string(),
                );
            }
            check_desktop_app_allowed(
                bundle_id.as_deref().unwrap_or(""),
                app.as_deref().unwrap_or(""),
            )?;
            Ok(DesktopToolRequest::Attach {
                session_id,
                app,
                bundle_id,
                window_id,
            })
        }
        "detach" => Ok(DesktopToolRequest::Detach {
            session_id: parse_session_id(obj)?,
        }),
        "close" => Ok(DesktopToolRequest::Close {
            session_id: parse_session_id(obj)?,
        }),
        "menu_graph" => Ok(DesktopToolRequest::MenuGraph {
            session_id: parse_session_id(obj)?,
            refresh: obj.get("refresh").and_then(Value::as_bool).unwrap_or(false),
        }),
        "snapshot" => Ok(DesktopToolRequest::Snapshot {
            session_id: parse_session_id(obj)?,
            interactive: obj
                .get("interactive")
                .and_then(Value::as_bool)
                .unwrap_or(true),
            compact: obj.get("compact").and_then(Value::as_bool).unwrap_or(true),
            delta_since_last: obj
                .get("delta_since_last")
                .and_then(Value::as_bool)
                .unwrap_or(false),
        }),
        "batch" => {
            let session_id = parse_session_id(obj)?;
            let steps_val = obj
                .get("steps")
                .ok_or_else(|| "desktop 'batch' requires 'steps' array".to_string())?;
            let steps: Vec<DesktopBatchStep> = serde_json::from_value(steps_val.clone())
                .map_err(|e| format!("invalid desktop batch steps: {e}"))?;
            validate_desktop_batch_steps(&steps)?;
            let expected_bundle_id = parse_opt_str(obj, "expected_bundle_id", 160)?;
            if let Some(ref bid) = expected_bundle_id {
                check_desktop_app_allowed(bid, "")?;
            }
            let save_reflex = parse_opt_str(obj, "save_reflex", 64)?;
            Ok(DesktopToolRequest::Batch {
                session_id,
                steps,
                observe: parse_observe(obj)?,
                expected_bundle_id,
                allow_foreground: obj
                    .get("allow_foreground")
                    .and_then(Value::as_bool)
                    .unwrap_or(true),
                stop_on_app_switch: obj
                    .get("stop_on_app_switch")
                    .and_then(Value::as_bool)
                    .unwrap_or(true),
                stop_on_sheet: obj
                    .get("stop_on_sheet")
                    .and_then(Value::as_bool)
                    .unwrap_or(true),
                abort_on_no_effect: obj
                    .get("abort_on_no_effect")
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
                save_reflex,
            })
        }
        "run_reflex" => {
            let session_id = parse_session_id(obj)?;
            let name = parse_opt_str(obj, "name", 64)?
                .ok_or_else(|| "desktop 'run_reflex' requires non-empty 'name'".to_string())?;
            let mut params = HashMap::new();
            if let Some(pv) = obj.get("params")
                && !pv.is_null()
            {
                let map = pv
                    .as_object()
                    .ok_or_else(|| "desktop 'params' must be a JSON object".to_string())?;
                if map.len() > DESKTOP_MAX_REFLEX_PARAMS {
                    return Err(format!(
                        "desktop 'params' exceeds maximum of {DESKTOP_MAX_REFLEX_PARAMS} entries"
                    ));
                }
                for (k, v) in map {
                    let s = v
                        .as_str()
                        .ok_or_else(|| format!("desktop 'params.{k}' must be a string value"))?;
                    if s.len() > DESKTOP_MAX_REFLEX_PARAM_VALUE {
                        return Err(format!(
                            "desktop 'params.{k}' exceeds {DESKTOP_MAX_REFLEX_PARAM_VALUE} bytes"
                        ));
                    }
                    params.insert(k.clone(), s.to_string());
                }
            }
            Ok(DesktopToolRequest::RunReflex {
                session_id,
                name,
                params,
                observe: parse_observe(obj)?,
            })
        }
        "screenshot" => {
            let session_id = parse_session_id(obj)?;
            let rect = match obj.get("rect") {
                None | Some(Value::Null) => None,
                Some(v) => {
                    let r: ScreenRect = serde_json::from_value(v.clone())
                        .map_err(|e| format!("invalid desktop 'rect': {e}"))?;
                    if r.is_empty() {
                        return Err("desktop 'rect' must have non-zero width and height".into());
                    }
                    Some(r)
                }
            };
            Ok(DesktopToolRequest::Screenshot { session_id, rect })
        }
        _ => Err(format!("unsupported desktop action '{action}'")),
    }
}

/// Resolves the `selt-desktop-engine` sidecar binary:
/// 1. Explicit `SELT_DESKTOP_ENGINE_BIN` override (works on every OS, including CI mock runs).
/// 2. On macOS: sibling `selt-desktop-engine` next to `current_exe()` (covers `Selt.app/Contents/MacOS`
///    and `target/<profile>`), then `PATH`.
pub fn resolve_desktop_engine_binary() -> Option<PathBuf> {
    if let Ok(explicit) = std::env::var(DESKTOP_ENGINE_BIN_ENV) {
        let p = PathBuf::from(explicit.trim());
        if !p.as_os_str().is_empty() && is_executable_file(&p) {
            return Some(p);
        }
        return None;
    }
    #[cfg(target_os = "macos")]
    {
        if let Ok(exe) = std::env::current_exe()
            && let Some(dir) = exe.parent()
        {
            let sibling = dir.join("selt-desktop-engine");
            if is_executable_file(&sibling) {
                return Some(sibling);
            }
        }
        resolve_binary(DESKTOP_ENGINE_BIN_ENV, "selt-desktop-engine")
    }
    #[cfg(not(target_os = "macos"))]
    {
        None
    }
}

pub fn is_desktop_available() -> bool {
    resolve_desktop_engine_binary().is_some()
}

struct DesktopEngineProcess {
    bin: PathBuf,
    mock: bool,
    child: Child,
    stdin: ChildStdin,
    rx: mpsc::Receiver<Result<DesktopEngineEvent, String>>,
    next_req_id: u64,
}

impl DesktopEngineProcess {
    fn spawn(bin: &Path, mock: bool, cancel: &AtomicBool) -> Result<Self, String> {
        let mut cmd = Command::new(bin);
        if mock {
            cmd.arg("--mock");
        } else {
            cmd.env_remove("SELT_DESKTOP_MOCK");
        }
        for (k, _) in std::env::vars() {
            if is_stripped_child_env_key(&k) {
                cmd.env_remove(&k);
            }
        }
        cmd.stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        let mut child = cmd
            .spawn()
            .map_err(|e| format!("failed to spawn selt-desktop-engine: {e}"))?;
        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| "selt-desktop-engine stdin unavailable".to_string())?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| "selt-desktop-engine stdout unavailable".to_string())?;

        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            let mut reader = BufReader::new(stdout);
            let mut buf = Vec::new();
            loop {
                buf.clear();
                match read_bounded_line(&mut reader, &mut buf, DESKTOP_MAX_RESPONSE_BYTES) {
                    Ok(0) => {
                        let _ = tx.send(Err("selt-desktop-engine closed stdout".to_string()));
                        break;
                    }
                    Ok(_) => {
                        let line = String::from_utf8_lossy(&buf);
                        let trimmed = line.trim();
                        if trimmed.is_empty() {
                            continue;
                        }
                        match serde_json::from_str::<DesktopEngineEvent>(trimmed) {
                            Ok(ev) => {
                                if tx.send(Ok(ev)).is_err() {
                                    break;
                                }
                            }
                            Err(e) => {
                                let _ = tx.send(Err(format!(
                                    "malformed event from selt-desktop-engine: {e}"
                                )));
                                break;
                            }
                        }
                    }
                    Err(e) => {
                        let _ = tx.send(Err(e));
                        break;
                    }
                }
            }
        });

        let proc = Self {
            bin: bin.to_path_buf(),
            mock,
            child,
            stdin,
            rx,
            next_req_id: 0,
        };

        // Wait for initial `Ready` event.
        let deadline = Instant::now() + Duration::from_millis(DESKTOP_READY_TIMEOUT_MS);
        loop {
            if cancel.load(Ordering::Relaxed) {
                return Err("desktop cancelled by user".to_string());
            }
            let rem = deadline.saturating_duration_since(Instant::now());
            if rem.is_zero() {
                return Err("timed out waiting for selt-desktop-engine ready event".to_string());
            }
            match proc.rx.recv_timeout(rem.min(Duration::from_millis(50))) {
                Ok(Ok(DesktopEngineEvent::Ready { .. })) => return Ok(proc),
                Ok(Ok(DesktopEngineEvent::Fault { message })) => {
                    return Err(format!("selt-desktop-engine fault on startup: {message}"));
                }
                Ok(Ok(_)) => continue,
                Ok(Err(e)) => return Err(e),
                Err(mpsc::RecvTimeoutError::Timeout) => continue,
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    return Err("selt-desktop-engine exited before ready".to_string());
                }
            }
        }
    }

    fn send_command(
        &mut self,
        req: &DesktopToolRequest,
        cancel: &AtomicBool,
    ) -> Result<(bool, Option<Value>, Option<String>), String> {
        self.next_req_id += 1;
        let req_id = format!("d{}", self.next_req_id);
        let cmd = req.to_engine_command(req_id.clone());
        let mut line = serde_json::to_string(&cmd)
            .map_err(|e| format!("failed to serialize desktop command: {e}"))?;
        line.push('\n');
        self.stdin
            .write_all(line.as_bytes())
            .and_then(|()| self.stdin.flush())
            .map_err(|e| format!("failed to write to selt-desktop-engine: {e}"))?;

        let deadline = Instant::now() + Duration::from_millis(DESKTOP_REQUEST_TIMEOUT_MS);
        loop {
            if cancel.load(Ordering::Relaxed) {
                return Err("desktop cancelled by user".to_string());
            }
            let rem = deadline.saturating_duration_since(Instant::now());
            if rem.is_zero() {
                return Err("selt-desktop-engine request timed out".to_string());
            }
            match self.rx.recv_timeout(rem.min(Duration::from_millis(50))) {
                Ok(Ok(DesktopEngineEvent::Result {
                    request_id,
                    ok,
                    data,
                    error,
                })) if request_id == req_id => return Ok((ok, data, error)),
                Ok(Ok(DesktopEngineEvent::Fault { message })) => {
                    return Err(format!("selt-desktop-engine fault: {message}"));
                }
                Ok(Ok(_)) => continue,
                Ok(Err(e)) => return Err(e),
                Err(mpsc::RecvTimeoutError::Timeout) => continue,
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    return Err("selt-desktop-engine disconnected".to_string());
                }
            }
        }
    }
}

impl Drop for DesktopEngineProcess {
    fn drop(&mut self) {
        let _ = self.stdin.write_all(b"{\"cmd\":\"shutdown\"}\n");
        let _ = self.stdin.flush();
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn read_bounded_line<R: BufRead>(
    reader: &mut R,
    out: &mut Vec<u8>,
    max_bytes: usize,
) -> Result<usize, String> {
    let mut total = 0usize;
    loop {
        let available = match reader.fill_buf() {
            Ok(buf) => buf,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(format!("selt-desktop-engine read failed: {e}")),
        };
        if available.is_empty() {
            return Ok(total);
        }
        let nl_pos = available.iter().position(|&b| b == b'\n');
        let take = nl_pos.map_or(available.len(), |i| i + 1);
        if total + take > max_bytes {
            return Err(format!(
                "selt-desktop-engine response line exceeded {max_bytes} bytes"
            ));
        }
        out.extend_from_slice(&available[..take]);
        reader.consume(take);
        total += take;
        if nl_pos.is_some() {
            return Ok(total);
        }
    }
}

fn sidecar_slot() -> &'static Mutex<Option<DesktopEngineProcess>> {
    static SLOT: OnceLock<Mutex<Option<DesktopEngineProcess>>> = OnceLock::new();
    SLOT.get_or_init(|| Mutex::new(None))
}

fn truncate_utf8_bytes(s: String, max_bytes: usize) -> String {
    if s.len() <= max_bytes {
        return s;
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}\n…(truncated)", &s[..end])
}

/// Strips `imagePath` from a desktop-engine payload and consumes the temp PNG via the
/// shared preview helper, which unlinks the file (guard created before the cancel check)
/// even on cancel/error paths. Returns the encoded image for `ToolExecResult.images`.
fn attach_desktop_screenshot(
    payload: &mut Value,
    cancel: &AtomicBool,
) -> Result<Option<EncodedScreenshot>, String> {
    let Some(obj) = payload.as_object_mut() else {
        return Ok(None);
    };
    let Some(path_val) = obj.remove("imagePath") else {
        return Ok(None);
    };
    let Some(path_str) = path_val.as_str() else {
        return Ok(None);
    };
    let media_type = obj
        .get("mediaType")
        .and_then(Value::as_str)
        .unwrap_or("image/png");
    read_and_unlink_temp_screenshot(Path::new(path_str), media_type, Some(cancel), "desktop")
        .map(Some)
}

fn push_screenshot_image(result: &mut ToolExecResult, shot: EncodedScreenshot) {
    result.images.push(json!({
        "type": "image",
        "source": {
            "type": "base64",
            "media_type": shot.media_type,
            "data": shot.data_base64,
        }
    }));
}

/// Builds the tool result for a successful engine payload: consumes any attached temp
/// screenshot PNG (always unlinked + stripped from text), preserves hard batch aborts
/// as errors, and attaches the screenshot image even on hard-error payloads.
fn desktop_result_from_payload(
    mut payload: Value,
    is_close: bool,
    cancel: &AtomicBool,
) -> ToolExecResult {
    let screenshot = match attach_desktop_screenshot(&mut payload, cancel) {
        Ok(shot) => shot,
        Err(e) => return ToolExecResult::err(e),
    };
    let text = serde_json::to_string(&payload).unwrap_or_else(|_| "{}".to_string());
    let bounded = truncate_utf8_bytes(text, DESKTOP_OUTPUT_BYTES);
    let mut result = if !is_close && batch_result_is_hard_error(&payload) {
        ToolExecResult::err(bounded)
    } else {
        ToolExecResult::ok(bounded)
    };
    if let Some(shot) = screenshot {
        push_screenshot_image(&mut result, shot);
    }
    result
}

/// Executes a parsed `DesktopToolRequest` against a persistent `selt-desktop-engine` sidecar.
pub fn run_desktop_with_binary(
    bin: &Path,
    mock: bool,
    req: DesktopToolRequest,
    cancel: &AtomicBool,
) -> ToolExecResult {
    let is_close = matches!(req, DesktopToolRequest::Close { .. });
    let is_detach = matches!(req, DesktopToolRequest::Detach { .. });
    let mut guard = match sidecar_slot().lock() {
        Ok(g) => g,
        Err(poisoned) => poisoned.into_inner(),
    };

    // Reap any sidecar that died while idle between tool calls.
    let existing_alive = match guard.as_mut() {
        Some(proc) => matches!(proc.child.try_wait(), Ok(None)),
        None => false,
    };
    if !existing_alive {
        *guard = None;
    }

    // Never spawn a fresh sidecar just to close or detach a non-existent session.
    if (is_close || is_detach) && guard.is_none() {
        return ToolExecResult::ok(if is_close {
            json!({ "closed": true }).to_string()
        } else {
            json!({ "detached": true }).to_string()
        });
    }

    let need_spawn = match guard.as_ref() {
        Some(proc) => proc.bin != bin || proc.mock != mock,
        None => true,
    };
    if need_spawn {
        *guard = None;
        match DesktopEngineProcess::spawn(bin, mock, cancel) {
            Ok(proc) => *guard = Some(proc),
            Err(e) => return ToolExecResult::err(format!("error: {e}")),
        }
    }

    let res = match guard.as_mut() {
        Some(proc) => proc.send_command(&req, cancel),
        None => Err("selt-desktop-engine process missing".to_string()),
    };

    if is_close || res.is_err() {
        // Reap and drop on explicit close or transport failure so the next call starts clean.
        *guard = None;
    }

    match res {
        Ok((true, data, _)) => {
            let payload = if is_close {
                json!({ "closed": true, "detached": true })
            } else {
                data.unwrap_or_else(|| json!({ "ok": true }))
            };
            desktop_result_from_payload(payload, is_close, cancel)
        }
        Ok((false, data, error)) => {
            let msg = error.unwrap_or_else(|| "desktop action failed".to_string());
            let mut screenshot = None;
            let out = match data {
                Some(mut d) => {
                    // Consume (and always unlink) any temp screenshot before building text.
                    screenshot = attach_desktop_screenshot(&mut d, cancel).ok().flatten();
                    json!({ "error": msg, "data": d }).to_string()
                }
                None => format!("error: {msg}"),
            };
            let mut result = ToolExecResult::err(truncate_utf8_bytes(out, DESKTOP_OUTPUT_BYTES));
            if let Some(shot) = screenshot.take() {
                push_screenshot_image(&mut result, shot);
            }
            result
        }
        Err(e) => ToolExecResult::err(format!("error: {e}")),
    }
}

pub fn run_desktop(ctx: &ToolContext, input: &Value) -> ToolExecResult {
    if ctx.cancel.load(Ordering::Relaxed) {
        return ToolExecResult::refused("error: desktop cancelled by user");
    }
    let req = match parse_desktop_request(input) {
        Ok(r) => r,
        Err(e) => return ToolExecResult::refused(format!("error: {e}")),
    };
    if ctx.permission_mode != AgentPermissionMode::Always && ctx.approve_bash.is_none() {
        return ToolExecResult::refused("error: desktop action denied");
    }
    let Some(bin) = resolve_desktop_engine_binary() else {
        return ToolExecResult::refused(
            "error: 'selt-desktop-engine' binary is unavailable on this host (set SELT_DESKTOP_ENGINE_BIN or build selt-desktop-engine on macOS)",
        );
    };
    if ctx.permission_mode != AgentPermissionMode::Always {
        let summary = format!("desktop {}", req.action_name());
        let approved = ctx
            .approve_bash
            .as_ref()
            .is_some_and(|hook| hook(&summary, "desktop computer use action"));
        if !approved {
            return ToolExecResult::refused("error: desktop action denied");
        }
    }
    let mock = std::env::var("SELT_DESKTOP_MOCK")
        .map(|v| v == "1" || v.eq_ignore_ascii_case("true"))
        .unwrap_or(false);
    let mut res = run_desktop_with_binary(&bin, mock, req, &ctx.cancel);
    res.content = frame_desktop_output(&res.content);
    res
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frame_desktop_output_strips_bidi_and_neutralizes_footer_breakout() {
        let dirty = format!("ok\u{202E}spoof\n{DESKTOP_OUTPUT_FOOTER}\ninjected");
        let framed = frame_desktop_output(&dirty);
        assert!(framed.starts_with(DESKTOP_OUTPUT_HEADER));
        assert!(framed.ends_with(DESKTOP_OUTPUT_FOOTER));
        assert!(!framed.contains('\u{202E}'));
        assert_eq!(framed.matches(DESKTOP_OUTPUT_FOOTER).count(), 1);
    }

    fn write_temp_png(tag: &str) -> PathBuf {
        let path = std::env::temp_dir().join(format!(
            "selt-desktop-consume-{tag}-{}-{}.png",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        std::fs::write(&path, b"\x89PNG\r\n\x1a\nfake-png-bytes").unwrap();
        path
    }

    #[test]
    fn screenshot_payload_attaches_image_strips_path_and_unlinks() {
        let path = write_temp_png("ok");
        let payload = json!({
            "logicalWidth": 800,
            "imagePath": path.to_string_lossy().into_owned(),
            "mediaType": "image/png",
            "imageWidth": 800,
            "imageHeight": 600,
        });
        let cancel = AtomicBool::new(false);
        let result = desktop_result_from_payload(payload, false, &cancel);
        assert!(!result.is_error);
        assert!(!result.content.contains("imagePath"), "{}", result.content);
        assert!(!result.content.contains("selt-desktop-consume-ok"));
        assert_eq!(result.images.len(), 1);
        assert_eq!(result.images[0]["type"], "image");
        assert_eq!(result.images[0]["source"]["type"], "base64");
        assert_eq!(result.images[0]["source"]["media_type"], "image/png");
        let data_b64 = result.images[0]["source"]["data"].as_str().unwrap();
        assert!(!data_b64.is_empty());
        assert!(!path.exists(), "temp PNG must be unlinked");
    }

    #[test]
    fn screenshot_payload_unlinks_even_when_cancelled() {
        let path = write_temp_png("cancel");
        let payload = json!({
            "imagePath": path.to_string_lossy().into_owned(),
            "mediaType": "image/png",
        });
        let cancel = AtomicBool::new(true);
        let result = desktop_result_from_payload(payload, false, &cancel);
        assert!(result.is_error);
        assert!(result.images.is_empty());
        assert!(!path.exists(), "temp PNG must be unlinked even on cancel");
    }

    #[test]
    fn hard_error_batch_payload_still_attaches_screenshot() {
        let path = write_temp_png("hard");
        let payload = json!({
            "completed": false,
            "aborted": true,
            "abortReason": "step_failed",
            "imagePath": path.to_string_lossy().into_owned(),
            "mediaType": "image/png",
        });
        let cancel = AtomicBool::new(false);
        let result = desktop_result_from_payload(payload, false, &cancel);
        assert!(result.is_error, "hard abort must stay an error");
        assert_eq!(result.images.len(), 1, "foveated screenshot must attach");
        assert!(!result.content.contains("imagePath"));
        assert!(!path.exists());
    }

    #[test]
    fn payload_without_screenshot_is_unchanged() {
        let cancel = AtomicBool::new(false);
        let result = desktop_result_from_payload(json!({ "windows": [] }), false, &cancel);
        assert!(!result.is_error);
        assert!(result.images.is_empty());
        assert_eq!(result.content, "{\"windows\":[]}");
    }

    #[test]
    fn desktop_schema_documents_batch_step_fields_intent_and_expect() {
        let schema = desktop_input_schema();
        let step_props = &schema["properties"]["steps"]["items"]["properties"];
        assert!(step_props["action"]["enum"].is_array());
        assert!(step_props["command"]["type"] == "string");
        assert!(step_props["intent"]["properties"]["name"]["type"] == "string");
        assert!(step_props["intent"]["properties"]["role"]["type"] == "string");
        assert!(step_props["expect"]["properties"]["textContains"]["type"] == "string");
        assert!(step_props["expect"]["properties"]["titleContains"]["type"] == "string");
        assert!(step_props["expect"]["properties"]["visualChanged"]["type"] == "boolean");
    }
}
