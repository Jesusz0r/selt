//! Canonical panic/crash report writer for Selt desktop, agent, and browser binaries.
//!
//! Writes private (`0o600`), uniquely named plain-text crash reports into
//! `~/.selt/app/logs` (or `$SELT_CRASH_LOG_DIR`) and rotates old reports so disk
//! usage stays bounded.

use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::SystemTime;

use crate::now_ms;

/// Maximum number of `crash-*.log` files kept in the log directory.
pub const MAX_CRASH_LOGS: usize = 25;

static CRASH_SEQ: AtomicU64 = AtomicU64::new(0);

/// Resolves the canonical crash log directory (`$SELT_CRASH_LOG_DIR` or `~/.selt/app/logs`).
pub fn default_crash_log_dir() -> PathBuf {
    if let Some(raw) = std::env::var_os("SELT_CRASH_LOG_DIR")
        && !raw.is_empty()
    {
        return PathBuf::from(raw);
    }
    let home = std::env::var_os("HOME")
        .filter(|h| !h.is_empty())
        .or_else(|| std::env::var_os("USERPROFILE").filter(|h| !h.is_empty()))
        .map(PathBuf::from);
    match home {
        Some(dir) => dir.join(".selt").join("app").join("logs"),
        None => std::env::temp_dir().join("selt-logs"),
    }
}

fn sanitize_component(component: &str) -> String {
    let cleaned: String = component
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_')
        .collect();
    if cleaned.is_empty() {
        "selt".to_string()
    } else {
        cleaned
    }
}

/// Formats a plain-text crash report with metadata and a captured backtrace.
#[allow(clippy::too_many_arguments)]
pub fn format_crash_report(
    component: &str,
    version: &str,
    pid: u32,
    timestamp_ms: u64,
    thread_name: &str,
    location: Option<&str>,
    message: &str,
    backtrace: &str,
) -> String {
    format!(
        "Selt Crash Report\n\
         component: {component}\n\
         version: {version}\n\
         os: {}/{}\n\
         pid: {pid}\n\
         timestamp_ms: {timestamp_ms}\n\
         thread: {thread_name}\n\
         location: {}\n\
         message: {message}\n\
         \n\
         backtrace:\n\
         {backtrace}\n",
        std::env::consts::OS,
        std::env::consts::ARCH,
        location.unwrap_or("<unknown>"),
    )
}

fn prune_old_crash_logs(dir: &Path, max_keep: usize) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    let mut files: Vec<(SystemTime, String, PathBuf)> = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if !name.starts_with("crash-") || !name.ends_with(".log") {
            continue;
        }
        let Ok(meta) = entry.metadata() else {
            continue;
        };
        if !meta.is_file() {
            continue;
        }
        let mtime = meta.modified().unwrap_or(SystemTime::UNIX_EPOCH);
        files.push((mtime, name.to_string(), path));
    }
    if files.len() <= max_keep {
        return;
    }
    files.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
    let remove_count = files.len() - max_keep;
    for (_, _, path) in files.into_iter().take(remove_count) {
        let _ = fs::remove_file(path);
    }
}

/// Writes `report` to a new private `crash-*.log` file in `dir` and prunes old reports.
pub fn write_crash_report_to_dir(
    dir: &Path,
    component: &str,
    report: &str,
) -> std::io::Result<PathBuf> {
    fs::create_dir_all(dir)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let _ = fs::set_permissions(dir, fs::Permissions::from_mode(0o700));
    }
    let clean_component = sanitize_component(component);
    let pid = std::process::id();
    let seq = CRASH_SEQ.fetch_add(1, Ordering::Relaxed);
    let ts = now_ms();
    let file_name = format!("crash-{clean_component}-{ts:016}-{pid}-{seq:06}.log");
    let path = dir.join(file_name);

    let mut opts = OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        opts.mode(0o600);
    }
    let mut file = opts.open(&path)?;
    file.write_all(report.as_bytes())?;
    file.flush()?;
    drop(file);

    prune_old_crash_logs(dir, MAX_CRASH_LOGS);
    Ok(path)
}

fn panic_payload_message(info: &std::panic::PanicHookInfo<'_>) -> String {
    if let Some(s) = info.payload().downcast_ref::<&str>() {
        (*s).to_string()
    } else if let Some(s) = info.payload().downcast_ref::<String>() {
        s.clone()
    } else {
        "<non-string panic payload>".to_string()
    }
}

/// Installs a panic hook that persists a crash report before chaining to the previous hook.
pub fn install_panic_hook(component: &'static str, version: &'static str) {
    let prev_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let message = panic_payload_message(info);
        let location = info
            .location()
            .map(|l| format!("{}:{}:{}", l.file(), l.line(), l.column()));
        let current = std::thread::current();
        let thread_name = current.name().unwrap_or("<unnamed>").to_string();
        let backtrace = std::backtrace::Backtrace::force_capture().to_string();
        let report = format_crash_report(
            component,
            version,
            std::process::id(),
            now_ms(),
            &thread_name,
            location.as_deref(),
            &message,
            &backtrace,
        );
        if let Ok(path) = write_crash_report_to_dir(&default_crash_log_dir(), component, &report) {
            let mut stderr = std::io::stderr();
            let _ = writeln!(stderr, "selt: crash report written to {}", path.display());
        }
        prev_hook(info);
    }));
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_log_dir(label: &str) -> PathBuf {
        let n = CRASH_SEQ.fetch_add(1, Ordering::Relaxed);
        let dir =
            std::env::temp_dir().join(format!("selt-crash-log-{label}-{}-{n}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn write_crash_report_creates_private_file_with_metadata_and_prunes_oldest() {
        let dir = temp_log_dir("prune");
        let unrelated = dir.join("notes.txt");
        fs::write(&unrelated, "keep me").unwrap();

        let mut first_path = None;
        let mut last_path = None;
        for i in 0..30 {
            let report = format_crash_report(
                "selt",
                "0.3.22",
                42,
                1000 + i,
                "main",
                Some("src/main.rs:10:5"),
                &format!("boom {i}"),
                "stack trace",
            );
            let written = write_crash_report_to_dir(&dir, "selt", &report).unwrap();
            if i == 0 {
                first_path = Some(written.clone());
            }
            last_path = Some(written);
        }

        let first_path = first_path.unwrap();
        let last_path = last_path.unwrap();
        let content = fs::read_to_string(&last_path).unwrap();
        assert!(content.contains("Selt Crash Report"));
        assert!(content.contains("component: selt"));
        assert!(content.contains("version: 0.3.22"));
        assert!(content.contains("thread: main"));
        assert!(content.contains("location: src/main.rs:10:5"));
        assert!(content.contains("message: boom 29"));
        assert!(content.contains("stack trace"));

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let mode = fs::metadata(&last_path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }

        let crash_files: Vec<_> = fs::read_dir(&dir)
            .unwrap()
            .flatten()
            .filter_map(|e| {
                let name = e.file_name().to_str()?.to_string();
                (name.starts_with("crash-") && name.ends_with(".log")).then_some(name)
            })
            .collect();
        assert_eq!(crash_files.len(), MAX_CRASH_LOGS);
        assert!(!first_path.exists());
        assert!(last_path.exists());
        assert!(unrelated.exists());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn sanitize_component_strips_path_traversal() {
        let dir = temp_log_dir("sanitize");
        let path = write_crash_report_to_dir(&dir, "../bad/name", "report").unwrap();
        assert_eq!(path.parent(), Some(dir.as_path()));
        let name = path.file_name().and_then(|n| n.to_str()).unwrap();
        assert!(
            name.starts_with("crash-badname-"),
            "unexpected name: {name}"
        );
        assert!(name.ends_with(".log"));

        let _ = fs::remove_dir_all(&dir);
    }
}
