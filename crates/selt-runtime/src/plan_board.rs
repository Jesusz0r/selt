//! Plan Board task extraction, file claims, dispatch picker, and progress updates
//! (`v0.1.80:electron/plan-board.ts`).

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

use regex::Regex;
use selt_shared::plan_task::plan_list_entries;
pub use selt_shared::plan_task::{
    MAX_BOARD_NOTE_BODY_CHARS, MAX_BOARD_NOTE_TOPIC_CHARS, MAX_TASK_INVARIANT_CHARS,
    MAX_TASK_INVARIANTS,
};
use selt_shared::subagent_wire::subagent_paths_overlap;
use serde::{Deserialize, Serialize};

pub const MAX_PLAN_TASKS: usize = 20;
pub const MAX_PATHS_PER_TASK: usize = 12;
pub const MAX_PLAN_TASK_TEXT: usize = 1_200;
pub const MAX_TASK_ID_CHARS: usize = 32;
pub const MAX_TASK_DEPS: usize = 8;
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

fn is_zero_u32(v: &u32) -> bool {
    *v == 0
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
    pub reviewer_target: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reviewer_model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub blocked_reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub depends_on: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub invariants: Vec<String>,
    #[serde(default, skip_serializing_if = "is_zero_u32")]
    pub review_round: u32,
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

pub const MAX_REVIEWER_MODEL_CHARS: usize = 128;

/// Normalize a Plan Board runtime/CLI target (`agent`, `claude`, `codex`, `grok`, `gemini`, `muse`).
pub fn normalize_runtime_target(raw: &str) -> Result<String, String> {
    if raw.contains('\0') {
        return Err("target must not contain NUL bytes".to_string());
    }
    let norm = raw.trim().to_ascii_lowercase();
    if norm.is_empty() {
        return Err("target must not be empty".to_string());
    }
    match norm.as_str() {
        "agent" | "selt" | "core" => Ok("agent".to_string()),
        "gemini" | "agy" => Ok("gemini".to_string()),
        "claude" | "codex" | "grok" | "muse" => Ok(norm),
        _ => Err(format!(
            "unsupported target '{norm}' (expected one of: agent, claude, codex, grok, gemini, agy, muse)"
        )),
    }
}

pub fn normalize_reviewer_model(raw: &str) -> Result<String, String> {
    if raw.contains('\0') {
        return Err("reviewer_model must not contain NUL bytes".to_string());
    }
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("reviewer_model must not be empty".to_string());
    }
    if trimmed.len() > MAX_REVIEWER_MODEL_CHARS
        || trimmed.starts_with('-')
        || !trimmed
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | ':' | '/' | '-'))
    {
        return Err(format!(
            "reviewer_model must be 1..={MAX_REVIEWER_MODEL_CHARS} safe CLI characters ([A-Za-z0-9._:/-], not starting with '-')"
        ));
    }
    Ok(trimmed.to_string())
}

fn reviewer_marker_re() -> &'static Regex {
    static RE: std::sync::OnceLock<Regex> = std::sync::OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?i)@reviewer\s+(\S+)").expect("valid regex"))
}

pub fn strip_plan_task_reviewer_marker(body: &str) -> String {
    reviewer_marker_re()
        .replace_all(body, " ")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

/// Parse an inline `@reviewer <target>[/<model>]` marker from a PLAN.md task line,
/// e.g. `@reviewer claude`, `@reviewer claude/claude-opus-4-6`, or `@reviewer agent/openai/gpt-5.4`.
pub fn parse_plan_reviewer_marker(text: &str) -> (Option<String>, Option<String>) {
    let Some(raw) = reviewer_marker_re()
        .captures(text)
        .and_then(|c| c.get(1))
        .map(|m| m.as_str().trim())
    else {
        return (None, None);
    };
    let raw = raw.trim_end_matches([',', ';', '.', ')', ']', '`', '"', '\'']);
    if raw.is_empty() {
        return (None, None);
    }
    if let Some((target_raw, model_raw)) = raw.split_once('/') {
        let Ok(target) = normalize_runtime_target(target_raw) else {
            return (None, None);
        };
        let model = normalize_reviewer_model(model_raw).ok();
        (Some(target), model)
    } else {
        let Ok(target) = normalize_runtime_target(raw) else {
            return (None, None);
        };
        (Some(target), None)
    }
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

const CONVENTIONAL_ROOT_DIRS: &[&str] = &[
    "src", "crates", "apps", "packages", "tests", "test", "docs", "scripts", "lib", "bin", "cmd",
    "pkg", "internal", "web", "api", "client", "server", "config", "public", "assets", ".github",
    ".agents",
];

fn has_file_extension(token: &str) -> bool {
    let leaf = token.rsplit('/').next().unwrap_or(token);
    if let Some((stem, ext)) = leaf.rsplit_once('.') {
        !stem.is_empty()
            && !ext.is_empty()
            && ext.len() <= 5
            && ext.as_bytes()[0].is_ascii_alphabetic()
            && ext.bytes().all(|b| b.is_ascii_alphanumeric())
    } else {
        false
    }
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
    if token.ends_with(':') {
        return false;
    }
    if has_file_extension(token) {
        return !token.starts_with('.') || token.contains('/');
    }
    if token.contains('/') {
        let segments: Vec<&str> = token.split('/').collect();
        if segments.iter().any(|s| s.is_empty()) {
            return false;
        }
        if token.starts_with("./") || token.starts_with("../") {
            return true;
        }
        let first = segments[0];
        return CONVENTIONAL_ROOT_DIRS.contains(&first);
    }
    false
}

pub fn normalize_task_id(raw: &str) -> Result<String, String> {
    let norm = raw.trim().to_ascii_lowercase();
    if norm.is_empty() {
        return Err("plan task id must not be empty".to_string());
    }
    if norm.contains('\0') {
        return Err("plan task id must not contain NUL bytes".to_string());
    }
    if norm.chars().count() > MAX_TASK_ID_CHARS {
        return Err(format!(
            "plan task id exceeds {MAX_TASK_ID_CHARS} characters"
        ));
    }
    if !norm
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    {
        return Err(format!(
            "plan task id '{norm}' must contain only ASCII letters, digits, '-', or '_'"
        ));
    }
    Ok(norm)
}

fn dag_marker_strip_re() -> &'static Regex {
    static RE: std::sync::OnceLock<Regex> = std::sync::OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?i)\[(?:id|after):[^\]]*\]").expect("valid regex"))
}

fn dag_id_re() -> &'static Regex {
    static RE: std::sync::OnceLock<Regex> = std::sync::OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?i)\[id:([^\]]+)\]").expect("valid regex"))
}

fn dag_after_re() -> &'static Regex {
    static RE: std::sync::OnceLock<Regex> = std::sync::OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?i)\[after:([^\]]+)\]").expect("valid regex"))
}

pub fn strip_plan_task_dag_markers(body: &str) -> String {
    dag_marker_strip_re()
        .replace_all(body, " ")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

fn parse_task_dag_markers(body: &str) -> (String, Option<String>, Vec<String>) {
    let id = dag_id_re()
        .captures(body)
        .and_then(|cap| cap.get(1))
        .and_then(|m| normalize_task_id(m.as_str()).ok());

    let mut seen_deps = BTreeSet::new();
    let mut depends_on = Vec::new();
    for cap in dag_after_re().captures_iter(body) {
        if let Some(m) = cap.get(1) {
            for part in m.as_str().split(',') {
                if depends_on.len() >= MAX_TASK_DEPS {
                    break;
                }
                if let Ok(dep) = normalize_task_id(part)
                    && seen_deps.insert(dep.clone())
                {
                    depends_on.push(dep);
                }
            }
        }
    }

    let clean_text = strip_plan_task_dag_markers(body);
    (clean_text, id, depends_on)
}

pub fn format_plan_task_markdown_body(task: &PlanTask) -> String {
    let mut out = task.text.trim().to_string();
    if let Some(rtgt) = task
        .reviewer_target
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        && parse_plan_reviewer_marker(&out).0.is_none()
    {
        if let Some(rmod) = task
            .reviewer_model
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            out.push_str(&format!(" @reviewer {rtgt}/{rmod}"));
        } else {
            out.push_str(&format!(" @reviewer {rtgt}"));
        }
    }
    if let Some(id) = task.id.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        out.push_str(&format!(" [id:{id}]"));
    }
    if !task.depends_on.is_empty() {
        out.push_str(&format!(" [after:{}]", task.depends_on.join(",")));
    }
    out
}

pub fn extract_task_paths(body: &str, cwd: Option<&Path>) -> Vec<String> {
    static MARKER_RE: std::sync::OnceLock<Regex> = std::sync::OnceLock::new();
    let without_dag = dag_marker_strip_re().replace_all(body, " ");
    let re = MARKER_RE
        .get_or_init(|| Regex::new(r"(?i)@(?:model|reviewer)\s+\S+").expect("valid regex"));
    let stripped = re.replace_all(&without_dag, " ");
    let mut seen = BTreeSet::new();
    let mut out = Vec::new();
    for tok in stripped.split_whitespace() {
        let clean = clean_plan_path_token(tok, cwd);
        if !looks_like_path(&clean) {
            continue;
        }
        if let Some(root) = cwd
            && clean.contains('/')
            && !has_file_extension(&clean)
        {
            let first = clean.split('/').next().unwrap_or("");
            let exists_on_disk = root.join(&clean).exists();
            let root_dir_exists =
                !first.is_empty() && first != "." && first != ".." && root.join(first).is_dir();
            if !exists_on_disk && !root_dir_exists {
                continue;
            }
        }
        if seen.insert(clean.clone()) {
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
        let (reviewer_target, reviewer_model) = parse_plan_reviewer_marker(&entry.body);
        let paths = extract_task_paths(&entry.body, cwd);
        let (clean_text, id, depends_on) = parse_task_dag_markers(&entry.body);
        tasks.push(PlanTask {
            text: clean_text,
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
            reviewer_target,
            reviewer_model,
            blocked_reason: None,
            id,
            depends_on,
            invariants: Vec::new(),
            review_round: 0,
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
    task.owner_terminal_id = None;
    task.owner_session_id = None;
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

pub fn resolve_plan_task_selector(
    tasks: &[PlanTask],
    task_index: Option<usize>,
    task_id: Option<&str>,
    task_text: Option<&str>,
) -> Result<usize, String> {
    if let Some(idx) = task_index {
        if idx >= tasks.len() {
            return Err(format!("plan task index {idx} is out of range"));
        }
        return Ok(idx);
    }
    if let Some(raw_id) = task_id.map(str::trim).filter(|s| !s.is_empty()) {
        let norm = normalize_task_id(raw_id)?;
        return tasks
            .iter()
            .position(|t| {
                t.id.as_deref()
                    .is_some_and(|id| id.eq_ignore_ascii_case(&norm))
            })
            .ok_or_else(|| format!("plan task id '{norm}' is not on the plan board"));
    }
    if let Some(text) = task_text.map(str::trim).filter(|s| !s.is_empty()) {
        return tasks
            .iter()
            .position(|t| t.text.trim() == text)
            .ok_or_else(|| "that task is not on the plan board".to_string());
    }
    Err("provide task_index, task_id, or task_text".to_string())
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NewPlanTaskSpec {
    pub text: String,
    #[serde(default)]
    pub id: Option<String>,
    #[serde(default)]
    pub paths: Vec<String>,
    #[serde(default)]
    pub depends_on: Vec<String>,
    #[serde(default)]
    pub invariants: Vec<String>,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub reviewer_target: Option<String>,
    #[serde(default)]
    pub reviewer_model: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PlanTaskBlocker {
    pub task_index: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub task_id: Option<String>,
    pub task_text: String,
    pub blocked_by_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub blocked_by_index: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner_terminal_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner_session_id: Option<String>,
}

pub fn validate_plan_dag(tasks: &[PlanTask]) -> Result<(), String> {
    let mut id_to_idx: BTreeMap<String, usize> = BTreeMap::new();
    for (idx, task) in tasks.iter().enumerate() {
        if let Some(raw_id) = task.id.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            let norm = raw_id.to_ascii_lowercase();
            if id_to_idx.insert(norm.clone(), idx).is_some() {
                return Err(format!("duplicate plan task id '{norm}'"));
            }
        }
    }

    let n = tasks.len();
    let mut indegree = vec![0usize; n];
    let mut dependents: Vec<Vec<usize>> = vec![Vec::new(); n];

    for (idx, task) in tasks.iter().enumerate() {
        let mut seen_edges = BTreeSet::new();
        for dep in &task.depends_on {
            let dep_norm = dep.trim().to_ascii_lowercase();
            let Some(&dep_idx) = id_to_idx.get(&dep_norm) else {
                return Err(format!("plan task depends on unknown id '{dep}'"));
            };
            if dep_idx == idx {
                return Err(format!("plan task '{dep_norm}' cannot depend on itself"));
            }
            if seen_edges.insert(dep_idx) {
                dependents[dep_idx].push(idx);
                indegree[idx] += 1;
            }
        }
    }

    let mut queue: std::collections::VecDeque<usize> = indegree
        .iter()
        .enumerate()
        .filter_map(|(idx, &deg)| (deg == 0).then_some(idx))
        .collect();
    let mut visited = 0usize;
    while let Some(u) = queue.pop_front() {
        visited += 1;
        for &v in &dependents[u] {
            indegree[v] -= 1;
            if indegree[v] == 0 {
                queue.push_back(v);
            }
        }
    }

    if visited < n {
        let cycle_idx = indegree.iter().position(|&d| d > 0).unwrap_or(0);
        let label = tasks[cycle_idx]
            .id
            .clone()
            .unwrap_or_else(|| format!("#{cycle_idx}"));
        return Err(format!(
            "plan task dependency cycle detected involving '{label}'"
        ));
    }

    Ok(())
}

pub fn task_dependencies_satisfied(tasks: &[PlanTask], idx: usize) -> bool {
    let Some(task) = tasks.get(idx) else {
        return false;
    };
    task.depends_on.iter().all(|dep| {
        tasks.iter().any(|t| {
            t.id.as_deref()
                .is_some_and(|id| id.eq_ignore_ascii_case(dep))
                && t.state == PlanTaskState::Done
        })
    })
}

pub fn compute_dag_parallel_width(tasks: &[PlanTask]) -> usize {
    let mut id_to_idx: BTreeMap<String, usize> = BTreeMap::new();
    for (idx, task) in tasks.iter().enumerate() {
        if let Some(raw_id) = task.id.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            id_to_idx.entry(raw_id.to_ascii_lowercase()).or_insert(idx);
        }
    }

    let mut memo: Vec<Option<usize>> = vec![None; tasks.len()];
    let mut visiting = vec![false; tasks.len()];

    fn wave_of(
        idx: usize,
        tasks: &[PlanTask],
        id_to_idx: &BTreeMap<String, usize>,
        memo: &mut [Option<usize>],
        visiting: &mut [bool],
    ) -> usize {
        if let Some(w) = memo[idx] {
            return w;
        }
        if visiting[idx] {
            return 0;
        }
        visiting[idx] = true;
        let mut max_dep_wave: Option<usize> = None;
        for dep in &tasks[idx].depends_on {
            let dep_norm = dep.trim().to_ascii_lowercase();
            let Some(&dep_idx) = id_to_idx.get(&dep_norm) else {
                continue;
            };
            if tasks[dep_idx].state == PlanTaskState::Done {
                continue;
            }
            let dep_wave = wave_of(dep_idx, tasks, id_to_idx, memo, visiting);
            max_dep_wave = Some(max_dep_wave.map_or(dep_wave, |cur| cur.max(dep_wave)));
        }
        visiting[idx] = false;
        let wave = max_dep_wave.map_or(0, |w| w + 1);
        memo[idx] = Some(wave);
        wave
    }

    let mut counts: BTreeMap<usize, usize> = BTreeMap::new();
    for (idx, task) in tasks.iter().enumerate() {
        if task.state == PlanTaskState::Done {
            continue;
        }
        let w = wave_of(idx, tasks, &id_to_idx, &mut memo, &mut visiting);
        *counts.entry(w).or_insert(0) += 1;
    }
    counts.into_values().max().unwrap_or(0)
}

pub fn ready_plan_task_indices(tasks: &[PlanTask]) -> Vec<usize> {
    tasks
        .iter()
        .enumerate()
        .filter(|(idx, task)| {
            task.state == PlanTaskState::Pending
                && task.worker_id.is_none()
                && task.owner_terminal_id.is_none()
                && task_dependencies_satisfied(tasks, *idx)
        })
        .map(|(idx, _)| idx)
        .collect()
}

pub fn blocking_dependencies_for_pending_tasks(tasks: &[PlanTask]) -> Vec<PlanTaskBlocker> {
    let mut out = Vec::new();
    for (idx, task) in tasks.iter().enumerate() {
        if task.state != PlanTaskState::Pending
            || task.worker_id.is_some()
            || task.owner_terminal_id.is_some()
        {
            continue;
        }
        for dep in &task.depends_on {
            let dep_found = tasks.iter().enumerate().find(|(_, t)| {
                t.id.as_deref()
                    .is_some_and(|id| id.eq_ignore_ascii_case(dep))
            });
            if let Some((_, dep_task)) = dep_found
                && dep_task.state == PlanTaskState::Done
            {
                continue;
            }
            out.push(PlanTaskBlocker {
                task_index: idx,
                task_id: task.id.clone(),
                task_text: task.text.clone(),
                blocked_by_id: dep.clone(),
                blocked_by_index: dep_found.map(|(i, _)| i),
                owner_terminal_id: dep_found.and_then(|(_, t)| t.owner_terminal_id.clone()),
                owner_session_id: dep_found.and_then(|(_, t)| t.owner_session_id.clone()),
            });
        }
    }
    out
}

pub fn add_plan_tasks(
    existing: &mut Vec<PlanTask>,
    specs: &[NewPlanTaskSpec],
    cwd: Option<&Path>,
    replace: bool,
) -> Result<Vec<usize>, String> {
    if specs.is_empty() {
        return Err("plan_add requires at least one task".to_string());
    }

    let mut candidate: Vec<PlanTask> = if replace {
        existing
            .iter()
            .filter(|t| t.source.is_some())
            .cloned()
            .collect()
    } else {
        existing.clone()
    };

    if candidate.len() + specs.len() > MAX_PLAN_TASKS {
        return Err(format!(
            "plan board exceeds maximum of {MAX_PLAN_TASKS} tasks"
        ));
    }

    let mut reserved_ids: BTreeSet<String> = candidate
        .iter()
        .filter_map(|t| t.id.as_deref().map(|s| s.trim().to_ascii_lowercase()))
        .filter(|s| !s.is_empty())
        .collect();

    struct ParsedPlanTaskSpec {
        text: String,
        id: Option<String>,
        paths: Vec<String>,
        depends_on: Vec<String>,
        invariants: Vec<String>,
        model: Option<String>,
        reviewer_target: Option<String>,
        reviewer_model: Option<String>,
    }

    let mut parsed_specs: Vec<ParsedPlanTaskSpec> = Vec::with_capacity(specs.len());

    for spec in specs {
        if spec.text.contains('\0') {
            return Err("plan task text must not contain NUL bytes".to_string());
        }
        let trimmed = spec.text.trim();
        if trimmed.is_empty() {
            return Err("plan task text must not be empty".to_string());
        }
        if trimmed.len() > MAX_PLAN_TASK_TEXT {
            return Err(format!(
                "plan task text exceeds {MAX_PLAN_TASK_TEXT} characters"
            ));
        }
        let (clean_text, inline_id, inline_deps) = parse_task_dag_markers(trimmed);
        if clean_text.is_empty() {
            return Err("plan task text must not be empty".to_string());
        }

        let explicit_id = match spec.id.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            Some(raw) => Some(normalize_task_id(raw)?),
            None => inline_id,
        };
        if let Some(ref id) = explicit_id
            && !reserved_ids.insert(id.clone())
        {
            return Err(format!("duplicate plan task id '{id}'"));
        }

        let mut seen_deps = BTreeSet::new();
        let mut deps = Vec::new();
        for raw_dep in spec
            .depends_on
            .iter()
            .map(String::as_str)
            .chain(inline_deps.iter().map(String::as_str))
        {
            if raw_dep.trim().is_empty() {
                continue;
            }
            let norm = normalize_task_id(raw_dep)?;
            if seen_deps.insert(norm.clone()) {
                if deps.len() >= MAX_TASK_DEPS {
                    return Err(format!(
                        "plan task exceeds maximum of {MAX_TASK_DEPS} dependencies"
                    ));
                }
                deps.push(norm);
            }
        }

        let mut seen_paths = BTreeSet::new();
        let mut paths = Vec::new();
        for raw_path in &spec.paths {
            if raw_path.contains('\0') {
                return Err("plan task path must not contain NUL bytes".to_string());
            }
            let clean = clean_plan_path_token(raw_path.trim(), cwd);
            if !clean.is_empty() && seen_paths.insert(clean.clone()) {
                paths.push(clean);
                if paths.len() >= MAX_PATHS_PER_TASK {
                    break;
                }
            }
        }
        // Only fall back to heuristic text extraction when the caller did not supply explicit paths.
        if paths.is_empty() {
            for extracted in extract_task_paths(trimmed, cwd) {
                if seen_paths.insert(extracted.clone()) {
                    paths.push(extracted);
                    if paths.len() >= MAX_PATHS_PER_TASK {
                        break;
                    }
                }
            }
        }

        let mut seen_invariants = BTreeSet::new();
        let mut invariants = Vec::new();
        for raw_inv in &spec.invariants {
            if raw_inv.contains('\0') {
                return Err("plan task invariant must not contain NUL bytes".to_string());
            }
            let cleaned: String = raw_inv
                .chars()
                .map(|c| if c.is_control() { ' ' } else { c })
                .collect::<String>()
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(" ");
            if cleaned.is_empty() {
                return Err("plan task invariant must not be empty".to_string());
            }
            if cleaned.chars().count() > MAX_TASK_INVARIANT_CHARS {
                return Err(format!(
                    "plan task invariant exceeds {MAX_TASK_INVARIANT_CHARS} characters"
                ));
            }
            let key = cleaned.to_ascii_lowercase();
            if seen_invariants.insert(key) {
                if invariants.len() >= MAX_TASK_INVARIANTS {
                    return Err(format!(
                        "plan task exceeds maximum of {MAX_TASK_INVARIANTS} invariants"
                    ));
                }
                invariants.push(cleaned);
            }
        }

        let model = spec
            .model
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToString::to_string)
            .or_else(|| parse_plan_model_marker(trimmed));

        let (inline_rev_target, inline_rev_model) = parse_plan_reviewer_marker(trimmed);
        let explicit_rev_target = match spec.reviewer_target.as_deref() {
            Some(raw) => {
                if raw.contains('\0') {
                    return Err("reviewer_target must not contain NUL bytes".to_string());
                }
                let t = raw.trim();
                if t.is_empty() {
                    None
                } else {
                    Some(normalize_runtime_target(t)?)
                }
            }
            None => None,
        };
        let explicit_rev_model = match spec.reviewer_model.as_deref() {
            Some(raw) => {
                if raw.contains('\0') {
                    return Err("reviewer_model must not contain NUL bytes".to_string());
                }
                let m = raw.trim();
                if m.is_empty() {
                    None
                } else {
                    Some(normalize_reviewer_model(m)?)
                }
            }
            None => None,
        };
        let (reviewer_target, reviewer_model) = match (explicit_rev_target, explicit_rev_model) {
            (Some(t), m) => (Some(t), m),
            (None, Some(m)) => (
                Some(inline_rev_target.unwrap_or_else(|| "agent".to_string())),
                Some(m),
            ),
            (None, None) => (inline_rev_target, inline_rev_model),
        };

        parsed_specs.push(ParsedPlanTaskSpec {
            text: clean_text,
            id: explicit_id,
            paths,
            depends_on: deps,
            invariants,
            model,
            reviewer_target,
            reviewer_model,
        });
    }

    let mut next_auto_num = 1usize;
    let mut added_indices = Vec::with_capacity(parsed_specs.len());
    for spec in parsed_specs {
        let ParsedPlanTaskSpec {
            text,
            id: explicit_id,
            paths,
            depends_on,
            invariants,
            model,
            reviewer_target,
            reviewer_model,
        } = spec;
        let id = match explicit_id {
            Some(id) => id,
            None => loop {
                let cand = format!("t{next_auto_num}");
                next_auto_num += 1;
                if reserved_ids.insert(cand.clone()) {
                    break cand;
                }
            },
        };
        let idx = candidate.len();
        candidate.push(PlanTask {
            text,
            paths,
            state: PlanTaskState::Pending,
            model,
            worker_id: None,
            claimed: None,
            candidate: None,
            source: None,
            dispatch_result: None,
            owner_terminal_id: None,
            owner_session_id: None,
            reviewer_terminal_id: None,
            reviewer_target,
            reviewer_model,
            blocked_reason: None,
            id: Some(id),
            depends_on,
            invariants,
            review_round: 0,
        });
        added_indices.push(idx);
    }

    validate_plan_dag(&candidate)?;
    *existing = candidate;
    Ok(added_indices)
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
    if !task_dependencies_satisfied(tasks, idx) {
        let incomplete: Vec<String> = task
            .depends_on
            .iter()
            .filter_map(|dep| {
                let dep_task = tasks.iter().find(|t| {
                    t.id.as_deref()
                        .is_some_and(|id| id.eq_ignore_ascii_case(dep))
                });
                if dep_task.is_some_and(|t| t.state == PlanTaskState::Done) {
                    return None;
                }
                match dep_task.and_then(|t| t.owner_terminal_id.as_deref()) {
                    Some(owner) => Some(format!("{dep} (owner: {owner})")),
                    None => Some(dep.clone()),
                }
            })
            .collect();
        return Err(format!(
            "plan task is blocked by incomplete dependencies: {}",
            incomplete.join(", ")
        ));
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
    if let Some(wid) = task.worker_id.as_deref()
        && task.owner_terminal_id.as_deref() != Some(caller_terminal_id)
    {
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
    let entering_review = task.state != PlanTaskState::Review || task.review_round == 0;
    task.state = PlanTaskState::Review;
    if entering_review {
        task.review_round = task.review_round.saturating_add(1);
    }
    task.worker_id = None;
    task.claimed = None;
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
            if let Some(wid) = task.worker_id.as_deref()
                && owner != Some(caller_terminal_id)
            {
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
            task.worker_id = None;
            task.claimed = None;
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
        let matched = next
            .id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .and_then(|next_id| {
                previous.iter().enumerate().find(|(i, p)| {
                    !used[*i]
                        && p.id
                            .as_deref()
                            .is_some_and(|prev_id| prev_id.eq_ignore_ascii_case(next_id))
                })
            })
            .or_else(|| {
                let needle = next.text.trim();
                previous
                    .iter()
                    .enumerate()
                    .find(|(i, p)| !used[*i] && p.text.trim() == needle)
            });
        let Some((prev_idx, prev)) = matched else {
            continue;
        };
        used[prev_idx] = true;
        if next.id.is_none() && prev.id.is_some() {
            next.id = prev.id.clone();
        }
        if next.depends_on.is_empty() && !prev.depends_on.is_empty() {
            next.depends_on = prev.depends_on.clone();
        }
        if next.invariants.is_empty() && !prev.invariants.is_empty() {
            next.invariants = prev.invariants.clone();
        }
        next.owner_terminal_id = prev.owner_terminal_id.clone();
        next.owner_session_id = prev.owner_session_id.clone();
        next.reviewer_terminal_id = prev.reviewer_terminal_id.clone();
        if next.reviewer_target.is_none() && prev.reviewer_target.is_some() {
            next.reviewer_target = prev.reviewer_target.clone();
            if next.reviewer_model.is_none() {
                next.reviewer_model = prev.reviewer_model.clone();
            }
        } else if next.reviewer_target == prev.reviewer_target
            && next.reviewer_model.is_none()
            && prev.reviewer_model.is_some()
        {
            next.reviewer_model = prev.reviewer_model.clone();
        }
        next.review_round = prev.review_round;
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

pub fn pick_dispatch_tasks_indexed(
    plan: &[PlanTask],
    in_flight_paths: &[String],
    single_idx: Option<usize>,
) -> Result<Vec<(usize, PlanTask)>, String> {
    if let Some(idx) = single_idx {
        let task = plan
            .get(idx)
            .ok_or_else(|| "that task is not on the plan board".to_string())?;
        if dispatch_unavailable(task) {
            return Err("that task is already dispatched".to_string());
        }
        if !task_dependencies_satisfied(plan, idx) {
            return Err("that task is blocked by incomplete dependencies".to_string());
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
        return Ok(vec![(idx, task.clone())]);
    }

    let mut used = in_flight_paths.to_vec();
    let mut chosen = Vec::new();
    for (idx, task) in plan.iter().enumerate() {
        if dispatch_unavailable(task)
            || task.paths.is_empty()
            || !task_dependencies_satisfied(plan, idx)
        {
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
        chosen.push((idx, task.clone()));
    }
    if chosen.is_empty() {
        return Err("no ready task mentions a file to scope it".to_string());
    }
    Ok(chosen)
}

pub fn pick_dispatch_tasks(
    plan: &[PlanTask],
    in_flight_paths: &[String],
    task_text: Option<&str>,
) -> Result<Vec<PlanTask>, String> {
    let single_idx = if let Some(needle) = task_text {
        let idx = plan
            .iter()
            .position(|t| t.text == needle)
            .ok_or_else(|| "that task is not on the plan board".to_string())?;
        Some(idx)
    } else {
        None
    };
    pick_dispatch_tasks_indexed(plan, in_flight_paths, single_idx)
        .map(|items| items.into_iter().map(|(_, t)| t).collect())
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
    if !assigned.invariants.is_empty() {
        lines.push(String::new());
        lines.push("### Required invariants".to_string());
        for inv in &assigned.invariants {
            lines.push(format!("- {inv}"));
        }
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

/// Format a task's required invariants block for claim, review, and reopen messages.
pub fn format_task_invariants_block(invariants: &[String]) -> Option<String> {
    if invariants.is_empty() {
        return None;
    }
    let mut out = String::from("Task invariants (must hold before review/done):");
    for inv in invariants {
        out.push_str("\n- ");
        out.push_str(inv);
    }
    Some(out)
}

pub const MAX_BOARD_NOTES: usize = 64;
pub const MAX_BOARD_NOTES_TOTAL_BYTES: usize = 256 * 1024;
pub const MAX_BOARD_SESSION_PATHS: usize = 12;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum BoardNoteKind {
    Contract,
    Decision,
    Question,
    Status,
    Blocker,
}

impl BoardNoteKind {
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "contract" => Some(Self::Contract),
            "decision" => Some(Self::Decision),
            "question" => Some(Self::Question),
            "status" => Some(Self::Status),
            "blocker" => Some(Self::Blocker),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Contract => "contract",
            Self::Decision => "decision",
            Self::Question => "question",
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
    StandBy,
    Done,
    Failed,
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PlanWaitMode {
    #[default]
    All,
    Any,
}

impl PlanWaitMode {
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "all" => Some(Self::All),
            "any" => Some(Self::Any),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::All => "all",
            Self::Any => "any",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PlanWaitTarget {
    #[default]
    Done,
    Review,
}

impl PlanWaitTarget {
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "done" => Some(Self::Done),
            "review" => Some(Self::Review),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Done => "done",
            Self::Review => "review",
        }
    }

    pub fn is_satisfied(self, state: PlanTaskState) -> bool {
        match self {
            Self::Done => state == PlanTaskState::Done,
            Self::Review => matches!(state, PlanTaskState::Review | PlanTaskState::Done),
        }
    }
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
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub waiting_on_tasks: Vec<String>,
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
            if note.kind.is_none() {
                note.kind = notes[idx].kind;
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

pub const MAX_EXTERNAL_HANDOFF_BOARD_CONTEXT_BYTES: usize = 24 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PeerContextStyle {
    NativeTool,
    CliCommands,
}

pub fn format_board_peers_context(
    sessions: &[BoardSessionEntry],
    notes: &[BoardNote],
    tasks: &[PlanTask],
    project_key: &str,
    exclude_terminal_id: Option<&str>,
) -> Option<String> {
    format_board_peers_context_with_style(
        sessions,
        notes,
        tasks,
        project_key,
        exclude_terminal_id,
        None,
        PeerContextStyle::NativeTool,
    )
}

pub fn is_contract_or_decision_note(note: &BoardNote) -> bool {
    if matches!(
        note.kind,
        Some(BoardNoteKind::Contract | BoardNoteKind::Decision)
    ) {
        return true;
    }
    if note.kind.is_some() {
        return false;
    }
    let topic_lower = note.topic.trim().to_ascii_lowercase();
    topic_lower.starts_with("contract:") || topic_lower.starts_with("decision:")
}

fn note_author_label(note: &BoardNote) -> &str {
    note.author_title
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
        .unwrap_or("unknown")
}

fn format_board_note_line(
    note: &BoardNote,
    max_preview_chars: usize,
    preserve_newlines: bool,
) -> String {
    let author = note_author_label(note);
    let cleaned = if preserve_newlines {
        let normalized = note.body.replace("\r\n", "\n").replace('\r', "\n");
        let sanitized: String = normalized
            .chars()
            .filter(|&c| !c.is_control() || c == '\n' || c == '\t')
            .collect();
        sanitized.trim().to_string()
    } else {
        note.body
            .chars()
            .map(|c| if c.is_control() { ' ' } else { c })
            .collect::<String>()
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
    };
    let preview = if cleaned.chars().count() > max_preview_chars {
        let mut truncated: String = cleaned.chars().take(max_preview_chars).collect();
        truncated.push('…');
        truncated
    } else {
        cleaned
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
    if preserve_newlines && preview.contains('\n') {
        let indented = preview
            .lines()
            .map(|ln| format!("  {ln}"))
            .collect::<Vec<_>>()
            .join("\n");
        format!(
            "- {kind_tag}**[{}]**{rev_tag} ({author}):\n{indented}",
            note.topic
        )
    } else {
        format!(
            "- {kind_tag}**[{}]**{rev_tag} ({author}): {preview}",
            note.topic
        )
    }
}

fn truncate_utf8_with_suffix(text: &str, max_bytes: usize, suffix: &str) -> String {
    if text.len() <= max_bytes {
        return text.to_string();
    }
    if max_bytes <= suffix.len() {
        let mut cut = max_bytes.min(text.len());
        while cut > 0 && !text.is_char_boundary(cut) {
            cut -= 1;
        }
        return text[..cut].to_string();
    }
    let max_body = max_bytes.saturating_sub(suffix.len());
    let mut cut = max_body.min(text.len());
    while cut > 0 && !text.is_char_boundary(cut) {
        cut -= 1;
    }
    let trimmed = text[..cut].trim_end();
    format!("{trimmed}{suffix}")
}

pub fn is_contract_note(note: &BoardNote) -> bool {
    note.kind == Some(BoardNoteKind::Contract)
        || (note.kind.is_none()
            && note
                .topic
                .trim()
                .to_ascii_lowercase()
                .starts_with("contract:"))
}

fn ordered_contract_and_decision_notes<'a>(
    notes: &'a [BoardNote],
    project_key: &str,
) -> Vec<&'a BoardNote> {
    let mut contracts = Vec::new();
    let mut decisions = Vec::new();
    for note in notes {
        if note.project_key != project_key || !is_contract_or_decision_note(note) {
            continue;
        }
        if is_contract_note(note) {
            contracts.push(note);
        } else {
            decisions.push(note);
        }
    }
    contracts.extend(decisions);
    contracts
}

const MAX_CONTRACT_NOTE_PREVIEW_CHARS: usize = 6_000;

/// Format published `Contract` and `Decision` notes for `project_key`, ordered with
/// contracts before decisions and bounded safely to `max_bytes`.
pub fn format_contract_notes_summary(
    notes: &[BoardNote],
    project_key: &str,
    max_bytes: usize,
) -> Option<String> {
    if max_bytes == 0 {
        return None;
    }
    let selected = ordered_contract_and_decision_notes(notes, project_key);
    if selected.is_empty() {
        return None;
    }
    let mut lines = Vec::with_capacity(selected.len() + 1);
    lines.push(
        "Published contracts & decisions (follow verbatim; do not invent duplicate local types):"
            .to_string(),
    );
    for note in selected {
        lines.push(format_board_note_line(
            note,
            MAX_CONTRACT_NOTE_PREVIEW_CHARS,
            true,
        ));
    }
    let joined = lines.join("\n");
    Some(truncate_utf8_with_suffix(
        &joined,
        max_bytes,
        "\n…(truncated)",
    ))
}

pub fn format_board_peers_context_with_style(
    sessions: &[BoardSessionEntry],
    notes: &[BoardNote],
    tasks: &[PlanTask],
    project_key: &str,
    exclude_terminal_id: Option<&str>,
    parent_terminal_id: Option<&str>,
    style: PeerContextStyle,
) -> Option<String> {
    const MAX_BRIEFING_NOTES: usize = 10;
    const MAX_BRIEFING_TASKS: usize = 10;
    const MAX_NOTE_PREVIEW_CHARS: usize = 800;

    let active_siblings: Vec<&BoardSessionEntry> = sessions
        .iter()
        .filter(|s| {
            s.project_key == project_key
                && matches!(
                    s.status,
                    BoardSessionStatus::Working | BoardSessionStatus::StandBy
                )
                && (style == PeerContextStyle::CliCommands || s.messageable)
                && Some(s.terminal_id.as_str()) != exclude_terminal_id
        })
        .collect();

    let mut selected_notes = ordered_contract_and_decision_notes(notes, project_key);
    selected_notes.truncate(MAX_BRIEFING_NOTES);
    let remaining_note_slots = MAX_BRIEFING_NOTES.saturating_sub(selected_notes.len());
    if remaining_note_slots > 0 {
        let other_notes: Vec<&BoardNote> = notes
            .iter()
            .filter(|n| n.project_key == project_key && !is_contract_or_decision_note(n))
            .collect();
        let start = other_notes.len().saturating_sub(remaining_note_slots);
        selected_notes.extend(&other_notes[start..]);
    }

    let open_tasks: Vec<&PlanTask> = tasks
        .iter()
        .filter(|t| t.state != PlanTaskState::Done)
        .take(MAX_BRIEFING_TASKS)
        .collect();

    if style == PeerContextStyle::NativeTool
        && active_siblings.is_empty()
        && selected_notes.is_empty()
        && open_tasks.is_empty()
    {
        return None;
    }

    let mut lines = Vec::new();
    if !(active_siblings.is_empty() && selected_notes.is_empty() && open_tasks.is_empty()) {
        lines.push("### Plan Board active peers & shared contracts".to_string());
    }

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
        if peer.status == BoardSessionStatus::StandBy {
            if !peer.waiting_on_tasks.is_empty() {
                line.push_str(&format!(
                    " (stand-by waiting: {})",
                    peer.waiting_on_tasks.join(", ")
                ));
            } else {
                line.push_str(" (stand-by)");
            }
        }
        if style == PeerContextStyle::CliCommands && !peer.messageable {
            line.push_str(" (board-only)");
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
            if let Some(id) = task.id.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                extra.push_str(&format!(" [id:{id}]"));
            }
            if !task.depends_on.is_empty() {
                extra.push_str(&format!(" [after:{}]", task.depends_on.join(",")));
            }
            if let Some(otid) = task.owner_terminal_id.as_deref() {
                extra.push_str(&format!(" (owner: {otid})"));
            }
            if let Some(rtid) = task.reviewer_terminal_id.as_deref() {
                extra.push_str(&format!(" (reviewer: {rtid})"));
            } else if let Some(rtgt) = task.reviewer_target.as_deref() {
                if let Some(rmod) = task.reviewer_model.as_deref() {
                    extra.push_str(&format!(" (reviewer: {rtgt}/{rmod})"));
                } else {
                    extra.push_str(&format!(" (reviewer: {rtgt})"));
                }
            }
            if task.state == PlanTaskState::Review && task.review_round > 0 {
                extra.push_str(&format!(" (round {})", task.review_round));
            } else if task.state == PlanTaskState::Active && task.review_round > 0 {
                extra.push_str(&format!(
                    " (reopened, round {})",
                    task.review_round.saturating_add(1)
                ));
            }
            if let Some(reason) = task.blocked_reason.as_deref() {
                extra.push_str(&format!(" [blocked: {reason}]"));
            }
            if !task.invariants.is_empty() {
                extra.push_str(&format!(" [{} invariant(s)]", task.invariants.len()));
            }
            lines.push(format!("- [{state_label}] {collapsed_text}{extra}"));
        }
    }

    if !selected_notes.is_empty() {
        lines.push("Shared notes:".to_string());
        for note in selected_notes {
            let is_contract = is_contract_or_decision_note(note);
            let cap = if is_contract {
                MAX_CONTRACT_NOTE_PREVIEW_CHARS
            } else {
                MAX_NOTE_PREVIEW_CHARS
            };
            lines.push(format_board_note_line(note, cap, is_contract));
        }
    }

    let footer = match style {
        PeerContextStyle::NativeTool => {
            "Follow published contracts verbatim; do not invent duplicate local types or conflicting shapes. Use sessions(action=\"board_read\"|\"board_post\") to share contracts/notes or sessions(action=\"send\") to message a sibling.".to_string()
        }
        PeerContextStyle::CliCommands => {
            let parent_hint = parent_terminal_id
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(|ptid| format!(" Parent session: `{ptid}`."))
                .unwrap_or_default();
            format!(
                "Selt Plan Board & peers:{parent_hint} Use `selt` MCP tools (`board_read`, `board_post`, `plan_submit_review`, `sessions_send`) or CLI (`selt board read`, `selt board post --topic <t> \"<msg>\"`, `selt board task review`, `selt sessions list`, `selt sessions read --terminal <id>`, `selt sessions send --terminal <id> \"<msg>\"`, `selt tools`). Call `board_read` for full un-truncated contracts; follow published contracts verbatim and submit work via `plan_submit_review`."
            )
        }
    };

    if style == PeerContextStyle::NativeTool {
        lines.push(footer);
        return Some(lines.join("\n"));
    }

    if lines.is_empty() {
        return Some(footer);
    }
    let sep = "\n";
    let body = lines.join("\n");
    let budget = MAX_EXTERNAL_HANDOFF_BOARD_CONTEXT_BYTES.saturating_sub(footer.len() + sep.len());
    let bounded_body = truncate_utf8_with_suffix(&body, budget, "\n…(truncated)");
    Some(format!("{bounded_body}{sep}{footer}"))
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
            reviewer_target: None,
            reviewer_model: None,
            blocked_reason: None,
            id: None,
            depends_on: Vec::new(),
            invariants: Vec::new(),
            review_round: 0,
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
                waiting_on_tasks: Vec::new(),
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
                waiting_on_tasks: Vec::new(),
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
                waiting_on_tasks: Vec::new(),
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
                waiting_on_tasks: Vec::new(),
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
                waiting_on_tasks: Vec::new(),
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
                waiting_on_tasks: Vec::new(),
            },
        ];
        let mut notes = Vec::new();
        for i in 0..12 {
            let body = if i == 11 {
                "b".repeat(900)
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
        assert!(ctx.contains(&format!("{}…", "b".repeat(800))));
        assert!(ctx.contains("sessions(action=\"board_read\"|\"board_post\")"));
        assert!(ctx.contains("Follow published contracts verbatim"));
    }

    #[test]
    fn contract_and_decision_notes_are_retained_past_chatter_and_preserve_long_body() {
        let mut notes = Vec::new();
        let mut contract = sample_note(
            "c1",
            "p1",
            "api-types",
            &format!("line1\n  line2\n{}", "x".repeat(3_000)),
            1,
        );
        contract.kind = Some(BoardNoteKind::Contract);
        notes.push(contract);
        let mut decision = sample_note("d1", "p1", "decision:state-store", "Use Zustand", 2);
        decision.kind = None;
        notes.push(decision);
        for i in 0..12 {
            let body = if i == 11 {
                "g".repeat(900)
            } else {
                format!("chatter {i}")
            };
            notes.push(sample_note(
                &format!("g{i}"),
                "p1",
                "general",
                &body,
                10 + i as u64,
            ));
        }

        let ctx = format_board_peers_context(&[], &notes, &[], "p1", None).unwrap();
        let c_pos = ctx.find("[contract] **[api-types]**").unwrap();
        let d_pos = ctx.find("**[decision:state-store]**").unwrap();
        assert!(c_pos < d_pos, "contracts must precede decisions");
        assert!(ctx.contains("  line1\n    line2\n"));
        assert!(ctx.contains(&"x".repeat(3_000)));
        assert!(!ctx.contains(&format!("{}…", "x".repeat(1_200))));
        assert!(ctx.contains(&format!("{}…", "g".repeat(800))));
        assert!(ctx.contains("chatter 10"));
        assert!(!ctx.contains("chatter 0\n"));

        let summary = format_contract_notes_summary(&notes, "p1", 6_144).unwrap();
        assert!(summary.starts_with(
            "Published contracts & decisions (follow verbatim; do not invent duplicate local types):"
        ));
        assert!(summary.find("api-types").unwrap() < summary.find("decision:state-store").unwrap());
        assert!(summary.contains("  line1\n    line2\n"));
        assert!(summary.contains(&"x".repeat(3_000)));
        assert!(!summary.contains("chatter"));

        assert!(format_contract_notes_summary(&notes, "other-proj", 4_096).is_none());
        assert!(format_contract_notes_summary(&notes, "p1", 0).is_none());

        let mut utf8_contract = sample_note("c-utf8", "p2", "contract:i18n", &"é🚀".repeat(200), 1);
        utf8_contract.kind = Some(BoardNoteKind::Contract);
        let bounded = format_contract_notes_summary(&[utf8_contract], "p2", 180).unwrap();
        assert!(bounded.len() <= 180);
        assert!(bounded.ends_with("\n…(truncated)"));
    }

    #[test]
    fn format_board_peers_context_cli_commands_handles_empty_board_only_and_cap() {
        let empty = format_board_peers_context_with_style(
            &[],
            &[],
            &[],
            "p1",
            None,
            Some("term-parent"),
            PeerContextStyle::CliCommands,
        )
        .expect("CliCommands always emits footer even on empty board");
        assert!(empty.contains("Parent session: `term-parent`."));
        assert!(empty.contains("selt board read"));
        assert!(empty.contains("selt sessions send --terminal <id>"));

        let sessions = vec![BoardSessionEntry {
            terminal_id: "term-ext".to_string(),
            project_key: "p1".to_string(),
            session_id: Some("ext-1".to_string()),
            title: "Codex".to_string(),
            parent_terminal_id: None,
            task_text: Some("Inspect logs".to_string()),
            paths: vec![],
            status: BoardSessionStatus::Working,
            messageable: false,
            waiting_on_tasks: Vec::new(),
        }];
        let with_ext = format_board_peers_context_with_style(
            &sessions,
            &[],
            &[],
            "p1",
            None,
            None,
            PeerContextStyle::CliCommands,
        )
        .unwrap();
        assert!(with_ext.contains("**Codex**"));
        assert!(with_ext.contains("(board-only)"));

        // Enforce 24 KiB cap cleanly without splitting multibyte UTF-8 characters.
        let mut big_notes = Vec::new();
        for i in 0..10 {
            let mut n = sample_note(
                &format!("big-{i}"),
                "p1",
                &format!("contract:🚀-{i}-{}", "é".repeat(30)),
                &"ñ".repeat(3_500),
                i as u64,
            );
            n.kind = Some(BoardNoteKind::Contract);
            big_notes.push(n);
        }
        let capped = format_board_peers_context_with_style(
            &sessions,
            &big_notes,
            &[],
            "p1",
            None,
            Some("term-parent"),
            PeerContextStyle::CliCommands,
        )
        .unwrap();
        assert!(capped.len() <= MAX_EXTERNAL_HANDOFF_BOARD_CONTEXT_BYTES);
        assert!(capped.contains("…(truncated)"));
        assert!(capped.contains("selt board read"));
        assert!(capped.contains("plan_submit_review"));
        assert!(capped.contains("Parent session: `term-parent`."));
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
        assert_eq!(review.review_round, 1);

        // Re-submitting an already-in-review task updates metadata without inflating review_round.
        let review_again =
            submit_plan_task_review(&mut tasks, 0, "term-1", Some("term-3")).unwrap();
        assert_eq!(review_again.review_round, 1);

        // mark_plan_progress must not clobber Review back to Active.
        assert!(!mark_plan_progress(&mut tasks, "src/invoices.rs"));
        assert_eq!(tasks[0].state, PlanTaskState::Review);

        // Reviewer reopens task -> Active; second submit increments review_round to 2.
        let reopened = complete_plan_task(
            &mut tasks,
            0,
            "term-3",
            PlanTaskCompleteOutcome::Reopen,
            None,
        )
        .unwrap();
        assert_eq!(reopened.state, PlanTaskState::Active);
        assert_eq!(reopened.review_round, 1);
        let review2 = submit_plan_task_review(&mut tasks, 0, "term-1", Some("term-3")).unwrap();
        assert_eq!(review2.review_round, 2);
        let reopened2 = complete_plan_task(
            &mut tasks,
            0,
            "term-3",
            PlanTaskCompleteOutcome::Reopen,
            None,
        )
        .unwrap();
        assert_eq!(reopened2.state, PlanTaskState::Active);
        assert_eq!(reopened2.review_round, 2);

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
        assert_eq!(reparsed[0].review_round, 2);
        assert_eq!(
            reparsed[0].blocked_reason.as_deref(),
            Some("waiting on auth schema")
        );
        // Zero review_round is omitted in JSON; non-zero serializes as camelCase reviewRound.
        let zero_json = serde_json::to_value(sample_task("x", &[])).unwrap();
        assert!(zero_json.get("reviewRound").is_none());
        let nonzero_json = serde_json::to_value(&reparsed[0]).unwrap();
        assert_eq!(nonzero_json["reviewRound"], 2);

        // Reviewer completes as Done, clearing blocked_reason.
        let done = complete_plan_task(&mut tasks, 0, "term-3", PlanTaskCompleteOutcome::Done, None)
            .unwrap();
        assert_eq!(done.state, PlanTaskState::Done);
        assert!(done.blocked_reason.is_none());

        // PlanWaitMode & PlanWaitTarget parsing and satisfaction semantics.
        assert_eq!(PlanWaitMode::parse("ALL"), Some(PlanWaitMode::All));
        assert_eq!(PlanWaitMode::parse("any"), Some(PlanWaitMode::Any));
        assert_eq!(PlanWaitMode::parse("invalid"), None);
        assert_eq!(PlanWaitTarget::parse("done"), Some(PlanWaitTarget::Done));
        assert_eq!(
            PlanWaitTarget::parse("REVIEW"),
            Some(PlanWaitTarget::Review)
        );
        assert_eq!(PlanWaitTarget::parse("other"), None);
        assert!(!PlanWaitTarget::Done.is_satisfied(PlanTaskState::Review));
        assert!(PlanWaitTarget::Done.is_satisfied(PlanTaskState::Done));
        assert!(!PlanWaitTarget::Review.is_satisfied(PlanTaskState::Active));
        assert!(PlanWaitTarget::Review.is_satisfied(PlanTaskState::Review));
        assert!(PlanWaitTarget::Review.is_satisfied(PlanTaskState::Done));
    }

    #[test]
    fn dag_add_validate_cycles_missing_deps_and_parallel_width() {
        let mut tasks = Vec::new();
        let added = add_plan_tasks(
            &mut tasks,
            &[
                NewPlanTaskSpec {
                    text: "Define API in src/api.rs".to_string(),
                    id: None,
                    paths: vec![],
                    depends_on: vec![],
                    invariants: vec![],
                    model: None,
                    reviewer_target: None,
                    reviewer_model: None,
                },
                NewPlanTaskSpec {
                    text: "Implement backend".to_string(),
                    id: Some("BE".to_string()),
                    paths: vec!["src/be.rs".to_string()],
                    depends_on: vec!["t2".to_string()],
                    invariants: vec![],
                    model: None,
                    reviewer_target: None,
                    reviewer_model: None,
                },
                NewPlanTaskSpec {
                    text: "Implement frontend".to_string(),
                    id: Some("fe".to_string()),
                    paths: vec!["src/fe.rs".to_string()],
                    depends_on: vec!["t2".to_string()],
                    invariants: vec![],
                    model: None,
                    reviewer_target: None,
                    reviewer_model: None,
                },
                NewPlanTaskSpec {
                    text: "Wire integration".to_string(),
                    id: Some("t1".to_string()),
                    paths: vec![],
                    depends_on: vec!["be".to_string(), "fe".to_string()],
                    invariants: vec![],
                    model: None,
                    reviewer_target: None,
                    reviewer_model: None,
                },
            ],
            None,
            false,
        )
        .unwrap();
        assert_eq!(added, vec![0, 1, 2, 3]);
        // Auto-assigned id skipped reserved explicit "t1".
        assert_eq!(tasks[0].id.as_deref(), Some("t2"));
        assert_eq!(tasks[0].paths, vec!["src/api.rs"]);
        assert_eq!(tasks[1].id.as_deref(), Some("be"));
        assert_eq!(tasks[2].id.as_deref(), Some("fe"));
        assert_eq!(tasks[3].id.as_deref(), Some("t1"));
        assert_eq!(compute_dag_parallel_width(&tasks), 2);
        assert_eq!(ready_plan_task_indices(&tasks), vec![0]);

        let blockers = blocking_dependencies_for_pending_tasks(&tasks);
        assert_eq!(blockers.len(), 4);
        assert!(blockers.iter().any(|b| b.task_id.as_deref() == Some("be")
            && b.blocked_by_id == "t2"
            && b.blocked_by_index == Some(0)));

        // Claiming blocked task fails naming incomplete dependency.
        let claim_err = validate_claim_plan_task(&tasks, 1, "term-2").unwrap_err();
        assert!(claim_err.contains("t2"));

        // Completing root unblocks be & fe.
        claim_plan_task(&mut tasks, 0, "term-1", Some("sess-1")).unwrap();
        let claim_err_owned = validate_claim_plan_task(&tasks, 1, "term-2").unwrap_err();
        assert!(claim_err_owned.contains("term-1"));
        complete_plan_task(&mut tasks, 0, "term-1", PlanTaskCompleteOutcome::Done, None).unwrap();
        assert_eq!(ready_plan_task_indices(&tasks), vec![1, 2]);
        assert_eq!(compute_dag_parallel_width(&tasks), 2);

        // Missing dependency rejected atomically without mutating existing.
        let before_len = tasks.len();
        let missing_err = add_plan_tasks(
            &mut tasks,
            &[NewPlanTaskSpec {
                text: "Bad task".to_string(),
                id: Some("bad".to_string()),
                paths: vec![],
                depends_on: vec!["nonexistent".to_string()],
                invariants: vec![],
                model: None,
                reviewer_target: None,
                reviewer_model: None,
            }],
            None,
            false,
        )
        .unwrap_err();
        assert!(missing_err.contains("unknown id"));
        assert_eq!(tasks.len(), before_len);

        // Cycle rejected by validate_plan_dag.
        let mut a = sample_task("A", &[]);
        a.state = PlanTaskState::Pending;
        a.id = Some("a".to_string());
        a.depends_on = vec!["b".to_string()];
        let mut b = sample_task("B", &[]);
        b.state = PlanTaskState::Pending;
        b.id = Some("b".to_string());
        b.depends_on = vec!["a".to_string()];
        let cycle_err = validate_plan_dag(&[a, b]).unwrap_err();
        assert!(cycle_err.contains("cycle"));

        // Parallel width: linear = 1, 3 parallel roots = 3.
        let mut lin_a = sample_task("L1", &[]);
        lin_a.state = PlanTaskState::Pending;
        lin_a.id = Some("l1".to_string());
        let mut lin_b = sample_task("L2", &[]);
        lin_b.state = PlanTaskState::Pending;
        lin_b.id = Some("l2".to_string());
        lin_b.depends_on = vec!["l1".to_string()];
        let mut lin_c = sample_task("L3", &[]);
        lin_c.state = PlanTaskState::Pending;
        lin_c.id = Some("l3".to_string());
        lin_c.depends_on = vec!["l2".to_string()];
        assert_eq!(compute_dag_parallel_width(&[lin_a, lin_b, lin_c]), 1);

        let mut p1 = sample_task("P1", &[]);
        p1.state = PlanTaskState::Pending;
        let mut p2 = sample_task("P2", &[]);
        p2.state = PlanTaskState::Pending;
        let mut p3 = sample_task("P3", &[]);
        p3.state = PlanTaskState::Pending;
        assert_eq!(compute_dag_parallel_width(&[p1, p2, p3]), 3);
    }

    #[test]
    fn dag_markdown_markers_round_trip_and_context_rendering() {
        let md = concat!(
            "## Plan\n",
            "- [ ] Design schema in `src/schema.rs` [id:schema]\n",
            "- [ ] Build service in `src/service.rs` [id:svc] [after:schema]\n",
        );
        let parsed = parse_plan_tasks(md, None);
        assert_eq!(parsed.len(), 2);
        assert_eq!(parsed[0].text, "Design schema in `src/schema.rs`");
        assert_eq!(parsed[0].id.as_deref(), Some("schema"));
        assert_eq!(parsed[0].paths, vec!["src/schema.rs"]);
        assert!(parsed[0].depends_on.is_empty());

        assert_eq!(parsed[1].text, "Build service in `src/service.rs`");
        assert_eq!(parsed[1].id.as_deref(), Some("svc"));
        assert_eq!(parsed[1].depends_on, vec!["schema"]);
        assert_eq!(parsed[1].paths, vec!["src/service.rs"]);

        assert_eq!(
            format_plan_task_markdown_body(&parsed[1]),
            "Build service in `src/service.rs` [id:svc] [after:schema]"
        );
        assert_eq!(
            strip_plan_task_dag_markers("Build API [ID:t1] [AFTER:t0]"),
            "Build API"
        );

        let sessions = vec![BoardSessionEntry {
            terminal_id: "term-2".to_string(),
            project_key: "p1".to_string(),
            session_id: Some("sess-2".to_string()),
            title: "Standby worker".to_string(),
            parent_terminal_id: None,
            task_text: None,
            paths: vec![],
            status: BoardSessionStatus::StandBy,
            messageable: true,
            waiting_on_tasks: vec!["schema".to_string()],
        }];
        let ctx = format_board_peers_context(&sessions, &[], &parsed, "p1", None).unwrap();
        assert!(ctx.contains("(stand-by waiting: schema)"));
        assert!(ctx.contains("[id:svc] [after:schema]"));
    }

    #[test]
    fn extract_task_paths_rejects_prose_slash_tokens_and_preserves_real_paths() {
        let tmp = std::env::temp_dir().join(format!("selt-plan-paths-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(tmp.join("packages/api")).unwrap();
        fs::create_dir_all(tmp.join("packages/client")).unwrap();

        let p1 = extract_task_paths(
            "backend store/router endpoints in packages/api and packages/shared",
            Some(&tmp),
        );
        assert_eq!(p1, vec!["packages/api", "packages/shared"]);

        let p2 = extract_task_paths(
            "Client SDK methods (addComment/listComments/deleteComment) in packages/client and tests/comments.test.ts",
            Some(&tmp),
        );
        assert_eq!(p2, vec!["packages/client", "tests/comments.test.ts"]);

        // Without cwd, conventional dirs and files with extensions are still accepted; prose slashes rejected.
        let p3 = extract_task_paths(
            "Fix store/router and addComment/listComments/deleteComment inside packages/client and Cargo.toml",
            None,
        );
        assert_eq!(p3, vec!["packages/client", "Cargo.toml"]);

        // Explicit `api/foo` is rejected when `api/` does not exist on disk.
        let p4 = extract_task_paths("Check api/foo endpoint", Some(&tmp));
        assert!(p4.is_empty());

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn add_plan_tasks_does_not_pollute_explicit_paths_with_prose_tokens() {
        let mut tasks = Vec::new();
        let added = add_plan_tasks(
            &mut tasks,
            &[NewPlanTaskSpec {
                id: Some("backend".to_string()),
                text: "Implement store/router and read/write endpoints in packages/api".to_string(),
                paths: vec!["packages/api/store.ts".to_string()],
                depends_on: Vec::new(),
                invariants: Vec::new(),
                model: None,
                reviewer_target: None,
                reviewer_model: None,
            }],
            None,
            false,
        )
        .unwrap();
        assert_eq!(added, vec![0]);
        assert_eq!(tasks[0].paths, vec!["packages/api/store.ts"]);
    }

    #[test]
    fn task_invariants_validation_preservation_and_question_kind() {
        assert_eq!(
            BoardNoteKind::parse("question"),
            Some(BoardNoteKind::Question)
        );
        assert_eq!(BoardNoteKind::Question.as_str(), "question");

        let mut contract_explicit = sample_note("n1", "p", "schema", "v1", 1);
        contract_explicit.kind = Some(BoardNoteKind::Contract);
        assert!(is_contract_note(&contract_explicit));
        assert!(is_contract_or_decision_note(&contract_explicit));
        let contract_prefix = sample_note("n2", "p", "contract:api", "v1", 2);
        assert!(is_contract_note(&contract_prefix));
        assert!(is_contract_or_decision_note(&contract_prefix));
        let mut question_note = sample_note("n3", "p", "contract:api", "which status code?", 3);
        question_note.kind = Some(BoardNoteKind::Question);
        assert!(!is_contract_note(&question_note));
        assert!(!is_contract_or_decision_note(&question_note));

        // Updating a named contract without re-specifying kind preserves `kind=Contract`.
        let mut notes = Vec::new();
        upsert_board_note(&mut notes, contract_explicit, None).unwrap();
        let (updated, changed) =
            upsert_board_note(&mut notes, sample_note("n4", "p", "schema", "v2", 4), None).unwrap();
        assert!(changed);
        assert_eq!(updated.revision, 2);
        assert_eq!(updated.kind, Some(BoardNoteKind::Contract));

        let mut tasks = Vec::new();
        add_plan_tasks(
            &mut tasks,
            &[NewPlanTaskSpec {
                id: Some("wal".to_string()),
                text: "Build WAL writer".to_string(),
                paths: vec!["src/wal.rs".to_string()],
                depends_on: Vec::new(),
                invariants: vec![
                    "  fsync before updating index  ".to_string(),
                    "FSYNC BEFORE UPDATING INDEX".to_string(),
                    "reject zero-length records".to_string(),
                ],
                model: None,
                reviewer_target: None,
                reviewer_model: None,
            }],
            None,
            false,
        )
        .unwrap();
        assert_eq!(
            tasks[0].invariants,
            vec![
                "fsync before updating index".to_string(),
                "reject zero-length records".to_string(),
            ]
        );
        let block = format_task_invariants_block(&tasks[0].invariants).unwrap();
        assert!(block.contains("fsync before updating index"));
        assert!(block.contains("reject zero-length records"));

        let briefing =
            format_dispatch_briefing("w1", &tasks[0], &[("w1".to_string(), tasks[0].clone())]);
        assert!(briefing.contains("### Required invariants"));
        assert!(briefing.contains("- fsync before updating index"));

        // Preserved across PLAN.md reloads.
        let mut reloaded = parse_plan_tasks("## Plan\n- [ ] Build WAL writer [id:wal]\n", None);
        assert_eq!(reloaded.len(), 1);
        assert!(reloaded[0].invariants.is_empty());
        preserve_task_collab_metadata(&mut reloaded, &tasks);
        assert_eq!(reloaded[0].invariants, tasks[0].invariants);

        // NUL, control-char-only, and cap validation.
        assert!(
            add_plan_tasks(
                &mut tasks,
                &[NewPlanTaskSpec {
                    id: Some("bad1".to_string()),
                    text: "Bad".to_string(),
                    paths: vec![],
                    depends_on: vec![],
                    invariants: vec!["bad\0inv".to_string()],
                    model: None,
                    reviewer_target: None,
                    reviewer_model: None,
                }],
                None,
                false,
            )
            .is_err()
        );
        assert!(
            add_plan_tasks(
                &mut tasks,
                &[NewPlanTaskSpec {
                    id: Some("bad-empty".to_string()),
                    text: "Bad".to_string(),
                    paths: vec![],
                    depends_on: vec![],
                    invariants: vec!["\x07".to_string()],
                    model: None,
                    reviewer_target: None,
                    reviewer_model: None,
                }],
                None,
                false,
            )
            .is_err()
        );
        let too_many: Vec<String> = (0..=MAX_TASK_INVARIANTS)
            .map(|i| format!("inv {i}"))
            .collect();
        assert!(
            add_plan_tasks(
                &mut tasks,
                &[NewPlanTaskSpec {
                    id: Some("bad2".to_string()),
                    text: "Bad".to_string(),
                    paths: vec![],
                    depends_on: vec![],
                    invariants: too_many,
                    model: None,
                    reviewer_target: None,
                    reviewer_model: None,
                }],
                None,
                false,
            )
            .is_err()
        );
    }

    #[test]
    fn cross_model_reviewer_markers_validation_and_preservation() {
        assert_eq!(normalize_runtime_target("CLAUDE").unwrap(), "claude");
        assert_eq!(normalize_runtime_target("selt").unwrap(), "agent");
        assert_eq!(normalize_runtime_target("agy").unwrap(), "gemini");
        assert!(normalize_runtime_target("unknown").is_err());
        assert!(normalize_reviewer_model("bad\0model").is_err());
        assert!(normalize_reviewer_model("-leading-dash").is_err());
        assert!(normalize_reviewer_model("model with spaces").is_err());
        assert!(normalize_reviewer_model(&"a".repeat(MAX_REVIEWER_MODEL_CHARS + 1)).is_err());
        assert_eq!(
            normalize_reviewer_model("openai/gpt-5.4:high").unwrap(),
            "openai/gpt-5.4:high"
        );

        // `@reviewer` markers parse cleanly and do not pollute extracted paths.
        let parsed = parse_plan_tasks(
            "## Plan\n- [ ] Build WAL in `src/wal.rs` @reviewer claude/claude-opus-4-6 [id:wal]\n- [ ] Build CLI @reviewer agent/openai/gpt-5.4\n",
            None,
        );
        assert_eq!(parsed.len(), 2);
        assert_eq!(parsed[0].paths, vec!["src/wal.rs"]);
        assert_eq!(parsed[0].reviewer_target.as_deref(), Some("claude"));
        assert_eq!(parsed[0].reviewer_model.as_deref(), Some("claude-opus-4-6"));
        assert_eq!(parsed[1].paths, Vec::<String>::new());
        assert_eq!(parsed[1].reviewer_target.as_deref(), Some("agent"));
        assert_eq!(parsed[1].reviewer_model.as_deref(), Some("openai/gpt-5.4"));

        // `reviewer_model` without `reviewer_target` defaults target to `"agent"`.
        let mut tasks = Vec::new();
        add_plan_tasks(
            &mut tasks,
            &[
                NewPlanTaskSpec {
                    id: Some("t1".to_string()),
                    text: "Implement parser".to_string(),
                    paths: vec!["src/parser.rs".to_string()],
                    depends_on: Vec::new(),
                    invariants: Vec::new(),
                    model: None,
                    reviewer_target: None,
                    reviewer_model: Some("openai/gpt-5.4".to_string()),
                },
                NewPlanTaskSpec {
                    id: Some("t2".to_string()),
                    text: "Implement store".to_string(),
                    paths: vec!["src/store.rs".to_string()],
                    depends_on: Vec::new(),
                    invariants: Vec::new(),
                    model: None,
                    reviewer_target: Some("agy".to_string()),
                    reviewer_model: None,
                },
            ],
            None,
            false,
        )
        .unwrap();
        assert_eq!(tasks[0].reviewer_target.as_deref(), Some("agent"));
        assert_eq!(tasks[0].reviewer_model.as_deref(), Some("openai/gpt-5.4"));
        assert_eq!(tasks[1].reviewer_target.as_deref(), Some("gemini"));
        assert_eq!(tasks[1].reviewer_model, None);

        // Unknown target rejected.
        assert!(
            add_plan_tasks(
                &mut tasks,
                &[NewPlanTaskSpec {
                    id: Some("bad".to_string()),
                    text: "Bad".to_string(),
                    paths: Vec::new(),
                    depends_on: Vec::new(),
                    invariants: Vec::new(),
                    model: None,
                    reviewer_target: Some("unknown".to_string()),
                    reviewer_model: None,
                }],
                None,
                false,
            )
            .is_err()
        );

        // Preserved across PLAN.md reloads without leaking model across target changes.
        let mut reloaded = parse_plan_tasks(
            "## Plan\n- [ ] Implement parser [id:t1]\n- [ ] Implement store @reviewer codex [id:t2]\n",
            None,
        );
        preserve_task_collab_metadata(&mut reloaded, &tasks);
        assert_eq!(reloaded[0].reviewer_target.as_deref(), Some("agent"));
        assert_eq!(
            reloaded[0].reviewer_model.as_deref(),
            Some("openai/gpt-5.4")
        );
        assert_eq!(reloaded[1].reviewer_target.as_deref(), Some("codex"));
        assert_eq!(reloaded[1].reviewer_model, None);

        // PLAN.md format -> parse round-trip preserves reviewer_target & reviewer_model across restarts.
        let md = format!(
            "## Plan\n- [ ] {}\n- [ ] {}\n",
            format_plan_task_markdown_body(&tasks[0]),
            format_plan_task_markdown_body(&tasks[1])
        );
        let reparsed = parse_plan_tasks(&md, None);
        assert_eq!(reparsed.len(), 2);
        assert_eq!(reparsed[0].reviewer_target.as_deref(), Some("agent"));
        assert_eq!(
            reparsed[0].reviewer_model.as_deref(),
            Some("openai/gpt-5.4")
        );
        assert_eq!(reparsed[1].reviewer_target.as_deref(), Some("gemini"));
        assert_eq!(reparsed[1].reviewer_model, None);
        assert_eq!(
            strip_plan_task_reviewer_marker(&reparsed[0].text),
            "Implement parser"
        );

        // Peers context renders configured reviewer target/model when no reviewer tab yet.
        let ctx = format_board_peers_context_with_style(
            &[],
            &[],
            &tasks,
            "proj",
            None,
            None,
            PeerContextStyle::NativeTool,
        )
        .unwrap();
        assert!(ctx.contains("(reviewer: agent/openai/gpt-5.4)"));
        assert!(ctx.contains("(reviewer: gemini)"));
    }
}
