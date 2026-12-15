//! Compact Session Timeline strip rendered beneath the active agent terminal
//! (`v0.1.80:src/timeline.ts`).

use std::time::Instant;

use rune::tok::{TextStyle, radius, space, type_};
use rune::{Color, El, el, row, spacer, text};
use selt_runtime::timeline::{TimelineEvent, TimelineEventKind};

use crate::app::AppState;
use crate::theme::SeltPalette;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct SnapshotPreview {
    pub(crate) terminal_id: String,
    pub(crate) seq: u64,
    pub(crate) rel_path: Option<String>,
    pub(crate) label: String,
    pub(crate) content: String,
}

#[derive(Default)]
pub(crate) struct TimelineUiState {
    pub(crate) selected_seq: Option<u64>,
    pub(crate) replaying: bool,
    pub(crate) replay_cursor: usize,
    pub(crate) last_replay_step: Option<Instant>,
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
        .center()
        .radius(radius::SM)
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
        .h(28.0)
        .px(space::S2)
        .center_y()
        .gap(8.0)
        .fill(p.bg_panel)
        .border(1.0, p.border)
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
    bar = bar.child(
        text(format!("{}", events.len()))
            .font(mono)
            .color(p.text_dim),
    );
    if mod_count > 0 {
        let active_review = state.review_ui.open && state.review_ui.snapshot_view.is_none();
        bar = bar.child(spacer().w(2.0)).child(
            el().key("timeline-review-btn")
                .role("button")
                .label(format!("Review {mod_count} modified file(s)"))
                .focusable(true)
                .h(20.0)
                .px(space::S2)
                .center()
                .radius(radius::SM)
                .fill(if active_review { p.accent } else { p.bg_raised })
                .border(1.0, if active_review { p.accent } else { p.border })
                .hover(p.bg_hover)
                .on_press(|s: &mut AppState| s.open_review_for_active_terminal())
                .child(
                    text(format!("Review ({mod_count})"))
                        .font(type_::LABEL)
                        .color(if active_review { p.on_accent } else { p.accent })
                        .a11y_hidden(),
                ),
        );
    }
    Some(bar)
}
