//! Context hysteresis, cost-driven compaction, deterministic file inventories,
//! emergency overflow stubbing, and last-resort truncation planning.

use std::collections::BTreeSet;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::hash::stable_json;
use crate::session::{MessageRole, ReplayContent, ReplayMessage};

pub const HIGH_WATER: f64 = 0.8;
pub const LOW_WATER: f64 = 0.6;
pub const PROTECT_TURNS: usize = 2;
/// Minimum share of the usable window an automatic (non-manual) summarization must evict;
/// below this the handoff would be re-summarized every turn without reaching LOW_WATER.
pub const MIN_AUTO_SUMMARIZE_EVICT_FRAC: f64 = 0.08;
/// Fill fraction at or above which summarization drops to critical protection and the
/// stricter critical minimum-eviction guard replaces the routine minimum.
pub const CRITICAL_SUMMARIZE_WATER: f64 = 0.95;
/// Minimum share of the usable window an automatic summarization must evict even at
/// critical fill, so a handoff-plus-small-round span cannot loop every turn.
pub const CRITICAL_MIN_SUMMARIZE_EVICT_FRAC: f64 = 0.03;
/// Newest tool rounds protected from routine pruning/summarization.
pub const PROTECT_TOOL_ROUNDS: usize = 6;
/// Newest tool rounds protected only at critical fill (or manual compact).
pub const CRITICAL_PROTECT_TOOL_ROUNDS: usize = 2;
/// Tool rounds protected by non-critical automatic summarization; aligned with Stage 1
/// pruning so Stage 2 never reaches more recently into active tool rounds than Stage 1.
pub const SUMMARIZE_PROTECT_TOOL_ROUNDS: usize = PROTECT_TOOL_ROUNDS;

/// Token count at `frac` of `usable_window` (floored).
pub fn water_mark(usable_window: u64, frac: f64) -> u64 {
    (usable_window as f64 * frac).floor() as u64
}
pub const CACHE_MISS_COMPACT_TOKENS: u64 = 100_000;
pub const COMPACT_COST_REFERENCE_WINDOW: u64 = 2 * CACHE_MISS_COMPACT_TOKENS;
const CACHE_MISS_COMPACT_SHARE: f64 = 0.5;
pub const IMAGE_TOKEN_ESTIMATE: u64 = 2_000;
const SUMMARY_SERIALIZE_MAX_CHARS: usize = 120_000;

/// Conservative water-mark token estimate (`ceil(bytes / 3)`).
pub fn estimate_tokens(text: &str) -> u64 {
    (text.len() as u64).div_ceil(3)
}

fn estimate_block_tokens(block: &Value) -> u64 {
    match block.get("type").and_then(Value::as_str) {
        Some("image") => IMAGE_TOKEN_ESTIMATE,
        Some("tool_result") => {
            if let Some(items) = block.get("content").and_then(Value::as_array) {
                items
                    .iter()
                    .map(estimate_block_tokens)
                    .fold(16u64, u64::saturating_add)
            } else {
                (stable_json(block).len() as u64).div_ceil(3)
            }
        }
        _ => (stable_json(block).len() as u64).div_ceil(3),
    }
}

pub fn estimate_message_tokens(msg: &ReplayMessage) -> u64 {
    if let Some(t) = msg.tokens {
        return t;
    }
    match &msg.content {
        ReplayContent::Text(s) => estimate_tokens(s),
        ReplayContent::Blocks(blocks) => blocks
            .iter()
            .map(estimate_block_tokens)
            .fold(0u64, u64::saturating_add),
    }
}

/// True only for genuine user prompt turns, never tool-result messages (avoids splitting tool pairs).
pub fn is_user_prompt(msg: &ReplayMessage) -> bool {
    if msg.role != MessageRole::User {
        return false;
    }
    match &msg.content {
        ReplayContent::Text(_) => true,
        ReplayContent::Blocks(blocks) => {
            let mut saw_prompt_block = false;
            for block in blocks {
                let Some(ty) = block.get("type").and_then(Value::as_str) else {
                    continue;
                };
                if ty == "tool_result" || ty == "web_search_tool_result" {
                    return false;
                }
                if ty == "text" || ty == "image" {
                    saw_prompt_block = true;
                }
            }
            saw_prompt_block
        }
    }
}

/// True when `msg` is a user-role `tool_result` turn (not a human prompt).
pub fn is_tool_result_message(msg: &ReplayMessage) -> bool {
    if msg.role != MessageRole::User {
        return false;
    }
    let ReplayContent::Blocks(blocks) = &msg.content else {
        return false;
    };
    blocks.iter().any(|b| {
        matches!(
            b.get("type").and_then(Value::as_str),
            Some("tool_result" | "web_search_tool_result")
        )
    })
}

/// Return index of the first protected message covering the newest `protect_turns` user prompts.
pub fn protected_boundary(messages: &[ReplayMessage], protect_turns: usize) -> usize {
    if protect_turns == 0 {
        return messages.len();
    }
    let mut prompts_seen = 0usize;
    for idx in (0..messages.len()).rev() {
        if is_user_prompt(&messages[idx]) {
            prompts_seen += 1;
            if prompts_seen >= protect_turns {
                return idx;
            }
        }
    }
    0
}

/// Return index of the first protected message covering the newest `protect_rounds`
/// `(assistant, tool_result)` round-trips while keeping index `0` pinned when it is the active
/// user task (returns `0` when fewer than `protect_rounds` rounds exist or only index `0`
/// precedes the protected window).
pub fn protected_tool_round_boundary(messages: &[ReplayMessage], protect_rounds: usize) -> usize {
    if protect_rounds == 0 {
        return messages.len();
    }
    let mut rounds_seen = 0usize;
    for idx in (0..messages.len().saturating_sub(1)).rev() {
        if messages[idx].role == MessageRole::Assistant
            && is_tool_result_message(&messages[idx + 1])
        {
            rounds_seen += 1;
            if rounds_seen >= protect_rounds {
                if idx <= 1 && messages.first().is_some_and(is_user_prompt) {
                    return 0;
                }
                return idx;
            }
        }
    }
    0
}

pub fn compact_cost_token_threshold(context_window: Option<u64>) -> u64 {
    let window = match context_window {
        Some(w) if w > 0 => w,
        _ => COMPACT_COST_REFERENCE_WINDOW,
    };
    CACHE_MISS_COMPACT_TOKENS.max(window / 2)
}

/// Estimate tokens appended after the most recent assistant message (since `last_billed`).
pub fn tail_tokens_after_last_assistant(messages: &[ReplayMessage]) -> u64 {
    let start = messages
        .iter()
        .rposition(|m| m.role == MessageRole::Assistant)
        .map_or(0, |idx| idx + 1);
    messages[start..].iter().map(estimate_message_tokens).sum()
}

pub fn compaction_pressure(
    estimated_tokens: u64,
    billed_tokens: Option<u64>,
    tokens_since_bill: u64,
) -> u64 {
    match billed_tokens {
        Some(billed) if billed > 0 => billed.saturating_add(tokens_since_bill),
        _ => estimated_tokens,
    }
}

pub fn should_compact_for_cache_cost(
    billed_tokens: Option<u64>,
    cache_read_share: Option<f64>,
    context_window: Option<u64>,
) -> bool {
    should_compact_for_cache_cost_ext(billed_tokens, cache_read_share, context_window, false)
}

pub fn should_compact_for_cache_cost_ext(
    billed_tokens: Option<u64>,
    cache_read_share: Option<f64>,
    context_window: Option<u64>,
    followed_revision: bool,
) -> bool {
    if followed_revision {
        return false;
    }
    let Some(billed) = billed_tokens else {
        return false;
    };
    let Some(share) = cache_read_share else {
        return false;
    };
    if !share.is_finite() {
        return false;
    }
    billed >= compact_cost_token_threshold(context_window) && share < CACHE_MISS_COMPACT_SHARE
}

/// Detect provider context-window / prompt-too-long HTTP errors (`v0.1.80:compaction.ts`).
pub fn is_context_overflow_message(err: &str) -> bool {
    let lower = err.to_ascii_lowercase();
    [
        "context_length_exceeded",
        "maximum context length",
        "prompt is too long",
        "too many tokens",
        "exceeds the context window",
        "exceeds the maximum",
        "context window exceeded",
        "request_too_large",
        "input is too long",
        "token limit",
    ]
    .iter()
    .any(|kw| lower.contains(kw))
}

/// Reduced protection window when recovering from mid-turn context overflow.
pub fn overflow_protect_turns(messages: &[ReplayMessage]) -> usize {
    if protected_boundary(messages, PROTECT_TURNS) > 0 {
        PROTECT_TURNS
    } else if protected_boundary(messages, 1) > 0 {
        1
    } else {
        0
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileInventory {
    pub files_read: Vec<String>,
    pub files_modified: Vec<String>,
}

/// Deterministically extract read and modified file paths from tool calls (never relies on summarizer prose).
pub fn extract_file_inventory(messages: &[ReplayMessage]) -> FileInventory {
    let mut read_set = BTreeSet::new();
    let mut mod_set = BTreeSet::new();
    for msg in messages {
        let ReplayContent::Blocks(blocks) = &msg.content else {
            continue;
        };
        for block in blocks {
            if block.get("type").and_then(Value::as_str) != Some("tool_use") {
                continue;
            }
            let Some(name) = block.get("name").and_then(Value::as_str) else {
                continue;
            };
            let Some(input) = block.get("input") else {
                continue;
            };
            match name {
                "read_file" => {
                    if let Some(p) = input.get("path").and_then(Value::as_str) {
                        read_set.insert(p.to_string());
                    }
                }
                "read_files" => {
                    for p in crate::tools::fs_tools::extract_read_files_paths(input) {
                        read_set.insert(p.to_string());
                    }
                }
                "edit" | "edit_file" | "write_file" => {
                    if let Some(p) = input.get("path").and_then(Value::as_str) {
                        mod_set.insert(p.to_string());
                    }
                }
                "patch" => {
                    for p in crate::tools::patch::extract_patch_target_paths(input) {
                        mod_set.insert(p);
                    }
                }
                _ => {}
            }
        }
    }
    FileInventory {
        files_read: read_set.into_iter().collect(),
        files_modified: mod_set.into_iter().collect(),
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SummarizationPlan {
    pub evict_count: usize,
    pub start_index: usize,
    pub inventory: FileInventory,
    pub estimated_evicted_tokens: u64,
}

fn is_handoff_text(t: &str) -> bool {
    t.starts_with("<context-handoff") || t.starts_with("<compaction_handoff")
}

pub fn is_handoff_message(msg: &ReplayMessage) -> bool {
    match &msg.content {
        ReplayContent::Text(t) => is_handoff_text(t),
        ReplayContent::Blocks(blocks) => blocks.iter().any(|b| {
            b.get("type").and_then(Value::as_str) == Some("text")
                && b.get("text")
                    .and_then(Value::as_str)
                    .is_some_and(is_handoff_text)
        }),
    }
}

fn format_tool_use_for_summary(name: &str, input: Option<&Value>) -> String {
    const MAX_INPUT_CHARS: usize = 400;
    if let Some(obj) = input.and_then(Value::as_object) {
        if name == "patch" {
            let paths =
                crate::tools::patch::extract_patch_target_paths(&Value::Object(obj.clone()));
            return format!("tool_use patch(files={}, targets={paths:?})", paths.len());
        }
        if name == "write_file" {
            let path = obj.get("path").and_then(Value::as_str).unwrap_or("?");
            let content = obj.get("content").and_then(Value::as_str).unwrap_or("");
            let lines = content.lines().count();
            return format!(
                "tool_use write_file(path={path:?}, bytes={}, lines={lines})",
                content.len()
            );
        }
        if matches!(name, "edit" | "edit_file") {
            let path = obj.get("path").and_then(Value::as_str).unwrap_or("?");
            if let Some(edits) = obj.get("edits").and_then(Value::as_array) {
                let mut total_bytes = 0usize;
                let mut total_lines = 0usize;
                for item in edits {
                    if let Some(s) = item.get("new_text").and_then(Value::as_str) {
                        total_bytes += s.len();
                        total_lines += s.lines().count();
                    }
                }
                return format!(
                    "tool_use {name}(path={path:?}, edits={}, new_bytes={total_bytes}, new_lines={total_lines})",
                    edits.len()
                );
            }
            let old_text = obj.get("old_text").and_then(Value::as_str).unwrap_or("");
            let new_text = obj.get("new_text").and_then(Value::as_str).unwrap_or("");
            return format!(
                "tool_use {name}(path={path:?}, old_bytes={}, new_bytes={}, new_lines={})",
                old_text.len(),
                new_text.len(),
                new_text.lines().count()
            );
        }
    }
    let raw = input.unwrap_or(&Value::Null).to_string();
    let mut chars = raw.chars();
    let head: String = chars.by_ref().take(MAX_INPUT_CHARS).collect();
    if chars.next().is_some() {
        format!("tool_use {name}({head}…)")
    } else {
        format!("tool_use {name}({head})")
    }
}

fn extract_tool_result_text_for_summary(content: Option<&Value>) -> String {
    match content {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Array(items)) => {
            let mut parts = Vec::new();
            for item in items {
                if item.get("type").and_then(Value::as_str) == Some("text")
                    && let Some(t) = item.get("text").and_then(Value::as_str)
                {
                    parts.push(t);
                }
            }
            parts.join("\n")
        }
        _ => String::new(),
    }
}

/// Serialize evicted messages into a bounded plain-text transcript for summary compaction.
pub fn serialize_for_summary(messages: &[ReplayMessage], max_chars: usize) -> String {
    let cap = if max_chars == 0 {
        SUMMARY_SERIALIZE_MAX_CHARS
    } else {
        max_chars
    };
    let mut out = String::new();
    let mut out_chars = 0usize;
    for msg in messages {
        let role = match msg.role {
            MessageRole::User => "USER",
            MessageRole::Assistant => "ASSISTANT",
        };
        let chunk = match &msg.content {
            ReplayContent::Text(t) => format!("[{role}]\n{t}\n\n"),
            ReplayContent::Blocks(blocks) => {
                let mut lines = Vec::new();
                for b in blocks {
                    match b.get("type").and_then(Value::as_str).unwrap_or("") {
                        "text" => {
                            if let Some(t) = b.get("text").and_then(Value::as_str) {
                                lines.push(t.to_string());
                            }
                        }
                        "tool_use" => {
                            let name = b.get("name").and_then(Value::as_str).unwrap_or("tool");
                            lines.push(format_tool_use_for_summary(name, b.get("input")));
                        }
                        "tool_result" => {
                            let c = extract_tool_result_text_for_summary(b.get("content"));
                            let snippet: String = c.chars().take(600).collect();
                            lines.push(format!("tool_result: {snippet}"));
                        }
                        _ => {}
                    }
                }
                format!("[{role}]\n{}\n\n", lines.join("\n"))
            }
        };
        let chunk_chars = chunk.chars().count();
        if out_chars + chunk_chars > cap {
            let rem = cap.saturating_sub(out_chars);
            out.extend(chunk.chars().take(rem));
            break;
        }
        out.push_str(&chunk);
        out_chars += chunk_chars;
    }
    out
}

/// Build the cheap-lane summarization prompt for `v0.1.80` handoff compaction.
pub fn summary_prompt(serialized: &str, inventory: &FileInventory) -> String {
    let read_list = if inventory.files_read.is_empty() {
        "(none)".to_string()
    } else {
        inventory.files_read.join(", ")
    };
    let mod_list = if inventory.files_modified.is_empty() {
        "(none)".to_string()
    } else {
        inventory.files_modified.join(", ")
    };
    format!(
        "Summarize the following earlier conversation turns concisely for continuing the coding task.\n\
         Preserve the original user task, decisions, constraints, file paths, command results, errors, and open TODOs.\n\
         Do not invent facts. Files read: {read_list}. Files modified: {mod_list}.\n\n{serialized}"
    )
}

/// Format a deterministic `<context-handoff>` message carrying the summary + file inventory.
pub fn build_handoff_message(
    summary_body: &str,
    inventory: &FileInventory,
    sseq: u64,
) -> ReplayMessage {
    let mut sections = Vec::new();
    let trimmed = summary_body.trim();
    if !trimmed.is_empty() {
        sections.push(trimmed.to_string());
    }
    if !inventory.files_read.is_empty() || !inventory.files_modified.is_empty() {
        let mut inv_lines = vec!["<file-inventory>".to_string()];
        if !inventory.files_read.is_empty() {
            inv_lines.push(format!("read: {}", inventory.files_read.join(", ")));
        }
        if !inventory.files_modified.is_empty() {
            inv_lines.push(format!("modified: {}", inventory.files_modified.join(", ")));
        }
        inv_lines.push("</file-inventory>".to_string());
        sections.push(inv_lines.join("\n"));
    }
    let body = format!(
        "<context-handoff>\n{}\n</context-handoff>",
        sections.join("\n\n")
    );
    ReplayMessage {
        role: MessageRole::User,
        content: ReplayContent::Text(body),
        sseq,
        tokens: None,
    }
}

/// Why a summarization is being planned. `CacheCost` bypasses only the high-water gate;
/// `Manual` (`/compact`) additionally bypasses the minimum-eviction guards and may drop
/// protection to the critical tool-round window.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SummarizeMode {
    Auto,
    CacheCost,
    Manual,
}

/// Plan a bounded summarization span respecting `PROTECT_TURNS` and skipping
/// degenerate single-handoff re-summarization.
pub fn plan_summarization_span(
    messages: &[ReplayMessage],
    usable_window: u64,
    current_fill_tokens: u64,
    mode: SummarizeMode,
) -> Option<SummarizationPlan> {
    let manual = mode == SummarizeMode::Manual;
    let high_mark = water_mark(usable_window, HIGH_WATER);
    let low_mark = water_mark(usable_window, LOW_WATER);
    if mode == SummarizeMode::Auto && current_fill_tokens <= high_mark {
        return None;
    }

    let prompt_boundary = protected_boundary(messages, PROTECT_TURNS);
    let single_prompt_mode = prompt_boundary == 0;
    let critical = current_fill_tokens >= water_mark(usable_window, CRITICAL_SUMMARIZE_WATER);
    // Single-prompt sessions have no prompt boundary, so tool rounds define protection:
    // 6 rounds routinely (aligned with Stage 1 pruning), unconditionally 2 at critical
    // fill or for a manual compact. A boundary of 0 means every round is protected.
    let protected_start = if prompt_boundary > 0 {
        prompt_boundary
    } else if critical || manual {
        protected_tool_round_boundary(messages, CRITICAL_PROTECT_TOOL_ROUNDS)
    } else {
        protected_tool_round_boundary(messages, SUMMARIZE_PROTECT_TOOL_ROUNDS)
    };
    if protected_start == 0 {
        return None;
    }

    // Never summarize only the previous handoff alone.
    let start_index = 0;
    if messages.first().is_some_and(is_handoff_message) && protected_start <= 1 {
        return None;
    }

    let target_reclaim = if manual {
        1
    } else {
        current_fill_tokens.saturating_sub(low_mark).max(1)
    };
    let min_auto_batch = water_mark(usable_window, HIGH_WATER - LOW_WATER);
    let goal = if manual {
        target_reclaim
    } else {
        target_reclaim.max(min_auto_batch)
    };

    let mut acc = 0u64;
    let mut evict_count = 0usize;
    for (idx, msg) in messages[start_index..protected_start].iter().enumerate() {
        let tok = estimate_message_tokens(msg);
        if !(idx == 0 && is_handoff_message(msg)) {
            acc = acc.saturating_add(tok);
        }
        evict_count = idx + 1;
        if acc >= goal && idx + 1 < protected_start {
            let next_msg = &messages[start_index + evict_count];
            // Stop at a clean boundary so assistant tool_use isn't stranded before a user prompt
            // or split from its paired tool_result.
            let at_tool_round_cut = single_prompt_mode
                && evict_count > 1
                && next_msg.role == MessageRole::Assistant
                && is_tool_result_message(&messages[start_index + evict_count - 1]);
            if is_user_prompt(next_msg) || at_tool_round_cut {
                break;
            }
        }
    }

    if evict_count == 0 || (evict_count == 1 && is_handoff_message(&messages[start_index])) {
        return None;
    }
    // Degenerate-loop guard: an automatic summary that evicts too little leaves fill above
    // HIGH_WATER and would re-fire next turn (e.g. handoff + one small round). Critical
    // fill lowers — but never removes — the minimum, and replacing an existing handoff
    // must evict more than the handoff itself. Manual compacts are exempt.
    if !manual {
        let min_evict = if critical {
            water_mark(usable_window, CRITICAL_MIN_SUMMARIZE_EVICT_FRAC)
        } else {
            water_mark(usable_window, MIN_AUTO_SUMMARIZE_EVICT_FRAC)
        };
        if acc < min_evict {
            return None;
        }
        if critical
            && messages.first().is_some_and(is_handoff_message)
            && acc <= estimate_message_tokens(&messages[start_index])
        {
            return None;
        }
    }
    let inventory = extract_file_inventory(&messages[start_index..start_index + evict_count]);
    Some(SummarizationPlan {
        evict_count,
        start_index,
        inventory,
        estimated_evicted_tokens: acc,
    })
}

/// Last-resort truncation count keeping at least the protected window intact when possible.
pub fn plan_last_resort_truncation(
    messages: &[ReplayMessage],
    usable_window: u64,
    current_fill_tokens: u64,
) -> usize {
    let low_mark = water_mark(usable_window, LOW_WATER);
    let mut needed = current_fill_tokens.saturating_sub(low_mark);
    if needed == 0 {
        return 0;
    }
    let boundary = protected_boundary(messages, PROTECT_TURNS);
    let mut drop_count = 0usize;
    for idx in 0..boundary {
        needed = needed.saturating_sub(estimate_message_tokens(&messages[idx]));
        drop_count = idx + 1;
        if needed == 0 && drop_count < boundary && is_user_prompt(&messages[drop_count]) {
            break;
        }
    }
    drop_count
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EmergencyOverflowTarget {
    pub sseq: u64,
    pub block_index: usize,
    pub chars: usize,
}

const MIN_EMERGENCY_STUB_CHARS: usize = 256;
const IMAGE_BLOCK_EQUIV_CHARS: usize = 4_000;

/// Sanctioned mid-turn exception (P3): pick largest unstubbed block in the failing tail turn.
pub fn plan_emergency_overflow_stub(messages: &[ReplayMessage]) -> Option<EmergencyOverflowTarget> {
    let mut best: Option<EmergencyOverflowTarget> = None;
    for msg in messages.iter().rev().take(4) {
        let ReplayContent::Blocks(blocks) = &msg.content else {
            continue;
        };
        for (idx, block) in blocks.iter().enumerate() {
            let ty = block.get("type").and_then(Value::as_str).unwrap_or("");
            let stubbed = block
                .get("stubbed")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            if ty != "tool_result" || stubbed {
                continue;
            }
            let chars = match block.get("content") {
                Some(Value::String(s)) => s.chars().count(),
                Some(Value::Array(parts)) => parts
                    .iter()
                    .map(|part| {
                        let text_len = part
                            .get("text")
                            .and_then(Value::as_str)
                            .map_or(0, |s| s.chars().count());
                        let is_image = matches!(
                            part.get("type").and_then(Value::as_str),
                            Some("image" | "image_url" | "input_image")
                        );
                        text_len + if is_image { IMAGE_BLOCK_EQUIV_CHARS } else { 0 }
                    })
                    .sum(),
                _ => 0,
            };
            if chars < MIN_EMERGENCY_STUB_CHARS {
                continue;
            }
            if best.as_ref().is_none_or(|b| chars > b.chars) {
                best = Some(EmergencyOverflowTarget {
                    sseq: msg.sseq,
                    block_index: idx,
                    chars,
                });
            }
        }
    }
    best
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::MessageRole;

    #[test]
    fn emergency_overflow_stub_enforces_min_threshold_and_scores_images() {
        let tiny = vec![ReplayMessage {
            sseq: 1,
            role: MessageRole::User,
            content: ReplayContent::Blocks(vec![serde_json::json!({
                "type": "tool_result",
                "content": "short output"
            })]),
            tokens: None,
        }];
        assert!(plan_emergency_overflow_stub(&tiny).is_none());

        let multimodal = vec![ReplayMessage {
            sseq: 2,
            role: MessageRole::User,
            content: ReplayContent::Blocks(vec![
                serde_json::json!({
                    "type": "tool_result",
                    "content": "x".repeat(500)
                }),
                serde_json::json!({
                    "type": "tool_result",
                    "content": [
                        { "type": "text", "text": "screenshot" },
                        { "type": "image", "source": { "type": "base64", "data": "AAAA" } }
                    ]
                }),
            ]),
            tokens: None,
        }];
        let target = plan_emergency_overflow_stub(&multimodal).expect("expected image block");
        assert_eq!(target.sseq, 2);
        assert_eq!(target.block_index, 1);
        assert!(target.chars >= IMAGE_BLOCK_EQUIV_CHARS);
    }

    #[test]
    fn auto_summarize_rejects_degenerate_handoff_plus_small_round() {
        fn sized(
            sseq: u64,
            role: MessageRole,
            content: ReplayContent,
            tokens: u64,
        ) -> ReplayMessage {
            ReplayMessage {
                role,
                content,
                sseq,
                tokens: Some(tokens),
            }
        }
        let mut msgs = vec![build_handoff_message(
            "prior summary",
            &FileInventory::default(),
            1,
        )];
        for round in 0..12u64 {
            let a = 2 + round * 2;
            msgs.push(sized(
                a,
                MessageRole::Assistant,
                ReplayContent::Blocks(vec![serde_json::json!({
                    "type": "tool_use",
                    "id": format!("c{round}"),
                    "name": "bash",
                    "input": { "command": "ls" }
                })]),
                100,
            ));
            msgs.push(sized(
                a + 1,
                MessageRole::User,
                ReplayContent::Blocks(vec![serde_json::json!({
                    "type": "tool_result",
                    "tool_use_id": format!("c{round}"),
                    "content": "ok"
                })]),
                100,
            ));
        }

        // Auto mode at 85% fill: only 1_200 non-handoff tokens sit before the protected
        // window (newest 6 rounds), far below the 8% minimum eviction, so the plan that
        // used to re-fire every turn is rejected.
        assert!(plan_summarization_span(&msgs, 100_000, 85_000, SummarizeMode::Auto).is_none());
        // CacheCost bypasses the high-water gate but still enforces the minimum eviction.
        assert!(
            plan_summarization_span(&msgs, 100_000, 50_000, SummarizeMode::CacheCost).is_none()
        );
        // Manual compact is never blocked by the minimum and protects only 2 rounds.
        let manual = plan_summarization_span(&msgs, 100_000, 85_000, SummarizeMode::Manual)
            .expect("manual compact plan");
        assert_eq!(manual.evict_count, 3);
        assert_eq!(manual.start_index, 0);
        // Critical fill unconditionally protects only 2 rounds, but the lowered 3%
        // minimum still rejects this tiny handoff replacement (2_000 evicted < 3_000),
        // preventing a 1:1 summarize loop at >= 95% fill.
        assert!(plan_summarization_span(&msgs, 100_000, 96_000, SummarizeMode::Auto).is_none());
        // A genuinely large eviction still summarizes automatically, at routine and
        // critical fill alike.
        let mut big = msgs.clone();
        big[1].tokens = Some(20_000);
        big[2].tokens = Some(20_000);
        assert!(plan_summarization_span(&big, 100_000, 85_000, SummarizeMode::Auto).is_some());
        assert!(plan_summarization_span(&big, 100_000, 96_000, SummarizeMode::Auto).is_some());
        // CacheCost with a large eviction summarizes even below high-water.
        assert!(plan_summarization_span(&big, 100_000, 50_000, SummarizeMode::CacheCost).is_some());
    }
}
