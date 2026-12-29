//! Minimal terminal footer: urgent subagent approval banner (when pending)
//! and the single-line `32px` Session Timeline scrub strip.

use rune::tok::TextStyle;
use rune::{Cursor, El, Tx, col, el, row, spacer, text};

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
    let direct_children = if active_is_worldline {
        0
    } else {
        state
            .terminals
            .tabs
            .iter()
            .filter(|t| {
                t.project_key == active_proj
                    && !state.worldlines.is_candidate_terminal(&t.id)
                    && t.handoff_parent
                        .as_ref()
                        .is_some_and(|hp| hp.terminal_id == tid)
            })
            .count()
    };
    let active_sub_total = active_bg_subs + active_ext_subs;

    let subagent_bar = (active_sub_total > 0 || direct_children > 0).then(|| {
        let mut parts = Vec::new();
        if active_sub_total > 0 {
            parts.push(if active_sub_total == 1 {
                "1 active subagent".to_string()
            } else {
                format!("{active_sub_total} active subagents")
            });
        }
        if direct_children > 0 {
            parts.push(if direct_children == 1 {
                "1 child session".to_string()
            } else {
                format!("{direct_children} child sessions")
            });
        }
        let summary = parts.join(" · ");
        let shortcut = crate::shortcuts::format_platform_shortcut(
            crate::shortcuts::effective_shortcut(&state.prefs, "inspect-subagents"),
        );
        row()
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
            })
            .child(
                el().size(6.0, 6.0)
                    .radius(3.0)
                    .shrink_by(0.0)
                    .fill(if active_sub_total > 0 {
                        p.accent
                    } else {
                        p.purple
                    })
                    .a11y_hidden(),
            )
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
