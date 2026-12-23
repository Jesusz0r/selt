//! Project-wide quick-open fuzzy file search and literal/regex content search.

use std::fs::File;
use std::io::Read as _;
use std::path::Path;
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};

use ignore::{WalkBuilder, WalkState};
use regex::bytes::RegexBuilder as BytesRegexBuilder;
use regex::{Regex, RegexBuilder};

const MAX_SEARCH_FILE_BYTES: u64 = 2 * 1024 * 1024;
const BINARY_PROBE_BYTES: usize = 8 * 1024;
const MAX_PREVIEW_CHARS: usize = 200;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QuickOpenMatch {
    pub rel_path: String,
    pub score: i32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ContentMatch {
    pub rel_path: String,
    pub line: usize,
    pub col: usize,
    pub preview: String,
}

fn fuzzy_score_ascii(pb: &[u8], qb: &[u8]) -> Option<i32> {
    if qb.len() > pb.len() {
        return None;
    }
    let b0 = qb[0];
    let first = memchr::memchr2(b0.to_ascii_lowercase(), b0.to_ascii_uppercase(), pb)?;
    let file_start = memchr::memrchr(b'/', pb).map_or(0, |i| i + 1);
    let mut score = 10i32;
    if first == 0 || matches!(pb[first - 1], b'/' | b'_' | b'-' | b'.') {
        score += 15;
    }
    if first >= file_start {
        score += 6;
    }
    let mut prev_match_idx = first;
    let mut pos = first + 1;
    for &q in &qb[1..] {
        let lo = q.to_ascii_lowercase();
        let hi = q.to_ascii_uppercase();
        let rel = if lo == hi {
            memchr::memchr(lo, &pb[pos..])?
        } else {
            memchr::memchr2(lo, hi, &pb[pos..])?
        };
        let pi = pos + rel;
        score += 10;
        if pi == prev_match_idx + 1 {
            score += 12;
        }
        if matches!(pb[pi - 1], b'/' | b'_' | b'-' | b'.') {
            score += 15;
        }
        if pi >= file_start {
            score += 6;
        }
        prev_match_idx = pi;
        pos = pi + 1;
    }
    score -= (pb.len() as i32).min(120);
    Some(score)
}

fn fuzzy_score_utf8(rel_path: &str, query_chars: &[char]) -> Option<i32> {
    let file_start = rel_path
        .rfind('/')
        .map_or(0, |byte_pos| rel_path[..byte_pos].chars().count() + 1);
    let mut qi = 0usize;
    let mut score = 0i32;
    let mut prev_match_idx: Option<usize> = None;
    let mut prev_ch: Option<char> = None;
    let mut char_count = 0usize;

    for (pi, ch) in rel_path.chars().enumerate() {
        char_count = pi + 1;
        if qi < query_chars.len() && ch.to_ascii_lowercase() == query_chars[qi] {
            score += 10;
            if prev_match_idx == Some(pi.saturating_sub(1)) && pi > 0 {
                score += 12;
            }
            if pi == 0 || prev_ch.is_some_and(|p| matches!(p, '/' | '_' | '-' | '.')) {
                score += 15;
            }
            if pi >= file_start {
                score += 6;
            }
            prev_match_idx = Some(pi);
            qi += 1;
        }
        prev_ch = Some(ch);
    }
    if qi < query_chars.len() {
        return None;
    }
    score -= (char_count as i32).min(120);
    Some(score)
}

#[cfg(test)]
fn fuzzy_score(rel_path: &str, query: &str) -> Option<i32> {
    if query.is_empty() {
        return Some(-(rel_path.len() as i32));
    }
    if rel_path.is_ascii() && query.is_ascii() {
        return fuzzy_score_ascii(rel_path.as_bytes(), query.as_bytes());
    }
    let query_chars: Vec<char> = query.to_ascii_lowercase().chars().collect();
    fuzzy_score_utf8(rel_path, &query_chars)
}

fn search_worker_threads() -> usize {
    std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(4)
        .clamp(2, 8)
}

#[inline]
fn count_newlines(slice: &[u8]) -> usize {
    memchr::memchr_iter(b'\n', slice).count()
}

pub fn list_project_files(root: &Path, max_files: usize) -> Vec<String> {
    if max_files == 0 {
        return Vec::new();
    }
    let collected: Mutex<Vec<String>> = Mutex::new(Vec::new());
    let seen = AtomicUsize::new(0);
    let collected_ref = &collected;
    let seen_ref = &seen;

    struct LocalFileFlush<'a> {
        local: Vec<String>,
        out: &'a Mutex<Vec<String>>,
    }

    impl Drop for LocalFileFlush<'_> {
        fn drop(&mut self) {
            if !self.local.is_empty()
                && let Ok(mut guard) = self.out.lock()
            {
                guard.append(&mut self.local);
            }
        }
    }

    WalkBuilder::new(root)
        .hidden(false)
        .git_ignore(true)
        .git_global(true)
        .git_exclude(true)
        .threads(search_worker_threads())
        .filter_entry(|e| e.file_name() != ".git")
        .build_parallel()
        .run(|| {
            let mut acc = LocalFileFlush {
                local: Vec::new(),
                out: collected_ref,
            };
            Box::new(move |dent_res| {
                if seen_ref.load(Ordering::Relaxed) >= max_files {
                    return WalkState::Quit;
                }
                let Ok(dent) = dent_res else {
                    return WalkState::Continue;
                };
                if !dent.file_type().is_some_and(|ft| ft.is_file()) {
                    return WalkState::Continue;
                }
                let Ok(rel) = dent.path().strip_prefix(root) else {
                    return WalkState::Continue;
                };
                let rel_cow = rel.to_string_lossy();
                let rel_str = if memchr::memchr(b'\\', rel_cow.as_bytes()).is_some() {
                    rel_cow.replace('\\', "/")
                } else {
                    rel_cow.into_owned()
                };
                acc.local.push(rel_str);
                if seen_ref.fetch_add(1, Ordering::Relaxed) + 1 >= max_files {
                    return WalkState::Quit;
                }
                WalkState::Continue
            })
        });

    let mut files = collected.into_inner().unwrap_or_else(|e| e.into_inner());
    files.sort_unstable();
    files.truncate(max_files);
    files
}

pub fn score_project_files(
    files: &[String],
    query: &str,
    max_results: usize,
) -> Vec<QuickOpenMatch> {
    if max_results == 0 || files.is_empty() {
        return Vec::new();
    }
    let trimmed = query.trim();
    let query_is_ascii = trimmed.is_ascii();
    let query_chars: Vec<char> = if trimmed.is_empty() || query_is_ascii {
        Vec::new()
    } else {
        trimmed.to_ascii_lowercase().chars().collect()
    };
    let mut query_chars_lazy: Option<Vec<char>> = None;

    let mut scored: Vec<(i32, usize)> = Vec::new();
    for (idx, rel_path) in files.iter().enumerate() {
        let score = if trimmed.is_empty() {
            Some(-(rel_path.len() as i32))
        } else if query_is_ascii && rel_path.is_ascii() {
            fuzzy_score_ascii(rel_path.as_bytes(), trimmed.as_bytes())
        } else {
            let qc = if !query_chars.is_empty() {
                query_chars.as_slice()
            } else {
                query_chars_lazy
                    .get_or_insert_with(|| trimmed.to_ascii_lowercase().chars().collect())
                    .as_slice()
            };
            fuzzy_score_utf8(rel_path, qc)
        };
        if let Some(s) = score {
            scored.push((s, idx));
        }
    }

    let cmp = |a: &(i32, usize), b: &(i32, usize)| {
        b.0.cmp(&a.0).then_with(|| files[a.1].cmp(&files[b.1]))
    };
    if scored.len() > max_results {
        scored.select_nth_unstable_by(max_results, cmp);
        scored.truncate(max_results);
    }
    scored.sort_unstable_by(cmp);

    scored
        .into_iter()
        .map(|(score, idx)| QuickOpenMatch {
            rel_path: files[idx].clone(),
            score,
        })
        .collect()
}

pub fn quick_open_search(root: &Path, query: &str, max_results: usize) -> Vec<QuickOpenMatch> {
    let files = list_project_files(root, 20_000);
    score_project_files(&files, query, max_results)
}

fn truncate_preview(line: &str) -> String {
    let trimmed = line.trim_end_matches(['\r', '\n']);
    let mut out = String::new();
    for (idx, ch) in trimmed.chars().enumerate() {
        if idx >= MAX_PREVIEW_CHARS {
            out.push('…');
            break;
        }
        out.push(ch);
    }
    out
}

fn pattern_needs_line_scan(pattern: &str) -> bool {
    selt_shared::regex_disables_multiline(pattern)
}

fn scan_file_for_content_matches(
    path: &Path,
    rel: &Path,
    bytes_re: Option<&regex::bytes::Regex>,
    str_re: Option<&Regex>,
    max_file_hits: usize,
    buf: &mut Vec<u8>,
) -> Vec<ContentMatch> {
    if max_file_hits == 0 {
        return Vec::new();
    }
    let Ok(mut file) = File::open(path) else {
        return Vec::new();
    };
    let len_hint = match file.metadata() {
        Ok(meta) => {
            let len = meta.len();
            if len == 0 || len > MAX_SEARCH_FILE_BYTES {
                return Vec::new();
            }
            Some(len as usize)
        }
        Err(_) => None,
    };

    buf.clear();
    // Probe the first 8 KiB before reading a multi-hundred-KiB binary file into memory.
    if len_hint.is_some_and(|l| l > BINARY_PROBE_BYTES) {
        let mut probe = [0u8; BINARY_PROBE_BYTES];
        let mut probed = 0usize;
        while probed < BINARY_PROBE_BYTES {
            match file.read(&mut probe[probed..]) {
                Ok(0) => break,
                Ok(n) => probed += n,
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(_) => return Vec::new(),
            }
        }
        if probed == 0 || memchr::memchr(0, &probe[..probed]).is_some() {
            return Vec::new();
        }
        buf.reserve(len_hint.unwrap().min(MAX_SEARCH_FILE_BYTES as usize));
        buf.extend_from_slice(&probe[..probed]);
        let rem = (MAX_SEARCH_FILE_BYTES as usize + 1).saturating_sub(probed);
        if file.take(rem as u64).read_to_end(buf).is_err()
            || buf.len() as u64 > MAX_SEARCH_FILE_BYTES
        {
            return Vec::new();
        }
    } else {
        if let Some(l) = len_hint {
            buf.reserve(l);
        }
        if file
            .take(MAX_SEARCH_FILE_BYTES + 1)
            .read_to_end(buf)
            .is_err()
            || buf.is_empty()
            || buf.len() as u64 > MAX_SEARCH_FILE_BYTES
        {
            return Vec::new();
        }
        let probe_len = buf.len().min(BINARY_PROBE_BYTES);
        if memchr::memchr(0, &buf[..probe_len]).is_some() {
            return Vec::new();
        }
    }

    let make_rel = || {
        let cow = rel.to_string_lossy();
        if memchr::memchr(b'\\', cow.as_bytes()).is_some() {
            cow.replace('\\', "/")
        } else {
            cow.into_owned()
        }
    };

    let Some(bytes_re) = bytes_re else {
        let Some(str_re) = str_re else {
            return Vec::new();
        };
        let mut hits = Vec::new();
        let mut rel_path: Option<String> = None;
        let mut start = 0usize;
        let mut line_no = 0usize;
        while start < buf.len() {
            line_no += 1;
            let end = memchr::memchr(b'\n', &buf[start..]).map_or(buf.len(), |off| start + off);
            let raw_line = &buf[start..end];
            let trimmed_bytes = raw_line.strip_suffix(b"\r").unwrap_or(raw_line);
            if let Ok(line_str) = std::str::from_utf8(trimmed_bytes)
                && let Some(lm) = str_re.find(line_str)
            {
                let rp = rel_path.get_or_insert_with(make_rel);
                hits.push(ContentMatch {
                    rel_path: rp.clone(),
                    line: line_no,
                    col: lm.start() + 1,
                    preview: truncate_preview(line_str),
                });
                if hits.len() >= max_file_hits {
                    break;
                }
            }
            start = if end < buf.len() { end + 1 } else { buf.len() };
        }
        return hits;
    };

    let Some(first) = bytes_re.find(buf) else {
        return Vec::new();
    };

    let rel_path = make_rel();
    let mut hits = Vec::new();
    let mut next_match = Some(first);
    let mut line_no = 1usize;
    let mut counted_up_to = 0usize;

    while let Some(m) = next_match {
        let line_start = memchr::memrchr(b'\n', &buf[..m.start()]).map_or(0, |pos| pos + 1);
        if line_start == buf.len() {
            break;
        }
        let line_end =
            memchr::memchr(b'\n', &buf[m.start()..]).map_or(buf.len(), |off| m.start() + off);

        line_no += count_newlines(&buf[counted_up_to..line_start]);
        counted_up_to = line_start;

        let raw_line = &buf[line_start..line_end];
        let trimmed_bytes = raw_line.strip_suffix(b"\r").unwrap_or(raw_line);
        let trimmed_end = line_start + trimmed_bytes.len();
        if let Ok(line_str) = std::str::from_utf8(trimmed_bytes) {
            let col_opt = match str_re {
                None if m.start() >= line_start && m.end() <= trimmed_end => {
                    Some(m.start() - line_start + 1)
                }
                Some(re) => re.find(line_str).map(|lm| lm.start() + 1),
                None => None,
            };
            if let Some(col) = col_opt {
                hits.push(ContentMatch {
                    rel_path: rel_path.clone(),
                    line: line_no,
                    col,
                    preview: truncate_preview(line_str),
                });
                if hits.len() >= max_file_hits {
                    break;
                }
            }
        }

        let search_from = if line_end < buf.len() {
            line_end + 1
        } else {
            break;
        };
        next_match = bytes_re.find_at(buf, search_from);
    }

    hits
}

pub fn content_search(
    root: &Path,
    query: &str,
    use_regex: bool,
    max_matches: usize,
) -> Result<Vec<ContentMatch>, String> {
    let trimmed = query.trim();
    if trimmed.is_empty() || max_matches == 0 {
        return Ok(Vec::new());
    }

    let pattern = if use_regex {
        trimmed.to_string()
    } else {
        regex::escape(trimmed)
    };
    let single_line_literal = !use_regex && !trimmed.contains(['\n', '\r']);
    let str_re = if single_line_literal {
        None
    } else {
        Some(
            RegexBuilder::new(&pattern)
                .case_insensitive(true)
                .size_limit(1024 * 1024)
                .build()
                .map_err(|e| format!("invalid regex: {e}"))?,
        )
    };
    let bytes_re = if use_regex && pattern_needs_line_scan(&pattern) {
        None
    } else {
        Some(
            BytesRegexBuilder::new(&pattern)
                .case_insensitive(true)
                .multi_line(true)
                .crlf(true)
                .size_limit(1024 * 1024)
                .build()
                .map_err(|e| format!("invalid regex: {e}"))?,
        )
    };

    let collected: Mutex<Vec<ContentMatch>> = Mutex::new(Vec::new());
    let found = AtomicUsize::new(0);
    let mut builder = WalkBuilder::new(root);
    builder
        .hidden(false)
        .git_ignore(true)
        .git_global(true)
        .git_exclude(true)
        .threads(search_worker_threads())
        .filter_entry(|e| e.file_name() != ".git");

    let collected_ref = &collected;
    let found_ref = &found;
    let bytes_re_ref = bytes_re.as_ref();
    let str_re_ref = str_re.as_ref();

    struct LocalMatchFlush<'a> {
        local: Vec<ContentMatch>,
        out: &'a Mutex<Vec<ContentMatch>>,
    }

    impl Drop for LocalMatchFlush<'_> {
        fn drop(&mut self) {
            if !self.local.is_empty()
                && let Ok(mut guard) = self.out.lock()
            {
                guard.append(&mut self.local);
            }
        }
    }

    builder.build_parallel().run(|| {
        let mut buf: Vec<u8> = Vec::new();
        let mut collector = LocalMatchFlush {
            local: Vec::new(),
            out: collected_ref,
        };
        Box::new(move |dent_res| {
            let cur_found = found_ref.load(Ordering::Relaxed);
            if cur_found >= max_matches {
                return WalkState::Quit;
            }
            let Ok(dent) = dent_res else {
                return WalkState::Continue;
            };
            if !dent.file_type().is_some_and(|ft| ft.is_file()) {
                return WalkState::Continue;
            }
            let path = dent.path();
            let Ok(rel) = path.strip_prefix(root) else {
                return WalkState::Continue;
            };
            let remaining = max_matches.saturating_sub(cur_found);
            let mut file_hits = scan_file_for_content_matches(
                path,
                rel,
                bytes_re_ref,
                str_re_ref,
                remaining,
                &mut buf,
            );
            if !file_hits.is_empty() {
                let added = file_hits.len();
                let prev = found_ref.fetch_add(added, Ordering::Relaxed);
                collector.local.append(&mut file_hits);
                if prev + added >= max_matches {
                    return WalkState::Quit;
                }
            }
            WalkState::Continue
        })
    });

    let mut out = collected.into_inner().unwrap_or_else(|e| e.into_inner());
    out.sort_unstable_by(|a, b| {
        a.rel_path
            .cmp(&b.rel_path)
            .then_with(|| a.line.cmp(&b.line))
            .then_with(|| a.col.cmp(&b.col))
    });
    out.truncate(max_matches);
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use uuid::Uuid;

    #[test]
    fn quick_open_and_content_search_skip_ignored_and_binary_files() {
        let root = std::env::temp_dir().join(format!("selt-search-{}", Uuid::new_v4()));
        fs::create_dir_all(root.join(".git")).unwrap();
        fs::write(root.join(".gitignore"), "dist/\n").unwrap();
        fs::create_dir_all(root.join("src")).unwrap();
        fs::create_dir_all(root.join("dist")).unwrap();
        fs::write(root.join("src/editor.rs"), "pub fn handle_key() {}\n").unwrap();
        fs::write(root.join("src/main.rs"), "fn main() { handle_key(); }\n").unwrap();
        fs::write(root.join("dist/bundle.js"), "handle_key").unwrap();
        fs::write(root.join("src/blob.bin"), b"\x00\x01handle_key\x00").unwrap();

        let files = quick_open_search(&root, "edrs", 20);
        assert_eq!(
            files.first().map(|m| m.rel_path.as_str()),
            Some("src/editor.rs")
        );
        assert!(!files.iter().any(|m| m.rel_path.starts_with("dist/")));

        let hits = content_search(&root, "handle_key", false, 20).unwrap();
        assert_eq!(hits.len(), 2);
        assert!(hits.iter().all(|h| !h.rel_path.ends_with(".bin")));
        assert!(hits.iter().all(|h| !h.rel_path.starts_with("dist/")));

        let regex_hits = content_search(&root, r"fn\s+handle_\w+", true, 20).unwrap();
        assert_eq!(regex_hits.len(), 1);
        assert_eq!(regex_hits[0].rel_path, "src/editor.rs");
        assert_eq!(regex_hits[0].line, 1);

        // Case-insensitive literal search on CRLF returns exact 1-based line and column.
        fs::write(
            root.join("src/crlf.rs"),
            "first line\r\n  fn Handle_Key_Crlf() {}\r\n",
        )
        .unwrap();
        let crlf_hits = content_search(&root, "handle_key_crlf", false, 20).unwrap();
        assert_eq!(crlf_hits.len(), 1);
        assert_eq!(crlf_hits[0].rel_path, "src/crlf.rs");
        assert_eq!(crlf_hits[0].line, 2);
        assert_eq!(crlf_hits[0].col, 6);

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn fuzzy_score_uses_char_index_for_filename_bonus_with_multibyte_dirs() {
        // Both directories have 3 characters before `/`, one ASCII and one multi-byte UTF-8.
        let ascii_score = fuzzy_score("abc/foo.rs", "foo").unwrap();
        let utf8_score = fuzzy_score("αβγ/foo.rs", "foo").unwrap();
        assert_eq!(ascii_score, utf8_score);
    }
}
