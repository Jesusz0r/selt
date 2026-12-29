//! Canonical wire contract and read-only inspector loaders for background
//! shell commands (`bash(background=true)`) spawned by `selt-agent` sessions.
//!
//! Stored under `<events_dir>/bg-jobs/<terminal_id>/<job_id>.{json,log,stop}`
//! inside private `0o700` directories with `0o600` files so both the `selt-agent`
//! TUI and the Desktop UI can list, tail live output (redacted at the UI boundary),
//! and stop individual background commands without raw-PID races.

use std::collections::BTreeSet;
use std::fs::{self, DirBuilder, OpenOptions};
use std::io::{ErrorKind, Read as _, Seek as _, SeekFrom};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::durable_write::atomic_write_no_sync;
use crate::subagent_wire::{is_valid_run_id, is_valid_terminal_id, open_regular_readonly_nofollow};
use crate::{is_pid_alive, is_process_group_alive, truncate_utf8};

pub const BG_JOB_VERSION: u32 = 1;
pub const MAX_BG_JOBS_LIST: usize = 64;
pub const MAX_BG_JOB_COMMAND_CHARS: usize = 4_000;
pub const MAX_BG_JOB_MANIFEST_BYTES: usize = 32 * 1024;
/// Rolling cap on each background command's log file so noisy dev servers cannot fill disk.
pub const MAX_BG_JOB_LOG_BYTES: usize = 2 * 1024 * 1024;
pub const BG_JOB_SUMMARY_TAIL_BYTES: usize = 4 * 1024;
pub const BG_JOB_DETAIL_TAIL_BYTES: usize = 64 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BgJobStatus {
    Running,
    Exited,
    Stopped,
}

impl BgJobStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Running => "running",
            Self::Exited => "exited",
            Self::Stopped => "stopped",
        }
    }

    pub fn is_active(self) -> bool {
        matches!(self, Self::Running)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BgJobManifest {
    pub version: u32,
    pub job_id: String,
    pub terminal_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run_id: Option<String>,
    pub owner_pid: u32,
    pub pid: u32,
    pub pgid: u32,
    pub command: String,
    pub cwd: String,
    pub started_at: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ended_at: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i32>,
    pub status: BgJobStatus,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BgJobSummary {
    pub manifest: BgJobManifest,
    pub latest_output: Option<String>,
    pub log_bytes: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BgJobDetail {
    pub summary: BgJobSummary,
    pub output: String,
    pub truncated: bool,
    pub log_path: Option<String>,
}

pub fn is_valid_bg_job_id(s: &str) -> bool {
    let Some(digits) = s.strip_prefix("bgcmd-") else {
        return false;
    };
    !digits.is_empty() && digits.len() <= 10 && digits.bytes().all(|b| b.is_ascii_digit())
}

pub fn bg_job_number(job_id: &str) -> u64 {
    job_id
        .strip_prefix("bgcmd-")
        .and_then(|d| d.parse::<u64>().ok())
        .unwrap_or(0)
}

pub fn bg_jobs_root_dir(events_dir: &Path) -> PathBuf {
    events_dir.join("bg-jobs")
}

pub fn bg_jobs_terminal_dir(events_dir: &Path, terminal_id: &str) -> Option<PathBuf> {
    is_valid_terminal_id(terminal_id).then(|| bg_jobs_root_dir(events_dir).join(terminal_id))
}

pub fn bg_job_manifest_path(events_dir: &Path, terminal_id: &str, job_id: &str) -> Option<PathBuf> {
    if !is_valid_bg_job_id(job_id) {
        return None;
    }
    Some(bg_jobs_terminal_dir(events_dir, terminal_id)?.join(format!("{job_id}.json")))
}

pub fn bg_job_log_path(events_dir: &Path, terminal_id: &str, job_id: &str) -> Option<PathBuf> {
    if !is_valid_bg_job_id(job_id) {
        return None;
    }
    Some(bg_jobs_terminal_dir(events_dir, terminal_id)?.join(format!("{job_id}.log")))
}

pub fn bg_job_stop_path(events_dir: &Path, terminal_id: &str, job_id: &str) -> Option<PathBuf> {
    if !is_valid_bg_job_id(job_id) {
        return None;
    }
    Some(bg_jobs_terminal_dir(events_dir, terminal_id)?.join(format!("{job_id}.stop")))
}

fn is_non_symlink_dir(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok_and(|m| m.file_type().is_dir() && !m.file_type().is_symlink())
}

fn ensure_private_dir(dir: &Path) -> Result<(), String> {
    match fs::symlink_metadata(dir) {
        Ok(meta) => {
            if meta.file_type().is_dir() && !meta.file_type().is_symlink() {
                return Ok(());
            }
            return Err("background jobs path is not a regular directory".to_string());
        }
        Err(e) if e.kind() == ErrorKind::NotFound => {}
        Err(e) => return Err(format!("failed to inspect background jobs dir: {e}")),
    }
    #[cfg_attr(not(unix), allow(unused_mut))]
    let mut builder = DirBuilder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt as _;
        builder.mode(0o700);
    }
    match builder.create(dir) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == ErrorKind::AlreadyExists => {
            if is_non_symlink_dir(dir) {
                Ok(())
            } else {
                Err("background jobs path is not a regular directory".to_string())
            }
        }
        Err(e) => Err(format!("failed to create background jobs dir: {e}")),
    }
}

pub fn ensure_private_bg_jobs_dir(events_dir: &Path, terminal_id: &str) -> Result<PathBuf, String> {
    let term_dir = bg_jobs_terminal_dir(events_dir, terminal_id)
        .ok_or_else(|| "invalid terminal id".to_string())?;
    fs::create_dir_all(events_dir)
        .map_err(|e| format!("failed to create events dir for bg jobs: {e}"))?;
    ensure_private_dir(&bg_jobs_root_dir(events_dir))?;
    ensure_private_dir(&term_dir)?;
    Ok(term_dir)
}

fn write_bg_job_manifest_in_dir(term_dir: &Path, manifest: &BgJobManifest) -> Result<(), String> {
    let path = term_dir.join(format!("{}.json", manifest.job_id));
    let mut bounded = manifest.clone();
    bounded.version = BG_JOB_VERSION;
    bounded.command = truncate_utf8(manifest.command.trim(), MAX_BG_JOB_COMMAND_CHARS);
    let bytes = serde_json::to_vec(&bounded).map_err(|e| e.to_string())?;
    if bytes.len() > MAX_BG_JOB_MANIFEST_BYTES {
        return Err("background job manifest exceeds byte cap".to_string());
    }
    atomic_write_no_sync(&path, &bytes).map_err(|e| e.to_string())
}

fn validate_bg_job_manifest_identity(manifest: &BgJobManifest) -> Result<(), String> {
    if !is_valid_terminal_id(&manifest.terminal_id) || !is_valid_bg_job_id(&manifest.job_id) {
        return Err("invalid background job identity".to_string());
    }
    if let Some(ref run_id) = manifest.run_id
        && !is_valid_run_id(run_id)
    {
        return Err("invalid background job run id".to_string());
    }
    Ok(())
}

pub fn write_bg_job_manifest(events_dir: &Path, manifest: &BgJobManifest) -> Result<(), String> {
    validate_bg_job_manifest_identity(manifest)?;
    let term_dir = ensure_private_bg_jobs_dir(events_dir, &manifest.terminal_id)?;
    write_bg_job_manifest_in_dir(&term_dir, manifest)
}

/// Update an existing terminal's background job manifest ONLY if its private
/// `bg-jobs/<terminal_id>/` directory still exists. Used when transitioning to a
/// terminal status (`Exited`/`Stopped`) so tab-close cleanup cannot be undone by
/// a dying agent re-creating a deleted directory.
pub fn update_bg_job_manifest_if_present(
    events_dir: &Path,
    manifest: &BgJobManifest,
) -> Result<(), String> {
    validate_bg_job_manifest_identity(manifest)?;
    let Some(term_dir) = bg_jobs_terminal_dir(events_dir, &manifest.terminal_id) else {
        return Err("invalid terminal id".to_string());
    };
    if !is_non_symlink_dir(&bg_jobs_root_dir(events_dir)) || !is_non_symlink_dir(&term_dir) {
        return Ok(());
    }
    write_bg_job_manifest_in_dir(&term_dir, manifest)
}

/// Write a stop marker (`<job_id>.stop`) requesting that the owning `selt-agent`
/// gracefully terminate (`SIGTERM` -> `SIGKILL`) and reap the background job.
///
/// Returns `false` if the manifest is missing, already finished, or its owning
/// `selt-agent` (`owner_pid`) is no longer alive to observe the stop marker.
pub fn request_bg_job_stop(events_dir: &Path, terminal_id: &str, job_id: &str) -> bool {
    let Some(term_dir) = bg_jobs_terminal_dir(events_dir, terminal_id) else {
        return false;
    };
    if !is_non_symlink_dir(&bg_jobs_root_dir(events_dir)) || !is_non_symlink_dir(&term_dir) {
        return false;
    }
    let Some(manifest_path) = bg_job_manifest_path(events_dir, terminal_id, job_id) else {
        return false;
    };
    let Ok(manifest) = read_manifest_file(&manifest_path, terminal_id, job_id) else {
        return false;
    };
    if !manifest.status.is_active() || !is_pid_alive(manifest.owner_pid) {
        return false;
    }
    let Some(stop_path) = bg_job_stop_path(events_dir, terminal_id, job_id) else {
        return false;
    };
    let mut opts = OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        opts.mode(0o600);
        opts.custom_flags(libc::O_NOFOLLOW);
    }
    match opts.open(&stop_path) {
        Ok(_) => true,
        Err(e) if e.kind() == ErrorKind::AlreadyExists => fs::symlink_metadata(&stop_path)
            .is_ok_and(|m| m.file_type().is_file() && !m.file_type().is_symlink()),
        Err(_) => false,
    }
}

pub fn bg_job_stop_requested(events_dir: &Path, terminal_id: &str, job_id: &str) -> bool {
    bg_job_stop_path(events_dir, terminal_id, job_id).is_some_and(|p| {
        fs::symlink_metadata(p)
            .is_ok_and(|m| m.file_type().is_file() && !m.file_type().is_symlink())
    })
}

pub fn read_bg_log_tail(path: &Path, max_bytes: usize) -> (String, bool, u64) {
    let Ok(mut file) = open_regular_readonly_nofollow(path) else {
        return (String::new(), false, 0);
    };
    let Ok(meta) = file.metadata() else {
        return (String::new(), false, 0);
    };
    let total_len = meta.len();
    if total_len == 0 || max_bytes == 0 {
        return (String::new(), total_len > 0, total_len);
    }
    let max_u64 = max_bytes as u64;
    let mut truncated = total_len > max_u64;
    if truncated {
        let start = total_len - max_u64;
        if file.seek(SeekFrom::Start(start)).is_err() {
            return (String::new(), true, total_len);
        }
    }
    let mut buf = Vec::new();
    let read_cap = max_u64.saturating_add(64 * 1024);
    if file.take(read_cap).read_to_end(&mut buf).is_err() {
        return (String::new(), truncated, total_len);
    }
    if buf.len() > max_bytes {
        let drop_n = buf.len() - max_bytes;
        buf.drain(..drop_n);
        truncated = true;
    }
    if truncated {
        if let Some(nl) = buf.iter().position(|&b| b == b'\n') {
            buf.drain(..=nl);
        } else {
            // Skip up to 3 leading UTF-8 continuation bytes if the tail has no newline.
            let mut skip = 0usize;
            while skip < 3 && skip < buf.len() && (buf[skip] & 0b1100_0000) == 0b1000_0000 {
                skip += 1;
            }
            if skip > 0 {
                buf.drain(..skip);
            }
        }
    }
    (
        String::from_utf8_lossy(&buf).into_owned(),
        truncated,
        total_len,
    )
}

pub fn last_non_empty_line_excerpt(raw: &str, max_chars: usize) -> Option<String> {
    let line = raw.lines().rev().map(str::trim).find(|s| !s.is_empty())?;
    let collapsed: String = line.split_whitespace().collect::<Vec<_>>().join(" ");
    if collapsed.is_empty() {
        return None;
    }
    let mut out: String = collapsed.chars().take(max_chars).collect();
    if collapsed.chars().count() > max_chars {
        out.push('…');
    }
    Some(out)
}

fn read_manifest_file(
    path: &Path,
    expected_tid: &str,
    expected_job_id: &str,
) -> Result<BgJobManifest, String> {
    let file = open_regular_readonly_nofollow(path)
        .map_err(|_| "background job manifest is unreadable".to_string())?;
    let meta = file
        .metadata()
        .map_err(|_| "background job manifest is unreadable".to_string())?;
    if meta.len() > MAX_BG_JOB_MANIFEST_BYTES as u64 {
        return Err("background job manifest exceeds byte cap".to_string());
    }
    let mut buf = Vec::new();
    file.take((MAX_BG_JOB_MANIFEST_BYTES as u64).saturating_add(1))
        .read_to_end(&mut buf)
        .map_err(|_| "background job manifest read failed".to_string())?;
    if buf.len() > MAX_BG_JOB_MANIFEST_BYTES {
        return Err("background job manifest exceeds byte cap".to_string());
    }
    let mut manifest: BgJobManifest = serde_json::from_slice(&buf)
        .map_err(|_| "background job manifest is malformed".to_string())?;
    if manifest.version != BG_JOB_VERSION
        || manifest.terminal_id != expected_tid
        || manifest.job_id != expected_job_id
    {
        return Err("background job manifest identity mismatch".to_string());
    }
    if let Some(ref run_id) = manifest.run_id
        && !is_valid_run_id(run_id)
    {
        manifest.run_id = None;
    }
    // Self-healing liveness check: if both owner agent and job PGID are dead after a crash,
    // never leave a stale ghost `Running` entry in the inspector.
    if manifest.status == BgJobStatus::Running
        && !is_pid_alive(manifest.owner_pid)
        && !is_process_group_alive(manifest.pgid)
    {
        manifest.status = BgJobStatus::Exited;
    }
    Ok(manifest)
}

/// List background `bash(background=true)` jobs under `events_dir/bg-jobs/`, optionally
/// scoped to `allowed_tids`. When `allowed_tids` is `Some(set)` and `set` is empty, returns
/// an empty list so projects with zero open terminals never inherit another project's jobs.
pub fn list_bg_jobs_for_terminals(
    events_dir: &Path,
    allowed_tids: Option<&BTreeSet<String>>,
) -> Vec<BgJobSummary> {
    if let Some(allowed) = allowed_tids
        && allowed.is_empty()
    {
        return Vec::new();
    }
    let root = bg_jobs_root_dir(events_dir);
    if !is_non_symlink_dir(&root) {
        return Vec::new();
    }
    let tids: Vec<String> = match allowed_tids {
        Some(allowed) => allowed
            .iter()
            .filter(|tid| is_valid_terminal_id(tid))
            .cloned()
            .collect(),
        None => {
            let Ok(entries) = fs::read_dir(&root) else {
                return Vec::new();
            };
            entries
                .flatten()
                .filter_map(|entry| {
                    let name = entry.file_name().to_str()?.to_string();
                    (is_valid_terminal_id(&name) && is_non_symlink_dir(&entry.path()))
                        .then_some(name)
                })
                .collect()
        }
    };

    let mut out = Vec::new();
    for tid in tids {
        let term_dir = root.join(&tid);
        if !is_non_symlink_dir(&term_dir) {
            continue;
        }
        let Ok(entries) = fs::read_dir(&term_dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let name_os = entry.file_name();
            let Some(name) = name_os.to_str() else {
                continue;
            };
            let Some(job_id) = name.strip_suffix(".json") else {
                continue;
            };
            if !is_valid_bg_job_id(job_id) {
                continue;
            }
            let Ok(manifest) = read_manifest_file(&entry.path(), &tid, job_id) else {
                continue;
            };
            let log_path = term_dir.join(format!("{job_id}.log"));
            let (tail, _, log_bytes) = read_bg_log_tail(&log_path, BG_JOB_SUMMARY_TAIL_BYTES);
            let latest_output = last_non_empty_line_excerpt(&tail, 96);
            out.push(BgJobSummary {
                manifest,
                latest_output,
                log_bytes,
            });
        }
    }

    out.sort_by(|a, b| {
        b.manifest
            .status
            .is_active()
            .cmp(&a.manifest.status.is_active())
            .then_with(|| b.manifest.started_at.cmp(&a.manifest.started_at))
            .then_with(|| bg_job_number(&b.manifest.job_id).cmp(&bg_job_number(&a.manifest.job_id)))
            .then_with(|| a.manifest.terminal_id.cmp(&b.manifest.terminal_id))
    });
    out.truncate(MAX_BG_JOBS_LIST);
    out
}

pub fn list_bg_jobs(events_dir: &Path, terminal_id: Option<&str>) -> Vec<BgJobSummary> {
    match terminal_id {
        Some(tid) => {
            if !is_valid_terminal_id(tid) {
                return Vec::new();
            }
            let mut set = BTreeSet::new();
            set.insert(tid.to_string());
            list_bg_jobs_for_terminals(events_dir, Some(&set))
        }
        None => list_bg_jobs_for_terminals(events_dir, None),
    }
}

pub fn load_bg_job_detail(
    events_dir: &Path,
    terminal_id: &str,
    job_id: &str,
) -> Result<BgJobDetail, String> {
    let manifest_path = bg_job_manifest_path(events_dir, terminal_id, job_id)
        .ok_or_else(|| "invalid background job identifier".to_string())?;
    let manifest = read_manifest_file(&manifest_path, terminal_id, job_id)?;
    let log_path = bg_job_log_path(events_dir, terminal_id, job_id);
    let (output, truncated, log_bytes) = log_path
        .as_deref()
        .map(|p| read_bg_log_tail(p, BG_JOB_DETAIL_TAIL_BYTES))
        .unwrap_or_else(|| (String::new(), false, 0));
    let latest_output = last_non_empty_line_excerpt(&output, 96);
    Ok(BgJobDetail {
        summary: BgJobSummary {
            manifest,
            latest_output,
            log_bytes,
        },
        output,
        truncated,
        log_path: log_path.map(|p| p.display().to_string()),
    })
}

pub fn clear_terminal_bg_jobs(events_dir: &Path, terminal_id: &str) {
    let Some(term_dir) = bg_jobs_terminal_dir(events_dir, terminal_id) else {
        return;
    };
    if is_non_symlink_dir(&bg_jobs_root_dir(events_dir)) && is_non_symlink_dir(&term_dir) {
        let _ = fs::remove_dir_all(term_dir);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_manifest(
        tid: &str,
        job_id: &str,
        cmd: &str,
        status: BgJobStatus,
        started_at: u64,
    ) -> BgJobManifest {
        BgJobManifest {
            version: BG_JOB_VERSION,
            job_id: job_id.into(),
            terminal_id: tid.into(),
            run_id: None,
            owner_pid: std::process::id(),
            pid: std::process::id(),
            pgid: std::process::id(),
            command: cmd.into(),
            cwd: "/tmp/demo".into(),
            started_at,
            ended_at: None,
            exit_code: None,
            status,
        }
    }

    #[test]
    fn bg_job_manifest_list_detail_stop_and_cleanup_round_trip() {
        let dir = std::env::temp_dir().join(format!(
            "selt-bg-jobs-test-{}",
            uuid::Uuid::new_v4().simple()
        ));
        fs::create_dir_all(&dir).unwrap();

        let m1 = sample_manifest(
            "term-1",
            "bgcmd-1",
            "npm run dev",
            BgJobStatus::Running,
            100,
        );
        let m2 = sample_manifest("term-1", "bgcmd-2", "cargo watch", BgJobStatus::Exited, 200);
        let m_other = sample_manifest(
            "term-2",
            "bgcmd-1",
            "other server",
            BgJobStatus::Running,
            300,
        );
        write_bg_job_manifest(&dir, &m1).unwrap();
        write_bg_job_manifest(&dir, &m2).unwrap();
        write_bg_job_manifest(&dir, &m_other).unwrap();
        fs::write(
            bg_job_log_path(&dir, "term-1", "bgcmd-1").unwrap(),
            "booting...\nlistening on :3000\n",
        )
        .unwrap();

        let scoped = list_bg_jobs(&dir, Some("term-1"));
        assert_eq!(scoped.len(), 2);
        assert_eq!(scoped[0].manifest.job_id, "bgcmd-1");
        assert_eq!(scoped[0].manifest.status, BgJobStatus::Running);
        assert_eq!(
            scoped[0].latest_output.as_deref(),
            Some("listening on :3000")
        );
        assert_eq!(scoped[1].manifest.job_id, "bgcmd-2");

        let empty = BTreeSet::new();
        assert!(list_bg_jobs_for_terminals(&dir, Some(&empty)).is_empty());

        let detail = load_bg_job_detail(&dir, "term-1", "bgcmd-1").unwrap();
        assert!(detail.output.contains("listening on :3000"));
        assert!(!detail.truncated);

        assert!(!bg_job_stop_requested(&dir, "term-1", "bgcmd-1"));
        assert!(request_bg_job_stop(&dir, "term-1", "bgcmd-1"));
        assert!(bg_job_stop_requested(&dir, "term-1", "bgcmd-1"));

        // Clear only term-1; term-2 stays intact, and updating a deleted dir does not recreate it.
        clear_terminal_bg_jobs(&dir, "term-1");
        assert!(list_bg_jobs(&dir, Some("term-1")).is_empty());
        assert_eq!(list_bg_jobs(&dir, Some("term-2")).len(), 1);
        let mut finished_m1 = m1.clone();
        finished_m1.status = BgJobStatus::Stopped;
        update_bg_job_manifest_if_present(&dir, &finished_m1).unwrap();
        assert!(list_bg_jobs(&dir, Some("term-1")).is_empty());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn read_bg_log_tail_keeps_newest_bytes_on_truncation() {
        let dir = std::env::temp_dir().join(format!(
            "selt-bg-jobs-tail-{}",
            uuid::Uuid::new_v4().simple()
        ));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("bgcmd-1.log");
        fs::write(&path, "old-line-1\nold-line-2\nnewest-line-ok\n").unwrap();
        let (tail, truncated, total_len) = read_bg_log_tail(&path, 20);
        assert!(truncated);
        assert_eq!(total_len, 37);
        assert_eq!(tail, "newest-line-ok\n");
        let _ = fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn dead_owner_and_pgid_self_heal_running_manifest_to_exited() {
        let dir = std::env::temp_dir().join(format!(
            "selt-bg-jobs-stale-{}",
            uuid::Uuid::new_v4().simple()
        ));
        fs::create_dir_all(&dir).unwrap();
        let mut stale =
            sample_manifest("term-1", "bgcmd-1", "dead daemon", BgJobStatus::Running, 50);
        stale.owner_pid = u32::MAX;
        stale.pid = u32::MAX;
        stale.pgid = u32::MAX;
        write_bg_job_manifest(&dir, &stale).unwrap();

        let jobs = list_bg_jobs(&dir, Some("term-1"));
        assert_eq!(jobs.len(), 1);
        assert_eq!(jobs[0].manifest.status, BgJobStatus::Exited);
        assert!(!request_bg_job_stop(&dir, "term-1", "bgcmd-1"));

        let _ = fs::remove_dir_all(&dir);
    }
}
