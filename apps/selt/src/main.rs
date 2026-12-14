//! Selt desktop shell rendered natively via `anomalyco/rune`.

#![forbid(unsafe_code)]

mod app;
mod commands;
mod context_menu;
mod explorer;
mod explorer_ops;
mod layout;
mod menu;
mod palette;
mod preview;
mod settings;
mod theme;
mod topbar;

#[cfg(test)]
mod tests;
#[cfg(test)]
mod tests_parity;

use std::rc::Rc;

use rune::{App, AppSpec, Cx, El, Key, KeyEvent, Phase, TextEdit, Titlebar, Tx, Waker, col, row};
use selt_editor::model::EditorContent;
use selt_editor::view::{EditorHooks, editor_pane};
use selt_shared::preferences::ThemeId;
use selt_shared::web_preview::{HandoffDecision, PreviewPointerPhase};
use selt_terminal::state::TerminalLayout;
use selt_terminal::view::{TerminalHooks, terminal_pane};

use app::{ActivePane, AppState};
use context_menu::{
    context_menu_overlay, editor_code_context_menu, editor_tab_context_menu,
    explorer_entry_context_menu, explorer_root_context_menu, preview_context_menu,
    terminal_context_menu,
};
use explorer::{ExplorerHooks, ExplorerProps, files_panel, project_rail};
use layout::{
    explorer_divider, main_split_divider, notification_toast, status_bar, wrap_split_pane,
};
use menu::{attach_native_menus, matches_chord};
use palette::{PaletteHooks, PaletteMode, palette_overlay};
use preview::{PreviewHooks, PreviewProps, web_preview_pane};
use theme::palette;
use topbar::{TOPBAR_HEIGHT, TopbarHooks, TopbarProps, topbar, topbar_popovers};

fn explorer_hooks() -> ExplorerHooks<AppState> {
    ExplorerHooks {
        on_open_folder_picked: Rc::new(|s, path, _| {
            if let Err(err) = s.open_project_dir(&path) {
                s.status_message = Some(err);
            }
        }),
        on_hide_explorer: Rc::new(|s, _| s.show_explorer = false),
        on_select_project: Rc::new(|s, idx, _| s.select_project_index(idx)),
        on_close_project: Rc::new(|s, idx, _| {
            s.workspace.close_project(idx);
            s.sync_watcher_roots();
            s.refresh_active_branch();
            s.refresh_tree();
        }),
        get_filter_mut: Rc::new(|s| &mut s.explorer_filter),
        on_filter_change: Rc::new(|s, _| s.refresh_tree()),
        on_refresh_tree: Rc::new(|s, _| s.refresh_tree()),
        on_start_new_entry: Rc::new(|s, kind, tx| s.start_new_entry_in(kind, None, tx)),
        get_new_entry_mut: Rc::new(|s| &mut s.new_entry_input),
        on_confirm_new_entry: Rc::new(|s, _| s.create_new_entry()),
        on_cancel_new_entry: Rc::new(|s, _| {
            s.new_entry_kind = None;
            s.new_entry_input = TextEdit::new("");
        }),
        get_rename_mut: Rc::new(|s| &mut s.rename_input),
        on_confirm_rename: Rc::new(|s, _| s.confirm_rename_entry()),
        on_cancel_rename: Rc::new(|s, _| s.cancel_rename_entry()),
        on_confirm_delete: Rc::new(|s, _| s.confirm_delete_entry()),
        on_cancel_delete: Rc::new(|s, _| s.cancel_delete_entry()),
        on_entry_context_menu: Rc::new(|s, rel_path, is_dir, is_mine, x, y, _| {
            let can_paste = s.explorer_can_paste();
            s.context_menu = Some(explorer_entry_context_menu(
                &rel_path, is_dir, is_mine, can_paste, x, y,
            ));
        }),
        on_tree_context_menu: Rc::new(|s, x, y, _| {
            let can_paste = s.explorer_can_paste();
            s.context_menu = Some(explorer_root_context_menu(can_paste, x, y));
        }),
        on_toggle_dir: Rc::new(|s, rel, _| {
            if !s.expanded_dirs.remove(&rel) {
                s.expanded_dirs.insert(rel);
            }
            s.refresh_tree();
        }),
        on_open_file: Rc::new(|s, rel, _| {
            s.active_pane = ActivePane::Editor;
            s.open_file(&rel, true);
        }),
    }
}

fn topbar_hooks() -> TopbarHooks<AppState> {
    TopbarHooks {
        on_toggle_explorer: Rc::new(|s, tx| s.run_command("toggle-explorer", tx)),
        on_open_palette: Rc::new(|s, tx| {
            s.attention_open = false;
            s.settings_open = false;
            s.run_command("command-palette", tx);
        }),
        on_toggle_attention: Rc::new(|s, tx| s.run_command("attention", tx)),
        on_focus_attention_terminal: Rc::new(|s, tid, _| s.focus_attention_terminal(&tid)),
        on_toggle_preview: Rc::new(|s, _| {
            s.terminal_fullscreen = false;
            s.show_preview = !s.show_preview;
            if !s.show_preview && !s.show_editor && !s.show_terminal {
                s.show_terminal = true;
            }
        }),
        on_toggle_editor: Rc::new(|s, tx| s.run_command("toggle-editor", tx)),
        on_toggle_settings: Rc::new(|s, _| {
            s.attention_open = false;
            s.settings_open = !s.settings_open;
        }),
        on_close_popovers: Rc::new(|s, _| {
            s.attention_open = false;
            s.settings_open = false;
        }),
    }
}

fn editor_hooks() -> EditorHooks<AppState> {
    EditorHooks {
        get: Rc::new(|s| &s.editor),
        get_mut: Rc::new(|s| &mut s.editor),
        on_activate_tab: Rc::new(|s, idx, _| {
            s.active_pane = ActivePane::Editor;
            if idx < s.editor.tabs.len() {
                s.editor.active = Some(idx);
            }
        }),
        on_close_tab: Rc::new(|s, idx, _| s.close_editor_tab(idx)),
        on_move_tab: Rc::new(|s, from, to, _| {
            s.active_pane = ActivePane::Editor;
            s.editor.move_tab(from, to);
        }),
        on_pin_tab: Rc::new(|s, idx, _| s.editor.pin_tab(idx)),
        on_tab_context_menu: Rc::new(|s, idx, x, y, _| {
            s.active_pane = ActivePane::Editor;
            if let Some(tab) = s.editor.tabs.get(idx) {
                s.context_menu = Some(editor_tab_context_menu(
                    idx,
                    tab.is_preview,
                    s.editor.tabs.len(),
                    x,
                    y,
                ));
            }
        }),
        on_save_active: Rc::new(|s, _| s.save_active_file()),
        on_after_edit: Rc::new(|s, _| {
            s.active_pane = ActivePane::Editor;
            s.on_after_editor_edit();
        }),
        on_code_context_menu: Rc::new(|s, x, y, _| {
            s.active_pane = ActivePane::Editor;
            let has_selection = s
                .editor
                .active_tab()
                .and_then(|t| match &t.content {
                    EditorContent::Code { edit, .. } => Some(!edit.selected().is_empty()),
                    _ => None,
                })
                .unwrap_or(false);
            let diff_on = s.editor.active_tab().is_some_and(|t| {
                matches!(
                    t.content,
                    EditorContent::Code {
                        show_diff: true,
                        ..
                    }
                )
            });
            s.context_menu = Some(editor_code_context_menu(
                has_selection,
                s.editor.word_wrap,
                diff_on,
                x,
                y,
            ));
        }),
        on_toggle_wrap: Rc::new(|s, _| s.update_prefs(|p| p.word_wrap = !p.word_wrap)),
        on_minimize: Rc::new(|s, _| s.minimize_editor()),
    }
}

fn palette_hooks() -> PaletteHooks<AppState> {
    PaletteHooks {
        get_query_mut: Rc::new(|s| &mut s.palette.query),
        on_query_change: Rc::new(|s, _| {
            let root = s.active_root();
            s.palette.refresh_results(root.as_deref());
        }),
        on_switch_mode: Rc::new(|s, mode, _| {
            let root = s.active_root();
            s.palette.open_with(mode, root.as_deref());
        }),
        on_close: Rc::new(|s, _| s.palette.close()),
        on_run_command: Rc::new(|s, cmd, tx| s.run_command(cmd, tx)),
        on_open_file: Rc::new(|s, rel, _| {
            s.active_pane = ActivePane::Editor;
            s.palette.close();
            s.open_file(&rel, false);
        }),
    }
}

fn terminal_hooks() -> TerminalHooks<AppState> {
    TerminalHooks {
        get: Rc::new(|s| &s.terminals),
        get_find_mut: Rc::new(|s| &mut s.terminals.find_query),
        on_new_tab: Rc::new(|s, _| {
            let cwd = s.default_terminal_cwd();
            if let Err(err) = s.terminals.spawn_shell(cwd) {
                s.status_message = Some(format!("Terminal failed: {err}"));
            }
        }),
        on_activate_tab: Rc::new(|s, idx, _| {
            s.active_pane = ActivePane::Terminal;
            s.terminals.activate_tab(idx);
        }),
        on_close_tab: Rc::new(|s, idx, _| s.terminals.close_tab(idx)),
        on_move_tab: Rc::new(|s, from, to, _| {
            s.active_pane = ActivePane::Terminal;
            s.terminals.move_tab(from, to);
        }),
        on_toggle_find: Rc::new(|s, _| {
            s.terminals.find_open = !s.terminals.find_open;
        }),
        on_jump_bottom: Rc::new(|s, _| s.terminals.scroll_active_to_bottom()),
        on_viewport_layout: Rc::new(|s, rect, _| {
            s.terminals.resize_active_to_pixels(rect[2], rect[3]);
        }),
        on_wheel: Rc::new(|s, ev, _| {
            let delta = if ev.dy > 0.0 {
                3
            } else if ev.dy < 0.0 {
                -3
            } else {
                0
            };
            s.terminals.scroll_active(delta);
            true
        }),
        on_key: Rc::new(|s, ev, _| {
            s.active_pane = ActivePane::Terminal;
            s.terminals.send_key(ev)
        }),
        on_paste: Rc::new(|s, txt, _| {
            s.active_pane = ActivePane::Terminal;
            s.terminals.send_paste(&txt)
        }),
        on_selection_drag: Rc::new(|s, phase, x, y, start_x, start_y, clicks, _| {
            s.active_pane = ActivePane::Terminal;
            s.context_menu = None;
            match phase {
                Phase::Down => s.terminals.start_selection(x, y, clicks),
                Phase::Move => s.terminals.update_selection(x, y),
                Phase::Up => {
                    let dist = (x - start_x).hypot(y - start_y);
                    if clicks <= 1 && dist < 3.0 {
                        s.terminals.clear_selection();
                    } else {
                        s.terminals.update_selection(x, y);
                    }
                }
            }
        }),
        on_copy: Rc::new(|s, tx| {
            if let Some(sel) = s.terminals.selected_text() {
                tx.copy(sel);
            }
        }),
        on_select_all: Rc::new(|s, _| {
            s.active_pane = ActivePane::Terminal;
            s.terminals.select_all();
        }),
        on_context_menu: Rc::new(|s, press, _| {
            s.active_pane = ActivePane::Terminal;
            let has_sel = s.terminals.selected_text().is_some();
            s.context_menu = Some(terminal_context_menu(has_sel, press.x, press.y));
        }),
        on_toggle_fullscreen: Rc::new(|s, _| s.toggle_terminal_fullscreen()),
        on_minimize: Rc::new(|s, _| s.minimize_terminal()),
    }
}

fn preview_hooks() -> PreviewHooks<AppState> {
    PreviewHooks {
        on_activate_tab: Rc::new(|s, idx, _| {
            s.previews.activate_tab(idx);
            let _ = s.sync_preview_pixels();
        }),
        on_close_tab: Rc::new(|s, idx, _| {
            s.previews.close_preview(idx);
            let _ = s.sync_preview_pixels();
        }),
        on_new_tab: Rc::new(|s, url, _| s.open_new_preview_tab(url)),
        on_switch_to_editor: Rc::new(|s, _| {
            s.show_preview = false;
            s.show_editor = true;
        }),
        on_minimize: Rc::new(|s, _| s.minimize_editor()),
        get_url_mut: Rc::new(|s| &mut s.preview_url_input),
        on_navigate: Rc::new(|s, _| {
            let url = s.preview_url_input.text.clone();
            s.open_preview_url(&url);
        }),
        on_back: Rc::new(|s, _| {
            if let Some(id) = s
                .previews
                .active_session()
                .map(|p| p.state.preview_id.clone())
                && let Err(err) = s.previews.back(&id)
            {
                s.status_message = Some(err);
            }
        }),
        on_forward: Rc::new(|s, _| {
            if let Some(id) = s
                .previews
                .active_session()
                .map(|p| p.state.preview_id.clone())
                && let Err(err) = s.previews.forward(&id)
            {
                s.status_message = Some(err);
            }
        }),
        on_reload: Rc::new(|s, _| {
            if let Some(id) = s
                .previews
                .active_session()
                .map(|p| p.state.preview_id.clone())
                && let Err(err) = s.previews.reload(&id)
            {
                s.status_message = Some(err);
            }
        }),
        on_cycle_viewport: Rc::new(|s, _| {
            if let Some((id, next)) = s
                .previews
                .active_session()
                .map(|p| (p.state.preview_id.clone(), p.state.viewport.next()))
                && let Err(err) = s.previews.set_viewport(&id, next)
            {
                s.status_message = Some(err);
            }
        }),
        on_toggle_inspect: Rc::new(|s, _| {
            if let Some((id, enabled)) = s
                .previews
                .active_session()
                .map(|p| (p.state.preview_id.clone(), !p.state.inspect))
                && let Err(err) = s.previews.set_inspect(&id, enabled)
            {
                s.status_message = Some(err);
            }
        }),
        on_toggle_errors: Rc::new(|s, _| s.preview_errors_open = !s.preview_errors_open),
        on_clear_session: Rc::new(|s, _| {
            if let Some(id) = s
                .previews
                .active_session()
                .map(|p| p.state.preview_id.clone())
            {
                let _ = s.previews.clear_session(&id);
            }
        }),
        on_toggle_persistent: Rc::new(|s, _| {
            if let Some((id, next)) = s
                .previews
                .active_session()
                .map(|p| (p.state.preview_id.clone(), !p.state.persistent))
            {
                let _ = s.previews.set_persistent(&id, next);
            }
        }),
        on_resolve_handoff: Rc::new(|s, decision: HandoffDecision, _| {
            if let Some(id) = s
                .previews
                .active_session()
                .map(|p| p.state.preview_id.clone())
                && let Err(err) = s.previews.resolve_handoff(&id, decision)
            {
                s.status_message = Some(err);
            }
        }),
        on_canvas_pointer: Rc::new(|s, phase, x, y, clicks, _| {
            s.active_pane = ActivePane::Preview;
            s.context_menu = None;
            if let Some((id, inspect)) = s
                .previews
                .active_session()
                .map(|p| (p.state.preview_id.clone(), p.state.inspect))
            {
                let res = if inspect && phase == PreviewPointerPhase::Up {
                    s.previews.pick_at(&id, x, y)
                } else if !inspect {
                    s.previews.pointer_event(&id, phase, x, y, clicks)
                } else {
                    Ok(())
                };
                if let Err(err) = res {
                    s.status_message = Some(err);
                }
            }
        }),
        on_canvas_key: Rc::new(|s, ev, tx| {
            s.active_pane = ActivePane::Preview;
            s.handle_preview_canvas_key(ev, tx)
        }),
        on_canvas_context_menu: Rc::new(|s, x, y, _| {
            s.active_pane = ActivePane::Preview;
            if let Some(sess) = s.previews.active_session() {
                s.context_menu = Some(preview_context_menu(
                    sess.state.can_go_back,
                    sess.state.can_go_forward,
                    sess.state.inspect,
                    x,
                    y,
                ));
            }
        }),
        on_canvas_wheel: Rc::new(|s, dy, _| {
            if let Some(id) = s
                .previews
                .active_session()
                .map(|p| p.state.preview_id.clone())
            {
                let step = (dy * 40.0).round() as i32;
                let _ = s.previews.scroll(&id, 0, step);
            }
        }),
        get_note_mut: Rc::new(|s| &mut s.preview_note_input),
        on_toggle_include_errors: Rc::new(|s, _| {
            s.preview_include_errors = !s.preview_include_errors;
        }),
        on_send_selection: Rc::new(|s, _| s.send_preview_selection_to_terminal()),
        on_dismiss_selection: Rc::new(|s, _| {
            if let Some(id) = s
                .previews
                .active_session()
                .map(|p| p.state.preview_id.clone())
            {
                s.previews.clear_selection(&id);
            }
        }),
        get_errors_note_mut: Rc::new(|s| &mut s.preview_errors_note_input),
        on_send_errors: Rc::new(|s, _| s.send_preview_errors_to_terminal()),
        on_clear_errors: Rc::new(|s, _| {
            if let Some(id) = s
                .previews
                .active_session()
                .map(|p| p.state.preview_id.clone())
            {
                s.previews.clear_errors(&id);
            }
        }),
    }
}

fn view(state: &AppState, cx: &mut Cx<AppState>) -> El {
    let p = palette(state.prefs.theme);
    cx.caption_color(p.text);
    let chrome_insets = cx.chrome_insets();
    let attention_items = state.terminals.activity.attention_items();
    let working_count = state.terminals.activity.working_count();
    let project_name = state
        .workspace
        .active_project()
        .map(|proj| proj.name.as_str());
    let active_file = state.editor.active_tab().map(|tab| tab.rel_path.as_str());

    let tb_props = TopbarProps {
        chrome_insets,
        project_name,
        branch: state.active_branch.as_deref(),
        show_explorer: state.show_explorer,
        show_preview: state.show_preview,
        show_editor: state.show_editor,
        attention_count: attention_items.len(),
        attention_items: &attention_items,
        attention_open: state.attention_open,
        settings_open: state.settings_open,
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
            expanded_dirs: &state.expanded_dirs,
            filter_edit: &state.explorer_filter,
            new_entry_kind: state.new_entry_kind,
            new_entry_edit: &state.new_entry_input,
            rename_target: state.rename_target.as_ref(),
            rename_edit: &state.rename_input,
            pending_delete: state.pending_delete.as_ref(),
            cut_rel_path,
            tree: &state.cached_tree,
            attention_count: attention_items.len(),
            working_count,
        };
        let ex_hooks = explorer_hooks();
        workspace = workspace.child(project_rail(&ex_props, p, &ex_hooks));
        if state.show_explorer {
            workspace = workspace
                .child(files_panel(&ex_props, state.explorer_width, p, &ex_hooks))
                .child(explorer_divider(p));
        }
    }

    let term_el = if state.show_terminal || state.terminal_fullscreen {
        Some(terminal_pane(state, state.prefs.theme, &terminal_hooks()))
    } else {
        None
    };
    let ed_el = if state.terminal_fullscreen {
        None
    } else if state.show_preview {
        Some(web_preview_pane(
            PreviewProps {
                previews: &state.previews,
                pixels: &state.preview_pixels,
                url_edit: &state.preview_url_input,
                note_edit: &state.preview_note_input,
                errors_note_edit: &state.preview_errors_note_input,
                errors_open: state.preview_errors_open,
                include_errors: state.preview_include_errors,
            },
            p,
            &preview_hooks(),
        ))
    } else if state.show_editor {
        Some(editor_pane(state, state.prefs.theme, &editor_hooks()))
    } else {
        None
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
            panes = panes.child(wrap_split_pane(is_horizontal, 100.0, t));
        }
    } else {
        let ratio = state.split_ratio.clamp(0.20, 0.80);
        match (term_el, ed_el) {
            (Some(t), Some(e)) => {
                let (first_el, second_el) = match state.terminals.layout {
                    TerminalLayout::Left | TerminalLayout::Top => (t, e),
                    TerminalLayout::Right | TerminalLayout::Bottom => (e, t),
                };
                panes = panes
                    .child(wrap_split_pane(is_horizontal, ratio * 100.0, first_el))
                    .child(main_split_divider(is_horizontal, p))
                    .child(wrap_split_pane(
                        is_horizontal,
                        (1.0 - ratio) * 100.0,
                        second_el,
                    ));
            }
            (Some(t), None) => {
                panes = panes.child(wrap_split_pane(is_horizontal, 100.0, t));
            }
            (None, Some(e)) => {
                panes = panes.child(wrap_split_pane(is_horizontal, 100.0, e));
            }
            (None, None) => {}
        }
    }
    workspace = workspace.child(panes);

    let body = col()
        .w_full()
        .grow(1.0)
        .min_h(0.0)
        .px(6.0)
        .pb(6.0)
        .gap(6.0)
        .child(workspace)
        .child(status_bar(state, p));

    let mut root = col()
        .w_full()
        .h_full()
        .fill(p.chassis)
        .on_layout_tx(|s: &mut AppState, rect: [f32; 4], _| {
            s.window_span = [rect[2], rect[3]];
        })
        .child(topbar(
            TopbarProps {
                chrome_insets: tb_props.chrome_insets,
                project_name: tb_props.project_name,
                branch: tb_props.branch,
                show_explorer: tb_props.show_explorer,
                show_preview: tb_props.show_preview,
                show_editor: tb_props.show_editor,
                attention_count: tb_props.attention_count,
                attention_items: tb_props.attention_items,
                attention_open: tb_props.attention_open,
                settings_open: tb_props.settings_open,
            },
            p,
            &tb_hooks,
        ))
        .child(body);

    if let Some(popover) = topbar_popovers(tb_props, p, &tb_hooks) {
        root = root.child(popover);
    }
    if let Some(notice) = &state.toast_notice {
        root = root.child(notification_toast(notice, state.window_span, p));
    }
    if let Some(modal) = settings::settings_overlay(state, p) {
        root = root.child(modal);
    }
    if let Some(overlay) = palette_overlay(&state.palette, p, &palette_hooks()) {
        root = root.child(overlay);
    }
    if let Some(menu) = &state.context_menu {
        root = root.child(context_menu_overlay(menu, state.window_span, p));
    }
    root
}

pub(crate) const GLOBAL_KEY_COMMANDS: &[(&str, &str)] = &[
    ("mod+comma", "open-settings"),
    ("mod+o", "open-folder"),
    ("mod+alt+shift+n", "new-folder"),
    ("mod+alt+n", "new-file"),
    ("mod+alt+s", "save-all"),
    ("mod+s", "save"),
    ("mod+k", "command-palette"),
    ("mod+p", "quick-open"),
    ("mod+alt+f", "content-search"),
    ("mod+alt+a", "attention"),
    ("mod+shift+f", "fullscreen"),
    ("mod+shift+l", "open-web-preview"),
    ("mod+shift+e", "toggle-terminal"),
    ("mod+e", "toggle-editor"),
    ("mod+b", "toggle-explorer"),
    ("mod+t", "new-terminal"),
    ("mod+shift+w", "close-terminal"),
    ("mod+period", "abort-terminal"),
    ("mod+f", "find"),
    ("mod+shift+bracketright", "next-project"),
    ("mod+shift+bracketleft", "previous-project"),
    ("mod+equal", "zoom-in"),
    ("mod+minus", "zoom-out"),
    ("mod+0", "zoom-reset"),
    ("ctrl+shift+tab", "previous-terminal"),
    ("ctrl+tab", "next-terminal"),
];

fn handle_global_key(state: &mut AppState, event: &KeyEvent, tx: &mut Tx) -> bool {
    if matches!(event.key, Key::Escape) {
        if state.context_menu.is_some() {
            state.context_menu = None;
            return true;
        }
        if state.palette.open {
            state.palette.close();
            return true;
        }
        if state.attention_open || state.settings_open {
            state.attention_open = false;
            state.settings_open = false;
            return true;
        }
        if state.editor.find_open {
            state.editor.close_find();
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
        if state.terminal_fullscreen {
            state.terminal_fullscreen = false;
            return true;
        }
        return false;
    }

    for &(chord, cmd) in GLOBAL_KEY_COMMANDS {
        if matches_chord(chord, event, tx) {
            state.run_command(cmd, tx);
            return true;
        }
    }
    for n in 1..=9 {
        let chord = format!("ctrl+{n}");
        if matches_chord(&chord, event, tx) {
            state.select_project_index(n - 1);
            return true;
        }
    }
    false
}

fn setup_app(state: &mut AppState, waker: Waker) {
    state.attach_waker(waker);
}

fn poll_app(state: &mut AppState, _t: f64, _tx: &mut Tx) -> bool {
    state.poll_background()
}

fn main() {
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
            ("terminal", |s| {
                s.seed_workspace_scene();
                s.terminals.find_open = true;
                s.terminals.find_query.text = "ok".into();
            }),
            ("palette", |s| {
                s.seed_workspace_scene();
                s.palette.open_with(PaletteMode::Commands, None);
            }),
            ("preview", |s| s.seed_preview_scene()),
        ],
        ..AppSpec::new("Selt", (1440.0, 900.0), AppState::from_cli_args, view)
    };
    attach_native_menus(App::new(spec))
        .titlebar(Titlebar::new(TOPBAR_HEIGHT))
        .run();
}
