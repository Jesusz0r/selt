//! Resizable workbench dividers, split wrappers, and statusbar restore pills.

use rune::tok::{TextStyle, radius, space, type_};
use rune::{Cursor, El, Phase, col, el, row, spacer, text};
use selt_runtime::verify::VerifyState;

use crate::app::{ActivePane, AppState, ToastNotice};
use crate::theme::SeltPalette;

pub(crate) fn explorer_divider(p: SeltPalette) -> El {
    el().key("explorer-divider")
        .role("separator")
        .label("Resize files drawer")
        .w(6.0)
        .h_full()
        .center()
        .cursor(Cursor::ResizeColumn)
        .hover(p.bg_raised)
        .on_drag(|s: &mut AppState, drag, _| match drag.phase {
            Phase::Down => s.drag_start_explorer_w = s.explorer_width,
            Phase::Move => {
                s.explorer_width = (s.drag_start_explorer_w + drag.dx).clamp(160.0, 480.0);
            }
            Phase::Up if drag.clicks >= 2 => {
                s.explorer_width = 224.0;
            }
            Phase::Up => {}
        })
        .child(el().w(2.0).h(28.0).radius(1.0).fill(p.border))
}

pub(crate) fn main_split_divider(is_horizontal: bool, p: SeltPalette) -> El {
    let base = el()
        .key("main-split-divider")
        .role("separator")
        .label("Resize panes")
        .center()
        .hover(p.bg_raised)
        .on_drag(move |s: &mut AppState, drag, _| match drag.phase {
            Phase::Down => s.drag_start_split_ratio = s.split_ratio,
            Phase::Move => {
                let (delta, span) = if is_horizontal {
                    (drag.dx, s.main_panes_span[0])
                } else {
                    (drag.dy, s.main_panes_span[1])
                };
                let usable = span.max(100.0);
                s.split_ratio = (s.drag_start_split_ratio + delta / usable).clamp(0.20, 0.80);
            }
            Phase::Up if drag.clicks >= 2 => {
                s.split_ratio = 0.50;
            }
            Phase::Up => {}
        });

    if is_horizontal {
        base.w(6.0)
            .h_full()
            .cursor(Cursor::ResizeColumn)
            .child(el().w(2.0).h(28.0).radius(1.0).fill(p.border))
    } else {
        base.h(6.0)
            .w_full()
            .cursor(Cursor::ResizeRow)
            .child(el().h(2.0).w(28.0).radius(1.0).fill(p.border))
    }
}

pub(crate) fn wrap_split_pane(key: &'static str, is_horizontal: bool, weight: f32, pane: El) -> El {
    let base = row()
        .key(key)
        .grow(weight)
        .min_w(0.0)
        .min_h(0.0)
        .child(pane);
    if is_horizontal {
        base.h_full()
    } else {
        base.w_full()
    }
}

fn restore_btn(
    key: &'static str,
    label: &'static str,
    a11y_label: &'static str,
    p: SeltPalette,
    on_press: fn(&mut AppState),
) -> El {
    el().key(key)
        .role("button")
        .label(a11y_label)
        .focusable(true)
        .h(18.0)
        .px(space::S2)
        .center()
        .radius(5.0)
        .fill(p.bg_panel)
        .hover(p.bg_raised)
        .border(1.0, p.border)
        .on_press(on_press)
        .child(text(label).font(type_::LABEL).color(p.text).a11y_hidden())
}

pub(crate) fn status_bar(state: &AppState, p: SeltPalette) -> El {
    let mono = TextStyle::new(11.0, 400.0).mono();
    let mut left = row().grow(1.0).min_w(0.0).center_y().gap(6.0);

    if state.terminal_fullscreen {
        left = left.child(restore_btn(
            "restore-fullscreen",
            "Exit Fullscreen",
            "Exit terminal fullscreen",
            p,
            |s| s.terminal_fullscreen = false,
        ));
    } else {
        if !state.show_explorer {
            left = left.child(restore_btn(
                "restore-explorer",
                "Files",
                "Show files drawer",
                p,
                |s| s.show_explorer = true,
            ));
        }
        if !state.show_terminal {
            left = left.child(restore_btn(
                "restore-terminal",
                "Terminal",
                "Show terminal pane",
                p,
                |s| s.show_terminal = true,
            ));
        }
        if !state.show_editor && !state.show_preview {
            left = left.child(restore_btn(
                "restore-editor",
                "Editor",
                "Show editor pane",
                p,
                |s| s.show_editor = true,
            ));
            if state.previews.active_session().is_some() {
                left = left.child(restore_btn(
                    "restore-preview",
                    "Preview",
                    "Show web preview pane",
                    p,
                    |s| {
                        s.show_preview = true;
                        s.active_pane = ActivePane::Preview;
                    },
                ));
            }
        }
    }

    let cwd_or_status = state.status_message.clone().unwrap_or_else(|| {
        state
            .workspace
            .active_project()
            .map(|proj| proj.root.to_string_lossy().to_string())
            .unwrap_or_else(|| "No folder open".to_string())
    });

    left = left.child(text(cwd_or_status).font(mono).color(p.text_dim).truncate());

    let working = state.terminals.activity.working_count();
    let attention = state.terminals.activity.attention_items().len();
    let activity_label = if attention > 0 {
        format!("{attention} blocked")
    } else if working > 0 {
        format!("{working} working")
    } else {
        "idle".to_string()
    };
    let activity_color = if attention > 0 {
        p.yellow
    } else if working > 0 {
        p.accent
    } else {
        p.text_dim
    };

    let verify_state = state
        .terminals
        .active_tab()
        .map(|t| state.verify.info_for(&t.id).state)
        .unwrap_or(VerifyState::Untested);
    let (checks_label, checks_color) = match verify_state {
        VerifyState::Pass => ("Checks ✓", p.green),
        VerifyState::Fail | VerifyState::Timeout => ("Checks ✗", p.red),
        VerifyState::Running => ("Checks ⟳", p.accent),
        VerifyState::Stale => ("Checks !", p.yellow),
        VerifyState::Untested | VerifyState::Cancelled => ("Checks", p.text_dim),
    };
    let checks_btn = el()
        .key("status-checks-btn")
        .role("button")
        .label("Open Checks")
        .focusable(true)
        .h(18.0)
        .px(space::S2)
        .center()
        .radius(5.0)
        .fill(if state.checks_ui.open {
            p.bg_raised
        } else {
            p.bg_panel
        })
        .hover(p.bg_raised)
        .border(
            1.0,
            if state.checks_ui.open {
                p.accent
            } else {
                p.border
            },
        )
        .on_press(|s: &mut AppState| s.open_checks_panel())
        .child(
            text(checks_label)
                .font(type_::LABEL)
                .color(checks_color)
                .a11y_hidden(),
        );

    let wl_count = state
        .active_root()
        .map(|r| state.worldlines.comparisons_for_project(&r).len())
        .unwrap_or(0);
    let wl_label = if wl_count > 0 {
        format!("Worldlines ({wl_count})")
    } else {
        "Worldlines".to_string()
    };
    let wl_btn = el()
        .key("status-worldlines-btn")
        .role("button")
        .label("Open Worldlines")
        .focusable(true)
        .h(18.0)
        .px(space::S2)
        .center()
        .radius(5.0)
        .fill(if state.worldlines_ui.open {
            p.bg_raised
        } else {
            p.bg_panel
        })
        .hover(p.bg_raised)
        .border(
            1.0,
            if state.worldlines_ui.open || wl_count > 0 {
                p.accent
            } else {
                p.border
            },
        )
        .on_press(|s: &mut AppState| s.open_worldlines_panel())
        .child(
            text(wl_label)
                .font(type_::LABEL)
                .color(if wl_count > 0 || state.worldlines_ui.open {
                    p.accent
                } else {
                    p.text_dim
                })
                .a11y_hidden(),
        );

    let plan_count = state.plan_board_ui.tasks.len();
    let plan_label = if plan_count > 0 {
        format!("Plan ({plan_count})")
    } else {
        "Plan".to_string()
    };
    let plan_btn = el()
        .key("status-plan-btn")
        .role("button")
        .label("Open Plan Board")
        .focusable(true)
        .h(18.0)
        .px(space::S2)
        .center()
        .radius(5.0)
        .fill(if state.plan_board_ui.open {
            p.bg_raised
        } else {
            p.bg_panel
        })
        .hover(p.bg_raised)
        .border(
            1.0,
            if state.plan_board_ui.open || plan_count > 0 {
                p.accent
            } else {
                p.border
            },
        )
        .on_press(|s: &mut AppState| s.open_plan_board_panel())
        .child(
            text(plan_label)
                .font(type_::LABEL)
                .color(if plan_count > 0 || state.plan_board_ui.open {
                    p.accent
                } else {
                    p.text_dim
                })
                .a11y_hidden(),
        );

    row()
        .key("status-bar")
        .w_full()
        .h(24.0)
        .px(6.0)
        .center_y()
        .gap(10.0)
        .child(left)
        .child(spacer())
        .child(plan_btn)
        .child(wl_btn)
        .child(checks_btn)
        .child(text(activity_label).font(mono).color(activity_color))
}

pub(crate) fn notification_toast(
    notice: &ToastNotice,
    window_span: [f32; 2],
    p: SeltPalette,
) -> El {
    let tid = notice.terminal_id.clone();
    let width = 320.0;
    let left = (window_span[0] - width - 12.0).max(12.0);
    col()
        .key("notification-toast")
        .role("status")
        .label(format!("Alert from {}", notice.terminal_id))
        .absolute(left, 50.0)
        .w(width)
        .padding(10.0)
        .gap(6.0)
        .radius(radius::MD)
        .fill(p.bg_panel)
        .border(1.0, p.yellow)
        .child(
            row()
                .w_full()
                .center_y()
                .justify_between()
                .child(
                    text(format!("Attention · {}", notice.terminal_id))
                        .font(TextStyle::new(11.0, 600.0).mono())
                        .color(p.yellow),
                )
                .child(
                    el().key("toast-dismiss")
                        .role("button")
                        .label("Dismiss notification")
                        .focusable(true)
                        .size(20.0, 20.0)
                        .center()
                        .radius(radius::SM)
                        .hover(p.bg_hover)
                        .on_press(|s: &mut AppState| s.toast_notice = None)
                        .child(text("×").font(type_::LABEL).color(p.text_dim).a11y_hidden()),
                ),
        )
        .child(text(notice.summary.clone()).font(type_::BODY).color(p.text))
        .child(
            row().w_full().justify_end().child(
                el().key("toast-jump")
                    .role("button")
                    .label("Jump to terminal")
                    .focusable(true)
                    .h(24.0)
                    .px(space::S2)
                    .center()
                    .radius(radius::SM)
                    .fill(p.accent)
                    .on_press(move |s: &mut AppState| s.focus_attention_terminal(&tid))
                    .child(
                        text("Jump to terminal")
                            .font(type_::LABEL)
                            .color(p.on_accent)
                            .a11y_hidden(),
                    ),
            ),
        )
}
