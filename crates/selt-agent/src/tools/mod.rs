//! Built-in tool schemas, execution context, and dispatcher (`read_file`,
//! `read_files`, `edit`, `write_file`, `grep`, `glob`, `bash`, `fetch`, `preview`).

pub mod bash;
pub mod browser;
pub mod desktop;
pub mod fs_edit;
pub mod fs_tools;
pub mod handoff;
pub mod net;
pub mod preview;
pub mod schedule;
pub mod secret;
pub mod sessions;

pub use fs_tools::{
    FILE_TAG_ATTACH_CAP, FILE_TAG_TOTAL_CAP_BYTES, expand_file_tags, expand_file_tags_scoped,
    parse_file_tags,
};

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use selt_shared::permissions::{AgentPermissionMode, ProjectPermissionRules};
use serde_json::{Value, json};

use crate::providers::ProviderId;
use crate::skills::SkillIndexSkill;
use crate::tool_dispatch::{SchemaType, ToolSchema};

pub type BashApprovalHook = Arc<dyn Fn(&str, &str) -> bool + Send + Sync>;

/// True when a parent environment variable must be stripped from spawned child processes
/// (bash, MCP stdio servers, bounded browser/desktop CLIs) to preserve process isolation.
pub fn is_stripped_child_env_key(key: &str) -> bool {
    let upper = key.to_ascii_uppercase();
    upper.starts_with("PI_")
        || upper.starts_with("SELT_CLI_")
        || upper.starts_with("SELT_EXTERNAL_HOOK_")
        || upper == "SELT_INITIAL_PROMPT"
}

#[derive(Clone)]
pub struct ToolContext {
    pub cwd: PathBuf,
    pub allow_paths: BTreeSet<PathBuf>,
    pub protected_paths: BTreeSet<PathBuf>,
    pub skills: Vec<SkillIndexSkill>,
    pub permission_mode: AgentPermissionMode,
    pub permission_rules: ProjectPermissionRules,
    pub cancel: Arc<AtomicBool>,
    pub approve_bash: Option<BashApprovalHook>,
    pub subagent_claims_ctx: Option<(PathBuf, String, Option<String>)>,
    pub sessions_root: Option<PathBuf>,
    pub current_session_id: Option<String>,
    pub provider: Option<ProviderId>,
    pub worldline_candidate: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolExecResult {
    pub content: String,
    pub images: Vec<Value>,
    pub is_error: bool,
    pub executed: bool,
    pub exit_code: Option<i32>,
    pub touched_path: Option<String>,
    pub repro: Option<String>,
}

impl ToolExecResult {
    pub fn ok(content: impl Into<String>) -> Self {
        Self {
            content: content.into(),
            images: Vec::new(),
            is_error: false,
            executed: true,
            exit_code: None,
            touched_path: None,
            repro: None,
        }
    }

    pub fn err(content: impl Into<String>) -> Self {
        Self {
            content: content.into(),
            images: Vec::new(),
            is_error: true,
            executed: true,
            exit_code: None,
            touched_path: None,
            repro: None,
        }
    }

    pub fn refused(content: impl Into<String>) -> Self {
        Self {
            content: content.into(),
            images: Vec::new(),
            is_error: true,
            executed: false,
            exit_code: None,
            touched_path: None,
            repro: None,
        }
    }
}

#[derive(Debug, Clone)]
pub struct BuiltinToolDef {
    pub name: &'static str,
    pub wire_definition: Value,
    pub schema: ToolSchema,
}

fn str_prop(min_len: Option<usize>) -> ToolSchema {
    ToolSchema {
        kind: SchemaType::String,
        min_length: min_len,
        ..Default::default()
    }
}

fn int_prop(min: Option<f64>, max: Option<f64>) -> ToolSchema {
    ToolSchema {
        kind: SchemaType::Integer,
        minimum: min,
        maximum: max,
        ..Default::default()
    }
}

fn obj_schema(required: Vec<&str>, props: Vec<(&str, ToolSchema)>) -> ToolSchema {
    let mut map = BTreeMap::new();
    for (k, v) in props {
        map.insert(k.to_string(), v);
    }
    ToolSchema {
        kind: SchemaType::Object,
        additional_properties: Some(false),
        required: required.into_iter().map(ToString::to_string).collect(),
        properties: map,
        ..Default::default()
    }
}

/// All 8 built-in core tools with paired wire schemas and runtime validation schemas.
pub fn builtin_tool_definitions() -> Vec<BuiltinToolDef> {
    vec![
        BuiltinToolDef {
            name: "read_file",
            wire_definition: json!({
                "name": "read_file",
                "description": "Read a file or list a directory (project-relative or external path; sensitive credential paths outside the project are blocked) with optional start_line/end_line or byte offset.",
                "input_schema": {
                    "type": "object",
                    "additionalProperties": false,
                    "required": ["path"],
                    "properties": {
                        "path": { "type": "string", "minLength": 1 },
                        "start_line": { "type": "integer", "minimum": 1 },
                        "end_line": { "type": "integer", "minimum": 1 },
                        "offset": { "type": "integer", "minimum": 0 }
                    }
                }
            }),
            schema: obj_schema(
                vec!["path"],
                vec![
                    ("path", str_prop(Some(1))),
                    ("start_line", int_prop(Some(1.0), None)),
                    ("end_line", int_prop(Some(1.0), None)),
                    ("offset", int_prop(Some(0.0), None)),
                ],
            ),
        },
        BuiltinToolDef {
            name: "read_files",
            wire_definition: json!({
                "name": "read_files",
                "description": "Read 1-10 whole files or list directories in one parallel batch call (prefer over repeated read_file or shell cat/ls).",
                "input_schema": {
                    "type": "object",
                    "additionalProperties": false,
                    "required": ["paths"],
                    "properties": {
                        "paths": {
                            "type": "array",
                            "minItems": 1,
                            "maxItems": 10,
                            "items": { "type": "string", "minLength": 1 }
                        }
                    }
                }
            }),
            schema: obj_schema(
                vec!["paths"],
                vec![(
                    "paths",
                    ToolSchema {
                        kind: SchemaType::Array,
                        min_items: Some(1),
                        max_items: Some(10),
                        items: Some(Box::new(str_prop(Some(1)))),
                        ..Default::default()
                    },
                )],
            ),
        },
        BuiltinToolDef {
            name: "edit",
            wire_definition: json!({
                "name": "edit",
                "description": "Replace exact matching text in an existing file (unique match unless replace_all or edits array).",
                "input_schema": {
                    "type": "object",
                    "additionalProperties": false,
                    "required": ["path"],
                    "properties": {
                        "path": { "type": "string", "minLength": 1 },
                        "old_text": { "type": "string" },
                        "new_text": { "type": "string" },
                        "replace_all": { "type": "boolean" },
                        "edits": {
                            "type": "array",
                            "minItems": 1,
                            "items": {
                                "type": "object",
                                "required": ["old_text", "new_text"],
                                "properties": {
                                    "old_text": { "type": "string" },
                                    "new_text": { "type": "string" },
                                    "replace_all": { "type": "boolean" }
                                }
                            }
                        }
                    }
                }
            }),
            schema: obj_schema(
                vec!["path"],
                vec![
                    ("path", str_prop(Some(1))),
                    ("old_text", str_prop(None)),
                    ("new_text", str_prop(None)),
                    (
                        "replace_all",
                        ToolSchema {
                            kind: SchemaType::Boolean,
                            ..Default::default()
                        },
                    ),
                    (
                        "edits",
                        ToolSchema {
                            kind: SchemaType::Array,
                            min_items: Some(1),
                            items: Some(Box::new(obj_schema(
                                vec!["old_text", "new_text"],
                                vec![
                                    ("old_text", str_prop(None)),
                                    ("new_text", str_prop(None)),
                                    (
                                        "replace_all",
                                        ToolSchema {
                                            kind: SchemaType::Boolean,
                                            ..Default::default()
                                        },
                                    ),
                                ],
                            ))),
                            ..Default::default()
                        },
                    ),
                ],
            ),
        },
        BuiltinToolDef {
            name: "write_file",
            wire_definition: json!({
                "name": "write_file",
                "description": "Write full content to a project file, creating parent directories if needed.",
                "input_schema": {
                    "type": "object",
                    "additionalProperties": false,
                    "required": ["path", "content"],
                    "properties": {
                        "path": { "type": "string", "minLength": 1 },
                        "content": { "type": "string" }
                    }
                }
            }),
            schema: obj_schema(
                vec!["path", "content"],
                vec![("path", str_prop(Some(1))), ("content", str_prop(None))],
            ),
        },
        BuiltinToolDef {
            name: "grep",
            wire_definition: json!({
                "name": "grep",
                "description": "Search regex pattern across project files respecting .gitignore.",
                "input_schema": {
                    "type": "object",
                    "additionalProperties": false,
                    "required": ["pattern"],
                    "properties": {
                        "pattern": { "type": "string", "minLength": 1 },
                        "path": { "type": "string", "minLength": 1 },
                        "glob": { "type": "string", "minLength": 1 }
                    }
                }
            }),
            schema: obj_schema(
                vec!["pattern"],
                vec![
                    ("pattern", str_prop(Some(1))),
                    ("path", str_prop(Some(1))),
                    ("glob", str_prop(Some(1))),
                ],
            ),
        },
        BuiltinToolDef {
            name: "glob",
            wire_definition: json!({
                "name": "glob",
                "description": "Find project files matching a glob pattern (*, **, ?).",
                "input_schema": {
                    "type": "object",
                    "additionalProperties": false,
                    "required": ["pattern"],
                    "properties": {
                        "pattern": { "type": "string", "minLength": 1 },
                        "path": { "type": "string", "minLength": 1 }
                    }
                }
            }),
            schema: obj_schema(
                vec!["pattern"],
                vec![("pattern", str_prop(Some(1))), ("path", str_prop(Some(1)))],
            ),
        },
        BuiltinToolDef {
            name: "bash",
            wire_definition: json!({
                "name": "bash",
                "description": "Execute a shell command inside the project working directory. Prefer dedicated read_file/read_files, grep, glob, edit, and write_file tools over cat/sed/grep/find in bash; reserve bash for builds, tests, git, and CLI commands.",
                "input_schema": {
                    "type": "object",
                    "additionalProperties": false,
                    "required": ["command"],
                    "properties": {
                        "command": { "type": "string", "minLength": 1 },
                        "timeout_s": { "type": "integer", "minimum": 1, "maximum": 1800 }
                    }
                }
            }),
            schema: obj_schema(
                vec!["command"],
                vec![
                    ("command", str_prop(Some(1))),
                    ("timeout_s", int_prop(Some(1.0), Some(1800.0))),
                ],
            ),
        },
        BuiltinToolDef {
            name: "fetch",
            wire_definition: json!({
                "name": "fetch",
                "description": "Fetch bounded text content from an HTTP/HTTPS URL.",
                "input_schema": {
                    "type": "object",
                    "additionalProperties": false,
                    "required": ["url"],
                    "properties": {
                        "url": { "type": "string", "minLength": 8 }
                    }
                }
            }),
            schema: obj_schema(vec!["url"], vec![("url", str_prop(Some(8)))]),
        },
        BuiltinToolDef {
            name: preview::PREVIEW_TOOL_NAME,
            wire_definition: json!({
                "name": preview::PREVIEW_TOOL_NAME,
                "description": "Inspect and interact with Selt's isolated Web Preview pane (open, reload, status, screenshot, viewport, snapshot, click, fill, type, press, wait, select_option, get, scroll, hover, back, forward, logs, handoff, close). `action: \"open\"` reuses an existing open preview tab in this project by default (navigating it to `url`) so you do not accumulate extra tabs; pass `new_tab: true` only when you genuinely need to keep the currently open tab(s) alive (e.g., comparing two pages or keeping a reference/auth tab open). `open`, `status`, and `close` return `openTabs` for this project, and `[meter]` lists remaining `open_previews`. Before finishing, close every preview tab you no longer need (`action: \"close\"` with `preview_id`, or `all: true` to close all non-handoff tabs in this project at once), leaving a tab open only when it is useful for the user (e.g., to review a visual change, test the page, or complete a handoff). For API keys or secrets displayed on a page, use the `secret` tool (`capture_preview` or `capture_clipboard`) instead of `get` or `screenshot`, and pass `{{secret:sec_...}}` handles to `fill`/`type` so raw secrets never enter context.",
                "input_schema": {
                    "type": "object",
                    "additionalProperties": false,
                    "required": ["action"],
                    "properties": {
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
                            ],
                            "description": "Web Preview action to execute."
                        },
                        "url": {
                            "type": "string",
                            "description": "Target http(s) URL for action=open."
                        },
                        "viewport": {
                            "type": "string",
                            "enum": ["desktop", "tablet", "mobile"],
                            "description": "Viewport preset for action=viewport."
                        },
                        "selector": {
                            "type": "string",
                            "description": "CSS selector or snapshot @ref targeting a DOM element."
                        },
                        "text": {
                            "type": "string",
                            "description": "Text to set/type (for fill/type; empty string clears on fill; whitespace, newlines, and tabs are preserved) or text to wait for (for wait)."
                        },
                        "key": {
                            "type": "string",
                            "description": "Keyboard key name or chord for action=press (clipboard paste chords are blocked)."
                        },
                        "value": {
                            "type": "string",
                            "description": "Option value attribute to select for action=select_option."
                        },
                        "label": {
                            "type": "string",
                            "description": "Visible option label text to select for action=select_option."
                        },
                        "property": {
                            "type": "string",
                            "enum": ["text", "html", "value", "title", "url"],
                            "description": "Page or element property to read for action=get."
                        },
                        "direction": {
                            "type": "string",
                            "enum": ["up", "down", "left", "right", "top", "bottom"],
                            "description": "Scroll direction for action=scroll. Omitting direction when selector is provided scrolls that element into view."
                        },
                        "kind": {
                            "type": "string",
                            "enum": ["all", "console", "network", "errors"],
                            "description": "Log stream filter for action=logs (default: all)."
                        },
                        "format": {
                            "type": "string",
                            "enum": ["jpeg", "png"],
                            "description": "Image encoding format for action=screenshot."
                        },
                        "state": {
                            "type": "string",
                            "enum": ["visible", "hidden", "detached"],
                            "description": "Expected element visibility/DOM state for action=wait (requires selector)."
                        },
                        "url_contains": {
                            "type": "string",
                            "description": "Substring that the page URL must contain for action=wait."
                        },
                        "reason": {
                            "type": "string",
                            "description": "Short explanation shown to the user for action=handoff."
                        },
                        "preview_id": {
                            "type": "string",
                            "description": "Target Web Preview tab ID (e.g. preview-1); omit to use the active project tab."
                        },
                        "expected_origin": {
                            "type": "string",
                            "description": "Expected http(s) origin guard checked by the host before executing the action."
                        },
                        "ms": {
                            "type": "integer",
                            "minimum": 1,
                            "maximum": 20000,
                            "description": "Fixed delay duration in milliseconds for action=wait (1-20000)."
                        },
                        "timeout_ms": {
                            "type": "integer",
                            "minimum": 1,
                            "maximum": 20000,
                            "description": "Maximum wait timeout in milliseconds for condition-based action=wait (1-20000)."
                        },
                        "amount": {
                            "type": "integer",
                            "minimum": 1,
                            "maximum": 10000,
                            "description": "Scroll distance in pixels for directional action=scroll (1-10000)."
                        },
                        "interactive": {
                            "type": "boolean",
                            "description": "For action=snapshot: include interactive elements and assign @refs (default: true)."
                        },
                        "compact": {
                            "type": "boolean",
                            "description": "For action=snapshot: omit empty structural wrappers for concise output (default: true)."
                        },
                        "urls": {
                            "type": "boolean",
                            "description": "For action=snapshot: include link/media URLs in snapshot lines (default: false)."
                        },
                        "full_scale": {
                            "type": "boolean",
                            "description": "For action=screenshot: capture at full native resolution instead of downscaling (default: false)."
                        },
                        "clear": {
                            "type": "boolean",
                            "description": "For action=logs: clear buffered logs after reading (default: false)."
                        },
                        "clear_errors": {
                            "type": "boolean",
                            "description": "For open/reload/status: clear buffered page errors after executing."
                        },
                        "new_tab": {
                            "type": "boolean",
                            "description": "For action=open: open in a new tab instead of reusing an existing project tab (default: false)."
                        },
                        "all": {
                            "type": "boolean",
                            "description": "For action=close: close all non-handoff preview tabs in this project (default: false)."
                        }
                    }
                }
            }),
            schema: ToolSchema {
                kind: SchemaType::Object,
                additional_properties: Some(true),
                required: vec!["action".to_string()],
                properties: BTreeMap::from([("action".to_string(), str_prop(Some(1)))]),
                ..Default::default()
            },
        },
        browser::browser_tool_definition(),
        desktop::desktop_tool_definition(),
        sessions::sessions_tool_definition(),
        handoff::handoff_tool_definition(),
        schedule::schedule_tool_definition(),
        secret::secret_tool_definition(),
    ]
}

/// Execute one validated built-in tool call under `ctx`.
pub fn execute_builtin_tool(ctx: &ToolContext, name: &str, input: &Value) -> ToolExecResult {
    match name {
        "read_file" => fs_tools::run_read_file(ctx, input),
        "read_files" => fs_tools::run_read_files(ctx, input),
        "edit" | "edit_file" => fs_tools::run_edit(ctx, input),
        "write_file" => fs_tools::run_write_file(ctx, input),
        "grep" => fs_tools::run_grep(ctx, input),
        "glob" => fs_tools::run_glob(ctx, input),
        "bash" => bash::run_bash(ctx, input),
        "fetch" => net::run_fetch(ctx, input),
        "preview" => preview::run_preview(ctx, input),
        "browser" => browser::run_browser(ctx, input),
        "desktop" => desktop::run_desktop(ctx, input),
        "sessions" => sessions::run_sessions(ctx, input),
        "handoff" => handoff::run_handoff(ctx, input),
        "schedule" => schedule::run_schedule(ctx, input),
        "secret" => secret::run_secret(ctx, input),
        other => ToolExecResult::refused(format!("error: unknown tool '{other}'")),
    }
}
