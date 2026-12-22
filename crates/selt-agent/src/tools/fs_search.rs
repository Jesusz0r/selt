//! Parallel, SIMD-prefiltered `grep` and `glob` filesystem search tools for `selt-agent`.
//! Uses `ignore::WalkBuilder::build_parallel()` with zero per-file `canonicalize` on regular
//! non-symlink files, reusable per-worker read buffers, and whole-buffer `regex::bytes::Regex`
//! scanning while preserving every Selt confinement, secret-blocking, and budget invariant.

use std::ffi::OsStr;
use std::fs::{self, File};
use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use globset::GlobBuilder;
use ignore::{WalkBuilder, WalkState};
use regex::Regex;
use regex::bytes::RegexBuilder as BytesRegexBuilder;
use selt_shared::permissions::AgentPermissionMode;
use serde_json::Value;

use crate::permissions::{is_blocked_selt_internal_path, is_secret_credential_read_path};
use crate::skills::{is_under_root, is_valid_path_rule};
use crate::stall::GREP_NO_MATCHES_PREFIX;
use crate::tools::fs_tools::{GREP_CAP_BYTES, MAX_GREP_VISITS, confine_existing_path};
use crate::tools::{ToolContext, ToolExecResult};

const MAX_GLOB_RESULTS: usize = 200;
const MAX_GREP_FILE_BYTES: u64 = 2 * 1024 * 1024;
const GREP_MAX_HITS_PER_FILE: usize = 8;
const GREP_MAX_LINE_CHARS: usize = 240;
const BINARY_PROBE_BYTES: usize = 512;
const SEARCH_WALL_BUDGET: Duration = Duration::from_secs(2);

fn search_worker_threads() -> usize {
    std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(4)
        .clamp(2, 8)
}

#[inline]
fn count_newlines(slice: &[u8]) -> usize {
    slice.iter().filter(|&&b| b == b'\n').count()
}

/// Resolve an `ignore::DirEntry` to `(readable_path, rel_to_root)` while preserving strict
/// confinement under `root` and blocking Selt internal paths. Regular non-symlink entries
/// skip `fs::canonicalize` because `walk_start` is canonical and `follow_links(false)` never
/// traverses directory symlinks; symlinks fall back to `fs::canonicalize` + `is_under_root`.
fn resolve_walked_file(
    entry: &ignore::DirEntry,
    root: &Path,
    max_file_bytes: Option<u64>,
) -> Option<(PathBuf, String)> {
    let p = entry.path();
    if entry.path_is_symlink() {
        let canon = fs::canonicalize(p).ok()?;
        let meta = fs::metadata(&canon).ok()?;
        if !meta.is_file() || max_file_bytes.is_some_and(|cap| meta.len() > cap) {
            return None;
        }
        if !is_under_root(&canon, root) || is_blocked_selt_internal_path(&canon) {
            return None;
        }
        let rel = canon
            .strip_prefix(root)
            .ok()?
            .to_string_lossy()
            .replace('\\', "/");
        return Some((canon, rel));
    }

    if !entry.file_type().is_some_and(|ft| ft.is_file()) {
        return None;
    }
    if is_blocked_selt_internal_path(p) {
        return None;
    }
    let rel = p
        .strip_prefix(root)
        .ok()?
        .to_string_lossy()
        .replace('\\', "/");
    Some((p.to_path_buf(), rel))
}

fn build_confined_walker(start: &Path) -> WalkBuilder {
    let mut builder = WalkBuilder::new(start);
    builder
        .hidden(false)
        .threads(search_worker_threads())
        .filter_entry(|e| {
            e.depth() == 0
                || (e.file_name() != OsStr::new(".git") && !is_blocked_selt_internal_path(e.path()))
        });
    builder
}

fn pattern_needs_line_scan(pattern: &str) -> bool {
    pattern.contains("\\A") || pattern.contains("\\z") || pattern.contains("(?-m")
}

fn scan_file_for_grep(
    path: &Path,
    rel: &str,
    bytes_re: Option<&regex::bytes::Regex>,
    str_re: &Regex,
    buf: &mut Vec<u8>,
) -> Vec<String> {
    let Ok(file) = File::open(path) else {
        return Vec::new();
    };
    buf.clear();
    if let Ok(meta) = file.metadata() {
        let len = meta.len();
        if len == 0 || len > MAX_GREP_FILE_BYTES {
            return Vec::new();
        }
        buf.reserve((len as usize).min(MAX_GREP_FILE_BYTES as usize));
    }
    if file.take(MAX_GREP_FILE_BYTES + 1).read_to_end(buf).is_err()
        || buf.is_empty()
        || buf.len() as u64 > MAX_GREP_FILE_BYTES
    {
        return Vec::new();
    }
    let probe_len = buf.len().min(BINARY_PROBE_BYTES);
    if buf[..probe_len].contains(&0) {
        return Vec::new();
    }

    let Some(bytes_re) = bytes_re else {
        let mut file_hits = Vec::new();
        let mut start = 0usize;
        let mut line_no = 0usize;
        while start < buf.len() {
            line_no += 1;
            let end = buf[start..]
                .iter()
                .position(|&b| b == b'\n')
                .map_or(buf.len(), |off| start + off);
            let raw_line = &buf[start..end];
            let trimmed_bytes = raw_line.strip_suffix(b"\r").unwrap_or(raw_line);
            if let Ok(line_str) = std::str::from_utf8(trimmed_bytes)
                && str_re.is_match(line_str)
            {
                let clipped: String = line_str.chars().take(GREP_MAX_LINE_CHARS).collect();
                file_hits.push(format!("{rel}:{line_no}: {clipped}"));
                if file_hits.len() >= GREP_MAX_HITS_PER_FILE {
                    break;
                }
            }
            start = if end < buf.len() { end + 1 } else { buf.len() };
        }
        return file_hits;
    };

    // Fast whole-file SIMD prefilter: return immediately when the file has zero matches.
    let Some(first) = bytes_re.find(buf) else {
        return Vec::new();
    };

    let mut file_hits = Vec::new();
    let mut next_match = Some(first);
    let mut line_no = 1usize;
    let mut counted_up_to = 0usize;

    while let Some(m) = next_match {
        let line_start = buf[..m.start()]
            .iter()
            .rposition(|&b| b == b'\n')
            .map_or(0, |pos| pos + 1);
        // Never emit a phantom empty line past a trailing `\n`.
        if line_start == buf.len() {
            break;
        }
        let line_end = buf[m.start()..]
            .iter()
            .position(|&b| b == b'\n')
            .map_or(buf.len(), |off| m.start() + off);

        line_no += count_newlines(&buf[counted_up_to..line_start]);
        counted_up_to = line_start;

        let raw_line = &buf[line_start..line_end];
        let trimmed_bytes = raw_line.strip_suffix(b"\r").unwrap_or(raw_line);
        if let Ok(line_str) = std::str::from_utf8(trimmed_bytes)
            && str_re.is_match(line_str)
        {
            let clipped: String = line_str.chars().take(GREP_MAX_LINE_CHARS).collect();
            file_hits.push(format!("{rel}:{line_no}: {clipped}"));
            if file_hits.len() >= GREP_MAX_HITS_PER_FILE {
                break;
            }
        }

        let search_from = if line_end < buf.len() {
            line_end + 1
        } else {
            break;
        };
        next_match = bytes_re.find_at(buf, search_from);
    }

    file_hits
}

pub fn run_grep(ctx: &ToolContext, input: &Value) -> ToolExecResult {
    let pattern = input.get("pattern").and_then(Value::as_str).unwrap_or("");
    let sub_path = input.get("path").and_then(Value::as_str).unwrap_or(".");
    let glob_filter = input.get("glob").and_then(Value::as_str);

    let str_re = match Regex::new(pattern) {
        Ok(r) => r,
        Err(e) => return ToolExecResult::err(format!("error: invalid regex '{pattern}': {e}")),
    };
    let bytes_re = if pattern_needs_line_scan(pattern) {
        None
    } else {
        match BytesRegexBuilder::new(pattern)
            .multi_line(true)
            .crlf(true)
            .build()
        {
            Ok(r) => Some(r),
            Err(e) => return ToolExecResult::err(format!("error: invalid regex '{pattern}': {e}")),
        }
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
    let visits = AtomicUsize::new(0);
    let approx_bytes = AtomicUsize::new(0);
    let truncated = AtomicBool::new(false);
    let grouped_hits: Mutex<Vec<(String, Vec<String>)>> = Mutex::new(Vec::new());
    let skip_secrets = ctx.permission_mode != AgentPermissionMode::Always;

    let builder = build_confined_walker(&search_root);

    let root_ref = &root;
    let matcher_ref = &matcher;
    let str_re_ref = &str_re;
    let bytes_re_ref = bytes_re.as_ref();
    let cancel_ref = &ctx.cancel;
    let visits_ref = &visits;
    let approx_bytes_ref = &approx_bytes;
    let truncated_ref = &truncated;
    let grouped_hits_ref = &grouped_hits;

    builder.build_parallel().run(|| {
        let mut buf: Vec<u8> = Vec::new();
        Box::new(move |entry_res| {
            if cancel_ref.load(Ordering::Relaxed) || started.elapsed() >= SEARCH_WALL_BUDGET {
                truncated_ref.store(true, Ordering::Relaxed);
                return WalkState::Quit;
            }
            if visits_ref.fetch_add(1, Ordering::Relaxed) >= MAX_GREP_VISITS {
                truncated_ref.store(true, Ordering::Relaxed);
                return WalkState::Quit;
            }
            if approx_bytes_ref.load(Ordering::Relaxed) >= GREP_CAP_BYTES {
                truncated_ref.store(true, Ordering::Relaxed);
                return WalkState::Quit;
            }
            let Ok(entry) = entry_res else {
                return WalkState::Continue;
            };
            let Some((path, rel)) =
                resolve_walked_file(&entry, root_ref, Some(MAX_GREP_FILE_BYTES))
            else {
                return WalkState::Continue;
            };
            if skip_secrets && is_secret_credential_read_path(&rel) {
                return WalkState::Continue;
            }
            if let Some(m) = matcher_ref {
                let target = if glob_is_basename {
                    rel.rsplit('/').next().unwrap_or(&rel)
                } else {
                    &rel
                };
                if m.is_match(target) == glob_negated {
                    return WalkState::Continue;
                }
            }

            let file_hits = scan_file_for_grep(&path, &rel, bytes_re_ref, str_re_ref, &mut buf);
            if !file_hits.is_empty() {
                let added_bytes: usize = file_hits.iter().map(|h| h.len() + 1).sum();
                let prev = approx_bytes_ref.fetch_add(added_bytes, Ordering::Relaxed);
                if let Ok(mut guard) = grouped_hits_ref.lock() {
                    guard.push((rel, file_hits));
                }
                if prev + added_bytes >= GREP_CAP_BYTES {
                    truncated_ref.store(true, Ordering::Relaxed);
                    return WalkState::Quit;
                }
            }
            WalkState::Continue
        })
    });

    let mut groups = grouped_hits.into_inner().unwrap_or_else(|e| e.into_inner());
    groups.sort_by(|a, b| a.0.cmp(&b.0));
    groups.dedup_by(|a, b| a.0 == b.0);

    let mut hits = Vec::new();
    let mut bytes_used = 0usize;
    let mut files_with_hits = 0usize;
    let mut is_truncated = truncated.load(Ordering::Relaxed);
    'assemble: for (_, file_hits) in groups {
        let mut counted_file = false;
        for hit in file_hits {
            if bytes_used + hit.len() > GREP_CAP_BYTES {
                is_truncated = true;
                break 'assemble;
            }
            if !counted_file {
                files_with_hits += 1;
                counted_file = true;
            }
            bytes_used += hit.len() + 1;
            hits.push(hit);
        }
    }

    if hits.is_empty() {
        let mut res = ToolExecResult::ok(GREP_NO_MATCHES_PREFIX);
        res.repro = Some(format!("grep {pattern}"));
        return res;
    }
    let mut header = format!("{} hits in {} files", hits.len(), files_with_hits);
    if is_truncated {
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
        match fs::canonicalize(&joined) {
            Ok(canon)
                if is_under_root(&canon, &root)
                    && !is_blocked_selt_internal_path(&canon)
                    && canon.starts_with(&base_dir) =>
            {
                canon
            }
            // If the literal prefix itself is a symlink escaping `root` or pointing at a blocked
            // path, return no matches instead of walking an unconfined root.
            Ok(_) => return ToolExecResult::ok(GREP_NO_MATCHES_PREFIX),
            Err(_) => base_dir.clone(),
        }
    };

    let started = Instant::now();
    let visits = AtomicUsize::new(0);
    let matched_count = AtomicUsize::new(0);
    let matched: Mutex<Vec<String>> = Mutex::new(Vec::new());

    let builder = build_confined_walker(&walk_start);

    let root_ref = &root;
    let base_dir_ref = &base_dir;
    let matcher_ref = &matcher;
    let cancel_ref = &ctx.cancel;
    let visits_ref = &visits;
    let matched_count_ref = &matched_count;
    let matched_ref = &matched;

    builder.build_parallel().run(|| {
        Box::new(move |entry_res| {
            if cancel_ref.load(Ordering::Relaxed) || started.elapsed() >= SEARCH_WALL_BUDGET {
                return WalkState::Quit;
            }
            if visits_ref.fetch_add(1, Ordering::Relaxed) >= MAX_GREP_VISITS {
                return WalkState::Quit;
            }
            if matched_count_ref.load(Ordering::Relaxed) >= MAX_GLOB_RESULTS {
                return WalkState::Quit;
            }
            let Ok(entry) = entry_res else {
                return WalkState::Continue;
            };
            let Some((path, rel_root)) = resolve_walked_file(&entry, root_ref, None) else {
                return WalkState::Continue;
            };
            let Ok(rel_base) = path.strip_prefix(base_dir_ref) else {
                return WalkState::Continue;
            };
            let rel_str = rel_base.to_string_lossy().replace('\\', "/");
            if matcher_ref.is_match(&rel_str) {
                let prev = matched_count_ref.fetch_add(1, Ordering::Relaxed);
                if prev < MAX_GLOB_RESULTS {
                    if let Ok(mut guard) = matched_ref.lock() {
                        guard.push(rel_root);
                    }
                    if prev + 1 >= MAX_GLOB_RESULTS {
                        return WalkState::Quit;
                    }
                } else {
                    return WalkState::Quit;
                }
            }
            WalkState::Continue
        })
    });

    let mut matched = matched.into_inner().unwrap_or_else(|e| e.into_inner());
    if matched.is_empty() {
        return ToolExecResult::ok(GREP_NO_MATCHES_PREFIX);
    }
    matched.sort();
    matched.dedup();
    matched.truncate(MAX_GLOB_RESULTS);
    let mut res = ToolExecResult::ok(matched.join("\n"));
    res.repro = Some(format!("glob {pattern}"));
    res
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeSet;
    use std::sync::Arc;
    use std::sync::atomic::AtomicBool;

    fn test_ctx(cwd: PathBuf, cancel: Arc<AtomicBool>) -> ToolContext {
        ToolContext {
            cwd,
            allow_paths: BTreeSet::new(),
            protected_paths: BTreeSet::new(),
            skills: Vec::new(),
            permission_mode: AgentPermissionMode::Always,
            permission_rules: Default::default(),
            cancel,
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
    fn parallel_grep_handles_crlf_empty_lines_and_cancel() {
        let dir =
            std::env::temp_dir().join(format!("selt-fs-search-{}", uuid::Uuid::new_v4().simple()));
        fs::create_dir_all(dir.join("src")).unwrap();
        fs::write(
            dir.join("src/crlf.txt"),
            "alpha\r\n\r\nbeta_target\r\ngamma\r\n",
        )
        .unwrap();
        fs::write(dir.join("src/bin.dat"), b"\x00beta_target\x00").unwrap();

        let ctx = test_ctx(dir.clone(), Arc::new(AtomicBool::new(false)));

        // Anchored CRLF match strips `\r` and reports exact 1-based line number.
        let anchored = run_grep(&ctx, &serde_json::json!({ "pattern": "^beta_target$" }));
        assert!(!anchored.is_error, "{}", anchored.content);
        assert!(anchored.content.contains("src/crlf.txt:3: beta_target"));
        assert!(!anchored.content.contains("bin.dat"));

        // Empty-line anchor `^$` matches line 2 and does NOT emit a phantom line 5 after final `\n`.
        let empty = run_grep(&ctx, &serde_json::json!({ "pattern": "^$" }));
        assert!(
            empty.content.contains("1 hits in 1 files"),
            "{}",
            empty.content
        );
        assert!(empty.content.contains("src/crlf.txt:2:"));

        // `\A` and `(?-m)` fall back to line-level scanning and match every matching line.
        let line_anchor = run_grep(&ctx, &serde_json::json!({ "pattern": r"\Abeta_target\z" }));
        assert!(line_anchor.content.contains("src/crlf.txt:3: beta_target"));

        // Pre-cancelled context stops immediately without matching.
        let cancelled_ctx = test_ctx(dir.clone(), Arc::new(AtomicBool::new(true)));
        let cancelled = run_grep(&cancelled_ctx, &serde_json::json!({ "pattern": "alpha" }));
        assert!(cancelled.content.starts_with(GREP_NO_MATCHES_PREFIX));

        let _ = fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn parallel_grep_and_glob_block_escaping_symlinks_but_allow_in_repo_symlinks() {
        use std::os::unix::fs::symlink;

        let base = std::env::temp_dir().join(format!(
            "selt-fs-search-sym-{}",
            uuid::Uuid::new_v4().simple()
        ));
        let repo = base.join("repo");
        let outside = base.join("outside");
        fs::create_dir_all(repo.join("src")).unwrap();
        fs::create_dir_all(&outside).unwrap();
        fs::write(repo.join("src/real.rs"), "INSIDE_NEEDLE\n").unwrap();
        fs::write(outside.join("secret.rs"), "OUTSIDE_NEEDLE\n").unwrap();
        symlink(repo.join("src/real.rs"), repo.join("src/in_link.rs")).unwrap();
        symlink(outside.join("secret.rs"), repo.join("src/out_link.rs")).unwrap();
        symlink(&outside, repo.join("src/out_dir_link")).unwrap();

        let ctx = test_ctx(repo.clone(), Arc::new(AtomicBool::new(false)));
        let grep_out = run_grep(&ctx, &serde_json::json!({ "pattern": "OUTSIDE_NEEDLE" }));
        assert!(grep_out.content.starts_with(GREP_NO_MATCHES_PREFIX));

        let grep_in = run_grep(&ctx, &serde_json::json!({ "pattern": "INSIDE_NEEDLE" }));
        assert!(
            grep_in.content.contains("1 hits in 1 files"),
            "{}",
            grep_in.content
        );
        assert!(grep_in.content.contains("src/real.rs:1:"));

        let glob_rs = run_glob(&ctx, &serde_json::json!({ "pattern": "**/*.rs" }));
        assert_eq!(glob_rs.content.trim(), "src/real.rs");

        // Directory-symlink literal prefix in glob must not escape `root`.
        let glob_escape = run_glob(
            &ctx,
            &serde_json::json!({ "pattern": "src/out_dir_link/**/*.rs" }),
        );
        assert!(glob_escape.content.starts_with(GREP_NO_MATCHES_PREFIX));

        let _ = fs::remove_dir_all(&base);
    }
}
