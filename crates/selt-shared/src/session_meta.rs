//! Canonical per-session metadata (`<bundle_dir>/meta.json`), name normalization,
//! and deterministic first-prompt title derivation.
//!
//! Stored separately from `current/session.jsonl` so desktop UI renames never
//! race with `selt-agent` on monotonic `storageSeq` appends.

use std::fs::{self, File};
use std::io::{self, BufRead, BufReader, Seek, SeekFrom};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::durable_write::durable_atomic_write;

pub const SESSION_META_FILE: &str = "meta.json";
pub const MAX_SESSION_NAME_CHARS: usize = 60;
pub const AUTO_SESSION_NAME_MAX_CHARS: usize = 44;
pub const MAX_SESSION_META_BYTES: u64 = 4096;
const FIRST_PROMPT_SCAN_LINES: usize = 64;
const FIRST_PROMPT_SCAN_BYTES: usize = 256 * 1024;
const LAST_ASSISTANT_SCAN_BYTES: u64 = 512 * 1024;
const REQUEST_MARKER: &str = "\n\nRequest:\n";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionMeta {
    pub name: String,
    #[serde(default)]
    pub custom: bool,
}

fn collapse_single_line(raw: &str) -> String {
    let cleaned: String = raw
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    cleaned.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Sanitize a user-provided session name: strip control characters, collapse
/// whitespace onto one line, and cap at [`MAX_SESSION_NAME_CHARS`] Unicode chars.
pub fn normalize_session_name(raw: &str) -> Option<String> {
    let collapsed = collapse_single_line(raw);
    let capped: String = collapsed.chars().take(MAX_SESSION_NAME_CHARS).collect();
    let trimmed = capped.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_string())
}

/// Derive a concise, identifying session title from a user's first prompt.
///
/// Extracts the text after `\n\nRequest:\n` for `/plan` and `/<skill>` wrapper
/// prompts, strips leading markdown heading/list markers on the first non-empty
/// line, and truncates cleanly at a word boundary to [`AUTO_SESSION_NAME_MAX_CHARS`].
pub fn derive_session_name_from_prompt(raw: &str) -> Option<String> {
    let body = raw
        .split_once(REQUEST_MARKER)
        .map(|(_, after)| after)
        .unwrap_or(raw);
    let collapsed = body.lines().find_map(|raw_line| {
        let trimmed_line = raw_line.trim();
        if trimmed_line.is_empty()
            || trimmed_line.starts_with("```")
            || trimmed_line.starts_with("~~~")
            || trimmed_line
                .chars()
                .all(|c| matches!(c, '-' | '=' | '*' | '_' | ' '))
        {
            return None;
        }
        let mut stripped = trimmed_line;
        loop {
            let next = stripped
                .trim_start_matches('#')
                .trim_start()
                .strip_prefix('>')
                .or_else(|| stripped.strip_prefix("- "))
                .or_else(|| stripped.strip_prefix("* "))
                .or_else(|| stripped.strip_prefix("+ "));
            match next {
                Some(rest) => stripped = rest.trim_start(),
                None => {
                    let without_hash = stripped.trim_start_matches('#').trim_start();
                    if without_hash.len() != stripped.len() {
                        stripped = without_hash;
                    } else {
                        break;
                    }
                }
            }
        }
        let c = collapse_single_line(stripped);
        (!c.is_empty()).then_some(c)
    })?;
    let chars: Vec<char> = collapsed.chars().collect();
    if chars.len() <= AUTO_SESSION_NAME_MAX_CHARS {
        return Some(collapsed);
    }
    let limit = AUTO_SESSION_NAME_MAX_CHARS.saturating_sub(1);
    let prefix: String = chars[..limit].iter().collect();
    let cut = prefix
        .rfind(' ')
        .filter(|&byte_idx| prefix[..byte_idx].chars().count() >= 16)
        .unwrap_or(prefix.len());
    let trimmed = prefix[..cut].trim_end_matches([' ', '.', ',', ';', ':', '-', '–', '—']);
    if trimmed.is_empty() {
        None
    } else {
        Some(format!("{trimmed}…"))
    }
}

/// Resolve `<bundle_dir>` from `<bundle_dir>/current/session.jsonl` (works even
/// before the directory has been created on disk).
pub fn session_bundle_dir_from_file(session_file: &Path) -> Option<PathBuf> {
    let current = session_file.parent()?;
    if current.file_name().and_then(|n| n.to_str()) == Some("current") {
        current.parent().map(Path::to_path_buf)
    } else {
        None
    }
}

/// Read `<bundle_dir>/meta.json` if it is a regular, non-symlink file within
/// [`MAX_SESSION_META_BYTES`] containing a valid, non-empty session name.
pub fn read_session_meta(bundle_dir: &Path) -> Option<SessionMeta> {
    if !bundle_dir.is_dir() {
        return None;
    }
    let path = bundle_dir.join(SESSION_META_FILE);
    let meta = fs::symlink_metadata(&path).ok()?;
    if !meta.file_type().is_file()
        || meta.file_type().is_symlink()
        || meta.len() > MAX_SESSION_META_BYTES
    {
        return None;
    }
    let raw = fs::read_to_string(&path).ok()?;
    let parsed: SessionMeta = serde_json::from_str(&raw).ok()?;
    let name = normalize_session_name(&parsed.name)?;
    Some(SessionMeta {
        name,
        custom: parsed.custom,
    })
}

/// Atomically write `<bundle_dir>/meta.json` after normalizing `meta.name`.
pub fn write_session_meta(bundle_dir: &Path, meta: &SessionMeta) -> io::Result<()> {
    let Some(name) = normalize_session_name(&meta.name) else {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "session name cannot be empty",
        ));
    };
    fs::create_dir_all(bundle_dir)?;
    let normalized = SessionMeta {
        name,
        custom: meta.custom,
    };
    let mut payload = serde_json::to_string(&normalized).map_err(io::Error::other)?;
    payload.push('\n');
    let path = bundle_dir.join(SESSION_META_FILE);
    durable_atomic_write(&path, payload.as_bytes()).map_err(|e| e.source)
}

/// Remove `<bundle_dir>/meta.json` if present.
pub fn clear_session_meta(bundle_dir: &Path) -> io::Result<()> {
    let path = bundle_dir.join(SESSION_META_FILE);
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(err),
    }
}

fn extract_user_text(record: &Value) -> Option<String> {
    let msg = record.get("message").unwrap_or(record);
    if msg.get("role").and_then(Value::as_str) != Some("user") {
        return None;
    }
    match msg.get("content")? {
        Value::String(s) => {
            let trimmed = s.trim();
            (!trimmed.is_empty() && !trimmed.starts_with("[meter] ")).then(|| s.clone())
        }
        Value::Array(blocks) => {
            for block in blocks {
                if block.get("type").and_then(Value::as_str) == Some("text")
                    && let Some(t) = block.get("text").and_then(Value::as_str)
                {
                    let trimmed = t.trim();
                    if !trimmed.is_empty() && !trimmed.starts_with("[meter] ") {
                        return Some(t.to_string());
                    }
                }
            }
            None
        }
        _ => None,
    }
}

/// Bounded scan of a session bundle's JSONL segments for the first non-empty
/// user prompt (used to name legacy sessions that have no `meta.json`).
pub fn read_first_user_prompt_from_bundle(bundle_dir: &Path) -> Option<String> {
    let segments = if bundle_dir.is_file() {
        vec![bundle_dir.to_path_buf()]
    } else if bundle_dir.is_dir() {
        let current = bundle_dir.join("current");
        let scan_dir = if current.is_dir() {
            current
        } else {
            bundle_dir.to_path_buf()
        };
        let mut segs: Vec<PathBuf> = fs::read_dir(scan_dir)
            .ok()?
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.is_file() && p.extension().and_then(|s| s.to_str()) == Some("jsonl"))
            .collect();
        segs.sort();
        segs
    } else {
        return None;
    };

    let mut lines_read = 0usize;
    let mut bytes_read = 0usize;
    let mut line = String::new();
    for seg in segments {
        let Ok(file) = File::open(seg) else {
            continue;
        };
        let mut reader = BufReader::new(file);
        while lines_read < FIRST_PROMPT_SCAN_LINES && bytes_read < FIRST_PROMPT_SCAN_BYTES {
            line.clear();
            let Ok(n) = reader.read_line(&mut line) else {
                break;
            };
            if n == 0 {
                break;
            }
            lines_read += 1;
            bytes_read = bytes_read.saturating_add(n);
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            if let Ok(val) = serde_json::from_str::<Value>(trimmed)
                && let Some(text) = extract_user_text(&val)
            {
                return Some(text);
            }
        }
    }
    None
}

fn extract_assistant_visible_text(record: &Value) -> Option<String> {
    match record.get("type").and_then(Value::as_str) {
        Some("message") | None => {}
        _ => return None,
    }
    let msg = record.get("message").unwrap_or(record);
    if msg.get("role").and_then(Value::as_str) != Some("assistant") {
        return None;
    }
    let text = match msg.get("content")? {
        Value::String(s) => s.clone(),
        Value::Array(blocks) => blocks
            .iter()
            .filter(|block| block.get("type").and_then(Value::as_str) == Some("text"))
            .filter_map(|block| block.get("text").and_then(Value::as_str))
            .collect::<Vec<_>>()
            .join("\n"),
        _ => return None,
    };
    (!text.trim().is_empty()).then_some(text)
}

fn truncate_chars_with_ellipsis(raw: &str, max_chars: usize) -> Option<String> {
    if max_chars == 0 {
        return None;
    }
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    if trimmed.chars().count() <= max_chars {
        return Some(trimmed.to_string());
    }
    let mut out: String = trimmed.chars().take(max_chars.saturating_sub(1)).collect();
    let len_trimmed = out.trim_end().len();
    out.truncate(len_trimmed);
    out.push('…');
    Some(out)
}

/// Bounded scan of a session bundle (or single `session.jsonl` file) for the
/// last non-empty visible assistant message text, truncated to `max_chars`.
pub fn read_last_assistant_message_from_bundle(path: &Path, max_chars: usize) -> Option<String> {
    if max_chars == 0 {
        return None;
    }
    let root_meta = fs::symlink_metadata(path).ok()?;
    if root_meta.file_type().is_symlink() {
        return None;
    }

    let segments = if root_meta.file_type().is_file() {
        vec![path.to_path_buf()]
    } else if root_meta.file_type().is_dir() {
        let current = path.join("current");
        let scan_dir = if fs::symlink_metadata(&current)
            .map(|m| m.file_type().is_dir() && !m.file_type().is_symlink())
            .unwrap_or(false)
        {
            current
        } else {
            path.to_path_buf()
        };
        let mut segs: Vec<PathBuf> = fs::read_dir(scan_dir)
            .ok()?
            .flatten()
            .map(|e| e.path())
            .filter(|p| {
                p.extension().and_then(|s| s.to_str()) == Some("jsonl")
                    && fs::symlink_metadata(p)
                        .map(|m| m.file_type().is_file() && !m.file_type().is_symlink())
                        .unwrap_or(false)
            })
            .collect();
        segs.sort();
        segs.reverse();
        segs
    } else {
        return None;
    };

    let mut line = String::new();
    for seg in segments {
        let mut opts = fs::OpenOptions::new();
        opts.read(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt as _;
            opts.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
        }
        let Ok(file) = opts.open(&seg) else {
            continue;
        };
        let Ok(len) = file.metadata().map(|m| m.len()) else {
            continue;
        };
        let mut reader = BufReader::new(file);
        if len > LAST_ASSISTANT_SCAN_BYTES {
            if reader
                .seek(SeekFrom::Start(len - LAST_ASSISTANT_SCAN_BYTES))
                .is_err()
            {
                continue;
            }
            // Discard partial first line using raw bytes so a split UTF-8 char never errors.
            let mut discard = Vec::new();
            let _ = reader.read_until(b'\n', &mut discard);
        }

        let mut last_text: Option<String> = None;
        loop {
            line.clear();
            let Ok(n) = reader.read_line(&mut line) else {
                break;
            };
            if n == 0 {
                break;
            }
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            if let Ok(val) = serde_json::from_str::<Value>(trimmed)
                && let Some(text) = extract_assistant_visible_text(&val)
            {
                last_text = Some(text);
            }
        }
        if let Some(text) = last_text {
            return truncate_chars_with_ellipsis(&text, max_chars);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    static SEQ: AtomicU64 = AtomicU64::new(0);

    fn temp_bundle(label: &str) -> PathBuf {
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "selt-session-meta-{label}-{}-{n}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        dir
    }

    #[test]
    fn normalizes_and_caps_session_names() {
        assert_eq!(normalize_session_name("   \n\t\x1b "), None);
        assert_eq!(
            normalize_session_name("  Fix\tOAuth\nPKCE  "),
            Some("Fix OAuth PKCE".to_string())
        );
        let long = "á".repeat(80);
        let norm = normalize_session_name(&long).unwrap();
        assert_eq!(norm.chars().count(), MAX_SESSION_NAME_CHARS);
    }

    #[test]
    fn derives_titles_from_prompts_plans_markdown_and_utf8() {
        assert_eq!(
            derive_session_name_from_prompt("Fix OAuth PKCE refresh"),
            Some("Fix OAuth PKCE refresh".to_string())
        );
        assert_eq!(
            derive_session_name_from_prompt(
                "Write a Plan Board list.\n\nRequest:\nAdd dark mode settings toggle"
            ),
            Some("Add dark mode settings toggle".to_string())
        );
        assert_eq!(
            derive_session_name_from_prompt("## Refactor checkout flow\n\nMore details"),
            Some("Refactor checkout flow".to_string())
        );
        assert_eq!(
            derive_session_name_from_prompt("---\nFix OAuth login"),
            Some("Fix OAuth login".to_string())
        );
        assert_eq!(
            derive_session_name_from_prompt("```\nInspect error trace\n```"),
            Some("Inspect error trace".to_string())
        );
        assert_eq!(
            derive_session_name_from_prompt("# \nAdd retry backoff"),
            Some("Add retry backoff".to_string())
        );
        let spanish = "el usuario debe poder nombrar las sesiones correctamente en la aplicación";
        let derived = derive_session_name_from_prompt(spanish).unwrap();
        assert!(derived.chars().count() <= AUTO_SESSION_NAME_MAX_CHARS);
        assert!(derived.ends_with('…'));
        assert!(derived.starts_with("el usuario debe poder nombrar"));
        assert_eq!(derive_session_name_from_prompt("   \n  "), None);
    }

    #[test]
    fn round_trips_and_clears_session_meta() {
        let dir = temp_bundle("rt");
        assert!(read_session_meta(&dir).is_none());
        let session_file = dir.join("current").join("session.jsonl");
        assert_eq!(
            session_bundle_dir_from_file(&session_file),
            Some(dir.clone())
        );
        assert_eq!(
            session_bundle_dir_from_file(Path::new("/tmp/flat.jsonl")),
            None
        );

        write_session_meta(
            &dir,
            &SessionMeta {
                name: "  Stripe\nwebhooks  ".to_string(),
                custom: true,
            },
        )
        .unwrap();
        assert_eq!(
            read_session_meta(&dir),
            Some(SessionMeta {
                name: "Stripe webhooks".to_string(),
                custom: true,
            })
        );

        clear_session_meta(&dir).unwrap();
        assert!(read_session_meta(&dir).is_none());
        clear_session_meta(&dir).unwrap(); // idempotent

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn reads_first_user_prompt_from_bundle() {
        let dir = temp_bundle("prompt");
        let cur = dir.join("current");
        fs::create_dir_all(&cur).unwrap();
        fs::write(
            cur.join("session.jsonl"),
            concat!(
                "{\"type\":\"settings\",\"storageSeq\":1,\"effort\":\"medium\"}\n",
                "{\"type\":\"message\",\"storageSeq\":2,\"message\":{\"role\":\"user\",\"content\":[{\"type\":\"text\",\"text\":\"[meter] skip\"},{\"type\":\"text\",\"text\":\"Audit cache invalidation\"}]}}\n"
            ),
        )
        .unwrap();
        assert_eq!(
            read_first_user_prompt_from_bundle(&dir).as_deref(),
            Some("Audit cache invalidation")
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn reads_last_assistant_message_from_bundle_and_file() {
        let dir = temp_bundle("last-assistant");
        assert!(read_last_assistant_message_from_bundle(&dir, 100).is_none());

        let cur = dir.join("current");
        fs::create_dir_all(&cur).unwrap();
        let seg1 = cur.join("0001-session.jsonl");
        let seg2 = cur.join("0002-session.jsonl");

        // Older segment with string content.
        fs::write(
            &seg1,
            concat!(
                "{\"type\":\"message\",\"message\":{\"role\":\"user\",\"content\":\"hi\"}}\n",
                "{\"type\":\"message\",\"message\":{\"role\":\"assistant\",\"content\":\"first reply\"}}\n"
            ),
        )
        .unwrap();
        assert_eq!(
            read_last_assistant_message_from_bundle(&dir, 100).as_deref(),
            Some("first reply")
        );

        // Newer segment with multiple turns, thinking/tool_use blocks, and visible text.
        fs::write(
            &seg2,
            concat!(
                "{\"type\":\"message\",\"message\":{\"role\":\"assistant\",\"content\":\"older turn\"}}\n",
                "{\"type\":\"message\",\"message\":{\"role\":\"assistant\",\"content\":[",
                "{\"type\":\"thinking\",\"thinking\":\"secret\"},",
                "{\"type\":\"reasoning\",\"text\":\"also secret\"},",
                "{\"type\":\"redacted_thinking\",\"data\":\"xxx\"},",
                "{\"type\":\"tool_use\",\"name\":\"read_file\"},",
                "{\"type\":\"text\",\"text\":\"Part A\"},",
                "{\"type\":\"text\",\"text\":\"Part B\"}]}}\n"
            ),
        )
        .unwrap();
        assert_eq!(
            read_last_assistant_message_from_bundle(&dir, 100).as_deref(),
            Some("Part A\nPart B")
        );
        // Direct file path works too.
        assert_eq!(
            read_last_assistant_message_from_bundle(&seg1, 100).as_deref(),
            Some("first reply")
        );
        // Truncation and max_chars == 0.
        assert_eq!(
            read_last_assistant_message_from_bundle(&dir, 7).as_deref(),
            Some("Part A…")
        );
        assert!(read_last_assistant_message_from_bundle(&dir, 0).is_none());

        let _ = fs::remove_dir_all(&dir);
    }
}
