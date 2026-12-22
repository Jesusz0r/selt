//! CLI PATH launcher installer (`v0.1.80:electron/cli-install.ts`).
//!
//! Installs or removes a `selt` symlink (default `~/.local/bin/selt`) pointing
//! at the running `selt` binary without overwriting unrelated user binaries.

use std::fs;
use std::path::{Path, PathBuf};

/// Default user-writable CLI target (`~/.local/bin/selt`).
pub fn default_cli_target_path() -> Option<PathBuf> {
    let home = std::env::var_os("HOME").filter(|h| !h.is_empty())?;
    Some(PathBuf::from(home).join(".local").join("bin").join("selt"))
}

pub fn is_cli_installed(target: &Path, expected_bin: &Path) -> bool {
    let Ok(meta) = fs::symlink_metadata(target) else {
        return false;
    };
    if !meta.file_type().is_symlink() {
        return false;
    }
    fs::read_link(target)
        .map(|link| link == expected_bin)
        .unwrap_or(false)
}

pub fn install_cli_symlink(source_bin: &Path, target: &Path) -> Result<PathBuf, String> {
    if !source_bin.is_file() {
        return Err(format!("CLI binary not found at {}", source_bin.display()));
    }
    if let Some(parent) = target.parent() {
        fs::create_dir_all(parent)
            .map_err(|e| format!("failed to create {}: {e}", parent.display()))?;
    }
    if let Ok(meta) = fs::symlink_metadata(target) {
        if meta.file_type().is_symlink() {
            fs::remove_file(target)
                .map_err(|e| format!("failed to replace symlink {}: {e}", target.display()))?;
        } else {
            return Err(format!(
                "refusing to overwrite non-symlink file at {}",
                target.display()
            ));
        }
    }
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(source_bin, target)
            .map_err(|e| format!("failed to create symlink {}: {e}", target.display()))?;
        Ok(target.to_path_buf())
    }
    #[cfg(not(unix))]
    {
        Err("CLI symlink installation is only supported on Unix platforms".to_string())
    }
}

pub fn uninstall_cli_symlink(target: &Path) -> Result<bool, String> {
    let Ok(meta) = fs::symlink_metadata(target) else {
        return Ok(false);
    };
    if !meta.file_type().is_symlink() {
        return Err(format!(
            "refusing to remove non-symlink file at {}",
            target.display()
        ));
    }
    fs::remove_file(target)
        .map_err(|e| format!("failed to remove symlink {}: {e}", target.display()))?;
    Ok(true)
}

/// Keeps a refreshed `<data_dir>/bin/selt` symlink pointing at `current_exe`
/// so child PTYs can invoke `selt board` / `selt sessions` even when launched
/// from Finder/Dock with a minimal system `PATH`.
pub fn ensure_bundled_cli_bin_dir(data_dir: &Path, current_exe: &Path) -> Option<PathBuf> {
    #[cfg(unix)]
    {
        let bin_dir = data_dir.join("bin");
        let target = bin_dir.join("selt");
        if !is_cli_installed(&target, current_exe) {
            install_cli_symlink(current_exe, &target).ok()?;
        }
        Some(bin_dir)
    }
    #[cfg(not(unix))]
    {
        let _ = (data_dir, current_exe);
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    static SEQ: AtomicU64 = AtomicU64::new(0);

    fn temp_root(label: &str) -> PathBuf {
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let dir =
            std::env::temp_dir().join(format!("selt-cli-inst-{label}-{}-{n}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn installs_checks_protects_regular_files_and_uninstalls_symlink() {
        let root = temp_root("link");
        let bin = root.join("selt-bin");
        fs::write(&bin, "#!/bin/sh\n").unwrap();
        let target = root.join("bin").join("selt");

        assert!(!is_cli_installed(&target, &bin));
        install_cli_symlink(&bin, &target).unwrap();
        assert!(is_cli_installed(&target, &bin));
        // Re-installing is idempotent.
        install_cli_symlink(&bin, &target).unwrap();
        assert!(uninstall_cli_symlink(&target).unwrap());
        assert!(!is_cli_installed(&target, &bin));

        // Refuses to overwrite an unrelated regular file.
        fs::write(&target, "other binary").unwrap();
        assert!(install_cli_symlink(&bin, &target).is_err());
        assert!(uninstall_cli_symlink(&target).is_err());

        let _ = fs::remove_dir_all(&root);
    }

    #[cfg(unix)]
    #[test]
    fn ensure_bundled_cli_bin_dir_creates_and_refreshes_symlink() {
        let root = temp_root("bundled");
        let bin_v1 = root.join("selt-v1");
        let bin_v2 = root.join("selt-v2");
        fs::write(&bin_v1, "#!/bin/sh\n").unwrap();
        fs::write(&bin_v2, "#!/bin/sh\n").unwrap();

        let dir1 = ensure_bundled_cli_bin_dir(&root, &bin_v1).unwrap();
        assert_eq!(dir1, root.join("bin"));
        assert!(is_cli_installed(&dir1.join("selt"), &bin_v1));

        // Idempotent refresh when executable moves/updates.
        let dir2 = ensure_bundled_cli_bin_dir(&root, &bin_v2).unwrap();
        assert_eq!(dir2, dir1);
        assert!(is_cli_installed(&dir2.join("selt"), &bin_v2));

        let _ = fs::remove_dir_all(&root);
    }
}
