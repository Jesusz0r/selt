//! Background subagent registry, validation, brief composition, permission mode
//! resolution, and host handoff reconciliation (`v0.1.80:agent-core/subagents.ts`).

pub mod claims;
pub mod protocol;

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use selt_shared::now_ms;

use selt_shared::permissions::AgentPermissionMode;
pub use selt_shared::subagent_wire::{
    MAX_SETTLED_SUBAGENT_RUNS, MAX_SUBAGENT_BRIEF_CHARS, MAX_SUBAGENT_CLAIM_PATHS,
    MAX_SUBAGENT_DEPTH, MAX_SUBAGENT_ERROR_CHARS, MAX_SUBAGENT_FILE_BYTES, MAX_SUBAGENT_INBOX_MSGS,
    MAX_SUBAGENT_MESSAGE_CHARS, MAX_SUBAGENT_RESULT_CHARS, MAX_SUBAGENT_TASK_CHARS,
    MAX_SUBAGENT_TOUCHED, SUBAGENT_CANCEL_RECORD, SUBAGENT_RESULT_PREFIX, SUBAGENT_SPAWN_RECORD,
    SubagentDecisionRead, SubagentOutcome, SubagentResultFile, SubagentResultFrame, SubagentScan,
    SubagentTaskFile, archive_subagent_result_file, clear_subagent_pre_spawn_artifacts,
    format_subagent_result_frame, is_valid_run_id, is_valid_terminal_id, normalize_claim_path,
    parse_subagent_result_frame, read_subagent_decision_file, read_subagent_result_file,
    read_subagent_result_or_settled, read_subagent_settled_file, read_subagent_task_file,
    remove_subagent_marker, scan_subagent_output, subagent_cancel_file_name, subagent_child_tid,
    subagent_commit_lock_name, subagent_decision_file_name, subagent_inbox_file_name,
    subagent_live_file_name, subagent_marker_exists, subagent_outbox_file_name,
    subagent_paths_overlap, subagent_result_file_name, subagent_settled_file_name,
    subagent_settling_file_name, subagent_task_file_name, truncate_utf8,
    write_subagent_cancel_marker, write_subagent_marker, write_subagent_task_file,
};
use serde_json::{Value, json};

use crate::catalog::parse_model_ref;
use crate::models::{EffortLevel, clamp_effort, supported_effort_levels};
use crate::providers::{ProviderId, ProviderProtocol, provider_protocol};
use crate::tool_dispatch::{SchemaType, ToolSchema};

pub fn subagent_tool_defs() -> Vec<Value> {
    vec![
        json!({
            "name": "spawn_subagent",
            "description": "Spawn a silent background subagent whose result integrates back into this turn. Use proactively—and batch multiple calls in one turn—whenever a task splits into 2+ independent workstreams (e.g. parallel code/security audits, benchmarks/tests, multi-module research, or disjoint file edits) or when broad exploration would clutter main context; skip only for trivial 1-2 file lookups/edits. Set read_only=true for research/audits (also allowed in /plan); pass paths for exclusive write claims and a complete brief (include exact shared signatures/contracts verbatim when editing shared boundaries). Results auto-deliver before settle (never poll); verify integrated changes before finishing. Use resume=<run_id> to continue or message_subagent to redirect; use handoff instead for separate visible tabs, external CLIs, or peer/Plan Board coordination.",
            "input_schema": {
                "type": "object",
                "additionalProperties": false,
                "properties": {
                    "task": { "type": "string" },
                    "read_only": { "type": "boolean" },
                    "model": { "type": "string" },
                    "effort": { "type": "string" },
                    "resume": { "type": "string" },
                    "paths": { "type": "array", "items": { "type": "string" } }
                },
                "required": ["task"]
            }
        }),
        json!({
            "name": "message_subagent",
            "description": "Send a message (answer, redirect, cancel reason) to a live subagent run_id. Errors on unknown, unadmitted, or finished runs.",
            "input_schema": {
                "type": "object",
                "additionalProperties": false,
                "properties": {
                    "run_id": { "type": "string" },
                    "text": { "type": "string" }
                },
                "required": ["run_id", "text"]
            }
        }),
    ]
}

/// Strict validation schemas matching `subagent_tool_defs()` (`additionalProperties: false`).
pub fn subagent_tool_schemas() -> BTreeMap<String, ToolSchema> {
    let mut spawn_props = BTreeMap::new();
    spawn_props.insert(
        "task".to_string(),
        ToolSchema {
            kind: SchemaType::String,
            min_length: Some(1),
            ..Default::default()
        },
    );
    spawn_props.insert(
        "read_only".to_string(),
        ToolSchema {
            kind: SchemaType::Boolean,
            ..Default::default()
        },
    );
    spawn_props.insert(
        "model".to_string(),
        ToolSchema {
            kind: SchemaType::String,
            ..Default::default()
        },
    );
    spawn_props.insert(
        "effort".to_string(),
        ToolSchema {
            kind: SchemaType::String,
            ..Default::default()
        },
    );
    spawn_props.insert(
        "resume".to_string(),
        ToolSchema {
            kind: SchemaType::String,
            ..Default::default()
        },
    );
    spawn_props.insert(
        "paths".to_string(),
        ToolSchema {
            kind: SchemaType::Array,
            items: Some(Box::new(ToolSchema {
                kind: SchemaType::String,
                ..Default::default()
            })),
            ..Default::default()
        },
    );
    let spawn_schema = ToolSchema {
        kind: SchemaType::Object,
        additional_properties: Some(false),
        required: vec!["task".to_string()],
        properties: spawn_props,
        ..Default::default()
    };

    let mut msg_props = BTreeMap::new();
    msg_props.insert(
        "run_id".to_string(),
        ToolSchema {
            kind: SchemaType::String,
            min_length: Some(1),
            ..Default::default()
        },
    );
    msg_props.insert(
        "text".to_string(),
        ToolSchema {
            kind: SchemaType::String,
            min_length: Some(1),
            ..Default::default()
        },
    );
    let msg_schema = ToolSchema {
        kind: SchemaType::Object,
        additional_properties: Some(false),
        required: vec!["run_id".to_string(), "text".to_string()],
        properties: msg_props,
        ..Default::default()
    };

    BTreeMap::from([
        ("spawn_subagent".to_string(), spawn_schema),
        ("message_subagent".to_string(), msg_schema),
    ])
}

/// Children never receive `spawn_subagent` (max depth 1); worldline candidates omit `spawn_subagent`.
pub fn visible_subagent_tools(
    depth: u32,
    read_only: bool,
    worldline_candidate: bool,
) -> Vec<Value> {
    if depth >= MAX_SUBAGENT_DEPTH || read_only {
        return Vec::new();
    }
    let defs = subagent_tool_defs();
    if worldline_candidate {
        defs.into_iter()
            .filter(|t| t.get("name").and_then(Value::as_str) != Some("spawn_subagent"))
            .collect()
    } else {
        defs
    }
}

pub fn resolve_subagent_permission_mode(
    task_mode: AgentPermissionMode,
    approve_env: Option<&str>,
) -> AgentPermissionMode {
    if task_mode == AgentPermissionMode::Always {
        if approve_env == Some("all") {
            AgentPermissionMode::Always
        } else {
            AgentPermissionMode::Ask
        }
    } else {
        task_mode
    }
}

pub fn permission_mode_str(mode: AgentPermissionMode) -> &'static str {
    mode.as_str()
}

pub fn parse_permission_mode(raw: &str) -> Option<AgentPermissionMode> {
    AgentPermissionMode::parse(raw)
}

pub fn protocol_str(protocol: ProviderProtocol) -> &'static str {
    match protocol {
        ProviderProtocol::AnthropicMessages => "anthropic-messages",
        ProviderProtocol::OpenAiCompletions => "openai-completions",
        ProviderProtocol::OpenAiCodexResponses => "openai-codex-responses",
        ProviderProtocol::OpenAiResponses => "openai-responses",
        ProviderProtocol::GoogleGenerate => "google-generate",
    }
}

pub fn parse_protocol_str(raw: &str) -> Option<ProviderProtocol> {
    match raw.trim() {
        "anthropic-messages" => Some(ProviderProtocol::AnthropicMessages),
        "openai-completions" => Some(ProviderProtocol::OpenAiCompletions),
        "openai-codex-responses" => Some(ProviderProtocol::OpenAiCodexResponses),
        "openai-responses" => Some(ProviderProtocol::OpenAiResponses),
        "google-generate" => Some(ProviderProtocol::GoogleGenerate),
        _ => None,
    }
}

pub fn format_subagent_brief(task: &str, sibling_paths: &[String]) -> String {
    if task.len() >= MAX_SUBAGENT_BRIEF_CHARS {
        return task.to_string();
    }
    let unique: BTreeSet<String> = sibling_paths
        .iter()
        .map(|p| p.trim().to_string())
        .filter(|p| !p.is_empty())
        .collect();
    if unique.is_empty() {
        return task.to_string();
    }
    let all: Vec<String> = unique.into_iter().collect();
    let header = "Sibling path claims (do not edit these files; a sibling run owns them):";
    let mut shown = all.len().min(20);
    loop {
        let mut lines = vec![String::new(), header.to_string()];
        for p in &all[..shown] {
            lines.push(format!("- `{p}`"));
        }
        let hidden = all.len().saturating_sub(shown);
        if hidden > 0 {
            lines.push(format!("- (+{hidden} more)"));
        }
        let candidate = format!("{task}\n{}", lines.join("\n"));
        if candidate.len() <= MAX_SUBAGENT_BRIEF_CHARS || shown == 0 {
            return if candidate.len() <= MAX_SUBAGENT_BRIEF_CHARS {
                candidate
            } else {
                task.to_string()
            };
        }
        shown -= 1;
    }
}

pub const RESUMED_SUBAGENT_HEADER_PREFIX: &str = "Resumed from previous subagent run ";

pub fn format_resumed_subagent_brief(base_brief: &str, previous: &SubagentRun) -> String {
    const MIN_RESUMED_SECTION_CHARS: usize = 128;
    const MAX_PRIOR_TASK_CHARS: usize = 600;
    const MAX_PRIOR_BODY_CHARS: usize = 6_000;
    const MAX_SHOWN_TOUCHED: usize = 20;

    let sep = "\n\n";
    let base_chars = base_brief.chars().count();
    let avail = MAX_SUBAGENT_BRIEF_CHARS
        .saturating_sub(base_chars)
        .saturating_sub(sep.len());
    if avail < MIN_RESUMED_SECTION_CHARS {
        return base_brief.to_string();
    }

    let mut lines = vec![format!(
        "{RESUMED_SUBAGENT_HEADER_PREFIX}{} ({}):",
        previous.id,
        previous.state.as_str()
    )];
    let prev_task = previous.task.trim();
    if !prev_task.is_empty() {
        let task_excerpt: String = prev_task.chars().take(MAX_PRIOR_TASK_CHARS).collect();
        lines.push(format!("Previous task: {task_excerpt}"));
    }
    if !previous.touched.is_empty() {
        let shown = previous.touched.len().min(MAX_SHOWN_TOUCHED);
        let mut touched_line = format!(
            "Previous touched files: {}",
            previous.touched[..shown].join(", ")
        );
        let hidden = previous.touched.len().saturating_sub(shown);
        if hidden > 0 {
            touched_line.push_str(&format!(" (+{hidden} more)"));
        }
        lines.push(touched_line);
    }

    let body = previous
        .result
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .or_else(|| {
            previous
                .error
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
        });
    if let Some(body) = body {
        let prefix_len: usize = lines.iter().map(|l| l.chars().count() + 1).sum();
        let label = "Previous output:\n";
        let body_budget = avail
            .saturating_sub(prefix_len)
            .saturating_sub(label.chars().count())
            .min(MAX_PRIOR_BODY_CHARS);
        if body_budget >= 32 {
            let excerpt: String = body.chars().take(body_budget).collect();
            lines.push(format!("{label}{excerpt}"));
        }
    }

    let mut section = lines.join("\n");
    if section.chars().count() > avail {
        section = section.chars().take(avail).collect();
        section = section.trim_end().to_string();
    }
    if section.is_empty() {
        return base_brief.to_string();
    }
    format!("{base_brief}{sep}{section}")
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SubagentRunState {
    Active,
    Settled,
    Failed,
    Killed,
}

impl SubagentRunState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Active => "active",
            Self::Settled => "settled",
            Self::Failed => "failed",
            Self::Killed => "killed",
        }
    }
}

#[derive(Debug, Clone)]
pub struct SubagentParent {
    pub provider: ProviderId,
    pub model: String,
    pub protocol: ProviderProtocol,
    pub effort: EffortLevel,
    pub permission_mode: AgentPermissionMode,
    pub depth: u32,
}

#[derive(Debug, Clone, Default)]
pub struct SubagentSpawnRequest {
    pub task: String,
    pub read_only: Option<Value>,
    pub model: Option<String>,
    pub effort: Option<String>,
    pub paths: Option<Value>,
    pub resume: Option<Value>,
    pub user_requested: Option<Value>,
}

#[derive(Debug, Clone)]
pub struct SubagentRun {
    pub id: String,
    pub task: String,
    pub resume_run_id: Option<String>,
    pub user_requested: bool,
    pub provider: ProviderId,
    pub model: String,
    pub protocol: ProviderProtocol,
    pub effort: EffortLevel,
    pub permission_mode: AgentPermissionMode,
    pub read_only: bool,
    pub depth: u32,
    pub paths: Vec<String>,
    pub state: SubagentRunState,
    pub inbox: Vec<String>,
    pub result: Option<String>,
    pub error: Option<String>,
    pub flags: Vec<String>,
    pub result_delivered: bool,
    pub usage: Option<selt_shared::usage::UsageTotals>,
    pub touched: Vec<String>,
    pub created_at: u64,
}

pub struct SubagentRegistry {
    runs: Vec<SubagentRun>,
    next_id: u64,
}

impl Default for SubagentRegistry {
    fn default() -> Self {
        Self::new()
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DelegatedDefaults {
    pub model: Option<(ProviderId, String)>,
    pub effort: Option<EffortLevel>,
}

impl SubagentRegistry {
    pub fn new() -> Self {
        Self {
            runs: Vec::new(),
            next_id: 1,
        }
    }

    pub fn active_runs(&self) -> Vec<&SubagentRun> {
        self.runs
            .iter()
            .filter(|r| r.state == SubagentRunState::Active)
            .collect()
    }

    /// Returns all subagent run IDs registered by this session (active or settled).
    pub fn known_run_ids(&self) -> Vec<String> {
        self.runs.iter().map(|r| r.id.clone()).collect()
    }

    pub fn get(&self, run_id: &str) -> Option<&SubagentRun> {
        self.runs.iter().find(|r| r.id == run_id)
    }

    pub fn spawn<F>(
        &mut self,
        req: SubagentSpawnRequest,
        parent: &SubagentParent,
        auth_check: F,
    ) -> Result<SubagentRun, String>
    where
        F: FnOnce(ProviderId) -> Result<(), String>,
    {
        self.spawn_with_defaults(req, parent, &DelegatedDefaults::default(), auth_check)
    }

    pub fn spawn_with_defaults<F>(
        &mut self,
        req: SubagentSpawnRequest,
        parent: &SubagentParent,
        defaults: &DelegatedDefaults,
        auth_check: F,
    ) -> Result<SubagentRun, String>
    where
        F: FnOnce(ProviderId) -> Result<(), String>,
    {
        if parent.depth >= MAX_SUBAGENT_DEPTH {
            return Err("nested subagents are disabled (max depth 1)".to_string());
        }
        let task = req.task.trim().to_string();
        if task.is_empty() {
            return Err("spawn_subagent task must not be empty".to_string());
        }
        if task.chars().count() > MAX_SUBAGENT_TASK_CHARS {
            return Err(format!(
                "spawn_subagent task exceeds {MAX_SUBAGENT_TASK_CHARS} chars"
            ));
        }

        let user_requested = match req.user_requested {
            None | Some(Value::Null) => false,
            Some(Value::Bool(b)) => b,
            Some(_) => return Err("spawn_subagent user_requested must be a boolean".to_string()),
        };

        let mut read_only = match req.read_only {
            None | Some(Value::Null) => false,
            Some(Value::Bool(b)) => b,
            Some(_) => return Err("spawn_subagent read_only must be a boolean".to_string()),
        };

        let resume_run_id = match req.resume {
            None | Some(Value::Null) => None,
            Some(Value::String(s)) => {
                let r = s.trim().to_string();
                if !is_valid_run_id(&r) {
                    return Err("spawn_subagent resume must be a run id".to_string());
                }
                let prev = self
                    .get(&r)
                    .ok_or_else(|| format!("unknown subagent run for resume: {r}"))?;
                if prev.state != SubagentRunState::Settled {
                    return Err(format!(
                        "cannot resume subagent run {r} (state: {})",
                        prev.state.as_str()
                    ));
                }
                if prev.read_only {
                    read_only = true;
                }
                Some(r)
            }
            Some(_) => return Err("spawn_subagent resume must be a run id".to_string()),
        };

        let paths = match req.paths {
            None | Some(Value::Null) => Vec::new(),
            Some(Value::Array(arr)) => {
                if arr.len() > MAX_SUBAGENT_CLAIM_PATHS {
                    return Err(format!(
                        "spawn_subagent claims at most {MAX_SUBAGENT_CLAIM_PATHS} paths"
                    ));
                }
                let mut out = Vec::with_capacity(arr.len());
                for item in arr {
                    let Some(s) = item.as_str() else {
                        return Err("spawn_subagent paths must be strings".to_string());
                    };
                    out.push(normalize_claim_path(s)?);
                }
                out
            }
            Some(_) => return Err("spawn_subagent paths must be an array".to_string()),
        };

        let (provider, model) = match req
            .model
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            None => match &defaults.model {
                Some((prov, model)) if *prov == parent.provider => (*prov, model.clone()),
                Some((prov, model)) if auth_check(*prov).is_ok() => (*prov, model.clone()),
                _ => (parent.provider, parent.model.clone()),
            },
            Some(raw) => {
                if raw.starts_with('/') {
                    return Err("spawn_subagent model must be provider/id or a bare id".to_string());
                }
                if let Some((prov_part, _)) = raw.split_once('/')
                    && ProviderId::from_id(prov_part).is_none()
                {
                    return Err(format!("unsupported provider: {prov_part}"));
                }
                let has_slash = raw.contains('/');
                let parsed = if has_slash {
                    parse_model_ref(raw, None)
                } else {
                    parse_model_ref(raw, Some(parent.provider))
                };
                let (prov, model) = parsed.ok_or_else(|| format!("unknown model: {raw}"))?;
                auth_check(prov)?;
                (prov, model)
            }
        };

        let protocol = if provider == parent.provider && model == parent.model {
            parent.protocol
        } else {
            provider_protocol(provider, &model, None)
        };

        let supported = supported_effort_levels(provider, &model, protocol, None);
        let effort = match req
            .effort
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            None => {
                let desired = defaults.effort.unwrap_or(if read_only {
                    EffortLevel::Medium
                } else {
                    parent.effort
                });
                clamp_effort(desired, &supported).0
            }
            Some(raw) => {
                let parsed =
                    EffortLevel::parse(raw).ok_or_else(|| format!("unsupported effort: {raw}"))?;
                clamp_effort(parsed, &supported).0
            }
        };

        let active = self.active_runs();
        for other in active {
            for p in &paths {
                if let Some(hit) = other.paths.iter().find(|q| subagent_paths_overlap(p, q)) {
                    return Err(format!(
                        "paths overlap running subagent {} ({hit})",
                        other.id
                    ));
                }
            }
        }

        let run = SubagentRun {
            id: format!("bg-{}", self.next_id),
            task,
            resume_run_id,
            user_requested,
            provider,
            model,
            protocol,
            effort,
            permission_mode: parent.permission_mode,
            read_only,
            depth: parent.depth + 1,
            paths,
            state: SubagentRunState::Active,
            inbox: Vec::new(),
            result: None,
            error: None,
            flags: Vec::new(),
            result_delivered: false,
            usage: None,
            touched: Vec::new(),
            created_at: now_ms(),
        };
        self.next_id += 1;
        self.runs.push(run.clone());
        Ok(run)
    }

    pub fn settle_run(
        &mut self,
        run_id: &str,
        result: &str,
        outcome: SubagentOutcome,
        error: Option<&str>,
    ) -> Result<SubagentRun, String> {
        self.settle_run_with_details(run_id, result, outcome, error, None, Vec::new())
    }

    pub fn settle_run_with_details(
        &mut self,
        run_id: &str,
        result: &str,
        outcome: SubagentOutcome,
        error: Option<&str>,
        usage: Option<selt_shared::usage::UsageTotals>,
        touched: Vec<String>,
    ) -> Result<SubagentRun, String> {
        let pos = self
            .runs
            .iter()
            .position(|r| r.id == run_id)
            .ok_or_else(|| format!("unknown subagent run: {run_id}"))?;
        if self.runs[pos].state != SubagentRunState::Active {
            return Err(format!(
                "subagent run {run_id} is already {}",
                self.runs[pos].state.as_str()
            ));
        }

        let mut run = self.runs.remove(pos);
        let bounded = truncate_utf8(result, MAX_SUBAGENT_RESULT_CHARS);
        let scanned = scan_subagent_output(&bounded);
        run.state = match outcome {
            SubagentOutcome::Settled => SubagentRunState::Settled,
            SubagentOutcome::Failed => SubagentRunState::Failed,
            SubagentOutcome::Killed => SubagentRunState::Killed,
        };
        run.result = Some(scanned.text);
        run.flags = scanned.flags;
        run.usage = usage;
        run.touched = touched;
        run.error = if outcome == SubagentOutcome::Settled {
            None
        } else {
            error
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(|s| truncate_utf8(s, MAX_SUBAGENT_ERROR_CHARS))
        };
        run.result_delivered = false;
        self.runs.push(run.clone());
        self.evict_settled_runs();
        Ok(run)
    }

    fn evict_settled_runs(&mut self) {
        let settled_count = self
            .runs
            .iter()
            .filter(|r| r.state != SubagentRunState::Active)
            .count();
        let excess = settled_count.saturating_sub(MAX_SETTLED_SUBAGENT_RUNS);
        if excess == 0 {
            return;
        }
        let mut candidates: Vec<usize> = self
            .runs
            .iter()
            .enumerate()
            .filter_map(|(idx, r)| {
                (r.state != SubagentRunState::Active && r.result_delivered).then_some(idx)
            })
            .collect();
        if candidates.len() < excess {
            candidates.extend(self.runs.iter().enumerate().filter_map(|(idx, r)| {
                (r.state != SubagentRunState::Active && !r.result_delivered).then_some(idx)
            }));
        }
        let mut to_remove: Vec<usize> = candidates.into_iter().take(excess).collect();
        to_remove.sort_unstable();
        for idx in to_remove.into_iter().rev() {
            self.runs.remove(idx);
        }
    }

    pub fn validate_message(&self, run_id: &str, text: &str) -> Result<String, String> {
        let run = self
            .get(run_id)
            .ok_or_else(|| format!("unknown subagent run: {run_id}"))?;
        if run.state != SubagentRunState::Active {
            return Err(finished_message_error(run));
        }
        let clean = text.trim();
        if clean.is_empty() {
            return Err("message_subagent text must not be empty".to_string());
        }
        if clean.chars().count() > MAX_SUBAGENT_MESSAGE_CHARS {
            return Err(format!(
                "message_subagent text exceeds {MAX_SUBAGENT_MESSAGE_CHARS} chars"
            ));
        }
        if run.inbox.len() >= MAX_SUBAGENT_INBOX_MSGS {
            return Err(format!(
                "subagent run {run_id} inbox is full ({MAX_SUBAGENT_INBOX_MSGS} messages)"
            ));
        }
        Ok(clean.to_string())
    }

    pub fn record_message(&mut self, run_id: &str, text: &str) -> Result<(), String> {
        let clean = self.validate_message(run_id, text)?;
        let run = self
            .runs
            .iter_mut()
            .find(|r| r.id == run_id)
            .ok_or_else(|| format!("unknown subagent run: {run_id}"))?;
        run.inbox.push(clean);
        Ok(())
    }

    pub fn mark_result_delivered(&mut self, run_id: &str) {
        if let Some(run) = self.runs.iter_mut().find(|r| r.id == run_id) {
            run.result_delivered = true;
        }
    }

    pub fn has_undelivered_results(&self) -> bool {
        self.runs
            .iter()
            .any(|r| r.state != SubagentRunState::Active && !r.result_delivered)
    }

    pub fn take_undelivered_results(&mut self) -> Vec<SubagentRun> {
        let mut out = Vec::new();
        for run in &mut self.runs {
            if run.state != SubagentRunState::Active && !run.result_delivered {
                run.result_delivered = true;
                out.push(run.clone());
            }
        }
        out
    }
}

pub(crate) fn format_finished_message_error(
    run_id: &str,
    outcome: &str,
    result: Option<&str>,
    error: Option<&str>,
) -> String {
    const FINISHED_EXCERPT_CHARS: usize = 1_200;
    let guidance = format!(
        "\nDo not call message_subagent again on this finished run. To continue with follow-up work in the same subagent context, call spawn_subagent(resume=\"{run_id}\", task=\"...\")."
    );
    let label = format!("subagent run {run_id} is already {outcome}");
    if let Some(excerpt) = result.map(str::trim).filter(|s| !s.is_empty()) {
        let short: String = excerpt.chars().take(FINISHED_EXCERPT_CHARS).collect();
        return format!("{label} with result: {short}{guidance}");
    }
    if let Some(err) = error.map(str::trim).filter(|s| !s.is_empty()) {
        let short: String = err.chars().take(FINISHED_EXCERPT_CHARS).collect();
        return format!("{label} with error: {short}{guidance}");
    }
    format!("{label} with an empty result{guidance}")
}

pub(crate) fn finished_message_error(run: &SubagentRun) -> String {
    format_finished_message_error(
        &run.id,
        run.state.as_str(),
        run.result.as_deref(),
        run.error.as_deref(),
    )
}

pub fn reconcile_subagent_runs(
    events_dir: &Path,
    parent_tid: &str,
    registry: &mut SubagentRegistry,
) -> Vec<SubagentRun> {
    let active_ids: Vec<String> = registry
        .active_runs()
        .iter()
        .map(|r| r.id.clone())
        .collect();
    let mut settled = Vec::new();
    for run_id in active_ids {
        // Atomically claim single-winner ownership via `rename(result.json -> settled.json)`
        // before reading so `poll_pending_async_subagent_wakeups` cannot double-deliver.
        if !archive_subagent_result_file(events_dir, parent_tid, &run_id) {
            continue;
        }
        let Ok(Some(file)) = read_subagent_settled_file(events_dir, parent_tid, &run_id) else {
            continue;
        };
        if let Ok(done) = registry.settle_run_with_details(
            &run_id,
            &file.result,
            file.outcome,
            file.error.as_deref(),
            file.usage,
            file.touched,
        ) {
            settled.push(done);
        }
    }
    settled
}

pub fn consume_subagent_result_file(events_dir: &Path, parent_tid: &str, run_id: &str) {
    // Preserve `.settled.json`, `.task.json`, `.trace.jsonl`, and `<child_tid>.jsonl` so
    // TUI and Desktop inspectors can still view finished runs until terminal close.
    let _ = archive_subagent_result_file(events_dir, parent_tid, run_id);
    for marker in [
        subagent_inbox_file_name(parent_tid, run_id),
        subagent_outbox_file_name(parent_tid, run_id),
        subagent_live_file_name(parent_tid, run_id),
        subagent_cancel_file_name(parent_tid, run_id),
        subagent_settling_file_name(parent_tid, run_id),
        subagent_decision_file_name(parent_tid, run_id),
        subagent_commit_lock_name(parent_tid, run_id),
    ] {
        remove_subagent_marker(events_dir, marker.as_deref());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_parent() -> SubagentParent {
        SubagentParent {
            provider: ProviderId::OpenAiCodex,
            model: "gpt-6.3-astra".to_string(),
            protocol: ProviderProtocol::OpenAiCodexResponses,
            effort: EffortLevel::High,
            permission_mode: AgentPermissionMode::Ask,
            depth: 0,
        }
    }

    fn base_req(model: Option<&str>, effort: Option<&str>) -> SubagentSpawnRequest {
        SubagentSpawnRequest {
            task: "inspect repo".to_string(),
            read_only: Some(json!(true)),
            model: model.map(ToString::to_string),
            effort: effort.map(ToString::to_string),
            paths: None,
            resume: None,
            user_requested: None,
        }
    }

    #[test]
    fn spawn_with_defaults_applies_precedence_and_auth_fallback() {
        let parent = sample_parent();
        let mut reg = SubagentRegistry::new();

        // 1) No defaults, no override -> inherits parent model; read_only effort stays Medium.
        let r1 = reg
            .spawn_with_defaults(
                base_req(None, None),
                &parent,
                &DelegatedDefaults::default(),
                |_| Ok(()),
            )
            .unwrap();
        assert_eq!(r1.provider, ProviderId::OpenAiCodex);
        assert_eq!(r1.model, "gpt-6.3-astra");
        assert_eq!(r1.effort, EffortLevel::Medium);

        // 2) Configured defaults win when no explicit override is passed.
        let defaults = DelegatedDefaults {
            model: Some((ProviderId::OpenRouter, "meta/muse-ember-1.1".to_string())),
            effort: Some(EffortLevel::Low),
        };
        let r2 = reg
            .spawn_with_defaults(base_req(None, None), &parent, &defaults, |_| Ok(()))
            .unwrap();
        assert_eq!(r2.provider, ProviderId::OpenRouter);
        assert_eq!(r2.model, "meta/muse-ember-1.1");
        assert_eq!(r2.effort, EffortLevel::Low);

        // 3) Explicit override wins over configured defaults.
        let r3 = reg
            .spawn_with_defaults(
                base_req(Some("anthropic/claude-sonnet-5-5"), Some("high")),
                &parent,
                &defaults,
                |_| Ok(()),
            )
            .unwrap();
        assert_eq!(r3.provider, ProviderId::Anthropic);
        assert_eq!(r3.model, "claude-sonnet-5-5");
        assert_eq!(r3.effort, EffortLevel::High);

        // 4) Unauthenticated configured default falls back to parent cleanly.
        let r4 = reg
            .spawn_with_defaults(base_req(None, None), &parent, &defaults, |_| {
                Err("no credentials".to_string())
            })
            .unwrap();
        assert_eq!(r4.provider, ProviderId::OpenAiCodex);
        assert_eq!(r4.model, "gpt-6.3-astra");
        assert_eq!(r4.effort, EffortLevel::Low);
    }

    #[test]
    fn reconcile_subagent_runs_removes_result_file_and_keeps_outbox_until_consumed() {
        use crate::subagents::protocol::append_subagent_outbox_message;
        use selt_shared::subagent_wire::{
            SUBAGENT_RESULT_VERSION, append_subagent_trace_event, subagent_trace_file_name,
            write_subagent_result_file,
        };

        let dir = std::env::temp_dir().join(format!(
            "selt-reconcile-consume-{}",
            uuid::Uuid::new_v4().simple()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let tid = "term-reconcile";
        let parent = sample_parent();
        let mut reg = SubagentRegistry::new();
        let run = reg
            .spawn_with_defaults(
                base_req(None, None),
                &parent,
                &DelegatedDefaults::default(),
                |_| Ok(()),
            )
            .unwrap();

        append_subagent_outbox_message(&dir, tid, &run.id, "working step 1").unwrap();
        append_subagent_trace_event(&dir, tid, &run.id, "assistant", None, "final trace", None);
        let res = SubagentResultFile {
            version: SUBAGENT_RESULT_VERSION,
            run_id: run.id.clone(),
            outcome: SubagentOutcome::Settled,
            result: "done".into(),
            error: None,
            flags: Vec::new(),
            touched: Vec::new(),
            settled_at: now_ms(),
            usage: None,
        };
        write_subagent_result_file(&dir, tid, &res).unwrap();
        let result_path = dir.join(subagent_result_file_name(tid, &run.id).unwrap());
        let settled_path = dir.join(subagent_settled_file_name(tid, &run.id).unwrap());
        let trace_path = dir.join(subagent_trace_file_name(tid, &run.id).unwrap());
        let outbox_path = dir.join(subagent_outbox_file_name(tid, &run.id).unwrap());
        assert!(result_path.exists());
        assert!(outbox_path.exists());
        assert!(trace_path.exists());

        let settled = reconcile_subagent_runs(&dir, tid, &mut reg);
        assert_eq!(settled.len(), 1);
        assert!(!result_path.exists());
        assert!(settled_path.exists());
        assert!(outbox_path.exists());
        assert!(reg.has_undelivered_results());

        consume_subagent_result_file(&dir, tid, &run.id);
        assert!(!outbox_path.exists());
        assert!(
            settled_path.exists(),
            "settled.json must remain inspectable"
        );
        assert!(trace_path.exists(), "trace.jsonl must remain inspectable");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn format_resumed_subagent_brief_preserves_prior_result_within_cap() {
        let parent = sample_parent();
        let mut reg = SubagentRegistry::new();
        let run = reg
            .spawn_with_defaults(
                base_req(None, None),
                &parent,
                &DelegatedDefaults::default(),
                |_| Ok(()),
            )
            .unwrap();
        let settled = reg
            .settle_run_with_details(
                &run.id,
                "4 P1 findings:\n1. Empty ETag stuck\n2. Quota leak",
                SubagentOutcome::Settled,
                None,
                None,
                vec!["internal/api/file_delivery.go".to_string()],
            )
            .unwrap();

        let brief = format_resumed_subagent_brief("Report your 4 P1 findings", &settled);
        assert!(brief.starts_with(
            "Report your 4 P1 findings\n\nResumed from previous subagent run bg-1 (settled):"
        ));
        assert!(brief.contains("Empty ETag stuck"));
        assert!(brief.contains("internal/api/file_delivery.go"));
        assert!(brief.chars().count() <= MAX_SUBAGENT_BRIEF_CHARS);

        // Long prior results stay bounded within MAX_SUBAGENT_BRIEF_CHARS (UTF-8 safe).
        let mut big = settled;
        big.result = Some("é".repeat(MAX_SUBAGENT_BRIEF_CHARS * 2));
        let bounded = format_resumed_subagent_brief("Continue", &big);
        assert!(bounded.chars().count() <= MAX_SUBAGENT_BRIEF_CHARS);
    }

    #[test]
    fn finished_message_error_includes_result_and_resume_guidance() {
        let parent = sample_parent();
        let mut reg = SubagentRegistry::new();
        let run = reg
            .spawn_with_defaults(
                base_req(None, None),
                &parent,
                &DelegatedDefaults::default(),
                |_| Ok(()),
            )
            .unwrap();
        let settled = reg
            .settle_run(&run.id, "final answer", SubagentOutcome::Settled, None)
            .unwrap();
        let err = finished_message_error(&settled);
        assert!(
            err.contains("is already settled with result: final answer"),
            "{err}"
        );
        assert!(err.contains("Do not call message_subagent again"), "{err}");
        assert!(
            err.contains(&format!(
                "spawn_subagent(resume=\"{}\", task=\"...\")",
                run.id
            )),
            "{err}"
        );
        let validate_err = reg.validate_message(&run.id, "hello").unwrap_err();
        assert!(
            validate_err.contains("spawn_subagent(resume="),
            "{validate_err}"
        );
    }
}
