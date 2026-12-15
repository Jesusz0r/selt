//! Host supervisor for headless background `--subagent-task` child runs
//! (`v0.1.80:electron/subagents.ts`).

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use selt_shared::subagent_wire::{
    SUBAGENT_RESULT_PREFIX, SubagentClaimSet, SubagentOutcome, SubagentResultFile,
    SubagentTaskFile, commit_subagent_admission, is_valid_run_id, parse_subagent_result_frame,
    read_subagent_result_file, read_subagent_task_file, remove_subagent_marker,
    scan_subagent_output, subagent_child_tid, subagent_live_file_name, subagent_paths_overlap,
    subagent_settling_file_name, subagent_task_file_name, write_subagent_claims_file,
    write_subagent_marker, write_subagent_result_file,
};

pub const MAX_SUBAGENT_HOST_CHILDREN: usize = 4;
pub const SUBAGENT_MAX_ATTEMPTS: usize = 3;
pub const SUBAGENT_STDOUT_CAP_BYTES: usize = 256 * 1024;
pub const SUBAGENT_STDERR_CAP_BYTES: usize = 8 * 1024;

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

#[derive(Debug, Clone)]
pub struct SubagentHostConfig {
    pub core_binary: PathBuf,
    pub max_children: usize,
    pub max_attempts: usize,
    pub backoff_ms: Vec<u64>,
}

impl SubagentHostConfig {
    pub fn new(core_binary: impl Into<PathBuf>) -> Self {
        Self {
            core_binary: core_binary.into(),
            max_children: MAX_SUBAGENT_HOST_CHILDREN,
            max_attempts: SUBAGENT_MAX_ATTEMPTS,
            backoff_ms: vec![1_000, 2_000],
        }
    }
}

struct LiveHostRun {
    parent_tid: String,
    run_id: String,
    paths: Vec<String>,
    events_dir: PathBuf,
    killed: Arc<AtomicBool>,
    kill_reason: Arc<Mutex<Option<String>>>,
    child_pid: Arc<Mutex<Option<u32>>>,
}

#[derive(Default)]
struct HostState {
    runs: BTreeMap<String, LiveHostRun>,
    settled: BTreeMap<String, SubagentResultFile>,
}

pub struct SubagentHost {
    config: SubagentHostConfig,
    state: Arc<Mutex<HostState>>,
}

impl SubagentHost {
    pub fn new(config: SubagentHostConfig) -> Self {
        Self {
            config,
            state: Arc::new(Mutex::new(HostState::default())),
        }
    }

    pub fn active_count(&self) -> usize {
        self.state.lock().map(|s| s.runs.len()).unwrap_or(0)
    }

    pub fn active_runs_for(&self, parent_tid: &str) -> Vec<String> {
        self.state
            .lock()
            .map(|s| {
                s.runs
                    .values()
                    .filter(|r| r.parent_tid == parent_tid)
                    .map(|r| r.run_id.clone())
                    .collect()
            })
            .unwrap_or_default()
    }

    pub fn claims_for_owner(&self, parent_tid: &str) -> Vec<SubagentClaimSet> {
        self.state
            .lock()
            .map(|s| owner_claim_sets(&s, parent_tid))
            .unwrap_or_default()
    }

    #[allow(clippy::too_many_arguments)]
    pub fn handle_spawn(
        &self,
        events_dir: &Path,
        parent_tid: &str,
        run_id: &str,
        task_file_name: &str,
        workspace_root: &Path,
        is_worldline: bool,
        auto_approve_allowed: bool,
        extra_env: BTreeMap<String, String>,
    ) -> Result<(), String> {
        if !is_valid_run_id(run_id) {
            return Err("invalid run id".to_string());
        }
        let expected_name = subagent_task_file_name(parent_tid, run_id)
            .ok_or_else(|| "invalid subagent handoff identity".to_string())?;
        if task_file_name != expected_name
            || task_file_name.contains(['/', '\\'])
            || task_file_name.contains("..")
        {
            write_failed_result_best_effort(
                events_dir,
                parent_tid,
                run_id,
                "invalid subagent handoff identity",
            );
            return Err("invalid subagent handoff identity".to_string());
        }

        if is_worldline {
            let err = "subagents are disabled in worldline candidates";
            let _ = commit_subagent_admission(events_dir, parent_tid, run_id, 0, Err(err.into()));
            write_failed_result_best_effort(events_dir, parent_tid, run_id, err);
            return Err(err.to_string());
        }

        let task_path = events_dir.join(&expected_name);
        let task = match read_subagent_task_file(&task_path) {
            Ok(t) => t,
            Err(e) => {
                let _ =
                    commit_subagent_admission(events_dir, parent_tid, run_id, 0, Err(e.clone()));
                write_failed_result_best_effort(events_dir, parent_tid, run_id, &e);
                return Err(e);
            }
        };
        if task.parent_terminal_id != parent_tid || task.run_id != run_id {
            let err = "subagent task identity mismatch";
            let _ = commit_subagent_admission(
                events_dir,
                parent_tid,
                run_id,
                task.created_at,
                Err(err.into()),
            );
            write_failed_result_best_effort(events_dir, parent_tid, run_id, err);
            return Err(err.to_string());
        }

        if let Err(err) = verify_cwd_inside_workspace(workspace_root, Path::new(&task.cwd)) {
            let _ = commit_subagent_admission(
                events_dir,
                parent_tid,
                run_id,
                task.created_at,
                Err(err.clone()),
            );
            write_failed_result_best_effort(events_dir, parent_tid, run_id, &err);
            return Err(err);
        }

        let key = format!("{parent_tid}/{run_id}");
        let killed = Arc::new(AtomicBool::new(false));
        let kill_reason = Arc::new(Mutex::new(None));
        let child_pid = Arc::new(Mutex::new(None));

        let proposal = {
            let mut st = self
                .state
                .lock()
                .map_err(|_| "subagent host lock poisoned".to_string())?;
            if st.runs.contains_key(&key) {
                return Ok(());
            }
            if st.runs.len() >= self.config.max_children {
                Err(format!(
                    "at most {} subagent runs at once",
                    self.config.max_children
                ))
            } else if let Some(hit) = overlapping_owner_claim(&st, parent_tid, &task.paths) {
                Err(hit)
            } else {
                st.runs.insert(
                    key.clone(),
                    LiveHostRun {
                        parent_tid: parent_tid.to_string(),
                        run_id: run_id.to_string(),
                        paths: task.paths.clone(),
                        events_dir: events_dir.to_path_buf(),
                        killed: Arc::clone(&killed),
                        kill_reason: Arc::clone(&kill_reason),
                        child_pid: Arc::clone(&child_pid),
                    },
                );
                let claims = owner_claim_sets(&st, parent_tid);
                let _ = write_subagent_claims_file(events_dir, parent_tid, &claims);
                Ok(())
            }
        };

        if let Err(ref reason) = proposal {
            let _ = commit_subagent_admission(
                events_dir,
                parent_tid,
                run_id,
                task.created_at,
                Err(reason.clone()),
            );
            write_failed_result_best_effort(events_dir, parent_tid, run_id, reason);
            return Err(reason.clone());
        }

        if let Err(reason) =
            commit_subagent_admission(events_dir, parent_tid, run_id, task.created_at, Ok(()))
        {
            self.remove_and_publish_claims(&key, parent_tid, events_dir);
            write_failed_result_best_effort(events_dir, parent_tid, run_id, &reason);
            return Err(reason);
        }

        let cfg = self.config.clone();
        let state_arc = Arc::clone(&self.state);
        let dir_owned = events_dir.to_path_buf();
        let tid_owned = parent_tid.to_string();
        let run_owned = run_id.to_string();
        std::thread::spawn(move || {
            let res_file = run_supervised_child(
                &cfg,
                &task,
                &task_path,
                &dir_owned,
                &tid_owned,
                auto_approve_allowed,
                &extra_env,
                &killed,
                &kill_reason,
                &child_pid,
            );
            write_subagent_marker(
                &dir_owned,
                subagent_settling_file_name(&tid_owned, &run_owned).as_deref(),
            );
            let _ = write_subagent_result_file(&dir_owned, &tid_owned, &res_file);
            remove_subagent_marker(
                &dir_owned,
                subagent_live_file_name(&tid_owned, &run_owned).as_deref(),
            );
            if let Ok(mut st) = state_arc.lock() {
                st.runs.remove(&key);
                st.settled.insert(key, res_file);
                let claims = owner_claim_sets(&st, &tid_owned);
                let _ = write_subagent_claims_file(&dir_owned, &tid_owned, &claims);
            }
        });

        Ok(())
    }

    pub fn kill_run(&self, parent_tid: &str, run_id: &str, reason: &str) -> bool {
        let key = format!("{parent_tid}/{run_id}");
        let (killed, kill_reason, pid_arc, events_dir) = {
            let Ok(st) = self.state.lock() else {
                return false;
            };
            let Some(run) = st.runs.get(&key) else {
                return false;
            };
            (
                Arc::clone(&run.killed),
                Arc::clone(&run.kill_reason),
                Arc::clone(&run.child_pid),
                run.events_dir.clone(),
            )
        };
        if let Ok(mut r) = kill_reason.lock() {
            *r = Some(reason.to_string());
        }
        killed.store(true, Ordering::Release);
        write_subagent_marker(
            &events_dir,
            subagent_settling_file_name(parent_tid, run_id).as_deref(),
        );
        if let Some(pid) = pid_arc.lock().ok().and_then(|g| *g) {
            terminate_pid_group(pid);
        }
        true
    }

    pub fn kill_owner_runs(&self, parent_tid: &str, reason: &str) -> usize {
        let ids = self.active_runs_for(parent_tid);
        ids.into_iter()
            .filter(|id| self.kill_run(parent_tid, id, reason))
            .count()
    }

    pub fn wait_for_run(
        &self,
        parent_tid: &str,
        run_id: &str,
        events_dir: &Path,
        timeout: Duration,
    ) -> Option<SubagentResultFile> {
        let key = format!("{parent_tid}/{run_id}");
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            if let Ok(st) = self.state.lock()
                && let Some(res) = st.settled.get(&key)
            {
                return Some(res.clone());
            }
            if let Ok(Some(res)) = read_subagent_result_file(events_dir, parent_tid, run_id) {
                return Some(res);
            }
            std::thread::sleep(Duration::from_millis(25));
        }
        None
    }

    fn remove_and_publish_claims(&self, key: &str, parent_tid: &str, events_dir: &Path) {
        if let Ok(mut st) = self.state.lock() {
            st.runs.remove(key);
            let claims = owner_claim_sets(&st, parent_tid);
            let _ = write_subagent_claims_file(events_dir, parent_tid, &claims);
        }
    }
}

fn owner_claim_sets(st: &HostState, parent_tid: &str) -> Vec<SubagentClaimSet> {
    st.runs
        .values()
        .filter(|r| r.parent_tid == parent_tid && !r.paths.is_empty())
        .map(|r| SubagentClaimSet {
            run_id: r.run_id.clone(),
            paths: r.paths.clone(),
        })
        .collect()
}

fn overlapping_owner_claim(st: &HostState, parent_tid: &str, paths: &[String]) -> Option<String> {
    for run in st.runs.values() {
        if run.parent_tid != parent_tid {
            continue;
        }
        for p in paths {
            if let Some(hit) = run.paths.iter().find(|q| subagent_paths_overlap(p, q)) {
                return Some(format!(
                    "paths overlap running subagent {} ({hit})",
                    run.run_id
                ));
            }
        }
    }
    None
}

fn verify_cwd_inside_workspace(workspace_root: &Path, cwd: &Path) -> Result<(), String> {
    let canon_root = fs::canonicalize(workspace_root)
        .map_err(|_| "cannot verify parent workspace".to_string())?;
    let canon_cwd =
        fs::canonicalize(cwd).map_err(|_| "cannot verify path overlap (cwd)".to_string())?;
    if !canon_cwd.starts_with(&canon_root) {
        return Err("subagent cwd outside parent workspace".to_string());
    }
    Ok(())
}

fn write_failed_result_best_effort(events_dir: &Path, parent_tid: &str, run_id: &str, err: &str) {
    if !is_valid_run_id(run_id) {
        return;
    }
    let file = SubagentResultFile {
        version: 1,
        run_id: run_id.to_string(),
        outcome: SubagentOutcome::Failed,
        result: String::new(),
        error: Some(err.to_string()),
        flags: Vec::new(),
        touched: Vec::new(),
        settled_at: now_ms(),
    };
    let _ = write_subagent_result_file(events_dir, parent_tid, &file);
}

#[cfg(unix)]
fn terminate_pid_group(pid: u32) {
    let _ = Command::new("/bin/kill")
        .args(["-TERM", &format!("-{pid}")])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
}

#[cfg(not(unix))]
fn terminate_pid_group(pid: u32) {
    let _ = pid;
}

fn spawn_tail_reader<R: std::io::Read + Send + 'static>(
    mut reader: R,
    cap: usize,
) -> std::thread::JoinHandle<String> {
    std::thread::spawn(move || {
        let mut buf = Vec::new();
        let mut tmp = [0u8; 4096];
        loop {
            match reader.read(&mut tmp) {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    buf.extend_from_slice(&tmp[..n]);
                    if buf.len() > cap.saturating_mul(2) {
                        let keep_from = buf.len() - cap;
                        buf.drain(..keep_from);
                    }
                }
            }
        }
        if buf.len() > cap {
            let mut start = buf.len() - cap;
            while start < buf.len() && (buf[start] & 0b1100_0000) == 0b1000_0000 {
                start += 1;
            }
            buf.drain(..start);
        }
        String::from_utf8_lossy(&buf).into_owned()
    })
}

fn extract_last_frame(stdout: &str) -> Option<selt_shared::subagent_wire::SubagentResultFrame> {
    for line in stdout.lines().rev() {
        let trimmed = line.trim();
        if trimmed.starts_with(SUBAGENT_RESULT_PREFIX)
            && let Some(frame) = parse_subagent_result_frame(trimmed)
        {
            return Some(frame);
        }
    }
    None
}

#[allow(clippy::too_many_arguments)]
fn run_supervised_child(
    cfg: &SubagentHostConfig,
    task: &SubagentTaskFile,
    task_path: &Path,
    events_dir: &Path,
    parent_tid: &str,
    auto_approve_allowed: bool,
    extra_env: &BTreeMap<String, String>,
    killed: &AtomicBool,
    kill_reason: &Mutex<Option<String>>,
    child_pid: &Mutex<Option<u32>>,
) -> SubagentResultFile {
    let child_tid = subagent_child_tid(parent_tid, &task.run_id);
    let max_attempts = cfg.max_attempts.max(1);
    let mut last_err = "subagent spawn failed".to_string();

    for attempt in 0..max_attempts {
        if killed.load(Ordering::Acquire) {
            let reason = kill_reason
                .lock()
                .ok()
                .and_then(|g| g.clone())
                .unwrap_or_else(|| "killed".into());
            return SubagentResultFile {
                version: 1,
                run_id: task.run_id.clone(),
                outcome: SubagentOutcome::Killed,
                result: String::new(),
                error: Some(reason),
                flags: Vec::new(),
                touched: Vec::new(),
                settled_at: now_ms(),
            };
        }

        let mut cmd = Command::new(&cfg.core_binary);
        cmd.arg("--subagent-task")
            .arg(task_path)
            .current_dir(&task.cwd)
            .env_clear()
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let extra_pairs: Vec<(&str, &str)> = extra_env
            .iter()
            .filter(|(k, _)| !k.starts_with("PI_"))
            .map(|(k, v)| (k.as_str(), v.as_str()))
            .collect();
        for (k, v) in crate::terminal::sanitize_child_env(&extra_pairs) {
            if !k.starts_with("SELT_CORE_SESSION_") {
                cmd.env(k, v);
            }
        }
        cmd.env("SELT_EVENTS_DIR", events_dir);
        cmd.env("SELT_TERMINAL_ID", &child_tid);
        cmd.env("SELT_CORE_SUBAGENT_DEPTH", task.depth.to_string());
        if auto_approve_allowed && task.permission_mode == "always" {
            cmd.env("SELT_CORE_APPROVE", "all");
        } else {
            cmd.env_remove("SELT_CORE_APPROVE");
        }
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt as _;
            cmd.process_group(0);
        }

        let mut child: Child = match cmd.spawn() {
            Ok(c) => c,
            Err(e) => {
                last_err = format!("spawn failed: {e}");
                if attempt + 1 < max_attempts && !killed.load(Ordering::Acquire) {
                    let wait = cfg.backoff_ms.get(attempt).copied().unwrap_or(500);
                    std::thread::sleep(Duration::from_millis(wait));
                    continue;
                }
                break;
            }
        };

        if let Ok(mut g) = child_pid.lock() {
            *g = Some(child.id());
        }
        let h_out = child
            .stdout
            .take()
            .map(|o| spawn_tail_reader(o, SUBAGENT_STDOUT_CAP_BYTES));
        let h_err = child
            .stderr
            .take()
            .map(|e| spawn_tail_reader(e, SUBAGENT_STDERR_CAP_BYTES));

        let status = loop {
            if killed.load(Ordering::Acquire) {
                let _ = child.kill();
            }
            match child.try_wait() {
                Ok(Some(s)) => break Ok(s),
                Ok(None) => std::thread::sleep(Duration::from_millis(20)),
                Err(e) => break Err(e),
            }
        };
        if let Ok(mut g) = child_pid.lock() {
            *g = None;
        }
        let stdout = h_out.and_then(|h| h.join().ok()).unwrap_or_default();
        let stderr = h_err.and_then(|h| h.join().ok()).unwrap_or_default();

        if killed.load(Ordering::Acquire) {
            let reason = kill_reason
                .lock()
                .ok()
                .and_then(|g| g.clone())
                .unwrap_or_else(|| "killed".into());
            return SubagentResultFile {
                version: 1,
                run_id: task.run_id.clone(),
                outcome: SubagentOutcome::Killed,
                result: String::new(),
                error: Some(reason),
                flags: Vec::new(),
                touched: Vec::new(),
                settled_at: now_ms(),
            };
        }

        if let Some(frame) = extract_last_frame(&stdout) {
            if frame.ok {
                let raw_text = frame.result.unwrap_or_default();
                let scanned = scan_subagent_output(&raw_text);
                return SubagentResultFile {
                    version: 1,
                    run_id: task.run_id.clone(),
                    outcome: SubagentOutcome::Settled,
                    result: scanned.text,
                    error: None,
                    flags: scanned.flags,
                    touched: BTreeSet::new().into_iter().collect(),
                    settled_at: now_ms(),
                };
            }
            last_err = frame.error.unwrap_or_else(|| "subagent failed".into());
            return SubagentResultFile {
                version: 1,
                run_id: task.run_id.clone(),
                outcome: SubagentOutcome::Failed,
                result: String::new(),
                error: Some(last_err),
                flags: Vec::new(),
                touched: Vec::new(),
                settled_at: now_ms(),
            };
        }

        let code_info = match status {
            Ok(s) => format!("exit {}", s.code().unwrap_or(-1)),
            Err(e) => e.to_string(),
        };
        let stderr_tail = stderr.lines().last().unwrap_or("").trim();
        last_err = if stderr_tail.is_empty() {
            format!("missing subagent result frame ({code_info})")
        } else {
            format!("missing subagent result frame ({code_info}): {stderr_tail}")
        };
        break;
    }

    SubagentResultFile {
        version: 1,
        run_id: task.run_id.clone(),
        outcome: SubagentOutcome::Failed,
        result: String::new(),
        error: Some(last_err),
        flags: Vec::new(),
        touched: Vec::new(),
        settled_at: now_ms(),
    }
}
