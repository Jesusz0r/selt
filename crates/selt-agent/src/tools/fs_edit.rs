//! Atomic file editing and writing (`v0.1.80:main/file-ops.ts`), with:
//! - SIMD-accelerated exact substring search (`memchr::memmem::find_iter`)
//! - Anchored 64-bit FxHash rarest-line fuzzy span matching ($O(N)$ vs $O(N \cdot M)$)
//! - Myers' bit-parallel Levenshtein distance ($O(|T|)$ bitwise DP) for near-miss diagnostics
//! - Single-pass linear-time $O(N)$ batch edit assembly
//! - CRLF preservation, subagent claim isolation, host-protected (`mine`) path enforcement,
//!   and instant incremental `fs_index` updates.

use std::borrow::Cow;
use std::fs;
use std::path::{Path, PathBuf};

use memchr::memmem;
use selt_shared::durable_write::durable_atomic_write_with_mode;
use serde_json::Value;

use crate::subagents::claims::{project_claims_mutation_block, subagent_mutation_block};
use crate::tools::fs_index::{fx_hash_bytes, notify_file_mutated};
use crate::tools::fs_tools::{
    attach_rule_bodies, check_mutable_path_policy, confine_write_path, resolve_read_path_with_root,
};
use crate::tools::{ToolContext, ToolExecResult};

pub(super) fn read_unix_mode(path: &Path) -> Option<u32> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        fs::metadata(path)
            .ok()
            .map(|m| m.permissions().mode() & 0o777)
    }
    #[cfg(not(unix))]
    {
        let _ = path;
        None
    }
}

pub(super) fn write_atomic_with_mode(
    path: &Path,
    bytes: &[u8],
    explicit_mode: Option<u32>,
    sync_parent: bool,
) -> Result<(), String> {
    let target_mode = explicit_mode.or_else(|| read_unix_mode(path));
    durable_atomic_write_with_mode(path, bytes, target_mode, sync_parent)
        .map_err(|e| format!("failed to write '{}': {e}", path.display()))
}

pub(super) fn write_atomic_preserving_mode(path: &Path, bytes: &[u8]) -> Result<(), String> {
    write_atomic_with_mode(path, bytes, None, true)
}

/// Canonical confinement + regular-file + sensitive-path + mutation-guard check for existing
/// mutable targets (shared by `edit` and `patch`). Rejects FIFOs/devices/directories before read.
pub(super) fn check_existing_mutable_file(
    ctx: &ToolContext,
    root: &Path,
    raw_path: &str,
) -> Result<PathBuf, (bool, String)> {
    let canon = resolve_read_path_with_root(ctx, root, raw_path).map_err(|e| (false, e))?;
    check_mutable_path_policy(ctx, root, &canon, raw_path, "edit").map_err(|e| (true, e))?;
    if !fs::metadata(&canon).is_ok_and(|m| m.is_file()) {
        return Err((false, format!("error: '{raw_path}' is not a regular file")));
    }
    check_mutation_guards(ctx, &canon).map_err(|e| (true, e))?;
    Ok(canon)
}

pub(super) fn check_mutation_guards(ctx: &ToolContext, target: &Path) -> Result<(), String> {
    if ctx
        .protected_paths
        .iter()
        .any(|p| target == p || target.starts_with(p))
    {
        return Err(format!(
            "error: refusing mutation of host-protected file '{}'",
            target.display()
        ));
    }
    if let Some((ref dir, ref tid, ref self_id)) = ctx.subagent_claims_ctx {
        if let Some(err) = subagent_mutation_block(dir, tid, self_id.as_deref(), &ctx.cwd, target) {
            return Err(err);
        }
        if !ctx.worldline_candidate
            && let Some(ref pk) = ctx.project_key
            && let Some(err) = project_claims_mutation_block(dir, pk, tid, &ctx.cwd, target)
        {
            return Err(err);
        }
    }
    Ok(())
}

/// Normalize CRLF to LF for matching without cloning LF-only files.
pub(crate) fn normalize_crlf(raw: &str) -> (Cow<'_, str>, bool) {
    if memmem::find(raw.as_bytes(), b"\r\n").is_some() {
        (Cow::Owned(raw.replace("\r\n", "\n")), true)
    } else {
        (Cow::Borrowed(raw), false)
    }
}

pub(crate) fn restore_crlf(lf_text: String, was_crlf: bool) -> String {
    if was_crlf {
        lf_text.replace('\n', "\r\n")
    } else {
        lf_text
    }
}

fn leading_ws(line: &str) -> &str {
    let n = line
        .bytes()
        .take_while(|b| *b == b' ' || *b == b'\t')
        .count();
    &line[..n]
}

/// Re-indent `new_text` cleanly when fuzzy-matching `old_text` against `file_span`,
/// refusing the fuzzy rewrite if relative indentation or tab/space styles conflict.
fn safe_fuzzy_replacement(file_span: &str, old_text: &str, new_text: &str) -> Option<String> {
    let file_lines: Vec<&str> = file_span.split('\n').collect();
    let old_lines: Vec<&str> = old_text.split('\n').collect();
    if file_lines.len() != old_lines.len() {
        return None;
    }

    let file_base = file_lines
        .iter()
        .filter(|l| !l.trim().is_empty())
        .map(|l| leading_ws(l))
        .min_by_key(|ws| ws.len())?;
    let old_base = old_lines
        .iter()
        .filter(|l| !l.trim().is_empty())
        .map(|l| leading_ws(l))
        .min_by_key(|ws| ws.len())?;

    // Every non-empty line must share the exact same relative indentation delta against base.
    for (f_line, o_line) in file_lines.iter().zip(old_lines.iter()) {
        if f_line.trim().is_empty() && o_line.trim().is_empty() {
            continue;
        }
        let f_rel = leading_ws(f_line).strip_prefix(file_base)?;
        let o_rel = leading_ws(o_line).strip_prefix(old_base)?;
        if f_rel != o_rel {
            return None;
        }
    }

    if file_base == old_base || new_text.is_empty() {
        return Some(new_text.to_string());
    }

    // If `old_text` had no base indent and every non-empty line in `new_text` already starts
    // with `file_base`, caller supplied the file's real indentation — keep verbatim.
    let new_lines: Vec<&str> = new_text.split('\n').collect();
    if old_base.is_empty()
        && new_lines
            .iter()
            .filter(|l| !l.trim().is_empty())
            .all(|l| leading_ws(l).starts_with(file_base))
    {
        return Some(new_text.to_string());
    }

    // Otherwise shift every non-empty line from `old_base` -> `file_base`, refusing if any
    // non-empty line in `new_text` doesn't share `old_base` (prevents silent indent corruption).
    let mut out = Vec::with_capacity(new_lines.len());
    for line in new_lines {
        if line.trim().is_empty() {
            out.push(String::new());
        } else {
            let rest = line.strip_prefix(old_base)?;
            out.push(format!("{file_base}{rest}"));
        }
    }
    Some(out.join("\n"))
}

/// Locate a single whitespace/indent-tolerant span matching `old` line-by-line (trimmed).
/// Uses an anchored 64-bit FxHash on the longest trimmed needle line to run in $O(N)$ expected
/// time instead of $O(N \cdot M)$ string comparisons.
pub(crate) fn find_fuzzy_edit_span(
    content: &str,
    old: &str,
    new: &str,
) -> Option<(usize, usize, String)> {
    let old_lines: Vec<&str> = old.split('\n').map(str::trim).collect();
    if old_lines.is_empty() || old_lines.iter().all(|l| l.is_empty()) {
        return None;
    }
    let old_hashes: Vec<u64> = old_lines
        .iter()
        .map(|l| fx_hash_bytes(l.as_bytes()))
        .collect();
    // Anchor on the longest trimmed line (highest entropy, fewest hash hits).
    let (anchor_idx, _) = old_lines.iter().enumerate().max_by_key(|(_, l)| l.len())?;
    let anchor_hash = old_hashes[anchor_idx];

    let mut line_spans: Vec<(usize, usize, &str, u64)> = Vec::new();
    let mut offset = 0usize;
    for raw_line in content.split('\n') {
        let end = offset + raw_line.len();
        let trimmed = raw_line.trim();
        line_spans.push((offset, end, trimmed, fx_hash_bytes(trimmed.as_bytes())));
        offset = end + 1;
    }
    if old_lines.len() > line_spans.len() {
        return None;
    }

    let mut matched_span: Option<(usize, usize)> = None;
    let max_start = line_spans.len() - old_lines.len();
    for start_idx in 0..=max_start {
        if line_spans[start_idx + anchor_idx].3 != anchor_hash {
            continue;
        }
        let all_match = old_lines.iter().enumerate().all(|(k, &want)| {
            line_spans[start_idx + k].3 == old_hashes[k] && line_spans[start_idx + k].2 == want
        });
        if all_match {
            if matched_span.is_some() {
                return None;
            }
            let b_start = line_spans[start_idx].0;
            let b_end = line_spans[start_idx + old_lines.len() - 1].1;
            matched_span = Some((b_start, b_end));
        }
    }
    let (b_start, b_end) = matched_span?;
    let adjusted = safe_fuzzy_replacement(&content[b_start..b_end], old, new)?;
    Some((b_start, b_end, adjusted))
}

fn build_myers_peq(pattern: &[u8]) -> ([u64; 256], usize) {
    let m = pattern.len().min(64);
    let mut peq = [0u64; 256];
    for (i, &b) in pattern[..m].iter().enumerate() {
        peq[b.to_ascii_lowercase() as usize] |= 1u64 << i;
    }
    (peq, m)
}

#[inline]
fn myers_levenshtein_with_peq(peq: &[u64; 256], m: usize, text: &[u8]) -> usize {
    if m == 0 {
        return text.len();
    }
    if text.is_empty() {
        return m;
    }
    let mut pv: u64 = !0u64;
    let mut mv: u64 = 0u64;
    let mut score = m;
    let high_bit = 1u64 << (m - 1);

    for &raw in text {
        let eq = peq[raw.to_ascii_lowercase() as usize];
        let xv = eq | mv;
        let xh = (((eq & pv).wrapping_add(pv)) ^ pv) | eq;

        let mut ph = mv | !(xh | pv);
        let mut mh = pv & xh;

        if (ph & high_bit) != 0 {
            score += 1;
        } else if (mh & high_bit) != 0 {
            score -= 1;
        }

        ph = (ph << 1) | 1;
        mh <<= 1;

        pv = mh | !(xv | ph);
        mv = ph & xv;
    }
    score
}

/// Myers' 1999 bit-parallel Levenshtein edit distance (ASCII case-insensitive) for patterns
/// up to 64 bytes: computes exact edit distance in $O(|text|)$ bitwise CPU instructions
/// (64 DP cells per cycle, zero heap allocations).
#[cfg(test)]
pub(crate) fn myers_levenshtein_ascii_icase(pattern: &[u8], text: &[u8]) -> usize {
    let (peq, m) = build_myers_peq(pattern);
    myers_levenshtein_with_peq(&peq, m, text)
}

#[inline]
fn contains_ascii_icase_bytes(haystack: &[u8], needle: &[u8]) -> bool {
    if needle.is_empty() {
        return true;
    }
    if needle.len() > haystack.len() {
        return false;
    }
    haystack
        .windows(needle.len())
        .any(|w| w.eq_ignore_ascii_case(needle))
}

/// Build a concise near-miss hint showing the closest matching line and ±2-line context window.
/// Uses zero per-line heap allocations, combining ASCII case-insensitive substring matching,
/// token overlap, and Myers' bit-parallel Levenshtein similarity.
pub(crate) fn edit_miss_diagnostic(content: &str, old: &str) -> String {
    let all_lines: Vec<&str> = content.lines().collect();
    let total_lines = all_lines.len();
    let needle = old
        .lines()
        .map(str::trim)
        .find(|l| l.len() >= 4)
        .unwrap_or_else(|| old.trim());
    if needle.is_empty() {
        return "old_text not found in file".to_string();
    }
    let needle_bytes = needle.as_bytes();
    let needle_words: Vec<&[u8]> = needle
        .split_whitespace()
        .filter(|w| w.len() >= 3)
        .map(str::as_bytes)
        .collect();
    let myers_needle = &needle_bytes[..needle_bytes.len().min(64)];
    let (myers_peq, myers_m) = build_myers_peq(myers_needle);

    let mut best: Option<(usize, usize, &str)> = None;
    for (idx, line) in all_lines.iter().enumerate() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let tb = trimmed.as_bytes();
        let score = if contains_ascii_icase_bytes(tb, needle_bytes)
            || contains_ascii_icase_bytes(needle_bytes, tb)
        {
            trimmed.len().min(needle.len()) * 4 + 32
        } else {
            let word_hits = needle_words
                .iter()
                .filter(|w| contains_ascii_icase_bytes(tb, w))
                .count();
            let myers_score = if tb.len() <= 160 && myers_m >= 4 {
                let dist = myers_levenshtein_with_peq(&myers_peq, myers_m, tb);
                let max_len = myers_m.max(tb.len());
                if dist * 3 <= max_len * 2 {
                    (max_len - dist) * 2
                } else {
                    0
                }
            } else {
                0
            };
            word_hits * 8 + myers_score
        };
        if score > 0 && best.is_none_or(|(bs, _, _)| score > bs) {
            best = Some((score, idx + 1, trimmed));
        }
    }
    match best {
        Some((_, line_no, preview)) => {
            let short: String = preview.chars().take(120).collect();
            let win_start = line_no.saturating_sub(3);
            let win_end = (line_no + 2).min(total_lines);
            let mut ctx_lines = Vec::with_capacity(win_end.saturating_sub(win_start));
            for (idx, raw) in all_lines[win_start..win_end].iter().enumerate() {
                let num = win_start + idx + 1;
                let mark = if num == line_no { ">" } else { " " };
                let clipped: String = raw.chars().take(140).collect();
                ctx_lines.push(format!("{mark} {num:>4} | {clipped}"));
            }
            format!(
                "old_text not found in file (nearest line {line_no} of {total_lines}: `{short}`):\n{}\nRe-read with read_file and copy verbatim.",
                ctx_lines.join("\n")
            )
        }
        None => format!(
            "old_text not found in file ({total_lines} lines; re-read with read_file and copy verbatim)"
        ),
    }
}

/// Format the shared ambiguity error for byte-offset `positions` in `content`
/// (ascending), listing the first five 1-indexed line numbers ($O(N)$ scan).
pub(crate) fn format_ambiguous_match_error(content: &str, positions: &[usize]) -> String {
    let mut line_nums = Vec::with_capacity(positions.len().min(5));
    let mut prev_pos = 0usize;
    let mut line_no = 1usize;
    let content_bytes = content.as_bytes();
    for &pos in positions.iter().take(5) {
        line_no += memchr::memchr_iter(b'\n', &content_bytes[prev_pos..pos]).count();
        prev_pos = pos;
        line_nums.push(line_no.to_string());
    }
    let more = if positions.len() > 5 { ", …" } else { "" };
    format!(
        "old_text matched {} times (lines {}{more}); provide more context or set replace_all=true",
        positions.len(),
        line_nums.join(", ")
    )
}

struct EditSpec<'a> {
    old: &'a str,
    new: &'a str,
    replace_all: bool,
}

fn find_edit_spans(
    content: &str,
    spec: &EditSpec<'_>,
) -> Result<Vec<(usize, usize, String)>, String> {
    if spec.old.is_empty() {
        return Err("old_text cannot be empty".to_string());
    }
    let old_bytes = spec.old.as_bytes();
    let content_bytes = content.as_bytes();
    let exact: Vec<(usize, usize)> = memmem::find_iter(content_bytes, old_bytes)
        .map(|s| (s, s + old_bytes.len()))
        .collect();
    if exact.len() == 1 || (exact.len() > 1 && spec.replace_all) {
        return Ok(exact
            .into_iter()
            .map(|(s, e)| (s, e, spec.new.to_string()))
            .collect());
    }
    if exact.len() > 1 {
        let positions: Vec<usize> = exact.iter().map(|&(s, _)| s).collect();
        return Err(format_ambiguous_match_error(content, &positions));
    }
    if !spec.replace_all
        && let Some((s, e, adjusted)) = find_fuzzy_edit_span(content, spec.old, spec.new)
    {
        return Ok(vec![(s, e, adjusted)]);
    }
    Err(edit_miss_diagnostic(content, spec.old))
}

/// Apply one or more edits atomically against the original content in a single $O(N)$ linear pass,
/// rejecting overlapping spans.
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
                new: &new_lf,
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
        for (s, e, repl) in spans {
            replacements.push((s, e, repl, idx));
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

    // Single-pass linear-time assembly (avoids O(K * N) shifting in `String::replace_range`).
    let removed_total: usize = replacements.iter().map(|(s, e, _, _)| e - s).sum();
    let inserted_total: usize = replacements.iter().map(|(_, _, r, _)| r.len()).sum();
    let final_len = lf_content.len().saturating_sub(removed_total) + inserted_total;
    let mut updated = String::with_capacity(final_len);
    let mut cursor = 0usize;
    for (start, end, replacement, _) in replacements {
        updated.push_str(&lf_content[cursor..start]);
        updated.push_str(&replacement);
        cursor = end;
    }
    updated.push_str(&lf_content[cursor..]);
    Ok(restore_crlf(updated, was_crlf))
}

pub fn run_edit(ctx: &ToolContext, input: &Value) -> ToolExecResult {
    let path = input.get("path").and_then(Value::as_str).unwrap_or("");
    let default_replace_all = input
        .get("replace_all")
        .and_then(Value::as_bool)
        .unwrap_or(false);

    let root = match fs::canonicalize(&ctx.cwd) {
        Ok(r) => r,
        Err(e) => return ToolExecResult::err(format!("error: cannot resolve workspace: {e}")),
    };
    let canon = match check_existing_mutable_file(ctx, &root, path) {
        Ok(c) => c,
        Err((true, e)) => return ToolExecResult::refused(e),
        Err((false, e)) => return ToolExecResult::err(e),
    };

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
    notify_file_mutated(&root, &canon);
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
        notify_file_mutated(&root, &canon);
        attach_rule_bodies(ctx, &root, &canon, &mut msg);
    } else {
        notify_file_mutated(&root, &target);
    }
    let mut res = ToolExecResult::ok(msg);
    res.touched_path = Some(target.display().to_string());
    res
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fuzzy_edit_preserves_file_indentation_and_rejects_corrupting_mismatches() {
        let src = "def outer():\n        if cond:\n            return 1\n";
        // Uniform indent shift (4 spaces -> 8 spaces) is safely re-indented to 8 spaces.
        let ok = apply_atomic_edits(
            src,
            &[(
                "    if cond:\n        return 1",
                "    if cond:\n        return 2",
                false,
            )],
        )
        .unwrap();
        assert_eq!(ok, "def outer():\n        if cond:\n            return 2\n");

        // Tab-indented file with space-indented nested old_text is refused rather than corrupted.
        let tabbed = "\tif cond:\n\t\treturn 1\n";
        let err = apply_atomic_edits(
            tabbed,
            &[(
                "  if cond:\n    return 1",
                "  if cond:\n    return 2",
                false,
            )],
        )
        .unwrap_err();
        assert!(err.contains("nearest line 1"));
        assert!(err.contains(">    1 | \tif cond:"));
    }

    #[test]
    fn fuzzy_edit_handles_dedented_closing_brace_in_block_tail() {
        let src = "fn demo() {\n    if ok {\n        let x = 1;\n        let y = 2;\n    }\n}\n";
        let updated = apply_atomic_edits(
            src,
            &[(
                "    let x = 1;\n    let y = 2;\n}",
                "    let x = 1;\n    let y = 42;\n}",
                false,
            )],
        )
        .unwrap();
        assert_eq!(
            updated,
            "fn demo() {\n    if ok {\n        let x = 1;\n        let y = 42;\n    }\n}\n"
        );
    }

    #[test]
    fn duplicate_match_error_reports_line_numbers() {
        let src = "alpha\nfoo\nbeta\nfoo\ngamma\n";
        let err = apply_atomic_edits(src, &[("foo", "bar", false)]).unwrap_err();
        assert!(err.contains("matched 2 times"));
        assert!(err.contains("lines 2, 4"));
    }

    #[test]
    fn myers_bit_parallel_levenshtein_matches_exact_edit_distance() {
        assert_eq!(myers_levenshtein_ascii_icase(b"kitten", b"sitting"), 3);
        assert_eq!(
            myers_levenshtein_ascii_icase(b"ToolContext", b"toolcontext"),
            0
        );
        assert_eq!(myers_levenshtein_ascii_icase(b"run_grep", b"run_gerp"), 2);
        assert_eq!(myers_levenshtein_ascii_icase(b"", b"abc"), 3);
        assert_eq!(myers_levenshtein_ascii_icase(b"abc", b""), 3);
    }

    #[test]
    fn batch_linear_assembly_handles_multiple_non_overlapping_edits() {
        let src = "let a = 1;\nlet b = 2;\nlet c = 3;\n";
        let out = apply_atomic_edits(
            src,
            &[
                ("let c = 3;", "let c = 300;", false),
                ("let a = 1;", "let a = 10;", false),
            ],
        )
        .unwrap();
        assert_eq!(out, "let a = 10;\nlet b = 2;\nlet c = 300;\n");
    }
}
