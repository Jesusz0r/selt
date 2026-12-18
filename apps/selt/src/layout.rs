//! Resizable workbench dividers, split wrappers, and statusbar restore pills.

use rune::tok::{TextStyle, radius, space, type_};
use rune::{Cursor, El, Phase, Tx, col, el, row, text};
use selt_runtime::app_update::AppUpdateState;
use selt_runtime::verify::VerifyState;
use selt_terminal::state::TerminalTabKind;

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
                s.save_layout_prefs();
            }
            Phase::Up => {
                s.save_layout_prefs();
            }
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
                s.save_layout_prefs();
            }
            Phase::Up => {
                s.save_layout_prefs();
            }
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
    on_press: impl Fn(&mut AppState, &mut Tx) + 'static,
) -> El {
    el().key(key)
        .role("button")
        .label(a11y_label)
        .focusable(true)
        .h(18.0)
        .px(space::S2)
        .w_fit()
        .shrink_by(0.0)
        .center()
        .radius(5.0)
        .cursor(Cursor::Pointer)
        .fill(p.bg_panel)
        .hover(p.bg_raised)
        .border(1.0, p.border)
        .on_press(on_press)
        .child(text(label).font(type_::LABEL).color(p.text).a11y_hidden())
}

fn status_app_update_pill(state: &AppUpdateState, p: SeltPalette) -> Option<El> {
    let (glyph, label_text, a11y_label, bg, hover_bg, border, fg, glyph_fg) = match state {
        AppUpdateState::Available { version } => (
            "↑",
            format!("v{version}"),
            format!("Selt v{version} is available (downloading…)"),
            p.bg_panel,
            p.bg_raised,
            p.border,
            p.text_dim,
            p.accent,
        ),
        AppUpdateState::Downloading { version, percent } => (
            "↓",
            format!("{percent}%"),
            format!("Downloading Selt v{version} ({percent}%)"),
            p.bg_panel,
            p.bg_raised,
            p.accent.alpha(0.55),
            p.text,
            p.accent,
        ),
        AppUpdateState::Ready { version } => (
            "↻",
            format!("Update v{version}"),
            format!("Restart to install Selt v{version}"),
            p.accent,
            p.accent.alpha(0.86),
            p.accent,
            p.on_accent,
            p.on_accent,
        ),
        AppUpdateState::Error { message } => (
            "!",
            "Update".to_string(),
            format!("Update failed: {message}"),
            p.yellow.alpha(0.14),
            p.yellow.alpha(0.24),
            p.yellow,
            p.yellow,
            p.yellow,
        ),
        AppUpdateState::Disabled | AppUpdateState::Current | AppUpdateState::Checking => {
            return None;
        }
    };

    Some(
        row()
            .key("status-app-update-pill")
            .role("button")
            .label(a11y_label)
            .focusable(true)
            .h(18.0)
            .px(7.0)
            .shrink_by(0.0)
            .center_y()
            .gap(4.0)
            .radius(999.0)
            .cursor(Cursor::Pointer)
            .fill(bg)
            .hover(hover_bg)
            .border(1.0, border)
            .on_press(|s: &mut AppState, tx: &mut Tx| s.handle_app_update_pill_press(tx))
            .child(
                text(glyph)
                    .font(TextStyle::new(11.0, 700.0))
                    .color(glyph_fg)
                    .a11y_hidden(),
            )
            .child(
                text(label_text)
                    .font(TextStyle::new(10.5, 600.0))
                    .color(fg)
                    .a11y_hidden(),
            ),
    )
}

pub(crate) fn status_bar(state: &AppState, attention: usize, p: SeltPalette) -> El {
    let mono = TextStyle::new(11.0, 400.0).mono();
    let mut left = row()
        .key("status-left")
        .grow(1.0)
        .min_w(180.0)
        .clip_x()
        .center_y()
        .gap(6.0);

    if state.terminal_fullscreen {
        left = left.child(restore_btn(
            "restore-fullscreen",
            "Exit Fullscreen",
            "Exit terminal fullscreen",
            p,
            |s, _| s.terminal_fullscreen = false,
        ));
    } else if !state.show_terminal {
        left = left.child(restore_btn(
            "restore-terminal",
            "Terminal",
            "Show terminal pane",
            p,
            |s, tx| {
                s.show_terminal = true;
                s.active_pane = ActivePane::Terminal;
                s.save_layout_prefs();
                s.focus_terminal_if_visible(tx);
            },
        ));
    }

    let cwd_text = state
        .workspace
        .active_project()
        .map(|proj| proj.root.to_string_lossy().to_string())
        .unwrap_or_default();

    if !cwd_text.is_empty() {
        left = left.child(
            text(cwd_text)
                .key("status-cwd")
                .font(mono)
                .color(p.text_dim)
                .max_w(260.0)
                .min_w(0.0)
                .truncate(),
        );
    }

    let working = state.terminals.activity.working_count();
    let activity_label = if attention > 0 {
        format!("{attention} attention")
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

    let active_tab = state.terminals.active_tab();
    let active_is_agent =
        active_tab.is_some_and(|t| matches!(t.kind, TerminalTabKind::Agent { .. }));

    if active_is_agent && state.workspace.active_project().is_some() {
        let verify_state = active_tab
            .map(|t| state.verify.info_for(&t.id).state)
            .unwrap_or(VerifyState::Untested);
        let (verify_label, verify_color) = match verify_state {
            VerifyState::Pass => ("✓ Verify", p.green),
            VerifyState::Fail | VerifyState::Timeout => ("✗ Verify", p.red),
            VerifyState::Running => ("⟳ Verify", p.accent),
            VerifyState::Stale => ("! Verify", p.yellow),
            VerifyState::Untested | VerifyState::Cancelled => ("Verify", p.text_dim),
        };
        let is_untested = matches!(verify_state, VerifyState::Untested | VerifyState::Cancelled);
        left = left.child(
            el().key("status-verify-btn")
                .role("button")
                .label("Run Verify")
                .focusable(true)
                .h(18.0)
                .px(7.0)
                .w_fit()
                .shrink_by(0.0)
                .center()
                .radius(5.0)
                .cursor(Cursor::Pointer)
                .fill(if is_untested {
                    p.bg_raised
                } else {
                    verify_color.alpha(0.11)
                })
                .hover(if is_untested {
                    p.bg_hover
                } else {
                    verify_color.alpha(0.20)
                })
                .border(
                    1.0,
                    if is_untested {
                        p.border
                    } else {
                        verify_color.alpha(0.30)
                    },
                )
                .on_press(move |s: &mut AppState| {
                    if matches!(
                        verify_state,
                        VerifyState::Running
                            | VerifyState::Pass
                            | VerifyState::Fail
                            | VerifyState::Timeout
                    ) {
                        s.open_checks_panel();
                        s.checks_ui.show_report = true;
                    } else {
                        s.run_verify_for_active_terminal();
                    }
                })
                .child(
                    text(verify_label)
                        .font(type_::LABEL)
                        .color(verify_color)
                        .a11y_hidden(),
                ),
        );
    }

    if let Some(msg) = state
        .status_message
        .as_deref()
        .filter(|m| !m.trim().is_empty())
    {
        let lower = msg.to_ascii_lowercase();
        let msg_color = if lower.contains("failed")
            || lower.contains("error")
            || lower.contains("invalid")
            || lower.contains("not found")
            || lower.contains("corrupt")
            || lower.contains("denied")
            || lower.contains("conflict")
        {
            p.red
        } else if lower.contains("confirm")
            || lower.contains("warning")
            || lower.contains("mine-protected")
            || lower.contains("no ")
        {
            p.yellow
        } else {
            p.text_dim
        };
        left = left.child(
            row()
                .key("status-message")
                .role("status")
                .label(msg.to_string())
                .grow(1.0)
                .min_w(0.0)
                .clip_x()
                .h(18.0)
                .px(6.0)
                .center_y()
                .radius(4.0)
                .cursor(Cursor::Pointer)
                .hover(p.bg_raised)
                .on_press(|s: &mut AppState| s.status_message = None)
                .child(
                    text(msg.to_string())
                        .font(mono)
                        .color(msg_color)
                        .grow(1.0)
                        .min_w(0.0)
                        .truncate()
                        .a11y_hidden(),
                ),
        );
    }

    let usage_line = active_tab
        .filter(|t| matches!(t.kind, TerminalTabKind::Agent { .. }))
        .and_then(|t| state.terminals.activity.activity_for(&t.id))
        .and_then(|a| a.usage.as_deref())
        .filter(|u| !u.trim().is_empty())
        .map(ToString::to_string);

    let mut bar = row()
        .key("status-bar")
        .w_full()
        .h(24.0)
        .px(6.0)
        .clip_x()
        .center_y()
        .gap(10.0)
        .child(left);

    if let Some(usage) = usage_line {
        bar = bar.child(
            text(usage)
                .key("status-usage")
                .font(mono)
                .color(p.text_dim)
                .truncate(),
        );
    }

    if let Some(update_pill) = status_app_update_pill(&state.app_update_state, p) {
        bar = bar.child(update_pill);
    }

    let mut state_el = el()
        .key("status-state")
        .h(18.0)
        .px(4.0)
        .shrink_by(0.0)
        .center()
        .radius(4.0)
        .child(text(activity_label).font(mono).color(activity_color));
    if attention > 0 {
        state_el = state_el
            .role("button")
            .label("Open attention list")
            .focusable(true)
            .cursor(Cursor::Pointer)
            .hover(p.bg_raised)
            .on_press(|s: &mut AppState, tx: &mut Tx| s.run_command("attention", tx));
    }
    bar.child(state_el)
}

pub(crate) fn notification_toast(
    notice: &ToastNotice,
    window_span: [f32; 2],
    p: SeltPalette,
) -> El {
    let tid = notice.terminal_id.clone();
    let width = (window_span[0] - 24.0).clamp(200.0, 340.0);
    col()
        .key("notification-toast")
        .role("status")
        .label(format!("Alert from {}", notice.terminal_id))
        .pin(None, Some(50.0), Some(12.0), None)
        .w(width)
        .max_w(width)
        .clip_x()
        .padding(10.0)
        .gap(6.0)
        .radius(radius::MD)
        .fill(p.bg_panel)
        .border(1.0, p.yellow)
        .child(
            row()
                .w_full()
                .min_w(0.0)
                .center_y()
                .justify_between()
                .gap(8.0)
                .child(
                    text(format!("Attention · {}", notice.terminal_id))
                        .font(TextStyle::new(11.0, 600.0).mono())
                        .color(p.yellow)
                        .grow(1.0)
                        .shrink_by(1.0)
                        .min_w(0.0)
                        .truncate(),
                )
                .child(
                    el().key("toast-dismiss")
                        .role("button")
                        .label("Dismiss notification")
                        .focusable(true)
                        .size(20.0, 20.0)
                        .shrink_by(0.0)
                        .center()
                        .radius(radius::SM)
                        .cursor(Cursor::Pointer)
                        .hover(p.bg_hover)
                        .on_press(|s: &mut AppState| s.toast_notice = None)
                        .child(text("×").font(type_::LABEL).color(p.text_dim).a11y_hidden()),
                ),
        )
        .child(
            text(notice.summary.clone())
                .key("toast-summary")
                .font(type_::BODY)
                .color(p.text)
                .w_full()
                .min_w(0.0)
                .wrap_anywhere()
                .max_lines(3),
        )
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
                    .cursor(Cursor::Pointer)
                    .fill(p.accent)
                    .hover(p.accent.alpha(0.85))
                    .on_press(move |s: &mut AppState, tx: &mut Tx| {
                        s.focus_attention_terminal(&tid);
                        s.focus_terminal_if_visible(tx);
                    })
                    .child(
                        text("Jump to terminal")
                            .font(type_::LABEL)
                            .color(p.on_accent)
                            .a11y_hidden(),
                    ),
            ),
        )
}
