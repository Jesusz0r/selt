//! Local tool argument decoding, built-in schema validation, admission checks,
//! and bounded concurrent batch planning (`READ_TOOLS` cap = 4).

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::hash::Hasher as _;

use serde_json::Value;

use crate::tools::fs_index::{FxBuildHasher, FxHasher};

pub const TOOL_CONCURRENCY: usize = 4;
pub const READ_TOOL_CONCURRENCY: usize = 8;
pub const SUBAGENT_SPAWN_BATCH_CAP: usize = 4;
pub const READ_TOOLS: [&str; 8] = [
    "read_file",
    "read_files",
    "grep",
    "glob",
    "symbols",
    "fetch",
    "sessions",
    "memory",
];
pub const FILE_WRITE_TOOLS: [&str; 3] = ["write_file", "edit", "edit_file"];
pub const TOOL_CALL_ARGUMENT_ERROR: &str =
    "provider protocol error: tool call arguments must be a JSON object";

/// Strip trailing commas outside string literals without touching keys or values.
pub fn strip_trailing_commas(raw: &str) -> String {
    let bytes = raw.as_bytes();
    let mut out = String::with_capacity(raw.len());
    let mut start = 0usize;
    let mut in_string = false;
    let mut escaped = false;

    for (idx, &b) in bytes.iter().enumerate() {
        if in_string {
            if escaped {
                escaped = false;
            } else if b == b'\\' {
                escaped = true;
            } else if b == b'"' {
                in_string = false;
            }
        } else if b == b'"' {
            in_string = true;
        } else if b == b',' {
            let mut next = idx + 1;
            while next < bytes.len() && bytes[next].is_ascii_whitespace() {
                next += 1;
            }
            if next < bytes.len() && (bytes[next] == b'}' || bytes[next] == b']') {
                out.push_str(&raw[start..idx]);
                start = idx + 1;
            }
        }
    }
    if start == 0 {
        raw.to_string()
    } else {
        out.push_str(&raw[start..]);
        out
    }
}

/// Decode JSON object arguments with optional single syntax-only trailing-comma repair.
pub fn decode_tool_call_arguments(
    raw: &Value,
    json_encoded: bool,
    allow_repair: bool,
) -> Result<serde_json::Map<String, Value>, &'static str> {
    if !json_encoded {
        return raw.as_object().cloned().ok_or(TOOL_CALL_ARGUMENT_ERROR);
    }
    let Some(text) = raw.as_str() else {
        return Err(TOOL_CALL_ARGUMENT_ERROR);
    };
    let parsed: Value = match serde_json::from_str::<Value>(text) {
        Ok(v) => v,
        Err(_) => {
            if !allow_repair {
                return Err(TOOL_CALL_ARGUMENT_ERROR);
            }
            let repaired = strip_trailing_commas(text);
            if repaired == text {
                return Err(TOOL_CALL_ARGUMENT_ERROR);
            }
            serde_json::from_str::<Value>(&repaired).map_err(|_| TOOL_CALL_ARGUMENT_ERROR)?
        }
    };
    match parsed {
        Value::Object(map) => Ok(map),
        _ => Err(TOOL_CALL_ARGUMENT_ERROR),
    }
}

/// Provider-to-kernel admission invariant on raw `tool_use` blocks.
pub fn provider_tool_admission_error(blocks: &[Value]) -> Option<&'static str> {
    let mut ids = BTreeSet::new();
    for block in blocks {
        let Some(obj) = block.as_object() else {
            continue;
        };
        if obj.get("type").and_then(Value::as_str) != Some("tool_use") {
            continue;
        }
        let id = obj
            .get("id")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("");
        let name = obj
            .get("name")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("");
        if id.is_empty() || name.is_empty() {
            return Some("provider protocol error: tool call identity is missing");
        }
        if !ids.insert(id.to_string()) {
            return Some("provider protocol error: duplicate tool call identity");
        }
        if !obj.get("input").is_some_and(Value::is_object) {
            return Some("provider protocol error: tool call arguments must be an object");
        }
    }
    None
}

#[derive(Debug, Clone, Default)]
pub struct ToolSchema {
    pub kind: SchemaType,
    pub minimum: Option<f64>,
    pub maximum: Option<f64>,
    pub min_length: Option<usize>,
    pub max_length: Option<usize>,
    pub min_items: Option<usize>,
    pub max_items: Option<usize>,
    pub unique_items: bool,
    pub additional_properties: Option<bool>,
    pub required: Vec<String>,
    pub properties: BTreeMap<String, ToolSchema>,
    pub items: Option<Box<ToolSchema>>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum SchemaType {
    #[default]
    Object,
    Array,
    String,
    Integer,
    Number,
    Boolean,
}

impl SchemaType {
    fn as_str(self) -> &'static str {
        match self {
            Self::Object => "object",
            Self::Array => "array",
            Self::String => "string",
            Self::Integer => "integer",
            Self::Number => "number",
            Self::Boolean => "boolean",
        }
    }
}

fn check_schema_value(value: &Value, schema: &ToolSchema, path: &str) -> Option<String> {
    let valid_type = match schema.kind {
        SchemaType::Object => value.is_object(),
        SchemaType::Array => value.is_array(),
        SchemaType::String => value.is_string(),
        SchemaType::Integer => value.as_i64().is_some() || value.as_u64().is_some(),
        SchemaType::Number => value.as_f64().is_some_and(f64::is_finite),
        SchemaType::Boolean => value.is_boolean(),
    };
    if !valid_type {
        return Some(format!("{path} must be {}", schema.kind.as_str()));
    }

    if let Some(num) = value.as_f64() {
        if let Some(min) = schema.minimum
            && num < min
        {
            return Some(format!("{path} must be at least {min}"));
        }
        if let Some(max) = schema.maximum
            && num > max
        {
            return Some(format!("{path} must be at most {max}"));
        }
    }

    if let Some(s) = value.as_str()
        && (schema.min_length.is_some() || schema.max_length.is_some())
    {
        if schema.min_length == Some(1) && schema.max_length.is_none() {
            if s.is_empty() {
                return Some(format!("{path} must contain at least 1 characters"));
            }
        } else {
            let len = s.chars().count();
            if let Some(min) = schema.min_length
                && len < min
            {
                return Some(format!("{path} must contain at least {min} characters"));
            }
            if let Some(max) = schema.max_length
                && len > max
            {
                return Some(format!("{path} must contain at most {max} characters"));
            }
        }
    }

    if let Some(arr) = value.as_array() {
        if let Some(min) = schema.min_items
            && arr.len() < min
        {
            return Some(format!("{path} must contain at least {min} items"));
        }
        if let Some(max) = schema.max_items
            && arr.len() > max
        {
            return Some(format!("{path} must contain at most {max} items"));
        }
        if schema.unique_items
            && schema
                .items
                .as_ref()
                .is_some_and(|it| it.kind == SchemaType::String)
        {
            let mut seen = BTreeSet::new();
            for item in arr {
                if let Some(s) = item.as_str()
                    && !seen.insert(s)
                {
                    return Some(format!("{path} must contain distinct items"));
                }
            }
        }
        if let Some(item_schema) = &schema.items {
            for (i, item) in arr.iter().enumerate() {
                if let Some(err) = check_schema_value(item, item_schema, &format!("{path}[{i}]")) {
                    return Some(err);
                }
            }
        }
    }

    if let Some(obj) = value.as_object() {
        for req in &schema.required {
            if !obj.contains_key(req) {
                return Some(format!("{path}.{req} is required"));
            }
        }
        for (k, v) in obj {
            if let Some(prop_schema) = schema.properties.get(k) {
                if v.is_null() && !schema.required.iter().any(|r| r == k) {
                    continue;
                }
                if let Some(err) = check_schema_value(v, prop_schema, &format!("{path}.{k}")) {
                    return Some(err);
                }
            } else if schema.additional_properties == Some(false) {
                return Some(format!("{path}.{k} is not a supported argument"));
            }
        }
    }
    None
}

/// Validate built-in tool arguments against their declared schema before sidecar or execution.
pub fn validate_builtin_input(name: &str, input: &Value, schema: &ToolSchema) -> Option<String> {
    let mut err = check_schema_value(input, schema, name);
    if err.is_none()
        && matches!(name, "edit" | "edit_file")
        && let Some(obj) = input.as_object()
    {
        if obj.get("edits").is_some_and(|v| !v.is_null()) {
            if obj.get("old_text").is_some_and(|v| !v.is_null())
                || obj.get("new_text").is_some_and(|v| !v.is_null())
            {
                err = Some("edit cannot combine edits with old_text or new_text".to_string());
            }
        } else if !obj.get("old_text").is_some_and(|v| !v.is_null()) {
            err = Some("edit.old_text is required unless edits is provided".to_string());
        } else if !obj.get("new_text").is_some_and(|v| !v.is_null()) {
            err = Some("edit.new_text is required unless edits is provided".to_string());
        }
    }
    if err.is_none()
        && name == "patch"
        && let Some(obj) = input.as_object()
    {
        let has_ops = obj.get("operations").is_some_and(|v| !v.is_null());
        let has_diff = obj.get("unified_diff").is_some_and(|v| !v.is_null());
        if has_ops == has_diff {
            err = Some("patch requires exactly one of operations or unified_diff".to_string());
        }
    }
    if err.is_none()
        && name == "read_files"
        && let Some(obj) = input.as_object()
    {
        let paths_len = obj
            .get("paths")
            .and_then(Value::as_array)
            .map_or(0, Vec::len);
        let files_len = obj
            .get("files")
            .and_then(Value::as_array)
            .map_or(0, Vec::len);
        if paths_len + files_len == 0 {
            err = Some("read_files requires paths or files".to_string());
        } else if paths_len + files_len > 20 {
            err = Some(
                "read_files accepts at most 20 total entries across paths and files".to_string(),
            );
        }
    }
    err.map(|e| format!("error: invalid tool arguments: {e}. Use the declared tool schema; nothing was executed."))
}

#[derive(Debug, Clone)]
pub struct ToolDispatchCall {
    pub id: String,
    pub name: String,
    pub input: Value,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolExecutionEntry {
    pub index: usize,
    pub duplicate_of: Option<usize>,
    pub reuse_result: bool,
}

/// Partition tool calls into bounded concurrent waves (`READ_TOOLS` + read-only MCP +
/// read-only `bash` <= 8 with within-wave dedup without splitting, disjoint `FILE_WRITE_TOOLS`
/// <= 4, consecutive `spawn_subagent` batched <= 4, adjacent duplicates refused).
pub fn plan_tool_waves(calls: &[ToolDispatchCall]) -> Result<Vec<Vec<ToolExecutionEntry>>, String> {
    plan_tool_waves_with_options(calls, &BTreeSet::new(), true)
}

/// Same as `plan_tool_waves`, additionally treating any tool name in `extra_read_only`
/// (such as read-only MCP tools) as batchable in read waves.
pub fn plan_tool_waves_with_read_only(
    calls: &[ToolDispatchCall],
    extra_read_only: &BTreeSet<String>,
) -> Result<Vec<Vec<ToolExecutionEntry>>, String> {
    plan_tool_waves_with_options(calls, extra_read_only, true)
}

/// Zero-allocation, key-order-independent deterministic hash over a JSON `Value`.
/// Used with exact `==` confirmation to deduplicate read calls without serializing full JSON strings.
fn hash_tool_call(name: &str, input: &Value) -> u64 {
    fn feed_value(h: &mut FxHasher, v: &Value) {
        match v {
            Value::Null => h.write_u8(0),
            Value::Bool(b) => {
                h.write_u8(1);
                h.write_u8(u8::from(*b));
            }
            Value::Number(n) => {
                if let Some(u) = n.as_u64() {
                    h.write_u8(20);
                    h.write_u64(u);
                } else if let Some(i) = n.as_i64() {
                    h.write_u8(21);
                    h.write_i64(i);
                } else if let Some(f) = n.as_f64() {
                    h.write_u8(22);
                    // Normalize `-0.0` to `+0.0` so Hash matches `Value::PartialEq` (`-0.0 == 0.0`).
                    let bits = if f == 0.0 {
                        0.0_f64.to_bits()
                    } else {
                        f.to_bits()
                    };
                    h.write_u64(bits);
                }
            }
            Value::String(s) => {
                h.write_u8(3);
                h.write_usize(s.len());
                h.write(s.as_bytes());
            }
            Value::Array(arr) => {
                h.write_u8(4);
                h.write_usize(arr.len());
                for item in arr {
                    feed_value(h, item);
                }
            }
            Value::Object(map) => {
                h.write_u8(5);
                h.write_usize(map.len());
                // Order-independent commutative sum over per-entry hashes so dedup remains sound
                // even if `serde_json/preserve_order` is ever enabled via Cargo feature unification.
                let mut acc = 0u64;
                for (k, val) in map {
                    let mut eh = FxHasher::default();
                    eh.write_usize(k.len());
                    eh.write(k.as_bytes());
                    feed_value(&mut eh, val);
                    acc = acc.wrapping_add(eh.finish());
                }
                h.write_u64(acc);
            }
        }
    }
    let mut h = FxHasher::default();
    h.write_usize(name.len());
    h.write(name.as_bytes());
    feed_value(&mut h, input);
    h.finish()
}

/// Same as `plan_tool_waves_with_read_only`, with an explicit toggle for batching
/// verified read-only `bash` commands in read waves (disabled in `Ask` permission mode
/// so interactive bash approval prompts stay strictly serial).
pub fn plan_tool_waves_with_options(
    calls: &[ToolDispatchCall],
    extra_read_only: &BTreeSet<String>,
    parallel_read_only_bash: bool,
) -> Result<Vec<Vec<ToolExecutionEntry>>, String> {
    let mut seen_ids = BTreeSet::new();
    for call in calls {
        if call.id.trim().is_empty() {
            return Err("provider protocol error: tool call identity is missing".to_string());
        }
        if !seen_ids.insert(call.id.as_str()) {
            return Err(format!(
                "provider protocol error: duplicate tool call identity {}",
                call.id
            ));
        }
    }

    let mut waves: Vec<Vec<ToolExecutionEntry>> = Vec::new();
    let mut reads: Vec<ToolExecutionEntry> = Vec::new();
    let mut read_buckets: HashMap<u64, Vec<usize>, FxBuildHasher> =
        HashMap::with_hasher(FxBuildHasher);
    let mut writes: Vec<ToolExecutionEntry> = Vec::new();
    let mut write_targets: BTreeSet<String> = BTreeSet::new();
    let mut spawns: Vec<ToolExecutionEntry> = Vec::new();
    let mut previous_action_index: Option<usize> = None;

    let flush_reads = |reads: &mut Vec<ToolExecutionEntry>,
                       waves: &mut Vec<Vec<ToolExecutionEntry>>| {
        if !reads.is_empty() {
            waves.push(std::mem::take(reads));
        }
    };
    let flush_writes = |writes: &mut Vec<ToolExecutionEntry>,
                        write_targets: &mut BTreeSet<String>,
                        waves: &mut Vec<Vec<ToolExecutionEntry>>| {
        if !writes.is_empty() {
            waves.push(std::mem::take(writes));
            write_targets.clear();
        }
    };
    let flush_spawns = |spawns: &mut Vec<ToolExecutionEntry>,
                        waves: &mut Vec<Vec<ToolExecutionEntry>>| {
        if !spawns.is_empty() {
            waves.push(std::mem::take(spawns));
        }
    };

    for (index, call) in calls.iter().enumerate() {
        let is_sessions_mutating = call.name == "sessions"
            && matches!(
                call.input
                    .get("action")
                    .and_then(Value::as_str)
                    .map(str::trim),
                Some(
                    "send"
                        | "board_post"
                        | "board_delete"
                        | "close"
                        | "claims_acquire"
                        | "claims_release"
                        | "plan_add"
                        | "plan_claim"
                        | "plan_claim_next"
                        | "plan_wait"
                        | "plan_submit_review"
                        | "plan_complete"
                )
            );
        let is_memory_mutating = call.name == "memory"
            && matches!(
                call.input
                    .get("action")
                    .and_then(Value::as_str)
                    .map(str::trim),
                Some("save" | "delete")
            );
        let is_read_only_bash = parallel_read_only_bash
            && call.name == "bash"
            && call.input.get("background").and_then(Value::as_bool) != Some(true)
            && call
                .input
                .get("command")
                .and_then(Value::as_str)
                .is_some_and(crate::permissions::is_read_only_bash_command);
        let is_read = (!is_sessions_mutating
            && !is_memory_mutating
            && READ_TOOLS.contains(&call.name.as_str()))
            || extra_read_only.contains(call.name.as_str())
            || is_read_only_bash;
        if is_read {
            flush_writes(&mut writes, &mut write_targets, &mut waves);
            flush_spawns(&mut spawns, &mut waves);
            previous_action_index = None;
            let h = hash_tool_call(&call.name, &call.input);
            let existing = read_buckets.get(&h).and_then(|bucket| {
                bucket.iter().copied().find(|&prev_idx| {
                    calls[prev_idx].name == call.name && calls[prev_idx].input == call.input
                })
            });
            if let Some(first_idx) = existing {
                reads.push(ToolExecutionEntry {
                    index,
                    duplicate_of: Some(first_idx),
                    reuse_result: true,
                });
            } else {
                let active_reads = reads.iter().filter(|e| e.duplicate_of.is_none()).count();
                if active_reads == READ_TOOL_CONCURRENCY {
                    flush_reads(&mut reads, &mut waves);
                }
                reads.push(ToolExecutionEntry {
                    index,
                    duplicate_of: None,
                    reuse_result: false,
                });
                read_buckets.entry(h).or_default().push(index);
            }
        } else if FILE_WRITE_TOOLS.contains(&call.name.as_str()) {
            flush_reads(&mut reads, &mut waves);
            flush_spawns(&mut spawns, &mut waves);
            read_buckets.clear();
            let same_as_prev = previous_action_index.filter(|&prev_idx| {
                calls[prev_idx].name == call.name && calls[prev_idx].input == call.input
            });
            if let Some(prev_idx) = same_as_prev {
                flush_writes(&mut writes, &mut write_targets, &mut waves);
                waves.push(vec![ToolExecutionEntry {
                    index,
                    duplicate_of: Some(prev_idx),
                    reuse_result: false,
                }]);
            } else {
                let target = call
                    .input
                    .as_object()
                    .and_then(|o| o.get("path"))
                    .and_then(Value::as_str)
                    .and_then(disjoint_write_target);
                match target {
                    None => {
                        flush_writes(&mut writes, &mut write_targets, &mut waves);
                        waves.push(vec![ToolExecutionEntry {
                            index,
                            duplicate_of: None,
                            reuse_result: false,
                        }]);
                    }
                    Some(path) => {
                        if write_targets.contains(&path) || writes.len() == TOOL_CONCURRENCY {
                            flush_writes(&mut writes, &mut write_targets, &mut waves);
                        }
                        writes.push(ToolExecutionEntry {
                            index,
                            duplicate_of: None,
                            reuse_result: false,
                        });
                        write_targets.insert(path);
                    }
                }
                previous_action_index = Some(index);
            }
        } else if call.name == "spawn_subagent" {
            flush_reads(&mut reads, &mut waves);
            flush_writes(&mut writes, &mut write_targets, &mut waves);
            read_buckets.clear();
            let same_as_prev = previous_action_index.filter(|&prev_idx| {
                calls[prev_idx].name == call.name && calls[prev_idx].input == call.input
            });
            if let Some(prev_idx) = same_as_prev {
                flush_spawns(&mut spawns, &mut waves);
                waves.push(vec![ToolExecutionEntry {
                    index,
                    duplicate_of: Some(prev_idx),
                    reuse_result: false,
                }]);
            } else {
                if spawns.len() == SUBAGENT_SPAWN_BATCH_CAP {
                    flush_spawns(&mut spawns, &mut waves);
                }
                spawns.push(ToolExecutionEntry {
                    index,
                    duplicate_of: None,
                    reuse_result: false,
                });
                previous_action_index = Some(index);
            }
        } else {
            flush_reads(&mut reads, &mut waves);
            flush_writes(&mut writes, &mut write_targets, &mut waves);
            flush_spawns(&mut spawns, &mut waves);
            read_buckets.clear();
            let dup = previous_action_index.filter(|&prev_idx| {
                calls[prev_idx].name == call.name && calls[prev_idx].input == call.input
            });
            waves.push(vec![ToolExecutionEntry {
                index,
                duplicate_of: dup,
                reuse_result: false,
            }]);
            if dup.is_none() {
                previous_action_index = Some(index);
            }
        }
    }

    flush_reads(&mut reads, &mut waves);
    flush_writes(&mut writes, &mut write_targets, &mut waves);
    flush_spawns(&mut spawns, &mut waves);
    Ok(waves)
}

/// Normalize a relative write path for disjoint-target wave batching (`v0.1.80:tool-dispatch.ts`).
/// Returns `None` for empty, absolute, or parent-escaping (`..`) paths so they act as barriers.
fn disjoint_write_target(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.starts_with('/') || trimmed.starts_with('\\') {
        return None;
    }
    let norm = trimmed.replace('\\', "/");
    let mut parts = Vec::new();
    for seg in norm.split('/') {
        if seg.is_empty() || seg == "." {
            continue;
        }
        if seg == ".." {
            return None;
        }
        parts.push(seg.to_ascii_lowercase());
    }
    if parts.is_empty() {
        None
    } else {
        Some(parts.join("/"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn validate_builtin_input_allows_null_for_optional_props_only() {
        let mut props = BTreeMap::new();
        props.insert(
            "path".to_string(),
            ToolSchema {
                kind: SchemaType::String,
                min_length: Some(1),
                ..Default::default()
            },
        );
        props.insert(
            "offset".to_string(),
            ToolSchema {
                kind: SchemaType::Integer,
                minimum: Some(0.0),
                ..Default::default()
            },
        );
        let schema = ToolSchema {
            kind: SchemaType::Object,
            additional_properties: Some(false),
            required: vec!["path".to_string()],
            properties: props,
            ..Default::default()
        };

        assert!(
            validate_builtin_input(
                "read_file",
                &json!({"path": "a.rs", "offset": null}),
                &schema
            )
            .is_none()
        );
        assert!(validate_builtin_input("read_file", &json!({"path": null}), &schema).is_some());
    }

    #[test]
    fn sessions_read_batches_as_read_but_sessions_send_is_barrier() {
        let calls = vec![
            ToolDispatchCall {
                id: "1".to_string(),
                name: "sessions".to_string(),
                input: json!({ "action": "read", "session_id": "s1" }),
            },
            ToolDispatchCall {
                id: "2".to_string(),
                name: "sessions".to_string(),
                input: json!({ "action": "list" }),
            },
            ToolDispatchCall {
                id: "3".to_string(),
                name: "sessions".to_string(),
                input: json!({ "action": "send", "session_id": "s1", "message": "hi" }),
            },
            ToolDispatchCall {
                id: "4".to_string(),
                name: "sessions".to_string(),
                input: json!({ "action": "send", "session_id": "s1", "message": "hi" }),
            },
        ];

        let waves = plan_tool_waves(&calls).unwrap();
        assert_eq!(waves.len(), 3);
        assert_eq!(waves[0].len(), 2);
        assert_eq!(waves[0][0].index, 0);
        assert_eq!(waves[0][1].index, 1);
        assert_eq!(
            waves[1],
            vec![ToolExecutionEntry {
                index: 2,
                duplicate_of: None,
                reuse_result: false,
            }]
        );
        assert_eq!(
            waves[2],
            vec![ToolExecutionEntry {
                index: 3,
                duplicate_of: Some(2),
                reuse_result: false,
            }]
        );
    }

    #[test]
    fn sessions_board_read_batches_as_read_but_board_post_is_barrier() {
        let calls = vec![
            ToolDispatchCall {
                id: "1".to_string(),
                name: "sessions".to_string(),
                input: json!({ "action": "board_read" }),
            },
            ToolDispatchCall {
                id: "2".to_string(),
                name: "sessions".to_string(),
                input: json!({ "action": "list" }),
            },
            ToolDispatchCall {
                id: "3".to_string(),
                name: "sessions".to_string(),
                input: json!({ "action": "board_post", "message": "contract v1" }),
            },
            ToolDispatchCall {
                id: "4".to_string(),
                name: "sessions".to_string(),
                input: json!({ "action": "board_post", "message": "contract v1" }),
            },
        ];

        let waves = plan_tool_waves(&calls).unwrap();
        assert_eq!(waves.len(), 3);
        assert_eq!(waves[0].len(), 2);
        assert_eq!(waves[0][0].index, 0);
        assert_eq!(waves[0][1].index, 1);
        assert_eq!(
            waves[1],
            vec![ToolExecutionEntry {
                index: 2,
                duplicate_of: None,
                reuse_result: false,
            }]
        );
        assert_eq!(
            waves[2],
            vec![ToolExecutionEntry {
                index: 3,
                duplicate_of: Some(2),
                reuse_result: false,
            }]
        );
    }

    #[test]
    fn memory_save_acts_as_serial_barrier_and_clears_read_reuse() {
        let calls = vec![
            ToolDispatchCall {
                id: "1".to_string(),
                name: "memory".to_string(),
                input: json!({ "action": "list" }),
            },
            ToolDispatchCall {
                id: "2".to_string(),
                name: "memory".to_string(),
                input: json!({
                    "action": "save",
                    "scope": "user",
                    "slug": "rule-a",
                    "title": "Rule A",
                    "summary": "Summary A",
                    "content": "Body A"
                }),
            },
            ToolDispatchCall {
                id: "3".to_string(),
                name: "memory".to_string(),
                input: json!({ "action": "list" }),
            },
        ];

        let waves = plan_tool_waves(&calls).unwrap();
        assert_eq!(waves.len(), 3);
        assert_eq!(waves[0][0].index, 0);
        assert_eq!(waves[1][0].index, 1);
        assert_eq!(waves[2][0].index, 2);
        assert_eq!(waves[2][0].duplicate_of, None);
        assert!(!waves[2][0].reuse_result);
    }

    #[test]
    fn read_only_bash_batches_in_read_waves_when_enabled_and_mutating_bash_is_barrier() {
        let calls = vec![
            ToolDispatchCall {
                id: "1".into(),
                name: "bash".into(),
                input: json!({ "command": "git status -s" }),
            },
            ToolDispatchCall {
                id: "2".into(),
                name: "bash".into(),
                input: json!({ "command": "git log -n 5 --oneline" }),
            },
            ToolDispatchCall {
                id: "3".into(),
                name: "read_file".into(),
                input: json!({ "path": "Cargo.toml" }),
            },
            ToolDispatchCall {
                id: "4".into(),
                name: "bash".into(),
                input: json!({ "command": "cargo test" }),
            },
            ToolDispatchCall {
                id: "5".into(),
                name: "bash".into(),
                input: json!({ "command": "git status -s" }),
            },
        ];

        let parallel = plan_tool_waves_with_options(&calls, &BTreeSet::new(), true).unwrap();
        assert_eq!(parallel.len(), 3);
        assert_eq!(parallel[0].len(), 3); // 2 read-only bash + 1 read_file batched together!
        assert_eq!(parallel[1].len(), 1); // cargo test barrier
        assert_eq!(parallel[2].len(), 1); // post-barrier read_only bash does NOT reuse stale pre-barrier output
        assert_eq!(parallel[2][0].duplicate_of, None);

        let serial = plan_tool_waves_with_options(&calls, &BTreeSet::new(), false).unwrap();
        assert_eq!(serial.len(), 5);
    }

    #[test]
    fn hash_backed_wave_dedup_matches_key_order_independently_and_rejects_adjacent_writes() {
        let calls = vec![
            ToolDispatchCall {
                id: "r1".into(),
                name: "grep".into(),
                input: json!({ "pattern": "foo", "path": "src" }),
            },
            ToolDispatchCall {
                id: "r2".into(),
                name: "grep".into(),
                input: json!({ "path": "src", "pattern": "foo" }),
            },
            ToolDispatchCall {
                id: "w1".into(),
                name: "write_file".into(),
                input: json!({ "path": "a.rs", "content": "x".repeat(4096) }),
            },
            ToolDispatchCall {
                id: "w2".into(),
                name: "write_file".into(),
                input: json!({ "content": "x".repeat(4096), "path": "a.rs" }),
            },
        ];
        let waves = plan_tool_waves(&calls).unwrap();
        assert_eq!(waves.len(), 3);
        assert_eq!(waves[0].len(), 2);
        assert_eq!(waves[0][1].duplicate_of, Some(0));
        assert!(waves[0][1].reuse_result);
        assert_eq!(waves[2][0].duplicate_of, Some(2));
        assert!(!waves[2][0].reuse_result);

        // `-0.0` and `0.0` compare equal under `serde_json::Value` and must hash identically.
        let float_calls = vec![
            ToolDispatchCall {
                id: "f1".into(),
                name: "grep".into(),
                input: json!({ "pattern": "x", "context": 0.0 }),
            },
            ToolDispatchCall {
                id: "f2".into(),
                name: "grep".into(),
                input: json!({ "context": -0.0, "pattern": "x" }),
            },
        ];
        let float_waves = plan_tool_waves(&float_calls).unwrap();
        assert_eq!(float_waves.len(), 1);
        assert_eq!(float_waves[0][1].duplicate_of, Some(0));
    }

    #[test]
    fn validate_read_files_accepts_paths_or_files_and_enforces_combined_cap() {
        let def = crate::tools::builtin_tool_definitions()
            .into_iter()
            .find(|d| d.name == "read_files")
            .expect("read_files def");

        assert!(validate_builtin_input("read_files", &json!({}), &def.schema).is_some());
        assert!(
            validate_builtin_input("read_files", &json!({ "paths": ["a.rs"] }), &def.schema)
                .is_none()
        );
        assert!(
            validate_builtin_input(
                "read_files",
                &json!({ "files": [{ "path": "a.rs", "start_line": 10, "end_line": 40 }] }),
                &def.schema,
            )
            .is_none()
        );
        assert!(
            validate_builtin_input(
                "read_files",
                &json!({ "files": [{ "path": "a.rs", "start_line": 0 }] }),
                &def.schema,
            )
            .is_some()
        );
        let eleven_paths: Vec<String> = (0..11).map(|i| format!("p{i}.rs")).collect();
        let ten_files: Vec<Value> = (0..10)
            .map(|i| json!({ "path": format!("f{i}.rs") }))
            .collect();
        assert!(
            validate_builtin_input(
                "read_files",
                &json!({ "paths": eleven_paths, "files": ten_files }),
                &def.schema,
            )
            .is_some()
        );
    }
}
