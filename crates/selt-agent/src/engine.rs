//! Core agent turn loop (`v0.1.80:agent-core/main.ts`), steering queue,
//! bounded concurrent wave execution, `[meter]` accounting, and settle gates.

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use selt_shared::permissions::{AgentPermissionMode, ProjectPermissionRules};
use selt_shared::session_inbox::{
    MAX_NO_PROGRESS_HOPS, MAX_SESSION_INBOX_MSGS, SessionInboxKind, SessionInboxMessage,
    format_inbox_messages_for_prompt, is_hop_reset_inbox_message,
};
use serde_json::{Value, json};

use crate::cache::{
    CACHE_MISS_NOISE_FLOOR, CacheFlipTally, CacheMissContext, CacheUsageTracker,
    classify_cache_miss,
};
use crate::cache_policy::{CacheRole, cache_identity_for, cache_session_seed};
use crate::catalog::CatalogRouteHints;
use crate::compaction::FileInventory;
use crate::engine_compaction::{
    CompactionCtx, IncompleteRetryKind, StreamTurnCtx, blocks_have_pending_server_tools,
    format_model_turn_meter, format_turn_meter_full, history_has_pending_server_tools,
    pre_request_compact_with_summarizer, stream_turn_with_overflow_recovery,
};
use crate::engine_runtime::{compute_main_turn_cost, summarize_evicted_with_transport};
use crate::engine_subagents::{
    connect_prompt_mcp_servers, drain_child_inbox_turns, has_pending_child_inbox,
    record_child_outbox_turn, take_formatted_subagent_results, wait_and_fan_in_subagents,
};
use crate::front_matter::{FrontMatterOpts, build_frozen_system};
use crate::hash::sha256_hex;
use crate::host::visible_assistant_text;
use crate::mcp::client::McpSession;
use crate::mcp::tools::McpClientTool;
use crate::models::{EffortLevel, clamp_effort, fallback_context_window, supported_effort_levels};
use crate::projection::{ImageBase64Cache, RequestOverlays};
use crate::protocol::client::ProviderTransport;
use crate::protocol::wire::StopReason;
use crate::providers::{ProviderId, ProviderProtocol, provider_definition};
use crate::quiet_wins::{
    NO_QUIET_WINS_CLASS, PauseTurnTracker, ToolOutcomeRecord, apply_no_quiet_wins, has_file_edits,
    has_observed_check,
};
use crate::rates::RateCatalog;
use crate::reclaim::PruneCooldown;
use crate::session::{
    MessageRole, ReplayContent, ReplayMessage, SessionBundle, StoredSessionRecord,
};
use crate::sidecar::SidecarWriter;
use crate::stall::{StallMonitor, StallVerdict, ToolTurnCall};
use crate::subagents::protocol::take_subagent_outbox_lines_for_runs;
use crate::subagents::{
    MAX_SUBAGENT_DEPTH, SubagentOutcome, SubagentRegistry, SubagentRunState,
    reconcile_subagent_runs, subagent_tool_schemas, visible_subagent_tools,
};
use crate::tool_dispatch::{
    ToolDispatchCall, ToolSchema, plan_tool_waves_with_options, provider_tool_admission_error,
};
use crate::tool_eligibility::{SessionToolScope, session_omits_tool_for_mode, subagent_omits_tool};
use crate::tools::{BashApprovalHook, BuiltinToolDef, ToolExecResult, builtin_tool_definitions};
use crate::trace::{DEFAULT_TRACE_RETENTION_CAP, TraceToolOutcome, TraceWriter};

pub use crate::engine_subagents::{MAX_STEERING_QUEUE, SteeringQueue};

#[derive(Clone, Default)]
pub struct MidTurnInboxQueue {
    inner: Arc<Mutex<Vec<SessionInboxMessage>>>,
}

const MAX_MID_TURN_INBOX_TEXT_BYTES: usize = 256 * 1024;
const INBOX_BATCH_TRUNCATED_SUFFIX: &str = "\n\n[truncated inbox batch]";

impl MidTurnInboxQueue {
    pub fn push_batch(&self, msgs: Vec<SessionInboxMessage>) -> Vec<SessionInboxMessage> {
        if msgs.is_empty() {
            return Vec::new();
        }
        let Ok(mut queue) = self.inner.lock() else {
            return msgs;
        };
        let remaining = MAX_SESSION_INBOX_MSGS.saturating_sub(queue.len());
        if remaining == 0 {
            return msgs;
        }
        let mut iter = msgs.into_iter();
        queue.extend(iter.by_ref().take(remaining));
        iter.collect()
    }

    pub fn is_empty(&self) -> bool {
        self.inner.lock().map(|q| q.is_empty()).unwrap_or(true)
    }

    pub fn drain_all(&self) -> Vec<SessionInboxMessage> {
        self.inner
            .lock()
            .map(|mut q| std::mem::take(&mut *q))
            .unwrap_or_default()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EngineEvent {
    ThinkingDelta(String),
    TextDelta(String),
    ToolStart {
        call_id: String,
        name: String,
        path: Option<String>,
    },
    ToolProgress {
        call_id: String,
        name: String,
        output: String,
    },
    ToolEnd {
        call_id: String,
        name: String,
        ok: bool,
        entry_id: u64,
        output: String,
    },
    SessionMessageSent {
        call_id: String,
        header: String,
        body: String,
    },
    Meter(String),
    StallRecovery(String),
    SubagentCount(usize),
    SubagentProgress(String),
}

/// Format an outgoing `sessions(action="send"|"board_post")` call as a `(header, body)` card.
pub(crate) fn format_outgoing_session_message(
    input: &Value,
    tool_output: &str,
) -> Option<(String, String)> {
    let action = input.get("action").and_then(Value::as_str).map(str::trim);
    match action {
        Some("send") => {
            let body = input
                .get("message")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())?;
            let first_line = tool_output.lines().next().unwrap_or("").trim();
            let target = first_line
                .strip_prefix("Sent message to ")
                .or_else(|| first_line.strip_prefix("Delivered message to "))
                .or_else(|| first_line.strip_prefix("Skipped duplicate message to "))
                .filter(|s| !s.is_empty())
                .map(ToString::to_string)
                .or_else(|| {
                    input
                        .get("terminal_id")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(ToString::to_string)
                })
                .or_else(|| {
                    input
                        .get("session_id")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(ToString::to_string)
                })
                .unwrap_or_else(|| "session".to_string());
            let mut header = format!("Message to {target}");
            if first_line.starts_with("Skipped") {
                header.push_str(" (skipped)");
            }
            Some((header, body.to_string()))
        }
        Some("board_post") => {
            let body = input
                .get("message")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())?;
            let topic = input
                .get("topic")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|t| !t.is_empty() && !t.eq_ignore_ascii_case("general"));
            let header = match topic {
                Some(t) => format!("Plan Board [{t}]"),
                None => "Plan Board note".to_string(),
            };
            Some((header, body.to_string()))
        }
        _ => None,
    }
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
    pub session_usage: selt_shared::usage::UsageTotals,
    pub delegated_workers: usize,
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

const CACHE_IDLE_EXPIRY_SECS: u64 = 300;

#[derive(Debug, Clone, PartialEq, Eq)]
struct CacheTurnFingerprint {
    model: String,
    effort: EffortLevel,
    tool_schema_hash: String,
    system_hash: String,
    cache_key: Option<String>,
}

pub struct AgentEngine<T: ProviderTransport> {
    pub(crate) config: AgentConfig,
    pub(crate) transport: T,
    system: String,
    system_hash: String,
    pub(crate) allow_paths: BTreeSet<PathBuf>,
    pub(crate) skills: Vec<crate::skills::SkillIndexSkill>,
    builtin_defs: Vec<BuiltinToolDef>,
    pub(crate) mcp_session: McpSession,
    pub(crate) subagent_registry: SubagentRegistry,
    subagent_outbox_seen: BTreeMap<String, u64>,
    pub(crate) last_mailbox_hash: Option<String>,
    pub(crate) no_progress_hops: u8,
    pub(crate) no_progress_hops_by_target: BTreeMap<String, u8>,
    pub(crate) reopen_owner_by_key: BTreeMap<String, String>,
    pub(crate) unattributed_no_progress_hops: u8,
    child_inbox_seq: u64,
    pending_delegated_integration_check: bool,
    awaiting_more_handoff_siblings: bool,
    turn_has_delegated_completion: bool,
    pub(crate) history: Vec<ReplayMessage>,
    pub(crate) overlays: RequestOverlays,
    pub(crate) image_b64_cache: ImageBase64Cache,
    pub(crate) next_seq: u64,
    pub(crate) total_turns: usize,
    pub(crate) pending_post_revision: bool,
    pub(crate) prune_cooldown: PruneCooldown,
    pub(crate) usage_tracker: CacheUsageTracker,
    pub(crate) flip_tally: CacheFlipTally,
    pub(crate) rate_catalog: Option<Arc<RateCatalog>>,
    pub(crate) trace_writer: TraceWriter,
    pub(crate) trace_turn_seq: u64,
    pub(crate) last_turn_cost_usd: Option<f64>,
    pub(crate) own_usage: selt_shared::usage::UsageTotals,
    pub(crate) subagent_usage: BTreeMap<String, selt_shared::usage::UsageTotals>,
    pub(crate) handoff_usage: BTreeMap<String, selt_shared::usage::UsageTotals>,
    pub(crate) last_billed_input: Option<u64>,
    last_turn_at: Option<Instant>,
    last_cache_fingerprint: Option<CacheTurnFingerprint>,
    pub(crate) consecutive_low_cache_share: u8,
    pub steering: SteeringQueue,
    pub mid_turn_inbox: MidTurnInboxQueue,
    live_permission_mode: Option<Arc<std::sync::atomic::AtomicU8>>,
    permission_rules_dirty: Option<Arc<AtomicBool>>,
    live_context_window: Option<Arc<std::sync::atomic::AtomicU64>>,
    open_preview_tabs: Vec<String>,
    pub(crate) preferences_path: Option<PathBuf>,
    pub(crate) memory_root: Option<PathBuf>,
    pub(crate) memory_project_key: Option<String>,
}

pub fn encode_permission_mode(mode: AgentPermissionMode) -> u8 {
    match mode {
        AgentPermissionMode::Ask => 0,
        AgentPermissionMode::Dangerous => 1,
        AgentPermissionMode::Always => 2,
    }
}

pub fn decode_permission_mode(raw: u8) -> AgentPermissionMode {
    match raw {
        1 => AgentPermissionMode::Dangerous,
        2 => AgentPermissionMode::Always,
        _ => AgentPermissionMode::Ask,
    }
}

impl<T: ProviderTransport> AgentEngine<T> {
    pub fn new(config: AgentConfig, transport: T) -> Self {
        Self::new_with_memory(config, transport, None, None)
    }

    /// Construct an engine and build frozen Zone 1 exactly once with optional persistent memory roots.
    pub fn new_with_memory(
        config: AgentConfig,
        transport: T,
        memory_root: Option<PathBuf>,
        memory_project_key: Option<String>,
    ) -> Self {
        let frozen = build_frozen_system(&FrontMatterOpts {
            cwd: config.cwd.clone(),
            user_agents_path: config.user_agents_path.clone(),
            user_skill_dir: config.user_skill_dir.clone(),
            date_override: None,
            include_probes: true,
            memory_root: memory_root.clone(),
            project_key: (!config.worldline_candidate)
                .then(|| memory_project_key.clone())
                .flatten(),
        });
        let scope = SessionToolScope {
            worldline_candidate: config.worldline_candidate,
            subagent_tools_visible: config.subagent.depth < MAX_SUBAGENT_DEPTH && !config.read_only,
        };
        let builtin_defs: Vec<BuiltinToolDef> = builtin_tool_definitions()
            .into_iter()
            .filter(|def| {
                !session_omits_tool_for_mode(def.name, scope, config.read_only)
                    && !subagent_omits_tool(
                        def.name,
                        config.subagent.depth,
                        crate::tools::preview::is_preview_available(),
                    )
            })
            .collect();
        let system_hash = sha256_hex(frozen.system.as_bytes());
        let trace_dir = config.session_bundle.bundle_dir().join("traces");
        let trace_turn_seq = TraceWriter::last_recorded_turn(&trace_dir);

        Self {
            config,
            transport,
            system: frozen.system,
            system_hash,
            allow_paths: frozen.allow_paths,
            skills: frozen.skills,
            builtin_defs,
            mcp_session: McpSession::new(),
            subagent_registry: SubagentRegistry::new(),
            subagent_outbox_seen: BTreeMap::new(),
            last_mailbox_hash: None,
            no_progress_hops: 0,
            no_progress_hops_by_target: BTreeMap::new(),
            reopen_owner_by_key: BTreeMap::new(),
            unattributed_no_progress_hops: 0,
            child_inbox_seq: 0,
            pending_delegated_integration_check: false,
            awaiting_more_handoff_siblings: false,
            turn_has_delegated_completion: false,
            history: Vec::new(),
            overlays: RequestOverlays::default(),
            image_b64_cache: ImageBase64Cache::default(),
            next_seq: 1,
            total_turns: 0,
            pending_post_revision: false,
            prune_cooldown: PruneCooldown::default(),
            usage_tracker: CacheUsageTracker::default(),
            flip_tally: CacheFlipTally::default(),
            rate_catalog: None,
            trace_writer: TraceWriter::new(trace_dir, DEFAULT_TRACE_RETENTION_CAP),
            trace_turn_seq,
            last_turn_cost_usd: None,
            own_usage: selt_shared::usage::UsageTotals::default(),
            subagent_usage: BTreeMap::new(),
            handoff_usage: BTreeMap::new(),
            last_billed_input: None,
            last_turn_at: None,
            last_cache_fingerprint: None,
            consecutive_low_cache_share: 0,
            steering: SteeringQueue::default(),
            mid_turn_inbox: MidTurnInboxQueue::default(),
            live_permission_mode: None,
            permission_rules_dirty: None,
            live_context_window: None,
            open_preview_tabs: Vec::new(),
            preferences_path: None,
            memory_root,
            memory_project_key,
        }
    }

    pub fn with_preferences_path(mut self, path: Option<PathBuf>) -> Self {
        self.preferences_path = path;
        self
    }

    /// Configure persistent `user`/`project` memory roots before starting turns,
    /// rebuilding frozen Zone 1 once so `<memory_index>` stays cache-stable per session.
    pub fn with_memory_config(
        mut self,
        memory_root: Option<PathBuf>,
        project_key: Option<String>,
    ) -> Self {
        self.memory_root = memory_root;
        self.memory_project_key = project_key;
        let frozen = build_frozen_system(&FrontMatterOpts {
            cwd: self.config.cwd.clone(),
            user_agents_path: self.config.user_agents_path.clone(),
            user_skill_dir: self.config.user_skill_dir.clone(),
            date_override: None,
            include_probes: true,
            memory_root: self.memory_root.clone(),
            project_key: (!self.config.worldline_candidate)
                .then(|| self.memory_project_key.clone())
                .flatten(),
        });
        self.system_hash = sha256_hex(frozen.system.as_bytes());
        self.system = frozen.system;
        self.allow_paths = frozen.allow_paths;
        self.skills = frozen.skills;
        self
    }

    pub fn set_live_permission_sync(
        &mut self,
        mode: Arc<std::sync::atomic::AtomicU8>,
        rules_dirty: Arc<AtomicBool>,
    ) {
        self.live_permission_mode = Some(mode);
        self.permission_rules_dirty = Some(rules_dirty);
    }

    pub fn set_live_context_window(&mut self, window: Arc<std::sync::atomic::AtomicU64>) {
        self.live_context_window = Some(window);
    }

    pub(crate) fn current_usable_window(&self) -> u64 {
        if let Some(ref shared) = self.live_context_window {
            let live = shared.load(Ordering::Acquire);
            if live > 0 {
                return live;
            }
        }
        self.config
            .context_window
            .unwrap_or_else(|| fallback_context_window(self.config.provider, &self.config.model))
    }

    pub(crate) fn sync_live_permission_mode(&mut self) {
        if let Some(ref shared) = self.live_permission_mode {
            self.config.permission_mode =
                decode_permission_mode(shared.load(std::sync::atomic::Ordering::Acquire));
        }
        if let Some(ref dirty) = self.permission_rules_dirty
            && dirty.swap(false, std::sync::atomic::Ordering::AcqRel)
        {
            self.config.permission_rules =
                crate::tui::load_project_permission_rules(&self.config.cwd);
        }
    }

    pub fn set_no_progress_hops(&mut self, hops: u8) {
        self.no_progress_hops = hops;
        self.unattributed_no_progress_hops = hops;
        if hops == 0 {
            self.no_progress_hops_by_target.clear();
            self.reopen_owner_by_key.clear();
        }
    }

    pub(crate) fn reset_no_progress_hops(&mut self) {
        self.no_progress_hops = 0;
        self.unattributed_no_progress_hops = 0;
        self.no_progress_hops_by_target.clear();
        self.reopen_owner_by_key.clear();
    }

    pub(crate) fn recompute_no_progress_hops_summary(&mut self) {
        self.no_progress_hops = self
            .no_progress_hops_by_target
            .values()
            .copied()
            .fold(self.unattributed_no_progress_hops, u8::max);
    }

    /// Apply a drained inbox batch to the global, per-peer, per-topic, and
    /// unattributed hop counters so one peer's hop cannot poison unrelated
    /// targets and peer-attributed disk edits reset only that peer bilaterally.
    pub fn apply_inbox_hops(&mut self, msgs: &[SessionInboxMessage]) {
        let mut seen_board_topics: BTreeSet<String> = BTreeSet::new();
        let self_tid = self.config.subagent.terminal_id.clone();
        for msg in msgs {
            if is_hop_reset_inbox_message(msg) {
                let from_tid = msg
                    .from_terminal_id
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty() && self_tid.as_deref() != Some(*s));
                let from_sid = msg
                    .from_session_id
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty());
                if (msg.kind == SessionInboxKind::BoardNote && msg.from_terminal_id.is_none())
                    || msg.kind == SessionInboxKind::SubagentCompleted
                {
                    self.no_progress_hops_by_target.clear();
                    self.reopen_owner_by_key.clear();
                    self.unattributed_no_progress_hops = 0;
                    seen_board_topics.clear();
                } else if !msg.progress_terminal_ids.is_empty() {
                    let peers: Vec<String> = msg
                        .progress_terminal_ids
                        .iter()
                        .map(|s| s.trim())
                        .filter(|s| !s.is_empty() && self_tid.as_deref() != Some(*s))
                        .map(ToString::to_string)
                        .collect();
                    for peer in &peers {
                        self.no_progress_hops_by_target
                            .remove(&format!("peer:{peer}"));
                    }
                    if let Some(sid) = from_sid
                        && from_tid.is_some_and(|tid| peers.iter().any(|p| p == tid))
                    {
                        self.no_progress_hops_by_target
                            .remove(&format!("peer:{sid}"));
                    }
                    let cleared_reopen_keys: Vec<String> = self
                        .reopen_owner_by_key
                        .iter()
                        .filter(|(_, owner)| {
                            peers.iter().any(|p| p == *owner)
                                || (from_tid.is_some_and(|tid| peers.iter().any(|p| p == tid))
                                    && from_sid.is_some_and(|s| owner.as_str() == s))
                        })
                        .map(|(k, _)| k.clone())
                        .collect();
                    for k in cleared_reopen_keys {
                        self.no_progress_hops_by_target.remove(&k);
                        self.reopen_owner_by_key.remove(&k);
                    }
                } else if from_tid.is_none() && from_sid.is_none() {
                    self.no_progress_hops_by_target.clear();
                    self.reopen_owner_by_key.clear();
                    self.unattributed_no_progress_hops = 0;
                    seen_board_topics.clear();
                } else {
                    if let Some(tid) = from_tid {
                        self.no_progress_hops_by_target
                            .remove(&format!("peer:{tid}"));
                    }
                    if let Some(sid) = from_sid {
                        self.no_progress_hops_by_target
                            .remove(&format!("peer:{sid}"));
                    }
                    let cleared_reopen_keys: Vec<String> = self
                        .reopen_owner_by_key
                        .iter()
                        .filter(|(_, owner)| {
                            from_tid.is_some_and(|t| owner.as_str() == t)
                                || from_sid.is_some_and(|s| owner.as_str() == s)
                        })
                        .map(|(k, _)| k.clone())
                        .collect();
                    for k in cleared_reopen_keys {
                        self.no_progress_hops_by_target.remove(&k);
                        self.reopen_owner_by_key.remove(&k);
                    }
                }
                continue;
            }
            match msg.kind {
                SessionInboxKind::SessionMessage => {
                    let hop = msg.hop.min(MAX_NO_PROGRESS_HOPS);
                    if hop == 0 {
                        continue;
                    }
                    let mut attributed = false;
                    if let Some(tid) = msg
                        .from_terminal_id
                        .as_deref()
                        .map(str::trim)
                        .filter(|s| !s.is_empty() && self_tid.as_deref() != Some(*s))
                    {
                        let entry = self
                            .no_progress_hops_by_target
                            .entry(format!("peer:{tid}"))
                            .or_insert(0);
                        *entry = (*entry).max(hop);
                        attributed = true;
                    }
                    if let Some(sid) = msg
                        .from_session_id
                        .as_deref()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                    {
                        let entry = self
                            .no_progress_hops_by_target
                            .entry(format!("peer:{sid}"))
                            .or_insert(0);
                        *entry = (*entry).max(hop);
                        attributed = true;
                    }
                    if !attributed {
                        self.unattributed_no_progress_hops =
                            self.unattributed_no_progress_hops.max(hop);
                    }
                }
                SessionInboxKind::BoardNote if msg.from_terminal_id.is_some() => {
                    if !msg.progress_terminal_ids.is_empty() {
                        let peers: Vec<String> = msg
                            .progress_terminal_ids
                            .iter()
                            .map(|s| s.trim())
                            .filter(|s| !s.is_empty() && self_tid.as_deref() != Some(*s))
                            .map(ToString::to_string)
                            .collect();
                        for peer in &peers {
                            self.no_progress_hops_by_target
                                .remove(&format!("peer:{peer}"));
                        }
                        let cleared_reopen_keys: Vec<String> = self
                            .reopen_owner_by_key
                            .iter()
                            .filter(|(_, owner)| peers.iter().any(|p| p == *owner))
                            .map(|(k, _)| k.clone())
                            .collect();
                        for k in cleared_reopen_keys {
                            self.no_progress_hops_by_target.remove(&k);
                            self.reopen_owner_by_key.remove(&k);
                        }
                    }
                    let topic = msg
                        .topic
                        .as_deref()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .unwrap_or("general")
                        .to_ascii_lowercase();
                    if seen_board_topics.insert(topic.clone()) {
                        let key = format!("board:{topic}");
                        let next = self
                            .no_progress_hops_by_target
                            .get(&key)
                            .copied()
                            .unwrap_or(0)
                            .saturating_add(1)
                            .min(MAX_NO_PROGRESS_HOPS);
                        self.no_progress_hops_by_target.insert(key, next);
                    }
                }
                _ => {}
            }
        }
        self.recompute_no_progress_hops_summary();
    }

    pub fn no_progress_hops(&self) -> u8 {
        self.no_progress_hops
    }

    pub fn active_subagent_count(&self) -> usize {
        self.subagent_registry.active_runs().len()
    }

    /// Reconcile any `SubagentCompleted` inbox messages delivered asynchronously by the host
    /// so `subagent_registry` never retains zombie `Active` runs whose `result.json` was
    /// already consumed into the session inbox.
    pub fn own_usage(&self) -> selt_shared::usage::UsageTotals {
        self.own_usage
    }

    pub fn tab_usage_totals(&self) -> selt_shared::usage::UsageTotals {
        let mut total = self.own_usage;
        for u in self.subagent_usage.values() {
            total.merge_from(u);
        }
        total
    }

    pub fn combined_usage_totals(&self) -> selt_shared::usage::UsageTotals {
        let mut total = self.tab_usage_totals();
        for u in self.handoff_usage.values() {
            total.merge_from(u);
        }
        total
    }

    pub fn delegated_worker_count(&self) -> usize {
        self.subagent_usage.len() + self.handoff_usage.len()
    }

    fn persist_usage_record(
        &mut self,
        scope: &str,
        key: &str,
        totals: selt_shared::usage::UsageTotals,
    ) {
        let storage_seq = self.next_seq;
        self.next_seq += 1;
        let _ = self
            .config
            .session_bundle
            .append_record(&StoredSessionRecord::Usage {
                storage_seq,
                scope: scope.to_string(),
                key: key.to_string(),
                totals,
            });
    }

    fn emit_tab_agent_settings(&self, status_usage: Option<&str>) {
        let full_model = format!("{}/{}", self.config.provider.as_str(), self.config.model);
        let tab_totals = self.tab_usage_totals();
        self.config.sidecar.emit_agent_settings_with_usage(
            Some(&full_model),
            Some(self.config.effort.as_str()),
            status_usage,
            (!tab_totals.is_empty()).then_some(&tab_totals),
            Some(self.config.permission_mode.as_str()),
        );
    }

    pub fn record_subagent_usage(&mut self, run_id: &str, usage: selt_shared::usage::UsageTotals) {
        if usage.is_empty() || self.subagent_usage.get(run_id) == Some(&usage) {
            return;
        }
        self.subagent_usage.insert(run_id.to_string(), usage);
        self.persist_usage_record("subagent", run_id, usage);
        self.emit_tab_agent_settings(None);
    }

    pub fn record_handoff_usage(&mut self, key: &str, usage: selt_shared::usage::UsageTotals) {
        if usage.is_empty() || self.handoff_usage.get(key) == Some(&usage) {
            return;
        }
        self.handoff_usage.insert(key.to_string(), usage);
        self.persist_usage_record("handoff", key, usage);
    }

    pub fn ingest_inbox_usage(&mut self, msgs: &[SessionInboxMessage]) {
        for msg in msgs {
            let Some(usage) = msg.usage else {
                continue;
            };
            match msg.kind {
                SessionInboxKind::SubagentCompleted => {
                    let key = msg.from_session_id.as_deref().unwrap_or(&msg.id);
                    self.record_subagent_usage(key, usage);
                }
                SessionInboxKind::HandoffCompleted => {
                    let key = msg
                        .from_session_id
                        .as_deref()
                        .or(msg.from_terminal_id.as_deref())
                        .unwrap_or(&msg.id);
                    self.record_handoff_usage(key, usage);
                }
                _ => {}
            }
        }
    }

    pub fn reconcile_completed_subagent_inbox_messages(
        &mut self,
        msgs: &[SessionInboxMessage],
    ) -> usize {
        self.ingest_inbox_usage(msgs);
        let mut reconciled = 0usize;
        let mut saw_all_siblings_done = false;
        for msg in msgs {
            match msg.kind {
                SessionInboxKind::HandoffCompleted => {
                    self.turn_has_delegated_completion = true;
                    if !msg.touched_paths.is_empty() {
                        self.pending_delegated_integration_check = true;
                    }
                    match msg.remaining_siblings {
                        Some(0) => {
                            self.awaiting_more_handoff_siblings = false;
                            saw_all_siblings_done = true;
                        }
                        Some(_) => {
                            self.awaiting_more_handoff_siblings = true;
                        }
                        None => {
                            self.awaiting_more_handoff_siblings = false;
                        }
                    }
                }
                SessionInboxKind::TaskUnblocked if !msg.touched_paths.is_empty() => {
                    self.turn_has_delegated_completion = true;
                    self.pending_delegated_integration_check = true;
                    self.awaiting_more_handoff_siblings = false;
                }
                SessionInboxKind::SubagentCompleted => {
                    self.turn_has_delegated_completion = true;
                    if !msg.touched_paths.is_empty() {
                        self.pending_delegated_integration_check = true;
                    }
                    let Some(run_id) = msg.from_session_id.as_deref() else {
                        continue;
                    };
                    let is_active = self
                        .subagent_registry
                        .get(run_id)
                        .is_some_and(|r| r.state == SubagentRunState::Active);
                    if !is_active {
                        continue;
                    }
                    let outcome = match msg.outcome.as_deref() {
                        Some("failed") => SubagentOutcome::Failed,
                        Some("killed") => SubagentOutcome::Killed,
                        _ => SubagentOutcome::Settled,
                    };
                    let err = (outcome != SubagentOutcome::Settled).then_some(msg.body.as_str());
                    if self
                        .subagent_registry
                        .settle_run_with_details(
                            run_id,
                            &msg.body,
                            outcome,
                            err,
                            None,
                            msg.touched_paths.clone(),
                        )
                        .is_ok()
                    {
                        self.subagent_registry.mark_result_delivered(run_id);
                        reconciled += 1;
                    }
                }
                _ => {}
            }
        }
        if saw_all_siblings_done {
            self.awaiting_more_handoff_siblings = false;
        }
        reconciled
    }

    fn push_delegated_edit_if_ready(&mut self, outcomes: &mut Vec<ToolOutcomeRecord>) -> bool {
        if std::mem::take(&mut self.turn_has_delegated_completion)
            && self.pending_delegated_integration_check
            && !self.awaiting_more_handoff_siblings
        {
            outcomes.push(ToolOutcomeRecord {
                tool_name: "delegated_edit".to_string(),
                is_error: false,
                exit_code: None,
            });
            true
        } else {
            false
        }
    }

    fn record_tool_outcome_side_effects(
        &mut self,
        name: &str,
        input: &Value,
        record: &ToolOutcomeRecord,
        result_content: &str,
        outcomes: &mut Vec<ToolOutcomeRecord>,
        bash_refused_since_last_edit: &mut bool,
    ) {
        if has_file_edits(std::slice::from_ref(record))
            || has_observed_check(std::slice::from_ref(record))
        {
            *bash_refused_since_last_edit = false;
        }
        if has_observed_check(std::slice::from_ref(record)) {
            self.pending_delegated_integration_check = false;
        }
        if !record.is_error && matches!(name, "edit" | "edit_file" | "write_file" | "patch") {
            self.reset_no_progress_hops();
        }
        if !record.is_error && name == "handoff" {
            self.reset_no_progress_hops();
        }
        if !record.is_error && name == "sessions" {
            let action = input.get("action").and_then(Value::as_str).map(str::trim);
            let plan_complete_done = action == Some("plan_complete")
                && match input.get("outcome") {
                    None | Some(Value::Null) => true,
                    Some(v) => v.as_str().is_some_and(|s| {
                        let s = s.trim();
                        s.is_empty() || s == "done"
                    }),
                };
            if action == Some("plan_add") || plan_complete_done {
                self.reset_no_progress_hops();
            }
        }
        let is_plan_reopen_handoff = name == "sessions"
            && crate::engine_runtime::plan_complete_reopen_notified_owner(input, result_content);
        if !record.is_error
            && (name == "handoff"
                || is_plan_reopen_handoff
                || (name == "sessions"
                    && matches!(
                        input.get("action").and_then(Value::as_str),
                        Some("send" | "plan_wait")
                    )))
        {
            outcomes.retain(|o| o.tool_name != "delegated_edit");
        }
    }

    fn drain_mid_turn_inbox(&mut self) -> Result<bool, String> {
        let msgs = self.mid_turn_inbox.drain_all();
        if msgs.is_empty() {
            return Ok(false);
        }
        let _ = self.reconcile_completed_subagent_inbox_messages(&msgs);
        self.apply_inbox_hops(&msgs);
        let mut text = format_inbox_messages_for_prompt(&msgs);
        if text.len() > MAX_MID_TURN_INBOX_TEXT_BYTES {
            let mut cut = MAX_MID_TURN_INBOX_TEXT_BYTES
                .saturating_sub(INBOX_BATCH_TRUNCATED_SUFFIX.len())
                .min(text.len());
            while cut > 0 && !text.is_char_boundary(cut) {
                cut -= 1;
            }
            text.truncate(cut);
            text.push_str(INBOX_BATCH_TRUNCATED_SUFFIX);
        }
        let replay_msg = ReplayMessage {
            role: MessageRole::User,
            content: ReplayContent::Text(text),
            sseq: 0,
            tokens: None,
        };
        self.persist_message(replay_msg, false)?;
        Ok(true)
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
        self.image_b64_cache.clear();
        self.own_usage = replayed.own_usage;
        self.subagent_usage = replayed.subagent_usage;
        self.handoff_usage = replayed.handoff_usage;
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

    fn append_steering_prompts(
        &mut self,
        steers: Vec<String>,
        steer_count: &mut usize,
        original_task: &str,
    ) -> Result<bool, String> {
        let cleaned: Vec<String> = steers
            .into_iter()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect();
        if cleaned.is_empty() {
            return Ok(false);
        }
        *steer_count += 1;
        let combined = cleaned.join("\n\n");
        let expanded = crate::tools::expand_file_tags_for_session(
            &self.config.cwd,
            &combined,
            !self.config.worldline_candidate,
            Some(&self.config.session_id),
        );
        connect_prompt_mcp_servers(&self.config, &mut self.mcp_session, &expanded);
        let overlay = format_steering_overlay(*steer_count, original_task);
        self.append_user_prompt(&expanded, Some(&overlay))?;
        self.reset_no_progress_hops();
        Ok(true)
    }

    /// Build static-first wire tool declarations:
    /// `[builtin_defs, visible_subagent_tools, sorted(mcp_session.tools)]`
    /// so static tool prefixes never shift when MCP servers connect lazily.
    fn build_wire_tools(&self) -> (Vec<Value>, u64, String) {
        let mut wire_tools: Vec<Value> = self
            .builtin_defs
            .iter()
            .map(|d| d.wire_definition.clone())
            .collect();
        if self.config.subagent.events_dir.is_some() && self.config.subagent.terminal_id.is_some() {
            wire_tools.extend(visible_subagent_tools(
                self.config.subagent.depth,
                self.config.read_only,
                self.config.worldline_candidate,
            ));
        }
        let mut mcp_tools: Vec<&McpClientTool> = self
            .mcp_session
            .tools
            .iter()
            .filter(|t| !self.config.read_only || t.is_read_only())
            .collect();
        mcp_tools.sort_by(|a, b| a.name.cmp(&b.name));
        wire_tools.extend(mcp_tools.into_iter().map(McpClientTool::wire_definition));
        let serialized = serde_json::to_string(&wire_tools).unwrap_or_default();
        let tokens = (serialized.len() as u64).div_ceil(3);
        let hash = sha256_hex(serialized.as_bytes());
        (wire_tools, tokens, hash)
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
        let res =
            self.run_prompt_with_images_inner(prompt, images, host_context, run_started, on_event);
        if let Err(ref err) = res {
            let err_class = classify_agent_failure_error(err);
            self.config.sidecar.emit_agent_settled_with_error(
                "failure",
                Some(err_class),
                Some(err),
            );
        }
        res
    }

    fn run_prompt_with_images_inner(
        &mut self,
        prompt: &str,
        images: &[Value],
        host_context: Option<&str>,
        run_started: Instant,
        on_event: &mut dyn FnMut(EngineEvent),
    ) -> Result<RunSummary, String> {
        let expanded = crate::tools::expand_file_tags_for_session(
            &self.config.cwd,
            prompt,
            !self.config.worldline_candidate,
            Some(&self.config.session_id),
        );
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

        let (mut wire_tools, mut tool_schema_tokens, mut tool_schema_hash) =
            self.build_wire_tools();
        let mut last_mcp_tool_count = self.mcp_session.tools.len();
        let mut schema_by_name: BTreeMap<String, ToolSchema> = self
            .builtin_defs
            .iter()
            .map(|d| (d.name.to_string(), d.schema.clone()))
            .collect();
        schema_by_name.extend(subagent_tool_schemas());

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
        let cur_cache_key = cache_identity.as_ref().map(|id| id.key.clone());
        let mut stall = StallMonitor::new();
        let mut pause_tracker = PauseTurnTracker::new();
        let mut outcomes: Vec<ToolOutcomeRecord> = Vec::new();
        self.push_delegated_edit_if_ready(&mut outcomes);
        let mut turns = 0usize;
        let mut steer_count = 0usize;
        let mut last_billed: Option<u64> = self.last_billed_input;
        let mut followed_revision = std::mem::take(&mut self.pending_post_revision);
        const MAX_NO_QUIET_WINS_RETRIES: u8 = 1;
        const MAX_RUN_INCOMPLETE_RETRIES: u8 = 4;
        let mut consecutive_incomplete_retries: u8 = 0;
        let mut total_incomplete_retries: u8 = 0;
        let mut no_quiet_wins_retries: u8 = 0;
        let mut bash_refused_since_last_edit = false;
        let mut retry_recovery_at: Option<(u64, IncompleteRetryKind)> = None;
        let system_tokens = (self.system.len() as u64).div_ceil(3);

        loop {
            if self.config.cancel.load(Ordering::Relaxed) {
                return self.finish_settled("failure", None, String::new(), turns, run_started);
            }
            let turn_started = Instant::now();
            let usable_window = self.current_usable_window();
            if !self.steering.is_empty() {
                let drained = self.steering.drain_all();
                if self.append_steering_prompts(drained, &mut steer_count, prompt)? {
                    stall = StallMonitor::new();
                    no_quiet_wins_retries = 0;
                    bash_refused_since_last_edit = false;
                }
            }
            if self.mcp_session.tools.len() != last_mcp_tool_count {
                (wire_tools, tool_schema_tokens, tool_schema_hash) = self.build_wire_tools();
                last_mcp_tool_count = self.mcp_session.tools.len();
            }
            if let (Some(events_dir), Some(tid)) = (
                self.config.subagent.events_dir.as_deref(),
                self.config.subagent.terminal_id.as_deref(),
            ) {
                let settled = reconcile_subagent_runs(events_dir, tid, &mut self.subagent_registry);
                if !settled.is_empty() {
                    on_event(EngineEvent::SubagentCount(
                        self.subagent_registry.active_runs().len(),
                    ));
                }
                let tracked_ids = self.subagent_registry.known_run_ids();
                for line in take_subagent_outbox_lines_for_runs(
                    events_dir,
                    tid,
                    &tracked_ids,
                    &mut self.subagent_outbox_seen,
                ) {
                    on_event(EngineEvent::SubagentProgress(line));
                }
            }
            let _ = drain_child_inbox_turns(
                &self.config,
                &mut self.child_inbox_seq,
                &mut self.next_seq,
                &mut self.history,
            )?;
            if !history_has_pending_server_tools(&self.history)
                && retry_recovery_at.is_none()
                && !self.config.plan_mode
            {
                let before_active = self.subagent_registry.active_runs().len();
                let drained = self.drain_mid_turn_inbox()?;
                if drained && self.push_delegated_edit_if_ready(&mut outcomes) {
                    no_quiet_wins_retries = 0;
                }
                let after_active = self.subagent_registry.active_runs().len();
                if after_active != before_active {
                    on_event(EngineEvent::SubagentCount(after_active));
                }
            }

            let cur_fingerprint = CacheTurnFingerprint {
                model: self.config.model.clone(),
                effort,
                tool_schema_hash: tool_schema_hash.clone(),
                system_hash: self.system_hash.clone(),
                cache_key: cur_cache_key.clone(),
            };
            let idle_expired = self
                .last_turn_at
                .is_some_and(|t| t.elapsed() >= Duration::from_secs(CACHE_IDLE_EXPIRY_SECS));
            let mut miss_ctx = CacheMissContext {
                cache_key_changed: self
                    .last_cache_fingerprint
                    .as_ref()
                    .is_some_and(|p| p.cache_key != cur_fingerprint.cache_key),
                model_settings_changed: self.last_cache_fingerprint.as_ref().is_some_and(|p| {
                    p.model != cur_fingerprint.model || p.effort != cur_fingerprint.effort
                }),
                tool_schema_changed: self
                    .last_cache_fingerprint
                    .as_ref()
                    .is_some_and(|p| p.tool_schema_hash != cur_fingerprint.tool_schema_hash),
                stable_prefix_changed: self
                    .last_cache_fingerprint
                    .as_ref()
                    .is_some_and(|p| p.system_hash != cur_fingerprint.system_hash),
                post_revision: followed_revision,
                idle_expired,
                ..CacheMissContext::default()
            };
            let suppress_cache_cost_compact = followed_revision
                || miss_ctx.idle_expired
                || miss_ctx.cache_key_changed
                || miss_ctx.model_settings_changed
                || miss_ctx.tool_schema_changed
                || miss_ctx.stable_prefix_changed
                || self.consecutive_low_cache_share < 2;

            let mut summary_usage: Option<(u64, u64)> = None;
            let provider = self.config.provider;
            let session_model = self.config.model.clone();
            let preferences_path = self.preferences_path.clone();
            let hints = self.config.catalog_hints.clone();
            let sid = self.config.session_id.clone();
            let mut streaming_exec = self.new_streaming_read_executor(&schema_by_name);
            let cancel_ref = &self.config.cancel;
            let transport_ref = &self.transport;
            let mut compact_ctx = CompactionCtx {
                bundle: &self.config.session_bundle,
                history: &mut self.history,
                overlays: &mut self.overlays,
                next_seq: &mut self.next_seq,
                cooldown: &mut self.prune_cooldown,
                system_tokens,
                tool_schema_tokens,
                usable_window,
                turn: self.total_turns,
                last_billed,
                cache_share: self.usage_tracker.last_share(),
                followed_revision,
                suppress_cache_cost_compact,
                session_id: Some(&self.config.session_id),
                cwd: Some(&self.config.cwd),
            };
            let mut summarizer = |evicted: &[ReplayMessage], inventory: &FileInventory| {
                let configured_summary_model =
                    crate::prefs::load_app_preferences_from(preferences_path.as_deref())
                        .summary_model;
                let (text, s_in, s_out, _used_model) = summarize_evicted_with_transport(
                    transport_ref,
                    provider,
                    &session_model,
                    configured_summary_model.as_deref(),
                    &hints,
                    &sid,
                    cancel_ref,
                    evicted,
                    inventory,
                )?;
                summary_usage = Some((s_in, s_out));
                Some(text)
            };
            let revised_now =
                pre_request_compact_with_summarizer(&mut compact_ctx, Some(&mut summarizer))?;
            if revised_now {
                followed_revision = true;
                miss_ctx.post_revision = true;
                self.consecutive_low_cache_share = 0;
            } else {
                followed_revision = false;
            }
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
            let model_started = Instant::now();
            let response = stream_turn_with_overflow_recovery(
                &stream_ctx,
                &mut compact_ctx,
                &mut followed_revision,
                Some(&mut self.image_b64_cache),
                Some(&mut streaming_exec),
                on_event,
            )?;
            if followed_revision {
                miss_ctx.post_revision = true;
            }
            let turn_elapsed_ms = turn_started.elapsed().as_millis() as u64;
            let model_elapsed_ms = model_started.elapsed().as_millis() as u64;
            if let Some((s_in, s_out)) = summary_usage {
                self.usage_tracker.record_summary(s_in, s_out);
            }
            turns += 1;
            self.total_turns += 1;
            let total_in = response.usage.total_input_tokens();
            if let (Some(curr_in), Some(cr)) = (total_in, response.usage.cache_read_tokens) {
                let miss = classify_cache_miss(last_billed, curr_in, cr, miss_ctx);
                self.flip_tally.record(miss.as_ref());
                let share = if curr_in > 0 {
                    (cr as f64 / curr_in as f64).min(1.0)
                } else {
                    1.0
                };
                let cache_warmup = response.usage.cache_write_tokens.is_some_and(|cw| {
                    cw > CACHE_MISS_NOISE_FLOOR && (curr_in == 0 || cw.saturating_mul(4) >= curr_in)
                });
                let expected_miss = last_billed.is_none()
                    || followed_revision
                    || miss_ctx.idle_expired
                    || miss_ctx.cache_key_changed
                    || miss_ctx.model_settings_changed
                    || miss_ctx.tool_schema_changed
                    || miss_ctx.stable_prefix_changed
                    || cache_warmup;
                if !expected_miss && share < 0.5 {
                    self.consecutive_low_cache_share =
                        self.consecutive_low_cache_share.saturating_add(1);
                } else {
                    self.consecutive_low_cache_share = 0;
                }
            }
            self.last_turn_at = Some(Instant::now());
            self.last_cache_fingerprint = Some(cur_fingerprint);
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
            self.own_usage.record_turn(
                total_in.unwrap_or(0),
                response.usage.cache_read_tokens.unwrap_or(0),
                response.usage.cache_write_tokens.unwrap_or(0),
                response.usage.output_tokens,
                turn_cost.usd,
            );
            self.persist_usage_record("own", "self", self.own_usage);
            let status_usage = self.usage_tracker.format_status_usage(&self.flip_tally);
            self.sync_live_permission_mode();
            self.emit_tab_agent_settings(Some(&status_usage));

            // Bounded recovery for mid-stream interruptions and text-only empty/intent-only attempts.
            // Never persists truncated `stream_interrupted` output into `SessionBundle` or settles `"success"`.
            let stream_interrupted = crate::engine_completion::is_stream_interrupted(&response);
            if (stream_interrupted || !history_has_pending_server_tools(&self.history))
                && let Some((reason, text)) = crate::engine_completion::incomplete_attempt(
                    &response,
                    prompt,
                    self.config.plan_mode,
                )
            {
                const MAX_EMPTY_RETRIES: u8 = 2;
                const MAX_INTENT_RETRIES: u8 = 1;
                let limit = if reason == "intent-only" {
                    MAX_INTENT_RETRIES
                } else {
                    MAX_EMPTY_RETRIES
                };
                let superseded = !self.steering.is_empty()
                    || (!self.config.plan_mode && !self.mid_turn_inbox.is_empty())
                    || self.config.cancel.load(Ordering::Relaxed);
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
                    Some(model_elapsed_ms),
                    Some(turn_started.elapsed().as_millis() as u64),
                );
                if superseded {
                    continue;
                }
                if exhausted {
                    let msg = if reason == "stream-interrupted" {
                        "Model stream interrupted after retry.".into()
                    } else {
                        "Incomplete response after retry.".into()
                    };
                    return self.finish_settled("failure", Some(reason), msg, turns, run_started);
                }
                consecutive_incomplete_retries += 1;
                total_incomplete_retries += 1;
                if reason == "stream-interrupted" {
                    retry_recovery_at = None;
                    on_event(EngineEvent::StallRecovery(format!(
                        "Model stream interrupted; retrying ({consecutive_incomplete_retries}/{limit})…"
                    )));
                } else {
                    let kind = if reason == "intent-only" {
                        IncompleteRetryKind::IntentOnly
                    } else {
                        IncompleteRetryKind::EmptyResponse
                    };
                    retry_recovery_at = self.history.last().map(|msg| (msg.sseq, kind));
                    on_event(EngineEvent::StallRecovery(format!(
                        "Empty/incomplete turn ({reason}); retrying ({consecutive_incomplete_retries}/{limit})…"
                    )));
                }
                continue;
            }
            consecutive_incomplete_retries = 0;

            let asst_msg = ReplayMessage {
                role: MessageRole::Assistant,
                content: ReplayContent::Blocks(response.blocks.clone()),
                sseq: 0,
                tokens: Some(response.usage.output_tokens),
            };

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
                    || blocks_have_pending_server_tools(&response.blocks)
                {
                    self.persist_message(asst_msg, false)?;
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
                let settling_now = !self.steering.has_non_empty()
                    && self.mid_turn_inbox.is_empty()
                    && !has_pending_child_inbox(&self.config, self.child_inbox_seq)
                    && self.subagent_registry.active_runs().is_empty()
                    && !self.subagent_registry.has_undelivered_results()
                    && !self.config.cancel.load(Ordering::Relaxed);
                if settling_now
                    && !self.config.read_only
                    && !self.config.plan_mode
                    && !bash_refused_since_last_edit
                    && !history_has_pending_server_tools(&self.history)
                    && no_quiet_wins_retries < MAX_NO_QUIET_WINS_RETRIES
                    && total_incomplete_retries < MAX_RUN_INCOMPLETE_RETRIES
                    && apply_no_quiet_wins("success", Some(&outcomes))
                        .critical_class
                        .as_deref()
                        == Some(NO_QUIET_WINS_CLASS)
                {
                    no_quiet_wins_retries += 1;
                    total_incomplete_retries += 1;
                    self.record_turn_trace(
                        false,
                        "attempt",
                        Some(format!("{:?}", response.stop_reason)),
                        prompt,
                        &final_text,
                        &response.usage,
                        Some(turn_cost),
                        Vec::new(),
                        Some(model_elapsed_ms),
                        Some(turn_started.elapsed().as_millis() as u64),
                    );
                    retry_recovery_at = self
                        .history
                        .last()
                        .map(|msg| (msg.sseq, IncompleteRetryKind::NoQuietWins));
                    on_event(EngineEvent::StallRecovery(format!(
                        "Unverified file edits; requesting a post-edit check ({no_quiet_wins_retries}/{MAX_NO_QUIET_WINS_RETRIES})…"
                    )));
                    continue;
                }
                self.persist_message(asst_msg, false)?;
                if !self.steering.is_empty() {
                    let drained = self.steering.drain_all();
                    if self.append_steering_prompts(drained, &mut steer_count, prompt)? {
                        stall = StallMonitor::new();
                        no_quiet_wins_retries = 0;
                        bash_refused_since_last_edit = false;
                        if self.mcp_session.tools.len() != last_mcp_tool_count {
                            (wire_tools, tool_schema_tokens, tool_schema_hash) =
                                self.build_wire_tools();
                            last_mcp_tool_count = self.mcp_session.tools.len();
                        }
                        continue;
                    }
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
                if !self.config.plan_mode
                    && !self.config.read_only
                    && !history_has_pending_server_tools(&self.history)
                {
                    let before_active = self.subagent_registry.active_runs().len();
                    let drained = self.drain_mid_turn_inbox()?;
                    let after_active = self.subagent_registry.active_runs().len();
                    if after_active != before_active {
                        on_event(EngineEvent::SubagentCount(after_active));
                    }
                    if drained {
                        if self.push_delegated_edit_if_ready(&mut outcomes) {
                            no_quiet_wins_retries = 0;
                        }
                        self.record_turn_trace(
                            false,
                            "mid_turn_inbox",
                            Some(format!("{:?}", response.stop_reason)),
                            prompt,
                            &final_text,
                            &response.usage,
                            Some(turn_cost),
                            Vec::new(),
                            Some(model_elapsed_ms),
                            Some(turn_started.elapsed().as_millis() as u64),
                        );
                        continue;
                    }
                }
                let had_active_subagents = !self.subagent_registry.active_runs().is_empty();
                let mut settled_usages = Vec::new();
                let fan_in = wait_and_fan_in_subagents(
                    &self.config,
                    &mut self.subagent_registry,
                    &self.steering,
                    &mut self.next_seq,
                    &mut self.history,
                    &mut self.subagent_outbox_seen,
                    &mut settled_usages,
                    &mut |line| on_event(EngineEvent::SubagentProgress(line)),
                )?;
                for (run_id, usage) in settled_usages {
                    self.record_subagent_usage(&run_id, usage);
                }
                if fan_in.delegated_edits {
                    self.pending_delegated_integration_check = true;
                    self.reset_no_progress_hops();
                    if !self.awaiting_more_handoff_siblings {
                        outcomes.push(ToolOutcomeRecord {
                            tool_name: "delegated_edit".to_string(),
                            is_error: false,
                            exit_code: None,
                        });
                        no_quiet_wins_retries = 0;
                    }
                }
                if fan_in.continued {
                    on_event(EngineEvent::SubagentCount(
                        self.subagent_registry.active_runs().len(),
                    ));
                    continue;
                }
                if self.config.cancel.load(Ordering::Relaxed) {
                    if had_active_subagents {
                        on_event(EngineEvent::SubagentCount(
                            self.subagent_registry.active_runs().len(),
                        ));
                    }
                    return self.finish_settled("failure", None, String::new(), turns, run_started);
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
                    Some(model_elapsed_ms),
                    Some(turn_started.elapsed().as_millis() as u64),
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
            self.persist_message(asst_msg, false)?;
            if self.config.subagent.active_run_id.is_some() {
                let progress_text = visible_assistant_text(&response.blocks);
                if !progress_text.trim().is_empty() {
                    record_child_outbox_turn(
                        &self.config,
                        &selt_shared::truncate_utf8(progress_text.trim(), 600),
                    );
                }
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
            let read_only_mcp: BTreeSet<String> = self
                .mcp_session
                .tools
                .iter()
                .filter(|t| t.is_read_only())
                .map(|t| t.name.clone())
                .collect();
            let waves = if truncated_turn {
                Vec::new()
            } else {
                self.sync_live_permission_mode();
                let parallel_ro_bash = self.config.permission_mode != AgentPermissionMode::Ask;
                plan_tool_waves_with_options(&dispatch_calls, &read_only_mcp, parallel_ro_bash)?
            };
            let tool_batch = self.execute_tool_waves(
                &tool_uses,
                &waves,
                truncated_turn,
                &schema_by_name,
                (!truncated_turn).then_some(&mut streaming_exec),
                on_event,
            );
            let mut exec_results = tool_batch.results;
            let steered_now = tool_batch.steered;
            let tool_durations_ms = tool_batch.durations_ms;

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
            let mut exit_codes: Vec<Option<i32>> = Vec::with_capacity(tool_uses.len());
            for (idx, (id, name, input)) in tool_uses.iter().enumerate() {
                let res = exec_results[idx]
                    .take()
                    .unwrap_or_else(|| ToolExecResult::err("missing result"));
                touched_paths.push(res.touched_path.clone());
                exit_codes.push(res.exit_code);
                if res.executed {
                    let record = ToolOutcomeRecord {
                        tool_name: name.clone(),
                        is_error: res.is_error,
                        exit_code: res.exit_code,
                    };
                    self.record_tool_outcome_side_effects(
                        name,
                        input,
                        &record,
                        &res.content,
                        &mut outcomes,
                        &mut bash_refused_since_last_edit,
                    );
                    outcomes.push(record);
                } else if name == "bash"
                    && res.is_error
                    && (res.content.contains("denied by permission policy")
                        || res.content.contains("bash refused")
                        || res.content.contains("cannot be isolated"))
                {
                    bash_refused_since_last_edit = true;
                }
                if name == crate::tools::preview::PREVIEW_TOOL_NAME {
                    crate::tools::preview::reconcile_open_preview_tabs(
                        &mut self.open_preview_tabs,
                        input,
                        &res,
                    );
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
            let model_meter = format_model_turn_meter(
                turns,
                response.usage.total_input_tokens().unwrap_or(0),
                usable_window,
                &self.open_preview_tabs,
            );
            result_blocks.push(json!({ "type": "text", "text": model_meter }));

            if let (Some(events_dir), Some(tid)) = (
                self.config.subagent.events_dir.as_deref(),
                self.config.subagent.terminal_id.as_deref(),
            ) {
                let newly_settled =
                    reconcile_subagent_runs(events_dir, tid, &mut self.subagent_registry);
                if !newly_settled.is_empty() {
                    on_event(EngineEvent::SubagentCount(
                        self.subagent_registry.active_runs().len(),
                    ));
                }
                if self.subagent_registry.has_undelivered_results() {
                    let mut mid_turn_usages = Vec::new();
                    let empty_timeouts = BTreeSet::new();
                    if let Some(batch) = take_formatted_subagent_results(
                        &self.config,
                        &mut self.subagent_registry,
                        &mut self.subagent_outbox_seen,
                        &mut mid_turn_usages,
                        &empty_timeouts,
                    ) {
                        for (run_id, usage) in mid_turn_usages {
                            self.record_subagent_usage(&run_id, usage);
                        }
                        if batch.delegated_edits {
                            self.pending_delegated_integration_check = true;
                            self.reset_no_progress_hops();
                            if !self.awaiting_more_handoff_siblings {
                                outcomes.push(ToolOutcomeRecord {
                                    tool_name: "delegated_edit".to_string(),
                                    is_error: false,
                                    exit_code: None,
                                });
                                no_quiet_wins_retries = 0;
                            }
                        }
                        result_blocks.push(json!({ "type": "text", "text": batch.text }));
                    }
                }
            }

            let stall_verdict = if !steered_now.is_empty() {
                StallVerdict::Continue
            } else {
                stall.record_turn(&turn_calls)
            };
            if let StallVerdict::InjectGuidance(ref guidance) = stall_verdict {
                on_event(EngineEvent::StallRecovery(guidance.clone()));
                result_blocks.push(json!({ "type": "text", "text": guidance }));
            }

            // Persist tool_result message to SessionBundle FIRST, THEN emit tool_end(entry_id).
            let tool_msg = ReplayMessage {
                role: MessageRole::User,
                content: ReplayContent::Blocks(result_blocks),
                sseq: 0,
                tokens: None,
            };
            let tool_sseq = self.persist_message(tool_msg, true)?;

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
                if name == "sessions"
                    && ok
                    && let Some((header, body)) = format_outgoing_session_message(input, raw_out)
                {
                    on_event(EngineEvent::SessionMessageSent {
                        call_id: call_id.clone(),
                        header,
                        body,
                    });
                }
            }

            let trace_tools: Vec<TraceToolOutcome> = turn_calls
                .iter()
                .enumerate()
                .map(|(idx, c)| TraceToolOutcome {
                    name: c.name.clone(),
                    ok: !c.is_error,
                    exit_code: exit_codes[idx],
                    output_preview: tool_result_text_preview(
                        c.result.get("content").unwrap_or(&Value::Null),
                    )
                    .chars()
                    .take(512)
                    .collect(),
                    duration_ms: tool_durations_ms[idx],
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
                Some(model_elapsed_ms),
                Some(turn_started.elapsed().as_millis() as u64),
            );

            let has_steering = !steered_now.is_empty() || !self.steering.is_empty();
            if !steered_now.is_empty()
                && self.append_steering_prompts(steered_now, &mut steer_count, prompt)?
            {
                stall = StallMonitor::new();
                no_quiet_wins_retries = 0;
                bash_refused_since_last_edit = false;
                if self.mcp_session.tools.len() != last_mcp_tool_count {
                    (wire_tools, tool_schema_tokens, tool_schema_hash) = self.build_wire_tools();
                    last_mcp_tool_count = self.mcp_session.tools.len();
                }
            }

            if !has_steering && let StallVerdict::Stop(reason) = stall_verdict {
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
        let settled_error = (status == "failure")
            .then_some(final_text.trim())
            .filter(|s| !s.is_empty());
        self.config
            .sidecar
            .emit_agent_settled_with_error(status, critical_class, settled_error);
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
            session_usage: self.combined_usage_totals(),
            delegated_workers: self.delegated_worker_count(),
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

fn classify_agent_failure_error(err: &str) -> &'static str {
    let lower = err.to_ascii_lowercase();
    if lower.contains("insufficient_quota")
        || lower.contains("quota")
        || lower.contains("usage limit")
        || lower.contains("billing")
        || lower.contains("credit")
    {
        "quota_exceeded"
    } else if lower.contains("429")
        || lower.contains("rate limit")
        || lower.contains("rate_limit")
        || lower.contains("too many requests")
    {
        "rate_limit"
    } else if crate::compaction::is_context_overflow_message(err) {
        "context_overflow"
    } else if lower.contains("401")
        || lower.contains("403")
        || lower.contains("unauthorized")
        || lower.contains("invalid_api_key")
        || lower.contains("authentication")
        || lower.contains("token expired")
    {
        "auth_error"
    } else if lower.contains("timed out") || lower.contains("timeout") {
        "timeout"
    } else if lower.contains("500")
        || lower.contains("502")
        || lower.contains("503")
        || lower.contains("504")
        || lower.contains("529")
        || lower.contains("overloaded")
        || lower.contains("bad gateway")
        || lower.contains("service unavailable")
    {
        "provider_unavailable"
    } else {
        "transport_error"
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::VecDeque;

    use crate::protocol::wire::{ModelResponse, ResponseUsage, StreamDelta, TurnRequestParams};
    use crate::subagents::{
        SubagentParent, SubagentRunState, SubagentSpawnRequest, subagent_cancel_file_name,
    };

    type ScriptAction = Box<dyn Fn(&TurnRequestParams<'_>) -> ModelResponse + Send + Sync>;

    struct ScriptedTransport {
        steps: Mutex<VecDeque<ScriptAction>>,
    }

    impl ScriptedTransport {
        fn new(steps: Vec<ScriptAction>) -> Self {
            Self {
                steps: Mutex::new(steps.into()),
            }
        }
    }

    impl ProviderTransport for ScriptedTransport {
        fn stream_turn(
            &self,
            params: &TurnRequestParams<'_>,
            _cancel: &AtomicBool,
            _on_delta: &mut dyn FnMut(StreamDelta),
        ) -> Result<ModelResponse, String> {
            let step = self
                .steps
                .lock()
                .unwrap()
                .pop_front()
                .ok_or_else(|| "unexpected extra model turn".to_string())?;
            Ok(step(params))
        }
    }

    fn make_engine(
        root: &std::path::Path,
        events_dir: Option<PathBuf>,
        tid: Option<String>,
        cancel: Arc<AtomicBool>,
        transport: ScriptedTransport,
    ) -> AgentEngine<ScriptedTransport> {
        let sidecar = SidecarWriter::new(events_dir.clone(), tid.clone(), 0);
        let cfg = AgentConfig {
            provider: ProviderId::Anthropic,
            model: "claude-sonnet-4-5".to_string(),
            cwd: root.to_path_buf(),
            user_agents_path: None,
            user_skill_dir: None,
            session_id: format!("sess-engine-{}", uuid::Uuid::new_v4().simple()),
            session_bundle: SessionBundle::new(root.join("bundle")),
            sidecar,
            effort: EffortLevel::Off,
            max_tokens: 4_096,
            context_window: None,
            catalog_hints: CatalogRouteHints::default(),
            permission_mode: AgentPermissionMode::Always,
            permission_rules: ProjectPermissionRules::default(),
            plan_mode: false,
            read_only: false,
            worldline_candidate: false,
            mcp_config_path: None,
            mcp_auth_path: None,
            allow_loopback_mcp: false,
            subagent: SubagentRuntimeConfig {
                depth: 0,
                events_dir,
                terminal_id: tid,
                active_run_id: None,
                admission_timeout_ms: Some(50),
                fan_in_timeout_ms: Some(5_000),
            },
            approve_bash: None,
            cancel,
        };
        AgentEngine::new(cfg, transport)
    }

    #[test]
    fn cancel_during_wait_and_fan_in_settles_failure_and_kills_active_subagent() {
        let root = std::env::temp_dir().join(format!(
            "selt-engine-cancel-fanin-{}",
            uuid::Uuid::new_v4().simple()
        ));
        let events_dir = root.join("events");
        std::fs::create_dir_all(&events_dir).unwrap();
        let tid = "term-1";
        let cancel = Arc::new(AtomicBool::new(false));
        let cancel_on_turn = Arc::clone(&cancel);

        // Turn 1 returns a final assistant message with no tool calls, then triggers cancel
        // slightly later while wait_and_fan_in_subagents is waiting on the active child.
        let transport = ScriptedTransport::new(vec![Box::new(move |_| {
            let trigger = Arc::clone(&cancel_on_turn);
            std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(25));
                trigger.store(true, Ordering::Relaxed);
            });
            ModelResponse {
                blocks: vec![json!({ "type": "text", "text": "waiting on subagent" })],
                stop_reason: StopReason::EndTurn,
                usage: ResponseUsage::default(),
            }
        })]);

        let mut engine = make_engine(
            &root,
            Some(events_dir.clone()),
            Some(tid.to_string()),
            Arc::clone(&cancel),
            transport,
        );
        let parent = SubagentParent {
            provider: ProviderId::Anthropic,
            model: "claude-sonnet-4-5".to_string(),
            protocol: ProviderProtocol::AnthropicMessages,
            effort: EffortLevel::Off,
            permission_mode: AgentPermissionMode::Always,
            depth: 0,
        };
        let run = engine
            .subagent_registry
            .spawn(
                SubagentSpawnRequest {
                    task: "active background child".to_string(),
                    ..Default::default()
                },
                &parent,
                |_| Ok(()),
            )
            .unwrap();

        let mut counts = Vec::new();
        let summary = engine
            .run_prompt("check status", None, &mut |ev| {
                if let EngineEvent::SubagentCount(n) = ev {
                    counts.push(n);
                }
            })
            .unwrap();

        assert_eq!(
            summary.status, "failure",
            "cancel during subagent fan-in must settle failure, not success"
        );
        assert!(summary.final_text.is_empty());
        assert!(engine.subagent_registry.active_runs().is_empty());
        assert_eq!(
            engine.subagent_registry.get(&run.id).unwrap().state,
            SubagentRunState::Killed
        );
        assert_eq!(counts.last().copied(), Some(0));
        let cancel_marker = subagent_cancel_file_name(tid, &run.id).unwrap();
        assert!(events_dir.join(cancel_marker).exists());

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn steering_interrupted_tool_turn_skips_stall_guidance() {
        let root = std::env::temp_dir().join(format!(
            "selt-engine-steer-stall-{}",
            uuid::Uuid::new_v4().simple()
        ));
        std::fs::create_dir_all(&root).unwrap();
        let cancel = Arc::new(AtomicBool::new(false));
        let steering_holder: Arc<Mutex<Option<SteeringQueue>>> = Arc::new(Mutex::new(None));
        let steer_ref = Arc::clone(&steering_holder);

        let same_failing_read = |id: &str| ModelResponse {
            blocks: vec![json!({
                "type": "tool_use",
                "id": id,
                "name": "read_file",
                "input": { "path": "missing_file.txt" }
            })],
            stop_reason: StopReason::ToolUse,
            usage: ResponseUsage::default(),
        };

        let transport = ScriptedTransport::new(vec![
            Box::new(move |_| same_failing_read("call_1")),
            Box::new(move |_| same_failing_read("call_2")),
            Box::new(move |_| {
                // Inject steering right before turn 3's tool wave runs; without skipping
                // stall.record_turn on !steered_now.is_empty(), this 3rd identical failure
                // would emit StallVerdict::InjectGuidance into history & events.
                if let Some(q) = steer_ref.lock().unwrap().as_ref() {
                    q.push_shared("change direction".to_string()).unwrap();
                }
                same_failing_read("call_3")
            }),
            Box::new(move |_| ModelResponse {
                blocks: vec![json!({ "type": "text", "text": "switched direction" })],
                stop_reason: StopReason::EndTurn,
                usage: ResponseUsage::default(),
            }),
        ]);

        let mut engine = make_engine(&root, None, None, cancel, transport);
        *steering_holder.lock().unwrap() = Some(engine.steering.clone());

        let mut stall_recoveries = Vec::new();
        let summary = engine
            .run_prompt("read missing_file.txt", None, &mut |ev| {
                if let EngineEvent::StallRecovery(msg) = ev {
                    stall_recoveries.push(msg);
                }
            })
            .unwrap();

        assert_eq!(summary.status, "success");
        assert_eq!(summary.final_text, "switched direction");
        assert!(
            stall_recoveries.is_empty(),
            "steered tool turn must not emit StallRecovery: {stall_recoveries:?}"
        );
        for msg in &engine.history {
            if let ReplayContent::Blocks(ref blocks) = msg.content {
                for b in blocks {
                    if let Some(t) = b.get("text").and_then(Value::as_str) {
                        assert!(
                            !t.contains("loop") && !t.contains("repeating"),
                            "steered tool turn must not persist stall guidance block: {t}"
                        );
                    }
                }
            }
        }

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn run_prompt_emits_agent_settled_failure_on_transport_error() {
        let root = std::env::temp_dir().join(format!(
            "selt-engine-err-settle-{}",
            uuid::Uuid::new_v4().simple()
        ));
        let events_dir = root.join("events");
        std::fs::create_dir_all(&events_dir).unwrap();
        let cancel = Arc::new(AtomicBool::new(false));
        let mut engine = make_engine(
            &root,
            Some(events_dir.clone()),
            Some("term-err".to_string()),
            cancel,
            ScriptedTransport::new(vec![]),
        );

        let res = engine.run_prompt("hi", None, &mut |_| {});
        assert!(res.is_err());

        let log = std::fs::read_to_string(events_dir.join("term-err.jsonl")).unwrap();
        let starts = log
            .lines()
            .filter(|l| l.contains("\"agent_start\""))
            .count();
        let settled_fail = log
            .lines()
            .filter(|l| {
                l.contains("\"agent_settled\"")
                    && l.contains("\"outcome\":\"failure\"")
                    && l.contains("\"criticalClass\":\"transport_error\"")
                    && l.contains("\"error\":\"unexpected extra model turn\"")
            })
            .count();
        assert_eq!(starts, 1, "expected 1 agent_start event, got:\n{log}");
        assert_eq!(
            settled_fail, 1,
            "expected 1 failure agent_settled event with diagnostic class/error, got:\n{log}"
        );
        assert_eq!(
            classify_agent_failure_error("HTTP 429: rate limit exceeded"),
            "rate_limit"
        );
        assert_eq!(
            classify_agent_failure_error("insufficient_quota: usage limit reached"),
            "quota_exceeded"
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn format_outgoing_session_message_preserves_target_title_on_skipped_duplicate() {
        let input = json!({
            "action": "send",
            "terminal_id": "term-2",
            "message": "ping schema",
        });
        let parsed = format_outgoing_session_message(
            &input,
            "Skipped duplicate message to Backend (term-2)\n{\"skipped\":true}",
        )
        .unwrap();
        assert_eq!(parsed.0, "Message to Backend (term-2) (skipped)");
        assert_eq!(parsed.1, "ping schema");
    }

    #[test]
    fn reconcile_completed_subagent_inbox_messages_clears_zombie_active_runs() {
        let root = std::env::temp_dir().join(format!(
            "selt-subagent-inbox-reconcile-{}",
            uuid::Uuid::new_v4().simple()
        ));
        std::fs::create_dir_all(&root).unwrap();
        let mut engine = make_engine(
            &root,
            None,
            None,
            Arc::new(AtomicBool::new(false)),
            ScriptedTransport::new(vec![]),
        );
        let parent = SubagentParent {
            provider: ProviderId::Anthropic,
            model: "claude-sonnet-4-5".to_string(),
            protocol: ProviderProtocol::AnthropicMessages,
            effort: EffortLevel::Off,
            permission_mode: AgentPermissionMode::Ask,
            depth: 0,
        };
        let run = engine
            .subagent_registry
            .spawn_with_defaults(
                SubagentSpawnRequest {
                    task: "investigate".to_string(),
                    read_only: Some(json!(true)),
                    ..Default::default()
                },
                &parent,
                &crate::subagents::DelegatedDefaults::default(),
                |_| Ok(()),
            )
            .unwrap();
        assert_eq!(engine.active_subagent_count(), 1);

        let mut msg = SessionInboxMessage::new(SessionInboxKind::SubagentCompleted, "done!");
        msg.from_session_id = Some(run.id.clone());
        msg.outcome = Some("settled".to_string());
        assert_eq!(
            engine.reconcile_completed_subagent_inbox_messages(&[msg]),
            1
        );
        assert_eq!(engine.active_subagent_count(), 0);
        assert!(!engine.subagent_registry.has_undelivered_results());
        assert_eq!(
            engine.subagent_registry.get(&run.id).unwrap().state,
            SubagentRunState::Settled
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn usage_rollup_idempotent_across_subagent_and_handoff_and_excludes_handoff_from_sidecar_totals()
     {
        let root =
            std::env::temp_dir().join(format!("selt-engine-usage-rollup-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let bundle_dir = root.join("bundle");
        let events_dir = root.join("events");
        let cwd = root.join("cwd");
        std::fs::create_dir_all(&cwd).unwrap();
        std::fs::create_dir_all(&events_dir).unwrap();

        let make_engine = || {
            AgentEngine::new(
                AgentConfig {
                    provider: ProviderId::OpenAi,
                    model: "gpt-5.4".to_string(),
                    cwd: cwd.clone(),
                    user_agents_path: None,
                    user_skill_dir: None,
                    session_id: "sess-parent".to_string(),
                    session_bundle: SessionBundle::new(bundle_dir.clone()),
                    sidecar: SidecarWriter::new(
                        Some(events_dir.clone()),
                        Some("term-1".to_string()),
                        1,
                    ),
                    effort: EffortLevel::Medium,
                    max_tokens: 1024,
                    context_window: Some(128_000),
                    catalog_hints: CatalogRouteHints::default(),
                    permission_mode: AgentPermissionMode::Always,
                    permission_rules: Default::default(),
                    plan_mode: false,
                    read_only: false,
                    worldline_candidate: false,
                    mcp_config_path: None,
                    mcp_auth_path: None,
                    allow_loopback_mcp: false,
                    subagent: SubagentRuntimeConfig::default(),
                    approve_bash: None,
                    cancel: Arc::new(AtomicBool::new(false)),
                },
                ScriptedTransport::new(Vec::new()),
            )
        };

        let mut engine = make_engine();
        engine.own_usage.record_turn(1_000, 200, 0, 100, Some(0.01));
        engine.persist_usage_record("own", "self", engine.own_usage);

        let mut sub_usage = selt_shared::usage::UsageTotals::default();
        sub_usage.record_turn(2_000, 500, 0, 300, Some(0.02));
        // Duplicate calls with same run_id must be idempotent.
        engine.record_subagent_usage("bg-1", sub_usage);
        engine.record_subagent_usage("bg-1", sub_usage);

        let mut handoff_usage = selt_shared::usage::UsageTotals::default();
        handoff_usage.record_turn(3_000, 0, 0, 400, Some(0.03));
        engine.record_handoff_usage("sess-child", handoff_usage);
        engine.record_handoff_usage("sess-child", handoff_usage);

        // Sidecar / tab_usage_totals includes own + subagent ONLY (never handoff).
        let tab = engine.tab_usage_totals();
        assert_eq!(tab.input_tokens, 3_000);
        assert_eq!(tab.output_tokens, 400);
        assert_eq!(tab.cost_nano_usd, Some(30_000_000));

        // Combined includes own + subagent + handoff.
        let combined = engine.combined_usage_totals();
        assert_eq!(combined.input_tokens, 6_000);
        assert_eq!(combined.output_tokens, 800);
        assert_eq!(combined.cost_nano_usd, Some(60_000_000));
        assert_eq!(engine.delegated_worker_count(), 2);

        // Resuming from SessionBundle restores all 3 maps identically.
        let mut resumed = make_engine();
        resumed.replay_existing().unwrap();
        assert_eq!(resumed.own_usage(), engine.own_usage());
        assert_eq!(resumed.tab_usage_totals(), tab);
        assert_eq!(resumed.combined_usage_totals(), combined);
        assert_eq!(resumed.delegated_worker_count(), 2);

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn delegated_handoff_final_sibling_triggers_no_quiet_wins_until_bash_passes() {
        let root = std::env::temp_dir().join(format!(
            "selt-engine-delegated-gate-{}",
            uuid::Uuid::new_v4().simple()
        ));
        std::fs::create_dir_all(&root).unwrap();
        let transport = ScriptedTransport::new(vec![
            Box::new(|_| ModelResponse {
                blocks: vec![json!({ "type": "text", "text": "All done!" })],
                stop_reason: StopReason::EndTurn,
                usage: ResponseUsage::default(),
            }),
            Box::new(|_| ModelResponse {
                blocks: vec![json!({
                    "type": "tool_use",
                    "id": "call-bash-1",
                    "name": "bash",
                    "input": { "command": "true" }
                })],
                stop_reason: StopReason::ToolUse,
                usage: ResponseUsage::default(),
            }),
            Box::new(|_| ModelResponse {
                blocks: vec![json!({ "type": "text", "text": "Verified and done!" })],
                stop_reason: StopReason::EndTurn,
                usage: ResponseUsage::default(),
            }),
        ]);
        let mut engine = make_engine(
            &root,
            None,
            Some("term-1".into()),
            Arc::new(AtomicBool::new(false)),
            transport,
        );
        let mut msg = SessionInboxMessage::new(SessionInboxKind::HandoffCompleted, "finished");
        msg.remaining_siblings = Some(0);
        msg.touched_paths = vec!["src/api.rs".into()];
        engine.mid_turn_inbox.push_batch(vec![msg]);

        let mut recoveries = Vec::new();
        let summary = engine
            .run_prompt("coordinate", None, &mut |ev| {
                if let EngineEvent::StallRecovery(line) = ev {
                    recoveries.push(line);
                }
            })
            .unwrap();
        assert_eq!(recoveries.len(), 1);
        assert!(recoveries[0].contains("Unverified file edits"));
        assert_eq!(summary.status, "success");
        assert!(summary.critical_class.is_none());
        assert!(!engine.pending_delegated_integration_check);

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn partial_handoff_waits_for_final_sibling_even_if_final_is_read_only() {
        let root = std::env::temp_dir().join(format!(
            "selt-engine-partial-sibling-{}",
            uuid::Uuid::new_v4().simple()
        ));
        std::fs::create_dir_all(&root).unwrap();
        let mut engine = make_engine(
            &root,
            None,
            Some("term-1".into()),
            Arc::new(AtomicBool::new(false)),
            ScriptedTransport::new(vec![]),
        );

        let mut first = SessionInboxMessage::new(SessionInboxKind::HandoffCompleted, "part 1");
        first.remaining_siblings = Some(1);
        first.touched_paths = vec!["src/backend.rs".into()];
        engine.reconcile_completed_subagent_inbox_messages(&[first]);
        let mut outcomes1 = Vec::new();
        assert!(!engine.push_delegated_edit_if_ready(&mut outcomes1));
        assert!(outcomes1.is_empty());
        assert!(engine.pending_delegated_integration_check);
        assert!(engine.awaiting_more_handoff_siblings);

        let mut last_ro = SessionInboxMessage::new(SessionInboxKind::HandoffCompleted, "audit ok");
        last_ro.remaining_siblings = Some(0);
        last_ro.touched_paths = Vec::new();
        engine.reconcile_completed_subagent_inbox_messages(&[last_ro]);
        let mut outcomes2 = Vec::new();
        assert!(engine.push_delegated_edit_if_ready(&mut outcomes2));
        assert_eq!(outcomes2.len(), 1);
        assert_eq!(outcomes2[0].tool_name, "delegated_edit");

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn read_only_child_and_later_user_questions_do_not_trigger_delegated_gate() {
        let root = std::env::temp_dir().join(format!(
            "selt-engine-ro-child-{}",
            uuid::Uuid::new_v4().simple()
        ));
        std::fs::create_dir_all(&root).unwrap();
        let mut engine = make_engine(
            &root,
            None,
            Some("term-1".into()),
            Arc::new(AtomicBool::new(false)),
            ScriptedTransport::new(vec![]),
        );

        let mut ro_msg = SessionInboxMessage::new(SessionInboxKind::HandoffCompleted, "read only");
        ro_msg.remaining_siblings = Some(0);
        ro_msg.touched_paths = Vec::new();
        engine.reconcile_completed_subagent_inbox_messages(&[ro_msg]);
        let mut outcomes_ro = Vec::new();
        assert!(!engine.push_delegated_edit_if_ready(&mut outcomes_ro));
        assert!(outcomes_ro.is_empty());
        assert!(!engine.pending_delegated_integration_check);

        // Even if a prior aborted turn left pending_delegated_integration_check=true,
        // a later plain user question with no delegated completion never triggers it.
        engine.pending_delegated_integration_check = true;
        engine.awaiting_more_handoff_siblings = false;
        let mut outcomes_followup = Vec::new();
        assert!(!engine.push_delegated_edit_if_ready(&mut outcomes_followup));
        assert!(outcomes_followup.is_empty());

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn follow_up_handoff_or_send_strips_delegated_edit_while_keeping_pending_check() {
        let root = std::env::temp_dir().join(format!(
            "selt-engine-followup-strip-{}",
            uuid::Uuid::new_v4().simple()
        ));
        std::fs::create_dir_all(&root).unwrap();
        let mut engine = make_engine(
            &root,
            None,
            Some("term-1".into()),
            Arc::new(AtomicBool::new(false)),
            ScriptedTransport::new(vec![]),
        );

        let local_edit = ToolOutcomeRecord {
            tool_name: "edit_file".to_string(),
            is_error: false,
            exit_code: None,
        };
        let delegated_edit = ToolOutcomeRecord {
            tool_name: "delegated_edit".to_string(),
            is_error: false,
            exit_code: None,
        };
        let send_ok = ToolOutcomeRecord {
            tool_name: "sessions".to_string(),
            is_error: false,
            exit_code: None,
        };
        let handoff_ok = ToolOutcomeRecord {
            tool_name: "handoff".to_string(),
            is_error: false,
            exit_code: None,
        };

        engine.pending_delegated_integration_check = true;
        let mut outcomes = vec![local_edit.clone(), delegated_edit.clone()];
        let mut bash_refused = false;
        engine.record_tool_outcome_side_effects(
            "sessions",
            &json!({ "action": "send", "terminal_id": "term-2", "message": "fix import" }),
            &send_ok,
            "",
            &mut outcomes,
            &mut bash_refused,
        );
        assert_eq!(outcomes, vec![local_edit.clone()]);
        assert!(engine.pending_delegated_integration_check);

        // Reopen with notifiedOwner: false must NOT bypass No Quiet Wins by stripping delegated_edit.
        outcomes.push(delegated_edit.clone());
        engine.record_tool_outcome_side_effects(
            "sessions",
            &json!({ "action": "plan_complete", "task_id": "t-1", "outcome": "reopen", "message": "fix edge case" }),
            &send_ok,
            "Updated plan task #1 (reopen)\n{\"notifiedOwner\":false}",
            &mut outcomes,
            &mut bash_refused,
        );
        assert_eq!(outcomes, vec![local_edit.clone(), delegated_edit.clone()]);
        assert!(engine.pending_delegated_integration_check);

        // Reopen with notifiedOwner: true strips delegated_edit while keeping pending_delegated_integration_check.
        engine.record_tool_outcome_side_effects(
            "sessions",
            &json!({ "action": "plan_complete", "task_id": "t-1", "outcome": "reopen", "message": "fix edge case" }),
            &send_ok,
            "Updated plan task #1 (reopen)\n{\"notifiedOwner\":true}",
            &mut outcomes,
            &mut bash_refused,
        );
        assert_eq!(outcomes, vec![local_edit.clone()]);
        assert!(engine.pending_delegated_integration_check);

        outcomes.push(delegated_edit.clone());
        engine.record_tool_outcome_side_effects(
            "handoff",
            &json!({ "prompt": "fix build" }),
            &handoff_ok,
            "",
            &mut outcomes,
            &mut bash_refused,
        );
        assert_eq!(outcomes, vec![local_edit]);
        assert!(engine.pending_delegated_integration_check);

        // Passing bash clears pending_delegated_integration_check.
        let bash_ok = ToolOutcomeRecord {
            tool_name: "bash".to_string(),
            is_error: false,
            exit_code: Some(0),
        };
        engine.record_tool_outcome_side_effects(
            "bash",
            &json!({ "command": "cargo test" }),
            &bash_ok,
            "",
            &mut outcomes,
            &mut bash_refused,
        );
        assert!(!engine.pending_delegated_integration_check);

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn apply_inbox_hops_scopes_session_message_to_its_sender() {
        let root = std::env::temp_dir().join(format!(
            "selt-engine-hop-scope-{}",
            uuid::Uuid::new_v4().simple()
        ));
        std::fs::create_dir_all(&root).unwrap();
        let transport = ScriptedTransport::new(vec![]);
        let mut engine = make_engine(
            &root,
            None,
            Some("term-1".into()),
            Arc::new(AtomicBool::new(false)),
            transport,
        );

        let mut msg = SessionInboxMessage::new(SessionInboxKind::SessionMessage, "ping");
        msg.from_terminal_id = Some("term-2".to_string());
        msg.hop = 3;
        engine.apply_inbox_hops(std::slice::from_ref(&msg));

        assert_eq!(engine.no_progress_hops(), 3);
        assert_eq!(
            engine
                .no_progress_hops_by_target
                .get("peer:term-2")
                .copied(),
            Some(3)
        );
        assert!(
            !engine
                .no_progress_hops_by_target
                .contains_key("peer:term-3")
        );
        assert_eq!(engine.unattributed_no_progress_hops, 0);

        // Peer-attributed edit reset clears only that peer and its reopen keys, preserving others.
        let mut msg3 = SessionInboxMessage::new(SessionInboxKind::SessionMessage, "stuck");
        msg3.from_terminal_id = Some("term-3".to_string());
        msg3.hop = 4;
        engine.apply_inbox_hops(std::slice::from_ref(&msg3));
        engine
            .no_progress_hops_by_target
            .insert("plan_complete:t1".to_string(), 3);
        engine
            .reopen_owner_by_key
            .insert("plan_complete:t1".to_string(), "term-2".to_string());
        let mut peer2_edit =
            SessionInboxMessage::new(SessionInboxKind::SessionMessage, "Ready for review");
        peer2_edit.from_terminal_id = Some("term-2".to_string());
        peer2_edit.hop = 0;
        peer2_edit.touched_paths = vec!["src/wal.rs".to_string()];
        engine.apply_inbox_hops(std::slice::from_ref(&peer2_edit));
        assert!(
            !engine
                .no_progress_hops_by_target
                .contains_key("peer:term-2")
        );
        assert!(
            !engine
                .no_progress_hops_by_target
                .contains_key("plan_complete:t1")
        );
        assert_eq!(
            engine
                .no_progress_hops_by_target
                .get("peer:term-3")
                .copied(),
            Some(4)
        );

        // A human board note clears per-target attribution as well as globals.
        let human = SessionInboxMessage::new(SessionInboxKind::BoardNote, "continue");
        engine.apply_inbox_hops(std::slice::from_ref(&human));
        assert_eq!(engine.no_progress_hops(), 0);
        assert!(engine.no_progress_hops_by_target.is_empty());
        assert_eq!(engine.unattributed_no_progress_hops, 0);

        // Agent board notes are scoped to their topic, not to peer targets.
        let mut board = SessionInboxMessage::new(SessionInboxKind::BoardNote, "note");
        board.topic = Some("api-contract".to_string());
        board.from_terminal_id = Some("term-9".to_string());
        engine.apply_inbox_hops(std::slice::from_ref(&board));
        assert_eq!(
            engine
                .no_progress_hops_by_target
                .get("board:api-contract")
                .copied(),
            Some(1)
        );
        assert!(
            !engine
                .no_progress_hops_by_target
                .contains_key("peer:term-9")
        );

        // SubagentCompleted with edits (from_terminal_id=None, from_session_id=Some("bg-1"))
        // performs a full local reset just like a local edit.
        engine.set_no_progress_hops(4);
        let mut sub_done =
            SessionInboxMessage::new(SessionInboxKind::SubagentCompleted, "Subagent edited disk");
        sub_done.from_session_id = Some("bg-1".to_string());
        sub_done.touched_paths = vec!["src/lib.rs".to_string()];
        engine.apply_inbox_hops(std::slice::from_ref(&sub_done));
        assert_eq!(engine.no_progress_hops(), 0);
        assert!(engine.no_progress_hops_by_target.is_empty());
        assert_eq!(engine.unattributed_no_progress_hops, 0);

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn orchestration_tool_success_resets_no_progress_hops() {
        let root = std::env::temp_dir().join(format!(
            "selt-engine-hop-reset-{}",
            uuid::Uuid::new_v4().simple()
        ));
        std::fs::create_dir_all(&root).unwrap();
        let transport = ScriptedTransport::new(vec![]);
        let mut engine = make_engine(
            &root,
            None,
            Some("term-1".into()),
            Arc::new(AtomicBool::new(false)),
            transport,
        );
        let ok = ToolOutcomeRecord {
            tool_name: "sessions".to_string(),
            is_error: false,
            exit_code: None,
        };
        let mut outcomes = Vec::new();
        let mut bash_refused = false;

        for (name, input) in [
            ("handoff", json!({ "prompt": "work" })),
            ("sessions", json!({ "action": "plan_add", "tasks": [] })),
            ("sessions", json!({ "action": "plan_complete" })),
            (
                "sessions",
                json!({ "action": "plan_complete", "outcome": "  " }),
            ),
            (
                "sessions",
                json!({ "action": "plan_complete", "outcome": "done" }),
            ),
        ] {
            engine.set_no_progress_hops(4);
            assert_eq!(engine.unattributed_no_progress_hops, 4);
            engine.record_tool_outcome_side_effects(
                name,
                &input,
                &ok,
                "",
                &mut outcomes,
                &mut bash_refused,
            );
            assert_eq!(engine.no_progress_hops(), 0, "{name} {input}");
            assert_eq!(engine.unattributed_no_progress_hops, 0, "{name} {input}");
        }

        // Reopen does not count as completed orchestration progress.
        engine.set_no_progress_hops(4);
        engine.record_tool_outcome_side_effects(
            "sessions",
            &json!({ "action": "plan_complete", "outcome": "reopen", "message": "again" }),
            &ok,
            "Updated plan task #1 (reopen)\n{\"notifiedOwner\":true}",
            &mut outcomes,
            &mut bash_refused,
        );
        assert_eq!(engine.no_progress_hops(), 4);

        let _ = std::fs::remove_dir_all(&root);
    }
}
