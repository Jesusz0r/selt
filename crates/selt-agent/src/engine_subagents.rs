//! Engine helpers for prompt-mentioned MCP server connection and subagent tool dispatch
//! (`spawn_subagent`, `message_subagent`, child inbox/outbox polling).

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use crate::auth::{AuthStore, default_auth_path};
use crate::engine::AgentConfig;
use crate::mcp::client::McpSession;
use crate::mcp::command::mcp_servers_named_in;
use crate::mcp::config::load_mcp_configs;
use crate::mcp::tools::{McpClientTool, mcp_tool_needs_approval, mcp_tool_target};
use crate::session::{MessageRole, ReplayContent, ReplayMessage, StoredSessionRecord};
use crate::subagents::claims::subagent_unconfined_tool_block;
use crate::subagents::protocol::{
    append_subagent_inbox_message, append_subagent_outbox_message, read_subagent_inbox,
    rewind_subagent_inbox_message,
};
use crate::subagents::{
    SubagentDecisionRead, SubagentOutcome, SubagentParent, SubagentRegistry, SubagentRunState,
    SubagentSpawnRequest, SubagentTaskFile, consume_subagent_result_file, format_subagent_brief,
    permission_mode_str, protocol_str, read_subagent_decision_file, read_subagent_result_file,
    reconcile_subagent_runs, subagent_cancel_file_name, subagent_live_file_name,
    subagent_marker_exists, subagent_settling_file_name, write_subagent_marker,
    write_subagent_task_file,
};
use crate::tool_dispatch::decode_tool_call_arguments;
use crate::tools::ToolExecResult;

const DEFAULT_ADMISSION_TIMEOUT_MS: u64 = 25_000;

pub(crate) fn connect_prompt_mcp_servers(
    config: &AgentConfig,
    mcp_session: &mut McpSession,
    prompt: &str,
) {
    let mut configs = config
        .mcp_config_path
        .as_deref()
        .map(|p| load_mcp_configs(p, config.allow_loopback_mcp))
        .unwrap_or_default();
    let mut seen: BTreeSet<String> = configs.iter().map(|c| c.name.clone()).collect();
    for c in load_mcp_configs(&config.cwd.join(".mcp.json"), config.allow_loopback_mcp) {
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
        mcp_session.connect_with_auth(
            &selected,
            &config.cwd,
            config.allow_loopback_mcp,
            config.mcp_auth_path.as_deref(),
        );
    }
}

fn wait_for_decision(
    events_dir: &Path,
    parent_tid: &str,
    run_id: &str,
    created_at: u64,
    timeout_ms: u64,
    cancel: &AtomicBool,
) -> Result<(), (String, bool)> {
    let deadline = Instant::now() + Duration::from_millis(timeout_ms);
    while Instant::now() < deadline {
        if cancel.load(Ordering::Relaxed) {
            return Err(("interrupted by user; subagent not started".into(), true));
        }
        match read_subagent_decision_file(events_dir, parent_tid, run_id, Some(created_at)) {
            SubagentDecisionRead::Admitted => return Ok(()),
            SubagentDecisionRead::Rejected(e) => return Err((e, false)),
            SubagentDecisionRead::Invalid(e) => return Err((e, false)),
            SubagentDecisionRead::Missing | SubagentDecisionRead::Stale => {
                std::thread::sleep(Duration::from_millis(30));
            }
        }
    }
    Err(("timed out waiting for subagent admission".into(), true))
}

pub(crate) fn execute_spawn_subagent(
    config: &AgentConfig,
    registry: &mut SubagentRegistry,
    raw_input: &Value,
) -> ToolExecResult {
    if config.plan_mode {
        return ToolExecResult::refused(
            "error: /plan mode permits read-only tools only; 'spawn_subagent' was refused",
        );
    }
    if config.read_only {
        return ToolExecResult::refused("error: read-only mode refuses 'spawn_subagent'");
    }
    if config.worldline_candidate {
        return ToolExecResult::refused(
            "error: spawn_subagent is disabled in worldline candidates",
        );
    }
    let (Some(events_dir), Some(tid)) = (
        config.subagent.events_dir.as_deref(),
        config.subagent.terminal_id.as_deref(),
    ) else {
        return ToolExecResult::refused("error: spawn_subagent requires an events directory");
    };

    reconcile_subagent_runs(events_dir, tid, registry);

    let req = SubagentSpawnRequest {
        task: raw_input
            .get("task")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string(),
        read_only: raw_input.get("read_only").cloned(),
        model: raw_input
            .get("model")
            .and_then(Value::as_str)
            .map(ToString::to_string),
        effort: raw_input
            .get("effort")
            .and_then(Value::as_str)
            .map(ToString::to_string),
        paths: raw_input.get("paths").cloned(),
        resume: raw_input.get("resume").cloned(),
        user_requested: raw_input.get("user_requested").cloned(),
    };
    let parent = SubagentParent {
        provider: config.provider,
        model: config.model.clone(),
        protocol: config
            .catalog_hints
            .resolve_protocol(config.provider, &config.model),
        permission_mode: config.permission_mode,
        depth: config.subagent.depth,
    };

    let run = match registry.spawn(req, &parent, |target_provider| {
        if target_provider == config.provider {
            return Ok(());
        }
        let Some(auth_path) = default_auth_path() else {
            return Ok(());
        };
        let store = AuthStore::new(auth_path);
        store
            .resolve_or_refresh_credential(target_provider, |k| std::env::var(k).ok(), false)
            .map(|_| ())
            .map_err(|_| {
                format!(
                    "no credentials configured for subagent provider '{}'",
                    target_provider.as_str()
                )
            })
    }) {
        Ok(r) => r,
        Err(e) => return ToolExecResult::refused(format!("error: {e}")),
    };
    if config.cancel.load(Ordering::Relaxed) {
        let _ = registry.settle_run(
            &run.id,
            "interrupted before host handoff",
            SubagentOutcome::Failed,
            Some("interrupted before host handoff"),
        );
        return ToolExecResult::refused("(interrupted by user; subagent not started)");
    }

    let sibling_paths: Vec<String> = registry
        .active_runs()
        .into_iter()
        .filter(|r| r.id != run.id)
        .flat_map(|r| r.paths.iter().cloned())
        .collect();
    let brief = format_subagent_brief(&run.task, &sibling_paths);
    let task_file = SubagentTaskFile {
        version: selt_shared::subagent_wire::SUBAGENT_TASK_VERSION,
        run_id: run.id.clone(),
        task: run.task.clone(),
        brief,
        resume_run_id: run.resume_run_id.clone(),
        provider: run.provider.as_str().to_string(),
        model: run.model.clone(),
        protocol: protocol_str(run.protocol).to_string(),
        effort: run.effort.as_str().to_string(),
        paths: run.paths.clone(),
        permission_mode: permission_mode_str(run.permission_mode).to_string(),
        read_only: run.read_only,
        parent_terminal_id: tid.to_string(),
        cwd: config.cwd.to_string_lossy().into_owned(),
        depth: run.depth,
        user_requested: run.user_requested,
        created_at: run.created_at,
    };
    let task_name = match write_subagent_task_file(events_dir, &task_file) {
        Ok(n) => n,
        Err(e) => {
            let _ = registry.settle_run(&run.id, &e, SubagentOutcome::Failed, Some(&e));
            return ToolExecResult::refused(format!("error: {e}"));
        }
    };
    config
        .sidecar
        .emit_subagent_spawn(&run.id, &task_name, run.user_requested);

    let timeout_ms = config
        .subagent
        .admission_timeout_ms
        .unwrap_or(DEFAULT_ADMISSION_TIMEOUT_MS);
    match wait_for_decision(
        events_dir,
        tid,
        &run.id,
        run.created_at,
        timeout_ms,
        &config.cancel,
    ) {
        Ok(()) => ToolExecResult::ok(json!({ "runId": run.id }).to_string()),
        Err((err, should_cancel)) => {
            if should_cancel {
                let _ = write_subagent_marker(
                    events_dir,
                    subagent_cancel_file_name(tid, &run.id).as_deref(),
                );
                config.sidecar.emit_subagent_cancel(&run.id);
            }
            let _ = registry.settle_run(&run.id, &err, SubagentOutcome::Failed, Some(&err));
            ToolExecResult::refused(format!("error: {err}"))
        }
    }
}

pub(crate) fn execute_message_subagent(
    config: &AgentConfig,
    registry: &mut SubagentRegistry,
    raw_input: &Value,
) -> ToolExecResult {
    if config.plan_mode {
        return ToolExecResult::refused(
            "error: /plan mode permits read-only tools only; 'message_subagent' was refused",
        );
    }
    if config.read_only {
        return ToolExecResult::refused("error: read-only mode refuses 'message_subagent'");
    }
    let (Some(events_dir), Some(tid)) = (
        config.subagent.events_dir.as_deref(),
        config.subagent.terminal_id.as_deref(),
    ) else {
        return ToolExecResult::refused("error: message_subagent requires an events directory");
    };

    reconcile_subagent_runs(events_dir, tid, registry);

    let run_id = raw_input
        .get("run_id")
        .and_then(Value::as_str)
        .unwrap_or("");
    let text = raw_input.get("text").and_then(Value::as_str).unwrap_or("");
    let clean = match registry.validate_message(run_id, text) {
        Ok(c) => c,
        Err(e) => return ToolExecResult::refused(format!("error: {e}")),
    };

    if subagent_marker_exists(
        events_dir,
        subagent_settling_file_name(tid, run_id).as_deref(),
    ) {
        return ToolExecResult::refused(format!("error: subagent run {run_id} is settling"));
    }
    if let Ok(Some(res)) = read_subagent_result_file(events_dir, tid, run_id) {
        reconcile_subagent_runs(events_dir, tid, registry);
        return ToolExecResult::refused(format!(
            "error: subagent run {run_id} is already {}",
            res.outcome.as_str()
        ));
    }
    if !subagent_marker_exists(events_dir, subagent_live_file_name(tid, run_id).as_deref()) {
        return ToolExecResult::refused(format!("error: subagent run {run_id} is not live"));
    }

    let seq = match append_subagent_inbox_message(events_dir, tid, run_id, &clean) {
        Ok(s) => s,
        Err(e) => return ToolExecResult::refused(format!("error: {e}")),
    };
    if subagent_marker_exists(
        events_dir,
        subagent_settling_file_name(tid, run_id).as_deref(),
    ) || matches!(
        read_subagent_result_file(events_dir, tid, run_id),
        Ok(Some(_))
    ) {
        rewind_subagent_inbox_message(events_dir, tid, run_id, seq);
        reconcile_subagent_runs(events_dir, tid, registry);
        return ToolExecResult::refused(format!("error: subagent run {run_id} is settling"));
    }
    if let Err(e) = registry.record_message(run_id, &clean) {
        rewind_subagent_inbox_message(events_dir, tid, run_id, seq);
        return ToolExecResult::refused(format!("error: {e}"));
    }
    ToolExecResult::ok(json!({ "ok": true, "seq": seq }).to_string())
}

pub(crate) fn drain_child_inbox_turns(
    config: &AgentConfig,
    child_inbox_seq: &mut u64,
    next_seq: &mut u64,
    history: &mut Vec<ReplayMessage>,
) -> Result<bool, String> {
    let (Some(dir), Some(tid), Some(run_id)) = (
        config.subagent.events_dir.as_deref(),
        config.subagent.terminal_id.as_deref(),
        config.subagent.active_run_id.as_deref(),
    ) else {
        return Ok(false);
    };
    let Ok(Some(q)) = read_subagent_inbox(dir, tid, run_id) else {
        return Ok(false);
    };
    let mut added = false;
    for msg in q.messages {
        if msg.seq <= *child_inbox_seq {
            continue;
        }
        *child_inbox_seq = msg.seq;
        let text = format!("Parent message (seq {}): {}", msg.seq, msg.text);
        let sseq = *next_seq;
        *next_seq += 1;
        let replay_msg = ReplayMessage {
            role: MessageRole::User,
            content: ReplayContent::Text(text),
            sseq,
            tokens: None,
        };
        config
            .session_bundle
            .append_record(&StoredSessionRecord::Message {
                storage_seq: sseq,
                message: replay_msg.clone(),
            })?;
        history.push(replay_msg);
        added = true;
    }
    Ok(added)
}

pub(crate) fn record_child_outbox_turn(config: &AgentConfig, text: &str) {
    let (Some(dir), Some(tid), Some(run_id)) = (
        config.subagent.events_dir.as_deref(),
        config.subagent.terminal_id.as_deref(),
        config.subagent.active_run_id.as_deref(),
    ) else {
        return;
    };
    let trimmed = text.trim();
    if !trimmed.is_empty() {
        let _ = append_subagent_outbox_message(dir, tid, run_id, trimmed);
    }
}

/// Wait for active background subagents to settle and fan their results into a
/// follow-up user turn so the parent synthesizes child work before settling.
pub(crate) fn wait_and_fan_in_subagents(
    config: &AgentConfig,
    registry: &mut SubagentRegistry,
    next_seq: &mut u64,
    history: &mut Vec<ReplayMessage>,
) -> Result<bool, String> {
    let (Some(dir), Some(tid)) = (
        config.subagent.events_dir.as_deref(),
        config.subagent.terminal_id.as_deref(),
    ) else {
        return Ok(false);
    };
    if registry.active_runs().is_empty() && !registry.has_undelivered_results() {
        return Ok(false);
    }
    let timeout_ms = config
        .subagent
        .fan_in_timeout_ms
        .or_else(|| {
            std::env::var("SELT_SUBAGENT_FANIN_TIMEOUT_MS")
                .ok()
                .and_then(|v| v.parse::<u64>().ok())
        })
        .unwrap_or(120_000);
    let deadline = Instant::now() + Duration::from_millis(timeout_ms);
    while !registry.active_runs().is_empty() && Instant::now() < deadline {
        reconcile_subagent_runs(dir, tid, registry);
        if registry.active_runs().is_empty() || config.cancel.load(Ordering::Relaxed) {
            break;
        }
        std::thread::sleep(Duration::from_millis(35));
    }
    reconcile_subagent_runs(dir, tid, registry);

    let pending = registry.take_undelivered_results();
    if pending.is_empty() {
        return Ok(false);
    }
    let mut sections = vec!["[Subagent results]".to_string()];
    for run in pending {
        consume_subagent_result_file(dir, tid, &run.id);
        let state = run.state.as_str();
        let body = if run.state == SubagentRunState::Settled {
            run.result.unwrap_or_default()
        } else {
            run.error
                .or(run.result)
                .unwrap_or_else(|| format!("subagent {state}"))
        };
        sections.push(format!("### {} ({state})\n{}", run.id, body.trim()));
    }
    let text = sections.join("\n\n");
    let sseq = *next_seq;
    *next_seq += 1;
    let msg = ReplayMessage {
        role: MessageRole::User,
        content: ReplayContent::Text(text),
        sseq,
        tokens: None,
    };
    config
        .session_bundle
        .append_record(&StoredSessionRecord::Message {
            storage_seq: sseq,
            message: msg.clone(),
        })?;
    history.push(msg);
    Ok(true)
}

pub(crate) fn prepare_mcp_tool_call(
    config: &AgentConfig,
    mcp_tool: &McpClientTool,
    claims_ctx: Option<&(PathBuf, String, Option<String>)>,
    raw_input: &Value,
) -> Result<Value, ToolExecResult> {
    let name = &mcp_tool.name;
    if config.plan_mode && !mcp_tool.is_read_only() {
        return Err(ToolExecResult::refused(format!(
            "error: /plan mode permits read-only tools only; '{name}' was refused"
        )));
    }
    if config.read_only && !mcp_tool.is_read_only() {
        return Err(ToolExecResult::refused(format!(
            "error: read-only mode refuses '{name}'"
        )));
    }
    if !mcp_tool.is_read_only()
        && let Some((dir, tid, self_id)) = claims_ctx
        && let Some(err) = subagent_unconfined_tool_block(dir, tid, self_id.as_deref())
    {
        return Err(ToolExecResult::refused(err));
    }
    if mcp_tool_needs_approval(
        mcp_tool,
        config.permission_mode,
        &config.permission_rules.mcp_allow,
    ) {
        let target = mcp_tool_target(mcp_tool);
        let approved = match config.approve_bash.as_ref() {
            Some(hook) => hook(&format!("MCP {target}"), "non-read-only MCP tool"),
            None => {
                return Err(ToolExecResult::refused(format!(
                    "error: MCP tool {target} requires interactive approval"
                )));
            }
        };
        if !approved {
            return Err(ToolExecResult::refused(format!(
                "error: MCP tool {target} denied"
            )));
        }
    }
    match decode_tool_call_arguments(raw_input, false, true) {
        Ok(map) => Ok(Value::Object(map)),
        Err(err) => Err(ToolExecResult::refused(err)),
    }
}

pub const MAX_STEERING_QUEUE: usize = 16;

/// Thread-safe FIFO steering queue capped at 16 queued prompts (`v0.1.80` contract).
/// Cloning shares the underlying queue so a TUI thread can steer a running `AgentEngine`.
#[derive(Debug, Default, Clone)]
pub struct SteeringQueue {
    items: std::sync::Arc<std::sync::Mutex<std::collections::VecDeque<String>>>,
}

impl SteeringQueue {
    pub fn push(&mut self, msg: String) -> Result<(), String> {
        self.push_shared(msg)
    }

    pub fn push_shared(&self, msg: String) -> Result<(), String> {
        let mut guard = self
            .items
            .lock()
            .map_err(|_| "steering queue poisoned".to_string())?;
        if guard.len() >= MAX_STEERING_QUEUE {
            return Err("steering queue is full (max 16)".to_string());
        }
        guard.push_back(msg);
        Ok(())
    }

    pub fn drain_all(&mut self) -> Vec<String> {
        self.items
            .lock()
            .map(|mut g| g.drain(..).collect())
            .unwrap_or_default()
    }

    pub fn is_empty(&self) -> bool {
        self.items.lock().map(|g| g.is_empty()).unwrap_or(true)
    }

    pub fn len(&self) -> usize {
        self.items.lock().map(|g| g.len()).unwrap_or(0)
    }
}
