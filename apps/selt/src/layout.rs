//! Resizable workbench dividers, split wrappers, and statusbar restore pills.

use rune::tok::{TextStyle, space, type_};
use rune::{Cursor, El, Phase, Tx, el, row, text};
use selt_runtime::activity::ActivityStatus;
use selt_runtime::app_update::{AppUpdateErrorPhase, AppUpdateState};
use selt_runtime::verify::VerifyState;
use selt_terminal::state::TerminalTabKind;

use crate::app::{ActivePane, AppState, RightPane};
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
    let mut base = row()
        .key(key)
        .grow(weight)
        .min_w(0.0)
        .min_h(0.0)
        .child(pane);
    if key == "split-right" {
        base = base.on_layout_tx(|s: &mut AppState, rect: [f32; 4], tx: &mut Tx| {
            let prev_tier = s.right_pane_tier();
            let prev_h_bucket = (s.right_pane_span[1] / 24.0).floor() as i32;
            s.right_pane_span = [rect[2], rect[3]];
            let next_tier = s.right_pane_tier();
            let next_h_bucket = (rect[3] / 24.0).floor() as i32;
            let height_affects_view = s.right_pane == RightPane::Preview && s.preview_errors_open;
            if prev_tier == next_tier && (!height_affects_view || prev_h_bucket == next_h_bucket) {
                tx.live_only();
            }
        });
    }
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
        .fill(p.bg_raised)
        .hover(p.bg_hover)
        .on_press(on_press)
        .child(text(label).font(type_::LABEL).color(p.text).a11y_hidden())
}

fn status_app_update_pill(
    state: &AppUpdateState,
    show_check_error: bool,
    p: SeltPalette,
) -> Option<El> {
    let (glyph, label_text, a11y_label, bg, hover_bg, fg, glyph_fg) = match state {
        AppUpdateState::Available { version } => (
            "↑",
            format!("v{version}"),
            format!("Selt v{version} is available (downloading…)"),
            p.bg_raised,
            p.bg_hover,
            p.text_dim,
            p.accent,
        ),
        AppUpdateState::Downloading { version, percent } => (
            "↓",
            format!("{percent}%"),
            format!("Downloading Selt v{version} ({percent}%)"),
            p.accent.alpha(0.14),
            p.accent.alpha(0.22),
            p.text,
            p.accent,
        ),
        AppUpdateState::Ready { version } => (
            "↻",
            format!("Update v{version}"),
            format!("Restart to install Selt v{version}"),
            p.accent,
            p.accent.alpha(0.86),
            p.on_accent,
            p.on_accent,
        ),
        AppUpdateState::Error { phase, message } => {
            if *phase == AppUpdateErrorPhase::Check && !show_check_error {
                return None;
            }
            (
                "!",
                "Retry update".to_string(),
                format!("Update failed: {message}"),
                p.red.alpha(0.14),
                p.red.alpha(0.22),
                p.text,
                p.red,
            )
        }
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
            |s, _| s.set_terminal_fullscreen(false),
        ));
    } else if !state.show_terminal {
        left = left.child(restore_btn(
            "restore-terminal",
            "Terminal",
            "Show terminal pane",
            p,
            |s, tx| {
                s.show_terminal = true;
                s.right_pane_expanded_hid_terminal = false;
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

    let working = state
        .terminals
        .tabs
        .iter()
        .filter(|t| {
            t.exited_code.is_none()
                && state
                    .terminals
                    .activity
                    .activity_for(&t.id)
                    .is_some_and(|a| a.status == ActivityStatus::Working)
        })
        .count();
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
                    verify_color.alpha(0.14)
                })
                .hover(if is_untested {
                    p.bg_hover
                } else {
                    verify_color.alpha(0.22)
                })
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

    let usage_line = active_tab
        .filter(|t| matches!(t.kind, TerminalTabKind::Agent { .. }))
        .and_then(|t| {
            let base = state
                .terminals
                .activity
                .activity_for(&t.id)
                .and_then(|a| a.usage.as_deref())
                .and_then(format_footer_usage);
            let (totals, handoff_children) = state.effective_usage_totals_for_terminal(&t.id);
            let cost_part = totals.format_cost_label().map(|label| {
                if handoff_children > 0 {
                    format!("{label} (+{handoff_children}w)")
                } else {
                    label
                }
            });
            match (base, cost_part) {
                (Some(b), Some(c)) => Some(format!("{b} · {c}")),
                (Some(b), None) => Some(b),
                (None, Some(c)) => Some(c),
                (None, None) => None,
            }
        });

    let mut bar = row()
        .key("status-bar")
        .w_full()
        .h(24.0)
        .px(6.0)
        .clip_x()
        .center_y()
        .gap(10.0)
        .child(left);

    if !state.terminal_fullscreen
        && state.right_pane == RightPane::Preview
        && let Some(session) = state.previews.active_session()
    {
        let (vw, vh) = state
            .previews
            .logical_viewport_size(&session.state.preview_id);
        let zoom = state.previews.zoom_percent(&session.state.preview_id);
        let label = format!("{} {vw}×{vh} · {zoom}%", session.state.viewport.label());
        let mut preview_status = row()
            .key("status-preview-info")
            .shrink_by(0.0)
            .center_y()
            .gap(5.0);
        if session.state.private {
            preview_status = preview_status.child(
                el().key("status-preview-private")
                    .h(16.0)
                    .px(5.0)
                    .center()
                    .radius(4.0)
                    .fill(p.accent.alpha(0.14))
                    .child(
                        text("Private")
                            .font(TextStyle::new(9.5, 600.0))
                            .color(p.accent),
                    ),
            );
        }
        preview_status = preview_status.child(text(label).font(mono).color(if zoom != 100 {
            p.accent
        } else {
            p.text_dim
        }));
        bar = bar.child(preview_status);
    }

    if let Some(usage) = usage_line {
        bar = bar.child(
            text(usage)
                .key("status-usage")
                .font(mono)
                .color(p.text_dim)
                .truncate(),
        );
    }

    if let Some(update_pill) = status_app_update_pill(
        &state.app_update_state,
        state.show_update_check_error_pill,
        p,
    ) {
        bar = bar.child(update_pill);
    }

    let state_el = el()
        .key("status-state")
        .role("button")
        .label("Open attention list")
        .focusable(true)
        .h(18.0)
        .px(4.0)
        .shrink_by(0.0)
        .center()
        .radius(4.0)
        .cursor(Cursor::Pointer)
        .hover(p.bg_raised)
        .on_press(|s: &mut AppState, tx: &mut Tx| s.run_command("attention", tx))
        .child(text(activity_label).font(mono).color(activity_color));
    bar.child(state_el)
}

fn format_footer_usage(raw: &str) -> Option<String> {
    let kept: Vec<&str> = raw
        .split(" · ")
        .map(str::trim)
        .filter(|part| {
            !part.is_empty() && !part.starts_with("context ") && !part.starts_with("last $")
        })
        .collect();
    (!kept.is_empty()).then(|| kept.join(" · "))
}

#[cfg(test)]
mod tests {
    use super::format_footer_usage;

    #[test]
    fn format_footer_usage_strips_context_and_last_cost() {
        let raw = "tokens 761.7k in/1.6k out · cache last 99% · recent10 79% · session 79% · context ~156.6k/272.0k 58% · last $0.0827 · flips 0/5";
        assert_eq!(
            format_footer_usage(raw).as_deref(),
            Some(
                "tokens 761.7k in/1.6k out · cache last 99% · recent10 79% · session 79% · flips 0/5"
            )
        );
        assert_eq!(
            format_footer_usage("context ~10k/100k 10% · last $0.0100"),
            None
        );
        assert_eq!(format_footer_usage("   "), None);
    }
}
