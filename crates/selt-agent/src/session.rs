//! Append-only session bundles (`current/session.jsonl` + `part-NNNNNN.jsonl`),
//! revision replay, and unanswered trailing `tool_use` recovery.

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File, OpenOptions};
use std::io::Write as _;
use std::path::PathBuf;

use selt_shared::fsync::sync_parent_dir;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::hash::{sha256_hex, stable_json};

pub const MAX_SESSION_SEGMENT_BYTES: u64 = 8 * 1024 * 1024;
pub const MAX_SESSION_RECORD_BYTES: usize = 1024 * 1024;
pub const MAX_SESSION_BUNDLE_BYTES: u64 = 64 * 1024 * 1024;
pub const ACTIVE_NAME: &str = "session.jsonl";
pub const CURRENT_DIR: &str = "current";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum MessageRole {
    User,
    Assistant,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum ReplayContent {
    Text(String),
    Blocks(Vec<Value>),
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ReplayMessage {
    pub role: MessageRole,
    pub content: ReplayContent,
    #[serde(default)]
    pub sseq: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tokens: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PruneAction {
    Stub,
    Drop,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReclaimOriginal {
    pub bytes: usize,
    pub chars: usize,
    pub sha256: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReclaimRecovery {
    pub tool: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repro: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReclaimTarget {
    pub sseq: u64,
    pub block_index: usize,
    pub action: PruneAction,
    pub original: ReclaimOriginal,
    pub recovery: ReclaimRecovery,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionReclaimReceipt {
    pub revision_id: String,
    pub targets: Vec<ReclaimTarget>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type")]
pub enum StoredSessionRecord {
    #[serde(rename = "checkpoint")]
    Checkpoint {
        #[serde(rename = "storageSeq")]
        storage_seq: u64,
    },
    #[serde(rename = "settings")]
    Settings {
        #[serde(rename = "storageSeq")]
        storage_seq: u64,
        effort: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        model: Option<String>,
    },
    #[serde(rename = "message")]
    Message {
        #[serde(rename = "storageSeq")]
        storage_seq: u64,
        message: ReplayMessage,
    },
    #[serde(rename = "revision")]
    Revision {
        #[serde(rename = "storageSeq")]
        storage_seq: u64,
        #[serde(flatten)]
        revision: SessionRevisionKind,
    },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind")]
pub enum SessionRevisionKind {
    #[serde(rename = "prune")]
    Prune {
        #[serde(rename = "revisionId")]
        revision_id: String,
        targets: Vec<ReclaimTarget>,
    },
    #[serde(rename = "truncate")]
    Truncate {
        dropped: usize,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        message: Option<ReplayMessage>,
    },
    #[serde(rename = "summarize")]
    Summarize {
        evicted: usize,
        message: ReplayMessage,
    },
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct ReplayedSession {
    pub messages: Vec<ReplayMessage>,
    pub effort: Option<String>,
    pub model: Option<String>,
    pub last_seq: u64,
    pub recovered_orphan_tool_calls: Vec<String>,
}

/// Format an executable stub string carrying recovery metadata.
pub fn format_stub(chars: usize, tool: &str, sseq: u64, repro: Option<&str>) -> String {
    match repro.map(str::trim).filter(|s| !s.is_empty()) {
        Some(cmd) => {
            format!("[cleared: {chars} chars of {tool} — storageSeq {sseq} — reproduce: {cmd}]")
        }
        None => format!("[cleared: {chars} chars of {tool} — storageSeq {sseq}]"),
    }
}

/// Measure deterministic UTF-8 JSON bytes and SHA-256 hash of one stored block.
pub fn session_block_metrics(block: &Value) -> Option<(usize, usize, String)> {
    let ty = block.get("type").and_then(Value::as_str)?;
    if ty.is_empty() {
        return None;
    }
    let canonical = stable_json(block);
    let chars = block
        .get("content")
        .or_else(|| block.get("text"))
        .or_else(|| block.get("thinking"))
        .and_then(Value::as_str)
        .map(|s| s.chars().count())
        .unwrap_or_else(|| canonical.chars().count());
    Some((canonical.len(), chars, sha256_hex(canonical.as_bytes())))
}

/// Format `part-000001.jsonl` name for rotated segments.
pub fn part_file_name(n: u32) -> String {
    format!("part-{n:06}.jsonl")
}

/// Parse `part-NNNNNN.jsonl` filename into its 1-based segment number.
pub fn parse_part_number(name: &str) -> Option<u32> {
    let rest = name.strip_prefix("part-")?.strip_suffix(".jsonl")?;
    if rest.len() != 6 || !rest.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let num: u32 = rest.parse().ok()?;
    (num >= 1).then_some(num)
}

/// Format compact UTC stamp for `archive-<stamp>` / `bad-<stamp>` directories.
pub fn session_rotate_stamp(timestamp_ms: u64) -> String {
    format!("{timestamp_ms}")
}

/// Append-only session bundle manager rooted at `<bundle_dir>`.
#[derive(Debug, Clone)]
pub struct SessionBundle {
    bundle_dir: PathBuf,
    max_segment_bytes: u64,
    max_bundle_bytes: u64,
}

impl SessionBundle {
    pub fn new(bundle_dir: impl Into<PathBuf>) -> Self {
        Self {
            bundle_dir: bundle_dir.into(),
            max_segment_bytes: MAX_SESSION_SEGMENT_BYTES,
            max_bundle_bytes: MAX_SESSION_BUNDLE_BYTES,
        }
    }

    pub fn with_limits(mut self, max_segment_bytes: u64, max_bundle_bytes: u64) -> Self {
        self.max_segment_bytes = max_segment_bytes.max(128);
        self.max_bundle_bytes = max_bundle_bytes.max(self.max_segment_bytes);
        self
    }

    pub fn bundle_dir(&self) -> &std::path::Path {
        &self.bundle_dir
    }

    pub fn current_dir(&self) -> PathBuf {
        self.bundle_dir.join(CURRENT_DIR)
    }

    pub fn active_file(&self) -> PathBuf {
        self.current_dir().join(ACTIVE_NAME)
    }

    /// List existing `part-*.jsonl` segments sorted numerically, followed by `session.jsonl` if present.
    pub fn list_segments(&self) -> Result<Vec<PathBuf>, String> {
        let cur = self.current_dir();
        if !cur.exists() {
            return Ok(Vec::new());
        }
        let entries = fs::read_dir(&cur).map_err(|e| format!("failed to list session dir: {e}"))?;
        let mut parts: Vec<(u32, PathBuf)> = Vec::new();
        let mut active: Option<PathBuf> = None;
        for entry in entries.filter_map(Result::ok) {
            let name = entry.file_name().to_string_lossy().to_string();
            if name == ACTIVE_NAME {
                active = Some(entry.path());
            } else if let Some(n) = parse_part_number(&name) {
                parts.push((n, entry.path()));
            }
        }
        parts.sort_by_key(|(n, _)| *n);
        let mut out: Vec<PathBuf> = parts.into_iter().map(|(_, p)| p).collect();
        if let Some(act) = active {
            out.push(act);
        }
        Ok(out)
    }

    fn total_bundle_bytes(&self) -> Result<u64, String> {
        let mut total = 0u64;
        for seg in self.list_segments()? {
            if let Ok(meta) = fs::metadata(&seg) {
                total = total.saturating_add(meta.len());
            }
        }
        Ok(total)
    }

    /// Append one JSONL record to `current/session.jsonl`, rotating to `part-NNNNNN.jsonl` when needed.
    pub fn append_record(&self, record: &StoredSessionRecord) -> Result<(), String> {
        let mut line = serde_json::to_string(record)
            .map_err(|e| format!("failed to encode session record: {e}"))?;
        line.push('\n');
        if line.len() > MAX_SESSION_RECORD_BYTES {
            return Err("session record exceeds MAX_SESSION_RECORD_BYTES".to_string());
        }

        let cur = self.current_dir();
        fs::create_dir_all(&cur).map_err(|e| format!("failed to create session dir: {e}"))?;

        let total = self.total_bundle_bytes()?;
        if total.saturating_add(line.len() as u64) > self.max_bundle_bytes {
            return Err("session bundle byte budget exceeded".to_string());
        }

        let active = self.active_file();
        if let Ok(meta) = fs::metadata(&active)
            && meta.len() > 0
            && meta.len().saturating_add(line.len() as u64) > self.max_segment_bytes
        {
            let next_part = self.next_part_number()?;
            let part_path = cur.join(part_file_name(next_part));
            fs::rename(&active, &part_path)
                .map_err(|e| format!("failed to rotate session segment: {e}"))?;
            sync_parent_dir(&part_path)
                .map_err(|e| format!("failed to sync rotated segment: {e}"))?;
        }

        let mut file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&active)
            .map_err(|e| format!("failed to open active session segment: {e}"))?;
        file.write_all(line.as_bytes())
            .and_then(|_| file.sync_data())
            .map_err(|e| format!("failed to write session record: {e}"))?;
        sync_parent_dir(&active).map_err(|e| format!("failed to sync session dir: {e}"))?;
        Ok(())
    }

    fn next_part_number(&self) -> Result<u32, String> {
        let cur = self.current_dir();
        let mut max_n = 0u32;
        for entry in fs::read_dir(&cur)
            .map_err(|e| format!("failed to read session dir: {e}"))?
            .filter_map(Result::ok)
        {
            if let Some(n) = parse_part_number(&entry.file_name().to_string_lossy()) {
                max_n = max_n.max(n);
            }
        }
        Ok(max_n + 1)
    }

    /// Replay ordered segments (up to `through_seq` if provided) and synthesize error results
    /// for any trailing unanswered assistant `tool_use` blocks without replaying them.
    /// Fast read of the highest `storageSeq` persisted on disk (0 if no segments exist).
    pub fn last_storage_seq(&self) -> Result<u64, String> {
        let segments = self.list_segments()?;
        let Some(last_seg) = segments.last() else {
            return Ok(0);
        };
        let text = fs::read_to_string(last_seg)
            .map_err(|e| format!("failed to read segment {}: {e}", last_seg.display()))?;
        for line in text.lines().rev() {
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            if let Ok(val) = serde_json::from_str::<Value>(trimmed)
                && let Some(seq) = val.get("storageSeq").and_then(Value::as_u64)
            {
                return Ok(seq);
            }
        }
        Ok(0)
    }

    pub fn replay(&self, through_seq: Option<u64>) -> Result<ReplayedSession, String> {
        let mut messages: Vec<ReplayMessage> = Vec::new();
        let mut seen_revisions: BTreeSet<String> = BTreeSet::new();
        let mut effort: Option<String> = None;
        let mut model: Option<String> = None;
        let mut last_seq = 0u64;

        'segments: for seg_path in self.list_segments()? {
            let text = fs::read_to_string(&seg_path)
                .map_err(|e| format!("failed to read segment {}: {e}", seg_path.display()))?;
            for raw_line in text.lines() {
                let trimmed = raw_line.trim();
                if trimmed.is_empty() {
                    continue;
                }
                let record: StoredSessionRecord = serde_json::from_str(trimmed)
                    .map_err(|e| format!("corrupt session record: {e}"))?;
                let seq = record_seq(&record);
                if seq < 1 || seq <= last_seq {
                    return Err(format!("non-monotonic storageSeq {seq} (last {last_seq})"));
                }
                if let Some(limit) = through_seq
                    && seq > limit
                {
                    break 'segments;
                }
                last_seq = seq;
                match record {
                    StoredSessionRecord::Checkpoint { .. } => {}
                    StoredSessionRecord::Settings {
                        effort: e,
                        model: m,
                        ..
                    } => {
                        effort = Some(e);
                        if m.is_some() {
                            model = m;
                        }
                    }
                    StoredSessionRecord::Message { mut message, .. } => {
                        message.sseq = seq;
                        messages.push(message);
                    }
                    StoredSessionRecord::Revision { revision, .. } => match revision {
                        SessionRevisionKind::Prune {
                            revision_id,
                            targets,
                        } => {
                            if !seen_revisions.insert(revision_id) {
                                return Err("duplicate recovery revision".to_string());
                            }
                            apply_prune_targets(&mut messages, &targets)?;
                        }
                        SessionRevisionKind::Truncate {
                            dropped, message, ..
                        } => {
                            if dropped > messages.len() {
                                return Err(
                                    "truncate revision exceeds visible messages".to_string()
                                );
                            }
                            messages.drain(..dropped);
                            if let Some(mut handoff) = message {
                                handoff.sseq = seq;
                                messages.insert(0, handoff);
                            }
                        }
                        SessionRevisionKind::Summarize {
                            evicted,
                            mut message,
                        } => {
                            if evicted == 0 || evicted > messages.len() {
                                return Err("invalid summarize revision count".to_string());
                            }
                            messages.drain(..evicted);
                            message.sseq = seq;
                            messages.insert(0, message);
                        }
                    },
                }
            }
        }

        let mut recovered = Vec::new();
        if let Some(last) = messages.last()
            && last.role == MessageRole::Assistant
            && let ReplayContent::Blocks(blocks) = &last.content
        {
            let mut synthetic_results = Vec::new();
            for block in blocks {
                if block.get("type").and_then(Value::as_str) == Some("tool_use")
                    && let Some(id) = block.get("id").and_then(Value::as_str)
                {
                    recovered.push(id.to_string());
                    synthetic_results.push(json!({
                        "type": "tool_result",
                        "tool_use_id": id,
                        "is_error": true,
                        "content": "error: interrupted before tool execution completed; outcome unknown (not replayed on resume)"
                    }));
                }
            }
            if !synthetic_results.is_empty() {
                last_seq = last_seq.saturating_add(1);
                messages.push(ReplayMessage {
                    role: MessageRole::User,
                    content: ReplayContent::Blocks(synthetic_results),
                    sseq: last_seq,
                    tokens: None,
                });
            }
        }

        Ok(ReplayedSession {
            messages,
            effort,
            model,
            last_seq,
            recovered_orphan_tool_calls: recovered,
        })
    }

    /// Rehydrate an original durable block by `(storageSeq, block_index)` from append-only segments.
    pub fn recover_session_block(&self, sseq: u64, block_index: usize) -> Result<Value, String> {
        for seg_path in self.list_segments()? {
            let text = fs::read_to_string(&seg_path)
                .map_err(|e| format!("failed to read segment {}: {e}", seg_path.display()))?;
            for raw_line in text.lines() {
                let trimmed = raw_line.trim();
                if trimmed.is_empty() {
                    continue;
                }
                let record: StoredSessionRecord = serde_json::from_str(trimmed)
                    .map_err(|e| format!("corrupt session record: {e}"))?;
                if let StoredSessionRecord::Message {
                    storage_seq,
                    message,
                } = record
                    && storage_seq == sseq
                {
                    return match message.content {
                        ReplayContent::Blocks(mut blocks) if block_index < blocks.len() => {
                            Ok(blocks.swap_remove(block_index))
                        }
                        _ => Err(format!(
                            "block {block_index} not found at storageSeq {sseq}"
                        )),
                    };
                }
            }
        }
        Err(format!("storageSeq {sseq} not found in session bundle"))
    }

    pub fn archive_current(&self, timestamp_ms: u64) -> Result<Option<PathBuf>, String> {
        self.rotate_current("archive-", timestamp_ms)
    }

    pub fn quarantine_bad(&self, timestamp_ms: u64) -> Result<Option<PathBuf>, String> {
        self.rotate_current("bad-", timestamp_ms)
    }

    fn rotate_current(&self, prefix: &str, timestamp_ms: u64) -> Result<Option<PathBuf>, String> {
        let cur = self.current_dir();
        if !cur.exists() {
            return Ok(None);
        }
        let stamp = session_rotate_stamp(timestamp_ms);
        let mut dest = self.bundle_dir.join(format!("{prefix}{stamp}"));
        let mut suffix = 1u32;
        while dest.exists() {
            dest = self.bundle_dir.join(format!("{prefix}{stamp}-{suffix}"));
            suffix += 1;
        }
        fs::rename(&cur, &dest).map_err(|e| format!("failed to rotate session dir: {e}"))?;
        sync_parent_dir(&dest)
            .map_err(|e| format!("failed to sync rotated session parent: {e}"))?;
        Ok(Some(dest))
    }
}

/// Optional helper when initializing an empty active session segment cleanly.
pub fn touch_active_segment(bundle: &SessionBundle) -> Result<(), String> {
    let cur = bundle.current_dir();
    fs::create_dir_all(&cur).map_err(|e| format!("failed to create session dir: {e}"))?;
    let active = bundle.active_file();
    if !active.exists() {
        File::create(&active).map_err(|e| format!("failed to create session.jsonl: {e}"))?;
        sync_parent_dir(&active).map_err(|e| format!("failed to sync session dir: {e}"))?;
    }
    Ok(())
}

fn record_seq(record: &StoredSessionRecord) -> u64 {
    match record {
        StoredSessionRecord::Checkpoint { storage_seq }
        | StoredSessionRecord::Settings { storage_seq, .. }
        | StoredSessionRecord::Message { storage_seq, .. }
        | StoredSessionRecord::Revision { storage_seq, .. } => *storage_seq,
    }
}

fn apply_prune_targets(
    messages: &mut [ReplayMessage],
    targets: &[ReclaimTarget],
) -> Result<(), String> {
    let by_seq: BTreeMap<u64, usize> = messages
        .iter()
        .enumerate()
        .map(|(i, m)| (m.sseq, i))
        .collect();
    let mut staged: BTreeMap<usize, Vec<Value>> = BTreeMap::new();
    let mut drop_indices: BTreeMap<usize, Vec<usize>> = BTreeMap::new();

    for target in targets {
        let Some(&msg_idx) = by_seq.get(&target.sseq) else {
            return Err("missing recovery source".to_string());
        };
        let blocks = match staged.get(&msg_idx) {
            Some(existing) => existing.clone(),
            None => match &messages[msg_idx].content {
                ReplayContent::Blocks(b) => b.clone(),
                ReplayContent::Text(_) => return Err("missing block array source".to_string()),
            },
        };
        let Some(block) = blocks.get(target.block_index) else {
            return Err("stale recovery target".to_string());
        };
        let Some((bytes, chars, hash)) = session_block_metrics(block) else {
            return Err("unmeasurable target block".to_string());
        };
        if bytes != target.original.bytes
            || chars != target.original.chars
            || hash != target.original.sha256
        {
            return Err("recovery hash mismatch".to_string());
        }
        let block_type = block
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let existing_obj = block.as_object().cloned().unwrap_or_default();
        let mut updated = blocks;
        match target.action {
            PruneAction::Stub => {
                if block_type != "tool_result" {
                    return Err("stub target must be tool_result".to_string());
                }
                let stub_text = format_stub(
                    target.original.chars,
                    &target.recovery.tool,
                    target.sseq,
                    target.recovery.repro.as_deref(),
                );
                let mut obj = existing_obj;
                obj.insert("content".to_string(), Value::String(stub_text.clone()));
                obj.insert("chars".to_string(), Value::from(stub_text.chars().count()));
                obj.insert("stubbed".to_string(), Value::Bool(true));
                updated[target.block_index] = Value::Object(obj);
            }
            PruneAction::Drop => {
                if block_type != "thinking" && block_type != "redacted_thinking" {
                    return Err("drop target must be thinking block".to_string());
                }
                drop_indices
                    .entry(msg_idx)
                    .or_default()
                    .push(target.block_index);
            }
        }
        staged.insert(msg_idx, updated);
    }

    for (msg_idx, mut blocks) in staged {
        if let Some(mut drops) = drop_indices.remove(&msg_idx) {
            drops.sort_unstable();
            drops.dedup();
            for idx in drops.into_iter().rev() {
                blocks.remove(idx);
            }
            let visible_count = blocks
                .iter()
                .filter(|b| {
                    !matches!(
                        b.get("type").and_then(Value::as_str),
                        Some("thinking" | "redacted_thinking")
                    )
                })
                .count();
            if visible_count == 0 {
                return Err("cannot drop the only visible block".to_string());
            }
        }
        messages[msg_idx].content = ReplayContent::Blocks(blocks);
    }
    Ok(())
}
