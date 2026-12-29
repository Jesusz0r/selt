//! Cross-session live messaging, handoff-completion notifications, and async
//! late-subagent wakeup delivery into `<events_dir>/inbox-<terminal_id>/`.

use std::collections::HashSet;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use selt_runtime::activity::ActivityStatus;
use selt_runtime::cli_server::{CliControlResponse, PendingCliCommand};
use selt_runtime::external_cli::ExternalCli;
use selt_runtime::external_cli::transcript::{
    allowed_transcript_roots_for_cli, format_vt_fallback_session_read,
    read_external_transcript_session, read_last_assistant_message_from_external_transcript,
    summarize_vt_fallback,
};
use selt_runtime::plan_board::{
    BoardNote, BoardNoteKind, BoardNoteUpsertError, BoardSessionEntry, BoardSessionStatus,
    MAX_BOARD_NOTE_BODY_CHARS, MAX_BOARD_SESSION_PATHS, MAX_TASK_DEPS, NewPlanTaskSpec, PlanTask,
    PlanTaskCompleteOutcome, PlanTaskState, PlanWaitMode, PlanWaitTarget, add_plan_tasks,
    blocking_dependencies_for_pending_tasks, claim_plan_task, complete_plan_task,
    compute_dag_parallel_width, delete_board_note, format_contract_notes_summary,
    format_task_invariants_block, is_contract_note, is_contract_or_decision_note,
    normalize_board_topic, normalize_task_id, ready_plan_task_indices, resolve_plan_task_selector,
    submit_plan_task_review, upsert_board_note, validate_claim_plan_task,
};
use selt_runtime::project_claims::AcquireClaimError;
use selt_shared::project_claims::normalize_claim_path;
use selt_shared::project_keys::canonicalize_project_key;
use selt_shared::session_inbox::{
    InboxPromptFooterStyle, MAX_NO_PROGRESS_HOPS, MAX_SESSION_INBOX_BODY_CHARS,
    MAX_SESSION_INBOX_FILE_BYTES, SessionInboxKind, SessionInboxMessage,
    append_session_inbox_message, count_unread_session_inbox, drain_session_inbox,
    format_inbox_messages_for_prompt_with_style, has_pending_session_inbox, peek_session_inbox,
};
use selt_shared::session_meta::read_last_assistant_message_from_bundle;
use selt_shared::subagent_wire::{
    archive_subagent_result_file, remove_subagent_marker, subagent_cancel_file_name,
    subagent_commit_lock_name, subagent_decision_file_name, subagent_inbox_file_name,
    subagent_live_file_name, subagent_marker_exists, subagent_outbox_file_name,
    subagent_result_file_name, subagent_settling_file_name,
};
use selt_terminal::state::{TerminalHandoffParent, TerminalTabKind};
use serde_json::{Value, json};

use crate::app::AppState;
use crate::plan_board_panel::{
    BgExternalHopRecord, BgInboxReadResult, BgReviewerSpawnRequest, BgSessionCloseCheck,
    BgSessionSendOutcome, PeerExchangeEvent, PlanWaitRegistration, ReopenBoardWorkingUpdate,
    WaitBufferEntry, WaitBufferUpdate,
};
use crate::project_claims_ipc::BgReopenNotifyOp;

type PendingPeerEditAck = (String, String, u64);
type ReviewerSpawnResult = Result<(String, Option<String>, String), String>;

static NEXT_PLAN_WAIT_GEN: AtomicU64 = AtomicU64::new(1);

pub(crate) struct BoardNotePostResult {
    pub(crate) note: BoardNote,
    pub(crate) notified: Vec<String>,
    pub(crate) broadcast_suppressed: bool,
    pub(crate) contract_updated: bool,
}

const HANDOFF_SUMMARY_MAX_CHARS: usize = 4_000;
const MAX_RECENT_SESSION_SENDS: usize = 32;
const SESSION_SEND_DEDUPE_TTL: Duration = Duration::from_secs(60);
const MAX_INBOX_TOUCHED_PATHS: usize = 64;
const MAX_INBOX_TOUCHED_PATH_CHARS: usize = 256;
const MAX_DISPLAYED_TOUCHED_PATHS: usize = 20;
const MAX_CLAIM_CONTRACTS_BYTES: usize = 4_096;

fn bound_inbox_touched_paths(paths: &[String]) -> Vec<String> {
    paths
        .iter()
        .filter_map(|raw| {
            let trimmed = raw.trim();
            if trimmed.is_empty()
                || trimmed.contains('\0')
                || trimmed.chars().count() > MAX_INBOX_TOUCHED_PATH_CHARS
            {
                return None;
            }
            Some(trimmed.to_string())
        })
        .take(MAX_INBOX_TOUCHED_PATHS)
        .collect()
}

const MAX_INBOX_BODY_BYTES: usize = 20 * 1024;

fn json_char_encoded_len(ch: char) -> usize {
    match ch {
        '"' | '\\' | '\n' | '\r' | '\t' | '\x08' | '\x0c' => 2,
        c if (c as u32) < 0x20 => 6,
        c => c.len_utf8(),
    }
}

fn json_str_encoded_inner_len(s: &str) -> usize {
    s.chars().map(json_char_encoded_len).sum()
}

fn touched_paths_json_bytes(paths: &[String]) -> usize {
    paths
        .iter()
        .map(|p| json_str_encoded_inner_len(p).saturating_add(3))
        .sum()
}

fn max_body_json_bytes_for_touched(touched: &[String]) -> usize {
    const ENVELOPE_RESERVE: usize = 2_048;
    MAX_SESSION_INBOX_FILE_BYTES
        .saturating_sub(ENVELOPE_RESERVE)
        .saturating_sub(touched_paths_json_bytes(touched))
        .min(MAX_INBOX_BODY_BYTES)
}

fn bound_inbox_body_to_json_budget(body: String, max_json_bytes: usize) -> String {
    const SUFFIX: &str = "\n…(truncated)";
    let max_json_bytes = max_json_bytes.min(MAX_INBOX_BODY_BYTES);
    if body.chars().count() <= MAX_SESSION_INBOX_BODY_CHARS
        && json_str_encoded_inner_len(&body) <= max_json_bytes
    {
        return body;
    }
    let suffix_chars = SUFFIX.chars().count();
    let suffix_json_bytes = json_str_encoded_inner_len(SUFFIX);
    let max_chars = MAX_SESSION_INBOX_BODY_CHARS.saturating_sub(suffix_chars);
    let max_bytes = max_json_bytes.saturating_sub(suffix_json_bytes);
    let mut out = String::new();
    let mut json_bytes_used = 0usize;
    for ch in body.chars().take(max_chars) {
        let ch_json = json_char_encoded_len(ch);
        if json_bytes_used + ch_json > max_bytes {
            break;
        }
        out.push(ch);
        json_bytes_used += ch_json;
    }
    format!("{}{SUFFIX}", out.trim_end())
}

fn bound_inbox_body(body: String) -> String {
    bound_inbox_body_to_json_budget(body, MAX_INBOX_BODY_BYTES)
}

fn sanitize_inbox_untrusted_text(raw: &str) -> String {
    raw.chars()
        .map(|c| {
            if c.is_control() && c != '\n' && c != '\t' {
                ' '
            } else {
                c
            }
        })
        .collect()
}

fn truncate_text_to_budget(text: &str, max_chars: usize, max_bytes: usize) -> String {
    if text.chars().count() <= max_chars && json_str_encoded_inner_len(text) <= max_bytes {
        return text.to_string();
    }
    if max_chars == 0 || max_bytes == 0 {
        return String::new();
    }
    const ELLIPSIS: &str = "…";
    let ellipsis_bytes = ELLIPSIS.len();
    if max_chars == 1 || max_bytes <= ellipsis_bytes {
        let mut out = String::new();
        let mut json_bytes_used = 0usize;
        for ch in text.chars().take(max_chars) {
            let ch_json = json_char_encoded_len(ch);
            if json_bytes_used + ch_json > max_bytes {
                break;
            }
            out.push(ch);
            json_bytes_used += ch_json;
        }
        return out;
    }
    let char_cap = max_chars.saturating_sub(1);
    let byte_cap = max_bytes.saturating_sub(ellipsis_bytes);
    let mut out = String::new();
    let mut json_bytes_used = 0usize;
    for ch in text.chars().take(char_cap) {
        let ch_json = json_char_encoded_len(ch);
        if json_bytes_used + ch_json > byte_cap {
            break;
        }
        out.push(ch);
        json_bytes_used += ch_json;
    }
    let trimmed = out.trim_end();
    format!("{trimmed}{ELLIPSIS}")
}

/// Assemble `prefix + middle + suffix`, truncating ONLY `middle` (respecting both
/// character and JSON-encoded UTF-8 byte budgets) so `prefix` and trusted `suffix`
/// metadata/warnings are never clipped off the end and the serialized inbox file stays
/// strictly below `MAX_SESSION_INBOX_FILE_BYTES`.
fn bound_middle_preserving_affixes(
    prefix: &str,
    middle: &str,
    suffix: &str,
    max_chars: usize,
    max_bytes: usize,
) -> String {
    let affix_chars = prefix
        .chars()
        .count()
        .saturating_add(suffix.chars().count());
    let affix_json_bytes =
        json_str_encoded_inner_len(prefix).saturating_add(json_str_encoded_inner_len(suffix));
    let mid_chars = max_chars.saturating_sub(affix_chars);
    let mid_bytes = max_bytes.saturating_sub(affix_json_bytes);
    let bounded_mid = truncate_text_to_budget(middle, mid_chars, mid_bytes);
    bound_inbox_body_to_json_budget(format!("{prefix}{bounded_mid}{suffix}"), max_bytes)
}

fn format_touched_paths_summary_bounded(
    label: &str,
    touched: &[String],
    max_bytes: usize,
) -> String {
    let mut shown_parts = Vec::new();
    let mut used_bytes = label.len() + 2;
    for path in touched.iter().take(MAX_DISPLAYED_TOUCHED_PATHS) {
        let sep = if shown_parts.is_empty() { 0 } else { 2 };
        let add = sep + path.len();
        if !shown_parts.is_empty() && used_bytes.saturating_add(add) > max_bytes {
            break;
        }
        used_bytes = used_bytes.saturating_add(add);
        shown_parts.push(path.as_str());
    }
    let mut out = format!("{label}: {}", shown_parts.join(", "));
    let hidden = touched.len().saturating_sub(shown_parts.len());
    if hidden > 0 {
        out.push_str(&format!(" (+{hidden} more)"));
    }
    out
}

fn format_touched_paths_summary(label: &str, touched: &[String]) -> String {
    format_touched_paths_summary_bounded(label, touched, 2_048)
}

#[derive(Debug, Clone)]
struct WorkEvidenceSource {
    events_dir: Option<std::path::PathBuf>,
    worker_tid: String,
    is_external_cli: bool,
    worker_cwd: std::path::PathBuf,
    project_root: Option<std::path::PathBuf>,
    sidecar_offset: u64,
    external_touched: Vec<(String, bool)>,
    external_bash_checks: (usize, usize),
}

#[derive(Debug, Clone, Default)]
pub(crate) struct VerifiedWorkEvidence {
    pub(crate) touched_files: Vec<String>,
    pub(crate) test_files_touched: Vec<String>,
    pub(crate) checks_passed: usize,
    pub(crate) checks_failed: usize,
    pub(crate) unverified_edits_warning: bool,
    pub(crate) sidecar_end_offset: Option<u64>,
}

impl VerifiedWorkEvidence {
    fn to_json(&self) -> Value {
        json!({
            "touchedFiles": self.touched_files,
            "testFilesTouched": self.test_files_touched,
            "checksPassed": self.checks_passed,
            "checksFailed": self.checks_failed,
            "unverifiedEditsWarning": self.unverified_edits_warning,
        })
    }

    fn format_review_block(&self) -> String {
        let mut lines = vec!["Host-verified evidence:".to_string()];
        if self.touched_files.is_empty() {
            lines.push("- Touched files (verified): none observed in this round".to_string());
        } else {
            lines.push(format!(
                "- {}",
                format_touched_paths_summary_bounded(
                    "Touched files (verified)",
                    &self.touched_files,
                    1_536,
                )
            ));
        }
        if !self.test_files_touched.is_empty() {
            lines.push(format!(
                "- {}",
                format_touched_paths_summary_bounded(
                    "Test files touched",
                    &self.test_files_touched,
                    1_024,
                )
            ));
        }
        if self.checks_passed > 0 || self.checks_failed > 0 {
            let mut check_line = format!(
                "- Shell checks observed: {} passed, {} failed",
                self.checks_passed, self.checks_failed
            );
            if self.unverified_edits_warning {
                check_line.push_str(
                    " — WARNING: 0 passing shell/test checks observed after edits; verify build & tests before approving",
                );
            }
            lines.push(check_line);
        } else if self.unverified_edits_warning {
            lines.push(
                "- Shell checks observed: 0 passed, 0 failed — WARNING: unverified edits (no passing test/build check observed by host)".to_string(),
            );
        } else {
            lines.push("- Shell checks observed: none".to_string());
        }
        lines.join("\n")
    }
}

fn collect_verified_work_evidence(src: &WorkEvidenceSource) -> VerifiedWorkEvidence {
    let proj_root_dir = src
        .project_root
        .as_deref()
        .filter(|r| !r.as_os_str().is_empty() && r.is_dir());
    let cwd_dir = (!src.worker_cwd.as_os_str().is_empty() && src.worker_cwd.is_dir())
        .then_some(src.worker_cwd.as_path());
    let effective_root = cwd_dir.or(proj_root_dir);

    let (combined_paths, checks_passed, checks_failed, sidecar_end_offset) = if src.is_external_cli
    {
        let mut paths = Vec::new();
        for (p, created_by_write) in &src.external_touched {
            if *created_by_write && (proj_root_dir.is_some() || cwd_dir.is_some()) {
                let exists_in_proj =
                    proj_root_dir.is_some_and(|r| std::fs::symlink_metadata(r.join(p)).is_ok());
                let exists_in_cwd =
                    cwd_dir.is_some_and(|r| std::fs::symlink_metadata(r.join(p)).is_ok());
                if !exists_in_proj && !exists_in_cwd {
                    continue;
                }
            }
            if !paths.contains(p) {
                paths.push(p.clone());
            }
        }
        (
            paths,
            src.external_bash_checks.0,
            src.external_bash_checks.1,
            None,
        )
    } else if let Some(events_dir) = src.events_dir.as_deref() {
        let sidecar = selt_runtime::subagent_host::collect_child_sidecar_summary_from_offset(
            events_dir,
            &src.worker_tid,
            effective_root,
            src.sidecar_offset,
        );
        (
            sidecar.touched_paths,
            sidecar.bash_checks_passed,
            sidecar.bash_checks_failed,
            (sidecar.end_offset > 0).then_some(sidecar.end_offset),
        )
    } else {
        (Vec::new(), 0, 0, None)
    };

    let touched_files = bound_inbox_touched_paths(&combined_paths);
    let test_files_touched: Vec<String> = touched_files
        .iter()
        .filter(|p| selt_runtime::subagent_host::is_likely_test_path(p))
        .cloned()
        .collect();
    let unverified_edits_warning = !touched_files.is_empty() && checks_passed == 0;
    VerifiedWorkEvidence {
        touched_files,
        test_files_touched,
        checks_passed,
        checks_failed,
        unverified_edits_warning,
        sidecar_end_offset,
    }
}

fn format_bounded_invariants_suffix(invariants: &[String]) -> String {
    let Some(block) = format_task_invariants_block(invariants) else {
        return String::new();
    };
    let bounded = truncate_text_to_budget(&sanitize_inbox_untrusted_text(&block), 2_000, 2_500);
    format!("\n\n{bounded}")
}

const MAX_CROSS_MODEL_REVIEWER_BODY_BYTES: usize = 8 * 1024;

fn build_review_body_with_budget(
    idx: usize,
    task: &PlanTask,
    summary: &str,
    evidence: &VerifiedWorkEvidence,
    max_body_bytes: usize,
) -> String {
    let task_tag = task
        .id
        .as_deref()
        .map(|id| format!(" [{id}]"))
        .unwrap_or_default();
    let round_tag = if task.review_round > 0 {
        format!(" (round {})", task.review_round)
    } else {
        String::new()
    };
    let clean_task_text =
        truncate_text_to_budget(&sanitize_inbox_untrusted_text(&task.text), 240, 512);
    let prefix = format!(
        "Plan task #{}{task_tag} ready for review{round_tag}: {clean_task_text}\nWorker summary:\n",
        idx + 1,
    );
    let invariants_suffix = format_bounded_invariants_suffix(&task.invariants);
    let suffix = format!("{invariants_suffix}\n\n{}", evidence.format_review_block());
    let sanitized_summary = sanitize_inbox_untrusted_text(summary);
    bound_middle_preserving_affixes(
        &prefix,
        &sanitized_summary,
        &suffix,
        MAX_SESSION_INBOX_BODY_CHARS,
        max_body_bytes,
    )
}

fn build_review_inbox_body(
    idx: usize,
    task: &PlanTask,
    summary: &str,
    evidence: &VerifiedWorkEvidence,
) -> String {
    // Reserve JSON-escaped overhead for `touched_paths` + envelope so the serialized
    // SessionInboxMessage stays strictly below `MAX_SESSION_INBOX_FILE_BYTES` (32 KiB).
    let max_body_bytes = max_body_json_bytes_for_touched(&evidence.touched_files);
    build_review_body_with_budget(idx, task, summary, evidence, max_body_bytes)
}

fn reviewer_spawn_key(task_index: usize, task_id: Option<&str>) -> String {
    match task_id.map(str::trim).filter(|s| !s.is_empty()) {
        Some(id) => format!("id:{}", id.to_ascii_lowercase()),
        None => format!("idx:{task_index}"),
    }
}

fn build_cross_model_reviewer_prompt(
    idx: usize,
    task: &PlanTask,
    source_tid: &str,
    source_title: &str,
    summary: &str,
    evidence: &VerifiedWorkEvidence,
    is_external_cli: bool,
) -> String {
    let task_tag = task
        .id
        .as_deref()
        .map(|id| format!(" [{id}]"))
        .unwrap_or_default();
    let round_tag = if task.review_round > 0 {
        format!(" (round {})", task.review_round)
    } else {
        String::new()
    };
    let clean_owner_title =
        truncate_text_to_budget(&sanitize_inbox_untrusted_text(source_title), 80, 120);
    let review_body = build_review_body_with_budget(
        idx,
        task,
        summary,
        evidence,
        MAX_CROSS_MODEL_REVIEWER_BODY_BYTES,
    );
    let mut prompt = format!(
        "You are the dedicated cross-model reviewer for Plan Board task #{}{task_tag}{round_tag}.\nTask owner: {clean_owner_title} (`{source_tid}`).\n",
        idx + 1,
    );
    if !task.paths.is_empty() {
        let paths: Vec<String> = task
            .paths
            .iter()
            .map(|p| format!("`{}`", sanitize_inbox_untrusted_text(p)))
            .collect();
        prompt.push_str(&format!("Task paths: {}\n", paths.join(", ")));
    }
    prompt.push('\n');
    prompt.push_str(&review_body);
    prompt.push_str(
        "\n\nReview protocol:\n\
         - Read the modified production and test files on disk line by line against the task requirements, invariants, and published contracts (call `board_read` if any contract is truncated).\n\
         - Run relevant build/lint/test checks if needed to verify correctness. Do not patch the worker's files directly — route fixes back to the owning worker.\n",
    );
    let selector_native = match task.id.as_deref() {
        Some(id) => format!("task_id=\"{id}\""),
        None => format!("task_index={idx}"),
    };
    let selector_cli = match task.id.as_deref() {
        Some(id) => format!("--id {id}"),
        None => format!("--index {idx}"),
    };
    let next_round = task.review_round.saturating_add(1);
    if is_external_cli {
        prompt.push_str(&format!(
            "- If the implementation passes review: call MCP `plan_complete` ({selector_native}, outcome=\"done\") or run `selt board task complete {selector_cli} --outcome done`.\n\
             - If defects or missing tests remain: call MCP `plan_complete` ({selector_native}, outcome=\"reopen\", message=\"<concrete file:line findings and missing tests>\") or run `selt board task complete {selector_cli} --outcome reopen --message \"<concrete file:line findings and missing tests>\"`.\n\
             - Stay open after reopening: when `{source_tid}` resubmits for Round {next_round}, Selt routes it directly to your inbox."
        ));
    } else {
        prompt.push_str(&format!(
            "- If the implementation passes review: call `sessions(action=\"plan_complete\", {selector_native}, outcome=\"done\")`.\n\
             - If defects or missing tests remain: call `sessions(action=\"plan_complete\", {selector_native}, outcome=\"reopen\", message=\"<concrete file:line findings and missing tests>\")`.\n\
             - Stay open after reopening: when `{source_tid}` resubmits for Round {next_round}, Selt routes it directly to your inbox."
        ));
    }
    prompt
}

fn format_review_batch_item(
    task_id: &str,
    task: &PlanTask,
    summary: &str,
    evidence: &VerifiedWorkEvidence,
) -> String {
    let clean_summary = truncate_text_to_budget(&sanitize_inbox_untrusted_text(summary), 240, 512);
    let round_tag = if task.review_round > 0 {
        format!(" (round {})", task.review_round)
    } else {
        String::new()
    };
    let mut line = format!("- [{task_id}] review{round_tag}: {clean_summary}");
    if !evidence.touched_files.is_empty() {
        line.push_str(&format!(
            " | {}",
            format_touched_paths_summary_bounded("files", &evidence.touched_files, 320)
        ));
    }
    if evidence.checks_passed > 0 || evidence.checks_failed > 0 {
        line.push_str(&format!(
            " | checks: {} passed, {} failed",
            evidence.checks_passed, evidence.checks_failed
        ));
    } else if evidence.unverified_edits_warning {
        line.push_str(" | WARNING: 0 passing checks observed after edits");
    }
    if !task.invariants.is_empty() {
        let joined = task
            .invariants
            .iter()
            .map(|inv| sanitize_inbox_untrusted_text(inv))
            .collect::<Vec<_>>()
            .join("; ");
        let bounded_inv = truncate_text_to_budget(&joined, 240, 300);
        line.push_str(&format!(" | invariants: {bounded_inv}"));
    }
    line
}

fn format_consolidated_wait_wake_body(
    headline: &str,
    buffered_outcomes: &[(String, String)],
    remaining_ids: &[String],
    contracts_suffix: &str,
    touched_paths: &[String],
) -> String {
    let mut body = headline.to_string();
    if !buffered_outcomes.is_empty() {
        body.push_str("\n\nBatch results:");
        for (_, line) in buffered_outcomes {
            body.push('\n');
            body.push_str(line);
        }
    }
    if !remaining_ids.is_empty() {
        body.push_str(&format!(
            "\n\nStill in progress: {}",
            remaining_ids.join(", ")
        ));
    }
    let max_body_bytes = max_body_json_bytes_for_touched(touched_paths);
    let safe_contracts = if json_str_encoded_inner_len(contracts_suffix) > max_body_bytes / 2 {
        ""
    } else {
        contracts_suffix
    };
    bound_middle_preserving_affixes(
        "",
        &body,
        safe_contracts,
        MAX_SESSION_INBOX_BODY_CHARS,
        max_body_bytes,
    )
}

fn normalized_message_fingerprint(text: &str) -> u64 {
    const FNV_OFFSET_BASIS: u64 = 0xcbf2_9ce4_8422_2325;
    const FNV_PRIME: u64 = 0x0100_0000_01b3;
    let mut hash = FNV_OFFSET_BASIS;
    let mut pending_space = false;
    let mut wrote_any = false;
    for ch in text.chars() {
        if ch.is_whitespace() {
            if wrote_any {
                pending_space = true;
            }
            continue;
        }
        if pending_space {
            hash ^= u64::from(b' ');
            hash = hash.wrapping_mul(FNV_PRIME);
            pending_space = false;
        }
        for lower in ch.to_lowercase() {
            let mut buf = [0u8; 4];
            for byte in lower.encode_utf8(&mut buf).as_bytes() {
                hash ^= u64::from(*byte);
                hash = hash.wrapping_mul(FNV_PRIME);
            }
        }
        wrote_any = true;
    }
    hash
}

fn non_empty_trimmed(val: Option<&Value>) -> Option<&str> {
    val.and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

fn first_non_empty_trimmed<'a>(cmd: &'a Value, keys: &[&str]) -> Option<&'a str> {
    keys.iter().find_map(|k| non_empty_trimmed(cmd.get(*k)))
}

pub(crate) struct PlanTaskSelector<'a> {
    pub(crate) index: Option<usize>,
    pub(crate) id: Option<&'a str>,
    pub(crate) text: Option<&'a str>,
}

pub(crate) struct ExitedPlanTaskParticipant {
    pub(crate) project_key: String,
    pub(crate) task_id: String,
    pub(crate) task_text: String,
    pub(crate) state: PlanTaskState,
    pub(crate) role: &'static str,
}

pub(crate) fn tab_can_receive_inbox(tab: &selt_terminal::state::TerminalTab) -> bool {
    if tab.exited_code.is_some() || tab.session_ending {
        return false;
    }
    match &tab.kind {
        TerminalTabKind::Agent { .. } => true,
        TerminalTabKind::ExternalCli { id, .. } => {
            tab.hooks_installed
                && selt_runtime::external_cli::ExternalCli::from_id(id).is_some_and(
                    selt_runtime::external_cli::ExternalCli::supports_idle_pty_injection,
                )
        }
        TerminalTabKind::Shell { .. } => false,
    }
}

impl AppState {
    pub(crate) fn is_terminal_busy(&self, terminal_id: &str) -> bool {
        self.terminals
            .activity
            .activity_for(terminal_id)
            .is_some_and(|a| {
                a.run_active
                    || matches!(a.status, ActivityStatus::Working | ActivityStatus::Blocked)
            })
    }

    /// Apply a delivered external inbox batch to `terminal_id`'s canonical
    /// per-pair / per-topic / unattributed hop counters.
    pub(crate) fn apply_external_inbox_hops(
        &mut self,
        terminal_id: &str,
        msgs: &[SessionInboxMessage],
        sync_hook_server: bool,
    ) {
        self.plan_board_ui
            .peer_hop_tracker
            .apply_inbox_batch(terminal_id, msgs);
        if sync_hook_server && let Some(srv) = &self.hook_server {
            srv.apply_inbox_batch(terminal_id, msgs);
        }
    }

    pub(crate) fn set_external_no_progress_hops(&mut self, terminal_id: &str, hops: u8) {
        self.plan_board_ui
            .peer_hop_tracker
            .set_unattributed_hops(terminal_id, hops);
        if let Some(srv) = &self.hook_server {
            srv.set_terminal_hops(terminal_id, hops);
        }
    }

    pub(crate) fn reset_external_peer_pair_hops(&mut self, a: &str, b: &str) {
        self.plan_board_ui.peer_hop_tracker.reset_peer_pair(a, b);
        if let Some(srv) = &self.hook_server {
            srv.reset_peer_pair_hops(a, b);
        }
    }

    /// Record a verified local disk edit by `editor_tid`, bilaterally resetting
    /// every peer pair involving `editor_tid` (without unlocking unrelated stuck
    /// pairs) and advancing `terminal_edit_seq` so cross-process `selt-agent`
    /// peers also observe bilateral progress.
    pub(crate) fn record_terminal_disk_edit_progress(
        &mut self,
        editor_tid: &str,
        edited_paths: &[String],
        sync_hook_server: bool,
    ) {
        if self.worldlines.is_candidate_terminal(editor_tid) {
            return;
        }
        self.plan_board_ui
            .peer_hop_tracker
            .reset_all_for_terminal(editor_tid);
        self.plan_board_ui
            .recent_session_sends
            .retain(|(src, _, _, _)| src != editor_tid);
        let seq = self
            .plan_board_ui
            .terminal_edit_seq
            .entry(editor_tid.to_string())
            .or_insert(0);
        *seq = seq.saturating_add(1);
        for raw_p in edited_paths {
            let p = raw_p.trim();
            if p.is_empty() {
                continue;
            }
            let paths = self
                .plan_board_ui
                .terminal_recent_edit_paths
                .entry(editor_tid.to_string())
                .or_default();
            if !paths.iter().any(|existing| existing == p) {
                if paths.len() >= 8 {
                    paths.remove(0);
                }
                paths.push(p.to_string());
            }
        }
        if sync_hook_server && let Some(srv) = &self.hook_server {
            srv.clear_terminal_hops(editor_tid);
        }
    }

    pub(crate) fn ack_peer_edit_progress(&mut self, editor_tid: &str, observer_tid: &str) {
        self.ack_peer_edit_progress_seq(editor_tid, observer_tid, None);
    }

    pub(crate) fn ack_peer_edit_progress_seq(
        &mut self,
        editor_tid: &str,
        observer_tid: &str,
        seq_opt: Option<u64>,
    ) {
        let current_seq = self
            .plan_board_ui
            .terminal_edit_seq
            .get(editor_tid)
            .copied()
            .unwrap_or(0);
        let seq = seq_opt.map_or(current_seq, |s| s.min(current_seq));
        if seq > 0 {
            self.plan_board_ui
                .pair_acked_edit_seq
                .entry((editor_tid.to_string(), observer_tid.to_string()))
                .and_modify(|prev| *prev = (*prev).max(seq))
                .or_insert(seq);
        }
    }

    pub(crate) fn snapshot_bg_external_hop_record(
        &self,
        source_tid: &str,
        target_key: &str,
        hop: u8,
    ) -> BgExternalHopRecord {
        let source_edit_seq = self
            .plan_board_ui
            .terminal_edit_seq
            .get(source_tid)
            .copied()
            .unwrap_or(0);
        let peer_edit_seq = selt_shared::session_inbox::extract_peer_terminal_from_target_key(
            target_key,
        )
        .map(|peer_tid| {
            let seq = self
                .plan_board_ui
                .terminal_edit_seq
                .get(peer_tid)
                .copied()
                .unwrap_or(0);
            (peer_tid.to_string(), seq)
        });
        BgExternalHopRecord {
            source_tid: source_tid.to_string(),
            target_key: target_key.to_string(),
            hop,
            source_edit_seq,
            peer_edit_seq,
        }
    }

    /// Next outbound hop for one `(source, target_key)` using canonical per-pair
    /// tracking (for peer targets) or per-scope tracking (for topics/review targets),
    /// floored only by truly unattributed hops for `source_tid`.
    fn external_target_next_hop(&self, source_tid: &str, target_key: &str) -> u8 {
        self.plan_board_ui
            .peer_hop_tracker
            .effective_hop_for_target(source_tid, target_key)
            .saturating_add(1)
    }

    /// Record a successful outbound hop for one peer pair or scoped target
    /// and mirror it to `HookServer` so hook-time gating stays in sync.
    pub(crate) fn record_external_target_hop(
        &mut self,
        source_tid: &str,
        target_key: &str,
        next_hop: u8,
    ) {
        self.plan_board_ui
            .peer_hop_tracker
            .record_target_hop(source_tid, target_key, next_hop);
        if let Some(srv) = &self.hook_server {
            srv.record_target_hop(source_tid, target_key, next_hop);
        }
    }

    pub(crate) fn reset_external_hops_on_terminal_enter(&mut self, ev: &rune::KeyEvent) {
        if ev.key == rune::Key::Enter
            && !ev.mods.shift
            && !ev.mods.ctrl
            && !ev.mods.alt
            && !ev.mods.cmd
            && !ev.mods.logo
            && let Some(tid) = self.terminals.active_tab().map(|t| t.id.clone())
        {
            self.set_external_no_progress_hops(&tid, 0);
        }
    }

    pub(crate) fn handle_cli_session_send(&mut self, pending: PendingCliCommand) {
        let cmd = &pending.command;
        let message = cmd
            .get("message")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("");
        if message.is_empty() {
            let _ = pending
                .reply_tx
                .send(CliControlResponse::err("message must not be empty"));
            return;
        }
        if message.contains('\0') {
            let _ = pending.reply_tx.send(CliControlResponse::err(
                "message must not contain NUL bytes",
            ));
            return;
        }
        if message.chars().count() > MAX_SESSION_INBOX_BODY_CHARS {
            let _ = pending.reply_tx.send(CliControlResponse::err(format!(
                "message exceeds {MAX_SESSION_INBOX_BODY_CHARS} characters"
            )));
            return;
        }

        let mut hop: u8 = match cmd.get("hop") {
            None => 1,
            Some(v) => match v.as_u64() {
                Some(n) if (1..=u64::from(MAX_NO_PROGRESS_HOPS) + 1).contains(&n) => n as u8,
                _ => {
                    let _ = pending.reply_tx.send(CliControlResponse::err(format!(
                        "hop must be an integer between 1 and {MAX_NO_PROGRESS_HOPS}"
                    )));
                    return;
                }
            },
        };

        let notify_on_done = cmd
            .get("notifyOnDone")
            .filter(|v| !v.is_null())
            .or_else(|| cmd.get("notify_on_done"))
            .and_then(Value::as_bool)
            .unwrap_or(false);

        let target_session_id =
            first_non_empty_trimmed(cmd, &["targetSessionId", "target_session_id"])
                .map(ToString::to_string);
        let target_terminal_id =
            first_non_empty_trimmed(cmd, &["targetTerminalId", "target_terminal_id"])
                .map(ToString::to_string);

        if target_session_id.is_none() && target_terminal_id.is_none() {
            let _ = pending.reply_tx.send(CliControlResponse::err(
                "session_send requires targetSessionId or targetTerminalId",
            ));
            return;
        }

        let source_tid = first_non_empty_trimmed(
            cmd,
            &["sourceTerminalId", "source_terminal_id", "terminalId"],
        )
        .map(ToString::to_string);
        if source_tid
            .as_deref()
            .is_some_and(|stid| self.worldlines.is_candidate_terminal(stid))
        {
            let _ = pending.reply_tx.send(CliControlResponse::err(
                "Cannot mutate the Plan Board or sibling sessions from an isolated Worldline candidate terminal.",
            ));
            return;
        }
        let source_sid = first_non_empty_trimmed(cmd, &["sourceSessionId", "source_session_id"])
            .map(ToString::to_string);
        let explicit_project = first_non_empty_trimmed(cmd, &["projectKey", "project_key"])
            .map(canonicalize_project_key);

        let source_tab_info = if let Some(stid) = source_tid.as_deref() {
            let Some(tab) = self.terminals.tabs.iter().find(|t| t.id == stid) else {
                let _ = pending
                    .reply_tx
                    .send(CliControlResponse::err("Source terminal not found"));
                return;
            };
            if tab.exited_code.is_some() || tab.session_ending {
                let _ = pending.reply_tx.send(CliControlResponse::err(
                    "Source terminal has already exited",
                ));
                return;
            }
            let sid = match &tab.kind {
                TerminalTabKind::Agent { session_id, .. }
                | TerminalTabKind::ExternalCli { session_id, .. } => session_id.clone(),
                TerminalTabKind::Shell { .. } => None,
            };
            Some((
                tab.project_key.clone(),
                tab.title.clone(),
                tab_can_receive_inbox(tab),
                sid,
            ))
        } else {
            None
        };
        let source_project = source_tab_info
            .as_ref()
            .map(|(pk, _, _, _)| pk.clone())
            .or(explicit_project)
            .unwrap_or_else(|| self.active_project_key());
        let source_title = source_tab_info
            .as_ref()
            .map(|(_, title, _, _)| title.clone());
        let source_can_receive_done = source_tab_info
            .as_ref()
            .is_some_and(|(_, _, can_recv, _)| *can_recv);
        let source_sid = source_sid.or_else(|| {
            source_tab_info
                .as_ref()
                .and_then(|(_, _, _, sid)| sid.clone())
        });

        if self.is_collab_paused(&source_project) {
            let _ = pending.reply_tx.send(CliControlResponse::err(
                "Agent collaboration is paused for this project. Resume collaboration in the Plan Board to re-enable peer messaging.",
            ));
            return;
        }

        let redacted_message = self.secret_vault.redact_str(message);
        let message = redacted_message.as_str();

        let target_idx = self.terminals.tabs.iter().position(|t| {
            if let Some(ref tid) = target_terminal_id {
                return t.id == *tid;
            }
            if let Some(ref sid) = target_session_id {
                return matches!(
                    &t.kind,
                    TerminalTabKind::Agent {
                        session_id: Some(s),
                        ..
                    } | TerminalTabKind::ExternalCli {
                        session_id: Some(s),
                        ..
                    } if s == sid
                );
            }
            false
        });
        let Some(target_idx) = target_idx else {
            let _ = pending
                .reply_tx
                .send(CliControlResponse::err("Target session is not open"));
            return;
        };

        let (target_tid, target_sid, target_title, target_hooks_seen) = {
            let target = &self.terminals.tabs[target_idx];
            if target.project_key != source_project {
                let _ = pending.reply_tx.send(CliControlResponse::err(
                    "Cannot send messages across different projects",
                ));
                return;
            }
            if self.worldlines.is_candidate_terminal(&target.id) {
                let _ = pending.reply_tx.send(CliControlResponse::err(
                    "Cannot send peer messages into an isolated Worldline candidate terminal.",
                ));
                return;
            }
            let target_sid = match &target.kind {
                TerminalTabKind::Agent { session_id, .. } => session_id.clone(),
                TerminalTabKind::ExternalCli { session_id, .. } => session_id.clone(),
                TerminalTabKind::Shell { .. } => None,
            };
            if source_tid.as_deref() == Some(target.id.as_str())
                || (source_sid.is_some() && source_sid == target_sid)
            {
                let _ = pending.reply_tx.send(CliControlResponse::err(
                    "Cannot send a message to the same session",
                ));
                return;
            }
            if target.exited_code.is_some() {
                let _ = pending
                    .reply_tx
                    .send(CliControlResponse::err("Target session has already exited"));
                return;
            }
            if !tab_can_receive_inbox(target) {
                let err = if matches!(target.kind, TerminalTabKind::ExternalCli { .. }) {
                    "Target external CLI session does not support inbox delivery (requires hooks installed; coordinate via Plan Board notes)"
                } else {
                    "Target terminal is not a live Selt agent session"
                };
                let _ = pending.reply_tx.send(CliControlResponse::err(err));
                return;
            }
            let target_hooks_seen = matches!(target.kind, TerminalTabKind::ExternalCli { .. })
                .then_some(target.hooks_seen);
            (
                target.id.clone(),
                target_sid,
                target.title.clone(),
                target_hooks_seen,
            )
        };

        let Some(events_dir) = self.terminals.events_dir().cloned() else {
            let _ = pending.reply_tx.send(CliControlResponse::err(
                "Session messaging inbox is unavailable (no events directory)",
            ));
            return;
        };

        let now = Instant::now();
        self.plan_board_ui
            .recent_session_sends
            .retain(|(_, _, _, ts)| now.duration_since(*ts) < SESSION_SEND_DEDUPE_TTL);
        if let Some(ref stid) = source_tid {
            // Receiving a reply from target clears reverse entries so the coordinator isn't blocked.
            self.plan_board_ui
                .recent_session_sends
                .retain(|(src, dst, _, _)| !(src == &target_tid && dst == stid));
        }

        let dedupe_key = source_tid.as_ref().map(|stid| {
            (
                stid.clone(),
                target_tid.clone(),
                normalized_message_fingerprint(message),
            )
        });
        if let Some(ref key) = dedupe_key
            && self
                .plan_board_ui
                .recent_session_sends
                .iter()
                .any(|(src, dst, fp, _)| src == &key.0 && dst == &key.1 && *fp == key.2)
        {
            let _ = pending.reply_tx.send(CliControlResponse::ok_msg(
                format!("Skipped duplicate message to {target_title} ({target_tid})"),
                Some(json!({
                    "targetTerminalId": target_tid,
                    "targetSessionId": target_sid,
                    "deduplicated": true,
                    "hop": hop,
                    "notifyOnDone": false,
                })),
            ));
            return;
        }

        let mut sender_made_progress = false;
        let mut sender_bilateral_touched: Vec<String> = Vec::new();
        let mut pending_hop_record: Option<BgExternalHopRecord> = None;
        let mut pending_ack_pairs: Vec<(String, String, Option<u64>)> = Vec::new();
        if let Some(ref stid) = source_tid {
            let target_key = format!("peer:{target_tid}");
            // If `stid` itself edited disk since `target_tid` last heard from `stid`,
            // treat this DM as bilateral edit progress (`hop == 0`, `peer_made_progress = true`,
            // plus recent verified paths) instead of charging a zero-edit hop.
            let src_seq = self
                .plan_board_ui
                .terminal_edit_seq
                .get(stid)
                .copied()
                .unwrap_or(0);
            let acked_src = self
                .plan_board_ui
                .pair_acked_edit_seq
                .get(&(stid.clone(), target_tid.clone()))
                .copied()
                .unwrap_or(0);
            if src_seq > acked_src {
                sender_made_progress = true;
                hop = 0;
                pending_ack_pairs.push((stid.clone(), target_tid.clone(), Some(src_seq)));
                if let Some(paths) = self.plan_board_ui.terminal_recent_edit_paths.get(stid) {
                    sender_bilateral_touched = bound_inbox_touched_paths(paths);
                }
            } else {
                match self.enforce_peer_hop_limit(
                    stid,
                    &target_key,
                    hop,
                    "session message",
                    "edit a file or wait for user input before sending more messages",
                ) {
                    Ok((next_hop, peer_ack)) => {
                        hop = next_hop;
                        if let Some((editor, observer, seq)) = peer_ack {
                            pending_ack_pairs.push((editor, observer, Some(seq)));
                        }
                        pending_hop_record =
                            Some(self.snapshot_bg_external_hop_record(stid, &target_key, hop));
                    }
                    Err(err) => {
                        let _ = pending.reply_tx.send(CliControlResponse::err(err));
                        return;
                    }
                }
            }
        } else if hop > MAX_NO_PROGRESS_HOPS {
            let _ = pending.reply_tx.send(CliControlResponse::err(format!(
                "hop must be an integer between 1 and {MAX_NO_PROGRESS_HOPS}"
            )));
            return;
        }

        let (arm_parent, disarm_parent_tid, rollback_waiter_tid, reset_evidence_on_ok) =
            if notify_on_done
                && source_can_receive_done
                && let Some(ref stid) = source_tid
            {
                let target = &mut self.terminals.tabs[target_idx];
                let was_any_armed = target
                    .handoff_parent
                    .as_ref()
                    .is_some_and(|hp| hp.notify_on_settle)
                    || target.settle_waiters.iter().any(|w| w.notify_on_settle);
                let already_waiter = target.settle_waiters.iter().any(|w| w.terminal_id == *stid);
                let was_primary_armed = target
                    .handoff_parent
                    .as_ref()
                    .is_some_and(|hp| hp.terminal_id == *stid && hp.notify_on_settle);
                let (armed, rearmed_primary) =
                    target.rearm_or_add_settle_waiter(TerminalHandoffParent {
                        terminal_id: stid.clone(),
                        session_id: source_sid.clone(),
                        notify_on_settle: true,
                    });
                let disarm_parent = (rearmed_primary && !was_primary_armed).then(|| stid.clone());
                let rollback_waiter =
                    (armed && !rearmed_primary && !already_waiter).then(|| stid.clone());
                (
                    armed,
                    disarm_parent,
                    rollback_waiter,
                    armed && !was_any_armed,
                )
            } else {
                (false, None, None, false)
            };

        let peer_exchange = PeerExchangeEvent::new(
            source_project.clone(),
            source_tid.clone(),
            source_title.clone().unwrap_or_else(|| "Agent".to_string()),
            target_tid.clone(),
            target_title.clone(),
            message,
        );
        let mut msg = SessionInboxMessage::new(SessionInboxKind::SessionMessage, message);
        msg.from_session_id = source_sid;
        msg.from_terminal_id = source_tid;
        msg.from_title = source_title;
        if sender_made_progress {
            msg.peer_made_progress = true;
            msg.touched_paths = sender_bilateral_touched;
            msg.hop = 0;
        } else {
            msg.hop = hop;
        }

        let ok_msg_text = if target_hooks_seen == Some(false) {
            format!(
                "Queued message to {target_title} ({target_tid}) — note: external CLI has not reported any hooks yet (ensure hooks are trusted/active or have it run 'selt inbox')"
            )
        } else {
            format!("Sent message to {target_title} ({target_tid})")
        };
        if let Some(wake) = self.bg_wake.clone() {
            self.arm_collab_grace(&source_project);
            self.inc_pending_inbox_write(&target_tid);
            let target_tid_rollback = target_tid.clone();
            let disarm_parent_rollback = disarm_parent_tid.clone();
            let rollback_waiter_rollback = rollback_waiter_tid.clone();
            let reply_tx = pending.reply_tx;
            let outcome_tx = self.plan_board_ui.bg_session_send_tx.clone();
            let inbox_tx = self.plan_board_ui.bg_external_inbox_tx.clone();
            let target_tid_for_outcome = target_tid.clone();
            let reply_tx_err = reply_tx.clone();
            let spawn_res = std::thread::Builder::new()
                .name("selt-session-send".into())
                .spawn(move || {
                    let round_eof = if reset_evidence_on_ok {
                        selt_runtime::subagent_host::sidecar_complete_eof_offset(
                            &events_dir,
                            &target_tid,
                        )
                    } else {
                        0
                    };
                    let (ok, resp) =
                        match append_session_inbox_message(&events_dir, &target_tid, &msg) {
                            Ok(msg_id) => {
                                let _ = inbox_tx.send(crate::external_inbox::BgInboxEnqueued {
                                    terminal_id: target_tid.clone(),
                                    added: 1,
                                    enqueued_at: Instant::now(),
                                });
                                let mut payload = json!({
                                    "targetTerminalId": target_tid,
                                    "targetSessionId": target_sid,
                                    "messageId": msg_id,
                                    "hop": hop,
                                    "notifyOnDone": arm_parent,
                                });
                                if let Some(seen) = target_hooks_seen {
                                    payload["hooksSeen"] = json!(seen);
                                }
                                (true, CliControlResponse::ok_msg(ok_msg_text, Some(payload)))
                            }
                            Err(err) => {
                                let _ = inbox_tx.send(crate::external_inbox::BgInboxEnqueued {
                                    terminal_id: target_tid.clone(),
                                    added: 0,
                                    enqueued_at: Instant::now(),
                                });
                                (false, CliControlResponse::err(err))
                            }
                        };
                    let advance_round_sidecar_offset =
                        (ok && reset_evidence_on_ok && round_eof > 0)
                            .then(|| (target_tid_for_outcome.clone(), round_eof));
                    let reset_round_evidence_tid =
                        (ok && reset_evidence_on_ok).then(|| target_tid_for_outcome.clone());
                    let _ = outcome_tx.send(BgSessionSendOutcome {
                        ok,
                        target_tid: target_tid_for_outcome,
                        dedupe_key,
                        rollback_waiter_tid,
                        disarm_parent_tid,
                        peer_exchange: ok.then_some(peer_exchange),
                        reopen_working: None,
                        external_hop_record: if ok { pending_hop_record } else { None },
                        reset_reviewer_hops_pairs: Vec::new(),
                        ack_peer_edit_pairs: if ok { pending_ack_pairs } else { Vec::new() },
                        record_review_sidecar_offset: None,
                        advance_round_sidecar_offset,
                        reset_round_evidence_tid,
                        append_wait_buffer: None,
                    });
                    let _ = reply_tx.send(resp);
                    wake();
                });
            if spawn_res.is_err() {
                self.dec_pending_inbox_write(&target_tid_rollback);
                self.rollback_settle_waiter_for_terminal(
                    &target_tid_rollback,
                    disarm_parent_rollback.as_deref(),
                    rollback_waiter_rollback.as_deref(),
                );
                let _ = reply_tx_err.send(CliControlResponse::err(
                    "failed to spawn session send thread",
                ));
            }
        } else {
            let round_eof = if reset_evidence_on_ok {
                selt_runtime::subagent_host::sidecar_complete_eof_offset(&events_dir, &target_tid)
            } else {
                0
            };
            let resp = match append_session_inbox_message(&events_dir, &target_tid, &msg) {
                Ok(msg_id) => {
                    if reset_evidence_on_ok {
                        self.reset_terminal_round_evidence(&target_tid);
                        if round_eof > 0 {
                            self.plan_board_ui
                                .terminal_round_sidecar_offset
                                .entry(target_tid.clone())
                                .and_modify(|prev| *prev = (*prev).max(round_eof))
                                .or_insert(round_eof);
                        }
                    }
                    self.note_external_inbox_enqueued(&target_tid, 1);
                    if let Some((src, dst, fp)) = dedupe_key {
                        while self.plan_board_ui.recent_session_sends.len()
                            >= MAX_RECENT_SESSION_SENDS
                        {
                            self.plan_board_ui.recent_session_sends.pop_front();
                        }
                        self.plan_board_ui
                            .recent_session_sends
                            .push_back((src, dst, fp, now));
                    }
                    self.record_peer_exchange(peer_exchange);
                    if let Some(rec) = pending_hop_record {
                        self.record_external_target_hop(&rec.source_tid, &rec.target_key, rec.hop);
                    }
                    for (editor, observer, seq) in pending_ack_pairs {
                        self.ack_peer_edit_progress_seq(&editor, &observer, seq);
                    }
                    let mut payload = json!({
                        "targetTerminalId": target_tid,
                        "targetSessionId": target_sid,
                        "messageId": msg_id,
                        "hop": hop,
                        "notifyOnDone": arm_parent,
                    });
                    if let Some(seen) = target_hooks_seen {
                        payload["hooksSeen"] = json!(seen);
                    }
                    CliControlResponse::ok_msg(ok_msg_text, Some(payload))
                }
                Err(err) => {
                    if let Some(dtid) = disarm_parent_tid {
                        if let Some(ref mut hp) = self.terminals.tabs[target_idx].handoff_parent
                            && hp.terminal_id == dtid
                        {
                            hp.notify_on_settle = false;
                        }
                    } else if let Some(rtid) = rollback_waiter_tid {
                        self.terminals.tabs[target_idx]
                            .settle_waiters
                            .retain(|w| w.terminal_id != rtid);
                    }
                    CliControlResponse::err(err)
                }
            };
            let _ = pending.reply_tx.send(resp);
        }
    }

    pub(crate) fn handle_cli_session_close(&mut self, pending: PendingCliCommand) {
        let cmd = &pending.command;
        let target_session_id =
            first_non_empty_trimmed(cmd, &["targetSessionId", "target_session_id"])
                .map(ToString::to_string);
        let target_terminal_id =
            first_non_empty_trimmed(cmd, &["targetTerminalId", "target_terminal_id"])
                .map(ToString::to_string);

        if target_session_id.is_none() && target_terminal_id.is_none() {
            let _ = pending.reply_tx.send(CliControlResponse::err(
                "session_close requires targetSessionId or targetTerminalId",
            ));
            return;
        }

        let source_tid = first_non_empty_trimmed(
            cmd,
            &["sourceTerminalId", "source_terminal_id", "terminalId"],
        )
        .map(ToString::to_string);
        if source_tid
            .as_deref()
            .is_some_and(|stid| self.worldlines.is_candidate_terminal(stid))
        {
            let _ = pending.reply_tx.send(CliControlResponse::err(
                "Cannot mutate the Plan Board or sibling sessions from an isolated Worldline candidate terminal.",
            ));
            return;
        }
        let source_sid = first_non_empty_trimmed(cmd, &["sourceSessionId", "source_session_id"])
            .map(ToString::to_string);
        let explicit_project = first_non_empty_trimmed(cmd, &["projectKey", "project_key"])
            .map(canonicalize_project_key);
        let force = cmd.get("force").and_then(Value::as_bool).unwrap_or(false);

        let source_tab_project = if let Some(stid) = source_tid.as_deref() {
            let Some(tab) = self.terminals.tabs.iter().find(|t| t.id == stid) else {
                let _ = pending
                    .reply_tx
                    .send(CliControlResponse::err("Source terminal not found"));
                return;
            };
            if tab.exited_code.is_some() || tab.session_ending {
                let _ = pending.reply_tx.send(CliControlResponse::err(
                    "Source terminal has already exited",
                ));
                return;
            }
            Some(tab.project_key.clone())
        } else {
            None
        };
        let source_project = source_tab_project
            .or(explicit_project)
            .unwrap_or_else(|| self.active_project_key());

        let target_idx = self.terminals.tabs.iter().position(|t| {
            if t.project_key != source_project {
                return false;
            }
            let tid_matches = target_terminal_id.as_deref().is_none_or(|tid| t.id == tid);
            let sid_matches = target_session_id.as_deref().is_none_or(|sid| {
                matches!(
                    &t.kind,
                    TerminalTabKind::Agent {
                        session_id: Some(s),
                        ..
                    } | TerminalTabKind::ExternalCli {
                        session_id: Some(s),
                        ..
                    } if s == sid
                )
            });
            tid_matches && sid_matches
        });
        let Some(target_idx) = target_idx else {
            let _ = pending
                .reply_tx
                .send(CliControlResponse::err("Target session is not open"));
            return;
        };

        let (
            target_tid,
            target_sid,
            target_title,
            target_exited,
            target_can_receive_inbox,
            target_is_external,
        ) = {
            let target = &self.terminals.tabs[target_idx];
            if matches!(target.kind, TerminalTabKind::Shell { .. }) {
                let _ = pending.reply_tx.send(CliControlResponse::err(
                    "Target terminal is a shell tab; only agent/CLI session tabs can be closed",
                ));
                return;
            }
            let target_sid = match &target.kind {
                TerminalTabKind::Agent { session_id, .. }
                | TerminalTabKind::ExternalCli { session_id, .. } => session_id.clone(),
                TerminalTabKind::Shell { .. } => None,
            };
            (
                target.id.clone(),
                target_sid,
                target.title.clone(),
                target.exited_code.is_some(),
                tab_can_receive_inbox(target),
                matches!(target.kind, TerminalTabKind::ExternalCli { .. }),
            )
        };

        if source_tid.as_deref() == Some(target_tid.as_str())
            || (source_sid.is_some() && source_sid == target_sid)
        {
            let _ = pending
                .reply_tx
                .send(CliControlResponse::err("Cannot close your own session tab"));
            return;
        }

        if let Some(reason) = self.session_close_ownership_error(
            target_idx,
            source_tid.as_deref(),
            source_sid.as_deref(),
        ) {
            let _ = pending.reply_tx.send(CliControlResponse::err(reason));
            return;
        }

        if !force {
            if let Some(reason) = self.session_close_active_reason(target_idx) {
                let _ = pending.reply_tx.send(CliControlResponse::err(reason));
                return;
            }
            if !target_exited && target_can_receive_inbox {
                if target_is_external {
                    if self.external_tab_has_pending_inbox_work(&target_tid) {
                        let _ = pending.reply_tx.send(CliControlResponse::err(format!(
                            "Target session '{target_title}' ({target_tid}) has unread inbox messages; wait for it to process them or pass force=true to close it"
                        )));
                        return;
                    }
                } else if let Some(events_dir) = self.terminals.events_dir().cloned() {
                    if let Some(wake) = self.bg_wake.clone() {
                        let check_tx = self.plan_board_ui.bg_session_close_tx.clone();
                        let target_tid_bg = target_tid.clone();
                        let reply_tx = pending.reply_tx;
                        let _ = std::thread::Builder::new()
                            .name("selt-session-close-check".into())
                            .spawn(move || {
                                let has_pending_inbox =
                                    has_pending_session_inbox(&events_dir, &target_tid_bg);
                                let _ = check_tx.send(BgSessionCloseCheck {
                                    target_tid: target_tid_bg,
                                    source_project,
                                    source_tid,
                                    source_sid,
                                    has_pending_inbox,
                                    reply_tx,
                                });
                                wake();
                            });
                        return;
                    }
                    if has_pending_session_inbox(&events_dir, &target_tid) {
                        let _ = pending.reply_tx.send(CliControlResponse::err(format!(
                            "Target session '{target_title}' ({target_tid}) has unread inbox messages; wait for it to process them or pass force=true to close it"
                        )));
                        return;
                    }
                }
            }
        }

        self.finish_cli_session_close(
            target_idx,
            source_tid.as_deref(),
            source_sid.as_deref(),
            force,
            pending.reply_tx,
        );
    }

    pub(crate) fn session_parent_terminal_id(
        &self,
        terminal_id: &str,
        project_key: &str,
    ) -> Option<String> {
        self.plan_board_ui
            .board_sessions
            .iter()
            .find(|s| s.project_key == project_key && s.terminal_id == terminal_id)
            .and_then(|m| m.parent_terminal_id.clone())
            .or_else(|| {
                self.terminals
                    .tabs
                    .iter()
                    .find(|t| t.id == terminal_id && t.project_key == project_key)
                    .and_then(|t| t.handoff_parent.as_ref().map(|p| p.terminal_id.clone()))
            })
            .filter(|pid| !pid.is_empty() && pid != terminal_id)
    }

    pub(crate) fn session_handoff_depth(&self, terminal_id: &str, project_key: &str) -> usize {
        let mut depth = 0usize;
        let mut visited = HashSet::new();
        visited.insert(terminal_id.to_string());
        let mut cur = terminal_id.to_string();
        while let Some(parent) = self.session_parent_terminal_id(&cur, project_key) {
            if !visited.insert(parent.clone()) {
                break;
            }
            depth += 1;
            cur = parent;
        }
        depth
    }

    pub(crate) fn notify_existing_handoff_siblings(
        &mut self,
        project_key: &str,
        parent_tid: &str,
        new_tid: &str,
        new_sid: Option<&str>,
        new_title: &str,
        new_paths: &[String],
    ) {
        if self.is_collab_paused(project_key) {
            return;
        }
        let Some(events_dir) = self.terminals.events_dir().cloned() else {
            return;
        };
        let sibling_tids: Vec<String> = self
            .terminals
            .tabs
            .iter()
            .filter(|t| {
                if t.project_key != project_key || t.id == new_tid || !tab_can_receive_inbox(t) {
                    return false;
                }
                if self
                    .session_parent_terminal_id(&t.id, project_key)
                    .as_deref()
                    != Some(parent_tid)
                {
                    return false;
                }
                self.plan_board_ui.board_sessions.iter().any(|s| {
                    s.project_key == project_key
                        && s.terminal_id == t.id
                        && matches!(
                            s.status,
                            BoardSessionStatus::Working | BoardSessionStatus::StandBy
                        )
                }) || self.is_terminal_busy(&t.id)
            })
            .map(|t| t.id.clone())
            .collect();
        if sibling_tids.is_empty() {
            return;
        }
        let paths_desc = if new_paths.is_empty() {
            "none".to_string()
        } else {
            new_paths.join(", ")
        };
        let sid_desc = new_sid.unwrap_or("pending");
        let body = format!(
            "New sibling worker started: {new_title} (terminalId={new_tid}, sessionId={sid_desc}, paths=[{paths_desc}]). Coordinate via Plan Board notes or session_send."
        );
        let mut msg = SessionInboxMessage::new(SessionInboxKind::BoardNote, body);
        msg.topic = Some("peer-roster".to_string());
        msg.from_terminal_id = None;
        msg.from_session_id = None;
        msg.from_title = Some("Selt".to_string());
        msg.hop = 0;

        let writes = sibling_tids
            .into_iter()
            .map(|tid| (tid, msg.clone()))
            .collect();
        self.dispatch_inbox_writes("selt-peer-roster", Some(project_key), events_dir, writes);
    }

    fn session_close_ownership_error(
        &self,
        target_idx: usize,
        source_tid: Option<&str>,
        source_sid: Option<&str>,
    ) -> Option<String> {
        let target = &self.terminals.tabs[target_idx];
        let target_project = target.project_key.as_str();
        let Some(first_parent) = self.session_parent_terminal_id(&target.id, target_project) else {
            return Some(format!(
                "Cannot close primary session '{}' ({}); only child sub-sessions can be closed by agents",
                target.title, target.id
            ));
        };

        let caller_tid = source_tid.map(ToString::to_string).or_else(|| {
            let sid = source_sid?;
            self.terminals.tabs.iter().find_map(|t| {
                if t.project_key != target_project {
                    return None;
                }
                let matches = matches!(
                    &t.kind,
                    TerminalTabKind::Agent {
                        session_id: Some(s),
                        ..
                    } | TerminalTabKind::ExternalCli {
                        session_id: Some(s),
                        ..
                    } if s == sid
                );
                matches.then(|| t.id.clone())
            })
        });
        let Some(caller_tid) = caller_tid else {
            return Some(
                "Cannot verify caller session ownership; specify sourceTerminalId or sourceSessionId to close a child sub-session"
                    .to_string(),
            );
        };

        let mut visited = HashSet::new();
        visited.insert(target.id.clone());
        let mut cur = first_parent;
        let mut root_ancestor = cur.clone();
        while visited.insert(cur.clone()) {
            if cur == caller_tid {
                return None;
            }
            root_ancestor = cur.clone();
            if let Some(next_parent) = self.session_parent_terminal_id(&cur, target_project) {
                cur = next_parent;
            } else {
                break;
            }
        }

        let caller_is_live_primary = self.terminals.tabs.iter().any(|t| {
            t.id == caller_tid && t.project_key == target_project && t.exited_code.is_none()
        }) && self
            .session_parent_terminal_id(&caller_tid, target_project)
            .is_none();
        let root_ancestor_open = self.terminals.tabs.iter().any(|t| {
            t.id == root_ancestor && t.project_key == target_project && t.exited_code.is_none()
        });
        if caller_is_live_primary && !root_ancestor_open {
            return None;
        }

        Some(format!(
            "Cannot close session '{}' ({}): agents may only close their own descendant sub-sessions (or orphaned sub-sessions from a primary session)",
            target.title, target.id
        ))
    }

    fn session_close_active_reason(&self, target_idx: usize) -> Option<String> {
        let target = &self.terminals.tabs[target_idx];
        if target.exited_code.is_some() {
            return None;
        }
        let target_tid = &target.id;
        let target_title = &target.title;
        let is_standing_by = self
            .plan_board_ui
            .board_sessions
            .iter()
            .any(|s| s.terminal_id == *target_tid && s.status == BoardSessionStatus::StandBy);
        if is_standing_by {
            return Some(format!(
                "Target session '{target_title}' ({target_tid}) is standing by waiting on dependencies; wait for it to finish or pass force=true to close it"
            ));
        }

        let is_running =
            self.is_terminal_busy(target_tid)
                || self.plan_board_ui.board_sessions.iter().any(|s| {
                    s.terminal_id == *target_tid && s.status == BoardSessionStatus::Working
                });
        if is_running {
            return Some(format!(
                "Target session '{target_title}' ({target_tid}) is still running; wait for it to finish or pass force=true to close it"
            ));
        }

        let has_active_subagents = !self
            .plan_board_ui
            .subagent_host
            .active_runs_for(target_tid)
            .is_empty()
            || self
                .plan_board_ui
                .pending_approvals
                .iter()
                .any(|req| req.parent_terminal_id == *target_tid)
            || self
                .plan_board_ui
                .pending_async_subagent_wakeups
                .iter()
                .any(|(ptid, _, _)| ptid == target_tid);
        if has_active_subagents {
            return Some(format!(
                "Target session '{target_title}' ({target_tid}) still has active background subagents or pending approvals; wait for them to finish or pass force=true to close it"
            ));
        }

        if matches!(target.kind, TerminalTabKind::ExternalCli { .. }) {
            let board_finished = self.plan_board_ui.board_sessions.iter().any(|s| {
                s.terminal_id == *target_tid
                    && matches!(
                        s.status,
                        BoardSessionStatus::Done | BoardSessionStatus::Failed
                    )
            });
            let activity_unknown = self
                .terminals
                .activity
                .activity_for(target_tid)
                .is_none_or(|a| a.status == ActivityStatus::Unknown);
            if !board_finished && activity_unknown {
                return Some(format!(
                    "Target external CLI session '{target_title}' ({target_tid}) is still open and its idle state cannot be verified; pass force=true to close it"
                ));
            }
        }

        None
    }

    pub(crate) fn complete_bg_session_close_check(&mut self, check: BgSessionCloseCheck) {
        let Some(target_idx) = self
            .terminals
            .tabs
            .iter()
            .position(|t| t.id == check.target_tid && t.project_key == check.source_project)
        else {
            let _ = check
                .reply_tx
                .send(CliControlResponse::err("Target session is not open"));
            return;
        };

        let target_sid = match &self.terminals.tabs[target_idx].kind {
            TerminalTabKind::Agent { session_id, .. } => session_id.clone(),
            TerminalTabKind::ExternalCli { session_id, .. } => session_id.clone(),
            TerminalTabKind::Shell { .. } => {
                let _ = check.reply_tx.send(CliControlResponse::err(
                    "Target terminal is a shell tab; only agent/CLI session tabs can be closed",
                ));
                return;
            }
        };

        if check.source_tid.as_deref() == Some(check.target_tid.as_str())
            || (check.source_sid.is_some() && check.source_sid == target_sid)
        {
            let _ = check
                .reply_tx
                .send(CliControlResponse::err("Cannot close your own session tab"));
            return;
        }

        if let Some(reason) = self.session_close_ownership_error(
            target_idx,
            check.source_tid.as_deref(),
            check.source_sid.as_deref(),
        ) {
            let _ = check.reply_tx.send(CliControlResponse::err(reason));
            return;
        }

        if let Some(reason) = self.session_close_active_reason(target_idx) {
            let _ = check.reply_tx.send(CliControlResponse::err(reason));
            return;
        }

        if check.has_pending_inbox && self.terminals.tabs[target_idx].exited_code.is_none() {
            let target = &self.terminals.tabs[target_idx];
            let _ = check.reply_tx.send(CliControlResponse::err(format!(
                "Target session '{}' ({}) has unread inbox messages; wait for it to process them or pass force=true to close it",
                target.title, target.id
            )));
            return;
        }

        self.finish_cli_session_close(
            target_idx,
            check.source_tid.as_deref(),
            check.source_sid.as_deref(),
            false,
            check.reply_tx,
        );
    }

    fn finish_cli_session_close(
        &mut self,
        target_idx: usize,
        source_tid: Option<&str>,
        source_sid: Option<&str>,
        force: bool,
        reply_tx: mpsc::Sender<CliControlResponse>,
    ) {
        let (target_tid, target_sid, target_title) = {
            let target = &self.terminals.tabs[target_idx];
            let target_sid = match &target.kind {
                TerminalTabKind::Agent { session_id, .. } => session_id.clone(),
                TerminalTabKind::ExternalCli { session_id, .. } => session_id.clone(),
                TerminalTabKind::Shell { .. } => None,
            };
            (target.id.clone(), target_sid, target.title.clone())
        };

        if source_tid.is_some() || source_sid.is_some() {
            let target = &mut self.terminals.tabs[target_idx];
            let matches_caller = |hp: &TerminalHandoffParent| {
                if let Some(stid) = source_tid {
                    hp.terminal_id == stid
                } else {
                    source_sid.is_some() && hp.session_id.as_deref() == source_sid
                }
            };
            if let Some(ref mut hp) = target.handoff_parent
                && matches_caller(hp)
            {
                hp.notify_on_settle = false;
            }
            target.settle_waiters.retain(|w| !matches_caller(w));
        }

        self.close_terminal_tab_by_index(target_idx);

        let _ = reply_tx.send(CliControlResponse::ok_msg(
            format!("Closed session {target_title} ({target_tid})"),
            Some(json!({
                "closedTerminalId": target_tid,
                "closedSessionId": target_sid,
                "title": target_title,
                "forced": force,
            })),
        ));
    }

    fn resolve_cli_source_project(&self, cmd: &Value) -> (Option<String>, String) {
        let source_tid = first_non_empty_trimmed(
            cmd,
            &["terminalId", "sourceTerminalId", "source_terminal_id"],
        )
        .map(ToString::to_string);
        let explicit_project = first_non_empty_trimmed(cmd, &["projectKey", "project_key"])
            .map(canonicalize_project_key);
        let source_project = source_tid
            .as_deref()
            .and_then(|tid| {
                self.terminals
                    .tabs
                    .iter()
                    .find(|t| t.id == tid)
                    .map(|t| t.project_key.clone())
            })
            .or(explicit_project)
            .unwrap_or_else(|| self.active_project_key());
        (source_tid, source_project)
    }

    /// Canonical Worldline caller check across all identity keys so mixed-field
    /// payloads (`terminalId` normal + `sourceTerminalId` Worldline) cannot bypass isolation.
    fn is_cli_source_worldline(&self, cmd: &Value) -> bool {
        if cmd
            .get("worldlineCandidate")
            .or_else(|| cmd.get("worldline_candidate"))
            .and_then(Value::as_bool)
            .unwrap_or(false)
        {
            return true;
        }
        ["terminalId", "sourceTerminalId", "source_terminal_id"]
            .iter()
            .filter_map(|k| non_empty_trimmed(cmd.get(*k)))
            .any(|stid| self.worldlines.is_candidate_terminal(stid))
    }

    pub(crate) fn handle_cli_session_list_live(&mut self, pending: PendingCliCommand) {
        let (source_tid, source_project) = self.resolve_cli_source_project(&pending.command);
        if self.is_cli_source_worldline(&pending.command) {
            let _ = pending.reply_tx.send(CliControlResponse::err(
                "Cannot list sibling sessions across an isolated Worldline boundary",
            ));
            return;
        }

        let project_tasks = self.tasks_for_project(&source_project);
        let mut tab_tids: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();
        let list: Vec<Value> = self
            .terminals
            .tabs
            .iter()
            .filter(|t| {
                t.project_key == source_project && !self.worldlines.is_candidate_terminal(&t.id)
            })
            .map(|tab| {
                tab_tids.insert(tab.id.clone());
                let (kind, session_id, cli_id) = match &tab.kind {
                    TerminalTabKind::Agent { session_id, .. } => {
                        ("agent", session_id.clone(), None)
                    }
                    TerminalTabKind::ExternalCli { id, session_id, .. } => {
                        ("external_cli", session_id.clone(), Some(id.as_str()))
                    }
                    TerminalTabKind::Shell { .. } => ("shell", None, None),
                };
                let messageable = tab_can_receive_inbox(tab);
                let hooks_seen = matches!(tab.kind, TerminalTabKind::ExternalCli { .. })
                    .then_some(tab.hooks_seen);
                let is_self = source_tid.as_deref() == Some(tab.id.as_str());
                let busy = self.is_terminal_busy(&tab.id);
                let model = self
                    .terminals
                    .activity
                    .activity_for(&tab.id)
                    .and_then(|a| a.model.clone());
                let parent_terminal_id = tab.handoff_parent.as_ref().map(|p| p.terminal_id.clone());
                let board_entry = self
                    .plan_board_ui
                    .board_sessions
                    .iter()
                    .find(|s| s.project_key == source_project && s.terminal_id == tab.id);
                let waiting_on_tasks: Vec<String> = board_entry
                    .map(|s| s.waiting_on_tasks.clone())
                    .unwrap_or_default();
                let blocked_owned_task = project_tasks.iter().find(|t| {
                    t.owner_terminal_id.as_deref() == Some(tab.id.as_str())
                        && t.state != PlanTaskState::Done
                        && t.blocked_reason.is_some()
                });
                let owned_task = blocked_owned_task.or_else(|| {
                    project_tasks.iter().find(|t| {
                        t.owner_terminal_id.as_deref() == Some(tab.id.as_str())
                            && t.state != PlanTaskState::Done
                    })
                });
                let blocked_reason = blocked_owned_task
                    .and_then(|t| t.blocked_reason.as_deref())
                    .map(|r| self.secret_vault.redact_str(r));
                let owner_task_text = owned_task.map(|t| self.secret_vault.redact_str(&t.text));
                let review_tasks: Vec<String> = project_tasks
                    .iter()
                    .enumerate()
                    .filter(|(_, t)| {
                        t.reviewer_terminal_id.as_deref() == Some(tab.id.as_str())
                            && t.state != PlanTaskState::Done
                    })
                    .map(|(idx, t)| {
                        let id = t.id.clone().unwrap_or_else(|| format!("T{}", idx + 1));
                        if t.review_round > 1 {
                            format!("{id} R{}", t.review_round)
                        } else {
                            id
                        }
                    })
                    .collect();
                let status = if tab.exited_code.is_some() {
                    "exited"
                } else if blocked_reason.is_some() {
                    "blocked"
                } else if board_entry.is_some_and(|s| {
                    s.status == BoardSessionStatus::StandBy || !s.waiting_on_tasks.is_empty()
                }) {
                    "standby"
                } else if busy {
                    "working"
                } else {
                    "idle"
                };
                let mut active_subagent_ids: Vec<String> = if tab.exited_code.is_some() {
                    Vec::new()
                } else {
                    tab.active_subagent_ids
                        .iter()
                        .map(|id| {
                            if id == "__anon__" {
                                "background".to_string()
                            } else {
                                self.secret_vault.redact_str(id)
                            }
                        })
                        .collect()
                };
                active_subagent_ids.sort();
                let active_bg_jobs = self
                    .subagent_inspector
                    .cached_bg_jobs
                    .iter()
                    .filter(|j| j.manifest.terminal_id == tab.id && j.manifest.status.is_active())
                    .count();
                let redacted_title = self.secret_vault.redact_str(&tab.title);
                json!({
                    "terminalId": tab.id,
                    "sessionId": session_id,
                    "title": redacted_title,
                    "kind": kind,
                    "cli": cli_id,
                    "model": model,
                    "status": status,
                    "messageable": messageable,
                    "hooksSeen": hooks_seen,
                    "isSelf": is_self,
                    "busy": busy,
                    "exited": tab.exited_code.is_some(),
                    "parentTerminalId": parent_terminal_id,
                    "waitingOnTasks": waiting_on_tasks,
                    "blockedReason": blocked_reason,
                    "reviewTasks": review_tasks,
                    "ownerTaskText": owner_task_text,
                    "activeSubagentIds": active_subagent_ids,
                    "activeBgJobs": active_bg_jobs,
                })
            })
            .collect();

        if let Some(events_dir) = self.terminals.events_dir().cloned()
            && !tab_tids.is_empty()
        {
            let reply_tx = pending.reply_tx;
            let mut enriched = list;
            let _ = std::thread::Builder::new()
                .name("selt-session-list-live".into())
                .spawn(move || {
                    let live_bg = selt_shared::bg_jobs::list_bg_jobs_for_terminals(
                        &events_dir,
                        Some(&tab_tids),
                    );
                    let mut counts: std::collections::HashMap<String, usize> =
                        std::collections::HashMap::new();
                    for job in live_bg {
                        if job.manifest.status.is_active() {
                            *counts.entry(job.manifest.terminal_id).or_insert(0) += 1;
                        }
                    }
                    for entry in &mut enriched {
                        if let Some(obj) = entry.as_object_mut()
                            && let Some(tid) = obj.get("terminalId").and_then(Value::as_str)
                        {
                            let n = counts.get(tid).copied().unwrap_or(0);
                            obj.insert("activeBgJobs".into(), json!(n));
                        }
                    }
                    let _ = reply_tx.send(CliControlResponse::ok_msg(
                        "Live sessions",
                        Some(json!({ "sessions": enriched })),
                    ));
                });
        } else {
            let _ = pending.reply_tx.send(CliControlResponse::ok_msg(
                "Live sessions",
                Some(json!({ "sessions": list })),
            ));
        }
    }

    pub(crate) fn handle_cli_session_read(&mut self, pending: PendingCliCommand) {
        let cmd = &pending.command;
        let (source_tid, source_project) = self.resolve_cli_source_project(cmd);
        let source_is_worldline = self.is_cli_source_worldline(cmd);
        let target_tid = first_non_empty_trimmed(cmd, &["targetTerminalId", "target_terminal_id"]);
        let target_sid = first_non_empty_trimmed(
            cmd,
            &[
                "targetSessionId",
                "target_session_id",
                "sessionId",
                "session_id",
            ],
        );
        let limit = cmd.get("limit").and_then(Value::as_u64).map(|n| n as usize);
        let offset = cmd
            .get("offset")
            .and_then(Value::as_u64)
            .map(|n| n as usize);
        let include_tool_results = cmd
            .get("includeToolResults")
            .filter(|v| !v.is_null())
            .or_else(|| cmd.get("include_tool_results"))
            .and_then(Value::as_bool)
            .unwrap_or(false);

        enum ReadTarget {
            AgentSession {
                session_id: String,
            },
            ExternalCli {
                cli_kind: Option<ExternalCli>,
                cli_id: String,
                cli_label: String,
                session_label: String,
                transcript_path: Option<std::path::PathBuf>,
                vt_snapshot: String,
            },
        }

        let target = match (target_tid, target_sid) {
            (Some(_), Some(_)) => {
                let _ = pending.reply_tx.send(CliControlResponse::err(
                    "Specify either targetTerminalId or targetSessionId, not both",
                ));
                return;
            }
            (None, None) => {
                let _ = pending.reply_tx.send(CliControlResponse::err(
                    "session_read requires targetSessionId or targetTerminalId",
                ));
                return;
            }
            (None, Some(sid)) => {
                if source_is_worldline {
                    let Some(own_tab) = source_tid
                        .as_deref()
                        .and_then(|stid| self.terminals.tabs.iter().find(|t| t.id == stid))
                    else {
                        let _ = pending.reply_tx.send(CliControlResponse::err(
                            "Cannot read sibling sessions across an isolated Worldline boundary",
                        ));
                        return;
                    };
                    match &own_tab.kind {
                        TerminalTabKind::Agent {
                            session_id: Some(own_sid),
                            ..
                        } if own_sid == sid => ReadTarget::AgentSession {
                            session_id: sid.to_string(),
                        },
                        TerminalTabKind::ExternalCli {
                            id,
                            label,
                            session_id: Some(own_sid),
                            ..
                        } if own_sid == sid => ReadTarget::ExternalCli {
                            cli_kind: ExternalCli::from_id(id),
                            cli_id: id.clone(),
                            cli_label: label.clone(),
                            session_label: own_sid.clone(),
                            transcript_path: own_tab.transcript_path.clone(),
                            vt_snapshot: own_tab.emulator.recent_text(250, 24 * 1024),
                        },
                        _ => {
                            let _ = pending.reply_tx.send(CliControlResponse::err(
                                "Cannot read sibling sessions across an isolated Worldline boundary",
                            ));
                            return;
                        }
                    }
                } else {
                    let targets_worldline = self.terminals.tabs.iter().any(|t| {
                        self.worldlines.is_candidate_terminal(&t.id)
                            && match &t.kind {
                                TerminalTabKind::Agent {
                                    session_id: Some(s),
                                    ..
                                }
                                | TerminalTabKind::ExternalCli {
                                    session_id: Some(s),
                                    ..
                                } => s == sid,
                                _ => false,
                            }
                    });
                    if targets_worldline {
                        let _ = pending.reply_tx.send(CliControlResponse::err(
                            "Cannot read sibling sessions across an isolated Worldline boundary",
                        ));
                        return;
                    }
                    let ext_tab = self.terminals.tabs.iter().find(|t| {
                        t.project_key == source_project
                            && !self.worldlines.is_candidate_terminal(&t.id)
                            && matches!(
                                &t.kind,
                                TerminalTabKind::ExternalCli {
                                    session_id: Some(s),
                                    ..
                                } if s == sid
                            )
                    });
                    if let Some(tab) = ext_tab
                        && let TerminalTabKind::ExternalCli {
                            id,
                            label,
                            session_id,
                            ..
                        } = &tab.kind
                    {
                        ReadTarget::ExternalCli {
                            cli_kind: ExternalCli::from_id(id),
                            cli_id: id.clone(),
                            cli_label: label.clone(),
                            session_label: session_id.clone().unwrap_or_else(|| tab.id.clone()),
                            transcript_path: tab.transcript_path.clone(),
                            vt_snapshot: tab.emulator.recent_text(250, 24 * 1024),
                        }
                    } else {
                        ReadTarget::AgentSession {
                            session_id: sid.to_string(),
                        }
                    }
                }
            }
            (Some(tid), None) => {
                let Some(tab) = self
                    .terminals
                    .tabs
                    .iter()
                    .find(|t| t.id == tid && t.project_key == source_project)
                else {
                    let _ = pending.reply_tx.send(CliControlResponse::err(format!(
                        "No live terminal '{tid}' in this project"
                    )));
                    return;
                };
                let target_is_worldline = self.worldlines.is_candidate_terminal(&tab.id);
                if (source_is_worldline || target_is_worldline)
                    && source_tid.as_deref() != Some(tab.id.as_str())
                {
                    let _ = pending.reply_tx.send(CliControlResponse::err(
                        "Cannot read sibling live terminals across an isolated Worldline boundary",
                    ));
                    return;
                }
                match &tab.kind {
                    TerminalTabKind::Agent {
                        session_id: Some(sid),
                        ..
                    } if !sid.trim().is_empty() => ReadTarget::AgentSession {
                        session_id: sid.clone(),
                    },
                    TerminalTabKind::ExternalCli {
                        id,
                        label,
                        session_id,
                        ..
                    } => ReadTarget::ExternalCli {
                        cli_kind: ExternalCli::from_id(id),
                        cli_id: id.clone(),
                        cli_label: label.clone(),
                        session_label: session_id.clone().unwrap_or_else(|| tab.id.clone()),
                        transcript_path: tab.transcript_path.clone(),
                        vt_snapshot: tab.emulator.recent_text(250, 24 * 1024),
                    },
                    _ => {
                        let _ = pending.reply_tx.send(CliControlResponse::err(format!(
                            "Terminal '{tid}' has no session transcript to read"
                        )));
                        return;
                    }
                }
            }
        };

        let data_dir = self.workspace.data_dir().to_path_buf();
        let redactor = self.secret_vault.redactor();
        let reply_tx = pending.reply_tx;
        std::thread::spawn(move || {
            let resp = match target {
                ReadTarget::AgentSession { session_id } => {
                    let root = crate::commands::resolve_sessions_root_for_project(
                        &data_dir,
                        &source_project,
                    );
                    match selt_agent::tools::sessions::read_project_session(
                        &root,
                        &session_id,
                        offset,
                        limit,
                        include_tool_results,
                    ) {
                        Ok(out) => CliControlResponse::ok_msg(
                            "Session transcript",
                            Some(json!({
                                "sessionId": out.session_id,
                                "model": out.model,
                                "effort": out.effort,
                                "totalMessages": out.total_messages,
                                "start": out.start,
                                "end": out.end,
                                "text": redactor.redact_str(&out.text),
                            })),
                        ),
                        Err(err) => CliControlResponse::err(err),
                    }
                }
                ReadTarget::ExternalCli {
                    cli_kind,
                    cli_id,
                    cli_label,
                    session_label,
                    transcript_path,
                    vt_snapshot,
                } => {
                    #[cfg_attr(not(test), allow(unused_mut))]
                    let mut allowed_roots = cli_kind
                        .map(allowed_transcript_roots_for_cli)
                        .unwrap_or_default();
                    #[cfg(test)]
                    allowed_roots.push(data_dir.clone());
                    let out = transcript_path
                        .as_deref()
                        .and_then(|p| {
                            read_external_transcript_session(
                                p,
                                &allowed_roots,
                                &session_label,
                                &cli_label,
                                offset,
                                limit,
                                include_tool_results,
                                |s| redactor.redact_str(s),
                            )
                            .ok()
                        })
                        .filter(|o| o.total_messages > 0)
                        .unwrap_or_else(|| {
                            let redacted_vt = redactor.redact_str(&vt_snapshot);
                            format_vt_fallback_session_read(
                                &session_label,
                                &cli_label,
                                &redacted_vt,
                            )
                        });
                    CliControlResponse::ok_msg(
                        "Session transcript",
                        Some(json!({
                            "sessionId": out.session_id,
                            "model": out.model,
                            "effort": out.effort,
                            "totalMessages": out.total_messages,
                            "start": out.start,
                            "end": out.end,
                            "text": out.text,
                            "source": out.source,
                            "cli": cli_id,
                        })),
                    )
                }
            };
            let _ = reply_tx.send(resp);
        });
    }

    pub(crate) fn handle_cli_session_search(&mut self, pending: PendingCliCommand) {
        let cmd = &pending.command;
        let (_, source_project) = self.resolve_cli_source_project(cmd);
        if self.is_cli_source_worldline(cmd) {
            let _ = pending.reply_tx.send(CliControlResponse::err(
                "Cannot search sibling sessions across an isolated Worldline boundary",
            ));
            return;
        }
        let Some(query) = non_empty_trimmed(cmd.get("query")).map(ToString::to_string) else {
            let _ = pending.reply_tx.send(CliControlResponse::err(
                "session_search requires a non-empty query",
            ));
            return;
        };
        let limit = cmd.get("limit").and_then(Value::as_u64).map(|n| n as usize);
        let data_dir = self.workspace.data_dir().to_path_buf();
        let redactor = self.secret_vault.redactor();
        let reply_tx = pending.reply_tx;
        std::thread::spawn(move || {
            let root =
                crate::commands::resolve_sessions_root_for_project(&data_dir, &source_project);
            let resp =
                match selt_agent::tools::sessions::search_project_sessions(&root, &query, limit) {
                    Ok(mut payload) => {
                        redactor.redact_json(&mut payload);
                        CliControlResponse::ok_msg("Session search", Some(payload))
                    }
                    Err(err) => CliControlResponse::err(redactor.redact_str(&err)),
                };
            let _ = reply_tx.send(resp);
        });
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn post_plan_board_note_for_project(
        &mut self,
        project_key: &str,
        topic: Option<&str>,
        message: &str,
        kind: Option<BoardNoteKind>,
        expected_revision: Option<u64>,
        author_terminal_id: Option<&str>,
        author_session_id: Option<&str>,
        author_title: Option<&str>,
        hop: u8,
        broadcast: bool,
        is_human_post: bool,
    ) -> Result<BoardNotePostResult, BoardNoteUpsertError> {
        self.post_plan_board_note_for_project_with_targets(
            project_key,
            topic,
            message,
            kind,
            expected_revision,
            author_terminal_id,
            author_session_id,
            author_title,
            hop,
            broadcast,
            is_human_post,
            None,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn post_plan_board_note_for_project_with_targets(
        &mut self,
        project_key: &str,
        topic: Option<&str>,
        message: &str,
        kind: Option<BoardNoteKind>,
        expected_revision: Option<u64>,
        author_terminal_id: Option<&str>,
        author_session_id: Option<&str>,
        author_title: Option<&str>,
        hop: u8,
        broadcast: bool,
        is_human_post: bool,
        notify_terminals: Option<&[String]>,
    ) -> Result<BoardNotePostResult, BoardNoteUpsertError> {
        let has_explicit_targets = notify_terminals.is_some_and(|list| !list.is_empty());
        let should_notify = broadcast || has_explicit_targets;
        if should_notify && hop > MAX_NO_PROGRESS_HOPS {
            return Err(BoardNoteUpsertError::Invalid(format!(
                "hop limit exceeded ({hop}/{MAX_NO_PROGRESS_HOPS})"
            )));
        }
        self.ensure_board_notes_loaded_for_project(project_key);
        if let Some(load_err) = self.plan_board_ui.board_notes_load_errors.get(project_key) {
            return Err(BoardNoteUpsertError::Invalid(format!(
                "Shared notes file could not be read; writes are paused to prevent data loss ({load_err})"
            )));
        }
        let redacted_topic = topic.map(|t| self.secret_vault.redact_str(t));
        let redacted_body = self.secret_vault.redact_str(message);
        static NOTE_SEQ: AtomicU64 = AtomicU64::new(1);
        let now = selt_shared::now_ms();
        let seq = NOTE_SEQ.fetch_add(1, Ordering::Relaxed);
        let note = BoardNote {
            id: format!("note-{now}-{seq}"),
            project_key: project_key.to_string(),
            topic: redacted_topic.as_deref().unwrap_or("general").to_string(),
            body: redacted_body,
            kind,
            revision: 1,
            author_terminal_id: author_terminal_id.map(ToString::to_string),
            author_session_id: author_session_id.map(ToString::to_string),
            author_title: author_title.map(ToString::to_string),
            updated_at_ms: now,
        };
        let prev_was_contract = normalize_board_topic(redacted_topic.as_deref())
            .ok()
            .filter(|t| !t.eq_ignore_ascii_case("general"))
            .and_then(|norm_t| {
                self.plan_board_ui
                    .board_notes
                    .iter()
                    .find(|n| n.project_key == project_key && n.topic.eq_ignore_ascii_case(&norm_t))
            })
            .is_some_and(is_contract_note);
        let (stored, changed) =
            upsert_board_note(&mut self.plan_board_ui.board_notes, note, expected_revision)?;
        let contract_updated =
            changed && prev_was_contract && stored.revision >= 2 && is_contract_note(&stored);
        let is_question_post =
            changed && !contract_updated && stored.kind == Some(BoardNoteKind::Question);
        if changed {
            if is_human_post {
                let project_tids: Vec<String> = self
                    .terminals
                    .tabs
                    .iter()
                    .filter(|t| t.project_key == project_key)
                    .map(|t| t.id.clone())
                    .collect();
                for tid in project_tids {
                    self.set_external_no_progress_hops(&tid, 0);
                }
            }
            self.persist_board_notes_for_project(project_key);
        }
        let broadcast_suppressed =
            changed && should_notify && !is_human_post && self.is_collab_paused(project_key);
        let mut notified_tids = Vec::new();
        if changed
            && should_notify
            && !broadcast_suppressed
            && let Some(events_dir) = self.terminals.events_dir().cloned()
        {
            let open_task_owners: HashSet<String> = if contract_updated
                || (stored.revision >= 2 && is_contract_note(&stored))
            {
                self.tasks_for_project(project_key)
                    .iter()
                    .filter(|t| matches!(t.state, PlanTaskState::Active | PlanTaskState::Review))
                    .filter_map(|t| t.owner_terminal_id.clone())
                    .collect()
            } else {
                HashSet::new()
            };
            let author_parent_tid: Option<String> = if is_human_post {
                None
            } else {
                author_terminal_id
                    .and_then(|atid| self.session_parent_terminal_id(atid, project_key))
            };
            let author_has_children = !is_human_post
                && author_terminal_id.is_some_and(|atid| {
                    self.terminals.tabs.iter().any(|t| {
                        t.project_key == project_key
                            && t.exited_code.is_none()
                            && !t.session_ending
                            && self
                                .session_parent_terminal_id(&t.id, project_key)
                                .as_deref()
                                == Some(atid)
                    })
                });
            let target_tabs: Vec<(String, String)> = self
                .terminals
                .tabs
                .iter()
                .filter(|t| {
                    if t.project_key != project_key
                        || !tab_can_receive_inbox(t)
                        || self.worldlines.is_candidate_terminal(&t.id)
                        || Some(t.id.as_str()) == author_terminal_id
                    {
                        return false;
                    }
                    if let Some(explicit) = notify_terminals
                        && !explicit.is_empty()
                    {
                        return explicit.iter().any(|id| id == &t.id);
                    }
                    if is_human_post {
                        true
                    } else if let Some(target_parent_tid) =
                        self.session_parent_terminal_id(&t.id, project_key)
                        && Some(target_parent_tid.as_str()) != author_terminal_id
                        && author_parent_tid.as_deref() != Some(target_parent_tid.as_str())
                        && author_parent_tid.as_deref() != Some(t.id.as_str())
                        && (author_parent_tid.is_some() || author_has_children)
                    {
                        // Unrelated handoff family: do not cross-talk.
                        false
                    } else {
                        let is_working = self.is_terminal_busy(&t.id)
                            || self.plan_board_ui.board_sessions.iter().any(|s| {
                                s.terminal_id == t.id
                                    && matches!(
                                        s.status,
                                        BoardSessionStatus::Working | BoardSessionStatus::StandBy
                                    )
                            });
                        let is_related = if let Some(atid) = author_terminal_id {
                            let target_parent_tid =
                                self.session_parent_terminal_id(&t.id, project_key);
                            let is_sibling = author_parent_tid.is_some()
                                && target_parent_tid == author_parent_tid;
                            let is_parent = author_parent_tid.as_deref() == Some(t.id.as_str());
                            let is_child = target_parent_tid.as_deref() == Some(atid);
                            is_sibling || is_parent || is_child
                        } else {
                            false
                        };
                        let owns_open_task = open_task_owners.contains(&t.id);
                        is_working || is_related || owns_open_task
                    }
                })
                .map(|t| (t.id.clone(), t.title.clone()))
                .collect();
            notified_tids = target_tabs.iter().map(|(tid, _)| tid.clone()).collect();
            if !target_tabs.is_empty() {
                let from_label = stored
                    .author_title
                    .clone()
                    .unwrap_or_else(|| "Agent".to_string());
                let clean_from = sanitize_inbox_untrusted_text(&from_label);
                let note_summary = if contract_updated {
                    format!(
                        "CONTRACT UPDATED [{}] (v{} -> v{}): {}",
                        stored.topic,
                        stored.revision.saturating_sub(1),
                        stored.revision,
                        stored.body
                    )
                } else if is_question_post {
                    format!("QUESTION [{}]: {}", stored.topic, stored.body)
                } else {
                    format!("note [{}]: {}", stored.topic, stored.body)
                };
                if target_tabs.len() <= 3 {
                    for (tid, title) in &target_tabs {
                        self.record_peer_exchange(PeerExchangeEvent::new(
                            project_key.to_string(),
                            stored.author_terminal_id.clone(),
                            from_label.clone(),
                            tid.clone(),
                            title.clone(),
                            &note_summary,
                        ));
                    }
                } else {
                    let (first_tid, _) = &target_tabs[0];
                    self.record_peer_exchange(PeerExchangeEvent::new(
                        project_key.to_string(),
                        stored.author_terminal_id.clone(),
                        from_label,
                        first_tid.clone(),
                        format!("{} sessions", target_tabs.len()),
                        &note_summary,
                    ));
                }
                let sanitized_note_body = sanitize_inbox_untrusted_text(&stored.body);
                let inbox_body = if contract_updated {
                    let prev_rev = stored.revision.saturating_sub(1);
                    let prefix = format!(
                        "CONTRACT UPDATED [{}] (v{prev_rev} -> v{}, by {clean_from}):\n",
                        stored.topic, stored.revision
                    );
                    let suffix = format!(
                        "\n\nAction: Re-read this updated contract via board_read if truncated, verify your files and tests against v{}, and resolve any mismatch before submitting or completing.",
                        stored.revision
                    );
                    bound_middle_preserving_affixes(
                        &prefix,
                        &sanitized_note_body,
                        &suffix,
                        MAX_SESSION_INBOX_BODY_CHARS,
                        MAX_INBOX_BODY_BYTES,
                    )
                } else if is_question_post {
                    let prefix = format!("QUESTION [{}] (from {clean_from}):\n", stored.topic);
                    let suffix = "\n\nAnswer via board_post(kind=\"contract\"|\"decision\") or sessions_send so the asking session does not guess.";
                    bound_middle_preserving_affixes(
                        &prefix,
                        &sanitized_note_body,
                        suffix,
                        MAX_SESSION_INBOX_BODY_CHARS,
                        MAX_INBOX_BODY_BYTES,
                    )
                } else {
                    bound_inbox_body(sanitized_note_body)
                };
                let mut base_msg =
                    SessionInboxMessage::new(SessionInboxKind::BoardNote, inbox_body);
                base_msg.topic = Some(stored.topic.clone());
                base_msg.from_terminal_id = stored.author_terminal_id.clone();
                base_msg.from_session_id = stored.author_session_id.clone();
                base_msg.from_title = stored.author_title.clone();
                base_msg.hop = hop;
                let mut writes = Vec::with_capacity(notified_tids.len());
                for tid in &notified_tids {
                    let mut recipient_msg = base_msg.clone();
                    // If this recipient is currently sleeping in StandBy on a `plan_wait` batch,
                    // preserve any buffered sibling outcomes and tell it the wait was interrupted
                    // so `AgentStart`/inbox wakeup never silently drops suppressed reviews.
                    let interrupted_wait = self
                        .plan_board_ui
                        .board_sessions
                        .iter()
                        .position(|s| {
                            s.terminal_id == *tid
                                && s.project_key == project_key
                                && s.status == BoardSessionStatus::StandBy
                                && !s.waiting_on_tasks.is_empty()
                        })
                        .map(|bs_idx| {
                            self.plan_board_ui.board_sessions[bs_idx].status =
                                BoardSessionStatus::Working;
                            let remaining = std::mem::take(
                                &mut self.plan_board_ui.board_sessions[bs_idx].waiting_on_tasks,
                            );
                            let reg = self.take_plan_wait_registration(tid);
                            (remaining, reg)
                        });
                    if let Some((remaining, reg)) = interrupted_wait {
                        let (mode_str, target_str, buffered, touched, edited_peers) = match reg {
                            Some(r) => {
                                let touched =
                                    bound_inbox_touched_paths(&r.buffered_touched_paths());
                                let edited_peers = r.buffered_edited_peers();
                                (
                                    r.mode.as_str(),
                                    r.target.as_str(),
                                    r.buffered_outcomes,
                                    touched,
                                    edited_peers,
                                )
                            }
                            None => ("all", "done", Vec::new(), Vec::new(), Vec::new()),
                        };
                        let mut wait_suffix = String::new();
                        if !buffered.is_empty() {
                            wait_suffix.push_str("\n\nPreviously completed in batch:");
                            for (_, line) in &buffered {
                                wait_suffix.push('\n');
                                wait_suffix.push_str(line);
                            }
                        }
                        wait_suffix.push_str(&format!(
                            "\n\nNote: Your plan_wait (mode={mode_str}, until={target_str}) for [{}] was interrupted by this board note. Re-call plan_wait after handling this note if you still want to wait on them.",
                            remaining.join(", ")
                        ));
                        let max_bytes = max_body_json_bytes_for_touched(&touched);
                        let bounded_suffix = truncate_text_to_budget(
                            &wait_suffix,
                            MAX_SESSION_INBOX_BODY_CHARS / 2,
                            max_bytes / 2,
                        );
                        recipient_msg.body = bound_middle_preserving_affixes(
                            "",
                            &recipient_msg.body,
                            &bounded_suffix,
                            MAX_SESSION_INBOX_BODY_CHARS,
                            max_bytes,
                        );
                        recipient_msg.touched_paths = touched;
                        if recipient_msg.from_terminal_id.is_some() {
                            recipient_msg.progress_terminal_ids = edited_peers;
                        }
                    }
                    writes.push((tid.clone(), recipient_msg));
                }
                self.dispatch_inbox_writes(
                    "selt-board-broadcast",
                    Some(project_key),
                    events_dir,
                    writes,
                );
            }
        }
        Ok(BoardNotePostResult {
            note: stored,
            notified: notified_tids,
            broadcast_suppressed,
            contract_updated,
        })
    }

    pub(crate) fn handle_cli_plan_board_read(&mut self, pending: PendingCliCommand) {
        let cmd = &pending.command;
        let source_tid = first_non_empty_trimmed(
            cmd,
            &["terminalId", "sourceTerminalId", "source_terminal_id"],
        );
        let explicit_project = first_non_empty_trimmed(cmd, &["projectKey", "project_key"])
            .map(canonicalize_project_key);
        let active_project = self.active_project_key();
        let source_project = source_tid
            .and_then(|tid| {
                self.terminals
                    .tabs
                    .iter()
                    .find(|t| t.id == tid)
                    .map(|t| t.project_key.clone())
            })
            .or(explicit_project)
            .unwrap_or_else(|| active_project.clone());

        let topic_filter = non_empty_trimmed(cmd.get("topic")).map(|s| s.to_ascii_lowercase());
        let kind_filter = match non_empty_trimmed(cmd.get("kind")) {
            Some(raw) => match BoardNoteKind::parse(raw) {
                Some(k) => Some(k),
                None => {
                    let _ = pending.reply_tx.send(CliControlResponse::err(format!(
                        "invalid kind '{raw}' (expected contract, decision, question, status, or blocker)"
                    )));
                    return;
                }
            },
            None => None,
        };

        self.ensure_board_notes_loaded_for_project(&source_project);
        let sessions = self.effective_board_sessions_for_project(&source_project);
        let notes: Vec<_> = self
            .plan_board_ui
            .board_notes
            .iter()
            .filter(|n| {
                if n.project_key != source_project {
                    return false;
                }
                if let Some(k) = kind_filter
                    && n.kind != Some(k)
                {
                    return false;
                }
                if let Some(ref tf) = topic_filter
                    && !n.topic.to_ascii_lowercase().contains(tf)
                {
                    return false;
                }
                true
            })
            .cloned()
            .collect();
        let tasks = self.load_plan_tasks_for_project(&source_project);
        let paused = self.is_collab_paused(&source_project);
        let notes_load_error = self
            .plan_board_ui
            .board_notes_load_errors
            .get(&source_project)
            .cloned();

        let _ = pending.reply_tx.send(CliControlResponse::ok_msg(
            "Plan Board",
            Some(json!({
                "projectKey": source_project,
                "sessions": sessions,
                "tasks": tasks,
                "notes": notes,
                "paused": paused,
                "notesLoadError": notes_load_error,
            })),
        ));
    }

    pub(crate) fn handle_cli_plan_board_post(&mut self, pending: PendingCliCommand) {
        let cmd = &pending.command;
        let message = cmd
            .get("message")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("");
        if message.is_empty() {
            let _ = pending
                .reply_tx
                .send(CliControlResponse::err("message must not be empty"));
            return;
        }
        if message.contains('\0') {
            let _ = pending.reply_tx.send(CliControlResponse::err(
                "message must not contain NUL bytes",
            ));
            return;
        }
        if message.chars().count() > MAX_BOARD_NOTE_BODY_CHARS {
            let _ = pending.reply_tx.send(CliControlResponse::err(format!(
                "message exceeds {MAX_BOARD_NOTE_BODY_CHARS} characters"
            )));
            return;
        }

        let kind = match non_empty_trimmed(cmd.get("kind")) {
            Some(raw) => match BoardNoteKind::parse(raw) {
                Some(k) => Some(k),
                None => {
                    let _ = pending.reply_tx.send(CliControlResponse::err(format!(
                        "invalid kind '{raw}' (expected contract, decision, question, status, or blocker)"
                    )));
                    return;
                }
            },
            None => None,
        };
        let expected_revision = match cmd
            .get("expectedRevision")
            .filter(|v| !v.is_null())
            .or_else(|| cmd.get("expected_revision"))
        {
            None | Some(Value::Null) => None,
            Some(v) => match v.as_u64() {
                Some(n) => Some(n),
                None => {
                    let _ = pending.reply_tx.send(CliControlResponse::err(
                        "expectedRevision must be a non-negative integer",
                    ));
                    return;
                }
            },
        };

        let broadcast = cmd
            .get("broadcast")
            .and_then(Value::as_bool)
            .unwrap_or(kind != Some(BoardNoteKind::Status));
        let notify_terminals: Option<Vec<String>> = cmd
            .get("notifyTerminals")
            .filter(|v| !v.is_null())
            .or_else(|| cmd.get("notify_terminals"))
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(ToString::to_string)
                    .collect()
            });
        let has_explicit_targets = notify_terminals.as_ref().is_some_and(|l| !l.is_empty());
        let will_notify = broadcast || has_explicit_targets;
        let mut hop: u8 = match cmd.get("hop") {
            None => 1,
            Some(v) => match v.as_u64() {
                Some(n) if !will_notify && n <= u64::from(u8::MAX) => n as u8,
                Some(n) if (1..=u64::from(MAX_NO_PROGRESS_HOPS)).contains(&n) => n as u8,
                _ => {
                    let _ = pending.reply_tx.send(CliControlResponse::err(format!(
                        "hop must be an integer between 1 and {MAX_NO_PROGRESS_HOPS}"
                    )));
                    return;
                }
            },
        };
        if cmd
            .get("topic")
            .and_then(Value::as_str)
            .is_some_and(|t| t.contains('\0'))
        {
            let _ = pending
                .reply_tx
                .send(CliControlResponse::err("topic must not contain NUL bytes"));
            return;
        }
        let topic = non_empty_trimmed(cmd.get("topic"));
        let source_tid = first_non_empty_trimmed(
            cmd,
            &["terminalId", "sourceTerminalId", "source_terminal_id"],
        )
        .map(ToString::to_string);
        if source_tid
            .as_deref()
            .is_some_and(|stid| self.worldlines.is_candidate_terminal(stid))
        {
            let _ = pending.reply_tx.send(CliControlResponse::err(
                "Cannot mutate the Plan Board or sibling sessions from an isolated Worldline candidate terminal.",
            ));
            return;
        }
        let source_sid = first_non_empty_trimmed(cmd, &["sourceSessionId", "source_session_id"])
            .map(ToString::to_string);
        let explicit_project = first_non_empty_trimmed(cmd, &["projectKey", "project_key"])
            .map(canonicalize_project_key);
        let source_tab_info = if let Some(stid) = source_tid.as_deref() {
            let Some(tab) = self.terminals.tabs.iter().find(|t| t.id == stid) else {
                let _ = pending
                    .reply_tx
                    .send(CliControlResponse::err("Source terminal not found"));
                return;
            };
            if tab.exited_code.is_some() || tab.session_ending {
                let _ = pending.reply_tx.send(CliControlResponse::err(
                    "Source terminal has already exited",
                ));
                return;
            }
            let sid = match &tab.kind {
                TerminalTabKind::Agent { session_id, .. }
                | TerminalTabKind::ExternalCli { session_id, .. } => session_id.clone(),
                TerminalTabKind::Shell { .. } => None,
            };
            let is_external = matches!(tab.kind, TerminalTabKind::ExternalCli { .. });
            Some((tab.project_key.clone(), tab.title.clone(), sid, is_external))
        } else {
            None
        };
        let source_project = source_tab_info
            .as_ref()
            .map(|(pk, _, _, _)| pk.clone())
            .or(explicit_project)
            .unwrap_or_else(|| self.active_project_key());
        let tab_title = source_tab_info
            .as_ref()
            .map(|(_, title, _, _)| title.clone());
        let board_title_and_sid: (Option<String>, Option<String>) = source_tid
            .as_deref()
            .and_then(|stid| {
                self.plan_board_ui
                    .board_sessions
                    .iter()
                    .find(|s| s.terminal_id == stid && s.project_key == source_project)
            })
            .map(|entry| {
                let title = entry.title.trim().to_string();
                let title = (!title.is_empty()).then_some(title);
                let sid = entry
                    .session_id
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(ToString::to_string);
                (title, sid)
            })
            .unwrap_or_default();
        let title_is_generic = tab_title.as_deref().is_none_or(|t| {
            let t = t.trim();
            t.is_empty() || t == "Agent" || Some(t) == source_tid.as_deref()
        });
        let source_title = if title_is_generic {
            board_title_and_sid.0.or(tab_title)
        } else {
            tab_title
        }
        .filter(|t| !t.trim().is_empty());
        let source_sid = source_sid
            .or_else(|| {
                source_tab_info.as_ref().and_then(|(_, _, sid, _)| {
                    sid.as_ref().filter(|s| !s.trim().is_empty()).cloned()
                })
            })
            .or(board_title_and_sid.1);
        let source_is_external = source_tab_info
            .as_ref()
            .is_some_and(|(_, _, _, is_ext)| *is_ext);
        let board_target_key = format!(
            "board:{}",
            topic.unwrap_or("general").trim().to_ascii_lowercase()
        );
        if source_is_external
            && will_notify
            && let Some(ref stid) = source_tid
        {
            match self.enforce_external_hop_limit(
                stid,
                &board_target_key,
                hop,
                "broadcast",
                "edit a file, wait for user input, or pass --no-broadcast",
            ) {
                Ok((_, next_hop)) => {
                    hop = next_hop;
                }
                Err(err) => {
                    let _ = pending.reply_tx.send(CliControlResponse::err(err));
                    return;
                }
            }
        }

        match self.post_plan_board_note_for_project_with_targets(
            &source_project,
            topic,
            message,
            kind,
            expected_revision,
            source_tid.as_deref(),
            source_sid.as_deref(),
            source_title.as_deref(),
            hop,
            broadcast,
            false,
            notify_terminals.as_deref(),
        ) {
            Ok(BoardNotePostResult {
                note: stored,
                notified,
                broadcast_suppressed,
                contract_updated,
            }) => {
                if source_is_external
                    && (broadcast || has_explicit_targets)
                    && !notified.is_empty()
                    && let Some(ref stid) = source_tid
                {
                    self.record_external_target_hop(stid, &board_target_key, hop);
                }
                let resp_msg = if contract_updated {
                    format!(
                        "Updated contract [{}] (v{} -> v{}, notified {} session(s))",
                        stored.topic,
                        stored.revision.saturating_sub(1),
                        stored.revision,
                        notified.len()
                    )
                } else {
                    format!(
                        "Posted Plan Board note [{}] (v{})",
                        stored.topic, stored.revision
                    )
                };
                let mut data = json!({
                    "noteId": stored.id,
                    "topic": stored.topic,
                    "kind": stored.kind.map(BoardNoteKind::as_str),
                    "revision": stored.revision,
                    "contractUpdated": contract_updated,
                    "notifiedTerminals": notified,
                    "broadcastSuppressed": broadcast_suppressed,
                    "hop": hop,
                });
                if contract_updated && let Some(obj) = data.as_object_mut() {
                    obj.insert(
                        "previousRevision".into(),
                        json!(stored.revision.saturating_sub(1)),
                    );
                }
                let _ = pending
                    .reply_tx
                    .send(CliControlResponse::ok_msg(resp_msg, Some(data)));
            }
            Err(BoardNoteUpsertError::Conflict {
                topic,
                expected_revision,
                current,
            }) => {
                let _ = pending.reply_tx.send(CliControlResponse {
                    ok: false,
                    exit_code: 1,
                    message: None,
                    error: Some(format!(
                        "Conflict updating board note [{topic}]: expected revision {expected_revision}, current revision is {}",
                        current.revision
                    )),
                    data: Some(json!({
                        "conflict": true,
                        "topic": topic,
                        "expectedRevision": expected_revision,
                        "currentRevision": current.revision,
                        "currentNote": current,
                    })),
                });
            }
            Err(BoardNoteUpsertError::Invalid(err)) => {
                let _ = pending.reply_tx.send(CliControlResponse::err(err));
            }
        }
    }

    pub(crate) fn handle_cli_plan_board_delete(&mut self, pending: PendingCliCommand) {
        let cmd = &pending.command;
        let note_id = first_non_empty_trimmed(cmd, &["noteId", "note_id"]);
        let topic = non_empty_trimmed(cmd.get("topic"));
        let source_tid = first_non_empty_trimmed(
            cmd,
            &["terminalId", "sourceTerminalId", "source_terminal_id"],
        );
        if source_tid.is_some_and(|stid| self.worldlines.is_candidate_terminal(stid)) {
            let _ = pending.reply_tx.send(CliControlResponse::err(
                "Cannot mutate the Plan Board or sibling sessions from an isolated Worldline candidate terminal.",
            ));
            return;
        }
        let explicit_project = first_non_empty_trimmed(cmd, &["projectKey", "project_key"])
            .map(canonicalize_project_key);
        let source_tab_project = if let Some(stid) = source_tid {
            let Some(tab) = self.terminals.tabs.iter().find(|t| t.id == stid) else {
                let _ = pending
                    .reply_tx
                    .send(CliControlResponse::err("Source terminal not found"));
                return;
            };
            if tab.exited_code.is_some() || tab.session_ending {
                let _ = pending.reply_tx.send(CliControlResponse::err(
                    "Source terminal has already exited",
                ));
                return;
            }
            Some(tab.project_key.clone())
        } else {
            None
        };
        let source_project = source_tab_project
            .or(explicit_project)
            .unwrap_or_else(|| self.active_project_key());

        self.ensure_board_notes_loaded_for_project(&source_project);
        if let Some(load_err) = self
            .plan_board_ui
            .board_notes_load_errors
            .get(&source_project)
        {
            let _ = pending.reply_tx.send(CliControlResponse::err(format!(
                "Shared notes file could not be read; writes are paused to prevent data loss ({load_err})"
            )));
            return;
        }
        match delete_board_note(
            &mut self.plan_board_ui.board_notes,
            &source_project,
            note_id,
            topic,
        ) {
            Ok(Some(removed)) => {
                self.plan_board_ui.expanded_note_ids.remove(&removed.id);
                self.persist_board_notes_for_project(&source_project);
                let _ = pending.reply_tx.send(CliControlResponse::ok_msg(
                    format!("Deleted Plan Board note [{}]", removed.topic),
                    Some(json!({
                        "deleted": true,
                        "noteId": removed.id,
                        "topic": removed.topic,
                    })),
                ));
            }
            Ok(None) => {
                let _ = pending.reply_tx.send(CliControlResponse::ok_msg(
                    "No matching Plan Board note found",
                    Some(json!({ "deleted": false })),
                ));
            }
            Err(err) => {
                let _ = pending.reply_tx.send(CliControlResponse::err(err));
            }
        }
    }

    pub(crate) fn resolve_plan_task_caller(
        &self,
        cmd: &Value,
        action: &str,
    ) -> Result<(String, Option<String>, String, String), String> {
        let source_tid = first_non_empty_trimmed(
            cmd,
            &["sourceTerminalId", "source_terminal_id", "terminalId"],
        )
        .ok_or_else(|| format!("{action} requires sourceTerminalId"))?
        .to_string();
        let source_sid = first_non_empty_trimmed(cmd, &["sourceSessionId", "source_session_id"])
            .map(ToString::to_string);
        let tab = self
            .terminals
            .tabs
            .iter()
            .find(|t| t.id == source_tid)
            .ok_or_else(|| "Source terminal not found".to_string())?;
        if tab.exited_code.is_some() {
            return Err("Source terminal has already exited".to_string());
        }
        if self.worldlines.is_candidate_terminal(&source_tid) {
            return Err(format!("{action} is disabled in worldline candidates"));
        }
        let resolved_sid = source_sid.or_else(|| match &tab.kind {
            TerminalTabKind::Agent { session_id, .. }
            | TerminalTabKind::ExternalCli { session_id, .. } => session_id.clone(),
            TerminalTabKind::Shell { .. } => None,
        });
        Ok((
            source_tid,
            resolved_sid,
            tab.project_key.clone(),
            tab.title.clone(),
        ))
    }

    fn enforce_external_hop_limit(
        &self,
        source_tid: &str,
        target_key: &str,
        hop: u8,
        action_label: &str,
        hint: &str,
    ) -> Result<(bool, u8), String> {
        let is_external = self
            .terminals
            .tabs
            .iter()
            .find(|t| t.id == source_tid)
            .is_some_and(|t| matches!(t.kind, TerminalTabKind::ExternalCli { .. }));
        if !is_external {
            return Ok((false, hop));
        }
        let next_hop = self.external_target_next_hop(source_tid, target_key);
        if next_hop > MAX_NO_PROGRESS_HOPS {
            return Err(format!(
                "External CLI {action_label} hop limit exceeded ({next_hop}/{MAX_NO_PROGRESS_HOPS}); {hint}"
            ));
        }
        Ok((true, hop.max(next_hop)))
    }

    /// Host-authoritative per-pair hop enforcement for BOTH external CLIs and native
    /// `selt-agent` callers. Pure read-only validation: computes the effective `next_hop`
    /// and any pending bilateral peer-edit ack `(editor_tid, observer_tid, seq)` to be
    /// committed only after subsequent validation and inbox delivery succeed.
    fn enforce_peer_hop_limit(
        &self,
        source_tid: &str,
        target_key: &str,
        client_hop: u8,
        action_label: &str,
        hint: &str,
    ) -> Result<(u8, Option<PendingPeerEditAck>), String> {
        let is_external = self
            .terminals
            .tabs
            .iter()
            .find(|t| t.id == source_tid)
            .is_some_and(|t| matches!(t.kind, TerminalTabKind::ExternalCli { .. }));

        let mut effective_client_hop = client_hop;
        let mut pending_peer_ack: Option<(String, String, u64)> = None;
        if let Some(peer_tid) =
            selt_shared::session_inbox::extract_peer_terminal_from_target_key(target_key)
        {
            let peer_seq = self
                .plan_board_ui
                .terminal_edit_seq
                .get(peer_tid)
                .copied()
                .unwrap_or(0);
            let acked = self
                .plan_board_ui
                .pair_acked_edit_seq
                .get(&(peer_tid.to_string(), source_tid.to_string()))
                .copied()
                .unwrap_or(0);
            if peer_seq > acked {
                pending_peer_ack = Some((peer_tid.to_string(), source_tid.to_string(), peer_seq));
                effective_client_hop = 1;
            }
        }

        let host_next_hop = self.external_target_next_hop(source_tid, target_key);
        let next_hop = effective_client_hop.max(host_next_hop);
        if next_hop > MAX_NO_PROGRESS_HOPS {
            let prefix = if is_external {
                format!("External CLI {action_label}")
            } else {
                format!("Loop guard: {action_label}")
            };
            return Err(format!(
                "{prefix} hop limit exceeded ({next_hop}/{MAX_NO_PROGRESS_HOPS}); {hint}"
            ));
        }
        Ok((next_hop, pending_peer_ack))
    }

    pub(crate) fn parse_plan_task_selector(cmd: &Value) -> Result<PlanTaskSelector<'_>, String> {
        let index = match cmd
            .get("taskIndex")
            .filter(|v| !v.is_null())
            .or_else(|| cmd.get("task_index"))
        {
            None | Some(Value::Null) => None,
            Some(v) => match v.as_u64() {
                Some(n) => Some(n as usize),
                None => return Err("taskIndex must be a non-negative integer".to_string()),
            },
        };
        let id = first_non_empty_trimmed(cmd, &["taskId", "task_id"]);
        let text = first_non_empty_trimmed(cmd, &["taskText", "task_text"]);
        Ok(PlanTaskSelector { index, id, text })
    }

    pub(crate) fn reset_terminal_round_evidence(&mut self, terminal_id: &str) {
        self.plan_board_ui
            .external_handoff_touched
            .remove(terminal_id);
        self.plan_board_ui
            .external_handoff_bash_checks
            .remove(terminal_id);
        self.plan_board_ui
            .terminal_recent_edit_paths
            .remove(terminal_id);
        let offset = self.terminals.sidecar.cursor_offset(terminal_id).max(
            self.plan_board_ui
                .terminal_last_review_sidecar_offset
                .get(terminal_id)
                .copied()
                .unwrap_or(0),
        );
        if offset > 0 {
            self.plan_board_ui
                .terminal_round_sidecar_offset
                .insert(terminal_id.to_string(), offset);
        } else {
            self.plan_board_ui
                .terminal_round_sidecar_offset
                .remove(terminal_id);
        }
    }

    fn snapshot_work_evidence_source(
        &self,
        worker_tid: &str,
        project_key: &str,
    ) -> WorkEvidenceSource {
        let (is_external_cli, worker_cwd) = self
            .terminals
            .tabs
            .iter()
            .find(|t| t.id == worker_tid)
            .map(|t| {
                (
                    matches!(t.kind, TerminalTabKind::ExternalCli { .. }),
                    t.cwd.clone(),
                )
            })
            .unwrap_or((false, std::path::PathBuf::new()));
        let project_root = if self.worldlines.is_candidate_terminal(worker_tid) {
            None
        } else {
            self.workspace
                .projects()
                .iter()
                .find(|p| p.storage_key == project_key)
                .map(|p| p.root.clone())
        };
        let external_touched = if is_external_cli {
            self.plan_board_ui
                .external_handoff_touched
                .get(worker_tid)
                .cloned()
                .unwrap_or_default()
        } else {
            Vec::new()
        };
        let external_bash_checks = if is_external_cli {
            self.plan_board_ui
                .external_handoff_bash_checks
                .get(worker_tid)
                .copied()
                .unwrap_or((0, 0))
        } else {
            (0, 0)
        };
        let sidecar_offset = self
            .plan_board_ui
            .terminal_round_sidecar_offset
            .get(worker_tid)
            .copied()
            .unwrap_or(0);
        WorkEvidenceSource {
            events_dir: self.terminals.events_dir().cloned(),
            worker_tid: worker_tid.to_string(),
            is_external_cli,
            worker_cwd,
            project_root,
            sidecar_offset,
            external_touched,
            external_bash_checks,
        }
    }

    pub(crate) fn mark_board_session_working_on_task(
        &mut self,
        project_key: &str,
        terminal_id: &str,
        session_id: Option<&str>,
        title: &str,
        task: &PlanTask,
    ) {
        if let Some(entry) = self
            .plan_board_ui
            .board_sessions
            .iter_mut()
            .find(|s| s.project_key == project_key && s.terminal_id == terminal_id)
        {
            entry.status = BoardSessionStatus::Working;
            entry.waiting_on_tasks.clear();
            entry.task_text = Some(task.text.clone());
            for p in &task.paths {
                if entry.paths.len() >= MAX_BOARD_SESSION_PATHS {
                    break;
                }
                if !entry.paths.iter().any(|existing| existing == p) {
                    entry.paths.push(p.clone());
                }
            }
        } else {
            let parent_tid = self.session_parent_terminal_id(terminal_id, project_key);
            let messageable = self
                .terminals
                .tabs
                .iter()
                .find(|t| t.id == terminal_id)
                .is_some_and(tab_can_receive_inbox);
            self.plan_board_ui.board_sessions.push(BoardSessionEntry {
                terminal_id: terminal_id.to_string(),
                project_key: project_key.to_string(),
                session_id: session_id.map(ToString::to_string),
                title: title.to_string(),
                parent_terminal_id: parent_tid,
                task_text: Some(task.text.clone()),
                paths: task
                    .paths
                    .iter()
                    .take(MAX_BOARD_SESSION_PATHS)
                    .cloned()
                    .collect(),
                status: BoardSessionStatus::Working,
                waiting_on_tasks: Vec::new(),
                messageable,
            });
        }
        self.clear_plan_wait_registration(terminal_id);
    }

    pub(crate) fn take_plan_wait_registration(
        &mut self,
        terminal_id: &str,
    ) -> Option<PlanWaitRegistration> {
        let mut reg = self
            .plan_board_ui
            .plan_wait_registrations
            .remove(terminal_id)?;
        if let Ok(mut pending) = self.plan_board_ui.plan_wait_pending_evidence.lock()
            && let Some(entries) = pending.remove(&(terminal_id.to_string(), reg.wait_gen))
        {
            for entry in entries {
                reg.record_outcome(
                    &entry.task_id,
                    entry.source_tid.as_deref(),
                    entry.line,
                    &entry.touched_files,
                );
            }
        }
        Some(reg)
    }

    pub(crate) fn clear_plan_wait_registration(&mut self, terminal_id: &str) {
        let Some(removed) = self
            .plan_board_ui
            .plan_wait_registrations
            .remove(terminal_id)
        else {
            return;
        };
        let key = (terminal_id.to_string(), removed.wait_gen);
        let pending_evidence = self.plan_board_ui.plan_wait_pending_evidence.clone();
        let cleanup = move || {
            if let Ok(mut map) = pending_evidence.lock() {
                map.remove(&key);
            }
        };
        if self.bg_wake.is_some() {
            let _ = self.enqueue_ordered_after_claims(cleanup);
        } else {
            cleanup();
        }
    }

    fn disarm_settle_waiter_for_parent(&mut self, child_tid: &str, parent_tid: &str) {
        let Some(tab) = self.terminals.tabs.iter_mut().find(|t| t.id == child_tid) else {
            return;
        };
        if let Some(ref mut hp) = tab.handoff_parent
            && hp.terminal_id == parent_tid
        {
            hp.notify_on_settle = false;
        }
        tab.settle_waiters.retain(|w| w.terminal_id != parent_tid);
    }

    fn disarm_satisfied_batch_owners_for_waiter(
        &mut self,
        project_key: &str,
        waiter_tid: &str,
        initial_task_ids: &[String],
        remaining_ids: &[String],
        extra_owner_tid: Option<&str>,
    ) {
        let tasks = self.tasks_for_project(project_key);
        let remaining_owners: HashSet<String> = remaining_ids
            .iter()
            .filter_map(|rid| {
                tasks
                    .iter()
                    .find(|t| {
                        t.id.as_deref()
                            .is_some_and(|id| id.eq_ignore_ascii_case(rid))
                    })
                    .and_then(|t| t.owner_terminal_id.clone())
            })
            .collect();
        let mut owners_to_disarm: HashSet<String> = initial_task_ids
            .iter()
            .filter(|iid| !remaining_ids.iter().any(|r| r.eq_ignore_ascii_case(iid)))
            .filter_map(|iid| {
                tasks
                    .iter()
                    .find(|t| {
                        t.id.as_deref()
                            .is_some_and(|id| id.eq_ignore_ascii_case(iid))
                    })
                    .and_then(|t| t.owner_terminal_id.clone())
            })
            .filter(|owner| !remaining_owners.contains(owner))
            .collect();
        if let Some(extra) = extra_owner_tid
            && !remaining_owners.contains(extra)
        {
            owners_to_disarm.insert(extra.to_string());
        }
        for owner_tid in owners_to_disarm {
            self.disarm_settle_waiter_for_parent(&owner_tid, waiter_tid);
        }
    }

    fn is_live_plan_wait_recipient(&self, terminal_id: &str, project_key: &str) -> bool {
        self.terminals.tabs.iter().any(|t| {
            t.id == terminal_id
                && t.project_key == project_key
                && t.exited_code.is_none()
                && !t.session_ending
                && !matches!(t.kind, TerminalTabKind::Shell { .. })
                && !self.worldlines.is_candidate_terminal(&t.id)
        })
    }

    pub(crate) fn reconcile_plan_waiters_after_task_removal(
        &mut self,
        project_key: &str,
        removed_ids: &[String],
    ) {
        struct TaskRemovedWake {
            tid: String,
            trigger_id: String,
            buffered: Vec<(String, String)>,
            touched: Vec<String>,
            edited_peers: Vec<String>,
        }

        if removed_ids.is_empty() {
            return;
        }
        let mut wakes: Vec<TaskRemovedWake> = Vec::new();
        for idx in 0..self.plan_board_ui.board_sessions.len() {
            let (tid, status, proj) = {
                let entry = &self.plan_board_ui.board_sessions[idx];
                (
                    entry.terminal_id.clone(),
                    entry.status,
                    entry.project_key.clone(),
                )
            };
            if proj != project_key || status != BoardSessionStatus::StandBy {
                continue;
            }
            let entry = &mut self.plan_board_ui.board_sessions[idx];
            let before = entry.waiting_on_tasks.len();
            let mut hit_id: Option<String> = None;
            entry.waiting_on_tasks.retain(|id| {
                let removed = removed_ids.iter().any(|r| r.eq_ignore_ascii_case(id));
                if removed && hit_id.is_none() {
                    hit_id = Some(id.clone());
                }
                !removed
            });
            if entry.waiting_on_tasks.len() < before && entry.waiting_on_tasks.is_empty() {
                let reg = self.take_plan_wait_registration(&tid);
                if self.is_live_plan_wait_recipient(&tid, project_key) {
                    self.plan_board_ui.board_sessions[idx].status = BoardSessionStatus::Working;
                    let (buffered, touched, edited_peers) = reg
                        .map(|r| {
                            let touched = r.buffered_touched_paths();
                            let edited_peers = r.buffered_edited_peers();
                            (r.buffered_outcomes, touched, edited_peers)
                        })
                        .unwrap_or_default();
                    wakes.push(TaskRemovedWake {
                        tid,
                        trigger_id: hit_id.unwrap_or_else(|| removed_ids[0].clone()),
                        buffered,
                        touched,
                        edited_peers,
                    });
                }
            }
        }
        if wakes.is_empty() {
            return;
        }
        if let Some(events_dir) = self.terminals.events_dir().cloned() {
            self.ensure_board_notes_loaded_for_project(project_key);
            let contracts_suffix = format_contract_notes_summary(
                &self.plan_board_ui.board_notes,
                project_key,
                MAX_CLAIM_CONTRACTS_BYTES,
            )
            .map(|s| format!("\n\n{s}"))
            .unwrap_or_default();
            let mut writes = Vec::with_capacity(wakes.len());
            for wake in wakes {
                let bounded_touched = bound_inbox_touched_paths(&wake.touched);
                let headline = format!(
                    "Waited task [{}] was removed from the Plan Board; resuming.",
                    wake.trigger_id
                );
                let body = format_consolidated_wait_wake_body(
                    &headline,
                    &wake.buffered,
                    &[],
                    &contracts_suffix,
                    &bounded_touched,
                );
                let mut msg = SessionInboxMessage::new(SessionInboxKind::TaskUnblocked, body);
                msg.hop = 0;
                msg.topic = Some(wake.trigger_id);
                msg.touched_paths = bounded_touched;
                msg.progress_terminal_ids = wake.edited_peers;
                writes.push((wake.tid, msg));
            }
            self.dispatch_inbox_writes(
                "selt-task-removed-wake",
                Some(project_key),
                events_dir,
                writes,
            );
        }
    }

    pub(crate) fn wake_plan_waiters_on_owner_exit(
        &mut self,
        exited_tid: &str,
        exit_label: &str,
        participants: &[ExitedPlanTaskParticipant],
    ) {
        struct OwnerExitWake {
            waiter_tid: String,
            trigger_id: String,
            trigger_text: String,
            role: &'static str,
            buffered: Vec<(String, String)>,
            remaining: Vec<String>,
            touched: Vec<String>,
            edited_peers: Vec<String>,
        }

        if participants.is_empty() {
            return;
        }
        let mut by_project: std::collections::BTreeMap<String, Vec<OwnerExitWake>> =
            std::collections::BTreeMap::new();
        for idx in 0..self.plan_board_ui.board_sessions.len() {
            let (waiter_tid, status, proj) = {
                let entry = &self.plan_board_ui.board_sessions[idx];
                (
                    entry.terminal_id.clone(),
                    entry.status,
                    entry.project_key.clone(),
                )
            };
            if status != BoardSessionStatus::StandBy || waiter_tid == exited_tid {
                continue;
            }
            let target = self
                .plan_board_ui
                .plan_wait_registrations
                .get(&waiter_tid)
                .map(|r| r.target)
                .unwrap_or_default();
            let hit = participants.iter().find(|p| {
                p.project_key == proj
                    && !target.is_satisfied(p.state)
                    && self.plan_board_ui.board_sessions[idx]
                        .waiting_on_tasks
                        .iter()
                        .any(|w| w.eq_ignore_ascii_case(&p.task_id))
            });
            let Some(hit) = hit else {
                continue;
            };
            let trigger_id = &hit.task_id;
            let trigger_text = &hit.task_text;
            let role = hit.role;
            let remaining: Vec<String> = self.plan_board_ui.board_sessions[idx]
                .waiting_on_tasks
                .iter()
                .filter(|w| !w.eq_ignore_ascii_case(trigger_id))
                .cloned()
                .collect();
            self.plan_board_ui.board_sessions[idx]
                .waiting_on_tasks
                .clear();
            let reg = self.take_plan_wait_registration(&waiter_tid);
            if self.is_live_plan_wait_recipient(&waiter_tid, &proj) {
                self.plan_board_ui.board_sessions[idx].status = BoardSessionStatus::Working;
                let (buffered, touched, edited_peers) = reg
                    .map(|r| {
                        let touched = r.buffered_touched_paths();
                        let edited_peers = r.buffered_edited_peers();
                        (r.buffered_outcomes, touched, edited_peers)
                    })
                    .unwrap_or_default();
                by_project.entry(proj).or_default().push(OwnerExitWake {
                    waiter_tid,
                    trigger_id: trigger_id.clone(),
                    trigger_text: trigger_text.clone(),
                    role,
                    buffered,
                    remaining,
                    touched,
                    edited_peers,
                });
            }
        }
        let Some(events_dir) = self.terminals.events_dir().cloned() else {
            return;
        };
        for (proj, wakes) in by_project {
            self.ensure_board_notes_loaded_for_project(&proj);
            let contracts_suffix = format_contract_notes_summary(
                &self.plan_board_ui.board_notes,
                &proj,
                MAX_CLAIM_CONTRACTS_BYTES,
            )
            .map(|s| format!("\n\n{s}"))
            .unwrap_or_default();
            let mut writes = Vec::with_capacity(wakes.len());
            for wake in wakes {
                let bounded_touched = bound_inbox_touched_paths(&wake.touched);
                let headline = if exited_tid.is_empty() {
                    format!(
                        "Early wake — waited task [{}] ({}) {} {exit_label}.",
                        wake.trigger_id, wake.trigger_text, wake.role
                    )
                } else {
                    format!(
                        "Early wake — waited task [{}] ({}) {} tab {exited_tid} {exit_label} before completion.",
                        wake.trigger_id, wake.trigger_text, wake.role
                    )
                };
                let body = format_consolidated_wait_wake_body(
                    &headline,
                    &wake.buffered,
                    &wake.remaining,
                    &contracts_suffix,
                    &bounded_touched,
                );
                let mut msg = SessionInboxMessage::new(SessionInboxKind::TaskUnblocked, body);
                msg.hop = 0;
                msg.topic = Some(wake.trigger_id);
                if exited_tid.is_empty() {
                    msg.from_title = Some("Selt".to_string());
                } else {
                    msg.from_terminal_id = Some(exited_tid.to_string());
                }
                msg.touched_paths = bounded_touched;
                msg.progress_terminal_ids = wake.edited_peers;
                writes.push((wake.waiter_tid, msg));
            }
            self.dispatch_inbox_writes(
                "selt-task-owner-exit-wake",
                Some(&proj),
                events_dir.clone(),
                writes,
            );
        }
    }

    pub(crate) fn wake_plan_waiters_for_exited_terminal(
        &mut self,
        exited_tid: &str,
        exit_label: &str,
    ) {
        let active_proj = self.active_project_key();
        let mut participants = Vec::new();
        for task in &self.plan_board_ui.tasks {
            if let Some(ref id) = task.id {
                if task.owner_terminal_id.as_deref() == Some(exited_tid)
                    && task.state != PlanTaskState::Done
                {
                    participants.push(ExitedPlanTaskParticipant {
                        project_key: active_proj.clone(),
                        task_id: id.clone(),
                        task_text: task.text.clone(),
                        state: task.state,
                        role: "owner",
                    });
                } else if task.reviewer_terminal_id.as_deref() == Some(exited_tid)
                    && task.state == PlanTaskState::Review
                {
                    participants.push(ExitedPlanTaskParticipant {
                        project_key: active_proj.clone(),
                        task_id: id.clone(),
                        task_text: task.text.clone(),
                        state: task.state,
                        role: "reviewer",
                    });
                }
            }
        }
        for (proj_key, (_, tasks)) in &self.plan_board_ui.project_tasks {
            for task in tasks {
                if let Some(ref id) = task.id {
                    if task.owner_terminal_id.as_deref() == Some(exited_tid)
                        && task.state != PlanTaskState::Done
                    {
                        participants.push(ExitedPlanTaskParticipant {
                            project_key: proj_key.clone(),
                            task_id: id.clone(),
                            task_text: task.text.clone(),
                            state: task.state,
                            role: "owner",
                        });
                    } else if task.reviewer_terminal_id.as_deref() == Some(exited_tid)
                        && task.state == PlanTaskState::Review
                    {
                        participants.push(ExitedPlanTaskParticipant {
                            project_key: proj_key.clone(),
                            task_id: id.clone(),
                            task_text: task.text.clone(),
                            state: task.state,
                            role: "reviewer",
                        });
                    }
                }
            }
        }
        if !participants.is_empty() {
            self.wake_plan_waiters_on_owner_exit(exited_tid, exit_label, &participants);
        }
    }

    pub(crate) fn handle_cli_plan_task_add(&mut self, pending: PendingCliCommand) {
        let cmd = &pending.command;
        let (source_tid, _source_sid, source_project, _source_title) =
            match self.resolve_plan_task_caller(cmd, "plan_task_add") {
                Ok(v) => v,
                Err(err) => {
                    let _ = pending.reply_tx.send(CliControlResponse::err(err));
                    return;
                }
            };
        let replace = cmd.get("replace").and_then(Value::as_bool).unwrap_or(false);
        self.ensure_plan_tasks_loaded_for_project(&source_project);
        let (replaced_texts, replaced_ids): (Vec<String>, Vec<String>) = if replace {
            let texts = self
                .tasks_for_project(&source_project)
                .iter()
                .filter(|t| t.source.is_none())
                .map(|t| t.text.clone())
                .collect();
            let ids = self
                .tasks_for_project(&source_project)
                .iter()
                .filter(|t| t.source.is_none())
                .filter_map(|t| t.id.clone())
                .collect();
            (texts, ids)
        } else {
            (Vec::new(), Vec::new())
        };
        let Some(raw_tasks) = cmd.get("tasks").and_then(Value::as_array) else {
            let _ = pending.reply_tx.send(CliControlResponse::err(
                "plan_task_add requires a tasks array",
            ));
            return;
        };
        let mut specs = Vec::with_capacity(raw_tasks.len());
        for (i, item) in raw_tasks.iter().enumerate() {
            let Some(obj) = item.as_object() else {
                let _ = pending.reply_tx.send(CliControlResponse::err(format!(
                    "tasks[{i}] must be a JSON object"
                )));
                return;
            };
            let text = obj
                .get("text")
                .and_then(Value::as_str)
                .map(str::trim)
                .unwrap_or("");
            if text.is_empty() {
                let _ = pending.reply_tx.send(CliControlResponse::err(format!(
                    "tasks[{i}].text must not be empty"
                )));
                return;
            }
            let id = match obj.get("id") {
                None | Some(Value::Null) => None,
                Some(Value::String(s)) => {
                    let t = s.trim();
                    (!t.is_empty()).then(|| t.to_string())
                }
                Some(_) => {
                    let _ = pending.reply_tx.send(CliControlResponse::err(format!(
                        "tasks[{i}].id must be a string"
                    )));
                    return;
                }
            };
            let paths = match obj.get("paths") {
                None | Some(Value::Null) => Vec::new(),
                Some(Value::Array(arr)) => {
                    let mut out = Vec::with_capacity(arr.len());
                    for raw in arr {
                        let Some(s) = raw.as_str().map(str::trim).filter(|s| !s.is_empty()) else {
                            let _ = pending.reply_tx.send(CliControlResponse::err(format!(
                                "tasks[{i}].paths entries must be non-empty strings"
                            )));
                            return;
                        };
                        out.push(s.to_string());
                    }
                    out
                }
                Some(_) => {
                    let _ = pending.reply_tx.send(CliControlResponse::err(format!(
                        "tasks[{i}].paths must be an array of strings"
                    )));
                    return;
                }
            };
            let depends_on = match obj
                .get("dependsOn")
                .filter(|v| !v.is_null())
                .or_else(|| obj.get("depends_on"))
            {
                None | Some(Value::Null) => Vec::new(),
                Some(Value::Array(arr)) => {
                    let mut out = Vec::with_capacity(arr.len());
                    for raw in arr {
                        let Some(s) = raw.as_str().map(str::trim).filter(|s| !s.is_empty()) else {
                            let _ = pending.reply_tx.send(CliControlResponse::err(format!(
                                "tasks[{i}].dependsOn entries must be non-empty strings"
                            )));
                            return;
                        };
                        out.push(s.to_string());
                    }
                    out
                }
                Some(_) => {
                    let _ = pending.reply_tx.send(CliControlResponse::err(format!(
                        "tasks[{i}].dependsOn must be an array of strings"
                    )));
                    return;
                }
            };
            let invariants = match obj.get("invariants") {
                None | Some(Value::Null) => Vec::new(),
                Some(Value::Array(arr)) => {
                    let mut out = Vec::with_capacity(arr.len());
                    for raw in arr {
                        let Some(s) = raw.as_str() else {
                            let _ = pending.reply_tx.send(CliControlResponse::err(format!(
                                "tasks[{i}].invariants entries must be strings"
                            )));
                            return;
                        };
                        if s.contains('\0') {
                            let _ = pending.reply_tx.send(CliControlResponse::err(format!(
                                "tasks[{i}].invariants entries must not contain NUL bytes"
                            )));
                            return;
                        }
                        let trimmed = s.trim();
                        if trimmed.is_empty() {
                            let _ = pending.reply_tx.send(CliControlResponse::err(format!(
                                "tasks[{i}].invariants entries must be non-empty strings"
                            )));
                            return;
                        }
                        out.push(self.secret_vault.redact_str(trimmed));
                    }
                    out
                }
                Some(_) => {
                    let _ = pending.reply_tx.send(CliControlResponse::err(format!(
                        "tasks[{i}].invariants must be an array of strings"
                    )));
                    return;
                }
            };
            let model = match obj.get("model") {
                None | Some(Value::Null) => None,
                Some(Value::String(s)) => {
                    let t = s.trim();
                    (!t.is_empty()).then(|| t.to_string())
                }
                Some(_) => {
                    let _ = pending.reply_tx.send(CliControlResponse::err(format!(
                        "tasks[{i}].model must be a string"
                    )));
                    return;
                }
            };
            let reviewer_target = match obj
                .get("reviewerTarget")
                .filter(|v| !v.is_null())
                .or_else(|| obj.get("reviewer_target"))
            {
                None | Some(Value::Null) => None,
                Some(Value::String(s)) => {
                    if s.contains('\0') {
                        let _ = pending.reply_tx.send(CliControlResponse::err(format!(
                            "tasks[{i}].reviewerTarget must not contain NUL bytes"
                        )));
                        return;
                    }
                    let t = s.trim();
                    (!t.is_empty()).then(|| t.to_string())
                }
                Some(_) => {
                    let _ = pending.reply_tx.send(CliControlResponse::err(format!(
                        "tasks[{i}].reviewerTarget must be a string"
                    )));
                    return;
                }
            };
            let reviewer_model = match obj
                .get("reviewerModel")
                .filter(|v| !v.is_null())
                .or_else(|| obj.get("reviewer_model"))
            {
                None | Some(Value::Null) => None,
                Some(Value::String(s)) => {
                    if s.contains('\0') {
                        let _ = pending.reply_tx.send(CliControlResponse::err(format!(
                            "tasks[{i}].reviewerModel must not contain NUL bytes"
                        )));
                        return;
                    }
                    let t = s.trim();
                    (!t.is_empty()).then(|| t.to_string())
                }
                Some(_) => {
                    let _ = pending.reply_tx.send(CliControlResponse::err(format!(
                        "tasks[{i}].reviewerModel must be a string"
                    )));
                    return;
                }
            };
            specs.push(NewPlanTaskSpec {
                text: text.to_string(),
                id,
                paths,
                depends_on,
                invariants,
                model,
                reviewer_target,
                reviewer_model,
            });
        }

        let root = self.project_root_for_key(&source_project);
        let added_indices = match add_plan_tasks(
            self.tasks_for_project_mut(&source_project),
            &specs,
            root.as_deref(),
            replace,
        ) {
            Ok(indices) => indices,
            Err(err) => {
                let _ = pending.reply_tx.send(CliControlResponse::err(err));
                return;
            }
        };
        if !added_indices.is_empty() {
            self.set_external_no_progress_hops(&source_tid, 0);
        }
        if replace {
            self.plan_board_ui
                .pending_reviewer_spawns
                .retain(|(p, _)| p != &source_project);
        }
        if replace && !replaced_ids.is_empty() {
            let surviving_ids: HashSet<String> = self
                .tasks_for_project(&source_project)
                .iter()
                .filter_map(|t| t.id.as_deref().map(str::to_ascii_lowercase))
                .collect();
            let removed_ids: Vec<String> = replaced_ids
                .into_iter()
                .filter(|id| !surviving_ids.contains(&id.to_ascii_lowercase()))
                .collect();
            if !removed_ids.is_empty() {
                self.reconcile_plan_waiters_after_task_removal(&source_project, &removed_ids);
            }
        }
        if source_project == self.active_project_key() {
            self.sync_plan_scheduler();
        }
        if replace && !replaced_texts.is_empty() {
            let removed_refs: Vec<&str> = replaced_texts.iter().map(String::as_str).collect();
            self.persist_plan_file_for_project(&source_project, &removed_refs);
        } else {
            self.persist_plan_file_for_project(&source_project, &[]);
        }
        let tasks = self.tasks_for_project(&source_project);
        let ready_count = ready_plan_task_indices(tasks).len();
        let parallel_width = compute_dag_parallel_width(tasks);
        let recommended_workers = parallel_width;
        let _ = pending.reply_tx.send(CliControlResponse::ok_msg(
            format!("Added {} plan task(s)", added_indices.len()),
            Some(json!({
                "addedIndices": added_indices,
                "tasks": tasks,
                "readyCount": ready_count,
                "parallelWidth": parallel_width,
                "recommendedWorkers": recommended_workers,
            })),
        ));
    }

    pub(crate) fn handle_cli_plan_task_claim_next(&mut self, pending: PendingCliCommand) {
        let cmd = &pending.command;
        let (source_tid, source_sid, source_project, source_title) =
            match self.resolve_plan_task_caller(cmd, "plan_task_claim_next") {
                Ok(v) => v,
                Err(err) => {
                    let _ = pending.reply_tx.send(CliControlResponse::err(err));
                    return;
                }
            };
        self.ensure_plan_tasks_loaded_for_project(&source_project);
        let ready_indices = ready_plan_task_indices(self.tasks_for_project(&source_project));
        for idx in ready_indices {
            if validate_claim_plan_task(self.tasks_for_project(&source_project), idx, &source_tid)
                .is_err()
            {
                continue;
            }
            let task_paths = self.tasks_for_project(&source_project)[idx].paths.clone();
            let acquired_claim = if !task_paths.is_empty() {
                match self.acquire_project_claims_for_terminal(
                    &source_project,
                    &source_tid,
                    &source_title,
                    &task_paths,
                    Some(format!("plan task #{idx}")),
                ) {
                    Ok(claim) => Some(claim),
                    Err(AcquireClaimError::Conflict(_)) => continue,
                    Err(AcquireClaimError::Invalid(err)) => {
                        let _ = pending.reply_tx.send(CliControlResponse::err(err));
                        return;
                    }
                }
            } else {
                None
            };
            let task_snapshot = match claim_plan_task(
                self.tasks_for_project_mut(&source_project),
                idx,
                &source_tid,
                source_sid.as_deref(),
            ) {
                Ok(t) => t.clone(),
                Err(_) => {
                    if !task_paths.is_empty() {
                        let _ = self.release_project_claims_for_terminal(
                            &source_project,
                            &source_tid,
                            Some(&task_paths),
                        );
                    }
                    continue;
                }
            };
            self.mark_board_session_working_on_task(
                &source_project,
                &source_tid,
                source_sid.as_deref(),
                &source_title,
                &task_snapshot,
            );
            self.reset_terminal_round_evidence(&source_tid);
            self.ensure_board_notes_loaded_for_project(&source_project);
            let contract_topics: Vec<String> = self
                .plan_board_ui
                .board_notes
                .iter()
                .filter(|n| n.project_key == source_project && is_contract_or_decision_note(n))
                .map(|n| n.topic.clone())
                .collect();
            let mut msg = format!("Claimed plan task #{}: {}", idx + 1, task_snapshot.text);
            if let Some(inv_block) = format_task_invariants_block(&task_snapshot.invariants) {
                msg.push_str("\n\n");
                msg.push_str(&inv_block);
            }
            if let Some(summary) = format_contract_notes_summary(
                &self.plan_board_ui.board_notes,
                &source_project,
                MAX_CLAIM_CONTRACTS_BYTES,
            ) {
                msg.push_str("\n\n");
                msg.push_str(&summary);
            }
            let ok_resp = CliControlResponse::ok_msg(
                msg,
                Some(json!({
                    "claimed": true,
                    "taskIndex": idx,
                    "task": task_snapshot,
                    "claim": acquired_claim,
                    "contractTopics": contract_topics,
                })),
            );
            if acquired_claim.is_some() {
                self.persist_project_claims_with_reply(&source_project, pending.reply_tx, ok_resp);
            } else {
                let _ = pending.reply_tx.send(ok_resp);
            }
            return;
        }

        let tasks = self.tasks_for_project(&source_project);
        let all_done = !tasks.is_empty() && tasks.iter().all(|t| t.state == PlanTaskState::Done);
        let remaining_open = tasks
            .iter()
            .filter(|t| t.state != PlanTaskState::Done)
            .count();
        let blockers: Vec<Value> = blocking_dependencies_for_pending_tasks(tasks)
            .into_iter()
            .map(|b| {
                json!({
                    "taskIndex": b.task_index,
                    "taskId": b.task_id,
                    "taskText": b.task_text,
                    "blockedById": b.blocked_by_id,
                    "blockedByIndex": b.blocked_by_index,
                    "ownerTerminalId": b.owner_terminal_id,
                    "ownerSessionId": b.owner_session_id,
                })
            })
            .collect();
        let _ = pending.reply_tx.send(CliControlResponse::ok_msg(
            if all_done {
                "All plan tasks are done".to_string()
            } else {
                "No ready plan task available".to_string()
            },
            Some(json!({
                "claimed": false,
                "allDone": all_done,
                "remainingOpen": remaining_open,
                "blockers": blockers,
            })),
        ));
    }

    pub(crate) fn handle_cli_plan_task_wait(&mut self, pending: PendingCliCommand) {
        let cmd = &pending.command;
        let (source_tid, source_sid, source_project, source_title) =
            match self.resolve_plan_task_caller(cmd, "plan_task_wait") {
                Ok(v) => v,
                Err(err) => {
                    let _ = pending.reply_tx.send(CliControlResponse::err(err));
                    return;
                }
            };
        self.ensure_plan_tasks_loaded_for_project(&source_project);
        let Some(raw_ids) = cmd
            .get("taskIds")
            .filter(|v| !v.is_null())
            .or_else(|| cmd.get("task_ids"))
            .and_then(Value::as_array)
        else {
            let _ = pending.reply_tx.send(CliControlResponse::err(
                "plan_task_wait requires taskIds array",
            ));
            return;
        };
        if raw_ids.is_empty() || raw_ids.len() > MAX_TASK_DEPS {
            let _ = pending.reply_tx.send(CliControlResponse::err(format!(
                "taskIds must contain between 1 and {MAX_TASK_DEPS} task IDs"
            )));
            return;
        }
        let mode = match cmd.get("mode") {
            None | Some(Value::Null) => PlanWaitMode::All,
            Some(Value::String(raw)) => match PlanWaitMode::parse(raw) {
                Some(m) => m,
                None => {
                    let _ = pending.reply_tx.send(CliControlResponse::err(format!(
                        "invalid mode '{raw}' (expected all or any)"
                    )));
                    return;
                }
            },
            Some(_) => {
                let _ = pending.reply_tx.send(CliControlResponse::err(
                    "mode must be a string (all or any)",
                ));
                return;
            }
        };
        let target = match cmd.get("until") {
            None | Some(Value::Null) => PlanWaitTarget::Done,
            Some(Value::String(raw)) => match PlanWaitTarget::parse(raw) {
                Some(u) => u,
                None => {
                    let _ = pending.reply_tx.send(CliControlResponse::err(format!(
                        "invalid until '{raw}' (expected done or review)"
                    )));
                    return;
                }
            },
            Some(_) => {
                let _ = pending.reply_tx.send(CliControlResponse::err(
                    "until must be a string (done or review)",
                ));
                return;
            }
        };
        let mut normalized_ids = Vec::with_capacity(raw_ids.len());
        for raw in raw_ids {
            let Some(s) = raw.as_str() else {
                let _ = pending
                    .reply_tx
                    .send(CliControlResponse::err("taskIds entries must be strings"));
                return;
            };
            let norm = match normalize_task_id(s) {
                Ok(id) => id,
                Err(err) => {
                    let _ = pending.reply_tx.send(CliControlResponse::err(err));
                    return;
                }
            };
            if !normalized_ids
                .iter()
                .any(|existing: &String| existing.eq_ignore_ascii_case(&norm))
            {
                normalized_ids.push(norm);
            }
        }

        let mut satisfied_ids = Vec::new();
        let mut pre_satisfied_outcomes: Vec<(String, String)> = Vec::new();
        let mut pending_wait_ids = Vec::new();
        let mut blocking_owners = Vec::new();
        let mut blocked_ids = Vec::new();
        let mut dead_owner_ids = Vec::new();
        let mut unowned_ids = Vec::new();
        let other_live_sessions = self
            .terminals
            .tabs
            .iter()
            .filter(|t| {
                t.id != source_tid
                    && t.project_key == source_project
                    && t.exited_code.is_none()
                    && !t.session_ending
                    && !matches!(t.kind, TerminalTabKind::Shell { .. })
                    && !self.worldlines.is_candidate_terminal(&t.id)
            })
            .count();
        {
            let tasks = self.tasks_for_project(&source_project);
            for id in &normalized_ids {
                let Some((idx, task)) = tasks.iter().enumerate().find(|(_, t)| {
                    t.id.as_deref()
                        .is_some_and(|tid| tid.eq_ignore_ascii_case(id))
                }) else {
                    let _ = pending.reply_tx.send(CliControlResponse::err(format!(
                        "Unknown plan task ID '{id}'"
                    )));
                    return;
                };
                if target.is_satisfied(task.state) {
                    satisfied_ids.push(id.clone());
                    let state_str = match task.state {
                        PlanTaskState::Done => "done",
                        PlanTaskState::Review => "review",
                        PlanTaskState::Active => "active",
                        PlanTaskState::Pending => "pending",
                    };
                    pre_satisfied_outcomes.push((
                        id.to_ascii_lowercase(),
                        format!("- [{id}] {state_str}: {}", task.text),
                    ));
                } else {
                    if task.owner_terminal_id.as_deref() == Some(source_tid.as_str()) {
                        let _ = pending.reply_tx.send(CliControlResponse::err(format!(
                            "Cannot wait on task '{id}' because it is owned by this session ({source_tid})"
                        )));
                        return;
                    }
                    if task.blocked_reason.is_some() {
                        blocked_ids.push(id.clone());
                    } else if task.state != PlanTaskState::Review
                        && let Some(ref owner_tid) = task.owner_terminal_id
                    {
                        if !self.is_live_plan_wait_recipient(owner_tid, &source_project) {
                            dead_owner_ids.push(id.clone());
                        }
                    } else if task.state == PlanTaskState::Pending && other_live_sessions == 0 {
                        unowned_ids.push(id.clone());
                    }
                    pending_wait_ids.push(id.clone());
                    blocking_owners.push(json!({
                        "taskId": id,
                        "taskIndex": idx,
                        "taskText": task.text,
                        "state": match task.state {
                            PlanTaskState::Pending => "pending",
                            PlanTaskState::Active => "active",
                            PlanTaskState::Review => "review",
                            PlanTaskState::Done => "done",
                        },
                        "ownerTerminalId": task.owner_terminal_id,
                        "ownerSessionId": task.owner_session_id,
                        "blockedReason": task.blocked_reason,
                    }));
                }
            }
        }

        let already_satisfied = match mode {
            PlanWaitMode::All => pending_wait_ids.is_empty(),
            PlanWaitMode::Any => !satisfied_ids.is_empty(),
        };
        if already_satisfied {
            let ready_count =
                ready_plan_task_indices(self.tasks_for_project(&source_project)).len();
            let msg = if pending_wait_ids.is_empty() {
                if target == PlanWaitTarget::Review {
                    "All requested tasks are already in review or done".to_string()
                } else {
                    "All requested tasks are already done".to_string()
                }
            } else {
                format!(
                    "Wait condition (mode=any, until={}) already satisfied by: {}",
                    target.as_str(),
                    satisfied_ids.join(", ")
                )
            };
            let _ = pending.reply_tx.send(CliControlResponse::ok_msg(
                msg,
                Some(json!({
                    "standBy": false,
                    "alreadyDone": pending_wait_ids.is_empty(),
                    "alreadySatisfied": true,
                    "mode": mode.as_str(),
                    "until": target.as_str(),
                    "satisfiedTasks": satisfied_ids,
                    "remainingTasks": pending_wait_ids,
                    "readyCount": ready_count,
                })),
            ));
            return;
        }

        let unresolvable_count = blocked_ids.len() + dead_owner_ids.len() + unowned_ids.len();
        let cannot_standby = match mode {
            PlanWaitMode::All => unresolvable_count > 0,
            PlanWaitMode::Any => unresolvable_count >= pending_wait_ids.len(),
        };
        if cannot_standby {
            let mut reasons = Vec::new();
            if !blocked_ids.is_empty() {
                reasons.push(format!("blocked: {}", blocked_ids.join(", ")));
            }
            if !dead_owner_ids.is_empty() {
                reasons.push(format!("owner exited: {}", dead_owner_ids.join(", ")));
            }
            if !unowned_ids.is_empty() {
                reasons.push(format!(
                    "unowned with no other live sessions: {}",
                    unowned_ids.join(", ")
                ));
            }
            let _ = pending.reply_tx.send(CliControlResponse::ok_msg(
                format!(
                    "Did not enter StandBy because waited task(s) cannot progress ({})",
                    reasons.join("; ")
                ),
                Some(json!({
                    "standBy": false,
                    "blockedEarly": !blocked_ids.is_empty(),
                    "mode": mode.as_str(),
                    "until": target.as_str(),
                    "blockedTasks": blocked_ids,
                    "deadOwnerTasks": dead_owner_ids,
                    "unownedTasks": unowned_ids,
                    "waitingOnTasks": pending_wait_ids,
                    "alreadySatisfiedTasks": satisfied_ids,
                    "blockingOwners": blocking_owners,
                })),
            ));
            return;
        }

        if let Some(entry) = self
            .plan_board_ui
            .board_sessions
            .iter_mut()
            .find(|s| s.project_key == source_project && s.terminal_id == source_tid)
        {
            entry.status = BoardSessionStatus::StandBy;
            entry.waiting_on_tasks = pending_wait_ids.clone();
        } else {
            let parent_tid = self.session_parent_terminal_id(&source_tid, &source_project);
            let messageable = self
                .terminals
                .tabs
                .iter()
                .find(|t| t.id == source_tid)
                .is_some_and(tab_can_receive_inbox);
            self.plan_board_ui.board_sessions.push(BoardSessionEntry {
                terminal_id: source_tid.clone(),
                project_key: source_project.clone(),
                session_id: source_sid,
                title: source_title,
                parent_terminal_id: parent_tid,
                task_text: None,
                paths: Vec::new(),
                status: BoardSessionStatus::StandBy,
                waiting_on_tasks: pending_wait_ids.clone(),
                messageable,
            });
        }
        self.clear_plan_wait_registration(&source_tid);
        self.plan_board_ui.plan_wait_registrations.insert(
            source_tid,
            PlanWaitRegistration {
                wait_gen: NEXT_PLAN_WAIT_GEN.fetch_add(1, Ordering::Relaxed),
                mode,
                target,
                initial_task_ids: normalized_ids,
                buffered_outcomes: pre_satisfied_outcomes,
                buffered_task_edits: Vec::new(),
            },
        );

        let mode_hint = if mode == PlanWaitMode::Any {
            " (mode=any)"
        } else {
            ""
        };
        let target_hint = if target == PlanWaitTarget::Review {
            " until review"
        } else {
            ""
        };
        let _ = pending.reply_tx.send(CliControlResponse::ok_msg(
            format!(
                "Standing by{mode_hint} for task(s){target_hint}: {}",
                pending_wait_ids.join(", ")
            ),
            Some(json!({
                "standBy": true,
                "mode": mode.as_str(),
                "until": target.as_str(),
                "waitingOnTasks": pending_wait_ids,
                "alreadySatisfiedTasks": satisfied_ids,
                "blockingOwners": blocking_owners,
            })),
        ));
    }

    pub(crate) fn handle_cli_plan_task_claim(&mut self, pending: PendingCliCommand) {
        let cmd = &pending.command;
        let (source_tid, source_sid, source_project, source_title) =
            match self.resolve_plan_task_caller(cmd, "plan_task_claim") {
                Ok(v) => v,
                Err(err) => {
                    let _ = pending.reply_tx.send(CliControlResponse::err(err));
                    return;
                }
            };
        let PlanTaskSelector {
            index: task_index,
            id: task_id,
            text: task_text,
        } = match Self::parse_plan_task_selector(cmd) {
            Ok(v) => v,
            Err(err) => {
                let _ = pending.reply_tx.send(CliControlResponse::err(err));
                return;
            }
        };
        self.ensure_plan_tasks_loaded_for_project(&source_project);
        let idx = match resolve_plan_task_selector(
            self.tasks_for_project(&source_project),
            task_index,
            task_id,
            task_text,
        ) {
            Ok(i) => i,
            Err(err) => {
                let _ = pending.reply_tx.send(CliControlResponse::err(err));
                return;
            }
        };
        if let Err(err) =
            validate_claim_plan_task(self.tasks_for_project(&source_project), idx, &source_tid)
        {
            let _ = pending.reply_tx.send(CliControlResponse::err(err));
            return;
        }
        let task_paths = self.tasks_for_project(&source_project)[idx].paths.clone();
        let acquired_claim = if !task_paths.is_empty() {
            match self.acquire_project_claims_for_terminal(
                &source_project,
                &source_tid,
                &source_title,
                &task_paths,
                Some(format!("plan task #{idx}")),
            ) {
                Ok(claim) => Some(claim),
                Err(AcquireClaimError::Invalid(err)) => {
                    let _ = pending.reply_tx.send(CliControlResponse::err(err));
                    return;
                }
                Err(AcquireClaimError::Conflict(c)) => {
                    let _ = pending.reply_tx.send(CliControlResponse {
                        ok: false,
                        exit_code: 1,
                        message: None,
                        error: Some(format!(
                            "Claim conflict on '{}' held by '{}' ({})",
                            c.path, c.held_by_title, c.held_by_terminal_id
                        )),
                        data: Some(json!({
                            "conflict": true,
                            "path": c.path,
                            "heldByTerminalId": c.held_by_terminal_id,
                            "heldByRunId": c.held_by_run_id,
                            "heldByTitle": c.held_by_title,
                        })),
                    });
                    return;
                }
            }
        } else {
            None
        };

        let task_snapshot = match claim_plan_task(
            self.tasks_for_project_mut(&source_project),
            idx,
            &source_tid,
            source_sid.as_deref(),
        ) {
            Ok(t) => t.clone(),
            Err(err) => {
                if !task_paths.is_empty() {
                    let _ = self.release_project_claims_for_terminal(
                        &source_project,
                        &source_tid,
                        Some(&task_paths),
                    );
                }
                let _ = pending.reply_tx.send(CliControlResponse::err(err));
                return;
            }
        };

        self.ensure_board_notes_loaded_for_project(&source_project);
        let contract_topics: Vec<String> = self
            .plan_board_ui
            .board_notes
            .iter()
            .filter(|n| n.project_key == source_project && is_contract_or_decision_note(n))
            .map(|n| n.topic.clone())
            .collect();
        let mut msg = format!("Claimed plan task #{}: {}", idx + 1, task_snapshot.text);
        if let Some(inv_block) = format_task_invariants_block(&task_snapshot.invariants) {
            msg.push_str("\n\n");
            msg.push_str(&inv_block);
        }
        if let Some(summary) = format_contract_notes_summary(
            &self.plan_board_ui.board_notes,
            &source_project,
            MAX_CLAIM_CONTRACTS_BYTES,
        ) {
            msg.push_str("\n\n");
            msg.push_str(&summary);
        }
        let ok_resp = CliControlResponse::ok_msg(
            msg,
            Some(json!({
                "taskIndex": idx,
                "task": task_snapshot,
                "claim": acquired_claim,
                "contractTopics": contract_topics,
            })),
        );
        self.mark_board_session_working_on_task(
            &source_project,
            &source_tid,
            source_sid.as_deref(),
            &source_title,
            &task_snapshot,
        );
        self.reset_terminal_round_evidence(&source_tid);
        if acquired_claim.is_some() {
            self.persist_project_claims_with_reply(&source_project, pending.reply_tx, ok_resp);
        } else {
            let _ = pending.reply_tx.send(ok_resp);
        }
    }

    pub(crate) fn handle_cli_plan_task_submit_review(&mut self, pending: PendingCliCommand) {
        let cmd = &pending.command;
        let (source_tid, source_sid, source_project, source_title) =
            match self.resolve_plan_task_caller(cmd, "plan_task_submit_review") {
                Ok(v) => v,
                Err(err) => {
                    let _ = pending.reply_tx.send(CliControlResponse::err(err));
                    return;
                }
            };
        let PlanTaskSelector {
            index: task_index,
            id: task_id,
            text: task_text,
        } = match Self::parse_plan_task_selector(cmd) {
            Ok(v) => v,
            Err(err) => {
                let _ = pending.reply_tx.send(CliControlResponse::err(err));
                return;
            }
        };
        let explicit_reviewer_tid =
            first_non_empty_trimmed(cmd, &["reviewerTerminalId", "reviewer_terminal_id"])
                .map(ToString::to_string);
        let explicit_reviewer_info = if let Some(ref rtid) = explicit_reviewer_tid {
            let Some(rtab) = self.terminals.tabs.iter().find(|t| t.id == *rtid) else {
                let _ = pending
                    .reply_tx
                    .send(CliControlResponse::err("Reviewer terminal not found"));
                return;
            };
            if rtab.project_key != source_project {
                let _ = pending.reply_tx.send(CliControlResponse::err(
                    "Reviewer terminal must be in the same project",
                ));
                return;
            }
            if self.worldlines.is_candidate_terminal(rtid) {
                let _ = pending.reply_tx.send(CliControlResponse::err(
                    "Reviewer terminal cannot be an isolated Worldline candidate",
                ));
                return;
            }
            if !tab_can_receive_inbox(rtab) {
                let _ = pending.reply_tx.send(CliControlResponse::err(
                    "Reviewer terminal is not a live inbox-capable session",
                ));
                return;
            }
            if *rtid == source_tid {
                let _ = pending.reply_tx.send(CliControlResponse::err(
                    "Reviewer cannot be the same session as the task owner",
                ));
                return;
            }
            Some((rtid.clone(), rtab.title.clone()))
        } else {
            None
        };
        let raw_summary =
            first_non_empty_trimmed(cmd, &["summary", "message"]).unwrap_or("Ready for review");
        if raw_summary.contains('\0') {
            let _ = pending.reply_tx.send(CliControlResponse::err(
                "summary must not contain NUL bytes",
            ));
            return;
        }
        let summary = self.secret_vault.redact_str(raw_summary);

        self.ensure_plan_tasks_loaded_for_project(&source_project);
        let idx = match resolve_plan_task_selector(
            self.tasks_for_project(&source_project),
            task_index,
            task_id,
            task_text,
        ) {
            Ok(i) => i,
            Err(err) => {
                let _ = pending.reply_tx.send(CliControlResponse::err(err));
                return;
            }
        };

        // 3-tier reviewer resolution:
        // 1. Explicit `reviewer_terminal_id` passed by caller.
        // 2. Existing live inbox-capable `task.reviewer_terminal_id` (reused across Round 2+ after reopen).
        // 3. Configured cross-model `task.reviewer_target` (auto-spawned when no `StandBy(until="review")`
        //    batch waiter is waiting on this task and collaboration is not paused).
        let (reviewer_tid, reviewer_info) = if let Some((rtid, rtitle)) = explicit_reviewer_info {
            (Some(rtid.clone()), Some((rtid, rtitle)))
        } else if let Some(prev_rtid) = self
            .tasks_for_project(&source_project)
            .get(idx)
            .and_then(|t| t.reviewer_terminal_id.as_deref())
            && prev_rtid != source_tid
            && !self.worldlines.is_candidate_terminal(prev_rtid)
            && let Some(rtab) = self.terminals.tabs.iter().find(|t| {
                t.id == prev_rtid && t.project_key == source_project && tab_can_receive_inbox(t)
            })
        {
            (
                Some(prev_rtid.to_string()),
                Some((prev_rtid.to_string(), rtab.title.clone())),
            )
        } else {
            (None, None)
        };

        let has_standby_review_waiter = self
            .tasks_for_project(&source_project)
            .get(idx)
            .and_then(|t| t.id.as_deref())
            .is_some_and(|tid_id| {
                self.plan_board_ui.board_sessions.iter().any(|entry| {
                    entry.project_key == source_project
                        && entry.status == BoardSessionStatus::StandBy
                        && entry.terminal_id != source_tid
                        && self.is_live_plan_wait_recipient(&entry.terminal_id, &source_project)
                        && self
                            .plan_board_ui
                            .plan_wait_registrations
                            .get(&entry.terminal_id)
                            .is_some_and(|reg| {
                                reg.target == PlanWaitTarget::Review
                                    && (entry
                                        .waiting_on_tasks
                                        .iter()
                                        .any(|id| id.eq_ignore_ascii_case(tid_id))
                                        || (!entry.waiting_on_tasks.is_empty()
                                            && reg
                                                .initial_task_ids
                                                .iter()
                                                .any(|id| id.eq_ignore_ascii_case(tid_id))))
                            })
                })
            });

        let auto_spawn_reviewer = if reviewer_info.is_none()
            && !has_standby_review_waiter
            && !self.is_collab_paused(&source_project)
            && let Some(task) = self.tasks_for_project(&source_project).get(idx)
            && let Some(ref rtgt) = task.reviewer_target
        {
            let spawn_key = reviewer_spawn_key(idx, task.id.as_deref());
            if self
                .plan_board_ui
                .pending_reviewer_spawns
                .contains(&(source_project.clone(), spawn_key.clone()))
            {
                None
            } else {
                Some((rtgt.clone(), task.reviewer_model.clone(), spawn_key))
            }
        } else {
            None
        };

        let has_reviewer_route = reviewer_info.is_some() || auto_spawn_reviewer.is_some();
        let hop: u8 = match cmd.get("hop") {
            None => 1,
            Some(v) => match v.as_u64() {
                Some(0) if explicit_reviewer_tid.is_none() => 1,
                Some(n) if !has_reviewer_route && n <= u64::from(u8::MAX) => n as u8,
                Some(n) if (1..=u64::from(MAX_NO_PROGRESS_HOPS) + 1).contains(&n) => n as u8,
                _ => {
                    let _ = pending.reply_tx.send(CliControlResponse::err(format!(
                        "hop must be an integer between 1 and {MAX_NO_PROGRESS_HOPS}"
                    )));
                    return;
                }
            },
        };

        let will_notify = (reviewer_info.is_some()
            && !self.is_collab_paused(&source_project)
            && self.terminals.events_dir().is_some())
            || auto_spawn_reviewer.is_some();
        let review_target_key = if let Some(ref rtid) = reviewer_tid {
            format!("review:{rtid}")
        } else if let Some((ref rtgt, _, _)) = auto_spawn_reviewer {
            format!("review-target:{rtgt}")
        } else {
            "review:unknown".to_string()
        };
        let (hop, pending_peer_ack) = if will_notify {
            match self.enforce_peer_hop_limit(
                &source_tid,
                &review_target_key,
                hop,
                "review notification",
                "edit a file or wait for user input",
            ) {
                Ok(v) => v,
                Err(err) => {
                    let _ = pending.reply_tx.send(CliControlResponse::err(err));
                    return;
                }
            }
        } else {
            (hop, None)
        };
        let old_worker_id = self
            .tasks_for_project(&source_project)
            .get(idx)
            .and_then(|t| t.worker_id.clone());
        let task_snapshot = match submit_plan_task_review(
            self.tasks_for_project_mut(&source_project),
            idx,
            &source_tid,
            reviewer_tid.as_deref(),
        ) {
            Ok(t) => t.clone(),
            Err(err) => {
                let _ = pending.reply_tx.send(CliControlResponse::err(err));
                return;
            }
        };
        if let Some(wid) = old_worker_id {
            self.plan_board_ui.workers.remove(&wid);
        }

        let released_claims = if !task_snapshot.paths.is_empty() {
            self.release_project_claims_for_terminal(
                &source_project,
                &source_tid,
                Some(&task_snapshot.paths),
            )
        } else {
            0
        };

        let evidence_src = self.snapshot_work_evidence_source(&source_tid, &source_project);
        let review_round = task_snapshot.review_round;
        let submitted_task_id = task_snapshot.id.clone();

        // Check if any StandBy session is batch-waiting with `until=review` on this task.
        let mut still_waiting_review_waiters: Vec<(String, u64)> = Vec::new();
        let mut waking_review_waiters: Vec<(String, PlanWaitRegistration, Vec<String>)> =
            Vec::new();
        if let Some(ref tid_id) = submitted_task_id {
            let placeholder_line = format!(
                "- [{tid_id}] review (round {review_round}): {}",
                truncate_text_to_budget(&sanitize_inbox_untrusted_text(&summary), 200, 400)
            );
            for bs_idx in 0..self.plan_board_ui.board_sessions.len() {
                let (waiter_tid, status, proj) = {
                    let entry = &self.plan_board_ui.board_sessions[bs_idx];
                    (
                        entry.terminal_id.clone(),
                        entry.status,
                        entry.project_key.clone(),
                    )
                };
                if proj != source_project
                    || status != BoardSessionStatus::StandBy
                    || waiter_tid == source_tid
                {
                    continue;
                }
                let Some((wait_gen, wait_mode, wait_target, in_initial_batch)) = self
                    .plan_board_ui
                    .plan_wait_registrations
                    .get(&waiter_tid)
                    .map(|r| {
                        (
                            r.wait_gen,
                            r.mode,
                            r.target,
                            r.initial_task_ids
                                .iter()
                                .any(|id| id.eq_ignore_ascii_case(tid_id)),
                        )
                    })
                else {
                    continue;
                };
                if wait_target != PlanWaitTarget::Review {
                    continue;
                }
                let entry = &mut self.plan_board_ui.board_sessions[bs_idx];
                let before = entry.waiting_on_tasks.len();
                entry
                    .waiting_on_tasks
                    .retain(|id| !id.eq_ignore_ascii_case(tid_id));
                let removed_from_waiting = entry.waiting_on_tasks.len() < before;
                if !removed_from_waiting && (!in_initial_batch || entry.waiting_on_tasks.is_empty())
                {
                    continue;
                }
                let should_wake = removed_from_waiting
                    && (wait_mode == PlanWaitMode::Any || entry.waiting_on_tasks.is_empty());
                if should_wake {
                    let remaining = std::mem::take(&mut entry.waiting_on_tasks);
                    let reg = self.take_plan_wait_registration(&waiter_tid);
                    if self.is_live_plan_wait_recipient(&waiter_tid, &source_project)
                        && let Some(reg) = reg
                    {
                        self.plan_board_ui.board_sessions[bs_idx].status =
                            BoardSessionStatus::Working;
                        self.disarm_satisfied_batch_owners_for_waiter(
                            &source_project,
                            &waiter_tid,
                            &reg.initial_task_ids,
                            &remaining,
                            Some(&source_tid),
                        );
                        waking_review_waiters.push((waiter_tid, reg, remaining));
                    }
                } else {
                    if let Some(reg) = self
                        .plan_board_ui
                        .plan_wait_registrations
                        .get_mut(&waiter_tid)
                    {
                        reg.record_outcome(
                            tid_id,
                            Some(&source_tid),
                            placeholder_line.clone(),
                            &[],
                        );
                    }
                    still_waiting_review_waiters.push((waiter_tid, wait_gen));
                }
            }
        }

        let reviewer_batched_still_waiting = reviewer_tid
            .as_deref()
            .is_some_and(|rtid| still_waiting_review_waiters.iter().any(|(w, _)| w == rtid));
        let reviewer_woken_by_batch = reviewer_tid
            .as_deref()
            .is_some_and(|rtid| waking_review_waiters.iter().any(|(w, _, _)| w == rtid));
        let remaining_batch_tasks = if reviewer_batched_still_waiting {
            reviewer_tid.as_deref().and_then(|rtid| {
                self.plan_board_ui
                    .board_sessions
                    .iter()
                    .find(|s| s.terminal_id == rtid && s.status == BoardSessionStatus::StandBy)
                    .map(|s| s.waiting_on_tasks.len())
            })
        } else {
            None
        };
        let unblocked_terminals: Vec<String> = waking_review_waiters
            .iter()
            .map(|(w, _, _)| w.clone())
            .collect();
        let reviewer_title_for_batch: Option<String> =
            reviewer_info.as_ref().map(|(_, title)| title.clone());

        let notify_target = if !reviewer_batched_still_waiting
            && !reviewer_woken_by_batch
            && !self.is_collab_paused(&source_project)
            && let Some(events_dir) = self.terminals.events_dir().cloned()
            && let Some((rtid, rtitle)) = reviewer_info
        {
            Some((events_dir, rtid, rtitle))
        } else {
            None
        };
        let events_dir_for_batch = self.terminals.events_dir().cloned();
        let contracts_suffix = if !waking_review_waiters.is_empty() {
            self.ensure_board_notes_loaded_for_project(&source_project);
            format_contract_notes_summary(
                &self.plan_board_ui.board_notes,
                &source_project,
                MAX_CLAIM_CONTRACTS_BYTES,
            )
            .map(|s| format!("\n\n{s}"))
            .unwrap_or_default()
        } else {
            String::new()
        };

        if let Some((reviewer_target, reviewer_model, spawn_key)) = auto_spawn_reviewer {
            self.plan_board_ui
                .pending_reviewer_spawns
                .insert((source_project.clone(), spawn_key.clone()));
            if let Some(wake) = self.bg_wake.clone() {
                self.arm_collab_grace(&source_project);
                let spawn_tx = self.plan_board_ui.bg_reviewer_spawn_tx.clone();
                let reply_tx = pending.reply_tx;
                let reply_tx_err = reply_tx.clone();
                let project_key_cleanup = source_project.clone();
                let spawn_key_cleanup = spawn_key.clone();
                let queued = self.enqueue_ordered_after_claims(move || {
                    let evidence = collect_verified_work_evidence(&evidence_src);
                    let _ = spawn_tx.send(BgReviewerSpawnRequest {
                        source_project,
                        source_tid,
                        source_sid,
                        source_title,
                        task_index: idx,
                        spawn_key,
                        task_snapshot,
                        review_round,
                        summary,
                        evidence,
                        reviewer_target,
                        reviewer_model,
                        released_claims,
                        review_target_key,
                        hop,
                        reply_tx,
                    });
                    wake();
                });
                if !queued {
                    self.plan_board_ui
                        .pending_reviewer_spawns
                        .remove(&(project_key_cleanup, spawn_key_cleanup));
                    let _ = reply_tx_err.send(CliControlResponse::err(
                        "project claims writer thread is unavailable",
                    ));
                }
            } else {
                let evidence = collect_verified_work_evidence(&evidence_src);
                self.finish_cross_model_reviewer_spawn(BgReviewerSpawnRequest {
                    source_project,
                    source_tid,
                    source_sid,
                    source_title,
                    task_index: idx,
                    spawn_key,
                    task_snapshot,
                    review_round,
                    summary,
                    evidence,
                    reviewer_target,
                    reviewer_model,
                    released_claims,
                    review_target_key,
                    hop,
                    reply_tx: pending.reply_tx,
                });
            }
            return;
        }

        let hop_record_snapshot =
            self.snapshot_bg_external_hop_record(&source_tid, &review_target_key, hop);
        if let Some(wake) = self.bg_wake.clone() {
            let reply_tx = pending.reply_tx;
            let outcome_tx = self.plan_board_ui.bg_session_send_tx.clone();
            let inbox_tx = self.plan_board_ui.bg_external_inbox_tx.clone();
            let pending_evidence = self.plan_board_ui.plan_wait_pending_evidence.clone();
            let mut tracked_in_flight: Vec<String> = Vec::new();
            if let Some((_, ref rtid, _)) = notify_target {
                self.arm_collab_grace(&source_project);
                self.inc_pending_inbox_write(rtid);
                tracked_in_flight.push(rtid.clone());
            }
            if events_dir_for_batch.is_some() && !waking_review_waiters.is_empty() {
                self.arm_collab_grace(&source_project);
                for (wtid, _, _) in &waking_review_waiters {
                    self.inc_pending_inbox_write(wtid);
                    tracked_in_flight.push(wtid.clone());
                }
            }
            let reply_tx_err = reply_tx.clone();
            let reviewer_tid_for_job = reviewer_tid.clone();
            // Enqueue on the FIFO claims writer thread so `release_project_claims_for_terminal`'s
            // snapshot update lands on disk strictly before any reviewer/waiter wakes up or reply returns.
            let queued = self.enqueue_ordered_after_claims(move || {
                let evidence = collect_verified_work_evidence(&evidence_src);
                let worker_had_edits = !evidence.touched_files.is_empty();
                let mut notified_reviewer = false;
                let mut notify_err: Option<String> = None;
                let mut peer_exchange: Option<PeerExchangeEvent> = None;
                let mut reset_reviewer_hops_pairs: Vec<(String, String)> = Vec::new();
                let mut ack_peer_edit_pairs: Vec<(String, String, Option<u64>)> = Vec::new();
                let mut external_hop_record: Option<BgExternalHopRecord> = None;
                let mut pending_peer_ack = pending_peer_ack;

                if let Some((events_dir, rtid, rtitle)) = notify_target {
                    let body = build_review_inbox_body(idx, &task_snapshot, &summary, &evidence);
                    let mut msg = SessionInboxMessage::new(SessionInboxKind::SessionMessage, body);
                    msg.from_terminal_id = Some(source_tid.clone());
                    msg.from_session_id = source_sid.clone();
                    msg.from_title = Some(source_title.clone());
                    msg.touched_paths = evidence.touched_files.clone();
                    msg.hop = if worker_had_edits { 0 } else { hop };
                    match append_session_inbox_message(&events_dir, &rtid, &msg) {
                        Ok(_) => {
                            notified_reviewer = true;
                            let _ = inbox_tx.send(crate::external_inbox::BgInboxEnqueued {
                                terminal_id: rtid.clone(),
                                added: 1,
                                enqueued_at: Instant::now(),
                            });
                            peer_exchange = Some(PeerExchangeEvent::new(
                                source_project.clone(),
                                Some(source_tid.clone()),
                                source_title.clone(),
                                rtid.clone(),
                                rtitle,
                                &format!(
                                    "review task #{} (round {review_round}): {summary}",
                                    idx + 1
                                ),
                            ));
                            if let Some((editor, observer, seq)) = pending_peer_ack.take() {
                                ack_peer_edit_pairs.push((editor, observer, Some(seq)));
                            }
                            if worker_had_edits {
                                reset_reviewer_hops_pairs.push((source_tid.clone(), rtid.clone()));
                                ack_peer_edit_pairs.push((source_tid.clone(), rtid, None));
                            } else {
                                external_hop_record = Some(hop_record_snapshot.clone());
                            }
                        }
                        Err(err) => {
                            notify_err = Some(err);
                            let _ = inbox_tx.send(crate::external_inbox::BgInboxEnqueued {
                                terminal_id: rtid,
                                added: 0,
                                enqueued_at: Instant::now(),
                            });
                        }
                    }
                }

                let batch_item_line = submitted_task_id.as_deref().map(|tid_id| {
                    format_review_batch_item(tid_id, &task_snapshot, &summary, &evidence)
                });
                let append_wait_buffer = if let (Some(tid_id), Some(line)) =
                    (submitted_task_id.as_deref(), batch_item_line.as_deref())
                    && !still_waiting_review_waiters.is_empty()
                {
                    let mut updates = Vec::with_capacity(still_waiting_review_waiters.len());
                    let mut pending_guard = pending_evidence.lock().ok();
                    for (wtid, wait_gen) in still_waiting_review_waiters {
                        let entry = WaitBufferEntry {
                            task_id: tid_id.to_string(),
                            source_tid: Some(source_tid.clone()),
                            line: line.to_string(),
                            touched_files: evidence.touched_files.clone(),
                        };
                        if let Some(ref mut map) = pending_guard {
                            map.entry((wtid.clone(), wait_gen))
                                .or_default()
                                .push(entry.clone());
                        }
                        updates.push(WaitBufferUpdate {
                            waiter_tid: wtid,
                            wait_gen,
                            entry,
                        });
                    }
                    Some(updates)
                } else {
                    None
                };

                if let Some(ref events_dir) = events_dir_for_batch
                    && let Some(ref tid_id) = submitted_task_id
                    && let Some(ref item_line) = batch_item_line
                {
                    for (wtid, mut reg, remaining) in waking_review_waiters {
                        if let Ok(mut map) = pending_evidence.lock()
                            && let Some(entries) = map.remove(&(wtid.clone(), reg.wait_gen))
                        {
                            for entry in entries {
                                reg.record_outcome(
                                    &entry.task_id,
                                    entry.source_tid.as_deref(),
                                    entry.line,
                                    &entry.touched_files,
                                );
                            }
                        }
                        reg.record_outcome(
                            tid_id,
                            Some(&source_tid),
                            item_line.clone(),
                            &evidence.touched_files,
                        );
                        let bounded_touched =
                            bound_inbox_touched_paths(&reg.buffered_touched_paths());
                        let edited_peers = reg.buffered_edited_peers();
                        let headline = if reg.mode == PlanWaitMode::Any && !remaining.is_empty() {
                            format!(
                                "Task [{tid_id}] ready for review (mode=any): {}",
                                task_snapshot.text
                            )
                        } else if reg.initial_task_ids.len() > 1 {
                            format!(
                                "Batch ready for review ({} task(s), completed by [{tid_id}]).",
                                reg.initial_task_ids.len()
                            )
                        } else {
                            format!("Task [{tid_id}] ready for review: {}", task_snapshot.text)
                        };
                        let body = format_consolidated_wait_wake_body(
                            &headline,
                            &reg.buffered_outcomes,
                            &remaining,
                            &contracts_suffix,
                            &bounded_touched,
                        );
                        let mut msg =
                            SessionInboxMessage::new(SessionInboxKind::TaskUnblocked, body);
                        msg.hop = 0;
                        msg.topic = Some(tid_id.clone());
                        msg.from_terminal_id = Some(source_tid.clone());
                        msg.from_session_id = source_sid.clone();
                        msg.from_title = Some(source_title.clone());
                        msg.touched_paths = bounded_touched;
                        msg.progress_terminal_ids = edited_peers.clone();
                        match append_session_inbox_message(events_dir, &wtid, &msg) {
                            Ok(_) => {
                                let _ = inbox_tx.send(crate::external_inbox::BgInboxEnqueued {
                                    terminal_id: wtid.clone(),
                                    added: 1,
                                    enqueued_at: Instant::now(),
                                });
                                for peer_tid in &edited_peers {
                                    reset_reviewer_hops_pairs
                                        .push((peer_tid.clone(), wtid.clone()));
                                    ack_peer_edit_pairs
                                        .push((peer_tid.clone(), wtid.clone(), None));
                                }
                                if reviewer_tid_for_job.as_deref() == Some(wtid.as_str()) {
                                    notified_reviewer = true;
                                    if let Some((editor, observer, seq)) = pending_peer_ack.take() {
                                        ack_peer_edit_pairs.push((editor, observer, Some(seq)));
                                    }
                                    peer_exchange = Some(PeerExchangeEvent::new(
                                        source_project.clone(),
                                        Some(source_tid.clone()),
                                        source_title.clone(),
                                        wtid.clone(),
                                        reviewer_title_for_batch
                                            .clone()
                                            .unwrap_or_else(|| wtid.clone()),
                                        &format!(
                                            "review batch completed by task #{} (round {review_round}): {summary}",
                                            idx + 1
                                        ),
                                    ));
                                    if !worker_had_edits {
                                        external_hop_record = Some(hop_record_snapshot.clone());
                                    }
                                }
                            }
                            Err(err) => {
                                let _ = inbox_tx.send(crate::external_inbox::BgInboxEnqueued {
                                    terminal_id: wtid.clone(),
                                    added: 0,
                                    enqueued_at: Instant::now(),
                                });
                                if reviewer_tid_for_job.as_deref() == Some(wtid.as_str()) {
                                    notify_err = Some(err);
                                }
                            }
                        }
                    }
                }

                if peer_exchange.is_some()
                    || external_hop_record.is_some()
                    || !reset_reviewer_hops_pairs.is_empty()
                    || !ack_peer_edit_pairs.is_empty()
                    || evidence.sidecar_end_offset.is_some()
                    || append_wait_buffer.is_some()
                {
                    let _ = outcome_tx.send(BgSessionSendOutcome {
                        ok: true,
                        target_tid: source_tid.clone(),
                        dedupe_key: None,
                        rollback_waiter_tid: None,
                        disarm_parent_tid: None,
                        peer_exchange,
                        reopen_working: None,
                        external_hop_record,
                        reset_reviewer_hops_pairs,
                        ack_peer_edit_pairs,
                        record_review_sidecar_offset: evidence
                            .sidecar_end_offset
                            .map(|off| (source_tid, off)),
                        advance_round_sidecar_offset: None,
                        reset_round_evidence_tid: None,
                        append_wait_buffer,
                    });
                }

                let mut data = json!({
                    "taskIndex": idx,
                    "task": task_snapshot,
                    "reviewRound": review_round,
                    "releasedClaims": released_claims,
                    "notifiedReviewer": notified_reviewer,
                    "hop": if worker_had_edits { 0 } else { hop },
                    "evidence": evidence.to_json(),
                });
                if let Some(ref rtid) = reviewer_tid_for_job
                    && let Some(obj) = data.as_object_mut()
                {
                    obj.insert("reviewerTerminalId".into(), json!(rtid));
                }
                if reviewer_batched_still_waiting {
                    if let Some(obj) = data.as_object_mut() {
                        obj.insert("batchedForWaiter".into(), json!(true));
                        if let Some(rem) = remaining_batch_tasks {
                            obj.insert("remainingBatchTasks".into(), json!(rem));
                        }
                    }
                } else if !unblocked_terminals.is_empty()
                    && let Some(obj) = data.as_object_mut()
                {
                    obj.insert("batchCompleted".into(), json!(reviewer_woken_by_batch));
                    obj.insert("unblockedTerminals".into(), json!(unblocked_terminals));
                }
                let mut resp_msg = format!(
                    "Submitted plan task #{} for review (round {review_round})",
                    idx + 1
                );
                if reviewer_batched_still_waiting && let Some(rem) = remaining_batch_tasks {
                    resp_msg.push_str(&format!(
                        " — buffered for batch-waiting reviewer ({rem} sibling task(s) remaining)"
                    ));
                }
                if let Some(err) = notify_err {
                    if let Some(obj) = data.as_object_mut() {
                        obj.insert("notifyError".into(), json!(err));
                    }
                    resp_msg.push_str(&format!(" — failed to notify reviewer: {err}"));
                }
                let _ = reply_tx.send(CliControlResponse::ok_msg(resp_msg, Some(data)));
                wake();
            });
            if !queued {
                for tid in &tracked_in_flight {
                    self.dec_pending_inbox_write(tid);
                }
                let _ = reply_tx_err.send(CliControlResponse::err(
                    "project claims writer thread is unavailable",
                ));
            }
        } else {
            let evidence = collect_verified_work_evidence(&evidence_src);
            let worker_had_edits = !evidence.touched_files.is_empty();
            if let Some(off) = evidence.sidecar_end_offset {
                self.plan_board_ui
                    .terminal_last_review_sidecar_offset
                    .entry(source_tid.clone())
                    .and_modify(|prev| *prev = (*prev).max(off))
                    .or_insert(off);
            }
            let mut pending_peer_ack = pending_peer_ack;
            let mut notified_reviewer = false;
            let mut notify_err: Option<String> = None;
            if let Some((events_dir, rtid, rtitle)) = notify_target {
                let body = build_review_inbox_body(idx, &task_snapshot, &summary, &evidence);
                let mut msg = SessionInboxMessage::new(SessionInboxKind::SessionMessage, body);
                msg.from_terminal_id = Some(source_tid.clone());
                msg.from_session_id = source_sid.clone();
                msg.from_title = Some(source_title.clone());
                msg.touched_paths = evidence.touched_files.clone();
                msg.hop = if worker_had_edits { 0 } else { hop };
                match append_session_inbox_message(&events_dir, &rtid, &msg) {
                    Ok(_) => {
                        self.note_external_inbox_enqueued(&rtid, 1);
                        if let Some((editor, observer, seq)) = pending_peer_ack.take() {
                            self.ack_peer_edit_progress_seq(&editor, &observer, Some(seq));
                        }
                        if worker_had_edits {
                            self.reset_external_peer_pair_hops(&source_tid, &rtid);
                            self.ack_peer_edit_progress(&source_tid, &rtid);
                        } else {
                            self.record_external_target_hop(&source_tid, &review_target_key, hop);
                        }
                        self.record_peer_exchange(PeerExchangeEvent::new(
                            source_project.clone(),
                            Some(source_tid.clone()),
                            source_title.clone(),
                            rtid,
                            rtitle,
                            &format!("review task #{} (round {review_round}): {summary}", idx + 1),
                        ));
                        notified_reviewer = true;
                    }
                    Err(err) => {
                        notify_err = Some(err);
                    }
                }
            }
            if let Some(ref tid_id) = submitted_task_id {
                let item_line =
                    format_review_batch_item(tid_id, &task_snapshot, &summary, &evidence);
                for (wtid, wait_gen) in &still_waiting_review_waiters {
                    if let Some(reg) = self.plan_board_ui.plan_wait_registrations.get_mut(wtid)
                        && reg.wait_gen == *wait_gen
                    {
                        reg.record_outcome(
                            tid_id,
                            Some(&source_tid),
                            item_line.clone(),
                            &evidence.touched_files,
                        );
                    }
                }
                if let Some(ref events_dir) = events_dir_for_batch {
                    for (wtid, mut reg, remaining) in waking_review_waiters {
                        reg.record_outcome(
                            tid_id,
                            Some(&source_tid),
                            item_line.clone(),
                            &evidence.touched_files,
                        );
                        let bounded_touched =
                            bound_inbox_touched_paths(&reg.buffered_touched_paths());
                        let edited_peers = reg.buffered_edited_peers();
                        let headline = if reg.mode == PlanWaitMode::Any && !remaining.is_empty() {
                            format!(
                                "Task [{tid_id}] ready for review (mode=any): {}",
                                task_snapshot.text
                            )
                        } else if reg.initial_task_ids.len() > 1 {
                            format!(
                                "Batch ready for review ({} task(s), completed by [{tid_id}]).",
                                reg.initial_task_ids.len()
                            )
                        } else {
                            format!("Task [{tid_id}] ready for review: {}", task_snapshot.text)
                        };
                        let body = format_consolidated_wait_wake_body(
                            &headline,
                            &reg.buffered_outcomes,
                            &remaining,
                            &contracts_suffix,
                            &bounded_touched,
                        );
                        let mut msg =
                            SessionInboxMessage::new(SessionInboxKind::TaskUnblocked, body);
                        msg.hop = 0;
                        msg.topic = Some(tid_id.clone());
                        msg.from_terminal_id = Some(source_tid.clone());
                        msg.from_session_id = source_sid.clone();
                        msg.from_title = Some(source_title.clone());
                        msg.touched_paths = bounded_touched;
                        msg.progress_terminal_ids = edited_peers.clone();
                        match append_session_inbox_message(events_dir, &wtid, &msg) {
                            Ok(_) => {
                                self.note_external_inbox_enqueued(&wtid, 1);
                                for peer_tid in &edited_peers {
                                    self.reset_external_peer_pair_hops(peer_tid, &wtid);
                                    self.ack_peer_edit_progress(peer_tid, &wtid);
                                }
                                if reviewer_tid.as_deref() == Some(wtid.as_str()) {
                                    notified_reviewer = true;
                                    if let Some((editor, observer, seq)) = pending_peer_ack.take() {
                                        self.ack_peer_edit_progress_seq(
                                            &editor,
                                            &observer,
                                            Some(seq),
                                        );
                                    }
                                    self.record_peer_exchange(PeerExchangeEvent::new(
                                        source_project.clone(),
                                        Some(source_tid.clone()),
                                        source_title.clone(),
                                        wtid.clone(),
                                        reviewer_title_for_batch
                                            .clone()
                                            .unwrap_or_else(|| wtid.clone()),
                                        &format!(
                                            "review batch completed by task #{} (round {review_round}): {summary}",
                                            idx + 1
                                        ),
                                    ));
                                    if !worker_had_edits {
                                        self.record_external_target_hop(
                                            &source_tid,
                                            &review_target_key,
                                            hop,
                                        );
                                    }
                                }
                            }
                            Err(err) => {
                                if reviewer_tid.as_deref() == Some(wtid.as_str()) {
                                    notify_err = Some(err);
                                }
                            }
                        }
                    }
                }
            }
            let mut data = json!({
                "taskIndex": idx,
                "task": task_snapshot,
                "reviewRound": review_round,
                "releasedClaims": released_claims,
                "notifiedReviewer": notified_reviewer,
                "hop": if worker_had_edits { 0 } else { hop },
                "evidence": evidence.to_json(),
            });
            if let Some(ref rtid) = reviewer_tid
                && let Some(obj) = data.as_object_mut()
            {
                obj.insert("reviewerTerminalId".into(), json!(rtid));
            }
            if reviewer_batched_still_waiting {
                if let Some(obj) = data.as_object_mut() {
                    obj.insert("batchedForWaiter".into(), json!(true));
                    if let Some(rem) = remaining_batch_tasks {
                        obj.insert("remainingBatchTasks".into(), json!(rem));
                    }
                }
            } else if !unblocked_terminals.is_empty()
                && let Some(obj) = data.as_object_mut()
            {
                obj.insert("batchCompleted".into(), json!(reviewer_woken_by_batch));
                obj.insert("unblockedTerminals".into(), json!(unblocked_terminals));
            }
            let mut resp_msg = format!(
                "Submitted plan task #{} for review (round {review_round})",
                idx + 1
            );
            if reviewer_batched_still_waiting && let Some(rem) = remaining_batch_tasks {
                resp_msg.push_str(&format!(
                    " — buffered for batch-waiting reviewer ({rem} sibling task(s) remaining)"
                ));
            }
            if let Some(err) = notify_err {
                if let Some(obj) = data.as_object_mut() {
                    obj.insert("notifyError".into(), json!(err));
                }
                resp_msg.push_str(&format!(" — failed to notify reviewer: {err}"));
            }
            let _ = pending
                .reply_tx
                .send(CliControlResponse::ok_msg(resp_msg, Some(data)));
        }
    }

    pub(crate) fn finish_cross_model_reviewer_spawn(&mut self, req: BgReviewerSpawnRequest) {
        self.plan_board_ui
            .pending_reviewer_spawns
            .remove(&(req.source_project.clone(), req.spawn_key.clone()));
        if let Some(off) = req.evidence.sidecar_end_offset
            && self.terminals.tabs.iter().any(|t| t.id == req.source_tid)
        {
            self.plan_board_ui
                .terminal_last_review_sidecar_offset
                .entry(req.source_tid.clone())
                .and_modify(|prev| *prev = (*prev).max(off))
                .or_insert(off);
        }

        let live_idx = {
            let tasks = self.tasks_for_project(&req.source_project);
            if let Some(ref tid_id) = req.task_snapshot.id {
                tasks.iter().position(|t| {
                    t.id.as_deref()
                        .is_some_and(|id| id.eq_ignore_ascii_case(tid_id))
                })
            } else {
                tasks
                    .get(req.task_index)
                    .filter(|t| t.text.trim() == req.task_snapshot.text.trim())
                    .map(|_| req.task_index)
                    .or_else(|| {
                        tasks
                            .iter()
                            .position(|t| t.text.trim() == req.task_snapshot.text.trim())
                    })
            }
        };

        let still_eligible = live_idx.is_some_and(|i| {
            let t = &self.tasks_for_project(&req.source_project)[i];
            t.state == PlanTaskState::Review
                && t.review_round == req.review_round
                && t.reviewer_terminal_id.is_none()
                && t.text == req.task_snapshot.text
                && t.owner_terminal_id == req.task_snapshot.owner_terminal_id
                && t.reviewer_target.as_deref() == Some(req.reviewer_target.as_str())
                && !self.is_collab_paused(&req.source_project)
        });
        if !still_eligible {
            let current_task = live_idx
                .and_then(|i| self.tasks_for_project(&req.source_project).get(i).cloned())
                .unwrap_or(req.task_snapshot);
            let _ = req.reply_tx.send(CliControlResponse::ok_msg(
                format!(
                    "Submitted plan task #{} for review (round {})",
                    req.task_index + 1,
                    req.review_round
                ),
                Some(json!({
                    "taskIndex": live_idx.unwrap_or(req.task_index),
                    "task": current_task,
                    "reviewRound": req.review_round,
                    "releasedClaims": req.released_claims,
                    "notifiedReviewer": false,
                    "reviewerSpawnSkipped": true,
                    "evidence": req.evidence.to_json(),
                })),
            ));
            return;
        }
        let slot_idx = live_idx.expect("eligible task index");

        let parent_tid = self
            .session_parent_terminal_id(&req.source_tid, &req.source_project)
            .filter(|pid| {
                self.terminals
                    .tabs
                    .iter()
                    .any(|t| t.id == *pid && t.project_key == req.source_project)
            })
            .unwrap_or_else(|| req.source_tid.clone());
        let parent_sid = self
            .terminals
            .tabs
            .iter()
            .find(|t| t.id == parent_tid)
            .and_then(|t| match &t.kind {
                TerminalTabKind::Agent { session_id, .. }
                | TerminalTabKind::ExternalCli { session_id, .. } => session_id.clone(),
                TerminalTabKind::Shell { .. } => None,
            })
            .or_else(|| {
                if parent_tid == req.source_tid {
                    req.source_sid.clone()
                } else {
                    None
                }
            });

        let is_external_cli = req.reviewer_target != "agent";
        let target_label = if !is_external_cli {
            "Agent".to_string()
        } else if let Some(cli) = ExternalCli::from_id(&req.reviewer_target) {
            cli.label().to_string()
        } else {
            req.reviewer_target.clone()
        };
        let task_label = req
            .task_snapshot
            .id
            .as_deref()
            .map(|id| format!("Review [{id}]"))
            .unwrap_or_else(|| format!("Review #{}", slot_idx + 1));
        let reviewer_title = format!("{target_label} · {task_label}");
        let prompt = build_cross_model_reviewer_prompt(
            slot_idx,
            &req.task_snapshot,
            &req.source_tid,
            &req.source_title,
            &req.summary,
            &req.evidence,
            is_external_cli,
        );

        let spawn_res: ReviewerSpawnResult = {
            #[cfg(test)]
            let test_res =
                if let Some(mut spawner) = self.plan_board_ui.test_reviewer_spawner.take() {
                    let args = crate::plan_board_panel::TestReviewerSpawnArgs {
                        project_key: req.source_project.clone(),
                        parent_tid: parent_tid.clone(),
                        target: req.reviewer_target.clone(),
                        model: req.reviewer_model.clone(),
                        title: reviewer_title.clone(),
                        prompt: prompt.clone(),
                    };
                    let res = spawner(self, &args);
                    self.plan_board_ui.test_reviewer_spawner = Some(spawner);
                    Some(res)
                } else {
                    None
                };
            #[cfg(not(test))]
            let test_res: Option<ReviewerSpawnResult> = None;

            if let Some(res) = test_res {
                res
            } else {
                let cwd = self
                    .project_root_for_key(&req.source_project)
                    .unwrap_or_else(|| self.default_terminal_cwd());
                if req.reviewer_target == "agent" {
                    let (provider_override, model_override) = req
                        .reviewer_model
                        .as_deref()
                        .map(crate::cli_bridge::split_provider_model)
                        .map(|(p, m)| (p, Some(m)))
                        .unwrap_or((None, None));
                    self.spawn_core_agent_handoff(crate::terminal_chooser::CoreAgentHandoffOpts {
                        cwd_override: Some(cwd),
                        project_key_override: Some(req.source_project.clone()),
                        source_terminal_id: Some(parent_tid.clone()),
                        source_session_id: parent_sid.clone(),
                        notify_parent: false,
                        provider_override,
                        model_override,
                        effort_override: None,
                        use_delegated_defaults: req.reviewer_model.is_none(),
                        initial_prompt: prompt,
                        title_override: Some(reviewer_title.clone()),
                        focus: false,
                    })
                    .map(|(tid, sid)| {
                        (
                            tid,
                            (!sid.is_empty()).then_some(sid),
                            reviewer_title.clone(),
                        )
                    })
                } else if let Some(cli) = ExternalCli::from_id(&req.reviewer_target) {
                    crate::terminal_chooser::spawn_external_cli_handoff(
                        self,
                        crate::terminal_chooser::ExternalCliHandoff {
                            cwd,
                            project_key_override: Some(req.source_project.clone()),
                            source_terminal_id: Some(parent_tid.clone()),
                            source_session_id: parent_sid.clone(),
                            notify_parent: false,
                            cli,
                            prompt: &prompt,
                            model: req.reviewer_model.as_deref(),
                            effort: None,
                            title_override: Some(&reviewer_title),
                            focus: false,
                        },
                    )
                    .map(|tid| (tid, None, reviewer_title.clone()))
                } else {
                    Err(format!(
                        "Unsupported reviewer target '{}'",
                        req.reviewer_target
                    ))
                }
            }
        };

        match spawn_res {
            Ok((spawned_tid, spawned_sid, resolved_title)) => {
                let mut actual_title = resolved_title;
                let mut messageable = false;
                if let Some(tab) = self.terminals.tabs.iter_mut().find(|t| t.id == spawned_tid) {
                    if parent_tid != spawned_tid {
                        tab.handoff_parent = Some(TerminalHandoffParent {
                            terminal_id: parent_tid.clone(),
                            session_id: parent_sid.clone(),
                            notify_on_settle: false,
                        });
                    }
                    actual_title = tab.title.clone();
                    messageable = tab_can_receive_inbox(tab);
                }
                self.plan_board_ui
                    .board_sessions
                    .retain(|s| s.terminal_id != spawned_tid);
                self.plan_board_ui.board_sessions.push(BoardSessionEntry {
                    terminal_id: spawned_tid.clone(),
                    project_key: req.source_project.clone(),
                    session_id: spawned_sid.clone(),
                    title: actual_title.clone(),
                    parent_terminal_id: (parent_tid != spawned_tid).then_some(parent_tid.clone()),
                    task_text: Some(format!(
                        "Review: {}",
                        truncate_text_to_budget(
                            &sanitize_inbox_untrusted_text(&req.task_snapshot.text),
                            120,
                            200
                        )
                    )),
                    paths: Vec::new(),
                    status: BoardSessionStatus::Working,
                    waiting_on_tasks: Vec::new(),
                    messageable,
                });
                let updated_task = {
                    let tasks = self.tasks_for_project_mut(&req.source_project);
                    if let Some(slot) = tasks.get_mut(slot_idx) {
                        slot.reviewer_terminal_id = Some(spawned_tid.clone());
                        slot.clone()
                    } else {
                        let mut fallback = req.task_snapshot.clone();
                        fallback.reviewer_terminal_id = Some(spawned_tid.clone());
                        fallback
                    }
                };
                self.record_peer_exchange(PeerExchangeEvent::new(
                    req.source_project.clone(),
                    Some(req.source_tid.clone()),
                    req.source_title.clone(),
                    spawned_tid.clone(),
                    actual_title.clone(),
                    &format!(
                        "auto-routed review task #{} (round {}) to {}: {}",
                        slot_idx + 1,
                        req.review_round,
                        req.reviewer_target,
                        req.summary
                    ),
                ));
                let worker_had_edits = !req.evidence.touched_files.is_empty();
                if worker_had_edits {
                    self.ack_peer_edit_progress(&req.source_tid, &spawned_tid);
                } else {
                    self.record_external_target_hop(
                        &req.source_tid,
                        &req.review_target_key,
                        req.hop,
                    );
                    self.record_external_target_hop(
                        &req.source_tid,
                        &format!("peer:{spawned_tid}"),
                        req.hop,
                    );
                }
                let data = json!({
                    "taskIndex": slot_idx,
                    "task": updated_task,
                    "reviewRound": req.review_round,
                    "releasedClaims": req.released_claims,
                    "notifiedReviewer": true,
                    "reviewerTerminalId": spawned_tid,
                    "hop": if worker_had_edits { 0 } else { req.hop },
                    "spawnedReviewer": {
                        "terminalId": spawned_tid,
                        "sessionId": spawned_sid,
                        "target": req.reviewer_target,
                        "model": req.reviewer_model,
                        "title": actual_title,
                    },
                    "evidence": req.evidence.to_json(),
                });
                let _ = req.reply_tx.send(CliControlResponse::ok_msg(
                    format!(
                        "Submitted plan task #{} for review (round {}) — spawned {} reviewer ({})",
                        slot_idx + 1,
                        req.review_round,
                        req.reviewer_target,
                        spawned_tid
                    ),
                    Some(data),
                ));
            }
            Err(err) => {
                let current_task = self
                    .tasks_for_project(&req.source_project)
                    .get(slot_idx)
                    .cloned()
                    .unwrap_or(req.task_snapshot);
                if let Some(ref task_id) = current_task.id {
                    let failure = ExitedPlanTaskParticipant {
                        project_key: req.source_project.clone(),
                        task_id: task_id.clone(),
                        task_text: current_task.text.clone(),
                        state: current_task.state,
                        role: "reviewer",
                    };
                    self.wake_plan_waiters_on_owner_exit(
                        "",
                        &format!("spawn for '{}' failed: {err}", req.reviewer_target),
                        &[failure],
                    );
                }
                let data = json!({
                    "taskIndex": slot_idx,
                    "task": current_task,
                    "reviewRound": req.review_round,
                    "releasedClaims": req.released_claims,
                    "notifiedReviewer": false,
                    "reviewerSpawnError": err,
                    "evidence": req.evidence.to_json(),
                });
                let _ = req.reply_tx.send(CliControlResponse::ok_msg(
                    format!(
                        "Submitted plan task #{} for review (round {}) — failed to spawn {} reviewer: {err}",
                        slot_idx + 1,
                        req.review_round,
                        req.reviewer_target
                    ),
                    Some(data),
                ));
            }
        }
    }

    pub(crate) fn handle_cli_plan_task_complete(&mut self, pending: PendingCliCommand) {
        let cmd = &pending.command;
        let (source_tid, source_sid, source_project, source_title) =
            match self.resolve_plan_task_caller(cmd, "plan_task_complete") {
                Ok(v) => v,
                Err(err) => {
                    let _ = pending.reply_tx.send(CliControlResponse::err(err));
                    return;
                }
            };
        let PlanTaskSelector {
            index: task_index,
            id: task_id,
            text: task_text,
        } = match Self::parse_plan_task_selector(cmd) {
            Ok(v) => v,
            Err(err) => {
                let _ = pending.reply_tx.send(CliControlResponse::err(err));
                return;
            }
        };
        let outcome = match non_empty_trimmed(cmd.get("outcome")) {
            None => PlanTaskCompleteOutcome::Done,
            Some(raw) => match PlanTaskCompleteOutcome::parse(raw) {
                Some(o) => o,
                None => {
                    let _ = pending.reply_tx.send(CliControlResponse::err(format!(
                        "invalid outcome '{raw}' (expected done, reopen, or blocked)"
                    )));
                    return;
                }
            },
        };
        let raw_reason = non_empty_trimmed(cmd.get("reason"));
        let redacted_reason = raw_reason.map(|r| self.secret_vault.redact_str(r));
        let raw_message = non_empty_trimmed(cmd.get("message"));
        if let Some(m) = raw_message {
            if m.contains('\0') {
                let _ = pending.reply_tx.send(CliControlResponse::err(
                    "message must not contain NUL bytes",
                ));
                return;
            }
            if m.chars().count() > MAX_SESSION_INBOX_BODY_CHARS {
                let _ = pending.reply_tx.send(CliControlResponse::err(format!(
                    "message exceeds {MAX_SESSION_INBOX_BODY_CHARS} characters"
                )));
                return;
            }
        }
        let redacted_message = raw_message.map(|m| self.secret_vault.redact_str(m));
        let notify_on_done = match cmd
            .get("notifyOnDone")
            .filter(|v| !v.is_null())
            .or_else(|| cmd.get("notify_on_done"))
        {
            None | Some(Value::Null) => true,
            Some(Value::Bool(b)) => *b,
            Some(_) => {
                let _ = pending
                    .reply_tx
                    .send(CliControlResponse::err("notifyOnDone must be a boolean"));
                return;
            }
        };
        let max_client_hop = if outcome == PlanTaskCompleteOutcome::Reopen {
            u64::from(MAX_NO_PROGRESS_HOPS) + 1
        } else {
            u64::from(MAX_NO_PROGRESS_HOPS)
        };
        let hop: u8 = match cmd.get("hop") {
            None => 1,
            Some(v) => match v.as_u64() {
                Some(n) if (1..=max_client_hop).contains(&n) => n as u8,
                _ => {
                    let _ = pending.reply_tx.send(CliControlResponse::err(format!(
                        "hop must be an integer between 1 and {MAX_NO_PROGRESS_HOPS}"
                    )));
                    return;
                }
            },
        };

        self.ensure_plan_tasks_loaded_for_project(&source_project);
        let idx = match resolve_plan_task_selector(
            self.tasks_for_project(&source_project),
            task_index,
            task_id,
            task_text,
        ) {
            Ok(i) => i,
            Err(err) => {
                let _ = pending.reply_tx.send(CliControlResponse::err(err));
                return;
            }
        };
        let will_notify_owner = outcome == PlanTaskCompleteOutcome::Reopen
            && redacted_message.is_some()
            && !self.is_collab_paused(&source_project)
            && self.terminals.events_dir().is_some()
            && self
                .tasks_for_project(&source_project)
                .get(idx)
                .and_then(|t| t.owner_terminal_id.as_deref())
                .is_some_and(|owner_tid| {
                    owner_tid != source_tid
                        && !self.worldlines.is_candidate_terminal(owner_tid)
                        && self.terminals.tabs.iter().any(|t| {
                            t.id == owner_tid
                                && t.project_key == source_project
                                && t.exited_code.is_none()
                                && !t.session_ending
                                && tab_can_receive_inbox(t)
                        })
                });
        let reopen_target_key = self
            .tasks_for_project(&source_project)
            .get(idx)
            .and_then(|t| t.owner_terminal_id.as_deref())
            .map(|owner_tid| format!("reopen:{owner_tid}"))
            .unwrap_or_else(|| "plan_complete".to_string());
        let (hop, pending_peer_ack) = if will_notify_owner {
            match self.enforce_peer_hop_limit(
                &source_tid,
                &reopen_target_key,
                hop,
                "reopen notification",
                "edit a file or wait for user input",
            ) {
                Ok(v) => v,
                Err(err) => {
                    let _ = pending.reply_tx.send(CliControlResponse::err(err));
                    return;
                }
            }
        } else {
            (hop.min(MAX_NO_PROGRESS_HOPS), None)
        };
        let old_worker_id = self
            .tasks_for_project(&source_project)
            .get(idx)
            .and_then(|t| t.worker_id.clone());
        let mut task_snapshot = match complete_plan_task(
            self.tasks_for_project_mut(&source_project),
            idx,
            &source_tid,
            outcome,
            redacted_reason.as_deref(),
        ) {
            Ok(t) => t.clone(),
            Err(err) => {
                let _ = pending.reply_tx.send(CliControlResponse::err(err));
                return;
            }
        };
        if outcome != PlanTaskCompleteOutcome::Reopen
            && let Some(wid) = old_worker_id
        {
            self.plan_board_ui.workers.remove(&wid);
        }

        let mut notified_owner = false;
        let mut armed_notify_on_done = false;
        let mut reacquired_claims: Vec<String> = Vec::new();
        let mut claim_conflicts: Vec<Value> = Vec::new();
        let mut owner_tab_alive: Option<bool> = None;
        let mut prev_dead_owner_tid: Option<String> = None;
        let mut skip_notify_reason: Option<&'static str> = None;
        let mut owner_hooks_seen: Option<bool> = None;
        let mut pending_reopen_notify: Option<(std::path::PathBuf, BgReopenNotifyOp)> = None;
        let mut unblocked_terminals: Vec<String> = Vec::new();
        match outcome {
            PlanTaskCompleteOutcome::Done => {
                self.set_external_no_progress_hops(&source_tid, 0);
                if let Some(ref owner_tid) = task_snapshot.owner_terminal_id {
                    if !task_snapshot.paths.is_empty() {
                        let _ = self.release_project_claims_for_terminal(
                            &source_project,
                            owner_tid,
                            Some(&task_snapshot.paths),
                        );
                    }
                    self.reset_terminal_round_evidence(owner_tid);
                }
                self.persist_plan_file_for_project(&source_project, &[]);
                if source_project == self.active_project_key() {
                    self.sync_plan_scheduler();
                }
                if let Some(ref completed_id) = task_snapshot.id {
                    struct TaskDoneWake {
                        tid: String,
                        wait_mode: PlanWaitMode,
                        buffered: Vec<(String, String)>,
                        remaining: Vec<String>,
                        touched: Vec<String>,
                        edited_peers: Vec<String>,
                    }

                    let done_line = format!("- [{completed_id}] done: {}", task_snapshot.text);
                    let mut wake_entries: Vec<TaskDoneWake> = Vec::new();
                    for bs_idx in 0..self.plan_board_ui.board_sessions.len() {
                        let (waiter_tid, status, proj) = {
                            let entry = &self.plan_board_ui.board_sessions[bs_idx];
                            (
                                entry.terminal_id.clone(),
                                entry.status,
                                entry.project_key.clone(),
                            )
                        };
                        if proj != source_project || status != BoardSessionStatus::StandBy {
                            continue;
                        }
                        let wait_mode = self
                            .plan_board_ui
                            .plan_wait_registrations
                            .get(&waiter_tid)
                            .map(|r| r.mode)
                            .unwrap_or_default();
                        let entry = &mut self.plan_board_ui.board_sessions[bs_idx];
                        let before = entry.waiting_on_tasks.len();
                        entry
                            .waiting_on_tasks
                            .retain(|id| !id.eq_ignore_ascii_case(completed_id));
                        if entry.waiting_on_tasks.len() == before {
                            continue;
                        }
                        let should_wake =
                            wait_mode == PlanWaitMode::Any || entry.waiting_on_tasks.is_empty();
                        if should_wake {
                            let remaining = std::mem::take(&mut entry.waiting_on_tasks);
                            let reg = self.take_plan_wait_registration(&waiter_tid);
                            if self.is_live_plan_wait_recipient(&waiter_tid, &source_project) {
                                self.plan_board_ui.board_sessions[bs_idx].status =
                                    BoardSessionStatus::Working;
                                if let Some(ref reg_ref) = reg {
                                    self.disarm_satisfied_batch_owners_for_waiter(
                                        &source_project,
                                        &waiter_tid,
                                        &reg_ref.initial_task_ids,
                                        &remaining,
                                        task_snapshot.owner_terminal_id.as_deref(),
                                    );
                                }
                                let (mut buffered, touched, edited_peers) = reg
                                    .map(|r| {
                                        let touched = r.buffered_touched_paths();
                                        let edited_peers = r.buffered_edited_peers();
                                        (r.buffered_outcomes, touched, edited_peers)
                                    })
                                    .unwrap_or_default();
                                if !buffered.is_empty() || wait_mode == PlanWaitMode::Any {
                                    let key = completed_id.to_ascii_lowercase();
                                    if let Some((_, existing)) =
                                        buffered.iter_mut().find(|(k, _)| *k == key)
                                    {
                                        *existing = done_line.clone();
                                    } else {
                                        buffered.push((key, done_line.clone()));
                                    }
                                }
                                wake_entries.push(TaskDoneWake {
                                    tid: waiter_tid,
                                    wait_mode,
                                    buffered,
                                    remaining,
                                    touched,
                                    edited_peers,
                                });
                            }
                        } else if let Some(reg) = self
                            .plan_board_ui
                            .plan_wait_registrations
                            .get_mut(&waiter_tid)
                        {
                            reg.record_outcome(completed_id, None, done_line.clone(), &[]);
                        }
                    }
                    if !wake_entries.is_empty() {
                        unblocked_terminals = wake_entries.iter().map(|w| w.tid.clone()).collect();
                        if let Some(events_dir) = self.terminals.events_dir().cloned() {
                            self.ensure_board_notes_loaded_for_project(&source_project);
                            let contracts_suffix = format_contract_notes_summary(
                                &self.plan_board_ui.board_notes,
                                &source_project,
                                MAX_CLAIM_CONTRACTS_BYTES,
                            )
                            .map(|summary| format!("\n\n{summary}"))
                            .unwrap_or_default();
                            let mut writes = Vec::with_capacity(wake_entries.len());
                            for wake in wake_entries {
                                let bounded_touched = bound_inbox_touched_paths(&wake.touched);
                                let headline = if wake.wait_mode == PlanWaitMode::Any
                                    && !wake.remaining.is_empty()
                                {
                                    format!(
                                        "Task [{completed_id}] completed (mode=any): {}",
                                        task_snapshot.text
                                    )
                                } else {
                                    format!(
                                        "Task [{completed_id}] completed: {}",
                                        task_snapshot.text
                                    )
                                };
                                let body = format_consolidated_wait_wake_body(
                                    &headline,
                                    &wake.buffered,
                                    &wake.remaining,
                                    &contracts_suffix,
                                    &bounded_touched,
                                );
                                let mut msg =
                                    SessionInboxMessage::new(SessionInboxKind::TaskUnblocked, body);
                                msg.hop = 0;
                                msg.topic = Some(completed_id.clone());
                                msg.from_terminal_id = Some(source_tid.clone());
                                msg.from_session_id = source_sid.clone();
                                msg.from_title = Some(source_title.clone());
                                msg.touched_paths = bounded_touched;
                                msg.progress_terminal_ids = wake.edited_peers;
                                writes.push((wake.tid, msg));
                            }
                            self.dispatch_inbox_writes(
                                "selt-task-unblocked",
                                Some(&source_project),
                                events_dir,
                                writes,
                            );
                        }
                    }
                }
                self.sync_attention_and_notifications();
            }
            PlanTaskCompleteOutcome::Reopen => {
                let prev_owner_tid = task_snapshot.owner_terminal_id.clone();
                let owner_info = prev_owner_tid.as_deref().and_then(|owner_tid| {
                    self.terminals
                        .tabs
                        .iter()
                        .find(|t| t.id == owner_tid && t.project_key == source_project)
                        .and_then(|tab| {
                            let alive = tab.exited_code.is_none()
                                && !tab.session_ending
                                && !self.worldlines.is_candidate_terminal(owner_tid);
                            if !alive {
                                return None;
                            }
                            let sid = match &tab.kind {
                                TerminalTabKind::Agent { session_id, .. }
                                | TerminalTabKind::ExternalCli { session_id, .. } => {
                                    session_id.clone()
                                }
                                TerminalTabKind::Shell { .. } => None,
                            };
                            let hooks_seen =
                                matches!(tab.kind, TerminalTabKind::ExternalCli { .. })
                                    .then_some(tab.hooks_seen);
                            Some((
                                owner_tid.to_string(),
                                tab.title.clone(),
                                sid,
                                tab_can_receive_inbox(tab),
                                hooks_seen,
                            ))
                        })
                });
                owner_tab_alive = Some(owner_info.is_some());

                if let Some((
                    owner_tid_owned,
                    owner_title,
                    owner_sid,
                    owner_can_receive_inbox,
                    hooks_seen,
                )) = owner_info
                {
                    self.reset_terminal_round_evidence(&owner_tid_owned);
                    let mut claim_conflict_notes: Vec<String> = Vec::new();
                    let mut seen_conflicts: HashSet<(String, String, String, Option<String>)> =
                        HashSet::new();
                    if !task_snapshot.paths.is_empty() {
                        let claim_reason = Some(format!("plan task #{} (reopened)", idx + 1));
                        for raw_path in &task_snapshot.paths {
                            let norm_raw =
                                normalize_claim_path(raw_path).unwrap_or_else(|_| raw_path.clone());
                            match self.acquire_project_claims_for_terminal(
                                &source_project,
                                &owner_tid_owned,
                                &owner_title,
                                std::slice::from_ref(raw_path),
                                claim_reason.clone(),
                            ) {
                                Ok(_) => {
                                    if !reacquired_claims.contains(&norm_raw) {
                                        reacquired_claims.push(norm_raw);
                                    }
                                }
                                Err(AcquireClaimError::Conflict(c)) => {
                                    let dedupe_key = (
                                        norm_raw.clone(),
                                        c.path.clone(),
                                        c.held_by_terminal_id.clone(),
                                        c.held_by_run_id.clone(),
                                    );
                                    if !seen_conflicts.insert(dedupe_key) {
                                        continue;
                                    }
                                    let holder = match c.held_by_run_id.as_deref() {
                                        Some(run_id) => format!(
                                            "{} / {} (subagent {run_id})",
                                            c.held_by_title, c.held_by_terminal_id
                                        ),
                                        None => format!(
                                            "{} / {}",
                                            c.held_by_title, c.held_by_terminal_id
                                        ),
                                    };
                                    let path_label = if c.path == norm_raw {
                                        c.path.clone()
                                    } else {
                                        format!("{norm_raw} (overlaps {})", c.path)
                                    };
                                    claim_conflict_notes
                                        .push(format!("{path_label} (held by {holder})"));
                                    claim_conflicts.push(json!({
                                        "requestedPath": norm_raw,
                                        "path": c.path,
                                        "heldByTerminalId": c.held_by_terminal_id,
                                        "heldByRunId": c.held_by_run_id,
                                        "heldByTitle": c.held_by_title,
                                        "autoAcquired": c.auto_acquired,
                                    }));
                                }
                                Err(AcquireClaimError::Invalid(err)) => {
                                    claim_conflict_notes.push(format!("{raw_path} ({err})"));
                                    claim_conflicts.push(json!({
                                        "requestedPath": raw_path,
                                        "path": raw_path,
                                        "error": err,
                                    }));
                                }
                            }
                        }
                    }

                    if owner_tid_owned == source_tid {
                        self.mark_board_session_working_on_task(
                            &source_project,
                            &owner_tid_owned,
                            owner_sid.as_deref(),
                            &owner_title,
                            &task_snapshot,
                        );
                    } else if let Some(ref feedback) = redacted_message {
                        if self.is_collab_paused(&source_project) {
                            skip_notify_reason =
                                Some("collaboration is paused; owner was not notified");
                        } else if !owner_can_receive_inbox {
                            skip_notify_reason = Some(
                                "owner tab does not support inbox delivery; coordinate via Plan Board notes",
                            );
                        } else if let Some(events_dir) = self.terminals.events_dir().cloned() {
                            owner_hooks_seen = hooks_seen;
                            let source_can_receive_done = self
                                .terminals
                                .tabs
                                .iter()
                                .find(|t| t.id == source_tid)
                                .is_some_and(tab_can_receive_inbox);
                            let (disarm_parent_tid, rollback_waiter_tid) = if notify_on_done
                                && source_can_receive_done
                                && let Some(owner_tab) = self
                                    .terminals
                                    .tabs
                                    .iter_mut()
                                    .find(|t| t.id == owner_tid_owned)
                            {
                                let already_waiter = owner_tab
                                    .settle_waiters
                                    .iter()
                                    .any(|w| w.terminal_id == source_tid);
                                let was_primary_armed =
                                    owner_tab.handoff_parent.as_ref().is_some_and(|hp| {
                                        hp.terminal_id == source_tid && hp.notify_on_settle
                                    });
                                let (armed, rearmed_primary) = owner_tab
                                    .rearm_or_add_settle_waiter(TerminalHandoffParent {
                                        terminal_id: source_tid.clone(),
                                        session_id: source_sid.clone(),
                                        notify_on_settle: true,
                                    });
                                let disarm_parent = (rearmed_primary && !was_primary_armed)
                                    .then(|| source_tid.clone());
                                let rollback_waiter =
                                    (armed && !rearmed_primary && !already_waiter)
                                        .then(|| source_tid.clone());
                                if armed {
                                    armed_notify_on_done = true;
                                }
                                (disarm_parent, rollback_waiter)
                            } else {
                                (None, None)
                            };

                            let task_tag = task_snapshot
                                .id
                                .as_deref()
                                .map(|id| format!(" [{id}]"))
                                .unwrap_or_default();
                            let clean_task_text = truncate_text_to_budget(
                                &sanitize_inbox_untrusted_text(&task_snapshot.text),
                                240,
                                512,
                            );
                            let prefix = format!(
                                "Plan task #{}{task_tag} reopened from review: {clean_task_text}\n",
                                idx + 1,
                            );
                            let mut suffix =
                                format_bounded_invariants_suffix(&task_snapshot.invariants);
                            if !reacquired_claims.is_empty() {
                                suffix.push_str(&format!(
                                    "\nRe-acquired file claims: {}",
                                    reacquired_claims.join(", ")
                                ));
                            }
                            if !claim_conflict_notes.is_empty() {
                                suffix.push_str(&format!(
                                    "\nWarning — could not re-acquire file claims: {}",
                                    claim_conflict_notes.join("; ")
                                ));
                            }
                            suffix.push_str(
                                "\nApply the requested fixes in your owned files, re-verify with tests, and call plan_submit_review when ready.",
                            );
                            let body = bound_middle_preserving_affixes(
                                &prefix,
                                &sanitize_inbox_untrusted_text(feedback),
                                &suffix,
                                MAX_SESSION_INBOX_BODY_CHARS,
                                MAX_INBOX_BODY_BYTES,
                            );
                            let mut msg =
                                SessionInboxMessage::new(SessionInboxKind::SessionMessage, body);
                            msg.from_terminal_id = Some(source_tid.clone());
                            msg.from_session_id = source_sid;
                            msg.from_title = Some(source_title.clone());
                            msg.hop = hop;
                            let peer_exchange = PeerExchangeEvent::new(
                                source_project.clone(),
                                Some(source_tid.clone()),
                                source_title,
                                owner_tid_owned.clone(),
                                owner_title.clone(),
                                &format!("reopened task #{}: {feedback}", idx + 1),
                            );
                            let reopen_working = Some(ReopenBoardWorkingUpdate {
                                project_key: source_project.clone(),
                                terminal_id: owner_tid_owned.clone(),
                                session_id: owner_sid,
                                title: owner_title,
                                task: task_snapshot.clone(),
                            });
                            let external_hop_record = Some(self.snapshot_bg_external_hop_record(
                                &source_tid,
                                &reopen_target_key,
                                hop,
                            ));
                            let ack_peer_edit_pairs = pending_peer_ack
                                .into_iter()
                                .map(|(editor, observer, seq)| (editor, observer, Some(seq)))
                                .collect();
                            pending_reopen_notify = Some((
                                events_dir,
                                BgReopenNotifyOp {
                                    target_tid: owner_tid_owned,
                                    msg,
                                    rollback_waiter_tid,
                                    disarm_parent_tid,
                                    peer_exchange,
                                    reopen_working,
                                    external_hop_record,
                                    ack_peer_edit_pairs,
                                },
                            ));
                            notified_owner = true;
                        }
                    }
                } else {
                    // No live owner tab remains: reset task to Pending so it can be immediately
                    // re-dispatched or claimed instead of staying wedged in Active.
                    prev_dead_owner_tid = prev_owner_tid;
                    if let Some(task) = self.tasks_for_project_mut(&source_project).get_mut(idx) {
                        task.state = PlanTaskState::Pending;
                        task.owner_terminal_id = None;
                        task.owner_session_id = None;
                        task.worker_id = None;
                        task.claimed = None;
                        task_snapshot = task.clone();
                    }
                    if source_project == self.active_project_key() {
                        self.sync_plan_scheduler();
                    }
                }
                // If any StandBy(until=review) waiter already buffered this task in its batch,
                // put the reopened task back into `waiting_on_tasks` and drop the stale summary.
                if let Some(ref reopened_id) = task_snapshot.id {
                    let mut prune_pending: Vec<(String, u64)> = Vec::new();
                    for entry in &mut self.plan_board_ui.board_sessions {
                        if entry.project_key != source_project
                            || entry.status != BoardSessionStatus::StandBy
                        {
                            continue;
                        }
                        if let Some(reg) = self
                            .plan_board_ui
                            .plan_wait_registrations
                            .get_mut(&entry.terminal_id)
                            && reg.target == PlanWaitTarget::Review
                            && reg
                                .initial_task_ids
                                .iter()
                                .any(|id| id.eq_ignore_ascii_case(reopened_id))
                        {
                            reg.remove_outcome(reopened_id);
                            if !entry
                                .waiting_on_tasks
                                .iter()
                                .any(|id| id.eq_ignore_ascii_case(reopened_id))
                            {
                                entry.waiting_on_tasks.push(reopened_id.clone());
                            }
                            prune_pending.push((entry.terminal_id.clone(), reg.wait_gen));
                        }
                    }
                    if !prune_pending.is_empty() {
                        let pending_evidence =
                            self.plan_board_ui.plan_wait_pending_evidence.clone();
                        let reopened_owned = reopened_id.clone();
                        let prune = move || {
                            if let Ok(mut map) = pending_evidence.lock() {
                                for key in prune_pending {
                                    if let Some(entries) = map.get_mut(&key) {
                                        entries.retain(|e| {
                                            !e.task_id.eq_ignore_ascii_case(&reopened_owned)
                                        });
                                    }
                                }
                            }
                        };
                        if self.bg_wake.is_some() {
                            let _ = self.enqueue_ordered_after_claims(prune);
                        } else {
                            prune();
                        }
                    }
                }
                self.sync_attention_and_notifications();
            }
            PlanTaskCompleteOutcome::Blocked => {
                // Early wake any StandBy waiters blocked on this task so they never stall.
                if let Some(ref blocked_id) = task_snapshot.id {
                    struct TaskBlockedWake {
                        tid: String,
                        buffered: Vec<(String, String)>,
                        remaining: Vec<String>,
                        touched: Vec<String>,
                        edited_peers: Vec<String>,
                    }

                    let reason_text = task_snapshot
                        .blocked_reason
                        .as_deref()
                        .unwrap_or("unspecified blocker");
                    let mut early_wakes: Vec<TaskBlockedWake> = Vec::new();
                    for bs_idx in 0..self.plan_board_ui.board_sessions.len() {
                        let (waiter_tid, status, proj) = {
                            let entry = &self.plan_board_ui.board_sessions[bs_idx];
                            (
                                entry.terminal_id.clone(),
                                entry.status,
                                entry.project_key.clone(),
                            )
                        };
                        if proj != source_project
                            || status != BoardSessionStatus::StandBy
                            || waiter_tid == source_tid
                        {
                            continue;
                        }
                        if !self.plan_board_ui.board_sessions[bs_idx]
                            .waiting_on_tasks
                            .iter()
                            .any(|id| id.eq_ignore_ascii_case(blocked_id))
                        {
                            continue;
                        }
                        let remaining: Vec<String> = self.plan_board_ui.board_sessions[bs_idx]
                            .waiting_on_tasks
                            .iter()
                            .filter(|id| !id.eq_ignore_ascii_case(blocked_id))
                            .cloned()
                            .collect();
                        self.plan_board_ui.board_sessions[bs_idx]
                            .waiting_on_tasks
                            .clear();
                        let reg = self.take_plan_wait_registration(&waiter_tid);
                        if self.is_live_plan_wait_recipient(&waiter_tid, &source_project) {
                            self.plan_board_ui.board_sessions[bs_idx].status =
                                BoardSessionStatus::Working;
                            let (buffered, touched, edited_peers) = reg
                                .map(|r| {
                                    let touched = r.buffered_touched_paths();
                                    let edited_peers = r.buffered_edited_peers();
                                    (r.buffered_outcomes, touched, edited_peers)
                                })
                                .unwrap_or_default();
                            early_wakes.push(TaskBlockedWake {
                                tid: waiter_tid,
                                buffered,
                                remaining,
                                touched,
                                edited_peers,
                            });
                        }
                    }
                    if !early_wakes.is_empty() {
                        unblocked_terminals = early_wakes.iter().map(|w| w.tid.clone()).collect();
                        if let Some(events_dir) = self.terminals.events_dir().cloned() {
                            self.ensure_board_notes_loaded_for_project(&source_project);
                            let contracts_suffix = format_contract_notes_summary(
                                &self.plan_board_ui.board_notes,
                                &source_project,
                                MAX_CLAIM_CONTRACTS_BYTES,
                            )
                            .map(|s| format!("\n\n{s}"))
                            .unwrap_or_default();
                            let headline = format!(
                                "Early wake — waited task [{blocked_id}] ({}) became blocked: {reason_text}",
                                task_snapshot.text
                            );
                            let mut writes = Vec::with_capacity(early_wakes.len());
                            for wake in early_wakes {
                                let bounded_touched = bound_inbox_touched_paths(&wake.touched);
                                let body = format_consolidated_wait_wake_body(
                                    &headline,
                                    &wake.buffered,
                                    &wake.remaining,
                                    &contracts_suffix,
                                    &bounded_touched,
                                );
                                let mut msg =
                                    SessionInboxMessage::new(SessionInboxKind::TaskUnblocked, body);
                                msg.hop = 0;
                                msg.topic = Some(blocked_id.clone());
                                msg.from_terminal_id = Some(source_tid.clone());
                                msg.from_session_id = source_sid.clone();
                                msg.from_title = Some(source_title.clone());
                                msg.touched_paths = bounded_touched;
                                msg.progress_terminal_ids = wake.edited_peers;
                                writes.push((wake.tid, msg));
                            }
                            self.dispatch_inbox_writes(
                                "selt-task-blocked-wake",
                                Some(&source_project),
                                events_dir,
                                writes,
                            );
                        }
                    }
                }
                self.sync_attention_and_notifications();
            }
        }

        let outcome_str = match outcome {
            PlanTaskCompleteOutcome::Done => "done",
            PlanTaskCompleteOutcome::Reopen => "reopen",
            PlanTaskCompleteOutcome::Blocked => "blocked",
        };
        let mut resp_msg = format!("Updated plan task #{} ({outcome_str})", idx + 1);
        let mut data = json!({
            "taskIndex": idx,
            "outcome": outcome_str,
            "task": task_snapshot,
            "notifiedOwner": notified_owner,
            "unblockedTerminals": unblocked_terminals,
        });
        if outcome == PlanTaskCompleteOutcome::Reopen {
            if let Some(obj) = data.as_object_mut() {
                obj.insert("reacquiredClaims".into(), json!(reacquired_claims));
                obj.insert("claimConflicts".into(), json!(claim_conflicts));
                obj.insert("armedNotifyOnDone".into(), json!(armed_notify_on_done));
                if notified_owner {
                    obj.insert("hop".into(), json!(hop));
                }
                if let Some(alive) = owner_tab_alive {
                    obj.insert("ownerTabAlive".into(), json!(alive));
                }
                if let Some(seen) = owner_hooks_seen {
                    obj.insert("hooksSeen".into(), json!(seen));
                }
            }
            if owner_tab_alive == Some(false) {
                if let Some(ref dead_tid) = prev_dead_owner_tid {
                    resp_msg.push_str(&format!(
                        " — owner tab {dead_tid} is no longer open; task reset to pending for re-dispatch or claim"
                    ));
                } else {
                    resp_msg.push_str(
                        " — task has no live owner tab; reset to pending for re-dispatch or claim",
                    );
                }
            } else {
                if !claim_conflicts.is_empty() {
                    resp_msg.push_str(&format!(
                        " — warning: {} file claim conflict(s) prevented full re-acquisition",
                        claim_conflicts.len()
                    ));
                }
                if let Some(reason) = skip_notify_reason {
                    resp_msg.push_str(&format!(" — {reason}"));
                } else if owner_hooks_seen == Some(false) {
                    resp_msg.push_str(
                        " — note: external CLI has not reported any hooks yet (ensure hooks are trusted/active or have it run 'selt inbox')",
                    );
                }
            }
        }
        let ok_resp = CliControlResponse::ok_msg(resp_msg, Some(data));
        if let Some((events_dir, notify)) = pending_reopen_notify {
            self.persist_claims_and_notify_reopen(
                &source_project,
                !reacquired_claims.is_empty(),
                events_dir,
                notify,
                pending.reply_tx,
                ok_resp,
            );
        } else if !reacquired_claims.is_empty() {
            self.persist_project_claims_with_reply(&source_project, pending.reply_tx, ok_resp);
        } else {
            let _ = pending.reply_tx.send(ok_resp);
        }
    }

    pub(crate) fn handle_cli_inbox_read(&mut self, pending: PendingCliCommand) {
        let cmd = &pending.command;
        let (source_tid, _source_sid, _source_project, _source_title) =
            match self.resolve_plan_task_caller(cmd, "inbox_read") {
                Ok(v) => v,
                Err(err) => {
                    let _ = pending.reply_tx.send(CliControlResponse::err(err));
                    return;
                }
            };
        let drain = match cmd.get("drain") {
            None | Some(Value::Null) => true,
            Some(Value::Bool(b)) => *b,
            Some(_) => {
                let _ = pending
                    .reply_tx
                    .send(CliControlResponse::err("drain must be a boolean"));
                return;
            }
        };
        if self
            .plan_board_ui
            .external_drain_in_flight
            .contains(&source_tid)
        {
            self.plan_board_ui.deferred_inbox_reads.push(pending);
            return;
        }
        let events_dir = self.terminals.events_dir().cloned();
        if let Some(wake) = self.bg_wake.clone() {
            let mem_msgs: Vec<SessionInboxMessage> = self
                .plan_board_ui
                .external_pending_delivery
                .get(&source_tid)
                .cloned()
                .unwrap_or_default();
            let tx = self.plan_board_ui.bg_inbox_read_tx.clone();
            let reply_tx = pending.reply_tx;
            let tid_bg = source_tid.clone();
            let spawn_res = std::thread::Builder::new()
                .name("selt-inbox-read".into())
                .spawn(move || {
                    let mut msgs = mem_msgs;
                    let mut disk_drained = 0usize;
                    let mut remaining_on_disk = 0usize;
                    if let Some(dir) = events_dir {
                        if drain {
                            let disk_msgs = drain_session_inbox(
                                &dir,
                                &tid_bg,
                                &format!("cli-{}", std::process::id()),
                            );
                            disk_drained = disk_msgs.len();
                            msgs.extend(disk_msgs);
                            remaining_on_disk = count_unread_session_inbox(&dir, &tid_bg);
                        } else {
                            let disk_msgs = peek_session_inbox(&dir, &tid_bg);
                            remaining_on_disk = disk_msgs.len();
                            msgs.extend(disk_msgs);
                        }
                    }
                    let _ = tx.send(BgInboxReadResult {
                        terminal_id: tid_bg,
                        drained: drain,
                        messages: msgs,
                        disk_drained,
                        remaining_on_disk,
                        reply_tx,
                    });
                    wake();
                });
            if spawn_res.is_ok() && drain {
                self.plan_board_ui
                    .external_pending_delivery
                    .remove(&source_tid);
                self.plan_board_ui
                    .external_drain_in_flight
                    .insert(source_tid);
            }
        } else {
            let mem_msgs: Vec<SessionInboxMessage> = if drain {
                self.plan_board_ui
                    .external_pending_delivery
                    .remove(&source_tid)
                    .unwrap_or_default()
            } else {
                self.plan_board_ui
                    .external_pending_delivery
                    .get(&source_tid)
                    .cloned()
                    .unwrap_or_default()
            };
            let mut msgs = mem_msgs;
            let mut disk_drained = 0usize;
            let mut remaining_on_disk = 0usize;
            if let Some(dir) = events_dir {
                if drain {
                    let disk_msgs = drain_session_inbox(
                        &dir,
                        &source_tid,
                        &format!("cli-{}", std::process::id()),
                    );
                    disk_drained = disk_msgs.len();
                    msgs.extend(disk_msgs);
                    remaining_on_disk = count_unread_session_inbox(&dir, &source_tid);
                } else {
                    let disk_msgs = peek_session_inbox(&dir, &source_tid);
                    remaining_on_disk = disk_msgs.len();
                    msgs.extend(disk_msgs);
                }
            }
            self.finish_inbox_read_result(BgInboxReadResult {
                terminal_id: source_tid,
                drained: drain,
                messages: msgs,
                disk_drained,
                remaining_on_disk,
                reply_tx: pending.reply_tx,
            });
        }
    }

    pub(crate) fn poll_inbox_read_results(&mut self) -> bool {
        let mut changed = false;
        while let Ok(res) = self.plan_board_ui.bg_inbox_read_rx.try_recv() {
            if res.drained {
                self.plan_board_ui
                    .external_drain_in_flight
                    .remove(&res.terminal_id);
            }
            self.finish_inbox_read_result(res);
            changed = true;
        }
        if !self.plan_board_ui.deferred_inbox_reads.is_empty() {
            let queued = std::mem::take(&mut self.plan_board_ui.deferred_inbox_reads);
            for pending in queued {
                let tid = first_non_empty_trimmed(
                    &pending.command,
                    &["sourceTerminalId", "source_terminal_id", "terminalId"],
                );
                if tid.is_some_and(|t| self.plan_board_ui.external_drain_in_flight.contains(t)) {
                    self.plan_board_ui.deferred_inbox_reads.push(pending);
                } else {
                    self.handle_cli_inbox_read(pending);
                    changed = true;
                }
            }
        }
        changed
    }

    fn finish_inbox_read_result(&mut self, res: BgInboxReadResult) {
        if res.drained {
            let is_live_external = self.terminals.tabs.iter().any(|t| {
                t.id == res.terminal_id
                    && t.exited_code.is_none()
                    && matches!(t.kind, TerminalTabKind::ExternalCli { .. })
            });
            if is_live_external {
                let cur = self
                    .plan_board_ui
                    .external_inbox_on_disk
                    .get(&res.terminal_id)
                    .copied()
                    .unwrap_or(0);
                let next = cur
                    .saturating_sub(res.disk_drained)
                    .max(res.remaining_on_disk);
                if next == 0 {
                    self.plan_board_ui
                        .external_inbox_on_disk
                        .remove(&res.terminal_id);
                } else {
                    self.plan_board_ui
                        .external_inbox_on_disk
                        .insert(res.terminal_id.clone(), next);
                }
                if !res.messages.is_empty() {
                    self.apply_external_inbox_hops(&res.terminal_id, &res.messages, true);
                }
            } else {
                self.plan_board_ui
                    .external_inbox_on_disk
                    .remove(&res.terminal_id);
            }
            let _ = self.flush_external_deferred_settles();
        }
        let formatted = if res.messages.is_empty() {
            String::new()
        } else {
            format_inbox_messages_for_prompt_with_style(
                &res.messages,
                InboxPromptFooterStyle::ExternalCli,
            )
        };
        let count = res.messages.len();
        let msg = if count == 0 {
            "Inbox is empty.".to_string()
        } else if res.drained {
            format!("Drained {count} inbox message(s).")
        } else {
            format!("{count} unread inbox message(s).")
        };
        let _ = res.reply_tx.send(CliControlResponse::ok_msg(
            msg,
            Some(json!({
                "terminalId": res.terminal_id,
                "drained": res.drained,
                "count": count,
                "messages": res.messages,
                "formatted": formatted,
            })),
        ));
    }

    pub(crate) fn notify_handoff_parent_if_armed(
        &mut self,
        child_tid: &str,
        outcome: &str,
    ) -> bool {
        if let Some(entry) = self
            .plan_board_ui
            .board_sessions
            .iter_mut()
            .find(|s| s.terminal_id == child_tid)
        {
            if outcome == "success" && entry.status == BoardSessionStatus::StandBy {
                return false;
            }
            entry.status = if outcome == "success" {
                BoardSessionStatus::Done
            } else {
                BoardSessionStatus::Failed
            };
            entry.waiting_on_tasks.clear();
        }
        self.clear_plan_wait_registration(child_tid);

        let Some(child_idx) = self.terminals.tabs.iter().position(|t| t.id == child_tid) else {
            return false;
        };
        if outcome != "closed" && self.terminals.tabs[child_idx].exited_code.is_none() {
            let is_external_child = matches!(
                self.terminals.tabs[child_idx].kind,
                TerminalTabKind::ExternalCli { .. }
            );
            let has_pending = if is_external_child {
                self.external_tab_has_deliverable_inbox(child_tid)
            } else {
                self.has_pending_inbox_write(child_tid)
                    || self
                        .terminals
                        .events_dir()
                        .is_some_and(|events_dir| has_pending_session_inbox(events_dir, child_tid))
            };
            if has_pending {
                if is_external_child {
                    let child = &self.terminals.tabs[child_idx];
                    let has_armed = child
                        .handoff_parent
                        .as_ref()
                        .is_some_and(|hp| hp.notify_on_settle)
                        || child.settle_waiters.iter().any(|w| w.notify_on_settle);
                    if has_armed {
                        self.plan_board_ui
                            .external_deferred_settle_outcome
                            .insert(child_tid.to_string(), outcome.to_string());
                    }
                }
                return false;
            }
        }
        self.plan_board_ui
            .external_deferred_settle_outcome
            .remove(child_tid);
        let mut raw_recipients: Vec<(String, bool)> = Vec::new();
        let mut primary_tid: Option<String> = None;
        {
            let child = &mut self.terminals.tabs[child_idx];
            if let Some(ref mut hp) = child.handoff_parent
                && hp.notify_on_settle
            {
                hp.notify_on_settle = false;
                primary_tid = Some(hp.terminal_id.clone());
                raw_recipients.push((hp.terminal_id.clone(), true));
            }
            for waiter in child.settle_waiters.drain(..) {
                if !waiter.notify_on_settle {
                    continue;
                }
                if primary_tid.as_deref() == Some(waiter.terminal_id.as_str())
                    || raw_recipients
                        .iter()
                        .any(|(tid, _)| tid == &waiter.terminal_id)
                {
                    continue;
                }
                raw_recipients.push((waiter.terminal_id, false));
            }
        }
        if raw_recipients.is_empty() {
            return false;
        }

        let (
            child_proj_key,
            child_title,
            child_sid,
            child_session_file,
            child_transcript_path,
            child_vt_snapshot,
            child_external_cli,
        ) = {
            let child = &self.terminals.tabs[child_idx];
            match &child.kind {
                TerminalTabKind::Agent {
                    session_id,
                    session_file,
                } => (
                    child.project_key.clone(),
                    child.title.clone(),
                    session_id.clone(),
                    session_file.clone(),
                    None,
                    None,
                    None,
                ),
                TerminalTabKind::ExternalCli { id, session_id, .. } => (
                    child.project_key.clone(),
                    child.title.clone(),
                    session_id.clone(),
                    None,
                    child.transcript_path.clone(),
                    Some(
                        child
                            .emulator
                            .recent_text(120, HANDOFF_SUMMARY_MAX_CHARS.saturating_mul(2)),
                    ),
                    Some(ExternalCli::from_id(id)),
                ),
                TerminalTabKind::Shell { .. } => (
                    child.project_key.clone(),
                    child.title.clone(),
                    None,
                    None,
                    None,
                    None,
                    None,
                ),
            }
        };
        let evidence_src = self.snapshot_work_evidence_source(child_tid, &child_proj_key);
        #[cfg(test)]
        let test_data_dir = self.workspace.data_dir().to_path_buf();
        let redactor = self.secret_vault.redactor();

        struct HandoffNotifyRecipient {
            terminal_id: String,
            remaining_siblings: Option<usize>,
            early_wait_reg: Option<PlanWaitRegistration>,
        }

        let mut live_recipients: Vec<HandoffNotifyRecipient> = Vec::new();
        for (rtid, is_primary) in raw_recipients {
            if !self
                .terminals
                .tabs
                .iter()
                .any(|t| t.id == rtid && tab_can_receive_inbox(t))
            {
                continue;
            }
            // If this recipient is intentionally sleeping in StandBy on a plan_wait batch:
            // - Suppress redundant intermediate HandoffCompleted wakes when `outcome == "success"`,
            //   the child participated in the batch, and the child owns NO still-unsatisfied waited task.
            // - Otherwise (worker failed/crashed, OR settled without submitting its waited task),
            //   wake the recipient immediately, clear StandBy, and preserve any buffered batch results.
            let standby_wait_state = self
                .plan_board_ui
                .board_sessions
                .iter()
                .position(|s| {
                    s.terminal_id == rtid
                        && s.project_key == child_proj_key
                        && s.status == BoardSessionStatus::StandBy
                        && !s.waiting_on_tasks.is_empty()
                })
                .and_then(|bs_idx| {
                    self.plan_board_ui
                        .plan_wait_registrations
                        .get(&rtid)
                        .map(|reg| (bs_idx, reg.clone()))
                });
            let mut early_wait_reg = None;
            if let Some((bs_idx, reg)) = standby_wait_state {
                let tasks = self.tasks_for_project(&child_proj_key);
                let has_active_reviewer_for_task = |task_idx: usize, t: &PlanTask| {
                    if t.state != PlanTaskState::Review {
                        return false;
                    }
                    let has_live_reviewer = t.reviewer_terminal_id.as_deref().is_some_and(|rtid| {
                        self.terminals.tabs.iter().any(|tab| {
                            tab.id == rtid
                                && tab.project_key == child_proj_key
                                && tab.exited_code.is_none()
                                && !tab.session_ending
                        })
                    });
                    if has_live_reviewer {
                        return true;
                    }
                    let spawn_key = reviewer_spawn_key(task_idx, t.id.as_deref());
                    self.plan_board_ui
                        .pending_reviewer_spawns
                        .contains(&(child_proj_key.clone(), spawn_key))
                };
                let child_owns_unsatisfied = self.plan_board_ui.board_sessions[bs_idx]
                    .waiting_on_tasks
                    .iter()
                    .any(|wid| {
                        tasks.iter().enumerate().any(|(tidx, t)| {
                            t.id.as_deref()
                                .is_some_and(|id| id.eq_ignore_ascii_case(wid))
                                && t.owner_terminal_id.as_deref() == Some(child_tid)
                                && !reg.target.is_satisfied(t.state)
                                && !(outcome == "success" && has_active_reviewer_for_task(tidx, t))
                        })
                    });
                let child_in_batch = reg.initial_task_ids.iter().any(|iid| {
                    tasks.iter().any(|t| {
                        t.id.as_deref()
                            .is_some_and(|id| id.eq_ignore_ascii_case(iid))
                            && t.owner_terminal_id.as_deref() == Some(child_tid)
                    })
                });
                if outcome == "success" && child_in_batch && !child_owns_unsatisfied {
                    continue;
                }
                if outcome != "success" || child_owns_unsatisfied {
                    self.plan_board_ui.board_sessions[bs_idx].status = BoardSessionStatus::Working;
                    self.plan_board_ui.board_sessions[bs_idx]
                        .waiting_on_tasks
                        .clear();
                    early_wait_reg = self.take_plan_wait_registration(&rtid);
                }
            }
            let remaining_siblings =
                is_primary.then(|| self.terminals.remaining_handoff_siblings(&rtid, child_tid));
            live_recipients.push(HandoffNotifyRecipient {
                terminal_id: rtid,
                remaining_siblings,
                early_wait_reg,
            });
        }
        if live_recipients.is_empty() {
            return false;
        }

        let Some(events_dir) = self.terminals.events_dir().cloned() else {
            return false;
        };

        let child_usage_totals = self
            .terminals
            .activity
            .activity_for(child_tid)
            .and_then(|a| a.usage_totals);
        let primary_tid_for_usage = primary_tid.clone();
        let child_tid_owned = child_tid.to_string();
        let child_title_for_msg = child_title.clone();
        let outcome_owned = outcome.to_string();
        let pending_evidence = self.plan_board_ui.plan_wait_pending_evidence.clone();
        let finalize_for_recipient =
            move |base_body: &str,
                  base_touched: &[String],
                  child_tid: &str,
                  recipient_tid: &str,
                  early_wait_reg: Option<PlanWaitRegistration>| {
                let mut progress_peers: Vec<String> = Vec::new();
                if !base_touched.is_empty() && !child_tid.trim().is_empty() {
                    progress_peers.push(child_tid.trim().to_string());
                }
                let Some(mut reg) = early_wait_reg else {
                    return (base_body.to_string(), base_touched.to_vec(), progress_peers);
                };
                if let Ok(mut map) = pending_evidence.lock()
                    && let Some(entries) = map.remove(&(recipient_tid.to_string(), reg.wait_gen))
                {
                    for entry in entries {
                        reg.record_outcome(
                            &entry.task_id,
                            entry.source_tid.as_deref(),
                            entry.line,
                            &entry.touched_files,
                        );
                    }
                }
                for peer in reg.buffered_edited_peers() {
                    if progress_peers.len() >= 32 {
                        break;
                    }
                    if !progress_peers.iter().any(|p| p == &peer) {
                        progress_peers.push(peer);
                    }
                }
                let reg_touched = reg.buffered_touched_paths();
                if reg.buffered_outcomes.is_empty() && reg_touched.is_empty() {
                    return (base_body.to_string(), base_touched.to_vec(), progress_peers);
                }
                let mut merged_touched = base_touched.to_vec();
                for path in &reg_touched {
                    if !merged_touched.contains(path) {
                        merged_touched.push(path.clone());
                    }
                }
                let bounded_touched = bound_inbox_touched_paths(&merged_touched);
                let mut batch_suffix = String::new();
                if !reg.buffered_outcomes.is_empty() {
                    batch_suffix.push_str("\n\nPreviously completed in batch:");
                    for (_, line) in &reg.buffered_outcomes {
                        batch_suffix.push('\n');
                        batch_suffix.push_str(line);
                    }
                }
                let touched_json_bytes: usize = bounded_touched
                    .iter()
                    .map(|p| p.len().saturating_add(4))
                    .sum();
                let max_body_bytes = MAX_INBOX_BODY_BYTES.min(
                    26_usize
                        .saturating_mul(1024)
                        .saturating_sub(touched_json_bytes),
                );
                let bounded_suffix = truncate_text_to_budget(
                    &batch_suffix,
                    MAX_SESSION_INBOX_BODY_CHARS / 2,
                    max_body_bytes / 2,
                );
                let final_body = bound_middle_preserving_affixes(
                    "",
                    base_body,
                    &bounded_suffix,
                    MAX_SESSION_INBOX_BODY_CHARS,
                    max_body_bytes.max(bounded_suffix.len()),
                );
                (final_body, bounded_touched, progress_peers)
            };
        let build_payload = move || {
            let body = if let Some(cli_kind) = child_external_cli {
                #[cfg_attr(not(test), allow(unused_mut))]
                let mut allowed_roots = cli_kind
                    .map(allowed_transcript_roots_for_cli)
                    .unwrap_or_default();
                #[cfg(test)]
                allowed_roots.push(test_data_dir.clone());
                child_transcript_path
                    .as_deref()
                    .and_then(|p| {
                        read_last_assistant_message_from_external_transcript(
                            p,
                            &allowed_roots,
                            HANDOFF_SUMMARY_MAX_CHARS,
                            |s| redactor.redact_str(s),
                        )
                    })
                    .or_else(|| {
                        child_vt_snapshot.as_deref().and_then(|vt| {
                            let redacted_vt = redactor.redact_str(vt);
                            summarize_vt_fallback(&redacted_vt, HANDOFF_SUMMARY_MAX_CHARS)
                                .map(|s| format!("[Terminal output fallback]\n{s}"))
                        })
                    })
                    .unwrap_or_else(|| {
                        "(external CLI session finished; inspect its tab for output)".to_string()
                    })
            } else if let Some(file) = child_session_file {
                read_last_assistant_message_from_bundle(&file, HANDOFF_SUMMARY_MAX_CHARS)
                    .map(|s| redactor.redact_str(&s))
                    .unwrap_or_else(|| "(completed with no recorded assistant summary)".to_string())
            } else {
                "(completed with no recorded assistant summary)".to_string()
            };
            let evidence = collect_verified_work_evidence(&evidence_src);
            let mut evidence_suffix = String::new();
            if !evidence.touched_files.is_empty() {
                evidence_suffix.push_str("\n\n");
                evidence_suffix.push_str(&format_touched_paths_summary(
                    "Touched files (verified)",
                    &evidence.touched_files,
                ));
            }
            if evidence.checks_passed > 0 || evidence.checks_failed > 0 {
                evidence_suffix.push_str(&format!(
                    "\nShell checks observed in child: {} passed, {} failed",
                    evidence.checks_passed, evidence.checks_failed
                ));
            } else if !evidence.touched_files.is_empty() {
                evidence_suffix
                    .push_str("\nShell checks observed in child: none (unverified child edits)");
            }
            let touched_json_bytes: usize = evidence
                .touched_files
                .iter()
                .map(|p| p.len().saturating_add(4))
                .sum();
            let max_body_bytes = MAX_INBOX_BODY_BYTES
                .min(
                    26_usize
                        .saturating_mul(1024)
                        .saturating_sub(touched_json_bytes),
                )
                .max(evidence_suffix.len());
            let final_body = bound_middle_preserving_affixes(
                "",
                &body,
                &evidence_suffix,
                MAX_SESSION_INBOX_BODY_CHARS,
                max_body_bytes,
            );
            (
                final_body,
                evidence.touched_files,
                evidence.sidecar_end_offset,
            )
        };

        if let Some(wake) = self.bg_wake.clone() {
            self.arm_collab_grace(&child_proj_key);
            let tracked_tids: Vec<String> = live_recipients
                .iter()
                .map(|r| r.terminal_id.clone())
                .collect();
            for tid in &tracked_tids {
                self.inc_pending_inbox_write(tid);
            }
            let inbox_tx = self.plan_board_ui.bg_external_inbox_tx.clone();
            let outcome_tx = self.plan_board_ui.bg_session_send_tx.clone();
            let spawn_res = std::thread::Builder::new()
                .name("selt-handoff-notify".into())
                .spawn(move || {
                    let (body, touched, sidecar_end_offset) = build_payload();
                    let mut reset_reviewer_hops_pairs: Vec<(String, String)> = Vec::new();
                    let mut ack_peer_edit_pairs: Vec<(String, String, Option<u64>)> = Vec::new();
                    for recipient in live_recipients {
                        let (recipient_body, recipient_touched, progress_peers) =
                            finalize_for_recipient(
                                &body,
                                &touched,
                                &child_tid_owned,
                                &recipient.terminal_id,
                                recipient.early_wait_reg,
                            );
                        let mut msg = SessionInboxMessage::new(
                            SessionInboxKind::HandoffCompleted,
                            recipient_body,
                        );
                        msg.from_session_id = child_sid.clone();
                        msg.from_terminal_id = Some(child_tid_owned.clone());
                        msg.from_title = Some(child_title_for_msg.clone());
                        msg.outcome = Some(outcome_owned.clone());
                        msg.remaining_siblings = recipient.remaining_siblings;
                        msg.touched_paths = recipient_touched;
                        msg.progress_terminal_ids = progress_peers.clone();
                        // Only roll up child usage to the primary handoff parent, never to peer waiters.
                        if primary_tid_for_usage.as_deref() == Some(recipient.terminal_id.as_str())
                        {
                            msg.usage = child_usage_totals;
                        }
                        let ok =
                            append_session_inbox_message(&events_dir, &recipient.terminal_id, &msg)
                                .is_ok();
                        if ok {
                            for peer_tid in &progress_peers {
                                reset_reviewer_hops_pairs
                                    .push((peer_tid.clone(), recipient.terminal_id.clone()));
                                ack_peer_edit_pairs.push((
                                    peer_tid.clone(),
                                    recipient.terminal_id.clone(),
                                    None,
                                ));
                            }
                        }
                        let _ = inbox_tx.send(crate::external_inbox::BgInboxEnqueued {
                            terminal_id: recipient.terminal_id,
                            added: usize::from(ok),
                            enqueued_at: Instant::now(),
                        });
                    }
                    if sidecar_end_offset.is_some()
                        || !reset_reviewer_hops_pairs.is_empty()
                        || !ack_peer_edit_pairs.is_empty()
                    {
                        let _ = outcome_tx.send(BgSessionSendOutcome {
                            ok: true,
                            target_tid: child_tid_owned.clone(),
                            dedupe_key: None,
                            rollback_waiter_tid: None,
                            disarm_parent_tid: None,
                            peer_exchange: None,
                            reopen_working: None,
                            external_hop_record: None,
                            reset_reviewer_hops_pairs,
                            ack_peer_edit_pairs,
                            record_review_sidecar_offset: sidecar_end_offset
                                .map(|off| (child_tid_owned.clone(), off)),
                            advance_round_sidecar_offset: None,
                            reset_round_evidence_tid: None,
                            append_wait_buffer: None,
                        });
                    }
                    wake();
                });
            if spawn_res.is_err() {
                for tid in &tracked_tids {
                    self.dec_pending_inbox_write(tid);
                }
            }
        } else {
            let (body, touched, sidecar_end_offset) = build_payload();
            if let Some(off) = sidecar_end_offset {
                self.plan_board_ui
                    .terminal_last_review_sidecar_offset
                    .entry(child_tid_owned.clone())
                    .and_modify(|prev| *prev = (*prev).max(off))
                    .or_insert(off);
            }
            for recipient in live_recipients {
                let (recipient_body, recipient_touched, progress_peers) = finalize_for_recipient(
                    &body,
                    &touched,
                    &child_tid_owned,
                    &recipient.terminal_id,
                    recipient.early_wait_reg,
                );
                let mut msg =
                    SessionInboxMessage::new(SessionInboxKind::HandoffCompleted, recipient_body);
                msg.from_session_id = child_sid.clone();
                msg.from_terminal_id = Some(child_tid_owned.clone());
                msg.from_title = Some(child_title_for_msg.clone());
                msg.outcome = Some(outcome_owned.clone());
                msg.remaining_siblings = recipient.remaining_siblings;
                msg.touched_paths = recipient_touched;
                msg.progress_terminal_ids = progress_peers.clone();
                if primary_tid_for_usage.as_deref() == Some(recipient.terminal_id.as_str()) {
                    msg.usage = child_usage_totals;
                }
                if append_session_inbox_message(&events_dir, &recipient.terminal_id, &msg).is_ok() {
                    self.note_external_inbox_enqueued(&recipient.terminal_id, 1);
                    for peer_tid in &progress_peers {
                        self.reset_external_peer_pair_hops(peer_tid, &recipient.terminal_id);
                        self.ack_peer_edit_progress(peer_tid, &recipient.terminal_id);
                    }
                }
            }
        }
        true
    }

    pub(crate) fn poll_exited_handoff_children(&mut self) {
        let mut exited_for_board: Vec<(String, i32, String)> = Vec::new();
        let mut exited_armed: Vec<(String, String, Option<i32>, bool)> = Vec::new();
        for tab in &self.terminals.tabs {
            let Some(code) = tab.exited_code else {
                continue;
            };
            if !matches!(tab.kind, TerminalTabKind::Shell { .. }) {
                exited_for_board.push((tab.id.clone(), code, tab.project_key.clone()));
            }
            if tab
                .handoff_parent
                .as_ref()
                .is_some_and(|p| p.notify_on_settle)
                || tab.settle_waiters.iter().any(|w| w.notify_on_settle)
            {
                exited_armed.push((
                    tab.id.clone(),
                    tab.project_key.clone(),
                    Some(code),
                    matches!(tab.kind, TerminalTabKind::ExternalCli { .. }),
                ));
            }
        }
        let mut affected_projects = std::collections::BTreeSet::new();
        let mut exited_for_waiters: Vec<(String, i32)> = Vec::new();
        for (tid, code, proj_key) in exited_for_board {
            exited_for_waiters.push((tid.clone(), code));
            if let Some(entry) = self
                .plan_board_ui
                .board_sessions
                .iter_mut()
                .find(|s| s.terminal_id == tid)
            {
                if !matches!(
                    entry.status,
                    BoardSessionStatus::Done | BoardSessionStatus::Failed
                ) {
                    entry.status = if code == 0 {
                        BoardSessionStatus::Done
                    } else {
                        BoardSessionStatus::Failed
                    };
                    entry.waiting_on_tasks.clear();
                    affected_projects.insert(proj_key);
                }
            } else if self.plan_board_ui.board_notes.iter().any(|n| {
                n.project_key == proj_key
                    && (n.author_terminal_id.is_some() || n.author_session_id.is_some())
            }) {
                affected_projects.insert(proj_key);
            }
            self.clear_plan_wait_registration(&tid);
        }
        let mut notified_projects = std::collections::BTreeSet::new();
        for (tid, proj_key, code_opt, is_external) in exited_armed {
            let outcome = if code_opt == Some(0) && is_external {
                "success".to_string()
            } else {
                format!("exited (code {})", code_opt.unwrap_or(0))
            };
            if self.notify_handoff_parent_if_armed(&tid, &outcome) {
                notified_projects.insert(proj_key);
            } else {
                affected_projects.insert(proj_key);
            }
        }
        for (tid, code) in exited_for_waiters {
            self.wake_plan_waiters_for_exited_terminal(&tid, &format!("exited (code {code})"));
        }
        for pk in affected_projects {
            if !notified_projects.contains(&pk) {
                self.maybe_cleanup_finished_project_collaboration(&pk);
            }
        }
    }

    pub(crate) fn poll_pending_async_subagent_wakeups(&mut self) {
        let pending = std::mem::take(&mut self.plan_board_ui.pending_async_subagent_wakeups);
        if pending.is_empty() {
            return;
        }
        let mut still_pending = Vec::new();
        for (parent_tid, res, queued_at) in pending {
            let parent_proj_key = self
                .terminals
                .tabs
                .iter()
                .find(|t| {
                    t.id == parent_tid
                        && t.exited_code.is_none()
                        && matches!(t.kind, TerminalTabKind::Agent { .. })
                })
                .map(|t| t.project_key.clone());
            let Some(parent_proj_key) = parent_proj_key else {
                continue;
            };
            let Some(events_dir) = self.terminals.events_dir().cloned() else {
                continue;
            };
            let Some(result_name) = subagent_result_file_name(&parent_tid, &res.run_id) else {
                continue;
            };
            if self.is_terminal_busy(&parent_tid) {
                // Synchronous fan-in in the active parent turn owns `result.json`.
                // Keep queued only while `result.json` has not been consumed yet;
                // never delete it out from under a running turn.
                if subagent_marker_exists(&events_dir, Some(&result_name)) {
                    still_pending.push((parent_tid, res, queued_at));
                }
                continue;
            }
            let deliver = move || {
                // Gate delivery on winning the atomic rename (`result.json` -> `settled.json`)
                // so synchronous fan-in never double-delivers while preserving inspector access.
                if !archive_subagent_result_file(&events_dir, &parent_tid, &res.run_id) {
                    return;
                }
                remove_subagent_marker(
                    &events_dir,
                    subagent_inbox_file_name(&parent_tid, &res.run_id).as_deref(),
                );
                remove_subagent_marker(
                    &events_dir,
                    subagent_outbox_file_name(&parent_tid, &res.run_id).as_deref(),
                );
                remove_subagent_marker(
                    &events_dir,
                    subagent_decision_file_name(&parent_tid, &res.run_id).as_deref(),
                );
                remove_subagent_marker(
                    &events_dir,
                    subagent_live_file_name(&parent_tid, &res.run_id).as_deref(),
                );
                remove_subagent_marker(
                    &events_dir,
                    subagent_cancel_file_name(&parent_tid, &res.run_id).as_deref(),
                );
                remove_subagent_marker(
                    &events_dir,
                    subagent_settling_file_name(&parent_tid, &res.run_id).as_deref(),
                );
                remove_subagent_marker(
                    &events_dir,
                    subagent_commit_lock_name(&parent_tid, &res.run_id).as_deref(),
                );

                let mut body = String::new();
                if !res.result.trim().is_empty() {
                    body.push_str(res.result.trim());
                }
                if let Some(ref err) = res.error
                    && !err.trim().is_empty()
                {
                    if !body.is_empty() {
                        body.push_str("\n\n");
                    }
                    body.push_str("Error: ");
                    body.push_str(err.trim());
                }
                let touched = bound_inbox_touched_paths(&res.touched);
                if !touched.is_empty() {
                    if !body.is_empty() {
                        body.push_str("\n\n");
                    }
                    body.push_str(&format_touched_paths_summary("Touched", &touched));
                }
                if body.is_empty() {
                    body.push_str("(subagent completed with no output)");
                }
                let mut msg = SessionInboxMessage::new(
                    SessionInboxKind::SubagentCompleted,
                    bound_inbox_body(body),
                );
                msg.from_session_id = Some(res.run_id.clone());
                msg.from_title = Some(format!("subagent {}", res.run_id));
                msg.outcome = Some(res.outcome.as_str().to_string());
                msg.usage = res.usage;
                msg.touched_paths = touched;
                let _ = append_session_inbox_message(&events_dir, &parent_tid, &msg);
            };
            if self.bg_wake.is_some() {
                self.arm_collab_grace(&parent_proj_key);
                let _ = std::thread::Builder::new()
                    .name("selt-subagent-wakeup".into())
                    .spawn(deliver);
            } else {
                deliver();
            }
        }
        self.plan_board_ui.pending_async_subagent_wakeups = still_pending;
    }

    /// Combine a tab's own+subagent usage totals with all live or closed `handoff` children
    /// tracked under it. Returns `(merged_totals, handoff_child_count)`.
    pub(crate) fn effective_usage_totals_for_terminal(
        &self,
        terminal_id: &str,
    ) -> (selt_shared::usage::UsageTotals, usize) {
        let mut total = self
            .terminals
            .activity
            .activity_for(terminal_id)
            .and_then(|a| a.usage_totals)
            .unwrap_or_default();
        let mut child_count = 0usize;
        if let Some(children) = self
            .plan_board_ui
            .delegated_usage_by_parent
            .get(terminal_id)
        {
            child_count = children.len();
            for u in children.values() {
                total.merge_from(u);
            }
        }
        (total, child_count)
    }
}
