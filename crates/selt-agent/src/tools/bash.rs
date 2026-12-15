//! Interruptible bash tool with process-group ownership, bounded output, and timeout/cancel kill.

use std::process::{Child, Command, Stdio};
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::Value;

use crate::permissions::{PermissionDecision, evaluate_bash_permission};
use crate::subagents::claims::{SANDBOX_EXEC, subagent_bash_sandbox};
use crate::tools::{ToolContext, ToolExecResult};

pub const BASH_CAP_BYTES: usize = 20 * 1024;
pub const BASH_MIN_TIMEOUT_S: u64 = 1;
pub const BASH_MAX_TIMEOUT_S: u64 = 1_800;
pub const BASH_DEFAULT_TIMEOUT_S: u64 = 600;

pub fn resolve_bash_timeout(timeout_s: Option<u64>) -> Duration {
    let secs = timeout_s
        .map(|s| s.clamp(BASH_MIN_TIMEOUT_S, BASH_MAX_TIMEOUT_S))
        .unwrap_or(BASH_DEFAULT_TIMEOUT_S);
    Duration::from_secs(secs)
}

#[derive(Default)]
struct BoundedCapture {
    buf: Vec<u8>,
    truncated: bool,
    total_bytes: usize,
}

impl BoundedCapture {
    fn push(&mut self, chunk: &[u8]) {
        self.total_bytes = self.total_bytes.saturating_add(chunk.len());
        if self.buf.len() >= BASH_CAP_BYTES {
            self.truncated = true;
            return;
        }
        let room = BASH_CAP_BYTES - self.buf.len();
        let take = chunk.len().min(room);
        self.buf.extend_from_slice(&chunk[..take]);
        if take < chunk.len() {
            self.truncated = true;
        }
    }

    fn into_string(self) -> (String, bool, usize) {
        (
            String::from_utf8_lossy(&self.buf).into_owned(),
            self.truncated,
            self.total_bytes,
        )
    }
}

fn spawn_pipe_reader<R: std::io::Read + Send + 'static>(
    mut reader: R,
    sink: Arc<Mutex<BoundedCapture>>,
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
        match subagent_bash_sandbox(dir, tid, self_id.as_deref(), &ctx.cwd) {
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
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    // Strip leftover PI_* host environment variables.
    for (k, _) in std::env::vars_os() {
        let ks = k.to_string_lossy();
        if ks.starts_with("PI_") {
            cmd.env_remove(&k);
        }
    }

    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt as _;
        cmd.process_group(0);
    }

    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => return ToolExecResult::err(format!("error: failed to spawn bash: {e}")),
    };

    let capture = Arc::new(Mutex::new(BoundedCapture::default()));
    let h_out = child
        .stdout
        .take()
        .map(|out| spawn_pipe_reader(out, Arc::clone(&capture)));
    let h_err = child
        .stderr
        .take()
        .map(|err| spawn_pipe_reader(err, Arc::clone(&capture)));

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

    if let Some(h) = h_out {
        let _ = h.join();
    }
    if let Some(h) = h_err {
        let _ = h.join();
    }

    let (mut text, truncated, total_bytes) = capture
        .lock()
        .map(|mut g| std::mem::take(&mut *g))
        .unwrap_or_default()
        .into_string();
    if truncated {
        text.push_str(&format!(
            "\n...[output capped at {BASH_CAP_BYTES} bytes of {total_bytes} total]"
        ));
    }

    let exit_code = exit_status.and_then(|s| s.code());
    if cancelled {
        ToolExecResult {
            content: if text.is_empty() {
                "error: command cancelled".to_string()
            } else {
                format!("{text}\n[command cancelled]")
            },
            is_error: true,
            executed: true,
            exit_code,
            touched_path: None,
            repro: Some(command.to_string()),
        }
    } else if timed_out {
        ToolExecResult {
            content: format!("{text}\n[command timed out after {}s]", timeout.as_secs()),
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
            is_error: !ok,
            executed: true,
            exit_code,
            touched_path: None,
            repro: Some(command.to_string()),
        }
    }
}
