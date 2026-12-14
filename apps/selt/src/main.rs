//! Selt desktop shell rendered natively via `anomalyco/rune`.

#![forbid(unsafe_code)]

mod app;
mod explorer;
mod palette;
mod preview;
mod theme;
mod topbar;

use std::rc::Rc;

use rune::tok::{TextStyle, space, type_};
use rune::{
    App, AppSpec, ColorScheme, Cx, El, Key, KeyEvent, TextEdit, Titlebar, Tx, Waker, col, el, row,
    spacer, text,
};
use selt_editor::view::{EditorHooks, editor_pane};
use selt_shared::preferences::ThemeId;
use selt_shared::web_preview::HandoffDecision;
use selt_terminal::state::TerminalLayout;
use selt_terminal::view::{TerminalHooks, terminal_pane};

use app::AppState;
use explorer::{ExplorerHooks, ExplorerProps, files_panel, project_rail};
use palette::{PaletteHooks, PaletteMode, palette_overlay};
use preview::{PreviewHooks, PreviewProps, web_preview_pane};
use theme::{SeltPalette, palette};
use topbar::{TOPBAR_HEIGHT, TopbarHooks, TopbarProps, topbar, topbar_popovers};

fn status_bar(state: &AppState, p: SeltPalette) -> El {
    let mono = TextStyle::new(11.0, 400.0).mono();
    let mut left = row().grow(1.0).min_w(0.0).center_y().gap(10.0);

    if !state.show_explorer {
        left = left.child(
            el().key("restore-explorer")
                .role("button")
                .label("Show explorer")
                .focusable(true)
                .h(18.0)
                .px(space::S2)
                .center()
                .radius(5.0)
                .fill(p.bg_panel)
                .hover(p.bg_raised)
                .border(1.0, p.border)
                .on_press(|s: &mut AppState| s.show_explorer = true)
                .child(
                    text("Explorer")
                        .font(type_::LABEL)
                        .color(p.text)
                        .a11y_hidden(),
                ),
        );
    }

    let cwd_or_status = state.status_message.clone().unwrap_or_else(|| {
        state
            .workspace
            .active_project()
            .map(|proj| proj.root.to_string_lossy().to_string())
            .unwrap_or_else(|| "No folder open".to_string())
    });

    left = left.child(text(cwd_or_status).font(mono).color(p.text_dim).truncate());

    let working = state.terminals.activity.working_count();
    let attention = state.terminals.activity.attention_items().len();
    let activity_label = if attention > 0 {
        format!("{attention} blocked")
    } else if working > 0 {
        format!("{working} working")
    } else {
        "idle".to_string()
    };
    let activity_color = if attention > 0 {
        p.yellow
    } else if working > 0 {
        p.accent
    } else {
        p.text_dim
    };

    row()
        .key("status-bar")
        .w_full()
        .h(24.0)
        .px(6.0)
        .center_y()
        .gap(10.0)
        .child(left)
        .child(spacer())
        .child(text(activity_label).font(mono).color(activity_color))
}

fn explorer_hooks() -> ExplorerHooks<AppState> {
    ExplorerHooks {
        on_open_folder_picked: Rc::new(|s, path, _| {
            if let Err(err) = s.open_project_dir(&path) {
                s.status_message = Some(err);
            }
        }),
        on_hide_explorer: Rc::new(|s, _| s.show_explorer = false),
        on_select_project: Rc::new(|s, idx, _| {
            if s.workspace.set_active(idx) {
                s.expanded_dirs.clear();
                s.refresh_active_branch();
                s.refresh_tree();
            }
        }),
        on_close_project: Rc::new(|s, idx, _| {
            s.workspace.close_project(idx);
            s.sync_watcher_roots();
            s.refresh_active_branch();
            s.refresh_tree();
        }),
        get_filter_mut: Rc::new(|s| &mut s.explorer_filter),
        on_filter_change: Rc::new(|s, _| s.refresh_tree()),
        on_refresh_tree: Rc::new(|s, _| s.refresh_tree()),
        on_start_new_entry: Rc::new(|s, kind, _| {
            s.new_entry_kind = Some(kind);
            s.new_entry_input = TextEdit::new("");
        }),
        get_new_entry_mut: Rc::new(|s| &mut s.new_entry_input),
        on_confirm_new_entry: Rc::new(|s, _| s.create_new_entry()),
        on_cancel_new_entry: Rc::new(|s, _| {
            s.new_entry_kind = None;
            s.new_entry_input = TextEdit::new("");
        }),
        on_toggle_dir: Rc::new(|s, rel, _| {
            if !s.expanded_dirs.remove(&rel) {
                s.expanded_dirs.insert(rel);
            }
            s.refresh_tree();
        }),
        on_open_file: Rc::new(|s, rel, _| s.open_file(&rel, true)),
    }
}

fn topbar_hooks() -> TopbarHooks<AppState> {
    TopbarHooks {
        on_toggle_explorer: Rc::new(|s, _| s.show_explorer = !s.show_explorer),
        on_open_palette: Rc::new(|s, _| {
            s.attention_open = false;
            s.settings_open = false;
            let root = s.active_root();
            s.palette.open_with(PaletteMode::Commands, root.as_deref());
        }),
        on_toggle_attention: Rc::new(|s, _| {
            s.settings_open = false;
            s.attention_open = !s.attention_open;
        }),
        on_toggle_preview: Rc::new(|s, _| s.show_preview = !s.show_preview),
        on_toggle_editor: Rc::new(|s, _| {
            if s.show_preview {
                s.show_preview = false;
                s.show_editor = true;
            } else {
                s.show_editor = !s.show_editor;
            }
        }),
        on_toggle_settings: Rc::new(|s, _| {
            s.attention_open = false;
            s.settings_open = !s.settings_open;
        }),
        on_select_theme: Rc::new(|s, theme, tx| {
            s.prefs.theme = theme;
            let _ = s.workspace.save_preferences(&s.prefs);
            tx.set_color_scheme(if theme == ThemeId::Light {
                ColorScheme::Light
            } else {
                ColorScheme::Dark
            });
        }),
        on_select_layout: Rc::new(|s, layout, _| {
            s.terminals.layout = layout;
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
            if idx < s.editor.tabs.len() {
                s.editor.active = Some(idx);
            }
        }),
        on_close_tab: Rc::new(|s, idx, _| {
            if let Some((rel_path, language)) = s.editor.close_tab(idx)
                && let Some(root) = s.active_root()
            {
                s.lsp.did_close(&root, &rel_path, &language);
            }
        }),
        on_save_active: Rc::new(|s, _| s.save_active_file()),
        on_after_edit: Rc::new(|s, _| s.on_after_editor_edit()),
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
        on_activate_tab: Rc::new(|s, idx, _| s.terminals.activate_tab(idx)),
        on_close_tab: Rc::new(|s, idx, _| s.terminals.close_tab(idx)),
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
        on_key: Rc::new(|s, ev, _| s.terminals.send_key(ev)),
        on_paste: Rc::new(|s, txt, _| s.terminals.send_paste(&txt)),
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
        on_canvas_click: Rc::new(|s, x, y, _| {
            if let Some((id, inspect)) = s
                .previews
                .active_session()
                .map(|p| (p.state.preview_id.clone(), p.state.inspect))
            {
                let res = if inspect {
                    s.previews.pick_at(&id, x, y)
                } else {
                    s.previews.pointer_click(&id, x, y)
                };
                if let Err(err) = res {
                    s.status_message = Some(err);
                }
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
        theme: state.prefs.theme,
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
        layout: state.terminals.layout,
    };
    let tb_hooks = topbar_hooks();

    let mut workspace = row().w_full().grow(1.0).min_h(0.0).gap(6.0);

    if state.show_explorer {
        let ex_props = ExplorerProps {
            projects: state.workspace.projects(),
            active_project: state.workspace.active_index(),
            active_file,
            expanded_dirs: &state.expanded_dirs,
            filter_edit: &state.explorer_filter,
            new_entry_kind: state.new_entry_kind,
            new_entry_edit: &state.new_entry_input,
            tree: &state.cached_tree,
            attention_count: attention_items.len(),
            working_count,
        };
        let ex_hooks = explorer_hooks();
        workspace = workspace
            .child(project_rail(&ex_props, p, &ex_hooks))
            .child(files_panel(&ex_props, p, &ex_hooks));
    }

    let term_el = if state.show_terminal {
        Some(terminal_pane(state, state.prefs.theme, &terminal_hooks()))
    } else {
        None
    };
    let ed_el = if state.show_preview {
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

    let mut panes = match state.terminals.layout {
        TerminalLayout::Left | TerminalLayout::Right => row(),
        TerminalLayout::Top | TerminalLayout::Bottom => col(),
    }
    .key("main-panes")
    .grow(1.0)
    .min_w(0.0)
    .min_h(0.0)
    .h_full()
    .gap(6.0);

    match state.terminals.layout {
        TerminalLayout::Left | TerminalLayout::Top => {
            if let Some(t) = term_el {
                panes = panes.child(t);
            }
            if let Some(e) = ed_el {
                panes = panes.child(e);
            }
        }
        TerminalLayout::Right | TerminalLayout::Bottom => {
            if let Some(e) = ed_el {
                panes = panes.child(e);
            }
            if let Some(t) = term_el {
                panes = panes.child(t);
            }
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
        .child(topbar(
            TopbarProps {
                theme: tb_props.theme,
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
                layout: tb_props.layout,
            },
            p,
            &tb_hooks,
        ))
        .child(body);

    if let Some(popover) = topbar_popovers(tb_props, p, &tb_hooks) {
        root = root.child(popover);
    }
    if let Some(overlay) = palette_overlay(&state.palette, p, &palette_hooks()) {
        root = root.child(overlay);
    }
    root
}

fn handle_global_key(state: &mut AppState, event: &KeyEvent, _tx: &mut Tx) -> bool {
    if matches!(event.key, Key::Escape) {
        if state.palette.open {
            state.palette.close();
            return true;
        }
        if state.attention_open || state.settings_open {
            state.attention_open = false;
            state.settings_open = false;
            return true;
        }
        if state.new_entry_kind.is_some() {
            state.new_entry_kind = None;
            return true;
        }
        return false;
    }
    if event.is_command('k') {
        state.attention_open = false;
        state.settings_open = false;
        let root = state.active_root();
        state
            .palette
            .open_with(PaletteMode::Commands, root.as_deref());
        return true;
    }
    if event.is_command('p') {
        state.attention_open = false;
        state.settings_open = false;
        let root = state.active_root();
        state
            .palette
            .open_with(PaletteMode::QuickOpen, root.as_deref());
        return true;
    }
    if event.is_command('f') && event.mods.alt {
        state.attention_open = false;
        state.settings_open = false;
        let root = state.active_root();
        state
            .palette
            .open_with(PaletteMode::ContentSearch, root.as_deref());
        return true;
    }
    if event.is_command('s') {
        state.save_active_file();
        return true;
    }
    if event.is_command('b') && event.mods.shift {
        state.show_preview = !state.show_preview;
        return true;
    }
    if event.is_command('b') {
        state.show_explorer = !state.show_explorer;
        return true;
    }
    if event.is_command('t') {
        let cwd = state.default_terminal_cwd();
        if state.terminals.spawn_shell(cwd).is_ok() {
            state.show_terminal = true;
        }
        return true;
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
    App::new(spec).titlebar(Titlebar::new(TOPBAR_HEIGHT)).run();
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::explorer::NewEntryKind;
    use rune::{Env, Runtime};
    use std::fs;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};

    static TEST_SEQ: AtomicU64 = AtomicU64::new(0);

    fn temp_dir(prefix: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "selt-ui-{prefix}-{}-{}",
            std::process::id(),
            TEST_SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&dir).unwrap();
        fs::canonicalize(&dir).unwrap()
    }

    fn test_runtime_with(state: AppState) -> Runtime<AppState> {
        let env = Env {
            system_dark: true,
            scale: 2.0,
        };
        let mut rt = Runtime::new(state, view, (1280.0, 800.0), env);
        rt.frame(0.0);
        rt
    }

    fn test_runtime() -> Runtime<AppState> {
        let data_dir = temp_dir("state");
        test_runtime_with(AppState::with_data_dir(data_dir))
    }

    #[test]
    fn default_layout_renders_all_primary_panes() {
        let rt = test_runtime();
        assert!(rt.presented("topbar").is_some());
        assert!(rt.presented("project-rail").is_some());
        assert!(rt.presented("files-panel").is_some());
        assert!(rt.presented("terminal-pane").is_some());
        assert!(rt.presented("editor-pane").is_some());
        assert!(rt.presented("status-bar").is_some());
    }

    #[test]
    fn clicking_theme_pill_switches_active_theme() {
        let mut rt = test_runtime();
        rt.click("topbar-settings");
        assert!(rt.find("settings-popover").is_some());
        rt.click("theme-light");
        assert_eq!(rt.state.prefs.theme, ThemeId::Light);
    }

    #[test]
    fn omnibar_opens_command_palette() {
        let mut rt = test_runtime();
        rt.click("topbar-omnibar");
        assert!(rt.state.palette.open);
        assert!(rt.find("command-palette").is_some());
    }

    #[test]
    fn toggle_and_restore_explorer_updates_project_rail() {
        let mut rt = test_runtime();
        rt.click("toggle-explorer");
        assert!(!rt.state.show_explorer);
        assert!(rt.find("project-rail").is_none());
        assert!(rt.find("files-panel").is_none());

        rt.click("restore-explorer");
        assert!(rt.state.show_explorer);
        assert!(rt.find("project-rail").is_some());
        assert!(rt.find("files-panel").is_some());
    }

    #[test]
    fn open_project_explorer_edit_and_save_round_trip() {
        let data_dir = temp_dir("edit-data");
        let proj = temp_dir("edit-proj");
        fs::write(proj.join("lib.rs"), "pub fn v() -> i32 { 1 }\n").unwrap();

        let mut state = AppState::with_data_dir(data_dir.clone());
        state.open_project_dir(&proj).unwrap();

        let mut rt = test_runtime_with(state);
        rt.click("tree-file-lib.rs");

        assert_eq!(
            rt.state.editor.active_tab().map(|t| t.rel_path.as_str()),
            Some("lib.rs")
        );

        rt.update(|s, _| {
            s.editor.active_text_edit_mut().unwrap().text = "pub fn v() -> i32 { 2 }\n".into();
            s.on_after_editor_edit();
        });
        rt.frame(1.0 / 60.0);
        assert!(rt.state.editor.active_tab().unwrap().dirty);

        rt.click("editor-save");

        assert!(!rt.state.editor.active_tab().unwrap().dirty);
        assert_eq!(
            fs::read_to_string(proj.join("lib.rs")).unwrap(),
            "pub fn v() -> i32 { 2 }\n"
        );

        let _ = fs::remove_dir_all(&data_dir);
        let _ = fs::remove_dir_all(&proj);
    }

    #[test]
    fn explorer_filter_narrows_tree() {
        let data_dir = temp_dir("filter-data");
        let proj = temp_dir("filter-proj");
        fs::write(proj.join("alpha.rs"), "").unwrap();
        fs::write(proj.join("beta.txt"), "").unwrap();

        let mut state = AppState::with_data_dir(data_dir.clone());
        state.open_project_dir(&proj).unwrap();

        let mut rt = test_runtime_with(state);
        assert!(rt.find("tree-file-alpha.rs").is_some());
        assert!(rt.find("tree-file-beta.txt").is_some());

        rt.update(|s, _| {
            s.explorer_filter.text = "alpha".into();
            s.refresh_tree();
        });
        rt.frame(1.0 / 60.0);

        assert!(rt.find("tree-file-alpha.rs").is_some());
        assert!(rt.find("tree-file-beta.txt").is_none());

        let _ = fs::remove_dir_all(&data_dir);
        let _ = fs::remove_dir_all(&proj);
    }

    #[test]
    fn command_palette_opens_and_executes_command() {
        let data_dir = temp_dir("pal-data");
        let mut state = AppState::with_data_dir(data_dir.clone());
        state.palette.open_with(PaletteMode::Commands, None);

        let mut rt = test_runtime_with(state);
        rt.update(|s, _| {
            s.palette.query.text = "toggle terminal".into();
        });
        rt.frame(1.0 / 60.0);
        assert!(rt.find("command-palette").is_some());
        assert!(rt.find("palette-cmd-toggle-terminal").is_some());

        rt.click("palette-cmd-toggle-terminal");

        assert!(!rt.state.palette.open);
        assert!(!rt.state.show_terminal);
        assert!(rt.find("command-palette").is_none());

        let _ = fs::remove_dir_all(&data_dir);
    }

    #[test]
    fn terminal_layout_switch_and_find_bar_via_command_palette() {
        let data_dir = temp_dir("term-layout-data");
        let mut state = AppState::with_data_dir(data_dir.clone());
        state.seed_workspace_scene();
        state.palette.open_with(PaletteMode::Commands, None);

        let mut rt = test_runtime_with(state);
        assert_eq!(rt.state.terminals.layout, TerminalLayout::Left);

        rt.update(|s, _| {
            s.palette.query.text = "terminal right".into();
        });
        rt.frame(1.0 / 60.0);
        rt.click("palette-cmd-layout-terminal-right");
        assert_eq!(rt.state.terminals.layout, TerminalLayout::Right);

        rt.update(|s, _| {
            s.palette.open_with(PaletteMode::Commands, None);
            s.palette.query.text = "find in terminal".into();
        });
        rt.frame(1.0 / 60.0);
        rt.click("palette-cmd-terminal-find");
        assert!(rt.state.terminals.find_open);
        assert!(rt.find("terminal-find-bar").is_some());

        let _ = fs::remove_dir_all(&data_dir);
    }

    #[test]
    fn create_new_entry_respects_active_write_lease() {
        let data_dir = temp_dir("lease-data");
        let proj = temp_dir("lease-proj");

        let mut state = AppState::with_data_dir(data_dir.clone());
        state.open_project_dir(&proj).unwrap();

        let lease = state.leases.acquire(&proj, "agent-term-1").unwrap();
        state.new_entry_kind = Some(NewEntryKind::File);
        state.new_entry_input.text = "blocked.rs".into();
        state.create_new_entry();

        assert!(!proj.join("blocked.rs").exists());
        assert!(
            state
                .status_message
                .as_deref()
                .is_some_and(|m| m.contains("write lease already held"))
        );

        assert!(state.leases.release(&lease));
        state.create_new_entry();
        assert!(proj.join("blocked.rs").exists());

        let _ = fs::remove_dir_all(&data_dir);
        let _ = fs::remove_dir_all(&proj);
    }

    #[test]
    fn web_preview_scene_controls_viewport_inspect_errors_handoff_and_send() {
        let mut state = AppState::with_data_dir(temp_dir("preview-scene"));
        state.seed_preview_scene();
        let mut rt = test_runtime_with(state);

        assert!(rt.presented("web-preview-pane").is_some());
        assert!(rt.presented("preview-handoff-bar").is_some());
        assert!(rt.presented("preview-picked-bar").is_some());
        assert!(rt.presented("preview-canvas").is_some());

        rt.click("preview-viewport");
        assert_eq!(
            rt.state.previews.active_session().unwrap().state.viewport,
            selt_shared::web_preview::WebPreviewViewport::Tablet
        );

        rt.click("preview-inspect");
        assert!(!rt.state.previews.active_session().unwrap().state.inspect);

        rt.click("preview-errors-toggle");
        assert!(rt.state.preview_errors_open);
        assert!(rt.presented("preview-errors-drawer").is_some());

        rt.click("preview-send-errors");
        let err_draft = rt.state.last_preview_draft.as_deref().unwrap();
        assert!(err_draft.starts_with(selt_shared::web_preview::PREVIEW_ERRORS_HEADER));

        rt.click("preview-handoff-cancel");
        assert!(
            rt.state
                .previews
                .active_session()
                .unwrap()
                .state
                .handoff
                .is_none()
        );
    }

    #[test]
    fn command_palette_opens_web_preview() {
        let mut state = AppState::with_data_dir(temp_dir("preview-cmd"));
        state.palette.open_with(PaletteMode::Commands, None);
        let mut rt = test_runtime_with(state);

        rt.update(|s, _| {
            s.palette.query.text = "open web preview".into();
        });
        rt.frame(1.0 / 60.0);
        rt.click("palette-cmd-open-web-preview");
        assert!(rt.state.show_preview);
        assert!(rt.presented("web-preview-pane").is_some());
    }

    #[test]
    fn preview_url_input_is_not_overwritten_by_polling() {
        let mut state = AppState::with_data_dir(temp_dir("preview-url-edit"));
        state.seed_preview_scene();
        let mut rt = test_runtime_with(state);

        rt.update(|s, _| {
            s.preview_url_input.text = "http://localhost:5173".into();
            s.poll_background();
        });
        rt.frame(1.0 / 60.0);

        assert_eq!(rt.state.preview_url_input.text, "http://localhost:5173");
    }

    #[test]
    fn opening_file_while_preview_active_switches_back_to_editor() {
        let data_dir = temp_dir("preview-open-file-data");
        let proj = temp_dir("preview-open-file-proj");
        fs::write(proj.join("app.rs"), "fn main() {}\n").unwrap();

        let mut state = AppState::with_data_dir(data_dir.clone());
        state.open_project_dir(&proj).unwrap();
        state.show_preview = true;

        let mut rt = test_runtime_with(state);
        assert!(rt.presented("web-preview-pane").is_some());

        rt.click("tree-file-app.rs");
        assert!(!rt.state.show_preview);
        assert!(rt.state.show_editor);
        assert!(rt.presented("editor-pane").is_some());

        let _ = fs::remove_dir_all(&data_dir);
        let _ = fs::remove_dir_all(&proj);
    }
}
