//! Compact Session Timeline strip rendered beneath the active agent terminal
//! (`v0.1.80:src/timeline.ts`).

use std::time::{Duration, Instant};

use rune::tok::TextStyle;
use rune::{Color, Cursor, El, el, row, text};
use selt_runtime::timeline::{TimelineEvent, TimelineEventKind, step_timeline_index};

use crate::app::{ActivePane, AppState, RightPane};
use crate::context_menu::{ContextAction, ContextMenuItem, ContextMenuState};
use crate::theme::SeltPalette;

const REPLAY_INTERVAL_MS: u64 = 650;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct SnapshotPreview {
    pub(crate) terminal_id: String,
    pub(crate) seq: u64,
    pub(crate) rel_path: Option<String>,
    pub(crate) label: String,
    pub(crate) content: String,
    pub(crate) lines: Vec<String>,
    pub(crate) max_line_chars: usize,
    pub(crate) state_id: Option<String>,
}

impl SnapshotPreview {
    pub(crate) fn new(
        terminal_id: String,
        seq: u64,
        rel_path: Option<String>,
        label: String,
        content: String,
        state_id: Option<String>,
    ) -> Self {
        let lines: Vec<String> = content.lines().map(ToString::to_string).collect();
        let max_line_chars = lines.iter().map(|l| l.chars().count()).max().unwrap_or(0);
        Self {
            terminal_id,
            seq,
            rel_path,
            label,
            content,
            lines,
            max_line_chars,
            state_id,
        }
    }
}

#[derive(Default)]
pub(crate) struct TimelineUiState {
    pub(crate) selected_seq: Option<u64>,
    pub(crate) replaying: bool,
    pub(crate) replay_cursor: usize,
    pub(crate) last_replay_step: Option<Instant>,
}

fn timeline_dot_context_menu(
    terminal_id: String,
    seq: u64,
    has_snapshot: bool,
    x: f32,
    y: f32,
) -> ContextMenuState {
    let mk = |label: &str, disabled: bool, separator_before: bool, action| ContextMenuItem {
        label: label.to_string(),
        shortcut: None,
        disabled,
        separator_before,
        action,
    };
    ContextMenuState {
        x,
        y,
        items: vec![
            mk(
                "View snapshot",
                !has_snapshot,
                false,
                ContextAction::TimelineView {
                    terminal_id: terminal_id.clone(),
                    seq,
                },
            ),
            mk(
                "Open in Editor (RO)",
                !has_snapshot,
                false,
                ContextAction::TimelineOpenEditor {
                    terminal_id: terminal_id.clone(),
                    seq,
                },
            ),
            mk(
                "Restore to this moment",
                !has_snapshot,
                true,
                ContextAction::TimelineRestore {
                    terminal_id: terminal_id.clone(),
                    seq,
                },
            ),
            mk(
                "Fork Worldline here",
                false,
                false,
                ContextAction::TimelineFork { terminal_id, seq },
            ),
        ],
    }
}

pub(crate) fn format_event_label(ev: &TimelineEvent) -> String {
    let base = match &ev.kind {
        TimelineEventKind::AgentStart { .. } => "run started".to_string(),
        TimelineEventKind::AgentSettled { outcome } => match outcome.as_deref() {
            Some(o) if !o.is_empty() => format!("settled ({o})"),
            _ => "run settled".to_string(),
        },
        TimelineEventKind::Tool { name, rel_path, ok } => {
            let status = if *ok { "" } else { " [err]" };
            match rel_path.as_deref() {
                Some(p) => format!("{name} {p}{status}"),
                None => format!("{name}{status}"),
            }
        }
        TimelineEventKind::DiskChange { rel_path } => format!("disk {rel_path}"),
    };
    match ev.source_label.as_deref().map(str::trim) {
        Some(src) if !src.is_empty() => format!("{base} · {src}"),
        _ => base,
    }
}

fn dot_color(kind: &TimelineEventKind, p: SeltPalette) -> Color {
    match kind {
        TimelineEventKind::AgentStart { .. } => p.accent,
        TimelineEventKind::AgentSettled { .. } => p.purple,
        TimelineEventKind::Tool { ok: true, .. } => p.green,
        TimelineEventKind::Tool { ok: false, .. } => p.red,
        TimelineEventKind::DiskChange { .. } => p.yellow,
    }
}

fn timeline_step_btn(
    key: &'static str,
    label: &'static str,
    help: &'static str,
    glyph: &'static str,
    enabled: bool,
    delta: isize,
    p: SeltPalette,
) -> El {
    el().key(key)
        .role("button")
        .label(label)
        .help(help)
        .focusable(true)
        .size(22.0, 22.0)
        .shrink_by(0.0)
        .center()
        .radius(5.0)
        .cursor(if enabled {
            Cursor::Pointer
        } else {
            Cursor::Default
        })
        .hover(if enabled {
            p.bg_hover
        } else {
            Color::TRANSPARENT
        })
        .on_press(move |s: &mut AppState| {
            if enabled {
                s.timeline_ui.replaying = false;
                s.step_timeline_selection(delta);
            }
        })
        .child(
            text(glyph)
                .font(TextStyle::new(12.0, 500.0).mono())
                .color(if enabled {
                    p.text_dim
                } else {
                    p.text_dim.alpha(0.35)
                })
                .a11y_hidden(),
        )
}

pub(crate) fn timeline_strip(state: &AppState, p: SeltPalette) -> Option<El> {
    let tid = state.terminals.active_tab()?.id.clone();
    let events = state.timeline.events_for(&tid);
    let mod_count = state
        .timeline
        .modified_count_for_scope(&state.active_review_scope());
    if events.is_empty() && mod_count == 0 {
        return None;
    }

    let selected_idx = state
        .timeline_ui
        .selected_seq
        .and_then(|s| events.iter().position(|e| e.seq == s))
        .unwrap_or_else(|| events.len().saturating_sub(1));
    let selected_ev = events.get(selected_idx).copied();
    let selected_seq = selected_ev.map(|e| e.seq);

    let can_play = !events.is_empty();
    let can_prev = can_play && selected_idx > 0;
    let can_next = can_play && selected_idx + 1 < events.len();
    let prev_btn = timeline_step_btn(
        "timeline-prev-btn",
        "Previous timeline moment",
        "Previous moment (‹)",
        "‹",
        can_prev,
        -1,
        p,
    );

    let play_glyph = if state.timeline_ui.replaying {
        "■"
    } else {
        "▶"
    };
    let play_btn = el()
        .key("timeline-replay-btn")
        .role("button")
        .label(if state.timeline_ui.replaying {
            "Stop timeline replay"
        } else {
            "Replay timeline"
        })
        .help(if state.timeline_ui.replaying {
            "Stop replay"
        } else {
            "Replay timeline"
        })
        .focusable(true)
        .size(22.0, 22.0)
        .shrink_by(0.0)
        .center()
        .radius(5.0)
        .cursor(if can_play {
            Cursor::Pointer
        } else {
            Cursor::Default
        })
        .fill(if state.timeline_ui.replaying {
            p.accent.alpha(0.14)
        } else {
            Color::TRANSPARENT
        })
        .hover(if can_play {
            p.bg_hover
        } else {
            Color::TRANSPARENT
        })
        .on_press(move |s: &mut AppState| {
            if can_play {
                s.toggle_timeline_replay();
            }
        })
        .child(
            text(play_glyph)
                .font(TextStyle::new(10.0, 600.0).mono())
                .color(if state.timeline_ui.replaying {
                    p.accent
                } else if can_play {
                    p.text_dim
                } else {
                    p.text_dim.alpha(0.35)
                })
                .a11y_hidden(),
        );

    let next_btn = timeline_step_btn(
        "timeline-next-btn",
        "Next timeline moment",
        "Next moment (›)",
        "›",
        can_next,
        1,
        p,
    );

    // Group events into turns separated by `AgentStart`.
    let mut turns: Vec<Vec<&TimelineEvent>> = Vec::new();
    for ev in &events {
        if matches!(ev.kind, TimelineEventKind::AgentStart { .. })
            && turns.last().is_some_and(|t| !t.is_empty())
        {
            turns.push(Vec::new());
        }
        if turns.is_empty() {
            turns.push(Vec::new());
        }
        if let Some(last) = turns.last_mut() {
            last.push(ev);
        }
    }

    let mut track = row()
        .grow(1.0)
        .min_w(0.0)
        .h_full()
        .px(4.0)
        .center_y()
        .scroll_x()
        .scroll_x_wheel(true);
    for (turn_idx, turn_events) in turns.iter().enumerate() {
        let turn_active = selected_seq.is_some_and(|sel| turn_events.iter().any(|e| e.seq == sel));
        let mut group = row()
            .key(format!("timeline-turn-{turn_idx}"))
            .h(20.0)
            .px(5.0)
            .mr(4.0)
            .radius(5.0)
            .center_y()
            .gap(2.0)
            .shrink_by(0.0)
            .fill(if turn_active {
                p.accent.alpha(0.08)
            } else {
                p.bg_raised.alpha(0.70)
            })
            .child(
                text(format!("T{}", turn_idx + 1))
                    .font(TextStyle::new(9.5, 400.0).mono())
                    .color(p.text_dim.alpha(0.65))
                    .mr(3.0)
                    .shrink_by(0.0)
                    .a11y_hidden(),
            );
        for ev in turn_events {
            let seq = ev.seq;
            let is_sel = selected_seq == Some(seq);
            let tid_click = tid.clone();
            let tid_menu = tid.clone();
            let has_snapshot = ev.snapshot_content.is_some();
            let dot_col = dot_color(&ev.kind, p);
            let lbl = format_event_label(ev);
            let a11y = format!("Timeline #{seq}: {lbl}");
            let mut mark = match &ev.kind {
                TimelineEventKind::AgentStart { .. } | TimelineEventKind::AgentSettled { .. } => {
                    el().size(5.0, 5.0).radius(2.5).fill(dot_col)
                }
                TimelineEventKind::Tool { ok: false, .. }
                | TimelineEventKind::DiskChange { .. } => {
                    el().size(3.0, 12.0).radius(1.5).fill(dot_col)
                }
                TimelineEventKind::Tool { ok: true, .. } if has_snapshot => {
                    el().size(3.0, 12.0).radius(1.5).fill(dot_col)
                }
                TimelineEventKind::Tool { ok: true, .. } => {
                    el().size(2.5, 7.0).radius(1.25).fill(dot_col.alpha(0.72))
                }
            }
            .a11y_hidden();
            if is_sel {
                mark = mark.border(1.0, p.text);
            } else if ev.source_label.is_some() {
                mark = mark.border(1.0, p.accent.alpha(0.65));
            }
            group = group.child(
                el().key(format!("timeline-dot-{seq}"))
                    .role("button")
                    .label(a11y)
                    .help(format!("#{seq} {lbl}"))
                    .focusable(true)
                    .size(11.0, 18.0)
                    .shrink_by(0.0)
                    .center()
                    .radius(3.0)
                    .cursor(Cursor::Pointer)
                    .fill(if is_sel {
                        p.selection
                    } else {
                        Color::TRANSPARENT
                    })
                    .hover(p.bg_hover)
                    .on_press(move |s: &mut AppState| {
                        s.timeline_ui.replaying = false;
                        s.open_timeline_snapshot(&tid_click, seq);
                    })
                    .on_secondary_press(move |s: &mut AppState, press, _| {
                        s.timeline_ui.selected_seq = Some(seq);
                        s.context_menu = Some(timeline_dot_context_menu(
                            tid_menu.clone(),
                            seq,
                            has_snapshot,
                            press.x,
                            press.y,
                        ));
                    })
                    .child(mark),
            );
        }
        track = track.child(group);
    }

    let mk_divider = || {
        el().w(1.0)
            .h(14.0)
            .mx(4.0)
            .shrink_by(0.0)
            .fill(p.border)
            .a11y_hidden()
    };

    let mut bar = row()
        .key("timeline-strip")
        .w_full()
        .h(32.0)
        .pl(6.0)
        .pr(8.0)
        .center_y()
        .gap(4.0)
        .fill(p.bg)
        .border_sides([1.0, 0.0, 0.0, 0.0], p.border.alpha(0.55))
        .child(prev_btn)
        .child(play_btn)
        .child(next_btn)
        .child(mk_divider())
        .child(track);

    if !events.is_empty() {
        bar = bar.child(mk_divider());
    }
    if let Some(ev) = selected_ev {
        bar = bar.child(
            row()
                .min_w(0.0)
                .max_w(210.0)
                .center_y()
                .gap(4.0)
                .child(
                    text(format!("#{}", ev.seq))
                        .font(TextStyle::new(11.0, 400.0).mono())
                        .color(p.text_dim.alpha(0.60))
                        .shrink_by(0.0),
                )
                .child(
                    text(format_event_label(ev))
                        .font(TextStyle::new(11.0, 400.0).mono())
                        .color(p.text_dim)
                        .min_w(0.0)
                        .truncate(),
                ),
        );
    }
    if !events.is_empty() {
        let edit_count = events
            .iter()
            .filter(|e| e.snapshot_content.is_some())
            .count();
        let counts_label = if edit_count > 0 {
            format!("{edit_count} ed")
        } else {
            format!("{}", events.len())
        };
        bar = bar.child(
            text(counts_label)
                .font(TextStyle::new(10.5, 400.0).mono())
                .color(p.text_dim.alpha(0.65))
                .shrink_by(0.0),
        );
    }
    if mod_count > 0 {
        let active_review =
            state.right_pane == RightPane::Review && state.review_ui.snapshot_view.is_none();
        bar = bar.child(
            el().key("timeline-review-btn")
                .role("button")
                .label(format!("Review {mod_count} modified file(s)"))
                .focusable(true)
                .h(22.0)
                .px(8.0)
                .w_fit()
                .shrink_by(0.0)
                .center()
                .radius(5.0)
                .cursor(Cursor::Pointer)
                .fill(if active_review {
                    p.accent.alpha(0.16)
                } else {
                    p.yellow.alpha(0.12)
                })
                .hover(p.yellow.alpha(0.20))
                .on_press(|s: &mut AppState| s.open_review_for_active_terminal())
                .child(
                    text(format!("Review {mod_count} ↗"))
                        .font(TextStyle::new(11.0, 500.0))
                        .color(if active_review { p.accent } else { p.yellow })
                        .a11y_hidden(),
                ),
        );
    }
    Some(bar)
}

impl AppState {
    pub(crate) fn terminal_project_root(&self, terminal_id: &str) -> Option<std::path::PathBuf> {
        self.terminals
            .tabs
            .iter()
            .find(|t| t.id == terminal_id)
            .and_then(|tab| {
                if self.worldlines.is_candidate_terminal(&tab.id) && !tab.cwd.as_os_str().is_empty()
                {
                    return Some(tab.cwd.clone());
                }
                self.workspace
                    .projects()
                    .iter()
                    .find(|p| p.storage_key == tab.project_key)
                    .map(|p| p.root.clone())
                    .or_else(|| (!tab.cwd.as_os_str().is_empty()).then(|| tab.cwd.clone()))
            })
    }

    pub(crate) fn ancestor_timeline_parents(&self, terminal_id: &str) -> Vec<String> {
        if self.worldlines.is_candidate_terminal(terminal_id) {
            return Vec::new();
        }
        let Some(proj_key) = self
            .terminals
            .tabs
            .iter()
            .find(|t| t.id == terminal_id)
            .map(|t| t.project_key.clone())
        else {
            return Vec::new();
        };
        let mut ancestors = Vec::new();
        let mut visited = std::collections::HashSet::new();
        visited.insert(terminal_id.to_string());
        let mut cur = terminal_id.to_string();
        while let Some(parent_tid) = self.session_parent_terminal_id(&cur, &proj_key) {
            if !visited.insert(parent_tid.clone()) {
                break;
            }
            let is_open_same_project_non_candidate = self.terminals.tabs.iter().any(|t| {
                t.id == parent_tid
                    && t.project_key == proj_key
                    && !self.worldlines.is_candidate_terminal(&t.id)
            });
            if is_open_same_project_non_candidate {
                ancestors.push(parent_tid.clone());
            }
            cur = parent_tid;
        }
        ancestors
    }

    pub(crate) fn record_delegated_timeline_edit(
        &mut self,
        child_tid: &str,
        source_label: &str,
        project_root: &std::path::Path,
        tool_name: &str,
        raw_path: &str,
    ) {
        for parent_tid in self.ancestor_timeline_parents(child_tid) {
            self.timeline.record_delegated_file_change(
                &parent_tid,
                source_label,
                project_root,
                tool_name,
                raw_path,
            );
        }
    }

    pub(crate) fn record_settled_subagent_timeline_edits(
        &mut self,
        parent_tid: &str,
        res: &selt_shared::subagent_wire::SubagentResultFile,
    ) -> bool {
        if res.touched.is_empty() {
            return false;
        }
        let Some(root) = self.terminal_project_root(parent_tid) else {
            return false;
        };
        let mut targets = vec![parent_tid.to_string()];
        targets.extend(self.ancestor_timeline_parents(parent_tid));
        let mut recorded = false;
        for target_tid in &targets {
            for touched_path in &res.touched {
                recorded |= self.timeline.record_delegated_file_change(
                    target_tid,
                    &res.run_id,
                    &root,
                    "edit",
                    touched_path,
                );
            }
        }
        recorded
    }

    pub(crate) fn open_timeline_snapshot(&mut self, terminal_id: &str, seq: u64) {
        self.timeline_ui.selected_seq = Some(seq);
        let Some(ev) = self.timeline.event_by_seq(terminal_id, seq).cloned() else {
            return;
        };
        let rel_path = match &ev.kind {
            TimelineEventKind::Tool { rel_path, .. } => rel_path.clone(),
            TimelineEventKind::DiskChange { rel_path } => Some(rel_path.clone()),
            _ => None,
        };
        let label = format_event_label(&ev);
        if let Some(content) = ev.snapshot_content {
            self.set_right_pane(RightPane::Review);
            self.review_ui.terminal_id = Some(terminal_id.to_string());
            self.review_ui.snapshot_scroll_y = 0.0;
            self.review_ui.snapshot_scroll_x = 0.0;
            self.review_ui.snapshot_view = Some(SnapshotPreview::new(
                terminal_id.to_string(),
                seq,
                rel_path,
                label,
                content,
                ev.state_id,
            ));
            self.terminal_fullscreen = false;
            self.active_pane = ActivePane::Editor;
        } else {
            if self.review_ui.snapshot_view.is_some() {
                self.review_ui.snapshot_view = None;
                self.review_ui.snapshot_scroll_y = 0.0;
                self.review_ui.snapshot_scroll_x = 0.0;
                if self.right_pane == RightPane::Review {
                    self.close_right_pane_completely();
                }
            }
        }
    }

    pub(crate) fn open_snapshot_in_editor_tab(&mut self, terminal_id: &str, seq: u64) {
        let Some(ev) = self.timeline.event_by_seq(terminal_id, seq).cloned() else {
            return;
        };
        let Some(content) = ev.snapshot_content else {
            self.push_toast(
                crate::notifications::ToastTone::Warning,
                format!("Timeline #{seq} has no file snapshot"),
            );
            return;
        };
        let rel_path = match &ev.kind {
            TimelineEventKind::Tool { rel_path, .. } => rel_path.clone(),
            TimelineEventKind::DiskChange { rel_path } => Some(rel_path.clone()),
            _ => None,
        }
        .unwrap_or_else(|| format!("moment-{seq}.txt"));
        let base_name = rel_path.rsplit('/').next().unwrap_or(&rel_path);
        let key = format!("snapshot://{terminal_id}/{seq}/{rel_path}");
        let title = format!("{base_name} @ #{seq} (RO)");
        self.editor
            .open_readonly_snapshot(&key, title, &content, &rel_path);
        self.close_review_pane();
        self.set_right_pane(RightPane::Editor);
        self.terminal_fullscreen = false;
        self.active_pane = ActivePane::Editor;
    }

    pub(crate) fn restore_timeline_moment(&mut self, terminal_id: &str, seq: u64) {
        let scope = self.timeline.scope_for_terminal(terminal_id);
        let Some(root) = self.review_root_for_scope(&scope) else {
            return;
        };
        let prev_snapshot = self
            .timeline
            .event_by_seq(terminal_id, seq)
            .and_then(|ev| match &ev.kind {
                TimelineEventKind::Tool { rel_path, .. } => rel_path.clone(),
                TimelineEventKind::DiskChange { rel_path } => Some(rel_path.clone()),
                _ => None,
            })
            .and_then(|rel| {
                selt_runtime::workspace::WorkspaceManager::read_text_file(&root, &rel)
                    .ok()
                    .map(|content| (rel, content))
            });
        let lease = match self.leases.acquire(&root, "timeline-restore") {
            Ok(l) => l,
            Err(err) => {
                self.push_toast(crate::notifications::ToastTone::Error, err.to_string());
                return;
            }
        };
        let res = self
            .timeline
            .restore_event_snapshot(terminal_id, &root, seq);
        self.leases.release(&lease);
        match res {
            Ok((rel_path, content)) => {
                if let Some((prev_rel, prev_content)) = prev_snapshot
                    && prev_rel == rel_path
                {
                    let baseline = self
                        .timeline
                        .modified_files(terminal_id)
                        .into_iter()
                        .find(|f| f.rel_path == prev_rel)
                        .and_then(|f| f.baseline.clone());
                    self.review_ui.undo_revert = Some(crate::review_panel::UndoRevertBanner {
                        scope: self.timeline.scope_for_terminal(terminal_id),
                        rel_path: prev_rel,
                        content: prev_content,
                        baseline,
                    });
                }
                self.sync_primary_editor_after_disk_write(&root, &rel_path, Some(&content));
                self.refresh_tree_if_primary_root(&root);
                self.refresh_review_hunks();
                self.push_success_toast(format!("Restored {rel_path} to timeline #{seq}"));
            }
            Err(err) => self.push_toast(
                crate::notifications::ToastTone::Error,
                format!("Restore failed: {err}"),
            ),
        }
    }

    pub(crate) fn fork_worldline_at_timeline_dot(&mut self, terminal_id: &str, seq: u64) {
        self.timeline_ui.selected_seq = Some(seq);

        // Reconstruct file contents at timeline `#seq` from baselines + snapshots up to `#seq`.
        let mut moment_files: std::collections::BTreeMap<String, Option<String>> =
            std::collections::BTreeMap::new();
        for f in self.timeline.modified_files(terminal_id) {
            moment_files.insert(f.rel_path.clone(), f.baseline.clone());
        }
        for ev in self.timeline.events_for(terminal_id) {
            if ev.seq > seq {
                break;
            }
            let rel = match &ev.kind {
                TimelineEventKind::Tool { rel_path, .. } => rel_path.as_deref(),
                TimelineEventKind::DiskChange { rel_path } => Some(rel_path.as_str()),
                _ => None,
            };
            if let (Some(rel), Some(snap)) = (rel, &ev.snapshot_content) {
                moment_files.insert(rel.to_string(), Some(snap.clone()));
            }
        }

        self.fork_worldline_for_active_project_through(Some(seq), moment_files);
    }

    pub(crate) fn step_timeline_selection(&mut self, delta: isize) -> bool {
        let Some(tid) = self.terminals.active_tab().map(|t| t.id.clone()) else {
            return false;
        };
        let seqs: Vec<u64> = self
            .timeline
            .events_for(&tid)
            .into_iter()
            .map(|e| e.seq)
            .collect();
        if seqs.is_empty() {
            return false;
        }
        let cur_idx = self
            .timeline_ui
            .selected_seq
            .and_then(|s| seqs.iter().position(|x| *x == s))
            .unwrap_or(seqs.len() - 1);
        let Some(next_idx) = step_timeline_index(seqs.len(), cur_idx, delta) else {
            return false;
        };
        self.open_timeline_snapshot(&tid, seqs[next_idx]);
        true
    }

    pub(crate) fn jump_timeline_selection(&mut self, to_end: bool) -> bool {
        let Some(tid) = self.terminals.active_tab().map(|t| t.id.clone()) else {
            return false;
        };
        let seqs: Vec<u64> = self
            .timeline
            .events_for(&tid)
            .into_iter()
            .map(|e| e.seq)
            .collect();
        let target = if to_end {
            seqs.last().copied()
        } else {
            seqs.first().copied()
        };
        let Some(seq) = target else {
            return false;
        };
        self.open_timeline_snapshot(&tid, seq);
        true
    }

    pub(crate) fn toggle_timeline_replay(&mut self) {
        if self.timeline_ui.replaying {
            self.timeline_ui.replaying = false;
            self.timeline_ui.last_replay_step = None;
            return;
        }
        let Some(tid) = self.terminals.active_tab().map(|t| t.id.clone()) else {
            return;
        };
        if self.timeline.events_for(&tid).is_empty() {
            return;
        }
        self.timeline_ui.replaying = true;
        self.timeline_ui.replay_cursor = 0;
        self.timeline_ui.last_replay_step = None;
        self.step_timeline_replay();
    }

    pub(crate) fn step_timeline_replay(&mut self) -> bool {
        if !self.timeline_ui.replaying {
            return false;
        }
        if let Some(prev) = self.timeline_ui.last_replay_step
            && prev.elapsed() < Duration::from_millis(REPLAY_INTERVAL_MS)
        {
            return false;
        }
        let Some(tid) = self.terminals.active_tab().map(|t| t.id.clone()) else {
            self.timeline_ui.replaying = false;
            return true;
        };
        let seqs: Vec<u64> = self
            .timeline
            .events_for(&tid)
            .into_iter()
            .map(|e| e.seq)
            .collect();
        if self.timeline_ui.replay_cursor >= seqs.len() {
            self.timeline_ui.replaying = false;
            self.timeline_ui.last_replay_step = None;
            return true;
        }
        let seq = seqs[self.timeline_ui.replay_cursor];
        self.timeline_ui.replay_cursor += 1;
        self.timeline_ui.last_replay_step = Some(Instant::now());
        self.open_timeline_snapshot(&tid, seq);
        true
    }
}
