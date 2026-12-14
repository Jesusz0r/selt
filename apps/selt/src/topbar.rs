//! Top command bar (`#topbar`) with project/branch pill, omnibar, attention
//! popover, editor toggle, and settings/theme/layout popover (`v0.1.80`).

use std::rc::Rc;

use rune::tok::{TextStyle, space, type_};
use rune::{ChromeInsets, Color, El, ScrollSpec, Tx, col, el, row, spacer, text};
use selt_runtime::activity::AttentionItem;
use selt_shared::preferences::ThemeId;
use selt_terminal::state::TerminalLayout;

use crate::theme::SeltPalette;

pub const TOPBAR_HEIGHT: f32 = 42.0;

pub type TopbarTxHook<S> = Rc<dyn Fn(&mut S, &mut Tx)>;
pub type TopbarArgHook<S, A> = Rc<dyn Fn(&mut S, A, &mut Tx)>;

#[derive(Clone)]
pub struct TopbarHooks<S: 'static> {
    pub on_toggle_explorer: TopbarTxHook<S>,
    pub on_open_palette: TopbarTxHook<S>,
    pub on_toggle_attention: TopbarTxHook<S>,
    pub on_toggle_preview: TopbarTxHook<S>,
    pub on_toggle_editor: TopbarTxHook<S>,
    pub on_toggle_settings: TopbarTxHook<S>,
    pub on_select_theme: TopbarArgHook<S, ThemeId>,
    pub on_select_layout: TopbarArgHook<S, TerminalLayout>,
    pub on_close_popovers: TopbarTxHook<S>,
}

pub struct TopbarProps<'a> {
    pub theme: ThemeId,
    pub chrome_insets: ChromeInsets,
    pub project_name: Option<&'a str>,
    pub branch: Option<&'a str>,
    pub show_explorer: bool,
    pub show_preview: bool,
    pub show_editor: bool,
    pub attention_count: usize,
    pub attention_items: &'a [AttentionItem],
    pub attention_open: bool,
    pub settings_open: bool,
    pub layout: TerminalLayout,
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
        .center()
        .radius(7.0)
        .fill(if active {
            p.bg_raised
        } else {
            Color::TRANSPARENT
        })
        .hover(p.bg_raised)
        .border(1.0, if active { p.border } else { Color::TRANSPARENT })
        .on_press(move |s: &mut S, tx: &mut Tx| on_press(s, tx))
        .child(
            text(glyph)
                .font(TextStyle::new(13.5, 500.0))
                .color(if active { p.text } else { p.text_dim })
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

fn layout_key(layout: TerminalLayout) -> &'static str {
    match layout {
        TerminalLayout::Left => "layout-left",
        TerminalLayout::Right => "layout-right",
        TerminalLayout::Top => "layout-top",
        TerminalLayout::Bottom => "layout-bottom",
    }
}

fn option_pill<S: 'static, T: Copy + Eq + 'static>(
    key: &'static str,
    label: &'static str,
    selected: bool,
    value: T,
    p: SeltPalette,
    on_pick: TopbarArgHook<S, T>,
) -> El {
    el().key(key)
        .role("button")
        .label(label)
        .checked(selected)
        .focusable(true)
        .h(24.0)
        .px(space::S2)
        .center()
        .radius(6.0)
        .fill(if selected { p.accent } else { p.bg_raised })
        .hover(if selected { p.accent } else { p.bg_hover })
        .border(1.0, if selected { p.accent } else { p.border })
        .on_press(move |s: &mut S, tx: &mut Tx| on_pick(s, value, tx))
        .child(
            text(label)
                .font(type_::LABEL)
                .color(if selected { p.on_accent } else { p.text_dim })
                .a11y_hidden(),
        )
}

pub fn topbar<S: 'static>(props: TopbarProps<'_>, p: SeltPalette, hooks: &TopbarHooks<S>) -> El {
    let mono = TextStyle::new(10.0, 500.0).mono();

    let mut project_pill = row()
        .key("topbar-project-pill")
        .h(28.0)
        .px(10.0)
        .center_y()
        .gap(8.0)
        .radius(999.0)
        .fill(p.bg_panel)
        .border(1.0, p.border)
        .child(text("▸").font(TextStyle::new(12.0, 700.0)).color(p.accent))
        .child(
            text(props.project_name.unwrap_or("Selt").to_string())
                .font(TextStyle::new(12.0, 500.0))
                .color(p.text)
                .truncate(),
        );

    if let Some(branch) = props.branch {
        project_pill = project_pill.child(
            el().px(6.0)
                .h(18.0)
                .center()
                .radius(999.0)
                .fill(p.bg_raised)
                .border(1.0, p.border)
                .child(text(branch.to_string()).font(mono).color(p.text_dim)),
        );
    }

    let left_cluster = row()
        .grow(1.0)
        .min_w(0.0)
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
        .child(project_pill);

    let on_open_palette = hooks.on_open_palette.clone();
    let omnibar = row()
        .key("topbar-omnibar")
        .role("button")
        .label("Search files or run command")
        .focusable(true)
        .grow(1.0)
        .min_w(200.0)
        .max_w(420.0)
        .h(30.0)
        .px(10.0)
        .center_y()
        .gap(8.0)
        .radius(8.0)
        .fill(p.bg_panel)
        .hover(p.bg_raised)
        .border(1.0, p.border)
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
                .border(1.0, p.border)
                .child(text("⌘K").font(mono).color(p.text_dim).a11y_hidden()),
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
        .center_y()
        .gap(7.0)
        .radius(999.0)
        .fill(if props.attention_open {
            p.bg_raised
        } else {
            p.bg_panel
        })
        .hover(p.bg_raised)
        .border(
            1.0,
            if has_attention || props.attention_open {
                p.yellow
            } else {
                p.border
            },
        )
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

    let right_cluster = row()
        .grow(1.0)
        .min_w(0.0)
        .center_y()
        .justify_end()
        .gap(8.0)
        .child(attention_pill)
        .child(icon_btn(
            "topbar-toggle-preview",
            "◫",
            "Toggle Web Preview",
            props.show_preview,
            p,
            hooks.on_toggle_preview.clone(),
        ))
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
            "☼",
            "Settings and themes",
            props.settings_open,
            p,
            hooks.on_toggle_settings.clone(),
        ));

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

    row()
        .key("topbar")
        .w_full()
        .h(TOPBAR_HEIGHT + pt)
        .pt(pt)
        .pl(pl)
        .pr(pr)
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
    if !props.attention_open && !props.settings_open {
        return None;
    }
    let on_close = hooks.on_close_popovers.clone();

    let card = if props.attention_open {
        let mut list = col()
            .w_full()
            .gap(8.0)
            .max_h(340.0)
            .scroll(ScrollSpec::default());
        if props.attention_items.is_empty() {
            list = list.child(
                text("All clear — no blocked sessions or failed checks.")
                    .font(type_::BODY)
                    .color(p.text_dim),
            );
        } else {
            for item in props.attention_items {
                list = list.child(
                    col()
                        .w_full()
                        .padding(8.0)
                        .gap(4.0)
                        .radius(8.0)
                        .fill(p.bg_raised)
                        .border(1.0, p.border)
                        .child(
                            text(item.terminal_id.clone())
                                .font(TextStyle::new(11.0, 600.0).mono())
                                .color(p.yellow),
                        )
                        .child(text(item.summary.clone()).font(type_::BODY).color(p.text)),
                );
            }
        }
        col()
            .key("attention-popover")
            .role("dialog")
            .label("Attention")
            .w(340.0)
            .padding(12.0)
            .gap(10.0)
            .radius(12.0)
            .fill(p.bg_panel)
            .border(1.0, p.border)
            .child(
                row()
                    .w_full()
                    .center_y()
                    .justify_between()
                    .child(
                        text("Attention")
                            .font(TextStyle::new(12.5, 600.0))
                            .color(p.text),
                    )
                    .child(
                        text(format!("{} items", props.attention_count))
                            .font(TextStyle::new(10.5, 500.0).mono())
                            .color(if props.attention_count > 0 {
                                p.yellow
                            } else {
                                p.text_dim
                            }),
                    ),
            )
            .child(list)
    } else {
        let theme_pills =
            ThemeId::ALL
                .into_iter()
                .fold(row().w_full().gap(6.0).flex_wrap(), |r, id| {
                    r.child(option_pill(
                        theme_key(id),
                        id.label(),
                        props.theme == id,
                        id,
                        p,
                        hooks.on_select_theme.clone(),
                    ))
                });

        let layout_choices = [
            TerminalLayout::Left,
            TerminalLayout::Right,
            TerminalLayout::Top,
            TerminalLayout::Bottom,
        ];
        let layout_pills =
            layout_choices
                .into_iter()
                .fold(row().w_full().gap(6.0).flex_wrap(), |r, lay| {
                    r.child(option_pill(
                        layout_key(lay),
                        lay.label(),
                        props.layout == lay,
                        lay,
                        p,
                        hooks.on_select_layout.clone(),
                    ))
                });

        col()
            .key("settings-popover")
            .role("dialog")
            .label("Settings")
            .w(288.0)
            .padding(12.0)
            .gap(12.0)
            .radius(12.0)
            .fill(p.bg_panel)
            .border(1.0, p.border)
            .child(
                col()
                    .w_full()
                    .gap(6.0)
                    .child(text("THEME").font(type_::SECTION).color(p.text_dim))
                    .child(theme_pills),
            )
            .child(
                col()
                    .w_full()
                    .gap(6.0)
                    .child(
                        text("TERMINAL LAYOUT")
                            .font(type_::SECTION)
                            .color(p.text_dim),
                    )
                    .child(layout_pills),
            )
    };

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
            .child(card.modal_tx(true, move |s: &mut S, tx: &mut Tx| on_close(s, tx))),
    )
}
