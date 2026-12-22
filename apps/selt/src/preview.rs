//! Mineral Precision Web Preview pane for `apps/selt`.

use std::collections::HashMap;
use std::rc::Rc;

use rune::tok::{TextStyle, radius, type_};
use rune::{
    Align, Color, Cursor, El, KeyEvent, Mods, Phase, Pixels, ScrollSpec, SurfaceFit, SurfacePlace,
    TextEdit, Tx, col, el, row, spacer, text, text_input,
};
use selt_runtime::preview::{PreviewSession, WebPreviewManager};
use selt_shared::web_preview::{
    HandoffDecision, PREVIEW_MOD_ALT, PREVIEW_MOD_CTRL, PREVIEW_MOD_META, PREVIEW_MOD_SHIFT,
    PickKind, PreviewCursor, PreviewMouseButton, PreviewPointerPhase, WebPreviewViewport,
};

use crate::app::{PreviewDrawerTab, RightPaneTier};
use crate::theme::SeltPalette;

pub type PreviewTxHook<S> = Rc<dyn Fn(&mut S, &mut Tx)>;
pub type PreviewIdxHook<S> = Rc<dyn Fn(&mut S, usize, &mut Tx)>;
pub type PreviewTabMenuHook<S> = Rc<dyn Fn(&mut S, usize, f32, f32, &mut Tx)>;
pub type PreviewStrHook<S> = Rc<dyn Fn(&mut S, &str, &mut Tx)>;
pub type PreviewPointerHook<S> =
    Rc<dyn Fn(&mut S, PreviewPointerPhase, i32, i32, u32, PreviewMouseButton, u32, &mut Tx)>;
pub type PreviewKeyHook<S> = Rc<dyn Fn(&mut S, &KeyEvent, &mut Tx) -> bool>;
pub type PreviewMenuHook<S> = Rc<dyn Fn(&mut S, f32, f32, &mut Tx)>;
pub type PreviewWheelHook<S> =
    Rc<dyn Fn(&mut S, f32, f32, [f32; 2], (u32, u32), (u32, u32), f32, u32, &mut Tx)>;
pub type PreviewHoverHook<S> = Rc<dyn Fn(&mut S, Option<(i32, i32)>, u32, &mut Tx)>;
pub type PreviewLayoutHook<S> = Rc<dyn Fn(&mut S, [f32; 2], f32, &mut Tx)>;
pub type PreviewDecisionHook<S> = Rc<dyn Fn(&mut S, HandoffDecision, &mut Tx)>;
pub type PreviewDrawerTabHook<S> = Rc<dyn Fn(&mut S, PreviewDrawerTab, &mut Tx)>;
pub type PreviewEditMutHook<S> = Rc<dyn Fn(&mut S) -> &mut TextEdit>;

pub struct PreviewProps<'a> {
    pub previews: &'a WebPreviewManager,
    pub pixels: &'a HashMap<String, Pixels>,
    pub url_edit: &'a TextEdit,
    pub note_edit: &'a TextEdit,
    pub errors_note_edit: &'a TextEdit,
    pub errors_open: bool,
    pub more_open: bool,
    pub include_errors: bool,
    pub inspect_drag: Option<(i32, i32, i32, i32)>,
    pub drawer_tab: PreviewDrawerTab,
    pub drawer_filter: &'a TextEdit,
    pub confirm_clear_site: Option<&'a str>,
    pub expanded_log: Option<usize>,
    pub expanded: bool,
    pub is_high_contrast: bool,
    pub tier: RightPaneTier,
    pub pane_height: f32,
}

#[derive(Clone)]
pub struct PreviewHooks<S: 'static> {
    pub on_focus_pane: PreviewTxHook<S>,
    pub on_activate_tab: PreviewIdxHook<S>,
    pub on_close_tab: PreviewIdxHook<S>,
    pub on_tab_context_menu: PreviewTabMenuHook<S>,
    pub on_new_tab: PreviewStrHook<S>,
    pub on_toggle_expand: PreviewTxHook<S>,
    pub on_minimize: PreviewTxHook<S>,
    pub get_url_mut: PreviewEditMutHook<S>,
    pub on_navigate: PreviewTxHook<S>,
    pub on_back: PreviewTxHook<S>,
    pub on_forward: PreviewTxHook<S>,
    pub on_reload: PreviewTxHook<S>,
    pub on_stop_loading: PreviewTxHook<S>,
    pub on_restart_sidecar: PreviewTxHook<S>,
    pub on_cycle_viewport: PreviewTxHook<S>,
    pub on_toggle_inspect: PreviewTxHook<S>,
    pub on_toggle_errors: PreviewTxHook<S>,
    pub on_toggle_more: PreviewTxHook<S>,
    pub on_clear_session: PreviewTxHook<S>,
    pub on_toggle_private: PreviewTxHook<S>,
    pub on_resolve_handoff: PreviewDecisionHook<S>,
    pub on_canvas_pointer: PreviewPointerHook<S>,
    pub on_canvas_drag_cancel: PreviewTxHook<S>,
    pub on_canvas_key: PreviewKeyHook<S>,
    pub on_canvas_context_menu: PreviewMenuHook<S>,
    pub on_canvas_wheel: PreviewWheelHook<S>,
    pub on_canvas_hover: PreviewHoverHook<S>,
    pub on_canvas_layout: PreviewLayoutHook<S>,
    pub get_note_mut: PreviewEditMutHook<S>,
    pub on_toggle_include_errors: PreviewTxHook<S>,
    pub on_send_selection: PreviewTxHook<S>,
    pub on_dismiss_selection: PreviewTxHook<S>,
    pub on_select_drawer_tab: PreviewDrawerTabHook<S>,
    pub get_drawer_filter_mut: PreviewEditMutHook<S>,
    pub on_toggle_expand_log: PreviewIdxHook<S>,
    pub on_copy_log_line: PreviewStrHook<S>,
    pub on_copy_all_logs: PreviewTxHook<S>,
    pub get_errors_note_mut: PreviewEditMutHook<S>,
    pub on_send_errors: PreviewTxHook<S>,
    pub on_clear_errors: PreviewTxHook<S>,
}

pub(crate) fn mods_to_preview_bits(mods: Mods) -> u32 {
    let mut bits = 0u32;
    if mods.shift {
        bits |= PREVIEW_MOD_SHIFT;
    }
    if mods.ctrl {
        bits |= PREVIEW_MOD_CTRL;
    }
    if mods.alt {
        bits |= PREVIEW_MOD_ALT;
    }
    if mods.logo {
        bits |= PREVIEW_MOD_META;
    }
    bits
}

pub(crate) fn preview_cursor_to_rune(cursor: PreviewCursor) -> Cursor {
    match cursor {
        PreviewCursor::Default => Cursor::Default,
        PreviewCursor::Pointer => Cursor::Pointer,
        PreviewCursor::Text => Cursor::Text,
        PreviewCursor::Crosshair => Cursor::Crosshair,
        PreviewCursor::Move => Cursor::Move,
        PreviewCursor::Grab => Cursor::Grab,
        PreviewCursor::Grabbing => Cursor::Grabbing,
        PreviewCursor::NotAllowed => Cursor::NotAllowed,
        PreviewCursor::Wait => Cursor::Wait,
        PreviewCursor::Progress => Cursor::Progress,
        PreviewCursor::EwResize => Cursor::ResizeEw,
        PreviewCursor::NsResize => Cursor::ResizeNs,
        PreviewCursor::NeswResize => Cursor::ResizeNesw,
        PreviewCursor::NwseResize => Cursor::ResizeNwse,
        PreviewCursor::ZoomIn => Cursor::ZoomIn,
        PreviewCursor::ZoomOut => Cursor::ZoomOut,
    }
}

pub(crate) fn map_canvas_point(
    canvas: [f32; 2],
    frame: (u32, u32),
    viewport: (u32, u32),
    pt: [f32; 2],
    scale: f32,
    clamped: bool,
) -> Option<(i32, i32)> {
    if frame.0 == 0 || frame.1 == 0 || canvas[0] <= 0.0 || canvas[1] <= 0.0 {
        return None;
    }
    let scale = if scale.is_finite() && scale > 0.0 {
        scale
    } else {
        1.0
    };
    let [sx, sy] = if clamped {
        SurfaceFit::Fit.source_point_clamped_scaled(
            SurfacePlace::default(),
            canvas,
            frame,
            pt,
            scale,
        )?
    } else {
        SurfaceFit::Fit.source_point_scaled(SurfacePlace::default(), canvas, frame, pt, scale)?
    };
    Some((
        (sx * viewport.0 as f32 / frame.0 as f32).round() as i32,
        (sy * viewport.1 as f32 / frame.1 as f32).round() as i32,
    ))
}

#[allow(clippy::too_many_arguments)]
fn viewport_rect_to_canvas(
    cw: f32,
    ch: f32,
    vw: u32,
    vh: u32,
    x: i32,
    y: i32,
    w: u32,
    h: u32,
) -> (f32, f32, f32, f32) {
    let sx = cw / (vw as f32).max(1.0);
    let sy = ch / (vh as f32).max(1.0);
    let fit = sx.min(sy).max(0.01);
    let dw = (vw as f32) * fit;
    let dh = (vh as f32) * fit;
    let pad_x = ((cw - dw) * 0.5).max(0.0);
    let pad_y = ((ch - dh) * 0.5).max(0.0);
    (
        pad_x + (x.max(0) as f32) * fit,
        pad_y + (y.max(0) as f32) * fit,
        (w.max(2) as f32) * fit,
        (h.max(2) as f32) * fit,
    )
}

#[derive(Clone, Copy)]
enum BtnTone {
    Neutral,
    Active,
    Primary,
    Danger,
}

#[allow(clippy::too_many_arguments)]
fn preview_btn<S: 'static>(
    key: &'static str,
    label: &str,
    a11y_label: &'static str,
    tooltip: &str,
    tone: BtnTone,
    checked: Option<bool>,
    disabled: bool,
    hc: bool,
    p: SeltPalette,
    on_press: PreviewTxHook<S>,
) -> El {
    let (fill, border, fg, hover) = match tone {
        BtnTone::Neutral => (
            Color::TRANSPARENT,
            if hc { p.border } else { Color::TRANSPARENT },
            p.text_dim,
            p.bg_hover,
        ),
        BtnTone::Active => (
            p.bg_raised,
            if hc { p.accent } else { Color::TRANSPARENT },
            p.accent,
            p.bg_hover,
        ),
        BtnTone::Primary => (
            p.accent,
            Color::TRANSPARENT,
            p.on_accent,
            p.accent.alpha(0.88),
        ),
        BtnTone::Danger => (
            p.red.alpha(0.14),
            if hc { p.red } else { Color::TRANSPARENT },
            p.red,
            p.red.alpha(0.24),
        ),
    };
    let mut base = el()
        .key(key)
        .role("button")
        .label(a11y_label)
        .help(tooltip)
        .disabled(disabled)
        .h(26.0)
        .px(8.0)
        .shrink_by(0.0)
        .center()
        .radius(6.0)
        .fill(if disabled { Color::TRANSPARENT } else { fill })
        .border(
            1.0,
            if disabled && !hc {
                Color::TRANSPARENT
            } else if disabled {
                p.border.alpha(0.45)
            } else {
                border
            },
        )
        .child(
            text(label.to_string())
                .font(TextStyle::new(
                    11.5,
                    if matches!(tone, BtnTone::Primary) {
                        600.0
                    } else {
                        500.0
                    },
                ))
                .color(if disabled { p.text_dim.alpha(0.45) } else { fg })
                .a11y_hidden(),
        );
    if let Some(is_checked) = checked {
        base = base.checked(is_checked);
    }
    if !disabled {
        base = base
            .focusable(true)
            .cursor(Cursor::Pointer)
            .hover(hover)
            .on_press(move |s: &mut S, tx: &mut Tx| on_press(s, tx));
    }
    base
}

fn push_btn<S: 'static>(
    key: &'static str,
    label: &str,
    tooltip: &'static str,
    disabled: bool,
    hc: bool,
    p: SeltPalette,
    on_press: PreviewTxHook<S>,
) -> El {
    preview_btn(
        key,
        label,
        tooltip,
        tooltip,
        BtnTone::Neutral,
        None,
        disabled,
        hc,
        p,
        on_press,
    )
}

#[allow(clippy::too_many_arguments)]
fn toggle_btn<S: 'static>(
    key: &'static str,
    label: &str,
    a11y_label: &'static str,
    tooltip: &str,
    active: bool,
    disabled: bool,
    hc: bool,
    p: SeltPalette,
    on_press: PreviewTxHook<S>,
) -> El {
    preview_btn(
        key,
        label,
        a11y_label,
        tooltip,
        if active {
            BtnTone::Active
        } else {
            BtnTone::Neutral
        },
        Some(active),
        disabled,
        hc,
        p,
        on_press,
    )
}

#[allow(clippy::too_many_arguments)]
fn note_input<S: 'static>(
    key: &'static str,
    label: &'static str,
    placeholder: &'static str,
    edit: &TextEdit,
    p: SeltPalette,
    get_mut: PreviewEditMutHook<S>,
    on_submit: PreviewTxHook<S>,
    on_focus_pane: PreviewTxHook<S>,
) -> El {
    text_input(edit, TextStyle::new(11.5, 400.0))
        .key(key)
        .label(label)
        .single_line()
        .align_y(Align::Center)
        .grow(1.0)
        .min_w(0.0)
        .h(28.0)
        .px(8.0)
        .radius(6.0)
        .fill(p.bg)
        .border(1.0, if edit.focused { p.accent } else { p.border })
        .color(p.text)
        .placeholder(placeholder, p.text_dim)
        .on_edit(move |s: &mut S| get_mut(s))
        .on_input_change(move |s: &mut S, tx: &mut Tx| on_focus_pane(s, tx))
        .on_submit(move |s: &mut S, tx: &mut Tx| on_submit(s, tx))
}

fn tab_host_label(url: &str) -> String {
    if let Some((_, rest)) = url.split_once("://") {
        let host = rest.split(['/', '?', '#']).next().unwrap_or(rest);
        if !host.is_empty() {
            return host.to_string();
        }
    }
    "web preview".to_string()
}

fn tab_display_label(session: &PreviewSession) -> String {
    let title = session.state.title.trim();
    if !title.is_empty() && title != "about:blank" {
        title.to_string()
    } else {
        tab_host_label(&session.state.url)
    }
}

fn log_line_color(tab: PreviewDrawerTab, line: &str, p: SeltPalette) -> Color {
    if tab == PreviewDrawerTab::Errors {
        return p.red;
    }
    let lower = line.to_ascii_lowercase();
    if lower.contains("[error]")
        || lower.contains("uncaught")
        || lower.contains(" 500")
        || lower.contains(" 502")
        || lower.contains(" 503")
        || lower.contains(" 504")
        || lower.contains(" 404")
        || lower.contains(" 401")
        || lower.contains(" 403")
        || lower.contains("failed")
    {
        p.red
    } else if lower.contains("[warn]") || lower.contains("warning") || lower.contains(" 30") {
        p.yellow
    } else {
        p.text
    }
}

#[allow(clippy::too_many_arguments)]
fn drawer_tab_btn<S: 'static>(
    key: &'static str,
    label: &'static str,
    count: usize,
    tab: PreviewDrawerTab,
    active: bool,
    is_error_badge: bool,
    p: SeltPalette,
    on_select: PreviewDrawerTabHook<S>,
) -> El {
    let (pill_bg, pill_fg) = if active {
        (p.accent.alpha(0.16), p.accent)
    } else if is_error_badge && count > 0 {
        (p.red.alpha(0.14), p.red)
    } else {
        (p.bg_raised, p.text_dim)
    };
    row()
        .key(key)
        .role("tab")
        .label(format!("{label} ({count})"))
        .checked(active)
        .focusable(true)
        .h(34.0)
        .px(2.0)
        .shrink_by(0.0)
        .center_y()
        .gap(6.0)
        .cursor(Cursor::Pointer)
        .hover(if active {
            Color::TRANSPARENT
        } else {
            p.bg_hover.alpha(0.45)
        })
        .border_sides(
            [0.0, 0.0, 2.0, 0.0],
            if active { p.accent } else { Color::TRANSPARENT },
        )
        .on_press(move |s: &mut S, tx: &mut Tx| on_select(s, tab, tx))
        .child(
            text(label)
                .font(TextStyle::new(12.0, if active { 600.0 } else { 500.0 }))
                .color(if active { p.text } else { p.text_dim })
                .a11y_hidden(),
        )
        .child(
            el().h(18.0)
                .px(6.0)
                .center()
                .radius(999.0)
                .fill(pill_bg)
                .child(
                    text(count.to_string())
                        .font(TextStyle::new(11.0, 500.0).mono())
                        .color(pill_fg)
                        .a11y_hidden(),
                ),
        )
}

#[allow(clippy::too_many_arguments)]
fn overlay_card<S: 'static>(
    key: &'static str,
    copy_key: &'static str,
    title: &str,
    body: &str,
    accent: Color,
    cta: El,
    compact: bool,
    p: SeltPalette,
) -> El {
    let copy_payload = format!("{title}\n{body}");
    let actions = row()
        .w_full()
        .min_w(0.0)
        .pt(4.0)
        .gap(8.0)
        .center_y()
        .scroll_x()
        .scroll_x_wheel(true)
        .child(spacer())
        .child(crate::copy_button::copy_text_button::<S>(
            copy_key,
            "Copy error",
            "Copy error message",
            copy_payload,
            p,
        ))
        .child(cta);
    el().key(key)
        .absolute(0.0, 0.0)
        .w_full()
        .h_full()
        .fill(p.bg.alpha(0.92))
        .scroll(ScrollSpec::default())
        .child(
            col()
                .w_full()
                .min_h_frac(1.0)
                .center()
                .padding(if compact { 12.0 } else { 20.0 })
                .child(
                    col()
                        .w_full()
                        .max_w(400.0)
                        .min_w(0.0)
                        .padding(if compact { 14.0 } else { 18.0 })
                        .gap(10.0)
                        .radius(radius::LG)
                        .continuous_corners()
                        .clip_rounded(radius::LG)
                        .fill(p.bg_panel)
                        .border(1.0, accent.alpha(0.35))
                        .child(
                            text(title.to_string())
                                .font(TextStyle::new(13.5, 600.0))
                                .color(p.text)
                                .w_full()
                                .min_w(0.0)
                                .wrap(),
                        )
                        .child(
                            text(body.to_string())
                                .font(TextStyle::new(11.5, 400.0))
                                .color(p.text_dim)
                                .w_full()
                                .min_w(0.0)
                                .wrap_anywhere(),
                        )
                        .child(actions),
                ),
        )
}

pub fn web_preview_pane<S: 'static>(
    props: PreviewProps<'_>,
    p: SeltPalette,
    hooks: &PreviewHooks<S>,
) -> El {
    let hc = props.is_high_contrast;
    let active = props.previews.active_session();
    let active_idx = props.previews.active_index();
    let active_id = active.map(|s| s.state.preview_id.as_str());

    // 1. Tab header (42px, matching editor-tabs & terminal-tabs)
    let mut tabs_row = row().h_full().center_y().gap(2.0);

    let is_compact = props.tier.is_compact();
    let is_wide = props.tier.is_wide();
    for idx in props.previews.visible_session_indices() {
        let session = &props.previews.sessions()[idx];
        let is_active = active_idx == Some(idx);
        let on_activate = hooks.on_activate_tab.clone();
        let on_close = hooks.on_close_tab.clone();
        let on_mid_close = hooks.on_close_tab.clone();
        let on_tab_menu = hooks.on_tab_context_menu.clone();
        let is_tab_private = session.state.private;
        let is_tab_loading = session.state.loading;
        let has_inactive_handoff = !is_active && session.state.handoff.is_some();
        let label = tab_display_label(session);
        let tooltip = format!("{label}\n{}", session.state.url);

        let mut tab_el = row()
            .key(format!("preview-tab-{idx}"))
            .role("tab")
            .label(if is_tab_private {
                format!("Private: {label}")
            } else {
                label.clone()
            })
            .help(tooltip)
            .checked(is_active)
            .focusable(true)
            .h_full()
            .max_w(if is_compact { 112.0 } else { 168.0 })
            .shrink_by(0.0)
            .pl(10.0)
            .pr(4.0)
            .center_y()
            .gap(6.0)
            .cursor(Cursor::Pointer)
            .on_press(move |s: &mut S, tx: &mut Tx| on_activate(s, idx, tx))
            .on_middle_press(move |s: &mut S, tx: &mut Tx| on_mid_close(s, idx, tx))
            .on_secondary_press(move |s: &mut S, press, tx| {
                on_tab_menu(s, idx, press.x, press.y, tx);
            });

        if has_inactive_handoff {
            tab_el = tab_el.child(
                el().key(format!("preview-tab-handoff-dot-{idx}"))
                    .size(6.0, 6.0)
                    .shrink_by(0.0)
                    .radius(3.0)
                    .fill(p.yellow)
                    .a11y_hidden(),
            );
        } else if is_tab_loading {
            tab_el = tab_el.child(
                text("◌")
                    .key(format!("preview-tab-loading-{idx}"))
                    .font(TextStyle::new(10.5, 600.0))
                    .color(p.accent)
                    .shrink_by(0.0)
                    .a11y_hidden(),
            );
        }

        if is_tab_private {
            tab_el = tab_el.child(
                el().key(format!("preview-tab-private-badge-{idx}"))
                    .h(16.0)
                    .px(5.0)
                    .shrink_by(0.0)
                    .center()
                    .radius(4.0)
                    .fill(p.accent.alpha(0.14))
                    .child(
                        text("Private")
                            .font(TextStyle::new(9.5, 600.0))
                            .color(p.accent)
                            .a11y_hidden(),
                    ),
            );
        }

        let body = tab_el.child(
            text(label)
                .font(TextStyle::new(12.0, if is_active { 600.0 } else { 500.0 }))
                .color(if is_active { p.text } else { p.text_dim })
                .min_w(0.0)
                .truncate()
                .a11y_hidden(),
        );
        let close_btn = el()
            .key(format!("preview-tab-close-{idx}"))
            .role("button")
            .label("Close preview")
            .help("Close tab")
            .focusable(true)
            .size(18.0, 18.0)
            .mr(4.0)
            .shrink_by(0.0)
            .center()
            .radius(4.0)
            .cursor(Cursor::Pointer)
            .hover(p.bg_raised)
            .on_press(move |s: &mut S, tx: &mut Tx| on_close(s, idx, tx))
            .child(
                text("×")
                    .font(TextStyle::new(12.0, 400.0))
                    .color(if is_active {
                        p.text_dim
                    } else {
                        p.text_dim.alpha(0.55)
                    })
                    .a11y_hidden(),
            );
        let wrap = row()
            .key(format!("preview-tab-wrap-{idx}"))
            .h_full()
            .shrink_by(0.0)
            .center_y()
            .gap(1.0)
            .fill(if is_active {
                p.accent.alpha(0.04)
            } else {
                Color::TRANSPARENT
            })
            .hover(if is_active {
                p.accent.alpha(0.04)
            } else {
                p.bg_hover.alpha(0.55)
            })
            .border_sides(
                [0.0, 0.0, 2.0, 0.0],
                if is_active {
                    p.accent
                } else {
                    Color::TRANSPARENT
                },
            )
            .child(body)
            .child(close_btn);
        tabs_row = tabs_row.child(wrap);
    }

    let on_new = hooks.on_new_tab.clone();
    let on_min = hooks.on_minimize.clone();
    let tabs_scroll = row()
        .key("preview-tabs-scroll")
        .grow(1.0)
        .min_w(0.0)
        .h_full()
        .center_y()
        .scroll_x()
        .scroll_x_wheel(true)
        .child(tabs_row);

    let header = row()
        .key("preview-tabs")
        .w_full()
        .h(42.0)
        .pl(10.0)
        .pr(8.0)
        .center_y()
        .gap(6.0)
        .fill(p.bg_panel)
        .border_sides([0.0, 0.0, 1.0, 0.0], p.border.alpha(0.55))
        .child(tabs_scroll)
        .child(push_btn(
            "preview-new-tab",
            "+",
            "New preview tab",
            false,
            hc,
            p,
            Rc::new(move |s: &mut S, tx: &mut Tx| on_new(s, "http://localhost:3000", tx)),
        ))
        .child(toggle_btn(
            "preview-expand-toggle",
            if props.expanded { "⤡" } else { "⤢" },
            if props.expanded {
                "Restore split view"
            } else {
                "Expand preview"
            },
            if props.expanded {
                "Restore agent panel"
            } else {
                "Expand preview (hide agent panel)"
            },
            props.expanded,
            false,
            hc,
            p,
            hooks.on_toggle_expand.clone(),
        ))
        .child(push_btn(
            "preview-minimize",
            "–",
            "Minimize preview",
            false,
            hc,
            p,
            on_min,
        ));

    // 2. Navigation & inspector bar (40px, single decluttered row + quiet overflow strip)
    let can_back = active.is_some_and(|s| s.state.can_go_back);
    let can_forward = active.is_some_and(|s| s.state.can_go_forward);
    let has_active = active.is_some();
    let is_loading = active.is_some_and(|s| s.state.loading);
    let is_inspect = active.is_some_and(|s| s.state.inspect);
    let is_private = active.is_some_and(|s| s.state.private);
    let error_count = active.map_or(0, |s| s.errors.len());
    let viewport_label = format!(
        "{} ▾",
        active.map_or("Desktop", |s| s.state.viewport.label())
    );
    let is_https = active.is_some_and(|s| s.state.url.starts_with("https://"));
    let confirm_clear = active_id.is_some() && props.confirm_clear_site == active_id;
    let get_url_mut = hooks.get_url_mut.clone();
    let on_nav = hooks.on_navigate.clone();
    let on_focus_url = hooks.on_focus_pane.clone();
    let on_focus_url_edit = hooks.on_focus_pane.clone();

    let url_box = row()
        .key("preview-url")
        .grow(1.0)
        .min_w(72.0)
        .h(26.0)
        .px(if is_wide { 10.0 } else { 8.0 })
        .center_y()
        .gap(6.0)
        .radius(6.0)
        .fill(p.bg)
        .border(
            1.0,
            if props.url_edit.focused {
                p.accent
            } else {
                p.border.alpha(0.55)
            },
        )
        .on_press(move |s: &mut S, tx: &mut Tx| {
            on_focus_url(s, tx);
            tx.focus("preview-url-input", false);
        })
        .child(
            text(if is_https { "●" } else { "○" })
                .font(TextStyle::new(10.0, 600.0))
                .color(if is_https { p.green } else { p.text_dim })
                .shrink_by(0.0)
                .a11y_hidden(),
        )
        .child(
            text_input(props.url_edit, TextStyle::new(11.5, 400.0).mono())
                .key("preview-url-input")
                .label("Preview URL")
                .single_line()
                .align_y(Align::Center)
                .grow(1.0)
                .min_w(0.0)
                .color(p.text)
                .placeholder("http://localhost:3000 or https://...", p.text_dim)
                .on_edit(move |s: &mut S| get_url_mut(s))
                .on_input_change(move |s: &mut S, tx: &mut Tx| on_focus_url_edit(s, tx))
                .on_submit(move |s: &mut S, tx: &mut Tx| on_nav(s, tx)),
        );

    let devtools_label = if error_count > 0 {
        format!("DevTools {error_count}")
    } else {
        "DevTools".to_string()
    };

    let nav_back = push_btn(
        "preview-back",
        "←",
        "Back",
        !can_back,
        hc,
        p,
        hooks.on_back.clone(),
    );
    let nav_forward = push_btn(
        "preview-forward",
        "→",
        "Forward",
        !can_forward,
        hc,
        p,
        hooks.on_forward.clone(),
    );
    let nav_reload = if is_loading {
        push_btn(
            "preview-reload",
            "✕",
            "Stop loading (Esc)",
            !has_active,
            hc,
            p,
            hooks.on_stop_loading.clone(),
        )
    } else {
        push_btn(
            "preview-reload",
            "↻",
            "Reload preview",
            !has_active,
            hc,
            p,
            hooks.on_reload.clone(),
        )
    };
    let inspect_btn = toggle_btn(
        "preview-inspect",
        "Inspect",
        "Toggle element inspector",
        if is_inspect {
            "Stop inspecting (Esc)"
        } else {
            "Inspect element or drag a region"
        },
        is_inspect,
        !has_active,
        hc,
        p,
        hooks.on_toggle_inspect.clone(),
    );
    let viewport_btn = preview_btn(
        "preview-viewport",
        &viewport_label,
        "Cycle viewport preset (Desktop / Tablet / Mobile)",
        "Cycle viewport preset (Desktop / Tablet / Mobile)",
        if active.is_some_and(|s| s.state.viewport != WebPreviewViewport::Desktop) {
            BtnTone::Active
        } else {
            BtnTone::Neutral
        },
        None,
        !has_active,
        hc,
        p,
        hooks.on_cycle_viewport.clone(),
    );
    let devtools_btn = preview_btn(
        "preview-errors-toggle",
        &devtools_label,
        "Toggle preview console and errors drawer",
        "Toggle Errors / Console / Network drawer",
        if error_count > 0 && !props.errors_open {
            BtnTone::Danger
        } else if props.errors_open {
            BtnTone::Active
        } else {
            BtnTone::Neutral
        },
        Some(props.errors_open),
        !has_active,
        hc,
        p,
        hooks.on_toggle_errors.clone(),
    );
    let more_btn = toggle_btn(
        "preview-more-toggle",
        "•••",
        "More preview actions",
        "More preview actions",
        props.more_open,
        false,
        hc,
        p,
        hooks.on_toggle_more.clone(),
    );

    let toolbar = row()
        .key("preview-toolbar")
        .w_full()
        .min_w(0.0)
        .min_h(40.0)
        .px(8.0)
        .py(6.0)
        .center_y()
        .gap(6.0)
        .flex_wrap()
        .fill(p.bg_panel)
        .child(
            row()
                .grow(1.0)
                .min_w(190.0)
                .max_w_full()
                .center_y()
                .gap(4.0)
                .child(nav_back)
                .child(nav_forward)
                .child(nav_reload)
                .child(url_box),
        )
        .child(
            row()
                .key("preview-toolbar-actions")
                .max_w_full()
                .min_w(0.0)
                .center_y()
                .gap(4.0)
                .flex_wrap()
                .child(inspect_btn)
                .child(viewport_btn)
                .child(devtools_btn)
                .child(more_btn),
        );

    let mut pane = col()
        .key("web-preview-pane")
        .grow(1.0)
        .min_w(0.0)
        .min_h(0.0)
        .h_full()
        .fill(p.bg)
        .border(1.0, p.border)
        .radius(radius::LG)
        .continuous_corners()
        .clip_rounded(radius::LG)
        .child(header)
        .child(toolbar)
        .child(
            el().key("preview-toolbar-div")
                .w_full()
                .h(1.0)
                .fill(p.border.alpha(0.55)),
        );

    if props.more_open {
        let mut more_bar = row()
            .key("preview-more-bar")
            .w_full()
            .min_w(0.0)
            .px(10.0)
            .py(6.0)
            .center_y()
            .gap(6.0)
            .flex_wrap()
            .fill(p.bg_panel);
        if is_wide {
            more_bar = more_bar.child(spacer());
        }
        pane = pane
            .child(
                more_bar
                    .child(toggle_btn(
                        "preview-private",
                        "Private",
                        if is_private {
                            "Private tab active (isolated cookies)"
                        } else {
                            "Switch tab to private session"
                        },
                        if is_private {
                            "Private tab active (isolated cookies) — click to use shared browser profile"
                        } else {
                            "Switch tab to private session (no shared cookies)"
                        },
                        is_private,
                        !has_active,
                        hc,
                        p,
                        hooks.on_toggle_private.clone(),
                    ))
                    .child(preview_btn(
                        "preview-clear-site",
                        if confirm_clear {
                            "Confirm clear"
                        } else {
                            "Clear site data"
                        },
                        if is_private {
                            "Clear this private tab's cookies and storage"
                        } else {
                            "Clear cookies and storage for this site"
                        },
                        if confirm_clear {
                            "Click again to confirm clearing cookies and storage"
                        } else if is_private {
                            "Clear this private tab's cookies and storage"
                        } else {
                            "Clear cookies and storage for this site only"
                        },
                        if confirm_clear {
                            BtnTone::Danger
                        } else {
                            BtnTone::Neutral
                        },
                        None,
                        !has_active,
                        hc,
                        p,
                        hooks.on_clear_session.clone(),
                    )),
            )
            .child(
                el().key("preview-more-div")
                    .w_full()
                    .h(1.0)
                    .fill(p.border.alpha(0.55)),
            );
    }

    // 3. Human handoff bar
    if let Some(session) = active
        && let Some(handoff) = &session.state.handoff
    {
        let on_cont = hooks.on_resolve_handoff.clone();
        let on_cancel = hooks.on_resolve_handoff.clone();
        let handoff_actions = row()
            .shrink_by(0.0)
            .center_y()
            .gap(6.0)
            .child(preview_btn(
                "preview-handoff-continue",
                "Continue",
                "Continue after manual handoff",
                "Continue after manual handoff",
                BtnTone::Primary,
                None,
                false,
                hc,
                p,
                Rc::new(move |s: &mut S, tx: &mut Tx| on_cont(s, HandoffDecision::Continue, tx)),
            ))
            .child(push_btn(
                "preview-handoff-cancel",
                "Cancel",
                "Cancel manual handoff",
                false,
                hc,
                p,
                Rc::new(move |s: &mut S, tx: &mut Tx| on_cancel(s, HandoffDecision::Cancel, tx)),
            ));
        let handoff_bar = if is_compact {
            col()
                .key("preview-handoff-bar")
                .w_full()
                .min_w(0.0)
                .px(10.0)
                .py(7.0)
                .gap(6.0)
                .fill(p.yellow.alpha(0.10))
                .child(
                    row()
                        .w_full()
                        .min_w(0.0)
                        .items_start()
                        .gap(8.0)
                        .child(
                            el().mt(5.0)
                                .size(7.0, 7.0)
                                .shrink_by(0.0)
                                .radius(3.5)
                                .fill(p.yellow),
                        )
                        .child(
                            text(handoff.reason.clone())
                                .font(TextStyle::new(11.5, 500.0))
                                .color(p.text)
                                .grow(1.0)
                                .min_w(0.0)
                                .wrap_anywhere(),
                        ),
                )
                .child(
                    row()
                        .w_full()
                        .min_w(0.0)
                        .center_y()
                        .gap(6.0)
                        .flex_wrap()
                        .child(handoff_actions),
                )
        } else {
            row()
                .key("preview-handoff-bar")
                .w_full()
                .min_w(0.0)
                .px(10.0)
                .py(7.0)
                .items_start()
                .gap(8.0)
                .fill(p.yellow.alpha(0.10))
                .child(
                    el().mt(5.0)
                        .size(7.0, 7.0)
                        .shrink_by(0.0)
                        .radius(3.5)
                        .fill(p.yellow),
                )
                .child(
                    text(handoff.reason.clone())
                        .font(TextStyle::new(11.5, 500.0))
                        .color(p.text)
                        .grow(1.0)
                        .min_w(0.0)
                        .wrap_anywhere(),
                )
                .child(handoff_actions)
        };
        pane = pane
            .child(handoff_bar)
            .child(el().w_full().h(1.0).fill(p.yellow.alpha(0.45)));
    }

    // 4. Tabbed DevTools-lite drawer (Errors / Console / Network)
    if let Some(session) = active
        && props.errors_open
    {
        let raw_lines: &[String] = match props.drawer_tab {
            PreviewDrawerTab::Errors => &session.errors,
            PreviewDrawerTab::Console => &session.console_logs,
            PreviewDrawerTab::Network => &session.network_logs,
        };
        let query = props.drawer_filter.text.trim().to_ascii_lowercase();
        let filtered: Vec<(usize, &String)> = raw_lines
            .iter()
            .enumerate()
            .filter(|(_, line)| query.is_empty() || line.to_ascii_lowercase().contains(&query))
            .collect();

        let on_sel_tab = hooks.on_select_drawer_tab.clone();
        let get_filter_mut = hooks.get_drawer_filter_mut.clone();
        let on_copy_all = hooks.on_copy_all_logs.clone();
        let on_clear_errs = hooks.on_clear_errors.clone();

        let drawer_tabs_bar = row()
            .w_full()
            .min_w(0.0)
            .min_h(36.0)
            .px(10.0)
            .center_y()
            .gap(if is_compact { 12.0 } else { 20.0 })
            .flex_wrap()
            .fill(p.bg_panel)
            .border_sides([0.0, 0.0, 1.0, 0.0], p.border.alpha(0.55))
            .child(drawer_tab_btn(
                "preview-drawer-tab-errors",
                "Errors",
                session.errors.len(),
                PreviewDrawerTab::Errors,
                props.drawer_tab == PreviewDrawerTab::Errors,
                true,
                p,
                on_sel_tab.clone(),
            ))
            .child(drawer_tab_btn(
                "preview-drawer-tab-console",
                "Console",
                session.console_logs.len(),
                PreviewDrawerTab::Console,
                props.drawer_tab == PreviewDrawerTab::Console,
                false,
                p,
                on_sel_tab.clone(),
            ))
            .child(drawer_tab_btn(
                "preview-drawer-tab-network",
                "Network",
                session.network_logs.len(),
                PreviewDrawerTab::Network,
                props.drawer_tab == PreviewDrawerTab::Network,
                false,
                p,
                on_sel_tab,
            ));

        let drawer_filter_row = row()
            .w_full()
            .min_w(0.0)
            .px(10.0)
            .center_y()
            .gap(6.0)
            .child(
                text_input(props.drawer_filter, TextStyle::new(11.0, 400.0))
                    .key("preview-drawer-filter")
                    .label("Filter preview logs")
                    .single_line()
                    .align_y(Align::Center)
                    .grow(1.0)
                    .min_w(60.0)
                    .h(26.0)
                    .px(8.0)
                    .radius(6.0)
                    .fill(p.bg)
                    .border(
                        1.0,
                        if props.drawer_filter.focused {
                            p.accent
                        } else {
                            p.border
                        },
                    )
                    .color(p.text)
                    .placeholder("Filter...", p.text_dim)
                    .on_edit(move |s: &mut S| get_filter_mut(s))
                    .on_input_change({
                        let on_focus = hooks.on_focus_pane.clone();
                        move |s: &mut S, tx: &mut Tx| on_focus(s, tx)
                    }),
            )
            .child(push_btn(
                "preview-drawer-copy-all",
                "Copy all",
                "Copy visible log lines",
                filtered.is_empty(),
                hc,
                p,
                on_copy_all,
            ));

        let drawer_list_max_h = if props.pane_height > 0.0 {
            (props.pane_height * 0.28).clamp(72.0, 160.0)
        } else {
            130.0
        };
        let mut list = col()
            .w_full()
            .gap(3.0)
            .max_h(drawer_list_max_h)
            .scroll(ScrollSpec::default());
        if filtered.is_empty() {
            let empty_msg = if !raw_lines.is_empty() {
                "No log lines match the current filter."
            } else {
                match props.drawer_tab {
                    PreviewDrawerTab::Errors => "No preview errors captured.",
                    PreviewDrawerTab::Console => "No console output captured.",
                    PreviewDrawerTab::Network => "No network entries captured.",
                }
            };
            list = list.child(text(empty_msg).font(type_::LABEL).color(p.text_dim));
        } else {
            for (orig_idx, line) in filtered {
                let expanded = props.expanded_log == Some(orig_idx);
                let on_expand = hooks.on_toggle_expand_log.clone();
                let on_copy = hooks.on_copy_log_line.clone();
                let line_copy = line.clone();
                let line_color = log_line_color(props.drawer_tab, line, p);
                let mut line_text = text(line.clone())
                    .font(TextStyle::new(11.0, 400.0).mono())
                    .color(line_color)
                    .grow(1.0)
                    .min_w(0.0);
                if expanded {
                    line_text = line_text.wrap_anywhere();
                } else {
                    line_text = line_text.truncate();
                }
                list = list.child(
                    row()
                        .key(format!("preview-log-row-{orig_idx}"))
                        .w_full()
                        .px(6.0)
                        .py(3.0)
                        .items_start()
                        .gap(6.0)
                        .radius(4.0)
                        .fill(if expanded {
                            p.bg_raised
                        } else {
                            Color::TRANSPARENT
                        })
                        .hover(p.bg_hover)
                        .cursor(Cursor::Pointer)
                        .on_press(move |s: &mut S, tx: &mut Tx| on_expand(s, orig_idx, tx))
                        .child(line_text)
                        .child(
                            el().key(format!("preview-log-copy-{orig_idx}"))
                                .role("button")
                                .label("Copy log line")
                                .help("Copy line")
                                .focusable(true)
                                .h(18.0)
                                .px(5.0)
                                .shrink_by(0.0)
                                .center()
                                .radius(4.0)
                                .cursor(Cursor::Pointer)
                                .hover(p.bg)
                                .on_press(move |s: &mut S, tx: &mut Tx| {
                                    on_copy(s, &line_copy, tx);
                                })
                                .child(
                                    text("Copy")
                                        .font(TextStyle::new(9.5, 500.0))
                                        .color(p.text_dim)
                                        .a11y_hidden(),
                                ),
                        ),
                );
            }
        }

        let get_err_note = hooks.get_errors_note_mut.clone();
        let on_send_errs = hooks.on_send_errors.clone();

        let footer = if is_compact && props.drawer_tab == PreviewDrawerTab::Errors {
            col()
                .w_full()
                .min_w(0.0)
                .gap(6.0)
                .child(note_input(
                    "preview-errors-note",
                    "Error note for terminal",
                    "Optional note before sending errors...",
                    props.errors_note_edit,
                    p,
                    get_err_note,
                    on_send_errs.clone(),
                    hooks.on_focus_pane.clone(),
                ))
                .child(
                    row()
                        .w_full()
                        .min_w(0.0)
                        .center_y()
                        .gap(6.0)
                        .flex_wrap()
                        .child(preview_btn(
                            "preview-send-errors",
                            "Send to terminal",
                            "Send preview errors to terminal",
                            "Send preview errors to terminal",
                            BtnTone::Primary,
                            None,
                            session.errors.is_empty(),
                            hc,
                            p,
                            on_send_errs,
                        ))
                        .child(push_btn(
                            "preview-clear-errors",
                            "Clear",
                            "Clear active log tab",
                            raw_lines.is_empty(),
                            hc,
                            p,
                            on_clear_errs,
                        )),
                )
        } else {
            let mut footer_row = row().w_full().min_w(0.0).center_y().gap(6.0);
            if props.drawer_tab == PreviewDrawerTab::Errors {
                footer_row = footer_row
                    .child(note_input(
                        "preview-errors-note",
                        "Error note for terminal",
                        "Optional note before sending errors...",
                        props.errors_note_edit,
                        p,
                        get_err_note,
                        on_send_errs.clone(),
                        hooks.on_focus_pane.clone(),
                    ))
                    .child(preview_btn(
                        "preview-send-errors",
                        "Send to terminal",
                        "Send preview errors to terminal",
                        "Send preview errors to terminal",
                        BtnTone::Primary,
                        None,
                        session.errors.is_empty(),
                        hc,
                        p,
                        on_send_errs,
                    ));
            }
            footer_row.child(push_btn(
                "preview-clear-errors",
                "Clear",
                "Clear active log tab",
                raw_lines.is_empty(),
                hc,
                p,
                on_clear_errs,
            ))
        };

        pane = pane
            .child(
                col()
                    .key("preview-errors-drawer")
                    .w_full()
                    .pb(10.0)
                    .gap(8.0)
                    .fill(p.bg_panel)
                    .child(drawer_tabs_bar)
                    .child(drawer_filter_row)
                    .child(el().w_full().px(10.0).child(list))
                    .child(el().w_full().px(10.0).child(footer)),
            )
            .child(
                el().key("preview-drawer-div")
                    .w_full()
                    .h(1.0)
                    .fill(p.border.alpha(0.55)),
            );
    }

    // 5. Staged picked-element bar
    if let Some(session) = active
        && let Some(picked) = &session.picked
    {
        let summary = if picked.kind == PickKind::Region {
            format!(
                "Region {}×{} at ({}, {})",
                picked.rect.width, picked.rect.height, picked.rect.x, picked.rect.y
            )
        } else {
            format!(
                "<{}> {} ({}×{})",
                picked.tag, picked.selector, picked.rect.width, picked.rect.height
            )
        };
        let get_note = hooks.get_note_mut.clone();
        let on_send = hooks.on_send_selection.clone();
        let on_dismiss = hooks.on_dismiss_selection.clone();
        let on_toggle_inc = hooks.on_toggle_include_errors.clone();

        pane = pane
            .child(
                col()
                    .key("preview-picked-bar")
                    .w_full()
                    .px(10.0)
                    .py(8.0)
                    .gap(6.0)
                    .fill(p.bg_panel)
                    .child(
                        row()
                            .w_full()
                            .min_w(0.0)
                            .center_y()
                            .gap(6.0)
                            .flex_wrap()
                            .child(
                                text(summary)
                                    .font(TextStyle::new(11.5, 500.0).mono())
                                    .color(p.accent)
                                    .grow(1.0)
                                    .min_w(100.0)
                                    .truncate(),
                            )
                            .child(
                                row()
                                    .shrink_by(0.0)
                                    .center_y()
                                    .gap(6.0)
                                    .flex_wrap()
                                    .child(toggle_btn(
                                        "preview-include-errors",
                                        if props.include_errors {
                                            "+ Errors"
                                        } else {
                                            "No errors"
                                        },
                                        "Include recent errors with selection",
                                        "Include recent errors with selection",
                                        props.include_errors,
                                        false,
                                        hc,
                                        p,
                                        on_toggle_inc,
                                    ))
                                    .child(push_btn(
                                        "preview-dismiss-selection",
                                        "×",
                                        "Dismiss picked element",
                                        false,
                                        hc,
                                        p,
                                        on_dismiss,
                                    )),
                            ),
                    )
                    .child(
                        row()
                            .w_full()
                            .min_w(0.0)
                            .center_y()
                            .gap(6.0)
                            .flex_wrap()
                            .child(
                                note_input(
                                    "preview-selection-note",
                                    "Selection note",
                                    "Describe change for agent...",
                                    props.note_edit,
                                    p,
                                    get_note,
                                    on_send.clone(),
                                    hooks.on_focus_pane.clone(),
                                )
                                .min_w(120.0),
                            )
                            .child(preview_btn(
                                "preview-send-selection",
                                "Send to terminal",
                                "Send selection draft to terminal",
                                "Send selection draft to terminal",
                                BtnTone::Primary,
                                None,
                                false,
                                hc,
                                p,
                                on_send,
                            )),
                    ),
            )
            .child(
                el().key("preview-picked-div")
                    .w_full()
                    .h(1.0)
                    .fill(p.border.alpha(0.55)),
            );
    }

    // 6. Live viewport surface or empty state (with on_layout_tx captured on stage even before open)
    let on_stage_layout = hooks.on_canvas_layout.clone();
    let is_desktop = active.is_none_or(|s| s.state.viewport == WebPreviewViewport::Desktop);
    let stage_pad = if is_desktop { 0.0 } else { 8.0 };

    let mut stage = el()
        .key("preview-stage")
        .w_full()
        .grow(1.0)
        .min_w(0.0)
        .min_h(0.0)
        .padding(stage_pad)
        .center()
        .fill(p.bg)
        .on_layout_tx(move |s: &mut S, rect: [f32; 4], tx: &mut Tx| {
            let w = (rect[2] - stage_pad * 2.0).max(0.0);
            let h = (rect[3] - stage_pad * 2.0).max(0.0);
            on_stage_layout(s, [w, h], tx.scale(), tx);
        });

    if let Some(session) = active {
        let (vw, vh) = props
            .previews
            .logical_viewport_size(&session.state.preview_id);
        let (fw, fh) = session
            .frame
            .as_ref()
            .map_or((vw, vh), |f| (f.width, f.height));
        if let Some(pixels) = props.pixels.get(&session.state.preview_id) {
            let on_pointer = hooks.on_canvas_pointer.clone();
            let on_drag_cancel = hooks.on_canvas_drag_cancel.clone();
            let on_key = hooks.on_canvas_key.clone();
            let on_menu = hooks.on_canvas_context_menu.clone();
            let on_wheel = hooks.on_canvas_wheel.clone();
            let on_hover_move = hooks.on_canvas_hover.clone();
            let on_hover_leave = hooks.on_canvas_hover.clone();
            let [cw, ch] = props.previews.canvas_span();
            let canvas_cursor = if session.state.inspect {
                Cursor::Crosshair
            } else {
                preview_cursor_to_rune(session.state.cursor)
            };
            let mut canvas = el()
                .key("preview-canvas")
                .focusable(true)
                .focus_on_press()
                .cursor(canvas_cursor)
                .w_full()
                .h_full()
                .radius(if is_desktop { 0.0 } else { 6.0 })
                .clip_rounded(if is_desktop { 0.0 } else { 6.0 })
                .border(
                    if is_desktop && !session.state.inspect && !hc {
                        0.0
                    } else {
                        1.0
                    },
                    if session.state.inspect {
                        p.accent
                    } else {
                        p.border
                    },
                )
                .pixels_fit(pixels, SurfaceFit::Fit)
                .on_drag(move |s: &mut S, drag, tx| {
                    if drag.cancelled() {
                        on_drag_cancel(s, tx);
                        return;
                    }
                    let (phase, clamped, mods) = match drag.phase {
                        Phase::Down => (
                            PreviewPointerPhase::Down,
                            false,
                            mods_to_preview_bits(drag.press_mods()),
                        ),
                        Phase::Move => (
                            PreviewPointerPhase::Move,
                            true,
                            mods_to_preview_bits(tx.mods()),
                        ),
                        Phase::Up => (
                            PreviewPointerPhase::Up,
                            true,
                            mods_to_preview_bits(tx.mods()),
                        ),
                    };
                    if let Some((vx, vy)) = map_canvas_point(
                        [drag.w, drag.h],
                        (fw, fh),
                        (vw, vh),
                        [drag.x, drag.y],
                        tx.scale(),
                        clamped,
                    ) {
                        on_pointer(
                            s,
                            phase,
                            vx,
                            vy,
                            drag.clicks,
                            PreviewMouseButton::Left,
                            mods,
                            tx,
                        );
                    }
                })
                .on_pointer_move_local(move |s: &mut S, ev, tx| {
                    if ev.pressing {
                        return;
                    }
                    let mods = mods_to_preview_bits(tx.mods());
                    if let Some(pt) = map_canvas_point(
                        [ev.w, ev.h],
                        (fw, fh),
                        (vw, vh),
                        [ev.x, ev.y],
                        tx.scale(),
                        false,
                    ) {
                        on_hover_move(s, Some(pt), mods, tx);
                    }
                })
                .on_hover_change(move |s: &mut S, over, tx| {
                    if !over {
                        on_hover_leave(s, None, mods_to_preview_bits(tx.mods()), tx);
                    }
                })
                .on_key(move |s: &mut S, ev, tx| on_key(s, ev, tx))
                .on_secondary_press(move |s: &mut S, press, tx| {
                    on_menu(s, press.x, press.y, tx);
                })
                .on_wheel(move |s: &mut S, ev, tx| {
                    tx.live_only();
                    let mods = mods_to_preview_bits(ev.mods);
                    on_wheel(
                        s,
                        ev.dx,
                        ev.dy,
                        [ev.x, ev.y],
                        (fw, fh),
                        (vw, vh),
                        tx.scale(),
                        mods,
                        tx,
                    );
                    true
                });

            if session.state.inspect
                && let Some((x0, y0, x1, y1)) = props.inspect_drag
            {
                let (rx, ry, rw, rh) = viewport_rect_to_canvas(
                    cw,
                    ch,
                    vw,
                    vh,
                    x0.min(x1),
                    y0.min(y1),
                    (x1 - x0).unsigned_abs(),
                    (y1 - y0).unsigned_abs(),
                );
                canvas = canvas.child(
                    el().key("preview-inspect-highlight")
                        .absolute(rx, ry)
                        .size(rw, rh)
                        .fill(p.accent.alpha(0.18))
                        .border(1.5, p.accent),
                );
            } else if let Some(picked) = &session.picked {
                let (rx, ry, rw, rh) = viewport_rect_to_canvas(
                    cw,
                    ch,
                    vw,
                    vh,
                    picked.rect.x,
                    picked.rect.y,
                    picked.rect.width,
                    picked.rect.height,
                );
                canvas = canvas.child(
                    el().key("preview-picked-highlight")
                        .absolute(rx, ry)
                        .size(rw, rh)
                        .fill(p.accent.alpha(0.12))
                        .border(1.5, p.accent),
                );
            }
            stage = stage.child(canvas);
        } else {
            stage = stage.child(
                text("Loading Web Preview...")
                    .font(type_::LABEL)
                    .color(p.text_dim),
            );
        }

        // Loading progress bar (thin 2px accent bar at top of stage)
        let progress = session.state.loading_progress;
        if session.state.loading || progress.is_some_and(|pct| pct > 0 && pct < 100) {
            let frac = progress.map_or(0.25, |pct| (pct.clamp(5, 100) as f32) / 100.0);
            stage = stage.child(
                row()
                    .key("preview-loading-bar")
                    .absolute(0.0, 0.0)
                    .w_full()
                    .h(2.0)
                    .fill(p.border.alpha(0.3))
                    .child(el().h_full().grow(frac).fill(p.accent))
                    .child(el().h_full().grow((1.0 - frac).max(0.0))),
            );
        }

        // Sidecar crash / page load-error overlay cards
        if props.previews.sidecar_crashed() {
            let msg = props.previews.sidecar_crash_message().unwrap_or(
                "The preview engine stopped unexpectedly. Restart it to reload this tab.",
            );
            let cta = preview_btn(
                "preview-restart-sidecar",
                "Restart Preview Engine",
                "Restart preview engine",
                "Restart the isolated browser preview engine",
                BtnTone::Primary,
                None,
                false,
                hc,
                p,
                hooks.on_restart_sidecar.clone(),
            );
            stage = stage.child(overlay_card::<S>(
                "preview-crash-card",
                "preview-crash-copy",
                "Preview engine stopped",
                msg,
                p.red,
                cta,
                is_compact,
                p,
            ));
        } else if let Some(err) = &session.state.last_load_error {
            let cta = preview_btn(
                "preview-retry-load",
                "Retry",
                "Retry loading page",
                "Reload this page",
                BtnTone::Primary,
                None,
                false,
                hc,
                p,
                hooks.on_reload.clone(),
            );
            stage = stage.child(overlay_card::<S>(
                "preview-error-card",
                "preview-error-copy",
                "Page failed to load",
                err,
                p.yellow,
                cta,
                is_compact,
                p,
            ));
        }
    } else {
        let on_3000 = hooks.on_new_tab.clone();
        let on_5173 = hooks.on_new_tab.clone();
        let quick_buttons = row()
            .max_w_full()
            .min_w(0.0)
            .center()
            .gap(8.0)
            .flex_wrap()
            .child(push_btn(
                "preview-quick-3000",
                "localhost:3000",
                "Open localhost:3000",
                false,
                hc,
                p,
                Rc::new(move |s: &mut S, tx: &mut Tx| on_3000(s, "http://localhost:3000", tx)),
            ))
            .child(push_btn(
                "preview-quick-5173",
                "localhost:5173",
                "Open localhost:5173",
                false,
                hc,
                p,
                Rc::new(move |s: &mut S, tx: &mut Tx| on_5173(s, "http://localhost:5173", tx)),
            ));
        stage = stage.child(
            col()
                .key("preview-empty")
                .w_full()
                .min_w(0.0)
                .px(12.0)
                .center()
                .gap(10.0)
                .child(
                    text("Web Preview")
                        .font(type_::TITLE)
                        .color(p.text)
                        .max_w_full()
                        .min_w(0.0)
                        .wrap(),
                )
                .child(
                    text("Isolated localhost & HTTPS preview.")
                        .font(type_::LABEL)
                        .color(p.text_dim)
                        .max_w_full()
                        .min_w(0.0)
                        .wrap(),
                )
                .child(quick_buttons),
        );
    }

    pane.child(stage)
}
