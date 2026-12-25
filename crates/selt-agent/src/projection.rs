//! Provider-neutral request projection (`v0.1.80:agent-core/request-projection.ts`).
//!
//! Inserts request-only `<working-set>` snapshots immediately before the prompt's
//! durable message so historical prompt prefixes remain byte-identical across turns.
//! View-only fields (`chars`, `tool`, `repro`, `stubbed`) are stripped cleanly.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use base64::Engine as _;
use serde_json::{Map, Value, json};

use crate::hash::sha256_hex;
use crate::session::{
    MessageRole, ReplayContent, ReplayMessage, read_bundle_image_bytes,
    synthetic_orphan_tool_result,
};

pub const DEFAULT_OVERLAY_BYTES: usize = 64 * 1024;
const IMAGE_B64_CACHE_MAX_ENTRIES: usize = 16;
const IMAGE_B64_CACHE_MAX_BYTES: usize = 32 * 1024 * 1024;
const IMAGE_B64_CACHE_SKIP_FILE_BYTES: usize = 8 * 1024 * 1024;

#[derive(Debug, Clone)]
struct CachedImageB64 {
    b64: String,
    file_len: u64,
    mtime: Option<SystemTime>,
    last_used: u64,
}

/// Session-scoped bounded LRU cache for bundle-local base64 image expansions.
/// Avoids re-reading and re-encoding identical screenshot files on every turn while
/// validating non-symlink `symlink_metadata` + `(len, mtime)` before every hit.
#[derive(Debug, Default)]
pub struct ImageBase64Cache {
    entries: HashMap<PathBuf, CachedImageB64>,
    total_bytes: usize,
    use_seq: u64,
}

impl ImageBase64Cache {
    pub fn clear(&mut self) {
        self.entries.clear();
        self.total_bytes = 0;
        self.use_seq = 0;
    }

    pub fn get_or_encode(&mut self, bundle_dir: &Path, rel_path: &str) -> Option<String> {
        let name = rel_path.strip_prefix("images/")?;
        if name.is_empty()
            || name == "."
            || name == ".."
            || name.contains('/')
            || name.contains('\\')
            || name.contains('\0')
        {
            return None;
        }
        let abs_path = bundle_dir.join("images").join(name);
        let Ok(lmeta) = std::fs::symlink_metadata(&abs_path) else {
            if let Some(old) = self.entries.remove(&abs_path) {
                self.total_bytes = self.total_bytes.saturating_sub(old.b64.len());
            }
            return None;
        };
        if lmeta.file_type().is_symlink() || !lmeta.is_file() {
            if let Some(old) = self.entries.remove(&abs_path) {
                self.total_bytes = self.total_bytes.saturating_sub(old.b64.len());
            }
            return None;
        }
        let file_len = lmeta.len();
        let mtime = lmeta.modified().ok();
        if mtime.is_some()
            && let Some(entry) = self.entries.get_mut(&abs_path)
            && entry.file_len == file_len
            && entry.mtime == mtime
        {
            self.use_seq = self.use_seq.saturating_add(1);
            entry.last_used = self.use_seq;
            return Some(entry.b64.clone());
        }
        let raw = read_bundle_image_bytes(bundle_dir, rel_path)?;
        let b64 = base64::engine::general_purpose::STANDARD.encode(&raw);
        if raw.len() <= IMAGE_B64_CACHE_SKIP_FILE_BYTES && b64.len() <= IMAGE_B64_CACHE_MAX_BYTES {
            if let Some(old) = self.entries.remove(&abs_path) {
                self.total_bytes = self.total_bytes.saturating_sub(old.b64.len());
            }
            while self.entries.len() >= IMAGE_B64_CACHE_MAX_ENTRIES
                || self.total_bytes.saturating_add(b64.len()) > IMAGE_B64_CACHE_MAX_BYTES
            {
                let Some(lru_key) = self
                    .entries
                    .iter()
                    .min_by_key(|(_, e)| e.last_used)
                    .map(|(k, _)| k.clone())
                else {
                    break;
                };
                if let Some(evicted) = self.entries.remove(&lru_key) {
                    self.total_bytes = self.total_bytes.saturating_sub(evicted.b64.len());
                }
            }
            self.use_seq = self.use_seq.saturating_add(1);
            self.total_bytes = self.total_bytes.saturating_add(b64.len());
            self.entries.insert(
                abs_path,
                CachedImageB64 {
                    b64: b64.clone(),
                    file_len,
                    mtime,
                    last_used: self.use_seq,
                },
            );
        }
        Some(b64)
    }
}
const VIEW_KEYS: [&str; 4] = ["chars", "tool", "repro", "stubbed"];
const OVERLAY_OPENING: &str = "<working-set>\n";
const OVERLAY_OMITTED: &str = "<!-- host context omitted -->";
const OVERLAY_CLOSING: &str = "\n</working-set>";
const EMPTY_HOST_CONTEXT_NOTICE: &str = "No current host context.";

/// Stateful overlay accumulator that suppresses duplicate consecutive `<working-set>`
/// snapshots so unchanged host context never busts prompt cache prefixes (`v0.1.80:request-projection.ts`).
#[derive(Debug, Clone, Default)]
pub struct RequestOverlays {
    entries: Vec<AnchoredOverlay>,
    last_hash: Option<String>,
    had_non_empty: bool,
}

impl RequestOverlays {
    pub fn capture(&mut self, before_sseq: u64, host_context: Option<&str>, max_bytes: usize) {
        let raw = host_context.map(str::trim).unwrap_or("");
        let candidate = if raw.is_empty() {
            if self.had_non_empty {
                build_request_overlay(EMPTY_HOST_CONTEXT_NOTICE, max_bytes)
            } else {
                None
            }
        } else {
            build_request_overlay(raw, max_bytes)
        };
        let Some(ov) = candidate else {
            return;
        };
        if self.last_hash.as_deref() == Some(ov.hash.as_str()) {
            return;
        }
        if !raw.is_empty() {
            self.had_non_empty = true;
        }
        self.last_hash = Some(ov.hash.clone());
        self.entries.push(AnchoredOverlay {
            before_sseq,
            overlay: ov,
        });
    }

    pub fn retain_sseqs(&mut self, keep: &BTreeSet<u64>) {
        self.entries.retain(|e| keep.contains(&e.before_sseq));
    }

    pub fn entries(&self) -> &[AnchoredOverlay] {
        &self.entries
    }

    pub fn last_hash(&self) -> Option<&str> {
        self.last_hash.as_deref()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RequestOverlay {
    pub text: String,
    pub bytes: usize,
    pub hash: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AnchoredOverlay {
    pub before_sseq: u64,
    pub overlay: RequestOverlay,
}

#[derive(Debug, Clone, PartialEq)]
pub struct WireMessage {
    pub role: MessageRole,
    pub content: Value,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ProjectedRequest {
    pub messages: Vec<WireMessage>,
    pub persisted_messages: Vec<WireMessage>,
}

fn strip_xml_controls(raw: &str) -> String {
    raw.chars()
        .filter(|&c| {
            c == '\n'
                || c == '\r'
                || c == '\t'
                || (!c.is_control() && !('\u{7f}'..='\u{9f}').contains(&c))
        })
        .collect()
}

fn floor_char_boundary(bytes: &[u8], max_bytes: usize) -> usize {
    let mut cut = max_bytes.min(bytes.len());
    while cut > 0 && cut < bytes.len() && (bytes[cut] & 0b1100_0000) == 0b1000_0000 {
        cut -= 1;
    }
    cut
}

/// Format bounded `<working-set>` overlay stripping XML-invalid control bytes.
pub fn build_request_overlay(host_context: &str, max_bytes: usize) -> Option<RequestOverlay> {
    let clean = strip_xml_controls(host_context).trim().to_string();
    if clean.is_empty() || max_bytes == 0 {
        return None;
    }
    let full = format!("{OVERLAY_OPENING}{clean}{OVERLAY_CLOSING}");
    if full.len() <= max_bytes {
        let hash = sha256_hex(full.as_bytes());
        return Some(RequestOverlay {
            bytes: full.len(),
            text: full,
            hash,
        });
    }

    let omitted_closing = format!("\n{OVERLAY_OMITTED}{OVERLAY_CLOSING}");
    let fixed = format!("{OVERLAY_OPENING}{OVERLAY_OMITTED}{OVERLAY_CLOSING}");
    if fixed.len() > max_bytes {
        return None;
    }
    let remaining = max_bytes.saturating_sub(OVERLAY_OPENING.len() + omitted_closing.len());
    let text = if remaining == 0 {
        fixed
    } else {
        let raw_bytes = clean.as_bytes();
        let cut = floor_char_boundary(raw_bytes, remaining);
        if cut == 0 {
            fixed
        } else {
            let prefix = String::from_utf8_lossy(&raw_bytes[..cut]);
            format!("{OVERLAY_OPENING}{prefix}{omitted_closing}")
        }
    };
    let hash = sha256_hex(text.as_bytes());
    Some(RequestOverlay {
        bytes: text.len(),
        text,
        hash,
    })
}

fn clean_wire_block(block: &Value) -> Option<Value> {
    let Some(obj) = block.as_object() else {
        return Some(block.clone());
    };
    let mut cleaned = Map::new();
    for (k, v) in obj {
        if !VIEW_KEYS.contains(&k.as_str()) {
            cleaned.insert(k.clone(), v.clone());
        }
    }
    Some(Value::Object(cleaned))
}

fn wire_content(content: &ReplayContent) -> Value {
    match content {
        ReplayContent::Text(t) => Value::String(t.clone()),
        ReplayContent::Blocks(blocks) => {
            Value::Array(blocks.iter().filter_map(clean_wire_block).collect())
        }
    }
}

/// Normalize tool call/result sequences before sending to any provider:
/// - Strips orphan `tool_result` blocks whose `tool_use_id` was not declared by the preceding assistant turn,
///   as well as duplicate `tool_result` IDs within one turn.
/// - Synthesizes error `tool_result` blocks for any declared `tool_use` ID that is missing an output
///   (whether mid-history from an interrupted turn or trailing at the end).
pub fn validate_tool_sequences(messages: Vec<WireMessage>) -> Vec<WireMessage> {
    let mut out: Vec<WireMessage> = Vec::with_capacity(messages.len());
    let mut open_tool_ids: Vec<String> = Vec::new();
    let mut open_tool_set: BTreeSet<String> = BTreeSet::new();

    for mut msg in messages {
        match msg.role {
            MessageRole::Assistant => {
                if !open_tool_ids.is_empty() {
                    let synthetic = open_tool_ids
                        .iter()
                        .map(|id| synthetic_orphan_tool_result(id))
                        .collect();
                    out.push(WireMessage {
                        role: MessageRole::User,
                        content: Value::Array(synthetic),
                    });
                }
                open_tool_ids.clear();
                open_tool_set.clear();
                if let Value::Array(ref blocks) = msg.content {
                    for b in blocks {
                        if b.get("type").and_then(Value::as_str) == Some("tool_use")
                            && let Some(id) = b
                                .get("id")
                                .and_then(Value::as_str)
                                .filter(|s| !s.is_empty())
                            && open_tool_set.insert(id.to_string())
                        {
                            open_tool_ids.push(id.to_string());
                        }
                    }
                }
                out.push(msg);
            }
            MessageRole::User => {
                if let Value::Array(blocks) = msg.content {
                    let mut seen_results: BTreeSet<String> = BTreeSet::new();
                    let mut tool_results = Vec::new();
                    let mut other_blocks = Vec::new();
                    for b in blocks {
                        if b.get("type").and_then(Value::as_str) == Some("tool_result") {
                            let id = b.get("tool_use_id").and_then(Value::as_str).unwrap_or("");
                            if id.is_empty()
                                || !open_tool_set.contains(id)
                                || !seen_results.insert(id.to_string())
                            {
                                continue;
                            }
                            tool_results.push(b);
                        } else {
                            other_blocks.push(b);
                        }
                    }
                    for id in &open_tool_ids {
                        if !seen_results.contains(id) {
                            tool_results.push(synthetic_orphan_tool_result(id));
                        }
                    }
                    open_tool_ids.clear();
                    open_tool_set.clear();
                    tool_results.extend(other_blocks);
                    if !tool_results.is_empty() {
                        msg.content = Value::Array(tool_results);
                        out.push(msg);
                    }
                } else {
                    if !open_tool_ids.is_empty() {
                        let mut blocks: Vec<Value> = open_tool_ids
                            .iter()
                            .map(|id| synthetic_orphan_tool_result(id))
                            .collect();
                        if let Value::String(text) = &msg.content
                            && !text.is_empty()
                        {
                            blocks.push(json!({ "type": "text", "text": text }));
                        }
                        msg.content = Value::Array(blocks);
                    }
                    open_tool_ids.clear();
                    open_tool_set.clear();
                    out.push(msg);
                }
            }
        }
    }

    if !open_tool_ids.is_empty() {
        let synthetic = open_tool_ids
            .iter()
            .map(|id| synthetic_orphan_tool_result(id))
            .collect();
        out.push(WireMessage {
            role: MessageRole::User,
            content: Value::Array(synthetic),
        });
    }

    out
}

/// Expand bundle-local file image refs (`source.type == "file"`) into inline base64
/// blocks on the wire, covering both top-level `image` blocks and images nested inside
/// `tool_result.content` arrays. Missing or unreadable files downgrade to text placeholders.
pub fn expand_image_refs(messages: &mut [WireMessage], bundle_dir: &Path) {
    expand_image_refs_cached(messages, bundle_dir, None);
}

/// Same as `expand_image_refs`, reusing a session-scoped `ImageBase64Cache` when supplied.
pub fn expand_image_refs_cached(
    messages: &mut [WireMessage],
    bundle_dir: &Path,
    mut cache: Option<&mut ImageBase64Cache>,
) {
    for msg in messages.iter_mut() {
        let Value::Array(blocks) = &mut msg.content else {
            continue;
        };
        for block in blocks.iter_mut() {
            let ty = block
                .get("type")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            if ty == "image" {
                expand_single_image_block(block, bundle_dir, cache.as_deref_mut());
            } else if ty == "tool_result"
                && let Some(items) = block.get_mut("content").and_then(Value::as_array_mut)
            {
                for item in items.iter_mut() {
                    if item.get("type").and_then(Value::as_str) == Some("image") {
                        expand_single_image_block(item, bundle_dir, cache.as_deref_mut());
                    }
                }
            }
        }
    }
}

fn expand_single_image_block(
    block: &mut Value,
    bundle_dir: &Path,
    cache: Option<&mut ImageBase64Cache>,
) {
    let Some(source) = block.get("source").and_then(Value::as_object) else {
        return;
    };
    if source.get("type").and_then(Value::as_str) != Some("file") {
        return;
    }
    let media_type = source
        .get("media_type")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or("image/png")
        .to_string();
    let rel_path = source
        .get("path")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let encoded = match cache {
        Some(c) => c.get_or_encode(bundle_dir, &rel_path),
        None => read_bundle_image_bytes(bundle_dir, &rel_path)
            .map(|raw| base64::engine::general_purpose::STANDARD.encode(&raw)),
    };
    if let Some(b64) = encoded {
        if let Some(obj) = block.as_object_mut() {
            obj.insert(
                "source".to_string(),
                json!({
                    "type": "base64",
                    "media_type": media_type,
                    "data": b64,
                }),
            );
        }
    } else {
        *block = json!({
            "type": "text",
            "text": format!("[image unavailable: {rel_path}]"),
        });
    }
}

/// Project durable session messages into provider-ready wire messages, inserting
/// immutable request-only `<working-set>` overlays immediately before their anchored `sseq`.
pub fn project_request_messages(
    messages: &[ReplayMessage],
    overlays: &[AnchoredOverlay],
) -> ProjectedRequest {
    let mut overlay_map: BTreeMap<u64, Vec<&RequestOverlay>> = BTreeMap::new();
    for entry in overlays {
        overlay_map
            .entry(entry.before_sseq)
            .or_default()
            .push(&entry.overlay);
    }

    let mut wire = Vec::with_capacity(messages.len() + overlays.len());
    let mut persisted = Vec::with_capacity(messages.len());

    for msg in messages {
        if let Some(attached) = overlay_map.get(&msg.sseq) {
            for ov in attached {
                wire.push(WireMessage {
                    role: MessageRole::User,
                    content: Value::String(ov.text.clone()),
                });
            }
        }
        let item = WireMessage {
            role: msg.role,
            content: wire_content(&msg.content),
        };
        persisted.push(item.clone());
        wire.push(item);
    }

    ProjectedRequest {
        messages: validate_tool_sequences(wire),
        persisted_messages: persisted,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn image_base64_cache_hits_evicts_and_rejects_traversal() {
        let dir = std::env::temp_dir().join(format!(
            "selt-img-b64-cache-{}-{}",
            std::process::id(),
            uuid::Uuid::new_v4().simple()
        ));
        let img_dir = dir.join("images");
        std::fs::create_dir_all(&img_dir).unwrap();
        let p1 = img_dir.join("a.png");
        std::fs::write(&p1, b"\x89PNG\r\n\x1a\n1234").unwrap();

        let mut cache = ImageBase64Cache::default();
        let first = cache.get_or_encode(&dir, "images/a.png").unwrap();
        let second = cache.get_or_encode(&dir, "images/a.png").unwrap();
        assert_eq!(first, second);
        assert_eq!(cache.entries.len(), 1);
        assert!(cache.get_or_encode(&dir, "../etc/passwd").is_none());

        #[cfg(unix)]
        {
            let link = img_dir.join("link.png");
            std::os::unix::fs::symlink(&p1, &link).unwrap();
            assert!(cache.get_or_encode(&dir, "images/link.png").is_none());
        }

        // Fill past max entries to confirm LRU bound.
        for i in 0..(IMAGE_B64_CACHE_MAX_ENTRIES + 4) {
            let name = format!("f{i}.png");
            std::fs::write(img_dir.join(&name), format!("img-{i}")).unwrap();
            assert!(
                cache
                    .get_or_encode(&dir, &format!("images/{name}"))
                    .is_some()
            );
        }
        assert!(cache.entries.len() <= IMAGE_B64_CACHE_MAX_ENTRIES);

        let _ = std::fs::remove_dir_all(&dir);
    }
}
