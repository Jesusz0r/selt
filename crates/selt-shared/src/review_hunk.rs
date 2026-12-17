//! Per-hunk Change Review patches (`v0.1.80:shared/review-hunk.ts`).
//!
//! Line numbers are 1-based; a pure insertion or deletion uses `end_line == 0`
//! where `start_line` is the 0-based insertion point (exact Monaco `ILineChange`
//! convention preserved 1:1).

use std::collections::HashMap;

use serde::{Deserialize, Serialize};

const FNV_OFFSET_BASIS: u32 = 0x811c_9dc5;
const FNV_PRIME: u32 = 0x0100_0193;
const SECOND_LANE_SEED: u32 = 0x9e37_79b9;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReviewHunkSpec {
    pub original_start_line_number: usize,
    pub original_end_line_number: usize,
    pub modified_start_line_number: usize,
    pub modified_end_line_number: usize,
    pub hash: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HunkDirection {
    Revert,
    Accept,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReviewHunkView {
    pub spec: ReviewHunkSpec,
    pub original_lines: Vec<String>,
    pub modified_lines: Vec<String>,
}

fn detect_eol(text: &str) -> Option<&'static str> {
    let bytes = text.as_bytes();
    let mut crlf = 0usize;
    let mut lf = 0usize;
    for (i, &b) in bytes.iter().enumerate() {
        if b != b'\n' {
            continue;
        }
        if i > 0 && bytes[i - 1] == b'\r' {
            crlf += 1;
        } else {
            lf += 1;
        }
    }
    if crlf == 0 && lf == 0 {
        None
    } else if crlf >= lf {
        Some("\r\n")
    } else {
        Some("\n")
    }
}

/// Split exactly like `v0.1.80` (`text.split(/\r\n|\n/)`): `""` is one empty line
/// and a trailing newline produces a trailing empty element so rejoining with
/// the same EOL preserves trailing newline presence.
pub fn split_review_lines(text: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let bytes = text.as_bytes();
    let mut start = 0usize;
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'\r' && i + 1 < bytes.len() && bytes[i + 1] == b'\n' {
            out.push(&text[start..i]);
            i += 2;
            start = i;
        } else if bytes[i] == b'\n' {
            out.push(&text[start..i]);
            i += 1;
            start = i;
        } else {
            i += 1;
        }
    }
    out.push(&text[start..]);
    out
}

fn slice_lines<'a>(
    lines: &[&'a str],
    start: usize,
    end: usize,
    side: &str,
) -> Result<Vec<&'a str>, String> {
    if end == 0 {
        if start > lines.len() {
            return Err(format!(
                "Invalid {side} insertion point {start} for {} lines",
                lines.len()
            ));
        }
        return Ok(Vec::new());
    }
    if start < 1 || start > end || end > lines.len() {
        return Err(format!(
            "Invalid {side} hunk bounds: {start}..{end} for {} lines",
            lines.len()
        ));
    }
    Ok(lines[start - 1..end].to_vec())
}

fn fnv_byte(hash: u32, byte: u8) -> u32 {
    (hash ^ u32::from(byte)).wrapping_mul(FNV_PRIME)
}

fn feed_u32(mut hash: u32, value: u32) -> u32 {
    hash = fnv_byte(hash, (value & 0xff) as u8);
    hash = fnv_byte(hash, ((value >> 8) & 0xff) as u8);
    hash = fnv_byte(hash, ((value >> 16) & 0xff) as u8);
    fnv_byte(hash, ((value >> 24) & 0xff) as u8)
}

/// FNV-1a over UTF-16 code units matching `v0.1.80:shared/review-hunk.ts` bit-for-bit.
fn feed_lines(hash: u32, lines: &[&str]) -> u32 {
    let mut next = feed_u32(hash, lines.len() as u32);
    for line in lines {
        if line.is_ascii() {
            next = feed_u32(next, line.len() as u32);
            for &b in line.as_bytes() {
                next = fnv_byte(next, b);
                next = fnv_byte(next, 0);
            }
        } else {
            let utf16_len = line.encode_utf16().count() as u32;
            next = feed_u32(next, utf16_len);
            for code in line.encode_utf16() {
                next = fnv_byte(next, (code & 0xff) as u8);
                next = fnv_byte(next, (code >> 8) as u8);
            }
        }
    }
    next
}

/// Dual-lane deterministic FNV-1a over both slices (1:1 `v0.1.80`).
pub fn compute_hunk_hash(original_lines: &[&str], modified_lines: &[&str]) -> String {
    let forward = feed_lines(feed_lines(FNV_OFFSET_BASIS, original_lines), modified_lines);
    let backward = feed_lines(
        feed_lines(FNV_OFFSET_BASIS ^ SECOND_LANE_SEED, modified_lines),
        original_lines,
    );
    format!("{forward:08x}{backward:08x}")
}

pub fn build_hunk_spec(
    baseline: &str,
    current: &str,
    original_start_line_number: usize,
    original_end_line_number: usize,
    modified_start_line_number: usize,
    modified_end_line_number: usize,
) -> Result<ReviewHunkSpec, String> {
    let orig_all = split_review_lines(baseline);
    let mod_all = split_review_lines(current);
    let original_lines = slice_lines(
        &orig_all,
        original_start_line_number,
        original_end_line_number,
        "original",
    )?;
    let modified_lines = slice_lines(
        &mod_all,
        modified_start_line_number,
        modified_end_line_number,
        "modified",
    )?;
    let hash = compute_hunk_hash(&original_lines, &modified_lines);
    Ok(ReviewHunkSpec {
        original_start_line_number,
        original_end_line_number,
        modified_start_line_number,
        modified_end_line_number,
        hash,
    })
}

fn replace_range<'a>(
    lines: &[&'a str],
    start: usize,
    end: usize,
    replacement: &[&'a str],
) -> Vec<&'a str> {
    let index = if end == 0 { start } else { start - 1 };
    let delete_count = if end == 0 { 0 } else { end - start + 1 };
    let mut next = Vec::with_capacity(lines.len() - delete_count + replacement.len());
    next.extend_from_slice(&lines[..index]);
    next.extend_from_slice(replacement);
    next.extend_from_slice(&lines[index + delete_count..]);
    next
}

/// Replay one hunk in either direction (`Revert` restores baseline slice into `current`,
/// `Accept` folds `current` slice into `baseline`). Fails closed on hash mismatch.
pub fn apply_hunk_replacement(
    baseline: &str,
    current: &str,
    hunk: &ReviewHunkSpec,
    direction: HunkDirection,
) -> Result<String, String> {
    let baseline_lines = split_review_lines(baseline);
    let current_lines = split_review_lines(current);
    let original_slice = slice_lines(
        &baseline_lines,
        hunk.original_start_line_number,
        hunk.original_end_line_number,
        "original",
    )?;
    let modified_slice = slice_lines(
        &current_lines,
        hunk.modified_start_line_number,
        hunk.modified_end_line_number,
        "modified",
    )?;
    if compute_hunk_hash(&original_slice, &modified_slice) != hunk.hash {
        return Err("Review hunk no longer matches the baseline/current content".to_string());
    }

    let reverting = direction == HunkDirection::Revert;
    let (target_text, source_text) = if reverting {
        (current, baseline)
    } else {
        (baseline, current)
    };
    let next_lines = if reverting {
        replace_range(
            &current_lines,
            hunk.modified_start_line_number,
            hunk.modified_end_line_number,
            &original_slice,
        )
    } else {
        replace_range(
            &baseline_lines,
            hunk.original_start_line_number,
            hunk.original_end_line_number,
            &modified_slice,
        )
    };
    let eol = detect_eol(target_text)
        .or_else(|| detect_eol(source_text))
        .unwrap_or("\n");
    Ok(next_lines.join(eol))
}

/// Compute contiguous changed hunks between `baseline` and `current` using
/// prefix/suffix trimming + linear-space O(ND) Myers diff over pre-interned
/// `u32` line IDs.
pub fn compute_review_hunks(baseline: &str, current: &str) -> Vec<ReviewHunkView> {
    if baseline == current {
        return Vec::new();
    }
    let a = split_review_lines(baseline);
    let b = split_review_lines(current);

    let mut prefix = 0usize;
    while prefix < a.len() && prefix < b.len() && a[prefix] == b[prefix] {
        prefix += 1;
    }
    let mut suffix = 0usize;
    while suffix + prefix < a.len()
        && suffix + prefix < b.len()
        && a[a.len() - 1 - suffix] == b[b.len() - 1 - suffix]
    {
        suffix += 1;
    }

    let a_mid = &a[prefix..a.len() - suffix];
    let b_mid = &b[prefix..b.len() - suffix];

    let pairs: Vec<(usize, usize)> = myers_matches(a_mid, b_mid)
        .into_iter()
        .map(|(i, j)| (prefix + i, prefix + j))
        .collect();

    let mut hunks = Vec::new();
    let mut prev_a = prefix;
    let mut prev_b = prefix;
    let sentinel = (a.len() - suffix, b.len() - suffix);

    for (match_a, match_b) in pairs.into_iter().chain(std::iter::once(sentinel)) {
        let orig_len = match_a.saturating_sub(prev_a);
        let mod_len = match_b.saturating_sub(prev_b);
        if orig_len > 0 || mod_len > 0 {
            let (os, oe) = if orig_len == 0 {
                (prev_a, 0)
            } else {
                (prev_a + 1, match_a)
            };
            let (ms, me) = if mod_len == 0 {
                (prev_b, 0)
            } else {
                (prev_b + 1, match_b)
            };
            let orig_slice = &a[prev_a..match_a];
            let mod_slice = &b[prev_b..match_b];
            let hash = compute_hunk_hash(orig_slice, mod_slice);
            hunks.push(ReviewHunkView {
                spec: ReviewHunkSpec {
                    original_start_line_number: os,
                    original_end_line_number: oe,
                    modified_start_line_number: ms,
                    modified_end_line_number: me,
                    hash,
                },
                original_lines: orig_slice.iter().map(|s| (*s).to_string()).collect(),
                modified_lines: mod_slice.iter().map(|s| (*s).to_string()).collect(),
            });
        }
        prev_a = match_a + 1;
        prev_b = match_b + 1;
    }

    hunks
}

/// Upper bound on half-edit-distance `d` per middle-snake search (exact up to
/// 16,384 changed lines in linear space; larger rewrites gracefully collapse the
/// remaining sub-span to one hunk without stalling the UI thread).
const MAX_MYERS_D: usize = 8_192;

struct MiddleSnake {
    x0: usize,
    y0: usize,
    x1: usize,
    y1: usize,
}

fn myers_matches<'a>(a: &[&'a str], b: &[&'a str]) -> Vec<(usize, usize)> {
    if a.is_empty() || b.is_empty() {
        return Vec::new();
    }
    let mut intern: HashMap<&'a str, u32> = HashMap::with_capacity(a.len().max(b.len()));
    let mut next_id = 0u32;
    let mut intern_slice = |slice: &[&'a str]| -> Vec<u32> {
        slice
            .iter()
            .map(|&line| {
                *intern.entry(line).or_insert_with(|| {
                    let id = next_id;
                    next_id += 1;
                    id
                })
            })
            .collect()
    };
    let a_ids = intern_slice(a);
    let b_ids = intern_slice(b);

    let max_d = (a_ids.len() + b_ids.len()).div_ceil(2).min(MAX_MYERS_D);
    let v_len = 2 * max_d + 3;
    let mut vf = vec![-1isize; v_len];
    let mut vb = vec![-1isize; v_len];
    let mut out = Vec::new();
    myers_recurse(
        &a_ids,
        &b_ids,
        0,
        a_ids.len(),
        0,
        b_ids.len(),
        &mut vf,
        &mut vb,
        &mut out,
    );
    out
}

#[allow(clippy::too_many_arguments)]
fn myers_recurse(
    a: &[u32],
    b: &[u32],
    mut start_a: usize,
    mut end_a: usize,
    mut start_b: usize,
    mut end_b: usize,
    vf: &mut [isize],
    vb: &mut [isize],
    out: &mut Vec<(usize, usize)>,
) {
    while start_a < end_a && start_b < end_b && a[start_a] == b[start_b] {
        out.push((start_a, start_b));
        start_a += 1;
        start_b += 1;
    }
    let mut suffix = 0usize;
    while start_a + suffix < end_a
        && start_b + suffix < end_b
        && a[end_a - 1 - suffix] == b[end_b - 1 - suffix]
    {
        suffix += 1;
    }
    end_a -= suffix;
    end_b -= suffix;

    if start_a < end_a
        && start_b < end_b
        && let Some(snake) = find_middle_snake(&a[start_a..end_a], &b[start_b..end_b], vf, vb)
    {
        myers_recurse(
            a,
            b,
            start_a,
            start_a + snake.x0,
            start_b,
            start_b + snake.y0,
            vf,
            vb,
            out,
        );
        for t in 0..(snake.x1 - snake.x0) {
            out.push((start_a + snake.x0 + t, start_b + snake.y0 + t));
        }
        myers_recurse(
            a,
            b,
            start_a + snake.x1,
            end_a,
            start_b + snake.y1,
            end_b,
            vf,
            vb,
            out,
        );
    }

    for k in 0..suffix {
        out.push((end_a + k, end_b + k));
    }
}

fn find_middle_snake(
    a: &[u32],
    b: &[u32],
    vf: &mut [isize],
    vb: &mut [isize],
) -> Option<MiddleSnake> {
    let n = a.len() as isize;
    let m = b.len() as isize;
    let max_d = (a.len() + b.len()).div_ceil(2).min(MAX_MYERS_D) as isize;
    let v_off = max_d + 1;
    let v_len = (2 * max_d + 3) as usize;
    vf[..v_len].fill(-1);
    vb[..v_len].fill(-1);

    let delta = n - m;
    let odd = (delta & 1) != 0;

    for d in 0..=max_d {
        let k_lo = if -d < -m {
            let shift = (-m) - (-d);
            -d + shift + (shift & 1)
        } else {
            -d
        };
        let k_hi = d.min(n);

        let mut k = k_lo;
        while k <= k_hi {
            let idx = (v_off + k) as usize;
            let x0 = if d == 0 {
                0
            } else {
                let down = if k == d { -1 } else { vf[idx + 1] };
                let right = if k == -d { -1 } else { vf[idx - 1] };
                if down < 0 && right < 0 {
                    vf[idx] = -1;
                    k += 2;
                    continue;
                }
                if right < 0 || (down >= 0 && right < down) {
                    down
                } else {
                    right + 1
                }
            };
            let y0 = x0 - k;
            if x0 > n || y0 > m {
                vf[idx] = -1;
                k += 2;
                continue;
            }
            let mut x = x0;
            let mut y = y0;
            while x < n && y < m && a[x as usize] == b[y as usize] {
                x += 1;
                y += 1;
            }
            vf[idx] = x;

            if odd {
                let c = delta - k;
                if c > -d && c < d {
                    let b_idx = (v_off + c) as usize;
                    let u = vb[b_idx];
                    if u >= 0 && x + u >= n {
                        return Some(MiddleSnake {
                            x0: x0 as usize,
                            y0: y0 as usize,
                            x1: x as usize,
                            y1: y as usize,
                        });
                    }
                }
            }
            k += 2;
        }

        let mut c = k_lo;
        while c <= k_hi {
            let idx = (v_off + c) as usize;
            let u0 = if d == 0 {
                0
            } else {
                let down = if c == d { -1 } else { vb[idx + 1] };
                let right = if c == -d { -1 } else { vb[idx - 1] };
                if down < 0 && right < 0 {
                    vb[idx] = -1;
                    c += 2;
                    continue;
                }
                if right < 0 || (down >= 0 && right < down) {
                    down
                } else {
                    right + 1
                }
            };
            let v0 = u0 - c;
            if u0 > n || v0 > m {
                vb[idx] = -1;
                c += 2;
                continue;
            }
            let mut u = u0;
            let mut v = v0;
            while u < n && v < m && a[(n - 1 - u) as usize] == b[(m - 1 - v) as usize] {
                u += 1;
                v += 1;
            }
            vb[idx] = u;

            if !odd {
                let k = delta - c;
                if k >= -d && k <= d {
                    let f_idx = (v_off + k) as usize;
                    let x = vf[f_idx];
                    if x >= 0 && x + u >= n {
                        return Some(MiddleSnake {
                            x0: (n - u) as usize,
                            y0: (m - v) as usize,
                            x1: (n - u0) as usize,
                            y1: (m - v0) as usize,
                        });
                    }
                }
            }
            c += 2;
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hunk_hash_frames_line_boundaries_distinctly() {
        assert_ne!(
            compute_hunk_hash(&["ab"], &[]),
            compute_hunk_hash(&["a", "b"], &[])
        );
        assert_eq!(
            compute_hunk_hash(&["hello"], &["world"]).len(),
            16,
            "dual-lane 32-bit FNV-1a produces 16 hex chars"
        );
    }

    #[test]
    fn compute_and_apply_hunks_accept_and_revert_round_trip() {
        let baseline = "line 1\nline 2\nline 3\nline 4\nline 5\n";
        let current = "line 1\nLINE TWO\nline 3\nline 4\ninserted\nline 5\n";

        let hunks = compute_review_hunks(baseline, current);
        assert_eq!(hunks.len(), 2);
        assert_eq!(hunks[0].spec.original_start_line_number, 2);
        assert_eq!(hunks[0].spec.original_end_line_number, 2);
        assert_eq!(hunks[1].spec.original_end_line_number, 0); // pure insertion

        // Accept first hunk into baseline.
        let next_base =
            apply_hunk_replacement(baseline, current, &hunks[0].spec, HunkDirection::Accept)
                .unwrap();
        assert_eq!(next_base, "line 1\nLINE TWO\nline 3\nline 4\nline 5\n");

        // Recomputing leaves only the second hunk.
        let rem = compute_review_hunks(&next_base, current);
        assert_eq!(rem.len(), 1);
        let final_base =
            apply_hunk_replacement(&next_base, current, &rem[0].spec, HunkDirection::Accept)
                .unwrap();
        assert_eq!(final_base, current);

        // Revert second hunk directly from current.
        let reverted_second =
            apply_hunk_replacement(baseline, current, &hunks[1].spec, HunkDirection::Revert)
                .unwrap();
        assert_eq!(
            reverted_second,
            "line 1\nLINE TWO\nline 3\nline 4\nline 5\n"
        );
    }

    #[test]
    fn stale_hunk_hash_fails_closed_and_preserves_crlf() {
        let baseline = "a\r\nb\r\nc\r\n";
        let current = "a\r\nB\r\nc\r\n";
        let hunks = compute_review_hunks(baseline, current);
        assert_eq!(hunks.len(), 1);

        let reverted =
            apply_hunk_replacement(baseline, current, &hunks[0].spec, HunkDirection::Revert)
                .unwrap();
        assert_eq!(reverted, baseline);

        let err = apply_hunk_replacement(
            baseline,
            "a\r\nCHANGED\r\nc\r\n",
            &hunks[0].spec,
            HunkDirection::Revert,
        )
        .unwrap_err();
        assert!(err.contains("no longer matches"));
    }

    #[test]
    fn ascii_fast_path_matches_utf16_reference_bit_for_bit() {
        fn ref_feed_lines(hash: u32, lines: &[&str]) -> u32 {
            let mut next = feed_u32(hash, lines.len() as u32);
            for line in lines {
                let utf16_len = line.encode_utf16().count() as u32;
                next = feed_u32(next, utf16_len);
                for code in line.encode_utf16() {
                    next = fnv_byte(next, (code & 0xff) as u8);
                    next = fnv_byte(next, (code >> 8) as u8);
                }
            }
            next
        }

        let cases: &[&[&str]] = &[
            &[],
            &[""],
            &["fn main() { println!(\"hello\"); }"],
            &["ascii line 1", "ascii line 2", "tabs\tand\x7fdel"],
            &["café naïve", "🚀 emoji surrogate", "plain ascii"],
        ];
        for lines in cases {
            assert_eq!(
                feed_lines(FNV_OFFSET_BASIS, lines),
                ref_feed_lines(FNV_OFFSET_BASIS, lines)
            );
        }
    }

    #[test]
    fn myers_matches_optimal_lcs_on_randomized_sequences() {
        fn dp_lcs_len(a: &[&str], b: &[&str]) -> usize {
            let m = a.len();
            let n = b.len();
            let mut dp = vec![0usize; (m + 1) * (n + 1)];
            let stride = n + 1;
            for i in (0..m).rev() {
                for j in (0..n).rev() {
                    dp[i * stride + j] = if a[i] == b[j] {
                        dp[(i + 1) * stride + (j + 1)] + 1
                    } else {
                        dp[(i + 1) * stride + j].max(dp[i * stride + (j + 1)])
                    };
                }
            }
            dp[0]
        }

        let alphabet = ["a", "b", "c", "d", "e", "f"];
        let mut seed = 0x9e37_79b9_7f4a_7c15u64;
        let mut next_u64 = || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed
        };

        for _ in 0..250 {
            let len_a = (next_u64() % 28) as usize;
            let len_b = (next_u64() % 28) as usize;
            let a: Vec<&str> = (0..len_a)
                .map(|_| alphabet[(next_u64() as usize) % alphabet.len()])
                .collect();
            let b: Vec<&str> = (0..len_b)
                .map(|_| alphabet[(next_u64() as usize) % alphabet.len()])
                .collect();

            let pairs = myers_matches(&a, &b);
            assert_eq!(pairs.len(), dp_lcs_len(&a, &b));
            let mut prev = None;
            for &(i, j) in &pairs {
                assert_eq!(a[i], b[j]);
                if let Some((pi, pj)) = prev {
                    assert!(i > pi && j > pj);
                }
                prev = Some((i, j));
            }

            // Verify accepting hunks one by one transforms baseline into current.
            let mut base_text = a.join("\n");
            let cur_text = b.join("\n");
            loop {
                let hunks = compute_review_hunks(&base_text, &cur_text);
                if hunks.is_empty() {
                    break;
                }
                base_text = apply_hunk_replacement(
                    &base_text,
                    &cur_text,
                    &hunks[0].spec,
                    HunkDirection::Accept,
                )
                .unwrap();
            }
            assert_eq!(base_text, cur_text);
        }
    }

    #[test]
    fn large_file_avoids_2000_line_collapse_cliff() {
        let mut base_lines: Vec<String> = (0..5_000).map(|i| format!("line-{i}")).collect();
        let mut cur_lines = base_lines.clone();
        cur_lines[5] = "changed-near-top".into();
        cur_lines[2_500] = "changed-in-middle".into();
        cur_lines.insert(4_995, "inserted-near-bottom".into());
        base_lines.push(String::new());
        cur_lines.push(String::new());

        let baseline = base_lines.join("\n");
        let current = cur_lines.join("\n");
        let hunks = compute_review_hunks(&baseline, &current);
        assert_eq!(hunks.len(), 3, "5k-line diff must yield 3 distinct hunks");
        assert_eq!(hunks[0].spec.original_start_line_number, 6);
        assert_eq!(hunks[1].spec.original_start_line_number, 2_501);
        assert_eq!(hunks[2].spec.original_end_line_number, 0);
    }
}
