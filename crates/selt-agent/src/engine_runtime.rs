//! Persistent `AgentEngine` turn updates, multimodal prompt appending, summary-model
//! compaction, fail-closed rate/cost attribution, and Trace v2 recording.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use selt_shared::permissions::{AgentPermissionMode, ProjectPermissionRules};
use serde_json::{Value, json};

use crate::catalog::CatalogRouteHints;
use crate::compaction::{
    build_handoff_message, estimate_message_tokens, estimate_tokens, plan_summarization_span,
    serialize_for_summary,
};
use crate::engine::{AgentEngine, EngineEvent};
use crate::engine_compaction::run_builtin_batch;
use crate::engine_subagents::{
    execute_message_subagent, execute_spawn_subagent, prepare_mcp_tool_call,
};
use crate::host::{
    admit_host_mutation, read_context_files, read_protected_paths, visible_assistant_text,
};
use crate::models::{EffortControl, EffortLevel, fallback_context_window};
use crate::projection::{DEFAULT_OVERLAY_BYTES, WireMessage};
use crate::protocol::client::ProviderTransport;
use crate::protocol::wire::{ResponseUsage, TurnRequestParams};
use crate::providers::{ProviderId, ProviderProtocol, provider_definition};
use crate::rates::{
    RateCatalog, RateRole, RateScope, TraceCostResult, UsageTokens, catalog_key, compute_trace_cost,
};
use crate::reclaim::{ReclaimPlanOptions, build_reclaim_receipt, plan_reclamation};
use crate::session::{
    MessageRole, ReplayContent, ReplayMessage, SessionRevisionKind, StoredSessionRecord,
};
use crate::tool_dispatch::{
    ToolExecutionEntry, ToolSchema, decode_tool_call_arguments, validate_builtin_input,
};
use crate::tool_eligibility::{plan_turn_rejects_tool, read_only_rejects_tool};
use crate::tools::{ToolContext, ToolExecResult, execute_builtin_tool};
use crate::trace::{TRACE_SCHEMA_VERSION, TraceRecord, TraceToolOutcome};

const SUMMARY_SYSTEM_PROMPT: &str = "You summarize an earlier coding-agent conversation span into a concise, factual handoff. Preserve file paths, symbol names, commands run, test outcomes, errors, and unresolved TODOs. Omit chatter. Plain markdown only.";

#[derive(Debug, Clone)]
pub struct TurnConfigUpdate {
    pub model: String,
    pub effort: EffortLevel,
    pub context_window: Option<u64>,
    pub catalog_hints: CatalogRouteHints,
    pub permission_mode: AgentPermissionMode,
    pub permission_rules: ProjectPermissionRules,
    pub plan_mode: bool,
    pub cancel: Arc<AtomicBool>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompactOutcome {
    pub reclaimed: usize,
    pub summarized: bool,
    pub used_summary_model: bool,
    pub estimated_tokens: u64,
}

fn protocol_label(proto: ProviderProtocol) -> &'static str {
    match proto {
        ProviderProtocol::AnthropicMessages => "anthropic-messages",
        ProviderProtocol::OpenAiResponses => "openai-responses",
        ProviderProtocol::OpenAiCodexResponses => "openai-codex-responses",
        ProviderProtocol::OpenAiCompletions => "openai-completions",
        ProviderProtocol::GoogleGenerate => "google-generate",
    }
}

pub(crate) fn compute_main_turn_cost(
    catalog: Option<&RateCatalog>,
    provider: ProviderId,
    protocol: ProviderProtocol,
    model: &str,
    usage: &ResponseUsage,
) -> TraceCostResult {
    let scope = RateScope {
        provider: provider.as_str().to_string(),
        protocol: protocol_label(protocol).to_string(),
        model: model.to_string(),
        route: "direct".to_string(),
        role: RateRole::Main,
    };
    let tokens = UsageTokens {
        input: usage.uncached_input_tokens.unwrap_or(0),
        cache_read: usage.cache_read_tokens.unwrap_or(0),
        cache_write: usage.cache_write_tokens.unwrap_or(0),
        output: usage.output_tokens,
        reasoning: usage.reasoning_tokens,
    };
    let snapshot = catalog.and_then(|c| c.rates.get(&catalog_key(provider, model, RateRole::Main)));
    let mut res = compute_trace_cost(RateRole::Main, scope, &tokens, snapshot);
    if res.usd.is_none()
        && let Some(reported) = usage.reported_usd.filter(|v| v.is_finite() && *v >= 0.0)
    {
        res.usd = Some(reported);
        res.source = Some("provider-reported".to_string());
    }
    res
}

/// Call the provider's summary model through `transport` to synthesize a concise handoff
/// for `evicted`, returning `None` if the request fails or produces empty text.
pub(crate) fn summarize_evicted_with_transport<T: ProviderTransport>(
    transport: &T,
    provider: ProviderId,
    catalog_hints: &CatalogRouteHints,
    session_id: &str,
    cancel: &AtomicBool,
    evicted: &[ReplayMessage],
) -> Option<(String, u64, u64)> {
    let transcript = serialize_for_summary(evicted, 16_000);
    if transcript.trim().is_empty() {
        return None;
    }
    let summary_model = provider_definition(provider).default_models.summary;
    let _ = catalog_hints;
    let protocol = crate::providers::provider_protocol(provider, summary_model, None);
    let prompt_msg = WireMessage {
        role: MessageRole::User,
        content: Value::String(format!(
            "Summarize this earlier conversation span into a compact working handoff:\n\n{transcript}"
        )),
    };
    let msgs = [prompt_msg];
    let params = TurnRequestParams {
        provider,
        protocol,
        model: summary_model,
        system: SUMMARY_SYSTEM_PROMPT,
        messages: &msgs,
        tools: &[],
        max_tokens: 1_024,
        effort: EffortLevel::Off,
        effort_control: EffortControl::ProviderDefault,
        session_id,
        include_anthropic_web_search: false,
        read_only: true,
        cache_identity: None,
        anthropic_cache_markers: false,
        prompt_cache_key: false,
        prompt_cache_options: false,
        prompt_cache_breakpoints: false,
    };
    let resp = transport.stream_turn(&params, cancel, &mut |_| {}).ok()?;
    let summary = visible_assistant_text(&resp.blocks).trim().to_string();
    if summary.is_empty() {
        return None;
    }
    let in_tok = resp.usage.total_input_tokens().unwrap_or(0);
    Some((summary, in_tok, resp.usage.output_tokens))
}

impl<T: ProviderTransport> AgentEngine<T> {
    pub fn set_rate_catalog(&mut self, catalog: Arc<RateCatalog>) {
        self.rate_catalog = Some(catalog);
    }

    pub fn update_turn_config(&mut self, upd: TurnConfigUpdate) {
        self.config.model = upd.model;
        self.config.effort = upd.effort;
        self.config.context_window = upd.context_window;
        self.config.catalog_hints = upd.catalog_hints;
        self.config.permission_mode = upd.permission_mode;
        self.config.permission_rules = upd.permission_rules;
        self.config.plan_mode = upd.plan_mode;
        self.config.cancel = upd.cancel;
    }

    pub fn estimated_context_tokens(&self) -> u64 {
        self.history.iter().map(estimate_message_tokens).sum()
    }

    pub(crate) fn append_user_prompt_blocks(
        &mut self,
        text: &str,
        images: &[Value],
        host_context: Option<&str>,
    ) -> Result<u64, String> {
        let sseq = self.alloc_seq();
        let disk_host_ctx = self
            .config
            .subagent
            .events_dir
            .as_deref()
            .zip(self.config.subagent.terminal_id.as_deref())
            .map(|(dir, tid)| read_context_files(dir, tid).text)
            .filter(|t| !t.is_empty());
        let merged_ctx: Option<String> = match (host_context, disk_host_ctx) {
            (Some(a), Some(b)) if !a.trim().is_empty() => Some(format!("{a}\n\n{b}")),
            (Some(a), _) if !a.trim().is_empty() => Some(a.to_string()),
            (_, Some(b)) => Some(b),
            _ => None,
        };
        self.overlays
            .capture(sseq, merged_ctx.as_deref(), DEFAULT_OVERLAY_BYTES);
        let content = if images.is_empty() {
            ReplayContent::Text(text.to_string())
        } else {
            let mut blocks = Vec::with_capacity(images.len() + 1);
            if !text.trim().is_empty() {
                blocks.push(json!({ "type": "text", "text": text }));
            }
            blocks.extend(images.iter().cloned());
            ReplayContent::Blocks(blocks)
        };
        let msg = ReplayMessage {
            role: MessageRole::User,
            content,
            sseq,
            tokens: None,
        };
        self.config
            .session_bundle
            .append_record(&StoredSessionRecord::Message {
                storage_seq: sseq,
                message: msg.clone(),
            })?;
        self.history.push(msg);
        Ok(sseq)
    }

    /// Run manual `/compact` directly on the persistent engine using the provider's
    /// summary model (falling back cleanly to deterministic handoff serialization).
    pub fn compact_now(&mut self) -> Result<CompactOutcome, String> {
        if self.history.is_empty() {
            let _ = self.replay_existing();
        }
        if self.history.is_empty() {
            return Ok(CompactOutcome {
                reclaimed: 0,
                summarized: false,
                used_summary_model: false,
                estimated_tokens: 0,
            });
        }
        let usable_window = self
            .config
            .context_window
            .unwrap_or_else(|| fallback_context_window(self.config.provider, &self.config.model))
            .max(1_000);
        let mut reclaimed = 0usize;
        let picks = plan_reclamation(
            &self.history,
            &ReclaimPlanOptions {
                usable_window,
                protect_turns: 1,
                ..ReclaimPlanOptions::default()
            },
        );
        if !picks.is_empty() {
            reclaimed = picks.len();
            let rev_id = format!("compact-{}", self.revision_seq);
            self.revision_seq += 1;
            let receipt = build_reclaim_receipt(rev_id, &picks);
            let sseq = self.alloc_seq();
            self.config
                .session_bundle
                .append_record(&StoredSessionRecord::Revision {
                    storage_seq: sseq,
                    revision: SessionRevisionKind::Prune {
                        revision_id: receipt.revision_id,
                        targets: receipt.targets,
                    },
                })?;
            self.history = self.config.session_bundle.replay(None)?.messages;
            let keep: BTreeSet<u64> = self.history.iter().map(|m| m.sseq).collect();
            self.overlays.retain_sseqs(&keep);
        }

        let mut summarized = false;
        let mut used_summary_model = false;
        let est_now = self.estimated_context_tokens();
        if let Some(plan) = plan_summarization_span(&self.history, usable_window, est_now, true) {
            let evicted = &self.history[plan.start_index..plan.start_index + plan.evict_count];
            let summary_text = if let Some((llm_summary, s_in, s_out)) =
                summarize_evicted_with_transport(
                    &self.transport,
                    self.config.provider,
                    &self.config.catalog_hints,
                    &self.config.session_id,
                    &self.config.cancel,
                    evicted,
                ) {
                used_summary_model = true;
                self.usage_tracker.record_summary(s_in, s_out);
                llm_summary
            } else {
                serialize_for_summary(evicted, 4_000)
            };
            let sseq = self.alloc_seq();
            let mut msg = build_handoff_message(&summary_text, &plan.inventory, sseq);
            if let ReplayContent::Text(ref body) = msg.content {
                msg.tokens = Some(estimate_tokens(body));
            }
            self.config
                .session_bundle
                .append_record(&StoredSessionRecord::Revision {
                    storage_seq: sseq,
                    revision: SessionRevisionKind::Summarize {
                        evicted: plan.evict_count,
                        message: msg,
                    },
                })?;
            self.history = self.config.session_bundle.replay(None)?.messages;
            let keep: BTreeSet<u64> = self.history.iter().map(|m| m.sseq).collect();
            self.overlays.retain_sseqs(&keep);
            summarized = true;
        }

        Ok(CompactOutcome {
            reclaimed,
            summarized,
            used_summary_model,
            estimated_tokens: self.estimated_context_tokens(),
        })
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn record_turn_trace(
        &mut self,
        settled: bool,
        disposition: &str,
        finish_reason: Option<String>,
        prompt_preview: &str,
        response_preview: &str,
        usage: &ResponseUsage,
        cost: Option<TraceCostResult>,
        tools: Vec<TraceToolOutcome>,
    ) {
        self.trace_turn_seq += 1;
        let rec = TraceRecord {
            schema_version: TRACE_SCHEMA_VERSION,
            turn: self.trace_turn_seq,
            session_id: self.config.session_id.clone(),
            provider: self.config.provider.as_str().to_string(),
            model: self.config.model.clone(),
            settled,
            disposition: disposition.to_string(),
            finish_reason,
            prompt_preview: prompt_preview.to_string(),
            response_preview: response_preview.to_string(),
            input_tokens: usage.total_input_tokens().unwrap_or(0),
            output_tokens: usage.output_tokens,
            cache_read_tokens: usage.cache_read_tokens.unwrap_or(0),
            cache_write_tokens: usage.cache_write_tokens.unwrap_or(0),
            cost,
            tools,
        };
        let _ = self.trace_writer.write_turn(&rec);
    }

    pub(crate) fn execute_tool_waves(
        &mut self,
        tool_uses: &[(String, String, Value)],
        waves: &[Vec<ToolExecutionEntry>],
        truncated_turn: bool,
        schema_by_name: &BTreeMap<String, ToolSchema>,
        on_event: &mut dyn FnMut(EngineEvent),
    ) -> (Vec<Option<ToolExecResult>>, Vec<String>) {
        let mut exec_results: Vec<Option<ToolExecResult>> = if truncated_turn {
            tool_uses
                .iter()
                .map(|_| {
                    Some(ToolExecResult::refused(
                        "error: response truncated at max_tokens before tool call completed; nothing was executed",
                    ))
                })
                .collect()
        } else {
            vec![None; tool_uses.len()]
        };
        let subagent_claims_ctx = self
            .config
            .subagent
            .events_dir
            .as_ref()
            .zip(self.config.subagent.terminal_id.as_ref())
            .map(|(dir, tid)| {
                (
                    dir.clone(),
                    tid.clone(),
                    self.config.subagent.active_run_id.clone(),
                )
            });
        let protected_paths = self
            .config
            .subagent
            .events_dir
            .as_deref()
            .zip(self.config.subagent.terminal_id.as_deref())
            .map(|(dir, tid)| read_protected_paths(dir, tid))
            .unwrap_or_default();
        let tool_ctx = ToolContext {
            cwd: self.config.cwd.clone(),
            allow_paths: self.allow_paths.clone(),
            protected_paths,
            skills: self.skills.clone(),
            permission_mode: self.config.permission_mode,
            permission_rules: self.config.permission_rules.clone(),
            cancel: Arc::clone(&self.config.cancel),
            approve_bash: self.config.approve_bash.clone(),
            subagent_claims_ctx: subagent_claims_ctx.clone(),
        };

        let mut steered_now: Vec<String> = Vec::new();
        let mut ui_halted = false;
        for (wave_idx, wave) in waves.iter().enumerate() {
            if wave_idx > 0 && !self.steering.is_empty() {
                steered_now = self.steering.drain_all();
                break;
            }

            let mut runnable_builtins = Vec::new();
            let mut runnable_mcp = Vec::new();
            let mut runnable_subagents = Vec::new();
            for entry in wave {
                let (_, name, raw_input) = &tool_uses[entry.index];
                if let Some(orig_idx) = entry.duplicate_of {
                    if entry.reuse_result {
                        if let Some(prev) = &exec_results[orig_idx] {
                            exec_results[entry.index] = Some(prev.clone());
                            continue;
                        }
                    } else {
                        exec_results[entry.index] = Some(ToolExecResult::refused(
                            "error: adjacent duplicate action refused; inspect prior result instead",
                        ));
                        continue;
                    }
                }

                if name == "spawn_subagent" || name == "message_subagent" {
                    let input_obj = match decode_tool_call_arguments(raw_input, false, true) {
                        Ok(map) => Value::Object(map),
                        Err(err) => {
                            exec_results[entry.index] = Some(ToolExecResult::refused(err));
                            continue;
                        }
                    };
                    runnable_subagents.push((entry.index, name.clone(), input_obj));
                    continue;
                }

                if let Some(mcp_tool) = self.mcp_session.tools.iter().find(|t| t.name == *name) {
                    match prepare_mcp_tool_call(
                        &self.config,
                        mcp_tool,
                        subagent_claims_ctx.as_ref(),
                        raw_input,
                    ) {
                        Ok(input_obj) => runnable_mcp.push((entry.index, name.clone(), input_obj)),
                        Err(refused) => exec_results[entry.index] = Some(refused),
                    }
                    continue;
                }

                if self.config.plan_mode && plan_turn_rejects_tool(name) {
                    exec_results[entry.index] = Some(ToolExecResult::refused(format!(
                        "error: /plan mode permits read-only tools only; '{name}' was refused"
                    )));
                    continue;
                }
                if self.config.read_only && read_only_rejects_tool(name) {
                    exec_results[entry.index] = Some(ToolExecResult::refused(format!(
                        "error: read-only mode refuses '{name}'"
                    )));
                    continue;
                }
                if ui_halted && matches!(name.as_str(), "preview" | "browser" | "desktop") {
                    exec_results[entry.index] = Some(ToolExecResult::refused(
                        "error: remaining UI actions halted after prior UI failure in this turn",
                    ));
                    continue;
                }

                let decoded = decode_tool_call_arguments(raw_input, false, true);
                let input_obj = match decoded {
                    Ok(map) => Value::Object(map),
                    Err(err) => {
                        exec_results[entry.index] = Some(ToolExecResult::refused(err));
                        continue;
                    }
                };
                if let Some(schema) = schema_by_name.get(name.as_str())
                    && let Some(err) = validate_builtin_input(name, &input_obj, schema)
                {
                    exec_results[entry.index] = Some(ToolExecResult::refused(err));
                    continue;
                }
                if matches!(
                    name.as_str(),
                    "edit" | "write_file" | "edit_file" | "delete_file" | "rename_file"
                ) && let Some(target_path) = input_obj.get("path").and_then(Value::as_str)
                    && let Err(err) = admit_host_mutation(
                        self.config.subagent.events_dir.as_deref(),
                        self.config.subagent.terminal_id.as_deref(),
                        &self.config.cwd,
                        name,
                        target_path,
                        &tool_ctx.protected_paths,
                        &self.config.cancel,
                    )
                {
                    exec_results[entry.index] = Some(ToolExecResult::refused(err));
                    continue;
                }
                runnable_builtins.push((entry.index, name.clone(), input_obj));
            }

            for (idx, name, inp) in runnable_builtins
                .iter()
                .chain(runnable_mcp.iter())
                .chain(runnable_subagents.iter())
            {
                let call_id = tool_uses[*idx].0.clone();
                let path_hint = inp
                    .get("path")
                    .and_then(Value::as_str)
                    .map(ToString::to_string);
                self.config
                    .sidecar
                    .emit_tool_start(name, path_hint.as_deref());
                on_event(EngineEvent::ToolStart {
                    call_id,
                    name: name.clone(),
                    path: path_hint,
                });
            }

            if runnable_builtins.len() > 1 {
                let batch = run_builtin_batch(&tool_ctx, &runnable_builtins);
                for (idx, res) in batch {
                    exec_results[idx] = Some(res);
                }
            } else if let Some((idx, name, inp)) = runnable_builtins.into_iter().next() {
                let res = execute_builtin_tool(&tool_ctx, &name, &inp);
                if res.is_error && matches!(name.as_str(), "preview" | "browser" | "desktop") {
                    ui_halted = true;
                }
                exec_results[idx] = Some(res);
            }

            for (idx, name, inp) in runnable_mcp {
                let res = self.mcp_session.call(&name, &inp);
                exec_results[idx] = Some(ToolExecResult {
                    content: res.content,
                    images: Vec::new(),
                    is_error: res.is_error,
                    executed: true,
                    exit_code: None,
                    touched_path: None,
                    repro: None,
                });
            }

            for (idx, name, inp) in runnable_subagents {
                let res = if name == "spawn_subagent" {
                    execute_spawn_subagent(&self.config, &mut self.subagent_registry, &inp)
                } else {
                    execute_message_subagent(&self.config, &mut self.subagent_registry, &inp)
                };
                on_event(EngineEvent::SubagentCount(
                    self.subagent_registry.active_runs().len(),
                ));
                exec_results[idx] = Some(res);
            }

            if !self.steering.is_empty() && wave_idx + 1 < waves.len() {
                steered_now = self.steering.drain_all();
                break;
            }
        }

        for slot in &mut exec_results {
            if slot.is_none() {
                *slot = Some(ToolExecResult::refused(
                    "(not executed yet: mid-task user steering arrived; address the user's steering message next, then resume and complete the original task unless told otherwise)",
                ));
            }
        }
        (exec_results, steered_now)
    }
}
