//! Project-wide quick-open fuzzy file search and literal/regex content search.

use std::fs::File;
use std::io::{BufRead, BufReader, Read};
use std::path::Path;

use ignore::WalkBuilder;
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

fn fuzzy_score(rel_path: &str, query: &str) -> Option<i32> {
    if query.is_empty() {
        return Some(-(rel_path.len() as i32));
    }
    let path_chars: Vec<char> = rel_path.chars().collect();
    let query_chars: Vec<char> = query.to_ascii_lowercase().chars().collect();
    let mut qi = 0usize;
    let mut score = 0i32;
    let mut prev_match_idx: Option<usize> = None;

    let file_start = path_chars
        .iter()
        .rposition(|&c| c == '/')
        .map_or(0, |i| i + 1);

    for (pi, &ch) in path_chars.iter().enumerate() {
        if qi >= query_chars.len() {
            break;
        }
        if ch.to_ascii_lowercase() == query_chars[qi] {
            score += 10;
            if prev_match_idx == Some(pi.saturating_sub(1)) && pi > 0 {
                score += 12;
            }
            if pi == 0 || matches!(path_chars[pi - 1], '/' | '_' | '-' | '.') {
                score += 15;
            }
            if pi >= file_start {
                score += 6;
            }
            prev_match_idx = Some(pi);
            qi += 1;
        }
    }
    if qi < query_chars.len() {
        return None;
    }
    score -= (path_chars.len() as i32).min(120);
    Some(score)
}

pub fn list_project_files(root: &Path, max_files: usize) -> Vec<String> {
    let walker = WalkBuilder::new(root)
        .hidden(false)
        .git_ignore(true)
        .git_global(true)
        .git_exclude(true)
        .filter_entry(|e| e.file_name() != ".git")
        .sort_by_file_path(|a, b| a.cmp(b))
        .build();

    let mut files = Vec::new();
    for dent in walker.flatten() {
        if !dent.file_type().is_some_and(|ft| ft.is_file()) {
            continue;
        }
        let Ok(rel) = dent.path().strip_prefix(root) else {
            continue;
        };
        files.push(rel.to_string_lossy().replace('\\', "/"));
        if files.len() >= max_files {
            break;
        }
    }
    files.sort();
    files
}

pub fn score_project_files(
    files: &[String],
    query: &str,
    max_results: usize,
) -> Vec<QuickOpenMatch> {
    let trimmed = query.trim();
    let mut matches: Vec<QuickOpenMatch> = files
        .iter()
        .filter_map(|rel_path| {
            fuzzy_score(rel_path, trimmed).map(|score| QuickOpenMatch {
                rel_path: rel_path.clone(),
                score,
            })
        })
        .collect();

    matches.sort_by(|a, b| {
        b.score
            .cmp(&a.score)
            .then_with(|| a.rel_path.cmp(&b.rel_path))
    });
    matches.truncate(max_results);
    matches
}

pub fn quick_open_search(root: &Path, query: &str, max_results: usize) -> Vec<QuickOpenMatch> {
    let files = list_project_files(root, 20_000);
    score_project_files(&files, query, max_results)
}

fn is_probably_binary(path: &Path) -> bool {
    let Ok(meta) = path.metadata() else {
        return true;
    };
    if meta.len() > MAX_SEARCH_FILE_BYTES {
        return true;
    }
    let Ok(mut file) = File::open(path) else {
        return true;
    };
    let mut buf = [0u8; BINARY_PROBE_BYTES];
    let Ok(n) = file.read(&mut buf) else {
        return true;
    };
    buf[..n].contains(&0)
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

pub fn content_search(
    root: &Path,
    query: &str,
    use_regex: bool,
    max_matches: usize,
) -> Result<Vec<ContentMatch>, String> {
    let trimmed = query.trim();
    if trimmed.is_empty() {
        return Ok(Vec::new());
    }

    let regex: Option<Regex> = if use_regex {
        Some(
            RegexBuilder::new(trimmed)
                .case_insensitive(true)
                .size_limit(1024 * 1024)
                .build()
                .map_err(|e| format!("invalid regex: {e}"))?,
        )
    } else {
        None
    };
    let needle_lower = trimmed.to_ascii_lowercase();

    let walker = WalkBuilder::new(root)
        .hidden(false)
        .git_ignore(true)
        .git_global(true)
        .git_exclude(true)
        .filter_entry(|e| e.file_name() != ".git")
        .sort_by_file_path(|a, b| a.cmp(b))
        .build();

    let mut out = Vec::new();
    for dent in walker.flatten() {
        if out.len() >= max_matches {
            break;
        }
        if !dent.file_type().is_some_and(|ft| ft.is_file()) {
            continue;
        }
        let path = dent.path();
        if is_probably_binary(path) {
            continue;
        }
        let Ok(rel) = path.strip_prefix(root) else {
            continue;
        };
        let rel_path = rel.to_string_lossy().replace('\\', "/");
        let Ok(file) = File::open(path) else {
            continue;
        };
        let reader = BufReader::new(file);
        for (line_idx, line_res) in reader.lines().enumerate() {
            if out.len() >= max_matches {
                break;
            }
            let Ok(line) = line_res else {
                continue;
            };
            let found_col = if let Some(re) = &regex {
                re.find(&line).map(|m| m.start() + 1)
            } else {
                line.to_ascii_lowercase()
                    .find(&needle_lower)
                    .map(|idx| idx + 1)
            };
            if let Some(col) = found_col {
                out.push(ContentMatch {
                    rel_path: rel_path.clone(),
                    line: line_idx + 1,
                    col,
                    preview: truncate_preview(&line),
                });
            }
        }
    }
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
