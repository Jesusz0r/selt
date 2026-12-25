//! Zero-PII Self-Healing Multi-Locator Fingerprints & Bounded UI Procedural Memory.
//!
//! Stores strictly structural UI signals (role, tag, normalized name hash, relative viewport
//! coordinates) keyed by `(origin_or_app, route_path)`. Never persists form values, credentials,
//! URL query strings, or raw page text.

use std::collections::{HashMap, VecDeque};

use serde::{Deserialize, Serialize};

use crate::intent::{IntentQuery, SemanticNode};
use crate::protocol::ScreenRect;

const MAX_MEMORY_SCOPES: usize = 64;
const MAX_ENTRIES_PER_SCOPE: usize = 32;
const HEAL_MIN_SCORE: f32 = 0.72;

#[inline]
fn fnv1a_64_normalized(raw: &str) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    let mut started = false;
    let mut pending_space = false;
    for ch in raw.chars() {
        if ch.is_alphanumeric() {
            if pending_space {
                hash ^= u64::from(b' ');
                hash = hash.wrapping_mul(0x0000_0100_0000_01B3);
                pending_space = false;
            }
            for lower in ch.to_lowercase() {
                let mut buf = [0u8; 4];
                for &b in lower.encode_utf8(&mut buf).as_bytes() {
                    hash ^= u64::from(b);
                    hash = hash.wrapping_mul(0x0000_0100_0000_01B3);
                }
            }
            started = true;
        } else if started {
            pending_space = true;
        }
    }
    hash
}

/// Pure structural fingerprint of an interactive UI element (zero PII).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LocatorFingerprint {
    pub role: String,
    pub tag: String,
    /// FNV-1a hash of normalized accessible name (non-reversible, zero raw text stored).
    pub name_hash: u64,
    /// FNV-1a hash of normalized ancestor/container label.
    pub ancestor_hash: u64,
    /// Center position normalized to 0..=1000 across the viewport so it survives resizes.
    pub rel_x_permille: u16,
    pub rel_y_permille: u16,
    /// Aspect ratio bucket (`(w * 100 / h).min(1000)`).
    pub aspect_centi: u16,
}

impl LocatorFingerprint {
    pub fn from_node(node: &SemanticNode, viewport_w: u32, viewport_h: u32) -> Self {
        let (cx, cy) = node.rect.center();
        let vw = viewport_w.max(1) as i64;
        let vh = viewport_h.max(1) as i64;
        let rel_x = ((i64::from(cx).clamp(0, vw) * 1000) / vw) as u16;
        let rel_y = ((i64::from(cy).clamp(0, vh) * 1000) / vh) as u16;
        let aspect = if node.rect.height > 0 {
            ((u64::from(node.rect.width) * 100) / u64::from(node.rect.height)).min(1000) as u16
        } else {
            100
        };
        Self {
            role: node.role.to_ascii_lowercase(),
            tag: node.tag.to_ascii_lowercase(),
            name_hash: fnv1a_64_normalized(if node.name.is_empty() {
                &node.text
            } else {
                &node.name
            }),
            ancestor_hash: if node.ancestor_text.is_empty() {
                0
            } else {
                fnv1a_64_normalized(&node.ancestor_text)
            },
            rel_x_permille: rel_x,
            rel_y_permille: rel_y,
            aspect_centi: aspect,
        }
    }

    /// Computes a 5-signal structural similarity score (`0.0..=1.0`) against a live node.
    pub fn similarity(&self, candidate: &SemanticNode, viewport_w: u32, viewport_h: u32) -> f32 {
        if !candidate.interactive || candidate.disabled {
            return 0.0;
        }
        let live = Self::from_node(candidate, viewport_w, viewport_h);
        let mut score = 0.0f32;
        if !self.role.is_empty() && self.role == live.role {
            score += 0.22;
        }
        if !self.tag.is_empty() && self.tag == live.tag {
            score += 0.13;
        }
        if self.name_hash == live.name_hash {
            score += 0.35;
        }
        if self.ancestor_hash != 0 && self.ancestor_hash == live.ancestor_hash {
            score += 0.12;
        } else if self.ancestor_hash == 0 {
            score += 0.06;
        }
        let dx = (f32::from(self.rel_x_permille) - f32::from(live.rel_x_permille)).abs();
        let dy = (f32::from(self.rel_y_permille) - f32::from(live.rel_y_permille)).abs();
        let pos_dist = (dx * dx + dy * dy).sqrt();
        let pos_sim = (-pos_dist / 180.0).exp();
        score += 0.14 * pos_sim;

        let aspect_diff = (f32::from(self.aspect_centi) - f32::from(live.aspect_centi)).abs();
        let aspect_sim = (-aspect_diff / 120.0).exp();
        score += 0.04 * aspect_sim;

        score.min(1.0)
    }
}

/// Attempts to self-heal a stale selector by finding a uniquely strong match for `fingerprint`.
pub fn heal_locator<'a>(
    fingerprint: &LocatorFingerprint,
    nodes: &'a [SemanticNode],
    viewport_w: u32,
    viewport_h: u32,
) -> Option<(&'a SemanticNode, f32)> {
    let mut best: Option<(&'a SemanticNode, f32)> = None;
    let mut second = 0.0f32;
    for node in nodes {
        let s = fingerprint.similarity(node, viewport_w, viewport_h);
        if s > best.map_or(0.0, |(_, b)| b) {
            second = best.map_or(0.0, |(_, b)| b);
            best = Some((node, s));
        } else if s > second {
            second = s;
        }
    }
    let (winner, top_score) = best?;
    if top_score >= HEAL_MIN_SCORE && (top_score - second) >= 0.10 {
        Some((winner, top_score))
    } else {
        None
    }
}

/// Bounded in-memory procedural affordance store keyed by `(origin_or_app, route_path)`.
#[derive(Clone, Debug, Default)]
pub struct UiMemory {
    scope_order: VecDeque<String>,
    scopes: HashMap<String, ScopeEntries>,
}

/// Session-ephemeral remembered selector + structural fingerprint for an `IntentQuery`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RememberedTarget {
    pub selector: String,
    pub fingerprint: LocatorFingerprint,
}

#[derive(Clone, Debug, Default)]
struct ScopeEntries {
    key_order: VecDeque<String>,
    fingerprints: HashMap<String, LocatorFingerprint>,
    intent_order: VecDeque<String>,
    intents: HashMap<String, RememberedTarget>,
    noise_hints: Vec<ScreenRect>,
}

impl UiMemory {
    pub fn new() -> Self {
        Self::default()
    }

    /// Strips query strings and fragments so no tokens/PII ever enter memory keys.
    pub fn sanitize_scope(origin_or_app: &str, route_path: &str) -> String {
        let clean_route = route_path.split(['?', '#']).next().unwrap_or("/").trim();
        format!("{}|{}", origin_or_app.trim(), clean_route)
    }

    /// Derives a sanitized scope key directly from a full URL (`scheme://host[:port]/path`).
    pub fn scope_from_url(url: &str) -> Option<String> {
        let trimmed = url.trim();
        let scheme_end = trimmed.find("://")?;
        let after_scheme = &trimmed[scheme_end + 3..];
        let (authority, rest) = match after_scheme.find(['/', '?', '#']) {
            Some(idx) => (&after_scheme[..idx], &after_scheme[idx..]),
            None => (after_scheme, "/"),
        };
        if authority.is_empty() {
            return None;
        }
        let origin = format!("{}://{}", &trimmed[..scheme_end], authority);
        let path = if rest.starts_with('/') { rest } else { "/" };
        Some(Self::sanitize_scope(&origin, path))
    }

    /// Computes a deterministic, zero-PII hashed key for an `IntentQuery`.
    pub fn intent_key(query: &IntentQuery) -> String {
        let mut h: u64 = 0xcbf2_9ce4_8422_2325;
        let mut feed = |tag: u8, s: &str| {
            h ^= u64::from(tag);
            h = h.wrapping_mul(0x0000_0100_0000_01B3);
            let sub = fnv1a_64_normalized(s);
            h ^= sub;
            h = h.wrapping_mul(0x0000_0100_0000_01B3);
        };
        if let Some(ref r) = query.role {
            feed(1, r);
        }
        if let Some(ref n) = query.name {
            feed(2, n);
        }
        if let Some(ref t) = query.text {
            feed(3, t);
        }
        if let Some(ref i) = query.inside {
            feed(4, i);
        }
        if let Some(ref n) = query.near {
            feed(5, n);
        }
        if let Some(idx) = query.index {
            h ^= (idx as u64).wrapping_add(0x9e37_79b9);
            h = h.wrapping_mul(0x0000_0100_0000_01B3);
        }
        format!("i:{h:016x}")
    }

    fn ensure_scope(&mut self, scope: &str) -> &mut ScopeEntries {
        if !self.scopes.contains_key(scope) {
            if self.scope_order.len() >= MAX_MEMORY_SCOPES
                && let Some(evicted) = self.scope_order.pop_front()
            {
                self.scopes.remove(&evicted);
            }
            self.scope_order.push_back(scope.to_string());
        }
        self.scopes.entry(scope.to_string()).or_default()
    }

    pub fn remember_locator(
        &mut self,
        scope: &str,
        locator_key: &str,
        fingerprint: LocatorFingerprint,
    ) {
        let entry = self.ensure_scope(scope);
        if !entry.fingerprints.contains_key(locator_key) {
            if entry.key_order.len() >= MAX_ENTRIES_PER_SCOPE
                && let Some(evicted_key) = entry.key_order.pop_front()
            {
                entry.fingerprints.remove(&evicted_key);
            }
            entry.key_order.push_back(locator_key.to_string());
        }
        entry
            .fingerprints
            .insert(locator_key.to_string(), fingerprint);
    }

    pub fn lookup_locator(&self, scope: &str, locator_key: &str) -> Option<&LocatorFingerprint> {
        self.scopes
            .get(scope)
            .and_then(|s| s.fingerprints.get(locator_key))
    }

    /// Remembers a verified CSS selector (never an ephemeral `@eN` ref) and structural
    /// fingerprint for an `IntentQuery` under `scope` to enable 1-IPC fast execution on repeat hits.
    pub fn remember_intent(
        &mut self,
        scope: &str,
        query: &IntentQuery,
        selector: &str,
        fingerprint: LocatorFingerprint,
    ) {
        let sel = selector.trim();
        if sel.is_empty() || sel.starts_with('@') {
            return;
        }
        let key = Self::intent_key(query);
        let entry = self.ensure_scope(scope);
        if !entry.intents.contains_key(&key) {
            if entry.intent_order.len() >= MAX_ENTRIES_PER_SCOPE
                && let Some(evicted) = entry.intent_order.pop_front()
            {
                entry.intents.remove(&evicted);
            }
            entry.intent_order.push_back(key.clone());
        }
        entry.intents.insert(
            key,
            RememberedTarget {
                selector: sel.to_string(),
                fingerprint,
            },
        );
    }

    pub fn lookup_intent(&self, scope: &str, query: &IntentQuery) -> Option<&RememberedTarget> {
        let key = Self::intent_key(query);
        self.scopes.get(scope).and_then(|s| s.intents.get(&key))
    }

    pub fn forget_intent(&mut self, scope: &str, query: &IntentQuery) {
        let key = Self::intent_key(query);
        if let Some(entry) = self.scopes.get_mut(scope) {
            entry.intents.remove(&key);
            entry.intent_order.retain(|k| k != &key);
        }
    }

    pub fn record_noise_hint(&mut self, scope: &str, rect: ScreenRect) {
        if rect.is_empty() {
            return;
        }
        let entry = self.ensure_scope(scope);
        if entry.noise_hints.len() < 16 && !entry.noise_hints.contains(&rect) {
            entry.noise_hints.push(rect);
        }
    }

    pub fn noise_hints(&self, scope: &str) -> &[ScreenRect] {
        self.scopes
            .get(scope)
            .map(|s| s.noise_hints.as_slice())
            .unwrap_or(&[])
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn self_heals_selector_after_dom_id_churn_and_resize() {
        let original = SemanticNode {
            ref_id: "e5".into(),
            role: "button".into(),
            tag: "button".into(),
            name: "Create Account".into(),
            text: "Create Account".into(),
            selector: "#old-submit-123".into(),
            rect: ScreenRect::new(400, 500, 140, 40),
            interactive: true,
            disabled: false,
            ancestor_text: "Account Setup".into(),
        };
        let fp = LocatorFingerprint::from_node(&original, 1280, 800);

        // Viewport resizes to 1920x1200 and CSS ID changes to #btn-999.
        let candidates = vec![
            SemanticNode {
                ref_id: "e1".into(),
                role: "button".into(),
                tag: "button".into(),
                name: "Cancel".into(),
                text: "Cancel".into(),
                selector: "#cancel".into(),
                rect: ScreenRect::new(200, 750, 100, 40),
                interactive: true,
                disabled: false,
                ancestor_text: "Account Setup".into(),
            },
            SemanticNode {
                ref_id: "e9".into(),
                role: "button".into(),
                tag: "button".into(),
                name: "Create Account".into(),
                text: "Create Account".into(),
                selector: "#btn-999".into(),
                rect: ScreenRect::new(600, 750, 210, 60),
                interactive: true,
                disabled: false,
                ancestor_text: "Account Setup".into(),
            },
        ];

        let (healed, score) = heal_locator(&fp, &candidates, 1920, 1200).expect("should heal");
        assert_eq!(healed.selector, "#btn-999");
        assert!(score >= 0.85);
    }

    #[test]
    fn memory_strips_query_strings_and_enforces_bounds() {
        let scope =
            UiMemory::sanitize_scope("https://app.example.com", "/billing?token=secret#top");
        assert_eq!(scope, "https://app.example.com|/billing");
        assert_eq!(
            UiMemory::scope_from_url("http://127.0.0.1:4123/s1?foo=bar#sec"),
            Some("http://127.0.0.1:4123|/s1".to_string())
        );

        let mut mem = UiMemory::new();
        let node = SemanticNode {
            ref_id: "e1".into(),
            role: "button".into(),
            tag: "button".into(),
            name: "Save".into(),
            text: "Save".into(),
            selector: "#save-btn".into(),
            rect: ScreenRect::new(10, 10, 80, 32),
            interactive: true,
            disabled: false,
            ancestor_text: String::new(),
        };
        let fp = LocatorFingerprint::from_node(&node, 1280, 800);
        let q = IntentQuery {
            role: Some("button".into()),
            name: Some("Save".into()),
            ..Default::default()
        };
        // Ephemeral `@e1` refs must never be cached in cross-turn memory.
        mem.remember_intent(&scope, &q, "@e1", fp.clone());
        assert!(mem.lookup_intent(&scope, &q).is_none());
        // Durable CSS selectors are cached and can be invalidated on self-heal.
        mem.remember_intent(&scope, &q, "#save-btn", fp.clone());
        assert_eq!(
            mem.lookup_intent(&scope, &q).map(|r| r.selector.as_str()),
            Some("#save-btn")
        );
        mem.forget_intent(&scope, &q);
        assert!(mem.lookup_intent(&scope, &q).is_none());
        mem.remember_locator(&scope, "#save", fp.clone());
        assert_eq!(mem.lookup_locator(&scope, "#save"), Some(&fp));
    }
}
