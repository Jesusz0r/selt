//! Interactive login-shell arguments and GUI-launched login-shell environment capture.
//!
//! When Selt is launched as a desktop GUI app (e.g. macOS `.app` from Dock/Spotlight/Finder),
//! `launchd` provides a minimal `PATH` without Homebrew, Docker, or user toolchains.
//!
//! This module solves both halves of the problem canonically:
//! 1. Interactive shells on macOS are started with `-l` so `/etc/zprofile` and `~/.zprofile`
//!    run normally (matching Terminal.app / iTerm2 / Ghostty).
//! 2. Non-shell child processes (LSP servers, `gh`, Verify, external CLIs, etc.) inherit a
//!    one-time background-captured login-shell environment overlaid onto the sanitized host env.
//!
//! PTYs launched with `login_shell: true` intentionally skip overlaying the captured env so
//! macOS `/usr/libexec/path_helper` inside `/etc/zprofile` does not demote Homebrew/user paths
//! below `/usr/bin`.

use std::collections::{BTreeMap, HashSet};
#[cfg(any(unix, test))]
use std::path::Path;
use std::sync::Arc;
#[cfg(all(unix, not(test)))]
use std::sync::{Condvar, Mutex, OnceLock};
#[cfg(unix)]
use std::time::Duration;

#[cfg(unix)]
use std::io::Read as _;
#[cfg(unix)]
use std::process::{Command, Stdio};
#[cfg(unix)]
use std::time::Instant;

const PROBE_START_MARKER: &[u8] = b"__SELT_LOGIN_ENV_START__";
const PROBE_END_MARKER: &[u8] = b"__SELT_LOGIN_ENV_END__";
const PROBE_CMD: &str =
    "printf '__SELT_LOGIN_ENV_START__'; command env -0; printf '__SELT_LOGIN_ENV_END__'";
#[cfg(unix)]
const PROBE_MAX_BYTES: u64 = 256 * 1024;
#[cfg(all(unix, not(test)))]
const PROBE_TIMEOUT: Duration = Duration::from_secs(3);
#[cfg(unix)]
const PROBE_POLL_INTERVAL: Duration = Duration::from_millis(20);
#[cfg(unix)]
const PROBE_KILL_GRACE: Duration = Duration::from_millis(100);

const MINIMAL_SYSTEM_PATHS: &[&str] = &["/usr/bin", "/bin", "/usr/sbin", "/sbin"];

const VOLATILE_PROBE_KEYS: &[&str] = &[
    "PWD",
    "OLDPWD",
    "SHLVL",
    "_",
    "PS1",
    "PS2",
    "PS3",
    "PS4",
    "PROMPT",
    "RPROMPT",
    "ZSH_EVAL_CONTEXT",
    "HISTFILE",
    "HISTSIZE",
    "SAVEHIST",
    "TERM_SESSION_ID",
];

#[cfg(all(unix, not(test)))]
type LoginEnvMap = Arc<BTreeMap<String, String>>;

#[cfg(all(unix, not(test)))]
struct LoginEnvCache {
    state: Mutex<Option<Option<LoginEnvMap>>>,
    ready: Condvar,
}

#[cfg(all(unix, not(test)))]
impl LoginEnvCache {
    fn new() -> Self {
        Self {
            state: Mutex::new(None),
            ready: Condvar::new(),
        }
    }

    fn set(&self, value: Option<LoginEnvMap>) {
        if let Ok(mut guard) = self.state.lock() {
            *guard = Some(value);
            self.ready.notify_all();
        }
    }

    fn get_nonblocking(&self) -> Option<LoginEnvMap> {
        let guard = self.state.lock().ok()?;
        guard.as_ref().and_then(|inner| inner.clone())
    }

    fn wait(&self) -> Option<LoginEnvMap> {
        let mut guard = self.state.lock().ok()?;
        while guard.is_none() {
            guard = match self.ready.wait(guard) {
                Ok(g) => g,
                Err(poisoned) => poisoned.into_inner(),
            };
        }
        guard.as_ref().and_then(|inner| inner.clone())
    }
}

#[cfg(all(unix, not(test)))]
static LOGIN_ENV_CACHE: OnceLock<Arc<LoginEnvCache>> = OnceLock::new();

#[cfg(all(unix, not(test)))]
fn init_login_env_cache() -> &'static Arc<LoginEnvCache> {
    LOGIN_ENV_CACHE.get_or_init(|| {
        let cache = Arc::new(LoginEnvCache::new());
        let host_env: Vec<(String, String)> = std::env::vars().collect();
        if !needs_login_shell_env_from(&host_env) {
            cache.set(None);
            return cache;
        }
        let cache_bg = Arc::clone(&cache);
        let shell = crate::terminal::default_shell();
        let spawned = std::thread::Builder::new()
            .name("selt-login-env".to_string())
            .spawn(move || {
                let captured = probe_login_shell_env(&shell, PROBE_TIMEOUT).map(Arc::new);
                cache_bg.set(captured);
            });
        if spawned.is_err() {
            cache.set(None);
        }
        cache
    })
}

/// Returns the arguments used when launching an interactive user shell.
///
/// On macOS, GUI apps start with a minimal `launchd` environment, so interactive shells
/// are launched with `-l` (login shell) to match Terminal.app / iTerm2 / Ghostty.
/// On non-macOS platforms, returns an empty vector because desktop sessions already run
/// login profiles at session start and `bash -l` can skip `~/.bashrc`.
pub fn interactive_shell_args(shell_path: &str) -> Vec<String> {
    #[cfg(target_os = "macos")]
    {
        let basename = Path::new(shell_path)
            .file_name()
            .map(|n| n.to_string_lossy().to_ascii_lowercase())
            .unwrap_or_default();
        if matches!(
            basename.as_str(),
            "zsh" | "bash" | "fish" | "sh" | "ksh" | "mksh" | "tcsh" | "csh"
        ) {
            return vec!["-l".to_string()];
        }
        Vec::new()
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = shell_path;
        Vec::new()
    }
}

/// Starts capturing the user's login-shell environment on a background thread (if needed).
///
/// Safe to call multiple times; only the first call performs work.
/// No-op in tests and on non-Unix platforms.
pub fn warm_login_shell_env() {
    #[cfg(all(unix, not(test)))]
    {
        let _ = init_login_env_cache();
    }
}

/// Returns the captured login-shell environment, waiting for the single background probe
/// to finish if it is still running.
pub(crate) fn resolved_login_env() -> Option<Arc<BTreeMap<String, String>>> {
    #[cfg(all(unix, not(test)))]
    {
        init_login_env_cache().wait()
    }
    #[cfg(not(all(unix, not(test))))]
    {
        None
    }
}

/// Returns the captured login-shell environment only if already available (never blocks).
pub(crate) fn cached_login_env_nonblocking() -> Option<Arc<BTreeMap<String, String>>> {
    #[cfg(all(unix, not(test)))]
    {
        LOGIN_ENV_CACHE.get().and_then(|c| c.get_nonblocking())
    }
    #[cfg(not(all(unix, not(test))))]
    {
        None
    }
}

pub(crate) fn needs_login_shell_env_from(env: &[(String, String)]) -> bool {
    let find_non_empty = |name: &str| {
        env.iter()
            .find(|(k, _)| k == name)
            .map(|(_, v)| v.as_str())
            .filter(|v| !v.trim().is_empty())
    };
    let from_shell = find_non_empty("SHLVL").is_some() || find_non_empty("TERM_PROGRAM").is_some();
    if !from_shell {
        return true;
    }
    let Some(path) = find_non_empty("PATH") else {
        return true;
    };
    for seg in path.split(':') {
        let trimmed = seg.trim();
        if trimmed.is_empty() {
            continue;
        }
        if !MINIMAL_SYSTEM_PATHS.contains(&trimmed) {
            return false;
        }
    }
    true
}

pub(crate) fn is_volatile_shell_probe_key(key: &str) -> bool {
    VOLATILE_PROBE_KEYS.contains(&key) || key.starts_with("SHELL_SESSION_")
}

pub(crate) fn merge_paths(primary: &str, secondary: &str) -> String {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for src in [primary, secondary] {
        for seg in src.split(':') {
            if !seg.is_empty() && seen.insert(seg) {
                out.push(seg);
            }
        }
    }
    out.join(":")
}

pub(crate) fn parse_marked_env_output(raw: &[u8]) -> Option<BTreeMap<String, String>> {
    let end_idx = raw
        .windows(PROBE_END_MARKER.len())
        .rposition(|w| w == PROBE_END_MARKER)?;
    let before_end = &raw[..end_idx];
    let start_idx = before_end
        .windows(PROBE_START_MARKER.len())
        .rposition(|w| w == PROBE_START_MARKER)?;
    let payload = &before_end[start_idx + PROBE_START_MARKER.len()..];

    let mut env = BTreeMap::new();
    for entry in payload.split(|&b| b == 0) {
        if entry.is_empty() {
            continue;
        }
        let Some(eq_idx) = entry.iter().position(|&b| b == b'=') else {
            continue;
        };
        let Ok(key) = std::str::from_utf8(&entry[..eq_idx]) else {
            continue;
        };
        if key.is_empty()
            || crate::terminal::is_denied_host_env_key(key)
            || is_volatile_shell_probe_key(key)
        {
            continue;
        }
        let value = String::from_utf8_lossy(&entry[eq_idx + 1..]).into_owned();
        env.insert(key.to_string(), value);
    }
    Some(env)
}

#[cfg(any(unix, test))]
fn probe_command_args(shell_path: &str) -> Option<Vec<&'static str>> {
    let basename = Path::new(shell_path)
        .file_name()
        .map(|n| n.to_string_lossy().to_ascii_lowercase())
        .unwrap_or_default();
    match basename.as_str() {
        "zsh" | "bash" | "fish" => Some(vec!["-l", "-i", "-c", PROBE_CMD]),
        "sh" | "ksh" | "mksh" | "dash" => Some(vec!["-l", "-c", PROBE_CMD]),
        _ => None,
    }
}

#[cfg(all(unix, not(test)))]
fn probe_login_shell_env(shell_path: &str, timeout: Duration) -> Option<BTreeMap<String, String>> {
    let args = probe_command_args(shell_path)?;
    run_probe_command(shell_path, &args, timeout)
}

#[cfg(unix)]
fn run_probe_command(
    program: &str,
    args: &[&str],
    timeout: Duration,
) -> Option<BTreeMap<String, String>> {
    use std::os::unix::process::CommandExt as _;

    let mut cmd = Command::new(program);
    cmd.args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .env_clear()
        .process_group(0);
    for (k, v) in std::env::vars() {
        if !crate::terminal::is_denied_host_env_key(&k) {
            cmd.env(k, v);
        }
    }

    let mut child = cmd.spawn().ok()?;
    let pid = child.id();
    let stdout_handle = child.stdout.take().map(|stdout| {
        std::thread::spawn(move || {
            let mut buf = Vec::new();
            let _ = stdout.take(PROBE_MAX_BYTES).read_to_end(&mut buf);
            buf
        })
    });

    let deadline = Instant::now() + timeout;
    let status = loop {
        match child.try_wait() {
            Ok(Some(st)) => break Some(st),
            Ok(None) if Instant::now() >= deadline => {
                let _ = selt_shared::kill_process_group(pid, false);
                let grace_deadline = Instant::now() + PROBE_KILL_GRACE;
                loop {
                    match child.try_wait() {
                        Ok(Some(_)) | Err(_) => break,
                        Ok(None) if Instant::now() >= grace_deadline => {
                            let _ = selt_shared::kill_process_group(pid, true);
                            let _ = child.wait();
                            break;
                        }
                        Ok(None) => std::thread::sleep(Duration::from_millis(10)),
                    }
                }
                break None;
            }
            Ok(None) => std::thread::sleep(PROBE_POLL_INTERVAL),
            Err(_) => break None,
        }
    };

    let output = stdout_handle
        .and_then(|h| h.join().ok())
        .unwrap_or_default();
    let status = status?;
    if !status.success() {
        return None;
    }
    parse_marked_env_output(&output)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn interactive_shell_args_matches_platform_policy() {
        for path in [
            "zsh",
            "/bin/zsh",
            "/opt/homebrew/bin/zsh",
            "/bin/bash",
            "/opt/homebrew/bin/fish",
            "/bin/sh",
        ] {
            let args = interactive_shell_args(path);
            #[cfg(target_os = "macos")]
            assert_eq!(args, vec!["-l".to_string()], "expected -l for {path}");
            #[cfg(not(target_os = "macos"))]
            assert!(args.is_empty(), "expected no args for {path}");
        }
        assert!(interactive_shell_args("/usr/bin/env").is_empty());
    }

    #[test]
    fn probe_command_args_matches_shell_family() {
        for interactive in [
            "/bin/zsh",
            "/opt/homebrew/bin/bash",
            "/opt/homebrew/bin/fish",
        ] {
            assert_eq!(
                probe_command_args(interactive),
                Some(vec!["-l", "-i", "-c", PROBE_CMD])
            );
        }
        for posix in ["/bin/sh", "/bin/ksh", "/usr/bin/dash"] {
            assert_eq!(probe_command_args(posix), Some(vec!["-l", "-c", PROBE_CMD]));
        }
        assert_eq!(probe_command_args("/usr/bin/env"), None);
    }

    #[test]
    fn needs_login_shell_env_detects_gui_and_minimal_path() {
        let gui_launch = vec![(
            "PATH".to_string(),
            "/usr/bin:/bin:/usr/sbin:/sbin".to_string(),
        )];
        assert!(needs_login_shell_env_from(&gui_launch));

        let term_launch = vec![
            ("SHLVL".to_string(), "1".to_string()),
            (
                "PATH".to_string(),
                "/opt/homebrew/bin:/usr/local/bin:/usr/bin:/bin".to_string(),
            ),
        ];
        assert!(!needs_login_shell_env_from(&term_launch));

        let term_minimal_path = vec![
            ("TERM_PROGRAM".to_string(), "Apple_Terminal".to_string()),
            ("PATH".to_string(), "/usr/bin:/bin".to_string()),
        ];
        assert!(needs_login_shell_env_from(&term_minimal_path));
    }

    #[test]
    fn merge_paths_deduplicates_preserving_first_seen_order() {
        assert_eq!(
            merge_paths(
                "/opt/homebrew/bin:/usr/local/bin:/usr/bin:",
                "/usr/bin:/custom/bin:/opt/homebrew/bin::/bin"
            ),
            "/opt/homebrew/bin:/usr/local/bin:/usr/bin:/custom/bin:/bin"
        );
    }

    #[test]
    fn parse_marked_env_output_handles_noise_multiline_and_denylist() {
        let mut raw = Vec::new();
        raw.extend_from_slice(b"noisy motd __SELT_LOGIN_ENV_START__ fake\n");
        raw.extend_from_slice(PROBE_START_MARKER);
        raw.extend_from_slice(b"PATH=/opt/homebrew/bin:/usr/bin\0");
        raw.extend_from_slice(b"MULTI=line1\nline2\0");
        raw.extend_from_slice(b"SHLVL=2\0");
        raw.extend_from_slice(b"PWD=/tmp\0");
        raw.extend_from_slice(b"SHELL_SESSION_HISTORY=1\0");
        raw.extend_from_slice(b"PI_SESSION_ID=drop-me\0");
        raw.extend_from_slice(b"DYLD_INSERT_LIBRARIES=/evil.dylib\0");
        raw.extend_from_slice(PROBE_END_MARKER);
        raw.extend_from_slice(b"trailing banner");

        let parsed = parse_marked_env_output(&raw).expect("parsed env");
        assert_eq!(
            parsed.get("PATH").map(String::as_str),
            Some("/opt/homebrew/bin:/usr/bin")
        );
        assert_eq!(
            parsed.get("MULTI").map(String::as_str),
            Some("line1\nline2")
        );
        assert!(!parsed.contains_key("SHLVL"));
        assert!(!parsed.contains_key("PWD"));
        assert!(!parsed.contains_key("SHELL_SESSION_HISTORY"));
        assert!(!parsed.contains_key("PI_SESSION_ID"));
        assert!(!parsed.contains_key("DYLD_INSERT_LIBRARIES"));

        assert!(parse_marked_env_output(b"no markers here").is_none());
        assert!(parse_marked_env_output(PROBE_START_MARKER).is_none());
    }

    #[cfg(unix)]
    #[test]
    fn run_probe_command_parses_output_and_times_out_promptly() {
        use std::os::unix::fs::PermissionsExt as _;

        let dir = std::env::temp_dir().join(format!(
            "selt-shell-env-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        std::fs::create_dir_all(&dir).expect("create temp dir");

        let ok_script = dir.join("probe-ok.sh");
        std::fs::write(
            &ok_script,
            "#!/bin/sh\nprintf '__SELT_LOGIN_ENV_START__'\nprintf 'FOO_TEST=bar\\0'\nprintf 'PATH=/opt/homebrew/bin:/usr/bin\\0'\nprintf '__SELT_LOGIN_ENV_END__'\n",
        )
        .expect("write ok script");
        std::fs::set_permissions(&ok_script, std::fs::Permissions::from_mode(0o755))
            .expect("chmod ok script");

        let parsed = run_probe_command(&ok_script.to_string_lossy(), &[], Duration::from_secs(2))
            .expect("probe ok");
        assert_eq!(parsed.get("FOO_TEST").map(String::as_str), Some("bar"));
        assert_eq!(
            parsed.get("PATH").map(String::as_str),
            Some("/opt/homebrew/bin:/usr/bin")
        );

        let hang_script = dir.join("probe-hang.sh");
        std::fs::write(&hang_script, "#!/bin/sh\nsleep 10\n").expect("write hang script");
        std::fs::set_permissions(&hang_script, std::fs::Permissions::from_mode(0o755))
            .expect("chmod hang script");

        let start = Instant::now();
        let timed_out = run_probe_command(
            &hang_script.to_string_lossy(),
            &[],
            Duration::from_millis(150),
        );
        let elapsed = start.elapsed();
        assert!(timed_out.is_none());
        assert!(
            elapsed < Duration::from_secs(1),
            "timed-out probe took {elapsed:?}, expected < 1s"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }
}
