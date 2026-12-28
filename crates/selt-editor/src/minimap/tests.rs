use std::cell::RefCell;
use std::rc::Rc;

use rune::{Cx, Env, Key, KeyEvent, Mods, Runtime, ScrollPos};
use rune_kit_core::syntax::{Highlighter, Syntax};
use selt_shared::preferences::ThemeId;

use super::raster::{
    BITMAP_W, CODE_COLS, CODE_LEFT_PX, EncodedDocument, MAX_STORED_LINES, ROW_PITCH_PX,
    RULER_LEFT_PX, rasterize_minimap, syntax_slot,
};
use super::*;
use crate::kit::{palette, with_selt_kit};
use crate::model::EditorDiagnostic;
use crate::tabs::EditorState;
use crate::view::{EditorHooks, editor_pane};

fn make_scroll_pos(offset_y: f32, max_y: f32, viewport_h: f32) -> ScrollPos {
    let mut pos = ScrollPos::default();
    pos.offset = [0.0, offset_y];
    pos.max = [0.0, max_y];
    pos.viewport = [600.0, viewport_h];
    pos.drawn = [600.0, viewport_h];
    pos
}

fn test_hooks() -> EditorHooks<EditorState> {
    EditorHooks {
        get: Rc::new(|s| s),
        get_mut: Rc::new(|s| s),
        on_activate_tab: Rc::new(|s, i, _| {
            s.active = Some(i);
        }),
        on_close_tab: Rc::new(|s, i, _| {
            s.close_tab(i);
        }),
        on_move_tab: Rc::new(|s, a, b, _| {
            s.move_tab(a, b);
        }),
        on_pin_tab: Rc::new(|s, i, _| {
            s.pin_tab(i);
        }),
        on_tab_context_menu: Rc::new(|_, _, _, _, _| {}),
        on_save_active: Rc::new(|_, _| {}),
        on_after_edit: Rc::new(|s, _| {
            s.sync_dirty_after_edit();
        }),
        on_code_context_menu: Rc::new(|_, _, _, _| {}),
        on_toggle_wrap: Rc::new(|s, _| {
            s.word_wrap = !s.word_wrap;
        }),
        on_open_preview: Rc::new(|_, _| {}),
        is_expanded: Rc::new(|_| false),
        on_toggle_expand: Rc::new(|_, _| {}),
        on_minimize: Rc::new(|_, _| {}),
    }
}

fn editor_test_view(state: &EditorState, _cx: &mut Cx<EditorState>) -> El {
    let hooks = test_hooks();
    editor_pane(state, ThemeId::Dark, &hooks)
}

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
fn geometry_handles_empty_short_medium_huge_and_non_finite_inputs() {
    // Empty file: zero slider, non-scrollable.
    let empty = compute_geometry(0, make_scroll_pos(0.0, 0.0, 500.0), 500.0);
    assert!(!empty.scrollable);
    assert_eq!(empty.slider_h, 0.0);
    assert_eq!(scroll_y_for_slider_top(empty, 50.0), 0.0);

    // Short file that fits in the editor viewport (max_scroll == 0).
    let short = compute_geometry(10, make_scroll_pos(0.0, 0.0, 500.0), 500.0);
    assert!(!short.scrollable);
    assert_eq!(short.minimap_scroll_y, 0.0);
    assert_eq!(short.slider_top, 0.0);
    assert!((short.slider_h - 30.0).abs() < 0.01);

    // Medium file: overflows editor viewport, fits inside minimap (100 rows = 300 pt <= 592 pt).
    let pos_mid = make_scroll_pos(800.0, 1600.0, 400.0);
    let medium = compute_geometry(100, pos_mid, 600.0);
    assert!(medium.scrollable);
    assert_eq!(medium.minimap_scroll_y, 0.0);
    assert!((medium.slider_h - 60.0).abs() < 0.01);
    assert!((medium.slider_travel - 240.0).abs() < 0.01);
    assert!((medium.slider_top - 120.0).abs() < 0.01);
    assert!((scroll_y_for_slider_top(medium, medium.slider_top) - 800.0).abs() < 0.01);
    assert_eq!(scroll_y_for_slider_top(medium, -100.0), 0.0);
    assert!((scroll_y_for_slider_top(medium, 9999.0) - 1600.0).abs() < 0.01);

    // Huge file: taller than minimap (1000 rows = 3000 pt > 592 pt).
    let layout_h = 600.0;
    let track_h = layout_h - 2.0 * MINIMAP_PAD_Y;
    for frac in [0.0_f32, 0.25, 0.5, 0.75, 1.0] {
        let max_scroll = 19_400.0;
        let viewport_h = 600.0;
        let scroll_y = frac * max_scroll;
        let g = compute_geometry(
            1000,
            make_scroll_pos(scroll_y, max_scroll, viewport_h),
            layout_h,
        );
        assert!(g.scrollable);
        assert!((g.slider_h - 90.0).abs() < 0.01);
        assert!((g.minimap_scroll_y - frac * (3000.0 - track_h)).abs() < 0.05);
        assert!((g.slider_top - frac * (track_h - 90.0)).abs() < 0.05);
        let content_slider_top = g.minimap_scroll_y + g.slider_top;
        assert!((content_slider_top - frac * (3000.0 - 90.0)).abs() < 0.05);
        assert!((scroll_y_for_slider_top(g, g.slider_top) - scroll_y).abs() < 0.5);
    }

    // Ultra-tall strided file (250k lines -> 25k stored rows, raw_slider_h = 7.5 pt) clamps to MIN_SLIDER_H.
    let giant = compute_geometry(
        MAX_STORED_LINES,
        make_scroll_pos(1_000_000.0, 4_999_500.0, 500.0),
        500.0,
    );
    assert!((giant.slider_h - MIN_SLIDER_H).abs() < 0.01);
    assert!((scroll_y_for_slider_top(giant, giant.slider_top) - 1_000_000.0).abs() < 10.0);

    // Non-finite inputs never produce NaN.
    let mut bad_pos = ScrollPos::default();
    bad_pos.offset = [f32::NAN, f32::INFINITY];
    bad_pos.max = [f32::NEG_INFINITY, f32::NAN];
    bad_pos.drawn = [f32::NAN, f32::NAN];
    let safe = compute_geometry(50, bad_pos, f32::NAN);
    assert!(safe.slider_top.is_finite());
    assert!(safe.slider_h.is_finite());
    assert!(safe.minimap_scroll_y.is_finite());
    assert_eq!(scroll_y_for_slider_top(safe, f32::NAN), 0.0);
}

#[test]
fn encoding_preserves_indentation_tabs_syntax_unicode_crlf_and_caps_huge_inputs() {
    let code = "    fn greet() {\r\n\tlet msg = \"héllo 🚀\"; // comment\r\n}\r\n";
    let highlights = Highlighter::builtin().highlight(Some("rust"), code);
    let doc = EncodedDocument::encode(code, &highlights);

    assert_eq!(doc.line_count, 4);
    assert_eq!(doc.line_stride, 1);

    let row0 = doc.row_cells(0);
    assert!(row0.len() >= 6);
    assert_eq!(&row0[0..4], &[0, 0, 0, 0]);
    assert_ne!(row0[4], 0);
    assert_eq!(row0[4] >> 3, syntax_slot(Syntax::Keyword));

    let row1 = doc.row_cells(1);
    assert_eq!(&row1[0..4], &[0, 0, 0, 0]);
    assert_eq!(row1[4] >> 3, syntax_slot(Syntax::Keyword));

    assert!(doc.row_cells(3).is_empty());

    let minified = "x".repeat(20_000);
    let min_doc = EncodedDocument::encode(&minified, &[]);
    assert_eq!(min_doc.line_count, 1);
    assert_eq!(min_doc.row_cells(0).len(), CODE_COLS);

    let huge = "a\n".repeat(MAX_STORED_LINES + 5_000);
    let huge_doc = EncodedDocument::encode(&huge, &[]);
    assert_eq!(huge_doc.line_count, MAX_STORED_LINES + 5_001);
    assert!(huge_doc.line_stride >= 2);
    assert!(huge_doc.stored_rows <= MAX_STORED_LINES);
}

#[test]
fn rasterizer_aligns_ruler_to_short_code_and_caches_efficiently_across_themes() {
    let text = "fn main() {\n    let x = \"hello\";\n    // note\n}\n";
    let diags = vec![
        EditorDiagnostic {
            line: 1,
            col: 4,
            is_error: true,
            message: "err".into(),
            source: None,
        },
        EditorDiagnostic {
            line: 2,
            col: 4,
            is_error: false,
            message: "warn".into(),
            source: None,
        },
    ];
    let find_matches = vec![(20, 25)];

    let cache = RefCell::new(None);
    for theme in [
        ThemeId::Dark,
        ThemeId::Light,
        ThemeId::HighContrast,
        ThemeId::Atom,
    ] {
        let p = palette(theme);
        with_selt_kit(theme, |kit| {
            let input = MinimapInput {
                text,
                doc_version: 1,
                language: "rust",
                caret_anchor: 0,
                caret_focus: 16,
                diagnostics: &diags,
                find_matches: &find_matches,
                find_index: Some(0),
                theme,
                palette: p,
                kit,
            };
            let handle = {
                let mut g = cache.borrow_mut();
                Rc::clone(&g.get_or_insert_with(MinimapCache::new).handle)
            };
            handle.sync_from_input(&input);

            assert_eq!(handle.inner.borrow().doc_gen, 1);
            assert!(handle.inner.borrow().last_raster.is_some());

            let colors = handle.inner.borrow().colors.unwrap();
            let bitmap_h = 240u32;
            let rgba = rasterize_minimap(
                &handle.inner.borrow().doc,
                &handle.inner.borrow().markers,
                colors,
                0,
                0,
                bitmap_h,
            );
            assert_eq!(rgba.len(), (BITMAP_W as usize) * (bitmap_h as usize) * 4);

            // Far-left padding stays transparent.
            let pad_idx = ((2 * BITMAP_W + 2) as usize) * 4;
            assert_eq!(rgba[pad_idx + 3], 0);

            // Line 0 `fn` at CODE_LEFT_PX has painted alpha > 0.
            let code_idx = ((2 * BITMAP_W + CODE_LEFT_PX) as usize) * 4;
            assert!(rgba[code_idx + 3] > 0);

            // On a short 5-line file (30 px tall inside 240 px bitmap), the error ruler tick on
            // line 1 sits aligned with line 1 (y = ROW_PITCH_PX = 6 px), NOT pushed to bottom y=236.
            let err_ruler_idx = ((ROW_PITCH_PX * BITMAP_W + RULER_LEFT_PX + 2) as usize) * 4;
            assert!(
                rgba[err_ruler_idx + 3] > 0,
                "short-file ruler marker must align with its code row for {theme:?}"
            );
            let bottom_ruler_idx = (((bitmap_h - 2) * BITMAP_W + RULER_LEFT_PX + 2) as usize) * 4;
            assert_eq!(
                rgba[bottom_ruler_idx + 3],
                0,
                "short-file ruler must not place marks in blank space below code for {theme:?}"
            );
        });
    }

    // Hover on a non-scrollable short file brightens slider_opacity from 0.55 to 1.0 and back.
    {
        let handle = Rc::clone(&cache.borrow().as_ref().unwrap().handle);
        assert!((handle.slider_opacity.get() - 0.55).abs() < 0.01);
        let mut tx = Tx::default();
        handle.on_hover(true, &mut tx);
        assert!((handle.slider_opacity.get() - 1.0).abs() < 0.01);
        handle.on_hover(false, &mut tx);
        assert!((handle.slider_opacity.get() - 0.55).abs() < 0.01);
    }

    // Version bump invalidates document encoding and increments doc_gen.
    let p = palette(ThemeId::Dark);
    with_selt_kit(ThemeId::Dark, |kit| {
        let handle = Rc::clone(&cache.borrow().as_ref().unwrap().handle);
        let before_gen = handle.inner.borrow().doc_gen;
        handle.sync_from_input(&MinimapInput {
            text: "a\nb\n",
            doc_version: 2,
            language: "rust",
            caret_anchor: 0,
            caret_focus: 0,
            diagnostics: &[],
            find_matches: &[],
            find_index: None,
            theme: ThemeId::Dark,
            palette: p,
            kit,
        });
        assert_eq!(handle.inner.borrow().doc_gen, before_gen + 1);
        assert_eq!(handle.inner.borrow().doc.line_count, 3);
    });
}

#[test]
fn runtime_minimap_click_drag_wheel_escape_and_toggle_preserve_caret() {
    let mut source = String::new();
    for i in 0..240 {
        source.push_str(&format!(
            "fn line_{i:03}() -> usize {{ let v = {i}; v * 2 }}\n"
        ));
    }

    let mut st = EditorState::default();
    st.show_minimap = true;
    st.open_text("src/big.rs", &source, false);
    st.active_text_edit_mut().unwrap().set_selection(3, 11);

    let env = Env {
        system_dark: true,
        scale: 2.0,
    };
    let mut rt = Runtime::new(st, editor_test_view, (820.0, 560.0), env);
    rt.frame(0.0);
    rt.frame(1.0 / 60.0);
    rt.frame(0.1);

    let (minimap_rect, _) = rt
        .presented("editor-minimap")
        .expect("editor-minimap must be presented");
    let (_, _) = rt
        .presented("editor-minimap-canvas")
        .expect("editor-minimap-canvas must be presented");
    let (slider_initial, _) = rt
        .presented("editor-minimap-slider")
        .expect("editor-minimap-slider must be presented");

    assert!(
        (minimap_rect[2] - MINIMAP_WIDTH).abs() < 1.0,
        "minimap width should match MINIMAP_WIDTH"
    );
    assert!(
        slider_initial[3] >= MIN_SLIDER_H - 1.0 && slider_initial[3] < minimap_rect[3],
        "slider height ({}) should be proportional and smaller than minimap height ({})",
        slider_initial[3],
        minimap_rect[3]
    );

    // 1. Click outside the slider near the lower half -> slider jumps down cleanly.
    let click_x = minimap_rect[0] + minimap_rect[2] * 0.5;
    let click_y = minimap_rect[1] + minimap_rect[3] * 0.72;
    rt.pointer_move(click_x, click_y);
    rt.pointer_down(click_x, click_y);
    rt.frame(1.0 / 60.0);
    rt.pointer_up(click_x, click_y);
    rt.frame(1.0 / 60.0);
    rt.frame(0.1);

    let (slider_after_click, _) = rt
        .presented("editor-minimap-slider")
        .expect("slider presented after click");
    assert!(
        slider_after_click[1] > slider_initial[1] + 40.0,
        "clicking lower half of minimap must move slider down: initial={}, after={}",
        slider_initial[1],
        slider_after_click[1]
    );

    {
        let edit = rt.state.active_text_edit_mut().unwrap();
        assert_eq!((edit.anchor, edit.focus), (3, 11));
    }

    // 2. Grab INSIDE slider -> pointer_down alone must NOT jump; dragging up moves slider up.
    let grab_y = slider_after_click[1] + slider_after_click[3] * 0.5;
    rt.pointer_move(click_x, grab_y);
    rt.pointer_down(click_x, grab_y);
    rt.frame(1.0 / 60.0);
    let (slider_on_grab, _) = rt
        .presented("editor-minimap-slider")
        .expect("slider presented on grab");
    assert!(
        (slider_on_grab[1] - slider_after_click[1]).abs() < 2.0,
        "grabbing inside slider must not jump: before={}, on_grab={}",
        slider_after_click[1],
        slider_on_grab[1]
    );

    let drag_target_y = (grab_y - 120.0).max(minimap_rect[1] + 8.0);
    rt.pointer_move(click_x, drag_target_y);
    rt.frame(1.0 / 60.0);
    rt.pointer_up(click_x, drag_target_y);
    rt.frame(1.0 / 60.0);
    rt.frame(0.1);

    let (slider_after_drag, _) = rt
        .presented("editor-minimap-slider")
        .expect("slider presented after drag");
    assert!(
        slider_after_drag[1] < slider_after_click[1] - 40.0,
        "dragging slider upward must scroll back up: before={}, after={}",
        slider_after_click[1],
        slider_after_drag[1]
    );

    // 3. Escape during drag cancels and restores the scroll offset where the drag started.
    let pre_esc_y = slider_after_drag[1];
    let esc_grab_y = slider_after_drag[1] + slider_after_drag[3] * 0.5;
    rt.pointer_move(click_x, esc_grab_y);
    rt.pointer_down(click_x, esc_grab_y);
    rt.frame(1.0 / 60.0);
    rt.pointer_move(click_x, minimap_rect[1] + minimap_rect[3] * 0.85);
    rt.frame(1.0 / 60.0);
    rt.key(KeyEvent {
        key: Key::Escape,
        mods: Mods::default(),
    });
    rt.frame(1.0 / 60.0);
    rt.frame(0.1);
    let (slider_after_esc, _) = rt
        .presented("editor-minimap-slider")
        .expect("slider presented after escape");
    assert!(
        (slider_after_esc[1] - pre_esc_y).abs() < 3.0,
        "Escape during drag must restore starting scroll: before={}, after={}",
        pre_esc_y,
        slider_after_esc[1]
    );

    // 4. Mouse wheel over the minimap scrolls the editor via `.wheel_scrolls("editor-code-scroll")`.
    let before_wheel_y = slider_after_esc[1];
    rt.pointer_move(click_x, minimap_rect[1] + minimap_rect[3] * 0.5);
    rt.wheel(click_x, minimap_rect[1] + minimap_rect[3] * 0.5, -360.0);
    rt.frame(1.0 / 60.0);
    rt.frame(0.25);

    let (slider_after_wheel, _) = rt
        .presented("editor-minimap-slider")
        .expect("slider presented after wheel");
    assert!(
        slider_after_wheel[1] > before_wheel_y + 1.0,
        "wheel down over minimap must scroll editor & advance slider: before={}, after={}",
        before_wheel_y,
        slider_after_wheel[1]
    );

    // Caret & selection are STILL completely intact!
    {
        let edit = rt.state.active_text_edit_mut().unwrap();
        assert_eq!((edit.anchor, edit.focus), (3, 11));
    }

    // 5. Toggling minimap off removes it cleanly; toggling back on re-mounts it.
    rt.update(|s, _| s.show_minimap = false);
    rt.frame(1.0 / 60.0);
    assert!(rt.find("editor-minimap").is_none());

    rt.update(|s, _| s.show_minimap = true);
    rt.frame(1.0 / 60.0);
    rt.frame(0.1);
    assert!(rt.presented("editor-minimap").is_some());
    assert!(rt.presented("editor-minimap-slider").is_some());
}
