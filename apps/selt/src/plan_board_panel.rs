//! Plan Board & Task Dispatch pane (`v0.1.80:electron/plan-board.ts`).
//!
//! Parses project plan tasks (`PLAN.md`, `TODO.md`, `.selt/plan.md`) via
//! `selt_runtime::plan_board::parse_plan_tasks`, tracks live file-edit progress
//! via `mark_plan_progress`, lets users add/toggle tasks, and dispatches tasks
//! directly to the active agent terminal. Zero FS I/O inside `view()`.

use std::collections::BTreeMap;
use std::time::Instant;

use rune::tok::{TextStyle, radius, space, type_};
use rune::{Align, Cursor, El, ScrollSpec, TextEdit, col, el, row, spacer, text, text_input};
use selt_runtime::leases::WriteLeaseId;
use selt_runtime::plan_board::{
    PlanTask, PlanTaskState, is_review_task, mark_plan_progress, parse_plan_tasks,
    parse_schedule_marker,
};
use selt_runtime::scheduler::{ScheduleRunner, format_schedule_badge};
use selt_runtime::subagent_host::SubagentHost;
use selt_runtime::workspace::WorkspaceManager;
use selt_shared::subagent_approval::SubagentApprovalRequest;

use crate::app::{ActivePane, AppState};
use crate::plan_board_workers::{DispatchedWorker, default_subagent_host};
use crate::review_panel::{ButtonStyle, action_pill, action_pill_sized, panel_close_btn};
use crate::theme::SeltPalette;

const PLAN_CANDIDATE_FILES: [&str; 3] = ["PLAN.md", ".selt/plan.md", "TODO.md"];

pub(crate) struct PlanBoardUiState {
    pub(crate) open: bool,
    pub(crate) source_file: Option<String>,
    pub(crate) tasks: Vec<PlanTask>,
    pub(crate) new_task_input: TextEdit,
    pub(crate) subagent_host: SubagentHost,
    pub(crate) scheduler: ScheduleRunner,
    pub(crate) workers: BTreeMap<String, DispatchedWorker>,
    pub(crate) agent_leases: BTreeMap<String, WriteLeaseId>,
    pub(crate) terminal_tool_outcomes: BTreeMap<String, BTreeMap<String, bool>>,
    pub(crate) pending_approvals: Vec<SubagentApprovalRequest>,
    pub(crate) next_worker_seq: u64,
    pub(crate) markers_swept: bool,
    pub(crate) last_approval_poll: Option<Instant>,
    pub(crate) last_schedule_poll: Option<Instant>,
}

impl Default for PlanBoardUiState {
    fn default() -> Self {
        Self {
            open: false,
            source_file: None,
            tasks: Vec::new(),
            new_task_input: TextEdit::new(""),
            subagent_host: default_subagent_host(),
            scheduler: ScheduleRunner::new(),
            workers: BTreeMap::new(),
            agent_leases: BTreeMap::new(),
            terminal_tool_outcomes: BTreeMap::new(),
            pending_approvals: Vec::new(),
            next_worker_seq: 0,
            markers_swept: false,
            last_approval_poll: None,
            last_schedule_poll: None,
        }
    }
}

impl AppState {
    pub(crate) fn refresh_plan_board(&mut self) {
        let Some(root) = self.active_root() else {
            self.plan_board_ui.source_file = None;
            self.plan_board_ui.tasks.clear();
            return;
        };
        for rel in PLAN_CANDIDATE_FILES {
            if let Ok(content) = WorkspaceManager::read_text_file(&root, rel) {
                let mut parsed = parse_plan_tasks(&content, Some(&root));
                if parsed.is_empty() {
                    let wrapped = format!("## Plan\n{content}");
                    parsed = parse_plan_tasks(&wrapped, Some(&root));
                }
                if !parsed.is_empty() {
                    self.plan_board_ui.source_file = Some(rel.to_string());
                    self.plan_board_ui.tasks = parsed;
                    self.sync_plan_scheduler();
                    return;
                }
            }
        }
        self.plan_board_ui.source_file = None;
    }

    pub(crate) fn open_plan_board_panel(&mut self) {
        if self.plan_board_ui.tasks.is_empty() {
            self.refresh_plan_board();
        }
        self.clear_right_pane_overlays();
        self.show_editor = false;
        self.plan_board_ui.open = true;
        self.terminal_fullscreen = false;
        self.active_pane = ActivePane::Editor;
    }

    pub(crate) fn close_plan_board_panel(&mut self) {
        self.close_right_pane_completely();
    }

    fn persist_plan_file(&self) {
        let Some(src) = self.plan_board_ui.source_file.as_deref() else {
            return;
        };
        if src.is_empty() || src.starts_with('/') {
            return;
        }
        let Some(root) = self.active_root() else {
            return;
        };
        let path = root.join(src);
        let mut md = String::from("## Plan\n");
        for task in &self.plan_board_ui.tasks {
            let box_ch = if task.state == PlanTaskState::Done {
                "x"
            } else {
                " "
            };
            md.push_str(&format!("- [{box_ch}] {}\n", task.text));
        }
        let _ = selt_shared::durable_write::durable_atomic_write(&path, md.as_bytes());
    }

    pub(crate) fn add_plan_board_task(&mut self) {
        let raw = self.plan_board_ui.new_task_input.text.trim().to_string();
        if raw.is_empty() {
            return;
        }
        let bullet = if raw.starts_with("- ") || raw.starts_with("* ") || raw.starts_with("+ ") {
            format!("## Plan\n{raw}")
        } else {
            format!("## Plan\n- {raw}")
        };
        let root = self.active_root();
        let parsed = parse_plan_tasks(&bullet, root.as_deref());
        if let Some(task) = parsed.into_iter().next() {
            self.plan_board_ui.tasks.push(task);
            self.sync_plan_scheduler();
            self.persist_plan_file();
        }
        self.plan_board_ui.new_task_input = TextEdit::new("");
    }

    pub(crate) fn toggle_plan_task_done(&mut self, idx: usize) {
        if let Some(task) = self.plan_board_ui.tasks.get_mut(idx) {
            task.state = match task.state {
                PlanTaskState::Done => PlanTaskState::Pending,
                PlanTaskState::Pending | PlanTaskState::Active => PlanTaskState::Done,
            };
        }
        self.sync_plan_scheduler();
        self.persist_plan_file();
    }

    pub(crate) fn dispatch_plan_task(&mut self, idx: usize) {
        self.dispatch_plan_task_by_index(idx);
    }

    pub(crate) fn mark_plan_progress_for_path(&mut self, rel_path: &str) {
        if !self.plan_board_ui.tasks.is_empty() {
            let _ = mark_plan_progress(&mut self.plan_board_ui.tasks, rel_path);
        }
    }
}

pub(crate) fn plan_board_pane(state: &AppState, p: SeltPalette) -> El {
    let mono = TextStyle::new(11.5, 400.0).mono();
    let total = state.plan_board_ui.tasks.len();
    let done = state
        .plan_board_ui
        .tasks
        .iter()
        .filter(|t| t.state == PlanTaskState::Done)
        .count();
    let src_badge = state
        .plan_board_ui
        .source_file
        .as_deref()
        .unwrap_or("in-memory");

    let active_subs = state.plan_board_ui.subagent_host.active_count();
    let sched_count = state.plan_board_ui.scheduler.scheduled_count();
    let sched_label = if state.plan_board_ui.scheduler.enabled {
        format!("Schedules ({sched_count})")
    } else {
        format!("Schedules Paused ({sched_count})")
    };

    let mut header = row()
        .key("plan-board-header")
        .w_full()
        .h(38.0)
        .px(10.0)
        .center_y()
        .gap(6.0)
        .fill(p.bg_panel)
        .child(
            text(format!("Plan Board ({done}/{total})"))
                .font(TextStyle::new(12.5, 600.0))
                .color(p.text)
                .shrink_by(0.0),
        )
        .child(
            text(src_badge)
                .font(mono)
                .color(p.text_dim)
                .min_w(0.0)
                .truncate(),
        );
    if active_subs > 0 {
        header = header.child(
            text(format!("{active_subs} sub"))
                .font(mono)
                .color(p.accent)
                .shrink_by(0.0),
        );
    }
    header = header
        .child(spacer())
        .child(action_pill(
            "plan-dispatch-batch-btn",
            "Dispatch Batch",
            ButtonStyle::Primary,
            p,
            |s| s.dispatch_plan_batch(),
        ))
        .child(panel_close_btn(
            "plan-back",
            "Close Plan Board",
            p,
            |s, tx| {
                s.close_plan_board_panel();
                s.focus_terminal_if_visible(tx);
            },
        ));

    let sched_dot = if state.plan_board_ui.scheduler.enabled {
        p.green
    } else {
        p.yellow
    };
    let sched_toggle = row()
        .key("plan-schedules-toggle")
        .role("button")
        .label(sched_label.clone())
        .focusable(true)
        .h(24.0)
        .px(9.0)
        .w_fit()
        .shrink_by(0.0)
        .center_y()
        .gap(6.0)
        .radius(6.0)
        .cursor(Cursor::Pointer)
        .fill(p.bg_raised)
        .hover(p.bg_hover)
        .border(1.0, p.border)
        .on_press(|s: &mut AppState| s.toggle_plan_scheduler())
        .child(
            el().size(6.0, 6.0)
                .radius(3.0)
                .fill(sched_dot)
                .a11y_hidden(),
        )
        .child(
            text(sched_label)
                .font(TextStyle::new(11.5, 500.0))
                .color(p.text_dim)
                .a11y_hidden(),
        );

    let actions_bar = row()
        .key("plan-board-actions-bar")
        .w_full()
        .h(34.0)
        .px(space::S2)
        .center_y()
        .gap(6.0)
        .fill(p.bg_panel)
        .child(sched_toggle)
        .child(spacer())
        .child(action_pill(
            "plan-refresh-btn",
            "Reload",
            ButtonStyle::Ghost,
            p,
            |s| s.refresh_plan_board(),
        ));

    let add_row = row()
        .w_full()
        .center_y()
        .gap(6.0)
        .child(
            text_input(&state.plan_board_ui.new_task_input, mono)
                .key("plan-add-input")
                .label("Add plan task")
                .single_line()
                .align_y(Align::Center)
                .grow(1.0)
                .min_w(0.0)
                .h(28.0)
                .px(8.0)
                .radius(6.0)
                .fill(p.bg_panel)
                .border(1.0, p.border)
                .color(p.text)
                .placeholder(
                    "Add a task (mention files or @model provider/id)…",
                    p.text_dim,
                )
                .on_edit(|s: &mut AppState| &mut s.plan_board_ui.new_task_input)
                .on_submit(|s: &mut AppState, _| s.add_plan_board_task()),
        )
        .child(action_pill_sized(
            "plan-add-btn",
            "Add",
            28.0,
            ButtonStyle::Secondary,
            p,
            |s| {
                s.add_plan_board_task();
            },
        ));

    let mut body = col()
        .w_full()
        .grow(1.0)
        .min_h(0.0)
        .padding(space::S3)
        .gap(8.0)
        .scroll(ScrollSpec::default())
        .child(add_row);

    for (idx, req) in state.plan_board_ui.pending_approvals.iter().enumerate() {
        body = body.child(
            row()
                .key(format!("subagent-approval-{idx}"))
                .w_full()
                .padding(space::S2)
                .center_y()
                .gap(8.0)
                .radius(radius::MD)
                .fill(p.bg_raised)
                .border(1.0, p.yellow.alpha(0.45))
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
                    move |s| s.decide_subagent_approval(idx, true),
                ))
                .child(action_pill(
                    format!("subagent-deny-{idx}"),
                    "Deny",
                    ButtonStyle::Tinted(p.red),
                    p,
                    move |s| s.decide_subagent_approval(idx, false),
                )),
        );
    }

    if state.plan_board_ui.tasks.is_empty() {
        body = body.child(
            text("No tasks found in PLAN.md / TODO.md. Add a task above to start tracking.")
                .font(type_::BODY)
                .color(p.text_dim),
        );
    } else {
        for (idx, task) in state.plan_board_ui.tasks.iter().enumerate() {
            let (glyph, col_state, box_fill, box_border) = match task.state {
                PlanTaskState::Pending => ("", p.text_dim, p.bg, p.border),
                PlanTaskState::Active => ("•", p.accent, p.accent.alpha(0.14), p.accent.alpha(0.5)),
                PlanTaskState::Done => ("✓", p.green, p.green.alpha(0.14), p.green.alpha(0.45)),
            };
            let task_checkbox = el()
                .key(format!("plan-task-toggle-{idx}"))
                .role("button")
                .label(format!("Toggle task {}", idx + 1))
                .focusable(true)
                .size(20.0, 20.0)
                .shrink_by(0.0)
                .center()
                .radius(5.0)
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
            if !task.paths.is_empty() {
                meta_parts.push(task.paths.join(", "));
            }
            if let Some(m) = &task.model {
                meta_parts.push(format!("@{m}"));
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

            let mut card = col()
                .key(format!("plan-task-{idx}"))
                .w_full()
                .padding(space::S2)
                .gap(4.0)
                .radius(radius::MD)
                .fill(p.bg_panel)
                .border(
                    1.0,
                    if task.state == PlanTaskState::Active {
                        p.accent.alpha(0.55)
                    } else {
                        p.border
                    },
                )
                .child(
                    row()
                        .w_full()
                        .center_y()
                        .gap(8.0)
                        .child(task_checkbox)
                        .child(
                            text(task.text.clone())
                                .font(type_::BODY)
                                .color(if task.state == PlanTaskState::Done {
                                    p.text_dim
                                } else {
                                    p.text
                                })
                                .grow(1.0)
                                .min_w(0.0),
                        )
                        .child(action_pill(
                            format!("plan-task-dispatch-{idx}"),
                            "Dispatch",
                            ButtonStyle::Secondary,
                            p,
                            move |s| s.dispatch_plan_task(idx),
                        )),
                );
            if !meta_parts.is_empty() {
                card = card.child(
                    text(meta_parts.join(" · "))
                        .font(mono)
                        .color(p.text_dim)
                        .truncate(),
                );
            }
            body = body.child(card);
        }
    }

    col()
        .key("plan-board-pane")
        .w_full()
        .h_full()
        .min_w(0.0)
        .min_h(0.0)
        .radius(radius::LG)
        .fill(p.bg)
        .border(1.0, p.border)
        .child(header)
        .child(el().w_full().h(1.0).fill(p.border))
        .child(actions_bar)
        .child(el().w_full().h(1.0).fill(p.border))
        .child(body)
}
