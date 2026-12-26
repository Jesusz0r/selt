//! Transactional all-or-nothing multi-file `patch` tool (`operations` batch or standard
//! unified diff).
//!
//! Two-phase execution:
//! 1. **Validate & Plan (zero disk writes)**: confines every path inside `cwd`, enforces
//!    sensitive-path, host-protected (`mine`), and subagent claim guards, reads all existing
//!    target files in parallel, and applies every hunk/edit in memory via `apply_atomic_edits`.
//!    If ANY file or hunk fails, zero files are modified on disk.
//! 2. **Commit**: atomically writes every prepared buffer via `durable_atomic_write` preserving
//!    Unix modes, performs creates/deletes/moves, and notifies `fs_index`.

use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};

use serde_json::{Value, json};

use crate::tool_dispatch::{SchemaType, ToolSchema};
use crate::tools::fs_edit::{
    apply_atomic_edits, check_existing_mutable_file, check_mutation_guards, edit_miss_diagnostic,
    find_fuzzy_edit_span, format_ambiguous_match_error, normalize_crlf, read_unix_mode,
    restore_crlf, write_atomic_with_mode,
};
use crate::tools::fs_index::{mark_workspace_dirty, notify_file_mutated};
use crate::tools::fs_tools::{attach_rule_bodies_for_files, confine_write_path_with_root};
use crate::tools::{BuiltinToolDef, ToolContext, ToolExecResult};

pub const PATCH_TOOL_NAME: &str = "patch";
const MAX_PATCH_OPERATIONS: usize = 32;
const MAX_UNIFIED_DIFF_BYTES: usize = 512 * 1024;

pub fn patch_tool_definition() -> BuiltinToolDef {
    // Old/new are enforced in `parse_operations_array` (exactly one of the
    // `*_text` / `*_string` spellings each) so both alias spellings validate here.
    let edit_item = ToolSchema {
        kind: SchemaType::Object,
        additional_properties: Some(false),
        required: Vec::new(),
        properties: BTreeMap::from([
            (
                "old_text".to_string(),
                ToolSchema {
                    kind: SchemaType::String,
                    ..Default::default()
                },
            ),
            (
                "old_string".to_string(),
                ToolSchema {
                    kind: SchemaType::String,
                    ..Default::default()
                },
            ),
            (
                "new_text".to_string(),
                ToolSchema {
                    kind: SchemaType::String,
                    ..Default::default()
                },
            ),
            (
                "new_string".to_string(),
                ToolSchema {
                    kind: SchemaType::String,
                    ..Default::default()
                },
            ),
            (
                "replace_all".to_string(),
                ToolSchema {
                    kind: SchemaType::Boolean,
                    ..Default::default()
                },
            ),
        ]),
        ..Default::default()
    };

    let op_item = ToolSchema {
        kind: SchemaType::Object,
        additional_properties: Some(false),
        required: vec!["op".to_string(), "path".to_string()],
        properties: BTreeMap::from([
            (
                "op".to_string(),
                ToolSchema {
                    kind: SchemaType::String,
                    min_length: Some(1),
                    ..Default::default()
                },
            ),
            (
                "path".to_string(),
                ToolSchema {
                    kind: SchemaType::String,
                    min_length: Some(1),
                    ..Default::default()
                },
            ),
            (
                "to_path".to_string(),
                ToolSchema {
                    kind: SchemaType::String,
                    min_length: Some(1),
                    ..Default::default()
                },
            ),
            (
                "content".to_string(),
                ToolSchema {
                    kind: SchemaType::String,
                    ..Default::default()
                },
            ),
            (
                "edits".to_string(),
                ToolSchema {
                    kind: SchemaType::Array,
                    min_items: Some(1),
                    items: Some(Box::new(edit_item)),
                    ..Default::default()
                },
            ),
            (
                "old_text".to_string(),
                ToolSchema {
                    kind: SchemaType::String,
                    ..Default::default()
                },
            ),
            (
                "old_string".to_string(),
                ToolSchema {
                    kind: SchemaType::String,
                    ..Default::default()
                },
            ),
            (
                "new_text".to_string(),
                ToolSchema {
                    kind: SchemaType::String,
                    ..Default::default()
                },
            ),
            (
                "new_string".to_string(),
                ToolSchema {
                    kind: SchemaType::String,
                    ..Default::default()
                },
            ),
            (
                "replace_all".to_string(),
                ToolSchema {
                    kind: SchemaType::Boolean,
                    ..Default::default()
                },
            ),
        ]),
        ..Default::default()
    };

    BuiltinToolDef {
        name: PATCH_TOOL_NAME,
        wire_definition: json!({
            "name": PATCH_TOOL_NAME,
            "description": "Apply a multi-file refactoring transactionally (validates every file and hunk in memory before touching disk so validation errors modify 0 files, with reverse rollback if a mid-commit I/O error occurs). Provide either `operations` (up to 32 update/create/delete/move entries) or a standard `unified_diff` (`--- a/...`, `+++ b/...`, `@@ ... @@`). Prefer `patch` over sequential `edit` calls when coordinating changes across 2+ files.",
            "input_schema": {
                "type": "object",
                "additionalProperties": false,
                "properties": {
                    "operations": {
                        "type": "array",
                        "minItems": 1,
                        "maxItems": MAX_PATCH_OPERATIONS,
                        "items": {
                            "type": "object",
                            "additionalProperties": false,
                            "required": ["op", "path"],
                            "properties": {
                                "op": { "type": "string", "enum": ["update", "edit", "modify", "create", "add", "delete", "remove", "move", "rename"] },
                                "path": { "type": "string", "minLength": 1 },
                                "to_path": { "type": "string", "minLength": 1 },
                                "content": { "type": "string" },
                                "old_text": { "type": "string" },
                                "old_string": { "type": "string" },
                                "new_text": { "type": "string" },
                                "new_string": { "type": "string" },
                                "replace_all": { "type": "boolean" },
                                "edits": {
                                    "type": "array",
                                    "minItems": 1,
                                    "items": {
                                        "type": "object",
                                        "additionalProperties": false,
                                        "properties": {
                                            "old_text": { "type": "string" },
                                            "old_string": { "type": "string" },
                                            "new_text": { "type": "string" },
                                            "new_string": { "type": "string" },
                                            "replace_all": { "type": "boolean" }
                                        }
                                    }
                                }
                            }
                        }
                    },
                    "unified_diff": {
                        "type": "string",
                        "minLength": 1,
                        "description": "Standard unified diff across 1..=32 files."
                    }
                }
            }
        }),
        schema: ToolSchema {
            kind: SchemaType::Object,
            additional_properties: Some(false),
            properties: BTreeMap::from([
                (
                    "operations".to_string(),
                    ToolSchema {
                        kind: SchemaType::Array,
                        min_items: Some(1),
                        max_items: Some(MAX_PATCH_OPERATIONS),
                        items: Some(Box::new(op_item)),
                        ..Default::default()
                    },
                ),
                (
                    "unified_diff".to_string(),
                    ToolSchema {
                        kind: SchemaType::String,
                        min_length: Some(1),
                        ..Default::default()
                    },
                ),
            ]),
            ..Default::default()
        },
    }
}

#[derive(Debug, Clone)]
struct PatchEdit {
    old: String,
    new: String,
    replace_all: bool,
    /// 1-indexed `-old_start` line hint from a unified-diff hunk header.
    /// `None` for `operations` edits (exact-match semantics unchanged).
    old_start: Option<usize>,
}

impl PatchEdit {
    fn operation(old: String, new: String, replace_all: bool) -> Self {
        Self {
            old,
            new,
            replace_all,
            old_start: None,
        }
    }
}

#[derive(Debug, Clone)]
enum ParsedPatchOp {
    Update {
        path: String,
        edits: Vec<PatchEdit>,
    },
    Create {
        path: String,
        content: String,
    },
    Delete {
        path: String,
    },
    Move {
        path: String,
        to_path: String,
        edits: Vec<PatchEdit>,
    },
}

fn strip_diff_prefix(raw: &str) -> &str {
    let trimmed = raw.trim().split('\t').next().unwrap_or("").trim();
    trimmed
        .strip_prefix("a/")
        .or_else(|| trimmed.strip_prefix("b/"))
        .unwrap_or(trimmed)
}

/// Parse the `-old_start` line hint from a hunk header such as
/// `@@ -12,3 +12,4 @@ optional context` (`None` when absent or malformed).
fn parse_hunk_old_start(header: &str) -> Option<usize> {
    let rest = header.strip_prefix("@@")?.trim();
    let first = rest.split_whitespace().next()?;
    let num = first.strip_prefix('-')?;
    let start = num.split(',').next()?;
    start.parse::<usize>().ok().filter(|n| *n > 0)
}

/// Parse a standard unified diff into structured `ParsedPatchOp` entries.
fn parse_unified_diff(diff: &str) -> Result<Vec<ParsedPatchOp>, String> {
    if diff.len() > MAX_UNIFIED_DIFF_BYTES {
        return Err(format!(
            "unified_diff exceeds {} KiB limit",
            MAX_UNIFIED_DIFF_BYTES / 1024
        ));
    }
    let lines: Vec<&str> = diff.lines().collect();
    let mut ops: Vec<ParsedPatchOp> = Vec::new();
    let mut i = 0usize;

    while i < lines.len() {
        let line = lines[i];
        if !line.starts_with("--- ") {
            i += 1;
            continue;
        }
        let old_header = line[4..].trim();
        i += 1;
        if i >= lines.len() || !lines[i].starts_with("+++ ") {
            return Err("invalid unified_diff: expected '+++' header after '---'".to_string());
        }
        let new_header = lines[i][4..].trim();
        i += 1;

        let old_path = strip_diff_prefix(old_header);
        let new_path = strip_diff_prefix(new_header);
        let is_create = old_path == "/dev/null";
        let is_delete = new_path == "/dev/null";

        let mut hunks: Vec<(String, String, Option<usize>)> = Vec::new();
        let mut created_lines: Vec<&str> = Vec::new();

        while i < lines.len()
            && !lines[i].starts_with("--- ")
            && !lines[i].starts_with("diff --git ")
        {
            if !lines[i].starts_with("@@ ") {
                i += 1;
                continue;
            }
            let old_start = parse_hunk_old_start(lines[i]);
            i += 1;
            let mut old_block: Vec<&str> = Vec::new();
            let mut new_block: Vec<&str> = Vec::new();
            while i < lines.len()
                && !lines[i].starts_with("@@ ")
                && !lines[i].starts_with("--- ")
                && !lines[i].starts_with("diff --git ")
            {
                let hl = lines[i];
                if hl.starts_with("\\ No newline at end of file") {
                    i += 1;
                    continue;
                }
                if let Some(rest) = hl.strip_prefix(' ') {
                    old_block.push(rest);
                    new_block.push(rest);
                } else if let Some(rest) = hl.strip_prefix('-') {
                    old_block.push(rest);
                } else if let Some(rest) = hl.strip_prefix('+') {
                    new_block.push(rest);
                    if is_create {
                        created_lines.push(rest);
                    }
                } else if hl.is_empty() {
                    old_block.push("");
                    new_block.push("");
                } else {
                    break;
                }
                i += 1;
            }
            if !is_create && !is_delete {
                if old_block.is_empty() {
                    return Err(format!(
                        "invalid unified_diff hunk for '{new_path}': hunk has no context or removed lines"
                    ));
                }
                hunks.push((old_block.join("\n"), new_block.join("\n"), old_start));
            }
        }

        if is_create {
            if new_path.is_empty() {
                return Err(
                    "invalid unified_diff: missing target path for created file".to_string()
                );
            }
            let mut content = created_lines.join("\n");
            if !content.is_empty() {
                content.push('\n');
            }
            ops.push(ParsedPatchOp::Create {
                path: new_path.to_string(),
                content,
            });
        } else if is_delete {
            if old_path.is_empty() {
                return Err(
                    "invalid unified_diff: missing target path for deleted file".to_string()
                );
            }
            ops.push(ParsedPatchOp::Delete {
                path: old_path.to_string(),
            });
        } else {
            if new_path.is_empty() {
                return Err("invalid unified_diff: missing target path".to_string());
            }
            if hunks.is_empty() {
                return Err(format!(
                    "invalid unified_diff: no hunks found for '{new_path}'"
                ));
            }
            let edits: Vec<PatchEdit> = hunks
                .into_iter()
                .map(|(o, n, old_start)| PatchEdit {
                    old: o,
                    new: n,
                    replace_all: false,
                    old_start,
                })
                .collect();
            if old_path != new_path && !old_path.is_empty() {
                ops.push(ParsedPatchOp::Move {
                    path: old_path.to_string(),
                    to_path: new_path.to_string(),
                    edits,
                });
            } else {
                ops.push(ParsedPatchOp::Update {
                    path: new_path.to_string(),
                    edits,
                });
            }
        }

        if ops.len() > MAX_PATCH_OPERATIONS {
            return Err(format!(
                "unified_diff exceeds maximum of {MAX_PATCH_OPERATIONS} file operations"
            ));
        }
    }

    if ops.is_empty() {
        return Err("unified_diff contained no valid file headers (`---` / `+++`)".to_string());
    }
    Ok(ops)
}

fn parse_operations_array(arr: &[Value]) -> Result<Vec<ParsedPatchOp>, String> {
    if arr.is_empty() {
        return Err("patch.operations cannot be empty".to_string());
    }
    if arr.len() > MAX_PATCH_OPERATIONS {
        return Err(format!(
            "patch.operations supports at most {MAX_PATCH_OPERATIONS} entries"
        ));
    }
    let mut ops = Vec::with_capacity(arr.len());
    for (idx, item) in arr.iter().enumerate() {
        let Some(obj) = item.as_object() else {
            return Err(format!("operations[{idx}] must be an object"));
        };
        let op_raw = obj
            .get("op")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("");
        let op = op_raw.to_ascii_lowercase();
        let path = obj
            .get("path")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| format!("operations[{idx}].path is required"))?
            .to_string();

        // Resolve one old/new pair from either the `*_text` or `*_string`
        // spelling, rejecting conflicting pairs that set both spellings.
        let resolve_pair = |src: &serde_json::Map<String, Value>,
                            ctx: &str|
         -> Result<(String, String, bool), String> {
            let pick = |text_key: &str, string_key: &str| -> Result<Option<String>, String> {
                let text_val = src.get(text_key).and_then(Value::as_str);
                let string_val = src.get(string_key).and_then(Value::as_str);
                match (text_val, string_val) {
                    (Some(a), Some(b)) if a != b => Err(format!(
                        "{ctx}: conflicting '{text_key}' and '{string_key}' values"
                    )),
                    (Some(a), _) => Ok(Some(a.to_string())),
                    (_, Some(b)) => Ok(Some(b.to_string())),
                    (None, None) => Ok(None),
                }
            };
            let old = pick("old_text", "old_string")?
                .ok_or_else(|| format!("{ctx}.old_text is required (or {ctx}.old_string)"))?;
            let new = pick("new_text", "new_string")?
                .ok_or_else(|| format!("{ctx}.new_text is required (or {ctx}.new_string)"))?;
            let ra = src
                .get("replace_all")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            Ok((old, new, ra))
        };

        let parse_edits = |required: bool| -> Result<Vec<PatchEdit>, String> {
            let has_edits = obj.get("edits").is_some_and(|v| !v.is_null());
            let has_flat = [
                "old_text",
                "old_string",
                "new_text",
                "new_string",
                "replace_all",
            ]
            .iter()
            .any(|key| obj.get(*key).is_some_and(|v| !v.is_null()));
            if has_edits && has_flat {
                return Err(format!(
                    "operations[{idx}]: specify either 'edits' or flat old_text/new_text, not both"
                ));
            }
            if has_flat {
                let (old, new, ra) = resolve_pair(obj, &format!("operations[{idx}]"))?;
                return Ok(vec![PatchEdit::operation(old, new, ra)]);
            }
            let Some(val) = obj.get("edits").filter(|v| !v.is_null()) else {
                return if required {
                    Err(format!(
                        "operations[{idx}].edits is required for op='{op}' (or provide flat old_text/new_text)"
                    ))
                } else {
                    Ok(Vec::new())
                };
            };
            let Some(earr) = val.as_array() else {
                return Err(format!("operations[{idx}].edits must be an array"));
            };
            if earr.is_empty() {
                return Err(format!("operations[{idx}].edits cannot be empty"));
            }
            let mut out = Vec::with_capacity(earr.len());
            for (ei, e) in earr.iter().enumerate() {
                let Some(eobj) = e.as_object() else {
                    return Err(format!("operations[{idx}].edits[{ei}] must be an object"));
                };
                let (old, new, ra) = resolve_pair(eobj, &format!("operations[{idx}].edits[{ei}]"))?;
                out.push(PatchEdit::operation(old, new, ra));
            }
            Ok(out)
        };

        match op.as_str() {
            "update" | "edit" | "modify" => ops.push(ParsedPatchOp::Update {
                path,
                edits: parse_edits(true)?,
            }),
            "create" | "add" => {
                let content = obj
                    .get("content")
                    .and_then(Value::as_str)
                    .ok_or_else(|| format!("operations[{idx}].content is required for create"))?
                    .to_string();
                ops.push(ParsedPatchOp::Create { path, content });
            }
            "delete" | "remove" => ops.push(ParsedPatchOp::Delete { path }),
            "move" | "rename" => {
                let to_path = obj
                    .get("to_path")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| format!("operations[{idx}].to_path is required for move"))?
                    .to_string();
                ops.push(ParsedPatchOp::Move {
                    path,
                    to_path,
                    edits: parse_edits(false)?,
                });
            }
            _ => {
                return Err(format!(
                    "operations[{idx}]: unsupported op '{op_raw}' (use update, create, delete, or move)"
                ));
            }
        }
    }
    Ok(ops)
}

fn record_applied_shift(applied_shifts: &mut Vec<(i64, i64)>, current_line: i64, delta: i64) {
    let mut orig_line = current_line;
    for &(orig, d) in &*applied_shifts {
        if orig < orig_line {
            orig_line = orig_line.saturating_sub(d).max(orig);
        } else {
            break;
        }
    }
    let idx = applied_shifts.partition_point(|&(o, _)| o <= orig_line);
    applied_shifts.insert(idx, (orig_line, delta));
}

/// Apply parsed edits to `raw`. Edits without any line hint keep the exact
/// `apply_atomic_edits` semantics. When unified-diff hunks carry an
/// `old_start` hint, edits apply sequentially: exact matches are preferred on
/// full-line boundaries, a 0-match hunk falls back to the shared fuzzy span
/// matcher, and a multi-match block is disambiguated to the uniquely closest
/// occurrence within 30 lines of the hint adjusted only by earlier shifts
/// strictly above it (so out-of-order hunks stay correct); ties or distant
/// hints fail with the normal ambiguity error instead of guessing.
fn apply_patch_edits(raw: &str, edits: &[PatchEdit]) -> Result<String, String> {
    if edits.iter().all(|edit| edit.old_start.is_none()) {
        let specs: Vec<(&str, &str, bool)> = edits
            .iter()
            .map(|edit| (edit.old.as_str(), edit.new.as_str(), edit.replace_all))
            .collect();
        return apply_atomic_edits(raw, &specs);
    }
    let (lf_content, was_crlf) = normalize_crlf(raw);
    let mut buf = lf_content.into_owned();
    let mut applied_shifts: Vec<(i64, i64)> = Vec::new();
    for edit in edits {
        let old = normalize_crlf(&edit.old).0.into_owned();
        let new = normalize_crlf(&edit.new).0.into_owned();
        if old.is_empty() {
            return Err("old_text cannot be empty".to_string());
        }
        let newline_delta = i64::try_from(new.matches('\n').count())
            .unwrap_or(i64::MAX)
            .saturating_sub(i64::try_from(old.matches('\n').count()).unwrap_or(i64::MAX));
        let mut candidates: Vec<(usize, usize)> = Vec::new();
        let mut prev_pos = 0usize;
        let mut cur_line = 1usize;
        for (pos, _) in buf.match_indices(&old) {
            cur_line += buf[prev_pos..pos].matches('\n').count();
            prev_pos = pos;
            candidates.push((pos, cur_line));
        }
        if candidates.is_empty() {
            if !edit.replace_all
                && let Some((s, e, adjusted)) = find_fuzzy_edit_span(&buf, &old, &new)
            {
                let chosen_line = i64::try_from(buf[..s].matches('\n').count().saturating_add(1))
                    .unwrap_or(i64::MAX);
                let effective_delta = i64::try_from(adjusted.matches('\n').count())
                    .unwrap_or(i64::MAX)
                    .saturating_sub(
                        i64::try_from(buf[s..e].matches('\n').count()).unwrap_or(i64::MAX),
                    );
                buf.replace_range(s..e, &adjusted);
                record_applied_shift(&mut applied_shifts, chosen_line, effective_delta);
                continue;
            }
            return Err(edit_miss_diagnostic(&buf, &old));
        }
        if edit.old_start.is_some() {
            let bytes = buf.as_bytes();
            let full_line: Vec<(usize, usize)> = candidates
                .iter()
                .copied()
                .filter(|&(pos, _)| {
                    let end = pos + old.len();
                    (pos == 0 || bytes[pos - 1] == b'\n')
                        && (end == bytes.len() || bytes[end] == b'\n')
                })
                .collect();
            if !full_line.is_empty() {
                candidates = full_line;
            }
        }
        let ambiguous_error = |candidates: &[(usize, usize)], buf: &str| {
            let positions: Vec<usize> = candidates.iter().map(|&(p, _)| p).collect();
            format_ambiguous_match_error(buf, &positions)
        };
        let (chosen, chosen_line) = if candidates.len() == 1 {
            candidates[0]
        } else {
            let Some(hint) = edit.old_start else {
                return Err(ambiguous_error(&candidates, &buf));
            };
            let hint_i64 = i64::try_from(hint).unwrap_or(i64::MAX);
            let adjusted = applied_shifts
                .iter()
                .filter(|(orig, _)| *orig < hint_i64)
                .fold(hint_i64, |acc, (_, d)| acc.saturating_add(*d));
            let mut best: Option<(usize, usize, u64)> = None;
            let mut tied = false;
            for &(pos, line) in &candidates {
                let line_i64 = i64::try_from(line).unwrap_or(i64::MAX);
                let distance = line_i64.abs_diff(adjusted);
                match best {
                    None => {
                        best = Some((pos, line, distance));
                        tied = false;
                    }
                    Some((_, _, best_distance)) if distance < best_distance => {
                        best = Some((pos, line, distance));
                        tied = false;
                    }
                    Some((_, _, best_distance)) if distance == best_distance => {
                        tied = true;
                    }
                    _ => {}
                }
            }
            let (pos, line, distance) =
                best.unwrap_or((candidates[0].0, candidates[0].1, u64::MAX));
            if tied || distance > 30 {
                return Err(ambiguous_error(&candidates, &buf));
            }
            (pos, line)
        };
        let chosen_line_i64 = i64::try_from(chosen_line).unwrap_or(i64::MAX);
        buf.replace_range(chosen..chosen + old.len(), &new);
        record_applied_shift(&mut applied_shifts, chosen_line_i64, newline_delta);
    }
    Ok(restore_crlf(buf, was_crlf))
}

enum PlannedCommit {
    Write {
        display: String,
        target: PathBuf,
        bytes: Vec<u8>,
        prior_bytes: Option<Vec<u8>>,
        prior_mode: Option<u32>,
        verb: &'static str,
    },
    Delete {
        display: String,
        target: PathBuf,
        original_bytes: Vec<u8>,
        original_mode: Option<u32>,
    },
    Move {
        display_from: String,
        display_to: String,
        src: PathBuf,
        dst: PathBuf,
        bytes: Vec<u8>,
        src_original_bytes: Vec<u8>,
        src_mode: Option<u32>,
        prior_dst_bytes: Option<Vec<u8>>,
        prior_dst_mode: Option<u32>,
    },
}

enum UndoStep {
    RestoreFile {
        path: PathBuf,
        bytes: Vec<u8>,
        mode: Option<u32>,
    },
    RemoveFile {
        path: PathBuf,
    },
}

fn rollback_applied(undo_steps: Vec<UndoStep>) -> Result<usize, String> {
    let total = undo_steps.len();
    let mut errors = Vec::new();
    for step in undo_steps.into_iter().rev() {
        match step {
            UndoStep::RestoreFile { path, bytes, mode } => {
                if let Err(e) = write_atomic_with_mode(&path, &bytes, mode, true) {
                    errors.push(format!("restore {}: {e}", path.display()));
                }
            }
            UndoStep::RemoveFile { path } => {
                if let Err(e) = fs::remove_file(&path)
                    && e.kind() != std::io::ErrorKind::NotFound
                {
                    errors.push(format!("remove {}: {e}", path.display()));
                }
            }
        }
    }
    if errors.is_empty() {
        Ok(total)
    } else {
        Err(errors.join("; "))
    }
}

/// Refuse `delete` / `move` when the caller-supplied path is itself a symlink so canonicalization
/// can never silently unlink the symlink's target file instead of the requested path.
fn reject_direct_symlink(root: &Path, raw_path: &str, op: &str) -> Result<(), String> {
    let expanded = selt_shared::expand_tilde_path(raw_path);
    let joined = if expanded.is_absolute() {
        expanded
    } else {
        root.join(expanded)
    };
    if let Ok(meta) = fs::symlink_metadata(&joined)
        && meta.file_type().is_symlink()
    {
        return Err(format!(
            "error: refusing to {op} symlink '{raw_path}' directly"
        ));
    }
    Ok(())
}

fn check_existing_mutable(
    ctx: &ToolContext,
    root: &Path,
    raw_path: &str,
) -> Result<PathBuf, (bool, String)> {
    check_existing_mutable_file(ctx, root, raw_path)
}

fn check_write_target(
    ctx: &ToolContext,
    root: &Path,
    raw_path: &str,
) -> Result<PathBuf, (bool, String)> {
    let target = confine_write_path_with_root(ctx, root, raw_path).map_err(|e| (true, e))?;
    check_mutation_guards(ctx, &target).map_err(|e| (true, e))?;
    Ok(target)
}

/// Extract every target file path referenced by a `patch` tool call for host-lease admission
/// and compaction file-inventory tracking.
pub(crate) fn extract_patch_target_paths(input: &Value) -> Vec<String> {
    let mut paths = Vec::new();
    if let Some(arr) = input.get("operations").and_then(Value::as_array) {
        for item in arr {
            if let Some(p) = item
                .get("path")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                paths.push(p.to_string());
            }
            if let Some(tp) = item
                .get("to_path")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                paths.push(tp.to_string());
            }
        }
    } else if let Some(diff) = input.get("unified_diff").and_then(Value::as_str)
        && let Ok(ops) = parse_unified_diff(diff)
    {
        for op in ops {
            match op {
                ParsedPatchOp::Update { path, .. }
                | ParsedPatchOp::Create { path, .. }
                | ParsedPatchOp::Delete { path } => paths.push(path),
                ParsedPatchOp::Move { path, to_path, .. } => {
                    paths.push(path);
                    paths.push(to_path);
                }
            }
        }
    }
    paths
}

pub fn run_patch(ctx: &ToolContext, input: &Value) -> ToolExecResult {
    let has_ops = input.get("operations").is_some_and(|v| !v.is_null());
    let has_diff = input.get("unified_diff").is_some_and(|v| !v.is_null());
    if has_ops == has_diff {
        return ToolExecResult::err(
            "error: patch requires exactly one of 'operations' or 'unified_diff'",
        );
    }

    let parsed_ops = if let Some(arr) = input.get("operations").and_then(Value::as_array) {
        match parse_operations_array(arr) {
            Ok(ops) => ops,
            Err(e) => return ToolExecResult::err(format!("error: {e}")),
        }
    } else if let Some(diff) = input.get("unified_diff").and_then(Value::as_str) {
        match parse_unified_diff(diff) {
            Ok(ops) => ops,
            Err(e) => return ToolExecResult::err(format!("error: {e}")),
        }
    } else {
        return ToolExecResult::err("error: patch requires 'operations' or 'unified_diff'");
    };

    // Phase 1a: Resolve, confine, and guard EVERY path before reading or writing anything.
    enum ResolvedOp {
        Update {
            path: String,
            canon: PathBuf,
            edits: Vec<PatchEdit>,
        },
        Create {
            path: String,
            target: PathBuf,
            content: String,
        },
        Delete {
            path: String,
            canon: PathBuf,
        },
        Move {
            path: String,
            to_path: String,
            src: PathBuf,
            dst: PathBuf,
            edits: Vec<PatchEdit>,
        },
    }

    // Canonicalize `ctx.cwd` once for the entire transaction instead of up to 64x.
    let root = fs::canonicalize(&ctx.cwd).unwrap_or_else(|_| ctx.cwd.clone());
    let mut touched_paths: HashSet<PathBuf> = HashSet::new();
    let mut update_targets: HashSet<PathBuf> = HashSet::new();
    let mut resolved: Vec<ResolvedOp> = Vec::with_capacity(parsed_ops.len());

    let mut register_target = |p: &Path, label: &str| -> Result<(), String> {
        if !touched_paths.insert(p.to_path_buf()) {
            return Err(format!(
                "error: duplicate/conflicting target path '{label}' in single patch transaction"
            ));
        }
        Ok(())
    };

    for op in parsed_ops {
        match op {
            ParsedPatchOp::Update { path, edits } => {
                let canon = match check_existing_mutable(ctx, &root, &path) {
                    Ok(c) => c,
                    Err((true, e)) => return ToolExecResult::refused(e),
                    Err((false, e)) => return ToolExecResult::err(e),
                };
                // Repeated updates to one file merge in order; every other
                // conflicting reuse of a target path still fails atomically.
                if update_targets.contains(&canon) {
                    let merged = resolved.iter_mut().find_map(|r| match r {
                        ResolvedOp::Update {
                            canon: existing_canon,
                            edits: existing_edits,
                            ..
                        } if *existing_canon == canon => Some(existing_edits),
                        _ => None,
                    });
                    match merged {
                        Some(existing_edits) => existing_edits.extend(edits),
                        None => {
                            return ToolExecResult::err(format!(
                                "error: duplicate/conflicting target path '{path}' in single patch transaction"
                            ));
                        }
                    }
                } else {
                    if let Err(e) = register_target(&canon, &path) {
                        return ToolExecResult::err(e);
                    }
                    update_targets.insert(canon.clone());
                    resolved.push(ResolvedOp::Update { path, canon, edits });
                }
            }
            ParsedPatchOp::Create { path, content } => {
                let target = match check_write_target(ctx, &root, &path) {
                    Ok(t) => t,
                    Err((true, e)) => return ToolExecResult::refused(e),
                    Err((false, e)) => return ToolExecResult::err(e),
                };
                if target.is_dir() {
                    return ToolExecResult::err(format!(
                        "error: patch create target '{path}' is an existing directory"
                    ));
                }
                if let Err(e) = register_target(&target, &path) {
                    return ToolExecResult::err(e);
                }
                resolved.push(ResolvedOp::Create {
                    path,
                    target,
                    content,
                });
            }
            ParsedPatchOp::Delete { path } => {
                let canon = match check_existing_mutable(ctx, &root, &path) {
                    Ok(c) => c,
                    Err((true, e)) => return ToolExecResult::refused(e),
                    Err((false, e)) => return ToolExecResult::err(e),
                };
                if let Err(e) = reject_direct_symlink(&root, &path, "delete") {
                    return ToolExecResult::refused(e);
                }
                if !canon.is_file() {
                    return ToolExecResult::err(format!(
                        "error: patch delete target '{path}' is not a regular file"
                    ));
                }
                if let Err(e) = register_target(&canon, &path) {
                    return ToolExecResult::err(e);
                }
                resolved.push(ResolvedOp::Delete { path, canon });
            }
            ParsedPatchOp::Move {
                path,
                to_path,
                edits,
            } => {
                let src = match check_existing_mutable(ctx, &root, &path) {
                    Ok(c) => c,
                    Err((true, e)) => return ToolExecResult::refused(e),
                    Err((false, e)) => return ToolExecResult::err(e),
                };
                if let Err(e) = reject_direct_symlink(&root, &path, "move") {
                    return ToolExecResult::refused(e);
                }
                let dst = match check_write_target(ctx, &root, &to_path) {
                    Ok(t) => t,
                    Err((true, e)) => return ToolExecResult::refused(e),
                    Err((false, e)) => return ToolExecResult::err(e),
                };
                if dst.is_dir() {
                    return ToolExecResult::err(format!(
                        "error: patch move destination '{to_path}' is an existing directory"
                    ));
                }
                if !src.is_file() {
                    return ToolExecResult::err(format!(
                        "error: patch move source '{path}' is not a regular file"
                    ));
                }
                if let Err(e) = register_target(&src, &path) {
                    return ToolExecResult::err(e);
                }
                if let Err(e) = register_target(&dst, &to_path) {
                    return ToolExecResult::err(e);
                }
                resolved.push(ResolvedOp::Move {
                    path,
                    to_path,
                    src,
                    dst,
                    edits,
                });
            }
        }
    }

    // Phase 1b: Read all source files in parallel & compute all resulting buffers in memory.
    let read_needed_count = resolved
        .iter()
        .filter(|r| matches!(r, ResolvedOp::Update { .. } | ResolvedOp::Move { .. }))
        .count();

    let contents: Vec<Option<Result<String, String>>> = if read_needed_count >= 2 {
        std::thread::scope(|scope| {
            let handles: Vec<_> = resolved
                .iter()
                .map(|op| match op {
                    ResolvedOp::Update { path, canon, .. } => {
                        let p = path.as_str();
                        let c = canon.as_path();
                        Some(scope.spawn(move || {
                            fs::read_to_string(c).map_err(|e| format!("cannot read '{p}': {e}"))
                        }))
                    }
                    ResolvedOp::Move { path, src, .. } => {
                        let p = path.as_str();
                        let s = src.as_path();
                        Some(scope.spawn(move || {
                            fs::read_to_string(s).map_err(|e| format!("cannot read '{p}': {e}"))
                        }))
                    }
                    _ => None,
                })
                .collect();
            handles
                .into_iter()
                .map(|opt| {
                    opt.map(|h| {
                        h.join()
                            .unwrap_or_else(|_| Err("reader thread panicked".to_string()))
                    })
                })
                .collect()
        })
    } else {
        resolved
            .iter()
            .map(|op| match op {
                ResolvedOp::Update { path, canon, .. } => Some(
                    fs::read_to_string(canon).map_err(|e| format!("cannot read '{path}': {e}")),
                ),
                ResolvedOp::Move { path, src, .. } => {
                    Some(fs::read_to_string(src).map_err(|e| format!("cannot read '{path}': {e}")))
                }
                _ => None,
            })
            .collect()
    };

    let mut commits: Vec<PlannedCommit> = Vec::with_capacity(resolved.len());
    for (op, content_opt) in resolved.into_iter().zip(contents) {
        match op {
            ResolvedOp::Update { path, canon, edits } => {
                let raw = match content_opt {
                    Some(Ok(c)) => c,
                    Some(Err(e)) => {
                        return ToolExecResult::err(format!(
                            "error: patch aborted (0 files modified): {e}"
                        ));
                    }
                    None => continue,
                };
                let updated = match apply_patch_edits(&raw, &edits) {
                    Ok(u) => u,
                    Err(e) => {
                        return ToolExecResult::err(format!(
                            "error: patch aborted (0 files modified) at '{path}': {e}"
                        ));
                    }
                };
                let prior_mode = read_unix_mode(&canon);
                commits.push(PlannedCommit::Write {
                    display: path,
                    target: canon,
                    bytes: updated.into_bytes(),
                    prior_bytes: Some(raw.into_bytes()),
                    prior_mode,
                    verb: "Updated",
                });
            }
            ResolvedOp::Create {
                path,
                target,
                content,
            } => {
                let (prior_bytes, prior_mode) = if target.is_file() {
                    match fs::read(&target) {
                        Ok(b) => (Some(b), read_unix_mode(&target)),
                        Err(e) => {
                            return ToolExecResult::err(format!(
                                "error: patch aborted (0 files modified): cannot snapshot existing '{path}': {e}"
                            ));
                        }
                    }
                } else {
                    (None, None)
                };
                commits.push(PlannedCommit::Write {
                    display: path,
                    target,
                    bytes: content.into_bytes(),
                    prior_bytes,
                    prior_mode,
                    verb: "Created",
                });
            }
            ResolvedOp::Delete { path, canon } => {
                let original_mode = read_unix_mode(&canon);
                let original_bytes = match fs::read(&canon) {
                    Ok(b) => b,
                    Err(e) => {
                        return ToolExecResult::err(format!(
                            "error: patch aborted (0 files modified): cannot read '{path}' for rollback snapshot: {e}"
                        ));
                    }
                };
                commits.push(PlannedCommit::Delete {
                    display: path,
                    target: canon,
                    original_bytes,
                    original_mode,
                });
            }
            ResolvedOp::Move {
                path,
                to_path,
                src,
                dst,
                edits,
            } => {
                let raw = match content_opt {
                    Some(Ok(c)) => c,
                    Some(Err(e)) => {
                        return ToolExecResult::err(format!(
                            "error: patch aborted (0 files modified): {e}"
                        ));
                    }
                    None => continue,
                };
                let src_mode = read_unix_mode(&src);
                let (prior_dst_bytes, prior_dst_mode) = if dst.is_file() {
                    match fs::read(&dst) {
                        Ok(b) => (Some(b), read_unix_mode(&dst)),
                        Err(e) => {
                            return ToolExecResult::err(format!(
                                "error: patch aborted (0 files modified): cannot snapshot existing '{to_path}': {e}"
                            ));
                        }
                    }
                } else {
                    (None, None)
                };
                let src_original_bytes = raw.as_bytes().to_vec();
                let final_text = if edits.is_empty() {
                    raw
                } else {
                    match apply_patch_edits(&raw, &edits) {
                        Ok(u) => u,
                        Err(e) => {
                            return ToolExecResult::err(format!(
                                "error: patch aborted (0 files modified) at '{path}': {e}"
                            ));
                        }
                    }
                };
                commits.push(PlannedCommit::Move {
                    display_from: path,
                    display_to: to_path,
                    src,
                    dst,
                    bytes: final_text.into_bytes(),
                    src_original_bytes,
                    src_mode,
                    prior_dst_bytes,
                    prior_dst_mode,
                });
            }
        }
    }

    // Phase 2: Commit all validated changes, deferring parent-directory fsyncs so each unique
    // parent directory is synced once instead of once per file.
    let mut summary = Vec::with_capacity(commits.len());
    let mut rule_targets: Vec<PathBuf> = Vec::new();
    let mut dirs_to_sync: HashSet<PathBuf> = HashSet::new();
    let mut structure_changed = false;
    let mut applied_undo: Vec<UndoStep> = Vec::with_capacity(commits.len() * 2);

    let fail_with_rollback = |err: String, undo: Vec<UndoStep>| -> ToolExecResult {
        mark_workspace_dirty(&root);
        if undo.is_empty() {
            return ToolExecResult::err(format!("error: {err}"));
        }
        match rollback_applied(undo) {
            Ok(n) => ToolExecResult::err(format!(
                "error: {err} (rolled back {n} prior file change(s) cleanly)"
            )),
            Err(rb_err) => ToolExecResult::err(format!(
                "error: {err} (rollback partially failed: {rb_err})"
            )),
        }
    };

    for commit in commits {
        match commit {
            PlannedCommit::Write {
                display,
                target,
                bytes,
                prior_bytes,
                prior_mode,
                verb,
            } => {
                if let Some(parent) = target.parent() {
                    if let Err(e) = fs::create_dir_all(parent) {
                        return fail_with_rollback(
                            format!("cannot create parent dir for '{display}': {e}"),
                            applied_undo,
                        );
                    }
                    dirs_to_sync.insert(parent.to_path_buf());
                }
                if let Err(e) = write_atomic_with_mode(&target, &bytes, prior_mode, false) {
                    return fail_with_rollback(e, applied_undo);
                }
                applied_undo.push(match prior_bytes {
                    Some(prev) => UndoStep::RestoreFile {
                        path: target.clone(),
                        bytes: prev,
                        mode: prior_mode,
                    },
                    None => UndoStep::RemoveFile {
                        path: target.clone(),
                    },
                });
                if verb == "Created" && crate::skills::is_under_root(&target, &root) {
                    structure_changed = true;
                }
                notify_file_mutated(&root, &target);
                rule_targets.push(target);
                summary.push(format!("{verb} {display}"));
            }
            PlannedCommit::Delete {
                display,
                target,
                original_bytes,
                original_mode,
            } => {
                if let Some(parent) = target.parent() {
                    dirs_to_sync.insert(parent.to_path_buf());
                }
                if let Err(e) = fs::remove_file(&target) {
                    return fail_with_rollback(
                        format!("cannot delete '{display}': {e}"),
                        applied_undo,
                    );
                }
                if crate::skills::is_under_root(&target, &root) {
                    structure_changed = true;
                }
                applied_undo.push(UndoStep::RestoreFile {
                    path: target,
                    bytes: original_bytes,
                    mode: original_mode,
                });
                summary.push(format!("Deleted {display}"));
            }
            PlannedCommit::Move {
                display_from,
                display_to,
                src,
                dst,
                bytes,
                src_original_bytes,
                src_mode,
                prior_dst_bytes,
                prior_dst_mode,
            } => {
                if let Some(parent) = dst.parent() {
                    if let Err(e) = fs::create_dir_all(parent) {
                        return fail_with_rollback(
                            format!("cannot create parent dir for '{display_to}': {e}"),
                            applied_undo,
                        );
                    }
                    dirs_to_sync.insert(parent.to_path_buf());
                }
                if let Some(parent) = src.parent() {
                    dirs_to_sync.insert(parent.to_path_buf());
                }
                if let Err(e) = write_atomic_with_mode(&dst, &bytes, src_mode, false) {
                    return fail_with_rollback(e, applied_undo);
                }
                applied_undo.push(match prior_dst_bytes {
                    Some(prev) => UndoStep::RestoreFile {
                        path: dst.clone(),
                        bytes: prev,
                        mode: prior_dst_mode,
                    },
                    None => UndoStep::RemoveFile { path: dst.clone() },
                });
                if let Err(e) = fs::remove_file(&src) {
                    return fail_with_rollback(
                        format!("wrote '{display_to}' but failed to remove '{display_from}': {e}"),
                        applied_undo,
                    );
                }
                if crate::skills::is_under_root(&src, &root)
                    || crate::skills::is_under_root(&dst, &root)
                {
                    structure_changed = true;
                }
                applied_undo.push(UndoStep::RestoreFile {
                    path: src,
                    bytes: src_original_bytes,
                    mode: src_mode,
                });
                rule_targets.push(dst);
                summary.push(format!("Moved {display_from} -> {display_to}"));
            }
        }
    }

    for dir in dirs_to_sync {
        if let Err(e) = selt_shared::fsync::sync_directory(&dir) {
            return fail_with_rollback(
                format!("failed to fsync directory '{}': {e}", dir.display()),
                applied_undo,
            );
        }
    }

    if structure_changed {
        mark_workspace_dirty(&root);
    }

    let mut msg = format!(
        "Applied patch ({} operations):\n{}",
        summary.len(),
        summary.join("\n")
    );
    if !rule_targets.is_empty() {
        let refs: Vec<&Path> = rule_targets.iter().map(PathBuf::as_path).collect();
        attach_rule_bodies_for_files(ctx, &root, &refs, &mut msg);
    }
    let mut res = ToolExecResult::ok(msg);
    if let Some(first) = rule_targets.first() {
        res.touched_path = Some(first.display().to_string());
    }
    res
}

#[cfg(test)]
mod tests {
    use super::*;
    use selt_shared::permissions::AgentPermissionMode;
    use std::collections::BTreeSet;
    use std::sync::Arc;
    use std::sync::atomic::AtomicBool;

    fn test_ctx(cwd: PathBuf) -> ToolContext {
        ToolContext {
            cwd,
            allow_paths: BTreeSet::new(),
            protected_paths: BTreeSet::new(),
            skills: Vec::new(),
            permission_mode: AgentPermissionMode::Always,
            permission_rules: Default::default(),
            cancel: Arc::new(AtomicBool::new(false)),
            approve_bash: None,
            subagent_claims_ctx: None,
            sessions_root: None,
            current_session_id: None,
            provider: None,
            worldline_candidate: false,
            project_key: None,
            memory_root: None,
        }
    }

    #[test]
    fn patch_is_all_or_nothing_atomic_on_validation_failure() {
        let dir = std::env::temp_dir().join(format!("selt-patch-atom-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(dir.join("src")).unwrap();
        fs::write(dir.join("src/a.rs"), "pub fn alpha() -> i32 { 1 }\n").unwrap();
        fs::write(dir.join("src/b.rs"), "pub fn beta() -> i32 { 2 }\n").unwrap();

        let ctx = test_ctx(dir.clone());
        // First op is valid, second op fails -> NEITHER file may be modified.
        let fail = run_patch(
            &ctx,
            &json!({
                "operations": [
                    {
                        "op": "update",
                        "path": "src/a.rs",
                        "edits": [{ "old_text": "1", "new_text": "10" }]
                    },
                    {
                        "op": "update",
                        "path": "src/b.rs",
                        "edits": [{ "old_text": "DOES_NOT_EXIST", "new_text": "20" }]
                    }
                ]
            }),
        );
        assert!(fail.is_error, "expected atomic failure");
        assert!(fail.content.contains("0 files modified"));
        assert_eq!(
            fs::read_to_string(dir.join("src/a.rs")).unwrap(),
            "pub fn alpha() -> i32 { 1 }\n"
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn patch_supports_unified_diff_and_multi_op_create_move_delete() {
        let dir = std::env::temp_dir().join(format!("selt-patch-diff-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(dir.join("src")).unwrap();
        fs::write(dir.join("src/a.rs"), "fn a() {\n    let x = 1;\n}\n").unwrap();
        fs::write(dir.join("src/old.rs"), "fn legacy() {}\n").unwrap();

        let ctx = test_ctx(dir.clone());
        let diff = "\
--- a/src/a.rs
+++ b/src/a.rs
@@ -1,3 +1,3 @@
 fn a() {
-    let x = 1;
+    let x = 42;
 }
--- /dev/null
+++ b/src/new.rs
@@ -0,0 +1,2 @@
+pub fn created() -> bool {
+    true
+}
--- a/src/old.rs
+++ /dev/null
@@ -1 +0,0 @@
-fn legacy() {}
";
        let ok = run_patch(&ctx, &json!({ "unified_diff": diff }));
        assert!(!ok.is_error, "{}", ok.content);
        assert_eq!(
            fs::read_to_string(dir.join("src/a.rs")).unwrap(),
            "fn a() {\n    let x = 42;\n}\n"
        );
        assert!(
            fs::read_to_string(dir.join("src/new.rs"))
                .unwrap()
                .contains("pub fn created()")
        );
        assert!(!dir.join("src/old.rs").exists());

        // Move with inline edit.
        let moved = run_patch(
            &ctx,
            &json!({
                "operations": [{
                    "op": "move",
                    "path": "src/new.rs",
                    "to_path": "src/renamed.rs",
                    "edits": [{ "old_text": "created", "new_text": "moved_fn" }]
                }]
            }),
        );
        assert!(!moved.is_error, "{}", moved.content);
        assert!(!dir.join("src/new.rs").exists());
        assert!(
            fs::read_to_string(dir.join("src/renamed.rs"))
                .unwrap()
                .contains("moved_fn")
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn patch_rolls_back_prior_writes_preserves_mode_and_blocks_symlink_delete() {
        use std::os::unix::fs::{PermissionsExt as _, symlink};

        let dir = std::env::temp_dir().join(format!("selt-patch-rb-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(dir.join("src/ro_dir")).unwrap();
        fs::write(dir.join("src/a.rs"), "pub fn a() -> i32 { 1 }\n").unwrap();
        fs::write(dir.join("src/run.sh"), "#!/bin/sh\necho hi\n").unwrap();
        fs::set_permissions(dir.join("src/run.sh"), fs::Permissions::from_mode(0o755)).unwrap();
        symlink(dir.join("src/a.rs"), dir.join("src/link_to_a.rs")).unwrap();

        let ctx = test_ctx(dir.clone());

        // 1. Refuses deleting an in-repo symlink so the symlink target (`src/a.rs`) is untouched.
        let sym_del = run_patch(
            &ctx,
            &json!({
                "operations": [{ "op": "delete", "path": "src/link_to_a.rs" }]
            }),
        );
        assert!(sym_del.is_error && sym_del.content.contains("symlink"));
        assert!(dir.join("src/a.rs").is_file());

        // 2. Rejects creating over an existing directory in Phase 1 (0 files modified).
        let dir_create = run_patch(
            &ctx,
            &json!({
                "operations": [
                    { "op": "update", "path": "src/a.rs", "edits": [{ "old_text": "1", "new_text": "2" }] },
                    { "op": "create", "path": "src/ro_dir", "content": "nope" }
                ]
            }),
        );
        assert!(dir_create.is_error && dir_create.content.contains("existing directory"));
        assert_eq!(
            fs::read_to_string(dir.join("src/a.rs")).unwrap(),
            "pub fn a() -> i32 { 1 }\n"
        );

        // 3. Move preserves executable bit (`0o755`).
        let moved = run_patch(
            &ctx,
            &json!({
                "operations": [{ "op": "move", "path": "src/run.sh", "to_path": "src/run2.sh" }]
            }),
        );
        assert!(!moved.is_error, "{}", moved.content);
        let moved_mode = fs::metadata(dir.join("src/run2.sh"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(moved_mode, 0o755);

        // 4. Phase-2 I/O failure inside read-only directory rolls back prior update + delete
        //    AND restores the deleted script's `0o755` executable mode.
        fs::set_permissions(dir.join("src/ro_dir"), fs::Permissions::from_mode(0o555)).unwrap();
        let fail = run_patch(
            &ctx,
            &json!({
                "operations": [
                    {
                        "op": "update",
                        "path": "src/a.rs",
                        "edits": [{ "old_text": "1", "new_text": "999" }]
                    },
                    {
                        "op": "delete",
                        "path": "src/run2.sh"
                    },
                    {
                        "op": "create",
                        "path": "src/ro_dir/blocked.txt",
                        "content": "permission denied in phase 2"
                    }
                ]
            }),
        );
        fs::set_permissions(dir.join("src/ro_dir"), fs::Permissions::from_mode(0o755)).unwrap();
        assert!(fail.is_error, "expected Phase-2 commit failure");
        assert!(
            fail.content
                .contains("rolled back 2 prior file change(s) cleanly"),
            "{}",
            fail.content
        );
        assert_eq!(
            fs::read_to_string(dir.join("src/a.rs")).unwrap(),
            "pub fn a() -> i32 { 1 }\n"
        );
        assert_eq!(
            fs::read_to_string(dir.join("src/run2.sh")).unwrap(),
            "#!/bin/sh\necho hi\n"
        );
        let restored_mode = fs::metadata(dir.join("src/run2.sh"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(restored_mode, 0o755);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn patch_op_aliases_flat_edits_and_old_string_keys() {
        let dir = std::env::temp_dir().join(format!("selt-patch-alias-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(dir.join("src")).unwrap();
        fs::write(dir.join("src/a.rs"), "pub fn a() -> i32 { 1 }\n").unwrap();
        fs::write(dir.join("src/b.rs"), "pub fn b() -> i32 { 2 }\n").unwrap();
        fs::write(dir.join("src/d.rs"), "pub fn d() {}\n").unwrap();

        let ctx = test_ctx(dir.clone());
        let def = patch_tool_definition();
        for input in [
            json!({ "operations": [{ "op": "edit", "path": "src/a.rs", "old_text": "1", "new_text": "10" }] }),
            json!({ "operations": [{ "op": "modify", "path": "src/b.rs", "edits": [{ "old_string": "2", "new_string": "20" }] }] }),
            json!({ "operations": [{ "op": "add", "path": "src/c.rs", "content": "pub fn c() {}\n" }] }),
            json!({ "operations": [{ "op": "rename", "path": "src/b.rs", "to_path": "src/b2.rs", "old_string": "pub fn b", "new_string": "pub fn bb" }] }),
            json!({ "operations": [{ "op": "remove", "path": "src/d.rs" }] }),
        ] {
            assert_eq!(
                crate::tool_dispatch::validate_builtin_input(PATCH_TOOL_NAME, &input, &def.schema),
                None,
                "{input}"
            );
        }

        // Flat old_text/new_text directly on an `edit` (update alias) operation.
        let flat = run_patch(
            &ctx,
            &json!({
                "operations": [{ "op": "EDIT", "path": "src/a.rs", "old_text": "{ 1 }", "new_text": "{ 10 }" }]
            }),
        );
        assert!(!flat.is_error, "{}", flat.content);
        assert_eq!(
            fs::read_to_string(dir.join("src/a.rs")).unwrap(),
            "pub fn a() -> i32 { 10 }\n"
        );

        // `old_string`/`new_string` spellings inside nested edits.
        let nested = run_patch(
            &ctx,
            &json!({
                "operations": [{ "op": "modify", "path": "src/b.rs", "edits": [{ "old_string": "2", "new_string": "20" }] }]
            }),
        );
        assert!(!nested.is_error, "{}", nested.content);
        assert_eq!(
            fs::read_to_string(dir.join("src/b.rs")).unwrap(),
            "pub fn b() -> i32 { 20 }\n"
        );

        // `add` creates and `rename` moves with a flat edit applied.
        let created = run_patch(
            &ctx,
            &json!({ "operations": [{ "op": "add", "path": "src/c.rs", "content": "pub fn c() {}\n" }] }),
        );
        assert!(!created.is_error, "{}", created.content);
        let renamed = run_patch(
            &ctx,
            &json!({
                "operations": [{ "op": "rename", "path": "src/b.rs", "to_path": "src/b2.rs", "old_text": "pub fn b", "new_text": "pub fn bb" }]
            }),
        );
        assert!(!renamed.is_error, "{}", renamed.content);
        assert_eq!(
            fs::read_to_string(dir.join("src/b2.rs")).unwrap(),
            "pub fn bb() -> i32 { 20 }\n"
        );

        // `remove` deletes.
        let removed = run_patch(
            &ctx,
            &json!({ "operations": [{ "op": "remove", "path": "src/d.rs" }] }),
        );
        assert!(!removed.is_error, "{}", removed.content);
        assert!(!dir.join("src/d.rs").exists());

        // Mixing flat fields with `edits`, or conflicting old spellings, is rejected.
        let mixed = run_patch(
            &ctx,
            &json!({
                "operations": [{
                    "op": "update", "path": "src/a.rs",
                    "old_text": "10", "new_text": "11",
                    "edits": [{ "old_text": "10", "new_text": "11" }]
                }]
            }),
        );
        assert!(
            mixed.is_error && mixed.content.contains("not both"),
            "{}",
            mixed.content
        );
        // Op-level `replace_all` mixed with `edits` also fails closed.
        let mixed_replace_all = run_patch(
            &ctx,
            &json!({
                "operations": [{
                    "op": "update", "path": "src/a.rs",
                    "replace_all": true,
                    "edits": [{ "old_text": "10", "new_text": "11" }]
                }]
            }),
        );
        assert!(
            mixed_replace_all.is_error && mixed_replace_all.content.contains("not both"),
            "{}",
            mixed_replace_all.content
        );
        let conflicting = run_patch(
            &ctx,
            &json!({
                "operations": [{
                    "op": "update", "path": "src/a.rs",
                    "edits": [{ "old_text": "10", "old_string": "999", "new_text": "11" }]
                }]
            }),
        );
        assert!(
            conflicting.is_error && conflicting.content.contains("conflicting"),
            "{}",
            conflicting.content
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn patch_merges_multiple_updates_to_same_file_but_rejects_conflicts() {
        let dir = std::env::temp_dir().join(format!("selt-patch-merge-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(dir.join("src")).unwrap();
        fs::write(dir.join("src/a.rs"), "alpha beta gamma\n").unwrap();

        let ctx = test_ctx(dir.clone());
        let merged = run_patch(
            &ctx,
            &json!({
                "operations": [
                    { "op": "update", "path": "src/a.rs", "edits": [{ "old_text": "alpha", "new_text": "ALPHA" }] },
                    { "op": "edit", "path": "src/a.rs", "old_text": "gamma", "new_text": "GAMMA" }
                ]
            }),
        );
        assert!(!merged.is_error, "{}", merged.content);
        assert_eq!(
            fs::read_to_string(dir.join("src/a.rs")).unwrap(),
            "ALPHA beta GAMMA\n"
        );

        // Update + delete on the same path still conflicts atomically (0 files modified).
        let conflict = run_patch(
            &ctx,
            &json!({
                "operations": [
                    { "op": "create", "path": "src/new.txt", "content": "nope\n" },
                    { "op": "update", "path": "src/a.rs", "edits": [{ "old_text": "beta", "new_text": "BETA" }] },
                    { "op": "delete", "path": "src/a.rs" }
                ]
            }),
        );
        assert!(
            conflict.is_error && conflict.content.contains("duplicate/conflicting"),
            "{}",
            conflict.content
        );
        assert!(!dir.join("src/new.txt").exists());
        assert_eq!(
            fs::read_to_string(dir.join("src/a.rs")).unwrap(),
            "ALPHA beta GAMMA\n"
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn patch_unified_diff_line_hint_disambiguates_repeated_blocks() {
        let dir = std::env::temp_dir().join(format!("selt-patch-hint-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(dir.join("src")).unwrap();
        let repeated = "fn repeated() {\n    let x = 1;\n}\nfn filler() {\n    let y = 2;\n}\nfn repeated() {\n    let x = 1;\n}\n";
        fs::write(dir.join("src/a.rs"), repeated).unwrap();

        let ctx = test_ctx(dir.clone());
        let diff = concat!(
            "--- a/src/a.rs\n+++ b/src/a.rs\n@@ -7,3 +7,3 @@\n fn repeated() {\n-    let x = 1;\n+    let x = 42;\n }\n"
        );
        let ok = run_patch(&ctx, &json!({ "unified_diff": diff }));
        assert!(!ok.is_error, "{}", ok.content);
        assert_eq!(
            fs::read_to_string(dir.join("src/a.rs")).unwrap(),
            "fn repeated() {\n    let x = 1;\n}\nfn filler() {\n    let y = 2;\n}\nfn repeated() {\n    let x = 42;\n}\n"
        );

        // A far-away hint fails safely with the ambiguity error and modifies nothing.
        fs::write(dir.join("src/a.rs"), repeated).unwrap();
        let far = concat!(
            "--- a/src/a.rs\n+++ b/src/a.rs\n@@ -100,3 +100,3 @@\n fn repeated() {\n-    let x = 1;\n+    let x = 42;\n }\n"
        );
        let bad = run_patch(&ctx, &json!({ "unified_diff": far }));
        assert!(
            bad.is_error && bad.content.contains("matched 2 times"),
            "{}",
            bad.content
        );
        assert_eq!(fs::read_to_string(dir.join("src/a.rs")).unwrap(), repeated);

        // A tied hint (equidistant from both occurrences) also fails safely.
        let tied = concat!(
            "--- a/src/a.rs\n+++ b/src/a.rs\n@@ -4,3 +4,3 @@\n fn repeated() {\n-    let x = 1;\n+    let x = 42;\n }\n"
        );
        let bad_tied = run_patch(&ctx, &json!({ "unified_diff": tied }));
        assert!(
            bad_tied.is_error && bad_tied.content.contains("matched 2 times"),
            "{}",
            bad_tied.content
        );
        assert_eq!(fs::read_to_string(dir.join("src/a.rs")).unwrap(), repeated);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn patch_unified_diff_hint_accounts_for_cumulative_line_delta() {
        let dir = std::env::temp_dir().join(format!("selt-patch-hint2-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(dir.join("src")).unwrap();
        fs::write(
            dir.join("src/a.rs"),
            "fn top() {}\nfn repeated() {\n    let x = 1;\n}\nfn repeated() {\n    let x = 1;\n}\n",
        )
        .unwrap();

        let ctx = test_ctx(dir.clone());
        // Hunk 1 inserts a line before both repeated blocks (+1 delta); hunk 2's
        // original `-5` hint must adjust to line 6 to pick the second block.
        let diff = concat!(
            "--- a/src/a.rs\n+++ b/src/a.rs\n",
            "@@ -1,2 +1,3 @@\n fn top() {}\n+// inserted\n fn repeated() {\n",
            "@@ -5,3 +5,3 @@\n fn repeated() {\n-    let x = 1;\n+    let x = 42;\n }\n"
        );
        let ok = run_patch(&ctx, &json!({ "unified_diff": diff }));
        assert!(!ok.is_error, "{}", ok.content);
        assert_eq!(
            fs::read_to_string(dir.join("src/a.rs")).unwrap(),
            "fn top() {}\n// inserted\nfn repeated() {\n    let x = 1;\n}\nfn repeated() {\n    let x = 42;\n}\n"
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn patch_hinted_pure_deletion_uses_exact_newline_delta() {
        // Deleting the text `DELETE_ME` (no `\n` in old or new) leaves its
        // trailing newline behind, so the line shift is 0, not -1. With a
        // -1 shift the second hint would land equidistant between the two
        // `x` lines (3 and 5) and fail as ambiguous.
        let edits = [
            PatchEdit {
                old: "DELETE_ME".to_string(),
                new: String::new(),
                replace_all: false,
                old_start: Some(1),
            },
            PatchEdit {
                old: "x".to_string(),
                new: "y".to_string(),
                replace_all: false,
                old_start: Some(5),
            },
        ];
        let out = apply_patch_edits("DELETE_ME\na\nx\nb\nx\n", &edits).unwrap();
        assert_eq!(out, "\na\nx\nb\ny\n");
    }

    #[test]
    fn patch_hinted_out_of_order_hunks_only_shift_below() {
        // Hunk 1 at line 50 inserts lines; hunk 2 at line 5 must not be
        // shifted by it (a scalar cumulative delta would move its hint to
        // line 8, closest to the wrong `REP` at line 9).
        let mut lines: Vec<String> = (1..=55).map(|i| format!("filler{i}")).collect();
        lines[4] = "REP".to_string();
        lines[8] = "REP".to_string();
        lines[49] = "unique50".to_string();
        let buf = format!("{}\n", lines.join("\n"));
        let edits = [
            PatchEdit {
                old: "unique50".to_string(),
                new: "unique50\nins1\nins2\nins3".to_string(),
                replace_all: false,
                old_start: Some(50),
            },
            PatchEdit {
                old: "REP".to_string(),
                new: "CHANGED".to_string(),
                replace_all: false,
                old_start: Some(5),
            },
        ];
        let out = apply_patch_edits(&buf, &edits).unwrap();
        let out_lines: Vec<&str> = out.lines().collect();
        assert_eq!(out_lines[4], "CHANGED");
        assert_eq!(out_lines[8], "REP");
        assert!(out.contains("ins1\nins2\nins3"));
    }

    #[test]
    fn patch_hinted_prefers_full_line_boundaries() {
        // `foo` on its own line wins over the two mid-line occurrences in
        // `foo + foo`, which would otherwise make the hunk ambiguous.
        let edits = [PatchEdit {
            old: "foo".to_string(),
            new: "bar".to_string(),
            replace_all: false,
            old_start: Some(1),
        }];
        let out = apply_patch_edits("foo\nfoo + foo\n", &edits).unwrap();
        assert_eq!(out, "bar\nfoo + foo\n");
    }

    #[test]
    fn patch_hinted_zero_match_falls_back_to_fuzzy_span() {
        // The exact multi-line text is absent (indentation differs), so the
        // shared fuzzy matcher from `fs_edit` supplies the span.
        let edits = [PatchEdit {
            old: "fn a() {\n    let x = 1;\n}".to_string(),
            new: "fn a() {\n    let x = 42;\n}".to_string(),
            replace_all: false,
            old_start: Some(1),
        }];
        let out = apply_patch_edits("    fn a() {\n        let x = 1;\n    }\n", &edits).unwrap();
        assert_eq!(out, "    fn a() {\n        let x = 42;\n    }\n");
    }

    #[test]
    fn record_applied_shift_keeps_out_of_order_orig_coordinates_exact() {
        // Out-of-order hunks: insert at orig 10 (+3), then insert at orig 5
        // (+5), then a match at orig 7, then a hunk at orig 1 (-2). Orig 7
        // sits at current line 12 (7 + 5 from orig 5; orig 10 is below it).
        // Filtering `orig < 12` would wrongly also subtract the +3 at orig
        // 10, inverting orig 7 to 4; the helper must keep it exact and the
        // list sorted by orig.
        let mut applied_shifts: Vec<(i64, i64)> = Vec::new();
        record_applied_shift(&mut applied_shifts, 10, 3);
        record_applied_shift(&mut applied_shifts, 5, 5);
        record_applied_shift(&mut applied_shifts, 12, 1);
        record_applied_shift(&mut applied_shifts, 1, -2);
        assert_eq!(
            applied_shifts.as_slice(),
            &[(1, -2), (5, 5), (7, 1), (10, 3)]
        );
    }
}
