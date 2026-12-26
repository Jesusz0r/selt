//! Pre-request compaction pipeline, mid-turn overflow recovery, pending server-tool
//! detection, and turn meter formatting (`v0.1.80:agent-core/main.ts`).

use std::collections::BTreeSet;

use serde_json::Value;

use crate::compaction::{
    FileInventory, HIGH_WATER, LOW_WATER, PROTECT_TURNS, SummarizeMode, build_handoff_message,
    compaction_pressure, estimate_message_tokens, is_tool_result_message, is_user_prompt,
    overflow_protect_turns, plan_emergency_overflow_stub, plan_last_resort_truncation,
    plan_summarization_span, serialize_for_summary, should_compact_for_cache_cost_ext,
    tail_tokens_after_last_assistant, water_mark,
};
use crate::projection::{ImageBase64Cache, RequestOverlays};
use crate::reclaim::{
    MAX_RECEIPT_TARGETS, PruneCooldown, ReclaimPlanOptions, build_reclaim_receipt,
    plan_image_reclamation, plan_image_reclamation_to_limit, plan_reclamation,
};
use crate::session::{
    MessageRole, PruneAction, ReclaimOriginal, ReclaimRecovery, ReclaimTarget, ReplayContent,
    ReplayMessage, SessionBundle, SessionRevisionKind, StoredSessionRecord,
    apply_revision_in_memory, session_block_metrics,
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
    pub suppress_cache_cost_compact: bool,
    pub session_id: Option<&'a str>,
    pub cwd: Option<&'a std::path::Path>,
}

fn alloc(next_seq: &mut u64) -> u64 {
    let s = *next_seq;
    *next_seq += 1;
    s
}

fn apply_revision_and_retain(
    history: &mut Vec<ReplayMessage>,
    overlays: &mut RequestOverlays,
    storage_seq: u64,
    revision: &SessionRevisionKind,
    session_id: Option<&str>,
    cwd: Option<&std::path::Path>,
) -> Result<(), String> {
    apply_revision_in_memory(history, storage_seq, revision)?;
    let keep: BTreeSet<u64> = history.iter().map(|m| m.sseq).collect();
    overlays.retain_sseqs(&keep);
    if let (Some(sid), Some(root)) = (session_id, cwd) {
        crate::tools::fs_tools::clear_injected_path_rules(Some(sid), Some(root));
    }
    Ok(())
}

fn estimated_fill(history: &[ReplayMessage], system_tokens: u64, tool_schema_tokens: u64) -> u64 {
    let msg_tok: u64 = history.iter().map(estimate_message_tokens).sum();
    system_tokens
        .saturating_add(tool_schema_tokens)
        .saturating_add(msg_tok)
}

pub type SummaryFn<'a> = &'a mut dyn FnMut(&[ReplayMessage], &FileInventory) -> Option<String>;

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
    let mut reclaimed_tokens = 0u64;
    let est = estimated_fill(ctx.history, ctx.system_tokens, ctx.tool_schema_tokens);
    let fill = compaction_pressure(
        est,
        ctx.last_billed,
        tail_tokens_after_last_assistant(ctx.history),
    );

    // Stage 1: Reclaim bulky tool results / thinking blocks behind PROTECT_TURNS,
    // combined in one atomic revision with hysteresis image pruning (`DropImages`).
    let text_picks = if !ctx.cooldown.holds(ctx.turn, fill, ctx.usable_window) {
        plan_reclamation(
            ctx.history,
            &ReclaimPlanOptions {
                system_tokens: ctx.system_tokens,
                tool_schema_tokens: ctx.tool_schema_tokens,
                usable_window: ctx.usable_window,
                protect_turns: PROTECT_TURNS,
                billed_tokens: ctx.last_billed,
            },
        )
    } else {
        Vec::new()
    };
    let exclude_targets: BTreeSet<(u64, usize)> = text_picks
        .iter()
        .map(|p| (p.target.sseq, p.target.block_index))
        .collect();
    let image_picks = plan_image_reclamation(ctx.history, &exclude_targets);
    let mut combined_picks = text_picks;
    combined_picks.extend(image_picks);
    combined_picks.truncate(MAX_RECEIPT_TARGETS);
    if !combined_picks.is_empty() {
        reclaimed_tokens = combined_picks.iter().map(|p| p.reclaimed_tokens).sum();
        let sseq = alloc(ctx.next_seq);
        let rev_id = format!("rev-{sseq}");
        let receipt = build_reclaim_receipt(rev_id, &combined_picks);
        let revision = SessionRevisionKind::Prune {
            revision_id: receipt.revision_id,
            targets: receipt.targets,
        };
        ctx.bundle.append_record(&StoredSessionRecord::Revision {
            storage_seq: sseq,
            revision: revision.clone(),
        })?;
        apply_revision_and_retain(
            ctx.history,
            ctx.overlays,
            sseq,
            &revision,
            ctx.session_id,
            ctx.cwd,
        )?;
        // Any committed Stage 1 revision (text or image-only) starts the cooldown.
        ctx.cooldown.record_prune(ctx.turn);
        revised = true;
    }

    // Stage 2: High-water or cache-cost-driven summarization handoff.
    let est_after = estimated_fill(ctx.history, ctx.system_tokens, ctx.tool_schema_tokens);
    let fill_after = if revised {
        if ctx.last_billed.is_some_and(|b| b > 0) {
            fill.saturating_sub(reclaimed_tokens)
        } else {
            est_after
        }
    } else {
        compaction_pressure(
            est_after,
            ctx.last_billed,
            tail_tokens_after_last_assistant(ctx.history),
        )
    };
    let high_mark = water_mark(ctx.usable_window, HIGH_WATER);
    let cost_trigger = should_compact_for_cache_cost_ext(
        ctx.last_billed,
        ctx.cache_share,
        Some(ctx.usable_window),
        ctx.followed_revision || ctx.suppress_cache_cost_compact || revised,
    );
    // Automatic and cache-cost summarization both honor the summarize cooldown
    // (`summarize_holds` itself bypasses at critical fill except for its 2-turn
    // anti-loop backoff); manual `/compact` never reaches this pipeline and is
    // never blocked. `CacheCost` bypasses only the high-water gate inside the
    // planner, never the cooldown or minimum-eviction guards.
    let summarize_blocked = ctx
        .cooldown
        .summarize_holds(ctx.turn, fill_after, ctx.usable_window);
    let summarize_mode = if cost_trigger && fill_after <= high_mark {
        SummarizeMode::CacheCost
    } else {
        SummarizeMode::Auto
    };
    if (fill_after > high_mark || cost_trigger)
        && !summarize_blocked
        && let Some(plan) =
            plan_summarization_span(ctx.history, ctx.usable_window, fill_after, summarize_mode)
    {
        let evicted_slice = &ctx.history[plan.start_index..plan.start_index + plan.evict_count];
        let digest = summarizer
            .and_then(|f| f(evicted_slice, &plan.inventory))
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| serialize_for_summary(evicted_slice, 4_000));
        let sseq = alloc(ctx.next_seq);
        let handoff = build_handoff_message(&digest, &plan.inventory, sseq);
        let revision = SessionRevisionKind::Summarize {
            evicted: plan.evict_count,
            message: handoff,
        };
        ctx.bundle.append_record(&StoredSessionRecord::Revision {
            storage_seq: sseq,
            revision: revision.clone(),
        })?;
        apply_revision_and_retain(
            ctx.history,
            ctx.overlays,
            sseq,
            &revision,
            ctx.session_id,
            ctx.cwd,
        )?;
        ctx.cooldown.record_summarize(ctx.turn);
        revised = true;
    }

    // Stage 3: Ceiling last-resort truncation when still above usable_window.
    let est_ceil = estimated_fill(ctx.history, ctx.system_tokens, ctx.tool_schema_tokens);
    if est_ceil > ctx.usable_window {
        let drop_n = plan_last_resort_truncation(ctx.history, ctx.usable_window, est_ceil);
        if drop_n > 0 {
            let sseq = alloc(ctx.next_seq);
            let revision = SessionRevisionKind::Truncate {
                dropped: drop_n,
                message: None,
            };
            ctx.bundle.append_record(&StoredSessionRecord::Revision {
                storage_seq: sseq,
                revision: revision.clone(),
            })?;
            apply_revision_and_retain(
                ctx.history,
                ctx.overlays,
                sseq,
                &revision,
                ctx.session_id,
                ctx.cwd,
            )?;
            revised = true;
        }
    }

    Ok(revised)
}

/// Sanctioned mid-turn overflow recovery (P3): aggressively drop older images first,
/// then stub largest tail tool_result or truncate with reduced `overflow_protect_turns`.
/// Returns `true` if history shrunk for a single retry.
pub fn recover_from_context_overflow(ctx: &mut CompactionCtx<'_>) -> Result<bool, String> {
    let img_picks = plan_image_reclamation_to_limit(ctx.history, &BTreeSet::new(), 1, 1);
    if !img_picks.is_empty() {
        let sseq = alloc(ctx.next_seq);
        let rev_id = format!("rev-overflow-img-{sseq}");
        let receipt = build_reclaim_receipt(rev_id, &img_picks);
        let revision = SessionRevisionKind::Prune {
            revision_id: receipt.revision_id,
            targets: receipt.targets,
        };
        ctx.bundle.append_record(&StoredSessionRecord::Revision {
            storage_seq: sseq,
            revision: revision.clone(),
        })?;
        apply_revision_and_retain(
            ctx.history,
            ctx.overlays,
            sseq,
            &revision,
            ctx.session_id,
            ctx.cwd,
        )?;
        return Ok(true);
    }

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
        let revision = SessionRevisionKind::Prune {
            revision_id: receipt.revision_id,
            targets: receipt.targets,
        };
        ctx.bundle.append_record(&StoredSessionRecord::Revision {
            storage_seq: sseq,
            revision: revision.clone(),
        })?;
        apply_revision_and_retain(
            ctx.history,
            ctx.overlays,
            sseq,
            &revision,
            ctx.session_id,
            ctx.cwd,
        )?;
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
        let revision = SessionRevisionKind::Prune {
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
        };
        ctx.bundle.append_record(&StoredSessionRecord::Revision {
            storage_seq: sseq,
            revision: revision.clone(),
        })?;
        apply_revision_and_retain(
            ctx.history,
            ctx.overlays,
            sseq,
            &revision,
            ctx.session_id,
            ctx.cwd,
        )?;
        return Ok(true);
    }

    // Last resort: drop whole (assistant, tool_result) pairs / turns until below LOW_WATER,
    // never splitting a pair or dropping only 1 tiny message.
    if let Some((dropped, preserved)) = plan_overflow_truncate(
        ctx.history,
        ctx.system_tokens,
        ctx.tool_schema_tokens,
        ctx.usable_window,
    ) {
        let sseq = alloc(ctx.next_seq);
        let revision = SessionRevisionKind::Truncate {
            dropped,
            message: preserved,
        };
        ctx.bundle.append_record(&StoredSessionRecord::Revision {
            storage_seq: sseq,
            revision: revision.clone(),
        })?;
        apply_revision_and_retain(
            ctx.history,
            ctx.overlays,
            sseq,
            &revision,
            ctx.session_id,
            ctx.cwd,
        )?;
        return Ok(true);
    }

    Ok(false)
}

fn plan_overflow_truncate(
    history: &[ReplayMessage],
    system_tokens: u64,
    tool_schema_tokens: u64,
    usable_window: u64,
) -> Option<(usize, Option<ReplayMessage>)> {
    if history.len() <= 2 {
        return None;
    }
    let low_mark = water_mark(usable_window, LOW_WATER);
    let keep_tail = if history.len() >= 2
        && history[history.len() - 2].role == MessageRole::Assistant
        && is_tool_result_message(&history[history.len() - 1])
    {
        2
    } else {
        1
    };
    let max_drop = history.len().saturating_sub(keep_tail);
    let mut cursor = 0usize;
    let mut drop_n = 0usize;

    while cursor < max_drop {
        let next_cursor = if cursor + 1 < history.len()
            && history[cursor].role == MessageRole::Assistant
            && is_tool_result_message(&history[cursor + 1])
        {
            cursor + 2
        } else if is_user_prompt(&history[cursor]) {
            if cursor + 2 < history.len()
                && history[cursor + 1].role == MessageRole::Assistant
                && is_tool_result_message(&history[cursor + 2])
            {
                cursor + 3
            } else if cursor + 1 < history.len()
                && history[cursor + 1].role == MessageRole::Assistant
            {
                cursor + 2
            } else {
                cursor + 1
            }
        } else {
            cursor + 1
        };

        if next_cursor > max_drop {
            break;
        }
        cursor = next_cursor;
        drop_n = cursor;

        let keep_first = drop_n > 1
            && drop_n < history.len()
            && !is_user_prompt(&history[drop_n])
            && is_user_prompt(&history[0]);
        let mut remaining = estimated_fill(&history[drop_n..], system_tokens, tool_schema_tokens);
        if keep_first {
            remaining = remaining.saturating_add(estimate_message_tokens(&history[0]));
        }
        if remaining <= low_mark {
            break;
        }
    }

    if drop_n == 0 {
        // E.g. len == 3: [User, Asst(tool_use), User(tool_result)] -> drop the whole pair while
        // preserving the active user prompt so history shrinks without stranding a half-pair.
        if history.len() == 3
            && is_user_prompt(&history[0])
            && history[1].role == MessageRole::Assistant
            && is_tool_result_message(&history[2])
        {
            return Some((3, Some(history[0].clone())));
        }
        return None;
    }

    let preserved = if drop_n > 1
        && drop_n < history.len()
        && !is_user_prompt(&history[drop_n])
        && is_user_prompt(&history[0])
    {
        Some(history[0].clone())
    } else {
        None
    };
    Some((drop_n, preserved))
}

/// True when `blocks` contains an Anthropic `server_tool_use`
/// without a corresponding `web_search_tool_result`.
pub fn blocks_have_pending_server_tools(blocks: &[Value]) -> bool {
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
    blocks_have_pending_server_tools(blocks)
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

/// Format minimal `[meter] ` line persisted into tool-result history for the model
/// (~18 bytes vs ~81 bytes for the UI meter) while preserving the `[meter] ` filter
/// prefix and `open_previews=` tracking without mutating cached history.
pub fn format_model_turn_meter(
    turns: usize,
    total_in: u64,
    usable_window: u64,
    open_preview_tabs: &[String],
) -> String {
    let ctx_pct = if usable_window > 0 {
        ((total_in as f64 / usable_window as f64) * 100.0).round() as u64
    } else {
        0
    };
    if open_preview_tabs.is_empty() {
        format!("[meter] t{turns} ctx={ctx_pct}%")
    } else {
        format!(
            "[meter] t{turns} ctx={ctx_pct}% open_previews={}",
            open_preview_tabs.join(",")
        )
    }
}

pub const RECOVERY_NUDGE_PREFIX: &str = "[Recovery] ";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IncompleteRetryKind {
    EmptyResponse,
    IntentOnly,
    NoQuietWins,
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
    mut image_b64_cache: Option<&mut ImageBase64Cache>,
    mut streaming_exec: Option<&mut crate::engine_runtime::StreamingReadExecutor>,
    on_event: &mut dyn FnMut(crate::engine::EngineEvent),
) -> Result<crate::protocol::wire::ModelResponse, String> {
    let mut overflow_retried = false;
    loop {
        let mut projected = crate::projection::project_request_messages(
            compact_ctx.history,
            compact_ctx.overlays.entries(),
        );
        crate::projection::expand_image_refs_cached(
            &mut projected.messages,
            compact_ctx.bundle.bundle_dir(),
            image_b64_cache.as_deref_mut(),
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
                IncompleteRetryKind::NoQuietWins => {
                    "[Recovery] File edits require a passing bash check (exit code 0) after the last edit before finishing. Run a focused verification command now, then give your concise final answer. No new permissions."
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
                crate::protocol::wire::StreamDelta::ToolCallStart { id, name } => {
                    if let Some(exec) = streaming_exec.as_deref_mut() {
                        exec.on_tool_call_start(&id, &name);
                    }
                }
                crate::protocol::wire::StreamDelta::ToolCallReady { id, name, input } => {
                    if let Some(exec) = streaming_exec.as_deref_mut() {
                        exec.on_tool_call_ready(id, name, input);
                    }
                }
                crate::protocol::wire::StreamDelta::ToolCallDelta { .. } => {}
            }) {
            Ok(resp) => return Ok(resp),
            Err(err)
                if !overflow_retried && crate::compaction::is_context_overflow_message(&err) =>
            {
                if let Some(exec) = streaming_exec.as_deref_mut() {
                    exec.reset();
                }
                overflow_retried = true;
                compact_ctx.followed_revision = true;
                if recover_from_context_overflow(compact_ctx)? {
                    *followed_revision = true;
                    continue;
                }
                return Err(err);
            }
            Err(err) => {
                if let Some(exec) = streaming_exec.as_deref_mut() {
                    exec.reset();
                }
                return Err(err);
            }
        }
    }
}

pub fn run_builtin_batch(
    tool_ctx: &crate::tools::ToolContext,
    batch: &[(usize, String, Value)],
) -> Vec<(usize, crate::tools::ToolExecResult, u64)> {
    if batch.is_empty() {
        return Vec::new();
    }
    if batch.len() == 1 {
        let (idx, ref name, ref inp) = batch[0];
        let started = std::time::Instant::now();
        let res = crate::tools::execute_builtin_tool(tool_ctx, name, inp);
        return vec![(idx, res, started.elapsed().as_millis() as u64)];
    }
    std::thread::scope(|scope| {
        let handles: Vec<(usize, _)> = batch
            .iter()
            .map(|(idx, name, inp)| {
                let idx_copy = *idx;
                let name_ref = name.as_str();
                let h = scope.spawn(move || {
                    let started = std::time::Instant::now();
                    let res = crate::tools::execute_builtin_tool(tool_ctx, name_ref, inp);
                    (res, started.elapsed().as_millis() as u64)
                });
                (idx_copy, h)
            })
            .collect();
        handles
            .into_iter()
            .map(|(idx_copy, h)| {
                let (res, duration_ms) = h.join().unwrap_or_else(|_| {
                    (
                        crate::tools::ToolExecResult::err("error: worker panicked"),
                        0,
                    )
                });
                (idx_copy, res, duration_ms)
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
                suppress_cache_cost_compact: false,
                session_id: None,
                cwd: None,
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
                suppress_cache_cost_compact: false,
                session_id: None,
                cwd: None,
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
            suppress_cache_cost_compact: false,
            session_id: None,
            cwd: None,
        })
        .expect("overflow recovery after resume must succeed");
        assert!(shrunk);
        bundle
            .replay(None)
            .expect("final replay after multiple resumed revisions must succeed");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn single_prompt_tool_loop_reclaims_summarizes_and_overflow_truncates_whole_pairs() {
        let dir = std::env::temp_dir().join(format!(
            "selt-agent-single-prompt-compact-{}",
            uuid::Uuid::new_v4().simple()
        ));
        let bundle = SessionBundle::new(&dir);
        let mut next_seq = 1u64;

        // Single user prompt followed by 4 tool rounds (9 messages total).
        let u_seq = alloc(&mut next_seq);
        bundle
            .append_record(&StoredSessionRecord::Message {
                storage_seq: u_seq,
                message: ReplayMessage {
                    role: MessageRole::User,
                    content: ReplayContent::Text("Implement the full feature".into()),
                    sseq: u_seq,
                    tokens: None,
                },
            })
            .unwrap();
        for i in 1..=4 {
            let a_seq = alloc(&mut next_seq);
            bundle
                .append_record(&StoredSessionRecord::Message {
                    storage_seq: a_seq,
                    message: ReplayMessage {
                        role: MessageRole::Assistant,
                        content: ReplayContent::Blocks(vec![
                            json!({ "type": "thinking", "thinking": "T".repeat(3_000), "signature": "sig1" }),
                            json!({ "type": "thinking", "thinking": "U".repeat(3_000), "signature": "sig2" }),
                            json!({
                                "type": "tool_use",
                                "id": format!("call_{i}"),
                                "name": "read_file",
                                "input": { "path": format!("src/f{i}.rs"), "start_line": 10, "end_line": 40, "pad": "P".repeat(2_000) }
                            }),
                        ]),
                        sseq: a_seq,
                        tokens: Some(4_000),
                    },
                })
                .unwrap();
            let tr_seq = alloc(&mut next_seq);
            bundle
                .append_record(&StoredSessionRecord::Message {
                    storage_seq: tr_seq,
                    message: ReplayMessage {
                        role: MessageRole::User,
                        content: ReplayContent::Blocks(vec![json!({
                            "type": "tool_result",
                            "tool_use_id": format!("call_{i}"),
                            "content": "X".repeat(5_000)
                        })]),
                        sseq: tr_seq,
                        tokens: None,
                    },
                })
                .unwrap();
        }

        let mut history = bundle.replay(None).unwrap().messages;
        let mut overlays = RequestOverlays::default();
        let mut cooldown = PruneCooldown::default();

        // Stage 1: single-prompt loop must reclaim rounds 1-2 (including BOTH thinking blocks in round 1)
        // while leaving rounds 3-4 protected, and clear stale msg.tokens on pruned assistant messages.
        // With usable_window = 22_000: high_mark = 17_600, low_mark = 13_200, critical prune water
        // = 20_240; est_fill ~= 23_300 is critical, so protection drops to the newest 2 rounds and
        // Stage 1 reclaims rounds 1-2 down below 17_600 without immediately running Stage 2. (The
        // padded tool_use inputs keep rounds 1-2 worth evicting in the Stage 2 call below, after
        // their tokens fields are cleared by pruning.)
        let revised = pre_request_compact_with_summarizer(
            &mut CompactionCtx {
                bundle: &bundle,
                history: &mut history,
                overlays: &mut overlays,
                next_seq: &mut next_seq,
                cooldown: &mut cooldown,
                system_tokens: 500,
                tool_schema_tokens: 0,
                usable_window: 22_000,
                turn: 1,
                last_billed: None,
                cache_share: None,
                followed_revision: false,
                suppress_cache_cost_compact: true,
                session_id: None,
                cwd: None,
            },
            None,
        )
        .unwrap();
        assert!(revised);
        // Assistant message at index 1 had both thinking blocks dropped and stale tokens cleared.
        assert_eq!(history[1].tokens, None);
        if let ReplayContent::Blocks(ref blocks) = history[1].content {
            assert_eq!(
                blocks.len(),
                1,
                "both thinking blocks should be reclaimed in one pass"
            );
        } else {
            panic!("expected blocks");
        }
        // Round 1 tool_result stub includes start_line/end_line in repro command.
        if let ReplayContent::Blocks(ref blocks) = history[2].content {
            let content = blocks[0]["content"].as_str().unwrap();
            assert!(
                content.contains("read_file src/f1.rs lines 10-40"),
                "{content}"
            );
        }
        // In-memory revision state must match full disk replay exactly.
        assert_eq!(history, bundle.replay(None).unwrap().messages);

        // Stage 2: single-prompt loop with >= 6 messages still over high water summarizes [0..cut]
        // into <context-handoff> while preserving newest 2 tool rounds.
        let mut summarized_called = false;
        let mut summ = |_ev: &[ReplayMessage], inv: &FileInventory| {
            summarized_called = true;
            assert!(inv.files_read.iter().any(|p| p == "src/f1.rs"));
            Some("Preserved user task and early reads.".to_string())
        };
        let revised2 = pre_request_compact_with_summarizer(
            &mut CompactionCtx {
                bundle: &bundle,
                history: &mut history,
                overlays: &mut overlays,
                next_seq: &mut next_seq,
                cooldown: &mut cooldown,
                system_tokens: 500,
                tool_schema_tokens: 0,
                usable_window: 12_000,
                turn: 2,
                last_billed: None,
                cache_share: None,
                followed_revision: false,
                suppress_cache_cost_compact: true,
                session_id: None,
                cwd: None,
            },
            Some(&mut summ),
        )
        .unwrap();
        assert!(revised2);
        assert!(summarized_called);
        assert!(crate::compaction::is_handoff_message(&history[0]));
        assert_eq!(
            history.len(),
            5,
            "handoff + 2 protected tool rounds (4 msgs)"
        );
        assert_eq!(history, bundle.replay(None).unwrap().messages);

        // Overflow Truncate: after stubbing tail tool results, drop whole (assistant, tool_result)
        // pair while preserving index 0 user/handoff message so no half-pair is ever stranded.
        // First stub the remaining unstubbed tool results via overflow recovery or construct a
        // already-stubbed 5-message history directly to hit the Truncate path.
        let mut stub_history = vec![
            ReplayMessage {
                role: MessageRole::User,
                content: ReplayContent::Text("Keep this task".into()),
                sseq: 1,
                tokens: None,
            },
            ReplayMessage {
                role: MessageRole::Assistant,
                content: ReplayContent::Blocks(vec![json!({
                    "type": "tool_use",
                    "id": "t1",
                    "name": "bash",
                    "input": { "command": "echo 1" }
                })]),
                sseq: 2,
                tokens: Some(3_000),
            },
            ReplayMessage {
                role: MessageRole::User,
                content: ReplayContent::Blocks(vec![json!({
                    "type": "tool_result",
                    "tool_use_id": "t1",
                    "stubbed": true,
                    "content": "[cleared]"
                })]),
                sseq: 3,
                tokens: None,
            },
            ReplayMessage {
                role: MessageRole::Assistant,
                content: ReplayContent::Blocks(vec![json!({
                    "type": "tool_use",
                    "id": "t2",
                    "name": "bash",
                    "input": { "command": "echo 2" }
                })]),
                sseq: 4,
                tokens: Some(500),
            },
            ReplayMessage {
                role: MessageRole::User,
                content: ReplayContent::Blocks(vec![json!({
                    "type": "tool_result",
                    "tool_use_id": "t2",
                    "stubbed": true,
                    "content": "[cleared]"
                })]),
                sseq: 5,
                tokens: None,
            },
        ];
        let dir2 = std::env::temp_dir().join(format!(
            "selt-agent-overflow-trunc-{}",
            uuid::Uuid::new_v4().simple()
        ));
        let bundle2 = SessionBundle::new(&dir2);
        for m in &stub_history {
            bundle2
                .append_record(&StoredSessionRecord::Message {
                    storage_seq: m.sseq,
                    message: m.clone(),
                })
                .unwrap();
        }
        let mut next_seq2 = 6u64;
        let mut overlays2 = RequestOverlays::default();
        let mut cooldown2 = PruneCooldown::default();
        let shrunk = recover_from_context_overflow(&mut CompactionCtx {
            bundle: &bundle2,
            history: &mut stub_history,
            overlays: &mut overlays2,
            next_seq: &mut next_seq2,
            cooldown: &mut cooldown2,
            system_tokens: 100,
            tool_schema_tokens: 0,
            usable_window: 2_000,
            turn: 3,
            last_billed: None,
            cache_share: None,
            followed_revision: false,
            suppress_cache_cost_compact: true,
            session_id: None,
            cwd: None,
        })
        .unwrap();
        assert!(shrunk);
        assert_eq!(
            stub_history.len(),
            3,
            "must drop whole (assistant, tool_result) pair while preserving user task at index 0"
        );
        assert!(is_user_prompt(&stub_history[0]));
        assert_eq!(stub_history[1].role, MessageRole::Assistant);
        assert!(is_tool_result_message(&stub_history[2]));
        assert_eq!(stub_history, bundle2.replay(None).unwrap().messages);

        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&dir2);
    }

    #[test]
    fn compaction_and_overflow_recovery_clear_injected_path_rules() {
        let dir = std::env::temp_dir().join(format!(
            "selt-compact-rules-{}",
            uuid::Uuid::new_v4().simple()
        ));
        std::fs::create_dir_all(dir.join("src")).unwrap();
        let skill_dir = dir.join(".agents/skills/rust-rule");
        std::fs::create_dir_all(&skill_dir).unwrap();
        std::fs::write(
            skill_dir.join("SKILL.md"),
            "---\nname: rust-rule\npaths: [\"src/**/*.rs\"]\n---\nRULE_REINJECT_SENTINEL\n",
        )
        .unwrap();
        std::fs::write(dir.join("src/AGENTS.md"), "DIR_REINJECT_SENTINEL\n").unwrap();
        std::fs::write(dir.join("src/lib.rs"), "pub fn demo() {}\n").unwrap();

        let skills = crate::skills::scan_skills(&[dir.join(".agents/skills")]).skills;
        let sid = format!("sess-compact-rules-{}", uuid::Uuid::new_v4().simple());
        let tool_ctx = crate::tools::ToolContext {
            cwd: dir.clone(),
            allow_paths: BTreeSet::new(),
            protected_paths: BTreeSet::new(),
            skills,
            permission_mode: selt_shared::permissions::AgentPermissionMode::Always,
            permission_rules: Default::default(),
            cancel: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
            approve_bash: None,
            subagent_claims_ctx: None,
            sessions_root: None,
            current_session_id: Some(sid.clone()),
            provider: None,
            worldline_candidate: false,
            project_key: None,
            memory_root: None,
        };

        // First read injects the path rule; second read deduplicates it.
        let r1 = crate::tools::execute_builtin_tool(
            &tool_ctx,
            "read_file",
            &json!({ "path": "src/lib.rs" }),
        );
        assert!(r1.content.contains("<path_rule "));
        assert!(
            r1.content
                .contains("<directory_instructions path=\"src/AGENTS.md\">")
        );
        let r2 = crate::tools::execute_builtin_tool(
            &tool_ctx,
            "read_file",
            &json!({ "path": "src/lib.rs" }),
        );
        assert!(!r2.content.contains("<path_rule "));
        assert!(!r2.content.contains("<directory_instructions "));

        // Build bulky history and run pre_request_compact_with_summarizer (Prune).
        let bundle = SessionBundle::new(dir.join("bundle"));
        let mut next_seq = 1u64;
        for i in 1..=4 {
            append_turn(&bundle, &mut next_seq, &format!("c{i}"), 4_000);
        }
        let mut history = bundle.replay(None).unwrap().messages;
        let mut overlays = RequestOverlays::default();
        let mut cooldown = PruneCooldown::default();
        let revised = pre_request_compact_with_summarizer(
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
                suppress_cache_cost_compact: true,
                session_id: Some(&sid),
                cwd: Some(&dir),
            },
            None,
        )
        .unwrap();
        assert!(revised);

        // Next read must re-inject <path_rule>; the read after that deduplicates again.
        let r3 = crate::tools::execute_builtin_tool(
            &tool_ctx,
            "read_file",
            &json!({ "path": "src/lib.rs" }),
        );
        assert!(
            r3.content.contains("<path_rule "),
            "pre_request_compact must clear injected_path_rules"
        );
        assert!(
            r3.content
                .contains("<directory_instructions path=\"src/AGENTS.md\">"),
            "pre_request_compact must clear injected directory_instructions"
        );
        let r4 = crate::tools::execute_builtin_tool(
            &tool_ctx,
            "read_file",
            &json!({ "path": "src/lib.rs" }),
        );
        assert!(!r4.content.contains("<path_rule "));
        assert!(!r4.content.contains("<directory_instructions "));

        // Trigger recover_from_context_overflow and verify <path_rule> is cleared again.
        let shrunk = recover_from_context_overflow(&mut CompactionCtx {
            bundle: &bundle,
            history: &mut history,
            overlays: &mut overlays,
            next_seq: &mut next_seq,
            cooldown: &mut cooldown,
            system_tokens: 1_000,
            tool_schema_tokens: 0,
            usable_window: 2_000,
            turn: 2,
            last_billed: None,
            cache_share: None,
            followed_revision: false,
            suppress_cache_cost_compact: true,
            session_id: Some(&sid),
            cwd: Some(&dir),
        })
        .unwrap();
        assert!(shrunk);
        let r5 = crate::tools::execute_builtin_tool(
            &tool_ctx,
            "read_file",
            &json!({ "path": "src/lib.rs" }),
        );
        assert!(
            r5.content.contains("<path_rule "),
            "recover_from_context_overflow must clear injected_path_rules"
        );
        assert!(
            r5.content
                .contains("<directory_instructions path=\"src/AGENTS.md\">"),
            "recover_from_context_overflow must clear injected directory_instructions"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn format_model_turn_meter_is_compact_and_preserves_prefix_and_previews() {
        let full = format_turn_meter_full(
            3,
            4_238,
            200,
            100_000,
            Some(0.85),
            Some(0.0005),
            Some(2_100),
            Some(0.59),
            0,
        );
        let compact = format_model_turn_meter(3, 4_238, 100_000, &[]);
        assert!(compact.starts_with("[meter] "));
        assert_eq!(compact, "[meter] t3 ctx=4%");
        assert!(compact.len() < full.len());

        let tabs = vec!["preview-1".to_string(), "preview-2".to_string()];
        let with_tabs = format_model_turn_meter(3, 4_238, 100_000, &tabs);
        assert_eq!(
            with_tabs,
            "[meter] t3 ctx=4% open_previews=preview-1,preview-2"
        );
    }
}
