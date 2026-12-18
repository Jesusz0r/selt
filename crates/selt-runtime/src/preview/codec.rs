//! PNG/JPEG encoding and bounded RGBA cropping for Web Preview captures.

use std::io::Cursor;
use std::sync::OnceLock;

use selt_shared::web_preview::WebPreviewRect;

pub const DEFAULT_JPEG_QUALITY: u8 = 82;
pub const MAX_PREVIEW_FRAME_DIM: u32 = 4096;

/// Returns `width * height * 4` when both dimensions are in `1..=MAX_PREVIEW_FRAME_DIM`.
pub fn checked_rgba_len(width: u32, height: u32) -> Option<usize> {
    if width == 0 || height == 0 || width > MAX_PREVIEW_FRAME_DIM || height > MAX_PREVIEW_FRAME_DIM
    {
        return None;
    }
    (width as usize)
        .checked_mul(height as usize)
        .and_then(|px| px.checked_mul(4))
}

pub fn crop_rgba(
    width: u32,
    height: u32,
    rgba: &[u8],
    rect: WebPreviewRect,
) -> Result<(u32, u32, Vec<u8>), String> {
    let expected = (width as usize)
        .checked_mul(height as usize)
        .and_then(|px| px.checked_mul(4))
        .ok_or_else(|| "Preview framebuffer dimensions overflow".to_string())?;
    if rgba.len() != expected {
        return Err(format!(
            "Invalid RGBA buffer length: expected {expected}, got {}",
            rgba.len()
        ));
    }
    let x0 = rect.x.max(0).min(width as i32) as u32;
    let y0 = rect.y.max(0).min(height as i32) as u32;
    let x1 = rect
        .x
        .saturating_add(rect.width as i32)
        .max(0)
        .min(width as i32) as u32;
    let y1 = rect
        .y
        .saturating_add(rect.height as i32)
        .max(0)
        .min(height as i32) as u32;
    let cw = x1.saturating_sub(x0);
    let ch = y1.saturating_sub(y0);
    if cw == 0 || ch == 0 {
        return Err("Capture region is empty or outside the viewport".to_string());
    }

    let mut out = Vec::with_capacity((cw as usize) * (ch as usize) * 4);
    let row_bytes = (cw as usize) * 4;
    for row in y0..y1 {
        let start = ((row as usize) * (width as usize) + (x0 as usize)) * 4;
        out.extend_from_slice(&rgba[start..start + row_bytes]);
    }
    Ok((cw, ch, out))
}

/// Downscales an RGBA8 buffer to `target_width x target_height`.
/// Uses a fast 2x2 box average when dimensions are exact multiples of 2 and
/// bilinear sampling otherwise. Returns a copy unchanged if target is invalid
/// or not smaller than the source.
pub fn downscale_rgba(
    width: u32,
    height: u32,
    rgba: &[u8],
    target_width: u32,
    target_height: u32,
) -> (u32, u32, Vec<u8>) {
    let Some(expected) = (width as usize)
        .checked_mul(height as usize)
        .and_then(|px| px.checked_mul(4))
    else {
        return (width, height, rgba.to_vec());
    };
    if width == 0
        || height == 0
        || target_width == 0
        || target_height == 0
        || rgba.len() != expected
        || (target_width >= width && target_height >= height)
    {
        return (width, height, rgba.to_vec());
    }
    let tw = target_width.min(width) as usize;
    let th = target_height.min(height) as usize;
    let sw = width as usize;
    let sh = height as usize;
    let mut out = vec![0u8; tw * th * 4];

    if sw == tw * 2 && sh == th * 2 {
        let src_stride = sw * 4;
        for y in 0..th {
            let row0 = (y * 2) * src_stride;
            let row1 = row0 + src_stride;
            let dst_row = y * tw * 4;
            for x in 0..tw {
                let s00 = row0 + x * 8;
                let s01 = s00 + 4;
                let s10 = row1 + x * 8;
                let s11 = s10 + 4;
                let d = dst_row + x * 4;
                for c in 0..4 {
                    let sum = rgba[s00 + c] as u32
                        + rgba[s01 + c] as u32
                        + rgba[s10 + c] as u32
                        + rgba[s11 + c] as u32
                        + 2;
                    out[d + c] = (sum >> 2) as u8;
                }
            }
        }
        return (tw as u32, th as u32, out);
    }

    let x_ratio = sw as f32 / tw as f32;
    let y_ratio = sh as f32 / th as f32;
    for y in 0..th {
        let sy = ((y as f32 + 0.5) * y_ratio - 0.5).clamp(0.0, (sh - 1) as f32);
        let y0 = sy.floor() as usize;
        let y1 = (y0 + 1).min(sh - 1);
        let wy = sy - y0 as f32;
        let row0 = y0 * sw * 4;
        let row1 = y1 * sw * 4;
        let dst_row = y * tw * 4;
        for x in 0..tw {
            let sx = ((x as f32 + 0.5) * x_ratio - 0.5).clamp(0.0, (sw - 1) as f32);
            let x0 = sx.floor() as usize;
            let x1 = (x0 + 1).min(sw - 1);
            let wx = sx - x0 as f32;
            let w00 = (1.0 - wx) * (1.0 - wy);
            let w01 = wx * (1.0 - wy);
            let w10 = (1.0 - wx) * wy;
            let w11 = wx * wy;
            let s00 = row0 + x0 * 4;
            let s01 = row0 + x1 * 4;
            let s10 = row1 + x0 * 4;
            let s11 = row1 + x1 * 4;
            let d = dst_row + x * 4;
            for c in 0..4 {
                let v = rgba[s00 + c] as f32 * w00
                    + rgba[s01 + c] as f32 * w01
                    + rgba[s10 + c] as f32 * w10
                    + rgba[s11 + c] as f32 * w11;
                out[d + c] = v.round().clamp(0.0, 255.0) as u8;
            }
        }
    }
    (tw as u32, th as u32, out)
}

pub fn encode_png(width: u32, height: u32, rgba: &[u8]) -> Result<Vec<u8>, String> {
    if width == 0 || height == 0 {
        return Err("Cannot encode empty PNG image".to_string());
    }
    let expected = (width as usize)
        .checked_mul(height as usize)
        .and_then(|px| px.checked_mul(4))
        .ok_or_else(|| "PNG dimensions overflow".to_string())?;
    if rgba.len() != expected {
        return Err("Invalid RGBA buffer size for PNG encode".to_string());
    }
    let opaque = rgba.as_chunks::<4>().0.iter().all(|px| px[3] == 255);
    let mut out = Vec::with_capacity(expected / 4 + 1024);
    {
        let mut encoder = png::Encoder::new(Cursor::new(&mut out), width, height);
        encoder.set_depth(png::BitDepth::Eight);
        encoder.set_compression(png::Compression::Fast);
        encoder.set_filter(png::Filter::Sub);
        if opaque {
            encoder.set_color(png::ColorType::Rgb);
            let mut rgb = Vec::with_capacity((width as usize) * (height as usize) * 3);
            for px in rgba.as_chunks::<4>().0 {
                rgb.extend_from_slice(&px[..3]);
            }
            let mut writer = encoder
                .write_header()
                .map_err(|e| format!("PNG header failed: {e}"))?;
            writer
                .write_image_data(&rgb)
                .map_err(|e| format!("PNG write failed: {e}"))?;
        } else {
            encoder.set_color(png::ColorType::Rgba);
            let mut writer = encoder
                .write_header()
                .map_err(|e| format!("PNG header failed: {e}"))?;
            writer
                .write_image_data(rgba)
                .map_err(|e| format!("PNG write failed: {e}"))?;
        }
    }
    Ok(out)
}

/// Pure-Rust baseline 4:4:4 YCbCr JPEG encoder using standard ITU-R BT.601 conversion
/// and JPEG Annex K quantization & Huffman tables (zero extra crate dependencies).
pub fn encode_jpeg(width: u32, height: u32, rgba: &[u8], quality: u8) -> Result<Vec<u8>, String> {
    if width == 0 || height == 0 {
        return Err("Cannot encode empty JPEG image".to_string());
    }
    let expected = (width as usize)
        .checked_mul(height as usize)
        .and_then(|px| px.checked_mul(4))
        .ok_or_else(|| "JPEG dimensions overflow".to_string())?;
    if width > u16::MAX as u32 || height > u16::MAX as u32 {
        return Err("JPEG dimensions exceed 65535".to_string());
    }
    if rgba.len() != expected {
        return Err("Invalid RGBA buffer size for JPEG encode".to_string());
    }
    let q_scale = quality_scale(quality);
    let y_qtable = scale_qtable(&STD_LUMA_QTABLE, q_scale);
    let c_qtable = scale_qtable(&STD_CHROMA_QTABLE, q_scale);

    let mut out = Vec::with_capacity(expected / 4 + 1024);
    // SOI
    out.extend_from_slice(&[0xFF, 0xD8]);
    // APP0 JFIF
    out.extend_from_slice(&[
        0xFF, 0xE0, 0x00, 0x10, b'J', b'F', b'I', b'F', 0x00, 0x01, 0x01, 0x00, 0x00, 0x01, 0x00,
        0x01, 0x00, 0x00,
    ]);
    // DQT
    write_dqt(&mut out, 0, &y_qtable);
    write_dqt(&mut out, 1, &c_qtable);
    // SOF0 (Baseline DCT, 8-bit, 3 components YCbCr 1x1 4:4:4)
    out.extend_from_slice(&[
        0xFF,
        0xC0,
        0x00,
        17,
        8,
        (height >> 8) as u8,
        (height & 0xFF) as u8,
        (width >> 8) as u8,
        (width & 0xFF) as u8,
        3,
        1,
        0x11,
        0,
        2,
        0x11,
        1,
        3,
        0x11,
        1,
    ]);
    // DHT
    write_dht(&mut out, 0x00, &STD_DC_LUMA_BITS, &STD_DC_LUMA_VALS);
    write_dht(&mut out, 0x10, &STD_AC_LUMA_BITS, &STD_AC_LUMA_VALS);
    write_dht(&mut out, 0x01, &STD_DC_CHROMA_BITS, &STD_DC_CHROMA_VALS);
    write_dht(&mut out, 0x11, &STD_AC_CHROMA_BITS, &STD_AC_CHROMA_VALS);
    // SOS
    out.extend_from_slice(&[0xFF, 0xDA, 0x00, 12, 3, 1, 0x00, 2, 0x11, 3, 0x11, 0, 63, 0]);

    let (dc_luma, ac_luma, dc_chroma, ac_chroma) = std_huffman_tables();
    let y_inv_q = invert_qtable(&y_qtable);
    let c_inv_q = invert_qtable(&c_qtable);

    let mut bits = BitWriter::new(&mut out);
    let mut prev_dc = [0i32; 3];
    let w = width as usize;
    let h = height as usize;

    let mut by = 0usize;
    while by < h {
        let full_y = by + 8 <= h;
        let mut bx = 0usize;
        while bx < w {
            let mut y_block = [0.0f32; 64];
            let mut cb_block = [0.0f32; 64];
            let mut cr_block = [0.0f32; 64];
            if full_y && bx + 8 <= w {
                for py in 0..8 {
                    let row_idx = ((by + py) * w + bx) * 4;
                    let k_row = py * 8;
                    for px in 0..8 {
                        let idx = row_idx + px * 4;
                        let r = rgba[idx] as f32;
                        let g = rgba[idx + 1] as f32;
                        let b = rgba[idx + 2] as f32;
                        let k = k_row + px;
                        y_block[k] = (0.299 * r + 0.587 * g + 0.114 * b) - 128.0;
                        cb_block[k] = -0.168736 * r - 0.331264 * g + 0.5 * b;
                        cr_block[k] = 0.5 * r - 0.418688 * g - 0.081312 * b;
                    }
                }
            } else {
                for py in 0..8 {
                    let sy = (by + py).min(h - 1);
                    let row_base = sy * w;
                    let k_row = py * 8;
                    for px in 0..8 {
                        let sx = (bx + px).min(w - 1);
                        let idx = (row_base + sx) * 4;
                        let r = rgba[idx] as f32;
                        let g = rgba[idx + 1] as f32;
                        let b = rgba[idx + 2] as f32;
                        let k = k_row + px;
                        y_block[k] = (0.299 * r + 0.587 * g + 0.114 * b) - 128.0;
                        cb_block[k] = -0.168736 * r - 0.331264 * g + 0.5 * b;
                        cr_block[k] = 0.5 * r - 0.418688 * g - 0.081312 * b;
                    }
                }
            }
            encode_block(
                &y_block,
                &y_inv_q,
                &mut prev_dc[0],
                dc_luma,
                ac_luma,
                &mut bits,
            );
            encode_block(
                &cb_block,
                &c_inv_q,
                &mut prev_dc[1],
                dc_chroma,
                ac_chroma,
                &mut bits,
            );
            encode_block(
                &cr_block,
                &c_inv_q,
                &mut prev_dc[2],
                dc_chroma,
                ac_chroma,
                &mut bits,
            );
            bx += 8;
        }
        by += 8;
    }

    bits.flush();
    // EOI
    out.extend_from_slice(&[0xFF, 0xD9]);
    Ok(out)
}

fn quality_scale(quality: u8) -> u32 {
    let q = quality.clamp(1, 100) as u32;
    if q < 50 { 5000 / q } else { 200 - 2 * q }
}

fn scale_qtable(base: &[u8; 64], scale: u32) -> [u8; 64] {
    let mut out = [0u8; 64];
    for (i, &v) in base.iter().enumerate() {
        let scaled = ((v as u32 * scale + 50) / 100).clamp(1, 255);
        out[i] = scaled as u8;
    }
    out
}

fn write_dqt(out: &mut Vec<u8>, id: u8, table: &[u8; 64]) {
    out.extend_from_slice(&[0xFF, 0xDB, 0x00, 67, id]);
    for &zz in &ZIGZAG {
        out.push(table[zz]);
    }
}

fn write_dht(out: &mut Vec<u8>, tc_th: u8, bits: &[u8; 16], vals: &[u8]) {
    let len = 2 + 1 + 16 + vals.len();
    out.extend_from_slice(&[0xFF, 0xC4, (len >> 8) as u8, (len & 0xFF) as u8, tc_th]);
    out.extend_from_slice(bits);
    out.extend_from_slice(vals);
}

fn invert_qtable(qtable: &[u8; 64]) -> [f32; 64] {
    let mut out = [0.0f32; 64];
    for (i, &pos) in ZIGZAG.iter().enumerate() {
        out[i] = 1.0 / (qtable[pos] as f32);
    }
    out
}

fn std_huffman_tables() -> (
    &'static HuffmanTable,
    &'static HuffmanTable,
    &'static HuffmanTable,
    &'static HuffmanTable,
) {
    static TABLES: OnceLock<(HuffmanTable, HuffmanTable, HuffmanTable, HuffmanTable)> =
        OnceLock::new();
    let (dc_l, ac_l, dc_c, ac_c) = TABLES.get_or_init(|| {
        (
            HuffmanTable::build(&STD_DC_LUMA_BITS, &STD_DC_LUMA_VALS),
            HuffmanTable::build(&STD_AC_LUMA_BITS, &STD_AC_LUMA_VALS),
            HuffmanTable::build(&STD_DC_CHROMA_BITS, &STD_DC_CHROMA_VALS),
            HuffmanTable::build(&STD_AC_CHROMA_BITS, &STD_AC_CHROMA_VALS),
        )
    });
    (dc_l, ac_l, dc_c, ac_c)
}

fn encode_block(
    input: &[f32; 64],
    inv_q_zz: &[f32; 64],
    prev_dc: &mut i32,
    dc_tbl: &HuffmanTable,
    ac_tbl: &HuffmanTable,
    bits: &mut BitWriter<'_>,
) {
    let dct = fdct_8x8(input);
    let mut zz = [0i32; 64];
    for (i, &pos) in ZIGZAG.iter().enumerate() {
        zz[i] = (dct[pos] * inv_q_zz[i]).round() as i32;
    }

    let dc_diff = zz[0] - *prev_dc;
    *prev_dc = zz[0];
    if dc_diff == 0 {
        let (code, len) = dc_tbl.code(0);
        bits.write_bits(code, len);
    } else {
        let (cat, vbits) = category_bits(dc_diff);
        let (code, len) = dc_tbl.code(cat);
        bits.write_bits(code, len);
        bits.write_bits(vbits, cat);
    }

    let mut end = 63usize;
    while end > 0 && zz[end] == 0 {
        end -= 1;
    }
    let mut i = 1usize;
    while i <= end {
        let mut zero_run = 0u8;
        while i <= end && zz[i] == 0 {
            zero_run += 1;
            i += 1;
            if zero_run == 16 {
                let (code, len) = ac_tbl.code(0xF0);
                bits.write_bits(code, len);
                zero_run = 0;
            }
        }
        if i <= end {
            let (cat, vbits) = category_bits(zz[i]);
            let sym = (zero_run << 4) | cat;
            let (code, len) = ac_tbl.code(sym);
            bits.write_bits(code, len);
            bits.write_bits(vbits, cat);
            i += 1;
        }
    }
    if end < 63 {
        let (code, len) = ac_tbl.code(0x00);
        bits.write_bits(code, len);
    }
}

fn category_bits(val: i32) -> (u8, u16) {
    let abs = val.unsigned_abs();
    let cat = (32 - abs.leading_zeros()) as u8;
    let vbits = if val < 0 {
        ((val - 1) & ((1 << cat) - 1)) as u16
    } else {
        (val & ((1 << cat) - 1)) as u16
    };
    (cat, vbits)
}

fn fdct_cos_table() -> &'static [[f32; 8]; 8] {
    use std::f32::consts::{FRAC_1_SQRT_2, FRAC_PI_8};
    use std::sync::OnceLock;

    static TABLE: OnceLock<[[f32; 8]; 8]> = OnceLock::new();
    TABLE.get_or_init(|| {
        let mut table = [[0.0f32; 8]; 8];
        for (u, row) in table.iter_mut().enumerate() {
            let scale = 0.5 * if u == 0 { FRAC_1_SQRT_2 } else { 1.0 };
            for (x, cell) in row.iter_mut().enumerate() {
                let angle = ((2 * x + 1) * u) as f32 * (FRAC_PI_8 * 0.5);
                *cell = scale * angle.cos();
            }
        }
        table
    })
}

fn fdct_8x8(input: &[f32; 64]) -> [f32; 64] {
    let cos = fdct_cos_table();
    let mut temp = [0.0f32; 64];
    for row in 0..8 {
        let row_base = row * 8;
        for u in 0..8 {
            let cu = &cos[u];
            let mut sum = 0.0f32;
            for x in 0..8 {
                sum += input[row_base + x] * cu[x];
            }
            temp[row_base + u] = sum;
        }
    }
    let mut out = [0.0f32; 64];
    for col in 0..8 {
        for v in 0..8 {
            let cv = &cos[v];
            let mut sum = 0.0f32;
            for y in 0..8 {
                sum += temp[y * 8 + col] * cv[y];
            }
            out[v * 8 + col] = sum;
        }
    }
    out
}

struct HuffmanTable {
    codes: [(u16, u8); 256],
}

impl HuffmanTable {
    fn build(bits: &[u8; 16], vals: &[u8]) -> Self {
        let mut codes = [(0u16, 0u8); 256];
        let mut code: u32 = 0;
        let mut val_idx = 0usize;
        for (bit_len_idx, &count) in bits.iter().enumerate() {
            let bit_len = (bit_len_idx + 1) as u8;
            for _ in 0..count {
                if val_idx < vals.len() {
                    codes[vals[val_idx] as usize] = (code as u16, bit_len);
                    val_idx += 1;
                }
                code += 1;
            }
            code <<= 1;
        }
        Self { codes }
    }

    fn code(&self, sym: u8) -> (u16, u8) {
        self.codes[sym as usize]
    }
}

struct BitWriter<'a> {
    out: &'a mut Vec<u8>,
    acc: u32,
    count: u8,
}

impl<'a> BitWriter<'a> {
    fn new(out: &'a mut Vec<u8>) -> Self {
        Self {
            out,
            acc: 0,
            count: 0,
        }
    }

    fn write_bits(&mut self, value: u16, nbits: u8) {
        if nbits == 0 {
            return;
        }
        let mask = (1u32 << nbits) - 1;
        self.acc = (self.acc << nbits) | ((value as u32) & mask);
        self.count += nbits;
        while self.count >= 8 {
            self.count -= 8;
            let byte = ((self.acc >> self.count) & 0xFF) as u8;
            self.out.push(byte);
            if byte == 0xFF {
                self.out.push(0x00);
            }
        }
    }

    fn flush(&mut self) {
        if self.count > 0 {
            let pad = 8 - self.count;
            let fill = (1u16 << pad) - 1;
            self.write_bits(fill, pad);
        }
    }
}

const ZIGZAG: [usize; 64] = [
    0, 1, 8, 16, 9, 2, 3, 10, 17, 24, 32, 25, 18, 11, 4, 5, 12, 19, 26, 33, 40, 48, 41, 34, 27, 20,
    13, 6, 7, 14, 21, 28, 35, 42, 49, 56, 57, 50, 43, 36, 29, 22, 15, 23, 30, 37, 44, 51, 58, 59,
    52, 45, 38, 31, 39, 46, 53, 60, 61, 54, 47, 55, 62, 63,
];

const STD_LUMA_QTABLE: [u8; 64] = [
    16, 11, 10, 16, 24, 40, 51, 61, 12, 12, 14, 19, 26, 58, 60, 55, 14, 13, 16, 24, 40, 57, 69, 56,
    14, 17, 22, 29, 51, 87, 80, 62, 18, 22, 37, 56, 68, 109, 103, 77, 24, 35, 55, 64, 81, 104, 113,
    92, 49, 64, 78, 87, 103, 121, 120, 101, 72, 92, 95, 98, 112, 100, 103, 99,
];

const STD_CHROMA_QTABLE: [u8; 64] = [
    17, 18, 24, 47, 99, 99, 99, 99, 18, 21, 26, 66, 99, 99, 99, 99, 24, 26, 56, 99, 99, 99, 99, 99,
    47, 66, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99,
    99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99,
];

const STD_DC_LUMA_BITS: [u8; 16] = [0, 1, 5, 1, 1, 1, 1, 1, 1, 0, 0, 0, 0, 0, 0, 0];
const STD_DC_LUMA_VALS: [u8; 12] = [0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11];
const STD_DC_CHROMA_BITS: [u8; 16] = [0, 3, 1, 1, 1, 1, 1, 1, 1, 1, 1, 0, 0, 0, 0, 0];
const STD_DC_CHROMA_VALS: [u8; 12] = [0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11];

const STD_AC_LUMA_BITS: [u8; 16] = [0, 2, 1, 3, 3, 2, 4, 3, 5, 5, 4, 4, 0, 0, 1, 0x7d];
const STD_AC_LUMA_VALS: [u8; 162] = [
    0x01, 0x02, 0x03, 0x00, 0x04, 0x11, 0x05, 0x12, 0x21, 0x31, 0x41, 0x06, 0x13, 0x51, 0x61, 0x07,
    0x22, 0x71, 0x14, 0x32, 0x81, 0x91, 0xa1, 0x08, 0x23, 0x42, 0xb1, 0xc1, 0x15, 0x52, 0xd1, 0xf0,
    0x24, 0x33, 0x62, 0x72, 0x82, 0x09, 0x0a, 0x16, 0x17, 0x18, 0x19, 0x1a, 0x25, 0x26, 0x27, 0x28,
    0x29, 0x2a, 0x34, 0x35, 0x36, 0x37, 0x38, 0x39, 0x3a, 0x43, 0x44, 0x45, 0x46, 0x47, 0x48, 0x49,
    0x4a, 0x53, 0x54, 0x55, 0x56, 0x57, 0x58, 0x59, 0x5a, 0x63, 0x64, 0x65, 0x66, 0x67, 0x68, 0x69,
    0x6a, 0x73, 0x74, 0x75, 0x76, 0x77, 0x78, 0x79, 0x7a, 0x83, 0x84, 0x85, 0x86, 0x87, 0x88, 0x89,
    0x8a, 0x92, 0x93, 0x94, 0x95, 0x96, 0x97, 0x98, 0x99, 0x9a, 0xa2, 0xa3, 0xa4, 0xa5, 0xa6, 0xa7,
    0xa8, 0xa9, 0xaa, 0xb2, 0xb3, 0xb4, 0xb5, 0xb6, 0xb7, 0xb8, 0xb9, 0xba, 0xc2, 0xc3, 0xc4, 0xc5,
    0xc6, 0xc7, 0xc8, 0xc9, 0xca, 0xd2, 0xd3, 0xd4, 0xd5, 0xd6, 0xd7, 0xd8, 0xd9, 0xda, 0xe1, 0xe2,
    0xe3, 0xe4, 0xe5, 0xe6, 0xe7, 0xe8, 0xe9, 0xea, 0xf1, 0xf2, 0xf3, 0xf4, 0xf5, 0xf6, 0xf7, 0xf8,
    0xf9, 0xfa,
];

const STD_AC_CHROMA_BITS: [u8; 16] = [0, 2, 1, 2, 4, 4, 3, 4, 7, 5, 4, 4, 0, 1, 2, 0x77];
const STD_AC_CHROMA_VALS: [u8; 162] = [
    0x00, 0x01, 0x02, 0x03, 0x11, 0x04, 0x05, 0x21, 0x31, 0x06, 0x12, 0x41, 0x51, 0x07, 0x61, 0x71,
    0x13, 0x22, 0x32, 0x81, 0x08, 0x14, 0x42, 0x91, 0xa1, 0xb1, 0xc1, 0x09, 0x23, 0x33, 0x52, 0xf0,
    0x15, 0x62, 0x72, 0xd1, 0x0a, 0x16, 0x24, 0x34, 0xe1, 0x25, 0xf1, 0x17, 0x18, 0x19, 0x1a, 0x26,
    0x27, 0x28, 0x29, 0x2a, 0x35, 0x36, 0x37, 0x38, 0x39, 0x3a, 0x43, 0x44, 0x45, 0x46, 0x47, 0x48,
    0x49, 0x4a, 0x53, 0x54, 0x55, 0x56, 0x57, 0x58, 0x59, 0x5a, 0x63, 0x64, 0x65, 0x66, 0x67, 0x68,
    0x69, 0x6a, 0x73, 0x74, 0x75, 0x76, 0x77, 0x78, 0x79, 0x7a, 0x82, 0x83, 0x84, 0x85, 0x86, 0x87,
    0x88, 0x89, 0x8a, 0x92, 0x93, 0x94, 0x95, 0x96, 0x97, 0x98, 0x99, 0x9a, 0xa2, 0xa3, 0xa4, 0xa5,
    0xa6, 0xa7, 0xa8, 0xa9, 0xaa, 0xb2, 0xb3, 0xb4, 0xb5, 0xb6, 0xb7, 0xb8, 0xb9, 0xba, 0xc2, 0xc3,
    0xc4, 0xc5, 0xc6, 0xc7, 0xc8, 0xc9, 0xca, 0xd2, 0xd3, 0xd4, 0xd5, 0xd6, 0xd7, 0xd8, 0xd9, 0xda,
    0xe2, 0xe3, 0xe4, 0xe5, 0xe6, 0xe7, 0xe8, 0xe9, 0xea, 0xf2, 0xf3, 0xf4, 0xf5, 0xf6, 0xf7, 0xf8,
    0xf9, 0xfa,
];

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encodes_valid_png_and_jpeg_and_crops_bounds() {
        let mut rgba = vec![0u8; 32 * 24 * 4];
        for y in 0..24u32 {
            for x in 0..32u32 {
                let idx = ((y * 32 + x) * 4) as usize;
                rgba[idx] = (x * 8) as u8;
                rgba[idx + 1] = (y * 10) as u8;
                rgba[idx + 2] = 180;
                rgba[idx + 3] = 255;
            }
        }

        let (cw, ch, cropped) = crop_rgba(
            32,
            24,
            &rgba,
            WebPreviewRect {
                x: 4,
                y: 2,
                width: 16,
                height: 12,
            },
        )
        .unwrap();
        assert_eq!((cw, ch), (16, 12));

        let png_bytes = encode_png(cw, ch, &cropped).unwrap();
        let decoder = png::Decoder::new(Cursor::new(&png_bytes));
        let reader = decoder.read_info().unwrap();
        assert_eq!((reader.info().width, reader.info().height), (16, 12));

        let jpeg_bytes = encode_jpeg(cw, ch, &cropped, 85).unwrap();
        let mut jdec = zune_jpeg::JpegDecoder::new(Cursor::new(&jpeg_bytes));
        let pixels = jdec.decode().unwrap();
        let info = jdec.info().unwrap();
        assert_eq!((info.width, info.height), (16, 12));
        assert_eq!(pixels.len(), 16 * 12 * 3);
    }
}
