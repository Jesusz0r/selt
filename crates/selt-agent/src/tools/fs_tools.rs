//! Filesystem tools (`read_file`, `read_files`, `edit`, `write_file`, `grep`, `glob`).
//! Worldline candidates are strictly confined to `cwd`; primary sessions may read, search,
//! write, and edit non-sensitive external paths while hard-blocking sensitive credential and
//! Selt-internal paths.

use std::fs::{self, File};
use std::io::{Read as _, Seek as _, SeekFrom};
use std::path::{Component, Path, PathBuf};

use selt_shared::permissions::AgentPermissionMode;
use serde_json::Value;

use crate::permissions::{
    is_blocked_external_read_path, is_blocked_selt_internal_path, is_secret_credential_read_path,
    is_selt_state_dir_path, is_sensitive_path,
};
use crate::skills::is_under_root;
use crate::tools::fs_instructions::{attach_nested_agents_for_files, mark_instruction_file_seen};
use crate::tools::{ToolContext, ToolExecResult};

pub use crate::tools::fs_edit::{apply_atomic_edits, run_edit, run_write_file};
pub use crate::tools::fs_instructions::clear_injected_path_rules;
pub(super) use crate::tools::fs_instructions::{attach_rule_bodies, attach_rule_bodies_for_files};
pub use crate::tools::fs_search::{run_glob, run_grep};

pub const READ_CAP_BYTES: usize = 40 * 1024;
pub const READ_FILES_BATCH_CAP_BYTES: usize = 160 * 1024;
const READ_FILES_DEFAULT_SLICE_LINES: usize = 150;
pub const GREP_CAP_BYTES: usize = 64 * 1024;
pub const MAX_GREP_VISITS: usize = 2_000;
pub const FILE_TAG_ATTACH_CAP: usize = 8;
pub const FILE_TAG_TOTAL_CAP_BYTES: usize = 160 * 1024;
const DIR_LIST_CAP: usize = 200;
const MAX_LINE_READ_FILE_BYTES: u64 = 4 * 1024 * 1024;

fn lexical_normalize(base: &Path, raw: &str) -> Result<PathBuf, String> {
    let expanded = selt_shared::expand_tilde_path(raw);
    let cand = if expanded.is_absolute() {
        expanded
    } else {
        base.join(expanded)
    };
    let mut stack = PathBuf::new();
    for comp in cand.components() {
        match comp {
            Component::Prefix(p) => stack.push(p.as_os_str()),
            Component::RootDir => stack.push(comp.as_os_str()),
            Component::CurDir => {}
            Component::ParentDir => {
                if !stack.pop() {
                    return Err("error: path escapes filesystem root".to_string());
                }
            }
            Component::Normal(s) => stack.push(s),
        }
    }
    Ok(stack)
}

pub(super) fn resolve_read_path_with_root(
    ctx: &ToolContext,
    root: &Path,
    raw: &str,
) -> Result<PathBuf, String> {
    let expanded = selt_shared::expand_tilde_path(raw);
    let joined = if expanded.is_absolute() {
        expanded
    } else {
        root.join(expanded)
    };
    let canon =
        fs::canonicalize(&joined).map_err(|e| format!("error: cannot resolve '{}': {e}", raw))?;
    if is_blocked_selt_internal_path(&canon) {
        if is_under_root(&canon, root) || ctx.allow_paths.contains(&canon) {
            return Err(format!(
                "error: refused to read protected Selt internal path '{raw}'"
            ));
        }
        return Err(format!(
            "error: refused to read sensitive path outside project root '{raw}'"
        ));
    }
    if is_under_root(&canon, root) || ctx.allow_paths.contains(&canon) {
        return Ok(canon);
    }
    if ctx.worldline_candidate {
        return Err(format!("error: path '{raw}' is outside project root"));
    }
    if is_blocked_external_read_path(&canon) {
        return Err(format!(
            "error: refused to read sensitive path outside project root '{raw}'"
        ));
    }
    Ok(canon)
}

pub(super) fn resolve_read_path(
    ctx: &ToolContext,
    raw: &str,
) -> Result<(PathBuf, PathBuf), String> {
    let root = fs::canonicalize(&ctx.cwd).unwrap_or_else(|_| ctx.cwd.clone());
    let canon = resolve_read_path_with_root(ctx, &root, raw)?;
    Ok((root, canon))
}

/// Canonical mutable-path policy shared by `write_file`, `edit`, and `patch`.
/// Enforces Worldline root confinement (independent of read-only `ctx.allow_paths`),
/// Selt-internal path protection, and in-root / external sensitive-path guards.
pub(super) fn check_mutable_path_policy(
    ctx: &ToolContext,
    root: &Path,
    path: &Path,
    raw: &str,
    verb: &str,
) -> Result<(), String> {
    if ctx.worldline_candidate && !is_under_root(path, root) {
        return Err(format!(
            "error: {verb} path '{raw}' is outside project root"
        ));
    }
    if is_blocked_selt_internal_path(path) || is_selt_state_dir_path(path) {
        return Err(format!(
            "error: refused to {verb} protected Selt internal path '{raw}'"
        ));
    }
    if let Ok(rel) = path.strip_prefix(root) {
        if is_sensitive_path(&rel.to_string_lossy()) {
            return Err(format!(
                "error: refusing {verb} to sensitive path '{}'",
                rel.display()
            ));
        }
    } else if is_blocked_external_read_path(path) || is_sensitive_path(&path.to_string_lossy()) {
        return Err(format!(
            "error: refusing {verb} to sensitive path outside project root '{raw}'"
        ));
    }
    Ok(())
}

pub(super) fn confine_write_path_with_root(
    ctx: &ToolContext,
    root: &Path,
    raw: &str,
) -> Result<PathBuf, String> {
    let norm = lexical_normalize(root, raw)?;
    check_mutable_path_policy(ctx, root, &norm, raw, "write")?;
    // Verify deepest existing ancestor canonicalizes cleanly (and inside project root for
    // Worldline candidates), using a single `symlink_metadata` per step.
    let mut probe = norm.as_path();
    let mut tail: Vec<std::ffi::OsString> = Vec::new();
    let probe_meta = loop {
        match fs::symlink_metadata(probe) {
            Ok(meta) => break Some(meta),
            Err(_) => {
                let Some(parent) = probe.parent() else {
                    break None;
                };
                if let Some(name) = probe.file_name() {
                    tail.push(name.to_os_string());
                }
                probe = parent;
            }
        }
    };
    let canon_target = if let Some(meta) = probe_meta {
        let is_symlink = meta.file_type().is_symlink();
        if !is_symlink && probe == root {
            norm
        } else {
            match fs::canonicalize(probe) {
                Ok(canon_probe) => {
                    if ctx.worldline_candidate && !is_under_root(&canon_probe, root) {
                        return Err(format!(
                            "error: write path '{raw}' escapes project root via symlink"
                        ));
                    }
                    let mut rebuilt = canon_probe;
                    for seg in tail.into_iter().rev() {
                        rebuilt.push(seg);
                    }
                    rebuilt
                }
                Err(_) if is_symlink => {
                    return Err(format!(
                        "error: refusing write through dangling symlink '{raw}'"
                    ));
                }
                Err(e) => {
                    return Err(format!("error: cannot verify parent directory: {e}"));
                }
            }
        }
    } else {
        return Err(format!("error: cannot verify parent directory for '{raw}'"));
    };
    if canon_target == root || fs::metadata(&canon_target).is_ok_and(|m| m.is_dir()) {
        return Err(format!("error: cannot write to existing directory '{raw}'"));
    }
    check_mutable_path_policy(ctx, root, &canon_target, raw, "write")?;
    Ok(canon_target)
}

pub(super) fn confine_write_path(
    ctx: &ToolContext,
    raw: &str,
) -> Result<(PathBuf, PathBuf), String> {
    let root = fs::canonicalize(&ctx.cwd).unwrap_or_else(|_| ctx.cwd.clone());
    let canon_target = confine_write_path_with_root(ctx, &root, raw)?;
    Ok((root, canon_target))
}

fn read_bounded_text(
    display_path: &str,
    canon: &Path,
    start_line: Option<usize>,
    end_line: Option<usize>,
    offset: Option<usize>,
    with_line_numbers: bool,
) -> Result<String, String> {
    if offset.is_some() && (start_line.is_some() || end_line.is_some()) {
        return Err("error: cannot combine offset with start_line/end_line".to_string());
    }
    let meta = fs::metadata(canon)
        .map_err(|e| format!("error: cannot stat '{}': {e}", canon.display()))?;
    if meta.is_dir() {
        let mut names = Vec::new();
        let entries = fs::read_dir(canon)
            .map_err(|e| format!("error: cannot list '{}': {e}", canon.display()))?;
        for entry in entries.filter_map(Result::ok) {
            let mut name = entry.file_name().to_string_lossy().to_string();
            if entry.file_type().map(|t| t.is_dir()).unwrap_or(false) {
                name.push('/');
            }
            names.push(name);
        }
        names.sort_unstable_by(|a, b| a.as_bytes().cmp(b.as_bytes()));
        if names.len() > DIR_LIST_CAP {
            let extra = names.len() - DIR_LIST_CAP;
            names.truncate(DIR_LIST_CAP);
            names.push(format!("...[{extra} more entries omitted]"));
        }
        return Ok(names.join("\n"));
    }
    // Guard against FIFOs, sockets, and device nodes that would block indefinitely on read.
    if !meta.is_file() {
        return Err(format!(
            "error: '{}' is not a regular file",
            canon.display()
        ));
    }

    if start_line.is_some() || end_line.is_some() {
        if meta.len() > MAX_LINE_READ_FILE_BYTES {
            return Err(format!(
                "error: '{}' exceeds 4 MiB line-range cap; use byte offset",
                canon.display()
            ));
        }
        let mut file = File::open(canon)
            .map_err(|e| format!("error: cannot read '{}': {e}", canon.display()))?;
        let start = start_line.unwrap_or(1).max(1);
        let req_end = end_line;

        // Streaming 32 KiB chunked reader with SIMD NUL + newline scanning:
        // stops reading from disk immediately once `end_line` is reached, and only buffers
        // the requested byte range (capped at 2 * READ_CAP_BYTES + 256 so CRLF-heavy files
        // still fill the full 40 KiB output budget without mid-line chopping).
        const SELECTED_BUF_CAP: usize = READ_CAP_BYTES * 2 + 256;
        let mut chunk = [0u8; 32 * 1024];
        let mut selected: Vec<u8> = Vec::new();
        let mut selected_capped = false;
        let mut nl_seen = 0usize;
        let mut total_read = 0usize;
        let mut last_byte: Option<u8> = None;
        let mut in_range = start == 1;
        let mut reached_eof = true;

        loop {
            let n = match file.read(&mut chunk) {
                Ok(n) => n,
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(e) => {
                    return Err(format!("error: cannot read '{}': {e}", canon.display()));
                }
            };
            if n == 0 {
                break;
            }
            let slice = &chunk[..n];
            if memchr::memchr(0, slice).is_some() {
                return Err(format!("error: '{}' appears to be binary", canon.display()));
            }
            total_read += n;
            last_byte = Some(slice[n - 1]);

            let mut seg_start = if in_range { 0 } else { n };
            let mut stop_chunk = false;
            for nl_pos in memchr::memchr_iter(b'\n', slice) {
                nl_seen += 1;
                if !in_range && nl_seen + 1 == start {
                    in_range = true;
                    seg_start = nl_pos + 1;
                }
                if let Some(e) = req_end
                    && nl_seen == e
                    && start <= e
                {
                    if in_range && seg_start < nl_pos + 1 {
                        let avail = SELECTED_BUF_CAP.saturating_sub(selected.len());
                        let needed = nl_pos + 1 - seg_start;
                        let take = needed.min(avail);
                        if take < needed {
                            selected_capped = true;
                        }
                        selected.extend_from_slice(&slice[seg_start..seg_start + take]);
                    }
                    reached_eof = false;
                    stop_chunk = true;
                    break;
                }
            }
            if stop_chunk {
                break;
            }
            if in_range && seg_start < n {
                let avail = SELECTED_BUF_CAP.saturating_sub(selected.len());
                let needed = n - seg_start;
                let take = needed.min(avail);
                if take < needed {
                    selected_capped = true;
                }
                selected.extend_from_slice(&slice[seg_start..seg_start + take]);
            }
            if total_read as u64 > MAX_LINE_READ_FILE_BYTES {
                return Err(format!(
                    "error: '{}' exceeds 4 MiB line-range cap; use byte offset",
                    canon.display()
                ));
            }
        }

        if total_read == 0 {
            return Ok(format!("{display_path} is empty (0 lines)"));
        }

        let (end, total_lines_opt) = if !reached_eof {
            (req_end.unwrap_or(start), None)
        } else {
            let total_lines = if last_byte == Some(b'\n') {
                nl_seen
            } else {
                nl_seen + 1
            };
            let end = req_end.unwrap_or(total_lines).min(total_lines);
            (end, Some(total_lines))
        };
        if let Some(total_lines) = total_lines_opt {
            if start > total_lines {
                return Err(format!(
                    "error: start_line {start} is out of range ({display_path} has {total_lines} lines)"
                ));
            }
            if start > end {
                return Err(format!(
                    "error: start_line {start} exceeds end_line {end} ({display_path} has {total_lines} lines)"
                ));
            }
        } else if start > end {
            // `reached_eof` is only false when `start <= e`, so this branch is unreachable,
            // kept defensively.
            return Err(format!("error: start_line {start} exceeds end_line {end}"));
        }
        let mut cur_byte = 0usize;
        let scan_limit = selected.len();
        let mut out = String::with_capacity(READ_CAP_BYTES.min(scan_limit + 64));
        out.push_str(&format!("{display_path} lines {start}-{end}\n"));
        let mut emitted_truncation = false;
        let mut emitted_lines = 0usize;
        let requested_lines = end.saturating_sub(start) + 1;
        for line_no in start..=end {
            if cur_byte >= scan_limit {
                if selected_capped {
                    out.push_str("...[truncated — refine start_line/end_line]");
                    emitted_truncation = true;
                }
                break;
            }
            let next_nl = memchr::memchr(b'\n', &selected[cur_byte..scan_limit]);
            let line_end = next_nl.map_or(scan_limit, |off| cur_byte + off);
            if next_nl.is_none() && selected_capped {
                out.push_str("...[truncated — refine start_line/end_line]");
                emitted_truncation = true;
                break;
            }
            let raw_line = &selected[cur_byte..line_end];
            let trimmed = raw_line.strip_suffix(b"\r").unwrap_or(raw_line);
            let line_str = String::from_utf8_lossy(trimmed);
            let prefix = if with_line_numbers {
                format!("{line_no}\t")
            } else {
                String::new()
            };
            if out.len() + prefix.len() + line_str.len() + 1 > READ_CAP_BYTES {
                out.push_str("...[truncated — refine start_line/end_line]");
                emitted_truncation = true;
                break;
            }
            out.push_str(&prefix);
            out.push_str(&line_str);
            out.push('\n');
            emitted_lines += 1;
            cur_byte = if line_end < scan_limit {
                line_end + 1
            } else {
                scan_limit
            };
        }
        if selected_capped && !emitted_truncation && emitted_lines < requested_lines {
            out.push_str("...[truncated — refine start_line/end_line]");
        }
        return Ok(out);
    }

    let start_off = (offset.unwrap_or(0) as u64).min(meta.len());
    let mut file =
        File::open(canon).map_err(|e| format!("error: cannot read '{}': {e}", canon.display()))?;
    if start_off > 0 {
        file.seek(SeekFrom::Start(start_off))
            .map_err(|e| format!("error: cannot seek '{}': {e}", canon.display()))?;
    }
    let remaining = (meta.len().saturating_sub(start_off) as usize).min(READ_CAP_BYTES + 1);
    let mut slice = Vec::with_capacity(remaining);
    file.take((READ_CAP_BYTES + 1) as u64)
        .read_to_end(&mut slice)
        .map_err(|e| format!("error: cannot read '{}': {e}", canon.display()))?;
    if memchr::memchr(0, &slice).is_some() {
        return Err(format!("error: '{}' appears to be binary", canon.display()));
    }
    if with_line_numbers && start_off == 0 {
        if slice.is_empty() {
            return Ok(String::new());
        }
        let truncated_raw = slice.len() > READ_CAP_BYTES;
        let scan_len = slice.len().min(READ_CAP_BYTES);
        let mut out = String::with_capacity(READ_CAP_BYTES.min(scan_len + 256));
        let mut pos = 0usize;
        let mut line_no = 1usize;
        let mut hit_cap = false;
        while pos < scan_len {
            let next_nl = memchr::memchr(b'\n', &slice[pos..scan_len]);
            if next_nl.is_none() && truncated_raw {
                // Avoid emitting a mid-line chop when raw read hit READ_CAP_BYTES.
                if out.is_empty() {
                    let prefix = format!("{line_no}\t");
                    let avail = READ_CAP_BYTES.saturating_sub(prefix.len());
                    let cut = selt_shared::utf8_truncation_boundary(&slice[pos..scan_len], avail);
                    out.push_str(&prefix);
                    out.push_str(&String::from_utf8_lossy(&slice[pos..pos + cut]));
                    pos += cut;
                }
                hit_cap = true;
                break;
            }
            let line_end = next_nl.map_or(scan_len, |off| pos + off);
            let raw_line = &slice[pos..line_end];
            let trimmed = raw_line.strip_suffix(b"\r").unwrap_or(raw_line);
            let line_str = String::from_utf8_lossy(trimmed);
            let prefix = format!("{line_no}\t");
            let has_nl = next_nl.is_some();
            let extra = prefix.len() + line_str.len() + usize::from(has_nl);
            if out.len() + extra > READ_CAP_BYTES {
                if out.is_empty() {
                    let avail = READ_CAP_BYTES.saturating_sub(prefix.len());
                    let cut = selt_shared::utf8_truncation_boundary(trimmed, avail);
                    out.push_str(&prefix);
                    out.push_str(&String::from_utf8_lossy(&trimmed[..cut]));
                    pos += cut;
                }
                hit_cap = true;
                break;
            }
            out.push_str(&prefix);
            out.push_str(&line_str);
            if has_nl {
                out.push('\n');
                pos = line_end + 1;
            } else {
                pos = line_end;
            }
            line_no += 1;
        }
        if hit_cap || truncated_raw {
            let last_emitted = line_no.saturating_sub(1);
            out.push_str(&format!(
                "\n...[truncated at line {last_emitted} (byte {pos}) — continue with start_line={line_no} or offset={pos}]"
            ));
        }
        return Ok(out);
    }
    if slice.len() <= READ_CAP_BYTES {
        return Ok(String::from_utf8_lossy(&slice).into_owned());
    }
    let cut = selt_shared::utf8_truncation_boundary(&slice, READ_CAP_BYTES);
    let next_off = start_off + cut as u64;
    let mut out = String::from_utf8_lossy(&slice[..cut]).into_owned();
    out.push_str(&format!(
        "\n...[truncated at {READ_CAP_BYTES} bytes — continue with offset={next_off}]"
    ));
    Ok(out)
}

pub(super) fn gate_secret_read(ctx: &ToolContext, root: &Path, canon: &Path) -> Result<(), String> {
    let rel = canon
        .strip_prefix(root)
        .map(|r| r.to_string_lossy().replace('\\', "/"))
        .unwrap_or_else(|_| canon.display().to_string());
    if !is_secret_credential_read_path(&rel) || ctx.permission_mode == AgentPermissionMode::Always {
        return Ok(());
    }
    let approved = ctx.approve_bash.as_ref().is_some_and(|hook| {
        hook(
            &format!("read_file {rel}"),
            "credential/env file — prefer secret(action='capture_env') so secrets stay blind",
        )
    });
    if approved {
        Ok(())
    } else {
        Err(format!(
            "error: refused to read sensitive credential file '{rel}' without approval — use secret(action='capture_env', file='{rel}', key='...') so secret values never enter context"
        ))
    }
}

pub fn run_read_file(ctx: &ToolContext, input: &Value) -> ToolExecResult {
    let path = input.get("path").and_then(Value::as_str).unwrap_or("");
    let start_line = input
        .get("start_line")
        .and_then(Value::as_u64)
        .map(|n| n as usize);
    let end_line = input
        .get("end_line")
        .and_then(Value::as_u64)
        .map(|n| n as usize);
    let offset = input
        .get("offset")
        .and_then(Value::as_u64)
        .map(|n| n as usize);

    let (root, canon) = match resolve_read_path(ctx, path) {
        Ok(pair) => pair,
        Err(e) => return ToolExecResult::err(e),
    };
    if let Err(e) = gate_secret_read(ctx, &root, &canon) {
        let mut res = ToolExecResult::refused(e);
        res.secret_approval_refused = true;
        return res;
    }
    let mut text = match read_bounded_text(path, &canon, start_line, end_line, offset, true) {
        Ok(t) => t,
        Err(e) => return ToolExecResult::err(e),
    };
    attach_rule_bodies(ctx, &root, &canon, &mut text);
    if start_line.is_none()
        && end_line.is_none()
        && offset.is_none()
        && !text.contains("...[truncated at")
    {
        mark_instruction_file_seen(ctx.current_session_id.as_deref(), &root, &canon);
    }
    let mut res = ToolExecResult::ok(text);
    res.touched_path = Some(canon.display().to_string());
    res.repro = Some(format!("read_file {path}"));
    res
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ReadFileTarget<'a> {
    pub path: &'a str,
    pub start_line: Option<usize>,
    pub end_line: Option<usize>,
    pub offset: Option<usize>,
}

impl ReadFileTarget<'_> {
    pub(crate) fn format_compact(&self) -> String {
        match (self.start_line, self.end_line, self.offset) {
            (Some(s), Some(e), _) => format!("{}:{s}-{e}", self.path),
            (Some(s), None, _) => format!("{}:{s}-", self.path),
            (None, Some(e), _) => format!("{}:1-{e}", self.path),
            (None, None, Some(off)) => format!("{}@{off}", self.path),
            (None, None, None) => self.path.to_string(),
        }
    }
}

/// Extract ordered `read_files` targets from `paths` (whole files) and `files` (per-file ranges).
pub(crate) fn extract_read_files_targets(input: &Value) -> Vec<ReadFileTarget<'_>> {
    let mut out = Vec::new();
    if let Some(paths) = input.get("paths").and_then(Value::as_array) {
        for item in paths {
            if let Some(path) = item.as_str().map(str::trim).filter(|s| !s.is_empty()) {
                out.push(ReadFileTarget {
                    path,
                    start_line: None,
                    end_line: None,
                    offset: None,
                });
            }
        }
    }
    if let Some(files) = input.get("files").and_then(Value::as_array) {
        for item in files {
            let Some(obj) = item.as_object() else {
                continue;
            };
            let Some(path) = obj
                .get("path")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            else {
                continue;
            };
            out.push(ReadFileTarget {
                path,
                start_line: obj
                    .get("start_line")
                    .and_then(Value::as_u64)
                    .map(|n| n as usize),
                end_line: obj
                    .get("end_line")
                    .and_then(Value::as_u64)
                    .map(|n| n as usize),
                offset: obj
                    .get("offset")
                    .and_then(Value::as_u64)
                    .map(|n| n as usize),
            });
        }
    }
    out
}

/// Extract ordered raw path strings from a `read_files` input (`paths` and `files`).
pub(crate) fn extract_read_files_paths(input: &Value) -> Vec<&str> {
    extract_read_files_targets(input)
        .into_iter()
        .map(|t| t.path)
        .collect()
}

pub fn run_read_files(ctx: &ToolContext, input: &Value) -> ToolExecResult {
    let targets = extract_read_files_targets(input);
    if targets.is_empty() {
        return ToolExecResult::err("error: read_files.paths is required");
    }

    // Canonicalize `ctx.cwd` once for the whole batch and resolve/gate sequentially so
    // any interactive approval prompt remains strictly serial.
    let root = fs::canonicalize(&ctx.cwd).unwrap_or_else(|_| ctx.cwd.clone());
    enum BatchEntry<'a> {
        Error(&'a str, String, bool),
        Ready(ReadFileTarget<'a>, PathBuf, Option<usize>),
    }

    // First pass: resolve canonical paths so we can compute non-overlapping default windows
    // when multi-entry batches pass `start_line` without `end_line` (prevents 40 KiB/slice
    // overlap from blowing the 160 KiB batch cap and dropping later files).
    let mut resolved: Vec<(usize, ReadFileTarget<'_>, Result<PathBuf, String>)> =
        Vec::with_capacity(targets.len());
    for (idx, target) in targets.iter().copied().enumerate() {
        let canon_res = resolve_read_path_with_root(ctx, &root, target.path);
        resolved.push((idx, target, canon_res));
    }

    let apply_default_slice_cap = targets.len() >= 2;
    let mut entries: Vec<(usize, BatchEntry<'_>)> = Vec::with_capacity(targets.len());
    type ReadDedupKey = (PathBuf, Option<usize>, Option<usize>, Option<usize>);
    let mut seen_reads: std::collections::HashSet<ReadDedupKey> = std::collections::HashSet::new();
    let mut secret_gate_cache: std::collections::HashMap<PathBuf, Result<(), String>> =
        std::collections::HashMap::new();
    for (pos, (idx, target, canon_res)) in resolved.iter().enumerate() {
        let canon = match canon_res {
            Ok(c) => c.clone(),
            Err(err) => {
                entries.push((*idx, BatchEntry::Error(target.path, err.clone(), false)));
                continue;
            }
        };
        let mut effective = *target;
        let mut defaulted_end: Option<usize> = None;
        if apply_default_slice_cap
            && let Some(start) = target.start_line
            && target.end_line.is_none()
            && target.offset.is_none()
        {
            let mut end = start.saturating_add(READ_FILES_DEFAULT_SLICE_LINES - 1);
            // If another entry in this batch starts later in the same file, stop before it
            // so adjacent slices never return duplicate lines.
            for (other_pos, (_, other_target, other_canon)) in resolved.iter().enumerate() {
                if other_pos != pos
                    && let Ok(oc) = other_canon
                    && *oc == canon
                    && let Some(other_start) = other_target.start_line
                    && other_start > start
                {
                    end = end.min(other_start - 1);
                }
            }
            effective.end_line = Some(end.max(start));
            defaulted_end = effective.end_line;
        }
        if !seen_reads.insert((
            canon.clone(),
            effective.start_line,
            effective.end_line,
            effective.offset,
        )) {
            continue;
        }
        let gate_res = secret_gate_cache
            .entry(canon.clone())
            .or_insert_with(|| gate_secret_read(ctx, &root, &canon));
        if let Err(err) = gate_res {
            entries.push((*idx, BatchEntry::Error(target.path, err.clone(), true)));
            continue;
        }
        entries.push((*idx, BatchEntry::Ready(effective, canon, defaulted_end)));
    }

    // Read ready files concurrently with a bounded worker pool (avoids spawning 20 threads).
    let ready_indices: Vec<usize> = entries
        .iter()
        .enumerate()
        .filter_map(|(i, (_, e))| matches!(e, BatchEntry::Ready(_, _, _)).then_some(i))
        .collect();
    let mut read_results: Vec<Option<Result<String, String>>> = vec![None; entries.len()];
    if ready_indices.len() >= 2 {
        let workers = crate::tools::fs_index::search_worker_threads().min(ready_indices.len());
        let cursor = std::sync::atomic::AtomicUsize::new(0);
        let entries_ref = &entries;
        let ready_ref = &ready_indices;
        let cursor_ref = &cursor;
        let per_worker: Vec<Vec<(usize, Result<String, String>)>> = std::thread::scope(|scope| {
            let handles: Vec<_> = (0..workers)
                .map(|_| {
                    scope.spawn(move || {
                        let mut local = Vec::new();
                        loop {
                            let pos = cursor_ref.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                            let Some(&entry_idx) = ready_ref.get(pos) else {
                                break;
                            };
                            if let (_, BatchEntry::Ready(target, canon, _)) =
                                &entries_ref[entry_idx]
                            {
                                local.push((
                                    entry_idx,
                                    read_bounded_text(
                                        target.path,
                                        canon,
                                        target.start_line,
                                        target.end_line,
                                        target.offset,
                                        true,
                                    ),
                                ));
                            }
                        }
                        local
                    })
                })
                .collect();
            handles
                .into_iter()
                .map(|h| h.join().unwrap_or_default())
                .collect()
        });
        for chunk in per_worker {
            for (idx, res) in chunk {
                read_results[idx] = Some(res);
            }
        }
    } else if let Some(&entry_idx) = ready_indices.first()
        && let (_, BatchEntry::Ready(target, canon, _)) = &entries[entry_idx]
    {
        read_results[entry_idx] = Some(read_bounded_text(
            target.path,
            canon,
            target.start_line,
            target.end_line,
            target.offset,
            true,
        ));
    }

    let mut sections = Vec::with_capacity(entries.len());
    let mut read_targets: Vec<PathBuf> = Vec::new();
    let mut total_bytes = 0usize;
    let mut any_ok = false;
    let mut any_refused = false;
    for ((idx, entry), body_opt) in entries.into_iter().zip(read_results) {
        match entry {
            BatchEntry::Error(p, err, refused) => {
                if refused {
                    any_refused = true;
                }
                sections.push(format!("=== {p} ===\n{err}"));
            }
            BatchEntry::Ready(target, canon, defaulted_end) => {
                let p = target.path;
                let mut body = match body_opt {
                    Some(Ok(b)) => b,
                    Some(Err(err)) => {
                        sections.push(format!("=== {p} ===\n{err}"));
                        continue;
                    }
                    None => {
                        sections.push(format!("=== {p} ===\nerror: reader thread panicked"));
                        continue;
                    }
                };
                if let Some(end) = defaulted_end
                    && let Some(start) = target.start_line
                    && body.starts_with(&format!("{p} lines {start}-{end}\n"))
                    && !body.contains("...[truncated")
                {
                    body.push_str(&format!(
                        "...[batch slice defaulted to {start}-{end} — pass end_line to read further]"
                    ));
                }
                let sec = format!("=== {p} ===\n{body}");
                if total_bytes + sec.len() > READ_FILES_BATCH_CAP_BYTES {
                    let omitted = targets[idx..]
                        .iter()
                        .map(ReadFileTarget::format_compact)
                        .collect::<Vec<_>>()
                        .join(", ");
                    sections.push(format!(
                        "...[omitted due to batch cap — read with read_file: {omitted}]"
                    ));
                    break;
                }
                any_ok = true;
                total_bytes += sec.len();
                sections.push(sec);
                if target.start_line.is_none()
                    && target.end_line.is_none()
                    && target.offset.is_none()
                    && !body.contains("...[truncated at")
                {
                    mark_instruction_file_seen(ctx.current_session_id.as_deref(), &root, &canon);
                }
                read_targets.push(canon);
            }
        }
    }
    let mut combined = sections.join("\n\n");
    if !read_targets.is_empty() {
        let canons: Vec<&Path> = read_targets.iter().map(PathBuf::as_path).collect();
        attach_rule_bodies_for_files(ctx, &root, &canons, &mut combined);
    }
    let mut res = if any_ok {
        ToolExecResult::ok(combined)
    } else if any_refused {
        ToolExecResult::refused(combined)
    } else {
        ToolExecResult::err(combined)
    };
    res.secret_approval_refused = any_refused;
    let repro_items: Vec<String> = targets.iter().map(ReadFileTarget::format_compact).collect();
    res.repro = Some(format!("read_files {}", repro_items.join(" ")));
    res
}

/// Decode a POSIX single-quoted token starting at the opening `'` (`'\''` -> `'`).
/// Returns `(decoded, next_byte_index)` when cleanly closed before whitespace/EOF/punctuation.
fn parse_posix_single_quoted(prompt: &str, quote_idx: usize) -> Option<(String, usize)> {
    let bytes = prompt.as_bytes();
    if *bytes.get(quote_idx)? != b'\'' {
        return None;
    }
    let mut out = String::new();
    let mut i = quote_idx + 1;
    while i < bytes.len() {
        if bytes[i] == b'\'' {
            if prompt[i..].starts_with("'\\''") {
                out.push('\'');
                i += 4;
                continue;
            }
            let after = i + 1;
            let boundary_ok = after == bytes.len()
                || prompt[after..]
                    .chars()
                    .next()
                    .is_some_and(|c| c.is_whitespace() || matches!(c, ',' | ';' | '.' | ')' | ']'));
            if boundary_ok {
                return Some((out, after));
            }
            return None;
        }
        let ch = prompt[i..].chars().next()?;
        if matches!(ch, '\n' | '\r' | '\0') {
            return None;
        }
        out.push(ch);
        i += ch.len_utf8();
    }
    None
}

/// Parses `@path`, `@'path with spaces'`, and standalone POSIX-quoted dropped paths
/// (`'/abs/path/file.csv'`) in a user prompt.
pub fn parse_file_tags(prompt: &str) -> Vec<String> {
    let mut found = Vec::new();
    let mut seen = std::collections::HashSet::new();
    let bytes = prompt.as_bytes();
    let mut i = 0usize;
    let mut prev_boundary = true;
    while i < bytes.len() {
        let Some(ch) = prompt[i..].chars().next() else {
            break;
        };
        if prev_boundary && ch == '@' {
            let start = i + 1;
            if start < bytes.len()
                && bytes[start] == b'\''
                && let Some((tag, next_i)) = parse_posix_single_quoted(prompt, start)
            {
                if !tag.is_empty()
                    && tag != "."
                    && tag != ".."
                    && !tag.contains("://")
                    && seen.insert(tag.clone())
                {
                    found.push(tag);
                }
                i = next_i;
                prev_boundary = false;
                continue;
            }
            let mut end = start;
            while end < bytes.len() {
                let Some(nch) = prompt[end..].chars().next() else {
                    break;
                };
                if nch.is_whitespace() || nch == '@' {
                    break;
                }
                end += nch.len_utf8();
            }
            let tag = prompt[start..end].trim_end_matches(['.', ',', ';', ':', ')', ']', '}']);
            if !tag.is_empty()
                && tag != "."
                && tag != ".."
                && !tag.contains("://")
                && seen.insert(tag.to_string())
            {
                found.push(tag.to_string());
            }
            i = end;
            prev_boundary = false;
            continue;
        }
        if prev_boundary
            && ch == '\''
            && let Some((tag, next_i)) = parse_posix_single_quoted(prompt, i)
        {
            // Only treat standalone quoted tokens containing a path separator as file attachments
            // so ordinary prose quotes (`'listo'`) are never misinterpreted.
            if !tag.is_empty()
                && tag != "."
                && tag != ".."
                && (tag.contains('/') || tag.contains('\\'))
                && !tag.contains("://")
                && seen.insert(tag.clone())
            {
                found.push(tag);
            }
            i = next_i;
            prev_boundary = false;
            continue;
        }
        prev_boundary = ch.is_whitespace() || matches!(ch, '(' | '[' | '{' | ',' | ';');
        i += ch.len_utf8();
    }
    found
}

pub(super) fn xml_escape(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for ch in raw.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            other => out.push(other),
        }
    }
    out
}

fn resolve_attachable_tag(root: &Path, tag: &str, allow_external: bool) -> Option<PathBuf> {
    let expanded = selt_shared::expand_tilde_path(tag);
    let joined = if expanded.is_absolute() {
        expanded
    } else {
        root.join(expanded)
    };
    let canon = fs::canonicalize(&joined).ok()?;
    if is_blocked_selt_internal_path(&canon) {
        return None;
    }
    if is_under_root(&canon, root) {
        if let Ok(rel) = canon.strip_prefix(root) {
            let rel_s = rel.to_string_lossy();
            if is_sensitive_path(&rel_s) || is_secret_credential_read_path(&rel_s) {
                return None;
            }
        }
    } else if !allow_external || is_blocked_external_read_path(&canon) {
        return None;
    }
    Some(canon)
}

/// Expands `@path` and dropped quoted file/directory paths in `prompt` into `<tagged-files>`.
pub fn expand_file_tags(cwd: &Path, prompt: &str) -> String {
    expand_file_tags_scoped(cwd, prompt, true)
}

/// Scoped variant of `expand_file_tags`: Worldline candidates pass `allow_external = false`.
pub fn expand_file_tags_scoped(cwd: &Path, prompt: &str, allow_external: bool) -> String {
    expand_file_tags_inner(cwd, prompt, allow_external, None)
}

/// Session-aware variant of `expand_file_tags_scoped` that also attaches unseen hierarchical
/// `<directory_instructions>` (`AGENTS.md`) for tagged paths inside `cwd`.
pub fn expand_file_tags_for_session(
    cwd: &Path,
    prompt: &str,
    allow_external: bool,
    session_id: Option<&str>,
) -> String {
    expand_file_tags_inner(cwd, prompt, allow_external, Some(session_id))
}

fn expand_file_tags_inner(
    cwd: &Path,
    prompt: &str,
    allow_external: bool,
    attach_instructions_for_session: Option<Option<&str>>,
) -> String {
    let tags = parse_file_tags(prompt);
    if tags.is_empty() {
        return prompt.to_string();
    }
    let root = fs::canonicalize(cwd).unwrap_or_else(|_| cwd.to_path_buf());
    let mut chunks = Vec::new();
    let mut attached_canons: Vec<(PathBuf, bool)> = Vec::new();
    let mut total_bytes = 0usize;
    let mut omitted_count = 0usize;
    let mut hit_byte_cap = false;

    for tag in &tags {
        let Some(canon) = resolve_attachable_tag(&root, tag, allow_external) else {
            continue;
        };
        if chunks.len() >= FILE_TAG_ATTACH_CAP {
            omitted_count += 1;
            continue;
        }
        let Ok(body) = read_bounded_text(tag, &canon, None, None, Some(0), false) else {
            continue;
        };
        let was_truncated = body.contains("...[truncated at");
        let elem = if canon.is_dir() { "directory" } else { "file" };
        let chunk = format!(
            "<{elem} path=\"{}\">\n{}\n</{elem}>",
            xml_escape(tag),
            xml_escape(&body)
        );
        if total_bytes + chunk.len() > FILE_TAG_TOTAL_CAP_BYTES {
            hit_byte_cap = true;
            omitted_count += 1;
            continue;
        }
        total_bytes += chunk.len() + 1;
        chunks.push(chunk);
        attached_canons.push((canon, was_truncated));
    }

    if chunks.is_empty() {
        return prompt.to_string();
    }
    let omission = if omitted_count > 0 {
        if hit_byte_cap {
            format!(
                "\n<!-- {omitted_count} file attachments omitted after the {FILE_TAG_ATTACH_CAP}-file / {} KiB cap; read_file the omitted paths explicitly -->",
                FILE_TAG_TOTAL_CAP_BYTES / 1024
            )
        } else {
            format!(
                "\n<!-- {omitted_count} file attachments omitted after the {FILE_TAG_ATTACH_CAP}-file cap; read_file the omitted paths explicitly -->"
            )
        }
    } else {
        String::new()
    };
    let mut out = format!(
        "{prompt}\n\n<tagged-files>\n{}{omission}\n</tagged-files>",
        chunks.join("\n")
    );
    if let Some(sid) = attach_instructions_for_session {
        let refs: Vec<&Path> = attached_canons.iter().map(|(p, _)| p.as_path()).collect();
        attach_nested_agents_for_files(sid, &root, &refs, &mut out);
        for (canon, was_truncated) in &attached_canons {
            if !*was_truncated {
                mark_instruction_file_seen(sid, &root, canon);
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::stall::GREP_NO_MATCHES_PREFIX;
    use std::time::{SystemTime, UNIX_EPOCH};

    #[test]
    fn expand_file_tags_attaches_files_skips_urls_escapes_and_enforces_cap() {
        let ns = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let base = std::env::temp_dir().join(format!("selt-ftags-{}-{ns}", std::process::id()));
        let proj = base.join("proj");
        fs::create_dir_all(&proj).unwrap();
        fs::write(base.join("secret.txt"), "top-secret").unwrap();
        for i in 1..=10 {
            fs::write(proj.join(format!("f{i}.txt")), format!("body-{i}")).unwrap();
        }

        let prompt = "Inspect @https://example.com @../secret.txt @f1.txt @f2.txt @f3.txt @f4.txt @f5.txt @f6.txt @f7.txt @f8.txt @f9.txt @f10.txt";
        let out = expand_file_tags_scoped(&proj, prompt, false);
        assert!(out.contains("<tagged-files>"));
        assert!(out.contains("<file path=\"f1.txt\">\nbody-1\n</file>"));
        assert!(out.contains("<file path=\"f8.txt\">\nbody-8\n</file>"));
        assert!(!out.contains("body-9"));
        assert!(!out.contains("top-secret"));
        assert!(!out.contains("example.com\">\n"));
        assert!(out.contains("2 file attachments omitted after the 8-file cap"));

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn external_reads_and_dropped_file_folder_attachments_enforce_sensitive_and_worldline_guards() {
        let ns = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let base = std::env::temp_dir().join(format!("selt-ext-read-{}-{ns}", std::process::id()));
        let proj = base.join("proj");
        let downloads = base.join("Downloads/xalli.app-Coverage-2026-12-17");
        let ssh_dir = base.join(".ssh");
        let selt_agent_dir = base.join(".selt/agent");
        fs::create_dir_all(&proj).unwrap();
        fs::create_dir_all(&downloads).unwrap();
        fs::create_dir_all(&ssh_dir).unwrap();
        fs::create_dir_all(&selt_agent_dir).unwrap();

        let csv_accent = downloads.join("Gráfico.csv");
        let csv_space = downloads.join("Problemas críticos.csv");
        let proj_space = proj.join("docs/Informe anual.csv");
        let ext_env = downloads.join(".env");
        let ext_pem = downloads.join("private.pem");
        let ssh_key = ssh_dir.join("id_ed25519");
        let auth_json = selt_agent_dir.join("auth.json");

        fs::create_dir_all(proj.join("docs")).unwrap();
        fs::write(&csv_accent, "fecha,indexadas\n2026-12-17,8\n").unwrap();
        fs::write(&csv_space, "motivo,urls\nnoindex,3\n").unwrap();
        fs::write(&proj_space, "mes,clics\ndic,42\n").unwrap();
        fs::write(&ext_env, "SECRET=do_not_leak\n").unwrap();
        fs::write(&ext_pem, "-----BEGIN PRIVATE KEY-----\n").unwrap();
        fs::write(&ssh_key, "OPENSSH_PRIVATE_KEY\n").unwrap();
        fs::write(&auth_json, "{\"token\":\"secret\"}\n").unwrap();

        // 1. Dropped external POSIX-quoted CSVs, external folder, and `@'path with spaces'` attach cleanly;
        //    ordinary prose quotes (`'listo'`) and sensitive external files are never attached.
        let drop_prompt = format!(
            "Analiza '{}' '{}' '{}' @'docs/Informe anual.csv' '{}' '{}' y dime 'listo'",
            csv_accent.display(),
            csv_space.display(),
            downloads.display(),
            ext_env.display(),
            ssh_key.display(),
        );
        let expanded = expand_file_tags(&proj, &drop_prompt);
        assert!(expanded.contains("fecha,indexadas"));
        assert!(expanded.contains("motivo,urls"));
        assert!(expanded.contains("mes,clics"));
        assert!(expanded.contains("<directory path="));
        assert!(expanded.contains("Gráfico.csv"));
        assert!(!expanded.contains("do_not_leak"));
        assert!(!expanded.contains("OPENSSH_PRIVATE_KEY"));
        assert!(!expanded.contains("<file path=\"listo\">"));

        // 2. Normal session can read external CSVs and folders, but refuses sensitive paths & writes.
        let ctx = ToolContext {
            cwd: proj.clone(),
            allow_paths: std::collections::BTreeSet::new(),
            protected_paths: std::collections::BTreeSet::new(),
            skills: Vec::new(),
            permission_mode: AgentPermissionMode::Always,
            permission_rules: Default::default(),
            cancel: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
            approve_bash: None,
            subagent_claims_ctx: None,
            sessions_root: None,
            current_session_id: None,
            provider: None,
            worldline_candidate: false,
            project_key: None,
            memory_root: None,
        };
        let r1 = run_read_file(
            &ctx,
            &serde_json::json!({ "path": csv_accent.to_string_lossy() }),
        );
        let r2 = run_read_file(
            &ctx,
            &serde_json::json!({ "path": csv_space.to_string_lossy() }),
        );
        let r3 = run_read_file(
            &ctx,
            &serde_json::json!({ "path": downloads.to_string_lossy() }),
        );
        assert!(!r1.is_error);
        assert!(!r2.is_error);
        assert!(!r3.is_error);
        assert!(r1.content.contains("fecha,indexadas"));
        assert!(r2.content.contains("motivo,urls"));
        assert!(r3.content.contains("Problemas críticos.csv"));

        for blocked in [&ext_env, &ext_pem, &ssh_key, &auth_json] {
            let res = run_read_file(
                &ctx,
                &serde_json::json!({ "path": blocked.to_string_lossy() }),
            );
            assert!(
                res.is_error,
                "expected sensitive external path {} to be blocked",
                blocked.display()
            );
            assert!(res.content.contains("sensitive path outside project root"));
        }

        // Non-sensitive writes outside project root succeed for primary sessions; sensitive ones stay blocked.
        let ok_ext = downloads.join("note.txt");
        let write_out = run_write_file(
            &ctx,
            &serde_json::json!({
                "path": ok_ext.to_string_lossy(),
                "content": "hello outside\n"
            }),
        );
        assert!(!write_out.is_error, "{}", write_out.content);
        assert_eq!(fs::read_to_string(&ok_ext).unwrap(), "hello outside\n");

        for blocked in [&ext_env, &ext_pem, &ssh_key, &auth_json] {
            let res = run_write_file(
                &ctx,
                &serde_json::json!({
                    "path": blocked.to_string_lossy(),
                    "content": "blocked"
                }),
            );
            assert!(
                res.is_error,
                "expected sensitive external write {} to be blocked",
                blocked.display()
            );
        }

        // External grep & glob work on non-sensitive directories while skipping sensitive files.
        let ext_grep = run_grep(
            &ctx,
            &serde_json::json!({
                "pattern": "hello outside",
                "path": downloads.to_string_lossy()
            }),
        );
        assert!(!ext_grep.is_error, "{}", ext_grep.content);
        assert!(ext_grep.content.contains("note.txt"));
        let ext_glob = run_glob(
            &ctx,
            &serde_json::json!({
                "pattern": "*.txt",
                "path": downloads.to_string_lossy()
            }),
        );
        assert!(!ext_glob.is_error, "{}", ext_glob.content);
        assert!(ext_glob.content.contains("note.txt"));

        // 3. Worldline candidates remain strictly jailed for external reads and writes.
        let mut wl_ctx = ctx.clone();
        wl_ctx.worldline_candidate = true;
        let wl_res = run_read_file(
            &wl_ctx,
            &serde_json::json!({ "path": csv_accent.to_string_lossy() }),
        );
        assert!(wl_res.is_error);
        assert!(wl_res.content.contains("outside project root"));
        let wl_write = run_write_file(
            &wl_ctx,
            &serde_json::json!({
                "path": downloads.join("wl_nope.txt").to_string_lossy(),
                "content": "blocked"
            }),
        );
        assert!(wl_write.is_error);
        assert!(wl_write.content.contains("outside project root"));

        // Even when an external file is in read-only `allow_paths` (like ~/.agents/AGENTS.md),
        // a Worldline candidate must NEVER be allowed to edit it.
        let allowed_read = fs::canonicalize(&ok_ext).unwrap();
        wl_ctx.allow_paths.insert(allowed_read.clone());
        let wl_edit = crate::tools::fs_edit::run_edit(
            &wl_ctx,
            &serde_json::json!({
                "path": allowed_read.to_string_lossy(),
                "old_text": "hello outside",
                "new_text": "pwned"
            }),
        );
        assert!(wl_edit.is_error);
        assert!(wl_edit.content.contains("outside project root"));
        assert_eq!(fs::read_to_string(&ok_ext).unwrap(), "hello outside\n");

        // 4. Symlink inside project targeting external sensitive file cannot bypass guard,
        //    and newly covered credential stores (gcloud, .key, .vault-token, .ssh dir) are blocked.
        let gcloud_dir = base.join(".config/gcloud");
        fs::create_dir_all(&gcloud_dir).unwrap();
        let gcloud_adc = gcloud_dir.join("application_default_credentials.json");
        let tls_key = downloads.join("server.key");
        let vault_tok = base.join(".vault-token");
        fs::write(&gcloud_adc, "{\"client_secret\":\"xyz\"}\n").unwrap();
        fs::write(&tls_key, "PRIVATE KEY\n").unwrap();
        fs::write(&vault_tok, "hvs.secret\n").unwrap();
        for blocked in [&gcloud_adc, &tls_key, &vault_tok, &ssh_dir] {
            let res = run_read_file(
                &ctx,
                &serde_json::json!({ "path": blocked.to_string_lossy() }),
            );
            assert!(
                res.is_error,
                "expected {} to be hard-blocked",
                blocked.display()
            );
        }
        #[cfg(unix)]
        {
            let link_path = proj.join("innocent.txt");
            std::os::unix::fs::symlink(&ssh_key, &link_path).unwrap();
            let sym_res = run_read_file(&ctx, &serde_json::json!({ "path": "innocent.txt" }));
            assert!(sym_res.is_error);
            assert!(
                sym_res
                    .content
                    .contains("sensitive path outside project root")
            );
            let sym_tag = expand_file_tags(&proj, "Revisa @innocent.txt.");
            assert!(!sym_tag.contains("OPENSSH_PRIVATE_KEY"));
        }

        // 5. Punctuation-delimited tags attach cleanly while emails and prose contractions stay ignored.
        let punct_prompt = format!(
            "Revisa (@'docs/Informe anual.csv', '{}') y user@example.com don't/won't.",
            csv_accent.display()
        );
        let punct_out = expand_file_tags(&proj, &punct_prompt);
        assert!(punct_out.contains("mes,clics"));
        assert!(punct_out.contains("fecha,indexadas"));
        assert!(!punct_out.contains("example.com\">\n"));

        // 6. Total byte cap keeps XML-amplified attachments far below MAX_SESSION_RECORD_BYTES
        //    and ignores non-existent prose quotes when reporting omitted attachment count.
        let xml_heavy = "<row a=\"1\" b=\"2\">&amp;</row>\n".repeat(1_200); // ~36 KiB raw -> ~80+ KiB escaped
        for i in 1..=5 {
            fs::write(proj.join(format!("heavy-{i}.xml")), &xml_heavy).unwrap();
        }
        let heavy_prompt = "Check @heavy-1.xml, @heavy-2.xml, @heavy-3.xml, @heavy-4.xml, @heavy-5.xml and 'DD/MM/YYYY'.";
        let heavy_out = expand_file_tags(&proj, heavy_prompt);
        assert!(heavy_out.len() < FILE_TAG_TOTAL_CAP_BYTES + 2048);
        assert!(heavy_out.contains("160 KiB cap"));
        assert!(!heavy_out.contains("DD/MM/YYYY\">"));

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn read_file_and_grep_protect_dotenv_without_approval_and_allow_example() {
        let ns = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!("selt-env-read-{}-{ns}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join(".env"), "STRIPE_KEY=sk_live_secret_value_12345\n").unwrap();
        fs::write(dir.join(".env.example"), "STRIPE_KEY=your_key_here\n").unwrap();

        let ctx = ToolContext {
            cwd: dir.clone(),
            allow_paths: std::collections::BTreeSet::new(),
            protected_paths: std::collections::BTreeSet::new(),
            skills: Vec::new(),
            permission_mode: AgentPermissionMode::Ask,
            permission_rules: Default::default(),
            cancel: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
            approve_bash: None, // Fail-closed when no approver callback is wired!
            subagent_claims_ctx: None,
            sessions_root: None,
            current_session_id: None,
            provider: None,
            worldline_candidate: false,
            project_key: None,
            memory_root: None,
        };

        let env_res = run_read_file(&ctx, &serde_json::json!({ "path": ".env" }));
        assert!(env_res.is_error);
        assert!(!env_res.content.contains("sk_live_secret_value_12345"));
        assert!(env_res.content.contains("capture_env"));

        let example_res = run_read_file(&ctx, &serde_json::json!({ "path": ".env.example" }));
        assert!(!example_res.is_error);
        assert!(example_res.content.contains("your_key_here"));

        let grep_res = run_grep(&ctx, &serde_json::json!({ "pattern": "sk_live_secret" }));
        assert!(!grep_res.content.contains("sk_live_secret_value_12345"));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn grep_and_glob_skip_git_match_nested_basename_glob_and_read_file_reports_oob() {
        let ns = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!("selt-grep-fix-{}-{ns}", std::process::id()));
        fs::create_dir_all(dir.join(".git/objects")).unwrap();
        fs::create_dir_all(dir.join("src/nested")).unwrap();
        fs::write(dir.join(".git/objects/fake.rs"), "NEEDLE_TOKEN\n").unwrap();
        let mut many_hits = String::new();
        for i in 1..=70 {
            many_hits.push_str(&format!("NEEDLE_TOKEN line {i}\n"));
        }
        fs::write(dir.join("src/nested/deep.rs"), &many_hits).unwrap();
        fs::write(dir.join("src/nested/other.txt"), "NEEDLE_TOKEN in txt\n").unwrap();

        let ctx = ToolContext {
            cwd: dir.clone(),
            allow_paths: std::collections::BTreeSet::new(),
            protected_paths: std::collections::BTreeSet::new(),
            skills: Vec::new(),
            permission_mode: AgentPermissionMode::Always,
            permission_rules: Default::default(),
            cancel: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
            approve_bash: None,
            subagent_claims_ctx: None,
            sessions_root: None,
            current_session_id: None,
            provider: None,
            worldline_candidate: false,
            project_key: None,
            memory_root: None,
        };

        // `glob: "*.rs"` matches nested `src/nested/deep.rs`, skips `.git/`, and caps at 20 hits.
        let grep_res = run_grep(
            &ctx,
            &serde_json::json!({ "pattern": "NEEDLE_TOKEN", "glob": "*.rs" }),
        );
        assert!(!grep_res.is_error, "{}", grep_res.content);
        assert!(grep_res.content.contains("src/nested/deep.rs:1:"));
        assert!(grep_res.content.contains("src/nested/deep.rs:20:"));
        assert!(!grep_res.content.contains("src/nested/deep.rs:21:"));
        assert!(grep_res.content.contains("per-file cap of 20 hits reached"));
        assert!(!grep_res.content.contains(".git/"));
        assert!(!grep_res.content.contains("other.txt"));

        // Direct explicit-file grep lifts the per-file cap to 64 hits.
        let direct_res = run_grep(
            &ctx,
            &serde_json::json!({ "pattern": "NEEDLE_TOKEN", "path": "src/nested/deep.rs" }),
        );
        assert!(!direct_res.is_error, "{}", direct_res.content);
        assert!(direct_res.content.contains("src/nested/deep.rs:64:"));
        assert!(!direct_res.content.contains("src/nested/deep.rs:65:"));
        assert!(
            direct_res
                .content
                .contains("per-file cap of 64 hits reached")
        );

        // `glob` skips `.git/`.
        let glob_res = run_glob(&ctx, &serde_json::json!({ "pattern": "**/*.rs" }));
        assert!(glob_res.content.contains("src/nested/deep.rs"));
        assert!(!glob_res.content.contains(".git/"));

        // `read_file` out-of-range `start_line` returns diagnostic with actual line count.
        let oob = run_read_file(
            &ctx,
            &serde_json::json!({ "path": "src/nested/deep.rs", "start_line": 999 }),
        );
        assert!(oob.is_error);
        assert!(oob.content.contains("out of range"));
        assert!(oob.content.contains("70 lines"));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn read_file_deduplicates_path_rules_across_parallel_reads_and_avoids_repeat_spam() {
        let ns = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!("selt-rf-rules-{}-{ns}", std::process::id()));
        fs::create_dir_all(dir.join("src")).unwrap();
        let skill_dir = dir.join(".agents/skills/rust-rule");
        fs::create_dir_all(&skill_dir).unwrap();
        let skill_file = skill_dir.join("SKILL.md");
        let rule_body = format!(
            "---\nname: rust-rule\npaths: [\"src/**/*.rs\"]\n---\nRULE_MARKER_{}",
            "R".repeat(5_000)
        );
        fs::write(&skill_file, &rule_body).unwrap();
        for i in 1..=6 {
            fs::write(
                dir.join(format!("src/f{i}.rs")),
                format!("// file {i}\n{}", "a".repeat(3_000)),
            )
            .unwrap();
        }
        let skills = crate::skills::scan_skills(&[dir.join(".agents/skills")]).skills;
        let ctx = ToolContext {
            cwd: dir.clone(),
            allow_paths: std::collections::BTreeSet::new(),
            protected_paths: std::collections::BTreeSet::new(),
            skills,
            permission_mode: AgentPermissionMode::Always,
            permission_rules: Default::default(),
            cancel: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
            approve_bash: None,
            subagent_claims_ctx: None,
            sessions_root: None,
            current_session_id: Some(format!("sess-dedup-{ns}")),
            provider: None,
            worldline_candidate: false,
            project_key: None,
            memory_root: None,
        };

        let results: Vec<ToolExecResult> = std::thread::scope(|s| {
            let handles: Vec<_> = (1..=6)
                .map(|i| {
                    let ctx_ref = &ctx;
                    s.spawn(move || {
                        run_read_file(
                            ctx_ref,
                            &serde_json::json!({ "path": format!("src/f{i}.rs") }),
                        )
                    })
                })
                .collect();
            handles.into_iter().map(|h| h.join().unwrap()).collect()
        });
        for res in &results {
            assert!(!res.is_error);
        }
        let rule_count: usize = results
            .iter()
            .map(|r| r.content.matches("<path_rule ").count())
            .sum();
        assert_eq!(rule_count, 1);
        assert!(results.iter().any(|r| r.content.contains("RULE_MARKER_")));

        // Second read in the same session does not re-spam the identical 5 KB rule.
        let second = run_read_file(&ctx, &serde_json::json!({ "path": "src/f1.rs" }));
        assert!(!second.is_error);
        assert!(!second.content.contains("<path_rule "));

        // Clearing injected rules allows re-attachment (e.g. after /clear).
        clear_injected_path_rules(ctx.current_session_id.as_deref(), Some(&dir));
        let third = run_read_file(&ctx, &serde_json::json!({ "path": "src/f1.rs" }));
        assert_eq!(third.content.matches("<path_rule ").count(), 1);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn read_files_reads_batch_deduplicates_rules_and_honors_batch_cap() {
        let ns = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!("selt-rfs-batch-{}-{ns}", std::process::id()));
        fs::create_dir_all(dir.join("src")).unwrap();
        fs::create_dir_all(dir.join("dir_sample")).unwrap();
        fs::create_dir_all(dir.join("big")).unwrap();
        fs::write(dir.join("dir_sample/a.txt"), "hello\n").unwrap();
        let skill_dir = dir.join(".agents/skills/rust-rule");
        fs::create_dir_all(&skill_dir).unwrap();
        fs::write(
            skill_dir.join("SKILL.md"),
            format!(
                "---\nname: rust-rule\npaths: [\"src/**/*.rs\"]\n---\nBATCH_RULE_{}",
                "R".repeat(5_000)
            ),
        )
        .unwrap();
        // 5 x ~10 KiB = ~50 KiB > 40 KiB single-file cap, under 160 KiB batch cap.
        for i in 1..=5 {
            fs::write(
                dir.join(format!("src/f{i}.rs")),
                format!("// file {i}\n{}", "a".repeat(10_000)),
            )
            .unwrap();
        }
        // 6 x 35 KiB = 210 KiB > 160 KiB batch cap.
        for i in 1..=6 {
            fs::write(dir.join(format!("big/b{i}.txt")), "b".repeat(35_000)).unwrap();
        }
        let skills = crate::skills::scan_skills(&[dir.join(".agents/skills")]).skills;
        let ctx = ToolContext {
            cwd: dir.clone(),
            allow_paths: std::collections::BTreeSet::new(),
            protected_paths: std::collections::BTreeSet::new(),
            skills,
            permission_mode: AgentPermissionMode::Always,
            permission_rules: Default::default(),
            cancel: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
            approve_bash: None,
            subagent_claims_ctx: None,
            sessions_root: None,
            current_session_id: Some(format!("sess-rfs-batch-{ns}")),
            provider: None,
            worldline_candidate: false,
            project_key: None,
            memory_root: None,
        };

        let missing_err = run_read_files(&ctx, &serde_json::json!({}));
        assert!(missing_err.is_error);
        assert_eq!(missing_err.content, "error: read_files.paths is required");

        let empty_err = run_read_files(&ctx, &serde_json::json!({ "paths": [] }));
        assert!(empty_err.is_error);
        assert_eq!(empty_err.content, "error: read_files.paths is required");

        let all_missing = run_read_files(
            &ctx,
            &serde_json::json!({ "paths": ["nope1.rs", "nope2.rs"] }),
        );
        assert!(all_missing.is_error);
        assert!(all_missing.executed);

        // Secret refusal when no files succeed marks result as refused (executed = false).
        fs::write(dir.join(".env"), "API_KEY=secret\n").unwrap();
        let ask_ctx = ToolContext {
            cwd: dir.clone(),
            allow_paths: std::collections::BTreeSet::new(),
            protected_paths: std::collections::BTreeSet::new(),
            skills: Vec::new(),
            permission_mode: AgentPermissionMode::Ask,
            permission_rules: Default::default(),
            cancel: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
            approve_bash: None,
            subagent_claims_ctx: None,
            sessions_root: None,
            current_session_id: None,
            provider: None,
            worldline_candidate: false,
            project_key: None,
            memory_root: None,
        };
        let refused = run_read_files(&ask_ctx, &serde_json::json!({ "paths": [".env"] }));
        assert!(refused.is_error);
        assert!(!refused.executed);

        // Duplicate paths within one call are deduplicated before emitting sections.
        let batch = run_read_files(
            &ctx,
            &serde_json::json!({
                "paths": ["src/f1.rs", "./src/f1.rs", "src/f2.rs", "src/f3.rs", "src/f4.rs", "src/f5.rs", "dir_sample", "missing.rs"]
            }),
        );
        assert!(!batch.is_error);
        assert_eq!(batch.content.matches("// file 1").count(), 1);
        for i in 1..=5 {
            assert!(batch.content.contains(&format!("=== src/f{i}.rs ===")));
        }
        assert!(batch.content.contains("a.txt"));
        assert!(batch.content.contains("=== missing.rs ==="));
        assert!(batch.content.contains("error:"));
        assert_eq!(batch.content.matches("<path_rule ").count(), 1);
        assert!(batch.content.contains("BATCH_RULE_"));

        let capped = run_read_files(
            &ctx,
            &serde_json::json!({
                "paths": ["big/b1.txt", "big/b2.txt", "big/b3.txt", "big/b4.txt", "big/b5.txt", "big/b6.txt"]
            }),
        );
        assert!(!capped.is_error);
        assert!(capped.content.contains("=== big/b1.txt ==="));
        assert!(
            capped
                .content
                .contains("...[omitted due to batch cap — read with read_file:")
        );
        assert!(capped.content.contains("big/b6.txt"));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn read_files_supports_per_file_line_ranges_multi_slices_and_mixed_inputs() {
        let ns = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!("selt-rfs-ranges-{}-{ns}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let lines_a: String = (1..=30).map(|i| format!("a_line_{i}\n")).collect();
        let lines_b: String = (1..=20).map(|i| format!("b_line_{i}\n")).collect();
        fs::write(dir.join("a.txt"), lines_a).unwrap();
        fs::write(dir.join("b.txt"), lines_b).unwrap();
        fs::write(dir.join("whole.txt"), "whole_body\n").unwrap();
        fs::write(dir.join(".env"), "SECRET_1=a\nSECRET_2=b\nSECRET_3=c\n").unwrap();

        let ctx = ToolContext {
            cwd: dir.clone(),
            allow_paths: std::collections::BTreeSet::new(),
            protected_paths: std::collections::BTreeSet::new(),
            skills: Vec::new(),
            permission_mode: AgentPermissionMode::Always,
            permission_rules: Default::default(),
            cancel: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
            approve_bash: None,
            subagent_claims_ctx: None,
            sessions_root: None,
            current_session_id: None,
            provider: None,
            worldline_candidate: false,
            project_key: None,
            memory_root: None,
        };

        // Multiple line ranges of the same file + another ranged file + whole file in `paths`.
        let res = run_read_files(
            &ctx,
            &serde_json::json!({
                "paths": ["whole.txt"],
                "files": [
                    { "path": "a.txt", "start_line": 2, "end_line": 4 },
                    { "path": "a.txt", "start_line": 2, "end_line": 4 },
                    { "path": "a.txt", "start_line": 25, "end_line": 27 },
                    { "path": "b.txt", "start_line": 10, "end_line": 12 }
                ]
            }),
        );
        assert!(!res.is_error, "unexpected error: {}", res.content);
        assert!(res.content.contains("whole_body"));
        assert_eq!(res.content.matches("a_line_2\n").count(), 1);
        assert!(res.content.contains("a_line_4\n"));
        assert!(!res.content.contains("a_line_5\n"));
        assert!(res.content.contains("a_line_25\n"));
        assert!(res.content.contains("a_line_27\n"));
        assert!(res.content.contains("b_line_10\n"));
        assert!(res.content.contains("b_line_12\n"));
        assert!(!res.content.contains("b_line_13\n"));
        assert_eq!(
            res.repro.as_deref(),
            Some("read_files whole.txt a.txt:2-4 a.txt:2-4 a.txt:25-27 b.txt:10-12")
        );

        // Combining offset with start_line returns a section error without crashing the batch.
        let mixed_err = run_read_files(
            &ctx,
            &serde_json::json!({
                "files": [
                    { "path": "a.txt", "start_line": 1, "offset": 5 },
                    { "path": "b.txt", "start_line": 1, "end_line": 2 }
                ]
            }),
        );
        assert!(!mixed_err.is_error);
        assert!(
            mixed_err
                .content
                .contains("cannot combine offset with start_line/end_line")
        );
        assert!(mixed_err.content.contains("b_line_1"));

        // Secret gate caches approval per canonical file so two ranges prompt only once.
        let prompts = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let prompts_clone = prompts.clone();
        let ask_ctx = ToolContext {
            cwd: dir.clone(),
            allow_paths: std::collections::BTreeSet::new(),
            protected_paths: std::collections::BTreeSet::new(),
            skills: Vec::new(),
            permission_mode: AgentPermissionMode::Ask,
            permission_rules: Default::default(),
            cancel: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
            approve_bash: Some(std::sync::Arc::new(move |_, _| {
                prompts_clone.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                true
            })),
            subagent_claims_ctx: None,
            sessions_root: None,
            current_session_id: None,
            provider: None,
            worldline_candidate: false,
            project_key: None,
            memory_root: None,
        };
        let secret_res = run_read_files(
            &ask_ctx,
            &serde_json::json!({
                "files": [
                    { "path": ".env", "start_line": 1, "end_line": 1 },
                    { "path": ".env", "start_line": 3, "end_line": 3 }
                ]
            }),
        );
        assert!(!secret_res.is_error);
        assert!(secret_res.content.contains("SECRET_1=a"));
        assert!(secret_res.content.contains("SECRET_3=c"));
        assert_eq!(prompts.load(std::sync::atomic::Ordering::Relaxed), 1);

        // Multi-entry `files` with open-ended `start_line` caps each slice to a non-overlapping
        // default window so later entries are not dropped by the batch cap.
        let big_lines: String = (1..=400).map(|i| format!("big_line_{i}\n")).collect();
        fs::write(dir.join("big.txt"), big_lines).unwrap();
        let windowed = run_read_files(
            &ctx,
            &serde_json::json!({
                "files": [
                    { "path": "big.txt", "start_line": 10 },
                    { "path": "big.txt", "start_line": 60 },
                    { "path": "big.txt", "start_line": 220 }
                ]
            }),
        );
        assert!(!windowed.is_error, "{}", windowed.content);
        assert!(windowed.content.contains("big.txt lines 10-59\n"));
        assert!(windowed.content.contains("big.txt lines 60-209\n"));
        assert!(windowed.content.contains("big.txt lines 220-369\n"));
        assert_eq!(windowed.content.matches("big_line_60\n").count(), 1);
        assert!(windowed.content.contains("batch slice defaulted to 10-59"));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn run_grep_supports_negation_globs() {
        let ns = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!("selt-grep-neg-{}-{ns}", std::process::id()));
        fs::create_dir_all(dir.join("src")).unwrap();
        fs::create_dir_all(dir.join("vendor")).unwrap();
        fs::write(dir.join("Cargo.lock"), "NEEDLE_NEG\n").unwrap();
        fs::write(dir.join("src/main.rs"), "NEEDLE_NEG\n").unwrap();
        fs::write(dir.join("vendor/lib.rs"), "NEEDLE_NEG\n").unwrap();

        let ctx = ToolContext {
            cwd: dir.clone(),
            allow_paths: std::collections::BTreeSet::new(),
            protected_paths: std::collections::BTreeSet::new(),
            skills: Vec::new(),
            permission_mode: AgentPermissionMode::Always,
            permission_rules: Default::default(),
            cancel: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
            approve_bash: None,
            subagent_claims_ctx: None,
            sessions_root: None,
            current_session_id: None,
            provider: None,
            worldline_candidate: false,
            project_key: None,
            memory_root: None,
        };

        let no_lock = run_grep(
            &ctx,
            &serde_json::json!({ "pattern": "NEEDLE_NEG", "glob": "!*.lock" }),
        );
        assert!(!no_lock.is_error, "{}", no_lock.content);
        assert!(no_lock.content.contains("src/main.rs:1:"));
        assert!(no_lock.content.contains("vendor/lib.rs:1:"));
        assert!(!no_lock.content.contains("Cargo.lock"));

        let no_vendor = run_grep(
            &ctx,
            &serde_json::json!({ "pattern": "NEEDLE_NEG", "glob": "!vendor/**" }),
        );
        assert!(!no_vendor.is_error, "{}", no_vendor.content);
        assert!(no_vendor.content.contains("src/main.rs:1:"));
        assert!(no_vendor.content.contains("Cargo.lock:1:"));
        assert!(!no_vendor.content.contains("vendor/lib.rs"));

        let empty_neg = run_grep(
            &ctx,
            &serde_json::json!({ "pattern": "NEEDLE_NEG", "glob": "!" }),
        );
        assert!(empty_neg.is_error);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn selt_internal_paths_are_blocked_even_inside_workspace_root() {
        let base = std::env::temp_dir().join(format!(
            "selt-internal-block-{}",
            uuid::Uuid::new_v4().simple()
        ));
        let dir = base.join(".selt");
        let rel_files = [
            "cli-control.json",
            "auth.json",
            "mcp-auth.json",
            "secrets/key.txt",
            "cef-profiles/default/Cookies",
            "preview-profiles/p1/state",
            "preview-shots/shot.png",
            "selt-preview/data",
            "selt-preview-profiles/p2/data",
        ];
        for rel in rel_files {
            let p = dir.join(rel);
            fs::create_dir_all(p.parent().unwrap()).unwrap();
            fs::write(&p, "sensitive").unwrap();
        }
        let ok_file = dir.join("README.md");
        fs::write(&ok_file, "hello").unwrap();

        let root = fs::canonicalize(&dir).unwrap();
        let ctx = ToolContext {
            cwd: dir.clone(),
            allow_paths: std::collections::BTreeSet::from([fs::canonicalize(
                dir.join("auth.json"),
            )
            .unwrap()]),
            protected_paths: std::collections::BTreeSet::new(),
            skills: Vec::new(),
            permission_mode: AgentPermissionMode::Always,
            permission_rules: Default::default(),
            cancel: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
            approve_bash: None,
            subagent_claims_ctx: None,
            sessions_root: None,
            current_session_id: None,
            provider: None,
            worldline_candidate: false,
            project_key: None,
            memory_root: None,
        };

        for rel in rel_files {
            assert!(
                resolve_read_path(&ctx, rel).is_err(),
                "resolve_read_path should block {rel} inside root"
            );
            assert!(
                confine_write_path(&ctx, rel).is_err(),
                "confine_write_path should block {rel} inside root"
            );
            assert!(
                resolve_attachable_tag(&root, rel, true).is_none(),
                "resolve_attachable_tag should block {rel} inside root"
            );
        }
        let grep_sensitive = run_grep(&ctx, &serde_json::json!({ "pattern": "sensitive" }));
        assert!(
            grep_sensitive.content.starts_with(GREP_NO_MATCHES_PREFIX),
            "grep leaked internal files: {}",
            grep_sensitive.content
        );
        let grep_ok = run_grep(&ctx, &serde_json::json!({ "pattern": "hello" }));
        assert!(grep_ok.content.contains("README.md"));
        let glob_all = run_glob(&ctx, &serde_json::json!({ "pattern": "**/*" }));
        assert_eq!(glob_all.content.trim(), "README.md");

        assert!(resolve_read_path(&ctx, "README.md").is_ok());
        assert!(resolve_attachable_tag(&root, "README.md", true).is_some());

        let _ = fs::remove_dir_all(&base);
    }

    #[cfg(unix)]
    #[test]
    fn confine_write_path_blocks_in_repo_symlinks_to_sensitive_targets() {
        use std::os::unix::fs::symlink;

        let dir = std::env::temp_dir().join(format!(
            "selt-symlink-write-{}",
            uuid::Uuid::new_v4().simple()
        ));
        fs::create_dir_all(dir.join(".git/hooks")).unwrap();
        fs::create_dir_all(dir.join("sub")).unwrap();
        fs::write(dir.join(".env"), "SECRET=1\n").unwrap();
        fs::write(dir.join("sub/.netrc"), "machine x\n").unwrap();

        symlink(dir.join(".git/hooks"), dir.join("hooks_link")).unwrap();
        symlink(dir.join(".env"), dir.join("env_link")).unwrap();
        symlink(dir.join("sub/.netrc"), dir.join("sub_netrc_link")).unwrap();
        // Dangling symlink pointing to an `.env` file that does not exist yet.
        symlink(dir.join("sub/.env"), dir.join("dangling_env_link")).unwrap();

        let ctx = ToolContext {
            cwd: dir.clone(),
            allow_paths: std::collections::BTreeSet::new(),
            protected_paths: std::collections::BTreeSet::new(),
            skills: Vec::new(),
            permission_mode: AgentPermissionMode::Always,
            permission_rules: Default::default(),
            cancel: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
            approve_bash: None,
            subagent_claims_ctx: None,
            sessions_root: None,
            current_session_id: None,
            provider: None,
            worldline_candidate: false,
            project_key: None,
            memory_root: None,
        };

        for rel in [
            ".",
            "sub",
            "hooks_link/pre-commit",
            "env_link",
            "sub_netrc_link",
            "dangling_env_link",
        ] {
            assert!(
                confine_write_path(&ctx, rel).is_err(),
                "expected confine_write_path to reject {rel}"
            );
        }

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn read_bounded_text_crlf_heavy_file_emits_truncation_marker_without_mid_line_chop() {
        let dir = std::env::temp_dir().join(format!(
            "selt-read-crlf-cap-{}",
            uuid::Uuid::new_v4().simple()
        ));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("big_crlf.txt");
        let mut payload = String::with_capacity(48_000);
        for i in 0..4_000 {
            payload.push_str(&format!("{i:010}\r\n"));
        }
        fs::write(&path, payload).unwrap();
        let canon = fs::canonicalize(&path).unwrap();

        let out =
            read_bounded_text("big_crlf.txt", &canon, Some(1), Some(4_000), None, false).unwrap();
        assert!(
            out.contains("...[truncated — refine start_line/end_line]"),
            "expected truncation marker on 4000-line CRLF file"
        );
        // Every emitted line before the marker must be complete (10 ASCII digits).
        for line in out.lines().skip(1) {
            if line.starts_with("...[truncated") {
                break;
            }
            assert_eq!(line.len(), 10, "unexpected partial line: {line:?}");
        }

        // Line-numbered mode prefixes every emitted line with 1-based `<line>\t`.
        let numbered =
            read_bounded_text("big_crlf.txt", &canon, Some(10), Some(12), None, true).unwrap();
        assert!(
            numbered.starts_with("big_crlf.txt lines 10-12\n10\t0000000009\n11\t0000000010\n"),
            "unexpected numbered slice: {numbered:?}"
        );
        let whole_num = read_bounded_text("big_crlf.txt", &canon, None, None, None, true).unwrap();
        assert!(whole_num.starts_with("1\t0000000000\n2\t0000000001\n"));
        assert!(whole_num.contains("continue with start_line="));

        // Batch `read_files` mixing a file and a sibling directory must still inject
        // `<directory_instructions>` from the directory's `AGENTS.md`.
        fs::write(dir.join("a.txt"), "hello\n").unwrap();
        fs::create_dir_all(dir.join("dashboard")).unwrap();
        fs::write(dir.join("dashboard/AGENTS.md"), "DASHBOARD_RULE_TOKEN\n").unwrap();
        let ctx = ToolContext {
            cwd: dir.clone(),
            allow_paths: std::collections::BTreeSet::new(),
            protected_paths: std::collections::BTreeSet::new(),
            skills: Vec::new(),
            permission_mode: AgentPermissionMode::Always,
            permission_rules: Default::default(),
            cancel: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
            approve_bash: None,
            subagent_claims_ctx: None,
            sessions_root: None,
            current_session_id: Some(format!("sess-dir-batch-{}", uuid::Uuid::new_v4().simple())),
            provider: None,
            worldline_candidate: false,
            project_key: None,
            memory_root: None,
        };
        let batch = run_read_files(
            &ctx,
            &serde_json::json!({ "paths": ["a.txt", "dashboard"] }),
        );
        assert!(
            batch.content.contains("DASHBOARD_RULE_TOKEN"),
            "expected dashboard/AGENTS.md in mixed file+dir read_files batch: {}",
            batch.content
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn mutable_path_policy_blocks_selt_state_and_config_dirs() {
        let base = std::env::temp_dir().join(format!(
            "selt-state-write-block-{}",
            uuid::Uuid::new_v4().simple()
        ));
        let proj = base.join("proj");
        let ext_ok = base.join("notes/ok.md");
        let ext_mcp = base.join(".selt/agent/mcp.json");
        let ext_prefs = base.join(".selt/app/preferences.json");
        let proj_perms = proj.join(".selt/permissions.json");
        fs::create_dir_all(&proj).unwrap();
        fs::create_dir_all(ext_ok.parent().unwrap()).unwrap();
        fs::create_dir_all(ext_mcp.parent().unwrap()).unwrap();
        fs::create_dir_all(ext_prefs.parent().unwrap()).unwrap();
        fs::create_dir_all(proj_perms.parent().unwrap()).unwrap();

        let ctx = ToolContext {
            cwd: proj.clone(),
            allow_paths: std::collections::BTreeSet::new(),
            protected_paths: std::collections::BTreeSet::new(),
            skills: Vec::new(),
            permission_mode: AgentPermissionMode::Always,
            permission_rules: Default::default(),
            cancel: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
            approve_bash: None,
            subagent_claims_ctx: None,
            sessions_root: None,
            current_session_id: None,
            provider: None,
            worldline_candidate: false,
            project_key: None,
            memory_root: None,
        };

        assert!(confine_write_path(&ctx, &ext_ok.to_string_lossy()).is_ok());
        for blocked in [
            ext_mcp.to_string_lossy().into_owned(),
            ext_prefs.to_string_lossy().into_owned(),
            proj_perms.to_string_lossy().into_owned(),
            ".selt/permissions.json".to_string(),
        ] {
            let err = confine_write_path(&ctx, &blocked).unwrap_err();
            assert!(
                err.contains("protected Selt internal path"),
                "expected Selt state block for {blocked}, got: {err}"
            );
        }

        let _ = fs::remove_dir_all(&base);
    }
}
