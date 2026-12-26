//! Pure reclamation (pruning) planner and recovery receipt builder.
//!
//! Clears bulky tool results and thinking blocks behind `PROTECT_TURNS` using
//! 80% -> 60% hysteresis before ever resorting to summarization.

use std::collections::{BTreeMap, BTreeSet};

use serde_json::Value;

use crate::compaction::{
    HIGH_WATER, IMAGE_TOKEN_ESTIMATE, LOW_WATER, PROTECT_TURNS, compaction_pressure,
    estimate_message_tokens, protected_boundary, protected_tool_round_boundary,
    tail_tokens_after_last_assistant,
};
use crate::session::{
    PruneAction, ReclaimOriginal, ReclaimRecovery, ReclaimTarget, ReplayContent, ReplayMessage,
    SessionReclaimReceipt, session_block_metrics,
};

pub const PRUNE_MIN_CHARS: usize = 2_048;
pub const MAX_RECEIPT_TARGETS: usize = 256;
pub const PRUNE_COOLDOWN_TURNS: usize = 2;
/// Hysteresis high-water count of image-bearing `tool_result` blocks before pruning older screenshots.
pub const IMAGE_PRUNE_HIGH_COUNT: usize = 6;
/// Number of newest image-bearing `tool_result` blocks kept intact after an image prune pass.
pub const IMAGE_PRUNE_LOW_COUNT: usize = 2;

/// Cooldown tracker preventing back-to-back cache-busting prunes unless headroom is critical.
#[derive(Debug, Clone, Default)]
pub struct PruneCooldown {
    last_prune_turn: Option<usize>,
}

impl PruneCooldown {
    pub fn record_prune(&mut self, turn: usize) {
        self.last_prune_turn = Some(turn);
    }

    pub fn holds(&self, turn: usize, fill_tokens: u64, usable_window: u64) -> bool {
        let Some(last) = self.last_prune_turn else {
            return false;
        };
        let critical = (usable_window as f64 * 0.92).floor() as u64;
        if fill_tokens >= critical {
            return false;
        }
        turn.saturating_sub(last) < PRUNE_COOLDOWN_TURNS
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

/// Walk oldest -> newest strictly behind `protect_turns` (`v0.1.80:reclaim.ts:pickPruneTargets`)
/// and collect prune picks whenever total tokens cross `HIGH_WATER * usable_window`,
/// stopping once reclaimed tokens reduce fill to `<= LOW_WATER`.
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
    let high_mark = (opts.usable_window as f64 * HIGH_WATER).floor() as u64;
    let low_mark = (opts.usable_window as f64 * LOW_WATER).floor() as u64;
    if fill <= high_mark {
        return Vec::new();
    }

    let boundary = protected_boundary(messages, opts.protect_turns)
        .max(protected_tool_round_boundary(messages, 2));
    if boundary == 0 {
        return Vec::new();
    }

    let tool_meta = tool_metadata_by_call_id(messages);
    let local_excess = est_fill.saturating_sub(low_mark);
    let billed_excess = fill.saturating_sub(low_mark);
    let mut need_reclaim = if local_excess > 0 {
        local_excess.min(billed_excess)
    } else {
        billed_excess
    };
    let mut picks = Vec::new();

    'outer: for msg in &messages[..boundary] {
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
