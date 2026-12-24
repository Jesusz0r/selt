//! Bounded, read-only transcript reader and VT buffer fallback for external CLIs
//! (Claude Code, Codex, Muse Code, Grok Build, and Antigravity/`agy`).

use std::fs::{self, File};
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom};
use std::path::{Component, Path, PathBuf};

use serde_json::Value;

use super::ExternalCli;
use super::config::muse_config_dir;

const SUMMARY_TAIL_BYTES: u64 = 512 * 1024;
const READ_MAX_BYTES: u64 = 4 * 1024 * 1024;
const DEFAULT_READ_LIMIT: usize = 20;
const MAX_READ_LIMIT: usize = 50;
const MAX_READ_OUTPUT_BYTES: usize = 24 * 1024;
const TOOL_RESULT_PREVIEW_CHARS: usize = 800;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExternalSessionReadOutput {
    pub session_id: String,
    pub model: Option<String>,
    pub effort: Option<String>,
    pub total_messages: usize,
    pub start: usize,
    pub end: usize,
    pub text: String,
    pub source: &'static str,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TurnRole {
    User,
    Assistant,
    ToolResult,
}

#[derive(Debug, Clone)]
struct ExternalTurn {
    role: TurnRole,
    text: String,
    tool_calls: Vec<String>,
}

fn env_abs_dir(name: &str) -> Option<PathBuf> {
    let val = std::env::var_os(name)?;
    let s = val.to_string_lossy();
    let trimmed = s.trim();
    if trimmed.is_empty() || trimmed.contains('\0') {
        return None;
    }
    let p = PathBuf::from(trimmed);
    p.is_absolute().then_some(p)
}

fn user_home_dir() -> Option<PathBuf> {
    env_abs_dir("HOME").or_else(|| env_abs_dir("USERPROFILE"))
}

/// Canonical per-CLI directories where external CLI transcripts are permitted
/// to reside. Evaluated on background I/O threads (never on the Rune UI thread).
pub fn allowed_transcript_roots_for_cli(cli: ExternalCli) -> Vec<PathBuf> {
    let mut roots = Vec::new();
    let home = user_home_dir();
    match cli {
        ExternalCli::Claude => {
            if let Some(dir) = env_abs_dir("CLAUDE_CONFIG_DIR") {
                roots.push(dir);
            }
            if let Some(h) = home {
                roots.push(h.join(".claude"));
            }
        }
        ExternalCli::Codex => {
            if let Some(dir) = env_abs_dir("CODEX_HOME") {
                roots.push(dir);
            }
            if let Some(h) = home {
                roots.push(h.join(".codex"));
            }
        }
        ExternalCli::Gemini => {
            if let Some(dir) = env_abs_dir("GEMINI_CLI_HOME") {
                roots.push(dir);
            }
            if let Some(h) = home {
                roots.push(h.join(".gemini"));
                roots.push(h.join(".antigravity"));
            }
        }
        ExternalCli::Grok => {
            if let Some(dir) = env_abs_dir("GROK_HOME") {
                roots.push(dir);
            }
            if let Some(h) = home {
                roots.push(h.join(".grok"));
            }
        }
        ExternalCli::Muse => {
            if let Some(dir) = env_abs_dir("XDG_DATA_HOME") {
                roots.push(dir.join("muse"));
            }
            if let Some(h) = home {
                roots.push(muse_config_dir(&h));
                roots.push(h.join(".local/share/muse"));
                roots.push(h.join(".muse"));
            }
        }
    }
    roots
}

fn is_inside_selt_dir(canon_path: &Path) -> bool {
    let Some(home) = user_home_dir() else {
        return false;
    };
    let selt_dir = home.join(".selt");
    if let Ok(canon_selt) = fs::canonicalize(&selt_dir)
        && canon_path.starts_with(&canon_selt)
    {
        return true;
    }
    canon_path.starts_with(&selt_dir)
}

fn open_regular_file_nofollow(
    path: &Path,
    allowed_roots: &[PathBuf],
) -> Result<(File, u64), String> {
    let raw = path.to_string_lossy();
    if raw.trim().is_empty() || raw.contains('\0') {
        return Err("invalid transcript path".to_string());
    }
    if !path.is_absolute() {
        return Err("transcript path must be absolute".to_string());
    }
    if path.components().any(|c| matches!(c, Component::ParentDir)) {
        return Err("transcript path must not contain parent traversal".to_string());
    }
    let ext = path.extension().and_then(|e| e.to_str()).unwrap_or("");
    if !ext.eq_ignore_ascii_case("jsonl") {
        return Err("transcript path must be a .jsonl file".to_string());
    }
    let meta = fs::symlink_metadata(path).map_err(|e| format!("transcript metadata: {e}"))?;
    if meta.file_type().is_symlink() || !meta.file_type().is_file() {
        return Err("transcript path is not a regular file".to_string());
    }
    let canon_path = fs::canonicalize(path).map_err(|e| format!("canonicalize transcript: {e}"))?;
    let canon_meta =
        fs::symlink_metadata(&canon_path).map_err(|e| format!("canonical metadata: {e}"))?;
    if canon_meta.file_type().is_symlink() || !canon_meta.file_type().is_file() {
        return Err("canonical transcript path is not a regular file".to_string());
    }
    if is_inside_selt_dir(&canon_path) {
        return Err("transcript path cannot reference Selt internal storage".to_string());
    }
    let contained = allowed_roots.iter().any(|root| {
        fs::canonicalize(root)
            .ok()
            .is_some_and(|canon_root| canon_path.starts_with(&canon_root))
    });
    if !contained {
        return Err("transcript path is outside allowed external CLI directories".to_string());
    }

    let mut opts = fs::OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        opts.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    let file = opts
        .open(&canon_path)
        .map_err(|e| format!("open transcript: {e}"))?;
    let fmeta = file
        .metadata()
        .map_err(|e| format!("stat transcript: {e}"))?;
    if !fmeta.file_type().is_file() {
        return Err("transcript path is not a regular file".to_string());
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt as _;
        if fmeta.dev() != meta.dev() || fmeta.ino() != meta.ino() {
            return Err("transcript path changed during open".to_string());
        }
    }
    Ok((file, fmeta.len()))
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
    if max_chars == 1 {
        return Some("…".to_string());
    }
    let mut out: String = trimmed.chars().take(max_chars - 1).collect();
    let len_trimmed = out.trim_end().len();
    out.truncate(len_trimmed);
    out.push('…');
    Some(out)
}

fn truncate_tail_chars_with_ellipsis(raw: &str, max_chars: usize) -> Option<String> {
    if max_chars == 0 {
        return None;
    }
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let total = trimmed.chars().count();
    if total <= max_chars {
        return Some(trimmed.to_string());
    }
    if max_chars == 1 {
        return Some("…".to_string());
    }
    let keep = max_chars - 1;
    let skip = total - keep;
    let start = trimmed
        .char_indices()
        .nth(skip)
        .map(|(i, _)| i)
        .unwrap_or(trimmed.len());
    let mut out = String::with_capacity(trimmed.len() - start + 3);
    out.push('…');
    out.push_str(trimmed[start..].trim_start());
    Some(out)
}

fn bound_utf8(s: &str, max_bytes: usize) -> String {
    if s.len() <= max_bytes {
        return s.to_string();
    }
    let suffix = "\n…(truncated)";
    let budget = max_bytes.saturating_sub(suffix.len());
    let mut end = budget.min(s.len());
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    let mut out = s[..end].to_string();
    out.push_str(suffix);
    out
}

fn bound_tail_utf8(s: &str, max_bytes: usize) -> String {
    if s.len() <= max_bytes {
        return s.to_string();
    }
    let prefix = "…\n";
    let budget = max_bytes.saturating_sub(prefix.len());
    let mut start = s.len().saturating_sub(budget);
    while start < s.len() && !s.is_char_boundary(start) {
        start += 1;
    }
    let mut out = String::with_capacity(prefix.len() + (s.len() - start));
    out.push_str(prefix);
    out.push_str(&s[start..]);
    out
}

fn clean_agy_user_input(raw: &str) -> String {
    let trimmed = raw.trim();
    if let Some((_, after_open)) = trimmed.split_once("<USER_REQUEST>") {
        let body = after_open
            .split("</USER_REQUEST>")
            .next()
            .unwrap_or(after_open);
        return body.trim().to_string();
    }
    trimmed.to_string()
}

fn extract_content_blocks(content: &Value) -> (String, Vec<String>, Vec<ExternalTurn>) {
    match content {
        Value::String(s) => (s.trim().to_string(), Vec::new(), Vec::new()),
        Value::Array(blocks) => {
            let mut texts: Vec<String> = Vec::new();
            let mut tool_calls: Vec<String> = Vec::new();
            let mut tool_results: Vec<ExternalTurn> = Vec::new();
            for block in blocks {
                let Some(obj) = block.as_object() else {
                    continue;
                };
                let btype = obj.get("type").and_then(Value::as_str).unwrap_or("");
                match btype {
                    "text" | "output_text" | "input_text" => {
                        if let Some(t) = obj.get("text").and_then(Value::as_str) {
                            let trimmed = t.trim();
                            if !trimmed.is_empty() {
                                texts.push(trimmed.to_string());
                            }
                        }
                    }
                    "tool_use" | "function_call" => {
                        let name = obj
                            .get("name")
                            .and_then(Value::as_str)
                            .unwrap_or("tool")
                            .trim();
                        if !name.is_empty() {
                            tool_calls.push(name.to_string());
                        }
                    }
                    "tool_result" => {
                        let raw_res = match obj.get("content") {
                            Some(Value::String(s)) => s.trim().to_string(),
                            Some(Value::Array(parts)) => parts
                                .iter()
                                .filter_map(|p| p.get("text").and_then(Value::as_str))
                                .map(str::trim)
                                .filter(|s| !s.is_empty())
                                .collect::<Vec<_>>()
                                .join("\n"),
                            _ => String::new(),
                        };
                        if !raw_res.is_empty() {
                            tool_results.push(ExternalTurn {
                                role: TurnRole::ToolResult,
                                text: raw_res,
                                tool_calls: Vec::new(),
                            });
                        }
                    }
                    // Skip thinking/reasoning blocks so private CoT is never surfaced as visible output.
                    _ => {}
                }
            }
            (texts.join("\n"), tool_calls, tool_results)
        }
        _ => (String::new(), Vec::new(), Vec::new()),
    }
}

fn extract_openai_tool_calls(obj: &serde_json::Map<String, Value>) -> Vec<String> {
    let Some(arr) = obj
        .get("tool_calls")
        .or_else(|| obj.get("toolCalls"))
        .and_then(Value::as_array)
    else {
        return Vec::new();
    };
    arr.iter()
        .filter_map(|tc| {
            tc.get("name")
                .or_else(|| tc.get("function").and_then(|f| f.get("name")))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToString::to_string)
        })
        .collect()
}

fn parse_standard_message(
    msg: &Value,
    fallback_role: Option<TurnRole>,
    model: &mut Option<String>,
    turns: &mut Vec<ExternalTurn>,
) -> bool {
    let Some(obj) = msg.as_object() else {
        return false;
    };
    if let Some(m) = obj
        .get("model")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        *model = Some(m.to_string());
    }
    let role = match obj.get("role").and_then(Value::as_str) {
        Some("user") => TurnRole::User,
        Some("assistant") => TurnRole::Assistant,
        Some("tool") => TurnRole::ToolResult,
        None => match fallback_role {
            Some(r) => r,
            None => return false,
        },
        _ => return false,
    };
    let (text, mut tool_calls, tool_results) = obj
        .get("content")
        .map(extract_content_blocks)
        .unwrap_or_default();
    if tool_calls.is_empty() {
        tool_calls = extract_openai_tool_calls(obj);
    }
    let mut emitted = false;
    if !text.is_empty() || !tool_calls.is_empty() {
        turns.push(ExternalTurn {
            role,
            text,
            tool_calls,
        });
        emitted = true;
    }
    if !tool_results.is_empty() {
        turns.extend(tool_results);
        emitted = true;
    }
    emitted
}

fn parse_transcript_lines<R: BufRead>(
    mut reader: R,
    skip_first_line: bool,
) -> (Option<String>, Option<String>, Vec<ExternalTurn>) {
    let mut raw_buf: Vec<u8> = Vec::new();
    if skip_first_line {
        let _ = reader.read_until(b'\n', &mut raw_buf);
    }
    let mut model: Option<String> = None;
    let mut effort: Option<String> = None;
    let mut primary_turns: Vec<(usize, ExternalTurn)> = Vec::new();
    let mut codex_event_fallback: Vec<(usize, ExternalTurn)> = Vec::new();
    let mut saw_codex_user_message = false;
    let mut saw_codex_assistant_text = false;

    let mut next_line_idx = 0usize;
    loop {
        let line_idx = next_line_idx;
        next_line_idx = next_line_idx.saturating_add(1);
        raw_buf.clear();
        let Ok(n) = reader.read_until(b'\n', &mut raw_buf) else {
            break;
        };
        if n == 0 {
            break;
        }
        let line_cow = String::from_utf8_lossy(&raw_buf);
        let trimmed = line_cow.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Ok(val) = serde_json::from_str::<Value>(trimmed) else {
            continue;
        };
        let Some(obj) = val.as_object() else {
            continue;
        };
        if let Some(m) = obj
            .get("model")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            model = Some(m.to_string());
        }

        match obj.get("type").and_then(Value::as_str) {
            // Antigravity (`agy`) transcript.jsonl records.
            Some("USER_INPUT") => {
                if let Some(raw) = obj.get("content").and_then(Value::as_str) {
                    let text = clean_agy_user_input(raw);
                    if !text.is_empty() {
                        primary_turns.push((
                            line_idx,
                            ExternalTurn {
                                role: TurnRole::User,
                                text,
                                tool_calls: Vec::new(),
                            },
                        ));
                    }
                }
            }
            Some("PLANNER_RESPONSE") => {
                let text = obj
                    .get("content")
                    .or_else(|| obj.get("response"))
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .unwrap_or("")
                    .to_string();
                let tool_calls = extract_openai_tool_calls(obj);
                if !text.is_empty() || !tool_calls.is_empty() {
                    primary_turns.push((
                        line_idx,
                        ExternalTurn {
                            role: TurnRole::Assistant,
                            text,
                            tool_calls,
                        },
                    ));
                }
            }
            Some("GENERIC") => {
                if let Some(raw) = obj.get("content").and_then(Value::as_str) {
                    let trimmed_content = raw.trim();
                    if !trimmed_content.is_empty() {
                        primary_turns.push((
                            line_idx,
                            ExternalTurn {
                                role: TurnRole::ToolResult,
                                text: trimmed_content.to_string(),
                                tool_calls: Vec::new(),
                            },
                        ));
                    }
                }
            }
            // Codex CLI rollout JSONL records.
            Some("session_meta" | "turn_context") => {
                if let Some(payload) = obj.get("payload").and_then(Value::as_object) {
                    if let Some(m) = payload
                        .get("model")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                    {
                        model = Some(m.to_string());
                    }
                    if let Some(e) = payload
                        .get("effort")
                        .or_else(|| payload.get("reasoning_effort"))
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                    {
                        effort = Some(e.to_string());
                    }
                }
            }
            Some("response_item") => {
                if let Some(payload) = obj.get("payload") {
                    match payload.get("type").and_then(Value::as_str) {
                        Some("message") => {
                            let mut parsed = Vec::new();
                            if parse_standard_message(payload, None, &mut model, &mut parsed) {
                                for turn in parsed {
                                    if turn.role == TurnRole::User && !turn.text.trim().is_empty() {
                                        saw_codex_user_message = true;
                                    } else if turn.role == TurnRole::Assistant
                                        && !turn.text.trim().is_empty()
                                    {
                                        saw_codex_assistant_text = true;
                                    }
                                    primary_turns.push((line_idx, turn));
                                }
                            }
                        }
                        Some("function_call" | "custom_tool_call") => {
                            if let Some(name) = payload
                                .get("name")
                                .and_then(Value::as_str)
                                .map(str::trim)
                                .filter(|s| !s.is_empty())
                            {
                                primary_turns.push((
                                    line_idx,
                                    ExternalTurn {
                                        role: TurnRole::Assistant,
                                        text: String::new(),
                                        tool_calls: vec![name.to_string()],
                                    },
                                ));
                            }
                        }
                        Some("local_shell_call") => {
                            primary_turns.push((
                                line_idx,
                                ExternalTurn {
                                    role: TurnRole::Assistant,
                                    text: String::new(),
                                    tool_calls: vec!["shell".to_string()],
                                },
                            ));
                        }
                        Some("function_call_output" | "custom_tool_call_output") => {
                            if let Some(out) = payload
                                .get("output")
                                .and_then(Value::as_str)
                                .map(str::trim)
                                .filter(|s| !s.is_empty())
                            {
                                primary_turns.push((
                                    line_idx,
                                    ExternalTurn {
                                        role: TurnRole::ToolResult,
                                        text: out.to_string(),
                                        tool_calls: Vec::new(),
                                    },
                                ));
                            }
                        }
                        _ => {}
                    }
                }
            }
            Some("event_msg") => {
                if let Some(payload) = obj.get("payload").and_then(Value::as_object) {
                    match payload.get("type").and_then(Value::as_str) {
                        Some("agent_message") => {
                            if let Some(msg) = payload
                                .get("message")
                                .and_then(Value::as_str)
                                .map(str::trim)
                                .filter(|s| !s.is_empty())
                            {
                                codex_event_fallback.push((
                                    line_idx,
                                    ExternalTurn {
                                        role: TurnRole::Assistant,
                                        text: msg.to_string(),
                                        tool_calls: Vec::new(),
                                    },
                                ));
                            }
                        }
                        Some("user_message") => {
                            if let Some(msg) = payload
                                .get("message")
                                .and_then(Value::as_str)
                                .map(str::trim)
                                .filter(|s| !s.is_empty())
                            {
                                codex_event_fallback.push((
                                    line_idx,
                                    ExternalTurn {
                                        role: TurnRole::User,
                                        text: msg.to_string(),
                                        tool_calls: Vec::new(),
                                    },
                                ));
                            }
                        }
                        _ => {}
                    }
                }
            }
            // Claude Code, Muse Code, Grok Build, and generic OpenAI-style JSONL records.
            Some(kind @ ("user" | "assistant" | "message")) => {
                let fallback_role = match kind {
                    "user" => Some(TurnRole::User),
                    "assistant" => Some(TurnRole::Assistant),
                    _ => None,
                };
                let target = obj.get("message").unwrap_or(&val);
                let mut parsed = Vec::new();
                let _ = parse_standard_message(target, fallback_role, &mut model, &mut parsed);
                for turn in parsed {
                    primary_turns.push((line_idx, turn));
                }
            }
            None => {
                let target = obj.get("message").unwrap_or(&val);
                let mut parsed = Vec::new();
                let _ = parse_standard_message(target, None, &mut model, &mut parsed);
                for turn in parsed {
                    primary_turns.push((line_idx, turn));
                }
            }
            Some(_) => {}
        }
    }

    if !codex_event_fallback.is_empty() {
        let mut added = false;
        for (idx, turn) in codex_event_fallback {
            let need = match turn.role {
                TurnRole::User => !saw_codex_user_message,
                TurnRole::Assistant => !saw_codex_assistant_text,
                TurnRole::ToolResult => false,
            };
            if need {
                primary_turns.push((idx, turn));
                added = true;
            }
        }
        if added {
            primary_turns.sort_by_key(|(idx, _)| *idx);
        }
    }
    let turns = primary_turns.into_iter().map(|(_, t)| t).collect();
    (model, effort, turns)
}

/// Bounded tail scan of an external CLI JSONL transcript for the last non-empty
/// visible assistant message, redacting before truncating to `max_chars`.
pub fn read_last_assistant_message_from_external_transcript<F>(
    path: &Path,
    allowed_roots: &[PathBuf],
    max_chars: usize,
    redact: F,
) -> Option<String>
where
    F: Fn(&str) -> String,
{
    if max_chars == 0 {
        return None;
    }
    let (mut file, len) = open_regular_file_nofollow(path, allowed_roots).ok()?;
    let mut skip_first = false;
    if len > SUMMARY_TAIL_BYTES {
        file.seek(SeekFrom::Start(len - SUMMARY_TAIL_BYTES)).ok()?;
        skip_first = true;
    }
    let reader = BufReader::new(file.take(SUMMARY_TAIL_BYTES));
    let (_, _, turns) = parse_transcript_lines(reader, skip_first);
    turns
        .into_iter()
        .rev()
        .find(|t| t.role == TurnRole::Assistant && !t.text.trim().is_empty())
        .and_then(|t| {
            let redacted = redact(&t.text);
            truncate_chars_with_ellipsis(&redacted, max_chars)
        })
}

/// Summarize a (pre-redacted) VT terminal scrollback snapshot as a bounded
/// fallback when an external CLI has no readable transcript file.
pub fn summarize_vt_fallback(vt_text: &str, max_chars: usize) -> Option<String> {
    truncate_tail_chars_with_ellipsis(vt_text, max_chars)
}

fn format_turn<F>(turn: &ExternalTurn, include_tool_results: bool, redact: &F) -> Option<String>
where
    F: Fn(&str) -> String,
{
    match turn.role {
        TurnRole::User => {
            let redacted = redact(&turn.text);
            let text = redacted.trim();
            (!text.is_empty()).then(|| format!("[user]\n{text}"))
        }
        TurnRole::Assistant => {
            let mut parts: Vec<String> = Vec::new();
            let redacted = redact(&turn.text);
            let text = redacted.trim();
            if !text.is_empty() {
                parts.push(text.to_string());
            }
            if !turn.tool_calls.is_empty() {
                parts.push(format!("[tools: {}]", turn.tool_calls.join(", ")));
            }
            (!parts.is_empty()).then(|| format!("[assistant]\n{}", parts.join("\n")))
        }
        TurnRole::ToolResult => {
            if !include_tool_results {
                return None;
            }
            let redacted = redact(&turn.text);
            let preview = truncate_chars_with_ellipsis(&redacted, TOOL_RESULT_PREVIEW_CHARS)?;
            Some(format!("[tool_result]\n{preview}"))
        }
    }
}

/// Read an external CLI session transcript with pagination matching `selt-agent`'s
/// `read_project_session`, applying `redact` before truncation.
#[allow(clippy::too_many_arguments)]
pub fn read_external_transcript_session<F>(
    path: &Path,
    allowed_roots: &[PathBuf],
    session_label: &str,
    cli_label: &str,
    offset: Option<usize>,
    limit: Option<usize>,
    include_tool_results: bool,
    redact: F,
) -> Result<ExternalSessionReadOutput, String>
where
    F: Fn(&str) -> String,
{
    let (mut file, len) = open_regular_file_nofollow(path, allowed_roots)?;
    let mut skip_first = false;
    if len > READ_MAX_BYTES {
        file.seek(SeekFrom::Start(len - READ_MAX_BYTES))
            .map_err(|e| format!("seek transcript: {e}"))?;
        skip_first = true;
    }
    let reader = BufReader::new(file.take(READ_MAX_BYTES));
    let (model, effort, turns) = parse_transcript_lines(reader, skip_first);
    let visible_turns: Vec<ExternalTurn> = if include_tool_results {
        turns
    } else {
        turns
            .into_iter()
            .filter(|t| t.role != TurnRole::ToolResult)
            .collect()
    };
    let total = visible_turns.len();
    let limit = limit
        .map(|n| n.clamp(1, MAX_READ_LIMIT))
        .unwrap_or(DEFAULT_READ_LIMIT);
    let start = match offset {
        Some(off) => off.min(total),
        None => total.saturating_sub(limit),
    };
    let end = (start + limit).min(total);
    let formatted: Vec<String> = visible_turns[start..end]
        .iter()
        .filter_map(|t| format_turn(t, include_tool_results, &redact))
        .collect();
    let header = format!(
        "[External session {session_label} ({cli_label}) — transcript | model={} | effort={} | messages {start}..{end} of {total}]",
        model.as_deref().unwrap_or("unknown"),
        effort.as_deref().unwrap_or("unknown"),
    );
    let body = if formatted.is_empty() {
        format!("{header}\n(no messages in range)")
    } else {
        format!("{header}\n\n{}", formatted.join("\n\n"))
    };
    Ok(ExternalSessionReadOutput {
        session_id: session_label.to_string(),
        model,
        effort,
        total_messages: total,
        start,
        end,
        text: bound_utf8(&body, MAX_READ_OUTPUT_BYTES),
        source: "transcript",
    })
}

/// Format a bounded (pre-redacted) VT scrollback fallback response for
/// `session_read`, preserving the newest tail output when truncating.
pub fn format_vt_fallback_session_read(
    session_label: &str,
    cli_label: &str,
    vt_text: &str,
) -> ExternalSessionReadOutput {
    let trimmed = vt_text.trim();
    let header =
        format!("[External session {session_label} ({cli_label}) — terminal buffer fallback]");
    if trimmed.is_empty() {
        return ExternalSessionReadOutput {
            session_id: session_label.to_string(),
            model: None,
            effort: None,
            total_messages: 0,
            start: 0,
            end: 0,
            text: format!("{header}\n(no terminal output captured yet)"),
            source: "terminal",
        };
    }
    let budget = MAX_READ_OUTPUT_BYTES.saturating_sub(header.len() + 2);
    let bounded_tail = bound_tail_utf8(trimmed, budget);
    let body = format!("{header}\n\n{bounded_tail}");
    ExternalSessionReadOutput {
        session_id: session_label.to_string(),
        model: None,
        effort: None,
        total_messages: 1,
        start: 0,
        end: 1,
        text: body,
        source: "terminal",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn no_redact(s: &str) -> String {
        s.to_string()
    }

    fn temp_file(name: &str, body: &[u8]) -> (PathBuf, PathBuf) {
        let dir = std::env::temp_dir().join(format!(
            "selt-ext-transcript-{name}-{}-{}",
            std::process::id(),
            uuid::Uuid::new_v4()
        ));
        fs::create_dir_all(&dir).unwrap();
        let file = dir.join("transcript.jsonl");
        fs::write(&file, body).unwrap();
        (dir, file)
    }

    #[test]
    fn reads_claude_jsonl_and_redacts_before_truncation() {
        let body = concat!(
            "{\"type\":\"user\",\"message\":{\"role\":\"user\",\"content\":\"Fix parser\"}}\n",
            "{\"type\":\"assistant\",\"message\":{\"role\":\"assistant\",\"model\":\"claude-sonnet-4-6\",\"content\":[{\"type\":\"thinking\",\"thinking\":\"secret thought\"},{\"type\":\"tool_use\",\"name\":\"Edit\",\"input\":{\"file_path\":\"src/lib.rs\"}}]}}\n",
            "{\"type\":\"user\",\"message\":{\"role\":\"user\",\"content\":[{\"type\":\"tool_result\",\"content\":\"edited ok\"}]}}\n",
            "{\"type\":\"assistant\",\"message\":{\"role\":\"assistant\",\"model\":\"claude-sonnet-4-6\",\"content\":[{\"type\":\"text\",\"text\":\"Updated src/lib.rs key=sk-secret-1234567890 done.\"}]}}\n",
        );
        let (dir, file) = temp_file("claude", body.as_bytes());
        let roots = [dir.clone()];
        let redact = |s: &str| s.replace("sk-secret-1234567890", "[REDACTED]");

        // Truncate right through where the raw secret would have sat -> redaction ran first!
        let last = read_last_assistant_message_from_external_transcript(&file, &roots, 35, redact)
            .unwrap();
        assert!(last.contains("[REDACTED]"), "{last}");
        assert!(!last.contains("sk-secret"), "{last}");

        let read_default = read_external_transcript_session(
            &file,
            &roots,
            "sess-1",
            "Claude",
            None,
            Some(10),
            false,
            redact,
        )
        .unwrap();
        assert_eq!(read_default.source, "transcript");
        assert_eq!(read_default.model.as_deref(), Some("claude-sonnet-4-6"));
        assert_eq!(read_default.total_messages, 3);
        assert!(read_default.text.contains("Fix parser"));
        assert!(read_default.text.contains("[tools: Edit]"));
        assert!(read_default.text.contains("[REDACTED]"));
        assert!(!read_default.text.contains("secret thought"));
        assert!(!read_default.text.contains("edited ok"));

        let read_with_tools = read_external_transcript_session(
            &file,
            &roots,
            "sess-1",
            "Claude",
            None,
            Some(10),
            true,
            no_redact,
        )
        .unwrap();
        assert_eq!(read_with_tools.total_messages, 4);
        assert!(read_with_tools.text.contains("edited ok"));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn reads_codex_rollout_with_custom_tool_call_and_event_msg_fallback() {
        let body = concat!(
            "{\"type\":\"turn_context\",\"payload\":{\"model\":\"gpt-5.4\",\"effort\":\"high\"}}\n",
            "{\"type\":\"response_item\",\"payload\":{\"type\":\"custom_tool_call\",\"name\":\"apply_patch\"}}\n",
            "{\"type\":\"response_item\",\"payload\":{\"type\":\"local_shell_call\"}}\n",
            "{\"type\":\"event_msg\",\"payload\":{\"type\":\"agent_message\",\"message\":\"Patch applied and verified.\"}}\n",
        );
        let (dir, file) = temp_file("codex-fallback", body.as_bytes());
        let roots = [dir.clone()];

        let last =
            read_last_assistant_message_from_external_transcript(&file, &roots, 200, no_redact)
                .unwrap();
        assert_eq!(last, "Patch applied and verified.");

        let out = read_external_transcript_session(
            &file,
            &roots,
            "cx-1",
            "Codex",
            None,
            Some(10),
            false,
            no_redact,
        )
        .unwrap();
        assert_eq!(out.model.as_deref(), Some("gpt-5.4"));
        assert_eq!(out.effort.as_deref(), Some("high"));
        assert!(out.text.contains("[tools: apply_patch]"), "{}", out.text);
        assert!(out.text.contains("[tools: shell]"), "{}", out.text);
        assert!(
            out.text.contains("Patch applied and verified."),
            "{}",
            out.text
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn reads_agy_and_openai_tool_calls_and_survives_invalid_utf8_lines() {
        let mut raw = Vec::new();
        raw.extend_from_slice(b"{\"type\":\"USER_INPUT\",\"content\":\"preamble\\n<USER_REQUEST>\\nAudit hooks\\n</USER_REQUEST>\\n<ADDITIONAL_METADATA>ignored</ADDITIONAL_METADATA>\"}\n");
        raw.extend_from_slice(&[b'{', 0xff, 0xfe, b'}', b'\n']);
        raw.extend_from_slice(b"{\"role\":\"assistant\",\"content\":null,\"tool_calls\":[{\"function\":{\"name\":\"edit_file\"}}]}\n");
        raw.extend_from_slice(b"{\"type\":\"PLANNER_RESPONSE\",\"model\":\"gemini-4-neon-high\",\"content\":\"Hooks look clean.\"}\n");
        let (dir, file) = temp_file("agy-utf8", &raw);
        let roots = [dir.clone()];

        let last =
            read_last_assistant_message_from_external_transcript(&file, &roots, 200, no_redact)
                .unwrap();
        assert_eq!(last, "Hooks look clean.");

        let out = read_external_transcript_session(
            &file,
            &roots,
            "agy-1",
            "Gemini",
            None,
            Some(10),
            false,
            no_redact,
        )
        .unwrap();
        assert!(out.text.contains("Audit hooks"), "{}", out.text);
        assert!(out.text.contains("[tools: edit_file]"), "{}", out.text);
        assert!(out.text.contains("Hooks look clean."), "{}", out.text);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn vt_fallback_preserves_newest_tail_when_exceeding_byte_budget() {
        let big = format!(
            "{}\nNEWEST_MARKER_END",
            "A".repeat(MAX_READ_OUTPUT_BYTES + 2000)
        );
        let out = format_vt_fallback_session_read("term-3", "Muse", &big);
        assert_eq!(out.source, "terminal");
        assert!(out.text.len() <= MAX_READ_OUTPUT_BYTES);
        assert!(out.text.contains("NEWEST_MARKER_END"), "{}", out.text);
    }

    #[test]
    fn enforces_allowed_roots_jsonl_extension_and_rejects_symlinks() {
        let (allowed_dir, file) = temp_file(
            "allowed",
            b"{\"role\":\"assistant\",\"content\":\"hello\"}\n",
        );
        let other_dir = std::env::temp_dir().join(format!(
            "selt-ext-transcript-other-{}",
            uuid::Uuid::new_v4()
        ));
        fs::create_dir_all(&other_dir).unwrap();
        assert!(
            read_last_assistant_message_from_external_transcript(
                &file,
                std::slice::from_ref(&other_dir),
                100,
                no_redact,
            )
            .is_none()
        );

        let non_jsonl = allowed_dir.join("notes.txt");
        fs::write(
            &non_jsonl,
            "{\"role\":\"assistant\",\"content\":\"nope\"}\n",
        )
        .unwrap();
        assert!(
            read_external_transcript_session(
                &non_jsonl,
                std::slice::from_ref(&allowed_dir),
                "s1",
                "Claude",
                None,
                None,
                false,
                no_redact,
            )
            .is_err()
        );

        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;
            let link = allowed_dir.join("link.jsonl");
            symlink(&file, &link).unwrap();
            assert!(
                read_last_assistant_message_from_external_transcript(
                    &link,
                    std::slice::from_ref(&allowed_dir),
                    100,
                    no_redact,
                )
                .is_none()
            );
        }

        let _ = fs::remove_dir_all(&allowed_dir);
        let _ = fs::remove_dir_all(&other_dir);
    }
}
