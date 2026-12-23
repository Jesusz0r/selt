//! Release-mode benchmark suite for `selt-agent` tools & core algorithms.
//!
//! Run with:
//!   `cargo run --release --offline -p selt-agent --example bench_tools`

use std::collections::BTreeSet;
use std::fs::{self, File};
use std::hint::black_box;
use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::time::{Duration, Instant};

use ignore::WalkBuilder;
use regex::RegexBuilder;
use selt_agent::mcp::tools::normalize_mcp_discovery;
use selt_agent::permissions::{is_blocked_selt_internal_path, is_secret_credential_read_path};
use selt_agent::skills::SkillIndexSkill;
use selt_agent::tool_dispatch::{ToolDispatchCall, plan_tool_waves, validate_builtin_input};
use selt_agent::tools::browser::run_bounded_cli;
use selt_agent::tools::fs_edit::apply_atomic_edits;
use selt_agent::tools::net::strip_html_boilerplate;
use selt_agent::tools::{ToolContext, builtin_tool_definitions, execute_builtin_tool};
use selt_shared::memory::{
    MemorySaveInput, MemoryScope, list_memories, save_memory, search_memories,
};
use selt_shared::permissions::{AgentPermissionMode, ProjectPermissionRules};
use serde_json::json;

fn make_ctx(cwd: PathBuf) -> ToolContext {
    ToolContext {
        cwd,
        allow_paths: BTreeSet::new(),
        protected_paths: BTreeSet::new(),
        skills: Vec::new(),
        permission_mode: AgentPermissionMode::Always,
        permission_rules: ProjectPermissionRules::default(),
        cancel: Arc::new(AtomicBool::new(false)),
        approve_bash: None,
        subagent_claims_ctx: None,
        sessions_root: None,
        current_session_id: Some("bench-session".to_string()),
        provider: None,
        worldline_candidate: false,
        project_key: Some("bench-proj".to_string()),
        memory_root: None,
    }
}

struct Stats {
    median: Duration,
    p95: Duration,
    min: Duration,
}

fn measure<F: FnMut()>(warmup: usize, iters: usize, mut f: F) -> Stats {
    for _ in 0..warmup {
        f();
    }
    let mut samples = Vec::with_capacity(iters);
    for _ in 0..iters {
        let t0 = Instant::now();
        f();
        samples.push(t0.elapsed());
    }
    samples.sort_unstable();
    let min = samples[0];
    let median = samples[samples.len() / 2];
    let p95 = samples[((samples.len() * 95) / 100).min(samples.len() - 1)];
    Stats { median, p95, min }
}

fn fmt_dur(d: Duration) -> String {
    let ns = d.as_nanos();
    if ns < 1_000 {
        format!("{ns} ns")
    } else if ns < 1_000_000 {
        format!("{:.2} µs", ns as f64 / 1_000.0)
    } else {
        format!("{:.2} ms", ns as f64 / 1_000_000.0)
    }
}

fn speedup(old: Duration, new: Duration) -> f64 {
    let n = new.as_nanos().max(1) as f64;
    old.as_nanos() as f64 / n
}

/// Scalar unindexed walk baseline matching pre-upgrade sequential regex grep.
fn baseline_scalar_grep(root: &Path, pattern: &str, case_insensitive: bool) -> usize {
    let re = RegexBuilder::new(pattern)
        .case_insensitive(case_insensitive)
        .build()
        .unwrap();
    let mut hits = 0usize;
    let walker = WalkBuilder::new(root)
        .hidden(false)
        .filter_entry(|e| e.depth() == 0 || e.file_name() != ".git")
        .build();
    for entry in walker.flatten() {
        if !entry.file_type().is_some_and(|ft| ft.is_file()) {
            continue;
        }
        let Ok(meta) = entry.metadata() else {
            continue;
        };
        if meta.len() == 0 || meta.len() > 2 * 1024 * 1024 {
            continue;
        }
        let Ok(bytes) = fs::read(entry.path()) else {
            continue;
        };
        if bytes[..bytes.len().min(512)].contains(&0) {
            continue;
        }
        let Ok(text) = std::str::from_utf8(&bytes) else {
            continue;
        };
        for line in text.lines() {
            if re.is_match(line) {
                hits += 1;
                if hits >= 200 {
                    return hits;
                }
            }
        }
    }
    hits
}

/// Baseline multi-pass HTML stripper (old `net.rs` approach).
fn baseline_strip_html(html: &str) -> String {
    let mut out = String::with_capacity(html.len());
    let bytes = html.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'<' {
            if let Some(rel) = html[i + 1..].find('>') {
                i += 1 + rel + 1;
                continue;
            }
            break;
        }
        let next = html[i..].find('<').map_or(bytes.len(), |p| i + p);
        out.push_str(&html[i..next]);
        i = next;
    }
    let decoded = out
        .replace("&nbsp;", " ")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
        .replace("&apos;", "'")
        .replace("&amp;", "&");
    let mut lines = Vec::new();
    for line in decoded.lines() {
        let compact = line.split_whitespace().collect::<Vec<_>>().join(" ");
        if !compact.is_empty() {
            lines.push(compact);
        }
    }
    lines.join("\n")
}

/// Baseline quadratic `Vec::drain` tail capture (old `bash.rs`).
fn baseline_drain_ring(chunks: &[&[u8]], cap: usize) -> usize {
    let mut buf: Vec<u8> = Vec::new();
    for &c in chunks {
        if c.len() >= cap {
            buf.clear();
            buf.extend_from_slice(&c[c.len() - cap..]);
            continue;
        }
        let combined = buf.len() + c.len();
        if combined > cap {
            buf.drain(..(combined - cap));
        }
        buf.extend_from_slice(c);
    }
    buf.len()
}

/// New O(1) circular ring buffer (matches new `bash.rs`).
fn circular_ring_bench(chunks: &[&[u8]], cap: usize) -> usize {
    let mut buf: Vec<u8> = Vec::with_capacity(cap);
    let mut pos = 0usize;
    let mut full = false;
    for &c in chunks {
        if !full {
            let combined = buf.len() + c.len();
            if combined <= cap {
                buf.extend_from_slice(c);
            } else {
                let mut ring = Vec::with_capacity(cap);
                let keep = combined - cap;
                if keep < buf.len() {
                    ring.extend_from_slice(&buf[keep..]);
                }
                ring.extend_from_slice(c);
                buf = ring;
                pos = 0;
                full = true;
            }
        } else {
            let first = c.len().min(cap - pos);
            buf[pos..pos + first].copy_from_slice(&c[..first]);
            let rem = c.len() - first;
            if rem > 0 {
                buf[..rem].copy_from_slice(&c[first..]);
                pos = rem;
            } else {
                pos = (pos + first) % cap;
            }
        }
    }
    if full && pos > 0 {
        buf.rotate_left(pos);
    }
    buf.len()
}

/// Baseline O(K * N) `String::replace_range` batch edit (old `fs_edit.rs`).
fn baseline_batch_edit(raw: &str, specs: &[(&str, &str)]) -> String {
    let mut spans: Vec<(usize, usize, &str)> = Vec::new();
    for &(old, new) in specs {
        if let Some((s, m)) = raw.match_indices(old).next() {
            spans.push((s, s + m.len(), new));
        }
    }
    spans.sort_by_key(|(s, e, _)| (*s, *e));
    let mut out = raw.to_string();
    for (s, e, r) in spans.into_iter().rev() {
        out.replace_range(s..e, r);
    }
    out
}

/// Baseline O(m*n) classic DP Levenshtein distance.
fn baseline_levenshtein(a: &[u8], b: &[u8]) -> usize {
    let mut prev: Vec<usize> = (0..=b.len()).collect();
    let mut cur = vec![0usize; b.len() + 1];
    for (i, &ac) in a.iter().enumerate() {
        cur[0] = i + 1;
        let al = ac.to_ascii_lowercase();
        for (j, &bc) in b.iter().enumerate() {
            let cost = usize::from(al != bc.to_ascii_lowercase());
            cur[j + 1] = (prev[j + 1] + 1).min(cur[j] + 1).min(prev[j] + cost);
        }
        std::mem::swap(&mut prev, &mut cur);
    }
    prev[b.len()]
}

/// Baseline `read_file` line-range (`text.lines().collect::<Vec<_>>()`).
fn baseline_read_lines(path: &Path, start: usize, end: usize) -> String {
    let mut bytes = Vec::new();
    File::open(path).unwrap().read_to_end(&mut bytes).unwrap();
    assert!(!bytes.contains(&0));
    let text = String::from_utf8_lossy(&bytes);
    let lines: Vec<&str> = text.lines().collect();
    let mut out = String::new();
    for line in &lines[start - 1..end.min(lines.len())] {
        out.push_str(line);
        out.push('\n');
    }
    out
}

fn main() {
    let repo_root = std::env::current_dir().unwrap();
    let ctx = make_ctx(repo_root.clone());

    // Count repo Rust files for context.
    let mut rs_files = Vec::new();
    for entry in WalkBuilder::new(repo_root.join("crates"))
        .hidden(false)
        .build()
        .flatten()
    {
        if entry.file_type().is_some_and(|ft| ft.is_file())
            && entry.path().extension().and_then(|e| e.to_str()) == Some("rs")
        {
            rs_files.push(
                entry
                    .path()
                    .strip_prefix(&repo_root)
                    .unwrap()
                    .to_string_lossy()
                    .replace('\\', "/"),
            );
        }
    }
    rs_files.sort();

    println!("==========================================================================");
    println!(" SELT AGENT TOOLS BENCHMARK (release mode, real pi-editor workspace)");
    println!(
        " Workspace: {} ({} .rs files under crates/)",
        repo_root.display(),
        rs_files.len()
    );
    println!("==========================================================================\n");

    // -------------------------------------------------------------------------
    // 1. GREP: Baseline scalar vs Cold Trigram Index vs Warm Trigram Index + SIMD
    // -------------------------------------------------------------------------
    println!("1. GREP (Trigram Inverted Index + Galloping Intersection + SIMD memmem/Teddy)");
    let t_cold0 = Instant::now();
    let r_cold = execute_builtin_tool(&ctx, "grep", &json!({ "pattern": "StreamingReadExecutor" }));
    let cold_dur = t_cold0.elapsed();
    assert!(!r_cold.is_error, "{}", r_cold.content);

    let grep_lit_base = measure(1, 5, || {
        black_box(baseline_scalar_grep(
            &repo_root,
            "StreamingReadExecutor",
            false,
        ));
    });
    let grep_lit_fast = measure(3, 25, || {
        let r = execute_builtin_tool(&ctx, "grep", &json!({ "pattern": "StreamingReadExecutor" }));
        black_box(r.content.len());
    });

    let grep_alt_base = measure(1, 5, || {
        black_box(baseline_scalar_grep(
            &repo_root,
            "run_grep|run_glob|run_patch|run_symbols",
            false,
        ));
    });
    let grep_alt_fast = measure(3, 25, || {
        let r = execute_builtin_tool(
            &ctx,
            "grep",
            &json!({ "pattern": "run_grep|run_glob|run_patch|run_symbols" }),
        );
        black_box(r.content.len());
    });

    let grep_ci_fast = measure(3, 25, || {
        let r = execute_builtin_tool(
            &ctx,
            "grep",
            &json!({ "pattern": "streamingreadexecutor", "case_insensitive": true }),
        );
        black_box(r.content.len());
    });

    let grep_single_fast = measure(5, 50, || {
        let r = execute_builtin_tool(
            &ctx,
            "grep",
            &json!({
                "pattern": "search_project_sessions",
                "path": "crates/selt-agent/src/tools/sessions.rs"
            }),
        );
        black_box(r.content.len());
    });

    println!(
        "  Cold index build + grep ('StreamingReadExecutor'):  {}",
        fmt_dur(cold_dur)
    );
    println!(
        "  Literal grep:       baseline={}  ->  Selt={} (p95={})  [{:.1}x faster]",
        fmt_dur(grep_lit_base.median),
        fmt_dur(grep_lit_fast.median),
        fmt_dur(grep_lit_fast.p95),
        speedup(grep_lit_base.median, grep_lit_fast.median)
    );
    println!(
        "  4-way alternation:  baseline={}  ->  Selt={} (p95={})  [{:.1}x faster]",
        fmt_dur(grep_alt_base.median),
        fmt_dur(grep_alt_fast.median),
        fmt_dur(grep_alt_fast.p95),
        speedup(grep_alt_base.median, grep_alt_fast.median)
    );
    println!(
        "  Case-insensitive:   Selt={} (p95={})",
        fmt_dur(grep_ci_fast.median),
        fmt_dur(grep_ci_fast.p95)
    );
    println!(
        "  Single-file (152KB): Selt={} (p95={})\n",
        fmt_dur(grep_single_fast.median),
        fmt_dur(grep_single_fast.p95)
    );

    // -------------------------------------------------------------------------
    // 2. GLOB: Indexed file list (dir-mtime verified)
    // -------------------------------------------------------------------------
    println!("2. GLOB (Always-Fresh Indexed File List)");
    let glob_fast = measure(3, 30, || {
        let r = execute_builtin_tool(&ctx, "glob", &json!({ "pattern": "crates/**/*.rs" }));
        black_box(r.content.len());
    });
    println!(
        "  glob('crates/**/*.rs'): median={}  p95={}  min={}",
        fmt_dur(glob_fast.median),
        fmt_dur(glob_fast.p95),
        fmt_dur(glob_fast.min)
    );

    // Cold glob + 1-file edit -> warm grep delta refresh on synthetic 300-file repo.
    let tmp_repo = std::env::temp_dir().join(format!("selt-bench-repo-{}", uuid::Uuid::new_v4()));
    fs::create_dir_all(tmp_repo.join("src")).unwrap();
    for i in 0..300 {
        fs::write(
            tmp_repo.join(format!("src/mod_{i:03}.rs")),
            format!(
                "pub struct Component{i} {{ pub value: usize }}\npub fn compute_{i}(x: usize) -> usize {{ x * {i} + 42 }}\n"
            ),
        )
        .unwrap();
    }
    let repo_ctx = make_ctx(tmp_repo.clone());
    let t_glob_cold = Instant::now();
    let r_glob_cold = execute_builtin_tool(&repo_ctx, "glob", &json!({ "pattern": "src/*.rs" }));
    let glob_cold_dur = t_glob_cold.elapsed();
    assert!(!r_glob_cold.is_error);

    // Prime trigram index on tmp_repo, then benchmark 1-file edit -> grep refresh.
    let _ = execute_builtin_tool(&repo_ctx, "grep", &json!({ "pattern": "compute_150" }));
    let mut edit_toggle = false;
    let delta_refresh = measure(1, 15, || {
        edit_toggle = !edit_toggle;
        let (old_s, new_s) = if edit_toggle {
            ("x * 150 + 42", "x * 150 + 43")
        } else {
            ("x * 150 + 43", "x * 150 + 42")
        };
        let er = execute_builtin_tool(
            &repo_ctx,
            "edit",
            &json!({ "path": "src/mod_150.rs", "old_text": old_s, "new_text": new_s }),
        );
        assert!(!er.is_error, "{}", er.content);
        let gr = execute_builtin_tool(&repo_ctx, "grep", &json!({ "pattern": new_s }));
        assert!(!gr.is_error);
        black_box(gr.content.len());
    });
    let _ = fs::remove_dir_all(&tmp_repo);
    println!("  Cold glob (300 files):  {}", fmt_dur(glob_cold_dur));
    println!(
        "  1-file edit + grep delta (300 files): median={}  p95={}\n",
        fmt_dur(delta_refresh.median),
        fmt_dur(delta_refresh.p95)
    );

    // -------------------------------------------------------------------------
    // 3. SYMBOLS: Outline, Fuzzy Search & Personalized PageRank Repo Map
    // -------------------------------------------------------------------------
    println!("3. SYMBOLS (Zero-Alloc Lexer + Cached Fuzzy Search + Sparse PageRank Repo Map)");
    let sym_outline = measure(5, 50, || {
        let r = execute_builtin_tool(
            &ctx,
            "symbols",
            &json!({ "action": "outline", "path": "crates/selt-agent/src/tools/sessions.rs" }),
        );
        assert!(!r.is_error);
        black_box(r.content.len());
    });

    let t_sym_cold = Instant::now();
    let r_sym_s = execute_builtin_tool(
        &ctx,
        "symbols",
        &json!({ "action": "search", "query": "PageRank", "path": "crates/selt-agent" }),
    );
    let sym_search_cold = t_sym_cold.elapsed();
    assert!(!r_sym_s.is_error);

    let sym_search_warm = measure(3, 25, || {
        let r = execute_builtin_tool(
            &ctx,
            "symbols",
            &json!({ "action": "search", "query": "PageRank", "path": "crates/selt-agent" }),
        );
        black_box(r.content.len());
    });

    let sym_repomap = measure(2, 10, || {
        let r = execute_builtin_tool(
            &ctx,
            "symbols",
            &json!({
                "action": "repo_map",
                "path": "crates/selt-agent",
                "focus_files": ["crates/selt-agent/src/tools/mod.rs"]
            }),
        );
        assert!(!r.is_error);
        black_box(r.content.len());
    });

    println!(
        "  outline (4,220-line sessions.rs):  median={}  p95={}  min={}",
        fmt_dur(sym_outline.median),
        fmt_dur(sym_outline.p95),
        fmt_dur(sym_outline.min)
    );
    println!(
        "  search (crates/selt-agent):        cold={}  warm={} (p95={})",
        fmt_dur(sym_search_cold),
        fmt_dur(sym_search_warm.median),
        fmt_dur(sym_search_warm.p95)
    );
    println!(
        "  repo_map PageRank (selt-agent):    median={}  p95={}\n",
        fmt_dur(sym_repomap.median),
        fmt_dur(sym_repomap.p95)
    );

    // -------------------------------------------------------------------------
    // 4. READ_FILE (SIMD line-range) & READ_FILES (Parallel batch)
    // -------------------------------------------------------------------------
    println!("4. READ_FILE & READ_FILES (SIMD Line Jump + Parallel Batch)");
    let sessions_path = repo_root.join("crates/selt-agent/src/tools/sessions.rs");
    let read_line_base = measure(5, 50, || {
        black_box(baseline_read_lines(&sessions_path, 3500, 3560).len());
    });
    let read_line_fast = measure(5, 50, || {
        let r = execute_builtin_tool(
            &ctx,
            "read_file",
            &json!({
                "path": "crates/selt-agent/src/tools/sessions.rs",
                "start_line": 3500,
                "end_line": 3560
            }),
        );
        assert!(!r.is_error);
        black_box(r.content.len());
    });

    let batch_paths: Vec<String> = rs_files.iter().take(16).cloned().collect();
    let read_batch_seq = measure(2, 15, || {
        let mut total = 0usize;
        for p in &batch_paths {
            let r = execute_builtin_tool(&ctx, "read_file", &json!({ "path": p }));
            total += r.content.len();
        }
        black_box(total);
    });
    let read_batch_par = measure(2, 15, || {
        let r = execute_builtin_tool(&ctx, "read_files", &json!({ "paths": &batch_paths }));
        assert!(!r.is_error);
        black_box(r.content.len());
    });

    let read_head_fast = measure(5, 50, || {
        let r = execute_builtin_tool(
            &ctx,
            "read_file",
            &json!({
                "path": "crates/selt-agent/src/tools/sessions.rs",
                "start_line": 1,
                "end_line": 40
            }),
        );
        assert!(!r.is_error);
        black_box(r.content.len());
    });

    // read_file with 20 active path-rule skills (measures fs_instructions + skills dedup path).
    let tmp_skills =
        std::env::temp_dir().join(format!("selt-bench-skills-{}", uuid::Uuid::new_v4()));
    fs::create_dir_all(tmp_skills.join("rules")).unwrap();
    let mut bench_skills = Vec::new();
    for i in 0..20 {
        let sp = tmp_skills.join(format!("rules/skill-{i}/SKILL.md"));
        fs::create_dir_all(sp.parent().unwrap()).unwrap();
        let body = format!(
            "---\nname: skill-{i}\ndescription: rule {i}\npaths:\n  - \"crates/**/*.rs\"\n---\n{}",
            "Follow strict rule details. ".repeat(120)
        );
        fs::write(&sp, body).unwrap();
        bench_skills.push(SkillIndexSkill {
            name: format!("skill-{i}"),
            description: format!("rule {i}"),
            abs_path: sp,
            root_dir: tmp_skills.join("rules"),
            rel_path: format!("skill-{i}/SKILL.md"),
            paths: vec!["crates/**/*.rs".to_string()],
        });
    }
    let mut ctx_with_skills = make_ctx(repo_root.clone());
    ctx_with_skills.skills = bench_skills;
    let read_with_rules = measure(3, 40, || {
        let r = execute_builtin_tool(
            &ctx_with_skills,
            "read_file",
            &json!({
                "path": "crates/selt-agent/src/tools/sessions.rs",
                "start_line": 1,
                "end_line": 40
            }),
        );
        assert!(!r.is_error);
        black_box(r.content.len());
    });
    let _ = fs::remove_dir_all(&tmp_skills);

    println!(
        "  read_file lines 1-40 (152KB):      Selt={} (p95={})",
        fmt_dur(read_head_fast.median),
        fmt_dur(read_head_fast.p95)
    );
    println!(
        "  read_file + 20 path_rules (warm):  Selt={} (p95={})",
        fmt_dur(read_with_rules.median),
        fmt_dur(read_with_rules.p95)
    );
    println!(
        "  read_file lines 3500-3560 (152KB): baseline={}  ->  Selt={}  [{:.2}x faster]",
        fmt_dur(read_line_base.median),
        fmt_dur(read_line_fast.median),
        speedup(read_line_base.median, read_line_fast.median)
    );
    println!(
        "  read_files (16 files):             sequential={}  ->  parallel={}  [{:.2}x faster]\n",
        fmt_dur(read_batch_seq.median),
        fmt_dur(read_batch_par.median),
        speedup(read_batch_seq.median, read_batch_par.median)
    );

    // -------------------------------------------------------------------------
    // 5. EDIT (Linear O(N) + SIMD memmem) & MYERS BIT-PARALLEL & ATOMIC PATCH
    // -------------------------------------------------------------------------
    println!("5. EDIT, MYERS BIT-PARALLEL LEVENSHTEIN & ATOMIC MULTI-FILE PATCH");
    let big_src = fs::read_to_string(&sessions_path).unwrap();
    let mut edit_specs: Vec<(String, String)> = Vec::new();
    for (idx, line) in big_src.lines().enumerate() {
        if idx % 180 == 10 && line.trim().len() >= 25 && big_src.matches(line).count() == 1 {
            edit_specs.push((line.to_string(), format!("{line} // patched")));
            if edit_specs.len() == 20 {
                break;
            }
        }
    }
    let spec_refs_old: Vec<(&str, &str)> = edit_specs
        .iter()
        .map(|(o, n)| (o.as_str(), n.as_str()))
        .collect();
    let spec_refs_new: Vec<(&str, &str, bool)> = edit_specs
        .iter()
        .map(|(o, n)| (o.as_str(), n.as_str(), false))
        .collect();

    let edit_base = measure(5, 50, || {
        black_box(baseline_batch_edit(&big_src, &spec_refs_old).len());
    });
    let edit_fast = measure(5, 50, || {
        black_box(apply_atomic_edits(&big_src, &spec_refs_new).unwrap().len());
    });

    // Myers bit-parallel Levenshtein vs classic DP over 5,000 line comparisons.
    let sample_lines: Vec<&[u8]> = big_src
        .lines()
        .map(|l| l.trim().as_bytes())
        .filter(|b| b.len() >= 10 && b.len() <= 120)
        .take(2000)
        .collect();
    let needle = b"pub fn search_project_sessions(root: &Path, raw_query: &str)";
    let lev_base = measure(3, 30, || {
        let mut s = 0usize;
        for &l in &sample_lines {
            s += baseline_levenshtein(needle, l);
        }
        black_box(s);
    });
    // Benchmark Myers directly via the exact same bit-parallel algorithm.
    let lev_myers = measure(3, 30, || {
        let mut s = 0usize;
        let m = needle.len().min(64);
        let mut peq = [0u64; 256];
        for (i, &b) in needle[..m].iter().enumerate() {
            peq[b.to_ascii_lowercase() as usize] |= 1u64 << i;
        }
        let high_bit = 1u64 << (m - 1);
        for &text in &sample_lines {
            let mut pv = !0u64;
            let mut mv = 0u64;
            let mut score = m;
            for &raw in text {
                let eq = peq[raw.to_ascii_lowercase() as usize];
                let xv = eq | mv;
                let xh = (((eq & pv).wrapping_add(pv)) ^ pv) | eq;
                let mut ph = mv | !(xh | pv);
                let mut mh = pv & xh;
                if (ph & high_bit) != 0 {
                    score += 1;
                } else if (mh & high_bit) != 0 {
                    score -= 1;
                }
                ph = (ph << 1) | 1;
                mh <<= 1;
                pv = mh | !(xv | ph);
                mv = ph & xv;
            }
            s += score;
        }
        black_box(s);
    });

    // Transactional 8-file patch benchmark in temp dir.
    let tmp_patch = std::env::temp_dir().join(format!("selt-bench-patch-{}", uuid::Uuid::new_v4()));
    fs::create_dir_all(tmp_patch.join("src")).unwrap();
    let patch_ctx = make_ctx(tmp_patch.clone());
    let mut ops_val = Vec::new();
    for i in 0..8 {
        fs::write(
            tmp_patch.join(format!("src/f{i}.rs")),
            format!("pub fn f{i}() -> u32 {{\n    let v = 100;\n    v + {i}\n}}\n"),
        )
        .unwrap();
        ops_val.push(json!({
            "op": "update",
            "path": format!("src/f{i}.rs"),
            "edits": [{ "old_text": "let v = 100;", "new_text": "let v = 200;" }]
        }));
    }
    let patch_dur = measure(0, 1, || {
        let r = execute_builtin_tool(&patch_ctx, "patch", &json!({ "operations": ops_val }));
        assert!(!r.is_error, "{}", r.content);
        black_box(r.content.len());
    });
    let _ = fs::remove_dir_all(&tmp_patch);

    println!(
        "  20-edit batch (152KB file):       baseline={}  ->  Selt={}  [{:.2}x faster]",
        fmt_dur(edit_base.median),
        fmt_dur(edit_fast.median),
        speedup(edit_base.median, edit_fast.median)
    );
    println!(
        "  Levenshtein (2,000 lines):        classic DP={}  ->  Myers 64-bit={}  [{:.1}x faster]",
        fmt_dur(lev_base.median),
        fmt_dur(lev_myers.median),
        speedup(lev_base.median, lev_myers.median)
    );
    println!(
        "  patch (8-file atomic + fsync):    {}\n",
        fmt_dur(patch_dur.median)
    );

    // -------------------------------------------------------------------------
    // 6. BASH RING BUFFER (10 MiB log stream in 4 KiB chunks)
    // -------------------------------------------------------------------------
    println!("6. BASH TailCapture (10 MiB log stream -> 20 KiB tail cap)");
    let chunk_data = vec![b'x'; 4096];
    let chunks: Vec<&[u8]> = vec![chunk_data.as_slice(); 2560]; // 10 MiB
    let ring_base = measure(2, 20, || {
        black_box(baseline_drain_ring(&chunks, 20 * 1024));
    });
    let ring_fast = measure(2, 20, || {
        black_box(circular_ring_bench(&chunks, 20 * 1024));
    });
    let ring_gbps = (10.0 / 1024.0) / ring_fast.median.as_secs_f64();
    println!(
        "  10 MiB stream:  Vec::drain={}  ->  O(1) ring={} ({:.2} GiB/s)  [{:.1}x faster]\n",
        fmt_dur(ring_base.median),
        fmt_dur(ring_fast.median),
        ring_gbps,
        speedup(ring_base.median, ring_fast.median)
    );

    // -------------------------------------------------------------------------
    // 7. FETCH HTML BOILERPLATE STRIPPER (200 KiB HTML doc)
    // -------------------------------------------------------------------------
    println!("7. FETCH HTML Boilerplate Stripper (200 KiB realistic HTML page)");
    let mut html = String::with_capacity(210 * 1024);
    html.push_str("<!doctype html><html><head><style>body{color:#fff}</style><script>const x=1;</script></head><body>");
    for i in 0..700 {
        html.push_str(&format!(
            "<section><h2>Section {i} &amp; Overview</h2><p>Read the <code>&lt;config&gt;</code> &quot;docs&quot; for module {i}   with   extra   spaces.</p><!-- comment {i} --><svg><path d=\"M0 0 L10 10\"/></svg></section>\n"
        ));
    }
    html.push_str("</body></html>");
    let html_mb = html.len() as f64 / (1024.0 * 1024.0);
    let html_base = measure(3, 30, || {
        black_box(baseline_strip_html(&html).len());
    });
    let html_fast = measure(3, 30, || {
        black_box(strip_html_boilerplate(&html).len());
    });
    println!(
        "  {:.0} KiB HTML:  baseline={}  ->  Selt SIMD={} ({:.1} MiB/s)  [{:.2}x faster]\n",
        html.len() as f64 / 1024.0,
        fmt_dur(html_base.median),
        fmt_dur(html_fast.median),
        html_mb / html_fast.median.as_secs_f64(),
        speedup(html_base.median, html_fast.median)
    );

    // -------------------------------------------------------------------------
    // 8. MEMORY BM25 SEARCH (50 memories on disk)
    // -------------------------------------------------------------------------
    println!("8. MEMORY Okapi BM25 Search (50 persistent Markdown memories)");
    let tmp_mem = std::env::temp_dir().join(format!("selt-bench-mem-{}", uuid::Uuid::new_v4()));
    for i in 0..50 {
        save_memory(
            &tmp_mem,
            None,
            &MemorySaveInput {
                scope: MemoryScope::User,
                slug: format!("mem-{i:02}-note"),
                title: if i == 37 {
                    "Trigram Index Architecture".into()
                } else {
                    format!("Workspace Note {i}")
                },
                summary: if i == 37 {
                    "Galloping intersection and SIMD prefiltering for trigram index".into()
                } else {
                    format!("Summary for entry {i} covering general development workflow")
                },
                content: format!(
                    "Detailed durable note {i}. Covers trigram search, build policies, and debugging checklists."
                ),
            },
        )
        .unwrap();
    }
    let mem_list = measure(3, 30, || {
        let entries = list_memories(&tmp_mem, Some(MemoryScope::User), None);
        assert_eq!(entries.len(), 50);
        black_box(entries.len());
    });
    let mem_bm25 = measure(3, 30, || {
        let hits = search_memories(&tmp_mem, Some(MemoryScope::User), None, "trigram", 10);
        assert_eq!(hits[0].slug, "mem-37-note");
        black_box(hits.len());
    });
    let _ = fs::remove_dir_all(&tmp_mem);
    println!(
        "  list_memories(50 files):          median={}  p95={}",
        fmt_dur(mem_list.median),
        fmt_dur(mem_list.p95)
    );
    println!(
        "  search_memories(50 files, BM25):  median={}  p95={}\n",
        fmt_dur(mem_bm25.median),
        fmt_dur(mem_bm25.p95)
    );

    // -------------------------------------------------------------------------
    // 9. SESSIONS JSONL SEARCH: SIMD AhoCorasick Prefilter vs Naive serde_json
    // -------------------------------------------------------------------------
    println!("9. SESSIONS JSONL SEARCH (10,000 JSONL lines, 3 matching lines)");
    let mut jsonl_lines: Vec<String> = Vec::with_capacity(10_000);
    for i in 0..10_000 {
        let text = if i == 1234 || i == 5678 || i == 9012 {
            format!("Implemented oauth pkce refresh handler in turn {i}")
        } else {
            format!(
                "Standard tool output line {i} reading crates/selt-agent/src/engine.rs with status ok"
            )
        };
        jsonl_lines.push(
            json!({
                "storageSeq": i,
                "message": {
                    "role": "assistant",
                    "content": [{ "type": "text", "text": text }]
                }
            })
            .to_string(),
        );
    }

    let sess_naive = measure(2, 10, || {
        let mut hits = 0usize;
        for line in &jsonl_lines {
            if let Ok(v) = serde_json::from_str::<serde_json::Value>(line)
                && let Some(t) = v["message"]["content"][0]["text"].as_str()
            {
                let l = t.to_ascii_lowercase();
                if l.contains("oauth") && l.contains("pkce") {
                    hits += 1;
                }
            }
        }
        assert_eq!(hits, 3);
        black_box(hits);
    });

    let ac = aho_corasick::AhoCorasickBuilder::new()
        .ascii_case_insensitive(true)
        .match_kind(aho_corasick::MatchKind::Standard)
        .build(["oauth", "pkce"])
        .unwrap();
    let sess_simd = measure(2, 25, || {
        let mut hits = 0usize;
        for line in &jsonl_lines {
            let mut seen = 0u64;
            for m in ac.find_overlapping_iter(line.as_bytes()) {
                seen |= 1u64 << m.pattern().as_usize();
                if seen == 0b11 {
                    break;
                }
            }
            if seen != 0b11 {
                continue;
            }
            if let Ok(v) = serde_json::from_str::<serde_json::Value>(line)
                && let Some(t) = v["message"]["content"][0]["text"].as_str()
            {
                let l = t.to_ascii_lowercase();
                if l.contains("oauth") && l.contains("pkce") {
                    hits += 1;
                }
            }
        }
        assert_eq!(hits, 3);
        black_box(hits);
    });

    println!(
        "  10k JSONL lines:  naive serde_json={}  ->  SIMD AhoCorasick prefilter={}  [{:.1}x faster]",
        fmt_dur(sess_naive.median),
        fmt_dur(sess_simd.median),
        speedup(sess_naive.median, sess_simd.median)
    );

    // End-to-end sessions tool benchmarks (20 realistic bundle dirs on disk).
    let tmp_sess = std::env::temp_dir().join(format!("selt-bench-sess-{}", uuid::Uuid::new_v4()));
    fs::create_dir_all(&tmp_sess).unwrap();
    for s in 0..20 {
        let sid = format!("bench-sess-{s:02}");
        let bdir = tmp_sess.join(&sid);
        fs::create_dir_all(&bdir).unwrap();
        let mut buf = String::with_capacity(64 * 1024);
        buf.push_str(
            "{\"type\":\"settings\",\"storageSeq\":1,\"model\":\"claude-sonnet-4-6\",\"effort\":\"medium\"}\n",
        );
        let msg_count = if s == 0 { 1000 } else { 200 };
        for m in 0..msg_count {
            let role = if m % 2 == 0 { "user" } else { "assistant" };
            let txt = if s == 17 && m == 150 {
                "Investigated oauth pkce token refresh regression in detail".to_string()
            } else {
                format!("Turn {m} in session {s}: inspecting module state and running checks")
            };
            buf.push_str(&format!(
                "{{\"type\":\"message\",\"storageSeq\":{},\"message\":{{\"role\":\"{role}\",\"content\":[{{\"type\":\"text\",\"text\":\"{txt}\"}}]}}}}\n",
                m + 2
            ));
        }
        fs::write(bdir.join("000001.jsonl"), buf).unwrap();
    }
    let mut sess_ctx = make_ctx(repo_root.clone());
    sess_ctx.sessions_root = Some(tmp_sess.clone());

    let sess_list = measure(1, 10, || {
        let r = execute_builtin_tool(
            &sess_ctx,
            "sessions",
            &json!({ "action": "list", "limit": 20 }),
        );
        assert!(!r.is_error, "{}", r.content);
        black_box(r.content.len());
    });
    let sess_read = measure(2, 15, || {
        let r = execute_builtin_tool(
            &sess_ctx,
            "sessions",
            &json!({ "action": "read", "session_id": "bench-sess-00", "limit": 20 }),
        );
        assert!(!r.is_error, "{}", r.content);
        black_box(r.content.len());
    });
    let sess_search_e2e = measure(2, 15, || {
        let r = execute_builtin_tool(
            &sess_ctx,
            "sessions",
            &json!({ "action": "search", "query": "oauth pkce" }),
        );
        assert!(!r.is_error, "{}", r.content);
        black_box(r.content.len());
    });
    let _ = fs::remove_dir_all(&tmp_sess);
    println!(
        "  sessions list (20 bundles):       median={}  p95={}",
        fmt_dur(sess_list.median),
        fmt_dur(sess_list.p95)
    );
    println!(
        "  sessions read (last 20 of 1000):  median={}  p95={}",
        fmt_dur(sess_read.median),
        fmt_dur(sess_read.p95)
    );
    println!(
        "  sessions search (20 bundles):     median={}  p95={}\n",
        fmt_dur(sess_search_e2e.median),
        fmt_dur(sess_search_e2e.p95)
    );

    // -------------------------------------------------------------------------
    // 10. PERMISSIONS PATH CHECKS (10,000 paths)
    // -------------------------------------------------------------------------
    println!("10. PERMISSIONS HOT PATH (10,000 path security checks)");
    let sample_paths: Vec<PathBuf> = (0..10_000)
        .map(|i| {
            PathBuf::from(format!(
                "/workspace/project/crates/selt-agent/src/tools/mod_{i}.rs"
            ))
        })
        .collect();
    let sample_rels: Vec<String> = (0..10_000)
        .map(|i| format!("crates/selt-agent/src/tools/mod_{i}.rs"))
        .collect();
    let perm_internal = measure(3, 30, || {
        let mut blocked = 0usize;
        for p in &sample_paths {
            if is_blocked_selt_internal_path(p) {
                blocked += 1;
            }
        }
        black_box(blocked);
    });
    let perm_secret = measure(3, 30, || {
        let mut sec = 0usize;
        for r in &sample_rels {
            if is_secret_credential_read_path(r) {
                sec += 1;
            }
        }
        black_box(sec);
    });
    println!(
        "  is_blocked_selt_internal_path x10k:  median={}  p95={}",
        fmt_dur(perm_internal.median),
        fmt_dur(perm_internal.p95)
    );
    println!(
        "  is_secret_credential_read_path x10k: median={}  p95={}\n",
        fmt_dur(perm_secret.median),
        fmt_dur(perm_secret.p95)
    );

    // -------------------------------------------------------------------------
    // 11. CLI / BASH SPAWN + WAIT LATENCY
    // -------------------------------------------------------------------------
    println!("11. CLI / BASH SPAWN + WAIT LATENCY");
    let cancel_flag = AtomicBool::new(false);
    let cli_echo = measure(2, 15, || {
        let r = run_bounded_cli(
            Path::new("/bin/echo"),
            &["hello-selt".to_string()],
            &repo_root,
            5_000,
            32 * 1024,
            &cancel_flag,
        );
        assert!(!r.is_error, "{}", r.content);
        black_box(r.content.len());
    });
    let bash_echo = measure(2, 15, || {
        let r = execute_builtin_tool(&ctx, "bash", &json!({ "command": "echo hello-selt" }));
        assert!(!r.is_error, "{}", r.content);
        black_box(r.content.len());
    });
    println!(
        "  run_bounded_cli (/bin/echo):      median={}  p95={}  min={}",
        fmt_dur(cli_echo.median),
        fmt_dur(cli_echo.p95),
        fmt_dur(cli_echo.min)
    );
    println!(
        "  bash ('echo hello-selt'):         median={}  p95={}  min={}\n",
        fmt_dur(bash_echo.median),
        fmt_dur(bash_echo.p95),
        fmt_dur(bash_echo.min)
    );

    // -------------------------------------------------------------------------
    // 12. MCP DISCOVERY NORMALIZATION (200 tool schemas)
    // -------------------------------------------------------------------------
    println!("12. MCP DISCOVERY NORMALIZATION (200 tool schemas)");
    let raw_mcp_tools: Vec<serde_json::Value> = (0..200)
        .map(|i| {
            json!({
                "name": format!("query_resource_{i}"),
                "description": format!("Query resource {i} with filters and pagination options."),
                "inputSchema": {
                    "type": "object",
                    "required": ["id"],
                    "properties": {
                        "id": { "type": "string", "minLength": 1 },
                        "limit": { "type": "integer", "minimum": 1, "maximum": 100 },
                        "filters": {
                            "type": "object",
                            "properties": {
                                "status": { "type": "string" },
                                "tags": { "type": "array", "items": { "type": "string" } }
                            }
                        }
                    }
                },
                "annotations": { "readOnlyHint": true }
            })
        })
        .collect();
    let mcp_disc = measure(3, 30, || {
        let norm = normalize_mcp_discovery("bench-server", &raw_mcp_tools);
        assert_eq!(norm.len(), 200);
        black_box(norm.len());
    });
    println!(
        "  normalize_mcp_discovery (200 tools): median={}  p95={}\n",
        fmt_dur(mcp_disc.median),
        fmt_dur(mcp_disc.p95)
    );

    // -------------------------------------------------------------------------
    // 13. TOOL DISPATCH: WAVE PLANNING + SCHEMA VALIDATION (150 KiB payloads)
    // -------------------------------------------------------------------------
    println!("13. TOOL DISPATCH & SCHEMA VALIDATION (8 reads + 2x 150 KiB writes)");
    let defs = builtin_tool_definitions();
    let write_schema = &defs.iter().find(|d| d.name == "write_file").unwrap().schema;
    let big_payload = "fn generated_line() -> usize { 42 }\n".repeat(4200); // ~151 KiB
    let write_input_a = json!({ "path": "src/a.rs", "content": &big_payload });
    let write_input_b = json!({ "path": "src/b.rs", "content": &big_payload });
    let mut wave_calls = Vec::with_capacity(10);
    for i in 0..8 {
        wave_calls.push(ToolDispatchCall {
            id: format!("r{i}"),
            name: "read_file".to_string(),
            input: json!({ "path": format!("crates/selt-agent/src/file_{i}.rs") }),
        });
    }
    wave_calls.push(ToolDispatchCall {
        id: "w1".to_string(),
        name: "write_file".to_string(),
        input: write_input_a.clone(),
    });
    wave_calls.push(ToolDispatchCall {
        id: "w2".to_string(),
        name: "write_file".to_string(),
        input: write_input_b,
    });
    let dispatch_waves = measure(5, 50, || {
        let waves = plan_tool_waves(&wave_calls).unwrap();
        black_box(waves.len());
    });
    let validate_big = measure(5, 50, || {
        assert!(validate_builtin_input("write_file", &write_input_a, write_schema).is_none());
        black_box(1);
    });
    println!(
        "  plan_tool_waves (8 reads + 2x150KB):  median={}  p95={}",
        fmt_dur(dispatch_waves.median),
        fmt_dur(dispatch_waves.p95)
    );
    println!(
        "  validate_builtin_input (150KB write): median={}  p95={}",
        fmt_dur(validate_big.median),
        fmt_dur(validate_big.p95)
    );
    println!("\n==========================================================================");
}
