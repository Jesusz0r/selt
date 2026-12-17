//! Compact right-edge code minimap strip (`prefs.minimap`).

use std::collections::HashSet;

use rune::{El, col, el};

use crate::kit::SeltPalette;
use crate::model::EditorDiagnostic;

const MINIMAP_WIDTH: f32 = 56.0;
const MAX_MINIMAP_ROWS: usize = 96;

pub(crate) fn with_optional_minimap<S: 'static>(
    code_area: El,
    show_minimap: bool,
    text: &str,
    diagnostics: &[EditorDiagnostic],
    p: SeltPalette,
    on_jump_line: impl Fn(&mut S, usize, &mut rune::Tx) + Clone + 'static,
) -> El {
    if !show_minimap {
        return code_area;
    }
    rune::row()
        .grow(1.0)
        .min_h(0.0)
        .w_full()
        .child(code_area)
        .child(minimap_strip(text, diagnostics, p, on_jump_line))
}

/// Render a lightweight proportional overview of lines and diagnostic markers.
pub(crate) fn minimap_strip<S: 'static>(
    text: &str,
    diagnostics: &[EditorDiagnostic],
    p: SeltPalette,
    on_jump_line: impl Fn(&mut S, usize, &mut rune::Tx) + Clone + 'static,
) -> El {
    let lines: Vec<&str> = text.lines().collect();
    let total = lines.len().max(1);
    let step = total.div_ceil(MAX_MINIMAP_ROWS).max(1);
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

    let mut strip = col()
        .key("editor-minimap")
        .w(MINIMAP_WIDTH)
        .h_full()
        .py(4.0)
        .px(4.0)
        .gap(2.0)
        .fill(p.bg_panel)
        .border_sides([0.0, 0.0, 0.0, 1.0], p.border);

    let mut idx = 0usize;
    while idx < lines.len() {
        let end = (idx + step).min(lines.len());
        let max_len = lines[idx..end]
            .iter()
            .map(|l| l.trim_end().len())
            .max()
            .unwrap_or(0);
        let has_err = (idx..end).any(|l| error_lines.contains(&l));
        let has_warn = !has_err && (idx..end).any(|l| warn_lines.contains(&l));
        let bar_w = ((max_len.min(100) as f32 / 100.0) * (MINIMAP_WIDTH - 12.0)).max(2.0);
        let color = if has_err {
            p.red.alpha(0.85)
        } else if has_warn {
            p.yellow.alpha(0.85)
        } else if max_len == 0 {
            p.border.alpha(0.20)
        } else {
            p.text_dim.alpha(0.38)
        };
        let target_line = idx;
        let jump = on_jump_line.clone();
        strip = strip.child(
            el().w_full()
                .h(3.0)
                .on_press(move |s: &mut S, tx: &mut rune::Tx| jump(s, target_line, tx))
                .child(el().w(bar_w).h(2.0).radius(1.0).fill(color)),
        );
        idx = end;
    }

    strip
}

#[cfg(test)]
mod tests {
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
}
