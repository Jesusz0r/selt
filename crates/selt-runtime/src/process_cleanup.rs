//! Canonical subprocess process-group lifecycle and bounded pipe-draining helpers.

use std::io::Read;
use std::process::{Child, Command, ExitStatus};
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

/// Configures `cmd` to run in its own process group on Unix so timeouts and
/// cancellation can terminate the entire descendant tree.
pub(crate) fn set_process_group(cmd: &mut Command) {
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt as _;
        cmd.process_group(0);
    }
    #[cfg(not(unix))]
    {
        let _ = cmd;
    }
}

/// Non-reaping child exit probe on Unix using `waitid(P_PID, ..., WEXITED | WNOHANG | WNOWAIT)`.
/// Keeps the zombie alive until `kill_process_group` completes so the PID cannot be recycled first.
#[cfg(unix)]
pub(crate) fn child_has_exited_unreaped(pid: u32) -> bool {
    let id = libc::id_t::from(pid);
    // SAFETY: `siginfo_t` is POD; POSIX `waitid` requires zeroing so `si_pid == 0` when no child exited.
    let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
    // SAFETY: Peeks exit status of `pid` without reaping it.
    let rc = unsafe {
        libc::waitid(
            libc::P_PID,
            id,
            &mut info,
            libc::WEXITED | libc::WNOHANG | libc::WNOWAIT,
        )
    };
    if rc == 0 {
        #[cfg(any(target_os = "linux", target_os = "android"))]
        let si_pid = unsafe { info.si_pid() };
        #[cfg(not(any(target_os = "linux", target_os = "android")))]
        let si_pid = info.si_pid;
        si_pid != 0
    } else {
        std::io::Error::last_os_error().raw_os_error() == Some(libc::ECHILD)
    }
}

/// Force-kills the child's process group (via `selt_shared::kill_process_group`,
/// which rejects `pid <= 1`), kills the child handle, and reaps it.
pub(crate) fn kill_group_and_reap(child: &mut Child) {
    let _ = selt_shared::kill_process_group(child.id(), true);
    let _ = child.kill();
    let _ = child.wait();
}

/// Waits for `child` up to `timeout` (and optional `cancel` flag).
///
/// On timeout, cancel, or `try_wait` error, terminates the child's process group
/// before reaping and returns `None`.
pub(crate) fn wait_child_reaping_group(
    child: &mut Child,
    timeout: Duration,
    cancel: Option<&AtomicBool>,
    poll_interval: Duration,
) -> Option<ExitStatus> {
    let deadline = Instant::now() + timeout;
    loop {
        if cancel.is_some_and(|flag| flag.load(Ordering::Relaxed)) {
            kill_group_and_reap(child);
            return None;
        }
        if Instant::now() >= deadline {
            kill_group_and_reap(child);
            return None;
        }
        match child.try_wait() {
            Ok(Some(status)) => return Some(status),
            Ok(None) => thread::sleep(poll_interval),
            Err(_) => {
                kill_group_and_reap(child);
                return None;
            }
        }
    }
}

/// Spawns a background thread that reads up to `max_bytes` from `reader` and
/// returns the captured prefix bytes.
pub(crate) fn spawn_bounded_pipe_reader<R: Read + Send + 'static>(
    reader: R,
    max_bytes: usize,
) -> JoinHandle<Vec<u8>> {
    thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = reader.take(max_bytes as u64).read_to_end(&mut buf);
        buf
    })
}
