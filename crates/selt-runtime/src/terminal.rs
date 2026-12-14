//! Cross-platform PTY lifecycle management via `portable-pty`.
//!
//! Spawns shell/agent processes off the UI thread, strips `PI_*` environment
//! variables for host isolation, forwards output chunks through a lock-free channel,
//! and wakes the Rune UI loop without blocking.

use std::collections::{BTreeMap, HashSet};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, mpsc};
use std::thread::{self, JoinHandle};

use portable_pty::{ChildKiller, CommandBuilder, MasterPty, PtySize, native_pty_system};

const READ_CHUNK_BYTES: usize = 8192;

pub type WakeCallback = Arc<dyn Fn() + Send + Sync>;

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

fn find_binary_in_dirs(binary: &str, dirs: &[PathBuf]) -> Option<PathBuf> {
    for dir in dirs {
        let candidate = dir.join(binary);
        if candidate.is_file() {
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

fn external_cli_search_dirs() -> Vec<PathBuf> {
    let mut dirs: Vec<PathBuf> = std::env::var_os("PATH")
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

/// Builds a sanitized child environment: preserves host env while stripping `PI_*`
/// (including `PI_SESSION_*`), ensures `TERM`/`COLORTERM`/UTF-8 locale, and applies overrides.
pub fn sanitize_child_env(extra: &[(&str, &str)]) -> Vec<(String, String)> {
    let mut env: BTreeMap<String, String> = std::env::vars()
        .filter(|(k, _)| !k.starts_with("PI_"))
        .collect();
    for (k, v) in extra {
        if !k.starts_with("PI_") {
            env.insert((*k).to_string(), (*v).to_string());
        }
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

pub struct PtySession {
    master: Box<dyn MasterPty + Send>,
    writer: Option<Box<dyn Write + Send>>,
    killer: Box<dyn ChildKiller + Send + Sync>,
    rx: mpsc::Receiver<PtyEvent>,
    exited: Arc<AtomicBool>,
    reader_thread: Option<JoinHandle<()>>,
}

impl PtySession {
    pub fn spawn(spec: PtySpawnSpec, waker: Option<WakeCallback>) -> Result<Self, String> {
        let cols = spec.cols.max(2);
        let rows = spec.rows.max(1);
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

        let mut extra_pairs: Vec<(&str, &str)> = Vec::with_capacity(spec.extra_env.len() + 5);
        extra_pairs.push(("TERM", "xterm-256color"));
        extra_pairs.push(("COLORTERM", "truecolor"));
        extra_pairs.push(("SELT_TERMINAL_ID", &spec.terminal_id));
        let gen_str = spec.generation.to_string();
        extra_pairs.push(("SELT_GENERATION", &gen_str));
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
        for (k, v) in sanitize_child_env(&extra_pairs) {
            cmd.env(k, v);
        }

        let mut child = pair
            .slave
            .spawn_command(cmd)
            .map_err(|e| format!("spawn PTY command `{}` failed: {e}", spec.program))?;
        drop(pair.slave);

        let killer = child.clone_killer();
        let mut reader = pair
            .master
            .try_clone_reader()
            .map_err(|e| format!("clone PTY reader failed: {e}"))?;
        let writer = pair
            .master
            .take_writer()
            .map_err(|e| format!("take PTY writer failed: {e}"))?;

        let (tx, rx) = mpsc::channel();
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
            master: pair.master,
            writer: Some(writer),
            killer,
            rx,
            exited,
            reader_thread: Some(reader_thread),
        })
    }

    pub fn write_bytes(&mut self, bytes: &[u8]) -> io::Result<()> {
        let Some(writer) = self.writer.as_mut() else {
            return Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "PTY writer closed",
            ));
        };
        writer.write_all(bytes)?;
        writer.flush()
    }

    pub fn send_interrupt(&mut self) -> io::Result<()> {
        self.write_bytes(&[0x03])
    }

    pub fn resize(&mut self, cols: u16, rows: u16) -> Result<(), String> {
        self.master
            .resize(PtySize {
                rows: rows.max(1),
                cols: cols.max(2),
                pixel_width: 0,
                pixel_height: 0,
            })
            .map_err(|e| format!("resize PTY failed: {e}"))
    }

    pub fn drain_events(&mut self) -> Vec<PtyEvent> {
        let mut out = Vec::new();
        while let Ok(ev) = self.rx.try_recv() {
            out.push(ev);
        }
        out
    }

    pub fn is_alive(&self) -> bool {
        !self.exited.load(Ordering::Acquire)
    }

    pub fn kill(&mut self) {
        self.writer.take();
        if !self.exited.load(Ordering::Acquire) {
            let _ = self.killer.kill();
        }
    }
}

impl Drop for PtySession {
    fn drop(&mut self) {
        self.kill();
        if let Some(handle) = self.reader_thread.take() {
            let _ = handle.join();
        }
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
        std::fs::create_dir_all(&dir).expect("create temp dir");
        let fake_bin = dir.join("custom-cli");
        std::fs::write(&fake_bin, "#!/bin/sh\n").expect("write fake bin");

        assert_eq!(
            find_binary_in_dirs("custom-cli", &[PathBuf::from("/nonexistent"), dir.clone()]),
            Some(fake_bin)
        );
        assert_eq!(
            find_binary_in_dirs("missing-cli", std::slice::from_ref(&dir)),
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
}
