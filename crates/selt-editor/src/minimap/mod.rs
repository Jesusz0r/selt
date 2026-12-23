//! Interactive right-edge code minimap (`prefs.minimap`).
//!
//! Coordinates proportional viewport geometry, live scroll synchronization with
//! `"editor-code-scroll"`, native wheel forwarding, click/drag scrubbing (without
//! mutating the editor caret or selection), and cached 2x HiDPI syntax-colored
//! rasterization from [`raster`].

mod raster;
#[cfg(test)]
mod tests;

use std::cell::RefCell;
use std::rc::Rc;

use rune::{Color, Cursor, Drag, El, ImageFilter, Live, Phase, Pixels, ScrollPos, Tx, el, row};
use rune_kit_core::Kit;
use rune_kit_core::syntax::Highlighter;
use selt_shared::preferences::ThemeId;

use self::raster::{
    BITMAP_W, EncodedDocument, MAX_BITMAP_H, MinimapColors, MinimapMarkers, PIXEL_SCALE,
    ROW_PITCH_PT, extract_markers, markers_signature, rasterize_minimap,
};
use crate::kit::SeltPalette;
use crate::model::EditorDiagnostic;

pub(crate) const MINIMAP_WIDTH: f32 = 76.0;
const MINIMAP_PAD_Y: f32 = 4.0;
const MIN_SLIDER_H: f32 = 24.0;
const DEFAULT_LAYOUT_H: f32 = 480.0;

/// Inputs passed from `code_body` on each view build.
pub(crate) struct MinimapInput<'a> {
    pub(crate) text: &'a str,
    pub(crate) doc_version: i32,
    pub(crate) language: &'a str,
    pub(crate) caret_anchor: usize,
    pub(crate) caret_focus: usize,
    pub(crate) diagnostics: &'a [EditorDiagnostic],
    pub(crate) find_matches: &'a [(usize, usize)],
    pub(crate) find_index: Option<usize>,
    pub(crate) theme: ThemeId,
    pub(crate) palette: SeltPalette,
    pub(crate) kit: &'a Kit,
}

/// Pure proportional minimap geometry for a given document height, editor scroll state,
/// and minimap layout height.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct MinimapGeometry {
    pub(crate) track_h: f32,
    pub(crate) content_h: f32,
    pub(crate) minimap_scroll_y: f32,
    pub(crate) slider_top: f32,
    pub(crate) slider_h: f32,
    pub(crate) slider_travel: f32,
    pub(crate) scroll_y: f32,
    pub(crate) max_scroll: f32,
    pub(crate) scrollable: bool,
}

#[inline]
fn sanitize_nonneg(v: f32) -> f32 {
    if v.is_finite() && v > 0.0 { v } else { 0.0 }
}

/// Compute proportional minimap scroll offset and viewport slider geometry.
///
/// - When the minimap code fits inside the minimap track (`content_h <= track_h`), the
///   code stays anchored at top (`minimap_scroll_y = 0`) and the slider travels strictly
///   across `[0, content_h]`.
/// - When the file is taller than the minimap (`content_h > track_h`), the minimap code
///   scrolls proportionally (`minimap_scroll_y = frac * (content_h - track_h)`) while the
///   slider travels `[0, track_h - slider_h]`, keeping the slider aligned with the exact
///   visible lines across the whole document.
pub(crate) fn compute_geometry(
    stored_rows: usize,
    scroll_pos: ScrollPos,
    layout_h: f32,
) -> MinimapGeometry {
    let layout_h = sanitize_nonneg(layout_h);
    let track_h = (layout_h - 2.0 * MINIMAP_PAD_Y).max(1.0);
    let content_h = (stored_rows as f32) * ROW_PITCH_PT;
    let max_scroll = sanitize_nonneg(scroll_pos.max[1]);
    let scroll_y = sanitize_nonneg(scroll_pos.offset[1]).min(max_scroll);
    let viewport_h =
        sanitize_nonneg(scroll_pos.drawn[1]).max(sanitize_nonneg(scroll_pos.viewport[1]));
    let scrollable = max_scroll > 0.5 && stored_rows > 0;

    if stored_rows == 0 {
        return MinimapGeometry {
            track_h,
            content_h: 0.0,
            minimap_scroll_y: 0.0,
            slider_top: 0.0,
            slider_h: 0.0,
            slider_travel: 0.0,
            scroll_y: 0.0,
            max_scroll,
            scrollable: false,
        };
    }

    if !scrollable {
        let span_h = content_h.min(track_h);
        return MinimapGeometry {
            track_h,
            content_h,
            minimap_scroll_y: 0.0,
            slider_top: 0.0,
            slider_h: span_h.max(MIN_SLIDER_H.min(track_h)),
            slider_travel: 0.0,
            scroll_y: 0.0,
            max_scroll,
            scrollable: false,
        };
    }

    let scroll_frac = (scroll_y / max_scroll).clamp(0.0, 1.0);
    let doc_h = (viewport_h + max_scroll).max(1.0);
    let visible_frac = if viewport_h > 0.5 {
        (viewport_h / doc_h).clamp(0.0, 1.0)
    } else {
        0.25
    };
    let span_h = content_h.min(track_h);
    let raw_slider_h = (visible_frac * content_h).min(span_h);
    let min_slider = MIN_SLIDER_H.min(span_h);
    let slider_h = raw_slider_h.clamp(min_slider, span_h);
    let slider_travel = (span_h - slider_h).max(0.0);
    let slider_top = scroll_frac * slider_travel;
    let max_minimap_scroll = (content_h - track_h).max(0.0);
    let minimap_scroll_y = scroll_frac * max_minimap_scroll;

    MinimapGeometry {
        track_h,
        content_h,
        minimap_scroll_y,
        slider_top,
        slider_h,
        slider_travel,
        scroll_y,
        max_scroll,
        scrollable: true,
    }
}

/// Inverse mapping: convert a desired slider top position (in track-local points) into the
/// corresponding editor vertical scroll offset.
pub(crate) fn scroll_y_for_slider_top(geom: MinimapGeometry, desired_slider_top: f32) -> f32 {
    if !geom.scrollable || geom.slider_travel <= 0.5 || !desired_slider_top.is_finite() {
        return 0.0;
    }
    let frac = (desired_slider_top / geom.slider_travel).clamp(0.0, 1.0);
    frac * geom.max_scroll
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct RasterKey {
    doc_gen: u64,
    markers_sig: u64,
    theme: ThemeId,
    first_row: usize,
    sub_offset_px: i32,
    bitmap_h: u32,
}

#[derive(Clone, Copy, Debug)]
struct DragSession {
    grab_offset: f32,
    start_scroll_y: f32,
}

struct MinimapInner {
    doc_version: i32,
    doc_lang: String,
    doc_gen: u64,
    doc: EncodedDocument,
    markers_sig: u64,
    markers: MinimapMarkers,
    colors: Option<MinimapColors>,
    scroll_pos: ScrollPos,
    layout_h: f32,
    has_layout_h: bool,
    hovered: bool,
    drag: Option<DragSession>,
    last_raster: Option<RasterKey>,
}

impl Default for MinimapInner {
    fn default() -> Self {
        Self {
            doc_version: i32::MIN,
            doc_lang: String::new(),
            doc_gen: 0,
            doc: EncodedDocument::default(),
            markers_sig: 0,
            markers: MinimapMarkers::default(),
            colors: None,
            scroll_pos: ScrollPos::default(),
            layout_h: DEFAULT_LAYOUT_H,
            has_layout_h: false,
            hovered: false,
            drag: None,
            last_raster: None,
        }
    }
}

struct MinimapHandle {
    inner: RefCell<MinimapInner>,
    pixels: Pixels,
    canvas_rect: Live<[f32; 4]>,
    slider_rect: Live<[f32; 4]>,
    slider_fill: Live<Color>,
    slider_border: Live<Color>,
    slider_opacity: Live<f32>,
}

impl MinimapHandle {
    fn new() -> Rc<Self> {
        Rc::new(Self {
            inner: RefCell::new(MinimapInner::default()),
            pixels: Pixels::new(),
            canvas_rect: Live::new([0.0, MINIMAP_PAD_Y, MINIMAP_WIDTH, 1.0]),
            slider_rect: Live::new([1.0, MINIMAP_PAD_Y, MINIMAP_WIDTH - 1.0, 0.0]),
            slider_fill: Live::new(Color::TRANSPARENT),
            slider_border: Live::new(Color::TRANSPARENT),
            slider_opacity: Live::new(0.0),
        })
    }

    fn sync_from_input(&self, input: &MinimapInput<'_>) {
        let mut st = self.inner.borrow_mut();

        let doc_changed = st.doc_version != input.doc_version || st.doc_lang != input.language;
        if doc_changed {
            let lang = (!input.language.is_empty()).then_some(input.language);
            let highlights = Highlighter::builtin().highlight(lang, input.text);
            st.doc = EncodedDocument::encode(input.text, &highlights);
            st.doc_version = input.doc_version;
            st.doc_lang.clear();
            st.doc_lang.push_str(input.language);
            st.doc_gen = st.doc_gen.wrapping_add(1);
        }

        let m_sig = markers_signature(
            input.doc_version,
            input.caret_anchor,
            input.caret_focus,
            input.diagnostics,
            input.find_matches,
            input.find_index,
        );
        if st.markers_sig != m_sig || doc_changed {
            st.markers = extract_markers(
                input.text,
                input.caret_anchor,
                input.caret_focus,
                input.diagnostics,
                input.find_matches,
                input.find_index,
            );
            st.markers_sig = m_sig;
        }

        let theme_changed = st.colors.is_none_or(|c| c.theme != input.theme);
        if theme_changed {
            st.colors = Some(MinimapColors::from_theme(
                input.theme,
                input.palette,
                input.kit,
            ));
        }

        self.sync_live_locked(&mut st);
    }

    fn on_scroll(&self, pos: ScrollPos) {
        let mut st = self.inner.borrow_mut();
        st.scroll_pos = pos;
        let drawn_h = sanitize_nonneg(pos.drawn[1]).max(sanitize_nonneg(pos.viewport[1]));
        if !st.has_layout_h && drawn_h > 1.0 && (st.layout_h - drawn_h).abs() > 0.5 {
            st.layout_h = drawn_h;
        }
        self.sync_live_locked(&mut st);
    }

    fn on_layout(&self, rect: [f32; 4], tx: &mut Tx) {
        tx.live_only();
        let h = sanitize_nonneg(rect[3]);
        if h <= 1.0 {
            return;
        }
        let mut st = self.inner.borrow_mut();
        let changed = !st.has_layout_h || (st.layout_h - h).abs() > 0.5;
        st.has_layout_h = true;
        if changed {
            st.layout_h = h;
            self.sync_live_locked(&mut st);
        }
    }

    fn on_hover(&self, inside: bool, tx: &mut Tx) {
        tx.live_only();
        let mut st = self.inner.borrow_mut();
        if st.hovered != inside {
            st.hovered = inside;
            let geom = compute_geometry(st.doc.stored_rows, st.scroll_pos, st.layout_h);
            self.update_slider_paint_locked(&st, geom.scrollable);
        }
    }

    fn on_drag(&self, drag: &mut Drag, tx: &mut Tx) {
        tx.live_only();
        let mut st = self.inner.borrow_mut();
        if drag.h.is_finite() && drag.h > 1.0 {
            st.layout_h = drag.h;
            st.has_layout_h = true;
        }
        let geom = compute_geometry(st.doc.stored_rows, st.scroll_pos, st.layout_h);

        match drag.phase {
            Phase::Down => {
                if !geom.scrollable {
                    st.drag = None;
                    return;
                }
                let local_y = (drag.y - MINIMAP_PAD_Y).clamp(0.0, geom.track_h);
                let inside_slider =
                    local_y >= geom.slider_top && local_y <= geom.slider_top + geom.slider_h;
                let grab_offset = if inside_slider {
                    local_y - geom.slider_top
                } else {
                    geom.slider_h * 0.5
                };
                st.drag = Some(DragSession {
                    grab_offset,
                    start_scroll_y: geom.scroll_y,
                });
                self.update_slider_paint_locked(&st, geom.scrollable);
                if !inside_slider {
                    let target_y = scroll_y_for_slider_top(geom, local_y - grab_offset);
                    tx.scroll_to_y("editor-code-scroll", target_y);
                }
            }
            Phase::Move => {
                let Some(session) = st.drag else {
                    return;
                };
                if !geom.scrollable {
                    return;
                }
                let local_y = drag.y - MINIMAP_PAD_Y;
                let target_y = scroll_y_for_slider_top(geom, local_y - session.grab_offset);
                tx.scroll_to_y("editor-code-scroll", target_y);
            }
            Phase::Up => {
                let session = st.drag.take();
                self.update_slider_paint_locked(&st, geom.scrollable);
                if drag.escaped()
                    && let Some(session) = session
                    && geom.scrollable
                {
                    tx.scroll_to_y("editor-code-scroll", session.start_scroll_y);
                }
            }
        }
    }

    fn update_slider_paint_locked(&self, st: &MinimapInner, scrollable: bool) {
        let slider_alpha = if st.doc.stored_rows == 0 {
            0.0
        } else if scrollable || st.hovered || st.drag.is_some() {
            1.0
        } else {
            0.55
        };
        self.slider_opacity.snap(slider_alpha);

        let Some(colors) = st.colors else {
            return;
        };
        let (fill, border) = if st.drag.is_some() {
            (colors.slider_drag_fill, colors.slider_drag_border)
        } else if st.hovered {
            (colors.slider_hover_fill, colors.slider_hover_border)
        } else {
            (colors.slider_rest_fill, colors.slider_rest_border)
        };
        self.slider_fill.snap(fill);
        self.slider_border.snap(border);
    }

    fn sync_live_locked(&self, st: &mut MinimapInner) {
        let geom = compute_geometry(st.doc.stored_rows, st.scroll_pos, st.layout_h);
        let bitmap_h = ((geom.track_h * PIXEL_SCALE as f32).round() as u32).clamp(2, MAX_BITMAP_H);
        let canvas_h = bitmap_h as f32 / PIXEL_SCALE as f32;

        self.canvas_rect
            .snap([0.0, MINIMAP_PAD_Y, MINIMAP_WIDTH, canvas_h]);
        self.slider_rect.snap([
            1.0,
            MINIMAP_PAD_Y + geom.slider_top,
            MINIMAP_WIDTH - 1.0,
            geom.slider_h,
        ]);
        self.update_slider_paint_locked(st, geom.scrollable);

        let Some(colors) = st.colors else {
            return;
        };

        let first_row = (geom.minimap_scroll_y / ROW_PITCH_PT).floor().max(0.0) as usize;
        let sub_offset_px = ((geom.minimap_scroll_y - (first_row as f32) * ROW_PITCH_PT)
            * PIXEL_SCALE as f32)
            .round() as i32;

        let key = RasterKey {
            doc_gen: st.doc_gen,
            markers_sig: st.markers_sig,
            theme: colors.theme,
            first_row,
            sub_offset_px,
            bitmap_h,
        };
        if st.last_raster == Some(key) {
            return;
        }
        let rgba = rasterize_minimap(
            &st.doc,
            &st.markers,
            colors,
            first_row,
            sub_offset_px,
            bitmap_h,
        );
        self.pixels.set(BITMAP_W, bitmap_h, rgba);
        st.last_raster = Some(key);
    }
}

/// Persistent per-tab minimap cache & live handle stored on `EditorContent::Code`.
#[derive(Clone)]
pub struct MinimapCache {
    handle: Rc<MinimapHandle>,
}

impl std::fmt::Debug for MinimapCache {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let st = self.handle.inner.borrow();
        f.debug_struct("MinimapCache")
            .field("doc_version", &st.doc_version)
            .field("line_count", &st.doc.line_count)
            .field("stored_rows", &st.doc.stored_rows)
            .finish()
    }
}

impl MinimapCache {
    fn new() -> Self {
        Self {
            handle: MinimapHandle::new(),
        }
    }
}

/// Attach the interactive minimap alongside `code_area` when `show_minimap` is enabled,
/// wiring live scroll sync onto `code_area` (`"editor-code-scroll"`).
pub(crate) fn with_optional_minimap(
    code_area: El,
    show_minimap: bool,
    input: MinimapInput<'_>,
    cache_cell: &RefCell<Option<MinimapCache>>,
) -> El {
    if !show_minimap {
        return code_area;
    }

    let handle = {
        let mut guard = cache_cell.borrow_mut();
        let entry = guard.get_or_insert_with(MinimapCache::new);
        Rc::clone(&entry.handle)
    };
    handle.sync_from_input(&input);

    let scroll_handle = Rc::clone(&handle);
    let code_area = code_area.chain_scroll_offset(move |pos: ScrollPos| {
        scroll_handle.on_scroll(pos);
    });

    row()
        .grow(1.0)
        .min_h(0.0)
        .w_full()
        .child(code_area)
        .child(build_minimap_strip(&handle, input.palette))
}

fn build_minimap_strip(handle: &Rc<MinimapHandle>, p: SeltPalette) -> El {
    let layout_handle = Rc::clone(handle);
    let hover_handle = Rc::clone(handle);
    let drag_handle = Rc::clone(handle);

    let canvas = el()
        .key("editor-minimap-canvas")
        .absolute(0.0, 0.0)
        .live_rect(&handle.canvas_rect)
        .pixels(&handle.pixels)
        .image_filter(ImageFilter::Nearest);

    let slider = el()
        .key("editor-minimap-slider")
        .absolute(0.0, 0.0)
        .live_rect(&handle.slider_rect)
        .live_opacity(&handle.slider_opacity)
        .live_fill(&handle.slider_fill)
        .border_sides([1.0, 0.0, 1.0, 2.0], p.text_dim.alpha(0.3))
        .live_border(&handle.slider_border);

    el().key("editor-minimap")
        .w(MINIMAP_WIDTH)
        .h_full()
        .shrink_by(0.0)
        .clip_soft(0.0)
        .cursor(Cursor::Pointer)
        .fill(p.bg_panel)
        .border_sides([0.0, 0.0, 0.0, 1.0], p.border.alpha(0.75))
        .wheel_scrolls("editor-code-scroll")
        .on_layout_any(move |rect, tx| layout_handle.on_layout(rect, tx))
        .on_hover_change_any(move |inside, tx| hover_handle.on_hover(inside, tx))
        .on_drag_any(move |drag, tx| drag_handle.on_drag(drag, tx))
        .child(canvas)
        .child(slider)
}
