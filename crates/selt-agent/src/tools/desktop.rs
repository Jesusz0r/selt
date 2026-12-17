//! First-class `desktop` accessibility tool over the native `agent-desktop` CLI
//! (`v0.1.80:agent-core/main/desktop.ts`).
//!
//! Narrow semantic accessibility contract: snapshot, find, get, is, click, type,
//! press, focus, scroll. Never exposes screenshots, clipboard, notifications, or
//! app/window lifecycle kills.

use std::path::PathBuf;
use std::sync::atomic::Ordering;

use selt_shared::permissions::AgentPermissionMode;
use serde_json::{Value, json};

use crate::tool_dispatch::{SchemaType, ToolSchema};
use crate::tools::browser::run_bounded_cli;
use crate::tools::{BuiltinToolDef, ToolContext, ToolExecResult};

pub const DESKTOP_TOOL_NAME: &str = "desktop";
pub const DESKTOP_OUTPUT_BYTES: usize = 32 * 1024;
const DESKTOP_TIMEOUT_MS: u64 = 30_000;
const DESKTOP_MAX_TEXT: usize = 4_000;
const DESKTOP_MAX_REF: usize = 128;

const VALID_ACTIONS: &[&str] = &[
    "snapshot", "find", "get", "is", "click", "type", "press", "focus", "scroll",
];
const VALID_GET_PROPS: &[&str] = &["text", "value", "role", "name", "title", "bounds"];
const VALID_IS_PROPS: &[&str] = &["exists", "enabled", "visible", "actionable", "value"];
const VALID_DIRECTIONS: &[&str] = &["up", "down", "left", "right"];

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DesktopRequest {
    Snapshot {
        app: Option<String>,
        skeleton: bool,
    },
    Find {
        app: Option<String>,
        role: Option<String>,
        name: Option<String>,
        exact: bool,
        first: bool,
        count: bool,
    },
    Get {
        target_ref: String,
        property: String,
    },
    Is {
        target_ref: String,
        property: String,
    },
    Click {
        target_ref: String,
    },
    Type {
        target_ref: String,
        text: String,
    },
    Press {
        key: String,
    },
    Focus {
        target_ref: String,
    },
    Scroll {
        target_ref: Option<String>,
        direction: String,
        amount: u64,
    },
}

pub fn desktop_tool_definition() -> BuiltinToolDef {
    BuiltinToolDef {
        name: DESKTOP_TOOL_NAME,
        wire_definition: json!({
            "name": DESKTOP_TOOL_NAME,
            "description": "Interact with native desktop UI via semantic accessibility actions (`agent-desktop`: snapshot, find, get, is, click, type, press, focus, scroll).",
            "input_schema": {
                "type": "object",
                "additionalProperties": false,
                "required": ["action"],
                "properties": {
                    "action": { "type": "string", "enum": VALID_ACTIONS },
                    "app": { "type": "string" },
                    "ref": { "type": "string" },
                    "role": { "type": "string" },
                    "name": { "type": "string" },
                    "property": { "type": "string" },
                    "text": { "type": "string" },
                    "key": { "type": "string" },
                    "direction": { "type": "string", "enum": VALID_DIRECTIONS },
                    "amount": { "type": "integer", "minimum": 1, "maximum": 5000 },
                    "skeleton": { "type": "boolean" },
                    "exact": { "type": "boolean" },
                    "first": { "type": "boolean" },
                    "count": { "type": "boolean" }
                }
            }
        }),
        schema: ToolSchema {
            kind: SchemaType::Object,
            additional_properties: Some(true),
            required: vec!["action".to_string()],
            ..Default::default()
        },
    }
}

pub fn parse_desktop_request(input: &Value) -> Result<DesktopRequest, String> {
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

    let req_str = |k: &str, max: usize| -> Result<String, String> {
        let s = obj
            .get(k)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|v| !v.is_empty())
            .ok_or_else(|| format!("desktop '{action}' requires non-empty '{k}'"))?;
        if s.len() > max {
            return Err(format!("desktop '{k}' exceeds {max} bytes"));
        }
        Ok(s.to_string())
    };
    let opt_str = |k: &str, max: usize| -> Result<Option<String>, String> {
        match obj.get(k) {
            None | Some(Value::Null) => Ok(None),
            Some(v) => {
                let s = v
                    .as_str()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| format!("desktop '{k}' must be a non-empty string"))?;
                if s.len() > max {
                    return Err(format!("desktop '{k}' exceeds {max} bytes"));
                }
                Ok(Some(s.to_string()))
            }
        }
    };

    match action {
        "snapshot" => Ok(DesktopRequest::Snapshot {
            app: opt_str("app", 128)?,
            skeleton: obj
                .get("skeleton")
                .and_then(Value::as_bool)
                .unwrap_or(false),
        }),
        "find" => {
            let role = opt_str("role", 64)?;
            let name = opt_str("name", 256)?;
            if role.is_none() && name.is_none() {
                return Err("desktop find requires 'role' or 'name'".to_string());
            }
            Ok(DesktopRequest::Find {
                app: opt_str("app", 128)?,
                role,
                name,
                exact: obj.get("exact").and_then(Value::as_bool).unwrap_or(false),
                first: obj.get("first").and_then(Value::as_bool).unwrap_or(false),
                count: obj.get("count").and_then(Value::as_bool).unwrap_or(false),
            })
        }
        "get" => {
            let property = req_str("property", 32)?;
            if !VALID_GET_PROPS.contains(&property.as_str()) {
                return Err(format!("invalid desktop get property '{property}'"));
            }
            Ok(DesktopRequest::Get {
                target_ref: req_str("ref", DESKTOP_MAX_REF)?,
                property,
            })
        }
        "is" => {
            let property = req_str("property", 32)?;
            if !VALID_IS_PROPS.contains(&property.as_str()) {
                return Err(format!("invalid desktop is property '{property}'"));
            }
            Ok(DesktopRequest::Is {
                target_ref: req_str("ref", DESKTOP_MAX_REF)?,
                property,
            })
        }
        "click" => Ok(DesktopRequest::Click {
            target_ref: req_str("ref", DESKTOP_MAX_REF)?,
        }),
        "type" => Ok(DesktopRequest::Type {
            target_ref: req_str("ref", DESKTOP_MAX_REF)?,
            text: req_str("text", DESKTOP_MAX_TEXT)?,
        }),
        "press" => Ok(DesktopRequest::Press {
            key: req_str("key", 80)?,
        }),
        "focus" => Ok(DesktopRequest::Focus {
            target_ref: req_str("ref", DESKTOP_MAX_REF)?,
        }),
        "scroll" => {
            let direction = req_str("direction", 16)?;
            if !VALID_DIRECTIONS.contains(&direction.as_str()) {
                return Err(format!("invalid desktop scroll direction '{direction}'"));
            }
            let amount = obj
                .get("amount")
                .and_then(Value::as_u64)
                .unwrap_or(3)
                .clamp(1, 5_000);
            Ok(DesktopRequest::Scroll {
                target_ref: opt_str("ref", DESKTOP_MAX_REF)?,
                direction,
                amount,
            })
        }
        _ => Err(format!("unsupported desktop action '{action}'")),
    }
}

pub fn build_desktop_cli_args(req: &DesktopRequest) -> Vec<String> {
    let mut args = vec!["--json".to_string()];
    match req {
        DesktopRequest::Snapshot { app, skeleton } => {
            args.push("snapshot".into());
            if let Some(a) = app {
                args.push("--app".into());
                args.push(a.clone());
            }
            if *skeleton {
                args.push("--skeleton".into());
            }
        }
        DesktopRequest::Find {
            app,
            role,
            name,
            exact,
            first,
            count,
        } => {
            args.push("find".into());
            if let Some(a) = app {
                args.push("--app".into());
                args.push(a.clone());
            }
            if let Some(r) = role {
                args.push("--role".into());
                args.push(r.clone());
            }
            if let Some(n) = name {
                args.push("--name".into());
                args.push(n.clone());
            }
            if *exact {
                args.push("--exact".into());
            }
            if *first {
                args.push("--first".into());
            }
            if *count {
                args.push("--count".into());
            }
        }
        DesktopRequest::Get {
            target_ref,
            property,
        } => {
            args.push("get".into());
            args.push(property.clone());
            args.push(target_ref.clone());
        }
        DesktopRequest::Is {
            target_ref,
            property,
        } => {
            args.push("is".into());
            args.push(property.clone());
            args.push(target_ref.clone());
        }
        DesktopRequest::Click { target_ref } => {
            args.push("click".into());
            args.push(target_ref.clone());
        }
        DesktopRequest::Type { target_ref, text } => {
            args.push("type".into());
            args.push(target_ref.clone());
            args.push(text.clone());
        }
        DesktopRequest::Press { key } => {
            args.push("press".into());
            args.push(key.clone());
        }
        DesktopRequest::Focus { target_ref } => {
            args.push("focus".into());
            args.push(target_ref.clone());
        }
        DesktopRequest::Scroll {
            target_ref,
            direction,
            amount,
        } => {
            args.push("scroll".into());
            args.push(direction.clone());
            args.push("--amount".into());
            args.push(amount.to_string());
            if let Some(r) = target_ref {
                args.push(r.clone());
            }
        }
    }
    args
}

fn resolve_desktop_binary() -> Option<PathBuf> {
    if let Some(p) = std::env::var_os("SELT_AGENT_DESKTOP_BIN").filter(|v| !v.is_empty()) {
        let pb = PathBuf::from(p);
        if pb.is_file() {
            return Some(pb);
        }
    }
    let path_var = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path_var) {
        let cand = dir.join("agent-desktop");
        if cand.is_file() {
            return Some(cand);
        }
    }
    None
}

pub fn is_desktop_available() -> bool {
    resolve_desktop_binary().is_some()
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
    let Some(bin) = resolve_desktop_binary() else {
        return ToolExecResult::refused(
            "error: 'agent-desktop' CLI is not installed on PATH (set SELT_AGENT_DESKTOP_BIN or install agent-desktop)",
        );
    };
    if ctx.permission_mode != AgentPermissionMode::Always {
        let summary = format!("desktop {}", input["action"].as_str().unwrap_or(""));
        let approved = ctx
            .approve_bash
            .as_ref()
            .is_some_and(|hook| hook(&summary, "desktop accessibility action"));
        if !approved {
            return ToolExecResult::refused("error: desktop action denied");
        }
    }
    let args = build_desktop_cli_args(&req);
    run_bounded_cli(
        &bin,
        &args,
        &ctx.cwd,
        DESKTOP_TIMEOUT_MS,
        DESKTOP_OUTPUT_BYTES,
        &ctx.cancel,
    )
}
