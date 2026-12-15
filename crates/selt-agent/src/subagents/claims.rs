//! Live sibling-claim enforcement (`v0.1.80:agent-core/subagents/claims.ts`).

use std::fs;
use std::path::{Path, PathBuf};

use selt_shared::subagent_wire::{
    SubagentClaimSet, read_subagent_claims_file, subagent_paths_overlap,
};

pub const SANDBOX_EXEC: &str = "/usr/bin/sandbox-exec";

fn canonical_claim(root: &Path, raw: &str) -> String {
    let joined = if Path::new(raw).is_absolute() {
        PathBuf::from(raw)
    } else {
        root.join(raw)
    };
    fs::canonicalize(&joined)
        .unwrap_or(joined)
        .to_string_lossy()
        .into_owned()
}

fn canonical_abs(path: &Path) -> String {
    if let Ok(c) = fs::canonicalize(path) {
        return c.to_string_lossy().into_owned();
    }
    if let (Some(parent), Some(name)) = (path.parent(), path.file_name())
        && let Ok(c_parent) = fs::canonicalize(parent)
    {
        return c_parent.join(name).to_string_lossy().into_owned();
    }
    path.to_string_lossy().into_owned()
}

fn sibling_paths(runs: &[SubagentClaimSet], self_run_id: Option<&str>) -> Vec<String> {
    let mut out = Vec::new();
    for run in runs {
        if self_run_id.is_some_and(|id| id == run.run_id) {
            continue;
        }
        for p in &run.paths {
            if !p.is_empty() && !out.contains(p) {
                out.push(p.clone());
            }
        }
    }
    out
}

pub fn anchor_claim_path(cwd: &Path, rel_path: &str, root: &Path) -> (String, PathBuf) {
    let abs = cwd.join(rel_path);
    if let Ok(rel) = abs.strip_prefix(root) {
        let s = rel.to_string_lossy().replace('\\', "/");
        if !s.is_empty() {
            return (s, root.to_path_buf());
        }
    }
    (rel_path.to_string(), cwd.to_path_buf())
}

/// Error when a mutation overlaps another live run's claim. `None` means allowed.
pub fn subagent_mutation_block(
    events_dir: &Path,
    parent_tid: &str,
    self_run_id: Option<&str>,
    project_root: &Path,
    abs_path: &Path,
) -> Option<String> {
    let runs = match read_subagent_claims_file(events_dir, parent_tid) {
        Ok(None) => return None,
        Ok(Some(r)) => r,
        Err(e) => return Some(format!("error: {e}; write refused")),
    };
    let target = canonical_abs(abs_path);
    for claim in sibling_paths(&runs, self_run_id) {
        let resolved = canonical_claim(project_root, &claim);
        if subagent_paths_overlap(&target, &resolved) {
            return Some(format!(
                "error: path overlaps a sibling subagent claim ({resolved})"
            ));
        }
    }
    None
}

fn safe_sandbox_path(path: &str) -> Option<String> {
    if !path.starts_with('/') || path.bytes().any(|b| b < 0x20 || b == b'"' || b == b'\\') {
        return None;
    }
    Some(path.to_string())
}

/// macOS `sandbox-exec` write-deny profile for sibling claims.
pub fn subagent_bash_sandbox(
    events_dir: &Path,
    parent_tid: &str,
    self_run_id: Option<&str>,
    project_root: &Path,
) -> Result<Option<String>, String> {
    let runs = match read_subagent_claims_file(events_dir, parent_tid) {
        Ok(None) => return Ok(None),
        Ok(Some(r)) => r,
        Err(e) => return Err(format!("error: {e}; bash refused")),
    };
    let claims: Vec<String> = sibling_paths(&runs, self_run_id)
        .into_iter()
        .map(|p| canonical_claim(project_root, &p))
        .collect();
    if claims.is_empty() {
        return Ok(None);
    }
    if !cfg!(target_os = "macos") || !Path::new(SANDBOX_EXEC).exists() {
        return Err(
            "error: bash cannot be isolated from sibling claims on this platform".to_string(),
        );
    }
    let mut rules = vec!["(version 1)".to_string(), "(allow default)".to_string()];
    for p in claims {
        let Some(safe) = safe_sandbox_path(&p) else {
            return Err(
                "error: a sibling claim path cannot be expressed in the sandbox profile; bash refused"
                    .to_string(),
            );
        };
        rules.push(format!("(deny file-write* (subpath \"{safe}\"))"));
    }
    Ok(Some(rules.join("\n")))
}

/// Non-read-only MCP tools cannot be proven clear of a sibling claim.
pub fn subagent_unconfined_tool_block(
    events_dir: &Path,
    parent_tid: &str,
    self_run_id: Option<&str>,
) -> Option<String> {
    let runs = match read_subagent_claims_file(events_dir, parent_tid) {
        Ok(None) => return None,
        Ok(Some(r)) => r,
        Err(e) => return Some(format!("error: {e}; tool refused")),
    };
    if sibling_paths(&runs, self_run_id).is_empty() {
        return None;
    }
    Some("error: this tool cannot be isolated from sibling subagent claims".to_string())
}
