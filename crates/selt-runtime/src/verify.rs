//! Verify & Evidence runtime (`v0.1.80:verify-detect.ts`, `verify-map.ts`,
//! `verify-source.ts`, and `sandbox.ts` offline execution).
//!
//! Detects project test commands (`npm run test`, `pytest`, `cargo test`, `go test`),
//! enforces the one-ticket-one-run invariant (`VerifyMap`), runs verification off the
//! UI thread with sanitized env, timeout, cancel, and macOS offline `sandbox-exec`
//! network denial, and tracks per-terminal freshness + bounded UTF-8 report tails.

use std::collections::{BTreeMap, VecDeque};
use std::fs;
#[cfg(unix)]
use std::os::unix::process::CommandExt as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use serde_json::Value;

pub const VERIFY_OUTPUT_TAIL_MAX_BYTES: usize = 6_000;
const DEFAULT_VERIFY_TIMEOUT_SECS: u64 = 120;
const SANDBOX_EXEC_BIN: &str = "/usr/bin/sandbox-exec";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DetectedTestCommand {
    pub command: String,
    pub args: Vec<String>,
    pub label: String,
}

#[derive(Debug, Clone, PartialEq)]
pub struct BenchmarkConfig {
    pub command: Vec<String>,
    pub unit: String,
    pub direction: BenchmarkDirection,
    pub samples: usize,
    pub threshold_pct: f64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BenchmarkDirection {
    Lower,
    Higher,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum VerifyState {
    #[default]
    Untested,
    Running,
    Pass,
    Fail,
    Timeout,
    Cancelled,
    Stale,
}

impl VerifyState {
    pub fn label(self) -> &'static str {
        match self {
            Self::Untested => "Not run",
            Self::Running => "Running…",
            Self::Pass => "Passed",
            Self::Fail => "Failed",
            Self::Timeout => "Timed out",
            Self::Cancelled => "Cancelled",
            Self::Stale => "Outdated",
        }
    }

    pub fn is_terminal_result(self) -> bool {
        matches!(
            self,
            Self::Pass | Self::Fail | Self::Timeout | Self::Cancelled
        )
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct VerifySource {
    pub root: String,
    pub workspace_id: String,
    pub tree: String,
    pub revision: u64,
    pub observation_epoch: u64,
    pub generation: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct VerifyResult {
    pub state: VerifyState,
    pub exit_code: Option<i32>,
    pub started_at_ms: u64,
    pub finished_at_ms: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct VerifyInfo {
    pub run_id: Option<String>,
    pub state: VerifyState,
    pub command: Option<String>,
    pub summary: Option<String>,
    pub source: Option<VerifySource>,
    pub result: Option<VerifyResult>,
    pub stale_reason: Option<String>,
}

/// One-ticket-one-run citation map (`v0.1.80:electron/verify-map.ts`).
/// Fails closed if a second ticket attempts to cite the same verify run id.
#[derive(Default)]
pub struct VerifyMap {
    cited: BTreeMap<String, String>,
}

impl VerifyMap {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn cite(&mut self, verify_run_id: &str, ticket_id: &str) -> Result<(), String> {
        let run = verify_run_id.trim();
        let ticket = ticket_id.trim();
        if run.is_empty() {
            return Err("verify run id is required".to_string());
        }
        if ticket.is_empty() {
            return Err("ticket id is required".to_string());
        }
        if let Some(existing) = self.cited.get(run) {
            if existing == ticket {
                return Ok(());
            }
            return Err(format!("verify run already closes ticket {existing}"));
        }
        self.cited.insert(run.to_string(), ticket.to_string());
        Ok(())
    }

    pub fn ticket_for(&self, verify_run_id: &str) -> Option<&str> {
        let run = verify_run_id.trim();
        if run.is_empty() {
            None
        } else {
            self.cited.get(run).map(String::as_str)
        }
    }
}

/// Detect the project's test command from live workspace files (`v0.1.80:detectTestCommand`).
pub fn detect_test_command(cwd: &Path) -> Option<DetectedTestCommand> {
    if let Some(pkg) = safe_workspace_read(cwd, "package.json")
        && let Some((name, _body)) = test_script_from_pkg(&pkg)
    {
        return Some(DetectedTestCommand {
            command: "npm".to_string(),
            args: vec!["run".to_string(), name.clone()],
            label: format!("npm run {name}"),
        });
    }
    detect_test_from_files(cwd)
}

/// Resolve an immutable `package.json` test script body for captured-state evidence.
pub fn detect_test_from_pkg_text(pkg_text: &str) -> Option<DetectedTestCommand> {
    let (name, body) = test_script_from_pkg(pkg_text)?;
    Some(DetectedTestCommand {
        command: "/bin/sh".to_string(),
        args: vec!["-c".to_string(), body],
        label: format!("npm run {name}"),
    })
}

/// Parse `package.json`'s `selt.benchmark` config (`v0.1.80:benchmarkConfigFrom`).
pub fn benchmark_config_from_pkg_text(pkg_text: &str) -> Option<BenchmarkConfig> {
    let val: Value = serde_json::from_str(pkg_text).ok()?;
    let cfg = val.get("selt")?.get("benchmark")?;
    let body = cfg.get("command")?.as_str()?.trim();
    if body.is_empty() {
        return None;
    }
    let unit = cfg
        .get("unit")
        .and_then(Value::as_str)
        .unwrap_or("ms")
        .to_string();
    let direction = match cfg.get("direction").and_then(Value::as_str) {
        Some("higher") => BenchmarkDirection::Higher,
        _ => BenchmarkDirection::Lower,
    };
    let samples = cfg
        .get("samples")
        .and_then(Value::as_u64)
        .unwrap_or(5)
        .clamp(3, 10) as usize;
    let threshold_pct = cfg
        .get("thresholdPct")
        .and_then(Value::as_f64)
        .unwrap_or(5.0)
        .max(1.0)
        / 100.0;
    Some(BenchmarkConfig {
        command: vec!["/bin/sh".to_string(), "-c".to_string(), body.to_string()],
        unit,
        direction,
        samples,
        threshold_pct,
    })
}

pub fn detect_test_from_files(cwd: &Path) -> Option<DetectedTestCommand> {
    if cwd.join("pytest.ini").is_file() {
        return Some(DetectedTestCommand {
            command: "pytest".to_string(),
            args: Vec::new(),
            label: "pytest".to_string(),
        });
    }
    if let Some(pyproj) = safe_workspace_read(cwd, "pyproject.toml")
        && pyproj.contains("[tool.pytest")
    {
        return Some(DetectedTestCommand {
            command: "pytest".to_string(),
            args: Vec::new(),
            label: "pytest".to_string(),
        });
    }
    if cwd.join("Cargo.toml").is_file() {
        return Some(DetectedTestCommand {
            command: "cargo".to_string(),
            args: vec!["test".to_string()],
            label: "cargo test".to_string(),
        });
    }
    if cwd.join("go.mod").is_file() {
        return Some(DetectedTestCommand {
            command: "go".to_string(),
            args: vec!["test".to_string(), "./...".to_string()],
            label: "go test ./...".to_string(),
        });
    }
    None
}

fn safe_workspace_read(root: &Path, rel_path: &str) -> Option<String> {
    let canon_root = fs::canonicalize(root).ok()?;
    let canon_file = fs::canonicalize(root.join(rel_path)).ok()?;
    if !canon_file.starts_with(&canon_root) || !canon_file.is_file() {
        return None;
    }
    fs::read_to_string(canon_file).ok()
}

fn test_script_from_pkg(pkg_text: &str) -> Option<(String, String)> {
    let val: Value = serde_json::from_str(pkg_text).ok()?;
    let scripts = val.get("scripts")?.as_object()?;
    let chosen = if scripts.contains_key("test") {
        "test".to_string()
    } else {
        scripts.keys().find(|k| k.starts_with("test:"))?.clone()
    };
    let body = scripts.get(&chosen)?.as_str()?.trim();
    if body.is_empty() {
        None
    } else {
        Some((chosen, body.to_string()))
    }
}

pub fn is_verify_source_current(
    tested: Option<&VerifySource>,
    current: Option<&VerifySource>,
) -> bool {
    matches!((tested, current), (Some(a), Some(b)) if a == b)
}

pub fn invalidate_verify(verify: &VerifyInfo, reason: &str) -> VerifyInfo {
    if matches!(
        verify.state,
        VerifyState::Untested | VerifyState::Running | VerifyState::Stale
    ) {
        return verify.clone();
    }
    let mut next = verify.clone();
    let prev_summary = verify
        .summary
        .as_deref()
        .unwrap_or_else(|| verify.state.label());
    next.state = VerifyState::Stale;
    next.summary = Some(format!("outdated · {prev_summary}"));
    next.stale_reason = Some(reason.to_string());
    next
}

/// UTF-8 safe tail of verify output bounded to 6,000 bytes (`v0.1.80:verifyOutputTail`).
pub fn verify_output_tail(output: &str) -> String {
    let trimmed = output.trim();
    if trimmed.len() <= VERIFY_OUTPUT_TAIL_MAX_BYTES {
        return trimmed.to_string();
    }
    let mut start = trimmed.len() - VERIFY_OUTPUT_TAIL_MAX_BYTES;
    while start < trimmed.len() && !trimmed.is_char_boundary(start) {
        start += 1;
    }
    trimmed[start..].to_string()
}

/// Format a structured Markdown verify report for Checks Details and Send-to-Terminal.
pub fn format_verify_context(verify: &VerifyInfo, output: Option<&str>) -> String {
    let status_tag = |s: VerifyState| match s {
        VerifyState::Pass => "✅ PASSED",
        VerifyState::Fail => "❌ FAILED",
        VerifyState::Timeout => "⏰ TIMED OUT",
        VerifyState::Cancelled => "CANCELLED",
        VerifyState::Stale => "⚠️ OUTDATED",
        VerifyState::Running => "RUNNING",
        VerifyState::Untested => "NOT RUN",
    };
    let cmd = verify.command.as_deref().unwrap_or("unknown");
    let mut out = format!("## Test run — `{cmd}`\n\n");
    let exit_part = verify
        .result
        .as_ref()
        .and_then(|r| r.exit_code)
        .map(|c| format!(" (exit code {c})"))
        .unwrap_or_default();
    if verify.state == VerifyState::Stale {
        out.push_str(&format!("**Status:** {}\n\n", status_tag(verify.state)));
    } else {
        out.push_str(&format!(
            "**Status:** {}{exit_part}\n\n",
            status_tag(verify.state)
        ));
    }
    if let Some(reason) = &verify.stale_reason {
        out.push_str(&format!("**Validity:** {reason}\n\n"));
    }
    if let Some(res) = &verify.result {
        if verify.state == VerifyState::Stale {
            out.push_str(&format!(
                "**Historical execution:** {}{exit_part}\n\n",
                status_tag(res.state)
            ));
        }
        let elapsed = res.finished_at_ms.saturating_sub(res.started_at_ms);
        out.push_str(&format!("**Elapsed:** {elapsed} ms\n\n"));
    }
    let body = verify_output_tail(output.unwrap_or(""));
    if !body.is_empty() {
        out.push_str("```text\n");
        out.push_str(&body);
        out.push_str("\n```\n");
    }
    out
}

/// Minimal macOS `sandbox-exec` profile denying all network access for offline Verify runs.
pub fn offline_verify_sandbox_profile() -> &'static str {
    "(version 1)\n(allow default)\n(deny network*)\n"
}

struct VerifyFinishedMsg {
    terminal_id: String,
    generation: u64,
    run_id: String,
    command_label: String,
    result: VerifyResult,
    output: String,
}

#[derive(Default)]
struct TerminalVerifyEntry {
    generation: u64,
    cwd: Option<PathBuf>,
    info: VerifyInfo,
    output: String,
    cancel: Option<Arc<AtomicBool>>,
}

/// Background Verify runner & per-terminal freshness store (zero UI blocking).
pub struct VerifyManager {
    by_terminal: BTreeMap<String, TerminalVerifyEntry>,
    pub citations: VerifyMap,
    tx: mpsc::Sender<VerifyFinishedMsg>,
    rx: mpsc::Receiver<VerifyFinishedMsg>,
    waker: Option<Arc<dyn Fn() + Send + Sync>>,
    next_run_seq: u64,
}

impl Default for VerifyManager {
    fn default() -> Self {
        Self::new()
    }
}

impl VerifyManager {
    pub fn new() -> Self {
        let (tx, rx) = mpsc::channel();
        Self {
            by_terminal: BTreeMap::new(),
            citations: VerifyMap::new(),
            tx,
            rx,
            waker: None,
            next_run_seq: 1,
        }
    }

    pub fn set_waker(&mut self, waker: Arc<dyn Fn() + Send + Sync>) {
        self.waker = Some(waker);
    }

    pub fn remove_terminal(&mut self, terminal_id: &str) {
        if let Some(entry) = self.by_terminal.remove(terminal_id)
            && let Some(cancel) = entry.cancel
        {
            cancel.store(true, Ordering::Relaxed);
        }
    }

    pub fn info_for(&self, terminal_id: &str) -> VerifyInfo {
        self.by_terminal
            .get(terminal_id)
            .map(|e| e.info.clone())
            .unwrap_or_default()
    }

    pub fn report_for(&self, terminal_id: &str, generation: u64) -> Option<String> {
        let entry = self.by_terminal.get(terminal_id)?;
        if entry.generation != generation {
            return None;
        }
        Some(format_verify_context(&entry.info, Some(&entry.output)))
    }

    pub fn invalidate_terminal(&mut self, terminal_id: &str, reason: &str) {
        if let Some(entry) = self.by_terminal.get_mut(terminal_id) {
            entry.info = invalidate_verify(&entry.info, reason);
        }
    }

    pub fn invalidate_all(&mut self, reason: &str) {
        for entry in self.by_terminal.values_mut() {
            entry.info = invalidate_verify(&entry.info, reason);
        }
    }

    pub fn invalidate_for_roots(&mut self, roots: &[PathBuf], reason: &str) {
        if roots.is_empty() {
            return;
        }
        for entry in self.by_terminal.values_mut() {
            let affected = entry.cwd.as_ref().is_none_or(|cwd| {
                roots
                    .iter()
                    .any(|r| cwd == r || cwd.starts_with(r) || r.starts_with(cwd))
            });
            if affected {
                entry.info = invalidate_verify(&entry.info, reason);
            }
        }
    }

    pub fn cancel_verify(&mut self, terminal_id: &str) {
        if let Some(entry) = self.by_terminal.get_mut(terminal_id)
            && let Some(cancel) = entry.cancel.take()
        {
            cancel.store(true, Ordering::Relaxed);
        }
    }

    /// Start a background Verify run for `terminal_id` using either `custom_shell_cmd`
    /// or auto-detected project tests.
    pub fn start_verify(
        &mut self,
        terminal_id: &str,
        generation: u64,
        cwd: PathBuf,
        custom_shell_cmd: Option<&str>,
        sandbox_offline: bool,
    ) -> Result<String, String> {
        let cmd = if let Some(custom) = custom_shell_cmd.map(str::trim).filter(|s| !s.is_empty()) {
            DetectedTestCommand {
                command: "/bin/sh".to_string(),
                args: vec!["-c".to_string(), custom.to_string()],
                label: custom.to_string(),
            }
        } else {
            detect_test_command(&cwd).ok_or_else(|| {
                "No test command detected (package.json, pytest, Cargo.toml, or go.mod)".to_string()
            })?
        };

        self.cancel_verify(terminal_id);
        let run_id = format!("verify-{}", self.next_run_seq);
        self.next_run_seq += 1;

        let cancel = Arc::new(AtomicBool::new(false));
        let canonical_cwd = fs::canonicalize(&cwd).unwrap_or_else(|_| cwd.clone());
        let entry = self.by_terminal.entry(terminal_id.to_string()).or_default();
        entry.generation = generation;
        entry.cwd = Some(canonical_cwd.clone());
        entry.cancel = Some(Arc::clone(&cancel));
        entry.output.clear();
        entry.info = VerifyInfo {
            run_id: Some(run_id.clone()),
            state: VerifyState::Running,
            command: Some(cmd.label.clone()),
            summary: Some(format!("running {}", cmd.label)),
            source: Some(VerifySource {
                root: canonical_cwd.to_string_lossy().into_owned(),
                workspace_id: terminal_id.to_string(),
                tree: "workspace".to_string(),
                revision: self.next_run_seq.saturating_sub(1),
                observation_epoch: now_ms(),
                generation,
            }),
            result: None,
            stale_reason: None,
        };

        let tx = self.tx.clone();
        let wake = self.waker.clone();
        let tid = terminal_id.to_string();
        let run_id_bg = run_id.clone();
        std::thread::spawn(move || {
            let (result, output) = run_verify_blocking(
                &cmd,
                &cwd,
                &cancel,
                Duration::from_secs(DEFAULT_VERIFY_TIMEOUT_SECS),
                sandbox_offline,
            );
            let _ = tx.send(VerifyFinishedMsg {
                terminal_id: tid,
                generation,
                run_id: run_id_bg,
                command_label: cmd.label,
                result,
                output,
            });
            if let Some(w) = wake {
                w();
            }
        });
        Ok(run_id)
    }

    /// Drain finished background verify runs; returns `true` when UI state changed.
    pub fn poll(&mut self) -> bool {
        let mut changed = false;
        while let Ok(msg) = self.rx.try_recv() {
            let Some(entry) = self.by_terminal.get_mut(&msg.terminal_id) else {
                continue;
            };
            if entry.generation != msg.generation
                || entry.info.run_id.as_deref() != Some(msg.run_id.as_str())
            {
                continue;
            }
            entry.cancel = None;
            entry.output = verify_output_tail(&msg.output);
            let elapsed = msg
                .result
                .finished_at_ms
                .saturating_sub(msg.result.started_at_ms);
            let summary = match msg.result.state {
                VerifyState::Pass => format!("passed in {elapsed} ms"),
                VerifyState::Fail => format!(
                    "failed (exit {}) in {elapsed} ms",
                    msg.result.exit_code.unwrap_or(-1)
                ),
                VerifyState::Timeout => format!("timed out after {elapsed} ms"),
                VerifyState::Cancelled => "cancelled".to_string(),
                other => other.label().to_string(),
            };
            entry.info = VerifyInfo {
                run_id: Some(msg.run_id),
                state: msg.result.state,
                command: Some(msg.command_label),
                summary: Some(summary),
                source: entry.info.source.clone(),
                result: Some(msg.result),
                stale_reason: None,
            };
            changed = true;
        }
        changed
    }
}

fn run_verify_blocking(
    cmd: &DetectedTestCommand,
    cwd: &Path,
    cancel: &AtomicBool,
    timeout: Duration,
    sandbox_offline: bool,
) -> (VerifyResult, String) {
    let started_at_ms = now_ms();
    let started = Instant::now();
    let use_macos_sandbox =
        cfg!(target_os = "macos") && sandbox_offline && Path::new(SANDBOX_EXEC_BIN).is_file();

    let mut builder = if use_macos_sandbox {
        let mut c = Command::new(SANDBOX_EXEC_BIN);
        c.arg("-p")
            .arg(offline_verify_sandbox_profile())
            .arg(&cmd.command)
            .args(&cmd.args);
        c
    } else if sandbox_offline {
        #[cfg(target_os = "linux")]
        let linux_unshare = Path::new("/usr/bin/unshare").is_file();
        #[cfg(not(target_os = "linux"))]
        let linux_unshare = false;
        if linux_unshare {
            let mut c = Command::new("/usr/bin/unshare");
            c.args(["-r", "-n", "--"]).arg(&cmd.command).args(&cmd.args);
            c
        } else {
            return (
                VerifyResult {
                    state: VerifyState::Fail,
                    exit_code: None,
                    started_at_ms,
                    finished_at_ms: now_ms(),
                },
                "Offline sandbox requested for Verify, but no sandbox binary (sandbox-exec/unshare) is available.".to_string(),
            );
        }
    } else {
        let mut c = Command::new(&cmd.command);
        c.args(&cmd.args);
        c
    };
    builder
        .current_dir(cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .env_clear();
    for (k, v) in crate::terminal::sanitize_child_env(&[]) {
        builder.env(k, v);
    }
    #[cfg(unix)]
    builder.process_group(0);

    let mut child = match builder.spawn() {
        Ok(c) => c,
        Err(err) => {
            return (
                VerifyResult {
                    state: VerifyState::Fail,
                    exit_code: None,
                    started_at_ms,
                    finished_at_ms: now_ms(),
                },
                format!("Failed to launch `{}`: {err}", cmd.label),
            );
        }
    };

    let stdout_h = child
        .stdout
        .take()
        .map(|p| std::thread::spawn(move || read_tail_bounded(p, VERIFY_OUTPUT_TAIL_MAX_BYTES)));
    let stderr_h = child
        .stderr
        .take()
        .map(|p| std::thread::spawn(move || read_tail_bounded(p, VERIFY_OUTPUT_TAIL_MAX_BYTES)));

    let mut timed_out = false;
    let mut cancelled = false;
    let status = loop {
        if cancel.load(Ordering::Relaxed) {
            cancelled = true;
            terminate_process_group(&mut child);
            break None;
        }
        if started.elapsed() >= timeout {
            timed_out = true;
            terminate_process_group(&mut child);
            break None;
        }
        match child.try_wait() {
            Ok(Some(st)) => break Some(st),
            Ok(None) => std::thread::sleep(Duration::from_millis(25)),
            Err(_) => break None,
        }
    };

    let (stdout_bytes, stderr_bytes) = if cancelled || timed_out {
        (Vec::new(), Vec::new())
    } else {
        (
            stdout_h.and_then(|h| h.join().ok()).unwrap_or_default(),
            stderr_h.and_then(|h| h.join().ok()).unwrap_or_default(),
        )
    };
    let mut combined = String::from_utf8_lossy(&stdout_bytes).into_owned();
    if !stderr_bytes.is_empty() {
        if !combined.is_empty() && !combined.ends_with('\n') {
            combined.push('\n');
        }
        combined.push_str(&String::from_utf8_lossy(&stderr_bytes));
    }

    let (state, exit_code) = if cancelled {
        (VerifyState::Cancelled, None)
    } else if timed_out {
        (VerifyState::Timeout, None)
    } else if let Some(st) = status {
        if st.success() {
            (VerifyState::Pass, st.code())
        } else {
            (VerifyState::Fail, st.code())
        }
    } else {
        (VerifyState::Fail, None)
    };

    (
        VerifyResult {
            state,
            exit_code,
            started_at_ms,
            finished_at_ms: now_ms(),
        },
        combined,
    )
}

fn read_tail_bounded<R: std::io::Read>(mut reader: R, max_bytes: usize) -> Vec<u8> {
    let mut ring: VecDeque<u8> = VecDeque::with_capacity(max_bytes);
    let mut chunk = [0u8; 4096];
    loop {
        match reader.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => {
                if n >= max_bytes {
                    ring.clear();
                    ring.extend(&chunk[n - max_bytes..n]);
                } else {
                    let overflow = (ring.len() + n).saturating_sub(max_bytes);
                    if overflow > 0 {
                        ring.drain(..overflow);
                    }
                    ring.extend(&chunk[..n]);
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => break,
        }
    }
    ring.into_iter().collect()
}

fn terminate_process_group(child: &mut std::process::Child) {
    #[cfg(unix)]
    {
        if let Ok(pid) = libc::pid_t::try_from(child.id())
            && pid > 0
        {
            // SAFETY: `libc::kill` with negative pid signals the child's process group
            // created via `CommandExt::process_group(0)`.
            unsafe {
                libc::kill(-pid, libc::SIGKILL);
            }
        }
    }
    let _ = child.kill();
    let _ = child.wait();
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicU64;

    static SEQ: AtomicU64 = AtomicU64::new(0);

    fn temp_root(label: &str) -> PathBuf {
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let dir =
            std::env::temp_dir().join(format!("selt-verify-{label}-{}-{n}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn detects_npm_pytest_cargo_and_go_and_parses_benchmark_config() {
        let npm_dir = temp_root("npm");
        fs::write(
            npm_dir.join("package.json"),
            r#"{"scripts":{"test:unit":"vitest run"},"selt":{"benchmark":{"command":"node bench.js","unit":"ops/s","direction":"higher","samples":2,"thresholdPct":10}}}"#,
        )
        .unwrap();
        let det = detect_test_command(&npm_dir).unwrap();
        assert_eq!(det.label, "npm run test:unit");
        assert_eq!(det.command, "npm");
        let pkg = fs::read_to_string(npm_dir.join("package.json")).unwrap();
        let ev_cmd = detect_test_from_pkg_text(&pkg).unwrap();
        assert_eq!(ev_cmd.args, vec!["-c", "vitest run"]);
        let bm = benchmark_config_from_pkg_text(&pkg).unwrap();
        assert_eq!(bm.direction, BenchmarkDirection::Higher);
        assert_eq!(bm.samples, 3); // clamped [3, 10]

        let py_dir = temp_root("py");
        fs::write(py_dir.join("pyproject.toml"), "[tool.pytest.ini_options]\n").unwrap();
        assert_eq!(detect_test_command(&py_dir).unwrap().label, "pytest");

        let rs_dir = temp_root("rs");
        fs::write(rs_dir.join("Cargo.toml"), "[package]\nname=\"x\"\n").unwrap();
        assert_eq!(detect_test_command(&rs_dir).unwrap().label, "cargo test");

        let go_dir = temp_root("go");
        fs::write(go_dir.join("go.mod"), "module example.com/x\n").unwrap();
        assert_eq!(detect_test_command(&go_dir).unwrap().label, "go test ./...");

        for d in [npm_dir, py_dir, rs_dir, go_dir] {
            let _ = fs::remove_dir_all(d);
        }
    }

    #[test]
    fn verify_map_enforces_one_ticket_one_run_and_tail_respects_utf8() {
        let mut map = VerifyMap::new();
        assert!(map.cite("run-1", "T-10").is_ok());
        assert!(map.cite("run-1", "T-10").is_ok());
        let err = map.cite("run-1", "T-11").unwrap_err();
        assert!(err.contains("T-10"));
        assert_eq!(map.ticket_for("run-1"), Some("T-10"));

        let wide = "€".repeat(3_000); // 9,000 UTF-8 bytes
        let tail = verify_output_tail(&wide);
        assert!(tail.len() <= VERIFY_OUTPUT_TAIL_MAX_BYTES);
        assert!(tail.chars().all(|c| c == '€'));
    }

    #[test]
    fn verify_manager_runs_background_command_invalidates_and_formats_report() {
        let dir = temp_root("run");
        let mut mgr = VerifyManager::new();
        let run_id = mgr
            .start_verify("term-1", 2, dir.clone(), Some("echo all-green"), false)
            .unwrap();
        assert_eq!(mgr.info_for("term-1").state, VerifyState::Running);
        assert_eq!(
            mgr.info_for("term-1").run_id.as_deref(),
            Some(run_id.as_str())
        );

        let deadline = Instant::now() + Duration::from_secs(5);
        while !mgr.poll() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(15));
        }
        let info = mgr.info_for("term-1");
        assert_eq!(info.state, VerifyState::Pass);
        let report = mgr.report_for("term-1", 2).unwrap();
        assert!(report.contains("PASSED"));
        assert!(report.contains("all-green"));
        assert!(mgr.report_for("term-1", 99).is_none());

        mgr.invalidate_terminal("term-1", "files changed on disk");
        let stale = mgr.info_for("term-1");
        assert_eq!(stale.state, VerifyState::Stale);
        assert_eq!(stale.stale_reason.as_deref(), Some("files changed on disk"));
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn read_tail_bounded_caps_memory_and_preserves_trailing_bytes() {
        let mut big = vec![b'a'; 128 * 1024];
        big.extend_from_slice(b"TAIL_MARKER_12345");
        let tail = read_tail_bounded(std::io::Cursor::new(&big), VERIFY_OUTPUT_TAIL_MAX_BYTES);
        assert_eq!(tail.len(), VERIFY_OUTPUT_TAIL_MAX_BYTES);
        assert!(tail.ends_with(b"TAIL_MARKER_12345"));
    }
}
