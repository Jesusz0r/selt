//! Projects rail card (`#project-bar`) following Selt `v0.1.80` Mineral Precision styling.
//!
//! `General` ("No folder") sits above `#project-tabs` with distinct standalone
//! styling and a horizontal divider separating it from folder-backed projects.
//! Folder projects stack `{N} working` and `{N} attention` vertically with
//! independent semantic colors (`accent` / `yellow`).

use rune::tok::{TextStyle, type_};
use rune::{Color, El, FileDialogOptions, ScrollSpec, Tx, col, el, row, text};

use crate::explorer::{ExplorerHooks, ExplorerProps};
use crate::explorer_ops::project_monogram;
use crate::theme::SeltPalette;

fn vertical_counts(key_prefix: &str, working: usize, attention: usize, p: SeltPalette) -> El {
    let mono_small = TextStyle::new(9.5, 500.0).mono();
    col()
        .key(format!("{key_prefix}-counts"))
        .w_full()
        .pt(2.0)
        .gap(2.0)
        .child(
            text(format!("{working} working"))
                .key(format!("{key_prefix}-working"))
                .font(mono_small)
                .color(if working > 0 { p.accent } else { p.text_dim })
                .a11y_hidden(),
        )
        .child(
            text(format!("{attention} attention"))
                .key(format!("{key_prefix}-attention"))
                .font(mono_small)
                .color(if attention > 0 { p.yellow } else { p.text_dim })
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
    let mono_small = TextStyle::new(9.5, 500.0).mono();
    let mono_badge = TextStyle::new(9.0, 700.0).mono();
    let card_bg = if is_active {
        p.accent.alpha(0.10)
    } else {
        Color::TRANSPARENT
    };
    let card_border = if is_active {
        p.accent.alpha(0.45)
    } else {
        Color::TRANSPARENT
    };
    let badge_border = if is_active {
        p.accent.alpha(0.45)
    } else {
        p.border
    };

    let mut body = col()
        .grow(1.0)
        .min_w(0.0)
        .gap(2.0)
        .child(
            text("General")
                .font(TextStyle::new(12.0, 500.0))
                .color(p.text)
                .truncate()
                .a11y_hidden(),
        )
        .child(
            text("No folder")
                .font(mono_small)
                .color(p.text_dim)
                .truncate()
                .a11y_hidden(),
        );
    if working > 0 || attention > 0 {
        body = body.child(vertical_counts("project-general", working, attention, p));
    }

    row()
        .key("project-general")
        .role("button")
        .label("General workspace (No folder)")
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
        .on_press(on_select)
        .child(
            el().size(22.0, 22.0)
                .center()
                .radius(6.0)
                .fill(p.bg_raised)
                .border(1.0, badge_border)
                .child(
                    text("GN")
                        .font(mono_badge)
                        .color(if is_active { p.accent } else { p.text_dim })
                        .a11y_hidden(),
                ),
        )
        .child(body)
}

#[allow(clippy::too_many_arguments)]
fn project_card<S: 'static>(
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
    let mono_small = TextStyle::new(9.5, 500.0).mono();
    let mono_badge = TextStyle::new(9.5, 700.0).mono();
    let card_bg = if is_active {
        p.accent.alpha(0.10)
    } else {
        Color::TRANSPARENT
    };
    let card_border = if is_active {
        p.accent.alpha(0.45)
    } else {
        Color::TRANSPARENT
    };
    let badge_border = if is_active {
        p.accent.alpha(0.45)
    } else {
        p.border
    };

    let header = row()
        .w_full()
        .center_y()
        .justify_between()
        .gap(4.0)
        .child(
            text(title.clone())
                .font(TextStyle::new(12.0, 500.0))
                .color(p.text)
                .truncate()
                .a11y_hidden(),
        )
        .child(close_btn);

    row()
        .key(format!("project-tab-{idx}"))
        .role("button")
        .label(format!("Project {title}"))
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
        .on_press(on_select)
        .child(
            el().size(22.0, 22.0)
                .center()
                .radius(6.0)
                .fill(p.bg_raised)
                .border(1.0, badge_border)
                .child(
                    text(badge)
                        .font(mono_badge)
                        .color(if is_active { p.accent } else { p.text_dim })
                        .a11y_hidden(),
                ),
        )
        .child(
            col()
                .grow(1.0)
                .min_w(0.0)
                .gap(2.0)
                .child(header)
                .child(
                    text(subtitle)
                        .font(mono_small)
                        .color(p.text_dim)
                        .truncate()
                        .a11y_hidden(),
                )
                .child(vertical_counts(
                    &format!("project-{idx}"),
                    working,
                    attention,
                    p,
                )),
        )
}

pub fn project_rail<S: 'static>(
    props: &ExplorerProps<'_>,
    p: SeltPalette,
    hooks: &ExplorerHooks<S>,
) -> El {
    let (gw, ga) = props.general_counts;
    let on_general = hooks.on_select_general.clone();
    let standalone = col()
        .key("project-rail-standalone")
        .w_full()
        .gap(6.0)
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
                .fill(p.border),
        );

    let mut cards = col()
        .key("project-tabs")
        .w_full()
        .grow(1.0)
        .min_h(0.0)
        .gap(6.0)
        .scroll(ScrollSpec::default());

    for (idx, proj) in props.projects.iter().enumerate() {
        let on_select = hooks.on_select_project.clone();
        let on_close = hooks.on_close_project.clone();
        let (working, attention) = props.project_counts.get(idx).copied().unwrap_or((0, 0));
        let close_btn = el()
            .key(format!("close-project-{idx}"))
            .role("button")
            .label(format!("Close project {}", proj.name))
            .focusable(true)
            .size(16.0, 16.0)
            .center()
            .radius(4.0)
            .hover(p.bg_hover)
            .on_press(move |s: &mut S, tx: &mut Tx| on_close(s, idx, tx))
            .child(text("×").font(type_::LABEL).color(p.text_dim).a11y_hidden());
        cards = cards.child(project_card(
            idx,
            project_monogram(&proj.name),
            proj.name.clone(),
            proj.root.to_string_lossy().to_string(),
            working,
            attention,
            props.active_project == Some(idx),
            close_btn,
            p,
            move |s: &mut S, tx: &mut Tx| on_select(s, idx, tx),
        ));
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
        .child(standalone)
        .child(cards)
        .child(new_project_btn)
}
