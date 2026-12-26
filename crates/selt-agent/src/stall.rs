//! Loop-guard stall detector (`v0.1.80:agent-core/stall.ts`).
//!
//! Tracks exact repeats (`STALL_TURNS = 3`), normalized same-target failure loops
//! (`STALL_FAILURE_TURNS = 3` where mixed successful calls do not reset failure streak),
//! and observed cycles up to length 8 inside a bounded 24-turn hash window.

use std::collections::BTreeSet;

use serde_json::{Value, json};

use crate::hash::hash_diagnostic;
use crate::tool_dispatch::READ_TOOLS;

pub const STALL_TURNS: usize = 3;
pub const STALL_FAILURE_TURNS: usize = 3;
pub const POST_RECOVERY_STALL_TURNS: usize = 2;
pub const GREP_NO_MATCHES_PREFIX: &str = "(no matches)";
pub const MAX_CYCLE_LEN: usize = 8;
pub const RECENT_TURN_LIMIT: usize = MAX_CYCLE_LEN * STALL_TURNS; // 24

pub fn is_grep_no_matches(content: &str) -> bool {
    content
        .trim()
        .to_ascii_lowercase()
        .starts_with(GREP_NO_MATCHES_PREFIX)
}

#[derive(Debug, Clone)]
pub struct ToolTurnCall {
    pub name: String,
    pub input: Value,
    pub result: Value,
    pub is_error: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StallVerdict {
    Continue,
    InjectGuidance(String),
    Stop(String),
}

#[derive(Debug, Clone, Default)]
pub struct StallMonitor {
    exact_fingerprint: Option<String>,
    exact_repeats: usize,
    failure_key: Option<String>,
    failure_repeats: usize,
    recovery_offered: bool,
    recent_turns: Vec<String>,
    warned_cycle_key: Option<String>,
    warned_cycle_turns: Vec<String>,
}

impl StallMonitor {
    pub fn new() -> Self {
        Self::default()
    }

    /// Fold one completed tool turn (`calls` empty = text-only turn, which resets loops).
    pub fn record_turn(&mut self, calls: &[ToolTurnCall]) -> StallVerdict {
        if calls.is_empty() {
            *self = Self::default();
            return StallVerdict::Continue;
        }

        let exact_fp = stall_turn_fingerprint(calls);
        let prev_exact = self.exact_fingerprint.clone();
        if let Some(fp) = &exact_fp {
            if prev_exact.as_ref() == Some(fp) {
                self.exact_repeats += 1;
            } else {
                self.exact_fingerprint = Some(fp.clone());
                self.exact_repeats = 1;
            }
        } else {
            self.exact_fingerprint = None;
            self.exact_repeats = 0;
        }

        let prev_failure = self.failure_key.clone();
        if let Some(fkey) = stall_failure_key_for_turn(calls) {
            if prev_failure.as_ref() == Some(&fkey) {
                self.failure_repeats += 1;
            } else {
                self.failure_key = Some(fkey);
                self.failure_repeats = 1;
            }
        } else if !calls.iter().any(|c| c.is_error || is_no_matches_call(c)) {
            let only_preview_status_or_close = calls.iter().all(|c| {
                c.name == "preview"
                    && matches!(
                        c.input.get("action").and_then(Value::as_str),
                        Some("status" | "close")
                    )
            });
            let preserve_preview_stopped = self.failure_key.as_deref()
                == Some("preview:engine_stopped")
                && only_preview_status_or_close;
            if !preserve_preview_stopped {
                // Note: mixed-result turns preserve failure streak unless no call failed, matching v0.1.80.
                // If ALL calls succeeded cleanly and are non-empty, keep previous failure streak ONLY
                // when mixed; pure all-success turn with zero errors clears failure key.
                self.failure_key = None;
                self.failure_repeats = 0;
            }
        }

        let same_loop = exact_fp.is_some() && exact_fp == prev_exact
            || (self.failure_key.is_some() && self.failure_key == prev_failure);

        let observed = normalized_turn_fingerprint(calls);
        self.recent_turns.push(observed.clone());
        if self.recent_turns.len() > RECENT_TURN_LIMIT {
            let overflow = self.recent_turns.len() - RECENT_TURN_LIMIT;
            self.recent_turns.drain(..overflow);
        }

        let cycle_min = if self.warned_cycle_key.is_some() {
            POST_RECOVERY_STALL_TURNS
        } else {
            STALL_TURNS
        };
        let cycle = repeated_cycle(&self.recent_turns, cycle_min);
        if !self.warned_cycle_turns.contains(&observed) {
            self.warned_cycle_key = None;
            self.warned_cycle_turns.clear();
        }
        self.recovery_offered = same_loop && self.recovery_offered;

        let exact_threshold = if self.recovery_offered {
            POST_RECOVERY_STALL_TURNS
        } else {
            STALL_TURNS
        };
        let failure_threshold = if self.recovery_offered {
            POST_RECOVERY_STALL_TURNS
        } else {
            STALL_FAILURE_TURNS
        };

        let stalled_now = self.exact_repeats >= exact_threshold
            || self.failure_repeats >= failure_threshold
            || cycle.is_some();
        if !stalled_now {
            return StallVerdict::Continue;
        }

        let same_warned_cycle = cycle
            .as_ref()
            .is_some_and(|(k, _)| self.warned_cycle_key.as_deref() == Some(k.as_str()));
        if self.recovery_offered || same_warned_cycle {
            return StallVerdict::Stop(
                "Stopped: repeated identical tool calls or failing loop persisted after recovery guidance.".to_string(),
            );
        }

        self.exact_repeats = 0;
        self.failure_repeats = 0;
        self.recovery_offered = true;
        self.recent_turns.clear();
        if let Some((cycle_key, cycle_turns)) = cycle {
            self.warned_cycle_key = Some(cycle_key);
            self.warned_cycle_turns = cycle_turns;
        }
        StallVerdict::InjectGuidance(recovery_guidance(calls))
    }
}

fn stall_turn_fingerprint(calls: &[ToolTurnCall]) -> Option<String> {
    if calls.is_empty() {
        return None;
    }
    let items: Vec<Value> = calls
        .iter()
        .map(|c| json!({ "name": c.name, "input": c.input }))
        .collect();
    Some(hash_diagnostic(&Value::Array(items)))
}

fn extract_result_content_text(val: &Value) -> Option<String> {
    match val {
        Value::String(s) => Some(s.clone()),
        Value::Array(items) => {
            let parts: Vec<&str> = items
                .iter()
                .filter_map(|item| {
                    if item.get("type").and_then(Value::as_str) == Some("text") {
                        item.get("text").and_then(Value::as_str)
                    } else {
                        None
                    }
                })
                .collect();
            if parts.is_empty() {
                None
            } else {
                Some(parts.join("\n"))
            }
        }
        _ => None,
    }
}

fn stall_result_text(result: &Value) -> String {
    match result {
        Value::String(s) => s.clone(),
        Value::Array(_) => {
            extract_result_content_text(result).unwrap_or_else(|| result.to_string())
        }
        Value::Object(obj) => obj
            .get("content")
            .and_then(extract_result_content_text)
            .unwrap_or_else(|| result.to_string()),
        _ => result.to_string(),
    }
}

fn is_no_matches_call(call: &ToolTurnCall) -> bool {
    (call.name == "grep" || call.name == "glob")
        && is_grep_no_matches(&stall_result_text(&call.result))
}

fn contract_rejection(text: &str) -> Option<String> {
    let line = text.trim();
    if let Some(rest) = line.strip_prefix("error: invalid tool arguments: ")
        && let Some(msg) =
            rest.strip_suffix(". Use the declared tool schema; nothing was executed.")
    {
        return Some(format!("schema:{msg}"));
    }
    if line == crate::tools::fs_search::SEARCH_GLOB_SYNTAX_ERROR {
        return Some("glob-syntax".to_string());
    }
    if line == "error: cannot combine offset with start_line/end_line" {
        return Some("offset-line-range-exclusive".to_string());
    }
    if line == "error: read_files.paths is required" {
        return Some("read-files-paths-required".to_string());
    }
    None
}

fn stall_failure_target(name: &str, input: &Value) -> String {
    if let Some(obj) = input.as_object()
        && matches!(name, "edit" | "edit_file" | "write_file")
        && let Some(path) = obj.get("path")
    {
        return hash_diagnostic(&json!({ "path": path }));
    }
    if name == "patch" {
        let targets = crate::tools::patch::extract_patch_target_paths(input);
        if !targets.is_empty() {
            return hash_diagnostic(&json!({ "paths": targets }));
        }
    }
    hash_diagnostic(input)
}

fn stall_outcome_kind(text: &str, is_error: bool) -> Option<&'static str> {
    if is_error {
        return Some("error");
    }
    let t = text.trim();
    if t.is_empty() || t == "[]" || t == "{}" || is_grep_no_matches(t) {
        Some("empty")
    } else {
        None
    }
}

fn first_meaningful_line(text: &str) -> &str {
    let trimmed = text.trim();
    let body = trimmed
        .strip_prefix(crate::tools::preview::PREVIEW_OUTPUT_HEADER)
        .unwrap_or(trimmed);
    body.lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or("")
}

fn has_sidecar_crashed_flag(lower: &str) -> bool {
    lower.contains("\"sidecarcrashed\":true") || lower.contains("\"sidecarcrashed\": true")
}

fn is_preview_engine_stopped_text(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    lower.contains("browser engine exited unexpectedly")
        || lower.contains("engine is stopped")
        || lower.contains("browser engine is not running")
        || lower.contains("sidecar exited")
        || lower.contains("sidecar disconnected")
        || has_sidecar_crashed_flag(&lower)
}

fn stall_failure_key(call: &ToolTurnCall) -> Option<String> {
    let text = stall_result_text(&call.result);
    if call.is_error
        && let Some(contract) = contract_rejection(&text)
    {
        return Some(format!("{}:contract:{contract}", call.name));
    }
    if call.name == "preview"
        && (call.is_error || has_sidecar_crashed_flag(&text.to_ascii_lowercase()))
        && is_preview_engine_stopped_text(&text)
    {
        return Some("preview:engine_stopped".to_string());
    }
    let kind = stall_outcome_kind(&text, call.is_error)?;
    let target = stall_failure_target(&call.name, &call.input);
    let prefix: String = first_meaningful_line(&text)
        .chars()
        .take(80)
        .map(|c| {
            if c.is_ascii_digit() {
                '#'
            } else {
                c.to_ascii_lowercase()
            }
        })
        .collect();
    Some(format!("{}:{target}:{kind}:{prefix}", call.name))
}

fn stall_failure_key_for_turn(calls: &[ToolTurnCall]) -> Option<String> {
    let keys: BTreeSet<String> = calls.iter().filter_map(stall_failure_key).collect();
    if keys.is_empty() {
        None
    } else {
        Some(keys.into_iter().collect::<Vec<_>>().join("|"))
    }
}

fn stall_observed_fingerprint(call: &ToolTurnCall) -> String {
    let result_payload = match call.result.as_object() {
        Some(obj) if obj.get("type").and_then(Value::as_str) == Some("tool_result") => {
            let mut stripped = obj.clone();
            stripped.remove("tool_use_id");
            Value::Object(stripped)
        }
        _ => call.result.clone(),
    };
    hash_diagnostic(&json!({
        "name": call.name,
        "input": call.input,
        "result": result_payload,
        "isError": call.is_error,
    }))
}

fn normalized_turn_fingerprint(calls: &[ToolTurnCall]) -> String {
    let mut parts: Vec<String> = calls
        .iter()
        .map(|call| stall_failure_key(call).unwrap_or_else(|| stall_observed_fingerprint(call)))
        .collect();
    parts.sort();
    hash_diagnostic(&json!(parts))
}

fn repeated_cycle(turns: &[String], min_reps: usize) -> Option<(String, Vec<String>)> {
    let reps = min_reps.max(2);
    for size in 1..=MAX_CYCLE_LEN {
        if size * reps > turns.len() {
            break;
        }
        let start = turns.len() - size * reps;
        let window = &turns[start..];
        if window
            .iter()
            .enumerate()
            .all(|(idx, val)| val == &window[idx % size])
        {
            let cycle = turns[turns.len() - size..].to_vec();
            let mut rotations: Vec<String> = (0..size)
                .map(|rot| {
                    cycle[rot..]
                        .iter()
                        .chain(cycle[..rot].iter())
                        .cloned()
                        .collect::<Vec<_>>()
                        .join(":")
                })
                .collect();
            rotations.sort();
            let key = hash_diagnostic(&Value::String(rotations[0].clone()));
            return Some((key, cycle));
        }
    }
    None
}

fn recovery_guidance(calls: &[ToolTurnCall]) -> String {
    let prefix = "Tool loop detected: repeated calls are not making progress. Recover autonomously; do not repeat the failing approach. ";
    let suffix = " Continue the original task after recovery. If recovery is not possible, explain the concrete blocker instead of retrying.";
    if calls
        .iter()
        .any(|c| c.is_error && contract_rejection(&stall_result_text(&c.result)).is_some())
    {
        return format!(
            "{prefix}The tool rejected the call shape. Use only the declared arguments. Do not retry the rejected flag, brace expansion, or a line range on a paths batch.{suffix}"
        );
    }
    if calls
        .iter()
        .any(|c| (c.name == "edit" || c.name == "edit_file") && c.is_error)
    {
        return format!(
            "{prefix}Use read_file on the failed path before another edit. Copy a small, unique old_text from the current file; preserve its whitespace. Do not guess another snippet or overwrite the whole file to bypass an edit miss.{suffix}"
        );
    }
    if calls.iter().any(is_no_matches_call) {
        return format!(
            "{prefix}For empty searches, broaden the pattern or scope, or list files before searching again.{suffix}"
        );
    }
    if !calls.is_empty()
        && calls
            .iter()
            .all(|c| READ_TOOLS.contains(&c.name.as_str()) && !c.is_error)
    {
        let mut names: BTreeSet<&str> = BTreeSet::new();
        for c in calls {
            names.insert(c.name.as_str());
        }
        let joined = names.into_iter().collect::<Vec<_>>().join("/");
        return format!(
            "{prefix}You already have this {joined} result. Do not call {joined} again with the same arguments. If you intended to create or change a file, call write_file or edit now.{suffix}"
        );
    }
    if calls.iter().any(|c| {
        c.name == "preview" && is_preview_engine_stopped_text(&stall_result_text(&c.result))
    }) {
        return format!(
            "{prefix}The Web Preview browser engine is stopped or crashing. Do not call `preview` again; stop retrying and report the preview engine failure to the user so they can restart it."
        );
    }
    format!(
        "{prefix}Inspect the last tool's inputs, then change approach using the tool's recovery steps.{suffix}"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn preview_call(action: &str, text: &str, is_error: bool) -> ToolTurnCall {
        ToolTurnCall {
            name: "preview".to_string(),
            input: json!({ "action": action }),
            result: json!({
                "type": "tool_result",
                "is_error": is_error,
                "content": format!(
                    "{}\n{text}\n{}",
                    crate::tools::preview::PREVIEW_OUTPUT_HEADER,
                    crate::tools::preview::PREVIEW_OUTPUT_FOOTER
                ),
            }),
            is_error,
        }
    }

    #[test]
    fn preview_engine_stopped_triggers_guidance_and_stop_across_actions() {
        let mut monitor = StallMonitor::new();
        let err =
            "error: Web Preview browser engine exited unexpectedly (cef::initialize returned 0)";

        assert_eq!(
            monitor.record_turn(&[preview_call("open", err, true)]),
            StallVerdict::Continue
        );
        assert_eq!(
            monitor.record_turn(&[preview_call("snapshot", err, true)]),
            StallVerdict::Continue
        );
        match monitor.record_turn(&[preview_call("reload", err, true)]) {
            StallVerdict::InjectGuidance(msg) => {
                assert!(
                    msg.contains("Web Preview browser engine is stopped"),
                    "{msg}"
                );
            }
            other => panic!("expected InjectGuidance, got {other:?}"),
        }

        // Two more engine-stopped turns -> Stop.
        assert_eq!(
            monitor.record_turn(&[preview_call("open", err, true)]),
            StallVerdict::Continue
        );
        assert!(matches!(
            monitor.record_turn(&[preview_call("snapshot", err, true)]),
            StallVerdict::Stop(_)
        ));
    }

    #[test]
    fn preview_status_and_close_do_not_reset_engine_stopped_streak() {
        let mut monitor = StallMonitor::new();
        let err = "error: Web Preview engine is stopped";
        let status_crashed = r#"{"openTabs":[],"sidecarCrashed":true}"#;

        assert_eq!(
            monitor.record_turn(&[preview_call("open", err, true)]),
            StallVerdict::Continue
        );
        assert_eq!(
            monitor.record_turn(&[preview_call("status", status_crashed, false)]),
            StallVerdict::Continue
        );
        assert_eq!(
            monitor.record_turn(&[preview_call("close", r#"{"closed":true}"#, false)]),
            StallVerdict::Continue
        );
        match monitor.record_turn(&[preview_call("reload", err, true)]) {
            StallVerdict::InjectGuidance(msg) => {
                assert!(
                    msg.contains("Web Preview browser engine is stopped"),
                    "{msg}"
                );
            }
            other => panic!("expected InjectGuidance, got {other:?}"),
        }
    }
}
