//! Inline TUI sub-picker row builders (`/effort `, `/permissions `, `/skills `, `/mcp `)
//! and multi-word filtering.

use std::collections::BTreeMap;

use crate::catalog::{ModelInfo, catalog_effort_levels, find_catalog_model};
use crate::mcp::config::MCP_CATALOG;
use crate::models::{ALL_EFFORT_LEVELS, EffortLevel, supported_effort_levels};
use crate::providers::{ProviderId, provider_protocol};
use crate::skills::SkillIndexSkill;
use crate::tui::state::SlashPickerItem;

pub fn effort_picker_rows(
    provider: Option<ProviderId>,
    model: &str,
    catalogs: &BTreeMap<ProviderId, Vec<ModelInfo>>,
) -> Vec<SlashPickerItem> {
    let levels = match provider {
        Some(p) => {
            let endpoints: Vec<&str> = catalogs
                .get(&p)
                .and_then(|list| find_catalog_model(list, model))
                .map(|m| m.supported_endpoints.iter().map(String::as_str).collect())
                .unwrap_or_default();
            let proto = provider_protocol(
                p,
                model,
                (!endpoints.is_empty()).then_some(endpoints.as_slice()),
            );
            let cat = catalog_effort_levels(p, model, catalogs);
            let supp = supported_effort_levels(p, model, proto, cat.as_deref());
            if supp.is_empty() {
                return Vec::new();
            }
            supp
        }
        None => ALL_EFFORT_LEVELS.to_vec(),
    };
    levels
        .into_iter()
        .map(|lvl| {
            let s = lvl.as_str();
            let hint = match lvl {
                EffortLevel::Off => "disable reasoning",
                EffortLevel::Minimal => "use minimal reasoning effort",
                EffortLevel::Low => "use low reasoning effort",
                EffortLevel::Medium => "use medium reasoning effort",
                EffortLevel::High => "use high reasoning effort",
                EffortLevel::XHigh => "use extra-high reasoning effort",
                EffortLevel::Max => "use maximum reasoning effort",
            };
            SlashPickerItem {
                name: s.to_string(),
                description: hint.to_string(),
                submit: format!("/effort {s}"),
            }
        })
        .collect()
}

pub fn permission_picker_rows() -> Vec<SlashPickerItem> {
    vec![
        SlashPickerItem {
            name: "Always ask".into(),
            description: "ask before bash, MCP writes, and sensitive files".into(),
            submit: "/permissions ask".into(),
        },
        SlashPickerItem {
            name: "Ask on dangerous requests".into(),
            description: "ask before recognized destructive commands".into(),
            submit: "/permissions dangerous".into(),
        },
        SlashPickerItem {
            name: "Always approve".into(),
            description: "run commands without asking this terminal".into(),
            submit: "/permissions always".into(),
        },
        SlashPickerItem {
            name: "Reset saved project rules".into(),
            description: "clear allowed bash prefixes, MCP tools, and preview origins".into(),
            submit: "/permissions reset".into(),
        },
    ]
}

pub fn skill_picker_rows(skills: &[SkillIndexSkill]) -> Vec<SlashPickerItem> {
    skills
        .iter()
        .filter(|s| !s.name.trim().is_empty())
        .map(|s| SlashPickerItem {
            name: s.name.clone(),
            description: s.description.clone(),
            submit: format!("/skills {}", s.name.trim()),
        })
        .collect()
}

pub fn mcp_picker_rows() -> Vec<SlashPickerItem> {
    let mut rows = vec![
        SlashPickerItem {
            name: "presets".into(),
            description: "list built-in dev MCP presets".into(),
            submit: "/mcp presets".into(),
        },
        SlashPickerItem {
            name: "reconnect".into(),
            description: "connect or refresh all configured MCP servers".into(),
            submit: "/mcp reconnect".into(),
        },
    ];
    for p in MCP_CATALOG {
        rows.push(SlashPickerItem {
            name: format!("add {}", p.id),
            description: p.description.into(),
            submit: format!("/mcp add {}", p.id),
        });
    }
    rows
}

pub fn filter_picker_items(rows: &[SlashPickerItem], query: &str) -> Vec<SlashPickerItem> {
    if query.is_empty() {
        return rows.to_vec();
    }
    let words: Vec<String> = query
        .split_whitespace()
        .map(str::to_ascii_lowercase)
        .collect();
    rows.iter()
        .filter(|row| {
            let hay =
                format!("{} {} {}", row.name, row.submit, row.description).to_ascii_lowercase();
            words.iter().all(|w| hay.contains(w))
        })
        .cloned()
        .collect()
}
