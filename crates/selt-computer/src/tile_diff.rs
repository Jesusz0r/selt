//! Scale-invariant adaptive `TileGrid` visual diff, background-noise masking,
//! and foveated delta-crop planning for Web and Desktop surfaces.
//!
//! Works from mobile 390px viewports to 5K/6K displays in constant O(1) per-frame work:
//! - Picks an adaptive tile size targeting ~640 tiles across the surface (`32..=128` px).
//! - Samples an 8×8 grid per tile (quantized top-5 bits per RGB channel to ignore 1-LSB jitter).
//! - Exploits `dirty_rects` when supplied by CEF/ScreenCaptureKit to skip untouched regions.
//! - Masks periodic background animations (60fps spinners, video, blinking carets) automatically
//!   so causal settle never stalls and foveated crops ignore background noise.

use crate::protocol::{FOVEATED_MAX_AREA_PCT, ScreenRect};

const TARGET_TILE_COUNT: u64 = 640;
const MIN_TILE_PX: u32 = 32;
const MAX_TILE_PX: u32 = 128;
const NOISE_WINDOW_MS: u64 = 500;
const NOISE_FLIP_THRESHOLD: u16 = 4;
const NOISE_COOLDOWN_MS: u64 = 1_200;
const FOVEATED_PAD_PX: u32 = 48;
const FOVEATED_MIN_DIM: u32 = 64;

/// Output of a single frame update into `TileGrid`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TileDiffSummary {
    /// Total tiles whose perceptual hash changed in this frame (including noise tiles).
    pub raw_changed_tiles: u32,
    /// Changed tiles after excluding automatically masked periodic-noise tiles.
    pub signal_changed_tiles: u32,
    /// Bounding box in framebuffer pixel coordinates of all non-noise changed tiles.
    pub signal_changed_bbox: Option<ScreenRect>,
    /// Number of tiles currently classified as periodic background noise.
    pub masked_noise_tiles: u32,
    /// `true` if this was the initial frame or a surface resize (full baseline).
    pub full_reset: bool,
}

/// Decision for foveated vision capture after an action or batch completes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FoveatedDecision {
    /// No meaningful non-noise visual change occurred.
    Unchanged,
    /// Changed region is small enough (<= 45% area) to crop with padding instead of sending full screen.
    Crop(ScreenRect),
    /// Changed region exceeds foveated threshold (> 45% area); capture full viewport.
    FullViewport,
}

#[derive(Clone, Copy, Debug, Default)]
struct TileSlot {
    hash: u64,
    window_start_ms: u64,
    flips_in_window: u16,
    last_change_ms: u64,
    is_noise: bool,
}

/// Adaptive per-surface visual tile hash grid.
#[derive(Clone, Debug, Default)]
pub struct TileGrid {
    width: u32,
    height: u32,
    tile_px: u32,
    cols: u32,
    rows: u32,
    tiles: Vec<TileSlot>,
    initialized: bool,
    signal_paint_seq: u64,
    raw_paint_seq: u64,
    accumulated_signal_bbox: Option<ScreenRect>,
    batch_baseline_dims: (u32, u32),
    batch_baseline_hashes: Vec<u64>,
    scratch_visited: Vec<usize>,
}

/// Chooses an adaptive tile edge length (`32..=128`, multiple of 16) that keeps
/// the total tile count near ~640 across mobile, desktop, 2K, 4K, and 6K surfaces.
pub fn choose_tile_size(width: u32, height: u32) -> u32 {
    if width == 0 || height == 0 {
        return MIN_TILE_PX;
    }
    let area = (width as u64).saturating_mul(height as u64);
    let ideal = (area / TARGET_TILE_COUNT).isqrt() as u32;
    let clamped = ideal.clamp(MIN_TILE_PX, MAX_TILE_PX);
    // Round up to a multiple of 16 for clean alignment.
    let aligned = clamped.div_ceil(16) * 16;
    aligned.clamp(MIN_TILE_PX, MAX_TILE_PX)
}

#[inline]
fn hash_tile_rgba(rgba: &[u8], frame_w: u32, frame_h: u32, tx: u32, ty: u32, tile_px: u32) -> u64 {
    let x0 = tx.saturating_mul(tile_px);
    let y0 = ty.saturating_mul(tile_px);
    let x1 = x0.saturating_add(tile_px).min(frame_w);
    let y1 = y0.saturating_add(tile_px).min(frame_h);
    let stride = (tile_px / 8).clamp(4, 16) as usize;
    let row_bytes = (frame_w as usize).saturating_mul(4);

    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    let mut y = y0 as usize;
    let y_end = y1 as usize;
    let x_start = x0 as usize;
    let x_end = x1 as usize;
    while y < y_end {
        let row_off = y.saturating_mul(row_bytes);
        let mut x = x_start;
        while x < x_end {
            let idx = row_off.saturating_add(x.saturating_mul(4));
            if idx + 3 < rgba.len() {
                // Quantize top 5 bits of R/G/B to ignore subpixel/dithering jitter.
                let packed = (u64::from(rgba[idx] & 0xF8) << 16)
                    | (u64::from(rgba[idx + 1] & 0xF8) << 8)
                    | u64::from(rgba[idx + 2] & 0xF8);
                hash ^= packed;
                hash = hash.wrapping_mul(0x0000_0100_0000_01B3);
            }
            x += stride;
        }
        y += stride;
    }
    hash
}

impl TileGrid {
    pub fn new() -> Self {
        Self::default()
    }

    pub const fn signal_paint_seq(&self) -> u64 {
        self.signal_paint_seq
    }

    pub const fn raw_paint_seq(&self) -> u64 {
        self.raw_paint_seq
    }

    pub const fn tile_px(&self) -> u32 {
        self.tile_px
    }

    pub const fn dimensions(&self) -> (u32, u32) {
        (self.width, self.height)
    }

    /// Resets the accumulated signal bounding box at the start of an agent action or batch
    /// and snapshots per-tile hashes (~5 KB) so `finish_batch` can compute the exact net diff.
    pub fn reset_accumulated_bbox(&mut self) {
        self.accumulated_signal_bbox = None;
        if self.initialized {
            self.batch_baseline_dims = (self.width, self.height);
            self.batch_baseline_hashes.clear();
            self.batch_baseline_hashes
                .extend(self.tiles.iter().map(|t| t.hash));
        } else {
            self.batch_baseline_dims = (0, 0);
            self.batch_baseline_hashes.clear();
        }
    }

    /// Returns the union of all non-noise changed tile rectangles since `reset_accumulated_bbox()`.
    pub const fn accumulated_signal_bbox(&self) -> Option<ScreenRect> {
        self.accumulated_signal_bbox
    }

    /// Computes connected components (8-connected flood-fill) of all non-noise tiles whose
    /// current perceptual hash differs from the batch-start baseline, scaled into logical
    /// viewport coordinates `(viewport_w, viewport_h)`.
    ///
    /// Returns clusters sorted by tile count descending (largest visual change first).
    pub fn net_changed_clusters_logical(
        &self,
        viewport_w: u32,
        viewport_h: u32,
    ) -> Vec<(u32, ScreenRect)> {
        if !self.initialized
            || self.width == 0
            || self.height == 0
            || viewport_w == 0
            || viewport_h == 0
            || self.batch_baseline_dims != (self.width, self.height)
            || self.batch_baseline_hashes.len() != self.tiles.len()
        {
            return Vec::new();
        }
        let cols = self.cols as usize;
        let rows = self.rows as usize;
        let total = self.tiles.len();
        let mut changed = vec![false; total];
        let mut any_changed = false;
        for (slot, (&base_hash, is_changed)) in self
            .tiles
            .iter()
            .zip(self.batch_baseline_hashes.iter().zip(changed.iter_mut()))
        {
            if !slot.is_noise && slot.hash != base_hash {
                *is_changed = true;
                any_changed = true;
            }
        }
        if !any_changed {
            return Vec::new();
        }

        let sx = (self.width as f64 / viewport_w as f64).max(1.0);
        let sy = (self.height as f64 / viewport_h as f64).max(1.0);
        let mut visited = vec![false; total];
        let mut stack: Vec<(usize, usize)> = Vec::new();
        let mut clusters: Vec<(u32, ScreenRect)> = Vec::new();

        for start_y in 0..rows {
            for start_x in 0..cols {
                let start_idx = start_y * cols + start_x;
                if !changed[start_idx] || visited[start_idx] {
                    continue;
                }
                visited[start_idx] = true;
                stack.clear();
                stack.push((start_x, start_y));
                let mut min_tx = start_x;
                let mut max_tx = start_x;
                let mut min_ty = start_y;
                let mut max_ty = start_y;
                let mut tile_count = 0u32;

                while let Some((cx, cy)) = stack.pop() {
                    tile_count += 1;
                    min_tx = min_tx.min(cx);
                    max_tx = max_tx.max(cx);
                    min_ty = min_ty.min(cy);
                    max_ty = max_ty.max(cy);

                    let y_lo = cy.saturating_sub(1);
                    let y_hi = (cy + 1).min(rows - 1);
                    let x_lo = cx.saturating_sub(1);
                    let x_hi = (cx + 1).min(cols - 1);
                    for ny in y_lo..=y_hi {
                        for nx in x_lo..=x_hi {
                            let nidx = ny * cols + nx;
                            if changed[nidx] && !visited[nidx] {
                                visited[nidx] = true;
                                stack.push((nx, ny));
                            }
                        }
                    }
                }

                let px0 = (min_tx as u32).saturating_mul(self.tile_px);
                let py0 = (min_ty as u32).saturating_mul(self.tile_px);
                let px1 = ((max_tx as u32) + 1)
                    .saturating_mul(self.tile_px)
                    .min(self.width);
                let py1 = ((max_ty as u32) + 1)
                    .saturating_mul(self.tile_px)
                    .min(self.height);
                let lx0 = ((f64::from(px0) / sx).floor() as i32).clamp(0, viewport_w as i32);
                let ly0 = ((f64::from(py0) / sy).floor() as i32).clamp(0, viewport_h as i32);
                let lx1 = ((f64::from(px1) / sx).ceil() as i32).clamp(lx0, viewport_w as i32);
                let ly1 = ((f64::from(py1) / sy).ceil() as i32).clamp(ly0, viewport_h as i32);
                let rect = ScreenRect::new(lx0, ly0, (lx1 - lx0) as u32, (ly1 - ly0) as u32);
                if !rect.is_empty() {
                    clusters.push((tile_count, rect));
                }
            }
        }

        clusters.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| b.1.area().cmp(&a.1.area())));
        clusters
    }

    /// Plans the optimal foveated crop using the exact net diff since `reset_accumulated_bbox()`
    /// combined with connected-component clustering.
    pub fn plan_net_foveated_crop(&self, viewport_w: u32, viewport_h: u32) -> FoveatedDecision {
        let clusters = self.net_changed_clusters_logical(viewport_w, viewport_h);
        if clusters.is_empty() {
            if self.batch_baseline_dims != (self.width, self.height)
                && let Some(acc) = self.accumulated_signal_bbox
                && self.width > 0
                && self.height > 0
            {
                let sx = (self.width as f64 / viewport_w.max(1) as f64).max(1.0);
                let sy = (self.height as f64 / viewport_h.max(1) as f64).max(1.0);
                let lx0 = ((f64::from(acc.x) / sx).floor() as i32).clamp(0, viewport_w as i32);
                let ly0 = ((f64::from(acc.y) / sy).floor() as i32).clamp(0, viewport_h as i32);
                let lx1 =
                    ((f64::from(acc.right()) / sx).ceil() as i32).clamp(lx0, viewport_w as i32);
                let ly1 =
                    ((f64::from(acc.bottom()) / sy).ceil() as i32).clamp(ly0, viewport_h as i32);
                let scaled = ScreenRect::new(lx0, ly0, (lx1 - lx0) as u32, (ly1 - ly0) as u32);
                return plan_foveated_crop(
                    (!scaled.is_empty()).then_some(scaled),
                    viewport_w,
                    viewport_h,
                );
            }
            return FoveatedDecision::Unchanged;
        }

        let union_all = clusters
            .iter()
            .fold(ScreenRect::default(), |acc, (_, r)| acc.union(*r));
        let sum_cluster_areas: u64 = clusters.iter().map(|(_, r)| r.area()).sum();

        if clusters.len() == 1 || union_all.area() <= sum_cluster_areas.saturating_mul(2) {
            return plan_foveated_crop(Some(union_all), viewport_w, viewport_h);
        }

        let (_, primary_rect) = clusters[0];
        let primary_decision = plan_foveated_crop(Some(primary_rect), viewport_w, viewport_h);
        if matches!(primary_decision, FoveatedDecision::Crop(_)) {
            primary_decision
        } else {
            plan_foveated_crop(Some(union_all), viewport_w, viewport_h)
        }
    }

    /// Clears all grid state (e.g. on context swap or full session reset).
    pub fn clear(&mut self) {
        self.width = 0;
        self.height = 0;
        self.tile_px = 0;
        self.cols = 0;
        self.rows = 0;
        self.tiles.clear();
        self.initialized = false;
        self.signal_paint_seq = 0;
        self.raw_paint_seq = 0;
        self.accumulated_signal_bbox = None;
        self.batch_baseline_dims = (0, 0);
        self.batch_baseline_hashes.clear();
        self.scratch_visited.clear();
    }

    /// Updates tile hashes from an RGBA8 framebuffer. When `dirty_rects` is non-empty and
    /// dimensions match, only tiles intersecting `dirty_rects` are re-hashed.
    pub fn update_rgba(
        &mut self,
        width: u32,
        height: u32,
        rgba: &[u8],
        dirty_rects: &[[u32; 4]],
        now_ms: u64,
    ) -> TileDiffSummary {
        let expected_len = (width as usize)
            .saturating_mul(height as usize)
            .saturating_mul(4);
        if width == 0 || height == 0 || rgba.len() < expected_len {
            return TileDiffSummary::default();
        }

        self.raw_paint_seq = self.raw_paint_seq.saturating_add(1);
        let resized = !self.initialized || self.width != width || self.height != height;

        if resized {
            self.width = width;
            self.height = height;
            self.tile_px = choose_tile_size(width, height);
            self.cols = width.div_ceil(self.tile_px);
            self.rows = height.div_ceil(self.tile_px);
            let total = (self.cols as usize).saturating_mul(self.rows as usize);
            self.tiles.clear();
            self.tiles.resize(total, TileSlot::default());
            for ty in 0..self.rows {
                for tx in 0..self.cols {
                    let idx = (ty as usize) * (self.cols as usize) + (tx as usize);
                    self.tiles[idx] = TileSlot {
                        hash: hash_tile_rgba(rgba, width, height, tx, ty, self.tile_px),
                        window_start_ms: now_ms,
                        flips_in_window: 0,
                        last_change_ms: now_ms,
                        is_noise: false,
                    };
                }
            }
            self.initialized = true;
            self.signal_paint_seq = self.signal_paint_seq.saturating_add(1);
            let full_rect = ScreenRect::new(0, 0, width, height);
            self.accumulated_signal_bbox = Some(full_rect);
            return TileDiffSummary {
                raw_changed_tiles: total as u32,
                signal_changed_tiles: total as u32,
                signal_changed_bbox: Some(full_rect),
                masked_noise_tiles: 0,
                full_reset: true,
            };
        }

        // Cool down old noise tiles that stopped flipping.
        let mut masked_noise_tiles = 0u32;
        for slot in &mut self.tiles {
            if slot.is_noise && now_ms.saturating_sub(slot.last_change_ms) >= NOISE_COOLDOWN_MS {
                slot.is_noise = false;
                slot.flips_in_window = 0;
            }
            if slot.is_noise {
                masked_noise_tiles += 1;
            }
        }

        let mut raw_changed = 0u32;
        let mut signal_changed = 0u32;
        let mut signal_bbox: Option<ScreenRect> = None;

        // First pass: identify changed tiles (either across dirty_rects or whole grid)
        // using reusable scratch storage so 60fps `on_paint` stays zero-allocation.
        self.scratch_visited.clear();
        if dirty_rects.is_empty() {
            for ty in 0..self.rows {
                for tx in 0..self.cols {
                    let idx = (ty as usize) * (self.cols as usize) + (tx as usize);
                    let new_hash = hash_tile_rgba(rgba, width, height, tx, ty, self.tile_px);
                    if self.tiles[idx].hash != new_hash {
                        self.tiles[idx].hash = new_hash;
                        self.scratch_visited.push(idx);
                    }
                }
            }
        } else {
            for &[rx, ry, rw, rh] in dirty_rects {
                if rw == 0 || rh == 0 {
                    continue;
                }
                let tx0 = (rx / self.tile_px).min(self.cols.saturating_sub(1));
                let ty0 = (ry / self.tile_px).min(self.rows.saturating_sub(1));
                let tx1 = rx
                    .saturating_add(rw)
                    .saturating_sub(1)
                    .min(width.saturating_sub(1))
                    / self.tile_px;
                let ty1 = ry
                    .saturating_add(rh)
                    .saturating_sub(1)
                    .min(height.saturating_sub(1))
                    / self.tile_px;
                for ty in ty0..=ty1.min(self.rows.saturating_sub(1)) {
                    for tx in tx0..=tx1.min(self.cols.saturating_sub(1)) {
                        let idx = (ty as usize) * (self.cols as usize) + (tx as usize);
                        let new_hash = hash_tile_rgba(rgba, width, height, tx, ty, self.tile_px);
                        if self.tiles[idx].hash != new_hash {
                            self.tiles[idx].hash = new_hash;
                            self.scratch_visited.push(idx);
                        }
                    }
                }
            }
        }

        // Major transition (>50% of screen changed, e.g. navigation/scroll): do not treat as noise.
        let total_tiles = self.tiles.len().max(1);
        let major_transition = self.scratch_visited.len().saturating_mul(2) > total_tiles;

        for &idx in &self.scratch_visited {
            raw_changed += 1;
            let slot = &mut self.tiles[idx];
            if major_transition {
                if slot.is_noise {
                    masked_noise_tiles = masked_noise_tiles.saturating_sub(1);
                }
                slot.is_noise = false;
                slot.flips_in_window = 0;
                slot.window_start_ms = now_ms;
                slot.last_change_ms = now_ms;
            } else {
                if now_ms.saturating_sub(slot.window_start_ms) > NOISE_WINDOW_MS {
                    slot.window_start_ms = now_ms;
                    slot.flips_in_window = 1;
                } else {
                    slot.flips_in_window = slot.flips_in_window.saturating_add(1);
                }
                slot.last_change_ms = now_ms;
                if !slot.is_noise && slot.flips_in_window >= NOISE_FLIP_THRESHOLD {
                    slot.is_noise = true;
                    masked_noise_tiles += 1;
                }
            }

            if !slot.is_noise {
                signal_changed += 1;
                let tx = (idx as u32) % self.cols;
                let ty = (idx as u32) / self.cols;
                let x = tx.saturating_mul(self.tile_px);
                let y = ty.saturating_mul(self.tile_px);
                let w = self.tile_px.min(width.saturating_sub(x));
                let h = self.tile_px.min(height.saturating_sub(y));
                let rect = ScreenRect::new(x as i32, y as i32, w, h);
                signal_bbox = Some(match signal_bbox {
                    Some(prev) => prev.union(rect),
                    None => rect,
                });
            }
        }

        if signal_changed > 0 {
            self.signal_paint_seq = self.signal_paint_seq.saturating_add(1);
            if let Some(bbox) = signal_bbox {
                self.accumulated_signal_bbox = Some(match self.accumulated_signal_bbox {
                    Some(prev) => prev.union(bbox),
                    None => bbox,
                });
            }
        }

        TileDiffSummary {
            raw_changed_tiles: raw_changed,
            signal_changed_tiles: signal_changed,
            signal_changed_bbox: signal_bbox,
            masked_noise_tiles,
            full_reset: false,
        }
    }
}

/// Computes whether to send no image, a padded foveated crop, or the full viewport.
/// `changed_bbox` and `(viewport_w, viewport_h)` must be in the same coordinate space.
pub fn plan_foveated_crop(
    changed_bbox: Option<ScreenRect>,
    viewport_w: u32,
    viewport_h: u32,
) -> FoveatedDecision {
    if viewport_w == 0 || viewport_h == 0 {
        return FoveatedDecision::Unchanged;
    }
    let Some(raw) = changed_bbox else {
        return FoveatedDecision::Unchanged;
    };
    if raw.is_empty() {
        return FoveatedDecision::Unchanged;
    }
    let mut padded = raw.expand_clamped(FOVEATED_PAD_PX, viewport_w, viewport_h);
    if padded.is_empty() {
        return FoveatedDecision::Unchanged;
    }
    // Ensure a readable minimum crop window around tiny controls (e.g. checkboxes).
    if padded.width < FOVEATED_MIN_DIM && viewport_w >= FOVEATED_MIN_DIM {
        let extra = FOVEATED_MIN_DIM - padded.width;
        padded = padded.expand_clamped(extra.div_ceil(2), viewport_w, viewport_h);
    }
    if padded.height < FOVEATED_MIN_DIM && viewport_h >= FOVEATED_MIN_DIM {
        let extra = FOVEATED_MIN_DIM - padded.height;
        padded = padded.expand_clamped(extra.div_ceil(2), viewport_w, viewport_h);
    }
    let total_area = (viewport_w as u64).saturating_mul(viewport_h as u64);
    if total_area == 0 {
        return FoveatedDecision::Unchanged;
    }
    if padded.area().saturating_mul(100) <= total_area.saturating_mul(FOVEATED_MAX_AREA_PCT) {
        FoveatedDecision::Crop(padded)
    } else {
        FoveatedDecision::FullViewport
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn solid_rgba(w: u32, h: u32, r: u8, g: u8, b: u8) -> Vec<u8> {
        let mut buf = vec![0u8; (w as usize) * (h as usize) * 4];
        for px in buf.as_chunks_mut::<4>().0 {
            px[0] = r;
            px[1] = g;
            px[2] = b;
            px[3] = 255;
        }
        buf
    }

    fn paint_rect(buf: &mut [u8], w: u32, x0: u32, y0: u32, rw: u32, rh: u32, rgb: [u8; 3]) {
        for y in y0..(y0 + rh) {
            for x in x0..(x0 + rw) {
                let idx = ((y * w + x) as usize) * 4;
                buf[idx] = rgb[0];
                buf[idx + 1] = rgb[1];
                buf[idx + 2] = rgb[2];
                buf[idx + 3] = 255;
            }
        }
    }

    #[test]
    fn tile_size_scales_cleanly_from_mobile_to_6k() {
        assert_eq!(choose_tile_size(390, 844), 32);
        assert_eq!(choose_tile_size(1280, 800), 48);
        assert_eq!(choose_tile_size(2560, 1440), 80);
        assert_eq!(choose_tile_size(5120, 2880), 128);
        assert_eq!(choose_tile_size(6016, 3384), 128);
    }

    #[test]
    fn masks_60fps_spinner_noise_while_detecting_real_ui_change() {
        let (w, h) = (640, 480);
        let mut buf = solid_rgba(w, h, 240, 240, 240);
        let mut grid = TileGrid::new();
        let init = grid.update_rgba(w, h, &buf, &[], 0);
        assert!(init.full_reset);
        grid.reset_accumulated_bbox();

        // Simulate a 60fps spinner flipping in top-left (0..32, 0..32) every 16ms.
        for i in 1..=6u64 {
            let shade = ((i * 40) % 240) as u8;
            paint_rect(&mut buf, w, 4, 4, 24, 24, [shade, 80, 200]);
            let summary = grid.update_rgba(w, h, &buf, &[[0, 0, 32, 32]], i * 16);
            if i >= 4 {
                assert_eq!(
                    summary.signal_changed_tiles, 0,
                    "frame {i} should be masked as noise"
                );
                assert!(summary.masked_noise_tiles >= 1);
            }
        }

        // Now open a modal in the center while the spinner continues spinning.
        grid.reset_accumulated_bbox();
        paint_rect(&mut buf, w, 4, 4, 24, 24, [20, 180, 20]);
        paint_rect(&mut buf, w, 200, 140, 180, 120, [30, 40, 60]);
        let summary = grid.update_rgba(w, h, &buf, &[[0, 0, 32, 32], [200, 140, 180, 120]], 120);
        assert!(summary.signal_changed_tiles > 0);
        let bbox = summary.signal_changed_bbox.expect("modal bbox");
        assert!(
            bbox.x >= 160,
            "noise tile at (0,0) must not pollute bbox: {bbox:?}"
        );

        let foveated = plan_foveated_crop(grid.accumulated_signal_bbox(), w, h);
        match foveated {
            FoveatedDecision::Crop(crop) => {
                assert!(crop.area() < (u64::from(w) * u64::from(h)) / 2);
            }
            other => panic!("expected foveated crop for modal, got {other:?}"),
        }
    }

    #[test]
    fn large_change_falls_back_to_full_viewport() {
        let full = plan_foveated_crop(Some(ScreenRect::new(0, 0, 1000, 700)), 1280, 800);
        assert_eq!(full, FoveatedDecision::FullViewport);
        assert_eq!(
            plan_foveated_crop(None, 1280, 800),
            FoveatedDecision::Unchanged
        );
    }

    #[test]
    fn net_diff_eliminates_closed_modal_and_clusters_disjoint_2k_popover() {
        let (w, h) = (2560, 1440);
        let mut buf = solid_rgba(w, h, 15, 23, 42);
        let mut grid = TileGrid::new();
        grid.update_rgba(w, h, &buf, &[], 0);
        grid.reset_accumulated_bbox();

        // Tiny focus outline on top-left + big popover on top-right + transient center modal.
        paint_rect(&mut buf, w, 32, 20, 40, 24, [56, 189, 248]);
        paint_rect(&mut buf, w, 900, 500, 500, 400, [255, 255, 255]);
        paint_rect(&mut buf, w, 2180, 84, 340, 180, [30, 41, 59]);
        grid.update_rgba(w, h, &buf, &[], 50);

        // Transient center modal closes (pixels return to pre-batch baseline).
        paint_rect(&mut buf, w, 900, 500, 500, 400, [15, 23, 42]);
        grid.update_rgba(w, h, &buf, &[[900, 500, 500, 400]], 100);

        match grid.plan_net_foveated_crop(w, h) {
            FoveatedDecision::Crop(crop) => {
                assert!(
                    crop.x >= 2000,
                    "expected top-right popover crop, got {crop:?}"
                );
                assert!(
                    crop.width <= 550,
                    "expected tight popover crop, got {crop:?}"
                );
            }
            other => panic!("expected tight foveated crop, got {other:?}"),
        }
    }
}
