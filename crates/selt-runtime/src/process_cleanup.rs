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

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ChildExitKind {
    Exited(i32),
    Signaled(i32),
    Unknown,
}

/// Non-reaping child exit probe on Unix using `waitid(P_PID, ..., WEXITED | WNOHANG | WNOWAIT)`.
/// Keeps the zombie alive until `kill_process_group` completes so the PID cannot be recycled first.
#[cfg(unix)]
pub(crate) fn child_exit_unreaped(pid: u32) -> Option<ChildExitKind> {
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
        let (si_pid, si_status) = unsafe { (info.si_pid(), info.si_status()) };
        #[cfg(not(any(target_os = "linux", target_os = "android")))]
        let (si_pid, si_status) = (info.si_pid, info.si_status);
        if si_pid == 0 {
            return None;
        }
        match info.si_code {
            libc::CLD_EXITED => Some(ChildExitKind::Exited(si_status)),
            libc::CLD_KILLED | libc::CLD_DUMPED => Some(ChildExitKind::Signaled(si_status)),
            _ => Some(ChildExitKind::Unknown),
        }
    } else if std::io::Error::last_os_error().raw_os_error() == Some(libc::ECHILD) {
        Some(ChildExitKind::Unknown)
    } else {
        None
    }
}

/// Non-reaping boolean wrapper around [`child_exit_unreaped`].
#[cfg(unix)]
pub(crate) fn child_has_exited_unreaped(pid: u32) -> bool {
    child_exit_unreaped(pid).is_some()
}

/// Block until direct child `pid` exits WITHOUT reaping it (`waitid(..., WEXITED | WNOWAIT)`),
/// retrying on `EINTR`. Keeps the PID reserved as a zombie so callers can clear shared PID state
/// and signal any surviving grandchildren in `-pid` before `child.wait()` reaps it.
#[cfg(unix)]
pub(crate) fn wait_child_unreaped_blocking(pid: u32) {
    let id = libc::id_t::from(pid);
    loop {
        // SAFETY: `siginfo_t` is POD and zero-initialized before passing to POSIX `waitid`.
        let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
        // SAFETY: Blocks until direct child `pid` exits without reaping it.
        let rc = unsafe { libc::waitid(libc::P_PID, id, &mut info, libc::WEXITED | libc::WNOWAIT) };
        if rc == 0 {
            return;
        }
        if std::io::Error::last_os_error().raw_os_error() != Some(libc::EINTR) {
            return;
        }
    }
}

pub(crate) fn format_exit_kind(kind: ChildExitKind) -> String {
    match kind {
        ChildExitKind::Exited(code) => format!("exit code {code}"),
        ChildExitKind::Signaled(sig) => {
            #[cfg(unix)]
            let name = match sig {
                libc::SIGABRT => Some("SIGABRT"),
                libc::SIGBUS => Some("SIGBUS"),
                libc::SIGFPE => Some("SIGFPE"),
                libc::SIGILL => Some("SIGILL"),
                libc::SIGKILL => Some("SIGKILL"),
                libc::SIGPIPE => Some("SIGPIPE"),
                libc::SIGSEGV => Some("SIGSEGV"),
                libc::SIGTERM => Some("SIGTERM"),
                libc::SIGTRAP => Some("SIGTRAP"),
                libc::SIGSYS => Some("SIGSYS"),
                libc::SIGHUP => Some("SIGHUP"),
                libc::SIGINT => Some("SIGINT"),
                _ => None,
            };
            #[cfg(not(unix))]
            let name: Option<&str> = None;
            match name {
                Some(n) => format!("signal {n} ({sig})"),
                None => format!("signal {sig}"),
            }
        }
        ChildExitKind::Unknown => "unknown status".to_string(),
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

/// Spawns a background thread that captures up to `max_bytes` from `reader` and
/// drains any remaining bytes until EOF so verbose children never block or hit `SIGPIPE`.
pub(crate) fn spawn_bounded_pipe_reader<R: Read + Send + 'static>(
    mut reader: R,
    max_bytes: usize,
) -> JoinHandle<Vec<u8>> {
    thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = reader.by_ref().take(max_bytes as u64).read_to_end(&mut buf);
        let mut scratch = [0u8; 4096];
        loop {
            match reader.read(&mut scratch) {
                Ok(0) => break,
                Ok(_) => {}
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(_) => break,
            }
        }
        buf
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn spawn_bounded_pipe_reader_caps_output_and_drains_remainder() {
        let payload: Vec<u8> = (0..10_000).map(|i| (i % 251) as u8).collect();
        let expected = payload[..128].to_vec();
        let cursor = std::io::Cursor::new(payload);
        let got = spawn_bounded_pipe_reader(cursor, 128).join().unwrap();
        assert_eq!(got, expected);
    }

    #[cfg(unix)]
    #[test]
    fn wait_child_reaping_group_kills_on_timeout_and_cancel() {
        let mut cmd = Command::new("/bin/sh");
        cmd.args(["-c", "sleep 30"]);
        set_process_group(&mut cmd);
        let mut child = cmd.spawn().unwrap();
        assert!(
            wait_child_reaping_group(
                &mut child,
                Duration::from_millis(50),
                None,
                Duration::from_millis(10)
            )
            .is_none()
        );

        let mut cmd2 = Command::new("/bin/sh");
        cmd2.args(["-c", "sleep 30"]);
        set_process_group(&mut cmd2);
        let mut child2 = cmd2.spawn().unwrap();
        let cancel = AtomicBool::new(true);
        assert!(
            wait_child_reaping_group(
                &mut child2,
                Duration::from_secs(10),
                Some(&cancel),
                Duration::from_millis(10),
            )
            .is_none()
        );
    }

    #[cfg(unix)]
    #[test]
    fn child_exit_unreaped_reports_exit_code_and_signal() {
        let mut exited = Command::new("/bin/sh")
            .args(["-c", "exit 42"])
            .spawn()
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        let kind = loop {
            if let Some(k) = child_exit_unreaped(exited.id()) {
                break k;
            }
            assert!(Instant::now() < deadline, "timed out waiting for exit 42");
            thread::sleep(Duration::from_millis(10));
        };
        assert_eq!(kind, ChildExitKind::Exited(42));
        assert_eq!(format_exit_kind(kind), "exit code 42");
        let _ = exited.wait();

        let mut aborted = Command::new("/bin/sh")
            .args(["-c", "kill -ABRT $$"])
            .spawn()
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        let kind = loop {
            if let Some(k) = child_exit_unreaped(aborted.id()) {
                break k;
            }
            assert!(Instant::now() < deadline, "timed out waiting for SIGABRT");
            thread::sleep(Duration::from_millis(10));
        };
        assert_eq!(kind, ChildExitKind::Signaled(libc::SIGABRT));
        assert_eq!(
            format_exit_kind(kind),
            format!("signal SIGABRT ({})", libc::SIGABRT)
        );
        let _ = aborted.wait();
    }
}
