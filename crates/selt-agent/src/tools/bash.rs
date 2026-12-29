//! Interruptible bash tool with process-group ownership, bounded output, and timeout/cancel kill.

use std::fs::OpenOptions;
use std::io::{ErrorKind, Read as _, Write as _};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::{Duration, Instant};

use selt_shared::bg_jobs::{
    BG_JOB_DETAIL_TAIL_BYTES, BG_JOB_SUMMARY_TAIL_BYTES, BG_JOB_VERSION, BgJobDetail,
    BgJobManifest, BgJobStatus, BgJobSummary, MAX_BG_JOB_COMMAND_CHARS, MAX_BG_JOB_LOG_BYTES,
    bg_job_log_path, bg_job_manifest_path, bg_job_number, bg_job_stop_path, bg_job_stop_requested,
    ensure_private_bg_jobs_dir, last_non_empty_line_excerpt, read_bg_log_tail,
    update_bg_job_manifest_if_present, write_bg_job_manifest,
};
use selt_shared::durable_write::atomic_write_no_sync;
use selt_shared::subagent_wire::{open_append_0600_nofollow, open_regular_readonly_nofollow};
use serde_json::Value;

use crate::permissions::{
    NativeToolBashRedirect, PermissionDecision, classify_redundant_edit_or_sessions_bash,
    evaluate_bash_permission,
};
use crate::subagents::claims::{SANDBOX_EXEC, combined_bash_sandbox};
use crate::tools::{ToolContext, ToolExecResult};

pub const BASH_CAP_BYTES: usize = 20 * 1024;
pub const BASH_MIN_TIMEOUT_S: u64 = 1;
pub const BASH_MAX_TIMEOUT_S: u64 = 1_800;
pub const BASH_DEFAULT_TIMEOUT_S: u64 = 600;
pub const BASH_MIN_TIMEOUT_MS: u64 = 1;
pub const BASH_MAX_TIMEOUT_MS: u64 = BASH_MAX_TIMEOUT_S * 1_000;
const BASH_PIPE_DRAIN_MS: u64 = 250;
const BASH_POLL_MIN_MS: u64 = 1;
const BASH_POLL_MAX_MS: u64 = 15;
const BASH_PROGRESS_INTERVAL: Duration = Duration::from_millis(100);
const BASH_LIVE_PREVIEW_CHARS: usize = 160;
const BASH_BG_STARTUP_PROBE_MS: u64 = 300;
const BASH_BG_INITIAL_LOG_BYTES: usize = 4 * 1024;
const BASH_BG_GRACE_STOP_MS: u64 = 250;
const BASH_BG_SIGTERM_GRACE_MS: u64 = 120;
const BASH_BG_LOG_RETRY_BACKOFF: Duration = Duration::from_secs(1);
static BG_JOB_SEQ: AtomicU64 = AtomicU64::new(1);

struct BoundedBgLog {
    path: PathBuf,
    file: Option<std::fs::File>,
    bytes_written: usize,
    last_error_at: Option<Instant>,
}

impl BoundedBgLog {
    fn create(path: PathBuf) -> std::io::Result<Self> {
        let mut opts = OpenOptions::new();
        opts.create_new(true).write(true).read(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt as _;
            opts.mode(0o600);
        }
        let file = opts.open(&path)?;
        Ok(Self {
            path,
            file: Some(file),
            bytes_written: 0,
            last_error_at: None,
        })
    }

    fn in_error_backoff(&self) -> bool {
        self.last_error_at
            .is_some_and(|t| t.elapsed() < BASH_BG_LOG_RETRY_BACKOFF)
    }

    fn append(&mut self, chunk: &[u8]) {
        if chunk.is_empty() {
            return;
        }
        if self.bytes_written.saturating_add(chunk.len()) > MAX_BG_JOB_LOG_BYTES {
            if !self.in_error_backoff() {
                self.compact_and_append(chunk);
            }
            return;
        }
        if self.file.is_none() {
            if self.in_error_backoff() {
                return;
            }
            match open_append_0600_nofollow(&self.path) {
                Ok(f) => {
                    self.file = Some(f);
                    self.last_error_at = None;
                }
                Err(_) => {
                    self.last_error_at = Some(Instant::now());
                    return;
                }
            }
        }
        if let Some(ref mut f) = self.file {
            if f.write_all(chunk).is_ok() {
                self.bytes_written = self.bytes_written.saturating_add(chunk.len());
                self.last_error_at = None;
            } else {
                self.file = None;
                self.last_error_at = Some(Instant::now());
            }
        }
    }

    fn compact_and_append(&mut self, chunk: &[u8]) {
        let keep_target = (MAX_BG_JOB_LOG_BYTES / 2).max(4096);
        let max_tail = keep_target.saturating_sub(chunk.len().min(keep_target));
        let (tail_str, _, _) = if max_tail > 0 {
            read_bg_log_tail(&self.path, max_tail)
        } else {
            (String::new(), true, 0)
        };
        let mut merged = tail_str.into_bytes();
        let append_slice = if chunk.len() > MAX_BG_JOB_LOG_BYTES {
            &chunk[chunk.len() - MAX_BG_JOB_LOG_BYTES..]
        } else {
            chunk
        };
        merged.extend_from_slice(append_slice);
        if merged.len() > MAX_BG_JOB_LOG_BYTES {
            let drop_n = merged.len() - MAX_BG_JOB_LOG_BYTES;
            merged.drain(..drop_n);
            let mut skip = 0usize;
            while skip < 3 && skip < merged.len() && (merged[skip] & 0b1100_0000) == 0b1000_0000 {
                skip += 1;
            }
            if skip > 0 {
                merged.drain(..skip);
            }
        }
        self.file = None;
        if atomic_write_no_sync(&self.path, &merged).is_ok() {
            self.bytes_written = merged.len();
            match open_append_0600_nofollow(&self.path) {
                Ok(f) => {
                    self.file = Some(f);
                    self.last_error_at = None;
                }
                Err(_) => {
                    self.last_error_at = Some(Instant::now());
                }
            }
        } else {
            self.last_error_at = Some(Instant::now());
        }
    }

    fn flush(&mut self) {
        if let Some(ref mut f) = self.file {
            let _ = f.flush();
        }
    }
}

struct BgJobHandle {
    job_id: String,
    pgid: u32,
    events_dir: Option<PathBuf>,
    terminal_id: Option<String>,
    log_path: PathBuf,
    cleanup_standalone_log: bool,
    manifest: Mutex<BgJobManifest>,
    stop_requested: AtomicBool,
    fast_stop: AtomicBool,
    group_terminated: AtomicBool,
    finished: AtomicBool,
    wake_lock: Mutex<()>,
    wake_cv: Condvar,
}

impl BgJobHandle {
    fn request_stop(&self) {
        self.request_stop_with_mode(false);
    }

    fn request_stop_with_mode(&self, fast: bool) {
        if fast {
            self.fast_stop.store(true, Ordering::Release);
        }
        self.stop_requested.store(true, Ordering::Release);
        if let Ok(_g) = self.wake_lock.lock() {
            self.wake_cv.notify_all();
        }
    }

    fn wait_until_finished(&self, budget: Duration) {
        let deadline = Instant::now() + budget;
        if let Ok(mut guard) = self.wake_lock.lock() {
            while !self.finished.load(Ordering::Acquire) {
                let Some(rem) = deadline.checked_duration_since(Instant::now()) else {
                    break;
                };
                if rem.is_zero() {
                    break;
                }
                let Ok((g, res)) = self.wake_cv.wait_timeout(guard, rem) else {
                    break;
                };
                guard = g;
                if res.timed_out() {
                    break;
                }
            }
        }
    }

    fn persist_initial_manifest(&self) {
        if let (Some(dir), Some(_)) = (self.events_dir.as_deref(), self.terminal_id.as_deref())
            && let Ok(m) = self.manifest.lock()
        {
            let _ = write_bg_job_manifest(dir, &m);
        }
    }

    fn persist_terminal_manifest(&self) {
        if let (Some(dir), Some(_)) = (self.events_dir.as_deref(), self.terminal_id.as_deref())
            && let Ok(m) = self.manifest.lock()
        {
            let _ = update_bg_job_manifest_if_present(dir, &m);
        }
    }

    fn mark_finished(&self, status: BgJobStatus, exit_code: Option<i32>) {
        if let Ok(mut m) = self.manifest.lock() {
            m.status = status;
            m.exit_code = exit_code;
            m.ended_at = Some(selt_shared::now_ms());
        }
        self.persist_terminal_manifest();
        self.finished.store(true, Ordering::Release);
        if let Ok(_g) = self.wake_lock.lock() {
            self.wake_cv.notify_all();
        }
    }
}

struct BgRegistry {
    jobs: Mutex<Vec<Arc<BgJobHandle>>>,
    shutting_down: AtomicBool,
}

impl BgRegistry {
    fn new() -> Self {
        Self {
            jobs: Mutex::new(Vec::new()),
            shutting_down: AtomicBool::new(false),
        }
    }

    fn register(&self, handle: Arc<BgJobHandle>) {
        let stop_immediately = self.shutting_down.load(Ordering::Acquire)
            || selt_shared::tty::termination_signal_received();
        if stop_immediately {
            handle.request_stop_with_mode(true);
        }
        if let Ok(mut guard) = self.jobs.lock() {
            guard.push(handle);
            // Retain up to 64 historical completed jobs in memory while keeping every active job.
            let finished_count = guard
                .iter()
                .filter(|j| j.finished.load(Ordering::Acquire))
                .count();
            if finished_count > 64 {
                let mut to_drop = finished_count - 64;
                guard.retain(|j| {
                    if to_drop > 0 && j.finished.load(Ordering::Acquire) {
                        to_drop -= 1;
                        if j.cleanup_standalone_log {
                            let _ = std::fs::remove_file(&j.log_path);
                        }
                        false
                    } else {
                        true
                    }
                });
            }
        }
    }

    fn snapshot_handles(&self) -> Vec<Arc<BgJobHandle>> {
        self.jobs.lock().map(|g| g.clone()).unwrap_or_default()
    }

    fn stop_job(&self, job_id: &str) -> bool {
        let found = self
            .snapshot_handles()
            .into_iter()
            .find(|h| h.job_id == job_id);
        let Some(handle) = found else {
            return false;
        };
        if handle.finished.load(Ordering::Acquire) {
            return false;
        }
        handle.request_stop();
        true
    }

    fn active_count(&self) -> usize {
        self.snapshot_handles()
            .into_iter()
            .filter(|h| !h.finished.load(Ordering::Acquire))
            .count()
    }

    fn list_summaries(&self) -> Vec<BgJobSummary> {
        let mut out: Vec<BgJobSummary> = self
            .snapshot_handles()
            .into_iter()
            .filter_map(|h| {
                let manifest = h.manifest.lock().ok()?.clone();
                let (tail, _, log_bytes) = read_bg_log_tail(&h.log_path, BG_JOB_SUMMARY_TAIL_BYTES);
                let latest_output = last_non_empty_line_excerpt(&tail, 96);
                Some(BgJobSummary {
                    manifest,
                    latest_output,
                    log_bytes,
                })
            })
            .collect();
        out.sort_by(|a, b| {
            b.manifest
                .status
                .is_active()
                .cmp(&a.manifest.status.is_active())
                .then_with(|| b.manifest.started_at.cmp(&a.manifest.started_at))
                .then_with(|| {
                    bg_job_number(&b.manifest.job_id).cmp(&bg_job_number(&a.manifest.job_id))
                })
        });
        out
    }

    fn load_detail(&self, job_id: &str) -> Result<BgJobDetail, String> {
        let handle = self
            .snapshot_handles()
            .into_iter()
            .find(|h| h.job_id == job_id)
            .ok_or_else(|| format!("background command '{job_id}' not found"))?;
        let manifest = handle
            .manifest
            .lock()
            .map_err(|_| "background job state unavailable".to_string())?
            .clone();
        let (output, truncated, log_bytes) =
            read_bg_log_tail(&handle.log_path, BG_JOB_DETAIL_TAIL_BYTES);
        let latest_output = last_non_empty_line_excerpt(&output, 96);
        Ok(BgJobDetail {
            summary: BgJobSummary {
                manifest,
                latest_output,
                log_bytes,
            },
            output,
            truncated,
            log_path: Some(handle.log_path.display().to_string()),
        })
    }

    fn reap_all_with_mode(&self, for_exit: bool) {
        if for_exit {
            self.shutting_down.store(true, Ordering::Release);
        }
        let max_passes = if for_exit { 4 } else { 1 };
        for _ in 0..max_passes {
            let handles = self.snapshot_handles();
            if handles.is_empty() {
                break;
            }
            for h in &handles {
                if !h.finished.load(Ordering::Acquire) {
                    h.request_stop_with_mode(for_exit);
                }
            }
            let wait_ms = if for_exit {
                BASH_BG_SIGTERM_GRACE_MS + 90
            } else {
                BASH_BG_GRACE_STOP_MS + 180
            };
            let deadline = Instant::now() + Duration::from_millis(wait_ms);
            for h in &handles {
                if !h.finished.load(Ordering::Acquire) {
                    let rem = deadline.saturating_duration_since(Instant::now());
                    if !rem.is_zero() {
                        h.wait_until_finished(rem);
                    }
                }
            }
            // Force-kill any stubborn process group whose monitor did not finish within budget
            // (and has not already terminated & reaped the PGID).
            for h in &handles {
                if !h.finished.load(Ordering::Acquire)
                    && !h.group_terminated.load(Ordering::Acquire)
                {
                    let _ = selt_shared::kill_process_group(h.pgid, true);
                }
            }
            let processed: Vec<usize> = handles.iter().map(|h| Arc::as_ptr(h) as usize).collect();
            if let Ok(mut guard) = self.jobs.lock() {
                guard.retain(|j| {
                    let ptr = Arc::as_ptr(j) as usize;
                    let was_processed = processed.contains(&ptr);
                    let drop_entry =
                        was_processed && (for_exit || j.finished.load(Ordering::Acquire));
                    if drop_entry {
                        if j.cleanup_standalone_log {
                            let _ = std::fs::remove_file(&j.log_path);
                        }
                        false
                    } else {
                        true
                    }
                });
            }
        }
    }
}

fn bg_registry() -> &'static BgRegistry {
    static REG: OnceLock<BgRegistry> = OnceLock::new();
    REG.get_or_init(BgRegistry::new)
}

/// Terminate any background `bash(background=true)` process groups still alive in this agent.
pub fn reap_background_bash_jobs() {
    bg_registry().reap_all_with_mode(false);
}

/// Fast-path termination reaper invoked on `SIGTERM`/`SIGHUP` so stubborn process groups
/// escalate to `SIGKILL` well inside the host PTY/subagent force-kill deadline.
pub fn reap_background_bash_jobs_for_exit() {
    bg_registry().reap_all_with_mode(true);
}

/// Stop one specific in-process background `bash(background=true)` job by `job_id`.
pub fn stop_background_bash_job(job_id: &str) -> bool {
    bg_registry().stop_job(job_id)
}

/// Number of currently active `bash(background=true)` commands in this agent process.
pub fn active_background_bash_count() -> usize {
    bg_registry().active_count()
}

/// List background `bash(background=true)` commands tracked by this agent process
/// (works in both Desktop-hosted and standalone TUI sessions).
pub fn list_local_bg_jobs() -> Vec<BgJobSummary> {
    bg_registry().list_summaries()
}

/// Load bounded live log output and metadata for a local background `bash` command.
pub fn load_local_bg_job_detail(job_id: &str) -> Result<BgJobDetail, String> {
    bg_registry().load_detail(job_id)
}

fn bg_job_scope(ctx: &ToolContext) -> (Option<PathBuf>, Option<String>, Option<String>) {
    if let Some((ref dir, ref tid, ref run_id)) = ctx.subagent_claims_ctx
        && selt_shared::subagent_wire::is_valid_terminal_id(tid)
    {
        return (Some(dir.clone()), Some(tid.clone()), run_id.clone());
    }
    let env_dir = std::env::var_os("SELT_EVENTS_DIR")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from);
    let env_tid = std::env::var("SELT_TERMINAL_ID")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| selt_shared::subagent_wire::is_valid_terminal_id(s));
    if let (Some(dir), Some(tid)) = (env_dir, env_tid) {
        (Some(dir), Some(tid), None)
    } else {
        (None, None, None)
    }
}

fn highest_existing_bg_job_seq(term_dir: &Path) -> u64 {
    let Ok(entries) = std::fs::read_dir(term_dir) else {
        return 0;
    };
    let mut max_seq = 0u64;
    for entry in entries.flatten() {
        let name_os = entry.file_name();
        let Some(name) = name_os.to_str() else {
            continue;
        };
        let stem = name
            .strip_suffix(".json")
            .or_else(|| name.strip_suffix(".log"))
            .or_else(|| name.strip_suffix(".stop"));
        if let Some(job_id) = stem
            && selt_shared::bg_jobs::is_valid_bg_job_id(job_id)
        {
            max_seq = max_seq.max(bg_job_number(job_id));
        }
    }
    max_seq
}

/// Atomically allocate a collision-free `bgcmd-<seq>` ID and its private `0o600` log file
/// across parent agent, sibling subagents, and restarted sessions sharing `<events_dir>/bg-jobs/<tid>/`.
fn allocate_bg_job_and_log(
    events_dir: Option<&Path>,
    terminal_id: Option<&str>,
) -> Result<(u64, String, BoundedBgLog, bool), String> {
    if let (Some(dir), Some(tid)) = (events_dir, terminal_id)
        && let Ok(term_dir) = ensure_private_bg_jobs_dir(dir, tid)
    {
        let existing_max = highest_existing_bg_job_seq(&term_dir);
        if existing_max > 0 {
            BG_JOB_SEQ.fetch_max(existing_max.saturating_add(1), Ordering::Relaxed);
        }
        for _ in 0..256 {
            let seq = BG_JOB_SEQ.fetch_add(1, Ordering::Relaxed);
            let job_id = format!("bgcmd-{seq}");
            if bg_job_manifest_path(dir, tid, &job_id)
                .is_some_and(|p| std::fs::symlink_metadata(p).is_ok())
                || bg_job_stop_path(dir, tid, &job_id)
                    .is_some_and(|p| std::fs::symlink_metadata(p).is_ok())
            {
                continue;
            }
            let Some(path) = bg_job_log_path(dir, tid, &job_id) else {
                return Err("invalid background job path".to_string());
            };
            match BoundedBgLog::create(path.clone()) {
                Ok(log) => return Ok((seq, job_id, log, false)),
                Err(e) if e.kind() == ErrorKind::AlreadyExists => continue,
                Err(e) => {
                    return Err(format!(
                        "failed to create background log {}: {e}",
                        path.display()
                    ));
                }
            }
        }
        return Err("failed to allocate unique background job id".to_string());
    }
    // Standalone fallback without `SELT_EVENTS_DIR`: unpredictable UUID filename, mode `0o600`.
    let seq = BG_JOB_SEQ.fetch_add(1, Ordering::Relaxed);
    let job_id = format!("bgcmd-{seq}");
    let path = std::env::temp_dir().join(format!(
        "selt-bash-bg-{}-{}.log",
        std::process::id(),
        uuid::Uuid::new_v4().simple()
    ));
    let log = BoundedBgLog::create(path.clone())
        .map_err(|e| format!("failed to create background log {}: {e}", path.display()))?;
    Ok((seq, job_id, log, true))
}

fn read_bg_log_preview(path: &Path) -> String {
    let Ok(file) = open_regular_readonly_nofollow(path) else {
        return String::new();
    };
    let mut buf = Vec::new();
    let _ = file
        .take((BASH_BG_INITIAL_LOG_BYTES + 1) as u64)
        .read_to_end(&mut buf);
    let truncated = buf.len() > BASH_BG_INITIAL_LOG_BYTES;
    if truncated {
        let cut = selt_shared::utf8_truncation_boundary(&buf, BASH_BG_INITIAL_LOG_BYTES);
        buf.truncate(cut);
    }
    let text = String::from_utf8_lossy(&buf).trim().to_string();
    if truncated {
        format!("{text}\n...[truncated]")
    } else {
        text
    }
}

fn spawn_bg_log_pipe_reader<R: std::io::Read + Send + 'static>(
    mut reader: R,
    sink: Arc<Mutex<BoundedBgLog>>,
    signal: Arc<PipeDrainSignal>,
) -> Option<std::thread::JoinHandle<()>> {
    let signal_for_thread = Arc::clone(&signal);
    match std::thread::Builder::new()
        .name("selt-bash-bg-log".into())
        .spawn(move || {
            let _done = signal_for_thread.guard();
            let mut tmp = [0u8; 8 * 1024];
            loop {
                match reader.read(&mut tmp) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        if let Ok(mut guard) = sink.lock() {
                            guard.append(&tmp[..n]);
                            guard.flush();
                        }
                    }
                }
            }
        }) {
        Ok(h) => Some(h),
        Err(_) => {
            signal.notify_done();
            None
        }
    }
}

fn terminate_bg_child_and_group(
    child: &mut Child,
    pgid: u32,
    child_reaped: &mut bool,
    pipe_signal: &PipeDrainSignal,
    fast: bool,
) {
    let grace_ms = if fast {
        BASH_BG_SIGTERM_GRACE_MS
    } else {
        BASH_BG_GRACE_STOP_MS
    };
    let grandchild_ms = if fast { 40 } else { 120 };
    if !*child_reaped {
        let _ = selt_shared::kill_process_group(pgid, false);
        let deadline = Instant::now() + Duration::from_millis(grace_ms);
        #[cfg(unix)]
        let mut child_exited = false;
        while Instant::now() < deadline {
            #[cfg(unix)]
            {
                // Keep direct child as an unreaped zombie so the OS cannot recycle
                // `pgid` while we finish signaling any surviving grandchildren.
                if selt_shared::child_exited_unreaped(pgid) {
                    child_exited = true;
                    break;
                }
                std::thread::sleep(Duration::from_millis(12));
            }
            #[cfg(not(unix))]
            {
                match child.try_wait() {
                    Ok(Some(_)) => {
                        *child_reaped = true;
                        break;
                    }
                    Ok(None) => std::thread::sleep(Duration::from_millis(12)),
                    Err(_) => break,
                }
            }
        }
        #[cfg(unix)]
        {
            if child_exited && !pipe_signal.is_drained() {
                let gc_deadline = Instant::now() + Duration::from_millis(grandchild_ms);
                while Instant::now() < gc_deadline && !pipe_signal.is_drained() {
                    std::thread::sleep(Duration::from_millis(10));
                }
            }
            // Guarantee zero surviving grandchildren in `-pgid` before `child.wait()`
            // reaps the zombie and releases `pgid` back to the OS.
            let _ = selt_shared::kill_process_group(pgid, true);
            let _ = child.kill();
            let _ = child.wait();
            *child_reaped = true;
        }
        #[cfg(not(unix))]
        if !*child_reaped {
            let _ = selt_shared::kill_process_group(pgid, true);
            let _ = child.kill();
            let _ = child.wait();
            *child_reaped = true;
        }
        return;
    }
    // Direct child was already reaped earlier (surviving grandchild in `-pgid`).
    // Verify the process group is still live before signaling.
    let group_alive = if cfg!(unix) {
        selt_shared::is_process_group_alive(pgid)
    } else {
        !pipe_signal.is_drained()
    };
    if group_alive {
        let _ = selt_shared::kill_process_group(pgid, false);
        let deadline = Instant::now() + Duration::from_millis(grandchild_ms);
        while Instant::now() < deadline {
            let still_alive = if cfg!(unix) {
                selt_shared::is_process_group_alive(pgid)
            } else {
                !pipe_signal.is_drained()
            };
            if !still_alive {
                break;
            }
            std::thread::sleep(Duration::from_millis(12));
        }
        if selt_shared::is_process_group_alive(pgid) {
            let _ = selt_shared::kill_process_group(pgid, true);
        }
    }
}

fn run_bash_background(
    ctx: &ToolContext,
    command: &str,
    sandbox_profile: Option<&str>,
) -> ToolExecResult {
    let (events_dir, terminal_id, run_id) = bg_job_scope(ctx);
    let (seq, job_id, log, cleanup_standalone_log) =
        match allocate_bg_job_and_log(events_dir.as_deref(), terminal_id.as_deref()) {
            Ok(tuple) => tuple,
            Err(err) => return ToolExecResult::err(format!("error: {err}")),
        };
    let log_path = log.path.clone();
    let log_sink = Arc::new(Mutex::new(log));

    let mut cmd = if let Some(profile) = sandbox_profile {
        let mut c = Command::new(SANDBOX_EXEC);
        c.args(["-p", profile, "bash"]);
        c
    } else {
        Command::new("bash")
    };
    cmd.arg("-c")
        .arg(command)
        .current_dir(&ctx.cwd)
        .env("PATH", trusted_path())
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    strip_sensitive_env(&mut cmd);

    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt as _;
        cmd.process_group(0);
    }

    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => {
            drop(log_sink);
            let _ = std::fs::remove_file(&log_path);
            return ToolExecResult::err(format!("error: failed to spawn bash: {e}"));
        }
    };

    let stdout_pipe = child.stdout.take();
    let stderr_pipe = child.stderr.take();
    let reader_count = usize::from(stdout_pipe.is_some()) + usize::from(stderr_pipe.is_some());
    let pipe_signal = PipeDrainSignal::new(reader_count);
    let mut reader_handles = [
        stdout_pipe.and_then(|out| {
            spawn_bg_log_pipe_reader(out, Arc::clone(&log_sink), Arc::clone(&pipe_signal))
        }),
        stderr_pipe.and_then(|err| {
            spawn_bg_log_pipe_reader(err, Arc::clone(&log_sink), Arc::clone(&pipe_signal))
        }),
    ];

    let pid = child.id();
    let probe_deadline = Instant::now() + Duration::from_millis(BASH_BG_STARTUP_PROBE_MS);
    let mut poll_ms = 2u64;
    let early_exit = loop {
        if ctx.cancel.load(Ordering::Relaxed) || selt_shared::tty::termination_signal_received() {
            let mut reaped = false;
            terminate_bg_child_and_group(
                &mut child,
                pid,
                &mut reaped,
                &pipe_signal,
                selt_shared::tty::termination_signal_received(),
            );
            pipe_signal.wait_and_join(&mut reader_handles, Duration::from_millis(120));
            drop(log_sink);
            let _ = std::fs::remove_file(&log_path);
            return ToolExecResult::err("error: command cancelled");
        }
        match child.try_wait() {
            Ok(Some(status)) => break Some(status),
            Ok(None) => {
                if Instant::now() >= probe_deadline {
                    break None;
                }
                std::thread::sleep(Duration::from_millis(poll_ms));
                poll_ms = (poll_ms * 2).min(15);
            }
            Err(_) => break None,
        }
    };

    if !crate::permissions::is_read_only_bash_command(command) {
        crate::tools::fs_index::mark_workspace_dirty(&ctx.cwd);
    }

    if let Some(status) = early_exit {
        pipe_signal.wait_and_join(
            &mut reader_handles,
            Duration::from_millis(BASH_PIPE_DRAIN_MS),
        );
        // Keep tracking if any descendant remains alive in process group `pid`
        // (including detached-stdio daemonizers such as `server >/tmp/out 2>&1 &`).
        let still_alive_in_group = if cfg!(unix) {
            selt_shared::is_process_group_alive(pid)
        } else {
            !pipe_signal.is_drained()
        };
        if !still_alive_in_group {
            if let Ok(mut g) = log_sink.lock() {
                g.flush();
            }
            let preview = read_bg_log_preview(&log_path);
            drop(log_sink);
            let _ = std::fs::remove_file(&log_path);
            let ok = status.success();
            let exit_code = status.code();
            let body = if preview.is_empty() {
                if ok {
                    "(no output)".to_string()
                } else {
                    format!("exit {}", exit_code.unwrap_or(-1))
                }
            } else if ok {
                preview
            } else {
                format!("{preview}\n[exit {}]", exit_code.unwrap_or(-1))
            };
            return ToolExecResult {
                content: body,
                images: Vec::new(),
                is_error: !ok,
                executed: true,
                exit_code,
                touched_path: None,
                repro: Some(command.to_string()),
                secret_approval_refused: false,
            };
        }
    }

    if let Ok(mut g) = log_sink.lock() {
        g.flush();
    }
    let preview = read_bg_log_preview(&log_path);

    let manifest = BgJobManifest {
        version: BG_JOB_VERSION,
        job_id: job_id.clone(),
        terminal_id: terminal_id
            .clone()
            .unwrap_or_else(|| format!("local-{}", std::process::id())),
        run_id,
        owner_pid: std::process::id(),
        pid,
        pgid: pid,
        command: selt_shared::truncate_utf8(command.trim(), MAX_BG_JOB_COMMAND_CHARS),
        cwd: ctx.cwd.display().to_string(),
        started_at: selt_shared::now_ms(),
        ended_at: None,
        exit_code: None,
        status: BgJobStatus::Running,
    };
    let handle = Arc::new(BgJobHandle {
        job_id: job_id.clone(),
        pgid: pid,
        events_dir: events_dir.clone(),
        terminal_id: terminal_id.clone(),
        log_path: log_path.clone(),
        cleanup_standalone_log,
        manifest: Mutex::new(manifest),
        stop_requested: AtomicBool::new(false),
        fast_stop: AtomicBool::new(false),
        group_terminated: AtomicBool::new(false),
        finished: AtomicBool::new(false),
        wake_lock: Mutex::new(()),
        wake_cv: Condvar::new(),
    });
    handle.persist_initial_manifest();
    bg_registry().register(Arc::clone(&handle));

    let initial_reaped = early_exit.is_some();
    let initial_exit_code = early_exit.and_then(|s| s.code());
    let child_slot = Arc::new(Mutex::new(Some(child)));
    let child_slot_mon = Arc::clone(&child_slot);
    let pipe_signal_mon = Arc::clone(&pipe_signal);
    let monitor_handle = Arc::clone(&handle);
    let monitor_spawned = std::thread::Builder::new()
        .name(format!("selt-bg-mon-{seq}"))
        .spawn(move || {
            let Some(mut child) = child_slot_mon.lock().ok().and_then(|mut g| g.take()) else {
                return;
            };
            let mut child_reaped = initial_reaped;
            let mut saved_exit_code = initial_exit_code;
            let mut wait_ms = 25u64;
            loop {
                let disk_stop = monitor_handle
                    .events_dir
                    .as_deref()
                    .zip(monitor_handle.terminal_id.as_deref())
                    .is_some_and(|(dir, tid)| {
                        bg_job_stop_requested(dir, tid, &monitor_handle.job_id)
                    });
                if monitor_handle.stop_requested.load(Ordering::Acquire) || disk_stop {
                    let already_dead = child_reaped
                        && if cfg!(unix) {
                            !selt_shared::is_process_group_alive(pid)
                        } else {
                            pipe_signal_mon.is_drained()
                        };
                    if !already_dead {
                        let fast = monitor_handle.fast_stop.load(Ordering::Acquire);
                        terminate_bg_child_and_group(
                            &mut child,
                            pid,
                            &mut child_reaped,
                            &pipe_signal_mon,
                            fast,
                        );
                    }
                    monitor_handle
                        .group_terminated
                        .store(true, Ordering::Release);
                    pipe_signal_mon.wait_and_join(&mut reader_handles, Duration::from_millis(120));
                    if let Ok(mut g) = log_sink.lock() {
                        g.flush();
                    }
                    drop(log_sink);
                    let final_status = if already_dead {
                        BgJobStatus::Exited
                    } else {
                        BgJobStatus::Stopped
                    };
                    monitor_handle.mark_finished(final_status, saved_exit_code);
                    break;
                }
                if !child_reaped {
                    match child.try_wait() {
                        Ok(Some(status)) => {
                            child_reaped = true;
                            saved_exit_code = status.code();
                            let still_alive = if cfg!(unix) {
                                selt_shared::is_process_group_alive(pid)
                            } else {
                                !pipe_signal_mon.is_drained()
                            };
                            if !still_alive {
                                monitor_handle
                                    .group_terminated
                                    .store(true, Ordering::Release);
                                pipe_signal_mon
                                    .wait_and_join(&mut reader_handles, Duration::from_millis(150));
                                if let Ok(mut g) = log_sink.lock() {
                                    g.flush();
                                }
                                drop(log_sink);
                                monitor_handle.mark_finished(BgJobStatus::Exited, saved_exit_code);
                                break;
                            }
                        }
                        Ok(None) => {}
                        Err(_) => {
                            monitor_handle.mark_finished(BgJobStatus::Exited, saved_exit_code);
                            break;
                        }
                    }
                } else {
                    let still_alive = if cfg!(unix) {
                        selt_shared::is_process_group_alive(pid)
                    } else {
                        !pipe_signal_mon.is_drained()
                    };
                    if !still_alive {
                        monitor_handle
                            .group_terminated
                            .store(true, Ordering::Release);
                        pipe_signal_mon
                            .wait_and_join(&mut reader_handles, Duration::from_millis(100));
                        if let Ok(mut g) = log_sink.lock() {
                            g.flush();
                        }
                        drop(log_sink);
                        monitor_handle.mark_finished(BgJobStatus::Exited, saved_exit_code);
                        break;
                    }
                }
                if let Ok(guard) = monitor_handle.wake_lock.lock()
                    && !monitor_handle.stop_requested.load(Ordering::Acquire)
                {
                    let _ = monitor_handle
                        .wake_cv
                        .wait_timeout(guard, Duration::from_millis(wait_ms));
                }
                wait_ms = (wait_ms * 2).min(150);
            }
        });

    if monitor_spawned.is_err() {
        let mut reaped = initial_reaped;
        if let Ok(mut g) = child_slot.lock()
            && let Some(mut child) = g.take()
        {
            terminate_bg_child_and_group(&mut child, pid, &mut reaped, &pipe_signal, true);
        } else {
            let _ = selt_shared::kill_process_group(pid, true);
        }
        handle.mark_finished(BgJobStatus::Stopped, initial_exit_code);
        return ToolExecResult::err("error: failed to spawn background job monitor thread");
    }

    let mut lines = vec![
        format!("Started background process (job_id={job_id}, pid={pid}, pgid={pid})."),
        format!("Log file: {}", log_path.display()),
        format!("Stop with: kill -- -{pid}"),
    ];
    if !preview.is_empty() {
        lines.push(format!("Initial output:\n{preview}"));
    }
    ToolExecResult {
        content: lines.join("\n"),
        images: Vec::new(),
        is_error: false,
        executed: true,
        exit_code: None,
        touched_path: None,
        repro: Some(command.to_string()),
        secret_approval_refused: false,
    }
}

pub fn resolve_bash_timeout(timeout_s: Option<u64>) -> Duration {
    let secs = timeout_s
        .map(|s| s.clamp(BASH_MIN_TIMEOUT_S, BASH_MAX_TIMEOUT_S))
        .unwrap_or(BASH_DEFAULT_TIMEOUT_S);
    Duration::from_secs(secs)
}

/// Resolve the bash timeout from tool input with precedence
/// `timeout_s` (seconds) -> `timeout` (seconds) -> `timeout_ms` (milliseconds,
/// rounded up to whole seconds and clamped) -> `BASH_DEFAULT_TIMEOUT_S`.
pub fn resolve_bash_timeout_input(input: &Value) -> Duration {
    if let Some(secs) = input.get("timeout_s").and_then(Value::as_u64) {
        return resolve_bash_timeout(Some(secs));
    }
    if let Some(secs) = input.get("timeout").and_then(Value::as_u64) {
        return resolve_bash_timeout(Some(secs));
    }
    if let Some(ms) = input.get("timeout_ms").and_then(Value::as_u64) {
        let clamped_ms = ms.clamp(BASH_MIN_TIMEOUT_MS, BASH_MAX_TIMEOUT_MS);
        let secs = clamped_ms
            .div_ceil(1_000)
            .clamp(BASH_MIN_TIMEOUT_S, BASH_MAX_TIMEOUT_S);
        return Duration::from_secs(secs);
    }
    resolve_bash_timeout(None)
}

/// Build an enriched `PATH` including common developer toolchains (`v0.1.80:main/bash.ts`).
pub fn trusted_path() -> String {
    let mut parts: Vec<String> = Vec::new();
    let mut push_unique = |p: String| {
        if !p.is_empty() && !parts.iter().any(|existing| existing == &p) {
            parts.push(p);
        }
    };
    if let Ok(existing) = std::env::var("PATH") {
        for seg in existing.split(':') {
            push_unique(seg.to_string());
        }
    }
    if let Ok(home) = std::env::var("HOME")
        && !home.is_empty()
    {
        push_unique(format!("{home}/.cargo/bin"));
        push_unique(format!("{home}/.local/bin"));
    }
    for sys in ["/opt/homebrew/bin", "/usr/local/bin", "/usr/bin", "/bin"] {
        push_unique(sys.to_string());
    }
    parts.join(":")
}

/// True $O(1)$ UTF-8-safe circular ring buffer (`v0.1.80:tool-output.ts` tail mode).
/// Keeps the newest `cap` bytes (defaults to `BASH_CAP_BYTES`) with zero `Vec::drain` shifts
/// so multi-MB build/test logs never pay quadratic memmove overhead.
pub(crate) struct TailCapture {
    buf: Vec<u8>,
    cap: usize,
    write_pos: usize,
    truncated: bool,
    total_bytes: usize,
}

impl Default for TailCapture {
    fn default() -> Self {
        Self::with_cap(BASH_CAP_BYTES)
    }
}

impl TailCapture {
    pub(crate) fn with_cap(cap: usize) -> Self {
        Self {
            buf: Vec::new(),
            cap: cap.max(1),
            write_pos: 0,
            truncated: false,
            total_bytes: 0,
        }
    }

    pub(crate) fn push(&mut self, chunk: &[u8]) {
        if chunk.is_empty() {
            return;
        }
        self.total_bytes = self.total_bytes.saturating_add(chunk.len());
        let max_cap = self.cap;
        if chunk.len() >= max_cap {
            let had_prior = !self.buf.is_empty();
            self.buf.clear();
            self.buf.reserve(max_cap);
            self.buf.extend_from_slice(&chunk[chunk.len() - max_cap..]);
            self.write_pos = 0;
            self.truncated = self.truncated || had_prior || chunk.len() > max_cap;
            return;
        }
        if !self.truncated {
            let combined = self.buf.len().saturating_add(chunk.len());
            if combined <= max_cap {
                self.buf.extend_from_slice(chunk);
                return;
            }
            // Transition into fixed-capacity circular ring mode.
            let mut ring = Vec::with_capacity(max_cap);
            let keep_from = combined - max_cap;
            if keep_from < self.buf.len() {
                ring.extend_from_slice(&self.buf[keep_from..]);
            }
            ring.extend_from_slice(chunk);
            self.buf = ring;
            self.write_pos = 0;
            self.truncated = true;
            return;
        }
        // Circular overwrite in O(chunk.len()) with at most two contiguous copies.
        let cap = self.buf.len();
        let first = chunk.len().min(cap - self.write_pos);
        self.buf[self.write_pos..self.write_pos + first].copy_from_slice(&chunk[..first]);
        let rem = chunk.len() - first;
        if rem > 0 {
            self.buf[..rem].copy_from_slice(&chunk[first..]);
            self.write_pos = rem;
        } else {
            self.write_pos = (self.write_pos + first) % cap;
        }
    }

    fn live_tail_line(&self, max_chars: usize) -> Option<String> {
        if self.buf.is_empty() {
            return None;
        }
        // Only inspect the trailing 4 KiB of the ring buffer (avoids copying/decoding the full
        // 20 KiB ring under mutex every 100ms).
        const TAIL_SCAN_WINDOW: usize = 4 * 1024;
        let len = self.buf.len();
        let take = len.min(TAIL_SCAN_WINDOW);
        let mut linear = Vec::with_capacity(take);
        if self.truncated && self.write_pos > 0 {
            let head_len = self.write_pos;
            if take <= head_len {
                linear.extend_from_slice(&self.buf[head_len - take..head_len]);
            } else {
                let tail_take = take - head_len;
                linear.extend_from_slice(&self.buf[len - tail_take..]);
                linear.extend_from_slice(&self.buf[..head_len]);
            }
        } else {
            linear.extend_from_slice(&self.buf[len - take..]);
        }
        let mut start = 0usize;
        if self.truncated || take < len {
            while start < linear.len() && (linear[start] & 0b1100_0000) == 0b1000_0000 {
                start += 1;
            }
        }
        let text = String::from_utf8_lossy(&linear[start..]);
        let line = text
            .split(['\n', '\r'])
            .rev()
            .map(str::trim)
            .find(|l| !l.is_empty())?;
        let count = line.chars().count();
        if count <= max_chars {
            Some(line.to_string())
        } else {
            let skip = count - max_chars.saturating_sub(1);
            let tail: String = line.chars().skip(skip).collect();
            Some(format!("…{tail}"))
        }
    }

    pub(crate) fn into_string(mut self) -> (String, bool, usize) {
        if self.truncated && self.write_pos > 0 && !self.buf.is_empty() {
            self.buf.rotate_left(self.write_pos);
        }
        let mut start = 0usize;
        if self.truncated {
            while start < self.buf.len() && (self.buf[start] & 0b1100_0000) == 0b1000_0000 {
                start += 1;
            }
        }
        (
            String::from_utf8_lossy(&self.buf[start..]).into_owned(),
            self.truncated,
            self.total_bytes,
        )
    }
}

/// Event-driven pipe-drain coordinator shared by `bash` and `browser`/`desktop` CLI runners.
/// Wakes immediately on pipe EOF via `Condvar` (zero polling sleep penalty on fast commands)
/// while still enforcing a single shared wall-clock deadline when lingering grandchildren hold
/// stdio FDs open.
pub(crate) struct PipeDrainSignal {
    pending: Mutex<usize>,
    cvar: Condvar,
}

/// RAII guard guaranteeing `PipeDrainSignal::notify_done` fires even if a reader thread panics.
pub(crate) struct PipeDrainGuard(Arc<PipeDrainSignal>);

impl Drop for PipeDrainGuard {
    fn drop(&mut self) {
        self.0.notify_done();
    }
}

impl PipeDrainSignal {
    pub(crate) fn new(count: usize) -> Arc<Self> {
        Arc::new(Self {
            pending: Mutex::new(count),
            cvar: Condvar::new(),
        })
    }

    pub(crate) fn guard(self: &Arc<Self>) -> PipeDrainGuard {
        PipeDrainGuard(Arc::clone(self))
    }

    pub(crate) fn notify_done(&self) {
        if let Ok(mut guard) = self.pending.lock() {
            *guard = guard.saturating_sub(1);
            if *guard == 0 {
                self.cvar.notify_all();
            }
        }
    }

    pub(crate) fn is_drained(&self) -> bool {
        self.pending.lock().map(|g| *g == 0).unwrap_or(true)
    }

    pub(crate) fn wait_and_join(
        &self,
        handles: &mut [Option<std::thread::JoinHandle<()>>],
        budget: Duration,
    ) {
        let deadline = Instant::now() + budget;
        let mut all_drained = false;
        if let Ok(mut guard) = self.pending.lock() {
            loop {
                if *guard == 0 {
                    all_drained = true;
                    break;
                }
                let Some(rem) = deadline.checked_duration_since(Instant::now()) else {
                    break;
                };
                if rem.is_zero() {
                    break;
                }
                let Ok((g, wait_res)) = self.cvar.wait_timeout(guard, rem) else {
                    break;
                };
                guard = g;
                if *guard == 0 {
                    all_drained = true;
                    break;
                }
                if wait_res.timed_out() {
                    break;
                }
            }
        }
        for slot in handles.iter_mut() {
            if let Some(h) = slot.as_ref()
                && (all_drained || h.is_finished())
                && let Some(done) = slot.take()
            {
                let _ = done.join();
            }
        }
    }
}

pub(crate) fn spawn_pipe_reader<R: std::io::Read + Send + 'static>(
    mut reader: R,
    sink: Arc<Mutex<TailCapture>>,
    signal: Arc<PipeDrainSignal>,
) -> std::thread::JoinHandle<()> {
    std::thread::spawn(move || {
        let _done = signal.guard();
        let mut tmp = [0u8; 16 * 1024];
        loop {
            match reader.read(&mut tmp) {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    if let Ok(mut guard) = sink.lock() {
                        guard.push(&tmp[..n]);
                    }
                }
            }
        }
    })
}

fn format_live_bash_progress(
    elapsed: Duration,
    last_progress_bytes: usize,
    stdout_cap: &Arc<Mutex<TailCapture>>,
    stderr_cap: &Arc<Mutex<TailCapture>>,
) -> Option<(usize, String)> {
    let out_bytes = stdout_cap.lock().map(|g| g.total_bytes).unwrap_or(0);
    let err_bytes = stderr_cap.lock().map(|g| g.total_bytes).unwrap_or(0);
    let total = out_bytes.saturating_add(err_bytes);
    if total == last_progress_bytes && elapsed < Duration::from_secs(1) {
        return None;
    }
    let out_line = stdout_cap
        .lock()
        .ok()
        .and_then(|g| g.live_tail_line(BASH_LIVE_PREVIEW_CHARS));
    let line = out_line.or_else(|| {
        stderr_cap
            .lock()
            .ok()
            .and_then(|g| g.live_tail_line(BASH_LIVE_PREVIEW_CHARS))
    });
    let secs = elapsed.as_secs_f64();
    let label = match line {
        Some(tail) if secs >= 0.5 => format!("{secs:.1}s · {tail}"),
        Some(tail) => tail,
        None => format!("running ({secs:.1}s)..."),
    };
    Some((total, label))
}

pub(crate) fn kill_process_group(child: &mut Child) {
    let _ = selt_shared::kill_process_group(child.id(), true);
    let _ = child.kill();
}

pub(crate) fn strip_sensitive_env(cmd: &mut Command) {
    // Strip leftover PI_* host environment variables, handoff initial prompt,
    // and desktop IPC/hook control socket credentials so child processes cannot
    // bypass tool-level permission and secret-vault boundaries.
    for (k, _) in std::env::vars_os() {
        if crate::tools::is_stripped_child_env_key(&k.to_string_lossy()) {
            cmd.env_remove(&k);
        }
    }
    let staged: Vec<std::ffi::OsString> = cmd
        .get_envs()
        .filter(|&(k, v)| {
            v.is_some() && crate::tools::is_stripped_child_env_key(&k.to_string_lossy())
        })
        .map(|(k, _)| k.to_os_string())
        .collect();
    for key in staged {
        cmd.env_remove(key);
    }
}

pub fn run_bash(ctx: &ToolContext, input: &Value) -> ToolExecResult {
    run_bash_with_progress(ctx, input, None)
}

pub fn run_bash_with_progress(
    ctx: &ToolContext,
    input: &Value,
    mut on_progress: Option<&mut dyn FnMut(&str)>,
) -> ToolExecResult {
    let command = input.get("command").and_then(Value::as_str).unwrap_or("");
    if command.trim().is_empty() {
        return ToolExecResult::refused("error: bash command cannot be empty");
    }

    match evaluate_bash_permission(ctx.permission_mode, &ctx.permission_rules, command) {
        PermissionDecision::Allow => {}
        PermissionDecision::Prompt(reason) => {
            let approved = ctx
                .approve_bash
                .as_ref()
                .is_some_and(|hook| hook(command, &reason));
            if !approved {
                return ToolExecResult::refused(format!(
                    "error: bash command denied by permission policy ({reason})"
                ));
            }
        }
    }

    let sandbox_profile = if let Some((ref dir, ref tid, ref self_id)) = ctx.subagent_claims_ctx {
        match combined_bash_sandbox(
            dir,
            tid,
            self_id.as_deref(),
            ctx.project_key.as_deref(),
            ctx.worldline_candidate,
            &ctx.cwd,
        ) {
            Ok(p) => p,
            Err(e) => return ToolExecResult::refused(e),
        }
    } else {
        None
    };

    if let Some(redirect) = classify_redundant_edit_or_sessions_bash(command) {
        let is_headless_subagent = ctx
            .subagent_claims_ctx
            .as_ref()
            .and_then(|(_, _, self_id)| self_id.as_ref())
            .is_some();
        if !(redirect == NativeToolBashRedirect::SessionsCli && is_headless_subagent) {
            return ToolExecResult::refused(redirect.refusal_message());
        }
    }

    if input.get("background").and_then(Value::as_bool) == Some(true) {
        return run_bash_background(ctx, command, sandbox_profile.as_deref());
    }
    let timeout = resolve_bash_timeout_input(input);
    let mut cmd = if let Some(ref profile) = sandbox_profile {
        let mut c = Command::new(SANDBOX_EXEC);
        c.args(["-p", profile, "bash"]);
        c
    } else {
        Command::new("bash")
    };
    cmd.arg("-c")
        .arg(command)
        .current_dir(&ctx.cwd)
        .env("PATH", trusted_path())
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    strip_sensitive_env(&mut cmd);

    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt as _;
        cmd.process_group(0);
    }

    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => return ToolExecResult::err(format!("error: failed to spawn bash: {e}")),
    };

    let stdout_cap = Arc::new(Mutex::new(TailCapture::default()));
    let stderr_cap = Arc::new(Mutex::new(TailCapture::default()));
    let stdout_pipe = child.stdout.take();
    let stderr_pipe = child.stderr.take();
    let reader_count = usize::from(stdout_pipe.is_some()) + usize::from(stderr_pipe.is_some());
    let pipe_signal = PipeDrainSignal::new(reader_count);
    let h_out = stdout_pipe
        .map(|out| spawn_pipe_reader(out, Arc::clone(&stdout_cap), Arc::clone(&pipe_signal)));
    let h_err = stderr_pipe
        .map(|err| spawn_pipe_reader(err, Arc::clone(&stderr_cap), Arc::clone(&pipe_signal)));

    let start = Instant::now();
    let mut timed_out = false;
    let mut cancelled = false;
    let mut poll_ms = BASH_POLL_MIN_MS;
    let mut last_progress_at = Instant::now();
    let mut last_progress_bytes = 0usize;
    let exit_status = loop {
        if ctx.cancel.load(Ordering::Relaxed) || selt_shared::tty::termination_signal_received() {
            cancelled = true;
            kill_process_group(&mut child);
            break child.wait().ok();
        }
        match child.try_wait() {
            Ok(Some(status)) => break Some(status),
            Ok(None) => {
                let elapsed = start.elapsed();
                if elapsed >= timeout {
                    timed_out = true;
                    kill_process_group(&mut child);
                    break child.wait().ok();
                }
                if let Some(cb) = on_progress.as_deref_mut()
                    && last_progress_at.elapsed() >= BASH_PROGRESS_INTERVAL
                {
                    if let Some((total_bytes, label)) = format_live_bash_progress(
                        elapsed,
                        last_progress_bytes,
                        &stdout_cap,
                        &stderr_cap,
                    ) {
                        last_progress_bytes = total_bytes;
                        cb(&label);
                    }
                    last_progress_at = Instant::now();
                }
                std::thread::sleep(Duration::from_millis(poll_ms));
                poll_ms = (poll_ms * 2).min(BASH_POLL_MAX_MS);
            }
            Err(_) => break child.wait().ok(),
        }
    };

    let mut readers = [h_out, h_err];
    pipe_signal.wait_and_join(&mut readers, Duration::from_millis(BASH_PIPE_DRAIN_MS));

    if !crate::permissions::is_read_only_bash_command(command) {
        crate::tools::fs_index::mark_workspace_dirty(&ctx.cwd);
    }

    let (out_text, out_trunc, out_total) = stdout_cap
        .lock()
        .map(|mut g| std::mem::take(&mut *g))
        .unwrap_or_default()
        .into_string();
    let (err_text, err_trunc, err_total) = stderr_cap
        .lock()
        .map(|mut g| std::mem::take(&mut *g))
        .unwrap_or_default()
        .into_string();

    let text = if err_text.is_empty() && !out_trunc {
        out_text
    } else {
        let mut sections = Vec::with_capacity(2);
        if !out_text.is_empty() {
            if out_trunc {
                sections.push(format!(
                    "...[stdout tail: kept last {BASH_CAP_BYTES} of {out_total} bytes]\n{out_text}"
                ));
            } else {
                sections.push(out_text);
            }
        }
        if !err_text.is_empty() {
            let prefix = if err_trunc {
                format!("...[stderr tail: kept last {BASH_CAP_BYTES} of {err_total} bytes]\n")
            } else {
                String::new()
            };
            if sections.is_empty() {
                sections.push(format!("{prefix}{err_text}"));
            } else {
                sections.push(format!("[stderr]\n{prefix}{err_text}"));
            }
        }
        sections.join("\n")
    };

    let exit_code = exit_status.and_then(|s| s.code());
    if cancelled {
        ToolExecResult {
            content: if text.is_empty() {
                "error: command cancelled".to_string()
            } else {
                format!("{text}\n[command cancelled]")
            },
            images: Vec::new(),
            is_error: true,
            executed: true,
            exit_code,
            touched_path: None,
            repro: Some(command.to_string()),
            secret_approval_refused: false,
        }
    } else if timed_out {
        ToolExecResult {
            content: format!("{text}\n[command timed out after {}s]", timeout.as_secs()),
            images: Vec::new(),
            is_error: true,
            executed: true,
            exit_code,
            touched_path: None,
            repro: Some(command.to_string()),
            secret_approval_refused: false,
        }
    } else {
        let ok = exit_status.is_some_and(|s| s.success());
        let body = if text.trim().is_empty() {
            if ok {
                "(no output)".to_string()
            } else {
                format!("exit {}", exit_code.unwrap_or(-1))
            }
        } else if ok {
            text
        } else {
            format!("{text}\n[exit {}]", exit_code.unwrap_or(-1))
        };
        ToolExecResult {
            content: body,
            images: Vec::new(),
            is_error: !ok,
            executed: true,
            exit_code,
            touched_path: None,
            repro: Some(command.to_string()),
            secret_approval_refused: false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strip_sensitive_env_removes_selt_ipc_and_hook_credentials() {
        let mut cmd = Command::new("bash");
        cmd.env("SELT_CLI_SOCK", "sentinel-sock")
            .env("SELT_CLI_TOKEN", "sentinel-tok")
            .env("SELT_EXTERNAL_HOOK_SOCKET", "sentinel-hook-sock")
            .env("SELT_EXTERNAL_HOOK_TOKEN", "sentinel-hook-tok")
            .env("SELT_KEEP_ME", "ok");
        strip_sensitive_env(&mut cmd);
        let out = cmd
            .arg("-c")
            .arg("printf '%s|%s|%s|%s|%s' \"$SELT_CLI_SOCK\" \"$SELT_CLI_TOKEN\" \"$SELT_EXTERNAL_HOOK_SOCKET\" \"$SELT_EXTERNAL_HOOK_TOKEN\" \"$SELT_KEEP_ME\"")
            .output()
            .unwrap();
        assert!(out.status.success());
        assert_eq!(String::from_utf8_lossy(&out.stdout), "||||ok");
    }

    #[test]
    fn is_stripped_child_env_key_matches_canonical_prefixes_case_insensitively() {
        use crate::tools::is_stripped_child_env_key;
        for blocked in [
            "PI_SESSION_ID",
            "pi_foo",
            "SELT_CLI_SOCK",
            "SELT_CLI_TOKEN",
            "SELT_CLI_EXTRA",
            "selt_cli_lower",
            "SELT_EXTERNAL_HOOK_SOCKET",
            "SELT_EXTERNAL_HOOK_TOKEN",
            "SELT_EXTERNAL_HOOK_ANY",
            "SELT_INITIAL_PROMPT",
            "selt_initial_prompt",
        ] {
            assert!(
                is_stripped_child_env_key(blocked),
                "expected stripped: {blocked}"
            );
        }
        for kept in [
            "PATH",
            "HOME",
            "SELT_KEEP_ME",
            "SELT_PROJECT_KEY",
            "API_KEY",
        ] {
            assert!(!is_stripped_child_env_key(kept), "expected kept: {kept}");
        }
    }

    #[cfg(unix)]
    static TEST_BG_LOCK: Mutex<()> = Mutex::new(());

    #[cfg(unix)]
    #[test]
    fn detached_background_and_open_pipe_children_do_not_hang_or_stall() {
        let _bg_guard = TEST_BG_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        use selt_shared::permissions::{AgentPermissionMode, ProjectPermissionRules};
        use std::sync::atomic::AtomicBool;

        let tmp_events = std::env::temp_dir().join(format!(
            "selt-bash-test-events-{}",
            uuid::Uuid::new_v4().simple()
        ));
        std::fs::create_dir_all(&tmp_events).unwrap();

        let ctx = ToolContext {
            cwd: std::env::temp_dir(),
            allow_paths: Default::default(),
            protected_paths: Default::default(),
            skills: Vec::new(),
            permission_mode: AgentPermissionMode::Always,
            permission_rules: ProjectPermissionRules::default(),
            cancel: Arc::new(AtomicBool::new(false)),
            approve_bash: None,
            subagent_claims_ctx: Some((tmp_events.clone(), "term-test".into(), None)),
            sessions_root: None,
            current_session_id: None,
            provider: None,
            worldline_candidate: false,
            project_key: None,
            memory_root: None,
        };

        // Detached background child with redirected stdio returns immediately (no `trap -- wait EXIT` hang).
        let t0 = Instant::now();
        let bg = run_bash(
            &ctx,
            &serde_json::json!({
                "command": "sleep 2 >/dev/null 2>&1 & echo done",
                "timeout_s": 5
            }),
        );
        assert!(!bg.is_error, "unexpected error: {}", bg.content);
        assert!(bg.content.contains("done"));
        assert!(
            t0.elapsed() < Duration::from_millis(1_000),
            "detached bg command should not wait for child: {:?}",
            t0.elapsed()
        );

        // Grandchild keeping stdout/stderr pipes open shares a single bounded 250ms drain window.
        let t1 = Instant::now();
        let open_fd = run_bash(
            &ctx,
            &serde_json::json!({
                "command": "(sleep 3 &) ; echo piped",
                "timeout_s": 5
            }),
        );
        assert!(!open_fd.is_error, "unexpected error: {}", open_fd.content);
        assert!(open_fd.content.contains("piped"));
        assert!(
            t1.elapsed() < Duration::from_millis(1_200),
            "open-fd drain should finish within shared budget, took {:?}",
            t1.elapsed()
        );

        // Live progress callback fires during a multi-step bash command.
        let mut updates = Vec::new();
        let mut cb = |line: &str| updates.push(line.to_string());
        let streamed = run_bash_with_progress(
            &ctx,
            &serde_json::json!({
                "command": "echo step-one; sleep 0.16; echo step-two",
                "timeout_s": 5
            }),
            Some(&mut cb),
        );
        assert!(!streamed.is_error);
        assert!(
            updates.iter().any(|u| u.contains("step-one")),
            "expected live progress update containing step-one, got: {updates:?}"
        );

        // Carriage-return progress bars (`\r`) surface the latest segment cleanly.
        let mut cap = TailCapture::default();
        cap.push(b"downloading 10%\rdownloading 50%\rdownloading 100%");
        assert_eq!(cap.live_tail_line(80).as_deref(), Some("downloading 100%"));

        // `background: true` returns quickly with pid, log path, initial output, and kill hint.
        let t2 = Instant::now();
        let bg_mode = run_bash(
            &ctx,
            &serde_json::json!({
                "command": "echo server-ready; sleep 10",
                "background": true
            }),
        );
        assert!(!bg_mode.is_error, "unexpected error: {}", bg_mode.content);
        assert!(bg_mode.content.contains("Started background process"));
        assert!(bg_mode.content.contains("server-ready"));
        assert!(bg_mode.content.contains("Stop with: kill -- -"));
        assert!(t2.elapsed() < Duration::from_millis(1_500));

        // Background job is inspectable locally (list + live log tail) and stoppable by job_id.
        let jobs = list_local_bg_jobs();
        let active = jobs
            .iter()
            .find(|j| j.manifest.command.contains("server-ready"))
            .expect("background job should be listed in local registry");
        assert!(active.manifest.status.is_active());
        assert!(active_background_bash_count() >= 1);
        let detail = load_local_bg_job_detail(&active.manifest.job_id).unwrap();
        assert!(detail.output.contains("server-ready"));
        assert!(stop_background_bash_job(&active.manifest.job_id));

        // Guard ordering: redundant sessions bash is refused even when `background: true`.
        let bypassed = run_bash(
            &ctx,
            &serde_json::json!({
                "command": "selt sessions list",
                "background": true
            }),
        );
        assert!(bypassed.is_error);

        reap_background_bash_jobs();
        let _ = std::fs::remove_dir_all(&tmp_events);
    }

    #[cfg(unix)]
    #[test]
    fn background_bash_allocates_disjoint_ids_and_tracks_detached_stdio_daemonizers() {
        let _bg_guard = TEST_BG_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        use selt_shared::permissions::{AgentPermissionMode, ProjectPermissionRules};
        use std::sync::atomic::AtomicBool;

        let tmp_events = std::env::temp_dir().join(format!(
            "selt-bash-bg-collision-{}",
            uuid::Uuid::new_v4().simple()
        ));
        let term_dir = ensure_private_bg_jobs_dir(&tmp_events, "term-shared").unwrap();
        // Pre-seed conflicting files as if a restarted session or sibling subagent used bgcmd-1..2.
        std::fs::write(term_dir.join("bgcmd-1.log"), b"prior\n").unwrap();
        std::fs::write(term_dir.join("bgcmd-2.stop"), b"").unwrap();

        let ctx = ToolContext {
            cwd: std::env::temp_dir(),
            allow_paths: Default::default(),
            protected_paths: Default::default(),
            skills: Vec::new(),
            permission_mode: AgentPermissionMode::Always,
            permission_rules: ProjectPermissionRules::default(),
            cancel: Arc::new(AtomicBool::new(false)),
            approve_bash: None,
            subagent_claims_ctx: Some((tmp_events.clone(), "term-shared".into(), None)),
            sessions_root: None,
            current_session_id: None,
            provider: None,
            worldline_candidate: false,
            project_key: None,
            memory_root: None,
        };

        // Detached-stdio daemonizer exits its initial shell quickly while leaving a PGID grandchild.
        let daemon = run_bash(
            &ctx,
            &serde_json::json!({
                "command": "sleep 10 >/dev/null 2>&1 &",
                "background": true
            }),
        );
        assert!(!daemon.is_error, "unexpected error: {}", daemon.content);
        assert!(
            daemon.content.contains("Started background process"),
            "detached daemonizer must stay tracked: {}",
            daemon.content
        );
        let jobs = selt_shared::bg_jobs::list_bg_jobs(&tmp_events, Some("term-shared"));
        assert_eq!(jobs.len(), 1);
        assert!(
            bg_job_number(&jobs[0].manifest.job_id) >= 3,
            "allocator must skip pre-existing bgcmd-1/bgcmd-2, got {}",
            jobs[0].manifest.job_id
        );
        assert!(jobs[0].manifest.status.is_active());

        reap_background_bash_jobs();
        let after = selt_shared::bg_jobs::list_bg_jobs(&tmp_events, Some("term-shared"));
        assert_eq!(after.len(), 1);
        assert!(!after[0].manifest.status.is_active());
        let _ = std::fs::remove_dir_all(&tmp_events);
    }

    #[test]
    fn tail_capture_ring_buffer_preserves_exact_utf8_tail_across_multiple_wraps() {
        let mut cap = TailCapture::default();
        let chunk = "0123456789abcdef\n".repeat(300); // 5,100 bytes
        for _ in 0..8 {
            cap.push(chunk.as_bytes());
        }
        cap.push(b"FINAL_MARKER_OK\n");
        let (out, trunc, total) = cap.into_string();
        assert!(trunc);
        assert_eq!(total, chunk.len() * 8 + "FINAL_MARKER_OK\n".len());
        assert!(out.len() <= BASH_CAP_BYTES);
        assert!(out.ends_with("FINAL_MARKER_OK\n"));

        // Exact-cap single push on an empty buffer must not falsely report truncation,
        // and any subsequent byte must cleanly transition to circular truncated mode.
        let mut exact = TailCapture::with_cap(16 * 1024);
        exact.push(&vec![b'a'; 16 * 1024]);
        let (s1, t1, n1) = exact.into_string();
        assert!(!t1);
        assert_eq!(n1, 16 * 1024);
        assert_eq!(s1.len(), 16 * 1024);

        let mut over = TailCapture::with_cap(16 * 1024);
        over.push(&vec![b'a'; 16 * 1024]);
        over.push(b"Z");
        let (s2, t2, n2) = over.into_string();
        assert!(t2);
        assert_eq!(n2, 16 * 1024 + 1);
        assert_eq!(s2.len(), 16 * 1024);
        assert!(s2.ends_with('Z'));
    }

    #[test]
    fn resolve_bash_timeout_input_supports_timeout_ms_alias_and_precedence() {
        use serde_json::json;

        assert_eq!(BASH_MIN_TIMEOUT_MS, 1);
        assert_eq!(BASH_MAX_TIMEOUT_MS, 1_800_000);
        assert_eq!(
            resolve_bash_timeout_input(&json!({ "timeout_ms": 500 })),
            Duration::from_secs(1)
        );
        assert_eq!(
            resolve_bash_timeout_input(&json!({ "timeout_ms": 1500 })),
            Duration::from_secs(2)
        );
        assert_eq!(
            resolve_bash_timeout_input(&json!({ "timeout_ms": 30000 })),
            Duration::from_secs(30)
        );
        assert_eq!(
            resolve_bash_timeout_input(&json!({ "timeout_ms": 9_999_999 })),
            Duration::from_secs(BASH_MAX_TIMEOUT_S)
        );
        assert_eq!(
            resolve_bash_timeout_input(&json!({ "timeout": 45 })),
            Duration::from_secs(45)
        );
        // `timeout_s` wins over both aliases; `timeout` wins over `timeout_ms`.
        assert_eq!(
            resolve_bash_timeout_input(
                &json!({ "timeout_s": 10, "timeout": 45, "timeout_ms": 30000 })
            ),
            Duration::from_secs(10)
        );
        assert_eq!(
            resolve_bash_timeout_input(&json!({ "timeout": 45, "timeout_ms": 30000 })),
            Duration::from_secs(45)
        );
        assert_eq!(
            resolve_bash_timeout_input(&json!({})),
            Duration::from_secs(BASH_DEFAULT_TIMEOUT_S)
        );
        assert_eq!(resolve_bash_timeout(Some(0)), Duration::from_secs(1));

        // The declared bash schema accepts the new optional timeout forms.
        let defs = crate::tools::builtin_tool_definitions();
        let bash = defs.iter().find(|d| d.name == "bash").unwrap();
        for input in [
            json!({ "command": "true", "timeout_ms": 30000 }),
            json!({ "command": "true", "timeout_ms": 120000 }),
            json!({ "command": "true", "timeout": 30 }),
            json!({ "command": "true", "timeout_s": 30 }),
        ] {
            assert_eq!(
                crate::tool_dispatch::validate_builtin_input("bash", &input, &bash.schema),
                None,
                "{input}"
            );
        }
        let bad = json!({ "command": "true", "timeout_ms": 0 });
        assert!(crate::tool_dispatch::validate_builtin_input("bash", &bad, &bash.schema).is_some());
    }
}
