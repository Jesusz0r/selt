//! Pure reclamation (pruning) planner and recovery receipt builder.
//!
//! Clears bulky tool results and thinking blocks behind `PROTECT_TURNS` using
//! 80% -> 60% hysteresis before ever resorting to summarization.

use std::collections::BTreeMap;

use serde_json::Value;

use crate::compaction::{
    HIGH_WATER, LOW_WATER, PROTECT_TURNS, estimate_message_tokens, protected_boundary,
};
use crate::session::{
    PruneAction, ReclaimOriginal, ReclaimRecovery, ReclaimTarget, ReplayContent, ReplayMessage,
    SessionReclaimReceipt, session_block_metrics,
};

pub const PRUNE_MIN_CHARS: usize = 2_048;
pub const MAX_RECEIPT_TARGETS: usize = 256;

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
        "read_file" => obj
            .get("path")
            .and_then(Value::as_str)
            .map(|p| format!("read_file {p}")),
        "grep" => obj
            .get("pattern")
            .and_then(Value::as_str)
            .map(|p| format!("grep {p}")),
        "glob" => obj
            .get("pattern")
            .and_then(Value::as_str)
            .map(|p| format!("glob {p}")),
        _ => None,
    }
}

/// Walk newest -> oldest strictly behind `protect_turns` and collect prune picks
/// whenever total tokens cross `HIGH_WATER * usable_window`, stopping once `<= LOW_WATER`.
pub fn plan_reclamation(messages: &[ReplayMessage], opts: &ReclaimPlanOptions) -> Vec<PrunePick> {
    let msg_tokens: u64 = messages.iter().map(estimate_message_tokens).sum();
    let est_fill = opts
        .system_tokens
        .saturating_add(opts.tool_schema_tokens)
        .saturating_add(msg_tokens);
    let fill = opts.billed_tokens.map_or(est_fill, |b| b.max(est_fill));
    let high_mark = (opts.usable_window as f64 * HIGH_WATER).floor() as u64;
    let low_mark = (opts.usable_window as f64 * LOW_WATER).floor() as u64;
    if fill <= high_mark {
        return Vec::new();
    }

    let boundary = protected_boundary(messages, opts.protect_turns);
    if boundary == 0 {
        return Vec::new();
    }

    let tool_meta = tool_metadata_by_call_id(messages);
    let mut need_reclaim = fill.saturating_sub(low_mark);
    let mut picks = Vec::new();

    'outer: for msg in messages[..boundary].iter().rev() {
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

        for (block_idx, block) in blocks.iter().enumerate().rev() {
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
                if chars < PRUNE_MIN_CHARS {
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
                let reclaimed = estimate_reclaim_tokens(chars);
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
