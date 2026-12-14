//! Floating right-click context menus across Terminal, Editor, Tabs, and Web Preview.

use rune::tok::{TextStyle, radius, space};
use rune::{Color, El, Tx, col, el, row, text};
use selt_editor::kit::SeltPalette;
use selt_shared::web_preview::PreviewEditAction;

use crate::app::{ActivePane, AppState};

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum ContextAction {
    TerminalCopy,
    TerminalPaste,
    TerminalSelectAll,
    TerminalClear,
    TerminalFind,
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
    TabCopyPath(usize),
    PreviewCopy,
    PreviewCut,
    PreviewPaste,
    PreviewSelectAll,
    PreviewBack,
    PreviewForward,
    PreviewReload,
    PreviewToggleInspect,
    PreviewCopyUrl,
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

pub(crate) fn terminal_context_menu(has_selection: bool, x: f32, y: f32) -> ContextMenuState {
    ContextMenuState {
        x,
        y,
        items: vec![
            item(
                "Copy",
                Some("Cmd+C"),
                !has_selection,
                false,
                ContextAction::TerminalCopy,
            ),
            item(
                "Paste",
                Some("Cmd+V"),
                false,
                false,
                ContextAction::TerminalPaste,
            ),
            item(
                "Select All",
                Some("Cmd+A"),
                false,
                false,
                ContextAction::TerminalSelectAll,
            ),
            item(
                "Find in Terminal",
                Some("Cmd+F"),
                false,
                true,
                ContextAction::TerminalFind,
            ),
            item("Clear", None, false, false, ContextAction::TerminalClear),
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
    ContextMenuState {
        x,
        y,
        items: vec![
            item(
                "Undo",
                Some("Cmd+Z"),
                false,
                false,
                ContextAction::EditorUndo,
            ),
            item(
                "Redo",
                Some("Cmd+Shift+Z"),
                false,
                false,
                ContextAction::EditorRedo,
            ),
            item(
                "Cut",
                Some("Cmd+X"),
                !has_selection,
                true,
                ContextAction::EditorCut,
            ),
            item(
                "Copy",
                Some("Cmd+C"),
                !has_selection,
                false,
                ContextAction::EditorCopy,
            ),
            item(
                "Paste",
                Some("Cmd+V"),
                false,
                false,
                ContextAction::EditorPaste,
            ),
            item(
                "Select All",
                Some("Cmd+A"),
                false,
                false,
                ContextAction::EditorSelectAll,
            ),
            item(
                "Find in File",
                Some("Cmd+F"),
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
        "Copy Relative Path",
        None,
        false,
        true,
        ContextAction::TabCopyPath(idx),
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
    ContextMenuState {
        x,
        y,
        items: vec![
            item(
                "Cut",
                Some("Cmd+X"),
                false,
                false,
                ContextAction::PreviewCut,
            ),
            item(
                "Copy",
                Some("Cmd+C"),
                false,
                false,
                ContextAction::PreviewCopy,
            ),
            item(
                "Paste",
                Some("Cmd+V"),
                false,
                false,
                ContextAction::PreviewPaste,
            ),
            item(
                "Select All",
                Some("Cmd+A"),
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
        ],
    }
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

    let label_style = TextStyle::new(12.0, 500.0);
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
        .fill(p.bg_panel)
        .border(1.0, p.border);

    for (idx, entry) in menu.items.iter().enumerate() {
        if entry.separator_before {
            card = card.child(el().w_full().h(1.0).my(3.0).fill(p.border));
        }
        let action = entry.action.clone();
        let mut btn = row()
            .key(format!("context-menu-item-{idx}"))
            .role("menuitem")
            .label(entry.label.clone())
            .focusable(!entry.disabled)
            .w_full()
            .h(27.0)
            .px(space::S2)
            .center_y()
            .justify_between()
            .radius(radius::SM)
            .fill(Color::TRANSPARENT);
        if !entry.disabled {
            btn = btn
                .hover(p.bg_hover)
                .on_press(move |s: &mut AppState, tx: &mut Tx| {
                    s.context_menu = None;
                    execute_context_action(s, action.clone(), tx);
                });
        }
        btn = btn.child(
            text(entry.label.clone())
                .font(label_style)
                .color(if entry.disabled { p.text_dim } else { p.text })
                .a11y_hidden(),
        );
        if let Some(sc) = entry.shortcut {
            btn = btn.child(
                text(sc)
                    .font(shortcut_style)
                    .color(p.text_dim)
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
            }
        }
        ContextAction::TerminalPaste => {
            tx.read_clipboard(|s: &mut AppState, content, _| {
                let txt = content.text();
                if !txt.is_empty() {
                    s.terminals.send_paste(txt);
                }
            });
        }
        ContextAction::TerminalSelectAll => {
            state.active_pane = ActivePane::Terminal;
            state.terminals.select_all();
        }
        ContextAction::TerminalClear => {
            state.terminals.clear_active_screen();
        }
        ContextAction::TerminalFind => {
            state.show_terminal = true;
            state.terminals.find_open = true;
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
        ContextAction::EditorToggleWrap => state.editor.word_wrap = !state.editor.word_wrap,
        ContextAction::TabPin(idx) => state.editor.pin_tab(idx),
        ContextAction::TabClose(idx) => state.close_editor_tab(idx),
        ContextAction::TabCloseOthers(idx) => state.close_other_editor_tabs(idx),
        ContextAction::TabCopyPath(idx) => {
            if let Some(tab) = state.editor.tabs.get(idx) {
                tx.copy(tab.rel_path.clone());
            }
        }
        ContextAction::PreviewCopy => state.send_preview_edit_action(PreviewEditAction::Copy),
        ContextAction::PreviewCut => state.send_preview_edit_action(PreviewEditAction::Cut),
        ContextAction::PreviewPaste => state.send_preview_edit_action(PreviewEditAction::Paste),
        ContextAction::PreviewSelectAll => {
            state.send_preview_edit_action(PreviewEditAction::SelectAll);
        }
        ContextAction::PreviewBack => {
            if let Some(id) = state.active_preview_id()
                && let Err(err) = state.previews.back(&id)
            {
                state.status_message = Some(err);
            }
        }
        ContextAction::PreviewForward => {
            if let Some(id) = state.active_preview_id()
                && let Err(err) = state.previews.forward(&id)
            {
                state.status_message = Some(err);
            }
        }
        ContextAction::PreviewReload => {
            if let Some(id) = state.active_preview_id()
                && let Err(err) = state.previews.reload(&id)
            {
                state.status_message = Some(err);
            }
        }
        ContextAction::PreviewToggleInspect => {
            if let Some((id, next)) = state
                .previews
                .active_session()
                .map(|p| (p.state.preview_id.clone(), !p.state.inspect))
                && let Err(err) = state.previews.set_inspect(&id, next)
            {
                state.status_message = Some(err);
            }
        }
        ContextAction::PreviewCopyUrl => {
            if let Some(url) = state.previews.active_session().map(|p| p.state.url.clone()) {
                tx.copy(url);
            }
        }
    }
}
