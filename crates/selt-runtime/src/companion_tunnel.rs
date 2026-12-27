//! Cloudflare Quick Tunnel (`cloudflared`) discovery, verified on-demand
//! installer, and child-process lifecycle for Selt's Remote Companion.
//!
//! Security invariants:
//! - Companion HTTP server always stays bound to `127.0.0.1`; `cloudflared`
//!   forwards HTTPS traffic from Cloudflare's edge to that loopback socket.
//! - Only exact `https://<subdomain>.trycloudflare.com` origins parsed from
//!   `cloudflared`'s stderr are accepted as the tunnel's public origin.
//! - On-demand downloads use pinned official GitHub Release URLs with strict
//!   HTTPS-only redirects and mandatory SHA-256 verification before install.
//! - Child process is always terminated on `stop()` and `Drop`.

use std::fs::{self, File};
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use selt_shared::fsync::sync_parent_dir;
use selt_shared::truncate_utf8;
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};
use ureq::Agent;
use url::Url;

pub const CLOUDFLARED_VERSION: &str = "2026.12.2";
const MAX_DOWNLOAD_BYTES: u64 = 128 * 1024 * 1024;
const DOWNLOAD_CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
const DOWNLOAD_HEADER_TIMEOUT: Duration = Duration::from_secs(30);
const DOWNLOAD_WALL_TIMEOUT: Duration = Duration::from_secs(180);
const MAX_REDIRECTS: usize = 5;
const MAX_STDERR_LINE_BYTES: usize = 4 * 1024;

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(tag = "phase", rename_all = "camelCase")]
pub enum CompanionTunnelState {
    #[default]
    Off,
    Connecting,
    Ready {
        #[serde(rename = "publicUrl")]
        public_url: String,
    },
    Error {
        message: String,
    },
}

#[derive(Debug, Clone, Copy)]
struct CloudflaredAsset {
    url: &'static str,
    sha256: &'static str,
    is_tar_gz: bool,
}

fn current_platform_asset() -> Option<CloudflaredAsset> {
    if cfg!(all(target_os = "macos", target_arch = "aarch64")) {
        Some(CloudflaredAsset {
            url: "https://github.com/cloudflare/cloudflared/releases/download/2026.12.2/cloudflared-darwin-arm64.tgz",
            sha256: "9a01239dc2fbdb1af4b7ea7230db612069ae2e6a2ca4466ee70e18b04b7156e3",
            is_tar_gz: true,
        })
    } else if cfg!(all(target_os = "macos", target_arch = "x86_64")) {
        Some(CloudflaredAsset {
            url: "https://github.com/cloudflare/cloudflared/releases/download/2026.12.2/cloudflared-darwin-amd64.tgz",
            sha256: "f64432dc7b116f78f70853900cc2bb2fd8bc2d9b38acd704b23dcdce2cacfa97",
            is_tar_gz: true,
        })
    } else if cfg!(all(target_os = "linux", target_arch = "x86_64")) {
        Some(CloudflaredAsset {
            url: "https://github.com/cloudflare/cloudflared/releases/download/2026.12.2/cloudflared-linux-amd64",
            sha256: "758796d8fdea3c095a6899865e50a7a80b99d12d63a6e0e881ac14dcb1da51c2",
            is_tar_gz: false,
        })
    } else if cfg!(all(target_os = "linux", target_arch = "aarch64")) {
        Some(CloudflaredAsset {
            url: "https://github.com/cloudflare/cloudflared/releases/download/2026.12.2/cloudflared-linux-arm64",
            sha256: "4dcab96c353485a9b7f3919c2762f2875560553469460c821a696b6f16e2d947",
            is_tar_gz: false,
        })
    } else {
        None
    }
}

fn is_executable_file(path: &Path) -> bool {
    let Ok(meta) = fs::metadata(path) else {
        return false;
    };
    if !meta.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        meta.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

/// Path where Selt installs `cloudflared` on demand inside `data_dir`.
pub fn managed_cloudflared_path(data_dir: &Path) -> PathBuf {
    let name = if cfg!(windows) {
        "cloudflared.exe"
    } else {
        "cloudflared"
    };
    data_dir.join("bin").join(name)
}

/// Locate `cloudflared` from `SELT_CLOUDFLARED_BIN`, Selt's managed bin dir,
/// merged login/host `PATH`, or common Homebrew/system locations.
pub fn resolve_cloudflared_bin(data_dir: Option<&Path>) -> Option<PathBuf> {
    if let Ok(raw) = std::env::var("SELT_CLOUDFLARED_BIN") {
        let trimmed = raw.trim();
        if !trimmed.is_empty() {
            let p = PathBuf::from(trimmed);
            if is_executable_file(&p) {
                return Some(p);
            }
        }
    }
    if let Some(dir) = data_dir {
        let managed = managed_cloudflared_path(dir);
        if is_executable_file(&managed) {
            return Some(managed);
        }
    }
    let bin_name = if cfg!(windows) {
        "cloudflared.exe"
    } else {
        "cloudflared"
    };
    if let Some(path_env) = crate::terminal::resolved_path_env() {
        for dir in std::env::split_paths(&path_env) {
            let candidate = dir.join(bin_name);
            if is_executable_file(&candidate) {
                return Some(candidate);
            }
        }
    }
    for fixed in [
        "/opt/homebrew/bin/cloudflared",
        "/usr/local/bin/cloudflared",
        "/usr/bin/cloudflared",
    ] {
        let p = PathBuf::from(fixed);
        if is_executable_file(&p) {
            return Some(p);
        }
    }
    None
}

/// Locate the `tailscale` CLI across macOS App Store/GUI bundle, Homebrew, and `PATH`.
pub fn resolve_tailscale_bin() -> Option<PathBuf> {
    if let Some(path_env) = crate::terminal::resolved_path_env() {
        for dir in std::env::split_paths(&path_env) {
            let candidate = dir.join("tailscale");
            if is_executable_file(&candidate) {
                return Some(candidate);
            }
        }
    }
    for fixed in [
        "/Applications/Tailscale.app/Contents/MacOS/Tailscale",
        "/opt/homebrew/bin/tailscale",
        "/usr/local/bin/tailscale",
        "/usr/bin/tailscale",
    ] {
        let p = PathBuf::from(fixed);
        if is_executable_file(&p) {
            return Some(p);
        }
    }
    None
}

/// Extract a canonical `https://<subdomain>.trycloudflare.com` origin from a
/// `cloudflared` stderr log line. Rejects non-HTTPS, non-`trycloudflare.com`,
/// credentialed, bare-domain, or port-bearing URLs.
pub fn extract_trycloudflare_origin(line: &str) -> Option<String> {
    let mut rest = line;
    while let Some(idx) = rest.find("https://") {
        let candidate_slice = &rest[idx..];
        let end = candidate_slice
            .find(|c: char| c.is_whitespace() || matches!(c, '|' | '"' | '\'' | '<' | '>' | ')'))
            .unwrap_or(candidate_slice.len());
        let raw = &candidate_slice[..end];
        if let Some(origin) = validate_trycloudflare_origin(raw) {
            return Some(origin);
        }
        rest = &candidate_slice["https://".len()..];
    }
    None
}

fn validate_trycloudflare_origin(raw: &str) -> Option<String> {
    let parsed = Url::parse(raw).ok()?;
    if parsed.scheme() != "https"
        || !parsed.username().is_empty()
        || parsed.password().is_some()
        || parsed.port().is_some()
        || parsed.query().is_some()
        || parsed.fragment().is_some()
    {
        return None;
    }
    if parsed.path() != "/" && !parsed.path().is_empty() {
        return None;
    }
    let host = parsed.host_str()?.to_ascii_lowercase();
    let subdomain = host.strip_suffix(".trycloudflare.com")?;
    if subdomain.is_empty()
        || subdomain.starts_with('-')
        || subdomain.ends_with('-')
        || subdomain.contains('.')
        || !subdomain
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
    {
        return None;
    }
    Some(format!("https://{host}"))
}

fn hex_lower(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

fn get_https_only(
    agent: &Agent,
    initial_url: &str,
) -> Result<ureq::http::Response<ureq::Body>, String> {
    let mut url = Url::parse(initial_url).map_err(|e| format!("Invalid download URL: {e}"))?;
    if url.scheme() != "https" {
        return Err("Refusing non-HTTPS cloudflared download URL".to_string());
    }
    for hop in 0..=MAX_REDIRECTS {
        let resp = agent
            .get(url.as_str())
            .header("User-Agent", concat!("selt/", env!("CARGO_PKG_VERSION")))
            .call()
            .map_err(|e| format!("Failed to download cloudflared: {e}"))?;
        let status = resp.status().as_u16();
        if matches!(status, 301 | 302 | 303 | 307 | 308) {
            if hop >= MAX_REDIRECTS {
                return Err("Too many redirects while downloading cloudflared".to_string());
            }
            let loc = resp
                .headers()
                .get("location")
                .and_then(|v| v.to_str().ok())
                .ok_or_else(|| "Redirect missing Location header".to_string())?;
            let next = url
                .join(loc)
                .map_err(|_| "Invalid redirect URL while downloading cloudflared".to_string())?;
            if next.scheme() != "https" {
                return Err("Refusing HTTPS downgrade while downloading cloudflared".to_string());
            }
            url = next;
            continue;
        }
        if !(200..300).contains(&status) {
            return Err(format!("Failed to download cloudflared (HTTP {status})"));
        }
        return Ok(resp);
    }
    Err("Too many redirects while downloading cloudflared".to_string())
}

/// Download and SHA-256-verify the pinned official `cloudflared` binary into
/// `<data_dir>/bin/cloudflared`. Blocking network + filesystem I/O — call strictly
/// from a background thread.
pub fn install_cloudflared(data_dir: &Path) -> Result<PathBuf, String> {
    let asset = current_platform_asset().ok_or_else(|| {
        "Automatic cloudflared install is unsupported on this platform; install cloudflared manually and ensure it is on PATH.".to_string()
    })?;

    let bin_dir = data_dir.join("bin");
    fs::create_dir_all(&bin_dir)
        .map_err(|e| format!("Could not create {}: {e}", bin_dir.display()))?;

    let dest = managed_cloudflared_path(data_dir);
    let nonce = uuid::Uuid::new_v4().simple();
    let download_tmp = bin_dir.join(format!(".cloudflared-download-{nonce}.part"));
    let extract_dir = bin_dir.join(format!(".cloudflared-extract-{nonce}"));

    let agent: Agent = Agent::config_builder()
        .http_status_as_error(false)
        .max_redirects(0)
        .timeout_connect(Some(DOWNLOAD_CONNECT_TIMEOUT))
        .timeout_recv_response(Some(DOWNLOAD_HEADER_TIMEOUT))
        .timeout_recv_body(Some(DOWNLOAD_WALL_TIMEOUT))
        .build()
        .new_agent();

    let resp = get_https_only(&agent, asset.url)?;
    if let Some(len) = resp
        .headers()
        .get("content-length")
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.parse::<u64>().ok())
        && len > MAX_DOWNLOAD_BYTES
    {
        return Err("cloudflared download exceeded maximum allowed size".to_string());
    }

    let mut out = File::create(&download_tmp)
        .map_err(|e| format!("Could not create temporary download file: {e}"))?;
    let mut reader = resp.into_body().into_reader();
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    let mut downloaded = 0u64;
    let started = Instant::now();

    let download_res: Result<(), String> = (|| {
        loop {
            if started.elapsed() > DOWNLOAD_WALL_TIMEOUT {
                return Err("cloudflared download timed out".to_string());
            }
            let n = reader
                .read(&mut buf)
                .map_err(|e| format!("cloudflared download interrupted: {e}"))?;
            if n == 0 {
                break;
            }
            downloaded = downloaded.saturating_add(n as u64);
            if downloaded > MAX_DOWNLOAD_BYTES {
                return Err("cloudflared download exceeded maximum allowed size".to_string());
            }
            out.write_all(&buf[..n])
                .map_err(|e| format!("Could not write downloaded cloudflared: {e}"))?;
            hasher.update(&buf[..n]);
        }
        out.flush()
            .map_err(|e| format!("Could not flush downloaded cloudflared: {e}"))?;
        Ok(())
    })();
    drop(out);

    if let Err(err) = download_res {
        let _ = fs::remove_file(&download_tmp);
        return Err(err);
    }

    let actual_sha = hex_lower(&hasher.finalize());
    if actual_sha != asset.sha256 {
        let _ = fs::remove_file(&download_tmp);
        return Err(format!(
            "cloudflared SHA-256 mismatch (expected {}, got {actual_sha})",
            asset.sha256
        ));
    }

    let staged_bin = if asset.is_tar_gz {
        fs::create_dir_all(&extract_dir).map_err(|e| {
            let _ = fs::remove_file(&download_tmp);
            format!("Could not create extract directory: {e}")
        })?;
        let tar_bin = if Path::new("/usr/bin/tar").is_file() {
            "/usr/bin/tar"
        } else {
            "tar"
        };
        let output = Command::new(tar_bin)
            .arg("-xzf")
            .arg(&download_tmp)
            .arg("-C")
            .arg(&extract_dir)
            .arg("cloudflared")
            .output()
            .map_err(|e| {
                let _ = fs::remove_file(&download_tmp);
                let _ = fs::remove_dir_all(&extract_dir);
                format!("Failed to extract cloudflared archive: {e}")
            })?;
        let _ = fs::remove_file(&download_tmp);
        if !output.status.success() {
            let _ = fs::remove_dir_all(&extract_dir);
            return Err(format!(
                "Failed to extract cloudflared archive: {}",
                String::from_utf8_lossy(&output.stderr).trim()
            ));
        }
        let extracted = extract_dir.join("cloudflared");
        let meta = fs::symlink_metadata(&extracted).map_err(|_| {
            let _ = fs::remove_dir_all(&extract_dir);
            "Extracted cloudflared archive did not contain cloudflared binary".to_string()
        })?;
        if meta.file_type().is_symlink() || !meta.is_file() {
            let _ = fs::remove_dir_all(&extract_dir);
            return Err("Extracted cloudflared entry is not a regular file".to_string());
        }
        extracted
    } else {
        download_tmp
    };

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        if let Err(e) = fs::set_permissions(&staged_bin, fs::Permissions::from_mode(0o755)) {
            let _ = fs::remove_file(&staged_bin);
            let _ = fs::remove_dir_all(&extract_dir);
            return Err(format!("Could not mark cloudflared executable: {e}"));
        }
    }

    if let Err(e) = fs::rename(&staged_bin, &dest) {
        let _ = fs::remove_file(&staged_bin);
        let _ = fs::remove_dir_all(&extract_dir);
        return Err(format!(
            "Could not install cloudflared to {}: {e}",
            dest.display()
        ));
    }
    let _ = fs::remove_dir_all(&extract_dir);
    let _ = sync_parent_dir(&dest);
    Ok(dest)
}

fn should_strip_tunnel_env_key(key: &str) -> bool {
    key.starts_with("PI_")
        || key.starts_with("SELT_CLI_")
        || key.starts_with("SELT_EXTERNAL_HOOK_")
        || key == "SELT_INITIAL_PROMPT"
}

fn read_bounded_stderr_line<R: BufRead>(reader: &mut R) -> Option<String> {
    let mut buf = Vec::with_capacity(256);
    let mut limited = reader.take((MAX_STDERR_LINE_BYTES + 1) as u64);
    match limited.read_until(b'\n', &mut buf) {
        Ok(0) | Err(_) => None,
        Ok(_) => {
            if buf.len() > MAX_STDERR_LINE_BYTES {
                buf.truncate(MAX_STDERR_LINE_BYTES);
                // Discard remaining bytes of this oversized line in bounded chunks.
                loop {
                    let avail = match reader.fill_buf() {
                        Ok([]) | Err(_) => break,
                        Ok(slice) => slice,
                    };
                    if let Some(pos) = avail.iter().position(|&b| b == b'\n') {
                        reader.consume(pos + 1);
                        break;
                    }
                    let len = avail.len();
                    reader.consume(len);
                }
            }
            Some(String::from_utf8_lossy(&buf).into_owned())
        }
    }
}

pub(crate) struct TunnelProcess {
    child: Arc<Mutex<Option<Child>>>,
    stop: Arc<AtomicBool>,
}

impl TunnelProcess {
    pub(crate) fn spawn(
        bin: PathBuf,
        local_url: String,
        on_update: impl Fn(CompanionTunnelState) + Send + 'static,
    ) -> Result<Self, String> {
        let mut cmd = Command::new(&bin);
        cmd.args(["tunnel", "--url", &local_url, "--no-autoupdate"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped());
        for (k, _) in std::env::vars() {
            if should_strip_tunnel_env_key(&k) {
                cmd.env_remove(k);
            }
        }
        let mut child = cmd
            .spawn()
            .map_err(|e| format!("Failed to start cloudflared ({}): {e}", bin.display()))?;
        let stderr = child
            .stderr
            .take()
            .ok_or_else(|| "Failed to capture cloudflared stderr".to_string())?;

        let child_slot = Arc::new(Mutex::new(Some(child)));
        let stop = Arc::new(AtomicBool::new(false));
        let child_bg = Arc::clone(&child_slot);
        let stop_bg = Arc::clone(&stop);

        let _ = std::thread::Builder::new()
            .name("selt-companion-tunnel".into())
            .spawn(move || {
                let mut reader = BufReader::new(stderr);
                let mut announced_ready = false;
                let mut last_msg: Option<String> = None;

                while let Some(line) = read_bounded_stderr_line(&mut reader) {
                    if stop_bg.load(Ordering::Acquire) {
                        break;
                    }
                    if !announced_ready && let Some(origin) = extract_trycloudflare_origin(&line) {
                        announced_ready = true;
                        on_update(CompanionTunnelState::Ready { public_url: origin });
                        continue;
                    }
                    let trimmed = line.trim();
                    if !trimmed.is_empty()
                        && (trimmed.contains("ERR")
                            || trimmed.contains("error")
                            || trimmed.contains("failed")
                            || trimmed.contains("Failed"))
                    {
                        last_msg = Some(truncate_utf8(trimmed, 240));
                    }
                }

                if stop_bg.load(Ordering::Acquire) {
                    return;
                }
                let exited_child = child_bg.lock().ok().and_then(|mut g| g.take());
                let exit_desc = exited_child
                    .and_then(|mut c| c.wait().ok())
                    .map(|st| st.to_string())
                    .unwrap_or_else(|| "exited unexpectedly".to_string());
                let message = match last_msg {
                    Some(detail) => format!("Cloudflare Tunnel stopped ({exit_desc}): {detail}"),
                    None => format!("Cloudflare Tunnel stopped ({exit_desc})"),
                };
                on_update(CompanionTunnelState::Error { message });
            });

        Ok(Self {
            child: child_slot,
            stop,
        })
    }

    pub(crate) fn stop(&self) {
        self.stop.store(true, Ordering::Release);
        if let Ok(mut guard) = self.child.lock()
            && let Some(mut child) = guard.take()
        {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

impl Drop for TunnelProcess {
    fn drop(&mut self) {
        self.stop();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extract_trycloudflare_origin_accepts_only_valid_https_quick_tunnel_hosts() {
        assert_eq!(
            extract_trycloudflare_origin(
                "2026-12-27T19:00:00Z INF |  https://amber-forest-42.trycloudflare.com   |"
            ),
            Some("https://amber-forest-42.trycloudflare.com".to_string())
        );
        assert_eq!(
            extract_trycloudflare_origin(
                "INF Visit https://developers.cloudflare.com/docs then https://Alpha-99.trycloudflare.com/"
            ),
            Some("https://alpha-99.trycloudflare.com".to_string())
        );
        // Reject HTTP, bare apex, multi-level subdomains, ports, paths, credentials, and unrelated hosts.
        assert_eq!(
            extract_trycloudflare_origin("http://amber-forest.trycloudflare.com"),
            None
        );
        assert_eq!(
            extract_trycloudflare_origin("https://trycloudflare.com"),
            None
        );
        assert_eq!(
            extract_trycloudflare_origin("https://a.b.trycloudflare.com"),
            None
        );
        assert_eq!(
            extract_trycloudflare_origin("https://amber-forest.trycloudflare.com:8443"),
            None
        );
        assert_eq!(
            extract_trycloudflare_origin("https://amber-forest.trycloudflare.com/evil"),
            None
        );
        assert_eq!(
            extract_trycloudflare_origin("https://user@amber-forest.trycloudflare.com"),
            None
        );
        assert_eq!(
            extract_trycloudflare_origin("https://trycloudflare.com.evil.example"),
            None
        );
    }

    #[cfg(unix)]
    #[test]
    fn tunnel_process_emits_ready_origin_and_stops_cleanly() {
        use std::os::unix::fs::PermissionsExt as _;
        use std::sync::mpsc;

        let dir = std::env::temp_dir().join(format!(
            "selt-tunnel-test-{}-{}",
            std::process::id(),
            uuid::Uuid::new_v4().simple()
        ));
        fs::create_dir_all(&dir).unwrap();
        let script = dir.join("fake-cloudflared.sh");
        fs::write(
            &script,
            "#!/bin/sh\necho 'INF | https://selt-test-77.trycloudflare.com |' >&2\nsleep 30\n",
        )
        .unwrap();
        fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();

        let (tx, rx) = mpsc::channel();
        let proc = TunnelProcess::spawn(
            script.clone(),
            "http://127.0.0.1:58525".to_string(),
            move |st| {
                let _ = tx.send(st);
            },
        )
        .unwrap();

        let st = rx
            .recv_timeout(Duration::from_secs(3))
            .expect("expected Ready state from fake cloudflared");
        assert_eq!(
            st,
            CompanionTunnelState::Ready {
                public_url: "https://selt-test-77.trycloudflare.com".to_string(),
            }
        );

        proc.stop();
        let _ = fs::remove_dir_all(&dir);
    }
}
