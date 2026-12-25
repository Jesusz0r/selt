//! Append-only session bundles (`current/session.jsonl` + `part-NNNNNN.jsonl`),
//! revision replay, and unanswered trailing `tool_use` recovery.

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File, OpenOptions};
use std::io::{Read as _, Seek as _, SeekFrom, Write as _};
use std::path::{Path, PathBuf};

use base64::Engine as _;
use selt_shared::durable_write::durable_atomic_write;
use selt_shared::fsync::sync_parent_dir;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::hash::{sha256_hex, stable_json};

pub const MAX_SESSION_SEGMENT_BYTES: u64 = 8 * 1024 * 1024;
pub const MAX_SESSION_RECORD_BYTES: usize = 1024 * 1024;
pub const MAX_SESSION_BUNDLE_BYTES: u64 = 64 * 1024 * 1024;
pub const MAX_SESSION_IMAGE_BYTES: usize = 16 * 1024 * 1024;
pub const IMAGE_BLOB_SPILL_BYTES: usize = 128 * 1024;
const MAX_SESSION_BLOB_ENCODED_BYTES: usize = (MAX_SESSION_IMAGE_BYTES * 4) / 3 + 16;
pub const ACTIVE_NAME: &str = "session.jsonl";
pub const CURRENT_DIR: &str = "current";
pub const IMAGES_DIR: &str = "images";
pub const BLOBS_DIR: &str = "blobs";
pub const ORPHAN_TOOL_RESULT_ERROR: &str =
    "error: interrupted before tool execution completed; outcome unknown (not replayed on resume)";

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
#[serde(rename_all = "snake_case")]
pub enum PruneAction {
    Stub,
    Drop,
    DropImages,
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
    #[serde(rename = "usage")]
    Usage {
        #[serde(rename = "storageSeq")]
        storage_seq: u64,
        scope: String,
        key: String,
        totals: selt_shared::usage::UsageTotals,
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
    pub own_usage: selt_shared::usage::UsageTotals,
    pub subagent_usage: BTreeMap<String, selt_shared::usage::UsageTotals>,
    pub handoff_usage: BTreeMap<String, selt_shared::usage::UsageTotals>,
}

impl ReplayedSession {
    pub fn combined_usage_totals(&self) -> selt_shared::usage::UsageTotals {
        let mut total = self.own_usage;
        for u in self.subagent_usage.values() {
            total.merge_from(u);
        }
        for u in self.handoff_usage.values() {
            total.merge_from(u);
        }
        total
    }

    pub fn delegated_worker_count(&self) -> usize {
        self.subagent_usage.len() + self.handoff_usage.len()
    }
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

    pub fn images_dir(&self) -> PathBuf {
        self.bundle_dir.join(IMAGES_DIR)
    }

    pub fn blobs_dir(&self) -> PathBuf {
        self.bundle_dir.join(BLOBS_DIR)
    }

    pub fn active_file(&self) -> PathBuf {
        self.current_dir().join(ACTIVE_NAME)
    }

    fn spill_large_base64_images_in_record(
        &self,
        record: &StoredSessionRecord,
    ) -> Result<Option<StoredSessionRecord>, String> {
        let mut cloned = match record {
            StoredSessionRecord::Message { message, .. }
                if message_has_large_base64_image(message) =>
            {
                record.clone()
            }
            StoredSessionRecord::Revision {
                revision:
                    SessionRevisionKind::Truncate {
                        message: Some(message),
                        ..
                    },
                ..
            }
            | StoredSessionRecord::Revision {
                revision: SessionRevisionKind::Summarize { message, .. },
                ..
            } if message_has_large_base64_image(message) => record.clone(),
            _ => return Ok(None),
        };
        match &mut cloned {
            StoredSessionRecord::Message { message, .. }
            | StoredSessionRecord::Revision {
                revision:
                    SessionRevisionKind::Truncate {
                        message: Some(message),
                        ..
                    },
                ..
            }
            | StoredSessionRecord::Revision {
                revision: SessionRevisionKind::Summarize { message, .. },
                ..
            } => {
                self.spill_message_image_blobs(message)?;
            }
            _ => {}
        }
        Ok(Some(cloned))
    }

    fn spill_message_image_blobs(&self, msg: &mut ReplayMessage) -> Result<(), String> {
        let ReplayContent::Blocks(blocks) = &mut msg.content else {
            return Ok(());
        };
        for block in blocks.iter_mut() {
            let ty = block
                .get("type")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            if ty == "image" {
                self.spill_single_image_blob(block)?;
            } else if ty == "tool_result"
                && let Some(items) = block.get_mut("content").and_then(Value::as_array_mut)
            {
                for item in items.iter_mut() {
                    if item.get("type").and_then(Value::as_str) == Some("image") {
                        self.spill_single_image_blob(item)?;
                    }
                }
            }
        }
        Ok(())
    }

    fn spill_single_image_blob(&self, block: &mut Value) -> Result<(), String> {
        let Some(source) = block.get("source").and_then(Value::as_object) else {
            return Ok(());
        };
        if source.get("type").and_then(Value::as_str) != Some("base64") {
            return Ok(());
        }
        let Some(data) = source.get("data").and_then(Value::as_str) else {
            return Ok(());
        };
        if data.len() <= IMAGE_BLOB_SPILL_BYTES {
            return Ok(());
        }
        if data.len() > MAX_SESSION_BLOB_ENCODED_BYTES {
            return Err(format!(
                "image base64 payload size {} bytes exceeds session blob limit ({MAX_SESSION_BLOB_ENCODED_BYTES} bytes)",
                data.len()
            ));
        }
        let media_type = source
            .get("media_type")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .unwrap_or("application/octet-stream")
            .to_string();
        let raw_bytes = data.as_bytes();
        let raw_len = raw_bytes.len();
        let hash = sha256_hex(raw_bytes);
        let file_name = format!("{hash}.bin");
        let rel_path = format!("{BLOBS_DIR}/{file_name}");
        let dir = self.blobs_dir();
        fs::create_dir_all(&dir).map_err(|e| format!("failed to create session blobs dir: {e}"))?;
        let abs_path = dir.join(&file_name);
        if !abs_path.exists() {
            durable_atomic_write(&abs_path, raw_bytes)
                .map_err(|e| format!("failed to write session blob {}: {e}", abs_path.display()))?;
        }
        if let Some(obj) = block.as_object_mut() {
            obj.insert(
                "source".to_string(),
                json!({
                    "type": "blob_ref",
                    "media_type": media_type,
                    "blob": rel_path,
                    "bytes": raw_len,
                }),
            );
        }
        Ok(())
    }

    fn rehydrate_message_blobs(&self, msg: &mut ReplayMessage) {
        let ReplayContent::Blocks(blocks) = &mut msg.content else {
            return;
        };
        for block in blocks.iter_mut() {
            self.rehydrate_block_blobs(block);
        }
    }

    fn rehydrate_block_blobs(&self, block: &mut Value) {
        let ty = block
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        if ty == "image" {
            rehydrate_single_image_blob(block, &self.bundle_dir);
        } else if ty == "tool_result"
            && let Some(items) = block.get_mut("content").and_then(Value::as_array_mut)
        {
            for item in items.iter_mut() {
                if item.get("type").and_then(Value::as_str) == Some("image") {
                    rehydrate_single_image_blob(item, &self.bundle_dir);
                }
            }
        }
    }

    /// Persist inline base64 image blocks (top-level or nested inside `tool_result.content`)
    /// into `<bundle_dir>/images/<sha256>.<ext>` and rewrite them as compact file refs so
    /// session JSONL records stay well under `MAX_SESSION_RECORD_BYTES`.
    pub fn externalize_message_images(&self, msg: &mut ReplayMessage) -> Result<(), String> {
        let ReplayContent::Blocks(blocks) = &mut msg.content else {
            return Ok(());
        };
        for block in blocks.iter_mut() {
            let ty = block
                .get("type")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            if ty == "image" {
                self.externalize_image_block(block)?;
            } else if ty == "tool_result"
                && let Some(items) = block.get_mut("content").and_then(Value::as_array_mut)
            {
                for item in items.iter_mut() {
                    if item.get("type").and_then(Value::as_str) == Some("image") {
                        self.externalize_image_block(item)?;
                    }
                }
            }
        }
        Ok(())
    }

    fn externalize_image_block(&self, block: &mut Value) -> Result<(), String> {
        let Some(source) = block.get("source").and_then(Value::as_object) else {
            return Ok(());
        };
        if source.get("type").and_then(Value::as_str) != Some("base64") {
            return Ok(());
        }
        let Some(media_type) = source
            .get("media_type")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(ToString::to_string)
        else {
            return Ok(());
        };
        let Some(data) = source
            .get("data")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        else {
            return Ok(());
        };
        let raw = base64::engine::general_purpose::STANDARD
            .decode(data)
            .map_err(|e| format!("failed to decode inline image base64: {e}"))?;
        if raw.is_empty() || raw.len() > MAX_SESSION_IMAGE_BYTES {
            return Err(format!(
                "image payload size {} bytes exceeds session image limit",
                raw.len()
            ));
        }
        let hash = sha256_hex(&raw);
        let ext = image_extension_for_mime(&media_type);
        let file_name = format!("{hash}.{ext}");
        let rel_path = format!("{IMAGES_DIR}/{file_name}");
        let dir = self.images_dir();
        fs::create_dir_all(&dir)
            .map_err(|e| format!("failed to create session images dir: {e}"))?;
        let abs_path = dir.join(&file_name);
        if !abs_path.exists() {
            durable_atomic_write(&abs_path, &raw).map_err(|e| {
                format!("failed to write session image {}: {e}", abs_path.display())
            })?;
        }
        if let Some(obj) = block.as_object_mut() {
            obj.insert(
                "source".to_string(),
                json!({
                    "type": "file",
                    "media_type": media_type,
                    "path": rel_path,
                    "bytes": raw.len(),
                }),
            );
        }
        Ok(())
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
        let spilled = self.spill_large_base64_images_in_record(record)?;
        let effective = spilled.as_ref().unwrap_or(record);
        let mut line = serde_json::to_string(effective)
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
        let mut created_or_rotated = false;
        match fs::metadata(&active) {
            Ok(meta) => {
                if meta.len() > 0
                    && meta.len().saturating_add(line.len() as u64) > self.max_segment_bytes
                {
                    let next_part = self.next_part_number()?;
                    let part_path = cur.join(part_file_name(next_part));
                    fs::rename(&active, &part_path)
                        .map_err(|e| format!("failed to rotate session segment: {e}"))?;
                    sync_parent_dir(&part_path)
                        .map_err(|e| format!("failed to sync rotated segment: {e}"))?;
                    created_or_rotated = true;
                }
            }
            Err(_) => {
                created_or_rotated = true;
            }
        }

        let mut file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&active)
            .map_err(|e| format!("failed to open active session segment: {e}"))?;
        file.write_all(line.as_bytes())
            .and_then(|_| file.sync_data())
            .map_err(|e| format!("failed to write session record: {e}"))?;
        if created_or_rotated {
            sync_parent_dir(&active).map_err(|e| format!("failed to sync session dir: {e}"))?;
        }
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

    /// Fast read of the highest `storageSeq` persisted on disk (0 if no segments exist).
    /// Seeks to the trailing 64 KiB of the newest segment before falling back to a full scan.
    pub fn last_storage_seq(&self) -> Result<u64, String> {
        const TAIL_WINDOW_BYTES: u64 = 65_536;
        let segments = self.list_segments()?;
        for seg in segments.iter().rev() {
            let mut file = File::open(seg)
                .map_err(|e| format!("failed to open segment {}: {e}", seg.display()))?;
            let file_len = file
                .metadata()
                .map_err(|e| format!("failed to stat segment {}: {e}", seg.display()))?
                .len();
            if file_len == 0 {
                continue;
            }
            let tail_start = file_len.saturating_sub(TAIL_WINDOW_BYTES);
            file.seek(SeekFrom::Start(tail_start))
                .map_err(|e| format!("failed to seek segment {}: {e}", seg.display()))?;
            let mut buf = Vec::with_capacity((file_len - tail_start) as usize);
            file.read_to_end(&mut buf)
                .map_err(|e| format!("failed to read segment {}: {e}", seg.display()))?;
            let slice = if tail_start > 0 {
                match buf.iter().position(|&b| b == b'\n') {
                    Some(pos) => &buf[pos + 1..],
                    None => &[],
                }
            } else {
                &buf[..]
            };
            if let Some(seq) = scan_last_storage_seq(slice) {
                return Ok(seq);
            }
            if tail_start > 0 {
                file.seek(SeekFrom::Start(0))
                    .map_err(|e| format!("failed to rewind segment {}: {e}", seg.display()))?;
                let mut full = Vec::with_capacity(file_len as usize);
                file.read_to_end(&mut full)
                    .map_err(|e| format!("failed to read segment {}: {e}", seg.display()))?;
                if let Some(seq) = scan_last_storage_seq(&full) {
                    return Ok(seq);
                }
            }
        }
        Ok(0)
    }

    /// Fast read of the latest `(last_storage_seq, model, effort)` persisted on disk
    /// without replaying every message record into memory.
    ///
    /// Matches `SessionBundle::replay` semantics:
    /// - `last_seq` is the highest `storageSeq` across valid records.
    /// - `effort` comes from the newest `Settings` record.
    /// - `model` comes from the newest `Settings` record where `model` is `Some(...)`.
    pub fn last_route_settings(&self) -> Result<(u64, Option<String>, Option<String>), String> {
        const TAIL_WINDOW_BYTES: u64 = 65_536;
        let mut last_seq = 0u64;
        let mut model: Option<String> = None;
        let mut effort: Option<String> = None;
        let segments = self.list_segments()?;

        let scan_bytes = |bytes: &[u8],
                          last_seq: &mut u64,
                          model: &mut Option<String>,
                          effort: &mut Option<String>| {
            let text = String::from_utf8_lossy(bytes);
            for line in text.lines().rev() {
                let trimmed = line.trim();
                if trimmed.is_empty() {
                    continue;
                }
                let Ok(val) = serde_json::from_str::<Value>(trimmed) else {
                    continue;
                };
                if *last_seq == 0
                    && let Some(seq) = val.get("storageSeq").and_then(Value::as_u64)
                {
                    *last_seq = seq;
                }
                if val.get("type").and_then(Value::as_str) != Some("settings") {
                    continue;
                }
                if effort.is_none() {
                    *effort = val.get("effort").and_then(Value::as_str).map(String::from);
                }
                if model.is_none() {
                    *model = val.get("model").and_then(Value::as_str).map(String::from);
                }
                if *last_seq > 0 && effort.is_some() && model.is_some() {
                    break;
                }
            }
        };

        for seg in segments.iter().rev() {
            let mut file = File::open(seg)
                .map_err(|e| format!("failed to open segment {}: {e}", seg.display()))?;
            let file_len = file
                .metadata()
                .map_err(|e| format!("failed to stat segment {}: {e}", seg.display()))?
                .len();
            if file_len == 0 {
                continue;
            }
            let tail_start = file_len.saturating_sub(TAIL_WINDOW_BYTES);
            file.seek(SeekFrom::Start(tail_start))
                .map_err(|e| format!("failed to seek segment {}: {e}", seg.display()))?;
            let mut buf = Vec::with_capacity((file_len - tail_start) as usize);
            file.read_to_end(&mut buf)
                .map_err(|e| format!("failed to read segment {}: {e}", seg.display()))?;
            let slice = if tail_start > 0 {
                match buf.iter().position(|&b| b == b'\n') {
                    Some(pos) => &buf[pos + 1..],
                    None => &[],
                }
            } else {
                &buf[..]
            };
            scan_bytes(slice, &mut last_seq, &mut model, &mut effort);
            if last_seq > 0 && effort.is_some() && model.is_some() {
                return Ok((last_seq, model, effort));
            }
            if tail_start > 0 {
                file.seek(SeekFrom::Start(0))
                    .map_err(|e| format!("failed to rewind segment {}: {e}", seg.display()))?;
                let mut full = Vec::with_capacity(file_len as usize);
                file.read_to_end(&mut full)
                    .map_err(|e| format!("failed to read segment {}: {e}", seg.display()))?;
                // Scan only the prefix before `tail_start` plus the dropped partial line
                // already covered? Re-scanning full is safe because `effort`/`model`/`last_seq`
                // are only set when still unset (`None`/`0`).
                scan_bytes(&full, &mut last_seq, &mut model, &mut effort);
                if last_seq > 0 && effort.is_some() && model.is_some() {
                    return Ok((last_seq, model, effort));
                }
            }
        }
        Ok((last_seq, model, effort))
    }

    pub fn replay(&self, through_seq: Option<u64>) -> Result<ReplayedSession, String> {
        self.replay_impl(through_seq, true)
    }

    /// Replay a session bundle without reading externalized base64 image blobs off disk
    /// (used by text-only transcript readers like `sessions(action="read")`).
    pub(crate) fn replay_without_blobs(
        &self,
        through_seq: Option<u64>,
    ) -> Result<ReplayedSession, String> {
        self.replay_impl(through_seq, false)
    }

    fn replay_impl(
        &self,
        through_seq: Option<u64>,
        rehydrate_blobs: bool,
    ) -> Result<ReplayedSession, String> {
        let mut messages: Vec<ReplayMessage> = Vec::new();
        let mut seen_revisions: BTreeSet<String> = BTreeSet::new();
        let mut effort: Option<String> = None;
        let mut model: Option<String> = None;
        let mut own_usage = selt_shared::usage::UsageTotals::default();
        let mut subagent_usage: BTreeMap<String, selt_shared::usage::UsageTotals> = BTreeMap::new();
        let mut handoff_usage: BTreeMap<String, selt_shared::usage::UsageTotals> = BTreeMap::new();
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
                        if rehydrate_blobs {
                            self.rehydrate_message_blobs(&mut message);
                        }
                        messages.push(message);
                    }
                    StoredSessionRecord::Revision { mut revision, .. } => {
                        if let SessionRevisionKind::Prune {
                            ref revision_id,
                            ref targets,
                        } = revision
                        {
                            if !seen_revisions.insert(revision_id.clone()) {
                                return Err("duplicate recovery revision".to_string());
                            }
                            // When skipping full blob rehydration, selectively rehydrate only
                            // blocks targeted by a `Prune` revision so `session_block_metrics`
                            // verifies the exact original `(bytes, chars, sha256)` hash.
                            if !rehydrate_blobs {
                                for target in targets {
                                    if let Some(msg) =
                                        messages.iter_mut().find(|m| m.sseq == target.sseq)
                                        && let ReplayContent::Blocks(blocks) = &mut msg.content
                                        && let Some(block) = blocks.get_mut(target.block_index)
                                    {
                                        self.rehydrate_block_blobs(block);
                                    }
                                }
                            }
                        }
                        if rehydrate_blobs {
                            match &mut revision {
                                SessionRevisionKind::Truncate {
                                    message: Some(m), ..
                                }
                                | SessionRevisionKind::Summarize { message: m, .. } => {
                                    self.rehydrate_message_blobs(m);
                                }
                                _ => {}
                            }
                        }
                        apply_revision_in_memory(&mut messages, seq, &revision)?;
                    }
                    StoredSessionRecord::Usage {
                        scope, key, totals, ..
                    } => match scope.as_str() {
                        "own" => own_usage = totals,
                        "subagent" => {
                            subagent_usage.insert(key, totals);
                        }
                        "handoff" => {
                            handoff_usage.insert(key, totals);
                        }
                        _ => {}
                    },
                }
            }
        }

        let mut recovered = Vec::new();
        if let Some(last) = messages.last() {
            let ids = trailing_tool_use_ids(last);
            if !ids.is_empty() {
                let synthetic_results: Vec<Value> = ids
                    .iter()
                    .map(|id| synthetic_orphan_tool_result(id))
                    .collect();
                recovered.extend(ids);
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
            own_usage,
            subagent_usage,
            handoff_usage,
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
                            let mut blk = blocks.swap_remove(block_index);
                            self.rehydrate_block_blobs(&mut blk);
                            Ok(blk)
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

/// Extract all `tool_use` call IDs from an assistant message, in declaration order.
pub fn trailing_tool_use_ids(msg: &ReplayMessage) -> Vec<String> {
    if msg.role != MessageRole::Assistant {
        return Vec::new();
    }
    let ReplayContent::Blocks(blocks) = &msg.content else {
        return Vec::new();
    };
    blocks
        .iter()
        .filter_map(|block| {
            if block.get("type").and_then(Value::as_str) == Some("tool_use") {
                block
                    .get("id")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .map(ToString::to_string)
            } else {
                None
            }
        })
        .collect()
}

/// Build the canonical synthetic error `tool_result` block for an unanswered `tool_use` ID.
pub fn synthetic_orphan_tool_result(id: &str) -> Value {
    json!({
        "type": "tool_result",
        "tool_use_id": id,
        "is_error": true,
        "content": ORPHAN_TOOL_RESULT_ERROR,
    })
}

fn image_extension_for_mime(media_type: &str) -> &'static str {
    match media_type.trim().to_ascii_lowercase().as_str() {
        "image/png" => "png",
        "image/jpeg" | "image/jpg" => "jpg",
        "image/gif" => "gif",
        "image/webp" => "webp",
        _ => "bin",
    }
}

/// Safely read a bundle-local image referenced by `images/<name>` (rejecting traversal and symlinks).
pub fn read_bundle_image_bytes(bundle_dir: &Path, rel_path: &str) -> Option<Vec<u8>> {
    let prefix = format!("{IMAGES_DIR}/");
    let name = rel_path.strip_prefix(&prefix)?;
    if name.is_empty()
        || name == "."
        || name == ".."
        || name.contains('/')
        || name.contains('\\')
        || name.contains('\0')
    {
        return None;
    }
    let abs_path = bundle_dir.join(IMAGES_DIR).join(name);
    let lmeta = fs::symlink_metadata(&abs_path).ok()?;
    if lmeta.file_type().is_symlink() || !lmeta.is_file() {
        return None;
    }
    if lmeta.len() == 0 || lmeta.len() as usize > MAX_SESSION_IMAGE_BYTES {
        return None;
    }
    let file = File::open(&abs_path).ok()?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt as _;
        let fmeta = file.metadata().ok()?;
        if fmeta.dev() != lmeta.dev() || fmeta.ino() != lmeta.ino() {
            return None;
        }
    }
    let mut buf = Vec::with_capacity(lmeta.len() as usize);
    file.take((MAX_SESSION_IMAGE_BYTES + 1) as u64)
        .read_to_end(&mut buf)
        .ok()?;
    if buf.is_empty() || buf.len() > MAX_SESSION_IMAGE_BYTES {
        return None;
    }
    Some(buf)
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

fn scan_last_storage_seq(bytes: &[u8]) -> Option<u64> {
    let text = String::from_utf8_lossy(bytes);
    for line in text.lines().rev() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if let Ok(val) = serde_json::from_str::<Value>(trimmed)
            && let Some(seq) = val.get("storageSeq").and_then(Value::as_u64)
        {
            return Some(seq);
        }
    }
    None
}

fn block_has_large_base64_image(block: &Value) -> bool {
    let ty = block.get("type").and_then(Value::as_str).unwrap_or("");
    if ty == "image" {
        return block
            .get("source")
            .and_then(Value::as_object)
            .is_some_and(|src| {
                src.get("type").and_then(Value::as_str) == Some("base64")
                    && src
                        .get("data")
                        .and_then(Value::as_str)
                        .is_some_and(|d| d.len() > IMAGE_BLOB_SPILL_BYTES)
            });
    }
    if ty == "tool_result"
        && let Some(items) = block.get("content").and_then(Value::as_array)
    {
        return items.iter().any(block_has_large_base64_image);
    }
    false
}

fn message_has_large_base64_image(msg: &ReplayMessage) -> bool {
    let ReplayContent::Blocks(blocks) = &msg.content else {
        return false;
    };
    blocks.iter().any(block_has_large_base64_image)
}

fn read_bundle_blob_bytes(bundle_dir: &Path, rel_path: &str) -> Option<Vec<u8>> {
    let prefix = format!("{BLOBS_DIR}/");
    let name = rel_path.strip_prefix(&prefix)?;
    if name.is_empty()
        || name == "."
        || name == ".."
        || name.contains('/')
        || name.contains('\\')
        || name.contains('\0')
    {
        return None;
    }
    let abs_path = bundle_dir.join(BLOBS_DIR).join(name);
    let lmeta = fs::symlink_metadata(&abs_path).ok()?;
    if lmeta.file_type().is_symlink() || !lmeta.is_file() {
        return None;
    }
    let max_encoded_bytes = MAX_SESSION_BLOB_ENCODED_BYTES;
    if lmeta.len() == 0 || lmeta.len() as usize > max_encoded_bytes {
        return None;
    }
    let file = File::open(&abs_path).ok()?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt as _;
        let fmeta = file.metadata().ok()?;
        if fmeta.dev() != lmeta.dev() || fmeta.ino() != lmeta.ino() {
            return None;
        }
    }
    let mut buf = Vec::with_capacity(lmeta.len() as usize);
    file.take((max_encoded_bytes + 1) as u64)
        .read_to_end(&mut buf)
        .ok()?;
    if buf.is_empty() || buf.len() > max_encoded_bytes {
        return None;
    }
    Some(buf)
}

fn rehydrate_single_image_blob(block: &mut Value, bundle_dir: &Path) {
    let Some(source) = block.get("source").and_then(Value::as_object) else {
        return;
    };
    if source.get("type").and_then(Value::as_str) != Some("blob_ref") {
        return;
    }
    let media_type = source
        .get("media_type")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or("image/png")
        .to_string();
    let rel_path = source
        .get("blob")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    if let Some(raw) = read_bundle_blob_bytes(bundle_dir, &rel_path)
        && let Ok(data) = String::from_utf8(raw)
        && let Some(obj) = block.as_object_mut()
    {
        obj.insert(
            "source".to_string(),
            json!({
                "type": "base64",
                "media_type": media_type,
                "data": data,
            }),
        );
    } else {
        *block = json!({
            "type": "text",
            "text": format!("[image unavailable: {rel_path}]"),
        });
    }
}

/// Apply one persisted compaction revision (`Prune`, `Truncate`, `Summarize`) directly to
/// in-memory replay history without re-reading the entire bundle from disk.
pub fn apply_revision_in_memory(
    messages: &mut Vec<ReplayMessage>,
    storage_seq: u64,
    revision: &SessionRevisionKind,
) -> Result<(), String> {
    match revision {
        SessionRevisionKind::Prune { targets, .. } => {
            apply_prune_targets(messages, targets)?;
        }
        SessionRevisionKind::Truncate { dropped, message } => {
            if *dropped > messages.len() {
                return Err("truncate revision exceeds visible messages".to_string());
            }
            messages.drain(..*dropped);
            if let Some(mut handoff) = message.clone() {
                handoff.sseq = storage_seq;
                messages.insert(0, handoff);
            }
        }
        SessionRevisionKind::Summarize { evicted, message } => {
            if *evicted == 0 || *evicted > messages.len() {
                return Err("invalid summarize revision count".to_string());
            }
            messages.drain(..*evicted);
            let mut handoff = message.clone();
            handoff.sseq = storage_seq;
            messages.insert(0, handoff);
        }
    }
    Ok(())
}

fn record_seq(record: &StoredSessionRecord) -> u64 {
    match record {
        StoredSessionRecord::Checkpoint { storage_seq }
        | StoredSessionRecord::Settings { storage_seq, .. }
        | StoredSessionRecord::Message { storage_seq, .. }
        | StoredSessionRecord::Revision { storage_seq, .. }
        | StoredSessionRecord::Usage { storage_seq, .. } => *storage_seq,
    }
}

fn image_block_byte_len(item: &Value) -> usize {
    if let Some(bytes) = item
        .get("source")
        .and_then(|s| s.get("bytes"))
        .and_then(Value::as_u64)
    {
        return bytes as usize;
    }
    if let Some(data) = item
        .get("source")
        .and_then(|s| s.get("data"))
        .and_then(Value::as_str)
    {
        return (data.len() * 3) / 4;
    }
    0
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
            PruneAction::DropImages => {
                if block_type == "image" {
                    let media_type = existing_obj
                        .get("source")
                        .and_then(|s| s.get("media_type"))
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                        .unwrap_or("image/png")
                        .to_string();
                    let img_bytes = image_block_byte_len(&Value::Object(existing_obj));
                    updated[target.block_index] = json!({
                        "type": "text",
                        "text": format!(
                            "[image pruned ({media_type}, {img_bytes} B) — storageSeq {}]",
                            target.sseq
                        ),
                    });
                } else {
                    if block_type != "tool_result" {
                        return Err(
                            "drop_images target must be tool_result or image block".to_string()
                        );
                    }
                    let mut obj = existing_obj;
                    let Some(items) = obj.get_mut("content").and_then(Value::as_array_mut) else {
                        return Err("drop_images target must have content array".to_string());
                    };
                    for item in items.iter_mut() {
                        if item.get("type").and_then(Value::as_str) == Some("image") {
                            let media_type = item
                                .get("source")
                                .and_then(|s| s.get("media_type"))
                                .and_then(Value::as_str)
                                .filter(|s| !s.is_empty())
                                .unwrap_or("image/png")
                                .to_string();
                            let img_bytes = image_block_byte_len(item);
                            *item = json!({
                                "type": "text",
                                "text": format!(
                                    "[screenshot pruned ({media_type}, {img_bytes} B) — storageSeq {}]",
                                    target.sseq
                                ),
                            });
                        }
                    }
                    // Deliberately do NOT set `stubbed: true` so the remaining text stays intact
                    // and remains eligible for a future `PruneAction::Stub` if context pressure grows.
                    updated[target.block_index] = Value::Object(obj);
                }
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
        messages[msg_idx].tokens = None;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn large_base64_image_spills_to_blob_and_rehydrates_on_replay_and_fast_tail_seq_works() {
        let dir = std::env::temp_dir().join(format!(
            "selt-session-blob-test-{}",
            uuid::Uuid::new_v4().simple()
        ));
        let bundle = SessionBundle::new(&dir);

        // Over 1 MiB inline base64 payload would previously fail MAX_SESSION_RECORD_BYTES!
        let big_b64 = "A".repeat(1_200_000);
        bundle
            .append_record(&StoredSessionRecord::Message {
                storage_seq: 1,
                message: ReplayMessage {
                    role: MessageRole::User,
                    content: ReplayContent::Blocks(vec![json!({
                        "type": "image",
                        "source": {
                            "type": "base64",
                            "media_type": "image/png",
                            "data": big_b64,
                        }
                    })]),
                    sseq: 1,
                    tokens: None,
                },
            })
            .expect("large base64 image must spill to blobs/<sha256>.bin instead of failing");

        // Verify blob exists on disk and session.jsonl stayed tiny.
        let blob_entries: Vec<_> = fs::read_dir(bundle.blobs_dir())
            .unwrap()
            .filter_map(Result::ok)
            .collect();
        assert_eq!(blob_entries.len(), 1);
        assert!(fs::metadata(bundle.active_file()).unwrap().len() < 2_048);

        // Replay transparently rehydrates the full base64 payload.
        let replayed = bundle.replay(None).unwrap();
        assert_eq!(replayed.messages.len(), 1);
        let ReplayContent::Blocks(ref blocks) = replayed.messages[0].content else {
            panic!("expected blocks");
        };
        assert_eq!(blocks[0]["source"]["type"], "base64");
        assert_eq!(blocks[0]["source"]["data"].as_str().unwrap(), big_b64);

        // Append > 80 KiB of normal records so last_storage_seq exercises the 64 KiB tail seek.
        for seq in 2..=60u64 {
            bundle
                .append_record(&StoredSessionRecord::Message {
                    storage_seq: seq,
                    message: ReplayMessage {
                        role: MessageRole::User,
                        content: ReplayContent::Text("Z".repeat(2_000)),
                        sseq: seq,
                        tokens: None,
                    },
                })
                .unwrap();
        }
        assert!(fs::metadata(bundle.active_file()).unwrap().len() > 65_536);
        assert_eq!(bundle.last_storage_seq().unwrap(), 60);

        // Also test a single > 80 KiB trailing record (exercises full-segment fallback).
        bundle
            .append_record(&StoredSessionRecord::Message {
                storage_seq: 61,
                message: ReplayMessage {
                    role: MessageRole::User,
                    content: ReplayContent::Text("Y".repeat(90_000)),
                    sseq: 61,
                    tokens: None,
                },
            })
            .unwrap();
        assert_eq!(bundle.last_storage_seq().unwrap(), 61);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn missing_and_corrupt_spilled_blobs_degrade_to_text_and_oversized_spill_is_rejected() {
        let dir = std::env::temp_dir().join(format!(
            "selt-session-blob-missing-{}",
            uuid::Uuid::new_v4().simple()
        ));
        let bundle = SessionBundle::new(&dir);

        let b64_one = "A".repeat(IMAGE_BLOB_SPILL_BYTES + 128);
        let b64_two = "B".repeat(IMAGE_BLOB_SPILL_BYTES + 128);
        let hash_one = sha256_hex(b64_one.as_bytes());
        let hash_two = sha256_hex(b64_two.as_bytes());

        bundle
            .append_record(&StoredSessionRecord::Message {
                storage_seq: 1,
                message: ReplayMessage {
                    role: MessageRole::User,
                    content: ReplayContent::Blocks(vec![
                        json!({
                            "type": "image",
                            "source": {
                                "type": "base64",
                                "media_type": "image/png",
                                "data": b64_one,
                            }
                        }),
                        json!({
                            "type": "tool_result",
                            "tool_use_id": "call_img",
                            "content": [{
                                "type": "image",
                                "source": {
                                    "type": "base64",
                                    "media_type": "image/jpeg",
                                    "data": b64_two,
                                }
                            }]
                        }),
                    ]),
                    sseq: 1,
                    tokens: None,
                },
            })
            .unwrap();

        // Remove first blob (missing) and corrupt second blob with invalid UTF-8.
        fs::remove_file(bundle.blobs_dir().join(format!("{hash_one}.bin"))).unwrap();
        fs::write(
            bundle.blobs_dir().join(format!("{hash_two}.bin")),
            [0xffu8, 0xfe, 0xfd],
        )
        .unwrap();

        let replayed = bundle.replay(None).unwrap();
        let ReplayContent::Blocks(ref blocks) = replayed.messages[0].content else {
            panic!("expected blocks");
        };
        assert_eq!(blocks[0]["type"], "text");
        assert_eq!(
            blocks[0]["text"],
            format!("[image unavailable: blobs/{hash_one}.bin]")
        );
        assert!(blocks[0].get("source").is_none());

        let nested = &blocks[1]["content"][0];
        assert_eq!(nested["type"], "text");
        assert_eq!(
            nested["text"],
            format!("[image unavailable: blobs/{hash_two}.bin]")
        );
        assert!(nested.get("source").is_none());

        // Oversized base64 payload exceeding read-back limit must be rejected at spill time.
        let oversized = "C".repeat(MAX_SESSION_BLOB_ENCODED_BYTES + 1);
        let err = bundle
            .append_record(&StoredSessionRecord::Message {
                storage_seq: 2,
                message: ReplayMessage {
                    role: MessageRole::User,
                    content: ReplayContent::Blocks(vec![json!({
                        "type": "image",
                        "source": {
                            "type": "base64",
                            "media_type": "image/png",
                            "data": oversized,
                        }
                    })]),
                    sseq: 2,
                    tokens: None,
                },
            })
            .expect_err("oversized base64 blob must be rejected");
        assert!(err.contains("exceeds session blob limit"), "{err}");

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn last_route_settings_reads_latest_settings_and_tail_seq() {
        let dir = std::env::temp_dir().join(format!(
            "selt-session-route-settings-{}-{}",
            std::process::id(),
            selt_shared::now_ms()
        ));
        let bundle = SessionBundle::new(&dir);
        assert_eq!(bundle.last_route_settings().unwrap(), (0, None, None));

        bundle
            .append_record(&StoredSessionRecord::Settings {
                storage_seq: 1,
                effort: "medium".to_string(),
                model: Some("anthropic/claude-sonnet-4".to_string()),
            })
            .unwrap();
        bundle
            .append_record(&StoredSessionRecord::Message {
                storage_seq: 2,
                message: ReplayMessage {
                    role: MessageRole::User,
                    content: ReplayContent::Text("hello".to_string()),
                    sseq: 2,
                    tokens: Some(2),
                },
            })
            .unwrap();
        assert_eq!(
            bundle.last_route_settings().unwrap(),
            (
                2,
                Some("anthropic/claude-sonnet-4".to_string()),
                Some("medium".to_string())
            )
        );

        // Later Settings with `model: None` must preserve the earlier model and update effort,
        // matching `SessionBundle::replay` 1:1.
        bundle
            .append_record(&StoredSessionRecord::Settings {
                storage_seq: 3,
                effort: "high".to_string(),
                model: None,
            })
            .unwrap();
        let replayed = bundle.replay(None).unwrap();
        assert_eq!(
            bundle.last_route_settings().unwrap(),
            (replayed.last_seq, replayed.model, replayed.effort)
        );
        assert_eq!(
            bundle.last_route_settings().unwrap(),
            (
                3,
                Some("anthropic/claude-sonnet-4".to_string()),
                Some("high".to_string())
            )
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn replay_restores_own_subagent_and_handoff_usage_idempotently() {
        let dir = std::env::temp_dir().join(format!(
            "selt-replay-usage-rollup-{}-{}",
            std::process::id(),
            selt_shared::now_ms()
        ));
        let _ = fs::remove_dir_all(&dir);
        let bundle = SessionBundle::new(dir.clone());

        let mut own1 = selt_shared::usage::UsageTotals::default();
        own1.record_turn(1_000, 0, 0, 100, Some(0.01));
        let mut own2 = own1;
        own2.record_turn(500, 200, 0, 50, Some(0.005));

        let mut sub = selt_shared::usage::UsageTotals::default();
        sub.record_turn(2_000, 0, 0, 200, Some(0.02));

        let mut handoff = selt_shared::usage::UsageTotals::default();
        handoff.record_turn(3_000, 0, 0, 300, Some(0.03));

        for (seq, scope, key, totals) in [
            (1, "own", "self", own1),
            (2, "subagent", "bg-1", sub),
            (3, "subagent", "bg-1", sub),
            (4, "handoff", "sess-h1", handoff),
            (5, "handoff", "sess-h1", handoff),
            (6, "own", "self", own2),
        ] {
            bundle
                .append_record(&StoredSessionRecord::Usage {
                    storage_seq: seq,
                    scope: scope.to_string(),
                    key: key.to_string(),
                    totals,
                })
                .unwrap();
        }

        let replayed = bundle.replay(None).unwrap();
        assert_eq!(replayed.own_usage, own2);
        assert_eq!(replayed.subagent_usage.len(), 1);
        assert_eq!(replayed.handoff_usage.len(), 1);
        assert_eq!(replayed.delegated_worker_count(), 2);

        let combined = replayed.combined_usage_totals();
        assert_eq!(combined.input_tokens, 6_500);
        assert_eq!(combined.output_tokens, 650);
        assert_eq!(combined.cost_nano_usd, Some(65_000_000));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn drop_images_prune_replays_and_allows_subsequent_stub() {
        let dir = std::env::temp_dir().join(format!(
            "selt-drop-images-test-{}-{}",
            std::process::id(),
            uuid::Uuid::new_v4().simple()
        ));
        let _ = fs::remove_dir_all(&dir);
        let bundle = SessionBundle::new(dir.clone());

        let tool_block = json!({
            "type": "tool_result",
            "tool_use_id": "call_1",
            "content": [
                { "type": "text", "text": "snapshot ok" },
                {
                    "type": "image",
                    "source": {
                        "type": "file",
                        "media_type": "image/jpeg",
                        "path": "images/shot.jpg",
                        "bytes": 4096
                    }
                }
            ]
        });
        let (bytes, chars, sha256) = session_block_metrics(&tool_block).unwrap();
        bundle
            .append_record(&StoredSessionRecord::Message {
                storage_seq: 1,
                message: ReplayMessage {
                    role: MessageRole::User,
                    content: ReplayContent::Blocks(vec![tool_block]),
                    sseq: 1,
                    tokens: None,
                },
            })
            .unwrap();

        let drop_rev = SessionRevisionKind::Prune {
            revision_id: "rev-img-2".to_string(),
            targets: vec![ReclaimTarget {
                sseq: 1,
                block_index: 0,
                action: PruneAction::DropImages,
                original: ReclaimOriginal {
                    bytes,
                    chars,
                    sha256,
                },
                recovery: ReclaimRecovery {
                    tool: "preview".to_string(),
                    repro: None,
                },
            }],
        };
        bundle
            .append_record(&StoredSessionRecord::Revision {
                storage_seq: 2,
                revision: drop_rev,
            })
            .unwrap();

        let replayed = bundle.replay(None).unwrap();
        let ReplayContent::Blocks(blocks) = &replayed.messages[0].content else {
            panic!("expected blocks");
        };
        let b0 = &blocks[0];
        assert!(b0.get("stubbed").is_none());
        let items = b0["content"].as_array().unwrap();
        assert_eq!(items[0]["text"], "snapshot ok");
        assert_eq!(items[1]["type"], "text");
        assert_eq!(
            items[1]["text"],
            "[screenshot pruned (image/jpeg, 4096 B) — storageSeq 1]"
        );

        // Subsequent Stub revision on the same block succeeds cleanly.
        let (b2, c2, h2) = session_block_metrics(b0).unwrap();
        let stub_rev = SessionRevisionKind::Prune {
            revision_id: "rev-stub-3".to_string(),
            targets: vec![ReclaimTarget {
                sseq: 1,
                block_index: 0,
                action: PruneAction::Stub,
                original: ReclaimOriginal {
                    bytes: b2,
                    chars: c2,
                    sha256: h2,
                },
                recovery: ReclaimRecovery {
                    tool: "preview".to_string(),
                    repro: None,
                },
            }],
        };
        bundle
            .append_record(&StoredSessionRecord::Revision {
                storage_seq: 3,
                revision: stub_rev,
            })
            .unwrap();
        let replayed2 = bundle.replay(None).unwrap();
        let ReplayContent::Blocks(blocks2) = &replayed2.messages[0].content else {
            panic!("expected blocks");
        };
        assert_eq!(blocks2[0]["stubbed"], Value::Bool(true));

        let _ = fs::remove_dir_all(&dir);
    }
}
