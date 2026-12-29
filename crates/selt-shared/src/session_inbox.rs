//! Durable, FIFO, multi-writer session inbox for cross-session messages,
//! handoff completions, and async subagent results.
//!
//! Stored under `<events_dir>/inbox-<terminal_id>/` as individual JSON files
//! written via atomic rename (`0o600` on Unix) and drained via atomic rename
//! to `.claimed-<claimer_id>-<name>` so concurrent writers never lose messages
//! and concurrent readers deliver each message exactly once.

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, DirBuilder};
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use serde::{Deserialize, Serialize};

use crate::durable_write::atomic_write_no_sync;
use crate::subagent_wire::{
    BoundedRead, MAX_SUBAGENT_TOUCHED, is_valid_terminal_id, read_bounded_file,
};

pub const SESSION_INBOX_VERSION: u32 = 1;
pub const MAX_SESSION_INBOX_MSGS: usize = 64;
pub const MAX_SESSION_INBOX_BODY_CHARS: usize = 12_000;
pub const MAX_SESSION_INBOX_FILE_BYTES: usize = 32 * 1024;
/// Maximum consecutive inter-session messages without a local file edit or human input.
/// `SessionInboxMessage::hop` tracks this no-progress counter and resets to 0 on a
/// successful local file edit or human input.
pub const MAX_NO_PROGRESS_HOPS: u8 = 4;

const NOTICE_PREVIEW_MAX_CHARS: usize = 90;

static MSG_SEQ: AtomicU64 = AtomicU64::new(0);
static FILE_SEQ: AtomicU64 = AtomicU64::new(0);

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionInboxKind {
    SessionMessage,
    HandoffCompleted,
    SubagentCompleted,
    BoardNote,
    TaskUnblocked,
}

fn is_false(v: &bool) -> bool {
    !*v
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionInboxMessage {
    pub version: u32,
    pub id: String,
    pub kind: SessionInboxKind,
    #[serde(default)]
    pub from_session_id: Option<String>,
    #[serde(default)]
    pub from_terminal_id: Option<String>,
    #[serde(default)]
    pub from_title: Option<String>,
    #[serde(default)]
    pub topic: Option<String>,
    #[serde(default)]
    pub outcome: Option<String>,
    #[serde(default)]
    pub remaining_siblings: Option<usize>,
    pub body: String,
    #[serde(default)]
    pub hop: u8,
    pub created_at: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage: Option<crate::usage::UsageTotals>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub touched_paths: Vec<String>,
    /// Host-stamped bilateral progress flag for peer DMs when the sender edited disk
    /// since the recipient last heard from it (including unpathed edits such as `patch`).
    #[serde(default, skip_serializing_if = "is_false")]
    pub peer_made_progress: bool,
    /// Host-stamped list of worker terminal IDs that contributed verified disk edits in a
    /// consolidated `TaskUnblocked` batch wake, so hop resets stay scoped to those workers.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub progress_terminal_ids: Vec<String>,
}

impl SessionInboxMessage {
    pub fn new(kind: SessionInboxKind, body: impl Into<String>) -> Self {
        let created_at = crate::now_ms();
        let seq = MSG_SEQ.fetch_add(1, Ordering::Relaxed);
        let id = format!("msg-{created_at}-{}-{seq}", std::process::id());
        Self {
            version: SESSION_INBOX_VERSION,
            id,
            kind,
            from_session_id: None,
            from_terminal_id: None,
            from_title: None,
            topic: None,
            outcome: None,
            remaining_siblings: None,
            body: body.into(),
            hop: 0,
            created_at,
            usage: None,
            touched_paths: Vec::new(),
            peer_made_progress: false,
            progress_terminal_ids: Vec::new(),
        }
    }
}

/// Resolve `<events_dir>/inbox-<terminal_id>` after validating `terminal_id`.
pub fn session_inbox_dir(events_dir: &Path, terminal_id: &str) -> Option<PathBuf> {
    is_valid_terminal_id(terminal_id).then(|| events_dir.join(format!("inbox-{terminal_id}")))
}

fn is_non_symlink_dir(path: &Path) -> bool {
    fs::symlink_metadata(path)
        .map(|meta| meta.is_dir() && !meta.file_type().is_symlink())
        .unwrap_or(false)
}

fn ensure_inbox_dir(events_dir: &Path, dir: &Path) -> Result<(), String> {
    match fs::symlink_metadata(dir) {
        Ok(meta) => {
            if meta.is_dir() && !meta.file_type().is_symlink() {
                return Ok(());
            }
            return Err("session inbox path is not a regular directory".to_string());
        }
        Err(err) if err.kind() == ErrorKind::NotFound => {}
        Err(err) => return Err(format!("failed to inspect session inbox dir: {err}")),
    }

    fs::create_dir_all(events_dir)
        .map_err(|err| format!("failed to create events dir for session inbox: {err}"))?;

    #[cfg(unix)]
    let created = {
        use std::os::unix::fs::DirBuilderExt as _;
        DirBuilder::new().mode(0o700).create(dir)
    };
    #[cfg(not(unix))]
    let created = DirBuilder::new().create(dir);
    match created {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == ErrorKind::AlreadyExists => {
            if is_non_symlink_dir(dir) {
                Ok(())
            } else {
                Err("session inbox path is not a regular directory".to_string())
            }
        }
        Err(err) => Err(format!("failed to create session inbox dir: {err}")),
    }
}

fn is_valid_inbox_json_file(path: &Path, name: &str) -> bool {
    if name.starts_with('.') || !name.ends_with(".json") {
        return false;
    }
    fs::symlink_metadata(path)
        .map(|meta| meta.file_type().is_file() && !meta.file_type().is_symlink())
        .unwrap_or(false)
}

fn is_valid_claimer_id(claimer_id: &str) -> bool {
    !claimer_id.is_empty()
        && claimer_id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

/// Validate and append a message to `<events_dir>/inbox-<target_terminal_id>/`.
const STALE_CLAIM_GRACE: std::time::Duration = std::time::Duration::from_secs(60);

fn validate_inbox_message(msg: &SessionInboxMessage) -> Result<(), String> {
    if msg.version != SESSION_INBOX_VERSION {
        return Err(format!(
            "unsupported session inbox version: {}",
            msg.version
        ));
    }
    if msg.id.trim().is_empty() {
        return Err("session inbox message id must not be empty".to_string());
    }
    if msg.hop > MAX_NO_PROGRESS_HOPS {
        return Err(format!(
            "no-progress inter-session hop limit exceeded ({}/{MAX_NO_PROGRESS_HOPS})",
            msg.hop
        ));
    }
    if msg.body.contains('\0') {
        return Err("session inbox message body must not contain NUL bytes".to_string());
    }
    if msg.body.trim().is_empty() {
        return Err("session inbox message body must not be empty".to_string());
    }
    if msg.body.chars().count() > MAX_SESSION_INBOX_BODY_CHARS {
        return Err(format!(
            "session inbox message body exceeds {MAX_SESSION_INBOX_BODY_CHARS} characters"
        ));
    }
    if msg.touched_paths.len() > MAX_SUBAGENT_TOUCHED {
        return Err(format!(
            "session inbox touched_paths exceeds {MAX_SUBAGENT_TOUCHED} entries"
        ));
    }
    for path in &msg.touched_paths {
        if path.contains('\0') {
            return Err("session inbox touched path must not contain NUL bytes".to_string());
        }
        if path.trim().is_empty() {
            return Err("session inbox touched path must not be empty".to_string());
        }
        if path.chars().count() > 512 {
            return Err("session inbox touched path exceeds 512 characters".to_string());
        }
    }
    if msg.progress_terminal_ids.len() > 32 {
        return Err("session inbox progress_terminal_ids exceeds 32 entries".to_string());
    }
    for tid in &msg.progress_terminal_ids {
        if !is_valid_terminal_id(tid) {
            return Err(
                "session inbox progress_terminal_ids contains invalid terminal id".to_string(),
            );
        }
    }
    Ok(())
}

pub fn append_session_inbox_message(
    events_dir: &Path,
    target_terminal_id: &str,
    msg: &SessionInboxMessage,
) -> Result<String, String> {
    let dir = session_inbox_dir(events_dir, target_terminal_id)
        .ok_or_else(|| "invalid target terminal id".to_string())?;
    validate_inbox_message(msg)?;

    ensure_inbox_dir(events_dir, &dir)?;

    let existing = fs::read_dir(&dir)
        .map_err(|err| format!("failed to read session inbox dir: {err}"))?
        .flatten()
        .filter(|entry| {
            let name = entry.file_name();
            let Some(name_str) = name.to_str() else {
                return false;
            };
            is_valid_inbox_json_file(&entry.path(), name_str)
        })
        .count();
    if existing >= MAX_SESSION_INBOX_MSGS {
        return Err(format!(
            "target session inbox is full ({MAX_SESSION_INBOX_MSGS} unread messages)"
        ));
    }

    let bytes = serde_json::to_vec(msg).map_err(|err| err.to_string())?;
    if bytes.len() > MAX_SESSION_INBOX_FILE_BYTES {
        return Err(format!(
            "session inbox message exceeds {MAX_SESSION_INBOX_FILE_BYTES} bytes"
        ));
    }

    let seq = FILE_SEQ.fetch_add(1, Ordering::Relaxed);
    let file_name = format!(
        "{:020}-{}-{:06}.json",
        msg.created_at,
        std::process::id(),
        seq
    );
    atomic_write_no_sync(&dir.join(file_name), &bytes).map_err(|err| err.to_string())?;
    Ok(msg.id.clone())
}

/// Non-mutating check for at least one unread non-symlink `.json` message.
pub fn has_unread_session_inbox(events_dir: &Path, terminal_id: &str) -> bool {
    let Some(dir) = session_inbox_dir(events_dir, terminal_id) else {
        return false;
    };
    if !is_non_symlink_dir(&dir) {
        return false;
    }
    let Ok(entries) = fs::read_dir(&dir) else {
        return false;
    };
    entries.flatten().any(|entry| {
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else {
            return false;
        };
        is_valid_inbox_json_file(&entry.path(), name_str)
    })
}

/// Non-mutating count of unread non-symlink `.json` messages.
/// Call on background threads only — never on the Rune UI thread.
pub fn count_unread_session_inbox(events_dir: &Path, terminal_id: &str) -> usize {
    let Some(dir) = session_inbox_dir(events_dir, terminal_id) else {
        return 0;
    };
    if !is_non_symlink_dir(&dir) {
        return 0;
    }
    let Ok(entries) = fs::read_dir(&dir) else {
        return 0;
    };
    entries
        .flatten()
        .filter(|entry| {
            let name = entry.file_name();
            let Some(name_str) = name.to_str() else {
                return false;
            };
            is_valid_inbox_json_file(&entry.path(), name_str)
        })
        .count()
}

/// Non-mutating check for at least one pending unread non-symlink `.json` message.
pub fn has_pending_session_inbox(events_dir: &Path, terminal_id: &str) -> bool {
    has_unread_session_inbox(events_dir, terminal_id)
}

fn sorted_unread_inbox_names(dir: &Path) -> Vec<String> {
    if !is_non_symlink_dir(dir) {
        return Vec::new();
    }
    let Ok(entries) = fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut names: Vec<String> = entries
        .flatten()
        .filter_map(|entry| {
            let name = entry.file_name().into_string().ok()?;
            is_valid_inbox_json_file(&entry.path(), &name).then_some(name)
        })
        .collect();
    names.sort();
    names
}

/// Non-mutating FIFO read of all unread, valid messages currently on disk for `terminal_id`.
pub fn peek_session_inbox(events_dir: &Path, terminal_id: &str) -> Vec<SessionInboxMessage> {
    let Some(dir) = session_inbox_dir(events_dir, terminal_id) else {
        return Vec::new();
    };
    let mut messages = Vec::new();
    for name in sorted_unread_inbox_names(&dir) {
        let path = dir.join(&name);
        let BoundedRead::Ok(raw) = read_bounded_file(&path, MAX_SESSION_INBOX_FILE_BYTES) else {
            continue;
        };
        let Ok(msg) = serde_json::from_str::<SessionInboxMessage>(&raw) else {
            continue;
        };
        if validate_inbox_message(&msg).is_err() {
            continue;
        }
        messages.push(msg);
    }
    messages
}

/// Atomically claim, read, remove, and validate all unread messages in FIFO order.
pub fn drain_session_inbox(
    events_dir: &Path,
    terminal_id: &str,
    claimer_id: &str,
) -> Vec<SessionInboxMessage> {
    if !is_valid_claimer_id(claimer_id) {
        return Vec::new();
    }
    let Some(dir) = session_inbox_dir(events_dir, terminal_id) else {
        return Vec::new();
    };
    let names = sorted_unread_inbox_names(&dir);

    let mut messages = Vec::new();
    for name in names {
        let src = dir.join(&name);
        let claimed = dir.join(format!(".claimed-{claimer_id}-{name}"));
        if fs::rename(&src, &claimed).is_err() {
            continue;
        }
        let read_res = read_bounded_file(&claimed, MAX_SESSION_INBOX_FILE_BYTES);
        let _ = fs::remove_file(&claimed);
        let BoundedRead::Ok(raw) = read_res else {
            continue;
        };
        let Ok(msg) = serde_json::from_str::<SessionInboxMessage>(&raw) else {
            continue;
        };
        if validate_inbox_message(&msg).is_err() {
            continue;
        }
        messages.push(msg);
    }
    messages
}

fn sweep_stale_session_inbox_claims_older_than(
    events_dir: &Path,
    terminal_id: &str,
    max_age: std::time::Duration,
) -> usize {
    let Some(dir) = session_inbox_dir(events_dir, terminal_id) else {
        return 0;
    };
    if !is_non_symlink_dir(&dir) {
        return 0;
    }
    let Ok(entries) = fs::read_dir(&dir) else {
        return 0;
    };
    let mut removed = 0usize;
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else {
            continue;
        };
        if !(name_str.starts_with(".claimed-") || name_str.ends_with(".tmp")) {
            continue;
        }
        let path = entry.path();
        let is_stale = fs::symlink_metadata(&path)
            .ok()
            .and_then(|meta| meta.modified().ok())
            .and_then(|mtime| mtime.elapsed().ok())
            .is_some_and(|age| age >= max_age);
        if is_stale && fs::remove_file(path).is_ok() {
            removed += 1;
        }
    }
    removed
}

/// Remove stale `.claimed-*` and `*.tmp` files older than the in-flight grace window.
pub fn sweep_stale_session_inbox_claims(events_dir: &Path, terminal_id: &str) -> usize {
    sweep_stale_session_inbox_claims_older_than(events_dir, terminal_id, STALE_CLAIM_GRACE)
}

fn sender_label(msg: &SessionInboxMessage) -> &str {
    msg.from_title
        .as_deref()
        .filter(|s| !s.trim().is_empty())
        .or_else(|| {
            msg.from_session_id
                .as_deref()
                .filter(|s| !s.trim().is_empty())
        })
        .or_else(|| {
            msg.from_terminal_id
                .as_deref()
                .filter(|s| !s.trim().is_empty())
        })
        .unwrap_or("unknown")
}

fn collapsed_preview(raw: &str, max_chars: usize) -> String {
    let collapsed = raw
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    if collapsed.chars().count() <= max_chars {
        return collapsed;
    }
    let mut out: String = collapsed
        .chars()
        .take(max_chars.saturating_sub(1))
        .collect();
    out.push('…');
    out
}

fn normalized_topic(msg: &SessionInboxMessage) -> Option<&str> {
    msg.topic
        .as_deref()
        .map(str::trim)
        .filter(|t| !t.is_empty())
}

/// Returns `true` for messages exempt from **collaboration pause** (`project_paused == true`):
/// human-authored board notes (`hop == 0`, no sender terminal) and host-generated
/// lifecycle events (`HandoffCompleted`, `SubagentCompleted`, `TaskUnblocked` at `hop == 0`).
/// Agent-originated `SessionMessage`s are NEVER pause-exempt, even when they carry
/// edit evidence or bilateral progress flags.
pub fn is_pause_exempt_inbox_message(msg: &SessionInboxMessage) -> bool {
    msg.hop == 0
        && ((msg.kind == SessionInboxKind::BoardNote && msg.from_terminal_id.is_none())
            || matches!(
                msg.kind,
                SessionInboxKind::HandoffCompleted
                    | SessionInboxKind::SubagentCompleted
                    | SessionInboxKind::TaskUnblocked
            ))
}

/// Returns `true` for human, system lifecycle, or host-verified edit-carrying inbox messages
/// (`hop == 0`) that bypass inter-agent no-progress hop limits when collaboration is not paused.
pub fn is_exempt_inbox_message(msg: &SessionInboxMessage) -> bool {
    is_pause_exempt_inbox_message(msg)
        || (msg.hop == 0
            && msg.kind == SessionInboxKind::SessionMessage
            && (!msg.touched_paths.is_empty() || msg.peer_made_progress))
}

/// Returns `true` for a message that resets the recipient's no-progress hop
/// counter: a human `BoardNote` (`hop == 0`, no sender terminal), a
/// `HandoffCompleted`/`SubagentCompleted` carrying non-empty `touched_paths`
/// (a delegated edit is progress), a host-verified `SessionMessage` (`hop == 0`
/// with `touched_paths` or `peer_made_progress`), or a consolidated batch
/// `TaskUnblocked` (`hop == 0` with `touched_paths` or `progress_terminal_ids`).
pub fn is_hop_reset_inbox_message(msg: &SessionInboxMessage) -> bool {
    match msg.kind {
        SessionInboxKind::BoardNote => msg.hop == 0 && msg.from_terminal_id.is_none(),
        SessionInboxKind::HandoffCompleted | SessionInboxKind::SubagentCompleted => {
            !msg.touched_paths.is_empty()
        }
        SessionInboxKind::SessionMessage => {
            msg.hop == 0 && (!msg.touched_paths.is_empty() || msg.peer_made_progress)
        }
        SessionInboxKind::TaskUnblocked => {
            msg.hop == 0 && (!msg.touched_paths.is_empty() || !msg.progress_terminal_ids.is_empty())
        }
    }
}

/// Apply an ordered batch of inbox messages to the caller's no-progress hop counter.
///
/// - Human `BoardNote` (`hop == 0`, `from_terminal_id.is_none()`) resets hops to `0`.
/// - `SessionMessage` takes `hops.max(msg.hop)`, capped at `MAX_NO_PROGRESS_HOPS`.
/// - Agent `BoardNote` (`from_terminal_id.is_some()`) increments hops by 1 per
///   batch (not per note), capped at `MAX_NO_PROGRESS_HOPS`, until a reset.
/// - `HandoffCompleted`/`SubagentCompleted` with non-empty `touched_paths`
///   reset hops to `0`; with empty `touched_paths` they leave hops unchanged.
/// - `TaskUnblocked` leaves hops unchanged.
pub fn apply_inbox_batch_hop(current_hops: u8, msgs: &[SessionInboxMessage]) -> u8 {
    let mut hops = current_hops;
    let mut counted_agent_board_note = false;
    for msg in msgs {
        if is_hop_reset_inbox_message(msg) {
            hops = 0;
            counted_agent_board_note = false;
            continue;
        }
        match msg.kind {
            SessionInboxKind::SessionMessage => {
                hops = hops.max(msg.hop).min(MAX_NO_PROGRESS_HOPS);
            }
            SessionInboxKind::BoardNote if msg.from_terminal_id.is_some() => {
                if !counted_agent_board_note {
                    hops = hops.saturating_add(1).min(MAX_NO_PROGRESS_HOPS);
                    counted_agent_board_note = true;
                }
            }
            SessionInboxKind::BoardNote
            | SessionInboxKind::HandoffCompleted
            | SessionInboxKind::SubagentCompleted
            | SessionInboxKind::TaskUnblocked => {}
        }
    }
    hops
}

/// Canonical symmetric key for an unordered pair of terminal IDs so hop tracking
/// and bilateral edit resets are shared by both peers regardless of direction.
pub fn canonical_peer_pair(a: &str, b: &str) -> (String, String) {
    if a <= b {
        (a.to_string(), b.to_string())
    } else {
        (b.to_string(), a.to_string())
    }
}

/// Extract a peer terminal ID from any peer-directed hop target key
/// (`peer:<tid>`, `send:<tid>`, `review:<tid>`, or `reopen:<tid>`).
/// Returns `None` for non-peer scopes such as `board:<topic>` or `review-target:<target>`.
pub fn extract_peer_terminal_from_target_key(target_key: &str) -> Option<&str> {
    let rest = target_key
        .strip_prefix("peer:")
        .or_else(|| target_key.strip_prefix("send:"))
        .or_else(|| target_key.strip_prefix("review:"))
        .or_else(|| target_key.strip_prefix("reopen:"))?;
    let trimmed = rest.trim();
    if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("unknown") {
        None
    } else {
        Some(trimmed)
    }
}

/// Canonical per-pair no-progress hop tracker shared by `HookServer` and the
/// desktop runtime.
///
/// - Direct peer interactions (`send`, `review`, `reopen`) are keyed by the
///   canonical unordered pair `(min(a, b), max(a, b))`, so an orchestrator
///   talking to N distinct workers never trips a false global cap while a
///   zero-edit ping-pong between any two tabs still stops at `MAX_NO_PROGRESS_HOPS`.
/// - When either peer edits a file on disk (or receives human input / closes),
///   `reset_all_for_terminal` clears every pair containing that terminal
///   (bilateral edit reset) without unlocking unrelated stuck pairs.
/// - Non-peer topics (`board:<topic>`, `review-target:<target>`) stay isolated
///   in `scoped_targets`, and truly unattributed messages use `unattributed`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PeerHopTracker {
    unattributed: BTreeMap<String, u8>,
    peer_pairs: BTreeMap<(String, String), u8>,
    /// Directed `(terminal_id, peer_id) -> highest hop already observed by terminal_id`.
    /// Kept separate from `peer_pairs` so sending the final allowed hop (`MAX_NO_PROGRESS_HOPS`)
    /// from `A -> B` caps `A`'s outbound sends (`peer_pairs`) and `A`'s inbound gating from `B`
    /// without black-holing that in-flight hop-4 message before `B` receives it via inbox delivery.
    seen_hops_by_peer: BTreeMap<(String, String), u8>,
    scoped_targets: BTreeMap<(String, String), u8>,
}

impl PeerHopTracker {
    pub fn set_unattributed_hops(&mut self, terminal_id: &str, hops: u8) {
        if hops == 0 {
            self.reset_all_for_terminal(terminal_id);
        } else {
            self.unattributed
                .insert(terminal_id.to_string(), hops.min(MAX_NO_PROGRESS_HOPS));
        }
    }

    /// Clear all hop state for `terminal_id`, including every peer pair
    /// containing `terminal_id` (bilateral reset). Returns the peer terminal IDs
    /// whose pairs were cleared.
    pub fn reset_all_for_terminal(&mut self, terminal_id: &str) -> Vec<String> {
        self.unattributed.remove(terminal_id);
        self.scoped_targets.retain(|(tid, _), _| tid != terminal_id);
        self.seen_hops_by_peer
            .retain(|(t, p), _| t != terminal_id && p != terminal_id);
        let mut affected_peers = Vec::new();
        self.peer_pairs.retain(|(a, b), _| {
            if a == terminal_id {
                affected_peers.push(b.clone());
                false
            } else if b == terminal_id {
                affected_peers.push(a.clone());
                false
            } else {
                true
            }
        });
        affected_peers
    }

    pub fn reset_peer_pair(&mut self, a: &str, b: &str) {
        self.peer_pairs.remove(&canonical_peer_pair(a, b));
        self.seen_hops_by_peer
            .remove(&(a.to_string(), b.to_string()));
        self.seen_hops_by_peer
            .remove(&(b.to_string(), a.to_string()));
    }

    pub fn unattributed_hop_for(&self, terminal_id: &str) -> u8 {
        self.unattributed.get(terminal_id).copied().unwrap_or(0)
    }

    pub fn effective_hop_for_peer(&self, source_tid: &str, peer_tid: &str) -> u8 {
        let pair_hop = self
            .peer_pairs
            .get(&canonical_peer_pair(source_tid, peer_tid))
            .copied()
            .unwrap_or(0);
        pair_hop.max(self.unattributed_hop_for(source_tid))
    }

    /// Highest hop `terminal_id` itself has already sent to or received from `peer_tid`.
    /// Used for inbound inbox gating so an in-flight final allowed hop (`MAX_NO_PROGRESS_HOPS`)
    /// from `peer_tid -> terminal_id` is still delivered before blocking subsequent replies.
    pub fn seen_hop_for_peer(&self, terminal_id: &str, peer_tid: &str) -> u8 {
        let seen = self
            .seen_hops_by_peer
            .get(&(terminal_id.to_string(), peer_tid.to_string()))
            .copied()
            .unwrap_or(0);
        seen.max(self.unattributed_hop_for(terminal_id))
    }

    pub fn effective_hop_for_scope(&self, source_tid: &str, scope_key: &str) -> u8 {
        let scope_hop = self
            .scoped_targets
            .get(&(source_tid.to_string(), scope_key.to_string()))
            .copied()
            .unwrap_or(0);
        scope_hop.max(self.unattributed_hop_for(source_tid))
    }

    pub fn effective_hop_for_target(&self, source_tid: &str, target_key: &str) -> u8 {
        if let Some(peer_tid) = extract_peer_terminal_from_target_key(target_key) {
            self.effective_hop_for_peer(source_tid, peer_tid)
        } else {
            self.effective_hop_for_scope(source_tid, target_key)
        }
    }

    pub fn record_peer_hop(&mut self, sender_tid: &str, recipient_tid: &str, hop: u8) {
        let capped = hop.min(MAX_NO_PROGRESS_HOPS);
        if capped == 0 {
            self.reset_peer_pair(sender_tid, recipient_tid);
            return;
        }
        let pair = canonical_peer_pair(sender_tid, recipient_tid);
        self.peer_pairs
            .entry(pair)
            .and_modify(|v| *v = (*v).max(capped))
            .or_insert(capped);
        self.seen_hops_by_peer
            .entry((sender_tid.to_string(), recipient_tid.to_string()))
            .and_modify(|v| *v = (*v).max(capped))
            .or_insert(capped);
    }

    pub fn record_target_hop(&mut self, source_tid: &str, target_key: &str, hop: u8) {
        if let Some(peer_tid) = extract_peer_terminal_from_target_key(target_key) {
            self.record_peer_hop(source_tid, peer_tid, hop);
            return;
        }
        let capped = hop.min(MAX_NO_PROGRESS_HOPS);
        let key = (source_tid.to_string(), target_key.to_string());
        if capped == 0 {
            self.scoped_targets.remove(&key);
        } else {
            self.scoped_targets
                .entry(key)
                .and_modify(|v| *v = (*v).max(capped))
                .or_insert(capped);
        }
    }

    pub fn has_any_entry_for_terminal(&self, terminal_id: &str) -> bool {
        self.unattributed.contains_key(terminal_id)
            || self
                .peer_pairs
                .keys()
                .any(|(a, b)| a == terminal_id || b == terminal_id)
            || self
                .seen_hops_by_peer
                .keys()
                .any(|(t, p)| t == terminal_id || p == terminal_id)
            || self.scoped_targets.keys().any(|(t, _)| t == terminal_id)
    }

    pub fn has_any_capped_entry_for_terminal(&self, terminal_id: &str) -> bool {
        self.unattributed_hop_for(terminal_id) >= MAX_NO_PROGRESS_HOPS
            || self
                .seen_hops_by_peer
                .iter()
                .any(|((t, _), &h)| t == terminal_id && h >= MAX_NO_PROGRESS_HOPS)
            || self
                .scoped_targets
                .iter()
                .any(|((t, _), &h)| t == terminal_id && h >= MAX_NO_PROGRESS_HOPS)
    }

    pub fn max_hop_for_terminal(&self, terminal_id: &str) -> u8 {
        let mut max_h = self.unattributed_hop_for(terminal_id);
        for ((a, b), &h) in &self.peer_pairs {
            if a == terminal_id || b == terminal_id {
                max_h = max_h.max(h);
            }
        }
        for ((t, _), &h) in &self.scoped_targets {
            if t == terminal_id {
                max_h = max_h.max(h);
            }
        }
        max_h
    }

    /// Returns `true` when `msg` should be held back for `terminal_id` due to
    /// collaboration pause or an exhausted hop counter for its specific peer/topic.
    pub fn is_message_blocked_for_terminal(
        &self,
        terminal_id: &str,
        msg: &SessionInboxMessage,
        project_paused: bool,
    ) -> bool {
        if project_paused {
            return !is_pause_exempt_inbox_message(msg);
        }
        if is_exempt_inbox_message(msg) {
            return false;
        }
        match msg.kind {
            SessionInboxKind::SessionMessage => {
                if let Some(from_tid) = msg
                    .from_terminal_id
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty() && *s != terminal_id)
                {
                    self.seen_hop_for_peer(terminal_id, from_tid) >= MAX_NO_PROGRESS_HOPS
                } else {
                    self.unattributed_hop_for(terminal_id) >= MAX_NO_PROGRESS_HOPS
                }
            }
            SessionInboxKind::BoardNote => {
                let topic = msg
                    .topic
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .unwrap_or("general")
                    .to_ascii_lowercase();
                self.effective_hop_for_scope(terminal_id, &format!("board:{topic}"))
                    >= MAX_NO_PROGRESS_HOPS
            }
            SessionInboxKind::HandoffCompleted
            | SessionInboxKind::SubagentCompleted
            | SessionInboxKind::TaskUnblocked => false,
        }
    }

    /// Apply a delivered inbox batch to `terminal_id`'s per-pair, per-topic, and
    /// unattributed hop counters. Returns `max_hop_for_terminal(terminal_id)`.
    pub fn apply_inbox_batch(&mut self, terminal_id: &str, msgs: &[SessionInboxMessage]) -> u8 {
        let mut seen_board_topics: BTreeSet<String> = BTreeSet::new();
        for msg in msgs {
            if is_hop_reset_inbox_message(msg) {
                if (msg.kind == SessionInboxKind::BoardNote && msg.from_terminal_id.is_none())
                    || msg.kind == SessionInboxKind::SubagentCompleted
                {
                    self.reset_all_for_terminal(terminal_id);
                    seen_board_topics.clear();
                } else if !msg.progress_terminal_ids.is_empty() {
                    for peer_tid in &msg.progress_terminal_ids {
                        let trimmed = peer_tid.trim();
                        if !trimmed.is_empty() && trimmed != terminal_id {
                            self.reset_peer_pair(terminal_id, trimmed);
                        }
                    }
                } else if let Some(from_tid) = msg
                    .from_terminal_id
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty() && *s != terminal_id)
                {
                    self.reset_peer_pair(terminal_id, from_tid);
                } else {
                    self.reset_all_for_terminal(terminal_id);
                    seen_board_topics.clear();
                }
                continue;
            }
            match msg.kind {
                SessionInboxKind::SessionMessage => {
                    let h = msg.hop.min(MAX_NO_PROGRESS_HOPS);
                    if h > 0 {
                        if let Some(from_tid) = msg
                            .from_terminal_id
                            .as_deref()
                            .map(str::trim)
                            .filter(|s| !s.is_empty() && *s != terminal_id)
                        {
                            let pair = canonical_peer_pair(terminal_id, from_tid);
                            self.peer_pairs
                                .entry(pair)
                                .and_modify(|v| *v = (*v).max(h))
                                .or_insert(h);
                            self.seen_hops_by_peer
                                .entry((terminal_id.to_string(), from_tid.to_string()))
                                .and_modify(|v| *v = (*v).max(h))
                                .or_insert(h);
                        } else {
                            self.unattributed
                                .entry(terminal_id.to_string())
                                .and_modify(|v| *v = (*v).max(h))
                                .or_insert(h);
                        }
                    }
                }
                SessionInboxKind::BoardNote if msg.from_terminal_id.is_some() => {
                    for peer_tid in &msg.progress_terminal_ids {
                        let trimmed = peer_tid.trim();
                        if !trimmed.is_empty() && trimmed != terminal_id {
                            self.reset_peer_pair(terminal_id, trimmed);
                        }
                    }
                    let topic = msg
                        .topic
                        .as_deref()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .unwrap_or("general")
                        .to_ascii_lowercase();
                    if seen_board_topics.insert(topic.clone()) {
                        let key = (terminal_id.to_string(), format!("board:{topic}"));
                        let next = self
                            .scoped_targets
                            .get(&key)
                            .copied()
                            .unwrap_or(0)
                            .saturating_add(1)
                            .min(MAX_NO_PROGRESS_HOPS);
                        self.scoped_targets.insert(key, next);
                    }
                }
                SessionInboxKind::BoardNote
                | SessionInboxKind::HandoffCompleted
                | SessionInboxKind::SubagentCompleted
                | SessionInboxKind::TaskUnblocked => {}
            }
        }
        self.max_hop_for_terminal(terminal_id)
    }
}

/// Coalesce redundant `BoardNote`s in one drained batch before prompt formatting.
///
/// - For a named topic (not `"general"` and not `"peer-roster"`, case-insensitive),
///   only one note is kept: the latest occurrence, unless the final value is a
///   contiguous trailing run of identical bodies and an earlier note in that
///   trailing run carries a non-empty `from_session_id` the latest lacks, in
///   which case that richer trailing duplicate wins. A revert to an earlier
///   body after a different body therefore keeps the latest (reverted) body.
/// - For `"general"` and `"peer-roster"`, identical `(topic_lowercase,
///   body.trim())` notes are deduplicated, keeping the latest occurrence (or
///   the latest one with a non-empty `from_session_id`).
/// - All other message kinds are kept untouched in FIFO order, and kept
///   messages preserve their relative order.
pub fn coalesce_inbox_messages_for_prompt(
    msgs: &[SessionInboxMessage],
) -> Vec<&SessionInboxMessage> {
    use std::collections::{BTreeMap, BTreeSet};

    fn has_session_id(msg: &SessionInboxMessage) -> bool {
        msg.from_session_id
            .as_deref()
            .is_some_and(|s| !s.trim().is_empty())
    }
    fn topic_key(msg: &SessionInboxMessage) -> String {
        normalized_topic(msg)
            .unwrap_or("general")
            .to_ascii_lowercase()
    }
    fn is_unscoped_topic(key: &str) -> bool {
        key == "general" || key == "peer-roster"
    }

    let mut dropped: BTreeSet<usize> = BTreeSet::new();

    // BoardNote indices grouped by (already lowercased) topic.
    let mut by_topic: BTreeMap<String, Vec<usize>> = BTreeMap::new();
    for (idx, msg) in msgs.iter().enumerate() {
        if msg.kind == SessionInboxKind::BoardNote {
            by_topic.entry(topic_key(msg)).or_default().push(idx);
        }
    }

    for (key, indices) in &by_topic {
        let winner = if is_unscoped_topic(key) {
            // Deduplicate identical (topic, body) notes within this topic.
            let mut by_body: BTreeMap<String, Vec<usize>> = BTreeMap::new();
            for &idx in indices {
                by_body
                    .entry(msgs[idx].body.trim().to_string())
                    .or_default()
                    .push(idx);
            }
            for group in by_body.values() {
                let group_winner = group
                    .iter()
                    .rev()
                    .find(|&&idx| has_session_id(&msgs[idx]))
                    .copied()
                    .or_else(|| group.last().copied())
                    .unwrap_or(0);
                for &idx in group {
                    if idx != group_winner {
                        dropped.insert(idx);
                    }
                }
            }
            continue;
        } else {
            // Named topic: latest occurrence wins, with one exception — a
            // richer duplicate inside the contiguous trailing run of the
            // final body (strictly after any different body) beats a
            // session-id-less latest note.
            let last_idx = indices.last().copied().unwrap_or(0);
            let final_body = msgs[last_idx].body.trim();
            let trailing_start = indices
                .iter()
                .rposition(|&idx| msgs[idx].body.trim() != final_body)
                .map_or(0, |pos| pos + 1);
            let trailing = &indices[trailing_start..];
            if has_session_id(&msgs[last_idx]) {
                last_idx
            } else {
                trailing
                    .iter()
                    .rev()
                    .find(|&&idx| idx != last_idx && has_session_id(&msgs[idx]))
                    .copied()
                    .unwrap_or(last_idx)
            }
        };
        for &idx in indices {
            if idx != winner {
                dropped.insert(idx);
            }
        }
    }

    msgs.iter()
        .enumerate()
        .filter(|(idx, _)| !dropped.contains(idx))
        .map(|(_, msg)| msg)
        .collect()
}

/// Concise header label for an expandable incoming session-message card in the TUI.
pub fn format_inbox_card_header(msg: &SessionInboxMessage) -> String {
    match msg.kind {
        SessionInboxKind::HandoffCompleted => {
            let label = sender_label(msg);
            let outcome = msg.outcome.as_deref().unwrap_or("done");
            let sibling_suffix = match msg.remaining_siblings {
                Some(0) => ", all done".to_string(),
                Some(1) => ", 1 sibling left".to_string(),
                Some(n) => format!(", {n} siblings left"),
                None => String::new(),
            };
            format!("Handoff finished: {label} ({outcome}{sibling_suffix})")
        }
        SessionInboxKind::SessionMessage => {
            let label = sender_label(msg);
            format!("Message from {label}")
        }
        SessionInboxKind::SubagentCompleted => {
            let id = msg
                .from_session_id
                .as_deref()
                .filter(|s| !s.trim().is_empty())
                .or_else(|| msg.from_title.as_deref().filter(|s| !s.trim().is_empty()))
                .unwrap_or("unknown");
            let outcome = msg.outcome.as_deref().unwrap_or("done");
            format!("Subagent {id} {outcome}")
        }
        SessionInboxKind::BoardNote => {
            let label = sender_label(msg);
            match normalized_topic(msg).filter(|t| !t.eq_ignore_ascii_case("general")) {
                Some(topic) => format!("Plan Board [{topic}] from {label}"),
                None => format!("Plan Board from {label}"),
            }
        }
        SessionInboxKind::TaskUnblocked => match normalized_topic(msg) {
            Some(topic) => format!("Task unblocked: {topic}"),
            None => "Plan Board task unblocked".to_string(),
        },
    }
}

fn is_inbox_section_header_line(line: &str) -> bool {
    if !line.ends_with(']') {
        return false;
    }
    ((line.starts_with("[Handoff completed: ")
        || line.starts_with("[Message from session ")
        || line.starts_with("[Plan Board note: "))
        && line.contains(" | session="))
        || (line.starts_with("[Subagent result (async): ") && line.contains(" | outcome="))
        || (line.starts_with("[Task unblocked: ") && line.contains(" | "))
}

fn strip_outer_quotes(s: &str) -> &str {
    s.strip_prefix('"')
        .and_then(|v| v.strip_suffix('"'))
        .unwrap_or(s)
}

fn parse_inbox_section_header(line: &str) -> String {
    let inner = line
        .strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .unwrap_or(line);
    if let Some(rest) = inner.strip_prefix("Message from session ") {
        let title = strip_outer_quotes(rest.split(" | ").next().unwrap_or("").trim());
        let label = if title.is_empty() { "unknown" } else { title };
        return format!("Message from {label}");
    }
    if let Some(rest) = inner.strip_prefix("Handoff completed: ") {
        let mut parts = rest.split(" | ");
        let title = strip_outer_quotes(parts.next().unwrap_or("").trim());
        let label = if title.is_empty() { "unknown" } else { title };
        let mut outcome = "done";
        let mut siblings: Option<&str> = None;
        for part in parts {
            let p = part.trim();
            if let Some(o) = p.strip_prefix("outcome=") {
                outcome = o;
            } else if p == "all siblings done" {
                siblings = Some("all done");
            } else if p.ends_with("sibling remaining") || p.ends_with("siblings remaining") {
                siblings = Some(p);
            }
        }
        return match siblings {
            Some(sib) => {
                let sib_short = sib.replace(" remaining", " left");
                format!("Handoff finished: {label} ({outcome}, {sib_short})")
            }
            None => format!("Handoff finished: {label} ({outcome})"),
        };
    }
    if let Some(rest) = inner.strip_prefix("Subagent result (async): ") {
        let mut parts = rest.split(" | ");
        let id = parts.next().unwrap_or("unknown").trim();
        let outcome = parts
            .find_map(|p| p.trim().strip_prefix("outcome="))
            .unwrap_or("done");
        return format!("Subagent {id} {outcome}");
    }
    if let Some(rest) = inner.strip_prefix("Plan Board note: ") {
        let mut parts = rest.split(" | ");
        let topic = strip_outer_quotes(parts.next().unwrap_or("").trim());
        let from = parts
            .find_map(|p| {
                p.trim()
                    .strip_prefix("from=")
                    .map(|v| strip_outer_quotes(v.trim()))
            })
            .filter(|s| !s.is_empty())
            .unwrap_or("unknown");
        if !topic.is_empty() && !topic.eq_ignore_ascii_case("general") {
            return format!("Plan Board [{topic}] from {from}");
        }
        return format!("Plan Board from {from}");
    }
    if let Some(rest) = inner.strip_prefix("Task unblocked: ") {
        let topic = strip_outer_quotes(rest.split(" | ").next().unwrap_or("").trim());
        return if !topic.is_empty() {
            format!("Task unblocked: {topic}")
        } else {
            "Plan Board task unblocked".to_string()
        };
    }
    inner.to_string()
}

fn is_inbox_instruction_footer(line: &str) -> bool {
    line.starts_with("Reply with sessions(action=\"send\", ")
        || line.starts_with("Use sessions(action=\"read\", ")
        || line.starts_with("All handed-off siblings have finished. ")
        || line.starts_with("This is an informational update; ")
        || line.starts_with("Call sessions(action=\"board_read\") to inspect published contracts")
        || line.starts_with("Use `selt sessions list` ")
        || line.starts_with("Reply with `selt sessions send ")
        || line.starts_with("Use `selt board read` ")
}

/// Parse persisted [`format_inbox_messages_for_prompt`] output back into `(header, body)` pairs
/// for rendering expandable incoming session-message cards on `/resume`.
pub fn parse_inbox_prompt_sections(text: &str) -> Vec<(String, String)> {
    let mut sections: Vec<(String, bool, Vec<&str>)> = Vec::new();
    for line in text.lines() {
        if is_inbox_section_header_line(line) {
            let expects_footer = !line.starts_with("[Subagent result (async): ");
            sections.push((parse_inbox_section_header(line), expects_footer, Vec::new()));
        } else if let Some((_, _, body_lines)) = sections.last_mut() {
            body_lines.push(line);
        }
    }
    sections
        .into_iter()
        .map(|(header, expects_footer, mut body_lines)| {
            while body_lines.last().is_some_and(|l| l.trim().is_empty()) {
                body_lines.pop();
            }
            if expects_footer
                && body_lines
                    .last()
                    .is_some_and(|l| is_inbox_instruction_footer(l.trim()))
            {
                body_lines.pop();
            }
            while body_lines.last().is_some_and(|l| l.trim().is_empty()) {
                body_lines.pop();
            }
            (header, body_lines.join("\n"))
        })
        .collect()
}

/// Concise 1-line TUI banner describing a single delivered inbox message.
pub fn format_inbox_system_notice(msg: &SessionInboxMessage) -> String {
    match msg.kind {
        SessionInboxKind::HandoffCompleted => {
            let label = sender_label(msg);
            let outcome = msg.outcome.as_deref().unwrap_or("done");
            let sibling_suffix = match msg.remaining_siblings {
                Some(0) => ", all done".to_string(),
                Some(1) => ", 1 sibling left".to_string(),
                Some(n) => format!(", {n} siblings left"),
                None => String::new(),
            };
            format!("← Handoff finished: {label} ({outcome}{sibling_suffix})")
        }
        SessionInboxKind::SessionMessage => {
            let label = sender_label(msg);
            let preview = collapsed_preview(&msg.body, NOTICE_PREVIEW_MAX_CHARS);
            format!("← Message from {label}: {preview}")
        }
        SessionInboxKind::SubagentCompleted => {
            let id = msg
                .from_session_id
                .as_deref()
                .filter(|s| !s.trim().is_empty())
                .or_else(|| msg.from_title.as_deref().filter(|s| !s.trim().is_empty()))
                .unwrap_or("unknown");
            let outcome = msg.outcome.as_deref().unwrap_or("done");
            format!("← Subagent {id} {outcome}")
        }
        SessionInboxKind::BoardNote => {
            let label = sender_label(msg);
            let preview = collapsed_preview(&msg.body, NOTICE_PREVIEW_MAX_CHARS);
            match normalized_topic(msg).filter(|t| !t.eq_ignore_ascii_case("general")) {
                Some(topic) => format!("← Plan Board [{topic}] from {label}: {preview}"),
                None => format!("← Plan Board from {label}: {preview}"),
            }
        }
        SessionInboxKind::TaskUnblocked => {
            let preview = collapsed_preview(&msg.body, NOTICE_PREVIEW_MAX_CHARS);
            match normalized_topic(msg) {
                Some(topic) => format!("← Task unblocked [{topic}]: {preview}"),
                None => format!("← Task unblocked: {preview}"),
            }
        }
    }
}

/// Return `true` if `text` begins with one of the canonical headers emitted by
/// [`format_inbox_messages_for_prompt`].
pub fn is_session_inbox_prompt_text(text: &str) -> bool {
    text.starts_with("[Handoff completed: ")
        || text.starts_with("[Message from session ")
        || text.starts_with("[Subagent result (async): ")
        || text.starts_with("[Plan Board note: ")
        || text.starts_with("[Task unblocked: ")
}

/// Instruction footer style emitted by [`format_inbox_messages_for_prompt_with_style`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum InboxPromptFooterStyle {
    #[default]
    NativeTool,
    ExternalCli,
}

/// Format one or more inbox messages into a single user-role prompt string using
/// native `sessions(...)` tool instructions.
pub fn format_inbox_messages_for_prompt(msgs: &[SessionInboxMessage]) -> String {
    format_inbox_messages_for_prompt_with_style(msgs, InboxPromptFooterStyle::NativeTool)
}

/// Format one or more inbox messages into a single user-role prompt string with
/// the requested instruction footer style while keeping canonical headers intact.
pub fn format_inbox_messages_for_prompt_with_style(
    msgs: &[SessionInboxMessage],
    style: InboxPromptFooterStyle,
) -> String {
    let coalesced = coalesce_inbox_messages_for_prompt(msgs);
    let mut sections = Vec::with_capacity(coalesced.len());
    for msg in coalesced {
        let title = msg.from_title.as_deref().unwrap_or("untitled");
        let sid = msg.from_session_id.as_deref().unwrap_or("unknown");
        let tid = msg.from_terminal_id.as_deref().unwrap_or("unknown");
        let outcome = msg.outcome.as_deref().unwrap_or("done");
        let section = match msg.kind {
            SessionInboxKind::HandoffCompleted => {
                let sibling_status = match msg.remaining_siblings {
                    Some(0) => "all siblings done".to_string(),
                    Some(1) => "1 sibling remaining".to_string(),
                    Some(n) => format!("{n} siblings remaining"),
                    None => "standalone".to_string(),
                };
                let footer = match (msg.remaining_siblings, style) {
                    (Some(0), InboxPromptFooterStyle::NativeTool) => format!(
                        "All handed-off siblings have finished. Before responding to the user or closing tabs, review the touched files for cross-module contract/import mismatches and run a full integration build/typecheck/test check (exit 0). Use sessions(action=\"read\", session_id=\"{sid}\") to inspect output, sessions(action=\"send\", ...) to fix mismatches, or sessions(action=\"close\", terminal_id=\"{tid}\") once verified."
                    ),
                    (Some(0), InboxPromptFooterStyle::ExternalCli) => format!(
                        "All handed-off siblings have finished. Before responding to the user or closing tabs, review the touched files for cross-module contract/import mismatches and run a full integration build/typecheck/test check (exit 0). Use `selt sessions list` / `selt sessions send --terminal \"{tid}\" \"...\"` to follow up, or `selt sessions close --terminal \"{tid}\"` once verified."
                    ),
                    (_, InboxPromptFooterStyle::NativeTool) => format!(
                        "Use sessions(action=\"read\", session_id=\"{sid}\") for the full transcript, sessions(action=\"send\", ...) to follow up, or sessions(action=\"close\", terminal_id=\"{tid}\") once verified and no longer needed."
                    ),
                    (_, InboxPromptFooterStyle::ExternalCli) => format!(
                        "Use `selt sessions list` / `selt sessions send --terminal \"{tid}\" \"...\"` (or the `selt` MCP tools) to follow up, or `selt sessions close --terminal \"{tid}\"` once verified and no longer needed."
                    ),
                };
                format!(
                    "[Handoff completed: \"{title}\" | session={sid} | terminal={tid} | outcome={outcome} | {sibling_status}]\n{}\n{footer}",
                    msg.body
                )
            }
            SessionInboxKind::SessionMessage => {
                let footer = match style {
                    InboxPromptFooterStyle::NativeTool => format!(
                        "Reply with sessions(action=\"send\", session_id=\"{sid}\", message=\"...\") only if you have new substantive information or a concrete question—do NOT send pure acknowledgments or thank-you replies."
                    ),
                    InboxPromptFooterStyle::ExternalCli => format!(
                        "Reply with `selt sessions send --terminal \"{tid}\" \"...\"` (or MCP `sessions_send`) only if you have new substantive information or a concrete question—do NOT send pure acknowledgments or thank-you replies."
                    ),
                };
                format!(
                    "[Message from session \"{title}\" | session={sid} | terminal={tid}]\n{}\n{footer}",
                    msg.body
                )
            }
            SessionInboxKind::SubagentCompleted => {
                format!(
                    "[Subagent result (async): {sid} | outcome={outcome}]\n{}",
                    msg.body
                )
            }
            SessionInboxKind::BoardNote => {
                let topic = normalized_topic(msg).unwrap_or("general");
                let sender = sender_label(msg);
                let footer = match style {
                    InboxPromptFooterStyle::NativeTool => {
                        "This is an informational update; do NOT post an acknowledgment back. Use sessions(action=\"board_read\") to view all shared notes/contracts or sessions(action=\"board_post\", ...) only to publish new substantive updates."
                    }
                    InboxPromptFooterStyle::ExternalCli => {
                        "This is an informational update; do NOT post an acknowledgment back. Use `selt board read` (or MCP `board_read`) to view all shared notes/contracts or `selt board post` (or MCP `board_post`) only to publish new substantive updates."
                    }
                };
                format!(
                    "[Plan Board note: \"{topic}\" | from=\"{sender}\" | session={sid} | terminal={tid}]\n{}\n{footer}",
                    msg.body
                )
            }
            SessionInboxKind::TaskUnblocked => {
                let topic = normalized_topic(msg).unwrap_or("plan");
                let footer = match style {
                    InboxPromptFooterStyle::NativeTool => {
                        "Call sessions(action=\"board_read\") to inspect published contracts and sessions(action=\"plan_claim_next\") to claim the next ready task."
                    }
                    InboxPromptFooterStyle::ExternalCli => {
                        "Use `selt board read` (or MCP `board_read`) to inspect published contracts and `selt board task claim-next` (or MCP `plan_claim_next`) to claim the next ready task."
                    }
                };
                format!(
                    "[Task unblocked: \"{topic}\" | from=\"{title}\" | session={sid} | terminal={tid}]\n{}\n{footer}",
                    msg.body
                )
            }
        };
        sections.push(section);
    }
    sections.join("\n\n")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::thread;

    static TEST_SEQ: AtomicU64 = AtomicU64::new(0);

    fn temp_events_dir(label: &str) -> PathBuf {
        let n = TEST_SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "selt-session-inbox-{label}-{}-{n}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn appends_and_drains_in_fifo_order() {
        let events = temp_events_dir("fifo");
        assert!(!has_unread_session_inbox(&events, "term-1"));

        for i in 0..5 {
            let mut msg =
                SessionInboxMessage::new(SessionInboxKind::SessionMessage, format!("message {i}"));
            msg.created_at = 1_700_000_000_000 + i;
            append_session_inbox_message(&events, "term-1", &msg).unwrap();
        }
        assert!(has_unread_session_inbox(&events, "term-1"));

        let drained = drain_session_inbox(&events, "term-1", "agent-a");
        let bodies: Vec<&str> = drained.iter().map(|m| m.body.as_str()).collect();
        assert_eq!(
            bodies,
            vec![
                "message 0",
                "message 1",
                "message 2",
                "message 3",
                "message 4"
            ]
        );
        assert!(!has_unread_session_inbox(&events, "term-1"));

        // Second drain returns nothing (exactly-once delivery).
        assert!(drain_session_inbox(&events, "term-1", "agent-b").is_empty());

        let _ = fs::remove_dir_all(&events);
    }

    #[test]
    fn concurrent_appends_lose_zero_messages() {
        let events = Arc::new(temp_events_dir("concurrent"));
        let mut handles = Vec::new();
        for t in 0..4usize {
            let dir = Arc::clone(&events);
            handles.push(thread::spawn(move || {
                for i in 0..10usize {
                    let msg = SessionInboxMessage::new(
                        SessionInboxKind::SessionMessage,
                        format!("t{t}-m{i}"),
                    );
                    append_session_inbox_message(&dir, "term-1", &msg).unwrap();
                }
            }));
        }
        for h in handles {
            h.join().unwrap();
        }

        let drained = drain_session_inbox(&events, "term-1", "reader-1");
        assert_eq!(drained.len(), 40);

        let _ = fs::remove_dir_all(&*events);
    }

    #[test]
    fn enforces_inbox_cap_body_cap_nul_and_hop_limits() {
        let events = temp_events_dir("limits");

        // Body char cap
        let too_long = SessionInboxMessage::new(
            SessionInboxKind::SessionMessage,
            "a".repeat(MAX_SESSION_INBOX_BODY_CHARS + 1),
        );
        assert!(append_session_inbox_message(&events, "term-1", &too_long).is_err());

        // NUL rejection
        let with_nul = SessionInboxMessage::new(SessionInboxKind::SessionMessage, "hi\0there");
        assert!(append_session_inbox_message(&events, "term-1", &with_nul).is_err());

        // Hop cap
        let mut too_many_hops = SessionInboxMessage::new(SessionInboxKind::SessionMessage, "ping");
        too_many_hops.hop = MAX_NO_PROGRESS_HOPS + 1;
        let hop_err = append_session_inbox_message(&events, "term-1", &too_many_hops).unwrap_err();
        assert_eq!(
            hop_err,
            format!(
                "no-progress inter-session hop limit exceeded ({}/{MAX_NO_PROGRESS_HOPS})",
                MAX_NO_PROGRESS_HOPS + 1
            )
        );

        // Inbox cap (64)
        for i in 0..MAX_SESSION_INBOX_MSGS {
            let msg =
                SessionInboxMessage::new(SessionInboxKind::SessionMessage, format!("msg {i}"));
            append_session_inbox_message(&events, "term-1", &msg).unwrap();
        }
        let overflow = SessionInboxMessage::new(SessionInboxKind::SessionMessage, "overflow");
        assert!(append_session_inbox_message(&events, "term-1", &overflow).is_err());

        let _ = fs::remove_dir_all(&events);
    }

    #[cfg(unix)]
    #[test]
    fn rejects_symlink_inbox_dir_and_symlink_entries() {
        use std::os::unix::fs::symlink;

        let events = temp_events_dir("symlink");
        let real_target = temp_events_dir("symlink-target");
        let link_dir = session_inbox_dir(&events, "term-link").unwrap();
        symlink(&real_target, &link_dir).unwrap();

        let msg = SessionInboxMessage::new(SessionInboxKind::SessionMessage, "hello");
        assert!(append_session_inbox_message(&events, "term-link", &msg).is_err());
        assert!(!has_unread_session_inbox(&events, "term-link"));
        assert!(drain_session_inbox(&events, "term-link", "c1").is_empty());

        // Symlinked message file inside a valid inbox dir is skipped.
        append_session_inbox_message(&events, "term-real", &msg).unwrap();
        let inbox_real = session_inbox_dir(&events, "term-real").unwrap();
        let secret = real_target.join("secret.json");
        fs::write(&secret, serde_json::to_vec(&msg).unwrap()).unwrap();
        symlink(
            &secret,
            inbox_real.join("00000000000000000001-1-000001.json"),
        )
        .unwrap();

        let drained = drain_session_inbox(&events, "term-real", "c1");
        assert_eq!(drained.len(), 1);
        assert_eq!(drained[0].id, msg.id);

        let _ = fs::remove_dir_all(&events);
        let _ = fs::remove_dir_all(&real_target);
    }

    #[test]
    fn sweeps_stale_claims_and_temp_files() {
        let events = temp_events_dir("sweep");
        let inbox = session_inbox_dir(&events, "term-1").unwrap();
        fs::create_dir_all(&inbox).unwrap();
        fs::write(inbox.join(".claimed-old-1.json"), b"{}").unwrap();
        fs::write(inbox.join("123.json.456.uuid.tmp"), b"{}").unwrap();
        fs::write(inbox.join("00000000000000000001-1-000000.json"), b"{}").unwrap();

        // Fresh in-flight files must not be deleted by the grace-window sweep.
        assert_eq!(sweep_stale_session_inbox_claims(&events, "term-1"), 0);
        // Once past the grace window, stale claims and temps are swept without touching unread `.json`.
        assert_eq!(
            sweep_stale_session_inbox_claims_older_than(
                &events,
                "term-1",
                std::time::Duration::ZERO
            ),
            2
        );
        assert!(has_unread_session_inbox(&events, "term-1"));

        let _ = fs::remove_dir_all(&events);
    }

    #[test]
    fn formats_notices_and_prompts() {
        let mut handoff =
            SessionInboxMessage::new(SessionInboxKind::HandoffCompleted, "Tests passed.");
        handoff.from_title = Some("Auth refactor".to_string());
        handoff.from_session_id = Some("sess-2".to_string());
        handoff.from_terminal_id = Some("term-2".to_string());
        handoff.outcome = Some("settled".to_string());
        handoff.remaining_siblings = Some(0);
        assert_eq!(
            format_inbox_system_notice(&handoff),
            "← Handoff finished: Auth refactor (settled, all done)"
        );
        let prompt = format_inbox_messages_for_prompt(&[handoff]);
        assert!(prompt.contains("[Handoff completed: \"Auth refactor\" | session=sess-2 | terminal=term-2 | outcome=settled | all siblings done]"));
        assert!(prompt.contains("Tests passed."));
        assert!(prompt.contains("sessions(action=\"read\", session_id=\"sess-2\")"));
        assert!(prompt.contains("sessions(action=\"close\", terminal_id=\"term-2\")"));

        let mut dm = SessionInboxMessage::new(SessionInboxKind::SessionMessage, "line 1\nline 2");
        dm.from_title = Some("Reviewer".to_string());
        dm.from_session_id = Some("sess-3".to_string());
        dm.from_terminal_id = Some("term-3".to_string());
        dm.hop = 2;
        assert_eq!(
            format_inbox_system_notice(&dm),
            "← Message from Reviewer: line 1 line 2"
        );
        let dm_prompt = format_inbox_messages_for_prompt(&[dm]);
        assert!(!dm_prompt.contains("| hop="));
        assert!(dm_prompt.contains(
            "[Message from session \"Reviewer\" | session=sess-3 | terminal=term-3]\nline 1\nline 2"
        ));
        assert!(dm_prompt.contains("Reply with sessions(action=\"send\", session_id=\"sess-3\""));
        assert!(dm_prompt.contains("do NOT send pure acknowledgments or thank-you replies"));

        let mut sub = SessionInboxMessage::new(SessionInboxKind::SubagentCompleted, "Done.");
        sub.from_session_id = Some("bg-1".to_string());
        sub.outcome = Some("settled".to_string());
        assert_eq!(format_inbox_system_notice(&sub), "← Subagent bg-1 settled");
        assert!(
            format_inbox_messages_for_prompt(&[sub])
                .contains("[Subagent result (async): bg-1 | outcome=settled]\nDone.")
        );

        let mut board =
            SessionInboxMessage::new(SessionInboxKind::BoardNote, "API schema\nfrozen at v2.");
        board.topic = Some("api-contract".to_string());
        board.from_title = Some("Backend".to_string());
        board.from_session_id = Some("sess-4".to_string());
        board.from_terminal_id = Some("term-4".to_string());
        board.hop = 3;
        assert_eq!(
            format_inbox_system_notice(&board),
            "← Plan Board [api-contract] from Backend: API schema frozen at v2."
        );
        let board_prompt = format_inbox_messages_for_prompt(&[board]);
        assert!(!board_prompt.contains("| hop="));
        assert!(board_prompt.contains(
            "[Plan Board note: \"api-contract\" | from=\"Backend\" | session=sess-4 | terminal=term-4]\nAPI schema\nfrozen at v2.\nThis is an informational update; do NOT post an acknowledgment back. Use sessions(action=\"board_read\") to view all shared notes/contracts or sessions(action=\"board_post\", ...) only to publish new substantive updates."
        ));

        let mut board_general = SessionInboxMessage::new(SessionInboxKind::BoardNote, "Sync done.");
        board_general.topic = Some("General".to_string());
        board_general.from_title = Some("Lead".to_string());
        assert_eq!(
            format_inbox_system_notice(&board_general),
            "← Plan Board from Lead: Sync done."
        );

        let mut board_blank = SessionInboxMessage::new(SessionInboxKind::BoardNote, "Ready.");
        board_blank.topic = Some("   ".to_string());
        assert_eq!(
            format_inbox_system_notice(&board_blank),
            "← Plan Board from unknown: Ready."
        );
        let board_blank_prompt = format_inbox_messages_for_prompt(&[board_blank]);
        assert!(!board_blank_prompt.contains("| hop="));
        assert!(board_blank_prompt.contains(
            "[Plan Board note: \"general\" | from=\"unknown\" | session=unknown | terminal=unknown]\nReady."
        ));
    }

    #[test]
    fn board_note_serde_round_trip_and_topic_default() {
        let mut with_topic =
            SessionInboxMessage::new(SessionInboxKind::BoardNote, "Contract updated.");
        with_topic.topic = Some("contracts".to_string());
        let json = serde_json::to_string(&with_topic).unwrap();
        let decoded: SessionInboxMessage = serde_json::from_str(&json).unwrap();
        assert_eq!(decoded, with_topic);

        let without_topic = SessionInboxMessage::new(SessionInboxKind::BoardNote, "Heads up.");
        let mut value = serde_json::to_value(&without_topic).unwrap();
        value.as_object_mut().unwrap().remove("topic");
        let decoded_missing: SessionInboxMessage = serde_json::from_value(value).unwrap();
        assert_eq!(decoded_missing.kind, SessionInboxKind::BoardNote);
        assert_eq!(decoded_missing.topic, None);
    }

    #[test]
    fn has_pending_session_inbox_tracks_message_lifecycle() {
        let events = temp_events_dir("pending");
        assert!(!has_pending_session_inbox(&events, "term-1"));

        let inbox = session_inbox_dir(&events, "term-1").unwrap();
        fs::create_dir_all(&inbox).unwrap();
        assert!(!has_pending_session_inbox(&events, "term-1"));

        // Hidden/temp files and subdirectories do not count as pending messages.
        fs::write(inbox.join(".claimed-a-1.json"), b"{}").unwrap();
        fs::write(inbox.join("123.json.tmp"), b"{}").unwrap();
        fs::create_dir(inbox.join("nested.json")).unwrap();
        assert!(!has_pending_session_inbox(&events, "term-1"));

        let msg = SessionInboxMessage::new(SessionInboxKind::SessionMessage, "hello");
        append_session_inbox_message(&events, "term-1", &msg).unwrap();
        assert!(has_pending_session_inbox(&events, "term-1"));

        let drained = drain_session_inbox(&events, "term-1", "agent-a");
        assert_eq!(drained.len(), 1);
        assert!(!has_pending_session_inbox(&events, "term-1"));

        let _ = fs::remove_dir_all(&events);
    }

    #[test]
    fn apply_inbox_batch_hop_handles_all_kinds_and_order() {
        assert_eq!(apply_inbox_batch_hop(2, &[]), 2);

        // Non-loop kinds leave hops unchanged regardless of their hop field.
        let mut handoff = SessionInboxMessage::new(SessionInboxKind::HandoffCompleted, "h");
        handoff.hop = 5;
        let mut sub = SessionInboxMessage::new(SessionInboxKind::SubagentCompleted, "s");
        sub.hop = 6;
        assert_eq!(apply_inbox_batch_hop(2, &[handoff, sub]), 2);

        // Agent BoardNote increments by 1 (not poisoned by msg.hop) and caps at MAX_NO_PROGRESS_HOPS.
        let mut agent_board = SessionInboxMessage::new(SessionInboxKind::BoardNote, "agent note");
        agent_board.from_terminal_id = Some("term-2".to_string());
        agent_board.hop = MAX_NO_PROGRESS_HOPS;
        assert_eq!(
            apply_inbox_batch_hop(0, std::slice::from_ref(&agent_board)),
            1
        );
        assert_eq!(
            apply_inbox_batch_hop(MAX_NO_PROGRESS_HOPS, std::slice::from_ref(&agent_board)),
            MAX_NO_PROGRESS_HOPS
        );

        // Human BoardNote (hop == 0, from_terminal_id == None) resets hops to 0.
        let human_board = SessionInboxMessage::new(SessionInboxKind::BoardNote, "human note");
        assert_eq!(
            apply_inbox_batch_hop(3, std::slice::from_ref(&human_board)),
            0
        );

        // SessionMessage takes max capped at MAX_NO_PROGRESS_HOPS.
        let mut dm_low = SessionInboxMessage::new(SessionInboxKind::SessionMessage, "m-low");
        dm_low.hop = 1;
        let mut dm_high = SessionInboxMessage::new(SessionInboxKind::SessionMessage, "m-high");
        dm_high.hop = MAX_NO_PROGRESS_HOPS + 2;
        assert_eq!(apply_inbox_batch_hop(2, std::slice::from_ref(&dm_low)), 2);
        assert_eq!(apply_inbox_batch_hop(2, &[dm_high]), MAX_NO_PROGRESS_HOPS);

        // Ordering within a batch is preserved.
        assert_eq!(
            apply_inbox_batch_hop(3, &[human_board.clone(), agent_board.clone()]),
            1
        );
        assert_eq!(apply_inbox_batch_hop(3, &[agent_board, human_board]), 0);
        let mut dm_2 = SessionInboxMessage::new(SessionInboxKind::SessionMessage, "m-2");
        dm_2.hop = 2;
        let mut agent_board_2 =
            SessionInboxMessage::new(SessionInboxKind::BoardNote, "agent note 2");
        agent_board_2.from_terminal_id = Some("term-3".to_string());
        assert_eq!(apply_inbox_batch_hop(0, &[dm_2, agent_board_2]), 3);
    }

    #[test]
    fn apply_inbox_batch_hop_coalesces_agent_board_notes_and_resets_on_delegated_edits() {
        let agent_notes: Vec<SessionInboxMessage> = (0..4)
            .map(|i| {
                let mut msg =
                    SessionInboxMessage::new(SessionInboxKind::BoardNote, format!("note {i}"));
                msg.from_terminal_id = Some(format!("term-{}", i + 2));
                msg.hop = 1;
                msg
            })
            .collect();
        assert_eq!(apply_inbox_batch_hop(0, &agent_notes), 1);

        for kind in [
            SessionInboxKind::HandoffCompleted,
            SessionInboxKind::SubagentCompleted,
        ] {
            let mut with_edits = SessionInboxMessage::new(kind.clone(), "done");
            with_edits.touched_paths = vec!["src/lib.rs".to_string()];
            assert_eq!(
                apply_inbox_batch_hop(3, std::slice::from_ref(&with_edits)),
                0
            );
            let without_edits = SessionInboxMessage::new(kind, "done");
            assert_eq!(
                apply_inbox_batch_hop(3, std::slice::from_ref(&without_edits)),
                3
            );
        }

        // A delegated-edit reset re-arms the once-per-batch agent-note increment.
        let mut edited = SessionInboxMessage::new(SessionInboxKind::SubagentCompleted, "done");
        edited.touched_paths = vec!["src/lib.rs".to_string()];
        let mut agent_note = SessionInboxMessage::new(SessionInboxKind::BoardNote, "note");
        agent_note.from_terminal_id = Some("term-2".to_string());
        assert_eq!(
            apply_inbox_batch_hop(3, &[agent_note.clone(), edited, agent_note]),
            1
        );
    }

    #[test]
    fn coalesce_keeps_latest_named_topic_and_dedupes_identical_notes() {
        let mut first = SessionInboxMessage::new(SessionInboxKind::BoardNote, "v1");
        first.topic = Some("api-contract".to_string());
        first.from_terminal_id = Some("term-2".to_string());
        let mut dm = SessionInboxMessage::new(SessionInboxKind::SessionMessage, "dm body");
        dm.from_terminal_id = Some("term-2".to_string());
        let mut latest = SessionInboxMessage::new(SessionInboxKind::BoardNote, "v2");
        latest.topic = Some("API-Contract".to_string());
        latest.from_terminal_id = Some("term-3".to_string());
        let mut dup_no_sid = SessionInboxMessage::new(SessionInboxKind::BoardNote, "same");
        dup_no_sid.topic = Some("general".to_string());
        let mut dup_with_sid = SessionInboxMessage::new(SessionInboxKind::BoardNote, " same ");
        dup_with_sid.topic = Some("General".to_string());
        dup_with_sid.from_session_id = Some("sess-9".to_string());
        let mut roster_a = SessionInboxMessage::new(SessionInboxKind::BoardNote, "roster a");
        roster_a.topic = Some("peer-roster".to_string());
        let mut roster_b = SessionInboxMessage::new(SessionInboxKind::BoardNote, "roster b");
        roster_b.topic = Some("peer-roster".to_string());

        let msgs = [
            first,
            dm.clone(),
            latest.clone(),
            dup_no_sid,
            dup_with_sid.clone(),
            roster_a,
            roster_b,
        ];
        let kept = coalesce_inbox_messages_for_prompt(&msgs);
        let bodies: Vec<&str> = kept.iter().map(|m| m.body.as_str()).collect();
        assert_eq!(
            bodies,
            vec!["dm body", "v2", " same ", "roster a", "roster b"]
        );
        assert!(kept.iter().any(|m| m.id == dm.id));
        assert!(kept.iter().any(|m| m.id == latest.id));
        assert!(kept.iter().any(|m| m.id == dup_with_sid.id));

        let prompt = format_inbox_messages_for_prompt(&msgs);
        assert!(!prompt.contains("\nv1\n"));
        assert!(prompt.contains("v2"));
        assert_eq!(prompt.matches("roster a").count(), 1);
        assert_eq!(prompt.matches("roster b").count(), 1);
        assert!(prompt.contains("dm body"));
    }

    #[test]
    fn coalesce_keeps_latest_body_when_topic_reverts_to_earlier_value() {
        let mut first = SessionInboxMessage::new(SessionInboxKind::BoardNote, "v1");
        first.topic = Some("api".to_string());
        first.from_session_id = Some("s1".to_string());
        let mut middle = SessionInboxMessage::new(SessionInboxKind::BoardNote, "v2");
        middle.topic = Some("api".to_string());
        let mut reverted = SessionInboxMessage::new(SessionInboxKind::BoardNote, "v1");
        reverted.topic = Some("API".to_string());

        let msgs = [first, middle, reverted.clone()];
        let kept = coalesce_inbox_messages_for_prompt(&msgs);
        assert_eq!(kept.len(), 1);
        assert_eq!(kept[0].body, "v1");
        assert_eq!(kept[0].id, reverted.id);
    }

    #[test]
    fn is_session_inbox_prompt_text_matches_all_formatted_kinds() {
        let kinds = [
            SessionInboxKind::HandoffCompleted,
            SessionInboxKind::SessionMessage,
            SessionInboxKind::SubagentCompleted,
            SessionInboxKind::BoardNote,
            SessionInboxKind::TaskUnblocked,
        ];
        for kind in kinds {
            let msg = SessionInboxMessage::new(kind, "payload");
            let formatted = format_inbox_messages_for_prompt(&[msg]);
            assert!(
                is_session_inbox_prompt_text(&formatted),
                "expected match for: {formatted}"
            );
        }
        assert!(!is_session_inbox_prompt_text("Fix the failing test"));
        assert!(!is_session_inbox_prompt_text("[Recovery] Run cargo test."));
    }

    #[test]
    fn card_header_and_parse_inbox_prompt_sections_round_trip_all_kinds() {
        let mut dm =
            SessionInboxMessage::new(SessionInboxKind::SessionMessage, "Line one\nLine two");
        dm.from_title = Some("Backend".to_string());
        dm.from_session_id = Some("sess-be".to_string());
        dm.from_terminal_id = Some("term-2".to_string());

        let mut handoff =
            SessionInboxMessage::new(SessionInboxKind::HandoffCompleted, "All tests green.");
        handoff.from_title = Some("Worker".to_string());
        handoff.from_session_id = Some("sess-w".to_string());
        handoff.from_terminal_id = Some("term-3".to_string());
        handoff.outcome = Some("success".to_string());
        handoff.remaining_siblings = Some(0);

        let mut sub = SessionInboxMessage::new(SessionInboxKind::SubagentCompleted, "Done.");
        sub.from_session_id = Some("bg-1".to_string());
        sub.outcome = Some("settled".to_string());

        let mut board = SessionInboxMessage::new(SessionInboxKind::BoardNote, "Schema v2");
        board.topic = Some("api-contract".to_string());
        board.from_title = Some("Frontend".to_string());
        board.from_session_id = Some("sess-fe".to_string());
        board.from_terminal_id = Some("term-4".to_string());

        let mut unblocked =
            SessionInboxMessage::new(SessionInboxKind::TaskUnblocked, "Task t2 is ready.");
        unblocked.topic = Some("t2".to_string());
        unblocked.from_title = Some("Backend".to_string());
        unblocked.from_session_id = Some("sess-be".to_string());
        unblocked.from_terminal_id = Some("term-2".to_string());

        let msgs = [dm, handoff, sub, board, unblocked];
        let prompt = format_inbox_messages_for_prompt(&msgs);
        let parsed = parse_inbox_prompt_sections(&prompt);
        let expected: Vec<(String, String)> = msgs
            .iter()
            .map(|m| (format_inbox_card_header(m), m.body.clone()))
            .collect();
        assert_eq!(parsed, expected);
    }

    #[test]
    fn task_unblocked_formats_notices_and_exempts_hops() {
        let mut msg = SessionInboxMessage::new(
            SessionInboxKind::TaskUnblocked,
            "Dependency t1 done.\nReady to start.",
        );
        msg.topic = Some("t2".to_string());
        msg.from_title = Some("Core worker".to_string());
        msg.from_session_id = Some("sess-1".to_string());
        msg.from_terminal_id = Some("term-1".to_string());
        msg.hop = MAX_NO_PROGRESS_HOPS;

        assert_eq!(apply_inbox_batch_hop(2, std::slice::from_ref(&msg)), 2);
        assert_eq!(format_inbox_card_header(&msg), "Task unblocked: t2");
        assert_eq!(
            format_inbox_system_notice(&msg),
            "← Task unblocked [t2]: Dependency t1 done. Ready to start."
        );
        let prompt = format_inbox_messages_for_prompt(&[msg]);
        assert!(is_session_inbox_prompt_text(&prompt));
        assert!(prompt.contains(
            "[Task unblocked: \"t2\" | from=\"Core worker\" | session=sess-1 | terminal=term-1]"
        ));
        assert!(prompt.contains("Call sessions(action=\"board_read\") to inspect published contracts and sessions(action=\"plan_claim_next\") to claim the next ready task."));
        assert_eq!(
            parse_inbox_prompt_sections(&prompt),
            vec![(
                "Task unblocked: t2".to_string(),
                "Dependency t1 done.\nReady to start.".to_string()
            )]
        );

        let untitled = SessionInboxMessage::new(SessionInboxKind::TaskUnblocked, "Ready.");
        assert_eq!(
            format_inbox_card_header(&untitled),
            "Plan Board task unblocked"
        );
        assert_eq!(
            format_inbox_system_notice(&untitled),
            "← Task unblocked: Ready."
        );
        let untitled_prompt = format_inbox_messages_for_prompt(&[untitled]);
        assert!(is_session_inbox_prompt_text(&untitled_prompt));
        assert!(untitled_prompt.contains("[Task unblocked: \"plan\" | "));
    }

    #[test]
    fn parse_inbox_prompt_sections_preserves_quotes_quoted_prefixes_and_subagent_body() {
        let mut dm = SessionInboxMessage::new(
            SessionInboxKind::SessionMessage,
            "Check this line:\n[Message from session quoted text without bracket",
        );
        dm.from_title = Some("Fix \"foo\"".to_string());
        dm.from_session_id = Some("sess-q".to_string());
        dm.from_terminal_id = Some("term-2".to_string());

        let mut sub = SessionInboxMessage::new(
            SessionInboxKind::SubagentCompleted,
            "Summary line\nUse sessions(action=\"read\", session_id=\"s1\") to inspect.",
        );
        sub.from_session_id = Some("bg-2".to_string());
        sub.outcome = Some("settled".to_string());

        let prompt = format_inbox_messages_for_prompt(&[dm.clone(), sub.clone()]);
        let parsed = parse_inbox_prompt_sections(&prompt);
        assert_eq!(
            parsed,
            vec![
                (format_inbox_card_header(&dm), dm.body),
                (format_inbox_card_header(&sub), sub.body),
            ]
        );
    }

    #[test]
    fn external_cli_footer_style_omits_native_tool_instructions_and_round_trips() {
        let mut handoff = SessionInboxMessage::new(SessionInboxKind::HandoffCompleted, "Done.");
        handoff.from_title = Some("Worker".into());
        handoff.from_session_id = Some("s-1".into());
        handoff.from_terminal_id = Some("term-2".into());

        let mut dm = SessionInboxMessage::new(SessionInboxKind::SessionMessage, "Ping.");
        dm.from_title = Some("Peer".into());
        dm.from_session_id = Some("s-2".into());
        dm.from_terminal_id = Some("term-3".into());

        let mut note = SessionInboxMessage::new(SessionInboxKind::BoardNote, "Contract v2.");
        note.topic = Some("api".into());
        note.from_title = Some("Lead".into());
        note.from_terminal_id = Some("term-1".into());

        let mut unblocked = SessionInboxMessage::new(SessionInboxKind::TaskUnblocked, "Ready.");
        unblocked.topic = Some("t2".into());

        let msgs = [handoff.clone(), dm.clone(), note.clone(), unblocked.clone()];
        let prompt =
            format_inbox_messages_for_prompt_with_style(&msgs, InboxPromptFooterStyle::ExternalCli);
        assert!(is_session_inbox_prompt_text(&prompt));
        assert!(!prompt.contains("sessions(action="));
        assert!(prompt.contains("selt sessions send --terminal \"term-2\""));
        assert!(prompt.contains("selt sessions send --terminal \"term-3\""));
        assert!(prompt.contains("selt board read"));
        assert!(prompt.contains("selt board post"));

        let parsed = parse_inbox_prompt_sections(&prompt);
        assert_eq!(
            parsed,
            vec![
                (format_inbox_card_header(&handoff), handoff.body),
                (format_inbox_card_header(&dm), dm.body),
                (format_inbox_card_header(&note), note.body),
                (format_inbox_card_header(&unblocked), unblocked.body),
            ]
        );
    }

    #[test]
    fn touched_paths_round_trip_default_empty_and_validate() {
        let mut legacy = serde_json::json!({
            "version": SESSION_INBOX_VERSION,
            "id": "msg-legacy",
            "kind": "handoff_completed",
            "body": "Done.",
            "createdAt": 1
        });
        let decoded_legacy: SessionInboxMessage = serde_json::from_value(legacy.clone()).unwrap();
        assert!(decoded_legacy.touched_paths.is_empty());
        let reencoded = serde_json::to_value(&decoded_legacy).unwrap();
        assert!(reencoded.get("touchedPaths").is_none());

        legacy["touchedPaths"] = serde_json::json!(["src/a.rs", "src/b.rs"]);
        let decoded_with_paths: SessionInboxMessage = serde_json::from_value(legacy).unwrap();
        assert_eq!(
            decoded_with_paths.touched_paths,
            vec!["src/a.rs", "src/b.rs"]
        );
        assert!(validate_inbox_message(&decoded_with_paths).is_ok());

        let mut bad = SessionInboxMessage::new(SessionInboxKind::HandoffCompleted, "Done.");
        bad.touched_paths = vec!["   ".to_string()];
        assert!(validate_inbox_message(&bad).is_err());

        bad.touched_paths = vec!["src/\0bad.rs".to_string()];
        assert!(validate_inbox_message(&bad).is_err());

        bad.touched_paths = vec!["a".repeat(513)];
        assert!(validate_inbox_message(&bad).is_err());

        bad.touched_paths = (0..=MAX_SUBAGENT_TOUCHED)
            .map(|i| format!("src/f{i}.rs"))
            .collect();
        assert!(validate_inbox_message(&bad).is_err());
    }

    #[test]
    fn handoff_completed_all_siblings_done_emits_integration_footer_and_parses_cleanly() {
        let mut last = SessionInboxMessage::new(SessionInboxKind::HandoffCompleted, "All wired.");
        last.from_title = Some("Frontend".into());
        last.from_session_id = Some("s-last".into());
        last.from_terminal_id = Some("term-4".into());
        last.remaining_siblings = Some(0);

        let native = format_inbox_messages_for_prompt_with_style(
            std::slice::from_ref(&last),
            InboxPromptFooterStyle::NativeTool,
        );
        assert!(native.contains("All handed-off siblings have finished."));
        assert!(native.contains("sessions(action=\"read\", session_id=\"s-last\")"));
        assert_eq!(
            parse_inbox_prompt_sections(&native),
            vec![(format_inbox_card_header(&last), last.body.clone())]
        );

        let external = format_inbox_messages_for_prompt_with_style(
            std::slice::from_ref(&last),
            InboxPromptFooterStyle::ExternalCli,
        );
        assert!(external.contains("All handed-off siblings have finished."));
        assert!(external.contains("selt sessions send --terminal \"term-4\""));
        assert!(!external.contains("sessions(action="));
        assert_eq!(
            parse_inbox_prompt_sections(&external),
            vec![(format_inbox_card_header(&last), last.body.clone())]
        );

        let mut mid = last.clone();
        mid.remaining_siblings = Some(1);
        let mid_prompt =
            format_inbox_messages_for_prompt_with_style(&[mid], InboxPromptFooterStyle::NativeTool);
        assert!(!mid_prompt.contains("All handed-off siblings have finished."));
        assert!(mid_prompt.contains("Use sessions(action=\"read\", session_id=\"s-last\")"));

        let mut standalone = last;
        standalone.remaining_siblings = None;
        let standalone_prompt = format_inbox_messages_for_prompt_with_style(
            &[standalone],
            InboxPromptFooterStyle::NativeTool,
        );
        assert!(!standalone_prompt.contains("All handed-off siblings have finished."));
    }

    #[test]
    fn host_verified_review_session_message_resets_hops_and_is_exempt() {
        // Plain SessionMessage without touched_paths never resets hops or bypasses caps.
        let mut plain = SessionInboxMessage::new(SessionInboxKind::SessionMessage, "ping");
        plain.from_terminal_id = Some("term-2".into());
        plain.hop = 0;
        assert!(!is_hop_reset_inbox_message(&plain));
        assert!(!is_exempt_inbox_message(&plain));
        assert_eq!(apply_inbox_batch_hop(3, std::slice::from_ref(&plain)), 3);

        // Host-verified review submission (hop == 0 + non-empty touched_paths) resets hops and is exempt.
        let mut review =
            SessionInboxMessage::new(SessionInboxKind::SessionMessage, "Ready for review");
        review.from_terminal_id = Some("term-2".into());
        review.hop = 0;
        review.touched_paths = vec!["src/api.rs".into()];
        assert!(is_hop_reset_inbox_message(&review));
        assert!(is_exempt_inbox_message(&review));
        assert_eq!(apply_inbox_batch_hop(4, std::slice::from_ref(&review)), 0);

        // Non-zero hop SessionMessage does not reset even if touched_paths is populated.
        review.hop = 1;
        assert!(!is_hop_reset_inbox_message(&review));
        assert!(!is_exempt_inbox_message(&review));
        assert_eq!(apply_inbox_batch_hop(3, &[review]), 3);

        // Plain TaskUnblocked does not reset hops, while consolidated batch TaskUnblocked
        // carrying host-verified touched_paths does.
        let mut unblocked = SessionInboxMessage::new(SessionInboxKind::TaskUnblocked, "Ready");
        unblocked.hop = 0;
        assert!(!is_hop_reset_inbox_message(&unblocked));
        assert_eq!(
            apply_inbox_batch_hop(3, std::slice::from_ref(&unblocked)),
            3
        );
        unblocked.touched_paths = vec!["src/engine.rs".into()];
        assert!(is_hop_reset_inbox_message(&unblocked));
        assert_eq!(apply_inbox_batch_hop(4, &[unblocked]), 0);
    }

    #[test]
    fn peer_hop_tracker_scopes_pairs_and_resets_bilaterally_on_disk_edit() {
        let mut tracker = PeerHopTracker::default();
        assert_eq!(
            canonical_peer_pair("term-2", "term-1"),
            ("term-1".to_string(), "term-2".to_string())
        );
        assert_eq!(
            extract_peer_terminal_from_target_key("send:term-2"),
            Some("term-2")
        );
        assert_eq!(
            extract_peer_terminal_from_target_key("review:term-2"),
            Some("term-2")
        );
        assert_eq!(
            extract_peer_terminal_from_target_key("reopen:term-2"),
            Some("term-2")
        );
        assert_eq!(extract_peer_terminal_from_target_key("board:api"), None);

        // Orchestrator (`term-lead`) hits cap with `term-w1` across send/review/reopen,
        // while fresh workers `term-w2` and `term-w3` remain completely unaffected.
        tracker.record_target_hop("term-lead", "send:term-w1", 2);
        assert_eq!(
            tracker.effective_hop_for_target("term-w1", "review:term-lead"),
            2
        );
        tracker.record_target_hop("term-w1", "review:term-lead", 3);
        tracker.record_target_hop("term-lead", "reopen:term-w1", MAX_NO_PROGRESS_HOPS);
        assert_eq!(
            tracker.effective_hop_for_peer("term-lead", "term-w1"),
            MAX_NO_PROGRESS_HOPS
        );
        assert_eq!(tracker.effective_hop_for_peer("term-lead", "term-w2"), 0);

        // Also put `(term-lead, term-w3)` at cap so we verify bilateral reset is scoped.
        tracker.record_peer_hop("term-lead", "term-w3", MAX_NO_PROGRESS_HOPS);

        let mut from_w1 = SessionInboxMessage::new(SessionInboxKind::SessionMessage, "loop");
        from_w1.from_terminal_id = Some("term-w1".into());
        from_w1.hop = MAX_NO_PROGRESS_HOPS;
        let mut from_w2 = SessionInboxMessage::new(SessionInboxKind::SessionMessage, "fresh");
        from_w2.from_terminal_id = Some("term-w2".into());
        from_w2.hop = 1;
        assert!(tracker.is_message_blocked_for_terminal("term-lead", &from_w1, false));
        assert!(!tracker.is_message_blocked_for_terminal("term-lead", &from_w2, false));
        assert!(tracker.is_message_blocked_for_terminal("term-lead", &from_w2, true));

        // Bilateral edit reset: `term-w1` edits disk -> clears `(term-lead, term-w1)` on BOTH sides,
        // while keeping `(term-lead, term-w3)` strictly capped!
        let affected = tracker.reset_all_for_terminal("term-w1");
        assert_eq!(affected, vec!["term-lead".to_string()]);
        assert_eq!(tracker.effective_hop_for_peer("term-lead", "term-w1"), 0);
        assert_eq!(tracker.effective_hop_for_peer("term-w1", "term-lead"), 0);
        assert!(!tracker.is_message_blocked_for_terminal("term-lead", &from_w1, false));
        assert_eq!(
            tracker.effective_hop_for_peer("term-lead", "term-w3"),
            MAX_NO_PROGRESS_HOPS
        );

        // Peer-attributed edit reset in inbox clears only that peer's pair, not others.
        tracker.record_peer_hop("term-lead", "term-w2", MAX_NO_PROGRESS_HOPS);
        let mut w2_edit_msg =
            SessionInboxMessage::new(SessionInboxKind::SessionMessage, "Edited disk");
        w2_edit_msg.from_terminal_id = Some("term-w2".into());
        w2_edit_msg.hop = 0;
        w2_edit_msg.touched_paths = vec!["src/lib.rs".into()];
        tracker.apply_inbox_batch("term-lead", &[w2_edit_msg]);
        assert_eq!(tracker.effective_hop_for_peer("term-lead", "term-w2"), 0);
        assert_eq!(
            tracker.effective_hop_for_peer("term-lead", "term-w3"),
            MAX_NO_PROGRESS_HOPS
        );

        // Human BoardNote clears every pair for `term-lead`.
        let human = SessionInboxMessage::new(SessionInboxKind::BoardNote, "Keep going");
        assert_eq!(tracker.apply_inbox_batch("term-lead", &[human]), 0);
        assert!(!tracker.has_any_entry_for_terminal("term-lead"));

        // Monotonic recording never downgrades a capped pair back to 1.
        tracker.record_peer_hop("term-lead", "term-w1", MAX_NO_PROGRESS_HOPS);
        tracker.record_peer_hop("term-lead", "term-w1", 1);
        assert_eq!(
            tracker.effective_hop_for_peer("term-lead", "term-w1"),
            MAX_NO_PROGRESS_HOPS
        );

        // Collaboration pause blocks agent SessionMessages even when they carry
        // `touched_paths` or `peer_made_progress`, while allowing hop-cap bypass when unpaused.
        let mut progress_dm =
            SessionInboxMessage::new(SessionInboxKind::SessionMessage, "Patched disk");
        progress_dm.from_terminal_id = Some("term-w1".into());
        progress_dm.hop = 0;
        progress_dm.peer_made_progress = true;
        assert!(tracker.is_message_blocked_for_terminal("term-lead", &progress_dm, true));
        assert!(!tracker.is_message_blocked_for_terminal("term-lead", &progress_dm, false));

        // Consolidated batch TaskUnblocked carrying `progress_terminal_ids` resets ONLY listed peers.
        tracker.record_peer_hop("term-lead", "term-w2", MAX_NO_PROGRESS_HOPS);
        let mut batch_wake =
            SessionInboxMessage::new(SessionInboxKind::TaskUnblocked, "Batch ready");
        batch_wake.hop = 0;
        batch_wake.from_terminal_id = Some("term-w2".into());
        batch_wake.touched_paths = vec!["src/a.rs".into()];
        batch_wake.progress_terminal_ids = vec!["term-w1".into()];
        tracker.apply_inbox_batch("term-lead", &[batch_wake]);
        assert_eq!(tracker.effective_hop_for_peer("term-lead", "term-w1"), 0);
        assert_eq!(
            tracker.effective_hop_for_peer("term-lead", "term-w2"),
            MAX_NO_PROGRESS_HOPS
        );

        // Sending final allowed hop (4) from `term-w4` -> `term-ext` must NOT black-hole
        // hop 4 before `term-ext` receives it; once delivered via `apply_inbox_batch`,
        // further non-exempt messages from `term-w4` are blocked and outbound cap is enforced.
        tracker.record_peer_hop("term-w4", "term-ext", MAX_NO_PROGRESS_HOPS);
        let mut hop4_to_ext =
            SessionInboxMessage::new(SessionInboxKind::SessionMessage, "Final hop 4");
        hop4_to_ext.from_terminal_id = Some("term-w4".into());
        hop4_to_ext.hop = MAX_NO_PROGRESS_HOPS;
        assert!(
            !tracker.is_message_blocked_for_terminal("term-ext", &hop4_to_ext, false),
            "recipient must still receive the in-flight hop-4 message before blocking"
        );
        assert_eq!(
            tracker.effective_hop_for_peer("term-w4", "term-ext"),
            MAX_NO_PROGRESS_HOPS
        );
        tracker.apply_inbox_batch("term-ext", &[hop4_to_ext.clone()]);
        assert!(
            tracker.is_message_blocked_for_terminal("term-ext", &hop4_to_ext, false),
            "recipient must block further zero-edit messages from term-w4 after receiving hop 4"
        );

        // Validation rejects invalid or oversized `progress_terminal_ids`.
        let mut bad_tid = SessionInboxMessage::new(SessionInboxKind::TaskUnblocked, "Bad id");
        bad_tid.progress_terminal_ids = vec!["../escape".into()];
        assert!(validate_inbox_message(&bad_tid).is_err());

        let mut too_many = SessionInboxMessage::new(SessionInboxKind::TaskUnblocked, "Too many");
        too_many.progress_terminal_ids = (0..33).map(|i| format!("term-{i}")).collect();
        assert!(validate_inbox_message(&too_many).is_err());
    }
}
