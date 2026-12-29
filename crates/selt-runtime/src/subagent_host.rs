//! Host supervisor for headless background `--subagent-task` child runs
//! (`v0.1.80:electron/subagents.ts`).

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::fs;
use std::io::{Read as _, Seek as _, SeekFrom};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::{Duration, Instant};

use selt_shared::durable_write::durable_atomic_write;
use selt_shared::now_ms;
use selt_shared::subagent_wire::{
    MAX_SUBAGENT_BRIEF_CHARS, MAX_SUBAGENT_TOUCHED, SUBAGENT_RESULT_PREFIX, SubagentClaimSet,
    SubagentOutcome, SubagentResultFile, SubagentTaskFile, commit_subagent_admission,
    is_valid_run_id, open_regular_readonly_nofollow, parse_subagent_result_frame,
    read_subagent_result_or_settled, read_subagent_task_file, remove_subagent_marker,
    scan_subagent_output, subagent_child_tid, subagent_live_file_name, subagent_paths_overlap,
    subagent_settling_file_name, subagent_task_file_name, truncate_utf8,
    write_subagent_claims_file, write_subagent_marker, write_subagent_result_file,
    write_subagent_task_file,
};

pub const SUBAGENT_MAX_ATTEMPTS: usize = 3;
pub const SUBAGENT_STDOUT_CAP_BYTES: usize = 256 * 1024;
pub const SUBAGENT_STDERR_CAP_BYTES: usize = 8 * 1024;
const MAX_SETTLED_RUNS: usize = 256;

#[derive(Debug, Clone)]
pub struct SubagentHostConfig {
    pub core_binary: PathBuf,
    pub max_attempts: usize,
    pub backoff_ms: Vec<u64>,
}

impl SubagentHostConfig {
    pub fn new(core_binary: impl Into<PathBuf>) -> Self {
        Self {
            core_binary: core_binary.into(),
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
    settling: BTreeSet<String>,
    settled: BTreeMap<String, SubagentResultFile>,
    settled_order: VecDeque<String>,
    unseen_settled: Vec<(String, SubagentResultFile)>,
}

impl HostState {
    fn record_settled(&mut self, key: String, res: SubagentResultFile) {
        if self.settled.insert(key.clone(), res).is_none() {
            self.settled_order.push_back(key);
        }
        while self.settled.len() > MAX_SETTLED_RUNS {
            let Some(oldest) = self.settled_order.pop_front() else {
                break;
            };
            self.settled.remove(&oldest);
        }
    }
}

pub struct SubagentHost {
    config: SubagentHostConfig,
    state: Arc<Mutex<HostState>>,
    settled_cv: Arc<Condvar>,
    claims_io_lock: Arc<Mutex<()>>,
}

impl SubagentHost {
    pub fn new(config: SubagentHostConfig) -> Self {
        Self {
            config,
            state: Arc::new(Mutex::new(HostState::default())),
            settled_cv: Arc::new(Condvar::new()),
            claims_io_lock: Arc::new(Mutex::new(())),
        }
    }

    /// Startup sweep removing stale `subagent-live-*` / `subagent-settling-*` markers
    /// left behind by a crashed host process.
    pub fn sweep_stale_markers(events_dir: &Path) -> usize {
        let Ok(entries) = fs::read_dir(events_dir) else {
            return 0;
        };
        let mut removed = 0;
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            if name.starts_with("subagent-")
                && (name.ends_with(".live")
                    || name.ends_with(".settling")
                    || name.ends_with(".commit.lock"))
                && fs::remove_file(entry.path()).is_ok()
            {
                removed += 1;
            }
        }
        removed
    }

    /// Drain newly settled `(parent_tid, result)` pairs for UI/Plan Board notifications.
    pub fn drain_settled_notifications(&self) -> Vec<(String, SubagentResultFile)> {
        self.state
            .lock()
            .map(|mut s| std::mem::take(&mut s.unseen_settled))
            .unwrap_or_default()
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

    /// Atomically persist a rejection decision and best-effort failed result file so the
    /// waiting parent `selt-agent` receives the real rejection reason immediately instead
    /// of stalling until admission timeout.
    pub fn reject_spawn(
        events_dir: &Path,
        parent_tid: &str,
        run_id: &str,
        task_created_at: u64,
        reason: &str,
    ) {
        let _ = commit_subagent_admission(
            events_dir,
            parent_tid,
            run_id,
            task_created_at,
            Err(reason.to_string()),
        );
        write_failed_result_best_effort(events_dir, parent_tid, run_id, reason);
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
        board_context: Option<&str>,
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
            Self::reject_spawn(events_dir, parent_tid, run_id, 0, err);
            return Err(err.to_string());
        }

        let task_path = events_dir.join(&expected_name);
        let mut task = match read_subagent_task_file(&task_path) {
            Ok(t) => t,
            Err(e) => {
                Self::reject_spawn(events_dir, parent_tid, run_id, 0, &e);
                return Err(e);
            }
        };
        if task.parent_terminal_id != parent_tid || task.run_id != run_id {
            let err = "subagent task identity mismatch";
            Self::reject_spawn(events_dir, parent_tid, run_id, task.created_at, err);
            return Err(err.to_string());
        }

        if let Err(err) = verify_cwd_inside_workspace(workspace_root, Path::new(&task.cwd)) {
            Self::reject_spawn(events_dir, parent_tid, run_id, task.created_at, &err);
            return Err(err);
        }

        let mut brief_modified = false;
        if let Some(prev_id) = task.resume_run_id.as_deref()
            && !task.brief.contains("Resumed from previous subagent run ")
        {
            let prev_key = format!("{parent_tid}/{prev_id}");
            let prior = self
                .state
                .lock()
                .ok()
                .and_then(|st| st.settled.get(&prev_key).cloned())
                .or_else(|| {
                    read_subagent_result_or_settled(events_dir, parent_tid, prev_id)
                        .ok()
                        .flatten()
                });
            if let Some(prev) = prior {
                const MIN_RESUMED_CTX_CHARS: usize = 128;
                const MAX_HOST_RESUMED_BODY_CHARS: usize = 6_000;
                const MAX_SHOWN_TOUCHED: usize = 20;
                let sep = "\n\n";
                let avail_chars = MAX_SUBAGENT_BRIEF_CHARS
                    .saturating_sub(task.brief.chars().count())
                    .saturating_sub(sep.len());
                if avail_chars >= MIN_RESUMED_CTX_CHARS {
                    let mut lines = vec![format!(
                        "Resumed from previous subagent run {} ({}):",
                        prev.run_id,
                        prev.outcome.as_str()
                    )];
                    if !prev.touched.is_empty() {
                        let shown = prev.touched.len().min(MAX_SHOWN_TOUCHED);
                        let mut touched_line = format!(
                            "Previous touched files: {}",
                            prev.touched[..shown].join(", ")
                        );
                        let hidden = prev.touched.len().saturating_sub(shown);
                        if hidden > 0 {
                            touched_line.push_str(&format!(" (+{hidden} more)"));
                        }
                        lines.push(touched_line);
                    }
                    let body = if !prev.result.trim().is_empty() {
                        Some(prev.result.trim())
                    } else {
                        prev.error
                            .as_deref()
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                    };
                    if let Some(body) = body {
                        let prefix_len: usize = lines.iter().map(|l| l.chars().count() + 1).sum();
                        let label = "Previous output:\n";
                        let body_budget = avail_chars
                            .saturating_sub(prefix_len)
                            .saturating_sub(label.chars().count())
                            .min(MAX_HOST_RESUMED_BODY_CHARS);
                        if body_budget >= 32 {
                            let excerpt: String = body.chars().take(body_budget).collect();
                            lines.push(format!("{label}{excerpt}"));
                        }
                    }
                    let mut section = lines.join("\n");
                    if section.chars().count() > avail_chars {
                        section = section.chars().take(avail_chars).collect();
                        section = section.trim_end().to_string();
                    }
                    if !section.is_empty() {
                        task.brief.push_str(sep);
                        task.brief.push_str(&section);
                        brief_modified = true;
                    }
                }
            }
        }

        if let Some(ctx) = board_context.map(str::trim).filter(|s| !s.is_empty()) {
            const MAX_INJECTED_BOARD_CTX_BYTES: usize = 3_072;
            const MIN_INJECTED_BOARD_CTX_CHARS: usize = 128;
            let sep = "\n\n";
            let avail_chars = MAX_SUBAGENT_BRIEF_CHARS
                .saturating_sub(task.brief.chars().count())
                .saturating_sub(sep.len());
            if avail_chars >= MIN_INJECTED_BOARD_CTX_CHARS {
                let mut bounded = truncate_utf8(ctx, MAX_INJECTED_BOARD_CTX_BYTES);
                if bounded.chars().count() > avail_chars {
                    bounded = bounded.chars().take(avail_chars).collect();
                    bounded = bounded.trim_end().to_string();
                }
                if !bounded.is_empty() {
                    task.brief.push_str(sep);
                    task.brief.push_str(&bounded);
                    brief_modified = true;
                }
            }
        }

        if brief_modified && let Err(err) = write_subagent_task_file(events_dir, &task) {
            Self::reject_spawn(events_dir, parent_tid, run_id, task.created_at, &err);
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
            if st.runs.contains_key(&key) || st.settling.contains(&key) {
                return Ok(());
            }
            if let Some(hit) = overlapping_owner_claim(&st, parent_tid, &task.paths) {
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
                Ok(())
            }
        };

        if let Err(reason) = proposal {
            Self::reject_spawn(events_dir, parent_tid, run_id, task.created_at, &reason);
            return Err(reason);
        }
        self.publish_owner_claims(events_dir, parent_tid);

        if let Err(reason) =
            commit_subagent_admission(events_dir, parent_tid, run_id, task.created_at, Ok(()))
        {
            self.remove_and_publish_claims(&key, parent_tid, events_dir);
            write_failed_result_best_effort(events_dir, parent_tid, run_id, &reason);
            return Err(reason);
        }

        let cfg = self.config.clone();
        let state_arc = Arc::clone(&self.state);
        let settled_cv = Arc::clone(&self.settled_cv);
        let claims_io_lock = Arc::clone(&self.claims_io_lock);
        let dir_owned = events_dir.to_path_buf();
        let tid_owned = parent_tid.to_string();
        let run_owned = run_id.to_string();
        std::thread::spawn(move || {
            struct RunCleanupGuard {
                state: Arc<Mutex<HostState>>,
                settled_cv: Arc<Condvar>,
                key: Option<String>,
            }
            impl Drop for RunCleanupGuard {
                fn drop(&mut self) {
                    if let Some(key) = self.key.take() {
                        if let Ok(mut st) = self.state.lock() {
                            st.runs.remove(&key);
                            st.settling.remove(&key);
                        }
                        self.settled_cv.notify_all();
                    }
                }
            }
            let mut cleanup_guard = RunCleanupGuard {
                state: Arc::clone(&state_arc),
                settled_cv: Arc::clone(&settled_cv),
                key: Some(key.clone()),
            };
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
            let sibling_conflicts = if let Ok(mut st) = state_arc.lock() {
                let sibling_conflicts =
                    detect_sibling_conflicts(&st, &tid_owned, &run_owned, &res_file.touched);
                st.runs.remove(&key);
                st.settling.insert(key.clone());
                Some(sibling_conflicts)
            } else {
                None
            };
            if let Some(sibling_conflicts) = sibling_conflicts {
                publish_owner_claims_with(&claims_io_lock, &state_arc, &dir_owned, &tid_owned);
                let note = format_owner_mailbox_note(&res_file, &sibling_conflicts);
                let _ = append_owner_mailbox(&dir_owned, &tid_owned, &note);
            }
            let _ = write_subagent_result_file(&dir_owned, &tid_owned, &res_file);
            remove_subagent_marker(
                &dir_owned,
                subagent_live_file_name(&tid_owned, &run_owned).as_deref(),
            );
            remove_subagent_marker(
                &dir_owned,
                subagent_settling_file_name(&tid_owned, &run_owned).as_deref(),
            );
            if let Ok(mut st) = state_arc.lock() {
                st.settling.remove(&key);
                st.record_settled(key, res_file.clone());
                st.unseen_settled.push((tid_owned.clone(), res_file));
            }
            cleanup_guard.key = None;
            settled_cv.notify_all();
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
        write_subagent_marker(
            &events_dir,
            subagent_settling_file_name(parent_tid, run_id).as_deref(),
        );
        // Hold `pid_arc` across signaling so `run_supervised_child` cannot reap `pid`
        // (and allow OS PID recycling) while the signal is delivered. On Unix, send
        // graceful SIGTERM first so the child can reap any background commands, then
        // escalate to SIGKILL after a brief grace window if still unreaped.
        #[cfg(unix)]
        let signaled_pid = if let Ok(g) = pid_arc.lock() {
            killed.store(true, Ordering::Release);
            if let Some(pid) = *g {
                let _ = selt_shared::kill_process_group(pid, false);
                Some(pid)
            } else {
                None
            }
        } else {
            killed.store(true, Ordering::Release);
            None
        };
        #[cfg(unix)]
        if let Some(pid) = signaled_pid {
            let pid_arc_escalate = Arc::clone(&pid_arc);
            if std::thread::Builder::new()
                .name("selt-subagent-kill-escalate".into())
                .spawn(move || {
                    std::thread::sleep(Duration::from_millis(450));
                    if let Ok(g) = pid_arc_escalate.lock()
                        && *g == Some(pid)
                    {
                        let _ = selt_shared::kill_process_group(pid, true);
                    }
                })
                .is_err()
                && let Ok(g) = pid_arc.lock()
                && *g == Some(pid)
            {
                let _ = selt_shared::kill_process_group(pid, true);
            }
        }
        #[cfg(not(unix))]
        if let Ok(g) = pid_arc.lock() {
            killed.store(true, Ordering::Release);
            if let Some(pid) = *g {
                let _ = selt_shared::kill_process_group(pid, true);
            }
        } else {
            killed.store(true, Ordering::Release);
        }
        true
    }

    /// UI-thread-safe async variant of [`kill_run`]: checks whether the run is active
    /// and marks `killed = true` immediately under lock, then performs marker writes,
    /// `SIGTERM`, and `450ms` `SIGKILL` escalation on a background thread.
    pub fn kill_run_async(&self, parent_tid: &str, run_id: &str, reason: &str) -> bool {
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
        if killed.swap(true, Ordering::AcqRel) {
            return true;
        }
        let parent_owned = parent_tid.to_string();
        let run_owned = run_id.to_string();
        let execute = move || {
            #[cfg(unix)]
            let signaled_pid = if let Ok(g) = pid_arc.lock() {
                if let Some(pid) = *g {
                    // Only write `.settling` while holding `pid_arc` for a live, unreaped
                    // child so a completed run's cleanup cannot be raced into leaving a
                    // stale `.settling` marker behind.
                    write_subagent_marker(
                        &events_dir,
                        subagent_settling_file_name(&parent_owned, &run_owned).as_deref(),
                    );
                    let _ = selt_shared::kill_process_group(pid, false);
                    Some(pid)
                } else {
                    None
                }
            } else {
                None
            };
            #[cfg(unix)]
            if let Some(pid) = signaled_pid {
                std::thread::sleep(Duration::from_millis(450));
                if let Ok(g) = pid_arc.lock()
                    && *g == Some(pid)
                {
                    let _ = selt_shared::kill_process_group(pid, true);
                }
            }
            #[cfg(not(unix))]
            if let Ok(g) = pid_arc.lock()
                && let Some(pid) = *g
            {
                write_subagent_marker(
                    &events_dir,
                    subagent_settling_file_name(&parent_owned, &run_owned).as_deref(),
                );
                let _ = selt_shared::kill_process_group(pid, true);
            }
        };
        if std::thread::Builder::new()
            .name("selt-subagent-kill".into())
            .spawn(execute)
            .is_err()
        {
            // Fallback inline if OS thread spawn failed so cancellation still completes.
            return self.kill_run(parent_tid, run_id, reason);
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
        let mut st = self.state.lock().ok()?;
        loop {
            if let Some(res) = st.settled.get(&key) {
                return Some(res.clone());
            }
            let still_running = st.runs.contains_key(&key) || st.settling.contains(&key);
            if !still_running {
                drop(st);
                if let Ok(Some(res)) =
                    read_subagent_result_or_settled(events_dir, parent_tid, run_id)
                {
                    return Some(res);
                }
                let now = Instant::now();
                if now >= deadline {
                    return None;
                }
                std::thread::sleep((deadline - now).min(Duration::from_millis(50)));
                st = self.state.lock().ok()?;
                continue;
            }
            let now = Instant::now();
            if now >= deadline {
                return None;
            }
            let wait_dur = (deadline - now).min(Duration::from_millis(250));
            let (guard, _) = self.settled_cv.wait_timeout(st, wait_dur).ok()?;
            st = guard;
        }
    }

    fn publish_owner_claims(&self, events_dir: &Path, parent_tid: &str) {
        publish_owner_claims_with(&self.claims_io_lock, &self.state, events_dir, parent_tid);
    }

    fn remove_and_publish_claims(&self, key: &str, parent_tid: &str, events_dir: &Path) {
        if let Ok(mut st) = self.state.lock() {
            st.runs.remove(key);
        }
        self.publish_owner_claims(events_dir, parent_tid);
    }
}

/// Publishes the authoritative live claims snapshot for `parent_tid`.
///
/// Strict lock order: `claims_io_lock -> state` (and `state` is dropped before disk I/O),
/// preventing a delayed publisher from overwriting the file with a stale snapshot.
fn publish_owner_claims_with(
    claims_io_lock: &Mutex<()>,
    state: &Mutex<HostState>,
    events_dir: &Path,
    parent_tid: &str,
) {
    let Ok(_io) = claims_io_lock.lock() else {
        return;
    };
    let Ok(claims) = state.lock().map(|st| owner_claim_sets(&st, parent_tid)) else {
        return;
    };
    let _ = write_subagent_claims_file(events_dir, parent_tid, &claims);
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
        usage: None,
    };
    let _ = write_subagent_result_file(events_dir, parent_tid, &file);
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
                usage: None,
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

        let child_id = child.id();
        let killed_before_publish = {
            if let Ok(mut g) = child_pid.lock() {
                *g = Some(child_id);
            }
            killed.load(Ordering::Acquire)
        };
        let h_out = child
            .stdout
            .take()
            .map(|o| spawn_tail_reader(o, SUBAGENT_STDOUT_CAP_BYTES));
        let h_err = child
            .stderr
            .take()
            .map(|e| spawn_tail_reader(e, SUBAGENT_STDERR_CAP_BYTES));

        if killed_before_publish {
            let _ = selt_shared::kill_process_group(child_id, true);
            let _ = child.kill();
        }
        // Block in non-reaping `waitid(..., WEXITED | WNOWAIT)` on Unix so `child_id`
        // stays reserved until we clear `child_pid` and reap any surviving grandchildren
        // in `-child_id`, eliminating any PID-reuse window with `kill_run`.
        #[cfg(unix)]
        let status = {
            crate::process_cleanup::wait_child_unreaped_blocking(child_id);
            if let Ok(mut g) = child_pid.lock() {
                *g = None;
            }
            if killed.load(Ordering::Acquire) {
                let _ = selt_shared::kill_process_group(child_id, true);
            }
            child.wait()
        };
        #[cfg(not(unix))]
        let status = {
            let status = child.wait();
            if let Ok(mut g) = child_pid.lock() {
                *g = None;
            }
            if killed.load(Ordering::Acquire) {
                let _ = selt_shared::kill_process_group(child_id, true);
            }
            status
        };
        let stdout = h_out.and_then(|h| h.join().ok()).unwrap_or_default();
        let stderr = h_err.and_then(|h| h.join().ok()).unwrap_or_default();

        let touched =
            collect_child_touched_paths(events_dir, &child_tid, Some(Path::new(&task.cwd)));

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
                touched,
                settled_at: now_ms(),
                usage: collect_child_last_usage(events_dir, &child_tid),
            };
        }

        if let Some(frame) = extract_last_frame(&stdout) {
            let usage = frame
                .usage
                .or_else(|| collect_child_last_usage(events_dir, &child_tid));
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
                    touched,
                    settled_at: now_ms(),
                    usage,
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
                touched,
                settled_at: now_ms(),
                usage,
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
        touched: collect_child_touched_paths(events_dir, &child_tid, Some(Path::new(&task.cwd))),
        settled_at: now_ms(),
        usage: collect_child_last_usage(events_dir, &child_tid),
    }
}

/// Salvage the latest `usageTotals` snapshot emitted by a child subagent's sidecar JSONL
/// (used when a child crashes, times out, or is SIGKILLed without a result frame).
pub fn collect_child_last_usage(
    events_dir: &Path,
    child_tid: &str,
) -> Option<selt_shared::usage::UsageTotals> {
    const MAX_USAGE_TAIL_BYTES: u64 = 256 * 1024;
    let path = events_dir.join(format!("{child_tid}.jsonl"));
    let mut file = open_regular_readonly_nofollow(&path).ok()?;
    let len = file.metadata().ok()?.len();
    if len > MAX_USAGE_TAIL_BYTES {
        file.seek(SeekFrom::Start(len - MAX_USAGE_TAIL_BYTES))
            .ok()?;
    }
    let mut buf = Vec::new();
    file.take(MAX_USAGE_TAIL_BYTES.saturating_add(1))
        .read_to_end(&mut buf)
        .ok()?;
    let raw = String::from_utf8_lossy(&buf);
    for line in raw.lines().rev() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Ok(val) = serde_json::from_str::<serde_json::Value>(trimmed) else {
            continue;
        };
        if val.get("type").and_then(serde_json::Value::as_str) != Some("agent_settings") {
            continue;
        }
        if let Some(totals) = val
            .get("usageTotals")
            .or_else(|| val.get("usage_totals"))
            .and_then(|v| serde_json::from_value(v.clone()).ok())
        {
            return Some(totals);
        }
    }
    None
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct ChildSidecarSummary {
    pub touched_paths: Vec<String>,
    pub bash_checks_passed: usize,
    pub bash_checks_failed: usize,
    pub end_offset: u64,
}

/// Heuristic check for whether a project-relative path looks like a test file.
pub fn is_likely_test_path(rel_path: &str) -> bool {
    let normalized = rel_path.replace('\\', "/");
    let orig_segments: Vec<&str> = normalized.split('/').filter(|s| !s.is_empty()).collect();
    if orig_segments.is_empty() {
        return false;
    }
    let orig_file = orig_segments[orig_segments.len() - 1];
    let lower_file = orig_file.to_ascii_lowercase();
    let ext = lower_file.rsplit_once('.').map(|(_, e)| e);
    let is_doc_or_config = matches!(
        ext,
        Some("md" | "txt" | "rst" | "yaml" | "yml" | "json" | "toml" | "xml" | "html" | "css")
    );
    if !is_doc_or_config
        && orig_segments[..orig_segments.len().saturating_sub(1)]
            .iter()
            .any(|dir| {
                matches!(
                    dir.to_ascii_lowercase().as_str(),
                    "test" | "tests" | "__tests__" | "spec" | "specs"
                )
            })
    {
        return true;
    }
    if is_doc_or_config {
        return false;
    }
    // Preserve CamelCase word boundaries for JVM / .NET conventions (avoids Contest.java, Latest.kt).
    if orig_file.ends_with("Test.java")
        || orig_file.ends_with("Tests.java")
        || orig_file.ends_with("Test.kt")
        || orig_file.ends_with("Tests.kt")
        || orig_file.ends_with("Test.cs")
        || orig_file.ends_with("Tests.cs")
    {
        return true;
    }
    let stem = lower_file
        .rsplit_once('.')
        .map_or(lower_file.as_str(), |(s, _)| s);
    if stem == "test"
        || stem == "tests"
        || stem.ends_with("_test")
        || stem.ends_with("_tests")
        || stem.ends_with(".test")
        || stem.ends_with(".tests")
        || stem.ends_with("_spec")
        || stem.ends_with(".spec")
        || stem.starts_with("tests_")
    {
        return true;
    }
    if stem.starts_with("test_") {
        let is_support = [
            "_helper",
            "_helpers",
            "_util",
            "_utils",
            "_fixture",
            "_fixtures",
            "_hooks",
            "_support",
            "_mock",
            "_mocks",
        ]
        .iter()
        .any(|suffix| stem.ends_with(suffix));
        return !is_support;
    }
    false
}

/// Compute the exact byte offset of the end of complete JSONL lines in
/// `<events_dir>/<child_tid>.jsonl`, rewinding past any trailing incomplete write.
pub fn sidecar_complete_eof_offset(events_dir: &Path, child_tid: &str) -> u64 {
    let path = events_dir.join(format!("{child_tid}.jsonl"));
    let Ok(mut file) = open_regular_readonly_nofollow(&path) else {
        return 0;
    };
    let len = file.metadata().map(|m| m.len()).unwrap_or(0);
    if len == 0 {
        return 0;
    }
    let tail_len = len.min(64 * 1024);
    let tail_start = len - tail_len;
    if tail_start > 0 && file.seek(SeekFrom::Start(tail_start)).is_err() {
        return 0;
    }
    let mut buf = Vec::with_capacity(tail_len as usize);
    if file
        .take(tail_len.saturating_add(1))
        .read_to_end(&mut buf)
        .is_err()
        || buf.is_empty()
    {
        return tail_start;
    }
    tail_start.saturating_add(complete_jsonl_consumed_len(&buf))
}

fn complete_jsonl_consumed_len(bytes: &[u8]) -> u64 {
    if bytes.is_empty() {
        return 0;
    }
    if bytes.ends_with(b"\n") {
        return bytes.len() as u64;
    }
    let tail_start = bytes
        .iter()
        .rposition(|&b| b == b'\n')
        .map_or(0, |pos| pos + 1);
    let tail_complete = std::str::from_utf8(&bytes[tail_start..])
        .ok()
        .map(str::trim)
        .is_some_and(|s| s.is_empty() || serde_json::from_str::<serde_json::Value>(s).is_ok());
    if tail_complete {
        bytes.len() as u64
    } else {
        tail_start as u64
    }
}

fn clean_rel_display(raw: &str) -> Option<String> {
    let normalized = raw.replace('\\', "/");
    let mut parts: Vec<&str> = Vec::new();
    for seg in normalized.split('/') {
        if seg.is_empty() || seg == "." {
            continue;
        }
        parts.push(seg);
    }
    if parts.is_empty() {
        None
    } else {
        Some(parts.join("/"))
    }
}

fn normalize_child_touched_path(
    raw: &str,
    root: Option<&Path>,
    canon_root: Option<&Path>,
) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let candidate = Path::new(trimmed);
    if candidate.is_absolute() {
        let mut rel = canon_root
            .and_then(|r| candidate.strip_prefix(r).ok())
            .or_else(|| root.and_then(|r| candidate.strip_prefix(r).ok()))
            .map(Path::to_path_buf);
        if rel.is_none()
            && let Some(cr) = canon_root
        {
            if let Ok(canon_cand) = fs::canonicalize(candidate)
                && let Ok(s) = canon_cand.strip_prefix(cr)
            {
                rel = Some(s.to_path_buf());
            } else if let (Some(parent), Some(fname)) = (candidate.parent(), candidate.file_name())
                && let Ok(canon_parent) = fs::canonicalize(parent)
            {
                let joined = canon_parent.join(fname);
                if let Ok(s) = joined.strip_prefix(cr) {
                    rel = Some(s.to_path_buf());
                }
            }
        }
        return match rel {
            Some(p) => clean_rel_display(&p.to_string_lossy()),
            None => Some(trimmed.to_string()),
        };
    }
    clean_rel_display(trimmed)
}

/// Summarize distinct mutated paths and bash check outcomes recorded in a child's sidecar JSONL.
///
/// When `workspace_root` points to an existing directory, absolute paths inside the workspace are
/// normalized to relative forward-slash paths and transient scratch files created via `write_file`
/// that no longer exist on disk are filtered out (while preserving edits/deletions/renames of
/// pre-existing files).
pub fn collect_child_sidecar_summary(
    events_dir: &Path,
    child_tid: &str,
    workspace_root: Option<&Path>,
) -> ChildSidecarSummary {
    collect_child_sidecar_summary_from_offset(events_dir, child_tid, workspace_root, 0)
}

/// Same as [`collect_child_sidecar_summary`], scanning only bytes appended at or after
/// `byte_offset` (resetting to `0` if the file was truncated or rotated).
pub fn collect_child_sidecar_summary_from_offset(
    events_dir: &Path,
    child_tid: &str,
    workspace_root: Option<&Path>,
    byte_offset: u64,
) -> ChildSidecarSummary {
    const MAX_SIDECAR_SCAN_BYTES: u64 = 4 * 1024 * 1024;
    let path = events_dir.join(format!("{child_tid}.jsonl"));
    let Ok(mut file) = open_regular_readonly_nofollow(&path) else {
        return ChildSidecarSummary::default();
    };
    let file_len = file.metadata().map(|m| m.len()).unwrap_or(0);
    let mut start_offset = if byte_offset > 0 && byte_offset <= file_len {
        byte_offset
    } else {
        0
    };
    if file_len.saturating_sub(start_offset) > MAX_SIDECAR_SCAN_BYTES {
        start_offset = file_len - MAX_SIDECAR_SCAN_BYTES;
    }
    if start_offset > 0 && file.seek(SeekFrom::Start(start_offset)).is_err() {
        return ChildSidecarSummary::default();
    }
    let mut bytes = Vec::new();
    if file
        .take(MAX_SIDECAR_SCAN_BYTES.saturating_add(1))
        .read_to_end(&mut bytes)
        .is_err()
    {
        return ChildSidecarSummary::default();
    }
    let end_offset = start_offset.saturating_add(complete_jsonl_consumed_len(&bytes));
    let raw = String::from_utf8_lossy(&bytes);
    let active_root = workspace_root.filter(|p| !p.as_os_str().is_empty() && p.is_dir());
    let canon_root = active_root.and_then(|r| fs::canonicalize(r).ok());
    let max_tracked = MAX_SUBAGENT_TOUCHED.saturating_mul(2);
    let mut order: Vec<String> = Vec::new();
    // Value is `true` iff the first recorded mutation on this path was `write_file`.
    let mut first_op_was_write: BTreeMap<String, bool> = BTreeMap::new();
    let mut summary = ChildSidecarSummary {
        end_offset,
        ..ChildSidecarSummary::default()
    };
    for line in raw.lines() {
        let Ok(val) = serde_json::from_str::<serde_json::Value>(line.trim()) else {
            continue;
        };
        if val.get("type").and_then(|v| v.as_str()) != Some("tool_end") {
            continue;
        }
        let ok = val.get("ok").and_then(|v| v.as_bool()) == Some(true);
        let tool = val.get("name").and_then(|v| v.as_str()).unwrap_or("");
        if tool == "bash" {
            if ok {
                summary.bash_checks_passed += 1;
            } else {
                summary.bash_checks_failed += 1;
            }
            continue;
        }
        if !ok
            || !matches!(
                tool,
                "edit" | "edit_file" | "write_file" | "patch" | "delete_file" | "rename_file"
            )
        {
            continue;
        }
        if let Some(raw_p) = val.get("path").and_then(|v| v.as_str())
            && let Some(norm) =
                normalize_child_touched_path(raw_p, active_root, canon_root.as_deref())
            && !first_op_was_write.contains_key(&norm)
            && order.len() < max_tracked
        {
            first_op_was_write.insert(norm.clone(), tool == "write_file");
            order.push(norm);
        }
    }
    for norm in order {
        if summary.touched_paths.len() >= MAX_SUBAGENT_TOUCHED {
            break;
        }
        if let Some(root) = active_root {
            let created_by_write = first_op_was_write.get(&norm).copied().unwrap_or(false);
            let disk_path = if Path::new(&norm).is_absolute() {
                PathBuf::from(&norm)
            } else {
                root.join(&norm)
            };
            let exists = fs::symlink_metadata(&disk_path).is_ok();
            if created_by_write && !exists {
                continue;
            }
        }
        summary.touched_paths.push(norm);
    }
    summary
}

/// Extract distinct mutated paths recorded in a child subagent's sidecar JSONL.
pub fn collect_child_touched_paths(
    events_dir: &Path,
    child_tid: &str,
    workspace_root: Option<&Path>,
) -> Vec<String> {
    collect_child_sidecar_summary(events_dir, child_tid, workspace_root).touched_paths
}

fn detect_sibling_conflicts(
    st: &HostState,
    parent_tid: &str,
    self_run_id: &str,
    touched: &[String],
) -> Vec<String> {
    let mut conflicts = Vec::new();
    for run in st.runs.values() {
        if run.parent_tid != parent_tid || run.run_id == self_run_id {
            continue;
        }
        for path in touched {
            if run
                .paths
                .iter()
                .any(|claim| subagent_paths_overlap(path, claim))
            {
                conflicts.push(format!("{path} overlaps sibling {}", run.run_id));
            }
        }
    }
    conflicts
}

fn format_owner_mailbox_note(res: &SubagentResultFile, conflicts: &[String]) -> String {
    let mut line = format!("[subagent {} {}]", res.run_id, res.outcome.as_str());
    if !res.touched.is_empty() {
        line.push_str(&format!(" touched: {}", res.touched.join(", ")));
    }
    if let Some(err) = &res.error {
        line.push_str(&format!(" error: {err}"));
    }
    if !conflicts.is_empty() {
        line.push_str(&format!(" CONFLICTS: {}", conflicts.join("; ")));
    }
    line
}

/// Append a bounded note to `<events_dir>/mailbox-<parent_tid>.txt` so the parent agent
/// observes child subagent completions and sibling conflict warnings on its next turn.
pub fn append_owner_mailbox(events_dir: &Path, parent_tid: &str, note: &str) -> Result<(), String> {
    const MAX_MAILBOX_BYTES: usize = 32 * 1024;
    static MAILBOX_LOCK: OnceLock<Mutex<()>> = OnceLock::new();
    let _guard = MAILBOX_LOCK
        .get_or_init(|| Mutex::new(()))
        .lock()
        .map_err(|_| "mailbox lock poisoned".to_string())?;

    let path = events_dir.join(format!("mailbox-{parent_tid}.txt"));
    let mut content = fs::read_to_string(&path).unwrap_or_default();
    if !content.is_empty() && !content.ends_with('\n') {
        content.push('\n');
    }
    content.push_str(note.trim());
    content.push('\n');
    if content.len() > MAX_MAILBOX_BYTES {
        let mut cut = content.len() - MAX_MAILBOX_BYTES;
        while cut < content.len() && !content.is_char_boundary(cut) {
            cut += 1;
        }
        content = content[cut..].to_string();
    }
    durable_atomic_write(&path, content.as_bytes()).map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use selt_shared::subagent_wire::{read_subagent_claims_file, write_subagent_task_file};
    use uuid::Uuid;

    fn dummy_run(parent_tid: &str, run_id: &str, paths: &[&str], dir: &Path) -> LiveHostRun {
        LiveHostRun {
            parent_tid: parent_tid.to_string(),
            run_id: run_id.to_string(),
            paths: paths.iter().map(|s| (*s).to_string()).collect(),
            events_dir: dir.to_path_buf(),
            killed: Arc::new(AtomicBool::new(false)),
            kill_reason: Arc::new(Mutex::new(None)),
            child_pid: Arc::new(Mutex::new(None)),
        }
    }

    #[test]
    fn publish_owner_claims_never_overwrites_with_stale_snapshot() {
        let dir = std::env::temp_dir().join(format!("selt-claims-race-{}", Uuid::new_v4()));
        fs::create_dir_all(&dir).unwrap();

        let host = Arc::new(SubagentHost::new(SubagentHostConfig::new("/bin/false")));
        // Hold claims_io_lock to stall an earlier publisher before it writes to disk.
        let io_guard = host.claims_io_lock.lock().unwrap();

        {
            let mut st = host.state.lock().unwrap();
            st.runs.insert(
                "term-1/bg-stale".to_string(),
                dummy_run("term-1", "bg-stale", &["src/old.rs"], &dir),
            );
        }

        let host_bg = Arc::clone(&host);
        let dir_bg = dir.clone();
        let stalled_publisher = std::thread::spawn(move || {
            host_bg.publish_owner_claims(&dir_bg, "term-1");
        });

        // Give the background thread a moment to block on claims_io_lock.
        std::thread::sleep(Duration::from_millis(30));

        // While the publisher is blocked on claims_io_lock, bg-stale settles and bg-fresh starts.
        {
            let mut st = host.state.lock().unwrap();
            st.runs.remove("term-1/bg-stale");
            st.runs.insert(
                "term-1/bg-fresh".to_string(),
                dummy_run("term-1", "bg-fresh", &["src/new.rs"], &dir),
            );
        }

        // Release claims_io_lock; the previously stalled publisher must read fresh state inside the lock.
        drop(io_guard);
        stalled_publisher.join().unwrap();

        let on_disk = read_subagent_claims_file(&dir, "term-1")
            .unwrap()
            .expect("claims file should exist");
        assert_eq!(on_disk.len(), 1);
        assert_eq!(on_disk[0].run_id, "bg-fresh");
        assert_eq!(on_disk[0].paths, vec!["src/new.rs"]);

        // Removing the last run publishes an empty claim set cleanly.
        host.remove_and_publish_claims("term-1/bg-fresh", "term-1", &dir);
        let after = read_subagent_claims_file(&dir, "term-1").unwrap();
        assert!(after.is_none() || after.as_ref().is_some_and(Vec::is_empty));

        let _ = fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn wait_for_run_observes_cleared_claims_and_mailbox_immediately() {
        use std::os::unix::fs::PermissionsExt as _;

        let root = std::env::temp_dir().join(format!("selt-settle-order-{}", Uuid::new_v4()));
        let proj = root.join("proj");
        let events = root.join("events");
        fs::create_dir_all(&proj).unwrap();
        fs::create_dir_all(&events).unwrap();

        let mock_bin = root.join("mock-agent.sh");
        fs::write(
            &mock_bin,
            "#!/bin/sh\nprintf '%s\\n' 'SUBAGENT_RESULT {\"ok\":true,\"result\":\"done\"}'\n",
        )
        .unwrap();
        fs::set_permissions(&mock_bin, fs::Permissions::from_mode(0o755)).unwrap();

        let host = SubagentHost::new(SubagentHostConfig::new(&mock_bin));
        let task = SubagentTaskFile {
            version: 1,
            run_id: "bg-1".into(),
            task: "Finish".into(),
            brief: "Finish".into(),
            resume_run_id: None,
            provider: "openai".into(),
            model: "gpt-5.4".into(),
            protocol: "openai-responses".into(),
            effort: "medium".into(),
            paths: vec!["src/lib.rs".into()],
            permission_mode: "ask".into(),
            read_only: false,
            parent_terminal_id: "term-1".into(),
            cwd: proj.to_string_lossy().into_owned(),
            depth: 1,
            user_requested: false,
            created_at: 1,
        };
        let task_file = write_subagent_task_file(&events, &task).unwrap();
        host.handle_spawn(
            &events,
            "term-1",
            "bg-1",
            &task_file,
            &proj,
            false,
            false,
            BTreeMap::new(),
            None,
        )
        .unwrap();

        let res = host
            .wait_for_run("term-1", "bg-1", &events, Duration::from_secs(10))
            .expect("run should settle");
        assert_eq!(res.outcome, SubagentOutcome::Settled);

        let claims = read_subagent_claims_file(&events, "term-1").unwrap();
        assert!(
            claims.is_none() || claims.as_ref().is_some_and(Vec::is_empty),
            "settled run claim must already be cleared, got: {claims:?}"
        );
        let mailbox = fs::read_to_string(events.join("mailbox-term-1.txt"))
            .expect("mailbox note must already be written");
        assert!(
            mailbox.contains("[subagent bg-1 settled]"),
            "unexpected mailbox: {mailbox}"
        );

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn collect_child_last_usage_salvages_latest_agent_settings_usage() {
        let root = std::env::temp_dir().join(format!(
            "selt-subagent-usage-salvage-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        let path = root.join("term-1-bg-1.jsonl");
        let lines = [
            r#"{"type":"agent_settings","model":"openrouter/meta/muse-ember-1.1","usageTotals":{"inputTokens":500,"outputTokens":100,"turns":1,"costNanoUsd":2000000}}"#,
            r#"{"type":"tool_start","name":"bash"}"#,
            r#"{"type":"agent_settings","model":"openrouter/meta/muse-ember-1.1","usageTotals":{"inputTokens":1200,"outputTokens":300,"turns":2,"costNanoUsd":5500000}}"#,
            r#"{"type":"agent_settled","outcome":"failure"}"#,
        ]
        .join("\n");
        fs::write(&path, lines).unwrap();

        let salvaged = collect_child_last_usage(&root, "term-1-bg-1").unwrap();
        assert_eq!(salvaged.input_tokens, 1200);
        assert_eq!(salvaged.output_tokens, 300);
        assert_eq!(salvaged.turns, 2);
        assert_eq!(salvaged.cost_nano_usd, Some(5_500_000));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn collect_child_sidecar_summary_tracks_touched_paths_and_bash_checks() {
        let root =
            std::env::temp_dir().join(format!("selt-child-sidecar-summary-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        let path = root.join("term-child.jsonl");
        let lines = [
            "not valid json",
            r#"{"type":"tool_end","name":"edit_file","ok":true,"path":"src/a.rs"}"#,
            r#"{"type":"tool_end","name":"write_file","ok":true,"path":"src/a.rs"}"#,
            r#"{"type":"tool_end","name":"edit","ok":false,"path":"src/fail.rs"}"#,
            r#"{"type":"tool_end","name":"bash","ok":true}"#,
            r#"{"type":"tool_end","name":"bash","ok":false}"#,
            r#"{"type":"tool_end","name":"bash","ok":true}"#,
            r#"{"type":"tool_end","name":"delete_file","ok":true,"path":"src/old.rs"}"#,
            r#"{"type":"tool_start","name":"bash","ok":true}"#,
        ]
        .join("\n");
        fs::write(&path, lines).unwrap();

        let summary = collect_child_sidecar_summary(&root, "term-child", None);
        assert_eq!(summary.touched_paths, vec!["src/a.rs", "src/old.rs"]);
        assert_eq!(summary.bash_checks_passed, 2);
        assert_eq!(summary.bash_checks_failed, 1);
        assert_eq!(
            collect_child_touched_paths(&root, "term-child", None),
            summary.touched_paths
        );
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn collect_child_sidecar_summary_normalizes_workspace_paths_and_drops_deleted_scratch() {
        let root =
            std::env::temp_dir().join(format!("selt-child-sidecar-norm-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let events = root.join("events");
        let ws = root.join("ws");
        fs::create_dir_all(&events).unwrap();
        fs::create_dir_all(ws.join("src")).unwrap();
        fs::write(ws.join("src/real.rs"), "pub fn a() {}\n").unwrap();
        fs::write(ws.join("src/rel.rs"), "pub fn b() {}\n").unwrap();
        let canon_ws = fs::canonicalize(&ws).unwrap();

        let lines = [
            serde_json::json!({
                "type": "tool_end",
                "name": "edit_file",
                "ok": true,
                "path": canon_ws.join("src/real.rs").to_string_lossy(),
            }),
            serde_json::json!({
                "type": "tool_end",
                "name": "write_file",
                "ok": true,
                "path": "./src/./real.rs",
            }),
            serde_json::json!({
                "type": "tool_end",
                "name": "edit_file",
                "ok": true,
                "path": ws.join("src/rel.rs").to_string_lossy(),
            }),
            serde_json::json!({
                "type": "tool_end",
                "name": "write_file",
                "ok": true,
                "path": canon_ws.join("scratch-check.ts").to_string_lossy(),
            }),
            serde_json::json!({
                "type": "tool_end",
                "name": "write_file",
                "ok": true,
                "path": ws.join("uncanon-scratch.ts").to_string_lossy(),
            }),
            serde_json::json!({
                "type": "tool_end",
                "name": "write_file",
                "ok": true,
                "path": "tmp-created.ts",
            }),
            serde_json::json!({
                "type": "tool_end",
                "name": "delete_file",
                "ok": true,
                "path": "tmp-created.ts",
            }),
            serde_json::json!({
                "type": "tool_end",
                "name": "edit_file",
                "ok": true,
                "path": "src/edited-then-deleted.rs",
            }),
            serde_json::json!({
                "type": "tool_end",
                "name": "delete_file",
                "ok": true,
                "path": "src/edited-then-deleted.rs",
            }),
            serde_json::json!({
                "type": "tool_end",
                "name": "delete_file",
                "ok": true,
                "path": "src/removed.rs",
            }),
        ]
        .into_iter()
        .map(|v| serde_json::to_string(&v).unwrap())
        .collect::<Vec<_>>()
        .join("\n");
        fs::write(events.join("term-child.jsonl"), lines).unwrap();

        // Pass canonicalized workspace root too so un-canonicalized `ws.join("uncanon-scratch.ts")`
        // exercises the parent-directory canonicalization fallback for deleted scratch files.
        let summary = collect_child_sidecar_summary(&events, "term-child", Some(&canon_ws));
        assert_eq!(
            summary.touched_paths,
            vec![
                "src/real.rs",
                "src/rel.rs",
                "src/edited-then-deleted.rs",
                "src/removed.rs",
            ]
        );
        assert_eq!(
            collect_child_touched_paths(&events, "term-child", Some(&ws)),
            summary.touched_paths
        );

        // Incremental offset scanning skips round-1 events and only captures newly appended lines.
        let r1_end = summary.end_offset;
        assert!(r1_end > 0);
        let r2_line = format!(
            "\n{}\n",
            serde_json::to_string(&serde_json::json!({
                "type": "tool_end",
                "name": "edit_file",
                "ok": true,
                "path": "src/round2_test.rs",
            }))
            .unwrap()
        );
        let mut combined = fs::read_to_string(events.join("term-child.jsonl")).unwrap();
        combined.push_str(&r2_line);
        fs::write(events.join("term-child.jsonl"), combined).unwrap();
        let r2 = collect_child_sidecar_summary_from_offset(
            &events,
            "term-child",
            Some(&canon_ws),
            r1_end,
        );
        assert_eq!(r2.touched_paths, vec!["src/round2_test.rs"]);
        assert_eq!(r2.bash_checks_passed, 0);
        assert!(r2.end_offset > r1_end);

        // Partial trailing line does not advance end_offset past the incomplete write,
        // so once completed it is read cleanly on the next scan.
        let r2_end = r2.end_offset;
        let partial_fragment = "{\"type\":\"tool_end\",\"name\":\"patch\",\"ok\":true";
        let mut with_partial = fs::read_to_string(events.join("term-child.jsonl")).unwrap();
        with_partial.push_str(partial_fragment);
        fs::write(events.join("term-child.jsonl"), &with_partial).unwrap();
        let r_partial = collect_child_sidecar_summary_from_offset(
            &events,
            "term-child",
            Some(&canon_ws),
            r2_end,
        );
        assert!(r_partial.touched_paths.is_empty());
        assert_eq!(r_partial.end_offset, r2_end);
        assert_eq!(sidecar_complete_eof_offset(&events, "term-child"), r2_end);

        with_partial.push_str(",\"path\":\"src/patched.rs\"}\n");
        fs::write(events.join("term-child.jsonl"), &with_partial).unwrap();
        let r3 = collect_child_sidecar_summary_from_offset(
            &events,
            "term-child",
            Some(&canon_ws),
            r_partial.end_offset,
        );
        assert_eq!(r3.touched_paths, vec!["src/patched.rs"]);
        assert!(r3.end_offset > r2_end);

        // Test path heuristic across ecosystems (including Selt's own tests and false-positive guards).
        assert!(is_likely_test_path("pkg/lease_test.go"));
        assert!(is_likely_test_path("tests/integration.rs"));
        assert!(is_likely_test_path("apps/selt/src/tests.rs"));
        assert!(is_likely_test_path(
            "crates/selt-runtime/src/timeline_tests.rs"
        ));
        assert!(is_likely_test_path("src/api.test.ts"));
        assert!(is_likely_test_path("src/__tests__/modal.spec.tsx"));
        assert!(is_likely_test_path("py/test_auth.py"));
        assert!(is_likely_test_path("src/OrderTest.java"));
        assert!(!is_likely_test_path("src/Contest.java"));
        assert!(!is_likely_test_path("src/Latest.kt"));
        assert!(!is_likely_test_path("src/Attest.cs"));
        assert!(!is_likely_test_path("specs/api.md"));
        assert!(!is_likely_test_path("src/test_helpers.rs"));
        assert!(!is_likely_test_path("src/test_fixture.rs"));
        assert!(!is_likely_test_path("src/api.rs"));
        assert!(!is_likely_test_path("pkg/attestation.go"));

        let _ = fs::remove_dir_all(&root);
    }

    #[cfg(unix)]
    #[test]
    fn handle_spawn_appends_board_context_and_respects_brief_cap() {
        let root =
            std::env::temp_dir().join(format!("selt-subagent-board-ctx-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let events = root.join("events");
        let proj = root.join("proj");
        fs::create_dir_all(&events).unwrap();
        fs::create_dir_all(&proj).unwrap();
        let mock_bin = root.join("mock-agent.sh");
        fs::write(
            &mock_bin,
            "#!/bin/sh\nprintf '%s\\n' 'SUBAGENT_RESULT {\"ok\":true,\"result\":\"ok\"}'\n",
        )
        .unwrap();
        {
            use std::os::unix::fs::PermissionsExt as _;
            fs::set_permissions(&mock_bin, fs::Permissions::from_mode(0o755)).unwrap();
        }
        let host = SubagentHost::new(SubagentHostConfig::new(&mock_bin));

        let task = SubagentTaskFile {
            version: 1,
            run_id: "bg-1".into(),
            task: "do work".into(),
            brief: "initial brief".into(),
            resume_run_id: None,
            provider: "openai".into(),
            model: "gpt-5.4".into(),
            protocol: "openai-responses".into(),
            effort: "medium".into(),
            paths: vec![],
            permission_mode: "ask".into(),
            read_only: true,
            parent_terminal_id: "term-1".into(),
            cwd: proj.to_string_lossy().into_owned(),
            depth: 1,
            user_requested: false,
            created_at: 1,
        };
        let task_file = write_subagent_task_file(&events, &task).unwrap();
        let board_ctx = format!("### Plan Board\n[contract] {}", "c".repeat(4_000));
        host.handle_spawn(
            &events,
            "term-1",
            "bg-1",
            &task_file,
            &proj,
            false,
            false,
            BTreeMap::new(),
            Some(&board_ctx),
        )
        .unwrap();
        let _ = host.wait_for_run("term-1", "bg-1", &events, Duration::from_secs(5));
        let updated = read_subagent_task_file(&events.join(&task_file)).unwrap();
        assert!(updated.brief.starts_with("initial brief\n\n### Plan Board"));
        assert!(updated.brief.len() <= "initial brief\n\n".len() + 3_072);

        // When brief is already within 127 chars of MAX_SUBAGENT_BRIEF_CHARS, skip appending cleanly.
        let near_cap = "b".repeat(MAX_SUBAGENT_BRIEF_CHARS - 100);
        let task2 = SubagentTaskFile {
            run_id: "bg-2".into(),
            brief: near_cap.clone(),
            created_at: 2,
            ..task
        };
        let task_file2 = write_subagent_task_file(&events, &task2).unwrap();
        host.handle_spawn(
            &events,
            "term-1",
            "bg-2",
            &task_file2,
            &proj,
            false,
            false,
            BTreeMap::new(),
            Some("### Plan Board\n[contract] should not be appended"),
        )
        .unwrap();
        let _ = host.wait_for_run("term-1", "bg-2", &events, Duration::from_secs(5));
        let unchanged = read_subagent_task_file(&events.join(&task_file2)).unwrap();
        assert_eq!(unchanged.brief, near_cap);

        // Resuming a previously settled run rehydrates its result into the new task brief.
        let resumed_task = SubagentTaskFile {
            run_id: "bg-3".into(),
            task: "follow up on bg-1".into(),
            brief: "follow up on bg-1".into(),
            resume_run_id: Some("bg-1".into()),
            created_at: 3,
            ..task2
        };
        let task_file3 = write_subagent_task_file(&events, &resumed_task).unwrap();
        host.handle_spawn(
            &events,
            "term-1",
            "bg-3",
            &task_file3,
            &proj,
            false,
            false,
            BTreeMap::new(),
            None,
        )
        .unwrap();
        let _ = host.wait_for_run("term-1", "bg-3", &events, Duration::from_secs(5));
        let resumed_updated = read_subagent_task_file(&events.join(&task_file3)).unwrap();
        assert!(
            resumed_updated
                .brief
                .contains("Resumed from previous subagent run bg-1 (settled):")
        );
        assert!(resumed_updated.brief.contains("Previous output:\nok"));

        let _ = fs::remove_dir_all(&root);
    }
}
