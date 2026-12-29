//! Redesigned Plan Board view (`Sessions` | `Notes` | `Messages` | `Tasks`).
//!
//! Uses Selt's `SeltPalette` and native Rune layout primitives: single header,
//! architectural underline sub-tabs, hairline containers, borderless semantic
//! pills, and collapsible structured note composition. Zero FS I/O inside `view()`.

use std::collections::{HashMap, HashSet};

use rune::tok::{TextStyle, radius};
use rune::{Align, Color, Cursor, El, ScrollSpec, col, el, row, spacer, text, text_input};
use selt_runtime::plan_board::{
    BoardNote, BoardNoteKind, BoardSessionEntry, BoardSessionStatus, PlanTaskState, is_review_task,
    parse_schedule_marker,
};
use selt_runtime::scheduler::format_schedule_badge;
use selt_shared::project_claims::ProjectPathClaim;
use selt_terminal::state::TerminalTabKind;

use crate::app::AppState;
use crate::plan_board_panel::{
    PeerExchangeEvent, PlanBoardTab, PlanNoteFilter, format_elapsed_ago, short_session_label,
};

pub(crate) fn peer_badge_color(label: &str, p: SeltPalette) -> Color {
    let mut hash = 0u32;
    for b in label.bytes() {
        hash = hash.wrapping_mul(31).wrapping_add(u32::from(b));
    }
    match hash % 4 {
        0 => p.orange,
        1 => p.purple,
        2 => p.green,
        _ => p.accent,
    }
}
use crate::review_panel::{
    ButtonStyle, action_pill, action_pill_sized, empty_card, hairline_container, panel_close_btn,
    section_label,
};
use crate::schedules_runner::now_epoch_ms;
use crate::theme::SeltPalette;

fn resolve_tab(
    state: &AppState,
    has_notes_or_error: bool,
    has_sessions_or_claims: bool,
    has_messages: bool,
) -> PlanBoardTab {
    if let Some(tab) = state.plan_board_ui.active_tab {
        return tab;
    }
    if !state.plan_board_ui.tasks.is_empty() {
        PlanBoardTab::Tasks
    } else if has_notes_or_error || state.plan_board_ui.notes_composer_open {
        PlanBoardTab::Notes
    } else if has_sessions_or_claims {
        PlanBoardTab::Sessions
    } else if has_messages {
        PlanBoardTab::Messages
    } else {
        PlanBoardTab::Tasks
    }
}

fn dismiss_icon_btn(
    key: impl Into<String>,
    label: impl Into<String>,
    p: SeltPalette,
    on_press: impl Fn(&mut AppState) + 'static,
) -> El {
    el().key(key.into())
        .role("button")
        .label(label.into())
        .focusable(true)
        .size(20.0, 20.0)
        .shrink_by(0.0)
        .center()
        .radius(4.0)
        .cursor(Cursor::Pointer)
        .hover(p.bg_hover)
        .on_press(on_press)
        .child(
            text("×")
                .font(TextStyle::new(12.0, 400.0))
                .color(p.text_dim.alpha(0.65))
                .a11y_hidden(),
        )
}

fn note_kind_palette(kind: Option<BoardNoteKind>, p: SeltPalette) -> (Color, Color) {
    match kind {
        Some(BoardNoteKind::Contract) => (p.accent, p.accent.alpha(0.12)),
        Some(BoardNoteKind::Decision) => (p.green, p.green.alpha(0.12)),
        Some(BoardNoteKind::Question) => (p.yellow, p.yellow.alpha(0.14)),
        Some(BoardNoteKind::Blocker) => (p.red, p.red.alpha(0.14)),
        Some(BoardNoteKind::Status) | None => (p.text_dim, p.bg_raised),
    }
}

fn note_matches_filter(note: &BoardNote, filter: PlanNoteFilter) -> bool {
    match filter {
        PlanNoteFilter::All => true,
        PlanNoteFilter::Contract => note.kind == Some(BoardNoteKind::Contract),
        PlanNoteFilter::Decision => note.kind == Some(BoardNoteKind::Decision),
        PlanNoteFilter::Question => note.kind == Some(BoardNoteKind::Question),
        PlanNoteFilter::Status => note.kind == Some(BoardNoteKind::Status),
        PlanNoteFilter::Blocker => note.kind == Some(BoardNoteKind::Blocker),
    }
}

fn underline_tab(
    key: &'static str,
    label: &'static str,
    count: usize,
    active: bool,
    p: SeltPalette,
    tab: PlanBoardTab,
) -> El {
    row()
        .key(key)
        .role("tab")
        .label(format!("{label} ({count})"))
        .focusable(true)
        .h(32.0)
        .shrink_by(0.0)
        .center_y()
        .gap(6.0)
        .cursor(Cursor::Pointer)
        .border_sides(
            [0.0, 0.0, 2.0, 0.0],
            if active { p.accent } else { Color::TRANSPARENT },
        )
        .on_press(move |s: &mut AppState| {
            s.plan_board_ui.active_tab = Some(tab);
        })
        .child(
            text(label)
                .font(TextStyle::new(12.0, if active { 600.0 } else { 500.0 }))
                .color(if active { p.text } else { p.text_dim })
                .a11y_hidden(),
        )
        .child(
            el().px(6.0)
                .py(1.0)
                .radius(999.0)
                .shrink_by(0.0)
                .fill(if active {
                    p.accent.alpha(0.16)
                } else {
                    p.bg_raised
                })
                .child(
                    text(count.to_string())
                        .font(TextStyle::new(11.0, 500.0).mono())
                        .color(if active {
                            p.accent
                        } else {
                            p.text_dim.alpha(0.65)
                        })
                        .a11y_hidden(),
                ),
        )
}

pub(crate) fn plan_board_pane(state: &AppState, p: SeltPalette) -> El {
    let mono = TextStyle::new(11.5, 400.0).mono();
    let now_ms = now_epoch_ms();
    let active_proj = state.active_project_key();

    let project_sessions = state.effective_board_sessions_for_project(&active_proj);
    let project_notes: Vec<&BoardNote> = state
        .plan_board_ui
        .board_notes
        .iter()
        .filter(|n| n.project_key == active_proj)
        .collect();
    let project_claims = state
        .plan_board_ui
        .project_claims
        .list_for_project(&active_proj);
    let project_exchanges: Vec<&PeerExchangeEvent> = state
        .plan_board_ui
        .peer_exchanges
        .iter()
        .rev()
        .filter(|e| e.project_key == active_proj)
        .collect();
    let notes_load_error = state
        .plan_board_ui
        .board_notes_load_errors
        .get(&active_proj);

    let total_tasks = state.plan_board_ui.tasks.len();
    let done_tasks = state
        .plan_board_ui
        .tasks
        .iter()
        .filter(|t| t.state == PlanTaskState::Done)
        .count();
    let pending_tasks = state
        .plan_board_ui
        .tasks
        .iter()
        .filter(|t| t.state == PlanTaskState::Pending)
        .count();
    let working_sessions = project_sessions
        .iter()
        .filter(|s| s.status == BoardSessionStatus::Working)
        .count();
    let standby_sessions = project_sessions
        .iter()
        .filter(|s| s.status == BoardSessionStatus::StandBy)
        .count();
    let done_sessions = project_sessions
        .iter()
        .filter(|s| s.status == BoardSessionStatus::Done)
        .count();
    let failed_sessions = project_sessions
        .iter()
        .filter(|s| s.status == BoardSessionStatus::Failed)
        .count();
    let active_subs: usize = state
        .terminals
        .tabs
        .iter()
        .filter(|t| t.project_key == active_proj && !state.worldlines.is_candidate_terminal(&t.id))
        .map(|t| {
            state
                .plan_board_ui
                .subagent_host
                .active_runs_for(&t.id)
                .len()
        })
        .sum();
    let sched_count = state.plan_board_ui.scheduler.scheduled_count();

    let active_tab = resolve_tab(
        state,
        notes_load_error.is_some() || !project_notes.is_empty(),
        !project_sessions.is_empty() || !project_claims.is_empty(),
        !project_exchanges.is_empty(),
    );

    let subtitle = if total_tasks > 0 {
        let mut parts = Vec::new();
        if let Some(src) = state.plan_board_ui.source_file.as_deref() {
            parts.push(src.to_string());
        }
        parts.push(format!("{done_tasks}/{total_tasks}"));
        if working_sessions > 0 {
            parts.push(format!("{working_sessions} working"));
        }
        if standby_sessions > 0 {
            parts.push(format!("{standby_sessions} stand-by"));
        }
        parts.join(" · ")
    } else if !project_sessions.is_empty() {
        let mut parts = vec![format!("{working_sessions} working")];
        if standby_sessions > 0 {
            parts.push(format!("{standby_sessions} stand-by"));
        }
        parts.push(format!("{done_sessions} done"));
        if failed_sessions > 0 {
            parts.push(format!("{failed_sessions} failed"));
        }
        parts.join(" · ")
    } else if !project_notes.is_empty() {
        let suffix = if project_notes.len() == 1 {
            "note"
        } else {
            "notes"
        };
        format!("{} {suffix}", project_notes.len())
    } else {
        "Ready".to_string()
    };

    let tier = state.right_pane_tier();
    let is_compact = tier.is_compact();
    let collab_paused = state.is_collab_paused(&active_proj);
    let (collab_label, collab_fg, collab_bg) = if collab_paused {
        ("Collab Paused", p.yellow, p.yellow.alpha(0.14))
    } else {
        ("Collab", p.green, p.green.alpha(0.11))
    };

    let mut title_group = row()
        .h(28.0)
        .min_w(0.0)
        .shrink_by(1.0)
        .center_y()
        .gap(6.0)
        .child(
            text("Plan")
                .font(TextStyle::new(13.0, 600.0))
                .color(p.text)
                .shrink_by(0.0),
        )
        .child(
            text("·")
                .font(TextStyle::new(12.0, 400.0))
                .color(p.text_dim.alpha(0.55))
                .shrink_by(0.0),
        )
        .child(
            text(subtitle)
                .font(TextStyle::new(12.0, 400.0))
                .color(p.text_dim)
                .min_w(0.0)
                .shrink_by(1.0)
                .truncate(),
        );
    if active_subs > 0 {
        title_group = title_group.child(
            row()
                .key("plan-header-active-subs")
                .role("button")
                .label(format!("Inspect {active_subs} active subagents"))
                .focusable(true)
                .h(20.0)
                .px(7.0)
                .shrink_by(0.0)
                .center_y()
                .gap(5.0)
                .radius(999.0)
                .cursor(Cursor::Pointer)
                .fill(p.accent.alpha(0.14))
                .hover(p.accent.alpha(0.22))
                .on_press(|s: &mut AppState, tx: &mut rune::Tx| {
                    s.open_subagent_inspector(tx);
                })
                .child(el().size(5.5, 5.5).radius(3.0).fill(p.accent).a11y_hidden())
                .child(
                    text(format!("{active_subs} sub"))
                        .font(mono)
                        .color(p.accent)
                        .a11y_hidden(),
                ),
        );
    }

    let mut header_controls = row().min_w(0.0).center_y().gap(6.0).flex_wrap();

    if sched_count > 0 {
        let sched_label = if state.plan_board_ui.scheduler.enabled {
            format!("Schedules ({sched_count})")
        } else {
            format!("Schedules Paused ({sched_count})")
        };
        let sched_dot = if state.plan_board_ui.scheduler.enabled {
            p.green
        } else {
            p.yellow
        };
        header_controls = header_controls.child(
            row()
                .key("plan-schedules-toggle")
                .role("button")
                .label(sched_label.clone())
                .focusable(true)
                .h(24.0)
                .px(10.0)
                .w_fit()
                .shrink_by(0.0)
                .center_y()
                .gap(6.0)
                .radius(999.0)
                .cursor(Cursor::Pointer)
                .fill(sched_dot.alpha(0.11))
                .hover(p.bg_hover)
                .on_press(|s: &mut AppState| s.toggle_plan_scheduler())
                .child(
                    el().size(6.0, 6.0)
                        .radius(3.0)
                        .fill(sched_dot)
                        .a11y_hidden(),
                )
                .child(
                    text(sched_label)
                        .font(TextStyle::new(12.0, 500.0))
                        .color(sched_dot)
                        .a11y_hidden(),
                ),
        );
    }

    let collab_toggle = row()
        .key("plan-collab-toggle")
        .role("button")
        .label(collab_label)
        .focusable(true)
        .h(24.0)
        .px(10.0)
        .w_fit()
        .shrink_by(0.0)
        .center_y()
        .gap(6.0)
        .radius(999.0)
        .cursor(Cursor::Pointer)
        .fill(collab_bg)
        .hover(p.bg_hover)
        .on_press(|s: &mut AppState| s.toggle_collab_paused_for_active_project())
        .child(
            el().size(6.0, 6.0)
                .radius(3.0)
                .fill(collab_fg)
                .a11y_hidden(),
        )
        .child(
            text(collab_label)
                .font(TextStyle::new(12.0, 500.0))
                .color(collab_fg)
                .a11y_hidden(),
        );

    let header_cta = if active_tab == PlanBoardTab::Tasks && pending_tasks > 0 {
        action_pill(
            "plan-dispatch-batch-btn",
            "Dispatch Batch",
            ButtonStyle::Primary,
            p,
            |s| s.dispatch_plan_batch(),
        )
    } else {
        let is_closing =
            active_tab == PlanBoardTab::Notes && state.plan_board_ui.notes_composer_open;
        let label = if is_closing {
            "Close Composer"
        } else {
            "+ Note"
        };
        action_pill(
            "plan-notes-add-toggle",
            label,
            ButtonStyle::Secondary,
            p,
            move |s| {
                if is_closing {
                    s.plan_board_ui.notes_composer_open = false;
                } else {
                    s.plan_board_ui.active_tab = Some(PlanBoardTab::Notes);
                    s.plan_board_ui.notes_composer_open = true;
                }
            },
        )
    };

    header_controls = header_controls.child(collab_toggle).child(header_cta);
    let header = row()
        .key("plan-board-header")
        .w_full()
        .min_w(0.0)
        .min_h(42.0)
        .px(if is_compact { 10.0 } else { 14.0 })
        .py(7.0)
        .items_start()
        .gap(8.0)
        .fill(p.bg_panel)
        .border_sides([0.0, 0.0, 1.0, 0.0], p.border.alpha(0.55))
        .child(
            row()
                .grow(1.0)
                .min_w(0.0)
                .center_y()
                .justify_between()
                .gap(6.0)
                .flex_wrap()
                .child(title_group)
                .child(header_controls),
        )
        .child(el().h(28.0).center().shrink_by(0.0).child(panel_close_btn(
            "plan-back",
            "Close Plan Board",
            p,
            |s, tx| {
                s.close_plan_board_panel();
                s.focus_terminal_if_visible(tx);
            },
        )));

    let subtabs = row()
        .key("plan-board-subtabs")
        .w_full()
        .min_w(0.0)
        .min_h(36.0)
        .px(12.0)
        .center_y()
        .gap(if is_compact { 12.0 } else { 18.0 })
        .flex_wrap()
        .fill(p.bg_panel)
        .border_sides([0.0, 0.0, 1.0, 0.0], p.border)
        .child(underline_tab(
            "plan-tab-sessions",
            "Sessions",
            project_sessions.len(),
            active_tab == PlanBoardTab::Sessions,
            p,
            PlanBoardTab::Sessions,
        ))
        .child(underline_tab(
            "plan-tab-notes",
            "Notes",
            project_notes.len(),
            active_tab == PlanBoardTab::Notes,
            p,
            PlanBoardTab::Notes,
        ))
        .child(underline_tab(
            "plan-tab-messages",
            "Messages",
            project_exchanges.len(),
            active_tab == PlanBoardTab::Messages,
            p,
            PlanBoardTab::Messages,
        ))
        .child(underline_tab(
            "plan-tab-tasks",
            "Tasks",
            total_tasks,
            active_tab == PlanBoardTab::Tasks,
            p,
            PlanBoardTab::Tasks,
        ));

    let mut body = col()
        .key("plan-board-body")
        .w_full()
        .grow(1.0)
        .min_w(0.0)
        .min_h(0.0)
        .padding(if is_compact { 10.0 } else { 16.0 })
        .gap(12.0)
        .scroll(ScrollSpec::default());

    // Pending subagent approvals always appear at the top regardless of tab.
    for (idx, req) in state.plan_board_ui.pending_approvals.iter().enumerate() {
        let req_id_approve = req.request_id.clone();
        let req_id_deny = req.request_id.clone();
        body = body.child(
            el().key(format!("subagent-approval-{idx}"))
                .w_full()
                .min_w(0.0)
                .radius(radius::MD)
                .continuous_corners()
                .clip_rounded(radius::MD)
                .fill(p.bg_panel)
                .border(1.0, p.yellow.alpha(0.35))
                .child(if is_compact {
                    col()
                        .w_full()
                        .min_w(0.0)
                        .px(12.0)
                        .py(9.0)
                        .gap(6.0)
                        .child(
                            text(format!("Subagent {} requests: {}", req.run_id, req.command))
                                .font(mono)
                                .color(p.text)
                                .w_full()
                                .min_w(0.0)
                                .wrap_anywhere(),
                        )
                        .child(
                            row()
                                .w_full()
                                .min_w(0.0)
                                .center_y()
                                .gap(6.0)
                                .flex_wrap()
                                .child(action_pill(
                                    format!("subagent-approve-{idx}"),
                                    "Approve",
                                    ButtonStyle::Tinted(p.green),
                                    p,
                                    move |s| {
                                        let _ =
                                            s.decide_subagent_approval_by_id(&req_id_approve, true);
                                    },
                                ))
                                .child(action_pill(
                                    format!("subagent-deny-{idx}"),
                                    "Deny",
                                    ButtonStyle::Tinted(p.red),
                                    p,
                                    move |s| {
                                        let _ =
                                            s.decide_subagent_approval_by_id(&req_id_deny, false);
                                    },
                                )),
                        )
                } else {
                    row()
                        .w_full()
                        .min_w(0.0)
                        .px(12.0)
                        .py(9.0)
                        .center_y()
                        .gap(8.0)
                        .child(
                            text(format!("Subagent {} requests: {}", req.run_id, req.command))
                                .font(mono)
                                .color(p.text)
                                .grow(1.0)
                                .min_w(0.0)
                                .truncate(),
                        )
                        .child(action_pill(
                            format!("subagent-approve-{idx}"),
                            "Approve",
                            ButtonStyle::Tinted(p.green),
                            p,
                            move |s| {
                                let _ = s.decide_subagent_approval_by_id(&req_id_approve, true);
                            },
                        ))
                        .child(action_pill(
                            format!("subagent-deny-{idx}"),
                            "Deny",
                            ButtonStyle::Tinted(p.red),
                            p,
                            move |s| {
                                let _ = s.decide_subagent_approval_by_id(&req_id_deny, false);
                            },
                        ))
                }),
        );
    }

    body = match active_tab {
        PlanBoardTab::Sessions => render_sessions_tab(
            state,
            body,
            &project_sessions,
            &project_claims,
            project_exchanges.len(),
            p,
        ),
        PlanBoardTab::Notes => {
            render_notes_tab(state, body, &project_notes, notes_load_error, now_ms, p)
        }
        PlanBoardTab::Messages => {
            render_messages_tab(body, &project_sessions, &project_exchanges, now_ms, p)
        }
        PlanBoardTab::Tasks => render_tasks_tab(state, body, p),
    };

    col()
        .key("plan-board-pane")
        .w_full()
        .h_full()
        .min_w(0.0)
        .min_h(0.0)
        .radius(radius::LG)
        .continuous_corners()
        .clip_rounded(radius::LG)
        .fill(p.bg)
        .border(1.0, p.border)
        .child(header)
        .child(subtabs)
        .child(body)
}

fn path_basename(raw: &str) -> &str {
    raw.rsplit('/').next().unwrap_or(raw)
}

fn render_sessions_tab(
    state: &AppState,
    mut body: El,
    sessions: &[BoardSessionEntry],
    claims: &[ProjectPathClaim],
    message_count: usize,
    p: SeltPalette,
) -> El {
    let has_clearable = sessions.iter().any(|s| state.can_clear_board_session(s));
    let mut header_row = row()
        .key("plan-sessions-header")
        .w_full()
        .min_w(0.0)
        .center_y()
        .gap(8.0)
        .flex_wrap()
        .child(section_label("SESSION TREE", p).shrink_by(0.0))
        .child(spacer());
    if has_clearable {
        header_row = header_row.child(action_pill(
            "plan-sessions-clear-done",
            "Clear done",
            ButtonStyle::Ghost,
            p,
            |s| s.clear_finished_board_sessions(),
        ));
    }
    body = body.child(header_row);

    if sessions.is_empty() {
        body = body.child(
            empty_card(
                "No active sessions",
                "Open an agent terminal tab or hand off a task to see live sessions here.",
                p,
            )
            .key("plan-sessions-empty"),
        );
    } else {
        let session_ids: HashSet<&str> = sessions.iter().map(|s| s.terminal_id.as_str()).collect();
        let mut children_by_parent: HashMap<&str, Vec<usize>> = HashMap::new();
        let mut roots: Vec<usize> = Vec::new();
        for (i, sess) in sessions.iter().enumerate() {
            let parent = sess
                .parent_terminal_id
                .as_deref()
                .filter(|pid| *pid != sess.terminal_id.as_str() && session_ids.contains(pid));
            if let Some(pid) = parent {
                children_by_parent.entry(pid).or_default().push(i);
            } else {
                roots.push(i);
            }
        }
        // Working and StandBy roots first for clear visual hierarchy.
        roots.sort_by_key(|&i| match sessions[i].status {
            BoardSessionStatus::Working => 0u8,
            BoardSessionStatus::StandBy => 1u8,
            BoardSessionStatus::Done | BoardSessionStatus::Failed => 2u8,
        });

        let mut tree = hairline_container(p).key("plan-sessions-tree");
        let mut visited: HashSet<usize> = HashSet::new();
        let mut next_key_idx = 0usize;

        for (root_pos, root_idx) in roots.iter().copied().enumerate() {
            if !visited.insert(root_idx) {
                continue;
            }
            let root_sess = &sessions[root_idx];
            let my_key = next_key_idx;
            next_key_idx += 1;

            if root_pos > 0 {
                tree = tree.child(
                    el().key(format!("plan-session-root-div-{my_key}"))
                        .w_full()
                        .h(1.0)
                        .fill(p.border.alpha(0.45)),
                );
            }
            let root_el = render_session_row(state, root_sess, my_key, true, p);
            tree = tree.child(root_el);

            let mut stack: Vec<usize> = Vec::new();
            if let Some(ch) = children_by_parent.get(root_sess.terminal_id.as_str()) {
                for &ci in ch {
                    if visited.insert(ci) {
                        stack.push(ci);
                    }
                }
            }
            if !stack.is_empty() {
                let mut child_block = col()
                    .key(format!("plan-session-children-{my_key}"))
                    .w_full()
                    .min_w(0.0)
                    .pl(20.0)
                    .pr(8.0)
                    .py(4.0)
                    .border_sides([1.0, 0.0, 0.0, 0.0], p.border.alpha(0.45));
                let mut child_pos = 0usize;
                while let Some(ci) = stack.first().copied() {
                    stack.remove(0);
                    let child_sess = &sessions[ci];
                    let c_key = next_key_idx;
                    next_key_idx += 1;

                    let mut rail_item = col()
                        .key(format!("plan-session-rail-{c_key}"))
                        .w_full()
                        .min_w(0.0)
                        .pl(16.0)
                        .border_sides([0.0, 0.0, 0.0, 1.0], p.border);
                    if child_pos > 0 {
                        rail_item = rail_item.child(
                            el().key(format!("plan-session-child-div-{c_key}"))
                                .w_full()
                                .h(1.0)
                                .fill(p.border.alpha(0.45)),
                        );
                    }
                    rail_item =
                        rail_item.child(render_session_row(state, child_sess, c_key, false, p));
                    child_block = child_block.child(rail_item);
                    child_pos += 1;

                    if let Some(grand) = children_by_parent.get(child_sess.terminal_id.as_str()) {
                        for &gi in grand {
                            if visited.insert(gi) {
                                stack.push(gi);
                            }
                        }
                    }
                }
                tree = tree.child(child_block);
            }
        }

        // Guard against any pure parent cycles not reached from roots.
        for (i, sess) in sessions.iter().enumerate() {
            if visited.insert(i) {
                let my_key = next_key_idx;
                next_key_idx += 1;
                tree = tree.child(render_session_row(state, sess, my_key, true, p));
            }
        }

        body = body.child(tree);
    }

    if !claims.is_empty() {
        body = body.child(
            row()
                .key("plan-claims-header")
                .w_full()
                .pt(4.0)
                .center_y()
                .child(section_label(format!("FILE CLAIMS · {}", claims.len()), p)),
        );
        let mut claims_box = hairline_container(p).key("plan-claims-list");
        for (idx, claim) in claims.iter().enumerate() {
            let proj_rel = claim.project_key.clone();
            let tid_rel = claim.owner_terminal_id.clone();
            let run_rel = claim.owner_run_id.clone();
            let owner_label = if let Some(ref rid) = claim.owner_run_id {
                format!("{} · {rid}", claim.owner_title)
            } else {
                claim.owner_title.clone()
            };
            let mut item = row()
                .key(format!("plan-claim-{idx}"))
                .w_full()
                .min_w(0.0)
                .px(14.0)
                .py(10.0)
                .center_y()
                .gap(10.0);
            if idx > 0 {
                item = item.border_sides([1.0, 0.0, 0.0, 0.0], p.border.alpha(0.45));
            }
            let mut owner_row = row().min_w(0.0).center_y().gap(6.0).child(
                text(owner_label)
                    .font(TextStyle::new(12.0, 500.0))
                    .color(p.accent)
                    .min_w(0.0)
                    .truncate(),
            );
            if claim.auto_acquired {
                owner_row = owner_row.child(
                    text("auto")
                        .font(TextStyle::new(10.5, 400.0).mono())
                        .color(p.text_dim.alpha(0.7))
                        .shrink_by(0.0),
                );
            }
            item = item
                .child(
                    col().grow(1.0).min_w(0.0).gap(2.0).child(owner_row).child(
                        text(claim.paths.join(", "))
                            .font(TextStyle::new(11.5, 400.0).mono())
                            .color(p.text_dim)
                            .w_full()
                            .min_w(0.0)
                            .wrap_anywhere(),
                    ),
                )
                .child(action_pill(
                    format!("plan-claim-release-{idx}"),
                    "Release",
                    ButtonStyle::Ghost,
                    p,
                    move |s| {
                        s.release_project_claim_from_ui(&proj_rel, &tid_rel, run_rel.as_deref());
                    },
                ));
            claims_box = claims_box.child(item);
        }
        body = body.child(claims_box);
    }

    if claims.is_empty() && message_count > 0 {
        body = body.child(
            row()
                .key("plan-sessions-no-claims-row")
                .w_full()
                .pt(2.0)
                .center_y()
                .child(
                    text("No active file claims")
                        .font(TextStyle::new(12.0, 400.0))
                        .color(p.text_dim.alpha(0.65)),
                )
                .child(spacer())
                .child(
                    el().key("plan-sessions-messages-link")
                        .role("button")
                        .label("Open messages tab")
                        .focusable(true)
                        .px(6.0)
                        .py(3.0)
                        .radius(5.0)
                        .cursor(Cursor::Pointer)
                        .hover(p.bg_hover)
                        .on_press(|s: &mut AppState| {
                            s.plan_board_ui.active_tab = Some(PlanBoardTab::Messages);
                        })
                        .child(
                            text(if message_count == 1 {
                                "1 peer message →".to_string()
                            } else {
                                format!("{message_count} peer messages →")
                            })
                            .font(TextStyle::new(12.0, 400.0))
                            .color(p.text_dim)
                            .a11y_hidden(),
                        ),
                ),
        );
    }

    body
}

fn render_session_row(
    state: &AppState,
    sess: &BoardSessionEntry,
    key_idx: usize,
    is_root: bool,
    p: SeltPalette,
) -> El {
    let mono_sm = TextStyle::new(11.0, 400.0).mono();
    let is_working = sess.status == BoardSessionStatus::Working;
    let tid_click = sess.terminal_id.clone();
    let tid_files = sess.terminal_id.clone();
    let files_expanded = state
        .plan_board_ui
        .expanded_session_file_ids
        .contains(&sess.terminal_id);

    let (status_word, status_color) = match sess.status {
        BoardSessionStatus::Working => ("Working", p.accent),
        BoardSessionStatus::StandBy => ("Stand-by", p.yellow),
        BoardSessionStatus::Done => ("Done", p.green),
        BoardSessionStatus::Failed => ("Failed", p.red),
    };

    let indicator = match sess.status {
        BoardSessionStatus::Working => el()
            .size(8.0, 8.0)
            .radius(4.0)
            .shrink_by(0.0)
            .fill(p.accent)
            .a11y_hidden(),
        BoardSessionStatus::StandBy => el().shrink_by(0.0).child(
            text("◌")
                .font(TextStyle::new(12.0, 600.0))
                .color(p.yellow)
                .a11y_hidden(),
        ),
        BoardSessionStatus::Done => el().shrink_by(0.0).child(
            text("✓")
                .font(TextStyle::new(12.0, 600.0))
                .color(p.green)
                .a11y_hidden(),
        ),
        BoardSessionStatus::Failed => el().shrink_by(0.0).child(
            text("✕")
                .font(TextStyle::new(11.5, 600.0))
                .color(p.red)
                .a11y_hidden(),
        ),
    };

    let title_btn = row()
        .key(format!("plan-session-{key_idx}"))
        .role("button")
        .label(format!("Focus session {} ({status_word})", sess.title))
        .focusable(true)
        .grow(1.0)
        .min_w(0.0)
        .center_y()
        .gap(if is_root { 12.0 } else { 10.0 })
        .cursor(Cursor::Pointer)
        .on_press(move |s: &mut AppState| s.focus_terminal_tab_by_id(&tid_click))
        .child(indicator)
        .child(
            text(sess.title.clone())
                .font(TextStyle::new(if is_root { 13.0 } else { 12.5 }, 500.0))
                .color(p.text)
                .grow(1.0)
                .min_w(0.0)
                .truncate()
                .a11y_hidden(),
        );

    let is_compact = state.right_pane_tier().is_compact();
    let mut chips: Vec<El> = Vec::new();

    let tab_opt = state
        .terminals
        .tabs
        .iter()
        .find(|t| t.id == sess.terminal_id);
    let is_external_cli = tab_opt
        .map(|t| matches!(t.kind, TerminalTabKind::ExternalCli { .. }))
        .unwrap_or(!sess.messageable);
    let queued_count = if is_external_cli {
        state.external_queued_inbox_count(&sess.terminal_id)
    } else {
        0
    };
    let held_by_user_input =
        is_external_cli && queued_count > 0 && tab_opt.is_some_and(|t| t.user_input_dirty);

    if is_external_cli {
        chips.push(
            el().key(format!("plan-session-cli-{key_idx}"))
                .px(6.0)
                .py(1.0)
                .radius(4.0)
                .shrink_by(0.0)
                .fill(p.bg_raised)
                .child(
                    text("CLI")
                        .font(TextStyle::new(10.0, 500.0).mono())
                        .color(p.text_dim)
                        .a11y_hidden(),
                ),
        );
    }

    if queued_count > 0 {
        chips.push(
            el().key(format!("plan-session-queued-{key_idx}"))
                .px(7.0)
                .py(2.0)
                .radius(999.0)
                .shrink_by(0.0)
                .fill(p.yellow.alpha(0.14))
                .child(
                    text(format!("queued ({queued_count})"))
                        .font(TextStyle::new(11.0, 500.0))
                        .color(p.yellow)
                        .a11y_hidden(),
                ),
        );
    }

    if held_by_user_input {
        let tid_deliver = sess.terminal_id.clone();
        chips.push(action_pill(
            format!("plan-session-deliver-{key_idx}"),
            "Deliver",
            ButtonStyle::Ghost,
            p,
            move |s| s.request_manual_external_inbox_delivery(&tid_deliver),
        ));
    }

    if !sess.paths.is_empty() {
        let chevron = if files_expanded { "▴" } else { "▾" };
        let file_word = if sess.paths.len() == 1 {
            "file"
        } else {
            "files"
        };
        let label = format!("{} {file_word} {chevron}", sess.paths.len());
        chips.push(
            el().key(format!("plan-session-files-{key_idx}"))
                .role("button")
                .label(if files_expanded {
                    "Collapse session files"
                } else {
                    "Expand session files"
                })
                .focusable(true)
                .px(8.0)
                .py(2.0)
                .radius(5.0)
                .shrink_by(0.0)
                .cursor(Cursor::Pointer)
                .fill(p.bg_raised)
                .hover(p.bg_hover)
                .on_press(move |s: &mut AppState| {
                    if !s.plan_board_ui.expanded_session_file_ids.remove(&tid_files) {
                        s.plan_board_ui
                            .expanded_session_file_ids
                            .insert(tid_files.clone());
                    }
                })
                .child(
                    text(label)
                        .font(TextStyle::new(12.0, 400.0).mono())
                        .color(p.text_dim)
                        .a11y_hidden(),
                ),
        );
    }

    if is_working
        || matches!(
            sess.status,
            BoardSessionStatus::StandBy | BoardSessionStatus::Failed
        )
    {
        let pill_text =
            if sess.status == BoardSessionStatus::StandBy && !sess.waiting_on_tasks.is_empty() {
                let any_tag = state
                    .plan_board_ui
                    .plan_wait_registrations
                    .get(&sess.terminal_id)
                    .is_some_and(|r| r.mode == selt_runtime::plan_board::PlanWaitMode::Any);
                if any_tag {
                    format!("Stand-by (any) · {}", sess.waiting_on_tasks.join(", "))
                } else {
                    format!("Stand-by · {}", sess.waiting_on_tasks.join(", "))
                }
            } else {
                status_word.to_string()
            };
        chips.push(
            el().key(format!("plan-session-status-{key_idx}"))
                .px(8.0)
                .py(2.0)
                .max_w(if is_compact { 120.0 } else { 180.0 })
                .min_w(0.0)
                .radius(999.0)
                .shrink_by(0.0)
                .fill(status_color.alpha(0.14))
                .child(
                    text(pill_text)
                        .font(TextStyle::new(12.0, 500.0))
                        .color(status_color)
                        .min_w(0.0)
                        .truncate()
                        .a11y_hidden(),
                ),
        );
    }

    let top = if is_compact && !chips.is_empty() {
        let mut chip_row = row().w_full().min_w(0.0).center_y().gap(6.0).flex_wrap();
        for chip in chips {
            chip_row = chip_row.child(chip);
        }
        col()
            .w_full()
            .min_w(0.0)
            .gap(6.0)
            .child(title_btn.w_full())
            .child(chip_row)
    } else {
        let mut top_row = row()
            .w_full()
            .min_w(0.0)
            .center_y()
            .gap(8.0)
            .child(title_btn);
        for chip in chips {
            top_row = top_row.child(chip);
        }
        top_row
    };

    let mut container = col()
        .key(format!("plan-session-row-{key_idx}"))
        .w_full()
        .min_w(0.0)
        .px(if is_root { 14.0 } else { 4.0 })
        .py(10.0)
        .gap(4.0)
        .hover(p.bg_hover.alpha(0.65))
        .child(top);

    if is_root && is_working {
        container = container.fill(p.accent.alpha(0.05));
    }

    if let Some(task_text) = sess
        .task_text
        .as_deref()
        .map(str::trim)
        .filter(|t| !t.is_empty())
    {
        container = container.child(
            text(task_text.to_string())
                .key(format!("plan-session-task-{key_idx}"))
                .font(TextStyle::new(12.0, 400.0))
                .color(p.text_dim)
                .pl(15.0)
                .truncate()
                .a11y_hidden(),
        );
    }

    if !sess.paths.is_empty() {
        if files_expanded {
            let mut list = col()
                .key(format!("plan-session-files-list-{key_idx}"))
                .w_full()
                .min_w(0.0)
                .pl(20.0)
                .pt(4.0)
                .gap(2.0);
            for path in &sess.paths {
                list = list.child(
                    text(path.clone())
                        .font(mono_sm)
                        .color(p.text_dim)
                        .w_full()
                        .min_w(0.0)
                        .truncate()
                        .a11y_hidden(),
                );
            }
            container = container.child(list);
        } else {
            let short = sess
                .paths
                .iter()
                .take(2)
                .map(|p| path_basename(p))
                .collect::<Vec<_>>()
                .join(", ");
            let extra = sess.paths.len().saturating_sub(2);
            let summary = if extra > 0 {
                format!("{short} +{extra}")
            } else {
                short
            };
            container = container.child(
                text(summary)
                    .key(format!("plan-session-files-summary-{key_idx}"))
                    .font(TextStyle::new(12.0, 400.0).mono())
                    .color(p.text_dim.alpha(0.65))
                    .pl(20.0)
                    .truncate()
                    .a11y_hidden(),
            );
        }
    }

    container
}

fn filter_chip(
    key: &'static str,
    label: &'static str,
    count: usize,
    active: bool,
    dot_color: Option<Color>,
    p: SeltPalette,
    filter: PlanNoteFilter,
) -> El {
    let mut chip = row()
        .key(key)
        .role("button")
        .label(format!("{label} ({count})"))
        .checked(active)
        .focusable(true)
        .h(24.0)
        .px(10.0)
        .w_fit()
        .shrink_by(0.0)
        .center_y()
        .gap(6.0)
        .radius(6.0)
        .cursor(Cursor::Pointer)
        .fill(if active {
            p.bg_raised
        } else {
            Color::TRANSPARENT
        })
        .hover(p.bg_hover)
        .on_press(move |s: &mut AppState| {
            s.plan_board_ui.note_filter = filter;
        });
    if let Some(dc) = dot_color {
        chip = chip.child(
            el().key("dot")
                .size(6.0, 6.0)
                .radius(3.0)
                .shrink_by(0.0)
                .fill(dc)
                .a11y_hidden(),
        );
    }
    chip.child(
        text(label)
            .font(TextStyle::new(12.0, 500.0))
            .color(if active { p.text } else { p.text_dim })
            .a11y_hidden(),
    )
    .child(
        text(count.to_string())
            .font(TextStyle::new(12.0, 400.0).mono())
            .color(p.text_dim.alpha(0.65))
            .a11y_hidden(),
    )
}

fn render_notes_tab(
    state: &AppState,
    mut body: El,
    project_notes: &[&BoardNote],
    notes_load_error: Option<&String>,
    now_ms: u64,
    p: SeltPalette,
) -> El {
    let mono = TextStyle::new(11.5, 400.0).mono();

    let contract_count = project_notes
        .iter()
        .filter(|n| n.kind == Some(BoardNoteKind::Contract))
        .count();
    let decision_count = project_notes
        .iter()
        .filter(|n| n.kind == Some(BoardNoteKind::Decision))
        .count();
    let question_count = project_notes
        .iter()
        .filter(|n| n.kind == Some(BoardNoteKind::Question))
        .count();
    let status_count = project_notes
        .iter()
        .filter(|n| n.kind == Some(BoardNoteKind::Status))
        .count();
    let blocker_count = project_notes
        .iter()
        .filter(|n| n.kind == Some(BoardNoteKind::Blocker))
        .count();

    let active_filter = state.plan_board_ui.note_filter;

    let mut filter_chips = row()
        .min_w(0.0)
        .grow(1.0)
        .center_y()
        .gap(4.0)
        .flex_wrap()
        .child(filter_chip(
            "plan-note-filter-all",
            "All",
            project_notes.len(),
            active_filter == PlanNoteFilter::All,
            None,
            p,
            PlanNoteFilter::All,
        ))
        .child(filter_chip(
            "plan-note-filter-contract",
            "Contracts",
            contract_count,
            active_filter == PlanNoteFilter::Contract,
            None,
            p,
            PlanNoteFilter::Contract,
        ))
        .child(filter_chip(
            "plan-note-filter-decision",
            "Decisions",
            decision_count,
            active_filter == PlanNoteFilter::Decision,
            None,
            p,
            PlanNoteFilter::Decision,
        ));
    if question_count > 0 || active_filter == PlanNoteFilter::Question {
        filter_chips = filter_chips.child(filter_chip(
            "plan-note-filter-question",
            "Questions",
            question_count,
            active_filter == PlanNoteFilter::Question,
            (question_count > 0).then_some(p.yellow),
            p,
            PlanNoteFilter::Question,
        ));
    }
    if status_count > 0 || active_filter == PlanNoteFilter::Status {
        filter_chips = filter_chips.child(filter_chip(
            "plan-note-filter-status",
            "Status",
            status_count,
            active_filter == PlanNoteFilter::Status,
            None,
            p,
            PlanNoteFilter::Status,
        ));
    }
    filter_chips = filter_chips.child(filter_chip(
        "plan-note-filter-blocker",
        "Blockers",
        blocker_count,
        active_filter == PlanNoteFilter::Blocker,
        (blocker_count > 0).then_some(p.red),
        p,
        PlanNoteFilter::Blocker,
    ));

    let mut header_row = row()
        .key("plan-notes-header")
        .w_full()
        .min_w(0.0)
        .center_y()
        .gap(8.0)
        .child(filter_chips);
    if !project_notes.is_empty() {
        header_row = header_row.child(action_pill(
            "plan-notes-clear-all",
            "Clear all",
            ButtonStyle::Ghost,
            p,
            |s| s.clear_board_notes_for_active_project(),
        ));
    }
    body = body.child(header_row);

    if let Some(load_err) = notes_load_error {
        body = body.child(
            col()
                .key("plan-notes-load-error")
                .w_full()
                .min_w(0.0)
                .px(12.0)
                .py(9.0)
                .gap(4.0)
                .radius(radius::MD)
                .continuous_corners()
                .clip_rounded(radius::MD)
                .fill(p.yellow.alpha(0.08))
                .border(1.0, p.yellow.alpha(0.35))
                .child(
                    row()
                        .w_full()
                        .min_w(0.0)
                        .items_start()
                        .gap(8.0)
                        .child(
                            text("Shared notes file could not be read; writes are paused to prevent data loss.")
                                .font(TextStyle::new(12.0, 400.0))
                                .color(p.yellow)
                                .grow(1.0)
                                .shrink_by(1.0)
                                .min_w(0.0)
                                .wrap_anywhere(),
                        )
                        .child(crate::copy_button::copy_icon_button::<AppState>(
                            "plan-notes-load-error-copy",
                            "Copy error",
                            load_err.clone(),
                            p,
                        )),
                )
                .child(
                    text(load_err.clone())
                        .font(TextStyle::new(11.0, 400.0).mono())
                        .color(p.text_dim)
                        .w_full()
                        .min_w(0.0)
                        .wrap_anywhere(),
                ),
        );
    }

    if state.plan_board_ui.notes_composer_open {
        let mut kind_row = row().min_w(0.0).center_y().gap(4.0).flex_wrap();
        for kind in [
            BoardNoteKind::Contract,
            BoardNoteKind::Decision,
            BoardNoteKind::Question,
            BoardNoteKind::Status,
            BoardNoteKind::Blocker,
        ] {
            let selected = state.plan_board_ui.new_note_kind == Some(kind);
            let (fg, bg) = note_kind_palette(Some(kind), p);
            kind_row = kind_row.child(
                el().key(format!("plan-note-kind-{}", kind.as_str()))
                    .role("button")
                    .label(kind.as_str())
                    .checked(selected)
                    .focusable(true)
                    .px(7.0)
                    .py(3.0)
                    .radius(5.0)
                    .shrink_by(0.0)
                    .cursor(Cursor::Pointer)
                    .fill(if selected { bg } else { Color::TRANSPARENT })
                    .hover(p.bg_hover)
                    .on_press(move |s: &mut AppState| {
                        s.plan_board_ui.new_note_kind =
                            if s.plan_board_ui.new_note_kind == Some(kind) {
                                None
                            } else {
                                Some(kind)
                            };
                    })
                    .child(
                        text(kind.as_str())
                            .font(TextStyle::new(11.0, if selected { 600.0 } else { 500.0 }))
                            .color(if selected { fg } else { p.text_dim })
                            .a11y_hidden(),
                    ),
            );
        }

        let topic_input = text_input(&state.plan_board_ui.new_note_topic_input, mono)
            .key("plan-note-topic-input")
            .label("Note topic")
            .single_line()
            .align_y(Align::Center)
            .min_w(0.0)
            .h(28.0)
            .px(9.0)
            .radius(6.0)
            .fill(p.bg)
            .border(1.0, p.border)
            .color(p.text)
            .placeholder("Topic (e.g. templates-http)", p.text_dim)
            .on_edit(|s: &mut AppState| &mut s.plan_board_ui.new_note_topic_input)
            .on_submit(|s: &mut AppState, _| s.submit_human_board_note());
        let topic_section = if state.right_pane_tier().is_wide() {
            row()
                .w_full()
                .min_w(0.0)
                .center_y()
                .gap(8.0)
                .child(topic_input.grow(1.0))
                .child(kind_row)
        } else {
            col()
                .w_full()
                .min_w(0.0)
                .gap(6.0)
                .child(kind_row.w_full())
                .child(topic_input.w_full())
        };
        let note_input_el = text_input(
            &state.plan_board_ui.new_note_input,
            TextStyle::new(12.0, 400.0),
        )
        .key("plan-note-input")
        .label("Share note or contract")
        .single_line()
        .align_y(Align::Center)
        .min_w(0.0)
        .h(28.0)
        .px(9.0)
        .radius(6.0)
        .fill(p.bg)
        .border(1.0, p.border)
        .color(p.text)
        .placeholder("Contract, decision, or blocker details…", p.text_dim)
        .on_edit(|s: &mut AppState| &mut s.plan_board_ui.new_note_input)
        .on_submit(|s: &mut AppState, _| s.submit_human_board_note());
        let note_post_btn = action_pill_sized(
            "plan-note-post-btn",
            "Post",
            28.0,
            ButtonStyle::Primary,
            p,
            |s| s.submit_human_board_note(),
        );
        let note_input_row = if state.right_pane_tier().is_compact() {
            col()
                .w_full()
                .min_w(0.0)
                .gap(6.0)
                .child(note_input_el.w_full())
                .child(
                    row()
                        .w_full()
                        .min_w(0.0)
                        .center_y()
                        .flex_wrap()
                        .child(note_post_btn),
                )
        } else {
            row()
                .w_full()
                .min_w(0.0)
                .center_y()
                .gap(8.0)
                .child(note_input_el.grow(1.0))
                .child(note_post_btn)
        };
        body = body.child(
            col()
                .key("plan-note-composer")
                .w_full()
                .min_w(0.0)
                .padding(12.0)
                .gap(8.0)
                .radius(radius::MD)
                .continuous_corners()
                .fill(p.bg_panel)
                .border(1.0, p.border)
                .child(topic_section)
                .child(note_input_row),
        );
    }

    let filtered_notes: Vec<(usize, &BoardNote)> = project_notes
        .iter()
        .copied()
        .enumerate()
        .filter(|(_, n)| note_matches_filter(n, active_filter))
        .collect();

    if project_notes.is_empty() {
        body = body.child(
            empty_card(
                "No shared notes yet",
                "Post a contract, decision, or blocker to keep parallel sessions aligned.",
                p,
            )
            .key("plan-notes-empty"),
        );
    } else if filtered_notes.is_empty() {
        body = body.child(
            empty_card(
                "No notes match this filter",
                "Switch back to All to view every shared note.",
                p,
            )
            .key("plan-notes-empty-filtered"),
        );
    } else {
        let mut cards = col().key("plan-notes-list").w_full().min_w(0.0).gap(10.0);
        for (idx, note) in filtered_notes {
            let note_id_dismiss = note.id.clone();
            let note_body_copy = note.body.clone();
            let note_id_toggle = note.id.clone();
            let (kind_fg, kind_bg) = note_kind_palette(note.kind, p);
            let outer_border = match note.kind {
                Some(BoardNoteKind::Blocker) => p.red.alpha(0.35),
                Some(BoardNoteKind::Question) => p.yellow.alpha(0.35),
                _ => p.border.alpha(0.55),
            };

            let author = note
                .author_title
                .as_deref()
                .filter(|s| !s.trim().is_empty())
                .or_else(|| {
                    note.author_terminal_id
                        .as_deref()
                        .filter(|s| !s.trim().is_empty())
                })
                .or_else(|| {
                    note.author_session_id
                        .as_deref()
                        .filter(|s| !s.trim().is_empty())
                })
                .unwrap_or("unknown");

            let cleaned_body: String = note
                .body
                .replace("\r\n", "\n")
                .replace('\r', "\n")
                .chars()
                .map(|c| {
                    if c == '\n' || c == '\t' {
                        c
                    } else if c.is_control() {
                        ' '
                    } else {
                        c
                    }
                })
                .collect();

            let is_expanded = state.plan_board_ui.expanded_note_ids.contains(&note.id);
            let (preview, is_truncated) = if is_expanded {
                (cleaned_body, false)
            } else {
                let (line_count, limited_lines) = {
                    let lines: Vec<&str> = cleaned_body.lines().collect();
                    let count = lines.len();
                    let joined = if count > 4 {
                        Some(lines[..4].join("\n"))
                    } else {
                        None
                    };
                    (count, joined.unwrap_or(cleaned_body))
                };
                if limited_lines.chars().count() > 175 {
                    let prefix: String = limited_lines.chars().take(175).collect();
                    let mut truncated = prefix.trim_end().to_string();
                    truncated.push('…');
                    (truncated, true)
                } else if line_count > 4 {
                    let mut truncated = limited_lines.trim_end().to_string();
                    truncated.push('…');
                    (truncated, true)
                } else {
                    (limited_lines, false)
                }
            };

            let mut row1 = row().w_full().min_w(0.0).center_y().gap(8.0).child(
                text(note.topic.clone())
                    .font(TextStyle::new(12.5, 600.0).mono())
                    .color(p.text)
                    .min_w(0.0)
                    .truncate(),
            );
            if let Some(kind) = note.kind {
                row1 = row1.child(
                    el().key(format!("plan-note-kind-badge-{idx}"))
                        .px(6.0)
                        .py(2.0)
                        .radius(4.0)
                        .shrink_by(0.0)
                        .fill(kind_bg)
                        .child(
                            text(kind.as_str())
                                .font(TextStyle::new(12.0, 500.0))
                                .color(kind_fg),
                        ),
                );
            }
            if note.revision > 1 {
                row1 = row1.child(
                    text(format!("v{}", note.revision))
                        .key(format!("plan-note-rev-{idx}"))
                        .font(TextStyle::new(12.0, 400.0).mono())
                        .color(p.text_dim.alpha(0.65))
                        .shrink_by(0.0),
                );
            }

            let copy_btn = el()
                .key(format!("plan-note-copy-{idx}"))
                .role("button")
                .label("Copy note")
                .focusable(true)
                .h(22.0)
                .px(6.0)
                .shrink_by(0.0)
                .center()
                .radius(4.0)
                .cursor(Cursor::Pointer)
                .hover(p.bg_hover)
                .on_press(move |_s: &mut AppState, tx: &mut rune::Tx| {
                    tx.copy(note_body_copy.clone());
                })
                .child(
                    text("Copy")
                        .font(TextStyle::new(12.0, 400.0))
                        .color(p.text_dim)
                        .a11y_hidden(),
                );
            let dismiss_btn = dismiss_icon_btn(
                format!("plan-note-dismiss-{idx}"),
                "Dismiss note",
                p,
                move |s| s.remove_board_note(&note_id_dismiss),
            );

            row1 = row1
                .child(spacer())
                .child(
                    text(format_elapsed_ago(note.updated_at_ms, now_ms))
                        .font(TextStyle::new(12.0, 400.0))
                        .color(p.text_dim.alpha(0.65))
                        .shrink_by(0.0),
                )
                .child(copy_btn)
                .child(dismiss_btn);

            let body_el = col()
                .key(format!("plan-note-body-{idx}"))
                .w_full()
                .min_w(0.0)
                .pt(8.0)
                .child(
                    text(preview)
                        .key(format!("plan-note-body-text-{idx}"))
                        .font(TextStyle::new(12.5, 400.0))
                        .color(p.text.alpha(0.92))
                        .w_full()
                        .min_w(0.0)
                        .wrap_anywhere(),
                );

            let mut inner = col()
                .w_full()
                .min_w(0.0)
                .px(14.0)
                .py(12.0)
                .gap(0.0)
                .child(row1)
                .child(
                    text(author.to_string())
                        .font(TextStyle::new(12.0, 400.0))
                        .color(p.text_dim.alpha(0.65))
                        .pt(2.0)
                        .min_w(0.0)
                        .truncate(),
                )
                .child(body_el);

            if is_truncated || is_expanded {
                let expand_label = if is_expanded {
                    "Show less ▴"
                } else {
                    "Read full note ▾"
                };
                inner = inner.child(
                    el().key(format!("plan-note-expand-{idx}"))
                        .role("button")
                        .label(if is_expanded {
                            "Collapse note"
                        } else {
                            "Expand note"
                        })
                        .focusable(true)
                        .w_fit()
                        .pt(8.0)
                        .cursor(Cursor::Pointer)
                        .on_press(move |s: &mut AppState| {
                            if !s.plan_board_ui.expanded_note_ids.remove(&note_id_toggle) {
                                s.plan_board_ui
                                    .expanded_note_ids
                                    .insert(note_id_toggle.clone());
                            }
                        })
                        .child(
                            text(expand_label)
                                .font(TextStyle::new(12.0, 500.0))
                                .color(p.accent)
                                .a11y_hidden(),
                        ),
                );
            }

            cards = cards.child(
                el().key(format!("plan-note-{idx}"))
                    .w_full()
                    .min_w(0.0)
                    .radius(radius::MD)
                    .continuous_corners()
                    .clip_rounded(radius::MD)
                    .fill(p.bg_panel)
                    .border(1.0, outer_border)
                    .child(inner),
            );
        }
        body = body.child(cards);
    }

    body
}

fn render_messages_tab(
    mut body: El,
    sessions: &[BoardSessionEntry],
    exchanges: &[&PeerExchangeEvent],
    now_ms: u64,
    p: SeltPalette,
) -> El {
    let mut header_row = row()
        .key("plan-messages-header")
        .w_full()
        .min_w(0.0)
        .center_y()
        .gap(8.0)
        .child(section_label(
            format!("PEER EXCHANGES · LATEST {}", exchanges.len()),
            p,
        ))
        .child(spacer());
    if !exchanges.is_empty() {
        header_row = header_row.child(action_pill(
            "plan-messages-clear-all",
            "Clear all",
            ButtonStyle::Ghost,
            p,
            |s| s.clear_peer_exchanges_for_active_project(),
        ));
    }
    body = body.child(header_row);

    if exchanges.is_empty() {
        return body.child(
            empty_card(
                "No messages exchanged yet",
                "Peer messages between parallel agent sessions will appear here in full.",
                p,
            )
            .key("plan-messages-empty"),
        );
    }

    let parent_ids: HashSet<&str> = sessions
        .iter()
        .filter_map(|s| s.parent_terminal_id.as_deref())
        .collect();

    let mut list = hairline_container(p).key("plan-messages-list");
    for (idx, ex) in exchanges.iter().enumerate() {
        let from_is_parent = ex
            .from_terminal_id
            .as_deref()
            .is_some_and(|id| parent_ids.contains(id));
        let to_is_parent = parent_ids.contains(ex.to_terminal_id.as_str());
        let from_short = short_session_label(&ex.from_title, from_is_parent);
        let to_short = short_session_label(&ex.to_title, to_is_parent);
        let to_tid = ex.to_terminal_id.clone();
        let ex_id = ex.id;

        let from_tone = peer_badge_color(&from_short, p);
        let from_chip = if let Some(ref ftid) = ex.from_terminal_id {
            let ftid_click = ftid.clone();
            el().key(format!("plan-message-from-{idx}"))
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
                .on_press(move |s: &mut AppState| s.focus_terminal_tab_by_id(&ftid_click))
                .child(
                    text(from_short)
                        .font(TextStyle::new(11.0, 600.0).mono())
                        .color(from_tone)
                        .a11y_hidden(),
                )
        } else {
            el().key(format!("plan-message-from-{idx}"))
                .px(6.0)
                .py(2.0)
                .radius(4.0)
                .shrink_by(0.0)
                .fill(from_tone.alpha(0.14))
                .child(
                    text(from_short)
                        .font(TextStyle::new(11.0, 600.0).mono())
                        .color(from_tone),
                )
        };

        let to_chip = el()
            .key(format!("plan-message-to-{idx}"))
            .role("button")
            .label(format!("Focus {}", ex.to_title))
            .focusable(true)
            .px(6.0)
            .py(2.0)
            .radius(4.0)
            .shrink_by(0.0)
            .cursor(Cursor::Pointer)
            .fill(p.bg_raised)
            .hover(p.bg_hover)
            .on_press(move |s: &mut AppState| s.focus_terminal_tab_by_id(&to_tid))
            .child(
                text(to_short)
                    .font(TextStyle::new(11.0, 500.0).mono())
                    .color(p.text_dim)
                    .a11y_hidden(),
            );

        let mut item = col()
            .key(format!("plan-message-{idx}"))
            .w_full()
            .min_w(0.0)
            .px(14.0)
            .py(12.0)
            .gap(6.0)
            .hover(p.bg_raised.alpha(0.65));
        if idx > 0 {
            item = item.border_sides([1.0, 0.0, 0.0, 0.0], p.border.alpha(0.45));
        }

        item = item
            .child(
                row()
                    .w_full()
                    .min_w(0.0)
                    .center_y()
                    .gap(8.0)
                    .child(from_chip)
                    .child(
                        text("→")
                            .font(TextStyle::new(12.0, 400.0))
                            .color(p.text_dim.alpha(0.55))
                            .shrink_by(0.0),
                    )
                    .child(to_chip)
                    .child(
                        text(ex.to_title.clone())
                            .font(TextStyle::new(12.0, 400.0))
                            .color(p.text_dim.alpha(0.65))
                            .min_w(0.0)
                            .truncate(),
                    )
                    .child(spacer())
                    .child(
                        text(format_elapsed_ago(ex.timestamp_ms, now_ms))
                            .font(TextStyle::new(12.0, 400.0).mono())
                            .color(p.text_dim.alpha(0.65))
                            .shrink_by(0.0),
                    )
                    .child(dismiss_icon_btn(
                        format!("plan-message-dismiss-{idx}"),
                        "Dismiss message",
                        p,
                        move |s| s.remove_peer_exchange(ex_id),
                    )),
            )
            .child(
                text(ex.summary.clone())
                    .font(TextStyle::new(12.5, 400.0))
                    .color(p.text.alpha(0.92))
                    .w_full()
                    .min_w(0.0)
                    .wrap_anywhere(),
            );
        list = list.child(item);
    }

    body.child(list)
}

fn render_tasks_tab(state: &AppState, mut body: El, p: SeltPalette) -> El {
    let mono = TextStyle::new(11.5, 400.0).mono();
    let task_input = text_input(
        &state.plan_board_ui.new_task_input,
        TextStyle::new(12.0, 400.0),
    )
    .key("plan-add-input")
    .label("Add plan task")
    .single_line()
    .align_y(Align::Center)
    .min_w(0.0)
    .h(32.0)
    .px(12.0)
    .radius(6.0)
    .fill(p.bg_panel)
    .border(1.0, p.border)
    .color(p.text)
    .placeholder(
        "Add a task (mention files or @model provider/id)…",
        p.text_dim,
    )
    .on_edit(|s: &mut AppState| &mut s.plan_board_ui.new_task_input)
    .on_submit(|s: &mut AppState, _| s.add_plan_board_task());
    let task_add_btn = action_pill_sized(
        "plan-add-btn",
        "Add",
        32.0,
        ButtonStyle::Secondary,
        p,
        |s| s.add_plan_board_task(),
    );
    let task_reload_btn = action_pill_sized(
        "plan-refresh-btn",
        "Reload",
        32.0,
        ButtonStyle::Ghost,
        p,
        |s| s.refresh_plan_board(),
    );
    let add_row = if state.right_pane_tier().is_compact() {
        col()
            .key("plan-tasks-add-row")
            .w_full()
            .min_w(0.0)
            .gap(6.0)
            .child(task_input.w_full())
            .child(
                row()
                    .w_full()
                    .min_w(0.0)
                    .center_y()
                    .gap(6.0)
                    .flex_wrap()
                    .child(task_add_btn)
                    .child(task_reload_btn),
            )
    } else {
        row()
            .key("plan-tasks-add-row")
            .w_full()
            .min_w(0.0)
            .center_y()
            .gap(8.0)
            .child(task_input.grow(1.0))
            .child(task_add_btn)
            .child(task_reload_btn)
    };
    body = body.child(add_row);

    if state.plan_board_ui.tasks.is_empty() {
        return body.child(
            empty_card(
                "No tasks tracked yet",
                "Add a task above, or create a PLAN.md in your repo to sync checklists.",
                p,
            )
            .key("plan-tasks-empty"),
        );
    }

    let has_done = state
        .plan_board_ui
        .tasks
        .iter()
        .any(|t| t.state == PlanTaskState::Done);
    let mut header_row = row()
        .key("plan-tasks-header")
        .w_full()
        .min_w(0.0)
        .center_y()
        .gap(8.0)
        .flex_wrap()
        .child(
            section_label(format!("TASKS · {}", state.plan_board_ui.tasks.len()), p).shrink_by(0.0),
        )
        .child(spacer());
    let target_label = match state.plan_board_ui.dispatch_target.as_str() {
        "agent" | "selt" | "core" => "Agent",
        "claude" => "Claude",
        "codex" => "Codex",
        "muse" => "Muse",
        "grok" => "Grok",
        "gemini" | "agy" => "Gemini",
        other => other,
    };
    header_row = header_row.child(action_pill(
        "plan-dispatch-target-btn",
        format!("Target: {target_label}"),
        ButtonStyle::Secondary,
        p,
        |s| s.cycle_plan_dispatch_target(),
    ));
    if has_done {
        header_row = header_row.child(action_pill(
            "plan-tasks-clear-done",
            "Clear done",
            ButtonStyle::Ghost,
            p,
            |s| s.clear_done_plan_board_tasks(),
        ));
    }
    header_row = header_row.child(action_pill(
        "plan-tasks-clear-all",
        "Clear all",
        ButtonStyle::Ghost,
        p,
        |s| s.clear_all_plan_board_tasks(),
    ));
    body = body.child(header_row);

    let mut list = hairline_container(p).key("plan-tasks-list");
    for (idx, task) in state.plan_board_ui.tasks.iter().enumerate() {
        let (glyph, col_state, box_fill, box_border) = match task.state {
            PlanTaskState::Pending => ("", p.text_dim, p.bg, p.border),
            PlanTaskState::Active => ("•", p.accent, p.accent.alpha(0.14), p.accent),
            PlanTaskState::Review => ("◎", p.yellow, p.yellow.alpha(0.14), p.yellow),
            PlanTaskState::Done => ("✓", p.green, p.green.alpha(0.16), p.green),
        };
        let checkbox = el()
            .key(format!("plan-task-toggle-{idx}"))
            .role("button")
            .label(format!("Toggle task {}", idx + 1))
            .focusable(true)
            .size(16.0, 16.0)
            .shrink_by(0.0)
            .center()
            .radius(4.0)
            .cursor(Cursor::Pointer)
            .fill(box_fill)
            .hover(p.bg_hover)
            .border(1.0, box_border)
            .on_press(move |s: &mut AppState| s.toggle_plan_task_done(idx))
            .child(
                text(glyph)
                    .font(TextStyle::new(11.0, 600.0))
                    .color(col_state)
                    .a11y_hidden(),
            );

        let mut meta_parts = Vec::new();
        if let Some(ref tid) = task.id {
            meta_parts.push(tid.clone());
        }
        if task.state == PlanTaskState::Active && task.review_round > 0 {
            meta_parts.push(format!(
                "reopened · round {}",
                task.review_round.saturating_add(1)
            ));
        }
        if !task.depends_on.is_empty() {
            meta_parts.push(format!("after: {}", task.depends_on.join(", ")));
        }
        if !task.paths.is_empty() {
            meta_parts.push(task.paths.join(", "));
        }
        if let Some(m) = &task.model {
            meta_parts.push(format!("@{m}"));
        }
        if task.reviewer_terminal_id.is_none()
            && let Some(rtgt) = task.reviewer_target.as_deref()
        {
            if let Some(rmod) = task.reviewer_model.as_deref() {
                meta_parts.push(format!("reviewer:{rtgt}/{rmod}"));
            } else {
                meta_parts.push(format!("reviewer:{rtgt}"));
            }
        }
        if is_review_task(task) {
            meta_parts.push("@review".to_string());
        }
        if let Some(sched) = parse_schedule_marker(&task.text) {
            meta_parts.push(format_schedule_badge(sched));
        }
        if let Some(wid) = &task.worker_id {
            meta_parts.push(format!("worker:{wid}"));
        }
        if let Some(res) = &task.dispatch_result {
            meta_parts.push(format!("last:{:?}", res.outcome));
        }

        let mut content = col().grow(1.0).min_w(0.0).gap(4.0).child(
            text(task.text.clone())
                .font(TextStyle::new(12.5, 400.0))
                .color(if task.state == PlanTaskState::Done {
                    p.text_dim.alpha(0.7)
                } else {
                    p.text
                })
                .w_full()
                .min_w(0.0)
                .wrap_anywhere(),
        );

        if task.owner_terminal_id.is_some()
            || task.reviewer_terminal_id.is_some()
            || !meta_parts.is_empty()
        {
            let mut meta_row = row()
                .key(format!("plan-task-meta-{idx}"))
                .w_full()
                .min_w(0.0)
                .center_y()
                .gap(6.0)
                .flex_wrap();
            if let Some(ref otid) = task.owner_terminal_id {
                let owner_title = state
                    .terminals
                    .tabs
                    .iter()
                    .find(|t| t.id == *otid)
                    .map(|t| t.title.clone())
                    .unwrap_or_else(|| "Owner".to_string());
                let otid_click = otid.clone();
                meta_row = meta_row.child(
                    el().key(format!("plan-task-owner-{idx}"))
                        .role("button")
                        .label(format!("Focus task owner {owner_title}"))
                        .focusable(true)
                        .h(20.0)
                        .px(7.0)
                        .min_w(0.0)
                        .max_w(160.0)
                        .center()
                        .radius(4.0)
                        .cursor(Cursor::Pointer)
                        .fill(p.accent.alpha(0.12))
                        .hover(p.bg_hover)
                        .on_press(move |s: &mut AppState| {
                            s.focus_terminal_tab_by_id(&otid_click);
                        })
                        .child(
                            text(owner_title)
                                .font(TextStyle::new(10.5, 500.0))
                                .color(p.accent)
                                .min_w(0.0)
                                .truncate()
                                .a11y_hidden(),
                        ),
                );
            }
            if let Some(ref rtid) = task.reviewer_terminal_id {
                let rev_title = state
                    .terminals
                    .tabs
                    .iter()
                    .find(|t| t.id == *rtid)
                    .map(|t| t.title.clone())
                    .unwrap_or_else(|| "Reviewer".to_string());
                let rtid_click = rtid.clone();
                meta_row = meta_row.child(
                    el().key(format!("plan-task-reviewer-{idx}"))
                        .role("button")
                        .label(format!("Focus task reviewer {rev_title}"))
                        .focusable(true)
                        .h(20.0)
                        .px(7.0)
                        .min_w(0.0)
                        .max_w(180.0)
                        .center()
                        .radius(4.0)
                        .cursor(Cursor::Pointer)
                        .fill(p.purple.alpha(0.14))
                        .hover(p.bg_hover)
                        .on_press(move |s: &mut AppState| {
                            s.focus_terminal_tab_by_id(&rtid_click);
                        })
                        .child(
                            text(format!("Review: {rev_title}"))
                                .font(TextStyle::new(10.5, 500.0))
                                .color(p.purple)
                                .min_w(0.0)
                                .truncate()
                                .a11y_hidden(),
                        ),
                );
            }
            if !meta_parts.is_empty() {
                meta_row = meta_row.child(
                    text(meta_parts.join(" · "))
                        .key(format!("plan-task-meta-text-{idx}"))
                        .font(mono)
                        .color(p.text_dim.alpha(0.72))
                        .grow(1.0)
                        .min_w(0.0)
                        .truncate(),
                );
            }
            content = content.child(meta_row);
        }

        if !task.invariants.is_empty() && task.state != PlanTaskState::Done {
            let mut inv_col = col()
                .key(format!("plan-task-invariants-{idx}"))
                .w_full()
                .min_w(0.0)
                .gap(2.0);
            for (inv_i, inv) in task.invariants.iter().take(3).enumerate() {
                inv_col = inv_col.child(
                    text(format!("- {inv}"))
                        .key(format!("plan-task-inv-{idx}-{inv_i}"))
                        .font(TextStyle::new(11.5, 400.0))
                        .color(p.text_dim.alpha(0.82))
                        .w_full()
                        .min_w(0.0)
                        .wrap_anywhere(),
                );
            }
            if task.invariants.len() > 3 {
                inv_col = inv_col.child(
                    text(format!("+{} more invariant(s)", task.invariants.len() - 3))
                        .key(format!("plan-task-inv-more-{idx}"))
                        .font(mono)
                        .color(p.text_dim.alpha(0.6))
                        .w_full()
                        .min_w(0.0),
                );
            }
            content = content.child(inv_col);
        }

        if let Some(ref reason) = task.blocked_reason
            && task.state != PlanTaskState::Done
        {
            content = content.child(
                text(format!("Blocked: {reason}"))
                    .key(format!("plan-task-blocked-{idx}"))
                    .font(mono)
                    .color(p.yellow)
                    .w_full()
                    .min_w(0.0)
                    .wrap_anywhere(),
            );
        }

        let deps_satisfied =
            selt_runtime::plan_board::task_dependencies_satisfied(&state.plan_board_ui.tasks, idx);
        let right_ctl = if task.state == PlanTaskState::Pending {
            if deps_satisfied {
                action_pill(
                    format!("plan-task-dispatch-{idx}"),
                    "Dispatch",
                    ButtonStyle::Secondary,
                    p,
                    move |s| s.dispatch_plan_task(idx),
                )
            } else {
                el().key(format!("plan-task-dispatch-{idx}"))
                    .role("button")
                    .label("Waiting on dependencies")
                    .h(22.0)
                    .px(8.0)
                    .w_fit()
                    .shrink_by(0.0)
                    .center()
                    .radius(999.0)
                    .fill(p.yellow.alpha(0.12))
                    .child(
                        text("Waiting")
                            .font(TextStyle::new(11.0, 500.0))
                            .color(p.yellow)
                            .a11y_hidden(),
                    )
            }
        } else {
            let (label, fg, bg): (std::borrow::Cow<'static, str>, _, _) = match task.state {
                PlanTaskState::Active => (
                    std::borrow::Cow::Borrowed("Running"),
                    p.accent,
                    p.accent.alpha(0.14),
                ),
                PlanTaskState::Review => {
                    let lbl = if task.review_round > 1 {
                        std::borrow::Cow::Owned(format!("Review · round {}", task.review_round))
                    } else {
                        std::borrow::Cow::Borrowed("Review")
                    };
                    (lbl, p.yellow, p.yellow.alpha(0.14))
                }
                PlanTaskState::Done => (
                    std::borrow::Cow::Borrowed("Done"),
                    p.green,
                    p.green.alpha(0.12),
                ),
                PlanTaskState::Pending => (
                    std::borrow::Cow::Borrowed("Dispatch"),
                    p.text_dim,
                    p.bg_raised,
                ),
            };
            el().key(format!("plan-task-dispatch-{idx}"))
                .role("button")
                .label(label.as_ref())
                .h(22.0)
                .px(8.0)
                .w_fit()
                .shrink_by(0.0)
                .center()
                .radius(999.0)
                .fill(bg)
                .child(
                    text(label.into_owned())
                        .font(TextStyle::new(11.0, 500.0))
                        .color(fg)
                        .a11y_hidden(),
                )
        };

        let mut item = row()
            .key(format!("plan-task-{idx}"))
            .w_full()
            .min_w(0.0)
            .px(14.0)
            .py(10.0)
            .gap(12.0)
            .child(el().pt(2.0).shrink_by(0.0).child(checkbox))
            .child(content)
            .child(right_ctl)
            .child(dismiss_icon_btn(
                format!("plan-task-delete-{idx}"),
                format!("Delete task {}", idx + 1),
                p,
                move |s| s.remove_plan_board_task(idx),
            ));

        if idx > 0 {
            list = list.child(
                el().key(format!("plan-task-div-{idx}"))
                    .w_full()
                    .h(1.0)
                    .fill(p.border.alpha(0.45)),
            );
        }
        match task.state {
            PlanTaskState::Active => {
                item = item.fill(p.accent.alpha(0.04));
            }
            PlanTaskState::Review => {
                item = item.fill(p.yellow.alpha(0.04));
            }
            PlanTaskState::Pending | PlanTaskState::Done => {}
        }

        list = list.child(item);
    }

    body.child(list)
}
