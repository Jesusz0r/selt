//! Worldlines Evidence Engine: 6 adapters (Verify anti-flake, Dependencies, API
//! surface, Footprint, Benchmark, Trajectory + Mine conflicts), 4 verdict profiles,
//! deterministic ranking, and persistent `EvidenceHomeStore`
//! (`v0.1.80:electron/evidence.ts`, `evidence-home.ts`, `worldline-evidence.ts`).

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use selt_shared::durable_write::durable_atomic_write;
use selt_shared::review_hunk::compute_review_hunks;
use serde::{Deserialize, Serialize};

use crate::candidate_sandbox::sandboxed_candidate_command_strict;
use crate::verify::{BenchmarkConfig, BenchmarkDirection, detect_test_command};
use crate::worldline_journal::check_mine_conflicts;
use crate::worldlines::{WorldlineComparison, WorldlineLabel, WorldlineManager};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum EvidenceProfile {
    #[default]
    SimplerImplementation,
    FewerDependencies,
    PreserveApi,
    PerformanceFirst,
}

impl EvidenceProfile {
    pub const ALL: [Self; 4] = [
        Self::SimplerImplementation,
        Self::FewerDependencies,
        Self::PreserveApi,
        Self::PerformanceFirst,
    ];

    pub fn id(self) -> &'static str {
        match self {
            Self::SimplerImplementation => "simpler-implementation",
            Self::FewerDependencies => "fewer-dependencies",
            Self::PreserveApi => "preserve-api",
            Self::PerformanceFirst => "performance-first",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::SimplerImplementation => "Simpler Impl",
            Self::FewerDependencies => "Fewer Deps",
            Self::PreserveApi => "Preserve API",
            Self::PerformanceFirst => "Performance",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct VerifyEvidence {
    pub command: Option<String>,
    pub runs: u32,
    pub passes: u32,
    pub flaky: bool,
    pub duration_ms: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DependencyEvidence {
    pub added: Vec<String>,
    pub removed: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ApiEvidence {
    pub added_symbols: Vec<String>,
    pub removed_symbols: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FootprintEvidence {
    pub files_changed: usize,
    pub lines_added: usize,
    pub lines_removed: usize,
}

#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BenchmarkEvidence {
    pub median_value: f64,
    pub unit: String,
    pub lower_is_better: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TrajectoryEvidence {
    pub session_records: usize,
    pub tool_errors: usize,
    pub mine_conflicts: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CandidateEvidence {
    pub label: WorldlineLabel,
    pub verify: VerifyEvidence,
    pub dependencies: DependencyEvidence,
    pub api: ApiEvidence,
    pub footprint: FootprintEvidence,
    pub benchmark: Option<BenchmarkEvidence>,
    pub trajectory: TrajectoryEvidence,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EvidenceVerdict {
    pub comparison_id: String,
    pub profile: EvidenceProfile,
    pub winner: Option<WorldlineLabel>,
    pub reasons: Vec<String>,
    pub candidate_a: CandidateEvidence,
    pub candidate_b: CandidateEvidence,
    pub evaluated_at_ms: u64,
}

#[derive(Debug, Clone)]
pub struct EvidenceEvalOptions {
    pub verify_runs: u32,
    pub verify_command: Option<String>,
    pub benchmark: Option<BenchmarkConfig>,
    pub mine_paths: BTreeSet<String>,
    pub sandbox_offline: bool,
}

impl Default for EvidenceEvalOptions {
    fn default() -> Self {
        Self {
            verify_runs: 1,
            verify_command: None,
            benchmark: None,
            mine_paths: BTreeSet::new(),
            sandbox_offline: true,
        }
    }
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// Evaluate both Candidate A and Candidate B across all 6 adapters and rank them
/// according to `profile`.
pub fn evaluate_worldline_evidence(
    mgr: &mut WorldlineManager,
    cmp_id: &str,
    profile: EvidenceProfile,
    opts: &EvidenceEvalOptions,
) -> Result<EvidenceVerdict, String> {
    let cmp = mgr.refresh_comparison(cmp_id)?;
    let a = collect_candidate_evidence(mgr, &cmp, WorldlineLabel::A, opts)?;
    let b = collect_candidate_evidence(mgr, &cmp, WorldlineLabel::B, opts)?;
    Ok(rank_candidates(&cmp.id, profile, a, b))
}

fn collect_candidate_evidence(
    mgr: &WorldlineManager,
    cmp: &WorldlineComparison,
    label: WorldlineLabel,
    opts: &EvidenceEvalOptions,
) -> Result<CandidateEvidence, String> {
    let cand = cmp.candidate(label);
    let verify = run_verify_adapter(&cand.root, opts);
    let mut deps_before = BTreeSet::new();
    let mut deps_after = BTreeSet::new();
    let mut api_before = BTreeSet::new();
    let mut api_after = BTreeSet::new();
    let mut lines_added = 0usize;
    let mut lines_removed = 0usize;

    for changed in &cand.changed_files {
        let before = mgr
            .read_state_file(&cmp.id, &cmp.base_state_id, &changed.rel_path)?
            .unwrap_or_default();
        let after = mgr
            .read_state_file(&cmp.id, &cand.head_state_id, &changed.rel_path)?
            .unwrap_or_default();
        for h in compute_review_hunks(&before, &after) {
            lines_removed += h.original_lines.len();
            lines_added += h.modified_lines.len();
        }
        if is_dependency_manifest(&changed.rel_path) {
            deps_before.extend(extract_dependencies(&changed.rel_path, &before));
            deps_after.extend(extract_dependencies(&changed.rel_path, &after));
        }
        api_before.extend(extract_public_symbols(&before));
        api_after.extend(extract_public_symbols(&after));
    }

    let dependencies = DependencyEvidence {
        added: deps_after.difference(&deps_before).cloned().collect(),
        removed: deps_before.difference(&deps_after).cloned().collect(),
    };
    let api = ApiEvidence {
        added_symbols: api_after.difference(&api_before).cloned().collect(),
        removed_symbols: api_before.difference(&api_after).cloned().collect(),
    };
    let footprint = FootprintEvidence {
        files_changed: cand.changed_files.len(),
        lines_added,
        lines_removed,
    };
    let benchmark = opts
        .benchmark
        .as_ref()
        .and_then(|cfg| run_benchmark_adapter(&cand.root, cfg, opts.sandbox_offline));
    let trajectory = collect_trajectory_adapter(
        cand.session_dir.as_deref(),
        &cand.changed_files,
        &opts.mine_paths,
    );

    Ok(CandidateEvidence {
        label,
        verify,
        dependencies,
        api,
        footprint,
        benchmark,
        trajectory,
    })
}

fn run_verify_adapter(cand_root: &Path, opts: &EvidenceEvalOptions) -> VerifyEvidence {
    if opts.verify_runs == 0 {
        return VerifyEvidence::default();
    }
    let (program, args, label) = if let Some(custom) = opts
        .verify_command
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        (
            "/bin/sh".to_string(),
            vec!["-lc".to_string(), custom.to_string()],
            custom.to_string(),
        )
    } else if let Some(det) = detect_test_command(cand_root) {
        (det.command, det.args, det.label)
    } else {
        return VerifyEvidence::default();
    };

    let started = Instant::now();
    let mut passes = 0u32;
    let total = opts.verify_runs.clamp(1, 5);
    let run_timeout = std::time::Duration::from_secs(120);
    for _ in 0..total {
        let Ok(mut cmd) = sandboxed_candidate_command_strict(
            cand_root,
            &[],
            &program,
            &args,
            !opts.sandbox_offline,
        ) else {
            break;
        };
        cmd.stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        if let Ok(mut child) = cmd.spawn() {
            let deadline = Instant::now() + run_timeout;
            loop {
                match child.try_wait() {
                    Ok(Some(st)) => {
                        if st.success() {
                            passes += 1;
                        }
                        break;
                    }
                    Ok(None) if Instant::now() >= deadline => {
                        let _ = child.kill();
                        let _ = child.wait();
                        break;
                    }
                    Ok(None) => std::thread::sleep(std::time::Duration::from_millis(25)),
                    Err(_) => break,
                }
            }
        }
    }
    VerifyEvidence {
        command: Some(label),
        runs: total,
        passes,
        flaky: passes > 0 && passes < total,
        duration_ms: started.elapsed().as_millis() as u64,
    }
}

fn run_benchmark_adapter(
    cand_root: &Path,
    cfg: &BenchmarkConfig,
    sandbox_offline: bool,
) -> Option<BenchmarkEvidence> {
    let (program, args) = cfg.command.split_first()?;
    let mut samples = Vec::new();
    let sample_timeout = std::time::Duration::from_secs(30);
    for _ in 0..cfg.samples.clamp(1, 7) {
        let mut cmd =
            sandboxed_candidate_command_strict(cand_root, &[], program, args, !sandbox_offline)
                .ok()?;
        cmd.stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        let mut child = cmd.spawn().ok()?;
        let stdout_pipe = child.stdout.take();
        let reader = std::thread::spawn(move || {
            use std::io::Read as _;
            let mut buf = Vec::new();
            if let Some(pipe) = stdout_pipe {
                let _ = pipe.take(64 * 1024).read_to_end(&mut buf);
            }
            buf
        });
        let deadline = Instant::now() + sample_timeout;
        let status = loop {
            match child.try_wait() {
                Ok(Some(s)) => break s,
                Ok(None) if Instant::now() >= deadline => {
                    let _ = child.kill();
                    let _ = child.wait();
                    let _ = reader.join();
                    return None;
                }
                Ok(None) => std::thread::sleep(std::time::Duration::from_millis(20)),
                Err(_) => {
                    let _ = reader.join();
                    return None;
                }
            }
        };
        let stdout_bytes = reader.join().ok()?;
        if !status.success() {
            return None;
        }
        let text = String::from_utf8_lossy(&stdout_bytes);
        let num = text
            .split_whitespace()
            .rev()
            .find_map(|tok| tok.parse::<f64>().ok())?;
        if num.is_finite() {
            samples.push(num);
        }
    }
    if samples.is_empty() {
        return None;
    }
    samples.sort_by(|a, b| a.total_cmp(b));
    let median = samples[samples.len() / 2];
    Some(BenchmarkEvidence {
        median_value: median,
        unit: cfg.unit.clone(),
        lower_is_better: cfg.direction == BenchmarkDirection::Lower,
    })
}

fn collect_trajectory_adapter(
    session_dir: Option<&Path>,
    changed_files: &[crate::worldlines::WorldlineChangedFile],
    mine_paths: &BTreeSet<String>,
) -> TrajectoryEvidence {
    let mut session_records = 0usize;
    let mut tool_errors = 0usize;
    if let Some(dir) = session_dir
        && let Ok(rd) = fs::read_dir(dir.join("current"))
    {
        for ent in rd.flatten() {
            if ent.path().extension().and_then(|s| s.to_str()) == Some("jsonl")
                && let Ok(raw) = fs::read_to_string(ent.path())
            {
                for line in raw.lines().filter(|l| !l.trim().is_empty()) {
                    session_records += 1;
                    if line.contains("\"isError\":true") || line.contains("\"ok\":false") {
                        tool_errors += 1;
                    }
                }
            }
        }
    }
    TrajectoryEvidence {
        session_records,
        tool_errors,
        mine_conflicts: check_mine_conflicts(changed_files, mine_paths),
    }
}

fn is_dependency_manifest(rel_path: &str) -> bool {
    let name = rel_path.rsplit('/').next().unwrap_or(rel_path);
    matches!(
        name,
        "Cargo.toml" | "package.json" | "pyproject.toml" | "go.mod" | "requirements.txt"
    )
}

fn extract_dependencies(rel_path: &str, text: &str) -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    let name = rel_path.rsplit('/').next().unwrap_or(rel_path);
    if name == "package.json"
        && let Ok(val) = serde_json::from_str::<serde_json::Value>(text)
    {
        for sec in ["dependencies", "devDependencies", "peerDependencies"] {
            if let Some(obj) = val.get(sec).and_then(|v| v.as_object()) {
                out.extend(obj.keys().cloned());
            }
        }
        return out;
    }
    let mut in_deps = name == "requirements.txt" || name == "go.mod";
    for line in text.lines() {
        let t = line.trim();
        if t.is_empty() || t.starts_with('#') || t.starts_with("//") {
            continue;
        }
        if t.starts_with('[') && t.ends_with(']') {
            in_deps = t.contains("dependencies");
            continue;
        }
        if !in_deps {
            continue;
        }
        if let Some((lhs, _)) = t.split_once('=') {
            let dep = lhs.trim().trim_matches('"');
            if !dep.is_empty() {
                out.insert(dep.to_string());
            }
        } else if let Some(first) = t.split_whitespace().next()
            && !matches!(first, "module" | "go" | "require" | "(" | ")")
        {
            out.insert(first.to_string());
        }
    }
    out
}

fn extract_public_symbols(text: &str) -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    for line in text.lines() {
        let t = line.trim();
        let rest = t
            .strip_prefix("pub fn ")
            .or_else(|| t.strip_prefix("pub async fn "))
            .or_else(|| t.strip_prefix("pub struct "))
            .or_else(|| t.strip_prefix("pub enum "))
            .or_else(|| t.strip_prefix("pub trait "))
            .or_else(|| t.strip_prefix("export function "))
            .or_else(|| t.strip_prefix("export async function "))
            .or_else(|| t.strip_prefix("export class "))
            .or_else(|| t.strip_prefix("export interface "))
            .or_else(|| t.strip_prefix("export type "))
            .or_else(|| t.strip_prefix("export const "));
        if let Some(after) = rest {
            let ident: String = after
                .chars()
                .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
                .collect();
            if !ident.is_empty() {
                out.insert(ident);
            }
        }
    }
    out
}

/// Deterministic verdict ranking across the 4 profiles.
pub fn rank_candidates(
    comparison_id: &str,
    profile: EvidenceProfile,
    a: CandidateEvidence,
    b: CandidateEvidence,
) -> EvidenceVerdict {
    let mut reasons = Vec::new();

    // 1. Verify pass rate always dominates when tests ran.
    let a_ok = a.verify.runs > 0 && a.verify.passes == a.verify.runs;
    let b_ok = b.verify.runs > 0 && b.verify.passes == b.verify.runs;
    let winner = if a_ok != b_ok {
        let w = if a_ok {
            WorldlineLabel::A
        } else {
            WorldlineLabel::B
        };
        reasons.push(format!(
            "Candidate {} passed all {}/{} verify run(s)",
            w.as_str(),
            if a_ok {
                a.verify.passes
            } else {
                b.verify.passes
            },
            if a_ok { a.verify.runs } else { b.verify.runs }
        ));
        Some(w)
    } else if a.trajectory.mine_conflicts.is_empty() != b.trajectory.mine_conflicts.is_empty() {
        let w = if a.trajectory.mine_conflicts.is_empty() {
            WorldlineLabel::A
        } else {
            WorldlineLabel::B
        };
        reasons.push(format!(
            "Candidate {} avoids Mine-protected file conflict(s)",
            w.as_str()
        ));
        Some(w)
    } else {
        match profile {
            EvidenceProfile::FewerDependencies => {
                let da = a.dependencies.added.len();
                let db = b.dependencies.added.len();
                compare_lower(da, db, "added dependencies", &mut reasons)
            }
            EvidenceProfile::PreserveApi => {
                let ra = a.api.removed_symbols.len();
                let rb = b.api.removed_symbols.len();
                compare_lower(ra, rb, "removed public API symbols", &mut reasons)
            }
            EvidenceProfile::SimplerImplementation => {
                let ca = a.footprint.lines_added + a.footprint.lines_removed;
                let cb = b.footprint.lines_added + b.footprint.lines_removed;
                compare_lower(ca, cb, "total changed lines", &mut reasons)
            }
            EvidenceProfile::PerformanceFirst => match (&a.benchmark, &b.benchmark) {
                (Some(ba), Some(bb))
                    if (ba.median_value - bb.median_value).abs() > f64::EPSILON =>
                {
                    let a_wins = if ba.lower_is_better {
                        ba.median_value < bb.median_value
                    } else {
                        ba.median_value > bb.median_value
                    };
                    let w = if a_wins {
                        WorldlineLabel::A
                    } else {
                        WorldlineLabel::B
                    };
                    reasons.push(format!(
                        "Candidate {} achieved better benchmark ({:.2} vs {:.2} {})",
                        w.as_str(),
                        if a_wins {
                            ba.median_value
                        } else {
                            bb.median_value
                        },
                        if a_wins {
                            bb.median_value
                        } else {
                            ba.median_value
                        },
                        ba.unit
                    ));
                    Some(w)
                }
                _ => compare_lower(
                    a.verify.duration_ms as usize,
                    b.verify.duration_ms as usize,
                    "verify duration (ms)",
                    &mut reasons,
                ),
            },
        }
    };

    if reasons.is_empty() {
        reasons.push("Candidates tied on primary evidence metrics".to_string());
    }

    EvidenceVerdict {
        comparison_id: comparison_id.to_string(),
        profile,
        winner,
        reasons,
        candidate_a: a,
        candidate_b: b,
        evaluated_at_ms: now_ms(),
    }
}

fn compare_lower(
    a: usize,
    b: usize,
    metric: &str,
    reasons: &mut Vec<String>,
) -> Option<WorldlineLabel> {
    if a < b {
        reasons.push(format!("Candidate A has fewer {metric} ({a} vs {b})"));
        Some(WorldlineLabel::A)
    } else if b < a {
        reasons.push(format!("Candidate B has fewer {metric} ({b} vs {a})"));
        Some(WorldlineLabel::B)
    } else {
        None
    }
}

/// Persistent evidence store under `<data_dir>/evidence/<cmp_id>/<profile>.json`.
pub struct EvidenceHomeStore {
    root: PathBuf,
}

impl EvidenceHomeStore {
    pub fn new(data_dir: &Path) -> Self {
        Self {
            root: data_dir.join("evidence"),
        }
    }

    pub fn save(&self, verdict: &EvidenceVerdict) -> Result<PathBuf, String> {
        let dir = self.root.join(&verdict.comparison_id);
        fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
        let path = dir.join(format!("{}.json", verdict.profile.id()));
        let bytes = serde_json::to_vec_pretty(verdict).map_err(|e| e.to_string())?;
        durable_atomic_write(&path, &bytes).map_err(|e| e.to_string())?;
        Ok(path)
    }

    pub fn load(&self, comparison_id: &str, profile: EvidenceProfile) -> Option<EvidenceVerdict> {
        let path = self
            .root
            .join(comparison_id)
            .join(format!("{}.json", profile.id()));
        let raw = fs::read(&path).ok()?;
        serde_json::from_slice(&raw).ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ranking_respects_all_four_profiles_and_home_store_persists() {
        let base_a = CandidateEvidence {
            label: WorldlineLabel::A,
            verify: VerifyEvidence {
                command: Some("cargo test".into()),
                runs: 2,
                passes: 2,
                flaky: false,
                duration_ms: 120,
            },
            dependencies: DependencyEvidence {
                added: vec!["foo".into(), "bar".into()],
                removed: Vec::new(),
            },
            api: ApiEvidence {
                added_symbols: vec!["new_fn".into()],
                removed_symbols: Vec::new(),
            },
            footprint: FootprintEvidence {
                files_changed: 1,
                lines_added: 8,
                lines_removed: 2,
            },
            benchmark: Some(BenchmarkEvidence {
                median_value: 15.0,
                unit: "ms".into(),
                lower_is_better: true,
            }),
            trajectory: TrajectoryEvidence::default(),
        };
        let base_b = CandidateEvidence {
            label: WorldlineLabel::B,
            verify: VerifyEvidence {
                command: Some("cargo test".into()),
                runs: 2,
                passes: 2,
                flaky: false,
                duration_ms: 90,
            },
            dependencies: DependencyEvidence::default(),
            api: ApiEvidence {
                added_symbols: Vec::new(),
                removed_symbols: vec!["old_fn".into()],
            },
            footprint: FootprintEvidence {
                files_changed: 3,
                lines_added: 60,
                lines_removed: 20,
            },
            benchmark: Some(BenchmarkEvidence {
                median_value: 9.5,
                unit: "ms".into(),
                lower_is_better: true,
            }),
            trajectory: TrajectoryEvidence::default(),
        };

        assert_eq!(
            rank_candidates(
                "wl-1",
                EvidenceProfile::SimplerImplementation,
                base_a.clone(),
                base_b.clone()
            )
            .winner,
            Some(WorldlineLabel::A)
        );
        assert_eq!(
            rank_candidates(
                "wl-1",
                EvidenceProfile::FewerDependencies,
                base_a.clone(),
                base_b.clone()
            )
            .winner,
            Some(WorldlineLabel::B)
        );
        assert_eq!(
            rank_candidates(
                "wl-1",
                EvidenceProfile::PreserveApi,
                base_a.clone(),
                base_b.clone()
            )
            .winner,
            Some(WorldlineLabel::A)
        );
        let perf = rank_candidates("wl-1", EvidenceProfile::PerformanceFirst, base_a, base_b);
        assert_eq!(perf.winner, Some(WorldlineLabel::B));

        let dir = std::env::temp_dir().join(format!("selt-ev-home-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let store = EvidenceHomeStore::new(&dir);
        store.save(&perf).unwrap();
        let loaded = store
            .load("wl-1", EvidenceProfile::PerformanceFirst)
            .unwrap();
        assert_eq!(loaded.winner, Some(WorldlineLabel::B));
        let _ = fs::remove_dir_all(&dir);
    }
}
