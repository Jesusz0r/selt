//! Native application `MenuGraph` command bus and deterministic fuzzy command resolver.
//!
//! macOS applications expose their entire structured menu hierarchy (`AXMenuBar`), including
//! keyboard shortcuts and enabled/checked states. Resolving and invoking commands directly
//! collapses 3–4 visual menu-navigation turns into a single ~15 ms background step.

use serde::{Deserialize, Serialize};

/// A single invocable command inside an application's native menu bar.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MenuCommand {
    /// Breadcrumb segments from top-level menu to leaf item, e.g. `["File", "Export", "PDF..."]`.
    pub path: Vec<String>,
    /// Leaf title without menu prefixes, e.g. `"PDF..."`.
    pub title: String,
    /// Optional human-readable shortcut, e.g. `"Cmd+Shift+E"`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shortcut: Option<String>,
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default)]
    pub checked: bool,
    /// Child-index path from `AXMenuBar` down to the target `AXMenuItem` for O(depth) re-lookup.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub ax_index_path: Vec<u16>,
}

const fn default_true() -> bool {
    true
}

impl MenuCommand {
    pub fn full_path(&self) -> String {
        if self.path.is_empty() {
            self.title.clone()
        } else {
            self.path.join(" > ")
        }
    }
}

/// Cached structured menu tree for one application (`bundle_id` or scope).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MenuGraph {
    pub app_scope: String,
    pub commands: Vec<MenuCommand>,
}

/// Semantic query targeting a native menu command.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MenuQuery {
    /// Target command title or path fragment, e.g. `"Export PDF"` or `"File > Export > PDF"`.
    pub command: String,
    /// Optional top-level or parent menu filter, e.g. `"File"` or `"Edit"`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub menu: Option<String>,
    /// Optional exact shortcut hint, e.g. `"Cmd+Shift+E"`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shortcut: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MenuCandidate {
    pub command: MenuCommand,
    pub score: f32,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum MenuResolution {
    Resolved {
        candidate: MenuCandidate,
        margin: f32,
    },
    Ambiguous {
        candidates: Vec<MenuCandidate>,
    },
    NotFound,
}

pub const MENU_MIN_CONFIDENCE: f32 = 0.62;
pub const MENU_MIN_MARGIN: f32 = 0.12;

fn tokenize(raw: &str) -> Vec<String> {
    raw.to_ascii_lowercase()
        .split(|c: char| !c.is_alphanumeric())
        .filter(|t| !t.is_empty())
        .map(str::to_string)
        .collect()
}

fn normalize_shortcut(raw: &str) -> String {
    let mut parts: Vec<String> = raw
        .to_ascii_lowercase()
        .split(['+', '-', ' '])
        .filter(|s| !s.is_empty())
        .map(|p| match p {
            "command" | "meta" | "super" | "⌘" => "cmd".to_string(),
            "option" | "⌥" => "alt".to_string(),
            "control" | "⌃" => "ctrl".to_string(),
            "⇧" => "shift".to_string(),
            other => other.to_string(),
        })
        .collect();
    if parts.len() > 1 {
        let key = parts.pop().unwrap_or_default();
        parts.sort();
        parts.push(key);
    }
    parts.join("+")
}

fn token_match_score(query_tokens: &[String], target_tokens: &[String]) -> f32 {
    if query_tokens.is_empty() || target_tokens.is_empty() {
        return 0.0;
    }
    if query_tokens == target_tokens {
        return 1.0;
    }
    let mut matched = 0.0f32;
    for qt in query_tokens {
        let is_num = qt.chars().all(|c| c.is_ascii_digit());
        if target_tokens.iter().any(|tt| tt == qt) {
            matched += 1.0;
        } else if !is_num
            && qt.len() >= 3
            && target_tokens
                .iter()
                .any(|tt| tt.starts_with(qt.as_str()) || qt.starts_with(tt.as_str()))
        {
            matched += 0.72;
        }
    }
    let recall = matched / (query_tokens.len() as f32);
    let precision = matched / (target_tokens.len() as f32);
    0.72 * recall + 0.28 * precision
}

impl MenuGraph {
    pub fn is_empty(&self) -> bool {
        self.commands.is_empty()
    }

    /// Formats a bounded, compact command-palette summary (`<= max_bytes`) for LLM discovery.
    pub fn compact_summary(&self, max_bytes: usize) -> String {
        let mut out = String::new();
        for cmd in &self.commands {
            if !cmd.enabled {
                continue;
            }
            let mut line = cmd.full_path();
            if let Some(ref sc) = cmd.shortcut
                && !sc.is_empty()
            {
                line.push_str(" [");
                line.push_str(sc);
                line.push(']');
            }
            if cmd.checked {
                line.push_str(" (checked)");
            }
            line.push('\n');
            if out.len().saturating_add(line.len()) > max_bytes {
                break;
            }
            out.push_str(&line);
        }
        out
    }
}

/// Resolves a `MenuQuery` against a cached `MenuGraph` with confidence-margin gating.
pub fn resolve_menu_command(graph: &MenuGraph, query: &MenuQuery) -> MenuResolution {
    let q_tokens = tokenize(&query.command);
    let menu_tokens = query.menu.as_deref().map(tokenize).unwrap_or_default();
    let q_shortcut = query
        .shortcut
        .as_deref()
        .map(normalize_shortcut)
        .filter(|s| !s.is_empty());

    if q_tokens.is_empty() && q_shortcut.is_none() {
        return MenuResolution::NotFound;
    }

    let mut scored: Vec<MenuCandidate> = Vec::new();
    for cmd in &graph.commands {
        if !cmd.enabled {
            continue;
        }
        let path_joined = cmd.full_path();
        let path_tokens = tokenize(&path_joined);
        let title_tokens = tokenize(&cmd.title);

        let mut score = 0.0f32;
        if let Some(ref want_sc) = q_shortcut
            && let Some(ref have_sc) = cmd.shortcut
            && normalize_shortcut(have_sc) == *want_sc
        {
            score = 0.98;
        }

        if !q_tokens.is_empty() {
            let title_score = token_match_score(&q_tokens, &title_tokens);
            let path_score = token_match_score(&q_tokens, &path_tokens);
            let text_score = title_score.max(path_score);
            score = score.max(text_score);
            // Bonus when leaf title matches exact trailing tokens (e.g. "Export PDF" -> "File > Export > Export PDF...").
            if title_score >= 0.95 {
                score = (score + 0.06).min(1.0);
            }
        }

        if !menu_tokens.is_empty() {
            let parent_path = if cmd.path.len() > 1 {
                cmd.path[..cmd.path.len() - 1].join(" ")
            } else {
                String::new()
            };
            let parent_tokens = tokenize(&parent_path);
            let m_score = token_match_score(&menu_tokens, &parent_tokens);
            if m_score >= 0.70 {
                score = (score + 0.08).min(1.0);
            } else {
                score *= 0.45;
            }
        }

        if score >= MENU_MIN_CONFIDENCE * 0.75 {
            scored.push(MenuCandidate {
                command: cmd.clone(),
                score,
            });
        }
    }

    scored.sort_by(|a, b| {
        b.score
            .partial_cmp(&a.score)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| a.command.path.len().cmp(&b.command.path.len()))
    });

    let Some(top) = scored.first().cloned() else {
        return MenuResolution::NotFound;
    };
    if top.score < MENU_MIN_CONFIDENCE {
        return MenuResolution::NotFound;
    }
    let second_score = scored.get(1).map_or(0.0, |c| c.score);
    let margin = top.score - second_score;
    if scored.len() > 1 && second_score >= MENU_MIN_CONFIDENCE && margin < MENU_MIN_MARGIN {
        return MenuResolution::Ambiguous {
            candidates: scored.into_iter().take(4).collect(),
        };
    }
    MenuResolution::Resolved {
        candidate: top,
        margin,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_graph() -> MenuGraph {
        MenuGraph {
            app_scope: "com.example.studio".into(),
            commands: vec![
                MenuCommand {
                    path: vec!["File".into(), "Export".into(), "Export as PDF...".into()],
                    title: "Export as PDF...".into(),
                    shortcut: Some("Cmd+Shift+E".into()),
                    enabled: true,
                    checked: false,
                    ax_index_path: vec![1, 4, 2],
                },
                MenuCommand {
                    path: vec!["File".into(), "Export".into(), "Export as PNG...".into()],
                    title: "Export as PNG...".into(),
                    shortcut: Some("Cmd+Shift+P".into()),
                    enabled: true,
                    checked: false,
                    ax_index_path: vec![1, 4, 3],
                },
                MenuCommand {
                    path: vec!["Edit".into(), "Find".into(), "Find in Files...".into()],
                    title: "Find in Files...".into(),
                    shortcut: Some("Cmd+Shift+F".into()),
                    enabled: true,
                    checked: false,
                    ax_index_path: vec![2, 6, 1],
                },
                MenuCommand {
                    path: vec!["View".into(), "Export Logs".into()],
                    title: "Export Logs".into(),
                    shortcut: None,
                    enabled: false,
                    checked: false,
                    ax_index_path: vec![3, 2],
                },
            ],
        }
    }

    #[test]
    fn resolves_nested_menu_command_and_shortcut_uniquely() {
        let g = sample_graph();
        let res = resolve_menu_command(
            &g,
            &MenuQuery {
                command: "Export PDF".into(),
                menu: Some("File".into()),
                shortcut: None,
            },
        );
        match res {
            MenuResolution::Resolved { candidate, .. } => {
                assert_eq!(candidate.command.title, "Export as PDF...");
                assert_eq!(candidate.command.ax_index_path, vec![1, 4, 2]);
            }
            other => panic!("expected Resolved, got {other:?}"),
        }

        // Shortcut normalization matches regardless of modifier order/casing.
        let by_sc = resolve_menu_command(
            &g,
            &MenuQuery {
                command: String::new(),
                menu: None,
                shortcut: Some("Shift+Command+F".into()),
            },
        );
        match by_sc {
            MenuResolution::Resolved { candidate, .. } => {
                assert_eq!(candidate.command.title, "Find in Files...");
            }
            other => panic!("expected Resolved by shortcut, got {other:?}"),
        }
    }

    #[test]
    fn flags_ambiguous_menu_command_and_ignores_disabled() {
        let g = sample_graph();
        let amb = resolve_menu_command(
            &g,
            &MenuQuery {
                command: "Export as".into(),
                menu: Some("File".into()),
                shortcut: None,
            },
        );
        assert!(matches!(amb, MenuResolution::Ambiguous { .. }));

        // Disabled command is never selected.
        let disabled = resolve_menu_command(
            &g,
            &MenuQuery {
                command: "Export Logs".into(),
                menu: Some("View".into()),
                shortcut: None,
            },
        );
        assert!(matches!(disabled, MenuResolution::NotFound));
    }
}
