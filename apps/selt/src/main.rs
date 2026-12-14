//! Selt desktop shell rendered natively via `anomalyco/rune`.

#![forbid(unsafe_code)]

mod app;
mod explorer;
mod palette;
mod theme;

use std::rc::Rc;

use rune::tok::{TextStyle, space, type_};
use rune::{AppSpec, Cx, El, Key, KeyEvent, TextEdit, Tx, Waker, col, el, row, text};
use selt_editor::view::{EditorHooks, editor_pane};
use selt_shared::preferences::ThemeId;
use selt_terminal::state::TerminalLayout;
use selt_terminal::view::{TerminalHooks, terminal_pane};

use app::AppState;
use explorer::{ExplorerHooks, ExplorerProps, project_rail};
use palette::{PaletteHooks, PaletteMode, palette_overlay};
use theme::{SeltPalette, palette};

fn status_bar(state: &AppState, p: SeltPalette) -> El {
    let mono = TextStyle::new(11.0, 500.0).mono();
    let mut left = row().center_y().gap(space::S2);
    if !state.show_explorer {
        left = left.child(
            el().key("restore-explorer")
                .role("button")
                .label("Show explorer")
                .focusable(true)
                .h(18.0)
                .px(space::S2)
                .center()
                .radius(4.0)
                .fill(p.bg_raised)
                .hover(p.bg_hover)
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
    left = left.child(
        text(format!("Theme: {}", state.prefs.theme.label()))
            .font(mono)
            .color(p.text_dim),
    );
    if let Some(msg) = &state.status_message {
        left = left.child(text(msg.clone()).font(mono).color(p.text_dim).truncate());
    }

    row()
        .key("status-bar")
        .w_full()
        .h(26.0)
        .px(space::S3)
        .center_y()
        .justify_between()
        .fill(p.bg_panel)
        .border_sides([1.0, 0.0, 0.0, 0.0], p.border)
        .child(left)
        .child(text("Selt 0.2.0 · Rune").font(mono).color(p.accent))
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
                s.refresh_tree();
            }
        }),
        on_close_project: Rc::new(|s, idx, _| {
            s.workspace.close_project(idx);
            s.sync_watcher_roots();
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
        on_select_theme: Rc::new(|s, theme, _| {
            s.prefs.theme = theme;
            let _ = s.workspace.save_preferences(&s.prefs);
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

fn view(state: &AppState, _cx: &mut Cx<AppState>) -> El {
    let p = palette(state.prefs.theme);
    let mut workspace = row().w_full().grow(1.0).min_h(0.0);

    if state.show_explorer {
        let props = ExplorerProps {
            theme: state.prefs.theme,
            projects: state.workspace.projects(),
            active_project: state.workspace.active_index(),
            filter_edit: &state.explorer_filter,
            new_entry_kind: state.new_entry_kind,
            new_entry_edit: &state.new_entry_input,
            tree: &state.cached_tree,
            attention_count: state.terminals.activity.attention_items().len(),
            working_count: state.terminals.activity.working_count(),
        };
        workspace = workspace.child(project_rail(props, p, &explorer_hooks()));
    }

    let term_el = if state.show_terminal {
        Some(terminal_pane(state, state.prefs.theme, &terminal_hooks()))
    } else {
        None
    };
    let ed_el = if state.show_editor {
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
    .h_full();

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

    let mut root = col()
        .w_full()
        .h_full()
        .fill(p.bg)
        .child(workspace)
        .child(status_bar(state, p));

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
        if state.new_entry_kind.is_some() {
            state.new_entry_kind = None;
            return true;
        }
        return false;
    }
    if event.is_command('k') {
        let root = state.active_root();
        state
            .palette
            .open_with(PaletteMode::Commands, root.as_deref());
        return true;
    }
    if event.is_command('p') {
        let root = state.active_root();
        state
            .palette
            .open_with(PaletteMode::QuickOpen, root.as_deref());
        return true;
    }
    if event.is_command('f') && event.mods.alt {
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
    rune::run(AppSpec::<AppState> {
        setup: Some(setup_app),
        poll: Some(poll_app),
        on_key: Some(handle_global_key),
        scenes: &[
            ("light", |s| s.prefs.theme = ThemeId::Light),
            ("high-contrast", |s| s.prefs.theme = ThemeId::HighContrast),
            ("atom", |s| s.prefs.theme = ThemeId::Atom),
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
        ],
        ..AppSpec::new("Selt", (1280.0, 800.0), AppState::from_cli_args, view)
    });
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
        assert!(rt.presented("project-rail").is_some());
        assert!(rt.presented("terminal-pane").is_some());
        assert!(rt.presented("editor-pane").is_some());
        assert!(rt.presented("status-bar").is_some());
    }

    #[test]
    fn clicking_theme_pill_switches_active_theme() {
        let mut rt = test_runtime();
        let (x, y) = rt.find("theme-light").unwrap();
        rt.pointer_down(x, y);
        rt.pointer_up(x, y);
        rt.frame(1.0 / 60.0);
        assert_eq!(rt.state.prefs.theme, ThemeId::Light);
    }

    #[test]
    fn toggle_and_restore_explorer_updates_project_rail() {
        let mut rt = test_runtime();
        let (hx, hy) = rt.find("toggle-explorer").unwrap();
        rt.pointer_down(hx, hy);
        rt.pointer_up(hx, hy);
        rt.frame(1.0 / 60.0);
        assert!(!rt.state.show_explorer);
        assert!(rt.find("project-rail").is_none());

        let (rx, ry) = rt.find("restore-explorer").unwrap();
        rt.pointer_down(rx, ry);
        rt.pointer_up(rx, ry);
        rt.frame(1.0 / 60.0);
        assert!(rt.state.show_explorer);
        assert!(rt.find("project-rail").is_some());
    }

    #[test]
    fn open_project_explorer_edit_and_save_round_trip() {
        let data_dir = temp_dir("edit-data");
        let proj = temp_dir("edit-proj");
        fs::write(proj.join("lib.rs"), "pub fn v() -> i32 { 1 }\n").unwrap();

        let mut state = AppState::with_data_dir(data_dir.clone());
        state.open_project_dir(&proj).unwrap();

        let mut rt = test_runtime_with(state);
        let (fx, fy) = rt.find("tree-file-lib.rs").unwrap();
        rt.pointer_down(fx, fy);
        rt.pointer_up(fx, fy);
        rt.frame(1.0 / 60.0);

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

        let (sx, sy) = rt.find("editor-save").unwrap();
        rt.pointer_down(sx, sy);
        rt.pointer_up(sx, sy);
        rt.frame(1.0 / 60.0);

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
}
