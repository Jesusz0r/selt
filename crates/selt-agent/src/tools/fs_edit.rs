//! Atomic file editing and writing (`v0.1.80:main/file-ops.ts`), with CRLF preservation,
//! whitespace-tolerant fuzzy matching, near-miss diagnostics, atomic batch edits,
//! subagent claim isolation, and host-protected (`mine`) path enforcement.

use std::fs;
use std::path::Path;

use selt_shared::durable_write::durable_atomic_write;
use serde_json::Value;

use crate::permissions::is_sensitive_path;
use crate::subagents::claims::subagent_mutation_block;
use crate::tools::fs_tools::{attach_rule_bodies, confine_existing_path, confine_write_path};
use crate::tools::{ToolContext, ToolExecResult};

fn write_atomic_preserving_mode(path: &Path, bytes: &[u8]) -> Result<(), String> {
    #[cfg(unix)]
    let existing_mode = {
        use std::os::unix::fs::PermissionsExt as _;
        fs::metadata(path)
            .ok()
            .map(|m| m.permissions().mode() & 0o7777)
    };

    durable_atomic_write(path, bytes)
        .map_err(|e| format!("failed to write '{}': {e}", path.display()))?;

    #[cfg(unix)]
    if let Some(mode) = existing_mode {
        use std::os::unix::fs::PermissionsExt as _;
        let _ = fs::set_permissions(path, fs::Permissions::from_mode(mode));
    }
    Ok(())
}

fn check_mutation_guards(ctx: &ToolContext, target: &Path) -> Result<(), String> {
    if ctx.protected_paths.contains(target) {
        return Err(format!(
            "error: refusing mutation of host-protected file '{}'",
            target.display()
        ));
    }
    if let Some((ref dir, ref tid, ref self_id)) = ctx.subagent_claims_ctx
        && let Some(err) = subagent_mutation_block(dir, tid, self_id.as_deref(), &ctx.cwd, target)
    {
        return Err(err);
    }
    Ok(())
}

/// Normalize CRLF to LF for matching, returning whether the original used CRLF.
fn normalize_crlf(raw: &str) -> (String, bool) {
    if raw.contains("\r\n") {
        (raw.replace("\r\n", "\n"), true)
    } else {
        (raw.to_string(), false)
    }
}

fn restore_crlf(lf_text: &str, was_crlf: bool) -> String {
    if was_crlf {
        lf_text.replace('\n', "\r\n")
    } else {
        lf_text.to_string()
    }
}

/// Locate a single whitespace/indent-tolerant span matching `old` line-by-line (trimmed).
/// Returns `(start_byte, end_byte)` in `content` only when the fuzzy match is unique.
fn find_fuzzy_edit_span(content: &str, old: &str) -> Option<(usize, usize)> {
    let old_lines: Vec<&str> = old.split('\n').map(str::trim).collect();
    if old_lines.is_empty() || old_lines.iter().all(|l| l.is_empty()) {
        return None;
    }
    let mut line_spans: Vec<(usize, usize, &str)> = Vec::new();
    let mut offset = 0usize;
    for raw_line in content.split('\n') {
        let end = offset + raw_line.len();
        line_spans.push((offset, end, raw_line.trim()));
        offset = end + 1;
    }
    if old_lines.len() > line_spans.len() {
        return None;
    }
    let mut matches = Vec::new();
    for start_idx in 0..=(line_spans.len() - old_lines.len()) {
        let all_match = old_lines
            .iter()
            .enumerate()
            .all(|(k, want)| line_spans[start_idx + k].2 == *want);
        if all_match {
            let b_start = line_spans[start_idx].0;
            let b_end = line_spans[start_idx + old_lines.len() - 1].1;
            matches.push((b_start, b_end));
            if matches.len() > 1 {
                return None;
            }
        }
    }
    matches.into_iter().next()
}

/// Build a concise near-miss hint showing the closest matching line in `content`.
fn edit_miss_diagnostic(content: &str, old: &str) -> String {
    let needle = old
        .lines()
        .map(str::trim)
        .find(|l| l.len() >= 4)
        .unwrap_or_else(|| old.trim());
    if needle.is_empty() {
        return "old_text not found in file".to_string();
    }
    let needle_lower = needle.to_ascii_lowercase();
    let mut best: Option<(usize, usize, &str)> = None;
    for (idx, line) in content.lines().enumerate() {
        let trimmed = line.trim();
        let lower = trimmed.to_ascii_lowercase();
        let score = if lower.contains(&needle_lower) || needle_lower.contains(&lower) {
            trimmed.len().min(needle.len()) * 2
        } else {
            needle_lower
                .split_whitespace()
                .filter(|w| w.len() >= 3 && lower.contains(*w))
                .count()
        };
        if score > 0 && best.is_none_or(|(bs, _, _)| score > bs) {
            best = Some((score, idx + 1, trimmed));
        }
    }
    match best {
        Some((_, line_no, preview)) => {
            let short: String = preview.chars().take(120).collect();
            format!(
                "old_text not found in file (nearest line {line_no}: `{short}`; re-read with read_file and copy verbatim)"
            )
        }
        None => "old_text not found in file (re-read with read_file and copy verbatim)".to_string(),
    }
}

struct EditSpec<'a> {
    old: &'a str,
    replace_all: bool,
}

fn find_edit_spans(content: &str, spec: &EditSpec<'_>) -> Result<Vec<(usize, usize)>, String> {
    if spec.old.is_empty() {
        return Err("old_text cannot be empty".to_string());
    }
    let exact: Vec<(usize, usize)> = content
        .match_indices(spec.old)
        .map(|(s, m)| (s, s + m.len()))
        .collect();
    if exact.len() == 1 || (exact.len() > 1 && spec.replace_all) {
        return Ok(exact);
    }
    if exact.len() > 1 {
        return Err(format!(
            "old_text matched {} times; provide more context or set replace_all=true",
            exact.len()
        ));
    }
    if !spec.replace_all
        && let Some(span) = find_fuzzy_edit_span(content, spec.old)
    {
        return Ok(vec![span]);
    }
    Err(edit_miss_diagnostic(content, spec.old))
}

/// Apply one or more edits atomically against the original content, rejecting overlapping spans.
pub fn apply_atomic_edits(
    raw_content: &str,
    specs: &[(&str, &str, bool)],
) -> Result<String, String> {
    if specs.is_empty() {
        return Err("edits array cannot be empty".to_string());
    }
    let (lf_content, was_crlf) = normalize_crlf(raw_content);
    let mut replacements: Vec<(usize, usize, String, usize)> = Vec::new();
    for (idx, &(old_raw, new_raw, replace_all)) in specs.iter().enumerate() {
        let (old_lf, _) = normalize_crlf(old_raw);
        let (new_lf, _) = normalize_crlf(new_raw);
        let spans = find_edit_spans(
            &lf_content,
            &EditSpec {
                old: &old_lf,
                replace_all,
            },
        )
        .map_err(|e| {
            if specs.len() > 1 {
                format!("edit[{idx}]: {e}")
            } else {
                e
            }
        })?;
        for (s, e) in spans {
            replacements.push((s, e, new_lf.clone(), idx));
        }
    }
    replacements.sort_by_key(|(s, e, _, _)| (*s, *e));
    for pair in replacements.windows(2) {
        if pair[0].1 > pair[1].0 {
            return Err(format!(
                "overlapping edits between edit[{}] and edit[{}]",
                pair[0].3, pair[1].3
            ));
        }
    }
    let mut updated = lf_content;
    for (start, end, replacement, _) in replacements.into_iter().rev() {
        updated.replace_range(start..end, &replacement);
    }
    Ok(restore_crlf(&updated, was_crlf))
}

pub fn run_edit(ctx: &ToolContext, input: &Value) -> ToolExecResult {
    let path = input.get("path").and_then(Value::as_str).unwrap_or("");
    let default_replace_all = input
        .get("replace_all")
        .and_then(Value::as_bool)
        .unwrap_or(false);

    let (root, canon) = match confine_existing_path(ctx, path, false) {
        Ok(pair) => pair,
        Err(e) => return ToolExecResult::err(e),
    };
    if let Ok(rel) = canon.strip_prefix(&root)
        && is_sensitive_path(&rel.to_string_lossy())
    {
        return ToolExecResult::refused(format!(
            "error: refusing edit to sensitive path '{}'",
            rel.display()
        ));
    }
    if let Err(e) = check_mutation_guards(ctx, &canon) {
        return ToolExecResult::refused(e);
    }

    let content = match fs::read_to_string(&canon) {
        Ok(c) => c,
        Err(e) => return ToolExecResult::err(format!("error: cannot read '{path}': {e}")),
    };

    let updated = if let Some(edits) = input.get("edits").and_then(Value::as_array) {
        let specs: Vec<(&str, &str, bool)> = edits
            .iter()
            .map(|entry| {
                let old = entry.get("old_text").and_then(Value::as_str).unwrap_or("");
                let new = entry.get("new_text").and_then(Value::as_str).unwrap_or("");
                let ra = entry
                    .get("replace_all")
                    .and_then(Value::as_bool)
                    .unwrap_or(default_replace_all);
                (old, new, ra)
            })
            .collect();
        match apply_atomic_edits(&content, &specs) {
            Ok(u) => u,
            Err(e) => return ToolExecResult::err(format!("error: {e}")),
        }
    } else {
        let old = input.get("old_text").and_then(Value::as_str).unwrap_or("");
        let new = input.get("new_text").and_then(Value::as_str).unwrap_or("");
        match apply_atomic_edits(&content, &[(old, new, default_replace_all)]) {
            Ok(u) => u,
            Err(e) => return ToolExecResult::err(format!("error: {e}")),
        }
    };

    if let Err(e) = write_atomic_preserving_mode(&canon, updated.as_bytes()) {
        return ToolExecResult::err(format!("error: {e}"));
    }
    let mut msg = format!("Updated {path}");
    attach_rule_bodies(ctx, &root, &canon, &mut msg);
    let mut res = ToolExecResult::ok(msg);
    res.touched_path = Some(canon.display().to_string());
    res
}

pub fn run_write_file(ctx: &ToolContext, input: &Value) -> ToolExecResult {
    let path = input.get("path").and_then(Value::as_str).unwrap_or("");
    let content = input.get("content").and_then(Value::as_str).unwrap_or("");

    let (root, target) = match confine_write_path(ctx, path) {
        Ok(pair) => pair,
        Err(e) => return ToolExecResult::refused(e),
    };
    if let Err(e) = check_mutation_guards(ctx, &target) {
        return ToolExecResult::refused(e);
    }
    if let Some(parent) = target.parent()
        && let Err(e) = fs::create_dir_all(parent)
    {
        return ToolExecResult::err(format!("error: cannot create parent dir: {e}"));
    }
    if let Err(e) = write_atomic_preserving_mode(&target, content.as_bytes()) {
        return ToolExecResult::err(format!("error: {e}"));
    }
    let mut msg = format!("Wrote {} ({} bytes)", path, content.len());
    if let Ok(canon) = fs::canonicalize(&target) {
        attach_rule_bodies(ctx, &root, &canon, &mut msg);
    }
    let mut res = ToolExecResult::ok(msg);
    res.touched_path = Some(target.display().to_string());
    res
}
