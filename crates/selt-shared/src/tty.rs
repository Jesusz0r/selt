//! Safe POSIX TTY wrappers (`ioctl(TIOCGWINSZ)`, `termios` raw mode, and `SIGWINCH`).
//!
//! Hosted in `selt-shared` so `#![forbid(unsafe_code)]` crates (`selt-agent`,
//! `selt-runtime`, `apps/selt`) can query terminal size, toggle raw mode, and
//! detect terminal resizes without spawning `stty` subprocesses.

use std::io;
#[cfg(unix)]
use std::sync::Mutex;
#[cfg(unix)]
use std::sync::atomic::AtomicI32;
use std::sync::atomic::{AtomicBool, Ordering};

static SIGWINCH_RECEIVED: AtomicBool = AtomicBool::new(false);
#[cfg(unix)]
static SIGWINCH_PIPE_READ: AtomicI32 = AtomicI32::new(-1);
#[cfg(unix)]
static SIGWINCH_PIPE_WRITE: AtomicI32 = AtomicI32::new(-1);
#[cfg(unix)]
static SIGWINCH_INIT_LOCK: Mutex<()> = Mutex::new(());

static TERMINATE_RECEIVED: AtomicBool = AtomicBool::new(false);
#[cfg(unix)]
static TERMINATE_PIPE_READ: AtomicI32 = AtomicI32::new(-1);
#[cfg(unix)]
static TERMINATE_PIPE_WRITE: AtomicI32 = AtomicI32::new(-1);
#[cfg(unix)]
static TERMINATE_INIT_LOCK: Mutex<()> = Mutex::new(());

/// Query the attached terminal dimensions as `(cols, rows)` via `ioctl(TIOCGWINSZ)`.
///
/// Returns `None` when no standard stream is connected to a TTY or dimensions are zero.
#[cfg(unix)]
pub fn terminal_size() -> Option<(u16, u16)> {
    for fd in [libc::STDOUT_FILENO, libc::STDIN_FILENO, libc::STDERR_FILENO] {
        let mut ws: libc::winsize = libc::winsize {
            ws_row: 0,
            ws_col: 0,
            ws_xpixel: 0,
            ws_ypixel: 0,
        };
        // SAFETY: `TIOCGWINSZ` writes a `libc::winsize` struct to `&mut ws` for `fd`.
        let rc = unsafe { libc::ioctl(fd, libc::TIOCGWINSZ, &mut ws) };
        if rc == 0 && ws.ws_col > 0 && ws.ws_row > 0 {
            return Some((ws.ws_col, ws.ws_row));
        }
    }
    None
}

#[cfg(not(unix))]
pub fn terminal_size() -> Option<(u16, u16)> {
    None
}

/// RAII guard that puts `stdin` into raw mode via `tcgetattr`/`tcsetattr`
/// and restores the original `termios` attributes on drop.
pub struct RawModeGuard {
    #[cfg(unix)]
    fd: libc::c_int,
    #[cfg(unix)]
    saved: libc::termios,
}

impl RawModeGuard {
    /// Switch `stdin` into raw/no-echo mode. Fails if `stdin` is not a TTY.
    #[cfg(unix)]
    pub fn enter() -> io::Result<Self> {
        let fd = libc::STDIN_FILENO;
        // SAFETY: `termios` is a POD C struct initialized by `tcgetattr` on success.
        let mut saved: libc::termios = unsafe { std::mem::zeroed() };
        // SAFETY: `saved` is a valid writable `libc::termios` pointer.
        if unsafe { libc::tcgetattr(fd, &mut saved) } != 0 {
            return Err(io::Error::last_os_error());
        }
        let mut raw = saved;
        // SAFETY: `cfmakeraw` mutates only the local `termios` copy.
        unsafe {
            libc::cfmakeraw(&mut raw);
        }
        // SAFETY: `raw` is a valid `libc::termios` struct for `fd`.
        if unsafe { libc::tcsetattr(fd, libc::TCSANOW, &raw) } != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(Self { fd, saved })
    }

    #[cfg(not(unix))]
    pub fn enter() -> io::Result<Self> {
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "raw TTY mode is not supported on this platform",
        ))
    }
}

#[cfg(unix)]
impl Drop for RawModeGuard {
    fn drop(&mut self) {
        // SAFETY: `self.saved` holds the original `termios` captured from `self.fd`.
        unsafe {
            let _ = libc::tcsetattr(self.fd, libc::TCSANOW, &self.saved);
        }
    }
}

#[cfg(any(
    target_os = "macos",
    target_os = "ios",
    target_os = "freebsd",
    target_os = "dragonfly",
    target_os = "openbsd",
    target_os = "netbsd"
))]
#[inline]
unsafe fn errno_ptr() -> *mut libc::c_int {
    // SAFETY: Platform errno accessor returns a valid thread-local `*mut c_int`.
    unsafe { libc::__error() }
}

#[cfg(any(target_os = "linux", target_os = "android"))]
#[inline]
unsafe fn errno_ptr() -> *mut libc::c_int {
    // SAFETY: Platform errno accessor returns a valid thread-local `*mut c_int`.
    unsafe { libc::__errno_location() }
}

#[cfg(unix)]
fn set_fd_nonblock_cloexec(fd: libc::c_int) -> io::Result<()> {
    // SAFETY: `fd` is a valid pipe descriptor owned by `ensure_sigwinch_pipe`.
    unsafe {
        let fd_flags = libc::fcntl(fd, libc::F_GETFD);
        if fd_flags < 0 || libc::fcntl(fd, libc::F_SETFD, fd_flags | libc::FD_CLOEXEC) < 0 {
            return Err(io::Error::last_os_error());
        }
        let fl_flags = libc::fcntl(fd, libc::F_GETFL);
        if fl_flags < 0 || libc::fcntl(fd, libc::F_SETFL, fl_flags | libc::O_NONBLOCK) < 0 {
            return Err(io::Error::last_os_error());
        }
    }
    Ok(())
}

#[cfg(unix)]
fn ensure_sigwinch_pipe() -> io::Result<()> {
    if SIGWINCH_PIPE_READ.load(Ordering::Acquire) >= 0 {
        return Ok(());
    }
    let _guard = SIGWINCH_INIT_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if SIGWINCH_PIPE_READ.load(Ordering::Acquire) >= 0 {
        return Ok(());
    }
    let mut fds = [-1 as libc::c_int; 2];
    // SAFETY: `fds` points to a 2-element `c_int` array for `pipe(2)`.
    if unsafe { libc::pipe(fds.as_mut_ptr()) } != 0 {
        return Err(io::Error::last_os_error());
    }
    if let Err(err) = set_fd_nonblock_cloexec(fds[0]).and_then(|()| set_fd_nonblock_cloexec(fds[1]))
    {
        // SAFETY: Both descriptors were just created by `pipe(2)`.
        unsafe {
            libc::close(fds[0]);
            libc::close(fds[1]);
        }
        return Err(err);
    }
    SIGWINCH_PIPE_WRITE.store(fds[1], Ordering::Release);
    SIGWINCH_PIPE_READ.store(fds[0], Ordering::Release);
    Ok(())
}

#[cfg(unix)]
extern "C" fn handle_sigwinch(_sig: libc::c_int) {
    SIGWINCH_RECEIVED.store(true, Ordering::Release);
    let write_fd = SIGWINCH_PIPE_WRITE.load(Ordering::Acquire);
    if write_fd >= 0 {
        // SAFETY: Preserving `errno` around an async-signal-safe `write(2)` to
        // a non-blocking pipe keeps interrupted syscalls' `errno` intact.
        unsafe {
            let saved_errno = *errno_ptr();
            let byte: u8 = 1;
            let _ = libc::write(write_fd, (&byte as *const u8).cast(), 1);
            *errno_ptr() = saved_errno;
        }
    }
}

/// Install an async-signal-safe `SIGWINCH` handler backed by an internal
/// `O_NONBLOCK | O_CLOEXEC` self-pipe and an atomic flag.
#[cfg(unix)]
pub fn install_sigwinch_handler() -> io::Result<()> {
    ensure_sigwinch_pipe()?;
    // SAFETY: `sigaction` is zero-initialized and configured with an async-signal-safe handler.
    unsafe {
        let mut sa: libc::sigaction = std::mem::zeroed();
        sa.sa_sigaction = handle_sigwinch as *const () as libc::sighandler_t;
        sa.sa_flags = libc::SA_RESTART;
        libc::sigemptyset(&mut sa.sa_mask);
        if libc::sigaction(libc::SIGWINCH, &sa, std::ptr::null_mut()) != 0 {
            return Err(io::Error::last_os_error());
        }
    }
    Ok(())
}

#[cfg(not(unix))]
pub fn install_sigwinch_handler() -> io::Result<()> {
    Ok(())
}

/// Returns `true` if `SIGWINCH` was delivered since the last call, resetting the flag.
pub fn take_sigwinch() -> bool {
    SIGWINCH_RECEIVED.swap(false, Ordering::AcqRel)
}

/// Blocks until a `SIGWINCH` notification arrives on the internal self-pipe,
/// draining all pending wake bytes before returning `true`.
///
/// Returns `false` if `install_sigwinch_handler` has not been called or if the
/// self-pipe is closed or unreadable.
#[cfg(unix)]
pub fn wait_for_sigwinch_blocking() -> bool {
    let read_fd = SIGWINCH_PIPE_READ.load(Ordering::Acquire);
    if read_fd < 0 {
        return false;
    }
    let mut buf = [0u8; 64];
    let mut woken = false;
    loop {
        loop {
            // SAFETY: `read_fd` is the initialized `O_NONBLOCK` self-pipe read end
            // and `buf` is valid writable memory.
            let n = unsafe { libc::read(read_fd, buf.as_mut_ptr().cast(), buf.len()) };
            if n > 0 {
                woken = true;
                continue;
            }
            if n == 0 {
                return woken;
            }
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            if err.kind() == io::ErrorKind::WouldBlock {
                break;
            }
            return woken;
        }
        if woken {
            return true;
        }
        let mut pfd = libc::pollfd {
            fd: read_fd,
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: `pfd` points to a valid `libc::pollfd` for `read_fd`.
        let rc = unsafe { libc::poll(&mut pfd, 1, -1) };
        if rc < 0 {
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return false;
        }
        if (pfd.revents & (libc::POLLNVAL | libc::POLLERR)) != 0 {
            return false;
        }
        if (pfd.revents & libc::POLLHUP) != 0 && (pfd.revents & libc::POLLIN) == 0 {
            return false;
        }
    }
}

#[cfg(not(unix))]
pub fn wait_for_sigwinch_blocking() -> bool {
    false
}

#[cfg(unix)]
fn ensure_terminate_pipe() -> io::Result<()> {
    if TERMINATE_PIPE_READ.load(Ordering::Acquire) >= 0 {
        return Ok(());
    }
    let _guard = TERMINATE_INIT_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if TERMINATE_PIPE_READ.load(Ordering::Acquire) >= 0 {
        return Ok(());
    }
    let mut fds = [-1 as libc::c_int; 2];
    // SAFETY: `fds` points to a 2-element `c_int` array for `pipe(2)`.
    if unsafe { libc::pipe(fds.as_mut_ptr()) } != 0 {
        return Err(io::Error::last_os_error());
    }
    if let Err(err) = set_fd_nonblock_cloexec(fds[0]).and_then(|()| set_fd_nonblock_cloexec(fds[1]))
    {
        // SAFETY: Both descriptors were just created by `pipe(2)`.
        unsafe {
            libc::close(fds[0]);
            libc::close(fds[1]);
        }
        return Err(err);
    }
    TERMINATE_PIPE_WRITE.store(fds[1], Ordering::Release);
    TERMINATE_PIPE_READ.store(fds[0], Ordering::Release);
    Ok(())
}

#[cfg(unix)]
extern "C" fn handle_terminate_signal(_sig: libc::c_int) {
    TERMINATE_RECEIVED.store(true, Ordering::Release);
    let write_fd = TERMINATE_PIPE_WRITE.load(Ordering::Acquire);
    if write_fd >= 0 {
        // SAFETY: Preserving `errno` around an async-signal-safe `write(2)` to
        // a non-blocking pipe keeps interrupted syscalls' `errno` intact.
        unsafe {
            let saved_errno = *errno_ptr();
            let byte: u8 = 1;
            let _ = libc::write(write_fd, (&byte as *const u8).cast(), 1);
            *errno_ptr() = saved_errno;
        }
    }
}

/// Install an async-signal-safe `SIGTERM` and `SIGHUP` handler backed by an
/// internal `O_NONBLOCK | O_CLOEXEC` self-pipe so agents can cleanly reap
/// detached background process groups before exiting.
#[cfg(unix)]
pub fn install_termination_signal_handler() -> io::Result<()> {
    ensure_terminate_pipe()?;
    // SAFETY: `sigaction` is zero-initialized with an async-signal-safe handler.
    unsafe {
        let mut sa: libc::sigaction = std::mem::zeroed();
        sa.sa_sigaction = handle_terminate_signal as *const () as libc::sighandler_t;
        sa.sa_flags = libc::SA_RESTART;
        libc::sigemptyset(&mut sa.sa_mask);
        for sig in [libc::SIGTERM, libc::SIGHUP] {
            if libc::sigaction(sig, &sa, std::ptr::null_mut()) != 0 {
                return Err(io::Error::last_os_error());
            }
        }
    }
    Ok(())
}

#[cfg(not(unix))]
pub fn install_termination_signal_handler() -> io::Result<()> {
    Ok(())
}

/// Returns `true` once `SIGTERM` or `SIGHUP` has been received.
pub fn termination_signal_received() -> bool {
    TERMINATE_RECEIVED.load(Ordering::Acquire)
}

/// Blocks until `SIGTERM` or `SIGHUP` arrives on the termination self-pipe.
///
/// Uses level-triggered `poll(2)` without draining the one-shot self-pipe byte so
/// multiple watchers (e.g., both the background-job reaper and the TUI event loop)
/// wake up simultaneously in 0ms.
#[cfg(unix)]
pub fn wait_for_termination_signal_blocking() -> bool {
    if TERMINATE_RECEIVED.load(Ordering::Acquire) {
        return true;
    }
    let read_fd = TERMINATE_PIPE_READ.load(Ordering::Acquire);
    if read_fd < 0 {
        return false;
    }
    loop {
        if TERMINATE_RECEIVED.load(Ordering::Acquire) {
            return true;
        }
        let mut pfd = libc::pollfd {
            fd: read_fd,
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: `pfd` points to a valid `libc::pollfd` for `read_fd`.
        let rc = unsafe { libc::poll(&mut pfd, 1, -1) };
        if rc < 0 {
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return TERMINATE_RECEIVED.load(Ordering::Acquire);
        }
        if TERMINATE_RECEIVED.load(Ordering::Acquire) || (pfd.revents & libc::POLLIN) != 0 {
            return true;
        }
        if (pfd.revents & (libc::POLLNVAL | libc::POLLERR | libc::POLLHUP)) != 0 {
            return TERMINATE_RECEIVED.load(Ordering::Acquire);
        }
    }
}

#[cfg(not(unix))]
pub fn wait_for_termination_signal_blocking() -> bool {
    false
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(unix)]
    use std::sync::mpsc;
    #[cfg(unix)]
    use std::time::Duration;

    #[cfg(unix)]
    static SIGWINCH_TEST_LOCK: Mutex<()> = Mutex::new(());

    #[cfg(unix)]
    fn drain_sigwinch_pipe_nonblocking() {
        let read_fd = SIGWINCH_PIPE_READ.load(Ordering::Acquire);
        if read_fd < 0 {
            return;
        }
        let mut buf = [0u8; 64];
        loop {
            let n = unsafe { libc::read(read_fd, buf.as_mut_ptr().cast(), buf.len()) };
            if n <= 0 {
                break;
            }
        }
    }

    #[cfg(unix)]
    #[test]
    fn sigwinch_handler_sets_and_clears_atomic_flag() {
        let _guard = SIGWINCH_TEST_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        install_sigwinch_handler().unwrap();
        let _ = take_sigwinch();
        drain_sigwinch_pipe_nonblocking();
        assert!(!take_sigwinch());

        // SAFETY: Raising SIGWINCH delivers the signal we just installed a handler for.
        let rc = unsafe { libc::raise(libc::SIGWINCH) };
        assert_eq!(rc, 0);
        assert!(take_sigwinch());
        assert!(!take_sigwinch());
        drain_sigwinch_pipe_nonblocking();
    }

    #[cfg(unix)]
    #[test]
    fn wait_for_sigwinch_blocking_wakes_immediately_and_drains_coalesced_signals() {
        let _guard = SIGWINCH_TEST_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        install_sigwinch_handler().unwrap();
        let _ = take_sigwinch();
        drain_sigwinch_pipe_nonblocking();

        let (tx, rx) = mpsc::channel();
        let waiter = std::thread::spawn(move || {
            let woken = wait_for_sigwinch_blocking();
            let _ = tx.send(woken);
        });

        std::thread::sleep(Duration::from_millis(25));
        assert!(
            matches!(rx.try_recv(), Err(mpsc::TryRecvError::Empty)),
            "wait_for_sigwinch_blocking must remain blocked until SIGWINCH fires"
        );

        // SAFETY: Delivering SIGWINCH runs our async-signal-safe handler and writes to the pipe.
        assert_eq!(unsafe { libc::raise(libc::SIGWINCH) }, 0);
        assert_eq!(
            rx.recv_timeout(Duration::from_secs(2)),
            Ok(true),
            "waiter thread must wake immediately on SIGWINCH"
        );
        waiter.join().unwrap();

        // Multiple signals raised before waiting must coalesce and drain completely.
        for _ in 0..3 {
            assert_eq!(unsafe { libc::raise(libc::SIGWINCH) }, 0);
        }
        assert!(wait_for_sigwinch_blocking());

        let read_fd = SIGWINCH_PIPE_READ.load(Ordering::Acquire);
        let mut byte = [0u8; 1];
        let n = unsafe { libc::read(read_fd, byte.as_mut_ptr().cast(), 1) };
        assert_eq!(n, -1);
        assert_eq!(
            io::Error::last_os_error().kind(),
            io::ErrorKind::WouldBlock,
            "wait_for_sigwinch_blocking must drain all coalesced wake bytes"
        );
        let _ = take_sigwinch();
    }

    #[test]
    fn terminal_size_does_not_panic_without_tty() {
        if let Some((cols, rows)) = terminal_size() {
            assert!(cols > 0 && rows > 0);
        }
    }
}
