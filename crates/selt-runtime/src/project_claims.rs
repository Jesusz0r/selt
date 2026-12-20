//! Canonical in-memory registry for project-wide file claims across live tabs
//! and their spawned background subagents. Zero UI framework dependencies.

use std::collections::{BTreeMap, BTreeSet};

use selt_shared::project_claims::{
    MAX_CLAIMS_PER_OWNER, MAX_PROJECT_CLAIMS, ProjectPathClaim, normalize_claim_path, paths_overlap,
};
use selt_shared::subagent_wire::SubagentClaimSet;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProjectClaimConflict {
    pub path: String,
    pub held_by_terminal_id: String,
    pub held_by_run_id: Option<String>,
    pub held_by_title: String,
    pub auto_acquired: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AcquireClaimError {
    Invalid(String),
    Conflict(ProjectClaimConflict),
}

#[derive(Debug, Default)]
pub struct ProjectClaimsRegistry {
    by_project: BTreeMap<String, Vec<ProjectPathClaim>>,
}

impl ProjectClaimsRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn check_conflict(
        &self,
        project_key: &str,
        owner_terminal_id: &str,
        owner_run_id: Option<&str>,
        raw_paths: &[String],
    ) -> Result<(), AcquireClaimError> {
        let mut normalized = Vec::new();
        for raw in raw_paths {
            let rel = normalize_claim_path(raw).map_err(AcquireClaimError::Invalid)?;
            if !normalized.contains(&rel) {
                normalized.push(rel);
            }
        }
        let Some(entries) = self.by_project.get(project_key) else {
            return Ok(());
        };
        for rel in &normalized {
            for existing in entries {
                if existing.owner_terminal_id == owner_terminal_id
                    && existing.owner_run_id.as_deref() == owner_run_id
                {
                    continue;
                }
                if let Some(hit) = existing.paths.iter().find(|p| paths_overlap(rel, p)) {
                    return Err(AcquireClaimError::Conflict(ProjectClaimConflict {
                        path: hit.clone(),
                        held_by_terminal_id: existing.owner_terminal_id.clone(),
                        held_by_run_id: existing.owner_run_id.clone(),
                        held_by_title: existing.owner_title.clone(),
                        auto_acquired: existing.auto_acquired,
                    }));
                }
            }
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    pub fn acquire_explicit(
        &mut self,
        project_key: &str,
        owner_terminal_id: &str,
        owner_run_id: Option<&str>,
        owner_title: &str,
        raw_paths: &[String],
        reason: Option<String>,
        now_ms: u64,
    ) -> Result<ProjectPathClaim, AcquireClaimError> {
        if raw_paths.is_empty() {
            return Err(AcquireClaimError::Invalid(
                "at least one path is required".to_string(),
            ));
        }
        let mut normalized = Vec::new();
        for raw in raw_paths {
            let rel = normalize_claim_path(raw).map_err(AcquireClaimError::Invalid)?;
            if !normalized.contains(&rel) {
                normalized.push(rel);
            }
        }

        // Validate conflicts, per-owner cap, and project cap BEFORE mutating anything.
        if let Some(entries) = self.by_project.get(project_key) {
            for rel in &normalized {
                for existing in entries {
                    if existing.owner_terminal_id == owner_terminal_id
                        && existing.owner_run_id.as_deref() == owner_run_id
                    {
                        continue;
                    }
                    if let Some(hit) = existing.paths.iter().find(|p| paths_overlap(rel, p)) {
                        return Err(AcquireClaimError::Conflict(ProjectClaimConflict {
                            path: hit.clone(),
                            held_by_terminal_id: existing.owner_terminal_id.clone(),
                            held_by_run_id: existing.owner_run_id.clone(),
                            held_by_title: existing.owner_title.clone(),
                            auto_acquired: existing.auto_acquired,
                        }));
                    }
                }
            }

            let remaining_auto_count: usize = entries
                .iter()
                .filter(|e| {
                    e.owner_terminal_id == owner_terminal_id
                        && e.owner_run_id.as_deref() == owner_run_id
                        && e.auto_acquired
                })
                .flat_map(|e| e.paths.iter())
                .filter(|p| !normalized.iter().any(|n| paths_overlap(p, n)))
                .count();
            let existing_explicit_idx = entries.iter().position(|e| {
                e.owner_terminal_id == owner_terminal_id
                    && e.owner_run_id.as_deref() == owner_run_id
                    && !e.auto_acquired
            });
            let merged_explicit_count = if let Some(idx) = existing_explicit_idx {
                let mut count = entries[idx].paths.len();
                for rel in &normalized {
                    if !entries[idx].paths.contains(rel) {
                        count += 1;
                    }
                }
                count
            } else {
                if entries.len() >= MAX_PROJECT_CLAIMS {
                    return Err(AcquireClaimError::Invalid(format!(
                        "project has reached the maximum of {MAX_PROJECT_CLAIMS} claim entries"
                    )));
                }
                normalized.len()
            };
            if remaining_auto_count + merged_explicit_count > MAX_CLAIMS_PER_OWNER {
                return Err(AcquireClaimError::Invalid(format!(
                    "cannot claim more than {MAX_CLAIMS_PER_OWNER} paths per owner"
                )));
            }
        } else if normalized.len() > MAX_CLAIMS_PER_OWNER {
            return Err(AcquireClaimError::Invalid(format!(
                "cannot claim more than {MAX_CLAIMS_PER_OWNER} paths per owner"
            )));
        }

        let entries = self.by_project.entry(project_key.to_string()).or_default();

        // Remove overlapping auto-acquired paths held by the same owner (upgrade to explicit).
        for existing in entries.iter_mut() {
            if existing.owner_terminal_id == owner_terminal_id
                && existing.owner_run_id.as_deref() == owner_run_id
                && existing.auto_acquired
            {
                existing
                    .paths
                    .retain(|p| !normalized.iter().any(|n| paths_overlap(p, n)));
            }
        }
        entries.retain(|e| !e.paths.is_empty());

        let existing_explicit_idx = entries.iter().position(|e| {
            e.owner_terminal_id == owner_terminal_id
                && e.owner_run_id.as_deref() == owner_run_id
                && !e.auto_acquired
        });

        let result_claim = if let Some(idx) = existing_explicit_idx {
            let entry = &mut entries[idx];
            for rel in &normalized {
                if !entry.paths.contains(rel) {
                    entry.paths.push(rel.clone());
                }
            }
            entry.owner_title = owner_title.to_string();
            if reason.is_some() {
                entry.reason = reason;
            }
            entry.acquired_at_ms = now_ms;
            entry.clone()
        } else {
            let claim = ProjectPathClaim {
                owner_terminal_id: owner_terminal_id.to_string(),
                owner_run_id: owner_run_id.map(ToString::to_string),
                owner_title: owner_title.to_string(),
                project_key: project_key.to_string(),
                paths: normalized,
                reason,
                acquired_at_ms: now_ms,
                auto_acquired: false,
            };
            entries.push(claim.clone());
            claim
        };

        Ok(result_claim)
    }

    pub fn record_auto_claim(
        &mut self,
        project_key: &str,
        owner_terminal_id: &str,
        owner_title: &str,
        raw_path: &str,
        now_ms: u64,
    ) -> bool {
        let Ok(rel) = normalize_claim_path(raw_path) else {
            return false;
        };
        if let Some(entries) = self.by_project.get(project_key) {
            if entries
                .iter()
                .any(|e| e.paths.iter().any(|p| paths_overlap(&rel, p)))
            {
                return false;
            }
            let owner_total: usize = entries
                .iter()
                .filter(|e| e.owner_terminal_id == owner_terminal_id && e.owner_run_id.is_none())
                .map(|e| e.paths.len())
                .sum();
            if owner_total >= MAX_CLAIMS_PER_OWNER {
                return false;
            }
            let has_auto = entries.iter().any(|e| {
                e.owner_terminal_id == owner_terminal_id
                    && e.owner_run_id.is_none()
                    && e.auto_acquired
            });
            if !has_auto && entries.len() >= MAX_PROJECT_CLAIMS {
                return false;
            }
        }
        let entries = self.by_project.entry(project_key.to_string()).or_default();
        if let Some(entry) = entries.iter_mut().find(|e| {
            e.owner_terminal_id == owner_terminal_id && e.owner_run_id.is_none() && e.auto_acquired
        }) {
            entry.paths.push(rel);
            entry.owner_title = owner_title.to_string();
            entry.acquired_at_ms = now_ms;
            return true;
        }
        entries.push(ProjectPathClaim {
            owner_terminal_id: owner_terminal_id.to_string(),
            owner_run_id: None,
            owner_title: owner_title.to_string(),
            project_key: project_key.to_string(),
            paths: vec![rel],
            reason: None,
            acquired_at_ms: now_ms,
            auto_acquired: true,
        });
        true
    }

    pub fn replace_subagent_claims(
        &mut self,
        project_key: &str,
        owner_terminal_id: &str,
        owner_title: &str,
        runs: &[SubagentClaimSet],
        now_ms: u64,
    ) -> bool {
        let prev = self
            .by_project
            .get(project_key)
            .cloned()
            .unwrap_or_default();
        let mut next: Vec<ProjectPathClaim> = prev
            .iter()
            .filter(|e| !(e.owner_terminal_id == owner_terminal_id && e.owner_run_id.is_some()))
            .cloned()
            .collect();
        for run in runs {
            let mut paths = Vec::new();
            for raw in &run.paths {
                if paths.len() >= MAX_CLAIMS_PER_OWNER {
                    break;
                }
                if let Ok(rel) = normalize_claim_path(raw)
                    && !paths.contains(&rel)
                {
                    paths.push(rel);
                }
            }
            if paths.is_empty() || next.len() >= MAX_PROJECT_CLAIMS {
                continue;
            }
            next.push(ProjectPathClaim {
                owner_terminal_id: owner_terminal_id.to_string(),
                owner_run_id: Some(run.run_id.clone()),
                owner_title: owner_title.to_string(),
                project_key: project_key.to_string(),
                paths,
                reason: Some(format!("Subagent {}", run.run_id)),
                acquired_at_ms: now_ms,
                auto_acquired: false,
            });
        }
        let changed = next.len() != prev.len()
            || next.iter().zip(prev.iter()).any(|(a, b)| {
                a.owner_terminal_id != b.owner_terminal_id
                    || a.owner_run_id != b.owner_run_id
                    || a.paths != b.paths
                    || a.auto_acquired != b.auto_acquired
            });
        if changed {
            if next.is_empty() {
                self.by_project.remove(project_key);
            } else {
                self.by_project.insert(project_key.to_string(), next);
            }
        }
        changed
    }

    pub fn release(
        &mut self,
        project_key: &str,
        owner_terminal_id: &str,
        owner_run_id: Option<&str>,
        raw_paths: Option<&[String]>,
    ) -> usize {
        let Some(entries) = self.by_project.get_mut(project_key) else {
            return 0;
        };
        let filter_paths: Option<Vec<String>> = raw_paths.map(|list| {
            list.iter()
                .filter_map(|raw| normalize_claim_path(raw).ok())
                .collect()
        });
        let mut released = 0usize;
        for entry in entries.iter_mut() {
            if entry.owner_terminal_id != owner_terminal_id
                || entry.owner_run_id.as_deref() != owner_run_id
            {
                continue;
            }
            if let Some(ref targets) = filter_paths {
                let before = entry.paths.len();
                entry.paths.retain(|p| !targets.contains(p));
                released += before - entry.paths.len();
            } else {
                released += entry.paths.len();
                entry.paths.clear();
            }
        }
        entries.retain(|e| !e.paths.is_empty());
        if entries.is_empty() {
            self.by_project.remove(project_key);
        }
        released
    }

    pub fn release_auto_claims_for_terminal(&mut self, owner_terminal_id: &str) -> Vec<String> {
        let mut affected = Vec::new();
        for (pk, entries) in &mut self.by_project {
            let before = entries.len();
            entries.retain(|e| !(e.owner_terminal_id == owner_terminal_id && e.auto_acquired));
            if entries.len() != before {
                affected.push(pk.clone());
            }
        }
        self.by_project.retain(|_, v| !v.is_empty());
        affected
    }

    pub fn release_all_for_terminal(&mut self, owner_terminal_id: &str) -> Vec<String> {
        let mut affected = Vec::new();
        for (pk, entries) in &mut self.by_project {
            let before = entries.len();
            entries.retain(|e| e.owner_terminal_id != owner_terminal_id);
            if entries.len() != before {
                affected.push(pk.clone());
            }
        }
        self.by_project.retain(|_, v| !v.is_empty());
        affected
    }

    pub fn release_project(&mut self, project_key: &str) -> bool {
        self.by_project.remove(project_key).is_some()
    }

    pub fn active_project_keys(&self) -> BTreeSet<String> {
        self.by_project.keys().cloned().collect()
    }

    pub fn list_for_project(&self, project_key: &str) -> Vec<ProjectPathClaim> {
        self.by_project
            .get(project_key)
            .cloned()
            .unwrap_or_default()
    }

    pub fn active_claim_owner_for_path(
        &self,
        project_key: &str,
        raw_path: &str,
    ) -> Option<&ProjectPathClaim> {
        let rel = normalize_claim_path(raw_path).ok()?;
        let entries = self.by_project.get(project_key)?;
        entries
            .iter()
            .find(|e| e.paths.iter().any(|p| paths_overlap(&rel, p)))
    }

    pub fn has_claims_for_terminal(&self, owner_terminal_id: &str) -> bool {
        self.by_project.values().any(|entries| {
            entries
                .iter()
                .any(|e| e.owner_terminal_id == owner_terminal_id)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn explicit_acquire_conflict_upgrade_and_release() {
        let mut reg = ProjectClaimsRegistry::new();
        assert!(reg.record_auto_claim("p1", "term-1", "Backend", "src/auth/jwt.rs", 10));
        // Duplicate/overlapping auto-claim is ignored.
        assert!(!reg.record_auto_claim("p1", "term-2", "Frontend", "src/auth/jwt.rs", 11));

        // Another terminal conflicts on overlapping directory prefix.
        let err = reg
            .acquire_explicit(
                "p1",
                "term-2",
                None,
                "Frontend",
                &["src/auth".to_string()],
                None,
                12,
            )
            .unwrap_err();
        match err {
            AcquireClaimError::Conflict(c) => {
                assert_eq!(c.held_by_terminal_id, "term-1");
                assert!(c.auto_acquired);
            }
            other => panic!("expected conflict, got {other:?}"),
        }

        // Same owner upgrades auto-claim into explicit claim.
        let upgraded = reg
            .acquire_explicit(
                "p1",
                "term-1",
                None,
                "Backend",
                &["src/auth".to_string()],
                Some("Refactor auth".to_string()),
                13,
            )
            .unwrap();
        assert!(!upgraded.auto_acquired);
        assert_eq!(reg.list_for_project("p1").len(), 1);

        // Settling releases auto-claims only, preserving explicit claim.
        assert!(reg.release_auto_claims_for_terminal("term-1").is_empty());
        assert_eq!(reg.list_for_project("p1").len(), 1);

        // Cross-project isolation: term-2 can claim same path in p2.
        assert!(
            reg.acquire_explicit(
                "p2",
                "term-2",
                None,
                "Frontend",
                &["src/auth".to_string()],
                None,
                14,
            )
            .is_ok()
        );

        // Full release on close removes all claims for term-1.
        let affected = reg.release_all_for_terminal("term-1");
        assert_eq!(affected, vec!["p1".to_string()]);
        assert!(reg.list_for_project("p1").is_empty());
        assert_eq!(reg.list_for_project("p2").len(), 1);
    }

    #[test]
    fn parent_cannot_acquire_over_own_subagent_and_failed_cap_keeps_auto_claims() {
        let mut reg = ProjectClaimsRegistry::new();
        assert!(reg.replace_subagent_claims(
            "p1",
            "term-1",
            "Main",
            &[SubagentClaimSet {
                run_id: "bg-1".to_string(),
                paths: vec!["src/sub".to_string()],
            }],
            1,
        ));
        // Parent conflicts with its own running subagent.
        assert!(matches!(
            reg.acquire_explicit(
                "p1",
                "term-1",
                None,
                "Main",
                &["src/sub/file.rs".to_string()],
                None,
                2,
            ),
            Err(AcquireClaimError::Conflict(c)) if c.held_by_run_id.as_deref() == Some("bg-1")
        ));

        // check_conflict catches cross-tab overlap without mutating.
        assert!(
            reg.check_conflict("p1", "term-2", Some("bg-2"), &["src/sub/x.rs".to_string()])
                .is_err()
        );

        // Failed cap does not delete existing auto-claim.
        assert!(reg.record_auto_claim("p1", "term-2", "Peer", "src/keep.rs", 3));
        let too_many: Vec<String> = (0..=MAX_CLAIMS_PER_OWNER)
            .map(|i| format!("src/f{i}.rs"))
            .collect();
        assert!(matches!(
            reg.acquire_explicit("p1", "term-2", None, "Peer", &too_many, None, 4),
            Err(AcquireClaimError::Invalid(_))
        ));
        assert!(
            reg.active_claim_owner_for_path("p1", "src/keep.rs")
                .is_some_and(|c| c.owner_terminal_id == "term-2" && c.auto_acquired)
        );

        assert!(reg.active_project_keys().contains("p1"));
        assert!(reg.release_project("p1"));
        assert!(reg.active_project_keys().is_empty());
    }

    #[test]
    fn subagent_claims_mirror_and_auto_claim_release_on_settle() {
        let mut reg = ProjectClaimsRegistry::new();
        assert!(reg.record_auto_claim("p1", "term-1", "Main", "src/a.rs", 1));
        assert!(reg.replace_subagent_claims(
            "p1",
            "term-1",
            "Main",
            &[SubagentClaimSet {
                run_id: "bg-1".to_string(),
                paths: vec!["src/sub".to_string()],
            }],
            2,
        ));
        assert_eq!(reg.list_for_project("p1").len(), 2);
        assert!(
            reg.active_claim_owner_for_path("p1", "src/sub/file.rs")
                .is_some_and(|c| c.owner_run_id.as_deref() == Some("bg-1"))
        );

        // Settling parent releases only auto-claim, leaving subagent claim intact.
        let affected = reg.release_auto_claims_for_terminal("term-1");
        assert_eq!(affected, vec!["p1".to_string()]);
        assert_eq!(reg.list_for_project("p1").len(), 1);

        // Clearing subagent claims removes the entry cleanly.
        assert!(reg.replace_subagent_claims("p1", "term-1", "Main", &[], 3));
        assert!(reg.list_for_project("p1").is_empty());
    }
}
