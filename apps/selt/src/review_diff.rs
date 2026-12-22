//! Diff hunk cards (Unified & Side-by-Side) and Timeline Snapshot pane renderer.

use rune::tok::{TextStyle, radius, space};
use rune::{Color, El, Tx, col, el, row, spacer, text};
use selt_shared::review_hunk::{ReviewHunkView, split_review_lines};

use crate::app::AppState;
use crate::review_panel::{ButtonStyle, action_pill, panel_close_btn};
use crate::theme::SeltPalette;
use crate::timeline_bar::SnapshotPreview;

const CONTEXT_LINES: usize = 2;
const SNAPSHOT_LINE_HEIGHT: f32 = 17.0;
const SNAPSHOT_LINE_GAP: f32 = 2.0;
const SNAPSHOT_ROW_PITCH: f32 = SNAPSHOT_LINE_HEIGHT + SNAPSHOT_LINE_GAP;
const SNAPSHOT_OVERSCAN_LINES: usize = 12;

#[allow(clippy::too_many_arguments)]
pub(crate) fn render_review_hunks(
    hunks: &[ReviewHunkView],
    baseline: &str,
    current: &str,
    side_by_side: bool,
    active_idx: usize,
    compact: bool,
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
                compact,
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
    compact: bool,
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
        .min_w(0.0)
        .radius(radius::MD)
        .continuous_corners()
        .clip_rounded(radius::MD)
        .fill(p.bg_panel)
        .border(
            1.0,
            if is_active {
                p.accent.alpha(0.45)
            } else {
                p.border.alpha(0.55)
            },
        )
        .child(
            row()
                .w_full()
                .min_w(0.0)
                .min_h(34.0)
                .px(if compact { 10.0 } else { 14.0 })
                .py(5.0)
                .center_y()
                .gap(6.0)
                .flex_wrap()
                .fill(p.bg_raised.alpha(0.7))
                .child(
                    el().key(format!("review-hunk-head-{idx}"))
                        .grow(1.0)
                        .min_w(110.0)
                        .h(24.0)
                        .center_y()
                        .on_press(move |s: &mut AppState| s.select_review_hunk(idx))
                        .child(
                            text(range)
                                .font(mono)
                                .color(if is_active {
                                    p.accent
                                } else {
                                    p.text_dim.alpha(0.65)
                                })
                                .w_full()
                                .min_w(0.0)
                                .truncate(),
                        ),
                )
                .child(
                    row()
                        .max_w_full()
                        .min_w(0.0)
                        .center_y()
                        .gap(6.0)
                        .flex_wrap()
                        .child(action_pill(
                            format!("review-hunk-accept-{idx}"),
                            "Accept hunk",
                            ButtonStyle::Tinted(p.green),
                            p,
                            move |s| s.review_accept_hunk(spec_acc.clone()),
                        ))
                        .child(action_pill(
                            format!("review-hunk-revert-{idx}"),
                            "Revert hunk",
                            ButtonStyle::Tinted(p.red),
                            p,
                            move |s| s.review_revert_hunk(spec_rev.clone()),
                        )),
                ),
        )
        .child(el().w_full().h(1.0).fill(p.border.alpha(0.45)));

    let body = if side_by_side && !compact {
        render_side_by_side_body(idx, h, base_lines, cur_lines, mono, p)
    } else {
        render_unified_body(idx, h, base_lines, cur_lines, mono, p)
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
    idx: usize,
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
    el().key(format!("review-hunk-scroll-{idx}"))
        .w_full()
        .min_w(0.0)
        .scroll_x()
        .child(lines_col)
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
    let wash = match prefix {
        "+" => p.green.alpha(0.08),
        "-" => p.red.alpha(0.08),
        _ => Color::TRANSPARENT,
    };
    row()
        .w_full()
        .px(4.0)
        .gap(6.0)
        .fill(wash)
        .child(
            text(old_s)
                .font(mono)
                .color(p.text_dim.alpha(0.55))
                .shrink_by(0.0),
        )
        .child(
            text(new_s)
                .font(mono)
                .color(p.text_dim.alpha(0.55))
                .shrink_by(0.0),
        )
        .child(
            text(format!("{prefix} {content}"))
                .font(mono)
                .color(tint)
                .shrink_by(0.0),
        )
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
    let mut left_col = col().w_full().gap(2.0);
    let mut right_col = col().w_full().gap(2.0);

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
        .min_w(0.0)
        .padding(space::S2)
        .gap(8.0)
        .child(
            el().key(format!("review-hunk-split-left-{idx}"))
                .grow(1.0)
                .min_w(0.0)
                .scroll_x()
                .child(left_col),
        )
        .child(
            el().key(format!("review-hunk-split-divider-{idx}"))
                .w(1.0)
                .fill(p.border),
        )
        .child(
            el().key(format!("review-hunk-split-right-{idx}"))
                .grow(1.0)
                .min_w(0.0)
                .scroll_x()
                .child(right_col),
        )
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
    let wash = match prefix {
        "+" => p.green.alpha(0.08),
        "-" => p.red.alpha(0.08),
        _ => Color::TRANSPARENT,
    };
    row()
        .w_full()
        .px(4.0)
        .gap(6.0)
        .fill(wash)
        .child(
            text(ln_s)
                .font(mono)
                .color(p.text_dim.alpha(0.55))
                .shrink_by(0.0),
        )
        .child(
            text(format!("{prefix} {content}"))
                .font(mono)
                .color(tint)
                .shrink_by(0.0),
        )
}

pub(crate) fn render_snapshot_pane(
    snap: &SnapshotPreview,
    scroll_x: f32,
    scroll_y: f32,
    viewport_w: f32,
    viewport_h: f32,
    mono: TextStyle,
    p: SeltPalette,
) -> El {
    let tid_ed = snap.terminal_id.clone();
    let tid_restore = snap.terminal_id.clone();
    let tid_fork = snap.terminal_id.clone();
    let seq = snap.seq;

    let mut header = row()
        .key("snapshot-header")
        .w_full()
        .h(42.0)
        .px(16.0)
        .center_y()
        .gap(10.0)
        .fill(p.bg_panel)
        .border_sides([0.0, 0.0, 1.0, 0.0], p.border.alpha(0.55))
        .child(
            text(format!("Snapshot #{} · {}", snap.seq, snap.label))
                .font(TextStyle::new(13.0, 600.0))
                .color(p.text)
                .grow(1.0)
                .min_w(0.0)
                .truncate(),
        );

    if let Some(sid) = &snap.state_id {
        let short = &sid[..sid.len().min(8)];
        header = header.child(
            el().px(6.0)
                .py(2.0)
                .radius(4.0)
                .shrink_by(0.0)
                .fill(p.bg_raised)
                .child(
                    text(format!("#{short}"))
                        .font(TextStyle::new(11.0, 500.0).mono())
                        .color(p.text_dim),
                ),
        );
    }
    header = header.child(panel_close_btn(
        "snapshot-close",
        "Close Snapshot",
        p,
        |s, tx| {
            s.close_review_pane();
            s.focus_terminal_if_visible(tx);
        },
    ));

    let mut actions_bar = row()
        .key("snapshot-actions-bar")
        .w_full()
        .min_w(0.0)
        .min_h(36.0)
        .px(12.0)
        .py(6.0)
        .center_y()
        .gap(6.0)
        .flex_wrap()
        .fill(p.bg)
        .border_sides([0.0, 0.0, 1.0, 0.0], p.border.alpha(0.55))
        .child(spacer())
        .child(action_pill(
            "snapshot-open-editor",
            "Open in Editor",
            ButtonStyle::Secondary,
            p,
            move |s| s.open_snapshot_in_editor_tab(&tid_ed, seq),
        ))
        .child(action_pill(
            "snapshot-restore-moment",
            "Restore",
            ButtonStyle::Secondary,
            p,
            move |s| s.restore_timeline_moment(&tid_restore, seq),
        ))
        .child(action_pill(
            "snapshot-fork-moment",
            "Fork",
            ButtonStyle::Secondary,
            p,
            move |s| s.fork_worldline_at_timeline_dot(&tid_fork, seq),
        ));

    if let Some(rel) = snap.rel_path.clone() {
        actions_bar = actions_bar.child(action_pill(
            "snapshot-open-current",
            "Open Current",
            ButtonStyle::Primary,
            p,
            move |s| {
                s.close_review_pane();
                s.open_file(&rel, false);
            },
        ));
    }

    let total_lines = snap.lines.len();
    let total_height = (total_lines as f32) * SNAPSHOT_ROW_PITCH + space::S3 * 2.0;
    let vp_w = if viewport_w <= 0.0 { 400.0 } else { viewport_w };
    let vp_h = if viewport_h <= 0.0 { 240.0 } else { viewport_h };
    let max_scroll = (total_height - vp_h).max(0.0);
    let clamped_scroll = scroll_y.clamp(0.0, max_scroll);
    let content_w = space::S3 * 2.0 + 48.0 + (snap.max_line_chars as f32) * 7.4;
    let max_scroll_x = (content_w - vp_w).max(0.0);
    let clamped_scroll_x = scroll_x.clamp(0.0, max_scroll_x);
    let start_idx = ((clamped_scroll.saturating_sub_f32(space::S3) / SNAPSHOT_ROW_PITCH).floor()
        as usize)
        .saturating_sub(SNAPSHOT_OVERSCAN_LINES);
    let visible_count =
        ((vp_h / SNAPSHOT_ROW_PITCH).ceil() as usize) + SNAPSHOT_OVERSCAN_LINES * 2 + 1;
    let end_idx = (start_idx + visible_count).min(total_lines);
    let top_offset = space::S3 + (start_idx as f32) * SNAPSHOT_ROW_PITCH - clamped_scroll;

    let mut visible_col = col()
        .px(space::S3)
        .gap(SNAPSHOT_LINE_GAP)
        .absolute(-clamped_scroll_x, top_offset);

    for idx in start_idx..end_idx {
        let line = &snap.lines[idx];
        visible_col = visible_col.child(
            row()
                .key(format!("snapshot-line-{idx}"))
                .h(SNAPSHOT_LINE_HEIGHT)
                .center_y()
                .gap(10.0)
                .child(
                    text(format!("{:>4}", idx + 1))
                        .font(mono)
                        .color(p.text_dim)
                        .shrink_by(0.0),
                )
                .child(text(line.clone()).font(mono).color(p.text).shrink_by(0.0)),
        );
    }

    let mut lines_viewport = el()
        .key("snapshot-lines-viewport")
        .w_full()
        .grow(1.0)
        .min_h(0.0)
        .clip_rounded(0.0)
        .on_layout_tx(|s: &mut AppState, rect: [f32; 4], tx: &mut Tx| {
            let mut changed = false;
            if (s.review_ui.snapshot_viewport_w - rect[2]).abs() >= 2.0 {
                s.review_ui.snapshot_viewport_w = rect[2];
                changed = true;
            }
            if (s.review_ui.snapshot_viewport_h - rect[3]).abs() >= 2.0 {
                s.review_ui.snapshot_viewport_h = rect[3];
                changed = true;
            }
            if !changed {
                tx.live_only();
            }
        })
        .on_wheel(move |s: &mut AppState, ev, _| {
            let mut handled = false;
            if max_scroll > 0.0 && ev.dy.abs() >= 0.01 {
                s.review_ui.snapshot_scroll_y =
                    (s.review_ui.snapshot_scroll_y - ev.dy).clamp(0.0, max_scroll);
                handled = true;
            }
            if max_scroll_x > 0.0 && ev.dx.abs() >= 0.01 {
                s.review_ui.snapshot_scroll_x =
                    (s.review_ui.snapshot_scroll_x - ev.dx).clamp(0.0, max_scroll_x);
                handled = true;
            }
            handled
        })
        .child(visible_col);

    if max_scroll > 0.0 && total_height > 0.0 {
        let thumb_h = ((vp_h / total_height) * vp_h).clamp(24.0, vp_h);
        let thumb_y = (clamped_scroll / max_scroll) * (vp_h - thumb_h).max(0.0);
        lines_viewport = lines_viewport.child(
            el().absolute(4.0, thumb_y)
                .size(3.0, thumb_h)
                .radius(1.5)
                .fill(p.text_dim.alpha(0.35)),
        );
    }

    col()
        .key("snapshot-pane")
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
        .child(actions_bar)
        .child(lines_viewport)
}

trait SaturatingSubF32 {
    fn saturating_sub_f32(self, rhs: f32) -> f32;
}

impl SaturatingSubF32 for f32 {
    fn saturating_sub_f32(self, rhs: f32) -> f32 {
        (self - rhs).max(0.0)
    }
}
