//! Local Semantic Intent Resolver with Confidence-Margin Gating and Magnetic Target Snapping.
//!
//! Shared across Web DOM snapshots and future macOS Accessibility (`AXUIElement`) trees so an
//! agent can issue intent-based steps (`{ role: "button", name: "Promote Now", inside: "Deployment Alert" }`)
//! directly in a batch without spending a prior `snapshot()` LLM round-trip.
//!
//! Safety invariant (fail-closed): never guesses on ambiguous matches — returns `Ambiguous`
//! with top-k candidates and their union bounding box so the caller can return a zoomed crop.

use std::borrow::Cow;

use serde::{Deserialize, Serialize};

use crate::protocol::ScreenRect;

/// Minimum score required for autonomous resolution without an explicit `index`.
pub const INTENT_MIN_CONFIDENCE: f32 = 0.78;
/// Minimum margin (`top1 - top2`) required when multiple candidates exist.
pub const INTENT_MIN_MARGIN: f32 = 0.16;
/// Minimum score for a candidate to be surfaced in `Ambiguous`.
pub const INTENT_AMBIGUOUS_FLOOR: f32 = 0.42;
/// Maximum candidates returned on ambiguity.
pub const INTENT_MAX_AMBIGUOUS_CANDIDATES: usize = 5;
/// Default snap radius (logical DIPs) for visual coordinate magnetic snapping.
pub const DEFAULT_MAGNETIC_SNAP_RADIUS: i32 = 12;

/// Normalized UI element representation shared by Web DOM and Desktop AX trees.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SemanticNode {
    #[serde(rename = "ref", default)]
    pub ref_id: String,
    #[serde(default)]
    pub role: String,
    #[serde(default)]
    pub tag: String,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub text: String,
    #[serde(default)]
    pub selector: String,
    #[serde(default)]
    pub rect: ScreenRect,
    #[serde(default = "default_true")]
    pub interactive: bool,
    #[serde(default)]
    pub disabled: bool,
    #[serde(default)]
    pub ancestor_text: String,
}

const fn default_true() -> bool {
    true
}

/// Declarative semantic query resolved locally inside the sidecar (<1ms).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct IntentQuery {
    #[serde(default)]
    pub role: Option<String>,
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub text: Option<String>,
    #[serde(default)]
    pub near: Option<String>,
    #[serde(default)]
    pub inside: Option<String>,
    #[serde(default)]
    pub index: Option<usize>,
}

impl IntentQuery {
    pub fn is_empty(&self) -> bool {
        self.role.as_deref().is_none_or(|s| s.trim().is_empty())
            && self.name.as_deref().is_none_or(|s| s.trim().is_empty())
            && self.text.as_deref().is_none_or(|s| s.trim().is_empty())
            && self.near.as_deref().is_none_or(|s| s.trim().is_empty())
            && self.inside.as_deref().is_none_or(|s| s.trim().is_empty())
    }
}

/// Scored candidate returned by `resolve_intent`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct IntentCandidate {
    pub node: SemanticNode,
    pub score: f32,
}

/// Fail-closed outcome of local semantic intent resolution.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum IntentResolution {
    Resolved {
        candidate: IntentCandidate,
        margin: f32,
    },
    Ambiguous {
        candidates: Vec<IntentCandidate>,
        union_bbox: ScreenRect,
    },
    NotFound,
}

/// Outcome of magnetic snapping for a raw visual coordinate `(x, y)`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum MagneticSnapResult {
    /// Coordinate landed directly inside or cleanly snapped onto one interactive node.
    Snapped {
        node: SemanticNode,
        target_x: i32,
        target_y: i32,
        distance_px: u32,
    },
    /// Two or more interactive nodes were nearly equidistant within the snap radius.
    Ambiguous {
        candidates: Vec<SemanticNode>,
        union_bbox: ScreenRect,
    },
    /// No nearby interactive node (e.g., `<canvas>`, image, or background pixel) — keep raw `(x, y)`.
    RawPoint { x: i32, y: i32 },
}

fn normalize(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut prev_space = true;
    for ch in raw.chars() {
        if ch.is_alphanumeric() {
            for lower in ch.to_lowercase() {
                out.push(lower);
            }
            prev_space = false;
        } else if !prev_space {
            out.push(' ');
            prev_space = true;
        }
    }
    out.trim_end().to_string()
}

fn canonical_role(raw: &str) -> Cow<'static, str> {
    let lowered = raw.trim().to_ascii_lowercase();
    match lowered.as_str() {
        "btn" | "button" | "submit" | "axbutton" => Cow::Borrowed("button"),
        "a" | "link" | "axlink" => Cow::Borrowed("link"),
        "input" | "textbox" | "textarea" | "searchbox" | "field" | "axtextfield" | "axtextarea" => {
            Cow::Borrowed("textbox")
        }
        "checkbox" | "check" | "axcheckbox" => Cow::Borrowed("checkbox"),
        "radio" | "axradiobutton" => Cow::Borrowed("radio"),
        "select" | "combobox" | "dropdown" | "axpopupbutton" | "axcombobox" => {
            Cow::Borrowed("combobox")
        }
        "tab" | "axtab" => Cow::Borrowed("tab"),
        "menuitem" | "menu_item" | "axmenuitem" => Cow::Borrowed("menuitem"),
        "switch" | "toggle" => Cow::Borrowed("switch"),
        "heading" | "h1" | "h2" | "h3" | "h4" => Cow::Borrowed("heading"),
        "dialog" | "modal" => Cow::Borrowed("dialog"),
        _ => Cow::Owned(lowered),
    }
}

fn starts_with_word_boundary(haystack: &str, prefix: &str) -> bool {
    let Some(rest) = haystack.strip_prefix(prefix) else {
        return false;
    };
    rest.is_empty() || rest.starts_with(' ')
}

fn contains_word_bounded(haystack: &str, needle: &str) -> bool {
    let mut start = 0usize;
    while let Some(pos) = haystack[start..].find(needle) {
        let abs = start + pos;
        let before_ok = abs == 0 || haystack.as_bytes()[abs - 1] == b' ';
        let after_idx = abs + needle.len();
        let after_ok = after_idx == haystack.len() || haystack.as_bytes()[after_idx] == b' ';
        if before_ok && after_ok {
            return true;
        }
        start = abs + 1;
        while start < haystack.len() && !haystack.is_char_boundary(start) {
            start += 1;
        }
    }
    false
}

fn text_similarity(query_norm: &str, candidate_norm: &str) -> f32 {
    if query_norm.is_empty() || candidate_norm.is_empty() {
        return 0.0;
    }
    if query_norm == candidate_norm {
        return 1.0;
    }
    if starts_with_word_boundary(candidate_norm, query_norm)
        || starts_with_word_boundary(query_norm, candidate_norm)
    {
        let ratio = (query_norm.len().min(candidate_norm.len()) as f32)
            / (query_norm.len().max(candidate_norm.len()) as f32);
        return 0.84 + 0.12 * ratio;
    }
    if contains_word_bounded(candidate_norm, query_norm) {
        let ratio = (query_norm.len() as f32) / (candidate_norm.len() as f32);
        return 0.74 + 0.16 * ratio;
    }
    let q_tokens: Vec<&str> = query_norm.split_whitespace().collect();
    let c_tokens: Vec<&str> = candidate_norm.split_whitespace().collect();
    if q_tokens.is_empty() || c_tokens.is_empty() {
        return 0.0;
    }
    let matches = q_tokens
        .iter()
        .filter(|qt| {
            let is_num = qt.bytes().all(|b| b.is_ascii_digit());
            c_tokens
                .iter()
                .any(|ct| ct == *qt || (!is_num && qt.len() >= 3 && ct.contains(**qt)))
        })
        .count();
    if matches == 0 {
        return 0.0;
    }
    let recall = matches as f32 / q_tokens.len() as f32;
    let precision = matches as f32 / c_tokens.len() as f32;
    (0.65 * recall + 0.35 * precision).min(0.86)
}

fn find_near_anchor(nodes: &[SemanticNode], near_norm: &str) -> Option<(i32, i32)> {
    let mut best: Option<(f32, (i32, i32))> = None;
    for node in nodes {
        if node.rect.is_empty() {
            continue;
        }
        let s_name = text_similarity(near_norm, &normalize(&node.name));
        let s_text = text_similarity(near_norm, &normalize(&node.text));
        let score = s_name.max(s_text);
        if score >= 0.65 && best.is_none_or(|(b, _)| score > b) {
            best = Some((score, node.rect.center()));
        }
    }
    best.map(|(_, pt)| pt)
}

/// Resolves an `IntentQuery` against a list of `SemanticNode`s using multi-signal scoring
/// and fail-closed confidence-margin gating.
pub fn resolve_intent(nodes: &[SemanticNode], query: &IntentQuery) -> IntentResolution {
    if nodes.is_empty() || query.is_empty() {
        return IntentResolution::NotFound;
    }

    let q_role = query
        .role
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| canonical_role(s).into_owned());
    let q_name = query
        .name
        .as_deref()
        .map(normalize)
        .filter(|s| !s.is_empty());
    let q_text = query
        .text
        .as_deref()
        .map(normalize)
        .filter(|s| !s.is_empty());
    let q_inside = query
        .inside
        .as_deref()
        .map(normalize)
        .filter(|s| !s.is_empty());
    let near_anchor = query
        .near
        .as_deref()
        .map(normalize)
        .filter(|s| !s.is_empty())
        .and_then(|n| find_near_anchor(nodes, &n));

    let mut scored: Vec<IntentCandidate> = Vec::new();
    for node in nodes {
        let node_role = canonical_role(if node.role.is_empty() {
            &node.tag
        } else {
            &node.role
        });
        let node_name = normalize(&node.name);
        let node_text = normalize(&node.text);
        let node_anc = normalize(&node.ancestor_text);

        let mut weighted_sum = 0.0f32;
        let mut weight_total = 0.0f32;

        if let Some(ref qr) = q_role {
            let r_score = if node_role.as_ref() == qr.as_str() {
                1.0
            } else if node.tag.eq_ignore_ascii_case(qr) {
                0.9
            } else {
                0.0
            };
            weighted_sum += r_score * 0.28;
            weight_total += 0.28;
        }

        if let Some(ref qn) = q_name {
            let s = text_similarity(qn, &node_name).max(text_similarity(qn, &node_text) * 0.94);
            weighted_sum += s * 0.50;
            weight_total += 0.50;
        }

        if let Some(ref qt) = q_text {
            let s = text_similarity(qt, &node_text).max(text_similarity(qt, &node_name) * 0.92);
            weighted_sum += s * 0.45;
            weight_total += 0.45;
        }

        let mut inside_mismatch = false;
        if let Some(ref qi) = q_inside {
            let s = text_similarity(qi, &node_anc);
            if s < 0.70 {
                inside_mismatch = true;
            }
            weighted_sum += s * 0.28;
            weight_total += 0.28;
        }

        if weight_total <= 0.0 {
            continue;
        }

        let mut score = weighted_sum / weight_total;
        if inside_mismatch {
            score *= 0.60;
        }

        // Spatial proximity bonus/tie-breaker when `near` resolved to an anchor.
        if let Some((ax, ay)) = near_anchor {
            if !node.rect.is_empty() {
                let (cx, cy) = node.rect.center();
                let dx = (cx - ax) as f32;
                let dy = (cy - ay) as f32;
                let dist = (dx * dx + dy * dy).sqrt();
                let proximity = (-dist / 240.0).exp();
                score = (score * 0.78 + proximity * 0.22).min(1.0);
            } else {
                score *= 0.85;
            }
        }

        if !node.interactive {
            score *= 0.82;
        }
        if node.disabled {
            score *= 0.60;
        }

        if score >= INTENT_AMBIGUOUS_FLOOR {
            scored.push(IntentCandidate {
                node: node.clone(),
                score,
            });
        }
    }

    if scored.is_empty() {
        return IntentResolution::NotFound;
    }

    scored.sort_by(|a, b| {
        b.score
            .total_cmp(&a.score)
            .then_with(|| a.node.rect.y.cmp(&b.node.rect.y))
            .then_with(|| a.node.rect.x.cmp(&b.node.rect.x))
    });

    if let Some(idx) = query.index {
        if let Some(picked) = scored.get(idx).cloned()
            && picked.score >= 0.50
        {
            return IntentResolution::Resolved {
                candidate: picked,
                margin: 1.0,
            };
        }
        return IntentResolution::NotFound;
    }

    let top1 = &scored[0];
    let second_score = scored.get(1).map_or(0.0, |c| c.score);
    let margin = (top1.score - second_score).max(0.0);

    if top1.score >= INTENT_MIN_CONFIDENCE && (scored.len() == 1 || margin >= INTENT_MIN_MARGIN) {
        return IntentResolution::Resolved {
            candidate: top1.clone(),
            margin,
        };
    }

    let top_k: Vec<IntentCandidate> = scored
        .into_iter()
        .take(INTENT_MAX_AMBIGUOUS_CANDIDATES)
        .collect();
    let union_bbox = top_k
        .iter()
        .fold(ScreenRect::default(), |acc, c| acc.union(c.node.rect));
    IntentResolution::Ambiguous {
        candidates: top_k,
        union_bbox,
    }
}

/// Snaps a visual coordinate `(x, y)` cleanly onto an interactive `SemanticNode` if inside
/// or within `max_radius` DIPs, while preserving raw clicks on `<canvas>` / non-interactive areas.
pub fn magnetic_snap(
    nodes: &[SemanticNode],
    x: i32,
    y: i32,
    max_radius: i32,
) -> MagneticSnapResult {
    // Never hijack clicks that land directly inside a `<canvas>` drawing surface,
    // even when an interactive control sits within `max_radius` of the canvas edge.
    if nodes.iter().any(|n| {
        n.tag.eq_ignore_ascii_case("canvas") && !n.rect.is_empty() && n.rect.contains(x, y)
    }) {
        return MagneticSnapResult::RawPoint { x, y };
    }
    let radius = max_radius.max(0);
    let max_dist_sq = i64::from(radius) * i64::from(radius);

    // Collect interactive, enabled nodes with non-empty bounds within radius.
    let mut hits: Vec<(i64, u64, &SemanticNode)> = Vec::new();
    for node in nodes {
        if !node.interactive || node.disabled || node.rect.is_empty() {
            continue;
        }
        // Never hijack clicks over canvas/svg drawing surfaces.
        if node.tag.eq_ignore_ascii_case("canvas") {
            continue;
        }
        let dist_sq = node.rect.squared_distance_to_point(x, y);
        if dist_sq <= max_dist_sq {
            hits.push((dist_sq, node.rect.area(), node));
        }
    }

    if hits.is_empty() {
        return MagneticSnapResult::RawPoint { x, y };
    }

    // Prefer exact hit (dist_sq == 0) and smallest containing element (innermost button over container).
    hits.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));

    let (best_dist_sq, _, best_node) = hits[0];
    if best_dist_sq == 0 {
        return MagneticSnapResult::Snapped {
            node: best_node.clone(),
            target_x: x,
            target_y: y,
            distance_px: 0,
        };
    }

    // Check if a second nearby target is nearly equidistant (within 4px) -> fail closed.
    let best_dist = (best_dist_sq as f64).sqrt();
    let near_ties: Vec<SemanticNode> = hits
        .iter()
        .take(4)
        .filter(|(d_sq, _, _)| ((*d_sq as f64).sqrt() - best_dist) <= 4.0)
        .map(|(_, _, n)| (*n).clone())
        .collect();
    if near_ties.len() > 1 {
        let union_bbox = near_ties
            .iter()
            .fold(ScreenRect::default(), |acc, n| acc.union(n.rect));
        return MagneticSnapResult::Ambiguous {
            candidates: near_ties,
            union_bbox,
        };
    }

    // Snap into the interior of `best_node` (inset by 2px when large enough to avoid border misses).
    let (cx, cy) = best_node.rect.center();
    MagneticSnapResult::Snapped {
        node: best_node.clone(),
        target_x: cx,
        target_y: cy,
        distance_px: best_dist.round() as u32,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn node(
        ref_id: &str,
        role: &str,
        name: &str,
        rect: ScreenRect,
        ancestor_text: &str,
    ) -> SemanticNode {
        SemanticNode {
            ref_id: ref_id.into(),
            role: role.into(),
            tag: role.into(),
            name: name.into(),
            text: name.into(),
            selector: format!("#{ref_id}"),
            rect,
            interactive: true,
            disabled: false,
            ancestor_text: ancestor_text.into(),
        }
    }

    #[test]
    fn resolves_unique_intent_and_flags_ambiguous_duplicates() {
        let nodes = vec![
            node(
                "e1",
                "button",
                "Delete",
                ScreenRect::new(100, 100, 80, 32),
                "Row 1",
            ),
            node(
                "e2",
                "button",
                "Delete",
                ScreenRect::new(100, 160, 80, 32),
                "Row 2",
            ),
            node(
                "e3",
                "button",
                "Promote Now",
                ScreenRect::new(900, 120, 120, 36),
                "Deployment Alert",
            ),
        ];

        // Unique match resolves directly in 1 turn.
        let res = resolve_intent(
            &nodes,
            &IntentQuery {
                role: Some("button".into()),
                name: Some("Promote Now".into()),
                ..Default::default()
            },
        );
        match res {
            IntentResolution::Resolved { candidate, margin } => {
                assert_eq!(candidate.node.ref_id, "e3");
                assert!(margin >= INTENT_MIN_MARGIN);
            }
            other => panic!("expected Resolved, got {other:?}"),
        }

        // Duplicate "Delete" without `inside` or `index` MUST fail closed as Ambiguous.
        let amb = resolve_intent(
            &nodes,
            &IntentQuery {
                role: Some("button".into()),
                name: Some("Delete".into()),
                ..Default::default()
            },
        );
        match amb {
            IntentResolution::Ambiguous {
                candidates,
                union_bbox,
            } => {
                assert_eq!(candidates.len(), 2);
                assert_eq!(union_bbox, ScreenRect::new(100, 100, 80, 92));
            }
            other => panic!("expected Ambiguous, got {other:?}"),
        }

        // Disambiguating with `inside: "Row 2"` resolves cleanly to e2.
        let disamb = resolve_intent(
            &nodes,
            &IntentQuery {
                role: Some("button".into()),
                name: Some("Delete".into()),
                inside: Some("Row 2".into()),
                ..Default::default()
            },
        );
        match disamb {
            IntentResolution::Resolved { candidate, .. } => {
                assert_eq!(candidate.node.ref_id, "e2");
            }
            other => panic!("expected Resolved to e2, got {other:?}"),
        }

        // Numeric token disambiguation: "Assign #42" must not tie with "Assign #4" or "Assign #41".
        let table_nodes = vec![
            node(
                "a4",
                "button",
                "Assign #4",
                ScreenRect::new(0, 0, 80, 24),
                "",
            ),
            node(
                "a41",
                "button",
                "Assign #41",
                ScreenRect::new(0, 30, 80, 24),
                "",
            ),
            node(
                "a42",
                "button",
                "Assign #42",
                ScreenRect::new(0, 60, 80, 24),
                "",
            ),
            node(
                "a43",
                "button",
                "Assign #43",
                ScreenRect::new(0, 90, 80, 24),
                "",
            ),
        ];
        match resolve_intent(
            &table_nodes,
            &IntentQuery {
                role: Some("button".into()),
                name: Some("Assign #42".into()),
                ..Default::default()
            },
        ) {
            IntentResolution::Resolved { candidate, .. } => {
                assert_eq!(candidate.node.ref_id, "a42");
            }
            other => panic!("expected Resolved to a42, got {other:?}"),
        }
    }

    #[test]
    fn magnetic_snap_pulls_near_miss_but_preserves_canvas_and_ambiguity() {
        let nodes = vec![
            node(
                "save",
                "button",
                "Save",
                ScreenRect::new(100, 100, 80, 32),
                "",
            ),
            SemanticNode {
                ref_id: "board".into(),
                role: "img".into(),
                tag: "canvas".into(),
                name: "board".into(),
                text: String::new(),
                selector: "#board".into(),
                rect: ScreenRect::new(200, 100, 400, 300),
                interactive: true,
                disabled: false,
                ancestor_text: String::new(),
            },
        ];

        // 5px outside the right edge of Save button -> snaps to center (140, 116).
        match magnetic_snap(&nodes, 185, 116, DEFAULT_MAGNETIC_SNAP_RADIUS) {
            MagneticSnapResult::Snapped {
                node,
                target_x,
                target_y,
                distance_px,
            } => {
                assert_eq!(node.ref_id, "save");
                assert_eq!((target_x, target_y), (140, 116));
                assert!(distance_px <= 6);
            }
            other => panic!("expected snap to save button, got {other:?}"),
        }

        // Click on canvas stays raw point.
        assert_eq!(
            magnetic_snap(&nodes, 390, 255, DEFAULT_MAGNETIC_SNAP_RADIUS),
            MagneticSnapResult::RawPoint { x: 390, y: 255 }
        );
    }
}
