//! Engine helpers for prompt-mentioned MCP server connection and subagent tool dispatch
//! (`spawn_subagent`, `message_subagent`, child inbox/outbox polling).

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use crate::auth::{AuthStore, default_auth_path};
use crate::engine::AgentConfig;
use crate::mcp::client::McpSession;
use crate::mcp::command::mcp_servers_named_in;
use crate::mcp::config::load_mcp_configs;
use crate::mcp::tools::{McpClientTool, mcp_tool_needs_approval, mcp_tool_target};
use crate::session::{MessageRole, ReplayContent, ReplayMessage, StoredSessionRecord};
use crate::subagents::claims::{project_unconfined_tool_block, subagent_unconfined_tool_block};
use crate::subagents::protocol::{
    append_subagent_inbox_message, append_subagent_outbox_message, read_subagent_inbox,
    rewind_subagent_inbox_message, take_subagent_outbox_lines_cached,
};
use crate::subagents::{
    SubagentDecisionRead, SubagentOutcome, SubagentParent, SubagentRegistry, SubagentRunState,
    SubagentSpawnRequest, SubagentTaskFile, clear_subagent_pre_spawn_artifacts,
    consume_subagent_result_file, format_resumed_subagent_brief, format_subagent_brief,
    permission_mode_str, protocol_str, read_subagent_decision_file,
    read_subagent_result_or_settled, reconcile_subagent_runs, subagent_live_file_name,
    subagent_marker_exists, subagent_settling_file_name, write_subagent_cancel_marker,
    write_subagent_task_file,
};
use crate::tool_dispatch::decode_tool_call_arguments;
use crate::tools::ToolExecResult;

const DEFAULT_ADMISSION_TIMEOUT_MS: u64 = 25_000;
pub const DEFAULT_FAN_IN_TIMEOUT_MS: u64 = 600_000;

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

/// Execute a batch of one or more `spawn_subagent` calls in the same wave:
/// register all runs up front, write all task files and emit spawn events up front,
/// then poll host admission decisions concurrently until all settle or time out.
pub(crate) fn execute_spawn_subagent_batch(
    config: &AgentConfig,
    registry: &mut SubagentRegistry,
    batch: &[(usize, Value)],
    preferences_path: Option<&Path>,
) -> Vec<(usize, ToolExecResult)> {
    if batch.is_empty() {
        return Vec::new();
    }
    if config.read_only {
        return batch
            .iter()
            .map(|(idx, _)| {
                (
                    *idx,
                    ToolExecResult::refused("error: read-only mode refuses 'spawn_subagent'"),
                )
            })
            .collect();
    }
    if config.worldline_candidate {
        return batch
            .iter()
            .map(|(idx, _)| {
                (
                    *idx,
                    ToolExecResult::refused(
                        "error: spawn_subagent is disabled in worldline candidates",
                    ),
                )
            })
            .collect();
    }

    let mut results: BTreeMap<usize, ToolExecResult> = BTreeMap::new();
    let mut allowed_batch: Vec<(usize, &Value)> = Vec::with_capacity(batch.len());
    for (idx, raw_input) in batch {
        if config.plan_mode {
            let is_ro = raw_input.get("read_only").and_then(Value::as_bool) == Some(true);
            if !is_ro {
                results.insert(
                    *idx,
                    ToolExecResult::refused(
                        "error: /plan mode permits read-only subagents only; set read_only=true on 'spawn_subagent'",
                    ),
                );
                continue;
            }
            let has_paths = raw_input
                .get("paths")
                .and_then(Value::as_array)
                .is_some_and(|arr| !arr.is_empty());
            if has_paths {
                results.insert(
                    *idx,
                    ToolExecResult::refused(
                        "error: /plan mode permits read-only subagents only; omit write 'paths' on 'spawn_subagent'",
                    ),
                );
                continue;
            }
        }
        allowed_batch.push((*idx, raw_input));
    }
    if allowed_batch.is_empty() {
        return batch
            .iter()
            .filter_map(|(idx, _)| results.remove(idx).map(|r| (*idx, r)))
            .collect();
    }

    let (Some(events_dir), Some(tid)) = (
        config.subagent.events_dir.as_deref(),
        config.subagent.terminal_id.as_deref(),
    ) else {
        for (idx, _) in allowed_batch {
            results.insert(
                idx,
                ToolExecResult::refused("error: spawn_subagent requires an events directory"),
            );
        }
        return batch
            .iter()
            .filter_map(|(idx, _)| results.remove(idx).map(|r| (*idx, r)))
            .collect();
    };

    reconcile_subagent_runs(events_dir, tid, registry);

    let parent = SubagentParent {
        provider: config.provider,
        model: config.model.clone(),
        protocol: config
            .catalog_hints
            .resolve_protocol(config.provider, &config.model),
        effort: config.effort,
        permission_mode: config.permission_mode,
        depth: config.subagent.depth,
    };

    let live_prefs = crate::prefs::load_app_preferences_from(preferences_path);
    let delegated_defaults = crate::subagents::DelegatedDefaults {
        model: live_prefs
            .subagent_model
            .as_deref()
            .and_then(crate::prefs::parse_qualified_provider_model),
        effort: live_prefs
            .subagent_effort
            .as_deref()
            .and_then(crate::models::EffortLevel::parse),
    };

    let mut registered: Vec<(usize, crate::subagents::SubagentRun)> = Vec::new();

    for (idx, raw_input) in allowed_batch {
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
        match registry.spawn_with_defaults(req, &parent, &delegated_defaults, |target_provider| {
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
            Ok(run) => registered.push((idx, run)),
            Err(e) => {
                results.insert(idx, ToolExecResult::refused(format!("error: {e}")));
            }
        }
    }

    if config.cancel.load(Ordering::Relaxed) {
        for (idx, run) in registered {
            let _ = registry.settle_run(
                &run.id,
                "interrupted before host handoff",
                SubagentOutcome::Failed,
                Some("interrupted before host handoff"),
            );
            registry.mark_result_delivered(&run.id);
            results.insert(
                idx,
                ToolExecResult::refused("(interrupted by user; subagent not started)"),
            );
        }
        return batch
            .iter()
            .filter_map(|(idx, _)| results.remove(idx).map(|r| (*idx, r)))
            .collect();
    }

    // Write all task files and emit all spawn events up front so the host can admit them together.
    let mut pending: Vec<(usize, crate::subagents::SubagentRun)> = Vec::new();
    for (idx, run) in registered {
        let sibling_paths: Vec<String> = registry
            .active_runs()
            .into_iter()
            .filter(|r| r.id != run.id)
            .flat_map(|r| r.paths.iter().cloned())
            .collect();
        let base_brief = format_subagent_brief(&run.task, &sibling_paths);
        let brief = match run
            .resume_run_id
            .as_deref()
            .and_then(|prev_id| registry.get(prev_id))
        {
            Some(prev) => format_resumed_subagent_brief(&base_brief, prev),
            None => base_brief,
        };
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
        // Clear any leftover per-run artifacts (`cancel`, `result`, `inbox`, `outbox`, `live`,
        // `settling`) for this `(tid, run_id)` before publishing the new task so an earlier
        // session in the same terminal tab cannot poison admission or settle with stale output.
        clear_subagent_pre_spawn_artifacts(events_dir, tid, &run.id);
        let task_name = match write_subagent_task_file(events_dir, &task_file) {
            Ok(n) => n,
            Err(e) => {
                let _ = registry.settle_run(&run.id, &e, SubagentOutcome::Failed, Some(&e));
                registry.mark_result_delivered(&run.id);
                results.insert(idx, ToolExecResult::refused(format!("error: {e}")));
                continue;
            }
        };
        config
            .sidecar
            .emit_subagent_spawn(&run.id, &task_name, run.user_requested);
        pending.push((idx, run));
    }

    // Poll admission decisions for all pending runs concurrently.
    let timeout_ms = config
        .subagent
        .admission_timeout_ms
        .unwrap_or(DEFAULT_ADMISSION_TIMEOUT_MS);
    let deadline = Instant::now() + Duration::from_millis(timeout_ms);
    while !pending.is_empty() && Instant::now() < deadline {
        if config.cancel.load(Ordering::Relaxed) {
            break;
        }
        let mut still_waiting = Vec::new();
        for (idx, run) in pending {
            match read_subagent_decision_file(events_dir, tid, &run.id, Some(run.created_at)) {
                SubagentDecisionRead::Admitted => {
                    results.insert(
                        idx,
                        ToolExecResult::ok(json!({ "runId": run.id }).to_string()),
                    );
                }
                SubagentDecisionRead::Rejected(e) | SubagentDecisionRead::Invalid(e) => {
                    let _ = registry.settle_run(&run.id, &e, SubagentOutcome::Failed, Some(&e));
                    registry.mark_result_delivered(&run.id);
                    results.insert(idx, ToolExecResult::refused(format!("error: {e}")));
                }
                SubagentDecisionRead::Missing | SubagentDecisionRead::Stale => {
                    still_waiting.push((idx, run));
                }
            }
        }
        pending = still_waiting;
        if !pending.is_empty() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(30));
        }
    }

    // Cancel and fail any remaining runs that were interrupted or timed out waiting for admission.
    let cancelled = config.cancel.load(Ordering::Relaxed);
    for (idx, run) in pending {
        let err = if cancelled {
            "interrupted by user; subagent not started"
        } else {
            "timed out waiting for subagent admission"
        };
        let _ = write_subagent_cancel_marker(events_dir, tid, &run.id, run.created_at);
        config.sidecar.emit_subagent_cancel(&run.id);
        let _ = registry.settle_run(&run.id, err, SubagentOutcome::Failed, Some(err));
        registry.mark_result_delivered(&run.id);
        results.insert(idx, ToolExecResult::refused(format!("error: {err}")));
    }

    batch
        .iter()
        .filter_map(|(idx, _)| results.remove(idx).map(|r| (*idx, r)))
        .collect()
}

/// Reconcile runs once and, when `run_id` has finished, return the refused
/// result produced by `finished_message_error`.
fn reconciled_finished_error(
    events_dir: &Path,
    tid: &str,
    run_id: &str,
    registry: &mut SubagentRegistry,
) -> Option<ToolExecResult> {
    reconcile_subagent_runs(events_dir, tid, registry);
    let run = registry.get(run_id)?;
    if run.state == SubagentRunState::Active {
        return None;
    }
    Some(ToolExecResult::refused(format!(
        "error: {}",
        crate::subagents::finished_message_error(run)
    )))
}

fn settling_error(run_id: &str) -> ToolExecResult {
    ToolExecResult::refused(format!(
        "error: subagent run {run_id} is settling and can no longer accept messages; its final result will be delivered automatically before your turn finishes. If follow-up work is needed after delivery, call spawn_subagent(resume=\"{run_id}\", task=\"...\")."
    ))
}

pub(crate) fn execute_message_subagent(
    config: &AgentConfig,
    registry: &mut SubagentRegistry,
    raw_input: &Value,
) -> ToolExecResult {
    if config.read_only {
        return ToolExecResult::refused("error: read-only mode refuses 'message_subagent'");
    }
    let run_id = raw_input
        .get("run_id")
        .and_then(Value::as_str)
        .unwrap_or("");
    let text = raw_input.get("text").and_then(Value::as_str).unwrap_or("");
    if config.plan_mode && !registry.get(run_id).is_some_and(|r| r.read_only) {
        return ToolExecResult::refused(
            "error: /plan mode permits messaging read-only subagents only; 'message_subagent' was refused",
        );
    }
    let (Some(events_dir), Some(tid)) = (
        config.subagent.events_dir.as_deref(),
        config.subagent.terminal_id.as_deref(),
    ) else {
        return ToolExecResult::refused("error: message_subagent requires an events directory");
    };

    reconcile_subagent_runs(events_dir, tid, registry);

    let clean = match registry.validate_message(run_id, text) {
        Ok(c) => c,
        Err(e) => return ToolExecResult::refused(format!("error: {e}")),
    };

    if subagent_marker_exists(
        events_dir,
        subagent_settling_file_name(tid, run_id).as_deref(),
    ) {
        if let Some(err) = reconciled_finished_error(events_dir, tid, run_id, registry) {
            return err;
        }
        return settling_error(run_id);
    }
    if let Ok(Some(res)) = read_subagent_result_or_settled(events_dir, tid, run_id) {
        if let Some(err) = reconciled_finished_error(events_dir, tid, run_id, registry) {
            return err;
        }
        // Reachable only if the result file was concurrently consumed before
        // `reconcile_subagent_runs` (in `reconciled_finished_error`) could
        // settle the run; format the result file we just read directly.
        return ToolExecResult::refused(format!(
            "error: {}",
            crate::subagents::format_finished_message_error(
                run_id,
                res.outcome.as_str(),
                Some(res.result.as_str()),
                res.error.as_deref()
            )
        ));
    }
    if !subagent_marker_exists(events_dir, subagent_live_file_name(tid, run_id).as_deref()) {
        if let Some(err) = reconciled_finished_error(events_dir, tid, run_id, registry) {
            return err;
        }
        return ToolExecResult::refused(format!("error: subagent run {run_id} is not live"));
    }

    let seq = match append_subagent_inbox_message(events_dir, tid, run_id, &clean) {
        Ok(s) => s,
        Err(e) => return ToolExecResult::refused(format!("error: {e}")),
    };
    if subagent_marker_exists(
        events_dir,
        subagent_settling_file_name(tid, run_id).as_deref(),
    ) || !subagent_marker_exists(events_dir, subagent_live_file_name(tid, run_id).as_deref())
        || matches!(
            read_subagent_result_or_settled(events_dir, tid, run_id),
            Ok(Some(_))
        )
    {
        rewind_subagent_inbox_message(events_dir, tid, run_id, seq);
        if let Some(err) = reconciled_finished_error(events_dir, tid, run_id, registry) {
            return err;
        }
        return settling_error(run_id);
    }
    if let Err(e) = registry.record_message(run_id, &clean) {
        rewind_subagent_inbox_message(events_dir, tid, run_id, seq);
        return ToolExecResult::refused(format!("error: {e}"));
    }
    ToolExecResult::ok(json!({ "ok": true, "seq": seq }).to_string())
}

pub(crate) fn has_pending_child_inbox(config: &AgentConfig, child_inbox_seq: u64) -> bool {
    let (Some(dir), Some(tid), Some(run_id)) = (
        config.subagent.events_dir.as_deref(),
        config.subagent.terminal_id.as_deref(),
        config.subagent.active_run_id.as_deref(),
    ) else {
        return false;
    };
    read_subagent_inbox(dir, tid, run_id)
        .ok()
        .flatten()
        .is_some_and(|q| q.messages.iter().any(|m| m.seq > child_inbox_seq))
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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct FanInOutcome {
    pub(crate) continued: bool,
    pub(crate) delegated_edits: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct DeliveredSubagentBatch {
    pub(crate) text: String,
    pub(crate) delegated_edits: bool,
}

/// Drain all settled-but-undelivered subagent runs, consume their result files,
/// collect usage totals, and format the `[Subagent results]` block.
pub(crate) fn take_formatted_subagent_results(
    config: &AgentConfig,
    registry: &mut SubagentRegistry,
    outbox_seen: &mut BTreeMap<String, u64>,
    settled_usages: &mut Vec<(String, selt_shared::usage::UsageTotals)>,
    timed_out_ids: &BTreeSet<String>,
) -> Option<DeliveredSubagentBatch> {
    let (Some(dir), Some(tid)) = (
        config.subagent.events_dir.as_deref(),
        config.subagent.terminal_id.as_deref(),
    ) else {
        return None;
    };
    let pending = registry.take_undelivered_results();
    if pending.is_empty() {
        return None;
    }
    let mut sections = vec!["[Subagent results]".to_string()];
    let mut delegated_edits = false;
    for run in pending {
        if let Some(usage) = run.usage
            && !usage.is_empty()
        {
            settled_usages.push((run.id.clone(), usage));
        }
        if !timed_out_ids.contains(&run.id) {
            consume_subagent_result_file(dir, tid, &run.id);
            outbox_seen.remove(&run.id);
        }
        let state = run.state.as_str();
        let body = if run.state == SubagentRunState::Settled {
            run.result.unwrap_or_default()
        } else {
            run.error
                .or(run.result)
                .unwrap_or_else(|| format!("subagent {state}"))
        };
        let mut section = format!("### {} ({state})\n{}", run.id, body.trim());
        if !run.touched.is_empty() {
            delegated_edits = true;
            const MAX_SHOWN: usize = 20;
            let shown = run.touched.len().min(MAX_SHOWN);
            let mut touched_line = format!("\nTouched files: {}", run.touched[..shown].join(", "));
            let hidden = run.touched.len().saturating_sub(shown);
            if hidden > 0 {
                touched_line.push_str(&format!(" (+{hidden} more)"));
            }
            section.push_str(&touched_line);
        }
        sections.push(section);
    }
    if delegated_edits {
        sections.push(
            "Integration check required: review the touched files above for cross-module contract/import mismatches and run a full integration build/typecheck/test command (exit 0) before finalizing."
                .to_string(),
        );
    }
    Some(DeliveredSubagentBatch {
        text: sections.join("\n\n"),
        delegated_edits,
    })
}

/// Wait for active background subagents to settle and fan their results into a
/// follow-up user turn so the parent synthesizes child work before settling.
/// Breaks early if mid-task user steering arrives so the parent can respond immediately.
#[allow(clippy::too_many_arguments)]
pub(crate) fn wait_and_fan_in_subagents(
    config: &AgentConfig,
    registry: &mut SubagentRegistry,
    steering: &SteeringQueue,
    next_seq: &mut u64,
    history: &mut Vec<ReplayMessage>,
    outbox_seen: &mut BTreeMap<String, u64>,
    settled_usages: &mut Vec<(String, selt_shared::usage::UsageTotals)>,
    on_progress: &mut dyn FnMut(String),
) -> Result<FanInOutcome, String> {
    let (Some(dir), Some(tid)) = (
        config.subagent.events_dir.as_deref(),
        config.subagent.terminal_id.as_deref(),
    ) else {
        return Ok(FanInOutcome {
            continued: false,
            delegated_edits: false,
        });
    };
    if registry.active_runs().is_empty() && !registry.has_undelivered_results() {
        return Ok(FanInOutcome {
            continued: false,
            delegated_edits: false,
        });
    }
    let timeout_ms = config
        .subagent
        .fan_in_timeout_ms
        .or_else(|| {
            std::env::var("SELT_SUBAGENT_FANIN_TIMEOUT_MS")
                .ok()
                .and_then(|v| v.parse::<u64>().ok())
        })
        .unwrap_or(DEFAULT_FAN_IN_TIMEOUT_MS);
    let mut last_progress: BTreeMap<String, String> = BTreeMap::new();
    let mut outbox_stamps: std::collections::HashMap<String, crate::skills::FileStamp> =
        std::collections::HashMap::new();
    let deadline = Instant::now() + Duration::from_millis(timeout_ms);
    let mut poll_ms = 25u64;
    while !registry.active_runs().is_empty() && Instant::now() < deadline {
        let prev_active = registry.active_runs().len();
        let tracked_ids: Vec<String> = registry
            .active_runs()
            .into_iter()
            .map(|r| r.id.clone())
            .collect();
        reconcile_subagent_runs(dir, tid, registry);
        let mut had_activity = registry.active_runs().len() != prev_active;
        for line in take_subagent_outbox_lines_cached(
            dir,
            tid,
            Some(&tracked_ids),
            outbox_seen,
            &mut outbox_stamps,
        ) {
            had_activity = true;
            if let Some(rest) = line.strip_prefix('[')
                && let Some((rid, note)) = rest.split_once("] ")
            {
                last_progress.insert(rid.to_string(), note.to_string());
            }
            on_progress(line);
        }
        if registry.active_runs().is_empty()
            || config.cancel.load(Ordering::Relaxed)
            || !steering.is_empty()
        {
            break;
        }
        if had_activity {
            poll_ms = 25;
        }
        let rem = deadline.saturating_duration_since(Instant::now());
        if rem.is_zero() {
            break;
        }
        std::thread::sleep(rem.min(Duration::from_millis(poll_ms)));
        poll_ms = (poll_ms * 2).min(150);
    }
    reconcile_subagent_runs(dir, tid, registry);
    let final_tracked_ids = registry.known_run_ids();
    let mut final_stamps = std::collections::HashMap::new();
    for line in take_subagent_outbox_lines_cached(
        dir,
        tid,
        Some(&final_tracked_ids),
        outbox_seen,
        &mut final_stamps,
    ) {
        if let Some(rest) = line.strip_prefix('[')
            && let Some((rid, note)) = rest.split_once("] ")
        {
            last_progress.insert(rid.to_string(), note.to_string());
        }
        on_progress(line);
    }

    if config.cancel.load(Ordering::Relaxed) {
        let remaining: Vec<(String, u64)> = registry
            .active_runs()
            .into_iter()
            .map(|r| (r.id.clone(), r.created_at))
            .collect();
        for (run_id, created_at) in remaining {
            let _ = write_subagent_cancel_marker(dir, tid, &run_id, created_at);
            config.sidecar.emit_subagent_cancel(&run_id);
            let _ = registry.settle_run(
                &run_id,
                "cancelled by user",
                SubagentOutcome::Killed,
                Some("cancelled by user"),
            );
            registry.mark_result_delivered(&run_id);
        }
        return Ok(FanInOutcome {
            continued: false,
            delegated_edits: false,
        });
    }

    let mut timed_out_ids = BTreeSet::new();
    if !registry.active_runs().is_empty() && steering.is_empty() {
        let remaining: Vec<(String, u64)> = registry
            .active_runs()
            .into_iter()
            .map(|r| (r.id.clone(), r.created_at))
            .collect();
        for (run_id, created_at) in remaining {
            let _ = write_subagent_cancel_marker(dir, tid, &run_id, created_at);
            config.sidecar.emit_subagent_cancel(&run_id);
            let err_msg = match last_progress.get(&run_id) {
                Some(last_note) => {
                    format!("timed out waiting for subagent\nLast progress: {last_note}")
                }
                None => "timed out waiting for subagent".to_string(),
            };
            let _ = registry.settle_run(&run_id, &err_msg, SubagentOutcome::Failed, Some(&err_msg));
            timed_out_ids.insert(run_id);
        }
    }

    let Some(batch) = take_formatted_subagent_results(
        config,
        registry,
        outbox_seen,
        settled_usages,
        &timed_out_ids,
    ) else {
        return Ok(FanInOutcome {
            continued: !steering.is_empty(),
            delegated_edits: false,
        });
    };
    let sseq = *next_seq;
    *next_seq += 1;
    let msg = ReplayMessage {
        role: MessageRole::User,
        content: ReplayContent::Text(batch.text),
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
    Ok(FanInOutcome {
        continued: true,
        delegated_edits: batch.delegated_edits,
    })
}

pub(crate) fn prepare_mcp_tool_call(
    config: &AgentConfig,
    mcp_tool: &McpClientTool,
    claims_ctx: Option<&(PathBuf, String, Option<String>)>,
    project_key: Option<&str>,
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
    {
        if let Some(err) = subagent_unconfined_tool_block(dir, tid, self_id.as_deref()) {
            return Err(ToolExecResult::refused(err));
        }
        if !config.worldline_candidate
            && let Some(pk) = project_key
            && let Some(err) = project_unconfined_tool_block(dir, pk, tid)
        {
            return Err(ToolExecResult::refused(err));
        }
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

    pub fn has_non_empty(&self) -> bool {
        self.items
            .lock()
            .map(|g| g.iter().any(|s| !s.trim().is_empty()))
            .unwrap_or(false)
    }

    pub fn len(&self) -> usize {
        self.items.lock().map(|g| g.len()).unwrap_or(0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::sync::atomic::AtomicBool;

    use selt_shared::permissions::{AgentPermissionMode, ProjectPermissionRules};
    use selt_shared::subagent_wire::{
        SubagentDecisionFile, subagent_cancel_file_name, subagent_decision_file_name,
    };

    use crate::catalog::CatalogRouteHints;
    use crate::engine::SubagentRuntimeConfig;
    use crate::models::EffortLevel;
    use crate::providers::ProviderId;
    use crate::session::SessionBundle;
    use crate::sidecar::SidecarWriter;

    fn test_config(
        root: &std::path::Path,
        events_dir: PathBuf,
        tid: &str,
        cancel: Arc<AtomicBool>,
        admission_timeout_ms: Option<u64>,
        fan_in_timeout_ms: Option<u64>,
    ) -> AgentConfig {
        let sidecar = SidecarWriter::new(Some(events_dir.clone()), Some(tid.to_string()), 0);
        AgentConfig {
            provider: ProviderId::Anthropic,
            model: "claude-sonnet-4-5".to_string(),
            cwd: root.to_path_buf(),
            user_agents_path: None,
            user_skill_dir: None,
            session_id: format!("sess-{}", uuid::Uuid::new_v4().simple()),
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
                events_dir: Some(events_dir),
                terminal_id: Some(tid.to_string()),
                active_run_id: None,
                admission_timeout_ms,
                fan_in_timeout_ms,
            },
            approve_bash: None,
            cancel,
        }
    }

    #[test]
    fn pre_admission_failures_mark_delivered_and_preserve_cancel_marker() {
        let root = std::env::temp_dir().join(format!(
            "selt-subagent-preadm-{}",
            uuid::Uuid::new_v4().simple()
        ));
        let events_dir = root.join("events");
        std::fs::create_dir_all(&events_dir).unwrap();
        let tid = "term-1";
        let steering = SteeringQueue::default();
        let mut next_seq = 1u64;
        let mut history = Vec::new();
        let mut outbox_seen = BTreeMap::new();

        // 1) Cancelled before host handoff.
        {
            let cancel = Arc::new(AtomicBool::new(true));
            let cfg = test_config(&root, events_dir.clone(), tid, cancel, Some(20), Some(50));
            let mut reg = SubagentRegistry::new();
            let batch = vec![(0usize, json!({ "task": "cancelled before handoff" }))];
            let res = execute_spawn_subagent_batch(&cfg, &mut reg, &batch, None);
            assert_eq!(res.len(), 1);
            assert!(res[0].1.is_error);
            assert!(!reg.has_undelivered_results());
            let fanned = wait_and_fan_in_subagents(
                &cfg,
                &mut reg,
                &steering,
                &mut next_seq,
                &mut history,
                &mut outbox_seen,
                &mut Vec::new(),
                &mut |_| {},
            )
            .unwrap();
            assert!(!fanned.continued);
            assert!(!fanned.delegated_edits);
            assert!(history.is_empty());
        }

        // 2) Task write error (events_dir is a regular file, not a directory).
        {
            let bad_events = root.join("not-a-dir");
            std::fs::write(&bad_events, b"file").unwrap();
            let cancel = Arc::new(AtomicBool::new(false));
            let cfg = test_config(&root, bad_events, tid, cancel, Some(20), Some(50));
            let mut reg = SubagentRegistry::new();
            let batch = vec![(0usize, json!({ "task": "write error task" }))];
            let res = execute_spawn_subagent_batch(&cfg, &mut reg, &batch, None);
            assert_eq!(res.len(), 1);
            assert!(res[0].1.is_error);
            assert!(!reg.has_undelivered_results());
            let fanned = wait_and_fan_in_subagents(
                &cfg,
                &mut reg,
                &steering,
                &mut next_seq,
                &mut history,
                &mut outbox_seen,
                &mut Vec::new(),
                &mut |_| {},
            )
            .unwrap();
            assert!(!fanned.continued);
            assert!(!fanned.delegated_edits);
            assert!(history.is_empty());
        }

        // 3) Host Rejected decision.
        {
            let rej_events = root.join("events-rej");
            std::fs::create_dir_all(&rej_events).unwrap();
            let dec_name = subagent_decision_file_name(tid, "bg-1").unwrap();
            let dec = SubagentDecisionFile {
                version: 1,
                run_id: "bg-1".to_string(),
                admitted: false,
                error: Some("host rejected".to_string()),
                created_at: None,
            };
            std::fs::write(
                rej_events.join(dec_name),
                serde_json::to_string(&dec).unwrap(),
            )
            .unwrap();
            let cancel = Arc::new(AtomicBool::new(false));
            let cfg = test_config(&root, rej_events, tid, cancel, Some(100), Some(50));
            let mut reg = SubagentRegistry::new();
            let batch = vec![(0usize, json!({ "task": "rejected task" }))];
            let res = execute_spawn_subagent_batch(&cfg, &mut reg, &batch, None);
            assert_eq!(res.len(), 1);
            assert!(res[0].1.is_error);
            assert!(res[0].1.content.contains("host rejected"));
            assert!(!reg.has_undelivered_results());
            let fanned = wait_and_fan_in_subagents(
                &cfg,
                &mut reg,
                &steering,
                &mut next_seq,
                &mut history,
                &mut outbox_seen,
                &mut Vec::new(),
                &mut |_| {},
            )
            .unwrap();
            assert!(!fanned.continued);
            assert!(!fanned.delegated_edits);
            assert!(history.is_empty());
        }

        // 4) Admission timeout writes `.cancel` marker, marks delivered, and fan-in preserves `.cancel`.
        {
            let to_events = root.join("events-timeout");
            std::fs::create_dir_all(&to_events).unwrap();
            let cancel = Arc::new(AtomicBool::new(false));
            let cfg = test_config(&root, to_events.clone(), tid, cancel, Some(20), Some(50));
            let mut reg = SubagentRegistry::new();
            let batch = vec![(0usize, json!({ "task": "timeout task" }))];
            let res = execute_spawn_subagent_batch(&cfg, &mut reg, &batch, None);
            assert_eq!(res.len(), 1);
            assert!(res[0].1.is_error);
            assert!(res[0].1.content.contains("timed out"));
            assert!(!reg.has_undelivered_results());
            let cancel_marker = subagent_cancel_file_name(tid, "bg-1").unwrap();
            assert!(
                to_events.join(&cancel_marker).exists(),
                "admission timeout must write .cancel marker"
            );
            let fanned = wait_and_fan_in_subagents(
                &cfg,
                &mut reg,
                &steering,
                &mut next_seq,
                &mut history,
                &mut outbox_seen,
                &mut Vec::new(),
                &mut |_| {},
            )
            .unwrap();
            assert!(!fanned.continued);
            assert!(!fanned.delegated_edits);
            assert!(history.is_empty());
            assert!(
                to_events.join(&cancel_marker).exists(),
                "wait_and_fan_in_subagents must not delete the live .cancel marker"
            );

            // 5) Fresh session reusing `bg-1` in the same terminal tab clears stale `.cancel`,
            //    `result`, and `inbox` artifacts from the earlier run and admits cleanly.
            let stale_dec = SubagentDecisionFile {
                version: 1,
                run_id: "bg-1".to_string(),
                admitted: false,
                error: Some("subagent cancelled before admission".to_string()),
                created_at: Some(1),
            };
            std::fs::write(
                to_events.join(subagent_decision_file_name(tid, "bg-1").unwrap()),
                serde_json::to_string(&stale_dec).unwrap(),
            )
            .unwrap();
            let stale_result = crate::subagents::subagent_result_file_name(tid, "bg-1").unwrap();
            std::fs::write(
                to_events.join(&stale_result),
                r#"{"version":1,"runId":"bg-1","outcome":"settled","result":"stale"}"#,
            )
            .unwrap();
            let stale_inbox = crate::subagents::subagent_inbox_file_name(tid, "bg-1").unwrap();
            std::fs::write(
                to_events.join(&stale_inbox),
                "{\"seq\":1,\"text\":\"old\"}\n",
            )
            .unwrap();
            let ev_bg = to_events.clone();
            let tid_bg = tid.to_string();
            let host = std::thread::spawn(move || {
                let task_name = crate::subagents::subagent_task_file_name(&tid_bg, "bg-1").unwrap();
                let deadline = Instant::now() + Duration::from_secs(2);
                while Instant::now() < deadline {
                    if let Ok(task) =
                        crate::subagents::read_subagent_task_file(&ev_bg.join(&task_name))
                        && task.task == "fresh retry task"
                    {
                        let _ = selt_shared::subagent_wire::commit_subagent_admission(
                            &ev_bg,
                            &tid_bg,
                            "bg-1",
                            task.created_at,
                            Ok(()),
                        );
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(10));
                }
            });
            let fresh_cfg = test_config(
                &root,
                to_events.clone(),
                tid,
                Arc::new(AtomicBool::new(false)),
                Some(2_000),
                Some(50),
            );
            let mut fresh_reg = SubagentRegistry::new();
            let fresh_batch = vec![(0usize, json!({ "task": "fresh retry task" }))];
            let fresh_res =
                execute_spawn_subagent_batch(&fresh_cfg, &mut fresh_reg, &fresh_batch, None);
            host.join().unwrap();
            assert_eq!(fresh_res.len(), 1);
            assert!(
                !fresh_res[0].1.is_error,
                "fresh bg-1 after stale cancel/rejection must be admitted, got: {}",
                fresh_res[0].1.content
            );
            assert!(
                !to_events.join(&stale_result).exists(),
                "stale result file from prior session must be cleared before fresh spawn"
            );
            assert!(
                !to_events.join(&stale_inbox).exists(),
                "stale inbox file from prior session must be cleared before fresh spawn"
            );
        }

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn cancel_during_wait_and_fan_in_kills_active_runs_without_fan_in_turn() {
        let root = std::env::temp_dir().join(format!(
            "selt-subagent-cancel-fanin-{}",
            uuid::Uuid::new_v4().simple()
        ));
        let events_dir = root.join("events");
        std::fs::create_dir_all(&events_dir).unwrap();
        let tid = "term-1";
        let cancel = Arc::new(AtomicBool::new(false));
        let cfg = test_config(
            &root,
            events_dir.clone(),
            tid,
            Arc::clone(&cancel),
            Some(50),
            Some(5_000),
        );
        let mut reg = SubagentRegistry::new();
        let parent = SubagentParent {
            provider: cfg.provider,
            model: cfg.model.clone(),
            protocol: crate::providers::ProviderProtocol::AnthropicMessages,
            effort: cfg.effort,
            permission_mode: cfg.permission_mode,
            depth: 0,
        };
        let run = reg
            .spawn(
                SubagentSpawnRequest {
                    task: "long running child".to_string(),
                    ..Default::default()
                },
                &parent,
                |_| Ok(()),
            )
            .unwrap();

        let cancel_trigger = Arc::clone(&cancel);
        let handle = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(25));
            cancel_trigger.store(true, Ordering::Relaxed);
        });

        let steering = SteeringQueue::default();
        let mut next_seq = 1u64;
        let mut history = Vec::new();
        let mut outbox_seen = BTreeMap::new();
        let fanned = wait_and_fan_in_subagents(
            &cfg,
            &mut reg,
            &steering,
            &mut next_seq,
            &mut history,
            &mut outbox_seen,
            &mut Vec::new(),
            &mut |_| {},
        )
        .unwrap();
        handle.join().unwrap();

        assert!(
            !fanned.continued,
            "cancel during fan-in must return continued=false"
        );
        assert!(!fanned.delegated_edits);
        assert!(history.is_empty(), "cancel must not append a fan-in turn");
        assert!(reg.active_runs().is_empty(), "active runs must be killed");
        assert!(
            !reg.has_undelivered_results(),
            "killed runs must be marked delivered"
        );
        let settled = reg.get(&run.id).unwrap();
        assert_eq!(settled.state, SubagentRunState::Killed);
        let cancel_marker = subagent_cancel_file_name(tid, &run.id).unwrap();
        assert!(events_dir.join(cancel_marker).exists());
        let sidecar_path = events_dir.join(format!("{tid}.jsonl"));
        let sidecar_log = std::fs::read_to_string(&sidecar_path).unwrap();
        assert!(
            sidecar_log.contains("subagent_cancel") && sidecar_log.contains(&run.id),
            "expected subagent_cancel in sidecar log: {sidecar_log}"
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn default_fan_in_timeout_is_ten_minutes() {
        assert_eq!(DEFAULT_FAN_IN_TIMEOUT_MS, 600_000);
    }

    #[test]
    fn fan_in_streams_outbox_progress_and_includes_last_note_on_timeout() {
        let root = std::env::temp_dir().join(format!(
            "selt-subagent-outbox-fanin-{}",
            uuid::Uuid::new_v4().simple()
        ));
        let events_dir = root.join("events");
        std::fs::create_dir_all(&events_dir).unwrap();
        let tid = "term-1";
        let cancel = Arc::new(AtomicBool::new(false));
        let cfg = test_config(&root, events_dir.clone(), tid, cancel, Some(50), Some(80));
        let mut reg = SubagentRegistry::new();
        let parent = SubagentParent {
            provider: cfg.provider,
            model: cfg.model.clone(),
            protocol: crate::providers::ProviderProtocol::AnthropicMessages,
            effort: cfg.effort,
            permission_mode: cfg.permission_mode,
            depth: 0,
        };
        let run = reg
            .spawn(
                SubagentSpawnRequest {
                    task: "slow child with progress".to_string(),
                    ..Default::default()
                },
                &parent,
                |_| Ok(()),
            )
            .unwrap();

        append_subagent_outbox_message(&events_dir, tid, &run.id, "step 1: scanned files").unwrap();
        append_subagent_outbox_message(&events_dir, tid, &run.id, "step 2: waiting on check")
            .unwrap();

        let steering = SteeringQueue::default();
        let mut next_seq = 1u64;
        let mut history = Vec::new();
        let mut outbox_seen = BTreeMap::new();
        let mut progress = Vec::new();
        let fanned = wait_and_fan_in_subagents(
            &cfg,
            &mut reg,
            &steering,
            &mut next_seq,
            &mut history,
            &mut outbox_seen,
            &mut Vec::new(),
            &mut |line| progress.push(line),
        )
        .unwrap();

        assert!(fanned.continued);
        assert!(!fanned.delegated_edits);
        assert_eq!(
            progress,
            vec![
                format!("[{}] step 1: scanned files", run.id),
                format!("[{}] step 2: waiting on check", run.id),
            ]
        );
        let settled = reg.get(&run.id).unwrap();
        assert_eq!(settled.state, SubagentRunState::Failed);
        let err = settled.error.as_deref().unwrap_or("");
        assert!(err.contains("timed out waiting for subagent"));
        assert!(err.contains("Last progress: step 2: waiting on check"));

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn fan_in_reports_touched_files_and_delegated_edits_flag() {
        let root = std::env::temp_dir().join(format!(
            "selt-subagent-touched-fanin-{}",
            uuid::Uuid::new_v4().simple()
        ));
        let events_dir = root.join("events");
        std::fs::create_dir_all(&events_dir).unwrap();
        let tid = "term-1";
        let cancel = Arc::new(AtomicBool::new(false));
        let cfg = test_config(&root, events_dir, tid, cancel, Some(50), Some(100));
        let parent = SubagentParent {
            provider: cfg.provider,
            model: cfg.model.clone(),
            protocol: crate::providers::ProviderProtocol::AnthropicMessages,
            effort: cfg.effort,
            permission_mode: cfg.permission_mode,
            depth: 0,
        };
        let steering = SteeringQueue::default();
        let mut next_seq = 1u64;
        let mut history = Vec::new();
        let mut outbox_seen = BTreeMap::new();

        // Editing child sets delegated_edits=true and lists touched files.
        let mut reg = SubagentRegistry::new();
        let run = reg
            .spawn(
                SubagentSpawnRequest {
                    task: "edit module".to_string(),
                    ..Default::default()
                },
                &parent,
                |_| Ok(()),
            )
            .unwrap();
        reg.settle_run_with_details(
            &run.id,
            "implemented",
            SubagentOutcome::Settled,
            None,
            None,
            vec!["src/a.rs".into(), "src/b.rs".into()],
        )
        .unwrap();
        let fanned = wait_and_fan_in_subagents(
            &cfg,
            &mut reg,
            &steering,
            &mut next_seq,
            &mut history,
            &mut outbox_seen,
            &mut Vec::new(),
            &mut |_| {},
        )
        .unwrap();
        assert!(fanned.continued);
        assert!(fanned.delegated_edits);
        let ReplayContent::Text(ref text) = history.last().unwrap().content else {
            panic!("expected text fan-in message");
        };
        assert!(text.contains("Touched files: src/a.rs, src/b.rs"));
        assert!(text.contains("Integration check required:"));

        // Read-only child leaves delegated_edits=false.
        let mut ro_reg = SubagentRegistry::new();
        let ro_run = ro_reg
            .spawn(
                SubagentSpawnRequest {
                    task: "audit only".to_string(),
                    read_only: Some(json!(true)),
                    ..Default::default()
                },
                &parent,
                |_| Ok(()),
            )
            .unwrap();
        ro_reg
            .settle_run_with_details(
                &ro_run.id,
                "looks good",
                SubagentOutcome::Settled,
                None,
                None,
                Vec::new(),
            )
            .unwrap();
        let ro_fanned = wait_and_fan_in_subagents(
            &cfg,
            &mut ro_reg,
            &steering,
            &mut next_seq,
            &mut history,
            &mut outbox_seen,
            &mut Vec::new(),
            &mut |_| {},
        )
        .unwrap();
        assert!(ro_fanned.continued);
        assert!(!ro_fanned.delegated_edits);
        let ReplayContent::Text(ref ro_text) = history.last().unwrap().content else {
            panic!("expected text fan-in message");
        };
        assert!(!ro_text.contains("Touched files:"));
        assert!(!ro_text.contains("Integration check required:"));

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn plan_mode_allows_read_only_subagents_and_refuses_writable_spawns_and_messages() {
        let root = std::env::temp_dir().join(format!(
            "selt-subagent-plan-ro-{}",
            uuid::Uuid::new_v4().simple()
        ));
        let events_dir = root.join("events");
        std::fs::create_dir_all(&events_dir).unwrap();
        let tid = "term-plan";

        let mut cfg = test_config(
            &root,
            events_dir.clone(),
            tid,
            Arc::new(AtomicBool::new(false)),
            Some(2_000),
            Some(50),
        );
        cfg.plan_mode = true;

        // Spawn a background responder that admits `bg-1` once its task file appears.
        let ev_bg = events_dir.clone();
        let host = std::thread::spawn(move || {
            let task_name = crate::subagents::subagent_task_file_name(tid, "bg-1").unwrap();
            let deadline = Instant::now() + Duration::from_secs(2);
            while Instant::now() < deadline {
                if let Ok(task) = crate::subagents::read_subagent_task_file(&ev_bg.join(&task_name))
                {
                    assert!(
                        task.read_only,
                        "task file written in /plan must be read_only"
                    );
                    let _ = selt_shared::subagent_wire::commit_subagent_admission(
                        &ev_bg,
                        tid,
                        "bg-1",
                        task.created_at,
                        Ok(()),
                    );
                    break;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
        });

        let mut reg = SubagentRegistry::new();
        let batch = vec![
            (0usize, json!({ "task": "writable audit" })),
            (
                1usize,
                json!({ "task": "ro with paths", "read_only": true, "paths": ["src"] }),
            ),
            (
                2usize,
                json!({ "task": "read-only research", "read_only": true }),
            ),
        ];
        let res = execute_spawn_subagent_batch(&cfg, &mut reg, &batch, None);
        host.join().unwrap();
        assert_eq!(res.len(), 3);
        assert!(res[0].1.is_error);
        assert!(res[0].1.content.contains("read_only=true"));
        assert!(res[1].1.is_error);
        assert!(res[1].1.content.contains("omit write 'paths'"));
        assert!(!res[2].1.is_error, "{}", res[2].1.content);
        assert!(res[2].1.content.contains("\"runId\":\"bg-1\""));

        // Messaging the active read-only subagent in /plan succeeds once live.
        assert!(crate::subagents::write_subagent_marker(
            &events_dir,
            subagent_live_file_name(tid, "bg-1").as_deref(),
        ));
        let msg_ro = execute_message_subagent(
            &cfg,
            &mut reg,
            &json!({ "run_id": "bg-1", "text": "focus on permissions" }),
        );
        assert!(!msg_ro.is_error, "{}", msg_ro.content);

        // Messaging a writable subagent (e.g. started before entering /plan) is refused.
        let parent = SubagentParent {
            provider: cfg.provider,
            model: cfg.model.clone(),
            protocol: crate::providers::ProviderProtocol::AnthropicMessages,
            effort: cfg.effort,
            permission_mode: cfg.permission_mode,
            depth: 0,
        };
        let rw_run = reg
            .spawn(
                SubagentSpawnRequest {
                    task: "pre-existing writable".to_string(),
                    read_only: Some(json!(false)),
                    ..Default::default()
                },
                &parent,
                |_| Ok(()),
            )
            .unwrap();
        let msg_rw = execute_message_subagent(
            &cfg,
            &mut reg,
            &json!({ "run_id": rw_run.id, "text": "edit file" }),
        );
        assert!(msg_rw.is_error);
        assert!(msg_rw.content.contains("read-only subagents only"));

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn take_formatted_subagent_results_drains_once_and_tracks_delegated_edits() {
        let root = std::env::temp_dir().join(format!(
            "selt-midturn-sub-{}",
            uuid::Uuid::new_v4().simple()
        ));
        let events_dir = root.join("events");
        std::fs::create_dir_all(&events_dir).unwrap();
        let cfg = test_config(
            &root,
            events_dir.clone(),
            "term-mid",
            Arc::new(AtomicBool::new(false)),
            Some(2_000),
            Some(50),
        );
        let parent = SubagentParent {
            provider: cfg.provider,
            model: cfg.model.clone(),
            protocol: crate::providers::ProviderProtocol::AnthropicMessages,
            effort: cfg.effort,
            permission_mode: cfg.permission_mode,
            depth: 0,
        };
        let mut reg = SubagentRegistry::new();
        let run = reg
            .spawn(
                SubagentSpawnRequest {
                    task: "audit delivery".to_string(),
                    ..Default::default()
                },
                &parent,
                |_| Ok(()),
            )
            .unwrap();
        reg.settle_run_with_details(
            &run.id,
            "Found 4 P1 issues.",
            SubagentOutcome::Settled,
            None,
            None,
            vec!["src/delivery.rs".to_string()],
        )
        .unwrap();

        let mut outbox_seen = BTreeMap::new();
        let mut usages = Vec::new();
        let empty_timeouts = BTreeSet::new();
        let first = take_formatted_subagent_results(
            &cfg,
            &mut reg,
            &mut outbox_seen,
            &mut usages,
            &empty_timeouts,
        )
        .expect("settled subagent must deliver mid-turn");
        assert!(first.delegated_edits);
        assert!(first.text.contains("[Subagent results]"));
        assert!(first.text.contains("Found 4 P1 issues."));
        assert!(first.text.contains("src/delivery.rs"));
        assert!(!reg.has_undelivered_results());

        let second = take_formatted_subagent_results(
            &cfg,
            &mut reg,
            &mut outbox_seen,
            &mut usages,
            &empty_timeouts,
        );
        assert!(second.is_none(), "must not deliver the same run twice");

        let _ = std::fs::remove_dir_all(&root);
    }
}
