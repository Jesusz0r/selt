//! Canonical slash commands (`/help`, `/login`, `/logout`, `/models`, `/model`,
//! `/effort`, `/permissions`, `/skills`, `/plan`, `/compact`, `/clear`, `/new`,
//! `/resume`, `/mcp`, `/doctor`, `/quit`) and `!<cmd>` bang parsing.

use std::collections::BTreeMap;
use std::path::Path;

use selt_shared::permissions::AgentPermissionMode;
use selt_shared::session_meta::{
    SessionMeta, clear_session_meta, normalize_session_name, read_session_meta, write_session_meta,
};
use serde_json::json;

use crate::auth::{AuthReadResult, AuthStore, StoredCredential};
use crate::catalog::{catalog_effort_levels, find_catalog_model};
use crate::models::{ALL_EFFORT_LEVELS, EffortLevel, clamp_effort, supported_effort_levels};
use crate::providers::{LoginMode, ProviderId, SUPPORTED_PROVIDERS, provider_protocol};
use crate::session::SessionBundle;
use crate::skills::SkillIndexSkill;
use crate::tui::auth_flow::{ParsedAuthCmd, login_picker_items, parse_auth_command, run_logout};
use crate::tui::mcp_ops::execute_mcp_command;
pub use crate::tui::ops::{apply_list_models, apply_model_switch};
use crate::tui::ops::{
    clear_project_permission_rules, format_doctor, format_permissions_status,
    load_project_permission_rules, persist_route_settings,
};
use crate::tui::state::{ChoiceItem, ChoiceKind, ChoiceOverlay, TuiApp};

pub const PLAN_BOARD_INSTRUCTION: &str = "Write a Plan Board list. Do not implement. \
Use a heading `Plan:` or `## Plan`, then file-scoped task lines (`- [ ] …` with the files each task will touch) so Dispatch can send them to workers. \
Optional `@model provider/id` on a task picks that worker's model; omit it to inherit this session's model. \
If there is no work to plan, ask what to plan.";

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
        description: "model · list live models ([refresh] [query])",
    },
    SlashCommand {
        name: "/model",
        description: "model · show or switch (<provider>/<id>)",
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
        name: "/agents",
        description: "Inspect background subagents, commands, and child CLI sessions (Ctrl+O)",
    },
    SlashCommand {
        name: "/subagents",
        description: "Inspect background subagents, commands, and child sessions (alias for /agents)",
    },
    SlashCommand {
        name: "/memory",
        description: "Inspect or manage saved memories (/memory [show|delete|clear])",
    },
    SlashCommand {
        name: "/plan",
        description: "Toggle read-only /plan execution gate",
    },
    SlashCommand {
        name: "/rename",
        description: "Rename this session (/rename <name>)",
    },
    SlashCommand {
        name: "/copy",
        description: "Copy selection, last reply, or full transcript (/copy [last|all])",
    },
    SlashCommand {
        name: "/schedule",
        description: "Create or manage scheduled tasks (/schedule [in|at|every|daily|weekly|list])",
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
        name: "/new",
        description: "Start a fresh session (alias for /clear)",
    },
    SlashCommand {
        name: "/resume",
        description: "Replay stored session messages into an idle conversation",
    },
    SlashCommand {
        name: "/mcp",
        description: "Show configured MCP servers",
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

pub fn parse_bang_command(line: &str) -> Option<&str> {
    let trimmed = line.trim();
    let rest = trimmed.strip_prefix('!')?.trim();
    (!rest.is_empty()).then_some(rest)
}

pub fn plan_slash_submit(line: &str) -> Option<String> {
    let trimmed = line.trim();
    if trimmed == "/plan" {
        return Some(PLAN_BOARD_INSTRUCTION.to_string());
    }
    let rest = trimmed
        .strip_prefix("/plan")
        .filter(|r| r.starts_with(char::is_whitespace))?
        .trim();
    if rest.is_empty() {
        Some(PLAN_BOARD_INSTRUCTION.to_string())
    } else {
        Some(format!("{PLAN_BOARD_INSTRUCTION}\n\nRequest:\n{rest}"))
    }
}

pub fn skill_slash_submit(skill: &SkillIndexSkill, request: &str) -> String {
    let name = skill.name.replace(['\r', '\n'], " ");
    let abs = skill.abs_path.to_string_lossy().replace(['\r', '\n'], "");
    let instruction = format!(
        "Read the skill {} with read_file at the following path and follow it for this turn. Apply it within its scope.\n{abs}",
        name.trim()
    );
    let extra = request.trim();
    if extra.is_empty() {
        instruction
    } else {
        format!("{instruction}\n\nRequest:\n{extra}")
    }
}

fn find_matching_skill<'a>(
    skills: &'a [SkillIndexSkill],
    rest: &str,
) -> Option<(&'a SkillIndexSkill, String)> {
    let lower = rest.trim().to_ascii_lowercase();
    if lower.is_empty() {
        return None;
    }
    let mut best: Option<&SkillIndexSkill> = None;
    for skill in skills {
        let name = skill.name.trim();
        if name.is_empty() {
            continue;
        }
        let key = name.to_ascii_lowercase();
        if (lower == key || lower.starts_with(&format!("{key} ")))
            && best.is_none_or(|cur| name.len() > cur.name.trim().len())
        {
            best = Some(skill);
        }
    }
    let skill = best?;
    let tail = rest.trim()[skill.name.trim().len()..].trim().to_string();
    Some((skill, tail))
}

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
    StartOauthLogin {
        provider: ProviderId,
        mode: LoginMode,
    },
    LogoutProvider(ProviderId),
    ListModels {
        refresh: bool,
        query: String,
    },
    SwitchModel(String),
    McpReconnect,
    McpAuth {
        name: String,
        url: String,
    },
    CompactNow,
    ClearSession,
    ResumeSession,
    ResetPermissions,
    CopyClipboard(String),
    SessionTitleChanged {
        title: String,
        custom: bool,
    },
    OpenSubagentInspector,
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
            lines.push("  !<cmd>         Run a shell command and record output in session".into());
            lines.push("Keys: Ctrl+L model picker · Ctrl+P cycle model · Ctrl+O inspect subagents · Ctrl+R history search · Ctrl+Shift+H thinking · Enter fold/submit · Tab complete · PgUp/PgDn scroll · Ctrl+C cancel/quit".to_string());
            app.push_system(lines.join("\n"), false);
            SlashOutcome::Handled
        }
        "/quit" | "/exit" => SlashOutcome::Quit,
        "/rename" => {
            let rest = raw
                .trim()
                .strip_prefix("/rename")
                .map(str::trim)
                .unwrap_or("");
            if rest.is_empty() {
                if let Some(meta) = read_session_meta(bundle.bundle_dir()) {
                    app.session_title = Some(meta.name);
                    app.session_title_custom = meta.custom;
                }
                match app.session_title.as_deref() {
                    Some(name) => {
                        app.push_system(format!("(session name: \"{name}\")"), false);
                    }
                    None => {
                        app.push_system(
                            "(session has no name yet — use /rename <name>)".to_string(),
                            false,
                        );
                    }
                }
                return SlashOutcome::Handled;
            }
            let Some(name) = normalize_session_name(rest) else {
                app.push_system("(session name cannot be empty)".to_string(), true);
                return SlashOutcome::Handled;
            };
            if let Err(err) = write_session_meta(
                bundle.bundle_dir(),
                &SessionMeta {
                    name: name.clone(),
                    custom: true,
                },
            ) {
                app.push_system(format!("(failed to save session name: {err})"), true);
                return SlashOutcome::Handled;
            }
            app.session_title = Some(name.clone());
            app.session_title_custom = true;
            app.push_system(format!("(session renamed to \"{name}\")"), false);
            SlashOutcome::SessionTitleChanged {
                title: name,
                custom: true,
            }
        }
        "/copy" => {
            let mode = args.first().copied().unwrap_or("").to_ascii_lowercase();
            let (label, text) = match mode.as_str() {
                "all" => ("full transcript", app.full_transcript_copy_text()),
                "last" => ("last assistant reply", app.last_assistant_reply_text()),
                "" => {
                    if let Some(sel) = app.selected_transcript_text() {
                        ("selection", Some(sel))
                    } else {
                        ("last assistant reply", app.last_assistant_reply_text())
                    }
                }
                other => {
                    app.push_system(
                        format!("Usage: /copy [last|all] (unknown argument '{other}')"),
                        true,
                    );
                    return SlashOutcome::Handled;
                }
            };
            match text {
                Some(mut body) => {
                    const MAX_COPY_BYTES: usize = 4 * 1024 * 1024;
                    let truncated = if body.len() > MAX_COPY_BYTES {
                        let mut end = MAX_COPY_BYTES;
                        while end > 0 && !body.is_char_boundary(end) {
                            end -= 1;
                        }
                        body.truncate(end);
                        true
                    } else {
                        false
                    };
                    app.transcript_selection = None;
                    let chars = body.chars().count();
                    let note = if truncated {
                        " (truncated to 4 MiB clipboard limit)"
                    } else {
                        ""
                    };
                    app.push_system(
                        format!("Copied {label} ({chars} chars) to clipboard{note}."),
                        false,
                    );
                    SlashOutcome::CopyClipboard(body)
                }
                None => {
                    app.push_system("(nothing to copy)", true);
                    SlashOutcome::Handled
                }
            }
        }
        "/schedule" => {
            if app.busy {
                app.push_system("(engine busy)", true);
                return SlashOutcome::Handled;
            }
            match crate::tools::schedule::run_slash_schedule(args, project_root) {
                Ok(msg) => app.push_system(msg, false),
                Err(err) => app.push_system(err, true),
            }
            SlashOutcome::Handled
        }
        "/doctor" => {
            app.push_system(
                format_doctor(&app.diagnostics, project_root, &app.mcp_reports),
                false,
            );
            SlashOutcome::Handled
        }
        "/effort" => {
            if app.busy {
                app.push_system("(engine busy)", true);
                return SlashOutcome::Handled;
            }
            let route_levels = app.provider.map(|p| {
                let endpoints: Vec<&str> = app
                    .catalogs
                    .get(&p)
                    .and_then(|list| find_catalog_model(list, &app.model))
                    .map(|m| m.supported_endpoints.iter().map(String::as_str).collect())
                    .unwrap_or_default();
                let proto = provider_protocol(
                    p,
                    &app.model,
                    (!endpoints.is_empty()).then_some(endpoints.as_slice()),
                );
                let cat = catalog_effort_levels(p, &app.model, &app.catalogs);
                supported_effort_levels(p, &app.model, proto, cat.as_deref())
            });
            let Some(raw_lvl) = args.first().copied() else {
                match route_levels {
                    Some(supp) if supp.is_empty() => {
                        app.push_system(
                            "(effort provider-default; this route sends no effort control)",
                            false,
                        );
                    }
                    Some(supp) => {
                        let (actual, _) = clamp_effort(app.effort, &supp);
                        let avail: Vec<&str> = supp.iter().map(|e| e.as_str()).collect();
                        app.push_system(
                            format!(
                                "(effort {}; available: {})",
                                actual.as_str(),
                                avail.join(", ")
                            ),
                            false,
                        );
                    }
                    None => {
                        let avail: Vec<&str> =
                            ALL_EFFORT_LEVELS.iter().map(|e| e.as_str()).collect();
                        app.push_system(
                            format!(
                                "(effort {}; available: {})",
                                app.effort.as_str(),
                                avail.join(", ")
                            ),
                            false,
                        );
                    }
                }
                return SlashOutcome::Handled;
            };
            let Some(req) = EffortLevel::parse(raw_lvl) else {
                app.push_system(
                    "(invalid effort: use off, minimal, low, medium, high, xhigh, max)",
                    true,
                );
                return SlashOutcome::Handled;
            };
            let prev = app.effort;
            if let Some(supp) = route_levels {
                let (clamped, _) = clamp_effort(req, &supp);
                app.effort = clamped;
            } else {
                app.effort = req;
            }
            if app.effort != prev {
                let _ = persist_route_settings(bundle, app.provider, &app.model, app.effort);
            }
            let msg = if app.effort == req {
                format!("(effort {})", app.effort.as_str())
            } else {
                format!(
                    "(effort {}; {} is unavailable)",
                    app.effort.as_str(),
                    req.as_str()
                )
            };
            app.push_system(msg, false);
            SlashOutcome::Handled
        }
        "/permissions" => {
            if let Some(arg) = args.first().copied() {
                let lower = arg.to_ascii_lowercase();
                if lower == "reset" {
                    match clear_project_permission_rules(project_root) {
                        Ok(()) => {
                            app.push_system("(saved project permission rules cleared)", false)
                        }
                        Err(e) => app.push_system(format!("({e})"), true),
                    }
                    return SlashOutcome::ResetPermissions;
                }
                let next = match lower.as_str() {
                    "ask" | "always-ask" => Some(AgentPermissionMode::Ask),
                    "dangerous" => Some(AgentPermissionMode::Dangerous),
                    "always" | "all" => Some(AgentPermissionMode::Always),
                    _ => None,
                };
                match next {
                    Some(mode) => {
                        app.permission_mode = mode;
                        let tag = match mode {
                            AgentPermissionMode::Ask => "ask",
                            AgentPermissionMode::Dangerous => "dangerous",
                            AgentPermissionMode::Always => "always",
                        };
                        app.push_system(format!("(permissions {tag})"), false);
                    }
                    None => app.push_system(
                        "(permissions must be always, dangerous, ask, or reset)",
                        true,
                    ),
                }
                return SlashOutcome::Handled;
            }
            let rules = load_project_permission_rules(project_root);
            app.push_system(
                format_permissions_status(app.permission_mode, &rules),
                false,
            );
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
            if app.busy {
                app.push_system("(engine busy)", true);
                return SlashOutcome::Handled;
            }
            if !args.is_empty() {
                match parse_auth_command(raw) {
                    Ok(ParsedAuthCmd::Login {
                        provider: pid,
                        mode: LoginMode::Key,
                    }) => {
                        app.secret_prompt_for = Some(pid);
                        app.push_system(
                            format!(
                                "Enter API key for {} (hidden as ********, Esc to cancel):",
                                pid.as_str()
                            ),
                            false,
                        );
                    }
                    Ok(ParsedAuthCmd::Login {
                        provider: pid,
                        mode,
                    }) => {
                        return SlashOutcome::StartOauthLogin {
                            provider: pid,
                            mode,
                        };
                    }
                    Ok(ParsedAuthCmd::Logout { .. }) => {}
                    Err(err) => app.push_system(format!("({err})"), true),
                }
            } else {
                app.choice = Some(ChoiceOverlay {
                    kind: ChoiceKind::LoginProvider,
                    prompt: "Select provider login method:".to_string(),
                    items: login_picker_items("/login")
                        .into_iter()
                        .map(|r| ChoiceItem {
                            label: r.name,
                            value: r.submit,
                            description: r.description,
                        })
                        .collect(),
                    selected: 0,
                });
            }
            SlashOutcome::Handled
        }
        "/logout" => {
            if app.busy {
                app.push_system("(engine busy)", true);
                return SlashOutcome::Handled;
            }
            if !args.is_empty() {
                match parse_auth_command(raw) {
                    Ok(ParsedAuthCmd::Logout { provider: target }) => {
                        match run_logout(auth_store, target) {
                            Ok(summary) => {
                                app.catalogs.remove(&target);
                                if app.provider == Some(target) {
                                    app.provider = None;
                                }
                                app.push_system(summary, false);
                                return SlashOutcome::LogoutProvider(target);
                            }
                            Err(e) => app.push_system(format!("Logout failed: {e}"), true),
                        }
                    }
                    Ok(ParsedAuthCmd::Login { .. }) => {}
                    Err(err) => app.push_system(format!("({err})"), true),
                }
                return SlashOutcome::Handled;
            }
            let stored: Vec<ChoiceItem> = match auth_store.read() {
                AuthReadResult::Ok(map) => SUPPORTED_PROVIDERS
                    .into_iter()
                    .filter(|p| map.contains_key(p.as_str()))
                    .map(|p| ChoiceItem {
                        label: p.as_str().to_string(),
                        value: p.as_str().to_string(),
                        description: "Remove stored credential".to_string(),
                    })
                    .collect(),
                _ => Vec::new(),
            };
            if stored.is_empty() {
                app.push_system("No stored provider credentials to remove.", false);
            } else {
                app.choice = Some(ChoiceOverlay {
                    kind: ChoiceKind::LogoutProvider,
                    prompt: "Select stored credential to remove:".to_string(),
                    items: stored,
                    selected: 0,
                });
            }
            SlashOutcome::Handled
        }
        "/models" => {
            if app.busy {
                app.push_system("(engine busy)", true);
                return SlashOutcome::Handled;
            }
            let rest = raw.trim().strip_prefix("/models").unwrap_or("").trim();
            let mut refresh = false;
            let mut query_words = Vec::new();
            for word in rest.split_whitespace() {
                if word.eq_ignore_ascii_case("refresh") || word.eq_ignore_ascii_case("reload") {
                    refresh = true;
                } else {
                    query_words.push(word);
                }
            }
            SlashOutcome::ListModels {
                refresh,
                query: query_words.join(" "),
            }
        }
        "/model" => {
            let rest = raw.trim().strip_prefix("/model").unwrap_or("").trim();
            if rest.is_empty() {
                match app.provider {
                    Some(p) => {
                        app.push_system(format!("model {}/{}", p.as_str(), app.model), false)
                    }
                    None => app.push_system(
                        format!("model {} (no provider — run /login)", app.model),
                        false,
                    ),
                }
                return SlashOutcome::Handled;
            }
            if app.busy {
                app.push_system("(engine busy)", true);
                return SlashOutcome::Handled;
            }
            SlashOutcome::SwitchModel(rest.to_string())
        }
        "/skills" => {
            let rest = raw.trim().strip_prefix("/skills").unwrap_or("").trim();
            if !rest.is_empty() {
                if let Some((skill, req)) = find_matching_skill(&app.skills, rest) {
                    return SlashOutcome::StartSkillPrompt(skill_slash_submit(skill, &req));
                }
                app.push_system(format!("Unknown skill '{rest}' — type /skills."), true);
                return SlashOutcome::Handled;
            }
            if app.skills.is_empty() {
                app.push_system("(no skills found)", false);
            } else {
                let pw = app.skills.iter().map(|s| s.name.len()).max().unwrap_or(0);
                let mut lines = vec!["pick a skill:".to_string()];
                for s in &app.skills {
                    let hint: String = s
                        .description
                        .split_whitespace()
                        .collect::<Vec<_>>()
                        .join(" ")
                        .chars()
                        .take(56)
                        .collect();
                    if hint.is_empty() {
                        lines.push(format!("  {}", s.name));
                    } else {
                        lines.push(format!("  {:<pw$}  {hint}", s.name));
                    }
                }
                app.push_system(lines.join("\n"), false);
            }
            SlashOutcome::Handled
        }
        "/agents" | "/subagents" => SlashOutcome::OpenSubagentInspector,
        "/plan" => {
            let rest = raw.trim().strip_prefix("/plan").unwrap_or("").trim();
            if rest.eq_ignore_ascii_case("off") {
                app.plan_mode = false;
                app.single_turn_plan = false;
                app.push_system("/plan mode disabled.", false);
                return SlashOutcome::Handled;
            }
            if let Some(prompt) = plan_slash_submit(raw) {
                app.plan_mode = true;
                app.single_turn_plan = true;
                return SlashOutcome::StartSkillPrompt(prompt);
            }
            SlashOutcome::Handled
        }
        "/compact" => {
            if app.busy {
                app.push_system("(engine busy)", true);
                return SlashOutcome::Handled;
            }
            SlashOutcome::CompactNow
        }
        "/clear" | "/new" => {
            if app.busy {
                app.push_system("(engine busy)", true);
                return SlashOutcome::Handled;
            }
            if matches!(
                app.choice.as_ref().map(|c| &c.kind),
                Some(ChoiceKind::BashApproval { .. } | ChoiceKind::BangApproval { .. })
            ) {
                app.choice = None;
            }
            let stamp = selt_shared::now_ms();
            match bundle.archive_current(stamp) {
                Ok(_) => {
                    app.entries.clear();
                    app.render_cache.borrow_mut().clear();
                    app.transcript_selection = None;
                    app.tokens_in = 0;
                    app.tokens_out = 0;
                    app.cache_share = None;
                    app.estimated_context_tokens = 0;
                    app.last_call_cost_usd = None;
                    app.session_usage = selt_shared::usage::UsageTotals::default();
                    app.delegated_workers = 0;
                    app.active_subagents = 0;
                    app.active_bg_jobs = 0;
                    app.single_turn_plan = false;
                    if let Some(meta) = read_session_meta(bundle.bundle_dir())
                        && meta.custom
                    {
                        app.session_title = Some(meta.name);
                        app.session_title_custom = true;
                    } else {
                        let _ = clear_session_meta(bundle.bundle_dir());
                        app.session_title = None;
                        app.session_title_custom = false;
                    }
                    crate::tools::fs_tools::clear_injected_path_rules(None, Some(project_root));
                    app.push_system("(session cleared)", false);
                    app.scroll_to_bottom();
                    SlashOutcome::ClearSession
                }
                Err(e) => {
                    app.push_system(format!("(could not keep the previous session: {e})"), true);
                    SlashOutcome::Handled
                }
            }
        }
        "/resume" => {
            if app.busy {
                app.push_system("(engine busy)", true);
                return SlashOutcome::Handled;
            }
            SlashOutcome::ResumeSession
        }
        "/mcp" => execute_mcp_command(app, raw, auth_store, project_root),
        "/memory" => {
            let Some(mem_root) = crate::prefs::default_memory_root() else {
                app.push_system("(cannot locate memory directory)", true);
                return SlashOutcome::Handled;
            };
            let pkey = crate::prefs::resolve_project_key_for_cwd(project_root, false);
            match execute_memory_slash_command(args, &mem_root, pkey.as_deref()) {
                Ok(msg) => app.push_system(msg, false),
                Err(err) => app.push_system(err, true),
            }
            SlashOutcome::Handled
        }
        other => {
            if let Some(rest) = raw.trim().strip_prefix('/')
                && let Some((skill, req)) = find_matching_skill(&app.skills, rest)
            {
                return SlashOutcome::StartSkillPrompt(skill_slash_submit(skill, &req));
            }
            app.push_system(
                format!("Unknown slash command '{other}'. Type /help for commands."),
                true,
            );
            SlashOutcome::Handled
        }
    }
}

/// Execute `/memory [show|delete|clear]` against `memory_root` and `project_key`.
pub fn execute_memory_slash_command(
    args: &[&str],
    memory_root: &Path,
    project_key: Option<&str>,
) -> Result<String, String> {
    use selt_shared::memory::{
        MemoryScope, clear_memories, delete_memory, list_memories, read_memory,
    };

    if args.is_empty() || args[0] == "list" {
        let scope_filter = match args.get(1).copied() {
            Some(raw) => Some(
                MemoryScope::parse(raw)
                    .ok_or_else(|| format!("Invalid scope '{raw}' (use 'user' or 'project')."))?,
            ),
            None => None,
        };
        let entries = list_memories(memory_root, scope_filter, project_key);
        if entries.is_empty() {
            return Ok("No saved memories.".to_string());
        }
        let mut lines = vec![format!("Saved memories ({}):", entries.len())];
        for e in entries {
            lines.push(format!(
                "  [{}] {} — {} ({})",
                e.scope.as_str(),
                e.slug,
                e.title,
                e.summary
            ));
        }
        return Ok(lines.join("\n"));
    }

    match args[0] {
        "show" => {
            let (Some(scope_raw), Some(slug)) = (args.get(1).copied(), args.get(2).copied()) else {
                return Err("Usage: /memory show <user|project> <slug>".to_string());
            };
            let scope = MemoryScope::parse(scope_raw)
                .ok_or_else(|| format!("Invalid scope '{scope_raw}' (use 'user' or 'project')."))?;
            let entry = read_memory(memory_root, scope, project_key, slug)?;
            Ok(format!(
                "[{}] {} — {}\n{}\n\n{}",
                entry.scope.as_str(),
                entry.slug,
                entry.title,
                entry.summary,
                entry.content
            ))
        }
        "delete" | "rm" => {
            let (Some(scope_raw), Some(slug)) = (args.get(1).copied(), args.get(2).copied()) else {
                return Err("Usage: /memory delete <user|project> <slug>".to_string());
            };
            let scope = MemoryScope::parse(scope_raw)
                .ok_or_else(|| format!("Invalid scope '{scope_raw}' (use 'user' or 'project')."))?;
            let removed = delete_memory(memory_root, scope, project_key, slug)?;
            if removed {
                Ok(format!(
                    "Deleted [{}] memory '{slug}'. (Index refreshes on next session or /clear.)",
                    scope.as_str()
                ))
            } else {
                Ok(format!("No [{}] memory named '{slug}'.", scope.as_str()))
            }
        }
        "clear" => {
            let Some(scope_raw) = args.get(1).copied() else {
                return Err("Usage: /memory clear <user|project>".to_string());
            };
            let scope = MemoryScope::parse(scope_raw)
                .ok_or_else(|| format!("Invalid scope '{scope_raw}' (use 'user' or 'project')."))?;
            let removed = clear_memories(memory_root, scope, project_key)?;
            Ok(format!(
                "Cleared {removed} [{}] memory entries. (Index refreshes on next session or /clear.)",
                scope.as_str()
            ))
        }
        other => Err(format!(
            "Unknown /memory subcommand '{other}'. Usage: /memory [list|show|delete|clear]"
        )),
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
            if let Ok(ParsedAuthCmd::Login { provider, mode }) = parse_auth_command(value) {
                if mode == LoginMode::Key {
                    app.secret_prompt_for = Some(provider);
                    app.push_system(
                        format!(
                            "Enter API key for {} (hidden as ********, Esc to cancel):",
                            provider.as_str()
                        ),
                        false,
                    );
                    return None;
                }
                return Some(json_marker::ChoiceEffect::StartOauthLogin { provider, mode });
            }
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
        ChoiceKind::LogoutProvider => {
            ProviderId::from_id(value).map(json_marker::ChoiceEffect::LogoutProvider)
        }
        ChoiceKind::BashApproval {
            request_id,
            command,
        } => {
            let allow_prefix = value
                .strip_prefix("allow_prefix:")
                .map(ToString::to_string)
                .or_else(|| value.strip_prefix("allow_mcp:").map(|v| format!("mcp:{v}")))
                .or_else(|| {
                    value
                        .strip_prefix("allow_preview:")
                        .map(|v| format!("preview:{v}"))
                });
            let approved = match value {
                "approve" | "mode:dangerous" | "mode:always" => true,
                _ if allow_prefix.is_some() => true,
                _ => false,
            };
            if value == "mode:dangerous" {
                app.permission_mode = AgentPermissionMode::Dangerous;
            } else if value == "mode:always" {
                app.permission_mode = AgentPermissionMode::Always;
            }
            Some(json_marker::ChoiceEffect::BashApproval {
                request_id,
                command,
                approved,
                allow_prefix,
            })
        }
        ChoiceKind::BangApproval { command } => Some(json_marker::ChoiceEffect::BangApproval {
            command,
            approved: value == "approve",
        }),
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
    use crate::providers::{LoginMode, ProviderId};

    #[derive(Debug, Clone, PartialEq, Eq)]
    pub enum ChoiceEffect {
        BashApproval {
            request_id: String,
            command: String,
            approved: bool,
            allow_prefix: Option<String>,
        },
        BangApproval {
            command: String,
            approved: bool,
        },
        StartOauthLogin {
            provider: ProviderId,
            mode: LoginMode,
        },
        LogoutProvider(ProviderId),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::front_matter::FrontMatterDiagnostics;
    use crate::sidecar::SidecarWriter;
    use crate::tui::ops::maybe_auto_title_session;
    use crate::tui::state::TuiSessionConfig;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};

    static SEQ: AtomicU64 = AtomicU64::new(0);

    fn temp_dir(label: &str) -> PathBuf {
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let dir =
            std::env::temp_dir().join(format!("selt-tui-cmd-{label}-{}-{n}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn test_app(cwd: PathBuf) -> TuiApp {
        TuiApp::new(TuiSessionConfig {
            provider: Some(ProviderId::OpenAi),
            model: "gpt-5.4".to_string(),
            cwd,
            effort: EffortLevel::Medium,
            context_window: 128_000,
            permission_mode: AgentPermissionMode::Ask,
            plan_mode: false,
            diagnostics: FrontMatterDiagnostics {
                skills_discovered: 0,
                skills_omitted: 0,
                scan_capped: false,
                user_instructions: crate::front_matter::InstructionLoad::NotLoaded,
                project_instructions: crate::front_matter::InstructionLoad::NotLoaded,
            },
            skills: Vec::new(),
        })
    }

    #[test]
    fn rename_auto_title_ui_precedence_and_clear_work() {
        let root = temp_dir("rename");
        let bundle_dir = root.join("bundle");
        let bundle = SessionBundle::new(&bundle_dir);
        let auth = AuthStore::new(root.join("auth.json"));
        let sidecar = SidecarWriter::noop();
        let mut app = test_app(root.clone());

        // Auto-title derives from first prompt (including /plan request wrapper) once.
        maybe_auto_title_session(
            &mut app,
            &bundle,
            &sidecar,
            &plan_slash_submit("/plan Audit webhook retries").unwrap(),
        );
        assert_eq!(app.session_title.as_deref(), Some("Audit webhook retries"));
        assert!(!app.session_title_custom);

        // Subsequent prompts do not overwrite the auto-title.
        maybe_auto_title_session(&mut app, &bundle, &sidecar, "Second unrelated prompt");
        assert_eq!(app.session_title.as_deref(), Some("Audit webhook retries"));

        // `/clear` clears non-custom auto-title so the next prompt can name the fresh session.
        let out = execute_slash_command(&mut app, "/clear", &auth, &bundle, &root);
        assert_eq!(out, SlashOutcome::ClearSession);
        assert_eq!(app.session_title, None);
        assert!(!app.session_title_custom);
        assert!(read_session_meta(&bundle_dir).is_none());

        // If desktop UI wrote a custom meta.json before the first prompt, auto-title respects it.
        write_session_meta(
            &bundle_dir,
            &SessionMeta {
                name: "UI Custom Name".to_string(),
                custom: true,
            },
        )
        .unwrap();
        maybe_auto_title_session(&mut app, &bundle, &sidecar, "Should not clobber");
        assert_eq!(app.session_title.as_deref(), Some("UI Custom Name"));
        assert!(app.session_title_custom);

        // `/clear` preserves custom name.
        let out = execute_slash_command(&mut app, "/clear", &auth, &bundle, &root);
        assert_eq!(out, SlashOutcome::ClearSession);
        assert_eq!(app.session_title.as_deref(), Some("UI Custom Name"));
        assert!(app.session_title_custom);

        // `/rename` updates title, writes meta.json, and emits SessionTitleChanged.
        let out =
            execute_slash_command(&mut app, "/rename  Billing   Fix  ", &auth, &bundle, &root);
        assert_eq!(
            out,
            SlashOutcome::SessionTitleChanged {
                title: "Billing Fix".to_string(),
                custom: true,
            }
        );
        assert_eq!(
            read_session_meta(&bundle_dir),
            Some(SessionMeta {
                name: "Billing Fix".to_string(),
                custom: true,
            })
        );

        // Explicit startup title (e.g. `SELT_SESSION_TITLE` from handoff) is set synchronously
        // so `SELT_INITIAL_PROMPT` cannot overwrite it with an auto-title.
        let handoff_dir = root.join("handoff-bundle");
        let handoff_bundle = SessionBundle::new(&handoff_dir);
        let mut handoff_app = test_app(root.clone());
        assert_eq!(
            crate::tui::ops::load_session_title_into_app(
                &mut handoff_app,
                &handoff_bundle,
                Some("PKCE Handoff")
            ),
            Some(("PKCE Handoff".to_string(), true))
        );
        maybe_auto_title_session(
            &mut handoff_app,
            &handoff_bundle,
            &sidecar,
            "Initial handoff prompt should not override",
        );
        assert_eq!(handoff_app.session_title.as_deref(), Some("PKCE Handoff"));
        assert!(handoff_app.session_title_custom);

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn memory_slash_command_and_zone1_index_work() {
        use crate::front_matter::{FrontMatterOpts, build_frozen_system};
        use selt_shared::memory::{MemorySaveInput, MemoryScope, save_memory};

        let root = temp_dir("memory");
        let mem_root = root.join("memories");
        let pkey = "demo-proj";

        assert_eq!(
            execute_memory_slash_command(&[], &mem_root, Some(pkey)).unwrap(),
            "No saved memories."
        );

        let opts = FrontMatterOpts {
            cwd: root.clone(),
            user_agents_path: None,
            user_skill_dir: None,
            date_override: Some("2026-01-01".to_string()),
            include_probes: false,
            memory_root: Some(mem_root.clone()),
            project_key: Some(pkey.to_string()),
        };
        let frozen_empty = build_frozen_system(&opts);
        assert!(!frozen_empty.section_bytes.contains_key("memory_index"));
        assert!(!frozen_empty.system.contains("<memory_index"));

        save_memory(
            &mem_root,
            Some(pkey),
            &MemorySaveInput {
                scope: MemoryScope::User,
                slug: "tone".to_string(),
                title: "Concise Spanish".to_string(),
                summary: "Reply concisely in Spanish.".to_string(),
                content: "Prefer concise Spanish replies with direct links.".to_string(),
            },
        )
        .unwrap();
        save_memory(
            &mem_root,
            Some(pkey),
            &MemorySaveInput {
                scope: MemoryScope::Project,
                slug: "deploy-cmd".to_string(),
                title: "Deploy command".to_string(),
                summary: "Deploy via CI release tag.".to_string(),
                content: "Never run local cargo build; use lint.yml first.".to_string(),
            },
        )
        .unwrap();

        let frozen = build_frozen_system(&opts);
        assert!(frozen.section_bytes.contains_key("memory_index"));
        assert!(frozen.system.contains("<memory_index>"));
        assert!(frozen.system.contains("slug=\"tone\""));
        assert!(frozen.system.contains("slug=\"deploy-cmd\""));

        let listed = execute_memory_slash_command(&[], &mem_root, Some(pkey)).unwrap();
        assert!(listed.contains("[user] tone"));
        assert!(listed.contains("[project] deploy-cmd"));

        let shown =
            execute_memory_slash_command(&["show", "project", "deploy-cmd"], &mem_root, Some(pkey))
                .unwrap();
        assert!(shown.contains("Never run local cargo build; use lint.yml first."));

        let deleted = execute_memory_slash_command(
            &["delete", "project", "deploy-cmd"],
            &mem_root,
            Some(pkey),
        )
        .unwrap();
        assert!(deleted.contains("Deleted [project] memory 'deploy-cmd'"));

        let cleared =
            execute_memory_slash_command(&["clear", "user"], &mem_root, Some(pkey)).unwrap();
        assert!(cleared.contains("Cleared 1 [user] memory entries"));

        assert_eq!(
            execute_memory_slash_command(&[], &mem_root, Some(pkey)).unwrap(),
            "No saved memories."
        );

        let _ = std::fs::remove_dir_all(&root);
    }
}
