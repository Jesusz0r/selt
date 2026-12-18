//! Lazy out-of-process `selt-browser-engine` process wrapper with clean teardown.

use std::collections::HashMap;
use std::io::{BufRead, BufReader, BufWriter, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, SyncSender, TryRecvError, TrySendError};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use selt_shared::web_preview::{BrowserEngineCommand, BrowserEngineEvent};

use crate::terminal::{WakeCallback, sanitize_child_env};

const SIDECAR_STDIN_QUEUE_CAP: usize = 256;

type ShutdownSignal = Arc<(Mutex<bool>, Condvar)>;

fn pending_profile_shutdowns() -> &'static Mutex<HashMap<PathBuf, ShutdownSignal>> {
    static MAP: OnceLock<Mutex<HashMap<PathBuf, ShutdownSignal>>> = OnceLock::new();
    MAP.get_or_init(|| Mutex::new(HashMap::new()))
}

fn active_profile_counts() -> &'static Mutex<HashMap<PathBuf, usize>> {
    static MAP: OnceLock<Mutex<HashMap<PathBuf, usize>>> = OnceLock::new();
    MAP.get_or_init(|| Mutex::new(HashMap::new()))
}

fn mark_profile_active(dir: &Path) {
    if let Ok(mut map) = active_profile_counts().lock() {
        *map.entry(dir.to_path_buf()).or_insert(0) += 1;
    }
}

fn unmark_profile_active(dir: &Path) {
    if let Ok(mut map) = active_profile_counts().lock()
        && let Some(count) = map.get_mut(dir)
    {
        if *count <= 1 {
            map.remove(dir);
        } else {
            *count -= 1;
        }
    }
}

/// Process-wide per-profile mutex serializing sidecar spawn against background cache pruning.
pub(crate) fn profile_cache_lock(cache_dir: &Path) -> Arc<Mutex<()>> {
    static MAP: OnceLock<Mutex<HashMap<PathBuf, Arc<Mutex<()>>>>> = OnceLock::new();
    let map = MAP.get_or_init(|| Mutex::new(HashMap::new()));
    let mut guard = map.lock().unwrap_or_else(|e| e.into_inner());
    Arc::clone(
        guard
            .entry(cache_dir.to_path_buf())
            .or_insert_with(|| Arc::new(Mutex::new(()))),
    )
}

/// Returns `true` when this process currently owns an active sidecar or a pending
/// reaper shutdown barrier for `cache_dir`.
pub(crate) fn is_profile_active_or_stopping(cache_dir: &Path) -> bool {
    let active = active_profile_counts()
        .lock()
        .is_ok_and(|m| m.get(cache_dir).copied().unwrap_or(0) > 0);
    if active {
        return true;
    }
    pending_profile_shutdowns()
        .lock()
        .is_ok_and(|m| m.contains_key(cache_dir))
}

struct ActiveProfileGuard(Option<PathBuf>);

impl Drop for ActiveProfileGuard {
    fn drop(&mut self) {
        if let Some(dir) = self.0.take() {
            unmark_profile_active(&dir);
        }
    }
}

fn wait_for_profile_shutdown(cache_dir: Option<&Path>) {
    let Some(dir) = cache_dir else {
        return;
    };
    let sig = {
        let Ok(map) = pending_profile_shutdowns().lock() else {
            return;
        };
        map.get(dir).cloned()
    };
    if let Some(sig) = sig {
        let (lock, cv) = &*sig;
        if let Ok(mut done) = lock.lock() {
            let deadline = Instant::now() + Duration::from_millis(2000);
            while !*done {
                let Some(rem) = deadline.checked_duration_since(Instant::now()) else {
                    break;
                };
                match cv.wait_timeout(done, rem) {
                    Ok((g, _)) => done = g,
                    Err(_) => break,
                }
            }
        }
    }
}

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
    dead: Arc<AtomicBool>,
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
            .stderr(Stdio::inherit());
        cmd.env_clear();
        for (k, v) in sanitize_child_env(&[]) {
            cmd.env(k, v);
        }
        if let Some(dir) = cache_dir {
            cmd.env("SELT_PREVIEW_CACHE_DIR", dir);
        }

        let cache_lock = cache_dir.map(profile_cache_lock);
        let _cache_guard = cache_lock.as_ref().and_then(|l| l.lock().ok());
        let mut active_guard = ActiveProfileGuard(cache_dir.map(|dir| {
            mark_profile_active(dir);
            dir.to_path_buf()
        }));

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
            cache_dir: cache_dir.map(Path::to_path_buf),
            stdin_tx: Some(stdin_tx),
            writer_thread: Some(writer_thread),
            rx,
            reader_thread: Some(reader_thread),
            dead,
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
        if self.dead.load(Ordering::Acquire) {
            return false;
        }
        let alive = self
            .child
            .as_mut()
            .is_some_and(|c| matches!(c.try_wait(), Ok(None)));
        if !alive {
            self.dead.store(true, Ordering::Release);
        }
        alive
    }

    pub(crate) fn backend_name(&self) -> &str {
        &self.backend_name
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

        // Fast path: if already exited, reap immediately with zero sleep.
        if matches!(child.try_wait(), Ok(Some(_)) | Err(_)) {
            if let Some(h) = writer {
                let _ = h.join();
            }
            if let Some(h) = reader {
                let _ = h.join();
            }
            if let Some(dir) = self.cache_dir.take() {
                unmark_profile_active(&dir);
            }
            return;
        }

        // Hand off graceful shutdown wait + kill/reap to a short-lived background reaper
        // so `Drop` never blocks the UI thread for up to 1.5s, while registering a profile
        // shutdown barrier so an immediate respawn on the same CEF cache dir waits cleanly
        // for `SingletonLock` release.
        let cache_dir = self.cache_dir.take();
        let signal = cache_dir.as_ref().map(|dir| {
            let sig = Arc::new((Mutex::new(false), Condvar::new()));
            if let Ok(mut map) = pending_profile_shutdowns().lock() {
                map.insert(dir.clone(), Arc::clone(&sig));
            }
            sig
        });
        let finish_signal = |dir: Option<PathBuf>, sig: Option<ShutdownSignal>| {
            if let Some(sig) = sig {
                if let Ok(mut done) = sig.0.lock() {
                    *done = true;
                }
                sig.1.notify_all();
                if let Some(ref dir) = dir
                    && let Ok(mut map) = pending_profile_shutdowns().lock()
                    && map.get(dir).is_some_and(|cur| Arc::ptr_eq(cur, &sig))
                {
                    map.remove(dir);
                }
            }
            if let Some(ref dir) = dir {
                unmark_profile_active(dir);
            }
        };

        let child_pid = child.id();
        let dir_for_thread = cache_dir.clone();
        let sig_for_thread = signal.clone();
        let spawn_res = thread::Builder::new()
            .name("selt-browser-reaper".to_string())
            .spawn(move || {
                let deadline = Instant::now() + Duration::from_millis(1500);
                while Instant::now() < deadline {
                    if matches!(child.try_wait(), Ok(Some(_)) | Err(_)) {
                        if let Some(h) = writer {
                            let _ = h.join();
                        }
                        if let Some(h) = reader {
                            let _ = h.join();
                        }
                        finish_signal(dir_for_thread, sig_for_thread);
                        return;
                    }
                    thread::sleep(Duration::from_millis(20));
                }
                let _ = child.kill();
                let _ = child.wait();
                if let Some(h) = writer {
                    let _ = h.join();
                }
                if let Some(h) = reader {
                    let _ = h.join();
                }
                finish_signal(dir_for_thread, sig_for_thread);
            });
        if spawn_res.is_err() {
            #[cfg(unix)]
            if let Ok(pid) = libc::pid_t::try_from(child_pid)
                && pid > 0
            {
                // SAFETY: `child_pid` is the live sidecar PID spawned by this process.
                unsafe {
                    libc::kill(pid, libc::SIGKILL);
                }
            }
            #[cfg(not(unix))]
            let _ = child_pid;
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
