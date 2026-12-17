//! Mineral Precision Web Preview pane for `apps/selt`.

use std::collections::HashMap;
use std::rc::Rc;

use rune::tok::{TextStyle, type_};
use rune::{
    Align, Color, Cursor, El, KeyEvent, Phase, Pixels, ScrollSpec, SurfaceFit, SurfacePlace,
    TextEdit, Tx, col, el, row, text, text_input,
};
use selt_runtime::preview::{PreviewSession, WebPreviewManager};
use selt_shared::web_preview::{HandoffDecision, PreviewPointerPhase};

use crate::bg_ops::PreviewShadow;
use crate::theme::SeltPalette;

pub type PreviewTxHook<S> = Rc<dyn Fn(&mut S, &mut Tx)>;
pub type PreviewIdxHook<S> = Rc<dyn Fn(&mut S, usize, &mut Tx)>;
pub type PreviewStrHook<S> = Rc<dyn Fn(&mut S, &str, &mut Tx)>;
pub type PreviewPointerHook<S> = Rc<dyn Fn(&mut S, PreviewPointerPhase, i32, i32, u32, &mut Tx)>;
pub type PreviewKeyHook<S> = Rc<dyn Fn(&mut S, &KeyEvent, &mut Tx) -> bool>;
pub type PreviewMenuHook<S> = Rc<dyn Fn(&mut S, f32, f32, &mut Tx)>;
pub type PreviewWheelHook<S> = Rc<dyn Fn(&mut S, f32, f32, Option<(i32, i32)>, &mut Tx)>;
pub type PreviewHoverHook<S> = Rc<dyn Fn(&mut S, Option<(i32, i32)>, &mut Tx)>;
pub type PreviewLayoutHook<S> = Rc<dyn Fn(&mut S, [f32; 2], f32, &mut Tx)>;
pub type PreviewDecisionHook<S> = Rc<dyn Fn(&mut S, HandoffDecision, &mut Tx)>;
pub type PreviewEditMutHook<S> = Rc<dyn Fn(&mut S) -> &mut TextEdit>;

pub struct PreviewProps<'a> {
    pub previews: &'a WebPreviewManager,
    pub shadow: Option<&'a PreviewShadow>,
    pub pixels: &'a HashMap<String, Pixels>,
    pub url_edit: &'a TextEdit,
    pub note_edit: &'a TextEdit,
    pub errors_note_edit: &'a TextEdit,
    pub errors_open: bool,
    pub include_errors: bool,
    pub inspect_drag: Option<(i32, i32, i32, i32)>,
}

impl<'a> PreviewProps<'a> {
    fn active_session(&self) -> Option<&'a PreviewSession> {
        self.shadow.map_or_else(
            || self.previews.active_session(),
            PreviewShadow::active_session,
        )
    }

    fn active_index(&self) -> Option<usize> {
        self.shadow
            .map_or_else(|| self.previews.active_index(), |s| s.active)
    }

    fn visible_session_indices(&self) -> Vec<usize> {
        self.shadow.map_or_else(
            || self.previews.visible_session_indices(),
            PreviewShadow::visible_session_indices,
        )
    }

    fn sessions(&self) -> &'a [PreviewSession] {
        self.shadow
            .map_or_else(|| self.previews.sessions(), |s| s.sessions.as_slice())
    }

    fn canvas_span(&self) -> [f32; 2] {
        self.shadow
            .map_or_else(|| self.previews.canvas_span(), |s| s.canvas_span)
    }

    fn logical_viewport_size(&self, session: &PreviewSession) -> (u32, u32) {
        if let Some(shadow) = self.shadow {
            if session.state.viewport == selt_shared::web_preview::WebPreviewViewport::Desktop
                && shadow.canvas_span[0] > 0.0
                && shadow.canvas_span[1] > 0.0
            {
                return (
                    shadow.canvas_span[0].round().max(1.0) as u32,
                    shadow.canvas_span[1].round().max(1.0) as u32,
                );
            }
            return session.state.viewport.dimensions();
        }
        self.previews
            .logical_viewport_size(&session.state.preview_id)
    }
}

#[derive(Clone)]
pub struct PreviewHooks<S: 'static> {
    pub on_activate_tab: PreviewIdxHook<S>,
    pub on_close_tab: PreviewIdxHook<S>,
    pub on_new_tab: PreviewStrHook<S>,
    pub on_switch_to_editor: PreviewTxHook<S>,
    pub on_minimize: PreviewTxHook<S>,
    pub get_url_mut: PreviewEditMutHook<S>,
    pub on_navigate: PreviewTxHook<S>,
    pub on_back: PreviewTxHook<S>,
    pub on_forward: PreviewTxHook<S>,
    pub on_reload: PreviewTxHook<S>,
    pub on_cycle_viewport: PreviewTxHook<S>,
    pub on_toggle_inspect: PreviewTxHook<S>,
    pub on_toggle_errors: PreviewTxHook<S>,
    pub on_clear_session: PreviewTxHook<S>,
    pub on_toggle_persistent: PreviewTxHook<S>,
    pub on_resolve_handoff: PreviewDecisionHook<S>,
    pub on_canvas_pointer: PreviewPointerHook<S>,
    pub on_canvas_key: PreviewKeyHook<S>,
    pub on_canvas_context_menu: PreviewMenuHook<S>,
    pub on_canvas_wheel: PreviewWheelHook<S>,
    pub on_canvas_hover: PreviewHoverHook<S>,
    pub on_canvas_layout: PreviewLayoutHook<S>,
    pub get_note_mut: PreviewEditMutHook<S>,
    pub on_toggle_include_errors: PreviewTxHook<S>,
    pub on_send_selection: PreviewTxHook<S>,
    pub on_dismiss_selection: PreviewTxHook<S>,
    pub get_errors_note_mut: PreviewEditMutHook<S>,
    pub on_send_errors: PreviewTxHook<S>,
    pub on_clear_errors: PreviewTxHook<S>,
}

fn toolbar_btn<S: 'static>(
    key: &'static str,
    label: &str,
    a11y_label: &'static str,
    active: bool,
    disabled: bool,
    p: SeltPalette,
    on_press: PreviewTxHook<S>,
) -> El {
    let mut base = el()
        .key(key)
        .role("button")
        .label(a11y_label)
        .checked(active)
        .h(26.0)
        .px(8.0)
        .center()
        .radius(6.0)
        .fill(if active {
            p.bg_raised
        } else {
            Color::TRANSPARENT
        })
        .border(1.0, if active { p.accent } else { Color::TRANSPARENT })
        .child(
            text(label.to_string())
                .font(TextStyle::new(11.5, 500.0))
                .color(if disabled {
                    p.text_dim.alpha(0.45)
                } else if active {
                    p.accent
                } else {
                    p.text_dim
                })
                .a11y_hidden(),
        );
    if !disabled {
        base = base
            .focusable(true)
            .cursor(Cursor::Pointer)
            .hover(p.bg_hover)
            .on_press(move |s: &mut S, tx: &mut Tx| on_press(s, tx));
    }
    base
}

fn idle_btn<S: 'static>(
    key: &'static str,
    label: &str,
    a11y_label: &'static str,
    p: SeltPalette,
    on_press: PreviewTxHook<S>,
) -> El {
    toolbar_btn(key, label, a11y_label, false, false, p, on_press)
}

fn note_input<S: 'static>(
    key: &'static str,
    label: &'static str,
    placeholder: &'static str,
    edit: &TextEdit,
    p: SeltPalette,
    get_mut: PreviewEditMutHook<S>,
    on_submit: PreviewTxHook<S>,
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
        .border(1.0, p.border)
        .color(p.text)
        .placeholder(placeholder, p.text_dim)
        .on_edit(move |s: &mut S| get_mut(s))
        .on_submit(move |s: &mut S, tx: &mut Tx| on_submit(s, tx))
}

fn map_canvas_point(
    canvas: [f32; 2],
    frame: (u32, u32),
    viewport: (u32, u32),
    pt: [f32; 2],
) -> Option<(i32, i32)> {
    if frame.0 == 0 || frame.1 == 0 || canvas[0] <= 0.0 || canvas[1] <= 0.0 {
        return None;
    }
    let [sx, sy] = SurfaceFit::Fit.source_point(SurfacePlace::default(), canvas, frame, pt)?;
    Some((
        (sx * viewport.0 as f32 / frame.0 as f32).round() as i32,
        (sy * viewport.1 as f32 / frame.1 as f32).round() as i32,
    ))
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

pub fn web_preview_pane<S: 'static>(
    props: PreviewProps<'_>,
    p: SeltPalette,
    hooks: &PreviewHooks<S>,
) -> El {
    let mono = TextStyle::new(11.5, 500.0).mono();
    let active = props.active_session();
    let active_idx = props.active_index();

    // 1. Tab header (38px, matching editor-tabs & terminal-tabs)
    let mut tabs_row = row().center_y().gap(4.0);

    for idx in props.visible_session_indices() {
        let session = &props.sessions()[idx];
        let is_active = active_idx == Some(idx);
        let on_activate = hooks.on_activate_tab.clone();
        let on_close = hooks.on_close_tab.clone();
        let label = tab_host_label(&session.state.url);

        tabs_row = tabs_row.child(
            row()
                .key(format!("preview-tab-{idx}"))
                .role("tab")
                .label(session.state.url.clone())
                .checked(is_active)
                .focusable(true)
                .h(26.0)
                .pl(10.0)
                .pr(6.0)
                .center_y()
                .gap(6.0)
                .radius(7.0)
                .cursor(Cursor::Pointer)
                .fill(if is_active {
                    p.bg_raised
                } else {
                    Color::TRANSPARENT
                })
                .hover(p.bg_hover)
                .border(
                    1.0,
                    if is_active {
                        p.border
                    } else {
                        Color::TRANSPARENT
                    },
                )
                .on_press(move |s: &mut S, tx: &mut Tx| on_activate(s, idx, tx))
                .child(
                    text(label)
                        .font(mono)
                        .color(if is_active { p.text } else { p.text_dim })
                        .a11y_hidden(),
                )
                .child(
                    el().key(format!("preview-tab-close-{idx}"))
                        .role("button")
                        .label("Close preview")
                        .focusable(true)
                        .size(16.0, 16.0)
                        .center()
                        .radius(4.0)
                        .cursor(Cursor::Pointer)
                        .hover(p.bg_hover)
                        .on_press(move |s: &mut S, tx: &mut Tx| on_close(s, idx, tx))
                        .child(text("×").font(type_::LABEL).color(p.text_dim).a11y_hidden()),
                ),
        );
    }

    let on_new = hooks.on_new_tab.clone();
    let on_switch_ed = hooks.on_switch_to_editor.clone();
    let on_min = hooks.on_minimize.clone();
    let tabs_scroll = row()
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
        .h(38.0)
        .px(10.0)
        .center_y()
        .gap(8.0)
        .fill(p.bg_panel)
        .child(tabs_scroll)
        .child(idle_btn(
            "preview-new-tab",
            "+",
            "New preview tab",
            p,
            Rc::new(move |s: &mut S, tx: &mut Tx| on_new(s, "http://localhost:3000", tx)),
        ))
        .child(idle_btn(
            "preview-switch-editor",
            "Editor",
            "Switch to code editor",
            p,
            on_switch_ed,
        ))
        .child(idle_btn(
            "preview-minimize",
            "–",
            "Minimize preview",
            p,
            on_min,
        ));

    // 2. Navigation & inspector toolbar (36px)
    let can_back = active.is_some_and(|s| s.state.can_go_back);
    let can_forward = active.is_some_and(|s| s.state.can_go_forward);
    let has_active = active.is_some();
    let is_inspect = active.is_some_and(|s| s.state.inspect);
    let is_persistent = active.is_some_and(|s| s.state.persistent);
    let error_count = active.map_or(0, |s| s.errors.len());
    let viewport_text = active.map_or_else(
        || "Desktop".to_string(),
        |s| s.state.viewport.label().to_string(),
    );
    let is_https = active.is_some_and(|s| s.state.url.starts_with("https://"));
    let get_url_mut = hooks.get_url_mut.clone();
    let on_nav = hooks.on_navigate.clone();

    let url_box = row()
        .grow(1.0)
        .min_w(72.0)
        .h(26.0)
        .px(8.0)
        .center_y()
        .gap(6.0)
        .radius(6.0)
        .fill(p.bg)
        .border(1.0, p.border)
        .child(
            text(if is_https { "●" } else { "○" })
                .font(TextStyle::new(10.0, 600.0))
                .color(if is_https { p.green } else { p.text_dim })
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
                .on_submit(move |s: &mut S, tx: &mut Tx| on_nav(s, tx)),
        );

    let err_label = if error_count > 0 {
        format!("! {error_count}")
    } else {
        "0 err".to_string()
    };

    let toolbar = row()
        .key("preview-toolbar")
        .w_full()
        .h(36.0)
        .px(8.0)
        .center_y()
        .gap(4.0)
        .fill(p.bg)
        .scroll(ScrollSpec::default())
        .child(toolbar_btn(
            "preview-back",
            "←",
            "Back",
            false,
            !can_back,
            p,
            hooks.on_back.clone(),
        ))
        .child(toolbar_btn(
            "preview-forward",
            "→",
            "Forward",
            false,
            !can_forward,
            p,
            hooks.on_forward.clone(),
        ))
        .child(toolbar_btn(
            "preview-reload",
            "↻",
            "Reload preview",
            false,
            !has_active,
            p,
            hooks.on_reload.clone(),
        ))
        .child(url_box)
        .child(toolbar_btn(
            "preview-viewport",
            &viewport_text,
            "Cycle viewport preset",
            false,
            !has_active,
            p,
            hooks.on_cycle_viewport.clone(),
        ))
        .child(toolbar_btn(
            "preview-inspect",
            "⌖",
            "Toggle element inspector",
            is_inspect,
            !has_active,
            p,
            hooks.on_toggle_inspect.clone(),
        ))
        .child(toolbar_btn(
            "preview-errors-toggle",
            &err_label,
            "Toggle preview errors",
            props.errors_open || error_count > 0,
            !has_active,
            p,
            hooks.on_toggle_errors.clone(),
        ))
        .child(toolbar_btn(
            "preview-persistent",
            "Cookies",
            "Keep cookies and session across reloads",
            is_persistent,
            !has_active,
            p,
            hooks.on_toggle_persistent.clone(),
        ))
        .child(toolbar_btn(
            "preview-clear-session",
            "Reset",
            "Clear cookies and session storage",
            false,
            !has_active,
            p,
            hooks.on_clear_session.clone(),
        ));

    let mut pane = col()
        .key("web-preview-pane")
        .grow(1.0)
        .min_w(0.0)
        .min_h(0.0)
        .h_full()
        .fill(p.bg)
        .border(1.0, p.border)
        .radius(10.0)
        .clip_rounded(10.0)
        .child(header)
        .child(el().w_full().h(1.0).fill(p.border))
        .child(toolbar)
        .child(el().w_full().h(1.0).fill(p.border));

    // 3. Human handoff bar
    if let Some(session) = active
        && let Some(handoff) = &session.state.handoff
    {
        let on_cont = hooks.on_resolve_handoff.clone();
        let on_cancel = hooks.on_resolve_handoff.clone();
        pane = pane
            .child(
                row()
                    .key("preview-handoff-bar")
                    .w_full()
                    .px(10.0)
                    .py(7.0)
                    .center_y()
                    .gap(8.0)
                    .fill(p.yellow.alpha(0.10))
                    .child(el().size(7.0, 7.0).radius(3.5).fill(p.yellow))
                    .child(
                        text(handoff.reason.clone())
                            .font(TextStyle::new(11.5, 500.0))
                            .color(p.text)
                            .grow(1.0)
                            .min_w(0.0)
                            .truncate(),
                    )
                    .child(toolbar_btn(
                        "preview-handoff-continue",
                        "Continue",
                        "Continue after manual handoff",
                        true,
                        false,
                        p,
                        Rc::new(move |s: &mut S, tx: &mut Tx| {
                            on_cont(s, HandoffDecision::Continue, tx)
                        }),
                    ))
                    .child(toolbar_btn(
                        "preview-handoff-cancel",
                        "Cancel",
                        "Cancel manual handoff",
                        false,
                        false,
                        p,
                        Rc::new(move |s: &mut S, tx: &mut Tx| {
                            on_cancel(s, HandoffDecision::Cancel, tx)
                        }),
                    )),
            )
            .child(el().w_full().h(1.0).fill(p.yellow.alpha(0.45)));
    }

    // 4. Errors drawer
    if let Some(session) = active
        && props.errors_open
    {
        let mut list = col()
            .w_full()
            .gap(4.0)
            .max_h(110.0)
            .scroll(ScrollSpec::default());
        if session.errors.is_empty() {
            list = list.child(
                text("No preview errors captured.")
                    .font(type_::LABEL)
                    .color(p.text_dim),
            );
        } else {
            for err in &session.errors {
                list = list.child(
                    text(err.clone())
                        .font(TextStyle::new(11.0, 400.0).mono())
                        .color(p.yellow)
                        .truncate(),
                );
            }
        }
        let get_err_note = hooks.get_errors_note_mut.clone();
        let on_send_errs = hooks.on_send_errors.clone();
        let on_clear_errs = hooks.on_clear_errors.clone();

        pane = pane
            .child(
                col()
                    .key("preview-errors-drawer")
                    .w_full()
                    .padding(10.0)
                    .gap(8.0)
                    .fill(p.bg_panel)
                    .child(list)
                    .child(
                        row()
                            .w_full()
                            .center_y()
                            .gap(6.0)
                            .child(note_input(
                                "preview-errors-note",
                                "Error note for terminal",
                                "Optional note before sending errors...",
                                props.errors_note_edit,
                                p,
                                get_err_note,
                                on_send_errs.clone(),
                            ))
                            .child(toolbar_btn(
                                "preview-send-errors",
                                "Send to terminal",
                                "Send preview errors to terminal",
                                true,
                                session.errors.is_empty(),
                                p,
                                on_send_errs,
                            ))
                            .child(toolbar_btn(
                                "preview-clear-errors",
                                "Clear",
                                "Clear preview errors",
                                false,
                                session.errors.is_empty(),
                                p,
                                on_clear_errs,
                            )),
                    ),
            )
            .child(el().w_full().h(1.0).fill(p.border));
    }

    // 5. Staged picked-element bar
    if let Some(session) = active
        && let Some(picked) = &session.picked
    {
        let summary = format!(
            "<{}> {} ({}×{})",
            picked.tag, picked.selector, picked.rect.width, picked.rect.height
        );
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
                            .center_y()
                            .gap(8.0)
                            .child(
                                text(summary)
                                    .font(TextStyle::new(11.5, 500.0).mono())
                                    .color(p.accent)
                                    .grow(1.0)
                                    .min_w(0.0)
                                    .truncate(),
                            )
                            .child(toolbar_btn(
                                "preview-include-errors",
                                if props.include_errors {
                                    "+ Errors"
                                } else {
                                    "No errors"
                                },
                                "Include recent errors with selection",
                                props.include_errors,
                                false,
                                p,
                                on_toggle_inc,
                            ))
                            .child(toolbar_btn(
                                "preview-dismiss-selection",
                                "×",
                                "Dismiss picked element",
                                false,
                                false,
                                p,
                                on_dismiss,
                            )),
                    )
                    .child(
                        row()
                            .w_full()
                            .center_y()
                            .gap(6.0)
                            .child(note_input(
                                "preview-selection-note",
                                "Selection note",
                                "Describe change for agent...",
                                props.note_edit,
                                p,
                                get_note,
                                on_send.clone(),
                            ))
                            .child(toolbar_btn(
                                "preview-send-selection",
                                "Send to terminal",
                                "Send selection draft to terminal",
                                true,
                                false,
                                p,
                                on_send,
                            )),
                    ),
            )
            .child(el().w_full().h(1.0).fill(p.border));
    }

    // 6. Live viewport surface or empty state
    let stage = if let Some(session) = active {
        let is_desktop =
            session.state.viewport == selt_shared::web_preview::WebPreviewViewport::Desktop;
        let (vw, vh) = props.logical_viewport_size(session);
        let (fw, fh) = session
            .frame
            .as_ref()
            .map_or((vw, vh), |f| (f.width, f.height));
        if let Some(pixels) = props.pixels.get(&session.state.preview_id) {
            let on_pointer = hooks.on_canvas_pointer.clone();
            let on_key = hooks.on_canvas_key.clone();
            let on_menu = hooks.on_canvas_context_menu.clone();
            let on_wheel = hooks.on_canvas_wheel.clone();
            let on_hover_move = hooks.on_canvas_hover.clone();
            let on_hover_leave = hooks.on_canvas_hover.clone();
            let on_canvas_layout = hooks.on_canvas_layout.clone();
            let [cw, ch] = props.canvas_span();
            el().key("preview-stage")
                .w_full()
                .grow(1.0)
                .min_h(0.0)
                .padding(if is_desktop { 0.0 } else { 8.0 })
                .center()
                .fill(p.bg)
                .child({
                    let mut canvas = el()
                        .key("preview-canvas")
                        .focusable(true)
                        .focus_on_press()
                        .cursor(if session.state.inspect {
                            Cursor::Crosshair
                        } else {
                            Cursor::Default
                        })
                        .w_full()
                        .h_full()
                        .radius(if is_desktop { 0.0 } else { 6.0 })
                        .clip_rounded(if is_desktop { 0.0 } else { 6.0 })
                        .border(
                            if is_desktop && !session.state.inspect {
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
                                return;
                            }
                            let phase = match drag.phase {
                                Phase::Down => PreviewPointerPhase::Down,
                                Phase::Move => PreviewPointerPhase::Move,
                                Phase::Up => PreviewPointerPhase::Up,
                            };
                            if let Some((vx, vy)) = map_canvas_point(
                                [drag.w, drag.h],
                                (fw, fh),
                                (vw, vh),
                                [drag.x, drag.y],
                            ) {
                                on_pointer(s, phase, vx, vy, drag.clicks, tx);
                            }
                        })
                        .on_pointer_move_local(move |s: &mut S, ev, tx| {
                            if ev.pressing {
                                return;
                            }
                            if let Some(pt) =
                                map_canvas_point([ev.w, ev.h], (fw, fh), (vw, vh), [ev.x, ev.y])
                            {
                                on_hover_move(s, Some(pt), tx);
                            }
                        })
                        .on_hover_change(move |s: &mut S, over, tx| {
                            if !over {
                                on_hover_leave(s, None, tx);
                            }
                        })
                        .on_key(move |s: &mut S, ev, tx| on_key(s, ev, tx))
                        .on_secondary_press(move |s: &mut S, press, tx| {
                            on_menu(s, press.x, press.y, tx);
                        })
                        .on_layout_tx(move |s: &mut S, rect: [f32; 4], tx: &mut Tx| {
                            let scale = tx.scale();
                            on_canvas_layout(s, [rect[2], rect[3]], scale, tx);
                        })
                        .on_wheel(move |s: &mut S, ev, tx| {
                            let pos = map_canvas_point([cw, ch], (fw, fh), (vw, vh), [ev.x, ev.y]);
                            on_wheel(s, ev.dx, ev.dy, pos, tx);
                            true
                        });
                    if session.state.inspect
                        && let Some((x0, y0, x1, y1)) = props.inspect_drag
                    {
                        let (scale_x, scale_y, pad_x, pad_y) = {
                            let sx = cw / (vw as f32).max(1.0);
                            let sy = ch / (vh as f32).max(1.0);
                            let fit = sx.min(sy).max(0.01);
                            let dw = (vw as f32) * fit;
                            let dh = (vh as f32) * fit;
                            (
                                fit,
                                fit,
                                ((cw - dw) * 0.5).max(0.0),
                                ((ch - dh) * 0.5).max(0.0),
                            )
                        };
                        let rx = pad_x + (x0.min(x1).max(0) as f32) * scale_x;
                        let ry = pad_y + (y0.min(y1).max(0) as f32) * scale_y;
                        let rw = ((x1 - x0).unsigned_abs().max(2) as f32) * scale_x;
                        let rh = ((y1 - y0).unsigned_abs().max(2) as f32) * scale_y;
                        canvas = canvas.child(
                            el().key("preview-inspect-highlight")
                                .absolute(rx, ry)
                                .size(rw, rh)
                                .fill(p.accent.alpha(0.18))
                                .border(1.5, p.accent),
                        );
                    }
                    canvas
                })
        } else {
            el().w_full().grow(1.0).center().child(
                text("Loading Web Preview...")
                    .font(type_::LABEL)
                    .color(p.text_dim),
            )
        }
    } else {
        let on_3000 = hooks.on_new_tab.clone();
        let on_5173 = hooks.on_new_tab.clone();
        col()
            .key("preview-empty")
            .w_full()
            .grow(1.0)
            .center()
            .gap(10.0)
            .child(text("Web Preview").font(type_::TITLE).color(p.text))
            .child(
                text("Isolated localhost & HTTPS preview.")
                    .font(type_::LABEL)
                    .color(p.text_dim),
            )
            .child(
                row()
                    .center_y()
                    .gap(8.0)
                    .child(idle_btn(
                        "preview-quick-3000",
                        "localhost:3000",
                        "Open localhost:3000",
                        p,
                        Rc::new(move |s: &mut S, tx: &mut Tx| {
                            on_3000(s, "http://localhost:3000", tx)
                        }),
                    ))
                    .child(idle_btn(
                        "preview-quick-5173",
                        "localhost:5173",
                        "Open localhost:5173",
                        p,
                        Rc::new(move |s: &mut S, tx: &mut Tx| {
                            on_5173(s, "http://localhost:5173", tx)
                        }),
                    )),
            )
    };

    pane.child(stage)
}
