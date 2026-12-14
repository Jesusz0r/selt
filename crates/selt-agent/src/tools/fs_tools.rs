//! Cwd-confined filesystem tools (`read_file`, `read_files`, `edit`, `write_file`, `grep`, `glob`).

use std::fs;
use std::path::{Component, Path, PathBuf};

use globset::GlobBuilder;
use ignore::WalkBuilder;
use regex::Regex;
use serde_json::Value;

use crate::permissions::is_sensitive_path;
use crate::skills::{is_under_root, is_valid_path_rule, match_path_rules};
use crate::stall::GREP_NO_MATCHES_PREFIX;
use crate::tools::{ToolContext, ToolExecResult};

pub const READ_CAP_BYTES: usize = 32 * 1024;
pub const GREP_CAP_BYTES: usize = 24 * 1024;
pub const MAX_GREP_VISITS: usize = 10_000;
const MAX_GLOB_RESULTS: usize = 250;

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

fn confine_existing_path(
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

fn confine_write_path(ctx: &ToolContext, raw: &str) -> Result<(PathBuf, PathBuf), String> {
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
    Ok((root, norm))
}

fn attach_rule_bodies(ctx: &ToolContext, root: &Path, canon: &Path, output: &mut String) {
    let matched = match_path_rules(&ctx.skills, root, canon);
    for rule in matched.rules {
        output.push_str(&format!(
            "\n\n<path_rule name=\"{}\" path=\"{}\">\n{}\n</path_rule>",
            rule.name,
            rule.abs_path.display(),
            rule.content.trim()
        ));
    }
    if matched.truncated {
        let paths: Vec<String> = matched
            .omitted_paths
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
    canon: &Path,
    start_line: Option<usize>,
    end_line: Option<usize>,
    offset: Option<usize>,
) -> Result<String, String> {
    if canon.is_dir() {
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
        return Ok(names.join("\n"));
    }

    let bytes =
        fs::read(canon).map_err(|e| format!("error: cannot read '{}': {e}", canon.display()))?;
    if bytes.contains(&0) {
        return Err(format!("error: '{}' appears to be binary", canon.display()));
    }
    let text = String::from_utf8_lossy(&bytes);

    if start_line.is_some() || end_line.is_some() {
        let lines: Vec<&str> = text.lines().collect();
        let start = start_line.unwrap_or(1).max(1);
        let end = end_line.unwrap_or(lines.len()).min(lines.len());
        if start > lines.len() || start > end {
            return Ok(String::new());
        }
        let mut out = String::new();
        for (i, line) in lines[start - 1..end].iter().enumerate() {
            let chunk = format!("{}: {}\n", start + i, line);
            if out.len() + chunk.len() > READ_CAP_BYTES {
                out.push_str("...[truncated — refine start_line/end_line]");
                break;
            }
            out.push_str(&chunk);
        }
        return Ok(out);
    }

    let start_off = offset.unwrap_or(0).min(bytes.len());
    let slice = &bytes[start_off..];
    if slice.len() <= READ_CAP_BYTES {
        return Ok(String::from_utf8_lossy(slice).into_owned());
    }
    let mut cut = READ_CAP_BYTES;
    while cut > 0 && (slice[cut] & 0b1100_0000) == 0b1000_0000 {
        cut -= 1;
    }
    let next_off = start_off + cut;
    let mut out = String::from_utf8_lossy(&slice[..cut]).into_owned();
    out.push_str(&format!(
        "\n...[truncated at {READ_CAP_BYTES} bytes — continue with offset={next_off}]"
    ));
    Ok(out)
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

    let (root, canon) = match confine_existing_path(ctx, path, true) {
        Ok(pair) => pair,
        Err(e) => return ToolExecResult::err(e),
    };
    let mut text = match read_bounded_text(&canon, start_line, end_line, offset) {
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
    let mut total_bytes = 0usize;
    for item in paths {
        let Some(p) = item.as_str() else { continue };
        match confine_existing_path(ctx, p, true).and_then(|(root, canon)| {
            let mut body = read_bounded_text(&canon, None, None, None)?;
            attach_rule_bodies(ctx, &root, &canon, &mut body);
            Ok(body)
        }) {
            Ok(body) => {
                let sec = format!("=== {p} ===\n{body}");
                if total_bytes + sec.len() > READ_CAP_BYTES {
                    sections.push(format!("=== {p} ===\n...[omitted due to batch cap]"));
                    break;
                }
                total_bytes += sec.len();
                sections.push(sec);
            }
            Err(err) => sections.push(format!("=== {p} ===\n{err}")),
        }
    }
    ToolExecResult::ok(sections.join("\n\n"))
}

pub fn run_edit(ctx: &ToolContext, input: &Value) -> ToolExecResult {
    let path = input.get("path").and_then(Value::as_str).unwrap_or("");
    let replace_all = input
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

    let mut content = match fs::read_to_string(&canon) {
        Ok(c) => c,
        Err(e) => return ToolExecResult::err(format!("error: cannot read '{path}': {e}")),
    };

    if let Some(edits) = input.get("edits").and_then(Value::as_array) {
        for (i, entry) in edits.iter().enumerate() {
            let old = entry.get("old_text").and_then(Value::as_str).unwrap_or("");
            let new = entry.get("new_text").and_then(Value::as_str).unwrap_or("");
            match apply_single_edit(&content, old, new, replace_all) {
                Ok(updated) => content = updated,
                Err(e) => return ToolExecResult::err(format!("error: edit[{i}]: {e}")),
            }
        }
    } else {
        let old = input.get("old_text").and_then(Value::as_str).unwrap_or("");
        let new = input.get("new_text").and_then(Value::as_str).unwrap_or("");
        match apply_single_edit(&content, old, new, replace_all) {
            Ok(updated) => content = updated,
            Err(e) => return ToolExecResult::err(format!("error: {e}")),
        }
    }

    if let Err(e) = fs::write(&canon, content.as_bytes()) {
        return ToolExecResult::err(format!("error: cannot write '{path}': {e}"));
    }
    let mut msg = format!("Updated {path}");
    attach_rule_bodies(ctx, &root, &canon, &mut msg);
    let mut res = ToolExecResult::ok(msg);
    res.touched_path = Some(canon.display().to_string());
    res
}

fn apply_single_edit(
    content: &str,
    old: &str,
    new: &str,
    replace_all: bool,
) -> Result<String, String> {
    if old.is_empty() {
        return Err("old_text cannot be empty".to_string());
    }
    let count = content.matches(old).count();
    if count == 0 {
        return Err("old_text not found in file".to_string());
    }
    if count > 1 && !replace_all {
        return Err(format!(
            "old_text matched {count} times; provide more context or set replace_all=true"
        ));
    }
    if replace_all {
        Ok(content.replace(old, new))
    } else {
        Ok(content.replacen(old, new, 1))
    }
}

pub fn run_write_file(ctx: &ToolContext, input: &Value) -> ToolExecResult {
    let path = input.get("path").and_then(Value::as_str).unwrap_or("");
    let content = input.get("content").and_then(Value::as_str).unwrap_or("");

    let (root, target) = match confine_write_path(ctx, path) {
        Ok(pair) => pair,
        Err(e) => return ToolExecResult::refused(e),
    };
    if let Some(parent) = target.parent()
        && let Err(e) = fs::create_dir_all(parent)
    {
        return ToolExecResult::err(format!("error: cannot create parent dir: {e}"));
    }
    if let Err(e) = fs::write(&target, content.as_bytes()) {
        return ToolExecResult::err(format!("error: cannot write '{path}': {e}"));
    }
    let mut msg = format!("Wrote {} ({} bytes)", path, content.len());
    if let Ok(canon) = fs::canonicalize(&target) {
        attach_rule_bodies(ctx, &root, &canon, &mut msg);
    }
    let mut res = ToolExecResult::ok(msg);
    res.touched_path = Some(target.display().to_string());
    res
}

pub fn run_grep(ctx: &ToolContext, input: &Value) -> ToolExecResult {
    let pattern = input.get("pattern").and_then(Value::as_str).unwrap_or("");
    let sub_path = input.get("path").and_then(Value::as_str).unwrap_or(".");
    let glob_filter = input.get("glob").and_then(Value::as_str);

    let re = match Regex::new(pattern) {
        Ok(r) => r,
        Err(e) => return ToolExecResult::err(format!("error: invalid regex '{pattern}': {e}")),
    };
    let matcher = if let Some(g) = glob_filter {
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

    let mut hits = Vec::new();
    let mut bytes_used = 0usize;
    let walker = WalkBuilder::new(&search_root).hidden(false).build();
    for (visits, entry) in walker.flatten().enumerate() {
        if visits >= MAX_GREP_VISITS {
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
        let rel = canon
            .strip_prefix(&root)
            .map(|r| r.to_string_lossy().replace('\\', "/"))
            .unwrap_or_default();
        if let Some(m) = &matcher
            && !m.is_match(&rel)
        {
            continue;
        }
        let Ok(raw) = fs::read(&canon) else {
            continue;
        };
        if raw.contains(&0) {
            continue;
        }
        let text = String::from_utf8_lossy(&raw);
        for (line_idx, line) in text.lines().enumerate() {
            if re.is_match(line) {
                let hit = format!("{rel}:{}: {}", line_idx + 1, line);
                if bytes_used + hit.len() > GREP_CAP_BYTES {
                    hits.push("...[truncated grep results]".to_string());
                    let mut res = ToolExecResult::ok(hits.join("\n"));
                    res.repro = Some(format!("grep {pattern}"));
                    return res;
                }
                bytes_used += hit.len() + 1;
                hits.push(hit);
            }
        }
    }

    if hits.is_empty() {
        let mut res = ToolExecResult::ok(GREP_NO_MATCHES_PREFIX);
        res.repro = Some(format!("grep {pattern}"));
        return res;
    }
    let mut res = ToolExecResult::ok(hits.join("\n"));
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

    let mut matched = Vec::new();
    for (visits, entry) in WalkBuilder::new(&walk_start)
        .hidden(false)
        .build()
        .flatten()
        .enumerate()
    {
        if visits >= MAX_GREP_VISITS {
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
