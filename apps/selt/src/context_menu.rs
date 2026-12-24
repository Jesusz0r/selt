//! Floating right-click context menus across Terminal, Editor, Tabs, and Web Preview.

use rune::tok::{TextStyle, radius, space};
use rune::{Color, Cursor, El, Tx, col, el, row, text};
use selt_editor::kit::SeltPalette;
use selt_shared::web_preview::PreviewEditAction;

use crate::app::{ActivePane, AppState};
use crate::explorer::NewEntryKind;
use crate::explorer_ops::parent_dir_of;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum ContextAction {
    TerminalCopy,
    TerminalPaste,
    TerminalSelectAll,
    TerminalFind,
    TerminalToggleThinking,
    TerminalTabRename(usize),
    TerminalTabClose(usize),
    TerminalTabCloseOthers(usize),
    EditorCopy,
    EditorCut,
    EditorPaste,
    EditorSelectAll,
    EditorUndo,
    EditorRedo,
    EditorFind,
    EditorToggleDiff,
    EditorToggleWrap,
    TabPin(usize),
    TabClose(usize),
    TabCloseOthers(usize),
    TabCloseLeft(usize),
    TabCloseRight(usize),
    TabCloseAll,
    TabCopyPath(usize),
    TabCopyFullPath(usize),
    PreviewCopy,
    PreviewCut,
    PreviewPaste,
    PreviewSelectAll,
    PreviewBack,
    PreviewForward,
    PreviewReload,
    PreviewToggleInspect,
    PreviewCopyUrl,
    PreviewOpenExternal,
    PreviewClearSiteData,
    PreviewSendToAgent,
    PreviewTabDuplicate(usize),
    PreviewTabReload(usize),
    PreviewTabClose(usize),
    PreviewTabCloseOthers(usize),
    PreviewTabOpenExternal(usize),
    ExplorerNewFile(String),
    ExplorerNewFolder(String),
    ExplorerCut { rel_path: String, is_dir: bool },
    ExplorerCopy { rel_path: String, is_dir: bool },
    ExplorerPaste(String),
    ExplorerDuplicate(String),
    ExplorerRename { rel_path: String, is_dir: bool },
    ExplorerDelete { rel_path: String, is_dir: bool },
    ExplorerCopyRelPath(String),
    ExplorerCopyAbsPath(String),
    ExplorerToggleMine(String),
    ExplorerReveal(String),
    ExplorerCopyRootPath,
    ExplorerRefresh,
    TimelineView { terminal_id: String, seq: u64 },
    TimelineOpenEditor { terminal_id: String, seq: u64 },
    TimelineRestore { terminal_id: String, seq: u64 },
    TimelineFork { terminal_id: String, seq: u64 },
}

#[derive(Clone, Debug)]
pub(crate) struct ContextMenuItem {
    pub(crate) label: String,
    pub(crate) shortcut: Option<&'static str>,
    pub(crate) disabled: bool,
    pub(crate) separator_before: bool,
    pub(crate) action: ContextAction,
}

#[derive(Clone, Debug)]
pub(crate) struct ContextMenuState {
    pub(crate) x: f32,
    pub(crate) y: f32,
    pub(crate) items: Vec<ContextMenuItem>,
}

fn item(
    label: impl Into<String>,
    shortcut: Option<&'static str>,
    disabled: bool,
    separator_before: bool,
    action: ContextAction,
) -> ContextMenuItem {
    ContextMenuItem {
        label: label.into(),
        shortcut,
        disabled,
        separator_before,
        action,
    }
}

pub(crate) fn terminal_context_menu(
    has_selection: bool,
    is_agent: bool,
    thinking_visible: bool,
    x: f32,
    y: f32,
) -> ContextMenuState {
    let mac = cfg!(target_os = "macos");
    let mut items = vec![
        item(
            "Copy",
            Some(if mac { "Cmd+C" } else { "Ctrl+Shift+C" }),
            !has_selection,
            false,
            ContextAction::TerminalCopy,
        ),
        item(
            "Paste",
            Some(if mac { "Cmd+V" } else { "Ctrl+Shift+V" }),
            false,
            false,
            ContextAction::TerminalPaste,
        ),
        item(
            "Select All",
            Some(if mac { "Cmd+A" } else { "Ctrl+Shift+A" }),
            false,
            false,
            ContextAction::TerminalSelectAll,
        ),
        item(
            "Find in Terminal",
            Some(if mac { "Cmd+F" } else { "Ctrl+Shift+F" }),
            false,
            is_agent,
            ContextAction::TerminalFind,
        ),
    ];
    if is_agent {
        items.push(item(
            if thinking_visible {
                "Hide Thinking"
            } else {
                "Show Thinking"
            },
            Some(if mac { "Cmd+Shift+H" } else { "Ctrl+Shift+H" }),
            false,
            false,
            ContextAction::TerminalToggleThinking,
        ));
    }
    ContextMenuState { x, y, items }
}

pub(crate) fn terminal_tab_context_menu(
    idx: usize,
    is_agent: bool,
    visible_tab_count: usize,
    x: f32,
    y: f32,
) -> ContextMenuState {
    ContextMenuState {
        x,
        y,
        items: vec![
            item(
                if is_agent {
                    "Rename Session"
                } else {
                    "Rename Tab"
                },
                None,
                false,
                false,
                ContextAction::TerminalTabRename(idx),
            ),
            item(
                "Close Tab",
                None,
                false,
                true,
                ContextAction::TerminalTabClose(idx),
            ),
            item(
                "Close Other Tabs",
                None,
                visible_tab_count <= 1,
                false,
                ContextAction::TerminalTabCloseOthers(idx),
            ),
        ],
    }
}

pub(crate) fn editor_code_context_menu(
    has_selection: bool,
    word_wrap: bool,
    diff_on: bool,
    x: f32,
    y: f32,
) -> ContextMenuState {
    let mac = cfg!(target_os = "macos");
    ContextMenuState {
        x,
        y,
        items: vec![
            item(
                "Undo",
                Some(if mac { "Cmd+Z" } else { "Ctrl+Z" }),
                false,
                false,
                ContextAction::EditorUndo,
            ),
            item(
                "Redo",
                Some(if mac { "Cmd+Shift+Z" } else { "Ctrl+Shift+Z" }),
                false,
                false,
                ContextAction::EditorRedo,
            ),
            item(
                "Cut",
                Some(if mac { "Cmd+X" } else { "Ctrl+X" }),
                !has_selection,
                true,
                ContextAction::EditorCut,
            ),
            item(
                "Copy",
                Some(if mac { "Cmd+C" } else { "Ctrl+C" }),
                !has_selection,
                false,
                ContextAction::EditorCopy,
            ),
            item(
                "Paste",
                Some(if mac { "Cmd+V" } else { "Ctrl+V" }),
                false,
                false,
                ContextAction::EditorPaste,
            ),
            item(
                "Select All",
                Some(if mac { "Cmd+A" } else { "Ctrl+A" }),
                false,
                false,
                ContextAction::EditorSelectAll,
            ),
            item(
                "Find in File",
                Some(if mac { "Cmd+F" } else { "Ctrl+F" }),
                false,
                true,
                ContextAction::EditorFind,
            ),
            item(
                if diff_on { "Hide Diff" } else { "Show Diff" },
                None,
                false,
                false,
                ContextAction::EditorToggleDiff,
            ),
            item(
                if word_wrap {
                    "Disable Word Wrap"
                } else {
                    "Enable Word Wrap"
                },
                None,
                false,
                false,
                ContextAction::EditorToggleWrap,
            ),
        ],
    }
}

pub(crate) fn editor_tab_context_menu(
    idx: usize,
    is_preview: bool,
    tab_count: usize,
    x: f32,
    y: f32,
) -> ContextMenuState {
    let mut items = Vec::new();
    if is_preview {
        items.push(item(
            "Pin Tab",
            None,
            false,
            false,
            ContextAction::TabPin(idx),
        ));
    }
    items.push(item(
        "Close",
        None,
        false,
        false,
        ContextAction::TabClose(idx),
    ));
    items.push(item(
        "Close Others",
        None,
        tab_count <= 1,
        false,
        ContextAction::TabCloseOthers(idx),
    ));
    items.push(item(
        "Close to the Left",
        None,
        idx == 0,
        false,
        ContextAction::TabCloseLeft(idx),
    ));
    items.push(item(
        "Close to the Right",
        None,
        idx + 1 >= tab_count,
        false,
        ContextAction::TabCloseRight(idx),
    ));
    items.push(item(
        "Close All",
        None,
        tab_count == 0,
        false,
        ContextAction::TabCloseAll,
    ));
    items.push(item(
        "Copy Relative Path",
        None,
        false,
        true,
        ContextAction::TabCopyPath(idx),
    ));
    items.push(item(
        "Copy Path",
        None,
        false,
        false,
        ContextAction::TabCopyFullPath(idx),
    ));
    ContextMenuState { x, y, items }
}

pub(crate) fn preview_context_menu(
    can_back: bool,
    can_forward: bool,
    inspect: bool,
    x: f32,
    y: f32,
) -> ContextMenuState {
    let mac = cfg!(target_os = "macos");
    ContextMenuState {
        x,
        y,
        items: vec![
            item(
                "Cut",
                Some(if mac { "Cmd+X" } else { "Ctrl+X" }),
                false,
                false,
                ContextAction::PreviewCut,
            ),
            item(
                "Copy",
                Some(if mac { "Cmd+C" } else { "Ctrl+C" }),
                false,
                false,
                ContextAction::PreviewCopy,
            ),
            item(
                "Paste",
                Some(if mac { "Cmd+V" } else { "Ctrl+V" }),
                false,
                false,
                ContextAction::PreviewPaste,
            ),
            item(
                "Select All",
                Some(if mac { "Cmd+A" } else { "Ctrl+A" }),
                false,
                false,
                ContextAction::PreviewSelectAll,
            ),
            item("Back", None, !can_back, true, ContextAction::PreviewBack),
            item(
                "Forward",
                None,
                !can_forward,
                false,
                ContextAction::PreviewForward,
            ),
            item("Reload", None, false, false, ContextAction::PreviewReload),
            item(
                if inspect {
                    "Stop Inspecting"
                } else {
                    "Inspect Element"
                },
                None,
                false,
                true,
                ContextAction::PreviewToggleInspect,
            ),
            item(
                "Copy URL",
                None,
                false,
                false,
                ContextAction::PreviewCopyUrl,
            ),
            item(
                "Open in External Browser",
                None,
                false,
                false,
                ContextAction::PreviewOpenExternal,
            ),
            item(
                "Send to Agent",
                None,
                false,
                true,
                ContextAction::PreviewSendToAgent,
            ),
            item(
                "Clear Site Data",
                None,
                false,
                true,
                ContextAction::PreviewClearSiteData,
            ),
        ],
    }
}

pub(crate) fn preview_tab_context_menu(
    idx: usize,
    visible_tab_count: usize,
    x: f32,
    y: f32,
) -> ContextMenuState {
    ContextMenuState {
        x,
        y,
        items: vec![
            item(
                "Duplicate",
                None,
                false,
                false,
                ContextAction::PreviewTabDuplicate(idx),
            ),
            item(
                "Reload",
                None,
                false,
                false,
                ContextAction::PreviewTabReload(idx),
            ),
            item(
                "Open in External Browser",
                None,
                false,
                false,
                ContextAction::PreviewTabOpenExternal(idx),
            ),
            item(
                "Close",
                None,
                false,
                true,
                ContextAction::PreviewTabClose(idx),
            ),
            item(
                "Close Others",
                None,
                visible_tab_count <= 1,
                false,
                ContextAction::PreviewTabCloseOthers(idx),
            ),
        ],
    }
}

pub(crate) fn explorer_entry_context_menu(
    rel_path: &str,
    is_dir: bool,
    is_mine: bool,
    can_paste: bool,
    x: f32,
    y: f32,
) -> ContextMenuState {
    let dest_dir = if is_dir {
        rel_path.to_string()
    } else {
        parent_dir_of(rel_path).to_string()
    };
    let rel = rel_path.to_string();
    ContextMenuState {
        x,
        y,
        items: vec![
            item(
                "New File…",
                None,
                false,
                false,
                ContextAction::ExplorerNewFile(dest_dir.clone()),
            ),
            item(
                "New Folder…",
                None,
                false,
                false,
                ContextAction::ExplorerNewFolder(dest_dir.clone()),
            ),
            item(
                "Cut",
                None,
                false,
                true,
                ContextAction::ExplorerCut {
                    rel_path: rel.clone(),
                    is_dir,
                },
            ),
            item(
                "Copy",
                None,
                false,
                false,
                ContextAction::ExplorerCopy {
                    rel_path: rel.clone(),
                    is_dir,
                },
            ),
            item(
                "Paste",
                None,
                !can_paste,
                false,
                ContextAction::ExplorerPaste(dest_dir),
            ),
            item(
                "Duplicate",
                None,
                false,
                false,
                ContextAction::ExplorerDuplicate(rel.clone()),
            ),
            item(
                "Rename",
                None,
                false,
                true,
                ContextAction::ExplorerRename {
                    rel_path: rel.clone(),
                    is_dir,
                },
            ),
            item(
                "Delete…",
                None,
                false,
                false,
                ContextAction::ExplorerDelete {
                    rel_path: rel.clone(),
                    is_dir,
                },
            ),
            item(
                "Copy Relative Path",
                None,
                false,
                true,
                ContextAction::ExplorerCopyRelPath(rel.clone()),
            ),
            item(
                "Copy Path",
                None,
                false,
                false,
                ContextAction::ExplorerCopyAbsPath(rel.clone()),
            ),
            item(
                if is_mine {
                    "Unmark Mine"
                } else {
                    "Mark as Mine"
                },
                None,
                false,
                false,
                ContextAction::ExplorerToggleMine(rel.clone()),
            ),
            item(
                if cfg!(target_os = "macos") {
                    "Reveal in Finder"
                } else if cfg!(target_os = "windows") {
                    "Reveal in File Explorer"
                } else {
                    "Reveal in File Manager"
                },
                None,
                false,
                false,
                ContextAction::ExplorerReveal(rel),
            ),
        ],
    }
}

pub(crate) fn explorer_root_context_menu(can_paste: bool, x: f32, y: f32) -> ContextMenuState {
    ContextMenuState {
        x,
        y,
        items: vec![
            item(
                "New File…",
                None,
                false,
                false,
                ContextAction::ExplorerNewFile(String::new()),
            ),
            item(
                "New Folder…",
                None,
                false,
                false,
                ContextAction::ExplorerNewFolder(String::new()),
            ),
            item(
                "Paste",
                None,
                !can_paste,
                false,
                ContextAction::ExplorerPaste(String::new()),
            ),
            item(
                "Copy Path",
                None,
                false,
                true,
                ContextAction::ExplorerCopyRootPath,
            ),
            item(
                "Refresh",
                None,
                false,
                false,
                ContextAction::ExplorerRefresh,
            ),
        ],
    }
}

fn is_destructive_action(action: &ContextAction) -> bool {
    matches!(
        action,
        ContextAction::ExplorerDelete { .. } | ContextAction::PreviewClearSiteData
    )
}

pub(crate) fn context_menu_overlay(
    menu: &ContextMenuState,
    window_span: [f32; 2],
    p: SeltPalette,
) -> El {
    let width = 212.0;
    let sep_count = menu.items.iter().filter(|i| i.separator_before).count();
    let est_height = 12.0 + menu.items.len() as f32 * 28.0 + sep_count as f32 * 7.0;
    let left = menu.x.clamp(8.0, (window_span[0] - width - 8.0).max(8.0));
    let top = menu
        .y
        .clamp(8.0, (window_span[1] - est_height - 8.0).max(8.0));

    let label_style = TextStyle::new(12.0, 400.0);
    let shortcut_style = TextStyle::new(10.5, 400.0).mono();
    let mut card = col()
        .key("context-menu")
        .role("menu")
        .label("Context menu")
        .absolute(left, top)
        .w(width)
        .padding(4.0)
        .gap(1.0)
        .radius(radius::MD)
        .continuous_corners()
        .clip_rounded(radius::MD)
        .fill(p.bg_panel)
        .border(1.0, p.border.alpha(0.7));

    for (idx, entry) in menu.items.iter().enumerate() {
        if entry.separator_before {
            card = card.child(
                el().key(format!("context-menu-sep-{idx}"))
                    .w_full()
                    .h(1.0)
                    .my(3.0)
                    .fill(p.border.alpha(0.45)),
            );
        }
        let action = entry.action.clone();
        let destructive = is_destructive_action(&action);
        let mut btn = row()
            .key(format!("context-menu-item-{idx}"))
            .role("menuitem")
            .label(entry.label.clone())
            .disabled(entry.disabled)
            .focusable(!entry.disabled)
            .w_full()
            .h(27.0)
            .px(space::S2)
            .center_y()
            .justify_between()
            .radius(radius::SM)
            .fill(Color::TRANSPARENT);
        if !entry.disabled {
            let hover_fill = if destructive {
                p.red.alpha(0.12)
            } else {
                p.bg_hover
            };
            btn = btn.cursor(Cursor::Pointer).hover(hover_fill).on_press(
                move |s: &mut AppState, tx: &mut Tx| {
                    s.context_menu = None;
                    execute_context_action(s, action.clone(), tx);
                },
            );
        }
        let label_color = if entry.disabled {
            p.text_dim.alpha(0.55)
        } else if destructive {
            p.red
        } else {
            p.text
        };
        btn = btn.child(
            text(entry.label.clone())
                .font(label_style)
                .color(label_color)
                .min_w(0.0)
                .truncate()
                .a11y_hidden(),
        );
        if let Some(sc) = entry.shortcut {
            btn = btn.child(
                text(sc)
                    .font(shortcut_style)
                    .color(p.text_dim.alpha(0.75))
                    .shrink_by(0.0)
                    .a11y_hidden(),
            );
        }
        card = card.child(btn);
    }

    el().key("context-menu-backdrop")
        .absolute(0.0, 0.0)
        .w_full()
        .h_full()
        .fill(Color::TRANSPARENT)
        .on_press(|s: &mut AppState| s.context_menu = None)
        .on_secondary_press(|s: &mut AppState, _, _| s.context_menu = None)
        .child(card)
}

pub(crate) fn execute_context_action(state: &mut AppState, action: ContextAction, tx: &mut Tx) {
    match action {
        ContextAction::TerminalCopy => {
            if let Some(sel) = state.terminals.selected_text() {
                tx.copy(sel);
            } else {
                state.terminals.request_agent_copy();
            }
        }
        ContextAction::TerminalPaste => {
            tx.read_clipboard(|s: &mut AppState, content, tx| {
                let is_agent = s.terminals.active_tab().is_some_and(|t| {
                    matches!(t.kind, selt_terminal::state::TerminalTabKind::Agent { .. })
                });
                if is_agent && let Some(img) = content.image() {
                    crate::terminal_images::stage_clipboard_image(s, img.png());
                    return;
                }
                let txt = content.text();
                if !txt.is_empty() {
                    s.terminals.send_paste(txt);
                    crate::sync_external_inbox_wake(s, tx);
                }
            });
        }
        ContextAction::TerminalSelectAll => {
            state.active_pane = ActivePane::Terminal;
            state.terminals.select_all();
        }
        ContextAction::TerminalFind => {
            state.show_terminal = true;
            state.terminals.open_find();
            tx.focus("terminal-find-input", false);
        }
        ContextAction::TerminalToggleThinking => {
            state.run_command("toggle-thinking", tx);
        }
        ContextAction::TerminalTabRename(idx) => {
            state.begin_terminal_tab_rename(idx, tx);
        }
        ContextAction::TerminalTabClose(idx) => {
            state.close_terminal_tab_by_index(idx);
            state.focus_terminal_if_visible(tx);
        }
        ContextAction::TerminalTabCloseOthers(idx) => {
            if let Some(target_proj) = state.terminals.tabs.get(idx).map(|t| t.project_key.clone())
            {
                let to_close: Vec<usize> = state
                    .terminals
                    .tabs
                    .iter()
                    .enumerate()
                    .filter(|&(i, t)| i != idx && t.project_key == target_proj)
                    .map(|(i, _)| i)
                    .rev()
                    .collect();
                for i in to_close {
                    state.close_terminal_tab_by_index(i);
                }
                state.focus_terminal_if_visible(tx);
            }
        }
        ContextAction::EditorCopy => state.apply_code_editor_action("copy", tx),
        ContextAction::EditorCut => state.apply_code_editor_action("cut", tx),
        ContextAction::EditorPaste => state.apply_code_editor_action("paste", tx),
        ContextAction::EditorSelectAll => state.apply_code_editor_action("select-all", tx),
        ContextAction::EditorUndo => state.apply_code_editor_action("undo", tx),
        ContextAction::EditorRedo => state.apply_code_editor_action("redo", tx),
        ContextAction::EditorFind => {
            state.active_pane = ActivePane::Editor;
            state.editor.open_find();
            tx.focus("editor-find-input", false);
        }
        ContextAction::EditorToggleDiff => state.editor.toggle_diff(),
        ContextAction::EditorToggleWrap => state.update_prefs(|p| p.word_wrap = !p.word_wrap),
        ContextAction::TabPin(idx) => state.editor.pin_tab(idx),
        ContextAction::TabClose(idx) => state.close_editor_tab(idx),
        ContextAction::TabCloseOthers(idx) => state.close_other_editor_tabs(idx),
        ContextAction::TabCloseLeft(idx) => state.request_close_tabs_left(idx),
        ContextAction::TabCloseRight(idx) => state.request_close_tabs_right(idx),
        ContextAction::TabCloseAll => state.request_close_all_tabs(),
        ContextAction::TabCopyPath(idx) => {
            if let Some(tab) = state.editor.tabs.get(idx) {
                tx.copy(tab.rel_path.clone());
            }
        }
        ContextAction::TabCopyFullPath(idx) => {
            if let Some(tab) = state.editor.tabs.get(idx) {
                if std::path::Path::new(&tab.rel_path).is_absolute() {
                    tx.copy(tab.rel_path.clone());
                } else if let Some(root) = state.active_root() {
                    tx.copy(root.join(&tab.rel_path).to_string_lossy().to_string());
                }
            }
        }
        ContextAction::PreviewCopy => state.send_preview_edit_action(PreviewEditAction::Copy),
        ContextAction::PreviewCut => state.send_preview_edit_action(PreviewEditAction::Cut),
        ContextAction::PreviewPaste => state.send_preview_edit_action(PreviewEditAction::Paste),
        ContextAction::PreviewSelectAll => {
            state.send_preview_edit_action(PreviewEditAction::SelectAll);
        }
        ContextAction::PreviewBack => {
            if state.guard_preview_busy() {
                return;
            }
            if let Some(id) = state.active_preview_id()
                && let Err(err) = state.previews.back(&id)
            {
                state.push_toast(crate::notifications::ToastTone::Error, err);
            }
        }
        ContextAction::PreviewForward => {
            if state.guard_preview_busy() {
                return;
            }
            if let Some(id) = state.active_preview_id()
                && let Err(err) = state.previews.forward(&id)
            {
                state.push_toast(crate::notifications::ToastTone::Error, err);
            }
        }
        ContextAction::PreviewReload => {
            if state.guard_preview_busy() {
                return;
            }
            if let Some(id) = state.active_preview_id()
                && let Err(err) = state.previews.reload(&id)
            {
                state.push_toast(crate::notifications::ToastTone::Error, err);
            }
        }
        ContextAction::PreviewToggleInspect => {
            if state.guard_preview_busy() {
                return;
            }
            if let Some((id, next)) = state
                .previews
                .active_session()
                .map(|p| (p.state.preview_id.clone(), !p.state.inspect))
                && let Err(err) = state.previews.set_inspect(&id, next)
            {
                state.push_toast(crate::notifications::ToastTone::Error, err);
            }
        }
        ContextAction::PreviewCopyUrl => {
            if let Some(url) = state.previews.active_session().map(|p| p.state.url.clone()) {
                tx.copy(url);
            }
        }
        ContextAction::PreviewOpenExternal => {
            if let Some(url) = state.previews.active_session().map(|p| p.state.url.clone())
                && url != "about:blank"
                && tx.open_url(&url).is_err()
            {
                state.push_toast(
                    crate::notifications::ToastTone::Error,
                    format!("Could not open {url} in external browser"),
                );
            }
        }
        ContextAction::PreviewClearSiteData => {
            if state.guard_preview_busy() {
                return;
            }
            state.preview_confirm_clear_site = None;
            crate::hooks::clear_active_preview_site(state);
        }
        ContextAction::PreviewSendToAgent => {
            if state.guard_preview_busy() {
                return;
            }
            let (id, has_picked, has_errors) = match state.previews.active_session() {
                Some(sess) => (
                    sess.state.preview_id.clone(),
                    sess.picked.is_some(),
                    !sess.errors.is_empty(),
                ),
                None => return,
            };
            if has_picked {
                state.send_preview_selection_to_terminal();
            } else if has_errors {
                state.send_preview_errors_to_terminal();
            } else if let Err(err) = state.previews.set_inspect(&id, true) {
                state.push_toast(crate::notifications::ToastTone::Error, err);
            }
        }
        ContextAction::PreviewTabDuplicate(idx) => {
            if let Some(url) = state
                .previews
                .sessions()
                .get(idx)
                .map(|s| s.state.url.clone())
            {
                let target = if url.is_empty() || url == "about:blank" {
                    "http://localhost:3000"
                } else {
                    url.as_str()
                };
                state.open_new_preview_tab(target);
                state.previews.sync_tab_visibility(
                    state.right_pane == crate::app::RightPane::Preview
                        && !state.terminal_fullscreen,
                );
            }
        }
        ContextAction::PreviewTabReload(idx) => {
            if state.guard_preview_busy() {
                return;
            }
            if let Some(id) = state
                .previews
                .sessions()
                .get(idx)
                .map(|s| s.state.preview_id.clone())
                && let Err(err) = state.previews.reload(&id)
            {
                state.push_toast(crate::notifications::ToastTone::Error, err);
            }
        }
        ContextAction::PreviewTabClose(idx) => {
            crate::hooks::close_preview_tab_at(state, idx, tx);
        }
        ContextAction::PreviewTabCloseOthers(idx) => {
            if state.guard_preview_busy() {
                return;
            }
            let to_close: Vec<usize> = state
                .previews
                .visible_session_indices()
                .into_iter()
                .filter(|&i| i != idx)
                .rev()
                .collect();
            for i in to_close {
                crate::hooks::close_preview_tab_at(state, i, tx);
            }
        }
        ContextAction::PreviewTabOpenExternal(idx) => {
            if let Some(url) = state
                .previews
                .sessions()
                .get(idx)
                .map(|s| s.state.url.clone())
                && url != "about:blank"
                && tx.open_url(&url).is_err()
            {
                state.push_toast(
                    crate::notifications::ToastTone::Error,
                    format!("Could not open {url} in external browser"),
                );
            }
        }
        ContextAction::ExplorerNewFile(dir) => {
            state.start_new_entry_in(NewEntryKind::File, Some(&dir), tx);
        }
        ContextAction::ExplorerNewFolder(dir) => {
            state.start_new_entry_in(NewEntryKind::Folder, Some(&dir), tx);
        }
        ContextAction::ExplorerCut { rel_path, is_dir } => {
            state.explorer_copy_entry(&rel_path, is_dir, true);
        }
        ContextAction::ExplorerCopy { rel_path, is_dir } => {
            state.explorer_copy_entry(&rel_path, is_dir, false);
        }
        ContextAction::ExplorerPaste(dir) => state.explorer_paste_into(&dir),
        ContextAction::ExplorerDuplicate(rel_path) => state.explorer_duplicate_entry(&rel_path),
        ContextAction::ExplorerRename { rel_path, is_dir } => {
            state.start_rename_entry(&rel_path, is_dir, tx);
        }
        ContextAction::ExplorerDelete { rel_path, is_dir } => {
            state.request_delete_entry(&rel_path, is_dir, tx);
        }
        ContextAction::ExplorerCopyRelPath(rel_path) => tx.copy(rel_path),
        ContextAction::ExplorerCopyAbsPath(rel_path) => {
            if let Some(root) = state.active_root() {
                tx.copy(root.join(rel_path).to_string_lossy().into_owned());
            }
        }
        ContextAction::ExplorerToggleMine(rel_path) => state.explorer_toggle_mine(&rel_path),
        ContextAction::ExplorerReveal(rel_path) => state.explorer_reveal_in_os(&rel_path),
        ContextAction::ExplorerCopyRootPath => {
            if let Some(root) = state.active_root() {
                tx.copy(root.to_string_lossy().into_owned());
            }
        }
        ContextAction::ExplorerRefresh => state.refresh_tree(),
        ContextAction::TimelineView { terminal_id, seq } => {
            state.open_timeline_snapshot(&terminal_id, seq);
        }
        ContextAction::TimelineOpenEditor { terminal_id, seq } => {
            state.open_snapshot_in_editor_tab(&terminal_id, seq);
        }
        ContextAction::TimelineRestore { terminal_id, seq } => {
            state.restore_timeline_moment(&terminal_id, seq);
        }
        ContextAction::TimelineFork { terminal_id, seq } => {
            state.fork_worldline_at_timeline_dot(&terminal_id, seq);
        }
    }
}
