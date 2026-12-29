//! Minimal terminal footer: urgent subagent approval banner (when pending)
//! and the single-line `32px` Session Timeline scrub strip.

use rune::tok::TextStyle;
use rune::{Cursor, El, Tx, col, el, row, spacer, text};
use selt_runtime::plan_board::PlanTaskState;
use selt_runtime::verify::VerifyState;

use crate::app::AppState;
use crate::review_panel::{ButtonStyle, action_pill};
use crate::theme::SeltPalette;
use crate::timeline_bar::timeline_strip;

#[derive(Default)]
pub(crate) struct ActivityUiState {
    pub(crate) confirm_clear_files: bool,
}

impl AppState {
    pub(crate) fn activity_accept_all_files(&mut self) {
        let scope = self.review_scope_for_ui();
        let root = self.review_root_for_scope(&scope);
        self.timeline.accept_all_in_scope(&scope, root.as_deref());
        self.activity_ui.confirm_clear_files = false;
        self.review_ui.active_path = None;
        if self
            .review_ui
            .undo_revert
            .as_ref()
            .is_some_and(|u| u.scope == scope)
        {
            self.review_ui.undo_revert = None;
        }
        self.refresh_review_hunks();
        self.hide_review_pane_if_empty();
    }

    pub(crate) fn activity_revert_all_files_step(&mut self) {
        let scope = self.review_scope_for_ui();
        let files: Vec<String> = self
            .timeline
            .modified_files_for_scope(&scope)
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
        let Some(root) = self.review_root_for_scope(&scope) else {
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
            match self
                .timeline
                .revert_file_checked_in_scope(&scope, &root, &rel, None)
            {
                Ok(_) => {
                    let disk_now =
                        selt_runtime::workspace::WorkspaceManager::read_text_file(&root, &rel).ok();
                    self.sync_primary_editor_after_disk_write(&root, &rel, disk_now.as_deref());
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
            .modified_files_for_scope(&scope)
            .first()
            .map(|f| f.rel_path.clone());
        self.refresh_tree_if_primary_root(&root);
        if self
            .review_ui
            .undo_revert
            .as_ref()
            .is_some_and(|u| u.scope == scope)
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

pub(crate) fn activity_pane(state: &AppState, p: SeltPalette) -> Option<El> {
    let tid = state.terminals.active_tab()?.id.clone();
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
    let approval_banner = banner_req.map(|req| {
        let req_id_approve = req.request_id.clone();
        let req_id_deny = req.request_id.clone();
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
            ))
    });

    let active_proj = state.active_project_key();
    let active_is_worldline = state.worldlines.is_candidate_terminal(&tid);
    let active_bg_subs = state
        .plan_board_ui
        .subagent_host
        .active_runs_for(&tid)
        .len();
    let active_ext_subs = state
        .terminals
        .active_tab()
        .filter(|t| t.exited_code.is_none())
        .map(|t| t.active_subagent_ids.len())
        .unwrap_or(0);
    let active_bg_cmds = state.subagent_inspector.active_bg_job_count_for(&tid);
    let verify_running = state.verify.info_for(&tid).state == VerifyState::Running;
    let mut direct_children = 0usize;
    let mut active_direct_children = 0usize;
    let mut direct_child_tids = std::collections::HashSet::new();
    if !active_is_worldline {
        for tab in &state.terminals.tabs {
            if tab.project_key == active_proj
                && !state.worldlines.is_candidate_terminal(&tab.id)
                && tab
                    .handoff_parent
                    .as_ref()
                    .is_some_and(|hp| hp.terminal_id == tid)
            {
                direct_children += 1;
                direct_child_tids.insert(tab.id.as_str());
                if tab.exited_code.is_none()
                    && state
                        .terminals
                        .activity
                        .activity_for(&tab.id)
                        .is_some_and(|a| a.run_active)
                {
                    active_direct_children += 1;
                }
            }
        }
    }
    let mut extra_reviewers = 0usize;
    let mut active_reviewers = 0usize;
    if !active_is_worldline {
        let mut seen_reviewers = std::collections::HashSet::new();
        for task in state.tasks_for_project(&active_proj) {
            if task.state == PlanTaskState::Done {
                continue;
            }
            let Some(rtid) = task.reviewer_terminal_id.as_deref() else {
                continue;
            };
            if rtid == tid || direct_child_tids.contains(rtid) || !seen_reviewers.insert(rtid) {
                continue;
            }
            if let Some(tab) = state.terminals.tabs.iter().find(|t| {
                t.id == rtid
                    && t.project_key == active_proj
                    && t.exited_code.is_none()
                    && !state.worldlines.is_candidate_terminal(&t.id)
            }) {
                extra_reviewers += 1;
                if state
                    .terminals
                    .activity
                    .activity_for(&tab.id)
                    .is_some_and(|a| a.run_active)
                {
                    active_reviewers += 1;
                }
            }
        }
    }
    let active_sub_total = active_bg_subs + active_ext_subs;
    let has_live_activity = active_sub_total > 0
        || active_bg_cmds > 0
        || verify_running
        || active_direct_children > 0
        || active_reviewers > 0;

    let mut parts = Vec::new();
    if active_sub_total > 0 {
        parts.push(if active_sub_total == 1 {
            "1 active subagent".to_string()
        } else {
            format!("{active_sub_total} active subagents")
        });
    }
    if active_bg_cmds > 0 {
        parts.push(if active_bg_cmds == 1 {
            "1 background command".to_string()
        } else {
            format!("{active_bg_cmds} background commands")
        });
    }
    if verify_running {
        parts.push("Verify running".to_string());
    }
    if direct_children > 0 {
        parts.push(if direct_children == 1 {
            "1 child session".to_string()
        } else {
            format!("{direct_children} child sessions")
        });
    }
    if extra_reviewers > 0 {
        parts.push(if extra_reviewers == 1 {
            "1 reviewer".to_string()
        } else {
            format!("{extra_reviewers} reviewers")
        });
    }

    let subagent_bar = (!parts.is_empty()).then(|| {
        let summary = parts.join(" · ");
        let shortcut = crate::shortcuts::format_platform_shortcut(
            crate::shortcuts::effective_shortcut(&state.prefs, "inspect-subagents"),
        );
        let mut strip = row()
            .key("activity-subagent-strip")
            .role("button")
            .label(format!("Inspect {summary}"))
            .focusable(true)
            .w_full()
            .h(28.0)
            .px(12.0)
            .center_y()
            .gap(8.0)
            .cursor(Cursor::Pointer)
            .fill(p.bg_panel)
            .hover(p.bg_hover.alpha(0.65))
            .border_sides([1.0, 0.0, 0.0, 0.0], p.border.alpha(0.55))
            .on_press(|s: &mut AppState, tx: &mut Tx| {
                s.open_subagent_inspector(tx);
            });
        // Interface Craft Rule #14 ("No fake live dots"): only render a live dot when
        // real activity is currently in progress.
        if has_live_activity {
            strip = strip.child(
                el().key("activity-subagent-strip-live-dot")
                    .size(6.0, 6.0)
                    .radius(3.0)
                    .shrink_by(0.0)
                    .fill(p.accent)
                    .a11y_hidden(),
            );
        }
        strip
            .child(
                text(summary)
                    .font(TextStyle::new(11.5, 500.0))
                    .color(p.text)
                    .min_w(0.0)
                    .truncate()
                    .a11y_hidden(),
            )
            .child(spacer())
            .child(
                text(format!("Inspect · {shortcut}"))
                    .font(TextStyle::new(11.0, 400.0).mono())
                    .color(p.text_dim)
                    .shrink_by(0.0)
                    .a11y_hidden(),
            )
    });

    let timeline = timeline_strip(state, p);
    if approval_banner.is_none() && subagent_bar.is_none() && timeline.is_none() {
        return None;
    }

    let mut out = col().key("activity-pane").w_full();
    if let Some(banner) = approval_banner {
        out = out.child(banner);
    }
    if let Some(bar) = subagent_bar {
        out = out.child(bar);
    }
    if let Some(strip) = timeline {
        out = out.child(strip);
    }
    Some(out)
}
