//! Shared contracts, validation, preferences, and crash-durability helpers
//! for Selt. Pure Rust with zero UI framework dependencies.

pub mod commands;
pub mod crash_log;
pub mod durable_write;
pub mod fsync;
pub mod github_ref;
pub mod memory;
pub mod permissions;
pub mod plan_task;
pub mod preferences;
pub mod preview_shm;
pub mod project_claims;
pub mod project_keys;
pub mod review_hunk;
pub mod session_inbox;
pub mod session_meta;
pub mod subagent_approval;
pub mod subagent_wire;
pub mod tty;
pub mod usage;
pub mod web_preview;

/// Canonical UTF-8 byte-budget truncation that never splits a multi-byte character.
pub fn truncate_utf8(s: &str, max_bytes: usize) -> String {
    if max_bytes == 0 || s.is_empty() {
        return String::new();
    }
    if s.len() <= max_bytes {
        return s.to_string();
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    s[..end].to_string()
}

/// Canonical wall-clock epoch timestamp in milliseconds.
pub fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// Overwrites every byte in `bytes` with zero using volatile writes and a
/// compiler fence so the compiler cannot optimize away secret scrubbing.
pub fn zeroize_bytes(bytes: &mut [u8]) {
    for byte in bytes.iter_mut() {
        // SAFETY: `byte` is a valid, aligned, exclusively borrowed `&mut u8`.
        unsafe {
            core::ptr::write_volatile(byte, 0);
        }
    }
    core::sync::atomic::compiler_fence(core::sync::atomic::Ordering::SeqCst);
}

/// Sends `SIGTERM` (or `SIGKILL` when `force` is true) to the Unix process group `-pid`.
///
/// Rejects `pid <= 1` and values outside `pid_t` range so callers can never
/// accidentally signal their own process group (`0`) or all user processes (`-1`).
#[cfg(unix)]
pub fn kill_process_group(pid: u32, force: bool) -> std::io::Result<()> {
    let pid_t = libc::pid_t::try_from(pid).map_err(|_| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "process group id out of range",
        )
    })?;
    if pid_t <= 1 {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "refusing to signal process group <= 1",
        ));
    }
    let sig = if force { libc::SIGKILL } else { libc::SIGTERM };
    // SAFETY: `pid_t > 1`, so `-pid_t < -1` addresses only process group `pid_t`.
    let rc = unsafe { libc::kill(-pid_t, sig) };
    if rc == 0 {
        Ok(())
    } else {
        Err(std::io::Error::last_os_error())
    }
}

#[cfg(not(unix))]
pub fn kill_process_group(_pid: u32, _force: bool) -> std::io::Result<()> {
    Err(std::io::Error::new(
        std::io::ErrorKind::Unsupported,
        "process groups are not supported on this platform",
    ))
}

/// Returns `true` if a process with `pid` currently exists on this host.
pub fn is_pid_alive(pid: u32) -> bool {
    #[cfg(unix)]
    {
        let Ok(p) = libc::pid_t::try_from(pid) else {
            return false;
        };
        if p <= 0 {
            return false;
        }
        // SAFETY: `libc::kill(p, 0)` checks process existence without sending a signal.
        let rc = unsafe { libc::kill(p, 0) };
        if rc == 0 {
            return true;
        }
        std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
    }
    #[cfg(not(unix))]
    {
        let _ = pid;
        true
    }
}

/// Compares two byte slices in constant time with respect to their contents.
///
/// Returns `false` immediately when lengths differ.
pub fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

/// Rejects any symlink component (ancestor directory or final path) under `root`.
///
/// Stops at the first `NotFound` component so callers can validate creation targets.
pub fn reject_symlinks_under_root(
    root: &std::path::Path,
    validated_rel: &std::path::Path,
) -> Result<(), String> {
    let mut cur = root.to_path_buf();
    for comp in validated_rel.components() {
        cur.push(comp);
        match std::fs::symlink_metadata(&cur) {
            Ok(meta) if meta.file_type().is_symlink() => {
                return Err(format!(
                    "Refusing to traverse or overwrite symlink: {}",
                    cur.display()
                ));
            }
            Ok(_) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => break,
            Err(e) => return Err(e.to_string()),
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn zeroize_bytes_clears_buffer() {
        let mut secret = *b"super-secret-token";
        zeroize_bytes(&mut secret);
        assert!(secret.iter().all(|&b| b == 0));
    }

    #[test]
    fn kill_process_group_rejects_dangerous_pids() {
        assert_eq!(
            kill_process_group(0, false).unwrap_err().kind(),
            std::io::ErrorKind::InvalidInput
        );
        assert_eq!(
            kill_process_group(1, true).unwrap_err().kind(),
            std::io::ErrorKind::InvalidInput
        );
        assert_eq!(
            kill_process_group(u32::MAX, false).unwrap_err().kind(),
            std::io::ErrorKind::InvalidInput
        );
    }

    #[test]
    fn now_ms_is_nonzero_and_truncate_utf8_respects_boundaries() {
        assert!(now_ms() > 0);
        assert_eq!(truncate_utf8("áéíóú", 3), "á");
        assert_eq!(truncate_utf8("abc", 0), "");
        assert_eq!(truncate_utf8("abc", 10), "abc");
    }

    #[test]
    fn is_pid_alive_checks_current_and_invalid_pids() {
        assert!(is_pid_alive(std::process::id()));
        assert!(!is_pid_alive(0));
        assert!(!is_pid_alive(u32::MAX));
    }

    #[test]
    fn constant_time_eq_compares_bytes_and_lengths() {
        assert!(constant_time_eq(b"secret", b"secret"));
        assert!(!constant_time_eq(b"secret", b"secreT"));
        assert!(!constant_time_eq(b"secret", b"short"));
    }

    #[cfg(unix)]
    #[test]
    fn reject_symlinks_under_root_blocks_symlink_and_allows_missing_leaf() {
        let base =
            std::env::temp_dir().join(format!("selt-shared-symlink-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).unwrap();
        let target = base.join("target");
        std::fs::write(&target, b"ok").unwrap();
        let link = base.join("link");
        std::os::unix::fs::symlink(&target, &link).unwrap();

        assert!(reject_symlinks_under_root(&base, std::path::Path::new("target")).is_ok());
        assert!(reject_symlinks_under_root(&base, std::path::Path::new("missing/file.rs")).is_ok());
        assert!(reject_symlinks_under_root(&base, std::path::Path::new("link")).is_err());

        let _ = std::fs::remove_dir_all(&base);
    }
}
