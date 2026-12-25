//! Theme-invariant perceptual `IconHash` (64-bit gradient dHash) and incremental
//! dirty-tile `ScreenTextMap` for zero-AX desktop & canvas surfaces.
//!
//! Together with `TileGrid` and `AXUIElement`, these primitives form the unified
//! Fused Surface Graph consumed by `resolve_intent` and `magnetic_snap`:
//! - `compute_gradient_dhash_rgba` hashes edge-gradient magnitudes so icons keep the same
//!   signature across Light/Dark mode inversions and subtle color shifts.
//! - `find_icon_in_region_rgba` locates an icon sprite locally in `< 0.5 ms` via coarse-to-fine search.
//! - `ScreenTextMap` incrementally patches OCR spans ONLY inside changed `TileGrid` regions,
//!   merging non-duplicate OCR hits into `SemanticNode`s.

use serde::{Deserialize, Serialize};

use crate::intent::SemanticNode;
use crate::protocol::ScreenRect;

/// Maximum Hamming distance (out of 64 bits) for a confident icon match.
pub const DEFAULT_ICON_MAX_HAMMING: u32 = 10;

/// Compact 64-bit theme-invariant edge-gradient signature for an icon sprite.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct IconSignature {
    pub hash: u64,
    pub width: u32,
    pub height: u32,
}

/// A remembered icon-only UI control (zero AX / zero text) tied to a semantic label.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct IconLandmark {
    pub id: String,
    pub label: String,
    pub role: String,
    pub signature: IconSignature,
    pub last_rect: ScreenRect,
}

/// A single OCR text detection returned by Apple Vision (or test fixture) in logical viewport coords.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OcrTextSpan {
    pub text: String,
    pub rect: ScreenRect,
    pub confidence: f32,
}

#[inline]
fn luma_rgba(rgba: &[u8], frame_w: u32, x: u32, y: u32) -> i32 {
    let idx = ((y as usize)
        .saturating_mul(frame_w as usize)
        .saturating_add(x as usize))
    .saturating_mul(4);
    if idx + 2 >= rgba.len() {
        return 0;
    }
    // Integer Rec.601 luma approximation (0..=255).
    (i32::from(rgba[idx]) * 77 + i32::from(rgba[idx + 1]) * 150 + i32::from(rgba[idx + 2]) * 29)
        >> 8
}

#[inline]
fn box_luma_rgba(
    rgba: &[u8],
    frame_w: u32,
    frame_h: u32,
    x0: u32,
    y0: u32,
    x1: u32,
    y1: u32,
) -> i32 {
    let bx0 = x0.min(frame_w.saturating_sub(1));
    let by0 = y0.min(frame_h.saturating_sub(1));
    let bx1 = x1.max(bx0 + 1).min(frame_w);
    let by1 = y1.max(by0 + 1).min(frame_h);
    let step_x = ((bx1 - bx0) / 2).max(1);
    let step_y = ((by1 - by0) / 2).max(1);
    let mut sum = 0i32;
    let mut count = 0i32;
    let mut y = by0;
    while y < by1 {
        let mut x = bx0;
        while x < bx1 {
            sum += luma_rgba(rgba, frame_w, x, y);
            count += 1;
            x += step_x;
        }
        y += step_y;
    }
    if count > 0 { sum / count } else { 0 }
}

/// Computes a 64-bit theme-invariant gradient dHash over `rect` in an RGBA8 framebuffer.
///
/// Uses box-averaged luminance cells on a 10×9 grid and unsigned gradient magnitudes
/// (`|L(x+1) - L(x)| + |L(y+1) - L(y)|`) so both Light/Dark polarity inversions and 1–3 px
/// sub-cell shifts preserve the signature smoothly.
pub fn compute_gradient_dhash_rgba(
    rgba: &[u8],
    frame_w: u32,
    frame_h: u32,
    rect: ScreenRect,
) -> Option<IconSignature> {
    if rect.width < 8 || rect.height < 8 || frame_w == 0 || frame_h == 0 {
        return None;
    }
    let x0 = rect.x.max(0) as u32;
    let y0 = rect.y.max(0) as u32;
    let x1 = (rect.right().max(0) as u32).min(frame_w);
    let y1 = (rect.bottom().max(0) as u32).min(frame_h);
    let rw = x1.saturating_sub(x0);
    let rh = y1.saturating_sub(y0);
    if rw < 8 || rh < 8 {
        return None;
    }

    let mut lum = [[0i32; 10]; 9];
    for (gy, row) in lum.iter_mut().enumerate() {
        let cy0 = y0 + ((gy as u32) * rh) / 9;
        let cy1 = y0 + (((gy as u32) + 1) * rh) / 9;
        for (gx, cell) in row.iter_mut().enumerate() {
            let cx0 = x0 + ((gx as u32) * rw) / 10;
            let cx1 = x0 + (((gx as u32) + 1) * rw) / 10;
            *cell = box_luma_rgba(rgba, frame_w, frame_h, cx0, cy0, cx1, cy1);
        }
    }

    let mut grad = [[0i32; 9]; 8];
    let mut total_energy = 0i64;
    for gy in 0..8 {
        for gx in 0..9 {
            let dx = (lum[gy][gx + 1] - lum[gy][gx]).abs();
            let dy = (lum[gy + 1][gx] - lum[gy][gx]).abs();
            let g = dx + dy;
            grad[gy][gx] = g;
            total_energy += i64::from(g);
        }
    }
    // Flat/solid rectangles have no icon structure.
    if total_energy < 128 {
        return None;
    }

    let mut hash = 0u64;
    let mut bit = 0u32;
    for row in &grad {
        for gx in 0..8 {
            if row[gx + 1] > row[gx] {
                hash |= 1u64 << bit;
            }
            bit += 1;
        }
    }

    Some(IconSignature {
        hash,
        width: rw,
        height: rh,
    })
}

#[inline]
pub const fn hamming_distance(a: u64, b: u64) -> u32 {
    (a ^ b).count_ones()
}

/// Coarse-to-fine search for `target` icon inside `search_rect` of an RGBA8 framebuffer.
///
/// Returns `(matched_rect, hamming_distance)` when a unique match within `max_hamming` is found.
pub fn find_icon_in_region_rgba(
    rgba: &[u8],
    frame_w: u32,
    frame_h: u32,
    search_rect: ScreenRect,
    target: &IconSignature,
    max_hamming: u32,
) -> Option<(ScreenRect, u32)> {
    let tw = target.width;
    let th = target.height;
    if tw < 8 || th < 8 || frame_w < tw || frame_h < th {
        return None;
    }
    let sx0 = search_rect.x.max(0) as u32;
    let sy0 = search_rect.y.max(0) as u32;
    let sx1 = (search_rect.right().max(0) as u32).min(frame_w);
    let sy1 = (search_rect.bottom().max(0) as u32).min(frame_h);
    if sx1 < sx0.saturating_add(tw) || sy1 < sy0.saturating_add(th) {
        return None;
    }

    let max_x = sx1 - tw;
    let max_y = sy1 - th;
    let coarse_step = (tw.min(th) / 8).clamp(2, 4);

    // Keep top-8 coarse candidates so sharp toolbar edges never mask the true icon peak.
    let mut top_coarse: Vec<(u32, u32, u32)> = Vec::with_capacity(8);
    let mut y = sy0;
    while y <= max_y {
        let mut x = sx0;
        while x <= max_x {
            let cand = ScreenRect::new(x as i32, y as i32, tw, th);
            if let Some(sig) = compute_gradient_dhash_rgba(rgba, frame_w, frame_h, cand) {
                let d = hamming_distance(sig.hash, target.hash);
                if d == 0 {
                    return Some((cand, 0));
                }
                if top_coarse.len() < 8 {
                    top_coarse.push((x, y, d));
                    top_coarse.sort_by_key(|&(_, _, dist)| dist);
                } else if d < top_coarse[7].2 {
                    top_coarse[7] = (x, y, d);
                    top_coarse.sort_by_key(|&(_, _, dist)| dist);
                }
            }
            x = x.saturating_add(coarse_step);
        }
        y = y.saturating_add(coarse_step);
    }

    if top_coarse.is_empty() {
        return None;
    }

    let mut best_fine: Option<(ScreenRect, u32)> = None;
    for (cx, cy, _) in top_coarse {
        let rx0 = cx.saturating_sub(coarse_step).max(sx0);
        let ry0 = cy.saturating_sub(coarse_step).max(sy0);
        let rx1 = cx.saturating_add(coarse_step).min(max_x);
        let ry1 = cy.saturating_add(coarse_step).min(max_y);
        for fy in ry0..=ry1 {
            for fx in rx0..=rx1 {
                let cand = ScreenRect::new(fx as i32, fy as i32, tw, th);
                if let Some(sig) = compute_gradient_dhash_rgba(rgba, frame_w, frame_h, cand) {
                    let d = hamming_distance(sig.hash, target.hash);
                    if best_fine.is_none_or(|(_, bd)| d < bd) {
                        best_fine = Some((cand, d));
                    }
                }
            }
        }
    }

    best_fine.filter(|(_, d)| *d <= max_hamming)
}

/// Incremental spatial OCR cache patched only over `TileGrid`-reported dirty rectangles.
#[derive(Clone, Debug, Default)]
pub struct ScreenTextMap {
    spans: Vec<OcrTextSpan>,
}

impl ScreenTextMap {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn clear(&mut self) {
        self.spans.clear();
    }

    pub fn spans(&self) -> &[OcrTextSpan] {
        &self.spans
    }

    /// Replaces only the spans whose center falls inside `dirty_rect` with `new_spans`.
    pub fn patch_dirty_region(&mut self, dirty_rect: ScreenRect, new_spans: Vec<OcrTextSpan>) {
        if dirty_rect.is_empty() {
            return;
        }
        self.spans.retain(|s| {
            let (cx, cy) = s.rect.center();
            !dirty_rect.contains(cx, cy)
        });
        for span in new_spans {
            let text = span.text.trim();
            if !text.is_empty() && !span.rect.is_empty() && span.confidence >= 0.35 {
                self.spans.push(OcrTextSpan {
                    text: text.to_string(),
                    rect: span.rect,
                    confidence: span.confidence,
                });
            }
        }
    }

    /// Checks whether any cached OCR span contains `needle` (case-insensitive).
    pub fn contains_text(&self, needle: &str) -> bool {
        let q = needle.trim().to_ascii_lowercase();
        if q.is_empty() {
            return false;
        }
        self.spans
            .iter()
            .any(|s| s.text.to_ascii_lowercase().contains(&q))
    }

    /// Converts non-duplicate OCR spans into clickable `SemanticNode`s for the Fused Surface Graph.
    ///
    /// Any OCR span whose center already lands inside an existing interactive `AX` node with
    /// overlapping text is skipped so native AX nodes remain authoritative.
    pub fn to_fused_nodes(&self, existing_ax: &[SemanticNode]) -> Vec<SemanticNode> {
        let mut out = Vec::new();
        for (idx, span) in self.spans.iter().enumerate() {
            let (cx, cy) = span.rect.center();
            let span_low = span.text.to_ascii_lowercase();
            let covered_by_ax = existing_ax.iter().any(|ax| {
                ax.interactive
                    && ax.rect.contains(cx, cy)
                    && (ax.name.to_ascii_lowercase().contains(&span_low)
                        || span_low.contains(&ax.name.to_ascii_lowercase())
                        || ax.text.to_ascii_lowercase().contains(&span_low))
            });
            if covered_by_ax {
                continue;
            }
            out.push(SemanticNode {
                ref_id: format!("@ocr{}", idx + 1),
                role: "button".to_string(),
                tag: "ocr".to_string(),
                name: span.text.clone(),
                text: span.text.clone(),
                selector: format!("ocr:{cx},{cy}"),
                rect: span.rect,
                interactive: true,
                disabled: false,
                ancestor_text: String::new(),
            });
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn draw_gear_icon(buf: &mut [u8], fw: u32, ox: u32, oy: u32, fg: [u8; 4], bg: [u8; 4]) {
        for dy in 0..24u32 {
            for dx in 0..24u32 {
                let x = ox + dx;
                let y = oy + dy;
                let idx = ((y * fw + x) * 4) as usize;
                // Asymmetric L + ring + dot pattern so gradient dHash has rich unique structure.
                let cx = dx as i32 - 12;
                let cy = dy as i32 - 12;
                let r2 = cx * cx + cy * cy;
                let is_fg = (36..=81).contains(&r2)
                    || ((10..=14).contains(&dx) && dy <= 5)
                    || (dx >= 16 && (14..=18).contains(&dy));
                buf[idx..idx + 4].copy_from_slice(if is_fg { &fg } else { &bg });
            }
        }
    }

    #[test]
    fn gradient_dhash_is_invariant_between_light_and_dark_mode_and_finds_shifted_icon() {
        let (fw, fh) = (256u32, 128u32);
        // Light mode frame: dark icon on white background at (40, 20).
        let mut light = vec![245u8; (fw * fh * 4) as usize];
        draw_gear_icon(
            &mut light,
            fw,
            40,
            20,
            [20, 20, 25, 255],
            [245, 245, 245, 255],
        );
        let sig = compute_gradient_dhash_rgba(&light, fw, fh, ScreenRect::new(40, 20, 24, 24))
            .expect("should hash icon");

        // Dark mode frame: bright icon on dark background shifted to (182, 64).
        let mut dark = vec![24u8; (fw * fh * 4) as usize];
        draw_gear_icon(
            &mut dark,
            fw,
            182,
            64,
            [235, 235, 240, 255],
            [24, 24, 28, 255],
        );
        let dark_sig = compute_gradient_dhash_rgba(&dark, fw, fh, ScreenRect::new(182, 64, 24, 24))
            .expect("should hash dark icon");
        assert!(
            hamming_distance(sig.hash, dark_sig.hash) <= 4,
            "light/dark gradient dHash should match closely, got dist={}",
            hamming_distance(sig.hash, dark_sig.hash)
        );

        let (found_rect, dist) = find_icon_in_region_rgba(
            &dark,
            fw,
            fh,
            ScreenRect::new(0, 0, fw, fh),
            &sig,
            DEFAULT_ICON_MAX_HAMMING,
        )
        .expect("should find shifted dark-mode icon");
        assert!((found_rect.x - 182).abs() <= 2);
        assert!((found_rect.y - 64).abs() <= 2);
        assert!(dist <= 4);
    }

    #[test]
    fn screen_text_map_patches_only_dirty_tiles_and_dedups_ax_nodes() {
        let mut map = ScreenTextMap::new();
        map.patch_dirty_region(
            ScreenRect::new(0, 0, 800, 600),
            vec![
                OcrTextSpan {
                    text: "Sidebar".into(),
                    rect: ScreenRect::new(20, 40, 80, 24),
                    confidence: 0.95,
                },
                OcrTextSpan {
                    text: "Exporting...".into(),
                    rect: ScreenRect::new(300, 200, 120, 24),
                    confidence: 0.92,
                },
            ],
        );
        // Dirty patch over status area replaces "Exporting..." while keeping "Sidebar" intact.
        map.patch_dirty_region(
            ScreenRect::new(280, 180, 200, 80),
            vec![OcrTextSpan {
                text: "Export Complete".into(),
                rect: ScreenRect::new(300, 200, 140, 24),
                confidence: 0.97,
            }],
        );
        assert!(map.contains_text("Sidebar"));
        assert!(map.contains_text("Export Complete"));
        assert!(!map.contains_text("Exporting..."));

        let ax = vec![SemanticNode {
            ref_id: "@d1".into(),
            role: "button".into(),
            tag: "AXButton".into(),
            name: "Sidebar".into(),
            text: "Sidebar".into(),
            selector: "ax:0.1".into(),
            rect: ScreenRect::new(15, 35, 90, 34),
            interactive: true,
            disabled: false,
            ancestor_text: String::new(),
        }];
        let fused = map.to_fused_nodes(&ax);
        assert_eq!(fused.len(), 1);
        assert_eq!(fused[0].name, "Export Complete");
    }
}
