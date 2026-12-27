//! Minimal, zero-dependency ISO/IEC 18004 QR Code encoder (Byte mode, ECC Level L,
//! Versions 1–6, up to 134 UTF-8 bytes) for rendering scannable Remote Companion URLs
//! directly into Rune `Pixels`.

/// Byte-mode Level L specifications for Versions 1–6.
#[derive(Clone, Copy)]
struct VersionSpec {
    size: usize,
    total_data_codewords: usize,
    blocks: usize,
    ec_per_block: usize,
    align_center: Option<usize>,
}

const SPECS: [VersionSpec; 6] = [
    VersionSpec {
        size: 21,
        total_data_codewords: 19,
        blocks: 1,
        ec_per_block: 7,
        align_center: None,
    },
    VersionSpec {
        size: 25,
        total_data_codewords: 34,
        blocks: 1,
        ec_per_block: 10,
        align_center: Some(18),
    },
    VersionSpec {
        size: 29,
        total_data_codewords: 55,
        blocks: 1,
        ec_per_block: 15,
        align_center: Some(22),
    },
    VersionSpec {
        size: 33,
        total_data_codewords: 80,
        blocks: 1,
        ec_per_block: 20,
        align_center: Some(26),
    },
    VersionSpec {
        size: 37,
        total_data_codewords: 108,
        blocks: 1,
        ec_per_block: 26,
        align_center: Some(30),
    },
    VersionSpec {
        size: 41,
        total_data_codewords: 136,
        blocks: 2,
        ec_per_block: 18,
        align_center: Some(34),
    },
];

pub(crate) struct QrMatrix {
    pub(crate) size: usize,
    pub(crate) modules: Vec<bool>,
}

impl QrMatrix {
    pub(crate) fn get(&self, row: usize, col: usize) -> bool {
        self.modules[row * self.size + col]
    }
}

/// Encode `text` into a QR matrix (Byte mode, ECC Level L, Versions 1–6).
/// Returns `None` if `text` is empty or exceeds 134 UTF-8 bytes.
pub(crate) fn encode_qr(text: &str) -> Option<QrMatrix> {
    let bytes = text.as_bytes();
    if bytes.is_empty() {
        return None;
    }
    // 4-bit mode (0100) + 8-bit length + 8*N payload + 4-bit terminator = 2 + N codewords.
    let spec = SPECS
        .iter()
        .copied()
        .find(|s| bytes.len() + 2 <= s.total_data_codewords)?;

    let codewords = build_codewords(bytes, spec);
    let (base, is_func) = build_base_matrix(spec, &codewords);

    let mut best_penalty = u32::MAX;
    let mut best_modules = Vec::new();
    for mask in 0u8..8 {
        let mut candidate = apply_mask(&base, &is_func, spec.size, mask);
        write_format_bits(&mut candidate, spec.size, mask);
        let penalty = penalty_score(&candidate, spec.size);
        if penalty < best_penalty {
            best_penalty = penalty;
            best_modules = candidate;
        }
    }
    Some(QrMatrix {
        size: spec.size,
        modules: best_modules,
    })
}

/// Render `text` as an RGBA QR bitmap (`scale` pixels per module + 4-module white quiet zone).
pub(crate) fn qr_to_rgba(text: &str, scale: u32) -> Option<(u32, u32, Vec<u8>)> {
    let qr = encode_qr(text)?;
    let scale = scale.max(1) as usize;
    let quiet = 4usize;
    let total_mods = qr.size + quiet * 2;
    let dim = total_mods * scale;
    let mut rgba = vec![0xFFu8; dim * dim * 4];

    for mr in 0..qr.size {
        for mc in 0..qr.size {
            if !qr.get(mr, mc) {
                continue;
            }
            let py0 = (mr + quiet) * scale;
            let px0 = (mc + quiet) * scale;
            for dy in 0..scale {
                let row_off = (py0 + dy) * dim;
                for dx in 0..scale {
                    let idx = (row_off + px0 + dx) * 4;
                    rgba[idx] = 0x11;
                    rgba[idx + 1] = 0x12;
                    rgba[idx + 2] = 0x16;
                    rgba[idx + 3] = 0xFF;
                }
            }
        }
    }
    Some((dim as u32, dim as u32, rgba))
}

fn build_codewords(payload: &[u8], spec: VersionSpec) -> Vec<u8> {
    let mut bits: Vec<bool> = Vec::with_capacity(spec.total_data_codewords * 8);
    // Byte mode indicator: 0100
    push_bits(&mut bits, 0b0100, 4);
    // Character count indicator: 8 bits for Versions 1–9
    push_bits(&mut bits, payload.len() as u32, 8);
    for &b in payload {
        push_bits(&mut bits, b as u32, 8);
    }
    let capacity_bits = spec.total_data_codewords * 8;
    let terminator = (capacity_bits - bits.len()).min(4);
    push_bits(&mut bits, 0, terminator);
    while !bits.len().is_multiple_of(8) {
        bits.push(false);
    }
    let mut data: Vec<u8> = Vec::with_capacity(spec.total_data_codewords);
    for chunk in bits.as_chunks::<8>().0 {
        let mut byte = 0u8;
        for &bit in chunk {
            byte = (byte << 1) | u8::from(bit);
        }
        data.push(byte);
    }
    let mut pad_idx = 0usize;
    while data.len() < spec.total_data_codewords {
        data.push(if pad_idx.is_multiple_of(2) {
            0xEC
        } else {
            0x11
        });
        pad_idx += 1;
    }

    let block_data_len = spec.total_data_codewords / spec.blocks;
    let generator = rs_generator(spec.ec_per_block);
    let mut data_blocks: Vec<&[u8]> = Vec::with_capacity(spec.blocks);
    let mut ec_blocks: Vec<Vec<u8>> = Vec::with_capacity(spec.blocks);
    for b in 0..spec.blocks {
        let slice = &data[b * block_data_len..(b + 1) * block_data_len];
        data_blocks.push(slice);
        ec_blocks.push(rs_remainder(slice, &generator));
    }

    let mut out = Vec::with_capacity(spec.total_data_codewords + spec.blocks * spec.ec_per_block);
    for i in 0..block_data_len {
        for blk in &data_blocks {
            out.push(blk[i]);
        }
    }
    for i in 0..spec.ec_per_block {
        for blk in &ec_blocks {
            out.push(blk[i]);
        }
    }
    out
}

fn push_bits(out: &mut Vec<bool>, val: u32, count: usize) {
    for shift in (0..count).rev() {
        out.push(((val >> shift) & 1) != 0);
    }
}

fn gf_mul(mut a: u8, mut b: u8) -> u8 {
    let mut acc = 0u8;
    for _ in 0..8 {
        if (b & 1) != 0 {
            acc ^= a;
        }
        let hi = (a & 0x80) != 0;
        a <<= 1;
        if hi {
            a ^= 0x1D; // primitive polynomial x^8 + x^4 + x^3 + x^2 + 1 (0x11D)
        }
        b >>= 1;
    }
    acc
}

fn rs_generator(degree: usize) -> Vec<u8> {
    let mut poly = vec![0u8; degree];
    poly[degree - 1] = 1;
    let mut root = 1u8;
    for _ in 0..degree {
        for j in 0..degree {
            poly[j] = gf_mul(poly[j], root);
            if j + 1 < degree {
                poly[j] ^= poly[j + 1];
            }
        }
        root = gf_mul(root, 2);
    }
    poly
}

fn rs_remainder(data: &[u8], generator: &[u8]) -> Vec<u8> {
    let mut rem = vec![0u8; generator.len()];
    for &b in data {
        let factor = b ^ rem[0];
        rem.rotate_left(1);
        let last = rem.len() - 1;
        rem[last] = 0;
        for (slot, &g) in rem.iter_mut().zip(generator.iter()) {
            *slot ^= gf_mul(g, factor);
        }
    }
    rem
}

fn build_base_matrix(spec: VersionSpec, codewords: &[u8]) -> (Vec<bool>, Vec<bool>) {
    let n = spec.size;
    let mut mods = vec![false; n * n];
    let mut is_func = vec![false; n * n];

    let mut set_func = |r: usize, c: usize, dark: bool| {
        mods[r * n + c] = dark;
        is_func[r * n + c] = true;
    };

    // Finder patterns (7×7) + 1-module white separators.
    for (fr, fc) in [(0usize, 0usize), (0, n - 7), (n - 7, 0)] {
        for dr in -1isize..=7 {
            for dc in -1isize..=7 {
                let r = fr as isize + dr;
                let c = fc as isize + dc;
                if r < 0 || c < 0 || r >= n as isize || c >= n as isize {
                    continue;
                }
                let in_finder = (0..=6).contains(&dr) && (0..=6).contains(&dc);
                let dark = in_finder
                    && (dr == 0
                        || dr == 6
                        || dc == 0
                        || dc == 6
                        || ((2..=4).contains(&dr) && (2..=4).contains(&dc)));
                set_func(r as usize, c as usize, dark);
            }
        }
    }

    // Timing patterns on row 6 and col 6.
    for i in 8..(n - 8) {
        let dark = i.is_multiple_of(2);
        set_func(6, i, dark);
        set_func(i, 6, dark);
    }

    // Single alignment pattern for Versions 2–6.
    if let Some(center) = spec.align_center {
        for dr in -2isize..=2 {
            for dc in -2isize..=2 {
                let dist = dr.abs().max(dc.abs());
                let dark = dist == 2 || dist == 0;
                set_func(
                    (center as isize + dr) as usize,
                    (center as isize + dc) as usize,
                    dark,
                );
            }
        }
    }

    // Reserve format information areas (values written per mask later) + dark module.
    for i in 0..9 {
        if i != 6 {
            set_func(8, i, false);
            set_func(i, 8, false);
        }
    }
    for i in (n - 8)..n {
        set_func(8, i, false);
    }
    for i in (n - 7)..n {
        set_func(i, 8, false);
    }
    set_func(n - 8, 8, true); // Dark module (4*version + 9, 8)

    // Zig-zag bit placement.
    let total_bits = codewords.len() * 8;
    let mut bit_idx = 0usize;
    let mut col = n as isize - 1;
    let mut upward = true;
    while col >= 0 {
        if col == 6 {
            col -= 1;
        }
        for step in 0..n {
            let r = if upward { n - 1 - step } else { step };
            for offset in 0..2 {
                let c = col - offset;
                if c < 0 {
                    continue;
                }
                let idx = r * n + c as usize;
                if is_func[idx] {
                    continue;
                }
                let dark = if bit_idx < total_bits {
                    let byte = codewords[bit_idx / 8];
                    ((byte >> (7 - (bit_idx % 8))) & 1) != 0
                } else {
                    false
                };
                mods[idx] = dark;
                bit_idx += 1;
            }
        }
        upward = !upward;
        col -= 2;
    }

    (mods, is_func)
}

fn apply_mask(base: &[bool], is_func: &[bool], n: usize, mask: u8) -> Vec<bool> {
    let mut out = base.to_vec();
    for r in 0..n {
        for c in 0..n {
            let idx = r * n + c;
            if is_func[idx] {
                continue;
            }
            let invert = match mask {
                0 => (r + c).is_multiple_of(2),
                1 => r.is_multiple_of(2),
                2 => c.is_multiple_of(3),
                3 => (r + c).is_multiple_of(3),
                4 => (r / 2 + c / 3).is_multiple_of(2),
                5 => (r * c).is_multiple_of(2) && (r * c).is_multiple_of(3),
                6 => ((r * c) % 2 + (r * c) % 3).is_multiple_of(2),
                7 => ((r + c) % 2 + (r * c) % 3).is_multiple_of(2),
                _ => false,
            };
            if invert {
                out[idx] = !out[idx];
            }
        }
    }
    out
}

fn format_info_bits(mask: u8) -> u16 {
    // ECC Level L = 0b01
    let data = (0b01u16 << 3) | u16::from(mask & 0b111);
    let mut rem = data << 10;
    for shift in (0..5).rev() {
        if (rem & (1 << (shift + 10))) != 0 {
            rem ^= 0x537 << shift;
        }
    }
    ((data << 10) | rem) ^ 0x5412
}

fn write_format_bits(mods: &mut [bool], n: usize, mask: u8) {
    let bits = format_info_bits(mask);
    let bit = |pos: usize| ((bits >> pos) & 1) != 0;

    // Copy 1 around top-left finder.
    for i in 0..6 {
        mods[8 * n + i] = bit(14 - i);
    }
    mods[8 * n + 7] = bit(8);
    mods[8 * n + 8] = bit(7);
    mods[7 * n + 8] = bit(6);
    for i in 0..6 {
        mods[(5 - i) * n + 8] = bit(5 - i);
    }

    // Copy 2 across bottom-left and top-right.
    for i in 0..7 {
        mods[(n - 1 - i) * n + 8] = bit(14 - i);
    }
    for i in 0..8 {
        mods[8 * n + (n - 8 + i)] = bit(7 - i);
    }
}

fn penalty_score(mods: &[bool], n: usize) -> u32 {
    let mut score = 0u32;

    // Rule 1: 5+ consecutive same-color modules in rows and columns.
    for r in 0..n {
        let mut run_len = 1u32;
        for c in 1..n {
            if mods[r * n + c] == mods[r * n + c - 1] {
                run_len += 1;
            } else {
                if run_len >= 5 {
                    score += run_len - 2;
                }
                run_len = 1;
            }
        }
        if run_len >= 5 {
            score += run_len - 2;
        }
    }
    for c in 0..n {
        let mut run_len = 1u32;
        for r in 1..n {
            if mods[r * n + c] == mods[(r - 1) * n + c] {
                run_len += 1;
            } else {
                if run_len >= 5 {
                    score += run_len - 2;
                }
                run_len = 1;
            }
        }
        if run_len >= 5 {
            score += run_len - 2;
        }
    }

    // Rule 2: 2×2 blocks of same color.
    for r in 0..(n - 1) {
        for c in 0..(n - 1) {
            let v = mods[r * n + c];
            if v == mods[r * n + c + 1]
                && v == mods[(r + 1) * n + c]
                && v == mods[(r + 1) * n + c + 1]
            {
                score += 3;
            }
        }
    }

    // Rule 4: dark/light balance.
    let dark = mods.iter().filter(|&&m| m).count() as i32;
    let total = (n * n) as i32;
    let k = ((dark * 20 - total * 10).abs() / total) as u32;
    score += k * 10;
    score
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn format_info_bits_matches_iso_table_c1_for_level_l() {
        assert_eq!(format_info_bits(0), 0x77C4);
        assert_eq!(format_info_bits(1), 0x72F3);
        assert_eq!(format_info_bits(2), 0x7DAA);
        assert_eq!(format_info_bits(3), 0x789D);
    }

    #[test]
    fn encodes_tunnel_and_tailscale_urls_with_valid_finders_and_quiet_zone() {
        let url = "https://amber-forest-42.trycloudflare.com";
        let qr = encode_qr(url).expect("expected QR matrix for tunnel URL");
        assert_eq!(qr.size, 29); // Version 3 (41 bytes <= 53 byte capacity)

        // Verify top-left, top-right, and bottom-left finder corners + dark module.
        assert!(qr.get(0, 0));
        assert!(qr.get(3, 3));
        assert!(qr.get(0, qr.size - 1));
        assert!(qr.get(qr.size - 1, 0));
        assert!(qr.get(qr.size - 8, 8));

        let (w, h, rgba) = qr_to_rgba(url, 4).expect("expected RGBA QR");
        assert_eq!(w, (29 + 8) * 4);
        assert_eq!(h, (29 + 8) * 4);
        assert_eq!(rgba.len(), (w as usize) * (h as usize) * 4);
        // Top-left quiet zone pixel must be pure white.
        assert_eq!(&rgba[0..4], &[0xFF, 0xFF, 0xFF, 0xFF]);

        // Empty or oversized strings return None cleanly.
        assert!(encode_qr("").is_none());
        assert!(encode_qr(&"a".repeat(200)).is_none());
    }
}
