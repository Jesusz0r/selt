//! Core agent turn loop (`v0.1.80:agent-core/main.ts`), steering queue,
//! bounded concurrent wave execution, `[meter]` accounting, and settle gates.

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use selt_shared::permissions::{AgentPermissionMode, ProjectPermissionRules};
use serde_json::{Value, json};

use crate::cache::CacheUsageTracker;
use crate::cache_policy::{CacheRole, cache_identity_for, cache_session_seed};
use crate::engine_compaction::{
    CompactionCtx, StreamTurnCtx, format_turn_meter, history_has_pending_server_tools,
    pre_request_compact, run_builtin_batch, stream_turn_with_overflow_recovery,
};
use crate::engine_subagents::{
    connect_prompt_mcp_servers, drain_child_inbox_turns, execute_message_subagent,
    execute_spawn_subagent, prepare_mcp_tool_call, record_child_outbox_turn,
};
use crate::front_matter::{FrontMatterOpts, build_frozen_system};
use crate::host::{read_context_files, read_protected_paths, visible_assistant_text};
use crate::mcp::client::McpSession;
use crate::mcp::tools::McpClientTool;
use crate::models::{EffortLevel, clamp_effort, fallback_context_window, supported_effort_levels};
use crate::projection::{DEFAULT_OVERLAY_BYTES, RequestOverlays};
use crate::protocol::client::ProviderTransport;
use crate::protocol::wire::StopReason;
use crate::providers::{ProviderId, ProviderProtocol, provider_definition, provider_protocol};
use crate::quiet_wins::{PauseTurnTracker, ToolOutcomeRecord, apply_no_quiet_wins};
use crate::reclaim::PruneCooldown;
use crate::session::{
    MessageRole, ReplayContent, ReplayMessage, SessionBundle, StoredSessionRecord,
};
use crate::sidecar::SidecarWriter;
use crate::stall::{StallMonitor, StallVerdict, ToolTurnCall};
use crate::subagents::{MAX_SUBAGENT_DEPTH, SubagentRegistry, visible_subagent_tools};
use crate::tool_dispatch::{
    ToolDispatchCall, ToolSchema, decode_tool_call_arguments, plan_tool_waves,
    provider_tool_admission_error, validate_builtin_input,
};
use crate::tool_eligibility::{
    SessionToolScope, plan_turn_rejects_tool, read_only_rejects_tool, session_omits_tool,
};
use crate::tools::{
    BashApprovalHook, BuiltinToolDef, ToolContext, ToolExecResult, builtin_tool_definitions,
    execute_builtin_tool,
};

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
}

#[derive(Debug, Clone, PartialEq)]
pub struct RunSummary {
    pub status: String,
    pub critical_class: Option<String>,
    pub final_text: String,
    pub turns: usize,
    pub total_input_tokens: u64,
    pub total_output_tokens: u64,
    pub cache_share: Option<f64>,
}

#[derive(Debug, Clone, Default)]
pub struct SubagentRuntimeConfig {
    pub depth: u32,
    pub events_dir: Option<PathBuf>,
    pub terminal_id: Option<String>,
    pub active_run_id: Option<String>,
    pub admission_timeout_ms: Option<u64>,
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
    config: AgentConfig,
    transport: T,
    system: String,
    allow_paths: BTreeSet<PathBuf>,
    skills: Vec<crate::skills::SkillIndexSkill>,
    builtin_defs: Vec<BuiltinToolDef>,
    mcp_session: McpSession,
    subagent_registry: SubagentRegistry,
    child_inbox_seq: u64,
    history: Vec<ReplayMessage>,
    overlays: RequestOverlays,
    next_seq: u64,
    revision_seq: u64,
    prune_cooldown: PruneCooldown,
    usage_tracker: CacheUsageTracker,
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
            steering: SteeringQueue::default(),
        }
    }

    pub fn system_prompt(&self) -> &str {
        &self.system
    }

    pub fn replay_existing(&mut self) -> Result<Vec<String>, String> {
        let replayed = self.config.session_bundle.replay(None)?;
        self.history = replayed.messages;
        self.next_seq = replayed.last_seq + 1;
        Ok(replayed.recovered_orphan_tool_calls)
    }

    fn alloc_seq(&mut self) -> u64 {
        let s = self.next_seq;
        self.next_seq += 1;
        s
    }

    fn append_user_prompt(
        &mut self,
        text: &str,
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
        let msg = ReplayMessage {
            role: MessageRole::User,
            content: ReplayContent::Text(text.to_string()),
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

    /// Execute one logical user prompt until completion, stall stop, or cancellation.
    pub fn run_prompt(
        &mut self,
        prompt: &str,
        host_context: Option<&str>,
        on_event: &mut dyn FnMut(EngineEvent),
    ) -> Result<RunSummary, String> {
        let run_id = format!("run-{}", self.next_seq);
        self.config.sidecar.emit_agent_start(&run_id);
        let expanded = crate::tools::expand_file_tags(&self.config.cwd, prompt);
        self.append_user_prompt(&expanded, host_context)?;
        connect_prompt_mcp_servers(&self.config, &mut self.mcp_session, &expanded);

        let protocol = provider_protocol(self.config.provider, &self.config.model, None);
        let include_anthropic_web_search = self.config.provider == ProviderId::Anthropic
            && protocol == ProviderProtocol::AnthropicMessages;
        let supported_efforts =
            supported_effort_levels(self.config.provider, &self.config.model, protocol, None);
        let (effort, effort_control) = clamp_effort(self.config.effort, &supported_efforts);
        let usable_window = self
            .config
            .context_window
            .unwrap_or_else(|| fallback_context_window(self.config.provider, &self.config.model));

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
        let mut last_billed: Option<u64> = None;
        let mut followed_revision = false;
        let mut empty_truncated_retries = 0usize;
        let system_tokens = (self.system.len() as u64).div_ceil(3);
        let tool_schema_tokens = (serde_json::to_string(&wire_tools)
            .map(|s| s.len() as u64)
            .unwrap_or(0))
        .div_ceil(3);

        loop {
            if self.config.cancel.load(Ordering::Relaxed) {
                return self.finish_settled("failure", None, String::new(), turns, on_event);
            }
            if !self.steering.is_empty() {
                for steer in self.steering.drain_all() {
                    self.append_user_prompt(&steer, None)?;
                }
                stall = StallMonitor::new();
            }
            let _ = drain_child_inbox_turns(
                &self.config,
                &mut self.child_inbox_seq,
                &mut self.next_seq,
                &mut self.history,
            )?;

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
            followed_revision = pre_request_compact(&mut compact_ctx)?;
            let stream_ctx = StreamTurnCtx {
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
            turns += 1;
            let total_in = response.usage.total_input_tokens();
            last_billed = total_in;
            self.usage_tracker.record_main(
                &self.config.model,
                total_in,
                response.usage.output_tokens,
                response.usage.cache_read_tokens,
            );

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
                            on_event,
                        );
                    }
                    continue;
                }
                let final_text = visible_assistant_text(&response.blocks);
                if matches!(response.stop_reason, StopReason::MaxTokens)
                    && final_text.trim().is_empty()
                    && empty_truncated_retries == 0
                {
                    empty_truncated_retries += 1;
                    self.append_user_prompt(
                        "Your previous response hit max_tokens before producing visible output. Continue directly.",
                        None,
                    )?;
                    continue;
                }
                if !self.steering.is_empty() {
                    for steer in self.steering.drain_all() {
                        self.append_user_prompt(&steer, None)?;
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
                let settled = apply_no_quiet_wins("success", Some(&outcomes));
                return self.finish_settled(
                    &settled.status,
                    settled.critical_class.as_deref(),
                    final_text,
                    turns,
                    on_event,
                );
            }

            pause_tracker.record_client_tool_turn();
            let truncated_turn = matches!(response.stop_reason, StopReason::MaxTokens);
            if !truncated_turn
                && let Some(adm_err) = provider_tool_admission_error(&response.blocks)
            {
                return self.finish_settled("failure", None, adm_err.to_string(), turns, on_event);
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

                // First handle duplicates or upfront validation/plan refusals in this wave.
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

                    if let Some(mcp_tool) = self.mcp_session.tools.iter().find(|t| t.name == *name)
                    {
                        match prepare_mcp_tool_call(
                            &self.config,
                            mcp_tool,
                            subagent_claims_ctx.as_ref(),
                            raw_input,
                        ) {
                            Ok(input_obj) => {
                                runnable_mcp.push((entry.index, name.clone(), input_obj))
                            }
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
                    exec_results[idx] = Some(res);
                }

                if !self.steering.is_empty() && wave_idx + 1 < waves.len() {
                    steered_now = self.steering.drain_all();
                    break;
                }
            }

            // Fill any unstarted tool slots skipped due to steering with explicit error results.
            for slot in &mut exec_results {
                if slot.is_none() {
                    *slot = Some(ToolExecResult::refused(
                        "error: skipped unstarted tool due to user steering message",
                    ));
                }
            }

            let meter = format_turn_meter(
                turns,
                response.usage.total_input_tokens().unwrap_or(0),
                response.usage.output_tokens,
                usable_window,
                self.usage_tracker.last_share(),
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
                let block = json!({
                    "type": "tool_result",
                    "tool_use_id": id,
                    "is_error": res.is_error,
                    "content": res.content,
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
                let raw_out = turn_calls[idx].result["content"].as_str().unwrap_or("");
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

            for steer in steered_now {
                self.append_user_prompt(&steer, None)?;
                stall = StallMonitor::new();
            }

            if let StallVerdict::Stop(reason) = stall_verdict {
                return self.finish_settled("failure", None, reason, turns, on_event);
            }
        }
    }

    fn finish_settled(
        &self,
        status: &str,
        critical_class: Option<&str>,
        final_text: String,
        turns: usize,
        _on_event: &mut dyn FnMut(EngineEvent),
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
            cache_share: self.usage_tracker.session_share(),
        })
    }
}

impl<T: ProviderTransport> Drop for AgentEngine<T> {
    fn drop(&mut self) {
        self.mcp_session.shutdown();
    }
}
