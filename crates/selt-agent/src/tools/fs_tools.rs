//! Cwd-confined filesystem tools (`read_file`, `read_files`, `edit`, `write_file`, `grep`, `glob`).

use std::fs::{self, File};
use std::io::{BufRead, BufReader, Read as _, Seek as _, SeekFrom};
use std::path::{Component, Path, PathBuf};
use std::time::{Duration, Instant};

use globset::GlobBuilder;
use ignore::WalkBuilder;
use regex::Regex;
use serde_json::Value;

use crate::permissions::is_sensitive_path;
use crate::skills::{is_under_root, is_valid_path_rule, match_path_rules};
use crate::stall::GREP_NO_MATCHES_PREFIX;
use crate::subagents::claims::subagent_mutation_block;
use crate::tools::{ToolContext, ToolExecResult};

pub use crate::tools::fs_edit::{apply_atomic_edits, run_edit, run_write_file};

pub const READ_CAP_BYTES: usize = 40 * 1024;
pub const GREP_CAP_BYTES: usize = 64 * 1024;
pub const MAX_GREP_VISITS: usize = 2_000;
pub const FILE_TAG_ATTACH_CAP: usize = 8;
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

pub(super) fn attach_rule_bodies(
    ctx: &ToolContext,
    root: &Path,
    canon: &Path,
    output: &mut String,
) {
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
        let start = start_line.unwrap_or(1).max(1);
        let end = end_line.unwrap_or(lines.len()).min(lines.len());
        if start > lines.len() || start > end {
            return Ok(String::new());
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
    let mut total_bytes = 0usize;
    for item in paths {
        let Some(p) = item.as_str() else { continue };
        match confine_existing_path(ctx, p, true).and_then(|(root, canon)| {
            let mut body = read_bounded_text(p, &canon, None, None, None)?;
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

    let started = Instant::now();
    let mut hits = Vec::new();
    let mut bytes_used = 0usize;
    let mut files_with_hits = 0usize;
    let mut truncated = false;
    let walker = WalkBuilder::new(&search_root).hidden(false).build();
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
        if let Some(m) = &matcher
            && !m.is_match(&rel)
        {
            continue;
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
                        if file_hits > GREP_MAX_HITS_PER_FILE {
                            continue;
                        }
                        let clipped: String = trimmed.chars().take(GREP_MAX_LINE_CHARS).collect();
                        let hit = format!("{rel}:{line_no}: {clipped}");
                        if bytes_used + hit.len() > GREP_CAP_BYTES {
                            truncated = true;
                            break 'walk;
                        }
                        bytes_used += hit.len() + 1;
                        hits.push(hit);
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

/// Parses `@path` attachments in a user prompt (`v0.1.80:parseFileTags`).
pub fn parse_file_tags(prompt: &str) -> Vec<String> {
    let mut found = Vec::new();
    let mut seen = std::collections::HashSet::new();
    let mut chars = prompt.char_indices().peekable();
    let mut prev_ws = true;
    while let Some((idx, ch)) = chars.next() {
        if ch == '@' && prev_ws {
            let start = idx + ch.len_utf8();
            let mut end = start;
            while let Some(&(nidx, nch)) = chars.peek() {
                if nch.is_whitespace() || nch == '@' {
                    break;
                }
                end = nidx + nch.len_utf8();
                chars.next();
            }
            let tag = &prompt[start..end];
            if !tag.is_empty()
                && tag != "."
                && tag != ".."
                && !tag.contains("://")
                && seen.insert(tag.to_string())
            {
                found.push(tag.to_string());
            }
            prev_ws = false;
        } else {
            prev_ws = ch.is_whitespace();
        }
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

/// Expands `@path` tags in `prompt` into `<tagged-files>` (`v0.1.80:expandFileTags`).
pub fn expand_file_tags(cwd: &Path, prompt: &str) -> String {
    let tags = parse_file_tags(prompt);
    if tags.is_empty() {
        return prompt.to_string();
    }
    let root = fs::canonicalize(cwd).unwrap_or_else(|_| cwd.to_path_buf());
    let mut chunks = Vec::new();
    let mut omitted = 0usize;

    for (idx, tag) in tags.iter().enumerate() {
        if chunks.len() >= FILE_TAG_ATTACH_CAP {
            omitted = tags.len() - idx;
            break;
        }
        let joined = if Path::new(tag).is_absolute() {
            PathBuf::from(tag)
        } else {
            root.join(tag)
        };
        let Ok(canon) = fs::canonicalize(&joined) else {
            continue;
        };
        if !is_under_root(&canon, &root) {
            continue;
        }
        if let Ok(rel) = canon.strip_prefix(&root)
            && is_sensitive_path(&rel.to_string_lossy())
        {
            continue;
        }
        let Ok(body) = read_bounded_text(tag, &canon, None, None, Some(0)) else {
            continue;
        };
        chunks.push(format!(
            "<file path=\"{}\">\n{}\n</file>",
            xml_escape(tag),
            xml_escape(&body)
        ));
    }

    if chunks.is_empty() {
        return prompt.to_string();
    }
    let omission = if omitted > 0 {
        format!(
            "\n<!-- {omitted} file attachments omitted after the {FILE_TAG_ATTACH_CAP}-file cap; read_file the omitted paths explicitly -->"
        )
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
        let out = expand_file_tags(&proj, prompt);
        assert!(out.contains("<tagged-files>"));
        assert!(out.contains("<file path=\"f1.txt\">\nbody-1\n</file>"));
        assert!(out.contains("<file path=\"f8.txt\">\nbody-8\n</file>"));
        assert!(!out.contains("body-9"));
        assert!(!out.contains("top-secret"));
        assert!(!out.contains("example.com\">\n"));
        assert!(out.contains("2 file attachments omitted after the 8-file cap"));

        let _ = fs::remove_dir_all(&base);
    }
}
