//! Local Unix-socket server receiving observational hook messages from
//! external CLIs. Per-terminal generation-bound tokens prevent spoofing or
//! stale-generation leakage.
//!
//! 1:1 port of `v0.1.80:electron/external-cli/hook-server.ts`.

use std::collections::{HashMap, HashSet};
use std::fs;
#[cfg(unix)]
use std::os::unix::io::OwnedFd;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;

#[cfg(unix)]
use selt_shared::project_claims::{check_project_claims_mutation_block, read_project_claims_file};
#[cfg(unix)]
use selt_shared::session_inbox::{
    InboxPromptFooterStyle, count_unread_session_inbox, drain_session_inbox,
    format_inbox_messages_for_prompt_with_style, has_unread_session_inbox, peek_session_inbox,
};
use selt_shared::session_inbox::{PeerHopTracker, SessionInboxMessage};
use serde_json::Value;
#[cfg(unix)]
use serde_json::json;
use uuid::Uuid;

use super::ExternalCli;
#[cfg(unix)]
use super::activity::{
    canonical_external_mutating_tool_name, has_pending_async_questions, hook_cwd, hook_tool_name,
    hook_tool_paths, is_external_file_mutating_tool_success, is_post_stop_payload,
    is_tracked_subagent_payload, parse_hook_payload, subagent_tracking_id,
};

pub const HOOK_MESSAGE_MAX_BYTES: usize = 256 * 1024;
pub const HOOK_HEAD_MAX_BYTES: usize = 32 * 1024;
pub const HOOK_TAIL_MAX_BYTES: usize = 16 * 1024;
/// Maximum synchronous JSON reply size matching `MAX_REPLY_BYTES` in `external-hook.mjs`.
#[cfg(unix)]
pub const HOOK_REPLY_MAX_BYTES: usize = 128 * 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HookMessage {
    pub token: String,
    pub terminal_id: String,
    pub generation: u64,
    pub cli: Option<ExternalCli>,
    pub payload: Option<String>,
    pub head: Option<String>,
    pub tail: Option<String>,
    /// Inbox messages drained and written synchronously into this hook's reply.
    pub delivered_inbox: Vec<SessionInboxMessage>,
    /// Inbox messages drained from disk whose synchronous socket write failed or
    /// exceeded `HOOK_REPLY_MAX_BYTES`, forwarded to the UI thread so zero messages are lost.
    pub undelivered_inbox: Vec<SessionInboxMessage>,
    /// Unread messages still on disk after any synchronous hook drain.
    pub remaining_on_disk: usize,
    /// Authoritative on-disk unread count observed by `HookServer` (e.g. on `Stop`),
    /// used to clear phantom `external_inbox_on_disk` counters before settle notifications.
    pub authoritative_on_disk: Option<usize>,
    /// Monotonic timestamp captured immediately before `HookServer` inspected the inbox
    /// directory, so the UI thread never lets a stale `authoritative_on_disk` clobber a
    /// newer enqueue.
    pub observed_at: Option<std::time::Instant>,
    /// True when a `Stop` hook returned a continuation directive (`decision: "block"` / `"continue"`).
    pub stop_continued: bool,
    /// Non-empty deny reason when `PreToolUse` was synchronously blocked by an active sibling file claim.
    pub pre_tool_denied_reason: Option<String>,
}

#[derive(Debug, Clone)]
struct BoundToken {
    terminal_id: String,
    generation: u64,
    #[cfg_attr(not(unix), allow(dead_code))]
    allow_inbox: bool,
    #[cfg_attr(not(unix), allow(dead_code))]
    project_key: Option<String>,
    #[cfg_attr(not(unix), allow(dead_code))]
    project_root: Option<PathBuf>,
    #[cfg_attr(not(unix), allow(dead_code))]
    tab_cwd: Option<PathBuf>,
}

#[cfg(unix)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HookInboxMode {
    PostToolUse,
    PreInvocation,
    Stop,
}

#[cfg(unix)]
impl HookInboxMode {
    fn wire_name(self) -> &'static str {
        match self {
            Self::PostToolUse => "post_tool_use",
            Self::PreInvocation => "pre_invocation",
            Self::Stop => "stop",
        }
    }
}

#[cfg(unix)]
struct PreparedHookInboxReply {
    mode: HookInboxMode,
    reply_bytes: Vec<u8>,
    messages: Vec<SessionInboxMessage>,
    overflow_messages: Vec<SessionInboxMessage>,
    remaining_on_disk: usize,
    observed_at: std::time::Instant,
}

#[cfg(unix)]
enum HookInboxEvaluation {
    Reply(PreparedHookInboxReply),
    PreToolDeny {
        reply_bytes: Vec<u8>,
        reason: String,
    },
    OverflowOnly {
        messages: Vec<SessionInboxMessage>,
        remaining_on_disk: usize,
        observed_at: std::time::Instant,
    },
    NoDelivery {
        authoritative_on_disk: Option<usize>,
        observed_at: Option<std::time::Instant>,
    },
}

/// Prefer a per-process socket under `data_dir`; fall back to a private tmpdir
/// if `sun_path` would exceed macOS/Linux limits (>100 bytes).
pub fn hook_socket_path(data_dir: &Path, pid: u32) -> PathBuf {
    let preferred = data_dir.join(format!("external-hook-{pid}.sock"));
    if preferred.to_string_lossy().len() <= 100 {
        return preferred;
    }
    let dir = std::env::temp_dir().join(format!("selt-external-hook-{}", Uuid::new_v4().simple()));
    let _ = fs::create_dir_all(&dir);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(&dir, fs::Permissions::from_mode(0o700));
    }
    dir.join("hook.sock")
}

pub struct HookServer {
    socket_path: PathBuf,
    tokens: Arc<Mutex<HashMap<String, BoundToken>>>,
    terminal_hops: Arc<Mutex<PeerHopTracker>>,
    paused_projects: Arc<Mutex<HashSet<String>>>,
    active_subagents: Arc<Mutex<HashMap<String, HashSet<String>>>>,
    idle_after_stop: Arc<Mutex<HashSet<String>>>,
    inbox: Arc<Mutex<Vec<HookMessage>>>,
    stop: Arc<AtomicBool>,
    #[cfg(unix)]
    wake_write: Option<OwnedFd>,
    handle: Option<JoinHandle<()>>,
}

impl HookServer {
    pub fn socket_path(&self) -> &Path {
        &self.socket_path
    }

    pub fn issue(&self, terminal_id: &str, generation: u64) -> String {
        self.issue_with_inbox(terminal_id, generation, true, None, None, None)
    }

    pub fn issue_for_project(
        &self,
        terminal_id: &str,
        generation: u64,
        project_key: &str,
        project_root: Option<PathBuf>,
        tab_cwd: Option<PathBuf>,
    ) -> String {
        self.issue_with_inbox(
            terminal_id,
            generation,
            true,
            Some(project_key.to_string()),
            project_root,
            tab_cwd,
        )
    }

    /// Issue a hook token for an isolated terminal (e.g. Worldline candidate or plain shell)
    /// that must never drain or receive main-project inbox messages via hooks.
    pub fn issue_isolated(&self, terminal_id: &str, generation: u64) -> String {
        self.issue_with_inbox(terminal_id, generation, false, None, None, None)
    }

    fn issue_with_inbox(
        &self,
        terminal_id: &str,
        generation: u64,
        allow_inbox: bool,
        project_key: Option<String>,
        project_root: Option<PathBuf>,
        tab_cwd: Option<PathBuf>,
    ) -> String {
        let token =
            format!("{}{}", Uuid::new_v4().simple(), Uuid::new_v4().simple())[..48].to_string();
        if let Ok(mut map) = self.tokens.lock() {
            map.insert(
                token.clone(),
                BoundToken {
                    terminal_id: terminal_id.to_string(),
                    generation,
                    allow_inbox,
                    project_key,
                    project_root,
                    tab_cwd,
                },
            );
        }
        token
    }

    pub fn set_project_collab_paused(&self, project_key: &str, paused: bool) {
        if let Ok(mut set) = self.paused_projects.lock() {
            if paused {
                set.insert(project_key.to_string());
            } else {
                set.remove(project_key);
            }
        }
    }

    pub fn set_terminal_hops(&self, terminal_id: &str, hops: u8) {
        if let Ok(mut tracker) = self.terminal_hops.lock() {
            tracker.set_unattributed_hops(terminal_id, hops);
        }
    }

    pub fn clear_terminal_hops(&self, terminal_id: &str) {
        if let Ok(mut tracker) = self.terminal_hops.lock() {
            tracker.reset_all_for_terminal(terminal_id);
        }
    }

    pub fn record_peer_hop(&self, a: &str, b: &str, hop: u8) {
        if let Ok(mut tracker) = self.terminal_hops.lock() {
            tracker.record_peer_hop(a, b, hop);
        }
    }

    pub fn record_target_hop(&self, terminal_id: &str, target_key: &str, hop: u8) {
        if let Ok(mut tracker) = self.terminal_hops.lock() {
            tracker.record_target_hop(terminal_id, target_key, hop);
        }
    }

    pub fn reset_peer_pair_hops(&self, a: &str, b: &str) {
        if let Ok(mut tracker) = self.terminal_hops.lock() {
            tracker.reset_peer_pair(a, b);
        }
    }

    pub fn apply_inbox_batch(&self, terminal_id: &str, msgs: &[SessionInboxMessage]) {
        if let Ok(mut tracker) = self.terminal_hops.lock() {
            tracker.apply_inbox_batch(terminal_id, msgs);
        }
    }

    pub fn revoke(&self, terminal_id: &str) {
        if let Ok(mut map) = self.tokens.lock() {
            map.retain(|_, v| v.terminal_id != terminal_id);
        }
        if let Ok(mut map) = self.active_subagents.lock() {
            map.remove(terminal_id);
        }
        if let Ok(mut set) = self.idle_after_stop.lock() {
            set.remove(terminal_id);
        }
        self.clear_terminal_hops(terminal_id);
    }

    pub fn accept_raw(&self, raw: &str) -> Option<HookMessage> {
        accept_with_tokens(raw, &self.tokens).map(|(msg, _)| msg)
    }

    pub fn drain(&self) -> Vec<HookMessage> {
        self.inbox
            .lock()
            .map(|mut q| std::mem::take(&mut *q))
            .unwrap_or_default()
    }

    /// Create an in-memory server token validator without binding a socket
    /// (for deterministic unit/UI tests).
    pub fn new_offline(socket_path: PathBuf) -> Self {
        Self {
            socket_path,
            tokens: Arc::new(Mutex::new(HashMap::new())),
            terminal_hops: Arc::new(Mutex::new(PeerHopTracker::default())),
            paused_projects: Arc::new(Mutex::new(HashSet::new())),
            active_subagents: Arc::new(Mutex::new(HashMap::new())),
            idle_after_stop: Arc::new(Mutex::new(HashSet::new())),
            inbox: Arc::new(Mutex::new(Vec::new())),
            stop: Arc::new(AtomicBool::new(true)),
            #[cfg(unix)]
            wake_write: None,
            handle: None,
        }
    }

    #[cfg(unix)]
    pub fn start(
        socket_path: PathBuf,
        events_dir: Option<PathBuf>,
        waker: Option<Arc<dyn Fn() + Send + Sync>>,
    ) -> Result<Self, String> {
        use std::io::{Read, Write};
        use std::net::Shutdown;
        use std::os::unix::fs::PermissionsExt;
        use std::os::unix::net::UnixListener;
        use std::time::Duration;

        if let Some(parent) = socket_path.parent() {
            fs::create_dir_all(parent).map_err(|e| format!("create hook socket dir: {e}"))?;
            crate::cli_server::reap_stale_unix_sockets(parent, "external-hook-");
        }
        let _ = fs::remove_file(&socket_path);
        let listener =
            UnixListener::bind(&socket_path).map_err(|e| format!("bind hook socket: {e}"))?;
        let _ = fs::set_permissions(&socket_path, fs::Permissions::from_mode(0o600));

        let (wake_read, wake_write) = crate::cli_server::create_cloexec_pipe()
            .map_err(|e| format!("create hook wake pipe: {e}"))?;
        let tokens = Arc::new(Mutex::new(HashMap::new()));
        let terminal_hops = Arc::new(Mutex::new(PeerHopTracker::default()));
        let paused_projects = Arc::new(Mutex::new(HashSet::new()));
        let active_subagents = Arc::new(Mutex::new(HashMap::new()));
        let idle_after_stop = Arc::new(Mutex::new(HashSet::new()));
        let inbox = Arc::new(Mutex::new(Vec::new()));
        let stop = Arc::new(AtomicBool::new(false));
        let t_ref = tokens.clone();
        let h_ref = terminal_hops.clone();
        let p_ref = paused_projects.clone();
        let sub_ref = active_subagents.clone();
        let idle_ref = idle_after_stop.clone();
        let i_ref = inbox.clone();
        let s_ref = stop.clone();

        let handle = std::thread::Builder::new()
            .name("selt-ext-hook-server".into())
            .spawn(move || {
                while crate::cli_server::wait_for_accept_or_shutdown(&listener, &wake_read, &s_ref)
                {
                    match listener.accept() {
                        Ok((mut stream, _)) => {
                            if s_ref.load(Ordering::Acquire) {
                                break;
                            }
                            let _ = stream.set_read_timeout(Some(Duration::from_millis(250)));
                            let _ = stream.set_write_timeout(Some(Duration::from_millis(250)));
                            let mut buf = Vec::with_capacity(2048);
                            let mut chunk = [0u8; 4096];
                            loop {
                                match stream.read(&mut chunk) {
                                    Ok(0) => break,
                                    Ok(n) => {
                                        if buf.len() + n > HOOK_MESSAGE_MAX_BYTES {
                                            buf.clear();
                                            break;
                                        }
                                        buf.extend_from_slice(&chunk[..n]);
                                    }
                                    Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {
                                        continue;
                                    }
                                    Err(_) => break,
                                }
                            }
                            if let Ok(raw) = String::from_utf8(buf)
                                && let Some((mut msg, bound)) = accept_with_tokens(&raw, &t_ref)
                            {
                                match prepare_hook_inbox_reply(
                                    &msg,
                                    &bound,
                                    events_dir.as_deref(),
                                    &t_ref,
                                    &h_ref,
                                    &p_ref,
                                    &sub_ref,
                                    &idle_ref,
                                ) {
                                    HookInboxEvaluation::Reply(prepared) => {
                                        let wrote_ok = stream
                                            .write_all(&prepared.reply_bytes)
                                            .and_then(|()| stream.flush())
                                            .is_ok();
                                        let _ = stream.shutdown(Shutdown::Write);
                                        msg.remaining_on_disk = prepared.remaining_on_disk;
                                        msg.authoritative_on_disk =
                                            Some(prepared.remaining_on_disk);
                                        msg.observed_at = Some(prepared.observed_at);
                                        if wrote_ok {
                                            if let Ok(mut tracker) = h_ref.lock() {
                                                tracker.apply_inbox_batch(
                                                    &msg.terminal_id,
                                                    &prepared.messages,
                                                );
                                            }
                                            msg.delivered_inbox = prepared.messages;
                                            msg.undelivered_inbox = prepared.overflow_messages;
                                            msg.stop_continued =
                                                prepared.mode == HookInboxMode::Stop;
                                            if msg.stop_continued
                                                && let Ok(mut set) = idle_ref.lock()
                                            {
                                                set.remove(&msg.terminal_id);
                                            }
                                        } else {
                                            let mut all = prepared.messages;
                                            all.extend(prepared.overflow_messages);
                                            msg.undelivered_inbox = all;
                                        }
                                    }
                                    HookInboxEvaluation::PreToolDeny {
                                        reply_bytes,
                                        reason,
                                    } => {
                                        let wrote_ok = stream
                                            .write_all(&reply_bytes)
                                            .and_then(|()| stream.flush())
                                            .is_ok();
                                        let _ = stream.shutdown(Shutdown::Write);
                                        if wrote_ok {
                                            msg.pre_tool_denied_reason = Some(reason);
                                        }
                                    }
                                    HookInboxEvaluation::OverflowOnly {
                                        messages,
                                        remaining_on_disk,
                                        observed_at,
                                    } => {
                                        msg.undelivered_inbox = messages;
                                        msg.remaining_on_disk = remaining_on_disk;
                                        msg.authoritative_on_disk = Some(remaining_on_disk);
                                        msg.observed_at = Some(observed_at);
                                    }
                                    HookInboxEvaluation::NoDelivery {
                                        authoritative_on_disk,
                                        observed_at,
                                    } => {
                                        msg.authoritative_on_disk = authoritative_on_disk;
                                        msg.observed_at = observed_at;
                                    }
                                }
                                if let Ok(mut q) = i_ref.lock() {
                                    q.push(msg);
                                }
                                if let Some(wake) = &waker {
                                    wake();
                                }
                            }
                        }
                        Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                        Err(_) => break,
                    }
                }
            })
            .map_err(|e| format!("spawn hook server thread: {e}"))?;

        Ok(Self {
            socket_path,
            tokens,
            terminal_hops,
            paused_projects,
            active_subagents,
            idle_after_stop,
            inbox,
            stop,
            wake_write: Some(wake_write),
            handle: Some(handle),
        })
    }

    #[cfg(not(unix))]
    pub fn start(
        socket_path: PathBuf,
        _events_dir: Option<PathBuf>,
        _waker: Option<Arc<dyn Fn() + Send + Sync>>,
    ) -> Result<Self, String> {
        Ok(Self::new_offline(socket_path))
    }
}

impl Drop for HookServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        #[cfg(unix)]
        self.wake_write.take();
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
        if !self.socket_path.as_os_str().is_empty() {
            let _ = fs::remove_file(&self.socket_path);
        }
    }
}

#[cfg(unix)]
fn is_stop_eligible_for_inbox_continuation(parsed: &Value) -> bool {
    let Some(map) = parsed.as_object() else {
        return false;
    };
    if is_post_stop_payload(parsed) || has_pending_async_questions(parsed) {
        return false;
    }
    match map.get("error") {
        Some(Value::String(s)) if !s.trim().is_empty() => return false,
        Some(Value::Object(_)) => return false,
        _ => {}
    }
    if let Some(reason) = map.get("terminationReason").and_then(Value::as_str) {
        let norm = reason.trim().to_ascii_uppercase();
        if !norm.is_empty() && !matches!(norm.as_str(), "NO_TOOL_CALL" | "INJECTED_RESPONSE") {
            return false;
        }
    }
    true
}

#[cfg(unix)]
fn serialize_hook_inbox_reply(
    mode: HookInboxMode,
    msgs: &[SessionInboxMessage],
) -> Option<Vec<u8>> {
    let prompt =
        format_inbox_messages_for_prompt_with_style(msgs, InboxPromptFooterStyle::ExternalCli);
    let mut bytes = serde_json::to_vec(&json!({
        "inboxMode": mode.wire_name(),
        "inboxPrompt": prompt,
    }))
    .ok()?;
    bytes.push(b'\n');
    (bytes.len() <= HOOK_REPLY_MAX_BYTES).then_some(bytes)
}

#[cfg(unix)]
fn serialize_pre_tool_deny_reply(reason: &str) -> Option<Vec<u8>> {
    let mut bytes = serde_json::to_vec(&json!({
        "preToolUseDecision": "deny",
        "preToolUseReason": reason,
    }))
    .ok()?;
    bytes.push(b'\n');
    (bytes.len() <= HOOK_REPLY_MAX_BYTES).then_some(bytes)
}

#[cfg(unix)]
fn is_multi_file_mutating_tool(raw_tool: &str) -> bool {
    matches!(
        raw_tool.trim().to_ascii_lowercase().as_str(),
        "apply_patch" | "patch" | "multiedit" | "multi_replace_file_content"
    )
}

#[cfg(unix)]
fn evaluate_pre_tool_use_claim_block(
    parsed: &Value,
    bound: &BoundToken,
    events_dir: &Path,
    payload_truncated: bool,
) -> Option<String> {
    if !bound.allow_inbox {
        return None;
    }
    let project_key = bound.project_key.as_deref()?;
    let project_root = bound.project_root.as_deref().or(bound.tab_cwd.as_deref())?;
    let raw_tool = hook_tool_name(parsed)?;
    canonical_external_mutating_tool_name(&raw_tool)?;
    let paths = hook_tool_paths(parsed);
    let base_cwd = hook_cwd(parsed)
        .or_else(|| bound.tab_cwd.clone())
        .unwrap_or_else(|| project_root.to_path_buf());
    for raw_p in &paths {
        let p = Path::new(raw_p);
        let abs_path = if p.is_absolute() {
            p.to_path_buf()
        } else {
            base_cwd.join(p)
        };
        match check_project_claims_mutation_block(
            events_dir,
            project_key,
            &bound.terminal_id,
            project_root,
            &abs_path,
        ) {
            Ok(None) => continue,
            Ok(Some(block)) => {
                let holder = match block.owner_run_id.as_deref() {
                    Some(run_id) => format!(
                        "'{}' ({}, subagent {run_id})",
                        block.owner_title, block.owner_terminal_id
                    ),
                    None => format!("'{}' ({})", block.owner_title, block.owner_terminal_id),
                };
                return Some(format!(
                    "Blocked by Selt file claim: '{raw_p}' overlaps claim '{}' held by {holder}. Do not edit another session's claimed files; coordinate via sessions_send, wait with plan_wait, check claims_list, or work in your own claimed files.",
                    block.claim_path
                ));
            }
            Err(err) => {
                return Some(format!("Blocked by Selt file claim guard: {err}"));
            }
        }
    }
    // Fail closed if the claims snapshot is unreadable even when no path could be extracted,
    // or if a >32 KiB multi-file patch had its middle bytes truncated while sibling claims exist.
    if paths.is_empty() || (payload_truncated && is_multi_file_mutating_tool(&raw_tool)) {
        match read_project_claims_file(events_dir, project_key) {
            Err(err) => return Some(format!("Blocked by Selt file claim guard: {err}")),
            Ok(Some(claims))
                if payload_truncated
                    && is_multi_file_mutating_tool(&raw_tool)
                    && claims.iter().any(|c| {
                        c.owner_terminal_id != bound.terminal_id && !c.paths.is_empty()
                    }) =>
            {
                return Some(
                    "Blocked by Selt file claim guard: oversized (>32 KiB) multi-file patch cannot be fully verified while sibling file claims are active. Split the edit into smaller per-file changes or inspect claims_list."
                        .to_string(),
                );
            }
            Ok(_) => {}
        }
    }
    None
}

#[cfg(unix)]
#[allow(clippy::too_many_arguments)]
fn prepare_hook_inbox_reply(
    msg: &HookMessage,
    bound: &BoundToken,
    events_dir: Option<&Path>,
    tokens: &Mutex<HashMap<String, BoundToken>>,
    terminal_hops: &Mutex<PeerHopTracker>,
    paused_projects: &Mutex<HashSet<String>>,
    active_subagents: &Mutex<HashMap<String, HashSet<String>>>,
    idle_after_stop: &Mutex<HashSet<String>>,
) -> HookInboxEvaluation {
    let Some(cli) = msg.cli else {
        return HookInboxEvaluation::NoDelivery {
            authoritative_on_disk: None,
            observed_at: None,
        };
    };
    let Some(parsed) = parse_hook_payload(
        msg.payload.as_deref(),
        msg.head.as_deref(),
        msg.tail.as_deref(),
    ) else {
        return HookInboxEvaluation::NoDelivery {
            authoritative_on_disk: None,
            observed_at: None,
        };
    };
    let event = parsed
        .get("hook_event_name")
        .and_then(Value::as_str)
        .unwrap_or("");
    let (tracked_subagent, has_active_subagents) = active_subagents
        .lock()
        .ok()
        .map(|map| {
            let empty = HashSet::new();
            let set = map.get(&msg.terminal_id).unwrap_or(&empty);
            (
                is_tracked_subagent_payload(cli, &parsed, set),
                !set.is_empty(),
            )
        })
        .unwrap_or_else(|| {
            let empty = HashSet::new();
            (is_tracked_subagent_payload(cli, &parsed, &empty), false)
        });
    let is_idle = idle_after_stop
        .lock()
        .ok()
        .is_some_and(|set| set.contains(&msg.terminal_id));
    let post_stop = is_post_stop_payload(&parsed)
        && !matches!(
            event,
            "Notification" | "SessionStart" | "SessionEnd" | "UserPromptSubmit"
        );
    let is_subagent_turn = !matches!(event, "SubagentStart" | "SubagentStop")
        && (tracked_subagent
            || post_stop
            || (is_idle && has_active_subagents && matches!(event, "PostToolUse" | "Stop")));
    if event == "SessionEnd" && !is_subagent_turn {
        if let Ok(mut map) = tokens.lock() {
            for entry in map.values_mut() {
                if entry.terminal_id == msg.terminal_id && entry.generation == msg.generation {
                    entry.allow_inbox = false;
                }
            }
        }
        if let Ok(mut map) = active_subagents.lock() {
            map.remove(&msg.terminal_id);
        }
        if let Ok(mut set) = idle_after_stop.lock() {
            set.remove(&msg.terminal_id);
        }
        return HookInboxEvaluation::NoDelivery {
            authoritative_on_disk: None,
            observed_at: None,
        };
    }
    match event {
        "SubagentStart" => {
            if let Ok(mut map) = active_subagents.lock() {
                let set = map.entry(msg.terminal_id.clone()).or_default();
                if set.len() < 64 {
                    set.insert(
                        subagent_tracking_id(&parsed).unwrap_or_else(|| "__anon__".to_string()),
                    );
                }
            }
        }
        "SubagentStop" => {
            if let Ok(mut map) = active_subagents.lock()
                && let Some(set) = map.get_mut(&msg.terminal_id)
            {
                if let Some(id) = subagent_tracking_id(&parsed) {
                    set.remove(&id);
                } else {
                    set.remove("__anon__");
                }
                if set.is_empty() {
                    map.remove(&msg.terminal_id);
                }
            }
        }
        "UserPromptSubmit" | "SessionStart" if !is_subagent_turn => {
            if let Ok(mut map) = active_subagents.lock() {
                map.remove(&msg.terminal_id);
            }
            if let Ok(mut set) = idle_after_stop.lock() {
                set.remove(&msg.terminal_id);
            }
        }
        "PreInvocation" if !is_subagent_turn => {
            if let Ok(mut set) = idle_after_stop.lock() {
                set.remove(&msg.terminal_id);
            }
        }
        "Stop" | "StopFailure" | "Interrupt"
            if !is_subagent_turn && !has_pending_async_questions(&parsed) =>
        {
            if let Ok(mut set) = idle_after_stop.lock() {
                set.insert(msg.terminal_id.clone());
            }
        }
        _ => {}
    }
    if !bound.allow_inbox {
        return HookInboxEvaluation::NoDelivery {
            authoritative_on_disk: None,
            observed_at: None,
        };
    }
    if !is_subagent_turn
        && is_external_file_mutating_tool_success(&parsed)
        && let Ok(mut tracker) = terminal_hops.lock()
    {
        tracker.reset_all_for_terminal(&msg.terminal_id);
    }
    let Some(events_dir) = events_dir else {
        return HookInboxEvaluation::NoDelivery {
            authoritative_on_disk: None,
            observed_at: None,
        };
    };
    if event == "PreToolUse" {
        if let Some(reason) =
            evaluate_pre_tool_use_claim_block(&parsed, bound, events_dir, msg.payload.is_none())
            && let Some(reply_bytes) = serialize_pre_tool_deny_reply(&reason)
        {
            return HookInboxEvaluation::PreToolDeny {
                reply_bytes,
                reason,
            };
        }
        return HookInboxEvaluation::NoDelivery {
            authoritative_on_disk: None,
            observed_at: None,
        };
    }
    let mode = match (cli, event) {
        (
            ExternalCli::Claude | ExternalCli::Codex | ExternalCli::Muse | ExternalCli::Grok,
            "PostToolUse",
        ) if !is_subagent_turn => HookInboxMode::PostToolUse,
        (ExternalCli::Gemini, "PreInvocation") if !is_subagent_turn => HookInboxMode::PreInvocation,
        (_, "Stop") if !is_subagent_turn && is_stop_eligible_for_inbox_continuation(&parsed) => {
            HookInboxMode::Stop
        }
        _ => {
            return HookInboxEvaluation::NoDelivery {
                authoritative_on_disk: None,
                observed_at: None,
            };
        }
    };
    let observed_at = std::time::Instant::now();
    if !has_unread_session_inbox(events_dir, &msg.terminal_id) {
        return HookInboxEvaluation::NoDelivery {
            authoritative_on_disk: Some(0),
            observed_at: Some(observed_at),
        };
    }
    let project_paused = bound.project_key.as_deref().is_some_and(|pk| {
        paused_projects
            .lock()
            .ok()
            .is_some_and(|set| set.contains(pk))
    });
    let has_hop_gate = terminal_hops
        .lock()
        .ok()
        .is_some_and(|tracker| tracker.has_any_capped_entry_for_terminal(&msg.terminal_id));
    if project_paused || has_hop_gate {
        let peeked = peek_session_inbox(events_dir, &msg.terminal_id);
        let any_deliverable = terminal_hops.lock().ok().is_some_and(|tracker| {
            peeked.iter().any(|m| {
                !tracker.is_message_blocked_for_terminal(&msg.terminal_id, m, project_paused)
            })
        });
        if !any_deliverable {
            return HookInboxEvaluation::NoDelivery {
                authoritative_on_disk: Some(peeked.len()),
                observed_at: Some(observed_at),
            };
        }
    }
    let drained = drain_session_inbox(
        events_dir,
        &msg.terminal_id,
        &format!("hook-{}", std::process::id()),
    );
    if drained.is_empty() {
        let observed_after = std::time::Instant::now();
        return HookInboxEvaluation::NoDelivery {
            authoritative_on_disk: Some(count_unread_session_inbox(events_dir, &msg.terminal_id)),
            observed_at: Some(observed_after),
        };
    }
    let observed_after = std::time::Instant::now();
    let remaining_on_disk = count_unread_session_inbox(events_dir, &msg.terminal_id);
    let (candidate_msgs, mut deferred_msgs): (Vec<_>, Vec<_>) = if project_paused || has_hop_gate {
        let guard = terminal_hops.lock().ok();
        drained.into_iter().partition(|m| {
            guard.as_ref().is_none_or(|tracker| {
                !tracker.is_message_blocked_for_terminal(&msg.terminal_id, m, project_paused)
            })
        })
    } else {
        (drained, Vec::new())
    };
    if candidate_msgs.is_empty() {
        return HookInboxEvaluation::OverflowOnly {
            messages: deferred_msgs,
            remaining_on_disk,
            observed_at: observed_after,
        };
    }

    // Fit as many candidate messages as possible within `HOOK_REPLY_MAX_BYTES`;
    // route any overflow to `undelivered_inbox` for zero-loss UI retention.
    let (fitted, reply_bytes, extra_overflow) =
        if let Some(bytes) = serialize_hook_inbox_reply(mode, &candidate_msgs) {
            (candidate_msgs, bytes, Vec::new())
        } else {
            let mut fit_len = 0usize;
            let mut best_bytes: Option<Vec<u8>> = None;
            for n in 1..=candidate_msgs.len() {
                if let Some(bytes) = serialize_hook_inbox_reply(mode, &candidate_msgs[..n]) {
                    fit_len = n;
                    best_bytes = Some(bytes);
                } else {
                    break;
                }
            }
            if let Some(bytes) = best_bytes {
                let mut all = candidate_msgs;
                let rest = all.split_off(fit_len);
                (all, bytes, rest)
            } else {
                deferred_msgs.splice(0..0, candidate_msgs);
                return HookInboxEvaluation::OverflowOnly {
                    messages: deferred_msgs,
                    remaining_on_disk,
                    observed_at: observed_after,
                };
            }
        };
    deferred_msgs.splice(0..0, extra_overflow);
    HookInboxEvaluation::Reply(PreparedHookInboxReply {
        mode,
        reply_bytes,
        messages: fitted,
        overflow_messages: deferred_msgs,
        remaining_on_disk,
        observed_at: observed_after,
    })
}

fn accept_with_tokens(
    raw: &str,
    tokens: &Arc<Mutex<HashMap<String, BoundToken>>>,
) -> Option<(HookMessage, BoundToken)> {
    if raw.is_empty() || raw.len() > HOOK_MESSAGE_MAX_BYTES {
        return None;
    }
    let Value::Object(map) = serde_json::from_str::<Value>(raw).ok()? else {
        return None;
    };
    if map.get("v").and_then(Value::as_u64) != Some(1) {
        return None;
    }
    let token = map.get("token")?.as_str()?.to_string();
    let terminal_id = map.get("terminalId")?.as_str()?.to_string();
    let generation = map
        .get("generation")
        .and_then(Value::as_u64)
        .filter(|&g| g >= 1)?;

    let cli = match map.get("cli") {
        None => None,
        Some(v) => Some(ExternalCli::from_id(v.as_str()?)?),
    };

    let payload = map
        .get("payload")
        .and_then(Value::as_str)
        .map(str::to_string);
    let head = map.get("head").and_then(Value::as_str).map(str::to_string);
    let tail = map.get("tail").and_then(Value::as_str).map(str::to_string);
    if payload.is_none() && head.is_none() {
        return None;
    }
    if payload
        .as_ref()
        .is_some_and(|p| p.len() > HOOK_MESSAGE_MAX_BYTES)
        || head.as_ref().is_some_and(|h| h.len() > HOOK_HEAD_MAX_BYTES)
        || tail.as_ref().is_some_and(|t| t.len() > HOOK_TAIL_MAX_BYTES)
    {
        return None;
    }

    let bound = tokens.lock().ok()?.get(&token).cloned()?;
    if bound.terminal_id != terminal_id || bound.generation != generation {
        return None;
    }

    Some((
        HookMessage {
            token,
            terminal_id,
            generation,
            cli,
            payload,
            head,
            tail,
            delivered_inbox: Vec::new(),
            undelivered_inbox: Vec::new(),
            remaining_on_disk: 0,
            authoritative_on_disk: None,
            observed_at: None,
            stop_continued: false,
            pre_tool_denied_reason: None,
        },
        bound,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn token_validation_enforces_terminal_generation_and_revocation() {
        let srv = HookServer::new_offline(PathBuf::from("/tmp/offline.sock"));
        let tok = srv.issue("term-1", 2);

        let ok = format!(
            r#"{{"v":1,"token":"{tok}","terminalId":"term-1","generation":2,"cli":"claude","payload":"{{\"hook_event_name\":\"Stop\"}}"}}"#
        );
        assert!(srv.accept_raw(&ok).is_some());

        let wrong_gen = format!(
            r#"{{"v":1,"token":"{tok}","terminalId":"term-1","generation":1,"cli":"claude","payload":"{{}}"}}"#
        );
        assert!(srv.accept_raw(&wrong_gen).is_none());

        let wrong_term = format!(
            r#"{{"v":1,"token":"{tok}","terminalId":"term-2","generation":2,"cli":"claude","payload":"{{}}"}}"#
        );
        assert!(srv.accept_raw(&wrong_term).is_none());

        let bad_cli = format!(
            r#"{{"v":1,"token":"{tok}","terminalId":"term-1","generation":2,"cli":"unknown","payload":"{{}}"}}"#
        );
        assert!(srv.accept_raw(&bad_cli).is_none());

        srv.revoke("term-1");
        assert!(srv.accept_raw(&ok).is_none());
    }

    #[cfg(unix)]
    #[test]
    fn blocking_unix_socket_receives_delayed_hook_and_drops_cleanly() {
        use std::io::Write;
        use std::os::unix::net::UnixStream;
        use std::time::Duration;

        let sock =
            std::env::temp_dir().join(format!("selt-hook-test-{}.sock", Uuid::new_v4().simple()));
        let woke = Arc::new(AtomicBool::new(false));
        let woke_c = Arc::clone(&woke);
        let srv = HookServer::start(
            sock.clone(),
            None,
            Some(Arc::new(move || {
                woke_c.store(true, Ordering::SeqCst);
            })),
        )
        .unwrap();
        let tok = srv.issue("term-1", 1);

        // Connect and pause briefly before writing to verify accepted socket is blocking
        // (would fail with WouldBlock on macOS if listener had O_NONBLOCK).
        let mut client = UnixStream::connect(srv.socket_path()).unwrap();
        std::thread::sleep(Duration::from_millis(20));
        let payload = format!(
            r#"{{"v":1,"token":"{tok}","terminalId":"term-1","generation":1,"cli":"claude","payload":"{{\"hook_event_name\":\"Stop\"}}"}}"#
        );
        client.write_all(payload.as_bytes()).unwrap();
        drop(client);

        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        let mut drained = Vec::new();
        while std::time::Instant::now() < deadline {
            drained = srv.drain();
            if !drained.is_empty() {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(drained.len(), 1);
        assert_eq!(drained[0].terminal_id, "term-1");
        assert!(woke.load(Ordering::SeqCst));

        // Drop must wake the blocking accept() and exit cleanly.
        drop(srv);
        assert!(!sock.exists());
    }

    #[cfg(unix)]
    #[test]
    fn synchronous_hook_reply_drains_inbox_respects_hops_and_isolates_worldlines() {
        use selt_shared::session_inbox::{SessionInboxKind, append_session_inbox_message};
        use std::io::{Read, Write};
        use std::net::Shutdown;
        use std::os::unix::net::UnixStream;
        use std::time::Duration;

        let short = &Uuid::new_v4().simple().to_string()[..12];
        let dir = PathBuf::from(format!("/tmp/selt-hi-{short}"));
        let sock = dir.join("h.sock");
        let events_dir = dir.join("events");
        fs::create_dir_all(&events_dir).unwrap();

        let srv = HookServer::start(sock, Some(events_dir.clone()), None).unwrap();
        let tok_muse = srv.issue_for_project("term-muse", 1, "proj-a", None, None);
        let tok_agy = srv.issue_for_project("term-agy", 1, "proj-a", None, None);
        let tok_wl = srv.issue_isolated("term-wl", 1);

        let send_hook = |wire: &str| -> String {
            let mut client = UnixStream::connect(srv.socket_path()).unwrap();
            client
                .set_read_timeout(Some(Duration::from_secs(2)))
                .unwrap();
            client.write_all(wire.as_bytes()).unwrap();
            client.shutdown(Shutdown::Write).unwrap();
            let mut resp = String::new();
            client.read_to_string(&mut resp).unwrap();
            resp
        };

        // 1. Mid-turn PostToolUse on Muse drains unread inbox and returns post_tool_use reply.
        let mut msg1 = SessionInboxMessage::new(SessionInboxKind::SessionMessage, "Check API diff");
        msg1.hop = 1;
        msg1.from_terminal_id = Some("term-1".into());
        append_session_inbox_message(&events_dir, "term-muse", &msg1).unwrap();

        let reply = send_hook(&format!(
            r#"{{"v":1,"token":"{tok_muse}","terminalId":"term-muse","generation":1,"cli":"muse","payload":"{{\"hook_event_name\":\"PostToolUse\",\"tool_name\":\"read_file\"}}"}}"#
        ));
        let parsed_reply: Value = serde_json::from_str(reply.trim()).unwrap();
        assert_eq!(parsed_reply["inboxMode"], "post_tool_use");
        assert!(
            parsed_reply["inboxPrompt"]
                .as_str()
                .unwrap()
                .contains("Check API diff")
        );

        // 2. Gemini PreInvocation drains inbox and returns pre_invocation reply.
        let mut msg2 = SessionInboxMessage::new(SessionInboxKind::SessionMessage, "Sync schema");
        msg2.hop = 1;
        msg2.from_terminal_id = Some("term-1".into());
        append_session_inbox_message(&events_dir, "term-agy", &msg2).unwrap();
        let agy_reply = send_hook(&format!(
            r#"{{"v":1,"token":"{tok_agy}","terminalId":"term-agy","generation":1,"cli":"gemini","payload":"{{\"hookEventName\":\"PreInvocation\",\"invocationNum\":1}}"}}"#
        ));
        let parsed_agy: Value = serde_json::from_str(agy_reply.trim()).unwrap();
        assert_eq!(parsed_agy["inboxMode"], "pre_invocation");
        assert!(
            parsed_agy["inboxPrompt"]
                .as_str()
                .unwrap()
                .contains("Sync schema")
        );

        // 3. Gemini Stop with USER_CANCELED does NOT force-continue; normal Stop DOES.
        let mut msg3 = SessionInboxMessage::new(SessionInboxKind::SessionMessage, "Finish tests");
        msg3.hop = 1;
        msg3.from_terminal_id = Some("term-1".into());
        append_session_inbox_message(&events_dir, "term-agy", &msg3).unwrap();
        let cancel_reply = send_hook(&format!(
            r#"{{"v":1,"token":"{tok_agy}","terminalId":"term-agy","generation":1,"cli":"gemini","payload":"{{\"hookEventName\":\"Stop\",\"terminationReason\":\"USER_CANCELED\"}}"}}"#
        ));
        assert!(cancel_reply.trim().is_empty());
        assert!(has_unread_session_inbox(&events_dir, "term-agy"));

        let stop_reply = send_hook(&format!(
            r#"{{"v":1,"token":"{tok_agy}","terminalId":"term-agy","generation":1,"cli":"gemini","payload":"{{\"hookEventName\":\"Stop\",\"terminationReason\":\"NO_TOOL_CALL\"}}"}}"#
        ));
        let parsed_stop: Value = serde_json::from_str(stop_reply.trim()).unwrap();
        assert_eq!(parsed_stop["inboxMode"], "stop");
        assert!(
            parsed_stop["inboxPrompt"]
                .as_str()
                .unwrap()
                .contains("Finish tests")
        );

        // 4. Hop cap blocks peer loop messages while still delivering hop=0 human BoardNote.
        use selt_shared::session_inbox::MAX_NO_PROGRESS_HOPS;
        srv.set_terminal_hops("term-muse", MAX_NO_PROGRESS_HOPS);
        let mut peer_msg =
            SessionInboxMessage::new(SessionInboxKind::SessionMessage, "Ping pong loop");
        peer_msg.hop = MAX_NO_PROGRESS_HOPS;
        peer_msg.from_terminal_id = Some("term-2".into());
        append_session_inbox_message(&events_dir, "term-muse", &peer_msg).unwrap();
        let blocked = send_hook(&format!(
            r#"{{"v":1,"token":"{tok_muse}","terminalId":"term-muse","generation":1,"cli":"muse","payload":"{{\"hook_event_name\":\"Stop\"}}"}}"#
        ));
        assert!(blocked.trim().is_empty());

        let mut human_note =
            SessionInboxMessage::new(SessionInboxKind::BoardNote, "Human override note");
        human_note.hop = 0;
        human_note.from_terminal_id = None;
        append_session_inbox_message(&events_dir, "term-muse", &human_note).unwrap();
        let allowed = send_hook(&format!(
            r#"{{"v":1,"token":"{tok_muse}","terminalId":"term-muse","generation":1,"cli":"muse","payload":"{{\"hook_event_name\":\"Stop\"}}"}}"#
        ));
        assert!(allowed.contains("Human override note"));

        // 4b. Per-pair hop gating: capping `(term-muse, term-2)` blocks `term-2` while
        //     still delivering fresh peer `term-3`; then a disk edit by `term-2` resets
        //     `(term-muse, term-2)` bilaterally so `term-2` is immediately unblocked!
        let tok_peer2 = srv.issue_for_project("term-2", 1, "proj-a", None, None);
        srv.record_peer_hop("term-muse", "term-2", MAX_NO_PROGRESS_HOPS);
        let mut blocked_from_2 =
            SessionInboxMessage::new(SessionInboxKind::SessionMessage, "Loop from 2");
        blocked_from_2.hop = MAX_NO_PROGRESS_HOPS;
        blocked_from_2.from_terminal_id = Some("term-2".into());
        append_session_inbox_message(&events_dir, "term-muse", &blocked_from_2).unwrap();
        let blocked2 = send_hook(&format!(
            r#"{{"v":1,"token":"{tok_muse}","terminalId":"term-muse","generation":1,"cli":"muse","payload":"{{\"hook_event_name\":\"Stop\"}}"}}"#
        ));
        assert!(blocked2.trim().is_empty());

        let mut fresh_from_3 =
            SessionInboxMessage::new(SessionInboxKind::SessionMessage, "Fresh from 3");
        fresh_from_3.hop = 1;
        fresh_from_3.from_terminal_id = Some("term-3".into());
        append_session_inbox_message(&events_dir, "term-muse", &fresh_from_3).unwrap();
        let delivered3 = send_hook(&format!(
            r#"{{"v":1,"token":"{tok_muse}","terminalId":"term-muse","generation":1,"cli":"muse","payload":"{{\"hook_event_name\":\"Stop\"}}"}}"#
        ));
        assert!(delivered3.contains("Fresh from 3"));
        assert!(!delivered3.contains("Loop from 2"));

        // `term-2` edits disk -> bilateral reset clears `(term-muse, term-2)` immediately.
        let _ = send_hook(&format!(
            r#"{{"v":1,"token":"{tok_peer2}","terminalId":"term-2","generation":1,"cli":"claude","payload":"{{\"hook_event_name\":\"PostToolUse\",\"tool_name\":\"Edit\",\"tool_input\":{{\"file_path\":\"src/a.rs\"}}}}"}}"#
        ));
        let mut after_edit_from_2 =
            SessionInboxMessage::new(SessionInboxKind::SessionMessage, "Edited src/a.rs");
        after_edit_from_2.hop = 1;
        after_edit_from_2.from_terminal_id = Some("term-2".into());
        append_session_inbox_message(&events_dir, "term-muse", &after_edit_from_2).unwrap();
        let unblocked2 = send_hook(&format!(
            r#"{{"v":1,"token":"{tok_muse}","terminalId":"term-muse","generation":1,"cli":"muse","payload":"{{\"hook_event_name\":\"Stop\"}}"}}"#
        ));
        assert!(unblocked2.contains("Edited src/a.rs"));

        // 5. Worldline isolated token never drains inbox via hooks.
        let mut wl_msg = SessionInboxMessage::new(SessionInboxKind::BoardNote, "Main tree note");
        wl_msg.hop = 0;
        append_session_inbox_message(&events_dir, "term-wl", &wl_msg).unwrap();
        let wl_reply = send_hook(&format!(
            r#"{{"v":1,"token":"{tok_wl}","terminalId":"term-wl","generation":1,"cli":"claude","payload":"{{\"hook_event_name\":\"Stop\"}}"}}"#
        ));
        assert!(wl_reply.trim().is_empty());
        assert!(has_unread_session_inbox(&events_dir, "term-wl"));

        // 6. Paused project blocks peer messages on Stop while still allowing human notes.
        srv.set_project_collab_paused("proj-a", true);
        let mut paused_peer =
            SessionInboxMessage::new(SessionInboxKind::SessionMessage, "Blocked while paused");
        paused_peer.hop = 1;
        paused_peer.from_terminal_id = Some("term-2".into());
        append_session_inbox_message(&events_dir, "term-muse", &paused_peer).unwrap();
        let paused_reply = send_hook(&format!(
            r#"{{"v":1,"token":"{tok_muse}","terminalId":"term-muse","generation":1,"cli":"muse","payload":"{{\"hook_event_name\":\"Stop\"}}"}}"#
        ));
        assert!(paused_reply.trim().is_empty());
        assert!(has_unread_session_inbox(&events_dir, "term-muse"));
        srv.set_project_collab_paused("proj-a", false);

        // 7. SessionEnd disables inbox draining for subsequent late Stop hooks.
        let _ = send_hook(&format!(
            r#"{{"v":1,"token":"{tok_muse}","terminalId":"term-muse","generation":1,"cli":"muse","payload":"{{\"hook_event_name\":\"SessionEnd\"}}"}}"#
        ));
        let late_stop = send_hook(&format!(
            r#"{{"v":1,"token":"{tok_muse}","terminalId":"term-muse","generation":1,"cli":"muse","payload":"{{\"hook_event_name\":\"Stop\"}}"}}"#
        ));
        assert!(late_stop.trim().is_empty());

        drop(srv);
        let _ = fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn pre_tool_use_enforces_sibling_project_claims_across_external_clis() {
        use selt_shared::project_claims::{
            ProjectPathClaim, project_claims_file_name, write_project_claims_file,
        };
        use std::io::{Read, Write};
        use std::net::Shutdown;
        use std::os::unix::net::UnixStream;
        use std::time::Duration;

        let short = &Uuid::new_v4().simple().to_string()[..12];
        let dir = PathBuf::from(format!("/tmp/selt-cl-{short}"));
        let sock = dir.join("h.sock");
        let events_dir = dir.join("events");
        let proj = dir.join("proj");
        fs::create_dir_all(&events_dir).unwrap();
        fs::create_dir_all(proj.join("src/auth")).unwrap();
        fs::write(proj.join("src/auth/jwt.rs"), "pub fn verify() {}\n").unwrap();
        fs::write(proj.join("src/other.rs"), "pub fn other() {}\n").unwrap();

        write_project_claims_file(
            &events_dir,
            "proj-a",
            &[ProjectPathClaim {
                owner_terminal_id: "term-1".into(),
                owner_run_id: None,
                owner_title: "Auth Worker".into(),
                project_key: "proj-a".into(),
                paths: vec!["src/auth".into()],
                reason: Some("auth task".into()),
                acquired_at_ms: 1,
                auto_acquired: false,
            }],
        )
        .unwrap();

        let srv = HookServer::start(sock, Some(events_dir.clone()), None).unwrap();
        let tok_owner = srv.issue_for_project(
            "term-1",
            1,
            "proj-a",
            Some(proj.clone()),
            Some(proj.clone()),
        );
        let tok_sib = srv.issue_for_project(
            "term-2",
            1,
            "proj-a",
            Some(proj.clone()),
            Some(proj.clone()),
        );
        let tok_wl = srv.issue_isolated("term-wl", 1);

        let send_hook = |wire: Value| -> String {
            let mut client = UnixStream::connect(srv.socket_path()).unwrap();
            client
                .set_read_timeout(Some(Duration::from_secs(2)))
                .unwrap();
            let raw = serde_json::to_string(&wire).unwrap();
            client.write_all(raw.as_bytes()).unwrap();
            client.shutdown(Shutdown::Write).unwrap();
            let mut resp = String::new();
            client.read_to_string(&mut resp).unwrap();
            resp
        };

        // 1. Sibling Edit on claimed file is DENIED with actionable reason naming owner.
        let edit_payload = serde_json::to_string(&json!({
            "hook_event_name": "PreToolUse",
            "tool_name": "Edit",
            "tool_use_id": "tu-1",
            "tool_input": { "file_path": "src/auth/jwt.rs" },
        }))
        .unwrap();
        let deny_raw = send_hook(json!({
            "v": 1,
            "token": tok_sib,
            "terminalId": "term-2",
            "generation": 1,
            "cli": "claude",
            "payload": edit_payload,
        }));
        let deny_json: Value = serde_json::from_str(deny_raw.trim()).unwrap();
        assert_eq!(deny_json["preToolUseDecision"], "deny");
        let reason = deny_json["preToolUseReason"].as_str().unwrap();
        assert!(reason.contains("Auth Worker"));
        assert!(reason.contains("term-1"));
        assert!(reason.contains("src/auth"));

        // 2. Multi-file apply_patch where second file collides is DENIED too.
        let patch_payload = serde_json::to_string(&json!({
            "hook_event_name": "PreToolUse",
            "tool_name": "apply_patch",
            "tool_input": { "patch": "*** Update File: src/other.rs\n*** Update File: src/auth/jwt.rs\n" },
        }))
        .unwrap();
        let patch_deny = send_hook(json!({
            "v": 1,
            "token": tok_sib,
            "terminalId": "term-2",
            "generation": 1,
            "cli": "codex",
            "payload": patch_payload,
        }));
        let patch_json: Value = serde_json::from_str(patch_deny.trim()).unwrap();
        assert_eq!(patch_json["preToolUseDecision"], "deny");

        // 3. rename_file targeting a claimed destination is DENIED even if source is unclaimed.
        let rename_payload = serde_json::to_string(&json!({
            "hook_event_name": "PreToolUse",
            "tool_name": "rename_file",
            "tool_input": { "old_path": "src/other.rs", "new_path": "src/auth/moved.rs" },
        }))
        .unwrap();
        let rename_deny = send_hook(json!({
            "v": 1,
            "token": tok_sib,
            "terminalId": "term-2",
            "generation": 1,
            "cli": "muse",
            "payload": rename_payload,
        }));
        let rename_json: Value = serde_json::from_str(rename_deny.trim()).unwrap();
        assert_eq!(rename_json["preToolUseDecision"], "deny");

        // 4. Owner editing own claimed file is ALLOWED.
        let owner_resp = send_hook(json!({
            "v": 1,
            "token": tok_owner,
            "terminalId": "term-1",
            "generation": 1,
            "cli": "claude",
            "payload": edit_payload,
        }));
        assert!(owner_resp.trim().is_empty());

        // 5. Sibling Read on claimed file is ALLOWED.
        let read_payload = serde_json::to_string(&json!({
            "hook_event_name": "PreToolUse",
            "tool_name": "Read",
            "tool_input": { "file_path": "src/auth/jwt.rs" },
        }))
        .unwrap();
        let read_resp = send_hook(json!({
            "v": 1,
            "token": tok_sib,
            "terminalId": "term-2",
            "generation": 1,
            "cli": "claude",
            "payload": read_payload,
        }));
        assert!(read_resp.trim().is_empty());

        // 6. Sibling editing disjoint path is ALLOWED.
        let disjoint_payload = serde_json::to_string(&json!({
            "hook_event_name": "PreToolUse",
            "tool_name": "Write",
            "tool_input": { "file_path": "src/other.rs" },
        }))
        .unwrap();
        let disjoint_resp = send_hook(json!({
            "v": 1,
            "token": tok_sib,
            "terminalId": "term-2",
            "generation": 1,
            "cli": "muse",
            "payload": disjoint_payload,
        }));
        assert!(disjoint_resp.trim().is_empty());

        // 7. Worldline isolated token is never blocked by main-tree claims.
        let wl_resp = send_hook(json!({
            "v": 1,
            "token": tok_wl,
            "terminalId": "term-wl",
            "generation": 1,
            "cli": "claude",
            "payload": edit_payload,
        }));
        assert!(wl_resp.trim().is_empty());

        // 7b. Truncated (>32 KiB) multi-file apply_patch fails closed while sibling claims exist.
        let trunc_patch = send_hook(json!({
            "v": 1,
            "token": tok_sib,
            "terminalId": "term-2",
            "generation": 1,
            "cli": "codex",
            "head": r#"{"hook_event_name":"PreToolUse","tool_name":"apply_patch","tool_input":{"patch":"*** Update File: src/other.rs\n+hi"#,
            "tail": r#"+end"}}"#,
        }));
        let trunc_json: Value = serde_json::from_str(trunc_patch.trim()).unwrap();
        assert_eq!(trunc_json["preToolUseDecision"], "deny");
        assert!(
            trunc_json["preToolUseReason"]
                .as_str()
                .unwrap()
                .contains("oversized")
        );

        // 7c. post_stop: true mutating tool still enforces sibling claims.
        let post_stop_edit = serde_json::to_string(&json!({
            "hook_event_name": "PreToolUse",
            "tool_name": "Edit",
            "post_stop": true,
            "tool_input": { "file_path": "src/auth/jwt.rs" },
        }))
        .unwrap();
        let ps_deny = send_hook(json!({
            "v": 1,
            "token": tok_sib,
            "terminalId": "term-2",
            "generation": 1,
            "cli": "muse",
            "payload": post_stop_edit,
        }));
        let ps_json: Value = serde_json::from_str(ps_deny.trim()).unwrap();
        assert_eq!(ps_json["preToolUseDecision"], "deny");

        // 8. Corrupt claims snapshot fails closed (DENIED) even when tool has no extracted path.
        fs::write(
            events_dir.join(project_claims_file_name("proj-a")),
            b"{corrupt",
        )
        .unwrap();
        let corrupt_resp = send_hook(json!({
            "v": 1,
            "token": tok_sib,
            "terminalId": "term-2",
            "generation": 1,
            "cli": "claude",
            "payload": disjoint_payload,
        }));
        let corrupt_json: Value = serde_json::from_str(corrupt_resp.trim()).unwrap();
        assert_eq!(corrupt_json["preToolUseDecision"], "deny");

        let drained = srv.drain();
        assert!(drained.iter().any(|m| {
            m.pre_tool_denied_reason
                .as_deref()
                .is_some_and(|r| r.contains("Auth Worker"))
        }));

        drop(srv);
        let _ = fs::remove_dir_all(&dir);
    }
}
