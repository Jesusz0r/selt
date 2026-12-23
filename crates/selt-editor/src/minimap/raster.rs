//! Compact document encoding, theme color LUTs, marker extraction, and 2x HiDPI
//! software rasterizer for [`super`].

use rune::Color;
use rune_kit_core::Kit;
use rune_kit_core::syntax::{Highlight, Paint, Syntax, SyntaxTheme};
use selt_shared::preferences::ThemeId;

use super::MINIMAP_WIDTH;
use crate::kit::SeltPalette;
use crate::model::EditorDiagnostic;

pub(super) const PIXEL_SCALE: u32 = 2;
pub(super) const BITMAP_W: u32 = (MINIMAP_WIDTH as u32) * PIXEL_SCALE; // 152 px
pub(super) const CODE_LEFT_PX: u32 = 12; // 6 pt left inset
pub(super) const CODE_COLS: usize = 122; // 61 pt code area at 1 px/col
const CODE_RIGHT_PX: u32 = CODE_LEFT_PX + CODE_COLS as u32; // 134 px
pub(super) const RULER_LEFT_PX: u32 = 142; // 4 pt right-edge overview ruler
const RULER_RIGHT_PX: u32 = 150;
pub(super) const ROW_PITCH_PT: f32 = 3.0; // 2 pt glyph + 1 pt line spacing
pub(super) const ROW_PITCH_PX: u32 = (ROW_PITCH_PT as u32) * PIXEL_SCALE; // 6 px
pub(super) const MAX_STORED_LINES: usize = 25_000;
pub(super) const MAX_BITMAP_H: u32 = 4096;
const MAX_FIND_MARKERS: usize = 2_000;
const TAB_STOP: usize = 4;

const SYNTAX_SLOT_COUNT: usize = 18; // 0 = default text, 1..=17 = Syntax variants

#[inline]
pub(super) fn syntax_slot(kind: Syntax) -> u8 {
    match kind {
        Syntax::Keyword => 1,
        Syntax::String => 2,
        Syntax::Number => 3,
        Syntax::Comment => 4,
        Syntax::Type => 5,
        Syntax::Function => 6,
        Syntax::Property => 7,
        Syntax::Punctuation => 8,
        Syntax::Inserted => 9,
        Syntax::Deleted => 10,
        Syntax::Parameter => 11,
        Syntax::Heading => 12,
        Syntax::Link => 13,
        Syntax::Operator => 14,
        Syntax::Regex => 15,
        Syntax::Attribute => 16,
        Syntax::Variable => 17,
        _ => 0,
    }
}

#[inline]
fn color_to_srgb_rgba(c: Color, alpha_scale: f32) -> [u8; 4] {
    let r = (rune::color::srgb_encode(c.r.clamp(0.0, 1.0)) * 255.0).round() as u8;
    let g = (rune::color::srgb_encode(c.g.clamp(0.0, 1.0)) * 255.0).round() as u8;
    let b = (rune::color::srgb_encode(c.b.clamp(0.0, 1.0)) * 255.0).round() as u8;
    let a = ((c.a * alpha_scale).clamp(0.0, 1.0) * 255.0).round() as u8;
    [r, g, b, a]
}

#[derive(Clone, Copy, Debug)]
pub(super) struct MinimapColors {
    pub(super) theme: ThemeId,
    syntax_lut: [[u8; 4]; SYNTAX_SLOT_COUNT],
    caret_line_bg: [u8; 4],
    selection_line_bg: [u8; 4],
    find_match_bg: [u8; 4],
    find_active_bg: [u8; 4],
    error_line_bg: [u8; 4],
    warn_line_bg: [u8; 4],
    ruler_error: [u8; 4],
    ruler_warn: [u8; 4],
    ruler_find: [u8; 4],
    ruler_find_active: [u8; 4],
    ruler_caret: [u8; 4],
    pub(super) slider_rest_fill: Color,
    pub(super) slider_hover_fill: Color,
    pub(super) slider_drag_fill: Color,
    pub(super) slider_rest_border: Color,
    pub(super) slider_hover_border: Color,
    pub(super) slider_drag_border: Color,
}

impl MinimapColors {
    pub(super) fn from_theme(theme: ThemeId, p: SeltPalette, kit: &Kit) -> Self {
        let st = SyntaxTheme::from_kit(kit);
        let is_light = matches!(theme, ThemeId::Light);
        let base_alpha = if is_light { 0.72 } else { 0.78 };
        let comment_alpha = if is_light { 0.44 } else { 0.46 };

        let mut syntax_lut = [[0u8; 4]; SYNTAX_SLOT_COUNT];
        syntax_lut[0] = color_to_srgb_rgba(p.text, base_alpha);
        let kinds = [
            Syntax::Keyword,
            Syntax::String,
            Syntax::Number,
            Syntax::Comment,
            Syntax::Type,
            Syntax::Function,
            Syntax::Property,
            Syntax::Punctuation,
            Syntax::Inserted,
            Syntax::Deleted,
            Syntax::Parameter,
            Syntax::Heading,
            Syntax::Link,
            Syntax::Operator,
            Syntax::Regex,
            Syntax::Attribute,
            Syntax::Variable,
        ];
        for kind in kinds {
            let slot = syntax_slot(kind) as usize;
            let alpha = match kind {
                Syntax::Comment => comment_alpha,
                Syntax::Punctuation => base_alpha * 0.78,
                _ => base_alpha,
            };
            syntax_lut[slot] = color_to_srgb_rgba(st.color(kind), alpha);
        }

        Self {
            theme,
            syntax_lut,
            caret_line_bg: color_to_srgb_rgba(p.accent, if is_light { 0.14 } else { 0.15 }),
            selection_line_bg: color_to_srgb_rgba(p.selection, if is_light { 0.55 } else { 0.52 }),
            find_match_bg: color_to_srgb_rgba(p.yellow, if is_light { 0.45 } else { 0.50 }),
            find_active_bg: color_to_srgb_rgba(p.accent, 0.88),
            error_line_bg: color_to_srgb_rgba(p.red, if is_light { 0.18 } else { 0.22 }),
            warn_line_bg: color_to_srgb_rgba(p.yellow, 0.16),
            ruler_error: color_to_srgb_rgba(p.red, 0.95),
            ruler_warn: color_to_srgb_rgba(p.yellow, 0.90),
            ruler_find: color_to_srgb_rgba(p.yellow, 0.78),
            ruler_find_active: color_to_srgb_rgba(p.accent, 0.98),
            ruler_caret: color_to_srgb_rgba(p.accent, 0.92),
            slider_rest_fill: p.text.alpha(if is_light { 0.06 } else { 0.08 }),
            slider_hover_fill: p.text.alpha(if is_light { 0.11 } else { 0.14 }),
            slider_drag_fill: p.accent.alpha(if is_light { 0.15 } else { 0.18 }),
            slider_rest_border: p.text_dim.alpha(if is_light { 0.30 } else { 0.28 }),
            slider_hover_border: p.accent.alpha(0.72),
            slider_drag_border: p.accent.alpha(0.95),
        }
    }
}

/// Compact CSR encoding of document lines: 1 byte per column (`color_slot << 3 | glyph_kind`,
/// `0` = whitespace), capped to `CODE_COLS` columns per line and `MAX_STORED_LINES` rows.
#[derive(Clone, Debug, Default)]
pub(super) struct EncodedDocument {
    pub(super) line_count: usize,
    pub(super) line_stride: usize,
    pub(super) stored_rows: usize,
    line_offsets: Vec<u32>,
    cells: Vec<u8>,
}

impl EncodedDocument {
    pub(super) fn encode(text: &str, highlights: &[Highlight]) -> Self {
        if text.is_empty() {
            return Self::default();
        }
        let line_count = text.as_bytes().iter().filter(|&&b| b == b'\n').count() + 1;
        let line_stride = line_count.div_ceil(MAX_STORED_LINES).max(1);
        let stored_rows = line_count.div_ceil(line_stride);

        let mut line_offsets = Vec::with_capacity(stored_rows + 1);
        let mut cells = Vec::with_capacity(stored_rows.saturating_mul(32).min(2 * 1024 * 1024));
        line_offsets.push(0);

        let mut hl_idx = 0usize;
        let mut line_start_byte = 0usize;

        for (line_idx, raw_line) in text.split('\n').enumerate() {
            let next_line_start = line_start_byte + raw_line.len() + 1;
            if line_idx % line_stride == 0 {
                let mut col = 0usize;
                let mut written_cols = 0usize;
                for (rel_byte, ch) in raw_line.char_indices() {
                    if ch == '\r' {
                        continue;
                    }
                    if ch == ' ' {
                        col += 1;
                        if col >= CODE_COLS {
                            break;
                        }
                        continue;
                    }
                    if ch == '\t' {
                        col = ((col / TAB_STOP) + 1) * TAB_STOP;
                        if col >= CODE_COLS {
                            break;
                        }
                        continue;
                    }
                    if col >= CODE_COLS {
                        break;
                    }
                    let abs_byte = line_start_byte + rel_byte;
                    while hl_idx < highlights.len() && highlights[hl_idx].0.end <= abs_byte {
                        hl_idx += 1;
                    }
                    let color_slot = if hl_idx < highlights.len()
                        && abs_byte >= highlights[hl_idx].0.start
                        && abs_byte < highlights[hl_idx].0.end
                    {
                        match highlights[hl_idx].1 {
                            Paint::Kind(k) => syntax_slot(k),
                            Paint::Color(_) => 0,
                        }
                    } else {
                        0
                    };
                    let glyph = classify_glyph(ch);
                    while written_cols < col {
                        cells.push(0);
                        written_cols += 1;
                    }
                    cells.push((color_slot << 3) | glyph);
                    written_cols += 1;
                    col += 1;
                }
                line_offsets.push(cells.len() as u32);
            }
            line_start_byte = next_line_start;
        }

        Self {
            line_count,
            line_stride,
            stored_rows: line_offsets.len().saturating_sub(1),
            line_offsets,
            cells,
        }
    }

    #[inline]
    pub(super) fn row_cells(&self, row: usize) -> &[u8] {
        if row >= self.stored_rows {
            return &[];
        }
        let start = self.line_offsets[row] as usize;
        let end = self.line_offsets[row + 1] as usize;
        &self.cells[start..end]
    }

    #[inline]
    fn line_to_row(&self, line: usize) -> usize {
        if self.line_stride <= 1 {
            line.min(self.stored_rows.saturating_sub(1))
        } else {
            (line / self.line_stride).min(self.stored_rows.saturating_sub(1))
        }
    }
}

#[inline]
fn classify_glyph(ch: char) -> u8 {
    if ch.is_ascii_uppercase()
        || ch.is_ascii_digit()
        || matches!(
            ch,
            '{' | '}' | '[' | ']' | '(' | ')' | '<' | '>' | '#' | '@' | '$'
        )
    {
        4 // full tall glyph
    } else if matches!(ch, 'b' | 'd' | 'f' | 'h' | 'k' | 'l' | 't') || !ch.is_ascii() {
        3 // ascender / non-ASCII glyph
    } else if ch.is_ascii_lowercase() {
        2 // lowercase x-height
    } else {
        1 // light punctuation / operator
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct FindMinimapSpan {
    line: usize,
    col_start: u16,
    col_end: u16,
    is_active: bool,
}

#[derive(Clone, Debug, Default)]
pub(super) struct MinimapMarkers {
    caret_line: usize,
    selection_lines: Option<(usize, usize)>,
    error_lines: Vec<usize>,
    warn_lines: Vec<usize>,
    find_spans: Vec<FindMinimapSpan>,
}

pub(super) fn markers_signature(
    doc_version: i32,
    anchor: usize,
    focus: usize,
    diagnostics: &[EditorDiagnostic],
    find_matches: &[(usize, usize)],
    find_index: Option<usize>,
) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    let mut mix = |w: u64| {
        h ^= w;
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    };
    mix(doc_version as u64);
    mix(anchor as u64);
    mix(focus as u64);
    mix(diagnostics.len() as u64);
    for d in diagnostics {
        mix((u64::from(d.line) << 1) | u64::from(d.is_error));
    }
    mix(find_matches.len() as u64);
    mix(find_index.map_or(u64::MAX, |i| i as u64));
    for sample in [
        find_matches.first().copied(),
        find_matches.get(find_matches.len() / 2).copied(),
        find_matches.last().copied(),
        find_index.and_then(|idx| find_matches.get(idx).copied()),
    ]
    .into_iter()
    .flatten()
    {
        mix(sample.0 as u64);
        mix(sample.1 as u64);
    }
    h
}

fn step_back_trailing_newline(bytes: &[u8], anchor: usize, focus: usize) -> usize {
    let a = anchor.min(bytes.len());
    let f = focus.min(bytes.len());
    if f > a && bytes[f - 1] == b'\n' {
        f - 1
    } else {
        f
    }
}

pub(super) fn extract_markers(
    text: &str,
    anchor: usize,
    focus: usize,
    diagnostics: &[EditorDiagnostic],
    find_matches: &[(usize, usize)],
    find_index: Option<usize>,
) -> MinimapMarkers {
    if text.is_empty() {
        return MinimapMarkers::default();
    }
    let bytes = text.as_bytes();
    let eff_focus = step_back_trailing_newline(bytes, anchor, focus);
    let caret_line = bytes[..eff_focus].iter().filter(|&&b| b == b'\n').count();
    let selection_lines = if anchor != focus {
        let lo = anchor.min(focus).min(bytes.len());
        let hi_raw = anchor.max(focus).min(bytes.len());
        let hi = if hi_raw > lo && bytes[hi_raw - 1] == b'\n' {
            hi_raw - 1
        } else {
            hi_raw
        };
        let start_line = bytes[..lo].iter().filter(|&&b| b == b'\n').count();
        let end_line = start_line + bytes[lo..hi].iter().filter(|&&b| b == b'\n').count();
        Some((start_line, end_line))
    } else {
        None
    };

    let mut error_lines = Vec::new();
    let mut warn_lines = Vec::new();
    for d in diagnostics {
        if d.is_error {
            error_lines.push(d.line as usize);
        } else {
            warn_lines.push(d.line as usize);
        }
    }
    error_lines.sort_unstable();
    error_lines.dedup();
    warn_lines.sort_unstable();
    warn_lines.dedup();

    let mut find_spans = Vec::new();
    if !find_matches.is_empty() {
        let step = find_matches.len().div_ceil(MAX_FIND_MARKERS).max(1);
        let mut cursor_byte = 0usize;
        let mut cursor_line = 0usize;
        let mut cursor_col = 0usize;

        let advance_to =
            |target: usize, cur_byte: &mut usize, cur_line: &mut usize, cur_col: &mut usize| {
                let clamped = target.min(text.len());
                if clamped <= *cur_byte {
                    return;
                }
                let mut end = clamped;
                while end > *cur_byte && !text.is_char_boundary(end) {
                    end -= 1;
                }
                for ch in text[*cur_byte..end].chars() {
                    if ch == '\n' {
                        *cur_line += 1;
                        *cur_col = 0;
                    } else if ch == '\t' {
                        *cur_col = ((*cur_col / TAB_STOP) + 1) * TAB_STOP;
                    } else if ch != '\r' {
                        *cur_col += 1;
                    }
                }
                *cur_byte = end;
            };

        for (idx, &(start, end)) in find_matches.iter().enumerate() {
            let is_active = find_index == Some(idx);
            if !is_active && idx % step != 0 {
                continue;
            }
            advance_to(start, &mut cursor_byte, &mut cursor_line, &mut cursor_col);
            let match_line = cursor_line;
            let col_start = cursor_col.min(CODE_COLS.saturating_sub(2)) as u16;
            let end_clamped = end.min(text.len());
            let mut end_col = cursor_col;
            if end_clamped > cursor_byte {
                let mut safe_end = end_clamped;
                while safe_end > cursor_byte && !text.is_char_boundary(safe_end) {
                    safe_end -= 1;
                }
                for ch in text[cursor_byte..safe_end].chars() {
                    if ch == '\n' {
                        break;
                    } else if ch == '\t' {
                        end_col = ((end_col / TAB_STOP) + 1) * TAB_STOP;
                    } else if ch != '\r' {
                        end_col += 1;
                    }
                }
            }
            let col_end = end_col.min(CODE_COLS).max(usize::from(col_start) + 2) as u16;
            find_spans.push(FindMinimapSpan {
                line: match_line,
                col_start,
                col_end,
                is_active,
            });
        }
    }

    MinimapMarkers {
        caret_line,
        selection_lines,
        error_lines,
        warn_lines,
        find_spans,
    }
}

#[inline]
fn blend_px(buf: &mut [u8], idx: usize, src: [u8; 4]) {
    let sa = u32::from(src[3]);
    if sa == 0 {
        return;
    }
    if sa == 255 {
        buf[idx..idx + 4].copy_from_slice(&src);
        return;
    }
    let da = u32::from(buf[idx + 3]);
    if da == 0 {
        buf[idx..idx + 4].copy_from_slice(&src);
        return;
    }
    let inv_sa = 255 - sa;
    let out_a = sa + (da * inv_sa + 127) / 255;
    if out_a == 0 {
        return;
    }
    for (dst, &s_u8) in buf[idx..idx + 3].iter_mut().zip(&src[..3]) {
        let s = u32::from(s_u8);
        let d = u32::from(*dst);
        let premul = s * sa + (d * da * inv_sa + 127) / 255;
        *dst = ((premul + out_a / 2) / out_a).min(255) as u8;
    }
    buf[idx + 3] = out_a.min(255) as u8;
}

#[allow(clippy::too_many_arguments)]
fn fill_rect_blend(
    buf: &mut [u8],
    bw: u32,
    bh: u32,
    x0: i32,
    y0: i32,
    x1: i32,
    y1: i32,
    color: [u8; 4],
) {
    if color[3] == 0 {
        return;
    }
    let bw_i = bw as i32;
    let bh_i = bh as i32;
    let x_start = x0.clamp(0, bw_i) as u32;
    let x_end = x1.clamp(0, bw_i) as u32;
    let y_start = y0.clamp(0, bh_i) as u32;
    let y_end = y1.clamp(0, bh_i) as u32;
    if x_start >= x_end || y_start >= y_end {
        return;
    }
    for y in y_start..y_end {
        let row_base = (y * bw) as usize;
        for x in x_start..x_end {
            blend_px(buf, (row_base + x as usize) * 4, color);
        }
    }
}

pub(super) fn rasterize_minimap(
    doc: &EncodedDocument,
    markers: &MinimapMarkers,
    colors: MinimapColors,
    first_row: usize,
    sub_offset_px: i32,
    bitmap_h: u32,
) -> Vec<u8> {
    let mut buf = vec![0u8; (BITMAP_W as usize) * (bitmap_h as usize) * 4];
    if doc.stored_rows == 0 || bitmap_h == 0 || first_row >= doc.stored_rows {
        return buf;
    }

    let bh = bitmap_h as i32;
    let visible_rows = ((bitmap_h + ROW_PITCH_PX) / ROW_PITCH_PX) as usize + 2;
    let end_row = (first_row + visible_rows).min(doc.stored_rows);

    let row_y = |row: usize| -> i32 {
        (row as i32 - first_row as i32) * (ROW_PITCH_PX as i32) - sub_offset_px
    };

    // 1. Subtle row highlight bands (selection, caret, diagnostics) behind glyphs.
    if let Some((sel_start, sel_end)) = markers.selection_lines {
        let r0 = doc.line_to_row(sel_start).max(first_row);
        let r1 = doc.line_to_row(sel_end).min(end_row.saturating_sub(1));
        if r0 <= r1 {
            let y0 = row_y(r0);
            let y1 = row_y(r1) + ROW_PITCH_PX as i32;
            fill_rect_blend(
                &mut buf,
                BITMAP_W,
                bitmap_h,
                CODE_LEFT_PX as i32 - 2,
                y0,
                CODE_RIGHT_PX as i32 + 2,
                y1,
                colors.selection_line_bg,
            );
        }
    }

    let caret_row = doc.line_to_row(markers.caret_line);
    if caret_row >= first_row && caret_row < end_row {
        let y0 = row_y(caret_row);
        fill_rect_blend(
            &mut buf,
            BITMAP_W,
            bitmap_h,
            CODE_LEFT_PX as i32 - 2,
            y0,
            CODE_RIGHT_PX as i32 + 2,
            y0 + ROW_PITCH_PX as i32,
            colors.caret_line_bg,
        );
    }

    for &line in &markers.warn_lines {
        let r = doc.line_to_row(line);
        if r >= first_row && r < end_row {
            let y0 = row_y(r);
            fill_rect_blend(
                &mut buf,
                BITMAP_W,
                bitmap_h,
                CODE_LEFT_PX as i32 - 2,
                y0,
                CODE_RIGHT_PX as i32 + 2,
                y0 + ROW_PITCH_PX as i32,
                colors.warn_line_bg,
            );
        }
    }
    for &line in &markers.error_lines {
        let r = doc.line_to_row(line);
        if r >= first_row && r < end_row {
            let y0 = row_y(r);
            fill_rect_blend(
                &mut buf,
                BITMAP_W,
                bitmap_h,
                CODE_LEFT_PX as i32 - 2,
                y0,
                CODE_RIGHT_PX as i32 + 2,
                y0 + ROW_PITCH_PX as i32,
                colors.error_line_bg,
            );
        }
    }

    // 2. Inline find-match highlights aligned with exact columns.
    for span in &markers.find_spans {
        let r = doc.line_to_row(span.line);
        if r >= first_row && r < end_row {
            let y0 = row_y(r);
            let x0 = CODE_LEFT_PX as i32 + i32::from(span.col_start);
            let x1 = (CODE_LEFT_PX as i32 + i32::from(span.col_end)).max(x0 + 2);
            let col = if span.is_active {
                colors.find_active_bg
            } else {
                colors.find_match_bg
            };
            fill_rect_blend(&mut buf, BITMAP_W, bitmap_h, x0, y0, x1, y0 + 5, col);
        }
    }

    // 3. Syntax-highlighted micro-code glyphs (preserving exact indentation & token hues).
    for row in first_row..end_row {
        let y0 = row_y(row);
        if y0 >= bh || y0 + 4 <= 0 {
            continue;
        }
        let cells = doc.row_cells(row);
        for (col_idx, &cell) in cells.iter().enumerate() {
            if cell == 0 {
                continue;
            }
            let x = CODE_LEFT_PX + col_idx as u32;
            if x >= CODE_RIGHT_PX {
                break;
            }
            let color_slot = ((cell >> 3) as usize).min(SYNTAX_SLOT_COUNT - 1);
            let glyph_kind = cell & 0x07;
            let base = colors.syntax_lut[color_slot];
            let soft = [
                base[0],
                base[1],
                base[2],
                ((u32::from(base[3]) * 150) / 255) as u8,
            ];
            let (dy_start, dy_end, top_soft) = match glyph_kind {
                4 => (0i32, 4i32, false), // tall uppercase / digits / brackets
                3 => (0i32, 4i32, true),  // ascender / non-ASCII
                2 => (1i32, 4i32, false), // lowercase x-height
                _ => (2i32, 4i32, true),  // punctuation / operators
            };
            for dy in dy_start..dy_end {
                let py = y0 + dy;
                if py < 0 || py >= bh {
                    continue;
                }
                let px_color = if top_soft && dy == dy_start {
                    soft
                } else {
                    base
                };
                let idx = ((py as u32 * BITMAP_W + x) as usize) * 4;
                blend_px(&mut buf, idx, px_color);
            }
        }
    }

    // 4. Right-edge overview ruler aligned to the rendered code span when the file fits inside
    // the minimap, and across the full minimap height for taller files so markers anywhere in
    // the file stay visible and align with click-to-jump coordinates.
    let doc_lines = doc.line_count.max(1);
    let content_px = (doc.stored_rows as u32).saturating_mul(ROW_PITCH_PX);
    let ruler_span_px = content_px.min(bitmap_h);
    let ruler_y = |line: usize| -> i32 {
        if content_px <= bitmap_h {
            ((doc.line_to_row(line) as u32).saturating_mul(ROW_PITCH_PX))
                .min(bitmap_h.saturating_sub(4)) as i32
        } else if doc_lines <= 1 {
            0
        } else {
            let clamped = line.min(doc_lines - 1);
            let frac = clamped as f32 / (doc_lines - 1) as f32;
            (frac * (ruler_span_px.saturating_sub(4) as f32)).round() as i32
        }
    };

    for span in &markers.find_spans {
        let y = ruler_y(span.line);
        let col = if span.is_active {
            colors.ruler_find_active
        } else {
            colors.ruler_find
        };
        fill_rect_blend(
            &mut buf,
            BITMAP_W,
            bitmap_h,
            RULER_LEFT_PX as i32,
            y,
            RULER_RIGHT_PX as i32,
            y + 3,
            col,
        );
    }
    for &line in &markers.warn_lines {
        let y = ruler_y(line);
        fill_rect_blend(
            &mut buf,
            BITMAP_W,
            bitmap_h,
            RULER_LEFT_PX as i32,
            y,
            RULER_RIGHT_PX as i32,
            y + 4,
            colors.ruler_warn,
        );
    }
    for &line in &markers.error_lines {
        let y = ruler_y(line);
        fill_rect_blend(
            &mut buf,
            BITMAP_W,
            bitmap_h,
            RULER_LEFT_PX as i32,
            y,
            RULER_RIGHT_PX as i32,
            y + 4,
            colors.ruler_error,
        );
    }
    let cy = ruler_y(markers.caret_line);
    fill_rect_blend(
        &mut buf,
        BITMAP_W,
        bitmap_h,
        RULER_LEFT_PX as i32 - 2,
        cy,
        RULER_RIGHT_PX as i32,
        cy + 3,
        colors.ruler_caret,
    );

    buf
}
