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
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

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
    let bytes = pattern.as_bytes();
    let mut i = 0usize;
    let mut in_class = false;
    while i < bytes.len() {
        if bytes[i] == b'\\' {
            i += 2;
            continue;
        }
        if in_class {
            if bytes[i] == b']' {
                in_class = false;
            }
            i += 1;
            continue;
        }
        if bytes[i] == b'[' {
            in_class = true;
            i += 1;
            continue;
        }
        if bytes[i] == b'(' && bytes.get(i + 1) == Some(&b'?') {
            let mut j = i + 2;
            let mut negated = false;
            while j < bytes.len() && !matches!(bytes[j], b':' | b')') {
                if bytes[j] == b'-' {
                    negated = true;
                } else if bytes[j] == b'x' && !negated {
                    return true;
                }
                j += 1;
            }
        }
        i += 1;
    }
    false
}

fn pattern_may_be_case_insensitive(pattern: &str, case_insensitive: bool) -> bool {
    case_insensitive || pattern.contains("(?i") || pattern.contains("i:") || pattern.contains("i)")
}

/// Split `pattern` on top-level `|` alternations (ignoring `|` inside `(...)`, `[...]`, or `\|`).
fn split_top_level_alternations(pattern: &str) -> Vec<&str> {
    let bytes = pattern.as_bytes();
    let mut branches = Vec::new();
    let mut start = 0usize;
    let mut paren_depth = 0usize;
    let mut in_class = false;
    let mut i = 0usize;
    while i < bytes.len() {
        let b = bytes[i];
        if b == b'\\' {
            i = (i + 2).min(bytes.len());
            continue;
        }
        if in_class {
            if b == b']' {
                in_class = false;
            }
            i += 1;
            continue;
        }
        match b {
            b'[' => {
                in_class = true;
                // Handle leading `]` or `^]` inside character class.
                if bytes.get(i + 1) == Some(&b'^') && bytes.get(i + 2) == Some(&b']') {
                    i += 3;
                    continue;
                }
                if bytes.get(i + 1) == Some(&b']') {
                    i += 2;
                    continue;
                }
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
    let mut in_class = false;
    let mut i = open_idx;
    while i < bytes.len() {
        let b = bytes[i];
        if b == b'\\' {
            i = (i + 2).min(bytes.len());
            continue;
        }
        if in_class {
            if b == b']' {
                in_class = false;
            }
            i += 1;
            continue;
        }
        match b {
            b'[' => in_class = true,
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
                let next_i = if matches!(esc, b'p' | b'P' | b'N' | b'o')
                    && bytes.get(i + 2) == Some(&b'{')
                {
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
                let mut j = i + 1;
                if bytes.get(j) == Some(&b'^') {
                    j += 1;
                }
                if bytes.get(j) == Some(&b']') {
                    j += 1;
                }
                while j < bytes.len() {
                    if bytes[j] == b'\\' {
                        j = (j + 2).min(bytes.len());
                        continue;
                    }
                    if bytes[j] == b']' {
                        j += 1;
                        break;
                    }
                    j += 1;
                }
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
                    // Inline flag-only group like `(?i)` has no body; non-capturing `(?:...)`
                    // or plain capturing `(...)` without top-level `|` is mandatory.
                    let body = if let Some(rest) = inner.strip_prefix("?:") {
                        Some(rest)
                    } else if inner.starts_with('?') {
                        inner.split_once(':').map(|(_, rhs)| rhs)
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
            b'.' | b'^' | b'$' | b')' | b']' | b'?' | b'*' | b'+' | b'{' | b'}' => {
                push_run_trigrams(&run, &mut trigrams);
                run.clear();
                i = parse_quantifier_end(bytes, i + 1).map_or(i + 1, |(q_end, _)| q_end);
            }
            _ => {
                // Under case-insensitive matching, non-ASCII bytes may fold to different UTF-8
                // byte sequences (e.g. `É` <-> `é`), so break the literal run conservatively.
                if ci && b >= 0x80 {
                    push_run_trigrams(&run, &mut trigrams);
                    run.clear();
                    let next_i = i + 1;
                    i = parse_quantifier_end(bytes, next_i).map_or(next_i, |(q_end, _)| q_end);
                    continue;
                }
                let next_i = i + 1;
                if let Some((q_end, allows_zero)) = parse_quantifier_end(bytes, next_i) {
                    if allows_zero {
                        push_run_trigrams(&run, &mut trigrams);
                        run.clear();
                    } else {
                        run.push(b);
                        push_run_trigrams(&run, &mut trigrams);
                        run.clear();
                        run.push(b);
                    }
                    i = q_end;
                } else {
                    run.push(b);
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
    let meta = fs::metadata(path).ok()?;
    let dur = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .unwrap_or_default();
    Some(FileStamp {
        mtime_secs: dur.as_secs(),
        mtime_nanos: dur.subsec_nanos(),
        len: meta.len(),
    })
}

fn now_unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

#[derive(Debug, Clone)]
pub(crate) struct IndexedDoc {
    pub abs_path: PathBuf,
    pub rel_path: String,
    pub stamp: FileStamp,
    pub is_binary: bool,
    pub is_oversized: bool,
}

pub(crate) struct WorkspaceIndex {
    pub root: PathBuf,
    pub complete: bool,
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

    fn dirs_or_ignores_changed(&self) -> bool {
        for (dir, old) in &self.dir_stamps {
            if dir_freshness_stamp(dir) != *old {
                return true;
            }
        }
        for (gi, old) in &self.gitignore_stamps {
            if file_freshness_stamp(gi) != *old {
                return true;
            }
        }
        false
    }

    /// Detect files whose on-disk `(mtime_secs, mtime_nanos, len)` diverged from the index.
    /// Uses parallel `stat()` when `docs.len() >= 128` to keep verification sub-millisecond.
    fn find_stale_doc_indices(&self) -> Vec<usize> {
        let now_secs = now_unix_secs();
        let is_stale = |doc: &IndexedDoc| -> bool {
            let Some(cur) = file_freshness_stamp(&doc.abs_path) else {
                return true;
            };
            if cur != doc.stamp {
                return true;
            }
            // Guard against coarse-mtime filesystems (0 subsec nanos) within a 2-second window.
            cur.mtime_nanos == 0 && now_secs.saturating_sub(cur.mtime_secs) <= 2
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
}

struct CachedWorkspaceEntry {
    index: Arc<WorkspaceIndex>,
    dirty: Arc<AtomicBool>,
    mutated_paths: Arc<Mutex<Vec<PathBuf>>>,
    last_used: u64,
}

#[derive(Default)]
struct WorkspaceIndexCache {
    entries: HashMap<PathBuf, CachedWorkspaceEntry, FxBuildHasher>,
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
            },
            trigrams: Vec::new(),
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
            },
            trigrams: Vec::new(),
        };
    }
    let prev = total_bytes.fetch_add(stamp.len as usize, Ordering::Relaxed);
    if prev + (stamp.len as usize) > MAX_INDEX_TOTAL_BYTES {
        return BuiltDoc {
            doc: IndexedDoc {
                abs_path,
                rel_path,
                stamp,
                is_binary: false,
                is_oversized: true,
            },
            trigrams: Vec::new(),
        };
    }

    let Ok(file) = File::open(&abs_path) else {
        return BuiltDoc {
            doc: IndexedDoc {
                abs_path,
                rel_path,
                stamp,
                is_binary: false,
                is_oversized: false,
            },
            trigrams: Vec::new(),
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
            },
            trigrams: Vec::new(),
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
            },
            trigrams: Vec::new(),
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
        },
        trigrams,
    }
}

fn build_postings(doc_trigrams: &[Vec<u32>]) -> FxHashMap<u32, Vec<u32>> {
    let mut postings: FxHashMap<u32, Vec<u32>> = FxHashMap::default();
    for (doc_id, tris) in doc_trigrams.iter().enumerate() {
        let id = doc_id as u32;
        for &tri in tris {
            postings.entry(tri).or_default().push(id);
        }
    }
    postings
}

fn build_workspace_index(
    root: &Path,
    previous: Option<&WorkspaceIndex>,
    cancel: &AtomicBool,
) -> Option<WorkspaceIndex> {
    let started = Instant::now();
    let complete = AtomicBool::new(true);
    let file_count = AtomicUsize::new(0);
    let total_bytes = AtomicUsize::new(0);

    // Map previous rel_path -> index for zero-read incremental reuse.
    let prev_map: FxHashMap<&str, usize> = previous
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
                let rel_str = rel.to_string_lossy().replace('\\', "/");
                (canon, rel_str, st)
            } else {
                if !entry.file_type().is_some_and(|ft| ft.is_file())
                    || is_blocked_selt_internal_path(p)
                {
                    return WalkState::Continue;
                }
                let Some(st) = file_freshness_stamp(p) else {
                    return WalkState::Continue;
                };
                let Ok(rel) = p.strip_prefix(root_ref) else {
                    return WalkState::Continue;
                };
                (
                    p.to_path_buf(),
                    rel.to_string_lossy().replace('\\', "/"),
                    st,
                )
            };

            if file_count_ref.fetch_add(1, Ordering::Relaxed) >= MAX_INDEX_FILES {
                complete_ref.store(false, Ordering::Relaxed);
                return WalkState::Quit;
            }

            if let Some(prev_idx_table) = previous
                && let Some(&old_i) = prev_map_ref.get(rel_path.as_str())
                && prev_idx_table.docs[old_i].stamp == stamp
                && prev_idx_table.docs[old_i].abs_path == abs_path
            {
                let old_doc = prev_idx_table.docs[old_i].clone();
                let old_tris = prev_idx_table.doc_trigrams[old_i].clone();
                total_bytes_ref.fetch_add(stamp.len as usize, Ordering::Relaxed);
                acc.docs.push(BuiltDoc {
                    doc: old_doc,
                    trigrams: old_tris,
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
    built_docs.sort_by(|a, b| a.doc.rel_path.cmp(&b.doc.rel_path));
    built_docs.dedup_by(|a, b| a.doc.rel_path == b.doc.rel_path);

    let mut docs = Vec::with_capacity(built_docs.len());
    let mut doc_trigrams = Vec::with_capacity(built_docs.len());
    for bd in built_docs {
        docs.push(bd.doc);
        doc_trigrams.push(bd.trigrams);
    }
    let postings = build_postings(&doc_trigrams);

    let mut dir_stamps = collected_dirs
        .into_inner()
        .unwrap_or_else(|e| e.into_inner());
    dir_stamps.sort_by(|a, b| a.0.cmp(&b.0));
    dir_stamps.dedup_by(|a, b| a.0 == b.0);

    let mut gitignore_stamps = collected_ignores
        .into_inner()
        .unwrap_or_else(|e| e.into_inner());
    let git_exclude = root.join(".git/info/exclude");
    if let Some(st) = file_freshness_stamp(&git_exclude) {
        gitignore_stamps.push((git_exclude, Some(st)));
    }
    gitignore_stamps.sort_by(|a, b| a.0.cmp(&b.0));
    gitignore_stamps.dedup_by(|a, b| a.0 == b.0);

    Some(WorkspaceIndex {
        root: root.to_path_buf(),
        complete: complete.load(Ordering::Relaxed),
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

fn patch_stale_docs(prev: &WorkspaceIndex, stale_indices: &[usize]) -> WorkspaceIndex {
    let mut docs = prev.docs.clone();
    let mut doc_trigrams = prev.doc_trigrams.clone();
    let mut buf = Vec::new();
    let mut scratch = TrigramScratch::new();
    let dummy_bytes = AtomicUsize::new(0);

    let use_delta = stale_indices.len().saturating_mul(8) < prev.docs.len();
    let mut postings = if use_delta {
        prev.postings.clone()
    } else {
        FxHashMap::default()
    };

    for &idx in stale_indices {
        let old = &prev.docs[idx];
        let old_tris = std::mem::take(&mut doc_trigrams[idx]);
        let new_tris = if let Some(st) = file_freshness_stamp(&old.abs_path) {
            let built = read_and_extract_doc(
                old.abs_path.clone(),
                old.rel_path.clone(),
                st,
                &mut buf,
                &mut scratch,
                &dummy_bytes,
            );
            docs[idx] = built.doc;
            built.trigrams
        } else {
            // File disappeared; mark empty until next directory-change rebuild.
            docs[idx].is_binary = true;
            Vec::new()
        };
        if use_delta {
            apply_doc_trigram_delta(&mut postings, idx as u32, &old_tris, &new_tris);
        }
        doc_trigrams[idx] = new_tris;
    }

    if !use_delta {
        postings = build_postings(&doc_trigrams);
    }
    WorkspaceIndex {
        root: prev.root.clone(),
        complete: prev.complete,
        docs,
        dir_stamps: prev.dir_stamps.clone(),
        gitignore_stamps: prev.gitignore_stamps.clone(),
        postings,
        doc_trigrams,
    }
}

/// Obtain an always-fresh `Arc<WorkspaceIndex>` for canonical `root`.
/// Returns `None` if cancelled or if the workspace exceeds bounded index limits.
pub(crate) fn get_or_refresh_workspace_index(
    root: &Path,
    cancel: &AtomicBool,
    check_file_contents: bool,
) -> Option<Arc<WorkspaceIndex>> {
    let seq = ACCESS_SEQ.fetch_add(1, Ordering::Relaxed);
    let existing = {
        let mut guard = workspace_cache().lock().ok()?;
        guard.entries.get_mut(root).map(|entry| {
            entry.last_used = seq;
            (
                Arc::clone(&entry.index),
                Arc::clone(&entry.dirty),
                Arc::clone(&entry.mutated_paths),
            )
        })
    };

    let (fresh_index, dirty_flag, mutated_paths) = match existing {
        Some((idx, dirty, mutated)) => {
            let was_dirty = dirty.swap(false, Ordering::AcqRel);
            let pending_paths: Vec<PathBuf> = mutated
                .lock()
                .map(|mut g| std::mem::take(&mut *g))
                .unwrap_or_default();

            let mut unknown_mutated = false;
            let mut forced_stale: Vec<usize> = Vec::with_capacity(pending_paths.len());
            for p in &pending_paths {
                if let Some(pos) = idx.docs.iter().position(|d| d.abs_path == *p) {
                    forced_stale.push(pos);
                } else {
                    unknown_mutated = true;
                }
            }

            if was_dirty || unknown_mutated || !idx.complete || idx.dirs_or_ignores_changed() {
                let rebuilt = build_workspace_index(root, Some(&idx), cancel)?;
                (Arc::new(rebuilt), dirty, mutated)
            } else if check_file_contents {
                let mut stale = idx.find_stale_doc_indices();
                stale.extend(forced_stale);
                stale.sort_unstable();
                stale.dedup();
                if stale.is_empty() {
                    return Some(idx);
                }
                let patched = patch_stale_docs(&idx, &stale);
                (Arc::new(patched), dirty, mutated)
            } else {
                // Re-queue pending content mutations so a subsequent `grep` refreshes them.
                if !pending_paths.is_empty()
                    && let Ok(mut g) = mutated.lock()
                {
                    g.extend(pending_paths);
                }
                return Some(idx);
            }
        }
        None => {
            let built = build_workspace_index(root, None, cancel)?;
            (
                Arc::new(built),
                Arc::new(AtomicBool::new(false)),
                Arc::new(Mutex::new(Vec::new())),
            )
        }
    };

    if let Ok(mut guard) = workspace_cache().lock() {
        if guard.entries.len() >= MAX_CACHED_WORKSPACES
            && !guard.entries.contains_key(root)
            && let Some(evict_key) = guard
                .entries
                .iter()
                .min_by_key(|(_, v)| v.last_used)
                .map(|(k, _)| k.clone())
        {
            guard.entries.remove(&evict_key);
        }
        guard.entries.insert(
            root.to_path_buf(),
            CachedWorkspaceEntry {
                index: Arc::clone(&fresh_index),
                dirty: dirty_flag,
                mutated_paths,
                last_used: seq,
            },
        );
    }

    Some(fresh_index)
}

/// Mark the workspace index containing `root` dirty after an edit, write, patch, or bash mutation.
pub(crate) fn mark_workspace_dirty(root: &Path) {
    let canon = fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
    if let Ok(guard) = workspace_cache().lock() {
        for (cached_root, entry) in &guard.entries {
            if cached_root == &canon
                || is_under_root(&canon, cached_root)
                || is_under_root(cached_root, &canon)
            {
                entry.dirty.store(true, Ordering::Release);
            }
        }
    }
}

/// Record in $O(1)$ that one canonical file inside `root` was mutated, deferring delta trigram
/// patching until the next search so `edit`/`write_file` pay zero index rebuild latency.
pub(crate) fn notify_file_mutated(root: &Path, canon_file: &Path) {
    let Ok(guard) = workspace_cache().lock() else {
        return;
    };
    let Some(entry) = guard.entries.get(root) else {
        return;
    };
    if let Ok(mut pending) = entry.mutated_paths.lock() {
        if pending.len() >= 64 {
            pending.clear();
            entry.dirty.store(true, Ordering::Release);
            return;
        }
        if !pending.iter().any(|p| p == canon_file) {
            pending.push(canon_file.to_path_buf());
        }
        return;
    }
    entry.dirty.store(true, Ordering::Release);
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
}
