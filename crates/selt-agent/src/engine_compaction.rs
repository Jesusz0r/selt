//! Pre-request compaction pipeline, mid-turn overflow recovery, pending server-tool
//! detection, and turn meter formatting (`v0.1.80:agent-core/main.ts`).

use std::collections::BTreeSet;

use serde_json::Value;

use crate::compaction::{
    HIGH_WATER, PROTECT_TURNS, build_handoff_message, compaction_pressure, estimate_message_tokens,
    overflow_protect_turns, plan_emergency_overflow_stub, plan_last_resort_truncation,
    plan_summarization_span, serialize_for_summary, should_compact_for_cache_cost_ext,
};
use crate::projection::RequestOverlays;
use crate::reclaim::{PruneCooldown, ReclaimPlanOptions, build_reclaim_receipt, plan_reclamation};
use crate::session::{
    MessageRole, PruneAction, ReclaimOriginal, ReclaimRecovery, ReclaimTarget, ReplayContent,
    ReplayMessage, SessionBundle, SessionRevisionKind, StoredSessionRecord, session_block_metrics,
};

pub struct CompactionCtx<'a> {
    pub bundle: &'a SessionBundle,
    pub history: &'a mut Vec<ReplayMessage>,
    pub overlays: &'a mut RequestOverlays,
    pub next_seq: &'a mut u64,
    pub cooldown: &'a mut PruneCooldown,
    pub system_tokens: u64,
    pub tool_schema_tokens: u64,
    pub usable_window: u64,
    pub turn: usize,
    pub last_billed: Option<u64>,
    pub cache_share: Option<f64>,
    pub followed_revision: bool,
}

fn alloc(next_seq: &mut u64) -> u64 {
    let s = *next_seq;
    *next_seq += 1;
    s
}

fn replay_and_retain(
    bundle: &SessionBundle,
    history: &mut Vec<ReplayMessage>,
    overlays: &mut RequestOverlays,
) -> Result<(), String> {
    *history = bundle.replay(None)?.messages;
    let keep: BTreeSet<u64> = history.iter().map(|m| m.sseq).collect();
    overlays.retain_sseqs(&keep);
    Ok(())
}

fn estimated_fill(history: &[ReplayMessage], system_tokens: u64, tool_schema_tokens: u64) -> u64 {
    let msg_tok: u64 = history.iter().map(estimate_message_tokens).sum();
    system_tokens
        .saturating_add(tool_schema_tokens)
        .saturating_add(msg_tok)
}

pub type SummaryFn<'a> = &'a mut dyn FnMut(&[ReplayMessage]) -> Option<String>;

/// Run the 3-stage pre-request compaction pipeline:
/// 1) Reclaim (hysteresis 80% -> 60%, gated by `PruneCooldown`),
/// 2) Summarization handoff (optional summary-model `summarizer` with deterministic fallback),
/// 3) Last-resort truncation if still above `usable_window`.
///
/// Returns `true` if any durable revision was persisted.
pub fn pre_request_compact_with_summarizer(
    ctx: &mut CompactionCtx<'_>,
    summarizer: Option<SummaryFn<'_>>,
) -> Result<bool, String> {
    let mut revised = false;
    let est = estimated_fill(ctx.history, ctx.system_tokens, ctx.tool_schema_tokens);
    let fill = compaction_pressure(est, ctx.last_billed, 0);

    // Stage 1: Reclaim bulky tool results / thinking blocks behind PROTECT_TURNS.
    if !ctx.cooldown.holds(ctx.turn, fill, ctx.usable_window) {
        let picks = plan_reclamation(
            ctx.history,
            &ReclaimPlanOptions {
                system_tokens: ctx.system_tokens,
                tool_schema_tokens: ctx.tool_schema_tokens,
                usable_window: ctx.usable_window,
                protect_turns: PROTECT_TURNS,
                billed_tokens: ctx.last_billed,
            },
        );
        if !picks.is_empty() {
            let sseq = alloc(ctx.next_seq);
            let rev_id = format!("rev-{sseq}");
            let receipt = build_reclaim_receipt(rev_id, &picks);
            ctx.bundle.append_record(&StoredSessionRecord::Revision {
                storage_seq: sseq,
                revision: SessionRevisionKind::Prune {
                    revision_id: receipt.revision_id,
                    targets: receipt.targets,
                },
            })?;
            replay_and_retain(ctx.bundle, ctx.history, ctx.overlays)?;
            ctx.cooldown.record_prune(ctx.turn);
            revised = true;
        }
    }

    // Stage 2: High-water or cache-cost-driven summarization handoff.
    let est_after = estimated_fill(ctx.history, ctx.system_tokens, ctx.tool_schema_tokens);
    let fill_after = if revised {
        est_after
    } else {
        compaction_pressure(est_after, ctx.last_billed, 0)
    };
    let high_mark = (ctx.usable_window as f64 * HIGH_WATER).floor() as u64;
    let cost_trigger = should_compact_for_cache_cost_ext(
        ctx.last_billed,
        ctx.cache_share,
        Some(ctx.usable_window),
        ctx.followed_revision || revised,
    );
    if (fill_after > high_mark || cost_trigger)
        && let Some(plan) = plan_summarization_span(
            ctx.history,
            ctx.usable_window,
            fill_after,
            cost_trigger && fill_after <= high_mark,
        )
    {
        let evicted_slice = &ctx.history[plan.start_index..plan.start_index + plan.evict_count];
        let digest = summarizer
            .and_then(|f| f(evicted_slice))
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| serialize_for_summary(evicted_slice, 4_000));
        let sseq = alloc(ctx.next_seq);
        let handoff = build_handoff_message(&digest, &plan.inventory, sseq);
        ctx.bundle.append_record(&StoredSessionRecord::Revision {
            storage_seq: sseq,
            revision: SessionRevisionKind::Summarize {
                evicted: plan.evict_count,
                message: handoff,
            },
        })?;
        replay_and_retain(ctx.bundle, ctx.history, ctx.overlays)?;
        revised = true;
    }

    // Stage 3: Ceiling last-resort truncation when still above usable_window.
    let est_ceil = estimated_fill(ctx.history, ctx.system_tokens, ctx.tool_schema_tokens);
    if est_ceil > ctx.usable_window {
        let drop_n = plan_last_resort_truncation(ctx.history, ctx.usable_window, est_ceil);
        if drop_n > 0 {
            let sseq = alloc(ctx.next_seq);
            ctx.bundle.append_record(&StoredSessionRecord::Revision {
                storage_seq: sseq,
                revision: SessionRevisionKind::Truncate {
                    dropped: drop_n,
                    message: None,
                },
            })?;
            replay_and_retain(ctx.bundle, ctx.history, ctx.overlays)?;
            revised = true;
        }
    }

    Ok(revised)
}

/// Sanctioned mid-turn overflow recovery (P3): stub largest tail tool_result or truncate
/// with reduced `overflow_protect_turns`. Returns `true` if history shrunk for a single retry.
pub fn recover_from_context_overflow(ctx: &mut CompactionCtx<'_>) -> Result<bool, String> {
    let protect = overflow_protect_turns(ctx.history);
    let picks = plan_reclamation(
        ctx.history,
        &ReclaimPlanOptions {
            system_tokens: ctx.system_tokens,
            tool_schema_tokens: ctx.tool_schema_tokens,
            usable_window: (ctx.usable_window / 2).max(1_024),
            protect_turns: protect,
            billed_tokens: Some(ctx.usable_window.saturating_mul(2)),
        },
    );
    if !picks.is_empty() {
        let sseq = alloc(ctx.next_seq);
        let rev_id = format!("rev-overflow-{sseq}");
        let receipt = build_reclaim_receipt(rev_id, &picks);
        ctx.bundle.append_record(&StoredSessionRecord::Revision {
            storage_seq: sseq,
            revision: SessionRevisionKind::Prune {
                revision_id: receipt.revision_id,
                targets: receipt.targets,
            },
        })?;
        replay_and_retain(ctx.bundle, ctx.history, ctx.overlays)?;
        return Ok(true);
    }

    // Emergency stub of largest unstubbed tail tool_result.
    if let Some(target) = plan_emergency_overflow_stub(ctx.history)
        && let Some(msg) = ctx.history.iter().find(|m| m.sseq == target.sseq)
        && let ReplayContent::Blocks(blocks) = &msg.content
        && let Some(block) = blocks.get(target.block_index)
        && let Some((bytes, chars, sha256)) = session_block_metrics(block)
    {
        let sseq = alloc(ctx.next_seq);
        let rev_id = format!("rev-emerg-{sseq}");
        ctx.bundle.append_record(&StoredSessionRecord::Revision {
            storage_seq: sseq,
            revision: SessionRevisionKind::Prune {
                revision_id: rev_id,
                targets: vec![ReclaimTarget {
                    sseq: target.sseq,
                    block_index: target.block_index,
                    action: PruneAction::Stub,
                    original: ReclaimOriginal {
                        bytes,
                        chars,
                        sha256,
                    },
                    recovery: ReclaimRecovery {
                        tool: "tool".to_string(),
                        repro: None,
                    },
                }],
            },
        })?;
        replay_and_retain(ctx.bundle, ctx.history, ctx.overlays)?;
        return Ok(true);
    }

    // Last resort: drop oldest turn(s) when at least 2 messages exist.
    if ctx.history.len() > 2 {
        let sseq = alloc(ctx.next_seq);
        ctx.bundle.append_record(&StoredSessionRecord::Revision {
            storage_seq: sseq,
            revision: SessionRevisionKind::Truncate {
                dropped: 1,
                message: None,
            },
        })?;
        replay_and_retain(ctx.bundle, ctx.history, ctx.overlays)?;
        return Ok(true);
    }

    Ok(false)
}

/// True when the latest assistant turn contains an Anthropic `server_tool_use`
/// without a corresponding `web_search_tool_result`.
pub fn history_has_pending_server_tools(history: &[ReplayMessage]) -> bool {
    let Some(last) = history.last() else {
        return false;
    };
    if last.role != MessageRole::Assistant {
        return false;
    }
    let ReplayContent::Blocks(blocks) = &last.content else {
        return false;
    };
    let mut started = BTreeSet::new();
    let mut completed = BTreeSet::new();
    for b in blocks {
        match b.get("type").and_then(Value::as_str) {
            Some("server_tool_use") => {
                if let Some(id) = b.get("id").and_then(Value::as_str) {
                    started.insert(id.to_string());
                }
            }
            Some("web_search_tool_result") => {
                if let Some(id) = b.get("tool_use_id").and_then(Value::as_str) {
                    completed.insert(id.to_string());
                }
            }
            _ => {}
        }
    }
    started.iter().any(|id| !completed.contains(id))
}

/// Format compact `[meter]` line with input/output tokens, context fill %, cache share %,
/// optional USD cost, elapsed duration, rolling recent-10 cache share, and cache flips.
#[allow(clippy::too_many_arguments)]
pub fn format_turn_meter_full(
    turns: usize,
    total_in: u64,
    output_tokens: u64,
    usable_window: u64,
    cache_share: Option<f64>,
    cost_usd: Option<f64>,
    elapsed_ms: Option<u64>,
    recent10_share: Option<f64>,
    unexpected_flips: u64,
) -> String {
    let share_str = cache_share
        .map(|s| format!("{:.0}%", s * 100.0))
        .unwrap_or_else(|| "--".to_string());
    let ctx_pct = if usable_window > 0 {
        ((total_in as f64 / usable_window as f64) * 100.0).round() as u64
    } else {
        0
    };
    let mut line = format!(
        "[meter] turn {turns} · in={total_in} out={output_tokens} · ctx {ctx_pct}% · cache {share_str}"
    );
    if let Some(r10) = recent10_share {
        line.push_str(&format!(" (r10 {:.0}%)", r10 * 100.0));
    }
    if unexpected_flips > 0 {
        line.push_str(&format!(" · flips {unexpected_flips}"));
    }
    if let Some(usd) = cost_usd {
        if usd >= 0.01 {
            line.push_str(&format!(" · ${usd:.3}"));
        } else {
            line.push_str(&format!(" · ${usd:.4}"));
        }
    }
    if let Some(ms) = elapsed_ms {
        if ms >= 1_000 {
            line.push_str(&format!(" · {:.1}s", ms as f64 / 1_000.0));
        } else {
            line.push_str(&format!(" · {ms}ms"));
        }
    }
    line
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IncompleteRetryKind {
    EmptyResponse,
    IntentOnly,
}

pub struct StreamTurnCtx<'a, T: crate::protocol::client::ProviderTransport> {
    pub retry_recovery: Option<IncompleteRetryKind>,
    pub transport: &'a T,
    pub provider: crate::providers::ProviderId,
    pub protocol: crate::providers::ProviderProtocol,
    pub route_url: &'a str,
    pub model: &'a str,
    pub system: &'a str,
    pub tools: &'a [Value],
    pub max_tokens: u64,
    pub effort: crate::models::EffortLevel,
    pub effort_control: crate::models::EffortControl,
    pub session_id: &'a str,
    pub include_anthropic_web_search: bool,
    pub read_only: bool,
    pub cache_identity: Option<&'a crate::cache_policy::CacheIdentity>,
    pub cancel: &'a std::sync::atomic::AtomicBool,
}

/// Stream one model turn with automatic single-retry recovery on context overflow errors.
pub fn stream_turn_with_overflow_recovery<T: crate::protocol::client::ProviderTransport>(
    stream_ctx: &StreamTurnCtx<'_, T>,
    compact_ctx: &mut CompactionCtx<'_>,
    followed_revision: &mut bool,
    on_event: &mut dyn FnMut(crate::engine::EngineEvent),
) -> Result<crate::protocol::wire::ModelResponse, String> {
    let mut overflow_retried = false;
    loop {
        let mut projected = crate::projection::project_request_messages(
            compact_ctx.history,
            compact_ctx.overlays.entries(),
        );
        if let Some(kind) = stream_ctx.retry_recovery {
            // Request-only: never store engine guidance as a user instruction.
            let guidance = match kind {
                IncompleteRetryKind::IntentOnly => {
                    "[Recovery] Instead of announcing work, take the next authorized step or give the answer or blocker. No new permissions."
                }
                IncompleteRetryKind::EmptyResponse => {
                    "[Recovery] Your previous turn produced no visible text or tool call. Execute the next authorized tool call or reply concisely with your result or blocker. No new permissions."
                }
            };
            projected.messages.push(crate::projection::WireMessage {
                role: MessageRole::User,
                content: Value::String(guidance.into()),
            });
        }
        let cache_flags = crate::cache_policy::resolve_route_cache_flags(
            stream_ctx.transport.cache_gate(),
            stream_ctx.provider,
            stream_ctx.protocol,
            stream_ctx.route_url,
            stream_ctx.model,
        );
        let params = crate::protocol::wire::TurnRequestParams {
            provider: stream_ctx.provider,
            protocol: stream_ctx.protocol,
            model: stream_ctx.model,
            system: stream_ctx.system,
            messages: &projected.messages,
            tools: stream_ctx.tools,
            max_tokens: stream_ctx.max_tokens,
            effort: stream_ctx.effort,
            effort_control: stream_ctx.effort_control,
            session_id: stream_ctx.session_id,
            include_anthropic_web_search: stream_ctx.include_anthropic_web_search,
            read_only: stream_ctx.read_only,
            cache_identity: stream_ctx.cache_identity,
            anthropic_cache_markers: cache_flags.anthropic_cache_markers,
            prompt_cache_key: cache_flags.prompt_cache_key,
            prompt_cache_options: cache_flags.prompt_cache_options,
            prompt_cache_breakpoints: cache_flags.prompt_cache_breakpoints,
        };
        match stream_ctx
            .transport
            .stream_turn(&params, stream_ctx.cancel, &mut |delta| match delta {
                crate::protocol::wire::StreamDelta::Thinking(t) => {
                    on_event(crate::engine::EngineEvent::ThinkingDelta(t))
                }
                crate::protocol::wire::StreamDelta::Text(t) => {
                    on_event(crate::engine::EngineEvent::TextDelta(t))
                }
                crate::protocol::wire::StreamDelta::ToolCallStart { .. }
                | crate::protocol::wire::StreamDelta::ToolCallDelta { .. } => {}
            }) {
            Ok(resp) => return Ok(resp),
            Err(err)
                if !overflow_retried && crate::compaction::is_context_overflow_message(&err) =>
            {
                overflow_retried = true;
                compact_ctx.followed_revision = true;
                if recover_from_context_overflow(compact_ctx)? {
                    *followed_revision = true;
                    continue;
                }
                return Err(err);
            }
            Err(err) => return Err(err),
        }
    }
}

pub fn run_builtin_batch(
    tool_ctx: &crate::tools::ToolContext,
    batch: &[(usize, String, Value)],
) -> Vec<(usize, crate::tools::ToolExecResult)> {
    std::thread::scope(|scope| {
        let handles: Vec<(usize, _)> = batch
            .iter()
            .map(|(idx, name, inp)| {
                let idx_copy = *idx;
                let name_ref = name.as_str();
                let h = scope
                    .spawn(move || crate::tools::execute_builtin_tool(tool_ctx, name_ref, inp));
                (idx_copy, h)
            })
            .collect();
        handles
            .into_iter()
            .map(|(idx_copy, h)| {
                let res = h.join().unwrap_or_else(|_| {
                    crate::tools::ToolExecResult::err("error: worker panicked")
                });
                (idx_copy, res)
            })
            .collect()
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn append_turn(bundle: &SessionBundle, next_seq: &mut u64, call_id: &str, payload_len: usize) {
        let user_seq = alloc(next_seq);
        bundle
            .append_record(&StoredSessionRecord::Message {
                storage_seq: user_seq,
                message: ReplayMessage {
                    role: MessageRole::User,
                    content: ReplayContent::Text(format!("turn {call_id}")),
                    sseq: user_seq,
                    tokens: None,
                },
            })
            .unwrap();
        let asst_seq = alloc(next_seq);
        bundle
            .append_record(&StoredSessionRecord::Message {
                storage_seq: asst_seq,
                message: ReplayMessage {
                    role: MessageRole::Assistant,
                    content: ReplayContent::Blocks(vec![json!({
                        "type": "tool_use",
                        "id": call_id,
                        "name": "read_file",
                        "input": { "path": "src/lib.rs" }
                    })]),
                    sseq: asst_seq,
                    tokens: None,
                },
            })
            .unwrap();
        let tool_seq = alloc(next_seq);
        bundle
            .append_record(&StoredSessionRecord::Message {
                storage_seq: tool_seq,
                message: ReplayMessage {
                    role: MessageRole::User,
                    content: ReplayContent::Blocks(vec![json!({
                        "type": "tool_result",
                        "tool_use_id": call_id,
                        "content": "x".repeat(payload_len)
                    })]),
                    sseq: tool_seq,
                    tokens: None,
                },
            })
            .unwrap();
    }

    #[test]
    fn resumed_session_prunes_without_duplicate_recovery_revision() {
        let dir = std::env::temp_dir().join(format!(
            "selt-agent-prune-resume-{}",
            uuid::Uuid::new_v4().simple()
        ));
        let bundle = SessionBundle::new(&dir);
        let mut next_seq = 1u64;

        // First process run: 4 bulky turns so early tool_results sit behind PROTECT_TURNS.
        for i in 1..=4 {
            append_turn(&bundle, &mut next_seq, &format!("c{i}"), 4_000);
        }

        let mut history = bundle.replay(None).unwrap().messages;
        let mut overlays = RequestOverlays::default();
        let mut cooldown = PruneCooldown::default();
        let revised_1 = pre_request_compact_with_summarizer(
            &mut CompactionCtx {
                bundle: &bundle,
                history: &mut history,
                overlays: &mut overlays,
                next_seq: &mut next_seq,
                cooldown: &mut cooldown,
                system_tokens: 1_000,
                tool_schema_tokens: 0,
                usable_window: 4_000,
                turn: 1,
                last_billed: Some(3_600),
                cache_share: None,
                followed_revision: false,
            },
            None,
        )
        .expect("first prune should succeed");
        assert!(revised_1, "expected first prune revision");

        // Simulate app restart / session resume with fresh in-memory state and more bulky turns.
        let replayed = bundle.replay(None).expect("replay after first prune");
        let mut resumed_next_seq = replayed.last_seq + 1;
        for i in 5..=8 {
            append_turn(&bundle, &mut resumed_next_seq, &format!("c{i}"), 4_000);
        }
        let mut resumed_history = bundle.replay(None).unwrap().messages;
        let mut resumed_overlays = RequestOverlays::default();
        let mut resumed_cooldown = PruneCooldown::default();

        let revised_2 = pre_request_compact_with_summarizer(
            &mut CompactionCtx {
                bundle: &bundle,
                history: &mut resumed_history,
                overlays: &mut resumed_overlays,
                next_seq: &mut resumed_next_seq,
                cooldown: &mut resumed_cooldown,
                system_tokens: 1_000,
                tool_schema_tokens: 0,
                usable_window: 4_000,
                turn: 1,
                last_billed: Some(3_600),
                cache_share: None,
                followed_revision: false,
            },
            None,
        )
        .expect("resumed prune must not collide with prior revision_id");
        assert!(revised_2, "expected second prune revision after resume");

        // Overflow recovery after another resume also emits a unique monotonic revision_id.
        let replayed2 = bundle.replay(None).expect("replay after resumed prune");
        let mut ov_history = replayed2.messages;
        let mut ov_next_seq = replayed2.last_seq + 1;
        let mut ov_overlays = RequestOverlays::default();
        let mut ov_cooldown = PruneCooldown::default();
        let shrunk = recover_from_context_overflow(&mut CompactionCtx {
            bundle: &bundle,
            history: &mut ov_history,
            overlays: &mut ov_overlays,
            next_seq: &mut ov_next_seq,
            cooldown: &mut ov_cooldown,
            system_tokens: 1_000,
            tool_schema_tokens: 0,
            usable_window: 4_000,
            turn: 1,
            last_billed: None,
            cache_share: None,
            followed_revision: false,
        })
        .expect("overflow recovery after resume must succeed");
        assert!(shrunk);
        bundle
            .replay(None)
            .expect("final replay after multiple resumed revisions must succeed");

        let _ = std::fs::remove_dir_all(&dir);
    }
}
