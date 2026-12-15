//! TUI operational helpers for `/mcp` configuration, inventory inspection,
//! and OAuth token vault paths.

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use crate::auth::AuthStore;
use crate::mcp::command::{McpSlash, format_mcp_presets, format_mcp_status, parse_mcp_slash};
use crate::mcp::config::{
    McpConfigEdit, McpInventoryEntry, McpTransportKind, allow_loopback_mcp, apply_mcp_config_edit,
    find_mcp_preset, inspect_mcp_config, read_mcp_config_file, write_mcp_config_file,
};
use crate::mcp::oauth::{mcp_oauth_resource_urls, remove_mcp_oauth_token};
use crate::tui::commands::SlashOutcome;
use crate::tui::state::TuiApp;

pub fn mcp_config_file_for(auth_store: &AuthStore) -> PathBuf {
    auth_store
        .path()
        .parent()
        .map(|p| p.join("mcp.json"))
        .unwrap_or_else(|| PathBuf::from("mcp.json"))
}

pub fn mcp_auth_file_for(auth_store: &AuthStore) -> PathBuf {
    auth_store
        .path()
        .parent()
        .map(|p| p.join("mcp-auth.json"))
        .unwrap_or_else(|| PathBuf::from("mcp-auth.json"))
}

pub fn inspect_effective_mcp_entries(
    user_mcp_file: &Path,
    auth_file: &Path,
    project_root: &Path,
) -> Result<Vec<McpInventoryEntry>, String> {
    let allow_loopback = allow_loopback_mcp();
    let oauth_urls = mcp_oauth_resource_urls(auth_file);
    let (user_val, _) = read_mcp_config_file(user_mcp_file)?;
    let mut entries = inspect_mcp_config(&user_val, &oauth_urls, allow_loopback);
    let mut seen: BTreeSet<String> = entries.iter().map(|e| e.name.clone()).collect();
    if let Ok((proj_val, false)) = read_mcp_config_file(&project_root.join(".mcp.json")) {
        for entry in inspect_mcp_config(&proj_val, &oauth_urls, allow_loopback) {
            if seen.insert(entry.name.clone()) {
                entries.push(entry);
            }
        }
    }
    Ok(entries)
}

pub fn execute_mcp_command(
    app: &mut TuiApp,
    raw: &str,
    auth_store: &AuthStore,
    project_root: &Path,
) -> SlashOutcome {
    let parsed = match parse_mcp_slash(raw) {
        Ok(p) => p,
        Err(err) => {
            app.push_system(err, true);
            return SlashOutcome::Handled;
        }
    };
    let user_file = mcp_config_file_for(auth_store);
    let auth_file = mcp_auth_file_for(auth_store);
    let allow_loopback = allow_loopback_mcp();

    match parsed {
        McpSlash::List => {
            match inspect_effective_mcp_entries(&user_file, &auth_file, project_root) {
                Ok(entries) => {
                    let live = (!app.mcp_reports.is_empty()).then_some(app.mcp_reports.as_slice());
                    app.push_system(format_mcp_status(&entries, live), false);
                }
                Err(e) => app.push_system(format!("({e})"), true),
            }
        }
        McpSlash::Presets => {
            match inspect_effective_mcp_entries(&user_file, &auth_file, project_root) {
                Ok(entries) => app.push_system(format_mcp_presets(&entries), false),
                Err(e) => app.push_system(format!("({e})"), true),
            }
        }
        McpSlash::Reconnect => {
            if app.busy {
                app.push_system("(engine busy)", true);
                return SlashOutcome::Handled;
            }
            if app.plan_mode {
                app.push_system(
                    "(MCP actions are disabled in a read-only /plan session)",
                    true,
                );
                return SlashOutcome::Handled;
            }
            return SlashOutcome::McpReconnect;
        }
        McpSlash::Auth { name } => {
            if app.busy {
                app.push_system("(engine busy)", true);
                return SlashOutcome::Handled;
            }
            if app.plan_mode {
                app.push_system(
                    "(MCP actions are disabled in a read-only /plan session)",
                    true,
                );
                return SlashOutcome::Handled;
            }
            match inspect_effective_mcp_entries(&user_file, &auth_file, project_root) {
                Ok(entries) => {
                    let Some(entry) = entries.into_iter().find(|e| e.name == name) else {
                        app.push_system(format!("(unknown MCP server: {name})"), true);
                        return SlashOutcome::Handled;
                    };
                    if let Some(url) = entry.url {
                        return SlashOutcome::McpAuth { name, url };
                    }
                    let kind = match entry.transport {
                        McpTransportKind::Stdio => "stdio",
                        McpTransportKind::Http => "http",
                        McpTransportKind::Invalid => "invalid",
                    };
                    app.push_system(
                        format!("(MCP OAuth requires an HTTP server; '{name}' is {kind})"),
                        true,
                    );
                }
                Err(e) => app.push_system(format!("({e})"), true),
            }
        }
        McpSlash::Logout { name } => {
            if app.busy {
                app.push_system("(engine busy)", true);
                return SlashOutcome::Handled;
            }
            if app.plan_mode {
                app.push_system(
                    "(MCP actions are disabled in a read-only /plan session)",
                    true,
                );
                return SlashOutcome::Handled;
            }
            let direct_url =
                (name.starts_with("https://") || name.starts_with("http://")).then(|| name.clone());
            let resolved_url = if let Some(u) = direct_url {
                Ok(Some(u))
            } else {
                inspect_effective_mcp_entries(&user_file, &auth_file, project_root).map(|entries| {
                    entries
                        .into_iter()
                        .find(|e| e.name == name)
                        .and_then(|e| e.url)
                })
            };
            match resolved_url {
                Ok(Some(url)) => match remove_mcp_oauth_token(&auth_file, &url) {
                    Ok(true) => {
                        app.push_system(format!("Removed OAuth token for '{name}'."), false);
                    }
                    Ok(false) => {
                        app.push_system(format!("No stored OAuth token for '{name}'."), false);
                    }
                    Err(e) => app.push_system(format!("({e})"), true),
                },
                Ok(None) => {
                    app.push_system(format!("(unknown HTTP MCP server: {name})"), true);
                }
                Err(e) => app.push_system(format!("({e})"), true),
            }
        }
        McpSlash::AddPreset { preset_id, token } => {
            if app.busy {
                app.push_system("(engine busy)", true);
                return SlashOutcome::Handled;
            }
            if app.plan_mode {
                app.push_system(
                    "(MCP actions are disabled in a read-only /plan session)",
                    true,
                );
                return SlashOutcome::Handled;
            }
            let Some(preset) = find_mcp_preset(&preset_id) else {
                app.push_system(format!("(unknown MCP preset: {preset_id})"), true);
                return SlashOutcome::Handled;
            };
            let mut headers = BTreeMap::new();
            if let Some(t) = token {
                headers.insert("Authorization".into(), format!("Bearer {t}"));
            }
            let edit = McpConfigEdit::AddHttp {
                name: preset.id.to_string(),
                url: preset.url.to_string(),
                headers,
            };
            match apply_mcp_config_file_edit(&user_file, &edit, allow_loopback) {
                Ok(()) => {
                    app.push_system(format!("Added MCP preset '{}'.", preset.id), false);
                    return SlashOutcome::McpReconnect;
                }
                Err(e) => app.push_system(format!("({e})"), true),
            }
        }
        McpSlash::Edit(edit) => {
            if app.busy {
                app.push_system("(engine busy)", true);
                return SlashOutcome::Handled;
            }
            if app.plan_mode {
                app.push_system(
                    "(MCP actions are disabled in a read-only /plan session)",
                    true,
                );
                return SlashOutcome::Handled;
            }
            match apply_mcp_config_file_edit(&user_file, &edit, allow_loopback) {
                Ok(()) => {
                    app.push_system("(updated MCP configuration)", false);
                    return SlashOutcome::McpReconnect;
                }
                Err(e) => app.push_system(format!("({e})"), true),
            }
        }
    }
    SlashOutcome::Handled
}

fn apply_mcp_config_file_edit(
    user_file: &Path,
    edit: &McpConfigEdit,
    allow_loopback: bool,
) -> Result<(), String> {
    let (current, _) = read_mcp_config_file(user_file)?;
    let updated = apply_mcp_config_edit(&current, edit, allow_loopback)?;
    write_mcp_config_file(user_file, &updated)
}
