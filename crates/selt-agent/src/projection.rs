//! Provider-neutral request projection (`v0.1.80:agent-core/request-projection.ts`).
//!
//! Inserts request-only `<working-set>` snapshots immediately before the prompt's
//! durable message so historical prompt prefixes remain byte-identical across turns.
//! View-only fields (`chars`, `tool`, `repro`, `stubbed`) are stripped cleanly.

use std::collections::BTreeMap;

use serde_json::{Map, Value, json};

use crate::hash::sha256_hex;
use crate::session::{MessageRole, ReplayContent, ReplayMessage};

pub const DEFAULT_OVERLAY_BYTES: usize = 64 * 1024;
const VIEW_KEYS: [&str; 4] = ["chars", "tool", "repro", "stubbed"];
const OVERLAY_OPENING: &str = "<working-set>\n";
const OVERLAY_OMITTED: &str = "<!-- host context omitted -->";
const OVERLAY_CLOSING: &str = "\n</working-set>";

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

fn clean_wire_block(block: &Value) -> Value {
    let Some(obj) = block.as_object() else {
        return block.clone();
    };
    let mut cleaned = Map::new();
    for (k, v) in obj {
        if !VIEW_KEYS.contains(&k.as_str()) {
            cleaned.insert(k.clone(), v.clone());
        }
    }
    Value::Object(cleaned)
}

fn wire_content(content: &ReplayContent) -> Value {
    match content {
        ReplayContent::Text(t) => Value::String(t.clone()),
        ReplayContent::Blocks(blocks) => {
            Value::Array(blocks.iter().map(clean_wire_block).collect())
        }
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
                    content: Value::Array(vec![json!({
                        "type": "text",
                        "text": ov.text,
                    })]),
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
        messages: wire,
        persisted_messages: persisted,
    }
}
