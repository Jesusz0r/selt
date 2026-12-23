//! MCP tool naming, schema normalization, discovery budget, and bounded call results
//! (`v0.1.80:agent-core/mcp/{tools,results}.ts`).

use std::collections::BTreeSet;

use selt_shared::permissions::{AgentPermissionMode, normalize_mcp_rule};
use serde_json::{Value, json};

use crate::mcp::config::{
    MAX_MCP_TOOL_BYTES, MAX_MCP_TOOLS, MCP_RESULT_BYTES, SCHEMA_CAP, SCHEMA_MAX_DEPTH,
};

pub const KERNEL_TOOL_NAMES: [&str; 13] = [
    "read_file",
    "read_files",
    "write_file",
    "edit",
    "patch",
    "grep",
    "glob",
    "symbols",
    "bash",
    "web_search",
    "fetch",
    "desktop",
    "browser",
];

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct McpToolAnnotations {
    pub read_only_hint: Option<bool>,
    pub destructive_hint: Option<bool>,
    pub idempotent_hint: Option<bool>,
    pub open_world_hint: Option<bool>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct McpClientTool {
    pub name: String,
    pub description: String,
    pub input_schema: Value,
    pub server: String,
    pub original: String,
    pub annotations: Option<McpToolAnnotations>,
}

impl McpClientTool {
    pub fn is_read_only(&self) -> bool {
        self.annotations.as_ref().and_then(|a| a.read_only_hint) == Some(true)
    }

    pub fn wire_definition(&self) -> Value {
        json!({
            "name": self.name,
            "description": self.description,
            "input_schema": self.input_schema,
        })
    }
}

pub fn mcp_tool_target(tool: &McpClientTool) -> String {
    format!("{}/{}", tool.server, tool.original)
}

pub fn mcp_tool_needs_approval(
    tool: &McpClientTool,
    mode: AgentPermissionMode,
    mcp_allow: &[String],
) -> bool {
    if tool.is_read_only() || mode == AgentPermissionMode::Always {
        return false;
    }
    let Some(target) = normalize_mcp_rule(&mcp_tool_target(tool)) else {
        return true;
    };
    !mcp_allow
        .iter()
        .any(|r| normalize_mcp_rule(r).as_deref() == Some(target.as_str()))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct McpCallResult {
    pub content: String,
    pub is_error: bool,
    pub truncated: bool,
}

fn is_valid_tool_char(ch: char) -> bool {
    ch.is_ascii_alphanumeric() || ch == '_' || ch == '-'
}

pub fn sanitize_mcp_ident(raw: &str, max_len: usize) -> String {
    let mut mapped = String::with_capacity(raw.len());
    let mut last_us = false;
    for ch in raw.chars() {
        if is_valid_tool_char(ch) {
            mapped.push(ch);
            last_us = false;
        } else if !last_us {
            mapped.push('_');
            last_us = true;
        }
    }
    let trimmed = mapped.trim_matches('_');
    let clipped: String = trimmed.chars().take(max_len).collect();
    if clipped.is_empty() {
        "s".to_string()
    } else {
        clipped
    }
}

/// Prefix `mcp_<server>_<tool>` and enforce the 64-character identifier cap.
pub fn mcp_tool_name(server: &str, tool: &str) -> String {
    let mut s = sanitize_mcp_ident(server, 24);
    let mut t = sanitize_mcp_ident(tool, 32);
    let candidate = format!("mcp_{s}_{t}");
    if candidate.len() <= 64 {
        return candidate;
    }
    let budget = 64 - "mcp_".len() - 1;
    if s.len() + t.len() > budget {
        let keep_s = s.len().min((budget / 3).max(4));
        s.truncate(keep_s);
        let rem = budget.saturating_sub(s.len());
        t.truncate(rem);
    }
    let mut out = format!("mcp_{s}_{t}");
    if out.len() > 64 {
        out.truncate(64);
    }
    out
}

/// Zero-allocation byte counter for measuring serialized JSON size without allocating a `String`.
struct ByteCountWriter {
    len: usize,
    cap: usize,
}

impl std::io::Write for ByteCountWriter {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.len = self.len.saturating_add(buf.len());
        if self.len > self.cap {
            return Err(std::io::Error::new(
                std::io::ErrorKind::WriteZero,
                "schema cap exceeded",
            ));
        }
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

fn json_serialized_len_bounded(val: &Value, cap: usize) -> Result<usize, ()> {
    let mut counter = ByteCountWriter { len: 0, cap };
    serde_json::to_writer(&mut counter, val).map_err(|_| ())?;
    Ok(counter.len)
}

fn check_schema_depth(val: &Value, depth: usize) -> Result<(), String> {
    if depth > SCHEMA_MAX_DEPTH {
        return Err("mcp schema is too deep".to_string());
    }
    match val {
        Value::Array(arr) => {
            for item in arr {
                check_schema_depth(item, depth + 1)?;
            }
        }
        Value::Object(obj) => {
            for v in obj.values() {
                check_schema_depth(v, depth + 1)?;
            }
        }
        _ => {}
    }
    Ok(())
}

fn normalize_input_schema_with_len(raw: &Value) -> Result<(Value, usize), String> {
    let Some(obj) = raw.as_object() else {
        return Err("inputSchema must be a JSON object".to_string());
    };
    check_schema_depth(raw, 0)?;
    let mut normalized = obj.clone();
    if normalized.get("type").and_then(Value::as_str) != Some("object") {
        normalized.insert("type".into(), Value::String("object".into()));
    }
    let canon = Value::Object(normalized);
    let encoded_len = json_serialized_len_bounded(&canon, SCHEMA_CAP)
        .map_err(|()| format!("inputSchema exceeds {SCHEMA_CAP} bytes"))?;
    Ok((canon, encoded_len))
}

pub fn normalize_input_schema(raw: &Value) -> Result<Value, String> {
    normalize_input_schema_with_len(raw).map(|(v, _)| v)
}

pub fn normalize_mcp_discovery(server: &str, raw_tools: &[Value]) -> Vec<McpClientTool> {
    let mut seen = BTreeSet::new();
    let mut out = Vec::new();
    let mut total_bytes = 0usize;
    let default_schema = json!({"type": "object", "properties": {}});

    for raw in raw_tools {
        if out.len() >= MAX_MCP_TOOLS {
            break;
        }
        let Some(obj) = raw.as_object() else {
            continue;
        };
        let Some(orig_name) = obj
            .get("name")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            continue;
        };
        let name = mcp_tool_name(server, orig_name);
        if KERNEL_TOOL_NAMES.contains(&name.as_str()) || !seen.insert(name.clone()) {
            continue;
        }
        let schema_ref = obj
            .get("inputSchema")
            .or_else(|| obj.get("input_schema"))
            .unwrap_or(&default_schema);
        let Ok((input_schema, schema_len)) = normalize_input_schema_with_len(schema_ref) else {
            continue;
        };
        let desc_raw = obj.get("description").and_then(Value::as_str).unwrap_or("");
        let desc = if desc_raw.len() <= 4096 {
            desc_raw.to_string()
        } else {
            desc_raw.chars().take(4096).collect::<String>()
        };
        let annotations =
            obj.get("annotations")
                .and_then(Value::as_object)
                .map(|a| McpToolAnnotations {
                    read_only_hint: a.get("readOnlyHint").and_then(Value::as_bool),
                    destructive_hint: a.get("destructiveHint").and_then(Value::as_bool),
                    idempotent_hint: a.get("idempotentHint").and_then(Value::as_bool),
                    open_world_hint: a.get("openWorldHint").and_then(Value::as_bool),
                });
        let row_bytes = name.len() + desc.len() + schema_len;
        if total_bytes + row_bytes > MAX_MCP_TOOL_BYTES {
            break;
        }
        total_bytes += row_bytes;
        out.push(McpClientTool {
            name,
            description: desc,
            input_schema,
            server: server.to_string(),
            original: orig_name.to_string(),
            annotations,
        });
    }
    out
}

fn stable_output_json(val: &Value) -> Result<String, &'static str> {
    check_schema_depth(val, 0).map_err(|_| "invalid json")?;
    let s = serde_json::to_string(val).map_err(|_| "invalid json")?;
    if s.len() > MCP_RESULT_BYTES {
        Err("too-large")
    } else {
        Ok(s)
    }
}

pub fn normalize_mcp_call_result(raw: &Value) -> McpCallResult {
    let Some(obj) = raw.as_object() else {
        return McpCallResult {
            content: "error: invalid mcp tool result".to_string(),
            is_error: true,
            truncated: false,
        };
    };
    let is_error = obj.get("isError").and_then(Value::as_bool) == Some(true);
    let mut parts: Vec<String> = Vec::new();
    let mut structured_canon: Option<String> = None;

    if let Some(sc) = obj.get("structuredContent")
        && !sc.is_null()
    {
        match stable_output_json(sc) {
            Ok(encoded) => {
                parts.push(format!("[mcp structuredContent] {encoded}"));
                structured_canon = Some(encoded);
            }
            Err(reason) => {
                parts.push(format!("[mcp structuredContent omitted: {reason}]"));
            }
        }
    }

    let mut text_parts = Vec::new();
    if let Some(blocks) = obj.get("content").and_then(Value::as_array) {
        for b in blocks {
            let Some(bobj) = b.as_object() else {
                continue;
            };
            match bobj.get("type").and_then(Value::as_str) {
                Some("text") => {
                    if let Some(t) = bobj.get("text").and_then(Value::as_str) {
                        text_parts.push(t.to_string());
                    }
                }
                Some("json") => {
                    if let Some(j) = bobj.get("json") {
                        match stable_output_json(j) {
                            Ok(s) => parts.push(format!("[mcp json] {s}")),
                            Err(r) => parts.push(format!("[mcp json omitted: {r}]")),
                        }
                    }
                }
                Some("resource") => {
                    let res = bobj.get("resource").unwrap_or(b);
                    let meta = json!({
                        "uri": res.get("uri").and_then(Value::as_str).unwrap_or(""),
                        "mimeType": res.get("mimeType").and_then(Value::as_str),
                    });
                    if let Ok(s) = stable_output_json(&meta) {
                        parts.push(format!("[mcp resource] {s}"));
                    }
                    if res.get("blob").is_some() {
                        parts.push("[mcp resource payload omitted: binary blob]".to_string());
                    }
                }
                Some("resource_link") => {
                    let meta = json!({
                        "uri": bobj.get("uri").and_then(Value::as_str).unwrap_or(""),
                        "name": bobj.get("name").and_then(Value::as_str),
                    });
                    if let Ok(s) = stable_output_json(&meta) {
                        parts.push(format!("[mcp resource_link] {s}"));
                    }
                }
                Some(kind @ ("image" | "audio")) => {
                    parts.push(format!("[mcp {kind} omitted: binary payload]"));
                }
                _ => parts.push("[mcp content omitted: unsupported content]".to_string()),
            }
        }
    } else if let Some(s) = obj.get("content").and_then(Value::as_str) {
        text_parts.push(s.to_string());
    }

    for text in text_parts {
        if let Some(ref sc_str) = structured_canon
            && text.len() <= MCP_RESULT_BYTES
            && let Ok(parsed) = serde_json::from_str::<Value>(&text)
            && stable_output_json(&parsed).ok().as_ref() == Some(sc_str)
        {
            continue;
        }
        if !text.is_empty() {
            parts.push(text);
        }
    }

    if parts.is_empty() {
        parts.push(if is_error {
            "error: mcp tool failed".to_string()
        } else {
            "(no output)".to_string()
        });
    }

    let mut joined = parts.join("\n");
    let mut truncated = false;
    if joined.len() > MCP_RESULT_BYTES {
        let mut end = MCP_RESULT_BYTES;
        while end > 0 && !joined.is_char_boundary(end) {
            end -= 1;
        }
        joined.truncate(end);
        joined.push_str("\n[truncated]");
        truncated = true;
    }

    McpCallResult {
        content: joined,
        is_error,
        truncated,
    }
}
