//! Diff hunk cards (Unified & Side-by-Side) and Timeline Snapshot pane renderer.

use rune::tok::{TextStyle, radius, space, type_};
use rune::{Color, El, ScrollSpec, col, el, row, spacer, text};
use selt_shared::review_hunk::{ReviewHunkView, split_review_lines};

use crate::app::AppState;
use crate::review_panel::action_pill;
use crate::theme::SeltPalette;
use crate::timeline_bar::SnapshotPreview;

const CONTEXT_LINES: usize = 2;
const MAX_SNAPSHOT_RENDER_LINES: usize = 10_000;

pub(crate) fn render_review_hunks(
    hunks: &[ReviewHunkView],
    baseline: &str,
    current: &str,
    side_by_side: bool,
    active_idx: usize,
    mono: TextStyle,
    p: SeltPalette,
) -> Vec<El> {
    let base_lines = split_review_lines(baseline);
    let cur_lines = split_review_lines(current);
    hunks
        .iter()
        .enumerate()
        .map(|(idx, h)| {
            render_hunk_card(
                idx,
                h,
                &base_lines,
                &cur_lines,
                side_by_side,
                idx == active_idx,
                mono,
                p,
            )
        })
        .collect()
}

#[allow(clippy::too_many_arguments)]
fn render_hunk_card(
    idx: usize,
    h: &ReviewHunkView,
    base_lines: &[&str],
    cur_lines: &[&str],
    side_by_side: bool,
    is_active: bool,
    mono: TextStyle,
    p: SeltPalette,
) -> El {
    let spec_acc = h.spec.clone();
    let spec_rev = h.spec.clone();
    let range = format!(
        "@@ -{},{} +{},{} @@",
        h.spec.original_start_line_number,
        h.original_lines.len(),
        h.spec.modified_start_line_number,
        h.modified_lines.len()
    );
    let card = col()
        .key(format!("review-hunk-{idx}"))
        .w_full()
        .radius(radius::MD)
        .fill(p.bg_panel)
        .border(
            1.0,
            if is_active {
                p.accent.alpha(0.55)
            } else {
                p.border
            },
        )
        .child(
            row()
                .w_full()
                .h(32.0)
                .px(space::S2)
                .center_y()
                .gap(6.0)
                .fill(p.bg_raised)
                .on_press(move |s: &mut AppState| s.select_review_hunk(idx))
                .child(
                    text(range)
                        .font(mono)
                        .color(if is_active { p.accent } else { p.text_dim })
                        .grow(1.0)
                        .min_w(0.0)
                        .truncate(),
                )
                .child(action_pill(
                    format!("review-hunk-accept-{idx}"),
                    "Accept hunk",
                    p.green,
                    p.bg_panel,
                    p,
                    move |s| s.review_accept_hunk(spec_acc.clone()),
                ))
                .child(action_pill(
                    format!("review-hunk-revert-{idx}"),
                    "Revert hunk",
                    p.red,
                    p.bg_panel,
                    p,
                    move |s| s.review_revert_hunk(spec_rev.clone()),
                )),
        )
        .child(el().w_full().h(1.0).fill(p.border));

    let body = if side_by_side {
        render_side_by_side_body(idx, h, base_lines, cur_lines, mono, p)
    } else {
        render_unified_body(h, base_lines, cur_lines, mono, p)
    };
    card.child(body)
}

type LinePairs = Vec<(usize, usize)>;

fn context_ranges(h: &ReviewHunkView, base_len: usize, cur_len: usize) -> (LinePairs, LinePairs) {
    let orig_start0 = if h.spec.original_end_line_number == 0 {
        h.spec.original_start_line_number
    } else {
        h.spec.original_start_line_number.saturating_sub(1)
    };
    let cur_start0 = if h.spec.modified_end_line_number == 0 {
        h.spec.modified_start_line_number
    } else {
        h.spec.modified_start_line_number.saturating_sub(1)
    };
    let before_count = orig_start0.min(cur_start0).min(CONTEXT_LINES);
    let before = (0..before_count)
        .map(|k| {
            (
                orig_start0 - before_count + k,
                cur_start0 - before_count + k,
            )
        })
        .collect();

    let orig_after0 = orig_start0 + h.original_lines.len();
    let cur_after0 = cur_start0 + h.modified_lines.len();
    let after_count = base_len
        .saturating_sub(orig_after0)
        .min(cur_len.saturating_sub(cur_after0))
        .min(CONTEXT_LINES);
    let after = (0..after_count)
        .map(|k| (orig_after0 + k, cur_after0 + k))
        .collect();
    (before, after)
}

fn render_unified_body(
    h: &ReviewHunkView,
    base_lines: &[&str],
    cur_lines: &[&str],
    mono: TextStyle,
    p: SeltPalette,
) -> El {
    let (before, after) = context_ranges(h, base_lines.len(), cur_lines.len());
    let mut lines_col = col().w_full().padding(space::S2).gap(2.0);
    for (bo, bm) in before {
        let line = base_lines.get(bo).copied().unwrap_or("");
        lines_col = lines_col.child(unified_line(
            Some(bo + 1),
            Some(bm + 1),
            " ",
            line,
            p.text_dim,
            mono,
            p,
        ));
    }
    let orig_base_ln = h.spec.original_start_line_number.max(1);
    for (i, line) in h.original_lines.iter().enumerate() {
        lines_col = lines_col.child(unified_line(
            Some(orig_base_ln + i),
            None,
            "-",
            line,
            p.red,
            mono,
            p,
        ));
    }
    let mod_base_ln = h.spec.modified_start_line_number.max(1);
    for (i, line) in h.modified_lines.iter().enumerate() {
        lines_col = lines_col.child(unified_line(
            None,
            Some(mod_base_ln + i),
            "+",
            line,
            p.green,
            mono,
            p,
        ));
    }
    for (bo, bm) in after {
        let line = base_lines.get(bo).copied().unwrap_or("");
        lines_col = lines_col.child(unified_line(
            Some(bo + 1),
            Some(bm + 1),
            " ",
            line,
            p.text_dim,
            mono,
            p,
        ));
    }
    lines_col
}

fn unified_line(
    old_ln: Option<usize>,
    new_ln: Option<usize>,
    prefix: &str,
    content: &str,
    tint: Color,
    mono: TextStyle,
    p: SeltPalette,
) -> El {
    let old_s = old_ln
        .map(|n| format!("{n:>4}"))
        .unwrap_or_else(|| "    ".into());
    let new_s = new_ln
        .map(|n| format!("{n:>4}"))
        .unwrap_or_else(|| "    ".into());
    row()
        .w_full()
        .gap(6.0)
        .child(text(old_s).font(mono).color(p.text_dim))
        .child(text(new_s).font(mono).color(p.text_dim))
        .child(text(format!("{prefix} {content}")).font(mono).color(tint))
}

fn render_side_by_side_body(
    idx: usize,
    h: &ReviewHunkView,
    base_lines: &[&str],
    cur_lines: &[&str],
    mono: TextStyle,
    p: SeltPalette,
) -> El {
    let (before, after) = context_ranges(h, base_lines.len(), cur_lines.len());
    let mut left_col = col().grow(1.0).min_w(0.0).gap(2.0);
    let mut right_col = col().grow(1.0).min_w(0.0).gap(2.0);

    for (bo, bm) in before {
        let l = base_lines.get(bo).copied().unwrap_or("");
        let r = cur_lines.get(bm).copied().unwrap_or("");
        left_col = left_col.child(split_cell(Some(bo + 1), " ", l, p.text_dim, mono, p));
        right_col = right_col.child(split_cell(Some(bm + 1), " ", r, p.text_dim, mono, p));
    }

    let orig_base_ln = h.spec.original_start_line_number.max(1);
    let mod_base_ln = h.spec.modified_start_line_number.max(1);
    let paired = h.original_lines.len().max(h.modified_lines.len());
    for i in 0..paired {
        match h.original_lines.get(i) {
            Some(line) => {
                left_col = left_col.child(split_cell(
                    Some(orig_base_ln + i),
                    "-",
                    line,
                    p.red,
                    mono,
                    p,
                ));
            }
            None => {
                left_col = left_col.child(split_cell(None, " ", "", p.text_dim, mono, p));
            }
        }
        match h.modified_lines.get(i) {
            Some(line) => {
                right_col = right_col.child(split_cell(
                    Some(mod_base_ln + i),
                    "+",
                    line,
                    p.green,
                    mono,
                    p,
                ));
            }
            None => {
                right_col = right_col.child(split_cell(None, " ", "", p.text_dim, mono, p));
            }
        }
    }

    for (bo, bm) in after {
        let l = base_lines.get(bo).copied().unwrap_or("");
        let r = cur_lines.get(bm).copied().unwrap_or("");
        left_col = left_col.child(split_cell(Some(bo + 1), " ", l, p.text_dim, mono, p));
        right_col = right_col.child(split_cell(Some(bm + 1), " ", r, p.text_dim, mono, p));
    }

    row()
        .key(format!("review-hunk-split-{idx}"))
        .w_full()
        .padding(space::S2)
        .gap(8.0)
        .child(left_col)
        .child(el().w(1.0).h_full().fill(p.border))
        .child(right_col)
}

fn split_cell(
    ln: Option<usize>,
    prefix: &str,
    content: &str,
    tint: Color,
    mono: TextStyle,
    p: SeltPalette,
) -> El {
    let ln_s = ln
        .map(|n| format!("{n:>4}"))
        .unwrap_or_else(|| "    ".into());
    row()
        .w_full()
        .min_w(0.0)
        .gap(6.0)
        .child(text(ln_s).font(mono).color(p.text_dim))
        .child(
            text(format!("{prefix} {content}"))
                .font(mono)
                .color(tint)
                .truncate(),
        )
}

pub(crate) fn render_snapshot_pane(snap: &SnapshotPreview, mono: TextStyle, p: SeltPalette) -> El {
    let tid_ed = snap.terminal_id.clone();
    let tid_restore = snap.terminal_id.clone();
    let tid_fork = snap.terminal_id.clone();
    let seq = snap.seq;

    let mut header = row()
        .key("snapshot-header")
        .w_full()
        .h(38.0)
        .px(space::S2)
        .center_y()
        .gap(6.0)
        .fill(p.bg_panel)
        .child(action_pill(
            "snapshot-close",
            "← Close",
            p.text_dim,
            Color::TRANSPARENT,
            p,
            |s| s.close_review_pane(),
        ))
        .child(
            text(format!("Snapshot #{} · {}", snap.seq, snap.label))
                .font(TextStyle::new(11.5, 600.0).mono())
                .color(p.text)
                .grow(1.0)
                .min_w(0.0)
                .truncate(),
        );

    if let Some(sid) = &snap.state_id {
        let short = &sid[..sid.len().min(8)];
        header = header.child(
            text(format!("#{short}"))
                .font(TextStyle::new(10.5, 500.0).mono())
                .color(p.text_dim)
                .shrink_by(0.0),
        );
    }

    let mut actions_bar = row()
        .key("snapshot-actions-bar")
        .w_full()
        .h(34.0)
        .px(space::S2)
        .center_y()
        .gap(6.0)
        .fill(p.bg_panel)
        .child(spacer())
        .child(action_pill(
            "snapshot-open-editor",
            "Open in Editor",
            p.text,
            p.bg_raised,
            p,
            move |s| s.open_snapshot_in_editor_tab(&tid_ed, seq),
        ))
        .child(action_pill(
            "snapshot-restore-moment",
            "Restore",
            p.yellow,
            p.bg_raised,
            p,
            move |s| s.restore_timeline_moment(&tid_restore, seq),
        ))
        .child(action_pill(
            "snapshot-fork-moment",
            "Fork",
            p.purple,
            p.bg_raised,
            p,
            move |s| s.fork_worldline_at_timeline_dot(&tid_fork, seq),
        ));

    if let Some(rel) = snap.rel_path.clone() {
        actions_bar = actions_bar.child(action_pill(
            "snapshot-open-current",
            "Open Current",
            p.accent,
            p.bg_raised,
            p,
            move |s| {
                s.close_review_pane();
                s.open_file(&rel, false);
            },
        ));
    }

    let mut lines_col = col()
        .w_full()
        .grow(1.0)
        .min_h(0.0)
        .padding(space::S3)
        .gap(2.0)
        .scroll(ScrollSpec::default());
    let total_lines = snap.content.lines().count();
    for (idx, line) in snap
        .content
        .lines()
        .take(MAX_SNAPSHOT_RENDER_LINES)
        .enumerate()
    {
        lines_col = lines_col.child(
            row()
                .w_full()
                .gap(10.0)
                .child(text(format!("{:>4}", idx + 1)).font(mono).color(p.text_dim))
                .child(text(line.to_string()).font(mono).color(p.text)),
        );
    }
    if total_lines > MAX_SNAPSHOT_RENDER_LINES {
        lines_col = lines_col.child(
            text(format!(
                "… truncated ({} more lines). Use \"Open in Editor\" to view full file.",
                total_lines - MAX_SNAPSHOT_RENDER_LINES
            ))
            .font(type_::LABEL)
            .color(p.text_dim),
        );
    }

    col()
        .key("snapshot-pane")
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
        .child(lines_col)
}
