//! Zero-PII `ProceduralReflex` compiler and bounded skill cache shared across Web and Desktop.
//!
//! Turns verified multi-step workflows (menu commands, semantic intents, icon landmarks, and
//! local postconditions) into parameterized local micro-programs that replay in ~50–150 ms
//! without re-planning from scratch, automatically self-healing via `UiMemory`/`heal_locator`
//! and evicting stale reflexes if reliability drops.

use std::collections::{HashMap, VecDeque};

use serde::{Deserialize, Serialize};

use crate::icon_hash::IconSignature;
use crate::intent::IntentQuery;
use crate::memory::{LocatorFingerprint, UiMemory};
use crate::menu::MenuQuery;

const MAX_REFLEX_SCOPES: usize = 32;
const MAX_REFLEXES_PER_SCOPE: usize = 16;

/// One compiled, zero-PII step inside a `ProceduralReflex`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ReflexStep {
    /// Invoke a native application menu command via `MenuGraph`.
    MenuCommand { query: MenuQuery },
    /// Perform an action on a semantically resolved target (optional `param_slot` for runtime input).
    IntentAction {
        action: String,
        intent: IntentQuery,
        /// Optional parameter placeholder name (e.g. `"email"`, `"filename"`). Never stores raw PII.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        param_slot: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        fingerprint: Option<LocatorFingerprint>,
    },
    /// Click an icon-only control located via theme-invariant `IconSignature`.
    IconClick {
        label: String,
        signature: IconSignature,
    },
    /// Local postcondition verified in Rust before advancing.
    Expect {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        text_contains: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        title_contains: Option<String>,
        #[serde(default)]
        visual_changed: bool,
    },
}

/// A compiled, self-healing procedural workflow scoped to one `(origin_or_bundle, route_or_window)`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProceduralReflex {
    pub id: String,
    pub scope: String,
    pub name: String,
    pub steps: Vec<ReflexStep>,
    pub runs: u32,
    pub successes: u32,
}

impl ProceduralReflex {
    pub fn reliability(&self) -> f32 {
        if self.runs == 0 {
            1.0
        } else {
            (self.successes as f32) / (self.runs as f32)
        }
    }
}

#[derive(Clone, Debug, Default)]
struct ScopeReflexes {
    order: VecDeque<String>,
    items: HashMap<String, ProceduralReflex>,
}

/// Bounded in-memory store for compiled `ProceduralReflex` workflows.
#[derive(Clone, Debug, Default)]
pub struct ReflexStore {
    scope_order: VecDeque<String>,
    scopes: HashMap<String, ScopeReflexes>,
}

fn normalize_name(raw: &str) -> String {
    raw.split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_ascii_lowercase()
}

impl ReflexStore {
    pub fn new() -> Self {
        Self::default()
    }

    /// Registers or updates a compiled reflex under a sanitized scope.
    pub fn save_reflex(
        &mut self,
        scope: &str,
        name: &str,
        steps: Vec<ReflexStep>,
    ) -> Option<String> {
        let key = normalize_name(name);
        if key.is_empty() || steps.is_empty() {
            return None;
        }
        let clean_scope = UiMemory::sanitize_scope(scope, "");
        if !self.scopes.contains_key(&clean_scope) {
            if self.scope_order.len() >= MAX_REFLEX_SCOPES
                && let Some(evicted) = self.scope_order.pop_front()
            {
                self.scopes.remove(&evicted);
            }
            self.scope_order.push_back(clean_scope.clone());
        }
        let bucket = self.scopes.entry(clean_scope.clone()).or_default();
        if !bucket.items.contains_key(&key) {
            if bucket.order.len() >= MAX_REFLEXES_PER_SCOPE
                && let Some(evicted) = bucket.order.pop_front()
            {
                bucket.items.remove(&evicted);
            }
            bucket.order.push_back(key.clone());
        }
        let id = format!("{clean_scope}::{key}");
        bucket.items.insert(
            key,
            ProceduralReflex {
                id: id.clone(),
                scope: clean_scope,
                name: name.trim().to_string(),
                steps,
                runs: 1,
                successes: 1,
            },
        );
        Some(id)
    }

    pub fn lookup(&self, scope: &str, name: &str) -> Option<&ProceduralReflex> {
        let clean_scope = UiMemory::sanitize_scope(scope, "");
        let key = normalize_name(name);
        self.scopes
            .get(&clean_scope)
            .and_then(|b| b.items.get(&key))
    }

    /// Records a replay outcome and automatically evicts reflexes that degrade below 50% reliability.
    pub fn record_outcome(&mut self, scope: &str, name: &str, succeeded: bool) {
        let clean_scope = UiMemory::sanitize_scope(scope, "");
        let key = normalize_name(name);
        let Some(bucket) = self.scopes.get_mut(&clean_scope) else {
            return;
        };
        let should_evict = if let Some(reflex) = bucket.items.get_mut(&key) {
            reflex.runs = reflex.runs.saturating_add(1);
            if succeeded {
                reflex.successes = reflex.successes.saturating_add(1);
            }
            reflex.runs >= 3 && reflex.reliability() < 0.50
        } else {
            false
        };
        if should_evict {
            bucket.items.remove(&key);
            bucket.order.retain(|k| k != &key);
        }
    }

    pub fn list_for_scope(&self, scope: &str) -> Vec<&ProceduralReflex> {
        let clean_scope = UiMemory::sanitize_scope(scope, "");
        self.scopes
            .get(&clean_scope)
            .map(|b| b.items.values().collect())
            .unwrap_or_default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn saves_replays_and_evicts_degraded_reflex() {
        let mut store = ReflexStore::new();
        let steps = vec![
            ReflexStep::MenuCommand {
                query: MenuQuery {
                    command: "Export PDF".into(),
                    menu: Some("File".into()),
                    shortcut: None,
                },
            },
            ReflexStep::Expect {
                text_contains: Some("Export Complete".into()),
                title_contains: None,
                visual_changed: true,
            },
        ];
        let id = store
            .save_reflex("com.example.studio", "Export Current Document", steps)
            .expect("should save reflex");
        assert!(id.contains("export current document"));

        let hit = store
            .lookup("com.example.studio", "  export   current document ")
            .expect("normalized lookup should hit");
        assert_eq!(hit.steps.len(), 2);
        assert_eq!(hit.reliability(), 1.0);

        // Two consecutive failures (1/3 = 33% < 50%) evict stale reflex automatically.
        store.record_outcome("com.example.studio", "Export Current Document", false);
        assert!(
            store
                .lookup("com.example.studio", "Export Current Document")
                .is_some()
        );
        store.record_outcome("com.example.studio", "Export Current Document", false);
        assert!(
            store
                .lookup("com.example.studio", "Export Current Document")
                .is_none()
        );
    }
}
