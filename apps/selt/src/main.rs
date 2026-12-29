//! Selt desktop shell rendered natively via `anomalyco/rune`.

#![forbid(unsafe_code)]

mod activity_pane;
mod app;
mod app_update_ui;
mod bg_ops;
mod checks_panel;
mod cli_bridge;
mod commands;
mod commit_modal;
mod context_menu;
mod copy_button;
mod explorer;
mod explorer_content;
mod explorer_kbd;
mod explorer_ops;
mod external_inbox;
mod github_modal;
mod hooks;
mod layout;
mod menu;
mod notifications;
mod palette;
mod palette_view;
mod plan_board_panel;
mod plan_board_view;
mod plan_board_workers;
mod preview;
mod preview_ops;
mod project_claims_ipc;
mod project_rail;
mod qr_code;
mod review_diff;
mod review_panel;
mod right_rail;
mod scenes;
mod schedules_panel;
mod schedules_runner;
mod secret_broker;
mod session_messaging;
mod settings;
mod settings_companion;
mod settings_mcp;
mod settings_mcp_ops;
mod settings_memories;
mod settings_models;
mod settings_sounds;
mod settings_tabs;
mod shortcuts;
mod subagent_inspector;
mod terminal_chooser;
mod terminal_images;
mod theme;
mod timeline_bar;
mod topbar;
mod unsaved;
mod worldlines_evidence_view;
mod worldlines_panel;

#[cfg(test)]
mod tests;
#[cfg(test)]
mod tests_block_a;
#[cfg(test)]
mod tests_block_b;
#[cfg(test)]
mod tests_block_d;
#[cfg(test)]
mod tests_block_e;
#[cfg(test)]
mod tests_block_f;
#[cfg(test)]
mod tests_block_g;
#[cfg(test)]
mod tests_block_h;
#[cfg(test)]
mod tests_checks;
#[cfg(test)]
mod tests_p2c;
#[cfg(test)]
mod tests_parity;
#[cfg(test)]
mod tests_plan_board;
#[cfg(test)]
mod tests_responsive;
#[cfg(test)]
mod tests_review;
#[cfg(test)]
mod tests_sessions;
#[cfg(test)]
mod tests_subagent_inspector;
#[cfg(test)]
mod tests_worldlines;

use rune::{App, AppSpec, Cx, El, Ime, Key, KeyEvent, QuitResponse, Titlebar, Tx, Waker, col, row};
use selt_editor::view::editor_pane;
use selt_shared::preferences::ThemeId;
use selt_terminal::state::TerminalLayout;
use selt_terminal::view::{terminal_pane_with_footer, terminal_pane_with_prefix};

use activity_pane::activity_pane;
use app::{ActiveModal, ActivePane, AppState, RightPane};
use checks_panel::checks_pane;
use context_menu::context_menu_overlay;
use explorer::{ExplorerProps, files_panel, project_rail};
use explorer_content::explorer_content_section;
use hooks::{
    editor_hooks, explorer_content_hooks, explorer_hooks, palette_hooks, preview_hooks,
    shell_hooks, terminal_hooks, topbar_hooks,
};
use layout::{explorer_divider, main_split_divider, status_bar, wrap_split_pane};
use menu::attach_native_menus;
use palette::{PaletteMode, palette_overlay};
use plan_board_panel::plan_board_pane;
use preview::{PreviewProps, web_preview_pane};
use review_panel::review_pane;
use schedules_panel::schedules_pane;
use theme::palette;
use topbar::{TOPBAR_HEIGHT, TopbarProps, topbar, topbar_popovers};
use worldlines_panel::worldlines_pane;

fn view(state: &AppState, cx: &mut Cx<AppState>) -> El {
    let p = palette(state.prefs.theme);
    cx.caption_color(p.text);
    let chrome_insets = cx.chrome_insets();
    let attention_items = notifications::collect_attention_entries(state);
    let project_counts: Vec<(usize, usize)> = state
        .workspace
        .projects()
        .iter()
        .map(|proj| notifications::project_work_counts(state, &proj.storage_key, &attention_items))
        .collect();
    let general_counts =
        notifications::project_work_counts(state, unsaved::GENERAL_WORKSPACE_KEY, &attention_items);
    let project_name = state
        .workspace
        .active_project()
        .map(|proj| proj.name.as_str())
        .or(Some("General"));
    let active_file = state.editor.active_tab().map(|tab| tab.rel_path.as_str());
    let omnibar_shortcut = shortcuts::format_platform_shortcut(shortcuts::effective_shortcut(
        &state.prefs,
        "command-palette",
    ));

    let tb_props = TopbarProps {
        chrome_insets,
        project_name,
        branch: state.active_branch.as_deref(),
        show_explorer: state.show_explorer,
        attention_count: attention_items.len(),
        attention_items: &attention_items,
        attention_open: state.active_modal == ActiveModal::Attention,
        omnibar_shortcut,
    };
    let tb_hooks = topbar_hooks();

    let mut workspace = row().w_full().grow(1.0).min_h(0.0).gap(6.0);

    if !state.terminal_fullscreen {
        let cut_rel_path = state
            .explorer_clipboard
            .as_ref()
            .filter(|clip| clip.cut && state.active_root().as_ref() == Some(&clip.project_root))
            .map(|clip| clip.rel_path.as_str());
        let ex_props = ExplorerProps {
            projects: state.workspace.projects(),
            active_project: state.workspace.active_index(),
            active_file,
            selected_rel: state.explorer_kbd.selected_rel.as_deref(),
            expanded_dirs: &state.expanded_dirs,
            filter_edit: &state.explorer_filter,
            new_entry_kind: state.new_entry_kind,
            new_entry_edit: &state.new_entry_input,
            rename_target: state.rename_target.as_ref(),
            rename_edit: &state.rename_input,
            pending_delete: state.pending_delete.as_ref(),
            cut_rel_path,
            tree: &state.cached_tree,
            tree_scroll_y: state.explorer_scroll_y,
            tree_viewport_h: state.explorer_viewport_h,
            project_counts: &project_counts,
            general_counts,
        };
        let ex_hooks = explorer_hooks();
        workspace = workspace.child(project_rail(&ex_props, p, &ex_hooks));
        if state.show_explorer {
            let content_section =
                explorer_content_section(&state.explorer_content, p, &explorer_content_hooks());
            workspace = workspace
                .child(files_panel(
                    &ex_props,
                    content_section,
                    state.explorer_width,
                    p,
                    &ex_hooks,
                ))
                .child(explorer_divider(p));
        }
    }

    let term_el = if state.show_terminal || state.terminal_fullscreen {
        let footer = if state.terminal_fullscreen {
            None
        } else {
            activity_pane(state, p)
        };
        Some(terminal_pane_with_footer(
            state,
            state.prefs.theme,
            &terminal_hooks(),
            footer,
        ))
    } else {
        None
    };
    let ed_el = if state.terminal_fullscreen {
        None
    } else {
        match state.right_pane {
            RightPane::Preview => Some(web_preview_pane(
                PreviewProps {
                    previews: &state.previews,
                    pixels: &state.preview_pixels,
                    url_edit: &state.preview_url_input,
                    note_edit: &state.preview_note_input,
                    errors_note_edit: &state.preview_errors_note_input,
                    errors_open: state.preview_errors_open,
                    more_open: state.preview_more_open,
                    include_errors: state.preview_include_errors,
                    inspect_drag: state.preview_inspect_drag,
                    drawer_tab: state.preview_drawer_tab,
                    drawer_filter: &state.preview_drawer_filter,
                    confirm_clear_site: state.preview_confirm_clear_site.as_deref(),
                    expanded_log: state.preview_expanded_log,
                    expanded: !state.show_terminal,
                    is_high_contrast: state.prefs.theme == ThemeId::HighContrast,
                    tier: state.right_pane_tier(),
                    pane_height: state.right_pane_span[1],
                },
                p,
                &preview_hooks(),
            )),
            RightPane::Schedules => Some(schedules_pane(state, p)),
            RightPane::PlanBoard => Some(plan_board_pane(state, p)),
            RightPane::Worldlines => Some(worldlines_pane(state, p)),
            RightPane::Checks => Some(checks_pane(state, p)),
            RightPane::Review => Some(review_pane(state, p)),
            RightPane::Editor => Some(editor_pane(state, state.prefs.theme, &editor_hooks())),
            RightPane::Shell => Some(terminal_pane_with_prefix(
                state,
                state.prefs.theme,
                &shell_hooks(),
                None,
                "shell-",
            )),
            RightPane::None => None,
        }
    };

    let is_horizontal = matches!(
        state.terminals.layout,
        TerminalLayout::Left | TerminalLayout::Right
    );
    let mut panes = if is_horizontal { row() } else { col() }
        .key("main-panes")
        .grow(1.0)
        .min_w(0.0)
        .min_h(0.0)
        .h_full()
        .gap(2.0)
        .on_layout_tx(|s: &mut AppState, rect: [f32; 4], _| {
            s.main_panes_span = [rect[2], rect[3]];
        });

    if state.terminal_fullscreen {
        if let Some(t) = term_el {
            panes = panes.child(wrap_split_pane("split-term-full", is_horizontal, 100.0, t));
        }
    } else {
        let ratio = state.split_ratio.clamp(0.20, 0.80);
        match (term_el, ed_el) {
            (Some(t), Some(e)) => {
                let (first_key, first_el, second_key, second_el) = match state.terminals.layout {
                    TerminalLayout::Left | TerminalLayout::Top => {
                        ("split-term", t, "split-right", e)
                    }
                    TerminalLayout::Right | TerminalLayout::Bottom => {
                        ("split-right", e, "split-term", t)
                    }
                };
                panes = panes
                    .child(wrap_split_pane(
                        first_key,
                        is_horizontal,
                        ratio * 100.0,
                        first_el,
                    ))
                    .child(main_split_divider(is_horizontal, p))
                    .child(wrap_split_pane(
                        second_key,
                        is_horizontal,
                        (1.0 - ratio) * 100.0,
                        second_el,
                    ));
            }
            (Some(t), None) => {
                panes = panes.child(wrap_split_pane("split-term", is_horizontal, 100.0, t));
            }
            (None, Some(e)) => {
                panes = panes.child(wrap_split_pane("split-right", is_horizontal, 100.0, e));
            }
            (None, None) => {}
        }
    }
    workspace = workspace.child(panes);
    if !state.terminal_fullscreen {
        workspace = workspace.child(right_rail::right_rail(state, &attention_items, p));
    }

    let body = col()
        .w_full()
        .grow(1.0)
        .min_h(0.0)
        .px(6.0)
        .pb(6.0)
        .gap(6.0)
        .child(workspace)
        .child(status_bar(state, attention_items.len(), p));

    let mut root = col()
        .w_full()
        .h_full()
        .fill(p.chassis)
        .on_window_focus(|s: &mut AppState, focused, tx| {
            let prev = s.window_focused;
            s.window_focused = focused;
            if !focused {
                s.terminals.end_selection_drag();
                s.shells.end_selection_drag();
            }
            let mut cleared_toast = false;
            if focused {
                if s.active_modal == ActiveModal::Settings {
                    selt_runtime::os_notify::refresh_os_notification_status();
                }
                cleared_toast = s.clear_focused_toasts();
                if !prev {
                    s.refresh_git_review_status();
                }
            }
            let mut focused_terminal = false;
            if focused && hooks::terminal_accepts_ime(s) && !s.has_focused_text_input() {
                s.focus_terminal_if_visible(tx);
                focused_terminal = true;
            } else if focused && hooks::shell_accepts_ime(s) && !s.has_focused_text_input() {
                tx.focus_when_shown("shell-terminal-viewport", false);
                focused_terminal = true;
            }
            if !focused_terminal && (prev == focused || !cleared_toast) {
                tx.live_only();
            }
        })
        .on_layout_tx(|s: &mut AppState, rect: [f32; 4], _| {
            s.window_span = [rect[2], rect[3]];
        });

    let mut modal_host = col()
        .key("app-modal-host")
        .w_full()
        .h_full()
        .child(topbar(
            TopbarProps {
                chrome_insets: tb_props.chrome_insets,
                project_name: tb_props.project_name,
                branch: tb_props.branch,
                show_explorer: tb_props.show_explorer,
                attention_count: tb_props.attention_count,
                attention_items: tb_props.attention_items,
                attention_open: tb_props.attention_open,
                omnibar_shortcut: tb_props.omnibar_shortcut.clone(),
            },
            p,
            &tb_hooks,
        ))
        .child(body);

    if let Some(popover) = topbar_popovers(tb_props, p, &tb_hooks) {
        modal_host = modal_host.child(popover);
    }
    if let Some(modal) = settings::settings_overlay(state, p) {
        modal_host = modal_host.child(modal);
    }
    if let Some(modal) = github_modal::github_intake_overlay(state, p) {
        modal_host = modal_host.child(modal);
    }
    if let Some(modal) = commit_modal::commit_message_overlay(state, p) {
        modal_host = modal_host.child(modal);
    }
    if let Some(overlay) =
        palette_overlay(&state.palette, &state.prefs.shortcuts, p, &palette_hooks())
    {
        modal_host = modal_host.child(overlay);
    }
    if let Some(chooser) = terminal_chooser::terminal_chooser_overlay(state, p) {
        modal_host = modal_host.child(chooser);
    }
    if let Some(inspector) = subagent_inspector::subagent_inspector_overlay(state, p) {
        modal_host = modal_host.child(inspector);
    }
    if let Some(unsaved) = unsaved::unsaved_confirm_overlay(state, p) {
        modal_host = modal_host.child(unsaved);
    }

    root = root.child(modal_host);
    if let Some(stack) = notifications::stacked_toasts_overlay(state, p) {
        root = root.child(stack);
    }
    if let Some(menu) = &state.context_menu {
        root = root.child(context_menu_overlay(menu, state.window_span, p));
    }
    root
}

fn is_primary_shortcut_chord(event: &KeyEvent) -> bool {
    let primary = if cfg!(target_os = "macos") {
        event.mods.cmd
    } else {
        event.mods.ctrl
    };
    primary || matches!(event.key, Key::Command(_))
}

fn handle_global_key(state: &mut AppState, event: &KeyEvent, tx: &mut Tx) -> bool {
    if state.active_modal == ActiveModal::Settings
        && state.settings_tab == settings::SettingsTab::Shortcuts
        && state.shortcut_recorder.command.is_some()
    {
        return shortcuts::handle_shortcut_record_key(state, event);
    }
    state.sync_active_pane_from_focus();
    if state.active_modal == ActiveModal::Github {
        if matches!(event.key, Key::Escape) {
            state.close_github_modal();
            return true;
        }
        return is_primary_shortcut_chord(event) && !shortcuts::is_standard_edit_chord(event);
    }
    if state.active_modal == ActiveModal::Commit {
        if matches!(event.key, Key::Escape) {
            state.close_commit_modal();
            return true;
        }
        return is_primary_shortcut_chord(event) && !shortcuts::is_standard_edit_chord(event);
    }
    if state.pending_unsaved.is_some() {
        if matches!(event.key, Key::Escape) {
            state.pending_unsaved = None;
            return true;
        }
        return is_primary_shortcut_chord(event);
    }
    if state.terminal_chooser.open {
        return terminal_chooser::handle_chooser_key(state, event, tx);
    }
    if state.subagent_inspector.open || state.active_modal == ActiveModal::SubagentInspector {
        return subagent_inspector::handle_inspector_key(state, event, tx);
    }
    if matches!(event.key, Key::Escape) {
        if state.context_menu.is_some() {
            state.context_menu = None;
            return true;
        }
        if state.palette.open {
            state.close_palette();
            return true;
        }
        if state.active_modal == ActiveModal::Settings {
            state.handle_settings_escape();
            return true;
        }
        if state.active_modal == ActiveModal::Attention {
            state.close_active_modal();
            return true;
        }
        if state.right_pane == RightPane::Preview && !state.terminal_fullscreen {
            let cleared_confirm = state.preview_confirm_clear_site.take().is_some();
            if state.preview_url_input.focused {
                let restored = state
                    .previews
                    .active_session()
                    .map(|s| s.state.url.as_str())
                    .filter(|u| !u.is_empty() && *u != "about:blank")
                    .unwrap_or("http://localhost:3000")
                    .to_string();
                state.preview_url_input.replace_text(restored);
                state.preview_url_input.focused = false;
                tx.focus("preview-canvas", false);
                return true;
            }
            if let Some((pid, true)) = state
                .previews
                .active_session()
                .map(|s| (s.state.preview_id.clone(), s.state.inspect))
            {
                let _ = state.previews.set_inspect(&pid, false);
                state.preview_inspect_drag = None;
                return true;
            }
            if state.active_pane == ActivePane::Preview
                && !state.has_focused_text_input()
                && let Some((pid, true)) = state
                    .previews
                    .active_session()
                    .map(|s| (s.state.preview_id.clone(), s.state.loading))
            {
                state.previews.stop_loading(&pid);
                return true;
            }
            if cleared_confirm {
                return true;
            }
        }
        if state.editor.find_open
            && state.right_pane == RightPane::Editor
            && !state.terminal_fullscreen
            && state.active_pane == ActivePane::Editor
        {
            state.editor.close_find();
            return true;
        }
        if state.terminals.tab_rename.is_open() {
            state.cancel_terminal_tab_rename(tx);
            return true;
        }
        if state.terminals.find.open && (state.show_terminal || state.terminal_fullscreen) {
            state.terminals.close_find();
            tx.focus("terminal-viewport", false);
            return true;
        }
        if state.shells.tab_rename.is_open() {
            state.shells.cancel_tab_rename();
            tx.focus("shell-terminal-viewport", false);
            return true;
        }
        if state.shells.find.open
            && state.right_pane == RightPane::Shell
            && !state.terminal_fullscreen
        {
            state.shells.close_find();
            tx.focus("shell-terminal-viewport", false);
            return true;
        }
        if state.pending_delete.is_some() {
            state.cancel_delete_entry();
            return true;
        }
        if state.rename_target.is_some() {
            state.cancel_rename_entry();
            return true;
        }
        if state.new_entry_kind.is_some() {
            state.new_entry_kind = None;
            return true;
        }
        if state.timeline_ui.replaying {
            state.timeline_ui.replaying = false;
            state.timeline_ui.last_replay_step = None;
            return true;
        }
        if state.active_pane != ActivePane::Terminal {
            match state.right_pane {
                RightPane::Schedules => {
                    if state.schedules_ui.form_open {
                        state.cancel_schedule_form();
                        return true;
                    }
                    state.close_schedules_panel();
                    state.focus_terminal_if_visible(tx);
                    return true;
                }
                RightPane::PlanBoard => {
                    state.close_plan_board_panel();
                    state.focus_terminal_if_visible(tx);
                    return true;
                }
                RightPane::Worldlines => {
                    state.close_worldlines_panel();
                    state.focus_terminal_if_visible(tx);
                    return true;
                }
                RightPane::Checks => {
                    state.close_checks_panel();
                    state.focus_terminal_if_visible(tx);
                    return true;
                }
                RightPane::Review => {
                    state.close_review_pane();
                    state.focus_terminal_if_visible(tx);
                    return true;
                }
                RightPane::Editor | RightPane::Preview | RightPane::Shell | RightPane::None => {}
            }
        }
        return false;
    }

    if state.active_modal == ActiveModal::None
        && !state.palette.open
        && state.right_pane == RightPane::Review
        && state.review_ui.snapshot_view.is_none()
        && event.mods.alt
        && !event.mods.ctrl
        && !event.mods.cmd
    {
        match event.key {
            Key::Up if state.review_step_hunk(-1) => {
                state.scroll_active_review_hunk(tx);
                return true;
            }
            Key::Down if state.review_step_hunk(1) => {
                state.scroll_active_review_hunk(tx);
                return true;
            }
            _ => {}
        }
    }
    if state.active_modal == ActiveModal::None
        && !state.palette.open
        && state.right_pane == RightPane::Review
        && state.review_ui.snapshot_view.is_some()
        && !event.mods.alt
        && !event.mods.ctrl
        && !event.mods.cmd
    {
        match event.key {
            Key::Left if state.step_timeline_selection(-1) => return true,
            Key::Right if state.step_timeline_selection(1) => return true,
            Key::Home if state.jump_timeline_selection(false) => return true,
            Key::End if state.jump_timeline_selection(true) => return true,
            _ => {}
        }
    }

    if shortcuts::dispatch_custom_shortcuts(state, event, tx) {
        return true;
    }
    if matches!(
        state.active_modal,
        ActiveModal::Settings | ActiveModal::Attention
    ) {
        return is_primary_shortcut_chord(event) && !shortcuts::is_standard_edit_chord(event);
    }
    if state.palette.open {
        return is_primary_shortcut_chord(event) && !shortcuts::is_standard_edit_chord(event);
    }
    if shortcuts::is_suppressed_default_shortcut(state, event, tx) {
        return true;
    }

    // When the terminal or shell is the active pane and no text input/modal is open, typing directly
    // routes into it and moves keyboard focus to its viewport so the user never has to click inside.
    if hooks::terminal_accepts_ime(state)
        && !state.has_focused_text_input()
        && route_direct_terminal_key(state, event, tx, false)
    {
        return true;
    }
    if hooks::shell_accepts_ime(state)
        && !state.has_focused_text_input()
        && route_direct_terminal_key(state, event, tx, true)
    {
        return true;
    }

    false
}

fn route_direct_terminal_key(
    state: &mut AppState,
    event: &KeyEvent,
    tx: &mut Tx,
    is_shell: bool,
) -> bool {
    let has_selection = if is_shell {
        state.shells.has_any_selection()
    } else {
        state.terminals.has_any_selection()
    };
    let is_letter = |target: char| {
        matches!(&event.key, Key::Text(t) if t.len() == 1 && t.chars().next().is_some_and(|c| c.eq_ignore_ascii_case(&target)))
            || matches!(event.key, Key::Command(c) if c.eq_ignore_ascii_case(&target))
    };
    let copy_chord = !event.mods.alt
        && ((has_selection && event.is_command('c') && !event.mods.shift)
            || (!cfg!(target_os = "macos")
                && event.mods.ctrl
                && event.mods.shift
                && is_letter('c')));
    if copy_chord {
        if has_selection {
            state.dispatch_edit_command("copy", tx);
        }
        return true;
    }
    let select_all_chord = !event.mods.alt
        && ((cfg!(target_os = "macos") && event.is_command('a') && !event.mods.shift)
            || (!cfg!(target_os = "macos")
                && event.mods.ctrl
                && event.mods.shift
                && is_letter('a')));
    if select_all_chord {
        state.dispatch_edit_command("select-all", tx);
        return true;
    }
    let (sent, viewport_key) = if is_shell {
        (state.shells.send_key(event), "shell-terminal-viewport")
    } else {
        state.reset_external_hops_on_terminal_enter(event);
        (state.terminals.send_key(event), "terminal-viewport")
    };
    if sent {
        if !is_shell {
            sync_external_inbox_wake(state, tx);
        }
        tx.focus_when_shown(viewport_key, false);
        return true;
    }
    false
}

fn setup_app(state: &mut AppState, waker: Waker) {
    state.attach_waker(waker);
}

fn poll_app(state: &mut AppState, _t: f64, tx: &mut Tx) -> bool {
    let mut changed = state.poll_background();
    if let Some(clip) = state.terminals.take_clipboard_copy() {
        tx.copy(clip);
        changed = true;
    }
    if let Some(clip) = state.shells.take_clipboard_copy() {
        tx.copy(clip);
        changed = true;
    }
    for secret_clip in state.pending_secret_clipboard_writes.drain(..) {
        tx.copy(secret_clip);
        changed = true;
    }
    for req in state.pending_secret_clipboard_reads.drain(..) {
        let label = req.label;
        let clear_clipboard = req.clear_clipboard;
        let reply_tx = req.reply_tx;
        tx.read_clipboard(move |s: &mut AppState, content, tx| {
            let raw = content.text();
            if raw.trim().is_empty() {
                let _ = reply_tx.send(selt_runtime::cli_server::CliControlResponse::err(
                    "System clipboard does not contain text",
                ));
                return;
            }
            let now = schedules_runner::now_epoch_ms();
            match s.secret_vault.store(&label, "clipboard", raw, now) {
                Ok(meta) => {
                    if clear_clipboard {
                        tx.copy(String::new());
                    }
                    s.push_toast(
                        notifications::ToastTone::Success,
                        format!(
                            "Captured clipboard secret '{}' blindly ({}, {} chars)",
                            meta.label, meta.handle, meta.length
                        ),
                    );
                    let cleared_note = if clear_clipboard {
                        " System clipboard cleared."
                    } else {
                        ""
                    };
                    let _ = reply_tx.send(selt_runtime::cli_server::CliControlResponse::ok_msg(
                        format!(
                            "Captured clipboard secret '{}' into RAM vault as {} ({} chars, sha256:{}). Use {} or handle '{}' — raw value is hidden.{cleared_note}",
                            meta.label,
                            meta.handle,
                            meta.length,
                            meta.sha256_prefix,
                            meta.token,
                            meta.handle
                        ),
                        serde_json::to_value(&meta).ok(),
                    ));
                }
                Err(err) => {
                    let _ = reply_tx.send(selt_runtime::cli_server::CliControlResponse::err(err));
                }
            }
        });
        changed = true;
    }
    if let Some(rx) = &state.bg_clear_browser_data {
        match rx.try_recv() {
            Ok(res) => {
                state.bg_clear_browser_data = None;
                state.notify_clear_browser_data_result(res);
                changed = true;
            }
            Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                state.bg_clear_browser_data = None;
                state.notify_clear_browser_data_result(Err(
                    "Browser data cleanup worker exited unexpectedly".to_string(),
                ));
                changed = true;
            }
            Err(std::sync::mpsc::TryRecvError::Empty) => {}
        }
    }
    if state.terminals.is_selection_autoscrolling() {
        if state.terminals.tick_selection_autoscroll() {
            changed = true;
        }
        if state.terminals.is_selection_autoscrolling() {
            tx.wake_after_key(rune::WakeKey::new(2), std::time::Duration::from_millis(45));
        }
    }
    if std::mem::take(&mut state.pending_focus_terminal) {
        state.focus_terminal_if_visible(tx);
        changed = true;
    }
    if let Some(target) = selt_runtime::os_notify::drain_clicked_notification_terminals()
        .into_iter()
        .last()
    {
        selt_runtime::os_notify::activate_app_window();
        state.focus_notification_target(&target, tx);
        changed = true;
    }
    if state.timeline_ui.replaying {
        tx.wake_after_key(rune::WakeKey::new(1), std::time::Duration::from_millis(200));
    }
    if let Some(delay) = state.next_schedule_wake_delay() {
        tx.wake_after_key(rune::WakeKey::new(3), delay);
    }
    if let Some(delay) = state.next_toast_expiry_delay() {
        state.toast_wake_armed = true;
        tx.wake_after_key(rune::WakeKey::new(4), delay);
    } else if std::mem::take(&mut state.toast_wake_armed) {
        tx.cancel_wake(rune::WakeKey::new(4));
    }
    if let Some(delay) = state.next_draft_flush_delay() {
        tx.wake_after_key(rune::WakeKey::new(5), delay);
    }
    if let Some(delay) = state.next_collab_grace_delay() {
        state.collab_grace_wake_armed = true;
        tx.wake_after_key(rune::WakeKey::new(6), delay);
    } else if std::mem::take(&mut state.collab_grace_wake_armed) {
        tx.cancel_wake(rune::WakeKey::new(6));
    }
    sync_external_inbox_wake(state, tx);
    if let Some(delay) = subagent_inspector::next_subagent_inspector_wake_delay(state) {
        state.subagent_inspector_wake_armed = true;
        tx.wake_after_key(rune::WakeKey::new(8), delay);
    } else if std::mem::take(&mut state.subagent_inspector_wake_armed) {
        tx.cancel_wake(rune::WakeKey::new(8));
    }
    subagent_inspector::flush_pending_detail_scroll(state, tx);
    changed
}

pub(crate) fn sync_external_inbox_wake(state: &mut AppState, tx: &mut Tx) {
    state.flush_external_deferred_settles();
    if let Some(delay) = state.next_external_inbox_wake_delay() {
        state.external_inbox_wake_armed = true;
        tx.wake_after_key(rune::WakeKey::new(7), delay);
    } else if std::mem::take(&mut state.external_inbox_wake_armed) {
        tx.cancel_wake(rune::WakeKey::new(7));
    }
}

fn handle_ime(state: &mut AppState, ime: &Ime, tx: &mut Tx) -> bool {
    if state.active_pane == ActivePane::Preview
        && state.right_pane == RightPane::Preview
        && !state.terminal_fullscreen
        && state.active_modal == ActiveModal::None
        && !state.palette.open
        && !state.terminal_chooser.open
        && !state.subagent_inspector.open
        && state.context_menu.is_none()
        && state.pending_unsaved.is_none()
        && (!state.show_explorer || state.pending_delete.is_none())
        && state.bg_clear_browser_data.is_none()
        && !state.has_focused_text_input()
        && let Ime::Commit(text) = ime
        && let Some(id) = state.active_preview_id()
    {
        if !text.is_empty() {
            state.previews.commit_text(&id, text);
            return true;
        }
        return false;
    }
    if (state.terminals.has_active_ime_session() || hooks::terminal_accepts_ime(state))
        && !state.has_focused_text_input()
    {
        let handled = state.terminals.handle_ime(ime);
        sync_external_inbox_wake(state, tx);
        return handled;
    }
    if (state.shells.has_active_ime_session() || hooks::shell_accepts_ime(state))
        && !state.has_focused_text_input()
    {
        return state.shells.handle_ime(ime);
    }
    false
}

fn handle_quit_request(state: &mut AppState, _tx: &mut Tx) -> QuitResponse {
    if state.prompt_unsaved_window_close_if_dirty() {
        return QuitResponse::Defer;
    }
    let _ = state.flush_pending_drafts(true);
    state.save_layout_prefs();
    QuitResponse::Quit
}

fn handle_app_quit(state: &mut AppState, _tx: &mut Tx) {
    state.shutdown_for_quit();
}

fn main() {
    selt_shared::crash_log::install_panic_hook("selt", env!("CARGO_PKG_VERSION"));
    if let Some(code) = cli_bridge::maybe_run_cli_subcommand() {
        std::process::exit(code);
    }
    if !std::env::args().any(|a| a == "--snap" || a == "--scene") {
        selt_runtime::terminal::warm_login_shell_env();
        if let Ok(exe) = std::env::current_exe() {
            let data_dir = crate::app::default_data_dir();
            let bin_dir = selt_runtime::cli_install::ensure_bundled_cli_bin_dir(&data_dir, &exe);
            selt_runtime::terminal::set_bundled_cli_bin_dir(bin_dir);
        }
    }
    let spec = AppSpec::<AppState> {
        min_size: Some((960.0, 600.0)),
        setup: Some(setup_app),
        poll: Some(poll_app),
        on_key: Some(handle_global_key),
        scenes: &[
            ("light", |s| {
                s.seed_workspace_scene();
                s.prefs.theme = ThemeId::Light;
            }),
            ("high-contrast", |s| {
                s.seed_workspace_scene();
                s.prefs.theme = ThemeId::HighContrast;
            }),
            ("atom", |s| {
                s.seed_workspace_scene();
                s.prefs.theme = ThemeId::Atom;
            }),
            ("workspace", |s| s.seed_workspace_scene()),
            ("launch-workspace", |s| s.seed_launch_workspace_scene()),
            ("worldlines", |s| s.seed_worldlines_scene()),
            ("checks", |s| {
                s.seed_launch_workspace_scene();
                s.open_checks_panel();
                s.checks_ui.show_report = true;
            }),
            ("plan-board", |s| {
                s.seed_launch_workspace_scene();
                s.open_plan_board_panel();
                s.plan_board_ui.source_file = Some("PLAN.md".into());
                s.plan_board_ui.tasks = selt_runtime::plan_board::parse_plan_tasks(
                    "- [x] Replace digest check with constant-time compare (`src/auth/verify.rs`)\n\
                     - [ ] Add malformed-hex regression test suite (`tests/auth_test.rs`)\n\
                     - [ ] Update API docs for webhook header verification (`README.md`)\n",
                    None,
                );
                if let Some(t) = s.plan_board_ui.tasks.get_mut(1) {
                    t.state = selt_runtime::plan_board::PlanTaskState::Active;
                }
            }),
            ("terminal", |s| {
                s.seed_workspace_scene();
                s.terminals.find.open = true;
                s.terminals.find.query.text = "ok".into();
                s.terminals.refresh_find();
            }),
            ("terminal-chooser", |s| {
                s.seed_workspace_scene();
                s.terminal_chooser.open();
            }),
            ("palette", |s| {
                s.seed_workspace_scene();
                s.palette.open_with(PaletteMode::All, None, Vec::new());
            }),
            ("settings", |s| {
                s.seed_workspace_scene();
                s.set_active_modal(ActiveModal::Settings);
            }),
            ("settings-mcp", |s| {
                s.seed_workspace_scene();
                s.set_active_modal(ActiveModal::Settings);
                s.settings_tab = settings::SettingsTab::Mcp;
                s.mcp_ui.servers = sample_scene_mcp_servers();
                s.mcp_ui.sub_tab = settings_mcp_ops::McpSubTab::Catalog;
                s.mcp_ui.sub_tab_initialized = true;
            }),
            ("settings-mcp-installed", |s| {
                s.seed_workspace_scene();
                s.set_active_modal(ActiveModal::Settings);
                s.settings_tab = settings::SettingsTab::Mcp;
                s.mcp_ui.servers = sample_scene_mcp_servers();
                s.mcp_ui.sub_tab = settings_mcp_ops::McpSubTab::Installed;
                s.mcp_ui.sub_tab_initialized = true;
            }),
            ("preview", |s| s.seed_preview_scene()),
            ("toasts", |s| {
                s.seed_workspace_scene();
                s.app_update_state = selt_runtime::app_update::AppUpdateState::Error {
                    phase: selt_runtime::app_update::AppUpdateErrorPhase::Stage,
                    message: "Downloaded Selt.app failed signature verification.".into(),
                };
                s.push_actionable_toast(
                    notifications::ToastTone::Warning,
                    "Preview handoff",
                    "Web Preview handoff: Continue login flow in Preview",
                    Some("preview-handoff::preview-1::1".into()),
                    Some(notifications::ToastAction::PreviewHandoff(
                        "preview-1".into(),
                    )),
                );
                s.push_toast(
                    notifications::ToastTone::Success,
                    "Selt v0.3.18 is ready — click Update in the status bar to restart",
                );
                s.push_toast(
                    notifications::ToastTone::Error,
                    "Update failed: Downloaded Selt.app failed macOS Developer ID signature verification.",
                );
            }),
        ],
        ..AppSpec::new("Selt", (1440.0, 900.0), AppState::from_cli_args, view)
    };
    attach_native_menus(App::new(spec))
        .on_ime(handle_ime)
        .on_quit_request(handle_quit_request)
        .on_quit(handle_app_quit)
        .titlebar(Titlebar::new(TOPBAR_HEIGHT))
        .run();
}

fn sample_scene_mcp_servers() -> Vec<selt_agent::mcp::config::McpInventoryEntry> {
    use selt_agent::mcp::config::{McpAuthPosture, McpInventoryEntry, McpTransportKind};
    vec![
        McpInventoryEntry {
            name: "sentry".into(),
            disabled: false,
            transport: McpTransportKind::Http,
            auth: McpAuthPosture::Oauth,
            has_oauth: true,
            has_header_auth: false,
            target: "mcp.sentry.dev".into(),
            url: Some("https://mcp.sentry.dev/mcp".into()),
            problem: None,
        },
        McpInventoryEntry {
            name: "posthog".into(),
            disabled: false,
            transport: McpTransportKind::Http,
            auth: McpAuthPosture::None,
            has_oauth: false,
            has_header_auth: false,
            target: "mcp.posthog.com".into(),
            url: Some("https://mcp.posthog.com/mcp".into()),
            problem: None,
        },
        McpInventoryEntry {
            name: "github".into(),
            disabled: false,
            transport: McpTransportKind::Http,
            auth: McpAuthPosture::Header,
            has_oauth: false,
            has_header_auth: true,
            target: "api.githubcopilot.com".into(),
            url: Some("https://api.githubcopilot.com/mcp".into()),
            problem: None,
        },
    ]
}
