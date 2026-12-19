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
    if jobs.len() > 1 {
        lines.push(String::new());
        lines.push(
            "Use sessions(action=\"board_read\"|\"board_post\") to share contracts/notes or sessions(action=\"send\") to message a sibling."
                .to_string(),
        );
    }
    lines.join("\n")
}

pub const MAX_BOARD_NOTES: usize = 40;
pub const MAX_BOARD_NOTE_TOPIC_CHARS: usize = 80;
pub const MAX_BOARD_NOTE_BODY_CHARS: usize = 4_000;
pub const MAX_BOARD_SESSION_PATHS: usize = 12;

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
) -> Result<(BoardNote, bool), String> {
    if note.body.contains('\0') {
        return Err("board note body must not contain NUL bytes".to_string());
    }
    let trimmed = note.body.trim();
    if trimmed.is_empty() {
        return Err("board note body must not be empty".to_string());
    }
    if trimmed.chars().count() > MAX_BOARD_NOTE_BODY_CHARS {
        return Err(format!(
            "board note body exceeds {MAX_BOARD_NOTE_BODY_CHARS} characters"
        ));
    }
    note.body = trimmed.to_string();
    note.topic = normalize_board_topic(Some(&note.topic))?;

    if !note.topic.eq_ignore_ascii_case("general") {
        if let Some(idx) = notes.iter().position(|existing| {
            existing.project_key == note.project_key
                && existing.topic.eq_ignore_ascii_case(&note.topic)
        }) {
            if notes[idx].body == note.body {
                return Ok((notes[idx].clone(), false));
            }
            let existing = notes.remove(idx);
            note.id = existing.id;
        }
    } else if let Some(last) = notes
        .iter()
        .rev()
        .find(|existing| existing.project_key == note.project_key)
        && last.topic.eq_ignore_ascii_case("general")
        && last.author_terminal_id == note.author_terminal_id
        && last.body == note.body
    {
        return Ok((last.clone(), false));
    }

    let stored_project_key = note.project_key.clone();
    let stored = note.clone();
    notes.push(note);

    while notes
        .iter()
        .filter(|entry| entry.project_key == stored_project_key)
        .count()
        > MAX_BOARD_NOTES
    {
        if let Some(oldest_idx) = notes
            .iter()
            .position(|entry| entry.project_key == stored_project_key)
        {
            notes.remove(oldest_idx);
        } else {
            break;
        }
    }

    Ok((stored, true))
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
                PlanTaskState::Done => "done",
            };
            lines.push(format!("- [{state_label}] {collapsed_text}"));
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
            lines.push(format!("- **[{}]** ({author}): {preview}", note.topic));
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

    pub fn load(&self, storage_key: &str) -> Vec<BoardNote> {
        let Some(path) = self.notes_path(storage_key) else {
            return Vec::new();
        };
        selt_shared::durable_write::reap_write_temps(&path);
        let Ok(meta) = fs::metadata(&path) else {
            return Vec::new();
        };
        if !meta.is_file() || meta.len() > MAX_BOARD_NOTES_FILE_BYTES {
            return Vec::new();
        }
        let Ok(bytes) = fs::read(&path) else {
            return Vec::new();
        };
        let Ok(parsed) = serde_json::from_slice::<Vec<BoardNote>>(&bytes) else {
            return Vec::new();
        };
        let mut filtered: Vec<BoardNote> = parsed
            .into_iter()
            .filter(|n| n.project_key == storage_key)
            .collect();
        if filtered.len() > MAX_BOARD_NOTES {
            let drain_count = filtered.len() - MAX_BOARD_NOTES;
            filtered.drain(0..drain_count);
        }
        filtered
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
            upsert_board_note(&mut notes, sample_note("n1", "p1", "api", "a\0b", 1))
                .unwrap_err()
                .contains("NUL")
        );
        assert!(
            upsert_board_note(&mut notes, sample_note("n2", "p1", "api", "   \n\t ", 2))
                .unwrap_err()
                .contains("empty")
        );
        let too_long = "x".repeat(MAX_BOARD_NOTE_BODY_CHARS + 1);
        assert!(
            upsert_board_note(&mut notes, sample_note("n3", "p1", "api", &too_long, 3)).is_err()
        );
        assert!(notes.is_empty());
    }

    #[test]
    fn upsert_board_note_replaces_named_topic_preserving_id_and_moves_to_end() {
        let mut notes = Vec::new();
        let (first, first_changed) =
            upsert_board_note(&mut notes, sample_note("n1", "p1", "Schema", " v1 ", 10)).unwrap();
        assert!(first_changed);
        assert_eq!(first.id, "n1");
        let (_, second_changed) = upsert_board_note(
            &mut notes,
            sample_note("n2", "p1", "Routes", "GET /items", 20),
        )
        .unwrap();
        assert!(second_changed);
        let (updated, updated_changed) =
            upsert_board_note(&mut notes, sample_note("n3", "p1", "schema", "v2", 30)).unwrap();

        assert!(updated_changed);
        assert_eq!(updated.id, "n1");
        assert_eq!(updated.body, "v2");
        assert_eq!(notes.len(), 2);
        assert_eq!(notes[0].id, "n2");
        assert_eq!(notes[1].id, "n1");
        assert_eq!(notes[1].topic, "schema");
        assert_eq!(notes[1].body, "v2");
    }

    #[test]
    fn upsert_board_note_dedups_unchanged_named_topic_without_reordering() {
        let mut notes = Vec::new();
        upsert_board_note(&mut notes, sample_note("n1", "p1", "Schema", "v1", 10)).unwrap();
        upsert_board_note(
            &mut notes,
            sample_note("n2", "p1", "Routes", "GET /items", 20),
        )
        .unwrap();

        let (dup, changed) =
            upsert_board_note(&mut notes, sample_note("n3", "p1", "schema", " v1 ", 30)).unwrap();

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
        let (n1, c1) =
            upsert_board_note(&mut notes, sample_note("n1", "p1", "general", "hello", 1)).unwrap();
        assert!(c1);
        assert_eq!(n1.id, "n1");

        let (dup, c2) =
            upsert_board_note(&mut notes, sample_note("n2", "p1", "GENERAL", " hello ", 2))
                .unwrap();
        assert!(!c2);
        assert_eq!(dup.id, "n1");
        assert_eq!(notes.len(), 1);

        let mut other_author = sample_note("n3", "p1", "general", "hello", 3);
        other_author.author_terminal_id = Some("term-2".to_string());
        let (n3, c3) = upsert_board_note(&mut notes, other_author).unwrap();
        assert!(c3);
        assert_eq!(n3.id, "n3");
        assert_eq!(notes.len(), 2);

        let (n4, c4) =
            upsert_board_note(&mut notes, sample_note("n4", "p1", "general", "hello", 4)).unwrap();
        assert!(c4);
        assert_eq!(n4.id, "n4");
        assert_eq!(notes.len(), 3);
    }

    #[test]
    fn upsert_board_note_appends_general_and_isolates_projects() {
        let mut notes = Vec::new();
        upsert_board_note(&mut notes, sample_note("n1", "p1", "general", "first", 1)).unwrap();
        upsert_board_note(&mut notes, sample_note("n2", "p1", "GENERAL", "second", 2)).unwrap();
        upsert_board_note(&mut notes, sample_note("n3", "p1", "api", "p1 api", 3)).unwrap();
        upsert_board_note(&mut notes, sample_note("n4", "p2", "api", "p2 api", 4)).unwrap();

        assert_eq!(notes.len(), 4);
        assert_eq!(notes[0].id, "n1");
        assert_eq!(notes[1].id, "n2");
        assert_eq!(notes[2].id, "n3");
        assert_eq!(notes[3].id, "n4");
    }

    #[test]
    fn upsert_board_note_enforces_per_project_cap() {
        let mut notes = Vec::new();
        upsert_board_note(&mut notes, sample_note("other", "p2", "api", "keep me", 0)).unwrap();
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

        assert!(store.load("proj-1").is_empty());

        let notes = vec![
            sample_note("n1", "proj-1", "api", "use snake_case", 1),
            sample_note("n2", "proj-2", "api", "other project", 2),
        ];
        store.save("proj-1", &notes).unwrap();
        let loaded = store.load("proj-1");
        assert_eq!(loaded.len(), 1);
        assert_eq!(loaded[0].id, "n1");

        let path = store.notes_path("proj-1").unwrap();
        fs::write(&path, b"{not json").unwrap();
        assert!(store.load("proj-1").is_empty());

        let _ = fs::remove_dir_all(&dir);
    }
}
