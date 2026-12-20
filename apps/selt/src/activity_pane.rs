//! Unified Activity Tabs pane rendered beneath the active terminal
//! (`Checks` | `Timeline` | `Plan` | `Worldlines` | `Modified`).

use rune::tok::{TextStyle, radius, space, type_};
use rune::{Color, Cursor, El, ScrollSpec, col, el, row, text};
use selt_runtime::plan_board::PlanTaskState;
use selt_runtime::timeline::ReviewFileStatus;
use selt_runtime::verify::VerifyState;
use selt_terminal::state::TerminalTabKind;

use crate::app::AppState;
use crate::review_panel::{ButtonStyle, action_pill};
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

fn tab_button(
    key: &'static str,
    label: String,
    active: bool,
    currently_open: bool,
    accent: Color,
    p: SeltPalette,
    tab: ActivityTab,
) -> El {
    el().key(key)
        .role("tab")
        .label(label.clone())
        .focusable(true)
        .h(22.0)
        .px(7.0)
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
        .on_press(move |s: &mut AppState| s.select_activity_tab(tab, currently_open))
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
    let active_proj = state.active_project_key();
    let project_notes = state
        .plan_board_ui
        .board_notes
        .iter()
        .filter(|n| n.project_key == active_proj)
        .count();
    let live_sessions = state
        .terminals
        .tabs
        .iter()
        .filter(|t| {
            t.project_key == active_proj
                && t.exited_code.is_none()
                && matches!(
                    t.kind,
                    TerminalTabKind::Agent { .. } | TerminalTabKind::ExternalCli { .. }
                )
        })
        .count();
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
        || live_sessions > 1
        || has_board_sessions
        || !project_exchanges.is_empty()
        || collab_paused;
    let body_open = state.activity_ui.expanded.unwrap_or(has_activity);

    let active = state.activity_ui.tab;
    let checks_label = if has_verify {
        format!("Checks · {}", verify_info.state.label())
    } else {
        "Checks".to_string()
    };
    let plan_label = {
        let mut parts = Vec::new();
        if plan_total > 0 {
            parts.push(format!("({plan_done}/{plan_total})"));
        }
        if live_sessions > 1 {
            parts.push(format!("{live_sessions} live"));
        }
        if project_notes > 0 {
            parts.push(format!(
                "{project_notes} note{}",
                if project_notes == 1 { "" } else { "s" }
            ));
        }
        if parts.is_empty() {
            "Plan".to_string()
        } else if plan_total > 0 {
            if parts.len() > 1 {
                format!("Plan {} · {}", parts[0], parts[1..].join(" · "))
            } else {
                format!("Plan {}", parts[0])
            }
        } else {
            format!("Plan · {}", parts.join(" · "))
        }
    };
    let plan_summary = {
        let mut parts = Vec::new();
        if plan_total > 0 {
            parts.push(format!("tasks: {plan_done}/{plan_total} done"));
        }
        if live_sessions > 0 || has_board_sessions {
            parts.push(format!(
                "{live_sessions} session{}",
                if live_sessions == 1 { "" } else { "s" }
            ));
        }
        if project_notes > 0 {
            parts.push(format!(
                "{project_notes} note{}",
                if project_notes == 1 { "" } else { "s" }
            ));
        }
        if parts.is_empty() {
            "Plan tasks: 0/0 done".to_string()
        } else if plan_total > 0 {
            format!("Plan {}", parts.join(" · "))
        } else {
            format!("Plan · {}", parts.join(" · "))
        }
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
        .gap(4.0)
        .scroll_x()
        .child(tab_button(
            "activity-tab-checks",
            checks_label,
            body_open && active == ActivityTab::Checks,
            body_open,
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
            body_open,
            p.text,
            p,
            ActivityTab::Timeline,
        ))
        .child(tab_button(
            "activity-tab-plan",
            plan_label,
            body_open && active == ActivityTab::Plan,
            body_open,
            p.text,
            p,
            ActivityTab::Plan,
        ))
        .child(tab_button(
            "activity-tab-worldlines",
            wl_label,
            body_open && active == ActivityTab::Worldlines,
            body_open,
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
            body_open,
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
            ButtonStyle::Ghost,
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
            .gap(6.0)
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
                "activity-checks-open",
                "Open Checks",
                ButtonStyle::Secondary,
                p,
                |s| s.open_checks_panel(),
            ))
            .child(if verify_info.state == VerifyState::Running {
                action_pill(
                    "activity-checks-run",
                    "Cancel",
                    ButtonStyle::Tinted(p.red),
                    p,
                    |s| s.cancel_verify_for_active_terminal(),
                )
            } else {
                action_pill(
                    "activity-checks-run",
                    "Run Verify",
                    ButtonStyle::Primary,
                    p,
                    |s| s.run_verify_for_active_terminal(),
                )
            }),
        ActivityTab::Plan => {
            let show_collab_toggle = live_sessions > 1
                || has_board_sessions
                || project_notes > 0
                || !project_exchanges.is_empty()
                || collab_paused;
            let mut bar = row()
                .key("activity-plan-bar")
                .w_full()
                .h(34.0)
                .px(10.0)
                .center_y()
                .gap(8.0)
                .fill(p.bg_panel)
                .border_sides([1.0, 0.0, 0.0, 0.0], p.border)
                .child(
                    text(plan_summary)
                        .font(TextStyle::new(11.5, 500.0).mono())
                        .color(p.text_dim)
                        .grow(1.0)
                        .min_w(0.0)
                        .truncate(),
                );
            if show_collab_toggle {
                bar = bar.child(action_pill(
                    "activity-collab-toggle",
                    if collab_paused {
                        "Resume collab"
                    } else {
                        "Pause collab"
                    },
                    if collab_paused {
                        ButtonStyle::Tinted(p.yellow)
                    } else {
                        ButtonStyle::Ghost
                    },
                    p,
                    |s| s.toggle_collab_paused_for_active_project(),
                ));
            }
            bar = bar.child(action_pill(
                "activity-plan-open",
                "Open Plan Board",
                ButtonStyle::Secondary,
                p,
                |s| s.open_plan_board_panel(),
            ));
            if project_exchanges.is_empty() {
                bar
            } else {
                let mut container = col().w_full().fill(p.bg_panel).child(bar);
                for (i, ex) in project_exchanges.iter().enumerate() {
                    let to_tid = ex.to_terminal_id.clone();
                    let label = format!("{} → {}: {}", ex.from_title, ex.to_title, ex.summary);
                    let mut ex_row = row()
                        .key(format!("activity-peer-exchange-{i}"))
                        .role("button")
                        .label(label.clone())
                        .focusable(true)
                        .w_full()
                        .h(26.0)
                        .px(10.0)
                        .center_y()
                        .gap(6.0)
                        .cursor(Cursor::Pointer)
                        .fill(p.bg_panel)
                        .hover(p.bg_hover)
                        .border_sides([1.0, 0.0, 0.0, 0.0], p.border)
                        .on_press(move |s: &mut AppState| s.focus_terminal_tab_by_id(&to_tid));
                    if let Some(ref ftid) = ex.from_terminal_id {
                        let ftid_click = ftid.clone();
                        ex_row = ex_row.child(
                            el().key(format!("activity-peer-from-{i}"))
                                .role("button")
                                .label(format!("Focus {}", ex.from_title))
                                .focusable(true)
                                .px(5.0)
                                .py(1.0)
                                .radius(4.0)
                                .shrink_by(0.0)
                                .cursor(Cursor::Pointer)
                                .fill(p.accent.alpha(0.14))
                                .hover(p.bg_hover)
                                .on_press(move |s: &mut AppState| {
                                    s.focus_terminal_tab_by_id(&ftid_click);
                                })
                                .child(
                                    text(ex.from_title.clone())
                                        .font(TextStyle::new(10.5, 500.0))
                                        .color(p.accent)
                                        .a11y_hidden(),
                                ),
                        );
                        ex_row = ex_row.child(
                            text(format!("→ {}: {}", ex.to_title, ex.summary))
                                .font(TextStyle::new(11.0, 400.0).mono())
                                .color(p.text_dim)
                                .grow(1.0)
                                .min_w(0.0)
                                .truncate()
                                .a11y_hidden(),
                        );
                    } else {
                        ex_row = ex_row.child(
                            text(label)
                                .font(TextStyle::new(11.0, 400.0).mono())
                                .color(p.text_dim)
                                .grow(1.0)
                                .min_w(0.0)
                                .truncate()
                                .a11y_hidden(),
                        );
                    }
                    container = container.child(ex_row);
                }
                container
            }
        }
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
                ButtonStyle::Secondary,
                p,
                |s| s.open_worldlines_panel(),
            )),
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

fn render_files_tab(
    state: &AppState,
    files: &[&selt_runtime::timeline::ReviewedFile],
    p: SeltPalette,
) -> El {
    let mono = TextStyle::new(11.5, 500.0).mono();
    let revert_label = if state.activity_ui.confirm_clear_files {
        "Confirm Revert all"
    } else {
        "Revert all"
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
                "activity-files-clear",
                revert_label,
                if state.activity_ui.confirm_clear_files {
                    ButtonStyle::Tinted(p.red)
                } else {
                    ButtonStyle::Ghost
                },
                p,
                |s| s.activity_revert_all_files_step(),
            ))
            .child(action_pill(
                "activity-files-accept-all",
                "Accept all",
                ButtonStyle::Tinted(p.green),
                p,
                |s| s.activity_accept_all_files(),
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
