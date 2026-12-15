//! Inline TUI sub-picker row builders (`/effort `, `/permissions `, `/skills `, `/mcp `)
//! and multi-word filtering.

use std::collections::BTreeMap;

use crate::catalog::{
    CatalogModel, ModelInfo, catalog_effort_levels, filter_catalog_models, find_catalog_model,
};
use crate::mcp::config::MCP_CATALOG;
use crate::models::{ALL_EFFORT_LEVELS, EffortLevel, supported_effort_levels};
use crate::providers::{ProviderId, provider_protocol};
use crate::skills::SkillIndexSkill;
use crate::tui::auth_flow::login_picker_items;
use crate::tui::commands::filter_slash_commands;
use crate::tui::state::{SlashPickerItem, TuiAction, TuiApp};
use crate::tui::term::TuiKey;
use crate::tui::text::{file_mention_at, list_tagged_files};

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

pub fn catalog_model_rows(
    provider: Option<ProviderId>,
    active_model: &str,
    models: Vec<CatalogModel>,
) -> Vec<SlashPickerItem> {
    let active = provider.map(|p| format!("{}/{active_model}", p.as_str()));
    models
        .into_iter()
        .map(|m| {
            let full = format!("{}/{}", m.provider.as_str(), m.id);
            let base = match m.name {
                Some(name) if name != m.id => name,
                _ => m.provider.as_str().to_string(),
            };
            let description = if active.as_deref() == Some(full.as_str()) {
                format!("{base} (active)")
            } else {
                base
            };
            SlashPickerItem {
                submit: format!("/model {full}"),
                name: full,
                description,
            }
        })
        .collect()
}

pub fn matching_picker_items(app: &TuiApp) -> Vec<SlashPickerItem> {
    if app.secret_prompt_for.is_some() || app.choice.is_some() || app.picker_suppressed {
        return Vec::new();
    }
    if let Some((at_idx, query)) = file_mention_at(&app.composer, app.cursor_chars) {
        let prefix = app.composer.chars().take(at_idx).collect::<String>();
        let suffix = app
            .composer
            .chars()
            .skip(app.cursor_chars)
            .collect::<String>();
        return list_tagged_files(&app.cwd, &query, 12)
            .into_iter()
            .map(|rel| SlashPickerItem {
                name: format!("@{rel}"),
                description: "file".to_string(),
                submit: format!("{prefix}@{rel} {suffix}"),
            })
            .collect();
    }
    let trimmed = app.composer.trim_start();
    if !trimmed.starts_with('/') {
        return Vec::new();
    }
    let model_query = if trimmed == "/model" || trimmed == "/models" {
        Some("")
    } else if let Some(after) = trimmed.strip_prefix("/models ") {
        let rest = after.trim();
        let first = rest.split_whitespace().next().unwrap_or("");
        if matches!(first, "refresh" | "reload") {
            return Vec::new();
        }
        Some(rest)
    } else {
        trimmed.strip_prefix("/model ").map(str::trim)
    };
    if let Some(rest) = model_query {
        let catalog = app.all_catalog_models();
        if !catalog.is_empty() {
            let models = if rest.is_empty() {
                catalog
            } else {
                filter_catalog_models(&catalog, rest)
            };
            return catalog_model_rows(app.provider, &app.model, models);
        }
    }
    if trimmed == "/login" {
        return login_picker_items("/login");
    }
    if let Some(after) = trimmed
        .strip_prefix("/login ")
        .or_else(|| trimmed.strip_prefix("/logout "))
    {
        let head = if trimmed.starts_with("/login ") {
            "/login"
        } else {
            "/logout"
        };
        return filter_picker_items(&login_picker_items(head), after.trim());
    }
    if let Some(after) = trimmed.strip_prefix("/effort ") {
        return filter_picker_items(&app.effort_picker_rows(), after.trim());
    }
    if let Some(after) = trimmed.strip_prefix("/permissions ") {
        return filter_picker_items(&permission_picker_rows(), after.trim());
    }
    if let Some(after) = trimmed.strip_prefix("/skills ") {
        return filter_picker_items(&skill_picker_rows(&app.skills), after.trim());
    }
    if let Some(after) = trimmed.strip_prefix("/mcp ") {
        return filter_picker_items(&mcp_picker_rows(), after.trim());
    }
    filter_slash_commands(&app.composer)
        .into_iter()
        .map(|c| SlashPickerItem {
            name: c.name.to_string(),
            description: c.description.to_string(),
            submit: c.name.to_string(),
        })
        .collect()
}

pub fn handle_choice_key(app: &mut TuiApp, key: TuiKey) -> TuiAction {
    let Some(choice) = app.choice.as_mut() else {
        return TuiAction::None;
    };
    match key {
        TuiKey::Up => {
            choice.selected = if choice.selected == 0 {
                choice.items.len().saturating_sub(1)
            } else {
                choice.selected - 1
            };
            TuiAction::None
        }
        TuiKey::Down => {
            if !choice.items.is_empty() {
                choice.selected = (choice.selected + 1) % choice.items.len();
            }
            TuiAction::None
        }
        TuiKey::Esc => {
            let taken = app.choice.take().unwrap();
            app.restore_choice_draft();
            TuiAction::CancelChoice { kind: taken.kind }
        }
        TuiKey::Enter => {
            let taken = app.choice.take().unwrap();
            app.restore_choice_draft();
            let value = taken
                .items
                .get(taken.selected)
                .map(|i| i.value.clone())
                .unwrap_or_default();
            TuiAction::SelectChoice {
                kind: taken.kind,
                value,
            }
        }
        _ => TuiAction::None,
    }
}
