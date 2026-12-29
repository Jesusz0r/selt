//! Persistent `AgentEngine` turn updates, multimodal prompt appending, summary-model
//! compaction, fail-closed rate/cost attribution, and Trace v2 recording.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::time::Instant;

use selt_shared::permissions::{AgentPermissionMode, ProjectPermissionRules};
use serde_json::{Value, json};

use crate::cache_policy::{
    CacheRole, cache_identity_for, cache_session_seed, resolve_route_cache_flags,
};
use crate::catalog::CatalogRouteHints;
use crate::compaction::{
    FileInventory, SummarizeMode, build_handoff_message, estimate_message_tokens, estimate_tokens,
    plan_summarization_span, serialize_for_summary, summary_prompt,
};
use crate::engine::{AgentEngine, EngineEvent};
use crate::engine_compaction::run_builtin_batch;
use crate::engine_subagents::{
    execute_message_subagent, execute_spawn_subagent_batch, prepare_mcp_tool_call,
};
use crate::host::{
    admit_host_mutation, read_context_files_dedup_mailbox, read_protected_paths,
    visible_assistant_text,
};
use crate::models::{EffortLevel, clamp_effort, fallback_context_window, supported_effort_levels};
use crate::projection::{DEFAULT_OVERLAY_BYTES, WireMessage};
use crate::protocol::client::ProviderTransport;
use crate::protocol::wire::{ResponseUsage, TurnRequestParams};
use crate::providers::{ProviderId, ProviderProtocol, provider_definition};
use crate::rates::{
    RateCatalog, RateRole, RateScope, TraceCostResult, UsageTokens, catalog_key, compute_trace_cost,
};
use crate::reclaim::{ReclaimPlanOptions, build_reclaim_receipt, plan_reclamation};
use crate::session::{
    MAX_SESSION_RECORD_BYTES, MessageRole, ReplayContent, ReplayMessage, SessionRevisionKind,
    StoredSessionRecord, apply_revision_in_memory, synthetic_orphan_tool_result,
    trailing_tool_use_ids,
};
use crate::tool_dispatch::{
    READ_TOOL_CONCURRENCY, ToolExecutionEntry, ToolSchema, decode_tool_call_arguments,
    validate_builtin_input,
};
use crate::tool_eligibility::{
    plan_turn_rejects_tool, read_only_rejects_tool, session_omits_tool_for_mode,
};
#[cfg(test)]
use crate::tools::execute_builtin_tool;
use crate::tools::{ToolContext, ToolExecResult, execute_builtin_tool_with_progress};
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

#[derive(Debug)]
pub(crate) struct ToolBatchOutcome {
    pub results: Vec<Option<ToolExecResult>>,
    pub durations_ms: Vec<Option<u64>>,
    pub steered: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompactOutcome {
    pub reclaimed: usize,
    pub summarized: bool,
    pub used_summary_model: bool,
    pub summary_model_used: Option<String>,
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
    if let Some(reported) = usage.reported_usd.filter(|v| v.is_finite() && *v >= 0.0) {
        return TraceCostResult {
            role: RateRole::Main,
            scope,
            usd: Some(reported),
            source: Some("provider-reported".to_string()),
            version: None,
            looked_up_at: None,
            known_fields: Vec::new(),
            unknown_fields: Vec::new(),
            components: Default::default(),
        };
    }
    let tokens = UsageTokens {
        input: usage.uncached_input_tokens.unwrap_or(0),
        cache_read: usage.cache_read_tokens.unwrap_or(0),
        cache_write: usage.cache_write_tokens.unwrap_or(0),
        output: usage.output_tokens,
        reasoning: usage.reasoning_tokens,
    };
    let snapshot = catalog.and_then(|c| c.rates.get(&catalog_key(provider, model, RateRole::Main)));
    compute_trace_cost(RateRole::Main, scope, &tokens, snapshot)
}

/// Resolve which `(provider, model)` should perform compaction summarization.
///
/// Precedence:
/// 1. `configured_summary_model` (`provider/model`) when valid and either on `session_provider`
///    or on an authenticated provider.
/// 2. The session's own `(session_provider, session_model)`.
pub(crate) fn resolve_summary_target<F>(
    session_provider: ProviderId,
    session_model: &str,
    configured_summary_model: Option<&str>,
    is_provider_authenticated: F,
) -> (ProviderId, String)
where
    F: Fn(ProviderId) -> bool,
{
    if let Some((target_provider, target_model)) =
        configured_summary_model.and_then(crate::prefs::parse_qualified_provider_model)
        && (target_provider == session_provider || is_provider_authenticated(target_provider))
    {
        return (target_provider, target_model);
    }
    (session_provider, session_model.to_string())
}

pub fn build_summary_client(
    provider: ProviderId,
    protocol: ProviderProtocol,
    session_id: &str,
) -> Result<
    (
        crate::protocol::client::UreqProviderClient,
        String,
        Option<crate::cache_policy::CacheIdentity>,
    ),
    String,
> {
    let auth_path =
        crate::auth::default_auth_path().ok_or_else(|| "error: HOME not set".to_string())?;
    let store = crate::auth::AuthStore::new(auth_path);
    let env_lookup = |k: &str| std::env::var(k).ok();
    let auth = store
        .resolve_or_refresh_credential(provider, env_lookup, false)
        .map_err(|_| "error: could not resolve provider credential".to_string())?;
    let cache_seed = cache_session_seed(Some(session_id));
    let cache_identity = cache_identity_for(
        &cache_seed,
        CacheRole::Summary,
        provider,
        protocol,
        &auth.base_url,
    );
    let cache_key = cache_identity.as_ref().map(|id| id.key.clone());
    let headers = crate::providers::provider_headers(
        provider,
        &auth.token,
        &crate::providers::HeaderOptions {
            env_name: auth.env_name.clone(),
            account_id: auth.account_id.clone(),
            session_id: cache_key.clone(),
            protocol: Some(protocol),
            codex_turn_state: None,
        },
    );
    let route_url = auth.base_url.clone();
    let client = crate::protocol::client::UreqProviderClient::new(provider, auth.base_url, headers)
        .with_auth_refresh(
            store,
            auth.env_name,
            cache_key,
            protocol,
            auth.account_id,
            auth.expires_at,
        );
    Ok((client, route_url, cache_identity))
}

/// Call the configured summary model (defaulting to the session's own model) to synthesize
/// a concise handoff for `evicted`, returning `None` if the request fails or produces empty text.
#[allow(clippy::too_many_arguments)]
pub(crate) fn summarize_evicted_with_transport<T: ProviderTransport>(
    transport: &T,
    session_provider: ProviderId,
    session_model: &str,
    configured_summary_model: Option<&str>,
    catalog_hints: &CatalogRouteHints,
    session_id: &str,
    cancel: &AtomicBool,
    evicted: &[ReplayMessage],
    inventory: &FileInventory,
) -> Option<(String, u64, u64, String)> {
    let transcript = serialize_for_summary(evicted, 48_000);
    if transcript.trim().is_empty() {
        return None;
    }
    let _ = catalog_hints;
    let (mut target_provider, mut target_model) = resolve_summary_target(
        session_provider,
        session_model,
        configured_summary_model,
        crate::prefs::default_provider_has_credential,
    );
    let cross_client = if target_provider != session_provider {
        let proto = crate::providers::provider_protocol(target_provider, &target_model, None);
        build_summary_client(target_provider, proto, session_id).ok()
    } else {
        None
    };
    if target_provider != session_provider && cross_client.is_none() {
        target_provider = session_provider;
        target_model = session_model.to_string();
    }
    let protocol = crate::providers::provider_protocol(target_provider, &target_model, None);
    let route_url = if let Some((_, ref url, _)) = cross_client {
        url.as_str()
    } else {
        transport
            .base_url()
            .unwrap_or_else(|| provider_definition(target_provider).base_url)
    };
    let computed_cache_identity;
    let cache_identity = if let Some((_, _, ref id)) = cross_client {
        id.as_ref()
    } else {
        let cache_seed = cache_session_seed(Some(session_id));
        computed_cache_identity = cache_identity_for(
            &cache_seed,
            CacheRole::Summary,
            target_provider,
            protocol,
            route_url,
        );
        computed_cache_identity.as_ref()
    };
    let cache_gate = if let Some((ref client, _, _)) = cross_client {
        client.cache_gate()
    } else {
        transport.cache_gate()
    };
    let cache_flags = resolve_route_cache_flags(
        cache_gate,
        target_provider,
        protocol,
        route_url,
        &target_model,
    );
    let supported = supported_effort_levels(target_provider, &target_model, protocol, None);
    let (effort, effort_control) = clamp_effort(EffortLevel::Off, &supported);
    let prompt_msg = WireMessage {
        role: MessageRole::User,
        content: Value::String(summary_prompt(&transcript, inventory)),
    };
    let msgs = [prompt_msg];
    let params = TurnRequestParams {
        provider: target_provider,
        protocol,
        model: &target_model,
        system: SUMMARY_SYSTEM_PROMPT,
        messages: &msgs,
        tools: &[],
        max_tokens: 2_048,
        effort,
        effort_control,
        session_id,
        include_anthropic_web_search: false,
        read_only: true,
        cache_identity,
        anthropic_cache_markers: cache_flags.anthropic_cache_markers,
        prompt_cache_key: cache_flags.prompt_cache_key,
        prompt_cache_options: cache_flags.prompt_cache_options,
        prompt_cache_breakpoints: cache_flags.prompt_cache_breakpoints,
    };
    let resp = if let Some((ref client, _, _)) = cross_client {
        client.stream_turn(&params, cancel, &mut |_| {}).ok()?
    } else {
        transport.stream_turn(&params, cancel, &mut |_| {}).ok()?
    };
    if crate::engine_completion::is_stream_interrupted(&resp) {
        return None;
    }
    let summary = visible_assistant_text(&resp.blocks).trim().to_string();
    if summary.is_empty() {
        return None;
    }
    let in_tok = resp.usage.total_input_tokens().unwrap_or(0);
    let used_label = format!("{}/{}", target_provider.as_str(), target_model);
    Some((summary, in_tok, resp.usage.output_tokens, used_label))
}

fn emit_tool_completion_preview(
    on_event: &mut dyn FnMut(EngineEvent),
    tool_use: &(String, String, Value),
    res: &ToolExecResult,
) {
    let preview: String = res.content.chars().take(240).collect();
    on_event(EngineEvent::ToolProgress {
        call_id: tool_use.0.clone(),
        name: tool_use.1.clone(),
        output: preview,
    });
}

type PrefetchedToolHandle = std::thread::JoinHandle<(ToolExecResult, u64)>;

/// Speculative executor that starts pure read-only built-in tool calls as soon as their
/// `tool_use` JSON arguments complete during SSE streaming (`StreamDelta::ToolCallReady`).
///
/// Halts immediately at the first non-read-only tool call (observed on either `ToolCallStart`
/// or `ToolCallReady`) and refuses to speculate past any earlier unverified `bash` call, so no
/// read ever runs out of order after a mutation even under malformed JSON or out-of-order SSE
/// completion. Discards results safely if the turn is truncated, retried on overflow,
/// interrupted, or steered.
pub(crate) struct StreamingReadExecutor {
    tool_ctx: Arc<ToolContext>,
    schema_by_name: BTreeMap<String, ToolSchema>,
    scope: crate::tool_eligibility::SessionToolScope,
    read_only: bool,
    plan_mode: bool,
    parallel_read_only_bash: bool,
    halted: bool,
    /// Ordered `(call_id, verified_pure_read)` recorded on `ToolCallStart`.
    /// Pure local read tools start verified (`true`); `bash` starts `false` until its
    /// `ToolCallReady` confirms it is read-only and allowed without prompting.
    ordered_calls: Vec<(String, bool)>,
    inflight: BTreeMap<String, (String, Value, PrefetchedToolHandle)>,
}

impl StreamingReadExecutor {
    pub(crate) fn new(
        tool_ctx: ToolContext,
        schema_by_name: BTreeMap<String, ToolSchema>,
        scope: crate::tool_eligibility::SessionToolScope,
        read_only: bool,
        plan_mode: bool,
        parallel_read_only_bash: bool,
    ) -> Self {
        Self {
            tool_ctx: Arc::new(tool_ctx),
            schema_by_name,
            scope,
            read_only,
            plan_mode,
            parallel_read_only_bash,
            halted: false,
            ordered_calls: Vec::new(),
            inflight: BTreeMap::new(),
        }
    }

    pub(crate) fn on_tool_call_start(&mut self, id: &str, name: &str) {
        if self.halted {
            return;
        }
        match name {
            "read_file" | "read_files" | "grep" | "glob" | "symbols" => {
                self.ordered_calls.push((id.to_string(), true));
            }
            "memory" | "sessions" => {
                self.ordered_calls.push((id.to_string(), false));
            }
            "bash" if self.parallel_read_only_bash && !self.plan_mode && !self.read_only => {
                self.ordered_calls.push((id.to_string(), false));
            }
            _ => {
                self.halted = true;
            }
        }
    }

    pub(crate) fn on_tool_call_ready(&mut self, id: String, name: String, input: Value) {
        if self.halted
            || self.inflight.len() >= READ_TOOL_CONCURRENCY
            || self.inflight.contains_key(&id)
        {
            return;
        }
        let is_pure_read = match name.as_str() {
            "read_file" | "read_files" | "grep" | "glob" | "symbols" => true,
            "memory" => matches!(
                input.get("action").and_then(Value::as_str).map(str::trim),
                Some("list" | "read" | "search")
            ),
            "sessions" => matches!(
                input.get("action").and_then(Value::as_str).map(str::trim),
                Some("list" | "read" | "search" | "board_read" | "claims_list")
            ),
            "bash" => {
                self.parallel_read_only_bash
                    && !self.plan_mode
                    && !self.read_only
                    && input.get("background").and_then(Value::as_bool) != Some(true)
                    && input
                        .get("command")
                        .and_then(Value::as_str)
                        .is_some_and(|cmd| {
                            crate::permissions::is_read_only_bash_command(cmd)
                                && crate::permissions::evaluate_bash_permission(
                                    self.tool_ctx.permission_mode,
                                    &self.tool_ctx.permission_rules,
                                    cmd,
                                ) == crate::permissions::PermissionDecision::Allow
                        })
            }
            _ => false,
        };
        if !is_pure_read {
            self.halted = true;
            return;
        }
        // Skip speculative execution of credential-file reads when interactive approval may be
        // required (keeps `injected_path_rules` clean and avoids auto-refusal without prompting).
        if self.tool_ctx.permission_mode != AgentPermissionMode::Always {
            let touches_secret = match name.as_str() {
                "read_file" | "symbols" => input
                    .get("path")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .is_some_and(crate::permissions::is_secret_credential_read_path),
                "read_files" => crate::tools::fs_tools::extract_read_files_paths(&input)
                    .into_iter()
                    .any(crate::permissions::is_secret_credential_read_path),
                _ => false,
            };
            if touches_secret {
                return;
            }
        }
        // Mark this call verified in start order, and refuse to speculate if any earlier
        // started `bash` call has not yet been proven read-only.
        if let Some(pos) = self.ordered_calls.iter().position(|(cid, _)| cid == &id) {
            self.ordered_calls[pos].1 = true;
            if self.ordered_calls[..pos].iter().any(|(_, ok)| !ok) {
                return;
            }
        } else if self.ordered_calls.iter().any(|(_, ok)| !ok) {
            return;
        }
        if self
            .inflight
            .values()
            .any(|(n, inp, _)| n == &name && inp == &input)
        {
            return;
        }
        if session_omits_tool_for_mode(&name, self.scope, self.read_only) {
            return;
        }
        if let Some(schema) = self.schema_by_name.get(name.as_str())
            && validate_builtin_input(&name, &input, schema).is_some()
        {
            return;
        }
        let ctx = Arc::clone(&self.tool_ctx);
        let tool_name = name.clone();
        let tool_input = input.clone();
        let handle = std::thread::spawn(move || {
            let started = Instant::now();
            let res = crate::tools::execute_builtin_tool(&ctx, &tool_name, &tool_input);
            (res, started.elapsed().as_millis() as u64)
        });
        self.inflight.insert(id, (name, input, handle));
    }

    pub(crate) fn reset(&mut self) {
        self.halted = false;
        self.ordered_calls.clear();
        let old = std::mem::take(&mut self.inflight);
        let mut discarded_read_file = false;
        for (_, (name, _, h)) in old {
            if matches!(name.as_str(), "read_file" | "read_files") {
                discarded_read_file = true;
            }
            let _ = h.join();
        }
        if discarded_read_file {
            crate::tools::fs_tools::clear_injected_path_rules(
                self.tool_ctx.current_session_id.as_deref(),
                Some(&self.tool_ctx.cwd),
            );
        }
    }

    pub(crate) fn take_prefetched(
        &mut self,
        call_id: &str,
        name: &str,
        input: &Value,
    ) -> Option<PrefetchedToolHandle> {
        let (pref_name, pref_input, handle) = self.inflight.remove(call_id)?;
        if pref_name == name && pref_input == *input {
            Some(handle)
        } else {
            let _ = handle.join();
            None
        }
    }
}

impl Drop for StreamingReadExecutor {
    fn drop(&mut self) {
        self.reset();
    }
}

impl<T: ProviderTransport> AgentEngine<T> {
    pub(crate) fn build_turn_tool_context(
        &mut self,
    ) -> (
        ToolContext,
        Option<(std::path::PathBuf, String, Option<String>)>,
    ) {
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
        let sessions_root = self
            .config
            .session_bundle
            .bundle_dir()
            .parent()
            .filter(|parent| {
                let tmp = std::env::temp_dir();
                let p_canon =
                    std::fs::canonicalize(parent).unwrap_or_else(|_| parent.to_path_buf());
                let tmp_canon = std::fs::canonicalize(&tmp).unwrap_or(tmp);
                p_canon != tmp_canon
            })
            .map(std::path::Path::to_path_buf);
        self.sync_live_permission_mode();
        let project_key = (!self.config.worldline_candidate)
            .then(|| {
                std::env::var("SELT_PROJECT_KEY")
                    .ok()
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty())
                    .map(|s| selt_shared::project_keys::canonicalize_project_key(&s))
            })
            .flatten();
        let ctx = ToolContext {
            cwd: self.config.cwd.clone(),
            allow_paths: self.allow_paths.clone(),
            protected_paths,
            skills: self.skills.clone(),
            permission_mode: self.config.permission_mode,
            permission_rules: self.config.permission_rules.clone(),
            cancel: Arc::clone(&self.config.cancel),
            approve_bash: self.config.approve_bash.clone(),
            subagent_claims_ctx: subagent_claims_ctx.clone(),
            sessions_root,
            current_session_id: Some(self.config.session_id.clone()),
            provider: Some(self.config.provider),
            worldline_candidate: self.config.worldline_candidate,
            project_key: project_key.or_else(|| {
                (!self.config.worldline_candidate)
                    .then(|| self.memory_project_key.clone())
                    .flatten()
            }),
            memory_root: self.memory_root.clone(),
        };
        (ctx, subagent_claims_ctx)
    }

    pub(crate) fn new_streaming_read_executor(
        &mut self,
        schema_by_name: &BTreeMap<String, ToolSchema>,
    ) -> StreamingReadExecutor {
        let (mut tool_ctx, _) = self.build_turn_tool_context();
        tool_ctx.approve_bash = None;
        let scope = crate::tool_eligibility::SessionToolScope {
            worldline_candidate: self.config.worldline_candidate,
            subagent_tools_visible: self.config.subagent.depth
                < crate::subagents::MAX_SUBAGENT_DEPTH
                && !self.config.read_only,
        };
        let parallel_ro_bash = self.config.permission_mode != AgentPermissionMode::Ask;
        StreamingReadExecutor::new(
            tool_ctx,
            schema_by_name.clone(),
            scope,
            self.config.read_only,
            self.config.plan_mode,
            parallel_ro_bash,
        )
    }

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

    pub fn set_max_tokens(&mut self, max_tokens: u64) {
        self.config.max_tokens = max_tokens;
    }

    pub fn estimated_context_tokens(&self) -> u64 {
        self.history.iter().map(estimate_message_tokens).sum()
    }

    pub(crate) fn persist_message(
        &mut self,
        mut msg: ReplayMessage,
        bound_tool_results: bool,
    ) -> Result<u64, String> {
        let sseq = self.next_seq;
        msg.sseq = sseq;
        self.config
            .session_bundle
            .externalize_message_images(&mut msg)?;
        if bound_tool_results {
            bound_tool_message_record(sseq, &mut msg)?;
        }
        self.config
            .session_bundle
            .append_record(&StoredSessionRecord::Message {
                storage_seq: sseq,
                message: msg.clone(),
            })?;
        self.next_seq = sseq + 1;
        self.history.push(msg);
        Ok(sseq)
    }

    /// If an earlier turn failed after persisting an assistant `tool_use` turn and before
    /// persisting its `tool_result` turn, synthesize and persist error tool results first
    /// so subsequent user turns never create an invalid tool sequence on disk or in memory.
    pub(crate) fn heal_trailing_orphan_tool_use(&mut self) -> Result<(), String> {
        let Some(last) = self.history.last() else {
            return Ok(());
        };
        let ids = trailing_tool_use_ids(last);
        if ids.is_empty() {
            return Ok(());
        }
        let blocks: Vec<Value> = ids
            .iter()
            .map(|id| synthetic_orphan_tool_result(id))
            .collect();
        let synthetic = ReplayMessage {
            role: MessageRole::User,
            content: ReplayContent::Blocks(blocks),
            sseq: 0,
            tokens: None,
        };
        self.persist_message(synthetic, false)?;
        Ok(())
    }

    pub(crate) fn append_user_prompt_blocks(
        &mut self,
        text: &str,
        images: &[Value],
        host_context: Option<&str>,
    ) -> Result<u64, String> {
        self.heal_trailing_orphan_tool_use()?;
        let disk_host_ctx = self
            .config
            .subagent
            .events_dir
            .as_deref()
            .zip(self.config.subagent.terminal_id.as_deref())
            .map(|(dir, tid)| {
                read_context_files_dedup_mailbox(dir, tid, &mut self.last_mailbox_hash).text
            })
            .filter(|t| !t.is_empty());
        let merged_ctx: Option<String> = match (host_context, disk_host_ctx) {
            (Some(a), Some(b)) if !a.trim().is_empty() => Some(format!("{a}\n\n{b}")),
            (Some(a), _) if !a.trim().is_empty() => Some(a.to_string()),
            (_, Some(b)) => Some(b),
            _ => None,
        };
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
            sseq: 0,
            tokens: None,
        };
        let sseq = self.persist_message(msg, false)?;
        self.overlays
            .capture(sseq, merged_ctx.as_deref(), DEFAULT_OVERLAY_BYTES);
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
                summary_model_used: None,
                estimated_tokens: 0,
            });
        }
        let usable_window = self
            .config
            .context_window
            .unwrap_or_else(|| fallback_context_window(self.config.provider, &self.config.model))
            .max(1_000);
        let mut reclaimed = 0usize;
        let mut picks = plan_reclamation(
            &self.history,
            &ReclaimPlanOptions {
                usable_window,
                protect_turns: 1,
                ..ReclaimPlanOptions::default()
            },
        );
        let exclude_targets: BTreeSet<(u64, usize)> = picks
            .iter()
            .map(|p| (p.target.sseq, p.target.block_index))
            .collect();
        picks.extend(crate::reclaim::plan_image_reclamation(
            &self.history,
            &exclude_targets,
        ));
        picks.truncate(crate::reclaim::MAX_RECEIPT_TARGETS);
        if !picks.is_empty() {
            reclaimed = picks.len();
            let sseq = self.alloc_seq();
            let rev_id = format!("compact-{sseq}");
            let receipt = build_reclaim_receipt(rev_id, &picks);
            let revision = SessionRevisionKind::Prune {
                revision_id: receipt.revision_id,
                targets: receipt.targets,
            };
            self.config
                .session_bundle
                .append_record(&StoredSessionRecord::Revision {
                    storage_seq: sseq,
                    revision: revision.clone(),
                })?;
            apply_revision_in_memory(&mut self.history, sseq, &revision)?;
            let keep: BTreeSet<u64> = self.history.iter().map(|m| m.sseq).collect();
            self.overlays.retain_sseqs(&keep);
            crate::tools::fs_tools::clear_injected_path_rules(
                Some(&self.config.session_id),
                Some(&self.config.cwd),
            );
        }

        let mut summarized = false;
        let mut used_summary_model = false;
        let mut summary_model_used = None;
        let est_now = self.estimated_context_tokens();
        if let Some(plan) =
            plan_summarization_span(&self.history, usable_window, est_now, SummarizeMode::Manual)
        {
            let evicted = &self.history[plan.start_index..plan.start_index + plan.evict_count];
            let configured_summary_model =
                crate::prefs::load_app_preferences_from(self.preferences_path.as_deref())
                    .summary_model;
            let summary_text = if let Some((llm_summary, s_in, s_out, used_model)) =
                summarize_evicted_with_transport(
                    &self.transport,
                    self.config.provider,
                    &self.config.model,
                    configured_summary_model.as_deref(),
                    &self.config.catalog_hints,
                    &self.config.session_id,
                    &self.config.cancel,
                    evicted,
                    &plan.inventory,
                ) {
                used_summary_model = true;
                summary_model_used = Some(used_model);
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
            let revision = SessionRevisionKind::Summarize {
                evicted: plan.evict_count,
                message: msg,
            };
            self.config
                .session_bundle
                .append_record(&StoredSessionRecord::Revision {
                    storage_seq: sseq,
                    revision: revision.clone(),
                })?;
            apply_revision_in_memory(&mut self.history, sseq, &revision)?;
            let keep: BTreeSet<u64> = self.history.iter().map(|m| m.sseq).collect();
            self.overlays.retain_sseqs(&keep);
            crate::tools::fs_tools::clear_injected_path_rules(
                Some(&self.config.session_id),
                Some(&self.config.cwd),
            );
            summarized = true;
        }

        if reclaimed > 0 || summarized {
            if reclaimed > 0 {
                self.prune_cooldown.record_prune(self.total_turns);
            }
            if summarized {
                self.prune_cooldown.record_summarize(self.total_turns);
            }
            self.last_billed_input = None;
            self.pending_post_revision = true;
            self.consecutive_low_cache_share = 0;
        }

        Ok(CompactOutcome {
            reclaimed,
            summarized,
            used_summary_model,
            summary_model_used,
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
        model_duration_ms: Option<u64>,
        duration_ms: Option<u64>,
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
            reasoning_tokens: usage.reasoning_tokens,
            cache_read_tokens: usage.cache_read_tokens.unwrap_or(0),
            cache_write_tokens: usage.cache_write_tokens.unwrap_or(0),
            cost,
            tools,
            duration_ms,
            model_duration_ms,
        };
        let _ = self.trace_writer.write_turn(&rec);
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn execute_tool_waves(
        &mut self,
        tool_uses: &[(String, String, Value)],
        waves: &[Vec<ToolExecutionEntry>],
        truncated_turn: bool,
        schema_by_name: &BTreeMap<String, ToolSchema>,
        mut streaming_exec: Option<&mut StreamingReadExecutor>,
        on_event: &mut dyn FnMut(EngineEvent),
    ) -> ToolBatchOutcome {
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
        let mut tool_durations_ms: Vec<Option<u64>> = vec![None; tool_uses.len()];
        let (mut tool_ctx, subagent_claims_ctx) = if let Some(exec) = streaming_exec.as_deref() {
            self.sync_live_permission_mode();
            let mut ctx = (*exec.tool_ctx).clone();
            ctx.permission_mode = self.config.permission_mode;
            ctx.permission_rules = self.config.permission_rules.clone();
            ctx.approve_bash = self.config.approve_bash.clone();
            let claims = ctx.subagent_claims_ctx.clone();
            // Refresh host-protected ("Mine") paths after model streaming so user edits
            // made while the turn streamed are enforced identically to `build_turn_tool_context`.
            if let Some((ref dir, ref tid, _)) = claims {
                ctx.protected_paths = read_protected_paths(dir, tid);
            }
            (ctx, claims)
        } else {
            self.build_turn_tool_context()
        };

        let mut steered_now: Vec<String> = Vec::new();
        let mut ui_halted = false;
        for (wave_idx, wave) in waves.iter().enumerate() {
            self.sync_live_permission_mode();
            tool_ctx.permission_mode = self.config.permission_mode;
            tool_ctx.permission_rules = self.config.permission_rules.clone();
            if !self.steering.is_empty() {
                steered_now = self.steering.drain_all();
                break;
            }

            let mut runnable_builtins = Vec::new();
            let mut runnable_mcp = Vec::new();
            let mut runnable_spawns = Vec::new();
            let mut runnable_messages = Vec::new();
            let mut runnable_session_sends: Vec<(usize, Value)> = Vec::new();
            let mut deferred_reuses: Vec<(usize, usize)> = Vec::new();
            for entry in wave {
                let (_, name, raw_input) = &tool_uses[entry.index];
                if let Some(orig_idx) = entry.duplicate_of {
                    if entry.reuse_result {
                        if let Some(prev) = &exec_results[orig_idx] {
                            exec_results[entry.index] = Some(prev.clone());
                            if tool_durations_ms[orig_idx].is_some() {
                                tool_durations_ms[entry.index] = Some(0);
                            }
                        } else {
                            deferred_reuses.push((entry.index, orig_idx));
                        }
                        continue;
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
                    if let Some(schema) = schema_by_name.get(name.as_str())
                        && let Some(err) = validate_builtin_input(name, &input_obj, schema)
                    {
                        exec_results[entry.index] = Some(ToolExecResult::refused(err));
                        continue;
                    }
                    if name == "spawn_subagent" {
                        runnable_spawns.push((entry.index, input_obj));
                    } else {
                        runnable_messages.push((entry.index, input_obj));
                    }
                    continue;
                }

                if let Some(mcp_tool) = self.mcp_session.tools.iter().find(|t| t.name == *name) {
                    match prepare_mcp_tool_call(
                        &self.config,
                        mcp_tool,
                        subagent_claims_ctx.as_ref(),
                        tool_ctx.project_key.as_deref(),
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
                let scope = crate::tool_eligibility::SessionToolScope {
                    worldline_candidate: self.config.worldline_candidate,
                    subagent_tools_visible: self.config.subagent.depth
                        < crate::subagents::MAX_SUBAGENT_DEPTH
                        && !self.config.read_only,
                };
                if session_omits_tool_for_mode(name, scope, self.config.read_only) {
                    exec_results[entry.index] = Some(ToolExecResult::refused(format!(
                        "error: tool '{name}' is not available in this session scope"
                    )));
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
                let is_ui_cleanup_close = (matches!(name.as_str(), "preview" | "browser")
                    && input_obj.get("action").and_then(Value::as_str) == Some("close"))
                    || (name == "desktop"
                        && matches!(
                            input_obj.get("action").and_then(Value::as_str),
                            Some("detach" | "close")
                        ));
                if ui_halted
                    && !is_ui_cleanup_close
                    && matches!(name.as_str(), "preview" | "browser" | "desktop")
                {
                    exec_results[entry.index] = Some(ToolExecResult::refused(
                        "error: remaining UI actions halted after prior UI failure in this turn",
                    ));
                    continue;
                }
                if let Some(schema) = schema_by_name.get(name.as_str())
                    && let Some(err) = validate_builtin_input(name, &input_obj, schema)
                {
                    exec_results[entry.index] = Some(ToolExecResult::refused(err));
                    continue;
                }
                let sessions_mut_action = (name == "sessions")
                    .then(|| {
                        input_obj
                            .get("action")
                            .and_then(Value::as_str)
                            .map(str::trim)
                    })
                    .flatten()
                    .filter(|act| {
                        matches!(
                            *act,
                            "send"
                                | "board_post"
                                | "board_delete"
                                | "close"
                                | "claims_acquire"
                                | "claims_release"
                                | "plan_add"
                                | "plan_claim"
                                | "plan_claim_next"
                                | "plan_wait"
                                | "plan_submit_review"
                                | "plan_complete"
                        )
                    });
                if let Some(act) = sessions_mut_action {
                    if self.config.plan_mode {
                        exec_results[entry.index] = Some(ToolExecResult::refused(format!(
                            "error: /plan mode permits read-only tools only; 'sessions' {act} was refused"
                        )));
                        continue;
                    }
                    if self.config.read_only {
                        exec_results[entry.index] = Some(ToolExecResult::refused(format!(
                            "error: read-only mode refuses 'sessions' {act}"
                        )));
                        continue;
                    }
                    if self.config.worldline_candidate {
                        exec_results[entry.index] = Some(ToolExecResult::refused(format!(
                            "error: sessions {act} is disabled in worldline candidates"
                        )));
                        continue;
                    }
                    if self.config.subagent.depth >= crate::subagents::MAX_SUBAGENT_DEPTH {
                        exec_results[entry.index] = Some(ToolExecResult::refused(format!(
                            "error: sessions {act} is not available in background subagents; tasks needing peer/Plan Board coordination or tab management should be launched as interactive sessions via handoff"
                        )));
                        continue;
                    }
                    runnable_session_sends.push((entry.index, input_obj));
                    continue;
                }
                let memory_mut_action = (name == "memory")
                    .then(|| {
                        input_obj
                            .get("action")
                            .and_then(Value::as_str)
                            .map(str::trim)
                    })
                    .flatten()
                    .filter(|act| matches!(*act, "save" | "delete"));
                if let Some(act) = memory_mut_action {
                    if self.config.plan_mode {
                        exec_results[entry.index] = Some(ToolExecResult::refused(format!(
                            "error: /plan mode permits read-only tools only; 'memory' {act} was refused"
                        )));
                        continue;
                    }
                    if self.config.read_only {
                        exec_results[entry.index] = Some(ToolExecResult::refused(format!(
                            "error: read-only mode refuses 'memory' {act}"
                        )));
                        continue;
                    }
                    if self.config.worldline_candidate {
                        exec_results[entry.index] = Some(ToolExecResult::refused(format!(
                            "error: memory {act} is disabled in worldline candidates"
                        )));
                        continue;
                    }
                    if self.config.subagent.depth >= crate::subagents::MAX_SUBAGENT_DEPTH {
                        exec_results[entry.index] = Some(ToolExecResult::refused(format!(
                            "error: memory {act} is restricted to primary interactive sessions; background subagents may read/search memories only"
                        )));
                        continue;
                    }
                }
                if name == "patch" {
                    let mut denied: Option<String> = None;
                    for target_path in crate::tools::patch::extract_patch_target_paths(&input_obj) {
                        if let Err(err) = admit_host_mutation(
                            self.config.subagent.events_dir.as_deref(),
                            self.config.subagent.terminal_id.as_deref(),
                            &self.config.cwd,
                            name,
                            &target_path,
                            &tool_ctx.protected_paths,
                            &self.config.cancel,
                        ) {
                            denied = Some(err);
                            break;
                        }
                    }
                    if let Some(err) = denied {
                        exec_results[entry.index] = Some(ToolExecResult::refused(err));
                        continue;
                    }
                } else if matches!(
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

            for (idx, name, inp) in runnable_builtins.iter().chain(runnable_mcp.iter()) {
                let call_id = tool_uses[*idx].0.clone();
                let path_hint = crate::tools::tool_input_path_hint(inp);
                let display_hint = crate::tools::tool_input_display_hint(name, inp);
                self.config
                    .sidecar
                    .emit_tool_start(name, path_hint.as_deref());
                on_event(EngineEvent::ToolStart {
                    call_id,
                    name: name.clone(),
                    path: display_hint,
                });
            }
            for (idx, _) in &runnable_spawns {
                let call_id = tool_uses[*idx].0.clone();
                self.config.sidecar.emit_tool_start("spawn_subagent", None);
                on_event(EngineEvent::ToolStart {
                    call_id,
                    name: "spawn_subagent".to_string(),
                    path: None,
                });
            }
            for (idx, _) in &runnable_messages {
                let call_id = tool_uses[*idx].0.clone();
                self.config
                    .sidecar
                    .emit_tool_start("message_subagent", None);
                on_event(EngineEvent::ToolStart {
                    call_id,
                    name: "message_subagent".to_string(),
                    path: None,
                });
            }
            for (idx, _) in &runnable_session_sends {
                let call_id = tool_uses[*idx].0.clone();
                self.config.sidecar.emit_tool_start("sessions", None);
                on_event(EngineEvent::ToolStart {
                    call_id,
                    name: "sessions".to_string(),
                    path: None,
                });
            }

            let edit_indices: Vec<usize> = runnable_builtins
                .iter()
                .filter(|(_, name, _)| {
                    matches!(name.as_str(), "edit" | "edit_file" | "write_file" | "patch")
                })
                .map(|(idx, _, _)| *idx)
                .collect();
            let mut prefetched_handles = Vec::new();
            if wave_idx == 0
                && let Some(exec) = streaming_exec.as_deref_mut()
            {
                let mode_unchanged = tool_ctx.permission_mode == exec.tool_ctx.permission_mode;
                let mut remaining = Vec::with_capacity(runnable_builtins.len());
                for (idx, name, inp) in runnable_builtins {
                    let call_id = &tool_uses[idx].0;
                    let bash_still_allowed = name != "bash"
                        || (tool_ctx.permission_mode != AgentPermissionMode::Ask
                            && inp
                                .get("command")
                                .and_then(Value::as_str)
                                .is_some_and(|cmd| {
                                    crate::permissions::evaluate_bash_permission(
                                        tool_ctx.permission_mode,
                                        &tool_ctx.permission_rules,
                                        cmd,
                                    ) == crate::permissions::PermissionDecision::Allow
                                }));
                    // Never reuse a speculative handle if the live permission mode changed
                    // while streaming (e.g. tightened `Always` -> `Ask`).
                    if mode_unchanged
                        && bash_still_allowed
                        && let Some(handle) = exec.take_prefetched(call_id, &name, &inp)
                    {
                        prefetched_handles.push((idx, name, inp, handle));
                    } else {
                        remaining.push((idx, name, inp));
                    }
                }
                runnable_builtins = remaining;
            }
            if runnable_builtins.len() > 1 {
                let batch = run_builtin_batch(&tool_ctx, &runnable_builtins);
                for (idx, res, duration_ms) in batch {
                    emit_tool_completion_preview(on_event, &tool_uses[idx], &res);
                    exec_results[idx] = Some(res);
                    tool_durations_ms[idx] = Some(duration_ms);
                }
            } else if let Some((idx, name, inp)) = runnable_builtins.into_iter().next() {
                let call_id = tool_uses[idx].0.clone();
                let mut progress_cb = |preview: &str| {
                    on_event(EngineEvent::ToolProgress {
                        call_id: call_id.clone(),
                        name: name.clone(),
                        output: preview.to_string(),
                    });
                };
                let started = Instant::now();
                let res = execute_builtin_tool_with_progress(
                    &tool_ctx,
                    &name,
                    &inp,
                    Some(&mut progress_cb),
                );
                let duration_ms = started.elapsed().as_millis() as u64;
                if res.is_error && matches!(name.as_str(), "preview" | "browser" | "desktop") {
                    ui_halted = true;
                }
                emit_tool_completion_preview(on_event, &tool_uses[idx], &res);
                exec_results[idx] = Some(res);
                tool_durations_ms[idx] = Some(duration_ms);
            }
            for (idx, name, inp, handle) in prefetched_handles {
                let (mut res, mut duration_ms) = handle
                    .join()
                    .unwrap_or_else(|_| (ToolExecResult::err("error: worker panicked"), 0));
                // Speculative execution ran with `approve_bash: None`; if any credential read
                // (e.g. via symlink inside `read_file`, `read_files`, or `symbols`) was
                // auto-refused while an interactive approval hook is present, re-run with
                // `tool_ctx` so the user gets prompted cleanly.
                if res.secret_approval_refused && tool_ctx.approve_bash.is_some() {
                    if matches!(name.as_str(), "read_file" | "read_files") {
                        crate::tools::fs_tools::clear_injected_path_rules(
                            tool_ctx.current_session_id.as_deref(),
                            Some(&tool_ctx.cwd),
                        );
                    }
                    let started = Instant::now();
                    res = execute_builtin_tool_with_progress(&tool_ctx, &name, &inp, None);
                    duration_ms = started.elapsed().as_millis() as u64;
                }
                emit_tool_completion_preview(on_event, &tool_uses[idx], &res);
                exec_results[idx] = Some(res);
                tool_durations_ms[idx] = Some(duration_ms);
            }
            if wave_idx == 0
                && let Some(exec) = streaming_exec.as_deref_mut()
            {
                exec.reset();
            }
            if edit_indices.iter().any(|&idx| {
                exec_results[idx]
                    .as_ref()
                    .is_some_and(|r| r.executed && !r.is_error)
            }) {
                self.reset_no_progress_hops();
            }

            if !runnable_mcp.is_empty() {
                for (idx, res, duration_ms) in self.mcp_session.call_batch(&runnable_mcp) {
                    tool_durations_ms[idx] = Some(duration_ms);
                    exec_results[idx] = Some(ToolExecResult {
                        content: res.content,
                        images: Vec::new(),
                        is_error: res.is_error,
                        executed: true,
                        exit_code: None,
                        touched_path: None,
                        repro: None,
                        secret_approval_refused: false,
                    });
                }
            }

            if !runnable_spawns.is_empty() {
                let started = Instant::now();
                let batch_results = execute_spawn_subagent_batch(
                    &self.config,
                    &mut self.subagent_registry,
                    &runnable_spawns,
                    self.preferences_path.as_deref(),
                );
                let batch_duration_ms = started.elapsed().as_millis() as u64;
                on_event(EngineEvent::SubagentCount(
                    self.subagent_registry.active_runs().len(),
                ));
                let any_spawn_ok = batch_results.iter().any(|(_, res)| !res.is_error);
                for (idx, res) in batch_results {
                    if res.executed {
                        tool_durations_ms[idx] = Some(batch_duration_ms);
                    }
                    exec_results[idx] = Some(res);
                }
                if any_spawn_ok {
                    self.reset_no_progress_hops();
                }
            }

            for (idx, inp) in runnable_messages {
                let started = Instant::now();
                let res = execute_message_subagent(&self.config, &mut self.subagent_registry, &inp);
                let duration_ms = started.elapsed().as_millis() as u64;
                on_event(EngineEvent::SubagentCount(
                    self.subagent_registry.active_runs().len(),
                ));
                if res.executed {
                    tool_durations_ms[idx] = Some(duration_ms);
                }
                exec_results[idx] = Some(res);
            }

            // Same-turn orchestration reset: a successful handoff earlier in
            // this turn must clear stale hops before later session sends run,
            // even when the turn started at the hop cap.
            if wave.iter().any(|entry| {
                let (_, name, inp) = &tool_uses[entry.index];
                exec_results[entry.index]
                    .as_ref()
                    .is_some_and(|res| orchestration_success_resets_hops(name, inp, res))
            }) {
                self.reset_no_progress_hops();
            }

            for (idx, inp) in runnable_session_sends {
                let target_key = sessions_hop_target_key(&inp);
                let effective_hop = match target_key.as_deref() {
                    Some(k) => {
                        let mut cur = self
                            .no_progress_hops_by_target
                            .get(k)
                            .copied()
                            .unwrap_or(0)
                            .max(self.unattributed_no_progress_hops);
                        if let Some(owner_tid) = self.reopen_owner_by_key.get(k) {
                            cur = cur.max(
                                self.no_progress_hops_by_target
                                    .get(&format!("peer:{owner_tid}"))
                                    .copied()
                                    .unwrap_or(0),
                            );
                        }
                        cur
                    }
                    None => self.unattributed_no_progress_hops,
                };
                let started = Instant::now();
                let res =
                    crate::tools::sessions::run_sessions_with_hop(&tool_ctx, &inp, effective_hop);
                let duration_ms = started.elapsed().as_millis() as u64;
                let action_name = inp.get("action").and_then(Value::as_str).map(str::trim);
                let should_count_hop = !res.is_error
                    && if action_name == Some("plan_complete") {
                        plan_complete_reopen_notified_owner(&inp, &res.content)
                    } else {
                        true
                    };
                if should_count_hop {
                    let parsed_resp = parse_sessions_response_json(&res.content);
                    let host_hop = parsed_resp
                        .as_ref()
                        .and_then(|v| v.get("hop"))
                        .and_then(Value::as_u64)
                        .and_then(|h| u8::try_from(h).ok());
                    let canonical_peer_tid = parsed_resp
                        .as_ref()
                        .and_then(|v| {
                            v.get("targetTerminalId")
                                .and_then(Value::as_str)
                                .or_else(|| v.get("reviewerTerminalId").and_then(Value::as_str))
                                .or_else(|| {
                                    if action_name == Some("plan_submit_review") {
                                        v.pointer("/task/reviewerTerminalId")
                                            .and_then(Value::as_str)
                                    } else {
                                        None
                                    }
                                })
                                .or_else(|| {
                                    if action_name == Some("plan_complete") {
                                        v.pointer("/task/ownerTerminalId").and_then(Value::as_str)
                                    } else {
                                        None
                                    }
                                })
                        })
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(ToString::to_string);
                    let canonical_peer_sid = parsed_resp
                        .as_ref()
                        .and_then(|v| {
                            v.get("targetSessionId")
                                .and_then(Value::as_str)
                                .or_else(|| {
                                    if action_name == Some("plan_submit_review") {
                                        v.pointer("/spawnedReviewer/sessionId")
                                            .and_then(Value::as_str)
                                    } else {
                                        None
                                    }
                                })
                                .or_else(|| {
                                    if action_name == Some("plan_complete") {
                                        v.pointer("/task/ownerSessionId").and_then(Value::as_str)
                                    } else {
                                        None
                                    }
                                })
                        })
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(ToString::to_string);
                    let resolved_key = target_key
                        .or_else(|| canonical_peer_tid.as_ref().map(|tid| format!("peer:{tid}")));
                    if let Some(key) = resolved_key {
                        let mut peer_ids: Vec<String> = Vec::new();
                        if let Some(ref tid) = canonical_peer_tid {
                            peer_ids.push(tid.clone());
                        }
                        if let Some(ref sid) = canonical_peer_sid
                            && !peer_ids.iter().any(|id| id == sid)
                        {
                            peer_ids.push(sid.clone());
                        }
                        if let Some(raw_peer) = key.strip_prefix("peer:").map(str::trim)
                            && !raw_peer.is_empty()
                            && !peer_ids.iter().any(|id| id == raw_peer)
                        {
                            peer_ids.push(raw_peer.to_string());
                        }
                        if let Some(existing_owner) = self.reopen_owner_by_key.get(&key)
                            && !peer_ids.iter().any(|id| id == existing_owner)
                        {
                            peer_ids.push(existing_owner.clone());
                        }
                        if action_name == Some("plan_complete")
                            && let Some(ref owner_tid) = canonical_peer_tid
                        {
                            self.reopen_owner_by_key
                                .insert(key.clone(), owner_tid.clone());
                        }
                        let matching_reopen_keys: Vec<String> = self
                            .reopen_owner_by_key
                            .iter()
                            .filter(|(_, owner)| peer_ids.iter().any(|pid| pid == *owner))
                            .map(|(k, _)| k.clone())
                            .collect();

                        if host_hop == Some(0) {
                            self.no_progress_hops_by_target.remove(&key);
                            for pid in &peer_ids {
                                self.no_progress_hops_by_target
                                    .remove(&format!("peer:{pid}"));
                            }
                            for rk in matching_reopen_keys {
                                self.no_progress_hops_by_target.remove(&rk);
                                self.reopen_owner_by_key.remove(&rk);
                            }
                        } else {
                            let next = host_hop
                                .filter(|&h| {
                                    (1..=selt_shared::session_inbox::MAX_NO_PROGRESS_HOPS)
                                        .contains(&h)
                                })
                                .unwrap_or_else(|| {
                                    effective_hop
                                        .saturating_add(1)
                                        .min(selt_shared::session_inbox::MAX_NO_PROGRESS_HOPS)
                                });
                            self.no_progress_hops_by_target.insert(key, next);
                            for pid in &peer_ids {
                                self.no_progress_hops_by_target
                                    .insert(format!("peer:{pid}"), next);
                            }
                            for rk in matching_reopen_keys {
                                self.no_progress_hops_by_target.insert(rk, next);
                            }
                        }
                        self.recompute_no_progress_hops_summary();
                    }
                }
                if orchestration_success_resets_hops("sessions", &inp, &res) {
                    self.reset_no_progress_hops();
                }
                exec_results[idx] = Some(res);
                tool_durations_ms[idx] = Some(duration_ms);
            }

            for (dup_idx, orig_idx) in deferred_reuses {
                if let Some(prev) = &exec_results[orig_idx] {
                    exec_results[dup_idx] = Some(prev.clone());
                    if tool_durations_ms[orig_idx].is_some() {
                        tool_durations_ms[dup_idx] = Some(0);
                    }
                }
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
        ToolBatchOutcome {
            results: exec_results,
            durations_ms: tool_durations_ms,
            steered: steered_now,
        }
    }
}

/// Returns `true` only when a `sessions(action="plan_complete", outcome="reopen", message=...)`
/// call actually notified the owning worker tab (failing closed unless the response JSON
/// explicitly reports `"notifiedOwner": true`).
pub(crate) fn plan_complete_reopen_notified_owner(input: &Value, res_content: &str) -> bool {
    let is_reopen_with_msg = input.get("action").and_then(Value::as_str).map(str::trim)
        == Some("plan_complete")
        && input.get("outcome").and_then(Value::as_str).map(str::trim) == Some("reopen")
        && input
            .get("message")
            .and_then(Value::as_str)
            .map(str::trim)
            .is_some_and(|s| !s.is_empty());
    if !is_reopen_with_msg {
        return false;
    }
    parse_sessions_response_json(res_content)
        .and_then(|v| v.get("notifiedOwner").and_then(Value::as_bool))
        .unwrap_or(false)
}

/// Whether a successful tool result counts as orchestration progress that
/// resets no-progress hops mid-turn (`handoff`, `plan_add`, or `plan_complete`
/// with done/empty outcome), mirroring `record_tool_outcome_side_effects`.
fn orchestration_success_resets_hops(name: &str, inp: &Value, res: &ToolExecResult) -> bool {
    if res.is_error || !res.executed {
        return false;
    }
    if name == "handoff" {
        return true;
    }
    if name != "sessions" {
        return false;
    }
    let action = inp.get("action").and_then(Value::as_str).map(str::trim);
    if action == Some("plan_add") {
        return true;
    }
    action == Some("plan_complete")
        && match inp.get("outcome") {
            None | Some(Value::Null) => true,
            Some(v) => v.as_str().is_some_and(|s| {
                let s = s.trim();
                s.is_empty() || s == "done"
            }),
        }
}

fn parse_sessions_response_json(content: &str) -> Option<Value> {
    content
        .lines()
        .rev()
        .find_map(|line| serde_json::from_str::<Value>(line.trim()).ok())
}

/// Return a per-peer or per-topic hop-tracking key for inter-session `sessions`
/// mutations that can notify another session. Peer-directed actions (`send`,
/// `plan_submit_review`) share the same `peer:<id>` key so zero-edit ping-pong
/// across review/send still trips the loop guard while unrelated peers remain
/// isolated.
fn sessions_hop_target_key(inp: &Value) -> Option<String> {
    let action = inp.get("action").and_then(Value::as_str).map(str::trim)?;
    match action {
        "send" => {
            let dest = inp
                .get("terminal_id")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .or_else(|| {
                    inp.get("session_id")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                })
                .unwrap_or("unknown");
            Some(format!("peer:{dest}"))
        }
        "board_post" => {
            let kind_is_status = inp
                .get("kind")
                .and_then(Value::as_str)
                .map(str::trim)
                .is_some_and(|k| k.eq_ignore_ascii_case("status"));
            let broadcast = inp
                .get("broadcast")
                .and_then(Value::as_bool)
                .unwrap_or(!kind_is_status);
            let has_targets = inp
                .get("notify_terminals")
                .and_then(Value::as_array)
                .is_some_and(|arr| !arr.is_empty());
            if !broadcast && !has_targets {
                return None;
            }
            let topic = inp
                .get("topic")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or("general")
                .to_ascii_lowercase();
            Some(format!("board:{topic}"))
        }
        "plan_submit_review" => inp
            .get("reviewer_terminal_id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|rtid| format!("peer:{rtid}")),
        "plan_complete" => {
            let is_reopen = inp.get("outcome").and_then(Value::as_str).map(str::trim)
                == Some("reopen")
                && inp
                    .get("message")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .is_some_and(|s| !s.is_empty());
            if !is_reopen {
                return None;
            }
            let selector = inp
                .get("task_id")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(|id| format!("plan_complete:{id}"))
                .or_else(|| {
                    inp.get("task_index")
                        .and_then(Value::as_u64)
                        .map(|idx| format!("plan_complete:#{idx}"))
                })
                .or_else(|| {
                    inp.get("task_text")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(|text| format!("plan_complete:{text}"))
                });
            Some(selector.unwrap_or_else(|| "plan_complete".to_string()))
        }
        _ => None,
    }
}

const TOOL_RECORD_TRUNCATE_MARKER: &str = "\n… [truncated to fit session record limit]";

fn serialized_message_record_len(storage_seq: u64, msg: &ReplayMessage) -> Result<usize, String> {
    let record = StoredSessionRecord::Message {
        storage_seq,
        message: msg.clone(),
    };
    let encoded = serde_json::to_string(&record)
        .map_err(|e| format!("failed to encode session record: {e}"))?;
    Ok(encoded.len() + 1)
}

fn truncate_str_to_max_bytes(s: &str, max_bytes: usize) -> String {
    if s.len() <= max_bytes {
        return s.to_string();
    }
    let keep = max_bytes.saturating_sub(TOOL_RECORD_TRUNCATE_MARKER.len());
    let mut cut = keep.min(s.len());
    while cut > 0 && !s.is_char_boundary(cut) {
        cut -= 1;
    }
    let mut out = String::with_capacity(cut + TOOL_RECORD_TRUNCATE_MARKER.len());
    out.push_str(&s[..cut]);
    out.push_str(TOOL_RECORD_TRUNCATE_MARKER);
    out
}

/// Ensure a tool-result `ReplayMessage` fits within `MAX_SESSION_RECORD_BYTES` even when
/// multiple parallel tools emit large text payloads in a single turn.
fn bound_tool_message_record(storage_seq: u64, msg: &mut ReplayMessage) -> Result<(), String> {
    let mut cur_len = serialized_message_record_len(storage_seq, msg)?;
    if cur_len <= MAX_SESSION_RECORD_BYTES {
        return Ok(());
    }
    for _ in 0..32 {
        if cur_len <= MAX_SESSION_RECORD_BYTES {
            break;
        }
        let excess = cur_len.saturating_sub(MAX_SESSION_RECORD_BYTES);
        let changed = {
            let ReplayContent::Blocks(blocks) = &mut msg.content else {
                return Ok(());
            };
            let mut best_target: Option<(usize, Option<usize>, usize)> = None;
            for (bi, block) in blocks.iter().enumerate() {
                if block.get("type").and_then(Value::as_str) != Some("tool_result") {
                    continue;
                }
                match block.get("content") {
                    Some(Value::String(s)) => {
                        if s.len() > TOOL_RECORD_TRUNCATE_MARKER.len() + 64
                            && best_target.is_none_or(|(_, _, len)| s.len() > len)
                        {
                            best_target = Some((bi, None, s.len()));
                        }
                    }
                    Some(Value::Array(items)) => {
                        for (ii, item) in items.iter().enumerate() {
                            if item.get("type").and_then(Value::as_str) == Some("text")
                                && let Some(s) = item.get("text").and_then(Value::as_str)
                                && s.len() > TOOL_RECORD_TRUNCATE_MARKER.len() + 64
                                && best_target.is_none_or(|(_, _, len)| s.len() > len)
                            {
                                best_target = Some((bi, Some(ii), s.len()));
                            }
                        }
                    }
                    _ => {}
                }
            }
            if let Some((bi, maybe_ii, len)) = best_target {
                let cut = (excess + 4_096)
                    .min(len.saturating_sub(TOOL_RECORD_TRUNCATE_MARKER.len() + 64));
                let target_len = len.saturating_sub(cut.max(1));
                if let Some(ii) = maybe_ii {
                    if let Some(Value::Array(items)) = blocks[bi].get_mut("content")
                        && let Some(obj) = items.get_mut(ii).and_then(Value::as_object_mut)
                        && let Some(s) = obj.get("text").and_then(Value::as_str)
                    {
                        let shrunk = truncate_str_to_max_bytes(s, target_len);
                        obj.insert("text".to_string(), Value::String(shrunk));
                    }
                } else if let Some(obj) = blocks[bi].as_object_mut()
                    && let Some(s) = obj.get("content").and_then(Value::as_str)
                {
                    let shrunk = truncate_str_to_max_bytes(s, target_len);
                    obj.insert("content".to_string(), Value::String(shrunk));
                }
                true
            } else {
                false
            }
        };
        if !changed {
            break;
        }
        cur_len = serialized_message_record_len(storage_seq, msg)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bound_tool_message_record_truncates_oversized_multi_tool_text_under_limit() {
        let huge = "á".repeat(400_000); // ~800 KB UTF-8 each -> 1.6 MB total > 1 MiB limit.
        let mut msg = ReplayMessage {
            role: MessageRole::User,
            content: ReplayContent::Blocks(vec![
                json!({
                    "type": "tool_result",
                    "tool_use_id": "c1",
                    "is_error": false,
                    "content": huge,
                }),
                json!({
                    "type": "tool_result",
                    "tool_use_id": "c2",
                    "is_error": false,
                    "content": [{ "type": "text", "text": huge }],
                }),
            ]),
            sseq: 10,
            tokens: None,
        };
        assert!(serialized_message_record_len(10, &msg).unwrap() > MAX_SESSION_RECORD_BYTES);
        bound_tool_message_record(10, &mut msg).unwrap();
        assert!(serialized_message_record_len(10, &msg).unwrap() <= MAX_SESSION_RECORD_BYTES);
        let ReplayContent::Blocks(blocks) = &msg.content else {
            panic!("expected blocks");
        };
        let s1 = blocks[0]["content"].as_str().unwrap();
        let s2 = blocks[1]["content"][0]["text"].as_str().unwrap();
        assert!(
            s1.contains("truncated to fit session record limit")
                || s2.contains("truncated to fit session record limit")
        );
    }

    #[test]
    fn compute_main_turn_cost_prefers_authoritative_reported_usd_over_catalog() {
        let mut catalog = RateCatalog::default();
        let scope = RateScope {
            provider: "openrouter".into(),
            protocol: "openai-completions".into(),
            model: "anthropic/claude-sonnet-4".into(),
            route: "direct".into(),
            role: RateRole::Main,
        };
        catalog.rates.insert(
            catalog_key(
                ProviderId::OpenRouter,
                "anthropic/claude-sonnet-4",
                RateRole::Main,
            ),
            crate::rates::RateSnapshot {
                scope: scope.clone(),
                source: "models.dev".into(),
                version: Some("1".into()),
                looked_up_at: "2026-01-01T00:00:00Z".into(),
                cache_write_ttl_class: None,
                reasoning_billing: None,
                rates: crate::rates::RateValues {
                    input: Some(3.0),
                    cache_read: Some(0.3),
                    cache_write: Some(3.75),
                    output: Some(15.0),
                    reasoning: None,
                    storage: None,
                },
            },
        );
        let usage = ResponseUsage {
            uncached_input_tokens: Some(1_000_000),
            output_tokens: 100_000,
            reported_usd: Some(0.1234),
            ..Default::default()
        };
        let cost = compute_main_turn_cost(
            Some(&catalog),
            ProviderId::OpenRouter,
            ProviderProtocol::OpenAiCompletions,
            "anthropic/claude-sonnet-4",
            &usage,
        );
        assert_eq!(cost.usd, Some(0.1234));
        assert_eq!(cost.source.as_deref(), Some("provider-reported"));
    }

    struct StubTransport {
        response: std::sync::Mutex<Option<crate::protocol::wire::ModelResponse>>,
        seen_max_tokens: std::sync::Mutex<Vec<u64>>,
    }

    impl ProviderTransport for StubTransport {
        fn stream_turn(
            &self,
            params: &TurnRequestParams<'_>,
            _cancel: &AtomicBool,
            _on_delta: &mut dyn FnMut(crate::protocol::wire::StreamDelta),
        ) -> Result<crate::protocol::wire::ModelResponse, String> {
            self.seen_max_tokens.lock().unwrap().push(params.max_tokens);
            Ok(self.response.lock().unwrap().clone().unwrap_or_else(|| {
                crate::protocol::wire::ModelResponse {
                    blocks: vec![json!({ "type": "text", "text": "ok" })],
                    stop_reason: crate::protocol::wire::StopReason::EndTurn,
                    usage: ResponseUsage::default(),
                }
            }))
        }
    }

    #[test]
    fn summarize_evicted_returns_none_on_stream_interrupted() {
        let transport = StubTransport {
            response: std::sync::Mutex::new(Some(crate::protocol::wire::ModelResponse {
                blocks: vec![json!({ "type": "text", "text": "partial truncated summary" })],
                stop_reason: crate::protocol::wire::StopReason::Other(
                    "stream_interrupted".to_string(),
                ),
                usage: ResponseUsage::default(),
            })),
            seen_max_tokens: std::sync::Mutex::new(Vec::new()),
        };
        let evicted = vec![ReplayMessage {
            role: MessageRole::User,
            content: ReplayContent::Text("fix the bug in src/lib.rs".to_string()),
            sseq: 1,
            tokens: None,
        }];
        let inv = FileInventory::default();
        let cancel = AtomicBool::new(false);
        let res = summarize_evicted_with_transport(
            &transport,
            ProviderId::Anthropic,
            "claude-sonnet-5-5",
            None,
            &CatalogRouteHints::default(),
            "sess-summary-int",
            &cancel,
            &evicted,
            &inv,
        );
        assert!(
            res.is_none(),
            "stream_interrupted summary response must return None"
        );
    }

    #[test]
    fn resolve_summary_target_defaults_to_session_and_checks_auth_cross_provider() {
        assert_eq!(
            resolve_summary_target(ProviderId::OpenRouter, "meta/muse-ember-1.1", None, |_| {
                true
            },),
            (ProviderId::OpenRouter, "meta/muse-ember-1.1".to_string())
        );
        assert_eq!(
            resolve_summary_target(
                ProviderId::OpenRouter,
                "meta/muse-ember-1.1",
                Some("openrouter/openai/gpt-6-luna"),
                |_| false,
            ),
            (ProviderId::OpenRouter, "openai/gpt-6-luna".to_string())
        );
        assert_eq!(
            resolve_summary_target(
                ProviderId::OpenRouter,
                "meta/muse-ember-1.1",
                Some("openai-codex/gpt-6.3-astra"),
                |p| p == ProviderId::OpenAiCodex,
            ),
            (ProviderId::OpenAiCodex, "gpt-6.3-astra".to_string())
        );
        assert_eq!(
            resolve_summary_target(
                ProviderId::OpenRouter,
                "meta/muse-ember-1.1",
                Some("openai-codex/gpt-6.3-astra"),
                |_| false,
            ),
            (ProviderId::OpenRouter, "meta/muse-ember-1.1".to_string())
        );
    }

    #[test]
    fn compact_now_clears_injected_path_rules_and_set_max_tokens_updates_requests() {
        let dir = std::env::temp_dir().join(format!(
            "selt-compact-now-rules-{}",
            uuid::Uuid::new_v4().simple()
        ));
        std::fs::create_dir_all(dir.join("src")).unwrap();
        let skill_dir = dir.join(".agents/skills/rust-rule");
        std::fs::create_dir_all(&skill_dir).unwrap();
        std::fs::write(
            skill_dir.join("SKILL.md"),
            "---\nname: rust-rule\npaths: [\"src/**/*.rs\"]\n---\nCOMPACT_NOW_RULE_SENTINEL\n",
        )
        .unwrap();
        std::fs::write(dir.join("src/lib.rs"), "pub fn demo() {}\n").unwrap();

        let sid = format!("sess-compact-now-{}", uuid::Uuid::new_v4().simple());
        let bundle = crate::session::SessionBundle::new(dir.join("bundle"));
        let transport = StubTransport {
            response: std::sync::Mutex::new(None),
            seen_max_tokens: std::sync::Mutex::new(Vec::new()),
        };
        let cfg = crate::engine::AgentConfig {
            provider: ProviderId::Anthropic,
            model: "claude-sonnet-4-5".to_string(),
            cwd: dir.clone(),
            user_agents_path: None,
            user_skill_dir: None,
            session_id: sid.clone(),
            session_bundle: bundle,
            sidecar: crate::sidecar::SidecarWriter::new(None, None, 0),
            effort: EffortLevel::Off,
            max_tokens: 16_384,
            context_window: Some(8_000),
            catalog_hints: CatalogRouteHints::default(),
            permission_mode: AgentPermissionMode::Always,
            permission_rules: ProjectPermissionRules::default(),
            plan_mode: false,
            read_only: false,
            worldline_candidate: false,
            mcp_config_path: None,
            mcp_auth_path: None,
            allow_loopback_mcp: false,
            subagent: crate::engine::SubagentRuntimeConfig::default(),
            approve_bash: None,
            cancel: Arc::new(AtomicBool::new(false)),
        };
        let mut engine = AgentEngine::new(cfg, transport);

        // Verify set_max_tokens propagates to TurnRequestParams.
        engine.set_max_tokens(4_096);
        let _ = engine.run_prompt("hi", None, &mut |_| {}).unwrap();
        assert_eq!(
            *engine.transport.seen_max_tokens.lock().unwrap(),
            vec![4_096]
        );

        // Inject path rule via read_file and verify deduplication.
        let tool_ctx = ToolContext {
            cwd: dir.clone(),
            allow_paths: BTreeSet::new(),
            protected_paths: BTreeSet::new(),
            skills: engine.skills.clone(),
            permission_mode: AgentPermissionMode::Always,
            permission_rules: Default::default(),
            cancel: Arc::new(AtomicBool::new(false)),
            approve_bash: None,
            subagent_claims_ctx: None,
            sessions_root: None,
            current_session_id: Some(sid.clone()),
            provider: Some(ProviderId::Anthropic),
            worldline_candidate: false,
            project_key: None,
            memory_root: None,
        };
        let r1 = execute_builtin_tool(&tool_ctx, "read_file", &json!({ "path": "src/lib.rs" }));
        assert!(r1.content.contains("<path_rule "));
        let r2 = execute_builtin_tool(&tool_ctx, "read_file", &json!({ "path": "src/lib.rs" }));
        assert!(!r2.content.contains("<path_rule "));

        // Append bulky tool rounds so compact_now reclaims/summarizes.
        for i in 1..=3 {
            engine
                .persist_message(
                    ReplayMessage {
                        role: MessageRole::User,
                        content: ReplayContent::Text(format!("turn {i}")),
                        sseq: 0,
                        tokens: None,
                    },
                    false,
                )
                .unwrap();
            engine
                .persist_message(
                    ReplayMessage {
                        role: MessageRole::Assistant,
                        content: ReplayContent::Blocks(vec![json!({
                            "type": "tool_use",
                            "id": format!("c{i}"),
                            "name": "read_file",
                            "input": { "path": "src/lib.rs" }
                        })]),
                        sseq: 0,
                        tokens: None,
                    },
                    false,
                )
                .unwrap();
            engine
                .persist_message(
                    ReplayMessage {
                        role: MessageRole::User,
                        content: ReplayContent::Blocks(vec![json!({
                            "type": "tool_result",
                            "tool_use_id": format!("c{i}"),
                            "content": "x".repeat(6_000)
                        })]),
                        sseq: 0,
                        tokens: None,
                    },
                    false,
                )
                .unwrap();
        }
        let outcome = engine.compact_now().unwrap();
        assert!(outcome.reclaimed > 0 || outcome.summarized);

        let r3 = execute_builtin_tool(&tool_ctx, "read_file", &json!({ "path": "src/lib.rs" }));
        assert!(
            r3.content.contains("<path_rule "),
            "compact_now must clear injected_path_rules"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn streaming_read_executor_prefetches_reads_and_halts_at_mutation_barrier() {
        let dir = std::env::temp_dir().join(format!(
            "selt-stream-exec-{}",
            uuid::Uuid::new_v4().simple()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("a.txt"), "hello-a\n").unwrap();
        std::fs::write(dir.join("b.txt"), "hello-b\n").unwrap();

        let tool_ctx = ToolContext {
            cwd: dir.clone(),
            allow_paths: BTreeSet::new(),
            protected_paths: BTreeSet::new(),
            skills: Vec::new(),
            permission_mode: AgentPermissionMode::Always,
            permission_rules: Default::default(),
            cancel: Arc::new(AtomicBool::new(false)),
            approve_bash: None,
            subagent_claims_ctx: None,
            sessions_root: None,
            current_session_id: None,
            provider: Some(ProviderId::Anthropic),
            worldline_candidate: false,
            project_key: None,
            memory_root: None,
        };
        let schema_by_name: BTreeMap<String, ToolSchema> = crate::tools::builtin_tool_definitions()
            .into_iter()
            .map(|d| (d.name.to_string(), d.schema))
            .collect();
        let scope = crate::tool_eligibility::SessionToolScope {
            worldline_candidate: false,
            subagent_tools_visible: false,
        };
        let mut exec =
            StreamingReadExecutor::new(tool_ctx, schema_by_name, scope, false, false, true);

        // First pure read + duplicate read + read-only bash.
        exec.on_tool_call_ready("c1".into(), "read_file".into(), json!({ "path": "a.txt" }));
        exec.on_tool_call_ready(
            "c1_dup".into(),
            "read_file".into(),
            json!({ "path": "a.txt" }),
        );
        exec.on_tool_call_ready(
            "c2".into(),
            "bash".into(),
            json!({ "command": "cat b.txt" }),
        );
        // Mutation barrier halts all subsequent speculative execution.
        exec.on_tool_call_ready(
            "c3".into(),
            "write_file".into(),
            json!({ "path": "c.txt", "content": "x" }),
        );
        exec.on_tool_call_ready("c4".into(), "read_file".into(), json!({ "path": "b.txt" }));

        let h1 = exec
            .take_prefetched("c1", "read_file", &json!({ "path": "a.txt" }))
            .expect("c1 prefetched");
        assert!(h1.join().unwrap().0.content.contains("hello-a"));
        assert!(
            exec.take_prefetched("c1_dup", "read_file", &json!({ "path": "a.txt" }))
                .is_none(),
            "duplicate read should not spawn a second thread"
        );
        let h2 = exec
            .take_prefetched("c2", "bash", &json!({ "command": "cat b.txt" }))
            .expect("read-only bash prefetched");
        assert!(h2.join().unwrap().0.content.contains("hello-b"));
        assert!(
            exec.take_prefetched(
                "c3",
                "write_file",
                &json!({ "path": "c.txt", "content": "x" })
            )
            .is_none(),
            "mutation must never prefetch"
        );
        assert!(
            exec.take_prefetched("c4", "read_file", &json!({ "path": "b.txt" }))
                .is_none(),
            "read after mutation barrier must not prefetch"
        );
        exec.reset();

        // Start-time mutation barrier: if tool 0 starts as `write_file` (even if its JSON
        // never finishes), a later `read_file` must NOT speculate past it.
        exec.on_tool_call_start("m0", "write_file");
        exec.on_tool_call_start("r1", "read_file");
        exec.on_tool_call_ready("r1".into(), "read_file".into(), json!({ "path": "a.txt" }));
        assert!(
            exec.take_prefetched("r1", "read_file", &json!({ "path": "a.txt" }))
                .is_none(),
            "read must not speculate past an earlier mutating ToolCallStart"
        );
        exec.reset();

        // Out-of-order completion past an unverified `bash`: if tool 0 is `bash` still
        // streaming, tool 1 (`read_file`) finishing first must NOT speculate past it.
        exec.on_tool_call_start("b0", "bash");
        exec.on_tool_call_start("r2", "read_file");
        exec.on_tool_call_ready("r2".into(), "read_file".into(), json!({ "path": "a.txt" }));
        assert!(
            exec.take_prefetched("r2", "read_file", &json!({ "path": "a.txt" }))
                .is_none(),
            "read finishing out-of-order must not run before earlier bash is verified read-only"
        );
        exec.reset();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn sessions_hop_target_key_scopes_hops_per_destination_and_topic() {
        assert_eq!(
            sessions_hop_target_key(&json!({ "action": "send", "terminal_id": "term-18" }))
                .as_deref(),
            Some("peer:term-18")
        );
        assert_eq!(
            sessions_hop_target_key(&json!({ "action": "send", "terminal_id": "term-22" }))
                .as_deref(),
            Some("peer:term-22")
        );
        assert_eq!(
            sessions_hop_target_key(&json!({ "action": "board_post", "topic": "F8-api" }))
                .as_deref(),
            Some("board:f8-api")
        );
        assert_eq!(
            sessions_hop_target_key(&json!({
                "action": "board_post",
                "topic": "F8-api",
                "broadcast": false
            })),
            None
        );
        assert_eq!(
            sessions_hop_target_key(&json!({
                "action": "plan_submit_review",
                "reviewer_terminal_id": "term-9"
            }))
            .as_deref(),
            Some("peer:term-9")
        );
        // Reopen hops are scoped per task selector so reopening several
        // distinct workers' tasks in one review pass does not collide.
        for (inp, expected) in [
            (
                json!({ "action": "plan_complete", "outcome": "reopen", "message": "again", "task_id": "t-1" }),
                Some("plan_complete:t-1"),
            ),
            (
                json!({ "action": "plan_complete", "outcome": "reopen", "message": "again", "task_index": 2 }),
                Some("plan_complete:#2"),
            ),
            (
                json!({ "action": "plan_complete", "outcome": "reopen", "message": "again", "task_text": "fix it" }),
                Some("plan_complete:fix it"),
            ),
            (
                json!({ "action": "plan_complete", "outcome": "reopen", "message": "again" }),
                Some("plan_complete"),
            ),
        ] {
            assert_eq!(sessions_hop_target_key(&inp).as_deref(), expected, "{inp}");
        }

        let reopen_inp = json!({
            "action": "plan_complete",
            "outcome": "reopen",
            "message": "fix validation",
            "task_id": "t-1"
        });
        assert!(plan_complete_reopen_notified_owner(
            &reopen_inp,
            "Updated plan task #1 (reopen)\n{\"notifiedOwner\":true}"
        ));
        assert!(!plan_complete_reopen_notified_owner(
            &reopen_inp,
            "Updated plan task #1 (reopen)\n{\"notifiedOwner\":false}"
        ));
        assert!(!plan_complete_reopen_notified_owner(
            &reopen_inp,
            "Updated plan task #1 (reopen)"
        ));
        assert!(!plan_complete_reopen_notified_owner(
            &json!({ "action": "plan_complete", "outcome": "done", "task_id": "t-1" }),
            "Updated plan task #1 (done)\n{\"notifiedOwner\":true}"
        ));
    }
}
