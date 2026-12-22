//! Built-in tool schemas, execution context, and dispatcher (`read_file`,
//! `read_files`, `edit`, `write_file`, `grep`, `glob`, `bash`, `fetch`, `preview`).

pub mod bash;
pub mod browser;
pub mod desktop;
pub mod fs_edit;
pub(crate) mod fs_instructions;
pub mod fs_tools;
pub mod handoff;
pub mod memory;
pub mod net;
pub mod preview;
pub mod schedule;
pub mod secret;
pub mod sessions;

pub use fs_tools::{
    FILE_TAG_ATTACH_CAP, FILE_TAG_TOTAL_CAP_BYTES, expand_file_tags, expand_file_tags_for_session,
    expand_file_tags_scoped, parse_file_tags,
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
    pub project_key: Option<String>,
    pub memory_root: Option<PathBuf>,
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

/// Built-in core tools with paired wire schemas and runtime validation schemas.
pub fn builtin_tool_definitions() -> Vec<BuiltinToolDef> {
    vec![
        BuiltinToolDef {
            name: "read_file",
            wire_definition: json!({
                "name": "read_file",
                "description": "Read a file or list a directory (sensitive paths outside project blocked); optional start_line/end_line or byte offset.",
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
                "description": "Read 1-20 files or list dirs in one batch call (prefer over multiple read_file calls or shell cat/ls when reading several whole files).",
                "input_schema": {
                    "type": "object",
                    "additionalProperties": false,
                    "required": ["paths"],
                    "properties": {
                        "paths": {
                            "type": "array",
                            "minItems": 1,
                            "maxItems": 20,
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
                        max_items: Some(20),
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
                "description": "Write full file content, creating parent dirs if needed.",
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
                "description": "Search regex across project files (.gitignore respected).",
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
                "description": "Find project files matching glob (*, **, ?).",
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
                "description": "Run a shell command in the project dir. Prefer read_file/read_files, grep, glob, edit, write_file over cat/sed/grep/find; use bash for builds, tests, git, and CLIs.",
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
                "description": "Fetch bounded text from an http(s) URL.",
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
                "description": "Control Selt's isolated Web Preview pane. action='open' reuses an open project tab by default (pass new_tab=true only to keep existing tabs). open/status/close return openTabs; [meter] shows open_previews. Close unneeded tabs before finishing (action='close' with preview_id or all=true for non-handoff tabs), leaving a tab open only when useful to the user. For page secrets, use the secret tool (capture_preview/capture_clipboard) instead of get/screenshot, and pass '{{secret:sec_...}}' to fill/type.",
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
                        "text": {
                            "type": "string",
                            "description": "Text for fill/type ('' clears fill) or wait."
                        },
                        "key": {
                            "type": "string",
                            "description": "Key name/chord for press (paste blocked)."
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
                            "description": "Snapshot interactive elements + @refs (default true)."
                        },
                        "compact": {
                            "type": "boolean",
                            "description": "Omit empty wrappers in snapshot (default true)."
                        },
                        "urls": {
                            "type": "boolean",
                            "description": "Include link/media URLs in snapshot (default false)."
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
        memory::memory_tool_definition(),
        handoff::handoff_tool_definition(),
        schedule::schedule_tool_definition(),
        secret::secret_tool_definition(),
    ]
}

/// Compact path display label for live TUI/sidecar `ToolStart` and resumed transcripts.
/// Supports single-path tools (`path`) and multi-path batch tools (`paths`, e.g. `read_files`).
pub(crate) fn tool_input_path_hint(input: &Value) -> Option<String> {
    if let Some(p) = input
        .get("path")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return Some(p.to_string());
    }
    let paths: Vec<&str> = input
        .get("paths")
        .and_then(Value::as_array)?
        .iter()
        .filter_map(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .collect();
    match paths.as_slice() {
        [] => None,
        [only] => Some((*only).to_string()),
        [first, rest @ ..] => Some(format!("{first} (+{} more)", rest.len())),
    }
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
        "memory" => memory::run_memory(ctx, input),
        "handoff" => handoff::run_handoff(ctx, input),
        "schedule" => schedule::run_schedule(ctx, input),
        "secret" => secret::run_secret(ctx, input),
        other => ToolExecResult::refused(format!("error: unknown tool '{other}'")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tool_input_path_hint_formats_single_and_batch_paths() {
        assert_eq!(
            tool_input_path_hint(&json!({ "path": " src/lib.rs " })).as_deref(),
            Some("src/lib.rs")
        );
        assert_eq!(
            tool_input_path_hint(&json!({ "paths": ["src/a.rs"] })).as_deref(),
            Some("src/a.rs")
        );
        assert_eq!(
            tool_input_path_hint(&json!({ "paths": ["src/a.rs", "src/b.rs", "src/c.rs"] }))
                .as_deref(),
            Some("src/a.rs (+2 more)")
        );
        assert_eq!(tool_input_path_hint(&json!({ "paths": [] })), None);
        assert_eq!(tool_input_path_hint(&json!({ "command": "ls" })), None);
    }
}
