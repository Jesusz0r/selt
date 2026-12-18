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
    match &ev.kind {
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

pub(crate) fn timeline_strip(state: &AppState, p: SeltPalette) -> Option<El> {
    let tid = state.terminals.active_tab()?.id.clone();
    let events = state.timeline.events_for(&tid);
    let mod_count = state.timeline.modified_count(&tid);
    if events.is_empty() && mod_count == 0 {
        return None;
    }

    let mono = TextStyle::new(11.0, 500.0).mono();
    let selected_seq = state
        .timeline_ui
        .selected_seq
        .filter(|s| events.iter().any(|e| e.seq == *s))
        .or_else(|| events.last().map(|e| e.seq));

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
        .focusable(true)
        .size(20.0, 20.0)
        .shrink_by(0.0)
        .center()
        .radius(6.0)
        .cursor(Cursor::Pointer)
        .fill(if state.timeline_ui.replaying {
            p.bg_raised
        } else {
            Color::TRANSPARENT
        })
        .hover(p.bg_hover)
        .on_press(|s: &mut AppState| s.toggle_timeline_replay())
        .child(
            text(play_glyph)
                .font(TextStyle::new(10.5, 600.0).mono())
                .color(if state.timeline_ui.replaying {
                    p.accent
                } else {
                    p.text_dim
                })
                .a11y_hidden(),
        );

    let mut dots = row().center_y().gap(5.0);
    for ev in &events {
        let seq = ev.seq;
        let is_sel = selected_seq == Some(seq);
        let tid_click = tid.clone();
        let tid_menu = tid.clone();
        let has_snapshot = ev.snapshot_content.is_some();
        let dot_col = dot_color(&ev.kind, p);
        let a11y = format!("Timeline #{seq}: {}", format_event_label(ev));
        dots = dots.child(
            el().key(format!("timeline-dot-{seq}"))
                .role("button")
                .label(a11y)
                .focusable(true)
                .size(12.0, 12.0)
                .center()
                .radius(6.0)
                .border(
                    if is_sel { 1.5 } else { 0.0 },
                    if is_sel { p.text } else { Color::TRANSPARENT },
                )
                .hover(p.bg_hover)
                .on_press(move |s: &mut AppState| s.open_timeline_snapshot(&tid_click, seq))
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
                .child(el().size(6.0, 6.0).radius(3.0).fill(dot_col).a11y_hidden()),
        );
    }

    let dots_scroll = row()
        .grow(1.0)
        .min_w(0.0)
        .h_full()
        .center_y()
        .scroll_x()
        .scroll_x_wheel(true)
        .child(dots);

    let summary = selected_seq
        .and_then(|s| events.iter().find(|e| e.seq == s))
        .map(|ev| format_event_label(ev))
        .unwrap_or_default();

    let mut bar = row()
        .key("timeline-strip")
        .w_full()
        .h(32.0)
        .px(10.0)
        .center_y()
        .gap(8.0)
        .fill(p.bg_panel)
        .border_sides([1.0, 0.0, 0.0, 0.0], p.border)
        .child(play_btn)
        .child(dots_scroll);

    if !summary.is_empty() {
        bar = bar.child(
            text(summary)
                .font(mono)
                .color(p.text_dim)
                .truncate()
                .max_w(180.0),
        );
    }
    let edit_count = events
        .iter()
        .filter(|e| e.snapshot_content.is_some())
        .count();
    let counts_label = if edit_count > 0 {
        format!("{} · {edit_count} ed", events.len())
    } else {
        format!("{}", events.len())
    };
    bar = bar.child(
        text(counts_label)
            .font(mono)
            .color(p.text_dim)
            .shrink_by(0.0),
    );
    if mod_count > 0 {
        let active_review =
            state.right_pane == RightPane::Review && state.review_ui.snapshot_view.is_none();
        bar = bar.child(
            el().key("timeline-review-btn")
                .role("button")
                .label(format!("Review {mod_count} modified file(s)"))
                .focusable(true)
                .h(22.0)
                .px(9.0)
                .w_fit()
                .shrink_by(0.0)
                .center()
                .radius(6.0)
                .cursor(Cursor::Pointer)
                .fill(if active_review { p.accent } else { p.bg_raised })
                .border(1.0, if active_review { p.accent } else { p.border })
                .hover(if active_review {
                    p.accent.alpha(0.86)
                } else {
                    p.bg_hover
                })
                .on_press(|s: &mut AppState| s.open_review_for_active_terminal())
                .child(
                    text(format!("Review ({mod_count})"))
                        .font(TextStyle::new(
                            11.5,
                            if active_review { 600.0 } else { 500.0 },
                        ))
                        .color(if active_review { p.on_accent } else { p.text })
                        .a11y_hidden(),
                ),
        );
    }
    Some(bar)
}

impl AppState {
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
            self.status_message = Some(format!("Timeline #{seq}: {label}"));
        }
    }

    pub(crate) fn open_snapshot_in_editor_tab(&mut self, terminal_id: &str, seq: u64) {
        let Some(ev) = self.timeline.event_by_seq(terminal_id, seq).cloned() else {
            return;
        };
        let Some(content) = ev.snapshot_content else {
            self.status_message = Some(format!("Timeline #{seq} has no file snapshot"));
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
        self.status_message = Some(format!("Opened read-only snapshot #{seq} for {rel_path}"));
    }

    pub(crate) fn restore_timeline_moment(&mut self, terminal_id: &str, seq: u64) {
        let Some(root) = self.active_root() else {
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
                self.status_message = Some(err.to_string());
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
                        terminal_id: terminal_id.to_string(),
                        rel_path: prev_rel,
                        content: prev_content,
                        baseline,
                    });
                }
                self.editor.apply_disk_change(&rel_path, &content);
                self.refresh_tree();
                self.refresh_review_hunks();
                let msg = format!("Restored {rel_path} to timeline #{seq}");
                self.push_success_toast(msg.clone());
                self.status_message = Some(msg);
            }
            Err(err) => self.status_message = Some(format!("Restore failed: {err}")),
        }
    }

    pub(crate) fn fork_worldline_at_timeline_dot(&mut self, terminal_id: &str, seq: u64) {
        self.timeline_ui.selected_seq = Some(seq);
        let state_tag = self
            .timeline
            .event_by_seq(terminal_id, seq)
            .and_then(|e| e.state_id.as_deref())
            .map(|s| format!(" (#{})", &s[..s.len().min(8)]))
            .unwrap_or_default();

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

        let prev_ids: std::collections::HashSet<String> = self
            .worldlines
            .comparisons()
            .into_iter()
            .map(|c| c.id.clone())
            .collect();
        self.fork_worldline_for_active_project_through(Some(seq));

        if !moment_files.is_empty()
            && let Some(new_cmp) = self
                .worldlines
                .comparisons()
                .into_iter()
                .find(|c| !prev_ids.contains(&c.id))
                .cloned()
        {
            for cand_root in [&new_cmp.candidate_a.root, &new_cmp.candidate_b.root] {
                for (rel, content) in &moment_files {
                    let target = cand_root.join(rel);
                    match content {
                        Some(text) => {
                            if let Some(parent) = target.parent() {
                                let _ = std::fs::create_dir_all(parent);
                            }
                            let _ = std::fs::write(&target, text);
                        }
                        None => {
                            let _ = std::fs::remove_file(&target);
                        }
                    }
                }
            }
            let _ = self.worldlines.refresh_comparison(&new_cmp.id);
        }

        if let Some(msg) = self.status_message.as_mut()
            && msg.starts_with("Forked worldline")
        {
            msg.push_str(&format!(" from timeline #{seq}{state_tag}"));
        }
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
