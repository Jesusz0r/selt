//! Plan Board task extraction, file claims, dispatch picker, and progress updates
//! (`v0.1.80:electron/plan-board.ts`).

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

use regex::Regex;
use selt_shared::plan_task::plan_list_entries;
use selt_shared::subagent_wire::subagent_paths_overlap;
use serde::{Deserialize, Serialize};

pub const MAX_PLAN_TASKS: usize = 20;
pub const MAX_PATHS_PER_TASK: usize = 5;
pub const MAX_PLAN_TASK_TEXT: usize = 500;
pub const MAX_DISPATCH_WORKERS: usize = 3;
pub const MIN_SCHEDULE_INTERVAL_MS: u64 = 5 * 60_000;
pub const SCHEDULE_TICK_MS: u64 = 60_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PlanTaskState {
    #[default]
    Pending,
    Active,
    Review,
    Done,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum DispatchOutcome {
    Completed,
    Failed,
    Incomplete,
    Interrupted,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PlanTaskCandidate {
    pub comparison_id: String,
    pub label: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PlanTaskSource {
    pub kind: String,
    pub ref_id: String,
    pub url: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PlanDispatchResult {
    pub worker_id: String,
    pub outcome: DispatchOutcome,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub paths: Option<Vec<String>>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PlanTask {
    pub text: String,
    #[serde(default)]
    pub paths: Vec<String>,
    #[serde(default)]
    pub state: PlanTaskState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worker_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub claimed: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub candidate: Option<PlanTaskCandidate>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<PlanTaskSource>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dispatch_result: Option<PlanDispatchResult>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner_terminal_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner_session_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reviewer_terminal_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub blocked_reason: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScheduleSpec {
    Every { interval_ms: u64 },
    At { hour: u8, minute: u8 },
}

pub fn is_review_task(task: &PlanTask) -> bool {
    task.text
        .split_whitespace()
        .any(|tok| tok.eq_ignore_ascii_case("@review"))
}

pub fn parse_schedule_marker(text: &str) -> Option<ScheduleSpec> {
    let re_every = Regex::new(r"(?i)@every\s+(\d+)\s*([smhd])\b").ok()?;
    if let Some(cap) = re_every.captures(text) {
        let amount: u64 = cap.get(1)?.as_str().parse().ok()?;
        let factor = match cap.get(2)?.as_str().to_ascii_lowercase().as_str() {
            "s" => 1_000,
            "h" => 3_600_000,
            "d" => 86_400_000,
            _ => 60_000,
        };
        let interval_ms = amount.checked_mul(factor)?;
        if interval_ms < MIN_SCHEDULE_INTERVAL_MS {
            return None;
        }
        return Some(ScheduleSpec::Every { interval_ms });
    }
    let re_at = Regex::new(r"@at\s+(\d{1,2}):(\d{2})\b").ok()?;
    if let Some(cap) = re_at.captures(text) {
        let hour: u8 = cap.get(1)?.as_str().parse().ok()?;
        let minute: u8 = cap.get(2)?.as_str().parse().ok()?;
        if hour > 23 || minute > 59 {
            return None;
        }
        return Some(ScheduleSpec::At { hour, minute });
    }
    None
}

pub fn parse_plan_model_marker(text: &str) -> Option<String> {
    let re = Regex::new(r"(?i)@model\s+(\S+)").ok()?;
    let raw = re.captures(text)?.get(1)?.as_str().trim();
    if raw.len() < 3
        || raw.len() > 256
        || raw.starts_with('/')
        || raw.ends_with('/')
        || raw.bytes().any(|b| b < 0x20 || b == 0x7f)
    {
        return None;
    }
    let slash = raw.find('/')?;
    if slash < 1 {
        return None;
    }
    Some(raw.to_string())
}

pub fn dispatch_worker_model(task: &PlanTask, ipc_model: Option<&str>) -> Option<String> {
    let raw = ipc_model.map(str::trim).unwrap_or("");
    if raw == "inherit" {
        return None;
    }
    if !raw.is_empty() {
        return Some(raw.to_string());
    }
    task.model.clone()
}

pub fn clean_plan_path_token(token: &str, cwd: Option<&Path>) -> String {
    let is_italic_pair = token.ends_with('_');
    let mut clean = token
        .trim_end_matches(['`', '.', ',', ';', ':', '!', '?', ')', '"', '\'', '*', '_'])
        .trim_start_matches(['`', '(', '"', '\'', '*']);
    if is_italic_pair {
        clean = clean.trim_start_matches('_');
    }
    clean = clean.trim_end_matches('/');
    if Path::new(clean).is_absolute()
        && let Some(dir) = cwd
    {
        let c_dir = fs::canonicalize(dir).unwrap_or_else(|_| dir.to_path_buf());
        let c_tok = fs::canonicalize(clean).unwrap_or_else(|_| dir.join(clean));
        if let Ok(rel) = c_tok.strip_prefix(&c_dir) {
            let s = rel.to_string_lossy().replace('\\', "/");
            if !s.is_empty() {
                return s;
            }
        }
    }
    clean.to_string()
}

pub fn looks_like_path(token: &str) -> bool {
    if token.is_empty() || token.len() > 200 {
        return false;
    }
    let lower = token.to_ascii_lowercase();
    if lower.starts_with("http://") || lower.starts_with("https://") || lower.contains("://") {
        return false;
    }
    let ver_core = token.strip_prefix('v').unwrap_or(token);
    if !ver_core.is_empty()
        && ver_core.contains('.')
        && ver_core
            .split('.')
            .all(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()))
    {
        return false;
    }
    if matches!(lower.trim_end_matches('.'), "e.g" | "i.e" | "vs" | "etc") {
        return false;
    }
    // Reject GitHub owner/repo#123 refs.
    if let Some((repo_part, num_part)) = token.split_once('#')
        && !num_part.is_empty()
        && num_part.bytes().all(|b| b.is_ascii_digit())
        && repo_part.contains('/')
    {
        return false;
    }
    if token.contains('/') {
        return !token.ends_with(':');
    }
    if let Some((_, ext)) = token.rsplit_once('.') {
        return !ext.is_empty()
            && ext.len() <= 5
            && ext.as_bytes()[0].is_ascii_alphabetic()
            && ext.bytes().all(|b| b.is_ascii_alphanumeric());
    }
    false
}

pub fn extract_task_paths(body: &str, cwd: Option<&Path>) -> Vec<String> {
    let re = Regex::new(r"(?i)@model\s+\S+").expect("valid regex");
    let stripped = re.replace_all(body, " ");
    let mut seen = BTreeSet::new();
    let mut out = Vec::new();
    for tok in stripped.split_whitespace() {
        let clean = clean_plan_path_token(tok, cwd);
        if looks_like_path(&clean) && seen.insert(clean.clone()) {
            out.push(clean);
            if out.len() >= MAX_PATHS_PER_TASK {
                break;
            }
        }
    }
    out
}

pub fn parse_plan_tasks(text: &str, cwd: Option<&Path>) -> Vec<PlanTask> {
    let mut tasks = Vec::new();
    for entry in plan_list_entries(text, MAX_PLAN_TASKS) {
        if entry.body.len() > MAX_PLAN_TASK_TEXT {
            continue;
        }
        let model = parse_plan_model_marker(&entry.body);
        let paths = extract_task_paths(&entry.body, cwd);
        tasks.push(PlanTask {
            text: entry.body,
            paths,
            state: if entry.checked {
                PlanTaskState::Done
            } else {
                PlanTaskState::Pending
            },
            model,
            worker_id: None,
            claimed: None,
            candidate: None,
            source: None,
            dispatch_result: None,
            owner_terminal_id: None,
            owner_session_id: None,
            reviewer_terminal_id: None,
            blocked_reason: None,
        });
    }
    tasks
}

fn task_mentions_path(task: &PlanTask, rel_path: &str) -> bool {
    task.paths
        .iter()
        .any(|p| rel_path == p || rel_path.ends_with(&format!("/{p}")))
}

pub fn mark_plan_progress(plan: &mut [PlanTask], rel_path: &str) -> bool {
    if plan.is_empty() || rel_path.is_empty() {
        return false;
    }
    let mut changed = false;
    for task in plan {
        if matches!(task.state, PlanTaskState::Done | PlanTaskState::Review)
            || task.candidate.is_some()
        {
            continue;
        }
        if !task_mentions_path(task, rel_path) || task.state == PlanTaskState::Active {
            continue;
        }
        task.state = PlanTaskState::Active;
        changed = true;
    }
    changed
}

pub fn task_is_complete(paths: &[String], successful_paths: &BTreeSet<String>) -> bool {
    !paths.is_empty() && paths.iter().all(|p| successful_paths.contains(p))
}

pub fn settle_dispatch_task(
    task: &mut PlanTask,
    worker_id: &str,
    tool_outcomes: &BTreeMap<String, bool>,
    ended_cleanly: bool,
    interrupted: bool,
) -> DispatchOutcome {
    let successful: BTreeSet<String> = tool_outcomes
        .iter()
        .filter(|&(_, ok)| *ok)
        .map(|(k, _)| k.clone())
        .collect();
    let outcome = if interrupted {
        DispatchOutcome::Interrupted
    } else if !ended_cleanly {
        DispatchOutcome::Failed
    } else if task_is_complete(&task.paths, &successful) {
        DispatchOutcome::Completed
    } else if task
        .paths
        .iter()
        .any(|p| tool_outcomes.get(p) == Some(&false))
    {
        DispatchOutcome::Failed
    } else {
        DispatchOutcome::Incomplete
    };
    task.state = PlanTaskState::Pending;
    task.dispatch_result = Some(PlanDispatchResult {
        worker_id: worker_id.to_string(),
        outcome,
        paths: (outcome == DispatchOutcome::Completed).then(|| task.paths.clone()),
    });
    task.worker_id = None;
    task.claimed = None;
    outcome
}

pub fn finalize_plan_tasks(
    plan: &mut [PlanTask],
    tool_outcomes: &BTreeMap<String, bool>,
    verify_passed: bool,
    worker_id: Option<&str>,
) -> bool {
    if !verify_passed {
        return false;
    }
    let successful: BTreeSet<String> = tool_outcomes
        .iter()
        .filter(|&(_, ok)| *ok)
        .map(|(k, _)| k.clone())
        .collect();
    let mut changed = false;
    for task in plan {
        if matches!(task.state, PlanTaskState::Done | PlanTaskState::Review)
            || task.worker_id.is_some()
            || (task.candidate.is_some() && worker_id.is_none())
        {
            continue;
        }
        if let Some(wid) = worker_id
            && task.dispatch_result.as_ref().map(|r| r.worker_id.as_str()) != Some(wid)
        {
            continue;
        }
        let recorded: BTreeSet<String> = task
            .dispatch_result
            .as_ref()
            .filter(|r| r.outcome == DispatchOutcome::Completed)
            .and_then(|r| r.paths.as_ref())
            .map(|ps| ps.iter().cloned().collect())
            .unwrap_or_default();
        if !task_is_complete(&task.paths, &successful) && !task_is_complete(&task.paths, &recorded)
        {
            continue;
        }
        task.state = PlanTaskState::Done;
        changed = true;
    }
    changed
}

pub fn merge_plan_with_external_tasks(
    next_tasks: Vec<PlanTask>,
    previous_plan: &[PlanTask],
    max_tasks: usize,
) -> Vec<PlanTask> {
    let mut merged = next_tasks;
    let mut texts: BTreeSet<String> = merged.iter().map(|t| t.text.clone()).collect();
    for prev in previous_plan {
        if prev.source.is_none() || !texts.insert(prev.text.clone()) {
            continue;
        }
        merged.push(prev.clone());
    }
    merged.truncate(max_tasks);
    merged
}

fn dispatch_unavailable(task: &PlanTask) -> bool {
    task.worker_id.is_some()
        || task.owner_terminal_id.is_some()
        || task.state != PlanTaskState::Pending
}

pub const MAX_BLOCKED_REASON_CHARS: usize = 200;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlanTaskCompleteOutcome {
    Done,
    Reopen,
    Blocked,
}

impl PlanTaskCompleteOutcome {
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "done" => Some(Self::Done),
            "reopen" => Some(Self::Reopen),
            "blocked" => Some(Self::Blocked),
            _ => None,
        }
    }
}

pub fn resolve_plan_task_index(
    tasks: &[PlanTask],
    task_index: Option<usize>,
    task_text: Option<&str>,
) -> Result<usize, String> {
    if let Some(idx) = task_index {
        if idx >= tasks.len() {
            return Err(format!("plan task index {idx} is out of range"));
        }
        return Ok(idx);
    }
    if let Some(text) = task_text.map(str::trim).filter(|s| !s.is_empty()) {
        return tasks
            .iter()
            .position(|t| t.text.trim() == text)
            .ok_or_else(|| "that task is not on the plan board".to_string());
    }
    Err("provide task_index or task_text".to_string())
}

pub fn validate_claim_plan_task(
    tasks: &[PlanTask],
    idx: usize,
    owner_terminal_id: &str,
) -> Result<(), String> {
    let task = tasks
        .get(idx)
        .ok_or_else(|| format!("plan task index {idx} is out of range"))?;
    if task.state == PlanTaskState::Done {
        return Err("cannot claim a completed plan task".to_string());
    }
    if let Some(wid) = task.worker_id.as_deref() {
        return Err(format!(
            "plan task is currently dispatched to worker '{wid}'"
        ));
    }
    if matches!(task.state, PlanTaskState::Active | PlanTaskState::Review)
        && let Some(existing_owner) = task.owner_terminal_id.as_deref()
        && existing_owner != owner_terminal_id
    {
        return Err(format!("plan task is already owned by '{existing_owner}'"));
    }
    Ok(())
}

pub fn claim_plan_task<'a>(
    tasks: &'a mut [PlanTask],
    idx: usize,
    owner_terminal_id: &str,
    owner_session_id: Option<&str>,
) -> Result<&'a PlanTask, String> {
    validate_claim_plan_task(tasks, idx, owner_terminal_id)?;
    let task = &mut tasks[idx];
    task.state = PlanTaskState::Active;
    task.owner_terminal_id = Some(owner_terminal_id.to_string());
    task.owner_session_id = owner_session_id
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string);
    task.blocked_reason = None;
    Ok(task)
}

pub fn submit_plan_task_review<'a>(
    tasks: &'a mut [PlanTask],
    idx: usize,
    caller_terminal_id: &str,
    reviewer_terminal_id: Option<&str>,
) -> Result<&'a PlanTask, String> {
    let task = tasks
        .get_mut(idx)
        .ok_or_else(|| format!("plan task index {idx} is out of range"))?;
    if task.state == PlanTaskState::Done {
        return Err("cannot submit a completed plan task for review".to_string());
    }
    if let Some(wid) = task.worker_id.as_deref() {
        return Err(format!(
            "plan task is currently dispatched to worker '{wid}'"
        ));
    }
    if let Some(existing_owner) = task.owner_terminal_id.as_deref()
        && existing_owner != caller_terminal_id
    {
        return Err(format!(
            "plan task is owned by '{existing_owner}'; only the owner can submit it for review"
        ));
    }
    let clean_reviewer = reviewer_terminal_id
        .map(str::trim)
        .filter(|s| !s.is_empty());
    if clean_reviewer == Some(caller_terminal_id) {
        return Err("reviewer cannot be the same session as the task owner".to_string());
    }
    task.state = PlanTaskState::Review;
    if task.owner_terminal_id.is_none() {
        task.owner_terminal_id = Some(caller_terminal_id.to_string());
    }
    task.reviewer_terminal_id = clean_reviewer.map(ToString::to_string);
    task.blocked_reason = None;
    Ok(task)
}

pub fn complete_plan_task<'a>(
    tasks: &'a mut [PlanTask],
    idx: usize,
    caller_terminal_id: &str,
    outcome: PlanTaskCompleteOutcome,
    blocked_reason: Option<&str>,
) -> Result<&'a PlanTask, String> {
    let task = tasks
        .get_mut(idx)
        .ok_or_else(|| format!("plan task index {idx} is out of range"))?;
    let owner = task.owner_terminal_id.as_deref();
    let reviewer = task.reviewer_terminal_id.as_deref();
    match outcome {
        PlanTaskCompleteOutcome::Done => {
            if matches!(task.state, PlanTaskState::Active | PlanTaskState::Review) {
                let owner_blocks = owner.is_some_and(|o| o != caller_terminal_id);
                let reviewer_allows = if task.state == PlanTaskState::Review {
                    reviewer.is_none() || reviewer == Some(caller_terminal_id)
                } else {
                    reviewer == Some(caller_terminal_id)
                };
                if owner_blocks && !reviewer_allows {
                    let holder = reviewer.or(owner).unwrap_or("another session");
                    return Err(format!("plan task is assigned to '{holder}'"));
                }
            }
            task.state = PlanTaskState::Done;
            task.blocked_reason = None;
            task.worker_id = None;
            task.claimed = None;
        }
        PlanTaskCompleteOutcome::Reopen => {
            if task.state != PlanTaskState::Review {
                return Err("only tasks in review can be reopened".to_string());
            }
            let allowed = owner == Some(caller_terminal_id)
                || reviewer == Some(caller_terminal_id)
                || reviewer.is_none();
            if !allowed {
                return Err("only the task owner or assigned reviewer can reopen it".to_string());
            }
            task.state = PlanTaskState::Active;
            task.blocked_reason = None;
        }
        PlanTaskCompleteOutcome::Blocked => {
            if task.state == PlanTaskState::Done {
                return Err("cannot mark a completed plan task as blocked".to_string());
            }
            if let Some(wid) = task.worker_id.as_deref() {
                return Err(format!(
                    "plan task is currently dispatched to worker '{wid}'"
                ));
            }
            if let Some(existing_owner) = owner
                && existing_owner != caller_terminal_id
            {
                return Err(format!("plan task is owned by '{existing_owner}'"));
            }
            let reason = blocked_reason.map(str::trim).unwrap_or("");
            if reason.is_empty() {
                return Err("blocked outcome requires a non-empty reason".to_string());
            }
            if reason.contains('\0') {
                return Err("blocked reason must not contain NUL bytes".to_string());
            }
            if reason.chars().count() > MAX_BLOCKED_REASON_CHARS {
                return Err(format!(
                    "blocked reason exceeds {MAX_BLOCKED_REASON_CHARS} characters"
                ));
            }
            if task.state == PlanTaskState::Pending {
                task.state = PlanTaskState::Active;
            }
            if task.owner_terminal_id.is_none() {
                task.owner_terminal_id = Some(caller_terminal_id.to_string());
            }
            task.blocked_reason = Some(reason.to_string());
        }
    }
    Ok(task)
}

pub fn preserve_task_collab_metadata(next_tasks: &mut [PlanTask], previous: &[PlanTask]) {
    let mut used = vec![false; previous.len()];
    for next in next_tasks.iter_mut() {
        let needle = next.text.trim();
        let Some((prev_idx, prev)) = previous
            .iter()
            .enumerate()
            .find(|(i, p)| !used[*i] && p.text.trim() == needle)
        else {
            continue;
        };
        used[prev_idx] = true;
        next.owner_terminal_id = prev.owner_terminal_id.clone();
        next.owner_session_id = prev.owner_session_id.clone();
        next.reviewer_terminal_id = prev.reviewer_terminal_id.clone();
        if next.state != PlanTaskState::Done {
            if matches!(prev.state, PlanTaskState::Active | PlanTaskState::Review) {
                next.state = prev.state;
            }
            next.blocked_reason = prev.blocked_reason.clone();
            next.worker_id = prev.worker_id.clone();
            next.claimed = prev.claimed.clone();
            next.dispatch_result = prev.dispatch_result.clone();
        }
    }
}

pub fn pick_dispatch_tasks(
    plan: &[PlanTask],
    remaining_slots: usize,
    in_flight_paths: &[String],
    task_text: Option<&str>,
) -> Result<Vec<PlanTask>, String> {
    if remaining_slots == 0 {
        return Err(format!(
            "at most {MAX_DISPATCH_WORKERS} dispatch workers run at once"
        ));
    }
    if let Some(needle) = task_text {
        let task = plan
            .iter()
            .find(|t| t.text == needle)
            .ok_or_else(|| "that task is not on the plan board".to_string())?;
        if dispatch_unavailable(task) {
            return Err("that task is already dispatched".to_string());
        }
        if is_review_task(task) && task.paths.is_empty() {
            return Err(
                "Review needs explicit file paths. Use Change Review for a whole-diff review."
                    .to_string(),
            );
        }
        if task
            .paths
            .iter()
            .any(|p| in_flight_paths.iter().any(|u| subagent_paths_overlap(p, u)))
        {
            return Err("that task overlaps a running dispatch".to_string());
        }
        return Ok(vec![task.clone()]);
    }

    let mut used = in_flight_paths.to_vec();
    let mut chosen = Vec::new();
    for task in plan {
        if chosen.len() >= remaining_slots {
            break;
        }
        if dispatch_unavailable(task) || task.paths.is_empty() {
            continue;
        }
        if task
            .paths
            .iter()
            .any(|p| used.iter().any(|u| subagent_paths_overlap(p, u)))
        {
            continue;
        }
        used.extend(task.paths.iter().cloned());
        chosen.push(task.clone());
    }
    if chosen.is_empty() {
        return Err("no task mentions a file to scope it".to_string());
    }
    Ok(chosen)
}

pub fn format_dispatch_briefing(
    worker_id: &str,
    assigned: &PlanTask,
    jobs: &[(String, PlanTask)],
) -> String {
    let mut lines = vec![
        "## Dispatch briefing".to_string(),
        String::new(),
        "You are one of several agent workers on the same project. Do not edit files claimed by a sibling.".to_string(),
        String::new(),
        "### Your assignment".to_string(),
        assigned.text.clone(),
    ];
    if !assigned.paths.is_empty() {
        let paths: Vec<String> = assigned.paths.iter().map(|p| format!("`{p}`")).collect();
        lines.push(format!("Paths: {}", paths.join(", ")));
    }
    if is_review_task(assigned) {
        lines.push(String::new());
        lines.push("### Read-only review".to_string());
        lines.push("Review the claimed files. Local reads and search are available; writes, shell commands, network tools, MCP, and child workers are disabled for this entire session.".to_string());
        lines.push("Report actionable defects introduced by the changes, with file and line, the failing scenario, and supporting evidence.".to_string());
    }
    lines.push(String::new());
    lines.push("### Plan".to_string());
    for (_, task) in jobs {
        lines.push(format!("- {}", task.text));
    }
    let mut seen = BTreeSet::new();
    let mut sibling_claims = Vec::new();
    for (jid, task) in jobs {
        if jid == worker_id {
            continue;
        }
        for p in &task.paths {
            if seen.insert(p.clone()) {
                sibling_claims.push(p.clone());
            }
        }
    }
    if !sibling_claims.is_empty() {
        lines.push(String::new());
        lines.push("### Sibling path claims".to_string());
        for p in sibling_claims {
            lines.push(format!("- `{p}`"));
        }
    }
    if jobs.len() > 1 {
        lines.push(String::new());
        lines.push(
            "Use sessions(action=\"board_read\"|\"board_post\") to share contracts/notes or sessions(action=\"send\") to message a sibling."
                .to_string(),
        );
    }
    lines.join("\n")
}

pub const MAX_BOARD_NOTES: usize = 64;
pub const MAX_BOARD_NOTES_TOTAL_BYTES: usize = 128 * 1024;
pub const MAX_BOARD_NOTE_TOPIC_CHARS: usize = 80;
pub const MAX_BOARD_NOTE_BODY_CHARS: usize = 4_000;
pub const MAX_BOARD_SESSION_PATHS: usize = 12;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum BoardNoteKind {
    Contract,
    Decision,
    Status,
    Blocker,
}

impl BoardNoteKind {
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "contract" => Some(Self::Contract),
            "decision" => Some(Self::Decision),
            "status" => Some(Self::Status),
            "blocker" => Some(Self::Blocker),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Contract => "contract",
            Self::Decision => "decision",
            Self::Status => "status",
            Self::Blocker => "blocker",
        }
    }
}

fn default_board_note_revision() -> u64 {
    1
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BoardNoteUpsertError {
    Invalid(String),
    Conflict {
        topic: String,
        expected_revision: u64,
        current: Box<BoardNote>,
    },
}

impl std::fmt::Display for BoardNoteUpsertError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Invalid(msg) => f.write_str(msg),
            Self::Conflict {
                topic,
                expected_revision,
                current,
            } => write!(
                f,
                "conflict updating board note [{topic}]: expected revision {expected_revision}, current revision is {}",
                current.revision
            ),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum BoardSessionStatus {
    Working,
    Done,
    Failed,
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BoardSessionEntry {
    pub terminal_id: String,
    pub project_key: String,
    #[serde(default)]
    pub session_id: Option<String>,
    pub title: String,
    #[serde(default)]
    pub parent_terminal_id: Option<String>,
    #[serde(default)]
    pub task_text: Option<String>,
    #[serde(default)]
    pub paths: Vec<String>,
    pub status: BoardSessionStatus,
    #[serde(default = "default_true")]
    pub messageable: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BoardNote {
    pub id: String,
    pub project_key: String,
    pub topic: String,
    pub body: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<BoardNoteKind>,
    #[serde(default = "default_board_note_revision")]
    pub revision: u64,
    #[serde(default)]
    pub author_terminal_id: Option<String>,
    #[serde(default)]
    pub author_session_id: Option<String>,
    #[serde(default)]
    pub author_title: Option<String>,
    pub updated_at_ms: u64,
}

pub fn normalize_board_topic(raw: Option<&str>) -> Result<String, String> {
    let Some(raw) = raw else {
        return Ok("general".to_string());
    };
    if raw.contains('\0') {
        return Err("board note topic must not contain NUL bytes".to_string());
    }
    let sanitized: String = raw
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    let collapsed = sanitized.split_whitespace().collect::<Vec<_>>().join(" ");
    if collapsed.is_empty() || collapsed.eq_ignore_ascii_case("general") {
        return Ok("general".to_string());
    }
    if collapsed.chars().count() > MAX_BOARD_NOTE_TOPIC_CHARS {
        return Err(format!(
            "board note topic exceeds {MAX_BOARD_NOTE_TOPIC_CHARS} characters"
        ));
    }
    Ok(collapsed)
}

pub fn parse_human_board_note_input(raw: &str) -> (Option<&str>, &str) {
    let trimmed = raw.trim();
    let lower = trimmed.to_ascii_lowercase();
    if ["http://", "https://", "ws://", "wss://", "file://"]
        .iter()
        .any(|prefix| lower.starts_with(prefix))
    {
        return (None, trimmed);
    }
    for sep in [" | ", ": "] {
        if let Some((left, right)) = trimmed.split_once(sep) {
            let left_trim = left.trim();
            let right_trim = right.trim();
            if !left_trim.is_empty()
                && !right_trim.is_empty()
                && left_trim.chars().count() <= MAX_BOARD_NOTE_TOPIC_CHARS
                && !left_trim.chars().any(char::is_control)
                && !left_trim.contains("://")
            {
                return (Some(left_trim), right_trim);
            }
        }
    }
    (None, trimmed)
}

pub fn upsert_board_note(
    notes: &mut Vec<BoardNote>,
    mut note: BoardNote,
    expected_revision: Option<u64>,
) -> Result<(BoardNote, bool), BoardNoteUpsertError> {
    if note.body.contains('\0') {
        return Err(BoardNoteUpsertError::Invalid(
            "board note body must not contain NUL bytes".to_string(),
        ));
    }
    let trimmed = note.body.trim();
    if trimmed.is_empty() {
        return Err(BoardNoteUpsertError::Invalid(
            "board note body must not be empty".to_string(),
        ));
    }
    if trimmed.chars().count() > MAX_BOARD_NOTE_BODY_CHARS {
        return Err(BoardNoteUpsertError::Invalid(format!(
            "board note body exceeds {MAX_BOARD_NOTE_BODY_CHARS} characters"
        )));
    }
    note.body = trimmed.to_string();
    note.topic = normalize_board_topic(Some(&note.topic)).map_err(BoardNoteUpsertError::Invalid)?;

    if !note.topic.eq_ignore_ascii_case("general") {
        if let Some(idx) = notes.iter().position(|existing| {
            existing.project_key == note.project_key
                && existing.topic.eq_ignore_ascii_case(&note.topic)
        }) {
            let existing_rev = notes[idx].revision.max(1);
            if let Some(exp) = expected_revision
                && exp != existing_rev
            {
                return Err(BoardNoteUpsertError::Conflict {
                    topic: notes[idx].topic.clone(),
                    expected_revision: exp,
                    current: Box::new(notes[idx].clone()),
                });
            }
            if notes[idx].body == note.body && notes[idx].kind == note.kind {
                return Ok((notes[idx].clone(), false));
            }
            let existing = notes.remove(idx);
            note.id = existing.id;
            note.revision = existing_rev.saturating_add(1).max(2);
        } else {
            if let Some(exp) = expected_revision
                && exp != 0
            {
                return Err(BoardNoteUpsertError::Invalid(format!(
                    "board note topic '{}' does not exist (expected revision {exp}; omit expected_revision or pass 0 to create)",
                    note.topic
                )));
            }
            note.revision = 1;
        }
    } else {
        if expected_revision.is_some() {
            return Err(BoardNoteUpsertError::Invalid(
                "expected_revision is only supported for named topics (not 'general')".to_string(),
            ));
        }
        if let Some(last) = notes
            .iter()
            .rev()
            .find(|existing| existing.project_key == note.project_key)
            && last.topic.eq_ignore_ascii_case("general")
            && last.author_terminal_id == note.author_terminal_id
            && last.body == note.body
            && last.kind == note.kind
        {
            return Ok((last.clone(), false));
        }
        note.revision = 1;
    }

    let stored_project_key = note.project_key.clone();
    let stored = note.clone();
    notes.push(note);

    loop {
        let mut count = 0usize;
        let mut total_bytes = 0usize;
        let mut oldest_idx = None;
        for (i, entry) in notes.iter().enumerate() {
            if entry.project_key == stored_project_key {
                if oldest_idx.is_none() {
                    oldest_idx = Some(i);
                }
                count += 1;
                total_bytes = total_bytes.saturating_add(entry.topic.len() + entry.body.len());
            }
        }
        if count <= 1 || (count <= MAX_BOARD_NOTES && total_bytes <= MAX_BOARD_NOTES_TOTAL_BYTES) {
            break;
        }
        if let Some(idx) = oldest_idx {
            notes.remove(idx);
        } else {
            break;
        }
    }

    Ok((stored, true))
}

pub fn delete_board_note(
    notes: &mut Vec<BoardNote>,
    project_key: &str,
    note_id: Option<&str>,
    topic: Option<&str>,
) -> Result<Option<BoardNote>, String> {
    let clean_id = note_id.map(str::trim).filter(|s| !s.is_empty());
    let clean_topic = topic.map(str::trim).filter(|s| !s.is_empty());
    if clean_id.is_none() && clean_topic.is_none() {
        return Err("board_delete requires note_id or topic".to_string());
    }
    if clean_id.is_some_and(|s| s.contains('\0')) {
        return Err("note_id must not contain NUL bytes".to_string());
    }
    let norm_topic = match clean_topic {
        Some(t) => Some(normalize_board_topic(Some(t))?),
        None => None,
    };

    let idx = if let Some(id) = clean_id {
        notes.iter().position(|n| {
            n.project_key == project_key
                && n.id == id
                && norm_topic
                    .as_deref()
                    .is_none_or(|t| n.topic.eq_ignore_ascii_case(t))
        })
    } else {
        let t = norm_topic.as_deref().unwrap_or("general");
        if t.eq_ignore_ascii_case("general") {
            return Err("specify note_id to delete a 'general' note".to_string());
        }
        notes
            .iter()
            .position(|n| n.project_key == project_key && n.topic.eq_ignore_ascii_case(t))
    };

    Ok(idx.map(|i| notes.remove(i)))
}

pub fn format_board_peers_context(
    sessions: &[BoardSessionEntry],
    notes: &[BoardNote],
    tasks: &[PlanTask],
    project_key: &str,
    exclude_terminal_id: Option<&str>,
) -> Option<String> {
    const MAX_BRIEFING_NOTES: usize = 10;
    const MAX_BRIEFING_TASKS: usize = 10;
    const MAX_NOTE_PREVIEW_CHARS: usize = 300;

    let active_siblings: Vec<&BoardSessionEntry> = sessions
        .iter()
        .filter(|s| {
            s.project_key == project_key
                && s.status == BoardSessionStatus::Working
                && s.messageable
                && Some(s.terminal_id.as_str()) != exclude_terminal_id
        })
        .collect();

    let project_notes: Vec<&BoardNote> = notes
        .iter()
        .filter(|n| n.project_key == project_key)
        .collect();
    let recent_notes = if project_notes.len() > MAX_BRIEFING_NOTES {
        &project_notes[project_notes.len() - MAX_BRIEFING_NOTES..]
    } else {
        &project_notes[..]
    };

    let open_tasks: Vec<&PlanTask> = tasks
        .iter()
        .filter(|t| t.state != PlanTaskState::Done)
        .take(MAX_BRIEFING_TASKS)
        .collect();

    if active_siblings.is_empty() && recent_notes.is_empty() && open_tasks.is_empty() {
        return None;
    }

    let mut lines = vec!["### Plan Board active peers & shared contracts".to_string()];

    for peer in active_siblings {
        let mut meta = format!("terminal=`{}`", peer.terminal_id);
        if let Some(sid) = peer.session_id.as_deref().filter(|s| !s.is_empty()) {
            meta.push_str(&format!(", session=`{sid}`"));
        }
        let mut line = format!("- **{}** ({meta})", peer.title);
        if let Some(task_text) = peer
            .task_text
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            let collapsed_task: String = task_text
                .chars()
                .map(|c| if c.is_control() { ' ' } else { c })
                .collect::<String>()
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(" ");
            if !collapsed_task.is_empty() {
                line.push_str(&format!(": {collapsed_task}"));
            }
        }
        if !peer.paths.is_empty() {
            let paths: Vec<String> = peer.paths.iter().map(|p| format!("`{p}`")).collect();
            line.push_str(&format!(" [paths: {}]", paths.join(", ")));
        }
        lines.push(line);
    }

    if !open_tasks.is_empty() {
        lines.push("Plan tasks:".to_string());
        for task in open_tasks {
            let collapsed_text: String = task
                .text
                .chars()
                .map(|c| if c.is_control() { ' ' } else { c })
                .collect::<String>()
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(" ");
            let state_label = match task.state {
                PlanTaskState::Pending => "pending",
                PlanTaskState::Active => "active",
                PlanTaskState::Review => "review",
                PlanTaskState::Done => "done",
            };
            let mut extra = String::new();
            if let Some(otid) = task.owner_terminal_id.as_deref() {
                extra.push_str(&format!(" (owner: {otid})"));
            }
            if let Some(rtid) = task.reviewer_terminal_id.as_deref() {
                extra.push_str(&format!(" (reviewer: {rtid})"));
            }
            if let Some(reason) = task.blocked_reason.as_deref() {
                extra.push_str(&format!(" [blocked: {reason}]"));
            }
            lines.push(format!("- [{state_label}] {collapsed_text}{extra}"));
        }
    }

    if !recent_notes.is_empty() {
        lines.push("Shared notes:".to_string());
        for note in recent_notes {
            let author = note
                .author_title
                .as_deref()
                .filter(|s| !s.trim().is_empty())
                .or_else(|| {
                    note.author_terminal_id
                        .as_deref()
                        .filter(|s| !s.trim().is_empty())
                })
                .or_else(|| {
                    note.author_session_id
                        .as_deref()
                        .filter(|s| !s.trim().is_empty())
                })
                .unwrap_or("unknown");
            let collapsed: String = note
                .body
                .chars()
                .map(|c| if c.is_control() { ' ' } else { c })
                .collect::<String>()
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(" ");
            let preview = if collapsed.chars().count() > MAX_NOTE_PREVIEW_CHARS {
                let mut truncated: String =
                    collapsed.chars().take(MAX_NOTE_PREVIEW_CHARS).collect();
                truncated.push('…');
                truncated
            } else {
                collapsed
            };
            let kind_tag = note
                .kind
                .map(|k| format!("[{}] ", k.as_str()))
                .unwrap_or_default();
            let rev_tag = if note.revision > 1 {
                format!(" v{}", note.revision)
            } else {
                String::new()
            };
            lines.push(format!(
                "- {kind_tag}**[{}]**{rev_tag} ({author}): {preview}",
                note.topic
            ));
        }
    }

    lines.push(
        "Use sessions(action=\"board_read\"|\"board_post\") to share contracts/notes or sessions(action=\"send\") to message a sibling."
            .to_string(),
    );

    Some(lines.join("\n"))
}

const MAX_BOARD_NOTES_FILE_BYTES: u64 = 4 * 1024 * 1024;

pub struct BoardNotesStore {
    base_dir: PathBuf,
}

impl BoardNotesStore {
    pub fn new(base_dir: PathBuf) -> Self {
        Self { base_dir }
    }

    pub fn notes_path(&self, storage_key: &str) -> Option<PathBuf> {
        if storage_key.is_empty()
            || storage_key.contains('/')
            || storage_key.contains('\\')
            || storage_key.contains("..")
            || storage_key.contains('\0')
        {
            return None;
        }
        Some(
            self.base_dir
                .join("plan-board-notes")
                .join(format!("{storage_key}.json")),
        )
    }

    pub fn load(&self, storage_key: &str) -> Result<Vec<BoardNote>, String> {
        let path = self
            .notes_path(storage_key)
            .ok_or_else(|| "invalid board notes storage key".to_string())?;
        selt_shared::durable_write::reap_write_temps(&path);
        let meta = match fs::symlink_metadata(&path) {
            Ok(m) => m,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(e) => return Err(format!("failed to read board notes metadata: {e}")),
        };
        if meta.file_type().is_symlink() || !meta.is_file() {
            return Err("board notes path is not a regular file".to_string());
        }
        if meta.len() > MAX_BOARD_NOTES_FILE_BYTES {
            return Err(format!(
                "board notes file exceeds {MAX_BOARD_NOTES_FILE_BYTES} bytes"
            ));
        }
        let bytes = fs::read(&path).map_err(|err| format!("failed to read board notes: {err}"))?;
        let parsed = serde_json::from_slice::<Vec<BoardNote>>(&bytes)
            .map_err(|err| format!("corrupt board notes file: {err}"))?;
        let mut filtered: Vec<BoardNote> = parsed
            .into_iter()
            .filter(|n| n.project_key == storage_key)
            .map(|mut n| {
                if n.revision == 0 {
                    n.revision = 1;
                }
                n
            })
            .collect();
        if filtered.len() > MAX_BOARD_NOTES {
            let drain_count = filtered.len() - MAX_BOARD_NOTES;
            filtered.drain(0..drain_count);
        }
        Ok(filtered)
    }

    pub fn save(&self, storage_key: &str, notes: &[BoardNote]) -> Result<(), String> {
        let path = self
            .notes_path(storage_key)
            .ok_or_else(|| "invalid board notes storage key".to_string())?;
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).map_err(|err| err.to_string())?;
        }
        let filtered: Vec<&BoardNote> = notes
            .iter()
            .filter(|n| n.project_key == storage_key)
            .collect();
        let bytes = serde_json::to_vec(&filtered).map_err(|err| err.to_string())?;
        selt_shared::durable_write::durable_atomic_write(&path, &bytes)
            .map_err(|err| err.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_note(
        id: &str,
        project_key: &str,
        topic: &str,
        body: &str,
        updated_at_ms: u64,
    ) -> BoardNote {
        BoardNote {
            id: id.to_string(),
            project_key: project_key.to_string(),
            topic: topic.to_string(),
            body: body.to_string(),
            kind: None,
            revision: 1,
            author_terminal_id: Some("term-1".to_string()),
            author_session_id: Some("sess-1".to_string()),
            author_title: Some("Backend worker".to_string()),
            updated_at_ms,
        }
    }

    fn sample_task(text: &str, paths: &[&str]) -> PlanTask {
        PlanTask {
            text: text.to_string(),
            paths: paths.iter().map(|p| (*p).to_string()).collect(),
            state: PlanTaskState::Active,
            model: None,
            worker_id: None,
            claimed: None,
            candidate: None,
            source: None,
            dispatch_result: None,
            owner_terminal_id: None,
            owner_session_id: None,
            reviewer_terminal_id: None,
            blocked_reason: None,
        }
    }

    #[test]
    fn normalize_board_topic_defaults_and_sanitizes() {
        assert_eq!(normalize_board_topic(None).unwrap(), "general");
        assert_eq!(normalize_board_topic(Some("")).unwrap(), "general");
        assert_eq!(
            normalize_board_topic(Some("  \t\n\x07 ")).unwrap(),
            "general"
        );
        assert_eq!(normalize_board_topic(Some("GENERAL")).unwrap(), "general");
        assert_eq!(
            normalize_board_topic(Some("  GeNeRaL  ")).unwrap(),
            "general"
        );
        assert!(
            normalize_board_topic(Some("api\0v2"))
                .unwrap_err()
                .contains("NUL")
        );
        assert_eq!(
            normalize_board_topic(Some("  API\tcontract\n v2  ")).unwrap(),
            "API contract v2"
        );
        let at_limit = "a".repeat(MAX_BOARD_NOTE_TOPIC_CHARS);
        assert_eq!(normalize_board_topic(Some(&at_limit)).unwrap(), at_limit);
        let over_limit = "a".repeat(MAX_BOARD_NOTE_TOPIC_CHARS + 1);
        assert!(normalize_board_topic(Some(&over_limit)).is_err());
    }

    #[test]
    fn parse_human_board_note_input_handles_urls_delimiters_and_plain_text() {
        assert_eq!(
            parse_human_board_note_input("https://example.com/a | b"),
            (None, "https://example.com/a | b")
        );
        assert_eq!(
            parse_human_board_note_input("HTTP://example.com: note"),
            (None, "HTTP://example.com: note")
        );
        assert_eq!(
            parse_human_board_note_input("ws://localhost:8080/ws | live"),
            (None, "ws://localhost:8080/ws | live")
        );
        assert_eq!(
            parse_human_board_note_input("wss://example.com/ws: live"),
            (None, "wss://example.com/ws: live")
        );
        assert_eq!(
            parse_human_board_note_input("file:///tmp/notes.md: draft"),
            (None, "file:///tmp/notes.md: draft")
        );
        assert_eq!(
            parse_human_board_note_input("  api | use snake_case  "),
            (Some("api"), "use snake_case")
        );
        assert_eq!(
            parse_human_board_note_input("api: use snake_case"),
            (Some("api"), "use snake_case")
        );
        assert_eq!(
            parse_human_board_note_input("contract:POST /api/signup: returns { userId }"),
            (Some("contract:POST /api/signup"), "returns { userId }")
        );
        assert_eq!(
            parse_human_board_note_input("see https://example.com: details"),
            (None, "see https://example.com: details")
        );
        assert_eq!(
            parse_human_board_note_input("just a plain note"),
            (None, "just a plain note")
        );
    }

    #[test]
    fn upsert_board_note_validates_body() {
        let mut notes = Vec::new();
        assert!(
            upsert_board_note(&mut notes, sample_note("n1", "p1", "api", "a\0b", 1), None)
                .unwrap_err()
                .to_string()
                .contains("NUL")
        );
        assert!(
            upsert_board_note(
                &mut notes,
                sample_note("n2", "p1", "api", "   \n\t ", 2),
                None
            )
            .unwrap_err()
            .to_string()
            .contains("empty")
        );
        let too_long = "x".repeat(MAX_BOARD_NOTE_BODY_CHARS + 1);
        assert!(
            upsert_board_note(
                &mut notes,
                sample_note("n3", "p1", "api", &too_long, 3),
                None
            )
            .is_err()
        );
        assert!(notes.is_empty());
    }

    #[test]
    fn upsert_board_note_replaces_named_topic_preserving_id_and_moves_to_end() {
        let mut notes = Vec::new();
        let (first, first_changed) = upsert_board_note(
            &mut notes,
            sample_note("n1", "p1", "Schema", " v1 ", 10),
            None,
        )
        .unwrap();
        assert!(first_changed);
        assert_eq!(first.id, "n1");
        assert_eq!(first.revision, 1);
        let (_, second_changed) = upsert_board_note(
            &mut notes,
            sample_note("n2", "p1", "Routes", "GET /items", 20),
            None,
        )
        .unwrap();
        assert!(second_changed);
        let (updated, updated_changed) = upsert_board_note(
            &mut notes,
            sample_note("n3", "p1", "schema", "v2", 30),
            None,
        )
        .unwrap();

        assert!(updated_changed);
        assert_eq!(updated.id, "n1");
        assert_eq!(updated.body, "v2");
        assert_eq!(updated.revision, 2);
        assert_eq!(notes.len(), 2);
        assert_eq!(notes[0].id, "n2");
        assert_eq!(notes[1].id, "n1");
        assert_eq!(notes[1].topic, "schema");
        assert_eq!(notes[1].body, "v2");
    }

    #[test]
    fn upsert_board_note_dedups_unchanged_named_topic_without_reordering() {
        let mut notes = Vec::new();
        upsert_board_note(
            &mut notes,
            sample_note("n1", "p1", "Schema", "v1", 10),
            None,
        )
        .unwrap();
        upsert_board_note(
            &mut notes,
            sample_note("n2", "p1", "Routes", "GET /items", 20),
            None,
        )
        .unwrap();

        let (dup, changed) = upsert_board_note(
            &mut notes,
            sample_note("n3", "p1", "schema", " v1 ", 30),
            None,
        )
        .unwrap();

        assert!(!changed);
        assert_eq!(dup.id, "n1");
        assert_eq!(dup.topic, "Schema");
        assert_eq!(dup.body, "v1");
        assert_eq!(dup.updated_at_ms, 10);
        assert_eq!(notes.len(), 2);
        assert_eq!(notes[0].id, "n1");
        assert_eq!(notes[1].id, "n2");
    }

    #[test]
    fn upsert_board_note_dedups_consecutive_general_note_from_same_author() {
        let mut notes = Vec::new();
        let (n1, c1) = upsert_board_note(
            &mut notes,
            sample_note("n1", "p1", "general", "hello", 1),
            None,
        )
        .unwrap();
        assert!(c1);
        assert_eq!(n1.id, "n1");

        let (dup, c2) = upsert_board_note(
            &mut notes,
            sample_note("n2", "p1", "GENERAL", " hello ", 2),
            None,
        )
        .unwrap();
        assert!(!c2);
        assert_eq!(dup.id, "n1");
        assert_eq!(notes.len(), 1);

        let mut other_author = sample_note("n3", "p1", "general", "hello", 3);
        other_author.author_terminal_id = Some("term-2".to_string());
        let (n3, c3) = upsert_board_note(&mut notes, other_author, None).unwrap();
        assert!(c3);
        assert_eq!(n3.id, "n3");
        assert_eq!(notes.len(), 2);

        let (n4, c4) = upsert_board_note(
            &mut notes,
            sample_note("n4", "p1", "general", "hello", 4),
            None,
        )
        .unwrap();
        assert!(c4);
        assert_eq!(n4.id, "n4");
        assert_eq!(notes.len(), 3);
    }

    #[test]
    fn upsert_board_note_appends_general_and_isolates_projects() {
        let mut notes = Vec::new();
        upsert_board_note(
            &mut notes,
            sample_note("n1", "p1", "general", "first", 1),
            None,
        )
        .unwrap();
        upsert_board_note(
            &mut notes,
            sample_note("n2", "p1", "GENERAL", "second", 2),
            None,
        )
        .unwrap();
        upsert_board_note(
            &mut notes,
            sample_note("n3", "p1", "api", "p1 api", 3),
            None,
        )
        .unwrap();
        upsert_board_note(
            &mut notes,
            sample_note("n4", "p2", "api", "p2 api", 4),
            None,
        )
        .unwrap();

        assert_eq!(notes.len(), 4);
        assert_eq!(notes[0].id, "n1");
        assert_eq!(notes[1].id, "n2");
        assert_eq!(notes[2].id, "n3");
        assert_eq!(notes[3].id, "n4");
    }

    #[test]
    fn upsert_board_note_enforces_per_project_cap() {
        let mut notes = Vec::new();
        upsert_board_note(
            &mut notes,
            sample_note("other", "p2", "api", "keep me", 0),
            None,
        )
        .unwrap();
        for i in 0..(MAX_BOARD_NOTES + 3) {
            upsert_board_note(
                &mut notes,
                sample_note(
                    &format!("p1-{i}"),
                    "p1",
                    "general",
                    &format!("note {i}"),
                    i as u64,
                ),
                None,
            )
            .unwrap();
        }
        assert_eq!(notes.iter().filter(|n| n.project_key == "p2").count(), 1);
        let p1_notes: Vec<&BoardNote> = notes.iter().filter(|n| n.project_key == "p1").collect();
        assert_eq!(p1_notes.len(), MAX_BOARD_NOTES);
        assert_eq!(p1_notes[0].id, "p1-3");
        assert_eq!(
            p1_notes[MAX_BOARD_NOTES - 1].id,
            format!("p1-{}", MAX_BOARD_NOTES + 2)
        );
    }

    #[test]
    fn format_board_peers_context_returns_none_when_empty_or_excluded() {
        let sessions = vec![
            BoardSessionEntry {
                terminal_id: "term-self".to_string(),
                project_key: "p1".to_string(),
                session_id: Some("sess-self".to_string()),
                title: "Self".to_string(),
                parent_terminal_id: None,
                task_text: Some("My task".to_string()),
                paths: vec!["a.rs".to_string()],
                status: BoardSessionStatus::Working,
                messageable: true,
            },
            BoardSessionEntry {
                terminal_id: "term-unmessageable".to_string(),
                project_key: "p1".to_string(),
                session_id: None,
                title: "Readonly".to_string(),
                parent_terminal_id: None,
                task_text: None,
                paths: vec![],
                status: BoardSessionStatus::Working,
                messageable: false,
            },
            BoardSessionEntry {
                terminal_id: "term-done".to_string(),
                project_key: "p1".to_string(),
                session_id: None,
                title: "Finished".to_string(),
                parent_terminal_id: None,
                task_text: None,
                paths: vec![],
                status: BoardSessionStatus::Done,
                messageable: true,
            },
            BoardSessionEntry {
                terminal_id: "term-other-proj".to_string(),
                project_key: "p2".to_string(),
                session_id: None,
                title: "Other".to_string(),
                parent_terminal_id: None,
                task_text: None,
                paths: vec![],
                status: BoardSessionStatus::Working,
                messageable: true,
            },
        ];
        assert!(format_board_peers_context(&sessions, &[], &[], "p1", Some("term-self")).is_none());
    }

    #[test]
    fn format_board_peers_context_includes_siblings_tasks_and_last_10_notes() {
        let sessions = vec![
            BoardSessionEntry {
                terminal_id: "term-2".to_string(),
                project_key: "p1".to_string(),
                session_id: Some("sess-2".to_string()),
                title: "UI worker".to_string(),
                parent_terminal_id: Some("term-0".to_string()),
                task_text: Some("Build\nheader".to_string()),
                paths: vec!["apps/selt/src/ui.rs".to_string()],
                status: BoardSessionStatus::Working,
                messageable: true,
            },
            BoardSessionEntry {
                terminal_id: "term-muted".to_string(),
                project_key: "p1".to_string(),
                session_id: None,
                title: "Muted worker".to_string(),
                parent_terminal_id: None,
                task_text: None,
                paths: vec![],
                status: BoardSessionStatus::Working,
                messageable: false,
            },
        ];
        let mut notes = Vec::new();
        for i in 0..12 {
            let body = if i == 11 {
                "b".repeat(350)
            } else {
                format!("msg\n{i}")
            };
            notes.push(sample_note(
                &format!("n{i}"),
                "p1",
                "general",
                &body,
                i as u64,
            ));
        }
        let mut done_task = sample_task("Already done", &["done.rs"]);
        done_task.state = PlanTaskState::Done;
        let mut tasks = vec![done_task];
        for i in 0..12 {
            let mut task = sample_task(&format!("Open task {i}"), &[]);
            task.state = if i == 0 {
                PlanTaskState::Active
            } else {
                PlanTaskState::Pending
            };
            tasks.push(task);
        }

        let ctx =
            format_board_peers_context(&sessions, &notes, &tasks, "p1", Some("term-1")).unwrap();
        assert!(ctx.starts_with("### Plan Board active peers & shared contracts"));
        assert!(ctx.contains(
            "- **UI worker** (terminal=`term-2`, session=`sess-2`): Build header [paths: `apps/selt/src/ui.rs`]"
        ));
        assert!(!ctx.contains("Muted worker"));
        assert!(ctx.contains("Plan tasks:"));
        assert!(!ctx.contains("Already done"));
        assert!(ctx.contains("- [active] Open task 0"));
        assert!(ctx.contains("- [pending] Open task 9"));
        assert!(!ctx.contains("Open task 10"));
        assert!(ctx.contains("Shared notes:"));
        assert!(!ctx.contains(": msg 0\n"));
        assert!(!ctx.contains(": msg 1\n"));
        assert!(ctx.contains("- **[general]** (Backend worker): msg 2"));
        assert!(ctx.contains(&format!("{}…", "b".repeat(300))));
        assert!(ctx.contains("sessions(action=\"board_read\"|\"board_post\")"));
    }

    #[test]
    fn format_dispatch_briefing_adds_coordination_hint_for_multi_job_batch() {
        let first = sample_task("Implement parser", &["src/parser.rs"]);
        let second = sample_task("Implement lexer", &["src/lexer.rs"]);

        let single = format_dispatch_briefing("w1", &first, &[("w1".to_string(), first.clone())]);
        assert!(!single.contains("sessions(action=\"board_read\"|\"board_post\")"));

        let multi = format_dispatch_briefing(
            "w1",
            &first,
            &[
                ("w1".to_string(), first.clone()),
                ("w2".to_string(), second),
            ],
        );
        assert!(multi.contains(
            "Use sessions(action=\"board_read\"|\"board_post\") to share contracts/notes or sessions(action=\"send\") to message a sibling."
        ));
    }

    #[test]
    fn board_notes_store_round_trips_and_validates_key() {
        let dir = std::env::temp_dir().join(format!(
            "selt-plan-board-notes-test-{}",
            uuid::Uuid::new_v4()
        ));
        let store = BoardNotesStore::new(dir.clone());

        assert!(store.notes_path("").is_none());
        assert!(store.notes_path("a/b").is_none());
        assert!(store.notes_path("a\\b").is_none());
        assert!(store.notes_path("..").is_none());
        assert!(store.notes_path("bad\0key").is_none());
        assert!(store.save("../escape", &[]).is_err());

        assert!(store.load("proj-1").unwrap().is_empty());

        let notes = vec![
            sample_note("n1", "proj-1", "api", "use snake_case", 1),
            sample_note("n2", "proj-2", "api", "other project", 2),
        ];
        store.save("proj-1", &notes).unwrap();
        let loaded = store.load("proj-1").unwrap();
        assert_eq!(loaded.len(), 1);
        assert_eq!(loaded[0].id, "n1");

        let path = store.notes_path("proj-1").unwrap();
        fs::write(&path, b"{not json").unwrap();
        assert!(store.load("proj-1").unwrap_err().contains("corrupt"));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn board_notes_cas_kind_delete_and_total_bytes_eviction() {
        let mut notes = Vec::new();
        let mut n1 = sample_note("n1", "p1", "api.invoices", "v1", 1);
        n1.kind = Some(BoardNoteKind::Contract);
        let (created, changed) = upsert_board_note(&mut notes, n1, Some(0)).unwrap();
        assert!(changed);
        assert_eq!(created.revision, 1);
        assert_eq!(created.kind, Some(BoardNoteKind::Contract));

        // Non-zero expected_revision on missing topic fails.
        let missing = upsert_board_note(
            &mut notes,
            sample_note("n-miss", "p1", "missing.topic", "body", 2),
            Some(2),
        );
        assert!(matches!(missing, Err(BoardNoteUpsertError::Invalid(_))));

        // expected_revision on 'general' fails.
        let gen_cas = upsert_board_note(
            &mut notes,
            sample_note("n-gen", "p1", "general", "body", 2),
            Some(0),
        );
        assert!(matches!(gen_cas, Err(BoardNoteUpsertError::Invalid(_))));

        // CAS mismatch returns Conflict with latest note and does not mutate.
        let conflict = upsert_board_note(
            &mut notes,
            sample_note("n2", "p1", "api.invoices", "v2-stale", 2),
            Some(99),
        );
        match conflict {
            Err(BoardNoteUpsertError::Conflict {
                expected_revision,
                current,
                ..
            }) => {
                assert_eq!(expected_revision, 99);
                assert_eq!(current.revision, 1);
                assert_eq!(current.body, "v1");
            }
            other => panic!("expected conflict, got {other:?}"),
        }
        assert_eq!(notes[0].body, "v1");

        // Matching expected_revision updates and bumps revision.
        let (updated, u_changed) = upsert_board_note(
            &mut notes,
            sample_note("n3", "p1", "api.invoices", "v2", 3),
            Some(1),
        )
        .unwrap();
        assert!(u_changed);
        assert_eq!(updated.revision, 2);

        // delete_board_note refuses 'general' by topic, deletes named topic.
        assert!(delete_board_note(&mut notes, "p1", None, Some("general")).is_err());
        let deleted = delete_board_note(&mut notes, "p1", None, Some("API.INVOICES"))
            .unwrap()
            .unwrap();
        assert_eq!(deleted.id, "n1");
        assert!(notes.is_empty());

        // Total bytes cap evicts oldest notes while preserving newest.
        let big = "x".repeat(MAX_BOARD_NOTE_BODY_CHARS);
        let needed = (MAX_BOARD_NOTES_TOTAL_BYTES / MAX_BOARD_NOTE_BODY_CHARS) + 4;
        for i in 0..needed {
            upsert_board_note(
                &mut notes,
                sample_note(&format!("b-{i}"), "p1", &format!("t-{i}"), &big, i as u64),
                None,
            )
            .unwrap();
        }
        let total_bytes: usize = notes
            .iter()
            .filter(|n| n.project_key == "p1")
            .map(|n| n.topic.len() + n.body.len())
            .sum();
        assert!(total_bytes <= MAX_BOARD_NOTES_TOTAL_BYTES);
        assert_eq!(notes.last().unwrap().topic, format!("t-{}", needed - 1));
    }

    #[test]
    fn plan_task_multi_session_claim_review_reopen_blocked_and_done_lifecycle() {
        let mut tasks = vec![sample_task("Build invoice API", &["src/invoices.rs"])];
        tasks[0].state = PlanTaskState::Pending;

        // Claim by term-1 succeeds; claim by term-2 conflicts.
        let claimed = claim_plan_task(&mut tasks, 0, "term-1", Some("sess-1")).unwrap();
        assert_eq!(claimed.state, PlanTaskState::Active);
        assert_eq!(claimed.owner_terminal_id.as_deref(), Some("term-1"));
        assert!(validate_claim_plan_task(&tasks, 0, "term-2").is_err());
        assert!(dispatch_unavailable(&tasks[0]));

        // Only owner can submit review; reviewer cannot equal owner.
        assert!(submit_plan_task_review(&mut tasks, 0, "term-2", Some("term-3")).is_err());
        assert!(submit_plan_task_review(&mut tasks, 0, "term-1", Some("term-1")).is_err());
        let review = submit_plan_task_review(&mut tasks, 0, "term-1", Some("term-3")).unwrap();
        assert_eq!(review.state, PlanTaskState::Review);
        assert_eq!(review.reviewer_terminal_id.as_deref(), Some("term-3"));

        // mark_plan_progress must not clobber Review back to Active.
        assert!(!mark_plan_progress(&mut tasks, "src/invoices.rs"));
        assert_eq!(tasks[0].state, PlanTaskState::Review);

        // Reviewer reopens task -> Active.
        let reopened = complete_plan_task(
            &mut tasks,
            0,
            "term-3",
            PlanTaskCompleteOutcome::Reopen,
            None,
        )
        .unwrap();
        assert_eq!(reopened.state, PlanTaskState::Active);

        // Blocked requires non-empty reason.
        assert!(
            complete_plan_task(
                &mut tasks,
                0,
                "term-1",
                PlanTaskCompleteOutcome::Blocked,
                Some("  "),
            )
            .is_err()
        );
        let blocked = complete_plan_task(
            &mut tasks,
            0,
            "term-1",
            PlanTaskCompleteOutcome::Blocked,
            Some("waiting on auth schema"),
        )
        .unwrap();
        assert_eq!(
            blocked.blocked_reason.as_deref(),
            Some("waiting on auth schema")
        );

        // Metadata survives reload/re-parse.
        let mut reparsed = vec![sample_task("Build invoice API", &["src/invoices.rs"])];
        reparsed[0].state = PlanTaskState::Pending;
        preserve_task_collab_metadata(&mut reparsed, &tasks);
        assert_eq!(reparsed[0].state, PlanTaskState::Active);
        assert_eq!(reparsed[0].owner_terminal_id.as_deref(), Some("term-1"));
        assert_eq!(reparsed[0].reviewer_terminal_id.as_deref(), Some("term-3"));
        assert_eq!(
            reparsed[0].blocked_reason.as_deref(),
            Some("waiting on auth schema")
        );

        // Reviewer completes as Done, clearing blocked_reason.
        let done = complete_plan_task(&mut tasks, 0, "term-3", PlanTaskCompleteOutcome::Done, None)
            .unwrap();
        assert_eq!(done.state, PlanTaskState::Done);
        assert!(done.blocked_reason.is_none());
    }
}
