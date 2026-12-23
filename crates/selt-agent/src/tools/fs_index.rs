//! Always-fresh in-memory Trigram Inverted Index & Workspace File Cache for `selt-agent`.
//!
//! Architecture & mathematical foundations:
//! - **24-bit ASCII-lowercased trigrams** packed into `u32`, deduplicated per file in an
//!   L2-resident generation-stamped open-addressed table (`16_384` slots = 128 KiB, $O(1)$ clear
//!   between files, zero heap allocations per file).
//! - **Custom FxHash (`0x517cc1b727220a95`)** for `u32` trigram posting-list maps.
//! - **Hwang–Lin / Baeza–Yates galloping intersection** ($O(m \log(n/m))$) ordered by ascending
//!   document frequency $\text{df}(t)$, paired with a mathematically sound regex-to-trigram AST
//!   planner guaranteeing **zero false negatives**.
//! - **Always-fresh incremental sync**: verifies directory mtimes, `.gitignore` stamps, and
//!   parallel file stamps so external writes, unit-test edits, and `bash` mutations are never
//!   missed while unchanged files are never re-read.

use std::collections::HashMap;
use std::ffi::OsStr;
use std::fs::{self, File};
use std::hash::{BuildHasher, Hasher};
use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock, RwLock};
use std::time::{Duration, Instant};

use ignore::{WalkBuilder, WalkState};

use crate::permissions::is_blocked_selt_internal_path;
use crate::skills::{FileStamp, file_freshness_stamp, is_under_root};

pub(crate) const MAX_INDEX_FILES: usize = 16_384;
pub(crate) const MAX_INDEX_FILE_BYTES: u64 = 2 * 1024 * 1024;
const MAX_INDEX_TOTAL_BYTES: usize = 64 * 1024 * 1024;
const INDEX_BUILD_WALL_BUDGET: Duration = Duration::from_secs(2);
const BINARY_PROBE_BYTES: usize = 512;
const MAX_CACHED_WORKSPACES: usize = 4;

const TRIGRAM_TABLE_BITS: usize = 14;
const TRIGRAM_TABLE_SIZE: usize = 1 << TRIGRAM_TABLE_BITS;
const TRIGRAM_TABLE_MASK: usize = TRIGRAM_TABLE_SIZE - 1;
const TRIGRAM_TABLE_MAX_LOAD: usize = TRIGRAM_TABLE_SIZE / 2;

/// Fast non-cryptographic multiplicative hasher (FxHash) for integer & path index keys.
#[derive(Default, Clone, Copy)]
pub(crate) struct FxHasher {
    hash: u64,
}

impl FxHasher {
    const K: u64 = 0x517c_c1b7_2722_0a95;

    #[inline]
    fn add_word(&mut self, word: u64) {
        self.hash = (self.hash.rotate_left(5) ^ word).wrapping_mul(Self::K);
    }
}

impl Hasher for FxHasher {
    #[inline]
    fn finish(&self) -> u64 {
        self.hash
    }

    #[inline]
    fn write(&mut self, mut bytes: &[u8]) {
        while bytes.len() >= 8 {
            let chunk = u64::from_ne_bytes(bytes[..8].try_into().unwrap_or([0; 8]));
            self.add_word(chunk);
            bytes = &bytes[8..];
        }
        if bytes.len() >= 4 {
            let chunk = u32::from_ne_bytes(bytes[..4].try_into().unwrap_or([0; 4])) as u64;
            self.add_word(chunk);
            bytes = &bytes[4..];
        }
        for &b in bytes {
            self.add_word(b as u64);
        }
    }

    #[inline]
    fn write_u32(&mut self, i: u32) {
        self.add_word(i as u64);
    }

    #[inline]
    fn write_u64(&mut self, i: u64) {
        self.add_word(i);
    }

    #[inline]
    fn write_usize(&mut self, i: usize) {
        self.add_word(i as u64);
    }
}

#[derive(Default, Clone, Copy)]
pub(crate) struct FxBuildHasher;

impl BuildHasher for FxBuildHasher {
    type Hasher = FxHasher;

    #[inline]
    fn build_hasher(&self) -> Self::Hasher {
        FxHasher::default()
    }
}

pub(crate) type FxHashMap<K, V> = HashMap<K, V, FxBuildHasher>;

#[inline]
pub(crate) fn fx_hash_bytes(bytes: &[u8]) -> u64 {
    let mut h = FxHasher::default();
    h.write(bytes);
    h.finish()
}

#[inline]
fn fold_ascii_lower(b: u8) -> u8 {
    if b.is_ascii_uppercase() { b | 0x20 } else { b }
}

#[inline]
pub(crate) fn pack_trigram(b0: u8, b1: u8, b2: u8) -> u32 {
    ((fold_ascii_lower(b0) as u32) << 16)
        | ((fold_ascii_lower(b1) as u32) << 8)
        | (fold_ascii_lower(b2) as u32)
}

/// Per-worker reusable generation-stamped open-addressing table (128 KiB, L2-resident).
/// Clears in $O(1)$ time by bumping `generation` instead of zeroing memory.
pub(crate) struct TrigramScratch {
    slots: Vec<(u32, u32)>,
    generation: u32,
}

impl TrigramScratch {
    pub(crate) fn new() -> Self {
        Self {
            slots: vec![(0, 0); TRIGRAM_TABLE_SIZE],
            generation: 0,
        }
    }

    /// Extract unique 24-bit ASCII-lowercased trigrams from `bytes` into `out`.
    pub(crate) fn extract_unique(&mut self, bytes: &[u8], out: &mut Vec<u32>) {
        out.clear();
        if bytes.len() < 3 {
            return;
        }
        self.generation = self.generation.wrapping_add(1);
        if self.generation == 0 {
            self.slots.fill((0, 0));
            self.generation = 1;
        }
        let cur_gen = self.generation;
        let mut spilled = false;

        let mut prev0 = fold_ascii_lower(bytes[0]) as u32;
        let mut prev1 = fold_ascii_lower(bytes[1]) as u32;
        for &raw in &bytes[2..] {
            let cur = fold_ascii_lower(raw) as u32;
            let tri = (prev0 << 16) | (prev1 << 8) | cur;
            prev0 = prev1;
            prev1 = cur;

            if spilled {
                out.push(tri);
                continue;
            }
            let mut idx = (tri.wrapping_mul(0x9E37_79B1) >> (32 - TRIGRAM_TABLE_BITS)) as usize;
            loop {
                let (slot_key, slot_gen) = self.slots[idx];
                if slot_gen != cur_gen {
                    self.slots[idx] = (tri, cur_gen);
                    out.push(tri);
                    if out.len() >= TRIGRAM_TABLE_MAX_LOAD {
                        spilled = true;
                    }
                    break;
                }
                if slot_key == tri {
                    break;
                }
                idx = (idx + 1) & TRIGRAM_TABLE_MASK;
            }
        }

        if spilled {
            out.sort_unstable();
            out.dedup();
        } else {
            out.sort_unstable();
        }
    }
}

/// Sound regex-to-trigram query plan (guaranteed zero false negatives).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum TrigramQuery {
    /// Cannot narrow via trigrams; scan all indexed files.
    All,
    /// File must contain every trigram in the list.
    And(Vec<u32>),
    /// File must satisfy at least one branch (each branch is an AND of trigrams).
    Or(Vec<Vec<u32>>),
}

fn push_run_trigrams(run: &[u8], out: &mut Vec<u32>) {
    if run.len() < 3 {
        return;
    }
    for w in run.windows(3) {
        out.push(pack_trigram(w[0], w[1], w[2]));
    }
}

fn parse_quantifier_end(bytes: &[u8], pos: usize) -> Option<(usize, bool)> {
    match *bytes.get(pos)? {
        b'?' | b'*' => {
            let next = if bytes.get(pos + 1) == Some(&b'?') {
                pos + 2
            } else {
                pos + 1
            };
            Some((next, true))
        }
        b'+' => {
            let next = if bytes.get(pos + 1) == Some(&b'?') {
                pos + 2
            } else {
                pos + 1
            };
            Some((next, false))
        }
        b'{' => {
            let mut j = pos + 1;
            let start_num = j;
            while j < bytes.len() && bytes[j].is_ascii_digit() {
                j += 1;
            }
            if j == start_num {
                return None;
            }
            let min_rep: usize = std::str::from_utf8(&bytes[start_num..j])
                .ok()?
                .parse()
                .ok()?;
            if bytes.get(j) == Some(&b',') {
                j += 1;
                while j < bytes.len() && bytes[j].is_ascii_digit() {
                    j += 1;
                }
            }
            if bytes.get(j) != Some(&b'}') {
                return None;
            }
            let mut next = j + 1;
            if bytes.get(next) == Some(&b'?') {
                next += 1;
            }
            Some((next, min_rep == 0))
        }
        _ => None,
    }
}

fn pattern_uses_verbose_flag(pattern: &str) -> bool {
    selt_shared::regex_has_inline_flag(pattern, b'x', false)
}

fn pattern_may_be_case_insensitive(pattern: &str, case_insensitive: bool) -> bool {
    case_insensitive || selt_shared::regex_has_inline_flag(pattern, b'i', false)
}

/// True if `pattern` uses `\A`, `\z`, or inline `(?-m)` / `(?i-m)` that disable multiline mode.
pub(crate) fn pattern_disables_multiline(pattern: &str) -> bool {
    selt_shared::regex_disables_multiline(pattern)
}

/// Split `pattern` on top-level `|` alternations (ignoring `|` inside `(...)`, `[...]`, or `\|`).
fn split_top_level_alternations(pattern: &str) -> Vec<&str> {
    let bytes = pattern.as_bytes();
    let mut branches = Vec::new();
    let mut start = 0usize;
    let mut paren_depth = 0usize;
    let mut i = 0usize;
    while i < bytes.len() {
        match bytes[i] {
            b'\\' => {
                i = (i + 2).min(bytes.len());
                continue;
            }
            b'[' => {
                i = selt_shared::skip_regex_char_class(bytes, i);
                continue;
            }
            b'(' => paren_depth += 1,
            b')' => paren_depth = paren_depth.saturating_sub(1),
            b'|' if paren_depth == 0 => {
                branches.push(&pattern[start..i]);
                start = i + 1;
            }
            _ => {}
        }
        i += 1;
    }
    branches.push(&pattern[start..]);
    branches
}

fn find_matching_paren(bytes: &[u8], open_idx: usize) -> Option<usize> {
    let mut depth = 0usize;
    let mut i = open_idx;
    while i < bytes.len() {
        match bytes[i] {
            b'\\' => {
                i = (i + 2).min(bytes.len());
                continue;
            }
            b'[' => {
                i = selt_shared::skip_regex_char_class(bytes, i);
                continue;
            }
            b'(' => depth += 1,
            b')' => {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    return Some(i);
                }
            }
            _ => {}
        }
        i += 1;
    }
    None
}

fn extract_branch_trigrams(branch: &str, ci: bool) -> Vec<u32> {
    let bytes = branch.as_bytes();
    let mut trigrams = Vec::new();
    let mut run: Vec<u8> = Vec::new();
    let mut i = 0usize;

    while i < bytes.len() {
        let b = bytes[i];
        match b {
            b'\\' => {
                let Some(&esc) = bytes.get(i + 1) else {
                    break;
                };
                let lit = match esc {
                    b'n' => Some(b'\n'),
                    b'r' => Some(b'\r'),
                    b't' => Some(b'\t'),
                    b'.' | b'\\' | b'*' | b'+' | b'?' | b'(' | b')' | b'[' | b']' | b'{' | b'}'
                    | b'|' | b'^' | b'$' | b'/' | b'-' | b':' | b' ' => Some(esc),
                    _ => None,
                };
                let next_i = if matches!(esc, b'p' | b'P') {
                    if bytes.get(i + 2) == Some(&b'{') {
                        memchr::memchr(b'}', &bytes[i + 3..])
                            .map_or(bytes.len(), |off| i + 3 + off + 1)
                    } else {
                        // Single-letter Unicode class like `\pL`, `\PL`, `\pN`.
                        (i + 3).min(bytes.len())
                    }
                } else if matches!(esc, b'N' | b'o') && bytes.get(i + 2) == Some(&b'{') {
                    memchr::memchr(b'}', &bytes[i + 3..]).map_or(bytes.len(), |off| i + 3 + off + 1)
                } else if matches!(esc, b'x' | b'u' | b'U') {
                    if bytes.get(i + 2) == Some(&b'{') {
                        memchr::memchr(b'}', &bytes[i + 3..])
                            .map_or(bytes.len(), |off| i + 3 + off + 1)
                    } else {
                        let digits = match esc {
                            b'x' => 2,
                            b'u' => 4,
                            _ => 8,
                        };
                        (i + 2 + digits).min(bytes.len())
                    }
                } else {
                    (i + 2).min(bytes.len())
                };
                if let Some(ch) = lit {
                    if let Some((q_end, allows_zero)) = parse_quantifier_end(bytes, next_i) {
                        if allows_zero {
                            push_run_trigrams(&run, &mut trigrams);
                            run.clear();
                        } else {
                            run.push(ch);
                            push_run_trigrams(&run, &mut trigrams);
                            run.clear();
                            run.push(ch);
                        }
                        i = q_end;
                    } else {
                        run.push(ch);
                        i = next_i;
                    }
                } else {
                    push_run_trigrams(&run, &mut trigrams);
                    run.clear();
                    if let Some((q_end, _)) = parse_quantifier_end(bytes, next_i) {
                        i = q_end;
                    } else {
                        i = next_i;
                    }
                }
            }
            b'[' => {
                push_run_trigrams(&run, &mut trigrams);
                run.clear();
                let j = selt_shared::skip_regex_char_class(bytes, i);
                i = parse_quantifier_end(bytes, j).map_or(j, |(q_end, _)| q_end);
            }
            b'(' => {
                push_run_trigrams(&run, &mut trigrams);
                run.clear();
                let Some(close) = find_matching_paren(bytes, i) else {
                    break;
                };
                let after = close + 1;
                let (next_i, optional_group) =
                    parse_quantifier_end(bytes, after).unwrap_or((after, false));
                if !optional_group {
                    let inner = &branch[i + 1..close];
                    // Inline flag-only group like `(?i)` has no body; non-capturing `(?:...)`,
                    // flag-scoped `(?ims-U:...)`, named `(?P<name>...)` / `(?<name>...)`, or
                    // plain capturing `(...)` without top-level `|` is mandatory.
                    let body = if let Some(rest) = inner.strip_prefix("?:") {
                        Some(rest)
                    } else if let Some(rest) = inner
                        .strip_prefix("?P<")
                        .or_else(|| inner.strip_prefix("?<"))
                    {
                        rest.split_once('>').map(|(_, rhs)| rhs)
                    } else if let Some(rest) = inner.strip_prefix('?') {
                        rest.split_once(':').and_then(|(flags, rhs)| {
                            flags
                                .bytes()
                                .all(|f| {
                                    matches!(
                                        f,
                                        b'i' | b'm' | b's' | b'U' | b'u' | b'x' | b'R' | b'-'
                                    )
                                })
                                .then_some(rhs)
                        })
                    } else {
                        Some(inner)
                    };
                    if let Some(body_str) = body {
                        let sub_branches = split_top_level_alternations(body_str);
                        if sub_branches.len() == 1 {
                            trigrams.extend(extract_branch_trigrams(sub_branches[0], ci));
                        }
                    }
                }
                i = next_i;
            }
            b'.' | b'^' | b'$' | b'|' | b')' | b']' | b'?' | b'*' | b'+' | b'{' | b'}' => {
                push_run_trigrams(&run, &mut trigrams);
                run.clear();
                i = parse_quantifier_end(bytes, i + 1).map_or(i + 1, |(q_end, _)| q_end);
            }
            _ => {
                // Step by full UTF-8 scalar so quantifiers (`?`/`*`/`{0,n}`) after multi-byte
                // chars never emit partial leading bytes into `run`.
                let ch_len = branch[i..].chars().next().map_or(1, char::len_utf8);
                let next_i = (i + ch_len).min(bytes.len());
                // Under case-insensitive matching, non-ASCII chars may fold to different UTF-8
                // byte sequences (e.g. `É` <-> `é`), so break the literal run conservatively.
                if ci && b >= 0x80 {
                    push_run_trigrams(&run, &mut trigrams);
                    run.clear();
                    i = parse_quantifier_end(bytes, next_i).map_or(next_i, |(q_end, _)| q_end);
                    continue;
                }
                if let Some((q_end, allows_zero)) = parse_quantifier_end(bytes, next_i) {
                    if allows_zero {
                        push_run_trigrams(&run, &mut trigrams);
                        run.clear();
                    } else {
                        run.extend_from_slice(&bytes[i..next_i]);
                        push_run_trigrams(&run, &mut trigrams);
                        run.clear();
                        run.extend_from_slice(&bytes[i..next_i]);
                    }
                    i = q_end;
                } else {
                    run.extend_from_slice(&bytes[i..next_i]);
                    i = next_i;
                }
            }
        }
    }

    push_run_trigrams(&run, &mut trigrams);
    trigrams.sort_unstable();
    trigrams.dedup();
    trigrams
}

/// Extract a sound trigram query plan for `pattern`.
pub(crate) fn extract_trigram_query(pattern: &str, case_insensitive: bool) -> TrigramQuery {
    if pattern.len() < 3 || pattern_uses_verbose_flag(pattern) {
        return TrigramQuery::All;
    }
    let ci = pattern_may_be_case_insensitive(pattern, case_insensitive);
    let branches = split_top_level_alternations(pattern);
    if branches.len() == 1 {
        let tris = extract_branch_trigrams(branches[0], ci);
        if tris.is_empty() {
            TrigramQuery::All
        } else {
            TrigramQuery::And(tris)
        }
    } else {
        let mut all_branches = Vec::with_capacity(branches.len());
        for b in branches {
            let tris = extract_branch_trigrams(b, ci);
            if tris.is_empty() {
                return TrigramQuery::All;
            }
            all_branches.push(tris);
        }
        TrigramQuery::Or(all_branches)
    }
}

/// Exponential (galloping) lower-bound search in a sorted `u32` slice starting at `lo`.
/// Returns `(found, index)` in $O(\log(\text{dist}))$ comparisons.
#[inline]
fn gallop_search(slice: &[u32], lo: usize, target: u32) -> (bool, usize) {
    let n = slice.len();
    if lo >= n {
        return (false, n);
    }
    if slice[lo] >= target {
        return (slice[lo] == target, lo);
    }
    let mut step = 1usize;
    let mut prev = lo;
    let mut cur = lo + 1;
    while cur < n && slice[cur] < target {
        prev = cur;
        step <<= 1;
        cur = lo.saturating_add(step).min(n);
    }
    if cur < n && slice[cur] == target {
        return (true, cur);
    }
    let hi = cur.min(n);
    match slice[prev..hi].binary_search(&target) {
        Ok(off) => (true, prev + off),
        Err(off) => (false, prev + off),
    }
}

/// Intersect sorted posting lists using Hwang–Lin / Baeza–Yates galloping intersection.
/// Lists are ordered by ascending cardinality so the rarest trigram drives candidate filtering.
pub(crate) fn intersect_posting_lists(lists: &[&[u32]]) -> Vec<u32> {
    if lists.is_empty() || lists.iter().any(|l| l.is_empty()) {
        return Vec::new();
    }
    if lists.len() == 1 {
        return lists[0].to_vec();
    }
    let mut ordered: Vec<&[u32]> = lists.to_vec();
    ordered.sort_unstable_by_key(|l| l.len());

    let mut acc: Vec<u32> = ordered[0].to_vec();
    let mut next_acc: Vec<u32> = Vec::with_capacity(acc.len());

    for &rhs in &ordered[1..] {
        next_acc.clear();
        if rhs.len() >= acc.len().saturating_mul(4) {
            let mut pos = 0usize;
            for &doc in &acc {
                let (found, next_pos) = gallop_search(rhs, pos, doc);
                pos = next_pos;
                if found {
                    next_acc.push(doc);
                    pos += 1;
                }
                if pos >= rhs.len() {
                    break;
                }
            }
        } else {
            let (mut i, mut j) = (0usize, 0usize);
            while i < acc.len() && j < rhs.len() {
                let a = acc[i];
                let b = rhs[j];
                if a == b {
                    next_acc.push(a);
                    i += 1;
                    j += 1;
                } else if a < b {
                    i += 1;
                } else {
                    j += 1;
                }
            }
        }
        std::mem::swap(&mut acc, &mut next_acc);
        if acc.is_empty() {
            break;
        }
    }
    acc
}

fn dir_freshness_stamp(path: &Path) -> Option<FileStamp> {
    FileStamp::for_dir(path)
}

#[derive(Debug, Clone)]
pub(crate) struct IndexedDoc {
    pub abs_path: PathBuf,
    pub rel_path: String,
    pub stamp: FileStamp,
    pub is_binary: bool,
    /// Strictly `stamp.len > MAX_INDEX_FILE_BYTES` (never overloaded with total-bytes budget).
    pub is_oversized: bool,
    /// True only when this doc's trigram postings were actually extracted (or doc is empty/binary/oversized).
    pub trigrams_indexed: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RefreshMode {
    /// Verify directory / `.gitignore` freshness only (zero per-file `stat`s, zero trigrams).
    PathsOnly,
    /// Verify directory + file stamps in place without reading contents or building trigrams
    /// unless trigrams are already built.
    StampsFresh,
    /// Ensure trigram postings are built and freshly delta-patched for all mutated files.
    TrigramsFresh,
}

pub(crate) struct WorkspaceIndex {
    pub root: PathBuf,
    pub complete: bool,
    pub trigrams_built: bool,
    pub docs: Vec<IndexedDoc>,
    dir_stamps: Vec<(PathBuf, Option<FileStamp>)>,
    gitignore_stamps: Vec<(PathBuf, Option<FileStamp>)>,
    postings: FxHashMap<u32, Vec<u32>>,
    doc_trigrams: Vec<Vec<u32>>,
}

impl WorkspaceIndex {
    /// Return sorted candidate `DocId`s matching `query`, or `None` if all docs must be scanned.
    pub(crate) fn query_candidates(&self, query: &TrigramQuery) -> Option<Vec<u32>> {
        match query {
            TrigramQuery::All => None,
            TrigramQuery::And(tris) => {
                let mut lists: Vec<&[u32]> = Vec::with_capacity(tris.len());
                for t in tris {
                    let Some(p) = self.postings.get(t) else {
                        return Some(Vec::new());
                    };
                    lists.push(p.as_slice());
                }
                Some(intersect_posting_lists(&lists))
            }
            TrigramQuery::Or(branches) => {
                let mut merged: Vec<u32> = Vec::new();
                for branch in branches {
                    let mut lists: Vec<&[u32]> = Vec::with_capacity(branch.len());
                    let mut possible = true;
                    for t in branch {
                        match self.postings.get(t) {
                            Some(p) => lists.push(p.as_slice()),
                            None => {
                                possible = false;
                                break;
                            }
                        }
                    }
                    if possible {
                        merged.extend(intersect_posting_lists(&lists));
                    }
                }
                merged.sort_unstable();
                merged.dedup();
                Some(merged)
            }
        }
    }

    /// Return the contiguous `docs` index range under canonical `target` (handling both
    /// workspace root, directory subtrees with `'/'` boundary, and exact single-file targets).
    pub(crate) fn doc_range_for_target(&self, target: &Path) -> std::ops::Range<usize> {
        if target == self.root {
            return 0..self.docs.len();
        }
        let Ok(rel) = target.strip_prefix(&self.root) else {
            return 0..self.docs.len();
        };
        let rel_cow = rel.to_string_lossy();
        let mut prefix = if rel_cow.as_bytes().contains(&b'\\') {
            rel_cow.replace('\\', "/")
        } else {
            rel_cow.into_owned()
        };
        if prefix.is_empty() {
            return 0..self.docs.len();
        }
        if target.is_file() {
            return match self
                .docs
                .binary_search_by(|d| d.rel_path.as_str().cmp(prefix.as_str()))
            {
                Ok(pos) => pos..(pos + 1),
                Err(_) => 0..0,
            };
        }
        if !prefix.ends_with('/') {
            prefix.push('/');
        }
        let lo = self
            .docs
            .partition_point(|d| d.rel_path.as_str() < prefix.as_str());
        let mut hi = lo;
        while hi < self.docs.len() && self.docs[hi].rel_path.starts_with(prefix.as_str()) {
            hi += 1;
        }
        lo..hi
    }

    fn dirs_or_ignores_changed(&self) -> bool {
        let now_secs = selt_shared::now_secs();
        for (dir, old) in &self.dir_stamps {
            let cur = dir_freshness_stamp(dir);
            if cur != *old {
                return true;
            }
            if let Some(st) = cur
                && st.is_coarse_recent(now_secs)
            {
                return true;
            }
        }
        for (gi, old) in &self.gitignore_stamps {
            let cur = file_freshness_stamp(gi);
            if cur != *old {
                return true;
            }
            if let Some(st) = cur
                && st.is_coarse_recent(now_secs)
            {
                return true;
            }
        }
        false
    }

    /// Detect files whose on-disk `(mtime, len, dev, ino)` diverged from the index.
    /// Uses parallel `stat()` when `docs.len() >= 128` to keep verification sub-millisecond.
    fn find_stale_doc_indices(&self) -> Vec<usize> {
        let now_secs = selt_shared::now_secs();
        let is_stale = |doc: &IndexedDoc| -> bool {
            let Some(cur) = file_freshness_stamp(&doc.abs_path) else {
                return true;
            };
            if cur != doc.stamp {
                return true;
            }
            // Guard against coarse-mtime filesystems (0 subsec nanos) within a 2-second window.
            cur.is_coarse_recent(now_secs)
        };

        if self.docs.len() < 128 {
            return self
                .docs
                .iter()
                .enumerate()
                .filter_map(|(i, d)| is_stale(d).then_some(i))
                .collect();
        }

        let workers = search_worker_threads();
        let chunk_size = self.docs.len().div_ceil(workers);
        std::thread::scope(|scope| {
            let mut handles = Vec::with_capacity(workers);
            for (chunk_idx, chunk) in self.docs.chunks(chunk_size).enumerate() {
                let base = chunk_idx * chunk_size;
                handles.push(scope.spawn(move || {
                    let mut local = Vec::new();
                    for (off, doc) in chunk.iter().enumerate() {
                        if is_stale(doc) {
                            local.push(base + off);
                        }
                    }
                    local
                }));
            }
            let mut stale = Vec::new();
            for h in handles {
                if let Ok(part) = h.join() {
                    stale.extend(part);
                }
            }
            stale
        })
    }

    /// Binary-search `docs` (sorted by `rel_path`) for canonical `abs_path`.
    fn find_doc_index(&self, abs_path: &Path) -> Option<usize> {
        let rel = abs_path.strip_prefix(&self.root).ok()?;
        let rel_cow = rel.to_string_lossy();
        let rel_str: std::borrow::Cow<'_, str> = if rel_cow.as_bytes().contains(&b'\\') {
            std::borrow::Cow::Owned(rel_cow.replace('\\', "/"))
        } else {
            rel_cow
        };
        let pos = self
            .docs
            .binary_search_by(|d| d.rel_path.as_str().cmp(rel_str.as_ref()))
            .ok()?;
        (self.docs[pos].abs_path == abs_path).then_some(pos)
    }
}

struct RootIndexSlot {
    /// Per-root singleflight lock preventing thundering-herd rebuilds across parallel waves.
    refresh_lock: Mutex<()>,
    index: RwLock<Option<Arc<RwLock<WorkspaceIndex>>>>,
    dirty: AtomicBool,
    mutated_paths: Mutex<Vec<PathBuf>>,
    last_used: AtomicU64,
}

impl RootIndexSlot {
    fn new(seq: u64) -> Self {
        Self {
            refresh_lock: Mutex::new(()),
            index: RwLock::new(None),
            dirty: AtomicBool::new(false),
            mutated_paths: Mutex::new(Vec::new()),
            last_used: AtomicU64::new(seq),
        }
    }
}

#[derive(Default)]
struct WorkspaceIndexCache {
    entries: HashMap<PathBuf, Arc<RootIndexSlot>, FxBuildHasher>,
}

static ACCESS_SEQ: AtomicU64 = AtomicU64::new(1);

fn workspace_cache() -> &'static Mutex<WorkspaceIndexCache> {
    static CACHE: OnceLock<Mutex<WorkspaceIndexCache>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(WorkspaceIndexCache::default()))
}

pub(crate) fn search_worker_threads() -> usize {
    std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(4)
        .clamp(2, 8)
}

struct BuiltDoc {
    doc: IndexedDoc,
    trigrams: Vec<u32>,
    budget_exceeded: bool,
}

fn read_and_extract_doc(
    abs_path: PathBuf,
    rel_path: String,
    stamp: FileStamp,
    buf: &mut Vec<u8>,
    scratch: &mut TrigramScratch,
    total_bytes: &AtomicUsize,
) -> BuiltDoc {
    if stamp.len == 0 {
        return BuiltDoc {
            doc: IndexedDoc {
                abs_path,
                rel_path,
                stamp,
                is_binary: false,
                is_oversized: false,
                trigrams_indexed: true,
            },
            trigrams: Vec::new(),
            budget_exceeded: false,
        };
    }
    if stamp.len > MAX_INDEX_FILE_BYTES {
        return BuiltDoc {
            doc: IndexedDoc {
                abs_path,
                rel_path,
                stamp,
                is_binary: false,
                is_oversized: true,
                trigrams_indexed: true,
            },
            trigrams: Vec::new(),
            budget_exceeded: false,
        };
    }
    if total_bytes.load(Ordering::Relaxed) + (stamp.len as usize) > MAX_INDEX_TOTAL_BYTES {
        return BuiltDoc {
            doc: IndexedDoc {
                abs_path,
                rel_path,
                stamp,
                is_binary: false,
                is_oversized: false,
                trigrams_indexed: false,
            },
            trigrams: Vec::new(),
            budget_exceeded: true,
        };
    }

    let Ok(file) = File::open(&abs_path) else {
        // Transient open error: poison stamp so the next refresh retries instead of caching empty trigrams.
        return BuiltDoc {
            doc: IndexedDoc {
                abs_path,
                rel_path,
                stamp: FileStamp::INVALID,
                is_binary: false,
                is_oversized: false,
                trigrams_indexed: false,
            },
            trigrams: Vec::new(),
            budget_exceeded: false,
        };
    };
    buf.clear();
    buf.reserve((stamp.len as usize).min(MAX_INDEX_FILE_BYTES as usize));
    if file
        .take(MAX_INDEX_FILE_BYTES + 1)
        .read_to_end(buf)
        .is_err()
        || buf.len() as u64 > MAX_INDEX_FILE_BYTES
    {
        return BuiltDoc {
            doc: IndexedDoc {
                abs_path,
                rel_path,
                stamp,
                is_binary: false,
                is_oversized: true,
                trigrams_indexed: true,
            },
            trigrams: Vec::new(),
            budget_exceeded: false,
        };
    }
    let probe = buf.len().min(BINARY_PROBE_BYTES);
    if memchr::memchr(0, &buf[..probe]).is_some() {
        return BuiltDoc {
            doc: IndexedDoc {
                abs_path,
                rel_path,
                stamp,
                is_binary: true,
                is_oversized: false,
                trigrams_indexed: true,
            },
            trigrams: Vec::new(),
            budget_exceeded: false,
        };
    }

    let prev = total_bytes.fetch_add(buf.len(), Ordering::Relaxed);
    if prev + buf.len() > MAX_INDEX_TOTAL_BYTES {
        return BuiltDoc {
            doc: IndexedDoc {
                abs_path,
                rel_path,
                stamp,
                is_binary: false,
                is_oversized: false,
                trigrams_indexed: false,
            },
            trigrams: Vec::new(),
            budget_exceeded: true,
        };
    }

    let mut trigrams = Vec::new();
    scratch.extract_unique(buf, &mut trigrams);
    BuiltDoc {
        doc: IndexedDoc {
            abs_path,
            rel_path,
            stamp,
            is_binary: false,
            is_oversized: false,
            trigrams_indexed: true,
        },
        trigrams,
        budget_exceeded: false,
    }
}

fn build_postings(doc_trigrams: &[Vec<u32>]) -> FxHashMap<u32, Vec<u32>> {
    let est_keys = doc_trigrams.len().saturating_mul(32).min(131_072);
    let mut postings: FxHashMap<u32, Vec<u32>> =
        FxHashMap::with_capacity_and_hasher(est_keys, FxBuildHasher);
    for (doc_id, tris) in doc_trigrams.iter().enumerate() {
        let id = doc_id as u32;
        for &tri in tris {
            postings.entry(tri).or_default().push(id);
        }
    }
    postings
}

struct TrigramBuildResult {
    docs: Vec<IndexedDoc>,
    doc_trigrams: Vec<Vec<u32>>,
    postings: FxHashMap<u32, Vec<u32>>,
    incomplete: bool,
}

/// Extract trigrams for an existing `PathsOnly` doc list without holding `idx_rw.write()`,
/// honoring cancellation and `INDEX_BUILD_WALL_BUDGET`.
fn build_trigrams_for_docs(
    docs_snapshot: &[(PathBuf, String)],
    cancel: &AtomicBool,
) -> Option<TrigramBuildResult> {
    if docs_snapshot.is_empty() {
        return Some(TrigramBuildResult {
            docs: Vec::new(),
            doc_trigrams: Vec::new(),
            postings: FxHashMap::default(),
            incomplete: false,
        });
    }
    let started = Instant::now();
    let total_bytes = AtomicUsize::new(0);
    let incomplete = AtomicBool::new(false);
    let n = docs_snapshot.len();
    let workers = search_worker_threads().min(n);
    let chunk_size = n.div_ceil(workers);
    let total_bytes_ref = &total_bytes;
    let incomplete_ref = &incomplete;

    let parts: Vec<Vec<(IndexedDoc, Vec<u32>)>> = std::thread::scope(|scope| {
        let mut handles = Vec::with_capacity(workers);
        for chunk in docs_snapshot.chunks(chunk_size) {
            handles.push(scope.spawn(move || {
                let mut buf = Vec::new();
                let mut scratch = TrigramScratch::new();
                let mut local = Vec::with_capacity(chunk.len());
                for (i, (abs_path, rel_path)) in chunk.iter().enumerate() {
                    if cancel.load(Ordering::Relaxed) {
                        break;
                    }
                    if i & 31 == 0 && started.elapsed() >= INDEX_BUILD_WALL_BUDGET {
                        incomplete_ref.store(true, Ordering::Relaxed);
                        break;
                    }
                    let Some(stamp) = file_freshness_stamp(abs_path) else {
                        // Vanished file: force rebuild on next pass and skip in this view.
                        incomplete_ref.store(true, Ordering::Relaxed);
                        local.push((
                            IndexedDoc {
                                abs_path: abs_path.clone(),
                                rel_path: rel_path.clone(),
                                stamp: FileStamp::INVALID,
                                is_binary: true,
                                is_oversized: false,
                                trigrams_indexed: true,
                            },
                            Vec::new(),
                        ));
                        continue;
                    };
                    let built = read_and_extract_doc(
                        abs_path.clone(),
                        rel_path.clone(),
                        stamp,
                        &mut buf,
                        &mut scratch,
                        total_bytes_ref,
                    );
                    if built.budget_exceeded {
                        incomplete_ref.store(true, Ordering::Relaxed);
                    }
                    local.push((built.doc, built.trigrams));
                }
                local
            }));
        }
        handles
            .into_iter()
            .map(|h| h.join().unwrap_or_default())
            .collect()
    });

    if cancel.load(Ordering::Relaxed) {
        return None;
    }

    let mut new_docs = Vec::with_capacity(n);
    let mut new_tris = Vec::with_capacity(n);
    for part in parts {
        for (doc, tris) in part {
            new_docs.push(doc);
            new_tris.push(tris);
        }
    }
    if new_docs.len() != n {
        incomplete.store(true, Ordering::Relaxed);
        return None;
    }
    let postings = build_postings(&new_tris);
    Some(TrigramBuildResult {
        docs: new_docs,
        doc_trigrams: new_tris,
        postings,
        incomplete: incomplete.load(Ordering::Relaxed),
    })
}

fn build_workspace_index(
    root: &Path,
    previous: Option<&WorkspaceIndex>,
    build_trigrams: bool,
    cancel: &AtomicBool,
) -> Option<WorkspaceIndex> {
    let started = Instant::now();
    let complete = AtomicBool::new(true);
    let file_count = AtomicUsize::new(0);
    let total_bytes = AtomicUsize::new(0);
    let now_secs = selt_shared::now_secs();

    // Map previous rel_path -> index for zero-read incremental reuse.
    let prev_map: FxHashMap<&str, usize> = previous
        .filter(|p| p.trigrams_built)
        .map(|p| {
            p.docs
                .iter()
                .enumerate()
                .map(|(i, d)| (d.rel_path.as_str(), i))
                .collect()
        })
        .unwrap_or_default();

    let collected_docs: Mutex<Vec<BuiltDoc>> = Mutex::new(Vec::new());
    let collected_dirs: Mutex<Vec<(PathBuf, Option<FileStamp>)>> = Mutex::new(Vec::new());
    let collected_ignores: Mutex<Vec<(PathBuf, Option<FileStamp>)>> = Mutex::new(Vec::new());

    let mut builder = WalkBuilder::new(root);
    builder
        .hidden(false)
        .threads(search_worker_threads())
        .filter_entry(|e| {
            e.depth() == 0
                || (e.file_name() != OsStr::new(".git") && !is_blocked_selt_internal_path(e.path()))
        });

    let root_ref = root;
    let complete_ref = &complete;
    let file_count_ref = &file_count;
    let total_bytes_ref = &total_bytes;
    let prev_map_ref = &prev_map;
    let collected_docs_ref = &collected_docs;
    let collected_dirs_ref = &collected_dirs;
    let collected_ignores_ref = &collected_ignores;

    struct WorkerAccumulator<'a> {
        docs: Vec<BuiltDoc>,
        dirs: Vec<(PathBuf, Option<FileStamp>)>,
        ignores: Vec<(PathBuf, Option<FileStamp>)>,
        docs_out: &'a Mutex<Vec<BuiltDoc>>,
        dirs_out: &'a Mutex<Vec<(PathBuf, Option<FileStamp>)>>,
        ignores_out: &'a Mutex<Vec<(PathBuf, Option<FileStamp>)>>,
    }

    impl Drop for WorkerAccumulator<'_> {
        fn drop(&mut self) {
            if !self.docs.is_empty()
                && let Ok(mut g) = self.docs_out.lock()
            {
                g.append(&mut self.docs);
            }
            if !self.dirs.is_empty()
                && let Ok(mut g) = self.dirs_out.lock()
            {
                g.append(&mut self.dirs);
            }
            if !self.ignores.is_empty()
                && let Ok(mut g) = self.ignores_out.lock()
            {
                g.append(&mut self.ignores);
            }
        }
    }

    builder.build_parallel().run(|| {
        let mut buf = Vec::new();
        let mut scratch = TrigramScratch::new();
        let mut local_visits = 0usize;
        let mut acc = WorkerAccumulator {
            docs: Vec::new(),
            dirs: Vec::new(),
            ignores: Vec::new(),
            docs_out: collected_docs_ref,
            dirs_out: collected_dirs_ref,
            ignores_out: collected_ignores_ref,
        };
        Box::new(move |entry_res| {
            local_visits += 1;
            if local_visits & 63 == 0
                && (cancel.load(Ordering::Relaxed) || started.elapsed() >= INDEX_BUILD_WALL_BUDGET)
            {
                complete_ref.store(false, Ordering::Relaxed);
                return WalkState::Quit;
            }
            let Ok(entry) = entry_res else {
                return WalkState::Continue;
            };
            let p = entry.path();
            if entry.file_type().is_some_and(|ft| ft.is_dir()) {
                acc.dirs.push((p.to_path_buf(), dir_freshness_stamp(p)));
                let gi = p.join(".gitignore");
                if let Some(st) = file_freshness_stamp(&gi) {
                    acc.ignores.push((gi, Some(st)));
                }
                return WalkState::Continue;
            }

            let (abs_path, rel_path, stamp) = if entry.path_is_symlink() {
                let Ok(canon) = fs::canonicalize(p) else {
                    return WalkState::Continue;
                };
                if !is_under_root(&canon, root_ref) || is_blocked_selt_internal_path(&canon) {
                    return WalkState::Continue;
                }
                let Some(st) = file_freshness_stamp(&canon) else {
                    return WalkState::Continue;
                };
                let Ok(rel) = canon.strip_prefix(root_ref) else {
                    return WalkState::Continue;
                };
                let rel_cow = rel.to_string_lossy();
                let rel_str = if rel_cow.as_bytes().contains(&b'\\') {
                    rel_cow.replace('\\', "/")
                } else {
                    rel_cow.into_owned()
                };
                (canon, rel_str, st)
            } else {
                // `filter_entry` already excluded `.git` and blocked Selt internal paths.
                if !entry.file_type().is_some_and(|ft| ft.is_file()) {
                    return WalkState::Continue;
                }
                let Some(st) = file_freshness_stamp(p) else {
                    return WalkState::Continue;
                };
                let Ok(rel) = p.strip_prefix(root_ref) else {
                    return WalkState::Continue;
                };
                let rel_cow = rel.to_string_lossy();
                let rel_str = if rel_cow.as_bytes().contains(&b'\\') {
                    rel_cow.replace('\\', "/")
                } else {
                    rel_cow.into_owned()
                };
                (p.to_path_buf(), rel_str, st)
            };

            if file_count_ref.fetch_add(1, Ordering::Relaxed) >= MAX_INDEX_FILES {
                complete_ref.store(false, Ordering::Relaxed);
                return WalkState::Quit;
            }

            if !build_trigrams {
                acc.docs.push(BuiltDoc {
                    doc: IndexedDoc {
                        abs_path,
                        rel_path,
                        stamp,
                        is_binary: false,
                        is_oversized: stamp.len > MAX_INDEX_FILE_BYTES,
                        trigrams_indexed: false,
                    },
                    trigrams: Vec::new(),
                    budget_exceeded: false,
                });
                return WalkState::Continue;
            }

            let is_coarse_recent = stamp.is_coarse_recent(now_secs);
            if !is_coarse_recent
                && let Some(prev_idx_table) = previous
                && prev_idx_table.trigrams_built
                && let Some(&old_i) = prev_map_ref.get(rel_path.as_str())
                && prev_idx_table.docs[old_i].trigrams_indexed
                && prev_idx_table.docs[old_i].stamp == stamp
                && prev_idx_table.docs[old_i].abs_path == abs_path
            {
                let old_doc = prev_idx_table.docs[old_i].clone();
                if !old_doc.is_binary && !old_doc.is_oversized {
                    let prev_bytes =
                        total_bytes_ref.fetch_add(stamp.len as usize, Ordering::Relaxed);
                    if prev_bytes + (stamp.len as usize) > MAX_INDEX_TOTAL_BYTES {
                        complete_ref.store(false, Ordering::Relaxed);
                        acc.docs.push(BuiltDoc {
                            doc: IndexedDoc {
                                trigrams_indexed: false,
                                ..old_doc
                            },
                            trigrams: Vec::new(),
                            budget_exceeded: true,
                        });
                        return WalkState::Continue;
                    }
                }
                let old_tris = prev_idx_table.doc_trigrams[old_i].clone();
                acc.docs.push(BuiltDoc {
                    doc: old_doc,
                    trigrams: old_tris,
                    budget_exceeded: false,
                });
                return WalkState::Continue;
            }

            let built = read_and_extract_doc(
                abs_path,
                rel_path,
                stamp,
                &mut buf,
                &mut scratch,
                total_bytes_ref,
            );
            if built.budget_exceeded {
                complete_ref.store(false, Ordering::Relaxed);
            }
            acc.docs.push(built);
            WalkState::Continue
        })
    });

    if cancel.load(Ordering::Relaxed) {
        return None;
    }

    let mut built_docs = collected_docs
        .into_inner()
        .unwrap_or_else(|e| e.into_inner());
    built_docs.sort_unstable_by(|a, b| a.doc.rel_path.cmp(&b.doc.rel_path));
    built_docs.dedup_by(|a, b| a.doc.rel_path == b.doc.rel_path);

    let mut docs = Vec::with_capacity(built_docs.len());
    let mut doc_trigrams = if build_trigrams {
        Vec::with_capacity(built_docs.len())
    } else {
        Vec::new()
    };
    for bd in built_docs {
        docs.push(bd.doc);
        if build_trigrams {
            doc_trigrams.push(bd.trigrams);
        }
    }
    let postings = if build_trigrams {
        build_postings(&doc_trigrams)
    } else {
        FxHashMap::default()
    };

    let mut dir_stamps = collected_dirs
        .into_inner()
        .unwrap_or_else(|e| e.into_inner());
    dir_stamps.sort_unstable_by(|a, b| a.0.cmp(&b.0));
    dir_stamps.dedup_by(|a, b| a.0 == b.0);

    let mut gitignore_stamps = collected_ignores
        .into_inner()
        .unwrap_or_else(|e| e.into_inner());
    let git_exclude = root.join(".git/info/exclude");
    if root.join(".git").exists() {
        gitignore_stamps.push((git_exclude.clone(), file_freshness_stamp(&git_exclude)));
    }
    gitignore_stamps.sort_unstable_by(|a, b| a.0.cmp(&b.0));
    gitignore_stamps.dedup_by(|a, b| a.0 == b.0);

    Some(WorkspaceIndex {
        root: root.to_path_buf(),
        complete: complete.load(Ordering::Relaxed),
        trigrams_built: build_trigrams,
        docs,
        dir_stamps,
        gitignore_stamps,
        postings,
        doc_trigrams,
    })
}

/// Update `postings` incrementally for a single `doc_id` using the sorted symmetric difference
/// between `old_tris` and `new_tris`. Unchanged trigrams are skipped completely.
fn apply_doc_trigram_delta(
    postings: &mut FxHashMap<u32, Vec<u32>>,
    doc_id: u32,
    old_tris: &[u32],
    new_tris: &[u32],
) {
    let remove_doc = |postings: &mut FxHashMap<u32, Vec<u32>>, tri: u32| {
        let should_drop = if let Some(list) = postings.get_mut(&tri) {
            if let Ok(pos) = list.binary_search(&doc_id) {
                list.remove(pos);
            }
            list.is_empty()
        } else {
            false
        };
        if should_drop {
            postings.remove(&tri);
        }
    };
    let insert_doc = |postings: &mut FxHashMap<u32, Vec<u32>>, tri: u32| {
        let list = postings.entry(tri).or_default();
        if let Err(pos) = list.binary_search(&doc_id) {
            list.insert(pos, doc_id);
        }
    };

    let (mut i, mut j) = (0usize, 0usize);
    while i < old_tris.len() && j < new_tris.len() {
        let a = old_tris[i];
        let b = new_tris[j];
        if a == b {
            i += 1;
            j += 1;
        } else if a < b {
            remove_doc(postings, a);
            i += 1;
        } else {
            insert_doc(postings, b);
            j += 1;
        }
    }
    while i < old_tris.len() {
        remove_doc(postings, old_tris[i]);
        i += 1;
    }
    while j < new_tris.len() {
        insert_doc(postings, new_tris[j]);
        j += 1;
    }
}

/// Mutate only `stale_indices` IN PLACE — zero cloning of the rest of `docs`, `doc_trigrams`,
/// or `postings`.
fn patch_stale_docs_in_place(index: &mut WorkspaceIndex, stale_indices: &[usize]) {
    let mut buf = Vec::new();
    let mut scratch = TrigramScratch::new();
    let dummy_bytes = AtomicUsize::new(0);
    let use_delta =
        index.trigrams_built && stale_indices.len().saturating_mul(8) < index.docs.len();

    for &idx in stale_indices {
        let abs_path = index.docs[idx].abs_path.clone();
        let rel_path = index.docs[idx].rel_path.clone();
        if !index.trigrams_built {
            if let Some(st) = file_freshness_stamp(&abs_path) {
                index.docs[idx].stamp = st;
                index.docs[idx].is_oversized = st.len > MAX_INDEX_FILE_BYTES;
                index.docs[idx].is_binary = false;
            } else {
                index.docs[idx].is_binary = true;
                index.docs[idx].stamp = FileStamp::INVALID;
            }
            continue;
        }

        let old_tris = std::mem::take(&mut index.doc_trigrams[idx]);
        let new_tris = if let Some(st) = file_freshness_stamp(&abs_path) {
            let built =
                read_and_extract_doc(abs_path, rel_path, st, &mut buf, &mut scratch, &dummy_bytes);
            if built.budget_exceeded {
                index.complete = false;
            }
            index.docs[idx] = built.doc;
            built.trigrams
        } else {
            index.docs[idx].is_binary = true;
            index.docs[idx].stamp = FileStamp::INVALID;
            Vec::new()
        };
        if use_delta {
            apply_doc_trigram_delta(&mut index.postings, idx as u32, &old_tris, &new_tris);
        }
        index.doc_trigrams[idx] = new_tris;
    }

    if index.trigrams_built && !use_delta {
        index.postings = build_postings(&index.doc_trigrams);
    }
}

/// Obtain an always-fresh `Arc<RwLock<WorkspaceIndex>>` for canonical `root`.
/// Per-root singleflight prevents parallel waves from racing redundant rebuilds,
/// and 1-file edits delta-patch the index in place with zero full-index cloning.
pub(crate) fn get_or_refresh_workspace_index(
    root: &Path,
    cancel: &AtomicBool,
    mode: RefreshMode,
) -> Option<Arc<RwLock<WorkspaceIndex>>> {
    let seq = ACCESS_SEQ.fetch_add(1, Ordering::Relaxed);
    let slot = {
        let mut guard = workspace_cache().lock().ok()?;
        if let Some(existing) = guard.entries.get(root) {
            existing.last_used.store(seq, Ordering::Relaxed);
            Arc::clone(existing)
        } else {
            if guard.entries.len() >= MAX_CACHED_WORKSPACES
                && let Some(evict_key) = guard
                    .entries
                    .iter()
                    .min_by_key(|(_, v)| v.last_used.load(Ordering::Relaxed))
                    .map(|(k, _)| k.clone())
            {
                guard.entries.remove(&evict_key);
            }
            let fresh = Arc::new(RootIndexSlot::new(seq));
            guard.entries.insert(root.to_path_buf(), Arc::clone(&fresh));
            fresh
        }
    };

    let _refresh_guard = slot.refresh_lock.lock().ok()?;
    let existing = slot.index.read().ok()?.clone();

    match existing {
        Some(idx_rw) => {
            let was_dirty = slot.dirty.swap(false, Ordering::AcqRel);
            let pending_paths: Vec<PathBuf> = slot
                .mutated_paths
                .lock()
                .map(|mut g| std::mem::take(&mut *g))
                .unwrap_or_default();

            let (need_rebuild, trigrams_already_built, forced_stale) = {
                let idx = idx_rw.read().ok()?;
                let mut unknown_mutated = false;
                let mut forced = Vec::with_capacity(pending_paths.len());
                for p in &pending_paths {
                    if let Some(pos) = idx.find_doc_index(p) {
                        forced.push(pos);
                    } else {
                        unknown_mutated = true;
                    }
                }
                let dirs_changed = idx.dirs_or_ignores_changed();
                (
                    was_dirty || unknown_mutated || !idx.complete || dirs_changed,
                    idx.trigrams_built,
                    forced,
                )
            };

            let restore_dirty_state = |slot: &RootIndexSlot, dirty: bool, pending: &[PathBuf]| {
                if dirty {
                    slot.dirty.store(true, Ordering::Release);
                }
                if !pending.is_empty()
                    && let Ok(mut g) = slot.mutated_paths.lock()
                {
                    for p in pending {
                        if !g.iter().any(|existing| existing == p) {
                            g.push(p.clone());
                        }
                    }
                }
            };

            if need_rebuild {
                let want_trigrams = mode == RefreshMode::TrigramsFresh || trigrams_already_built;
                let rebuilt = {
                    let prev_guard = idx_rw.read().ok()?;
                    match build_workspace_index(root, Some(&prev_guard), want_trigrams, cancel) {
                        Some(r) => r,
                        None => {
                            restore_dirty_state(&slot, was_dirty, &pending_paths);
                            return None;
                        }
                    }
                };
                let fresh = Arc::new(RwLock::new(rebuilt));
                if let Ok(mut w) = slot.index.write() {
                    *w = Some(Arc::clone(&fresh));
                }
                return Some(fresh);
            }

            match mode {
                RefreshMode::PathsOnly => {
                    if !pending_paths.is_empty()
                        && let Ok(mut g) = slot.mutated_paths.lock()
                    {
                        g.extend(pending_paths);
                    }
                    Some(idx_rw)
                }
                RefreshMode::StampsFresh => {
                    let mut stale = {
                        let idx = idx_rw.read().ok()?;
                        idx.find_stale_doc_indices()
                    };
                    stale.extend(forced_stale);
                    stale.sort_unstable();
                    stale.dedup();
                    if !stale.is_empty() {
                        let mut idx = idx_rw.write().ok()?;
                        patch_stale_docs_in_place(&mut idx, &stale);
                    }
                    Some(idx_rw)
                }
                RefreshMode::TrigramsFresh => {
                    if !trigrams_already_built {
                        let docs_snapshot: Vec<(PathBuf, String)> = {
                            let idx = idx_rw.read().ok()?;
                            idx.docs
                                .iter()
                                .map(|d| (d.abs_path.clone(), d.rel_path.clone()))
                                .collect()
                        };
                        let Some(built) = build_trigrams_for_docs(&docs_snapshot, cancel) else {
                            restore_dirty_state(&slot, was_dirty, &pending_paths);
                            return None;
                        };
                        {
                            let mut idx = idx_rw.write().ok()?;
                            idx.docs = built.docs;
                            idx.doc_trigrams = built.doc_trigrams;
                            idx.postings = built.postings;
                            idx.trigrams_built = true;
                            if built.incomplete {
                                idx.complete = false;
                            }
                        }
                        return Some(idx_rw);
                    }
                    let mut stale = {
                        let idx = idx_rw.read().ok()?;
                        idx.find_stale_doc_indices()
                    };
                    stale.extend(forced_stale);
                    stale.sort_unstable();
                    stale.dedup();
                    if !stale.is_empty() {
                        let mut idx = idx_rw.write().ok()?;
                        patch_stale_docs_in_place(&mut idx, &stale);
                    }
                    Some(idx_rw)
                }
            }
        }
        None => {
            let built =
                build_workspace_index(root, None, mode == RefreshMode::TrigramsFresh, cancel)?;
            let fresh = Arc::new(RwLock::new(built));
            if let Ok(mut w) = slot.index.write() {
                *w = Some(Arc::clone(&fresh));
            }
            Some(fresh)
        }
    }
}

/// Mark the workspace index containing `root` dirty after an edit, write, patch, or bash mutation.
pub(crate) fn mark_workspace_dirty(root: &Path) {
    // Fast empty-cache check without calling `canonicalize` or holding the lock across syscalls.
    {
        let Ok(guard) = workspace_cache().lock() else {
            return;
        };
        if guard.entries.is_empty() {
            return;
        }
    }
    let canon = fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
    let Ok(guard) = workspace_cache().lock() else {
        return;
    };
    for (cached_root, slot) in &guard.entries {
        if cached_root == &canon
            || is_under_root(&canon, cached_root)
            || is_under_root(cached_root, &canon)
        {
            slot.dirty.store(true, Ordering::Release);
        }
    }
}

/// Record in $O(1)$ that one canonical file inside `root` was mutated, deferring delta trigram
/// patching until the next search so `edit`/`write_file` pay zero index rebuild latency.
pub(crate) fn notify_file_mutated(root: &Path, canon_file: &Path) {
    let Ok(guard) = workspace_cache().lock() else {
        return;
    };
    for (cached_root, slot) in &guard.entries {
        if cached_root != root && !is_under_root(canon_file, cached_root) {
            continue;
        }
        if let Ok(mut pending) = slot.mutated_paths.lock() {
            if pending.len() >= 64 {
                pending.clear();
                slot.dirty.store(true, Ordering::Release);
                continue;
            }
            if !pending.iter().any(|p| p == canon_file) {
                pending.push(canon_file.to_path_buf());
            }
            continue;
        }
        slot.dirty.store(true, Ordering::Release);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn trigram_query_planner_is_sound_across_regex_constructs() {
        // Pure literal extracts exact lowercased trigrams.
        assert_eq!(
            extract_trigram_query("ToolContext", false),
            TrigramQuery::And({
                let mut v: Vec<u32> = "toolcontext"
                    .as_bytes()
                    .windows(3)
                    .map(|w| pack_trigram(w[0], w[1], w[2]))
                    .collect();
                v.sort_unstable();
                v.dedup();
                v
            })
        );

        // Optional quantifier pops preceding char: `ab?cd` has no 3-byte literal run!
        assert_eq!(extract_trigram_query("ab?cd", false), TrigramQuery::All);
        assert_eq!(extract_trigram_query("ab*cd", false), TrigramQuery::All);
        assert_eq!(extract_trigram_query("ab{0,3}cd", false), TrigramQuery::All);

        // Mandatory `+` keeps `foo` and `bar` in `foo+bar`.
        let plus = extract_trigram_query("foo+bar", false);
        assert!(
            matches!(plus, TrigramQuery::And(ref v) if v.contains(&pack_trigram(b'f', b'o', b'o')) && v.contains(&pack_trigram(b'b', b'a', b'r')))
        );

        // Alternation with all branches having >= 3 literal chars produces `Or`.
        let alt = extract_trigram_query("alpha|beta_fn", false);
        assert!(matches!(alt, TrigramQuery::Or(ref bs) if bs.len() == 2));

        // Alternation where one branch has < 3 chars falls back to `All` (0 false negatives).
        assert_eq!(extract_trigram_query("alpha|xy", false), TrigramQuery::All);

        // Verbose `(?x)` flag falls back safely to `All`.
        assert_eq!(
            extract_trigram_query("(?x) foo bar", false),
            TrigramQuery::All
        );

        // Unicode/hex escapes (`\uXXXX`, `\u{...}`, `\UXXXXXXXX`, `\xHH`) must never treat
        // their hex digits as literal text trigrams (prevents false negatives).
        assert_eq!(extract_trigram_query(r"\u0061bc", false), TrigramQuery::All);
        assert_eq!(
            extract_trigram_query(r"\u{0061}bc", false),
            TrigramQuery::All
        );
        assert_eq!(
            extract_trigram_query(r"\U00000061bc", false),
            TrigramQuery::All
        );
    }

    #[test]
    fn galloping_intersection_matches_exact_set_intersection() {
        let small: Vec<u32> = vec![3, 17, 42, 1024, 9999];
        let large: Vec<u32> = (0u32..10_000)
            .filter(|x| x.is_multiple_of(3) || *x == 17)
            .collect();
        let mid: Vec<u32> = vec![0, 3, 17, 42, 9999];
        let got = intersect_posting_lists(&[&large, &small, &mid]);
        assert_eq!(got, vec![3, 17, 42, 9999]);
        assert!(intersect_posting_lists(&[&small, &[]]).is_empty());
    }

    #[test]
    fn trigram_scratch_deduplicates_across_generations() {
        let mut scratch = TrigramScratch::new();
        let mut out = Vec::new();
        scratch.extract_unique(b"abcabcabc", &mut out);
        assert_eq!(out.len(), 3); // abc, bca, cab
        scratch.extract_unique(b"ABC", &mut out);
        assert_eq!(out, vec![pack_trigram(b'a', b'b', b'c')]);
    }

    #[test]
    fn delta_trigram_posting_update_keeps_postings_exact_and_sorted() {
        let t_abc = pack_trigram(b'a', b'b', b'c');
        let t_bcd = pack_trigram(b'b', b'c', b'd');
        let t_xyz = pack_trigram(b'x', b'y', b'z');

        let mut postings: FxHashMap<u32, Vec<u32>> = FxHashMap::default();
        postings.insert(t_abc, vec![0, 2, 5]);
        postings.insert(t_bcd, vec![2]);
        postings.insert(t_xyz, vec![0, 5]);

        // Doc 2 changes from {t_abc, t_bcd} -> {t_abc, t_xyz}.
        let mut old_tris = vec![t_abc, t_bcd];
        old_tris.sort_unstable();
        let mut new_tris = vec![t_abc, t_xyz];
        new_tris.sort_unstable();
        apply_doc_trigram_delta(&mut postings, 2, &old_tris, &new_tris);

        assert_eq!(
            postings.get(&t_abc).map(Vec::as_slice),
            Some(&[0, 2, 5][..])
        );
        assert!(!postings.contains_key(&t_bcd)); // emptied posting key pruned
        assert_eq!(
            postings.get(&t_xyz).map(Vec::as_slice),
            Some(&[0, 2, 5][..])
        );
    }

    #[test]
    fn paths_only_upgrades_to_trigrams_and_reflects_edits_under_singleflight() {
        let root = std::env::temp_dir().join(format!(
            "selt-fs-index-upgrade-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        fs::create_dir_all(root.join("src")).unwrap();
        let file_a = root.join("src/a.rs");
        fs::write(&file_a, "pub fn alpha_token() {}\n").unwrap();
        let canon = fs::canonicalize(&root).unwrap();
        let cancel = AtomicBool::new(false);

        // 1. Cold `PathsOnly` build (used by `glob`) must populate docs without trigrams.
        let idx_rw = get_or_refresh_workspace_index(&canon, &cancel, RefreshMode::PathsOnly)
            .expect("paths-only index build");
        {
            let idx = idx_rw.read().unwrap();
            assert_eq!(idx.docs.len(), 1);
            assert!(!idx.trigrams_built);
        }

        // 2. Edit the file, then upgrade to `TrigramsFresh` (used by `grep`) concurrently
        //    from 4 threads to exercise per-root singleflight + freshness.
        fs::write(&file_a, "pub fn zeta_unique_symbol() {}\n").unwrap();
        mark_workspace_dirty(&canon);

        let hits: Vec<bool> = std::thread::scope(|scope| {
            let handles: Vec<_> = (0..4)
                .map(|_| {
                    let canon_ref = &canon;
                    let cancel_ref = &cancel;
                    scope.spawn(move || {
                        let Some(rw) = get_or_refresh_workspace_index(
                            canon_ref,
                            cancel_ref,
                            RefreshMode::TrigramsFresh,
                        ) else {
                            return false;
                        };
                        let idx = rw.read().unwrap();
                        assert!(idx.trigrams_built);
                        let q = extract_trigram_query("zeta_unique_symbol", false);
                        let cands = idx.query_candidates(&q).unwrap();
                        cands.len() == 1 && idx.docs[cands[0] as usize].rel_path == "src/a.rs"
                    })
                })
                .collect();
            handles
                .into_iter()
                .map(|h| h.join().unwrap_or(false))
                .collect()
        });
        assert!(hits.iter().all(|&ok| ok));

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn empty_workspace_paths_only_to_trigrams_upgrade_and_trigram_edge_cases_do_not_panic_or_miss()
    {
        // 1. Empty workspace `PathsOnly` -> `TrigramsFresh` must never panic on `chunks(0)`.
        let empty_root = std::env::temp_dir().join(format!(
            "selt-fs-index-empty-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        fs::create_dir_all(&empty_root).unwrap();
        let canon = fs::canonicalize(&empty_root).unwrap();
        let cancel = AtomicBool::new(false);

        let rw1 = get_or_refresh_workspace_index(&canon, &cancel, RefreshMode::PathsOnly)
            .expect("empty paths-only");
        assert!(rw1.read().unwrap().docs.is_empty());
        let rw2 = get_or_refresh_workspace_index(&canon, &cancel, RefreshMode::TrigramsFresh)
            .expect("empty trigrams upgrade");
        {
            let idx = rw2.read().unwrap();
            assert!(idx.trigrams_built);
            assert!(idx.complete);
            assert!(idx.docs.is_empty());
        }
        let _ = fs::remove_dir_all(&empty_root);

        // 2. Soundness edge cases in trigram query planner (zero false negatives).
        // Multi-byte UTF-8 char before `?` must never emit partial lead-byte trigrams.
        assert_eq!(extract_trigram_query("abé?cd", false), TrigramQuery::All);
        assert_eq!(extract_trigram_query("🚀?", false), TrigramQuery::All);
        // Named capture groups containing `:` inside alternation must not drop the first branch.
        assert_eq!(
            extract_trigram_query("(?P<x>abc|def:ghi)", false),
            TrigramQuery::All
        );
        assert_eq!(
            extract_trigram_query("(?<x>abc|def:ghi)", false),
            TrigramQuery::All
        );
        // Single-letter Unicode property escapes `\pL` must not bleed `L` into the literal run.
        assert_eq!(extract_trigram_query(r"\pLab", false), TrigramQuery::All);
        // Leading `]` / `^]` inside `[...]` must not prematurely close parens.
        assert_eq!(
            extract_trigram_query("([^])]|foo)", false),
            TrigramQuery::All
        );
        // Combined inline flags like `(?mis)` must mark case-insensitive for non-ASCII chars.
        assert_eq!(extract_trigram_query("(?mis)ébc", false), TrigramQuery::All);
        assert!(pattern_disables_multiline("(?i-m)^foo"));
        assert!(!pattern_disables_multiline("(?im)^foo"));
        // POSIX & nested character classes must not close early and leak class contents as literals.
        assert_eq!(
            extract_trigram_query("[[:digit:]foo]", false),
            TrigramQuery::All
        );
        assert_eq!(
            extract_trigram_query("[[a-z]foo]", false),
            TrigramQuery::All
        );
        assert_eq!(
            extract_trigram_query("([[:digit:])]foo)?", false),
            TrigramQuery::All
        );
        // Non-POSIX nested `[[:...]]` classes must balance `[` / `]` without swallowing `|ab` or `(?-m)`.
        assert_eq!(
            extract_trigram_query("foo[[:a]]|ab", false),
            TrigramQuery::All
        );
        assert_eq!(
            extract_trigram_query("foo[[:a]b:]|cd", false),
            TrigramQuery::All
        );
        assert!(pattern_disables_multiline("[[:a]](?-m)^foo"));
        assert!(pattern_disables_multiline("[[:a]b:](?-m)^foo"));
        // Unescaped `[` as character-range endpoint (`[A-[]`) must NOT open a nested class.
        assert_eq!(
            extract_trigram_query("foobar[A-[]|x", false),
            TrigramQuery::All
        );
        assert!(pattern_disables_multiline("[A-[](?-m)^foo"));
        assert_eq!(
            extract_trigram_query("[A-[](?x)foo bar", false),
            TrigramQuery::All
        );
        // Leading `]`, multi-byte UTF-8 endpoints, and multi-byte escape endpoints must not misparse `-`.
        assert_eq!(
            extract_trigram_query("[]-[a]foo]", false),
            TrigramQuery::All
        );
        assert!(!pattern_disables_multiline("[]-[a](?-m)]"));
        assert_eq!(
            extract_trigram_query("[a-é-[b]foo]", false),
            TrigramQuery::All
        );
        assert!(!pattern_disables_multiline("[a-é-[b](?-m)]"));
        assert_eq!(
            extract_trigram_query(r"[a-\x7a-[b]foo]", false),
            TrigramQuery::All
        );
        assert_eq!(
            extract_trigram_query(r"[a-\u{7a}-[b]foo]", false),
            TrigramQuery::All
        );
        assert!(!pattern_disables_multiline(r"[a-\x7a-[b](?-m)]"));
    }
}
