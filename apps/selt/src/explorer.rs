//! Projects rail card (`#project-bar`) and Files explorer card (`#explorer`)
//! following Selt `v0.1.80` Mineral Precision styling.

use std::collections::HashSet;
use std::rc::Rc;

use rune::tok::{TextStyle, type_};
use rune::{
    Align, Color, El, FileDialogOptions, Key, ScrollSpec, TextEdit, Tx, col, el, icon, row, text,
    text_input,
};
use rune_kit_core::{file_icon, glyphs};
use selt_runtime::workspace::{ProjectEntry, TreeNode};

use crate::explorer_ops::{
    DeleteTarget, RenameTarget, file_kind_color, project_monogram, split_name_and_ext,
};
use crate::theme::SeltPalette;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NewEntryKind {
    File,
    Folder,
}

pub type ExplorerTxHook<S> = Rc<dyn Fn(&mut S, &mut Tx)>;
pub type ExplorerArgHook<S, A> = Rc<dyn Fn(&mut S, A, &mut Tx)>;
pub type ExplorerEntryMenuHook<S> = Rc<dyn Fn(&mut S, String, bool, bool, f32, f32, &mut Tx)>;
pub type ExplorerTreeMenuHook<S> = Rc<dyn Fn(&mut S, f32, f32, &mut Tx)>;
pub type ExplorerKeyHook<S> = Rc<dyn Fn(&mut S, &rune::KeyEvent, &mut Tx) -> bool>;

#[derive(Clone)]
pub struct ExplorerHooks<S: 'static> {
    pub on_open_folder_picked: ExplorerArgHook<S, std::path::PathBuf>,
    pub on_hide_explorer: ExplorerTxHook<S>,
    pub on_select_project: ExplorerArgHook<S, usize>,
    pub on_close_project: ExplorerArgHook<S, usize>,
    pub get_filter_mut: Rc<dyn Fn(&mut S) -> &mut TextEdit>,
    pub on_filter_change: ExplorerTxHook<S>,
    pub on_refresh_tree: ExplorerTxHook<S>,
    pub on_start_new_entry: ExplorerArgHook<S, NewEntryKind>,
    pub get_new_entry_mut: Rc<dyn Fn(&mut S) -> &mut TextEdit>,
    pub on_confirm_new_entry: ExplorerTxHook<S>,
    pub on_cancel_new_entry: ExplorerTxHook<S>,
    pub get_rename_mut: Rc<dyn Fn(&mut S) -> &mut TextEdit>,
    pub on_confirm_rename: ExplorerTxHook<S>,
    pub on_cancel_rename: ExplorerTxHook<S>,
    pub on_confirm_delete: ExplorerTxHook<S>,
    pub on_cancel_delete: ExplorerTxHook<S>,
    pub on_entry_context_menu: ExplorerEntryMenuHook<S>,
    pub on_tree_context_menu: ExplorerTreeMenuHook<S>,
    pub on_toggle_dir: ExplorerArgHook<S, String>,
    pub on_open_file: ExplorerArgHook<S, String>,
    pub on_tree_key: ExplorerKeyHook<S>,
}

pub struct ExplorerProps<'a> {
    pub projects: &'a [ProjectEntry],
    pub active_project: Option<usize>,
    pub active_file: Option<&'a str>,
    pub selected_rel: Option<&'a str>,
    pub expanded_dirs: &'a HashSet<String>,
    pub filter_edit: &'a TextEdit,
    pub new_entry_kind: Option<NewEntryKind>,
    pub new_entry_edit: &'a TextEdit,
    pub rename_target: Option<&'a RenameTarget>,
    pub rename_edit: &'a TextEdit,
    pub pending_delete: Option<&'a DeleteTarget>,
    pub cut_rel_path: Option<&'a str>,
    pub tree: &'a [TreeNode],
    pub attention_count: usize,
    pub working_count: usize,
}

fn header_icon_btn<S: 'static>(
    key: &'static str,
    label: &'static str,
    a11y_label: &'static str,
    p: SeltPalette,
    on_press: impl Fn(&mut S, &mut Tx) + 'static,
) -> El {
    el().key(key)
        .role("button")
        .label(a11y_label)
        .focusable(true)
        .size(24.0, 24.0)
        .center()
        .radius(6.0)
        .fill(Color::TRANSPARENT)
        .hover(p.bg_raised)
        .on_press(on_press)
        .child(
            text(label)
                .font(TextStyle::new(11.0, 500.0))
                .color(p.text_dim)
                .a11y_hidden(),
        )
}

#[allow(clippy::too_many_arguments)]
fn inline_entry_card<S: 'static>(
    box_key: Option<&'static str>,
    header: Option<String>,
    edit: &TextEdit,
    keys: [&'static str; 3],   // [input_key, cancel_key, confirm_key]
    labels: [&'static str; 4], // [input_label, placeholder, cancel_label, confirm_label]
    get_mut: Rc<dyn Fn(&mut S) -> &mut TextEdit>,
    on_confirm: ExplorerTxHook<S>,
    on_cancel: ExplorerTxHook<S>,
    p: SeltPalette,
) -> El {
    let [input_key, cancel_key, confirm_key] = keys;
    let [input_label, placeholder, cancel_label, confirm_label] = labels;
    let (on_confirm_submit, on_cancel_key) = (on_confirm.clone(), on_cancel.clone());
    let mut card = col()
        .w_full()
        .gap(4.0)
        .padding(6.0)
        .radius(7.0)
        .fill(p.bg_raised)
        .border(1.0, p.accent)
        .on_key_preview(move |s: &mut S, ev, tx| {
            if matches!(ev.key, Key::Escape) {
                on_cancel_key(s, tx);
                return true;
            }
            false
        });
    if let Some(key) = box_key {
        card = card.key(key);
    }
    if let Some(title) = header {
        card = card.child(
            text(title)
                .font(TextStyle::new(10.5, 500.0))
                .color(p.text_dim)
                .truncate(),
        );
    }
    card.child(
        text_input(edit, TextStyle::new(12.0, 400.0))
            .key(input_key)
            .label(input_label)
            .single_line()
            .align_y(Align::Center)
            .w_full()
            .h(24.0)
            .px(6.0)
            .fill(p.bg)
            .color(p.text)
            .placeholder(placeholder, p.text_dim)
            .on_edit(move |s: &mut S| get_mut(s))
            .on_submit(move |s: &mut S, tx: &mut Tx| on_confirm_submit(s, tx)),
    )
    .child(
        row()
            .w_full()
            .justify_end()
            .gap(4.0)
            .child(header_icon_btn(
                cancel_key,
                "✕",
                cancel_label,
                p,
                move |s: &mut S, tx: &mut Tx| on_cancel(s, tx),
            ))
            .child(header_icon_btn(
                confirm_key,
                "✓",
                confirm_label,
                p,
                move |s: &mut S, tx: &mut Tx| on_confirm(s, tx),
            )),
    )
}

pub fn project_rail<S: 'static>(
    props: &ExplorerProps<'_>,
    p: SeltPalette,
    hooks: &ExplorerHooks<S>,
) -> El {
    let mono_small = TextStyle::new(9.5, 500.0).mono();
    let mono_badge = TextStyle::new(9.5, 700.0).mono();

    let mut cards = col()
        .key("project-tabs")
        .w_full()
        .grow(1.0)
        .min_h(0.0)
        .gap(6.0)
        .scroll(ScrollSpec::default());

    if props.projects.is_empty() {
        cards = cards.child(
            col()
                .w_full()
                .padding(8.0)
                .gap(4.0)
                .radius(8.0)
                .fill(p.bg_raised)
                .border(1.0, p.border)
                .child(
                    text("No project")
                        .font(TextStyle::new(12.0, 500.0))
                        .color(p.text_dim),
                )
                .child(
                    text("Open a folder below")
                        .font(mono_small)
                        .color(p.text_dim),
                ),
        );
    } else {
        for (idx, proj) in props.projects.iter().enumerate() {
            let is_active = props.active_project == Some(idx);
            let on_select = hooks.on_select_project.clone();
            let on_close = hooks.on_close_project.clone();
            let working = if is_active { props.working_count } else { 0 };
            let attention = if is_active { props.attention_count } else { 0 };

            let card_bg = if is_active {
                p.accent.alpha(0.10)
            } else {
                Color::TRANSPARENT
            };
            let card_border = if is_active {
                p.accent.alpha(0.45)
            } else {
                p.border
            };

            let monogram = el()
                .size(22.0, 22.0)
                .center()
                .radius(6.0)
                .fill(p.bg_raised)
                .border(
                    1.0,
                    if is_active {
                        p.accent.alpha(0.45)
                    } else {
                        p.border
                    },
                )
                .child(
                    text(project_monogram(&proj.name))
                        .font(mono_badge)
                        .color(if is_active { p.accent } else { p.text_dim })
                        .a11y_hidden(),
                );

            let meta_col = col()
                .grow(1.0)
                .min_w(0.0)
                .gap(3.0)
                .child(
                    row()
                        .w_full()
                        .center_y()
                        .justify_between()
                        .gap(4.0)
                        .child(
                            text(proj.name.clone())
                                .font(TextStyle::new(12.0, 500.0))
                                .color(p.text)
                                .truncate()
                                .a11y_hidden(),
                        )
                        .child(
                            el().key(format!("close-project-{idx}"))
                                .role("button")
                                .label(format!("Close project {}", proj.name))
                                .focusable(true)
                                .size(16.0, 16.0)
                                .center()
                                .radius(4.0)
                                .hover(p.bg_hover)
                                .on_press(move |s: &mut S, tx: &mut Tx| on_close(s, idx, tx))
                                .child(
                                    text("×").font(type_::LABEL).color(p.text_dim).a11y_hidden(),
                                ),
                        ),
                )
                .child(
                    text(proj.root.to_string_lossy().to_string())
                        .font(mono_small)
                        .color(p.text_dim)
                        .truncate()
                        .a11y_hidden(),
                )
                .child(
                    col()
                        .gap(2.0)
                        .pt(2.0)
                        .child(
                            text(format!("{working} working"))
                                .font(mono_small)
                                .color(if working > 0 { p.accent } else { p.text_dim })
                                .a11y_hidden(),
                        )
                        .child(
                            text(format!("{attention} attention"))
                                .font(mono_small)
                                .color(if attention > 0 { p.yellow } else { p.text_dim })
                                .a11y_hidden(),
                        ),
                );

            cards = cards.child(
                row()
                    .key(format!("project-tab-{idx}"))
                    .role("button")
                    .label(format!("Project {}", proj.name))
                    .checked(is_active)
                    .focusable(true)
                    .w_full()
                    .padding(8.0)
                    .gap(8.0)
                    .items_start()
                    .radius(8.0)
                    .fill(card_bg)
                    .hover(p.bg_hover)
                    .border(1.0, card_border)
                    .on_press(move |s: &mut S, tx: &mut Tx| on_select(s, idx, tx))
                    .child(monogram)
                    .child(meta_col),
            );
        }
    }

    let on_picked = hooks.on_open_folder_picked.clone();
    let new_project_btn = row()
        .key("open-folder")
        .role("button")
        .label("New project")
        .focusable(true)
        .w_full()
        .h(30.0)
        .px(8.0)
        .center_y()
        .gap(6.0)
        .radius(8.0)
        .fill(Color::TRANSPARENT)
        .hover(p.bg_hover)
        .border(1.0, p.border)
        .on_press(move |_s: &mut S, tx: &mut Tx| {
            let cb = on_picked.clone();
            tx.open_folder(
                FileDialogOptions {
                    title: "Open project folder".into(),
                    ..Default::default()
                },
                move |state: &mut S, result, tx| {
                    if let Ok(Some(path)) = result {
                        cb(state, path, tx);
                    }
                },
            );
        })
        .child(
            text("+")
                .font(TextStyle::new(12.0, 600.0))
                .color(p.text_dim)
                .a11y_hidden(),
        )
        .child(
            text("New project")
                .font(TextStyle::new(11.5, 500.0))
                .color(p.text_dim)
                .a11y_hidden(),
        );

    col()
        .key("project-rail")
        .w(188.0)
        .h_full()
        .min_h(0.0)
        .padding(8.0)
        .gap(8.0)
        .radius(10.0)
        .fill(p.bg_panel)
        .border(1.0, p.border)
        .child(
            text("PROJECTS")
                .font(TextStyle::new(10.0, 600.0))
                .color(p.text_dim),
        )
        .child(cards)
        .child(new_project_btn)
}

pub fn files_panel<S: 'static>(
    props: &ExplorerProps<'_>,
    content_section: Option<El>,
    width: f32,
    p: SeltPalette,
    hooks: &ExplorerHooks<S>,
) -> El {
    let has_content = props.active_project.is_some() || !props.tree.is_empty();
    let on_hide = hooks.on_hide_explorer.clone();
    let on_new_file = hooks.on_start_new_entry.clone();
    let on_new_dir = hooks.on_start_new_entry.clone();
    let on_refresh = hooks.on_refresh_tree.clone();

    let mut header_actions = row().center_y().gap(2.0);
    if has_content {
        header_actions = header_actions
            .child(header_icon_btn(
                "explorer-new-file",
                "+F",
                "New file",
                p,
                move |s: &mut S, tx: &mut Tx| on_new_file(s, NewEntryKind::File, tx),
            ))
            .child(header_icon_btn(
                "explorer-new-dir",
                "+D",
                "New folder",
                p,
                move |s: &mut S, tx: &mut Tx| on_new_dir(s, NewEntryKind::Folder, tx),
            ))
            .child(header_icon_btn(
                "explorer-refresh",
                "↻",
                "Refresh explorer",
                p,
                move |s: &mut S, tx: &mut Tx| on_refresh(s, tx),
            ));
    }
    header_actions = header_actions.child(header_icon_btn(
        "files-collapse",
        "‹",
        "Collapse files",
        p,
        move |s: &mut S, tx: &mut Tx| on_hide(s, tx),
    ));

    let header = row()
        .w_full()
        .h(38.0)
        .pl(12.0)
        .pr(6.0)
        .center_y()
        .justify_between()
        .border_sides([0.0, 0.0, 1.0, 0.0], p.border)
        .child(
            text("FILES")
                .font(TextStyle::new(11.0, 600.0))
                .color(p.text_dim),
        )
        .child(header_actions);

    let mut panel = col()
        .key("files-panel")
        .w(width)
        .h_full()
        .min_h(0.0)
        .radius(10.0)
        .clip_rounded(10.0)
        .fill(p.bg_panel)
        .border(1.0, p.border)
        .child(header);

    if !has_content {
        let on_picked = hooks.on_open_folder_picked.clone();
        return panel.child(
            col().padding(8.0).child(
                row()
                    .key("explorer-empty-open")
                    .role("button")
                    .label("Open folder")
                    .focusable(true)
                    .w_full()
                    .h(32.0)
                    .px(10.0)
                    .center_y()
                    .radius(7.0)
                    .fill(p.bg_raised)
                    .hover(p.bg_hover)
                    .border(1.0, p.border)
                    .on_press(move |_s: &mut S, tx: &mut Tx| {
                        let cb = on_picked.clone();
                        tx.open_folder(
                            FileDialogOptions {
                                title: "Open project folder".into(),
                                ..Default::default()
                            },
                            move |state: &mut S, result, tx| {
                                if let Ok(Some(path)) = result {
                                    cb(state, path, tx);
                                }
                            },
                        );
                    })
                    .child(
                        text("Open folder…")
                            .font(TextStyle::new(12.0, 500.0))
                            .color(p.text)
                            .a11y_hidden(),
                    ),
            ),
        );
    }

    let get_filter_mut = hooks.get_filter_mut.clone();
    let on_filter_change = hooks.on_filter_change.clone();
    let mut body = col()
        .w_full()
        .grow(1.0)
        .min_h(0.0)
        .padding(8.0)
        .gap(6.0)
        .child(
            text_input(props.filter_edit, TextStyle::new(12.0, 400.0))
                .key("explorer-filter")
                .label("Filter files")
                .single_line()
                .align_y(Align::Center)
                .w_full()
                .h(28.0)
                .px(8.0)
                .radius(7.0)
                .fill(p.bg)
                .border(1.0, p.border)
                .color(p.text)
                .placeholder("Filter files", p.text_dim)
                .on_edit(move |s: &mut S| get_filter_mut(s))
                .on_input_change(move |s: &mut S, tx: &mut Tx| on_filter_change(s, tx)),
        );

    if let Some(kind) = props.new_entry_kind {
        let placeholder = match kind {
            NewEntryKind::File => "path/to/file.rs",
            NewEntryKind::Folder => "path/to/folder",
        };
        body = body.child(inline_entry_card(
            None,
            None,
            props.new_entry_edit,
            [
                "explorer-new-input",
                "explorer-new-cancel",
                "explorer-new-create",
            ],
            [
                "New entry path",
                placeholder,
                "Cancel create",
                "Confirm create",
            ],
            hooks.get_new_entry_mut.clone(),
            hooks.on_confirm_new_entry.clone(),
            hooks.on_cancel_new_entry.clone(),
            p,
        ));
    }

    if let Some(target) = props.rename_target {
        body = body.child(inline_entry_card(
            Some("explorer-rename-box"),
            Some(format!("Rename {}", target.rel_path)),
            props.rename_edit,
            [
                "explorer-rename-input",
                "explorer-rename-cancel",
                "explorer-rename-confirm",
            ],
            ["New name", "New name", "Cancel rename", "Confirm rename"],
            hooks.get_rename_mut.clone(),
            hooks.on_confirm_rename.clone(),
            hooks.on_cancel_rename.clone(),
            p,
        ));
    }

    if let Some(target) = props.pending_delete {
        let on_confirm = hooks.on_confirm_delete.clone();
        let on_cancel = hooks.on_cancel_delete.clone();
        let kind_label = if target.is_dir { "folder" } else { "file" };
        body = body.child(
            col()
                .key("explorer-delete-box")
                .w_full()
                .gap(6.0)
                .padding(6.0)
                .radius(7.0)
                .fill(p.bg_raised)
                .border(1.0, p.red)
                .child(
                    text(format!("Delete {kind_label} {}?", target.rel_path))
                        .font(TextStyle::new(11.0, 500.0))
                        .color(p.text)
                        .truncate(),
                )
                .child(
                    row()
                        .w_full()
                        .justify_end()
                        .gap(4.0)
                        .child(header_icon_btn(
                            "explorer-delete-cancel",
                            "✕",
                            "Cancel delete",
                            p,
                            move |s: &mut S, tx: &mut Tx| on_cancel(s, tx),
                        ))
                        .child(
                            el().key("explorer-delete-confirm")
                                .role("button")
                                .label("Confirm delete")
                                .focusable(true)
                                .h(24.0)
                                .px(8.0)
                                .center()
                                .radius(6.0)
                                .fill(p.red.alpha(0.18))
                                .hover(p.red.alpha(0.30))
                                .border(1.0, p.red)
                                .on_press(move |s: &mut S, tx: &mut Tx| on_confirm(s, tx))
                                .child(
                                    text("Delete")
                                        .font(TextStyle::new(11.0, 600.0))
                                        .color(p.red)
                                        .a11y_hidden(),
                                ),
                        ),
                ),
        );
    }

    let on_tree_menu = hooks.on_tree_context_menu.clone();
    let on_tree_key = hooks.on_tree_key.clone();
    let mut tree_list = col()
        .key("explorer-tree")
        .focusable(true)
        .focus_on_press()
        .w_full()
        .grow(1.0)
        .min_h(0.0)
        .gap(1.0)
        .scroll(ScrollSpec::default())
        .on_key(move |s: &mut S, ev, tx| on_tree_key(s, ev, tx))
        .on_secondary_press(move |s: &mut S, press, tx| {
            on_tree_menu(s, press.x, press.y, tx);
        });

    let mono_ext = TextStyle::new(10.5, 400.0).mono();

    for node in props.tree {
        let indent = (node.depth as f32) * 14.0 + 8.0;
        let is_cut = props.cut_rel_path == Some(node.rel_path.as_str());
        if node.is_dir {
            let rel = node.rel_path.clone();
            let menu_rel = node.rel_path.clone();
            let menu_mine = node.is_mine;
            let on_toggle = hooks.on_toggle_dir.clone();
            let on_menu = hooks.on_entry_context_menu.clone();
            let expanded = props.expanded_dirs.contains(&node.rel_path);
            let kbd_sel = props.selected_rel == Some(node.rel_path.as_str());
            let mut dir_row = row()
                .key(format!("tree-dir-{}", node.rel_path))
                .role("button")
                .label(format!("Folder {}", node.rel_path))
                .checked(kbd_sel)
                .focusable(true)
                .w_full()
                .h(26.0)
                .pl(indent)
                .pr(6.0)
                .center_y()
                .gap(6.0)
                .radius(6.0)
                .fill(if kbd_sel {
                    p.accent.alpha(0.14)
                } else {
                    Color::TRANSPARENT
                })
                .hover(p.bg_hover)
                .on_press(move |s: &mut S, tx: &mut Tx| on_toggle(s, rel.clone(), tx))
                .on_secondary_press(move |s: &mut S, press, tx| {
                    on_menu(s, menu_rel.clone(), true, menu_mine, press.x, press.y, tx);
                })
                .child(
                    icon(
                        if expanded {
                            &glyphs::CHEVRON_DOWN
                        } else {
                            &glyphs::CHEVRON_RIGHT
                        },
                        11.0,
                    )
                    .color(p.text_dim)
                    .a11y_hidden(),
                )
                .child(
                    icon(
                        if expanded {
                            &glyphs::FOLDER_OPEN
                        } else {
                            &glyphs::FOLDER
                        },
                        13.0,
                    )
                    .color(p.accent.alpha(0.85))
                    .a11y_hidden(),
                )
                .child(
                    text(node.name.clone())
                        .font(TextStyle::new(11.5, 400.0))
                        .color(if is_cut {
                            p.text_dim.alpha(0.5)
                        } else {
                            p.text_dim
                        })
                        .grow(1.0)
                        .min_w(0.0)
                        .truncate()
                        .a11y_hidden(),
                );
            if node.is_mine {
                dir_row = dir_row.child(el().size(2.0, 12.0).radius(1.0).fill(p.accent));
            }
            tree_list = tree_list.child(dir_row);
        } else {
            let rel = node.rel_path.clone();
            let menu_rel = node.rel_path.clone();
            let menu_mine = node.is_mine;
            let on_open = hooks.on_open_file.clone();
            let on_menu = hooks.on_entry_context_menu.clone();
            let selected = props.active_file == Some(node.rel_path.as_str())
                || props.selected_rel == Some(node.rel_path.as_str());
            let (stem, ext) = split_name_and_ext(&node.name);
            let kind_color = file_kind_color(&node.name, p);

            let mut file_row = row()
                .key(format!("tree-file-{}", node.rel_path))
                .role("button")
                .label(format!("File {}", node.rel_path))
                .checked(selected)
                .focusable(true)
                .w_full()
                .h(26.0)
                .pl(indent + 12.0)
                .pr(6.0)
                .center_y()
                .gap(6.0)
                .radius(6.0)
                .fill(if selected {
                    p.accent.alpha(0.14)
                } else {
                    Color::TRANSPARENT
                })
                .hover(p.bg_hover)
                .on_press(move |s: &mut S, tx: &mut Tx| on_open(s, rel.clone(), tx))
                .on_secondary_press(move |s: &mut S, press, tx| {
                    on_menu(s, menu_rel.clone(), false, menu_mine, press.x, press.y, tx);
                })
                .child(
                    icon(file_icon(&node.name), 13.0)
                        .color(kind_color)
                        .a11y_hidden(),
                )
                .child(
                    text(stem.to_string())
                        .font(TextStyle::new(12.5, if selected { 500.0 } else { 400.0 }))
                        .color(if is_cut { p.text_dim } else { p.text })
                        .grow(1.0)
                        .min_w(0.0)
                        .truncate()
                        .a11y_hidden(),
                );

            if let Some(ext_str) = ext {
                file_row = file_row.child(
                    text(ext_str.to_string())
                        .font(mono_ext)
                        .color(p.text_dim)
                        .a11y_hidden(),
                );
            }
            if node.is_mine {
                file_row = file_row.child(el().size(2.0, 12.0).radius(1.0).fill(p.accent));
            }
            tree_list = tree_list.child(file_row);
        }
    }

    if let Some(section) = content_section {
        body = body.child(section);
    }
    body = body.child(tree_list);
    panel = panel.child(body);
    panel
}
