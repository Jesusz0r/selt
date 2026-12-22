//! Cross-platform PTY lifecycle management via `portable-pty`.
//!
//! Spawns shell/agent processes off the UI thread, strips `PI_*` environment
//! variables for host isolation, forwards output chunks through a lock-free channel,
//! and wakes the Rune UI loop without blocking.

use std::collections::{BTreeMap, HashSet};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use portable_pty::{ChildKiller, CommandBuilder, MasterPty, PtySize, native_pty_system};

pub use crate::shell_env::{interactive_shell_args, warm_login_shell_env};

const READ_CHUNK_BYTES: usize = 16 * 1024;
const OUTPUT_CHANNEL_CHUNKS: usize = 128;
const WRITER_CHANNEL_CHUNKS: usize = 256;
const MAX_PENDING_INPUT_BYTES: usize = 16 * 1024 * 1024;
const WRITE_CHUNK_BYTES: usize = 64 * 1024;
pub const MAX_TERMINAL_DIMENSION: u16 = 1024;

const AGENT_ENV_DENY_EXACT: &[&str] = &[
    "NODE_OPTIONS",
    "NODE_PATH",
    "LD_PRELOAD",
    "LD_LIBRARY_PATH",
    "SELT_CORE_RESUME",
    "SELT_CORE_READ_ONLY",
    "SELT_CORE_COMPANION",
    "SELT_PERMISSIONS_FILE",
    "SELT_INITIAL_PROMPT",
];

const AGENT_ENV_DENY_PREFIX: &[&str] = &["PI_", "SELT_CORE_SESSION_", "DYLD_", "ELECTRON_"];

pub type WakeCallback = Arc<dyn Fn() + Send + Sync>;

static BUNDLED_CLI_BIN_DIR: Mutex<Option<PathBuf>> = Mutex::new(None);

/// Registers `<data_dir>/bin` to be appended to child PTY `PATH` so `selt`
/// subcommands resolve even when Selt is launched with a minimal GUI `PATH`.
pub fn set_bundled_cli_bin_dir(dir: Option<PathBuf>) {
    if let Ok(mut guard) = BUNDLED_CLI_BIN_DIR.lock() {
        *guard = dir;
    }
}

#[derive(Debug, Clone)]
pub struct PtySpawnSpec {
    pub terminal_id: String,
    pub generation: u64,
    pub program: String,
    pub args: Vec<String>,
    pub cwd: PathBuf,
    pub cols: u16,
    pub rows: u16,
    pub events_dir: Option<PathBuf>,
    pub extra_env: Vec<(String, String)>,
    pub login_shell: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PtyEvent {
    Output(Vec<u8>),
    Exited(Option<i32>),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShellOption {
    pub name: String,
    pub path: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExternalCliOption {
    pub id: &'static str,
    pub label: &'static str,
    pub binary: &'static str,
    pub description: &'static str,
    pub resolved_path: Option<String>,
}

const KNOWN_SHELL_PATHS: &[&str] = &[
    "/bin/zsh",
    "/bin/bash",
    "/opt/homebrew/bin/fish",
    "/usr/local/bin/fish",
    "/usr/bin/fish",
    "/bin/sh",
];

const EXTERNAL_CLI_SPECS: &[(&str, &str, &str, &str)] = &[
    ("codex", "Codex", "codex", "Codex coding agent TUI"),
    ("claude", "Claude", "claude", "Claude Code TUI"),
    ("grok", "Grok", "grok", "Grok TUI"),
    ("gemini", "Gemini", "agy", "Antigravity CLI (agy)"),
    ("muse", "Muse", "muse", "Muse Code TUI"),
];

fn is_executable_file(path: &Path) -> bool {
    let Ok(meta) = std::fs::metadata(path) else {
        return false;
    };
    if !meta.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        meta.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

fn find_binary_in_dirs(binary: &str, dirs: &[PathBuf]) -> Option<PathBuf> {
    for dir in dirs {
        let candidate = dir.join(binary);
        if is_executable_file(&candidate) {
            return Some(candidate);
        }
    }
    None
}

/// Returns available shells on the system, with the user's `default_shell()` first.
pub fn available_shells() -> Vec<ShellOption> {
    let mut candidates = Vec::with_capacity(KNOWN_SHELL_PATHS.len() + 1);
    candidates.push(default_shell());
    for path in KNOWN_SHELL_PATHS {
        candidates.push((*path).to_string());
    }

    let mut seen_names = HashSet::new();
    let mut seen_paths = HashSet::new();
    let mut out = Vec::new();
    for raw in candidates {
        let p = Path::new(&raw);
        if !p.is_file() {
            continue;
        }
        let canon = std::fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf());
        let name = p
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "shell".to_string());
        if !seen_names.insert(name.to_ascii_lowercase()) || !seen_paths.insert(canon) {
            continue;
        }
        out.push(ShellOption { name, path: raw });
    }
    out
}

/// Returns the process `PATH` merged with the cached login-shell `PATH` (if already resolved).
/// Never blocks; safe to call from UI or lookup paths.
pub fn resolved_path_env() -> Option<std::ffi::OsString> {
    let host = std::env::var_os("PATH");
    let Some(login_env) = crate::shell_env::cached_login_env_nonblocking() else {
        return host;
    };
    let Some(login_path) = login_env.get("PATH").filter(|s| !s.is_empty()) else {
        return host;
    };
    let host_str = host
        .as_deref()
        .map(|s| s.to_string_lossy())
        .unwrap_or_default();
    let merged = crate::shell_env::merge_paths(login_path, &host_str);
    Some(std::ffi::OsString::from(merged))
}

fn external_cli_search_dirs() -> Vec<PathBuf> {
    let mut dirs: Vec<PathBuf> = resolved_path_env()
        .map(|val| std::env::split_paths(&val).collect())
        .unwrap_or_default();

    if let Some(home) = std::env::var_os("HOME").filter(|h| !h.is_empty()) {
        let home = PathBuf::from(home);
        for rel in [
            ".local/bin",
            ".bun/bin",
            ".cargo/bin",
            ".volta/bin",
            ".npm-global/bin",
            ".opencode/bin",
        ] {
            dirs.push(home.join(rel));
        }

        let nvm_base = home.join(".nvm").join("versions").join("node");
        if let Ok(entries) = std::fs::read_dir(nvm_base) {
            let mut versions: Vec<PathBuf> = entries
                .filter_map(|e| e.ok().map(|e| e.path().join("bin")))
                .filter(|p| p.is_dir())
                .collect();
            versions.sort();
            versions.reverse();
            dirs.extend(versions);
        }

        let fnm_base = home
            .join(".local")
            .join("share")
            .join("fnm")
            .join("node-versions");
        if let Ok(entries) = std::fs::read_dir(fnm_base) {
            let mut versions: Vec<PathBuf> = entries
                .filter_map(|e| e.ok().map(|e| e.path().join("installation").join("bin")))
                .filter(|p| p.is_dir())
                .collect();
            versions.sort();
            versions.reverse();
            dirs.extend(versions);
        }
    }

    for extra in ["/opt/homebrew/bin", "/usr/local/bin"] {
        dirs.push(PathBuf::from(extra));
    }
    dirs
}

/// Resolves an external CLI binary across `PATH` and common Node/Homebrew/user bin directories.
pub fn resolve_external_cli(binary: &str) -> Option<String> {
    find_binary_in_dirs(binary, &external_cli_search_dirs())
        .map(|p| p.to_string_lossy().into_owned())
}

/// Returns all 5 external coding agent CLIs from `v0.1.80`, with resolved paths if installed.
pub fn external_cli_options() -> Vec<ExternalCliOption> {
    let search_dirs = external_cli_search_dirs();
    EXTERNAL_CLI_SPECS
        .iter()
        .map(|&(id, label, binary, description)| ExternalCliOption {
            id,
            label,
            binary,
            description,
            resolved_path: find_binary_in_dirs(binary, &search_dirs)
                .map(|p| p.to_string_lossy().into_owned()),
        })
        .collect()
}

/// Returns the user's preferred interactive shell, falling back to `/bin/zsh` or `/bin/sh`.
pub fn default_shell() -> String {
    if let Ok(shell) = std::env::var("SHELL")
        && !shell.trim().is_empty()
        && PathBuf::from(&shell).is_file()
    {
        return shell;
    }
    if PathBuf::from("/bin/zsh").is_file() {
        return "/bin/zsh".to_string();
    }
    "/bin/sh".to_string()
}

pub(crate) fn is_denied_host_env_key(key: &str) -> bool {
    key.is_empty()
        || AGENT_ENV_DENY_EXACT.contains(&key)
        || AGENT_ENV_DENY_PREFIX
            .iter()
            .any(|prefix| key.starts_with(prefix))
}

fn finalize_sanitized_env(
    mut env: BTreeMap<String, String>,
    extra: &[(&str, &str)],
) -> Vec<(String, String)> {
    for (k, v) in extra {
        if !k.starts_with("PI_") {
            env.insert((*k).to_string(), (*v).to_string());
        }
    }
    if let Some(dir_str) = BUNDLED_CLI_BIN_DIR
        .lock()
        .ok()
        .and_then(|g| g.as_ref().and_then(|p| p.to_str().map(ToString::to_string)))
        .filter(|s| !s.is_empty())
    {
        let existing = env.get("PATH").map(String::as_str).unwrap_or("");
        let merged = crate::shell_env::merge_paths(existing, &dir_str);
        env.insert("PATH".to_string(), merged);
    }
    if env
        .get("TERM")
        .is_none_or(|v| v.trim().is_empty() || v == "dumb")
    {
        env.insert("TERM".to_string(), "xterm-256color".to_string());
    }
    if env.get("COLORTERM").is_none_or(|v| v.trim().is_empty()) {
        env.insert("COLORTERM".to_string(), "truecolor".to_string());
    }
    let has_utf8_locale = ["LC_ALL", "LC_CTYPE", "LANG"].iter().any(|k| {
        env.get(*k).is_some_and(|v| {
            let lower = v.to_ascii_lowercase();
            lower.contains("utf-8") || lower.contains("utf8")
        })
    });
    if !has_utf8_locale {
        env.insert("LANG".to_string(), "en_US.UTF-8".to_string());
    }
    env.into_iter().collect()
}

fn filtered_host_env() -> BTreeMap<String, String> {
    std::env::vars()
        .filter(|(k, _)| !is_denied_host_env_key(k))
        .collect()
}

/// Sanitizes the raw host environment without overlaying the cached login-shell environment.
/// Used for PTYs started as login shells so macOS `path_helper` does not demote Homebrew/user paths.
fn sanitize_host_env(extra: &[(&str, &str)]) -> Vec<(String, String)> {
    finalize_sanitized_env(filtered_host_env(), extra)
}

/// Builds a sanitized child environment: preserves host env while stripping loader-injection,
/// Electron pins, `PI_*`, and stale `SELT_CORE_*` session bindings (`v0.1.80:agent-env.ts`),
/// overlays the captured login-shell environment (when Selt was launched from a GUI),
/// ensures `TERM`/`COLORTERM`/UTF-8 locale, and applies caller overrides.
pub fn sanitize_child_env(extra: &[(&str, &str)]) -> Vec<(String, String)> {
    let mut env = filtered_host_env();
    if let Some(login_env) = crate::shell_env::resolved_login_env() {
        for (k, v) in login_env.iter() {
            if is_denied_host_env_key(k) {
                continue;
            }
            if k == "PATH" {
                let host_path = env.get("PATH").map(String::as_str).unwrap_or("");
                let merged = crate::shell_env::merge_paths(v, host_path);
                env.insert(k.clone(), merged);
            } else {
                env.insert(k.clone(), v.clone());
            }
        }
    }
    finalize_sanitized_env(env, extra)
}

pub struct PtySession {
    master: Option<Box<dyn MasterPty + Send>>,
    writer_tx: Option<mpsc::SyncSender<Vec<u8>>>,
    pending_input_bytes: Arc<AtomicUsize>,
    killer: Option<Box<dyn ChildKiller + Send + Sync>>,
    pid: Option<u32>,
    rx: mpsc::Receiver<PtyEvent>,
    pending_event: Option<PtyEvent>,
    exited: Arc<AtomicBool>,
    reader_thread: Option<JoinHandle<()>>,
}

impl PtySession {
    pub fn spawn(spec: PtySpawnSpec, waker: Option<WakeCallback>) -> Result<Self, String> {
        let cols = spec.cols.clamp(2, MAX_TERMINAL_DIMENSION);
        let rows = spec.rows.clamp(1, MAX_TERMINAL_DIMENSION);
        let pty_system = native_pty_system();
        let pair = pty_system
            .openpty(PtySize {
                rows,
                cols,
                pixel_width: 0,
                pixel_height: 0,
            })
            .map_err(|e| format!("openpty failed: {e}"))?;

        let mut cmd = CommandBuilder::new(&spec.program);
        for arg in &spec.args {
            cmd.arg(arg);
        }
        if spec.cwd.is_dir() {
            cmd.cwd(&spec.cwd);
        }
        cmd.env_clear();

        let mut extra_pairs: Vec<(&str, &str)> = Vec::with_capacity(spec.extra_env.len() + 7);
        extra_pairs.push(("TERM", "xterm-256color"));
        extra_pairs.push(("COLORTERM", "truecolor"));
        extra_pairs.push(("SELT_TERMINAL_ID", &spec.terminal_id));
        let gen_str = spec.generation.to_string();
        extra_pairs.push(("SELT_GENERATION", &gen_str));
        extra_pairs.push(("SELT_TERMINAL_GENERATION", &gen_str));
        let host_pid_str = std::process::id().to_string();
        extra_pairs.push(("SELT_HOST_PID", &host_pid_str));
        let events_dir_str = spec
            .events_dir
            .as_ref()
            .map(|p| p.to_string_lossy().to_string());
        if let Some(dir) = events_dir_str.as_deref() {
            extra_pairs.push(("SELT_EVENTS_DIR", dir));
        }
        for (k, v) in &spec.extra_env {
            extra_pairs.push((k.as_str(), v.as_str()));
        }
        let child_env = if spec.login_shell {
            sanitize_host_env(&extra_pairs)
        } else {
            sanitize_child_env(&extra_pairs)
        };
        for (k, v) in child_env {
            cmd.env(k, v);
        }

        let mut child = pair
            .slave
            .spawn_command(cmd)
            .map_err(|e| format!("spawn PTY command `{}` failed: {e}", spec.program))?;
        let pid = child.process_id();
        drop(pair.slave);

        let killer = child.clone_killer();
        let mut reader = pair
            .master
            .try_clone_reader()
            .map_err(|e| format!("clone PTY reader failed: {e}"))?;
        let mut writer = pair
            .master
            .take_writer()
            .map_err(|e| format!("take PTY writer failed: {e}"))?;

        let (writer_tx, writer_rx) = mpsc::sync_channel::<Vec<u8>>(WRITER_CHANNEL_CHUNKS);
        let pending_input_bytes = Arc::new(AtomicUsize::new(0));
        let pending_writer = Arc::clone(&pending_input_bytes);
        thread::Builder::new()
            .name(format!("selt-pty-write-{}", spec.terminal_id))
            .spawn(move || {
                while let Ok(chunk) = writer_rx.recv() {
                    pending_writer.fetch_sub(chunk.len(), Ordering::AcqRel);
                    let mut offset = 0usize;
                    let mut failed = false;
                    while offset < chunk.len() {
                        let end = (offset + WRITE_CHUNK_BYTES).min(chunk.len());
                        if writer.write_all(&chunk[offset..end]).is_err() {
                            failed = true;
                            break;
                        }
                        offset = end;
                    }
                    if failed || writer.flush().is_err() {
                        break;
                    }
                }
            })
            .map_err(|e| format!("spawn PTY writer thread failed: {e}"))?;

        let (tx, rx) = mpsc::sync_channel(OUTPUT_CHANNEL_CHUNKS);
        let exited = Arc::new(AtomicBool::new(false));
        let exited_flag = Arc::clone(&exited);

        let reader_thread = thread::Builder::new()
            .name(format!("selt-pty-read-{}", spec.terminal_id))
            .spawn(move || {
                let mut buf = [0u8; READ_CHUNK_BYTES];
                loop {
                    match reader.read(&mut buf) {
                        Ok(0) => break,
                        Ok(n) => {
                            if tx.send(PtyEvent::Output(buf[..n].to_vec())).is_err() {
                                break;
                            }
                            if let Some(wake) = &waker {
                                wake();
                            }
                        }
                        Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
                        Err(_) => break,
                    }
                }
                let exit_code = child
                    .wait()
                    .ok()
                    .map(|status| i32::try_from(status.exit_code()).unwrap_or(1));
                exited_flag.store(true, Ordering::Release);
                let _ = tx.send(PtyEvent::Exited(exit_code));
                if let Some(wake) = &waker {
                    wake();
                }
            })
            .map_err(|e| format!("spawn PTY reader thread failed: {e}"))?;

        Ok(Self {
            master: Some(pair.master),
            writer_tx: Some(writer_tx),
            pending_input_bytes,
            killer: Some(killer),
            pid,
            rx,
            pending_event: None,
            exited,
            reader_thread: Some(reader_thread),
        })
    }

    pub fn write_bytes(&mut self, bytes: &[u8]) -> io::Result<()> {
        if bytes.is_empty() {
            return Ok(());
        }
        let Some(tx) = self.writer_tx.as_ref() else {
            return Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "PTY writer closed",
            ));
        };
        let len = bytes.len();
        let current = self.pending_input_bytes.load(Ordering::Acquire);
        if current.saturating_add(len) > MAX_PENDING_INPUT_BYTES {
            return Err(io::Error::new(
                io::ErrorKind::WouldBlock,
                "PTY input queue full",
            ));
        }
        self.pending_input_bytes.fetch_add(len, Ordering::AcqRel);
        match tx.try_send(bytes.to_vec()) {
            Ok(()) => Ok(()),
            Err(mpsc::TrySendError::Full(_)) => {
                self.pending_input_bytes.fetch_sub(len, Ordering::AcqRel);
                Err(io::Error::new(
                    io::ErrorKind::WouldBlock,
                    "PTY input channel full",
                ))
            }
            Err(mpsc::TrySendError::Disconnected(_)) => {
                self.pending_input_bytes.fetch_sub(len, Ordering::AcqRel);
                Err(io::Error::new(
                    io::ErrorKind::BrokenPipe,
                    "PTY writer disconnected",
                ))
            }
        }
    }

    pub fn send_interrupt(&mut self) -> io::Result<()> {
        self.write_bytes(&[0x03])
    }

    pub fn resize(&mut self, cols: u16, rows: u16) -> Result<(), String> {
        let Some(master) = self.master.as_ref() else {
            return Err("PTY already closed".to_string());
        };
        master
            .resize(PtySize {
                rows: rows.clamp(1, MAX_TERMINAL_DIMENSION),
                cols: cols.clamp(2, MAX_TERMINAL_DIMENSION),
                pixel_width: 0,
                pixel_height: 0,
            })
            .map_err(|e| format!("resize PTY failed: {e}"))
    }

    /// Drains up to `max_bytes` / `max_chunks` of buffered PTY events and returns
    /// whether more events remain queued (`v0.1.80:pty-egress.ts`).
    pub fn drain_events_bounded(
        &mut self,
        max_bytes: usize,
        max_chunks: usize,
    ) -> (Vec<PtyEvent>, bool) {
        let mut out = Vec::new();
        let mut bytes = 0usize;
        let mut chunks = 0usize;
        loop {
            let ev = if let Some(ev) = self.pending_event.take() {
                ev
            } else {
                match self.rx.try_recv() {
                    Ok(ev) => ev,
                    Err(_) => return (out, false),
                }
            };
            if let PtyEvent::Output(ref data) = ev {
                if !out.is_empty() && (bytes + data.len() > max_bytes || chunks >= max_chunks) {
                    self.pending_event = Some(ev);
                    return (out, true);
                }
                bytes += data.len();
                chunks += 1;
            }
            out.push(ev);
            if bytes >= max_bytes || chunks >= max_chunks {
                if self.pending_event.is_none() {
                    self.pending_event = self.rx.try_recv().ok();
                }
                return (out, self.pending_event.is_some());
            }
        }
    }

    pub fn drain_events(&mut self) -> Vec<PtyEvent> {
        self.drain_events_bounded(usize::MAX, usize::MAX).0
    }

    pub fn is_alive(&self) -> bool {
        !self.exited.load(Ordering::Acquire)
    }

    pub fn kill(&mut self) {
        self.writer_tx.take();
        if !self.exited.load(Ordering::Acquire) {
            if let Some(pid) = self.pid {
                let _ = selt_shared::kill_process_group(pid, false);
            }
            if let Some(killer) = self.killer.as_mut() {
                let _ = killer.kill();
            }
        }
    }
}

impl Drop for PtySession {
    fn drop(&mut self) {
        self.kill();
        let master = self.master.take();
        let killer = self.killer.take();
        let reader_thread = self.reader_thread.take();
        let exited = Arc::clone(&self.exited);
        let pid = self.pid;
        let _ = thread::Builder::new()
            .name("selt-pty-reap".to_string())
            .spawn(move || {
                drop(master);
                let deadline = Instant::now() + Duration::from_millis(150);
                while !exited.load(Ordering::Acquire) && Instant::now() < deadline {
                    thread::sleep(Duration::from_millis(10));
                }
                if !exited.load(Ordering::Acquire) {
                    if let Some(pid) = pid {
                        let _ = selt_shared::kill_process_group(pid, true);
                    }
                    if let Some(mut killer) = killer {
                        let _ = killer.kill();
                    }
                }
                if let Some(handle) = reader_thread {
                    let _ = handle.join();
                }
            });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    #[test]
    fn sanitize_child_env_strips_pi_vars_and_sets_term_defaults() {
        let cleaned = sanitize_child_env(&[
            ("PI_SESSION_ID", "should-be-stripped"),
            ("PI_OTHER", "nope"),
            ("TERM", "dumb"),
            ("SELT_TERMINAL_ID", "term-1"),
        ]);
        assert!(!cleaned.iter().any(|(k, _)| k.starts_with("PI_")));
        assert!(
            cleaned
                .iter()
                .any(|(k, v)| k == "SELT_TERMINAL_ID" && v == "term-1")
        );
        assert!(
            cleaned
                .iter()
                .any(|(k, v)| k == "TERM" && v == "xterm-256color")
        );
        assert!(cleaned.iter().any(|(k, _)| k == "COLORTERM"));
        assert!(cleaned.iter().any(|(k, _)| k == "LANG"));
    }

    #[test]
    fn pty_session_spawns_command_reads_output_resizes_and_exits() {
        let spec = PtySpawnSpec {
            terminal_id: "term-test".to_string(),
            generation: 1,
            program: "/bin/sh".to_string(),
            args: vec![
                "-c".to_string(),
                "printf 'hello-selt-pty\\n'; exit 0".to_string(),
            ],
            cwd: std::env::temp_dir(),
            cols: 80,
            rows: 24,
            events_dir: None,
            extra_env: Vec::new(),
            login_shell: false,
        };

        let mut session = PtySession::spawn(spec, None).expect("spawn PTY");
        session.resize(100, 30).expect("resize PTY");

        let deadline = Instant::now() + Duration::from_secs(3);
        let mut output = String::new();
        let mut exited = None;
        while Instant::now() < deadline && exited.is_none() {
            for ev in session.drain_events() {
                match ev {
                    PtyEvent::Output(bytes) => output.push_str(&String::from_utf8_lossy(&bytes)),
                    PtyEvent::Exited(code) => exited = Some(code),
                }
            }
            if exited.is_none() {
                thread::sleep(Duration::from_millis(15));
            }
        }

        assert!(
            output.contains("hello-selt-pty"),
            "expected PTY output to contain marker, got: {output:?}"
        );
        assert_eq!(exited, Some(Some(0)));
        assert!(!session.is_alive());
    }

    #[test]
    fn find_binary_in_dirs_resolves_executable_and_available_shells_deduplicates() {
        let dir = std::env::temp_dir().join(format!(
            "selt-cli-lookup-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        let dir_nonexec = dir.join("nonexec");
        let dir_exec = dir.join("exec");
        std::fs::create_dir_all(&dir_nonexec).expect("create nonexec dir");
        std::fs::create_dir_all(&dir_exec).expect("create exec dir");
        let nonexec_bin = dir_nonexec.join("custom-cli");
        let exec_bin = dir_exec.join("custom-cli");
        std::fs::write(&nonexec_bin, "#!/bin/sh\n").expect("write nonexec bin");
        std::fs::write(&exec_bin, "#!/bin/sh\n").expect("write exec bin");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::set_permissions(&nonexec_bin, std::fs::Permissions::from_mode(0o644))
                .expect("chmod 644");
            std::fs::set_permissions(&exec_bin, std::fs::Permissions::from_mode(0o755))
                .expect("chmod 755");
            assert_eq!(
                find_binary_in_dirs("custom-cli", std::slice::from_ref(&dir_nonexec)),
                None
            );
        }

        assert_eq!(
            find_binary_in_dirs(
                "custom-cli",
                &[PathBuf::from("/nonexistent"), dir_nonexec, dir_exec.clone()]
            ),
            Some(exec_bin)
        );
        assert_eq!(
            find_binary_in_dirs("missing-cli", std::slice::from_ref(&dir_exec)),
            None
        );
        let _ = std::fs::remove_dir_all(&dir);

        let shells = available_shells();
        assert!(!shells.is_empty(), "expected at least one shell");
        let mut names = HashSet::new();
        for sh in &shells {
            assert!(!sh.name.is_empty());
            assert!(!sh.path.is_empty());
            assert!(
                names.insert(sh.name.to_ascii_lowercase()),
                "duplicate shell name: {}",
                sh.name
            );
        }

        let clis = external_cli_options();
        let ids: Vec<&str> = clis.iter().map(|c| c.id).collect();
        assert_eq!(ids, vec!["codex", "claude", "grok", "gemini", "muse"]);
    }

    #[test]
    fn sanitize_child_env_denylist_blocks_loader_and_session_pins_while_allowing_fresh_extra() {
        for key in [
            "NODE_OPTIONS",
            "NODE_PATH",
            "LD_PRELOAD",
            "LD_LIBRARY_PATH",
            "DYLD_INSERT_LIBRARIES",
            "ELECTRON_RUN_AS_NODE",
            "SELT_CORE_SESSION_ID",
            "SELT_CORE_RESUME",
            "SELT_CORE_READ_ONLY",
            "SELT_CORE_COMPANION",
            "SELT_PERMISSIONS_FILE",
            "PI_SESSION_ID",
        ] {
            assert!(is_denied_host_env_key(key), "expected {key} denied");
        }
        let cleaned = sanitize_child_env(&[("SELT_CORE_SESSION_ID", "fresh-session-1")]);
        assert!(
            cleaned
                .iter()
                .any(|(k, v)| k == "SELT_CORE_SESSION_ID" && v == "fresh-session-1")
        );
    }

    #[test]
    fn pty_session_drop_does_not_block_on_holding_grandchild() {
        let spec = PtySpawnSpec {
            terminal_id: "term-drop-test".to_string(),
            generation: 1,
            program: "/bin/sh".to_string(),
            args: vec!["-c".to_string(), "sleep 30 & wait".to_string()],
            cwd: std::env::temp_dir(),
            cols: 80,
            rows: 24,
            events_dir: None,
            extra_env: Vec::new(),
            login_shell: false,
        };
        let session = PtySession::spawn(spec, None).expect("spawn holding PTY");
        thread::sleep(Duration::from_millis(40));
        let start = Instant::now();
        drop(session);
        let elapsed = start.elapsed();
        assert!(
            elapsed < Duration::from_millis(200),
            "PtySession::drop took {elapsed:?}, expected non-blocking < 200ms"
        );
    }
}
