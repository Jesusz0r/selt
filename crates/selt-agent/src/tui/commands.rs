//! Canonical slash commands (`/help`, `/login`, `/logout`, `/models`, `/model`,
//! `/effort`, `/permissions`, `/skills`, `/plan`, `/compact`, `/clear`, `/doctor`, `/quit`).

use std::collections::BTreeMap;
use std::path::Path;

use selt_shared::permissions::AgentPermissionMode;
use serde_json::json;

use crate::auth::{ANTHROPIC_SUBSCRIPTION_LOGIN_REMOVED, AuthStore, StoredCredential};
use crate::models::{ALL_EFFORT_LEVELS, EffortLevel, clamp_effort, supported_effort_levels};
use crate::providers::{ProviderId, SUPPORTED_PROVIDERS, provider_definition, provider_protocol};
use crate::session::SessionBundle;
use crate::tui::state::{ChoiceItem, ChoiceKind, ChoiceOverlay, TuiApp};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SlashCommand {
    pub name: &'static str,
    pub description: &'static str,
}

pub const SLASH_COMMANDS: &[SlashCommand] = &[
    SlashCommand {
        name: "/help",
        description: "List available slash commands and keys",
    },
    SlashCommand {
        name: "/login",
        description: "Configure provider API key ([provider] [key|oauth])",
    },
    SlashCommand {
        name: "/logout",
        description: "Remove stored provider credentials",
    },
    SlashCommand {
        name: "/models",
        description: "List default/available provider models",
    },
    SlashCommand {
        name: "/model",
        description: "Switch active model (<id> or <provider>/<id>)",
    },
    SlashCommand {
        name: "/effort",
        description: "Set reasoning effort (off|minimal|low|medium|high|xhigh|max)",
    },
    SlashCommand {
        name: "/permissions",
        description: "Pick bash approval policy (ask|dangerous|always)",
    },
    SlashCommand {
        name: "/skills",
        description: "List discovered skills or load <name>",
    },
    SlashCommand {
        name: "/plan",
        description: "Toggle read-only /plan execution gate",
    },
    SlashCommand {
        name: "/compact",
        description: "Request conversation context compaction",
    },
    SlashCommand {
        name: "/clear",
        description: "Archive current session bundle and reset history",
    },
    SlashCommand {
        name: "/doctor",
        description: "Show frozen front-matter & skill diagnostics",
    },
    SlashCommand {
        name: "/quit",
        description: "Exit selt-agent TUI",
    },
];

pub fn filter_slash_commands(input: &str) -> Vec<&'static SlashCommand> {
    let trimmed = input.trim_start();
    if !trimmed.starts_with('/') || trimmed.contains(' ') {
        return Vec::new();
    }
    let needle = trimmed.to_ascii_lowercase();
    SLASH_COMMANDS
        .iter()
        .filter(|c| c.name.starts_with(&needle))
        .collect()
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SlashOutcome {
    Handled,
    Quit,
    StartSkillPrompt(String),
    CompactNow,
    ClearSession,
}

/// Execute one submitted slash command against `app`, `auth_store`, and `bundle`.
pub fn execute_slash_command(
    app: &mut TuiApp,
    raw: &str,
    auth_store: &AuthStore,
    bundle: &SessionBundle,
    project_root: &Path,
) -> SlashOutcome {
    let parts: Vec<&str> = raw.split_whitespace().collect();
    let cmd = parts.first().copied().unwrap_or("");
    let args = &parts[1..];

    match cmd {
        "/help" => {
            let mut lines = vec!["Available slash commands:".to_string()];
            for c in SLASH_COMMANDS {
                lines.push(format!("  {:<14} {}", c.name, c.description));
            }
            lines.push("Keys: Ctrl+H toggle thinking · Enter fold/submit · Tab complete · PgUp/PgDn scroll".to_string());
            app.push_system(lines.join("\n"), false);
            SlashOutcome::Handled
        }
        "/quit" | "/exit" => SlashOutcome::Quit,
        "/doctor" => {
            let d = &app.diagnostics;
            app.push_system(
                format!(
                    "doctor ({}):\n  user_instructions: {}\n  project_instructions: {}\n  skills_discovered: {} (omitted: {}, scan_capped: {})",
                    project_root.display(),
                    d.user_instructions.as_str(),
                    d.project_instructions.as_str(),
                    d.skills_discovered,
                    d.skills_omitted,
                    d.scan_capped
                ),
                false,
            );
            SlashOutcome::Handled
        }
        "/effort" => {
            let Some(raw_lvl) = args.first().copied() else {
                let avail: Vec<&str> = match app.provider {
                    Some(p) => {
                        let proto = provider_protocol(p, &app.model, None);
                        let supp = supported_effort_levels(p, &app.model, proto, None);
                        if supp.is_empty() {
                            vec!["provider-default"]
                        } else {
                            supp.iter().map(|e| e.as_str()).collect()
                        }
                    }
                    None => ALL_EFFORT_LEVELS.iter().map(|e| e.as_str()).collect(),
                };
                app.push_system(
                    format!(
                        "Current effort: {} (supported: {})",
                        app.effort.as_str(),
                        avail.join(", ")
                    ),
                    false,
                );
                return SlashOutcome::Handled;
            };
            let Some(req) = EffortLevel::parse(raw_lvl) else {
                app.push_system(
                    "Invalid effort. Valid levels: off, minimal, low, medium, high, xhigh, max.",
                    true,
                );
                return SlashOutcome::Handled;
            };
            if let Some(p) = app.provider {
                let proto = provider_protocol(p, &app.model, None);
                let supp = supported_effort_levels(p, &app.model, proto, None);
                let (clamped, ctrl) = clamp_effort(req, &supp);
                app.effort = clamped;
                app.push_system(
                    format!("Effort set to {} ({:?}).", app.effort.as_str(), ctrl),
                    false,
                );
            } else {
                app.effort = req;
                app.push_system(format!("Effort set to {}.", app.effort.as_str()), false);
            }
            SlashOutcome::Handled
        }
        "/permissions" => {
            if let Some(arg) = args.first().copied() {
                let next = match arg.to_ascii_lowercase().as_str() {
                    "ask" | "always-ask" => Some(AgentPermissionMode::Ask),
                    "dangerous" => Some(AgentPermissionMode::Dangerous),
                    "always" | "all" => Some(AgentPermissionMode::Always),
                    _ => None,
                };
                match next {
                    Some(mode) => {
                        app.permission_mode = mode;
                        app.push_system(format!("Permission policy: {mode:?}."), false);
                    }
                    None => app.push_system("Usage: /permissions [ask|dangerous|always]", true),
                }
                return SlashOutcome::Handled;
            }
            app.choice = Some(ChoiceOverlay {
                kind: ChoiceKind::Permissions,
                prompt: "Select bash approval policy:".to_string(),
                items: vec![
                    ChoiceItem {
                        label: "Always ask".into(),
                        value: "ask".into(),
                        description: "Prompt before every bash command (unless allow-listed)"
                            .into(),
                    },
                    ChoiceItem {
                        label: "Ask on dangerous requests".into(),
                        value: "dangerous".into(),
                        description: "Allow safe checks; prompt on destructive/privileged commands"
                            .into(),
                    },
                    ChoiceItem {
                        label: "Always approve".into(),
                        value: "always".into(),
                        description: "Approve bash commands automatically without prompting".into(),
                    },
                ],
                selected: match app.permission_mode {
                    AgentPermissionMode::Ask => 0,
                    AgentPermissionMode::Dangerous => 1,
                    AgentPermissionMode::Always => 2,
                },
            });
            SlashOutcome::Handled
        }
        "/login" => {
            // Support `/login <provider> [key|oauth]` or `/login key <provider>`, else open picker.
            let target = args.iter().find_map(|tok| ProviderId::from_id(tok));
            if let Some(pid) = target {
                if pid == ProviderId::Anthropic && args.contains(&"oauth") {
                    app.push_system(ANTHROPIC_SUBSCRIPTION_LOGIN_REMOVED, true);
                    return SlashOutcome::Handled;
                }
                app.secret_prompt_for = Some(pid);
                app.push_system(
                    format!(
                        "Enter API key for {} (hidden as ********, Esc to cancel):",
                        pid.as_str()
                    ),
                    false,
                );
            } else {
                app.choice = Some(ChoiceOverlay {
                    kind: ChoiceKind::LoginProvider,
                    prompt: "Select provider to configure:".to_string(),
                    items: SUPPORTED_PROVIDERS
                        .iter()
                        .map(|p| ChoiceItem {
                            label: p.as_str().to_string(),
                            value: p.as_str().to_string(),
                            description: format!(
                                "Default: {}",
                                provider_definition(*p).default_models.main
                            ),
                        })
                        .collect(),
                    selected: 0,
                });
            }
            SlashOutcome::Handled
        }
        "/logout" => {
            let pid = args
                .first()
                .and_then(|s| ProviderId::from_id(s))
                .or(app.provider);
            let Some(target) = pid else {
                app.push_system("Usage: /logout <provider>", true);
                return SlashOutcome::Handled;
            };
            match auth_store.modify_provider(target, false, |_| None) {
                Ok(_) => {
                    if app.provider == Some(target) {
                        app.provider = None;
                    }
                    app.push_system(
                        format!("Removed stored credentials for {}.", target.as_str()),
                        false,
                    );
                }
                Err(e) => app.push_system(format!("Logout failed: {e}"), true),
            }
            SlashOutcome::Handled
        }
        "/models" => {
            let mut lines = vec!["Configured provider defaults:".to_string()];
            for p in SUPPORTED_PROVIDERS {
                let def = provider_definition(p);
                lines.push(format!(
                    "  {:<15} main={} (summary={})",
                    p.as_str(),
                    def.default_models.main,
                    def.default_models.summary
                ));
            }
            app.push_system(lines.join("\n"), false);
            SlashOutcome::Handled
        }
        "/model" => {
            let Some(raw_model) = args.first().copied() else {
                app.push_system(format!("Active model: {}", app.model), false);
                return SlashOutcome::Handled;
            };
            if let Some((prov_str, model_id)) = raw_model.split_once('/')
                && let Some(pid) = ProviderId::from_id(prov_str)
            {
                app.provider = Some(pid);
                app.model = model_id.to_string();
            } else {
                app.model = raw_model.to_string();
            }
            app.push_system(format!("Switched model to {}.", app.model), false);
            SlashOutcome::Handled
        }
        "/skills" => {
            if let Some(name) = args.first().copied() {
                if let Some(skill) = app.skills.iter().find(|s| s.name == name) {
                    return SlashOutcome::StartSkillPrompt(format!(
                        "Read {} with read_file and apply it.",
                        skill.abs_path.display()
                    ));
                }
                app.push_system(format!("Unknown skill '{name}'."), true);
                return SlashOutcome::Handled;
            }
            if app.skills.is_empty() {
                app.push_system(
                    "No skills discovered in ~/.agents/skills or <cwd>/.agents/skills.",
                    false,
                );
            } else {
                let lines: Vec<String> = app
                    .skills
                    .iter()
                    .map(|s| format!("  {:<22} {}", s.name, s.abs_path.display()))
                    .collect();
                app.push_system(format!("Discovered skills:\n{}", lines.join("\n")), false);
            }
            SlashOutcome::Handled
        }
        "/plan" => {
            app.plan_mode = !app.plan_mode;
            app.push_system(
                if app.plan_mode {
                    "/plan mode enabled (read-only tool gate active)."
                } else {
                    "/plan mode disabled."
                },
                false,
            );
            SlashOutcome::Handled
        }
        "/compact" => SlashOutcome::CompactNow,
        "/clear" => {
            let stamp = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_millis() as u64)
                .unwrap_or(0);
            match bundle.archive_current(stamp) {
                Ok(_) => {
                    app.entries.clear();
                    app.tokens_in = 0;
                    app.tokens_out = 0;
                    app.cache_share = None;
                    app.push_system("Archived session bundle and cleared conversation.", false);
                    SlashOutcome::ClearSession
                }
                Err(e) => {
                    app.push_system(format!("Failed to archive session: {e}"), true);
                    SlashOutcome::Handled
                }
            }
        }
        other => {
            app.push_system(
                format!("Unknown slash command '{other}'. Type /help for commands."),
                true,
            );
            SlashOutcome::Handled
        }
    }
}

/// Apply an inline choice selection from `app.choice` and optionally store secret prompt state.
pub fn apply_choice_selection(
    app: &mut TuiApp,
    kind: ChoiceKind,
    value: &str,
) -> Option<json_marker::ChoiceEffect> {
    match kind {
        ChoiceKind::Permissions => {
            app.permission_mode = match value {
                "dangerous" => AgentPermissionMode::Dangerous,
                "always" => AgentPermissionMode::Always,
                _ => AgentPermissionMode::Ask,
            };
            app.push_system(
                format!("Permission policy: {:?}.", app.permission_mode),
                false,
            );
            None
        }
        ChoiceKind::LoginProvider => {
            if let Some(pid) = ProviderId::from_id(value) {
                app.secret_prompt_for = Some(pid);
                app.push_system(
                    format!(
                        "Enter API key for {} (hidden as ********, Esc to cancel):",
                        pid.as_str()
                    ),
                    false,
                );
            }
            None
        }
        ChoiceKind::BashApproval { request_id, .. } => {
            Some(json_marker::ChoiceEffect::BashApproval {
                request_id,
                approved: value == "approve",
            })
        }
    }
}

pub fn save_api_key_credential(
    auth_store: &AuthStore,
    provider: ProviderId,
    secret: &str,
) -> Result<(), String> {
    let trimmed = secret.trim();
    if trimmed.is_empty() {
        return Err("API key cannot be empty".to_string());
    }
    let _ = json!({}); // Keep serde_json explicitly exercised cleanly.
    auth_store.modify_provider(provider, false, |_| {
        Some(StoredCredential::ApiKey {
            key: trimmed.to_string(),
            extra: BTreeMap::new(),
        })
    })?;
    Ok(())
}

pub mod json_marker {
    #[derive(Debug, Clone, PartialEq, Eq)]
    pub enum ChoiceEffect {
        BashApproval { request_id: String, approved: bool },
    }
}
