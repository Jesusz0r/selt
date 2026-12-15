//! Core agent turn loop (`v0.1.80:agent-core/main.ts`), steering queue,
//! bounded concurrent wave execution, `[meter]` accounting, and settle gates.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use selt_shared::permissions::{AgentPermissionMode, ProjectPermissionRules};
use serde_json::{Value, json};

use crate::cache::CacheUsageTracker;
use crate::compaction::PROTECT_TURNS;
use crate::front_matter::{FrontMatterOpts, build_frozen_system};
use crate::mcp::client::McpSession;
use crate::mcp::command::mcp_servers_named_in;
use crate::mcp::config::load_mcp_configs;
use crate::mcp::tools::{McpClientTool, mcp_tool_needs_approval, mcp_tool_target};
use crate::models::{EffortLevel, clamp_effort, fallback_context_window, supported_effort_levels};
use crate::projection::{
    AnchoredOverlay, DEFAULT_OVERLAY_BYTES, build_request_overlay, project_request_messages,
};
use crate::protocol::client::ProviderTransport;
use crate::protocol::wire::{StopReason, StreamDelta, TurnRequestParams};
use crate::providers::{ProviderId, ProviderProtocol, provider_protocol};
use crate::quiet_wins::{PauseTurnTracker, ToolOutcomeRecord, apply_no_quiet_wins};
use crate::reclaim::{ReclaimPlanOptions, build_reclaim_receipt, plan_reclamation};
use crate::session::{
    MessageRole, ReplayContent, ReplayMessage, SessionBundle, SessionRevisionKind,
    StoredSessionRecord,
};
use crate::sidecar::SidecarWriter;
use crate::stall::{StallMonitor, StallVerdict, ToolTurnCall};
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

pub const MAX_STEERING_QUEUE: usize = 16;

/// FIFO steering queue capped at 16 queued prompts (`v0.1.80` contract).
#[derive(Debug, Default, Clone)]
pub struct SteeringQueue {
    items: VecDeque<String>,
}

impl SteeringQueue {
    pub fn push(&mut self, msg: String) -> Result<(), String> {
        if self.items.len() >= MAX_STEERING_QUEUE {
            return Err("steering queue is full (max 16)".to_string());
        }
        self.items.push_back(msg);
        Ok(())
    }

    pub fn drain_all(&mut self) -> Vec<String> {
        self.items.drain(..).collect()
    }

    pub fn is_empty(&self) -> bool {
        self.items.is_empty()
    }

    pub fn len(&self) -> usize {
        self.items.len()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EngineEvent {
    ThinkingDelta(String),
    TextDelta(String),
    ToolStart {
        name: String,
        path: Option<String>,
    },
    ToolEnd {
        name: String,
        ok: bool,
        entry_id: u64,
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
    history: Vec<ReplayMessage>,
    overlays: Vec<AnchoredOverlay>,
    next_seq: u64,
    revision_seq: u64,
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
            subagent_tools_visible: !config.read_only,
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
            history: Vec::new(),
            overlays: Vec::new(),
            next_seq: 1,
            revision_seq: 1,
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
        if let Some(ctx_text) = host_context
            && let Some(ov) = build_request_overlay(ctx_text, DEFAULT_OVERLAY_BYTES)
        {
            self.overlays.push(AnchoredOverlay {
                before_sseq: sseq,
                overlay: ov,
            });
        }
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
        self.connect_prompt_mcp_servers(&expanded);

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
        let schema_by_name: BTreeMap<String, ToolSchema> = self
            .builtin_defs
            .iter()
            .map(|d| (d.name.to_string(), d.schema.clone()))
            .collect();

        let mut stall = StallMonitor::new();
        let mut pause_tracker = PauseTurnTracker::new();
        let mut outcomes: Vec<ToolOutcomeRecord> = Vec::new();
        let mut turns = 0usize;
        let mut last_billed: Option<u64> = None;

        loop {
            if self.config.cancel.load(Ordering::Relaxed) {
                return self.finish_settled("failure", None, String::new(), turns, on_event);
            }

            // Reclaim stale outputs before projecting if pressure crosses 80% -> 60%.
            let picks = plan_reclamation(
                &self.history,
                &ReclaimPlanOptions {
                    system_tokens: (self.system.len() as u64).div_ceil(3),
                    tool_schema_tokens: (serde_json::to_string(&wire_tools)
                        .map(|s| s.len() as u64)
                        .unwrap_or(0))
                    .div_ceil(3),
                    usable_window,
                    protect_turns: PROTECT_TURNS,
                    billed_tokens: last_billed,
                },
            );
            if !picks.is_empty() {
                let rev_id = format!("rev-{}", self.revision_seq);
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
                let keep_sseqs: BTreeSet<u64> = self.history.iter().map(|m| m.sseq).collect();
                self.overlays
                    .retain(|o| keep_sseqs.contains(&o.before_sseq));
            }

            let projected = project_request_messages(&self.history, &self.overlays);
            let params = TurnRequestParams {
                protocol,
                model: &self.config.model,
                system: &self.system,
                messages: &projected.messages,
                tools: &wire_tools,
                max_tokens: self.config.max_tokens,
                effort,
                effort_control,
                session_id: &self.config.session_id,
                include_anthropic_web_search,
            };

            let response = self.transport.stream_turn(
                &params,
                &self.config.cancel,
                &mut |delta| match delta {
                    StreamDelta::Thinking(t) => on_event(EngineEvent::ThinkingDelta(t)),
                    StreamDelta::Text(t) => on_event(EngineEvent::TextDelta(t)),
                    StreamDelta::ToolCallStart { .. } | StreamDelta::ToolCallDelta { .. } => {}
                },
            )?;
            turns += 1;
            last_billed = response.usage.input_tokens;
            self.usage_tracker.record_main(
                &self.config.model,
                response.usage.input_tokens,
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
                if matches!(response.stop_reason, StopReason::PauseTurn) {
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
                let final_text = extract_assistant_text(&response.blocks);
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
            let tool_ctx = ToolContext {
                cwd: self.config.cwd.clone(),
                allow_paths: self.allow_paths.clone(),
                skills: self.skills.clone(),
                permission_mode: self.config.permission_mode,
                permission_rules: self.config.permission_rules.clone(),
                cancel: Arc::clone(&self.config.cancel),
                approve_bash: self.config.approve_bash.clone(),
            };

            let mut steered_now: Vec<String> = Vec::new();
            for (wave_idx, wave) in waves.iter().enumerate() {
                if wave_idx > 0 && !self.steering.is_empty() {
                    steered_now = self.steering.drain_all();
                    break;
                }

                // First handle duplicates or upfront validation/plan refusals in this wave.
                let mut runnable_builtins = Vec::new();
                let mut runnable_mcp = Vec::new();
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

                    if let Some(mcp_tool) = self
                        .mcp_session
                        .tools
                        .iter()
                        .find(|t| t.name == *name)
                        .cloned()
                    {
                        if self.config.plan_mode && !mcp_tool.is_read_only() {
                            exec_results[entry.index] = Some(ToolExecResult::refused(format!(
                                "error: /plan mode permits read-only tools only; '{name}' was refused"
                            )));
                            continue;
                        }
                        if self.config.read_only && !mcp_tool.is_read_only() {
                            exec_results[entry.index] = Some(ToolExecResult::refused(format!(
                                "error: read-only mode refuses '{name}'"
                            )));
                            continue;
                        }
                        if mcp_tool_needs_approval(
                            &mcp_tool,
                            self.config.permission_mode,
                            &self.config.permission_rules.mcp_allow,
                        ) {
                            let target = mcp_tool_target(&mcp_tool);
                            let approved = match self.config.approve_bash.as_ref() {
                                Some(hook) => {
                                    hook(&format!("MCP {target}"), "non-read-only MCP tool")
                                }
                                None => {
                                    exec_results[entry.index] =
                                        Some(ToolExecResult::refused(format!(
                                            "error: MCP tool {target} requires interactive approval"
                                        )));
                                    continue;
                                }
                            };
                            if !approved {
                                exec_results[entry.index] = Some(ToolExecResult::refused(format!(
                                    "error: MCP tool {target} denied"
                                )));
                                continue;
                            }
                        }
                        let input_obj = match decode_tool_call_arguments(raw_input, false, true) {
                            Ok(map) => Value::Object(map),
                            Err(err) => {
                                exec_results[entry.index] = Some(ToolExecResult::refused(err));
                                continue;
                            }
                        };
                        runnable_mcp.push((entry.index, name.clone(), input_obj));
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

                for (_, name, inp) in runnable_builtins.iter().chain(runnable_mcp.iter()) {
                    let path_hint = inp
                        .get("path")
                        .and_then(Value::as_str)
                        .map(ToString::to_string);
                    self.config
                        .sidecar
                        .emit_tool_start(name, path_hint.as_deref());
                    on_event(EngineEvent::ToolStart {
                        name: name.clone(),
                        path: path_hint,
                    });
                }

                if runnable_builtins.len() > 1 {
                    let batch: Vec<(usize, ToolExecResult)> = std::thread::scope(|scope| {
                        let handles: Vec<(usize, _)> = runnable_builtins
                            .iter()
                            .map(|(idx, name, inp)| {
                                let ctx_ref = &tool_ctx;
                                let idx_copy = *idx;
                                let name_ref = name.as_str();
                                let inp_ref = inp;
                                let h = scope.spawn(move || {
                                    execute_builtin_tool(ctx_ref, name_ref, inp_ref)
                                });
                                (idx_copy, h)
                            })
                            .collect();
                        handles
                            .into_iter()
                            .map(|(idx_copy, h)| {
                                let res = h.join().unwrap_or_else(|_| {
                                    ToolExecResult::err("error: worker panicked")
                                });
                                (idx_copy, res)
                            })
                            .collect()
                    });
                    for (idx, res) in batch {
                        exec_results[idx] = Some(res);
                    }
                } else if let Some((idx, name, inp)) = runnable_builtins.into_iter().next() {
                    exec_results[idx] = Some(execute_builtin_tool(&tool_ctx, &name, &inp));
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

            let share_str = self
                .usage_tracker
                .last_share()
                .map(|s| format!("{:.0}%", s * 100.0))
                .unwrap_or_else(|| "--".to_string());
            let meter = format!(
                "[meter] turn {turns} · in={} out={} · cache {share_str}",
                response.usage.input_tokens.unwrap_or(0),
                response.usage.output_tokens,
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

            for (idx, (_, name, input)) in tool_uses.iter().enumerate() {
                let ok = !turn_calls[idx].is_error;
                let path_hint = touched_paths[idx]
                    .as_deref()
                    .or_else(|| input.get("path").and_then(Value::as_str));
                self.config
                    .sidecar
                    .emit_tool_end(name, ok, path_hint, Some(tool_sseq));
                on_event(EngineEvent::ToolEnd {
                    name: name.clone(),
                    ok,
                    entry_id: tool_sseq,
                });
            }

            for steer in steered_now {
                self.append_user_prompt(&steer, None)?;
            }

            if let StallVerdict::Stop(reason) = stall_verdict {
                return self.finish_settled("failure", None, reason, turns, on_event);
            }
        }
    }

    fn connect_prompt_mcp_servers(&mut self, prompt: &str) {
        let mut configs = self
            .config
            .mcp_config_path
            .as_deref()
            .map(|p| load_mcp_configs(p, self.config.allow_loopback_mcp))
            .unwrap_or_default();
        let mut seen: BTreeSet<String> = configs.iter().map(|c| c.name.clone()).collect();
        for c in load_mcp_configs(
            &self.config.cwd.join(".mcp.json"),
            self.config.allow_loopback_mcp,
        ) {
            if seen.insert(c.name.clone()) {
                configs.push(c);
            }
        }
        if configs.is_empty() {
            return;
        }
        let all_names: Vec<String> = configs.iter().map(|c| c.name.clone()).collect();
        let mentioned = mcp_servers_named_in(prompt, &all_names);
        if mentioned.is_empty() {
            return;
        }
        let selected: Vec<_> = configs
            .into_iter()
            .filter(|c| mentioned.iter().any(|m| m.eq_ignore_ascii_case(&c.name)))
            .collect();
        if !selected.is_empty() {
            self.mcp_session.connect_with_auth(
                &selected,
                &self.config.cwd,
                self.config.allow_loopback_mcp,
                self.config.mcp_auth_path.as_deref(),
            );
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

fn extract_assistant_text(blocks: &[Value]) -> String {
    blocks
        .iter()
        .filter(|b| b.get("type").and_then(Value::as_str) == Some("text"))
        .filter_map(|b| b.get("text").and_then(Value::as_str))
        .collect::<Vec<_>>()
        .join("\n")
}
