//! Hook wiring connecting child pane views to `AppState`.

use std::rc::Rc;

use rune::{Phase, TextEdit, Tx};
use selt_editor::model::EditorContent;
use selt_editor::view::EditorHooks;
use selt_shared::web_preview::{
    HandoffDecision, PreviewLogKind, PreviewMouseButton, PreviewPointerPhase,
};
use selt_terminal::view::TerminalHooks;

use crate::app::{ActiveModal, ActivePane, AppState, PreviewDrawerTab, RightPane};
use crate::context_menu::{
    editor_code_context_menu, editor_tab_context_menu, explorer_entry_context_menu,
    explorer_root_context_menu, preview_context_menu, preview_tab_context_menu,
    terminal_context_menu,
};
use crate::explorer::ExplorerHooks;
use crate::explorer_content::ExplorerContentHooks;
use crate::palette::PaletteHooks;
use crate::preview::{PreviewHooks, map_canvas_point};
use crate::topbar::TopbarHooks;

pub(crate) fn explorer_hooks() -> ExplorerHooks<AppState> {
    ExplorerHooks {
        on_open_folder_picked: Rc::new(|s, path, tx| {
            if let Err(err) = s.open_project_dir(&path) {
                s.push_toast(crate::notifications::ToastTone::Error, err);
            } else {
                crate::terminal_chooser::sync_terminals_for_active_project(s);
                s.focus_terminal_if_visible(tx);
            }
        }),
        on_hide_explorer: Rc::new(|s, _| {
            s.show_explorer = false;
            s.explorer_filter.focused = false;
            s.new_entry_input.focused = false;
            s.rename_input.focused = false;
            s.save_layout_prefs();
        }),
        on_select_project: Rc::new(|s, idx, tx| {
            s.select_project_index(idx);
            s.previews
                .sync_tab_visibility(s.right_pane == RightPane::Preview && !s.terminal_fullscreen);
            s.focus_terminal_if_visible(tx);
        }),
        on_select_general: Rc::new(|s, tx| {
            s.select_general_workspace();
            s.previews
                .sync_tab_visibility(s.right_pane == RightPane::Preview && !s.terminal_fullscreen);
            s.focus_terminal_if_visible(tx);
        }),
        on_close_project: Rc::new(|s, idx, _| s.request_close_project(idx)),
        get_filter_mut: Rc::new(|s| &mut s.explorer_filter),
        on_filter_change: Rc::new(|s, _| {
            s.refresh_tree();
            s.clamp_explorer_scroll();
        }),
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
        on_toggle_dir: Rc::new(|s, rel, tx| {
            s.explorer_kbd.select(rel.clone());
            tx.focus(format!("tree-dir-{rel}"), false);
            if !s.expanded_dirs.remove(&rel) {
                s.expanded_dirs.insert(rel);
            }
            s.refresh_tree();
        }),
        on_open_file: Rc::new(|s, rel, tx| {
            s.explorer_kbd.select(rel.clone());
            tx.focus(format!("tree-file-{rel}"), false);
            s.active_pane = ActivePane::Editor;
            s.open_file(&rel, true);
        }),
        on_tree_key: Rc::new(crate::explorer_kbd::handle_tree_key),
        on_tree_scroll: Rc::new(|s, dy, _| {
            s.scroll_explorer_by(dy);
        }),
        on_tree_viewport: Rc::new(|s, h, tx| {
            if (s.explorer_viewport_h - h).abs() >= 2.0 {
                s.explorer_viewport_h = h;
                s.clamp_explorer_scroll();
            } else {
                tx.live_only();
            }
        }),
    }
}

pub(crate) fn topbar_hooks() -> TopbarHooks<AppState> {
    TopbarHooks {
        on_toggle_explorer: Rc::new(|s, tx| s.run_command("toggle-explorer", tx)),
        on_open_palette: Rc::new(|s, tx| {
            s.close_active_modal();
            s.run_command("command-palette", tx);
        }),
        on_toggle_attention: Rc::new(|s, tx| s.run_command("attention", tx)),
        on_focus_attention_item: Rc::new(|s, entry, tx| {
            let focus_term = matches!(
                entry.kind,
                crate::notifications::AttentionKind::Blocked
                    | crate::notifications::AttentionKind::RunFailed
                    | crate::notifications::AttentionKind::SubagentApproval
            );
            s.focus_attention_entry(&entry);
            if focus_term {
                s.focus_terminal_if_visible(tx);
            }
        }),
        on_close_popovers: Rc::new(|s, _| {
            s.close_active_modal();
        }),
    }
}

pub(crate) fn editor_hooks() -> EditorHooks<AppState> {
    EditorHooks {
        get: Rc::new(|s| &s.editor),
        get_mut: Rc::new(|s| &mut s.editor),
        on_activate_tab: Rc::new(|s, idx, _| {
            s.active_pane = ActivePane::Editor;
            if idx < s.editor.tabs.len() {
                s.editor.active = Some(idx);
                s.editor.refresh_find_matches_if_open();
            }
        }),
        on_close_tab: Rc::new(|s, idx, tx| {
            s.close_editor_tab(idx);
            if s.right_pane == RightPane::None {
                s.focus_terminal_if_visible(tx);
            }
        }),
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
        on_open_preview: Rc::new(|s, tx| s.run_command("open-web-preview", tx)),
        on_minimize: Rc::new(|s, tx| {
            s.minimize_editor();
            s.focus_terminal_if_visible(tx);
        }),
    }
}

pub(crate) fn palette_hooks() -> PaletteHooks<AppState> {
    PaletteHooks {
        get_query_mut: Rc::new(|s| &mut s.palette.query),
        on_query_change: Rc::new(|s, _| {
            let root = s.active_root();
            s.palette
                .refresh_results_with_waker(root.as_deref(), s.bg_wake.clone());
        }),
        on_switch_mode: Rc::new(|s, mode, tx| {
            let root = s.active_root();
            s.palette
                .switch_mode(mode, root.as_deref(), s.bg_wake.clone());
            tx.focus("palette-query", false);
        }),
        on_navigate: Rc::new(|s, nav, tx| {
            s.palette.navigate(nav);
            if let Some(key) = s.palette.selected_row_key() {
                tx.scroll_into_view_in("palette-results", key);
            }
        }),
        on_submit: Rc::new(|s, tx| {
            if let Some(item) = s.palette.selected_item() {
                s.activate_palette_item(item, tx);
            }
        }),
        on_close: Rc::new(|s, _| s.close_palette()),
        on_run_command: Rc::new(|s, cmd, tx| s.run_command(cmd, tx)),
        on_open_file: Rc::new(|s, rel, _| {
            s.active_pane = ActivePane::Editor;
            s.close_palette();
            s.open_file(&rel, false);
        }),
        on_open_content_hit: Rc::new(|s, rel, line, col, tx| {
            s.open_content_search_hit(rel, line, col, tx);
        }),
        on_select_project: Rc::new(|s, idx, tx| {
            s.close_palette();
            s.select_project_index(idx);
            s.focus_terminal_if_visible(tx);
        }),
        on_open_github: Rc::new(|s, raw_ref, tx| {
            s.close_palette();
            s.open_github_modal(Some(&raw_ref), tx);
        }),
        on_open_session: Rc::new(|s, hit, _| {
            s.open_session_hit(hit);
        }),
    }
}

pub(crate) fn terminal_hooks() -> TerminalHooks<AppState> {
    TerminalHooks {
        get: Rc::new(|s| &s.terminals),
        get_find_mut: Rc::new(|s| &mut s.terminals.find.query),
        get_tab_rename_mut: Rc::new(|s| &mut s.terminals.tab_rename.edit),
        has_project: Rc::new(|s| s.workspace.active_project().is_some()),
        on_new_tab: Rc::new(|s, tx| {
            s.context_menu = None;
            if s.active_modal == ActiveModal::TerminalChooser
                && s.terminal_chooser.open
                && s.terminal_chooser.mode == crate::terminal_chooser::ChooserMode::Agents
            {
                s.close_active_modal();
            } else {
                s.set_active_modal(ActiveModal::TerminalChooser);
                s.terminal_chooser.open();
                tx.focus("terminal-chooser", false);
            }
        }),
        on_new_agent: Rc::new(|s, tx| {
            if s.active_modal == ActiveModal::TerminalChooser {
                s.close_active_modal();
            } else {
                s.terminal_chooser.close();
            }
            s.spawn_core_agent();
            s.focus_terminal_if_visible(tx);
        }),
        on_new_shell: Rc::new(|s, tx| {
            if s.active_modal == ActiveModal::TerminalChooser {
                s.close_active_modal();
            } else {
                s.terminal_chooser.close();
            }
            s.spawn_right_shell(tx);
        }),
        on_open_folder: Rc::new(|s, tx| {
            if s.active_modal == ActiveModal::TerminalChooser {
                s.close_active_modal();
            } else {
                s.terminal_chooser.close();
            }
            s.run_command("open-folder", tx);
        }),
        on_activate_tab: Rc::new(|s, idx, tx| {
            s.active_pane = ActivePane::Terminal;
            let clicked_id = s.terminals.tabs.get(idx).map(|t| t.id.as_str());
            if s.terminals.tab_rename.is_open()
                && s.terminals.tab_rename.target_tab_id.as_deref() != clicked_id
            {
                s.terminals.cancel_tab_rename();
            }
            s.terminals.activate_tab(idx);
            if let Some(tid) = s.terminals.active_tab().map(|t| t.id.clone()) {
                s.terminals.activity.clear_failure(&tid);
                if s.toast_notice
                    .as_ref()
                    .is_some_and(|n| n.terminal_id == tid)
                {
                    s.toast_notice = None;
                }
            }
            if !s.terminals.tab_rename.is_open() {
                s.focus_terminal_if_visible(tx);
            }
        }),
        on_close_tab: Rc::new(|s, idx, tx| {
            s.close_terminal_tab_by_index(idx);
            s.focus_terminal_if_visible(tx);
        }),
        on_move_tab: Rc::new(|s, from, to, _| {
            s.active_pane = ActivePane::Terminal;
            s.terminals.move_tab(from, to);
            crate::terminal_chooser::save_active_roster(s);
        }),
        on_begin_tab_rename: Rc::new(|s, idx, tx| {
            s.begin_terminal_tab_rename(idx, tx);
        }),
        on_commit_tab_rename: Rc::new(|s, tx| {
            s.commit_terminal_tab_rename(tx);
        }),
        on_cancel_tab_rename: Rc::new(|s, tx| {
            s.cancel_terminal_tab_rename(tx);
        }),
        on_tab_context_menu: Rc::new(|s, idx, x, y, _| {
            let is_agent = s.terminals.tabs.get(idx).is_some_and(|t| {
                matches!(
                    t.kind,
                    selt_terminal::state::TerminalTabKind::Agent { .. }
                        | selt_terminal::state::TerminalTabKind::ExternalCli { .. }
                )
            });
            let visible_count = s.terminals.visible_tab_indices().len();
            s.context_menu = Some(crate::context_menu::terminal_tab_context_menu(
                idx,
                is_agent,
                visible_count,
                x,
                y,
            ));
        }),
        on_toggle_find: Rc::new(|s, tx| {
            if s.terminals.toggle_find() {
                tx.focus("terminal-find-input", false);
            } else {
                tx.focus("terminal-viewport", false);
            }
        }),
        on_find_step: Rc::new(|s, dir, _| s.terminals.step_find(dir)),
        on_jump_bottom: Rc::new(|s, _| s.terminals.scroll_active_to_bottom()),
        on_viewport_layout: Rc::new(|s, rect, _| {
            s.terminals.resize_active_to_pixels(rect[2], rect[3]);
        }),
        on_wheel: Rc::new(|s, ev, _| s.terminals.handle_wheel(ev.dy, ev.x, ev.y)),
        on_focus: Rc::new(|s, _| {
            s.active_pane = ActivePane::Terminal;
        }),
        on_key: Rc::new(|s, ev, tx| {
            if s.active_modal == ActiveModal::TerminalChooser || s.terminal_chooser.open {
                return crate::terminal_chooser::handle_chooser_key(s, ev, tx);
            }
            s.active_pane = ActivePane::Terminal;
            if let Some(tid) = s.terminals.active_tab().map(|t| t.id.clone()) {
                s.terminals.activity.clear_failure(&tid);
            }
            s.terminals.send_key(ev)
        }),
        on_paste: Rc::new(|s, txt, _| {
            s.active_pane = ActivePane::Terminal;
            if let Some(tid) = s.terminals.active_tab().map(|t| t.id.clone()) {
                s.terminals.activity.clear_failure(&tid);
            }
            s.terminals.send_paste(&txt)
        }),
        on_selection_drag: Rc::new(|s, phase, x, y, start_x, start_y, clicks, shift_held, tx| {
            s.active_pane = ActivePane::Terminal;
            s.context_menu = None;
            if let Some(tid) = s.terminals.active_tab().map(|t| t.id.clone()) {
                s.terminals.activity.clear_failure(&tid);
            }
            if s.terminals.handle_mouse_event(phase, x, y, shift_held) {
                return;
            }
            if phase == Phase::Down && s.terminals.tab_rename.is_open() {
                s.commit_terminal_tab_rename(tx);
            }
            finish_terminal_selection_drag(
                &mut s.terminals,
                phase,
                x,
                y,
                start_x,
                start_y,
                clicks,
                tx,
            );
        }),
        on_selection_drag_cancel: Rc::new(|s, _| s.terminals.end_selection_drag()),
        on_copy: Rc::new(|s, tx| {
            if let Some(sel) = s.terminals.selected_text() {
                tx.copy(sel);
            } else {
                s.terminals.request_agent_copy();
            }
        }),
        on_select_all: Rc::new(|s, _| {
            s.active_pane = ActivePane::Terminal;
            s.terminals.select_all();
        }),
        on_open_link: Rc::new(|s, target, tx| {
            s.terminals.end_selection_drag();
            crate::terminal_chooser::open_terminal_link(s, target, tx);
        }),
        on_transcript_fold: Rc::new(|s, id, _| {
            s.terminals.end_selection_drag();
            s.terminals.send_transcript_fold(id);
        }),
        is_ime_active: Rc::new(terminal_accepts_ime),
        is_drop_hover: Rc::new(|s| s.terminal_drop_hover),
        on_drop_hover: Rc::new(|s, over, _| {
            s.terminal_drop_hover = over;
        }),
        on_drop_files: Rc::new(|s, files, tx| {
            crate::terminal_chooser::drop_files_into_terminal(s, files);
            s.focus_terminal_if_visible(tx);
        }),
        on_context_menu: Rc::new(|s, press, _| {
            s.active_pane = ActivePane::Terminal;
            let has_sel = s.terminals.has_any_selection();
            let is_agent = s.terminals.active_tab().is_some_and(|t| {
                matches!(t.kind, selt_terminal::state::TerminalTabKind::Agent { .. })
            });
            s.context_menu = Some(terminal_context_menu(
                has_sel,
                is_agent,
                s.prefs.show_thinking,
                press.x,
                press.y,
            ));
        }),
        on_minimize: Rc::new(|s, _| s.minimize_terminal()),
    }
}

fn terminal_ime_overlay_guards(s: &AppState) -> bool {
    let explorer_open = s.show_explorer && !s.terminal_fullscreen;
    s.active_modal == ActiveModal::None
        && !s.palette.open
        && !s.terminal_chooser.open
        && s.pending_unsaved.is_none()
        && (!explorer_open
            || (s.pending_delete.is_none()
                && s.new_entry_kind.is_none()
                && s.rename_target.is_none()))
}

#[allow(clippy::too_many_arguments)]
fn finish_terminal_selection_drag(
    mgr: &mut selt_terminal::state::TerminalManager,
    phase: Phase,
    x: f32,
    y: f32,
    start_x: f32,
    start_y: f32,
    clicks: u32,
    tx: &mut Tx,
) {
    match phase {
        Phase::Down => mgr.start_selection(x, y, clicks),
        Phase::Move => {
            mgr.update_selection(x, y);
            if mgr.is_selection_autoscrolling() {
                tx.wake_after_key(rune::WakeKey::new(2), std::time::Duration::from_millis(45));
            }
        }
        Phase::Up => {
            let scrolled_during_drag = mgr.drag_did_scroll();
            mgr.end_selection_drag();
            let dist = (x - start_x).hypot(y - start_y);
            if clicks <= 1 && dist < 3.0 && !scrolled_during_drag {
                mgr.clear_selection();
            } else {
                mgr.update_selection(x, y);
                mgr.end_selection_drag();
            }
        }
    }
}

pub(crate) fn terminal_accepts_ime(s: &AppState) -> bool {
    (s.show_terminal || s.terminal_fullscreen)
        && s.active_pane == ActivePane::Terminal
        && s.terminals.active_tab().is_some()
        && !s.terminals.find.open
        && !s.terminals.tab_rename.is_open()
        && terminal_ime_overlay_guards(s)
}

pub(crate) fn shell_accepts_ime(s: &AppState) -> bool {
    !s.terminal_fullscreen
        && s.right_pane == RightPane::Shell
        && s.active_pane == ActivePane::Shell
        && s.shells.active_tab().is_some()
        && !s.shells.find.open
        && !s.shells.tab_rename.is_open()
        && terminal_ime_overlay_guards(s)
}

pub(crate) fn shell_hooks() -> TerminalHooks<AppState> {
    TerminalHooks {
        get: Rc::new(|s| &s.shells),
        get_find_mut: Rc::new(|s| &mut s.shells.find.query),
        get_tab_rename_mut: Rc::new(|s| &mut s.shells.tab_rename.edit),
        has_project: Rc::new(|s| s.workspace.active_project().is_some()),
        on_new_tab: Rc::new(|s, tx| s.open_shell_chooser(tx)),
        on_new_agent: Rc::new(|s, tx| {
            s.spawn_core_agent();
            s.focus_terminal_if_visible(tx);
        }),
        on_new_shell: Rc::new(|s, tx| s.spawn_right_shell(tx)),
        on_open_folder: Rc::new(|s, tx| s.run_command("open-folder", tx)),
        on_activate_tab: Rc::new(|s, idx, tx| {
            s.active_pane = ActivePane::Shell;
            let clicked_id = s.shells.tabs.get(idx).map(|t| t.id.as_str());
            if s.shells.tab_rename.is_open()
                && s.shells.tab_rename.target_tab_id.as_deref() != clicked_id
            {
                s.shells.cancel_tab_rename();
            }
            s.shells.activate_tab(idx);
            if !s.shells.tab_rename.is_open() {
                tx.focus_when_shown("shell-terminal-viewport", false);
            }
        }),
        on_close_tab: Rc::new(|s, idx, tx| {
            s.shells.close_tab(idx);
            if s.shells.visible_tab_indices().is_empty() && s.right_pane == RightPane::Shell {
                s.close_right_pane_completely();
                s.save_layout_prefs();
                s.focus_terminal_if_visible(tx);
            } else {
                tx.focus_when_shown("shell-terminal-viewport", false);
            }
        }),
        on_move_tab: Rc::new(|s, from, to, _| {
            s.active_pane = ActivePane::Shell;
            s.shells.move_tab(from, to);
        }),
        on_begin_tab_rename: Rc::new(|s, idx, tx| {
            if s.shells.start_tab_rename(idx) {
                s.active_pane = ActivePane::Shell;
                tx.focus("shell-terminal-tab-rename-input", false);
            }
        }),
        on_commit_tab_rename: Rc::new(|s, tx| {
            let _ = s.shells.commit_tab_rename();
            tx.focus_when_shown("shell-terminal-viewport", false);
        }),
        on_cancel_tab_rename: Rc::new(|s, tx| {
            s.shells.cancel_tab_rename();
            tx.focus_when_shown("shell-terminal-viewport", false);
        }),
        on_tab_context_menu: Rc::new(|_s, _idx, _x, _y, _| {}),
        on_toggle_find: Rc::new(|s, tx| {
            if s.shells.toggle_find() {
                tx.focus("shell-terminal-find-input", false);
            } else {
                tx.focus("shell-terminal-viewport", false);
            }
        }),
        on_find_step: Rc::new(|s, dir, _| s.shells.step_find(dir)),
        on_jump_bottom: Rc::new(|s, _| s.shells.scroll_active_to_bottom()),
        on_viewport_layout: Rc::new(|s, rect, _| {
            s.shells.resize_active_to_pixels(rect[2], rect[3]);
        }),
        on_wheel: Rc::new(|s, ev, _| s.shells.handle_wheel(ev.dy, ev.x, ev.y)),
        on_focus: Rc::new(|s, _| {
            s.active_pane = ActivePane::Shell;
        }),
        on_key: Rc::new(|s, ev, tx| {
            if s.active_modal == ActiveModal::TerminalChooser || s.terminal_chooser.open {
                return crate::terminal_chooser::handle_chooser_key(s, ev, tx);
            }
            s.active_pane = ActivePane::Shell;
            s.shells.send_key(ev)
        }),
        on_paste: Rc::new(|s, txt, _| {
            s.active_pane = ActivePane::Shell;
            s.shells.send_paste(&txt)
        }),
        on_selection_drag: Rc::new(|s, phase, x, y, start_x, start_y, clicks, shift_held, tx| {
            s.active_pane = ActivePane::Shell;
            s.context_menu = None;
            if s.shells.handle_mouse_event(phase, x, y, shift_held) {
                return;
            }
            if phase == Phase::Down && s.shells.tab_rename.is_open() {
                let _ = s.shells.commit_tab_rename();
            }
            finish_terminal_selection_drag(
                &mut s.shells,
                phase,
                x,
                y,
                start_x,
                start_y,
                clicks,
                tx,
            );
        }),
        on_selection_drag_cancel: Rc::new(|s, _| s.shells.end_selection_drag()),
        on_copy: Rc::new(|s, tx| {
            if let Some(sel) = s.shells.selected_text() {
                tx.copy(sel);
            }
        }),
        on_select_all: Rc::new(|s, _| {
            s.active_pane = ActivePane::Shell;
            s.shells.select_all();
        }),
        on_open_link: Rc::new(|s, target, tx| {
            s.shells.end_selection_drag();
            crate::terminal_chooser::open_terminal_link(s, target, tx);
        }),
        on_transcript_fold: Rc::new(|s, id, _| {
            s.shells.end_selection_drag();
            s.shells.send_transcript_fold(id);
        }),
        is_ime_active: Rc::new(shell_accepts_ime),
        is_drop_hover: Rc::new(|_| false),
        on_drop_hover: Rc::new(|_, _, _| {}),
        on_drop_files: Rc::new(|s, files, tx| {
            let escaped = files
                .iter()
                .map(|p| {
                    let raw = p.to_string_lossy();
                    format!("'{}'", raw.replace('\'', "'\\''"))
                })
                .collect::<Vec<_>>()
                .join(" ");
            if !escaped.is_empty() {
                s.shells.send_paste(&format!("{escaped} "));
            }
            tx.focus_when_shown("shell-terminal-viewport", false);
        }),
        on_context_menu: Rc::new(|_, _, _| {}),
        on_minimize: Rc::new(|s, tx| {
            s.close_right_pane_completely();
            s.save_layout_prefs();
            s.focus_terminal_if_visible(tx);
        }),
    }
}

pub(crate) fn reset_preview_tab_transient_ui(s: &mut AppState) {
    s.preview_inspect_drag = None;
    s.preview_note_input = TextEdit::new("");
    s.preview_confirm_clear_site = None;
    s.preview_expanded_log = None;
    s.preview_wheel_accum = [0.0, 0.0];
}

pub(crate) fn close_preview_tab_at(s: &mut AppState, idx: usize, tx: &mut Tx) {
    let _ = s.poll_bg_preview_rpc();
    if s.guard_preview_busy() {
        return;
    }
    let closed_info = s
        .previews
        .sessions()
        .get(idx)
        .map(|sess| (sess.state.preview_id.clone(), sess.state.project_id.clone()));
    s.previews.close_preview(idx);
    reset_preview_tab_transient_ui(s);
    if let Some((pid, proj_id)) = closed_info
        && let Some(waiters) = s.pending_cli_handoffs.remove(&pid)
    {
        let open_tabs = s.previews.open_tabs_json_for_project(&proj_id);
        for (_, waiter_tx) in waiters {
            let _ = waiter_tx.send(selt_runtime::cli_server::CliControlResponse::ok_data(
                serde_json::json!({
                    "previewId": pid,
                    "decision": "cancel",
                    "reason": "preview tab closed",
                    "openTabs": open_tabs,
                }),
            ));
        }
    }
    if s.previews.visible_session_indices().is_empty() {
        s.preview_errors_open = false;
        if s.right_pane == RightPane::Preview {
            s.close_right_pane_completely();
            s.save_layout_prefs();
            s.focus_terminal_if_visible(tx);
        }
    }
    s.sync_preview_visibility();
    let _ = s.sync_preview_pixels();
}

pub(crate) fn clear_active_preview_site(s: &mut AppState) {
    if let Some((id, url, is_private)) = s.previews.active_session().map(|p| {
        (
            p.state.preview_id.clone(),
            p.state.url.clone(),
            p.state.private,
        )
    }) {
        if let Err(err) = s.previews.clear_session(&id) {
            s.push_toast(crate::notifications::ToastTone::Error, err);
            return;
        }
        if !is_private && url != "about:blank" {
            let _ = s.previews.reload(&id);
        }
        let msg = if is_private {
            "Cleared cookies & storage for this private tab".to_string()
        } else if let Ok(norm) = selt_shared::web_preview::normalize_preview_url(&url) {
            format!("Cleared cookies & storage for {}", norm.host)
        } else {
            "Cleared site cookies & storage".to_string()
        };
        s.push_info_toast(msg);
    }
}

pub(crate) fn preview_hooks() -> PreviewHooks<AppState> {
    PreviewHooks {
        on_focus_pane: Rc::new(|s, _| s.active_pane = ActivePane::Preview),
        on_activate_tab: Rc::new(|s, idx, tx| {
            if s.guard_preview_busy() {
                return;
            }
            s.active_pane = ActivePane::Preview;
            reset_preview_tab_transient_ui(s);
            s.previews.activate_tab(idx);
            s.previews
                .sync_tab_visibility(s.right_pane == RightPane::Preview && !s.terminal_fullscreen);
            tx.scroll_into_view_in("preview-tabs-scroll", format!("preview-tab-{idx}"));
            let _ = s.sync_preview_pixels();
        }),
        on_close_tab: Rc::new(close_preview_tab_at),
        on_tab_context_menu: Rc::new(|s, idx, x, y, _| {
            s.active_pane = ActivePane::Preview;
            let visible_count = s.previews.visible_session_indices().len();
            if idx < s.previews.sessions().len() {
                s.context_menu = Some(preview_tab_context_menu(idx, visible_count, x, y));
            }
        }),
        on_new_tab: Rc::new(|s, url, tx| {
            s.active_pane = ActivePane::Preview;
            reset_preview_tab_transient_ui(s);
            s.open_new_preview_tab(url);
            s.previews
                .sync_tab_visibility(s.right_pane == RightPane::Preview && !s.terminal_fullscreen);
            if let Some(idx) = s.previews.active_index() {
                tx.scroll_into_view_in("preview-tabs-scroll", format!("preview-tab-{idx}"));
            }
        }),
        on_toggle_expand: Rc::new(|s, _| s.toggle_preview_expand()),
        on_minimize: Rc::new(|s, tx| {
            s.minimize_editor();
            s.previews.sync_tab_visibility(false);
            s.focus_terminal_if_visible(tx);
        }),
        get_url_mut: Rc::new(|s| &mut s.preview_url_input),
        on_navigate: Rc::new(|s, tx| {
            s.active_pane = ActivePane::Preview;
            let url = s.preview_url_input.text.clone();
            s.preview_confirm_clear_site = None;
            s.open_preview_url(&url);
            s.previews
                .sync_tab_visibility(s.right_pane == RightPane::Preview && !s.terminal_fullscreen);
            tx.focus("preview-canvas", false);
        }),
        on_back: Rc::new(|s, _| {
            s.active_pane = ActivePane::Preview;
            s.preview_confirm_clear_site = None;
            if s.guard_preview_busy() {
                return;
            }
            if let Some(id) = s.active_preview_id()
                && let Err(err) = s.previews.back(&id)
            {
                s.push_toast(crate::notifications::ToastTone::Error, err);
            }
        }),
        on_forward: Rc::new(|s, _| {
            s.active_pane = ActivePane::Preview;
            s.preview_confirm_clear_site = None;
            if s.guard_preview_busy() {
                return;
            }
            if let Some(id) = s.active_preview_id()
                && let Err(err) = s.previews.forward(&id)
            {
                s.push_toast(crate::notifications::ToastTone::Error, err);
            }
        }),
        on_reload: Rc::new(|s, _| {
            s.active_pane = ActivePane::Preview;
            s.preview_confirm_clear_site = None;
            if s.guard_preview_busy() {
                return;
            }
            if let Some(id) = s.active_preview_id()
                && let Err(err) = s.previews.reload(&id)
            {
                s.push_toast(crate::notifications::ToastTone::Error, err);
            }
        }),
        on_stop_loading: Rc::new(|s, _| {
            s.active_pane = ActivePane::Preview;
            if s.guard_preview_busy() {
                return;
            }
            if let Some(id) = s.active_preview_id() {
                s.previews.stop_loading(&id);
            }
        }),
        on_restart_sidecar: Rc::new(|s, _| {
            s.active_pane = ActivePane::Preview;
            if s.guard_preview_busy() {
                return;
            }
            if let Err(err) = s.previews.restart_sidecar() {
                s.push_toast(crate::notifications::ToastTone::Error, err);
            } else {
                s.sync_preview_visibility();
                s.push_info_toast("Preview engine restarted");
                let _ = s.sync_preview_pixels();
            }
        }),
        on_cycle_viewport: Rc::new(|s, _| {
            s.active_pane = ActivePane::Preview;
            if s.guard_preview_busy() {
                return;
            }
            if let Some((id, next)) = s
                .previews
                .active_session()
                .map(|p| (p.state.preview_id.clone(), p.state.viewport.next()))
                && let Err(err) = s.previews.set_viewport(&id, next)
            {
                s.push_toast(crate::notifications::ToastTone::Error, err);
            }
        }),
        on_toggle_inspect: Rc::new(|s, _| {
            s.active_pane = ActivePane::Preview;
            if s.guard_preview_busy() {
                return;
            }
            s.preview_inspect_drag = None;
            if let Some((id, enabled)) = s
                .previews
                .active_session()
                .map(|p| (p.state.preview_id.clone(), !p.state.inspect))
                && let Err(err) = s.previews.set_inspect(&id, enabled)
            {
                s.push_toast(crate::notifications::ToastTone::Error, err);
            }
        }),
        on_toggle_errors: Rc::new(|s, _| {
            s.active_pane = ActivePane::Preview;
            s.preview_errors_open = !s.preview_errors_open;
        }),
        on_toggle_more: Rc::new(|s, _| {
            s.active_pane = ActivePane::Preview;
            s.preview_more_open = !s.preview_more_open;
        }),
        on_clear_session: Rc::new(|s, _| {
            s.active_pane = ActivePane::Preview;
            if s.guard_preview_busy() {
                return;
            }
            let Some(id) = s.active_preview_id() else {
                return;
            };
            if s.preview_confirm_clear_site.as_deref() == Some(id.as_str()) {
                s.preview_confirm_clear_site = None;
                clear_active_preview_site(s);
            } else {
                s.preview_confirm_clear_site = Some(id);
            }
        }),
        on_toggle_private: Rc::new(|s, _| {
            s.active_pane = ActivePane::Preview;
            if s.guard_preview_busy() {
                return;
            }
            s.preview_confirm_clear_site = None;
            if let Some((id, next)) = s
                .previews
                .active_session()
                .map(|p| (p.state.preview_id.clone(), !p.state.private))
                && let Err(err) = s.previews.set_private(&id, next)
            {
                s.push_toast(crate::notifications::ToastTone::Error, err);
            }
        }),
        on_resolve_handoff: Rc::new(|s, decision: HandoffDecision, _| {
            s.active_pane = ActivePane::Preview;
            if s.guard_preview_busy() {
                return;
            }
            if let Some(id) = s.active_preview_id() {
                s.resolve_preview_handoff_action(&id, decision);
            }
        }),
        on_canvas_pointer: Rc::new(|s, phase, x, y, clicks, button, modifiers, _| {
            s.active_pane = ActivePane::Preview;
            s.context_menu = None;
            s.preview_confirm_clear_site = None;
            if matches!(phase, PreviewPointerPhase::Down) && s.guard_preview_busy() {
                return;
            }
            if let Some((id, inspect)) = s
                .previews
                .active_session()
                .map(|p| (p.state.preview_id.clone(), p.state.inspect))
            {
                if inspect && button == PreviewMouseButton::Left {
                    match phase {
                        PreviewPointerPhase::Down => {
                            s.preview_inspect_drag = Some((x, y, x, y));
                        }
                        PreviewPointerPhase::Move => {
                            if let Some((sx, sy, _, _)) = s.preview_inspect_drag {
                                s.preview_inspect_drag = Some((sx, sy, x, y));
                            } else {
                                s.preview_inspect_drag = Some((x, y, x, y));
                            }
                        }
                        PreviewPointerPhase::Up => {
                            let drag = s.preview_inspect_drag.take();
                            let res = if let Some((sx, sy, _, _)) = drag
                                && (x - sx).abs() >= 8
                                && (y - sy).abs() >= 8
                            {
                                let rect = selt_shared::web_preview::WebPreviewRect {
                                    x: sx.min(x).max(0),
                                    y: sy.min(y).max(0),
                                    width: (x - sx).unsigned_abs(),
                                    height: (y - sy).unsigned_abs(),
                                };
                                s.previews.set_region_selection(&id, rect);
                                Ok(())
                            } else {
                                s.previews.pick_at(&id, x, y)
                            };
                            let _ = s.previews.exit_inspect_keep_selection(&id);
                            if let Err(err) = res {
                                s.push_toast(crate::notifications::ToastTone::Error, err);
                            }
                        }
                    }
                } else {
                    s.previews
                        .pointer_event_with(&id, phase, x, y, clicks, button, modifiers);
                }
            }
        }),
        on_canvas_drag_cancel: Rc::new(|s, _| {
            s.preview_inspect_drag = None;
            if let Some((id, inspect)) = s
                .previews
                .active_session()
                .map(|p| (p.state.preview_id.clone(), p.state.inspect))
                && !inspect
            {
                s.previews.pointer_event_with(
                    &id,
                    PreviewPointerPhase::Up,
                    0,
                    0,
                    0,
                    PreviewMouseButton::Left,
                    0,
                );
            }
        }),
        on_canvas_key: Rc::new(|s, ev, tx| {
            s.active_pane = ActivePane::Preview;
            if s.guard_preview_busy() {
                return false;
            }
            s.handle_preview_canvas_key(ev, tx)
        }),
        on_canvas_context_menu: Rc::new(|s, x, y, _| {
            s.active_pane = ActivePane::Preview;
            if s.guard_preview_busy() {
                return;
            }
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
        on_canvas_wheel: Rc::new(
            |s, dx, dy, local_pt, frame, viewport, scale, modifiers, _| {
                let Some(id) = s.active_preview_id() else {
                    return;
                };
                // Read live canvas span instead of stale view-time dimensions.
                let span = s.previews.canvas_span();
                let pos = map_canvas_point(span, frame, viewport, local_pt, scale, false);
                // Rune wheel deltas are in pixels where +dy scrolls up; BrowserEngineCommand::Scroll uses +dy = down.
                s.preview_wheel_accum[0] += -dx * 1.5;
                s.preview_wheel_accum[1] += -dy * 1.5;
                let scroll_dx = if s.preview_wheel_accum[0].abs() >= 1.0 {
                    let v = s.preview_wheel_accum[0].trunc();
                    s.preview_wheel_accum[0] -= v;
                    v as i32
                } else {
                    0
                };
                let scroll_dy = if s.preview_wheel_accum[1].abs() >= 1.0 {
                    let v = s.preview_wheel_accum[1].trunc();
                    s.preview_wheel_accum[1] -= v;
                    v as i32
                } else {
                    0
                };
                if scroll_dx != 0 || scroll_dy != 0 {
                    let (x, y) = pos.map_or((None, None), |(px, py)| (Some(px), Some(py)));
                    s.previews
                        .scroll_with(&id, scroll_dx, scroll_dy, x, y, modifiers);
                }
            },
        ),
        on_canvas_hover: Rc::new(|s, pos, modifiers, tx| {
            tx.live_only();
            if let Some(id) = s.active_preview_id() {
                match pos {
                    Some((x, y)) => s.previews.hover_with(&id, x, y, false, modifiers),
                    None => s.previews.hover_with(&id, 0, 0, true, modifiers),
                }
            }
        }),
        on_canvas_layout: Rc::new(|s, span, scale, tx| {
            let prev = s.previews.canvas_span();
            s.previews.set_canvas_span(span);
            if span[0] >= 100.0 && span[1] >= 100.0 {
                s.previews.resize_active_to_canvas(
                    span[0].round() as u32,
                    span[1].round() as u32,
                    scale,
                );
            }
            if (prev[0] - span[0]).abs() < 1.0 && (prev[1] - span[1]).abs() < 1.0 {
                tx.live_only();
            }
        }),
        get_note_mut: Rc::new(|s| &mut s.preview_note_input),
        on_toggle_include_errors: Rc::new(|s, _| {
            s.active_pane = ActivePane::Preview;
            s.preview_include_errors = !s.preview_include_errors;
        }),
        on_send_selection: Rc::new(|s, _| s.send_preview_selection_to_terminal()),
        on_dismiss_selection: Rc::new(|s, _| {
            s.active_pane = ActivePane::Preview;
            if s.guard_preview_busy() {
                return;
            }
            if let Some(id) = s.active_preview_id() {
                s.previews.clear_selection(&id);
            }
            s.preview_note_input = TextEdit::new("");
        }),
        on_select_drawer_tab: Rc::new(|s, tab, _| {
            s.active_pane = ActivePane::Preview;
            if s.preview_drawer_tab != tab {
                s.preview_drawer_tab = tab;
                s.preview_expanded_log = None;
            }
        }),
        get_drawer_filter_mut: Rc::new(|s| &mut s.preview_drawer_filter),
        on_toggle_expand_log: Rc::new(|s, idx, _| {
            s.active_pane = ActivePane::Preview;
            if s.preview_expanded_log == Some(idx) {
                s.preview_expanded_log = None;
            } else {
                s.preview_expanded_log = Some(idx);
            }
        }),
        on_copy_log_line: Rc::new(|s, line, tx| {
            s.active_pane = ActivePane::Preview;
            tx.copy(line.to_string());
            s.push_info_toast("Copied log line");
        }),
        on_copy_all_logs: Rc::new(|s, tx| {
            s.active_pane = ActivePane::Preview;
            let Some(sess) = s.previews.active_session() else {
                return;
            };
            let raw_lines: &[String] = match s.preview_drawer_tab {
                PreviewDrawerTab::Errors => &sess.errors,
                PreviewDrawerTab::Console => &sess.console_logs,
                PreviewDrawerTab::Network => &sess.network_logs,
            };
            let query = s.preview_drawer_filter.text.trim().to_ascii_lowercase();
            let joined = raw_lines
                .iter()
                .filter(|line| query.is_empty() || line.to_ascii_lowercase().contains(&query))
                .cloned()
                .collect::<Vec<_>>()
                .join("\n");
            if !joined.is_empty() {
                tx.copy(joined);
                s.push_info_toast("Copied visible log lines");
            }
        }),
        get_errors_note_mut: Rc::new(|s| &mut s.preview_errors_note_input),
        on_send_errors: Rc::new(|s, _| s.send_preview_errors_to_terminal()),
        on_clear_errors: Rc::new(|s, _| {
            s.active_pane = ActivePane::Preview;
            if s.guard_preview_busy() {
                return;
            }
            if let Some(id) = s.active_preview_id() {
                let kind = match s.preview_drawer_tab {
                    PreviewDrawerTab::Errors => PreviewLogKind::Errors,
                    PreviewDrawerTab::Console => PreviewLogKind::Console,
                    PreviewDrawerTab::Network => PreviewLogKind::Network,
                };
                s.previews.clear_logs(&id, kind);
                s.preview_expanded_log = None;
            }
        }),
    }
}

pub(crate) fn explorer_content_hooks() -> ExplorerContentHooks<AppState> {
    ExplorerContentHooks {
        on_open_hit: Rc::new(|s, idx, rel, line, col, tx| {
            s.explorer_content.selected_hit = idx;
            s.active_pane = ActivePane::Editor;
            s.open_file(&rel, false);
            s.editor.goto_line_col(line, col);
            s.editor.scroll_active_caret_into_view(tx);
        }),
        on_rerun: Rc::new(|s, _| {
            if let Some(root) = s.active_root() {
                let wake = s.bg_wake.clone();
                s.explorer_content.rerun_with_waker(&root, wake);
            }
        }),
        on_clear: Rc::new(|s, _| s.explorer_content.clear()),
        on_key: Rc::new(|s, ev, tx| match s.explorer_content.handle_key(ev) {
            Some(Some((rel, line, col))) => {
                s.active_pane = ActivePane::Editor;
                s.open_file(&rel, false);
                s.editor.goto_line_col(line, col);
                s.editor.scroll_active_caret_into_view(tx);
                true
            }
            Some(None) => {
                let key = format!("explorer-content-hit-{}", s.explorer_content.selected_hit);
                tx.scroll_into_view_in("explorer-content-results", key);
                true
            }
            None => false,
        }),
    }
}
