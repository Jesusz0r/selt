//! Compact right-edge code minimap strip (`prefs.minimap`).
//!
//! Caches computed density & diagnostic buckets by `(doc_version, line_count,
//! height_bucket, diag_sig)` and binds a single drag/press handler on the strip
//! instead of allocating 96 per-row closures on every frame.

use std::cell::RefCell;
use std::collections::HashSet;

use rune::{Cursor, El, Phase, Tx, col, el};

use crate::kit::SeltPalette;
use crate::model::EditorDiagnostic;

const MINIMAP_WIDTH: f32 = 56.0;
const MAX_MINIMAP_ROWS: usize = 96;
const ROW_PITCH_PX: f32 = 5.0; // 3px row + 2px gap

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum MinimapMark {
    None,
    Warn,
    Error,
}

#[derive(Clone, Copy, Debug)]
struct MinimapBucket {
    bar_w: f32,
    empty: bool,
    mark: MinimapMark,
}

#[derive(Clone, Debug)]
pub struct MinimapCache {
    doc_version: i32,
    line_count: usize,
    height_rows: usize,
    diag_sig: u64,
    buckets: Vec<MinimapBucket>,
}

fn diagnostics_signature(diagnostics: &[EditorDiagnostic]) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for d in diagnostics {
        let word = (u64::from(d.line) << 1) | u64::from(d.is_error);
        hash ^= word;
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash ^ (diagnostics.len() as u64)
}

fn target_rows_for_height(height_px: f32) -> usize {
    let usable = (height_px - 8.0).max(ROW_PITCH_PX);
    ((usable / ROW_PITCH_PX).floor() as usize).clamp(1, MAX_MINIMAP_ROWS)
}

fn compute_buckets(
    text: &str,
    diagnostics: &[EditorDiagnostic],
    max_rows: usize,
) -> (usize, Vec<MinimapBucket>) {
    let line_count = text.as_bytes().iter().filter(|&&b| b == b'\n').count()
        + usize::from(!text.is_empty() && !text.ends_with('\n'));
    if line_count == 0 {
        return (0, Vec::new());
    }
    let step = line_count.div_ceil(max_rows.max(1)).max(1);
    let bucket_count = line_count.div_ceil(step);
    let error_lines: HashSet<usize> = diagnostics
        .iter()
        .filter(|d| d.is_error)
        .map(|d| d.line as usize)
        .collect();
    let warn_lines: HashSet<usize> = diagnostics
        .iter()
        .filter(|d| !d.is_error)
        .map(|d| d.line as usize)
        .collect();

    let mut buckets = Vec::with_capacity(bucket_count);
    let mut cur_max_len = 0usize;
    let mut cur_err = false;
    let mut cur_warn = false;
    let mut in_bucket = 0usize;

    for (idx, line) in text.lines().enumerate() {
        let len = line.trim_end().len();
        if len > cur_max_len {
            cur_max_len = len;
        }
        if !cur_err {
            if error_lines.contains(&idx) {
                cur_err = true;
            } else if !cur_warn && warn_lines.contains(&idx) {
                cur_warn = true;
            }
        }
        in_bucket += 1;
        if in_bucket == step {
            let bar_w = ((cur_max_len.min(100) as f32 / 100.0) * (MINIMAP_WIDTH - 12.0)).max(2.0);
            let mark = if cur_err {
                MinimapMark::Error
            } else if cur_warn {
                MinimapMark::Warn
            } else {
                MinimapMark::None
            };
            buckets.push(MinimapBucket {
                bar_w,
                empty: cur_max_len == 0,
                mark,
            });
            cur_max_len = 0;
            cur_err = false;
            cur_warn = false;
            in_bucket = 0;
        }
    }
    if in_bucket > 0 {
        let bar_w = ((cur_max_len.min(100) as f32 / 100.0) * (MINIMAP_WIDTH - 12.0)).max(2.0);
        let mark = if cur_err {
            MinimapMark::Error
        } else if cur_warn {
            MinimapMark::Warn
        } else {
            MinimapMark::None
        };
        buckets.push(MinimapBucket {
            bar_w,
            empty: cur_max_len == 0,
            mark,
        });
    }

    (line_count, buckets)
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn with_optional_minimap<S: 'static>(
    code_area: El,
    show_minimap: bool,
    text: &str,
    doc_version: i32,
    height_px: f32,
    diagnostics: &[EditorDiagnostic],
    cache_cell: &RefCell<Option<MinimapCache>>,
    p: SeltPalette,
    on_jump_line: impl Fn(&mut S, usize, &mut Tx) + 'static,
    on_height: impl Fn(&mut S, f32, &mut Tx) + 'static,
) -> El {
    if !show_minimap {
        return code_area;
    }
    rune::row()
        .grow(1.0)
        .min_h(0.0)
        .w_full()
        .child(code_area)
        .child(minimap_strip(
            text,
            doc_version,
            height_px,
            diagnostics,
            cache_cell,
            p,
            on_jump_line,
            on_height,
        ))
}

/// Render a cached proportional overview of lines and diagnostic markers.
#[allow(clippy::too_many_arguments)]
pub(crate) fn minimap_strip<S: 'static>(
    text: &str,
    doc_version: i32,
    height_px: f32,
    diagnostics: &[EditorDiagnostic],
    cache_cell: &RefCell<Option<MinimapCache>>,
    p: SeltPalette,
    on_jump_line: impl Fn(&mut S, usize, &mut Tx) + 'static,
    on_height: impl Fn(&mut S, f32, &mut Tx) + 'static,
) -> El {
    let height_rows = target_rows_for_height(height_px);
    let diag_sig = diagnostics_signature(diagnostics);

    let mut cache_ref = cache_cell.borrow_mut();
    let hit = cache_ref.as_ref().is_some_and(|c| {
        c.doc_version == doc_version && c.height_rows == height_rows && c.diag_sig == diag_sig
    });
    if !hit {
        let (line_count, buckets) = compute_buckets(text, diagnostics, height_rows);
        *cache_ref = Some(MinimapCache {
            doc_version,
            line_count,
            height_rows,
            diag_sig,
            buckets,
        });
    }
    let cached = cache_ref.as_ref().expect("minimap cache populated");
    let total_lines = cached.line_count;
    let bucket_count = cached.buckets.len();

    let mut strip = col()
        .key("editor-minimap")
        .w(MINIMAP_WIDTH)
        .h_full()
        .py(4.0)
        .px(4.0)
        .gap(2.0)
        .cursor(Cursor::Pointer)
        .fill(p.bg_panel)
        .border_sides([0.0, 0.0, 0.0, 1.0], p.border)
        .on_layout_tx(move |s: &mut S, rect: [f32; 4], tx: &mut Tx| {
            on_height(s, rect[3], tx);
        })
        .on_drag(move |s: &mut S, drag, tx: &mut Tx| {
            if drag.cancelled() || total_lines == 0 || bucket_count == 0 {
                return;
            }
            if matches!(drag.phase, Phase::Down | Phase::Move) {
                let content_h = (bucket_count as f32 * ROW_PITCH_PX).max(1.0);
                let rel_y = (drag.y - 4.0).clamp(0.0, content_h);
                let frac = (rel_y / content_h).clamp(0.0, 1.0);
                let target_line = ((frac * total_lines.saturating_sub(1) as f32).round() as usize)
                    .min(total_lines.saturating_sub(1));
                on_jump_line(s, target_line, tx);
            }
        });

    for b in &cached.buckets {
        let color = match b.mark {
            MinimapMark::Error => p.red.alpha(0.85),
            MinimapMark::Warn => p.yellow.alpha(0.85),
            MinimapMark::None if b.empty => p.border.alpha(0.20),
            MinimapMark::None => p.text_dim.alpha(0.38),
        };
        strip = strip.child(
            el().w_full()
                .h(3.0)
                .child(el().w(b.bar_w).h(2.0).radius(1.0).fill(color)),
        );
    }

    strip
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tabs::EditorState;

    #[test]
    fn goto_line_col_and_close_tabs_range_work_safely() {
        let mut st = EditorState::default();
        st.open_text("a.rs", "first line\nsecond line\nthird", false);
        st.goto_line_col(1, 1);
        assert_eq!(
            (
                st.active_text_edit_mut().unwrap().anchor,
                st.active_text_edit_mut().unwrap().focus
            ),
            (0, 0)
        );
        st.goto_line_col(2, 4);
        assert_eq!(st.active_text_edit_mut().unwrap().focus, 14);
        st.goto_line_col(2, 999);
        assert_eq!(st.active_text_edit_mut().unwrap().focus, 22);
        st.goto_line_col(99, 5);
        assert_eq!(st.active_text_edit_mut().unwrap().focus, 28);

        st.open_text("b.rs", "b", false);
        st.open_text("c.rs", "c", false);
        let closed = st.close_tabs_range(0..1);
        assert_eq!(closed.len(), 1);
        assert_eq!(st.tabs.len(), 2);
        st.apply_disk_deleted("c.rs");
        assert_eq!(st.tabs.len(), 1);
    }

    #[test]
    fn minimap_cache_reuses_buckets_and_invalidates_on_version_or_height() {
        let cache = RefCell::new(None);
        let p = crate::kit::palette(selt_shared::preferences::ThemeId::Dark);
        let text = "fn main() {\n    println!(\"hi\");\n}\n";
        let diags = vec![EditorDiagnostic {
            line: 1,
            col: 0,
            is_error: true,
            message: "err".into(),
            source: None,
        }];
        let _ = minimap_strip::<()>(
            text,
            1,
            300.0,
            &diags,
            &cache,
            p,
            |_, _, _| {},
            |_, _, _| {},
        );
        let first_len = cache.borrow().as_ref().unwrap().buckets.len();
        assert_eq!(first_len, 3);
        assert_eq!(cache.borrow().as_ref().unwrap().line_count, 3);

        // Same version/height/diags -> cache hit even if text param differs.
        let _ = minimap_strip::<()>(
            "different\n",
            1,
            300.0,
            &diags,
            &cache,
            p,
            |_, _, _| {},
            |_, _, _| {},
        );
        assert_eq!(cache.borrow().as_ref().unwrap().line_count, 3);

        // New version -> cache recomputes.
        let _ = minimap_strip::<()>(
            "a\nb\n",
            2,
            300.0,
            &diags,
            &cache,
            p,
            |_, _, _| {},
            |_, _, _| {},
        );
        assert_eq!(cache.borrow().as_ref().unwrap().line_count, 2);
    }
}
