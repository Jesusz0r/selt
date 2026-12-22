//! Lazy out-of-process `selt-browser-engine` process wrapper with clean teardown.

use std::collections::{HashMap, VecDeque};
use std::io::{BufRead, BufReader, BufWriter, Write};
use std::path::{Component, Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, SyncSender, TryRecvError, TrySendError};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use selt_shared::web_preview::{BrowserEngineCommand, BrowserEngineEvent};

use crate::terminal::{WakeCallback, sanitize_child_env};

const SIDECAR_STDIN_QUEUE_CAP: usize = 256;
const SIDECAR_STDERR_TAIL_LINES: usize = 8;
const SIDECAR_STDERR_LINE_MAX_CHARS: usize = 240;
const SIDECAR_CRASH_DIAGNOSTIC_MAX_CHARS: usize = 420;

type ShutdownSignal = Arc<(Mutex<bool>, Condvar)>;

fn pending_profile_shutdowns() -> &'static Mutex<HashMap<PathBuf, Vec<ShutdownSignal>>> {
    static MAP: OnceLock<Mutex<HashMap<PathBuf, Vec<ShutdownSignal>>>> = OnceLock::new();
    MAP.get_or_init(|| Mutex::new(HashMap::new()))
}

fn active_profile_counts() -> &'static Mutex<HashMap<PathBuf, usize>> {
    static MAP: OnceLock<Mutex<HashMap<PathBuf, usize>>> = OnceLock::new();
    MAP.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Normalize `cache_dir` into a canonical map key so `/var` vs `/private/var` or
/// relative paths always share the same lock/shutdown barrier, even before `dir` exists.
fn canonical_profile_key(dir: &Path) -> PathBuf {
    if let Ok(canon) = std::fs::canonicalize(dir) {
        return canon;
    }
    let abs = if dir.is_absolute() {
        dir.to_path_buf()
    } else {
        std::env::current_dir()
            .map(|cwd| cwd.join(dir))
            .unwrap_or_else(|_| dir.to_path_buf())
    };
    let mut tail: Vec<std::ffi::OsString> = Vec::new();
    let mut cur = abs.as_path();
    let base = loop {
        if let Ok(canon) = std::fs::canonicalize(cur) {
            break Some(canon);
        }
        let Some(name) = cur.file_name() else {
            break None;
        };
        tail.push(name.to_os_string());
        let Some(parent) = cur.parent() else {
            break None;
        };
        cur = parent;
    };
    let joined = if let Some(mut b) = base {
        for seg in tail.into_iter().rev() {
            b.push(seg);
        }
        b
    } else {
        abs
    };
    let mut normalized = PathBuf::new();
    for comp in joined.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                normalized.pop();
            }
            other => normalized.push(other.as_os_str()),
        }
    }
    normalized
}

fn mark_profile_active(dir: &Path) -> PathBuf {
    let key = canonical_profile_key(dir);
    let mut map = active_profile_counts()
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    *map.entry(key.clone()).or_insert(0) += 1;
    key
}

fn unmark_profile_active(dir: &Path) {
    let key = canonical_profile_key(dir);
    let mut map = active_profile_counts()
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    if let Some(count) = map.get_mut(&key) {
        if *count <= 1 {
            map.remove(&key);
        } else {
            *count -= 1;
        }
    }
}

/// Process-wide per-profile mutex serializing sidecar spawn against background cache pruning.
pub(crate) fn profile_cache_lock(cache_dir: &Path) -> Arc<Mutex<()>> {
    static MAP: OnceLock<Mutex<HashMap<PathBuf, Arc<Mutex<()>>>>> = OnceLock::new();
    let key = canonical_profile_key(cache_dir);
    let map = MAP.get_or_init(|| Mutex::new(HashMap::new()));
    let mut guard = map.lock().unwrap_or_else(|e| e.into_inner());
    Arc::clone(guard.entry(key).or_insert_with(|| Arc::new(Mutex::new(()))))
}

/// Returns `true` when this process currently owns an active sidecar or a pending
/// reaper shutdown barrier for `cache_dir`.
pub(crate) fn is_profile_active_or_stopping(cache_dir: &Path) -> bool {
    let key = canonical_profile_key(cache_dir);
    let active = active_profile_counts()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(&key)
        .copied()
        .unwrap_or(0)
        > 0;
    if active {
        return true;
    }
    pending_profile_shutdowns()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(&key)
        .is_some_and(|list| !list.is_empty())
}

struct ActiveProfileGuard(Option<PathBuf>);

impl Drop for ActiveProfileGuard {
    fn drop(&mut self) {
        if let Some(dir) = self.0.take() {
            unmark_profile_active(&dir);
        }
    }
}

pub(crate) fn wait_for_profile_shutdown(cache_dir: Option<&Path>) {
    let Some(dir) = cache_dir else {
        return;
    };
    let key = canonical_profile_key(dir);
    let sigs = {
        let map = pending_profile_shutdowns()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        map.get(&key).cloned().unwrap_or_default()
    };
    if sigs.is_empty() {
        return;
    }
    let deadline = Instant::now() + Duration::from_millis(4000);
    for sig in sigs {
        let (lock, cv) = &*sig;
        let mut done = lock.lock().unwrap_or_else(|e| e.into_inner());
        while !*done {
            let Some(rem) = deadline.checked_duration_since(Instant::now()) else {
                return;
            };
            let (guard, _) = cv
                .wait_timeout(done, rem)
                .unwrap_or_else(|e| e.into_inner());
            done = guard;
        }
    }
}

use crate::process_cleanup::{ChildExitKind, format_exit_kind};
#[cfg(unix)]
use crate::process_cleanup::{child_exit_unreaped, child_has_exited_unreaped};

pub(crate) enum SidecarRecv {
    Event(BrowserEngineEvent),
    Timeout,
    Disconnected,
}

pub(crate) struct BrowserEngineProcess {
    child: Option<Child>,
    cache_dir: Option<PathBuf>,
    stdin_tx: Option<SyncSender<Vec<u8>>>,
    writer_thread: Option<JoinHandle<()>>,
    rx: Receiver<BrowserEngineEvent>,
    reader_thread: Option<JoinHandle<()>>,
    stderr_thread: Option<JoinHandle<()>>,
    stderr_tail: Arc<Mutex<VecDeque<String>>>,
    dead: Arc<AtomicBool>,
    reaped: bool,
    last_exit: Option<ChildExitKind>,
    backend_name: String,
}

impl BrowserEngineProcess {
    pub(crate) fn spawn(
        waker: Option<WakeCallback>,
        cache_dir: Option<&Path>,
    ) -> Result<Self, String> {
        wait_for_profile_shutdown(cache_dir);
        let bin = resolve_browser_engine_bin()?;
        let mut cmd = Command::new(&bin);
        cmd.stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt as _;
            // Place the sidecar and any spawned Chromium helper processes in their own
            // process group so teardown can terminate the entire tree cleanly via killpg.
            cmd.process_group(0);
        }
        cmd.env_clear();
        for (k, v) in sanitize_child_env(&[]) {
            cmd.env(k, v);
        }
        if let Some(dir) = cache_dir {
            cmd.env("SELT_PREVIEW_CACHE_DIR", dir);
        }

        let cache_key = cache_dir.map(canonical_profile_key);
        let cache_lock = cache_key.as_deref().map(profile_cache_lock);
        let _cache_guard = cache_lock
            .as_ref()
            .map(|l| l.lock().unwrap_or_else(|e| e.into_inner()));
        let mut active_guard = ActiveProfileGuard(cache_key.as_deref().map(mark_profile_active));

        let mut child = cmd
            .spawn()
            .map_err(|e| format!("Failed to launch {}: {e}", bin.display()))?;
        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| "Missing sidecar stdin pipe".to_string())?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| "Missing sidecar stdout pipe".to_string())?;
        let stderr = child.stderr.take();

        let stderr_tail = Arc::new(Mutex::new(VecDeque::with_capacity(
            SIDECAR_STDERR_TAIL_LINES,
        )));
        let stderr_thread = stderr.and_then(|err_pipe| {
            let tail = Arc::clone(&stderr_tail);
            thread::Builder::new()
                .name("selt-browser-engine-stderr".to_string())
                .spawn(move || {
                    let reader = BufReader::new(err_pipe);
                    for line in reader.lines() {
                        let Ok(line) = line else {
                            break;
                        };
                        let trimmed = line.trim();
                        if trimmed.is_empty() {
                            continue;
                        }
                        let bounded: String = trimmed
                            .chars()
                            .take(SIDECAR_STDERR_LINE_MAX_CHARS)
                            .collect();
                        let mut buf = tail.lock().unwrap_or_else(|e| e.into_inner());
                        if buf.len() >= SIDECAR_STDERR_TAIL_LINES {
                            buf.pop_front();
                        }
                        buf.push_back(bounded);
                    }
                })
                .ok()
        });

        let dead = Arc::new(AtomicBool::new(false));
        let (stdin_tx, stdin_rx) = mpsc::sync_channel::<Vec<u8>>(SIDECAR_STDIN_QUEUE_CAP);
        let dead_writer = Arc::clone(&dead);
        let writer_thread = thread::Builder::new()
            .name("selt-browser-engine-stdin".to_string())
            .spawn(move || {
                let mut writer = BufWriter::new(stdin);
                while let Ok(payload) = stdin_rx.recv() {
                    if writer.write_all(&payload).is_err() || writer.flush().is_err() {
                        dead_writer.store(true, Ordering::Release);
                        break;
                    }
                }
            })
            .map_err(|e| format!("Failed to spawn sidecar writer thread: {e}"))?;

        let (tx, rx) = mpsc::channel();
        let dead_reader = Arc::clone(&dead);
        let reader_thread = thread::Builder::new()
            .name("selt-browser-engine-stdout".to_string())
            .spawn(move || {
                let reader = BufReader::new(stdout);
                for line in reader.lines() {
                    let Ok(line) = line else {
                        break;
                    };
                    let trimmed = line.trim();
                    if trimmed.is_empty() {
                        continue;
                    }
                    if let Ok(event) = serde_json::from_str::<BrowserEngineEvent>(trimmed) {
                        if tx.send(event).is_err() {
                            break;
                        }
                        if let Some(wake) = &waker {
                            wake();
                        }
                    }
                }
                dead_reader.store(true, Ordering::Release);
                if let Some(wake) = &waker {
                    wake();
                }
            })
            .map_err(|e| format!("Failed to spawn sidecar reader thread: {e}"))?;

        active_guard.0 = None;
        Ok(Self {
            child: Some(child),
            cache_dir: cache_key,
            stdin_tx: Some(stdin_tx),
            writer_thread: Some(writer_thread),
            rx,
            reader_thread: Some(reader_thread),
            stderr_thread,
            stderr_tail,
            dead,
            reaped: false,
            last_exit: None,
            backend_name: "local-http".to_string(),
        })
    }

    pub(crate) fn send(&mut self, cmd: &BrowserEngineCommand) -> Result<(), String> {
        if self.dead.load(Ordering::Acquire) {
            return Err("Browser engine sidecar has exited".to_string());
        }
        let Some(stdin_tx) = self.stdin_tx.as_ref() else {
            return Err("Browser engine stdin is closed".to_string());
        };
        let mut payload = serde_json::to_vec(cmd)
            .map_err(|e| format!("Failed to encode sidecar command: {e}"))?;
        payload.push(b'\n');
        match stdin_tx.try_send(payload) {
            Ok(()) => Ok(()),
            Err(TrySendError::Full(_)) => {
                Err("Browser engine command queue is full (sidecar stalled)".to_string())
            }
            Err(TrySendError::Disconnected(_)) => {
                self.dead.store(true, Ordering::Release);
                Err("Browser engine sidecar disconnected".to_string())
            }
        }
    }

    pub(crate) fn drain_events(&mut self) -> (Vec<BrowserEngineEvent>, bool) {
        let mut events = Vec::new();
        let mut disconnected = self.dead.load(Ordering::Acquire);
        loop {
            match self.rx.try_recv() {
                Ok(ev) => {
                    if let BrowserEngineEvent::Ready { backend } = &ev {
                        self.backend_name = backend.clone();
                    }
                    events.push(ev);
                }
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => {
                    self.dead.store(true, Ordering::Release);
                    disconnected = true;
                    break;
                }
            }
        }
        (events, disconnected)
    }

    pub(crate) fn recv_timeout(&mut self, timeout: Duration) -> SidecarRecv {
        match self.rx.recv_timeout(timeout) {
            Ok(ev) => {
                if let BrowserEngineEvent::Ready { backend } = &ev {
                    self.backend_name = backend.clone();
                }
                SidecarRecv::Event(ev)
            }
            Err(RecvTimeoutError::Timeout) => {
                if self.dead.load(Ordering::Acquire) {
                    SidecarRecv::Disconnected
                } else {
                    SidecarRecv::Timeout
                }
            }
            Err(RecvTimeoutError::Disconnected) => {
                self.dead.store(true, Ordering::Release);
                SidecarRecv::Disconnected
            }
        }
    }

    pub(crate) fn is_alive(&mut self) -> bool {
        if self.dead.load(Ordering::Acquire) || self.reaped {
            return false;
        }
        let Some(child) = self.child.as_mut() else {
            self.dead.store(true, Ordering::Release);
            return false;
        };
        #[cfg(unix)]
        let alive = match child_exit_unreaped(child.id()) {
            Some(kind) => {
                self.last_exit = Some(kind);
                false
            }
            None => true,
        };
        #[cfg(not(unix))]
        let alive = match child.try_wait() {
            Ok(None) => true,
            Ok(Some(status)) => {
                self.reaped = true;
                self.last_exit = status
                    .code()
                    .map(ChildExitKind::Exited)
                    .or(Some(ChildExitKind::Unknown));
                false
            }
            Err(_) => false,
        };
        if !alive {
            self.dead.store(true, Ordering::Release);
        }
        alive
    }

    pub(crate) fn backend_name(&self) -> &str {
        &self.backend_name
    }

    fn probe_exit_for_diagnostic(&mut self) -> Option<ChildExitKind> {
        let probe_once = |child: &mut Child, reaped: &mut bool| -> Option<ChildExitKind> {
            #[cfg(unix)]
            {
                let _ = reaped;
                child_exit_unreaped(child.id())
            }
            #[cfg(not(unix))]
            {
                match child.try_wait() {
                    Ok(None) => None,
                    Ok(Some(status)) => {
                        *reaped = true;
                        status
                            .code()
                            .map(ChildExitKind::Exited)
                            .or(Some(ChildExitKind::Unknown))
                    }
                    Err(_) => Some(ChildExitKind::Unknown),
                }
            }
        };
        let dead = self.dead.load(Ordering::Acquire);
        let child = self.child.as_mut()?;
        if let Some(kind) = probe_once(child, &mut self.reaped) {
            return Some(kind);
        }
        if !dead {
            return None;
        }
        // On macOS stdout EOF can arrive a few ms before the kernel transitions a
        // crashed child into zombie/corpse state; wait briefly for the exit status.
        let deadline = Instant::now() + Duration::from_millis(25);
        while Instant::now() < deadline {
            thread::sleep(Duration::from_millis(2));
            if let Some(kind) = probe_once(child, &mut self.reaped) {
                return Some(kind);
            }
        }
        None
    }

    pub(crate) fn crash_diagnostic(&mut self) -> String {
        let exit = match self.last_exit {
            Some(kind) => Some(kind),
            None => {
                let probed = self.probe_exit_for_diagnostic();
                if probed.is_some() {
                    self.last_exit = probed;
                }
                probed
            }
        };
        let lines: Vec<String> = self
            .stderr_tail
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .cloned()
            .collect();
        format_crash_diagnostic(exit, &lines)
    }
}

impl Drop for BrowserEngineProcess {
    fn drop(&mut self) {
        let _ = self.send(&BrowserEngineCommand::Shutdown);
        // Drop sender so the writer thread closes stdin after flushing Shutdown.
        self.stdin_tx.take();
        let Some(mut child) = self.child.take() else {
            if let Some(dir) = self.cache_dir.take() {
                unmark_profile_active(&dir);
            }
            return;
        };
        let writer = self.writer_thread.take();
        let reader = self.reader_thread.take();
        let stderr_reader = self.stderr_thread.take();
        let mut reaped = self.reaped;
        let child_pid = child.id();
        let already_exited = if reaped {
            true
        } else {
            #[cfg(unix)]
            {
                child_has_exited_unreaped(child_pid)
            }
            #[cfg(not(unix))]
            {
                match child.try_wait() {
                    Ok(None) => false,
                    Ok(Some(_)) => {
                        reaped = true;
                        true
                    }
                    Err(_) => true,
                }
            }
        };

        if already_exited && writer.is_none() && reader.is_none() && stderr_reader.is_none() {
            if !reaped {
                let _ = selt_shared::kill_process_group(child_pid, true);
                let _ = child.try_wait();
            }
            if let Some(dir) = self.cache_dir.take() {
                unmark_profile_active(&dir);
            }
            return;
        }

        // Hand off graceful shutdown wait, process-group kill/reap, and writer/reader
        // thread joins to a short-lived background reaper so `Drop` never blocks the
        // calling (UI) thread, while registering a profile shutdown barrier so an
        // immediate respawn or `ClearBrowserData` waits cleanly for `SingletonLock` release.
        let cache_dir = self.cache_dir.take();
        let signal = cache_dir.as_ref().map(|dir| {
            let sig = Arc::new((Mutex::new(false), Condvar::new()));
            pending_profile_shutdowns()
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .entry(dir.clone())
                .or_default()
                .push(Arc::clone(&sig));
            sig
        });
        let finish_signal = |dir: Option<PathBuf>, sig: Option<ShutdownSignal>| {
            if let Some(ref dir) = dir {
                if let Some(ref sig) = sig {
                    let mut map = pending_profile_shutdowns()
                        .lock()
                        .unwrap_or_else(|e| e.into_inner());
                    if let Some(list) = map.get_mut(dir) {
                        list.retain(|cur| !Arc::ptr_eq(cur, sig));
                        if list.is_empty() {
                            map.remove(dir);
                        }
                    }
                }
                unmark_profile_active(dir);
            }
            if let Some(sig) = sig {
                *sig.0.lock().unwrap_or_else(|e| e.into_inner()) = true;
                sig.1.notify_all();
            }
        };

        let dir_for_thread = cache_dir.clone();
        let sig_for_thread = signal.clone();
        let spawn_res = thread::Builder::new()
            .name("selt-browser-reaper".to_string())
            .spawn(move || {
                let mut exited = already_exited;
                let probe_exited = |child: &mut Child, reaped: &mut bool| -> bool {
                    if *reaped {
                        return true;
                    }
                    #[cfg(unix)]
                    {
                        let _ = child;
                        child_has_exited_unreaped(child_pid)
                    }
                    #[cfg(not(unix))]
                    {
                        match child.try_wait() {
                            Ok(None) => false,
                            Ok(Some(_)) => {
                                *reaped = true;
                                true
                            }
                            Err(_) => true,
                        }
                    }
                };
                if !exited {
                    let graceful_deadline = Instant::now() + Duration::from_millis(2500);
                    while Instant::now() < graceful_deadline {
                        if probe_exited(&mut child, &mut reaped) {
                            exited = true;
                            break;
                        }
                        thread::sleep(Duration::from_millis(20));
                    }
                }
                if !exited && !reaped {
                    let _ = selt_shared::kill_process_group(child_pid, false);
                    let term_deadline = Instant::now() + Duration::from_millis(400);
                    while Instant::now() < term_deadline {
                        if probe_exited(&mut child, &mut reaped) {
                            exited = true;
                            break;
                        }
                        thread::sleep(Duration::from_millis(20));
                    }
                }
                if !reaped {
                    // Kill any lingering Chromium helper processes in the sidecar's pgroup
                    // BEFORE reaping `child` so its PID cannot be recycled first.
                    let _ = selt_shared::kill_process_group(child_pid, true);
                    if !exited {
                        let _ = child.kill();
                    }
                    let _ = child.wait();
                }
                if let Some(h) = writer {
                    let _ = h.join();
                }
                if let Some(h) = reader {
                    let _ = h.join();
                }
                if let Some(h) = stderr_reader {
                    let _ = h.join();
                }
                finish_signal(dir_for_thread, sig_for_thread);
            });
        if spawn_res.is_err() {
            if !reaped {
                let _ = selt_shared::kill_process_group(child_pid, true);
            }
            finish_signal(cache_dir, signal);
        }
    }
}

fn browser_engine_candidate_in(dir: &std::path::Path) -> Option<PathBuf> {
    let bin_name = if cfg!(windows) {
        "selt-browser-engine.exe"
    } else {
        "selt-browser-engine"
    };

    #[cfg(target_os = "macos")]
    {
        let bundled = dir
            .join("SeltBrowserEngine.app")
            .join("Contents")
            .join("MacOS")
            .join(bin_name);
        if bundled.is_file() {
            return Some(bundled);
        }
    }

    let plain = dir.join(bin_name);
    plain.is_file().then_some(plain)
}

pub fn resolve_browser_engine_bin() -> Result<PathBuf, String> {
    if let Ok(explicit) = std::env::var("SELT_BROWSER_ENGINE_BIN") {
        let trimmed = explicit.trim();
        if !trimmed.is_empty() {
            let path = PathBuf::from(trimmed);
            if path.is_file() {
                return Ok(path);
            }
            return Err(format!(
                "SELT_BROWSER_ENGINE_BIN does not point to an executable file: {trimmed}"
            ));
        }
    }

    if let Ok(exe) = std::env::current_exe()
        && let Some(dir) = exe.parent()
    {
        if let Some(found) = browser_engine_candidate_in(dir) {
            return Ok(found);
        }
        // Unit test executables live in `target/debug/deps/`; packaged macOS
        // apps place nested helper `.app` bundles under `Contents/Frameworks/`;
        // packaged Linux tarballs bundle CEF + sidecar under `lib/selt-browser-engine/`.
        if let Some(parent) = dir.parent() {
            if let Some(found) = browser_engine_candidate_in(&parent.join("Frameworks")) {
                return Ok(found);
            }
            if let Some(found) =
                browser_engine_candidate_in(&parent.join("lib").join("selt-browser-engine"))
            {
                return Ok(found);
            }
            if let Some(found) = browser_engine_candidate_in(parent) {
                return Ok(found);
            }
        }
    }

    let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    if let Some(root) = manifest_dir.parent().and_then(|p| p.parent()) {
        for profile in ["debug", "release"] {
            if let Some(found) = browser_engine_candidate_in(&root.join("target").join(profile)) {
                return Ok(found);
            }
        }
    }

    Err("Could not locate selt-browser-engine binary (build it with `cargo build -p selt-browser-engine`)".to_string())
}

fn is_benign_chromium_stderr(line: &str) -> bool {
    line.contains("SetApplicationIsDaemon:")
        || line.contains("Failed to resolve address for stun.")
        || line.contains("Unable to derive validation category for current process")
        || line.contains("ProcessIsSignedAndFulfillsRequirement:")
}

fn format_crash_diagnostic(exit: Option<ChildExitKind>, stderr_lines: &[String]) -> String {
    let exit_str = exit
        .filter(|kind| !matches!(kind, ChildExitKind::Unknown))
        .map(format_exit_kind);
    let kept: Vec<&str> = stderr_lines
        .iter()
        .map(String::as_str)
        .filter(|line| !is_benign_chromium_stderr(line))
        .rev()
        .take(2)
        .collect();
    let stderr_str =
        (!kept.is_empty()).then(|| kept.into_iter().rev().collect::<Vec<_>>().join(" | "));
    let mut detail = match (exit_str, stderr_str) {
        (Some(e), Some(s)) => format!("{e} — {s}"),
        (Some(e), None) => e,
        (None, Some(s)) => s,
        (None, None) => return "Web Preview browser engine exited unexpectedly".to_string(),
    };
    if let Some((cut, _)) = detail
        .char_indices()
        .nth(SIDECAR_CRASH_DIAGNOSTIC_MAX_CHARS)
    {
        detail.truncate(cut);
    }
    format!("Web Preview browser engine exited unexpectedly ({detail})")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn format_crash_diagnostic_reports_signal_and_filters_benign_stderr() {
        let noisy = vec![
            "[1:2:ERROR:sandbox/mac/system_services.cc:31] SetApplicationIsDaemon: Error Domain=NSOSStatusErrorDomain Code=-50".to_string(),
            "[1:2:ERROR:services/network/p2p/socket_manager.cc:146] Failed to resolve address for stun.l.google.com., errorcode: -105".to_string(),
            "[1:2:ERROR:base/mac/process_requirement.cc:159] Unable to derive validation category for current process.".to_string(),
            "[1:2:ERROR:base/mac/process_requirement.cc:542] ProcessIsSignedAndFulfillsRequirement: -67030".to_string(),
        ];
        #[cfg(unix)]
        let expected_trap = "Web Preview browser engine exited unexpectedly (signal SIGTRAP (5))";
        #[cfg(not(unix))]
        let expected_trap = "Web Preview browser engine exited unexpectedly (signal 5)";
        assert_eq!(
            format_crash_diagnostic(Some(ChildExitKind::Signaled(5)), &noisy),
            expected_trap,
        );

        let mut fatal = noisy;
        fatal.push("FATAL:check_failed: bad callback thread".to_string());
        let msg = format_crash_diagnostic(Some(ChildExitKind::Signaled(6)), &fatal);
        assert!(msg.contains("FATAL:check_failed: bad callback thread"));
        assert!(!msg.contains("stun.l.google.com"));
        #[cfg(unix)]
        assert!(msg.contains("signal SIGABRT (6) — "));

        assert_eq!(
            format_crash_diagnostic(Some(ChildExitKind::Exited(1)), &[]),
            "Web Preview browser engine exited unexpectedly (exit code 1)",
        );
        assert_eq!(
            format_crash_diagnostic(None, &[]),
            "Web Preview browser engine exited unexpectedly",
        );
    }
}
