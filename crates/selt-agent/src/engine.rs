//! Core agent turn loop (`v0.1.80:agent-core/main.ts`), steering queue,
//! bounded concurrent wave execution, `[meter]` accounting, and settle gates.

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;

use selt_shared::permissions::{AgentPermissionMode, ProjectPermissionRules};
use serde_json::{Value, json};

use crate::cache::{CacheFlipTally, CacheUsageTracker, attribute_cache_miss};
use crate::cache_policy::{CacheRole, cache_identity_for, cache_session_seed};
use crate::catalog::CatalogRouteHints;
use crate::engine_compaction::{
    CompactionCtx, IncompleteRetryKind, StreamTurnCtx, format_turn_meter_full,
    history_has_pending_server_tools, pre_request_compact_with_summarizer,
    stream_turn_with_overflow_recovery,
};
use crate::engine_runtime::{compute_main_turn_cost, summarize_evicted_with_transport};
use crate::engine_subagents::{
    connect_prompt_mcp_servers, drain_child_inbox_turns, record_child_outbox_turn,
    wait_and_fan_in_subagents,
};
use crate::front_matter::{FrontMatterOpts, build_frozen_system};
use crate::host::visible_assistant_text;
use crate::mcp::client::McpSession;
use crate::mcp::tools::McpClientTool;
use crate::models::{EffortLevel, clamp_effort, fallback_context_window, supported_effort_levels};
use crate::projection::RequestOverlays;
use crate::protocol::client::ProviderTransport;
use crate::protocol::wire::StopReason;
use crate::providers::{ProviderId, ProviderProtocol, provider_definition};
use crate::quiet_wins::{PauseTurnTracker, ToolOutcomeRecord, apply_no_quiet_wins};
use crate::rates::RateCatalog;
use crate::reclaim::PruneCooldown;
use crate::session::{
    MessageRole, ReplayContent, ReplayMessage, SessionBundle, StoredSessionRecord,
};
use crate::sidecar::SidecarWriter;
use crate::stall::{StallMonitor, StallVerdict, ToolTurnCall};
use crate::subagents::{MAX_SUBAGENT_DEPTH, SubagentRegistry, visible_subagent_tools};
use crate::tool_dispatch::{
    ToolDispatchCall, ToolSchema, plan_tool_waves, provider_tool_admission_error,
};
use crate::tool_eligibility::{SessionToolScope, session_omits_tool};
use crate::tools::{BashApprovalHook, BuiltinToolDef, ToolExecResult, builtin_tool_definitions};
use crate::trace::{DEFAULT_TRACE_RETENTION_CAP, TraceToolOutcome, TraceWriter};

pub use crate::engine_subagents::{MAX_STEERING_QUEUE, SteeringQueue};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EngineEvent {
    ThinkingDelta(String),
    TextDelta(String),
    ToolStart {
        call_id: String,
        name: String,
        path: Option<String>,
    },
    ToolEnd {
        call_id: String,
        name: String,
        ok: bool,
        entry_id: u64,
        output: String,
    },
    Meter(String),
    StallRecovery(String),
    SubagentCount(usize),
}

#[derive(Debug, Clone, PartialEq)]
pub struct RunSummary {
    pub status: String,
    pub critical_class: Option<String>,
    pub final_text: String,
    pub turns: usize,
    pub total_input_tokens: u64,
    pub total_output_tokens: u64,
    pub last_turn_context_tokens: Option<u64>,
    pub cache_share: Option<f64>,
    pub last_call_cost_usd: Option<f64>,
    pub elapsed_ms: u64,
    pub recent10_share: Option<f64>,
    pub unexpected_flips: u64,
}

#[derive(Debug, Clone, Default)]
pub struct SubagentRuntimeConfig {
    pub depth: u32,
    pub events_dir: Option<PathBuf>,
    pub terminal_id: Option<String>,
    pub active_run_id: Option<String>,
    pub admission_timeout_ms: Option<u64>,
    pub fan_in_timeout_ms: Option<u64>,
}

pub struct AgentConfig {
    pub provider: ProviderId,
    pub model: String,
    pub cwd: PathBuf,
    pub user_agents_path: Option<PathBuf>,
    pub user_skill_dir: Option<PathBuf>,
    pub session_id: String,
    pub session_bundle: SessionBundle,
    pub sidecar: SidecarWriter,
    pub effort: EffortLevel,
    pub max_tokens: u64,
    pub context_window: Option<u64>,
    pub catalog_hints: CatalogRouteHints,
    pub permission_mode: AgentPermissionMode,
    pub permission_rules: ProjectPermissionRules,
    pub plan_mode: bool,
    pub read_only: bool,
    pub worldline_candidate: bool,
    pub mcp_config_path: Option<PathBuf>,
    pub mcp_auth_path: Option<PathBuf>,
    pub allow_loopback_mcp: bool,
    pub subagent: SubagentRuntimeConfig,
    pub approve_bash: Option<BashApprovalHook>,
    pub cancel: Arc<AtomicBool>,
}

pub struct AgentEngine<T: ProviderTransport> {
    pub(crate) config: AgentConfig,
    pub(crate) transport: T,
    system: String,
    pub(crate) allow_paths: BTreeSet<PathBuf>,
    pub(crate) skills: Vec<crate::skills::SkillIndexSkill>,
    builtin_defs: Vec<BuiltinToolDef>,
    pub(crate) mcp_session: McpSession,
    pub(crate) subagent_registry: SubagentRegistry,
    child_inbox_seq: u64,
    pub(crate) history: Vec<ReplayMessage>,
    pub(crate) overlays: RequestOverlays,
    pub(crate) next_seq: u64,
    pub(crate) revision_seq: u64,
    pub(crate) prune_cooldown: PruneCooldown,
    pub(crate) usage_tracker: CacheUsageTracker,
    pub(crate) flip_tally: CacheFlipTally,
    pub(crate) rate_catalog: Option<Arc<RateCatalog>>,
    pub(crate) trace_writer: TraceWriter,
    pub(crate) trace_turn_seq: u64,
    pub(crate) last_turn_cost_usd: Option<f64>,
    pub(crate) last_billed_input: Option<u64>,
    pub steering: SteeringQueue,
}

impl<T: ProviderTransport> AgentEngine<T> {
    pub fn new(config: AgentConfig, transport: T) -> Self {
        let frozen = build_frozen_system(&FrontMatterOpts {
            cwd: config.cwd.clone(),
            user_agents_path: config.user_agents_path.clone(),
            user_skill_dir: config.user_skill_dir.clone(),
            date_override: None,
            include_probes: true,
        });
        let scope = SessionToolScope {
            worldline_candidate: config.worldline_candidate,
            subagent_tools_visible: config.subagent.depth < MAX_SUBAGENT_DEPTH && !config.read_only,
        };
        let builtin_defs: Vec<BuiltinToolDef> = builtin_tool_definitions()
            .into_iter()
            .filter(|def| !session_omits_tool(def.name, scope))
            .collect();
        let trace_dir = config.session_bundle.bundle_dir().join("traces");
        let trace_turn_seq = TraceWriter::last_recorded_turn(&trace_dir);

        Self {
            config,
            transport,
            system: frozen.system,
            allow_paths: frozen.allow_paths,
            skills: frozen.skills,
            builtin_defs,
            mcp_session: McpSession::new(),
            subagent_registry: SubagentRegistry::new(),
            child_inbox_seq: 0,
            history: Vec::new(),
            overlays: RequestOverlays::default(),
            next_seq: 1,
            revision_seq: 1,
            prune_cooldown: PruneCooldown::default(),
            usage_tracker: CacheUsageTracker::default(),
            flip_tally: CacheFlipTally::default(),
            rate_catalog: None,
            trace_writer: TraceWriter::new(trace_dir, DEFAULT_TRACE_RETENTION_CAP),
            trace_turn_seq,
            last_turn_cost_usd: None,
            last_billed_input: None,
            steering: SteeringQueue::default(),
        }
    }

    pub fn system_prompt(&self) -> &str {
        &self.system
    }

    pub fn replay_existing(&mut self) -> Result<Vec<String>, String> {
        let replayed = self.config.session_bundle.replay(None)?;
        if !replayed.recovered_orphan_tool_calls.is_empty()
            && let Some(synthetic) = replayed.messages.last()
            && synthetic.role == MessageRole::User
            && synthetic.sseq == replayed.last_seq
        {
            self.config
                .session_bundle
                .append_record(&StoredSessionRecord::Message {
                    storage_seq: replayed.last_seq,
                    message: synthetic.clone(),
                })?;
        }
        self.history = replayed.messages;
        self.next_seq = replayed.last_seq + 1;
        let trace_dir = self.config.session_bundle.bundle_dir().join("traces");
        self.trace_turn_seq = self
            .trace_turn_seq
            .max(TraceWriter::last_recorded_turn(&trace_dir));
        Ok(replayed.recovered_orphan_tool_calls)
    }

    /// Re-replays the on-disk bundle if external writers (e.g. TUI `/effort`, `/model`, `!<cmd>`)
    /// appended records since the last turn, keeping `storageSeq` monotonic and `history` in sync.
    pub fn sync_bundle_if_newer(&mut self) -> Result<(), String> {
        let disk_seq = self.config.session_bundle.last_storage_seq()?;
        if disk_seq >= self.next_seq {
            let _ = self.replay_existing()?;
        }
        Ok(())
    }

    pub(crate) fn alloc_seq(&mut self) -> u64 {
        let s = self.next_seq;
        self.next_seq += 1;
        s
    }

    fn append_user_prompt(
        &mut self,
        text: &str,
        host_context: Option<&str>,
    ) -> Result<u64, String> {
        self.append_user_prompt_blocks(text, &[], host_context)
    }

    fn append_steering_prompt(
        &mut self,
        steer: &str,
        steer_num: usize,
        original_task: &str,
    ) -> Result<u64, String> {
        let expanded = crate::tools::expand_file_tags(&self.config.cwd, steer);
        connect_prompt_mcp_servers(&self.config, &mut self.mcp_session, &expanded);
        let overlay = format_steering_overlay(steer_num, original_task);
        self.append_user_prompt(&expanded, Some(&overlay))
    }

    /// Execute one logical user prompt until completion, stall stop, or cancellation.
    pub fn run_prompt(
        &mut self,
        prompt: &str,
        host_context: Option<&str>,
        on_event: &mut dyn FnMut(EngineEvent),
    ) -> Result<RunSummary, String> {
        self.run_prompt_with_images(prompt, &[], host_context, on_event)
    }

    /// Disconnect and reconnect configured MCP servers so `/mcp reconnect` and `/mcp auth`
    /// take effect immediately on the live engine session.
    pub fn reconnect_mcp_servers(&mut self) {
        self.mcp_session.shutdown();
        self.mcp_session = McpSession::new();
        let mut configs = self
            .config
            .mcp_config_path
            .as_deref()
            .map(|p| crate::mcp::config::load_mcp_configs(p, self.config.allow_loopback_mcp))
            .unwrap_or_default();
        let mut seen: BTreeSet<String> = configs.iter().map(|c| c.name.clone()).collect();
        for c in crate::mcp::config::load_mcp_configs(
            &self.config.cwd.join(".mcp.json"),
            self.config.allow_loopback_mcp,
        ) {
            if seen.insert(c.name.clone()) {
                configs.push(c);
            }
        }
        if !configs.is_empty() {
            self.mcp_session.connect_with_auth(
                &configs,
                &self.config.cwd,
                self.config.allow_loopback_mcp,
                self.config.mcp_auth_path.as_deref(),
            );
        }
    }

    /// Execute one logical user prompt with optional multimodal image blocks.
    pub fn run_prompt_with_images(
        &mut self,
        prompt: &str,
        images: &[Value],
        host_context: Option<&str>,
        on_event: &mut dyn FnMut(EngineEvent),
    ) -> Result<RunSummary, String> {
        let run_started = Instant::now();
        let run_id = format!("run-{}", self.next_seq);
        self.config.sidecar.emit_agent_start(&run_id);
        let expanded = crate::tools::expand_file_tags(&self.config.cwd, prompt);
        self.append_user_prompt_blocks(&expanded, images, host_context)?;
        connect_prompt_mcp_servers(&self.config, &mut self.mcp_session, &expanded);

        let cfg = &self.config;
        let protocol = cfg.catalog_hints.resolve_protocol(cfg.provider, &cfg.model);
        let include_anthropic_web_search = cfg.provider == ProviderId::Anthropic
            && protocol == ProviderProtocol::AnthropicMessages;
        let supported_efforts = supported_effort_levels(
            cfg.provider,
            &cfg.model,
            protocol,
            cfg.catalog_hints.effort_slice(),
        );
        let (effort, effort_control) = clamp_effort(cfg.effort, &supported_efforts);
        let usable_window = cfg
            .context_window
            .unwrap_or_else(|| fallback_context_window(cfg.provider, &cfg.model));

        let mut wire_tools: Vec<Value> = self
            .builtin_defs
            .iter()
            .map(|d| d.wire_definition.clone())
            .collect();
        wire_tools.extend(
            self.mcp_session
                .tools
                .iter()
                .map(McpClientTool::wire_definition),
        );
        wire_tools.extend(visible_subagent_tools(
            self.config.subagent.depth,
            self.config.read_only,
            self.config.worldline_candidate,
        ));
        let schema_by_name: BTreeMap<String, ToolSchema> = self
            .builtin_defs
            .iter()
            .map(|d| (d.name.to_string(), d.schema.clone()))
            .collect();

        let cache_seed = cache_session_seed(Some(&self.config.session_id));
        let route_url = self
            .transport
            .base_url()
            .unwrap_or_else(|| provider_definition(self.config.provider).base_url)
            .to_string();
        let cache_identity = cache_identity_for(
            &cache_seed,
            CacheRole::Main,
            self.config.provider,
            protocol,
            &route_url,
        );
        let mut stall = StallMonitor::new();
        let mut pause_tracker = PauseTurnTracker::new();
        let mut outcomes: Vec<ToolOutcomeRecord> = Vec::new();
        let mut turns = 0usize;
        let mut steer_count = 0usize;
        let mut last_billed: Option<u64> = self.last_billed_input;
        let mut followed_revision = false;
        let mut consecutive_incomplete_retries: u8 = 0;
        let mut total_incomplete_retries: u8 = 0;
        let mut retry_recovery_at: Option<(u64, IncompleteRetryKind)> = None;
        let system_tokens = (self.system.len() as u64).div_ceil(3);
        let tool_schema_tokens = (serde_json::to_string(&wire_tools)
            .map(|s| s.len() as u64)
            .unwrap_or(0))
        .div_ceil(3);

        loop {
            if self.config.cancel.load(Ordering::Relaxed) {
                return self.finish_settled("failure", None, String::new(), turns, run_started);
            }
            let turn_started = Instant::now();
            if !self.steering.is_empty() {
                for steer in self.steering.drain_all() {
                    steer_count += 1;
                    self.append_steering_prompt(&steer, steer_count, prompt)?;
                }
                stall = StallMonitor::new();
            }
            let _ = drain_child_inbox_turns(
                &self.config,
                &mut self.child_inbox_seq,
                &mut self.next_seq,
                &mut self.history,
            )?;

            let mut summary_usage: Option<(u64, u64)> = None;
            let provider = self.config.provider;
            let hints = self.config.catalog_hints.clone();
            let sid = self.config.session_id.clone();
            let cancel_ref = &self.config.cancel;
            let transport_ref = &self.transport;
            let mut compact_ctx = CompactionCtx {
                bundle: &self.config.session_bundle,
                history: &mut self.history,
                overlays: &mut self.overlays,
                next_seq: &mut self.next_seq,
                revision_seq: &mut self.revision_seq,
                cooldown: &mut self.prune_cooldown,
                system_tokens,
                tool_schema_tokens,
                usable_window,
                turn: turns,
                last_billed,
                cache_share: self.usage_tracker.last_share(),
                followed_revision,
            };
            let mut summarizer = |evicted: &[ReplayMessage]| {
                let (text, s_in, s_out) = summarize_evicted_with_transport(
                    transport_ref,
                    provider,
                    &hints,
                    &sid,
                    cancel_ref,
                    evicted,
                )?;
                summary_usage = Some((s_in, s_out));
                Some(text)
            };
            followed_revision =
                pre_request_compact_with_summarizer(&mut compact_ctx, Some(&mut summarizer))?;
            let retry_recovery = retry_recovery_at.take().and_then(|(seq, kind)| {
                compact_ctx
                    .history
                    .last()
                    .is_some_and(|msg| msg.sseq == seq)
                    .then_some(kind)
            });
            let stream_ctx = StreamTurnCtx {
                retry_recovery,
                transport: &self.transport,
                provider: self.config.provider,
                protocol,
                route_url: &route_url,
                model: &self.config.model,
                system: &self.system,
                tools: &wire_tools,
                max_tokens: self.config.max_tokens,
                effort,
                effort_control,
                session_id: &self.config.session_id,
                include_anthropic_web_search,
                read_only: self.config.read_only,
                cache_identity: cache_identity.as_ref(),
                cancel: &self.config.cancel,
            };
            let response = stream_turn_with_overflow_recovery(
                &stream_ctx,
                &mut compact_ctx,
                &mut followed_revision,
                on_event,
            )?;
            let turn_elapsed_ms = turn_started.elapsed().as_millis() as u64;
            if let Some((s_in, s_out)) = summary_usage {
                self.usage_tracker.record_summary(s_in, s_out);
            }
            turns += 1;
            let total_in = response.usage.total_input_tokens();
            if let (Some(curr_in), Some(cr)) = (total_in, response.usage.cache_read_tokens) {
                let miss = attribute_cache_miss(last_billed, curr_in, cr, followed_revision, false);
                self.flip_tally.record(miss.as_ref());
            }
            last_billed = total_in;
            self.last_billed_input = total_in;
            self.usage_tracker.record_main(
                &self.config.model,
                total_in,
                response.usage.output_tokens,
                response.usage.cache_read_tokens,
            );
            let turn_cost = compute_main_turn_cost(
                self.rate_catalog.as_deref(),
                self.config.provider,
                protocol,
                &self.config.model,
                &response.usage,
            );
            self.last_turn_cost_usd = turn_cost.usd;
            let status_usage = self.usage_tracker.format_status_usage(
                total_in.unwrap_or(0),
                usable_window,
                turn_cost.usd,
                &self.flip_tally,
            );
            let full_model = format!("{}/{}", self.config.provider.as_str(), self.config.model);
            self.config.sidecar.emit_agent_settings(
                Some(&full_model),
                Some(self.config.effort.as_str()),
                Some(&status_usage),
                Some(self.config.permission_mode.as_str()),
            );

            // Bounded recovery for text-only empty/intent-only attempts.
            // Resets consecutive budget after any productive turn; capped globally per run.
            if !history_has_pending_server_tools(&self.history)
                && let Some((reason, text)) = crate::engine_completion::incomplete_attempt(
                    &response,
                    prompt,
                    self.config.plan_mode,
                )
            {
                const MAX_EMPTY_RETRIES: u8 = 2;
                const MAX_INTENT_RETRIES: u8 = 1;
                const MAX_RUN_INCOMPLETE_RETRIES: u8 = 4;
                let limit = if reason == "empty-response" {
                    MAX_EMPTY_RETRIES
                } else {
                    MAX_INTENT_RETRIES
                };
                let superseded =
                    !self.steering.is_empty() || self.config.cancel.load(Ordering::Relaxed);
                let exhausted = !superseded
                    && (consecutive_incomplete_retries >= limit
                        || total_incomplete_retries >= MAX_RUN_INCOMPLETE_RETRIES);
                self.record_turn_trace(
                    exhausted,
                    if exhausted { "failure" } else { "attempt" },
                    Some(format!("{:?}", response.stop_reason)),
                    prompt,
                    &text,
                    &response.usage,
                    Some(turn_cost),
                    Vec::new(),
                );
                if superseded {
                    continue;
                }
                if exhausted {
                    return self.finish_settled(
                        "failure",
                        Some(reason),
                        "Incomplete response after retry.".into(),
                        turns,
                        run_started,
                    );
                }
                consecutive_incomplete_retries += 1;
                total_incomplete_retries += 1;
                let kind = if reason == "intent-only" {
                    IncompleteRetryKind::IntentOnly
                } else {
                    IncompleteRetryKind::EmptyResponse
                };
                retry_recovery_at = self.history.last().map(|msg| (msg.sseq, kind));
                on_event(EngineEvent::StallRecovery(format!(
                    "Empty/incomplete turn ({reason}); retrying ({consecutive_incomplete_retries}/{limit})…"
                )));
                continue;
            }
            consecutive_incomplete_retries = 0;

            let asst_sseq = self.alloc_seq();
            let asst_msg = ReplayMessage {
                role: MessageRole::Assistant,
                content: ReplayContent::Blocks(response.blocks.clone()),
                sseq: asst_sseq,
                tokens: Some(response.usage.output_tokens),
            };
            self.config
                .session_bundle
                .append_record(&StoredSessionRecord::Message {
                    storage_seq: asst_sseq,
                    message: asst_msg.clone(),
                })?;
            self.history.push(asst_msg);

            let tool_uses: Vec<(String, String, Value)> = response
                .blocks
                .iter()
                .filter_map(|b| {
                    let obj = b.as_object()?;
                    if obj.get("type").and_then(Value::as_str) != Some("tool_use") {
                        return None;
                    }
                    let id = obj.get("id").and_then(Value::as_str)?.to_string();
                    let name = obj.get("name").and_then(Value::as_str)?.to_string();
                    let input = obj.get("input").cloned().unwrap_or(json!({}));
                    Some((id, name, input))
                })
                .collect();

            if tool_uses.is_empty() {
                if matches!(response.stop_reason, StopReason::PauseTurn)
                    || history_has_pending_server_tools(&self.history)
                {
                    if !pause_tracker.record_pause_turn() {
                        return self.finish_settled(
                            "failure",
                            None,
                            "Exceeded pause_turn continuation limit.".to_string(),
                            turns,
                            run_started,
                        );
                    }
                    continue;
                }
                let final_text = visible_assistant_text(&response.blocks);
                if !self.steering.is_empty() {
                    for steer in self.steering.drain_all() {
                        steer_count += 1;
                        self.append_steering_prompt(&steer, steer_count, prompt)?;
                    }
                    stall = StallMonitor::new();
                    continue;
                }
                record_child_outbox_turn(&self.config, &final_text);
                if drain_child_inbox_turns(
                    &self.config,
                    &mut self.child_inbox_seq,
                    &mut self.next_seq,
                    &mut self.history,
                )? {
                    continue;
                }
                if wait_and_fan_in_subagents(
                    &self.config,
                    &mut self.subagent_registry,
                    &mut self.next_seq,
                    &mut self.history,
                )? {
                    on_event(EngineEvent::SubagentCount(
                        self.subagent_registry.active_runs().len(),
                    ));
                    continue;
                }
                let settled = apply_no_quiet_wins("success", Some(&outcomes));
                let final_meter = format_turn_meter_full(
                    turns,
                    response.usage.total_input_tokens().unwrap_or(0),
                    response.usage.output_tokens,
                    usable_window,
                    self.usage_tracker.last_share(),
                    turn_cost.usd,
                    Some(turn_elapsed_ms),
                    self.usage_tracker.recent10_share(),
                    self.flip_tally.unexpected_flips,
                );
                on_event(EngineEvent::Meter(final_meter));
                self.record_turn_trace(
                    true,
                    &settled.status,
                    Some(format!("{:?}", response.stop_reason)),
                    prompt,
                    &final_text,
                    &response.usage,
                    Some(turn_cost),
                    Vec::new(),
                );
                if self.config.plan_mode && !final_text.trim().is_empty() {
                    self.config.sidecar.emit_plan(&final_text);
                }
                return self.finish_settled(
                    &settled.status,
                    settled.critical_class.as_deref(),
                    final_text,
                    turns,
                    run_started,
                );
            }

            pause_tracker.record_client_tool_turn();
            let truncated_turn = matches!(response.stop_reason, StopReason::MaxTokens);
            if !truncated_turn
                && let Some(adm_err) = provider_tool_admission_error(&response.blocks)
            {
                return self.finish_settled(
                    "failure",
                    None,
                    adm_err.to_string(),
                    turns,
                    run_started,
                );
            }

            let dispatch_calls: Vec<ToolDispatchCall> = tool_uses
                .iter()
                .map(|(id, name, input)| ToolDispatchCall {
                    id: id.clone(),
                    name: name.clone(),
                    input: input.clone(),
                })
                .collect();
            let waves = if truncated_turn {
                Vec::new()
            } else {
                plan_tool_waves(&dispatch_calls)?
            };
            let (mut exec_results, steered_now) = self.execute_tool_waves(
                &tool_uses,
                &waves,
                truncated_turn,
                &schema_by_name,
                on_event,
            );

            let meter = format_turn_meter_full(
                turns,
                response.usage.total_input_tokens().unwrap_or(0),
                response.usage.output_tokens,
                usable_window,
                self.usage_tracker.last_share(),
                turn_cost.usd,
                Some(turn_elapsed_ms),
                self.usage_tracker.recent10_share(),
                self.flip_tally.unexpected_flips,
            );
            on_event(EngineEvent::Meter(meter.clone()));

            let mut result_blocks = Vec::with_capacity(tool_uses.len() + 1);
            let mut turn_calls = Vec::with_capacity(tool_uses.len());
            let mut touched_paths: Vec<Option<String>> = Vec::with_capacity(tool_uses.len());
            for (idx, (id, name, input)) in tool_uses.iter().enumerate() {
                let res = exec_results[idx]
                    .take()
                    .unwrap_or_else(|| ToolExecResult::err("missing result"));
                touched_paths.push(res.touched_path.clone());
                if res.executed {
                    outcomes.push(ToolOutcomeRecord {
                        tool_name: name.clone(),
                        is_error: res.is_error,
                        exit_code: res.exit_code,
                    });
                }
                let content_val = if res.images.is_empty() {
                    Value::String(res.content)
                } else {
                    let mut arr = Vec::with_capacity(1 + res.images.len());
                    arr.push(json!({ "type": "text", "text": res.content }));
                    arr.extend(res.images);
                    Value::Array(arr)
                };
                let block = json!({
                    "type": "tool_result",
                    "tool_use_id": id,
                    "is_error": res.is_error,
                    "content": content_val,
                });
                result_blocks.push(block.clone());
                turn_calls.push(ToolTurnCall {
                    name: name.clone(),
                    input: input.clone(),
                    result: block,
                    is_error: res.is_error,
                });
            }
            result_blocks.push(json!({ "type": "text", "text": meter }));

            let stall_verdict = stall.record_turn(&turn_calls);
            if let StallVerdict::InjectGuidance(ref guidance) = stall_verdict {
                on_event(EngineEvent::StallRecovery(guidance.clone()));
                result_blocks.push(json!({ "type": "text", "text": guidance }));
            }

            // Persist tool_result message to SessionBundle FIRST, THEN emit tool_end(entry_id).
            let tool_sseq = self.alloc_seq();
            let tool_msg = ReplayMessage {
                role: MessageRole::User,
                content: ReplayContent::Blocks(result_blocks),
                sseq: tool_sseq,
                tokens: None,
            };
            self.config
                .session_bundle
                .append_record(&StoredSessionRecord::Message {
                    storage_seq: tool_sseq,
                    message: tool_msg.clone(),
                })?;
            self.history.push(tool_msg);

            for (idx, (call_id, name, input)) in tool_uses.iter().enumerate() {
                let ok = !turn_calls[idx].is_error;
                let path_hint = touched_paths[idx]
                    .as_deref()
                    .or_else(|| input.get("path").and_then(Value::as_str));
                let raw_out = tool_result_text_preview(&turn_calls[idx].result["content"]);
                let output: String = raw_out.chars().take(2_048).collect();
                self.config
                    .sidecar
                    .emit_tool_end(name, ok, path_hint, Some(tool_sseq));
                on_event(EngineEvent::ToolEnd {
                    call_id: call_id.clone(),
                    name: name.clone(),
                    ok,
                    entry_id: tool_sseq,
                    output,
                });
            }

            let trace_tools: Vec<TraceToolOutcome> = turn_calls
                .iter()
                .map(|c| TraceToolOutcome {
                    name: c.name.clone(),
                    ok: !c.is_error,
                    exit_code: None,
                    output_preview: tool_result_text_preview(
                        c.result.get("content").unwrap_or(&Value::Null),
                    )
                    .chars()
                    .take(512)
                    .collect(),
                })
                .collect();
            self.record_turn_trace(
                false,
                "attempt",
                Some(format!("{:?}", response.stop_reason)),
                prompt,
                &visible_assistant_text(&response.blocks),
                &response.usage,
                Some(turn_cost),
                trace_tools,
            );

            for steer in steered_now {
                steer_count += 1;
                self.append_steering_prompt(&steer, steer_count, prompt)?;
                stall = StallMonitor::new();
            }

            if let StallVerdict::Stop(reason) = stall_verdict {
                return self.finish_settled("failure", None, reason, turns, run_started);
            }
        }
    }

    fn finish_settled(
        &self,
        status: &str,
        critical_class: Option<&str>,
        final_text: String,
        turns: usize,
        run_started: Instant,
    ) -> Result<RunSummary, String> {
        self.config
            .sidecar
            .emit_agent_settled(status, critical_class);
        Ok(RunSummary {
            status: status.to_string(),
            critical_class: critical_class.map(ToString::to_string),
            final_text,
            turns,
            total_input_tokens: self.usage_tracker.main_input_total,
            total_output_tokens: self.usage_tracker.main_output_total,
            last_turn_context_tokens: self.last_billed_input,
            cache_share: self.usage_tracker.session_share(),
            last_call_cost_usd: self.last_turn_cost_usd,
            elapsed_ms: run_started.elapsed().as_millis() as u64,
            recent10_share: self.usage_tracker.recent10_share(),
            unexpected_flips: self.flip_tally.unexpected_flips,
        })
    }
}

impl<T: ProviderTransport> Drop for AgentEngine<T> {
    fn drop(&mut self) {
        self.mcp_session.shutdown();
    }
}

fn format_steering_overlay(steer_num: usize, original_task: &str) -> String {
    let collapsed: String = original_task
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    let preview: String = if collapsed.chars().count() > 240 {
        let head: String = collapsed.chars().take(240).collect();
        format!("{head}…")
    } else {
        collapsed
    };
    if preview.is_empty() {
        format!(
            "Mid-task user steering #{steer_num} arrived while your current task is still in progress. \
             Address this steering message right away, then resume and finish the original task completely \
             before ending your turn — unless the user explicitly asks you to stop, cancel, or abandon the original task."
        )
    } else {
        format!(
            "Mid-task user steering #{steer_num} arrived while your current task is still in progress.\n\
             Original task: {preview}\n\
             Address this steering message right away, then resume and finish the original task completely \
             before ending your turn — unless the user explicitly asks you to stop, cancel, or abandon the original task."
        )
    }
}

fn tool_result_text_preview(content: &Value) -> &str {
    if let Some(s) = content.as_str() {
        return s;
    }
    if let Some(arr) = content.as_array() {
        for item in arr {
            if item.get("type").and_then(Value::as_str) == Some("text")
                && let Some(t) = item.get("text").and_then(Value::as_str)
            {
                return t;
            }
        }
    }
    ""
}
