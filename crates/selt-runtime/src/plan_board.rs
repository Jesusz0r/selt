//! Plan Board task extraction, file claims, dispatch picker, and progress updates
//! (`v0.1.80:electron/plan-board.ts`).

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::Path;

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
        if task.state == PlanTaskState::Done || task.candidate.is_some() {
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
        if task.state == PlanTaskState::Done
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
    task.worker_id.is_some() || task.state != PlanTaskState::Pending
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
    lines.join("\n")
}
