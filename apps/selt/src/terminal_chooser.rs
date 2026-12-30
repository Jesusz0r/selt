//! Terminal chooser overlay opened by the `+` button or `Cmd+T`.
//!
//! Lists Selt's native `Agent (core)` (`selt-agent`), detected external CLIs
//! (`codex`, `claude`, `grok`, `agy`/Gemini, `muse`), and available interactive shells.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use rune::tok::{TextStyle, radius};
use rune::{Color, Cursor, El, Key, KeyEvent, ScrollSpec, Tx, col, el, row, text};
use selt_runtime::external_cli::ExternalCli;
use selt_runtime::external_cli::activity::{
    HookFact, hook_event_name, hook_facts, hook_facts_to_sidecar_events, hook_transcript_path,
    is_post_stop_payload, is_subagent_tool_payload, is_tracked_subagent_payload,
    is_turn_start_hook, parse_hook_payload,
};
use selt_runtime::external_cli::config::{
    HOOK_SCRIPT_NAME, hook_command, muse_config_dir, muse_managed_hooks_path,
    muse_mcp_server_defined, prepare_external_cli, resolve_hook_node, sync_user_skills_on_startup,
    write_hook_script,
};
use selt_runtime::external_cli::server::{HookMessage, HookServer, hook_socket_path};
use selt_runtime::external_cli::session::{
    ExternalCliLaunchOpts, external_cli_launch_args, hook_session_id,
};
use selt_runtime::roster::{RosterTerminalType, TerminalRosterEntry};
use selt_runtime::terminal::{
    ExternalCliOption, ShellOption, available_shells, default_shell, external_cli_options,
    resolve_external_cli,
};
use selt_shared::session_meta::{
    SessionMeta, derive_session_name_from_prompt, normalize_session_name,
    read_first_user_prompt_from_bundle, read_session_meta, session_bundle_dir_from_file,
    write_session_meta,
};
use selt_terminal::links::{TerminalLinkTarget, is_allowed_preview_url};
use selt_terminal::state::TerminalTabKind;

use crate::app::{ActiveModal, ActivePane, AppState};
use crate::theme::SeltPalette;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum TerminalChoiceKind {
    CoreAgent,
    ExternalCli {
        id: &'static str,
        label: &'static str,
        resolved_path: String,
    },
    Shell {
        name: String,
        path: String,
    },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct TerminalChoice {
    pub(crate) key: String,
    pub(crate) label: String,
    pub(crate) description: String,
    pub(crate) badge: &'static str,
    pub(crate) kind: TerminalChoiceKind,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum ChooserMode {
    #[default]
    Agents,
    Shells,
}

#[derive(Default)]
pub(crate) struct TerminalChooserState {
    pub(crate) open: bool,
    pub(crate) mode: ChooserMode,
    pub(crate) selected: usize,
    pub(crate) items: Vec<TerminalChoice>,
}

fn agent_choices(clis: Vec<ExternalCliOption>) -> Vec<TerminalChoice> {
    let mut items = Vec::with_capacity(clis.len() + 1);
    items.push(TerminalChoice {
        key: "agent".to_string(),
        label: "Agent (core)".to_string(),
        description: "Selt's native Rust coding agent".to_string(),
        badge: "agent",
        kind: TerminalChoiceKind::CoreAgent,
    });
    for cli in clis {
        let Some(resolved_path) = cli.resolved_path.filter(|p| !p.trim().is_empty()) else {
            continue;
        };
        items.push(TerminalChoice {
            key: format!("cli-{}", cli.id),
            label: cli.label.to_string(),
            description: cli.description.to_string(),
            badge: "cli",
            kind: TerminalChoiceKind::ExternalCli {
                id: cli.id,
                label: cli.label,
                resolved_path,
            },
        });
    }
    items
}

fn shell_choices(shells: Vec<ShellOption>) -> Vec<TerminalChoice> {
    shells
        .into_iter()
        .map(|shell| TerminalChoice {
            key: format!("shell-{}", shell.name),
            label: shell.name.clone(),
            description: format!("Interactive {} shell", shell.name),
            badge: "shell",
            kind: TerminalChoiceKind::Shell {
                name: shell.name,
                path: shell.path,
            },
        })
        .collect()
}

impl TerminalChooserState {
    pub(crate) fn open(&mut self) {
        self.open_for(
            ChooserMode::Agents,
            external_cli_options(),
            available_shells(),
        );
    }

    pub(crate) fn open_shells(&mut self) {
        self.open_for(
            ChooserMode::Shells,
            external_cli_options(),
            available_shells(),
        );
    }

    pub(crate) fn open_for(
        &mut self,
        mode: ChooserMode,
        clis: Vec<ExternalCliOption>,
        shells: Vec<ShellOption>,
    ) {
        let agents = agent_choices(clis);
        let terminals = shell_choices(shells);
        let mut items = Vec::with_capacity(agents.len() + terminals.len());
        match mode {
            ChooserMode::Agents => {
                items.extend(agents);
                items.extend(terminals);
            }
            ChooserMode::Shells => {
                items.extend(terminals);
                items.extend(agents);
            }
        }
        self.mode = mode;
        self.items = items;
        self.open = true;
        self.selected = 0;
    }

    pub(crate) fn close(&mut self) {
        self.open = false;
    }

    pub(crate) fn move_selection(&mut self, delta: isize) {
        let len = self.items.len();
        if len == 0 {
            self.selected = 0;
            return;
        }
        let next = (self.selected as isize + delta).rem_euclid(len as isize);
        self.selected = next as usize;
    }

    pub(crate) fn select_first(&mut self) {
        self.selected = 0;
    }

    pub(crate) fn select_last(&mut self) {
        self.selected = self.items.len().saturating_sub(1);
    }

    pub(crate) fn selected_item(&self) -> Option<TerminalChoice> {
        self.items.get(self.selected).cloned()
    }
}

fn restore_chooser_origin_focus(state: &mut AppState, origin_mode: ChooserMode, tx: &mut Tx) {
    if origin_mode == ChooserMode::Shells
        && state.right_pane == crate::app::RightPane::Shell
        && !state.terminal_fullscreen
    {
        state.active_pane = ActivePane::Shell;
        tx.focus_when_shown("shell-terminal-viewport", false);
    } else {
        state.focus_terminal_if_visible(tx);
    }
}

pub(crate) fn close_chooser_and_restore_focus(state: &mut AppState, tx: &mut Tx) {
    let origin_mode = state.terminal_chooser.mode;
    state.terminal_chooser.close();
    if state.active_modal == ActiveModal::TerminalChooser {
        state.active_modal = ActiveModal::None;
    }
    restore_chooser_origin_focus(state, origin_mode, tx);
}

pub(crate) fn launch_terminal_choice(state: &mut AppState, choice: TerminalChoice, tx: &mut Tx) {
    let origin_mode = state.terminal_chooser.mode;
    state.terminal_chooser.close();
    if state.active_modal == ActiveModal::TerminalChooser {
        state.active_modal = ActiveModal::None;
    }
    match choice.kind {
        TerminalChoiceKind::CoreAgent => {
            if state
                .spawn_core_agent_configured(
                    None, None, None, None, None, None, None, None, None, None, true, true,
                )
                .is_ok()
            {
                state.reveal_and_focus_agent_pane(tx);
            } else {
                restore_chooser_origin_focus(state, origin_mode, tx);
            }
        }
        TerminalChoiceKind::ExternalCli {
            id,
            label,
            resolved_path,
        } => {
            let cwd = state.default_terminal_cwd();
            if spawn_external_cli_tab(state, cwd, id, label, resolved_path, None, true).is_some() {
                state.reveal_and_focus_agent_pane(tx);
            } else {
                restore_chooser_origin_focus(state, origin_mode, tx);
            }
        }
        TerminalChoiceKind::Shell { name: _, path } => {
            if !state.spawn_right_shell_path(path, tx) {
                restore_chooser_origin_focus(state, origin_mode, tx);
            }
        }
    }
}

pub(crate) fn active_roster_key(state: &AppState) -> String {
    state
        .workspace
        .active_project()
        .map(|p| p.storage_key.clone())
        .unwrap_or_else(|| crate::unsaved::GENERAL_WORKSPACE_KEY.to_string())
}

fn roster_entry_matches(a: &TerminalRosterEntry, b: &TerminalRosterEntry) -> bool {
    match (&a.kind, &b.kind) {
        (RosterTerminalType::Agent, RosterTerminalType::Agent) => {
            (a.session_id.is_some() && a.session_id == b.session_id)
                || (a.session_file.is_some() && a.session_file == b.session_file)
        }
        (RosterTerminalType::Shell, RosterTerminalType::Shell) if a.cli.is_some() => {
            if a.cli != b.cli {
                return false;
            }
            let a_sess = a
                .cli_session
                .as_deref()
                .or(a.session_id.as_deref())
                .filter(|s| !s.is_empty());
            let b_sess = b
                .cli_session
                .as_deref()
                .or(b.session_id.as_deref())
                .filter(|s| !s.is_empty());
            a_sess.is_some() && a_sess == b_sess
        }
        _ => false,
    }
}

fn live_tab_matches_roster_entry(
    tab: &selt_terminal::state::TerminalTab,
    entry: &TerminalRosterEntry,
) -> bool {
    match (&tab.kind, &entry.kind) {
        (
            TerminalTabKind::Agent {
                session_id,
                session_file,
            },
            RosterTerminalType::Agent,
        ) => {
            (session_id.is_some() && session_id == &entry.session_id)
                || (session_file.as_ref().is_some_and(|p| {
                    entry.session_file.as_deref() == Some(p.to_string_lossy().as_ref())
                }))
        }
        (
            TerminalTabKind::ExternalCli {
                id: cli_id,
                session_id,
                ..
            },
            RosterTerminalType::Shell,
        ) => {
            if entry.cli.as_deref() != Some(cli_id.as_str()) {
                return false;
            }
            let live_sess = session_id.as_deref().filter(|s| !s.is_empty());
            let entry_sess = entry
                .cli_session
                .as_deref()
                .or(entry.session_id.as_deref())
                .filter(|s| !s.is_empty());
            live_sess.is_some() && live_sess == entry_sess
        }
        _ => false,
    }
}

fn merge_unrestored_roster_entries(
    existing: Vec<TerminalRosterEntry>,
    live: Vec<TerminalRosterEntry>,
) -> Vec<TerminalRosterEntry> {
    let mut merged = existing;
    let mut used_ids: HashSet<String> = merged.iter().map(|e| e.id.clone()).collect();
    for mut entry in live {
        if let Some(slot) = merged
            .iter_mut()
            .find(|slot| roster_entry_matches(slot, &entry))
        {
            let kept_id = slot.id.clone();
            entry.id = kept_id;
            *slot = entry;
            continue;
        }
        if used_ids.contains(&entry.id) {
            let mut n = 1usize;
            let unique_id = loop {
                let candidate = format!("term-{n}");
                if !used_ids.contains(&candidate) {
                    break candidate;
                }
                n += 1;
            };
            entry.id = unique_id;
        }
        used_ids.insert(entry.id.clone());
        merged.push(entry);
    }
    merged
}

pub(crate) fn save_roster_for_project(state: &AppState, project_key: &str) {
    let live = state.terminals.to_roster_entries_for_project(project_key);
    if project_key == active_roster_key(state) || state.terminals.is_project_restored(project_key) {
        let _ = state.roster.save(project_key, &live);
    } else {
        let existing = state.roster.load(project_key).entries;
        let merged = merge_unrestored_roster_entries(existing, live);
        let _ = state.roster.save(project_key, &merged);
    }
}

pub(crate) fn save_active_roster(state: &AppState) {
    let key = active_roster_key(state);
    save_roster_for_project(state, &key);
}

fn persist_agent_session_meta(
    bg_wake_present: bool,
    session_file: Option<&Path>,
    name: String,
    custom: bool,
) {
    let Some(bundle_dir) = session_file.and_then(session_bundle_dir_from_file) else {
        return;
    };
    let meta = SessionMeta { name, custom };
    if bg_wake_present {
        let _ = std::thread::Builder::new()
            .name("selt-session-meta".into())
            .spawn(move || {
                let _ = write_session_meta(&bundle_dir, &meta);
            });
    } else {
        let _ = write_session_meta(&bundle_dir, &meta);
    }
}

pub(crate) fn restore_active_roster(state: &mut AppState) {
    let key = active_roster_key(state);
    state.ensure_board_notes_loaded_for_project(&key);
    state.terminals.set_active_project(key.clone());
    state.shells.set_active_project(key.clone());
    state.terminals.mark_project_restored(&key);
    let prev_active_id = state
        .terminals
        .active_tab()
        .filter(|t| t.project_key == key)
        .map(|t| t.id.clone());
    let loaded = state.roster.load(&key);
    if loaded.entries.is_empty() {
        return;
    }

    let cli_catalog = external_cli_options();
    let fallback_cwd = state.default_terminal_cwd();
    let is_general = key == crate::unsaved::GENERAL_WORKSPACE_KEY;
    for entry in loaded.entries {
        if state
            .terminals
            .tabs
            .iter()
            .any(|t| t.project_key == key && live_tab_matches_roster_entry(t, &entry))
        {
            continue;
        }
        let cwd = entry
            .cwd
            .as_deref()
            .map(PathBuf::from)
            .filter(|p| p.is_dir() && (!is_general || p.parent().is_some()))
            .unwrap_or_else(|| fallback_cwd.clone());
        match entry.kind {
            RosterTerminalType::Agent => {
                let explicit_title = entry.custom_title.then(|| entry.title.clone()).flatten();
                let fallback_roster_title =
                    (!entry.custom_title).then(|| entry.title.clone()).flatten();
                let (roster_provider, roster_model) = entry
                    .model
                    .as_deref()
                    .and_then(|raw| raw.split_once('/'))
                    .filter(|(p, m)| !p.trim().is_empty() && !m.trim().is_empty())
                    .map(|(p, m)| (p.trim().to_string(), m.trim().to_string()))
                    .unzip();
                if let Ok((term_id, _)) = state.spawn_core_agent_configured(
                    Some(cwd),
                    None,
                    None,
                    entry.session_id,
                    entry.session_file.map(PathBuf::from),
                    roster_provider,
                    roster_model,
                    None,
                    None,
                    explicit_title,
                    true,
                    false,
                ) && let Some(saved_title) = fallback_roster_title
                    && !saved_title.starts_with("Session ")
                    && let Some(tab) = state.terminals.tabs.iter_mut().find(|t| t.id == term_id)
                    && !tab.custom_title
                    && tab.title.starts_with("Session ")
                {
                    tab.title = saved_title;
                }
            }
            RosterTerminalType::Shell => {
                if let Some(cli_id) = entry.cli.as_deref() {
                    if let Some(spec) = cli_catalog.iter().find(|c| c.id == cli_id)
                        && let Some(path) = spec
                            .resolved_path
                            .clone()
                            .or_else(|| resolve_external_cli(spec.binary))
                        && let Some(term_id) = spawn_external_cli_tab(
                            state,
                            cwd,
                            spec.id,
                            spec.label,
                            path,
                            entry.cli_session.or(entry.session_id),
                            false,
                        )
                        && let Some(saved_title) = entry.title
                        && let Some(tab) = state.terminals.tabs.iter_mut().find(|t| t.id == term_id)
                    {
                        tab.title = saved_title;
                        tab.custom_title = entry.custom_title;
                    }
                    continue;
                }
                let shell_path = entry
                    .shell
                    .filter(|s| std::path::Path::new(s).is_file())
                    .unwrap_or_else(default_shell);
                let extra_env = state.shell_hook_and_cli_env();
                if let Ok(term_id) = state
                    .terminals
                    .spawn_shell_path_with_env(cwd, shell_path, extra_env)
                {
                    if let Some(saved_title) = entry.title
                        && let Some(tab) = state.terminals.tabs.iter_mut().find(|t| t.id == term_id)
                    {
                        tab.title = saved_title;
                        tab.custom_title = entry.custom_title;
                    }
                    state.show_terminal = true;
                }
            }
        }
    }
    if let Some(id) = prev_active_id
        && let Some(idx) = state
            .terminals
            .tabs
            .iter()
            .position(|t| t.id == id && t.project_key == key)
    {
        state.terminals.active = Some(idx);
    }
}

pub(crate) fn sync_terminals_for_active_project(state: &mut AppState) {
    let key = active_roster_key(state);
    state.terminals.set_active_project(key.clone());
    state.shells.set_active_project(key.clone());
    if state.terminals.mark_project_restored(&key) {
        restore_active_roster(state);
    }
}

pub(crate) fn open_terminal_link(state: &mut AppState, target: TerminalLinkTarget, tx: &mut Tx) {
    match target {
        TerminalLinkTarget::TranscriptFold(entry_id) => {
            state.terminals.send_transcript_fold(entry_id);
        }
        TerminalLinkTarget::WebUrl(url) => {
            if is_allowed_preview_url(&url) {
                state.open_preview_url(&url);
                return;
            }
            if tx.open_url(&url).is_err() {
                state.push_toast(
                    crate::notifications::ToastTone::Warning,
                    format!("Blocked external URL: {url}"),
                );
            }
        }
        TerminalLinkTarget::File { path, line, column } => {
            let expanded = selt_shared::expand_tilde_path(path.strip_prefix("./").unwrap_or(&path));
            let abs = if expanded.is_absolute() {
                expanded
            } else if let Some(root) = state.active_root() {
                let canon_root = std::fs::canonicalize(&root).unwrap_or(root);
                canon_root.join(&expanded)
            } else {
                state.push_toast(
                    crate::notifications::ToastTone::Warning,
                    "Open a project folder to open relative file links",
                );
                return;
            };
            if state.open_path_with_focus(&abs, false, true)
                && let Some(l) = line
            {
                state.editor.goto_line_col(l, column.unwrap_or(1));
                state.editor.scroll_active_caret_into_view(tx);
            }
        }
    }
}

pub(crate) fn init_external_hooks(
    state: &mut AppState,
    waker: Option<Arc<dyn Fn() + Send + Sync>>,
) {
    if state.hook_server.is_some() {
        return;
    }
    let data_dir = state.workspace.data_dir().to_path_buf();
    let script_path = data_dir.join(HOOK_SCRIPT_NAME);
    let _ = write_hook_script(&script_path);
    if !cfg!(test)
        && let Some(home_dir) = std::env::var_os("HOME")
            .filter(|h| !h.is_empty())
            .map(PathBuf::from)
    {
        let _ = sync_user_skills_on_startup(&home_dir);
    }
    let sock_path = hook_socket_path(&data_dir, std::process::id());
    let events_dir = state.terminals.events_dir().cloned();
    if let Ok(srv) = HookServer::start(sock_path, events_dir, waker) {
        state.hook_server = Some(srv);
    }
}

fn resolve_mcp_bridge_binary() -> Option<String> {
    resolve_core_agent_bin().map(|p| p.to_string_lossy().into_owned())
}

fn spawn_external_cli_tab(
    state: &mut AppState,
    cwd: PathBuf,
    cli_id: &str,
    label: &str,
    program: String,
    session_id: Option<String>,
    announce: bool,
) -> Option<String> {
    spawn_external_cli_tab_with_args(
        state,
        cwd,
        None,
        cli_id,
        label,
        program,
        session_id,
        ExternalCliLaunchOpts::default(),
        None,
        true,
        announce,
    )
    .ok()
}

#[allow(clippy::too_many_arguments)]
fn spawn_external_cli_tab_with_args(
    state: &mut AppState,
    cwd: PathBuf,
    project_key_override: Option<String>,
    cli_id: &str,
    label: &str,
    program: String,
    session_id: Option<String>,
    launch_opts: ExternalCliLaunchOpts<'_>,
    title_override: Option<&str>,
    focus: bool,
    announce: bool,
) -> Result<String, String> {
    let prev_active = state.terminals.active;
    let active_proj_key = state.active_project_key();
    let target_proj_key = project_key_override.unwrap_or_else(|| active_proj_key.clone());
    let is_active_project = target_proj_key == active_proj_key;
    let effective_focus = focus && is_active_project;
    let mut env = vec![("SELT_EXTERNAL_CLI".to_string(), cli_id.to_string())];
    env.extend(state.cli_env_vars_for_project(&target_proj_key));
    let (next_id, next_gen) = state.terminals.next_tab_meta();
    let cli_kind = ExternalCli::from_id(cli_id);
    let home = std::env::var_os("HOME").map(PathBuf::from);
    let mut hooks_installed = false;
    let is_worldline =
        launch_opts.worldline_candidate || state.worldlines.is_candidate_terminal(&next_id);
    if is_worldline {
        env.push((
            selt_shared::subagent_wire::WORLDLINE_CANDIDATE_ENV.to_string(),
            "1".to_string(),
        ));
    }
    if let Some(cli) = cli_kind
        && let Some(srv) = &state.hook_server
    {
        if let Some(node) = resolve_hook_node(Path::new(&program))
            && let Some(home_dir) = home.as_deref()
        {
            let script_path = state.workspace.data_dir().join(HOOK_SCRIPT_NAME);
            let cmd = hook_command(&node, &script_path);
            hooks_installed = prepare_external_cli(cli, &cmd, home_dir).is_ok();
        }
        let token = if is_worldline {
            srv.issue_isolated(&next_id, next_gen)
        } else {
            let project_root = state.project_root_for_key(&target_proj_key);
            srv.issue_for_project(
                &next_id,
                next_gen,
                &target_proj_key,
                project_root,
                Some(cwd.clone()),
            )
        };
        env.push((
            "SELT_EXTERNAL_HOOK_SOCKET".to_string(),
            srv.socket_path().to_string_lossy().into_owned(),
        ));
        env.push(("SELT_EXTERNAL_HOOK_TOKEN".to_string(), token));
        env.push(("SELT_TERMINAL_GENERATION".to_string(), next_gen.to_string()));
    }
    let mcp_bridge_bin = resolve_mcp_bridge_binary().filter(|_| match cli_kind {
        // Muse refuses startup if `${VAR}` in `-c mcpServers.selt` is unset or if
        // `mcpServers.selt` is already declared in settings.json / .mcp.json.
        Some(ExternalCli::Muse) => {
            state.cli_server.is_some()
                && home
                    .as_deref()
                    .is_none_or(|h| !muse_mcp_server_defined(&muse_config_dir(h), &cwd, "selt"))
        }
        _ => true,
    });
    let muse_hooks_path = if cli_kind == Some(ExternalCli::Muse) && hooks_installed {
        home.as_deref()
            .map(|h| muse_managed_hooks_path(h).to_string_lossy().into_owned())
    } else {
        None
    };
    let effective_opts = ExternalCliLaunchOpts {
        session_id: session_id.as_deref(),
        prompt: launch_opts.prompt,
        model: launch_opts.model,
        effort: launch_opts.effort,
        mcp_bridge_bin: mcp_bridge_bin.as_deref(),
        muse_hooks_path: muse_hooks_path.as_deref(),
        worldline_candidate: is_worldline,
    };
    let args = cli_kind
        .map(|cli| external_cli_launch_args(cli, &effective_opts))
        .unwrap_or_default();
    let suppress_initial_idle = effective_opts.prompt.is_some_and(|p| !p.trim().is_empty());

    match state
        .terminals
        .spawn_external_cli(cwd, cli_id, label, program, args, env, session_id)
    {
        Ok(term_id) => {
            if let Some(tab) = state.terminals.tabs.iter_mut().find(|t| t.id == term_id) {
                tab.project_key = target_proj_key.clone();
                tab.hooks_installed = hooks_installed;
                tab.suppress_initial_idle = suppress_initial_idle;
                if let Some(title) = title_override.filter(|t| !t.trim().is_empty()) {
                    tab.title = title.trim().to_string();
                    tab.custom_title = true;
                }
            }
            if !effective_focus && (!is_active_project || prev_active.is_some()) {
                state.terminals.active = prev_active;
            }
            if is_active_project {
                state.show_terminal = true;
            }
            if announce {
                if effective_focus {
                    state.active_pane = ActivePane::Terminal;
                    state.set_terminal_fullscreen(false);
                }
                save_roster_for_project(state, &target_proj_key);
                if !is_active_project {
                    state.push_toast(
                        crate::notifications::ToastTone::Info,
                        format!("Handed off to {label} in background project"),
                    );
                }
            }
            Ok(term_id)
        }
        Err(err) => {
            if let Some(srv) = &state.hook_server {
                srv.revoke(&next_id);
            }
            if announce && is_active_project {
                state.push_toast(
                    crate::notifications::ToastTone::Error,
                    format!("{label} failed: {err}"),
                );
            }
            Err(err.to_string())
        }
    }
}

pub(crate) struct ExternalCliHandoff<'a> {
    pub(crate) cwd: PathBuf,
    pub(crate) project_key_override: Option<String>,
    pub(crate) source_terminal_id: Option<String>,
    pub(crate) source_session_id: Option<String>,
    pub(crate) notify_parent: bool,
    pub(crate) cli: ExternalCli,
    pub(crate) prompt: &'a str,
    pub(crate) model: Option<&'a str>,
    pub(crate) effort: Option<&'a str>,
    pub(crate) title_override: Option<&'a str>,
    pub(crate) focus: bool,
}

pub(crate) struct CoreAgentHandoffOpts {
    pub(crate) cwd_override: Option<PathBuf>,
    pub(crate) project_key_override: Option<String>,
    pub(crate) source_terminal_id: Option<String>,
    pub(crate) source_session_id: Option<String>,
    pub(crate) notify_parent: bool,
    pub(crate) provider_override: Option<String>,
    pub(crate) model_override: Option<String>,
    pub(crate) effort_override: Option<String>,
    pub(crate) use_delegated_defaults: bool,
    pub(crate) initial_prompt: String,
    pub(crate) title_override: Option<String>,
    pub(crate) focus: bool,
}

pub(crate) fn spawn_external_cli_handoff(
    state: &mut AppState,
    handoff: ExternalCliHandoff<'_>,
) -> Result<String, String> {
    let ExternalCliHandoff {
        cwd,
        project_key_override,
        source_terminal_id,
        source_session_id,
        notify_parent,
        cli,
        prompt,
        model,
        effort,
        title_override,
        focus,
    } = handoff;
    let Some(program) = resolve_external_cli(cli.binary()) else {
        let installed: Vec<&str> = external_cli_options()
            .into_iter()
            .filter(|opt| opt.resolved_path.is_some())
            .map(|opt| opt.id)
            .collect();
        let avail = if installed.is_empty() {
            "none (use target='agent' for Selt's native agent)".to_string()
        } else {
            installed.join(", ")
        };
        return Err(format!(
            "External CLI '{}' (binary '{}') is not installed on PATH. Available external CLIs: {avail}",
            cli.id(),
            cli.binary()
        ));
    };
    let target_proj = project_key_override
        .clone()
        .unwrap_or_else(|| state.active_project_key());
    state.ensure_board_notes_loaded_for_project(&target_proj);
    let effective_sessions = state.effective_board_sessions_for_project(&target_proj);
    let plan_tasks = state.load_plan_tasks_for_project(&target_proj);
    let mut full_prompt = prompt.to_string();
    if let Some(ctx) = selt_runtime::plan_board::format_board_peers_context_with_style(
        &effective_sessions,
        &state.plan_board_ui.board_notes,
        &plan_tasks,
        &target_proj,
        None,
        source_terminal_id.as_deref(),
        selt_runtime::plan_board::PeerContextStyle::CliCommands,
    ) {
        full_prompt.push_str("\n\n");
        full_prompt.push_str(&ctx);
    }
    let default_title = title_override
        .filter(|t| !t.trim().is_empty())
        .map(ToString::to_string)
        .unwrap_or_else(|| format!("{} · Handoff", cli.label()));
    let term_id = spawn_external_cli_tab_with_args(
        state,
        cwd,
        project_key_override,
        cli.id(),
        cli.label(),
        program,
        None,
        ExternalCliLaunchOpts {
            prompt: Some(&full_prompt),
            model,
            effort,
            ..Default::default()
        },
        Some(&default_title),
        focus,
        true,
    )?;
    if notify_parent
        && let Some(parent_tid) = source_terminal_id
        && parent_tid != term_id
        && let Some(tab) = state.terminals.tabs.iter_mut().find(|t| t.id == term_id)
    {
        tab.handoff_parent = Some(selt_terminal::state::TerminalHandoffParent {
            terminal_id: parent_tid.clone(),
            session_id: source_session_id,
            notify_on_settle: true,
        });
        let entry_title = tab.title.clone();
        let entry_project = tab.project_key.clone();
        let messageable = crate::session_messaging::tab_can_receive_inbox(tab);
        state
            .plan_board_ui
            .board_sessions
            .retain(|s| s.terminal_id != term_id);
        state
            .plan_board_ui
            .board_sessions
            .push(selt_runtime::plan_board::BoardSessionEntry {
                terminal_id: term_id.clone(),
                project_key: entry_project,
                session_id: None,
                title: entry_title,
                parent_terminal_id: Some(parent_tid),
                task_text: None,
                paths: Vec::new(),
                status: selt_runtime::plan_board::BoardSessionStatus::Working,
                waiting_on_tasks: Vec::new(),
                messageable,
            });
    }
    Ok(term_id)
}

pub(crate) fn apply_external_hook_message(state: &mut AppState, msg: &HookMessage) -> bool {
    let tab_match = state
        .terminals
        .tabs
        .iter()
        .find(|t| t.id == msg.terminal_id);
    if let Some(tab) = tab_match {
        if tab.generation != msg.generation || tab.exited_code.is_some() {
            return false;
        }
    } else if state
        .terminals
        .activity
        .activity_for(&msg.terminal_id)
        .is_none()
    {
        return false;
    }
    let cli = msg.cli.or_else(|| {
        tab_match.and_then(|t| match &t.kind {
            TerminalTabKind::ExternalCli { id, .. } => ExternalCli::from_id(id),
            _ => None,
        })
    });
    let Some(cli) = cli else {
        return false;
    };
    let Some(payload) = parse_hook_payload(
        msg.payload.as_deref(),
        msg.head.as_deref(),
        msg.tail.as_deref(),
    ) else {
        return false;
    };

    let was_run_active = state
        .terminals
        .activity
        .activity_for(&msg.terminal_id)
        .is_some_and(|a| a.run_active);
    let event_name = hook_event_name(&payload);
    let (tracked_subagent, has_active_subagents) = state
        .terminals
        .tabs
        .iter()
        .find(|t| t.id == msg.terminal_id && t.generation == msg.generation)
        .map(|t| {
            (
                is_tracked_subagent_payload(cli, &payload, &t.active_subagent_ids),
                !t.active_subagent_ids.is_empty(),
            )
        })
        .unwrap_or_else(|| (is_subagent_tool_payload(&payload), false));
    let post_stop_event = is_post_stop_payload(&payload)
        && !matches!(
            event_name,
            Some("Notification" | "SessionStart" | "SessionEnd" | "UserPromptSubmit")
        );
    let is_subagent_event = !matches!(event_name, Some("SubagentStart" | "SubagentStop"))
        && (tracked_subagent
            || post_stop_event
            || (!was_run_active
                && has_active_subagents
                && matches!(
                    event_name,
                    Some(
                        "PreToolUse"
                            | "ToolUseStart"
                            | "PostToolUse"
                            | "PostToolUseFailure"
                            | "PermissionRequest"
                            | "PermissionDenied"
                            | "Stop"
                            | "StopFailure"
                            | "Interrupt"
                    )
                )));
    let skip_session_metadata =
        is_subagent_event || matches!(event_name, Some("SubagentStart" | "SubagentStop"));

    let mut changed = false;
    if let Some(tab) = state
        .terminals
        .tabs
        .iter_mut()
        .find(|t| t.id == msg.terminal_id && t.generation == msg.generation)
        && !tab.hooks_seen
    {
        tab.hooks_seen = true;
        changed = true;
    }
    if !skip_session_metadata
        && let Some(sess_id) = hook_session_id(cli, &payload)
        && let Some(tab) = state
            .terminals
            .tabs
            .iter_mut()
            .find(|t| t.id == msg.terminal_id && t.generation == msg.generation)
        && let TerminalTabKind::ExternalCli { session_id, .. } = &mut tab.kind
        && session_id.as_deref() != Some(sess_id.as_str())
    {
        if session_id.is_some() {
            tab.transcript_path = None;
        }
        *session_id = Some(sess_id.clone());
        let tab_proj_key = tab.project_key.clone();
        if let Some(entry) = state
            .plan_board_ui
            .board_sessions
            .iter_mut()
            .find(|s| s.terminal_id == msg.terminal_id)
        {
            entry.session_id = Some(sess_id);
        }
        save_roster_for_project(state, &tab_proj_key);
        changed = true;
    }
    if !skip_session_metadata
        && let Some(tp) = hook_transcript_path(&payload)
        && let Some(tab) = state.terminals.tabs.iter_mut().find(|t| {
            t.id == msg.terminal_id
                && t.generation == msg.generation
                && matches!(t.kind, TerminalTabKind::ExternalCli { .. })
        })
        && tab.transcript_path.as_ref() != Some(&tp)
    {
        tab.transcript_path = Some(tp);
    }

    let mut facts = hook_facts(cli, &payload);
    if msg.pre_tool_denied_reason.is_some() {
        facts.retain(|f| !matches!(f, HookFact::ExternalTool { .. }));
    }
    // Reset no-progress hops bilaterally for successful file-mutating PostToolUse BEFORE
    // applying hops from any inbox messages synchronously delivered on the same hook (matching HookServer).
    if !is_subagent_event
        && !state.worldlines.is_candidate_terminal(&msg.terminal_id)
        && selt_runtime::external_cli::activity::is_external_file_mutating_tool_success(&payload)
    {
        let tab_root = state
            .terminals
            .tabs
            .iter()
            .find(|t| t.id == msg.terminal_id)
            .and_then(|t| {
                state
                    .workspace
                    .projects()
                    .iter()
                    .find(|p| p.storage_key == t.project_key)
                    .map(|p| p.root.clone())
                    .or_else(|| (!t.cwd.as_os_str().is_empty()).then(|| t.cwd.clone()))
            });
        let rel_paths: Vec<String> =
            selt_runtime::external_cli::activity::hook_tool_paths(&payload)
                .into_iter()
                .filter_map(|raw| {
                    AppState::normalize_plan_rel_path_for_root(&raw, tab_root.as_deref())
                })
                .collect();
        state.record_terminal_disk_edit_progress(&msg.terminal_id, &rel_paths, false);
    }
    if !msg.delivered_inbox.is_empty() || !msg.undelivered_inbox.is_empty() {
        let disk_drained = msg.delivered_inbox.len() + msg.undelivered_inbox.len();
        let cur = state
            .plan_board_ui
            .external_inbox_on_disk
            .get(&msg.terminal_id)
            .copied()
            .unwrap_or(0);
        let next = cur.saturating_sub(disk_drained).max(msg.remaining_on_disk);
        if next == 0 {
            state
                .plan_board_ui
                .external_inbox_on_disk
                .remove(&msg.terminal_id);
        } else {
            state
                .plan_board_ui
                .external_inbox_on_disk
                .insert(msg.terminal_id.clone(), next);
        }
        if !msg.undelivered_inbox.is_empty() {
            state
                .plan_board_ui
                .external_pending_delivery
                .entry(msg.terminal_id.clone())
                .or_default()
                .extend(msg.undelivered_inbox.clone());
        }
        if !msg.delivered_inbox.is_empty() {
            // Update UI hops directly without pushing back into HookServer (HookServer
            // already recorded this transition atomically on the server thread).
            state.apply_external_inbox_hops(&msg.terminal_id, &msg.delivered_inbox, false);
        }
        changed = true;
    } else if let Some(on_disk) = msg.authoritative_on_disk {
        let last_enq = state
            .plan_board_ui
            .external_inbox_last_enqueued_at
            .get(&msg.terminal_id)
            .copied();
        let can_lower = match (msg.observed_at, last_enq) {
            (Some(obs), Some(enq)) => obs > enq,
            (Some(_), None) => true,
            (None, _) => false,
        };
        let cur = state
            .plan_board_ui
            .external_inbox_on_disk
            .get(&msg.terminal_id)
            .copied()
            .unwrap_or(0);
        let next = if can_lower { on_disk } else { cur.max(on_disk) };
        if next == 0 {
            state
                .plan_board_ui
                .external_inbox_on_disk
                .remove(&msg.terminal_id);
        } else {
            state
                .plan_board_ui
                .external_inbox_on_disk
                .insert(msg.terminal_id.clone(), next);
        }
    }
    let turn_start = !is_subagent_event && is_turn_start_hook(cli, &payload);
    if turn_start
        && let Some(tab) = state
            .terminals
            .tabs
            .iter_mut()
            .find(|t| t.id == msg.terminal_id && t.generation == msg.generation)
    {
        tab.user_input_dirty = false;
        tab.active_subagent_ids.clear();
        tab.active_subagent_meta.clear();
    }
    let has_session_end = !is_subagent_event
        && facts
            .iter()
            .any(|f| matches!(f, HookFact::ExternalSessionEnd));
    if has_session_end {
        if let Some(tab) = state
            .terminals
            .tabs
            .iter_mut()
            .find(|t| t.id == msg.terminal_id && t.generation == msg.generation)
        {
            tab.session_ending = true;
            tab.active_subagent_ids.clear();
            tab.active_subagent_meta.clear();
        }
        state
            .plan_board_ui
            .external_pending_submits
            .remove(&msg.terminal_id);
        state.terminals.activity.mark_exiting(&msg.terminal_id);
        state.release_agent_lease(&msg.terminal_id);
        let affected_claims = state
            .plan_board_ui
            .project_claims
            .release_auto_claims_for_terminal(&msg.terminal_id);
        for pk in affected_claims {
            state.persist_project_claims(&pk);
        }
        if let Some(entry) = state
            .plan_board_ui
            .board_sessions
            .iter_mut()
            .find(|s| s.terminal_id == msg.terminal_id)
            && matches!(
                entry.status,
                selt_runtime::plan_board::BoardSessionStatus::Working
                    | selt_runtime::plan_board::BoardSessionStatus::StandBy
            )
        {
            entry.status = selt_runtime::plan_board::BoardSessionStatus::Done;
            entry.waiting_on_tasks.clear();
        }
        state.clear_plan_wait_registration(&msg.terminal_id);
        state.wake_plan_waiters_for_exited_terminal(&msg.terminal_id, "exited");
        return true;
    }
    // Track background subagents (e.g. Muse's post-Stop `goal-reminder`) so their
    // tool calls cannot falsely flip an Idle main tab back into `Working`.
    if let Some(tab) = state
        .terminals
        .tabs
        .iter_mut()
        .find(|t| t.id == msg.terminal_id && t.generation == msg.generation)
    {
        for fact in &facts {
            match fact {
                HookFact::ExternalSubagentStart {
                    id,
                    agent_type,
                    description,
                    transcript_path,
                } => {
                    let key = id.clone().unwrap_or_else(|| "__anon__".to_string());
                    if tab.active_subagent_ids.len() < 64 || tab.active_subagent_ids.contains(&key)
                    {
                        tab.active_subagent_ids.insert(key.clone());
                        if agent_type.is_some()
                            || description.is_some()
                            || transcript_path.is_some()
                        {
                            tab.active_subagent_meta.insert(
                                key,
                                selt_terminal::state::ExternalSubagentMeta {
                                    agent_type: agent_type.clone(),
                                    description: description.clone(),
                                    transcript_path: transcript_path.clone(),
                                },
                            );
                        } else {
                            tab.active_subagent_meta.remove(&key);
                        }
                    }
                }
                HookFact::ExternalSubagentStop { id } => {
                    let key = id.as_deref().unwrap_or("__anon__");
                    tab.active_subagent_ids.remove(key);
                    tab.active_subagent_meta.remove(key);
                }
                HookFact::ExternalReady
                    if !is_subagent_event && event_name == Some("SessionStart") =>
                {
                    tab.active_subagent_ids.clear();
                    tab.active_subagent_meta.clear();
                }
                _ => {}
            }
        }
    }
    let session_ending = state
        .terminals
        .tabs
        .iter()
        .find(|t| t.id == msg.terminal_id && t.generation == msg.generation)
        .is_some_and(|t| t.session_ending);
    if msg.stop_continued && !session_ending {
        for fact in &mut facts {
            if matches!(fact, HookFact::ExternalStop) {
                *fact = HookFact::ExternalTurn;
            }
        }
    }
    let has_stop = !is_subagent_event
        && facts.iter().any(|f| {
            matches!(
                f,
                HookFact::ExternalStop
                    | HookFact::ExternalStopFailure
                    | HookFact::ExternalInterrupt
            )
        });
    let suppress_initial_idle = if has_stop {
        if let Some(tab) = state
            .terminals
            .tabs
            .iter_mut()
            .find(|t| t.id == msg.terminal_id && t.generation == msg.generation)
        {
            tab.suppress_initial_idle = false;
        }
        false
    } else {
        state
            .terminals
            .tabs
            .iter()
            .find(|t| t.id == msg.terminal_id && t.generation == msg.generation)
            .is_some_and(|t| t.suppress_initial_idle)
    };
    let suppress_idle_post_tool_turn =
        !was_run_active && matches!(event_name, Some("PostToolUse" | "PostToolUseFailure"));
    let suppress_idle_async_tool_start = !was_run_active && event_name == Some("ToolUseStart");
    let filtered_facts: Vec<HookFact> = facts
        .into_iter()
        .filter(|f| {
            if session_ending
                && matches!(
                    f,
                    HookFact::ExternalReady
                        | HookFact::ExternalTurn
                        | HookFact::ExternalStop
                        | HookFact::ExternalStopFailure
                        | HookFact::ExternalInterrupt
                )
            {
                return false;
            }
            if suppress_initial_idle && matches!(f, HookFact::ExternalReady) {
                return false;
            }
            if is_subagent_event
                && matches!(
                    f,
                    HookFact::ExternalReady
                        | HookFact::ExternalTurn
                        | HookFact::ExternalTool { .. }
                        | HookFact::ExternalToolEnd { .. }
                        | HookFact::ExternalPermission { .. }
                        | HookFact::ExternalPermissionClear { .. }
                        | HookFact::ExternalStop
                        | HookFact::ExternalStopFailure
                        | HookFact::ExternalInterrupt
                )
            {
                return false;
            }
            if suppress_idle_post_tool_turn && matches!(f, HookFact::ExternalTurn) {
                return false;
            }
            if suppress_idle_async_tool_start
                && matches!(f, HookFact::ExternalTurn | HookFact::ExternalTool { .. })
            {
                return false;
            }
            true
        })
        .collect();
    let events = hook_facts_to_sidecar_events(&msg.terminal_id, msg.generation, &filtered_facts);
    for ev in &events {
        state.terminals.activity.apply_sidecar_event(ev);
        state.handle_sidecar_workflow_event(ev);
        changed = true;
    }
    changed
}

pub(crate) fn poll_external_hooks(state: &mut AppState) -> bool {
    let msgs = state
        .hook_server
        .as_ref()
        .map(HookServer::drain)
        .unwrap_or_default();
    if msgs.is_empty() {
        return false;
    }
    let mut changed = false;
    for msg in &msgs {
        changed |= apply_external_hook_message(state, msg);
    }
    changed
}

pub(crate) fn drop_files_into_terminal(state: &mut AppState, paths: Vec<PathBuf>) {
    crate::terminal_images::handle_terminal_drop(state, paths);
}

pub(crate) fn handle_chooser_key(state: &mut AppState, event: &KeyEvent, tx: &mut Tx) -> bool {
    if !state.terminal_chooser.open {
        return false;
    }
    if let Some(chord) = crate::shortcuts::electron_to_rune_chord(
        crate::shortcuts::effective_shortcut(&state.prefs, "new-terminal"),
    ) && crate::menu::matches_chord(&chord, event, tx)
    {
        close_chooser_and_restore_focus(state, tx);
        return true;
    }
    if event.mods.cmd || event.mods.logo {
        return false;
    }
    let scroll_selected = |state: &AppState, tx: &mut Tx| {
        if let Some(item) = state.terminal_chooser.selected_item() {
            tx.scroll_into_view_in(
                "terminal-chooser-list",
                format!("terminal-chooser-item-{}", item.key),
            );
        }
    };
    match &event.key {
        Key::Escape => {
            close_chooser_and_restore_focus(state, tx);
        }
        Key::Down => {
            state.terminal_chooser.move_selection(1);
            scroll_selected(state, tx);
        }
        Key::Up => {
            state.terminal_chooser.move_selection(-1);
            scroll_selected(state, tx);
        }
        Key::Tab => {
            let step = if event.mods.shift { -1 } else { 1 };
            state.terminal_chooser.move_selection(step);
            scroll_selected(state, tx);
        }
        Key::Home => {
            state.terminal_chooser.select_first();
            scroll_selected(state, tx);
        }
        Key::End => {
            state.terminal_chooser.select_last();
            scroll_selected(state, tx);
        }
        Key::Enter => {
            if let Some(choice) = state.terminal_chooser.selected_item() {
                launch_terminal_choice(state, choice, tx);
            }
        }
        Key::Text(s) if s == " " => {
            if let Some(choice) = state.terminal_chooser.selected_item() {
                launch_terminal_choice(state, choice, tx);
            }
        }
        _ => {}
    }
    true
}

fn choice_row(choice: &TerminalChoice, is_selected: bool, p: SeltPalette) -> El {
    let (badge_bg, badge_fg) = match choice.kind {
        TerminalChoiceKind::CoreAgent => (p.accent.alpha(0.14), p.accent),
        TerminalChoiceKind::ExternalCli { .. } => (p.purple.alpha(0.14), p.purple),
        TerminalChoiceKind::Shell { .. } => (p.bg_raised, p.text_dim),
    };
    let owned = choice.clone();

    row()
        .key(format!("terminal-chooser-item-{}", choice.key))
        .role("menuitem")
        .label(choice.label.clone())
        .checked(is_selected)
        .focusable(true)
        .w_full()
        .h(50.0)
        .px(14.0)
        .center_y()
        .justify_between()
        .gap(10.0)
        .cursor(Cursor::Pointer)
        .fill(if is_selected {
            p.accent.alpha(0.08)
        } else {
            Color::TRANSPARENT
        })
        .hover(if is_selected {
            p.accent.alpha(0.11)
        } else {
            p.bg_hover.alpha(0.65)
        })
        .on_press(move |s: &mut AppState, tx: &mut Tx| {
            launch_terminal_choice(s, owned.clone(), tx);
        })
        .child(
            col()
                .grow(1.0)
                .min_w(0.0)
                .gap(2.0)
                .child(
                    text(choice.label.clone())
                        .font(TextStyle::new(
                            12.5,
                            if is_selected { 600.0 } else { 500.0 },
                        ))
                        .color(p.text)
                        .truncate()
                        .a11y_hidden(),
                )
                .child(
                    text(choice.description.clone())
                        .font(TextStyle::new(11.5, 400.0))
                        .color(p.text_dim)
                        .truncate()
                        .a11y_hidden(),
                ),
        )
        .child(
            el().h(18.0)
                .px(6.0)
                .shrink_by(0.0)
                .center()
                .radius(4.0)
                .fill(badge_bg)
                .child(
                    text(choice.badge)
                        .font(TextStyle::new(10.0, 600.0).mono())
                        .color(badge_fg)
                        .a11y_hidden(),
                ),
        )
}

fn chooser_section(
    section_key: &'static str,
    heading: &'static str,
    rows: &[(usize, &TerminalChoice)],
    selected: usize,
    p: SeltPalette,
) -> El {
    let mut group = col()
        .w_full()
        .min_w(0.0)
        .radius(radius::MD)
        .continuous_corners()
        .clip_rounded(radius::MD)
        .fill(p.bg_panel)
        .border(1.0, p.border.alpha(0.55));

    for (pos, (idx, item)) in rows.iter().enumerate() {
        if pos > 0 {
            group = group.child(
                el().key(format!("terminal-chooser-div-{idx}"))
                    .w_full()
                    .h(1.0)
                    .fill(p.border.alpha(0.45)),
            );
        }
        group = group.child(choice_row(item, *idx == selected, p));
    }

    col()
        .key(section_key)
        .w_full()
        .min_w(0.0)
        .gap(5.0)
        .child(
            el().w_full().px(4.0).child(
                text(heading)
                    .font(TextStyle::new(10.5, 600.0))
                    .color(p.text_dim.alpha(0.7)),
            ),
        )
        .child(group)
}

pub(crate) fn terminal_chooser_overlay(state: &AppState, p: SeltPalette) -> Option<El> {
    if !state.terminal_chooser.open {
        return None;
    }

    let mut agent_rows: Vec<(usize, &TerminalChoice)> = Vec::new();
    let mut shell_rows: Vec<(usize, &TerminalChoice)> = Vec::new();
    for (idx, item) in state.terminal_chooser.items.iter().enumerate() {
        match item.kind {
            TerminalChoiceKind::CoreAgent | TerminalChoiceKind::ExternalCli { .. } => {
                agent_rows.push((idx, item));
            }
            TerminalChoiceKind::Shell { .. } => {
                shell_rows.push((idx, item));
            }
        }
    }

    struct ChooserSection<'a> {
        key: &'static str,
        heading: &'static str,
        rows: &'a [(usize, &'a TerminalChoice)],
    }

    let ordered_sections = match state.terminal_chooser.mode {
        ChooserMode::Agents => [
            ChooserSection {
                key: "terminal-chooser-section-agents",
                heading: "AGENTS",
                rows: &agent_rows,
            },
            ChooserSection {
                key: "terminal-chooser-section-terminals",
                heading: "TERMINALS",
                rows: &shell_rows,
            },
        ],
        ChooserMode::Shells => [
            ChooserSection {
                key: "terminal-chooser-section-terminals",
                heading: "TERMINALS",
                rows: &shell_rows,
            },
            ChooserSection {
                key: "terminal-chooser-section-agents",
                heading: "AGENTS",
                rows: &agent_rows,
            },
        ],
    };

    let mut list = col()
        .key("terminal-chooser-list")
        .w_full()
        .max_h(460.0)
        .gap(12.0)
        .instant_changes()
        .scroll(ScrollSpec::default());

    for section in ordered_sections {
        if !section.rows.is_empty() {
            list = list.child(chooser_section(
                section.key,
                section.heading,
                section.rows,
                state.terminal_chooser.selected,
                p,
            ));
        }
    }

    let card = col()
        .key("terminal-chooser")
        .role("menu")
        .label("New session")
        .focusable(true)
        .autofocus()
        .modal_tx(true, |s: &mut AppState, tx: &mut Tx| {
            close_chooser_and_restore_focus(s, tx);
        })
        .modal_scope("app-modal-host")
        .on_key_preview(|s: &mut AppState, ev: &KeyEvent, tx: &mut Tx| {
            handle_chooser_key(s, ev, tx)
        })
        .on_key(|s: &mut AppState, ev: &KeyEvent, tx: &mut Tx| handle_chooser_key(s, ev, tx))
        .w(380.0)
        .radius(radius::LG)
        .continuous_corners()
        .clip_rounded(radius::LG)
        .fill(p.bg)
        .border(1.0, p.border)
        .child(
            row()
                .w_full()
                .h(42.0)
                .px(16.0)
                .center_y()
                .justify_between()
                .fill(p.bg_panel)
                .border_sides([0.0, 0.0, 1.0, 0.0], p.border.alpha(0.55))
                .child(
                    text("New Session")
                        .font(TextStyle::new(13.0, 600.0))
                        .color(p.text),
                )
                .child(
                    el().key("terminal-chooser-close")
                        .role("button")
                        .label("Close session chooser")
                        .focusable(true)
                        .h(22.0)
                        .px(7.0)
                        .shrink_by(0.0)
                        .center()
                        .radius(radius::SM)
                        .cursor(Cursor::Pointer)
                        .fill(p.bg_raised)
                        .hover(p.bg_hover)
                        .on_press(|s: &mut AppState, tx: &mut Tx| {
                            close_chooser_and_restore_focus(s, tx);
                        })
                        .child(
                            text("Esc")
                                .font(TextStyle::new(10.5, 500.0).mono())
                                .color(p.text_dim)
                                .a11y_hidden(),
                        ),
                ),
        )
        .child(el().w_full().padding(12.0).child(list));

    Some(
        el().key("terminal-chooser-backdrop")
            .absolute(0.0, 0.0)
            .w_full()
            .h_full()
            .center()
            .fill(Color::srgba(0x0000_0078))
            .child(card),
    )
}

pub(crate) fn resolve_core_agent_bin() -> Option<PathBuf> {
    if let Ok(raw) = std::env::var("SELT_CORE_BIN") {
        let trimmed = raw.trim();
        if !trimmed.is_empty() {
            let p = PathBuf::from(trimmed);
            if p.is_file() {
                return Some(p);
            }
        }
    }
    let bin_name = if cfg!(windows) {
        "selt-agent.exe"
    } else {
        "selt-agent"
    };
    let exe = std::env::current_exe().ok()?;
    let dir = exe.parent()?;
    let sibling = dir.join(bin_name);
    if sibling.is_file() {
        return Some(sibling);
    }
    // Unit test executables live in `target/debug/deps/`.
    let parent_sibling = dir.parent()?.join(bin_name);
    parent_sibling.is_file().then_some(parent_sibling)
}

impl AppState {
    pub(crate) fn spawn_core_agent(&mut self) {
        self.spawn_core_agent_with_resume(None, None, None, true);
    }

    pub(crate) fn spawn_worldline_candidate_agent(
        &mut self,
        cwd: PathBuf,
        label: selt_runtime::worldlines::WorldlineLabel,
        session_dir: Option<PathBuf>,
        initial_prompt: Option<&str>,
    ) -> Result<String, String> {
        let bin = resolve_core_agent_bin().ok_or_else(|| {
            "Could not locate selt-agent binary (build selt-agent or set SELT_CORE_BIN)".to_string()
        })?;
        let proj_key = self.active_project_key();
        static WL_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
        let seq = WL_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis())
            .unwrap_or(0);
        let session_id = format!("wl-{}-{}-{ms}-{seq}", label.as_str(), std::process::id());
        let perms_file = selt_runtime::permissions_store::permissions_file_path(
            self.workspace.data_dir(),
            &proj_key,
        );
        let mut extra_env = vec![
            ("SELT_CORE_SESSION_ID".to_string(), session_id.clone()),
            (
                "SELT_PERMISSIONS_FILE".to_string(),
                perms_file.to_string_lossy().into_owned(),
            ),
            (
                selt_shared::subagent_wire::WORLDLINE_CANDIDATE_ENV.to_string(),
                "1".to_string(),
            ),
            (
                "SELT_WORLDLINE_LABEL".to_string(),
                label.as_str().to_string(),
            ),
        ];
        if let Some(ref sdir) = session_dir {
            extra_env.push((
                "SELT_WORLDLINE_SESSION_DIR".to_string(),
                sdir.to_string_lossy().into_owned(),
            ));
            extra_env.push((
                "SELT_CORE_SESSION_DIR".to_string(),
                sdir.to_string_lossy().into_owned(),
            ));
        }
        if let Some(prompt) = initial_prompt
            && !prompt.trim().is_empty()
        {
            extra_env.push(("SELT_INITIAL_PROMPT".to_string(), prompt.to_string()));
        }
        extra_env.extend(self.cli_env_vars_for_project(&proj_key));
        if let Some(recent) = self.prefs.recent_models.first() {
            extra_env.push(("SELT_CORE_PROVIDER".to_string(), recent.provider.clone()));
            extra_env.push(("SELT_CORE_MODEL".to_string(), recent.model.clone()));
        }
        if let Some(eff) = &self.prefs.default_effort {
            extra_env.push(("SELT_CORE_EFFORT".to_string(), eff.clone()));
        }
        let mut args = vec![
            "--cwd".to_string(),
            cwd.to_string_lossy().into_owned(),
            "--permissions".to_string(),
            self.prefs.default_permissions.as_str().to_string(),
        ];
        if !self.prefs.show_thinking {
            args.push("--hide-thinking".to_string());
        }
        let session_file = session_dir.map(|d| d.join("current").join("session.jsonl"));
        let tid = self
            .terminals
            .spawn_agent(
                cwd,
                bin.to_string_lossy().into_owned(),
                args,
                extra_env,
                Some(session_id),
                session_file,
            )
            .map_err(|e| e.to_string())?;
        if let Some(tab) = self.terminals.tabs.iter_mut().find(|t| t.id == tid) {
            tab.title = format!("Candidate {}", label.as_str());
            tab.custom_title = true;
        }
        self.show_terminal = true;
        Ok(tid)
    }

    pub(crate) fn begin_terminal_tab_rename(&mut self, idx: usize, tx: &mut Tx) {
        self.active_pane = ActivePane::Terminal;
        self.context_menu = None;
        if self.terminals.start_tab_rename(idx) {
            tx.focus("terminal-tab-rename-input", false);
        }
    }

    pub(crate) fn commit_terminal_tab_rename(&mut self, tx: &mut Tx) {
        if let Some((idx, new_name)) = self.terminals.commit_tab_rename()
            && let Some(tab) = self.terminals.tabs.get(idx)
        {
            let tab_id = tab.id.clone();
            let proj_key = tab.project_key.clone();
            let session_file = match &tab.kind {
                TerminalTabKind::Agent { session_file, .. } => session_file.clone(),
                _ => None,
            };
            if let Some(entry) = self
                .plan_board_ui
                .board_sessions
                .iter_mut()
                .find(|s| s.terminal_id == tab_id)
            {
                entry.title = new_name.clone();
            }
            save_roster_for_project(self, &proj_key);
            persist_agent_session_meta(
                self.bg_wake.is_some(),
                session_file.as_deref(),
                new_name,
                true,
            );
        }
        self.focus_terminal_if_visible(tx);
    }

    pub(crate) fn cancel_terminal_tab_rename(&mut self, tx: &mut Tx) {
        self.terminals.cancel_tab_rename();
        self.focus_terminal_if_visible(tx);
    }

    pub(crate) fn spawn_core_agent_with_resume(
        &mut self,
        cwd_override: Option<PathBuf>,
        resume_session_id: Option<String>,
        resume_session_file: Option<PathBuf>,
        persist_roster: bool,
    ) {
        let _ = self.spawn_core_agent_configured(
            cwd_override,
            None,
            None,
            resume_session_id,
            resume_session_file,
            None,
            None,
            None,
            None,
            None,
            true,
            persist_roster,
        );
    }

    pub(crate) fn resolve_delegated_handoff_overrides(
        &self,
        provider_override: Option<String>,
        model_override: Option<String>,
        effort_override: Option<String>,
        use_delegated_defaults: bool,
    ) -> (Option<String>, Option<String>, Option<String>) {
        if !use_delegated_defaults {
            return (provider_override, model_override, effort_override);
        }
        let (provider, model) = if provider_override.is_none() && model_override.is_none() {
            let parsed = self
                .prefs
                .subagent_model
                .as_deref()
                .and_then(selt_agent::prefs::parse_qualified_provider_model);
            match parsed {
                Some((prov, model)) => {
                    let allowed = if self.bg_wake.is_some() {
                        selt_agent::prefs::default_provider_has_credential(prov)
                    } else {
                        true
                    };
                    if allowed {
                        (Some(prov.as_str().to_string()), Some(model))
                    } else {
                        (None, None)
                    }
                }
                None => (None, None),
            }
        } else {
            (provider_override, model_override)
        };
        let effort = effort_override.or_else(|| self.prefs.subagent_effort.clone());
        (provider, model, effort)
    }

    pub(crate) fn spawn_core_agent_handoff(
        &mut self,
        opts: CoreAgentHandoffOpts,
    ) -> Result<(String, String), String> {
        let source_tid_for_parent = opts.source_terminal_id.clone();
        let source_sid_for_parent = opts.source_session_id;
        let notify_parent = opts.notify_parent;
        let (provider_override, model_override, effort_override) = self
            .resolve_delegated_handoff_overrides(
                opts.provider_override,
                opts.model_override,
                opts.effort_override,
                opts.use_delegated_defaults,
            );
        let target_proj = opts
            .project_key_override
            .clone()
            .unwrap_or_else(|| self.active_project_key());
        let mut initial_prompt = opts.initial_prompt;
        self.ensure_board_notes_loaded_for_project(&target_proj);
        let effective_sessions = self.effective_board_sessions_for_project(&target_proj);
        let plan_tasks = self.load_plan_tasks_for_project(&target_proj);
        if let Some(ctx) = selt_runtime::plan_board::format_board_peers_context(
            &effective_sessions,
            &self.plan_board_ui.board_notes,
            &plan_tasks,
            &target_proj,
            None,
        ) {
            initial_prompt.push_str("\n\n");
            initial_prompt.push_str(&ctx);
        }
        let (term_id, session_id) = self.spawn_core_agent_configured(
            opts.cwd_override,
            opts.project_key_override,
            opts.source_terminal_id,
            None,
            None,
            provider_override,
            model_override,
            effort_override,
            Some(initial_prompt),
            opts.title_override,
            opts.focus,
            true,
        )?;
        if notify_parent {
            let mut tab_meta: Option<(String, String)> = None;
            let parent_tid_opt = source_tid_for_parent.filter(|p| p != &term_id);
            if let Some(tab) = self.terminals.tabs.iter_mut().find(|t| t.id == term_id) {
                if let Some(parent_tid) = parent_tid_opt.clone() {
                    tab.handoff_parent = Some(selt_terminal::state::TerminalHandoffParent {
                        terminal_id: parent_tid,
                        session_id: source_sid_for_parent,
                        notify_on_settle: true,
                    });
                }
                tab_meta = Some((tab.title.clone(), tab.project_key.clone()));
            }
            if let Some((entry_title, entry_project)) = tab_meta {
                self.plan_board_ui
                    .board_sessions
                    .retain(|s| s.terminal_id != term_id);
                self.plan_board_ui.board_sessions.push(
                    selt_runtime::plan_board::BoardSessionEntry {
                        terminal_id: term_id.clone(),
                        project_key: entry_project,
                        session_id: Some(session_id.clone()),
                        title: entry_title,
                        parent_terminal_id: parent_tid_opt,
                        task_text: None,
                        paths: Vec::new(),
                        status: selt_runtime::plan_board::BoardSessionStatus::Working,
                        waiting_on_tasks: Vec::new(),
                        messageable: true,
                    },
                );
            }
        }
        Ok((term_id, session_id))
    }

    #[allow(clippy::too_many_arguments)]
    fn spawn_core_agent_configured(
        &mut self,
        cwd_override: Option<PathBuf>,
        project_key_override: Option<String>,
        source_terminal_id: Option<String>,
        resume_session_id: Option<String>,
        resume_session_file: Option<PathBuf>,
        provider_override: Option<String>,
        model_override: Option<String>,
        effort_override: Option<String>,
        initial_prompt: Option<String>,
        title_override: Option<String>,
        focus: bool,
        persist_roster: bool,
    ) -> Result<(String, String), String> {
        let Some(bin) = resolve_core_agent_bin() else {
            let err = "Could not locate selt-agent binary (build selt-agent or set SELT_CORE_BIN)"
                .to_string();
            self.push_toast(crate::notifications::ToastTone::Error, err.clone());
            return Err(err);
        };
        self.spawn_core_agent_with_bin(
            bin,
            cwd_override,
            project_key_override,
            source_terminal_id,
            resume_session_id,
            resume_session_file,
            provider_override,
            model_override,
            effort_override,
            initial_prompt,
            title_override,
            focus,
            persist_roster,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn spawn_core_agent_with_bin(
        &mut self,
        bin: PathBuf,
        cwd_override: Option<PathBuf>,
        project_key_override: Option<String>,
        source_terminal_id: Option<String>,
        resume_session_id: Option<String>,
        resume_session_file: Option<PathBuf>,
        provider_override: Option<String>,
        model_override: Option<String>,
        effort_override: Option<String>,
        initial_prompt: Option<String>,
        title_override: Option<String>,
        focus: bool,
        persist_roster: bool,
    ) -> Result<(String, String), String> {
        let cwd = cwd_override.unwrap_or_else(|| self.default_terminal_cwd());
        let active_proj_key = self.active_project_key();
        let proj_key = project_key_override.unwrap_or_else(|| active_proj_key.clone());
        let is_active_project = proj_key == active_proj_key;
        let effective_focus = focus && is_active_project;
        static SESSION_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
        let session_id = resume_session_id.unwrap_or_else(|| {
            let seq = SESSION_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let ms = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_millis())
                .unwrap_or(0);
            format!("core-{}-{ms}-{seq}", std::process::id())
        });
        let session_file = resume_session_file.or_else(|| {
            std::env::var_os("HOME")
                .filter(|h| !h.is_empty())
                .map(|home| {
                    PathBuf::from(home)
                        .join(".selt")
                        .join("agent-sessions")
                        .join(&proj_key)
                        .join(&session_id)
                        .join("current")
                        .join("session.jsonl")
                })
        });
        let perms_file = selt_runtime::permissions_store::permissions_file_path(
            self.workspace.data_dir(),
            &proj_key,
        );
        let mut extra_env = vec![
            ("SELT_CORE_SESSION_ID".to_string(), session_id.clone()),
            (
                "SELT_PERMISSIONS_FILE".to_string(),
                perms_file.to_string_lossy().into_owned(),
            ),
            (
                "SELT_DATA_DIR".to_string(),
                self.workspace.data_dir().to_string_lossy().into_owned(),
            ),
        ];
        extra_env.extend(self.cli_env_vars_for_project(&proj_key));
        let explicit_name = title_override.as_deref().and_then(normalize_session_name);
        if let Some(ref name) = explicit_name {
            extra_env.push(("SELT_SESSION_TITLE".to_string(), name.clone()));
        }
        let initial_prompt_for_title = initial_prompt.clone();
        if let Some(prompt) = initial_prompt.filter(|p| !p.trim().is_empty()) {
            extra_env.push(("SELT_INITIAL_PROMPT".to_string(), prompt));
        }
        let resuming = session_file.as_ref().is_some_and(|f| f.is_file());
        if let Some(ref file) = session_file {
            extra_env.push((
                "SELT_CORE_SESSION_FILE".to_string(),
                file.to_string_lossy().into_owned(),
            ));
            if resuming {
                extra_env.push(("SELT_CORE_RESUME".to_string(), "1".to_string()));
            }
        }
        // Always forward explicit overrides (including when resuming, so older session files
        // without a `Settings` record still restore their roster model). Fall back to the
        // source/active agent tab's model/effort and `prefs` strictly for fresh sessions.
        let (resolved_provider, resolved_model, resolved_effort) = if !resuming {
            let active_agent_act = source_terminal_id
                .as_deref()
                .and_then(|tid| self.terminals.activity.activity_for(tid))
                .or_else(|| {
                    is_active_project
                        .then(|| {
                            self.terminals
                                .active_tab()
                                .filter(|t| matches!(t.kind, TerminalTabKind::Agent { .. }))
                                .and_then(|t| self.terminals.activity.activity_for(&t.id))
                        })
                        .flatten()
                });
            let inherited_model: Option<(String, String)> = active_agent_act
                .and_then(|a| a.model.as_deref())
                .and_then(|raw| raw.split_once('/'))
                .filter(|(p, m)| !p.trim().is_empty() && !m.trim().is_empty())
                .map(|(p, m)| (p.trim().to_string(), m.trim().to_string()))
                .or_else(|| {
                    self.prefs
                        .recent_models
                        .first()
                        .map(|r| (r.provider.clone(), r.model.clone()))
                });
            (
                provider_override.or_else(|| inherited_model.as_ref().map(|(p, _)| p.clone())),
                model_override.or_else(|| inherited_model.as_ref().map(|(_, m)| m.clone())),
                effort_override
                    .or_else(|| active_agent_act.and_then(|a| a.thinking_level.clone()))
                    .or_else(|| self.prefs.default_effort.clone()),
            )
        } else {
            (provider_override, model_override, effort_override)
        };
        if let Some(prov) = resolved_provider {
            extra_env.push(("SELT_CORE_PROVIDER".to_string(), prov));
        }
        if let Some(model) = resolved_model {
            extra_env.push(("SELT_CORE_MODEL".to_string(), model));
        }
        if let Some(eff) = resolved_effort {
            extra_env.push(("SELT_CORE_EFFORT".to_string(), eff));
        }

        let mut args = vec![
            "--cwd".to_string(),
            cwd.to_string_lossy().into_owned(),
            "--permissions".to_string(),
            self.prefs.default_permissions.as_str().to_string(),
        ];
        if !self.prefs.show_thinking {
            args.push("--hide-thinking".to_string());
        }
        let prev_active = self.terminals.active;
        let claim_root = self.session_claim_root(session_file.as_deref());
        match self.terminals.spawn_agent(
            cwd,
            bin.to_string_lossy().into_owned(),
            args,
            extra_env,
            Some(session_id.clone()),
            session_file,
        ) {
            Ok(term_id) => {
                if let Some(root) = claim_root {
                    let _ = selt_runtime::session_retention::SessionRetentionOwner::new(root)
                        .acquire_claim(&session_id, &term_id);
                }
                let bundle_dir = self
                    .terminals
                    .tabs
                    .iter()
                    .find(|t| t.id == term_id)
                    .and_then(|tab| match &tab.kind {
                        TerminalTabKind::Agent { session_file, .. } => session_file
                            .as_deref()
                            .and_then(session_bundle_dir_from_file),
                        _ => None,
                    });
                let (resolved_title, resolved_custom) = if let Some(ref name) = explicit_name {
                    let sfile = self
                        .terminals
                        .tabs
                        .iter()
                        .find(|t| t.id == term_id)
                        .and_then(|tab| match &tab.kind {
                            TerminalTabKind::Agent { session_file, .. } => session_file.clone(),
                            _ => None,
                        });
                    persist_agent_session_meta(
                        self.bg_wake.is_some(),
                        sfile.as_deref(),
                        name.clone(),
                        true,
                    );
                    (name.clone(), true)
                } else if let Some(meta) = bundle_dir.as_deref().and_then(read_session_meta) {
                    (meta.name, meta.custom)
                } else if resuming
                    && let Some(derived) = bundle_dir
                        .as_deref()
                        .and_then(read_first_user_prompt_from_bundle)
                        .and_then(|p| derive_session_name_from_prompt(&p))
                {
                    (derived, false)
                } else if let Some(derived) = initial_prompt_for_title
                    .as_deref()
                    .and_then(derive_session_name_from_prompt)
                {
                    (derived, false)
                } else {
                    (
                        self.terminals
                            .next_default_session_title(&proj_key, Some(&term_id)),
                        false,
                    )
                };
                if let Some(tab) = self.terminals.tabs.iter_mut().find(|t| t.id == term_id) {
                    tab.project_key = proj_key.clone();
                    tab.title = resolved_title;
                    tab.custom_title = resolved_custom;
                }
                if !effective_focus && (!is_active_project || prev_active.is_some()) {
                    self.terminals.active = prev_active;
                }
                if persist_roster {
                    save_roster_for_project(self, &proj_key);
                }
                if is_active_project {
                    self.show_terminal = true;
                    if effective_focus {
                        self.active_pane = ActivePane::Terminal;
                        self.set_terminal_fullscreen(false);
                    }
                } else if !title_override
                    .as_deref()
                    .is_some_and(|t| t.starts_with("⏰ "))
                {
                    self.push_toast(
                        crate::notifications::ToastTone::Info,
                        "Handed off new Agent session in background project",
                    );
                }
                Ok((term_id, session_id))
            }
            Err(err) => {
                let msg = format!("Agent failed: {err}");
                if is_active_project {
                    self.push_toast(crate::notifications::ToastTone::Error, msg.clone());
                }
                Err(msg)
            }
        }
    }
}
