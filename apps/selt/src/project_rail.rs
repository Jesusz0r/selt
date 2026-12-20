//! Projects rail card (`project-rail`) following Selt's Mineral Precision design system.
//!
//! `General` ("No folder") sits above `project-tabs` in its own hairline card, separated
//! from folder-backed workspaces. Folder projects live in a single clipped hairline
//! container with borderless monogram badges, non-nested close buttons, and vertically
//! stacked semantic counts (`working` / `attention`).

use std::path::Path;

use rune::tok::{TextStyle, radius};
use rune::{Color, Cursor, El, FileDialogOptions, ScrollSpec, Tx, col, el, row, text};

use crate::explorer::{ExplorerHooks, ExplorerProps};
use crate::explorer_ops::project_monogram;
use crate::theme::SeltPalette;

fn compact_project_path(path: &Path) -> String {
    let raw = path.to_string_lossy();
    let shortened = if let Some(home) = std::env::var_os("HOME") {
        let home_str = home.to_string_lossy();
        if let Some(rest) = raw.strip_prefix(home_str.as_ref()) {
            if rest.is_empty() {
                "~".to_string()
            } else if rest.starts_with('/') {
                format!("~{rest}")
            } else {
                raw.into_owned()
            }
        } else {
            raw.into_owned()
        }
    } else {
        raw.into_owned()
    };

    if shortened.chars().count() <= 24 {
        return shortened;
    }

    let parts: Vec<&str> = shortened.split('/').filter(|p| !p.is_empty()).collect();
    if parts.len() >= 2 {
        let tail = format!("…/{}/{}", parts[parts.len() - 2], parts[parts.len() - 1]);
        if tail.chars().count() < shortened.chars().count() {
            return tail;
        }
    }
    shortened
}

fn count_item(key: String, count: usize, word: &str, tone: Color, p: SeltPalette) -> El {
    if count > 0 {
        row()
            .key(key)
            .h(19.0)
            .px(7.0)
            .w_fit()
            .shrink_by(0.0)
            .center_y()
            .gap(6.0)
            .radius(999.0)
            .fill(tone.alpha(0.13))
            .a11y_hidden()
            .child(
                el().size(5.0, 5.0)
                    .radius(2.5)
                    .shrink_by(0.0)
                    .fill(tone)
                    .a11y_hidden(),
            )
            .child(
                text(count.to_string())
                    .font(TextStyle::new(10.5, 600.0).mono())
                    .color(tone)
                    .a11y_hidden(),
            )
            .child(
                text(word)
                    .font(TextStyle::new(10.5, 500.0))
                    .color(tone)
                    .a11y_hidden(),
            )
    } else {
        row()
            .key(key)
            .h(19.0)
            .px(7.0)
            .w_fit()
            .shrink_by(0.0)
            .center_y()
            .gap(6.0)
            .radius(999.0)
            .fill(p.bg_raised.alpha(0.65))
            .a11y_hidden()
            .child(
                el().size(5.0, 5.0)
                    .radius(2.5)
                    .shrink_by(0.0)
                    .border(1.2, p.text_dim.alpha(0.35))
                    .a11y_hidden(),
            )
            .child(
                text("0")
                    .font(TextStyle::new(10.5, 500.0).mono())
                    .color(p.text_dim.alpha(0.62))
                    .a11y_hidden(),
            )
            .child(
                text(word)
                    .font(TextStyle::new(10.5, 500.0))
                    .color(p.text_dim.alpha(0.56))
                    .a11y_hidden(),
            )
    }
}

fn vertical_counts(key_prefix: &str, working: usize, attention: usize, p: SeltPalette) -> El {
    col()
        .key(format!("{key_prefix}-counts"))
        .w_full()
        .pt(5.0)
        .gap(3.0)
        .child(count_item(
            format!("{key_prefix}-working"),
            working,
            "working",
            p.accent,
            p,
        ))
        .child(count_item(
            format!("{key_prefix}-attention"),
            attention,
            "attention",
            p.yellow,
            p,
        ))
}

fn monogram_badge(label: String, is_active: bool, p: SeltPalette) -> El {
    el().size(24.0, 24.0)
        .shrink_by(0.0)
        .center()
        .radius(6.0)
        .fill(if is_active {
            p.accent.alpha(0.14)
        } else {
            p.bg_raised
        })
        .a11y_hidden()
        .child(
            text(label)
                .font(TextStyle::new(10.5, 600.0).mono())
                .color(if is_active { p.accent } else { p.text_dim })
                .a11y_hidden(),
        )
}

fn general_card<S: 'static>(
    working: usize,
    attention: usize,
    is_active: bool,
    p: SeltPalette,
    on_select: impl Fn(&mut S, &mut Tx) + 'static,
) -> El {
    let mono_small = TextStyle::new(11.0, 400.0).mono();
    let mut body = col()
        .grow(1.0)
        .min_w(0.0)
        .gap(2.0)
        .child(
            text("General")
                .font(TextStyle::new(12.5, if is_active { 600.0 } else { 500.0 }))
                .color(p.text)
                .truncate()
                .a11y_hidden(),
        )
        .child(
            text("No folder")
                .font(mono_small)
                .color(p.text_dim.alpha(0.65))
                .truncate()
                .a11y_hidden(),
        );
    if working > 0 || attention > 0 {
        body = body.child(vertical_counts("project-general", working, attention, p));
    }

    el().key("project-general-card")
        .w_full()
        .min_w(0.0)
        .radius(radius::MD)
        .continuous_corners()
        .clip_rounded(radius::MD)
        .fill(p.bg_panel)
        .border(1.0, p.border.alpha(0.55))
        .child(
            row()
                .key("project-general")
                .role("button")
                .label("General workspace (No folder)")
                .checked(is_active)
                .focusable(true)
                .w_full()
                .min_w(0.0)
                .px(10.0)
                .py(9.0)
                .gap(9.0)
                .items_start()
                .cursor(Cursor::Pointer)
                .fill(if is_active {
                    p.accent.alpha(0.05)
                } else {
                    Color::TRANSPARENT
                })
                .hover(p.bg_hover.alpha(0.65))
                .on_press(on_select)
                .child(monogram_badge("GN".to_string(), is_active, p))
                .child(body),
        )
}

#[allow(clippy::too_many_arguments)]
fn project_row<S: 'static>(
    idx: usize,
    badge: String,
    title: String,
    subtitle: String,
    working: usize,
    attention: usize,
    is_active: bool,
    close_btn: El,
    p: SeltPalette,
    on_select: impl Fn(&mut S, &mut Tx) + 'static,
) -> El {
    let mono_small = TextStyle::new(11.0, 400.0).mono();
    let select_btn = row()
        .key(format!("project-tab-{idx}"))
        .role("button")
        .label(format!("Project {title}"))
        .checked(is_active)
        .focusable(true)
        .grow(1.0)
        .min_w(0.0)
        .items_start()
        .gap(9.0)
        .cursor(Cursor::Pointer)
        .on_press(on_select)
        .child(monogram_badge(badge, is_active, p))
        .child(
            col()
                .grow(1.0)
                .min_w(0.0)
                .gap(2.0)
                .child(
                    text(title)
                        .font(TextStyle::new(12.5, if is_active { 600.0 } else { 500.0 }))
                        .color(p.text)
                        .truncate()
                        .a11y_hidden(),
                )
                .child(
                    text(subtitle)
                        .font(mono_small)
                        .color(p.text_dim.alpha(0.65))
                        .truncate()
                        .a11y_hidden(),
                )
                .child(vertical_counts(
                    &format!("project-{idx}"),
                    working,
                    attention,
                    p,
                )),
        );

    row()
        .key(format!("project-row-{idx}"))
        .w_full()
        .min_w(0.0)
        .px(10.0)
        .py(9.0)
        .items_start()
        .gap(4.0)
        .fill(if is_active {
            p.accent.alpha(0.05)
        } else {
            Color::TRANSPARENT
        })
        .hover(p.bg_hover.alpha(0.65))
        .child(select_btn)
        .child(close_btn)
}

pub fn project_rail<S: 'static>(
    props: &ExplorerProps<'_>,
    p: SeltPalette,
    hooks: &ExplorerHooks<S>,
) -> El {
    let mut header = row()
        .key("project-rail-header")
        .w_full()
        .h(42.0)
        .px(14.0)
        .center_y()
        .gap(8.0)
        .fill(p.bg_panel)
        .border_sides([0.0, 0.0, 1.0, 0.0], p.border.alpha(0.55))
        .child(
            text("Projects")
                .font(TextStyle::new(13.0, 600.0))
                .color(p.text)
                .shrink_by(0.0),
        );
    if !props.projects.is_empty() {
        header = header.child(
            el().key("project-rail-count")
                .h(18.0)
                .px(6.0)
                .shrink_by(0.0)
                .center()
                .radius(999.0)
                .fill(p.bg_raised)
                .child(
                    text(props.projects.len().to_string())
                        .font(TextStyle::new(11.0, 500.0).mono())
                        .color(p.text_dim),
                ),
        );
    }

    let (gw, ga) = props.general_counts;
    let on_general = hooks.on_select_general.clone();
    let standalone = col()
        .key("project-rail-standalone")
        .w_full()
        .gap(10.0)
        .child(general_card(
            gw,
            ga,
            props.active_project.is_none(),
            p,
            move |s: &mut S, tx: &mut Tx| on_general(s, tx),
        ))
        .child(
            el().key("project-general-divider")
                .w_full()
                .h(1.0)
                .fill(p.border.alpha(0.45)),
        );

    let workspaces_label = text("WORKSPACES")
        .key("project-rail-workspaces-label")
        .font(TextStyle::new(10.0, 600.0))
        .color(p.text_dim.alpha(0.65))
        .px(2.0);

    let mut cards = col()
        .key("project-tabs")
        .w_full()
        .grow(1.0)
        .min_h(0.0)
        .scroll(ScrollSpec::default());

    if props.projects.is_empty() {
        cards = cards.child(
            col()
                .key("project-tabs-empty")
                .w_full()
                .min_w(0.0)
                .px(12.0)
                .py(24.0)
                .gap(4.0)
                .center()
                .radius(radius::MD)
                .continuous_corners()
                .clip_rounded(radius::MD)
                .fill(p.bg_panel)
                .border(1.0, p.border.alpha(0.55))
                .child(
                    text("No folders open")
                        .font(TextStyle::new(12.5, 500.0))
                        .color(p.text),
                )
                .child(
                    text("Open a folder below to add a workspace.")
                        .font(TextStyle::new(11.5, 400.0))
                        .color(p.text_dim.alpha(0.65)),
                ),
        );
    } else {
        let mut list = col()
            .key("project-tabs-list")
            .w_full()
            .min_w(0.0)
            .radius(radius::MD)
            .continuous_corners()
            .clip_rounded(radius::MD)
            .fill(p.bg_panel)
            .border(1.0, p.border.alpha(0.55));
        for (idx, proj) in props.projects.iter().enumerate() {
            if idx > 0 {
                list = list.child(
                    el().key(format!("project-row-div-{idx}"))
                        .w_full()
                        .h(1.0)
                        .fill(p.border.alpha(0.45)),
                );
            }
            let on_select = hooks.on_select_project.clone();
            let on_close = hooks.on_close_project.clone();
            let (working, attention) = props.project_counts.get(idx).copied().unwrap_or((0, 0));
            let close_btn = el()
                .key(format!("close-project-{idx}"))
                .role("button")
                .label(format!("Close project {}", proj.name))
                .focusable(true)
                .size(20.0, 20.0)
                .shrink_by(0.0)
                .center()
                .radius(4.0)
                .cursor(Cursor::Pointer)
                .hover(p.bg_raised)
                .on_press(move |s: &mut S, tx: &mut Tx| on_close(s, idx, tx))
                .child(
                    text("×")
                        .font(TextStyle::new(12.0, 400.0))
                        .color(p.text_dim.alpha(0.65))
                        .a11y_hidden(),
                );
            list = list.child(project_row(
                idx,
                project_monogram(&proj.name),
                proj.name.clone(),
                compact_project_path(&proj.root),
                working,
                attention,
                props.active_project == Some(idx),
                close_btn,
                p,
                move |s: &mut S, tx: &mut Tx| on_select(s, idx, tx),
            ));
        }
        cards = cards.child(list);
    }

    let body = col()
        .key("project-rail-body")
        .w_full()
        .grow(1.0)
        .min_h(0.0)
        .padding(10.0)
        .gap(10.0)
        .child(standalone)
        .child(workspaces_label)
        .child(cards);

    let on_picked = hooks.on_open_folder_picked.clone();
    let footer = el()
        .key("project-rail-footer")
        .w_full()
        .px(10.0)
        .py(8.0)
        .fill(p.bg_panel)
        .border_sides([1.0, 0.0, 0.0, 0.0], p.border.alpha(0.55))
        .child(
            row()
                .key("open-folder")
                .role("button")
                .label("New project")
                .focusable(true)
                .w_full()
                .h(30.0)
                .px(10.0)
                .center()
                .gap(6.0)
                .radius(6.0)
                .cursor(Cursor::Pointer)
                .fill(p.bg_raised)
                .hover(p.bg_hover)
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
                        .font(TextStyle::new(12.5, 500.0))
                        .color(p.text_dim)
                        .a11y_hidden(),
                )
                .child(
                    text("New project")
                        .font(TextStyle::new(12.0, 500.0))
                        .color(p.text)
                        .a11y_hidden(),
                ),
        );

    col()
        .key("project-rail")
        .w(204.0)
        .h_full()
        .min_h(0.0)
        .radius(radius::LG)
        .continuous_corners()
        .clip_rounded(radius::LG)
        .fill(p.bg)
        .border(1.0, p.border)
        .child(header)
        .child(body)
        .child(footer)
}
