//! Unified Activity Tabs pane rendered beneath the active terminal
//! (`Checks` | `Timeline` | `Plan` | `Worldlines` | `Modified`).

use rune::tok::{TextStyle, radius, space, type_};
use rune::{Color, Cursor, El, ScrollSpec, col, el, row, text};
use selt_runtime::plan_board::PlanTaskState;
use selt_runtime::timeline::ReviewFileStatus;
use selt_runtime::verify::VerifyState;

use crate::app::AppState;
use crate::review_panel::action_pill;
use crate::theme::SeltPalette;
use crate::timeline_bar::timeline_strip;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum ActivityTab {
    #[default]
    Timeline,
    Files,
    Checks,
    Plan,
    Worldlines,
}

#[derive(Default)]
pub(crate) struct ActivityUiState {
    pub(crate) tab: ActivityTab,
    pub(crate) expanded: Option<bool>,
    pub(crate) confirm_clear_files: bool,
}

impl AppState {
    pub(crate) fn select_activity_tab(&mut self, tab: ActivityTab) {
        if self.activity_ui.tab == tab && self.activity_ui.expanded == Some(true) {
            self.activity_ui.expanded = Some(false);
        } else {
            self.activity_ui.tab = tab;
            self.activity_ui.expanded = Some(true);
        }
        self.activity_ui.confirm_clear_files = false;
    }

    pub(crate) fn close_activity_body(&mut self) {
        self.activity_ui.expanded = Some(false);
        self.activity_ui.confirm_clear_files = false;
    }

    pub(crate) fn activity_accept_all_files(&mut self) {
        let Some(tid) = self.terminals.active_tab().map(|t| t.id.clone()) else {
            return;
        };
        let count = self.timeline.accept_all_files(&tid);
        self.activity_ui.confirm_clear_files = false;
        self.review_ui.active_path = None;
        self.refresh_review_hunks();
        self.status_message = Some(format!("Accepted {count} modified file(s)"));
    }

    pub(crate) fn activity_clear_files_step(&mut self) {
        let Some(tid) = self.terminals.active_tab().map(|t| t.id.clone()) else {
            return;
        };
        if self.timeline.modified_count(&tid) == 0 {
            self.activity_ui.confirm_clear_files = false;
            return;
        }
        if !self.activity_ui.confirm_clear_files {
            self.activity_ui.confirm_clear_files = true;
            self.status_message = Some("Click Clear again to dismiss modified file list".into());
            return;
        }
        let count = self.timeline.accept_all_files(&tid);
        self.activity_ui.confirm_clear_files = false;
        self.review_ui.active_path = None;
        self.refresh_review_hunks();
        self.status_message = Some(format!("Cleared {count} modified file(s)"));
    }
}

fn tab_button(
    key: &'static str,
    label: String,
    active: bool,
    accent: Color,
    p: SeltPalette,
    tab: ActivityTab,
) -> El {
    el().key(key)
        .role("tab")
        .label(label.clone())
        .focusable(true)
        .h(22.0)
        .px(space::S2)
        .w_fit()
        .shrink_by(0.0)
        .center()
        .radius(6.0)
        .cursor(Cursor::Pointer)
        .fill(if active {
            p.bg_raised
        } else {
            Color::TRANSPARENT
        })
        .border(1.0, if active { p.border } else { Color::TRANSPARENT })
        .hover(p.bg_hover)
        .on_press(move |s: &mut AppState| s.select_activity_tab(tab))
        .child(
            text(label)
                .font(TextStyle::new(11.5, 500.0))
                .color(if active { accent } else { p.text_dim })
                .a11y_hidden(),
        )
}

fn status_badge_color(status: ReviewFileStatus, p: SeltPalette) -> Color {
    match status {
        ReviewFileStatus::Created => p.green,
        ReviewFileStatus::Modified => p.accent,
        ReviewFileStatus::Deleted => p.red,
    }
}

fn verify_tint(state: VerifyState, p: SeltPalette) -> Color {
    match state {
        VerifyState::Pass => p.green,
        VerifyState::Fail | VerifyState::Timeout => p.red,
        VerifyState::Running => p.accent,
        VerifyState::Stale | VerifyState::Cancelled => p.yellow,
        VerifyState::Untested => p.text_dim,
    }
}

pub(crate) fn activity_pane(state: &AppState, p: SeltPalette) -> Option<El> {
    let tid = state.terminals.active_tab()?.id.clone();
    let ev_count = state.timeline.events_for(&tid).len();
    let files = state.timeline.modified_files(&tid);
    let mod_count = files.len();
    let verify_info = state.verify.info_for(&tid);
    let has_verify = verify_info.state != VerifyState::Untested;
    let plan_total = state.plan_board_ui.tasks.len();
    let plan_done = state
        .plan_board_ui
        .tasks
        .iter()
        .filter(|t| t.state == PlanTaskState::Done)
        .count();
    let wl_count = state
        .active_root()
        .map(|r| state.worldlines.comparisons_for_project(&r).len())
        .unwrap_or(0);
    let pending_approvals = state.plan_board_ui.pending_approvals.len();

    let has_activity = ev_count > 0
        || mod_count > 0
        || has_verify
        || plan_total > 0
        || wl_count > 0
        || pending_approvals > 0;
    let body_open = state.activity_ui.expanded.unwrap_or(has_activity);

    let active = state.activity_ui.tab;
    let checks_label = if has_verify {
        format!("Checks · {}", verify_info.state.label())
    } else {
        "Checks".to_string()
    };
    let plan_label = if plan_total > 0 {
        format!("Plan ({plan_done}/{plan_total})")
    } else {
        "Plan".to_string()
    };
    let wl_label = if wl_count > 0 {
        format!("Worldlines ({wl_count})")
    } else {
        "Worldlines".to_string()
    };

    let tabs_scroll = row()
        .grow(1.0)
        .min_w(0.0)
        .center_y()
        .gap(6.0)
        .scroll_x()
        .child(tab_button(
            "activity-tab-checks",
            checks_label,
            body_open && active == ActivityTab::Checks,
            verify_tint(verify_info.state, p),
            p,
            ActivityTab::Checks,
        ))
        .child(tab_button(
            "activity-tab-timeline",
            if ev_count > 0 {
                format!("Timeline ({ev_count})")
            } else {
                "Timeline".into()
            },
            body_open && active == ActivityTab::Timeline,
            p.text,
            p,
            ActivityTab::Timeline,
        ))
        .child(tab_button(
            "activity-tab-plan",
            plan_label,
            body_open && active == ActivityTab::Plan,
            p.text,
            p,
            ActivityTab::Plan,
        ))
        .child(tab_button(
            "activity-tab-worldlines",
            wl_label,
            body_open && active == ActivityTab::Worldlines,
            if wl_count > 0 { p.accent } else { p.text },
            p,
            ActivityTab::Worldlines,
        ))
        .child(tab_button(
            "activity-tab-files",
            if mod_count > 0 {
                format!("Modified ({mod_count})")
            } else {
                "Modified".into()
            },
            body_open && active == ActivityTab::Files,
            if mod_count > 0 { p.accent } else { p.text },
            p,
            ActivityTab::Files,
        ));

    let mut tab_bar = row()
        .key("activity-tabs-bar")
        .w_full()
        .h(34.0)
        .px(10.0)
        .center_y()
        .gap(8.0)
        .fill(p.bg_panel)
        .border_sides([1.0, 0.0, 0.0, 0.0], p.border)
        .child(tabs_scroll);

    if body_open {
        tab_bar = tab_bar.child(action_pill(
            "activity-close-btn",
            "Close",
            p.text_dim,
            Color::TRANSPARENT,
            p,
            |s| s.close_activity_body(),
        ));
    }

    let body = match active {
        ActivityTab::Timeline => timeline_strip(state, p).unwrap_or_else(|| {
            row()
                .key("timeline-strip")
                .w_full()
                .h(30.0)
                .px(10.0)
                .center_y()
                .fill(p.bg_panel)
                .border_sides([1.0, 0.0, 0.0, 0.0], p.border)
                .child(
                    text("No timeline events yet")
                        .font(type_::LABEL)
                        .color(p.text_dim),
                )
        }),
        ActivityTab::Files => render_files_tab(state, &files, p),
        ActivityTab::Checks => row()
            .key("activity-checks-bar")
            .w_full()
            .h(34.0)
            .px(10.0)
            .center_y()
            .gap(8.0)
            .fill(p.bg_panel)
            .border_sides([1.0, 0.0, 0.0, 0.0], p.border)
            .child(
                text(format!("Verify: {}", verify_info.state.label()))
                    .font(TextStyle::new(11.5, 500.0).mono())
                    .color(verify_tint(verify_info.state, p))
                    .grow(1.0)
                    .min_w(0.0)
                    .truncate(),
            )
            .child(action_pill(
                "activity-checks-run",
                "Run Verify",
                p.accent,
                p.bg_raised,
                p,
                |s| s.run_verify_for_active_terminal(),
            ))
            .child(action_pill(
                "activity-checks-open",
                "Open Checks",
                p.text,
                p.bg_raised,
                p,
                |s| s.open_checks_panel(),
            )),
        ActivityTab::Plan => row()
            .key("activity-plan-bar")
            .w_full()
            .h(34.0)
            .px(10.0)
            .center_y()
            .gap(8.0)
            .fill(p.bg_panel)
            .border_sides([1.0, 0.0, 0.0, 0.0], p.border)
            .child(
                text(format!("Plan tasks: {plan_done}/{plan_total} done"))
                    .font(TextStyle::new(11.5, 500.0).mono())
                    .color(p.text_dim)
                    .grow(1.0)
                    .min_w(0.0)
                    .truncate(),
            )
            .child(action_pill(
                "activity-plan-open",
                "Open Plan Board",
                p.accent,
                p.bg_raised,
                p,
                |s| s.open_plan_board_panel(),
            )),
        ActivityTab::Worldlines => row()
            .key("activity-worldlines-bar")
            .w_full()
            .h(34.0)
            .px(10.0)
            .center_y()
            .gap(8.0)
            .fill(p.bg_panel)
            .border_sides([1.0, 0.0, 0.0, 0.0], p.border)
            .child(
                text(if wl_count > 0 {
                    format!("Worldlines: {wl_count} comparison(s)")
                } else {
                    "Fork a completed run to compare two approaches.".to_string()
                })
                .font(TextStyle::new(11.5, 500.0).mono())
                .color(p.text_dim)
                .grow(1.0)
                .min_w(0.0)
                .truncate(),
            )
            .child(action_pill(
                "activity-worldlines-open",
                "Open Worldlines",
                p.accent,
                p.bg_raised,
                p,
                |s| s.open_worldlines_panel(),
            )),
    };

    let mut out = col().key("activity-pane").w_full();
    if let Some(req) = state.plan_board_ui.pending_approvals.first() {
        out = out.child(
            row()
                .key("activity-subagent-approval")
                .w_full()
                .h(32.0)
                .px(space::S2)
                .center_y()
                .gap(6.0)
                .fill(p.bg_raised)
                .border_sides([1.0, 0.0, 0.0, 0.0], p.yellow.alpha(0.45))
                .child(
                    text(format!("Subagent {} asks: {}", req.run_id, req.command))
                        .font(TextStyle::new(11.0, 500.0).mono())
                        .color(p.text)
                        .grow(1.0)
                        .min_w(0.0)
                        .truncate(),
                )
                .child(action_pill(
                    "activity-subagent-approve",
                    "Approve",
                    p.green,
                    p.bg_panel,
                    p,
                    |s| s.decide_subagent_approval(0, true),
                ))
                .child(action_pill(
                    "activity-subagent-deny",
                    "Deny",
                    p.red,
                    p.bg_panel,
                    p,
                    |s| s.decide_subagent_approval(0, false),
                )),
        );
    }
    out = out.child(tab_bar);
    if body_open {
        out = out.child(body);
    }
    Some(out)
}

fn render_files_tab(
    state: &AppState,
    files: &[&selt_runtime::timeline::ReviewedFile],
    p: SeltPalette,
) -> El {
    let mono = TextStyle::new(11.5, 500.0).mono();
    let clear_label = if state.activity_ui.confirm_clear_files {
        "Confirm Clear"
    } else {
        "Clear"
    };
    let mut header = row()
        .w_full()
        .h(34.0)
        .px(10.0)
        .center_y()
        .gap(6.0)
        .fill(p.bg_panel)
        .child(
            text(format!("{} modified file(s)", files.len()))
                .font(type_::LABEL)
                .color(p.text_dim)
                .grow(1.0)
                .min_w(0.0)
                .truncate(),
        );

    if !files.is_empty() {
        header = header
            .child(action_pill(
                "activity-files-accept-all",
                "Accept all",
                p.green,
                p.bg_raised,
                p,
                |s| s.activity_accept_all_files(),
            ))
            .child(action_pill(
                "activity-files-clear",
                clear_label,
                if state.activity_ui.confirm_clear_files {
                    p.red
                } else {
                    p.text_dim
                },
                p.bg_raised,
                p,
                |s| s.activity_clear_files_step(),
            ));
    }

    let mut list = col()
        .w_full()
        .max_h(110.0)
        .px(space::S2)
        .pb(4.0)
        .gap(2.0)
        .scroll(ScrollSpec::default());
    if files.is_empty() {
        list = list.child(
            text("No pending modified files.")
                .font(type_::LABEL)
                .color(p.text_dim),
        );
    } else {
        for (idx, file) in files.iter().enumerate() {
            let rel = file.rel_path.clone();
            let badge_col = status_badge_color(file.status, p);
            list = list.child(
                row()
                    .key(format!("activity-file-{idx}"))
                    .role("button")
                    .label(format!("Review {}", file.rel_path))
                    .focusable(true)
                    .w_full()
                    .h(22.0)
                    .px(space::S1)
                    .center_y()
                    .gap(6.0)
                    .radius(radius::SM)
                    .hover(p.bg_hover)
                    .on_press(move |s: &mut AppState| s.open_review_on_file(&rel))
                    .child(
                        text(file.status.badge())
                            .font(TextStyle::new(10.5, 600.0).mono())
                            .color(badge_col)
                            .a11y_hidden(),
                    )
                    .child(
                        text(file.rel_path.clone())
                            .font(mono)
                            .color(p.text)
                            .truncate()
                            .a11y_hidden(),
                    ),
            );
        }
    }

    col()
        .key("activity-files-pane")
        .w_full()
        .fill(p.bg_panel)
        .border_sides([1.0, 0.0, 0.0, 0.0], p.border)
        .child(header)
        .child(list)
}
