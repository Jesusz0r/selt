//! Native background auto-updater for packaged Selt releases.
//!
//! Checks GitHub Releases (`Jesusz0r/selt`) on startup and every 6 hours,
//! streams the platform archive in the background with mandatory SHA-256
//! verification, stages and verifies the replacement bundle (including macOS
//! Apple-anchored `codesign` + Team ID continuity and Linux symlink-free tar
//! validation), and performs a same-filesystem atomic swap + relaunch after
//! the running app exits cleanly.

use std::fs::{self, File, OpenOptions};
use std::io::{Read as _, Write as _};
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde::Deserialize;
use sha2::{Digest as _, Sha256};
use ureq::Agent;
use url::Url;

pub const DEFAULT_RELEASE_API_URL: &str =
    "https://api.github.com/repos/Jesusz0r/selt/releases/latest";
pub const LINUX_BUNDLE_MARKER: &str = ".selt-bundle";
pub const CHECK_INTERVAL: Duration = Duration::from_secs(6 * 60 * 60);
const STARTUP_CHECK_DELAY: Duration = Duration::from_secs(5);
const METADATA_TIMEOUT: Duration = Duration::from_secs(60);
const DOWNLOAD_CONNECT_TIMEOUT: Duration = Duration::from_secs(30);
const DOWNLOAD_HEADER_TIMEOUT: Duration = Duration::from_secs(60);
const DOWNLOAD_WALL_TIMEOUT: Duration = Duration::from_secs(15 * 60);
const PROGRESS_THROTTLE: Duration = Duration::from_millis(250);
const MAX_METADATA_BYTES: usize = 2 * 1024 * 1024;
const MAX_DOWNLOAD_BYTES: u64 = 1024 * 1024 * 1024; // 1 GiB
const MAX_REDIRECTS: usize = 6;

const ALLOWED_DOWNLOAD_HOSTS: &[&str] = &[
    "api.github.com",
    "github.com",
    "objects.githubusercontent.com",
    "release-assets.githubusercontent.com",
    "github-releases.githubusercontent.com",
];

pub type WakeCallback = Arc<dyn Fn() + Send + Sync>;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AppUpdateErrorPhase {
    Check,
    Stage,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AppUpdateState {
    Disabled,
    Current,
    Checking,
    Available {
        version: String,
    },
    Downloading {
        version: String,
        percent: u8,
    },
    Ready {
        version: String,
    },
    Error {
        phase: AppUpdateErrorPhase,
        message: String,
    },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum InstallTarget {
    MacOsApp { app_bundle: PathBuf },
    LinuxBundle { install_root: PathBuf },
}

impl InstallTarget {
    pub fn target_path(&self) -> &Path {
        match self {
            Self::MacOsApp { app_bundle } => app_bundle,
            Self::LinuxBundle { install_root } => install_root,
        }
    }

    fn relaunch_mode(&self) -> &'static str {
        match self {
            Self::MacOsApp { .. } => "macos",
            Self::LinuxBundle { .. } => "linux",
        }
    }
}

#[derive(Clone, Debug)]
pub struct AppUpdateConfig {
    pub current_version: String,
    pub release_api_url: String,
    pub data_dir: PathBuf,
    pub install_target: Option<InstallTarget>,
    pub target_os: &'static str,
    pub target_arch: &'static str,
    pub allow_insecure_local: bool,
    pub verify_codesign: bool,
    pub relaunch_on_install: bool,
    pub startup_delay: Duration,
}

impl AppUpdateConfig {
    pub fn production(current_version: impl Into<String>, data_dir: PathBuf) -> Self {
        #[cfg(debug_assertions)]
        let (release_api_url, allow_insecure_local) = {
            let override_url = std::env::var("SELT_UPDATE_API_URL")
                .ok()
                .map(|v| v.trim().to_string())
                .filter(|v| !v.is_empty());
            match override_url {
                Some(url) if url != DEFAULT_RELEASE_API_URL => (url, true),
                _ => (DEFAULT_RELEASE_API_URL.to_string(), false),
            }
        };
        #[cfg(not(debug_assertions))]
        let (release_api_url, allow_insecure_local) = (DEFAULT_RELEASE_API_URL.to_string(), false);

        let install_target = detect_current_install_target();
        Self {
            current_version: current_version.into(),
            release_api_url,
            data_dir,
            install_target,
            target_os: std::env::consts::OS,
            target_arch: std::env::consts::ARCH,
            allow_insecure_local,
            verify_codesign: cfg!(target_os = "macos"),
            relaunch_on_install: true,
            startup_delay: STARTUP_CHECK_DELAY,
        }
    }
}

#[derive(Clone, Debug)]
struct StagedUpdate {
    version: String,
    staged_bundle: PathBuf,
    cleanup_dir: PathBuf,
}

struct Inner {
    state: AppUpdateState,
    staged: Option<StagedUpdate>,
    in_flight: bool,
    installing: bool,
    started: bool,
    waker: Option<WakeCallback>,
}

struct InFlightGuard {
    inner: Arc<Mutex<Inner>>,
}

impl Drop for InFlightGuard {
    fn drop(&mut self) {
        if let Ok(mut guard) = self.inner.lock() {
            guard.in_flight = false;
        }
    }
}

pub struct AppUpdateManager {
    config: Arc<AppUpdateConfig>,
    inner: Arc<Mutex<Inner>>,
    dirty: Arc<AtomicBool>,
    stop: Arc<AtomicBool>,
}

impl AppUpdateManager {
    pub fn new(config: AppUpdateConfig) -> Self {
        let initial = if config.install_target.is_some() {
            AppUpdateState::Current
        } else {
            AppUpdateState::Disabled
        };
        Self {
            config: Arc::new(config),
            inner: Arc::new(Mutex::new(Inner {
                state: initial,
                staged: None,
                in_flight: false,
                installing: false,
                started: false,
                waker: None,
            })),
            dirty: Arc::new(AtomicBool::new(false)),
            stop: Arc::new(AtomicBool::new(false)),
        }
    }

    pub fn set_waker(&mut self, waker: WakeCallback) {
        if let Ok(mut guard) = self.inner.lock() {
            guard.waker = Some(waker);
        }
    }

    pub fn state(&self) -> AppUpdateState {
        self.inner
            .lock()
            .map(|g| g.state.clone())
            .unwrap_or(AppUpdateState::Disabled)
    }

    pub fn current_version(&self) -> &str {
        &self.config.current_version
    }

    pub fn is_enabled(&self) -> bool {
        self.config.install_target.is_some()
    }

    /// Returns `Some(new_state)` if the updater state changed since the last poll.
    pub fn poll(&self) -> Option<AppUpdateState> {
        if self.dirty.swap(false, Ordering::AcqRel) {
            Some(self.state())
        } else {
            None
        }
    }

    /// Start initial startup check and periodic 6-hour checks.
    pub fn start(&self) {
        if self.config.install_target.is_none() {
            return;
        }
        {
            let Ok(mut guard) = self.inner.lock() else {
                return;
            };
            if guard.started {
                return;
            }
            guard.started = true;
        }

        let config = Arc::clone(&self.config);
        let inner = Arc::clone(&self.inner);
        let dirty = Arc::clone(&self.dirty);
        let stop = Arc::clone(&self.stop);

        let spawned = std::thread::Builder::new()
            .name("selt-updater-loop".into())
            .spawn(move || {
                if !sleep_interruptible(&stop, config.startup_delay) {
                    return;
                }
                loop {
                    spawn_check_if_idle(
                        Arc::clone(&config),
                        Arc::clone(&inner),
                        Arc::clone(&dirty),
                        Arc::clone(&stop),
                    );
                    if !sleep_interruptible(&stop, CHECK_INTERVAL) {
                        return;
                    }
                }
            });
        if spawned.is_err()
            && let Ok(mut guard) = self.inner.lock()
        {
            guard.started = false;
        }
    }

    /// Trigger an immediate update check in the background.
    /// Returns `Err` only if auto-updates are disabled (unpackaged build).
    pub fn check_now(&self) -> Result<(), String> {
        if self.config.install_target.is_none() {
            return Err("Auto-updates are only available in packaged builds.".to_string());
        }
        spawn_check_if_idle(
            Arc::clone(&self.config),
            Arc::clone(&self.inner),
            Arc::clone(&self.dirty),
            Arc::clone(&self.stop),
        );
        Ok(())
    }

    /// Validate that a staged update is ready and spawn the detached swap helper.
    /// Idempotent against rapid double-clicks: once a helper is spawned, subsequent
    /// calls return `Ok(version)` without spawning a second competing helper.
    pub fn install_and_restart(&self) -> Result<String, String> {
        let Some(target) = self.config.install_target.as_ref() else {
            return Err("Auto-updates are only available in packaged builds.".to_string());
        };
        let staged = {
            let mut guard = self
                .inner
                .lock()
                .map_err(|_| "Updater state unavailable.".to_string())?;
            if guard.installing {
                let ver = guard
                    .staged
                    .as_ref()
                    .map(|s| s.version.clone())
                    .unwrap_or_default();
                return Ok(ver);
            }
            let staged = match &guard.state {
                AppUpdateState::Ready { .. } => guard.staged.clone(),
                AppUpdateState::Available { .. } | AppUpdateState::Downloading { .. } => {
                    return Err("The update is still downloading.".to_string());
                }
                _ => return Err("No update is ready to install.".to_string()),
            }
            .ok_or_else(|| {
                "Staged update files are missing; check for updates again.".to_string()
            })?;
            guard.installing = true;
            staged
        };

        let target_path = target.target_path();
        let prepare_and_spawn = || -> Result<String, String> {
            if !staged.staged_bundle.exists() {
                set_state(
                    &self.inner,
                    &self.dirty,
                    &self.stop,
                    AppUpdateState::Error {
                        phase: AppUpdateErrorPhase::Stage,
                        message: "Staged update files were removed.".to_string(),
                    },
                );
                return Err(
                    "Staged update files were removed; check for updates again.".to_string()
                );
            }

            ensure_writable_install_parent(target_path)?;
            let relaunch_mode = if self.config.relaunch_on_install {
                target.relaunch_mode()
            } else {
                "noop"
            };
            spawn_swap_helper(
                std::process::id(),
                target_path,
                &staged.staged_bundle,
                &staged.cleanup_dir,
                relaunch_mode,
            )?;
            Ok(staged.version.clone())
        };

        let result = prepare_and_spawn();
        if result.is_err()
            && let Ok(mut guard) = self.inner.lock()
        {
            guard.installing = false;
        }
        result
    }
}

impl Drop for AppUpdateManager {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Ok(mut guard) = self.inner.lock() {
            guard.waker = None;
        }
    }
}

fn sleep_interruptible(stop: &AtomicBool, total: Duration) -> bool {
    let deadline = Instant::now() + total;
    while !stop.load(Ordering::Acquire) {
        let now = Instant::now();
        if now >= deadline {
            return true;
        }
        let step = (deadline - now).min(Duration::from_millis(250));
        std::thread::sleep(step);
    }
    false
}

fn set_state(
    inner: &Arc<Mutex<Inner>>,
    dirty: &Arc<AtomicBool>,
    stop: &AtomicBool,
    next: AppUpdateState,
) {
    if stop.load(Ordering::Acquire) {
        return;
    }
    let waker = {
        let Ok(mut guard) = inner.lock() else {
            return;
        };
        if guard.state == next {
            return;
        }
        guard.state = next;
        guard.waker.clone()
    };
    dirty.store(true, Ordering::Release);
    if let Some(wake) = waker {
        wake();
    }
}

fn spawn_check_if_idle(
    config: Arc<AppUpdateConfig>,
    inner: Arc<Mutex<Inner>>,
    dirty: Arc<AtomicBool>,
    stop: Arc<AtomicBool>,
) {
    if stop.load(Ordering::Acquire) {
        return;
    }
    let should_skip = {
        let Ok(mut guard) = inner.lock() else {
            return;
        };
        if guard.in_flight
            || guard.installing
            || matches!(guard.state, AppUpdateState::Ready { .. })
        {
            true
        } else {
            guard.in_flight = true;
            false
        }
    };
    if should_skip {
        return;
    }

    set_state(&inner, &dirty, &stop, AppUpdateState::Checking);
    let inner_for_thread = Arc::clone(&inner);
    let dirty_for_thread = Arc::clone(&dirty);
    let stop_for_thread = Arc::clone(&stop);
    let spawned = std::thread::Builder::new()
        .name("selt-updater-worker".into())
        .spawn(move || {
            let _in_flight_guard = InFlightGuard {
                inner: Arc::clone(&inner_for_thread),
            };
            let result = run_check_and_stage(
                &config,
                &inner_for_thread,
                &dirty_for_thread,
                &stop_for_thread,
            );
            if let Ok(Some(staged)) = &result
                && let Ok(mut guard) = inner_for_thread.lock()
            {
                guard.staged = Some(staged.clone());
            }
            match result {
                Ok(Some(staged)) => {
                    set_state(
                        &inner_for_thread,
                        &dirty_for_thread,
                        &stop_for_thread,
                        AppUpdateState::Ready {
                            version: staged.version,
                        },
                    );
                }
                Ok(None) => {
                    set_state(
                        &inner_for_thread,
                        &dirty_for_thread,
                        &stop_for_thread,
                        AppUpdateState::Current,
                    );
                }
                Err((phase, message)) => {
                    set_state(
                        &inner_for_thread,
                        &dirty_for_thread,
                        &stop_for_thread,
                        AppUpdateState::Error { phase, message },
                    );
                }
            }
        });
    if spawned.is_err() {
        if let Ok(mut guard) = inner.lock() {
            guard.in_flight = false;
        }
        set_state(
            &inner,
            &dirty,
            &stop,
            AppUpdateState::Error {
                phase: AppUpdateErrorPhase::Check,
                message: "Could not start background update check thread.".to_string(),
            },
        );
    }
}

#[derive(Debug, Deserialize)]
struct GithubRelease {
    tag_name: String,
    #[serde(default)]
    draft: bool,
    #[serde(default)]
    prerelease: bool,
    #[serde(default)]
    assets: Vec<GithubAsset>,
}

#[derive(Debug, Deserialize)]
struct GithubAsset {
    name: String,
    browser_download_url: String,
    #[serde(default)]
    size: u64,
    #[serde(default)]
    digest: Option<String>,
}

fn run_check_and_stage(
    config: &AppUpdateConfig,
    inner: &Arc<Mutex<Inner>>,
    dirty: &Arc<AtomicBool>,
    stop: &AtomicBool,
) -> Result<Option<StagedUpdate>, (AppUpdateErrorPhase, String)> {
    if stop.load(Ordering::Acquire) {
        return Ok(None);
    }
    let Some(install_target) = config.install_target.as_ref() else {
        return Ok(None);
    };

    // Serialized inside the single worker thread so reaping never races an active download.
    reap_stale_updates(&config.data_dir, None);

    let release = fetch_latest_release(config).map_err(|e| (AppUpdateErrorPhase::Check, e))?;
    if release.draft || release.prerelease {
        return Ok(None);
    }
    let candidate_version = normalize_version(&release.tag_name).ok_or_else(|| {
        (
            AppUpdateErrorPhase::Check,
            format!("Invalid release version: {}", release.tag_name),
        )
    })?;
    if !is_newer_version(&config.current_version, &candidate_version) {
        return Ok(None);
    }

    let expected_asset_name =
        expected_asset_name(config.target_os, config.target_arch, &candidate_version).ok_or_else(
            || {
                (
                    AppUpdateErrorPhase::Stage,
                    format!(
                        "No packaged update format for {}-{}",
                        config.target_os, config.target_arch
                    ),
                )
            },
        )?;
    let asset = release
        .assets
        .iter()
        .find(|a| a.name == expected_asset_name)
        .ok_or_else(|| {
            (
                AppUpdateErrorPhase::Stage,
                format!("Release v{candidate_version} is missing asset {expected_asset_name}"),
            )
        })?;

    if asset.size > MAX_DOWNLOAD_BYTES {
        return Err((
            AppUpdateErrorPhase::Stage,
            format!("Update asset {expected_asset_name} exceeds maximum allowed size"),
        ));
    }

    // Fail fast before downloading hundreds of megabytes if the install location is read-only.
    ensure_writable_install_parent(install_target.target_path())
        .map_err(|e| (AppUpdateErrorPhase::Stage, e))?;

    set_state(
        inner,
        dirty,
        stop,
        AppUpdateState::Available {
            version: candidate_version.clone(),
        },
    );

    let update_dir = config.data_dir.join("updates").join(&candidate_version);
    if update_dir.exists() {
        let _ = fs::remove_dir_all(&update_dir);
    }
    fs::create_dir_all(&update_dir).map_err(|e| {
        (
            AppUpdateErrorPhase::Stage,
            format!("Could not prepare update directory: {e}"),
        )
    })?;

    let archive_path = update_dir.join(&asset.name);
    let download_result = download_and_verify_asset(
        config,
        asset,
        &archive_path,
        &candidate_version,
        inner,
        dirty,
        stop,
    );
    if let Err(err) = download_result {
        let _ = fs::remove_dir_all(&update_dir);
        return Err((AppUpdateErrorPhase::Stage, err));
    }

    let staged_root = update_dir.join("staged");
    fs::create_dir_all(&staged_root).map_err(|e| {
        (
            AppUpdateErrorPhase::Stage,
            format!("Could not create staging directory: {e}"),
        )
    })?;

    let extract_result = extract_and_verify_bundle(
        config,
        install_target,
        &archive_path,
        &staged_root,
        &candidate_version,
    );
    let _ = fs::remove_file(&archive_path);
    match extract_result {
        Ok(staged_bundle) => {
            reap_stale_updates(&config.data_dir, Some(&candidate_version));
            Ok(Some(StagedUpdate {
                version: candidate_version,
                staged_bundle,
                cleanup_dir: update_dir,
            }))
        }
        Err(err) => {
            let _ = fs::remove_dir_all(&update_dir);
            Err((AppUpdateErrorPhase::Stage, err))
        }
    }
}

fn fetch_latest_release(config: &AppUpdateConfig) -> Result<GithubRelease, String> {
    let initial = validate_update_url(&config.release_api_url, config.allow_insecure_local)?;
    let agent: Agent = Agent::config_builder()
        .http_status_as_error(false)
        .max_redirects(0)
        .timeout_global(Some(METADATA_TIMEOUT))
        .build()
        .new_agent();

    let ua = format!("selt/{}", config.current_version);
    let resp = get_with_checked_redirects(
        &agent,
        initial,
        &ua,
        Some("application/vnd.github+json"),
        config.allow_insecure_local,
    )?;
    let status = resp.status().as_u16();
    let mut reader = resp
        .into_body()
        .into_reader()
        .take((MAX_METADATA_BYTES + 1) as u64);
    let mut raw = Vec::new();
    reader
        .read_to_end(&mut raw)
        .map_err(|e| format!("Failed to read release metadata: {e}"))?;
    if raw.len() > MAX_METADATA_BYTES {
        return Err("Release metadata response too large.".to_string());
    }
    if !(200..300).contains(&status) {
        return Err(format!("HTTP {status}."));
    }
    serde_json::from_slice(&raw).map_err(|e| format!("Invalid release metadata JSON: {e}"))
}

fn download_and_verify_asset(
    config: &AppUpdateConfig,
    asset: &GithubAsset,
    dest_path: &Path,
    version: &str,
    inner: &Arc<Mutex<Inner>>,
    dirty: &Arc<AtomicBool>,
    stop: &AtomicBool,
) -> Result<(), String> {
    let initial = validate_update_url(&asset.browser_download_url, config.allow_insecure_local)?;
    let expected_sha = parse_expected_sha256(asset.digest.as_deref())?;

    let agent: Agent = Agent::config_builder()
        .http_status_as_error(false)
        .max_redirects(0)
        .timeout_connect(Some(DOWNLOAD_CONNECT_TIMEOUT))
        .timeout_recv_response(Some(DOWNLOAD_HEADER_TIMEOUT))
        .timeout_recv_body(Some(DOWNLOAD_WALL_TIMEOUT))
        .build()
        .new_agent();

    let ua = format!("selt/{}", config.current_version);
    let resp = get_with_checked_redirects(
        &agent,
        initial,
        &ua,
        Some("application/octet-stream"),
        config.allow_insecure_local,
    )?;
    let status = resp.status().as_u16();
    if !(200..300).contains(&status) {
        return Err(format!("HTTP {status}."));
    }

    let content_length = resp
        .headers()
        .get("content-length")
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.parse::<u64>().ok())
        .filter(|&n| n > 0)
        .or_else(|| (asset.size > 0).then_some(asset.size));

    if let Some(len) = content_length
        && len > MAX_DOWNLOAD_BYTES
    {
        return Err("Update archive exceeds maximum allowed size.".to_string());
    }

    let part_path = dest_path.with_extension("part");
    let mut out =
        File::create(&part_path).map_err(|e| format!("Could not create download file: {e}"))?;
    let mut reader = resp.into_body().into_reader();
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    let mut downloaded: u64 = 0;
    let started_at = Instant::now();
    let mut last_emit = Instant::now() - PROGRESS_THROTTLE;
    let mut last_percent: Option<u8> = None;

    set_state(
        inner,
        dirty,
        stop,
        AppUpdateState::Downloading {
            version: version.to_string(),
            percent: 0,
        },
    );

    loop {
        if stop.load(Ordering::Acquire) {
            let _ = fs::remove_file(&part_path);
            return Err("Update download cancelled.".to_string());
        }
        if started_at.elapsed() > DOWNLOAD_WALL_TIMEOUT {
            let _ = fs::remove_file(&part_path);
            return Err("Update download timed out.".to_string());
        }
        let n = reader
            .read(&mut buf)
            .map_err(|e| format!("Download interrupted: {e}"))?;
        if n == 0 {
            break;
        }
        downloaded = downloaded.saturating_add(n as u64);
        if downloaded > MAX_DOWNLOAD_BYTES {
            let _ = fs::remove_file(&part_path);
            return Err("Update archive exceeded maximum allowed size.".to_string());
        }
        out.write_all(&buf[..n])
            .map_err(|e| format!("Could not write update archive: {e}"))?;
        hasher.update(&buf[..n]);

        if let Some(total) = content_length {
            let pct = ((downloaded.saturating_mul(100)) / total).min(100) as u8;
            if last_percent != Some(pct) && (pct == 100 || last_emit.elapsed() >= PROGRESS_THROTTLE)
            {
                last_percent = Some(pct);
                last_emit = Instant::now();
                set_state(
                    inner,
                    dirty,
                    stop,
                    AppUpdateState::Downloading {
                        version: version.to_string(),
                        percent: pct,
                    },
                );
            }
        }
    }

    out.flush()
        .map_err(|e| format!("Could not flush update archive: {e}"))?;
    drop(out);

    let actual_sha = hex_lower(&hasher.finalize());
    if actual_sha != expected_sha {
        let _ = fs::remove_file(&part_path);
        return Err("Downloaded update failed SHA-256 integrity check.".to_string());
    }

    fs::rename(&part_path, dest_path)
        .map_err(|e| format!("Could not finalize downloaded archive: {e}"))?;
    Ok(())
}

fn get_with_checked_redirects(
    agent: &Agent,
    mut url: Url,
    user_agent: &str,
    accept: Option<&str>,
    allow_insecure_local: bool,
) -> Result<ureq::http::Response<ureq::Body>, String> {
    for hop in 0..=MAX_REDIRECTS {
        let prev_https = url.scheme() == "https";
        let mut req = agent.get(url.as_str()).header("User-Agent", user_agent);
        if let Some(acc) = accept {
            req = req.header("Accept", acc);
        }
        let resp = req
            .call()
            .map_err(|e| format!("Update network request failed: {e}"))?;
        let status = resp.status().as_u16();
        if matches!(status, 301 | 302 | 303 | 307 | 308) {
            let loc = resp
                .headers()
                .get("location")
                .and_then(|v| v.to_str().ok())
                .ok_or_else(|| "Update redirect missing Location header.".to_string())?;
            if hop >= MAX_REDIRECTS {
                return Err("Too many redirects while fetching update.".to_string());
            }
            let joined = url
                .join(loc)
                .map_err(|_| "Update redirect URL is invalid.".to_string())?;
            let next = validate_update_url(joined.as_str(), allow_insecure_local)?;
            if prev_https && next.scheme() != "https" {
                return Err("Update redirect attempted HTTPS downgrade.".to_string());
            }
            url = next;
            continue;
        }
        return Ok(resp);
    }
    Err("Too many redirects while fetching update.".to_string())
}

fn extract_and_verify_bundle(
    config: &AppUpdateConfig,
    install_target: &InstallTarget,
    archive_path: &Path,
    staged_root: &Path,
    version: &str,
) -> Result<PathBuf, String> {
    match install_target {
        InstallTarget::MacOsApp { app_bundle } => {
            let output = Command::new("/usr/bin/ditto")
                .arg("-x")
                .arg("-k")
                .arg(archive_path)
                .arg(staged_root)
                .output()
                .map_err(|e| format!("Failed to extract macOS update archive: {e}"))?;
            if !output.status.success() {
                return Err(format!(
                    "Failed to extract macOS update archive: {}",
                    String::from_utf8_lossy(&output.stderr).trim()
                ));
            }
            let staged_app = staged_root.join("Selt.app");
            let app_meta = fs::symlink_metadata(&staged_app)
                .map_err(|_| "Extracted update is missing Selt.app.".to_string())?;
            if app_meta.file_type().is_symlink() || !app_meta.is_dir() {
                return Err("Extracted Selt.app must be a real bundle directory.".to_string());
            }
            let bin_path = staged_app.join("Contents/MacOS/selt");
            let bin_meta = fs::symlink_metadata(&bin_path)
                .map_err(|_| "Extracted update is missing Selt.app binary.".to_string())?;
            if bin_meta.file_type().is_symlink() || !bin_meta.is_file() {
                return Err("Extracted Selt.app binary must be a regular file.".to_string());
            }
            verify_symlinks_contained(&staged_app)?;
            if config.verify_codesign {
                verify_macos_codesign(app_bundle, &staged_app)?;
            }
            Ok(staged_app)
        }
        InstallTarget::LinuxBundle { .. } => {
            validate_tar_entries(archive_path)?;
            let output = Command::new("tar")
                .arg("-xzf")
                .arg(archive_path)
                .arg("-C")
                .arg(staged_root)
                .arg("--no-same-owner")
                .arg("--no-same-permissions")
                .output()
                .map_err(|e| format!("Failed to extract Linux update archive: {e}"))?;
            if !output.status.success() {
                return Err(format!(
                    "Failed to extract Linux update archive: {}",
                    String::from_utf8_lossy(&output.stderr).trim()
                ));
            }
            verify_no_symlinks_recursive(staged_root)?;
            let expected_dir = staged_root.join(format!(
                "Selt-{version}-linux-{}",
                linux_arch_tag(config.target_arch).unwrap_or(config.target_arch)
            ));
            let staged_dir = if is_real_file(&expected_dir.join("bin/selt")) {
                expected_dir
            } else {
                find_staged_linux_root(staged_root).ok_or_else(|| {
                    "Extracted Linux update is missing bin/selt executable.".to_string()
                })?
            };
            if !is_real_dir(&staged_dir) || !is_real_file(&staged_dir.join("bin/selt")) {
                return Err("Extracted Linux bundle structure is invalid.".to_string());
            }
            Ok(staged_dir)
        }
    }
}

fn is_real_dir(path: &Path) -> bool {
    fs::symlink_metadata(path)
        .map(|m| !m.file_type().is_symlink() && m.is_dir())
        .unwrap_or(false)
}

fn is_real_file(path: &Path) -> bool {
    fs::symlink_metadata(path)
        .map(|m| !m.file_type().is_symlink() && m.is_file())
        .unwrap_or(false)
}

fn verify_no_symlinks_recursive(root: &Path) -> Result<(), String> {
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let entries = fs::read_dir(&dir)
            .map_err(|e| format!("Failed to inspect extracted update files: {e}"))?;
        for entry in entries {
            let entry = entry.map_err(|e| format!("Failed to inspect extracted entry: {e}"))?;
            let path = entry.path();
            let meta = fs::symlink_metadata(&path)
                .map_err(|e| format!("Failed to stat extracted entry: {e}"))?;
            let ft = meta.file_type();
            if ft.is_symlink() {
                return Err(format!(
                    "Unexpected symlink in Linux update archive: {}",
                    path.display()
                ));
            }
            if ft.is_dir() {
                stack.push(path);
            } else if !ft.is_file() {
                return Err(format!(
                    "Unexpected special file in Linux update archive: {}",
                    path.display()
                ));
            }
        }
    }
    Ok(())
}

/// macOS `.app` bundles contain legitimate internal framework symlinks (e.g.
/// `Versions/Current -> A`); allow relative symlinks that stay strictly inside
/// `bundle_root`, and reject absolute or escaping symlinks.
fn verify_symlinks_contained(bundle_root: &Path) -> Result<(), String> {
    let canonical_root = fs::canonicalize(bundle_root)
        .map_err(|e| format!("Failed to canonicalize staged bundle: {e}"))?;
    let mut stack = vec![bundle_root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let entries =
            fs::read_dir(&dir).map_err(|e| format!("Failed to inspect staged bundle: {e}"))?;
        for entry in entries {
            let entry = entry.map_err(|e| format!("Failed to inspect bundle entry: {e}"))?;
            let path = entry.path();
            let meta = fs::symlink_metadata(&path)
                .map_err(|e| format!("Failed to stat bundle entry: {e}"))?;
            let ft = meta.file_type();
            if ft.is_symlink() {
                let target = fs::read_link(&path)
                    .map_err(|e| format!("Failed to read bundle symlink: {e}"))?;
                if target.is_absolute() {
                    return Err(format!(
                        "Absolute symlink is not allowed in update bundle: {}",
                        path.display()
                    ));
                }
                let parent = path.parent().unwrap_or(bundle_root);
                let joined = parent.join(&target);
                let resolved = fs::canonicalize(&joined).map_err(|_| {
                    format!(
                        "Dangling or invalid symlink in update bundle: {}",
                        path.display()
                    )
                })?;
                if !resolved.starts_with(&canonical_root) {
                    return Err(format!(
                        "Escaping symlink in update bundle: {}",
                        path.display()
                    ));
                }
            } else if ft.is_dir() {
                stack.push(path);
            }
        }
    }
    Ok(())
}

fn validate_tar_entries(archive_path: &Path) -> Result<(), String> {
    let list = Command::new("tar")
        .arg("-tvzf")
        .arg(archive_path)
        .output()
        .map_err(|e| format!("Failed to inspect Linux update archive: {e}"))?;
    if !list.status.success() {
        return Err("Update archive is not a valid gzip tarball.".to_string());
    }
    let stdout = String::from_utf8_lossy(&list.stdout);
    for raw_line in stdout.lines() {
        let line = raw_line.trim();
        if line.is_empty() {
            continue;
        }
        let first = line.as_bytes()[0];
        if first != b'-' && first != b'd' {
            return Err(format!(
                "Disallowed entry type in Linux update archive: {line}"
            ));
        }
        // `tar -tvzf` prints mode, links/owner, size, date/time, then entry name.
        // Reject any ` -> ` symlink/hardlink notation or `..` / leading `/` path.
        if line.contains(" -> ") || line.contains(" link to ") {
            return Err(format!(
                "Link entry is not allowed in update archive: {line}"
            ));
        }
    }

    // Also inspect exact raw entry paths with `tar -tzf` (handles spaces in filenames cleanly).
    let names = Command::new("tar")
        .arg("-tzf")
        .arg(archive_path)
        .output()
        .map_err(|e| format!("Failed to list Linux update archive paths: {e}"))?;
    if !names.status.success() {
        return Err("Update archive is not a valid gzip tarball.".to_string());
    }
    let names_stdout = String::from_utf8_lossy(&names.stdout);
    for raw_line in names_stdout.lines() {
        let entry = raw_line.trim();
        if entry.is_empty() {
            continue;
        }
        let path = Path::new(entry);
        if path.is_absolute()
            || path
                .components()
                .any(|c| matches!(c, Component::ParentDir | Component::RootDir))
        {
            return Err(format!("Unsafe path in update archive: {entry}"));
        }
    }
    Ok(())
}

fn find_staged_linux_root(staged_root: &Path) -> Option<PathBuf> {
    if is_real_file(&staged_root.join("bin/selt")) {
        return Some(staged_root.to_path_buf());
    }
    let entries = fs::read_dir(staged_root).ok()?;
    for entry in entries.flatten() {
        let path = entry.path();
        if is_real_dir(&path) && is_real_file(&path.join("bin/selt")) {
            return Some(path);
        }
    }
    None
}

fn macos_codesign_requirement(team_id: &str) -> String {
    // Prefix with `=` so `codesign -R` / `csreq -r` parses the requirement inline
    // instead of treating it as a filesystem path.
    // `1.2.840.113635.100.6.2.6` = Apple Developer ID Certification Authority;
    // `1.2.840.113635.100.6.1.13` = Developer ID Application leaf marker.
    format!(
        "=anchor apple generic and identifier \"com.selt.app\" and certificate leaf[subject.OU] = \"{team_id}\" and certificate 1[field.1.2.840.113635.100.6.2.6] /* exists */ and certificate leaf[field.1.2.840.113635.100.6.1.13] /* exists */"
    )
}

fn verify_macos_codesign(current_app: &Path, staged_app: &Path) -> Result<(), String> {
    let current_info = read_codesign_identity(current_app)?;
    let curr_team = current_info.team_id.ok_or_else(|| {
        "Installed Selt.app does not have a Developer ID Team Identifier; update manually."
            .to_string()
    })?;
    if !curr_team.bytes().all(|b| b.is_ascii_alphanumeric()) {
        return Err("Installed Selt.app has an invalid Team Identifier.".to_string());
    }

    let requirement = macos_codesign_requirement(&curr_team);

    let verify = Command::new("/usr/bin/codesign")
        .arg("--verify")
        .arg("--deep")
        .arg("--strict")
        .arg("-R")
        .arg(&requirement)
        .arg("--")
        .arg(staged_app)
        .output()
        .map_err(|e| format!("Could not run codesign verification: {e}"))?;
    if !verify.status.success() {
        return Err(
            "Downloaded Selt.app failed macOS Developer ID signature verification.".to_string(),
        );
    }

    let staged_info = read_codesign_identity(staged_app)?;
    if staged_info.identifier.as_deref() != Some("com.selt.app") {
        return Err("Downloaded Selt.app has an unexpected bundle identifier.".to_string());
    }
    if staged_info.team_id.as_deref() != Some(curr_team.as_str()) {
        return Err(
            "Downloaded Selt.app signing Team ID does not match the installed app.".to_string(),
        );
    }
    Ok(())
}

struct CodesignIdentity {
    identifier: Option<String>,
    team_id: Option<String>,
}

fn read_codesign_identity(app_path: &Path) -> Result<CodesignIdentity, String> {
    let out = Command::new("/usr/bin/codesign")
        .arg("-dvv")
        .arg("--")
        .arg(app_path)
        .output()
        .map_err(|e| format!("Could not inspect codesign identity: {e}"))?;
    if !out.status.success() {
        return Err("Could not inspect bundle signature.".to_string());
    }
    let text = String::from_utf8_lossy(&out.stderr);
    let mut identifier = None;
    let mut team_id = None;
    for line in text.lines() {
        if let Some(val) = line.strip_prefix("Identifier=") {
            let trimmed = val.trim();
            if !trimmed.is_empty() {
                identifier = Some(trimmed.to_string());
            }
        } else if let Some(val) = line.strip_prefix("TeamIdentifier=") {
            let trimmed = val.trim();
            if !trimmed.is_empty() && trimmed != "not set" {
                team_id = Some(trimmed.to_string());
            }
        }
    }
    Ok(CodesignIdentity {
        identifier,
        team_id,
    })
}

fn ensure_writable_install_parent(target_path: &Path) -> Result<(), String> {
    let parent = target_path
        .parent()
        .ok_or_else(|| "Cannot determine installation parent directory.".to_string())?;
    let probe = parent.join(format!(
        ".selt-update-probe-{}-{}",
        std::process::id(),
        uuid::Uuid::new_v4()
    ));
    match OpenOptions::new().write(true).create_new(true).open(&probe) {
        Ok(_) => {
            let _ = fs::remove_file(&probe);
            Ok(())
        }
        Err(_) => Err(format!(
            "Cannot write to {} — move Selt to a writable folder or install the update manually.",
            parent.display()
        )),
    }
}

fn spawn_swap_helper(
    pid: u32,
    target_path: &Path,
    staged_bundle: &Path,
    cleanup_dir: &Path,
    relaunch_mode: &str,
) -> Result<(), String> {
    if !target_path.is_absolute() || !staged_bundle.is_absolute() || !cleanup_dir.is_absolute() {
        return Err("Update paths must be absolute.".to_string());
    }
    let parent = target_path
        .parent()
        .ok_or_else(|| "Cannot determine installation parent directory.".to_string())?;
    let name = target_path
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or_else(|| "Invalid installation path.".to_string())?;
    let nonce = uuid::Uuid::new_v4();
    let backup_path = parent.join(format!(".{name}.selt-old.{pid}.{nonce}"));
    let stage_sibling = parent.join(format!(".{name}.selt-next.{pid}.{nonce}"));

    // Every path is passed as a positional argument ("$1".."$7"), never interpolated into shell text.
    const SCRIPT: &str = r#"
trap '' HUP INT TERM
pid="$1"
target="$2"
staged="$3"
stage_sibling="$4"
backup="$5"
cleanup_dir="$6"
mode="$7"

i=0
while [ "$i" -lt 300 ]; do
  if ! kill -0 "$pid" 2>/dev/null; then
    break
  fi
  sleep 0.1 2>/dev/null || sleep 1
  i=$((i + 1))
done

if kill -0 "$pid" 2>/dev/null; then
  exit 1
fi

rm -rf -- "$stage_sibling" "$backup"
if [ "$mode" = "macos" ]; then
  if ! /usr/bin/ditto -- "$staged" "$stage_sibling"; then
    rm -rf -- "$stage_sibling"
    exit 1
  fi
else
  if ! cp -a -- "$staged" "$stage_sibling"; then
    rm -rf -- "$stage_sibling"
    exit 1
  fi
fi

if ! mv -- "$target" "$backup"; then
  rm -rf -- "$stage_sibling"
  exit 1
fi
if ! mv -- "$stage_sibling" "$target"; then
  mv -- "$backup" "$target" 2>/dev/null || true
  rm -rf -- "$stage_sibling"
  exit 1
fi
rm -rf -- "$backup" "$cleanup_dir"

if [ "$mode" = "macos" ]; then
  touch -- "$target" >/dev/null 2>&1 || true
  open -n -- "$target" >/dev/null 2>&1 || open -- "$target" >/dev/null 2>&1 || true
elif [ "$mode" = "linux" ]; then
  "$target/bin/selt" >/dev/null 2>&1 &
fi
"#;

    let mut cmd = Command::new("/bin/sh");
    cmd.arg("-c")
        .arg(SCRIPT)
        .arg("selt-updater")
        .arg(pid.to_string())
        .arg(target_path)
        .arg(staged_bundle)
        .arg(&stage_sibling)
        .arg(&backup_path)
        .arg(cleanup_dir)
        .arg(relaunch_mode)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());

    // Strip agent session / dynamic-loader / test override env vars so the relaunched app starts clean.
    let strip_keys: Vec<String> = std::env::vars_os()
        .filter_map(|(k, _)| k.into_string().ok())
        .filter(|k| {
            k.starts_with("PI_")
                || k.starts_with("SELT_CORE_SESSION_")
                || k.starts_with("DYLD_")
                || k == "LD_PRELOAD"
                || k == "LD_LIBRARY_PATH"
                || k == "SELT_UPDATE_API_URL"
        })
        .collect();
    for key in strip_keys {
        cmd.env_remove(key);
    }

    cmd.spawn()
        .map_err(|e| format!("Failed to launch update helper: {e}"))?;
    Ok(())
}

fn reap_stale_updates(data_dir: &Path, keep_version: Option<&str>) {
    let updates_dir = data_dir.join("updates");
    let Ok(entries) = fs::read_dir(&updates_dir) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        if let Some(keep) = keep_version
            && name.to_string_lossy() == keep
        {
            continue;
        }
        let path = entry.path();
        if path.is_dir() {
            let _ = fs::remove_dir_all(path);
        } else {
            let _ = fs::remove_file(path);
        }
    }
}

pub fn detect_current_install_target() -> Option<InstallTarget> {
    let raw_exe = std::env::current_exe().ok()?;
    let exe = fs::canonicalize(&raw_exe).unwrap_or(raw_exe);
    detect_install_target_from_exe(&exe, std::env::consts::OS)
}

fn is_forbidden_linux_install_root(install_root: &Path) -> bool {
    let normalized = fs::canonicalize(install_root).unwrap_or_else(|_| install_root.to_path_buf());
    let static_forbidden = ["/", "/usr", "/usr/local", "/opt", "/home", "/var", "/tmp"];
    if static_forbidden.iter().any(|p| normalized == Path::new(p)) {
        return true;
    }
    if let Some(home) = std::env::var_os("HOME").map(PathBuf::from) {
        let home_norm = fs::canonicalize(&home).unwrap_or(home);
        if normalized == home_norm || normalized == home_norm.join(".local") {
            return true;
        }
    }
    false
}

pub fn detect_install_target_from_exe(exe: &Path, os: &str) -> Option<InstallTarget> {
    match os {
        "macos" => {
            // Expected: <parent>/<App>.app/Contents/MacOS/<exe>
            let macos_dir = exe.parent()?;
            if macos_dir.file_name()?.to_str()? != "MacOS" {
                return None;
            }
            let contents_dir = macos_dir.parent()?;
            if contents_dir.file_name()?.to_str()? != "Contents" {
                return None;
            }
            let app_bundle = contents_dir.parent()?;
            let app_name = app_bundle.file_name()?.to_str()?;
            if !app_name.ends_with(".app") {
                return None;
            }
            if !contents_dir.join("Info.plist").is_file() {
                return None;
            }
            Some(InstallTarget::MacOsApp {
                app_bundle: app_bundle.to_path_buf(),
            })
        }
        "linux" => {
            // Expected: dedicated self-contained bundle `<install_root>/bin/selt` stamped
            // with `<install_root>/.selt-bundle` (never a shared prefix like `~/.local` or `/usr/local`).
            let bin_dir = exe.parent()?;
            if bin_dir.file_name()?.to_str()? != "bin" {
                return None;
            }
            let install_root = bin_dir.parent()?;
            if is_forbidden_linux_install_root(install_root) {
                return None;
            }
            if !is_real_file(&install_root.join(LINUX_BUNDLE_MARKER)) {
                return None;
            }
            Some(InstallTarget::LinuxBundle {
                install_root: install_root.to_path_buf(),
            })
        }
        _ => None,
    }
}

pub fn normalize_version(raw: &str) -> Option<String> {
    let (maj, min, pat) = parse_semver(raw)?;
    Some(format!("{maj}.{min}.{pat}"))
}

pub fn parse_semver(raw: &str) -> Option<(u64, u64, u64)> {
    let trimmed = raw.trim();
    let stripped = trimmed
        .strip_prefix('v')
        .or_else(|| trimmed.strip_prefix('V'))
        .unwrap_or(trimmed);
    if stripped.contains('-') || stripped.contains('+') {
        return None;
    }
    let mut parts = stripped.split('.');
    let major = parts.next()?.parse::<u64>().ok()?;
    let minor = parts.next()?.parse::<u64>().ok()?;
    let patch = parts.next()?.parse::<u64>().ok()?;
    if parts.next().is_some() {
        return None;
    }
    Some((major, minor, patch))
}

pub fn is_newer_version(current: &str, candidate: &str) -> bool {
    match (parse_semver(current), parse_semver(candidate)) {
        (Some(cur), Some(cand)) => cand > cur,
        _ => false,
    }
}

pub fn expected_asset_name(os: &str, arch: &str, version: &str) -> Option<String> {
    match os {
        "macos" => {
            let tag = match arch {
                "aarch64" => "arm64",
                "x86_64" => "x86_64",
                _ => return None,
            };
            Some(format!("Selt-{version}-{tag}.zip"))
        }
        "linux" => {
            let tag = linux_arch_tag(arch)?;
            Some(format!("Selt-{version}-linux-{tag}.tar.gz"))
        }
        _ => None,
    }
}

fn linux_arch_tag(arch: &str) -> Option<&'static str> {
    match arch {
        "x86_64" => Some("x64"),
        "aarch64" => Some("arm64"),
        _ => None,
    }
}

fn parse_expected_sha256(digest: Option<&str>) -> Result<String, String> {
    let raw = digest
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "Release metadata is missing SHA-256 digest.".to_string())?;
    let hex = raw
        .strip_prefix("sha256:")
        .ok_or_else(|| "Unsupported update digest algorithm.".to_string())?;
    if hex.len() != 64 || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err("Malformed SHA-256 digest in release metadata.".to_string());
    }
    Ok(hex.to_ascii_lowercase())
}

fn validate_update_url(raw: &str, allow_insecure_local: bool) -> Result<Url, String> {
    let url = Url::parse(raw).map_err(|_| "Update URL is invalid.".to_string())?;
    if !url.username().is_empty() || url.password().is_some() {
        return Err("Update URL must not contain credentials.".to_string());
    }
    let host = url
        .host_str()
        .ok_or_else(|| "Update URL is missing host.".to_string())?
        .to_ascii_lowercase();

    if allow_insecure_local
        && matches!(url.scheme(), "http" | "https")
        && matches!(host.as_str(), "127.0.0.1" | "localhost" | "[::1]" | "::1")
    {
        return Ok(url);
    }

    if url.scheme() != "https" {
        return Err("Update URL must use HTTPS.".to_string());
    }
    if !ALLOWED_DOWNLOAD_HOSTS.contains(&host.as_str()) {
        return Err(format!("Untrusted update host: {host}"));
    }
    Ok(url)
}

fn hex_lower(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        use std::fmt::Write as _;
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead as _, BufReader};
    use std::net::TcpListener;
    use std::os::unix::fs::symlink;

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "selt-app-update-{name}-{}-{}",
            std::process::id(),
            uuid::Uuid::new_v4()
        ));
        fs::create_dir_all(&dir).unwrap();
        fs::canonicalize(&dir).unwrap()
    }

    #[test]
    fn semver_parsing_and_comparison() {
        assert_eq!(parse_semver("0.3.0"), Some((0, 3, 0)));
        assert_eq!(parse_semver("v0.3.1"), Some((0, 3, 1)));
        assert_eq!(parse_semver("V1.2.3"), Some((1, 2, 3)));
        assert_eq!(parse_semver("v0.4.0-rc.1"), None);
        assert_eq!(parse_semver("0.3"), None);

        assert!(is_newer_version("0.3.0", "v0.3.1"));
        assert!(is_newer_version("0.3.0", "0.4.0"));
        assert!(is_newer_version("0.3.0", "1.0.0"));
        assert!(!is_newer_version("0.3.0", "v0.3.0"));
        assert!(!is_newer_version("0.3.1", "0.3.0"));
        assert!(!is_newer_version("0.3.0", "0.4.0-beta.1"));
    }

    #[test]
    fn asset_name_matching_covers_supported_platforms() {
        assert_eq!(
            expected_asset_name("macos", "aarch64", "0.3.1").as_deref(),
            Some("Selt-0.3.1-arm64.zip")
        );
        assert_eq!(
            expected_asset_name("macos", "x86_64", "0.3.1").as_deref(),
            Some("Selt-0.3.1-x86_64.zip")
        );
        assert_eq!(
            expected_asset_name("linux", "x86_64", "0.3.1").as_deref(),
            Some("Selt-0.3.1-linux-x64.tar.gz")
        );
        assert_eq!(
            expected_asset_name("linux", "aarch64", "0.3.1").as_deref(),
            Some("Selt-0.3.1-linux-arm64.tar.gz")
        );
        assert_eq!(expected_asset_name("windows", "x86_64", "0.3.1"), None);
    }

    #[test]
    fn url_validation_enforces_exact_github_https_allowlist() {
        assert!(validate_update_url(DEFAULT_RELEASE_API_URL, false).is_ok());
        assert!(
            validate_update_url(
                "https://github.com/Jesusz0r/selt/releases/download/v0.3.1/Selt-0.3.1-arm64.zip",
                false
            )
            .is_ok()
        );
        assert!(
            validate_update_url("https://release-assets.githubusercontent.com/abc", false).is_ok()
        );
        assert!(validate_update_url("https://raw.githubusercontent.com/u/r/f", false).is_err());
        assert!(validate_update_url("http://github.com/a/b", false).is_err());
        assert!(validate_update_url("https://evil.example.com/Selt.zip", false).is_err());
        assert!(validate_update_url("https://user@github.com/a", false).is_err());
        assert!(validate_update_url("http://127.0.0.1:8080/latest", false).is_err());
        assert!(validate_update_url("http://127.0.0.1:8080/latest", true).is_ok());
    }

    #[test]
    fn install_target_detection_requires_linux_marker_and_rejects_shared_prefixes() {
        let root = temp_dir("detect");
        // macOS .app
        let app_exe = root.join("Selt.app/Contents/MacOS/selt");
        fs::create_dir_all(app_exe.parent().unwrap()).unwrap();
        fs::write(root.join("Selt.app/Contents/Info.plist"), "<plist/>").unwrap();
        fs::write(&app_exe, b"").unwrap();
        assert_eq!(
            detect_install_target_from_exe(&app_exe, "macos"),
            Some(InstallTarget::MacOsApp {
                app_bundle: root.join("Selt.app")
            })
        );

        // Dev build
        let dev_exe = root.join("target/debug/selt");
        fs::create_dir_all(dev_exe.parent().unwrap()).unwrap();
        fs::write(&dev_exe, b"").unwrap();
        assert_eq!(detect_install_target_from_exe(&dev_exe, "macos"), None);
        assert_eq!(detect_install_target_from_exe(&dev_exe, "linux"), None);

        // Linux shared-prefix tree WITHOUT `.selt-bundle` marker is rejected.
        let linux_no_marker = root.join("shared_local/bin/selt");
        fs::create_dir_all(linux_no_marker.parent().unwrap()).unwrap();
        fs::create_dir_all(root.join("shared_local/lib/selt-browser-engine")).unwrap();
        fs::write(&linux_no_marker, b"").unwrap();
        assert_eq!(
            detect_install_target_from_exe(&linux_no_marker, "linux"),
            None
        );

        // Linux dedicated bundle WITH `.selt-bundle` marker is accepted.
        fs::write(
            root.join("shared_local").join(LINUX_BUNDLE_MARKER),
            "0.3.0\n",
        )
        .unwrap();
        assert_eq!(
            detect_install_target_from_exe(&linux_no_marker, "linux"),
            Some(InstallTarget::LinuxBundle {
                install_root: root.join("shared_local")
            })
        );

        // Explicit shared system/home prefixes are always rejected.
        assert!(is_forbidden_linux_install_root(Path::new("/usr/local")));
        assert!(is_forbidden_linux_install_root(Path::new("/opt")));
        if let Some(home) = std::env::var_os("HOME").map(PathBuf::from) {
            assert!(is_forbidden_linux_install_root(&home.join(".local")));
        }

        let _ = fs::remove_dir_all(root);
    }

    fn spawn_mock_release_server(
        tag: &str,
        asset_name: &str,
        archive_bytes: Vec<u8>,
        digest_override: Option<Option<String>>,
        expected_requests: usize,
    ) -> (String, std::thread::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let base_url = format!("http://{addr}");
        let digest = match digest_override {
            Some(opt) => opt,
            None => Some(format!(
                "sha256:{}",
                hex_lower(&Sha256::digest(&archive_bytes))
            )),
        };
        let meta_json = serde_json::json!({
            "tag_name": tag,
            "draft": false,
            "prerelease": false,
            "assets": [{
                "name": asset_name,
                "size": archive_bytes.len(),
                "digest": digest,
                "browser_download_url": format!("{base_url}/download/{asset_name}"),
            }]
        })
        .to_string();

        let handle = std::thread::spawn(move || {
            for _ in 0..expected_requests {
                let Ok((mut stream, _)) = listener.accept() else {
                    break;
                };
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut req_line = String::new();
                if reader.read_line(&mut req_line).is_err() {
                    break;
                }
                loop {
                    let mut hdr = String::new();
                    if reader.read_line(&mut hdr).is_err() || hdr.trim().is_empty() {
                        break;
                    }
                }
                if req_line.starts_with("GET /latest ") {
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        meta_json.len(),
                        meta_json
                    );
                    let _ = stream.write_all(resp.as_bytes());
                } else if req_line.starts_with("GET /download/") {
                    let hdr = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/octet-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        archive_bytes.len()
                    );
                    let _ = stream.write_all(hdr.as_bytes());
                    let _ = stream.write_all(&archive_bytes);
                } else {
                    let _ =
                        stream.write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n");
                }
            }
        });
        (format!("{base_url}/latest"), handle)
    }

    fn build_fake_linux_tarball(version: &str, marker: &str) -> Vec<u8> {
        let dir = temp_dir("tar-build");
        let root_name = format!("Selt-{version}-linux-x64");
        let bin_dir = dir.join(&root_name).join("bin");
        fs::create_dir_all(&bin_dir).unwrap();
        fs::write(bin_dir.join("selt"), marker.as_bytes()).unwrap();
        fs::write(
            dir.join(&root_name).join(LINUX_BUNDLE_MARKER),
            format!("{version}\n"),
        )
        .unwrap();
        let tar_path = dir.join("out.tar.gz");
        let status = Command::new("tar")
            .arg("-czf")
            .arg(&tar_path)
            .arg("-C")
            .arg(&dir)
            .arg(&root_name)
            .status()
            .unwrap();
        assert!(status.success());
        let bytes = fs::read(&tar_path).unwrap();
        let _ = fs::remove_dir_all(dir);
        bytes
    }

    fn wait_for_terminal_state(mgr: &AppUpdateManager) -> AppUpdateState {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let st = mgr.state();
            if matches!(
                st,
                AppUpdateState::Ready { .. }
                    | AppUpdateState::Current
                    | AppUpdateState::Error { .. }
            ) {
                return st;
            }
            assert!(Instant::now() < deadline, "timed out in state {st:?}");
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    #[test]
    fn check_download_verify_and_stage_linux_bundle_succeeds() {
        let root = temp_dir("e2e-ok");
        let install_root = root.join("install/selt");
        fs::create_dir_all(install_root.join("bin")).unwrap();
        fs::write(install_root.join("bin/selt"), b"v0.3.0").unwrap();

        let archive = build_fake_linux_tarball("0.3.1", "v0.3.1-new");
        let (api_url, srv) =
            spawn_mock_release_server("v0.3.1", "Selt-0.3.1-linux-x64.tar.gz", archive, None, 2);

        let mgr = AppUpdateManager::new(AppUpdateConfig {
            current_version: "0.3.0".into(),
            release_api_url: api_url,
            data_dir: root.join("data"),
            install_target: Some(InstallTarget::LinuxBundle {
                install_root: install_root.clone(),
            }),
            target_os: "linux",
            target_arch: "x86_64",
            allow_insecure_local: true,
            verify_codesign: false,
            relaunch_on_install: false,
            startup_delay: Duration::ZERO,
        });

        mgr.check_now().unwrap();
        let final_state = wait_for_terminal_state(&mgr);
        let _ = srv.join();

        assert_eq!(
            final_state,
            AppUpdateState::Ready {
                version: "0.3.1".into()
            }
        );

        // Verify the swap helper script atomically replaces target using a dummy already-exited PID.
        let staged = mgr.inner.lock().unwrap().staged.clone().unwrap();
        let mut child = Command::new("/bin/sh")
            .arg("-c")
            .arg("exit 0")
            .spawn()
            .unwrap();
        let exited_pid = child.id();
        let _ = child.wait();

        spawn_swap_helper(
            exited_pid,
            &install_root,
            &staged.staged_bundle,
            &staged.cleanup_dir,
            "noop",
        )
        .unwrap();

        let deadline = Instant::now() + Duration::from_secs(5);
        while fs::read_to_string(install_root.join("bin/selt"))
            .ok()
            .as_deref()
            != Some("v0.3.1-new")
            || staged.cleanup_dir.exists()
        {
            assert!(
                Instant::now() < deadline,
                "swap helper did not finish swap and cleanup in time"
            );
            std::thread::sleep(Duration::from_millis(25));
        }
        assert!(!staged.cleanup_dir.exists());
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn sha256_mismatch_and_missing_digest_fail_closed() {
        let root = temp_dir("sha-fail-closed");
        let install_root = root.join("install/selt");
        fs::create_dir_all(install_root.join("bin")).unwrap();

        // 1) Wrong digest fails closed.
        let archive = build_fake_linux_tarball("0.3.1", "tampered");
        let bad_digest = format!("sha256:{}", "0".repeat(64));
        let (api_url, srv) = spawn_mock_release_server(
            "v0.3.1",
            "Selt-0.3.1-linux-x64.tar.gz",
            archive.clone(),
            Some(Some(bad_digest)),
            2,
        );
        let mgr = AppUpdateManager::new(AppUpdateConfig {
            current_version: "0.3.0".into(),
            release_api_url: api_url,
            data_dir: root.join("data1"),
            install_target: Some(InstallTarget::LinuxBundle {
                install_root: install_root.clone(),
            }),
            target_os: "linux",
            target_arch: "x86_64",
            allow_insecure_local: true,
            verify_codesign: false,
            relaunch_on_install: false,
            startup_delay: Duration::ZERO,
        });
        mgr.check_now().unwrap();
        let final_state = wait_for_terminal_state(&mgr);
        let _ = srv.join();
        assert!(matches!(
            final_state,
            AppUpdateState::Error {
                phase: AppUpdateErrorPhase::Stage,
                ref message
            } if message.contains("SHA-256")
        ));
        assert!(!root.join("data1/updates/0.3.1").exists());

        // 2) Missing digest fails closed before downloading.
        let (api_url2, srv2) = spawn_mock_release_server(
            "v0.3.1",
            "Selt-0.3.1-linux-x64.tar.gz",
            archive,
            Some(None),
            1,
        );
        let mgr2 = AppUpdateManager::new(AppUpdateConfig {
            current_version: "0.3.0".into(),
            release_api_url: api_url2,
            data_dir: root.join("data2"),
            install_target: Some(InstallTarget::LinuxBundle { install_root }),
            target_os: "linux",
            target_arch: "x86_64",
            allow_insecure_local: true,
            verify_codesign: false,
            relaunch_on_install: false,
            startup_delay: Duration::ZERO,
        });
        mgr2.check_now().unwrap();
        let final_state2 = wait_for_terminal_state(&mgr2);
        let _ = srv2.join();
        assert!(matches!(
            final_state2,
            AppUpdateState::Error {
                phase: AppUpdateErrorPhase::Stage,
                ref message
            } if message.contains("missing SHA-256")
        ));
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn linux_tarball_with_symlink_is_rejected() {
        let dir = temp_dir("tar-symlink");
        let root_name = "Selt-0.3.1-linux-x64";
        let bin_dir = dir.join(root_name).join("bin");
        fs::create_dir_all(&bin_dir).unwrap();
        symlink("/bin/sh", bin_dir.join("selt")).unwrap();
        let tar_path = dir.join("evil.tar.gz");
        let status = Command::new("tar")
            .arg("-czf")
            .arg(&tar_path)
            .arg("-C")
            .arg(&dir)
            .arg(root_name)
            .status()
            .unwrap();
        assert!(status.success());

        let err = validate_tar_entries(&tar_path).unwrap_err();
        assert!(
            err.contains("Disallowed") || err.contains("Link"),
            "expected symlink rejection, got: {err}"
        );
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn disabled_when_running_unpackaged() {
        let root = temp_dir("disabled");
        let mgr = AppUpdateManager::new(AppUpdateConfig {
            current_version: "0.3.0".into(),
            release_api_url: DEFAULT_RELEASE_API_URL.into(),
            data_dir: root.join("data"),
            install_target: None,
            target_os: "macos",
            target_arch: "aarch64",
            allow_insecure_local: false,
            verify_codesign: false,
            relaunch_on_install: false,
            startup_delay: Duration::ZERO,
        });
        assert_eq!(mgr.state(), AppUpdateState::Disabled);
        assert!(mgr.check_now().is_err());
        assert!(mgr.install_and_restart().is_err());
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn already_current_release_returns_current_without_downloading() {
        let root = temp_dir("already-current");
        let install_root = root.join("install/selt");
        fs::create_dir_all(install_root.join("bin")).unwrap();

        let (api_url, srv) = spawn_mock_release_server(
            "v0.3.0",
            "Selt-0.3.0-linux-x64.tar.gz",
            b"unused".to_vec(),
            None,
            1,
        );

        let mgr = AppUpdateManager::new(AppUpdateConfig {
            current_version: "0.3.0".into(),
            release_api_url: api_url,
            data_dir: root.join("data"),
            install_target: Some(InstallTarget::LinuxBundle { install_root }),
            target_os: "linux",
            target_arch: "x86_64",
            allow_insecure_local: true,
            verify_codesign: false,
            relaunch_on_install: false,
            startup_delay: Duration::ZERO,
        });

        mgr.check_now().unwrap();
        let final_state = wait_for_terminal_state(&mgr);
        let _ = srv.join();
        assert_eq!(final_state, AppUpdateState::Current);
        let _ = fs::remove_dir_all(root);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn macos_zip_download_and_ditto_extract_succeeds_and_rejects_app_symlink() {
        let root = temp_dir("macos-zip");
        let app_dir = root.join("build/Selt.app");
        fs::create_dir_all(app_dir.join("Contents/MacOS")).unwrap();
        fs::write(app_dir.join("Contents/Info.plist"), "<plist/>").unwrap();
        fs::write(app_dir.join("Contents/MacOS/selt"), b"new-mac-bin").unwrap();

        let zip_path = root.join("Selt-0.3.1-arm64.zip");
        let status = Command::new("/usr/bin/ditto")
            .arg("-c")
            .arg("-k")
            .arg("--keepParent")
            .arg(&app_dir)
            .arg(&zip_path)
            .status()
            .unwrap();
        assert!(status.success());
        let archive = fs::read(&zip_path).unwrap();

        let installed_app = root.join("Applications/Selt.app");
        fs::create_dir_all(installed_app.join("Contents/MacOS")).unwrap();
        fs::write(installed_app.join("Contents/Info.plist"), "<plist/>").unwrap();
        fs::write(installed_app.join("Contents/MacOS/selt"), b"old-mac-bin").unwrap();

        let (api_url, srv) =
            spawn_mock_release_server("v0.3.1", "Selt-0.3.1-arm64.zip", archive, None, 2);

        let mgr = AppUpdateManager::new(AppUpdateConfig {
            current_version: "0.3.0".into(),
            release_api_url: api_url,
            data_dir: root.join("data"),
            install_target: Some(InstallTarget::MacOsApp {
                app_bundle: installed_app.clone(),
            }),
            target_os: "macos",
            target_arch: "aarch64",
            allow_insecure_local: true,
            verify_codesign: false,
            relaunch_on_install: false,
            startup_delay: Duration::ZERO,
        });

        mgr.check_now().unwrap();
        let final_state = wait_for_terminal_state(&mgr);
        let _ = srv.join();
        assert_eq!(
            final_state,
            AppUpdateState::Ready {
                version: "0.3.1".into()
            }
        );
        let staged = mgr.inner.lock().unwrap().staged.clone().unwrap();
        assert_eq!(
            fs::read(staged.staged_bundle.join("Contents/MacOS/selt")).unwrap(),
            b"new-mac-bin"
        );

        // Verify symlinked Selt.app archive is rejected (`zip -y` stores symlink verbatim).
        let evil_dir = root.join("evil");
        fs::create_dir_all(&evil_dir).unwrap();
        symlink(&installed_app, evil_dir.join("Selt.app")).unwrap();
        let evil_zip = root.join("evil.zip");
        let status2 = Command::new("/usr/bin/zip")
            .arg("-y")
            .arg(&evil_zip)
            .arg("Selt.app")
            .current_dir(&evil_dir)
            .status()
            .unwrap();
        assert!(status2.success());

        let staged_evil = root.join("staged-evil");
        fs::create_dir_all(&staged_evil).unwrap();
        let cfg = AppUpdateConfig {
            current_version: "0.3.0".into(),
            release_api_url: DEFAULT_RELEASE_API_URL.into(),
            data_dir: root.join("data-evil"),
            install_target: Some(InstallTarget::MacOsApp {
                app_bundle: installed_app.clone(),
            }),
            target_os: "macos",
            target_arch: "aarch64",
            allow_insecure_local: true,
            verify_codesign: false,
            relaunch_on_install: false,
            startup_delay: Duration::ZERO,
        };
        let err = extract_and_verify_bundle(
            &cfg,
            &InstallTarget::MacOsApp {
                app_bundle: installed_app,
            },
            &evil_zip,
            &staged_evil,
            "0.3.1",
        )
        .unwrap_err();
        assert!(
            err.contains("real bundle directory"),
            "expected symlink bundle rejection, got: {err}"
        );
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn macos_codesign_requirement_uses_inline_prefix_and_developer_id_oids() {
        let req = macos_codesign_requirement("UWK965RX2N");
        assert!(
            req.starts_with('='),
            "codesign -R requires leading `=` for inline requirements: {req}"
        );
        assert!(req.contains("identifier \"com.selt.app\""));
        assert!(req.contains("certificate leaf[subject.OU] = \"UWK965RX2N\""));
        assert!(req.contains("1.2.840.113635.100.6.2.6"));
        assert!(req.contains("1.2.840.113635.100.6.1.13"));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn macos_codesign_requirement_parses_with_csreq() {
        let req = macos_codesign_requirement("UWK965RX2N");
        let out = Command::new("/usr/bin/csreq")
            .arg("-r")
            .arg(&req)
            .arg("-t")
            .output()
            .expect("run /usr/bin/csreq");
        assert!(
            out.status.success(),
            "csreq rejected requirement `{req}`: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
}
