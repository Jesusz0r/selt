//! Filesystem tools (`read_file`, `read_files`, `edit`, `write_file`, `grep`, `glob`).
//! Writes, edits, `grep`, `glob`, and Worldline candidates are strictly confined to `cwd`;
//! non-Worldline reads may access external files/directories except hard-blocked sensitive paths.

use std::collections::{HashMap, HashSet};
use std::ffi::OsStr;
use std::fs::{self, File};
use std::io::{BufRead, BufReader, Read as _, Seek as _, SeekFrom};
use std::path::{Component, Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use globset::GlobBuilder;
use ignore::WalkBuilder;
use regex::Regex;
use selt_shared::permissions::AgentPermissionMode;
use serde_json::Value;

use crate::permissions::{
    is_blocked_external_read_path, is_blocked_selt_internal_path, is_secret_credential_read_path,
    is_sensitive_path,
};
use crate::skills::{
    ATTACHED_RULES_CAP_BYTES, FileStamp, file_freshness_stamp, is_under_root, is_valid_path_rule,
    match_path_rules,
};
use crate::stall::GREP_NO_MATCHES_PREFIX;
use crate::subagents::claims::subagent_mutation_block;
use crate::tools::{ToolContext, ToolExecResult};

pub use crate::tools::fs_edit::{apply_atomic_edits, run_edit, run_write_file};

pub const READ_CAP_BYTES: usize = 40 * 1024;
pub const GREP_CAP_BYTES: usize = 64 * 1024;
pub const MAX_GREP_VISITS: usize = 2_000;
pub const FILE_TAG_ATTACH_CAP: usize = 8;
pub const FILE_TAG_TOTAL_CAP_BYTES: usize = 160 * 1024;
const MAX_GLOB_RESULTS: usize = 200;
const DIR_LIST_CAP: usize = 200;
const MAX_LINE_READ_FILE_BYTES: u64 = 4 * 1024 * 1024;
const MAX_GREP_FILE_BYTES: u64 = 2 * 1024 * 1024;
const GREP_MAX_HITS_PER_FILE: usize = 8;
const GREP_MAX_LINE_CHARS: usize = 240;
const SEARCH_WALL_BUDGET: Duration = Duration::from_secs(2);

fn lexical_normalize(base: &Path, raw: &str) -> Result<PathBuf, String> {
    let cand = if Path::new(raw).is_absolute() {
        PathBuf::from(raw)
    } else {
        base.join(raw)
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

fn expand_tilde_path(raw: &str) -> PathBuf {
    if raw == "~"
        && let Some(home) = std::env::var_os("HOME").filter(|h| !h.is_empty())
    {
        return PathBuf::from(home);
    }
    if let Some(rest) = raw.strip_prefix("~/")
        && let Some(home) = std::env::var_os("HOME").filter(|h| !h.is_empty())
    {
        return PathBuf::from(home).join(rest);
    }
    PathBuf::from(raw)
}

pub(super) fn resolve_read_path(
    ctx: &ToolContext,
    raw: &str,
) -> Result<(PathBuf, PathBuf), String> {
    let root = fs::canonicalize(&ctx.cwd).unwrap_or_else(|_| ctx.cwd.clone());
    let expanded = expand_tilde_path(raw);
    let joined = if expanded.is_absolute() {
        expanded
    } else {
        root.join(expanded)
    };
    let canon =
        fs::canonicalize(&joined).map_err(|e| format!("error: cannot resolve '{}': {e}", raw))?;
    if is_blocked_selt_internal_path(&canon) {
        if is_under_root(&canon, &root) || ctx.allow_paths.contains(&canon) {
            return Err(format!(
                "error: refused to read protected Selt internal path '{raw}'"
            ));
        }
        return Err(format!(
            "error: refused to read sensitive path outside project root '{raw}'"
        ));
    }
    if is_under_root(&canon, &root) || ctx.allow_paths.contains(&canon) {
        return Ok((root, canon));
    }
    if ctx.worldline_candidate {
        return Err(format!("error: path '{raw}' is outside project root"));
    }
    if is_blocked_external_read_path(&canon) {
        return Err(format!(
            "error: refused to read sensitive path outside project root '{raw}'"
        ));
    }
    Ok((root, canon))
}

pub(super) fn confine_existing_path(
    ctx: &ToolContext,
    raw: &str,
    allow_read_allowlist: bool,
) -> Result<(PathBuf, PathBuf), String> {
    let root = fs::canonicalize(&ctx.cwd).unwrap_or_else(|_| ctx.cwd.clone());
    let joined = if Path::new(raw).is_absolute() {
        PathBuf::from(raw)
    } else {
        root.join(raw)
    };
    let canon =
        fs::canonicalize(&joined).map_err(|e| format!("error: cannot resolve '{}': {e}", raw))?;
    if is_under_root(&canon, &root) {
        return Ok((root, canon));
    }
    if allow_read_allowlist && ctx.allow_paths.contains(&canon) {
        return Ok((root, canon));
    }
    Err(format!("error: path '{raw}' is outside project root"))
}

pub(super) fn confine_write_path(
    ctx: &ToolContext,
    raw: &str,
) -> Result<(PathBuf, PathBuf), String> {
    let root = fs::canonicalize(&ctx.cwd).unwrap_or_else(|_| ctx.cwd.clone());
    let norm = lexical_normalize(&root, raw)?;
    if !is_under_root(&norm, &root) {
        return Err(format!("error: write path '{raw}' is outside project root"));
    }
    if let Ok(rel) = norm.strip_prefix(&root)
        && is_sensitive_path(&rel.to_string_lossy())
    {
        return Err(format!(
            "error: refusing write to sensitive path '{}'",
            rel.display()
        ));
    }
    // Verify deepest existing ancestor canonicalizes inside project root (no symlink escape).
    let mut probe = norm.as_path();
    while !probe.exists() {
        let Some(parent) = probe.parent() else {
            break;
        };
        probe = parent;
    }
    if probe.exists() {
        let canon_probe = fs::canonicalize(probe)
            .map_err(|e| format!("error: cannot verify parent directory: {e}"))?;
        if !is_under_root(&canon_probe, &root) {
            return Err(format!(
                "error: write path '{raw}' escapes project root via symlink"
            ));
        }
    }
    if let Some((ref dir, ref tid, ref self_id)) = ctx.subagent_claims_ctx
        && let Some(err) = subagent_mutation_block(dir, tid, self_id.as_deref(), &ctx.cwd, &norm)
    {
        return Err(err);
    }
    Ok((root, norm))
}

type InjectedRulesKey = (Option<String>, PathBuf);
type InjectedRulesMap = HashMap<InjectedRulesKey, HashMap<PathBuf, Option<FileStamp>>>;

const MAX_TRACKED_RULE_SESSIONS: usize = 64;

fn injected_path_rules() -> &'static Mutex<InjectedRulesMap> {
    static MAP: OnceLock<Mutex<InjectedRulesMap>> = OnceLock::new();
    MAP.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Clear tracked per-session/per-root injected `<path_rule>` records (e.g. on `/clear` or new session).
pub fn clear_injected_path_rules(session_id: Option<&str>, project_root: Option<&Path>) {
    let Ok(mut guard) = injected_path_rules().lock() else {
        return;
    };
    match (session_id, project_root) {
        (None, None) => guard.clear(),
        (sid, root) => {
            let canon_root = root.map(|r| fs::canonicalize(r).unwrap_or_else(|_| r.to_path_buf()));
            guard.retain(|(k_sid, k_root), _| {
                let sid_matches = sid.is_none_or(|s| k_sid.as_deref() == Some(s));
                let root_matches = canon_root.as_ref().is_none_or(|r| k_root == r);
                !(sid_matches && root_matches)
            });
        }
    }
}

pub(super) fn attach_rule_bodies(
    ctx: &ToolContext,
    root: &Path,
    canon: &Path,
    output: &mut String,
) {
    attach_rule_bodies_for_files(ctx, root, &[canon], output);
}

fn attach_rule_bodies_for_files(
    ctx: &ToolContext,
    root: &Path,
    canon_files: &[&Path],
    output: &mut String,
) {
    if ctx.skills.is_empty() || canon_files.is_empty() {
        return;
    }
    let canon_root = fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
    let dedup_key = (ctx.current_session_id.clone(), canon_root);

    let mut seen_in_call: HashSet<PathBuf> = HashSet::new();
    let mut used_bytes = 0usize;
    let mut truncated = false;
    let mut omitted_paths: Vec<PathBuf> = Vec::new();
    let mut newly_emitted: Vec<(PathBuf, Option<FileStamp>)> = Vec::new();

    let already_injected: HashMap<PathBuf, Option<FileStamp>> = injected_path_rules()
        .lock()
        .ok()
        .and_then(|g| g.get(&dedup_key).cloned())
        .unwrap_or_default();

    for &canon in canon_files {
        let matched = match_path_rules(&ctx.skills, root, canon);
        for rule in matched.rules {
            if !seen_in_call.insert(rule.abs_path.clone()) {
                continue;
            }
            let stamp = file_freshness_stamp(&rule.abs_path);
            if already_injected.get(&rule.abs_path).copied() == Some(stamp) {
                continue;
            }
            if used_bytes + rule.content.len() > ATTACHED_RULES_CAP_BYTES {
                truncated = true;
                if !omitted_paths.contains(&rule.abs_path) {
                    omitted_paths.push(rule.abs_path);
                }
                continue;
            }
            used_bytes += rule.content.len();
            output.push_str(&format!(
                "\n\n<path_rule name=\"{}\" path=\"{}\">\n{}\n</path_rule>",
                rule.name,
                rule.abs_path.display(),
                rule.content.trim()
            ));
            newly_emitted.push((rule.abs_path, stamp));
        }
        if matched.truncated {
            for p in matched.omitted_paths {
                let stamp = file_freshness_stamp(&p);
                if already_injected.get(&p).copied() == Some(stamp) {
                    continue;
                }
                truncated = true;
                if !omitted_paths.contains(&p) {
                    omitted_paths.push(p);
                }
            }
        }
    }

    if !newly_emitted.is_empty()
        && let Ok(mut guard) = injected_path_rules().lock()
    {
        if guard.len() >= MAX_TRACKED_RULE_SESSIONS && !guard.contains_key(&dedup_key) {
            guard.clear();
        }
        let entry = guard.entry(dedup_key).or_default();
        for (path, stamp) in newly_emitted {
            entry.insert(path, stamp);
        }
    }

    if truncated && !omitted_paths.is_empty() {
        let paths: Vec<String> = omitted_paths
            .iter()
            .map(|p| p.display().to_string())
            .collect();
        output.push_str(&format!(
            "\n[path rules truncated at 8 KiB — read_file: {}]",
            paths.join(", ")
        ));
    }
}

fn read_bounded_text(
    display_path: &str,
    canon: &Path,
    start_line: Option<usize>,
    end_line: Option<usize>,
    offset: Option<usize>,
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
        names.sort_by(|a, b| a.as_bytes().cmp(b.as_bytes()));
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
        let mut bytes = Vec::new();
        file.by_ref()
            .take(MAX_LINE_READ_FILE_BYTES + 1)
            .read_to_end(&mut bytes)
            .map_err(|e| format!("error: cannot read '{}': {e}", canon.display()))?;
        if bytes.contains(&0) {
            return Err(format!("error: '{}' appears to be binary", canon.display()));
        }
        let text = String::from_utf8_lossy(&bytes);
        let lines: Vec<&str> = text.lines().collect();
        let total_lines = lines.len();
        if total_lines == 0 {
            return Ok(format!("{display_path} is empty (0 lines)"));
        }
        let start = start_line.unwrap_or(1).max(1);
        let end = end_line.unwrap_or(total_lines).min(total_lines);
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
        let mut out = format!("{display_path} lines {start}-{end}\n");
        for line in &lines[start - 1..end] {
            if out.len() + line.len() + 1 > READ_CAP_BYTES {
                out.push_str("...[truncated — refine start_line/end_line]");
                break;
            }
            out.push_str(line);
            out.push('\n');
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
    let mut slice = Vec::new();
    file.take((READ_CAP_BYTES + 1) as u64)
        .read_to_end(&mut slice)
        .map_err(|e| format!("error: cannot read '{}': {e}", canon.display()))?;
    if slice.contains(&0) {
        return Err(format!("error: '{}' appears to be binary", canon.display()));
    }
    if slice.len() <= READ_CAP_BYTES {
        return Ok(String::from_utf8_lossy(&slice).into_owned());
    }
    let mut cut = READ_CAP_BYTES;
    while cut > 0 && (slice[cut] & 0b1100_0000) == 0b1000_0000 {
        cut -= 1;
    }
    let next_off = start_off + cut as u64;
    let mut out = String::from_utf8_lossy(&slice[..cut]).into_owned();
    out.push_str(&format!(
        "\n...[truncated at {READ_CAP_BYTES} bytes — continue with offset={next_off}]"
    ));
    Ok(out)
}

fn gate_secret_read(ctx: &ToolContext, root: &Path, canon: &Path) -> Result<(), String> {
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
        return ToolExecResult::refused(e);
    }
    let mut text = match read_bounded_text(path, &canon, start_line, end_line, offset) {
        Ok(t) => t,
        Err(e) => return ToolExecResult::err(e),
    };
    attach_rule_bodies(ctx, &root, &canon, &mut text);
    let mut res = ToolExecResult::ok(text);
    res.touched_path = Some(canon.display().to_string());
    res.repro = Some(format!("read_file {path}"));
    res
}

pub fn run_read_files(ctx: &ToolContext, input: &Value) -> ToolExecResult {
    let Some(paths) = input.get("paths").and_then(Value::as_array) else {
        return ToolExecResult::err("error: read_files.paths is required");
    };
    let mut sections = Vec::new();
    let mut read_targets: Vec<(PathBuf, PathBuf)> = Vec::new();
    let mut total_bytes = 0usize;
    for item in paths {
        let Some(p) = item.as_str() else { continue };
        match resolve_read_path(ctx, p).and_then(|(root, canon)| {
            gate_secret_read(ctx, &root, &canon)?;
            let body = read_bounded_text(p, &canon, None, None, None)?;
            Ok((root, canon, body))
        }) {
            Ok((root, canon, body)) => {
                let sec = format!("=== {p} ===\n{body}");
                if total_bytes + sec.len() > READ_CAP_BYTES {
                    sections.push(format!("=== {p} ===\n...[omitted due to batch cap]"));
                    break;
                }
                total_bytes += sec.len();
                sections.push(sec);
                read_targets.push((root, canon));
            }
            Err(err) => sections.push(format!("=== {p} ===\n{err}")),
        }
    }
    let mut combined = sections.join("\n\n");
    if let Some((first_root, _)) = read_targets.first() {
        let canons: Vec<&Path> = read_targets.iter().map(|(_, c)| c.as_path()).collect();
        attach_rule_bodies_for_files(ctx, first_root, &canons, &mut combined);
    }
    ToolExecResult::ok(combined)
}

pub fn run_grep(ctx: &ToolContext, input: &Value) -> ToolExecResult {
    let pattern = input.get("pattern").and_then(Value::as_str).unwrap_or("");
    let sub_path = input.get("path").and_then(Value::as_str).unwrap_or(".");
    let glob_filter = input.get("glob").and_then(Value::as_str);

    let re = match Regex::new(pattern) {
        Ok(r) => r,
        Err(e) => return ToolExecResult::err(format!("error: invalid regex '{pattern}': {e}")),
    };
    let (glob_negated, glob_pattern) = match glob_filter {
        Some(g) => match g.strip_prefix('!') {
            Some(inner) => (true, Some(inner)),
            None => (false, Some(g)),
        },
        None => (false, None),
    };
    let glob_is_basename = glob_pattern.is_some_and(|g| !g.contains('/'));
    let matcher = if let Some(g) = glob_pattern {
        if !is_valid_path_rule(g) {
            return ToolExecResult::err("error: glob only supports * ** ?");
        }
        match GlobBuilder::new(g).literal_separator(true).build() {
            Ok(built) => Some(built.compile_matcher()),
            Err(e) => return ToolExecResult::err(format!("error: invalid glob: {e}")),
        }
    } else {
        None
    };

    let (root, search_root) = match confine_existing_path(ctx, sub_path, false) {
        Ok(pair) => pair,
        Err(e) => return ToolExecResult::err(e),
    };

    let started = Instant::now();
    let mut hits = Vec::new();
    let mut bytes_used = 0usize;
    let mut files_with_hits = 0usize;
    let mut truncated = false;
    let walker = WalkBuilder::new(&search_root)
        .hidden(false)
        .filter_entry(|e| e.depth() == 0 || e.file_name() != OsStr::new(".git"))
        .build();
    'walk: for (visits, entry) in walker.flatten().enumerate() {
        if visits >= MAX_GREP_VISITS || started.elapsed() >= SEARCH_WALL_BUDGET {
            truncated = true;
            break;
        }
        let p = entry.path();
        let Ok(meta) = fs::metadata(p) else {
            continue;
        };
        if !meta.is_file() || meta.len() > MAX_GREP_FILE_BYTES {
            continue;
        }
        let Ok(canon) = fs::canonicalize(p) else {
            continue;
        };
        if !is_under_root(&canon, &root) {
            continue;
        }
        let rel = canon
            .strip_prefix(&root)
            .map(|r| r.to_string_lossy().replace('\\', "/"))
            .unwrap_or_default();
        if ctx.permission_mode != AgentPermissionMode::Always
            && is_secret_credential_read_path(&rel)
        {
            continue;
        }
        if let Some(m) = &matcher {
            let target = if glob_is_basename {
                rel.rsplit('/').next().unwrap_or(&rel)
            } else {
                &rel
            };
            if m.is_match(target) == glob_negated {
                continue;
            }
        }
        let Ok(mut file) = File::open(&canon) else {
            continue;
        };
        let mut probe = [0u8; 512];
        let probe_n = file.read(&mut probe).unwrap_or(0);
        if probe[..probe_n].contains(&0) {
            continue;
        }
        if file.seek(SeekFrom::Start(0)).is_err() {
            continue;
        }
        let mut reader = BufReader::new(file);
        let mut line_buf = String::new();
        let mut line_no = 0usize;
        let mut file_hits = 0usize;
        loop {
            line_buf.clear();
            match reader.read_line(&mut line_buf) {
                Ok(0) | Err(_) => break,
                Ok(_) => {
                    line_no += 1;
                    let trimmed = line_buf.trim_end_matches(['\r', '\n']);
                    if re.is_match(trimmed) {
                        if file_hits == 0 {
                            files_with_hits += 1;
                        }
                        file_hits += 1;
                        let clipped: String = trimmed.chars().take(GREP_MAX_LINE_CHARS).collect();
                        let hit = format!("{rel}:{line_no}: {clipped}");
                        if bytes_used + hit.len() > GREP_CAP_BYTES {
                            truncated = true;
                            break 'walk;
                        }
                        bytes_used += hit.len() + 1;
                        hits.push(hit);
                        if file_hits >= GREP_MAX_HITS_PER_FILE {
                            break;
                        }
                    }
                }
            }
        }
    }

    if hits.is_empty() {
        let mut res = ToolExecResult::ok(GREP_NO_MATCHES_PREFIX);
        res.repro = Some(format!("grep {pattern}"));
        return res;
    }
    let mut header = format!("{} hits in {} files", hits.len(), files_with_hits);
    if truncated {
        header.push_str(" (truncated — narrow path or glob)");
    }
    let mut out = Vec::with_capacity(hits.len() + 1);
    out.push(header);
    out.extend(hits);
    let mut res = ToolExecResult::ok(out.join("\n"));
    res.repro = Some(format!("grep {pattern}"));
    res
}

fn literal_glob_prefix(pattern: &str) -> PathBuf {
    let mut prefix = PathBuf::new();
    for seg in pattern.split('/') {
        if seg.contains('*') || seg.contains('?') {
            break;
        }
        if !seg.is_empty() && seg != "." {
            prefix.push(seg);
        }
    }
    prefix
}

pub fn run_glob(ctx: &ToolContext, input: &Value) -> ToolExecResult {
    let pattern = input.get("pattern").and_then(Value::as_str).unwrap_or("");
    if !is_valid_path_rule(pattern) {
        return ToolExecResult::err("error: glob only supports * ** ?");
    }
    let matcher = match GlobBuilder::new(pattern).literal_separator(true).build() {
        Ok(g) => g.compile_matcher(),
        Err(e) => return ToolExecResult::err(format!("error: invalid glob: {e}")),
    };

    let sub_path = input.get("path").and_then(Value::as_str).unwrap_or(".");
    let (root, base_dir) = match confine_existing_path(ctx, sub_path, false) {
        Ok(pair) => pair,
        Err(e) => return ToolExecResult::err(e),
    };
    let prefix = literal_glob_prefix(pattern);
    let walk_start = if prefix.as_os_str().is_empty() {
        base_dir.clone()
    } else {
        let joined = base_dir.join(&prefix);
        if joined.exists() {
            joined
        } else {
            base_dir.clone()
        }
    };

    let started = Instant::now();
    let mut matched = Vec::new();
    for (visits, entry) in WalkBuilder::new(&walk_start)
        .hidden(false)
        .filter_entry(|e| e.depth() == 0 || e.file_name() != OsStr::new(".git"))
        .build()
        .flatten()
        .enumerate()
    {
        if visits >= MAX_GREP_VISITS || started.elapsed() >= SEARCH_WALL_BUDGET {
            break;
        }
        let p = entry.path();
        if !p.is_file() {
            continue;
        }
        let Ok(canon) = fs::canonicalize(p) else {
            continue;
        };
        if !is_under_root(&canon, &root) {
            continue;
        }
        let Ok(rel_base) = canon.strip_prefix(&base_dir) else {
            continue;
        };
        let rel_str = rel_base.to_string_lossy().replace('\\', "/");
        if matcher.is_match(&rel_str) {
            let rel_root = canon
                .strip_prefix(&root)
                .map(|r| r.to_string_lossy().replace('\\', "/"))
                .unwrap_or(rel_str);
            matched.push(rel_root);
            if matched.len() >= MAX_GLOB_RESULTS {
                break;
            }
        }
    }

    if matched.is_empty() {
        return ToolExecResult::ok(GREP_NO_MATCHES_PREFIX);
    }
    matched.sort();
    let mut res = ToolExecResult::ok(matched.join("\n"));
    res.repro = Some(format!("glob {pattern}"));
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

fn xml_escape(raw: &str) -> String {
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
    let expanded = expand_tilde_path(tag);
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
    let tags = parse_file_tags(prompt);
    if tags.is_empty() {
        return prompt.to_string();
    }
    let root = fs::canonicalize(cwd).unwrap_or_else(|_| cwd.to_path_buf());
    let mut chunks = Vec::new();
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
        let Ok(body) = read_bounded_text(tag, &canon, None, None, Some(0)) else {
            continue;
        };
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
    format!(
        "{prompt}\n\n<tagged-files>\n{}{omission}\n</tagged-files>",
        chunks.join("\n")
    )
}

#[cfg(test)]
mod tests {
    use super::*;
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
        };
        let rf = run_read_files(
            &ctx,
            &serde_json::json!({
                "paths": [
                    csv_accent.to_string_lossy(),
                    csv_space.to_string_lossy(),
                    downloads.to_string_lossy(),
                ]
            }),
        );
        assert!(!rf.is_error);
        assert!(rf.content.contains("fecha,indexadas"));
        assert!(rf.content.contains("motivo,urls"));
        assert!(rf.content.contains("Problemas críticos.csv"));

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

        // Writes outside project root remain strictly blocked.
        let write_out = run_write_file(
            &ctx,
            &serde_json::json!({
                "path": downloads.join("nope.txt").to_string_lossy(),
                "content": "blocked"
            }),
        );
        assert!(write_out.is_error);
        assert!(write_out.content.contains("outside project root"));

        // 3. Worldline candidates remain strictly jailed for external reads too.
        let mut wl_ctx = ctx.clone();
        wl_ctx.worldline_candidate = true;
        let wl_res = run_read_file(
            &wl_ctx,
            &serde_json::json!({ "path": csv_accent.to_string_lossy() }),
        );
        assert!(wl_res.is_error);
        assert!(wl_res.content.contains("outside project root"));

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
        for i in 1..=20 {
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
        };

        // `glob: "*.rs"` matches nested `src/nested/deep.rs`, skips `.git/`, and caps at 8 hits.
        let grep_res = run_grep(
            &ctx,
            &serde_json::json!({ "pattern": "NEEDLE_TOKEN", "glob": "*.rs" }),
        );
        assert!(!grep_res.is_error, "{}", grep_res.content);
        assert!(grep_res.content.contains("src/nested/deep.rs:1:"));
        assert!(grep_res.content.contains("src/nested/deep.rs:8:"));
        assert!(!grep_res.content.contains("src/nested/deep.rs:9:"));
        assert!(!grep_res.content.contains(".git/"));
        assert!(!grep_res.content.contains("other.txt"));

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
        assert!(oob.content.contains("20 lines"));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn read_files_deduplicates_path_rules_outside_cap_and_avoids_repeat_spam() {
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
        };

        let batch = run_read_files(
            &ctx,
            &serde_json::json!({ "paths": ["src/f1.rs", "src/f2.rs", "src/f3.rs", "src/f4.rs", "src/f5.rs", "src/f6.rs"] }),
        );
        assert!(!batch.is_error);
        // All 6 files (18 KB total) fit without being truncated by 6 x 5 KB rule duplication.
        assert!(batch.content.contains("=== src/f6.rs ==="));
        assert_eq!(batch.content.matches("<path_rule ").count(), 1);
        assert!(batch.content.contains("RULE_MARKER_"));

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
        };

        for rel in rel_files {
            assert!(
                resolve_read_path(&ctx, rel).is_err(),
                "resolve_read_path should block {rel} inside root"
            );
            assert!(
                resolve_attachable_tag(&root, rel, true).is_none(),
                "resolve_attachable_tag should block {rel} inside root"
            );
        }
        assert!(resolve_read_path(&ctx, "README.md").is_ok());
        assert!(resolve_attachable_tag(&root, "README.md", true).is_some());

        let _ = fs::remove_dir_all(&base);
    }
}
