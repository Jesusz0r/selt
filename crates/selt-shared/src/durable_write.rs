//! One crash-durable atomic file replace and orphan temp reaper.
//!
//! Sequence: exclusive sibling temp (`<path>.<pid>.<uuid>.tmp`, mode 0o600),
//! write, file sync, drop handle, rename over `path`, parent-directory sync.

use std::fmt;
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};

#[cfg(unix)]
use std::os::unix::fs::OpenOptionsExt;

use uuid::Uuid;

use crate::fsync::sync_parent_dir;

/// Failure during `durable_atomic_write`, indicating whether the rename
/// over the destination already occurred before the error.
#[derive(Debug)]
pub struct DurableAtomicWriteError {
    pub source: io::Error,
    pub renamed: bool,
}

impl fmt::Display for DurableAtomicWriteError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "durable atomic write failed (renamed={}): {}",
            self.renamed, self.source
        )
    }
}

impl std::error::Error for DurableAtomicWriteError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&self.source)
    }
}

fn temp_path_for(path: &Path) -> PathBuf {
    let pid = std::process::id();
    let id = Uuid::new_v4();
    let mut os = path.as_os_str().to_os_string();
    os.push(format!(".{pid}.{id}.tmp"));
    PathBuf::from(os)
}

/// Atomically and durably writes `content` to `path` via an exclusive
/// sibling temp file (`0o600` on Unix), `sync_all`, `rename`, and parent dir fsync.
pub fn durable_atomic_write(path: &Path, content: &[u8]) -> Result<(), DurableAtomicWriteError> {
    atomic_write_impl(path, content, true, true, None)
}

/// Atomically and durably writes `content` to `path`, applying `unix_mode` on the temp file
/// BEFORE rename (avoiding post-rename chmod race/syscall) and optionally deferring parent
/// directory fsync so multi-file transactions can sync each unique parent directory once.
pub fn durable_atomic_write_with_mode(
    path: &Path,
    content: &[u8],
    unix_mode: Option<u32>,
    sync_parent: bool,
) -> Result<(), DurableAtomicWriteError> {
    atomic_write_impl(path, content, true, sync_parent, unix_mode)
}

/// Atomically writes `content` to `path` via an exclusive sibling temp file
/// (`0o600` on Unix) and `rename`, skipping `sync_all` (`F_FULLFSYNC` on macOS)
/// and parent-directory fsync to avoid SSD write amplification on non-critical
/// UI or diagnostic state (e.g. layout prefs, editor drafts, turn traces).
/// Readers never observe partial/torn writes, and writes still survive app
/// crashes via the OS page cache.
pub fn atomic_write_no_sync(path: &Path, content: &[u8]) -> Result<(), DurableAtomicWriteError> {
    atomic_write_impl(path, content, false, false, None)
}

fn atomic_write_impl(
    path: &Path,
    content: &[u8],
    durable_sync: bool,
    sync_parent: bool,
    unix_mode: Option<u32>,
) -> Result<(), DurableAtomicWriteError> {
    let temp = temp_path_for(path);
    let mut renamed = false;

    let result: io::Result<()> = (|| {
        let mut opts = OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        opts.mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC);

        let mut file = opts.open(&temp)?;
        file.write_all(content)?;
        #[cfg(unix)]
        if let Some(mode) = unix_mode {
            use std::os::unix::fs::PermissionsExt as _;
            // Strip special bits (SUID/SGID/sticky) so content rewrites never re-arm
            // setuid/setgid or fail with EPERM in cross-group directories.
            file.set_permissions(fs::Permissions::from_mode(mode & 0o777))?;
        }
        #[cfg(not(unix))]
        let _ = unix_mode;
        if durable_sync {
            file.sync_all()?;
        }
        drop(file);

        fs::rename(&temp, path)?;
        renamed = true;
        if durable_sync && sync_parent {
            sync_parent_dir(path)?;
        }
        Ok(())
    })();

    if let Err(err) = result {
        if !renamed {
            let _ = fs::remove_file(&temp);
        }
        return Err(DurableAtomicWriteError {
            source: err,
            renamed,
        });
    }
    Ok(())
}

fn is_valid_uuid_str(s: &str) -> bool {
    Uuid::parse_str(s).is_ok() && s.len() == 36
}

#[cfg(unix)]
fn is_process_dead(pid: u32) -> bool {
    let Ok(pid_t) = libc::pid_t::try_from(pid) else {
        return false;
    };
    if pid_t <= 0 {
        return false;
    }
    // Safety: `kill(pid, 0)` only checks process existence without delivering a signal.
    let rc = unsafe { libc::kill(pid_t, 0) };
    if rc == 0 {
        return false;
    }
    io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH)
}

#[cfg(not(unix))]
fn is_process_dead(_pid: u32) -> bool {
    false
}

/// Best-effort reaper for crash litter: sibling `<base>.<pid>.<uuid>.tmp`
/// files whose pid tag is no longer alive.
pub fn reap_write_temps(path: &Path) {
    let Some(dir) = path.parent() else {
        return;
    };
    let dir = if dir.as_os_str().is_empty() {
        Path::new(".")
    } else {
        dir
    };
    let Some(base) = path.file_name().and_then(|s| s.to_str()) else {
        return;
    };
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };

    let prefix = format!("{base}.");
    let suffix = ".tmp";
    let self_pid = std::process::id();

    for entry in entries.flatten() {
        let file_name = entry.file_name();
        let Some(name) = file_name.to_str() else {
            continue;
        };
        if !name.starts_with(&prefix) || !name.ends_with(suffix) {
            continue;
        }
        let middle = &name[prefix.len()..name.len() - suffix.len()];
        let Some((pid_str, uuid_str)) = middle.split_once('.') else {
            continue;
        };
        let Ok(pid) = pid_str.parse::<u32>() else {
            continue;
        };
        if pid == 0 || pid == self_pid || !is_valid_uuid_str(uuid_str) {
            continue;
        }
        if is_process_dead(pid) {
            let _ = fs::remove_file(entry.path());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(unix)]
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn durable_atomic_write_replaces_content_with_0600_mode() {
        let dir = std::env::temp_dir().join(format!("selt-dw-{}", Uuid::new_v4()));
        fs::create_dir_all(&dir).unwrap();
        let target = dir.join("prefs.json");

        durable_atomic_write(&target, br#"{"v":1}"#).unwrap();
        durable_atomic_write(&target, br#"{"v":2}"#).unwrap();

        assert_eq!(fs::read_to_string(&target).unwrap(), r#"{"v":2}"#);
        #[cfg(unix)]
        {
            let mode = fs::metadata(&target).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }

        let leftovers: Vec<_> = fs::read_dir(&dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().ends_with(".tmp"))
            .collect();
        assert!(leftovers.is_empty());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn reap_write_temps_removes_dead_pid_but_keeps_live_self_and_user_files() {
        let dir = std::env::temp_dir().join(format!("selt-reap-{}", Uuid::new_v4()));
        fs::create_dir_all(&dir).unwrap();
        let target = dir.join("state.json");
        fs::write(&target, b"{}").unwrap();

        let self_pid = std::process::id();
        let live_tmp = dir.join(format!("state.json.{self_pid}.{}.tmp", Uuid::new_v4()));
        let dead_tmp = dir.join(format!("state.json.9999999.{}.tmp", Uuid::new_v4()));
        let user_tmp = dir.join("state.json.backup.tmp");

        fs::write(&live_tmp, b"live").unwrap();
        fs::write(&dead_tmp, b"dead").unwrap();
        fs::write(&user_tmp, b"user").unwrap();

        reap_write_temps(&target);

        assert!(live_tmp.exists(), "own pid temp must stay");
        assert!(user_tmp.exists(), "non-matching temp must stay");
        assert!(!dead_tmp.exists(), "dead pid temp must be reaped");

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn atomic_write_no_sync_replaces_content_with_0600_mode() {
        let dir = std::env::temp_dir().join(format!("selt-awns-{}", Uuid::new_v4()));
        fs::create_dir_all(&dir).unwrap();
        let target = dir.join("layout.json");

        atomic_write_no_sync(&target, br#"{"split":0.5}"#).unwrap();
        atomic_write_no_sync(&target, br#"{"split":0.6}"#).unwrap();

        assert_eq!(fs::read_to_string(&target).unwrap(), r#"{"split":0.6}"#);
        #[cfg(unix)]
        {
            let mode = fs::metadata(&target).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }
        let leftovers: Vec<_> = fs::read_dir(&dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().ends_with(".tmp"))
            .collect();
        assert!(leftovers.is_empty());

        let _ = fs::remove_dir_all(&dir);
    }
}
