//! Desktop-side blind secret broker (`SecretVault` IPC dispatcher).
//!
//! Raw secret values live exclusively in `AppState::secret_vault` (RAM-only) inside
//! the Selt desktop process. Agents only ever receive opaque handles (`sec_<8hex>`)
//! and safe metadata (`label`, `length`, `sha256Prefix`). Every command output and
//! Web Preview response is scrubbed through `SecretRedactor` before returning.

use std::collections::{BTreeMap, VecDeque};
use std::io::Read;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant};

use selt_agent::auth::{AuthStore, StoredCredential, default_auth_path};
use selt_agent::providers::ProviderId;
use selt_runtime::cli_server::{CliControlResponse, PendingCliCommand};
use selt_runtime::secret_vault::{
    SecretRedactor, SecretVault, is_valid_env_var_name, normalize_handle, read_env_file_value,
    replace_in_secret_file, upsert_env_file, write_secret_file,
};
use selt_runtime::terminal::sanitize_child_env;
use selt_shared::web_preview::{PreviewAgentRequest, PreviewGetProperty};
use serde_json::{Value, json};

use crate::app::AppState;
use crate::bg_ops::PendingPreviewRpc;
use crate::notifications::ToastTone;
use crate::schedules_runner::now_epoch_ms;

const EXEC_MAX_OUTPUT_BYTES: usize = 20 * 1024;
const EXEC_DEFAULT_TIMEOUT_S: u64 = 60;
const EXEC_MAX_TIMEOUT_S: u64 = 300;
pub(crate) const CLIPBOARD_CLEAR_TTL: Duration = Duration::from_secs(30);
pub(crate) const CLIPBOARD_READ_TIMEOUT: Duration = Duration::from_secs(10);

pub(crate) struct PendingSecretClipboardRead {
    pub(crate) label: String,
    pub(crate) clear_clipboard: bool,
    pub(crate) requested_at: Instant,
    pub(crate) reply_tx: mpsc::Sender<CliControlResponse>,
}

#[derive(Clone, Debug)]
pub(crate) struct PendingSecretClipboardClear {
    pub(crate) sha256_hex: String,
    pub(crate) expires_at: Instant,
}

pub(crate) fn should_clear_clipboard_for_hash(expected_sha256_hex: &str, current: &str) -> bool {
    !current.is_empty()
        && selt_runtime::timeline::content_sha256_hex(current.as_bytes()) == expected_sha256_hex
}

#[cfg(not(test))]
fn clear_os_clipboard_if_matches_hash(expected_sha256_hex: &str) {
    #[cfg(target_os = "macos")]
    {
        let Ok(out) = Command::new("/usr/bin/pbpaste")
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .output()
        else {
            return;
        };
        if !out.status.success() {
            return;
        }
        let current = String::from_utf8_lossy(&out.stdout);
        if should_clear_clipboard_for_hash(expected_sha256_hex, &current)
            && let Ok(mut child) = Command::new("/usr/bin/pbcopy")
                .stdin(Stdio::piped())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
        {
            drop(child.stdin.take());
            let _ = child.wait();
        }
    }
    #[cfg(target_os = "linux")]
    {
        let pairs: &[(&str, &[&str], &str, &[&str])] = &[
            ("wl-paste", &["--no-newline"], "wl-copy", &["--clear"]),
            (
                "xclip",
                &["-o", "-selection", "clipboard"],
                "xclip",
                &["-i", "-selection", "clipboard"],
            ),
        ];
        for (read_bin, read_args, write_bin, write_args) in pairs {
            let Ok(out) = Command::new(read_bin)
                .args(*read_args)
                .stdin(Stdio::null())
                .stderr(Stdio::null())
                .output()
            else {
                continue;
            };
            if !out.status.success() {
                continue;
            }
            let current = String::from_utf8_lossy(&out.stdout);
            if should_clear_clipboard_for_hash(expected_sha256_hex, &current)
                && let Ok(mut child) = Command::new(write_bin)
                    .args(*write_args)
                    .stdin(Stdio::piped())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .spawn()
            {
                drop(child.stdin.take());
                let _ = child.wait();
            }
            break;
        }
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        let _ = expected_sha256_hex;
    }
}

struct ZeroingEnvPairs(Vec<(String, String)>);

impl Drop for ZeroingEnvPairs {
    fn drop(&mut self) {
        for (_, val) in &mut self.0 {
            let mut bytes = std::mem::take(val).into_bytes();
            bytes.fill(0);
        }
    }
}

fn resolve_provider_alias(raw: &str) -> Option<ProviderId> {
    let lower = raw.trim().to_ascii_lowercase();
    let provider = match lower.as_str() {
        "claude" => Some(ProviderId::Anthropic),
        "gemini" => Some(ProviderId::Google),
        "grok" => Some(ProviderId::Xai),
        "mistral" | "vibe" => Some(ProviderId::Mistral),
        "alibaba" | "alibaba-coding" | "alibaba_coding_plan" | "dashscope" => {
            Some(ProviderId::AlibabaCodingPlan)
        }
        "zen" | "opencode_zen" => Some(ProviderId::OpenCodeZen),
        "go" | "opencode" | "opencode_go" => Some(ProviderId::OpenCodeGo),
        other => ProviderId::from_id(other),
    }?;
    if matches!(
        provider,
        ProviderId::OpenAiCodex | ProviderId::GithubCopilot
    ) {
        return None;
    }
    Some(provider)
}

const BLOCKED_SECRET_ENV_EXACT: &[&str] = &[
    "PATH",
    "BASH_ENV",
    "ENV",
    "LD_PRELOAD",
    "LD_LIBRARY_PATH",
    "LD_AUDIT",
    "LD_DEBUG",
    "NODE_OPTIONS",
    "NODE_PATH",
    "PYTHONSTARTUP",
    "PYTHONPATH",
    "PYTHONHOME",
    "RUBYOPT",
    "RUBYLIB",
    "PERL5OPT",
    "PERL5LIB",
    "PERLLIB",
    "IFS",
    "SHELLOPTS",
    "BASHOPTS",
    "PS4",
    "CDPATH",
    "GLOBIGNORE",
    "ZDOTDIR",
    "FPATH",
    "SHELL",
    "HOME",
    "USER",
    "TMPDIR",
    "GIT_SSH_COMMAND",
    "GIT_EXEC_PATH",
    "GIT_EDITOR",
    "GIT_SEQUENCE_EDITOR",
    "GIT_ASKPASS",
    "SSH_ASKPASS",
    "GIT_CONFIG_PARAMETERS",
    "GIT_CONFIG_COUNT",
    "CARGO_RUSTC_WRAPPER",
    "RUSTC_WRAPPER",
    "RUSTC_WORKSPACE_WRAPPER",
    "CARGO_BUILD_RUSTC_WRAPPER",
    "RUSTC",
    "EDITOR",
    "VISUAL",
    "BROWSER",
    "SSLKEYLOGFILE",
    "HTTP_PROXY",
    "HTTPS_PROXY",
    "ALL_PROXY",
    "NO_PROXY",
];

const BLOCKED_SECRET_ENV_PREFIX: &[&str] =
    &["DYLD_", "LD_", "SELT_", "PI_", "ELECTRON_", "BASH_FUNC_"];

pub(crate) fn is_blocked_secret_env_name(name: &str) -> bool {
    let upper = name.trim().to_ascii_uppercase();
    upper.is_empty()
        || BLOCKED_SECRET_ENV_EXACT.contains(&upper.as_str())
        || BLOCKED_SECRET_ENV_PREFIX
            .iter()
            .any(|prefix| upper.starts_with(prefix))
}

fn is_blocked_exec_host_env(name: &str) -> bool {
    let upper = name.to_ascii_uppercase();
    matches!(
        upper.as_str(),
        "BASH_ENV"
            | "ENV"
            | "PYTHONSTARTUP"
            | "RUBYOPT"
            | "PERL5OPT"
            | "IFS"
            | "SHELLOPTS"
            | "BASHOPTS"
            | "PS4"
            | "CDPATH"
            | "GLOBIGNORE"
            | "ZDOTDIR"
            | "FPATH"
    ) || BLOCKED_SECRET_ENV_PREFIX
        .iter()
        .any(|prefix| upper.starts_with(prefix))
}

fn compute_vault_redaction_overlap(vault: &SecretVault) -> usize {
    let max_len = vault.redactor().max_needle_len();
    if max_len == 0 { 0 } else { max_len.max(64) }
}

/// Streaming secret-redacting tail buffer.
///
/// Redacts secrets across chunk boundaries using an overlap window of at least
/// `overlap_bytes` BEFORE committing bytes into the bounded `cap` (20 KiB) tail
/// buffer, ensuring a secret straddling the truncation boundary can never leak
/// a partial prefix or suffix.
pub(crate) struct BoundedTailBuf {
    redactor: Arc<SecretRedactor>,
    overlap_bytes: usize,
    cap: usize,
    pending: Vec<u8>,
    buf: Vec<u8>,
    truncated: bool,
}

impl BoundedTailBuf {
    pub(crate) fn new(redactor: Arc<SecretRedactor>, overlap_bytes: usize, cap: usize) -> Self {
        Self {
            redactor,
            overlap_bytes,
            cap,
            pending: Vec::new(),
            buf: Vec::new(),
            truncated: false,
        }
    }

    fn push_tail_bytes(&mut self, bytes: &[u8]) {
        let cap = self.cap;
        if cap == 0 || bytes.is_empty() {
            return;
        }
        if bytes.len() >= cap {
            self.buf.clear();
            self.buf.extend_from_slice(&bytes[bytes.len() - cap..]);
            self.truncated = true;
        } else {
            let total = self.buf.len().saturating_add(bytes.len());
            if total > cap {
                self.buf.drain(..total - cap);
                self.truncated = true;
            }
            self.buf.extend_from_slice(bytes);
        }
    }

    fn flush_pending(&mut self) {
        if self.redactor.is_empty() || self.overlap_bytes == 0 {
            let drained = std::mem::take(&mut self.pending);
            self.push_tail_bytes(&drained);
            return;
        }
        // Keep trailing incomplete UTF-8 sequence (at most 3 bytes) in `carry` even when
        // an earlier invalid byte (e.g. `0xFF`) is present in `raw`.
        let raw = std::mem::take(&mut self.pending);
        let carry_len = trailing_incomplete_utf8_len(&raw);
        let prefix_len = raw.len() - carry_len;
        let carry = raw[prefix_len..].to_vec();
        let valid_prefix = String::from_utf8_lossy(&raw[..prefix_len]).into_owned();
        let redacted = self.redactor.redact_str(&valid_prefix);
        if redacted.len() <= self.overlap_bytes {
            self.pending = redacted.into_bytes();
            self.pending.extend_from_slice(&carry);
            return;
        }
        // Keep at least `overlap_bytes` at the tail (aligned backward to a UTF-8 boundary)
        // so any secret that started near the end of this chunk remains intact until EOF
        // or the next chunk arrives.
        let mut split = redacted.len() - self.overlap_bytes;
        while split > 0 && !redacted.is_char_boundary(split) {
            split -= 1;
        }
        self.push_tail_bytes(&redacted.as_bytes()[..split]);
        self.pending = redacted.as_bytes()[split..].to_vec();
        self.pending.extend_from_slice(&carry);
    }

    pub(crate) fn push(&mut self, chunk: &[u8]) {
        self.pending.extend_from_slice(chunk);
        let flush_threshold = self.overlap_bytes.saturating_add(4096);
        if self.pending.len() >= flush_threshold {
            self.flush_pending();
        }
    }

    pub(crate) fn finish(mut self) -> String {
        if !self.pending.is_empty() {
            let tail = String::from_utf8_lossy(&self.pending).into_owned();
            self.pending.fill(0);
            self.pending.clear();
            let redacted = self.redactor.redact_str(&tail);
            self.push_tail_bytes(redacted.as_bytes());
        }
        let mut start = 0usize;
        if self.truncated {
            while start < self.buf.len() && (self.buf[start] & 0b1100_0000) == 0b1000_0000 {
                start += 1;
            }
        }
        let out = String::from_utf8_lossy(&self.buf[start..]).into_owned();
        self.redactor.redact_str(&out)
    }
}

fn trailing_incomplete_utf8_len(bytes: &[u8]) -> usize {
    let max_k = bytes.len().min(3);
    for k in 1..=max_k {
        if let Err(err) = std::str::from_utf8(&bytes[bytes.len() - k..])
            && err.valid_up_to() == 0
            && err.error_len().is_none()
        {
            return k;
        }
    }
    0
}

fn spawn_tail_reader<R: Read + Send + 'static>(
    mut reader: R,
    sink: Arc<Mutex<BoundedTailBuf>>,
) -> std::thread::JoinHandle<()> {
    std::thread::spawn(move || {
        let mut chunk = [0u8; 4096];
        while let Ok(n) = reader.read(&mut chunk) {
            if n == 0 {
                break;
            }
            if let Ok(mut guard) = sink.lock() {
                guard.push(&chunk[..n]);
            }
        }
    })
}

fn join_bounded(handle: Option<std::thread::JoinHandle<()>>, budget: Duration) {
    let Some(h) = handle else {
        return;
    };
    let deadline = Instant::now() + budget;
    while !h.is_finished() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(10));
    }
    if h.is_finished() {
        let _ = h.join();
    }
}

#[cfg(unix)]
fn kill_exec_process_group(child: &mut Child) {
    let pid = child.id();
    if pid > 0 {
        let _ = Command::new("/bin/kill")
            .args(["-KILL", &format!("-{pid}")])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
    let _ = child.kill();
}

#[cfg(not(unix))]
fn kill_exec_process_group(child: &mut Child) {
    let _ = child.kill();
}

fn run_blind_exec_thread(
    command: String,
    cwd: PathBuf,
    env_pairs: ZeroingEnvPairs,
    redactor: Arc<SecretRedactor>,
    overlap_bytes: usize,
    timeout: Duration,
    reply_tx: mpsc::Sender<CliControlResponse>,
) {
    let mut cmd = Command::new("/bin/sh");
    cmd.args(["-c", &command])
        .current_dir(&cwd)
        .env_clear()
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt as _;
        cmd.process_group(0);
    }
    for (k, v) in sanitize_child_env(&[]) {
        if !is_blocked_exec_host_env(&k) {
            cmd.env(k, v);
        }
    }
    cmd.env("PATH", selt_agent::tools::bash::trusted_path());
    for (k, v) in &env_pairs.0 {
        cmd.env(k, v);
    }

    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(err) => {
            let _ = reply_tx.send(CliControlResponse::err(
                redactor.redact_str(&format!("Failed to launch command: {err}")),
            ));
            return;
        }
    };

    let out_sink = Arc::new(Mutex::new(BoundedTailBuf::new(
        Arc::clone(&redactor),
        overlap_bytes,
        EXEC_MAX_OUTPUT_BYTES,
    )));
    let err_sink = Arc::new(Mutex::new(BoundedTailBuf::new(
        Arc::clone(&redactor),
        overlap_bytes,
        EXEC_MAX_OUTPUT_BYTES,
    )));
    let out_thread = child
        .stdout
        .take()
        .map(|r| spawn_tail_reader(r, Arc::clone(&out_sink)));
    let err_thread = child
        .stderr
        .take()
        .map(|r| spawn_tail_reader(r, Arc::clone(&err_sink)));

    let deadline = Instant::now() + timeout;
    let mut timed_out = false;
    let exit_code = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status.code().unwrap_or(1),
            Ok(None) => {
                if Instant::now() >= deadline {
                    timed_out = true;
                    kill_exec_process_group(&mut child);
                    let _ = child.wait();
                    break 124;
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            Err(_) => break 1,
        }
    };

    join_bounded(out_thread, Duration::from_secs(2));
    join_bounded(err_thread, Duration::from_secs(2));
    let stdout = out_sink
        .lock()
        .map(|mut g| {
            let taken =
                std::mem::replace(&mut *g, BoundedTailBuf::new(Arc::clone(&redactor), 0, 0));
            taken.finish()
        })
        .unwrap_or_default();
    let stderr = err_sink
        .lock()
        .map(|mut g| {
            let taken =
                std::mem::replace(&mut *g, BoundedTailBuf::new(Arc::clone(&redactor), 0, 0));
            taken.finish()
        })
        .unwrap_or_default();

    let mut summary = String::new();
    if timed_out {
        summary.push_str(&format!(
            "Command timed out after {}s.\n",
            timeout.as_secs()
        ));
    }
    if !stdout.trim().is_empty() {
        summary.push_str(&stdout);
    }
    if !stderr.trim().is_empty() {
        if !summary.is_empty() && !summary.ends_with('\n') {
            summary.push('\n');
        }
        summary.push_str("stderr:\n");
        summary.push_str(&stderr);
    }
    if summary.trim().is_empty() {
        summary = format!("Command exited with status {exit_code}.");
    }

    let ok = !timed_out && exit_code == 0;
    let data = json!({
        "exitCode": exit_code,
        "timedOut": timed_out,
        "stdout": stdout,
        "stderr": stderr,
    });
    let resp = if ok {
        CliControlResponse::ok_msg(summary, Some(data))
    } else {
        CliControlResponse {
            ok: false,
            exit_code,
            message: Some(summary.clone()),
            error: Some(summary),
            data: Some(data),
        }
    };
    let _ = reply_tx.send(resp);
}

impl AppState {
    fn resolve_secret_project_and_cwd(
        &self,
        cmd: &Value,
        requires_project_root: bool,
    ) -> Result<(String, PathBuf), String> {
        let source_tid = cmd
            .get("terminalId")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let source_project_key = if let Some(tid) = source_tid {
            let Some(tab) = self.terminals.tabs.iter().find(|t| t.id == tid) else {
                return Err(format!("Unknown terminalId '{tid}'"));
            };
            Some(tab.project_key.clone())
        } else {
            None
        };
        let raw_cwd = cmd
            .get("cwd")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty());

        if let Some(raw) = raw_cwd {
            let raw_path = PathBuf::from(raw);
            if !raw_path.is_absolute() {
                return Err(format!("Refusing cwd '{raw}': path must be absolute"));
            }
            let canon_cwd = std::fs::canonicalize(raw_path).ok().filter(|p| p.is_dir());
            let matched_project = canon_cwd.as_ref().and_then(|canon| {
                self.workspace
                    .projects()
                    .iter()
                    .filter_map(|p| {
                        let canon_root =
                            std::fs::canonicalize(&p.root).unwrap_or_else(|_| p.root.clone());
                        canon
                            .starts_with(&canon_root)
                            .then_some((canon_root.as_os_str().len(), p.storage_key.clone()))
                    })
                    .max_by_key(|(len, _)| *len)
                    .map(|(_, key)| key)
            });
            if let (Some(canon), Some(matched_key)) = (canon_cwd, matched_project) {
                if let Some(src_key) = source_project_key.as_deref()
                    && src_key != crate::unsaved::GENERAL_WORKSPACE_KEY
                    && src_key != matched_key
                {
                    return Err(format!(
                        "Refusing cross-project cwd '{raw}': path escapes calling terminal's project root"
                    ));
                }
                return Ok((matched_key, canon));
            }
            if requires_project_root {
                let exists = std::path::Path::new(raw).is_dir();
                return Err(if !exists {
                    format!("Invalid cwd '{raw}': directory does not exist")
                } else {
                    format!(
                        "Refusing cwd '{raw}': path must be inside an open workspace project root"
                    )
                });
            }
        }

        let project_key = source_project_key.unwrap_or_else(|| self.active_project_key());
        let cwd = self
            .workspace
            .projects()
            .iter()
            .find(|p| p.storage_key == project_key)
            .map(|p| p.root.clone())
            .unwrap_or_else(|| self.default_terminal_cwd());
        Ok((project_key, cwd))
    }

    pub(crate) fn save_secret_provider_key_to(
        &mut self,
        handle: &str,
        provider_raw: &str,
        auth_path: PathBuf,
    ) -> CliControlResponse {
        let Some(provider) = resolve_provider_alias(provider_raw) else {
            return CliControlResponse::err(format!(
                "Unknown provider '{provider_raw}' (expected anthropic, openai, google/gemini, xai/grok, mistral, openrouter, alibaba-coding-plan, opencode-go, opencode-zen)"
            ));
        };
        let Some(raw_secret) = self.secret_vault.get_value(handle).map(ToString::to_string) else {
            return CliControlResponse::err(format!(
                "Unknown or expired secret handle '{}'",
                normalize_handle(handle)
            ));
        };
        let len = raw_secret.chars().count();
        let store = AuthStore::new(auth_path);
        match store.modify_provider(provider, false, |_| {
            Some(StoredCredential::ApiKey {
                key: raw_secret,
                extra: BTreeMap::new(),
            })
        }) {
            Ok(_) => {
                let msg = format!(
                    "Saved API key for '{}' in {} ({len} chars, mode 0600).",
                    provider.as_str(),
                    store.path().display()
                );
                self.push_toast(
                    ToastTone::Success,
                    format!("Saved {} API key blindly", provider.as_str()),
                );
                CliControlResponse::ok_msg(
                    msg,
                    Some(json!({
                        "provider": provider.as_str(),
                        "handle": normalize_handle(handle),
                        "length": len,
                    })),
                )
            }
            Err(err) => CliControlResponse::err(self.secret_vault.redact_str(&err)),
        }
    }

    pub(crate) fn handle_cli_secret_command(&mut self, pending: PendingCliCommand) {
        let cmd = &pending.command;
        let action = cmd
            .get("action")
            .and_then(Value::as_str)
            .map(|s| s.trim().to_ascii_lowercase())
            .unwrap_or_else(|| "list".to_string());
        let is_file_action = matches!(
            action.as_str(),
            "capture_env" | "write_file" | "write_env" | "replace_in_file" | "set_env"
        );
        let requires_project_root = is_file_action || action == "exec";
        let (target_project, cwd) =
            match self.resolve_secret_project_and_cwd(cmd, requires_project_root) {
                Ok(pair) => pair,
                Err(err) => {
                    let _ = pending.reply_tx.send(CliControlResponse::err(err));
                    return;
                }
            };
        let has_open_project_root = target_project != crate::unsaved::GENERAL_WORKSPACE_KEY
            && self
                .workspace
                .projects()
                .iter()
                .any(|p| p.storage_key == target_project);
        if requires_project_root && !has_open_project_root {
            let _ = pending.reply_tx.send(CliControlResponse::err(format!(
                "Refusing secret {action}: open a workspace project first"
            )));
            return;
        }
        let now = now_epoch_ms();

        match action.as_str() {
            "list" | "status" => {
                let items = self.secret_vault.list();
                let count = items.len();
                let _ = pending.reply_tx.send(CliControlResponse::ok_msg(
                    format!("{count} secret handle(s) in ephemeral RAM vault"),
                    Some(json!({ "count": count, "secrets": items })),
                ));
            }
            "capture_preview" => {
                if self.bg_clear_browser_data.is_some() {
                    let _ = pending.reply_tx.send(CliControlResponse::err(
                        "Web Preview is clearing browser data; retry in a moment",
                    ));
                    return;
                }
                let Some(selector) = cmd
                    .get("selector")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(ToString::to_string)
                else {
                    let _ = pending.reply_tx.send(CliControlResponse::err(
                        "capture_preview requires non-empty selector",
                    ));
                    return;
                };
                let preview_id = cmd
                    .get("previewId")
                    .or_else(|| cmd.get("preview_id"))
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(ToString::to_string);
                let expected_origin = cmd
                    .get("expectedOrigin")
                    .or_else(|| cmd.get("expected_origin"))
                    .and_then(Value::as_str)
                    .map(ToString::to_string);
                let terminal_id = cmd
                    .get("terminalId")
                    .or_else(|| cmd.get("terminal_id"))
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(ToString::to_string);
                let label = cmd
                    .get("label")
                    .and_then(Value::as_str)
                    .unwrap_or("preview secret")
                    .to_string();
                let requested_prop = cmd
                    .get("property")
                    .and_then(Value::as_str)
                    .map(|s| s.trim().to_ascii_lowercase());

                let remaining_props = match requested_prop.as_deref() {
                    Some("text") => VecDeque::from([PreviewGetProperty::Text]),
                    Some("value") => VecDeque::from([PreviewGetProperty::Value]),
                    _ => VecDeque::from([PreviewGetProperty::Value, PreviewGetProperty::Text]),
                };
                self.dispatch_secret_capture_step(
                    selector,
                    preview_id,
                    target_project,
                    expected_origin,
                    terminal_id,
                    label,
                    remaining_props,
                    None,
                    pending.reply_tx,
                );
            }
            "capture_clipboard" => {
                let _ = self.prune_stale_clipboard_reads(CLIPBOARD_READ_TIMEOUT);
                let label = cmd
                    .get("label")
                    .and_then(Value::as_str)
                    .unwrap_or("clipboard secret")
                    .to_string();
                let clear_clipboard = cmd
                    .get("clearClipboard")
                    .or_else(|| cmd.get("clear_clipboard"))
                    .and_then(Value::as_bool)
                    .unwrap_or(true);
                self.pending_secret_clipboard_reads
                    .push(PendingSecretClipboardRead {
                        label,
                        clear_clipboard,
                        requested_at: Instant::now(),
                        reply_tx: pending.reply_tx,
                    });
            }
            "capture_env" => {
                let Some(key) = cmd.get("key").and_then(Value::as_str).map(str::trim) else {
                    let _ = pending
                        .reply_tx
                        .send(CliControlResponse::err("capture_env requires env var key"));
                    return;
                };
                let file = cmd
                    .get("file")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .unwrap_or(".env");
                let label = cmd
                    .get("label")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .unwrap_or(key);
                match read_env_file_value(&cwd, file, key) {
                    Ok(raw) => {
                        match self
                            .secret_vault
                            .store(label, format!("env:{file}"), &raw, now)
                        {
                            Ok(meta) => {
                                let _ = pending.reply_tx.send(CliControlResponse::ok_msg(
                                format!(
                                    "Captured '{}' from {} into RAM vault as {} ({} chars, sha256:{}). Use {} or handle '{}' — raw value is hidden.",
                                    key,
                                    file,
                                    meta.handle,
                                    meta.length,
                                    meta.sha256_prefix,
                                    meta.token,
                                    meta.handle
                                ),
                                serde_json::to_value(&meta).ok(),
                            ));
                            }
                            Err(err) => {
                                let _ = pending.reply_tx.send(CliControlResponse::err(err));
                            }
                        }
                    }
                    Err(err) => {
                        let _ = pending
                            .reply_tx
                            .send(CliControlResponse::err(self.secret_vault.redact_str(&err)));
                    }
                }
            }
            "write_file" => {
                let Some(file) = cmd
                    .get("file")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                else {
                    let _ = pending
                        .reply_tx
                        .send(CliControlResponse::err("write_file requires file"));
                    return;
                };
                let Some(template) = cmd.get("content").and_then(Value::as_str) else {
                    let _ = pending
                        .reply_tx
                        .send(CliControlResponse::err("write_file requires content"));
                    return;
                };
                let (resolved, used) = match self.secret_vault.resolve_tokens(template) {
                    Ok(v) => v,
                    Err(err) => {
                        let _ = pending.reply_tx.send(CliControlResponse::err(err));
                        return;
                    }
                };
                if used.is_empty() {
                    let _ = pending.reply_tx.send(CliControlResponse::err(
                        "write_file content must reference at least one {{secret:sec_...}} handle",
                    ));
                    return;
                }
                let lease = match self.leases.acquire(&cwd, "secret-write-file") {
                    Ok(l) => l,
                    Err(err) => {
                        let _ = pending
                            .reply_tx
                            .send(CliControlResponse::err(err.to_string()));
                        return;
                    }
                };
                let res = write_secret_file(&cwd, file, &resolved);
                self.leases.release(&lease);
                match res {
                    Ok(report) => {
                        let warn = if report.gitignored {
                            ""
                        } else {
                            " (warning: file is not matched by .gitignore)"
                        };
                        let msg = format!(
                            "Wrote {} blindly with {} secret handle(s) ({} bytes, mode 0600){warn}.",
                            report.file,
                            used.len(),
                            report.bytes_written
                        );
                        self.push_toast(
                            ToastTone::Success,
                            format!("Wrote {} blindly with secret(s)", report.file),
                        );
                        let _ = pending.reply_tx.send(CliControlResponse::ok_msg(
                            msg,
                            serde_json::to_value(&report).ok(),
                        ));
                    }
                    Err(err) => {
                        let _ = pending
                            .reply_tx
                            .send(CliControlResponse::err(self.secret_vault.redact_str(&err)));
                    }
                }
            }
            "replace_in_file" => {
                let Some(file) = cmd
                    .get("file")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                else {
                    let _ = pending
                        .reply_tx
                        .send(CliControlResponse::err("replace_in_file requires file"));
                    return;
                };
                let Some(target) = cmd
                    .get("target")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                else {
                    let _ = pending
                        .reply_tx
                        .send(CliControlResponse::err("replace_in_file requires target"));
                    return;
                };
                let Some(replacement_tpl) = cmd.get("replacement").and_then(Value::as_str) else {
                    let _ = pending.reply_tx.send(CliControlResponse::err(
                        "replace_in_file requires replacement",
                    ));
                    return;
                };
                let (resolved, used) = match self.secret_vault.resolve_tokens(replacement_tpl) {
                    Ok(v) => v,
                    Err(err) => {
                        let _ = pending.reply_tx.send(CliControlResponse::err(err));
                        return;
                    }
                };
                if used.is_empty() {
                    let _ = pending.reply_tx.send(CliControlResponse::err(
                        "replace_in_file replacement must reference at least one {{secret:sec_...}} handle",
                    ));
                    return;
                }
                let lease = match self.leases.acquire(&cwd, "secret-replace-file") {
                    Ok(l) => l,
                    Err(err) => {
                        let _ = pending
                            .reply_tx
                            .send(CliControlResponse::err(err.to_string()));
                        return;
                    }
                };
                let replace_all = cmd
                    .get("replaceAll")
                    .or_else(|| cmd.get("replace_all"))
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                let res = replace_in_secret_file(&cwd, file, target, &resolved, replace_all);
                self.leases.release(&lease);
                match res {
                    Ok(report) => {
                        let warn = if report.gitignored {
                            ""
                        } else {
                            " (warning: file is not matched by .gitignore)"
                        };
                        let msg = format!(
                            "Replaced {} occurrence(s) in {} blindly using {} secret handle(s) (mode 0600){warn}.",
                            report.replacements,
                            report.file,
                            used.len()
                        );
                        self.push_toast(
                            ToastTone::Success,
                            format!("Injected secret into {} blindly", report.file),
                        );
                        let _ = pending.reply_tx.send(CliControlResponse::ok_msg(
                            msg,
                            serde_json::to_value(&report).ok(),
                        ));
                    }
                    Err(err) => {
                        let _ = pending
                            .reply_tx
                            .send(CliControlResponse::err(self.secret_vault.redact_str(&err)));
                    }
                }
            }
            "fill_preview" => {
                if self.bg_clear_browser_data.is_some() {
                    let _ = pending.reply_tx.send(CliControlResponse::err(
                        "Web Preview is clearing browser data; retry in a moment",
                    ));
                    return;
                }
                let Some(handle) = cmd.get("handle").and_then(Value::as_str) else {
                    let _ = pending
                        .reply_tx
                        .send(CliControlResponse::err("fill_preview requires handle"));
                    return;
                };
                let Some(selector) = cmd
                    .get("selector")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(ToString::to_string)
                else {
                    let _ = pending
                        .reply_tx
                        .send(CliControlResponse::err("fill_preview requires selector"));
                    return;
                };
                let Some(raw_secret) = self.secret_vault.get_value(handle).map(ToString::to_string)
                else {
                    let _ = pending.reply_tx.send(CliControlResponse::err(format!(
                        "Unknown or expired secret handle '{}'",
                        normalize_handle(handle)
                    )));
                    return;
                };
                let preview_id = cmd
                    .get("previewId")
                    .or_else(|| cmd.get("preview_id"))
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(ToString::to_string);
                let expected_origin = cmd
                    .get("expectedOrigin")
                    .or_else(|| cmd.get("expected_origin"))
                    .and_then(Value::as_str);
                let terminal_id = cmd
                    .get("terminalId")
                    .or_else(|| cmd.get("terminal_id"))
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty());
                let use_type = cmd
                    .get("mode")
                    .and_then(Value::as_str)
                    .is_some_and(|m| m.eq_ignore_ascii_case("type"));
                let req = if use_type {
                    PreviewAgentRequest::Type {
                        selector: selector.clone(),
                        text: raw_secret,
                        preview_id,
                    }
                } else {
                    PreviewAgentRequest::Fill {
                        selector: selector.clone(),
                        text: raw_secret,
                        preview_id,
                    }
                };
                if self.bg_wake.is_some() {
                    match self.previews.submit_agent_rpc(
                        req,
                        Some(&target_project),
                        expected_origin,
                        terminal_id,
                    ) {
                        Ok(rpc_id) => {
                            self.bg_preview_rpc.insert(
                                rpc_id,
                                PendingPreviewRpc::SecretFill {
                                    selector,
                                    handle: handle.to_string(),
                                    target_project,
                                    reply_tx: pending.reply_tx,
                                },
                            );
                        }
                        Err(resp) => {
                            self.finish_secret_fill_preview(
                                &selector,
                                handle,
                                resp,
                                pending.reply_tx,
                            );
                        }
                    }
                    return;
                }
                let resp = self.previews.handle_agent_request_with_context(
                    req,
                    Some(&target_project),
                    expected_origin,
                    terminal_id,
                );
                self.finish_secret_fill_preview(&selector, handle, resp, pending.reply_tx);
            }
            "set_env" => {
                let Some(handle) = cmd.get("handle").and_then(Value::as_str) else {
                    let _ = pending
                        .reply_tx
                        .send(CliControlResponse::err("set_env requires handle"));
                    return;
                };
                let Some(key) = cmd.get("key").and_then(Value::as_str).map(str::trim) else {
                    let _ = pending
                        .reply_tx
                        .send(CliControlResponse::err("set_env requires env var key"));
                    return;
                };
                let file = cmd
                    .get("file")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .unwrap_or(".env");
                let Some(raw_secret) = self.secret_vault.get_value(handle).map(ToString::to_string)
                else {
                    let _ = pending.reply_tx.send(CliControlResponse::err(format!(
                        "Unknown or expired secret handle '{}'",
                        normalize_handle(handle)
                    )));
                    return;
                };
                let lease = match self.leases.acquire(&cwd, "secret-set-env") {
                    Ok(l) => l,
                    Err(err) => {
                        let _ = pending
                            .reply_tx
                            .send(CliControlResponse::err(err.to_string()));
                        return;
                    }
                };
                let res = upsert_env_file(&cwd, file, key, &raw_secret);
                self.leases.release(&lease);
                match res {
                    Ok(report) => {
                        let verb = if report.updated_existing {
                            "Updated"
                        } else {
                            "Set"
                        };
                        let warn = if report.gitignored {
                            ""
                        } else {
                            " (warning: file is not matched by .gitignore)"
                        };
                        let msg = format!(
                            "{verb} {} in {} ({} chars, mode 0600){warn}.",
                            report.key, report.file, report.value_length
                        );
                        self.push_toast(
                            ToastTone::Success,
                            format!("{verb} {} in {} blindly", report.key, report.file),
                        );
                        let _ = pending.reply_tx.send(CliControlResponse::ok_msg(
                            msg,
                            serde_json::to_value(&report).ok(),
                        ));
                    }
                    Err(err) => {
                        let _ = pending
                            .reply_tx
                            .send(CliControlResponse::err(self.secret_vault.redact_str(&err)));
                    }
                }
            }
            "save_provider_key" => {
                let Some(handle) = cmd.get("handle").and_then(Value::as_str) else {
                    let _ = pending
                        .reply_tx
                        .send(CliControlResponse::err("save_provider_key requires handle"));
                    return;
                };
                let Some(provider) = cmd.get("provider").and_then(Value::as_str) else {
                    let _ = pending.reply_tx.send(CliControlResponse::err(
                        "save_provider_key requires provider",
                    ));
                    return;
                };
                let Some(auth_path) = default_auth_path() else {
                    let _ = pending.reply_tx.send(CliControlResponse::err(
                        "Unable to determine ~/.selt/agent/auth.json path",
                    ));
                    return;
                };
                let resp = self.save_secret_provider_key_to(handle, provider, auth_path);
                let _ = pending.reply_tx.send(resp);
            }
            "exec" => {
                let Some(command) = cmd
                    .get("command")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(ToString::to_string)
                else {
                    let _ = pending
                        .reply_tx
                        .send(CliControlResponse::err("exec requires non-empty command"));
                    return;
                };
                let Some(env_map) = cmd.get("env").and_then(Value::as_object) else {
                    let _ = pending.reply_tx.send(CliControlResponse::err(
                        "exec requires 'env' mapping of ENV_VAR -> secret handle",
                    ));
                    return;
                };
                if env_map.is_empty() {
                    let _ = pending.reply_tx.send(CliControlResponse::err(
                        "exec 'env' mapping must contain at least one secret handle",
                    ));
                    return;
                }
                let mut pairs = Vec::with_capacity(env_map.len());
                for (var_name, handle_val) in env_map {
                    if !is_valid_env_var_name(var_name) {
                        let _ = pending.reply_tx.send(CliControlResponse::err(format!(
                            "Invalid env variable name '{var_name}'"
                        )));
                        return;
                    }
                    if is_blocked_secret_env_name(var_name) {
                        let _ = pending.reply_tx.send(CliControlResponse::err(format!(
                            "Refusing to overwrite protected environment variable '{var_name}'"
                        )));
                        return;
                    }
                    let Some(handle_str) = handle_val.as_str() else {
                        let _ = pending.reply_tx.send(CliControlResponse::err(format!(
                            "Handle for '{var_name}' must be a string"
                        )));
                        return;
                    };
                    let Some(raw) = self
                        .secret_vault
                        .get_value(handle_str)
                        .map(ToString::to_string)
                    else {
                        let _ = pending.reply_tx.send(CliControlResponse::err(format!(
                            "Unknown or expired secret handle '{}'",
                            normalize_handle(handle_str)
                        )));
                        return;
                    };
                    pairs.push((var_name.clone(), raw));
                }
                let timeout_s = cmd
                    .get("timeoutS")
                    .or_else(|| cmd.get("timeout_s"))
                    .and_then(Value::as_u64)
                    .unwrap_or(EXEC_DEFAULT_TIMEOUT_S)
                    .clamp(1, EXEC_MAX_TIMEOUT_S);
                let redactor = Arc::new(self.secret_vault.redactor());
                let overlap_bytes = compute_vault_redaction_overlap(&self.secret_vault);
                let reply_tx = pending.reply_tx;
                std::thread::spawn(move || {
                    run_blind_exec_thread(
                        command,
                        cwd,
                        ZeroingEnvPairs(pairs),
                        redactor,
                        overlap_bytes,
                        Duration::from_secs(timeout_s),
                        reply_tx,
                    );
                });
            }
            "copy_to_clipboard" => {
                let Some(handle) = cmd.get("handle").and_then(Value::as_str) else {
                    let _ = pending
                        .reply_tx
                        .send(CliControlResponse::err("copy_to_clipboard requires handle"));
                    return;
                };
                let Some(raw) = self.secret_vault.get_value(handle).map(ToString::to_string) else {
                    let _ = pending.reply_tx.send(CliControlResponse::err(format!(
                        "Unknown or expired secret handle '{}'",
                        normalize_handle(handle)
                    )));
                    return;
                };
                let sha256_hex = selt_runtime::timeline::content_sha256_hex(raw.as_bytes());
                self.pending_secret_clipboard_writes.push(raw);
                self.schedule_secret_clipboard_clear(sha256_hex);
                let _ = pending.reply_tx.send(CliControlResponse::ok_msg(
                    format!(
                        "Copied secret {} to the system clipboard (auto-clears in {}s if unchanged).",
                        normalize_handle(handle),
                        CLIPBOARD_CLEAR_TTL.as_secs()
                    ),
                    Some(json!({
                        "handle": normalize_handle(handle),
                        "clearAfterSeconds": CLIPBOARD_CLEAR_TTL.as_secs(),
                    })),
                ));
            }
            "delete" => {
                let Some(handle) = cmd.get("handle").and_then(Value::as_str) else {
                    let _ = pending
                        .reply_tx
                        .send(CliControlResponse::err("delete requires handle"));
                    return;
                };
                if self.secret_vault.remove(handle) {
                    let _ = pending.reply_tx.send(CliControlResponse::ok_msg(
                        format!("Wiped secret {} from RAM vault.", normalize_handle(handle)),
                        None,
                    ));
                } else {
                    let _ = pending.reply_tx.send(CliControlResponse::err(format!(
                        "Unknown secret handle '{}'",
                        normalize_handle(handle)
                    )));
                }
            }
            "clear" => {
                let n = self.secret_vault.clear();
                let _ = pending.reply_tx.send(CliControlResponse::ok_msg(
                    format!("Wiped {n} secret(s) from RAM vault."),
                    Some(json!({ "cleared": n })),
                ));
            }
            other => {
                let _ = pending.reply_tx.send(CliControlResponse::err(format!(
                    "Unknown secret action '{other}'"
                )));
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn dispatch_secret_capture_step(
        &mut self,
        selector: String,
        preview_id: Option<String>,
        target_project: String,
        expected_origin: Option<String>,
        terminal_id: Option<String>,
        label: String,
        mut remaining_props: VecDeque<PreviewGetProperty>,
        last_err: Option<String>,
        reply_tx: mpsc::Sender<CliControlResponse>,
    ) {
        let Some(prop) = remaining_props.pop_front() else {
            let err = last_err
                .unwrap_or_else(|| format!("No non-empty secret found at selector '{selector}'"));
            self.finish_secret_capture_preview(&label, Err(err), reply_tx);
            return;
        };
        let req = PreviewAgentRequest::Get {
            property: prop,
            selector: Some(selector.clone()),
            preview_id: preview_id.clone(),
        };
        if self.bg_wake.is_some() {
            match self.previews.submit_agent_rpc(
                req,
                Some(&target_project),
                expected_origin.as_deref(),
                terminal_id.as_deref(),
            ) {
                Ok(rpc_id) => {
                    self.bg_preview_rpc.insert(
                        rpc_id,
                        PendingPreviewRpc::SecretCapture {
                            selector,
                            preview_id,
                            target_project,
                            expected_origin,
                            terminal_id,
                            label,
                            remaining_props,
                            last_err,
                            reply_tx,
                        },
                    );
                }
                Err(resp) => {
                    self.handle_secret_capture_step_response(
                        selector,
                        preview_id,
                        target_project,
                        expected_origin,
                        terminal_id,
                        label,
                        remaining_props,
                        last_err,
                        resp,
                        reply_tx,
                    );
                }
            }
            return;
        }
        let resp = self.previews.handle_agent_request_with_context(
            req,
            Some(&target_project),
            expected_origin.as_deref(),
            terminal_id.as_deref(),
        );
        self.handle_secret_capture_step_response(
            selector,
            preview_id,
            target_project,
            expected_origin,
            terminal_id,
            label,
            remaining_props,
            last_err,
            resp,
            reply_tx,
        );
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn handle_secret_capture_step_response(
        &mut self,
        selector: String,
        preview_id: Option<String>,
        target_project: String,
        expected_origin: Option<String>,
        terminal_id: Option<String>,
        label: String,
        remaining_props: VecDeque<PreviewGetProperty>,
        mut last_err: Option<String>,
        resp: selt_shared::web_preview::PreviewAgentResponse,
        reply_tx: mpsc::Sender<CliControlResponse>,
    ) {
        if resp.ok {
            if resp
                .data
                .as_ref()
                .and_then(|d| d.get("masked").and_then(Value::as_bool))
                == Some(true)
            {
                self.finish_secret_capture_preview(
                    &label,
                    Err("Target input is masked (type=password); reveal it first or click the page's Copy button and use capture_clipboard".to_string()),
                    reply_tx,
                );
                return;
            } else {
                let val = resp
                    .data
                    .as_ref()
                    .and_then(|d| d.get("value").and_then(Value::as_str))
                    .map(str::trim)
                    .unwrap_or("");
                if !val.is_empty() {
                    self.finish_secret_capture_preview(&label, Ok(val.to_string()), reply_tx);
                    return;
                }
            }
        } else if let Some(err) = resp.error {
            last_err = Some(err);
        }

        if remaining_props.is_empty() {
            let err = last_err
                .unwrap_or_else(|| format!("No non-empty secret found at selector '{selector}'"));
            self.finish_secret_capture_preview(&label, Err(err), reply_tx);
        } else {
            self.dispatch_secret_capture_step(
                selector,
                preview_id,
                target_project,
                expected_origin,
                terminal_id,
                label,
                remaining_props,
                last_err,
                reply_tx,
            );
        }
    }

    pub(crate) fn schedule_secret_clipboard_clear(&mut self, sha256_hex: String) {
        self.secret_clipboard_clear = Some(PendingSecretClipboardClear {
            sha256_hex,
            expires_at: Instant::now() + CLIPBOARD_CLEAR_TTL,
        });
        #[cfg(not(test))]
        if let Some(wake) = self.bg_wake.clone() {
            let _ = std::thread::Builder::new()
                .name("selt-clip-ttl".into())
                .spawn(move || {
                    std::thread::sleep(CLIPBOARD_CLEAR_TTL + Duration::from_millis(50));
                    wake();
                });
        }
    }

    pub(crate) fn prune_stale_clipboard_reads(&mut self, max_age: Duration) -> bool {
        if self.pending_secret_clipboard_reads.is_empty() {
            return false;
        }
        let now = Instant::now();
        let mut kept = Vec::with_capacity(self.pending_secret_clipboard_reads.len());
        let mut pruned = false;
        for req in self.pending_secret_clipboard_reads.drain(..) {
            if now.saturating_duration_since(req.requested_at) >= max_age {
                let _ = req.reply_tx.send(CliControlResponse::err(
                    "Clipboard capture request expired before the clipboard could be read",
                ));
                pruned = true;
            } else {
                kept.push(req);
            }
        }
        self.pending_secret_clipboard_reads = kept;
        pruned
    }

    pub(crate) fn poll_secret_clipboard_clear(&mut self) -> bool {
        let mut changed = self.prune_stale_clipboard_reads(CLIPBOARD_READ_TIMEOUT);
        if let Some(entry) = self.secret_clipboard_clear.as_ref()
            && Instant::now() >= entry.expires_at
        {
            let expired = self.secret_clipboard_clear.take().unwrap();
            #[cfg(not(test))]
            if self.bg_wake.is_some() {
                let hash = expired.sha256_hex;
                let _ = std::thread::Builder::new()
                    .name("selt-clip-clear".into())
                    .spawn(move || clear_os_clipboard_if_matches_hash(&hash));
            }
            #[cfg(test)]
            let _ = expired;
            changed = true;
        }
        changed
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tests::temp_dir;
    use selt_runtime::secret_vault::SecretVault;
    use std::fs;
    use std::sync::mpsc;

    #[test]
    fn is_blocked_secret_env_name_blocks_dangerous_overrides() {
        for blocked in [
            "PATH",
            "path",
            "LD_PRELOAD",
            "LD_LIBRARY_PATH",
            "DYLD_INSERT_LIBRARIES",
            "DYLD_FRAMEWORK_PATH",
            "BASH_ENV",
            "ENV",
            "NODE_OPTIONS",
            "PYTHONSTARTUP",
            "RUBYOPT",
            "PERL5OPT",
            "IFS",
            "SHELLOPTS",
            "PS4",
            "SELT_CLI_TOKEN",
            "PI_SESSION_ID",
            "BASH_FUNC_evil%%",
            "CARGO_RUSTC_WRAPPER",
            "RUSTC_WRAPPER",
            "RUSTC_WORKSPACE_WRAPPER",
            "CARGO_BUILD_RUSTC_WRAPPER",
            "RUSTC",
            "GIT_ASKPASS",
            "SSH_ASKPASS",
            "GIT_CONFIG_PARAMETERS",
            "GIT_CONFIG_COUNT",
        ] {
            assert!(
                is_blocked_secret_env_name(blocked),
                "{blocked} must be blocked in secret exec env_map"
            );
        }
        for allowed in ["STRIPE_API_KEY", "GITHUB_TOKEN", "DATABASE_URL", "API_KEY"] {
            assert!(
                !is_blocked_secret_env_name(allowed),
                "{allowed} must be allowed in secret exec env_map"
            );
        }
    }

    #[test]
    fn bounded_tail_buf_redacts_secret_straddling_truncation_boundary() {
        let mut vault = SecretVault::default();
        let secret = "selt_fixture_boundary_secret_9876543210_ABCDEF";
        let _meta = vault
            .store("stripe", "test", secret, 1_000)
            .expect("store secret");
        let redactor = Arc::new(vault.redactor());
        let overlap = compute_vault_redaction_overlap(&vault);
        let mut buf = BoundedTailBuf::new(redactor, overlap, EXEC_MAX_OUTPUT_BYTES);

        // Stream 30 KiB before the secret so it is far past the 20 KiB cap, then place the secret
        // directly across chunk and tail-cap boundaries, then stream more trailing bytes.
        let pad_before = vec![b'a'; 20_470];
        buf.push(&pad_before);
        // Split the secret across two small chunks to verify overlap redaction too.
        let (first_half, second_half) = secret.as_bytes().split_at(17);
        buf.push(first_half);
        buf.push(second_half);
        // Push another secret right at the end of the 20 KiB tail window.
        let pad_mid = vec![b'b'; 19_000];
        buf.push(&pad_mid);
        buf.push(b"tail=");
        buf.push(first_half);
        buf.push(second_half);
        buf.push(b"\n");

        let truncated = buf.truncated;
        let text = buf.finish();
        assert!(truncated, "output exceeding 20 KiB must be truncated");
        assert!(
            text.len() <= EXEC_MAX_OUTPUT_BYTES,
            "bounded tail must respect 20 KiB cap, got {} bytes",
            text.len()
        );
        assert!(
            !text.contains(secret)
                && !text.contains("selt_fixture_boundary")
                && !text.contains("9876543210_ABCDEF"),
            "no secret prefix/suffix may leak across truncation boundary: {text}"
        );
        assert!(
            text.contains("[REDACTED:"),
            "tail output must retain redaction marker"
        );
    }

    #[test]
    fn secret_exec_blocks_dangerous_env_and_cross_project_cwd() {
        let data_dir = temp_dir("sec-broker-data");
        let proj_a = temp_dir("sec-broker-proj-a");
        let proj_b = temp_dir("sec-broker-proj-b");
        let outside = temp_dir("sec-broker-outside");
        fs::create_dir_all(&proj_a).unwrap();
        fs::create_dir_all(&proj_b).unwrap();
        fs::create_dir_all(&outside).unwrap();

        let mut state = AppState::with_data_dir(data_dir.clone());
        state.open_project_dir(&proj_a).unwrap();
        let term_a = state.terminals.seed_demo_tab("agent-a", b"");
        state.open_project_dir(&proj_b).unwrap();

        let meta = state
            .secret_vault
            .store("token", "test", "super_secret_token_value_1234", 1_000)
            .unwrap();

        // 1. Reject dangerous env override (`LD_PRELOAD`)
        let (tx, rx) = mpsc::channel();
        state.handle_cli_secret_command(PendingCliCommand {
            command: json!({
                "type": "secret",
                "action": "exec",
                "command": "true",
                "env": { "LD_PRELOAD": meta.handle },
            }),
            reply_tx: tx,
        });
        let resp = rx.recv().unwrap();
        assert!(!resp.ok, "LD_PRELOAD env override must be rejected");
        assert!(
            resp.error
                .as_deref()
                .unwrap_or("")
                .contains("protected environment variable"),
            "unexpected error: {:?}",
            resp.error
        );

        // 2. Reject cwd outside open project roots
        let (tx, rx) = mpsc::channel();
        state.handle_cli_secret_command(PendingCliCommand {
            command: json!({
                "type": "secret",
                "action": "exec",
                "command": "true",
                "cwd": outside.to_string_lossy(),
                "env": { "MY_TOKEN": meta.handle },
            }),
            reply_tx: tx,
        });
        let resp = rx.recv().unwrap();
        assert!(!resp.ok, "cwd outside open projects must be rejected");
        assert!(
            resp.error
                .as_deref()
                .unwrap_or("")
                .contains("open workspace project"),
            "unexpected error: {:?}",
            resp.error
        );

        // 3. Reject cross-project cwd escape when terminalId belongs to project A
        let (tx, rx) = mpsc::channel();
        state.handle_cli_secret_command(PendingCliCommand {
            command: json!({
                "type": "secret",
                "action": "exec",
                "command": "true",
                "terminalId": term_a,
                "cwd": proj_b.to_string_lossy(),
                "env": { "MY_TOKEN": meta.handle },
            }),
            reply_tx: tx,
        });
        let resp = rx.recv().unwrap();
        assert!(
            !resp.ok,
            "cross-project cwd from project A terminal into project B must be rejected"
        );
        assert!(
            resp.error.as_deref().unwrap_or("").contains("project"),
            "unexpected error: {:?}",
            resp.error
        );

        let _ = fs::remove_dir_all(&data_dir);
        let _ = fs::remove_dir_all(&proj_a);
        let _ = fs::remove_dir_all(&proj_b);
        let _ = fs::remove_dir_all(&outside);
    }

    #[test]
    fn bounded_tail_buf_preserves_split_utf8_secret_after_invalid_byte() {
        let mut vault = SecretVault::default();
        let secret = "selt_fixture_café_€_🔑_secret_9876543210";
        let _meta = vault
            .store("utf8-tok", "test", secret, 1_000)
            .expect("store utf8 secret");
        let redactor = Arc::new(vault.redactor());
        let overlap = compute_vault_redaction_overlap(&vault);
        let mut buf = BoundedTailBuf::new(redactor, overlap, EXEC_MAX_OUTPUT_BYTES);

        // Construct chunk 1 with an earlier invalid 0xFF byte, padding past the flush threshold,
        // and the first half of the UTF-8 secret ending mid-codepoint on `🔑` (F0 9F 94 91 -> F0 9F).
        let secret_bytes = secret.as_bytes();
        let emoji_start = secret.find('🔑').unwrap();
        let split_at = emoji_start + 2; // inside the 4-byte UTF-8 sequence
        let mut chunk1 = vec![0xFFu8];
        chunk1.extend(std::iter::repeat_n(b'x', overlap + 4096));
        chunk1.extend_from_slice(&secret_bytes[..split_at]);

        buf.push(&chunk1);
        buf.push(&secret_bytes[split_at..]);
        buf.push(b"\n");

        let out = buf.finish();
        assert!(
            !out.contains(secret)
                && !out.contains("selt_fixture_café")
                && !out.contains("9876543210"),
            "UTF-8 secret split across chunk boundary after 0xFF must be fully redacted: {out}"
        );
        assert!(
            out.contains("[REDACTED:"),
            "expected redaction marker in output: {out}"
        );
    }

    #[test]
    fn secret_broker_rejects_relative_cwd_unknown_terminal_and_general_workspace_file_actions() {
        let data_dir = temp_dir("sec-broker-gaps-data");
        let proj = temp_dir("sec-broker-gaps-proj");
        fs::create_dir_all(&proj).unwrap();

        let mut state = AppState::with_data_dir(data_dir.clone());
        let meta = state
            .secret_vault
            .store("tok", "test", "super_secret_value_abc123", 1_000)
            .unwrap();

        // 1. Refuse file-reading/mutating actions when no open workspace project (General workspace).
        for (action, extra) in [
            ("capture_env", json!({ "key": "API_KEY", "file": ".env" })),
            (
                "write_file",
                json!({ "file": ".env.local", "content": format!("K={}\n", meta.token) }),
            ),
            (
                "replace_in_file",
                json!({ "file": ".env", "target": "X", "replacement": meta.token }),
            ),
            (
                "set_env",
                json!({ "handle": meta.handle, "key": "API_KEY", "file": ".env" }),
            ),
        ] {
            let mut cmd = json!({ "type": "secret", "action": action });
            if let (Some(dst), Some(src)) = (cmd.as_object_mut(), extra.as_object()) {
                for (k, v) in src {
                    dst.insert(k.clone(), v.clone());
                }
            }
            let (tx, rx) = mpsc::channel();
            state.handle_cli_secret_command(PendingCliCommand {
                command: cmd,
                reply_tx: tx,
            });
            let resp = rx.recv().unwrap();
            assert!(
                !resp.ok,
                "action '{action}' must be refused in General workspace without an open project"
            );
        }

        // Open a project so cwd / terminalId checks can run.
        state.open_project_dir(&proj).unwrap();

        // 2. Reject relative cwd.
        let (tx, rx) = mpsc::channel();
        state.handle_cli_secret_command(PendingCliCommand {
            command: json!({
                "type": "secret",
                "action": "list",
                "cwd": ".",
            }),
            reply_tx: tx,
        });
        let resp = rx.recv().unwrap();
        assert!(!resp.ok, "non-absolute cwd must be rejected");
        assert!(
            resp.error.as_deref().unwrap_or("").contains("absolute"),
            "unexpected error: {:?}",
            resp.error
        );

        // 3. Reject unknown non-empty terminalId.
        let (tx, rx) = mpsc::channel();
        state.handle_cli_secret_command(PendingCliCommand {
            command: json!({
                "type": "secret",
                "action": "list",
                "terminalId": "term-nonexistent-999",
            }),
            reply_tx: tx,
        });
        let resp = rx.recv().unwrap();
        assert!(!resp.ok, "unknown non-empty terminalId must be rejected");
        assert!(
            resp.error
                .as_deref()
                .unwrap_or("")
                .contains("Unknown terminalId"),
            "unexpected error: {:?}",
            resp.error
        );

        let _ = fs::remove_dir_all(&data_dir);
        let _ = fs::remove_dir_all(&proj);
    }

    #[test]
    fn general_workspace_allows_non_file_secret_actions_and_refuses_write_env() {
        let data_dir = temp_dir("sec-broker-gen-data");
        let outside = temp_dir("sec-broker-gen-outside");
        fs::create_dir_all(&outside).unwrap();

        let mut state = AppState::with_data_dir(data_dir.clone());
        let meta = state
            .secret_vault
            .store("tok", "test", "general_ws_secret_9876", 1_000)
            .unwrap();

        // `write_env` must be refused in General workspace.
        let (tx, rx) = mpsc::channel();
        state.handle_cli_secret_command(PendingCliCommand {
            command: json!({
                "type": "secret",
                "action": "write_env",
                "key": "API_KEY",
                "handle": meta.handle,
            }),
            reply_tx: tx,
        });
        assert!(
            !rx.recv().unwrap().ok,
            "write_env must be refused in General workspace"
        );

        // Non-file actions must succeed in General workspace even with an outside absolute cwd.
        let outside_str = outside.to_string_lossy().into_owned();
        for action in ["list", "status"] {
            let (tx, rx) = mpsc::channel();
            state.handle_cli_secret_command(PendingCliCommand {
                command: json!({ "type": "secret", "action": action, "cwd": outside_str }),
                reply_tx: tx,
            });
            let resp = rx.recv().unwrap();
            assert!(
                resp.ok,
                "{action} should succeed in General workspace: {:?}",
                resp.error
            );
        }

        // `capture_clipboard` queues without rejecting outside cwd.
        let (tx, _rx) = mpsc::channel();
        state.handle_cli_secret_command(PendingCliCommand {
            command: json!({
                "type": "secret",
                "action": "capture_clipboard",
                "label": "clip",
                "cwd": outside_str,
            }),
            reply_tx: tx,
        });
        assert_eq!(state.pending_secret_clipboard_reads.len(), 1);
        state.pending_secret_clipboard_reads.clear();

        // `copy_to_clipboard` succeeds and arms the 30s TTL auto-clear hash.
        let (tx, rx) = mpsc::channel();
        state.handle_cli_secret_command(PendingCliCommand {
            command: json!({
                "type": "secret",
                "action": "copy_to_clipboard",
                "handle": meta.handle,
                "cwd": outside_str,
            }),
            reply_tx: tx,
        });
        assert!(rx.recv().unwrap().ok);
        let clear = state
            .secret_clipboard_clear
            .as_ref()
            .expect("copy_to_clipboard must schedule TTL auto-clear");
        let expected_hash = selt_runtime::timeline::content_sha256_hex(b"general_ws_secret_9876");
        assert_eq!(clear.sha256_hex, expected_hash);
        assert!(should_clear_clipboard_for_hash(
            &expected_hash,
            "general_ws_secret_9876"
        ));
        assert!(!should_clear_clipboard_for_hash(
            &expected_hash,
            "user copied something else"
        ));
        assert!(!should_clear_clipboard_for_hash(&expected_hash, ""));

        // `delete` and `clear` succeed in General workspace.
        let (tx, rx) = mpsc::channel();
        state.handle_cli_secret_command(PendingCliCommand {
            command: json!({
                "type": "secret",
                "action": "delete",
                "handle": meta.handle,
                "cwd": outside_str,
            }),
            reply_tx: tx,
        });
        assert!(rx.recv().unwrap().ok);

        let (tx, rx) = mpsc::channel();
        state.handle_cli_secret_command(PendingCliCommand {
            command: json!({ "type": "secret", "action": "clear", "cwd": outside_str }),
            reply_tx: tx,
        });
        assert!(rx.recv().unwrap().ok);

        let _ = fs::remove_dir_all(&data_dir);
        let _ = fs::remove_dir_all(&outside);
    }

    #[test]
    fn clipboard_ttl_clear_and_stale_read_pruning() {
        let data_dir = temp_dir("sec-broker-clip-ttl");
        let mut state = AppState::with_data_dir(data_dir.clone());

        // Not yet expired -> poll returns false and keeps entry.
        state.schedule_secret_clipboard_clear("abc".to_string());
        assert!(!state.poll_secret_clipboard_clear());
        assert!(state.secret_clipboard_clear.is_some());

        // Expired -> poll clears entry and returns true.
        state.secret_clipboard_clear.as_mut().unwrap().expires_at =
            Instant::now() - Duration::from_secs(1);
        assert!(state.poll_secret_clipboard_clear());
        assert!(state.secret_clipboard_clear.is_none());

        // Stale clipboard read request gets rejected on prune.
        let (tx, rx) = mpsc::channel();
        state
            .pending_secret_clipboard_reads
            .push(PendingSecretClipboardRead {
                label: "stale".to_string(),
                clear_clipboard: true,
                requested_at: Instant::now() - Duration::from_secs(30),
                reply_tx: tx,
            });
        assert!(state.poll_secret_clipboard_clear());
        assert!(state.pending_secret_clipboard_reads.is_empty());
        let resp = rx
            .try_recv()
            .expect("stale read must receive timeout error");
        assert!(!resp.ok);
        assert!(resp.error.as_deref().unwrap_or("").contains("expired"));

        let _ = fs::remove_dir_all(&data_dir);
    }
}
