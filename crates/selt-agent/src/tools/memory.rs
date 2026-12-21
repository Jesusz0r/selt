//! `memory` tool allowing the agent to list, read, search, save, and delete
//! persistent `user` and `project` memories stored outside project Git trees.

use std::collections::BTreeMap;

use selt_shared::memory::{
    MAX_MEMORY_BODY_BYTES, MAX_MEMORY_SEARCH_RESULTS, MAX_MEMORY_SLUG_CHARS,
    MAX_MEMORY_SUMMARY_CHARS, MAX_MEMORY_TITLE_CHARS, MemorySaveInput, MemoryScope, delete_memory,
    list_memories, read_memory, save_memory, search_memories,
};
use serde_json::{Value, json};

use crate::prefs::resolve_project_key_for_cwd;
use crate::tool_dispatch::{SchemaType, ToolSchema};
use crate::tools::{BuiltinToolDef, ToolContext, ToolExecResult};

pub const MEMORY_TOOL_NAME: &str = "memory";

pub fn memory_tool_definition() -> BuiltinToolDef {
    let mut props = BTreeMap::new();
    props.insert(
        "action".to_string(),
        ToolSchema {
            kind: SchemaType::String,
            min_length: Some(1),
            ..Default::default()
        },
    );
    props.insert(
        "scope".to_string(),
        ToolSchema {
            kind: SchemaType::String,
            min_length: Some(1),
            ..Default::default()
        },
    );
    for key in ["slug", "title", "summary", "content", "query"] {
        props.insert(
            key.to_string(),
            ToolSchema {
                kind: SchemaType::String,
                min_length: Some(1),
                ..Default::default()
            },
        );
    }
    props.insert(
        "limit".to_string(),
        ToolSchema {
            kind: SchemaType::Integer,
            minimum: Some(1.0),
            maximum: Some(MAX_MEMORY_SEARCH_RESULTS as f64),
            ..Default::default()
        },
    );

    BuiltinToolDef {
        name: MEMORY_TOOL_NAME,
        wire_definition: json!({
            "name": MEMORY_TOOL_NAME,
            "description": "Manage persistent Selt memories across sessions (stored outside project Git trees). Two scopes only: 'user' (cross-project preferences, style, machine rules) and 'project' (repo-specific decisions, commands, gotchas). Save only durable, non-obvious learnings or explicit user corrections—never secrets, API tokens, or temporary task state. Read/list/search work in /plan and read-only subagents; save/delete are restricted to primary interactive sessions.",
            "input_schema": {
                "type": "object",
                "additionalProperties": false,
                "required": ["action"],
                "properties": {
                    "action": {
                        "type": "string",
                        "enum": ["list", "read", "search", "save", "delete"]
                    },
                    "scope": {
                        "type": "string",
                        "enum": ["user", "project", "all"],
                        "description": "Target scope ('user' or 'project'; 'all' valid only for list/search)."
                    },
                    "slug": {
                        "type": "string",
                        "minLength": 1,
                        "maxLength": MAX_MEMORY_SLUG_CHARS,
                        "description": "Stable lowercase ASCII slug (e.g. 'no-local-compile'). Required for read/save/delete."
                    },
                    "title": {
                        "type": "string",
                        "minLength": 1,
                        "maxLength": MAX_MEMORY_TITLE_CHARS,
                        "description": "Short human-readable title (save)."
                    },
                    "summary": {
                        "type": "string",
                        "minLength": 1,
                        "maxLength": MAX_MEMORY_SUMMARY_CHARS,
                        "description": "Single-line summary shown in the session memory index (save)."
                    },
                    "content": {
                        "type": "string",
                        "minLength": 1,
                        "description": format!("Full Markdown body, max {MAX_MEMORY_BODY_BYTES} bytes (save).")
                    },
                    "query": {
                        "type": "string",
                        "minLength": 1,
                        "description": "Space-separated search terms matched case-insensitively (search)."
                    },
                    "limit": {
                        "type": "integer",
                        "minimum": 1,
                        "maximum": MAX_MEMORY_SEARCH_RESULTS,
                        "description": "Max search results (default 20)."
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

fn required_str<'a>(input: &'a Value, key: &str, action: &str) -> Result<&'a str, ToolExecResult> {
    input
        .get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| ToolExecResult::err(format!("memory({action}) requires non-empty '{key}'")))
}

fn parse_optional_scope(input: &Value) -> Result<Option<MemoryScope>, ToolExecResult> {
    let Some(raw) = input
        .get("scope")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    else {
        return Ok(None);
    };
    if raw.eq_ignore_ascii_case("all") {
        return Ok(None);
    }
    MemoryScope::parse(raw).map(Some).ok_or_else(|| {
        ToolExecResult::err(format!(
            "invalid memory scope '{raw}' (use 'user', 'project', or 'all')"
        ))
    })
}

fn parse_required_scope(input: &Value, action: &str) -> Result<MemoryScope, ToolExecResult> {
    let raw = required_str(input, "scope", action)?;
    MemoryScope::parse(raw).ok_or_else(|| {
        ToolExecResult::err(format!(
            "invalid memory scope '{raw}' for {action} (use 'user' or 'project')"
        ))
    })
}

fn effective_project_key(ctx: &ToolContext, create_if_missing: bool) -> Option<String> {
    if ctx.worldline_candidate {
        return None;
    }
    ctx.project_key
        .clone()
        .or_else(|| resolve_project_key_for_cwd(&ctx.cwd, create_if_missing))
}

fn format_entries_json(
    entries: &[selt_shared::memory::MemoryEntry],
    include_content: bool,
) -> Value {
    Value::Array(
        entries
            .iter()
            .map(|e| {
                if include_content {
                    json!({
                        "scope": e.scope.as_str(),
                        "slug": e.slug,
                        "title": e.title,
                        "summary": e.summary,
                        "content": e.content,
                        "updated_at": e.updated_at,
                    })
                } else {
                    json!({
                        "scope": e.scope.as_str(),
                        "slug": e.slug,
                        "title": e.title,
                        "summary": e.summary,
                        "updated_at": e.updated_at,
                    })
                }
            })
            .collect(),
    )
}

pub fn run_memory(ctx: &ToolContext, input: &Value) -> ToolExecResult {
    let Some(memory_root) = ctx.memory_root.as_deref() else {
        return ToolExecResult::err("error: memory storage is not configured");
    };
    let action = match required_str(input, "action", "memory") {
        Ok(a) => a,
        Err(err) => return err,
    };

    match action {
        "list" => {
            let scope = match parse_optional_scope(input) {
                Ok(s) => s,
                Err(err) => return err,
            };
            let pkey = effective_project_key(ctx, false);
            let entries = list_memories(memory_root, scope, pkey.as_deref());
            ToolExecResult::ok(
                json!({
                    "count": entries.len(),
                    "memories": format_entries_json(&entries, false),
                })
                .to_string(),
            )
        }
        "read" => {
            let scope = match parse_required_scope(input, "read") {
                Ok(s) => s,
                Err(err) => return err,
            };
            let slug = match required_str(input, "slug", "read") {
                Ok(s) => s,
                Err(err) => return err,
            };
            let pkey = effective_project_key(ctx, false);
            match read_memory(memory_root, scope, pkey.as_deref(), slug) {
                Ok(entry) => ToolExecResult::ok(
                    json!({
                        "scope": entry.scope.as_str(),
                        "slug": entry.slug,
                        "title": entry.title,
                        "summary": entry.summary,
                        "content": entry.content,
                        "updated_at": entry.updated_at,
                    })
                    .to_string(),
                ),
                Err(err) => ToolExecResult::err(err),
            }
        }
        "search" => {
            let query = match required_str(input, "query", "search") {
                Ok(q) => q,
                Err(err) => return err,
            };
            let scope = match parse_optional_scope(input) {
                Ok(s) => s,
                Err(err) => return err,
            };
            let limit = input
                .get("limit")
                .and_then(Value::as_u64)
                .map(|n| n as usize)
                .unwrap_or(20);
            let pkey = effective_project_key(ctx, false);
            let hits = search_memories(memory_root, scope, pkey.as_deref(), query, limit);
            ToolExecResult::ok(
                json!({
                    "count": hits.len(),
                    "memories": format_entries_json(&hits, true),
                })
                .to_string(),
            )
        }
        "save" => {
            let scope = match parse_required_scope(input, "save") {
                Ok(s) => s,
                Err(err) => return err,
            };
            let slug = match required_str(input, "slug", "save") {
                Ok(s) => s,
                Err(err) => return err,
            };
            let title = match required_str(input, "title", "save") {
                Ok(s) => s,
                Err(err) => return err,
            };
            let summary = match required_str(input, "summary", "save") {
                Ok(s) => s,
                Err(err) => return err,
            };
            let content = match required_str(input, "content", "save") {
                Ok(s) => s,
                Err(err) => return err,
            };
            let pkey = if scope == MemoryScope::Project {
                effective_project_key(ctx, true)
            } else {
                None
            };
            match save_memory(
                memory_root,
                pkey.as_deref(),
                &MemorySaveInput {
                    scope,
                    slug: slug.to_string(),
                    title: title.to_string(),
                    summary: summary.to_string(),
                    content: content.to_string(),
                },
            ) {
                Ok(entry) => ToolExecResult::ok(
                    json!({
                        "saved": true,
                        "scope": entry.scope.as_str(),
                        "slug": entry.slug,
                        "title": entry.title,
                        "summary": entry.summary,
                        "updated_at": entry.updated_at,
                        "note": "Memory saved. It is active in this turn's history and will appear in <memory_index> on the next session or /clear.",
                    })
                    .to_string(),
                ),
                Err(err) => ToolExecResult::err(err),
            }
        }
        "delete" => {
            let scope = match parse_required_scope(input, "delete") {
                Ok(s) => s,
                Err(err) => return err,
            };
            let slug = match required_str(input, "slug", "delete") {
                Ok(s) => s,
                Err(err) => return err,
            };
            let pkey = if scope == MemoryScope::Project {
                effective_project_key(ctx, false)
            } else {
                None
            };
            match delete_memory(memory_root, scope, pkey.as_deref(), slug) {
                Ok(removed) => ToolExecResult::ok(
                    json!({
                        "deleted": removed,
                        "scope": scope.as_str(),
                        "slug": slug,
                    })
                    .to_string(),
                ),
                Err(err) => ToolExecResult::err(err),
            }
        }
        other => ToolExecResult::err(format!(
            "error: unknown memory action '{other}' (use list, read, search, save, or delete)"
        )),
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;
    use std::fs;
    use std::path::PathBuf;
    use std::sync::Arc;
    use std::sync::atomic::AtomicBool;

    use selt_shared::permissions::{AgentPermissionMode, ProjectPermissionRules};

    use super::*;

    fn test_ctx(cwd: PathBuf, memory_root: PathBuf, project_key: Option<&str>) -> ToolContext {
        ToolContext {
            cwd,
            allow_paths: BTreeSet::new(),
            protected_paths: BTreeSet::new(),
            skills: Vec::new(),
            permission_mode: AgentPermissionMode::Ask,
            permission_rules: ProjectPermissionRules::default(),
            cancel: Arc::new(AtomicBool::new(false)),
            approve_bash: None,
            subagent_claims_ctx: None,
            sessions_root: None,
            current_session_id: Some("sess-mem".to_string()),
            provider: None,
            worldline_candidate: false,
            project_key: project_key.map(ToString::to_string),
            memory_root: Some(memory_root),
        }
    }

    #[test]
    fn memory_tool_round_trip_and_plan_read_only_eligibility() {
        use crate::tool_eligibility::{plan_turn_rejects_tool, read_only_rejects_tool};

        assert!(!plan_turn_rejects_tool(MEMORY_TOOL_NAME));
        assert!(!read_only_rejects_tool(MEMORY_TOOL_NAME));

        let root = std::env::temp_dir().join(format!("selt-mem-tool-{}", uuid::Uuid::new_v4()));
        let cwd = root.join("repo");
        let mem = root.join("memories");
        fs::create_dir_all(&cwd).unwrap();
        let ctx = test_ctx(cwd, mem, Some("--tmp-repo--"));

        let saved = run_memory(
            &ctx,
            &json!({
                "action": "save",
                "scope": "project",
                "slug": "verify-cmd",
                "title": "Verify command",
                "summary": "Run cargo fmt and no-git-cli locally",
                "content": "Local compilation is disabled by default."
            }),
        );
        assert!(!saved.is_error, "{}", saved.content);

        let listed = run_memory(&ctx, &json!({ "action": "list" }));
        assert!(!listed.is_error);
        assert!(listed.content.contains("verify-cmd"));

        let read = run_memory(
            &ctx,
            &json!({ "action": "read", "scope": "project", "slug": "verify-cmd" }),
        );
        assert!(!read.is_error);
        assert!(read.content.contains("Local compilation is disabled"));

        let deleted = run_memory(
            &ctx,
            &json!({ "action": "delete", "scope": "project", "slug": "verify-cmd" }),
        );
        assert!(!deleted.is_error);
        assert!(deleted.content.contains("\"deleted\":true"));

        let _ = fs::remove_dir_all(&root);
    }
}
