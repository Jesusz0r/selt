//! Top command bar (`#topbar`) with project/branch pill, omnibar, attention
//! popover, editor toggle, and settings/theme/layout popover (`v0.1.80`).

use std::rc::Rc;

use crate::notifications::{AttentionEntry, AttentionKind};
use crate::theme::SeltPalette;
use rune::tok::{TextStyle, radius, type_};
use rune::{
    ChromeInsets, Color, Cursor, El, Icon, ScrollSpec, Tx, col, el, icon, row, spacer, text,
};

static BROWSER_ICON: Icon = Icon {
    name: "topbar-browser-preview",
    view: 24.0,
    body: r#"<rect x="3" y="4" width="18" height="16" rx="2" fill="none" stroke="currentColor" stroke-width="1.8"/><path d="M3 9h18" fill="none" stroke="currentColor" stroke-width="1.8"/>"#,
};

static CLOCK_ICON: Icon = Icon {
    name: "topbar-schedules-clock",
    view: 24.0,
    body: r#"<circle cx="12" cy="12" r="8.5" fill="none" stroke="currentColor" stroke-width="1.8"/><path d="M12 7.5v4.8l3.2 2" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"/>"#,
};

pub const TOPBAR_HEIGHT: f32 = 42.0;

pub type TopbarTxHook<S> = Rc<dyn Fn(&mut S, &mut Tx)>;
pub type TopbarArgHook<S, A> = Rc<dyn Fn(&mut S, A, &mut Tx)>;

#[derive(Clone)]
pub struct TopbarHooks<S: 'static> {
    pub on_toggle_explorer: TopbarTxHook<S>,
    pub on_open_palette: TopbarTxHook<S>,
    pub on_toggle_attention: TopbarTxHook<S>,
    pub on_focus_attention_item: TopbarArgHook<S, AttentionEntry>,
    pub on_toggle_schedules: TopbarTxHook<S>,
    pub on_toggle_preview: TopbarTxHook<S>,
    pub on_toggle_editor: TopbarTxHook<S>,
    pub on_toggle_settings: TopbarTxHook<S>,
    pub on_close_popovers: TopbarTxHook<S>,
}

pub struct TopbarProps<'a> {
    pub chrome_insets: ChromeInsets,
    pub active_project_key: &'a str,
    pub project_name: Option<&'a str>,
    pub branch: Option<&'a str>,
    pub show_explorer: bool,
    pub show_schedules: bool,
    pub schedules_count: usize,
    pub schedules_missed: usize,
    pub show_preview: bool,
    pub show_editor: bool,
    pub attention_count: usize,
    pub attention_items: &'a [AttentionEntry],
    pub attention_open: bool,
    pub settings_open: bool,
    pub omnibar_shortcut: String,
}

fn icon_btn<S: 'static>(
    key: &'static str,
    glyph: &'static str,
    a11y_label: &'static str,
    active: bool,
    p: SeltPalette,
    on_press: TopbarTxHook<S>,
) -> El {
    el().key(key)
        .role("button")
        .label(a11y_label)
        .checked(active)
        .focusable(true)
        .size(28.0, 28.0)
        .shrink_by(0.0)
        .center()
        .radius(7.0)
        .cursor(Cursor::Pointer)
        .fill(if active {
            p.bg_raised
        } else {
            Color::TRANSPARENT
        })
        .hover(p.bg_raised)
        .on_press(move |s: &mut S, tx: &mut Tx| on_press(s, tx))
        .child(
            text(glyph)
                .font(TextStyle::new(13.5, 500.0))
                .color(if active { p.text } else { p.text_dim })
                .a11y_hidden(),
        )
}

pub fn topbar<S: 'static>(props: TopbarProps<'_>, p: SeltPalette, hooks: &TopbarHooks<S>) -> El {
    let mono = TextStyle::new(10.0, 500.0).mono();
    let pl = if props.chrome_insets.leading > 0.0 {
        props.chrome_insets.leading + 12.0
    } else {
        8.0
    };
    let pr = if props.chrome_insets.trailing > 0.0 {
        props.chrome_insets.trailing + 10.0
    } else {
        8.0
    };
    let pt = props.chrome_insets.top;

    let on_open_switcher = hooks.on_open_palette.clone();
    let project_label = props.project_name.unwrap_or("General");
    let mut project_pill = row()
        .key("topbar-project-pill")
        .role("button")
        .label(format!("Switch project ({project_label})"))
        .focusable(true)
        .min_w(0.0)
        .shrink_by(1.0)
        .h(28.0)
        .px(10.0)
        .center_y()
        .gap(8.0)
        .radius(999.0)
        .clip_x()
        .cursor(Cursor::Pointer)
        .fill(p.bg_panel)
        .hover(p.bg_raised)
        .on_press(move |s: &mut S, tx: &mut Tx| on_open_switcher(s, tx))
        .child(
            text("›")
                .font(TextStyle::new(13.0, 700.0))
                .color(p.accent)
                .a11y_hidden(),
        )
        .child(
            text(project_label.to_string())
                .font(TextStyle::new(12.0, 500.0))
                .color(p.text)
                .truncate()
                .a11y_hidden(),
        );

    if let Some(tag) = props.branch {
        project_pill = project_pill.child(
            el().px(6.0)
                .h(18.0)
                .center()
                .radius(999.0)
                .fill(p.bg_raised)
                .a11y_hidden()
                .child(text(tag.to_string()).font(mono).color(p.text_dim)),
        );
    }

    let left_cluster = row().grow(1.0).min_w(0.0).center_y().child(
        row()
            .w_full()
            .min_w(0.0)
            .pl(pl)
            .center_y()
            .gap(8.0)
            .child(icon_btn(
                "toggle-explorer",
                "◧",
                "Toggle explorer",
                props.show_explorer,
                p,
                hooks.on_toggle_explorer.clone(),
            ))
            .child(project_pill),
    );

    let on_open_palette = hooks.on_open_palette.clone();
    let omnibar = row()
        .key("topbar-omnibar")
        .role("button")
        .label("Search files or run command")
        .focusable(true)
        .grow(1.0)
        .min_w(160.0)
        .max_w(420.0)
        .h(30.0)
        .px(10.0)
        .center_y()
        .gap(8.0)
        .radius(8.0)
        .cursor(Cursor::Pointer)
        .fill(p.bg_panel)
        .hover(p.bg_raised)
        .border(1.0, p.border.alpha(0.55))
        .on_press(move |s: &mut S, tx: &mut Tx| on_open_palette(s, tx))
        .child(
            text("⌕")
                .font(TextStyle::new(13.0, 400.0))
                .color(p.text_dim)
                .a11y_hidden(),
        )
        .child(
            text("Search files, run command, or GitHub Issue / PR…")
                .font(TextStyle::new(12.0, 400.0))
                .color(p.text_dim)
                .truncate()
                .a11y_hidden(),
        )
        .child(spacer())
        .child(
            el().px(5.0)
                .h(19.0)
                .center()
                .radius(5.0)
                .fill(p.bg_raised)
                .child(
                    text(props.omnibar_shortcut.clone())
                        .font(mono)
                        .color(p.text_dim)
                        .a11y_hidden(),
                ),
        );

    let has_attention = props.attention_count > 0;
    let dot_color = if has_attention { p.yellow } else { p.green };
    let badge_bg = if has_attention {
        p.yellow
    } else {
        p.green.alpha(0.14)
    };
    let badge_fg = if has_attention { p.on_accent } else { p.green };
    let on_toggle_att = hooks.on_toggle_attention.clone();

    let attention_pill = row()
        .key("topbar-attention-pill")
        .role("button")
        .label("Attention")
        .checked(props.attention_open)
        .focusable(true)
        .h(28.0)
        .pl(10.0)
        .pr(8.0)
        .shrink_by(0.0)
        .center_y()
        .gap(7.0)
        .radius(999.0)
        .no_window_drag()
        .cursor(Cursor::Pointer)
        .fill(if has_attention {
            p.yellow.alpha(0.14)
        } else if props.attention_open {
            p.bg_raised
        } else {
            p.bg_panel
        })
        .hover(if has_attention {
            p.yellow.alpha(0.22)
        } else {
            p.bg_raised
        })
        .on_press(move |s: &mut S, tx: &mut Tx| on_toggle_att(s, tx))
        .child(el().size(7.0, 7.0).radius(3.5).fill(dot_color))
        .child(
            text("Attention")
                .font(TextStyle::new(12.0, 500.0))
                .color(p.text)
                .a11y_hidden(),
        )
        .child(
            el().min_w(18.0)
                .h(18.0)
                .px(6.0)
                .center()
                .radius(999.0)
                .fill(badge_bg)
                .child(
                    text(props.attention_count.to_string())
                        .font(TextStyle::new(10.5, 600.0).mono())
                        .color(badge_fg)
                        .a11y_hidden(),
                ),
        )
        .child(
            text(if props.attention_open { "▴" } else { "▾" })
                .font(type_::LABEL)
                .color(p.text_dim)
                .a11y_hidden(),
        );

    let on_toggle_schedules = hooks.on_toggle_schedules.clone();
    let mut schedules_btn = el()
        .key("topbar-toggle-schedules")
        .role("button")
        .label("Toggle Scheduled Tasks")
        .checked(props.show_schedules)
        .focusable(true)
        .size(28.0, 28.0)
        .shrink_by(0.0)
        .center()
        .radius(7.0)
        .cursor(Cursor::Pointer)
        .fill(if props.show_schedules {
            p.bg_raised
        } else {
            Color::TRANSPARENT
        })
        .hover(p.bg_raised)
        .on_press(move |s: &mut S, tx: &mut Tx| on_toggle_schedules(s, tx))
        .child(
            icon(&CLOCK_ICON, 15.0)
                .color(if props.show_schedules {
                    p.accent
                } else if props.schedules_missed > 0 {
                    p.yellow
                } else {
                    p.text_dim
                })
                .a11y_hidden(),
        );
    if props.schedules_missed > 0 || props.schedules_count > 0 {
        let dot = if props.schedules_missed > 0 {
            p.yellow
        } else {
            p.green
        };
        schedules_btn = schedules_btn.child(
            el().key("topbar-schedules-dot")
                .absolute(19.0, 4.0)
                .size(5.5, 5.5)
                .radius(3.0)
                .fill(dot)
                .a11y_hidden(),
        );
    }

    let on_toggle_preview = hooks.on_toggle_preview.clone();
    let preview_handoff_pending = props.attention_items.iter().any(|e| {
        e.kind == AttentionKind::PreviewHandoff && e.project_key == props.active_project_key
    });
    let mut preview_btn = el()
        .key("topbar-toggle-preview")
        .role("button")
        .label(if preview_handoff_pending {
            "Toggle Web Preview (handoff pending)"
        } else {
            "Toggle Web Preview"
        })
        .help(if preview_handoff_pending {
            "Web Preview — handoff awaiting your decision"
        } else {
            "Toggle Web Preview"
        })
        .checked(props.show_preview)
        .focusable(true)
        .size(28.0, 28.0)
        .shrink_by(0.0)
        .center()
        .radius(7.0)
        .cursor(Cursor::Pointer)
        .fill(if props.show_preview {
            p.bg_raised
        } else {
            Color::TRANSPARENT
        })
        .hover(p.bg_raised)
        .on_press(move |s: &mut S, tx: &mut Tx| on_toggle_preview(s, tx))
        .child(
            icon(&BROWSER_ICON, 15.0)
                .color(if props.show_preview {
                    p.accent
                } else if preview_handoff_pending {
                    p.yellow
                } else {
                    p.text_dim
                })
                .a11y_hidden(),
        );
    if preview_handoff_pending {
        preview_btn = preview_btn.child(
            el().key("topbar-preview-handoff-dot")
                .absolute(19.0, 4.0)
                .size(5.5, 5.5)
                .radius(3.0)
                .fill(p.yellow)
                .a11y_hidden(),
        );
    }

    let right_cluster = row().grow(1.0).center_y().justify_end().child(
        row()
            .pr(pr)
            .shrink_by(0.0)
            .center_y()
            .justify_end()
            .gap(8.0)
            .child(attention_pill)
            .child(schedules_btn)
            .child(preview_btn)
            .child(icon_btn(
                "topbar-toggle-editor",
                "◨",
                "Toggle editor",
                props.show_editor && !props.show_preview,
                p,
                hooks.on_toggle_editor.clone(),
            ))
            .child(icon_btn(
                "topbar-settings",
                "⚙",
                "Settings and themes",
                props.settings_open,
                p,
                hooks.on_toggle_settings.clone(),
            )),
    );

    row()
        .key("topbar")
        .w_full()
        .h(TOPBAR_HEIGHT + pt)
        .pt(pt)
        .center_y()
        .gap(10.0)
        .window_drag()
        .child(left_cluster)
        .child(omnibar)
        .child(right_cluster)
}

pub fn topbar_popovers<S: 'static>(
    props: TopbarProps<'_>,
    p: SeltPalette,
    hooks: &TopbarHooks<S>,
) -> Option<El> {
    if !props.attention_open {
        return None;
    }
    let on_close = hooks.on_close_popovers.clone();

    let mut list = col().w_full().max_h(340.0).scroll(ScrollSpec::default());
    if props.attention_items.is_empty() {
        list = list.child(
            el().w_full().px(14.0).py(16.0).child(
                text("All clear — no blocked sessions, approvals, handoffs, failed runs, or missed schedules.")
                    .font(type_::BODY)
                    .color(p.text_dim),
            ),
        );
    } else {
        let mut group = col()
            .w_full()
            .min_w(0.0)
            .radius(radius::MD)
            .continuous_corners()
            .clip_rounded(radius::MD)
            .fill(p.bg)
            .border(1.0, p.border.alpha(0.55));
        for (idx, item) in props.attention_items.iter().enumerate() {
            if idx > 0 {
                group = group.child(el().w_full().h(1.0).fill(p.border.alpha(0.45)));
            }
            let entry = item.clone();
            let on_focus = hooks.on_focus_attention_item.clone();
            let header_line = if item.terminal_id.is_empty() {
                format!("{} · {}", item.project_name, item.title)
            } else {
                format!(
                    "{} · {} ({})",
                    item.project_name, item.title, item.terminal_id
                )
            };
            let a11y_label = if item.terminal_id.is_empty() {
                format!("Open {}: {}", item.title, item.summary)
            } else {
                format!("Focus {}: {}", item.terminal_id, item.summary)
            };
            group = group.child(
                col()
                    .key(format!("attention-item-{idx}"))
                    .role("button")
                    .label(a11y_label)
                    .focusable(true)
                    .w_full()
                    .px(12.0)
                    .py(10.0)
                    .gap(5.0)
                    .cursor(Cursor::Pointer)
                    .fill(p.yellow.alpha(0.04))
                    .hover(p.bg_hover)
                    .on_press(move |s: &mut S, tx: &mut Tx| on_focus(s, entry.clone(), tx))
                    .child(
                        el().w_fit()
                            .px(6.0)
                            .py(2.0)
                            .radius(4.0)
                            .fill(p.yellow.alpha(0.14))
                            .a11y_hidden()
                            .child(
                                text(header_line)
                                    .font(TextStyle::new(10.5, 600.0).mono())
                                    .color(p.yellow)
                                    .truncate(),
                            ),
                    )
                    .child(
                        text(item.summary.clone())
                            .font(type_::BODY)
                            .color(p.text)
                            .a11y_hidden(),
                    ),
            );
        }
        list = list.child(el().w_full().padding(10.0).child(group));
    }
    let count_label = if props.attention_count == 1 {
        "1 item".to_string()
    } else {
        format!("{} items", props.attention_count)
    };
    let card = col()
        .key("attention-popover")
        .role("dialog")
        .label("Attention")
        .w(340.0)
        .radius(radius::LG)
        .continuous_corners()
        .clip_rounded(radius::LG)
        .fill(p.bg_panel)
        .border(1.0, p.border.alpha(0.55))
        .child(
            row()
                .w_full()
                .h(42.0)
                .px(14.0)
                .center_y()
                .justify_between()
                .border_sides([0.0, 0.0, 1.0, 0.0], p.border.alpha(0.45))
                .child(
                    text("Attention")
                        .font(TextStyle::new(13.0, 600.0))
                        .color(p.text),
                )
                .child(
                    el().h(20.0)
                        .px(8.0)
                        .center()
                        .radius(999.0)
                        .fill(if props.attention_count > 0 {
                            p.yellow.alpha(0.14)
                        } else {
                            p.bg_raised
                        })
                        .child(
                            text(count_label)
                                .font(TextStyle::new(11.0, 500.0).mono())
                                .color(if props.attention_count > 0 {
                                    p.yellow
                                } else {
                                    p.text_dim
                                }),
                        ),
                ),
        )
        .child(list);

    let popover_pt = TOPBAR_HEIGHT + props.chrome_insets.top + 6.0;
    let popover_pr = if props.chrome_insets.trailing > 0.0 {
        props.chrome_insets.trailing + 10.0
    } else {
        10.0
    };

    Some(
        col()
            .key("topbar-popover-layer")
            .absolute(0.0, 0.0)
            .w_full()
            .h_full()
            .pt(popover_pt)
            .pr(popover_pr)
            .items_end()
            .child(
                card.modal_tx(true, move |s: &mut S, tx: &mut Tx| on_close(s, tx))
                    .modal_scope("app-modal-host"),
            ),
    )
}
