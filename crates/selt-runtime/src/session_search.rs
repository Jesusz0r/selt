//! Core Agent Session Search (`v0.1.80:electron/session-search.ts`).
//!
//! Walks per-project core session bundles (`<sessions_root>/<id>/current/*.jsonl`
//! or flat `*.jsonl`) newest-first within strict file, byte, and line budgets,
//! skips `thinking`/`reasoning` blocks, matches multi-term queries across prompts,
//! assistant replies, and tool inputs/outputs, and builds centered snippets.

use std::fs::{self, File};
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

use aho_corasick::{AhoCorasick, AhoCorasickBuilder, MatchKind};
use selt_shared::session_meta::{derive_session_name_from_prompt, read_session_meta};
use serde::{Deserialize, Serialize};
use serde_json::Value;

pub const MAX_SESSION_SEARCH_FILES: usize = 50;
pub const MAX_SESSION_SEARCH_HITS: usize = 50;
pub const MAX_SESSION_SEARCH_FILE_BYTES: u64 = 10 * 1024 * 1024;
pub const MAX_SESSION_SEARCH_LINES: usize = 10_000;
pub const MAX_SESSION_SEARCH_QUERY: usize = 256;
const SEARCH_FRAGMENT_CHARS: usize = 2_000;
const SNIPPET_MAX_CHARS: usize = 160;
const TOOL_SEARCH_KEYS: [&str; 5] = ["command", "pattern", "query", "url", "path"];

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionHit {
    pub session_id: String,
    pub session_dir: PathBuf,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    pub role: String,
    pub snippet: String,
    pub mtime_ms: u64,
    pub storage_seq: u64,
}

#[derive(Debug, Clone)]
struct DiscoveredSession {
    session_id: String,
    session_dir: PathBuf,
    segments: Vec<PathBuf>,
    mtime_ms: u64,
}

fn cap_fragment(raw: &str) -> String {
    if raw.chars().count() <= SEARCH_FRAGMENT_CHARS {
        raw.to_string()
    } else {
        raw.chars().take(SEARCH_FRAGMENT_CHARS).collect()
    }
}

fn collapse_ws(raw: &str) -> String {
    raw.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn mtime_ms_of(path: &Path) -> u64 {
    fs::metadata(path)
        .ok()
        .and_then(|m| m.modified().ok())
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

fn discover_sessions(sessions_root: &Path) -> Vec<DiscoveredSession> {
    if !sessions_root.is_dir() {
        return Vec::new();
    }
    let Ok(entries) = fs::read_dir(sessions_root) else {
        return Vec::new();
    };
    let mut found = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        let name = entry.file_name().to_string_lossy().to_string();
        if path.is_dir() {
            let current_dir = path.join("current");
            let scan_dir = if current_dir.is_dir() {
                current_dir
            } else {
                path.clone()
            };
            let Ok(segs_rd) = fs::read_dir(&scan_dir) else {
                continue;
            };
            let mut segments: Vec<PathBuf> = segs_rd
                .flatten()
                .map(|e| e.path())
                .filter(|p| p.is_file() && p.extension().and_then(|s| s.to_str()) == Some("jsonl"))
                .collect();
            if segments.is_empty() {
                continue;
            }
            segments.sort();
            let newest = segments.iter().map(|p| mtime_ms_of(p)).max().unwrap_or(0);
            found.push(DiscoveredSession {
                session_id: name,
                session_dir: path,
                segments,
                mtime_ms: newest,
            });
        } else if path.is_file() && path.extension().and_then(|s| s.to_str()) == Some("jsonl") {
            let session_id = name.strip_suffix(".jsonl").unwrap_or(&name).to_string();
            let mtime = mtime_ms_of(&path);
            found.push(DiscoveredSession {
                session_id,
                session_dir: path.clone(),
                segments: vec![path],
                mtime_ms: mtime,
            });
        }
    }
    found.sort_by(|a, b| {
        b.mtime_ms
            .cmp(&a.mtime_ms)
            .then_with(|| a.session_id.cmp(&b.session_id))
    });
    found.truncate(MAX_SESSION_SEARCH_FILES);
    found
}

fn extract_searchable_message(record: &Value) -> Option<(String, String, u64)> {
    let seq = record
        .get("storageSeq")
        .or_else(|| record.get("storage_seq"))
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let msg = record.get("message").unwrap_or(record);
    let role = msg
        .get("role")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    if role.is_empty() {
        return None;
    }
    let content = msg.get("content")?;
    let mut texts = Vec::new();
    match content {
        Value::String(s) => {
            if !s.trim().is_empty() {
                texts.push(cap_fragment(s));
            }
        }
        Value::Array(blocks) => {
            for block in blocks {
                let ty = block.get("type").and_then(Value::as_str).unwrap_or("");
                if matches!(ty, "thinking" | "redacted_thinking" | "reasoning") {
                    continue;
                }
                match ty {
                    "text" => {
                        if let Some(t) = block.get("text").and_then(Value::as_str)
                            && !t.trim_start().starts_with("[meter] ")
                        {
                            texts.push(cap_fragment(t));
                        }
                    }
                    "tool_use" => {
                        if let Some(name) = block.get("name").and_then(Value::as_str) {
                            texts.push(format!("[{name}]"));
                        }
                        if let Some(obj) = block
                            .get("input")
                            .or_else(|| block.get("arguments"))
                            .and_then(Value::as_object)
                        {
                            for key in TOOL_SEARCH_KEYS {
                                if let Some(v) = obj.get(key).and_then(Value::as_str)
                                    && !v.is_empty()
                                {
                                    texts.push(cap_fragment(v));
                                }
                            }
                        }
                    }
                    "tool_result" => {
                        if let Some(s) = block.get("content").and_then(Value::as_str)
                            && !s.is_empty()
                        {
                            texts.push(cap_fragment(s));
                        }
                        if let Some(err) = block.get("error").and_then(Value::as_str)
                            && !err.is_empty()
                        {
                            texts.push(cap_fragment(err));
                        }
                    }
                    _ => {}
                }
            }
        }
        _ => return None,
    }
    let joined = collapse_ws(&texts.join(" "));
    if joined.is_empty() {
        None
    } else {
        Some((role, joined, seq))
    }
}

fn build_snippet(text: &str, first_term: Option<&str>) -> String {
    let chars: Vec<char> = text.chars().collect();
    if chars.len() <= SNIPPET_MAX_CHARS {
        return text.to_string();
    }
    let center = first_term
        .and_then(|term| {
            let lower = text.to_lowercase();
            lower
                .find(term)
                .map(|byte_idx| lower[..byte_idx].chars().count())
        })
        .unwrap_or(0);
    let half = SNIPPET_MAX_CHARS / 2;
    let start = center
        .saturating_sub(half)
        .min(chars.len().saturating_sub(SNIPPET_MAX_CHARS));
    let end = (start + SNIPPET_MAX_CHARS).min(chars.len());
    let mut out = String::new();
    if start > 0 {
        out.push('…');
    }
    out.extend(&chars[start..end]);
    if end < chars.len() {
        out.push('…');
    }
    out
}

/// Resolve the resume target JSONL file for a discovered `SessionHit`.
pub fn resolve_session_resume_file(session_dir: &Path) -> PathBuf {
    if session_dir.is_file() {
        return session_dir.to_path_buf();
    }
    let current = session_dir.join("current");
    let preferred = current.join("session.jsonl");
    if preferred.is_file() {
        return preferred;
    }
    fs::read_dir(&current)
        .ok()
        .and_then(|rd| {
            let mut segs: Vec<PathBuf> = rd
                .flatten()
                .map(|e| e.path())
                .filter(|p| p.is_file() && p.extension().and_then(|s| s.to_str()) == Some("jsonl"))
                .collect();
            segs.sort();
            segs.pop()
        })
        .unwrap_or(preferred)
}

/// Build a single-pass SIMD ASCII case-insensitive prefilter for up to 64 query terms.
fn build_session_prefilter(terms: &[String]) -> Option<(AhoCorasick, u64)> {
    let ascii_terms: Vec<&str> = terms
        .iter()
        .map(String::as_str)
        .filter(|t| !t.is_empty() && t.is_ascii() && !t.contains(['"', '\\', '[', ']']))
        .take(64)
        .collect();
    if ascii_terms.is_empty() {
        return None;
    }
    let ac = AhoCorasickBuilder::new()
        .ascii_case_insensitive(true)
        .match_kind(MatchKind::Standard)
        .build(&ascii_terms)
        .ok()?;
    let target_mask = if ascii_terms.len() == 64 {
        u64::MAX
    } else {
        (1u64 << ascii_terms.len()) - 1
    };
    Some((ac, target_mask))
}

#[inline]
fn line_passes_prefilter(trimmed: &str, prefilter: Option<&(AhoCorasick, u64)>) -> bool {
    let Some((ac, target_mask)) = prefilter else {
        return true;
    };
    if memchr::memmem::find(trimmed.as_bytes(), b"\\u").is_some() {
        return true;
    }
    let mut seen = 0u64;
    for m in ac.find_overlapping_iter(trimmed.as_bytes()) {
        seen |= 1u64 << m.pattern().as_usize();
        if seen == *target_mask {
            return true;
        }
    }
    false
}

/// Search stored core agent sessions under `sessions_root`.
/// Empty query lists the newest prompt/message snippet from each recent session.
pub fn search_sessions(sessions_root: &Path, raw_query: &str) -> Vec<SessionHit> {
    let bounded_q: String = raw_query
        .trim()
        .chars()
        .take(MAX_SESSION_SEARCH_QUERY)
        .collect();
    let terms: Vec<String> = bounded_q
        .to_lowercase()
        .split_whitespace()
        .map(ToString::to_string)
        .collect();
    let first_term = terms.first().map(String::as_str);
    let prefilter = build_session_prefilter(&terms);

    let sessions = discover_sessions(sessions_root);
    let mut hits = Vec::new();
    'sessions: for sess in sessions {
        let mut lines_read = 0usize;
        let mut bytes_read = 0u64;
        let mut best_for_empty: Option<(String, String, u64)> = None;
        let mut first_user_text: Option<String> = None;
        let mut matched_body = false;
        let meta_title = read_session_meta(&sess.session_dir).map(|m| m.name);
        let title_matches = !terms.is_empty()
            && meta_title.as_deref().is_some_and(|t| {
                let lower = t.to_lowercase();
                terms.iter().all(|term| lower.contains(term.as_str()))
            });

        'segments: for seg in &sess.segments {
            let Ok(file) = File::open(seg) else {
                continue;
            };
            let mut reader = BufReader::new(file);
            let mut line = String::new();
            loop {
                line.clear();
                let Ok(n) = reader.read_line(&mut line) else {
                    break;
                };
                if n == 0 {
                    break;
                }
                bytes_read = bytes_read.saturating_add(n as u64);
                lines_read += 1;
                if bytes_read > MAX_SESSION_SEARCH_FILE_BYTES
                    || lines_read > MAX_SESSION_SEARCH_LINES
                {
                    break 'segments;
                }
                let trimmed = line.trim();
                if trimmed.is_empty() {
                    continue;
                }
                // SIMD raw-line prefilter: skip 99.5%+ of JSON parses on non-matching lines while
                // still capturing `first_user_text` (when title is missing) or `best_for_empty`
                // (when title matched or query is empty).
                if !terms.is_empty() {
                    let need_user_for_title = meta_title.is_none() && first_user_text.is_none();
                    let need_snippet_for_title = title_matches
                        && !best_for_empty.as_ref().is_some_and(|(r, _, _)| r == "user");
                    let may_be_needed_for_meta = (need_user_for_title || need_snippet_for_title)
                        && (best_for_empty.is_none()
                            || memchr::memmem::find(trimmed.as_bytes(), b"\"user\"").is_some());
                    if !may_be_needed_for_meta
                        && !line_passes_prefilter(trimmed, prefilter.as_ref())
                    {
                        continue;
                    }
                }
                let Ok(val) = serde_json::from_str::<Value>(trimmed) else {
                    continue;
                };
                let Some((role, text, seq)) = extract_searchable_message(&val) else {
                    continue;
                };

                if first_user_text.is_none() && role == "user" {
                    first_user_text = Some(text.clone());
                }
                if best_for_empty.is_none()
                    || (role == "user"
                        && best_for_empty.as_ref().is_some_and(|(r, _, _)| r != "user"))
                {
                    best_for_empty = Some((role.clone(), text.clone(), seq));
                }

                if terms.is_empty() {
                    if best_for_empty.as_ref().is_some_and(|(r, _, _)| r == "user") {
                        break 'segments;
                    }
                    continue;
                }

                let lower = text.to_lowercase();
                if terms.iter().all(|t| lower.contains(t.as_str())) {
                    let title = meta_title
                        .clone()
                        .or_else(|| {
                            first_user_text
                                .as_deref()
                                .and_then(derive_session_name_from_prompt)
                        })
                        .or_else(|| derive_session_name_from_prompt(&text));
                    hits.push(SessionHit {
                        session_id: sess.session_id.clone(),
                        session_dir: sess.session_dir.clone(),
                        title,
                        role,
                        snippet: build_snippet(&text, first_term),
                        mtime_ms: sess.mtime_ms,
                        storage_seq: seq,
                    });
                    matched_body = true;
                    if hits.len() >= MAX_SESSION_SEARCH_HITS {
                        break 'sessions;
                    }
                    break 'segments; // One best hit per session keeps results scannable.
                }
            }
        }

        if terms.is_empty()
            && let Some((role, text, seq)) = best_for_empty
        {
            let title = meta_title.or_else(|| {
                first_user_text
                    .as_deref()
                    .and_then(derive_session_name_from_prompt)
            });
            hits.push(SessionHit {
                session_id: sess.session_id.clone(),
                session_dir: sess.session_dir.clone(),
                title,
                role,
                snippet: build_snippet(&text, None),
                mtime_ms: sess.mtime_ms,
                storage_seq: seq,
            });
            if hits.len() >= MAX_SESSION_SEARCH_HITS {
                break;
            }
        } else if !matched_body && title_matches {
            let (role, snippet, seq) = best_for_empty
                .map(|(r, t, s)| (r, build_snippet(&t, None), s))
                .unwrap_or_else(|| {
                    (
                        "session".to_string(),
                        meta_title.clone().unwrap_or_default(),
                        0,
                    )
                });
            hits.push(SessionHit {
                session_id: sess.session_id.clone(),
                session_dir: sess.session_dir.clone(),
                title: meta_title,
                role,
                snippet,
                mtime_ms: sess.mtime_ms,
                storage_seq: seq,
            });
            if hits.len() >= MAX_SESSION_SEARCH_HITS {
                break;
            }
        }
    }
    hits
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    static SEQ: AtomicU64 = AtomicU64::new(0);

    fn temp_root(label: &str) -> PathBuf {
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "selt-session-search-{label}-{}-{n}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn searches_prompts_and_tools_skips_thinking_and_lists_recent_on_empty_query() {
        let root = temp_root("walk");
        let s1 = root.join("sess-auth").join("current");
        let s2 = root.join("sess-perf").join("current");
        fs::create_dir_all(&s1).unwrap();
        fs::create_dir_all(&s2).unwrap();

        fs::write(
            s1.join("000001.jsonl"),
            concat!(
                "{\"storageSeq\":1,\"message\":{\"role\":\"user\",\"content\":\"Fix OAuth PKCE refresh token bug\"}}\n",
                "{\"storageSeq\":2,\"message\":{\"role\":\"assistant\",\"content\":[{\"type\":\"thinking\",\"thinking\":\"secret-thought-only\"},{\"type\":\"tool_use\",\"name\":\"edit_file\",\"input\":{\"path\":\"src/oauth.rs\"}}]}}\n"
            ),
        )
        .unwrap();
        fs::write(
            s2.join("000001.jsonl"),
            "{\"storageSeq\":1,\"message\":{\"role\":\"user\",\"content\":\"Optimize Rune layout cache\"}}\n",
        )
        .unwrap();

        // Empty query lists both recent sessions.
        let recent = search_sessions(&root, "");
        assert_eq!(recent.len(), 2);

        // Multi-term match hits `sess-auth`.
        let oauth_hits = search_sessions(&root, "oauth pkce");
        assert_eq!(oauth_hits.len(), 1);
        assert_eq!(oauth_hits[0].session_id, "sess-auth");
        assert!(oauth_hits[0].snippet.contains("OAuth PKCE"));

        // Tool input path is searchable.
        let tool_hits = search_sessions(&root, "edit_file oauth.rs");
        assert_eq!(tool_hits.len(), 1);
        assert_eq!(tool_hits[0].session_id, "sess-auth");

        // Thinking blocks are deliberately excluded from search (1:1 v0.1.80).
        assert!(search_sessions(&root, "secret-thought-only").is_empty());

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn multi_segment_session_emits_at_most_one_hit_per_session() {
        let root = temp_root("multi-seg");
        let cur = root.join("sess-multi").join("current");
        fs::create_dir_all(&cur).unwrap();
        fs::write(
            cur.join("part-000001.jsonl"),
            "{\"storageSeq\":1,\"message\":{\"role\":\"user\",\"content\":\"Needle match in part 1\"}}\n",
        )
        .unwrap();
        fs::write(
            cur.join("session.jsonl"),
            "{\"storageSeq\":2,\"message\":{\"role\":\"user\",\"content\":\"Needle match in part 2\"}}\n",
        )
        .unwrap();

        let hits = search_sessions(&root, "needle");
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].storage_seq, 1);

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn resolves_custom_and_derived_titles_and_matches_custom_name() {
        let root = temp_root("titles");
        let named_dir = root.join("sess-named");
        fs::create_dir_all(named_dir.join("current")).unwrap();
        fs::write(
            named_dir.join("current").join("session.jsonl"),
            "{\"storageSeq\":1,\"message\":{\"role\":\"user\",\"content\":\"Inspect webhook HMAC check\"}}\n",
        )
        .unwrap();
        selt_shared::session_meta::write_session_meta(
            &named_dir,
            &selt_shared::session_meta::SessionMeta {
                name: "Stripe Billing Audit".to_string(),
                custom: true,
            },
        )
        .unwrap();

        let derived_dir = root.join("sess-derived");
        fs::create_dir_all(derived_dir.join("current")).unwrap();
        fs::write(
            derived_dir.join("current").join("session.jsonl"),
            "{\"storageSeq\":1,\"message\":{\"role\":\"user\",\"content\":\"Tune Rune grid layout\"}}\n",
        )
        .unwrap();

        // Searching by custom title matches even though "billing" isn't in message body.
        let by_name = search_sessions(&root, "stripe billing");
        assert_eq!(by_name.len(), 1);
        assert_eq!(by_name[0].session_id, "sess-named");
        assert_eq!(by_name[0].title.as_deref(), Some("Stripe Billing Audit"));
        assert!(by_name[0].snippet.contains("webhook HMAC"));

        // Unnamed session derives title from first user prompt.
        let recent = search_sessions(&root, "");
        let derived = recent
            .iter()
            .find(|h| h.session_id == "sess-derived")
            .unwrap();
        assert_eq!(derived.title.as_deref(), Some("Tune Rune grid layout"));

        // Unicode/Spanish accented case-insensitive title match.
        let es_dir = root.join("sess-es");
        fs::create_dir_all(es_dir.join("current")).unwrap();
        fs::write(
            es_dir.join("current").join("session.jsonl"),
            "{\"storageSeq\":1,\"message\":{\"role\":\"user\",\"content\":\"Actualizar tablas\"}}\n",
        )
        .unwrap();
        selt_shared::session_meta::write_session_meta(
            &es_dir,
            &selt_shared::session_meta::SessionMeta {
                name: "Migración de Sesión".to_string(),
                custom: true,
            },
        )
        .unwrap();
        let es_hits = search_sessions(&root, "migración SESIÓN");
        assert_eq!(es_hits.len(), 1);
        assert_eq!(es_hits[0].session_id, "sess-es");
        assert_eq!(es_hits[0].title.as_deref(), Some("Migración de Sesión"));

        let _ = fs::remove_dir_all(&root);
    }
}
