//! Live sibling-claim enforcement (`v0.1.80:agent-core/subagents/claims.ts`).

use std::fs;
use std::path::{Path, PathBuf};

use selt_shared::project_claims::{paths_overlap, read_project_claims_file};
use selt_shared::subagent_wire::{SubagentClaimSet, read_subagent_claims_file};

pub const SANDBOX_EXEC: &str = "/usr/bin/sandbox-exec";

fn canonicalize_best_effort(path: &Path) -> PathBuf {
    let mut suffix = Vec::new();
    let mut cur = path;
    loop {
        if let Ok(c) = fs::canonicalize(cur) {
            let mut out = c;
            for part in suffix.into_iter().rev() {
                out.push(part);
            }
            return out;
        }
        let Some(name) = cur.file_name() else {
            break;
        };
        let Some(parent) = cur.parent() else {
            break;
        };
        suffix.push(name.to_os_string());
        cur = parent;
    }
    path.to_path_buf()
}

fn canonical_claim_with_root(canon_root: &Path, raw: &str) -> String {
    let raw_path = Path::new(raw);
    let joined = if raw_path.is_absolute() {
        raw_path.to_path_buf()
    } else {
        canon_root.join(raw_path)
    };
    canonicalize_best_effort(&joined)
        .to_string_lossy()
        .replace('\\', "/")
}

fn canonical_abs(path: &Path) -> String {
    canonicalize_best_effort(path)
        .to_string_lossy()
        .replace('\\', "/")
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
    let siblings = sibling_paths(&runs, self_run_id);
    if siblings.is_empty() {
        return None;
    }
    let canon_root = canonicalize_best_effort(project_root);
    let target = canonical_abs(abs_path);
    for claim in siblings {
        let resolved = canonical_claim_with_root(&canon_root, &claim);
        if paths_overlap(&target, &resolved) {
            return Some(format!(
                "error: path overlaps a sibling subagent claim ({resolved})"
            ));
        }
    }
    None
}

/// Error when a mutation overlaps another live tab's project-wide file claim. `None` means allowed.
pub fn project_claims_mutation_block(
    events_dir: &Path,
    project_key: &str,
    self_tid: &str,
    project_root: &Path,
    abs_path: &Path,
) -> Option<String> {
    let claims = match read_project_claims_file(events_dir, project_key) {
        Ok(None) => return None,
        Ok(Some(c)) => c,
        Err(e) => return Some(format!("error: {e}; write refused")),
    };
    let mut target: Option<String> = None;
    let mut canon_root: Option<PathBuf> = None;
    for claim in claims {
        if claim.owner_terminal_id == self_tid || claim.paths.is_empty() {
            continue;
        }
        let target_str = target.get_or_insert_with(|| canonical_abs(abs_path));
        let root_buf = canon_root.get_or_insert_with(|| canonicalize_best_effort(project_root));
        for claim_path in &claim.paths {
            let resolved = canonical_claim_with_root(root_buf, claim_path);
            if paths_overlap(target_str, &resolved) {
                return Some(format!(
                    "error: path overlaps file claim held by '{}' ({}) on '{}'; coordinate via sessions(action=\"send\") or use a Worldline for isolated edits",
                    claim.owner_title, claim.owner_terminal_id, claim_path
                ));
            }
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
    combined_bash_sandbox(
        events_dir,
        parent_tid,
        self_run_id,
        None,
        false,
        project_root,
    )
}

/// macOS `sandbox-exec` write-deny profile uniting sibling subagent claims and
/// other live tabs' project-wide file claims.
pub fn combined_bash_sandbox(
    events_dir: &Path,
    parent_tid: &str,
    self_run_id: Option<&str>,
    project_key: Option<&str>,
    worldline_candidate: bool,
    project_root: &Path,
) -> Result<Option<String>, String> {
    let sibling_runs = match read_subagent_claims_file(events_dir, parent_tid) {
        Ok(None) => Vec::new(),
        Ok(Some(r)) => r,
        Err(e) => return Err(format!("error: {e}; bash refused")),
    };
    let raw_siblings = sibling_paths(&sibling_runs, self_run_id);
    let mut canon_root: Option<PathBuf> = None;
    let sibling_claims: Vec<String> = if raw_siblings.is_empty() {
        Vec::new()
    } else {
        let root_buf = canon_root.get_or_insert_with(|| canonicalize_best_effort(project_root));
        raw_siblings
            .into_iter()
            .map(|p| canonical_claim_with_root(root_buf, &p))
            .collect()
    };
    let has_sibling_claims = !sibling_claims.is_empty();

    let mut project_claims_paths: Vec<String> = Vec::new();
    let mut has_explicit_project_claim = false;
    if !worldline_candidate && let Some(pk) = project_key {
        let project_claims = match read_project_claims_file(events_dir, pk) {
            Ok(None) => Vec::new(),
            Ok(Some(c)) => c,
            Err(e) => return Err(format!("error: {e}; bash refused")),
        };
        for claim in project_claims {
            if claim.owner_terminal_id == parent_tid || claim.paths.is_empty() {
                continue;
            }
            if !claim.auto_acquired {
                has_explicit_project_claim = true;
            }
            let root_buf = canon_root.get_or_insert_with(|| canonicalize_best_effort(project_root));
            for p in &claim.paths {
                let resolved = canonical_claim_with_root(root_buf, p);
                if !project_claims_paths.contains(&resolved) {
                    project_claims_paths.push(resolved);
                }
            }
        }
    }

    let mut all_claims = sibling_claims;
    for p in project_claims_paths {
        if !all_claims.contains(&p) {
            all_claims.push(p);
        }
    }
    if all_claims.is_empty() {
        return Ok(None);
    }
    if !cfg!(target_os = "macos") || !Path::new(SANDBOX_EXEC).exists() {
        if has_sibling_claims || has_explicit_project_claim {
            return Err(
                "error: bash cannot be isolated from active file claims on this platform"
                    .to_string(),
            );
        }
        return Ok(None);
    }
    let mut rules = vec!["(version 1)".to_string(), "(allow default)".to_string()];
    for p in all_claims {
        let Some(safe) = safe_sandbox_path(&p) else {
            return Err(
                "error: an active claim path cannot be expressed in the sandbox profile; bash refused"
                    .to_string(),
            );
        };
        rules.push(format!("(deny file-write* (subpath \"{safe}\"))"));
    }
    Ok(Some(rules.join("\n")))
}

/// Non-read-only MCP tools cannot be proven clear of another terminal's explicit project claim.
pub fn project_unconfined_tool_block(
    events_dir: &Path,
    project_key: &str,
    self_tid: &str,
) -> Option<String> {
    let claims = match read_project_claims_file(events_dir, project_key) {
        Ok(None) => return None,
        Ok(Some(c)) => c,
        Err(e) => return Some(format!("error: {e}; tool refused")),
    };
    if claims
        .iter()
        .any(|c| c.owner_terminal_id != self_tid && !c.auto_acquired && !c.paths.is_empty())
    {
        return Some(
            "error: this tool cannot be isolated from active project file claims".to_string(),
        );
    }
    None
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

#[cfg(test)]
mod tests {
    use super::*;
    use selt_shared::project_claims::{ProjectPathClaim, write_project_claims_file};

    fn temp_dir(label: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "selt-claims-guard-{label}-{}",
            uuid::Uuid::new_v4().simple()
        ));
        let _ = fs::create_dir_all(&dir);
        dir
    }

    #[test]
    fn project_claims_block_other_terminal_and_sandbox_skips_worldline() {
        let root = temp_dir("proj");
        let events = root.join("events");
        let proj = root.join("workspace");
        let auth_dir = proj.join("src/auth");
        fs::create_dir_all(&auth_dir).unwrap();
        let jwt = auth_dir.join("jwt.rs");
        fs::write(&jwt, "fn verify() {}\n").unwrap();

        let claims = vec![ProjectPathClaim {
            owner_terminal_id: "term-1".into(),
            owner_run_id: None,
            owner_title: "Backend".into(),
            project_key: "pk-1".into(),
            paths: vec!["src/auth".into()],
            reason: Some("Refactor auth".into()),
            acquired_at_ms: 1,
            auto_acquired: false,
        }];
        write_project_claims_file(&events, "pk-1", &claims).unwrap();

        // Owner term-1 is allowed; peer term-2 is blocked with actionable message.
        assert!(project_claims_mutation_block(&events, "pk-1", "term-1", &proj, &jwt).is_none());
        let err = project_claims_mutation_block(&events, "pk-1", "term-2", &proj, &jwt)
            .expect("term-2 must be blocked");
        assert!(err.contains("term-1") && err.contains("Worldline"));

        // Unconfined MCP tool guard blocks term-2 on explicit claim.
        assert!(project_unconfined_tool_block(&events, "pk-1", "term-1").is_none());
        assert!(project_unconfined_tool_block(&events, "pk-1", "term-2").is_some());

        // Worldline candidate is exempt from main-tree project claims.
        let wl_sandbox =
            combined_bash_sandbox(&events, "term-2", None, Some("pk-1"), true, &proj).unwrap();
        assert!(wl_sandbox.is_none());

        #[cfg(target_os = "macos")]
        if Path::new(SANDBOX_EXEC).exists() {
            let profile =
                combined_bash_sandbox(&events, "term-2", None, Some("pk-1"), false, &proj)
                    .unwrap()
                    .expect("expected sandbox profile");
            assert!(profile.contains("deny file-write*"));
            assert!(profile.contains("src/auth"));
        }

        // Clearing claims immediately unblocks term-2.
        write_project_claims_file(&events, "pk-1", &[]).unwrap();
        assert!(project_claims_mutation_block(&events, "pk-1", "term-2", &proj, &jwt).is_none());

        // Internal symlink + 2 nested uncreated subdirs is still blocked.
        #[cfg(unix)]
        {
            write_project_claims_file(&events, "pk-1", &claims).unwrap();
            let link = proj.join("auth_link");
            let _ = std::os::unix::fs::symlink(&auth_dir, &link);
            let nested = link.join("new_sub").join("deep.rs");
            assert!(
                project_claims_mutation_block(&events, "pk-1", "term-2", &proj, &nested).is_some()
            );
        }

        let _ = fs::remove_dir_all(&root);
    }
}
