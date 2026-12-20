//! Unified Activity Tabs pane rendered beneath the active terminal
//! (`Checks` | `Timeline` | `Plan` | `Worldlines` | `Modified`).

use std::collections::HashSet;

use rune::tok::TextStyle;
use rune::{Color, Cursor, El, ScrollSpec, col, el, row, text};
use selt_runtime::plan_board::{BoardSessionStatus, PlanTaskState};
use selt_runtime::timeline::ReviewFileStatus;
use selt_runtime::verify::VerifyState;

use crate::app::AppState;
use crate::plan_board_panel::{PlanBoardTab, format_elapsed_short, short_session_label};
use crate::review_panel::{ButtonStyle, action_pill};
use crate::schedules_runner::now_epoch_ms;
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
    pub(crate) fn select_activity_tab(&mut self, tab: ActivityTab, currently_open: bool) {
        if self.activity_ui.tab == tab && currently_open {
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
        let _ = self.timeline.accept_all_files(&tid);
        self.activity_ui.confirm_clear_files = false;
        self.review_ui.active_path = None;
        if self
            .review_ui
            .undo_revert
            .as_ref()
            .is_some_and(|u| u.terminal_id == tid)
        {
            self.review_ui.undo_revert = None;
        }
        self.refresh_review_hunks();
        self.hide_review_pane_if_empty();
    }

    pub(crate) fn activity_revert_all_files_step(&mut self) {
        let Some(tid) = self.terminals.active_tab().map(|t| t.id.clone()) else {
            return;
        };
        let files: Vec<String> = self
            .timeline
            .modified_files(&tid)
            .into_iter()
            .map(|f| f.rel_path.clone())
            .collect();
        if files.is_empty() {
            self.activity_ui.confirm_clear_files = false;
            return;
        }
        if !self.activity_ui.confirm_clear_files {
            self.activity_ui.confirm_clear_files = true;
            self.push_toast(
                crate::notifications::ToastTone::Warning,
                format!(
                    "Click Confirm Revert all to restore {} modified file(s) to baseline",
                    files.len()
                ),
            );
            return;
        }
        let Some(root) = self.active_root() else {
            self.activity_ui.confirm_clear_files = false;
            return;
        };
        let lease = match self.leases.acquire(&root, "review-revert-all") {
            Ok(l) => l,
            Err(err) => {
                self.activity_ui.confirm_clear_files = false;
                self.push_toast(crate::notifications::ToastTone::Error, err.to_string());
                return;
            }
        };
        let mut reverted = 0usize;
        let mut failed = 0usize;
        for rel in files {
            match self.timeline.revert_file_checked(&tid, &root, &rel, None) {
                Ok(_) => {
                    if let Ok(disk_now) =
                        selt_runtime::workspace::WorkspaceManager::read_text_file(&root, &rel)
                    {
                        self.editor.apply_disk_change(&rel, &disk_now);
                    } else {
                        self.apply_editor_disk_deleted(&rel);
                    }
                    reverted += 1;
                }
                Err(_) => {
                    failed += 1;
                }
            }
        }
        self.leases.release(&lease);
        self.activity_ui.confirm_clear_files = false;
        self.review_ui.active_path = self
            .timeline
            .modified_files(&tid)
            .first()
            .map(|f| f.rel_path.clone());
        self.refresh_tree();
        if self
            .review_ui
            .undo_revert
            .as_ref()
            .is_some_and(|u| u.terminal_id == tid)
        {
            self.review_ui.undo_revert = None;
        }
        self.refresh_review_hunks();
        self.hide_review_pane_if_empty();
        if failed > 0 {
            self.push_toast(
                crate::notifications::ToastTone::Warning,
                format!("Reverted {reverted} file(s); {failed} could not be reverted"),
            );
        } else {
            self.push_success_toast(format!("Reverted {reverted} modified file(s)"));
        }
    }
}

struct TabBadge {
    label: String,
    fg: Color,
    bg: Color,
    mono: bool,
}

impl TabBadge {
    fn plain(label: impl Into<String>, fg: Color, bg: Color) -> Self {
        Self {
            label: label.into(),
            fg,
            bg,
            mono: false,
        }
    }

    fn mono(label: impl Into<String>, fg: Color, bg: Color) -> Self {
        Self {
            label: label.into(),
            fg,
            bg,
            mono: true,
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn activity_tab_button(
    key: &'static str,
    title: &'static str,
    badges: Vec<TabBadge>,
    active: bool,
    currently_open: bool,
    lead_dot: Option<Color>,
    p: SeltPalette,
    tab: ActivityTab,
) -> El {
    let mut label_parts = vec![title.to_string()];
    for b in &badges {
        label_parts.push(b.label.clone());
    }
    let a11y_label = label_parts.join(" ");
    let mut btn = row()
        .key(key)
        .role("tab")
        .label(a11y_label)
        .focusable(true)
        .h_full()
        .px(2.0)
        .w_fit()
        .shrink_by(0.0)
        .center_y()
        .gap(6.0)
        .cursor(Cursor::Pointer)
        .hover(p.bg_hover.alpha(0.45))
        .border_sides(
            [0.0, 0.0, 2.0, 0.0],
            if active { p.accent } else { Color::TRANSPARENT },
        )
        .on_press(move |s: &mut AppState| s.select_activity_tab(tab, currently_open));
    if let Some(dot_col) = lead_dot {
        btn = btn.child(
            el().key("dot")
                .size(6.0, 6.0)
                .radius(3.0)
                .shrink_by(0.0)
                .fill(dot_col)
                .a11y_hidden(),
        );
    }
    btn = btn.child(
        text(title)
            .font(TextStyle::new(12.0, if active { 600.0 } else { 500.0 }))
            .color(if active { p.text } else { p.text_dim })
            .a11y_hidden(),
    );
    for (idx, badge) in badges.into_iter().enumerate() {
        let style = if badge.mono {
            TextStyle::new(11.0, 500.0).mono()
        } else {
            TextStyle::new(11.0, 500.0)
        };
        btn = btn.child(
            el().key(format!("badge-{idx}"))
                .h(18.0)
                .px(6.0)
                .w_fit()
                .shrink_by(0.0)
                .center()
                .radius(999.0)
                .fill(badge.bg)
                .a11y_hidden()
                .child(text(badge.label).font(style).color(badge.fg).a11y_hidden()),
        );
    }
    btn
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
    let active_proj = state.active_project_key();
    let project_notes = state
        .plan_board_ui
        .board_notes
        .iter()
        .filter(|n| n.project_key == active_proj)
        .count();
    let board_sessions = state.visible_plan_board_sessions_for_project(&active_proj);
    let working_sessions: Vec<_> = board_sessions
        .iter()
        .filter(|s| s.status == BoardSessionStatus::Working)
        .collect();
    let done_sessions: Vec<_> = board_sessions
        .iter()
        .filter(|s| s.status == BoardSessionStatus::Done)
        .collect();
    let failed_sessions: Vec<_> = board_sessions
        .iter()
        .filter(|s| s.status == BoardSessionStatus::Failed)
        .collect();
    let has_board_sessions = state
        .plan_board_ui
        .board_sessions
        .iter()
        .any(|s| s.project_key == active_proj);
    let plan_total = state.plan_board_ui.tasks.len();
    let plan_done = state
        .plan_board_ui
        .tasks
        .iter()
        .filter(|t| t.state == PlanTaskState::Done)
        .count();
    let active_tasks: Vec<_> = state
        .plan_board_ui
        .tasks
        .iter()
        .filter(|t| matches!(t.state, PlanTaskState::Active | PlanTaskState::Review))
        .collect();
    let wl_count = state
        .active_root()
        .map(|r| state.worldlines.comparisons_for_project(&r).len())
        .unwrap_or(0);
    let pending_approvals = state
        .plan_board_ui
        .pending_approvals
        .iter()
        .filter(|r| r.parent_terminal_id == tid)
        .count();

    let total_project_exchanges = state
        .plan_board_ui
        .peer_exchanges
        .iter()
        .filter(|e| e.project_key == active_proj)
        .count();
    let project_exchanges: Vec<_> = state
        .plan_board_ui
        .peer_exchanges
        .iter()
        .rev()
        .filter(|e| e.project_key == active_proj)
        .take(3)
        .collect();
    let collab_paused = state.is_collab_paused(&active_proj);
    let has_activity = ev_count > 0
        || mod_count > 0
        || has_verify
        || plan_total > 0
        || wl_count > 0
        || pending_approvals > 0
        || project_notes > 0
        || board_sessions.len() > 1
        || has_board_sessions
        || !project_exchanges.is_empty()
        || collab_paused;
    let body_open = state.activity_ui.expanded.unwrap_or(has_activity);

    let active = state.activity_ui.tab;
    let plan_has_working = !working_sessions.is_empty() || !active_tasks.is_empty();

    let checks_active = body_open && active == ActivityTab::Checks;
    let mut checks_badges = Vec::new();
    if has_verify {
        let tint = verify_tint(verify_info.state, p);
        checks_badges.push(TabBadge::plain(
            verify_info.state.label(),
            tint,
            tint.alpha(0.14),
        ));
    }

    let timeline_active = body_open && active == ActivityTab::Timeline;
    let mut timeline_badges = Vec::new();
    if ev_count > 0 {
        timeline_badges.push(TabBadge::mono(
            ev_count.to_string(),
            if timeline_active {
                p.accent
            } else {
                p.text_dim
            },
            if timeline_active {
                p.accent.alpha(0.16)
            } else {
                p.bg_raised
            },
        ));
    }

    let plan_active = body_open && active == ActivityTab::Plan;
    let mut plan_badges = Vec::new();
    if !working_sessions.is_empty() {
        plan_badges.push(TabBadge::plain(
            format!("{} working", working_sessions.len()),
            p.accent,
            p.accent.alpha(0.14),
        ));
    }
    let secondary_fg = if plan_active && working_sessions.is_empty() {
        p.accent
    } else {
        p.text_dim
    };
    let secondary_bg = if plan_active && working_sessions.is_empty() {
        p.accent.alpha(0.16)
    } else {
        p.bg_raised
    };
    if plan_total > 0 {
        plan_badges.push(TabBadge::mono(
            format!("{plan_done}/{plan_total}"),
            secondary_fg,
            secondary_bg,
        ));
    } else if project_notes > 0 {
        plan_badges.push(TabBadge::plain(
            format!(
                "{project_notes} note{}",
                if project_notes == 1 { "" } else { "s" }
            ),
            secondary_fg,
            secondary_bg,
        ));
    } else if board_sessions.len() > 1 && working_sessions.is_empty() {
        plan_badges.push(TabBadge::plain(
            format!("{} sessions", board_sessions.len()),
            secondary_fg,
            secondary_bg,
        ));
    }

    let wl_active = body_open && active == ActivityTab::Worldlines;
    let mut wl_badges = Vec::new();
    if wl_count > 0 {
        wl_badges.push(TabBadge::mono(
            wl_count.to_string(),
            if wl_active { p.accent } else { p.text_dim },
            if wl_active {
                p.accent.alpha(0.16)
            } else {
                p.bg_raised
            },
        ));
    }

    let files_active = body_open && active == ActivityTab::Files;
    let mut files_badges = Vec::new();
    if mod_count > 0 {
        files_badges.push(TabBadge::mono(
            mod_count.to_string(),
            if files_active { p.accent } else { p.text_dim },
            if files_active {
                p.accent.alpha(0.16)
            } else {
                p.bg_raised
            },
        ));
    }

    let tabs_scroll = row()
        .key("activity-tabs-scroll")
        .grow(1.0)
        .min_w(0.0)
        .h_full()
        .center_y()
        .gap(16.0)
        .scroll_x()
        .child(activity_tab_button(
            "activity-tab-checks",
            "Checks",
            checks_badges,
            checks_active,
            body_open,
            None,
            p,
            ActivityTab::Checks,
        ))
        .child(activity_tab_button(
            "activity-tab-timeline",
            "Timeline",
            timeline_badges,
            timeline_active,
            body_open,
            None,
            p,
            ActivityTab::Timeline,
        ))
        .child(activity_tab_button(
            "activity-tab-plan",
            "Plan",
            plan_badges,
            plan_active,
            body_open,
            plan_has_working.then_some(p.accent),
            p,
            ActivityTab::Plan,
        ))
        .child(activity_tab_button(
            "activity-tab-worldlines",
            "Worldlines",
            wl_badges,
            wl_active,
            body_open,
            None,
            p,
            ActivityTab::Worldlines,
        ))
        .child(activity_tab_button(
            "activity-tab-files",
            "Modified",
            files_badges,
            files_active,
            body_open,
            None,
            p,
            ActivityTab::Files,
        ));

    let mut tab_bar = row()
        .key("activity-tabs-bar")
        .w_full()
        .h(36.0)
        .px(14.0)
        .center_y()
        .gap(8.0)
        .fill(p.bg_panel)
        .border_sides([1.0, 0.0, 0.0, 0.0], p.border.alpha(0.55))
        .child(tabs_scroll);

    if body_open {
        tab_bar = tab_bar.child(
            el().key("activity-close-btn")
                .role("button")
                .label("Close")
                .focusable(true)
                .h(24.0)
                .px(8.0)
                .w_fit()
                .shrink_by(0.0)
                .center()
                .radius(5.0)
                .cursor(Cursor::Pointer)
                .hover(p.bg_hover)
                .on_press(|s: &mut AppState| s.close_activity_body())
                .child(
                    text("Close")
                        .font(TextStyle::new(12.0, 500.0))
                        .color(p.text_dim.alpha(0.65))
                        .a11y_hidden(),
                ),
        );
    }

    let body = match active {
        ActivityTab::Timeline => timeline_strip(state, p).unwrap_or_else(|| {
            row()
                .key("timeline-strip")
                .w_full()
                .px(12.0)
                .py(8.0)
                .center_y()
                .fill(p.bg)
                .border_sides([1.0, 0.0, 0.0, 0.0], p.border.alpha(0.55))
                .child(
                    text("No timeline events yet")
                        .font(TextStyle::new(12.0, 400.0))
                        .color(p.text_dim),
                )
        }),
        ActivityTab::Files => render_files_tab(&files, p),
        ActivityTab::Checks => {
            let tint = verify_tint(verify_info.state, p);
            let cmd = verify_info
                .command
                .as_deref()
                .or(state.checks_ui.detected_label.as_deref())
                .unwrap_or("No test command detected");
            let mut left = row()
                .grow(1.0)
                .min_w(0.0)
                .center_y()
                .gap(8.0)
                .scroll_x()
                .child(
                    text("VERIFY")
                        .font(TextStyle::new(11.0, 500.0))
                        .color(p.text_dim.alpha(0.65))
                        .shrink_by(0.0),
                )
                .child(
                    row()
                        .h(24.0)
                        .px(10.0)
                        .shrink_by(0.0)
                        .center_y()
                        .gap(6.0)
                        .radius(6.0)
                        .fill(tint.alpha(0.12))
                        .child(
                            el().size(6.0, 6.0)
                                .radius(3.0)
                                .shrink_by(0.0)
                                .fill(tint)
                                .a11y_hidden(),
                        )
                        .child(
                            text(verify_info.state.label())
                                .font(TextStyle::new(12.0, 500.0))
                                .color(tint),
                        ),
                )
                .child(
                    text(cmd.to_string())
                        .font(TextStyle::new(12.0, 400.0).mono())
                        .color(p.text_dim)
                        .min_w(0.0)
                        .truncate(),
                );
            if let Some(reason) = &verify_info.stale_reason {
                left = left
                    .child(
                        text("·")
                            .font(TextStyle::new(12.0, 400.0))
                            .color(p.text_dim.alpha(0.5))
                            .shrink_by(0.0),
                    )
                    .child(
                        text(reason.clone())
                            .font(TextStyle::new(12.0, 400.0))
                            .color(p.yellow)
                            .min_w(0.0)
                            .truncate(),
                    );
            }
            row()
                .key("activity-checks-bar")
                .w_full()
                .px(12.0)
                .py(8.0)
                .center_y()
                .gap(8.0)
                .fill(p.bg)
                .border_sides([1.0, 0.0, 0.0, 0.0], p.border.alpha(0.55))
                .child(left)
                .child(
                    el().key("activity-checks-open")
                        .role("button")
                        .label("Open Checks")
                        .focusable(true)
                        .h(24.0)
                        .px(8.0)
                        .w_fit()
                        .shrink_by(0.0)
                        .center()
                        .radius(6.0)
                        .cursor(Cursor::Pointer)
                        .hover(p.bg_hover)
                        .on_press(|s: &mut AppState| s.open_checks_panel())
                        .child(
                            text("Checks ↗")
                                .font(TextStyle::new(12.0, 500.0))
                                .color(p.text_dim)
                                .a11y_hidden(),
                        ),
                )
        }
        ActivityTab::Plan => {
            let now_ms = now_epoch_ms();
            let parent_ids: HashSet<&str> = board_sessions
                .iter()
                .filter_map(|s| s.parent_terminal_id.as_deref())
                .collect();

            let mut left_strip = row().grow(1.0).min_w(0.0).center_y().gap(8.0).scroll_x();

            if plan_has_working {
                left_strip = left_strip.child(
                    text("ACTIVE")
                        .font(TextStyle::new(11.0, 500.0))
                        .color(p.text_dim.alpha(0.65))
                        .shrink_by(0.0),
                );
                for (i, sess) in working_sessions.iter().take(3).enumerate() {
                    let stid = sess.terminal_id.clone();
                    left_strip = left_strip.child(
                        row()
                            .key(format!("activity-working-session-{i}"))
                            .role("button")
                            .label(format!("Focus {}", sess.title))
                            .focusable(true)
                            .h(24.0)
                            .px(10.0)
                            .min_w(0.0)
                            .max_w(340.0)
                            .shrink_by(0.0)
                            .center_y()
                            .gap(8.0)
                            .radius(6.0)
                            .cursor(Cursor::Pointer)
                            .fill(p.accent.alpha(0.12))
                            .hover(p.accent.alpha(0.18))
                            .on_press(move |s: &mut AppState| s.focus_terminal_tab_by_id(&stid))
                            .child(
                                el().size(6.0, 6.0)
                                    .radius(3.0)
                                    .shrink_by(0.0)
                                    .fill(p.accent)
                                    .a11y_hidden(),
                            )
                            .child(
                                text(sess.title.clone())
                                    .font(TextStyle::new(12.0, 500.0))
                                    .color(p.text)
                                    .min_w(0.0)
                                    .truncate()
                                    .a11y_hidden(),
                            )
                            .child(
                                text("Working")
                                    .font(TextStyle::new(12.0, 400.0))
                                    .color(p.accent.alpha(0.85))
                                    .shrink_by(0.0)
                                    .a11y_hidden(),
                            ),
                    );
                }
                for (i, task) in active_tasks.iter().take(2).enumerate() {
                    let dot_col = if task.state == PlanTaskState::Review {
                        p.yellow
                    } else {
                        p.accent
                    };
                    left_strip = left_strip.child(
                        row()
                            .key(format!("activity-active-task-{i}"))
                            .role("button")
                            .label(format!("Open task {}", task.text))
                            .focusable(true)
                            .h(24.0)
                            .px(10.0)
                            .min_w(0.0)
                            .max_w(240.0)
                            .shrink_by(0.0)
                            .center_y()
                            .gap(6.0)
                            .radius(6.0)
                            .cursor(Cursor::Pointer)
                            .fill(p.bg_raised)
                            .hover(p.bg_hover)
                            .on_press(|s: &mut AppState| {
                                s.open_plan_board_on_tab(PlanBoardTab::Tasks);
                            })
                            .child(
                                el().size(6.0, 6.0)
                                    .radius(3.0)
                                    .shrink_by(0.0)
                                    .fill(dot_col)
                                    .a11y_hidden(),
                            )
                            .child(
                                text(task.text.clone())
                                    .font(TextStyle::new(12.0, 400.0))
                                    .color(p.text_dim)
                                    .min_w(0.0)
                                    .truncate()
                                    .a11y_hidden(),
                            ),
                    );
                }
                if !done_sessions.is_empty() {
                    let done_text = if done_sessions.len() <= 4 {
                        let names = done_sessions
                            .iter()
                            .map(|s| short_session_label(&s.title, false))
                            .collect::<Vec<_>>()
                            .join(", ");
                        format!("{} done ({names})", done_sessions.len())
                    } else {
                        format!("{} done", done_sessions.len())
                    };
                    left_strip = left_strip
                        .child(
                            text("·")
                                .font(TextStyle::new(12.0, 400.0))
                                .color(p.text_dim.alpha(0.5))
                                .shrink_by(0.0),
                        )
                        .child(
                            row()
                                .key("activity-done-summary")
                                .role("button")
                                .label("View completed sessions in Plan Board")
                                .focusable(true)
                                .center_y()
                                .gap(6.0)
                                .px(4.0)
                                .py(2.0)
                                .radius(4.0)
                                .shrink_by(0.0)
                                .cursor(Cursor::Pointer)
                                .hover(p.bg_hover)
                                .on_press(|s: &mut AppState| {
                                    s.open_plan_board_on_tab(PlanBoardTab::Sessions);
                                })
                                .child(
                                    text("✓")
                                        .font(TextStyle::new(12.0, 600.0))
                                        .color(p.green)
                                        .a11y_hidden(),
                                )
                                .child(
                                    text(done_text)
                                        .font(TextStyle::new(12.0, 400.0))
                                        .color(p.text_dim)
                                        .a11y_hidden(),
                                ),
                        );
                }
                if !failed_sessions.is_empty() {
                    left_strip = left_strip.child(
                        text(format!("{} failed", failed_sessions.len()))
                            .font(TextStyle::new(12.0, 500.0))
                            .color(p.red)
                            .shrink_by(0.0),
                    );
                }
            } else {
                let mut quiet_parts = Vec::new();
                if plan_total > 0 {
                    quiet_parts.push(format!("{plan_done}/{plan_total} tasks"));
                }
                if !done_sessions.is_empty() {
                    quiet_parts.push(format!("{} done", done_sessions.len()));
                }
                if !failed_sessions.is_empty() {
                    quiet_parts.push(format!("{} failed", failed_sessions.len()));
                }
                if project_notes > 0 {
                    quiet_parts.push(format!(
                        "{project_notes} note{}",
                        if project_notes == 1 { "" } else { "s" }
                    ));
                }
                if collab_paused {
                    quiet_parts.push("collab paused".to_string());
                }
                let quiet_summary = if quiet_parts.is_empty() {
                    "No active work".to_string()
                } else {
                    quiet_parts.join(" · ")
                };
                left_strip = left_strip.child(
                    text(quiet_summary)
                        .font(TextStyle::new(12.0, 400.0))
                        .color(if collab_paused { p.yellow } else { p.text_dim })
                        .min_w(0.0)
                        .truncate(),
                );
            }

            let active_strip = row()
                .key("activity-plan-bar")
                .w_full()
                .px(12.0)
                .py(8.0)
                .center_y()
                .gap(8.0)
                .fill(p.bg)
                .border_sides([1.0, 0.0, 0.0, 0.0], p.border.alpha(0.55))
                .child(left_strip)
                .child(
                    el().key("activity-plan-open")
                        .role("button")
                        .label("Open Plan Board")
                        .focusable(true)
                        .h(24.0)
                        .px(8.0)
                        .w_fit()
                        .shrink_by(0.0)
                        .center()
                        .radius(6.0)
                        .cursor(Cursor::Pointer)
                        .hover(p.bg_hover)
                        .on_press(|s: &mut AppState| s.open_plan_board_panel())
                        .child(
                            text("Plan Board ↗")
                                .font(TextStyle::new(12.0, 500.0))
                                .color(p.text_dim)
                                .a11y_hidden(),
                        ),
                );

            if project_exchanges.is_empty() {
                active_strip
            } else {
                let mut msg_list = col()
                    .key("activity-plan-messages")
                    .w_full()
                    .py(4.0)
                    .fill(p.bg)
                    .border_sides([1.0, 0.0, 0.0, 0.0], p.border.alpha(0.55));
                for (i, ex) in project_exchanges.iter().enumerate() {
                    let from_is_parent = ex
                        .from_terminal_id
                        .as_deref()
                        .is_some_and(|id| parent_ids.contains(id));
                    let to_is_parent = parent_ids.contains(ex.to_terminal_id.as_str());
                    let from_short = short_session_label(&ex.from_title, from_is_parent);
                    let to_short = short_session_label(&ex.to_title, to_is_parent);
                    let to_tid = ex.to_terminal_id.clone();
                    let label = format!("{} → {}: {}", ex.from_title, ex.to_title, ex.summary);

                    let from_tone = crate::plan_board_view::peer_badge_color(&from_short, p);
                    let mut route = row().w(104.0).shrink_by(0.0).center_y().gap(6.0);
                    if let Some(ref ftid) = ex.from_terminal_id {
                        let ftid_click = ftid.clone();
                        route = route.child(
                            el().key(format!("activity-peer-from-{i}"))
                                .role("button")
                                .label(format!("Focus {}", ex.from_title))
                                .focusable(true)
                                .px(6.0)
                                .py(2.0)
                                .radius(4.0)
                                .shrink_by(0.0)
                                .cursor(Cursor::Pointer)
                                .fill(from_tone.alpha(0.14))
                                .hover(p.bg_hover)
                                .on_press(move |s: &mut AppState| {
                                    s.focus_terminal_tab_by_id(&ftid_click);
                                })
                                .child(
                                    text(from_short)
                                        .font(TextStyle::new(11.0, 600.0).mono())
                                        .color(from_tone)
                                        .a11y_hidden(),
                                ),
                        );
                    } else {
                        route = route.child(
                            el().px(6.0)
                                .py(2.0)
                                .radius(4.0)
                                .shrink_by(0.0)
                                .fill(from_tone.alpha(0.14))
                                .child(
                                    text(from_short)
                                        .font(TextStyle::new(11.0, 600.0).mono())
                                        .color(from_tone)
                                        .a11y_hidden(),
                                ),
                        );
                    }
                    route = route
                        .child(
                            text("→")
                                .font(TextStyle::new(11.0, 400.0))
                                .color(p.text_dim.alpha(0.55))
                                .shrink_by(0.0)
                                .a11y_hidden(),
                        )
                        .child(
                            el().px(6.0)
                                .py(2.0)
                                .radius(4.0)
                                .min_w(0.0)
                                .fill(p.bg_raised)
                                .child(
                                    text(to_short)
                                        .font(TextStyle::new(11.0, 500.0).mono())
                                        .color(p.text_dim)
                                        .truncate()
                                        .a11y_hidden(),
                                ),
                        );

                    let ex_row = row()
                        .key(format!("activity-peer-exchange-{i}"))
                        .role("button")
                        .label(label)
                        .focusable(true)
                        .w_full()
                        .px(12.0)
                        .py(6.0)
                        .center_y()
                        .gap(12.0)
                        .cursor(Cursor::Pointer)
                        .fill(p.bg)
                        .hover(p.bg_panel)
                        .on_press(move |s: &mut AppState| s.focus_terminal_tab_by_id(&to_tid))
                        .child(route)
                        .child(
                            text(ex.summary.clone())
                                .font(TextStyle::new(12.0, 400.0))
                                .color(p.text.alpha(0.92))
                                .grow(1.0)
                                .min_w(0.0)
                                .truncate()
                                .a11y_hidden(),
                        )
                        .child(
                            text(format_elapsed_short(ex.timestamp_ms, now_ms))
                                .font(TextStyle::new(11.0, 400.0).mono())
                                .color(p.text_dim.alpha(0.65))
                                .shrink_by(0.0)
                                .a11y_hidden(),
                        );
                    msg_list = msg_list.child(ex_row);
                }

                if total_project_exchanges > 3 {
                    msg_list = msg_list.child(
                        row()
                            .key("activity-peer-view-all-row")
                            .w_full()
                            .px(12.0)
                            .py(3.0)
                            .justify_end()
                            .child(
                                el().key("activity-peer-view-all")
                                    .role("button")
                                    .label("View all messages in Plan Board")
                                    .focusable(true)
                                    .px(5.0)
                                    .py(1.0)
                                    .radius(4.0)
                                    .cursor(Cursor::Pointer)
                                    .hover(p.bg_hover)
                                    .on_press(|s: &mut AppState| {
                                        s.open_plan_board_on_tab(PlanBoardTab::Messages);
                                    })
                                    .child(
                                        text(format!(
                                            "View all {total_project_exchanges} messages in Plan Board →"
                                        ))
                                        .font(TextStyle::new(11.0, 500.0))
                                        .color(p.text_dim)
                                        .a11y_hidden(),
                                    ),
                            ),
                    );
                }

                col()
                    .key("activity-plan-body")
                    .w_full()
                    .fill(p.bg)
                    .child(active_strip)
                    .child(msg_list)
            }
        }
        ActivityTab::Worldlines => {
            let comparisons = state
                .active_root()
                .map(|r| state.worldlines.comparisons_for_project(&r))
                .unwrap_or_default();
            let mut left = row().grow(1.0).min_w(0.0).center_y().gap(8.0).scroll_x();
            if comparisons.is_empty() {
                left = left.child(
                    text("Fork a completed run to compare two approaches.")
                        .font(TextStyle::new(12.0, 400.0))
                        .color(p.text_dim)
                        .min_w(0.0)
                        .truncate(),
                );
            } else {
                left = left
                    .child(
                        text("WORLDLINES")
                            .font(TextStyle::new(11.0, 500.0))
                            .color(p.text_dim.alpha(0.65))
                            .shrink_by(0.0),
                    )
                    .child(
                        row()
                            .h(24.0)
                            .px(10.0)
                            .shrink_by(0.0)
                            .center_y()
                            .radius(6.0)
                            .fill(p.accent.alpha(0.12))
                            .child(
                                text(format!("{} active", comparisons.len()))
                                    .font(TextStyle::new(12.0, 500.0))
                                    .color(p.accent),
                            ),
                    );
                for (i, cmp) in comparisons.iter().take(2).enumerate() {
                    let chip_text = cmp
                        .challenge_prompt
                        .as_deref()
                        .filter(|s| !s.trim().is_empty())
                        .unwrap_or(cmp.id.as_str())
                        .to_string();
                    left = left.child(
                        el().key(format!("activity-worldline-chip-{i}"))
                            .role("button")
                            .label(format!("Open worldline {chip_text}"))
                            .focusable(true)
                            .h(24.0)
                            .px(10.0)
                            .min_w(0.0)
                            .max_w(240.0)
                            .shrink_by(0.0)
                            .center()
                            .radius(6.0)
                            .cursor(Cursor::Pointer)
                            .fill(p.bg_raised)
                            .hover(p.bg_hover)
                            .on_press(|s: &mut AppState| s.open_worldlines_panel())
                            .child(
                                text(chip_text)
                                    .font(TextStyle::new(12.0, 400.0))
                                    .color(p.text_dim)
                                    .min_w(0.0)
                                    .truncate()
                                    .a11y_hidden(),
                            ),
                    );
                }
            }
            row()
                .key("activity-worldlines-bar")
                .w_full()
                .px(12.0)
                .py(8.0)
                .center_y()
                .gap(8.0)
                .fill(p.bg)
                .border_sides([1.0, 0.0, 0.0, 0.0], p.border.alpha(0.55))
                .child(left)
                .child(
                    el().key("activity-worldlines-open")
                        .role("button")
                        .label("Open Worldlines")
                        .focusable(true)
                        .h(24.0)
                        .px(8.0)
                        .w_fit()
                        .shrink_by(0.0)
                        .center()
                        .radius(6.0)
                        .cursor(Cursor::Pointer)
                        .hover(p.bg_hover)
                        .on_press(|s: &mut AppState| s.open_worldlines_panel())
                        .child(
                            text("Worldlines ↗")
                                .font(TextStyle::new(12.0, 500.0))
                                .color(p.text_dim)
                                .a11y_hidden(),
                        ),
                )
        }
    };

    let mut out = col().key("activity-pane").w_full();
    let selected_id = state.plan_board_ui.selected_approval_request_id.as_deref();
    let banner_req = selected_id
        .and_then(|sel| {
            state
                .plan_board_ui
                .pending_approvals
                .iter()
                .find(|r| r.parent_terminal_id == tid && r.request_id == sel)
        })
        .or_else(|| {
            state
                .plan_board_ui
                .pending_approvals
                .iter()
                .find(|r| r.parent_terminal_id == tid)
        });
    if let Some(req) = banner_req {
        let req_id_approve = req.request_id.clone();
        let req_id_deny = req.request_id.clone();
        out = out.child(
            row()
                .key("activity-subagent-approval")
                .w_full()
                .px(12.0)
                .py(6.0)
                .center_y()
                .gap(8.0)
                .fill(p.yellow.alpha(0.08))
                .border_sides([1.0, 0.0, 0.0, 0.0], p.yellow.alpha(0.35))
                .child(
                    text(format!("Subagent {} asks: {}", req.run_id, req.command))
                        .font(TextStyle::new(12.0, 400.0).mono())
                        .color(p.text)
                        .grow(1.0)
                        .min_w(0.0)
                        .truncate(),
                )
                .child(action_pill(
                    "activity-subagent-approve",
                    "Approve",
                    ButtonStyle::Tinted(p.green),
                    p,
                    move |s| {
                        s.decide_subagent_approval_by_id(&req_id_approve, true);
                    },
                ))
                .child(action_pill(
                    "activity-subagent-deny",
                    "Deny",
                    ButtonStyle::Tinted(p.red),
                    p,
                    move |s| {
                        s.decide_subagent_approval_by_id(&req_id_deny, false);
                    },
                )),
        );
    }
    out = out.child(tab_bar);
    if body_open {
        out = out.child(body);
    }
    Some(out)
}

fn render_files_tab(files: &[&selt_runtime::timeline::ReviewedFile], p: SeltPalette) -> El {
    let mono = TextStyle::new(12.0, 400.0).mono();
    let mut header = row()
        .key("activity-files-header")
        .w_full()
        .px(12.0)
        .py(8.0)
        .center_y()
        .gap(8.0)
        .fill(p.bg)
        .child(
            text("MODIFIED")
                .font(TextStyle::new(11.0, 500.0))
                .color(p.text_dim.alpha(0.65))
                .shrink_by(0.0),
        )
        .child(
            text(if files.is_empty() {
                "No pending modified files.".to_string()
            } else if files.len() == 1 {
                "1 file".to_string()
            } else {
                format!("{} files", files.len())
            })
            .font(TextStyle::new(12.0, 400.0))
            .color(p.text_dim)
            .grow(1.0)
            .min_w(0.0)
            .truncate(),
        );

    if !files.is_empty() {
        header = header.child(
            el().key("activity-files-open")
                .role("button")
                .label("Open Review")
                .focusable(true)
                .h(24.0)
                .px(8.0)
                .w_fit()
                .shrink_by(0.0)
                .center()
                .radius(6.0)
                .cursor(Cursor::Pointer)
                .hover(p.bg_hover)
                .on_press(|s: &mut AppState| s.open_review_for_active_terminal())
                .child(
                    text("Review ↗")
                        .font(TextStyle::new(12.0, 500.0))
                        .color(p.text_dim)
                        .a11y_hidden(),
                ),
        );
    }

    let mut container = col()
        .key("activity-files-pane")
        .w_full()
        .fill(p.bg)
        .border_sides([1.0, 0.0, 0.0, 0.0], p.border.alpha(0.55))
        .child(header);

    if !files.is_empty() {
        let mut list = col()
            .key("activity-files-list")
            .w_full()
            .max_h(112.0)
            .py(4.0)
            .fill(p.bg)
            .border_sides([1.0, 0.0, 0.0, 0.0], p.border.alpha(0.55))
            .scroll(ScrollSpec::default());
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
                    .px(12.0)
                    .py(6.0)
                    .center_y()
                    .gap(10.0)
                    .cursor(Cursor::Pointer)
                    .fill(p.bg)
                    .hover(p.bg_panel)
                    .on_press(move |s: &mut AppState| s.open_review_on_file(&rel))
                    .child(
                        el().px(6.0)
                            .py(2.0)
                            .radius(4.0)
                            .shrink_by(0.0)
                            .fill(badge_col.alpha(0.14))
                            .child(
                                text(file.status.badge())
                                    .font(TextStyle::new(11.0, 600.0).mono())
                                    .color(badge_col)
                                    .a11y_hidden(),
                            ),
                    )
                    .child(
                        text(file.rel_path.clone())
                            .font(mono)
                            .color(p.text.alpha(0.92))
                            .grow(1.0)
                            .min_w(0.0)
                            .truncate()
                            .a11y_hidden(),
                    ),
            );
        }
        container = container.child(list);
    }

    container
}
