//! Pure reclamation (pruning) planner and recovery receipt builder.
//!
//! Clears bulky tool results and thinking blocks behind `PROTECT_TURNS` using
//! 80% -> 60% hysteresis before ever resorting to summarization.

use std::collections::{BTreeMap, BTreeSet};

use serde_json::Value;

pub use crate::compaction::PROTECT_TOOL_ROUNDS;
use crate::compaction::{
    CRITICAL_PROTECT_TOOL_ROUNDS, CRITICAL_SUMMARIZE_WATER, HIGH_WATER, IMAGE_TOKEN_ESTIMATE,
    LOW_WATER, PROTECT_TURNS, compaction_pressure, estimate_message_tokens, protected_boundary,
    protected_tool_round_boundary, tail_tokens_after_last_assistant, water_mark,
};
use crate::session::{
    PruneAction, ReclaimOriginal, ReclaimRecovery, ReclaimTarget, ReplayContent, ReplayMessage,
    SessionReclaimReceipt, session_block_metrics,
};

pub const PRUNE_MIN_CHARS: usize = 2_048;
pub const MAX_RECEIPT_TARGETS: usize = 256;
pub const PRUNE_COOLDOWN_TURNS: usize = 6;
pub const SUMMARIZE_COOLDOWN_TURNS: usize = 6;
/// Turns a critical-fill automatic summarize must wait after the previous summarize
/// (unless fill reaches the usable-window ceiling), preventing every-turn 1:1 loops.
pub const CRITICAL_SUMMARIZE_BACKOFF_TURNS: usize = 2;
const READ_PROTECT_TOOL_ROUNDS: usize = 10;
const CRITICAL_PRUNE_WATER: f64 = 0.92;
const MIN_PRUNE_BATCH_FRAC: f64 = 0.04;
/// Hysteresis high-water count of image-bearing `tool_result` blocks before pruning older screenshots.
pub const IMAGE_PRUNE_HIGH_COUNT: usize = 6;
/// Number of newest image-bearing `tool_result` blocks kept intact after an image prune pass.
pub const IMAGE_PRUNE_LOW_COUNT: usize = 2;

/// Cooldown tracker preventing back-to-back cache-busting prunes/summaries unless headroom
/// is critical.
#[derive(Debug, Clone, Default)]
pub struct PruneCooldown {
    last_prune_turn: Option<usize>,
    last_summarize_turn: Option<usize>,
}

impl PruneCooldown {
    pub fn record_prune(&mut self, turn: usize) {
        self.last_prune_turn = Some(turn);
    }

    pub fn record_summarize(&mut self, turn: usize) {
        self.last_summarize_turn = Some(turn);
    }

    /// Latest cache-busting revision of either kind; below critical fill the two
    /// cooldowns are cross-coupled so a prune cannot be followed 2 turns later by a
    /// summarize (or vice versa) for a second cache bust.
    fn latest_revision_turn(&self) -> Option<usize> {
        match (self.last_prune_turn, self.last_summarize_turn) {
            (Some(p), Some(s)) => Some(p.max(s)),
            (Some(p), None) => Some(p),
            (None, Some(s)) => Some(s),
            (None, None) => None,
        }
    }

    fn within_cooldown(turn: usize, last: usize, cooldown_turns: usize) -> bool {
        turn.checked_sub(last).is_some_and(|d| d < cooldown_turns)
    }

    pub fn holds(&self, turn: usize, fill_tokens: u64, usable_window: u64) -> bool {
        let Some(last) = self.latest_revision_turn() else {
            return false;
        };
        if fill_tokens >= water_mark(usable_window, CRITICAL_PRUNE_WATER) {
            return false;
        }
        Self::within_cooldown(turn, last, PRUNE_COOLDOWN_TURNS)
    }

    pub fn summarize_holds(&self, turn: usize, fill_tokens: u64, usable_window: u64) -> bool {
        if fill_tokens >= water_mark(usable_window, CRITICAL_SUMMARIZE_WATER) {
            // Critical fill bypasses the routine cross-coupled cooldown, but a
            // summarize on the previous turn still backs off for
            // `CRITICAL_SUMMARIZE_BACKOFF_TURNS` (unless at the overflow ceiling),
            // so consecutive every-turn critical summarizations cannot loop.
            if fill_tokens >= usable_window {
                return false;
            }
            let Some(last) = self.last_summarize_turn else {
                return false;
            };
            return Self::within_cooldown(turn, last, CRITICAL_SUMMARIZE_BACKOFF_TURNS);
        }
        let Some(last) = self.latest_revision_turn() else {
            return false;
        };
        Self::within_cooldown(turn, last, SUMMARIZE_COOLDOWN_TURNS)
    }
}

/// Prune estimator uses `ceil(chars / 4)` to estimate reclaimed space.
pub fn estimate_reclaim_tokens(chars: usize) -> u64 {
    (chars as u64).div_ceil(4)
}

#[derive(Debug, Clone)]
pub struct ReclaimPlanOptions {
    pub system_tokens: u64,
    pub tool_schema_tokens: u64,
    pub usable_window: u64,
    pub protect_turns: usize,
    pub billed_tokens: Option<u64>,
}

impl Default for ReclaimPlanOptions {
    fn default() -> Self {
        Self {
            system_tokens: 0,
            tool_schema_tokens: 0,
            usable_window: 128_000,
            protect_turns: PROTECT_TURNS,
            billed_tokens: None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PrunePick {
    pub target: ReclaimTarget,
    pub reclaimed_tokens: u64,
}

fn tool_metadata_by_call_id(
    messages: &[ReplayMessage],
) -> BTreeMap<String, (String, Option<String>)> {
    let mut map = BTreeMap::new();
    for msg in messages {
        let ReplayContent::Blocks(blocks) = &msg.content else {
            continue;
        };
        for block in blocks {
            if block.get("type").and_then(Value::as_str) != Some("tool_use") {
                continue;
            }
            let Some(id) = block.get("id").and_then(Value::as_str) else {
                continue;
            };
            let name = block
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or("tool")
                .to_string();
            let repro = repro_command_for_call(&name, block.get("input"));
            map.insert(id.to_string(), (name, repro));
        }
    }
    map
}

fn repro_command_for_call(name: &str, input: Option<&Value>) -> Option<String> {
    let obj = input?.as_object()?;
    match name {
        "bash" => obj
            .get("command")
            .and_then(Value::as_str)
            .map(ToString::to_string),
        "read_file" => {
            let path = obj.get("path").and_then(Value::as_str)?;
            let mut cmd = format!("read_file {path}");
            let start = obj.get("start_line").and_then(Value::as_u64);
            let end = obj.get("end_line").and_then(Value::as_u64);
            match (start, end) {
                (Some(s), Some(e)) => cmd.push_str(&format!(" lines {s}-{e}")),
                (Some(s), None) => cmd.push_str(&format!(" start_line={s}")),
                (None, Some(e)) => cmd.push_str(&format!(" end_line={e}")),
                (None, None) => {
                    if let Some(off) = obj.get("offset").and_then(Value::as_u64) {
                        cmd.push_str(&format!(" offset={off}"));
                    }
                }
            }
            Some(cmd)
        }
        "read_files" => {
            let items: Vec<String> = crate::tools::fs_tools::extract_read_files_targets(input?)
                .into_iter()
                .map(|t| t.format_compact())
                .collect();
            if items.is_empty() {
                None
            } else {
                Some(format!("read_files {}", items.join(" ")))
            }
        }
        "grep" => {
            let pattern = obj.get("pattern").and_then(Value::as_str)?;
            let mut cmd = format!("grep {pattern}");
            if let Some(path) = obj
                .get("path")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
            {
                cmd.push_str(&format!(" path={path}"));
            } else if let Some(paths) = obj.get("paths").and_then(Value::as_array) {
                let items: Vec<&str> = paths
                    .iter()
                    .filter_map(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .collect();
                if !items.is_empty() {
                    cmd.push_str(&format!(" paths={}", items.join(",")));
                }
            }
            if let Some(glob) = obj
                .get("glob")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
            {
                cmd.push_str(&format!(" glob={glob}"));
            }
            if let Some(globs) = obj.get("globs").and_then(Value::as_array) {
                let items: Vec<&str> = globs
                    .iter()
                    .filter_map(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .collect();
                if !items.is_empty() {
                    cmd.push_str(&format!(" globs={}", items.join(",")));
                }
            }
            if obj.get("case_insensitive").and_then(Value::as_bool) == Some(true) {
                cmd.push_str(" -i");
            }
            if obj.get("files_only").and_then(Value::as_bool) == Some(true) {
                cmd.push_str(" -l");
            }
            if let Some(ctx) = obj
                .get("context")
                .and_then(Value::as_u64)
                .filter(|&n| n > 0)
            {
                cmd.push_str(&format!(" -C {ctx}"));
            }
            Some(cmd)
        }
        "glob" => {
            let pattern = obj.get("pattern").and_then(Value::as_str)?;
            let mut cmd = format!("glob {pattern}");
            if let Some(path) = obj
                .get("path")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
            {
                cmd.push_str(&format!(" path={path}"));
            }
            Some(cmd)
        }
        _ => None,
    }
}

/// Walk oldest -> newest strictly behind the protected boundary and collect prune picks
/// whenever total tokens cross `HIGH_WATER * usable_window`, stopping once reclaimed tokens
/// reduce fill to `<= LOW_WATER`. Noisy/ephemeral blocks (thinking, non-file-read tool
/// results) are reclaimed in a first pass; `read_file`/`read_files` results only in a second
/// pass behind an extra recency guard, so recently read sources survive while being edited.
pub fn plan_reclamation(messages: &[ReplayMessage], opts: &ReclaimPlanOptions) -> Vec<PrunePick> {
    let msg_tokens: u64 = messages.iter().map(estimate_message_tokens).sum();
    let est_fill = opts
        .system_tokens
        .saturating_add(opts.tool_schema_tokens)
        .saturating_add(msg_tokens);
    let fill = compaction_pressure(
        est_fill,
        opts.billed_tokens,
        tail_tokens_after_last_assistant(messages),
    );
    let high_mark = water_mark(opts.usable_window, HIGH_WATER);
    let low_mark = water_mark(opts.usable_window, LOW_WATER);
    if fill <= high_mark {
        return Vec::new();
    }

    let critical = fill >= water_mark(opts.usable_window, CRITICAL_PRUNE_WATER);
    let prompt_boundary = protected_boundary(messages, opts.protect_turns);
    // A boundary of 0 means there are no more rounds than the protection count, so
    // every round is protected — never fall back to a smaller protection count, which
    // would invert the guard exactly when the history is shortest.
    let tool_boundary = if critical {
        protected_tool_round_boundary(messages, CRITICAL_PROTECT_TOOL_ROUNDS)
    } else {
        protected_tool_round_boundary(messages, PROTECT_TOOL_ROUNDS)
    };
    let boundary = prompt_boundary.max(tool_boundary);
    if boundary == 0 {
        return Vec::new();
    }
    // File reads get an extra recency guard so recently read sources stay intact while the
    // model edits them. In a multi-prompt session, completed older prompts behind
    // `PROTECT_TURNS` may still have their reads pruned (`rounds_10` floored at
    // `prompt_boundary`); in a single-prompt session the 10-round guard is absolute
    // (0 when <= 10 rounds exist, so recent reads are never pruned).
    let read_boundary = if critical {
        boundary
    } else {
        let rounds_10 = protected_tool_round_boundary(messages, READ_PROTECT_TOOL_ROUNDS);
        if prompt_boundary > 0 {
            boundary.min(rounds_10.max(prompt_boundary))
        } else {
            boundary.min(rounds_10)
        }
    };

    let tool_meta = tool_metadata_by_call_id(messages);
    let local_excess = est_fill.saturating_sub(low_mark);
    let billed_excess = fill.saturating_sub(low_mark);
    let mut need_reclaim = if local_excess > 0 {
        local_excess.min(billed_excess)
    } else {
        billed_excess
    };
    let mut picks = Vec::new();

    // Two passes, oldest -> newest: pass 1 reclaims thinking and non-file-read tool results;
    // pass 2 (only while `need_reclaim > 0`) reclaims file reads behind `read_boundary`.
    for pass in 0..2 {
        let limit = if pass == 0 { boundary } else { read_boundary };
        if need_reclaim == 0 || picks.len() >= MAX_RECEIPT_TARGETS {
            break;
        }
        'outer: for msg in &messages[..limit] {
            let ReplayContent::Blocks(blocks) = &msg.content else {
                continue;
            };
            let visible_blocks = blocks
                .iter()
                .filter(|b| {
                    !matches!(
                        b.get("type").and_then(Value::as_str),
                        Some("thinking" | "redacted_thinking")
                    )
                })
                .count();

            for (block_idx, block) in blocks.iter().enumerate() {
                if picks.len() >= MAX_RECEIPT_TARGETS || need_reclaim == 0 {
                    break 'outer;
                }
                let Some(ty) = block.get("type").and_then(Value::as_str) else {
                    continue;
                };
                if pass == 1 && ty != "tool_result" {
                    continue;
                }
                let Some((bytes, chars, sha256)) = session_block_metrics(block) else {
                    continue;
                };
                if ty == "thinking" || ty == "redacted_thinking" {
                    if visible_blocks == 0 || chars < PRUNE_MIN_CHARS {
                        continue;
                    }
                    let reclaimed = estimate_reclaim_tokens(chars);
                    picks.push(PrunePick {
                        target: ReclaimTarget {
                            sseq: msg.sseq,
                            block_index: block_idx,
                            action: PruneAction::Drop,
                            original: ReclaimOriginal {
                                bytes,
                                chars,
                                sha256,
                            },
                            recovery: ReclaimRecovery {
                                tool: ty.to_string(),
                                repro: None,
                            },
                        },
                        reclaimed_tokens: reclaimed,
                    });
                    need_reclaim = need_reclaim.saturating_sub(reclaimed);
                } else if ty == "tool_result" {
                    if block
                        .get("stubbed")
                        .and_then(Value::as_bool)
                        .unwrap_or(false)
                    {
                        continue;
                    }
                    let nested_images = count_tool_result_images(block);
                    if chars < PRUNE_MIN_CHARS && nested_images == 0 {
                        continue;
                    }
                    let call_id = block
                        .get("tool_use_id")
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    let (tool_name, repro) = tool_meta
                        .get(call_id)
                        .cloned()
                        .unwrap_or_else(|| ("tool".to_string(), None));
                    let is_file_read = matches!(tool_name.as_str(), "read_file" | "read_files");
                    if pass == 0 && is_file_read {
                        continue;
                    }
                    if pass == 1 && !is_file_read {
                        continue;
                    }
                    let reclaimed = estimate_reclaim_tokens(chars)
                        .saturating_add(nested_images.saturating_mul(IMAGE_TOKEN_ESTIMATE));
                    picks.push(PrunePick {
                        target: ReclaimTarget {
                            sseq: msg.sseq,
                            block_index: block_idx,
                            action: PruneAction::Stub,
                            original: ReclaimOriginal {
                                bytes,
                                chars,
                                sha256,
                            },
                            recovery: ReclaimRecovery {
                                tool: tool_name,
                                repro,
                            },
                        },
                        reclaimed_tokens: reclaimed,
                    });
                    need_reclaim = need_reclaim.saturating_sub(reclaimed);
                }
            }
        }
    }

    picks.sort_by_key(|p| (p.target.sseq, p.target.block_index));
    // A cache-busting revision must reclaim a worthwhile batch unless fill is critical.
    if !critical {
        let total_reclaimed: u64 = picks.iter().map(|p| p.reclaimed_tokens).sum();
        let min_batch = water_mark(opts.usable_window, MIN_PRUNE_BATCH_FRAC);
        if total_reclaimed < min_batch {
            return Vec::new();
        }
    }
    picks
}

fn count_tool_result_images(block: &Value) -> u64 {
    let Some(items) = block.get("content").and_then(Value::as_array) else {
        return 0;
    };
    items
        .iter()
        .filter(|item| item.get("type").and_then(Value::as_str) == Some("image"))
        .count() as u64
}

/// Prompt-cache-safe hysteresis image reclamation: once total images across unstubbed
/// `tool_result` and top-level user `"image"` blocks exceed `IMAGE_PRUNE_HIGH_COUNT`, drop
/// images from the oldest blocks down to `IMAGE_PRUNE_LOW_COUNT`, preserving accompanying text.
/// Skips any `(sseq, block_index)` present in `exclude_targets` (e.g. already targeted by `Stub`).
pub fn plan_image_reclamation(
    messages: &[ReplayMessage],
    exclude_targets: &BTreeSet<(u64, usize)>,
) -> Vec<PrunePick> {
    plan_image_reclamation_to_limit(
        messages,
        exclude_targets,
        IMAGE_PRUNE_HIGH_COUNT,
        IMAGE_PRUNE_LOW_COUNT,
    )
}

/// Drops images from the oldest image-bearing blocks (`tool_result` or top-level `"image"`)
/// whenever total unstubbed images exceed `high_count`, stopping once remaining images
/// reach `<= low_count`.
pub fn plan_image_reclamation_to_limit(
    messages: &[ReplayMessage],
    exclude_targets: &BTreeSet<(u64, usize)>,
    high_count: usize,
    low_count: usize,
) -> Vec<PrunePick> {
    let mut image_blocks: Vec<(u64, usize, &Value, u64)> = Vec::new();
    let mut total_images = 0usize;
    for msg in messages {
        let ReplayContent::Blocks(blocks) = &msg.content else {
            continue;
        };
        for (block_idx, block) in blocks.iter().enumerate() {
            if exclude_targets.contains(&(msg.sseq, block_idx)) {
                continue;
            }
            let btype = block.get("type").and_then(Value::as_str);
            let img_count = match btype {
                Some("image") => 1u64,
                Some("tool_result")
                    if !block
                        .get("stubbed")
                        .and_then(Value::as_bool)
                        .unwrap_or(false) =>
                {
                    count_tool_result_images(block)
                }
                _ => 0,
            };
            if img_count > 0 {
                total_images = total_images.saturating_add(img_count as usize);
                image_blocks.push((msg.sseq, block_idx, block, img_count));
            }
        }
    }
    if total_images <= high_count {
        return Vec::new();
    }
    let tool_meta = tool_metadata_by_call_id(messages);
    let mut picks = Vec::new();
    let mut remaining_images = total_images;
    for (sseq, block_idx, block, img_count) in image_blocks {
        if remaining_images <= low_count || picks.len() >= MAX_RECEIPT_TARGETS {
            break;
        }
        let Some((bytes, chars, sha256)) = session_block_metrics(block) else {
            continue;
        };
        let call_id = block
            .get("tool_use_id")
            .and_then(Value::as_str)
            .unwrap_or("");
        let (tool_name, repro) = tool_meta
            .get(call_id)
            .cloned()
            .unwrap_or_else(|| ("preview".to_string(), None));
        picks.push(PrunePick {
            target: ReclaimTarget {
                sseq,
                block_index: block_idx,
                action: PruneAction::DropImages,
                original: ReclaimOriginal {
                    bytes,
                    chars,
                    sha256,
                },
                recovery: ReclaimRecovery {
                    tool: tool_name,
                    repro,
                },
            },
            reclaimed_tokens: img_count.saturating_mul(IMAGE_TOKEN_ESTIMATE),
        });
        remaining_images = remaining_images.saturating_sub(img_count as usize);
    }
    picks
}

/// Package `PrunePick` targets into a durable receipt ready for `StoredSessionRecord::Revision`.
pub fn build_reclaim_receipt(
    revision_id: impl Into<String>,
    picks: &[PrunePick],
) -> SessionReclaimReceipt {
    SessionReclaimReceipt {
        revision_id: revision_id.into(),
        targets: picks.iter().map(|p| p.target.clone()).collect(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::MessageRole;
    use serde_json::json;

    /// Single-prompt history: one user prompt followed by `rounds` tool rounds where odd
    /// rounds call `bash` and even rounds call `read_file`. Round `k` assistant has
    /// `sseq = 2k`, its tool_result `sseq = 2k + 1`.
    fn single_prompt_history(
        rounds: u64,
        tr_chars: usize,
        thinking_chars: usize,
    ) -> Vec<ReplayMessage> {
        let mut msgs = vec![ReplayMessage {
            role: MessageRole::User,
            content: ReplayContent::Text("task".to_string()),
            sseq: 1,
            tokens: None,
        }];
        for k in 1..=rounds {
            let tool = if k.is_multiple_of(2) {
                "read_file"
            } else {
                "bash"
            };
            let mut blocks = Vec::new();
            if thinking_chars > 0 {
                blocks.push(json!({
                    "type": "thinking",
                    "thinking": "T".repeat(thinking_chars),
                    "signature": "sig"
                }));
            }
            blocks.push(json!({
                "type": "tool_use",
                "id": format!("c{k}"),
                "name": tool,
                "input": { "command": "ls", "path": "src/lib.rs" }
            }));
            msgs.push(ReplayMessage {
                role: MessageRole::Assistant,
                content: ReplayContent::Blocks(blocks),
                sseq: 2 * k,
                tokens: None,
            });
            msgs.push(ReplayMessage {
                role: MessageRole::User,
                content: ReplayContent::Blocks(vec![json!({
                    "type": "tool_result",
                    "tool_use_id": format!("c{k}"),
                    "content": "X".repeat(tr_chars)
                })]),
                sseq: 2 * k + 1,
                tokens: None,
            });
        }
        msgs
    }

    fn opts(system_tokens: u64, usable_window: u64) -> ReclaimPlanOptions {
        ReclaimPlanOptions {
            system_tokens,
            tool_schema_tokens: 0,
            usable_window,
            protect_turns: PROTECT_TURNS,
            billed_tokens: None,
        }
    }

    #[test]
    fn cooldowns_hold_six_turns_unless_critical() {
        assert_eq!(PRUNE_COOLDOWN_TURNS, 6);
        assert_eq!(SUMMARIZE_COOLDOWN_TURNS, 6);
        let mut cd = PruneCooldown::default();
        assert!(!cd.holds(1, 82_000, 100_000));
        assert!(!cd.summarize_holds(1, 82_000, 100_000));
        cd.record_prune(3);
        cd.record_summarize(3);
        assert!(cd.holds(8, 82_000, 100_000));
        assert!(!cd.holds(9, 82_000, 100_000));
        assert!(
            !cd.holds(4, 95_000, 100_000),
            ">= 92% fill bypasses prune cooldown"
        );
        assert!(cd.summarize_holds(8, 82_000, 100_000));
        assert!(!cd.summarize_holds(9, 82_000, 100_000));
        assert!(
            cd.summarize_holds(4, 94_000, 100_000),
            "94% is below the 95% summarize critical water"
        );
        // At critical fill the routine cooldown is bypassed, but a summarize on the
        // previous turn still backs off for 2 turns unless at the overflow ceiling.
        assert!(
            cd.summarize_holds(4, 96_000, 100_000),
            "critical backoff holds one turn after a summarize"
        );
        assert!(
            !cd.summarize_holds(5, 96_000, 100_000),
            "critical backoff expires 2 turns after a summarize"
        );
        assert!(
            !cd.summarize_holds(4, 100_000, 100_000),
            "fill at the usable-window ceiling bypasses the critical backoff"
        );

        // Cross-coupling below critical fill: either revision kind holds both gates.
        let mut prune_only = PruneCooldown::default();
        prune_only.record_prune(3);
        assert!(
            prune_only.summarize_holds(4, 82_000, 100_000),
            "a recent prune blocks summarize below critical fill"
        );
        assert!(!prune_only.summarize_holds(9, 82_000, 100_000));
        let mut summarize_only = PruneCooldown::default();
        summarize_only.record_summarize(3);
        assert!(
            summarize_only.holds(4, 82_000, 100_000),
            "a recent summarize blocks prune below critical fill"
        );
        assert!(!summarize_only.holds(9, 82_000, 100_000));
        // A backwards turn never satisfies the checked-sub cooldown.
        assert!(!cd.holds(2, 82_000, 100_000));
    }

    #[test]
    fn reclamation_stubs_noisy_blocks_before_recent_reads() {
        // 12 rounds at ~61k estimated tokens in a 70k window: above HIGH_WATER (56k),
        // below the 92% critical water (64.4k), so the read recency guard applies.
        let msgs = single_prompt_history(12, 12_000, 3_000);
        let picks = plan_reclamation(&msgs, &opts(0, 70_000));
        assert!(!picks.is_empty(), "expected a worthwhile prune batch");

        // Picks stay deterministically ordered by (sseq, block_index).
        for pair in picks.windows(2) {
            let a = (pair[0].target.sseq, pair[0].target.block_index);
            let b = (pair[1].target.sseq, pair[1].target.block_index);
            assert!(a < b, "picks out of order: {a:?} then {b:?}");
        }
        let has_pick = |sseq: u64, block_index: usize| {
            picks
                .iter()
                .any(|p| p.target.sseq == sseq && p.target.block_index == block_index)
        };

        // Pass 1: thinking blocks and bash results in rounds 1-6 (behind the 6-round guard).
        for k in 1..=6u64 {
            assert!(has_pick(2 * k, 0), "thinking of round {k} should be pruned");
        }
        for tr_sseq in [3u64, 7, 11] {
            assert!(
                has_pick(tr_sseq, 0),
                "bash result sseq {tr_sseq} should be pruned"
            );
        }
        // Pass 2 reaches only reads behind the 10-round guard: round 2's result stubbed,
        // rounds 4 and 6 (3-5 rounds back) preserved intact.
        assert!(
            has_pick(5, 0),
            "oldest read_file result should be pruned in pass 2"
        );
        assert!(
            !has_pick(9, 0),
            "round 4 read_file result must be preserved"
        );
        assert!(
            !has_pick(13, 0),
            "round 6 read_file result must be preserved"
        );
    }

    #[test]
    fn tiny_prune_batches_are_skipped_below_critical_fill() {
        // 8 rounds of 5k-char results reclaim only 1_250 tokens each; the two candidates
        // behind the guard total 2_500, below the 4%-of-window (4_000) minimum batch.
        let msgs = single_prompt_history(8, 5_000, 0);
        assert!(
            plan_reclamation(&msgs, &opts(68_000, 100_000)).is_empty(),
            "sub-4% prune batch must not bust the cache below critical fill"
        );
        // At critical fill (>= 92%) protection drops to the newest 2 rounds and the same
        // results are worth taking: rounds 1-6 on both passes, sorted by sseq.
        let picks = plan_reclamation(&msgs, &opts(80_000, 100_000));
        let sseqs: Vec<u64> = picks.iter().map(|p| p.target.sseq).collect();
        assert_eq!(sseqs, vec![3, 5, 7, 9, 11, 13]);
    }

    #[test]
    fn single_prompt_histories_within_protection_are_never_pruned_below_critical() {
        // 4 rounds in a 70k window at ~60k fill (above HIGH_WATER, below the 92%
        // critical water): the 6-round boundary is 0, so every round is protected and
        // no fallback to 2-round protection may reach rounds 1-2.
        let msgs = single_prompt_history(4, 12_000, 3_000);
        assert!(
            plan_reclamation(&msgs, &opts(40_000, 70_000)).is_empty(),
            "boundary 0 must never fall back to a smaller protection count"
        );
        // At critical fill the same history protects only the newest 2 rounds.
        let picks = plan_reclamation(&msgs, &opts(50_000, 70_000));
        assert!(!picks.is_empty(), "critical fill prunes behind 2 rounds");
    }
}
