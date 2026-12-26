//! Interruptible bash tool with process-group ownership, bounded output, and timeout/cancel kill.

use std::fs::OpenOptions;
use std::io::Read as _;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::{Duration, Instant};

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
static BG_LOG_SEQ: AtomicU64 = AtomicU64::new(1);

struct BgRegistry {
    pids: Mutex<Vec<u32>>,
    logs: Mutex<Vec<PathBuf>>,
}

impl BgRegistry {
    fn new() -> Self {
        Self {
            pids: Mutex::new(Vec::new()),
            logs: Mutex::new(Vec::new()),
        }
    }

    fn track(&self, pid: u32, log_path: PathBuf) {
        if pid > 1
            && let Ok(mut guard) = self.pids.lock()
        {
            guard.push(pid);
        }
        if let Ok(mut guard) = self.logs.lock() {
            guard.push(log_path);
        }
    }

    fn untrack_pid(&self, pid: u32) {
        if let Ok(mut guard) = self.pids.lock() {
            guard.retain(|&p| p != pid);
        }
    }

    fn reap_all(&self) {
        if let Ok(mut guard) = self.pids.lock() {
            for pid in guard.drain(..) {
                let _ = selt_shared::kill_process_group(pid, true);
            }
        }
        if let Ok(mut guard) = self.logs.lock() {
            for path in guard.drain(..) {
                let _ = std::fs::remove_file(path);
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
    bg_registry().reap_all();
}

fn create_private_bg_log() -> Result<(PathBuf, std::fs::File), String> {
    let seq = BG_LOG_SEQ.fetch_add(1, Ordering::Relaxed);
    let path = std::env::temp_dir().join(format!("selt-bash-bg-{}-{seq}.log", std::process::id()));
    let mut opts = OpenOptions::new();
    opts.create_new(true).write(true).read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        opts.mode(0o600);
    }
    let file = opts
        .open(&path)
        .map_err(|e| format!("failed to create background log {}: {e}", path.display()))?;
    Ok((path, file))
}

fn read_bg_log_preview(path: &std::path::Path) -> String {
    let Ok(file) = std::fs::File::open(path) else {
        return String::new();
    };
    let mut buf = Vec::new();
    let _ = file
        .take((BASH_BG_INITIAL_LOG_BYTES + 1) as u64)
        .read_to_end(&mut buf);
    let truncated = buf.len() > BASH_BG_INITIAL_LOG_BYTES;
    if truncated {
        buf.truncate(BASH_BG_INITIAL_LOG_BYTES);
    }
    let text = String::from_utf8_lossy(&buf).trim().to_string();
    if truncated {
        format!("{text}\n...[truncated]")
    } else {
        text
    }
}

fn run_bash_background(
    ctx: &ToolContext,
    command: &str,
    sandbox_profile: Option<&str>,
) -> ToolExecResult {
    let (log_path, log_out) = match create_private_bg_log() {
        Ok(pair) => pair,
        Err(err) => return ToolExecResult::err(format!("error: {err}")),
    };
    let log_err = match log_out.try_clone() {
        Ok(f) => f,
        Err(e) => {
            let _ = std::fs::remove_file(&log_path);
            return ToolExecResult::err(format!("error: failed to clone log fd: {e}"));
        }
    };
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
        .stdout(Stdio::from(log_out))
        .stderr(Stdio::from(log_err));

    strip_sensitive_env(&mut cmd);

    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt as _;
        cmd.process_group(0);
    }

    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => {
            let _ = std::fs::remove_file(&log_path);
            return ToolExecResult::err(format!("error: failed to spawn bash: {e}"));
        }
    };

    let pid = child.id();
    let probe_deadline = Instant::now() + Duration::from_millis(BASH_BG_STARTUP_PROBE_MS);
    let mut poll_ms = 2u64;
    let early_exit = loop {
        if ctx.cancel.load(Ordering::Relaxed) {
            kill_process_group(&mut child);
            let _ = child.wait();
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

    let preview = read_bg_log_preview(&log_path);
    if let Some(status) = early_exit {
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

    bg_registry().track(pid, log_path.clone());
    // Detach reaper thread so the child doesn't linger as a zombie and its PID is
    // untracked immediately on exit (preventing PID-reuse hazards in long TUI sessions).
    std::thread::spawn(move || {
        let _ = child.wait();
        bg_registry().untrack_pid(pid);
    });

    let mut lines = vec![
        format!("Started background process (pid={pid}, pgid={pid})."),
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

    if input.get("background").and_then(Value::as_bool) == Some(true) {
        return run_bash_background(ctx, command, sandbox_profile.as_deref());
    }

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
        if ctx.cancel.load(Ordering::Relaxed) {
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
    #[test]
    fn detached_background_and_open_pipe_children_do_not_hang_or_stall() {
        use selt_shared::permissions::{AgentPermissionMode, ProjectPermissionRules};
        use std::sync::atomic::AtomicBool;

        let ctx = ToolContext {
            cwd: std::env::temp_dir(),
            allow_paths: Default::default(),
            protected_paths: Default::default(),
            skills: Vec::new(),
            permission_mode: AgentPermissionMode::Always,
            permission_rules: ProjectPermissionRules::default(),
            cancel: Arc::new(AtomicBool::new(false)),
            approve_bash: None,
            subagent_claims_ctx: None,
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
        reap_background_bash_jobs();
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
