//! Project Rail and `.gitignore`-aware File Explorer view builder.

use std::rc::Rc;

use rune::tok::{TextStyle, radius, space, type_};
use rune::{
    El, FileDialogOptions, ScrollSpec, TextEdit, Tx, col, el, row, spacer, text, text_input,
};
use selt_runtime::workspace::{ProjectEntry, TreeNode};
use selt_shared::preferences::ThemeId;

use crate::theme::SeltPalette;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NewEntryKind {
    File,
    Folder,
}

pub type ExplorerTxHook<S> = Rc<dyn Fn(&mut S, &mut Tx)>;
pub type ExplorerArgHook<S, A> = Rc<dyn Fn(&mut S, A, &mut Tx)>;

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
    pub on_toggle_dir: ExplorerArgHook<S, String>,
    pub on_open_file: ExplorerArgHook<S, String>,
    pub on_select_theme: ExplorerArgHook<S, ThemeId>,
}

pub struct ExplorerProps<'a> {
    pub theme: ThemeId,
    pub projects: &'a [ProjectEntry],
    pub active_project: Option<usize>,
    pub filter_edit: &'a TextEdit,
    pub new_entry_kind: Option<NewEntryKind>,
    pub new_entry_edit: &'a TextEdit,
    pub tree: &'a [TreeNode],
    pub attention_count: usize,
    pub working_count: usize,
}

fn small_button<S: 'static>(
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
        .h(22.0)
        .px(space::S2)
        .center()
        .radius(radius::SM)
        .fill(p.bg_raised)
        .hover(p.bg_hover)
        .border(1.0, p.border)
        .on_press(on_press)
        .child(
            text(label)
                .font(type_::LABEL)
                .color(p.text_dim)
                .a11y_hidden(),
        )
}

fn theme_key(theme: ThemeId) -> &'static str {
    match theme {
        ThemeId::Dark => "theme-dark",
        ThemeId::Light => "theme-light",
        ThemeId::HighContrast => "theme-high-contrast",
        ThemeId::Atom => "theme-atom",
    }
}

fn theme_pill<S: 'static>(
    p: SeltPalette,
    active: ThemeId,
    target: ThemeId,
    on_select: ExplorerArgHook<S, ThemeId>,
) -> El {
    let selected = active == target;
    let fill = if selected { p.accent } else { p.bg_raised };
    let fg = if selected { p.on_accent } else { p.text_dim };
    let hover = if selected { p.accent } else { p.bg_hover };

    el().key(theme_key(target))
        .role("button")
        .label(target.label())
        .checked(selected)
        .focusable(true)
        .h(22.0)
        .px(space::S2)
        .center_y()
        .radius(radius::SM)
        .fill(fill)
        .hover(hover)
        .border(1.0, if selected { p.accent } else { p.border })
        .on_press(move |s: &mut S, tx: &mut Tx| on_select(s, target, tx))
        .child(
            text(target.label())
                .font(type_::LABEL)
                .color(fg)
                .a11y_hidden(),
        )
}

pub fn project_rail<S: 'static>(
    props: ExplorerProps<'_>,
    p: SeltPalette,
    hooks: &ExplorerHooks<S>,
) -> El {
    let mono_label = TextStyle::new(11.0, 600.0).mono();
    let mono_row = TextStyle::new(12.0, 400.0).mono();

    let on_picked = hooks.on_open_folder_picked.clone();
    let on_hide = hooks.on_hide_explorer.clone();

    let header = row()
        .w_full()
        .center_y()
        .justify_between()
        .child(text("SELT").font(mono_label).color(p.accent))
        .child(
            row()
                .center_y()
                .gap(4.0)
                .child(small_button(
                    "open-folder",
                    "+ Open",
                    "Open project folder",
                    p,
                    move |_s: &mut S, tx: &mut Tx| {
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
                    },
                ))
                .child(small_button(
                    "toggle-explorer",
                    "Hide",
                    "Hide explorer",
                    p,
                    move |s: &mut S, tx: &mut Tx| on_hide(s, tx),
                )),
        );

    let attention_label = if props.attention_count == 1 {
        "1 item".to_string()
    } else {
        format!("{} items", props.attention_count)
    };
    let mut attention = col()
        .w_full()
        .padding(space::S2)
        .gap(4.0)
        .radius(radius::SM)
        .fill(p.bg_raised)
        .border(
            1.0,
            if props.attention_count > 0 {
                p.red
            } else {
                p.border
            },
        )
        .child(text("ATTENTION").font(type_::SECTION).color(p.text_dim))
        .child(
            text(attention_label)
                .font(type_::BODY)
                .color(if props.attention_count > 0 {
                    p.red
                } else {
                    p.text
                }),
        );
    if props.working_count > 0 {
        attention = attention.child(
            text(format!("{} working", props.working_count))
                .font(type_::LABEL)
                .color(p.accent),
        );
    }

    let mut projects_box = col()
        .w_full()
        .gap(4.0)
        .child(text("PROJECTS").font(type_::SECTION).color(p.text_dim));

    if props.projects.is_empty() {
        projects_box =
            projects_box.child(text("No folder open").font(type_::BODY).color(p.text_dim));
    } else {
        for (idx, proj) in props.projects.iter().enumerate() {
            let is_active = props.active_project == Some(idx);
            let on_select = hooks.on_select_project.clone();
            let on_close = hooks.on_close_project.clone();
            projects_box = projects_box.child(
                row()
                    .key(format!("project-item-{idx}"))
                    .role("button")
                    .label(proj.name.clone())
                    .focusable(true)
                    .w_full()
                    .h(24.0)
                    .px(space::S2)
                    .center_y()
                    .justify_between()
                    .radius(radius::SM)
                    .fill(if is_active { p.bg_raised } else { p.bg_panel })
                    .hover(p.bg_hover)
                    .border(1.0, if is_active { p.accent } else { p.border })
                    .on_press(move |s: &mut S, tx: &mut Tx| on_select(s, idx, tx))
                    .child(
                        text(proj.name.clone())
                            .font(type_::LABEL)
                            .color(if is_active { p.text } else { p.text_dim })
                            .truncate()
                            .a11y_hidden(),
                    )
                    .child(
                        el().key(format!("project-close-{idx}"))
                            .role("button")
                            .label(format!("Close {}", proj.name))
                            .focusable(true)
                            .size(16.0, 16.0)
                            .center()
                            .radius(4.0)
                            .hover(p.bg_hover)
                            .on_press(move |s: &mut S, tx: &mut Tx| on_close(s, idx, tx))
                            .child(text("×").font(type_::LABEL).color(p.text_dim).a11y_hidden()),
                    ),
            );
        }
    }

    let mut explorer_section = col().w_full().grow(1.0).min_h(0.0).gap(6.0);
    if props.active_project.is_some() || !props.tree.is_empty() {
        let get_filter_mut = hooks.get_filter_mut.clone();
        let on_filter_change = hooks.on_filter_change.clone();
        let on_new_file = hooks.on_start_new_entry.clone();
        let on_new_dir = hooks.on_start_new_entry.clone();
        let on_refresh = hooks.on_refresh_tree.clone();

        explorer_section = explorer_section
            .child(
                row()
                    .w_full()
                    .center_y()
                    .justify_between()
                    .child(text("EXPLORER").font(type_::SECTION).color(p.text_dim))
                    .child(
                        row()
                            .gap(4.0)
                            .child(small_button(
                                "explorer-new-file",
                                "+F",
                                "New file",
                                p,
                                move |s: &mut S, tx: &mut Tx| {
                                    on_new_file(s, NewEntryKind::File, tx);
                                },
                            ))
                            .child(small_button(
                                "explorer-new-dir",
                                "+D",
                                "New folder",
                                p,
                                move |s: &mut S, tx: &mut Tx| {
                                    on_new_dir(s, NewEntryKind::Folder, tx);
                                },
                            ))
                            .child(small_button(
                                "explorer-refresh",
                                "↻",
                                "Refresh explorer",
                                p,
                                move |s: &mut S, tx: &mut Tx| on_refresh(s, tx),
                            )),
                    ),
            )
            .child(
                text_input(props.filter_edit, TextStyle::new(12.0, 400.0))
                    .key("explorer-filter")
                    .label("Filter files")
                    .single_line()
                    .w_full()
                    .h(26.0)
                    .px(space::S2)
                    .radius(radius::SM)
                    .fill(p.bg_raised)
                    .border(1.0, p.border)
                    .color(p.text)
                    .placeholder("Filter files…", p.text_dim)
                    .on_edit(move |s: &mut S| get_filter_mut(s))
                    .on_input_change(move |s: &mut S, tx: &mut Tx| on_filter_change(s, tx)),
            );

        if let Some(kind) = props.new_entry_kind {
            let get_new_mut = hooks.get_new_entry_mut.clone();
            let on_confirm = hooks.on_confirm_new_entry.clone();
            let on_confirm_submit = hooks.on_confirm_new_entry.clone();
            let on_cancel = hooks.on_cancel_new_entry.clone();
            let placeholder = match kind {
                NewEntryKind::File => "path/to/file.rs",
                NewEntryKind::Folder => "path/to/folder",
            };
            explorer_section = explorer_section.child(
                col()
                    .w_full()
                    .gap(4.0)
                    .padding(6.0)
                    .radius(radius::SM)
                    .fill(p.bg_raised)
                    .border(1.0, p.accent)
                    .child(
                        text_input(props.new_entry_edit, TextStyle::new(12.0, 400.0))
                            .key("explorer-new-input")
                            .label("New entry path")
                            .single_line()
                            .w_full()
                            .h(24.0)
                            .px(6.0)
                            .fill(p.bg)
                            .color(p.text)
                            .placeholder(placeholder, p.text_dim)
                            .on_edit(move |s: &mut S| get_new_mut(s))
                            .on_submit(move |s: &mut S, tx: &mut Tx| on_confirm_submit(s, tx)),
                    )
                    .child(
                        row()
                            .w_full()
                            .justify_end()
                            .gap(4.0)
                            .child(small_button(
                                "explorer-new-cancel",
                                "Cancel",
                                "Cancel create",
                                p,
                                move |s: &mut S, tx: &mut Tx| on_cancel(s, tx),
                            ))
                            .child(small_button(
                                "explorer-new-create",
                                "Create",
                                "Confirm create",
                                p,
                                move |s: &mut S, tx: &mut Tx| on_confirm(s, tx),
                            )),
                    ),
            );
        }

        let mut tree_list = col()
            .key("explorer-tree")
            .w_full()
            .grow(1.0)
            .min_h(0.0)
            .gap(1.0)
            .scroll(ScrollSpec::default());

        for node in props.tree {
            let indent = (node.depth as f32) * 12.0 + 6.0;
            if node.is_dir {
                let rel = node.rel_path.clone();
                let on_toggle = hooks.on_toggle_dir.clone();
                tree_list = tree_list.child(
                    row()
                        .key(format!("tree-dir-{}", node.rel_path))
                        .role("button")
                        .label(format!("Folder {}", node.rel_path))
                        .focusable(true)
                        .w_full()
                        .h(22.0)
                        .pl(indent)
                        .pr(6.0)
                        .center_y()
                        .gap(6.0)
                        .radius(4.0)
                        .hover(p.bg_hover)
                        .on_press(move |s: &mut S, tx: &mut Tx| on_toggle(s, rel.clone(), tx))
                        .child(
                            text(format!("▸ {}", node.name))
                                .font(mono_row)
                                .color(p.text_dim)
                                .truncate()
                                .a11y_hidden(),
                        ),
                );
            } else {
                let rel = node.rel_path.clone();
                let on_open = hooks.on_open_file.clone();
                let mut row_el = row()
                    .key(format!("tree-file-{}", node.rel_path))
                    .role("button")
                    .label(format!("File {}", node.rel_path))
                    .focusable(true)
                    .w_full()
                    .h(22.0)
                    .pl(indent)
                    .pr(6.0)
                    .center_y()
                    .justify_between()
                    .gap(6.0)
                    .radius(4.0)
                    .hover(p.bg_hover)
                    .on_press(move |s: &mut S, tx: &mut Tx| on_open(s, rel.clone(), tx))
                    .child(
                        text(node.name.clone())
                            .font(mono_row)
                            .color(p.text)
                            .truncate()
                            .a11y_hidden(),
                    );
                if node.is_mine {
                    row_el = row_el.child(text("M").font(mono_label).color(p.accent).a11y_hidden());
                }
                tree_list = tree_list.child(row_el);
            }
        }
        explorer_section = explorer_section.child(tree_list);
    } else {
        explorer_section = explorer_section.child(spacer());
    }

    let theme_buttons =
        ThemeId::ALL
            .into_iter()
            .fold(row().w_full().gap(4.0).flex_wrap(), |r, id| {
                r.child(theme_pill(
                    p,
                    props.theme,
                    id,
                    hooks.on_select_theme.clone(),
                ))
            });

    col()
        .key("project-rail")
        .w(240.0)
        .h_full()
        .min_h(0.0)
        .padding(space::S3)
        .gap(space::S2)
        .fill(p.bg_panel)
        .border_sides([0.0, 1.0, 0.0, 0.0], p.border)
        .child(header)
        .child(attention)
        .child(projects_box)
        .child(explorer_section)
        .child(
            col()
                .w_full()
                .gap(4.0)
                .child(text("THEME").font(type_::SECTION).color(p.text_dim))
                .child(theme_buttons),
        )
}
