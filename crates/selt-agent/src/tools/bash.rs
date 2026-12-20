//! Interruptible bash tool with process-group ownership, bounded output, and timeout/cancel kill.

use std::process::{Child, Command, Stdio};
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::Value;

use crate::permissions::{PermissionDecision, evaluate_bash_permission};
use crate::subagents::claims::{SANDBOX_EXEC, combined_bash_sandbox};
use crate::tools::{ToolContext, ToolExecResult};

pub const BASH_CAP_BYTES: usize = 20 * 1024;
pub const BASH_MIN_TIMEOUT_S: u64 = 1;
pub const BASH_MAX_TIMEOUT_S: u64 = 1_800;
pub const BASH_DEFAULT_TIMEOUT_S: u64 = 600;
const BASH_GROUP_REAP_MS: u64 = 2_000;

pub fn resolve_bash_timeout(timeout_s: Option<u64>) -> Duration {
    let secs = timeout_s
        .map(|s| s.clamp(BASH_MIN_TIMEOUT_S, BASH_MAX_TIMEOUT_S))
        .unwrap_or(BASH_DEFAULT_TIMEOUT_S);
    Duration::from_secs(secs)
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

/// UTF-8-safe tail-preserving ring capture (`v0.1.80:tool-output.ts` tail mode).
/// Keeps the newest `BASH_CAP_BYTES` so build/test failure summaries at the end are preserved.
#[derive(Default)]
struct TailCapture {
    buf: Vec<u8>,
    truncated: bool,
    total_bytes: usize,
}

impl TailCapture {
    fn push(&mut self, chunk: &[u8]) {
        self.total_bytes = self.total_bytes.saturating_add(chunk.len());
        if chunk.len() >= BASH_CAP_BYTES {
            self.buf.clear();
            self.buf
                .extend_from_slice(&chunk[chunk.len() - BASH_CAP_BYTES..]);
            self.truncated = true;
            return;
        }
        let combined = self.buf.len().saturating_add(chunk.len());
        if combined > BASH_CAP_BYTES {
            let drop_n = combined - BASH_CAP_BYTES;
            self.buf.drain(..drop_n);
            self.truncated = true;
        }
        self.buf.extend_from_slice(chunk);
    }

    fn into_string(self) -> (String, bool, usize) {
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

fn spawn_pipe_reader<R: std::io::Read + Send + 'static>(
    mut reader: R,
    sink: Arc<Mutex<TailCapture>>,
) -> std::thread::JoinHandle<()> {
    std::thread::spawn(move || {
        let mut tmp = [0u8; 4096];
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

fn join_with_budget(handle: Option<std::thread::JoinHandle<()>>, budget: Duration) {
    let Some(h) = handle else {
        return;
    };
    let deadline = Instant::now() + budget;
    while !h.is_finished() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(10));
    }
    if h.is_finished() {
        let _ = h.join();
    }
}

#[cfg(unix)]
fn kill_process_group(child: &mut Child) {
    let pid = child.id();
    if pid > 0 {
        let _ = Command::new("/bin/kill")
            .args(["-KILL", &format!("-{pid}")])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
    let _ = child.kill();
}

#[cfg(not(unix))]
fn kill_process_group(child: &mut Child) {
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

    let timeout = resolve_bash_timeout(input.get("timeout_s").and_then(Value::as_u64));
    let script = format!("trap -- wait EXIT\n{command}");
    let mut cmd = if let Some(ref profile) = sandbox_profile {
        let mut c = Command::new(SANDBOX_EXEC);
        c.args(["-p", profile, "bash"]);
        c
    } else {
        Command::new("bash")
    };
    cmd.arg("-c")
        .arg(&script)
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
    let h_out = child
        .stdout
        .take()
        .map(|out| spawn_pipe_reader(out, Arc::clone(&stdout_cap)));
    let h_err = child
        .stderr
        .take()
        .map(|err| spawn_pipe_reader(err, Arc::clone(&stderr_cap)));

    let start = Instant::now();
    let mut timed_out = false;
    let mut cancelled = false;
    let exit_status = loop {
        if ctx.cancel.load(Ordering::Relaxed) {
            cancelled = true;
            kill_process_group(&mut child);
            break child.wait().ok();
        }
        match child.try_wait() {
            Ok(Some(status)) => break Some(status),
            Ok(None) => {
                if start.elapsed() >= timeout {
                    timed_out = true;
                    kill_process_group(&mut child);
                    break child.wait().ok();
                }
                std::thread::sleep(Duration::from_millis(15));
            }
            Err(_) => break child.wait().ok(),
        }
    };

    let reap_budget = Duration::from_millis(BASH_GROUP_REAP_MS);
    join_with_budget(h_out, reap_budget);
    join_with_budget(h_err, reap_budget);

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

    let mut sections = Vec::new();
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
    let text = sections.join("\n");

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
}
