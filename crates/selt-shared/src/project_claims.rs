//! Shared project-wide file claim wire schema, path normalization, overlap checks,
//! and atomic `<events_dir>/project-claims-<hash>.json` snapshot I/O.

use std::collections::BTreeSet;
use std::fs;
use std::io::ErrorKind;
use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::durable_write::durable_atomic_write;
use crate::project_keys::canonicalize_project_key;

pub const PROJECT_CLAIMS_VERSION: u32 = 1;
pub const MAX_CLAIMS_PER_OWNER: usize = 32;
pub const MAX_PROJECT_CLAIMS: usize = 256;
pub const MAX_CLAIM_PATH_CHARS: usize = 200;
pub const MAX_CLAIM_REASON_CHARS: usize = 200;
pub const MAX_PROJECT_CLAIMS_FILE_BYTES: usize = 256 * 1024;
pub const PROJECT_CLAIMS_PREFIX: &str = "project-claims-";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProjectPathClaim {
    pub owner_terminal_id: String,
    pub owner_run_id: Option<String>,
    pub owner_title: String,
    pub project_key: String,
    pub paths: Vec<String>,
    pub reason: Option<String>,
    pub acquired_at_ms: u64,
    pub auto_acquired: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProjectClaimsFile {
    pub version: u32,
    pub project_key: String,
    pub claims: Vec<ProjectPathClaim>,
}

/// Normalize a project-relative claim path into canonical POSIX form.
///
/// Rejects empty strings, control/NUL bytes, absolute paths, Windows drive prefixes,
/// paths over `MAX_CLAIM_PATH_CHARS`, parent traversals (`..`), and any `.git` segment.
pub fn normalize_claim_path(raw: &str) -> Result<String, String> {
    if raw.bytes().any(|b| b < 0x20 || b == 0x7f) {
        return Err("claim path must not contain control characters".to_string());
    }
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("claim path must not be empty".to_string());
    }
    if trimmed.starts_with('/') || trimmed.starts_with('\\') {
        return Err("claim path must be relative to the project root".to_string());
    }
    let bytes = trimmed.as_bytes();
    if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
        return Err("claim path must be relative to the project root".to_string());
    }
    if trimmed.chars().count() > MAX_CLAIM_PATH_CHARS {
        return Err(format!(
            "claim path exceeds {MAX_CLAIM_PATH_CHARS} characters"
        ));
    }
    let replaced = trimmed.replace('\\', "/");
    let mut kept = Vec::new();
    for seg in replaced.split('/') {
        if seg.is_empty() || seg == "." {
            continue;
        }
        if seg == ".." {
            return Err(format!(
                "claim path must not escape project root: {trimmed}"
            ));
        }
        if seg.eq_ignore_ascii_case(".git") {
            return Err("claim path must not target .git".to_string());
        }
        kept.push(seg);
    }
    if kept.is_empty() {
        return Err("claim path must not be empty".to_string());
    }
    Ok(kept.join("/"))
}

/// True when two normalized paths are equal or one is a directory prefix of the other.
pub fn paths_overlap(a: &str, b: &str) -> bool {
    a == b
        || a.strip_prefix(b).is_some_and(|r| r.starts_with('/'))
        || b.strip_prefix(a).is_some_and(|r| r.starts_with('/'))
}

fn fnv1a_salted(seed: u64, data: &[u8]) -> u64 {
    const FNV_PRIME: u64 = 0x0000_0100_0000_01b3;
    let mut hash = seed;
    for byte in data {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(FNV_PRIME);
    }
    hash
}

/// Deterministic, filesystem-safe ASCII filename derived from `canonicalize_project_key(project_key)`.
///
/// Works safely for project keys containing spaces, Unicode, `@`, `+`, `..`, or >128 bytes.
pub fn project_claims_file_name(project_key: &str) -> String {
    let canonical = canonicalize_project_key(project_key);
    let h1 = fnv1a_salted(0xcbf2_9ce4_8422_2325, canonical.as_bytes());
    let h2 = fnv1a_salted(0xaf63_dc4c_8601_ec8c, canonical.as_bytes());
    format!("{PROJECT_CLAIMS_PREFIX}{h1:016x}{h2:016x}.json")
}

pub fn write_project_claims_file(
    events_dir: &Path,
    project_key: &str,
    claims: &[ProjectPathClaim],
) -> Result<(), String> {
    let canonical = canonicalize_project_key(project_key);
    let name = project_claims_file_name(&canonical);
    let path = events_dir.join(name);
    if claims.is_empty() {
        match fs::remove_file(&path) {
            Ok(()) => return Ok(()),
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(format!("failed to remove project claims file: {e}")),
        }
    }
    fs::create_dir_all(events_dir)
        .map_err(|e| format!("failed to create events directory: {e}"))?;
    let payload = ProjectClaimsFile {
        version: PROJECT_CLAIMS_VERSION,
        project_key: canonical,
        claims: claims.iter().take(MAX_PROJECT_CLAIMS).cloned().collect(),
    };
    let bytes = serde_json::to_vec(&payload)
        .map_err(|e| format!("failed to serialize project claims: {e}"))?;
    if bytes.len() > MAX_PROJECT_CLAIMS_FILE_BYTES {
        return Err("project claims snapshot exceeds maximum file size".to_string());
    }
    durable_atomic_write(&path, &bytes)
        .map_err(|e| format!("failed to write project claims file: {e}"))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let _ = fs::set_permissions(&path, fs::Permissions::from_mode(0o600));
    }
    Ok(())
}

/// Read `<events_dir>/project-claims-<hash>.json`.
///
/// Returns `Ok(None)` when absent. Fails closed (`Err`) on symlinks, non-regular files,
/// oversized files, corrupt JSON, version mismatch, or mismatched `project_key`.
pub fn read_project_claims_file(
    events_dir: &Path,
    project_key: &str,
) -> Result<Option<Vec<ProjectPathClaim>>, String> {
    let canonical = canonicalize_project_key(project_key);
    let name = project_claims_file_name(&canonical);
    let path = events_dir.join(name);
    let meta = match fs::symlink_metadata(&path) {
        Ok(m) => m,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(format!("failed to stat project claims file: {e}")),
    };
    if !meta.file_type().is_file() || meta.file_type().is_symlink() {
        return Err("project claims file is not a regular file".to_string());
    }
    if meta.len() > MAX_PROJECT_CLAIMS_FILE_BYTES as u64 {
        return Err("project claims file exceeds maximum size".to_string());
    }
    let bytes = fs::read(&path).map_err(|e| format!("failed to read project claims file: {e}"))?;
    if bytes.len() > MAX_PROJECT_CLAIMS_FILE_BYTES {
        return Err("project claims file exceeds maximum size".to_string());
    }
    let file: ProjectClaimsFile = serde_json::from_slice(&bytes)
        .map_err(|_| "project claims file is malformed JSON".to_string())?;
    if file.version != PROJECT_CLAIMS_VERSION {
        return Err("project claims file version mismatch".to_string());
    }
    if file.project_key != canonical {
        return Err("project claims file project key mismatch".to_string());
    }
    Ok(Some(file.claims))
}

pub fn remove_project_claims_file(events_dir: &Path, project_key: &str) {
    let name = project_claims_file_name(project_key);
    let _ = fs::remove_file(events_dir.join(name));
}

/// Remove regular non-symlink `project-claims-*.json` files whose hash filename is not in
/// `active_project_keys`.
pub fn reap_stale_project_claims(
    events_dir: &Path,
    active_project_keys: &BTreeSet<String>,
) -> usize {
    let Ok(dir_meta) = fs::symlink_metadata(events_dir) else {
        return 0;
    };
    if !dir_meta.file_type().is_dir() || dir_meta.file_type().is_symlink() {
        return 0;
    }
    let Ok(entries) = fs::read_dir(events_dir) else {
        return 0;
    };
    let keep_files: BTreeSet<String> = active_project_keys
        .iter()
        .map(|k| project_claims_file_name(k))
        .collect();
    let mut removed = 0usize;
    for entry in entries.flatten() {
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        if !name_str.starts_with(PROJECT_CLAIMS_PREFIX) || !name_str.ends_with(".json") {
            continue;
        }
        if keep_files.contains(name_str.as_ref()) {
            continue;
        }
        let path = entry.path();
        let Ok(meta) = fs::symlink_metadata(&path) else {
            continue;
        };
        if !meta.file_type().is_file() || meta.file_type().is_symlink() {
            continue;
        }
        if fs::remove_file(&path).is_ok() {
            removed += 1;
        }
    }
    removed
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(label: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "selt-project-claims-{label}-{}",
            uuid::Uuid::new_v4().simple()
        ));
        let _ = fs::create_dir_all(&dir);
        dir
    }

    fn sample_claim(project_key: &str, tid: &str, paths: &[&str]) -> ProjectPathClaim {
        ProjectPathClaim {
            owner_terminal_id: tid.to_string(),
            owner_run_id: None,
            owner_title: "Agent".to_string(),
            project_key: project_key.to_string(),
            paths: paths.iter().map(|s| s.to_string()).collect(),
            reason: Some("test".to_string()),
            acquired_at_ms: 123,
            auto_acquired: false,
        }
    }

    #[test]
    fn normalize_claim_path_handles_slashes_dots_and_rejects_escapes() {
        assert_eq!(normalize_claim_path("./src//auth/").unwrap(), "src/auth");
        assert_eq!(normalize_claim_path("src\\a.rs").unwrap(), "src/a.rs");
        assert!(normalize_claim_path("").is_err());
        assert!(normalize_claim_path("./.").is_err());
        assert!(normalize_claim_path("/abs/path").is_err());
        assert!(normalize_claim_path("\\abs\\path").is_err());
        assert!(normalize_claim_path("C:/windows/path").is_err());
        assert!(normalize_claim_path("../secret").is_err());
        assert!(normalize_claim_path("src/../secret").is_err());
        assert!(normalize_claim_path(".git").is_err());
        assert!(normalize_claim_path(".GIT/config").is_err());
        assert!(normalize_claim_path("sub/.git/HEAD").is_err());
        assert!(normalize_claim_path("src/a\0b").is_err());
        let too_long = "a/".repeat(120);
        assert!(normalize_claim_path(&too_long).is_err());
    }

    #[test]
    fn paths_overlap_respects_directory_boundaries() {
        assert!(paths_overlap("src/auth", "src/auth"));
        assert!(paths_overlap("src/auth", "src/auth/jwt.rs"));
        assert!(paths_overlap("src/auth/jwt.rs", "src/auth"));
        assert!(!paths_overlap("src/auth", "src/auth2/jwt.rs"));
        assert!(!paths_overlap("src/a.rs", "src/b.rs"));
    }

    #[test]
    fn write_read_remove_and_reap_project_claims_snapshot() {
        let dir = temp_dir("io");
        assert!(read_project_claims_file(&dir, "proj-a").unwrap().is_none());

        // Spaces, Unicode, punctuation, and >128 byte project keys all work safely.
        let unicode_key = "--Users-josé-My Projects-app@2026--".repeat(4);
        let unicode_claims = vec![sample_claim(&unicode_key, "term-1", &["src/auth"])];
        write_project_claims_file(&dir, &unicode_key, &unicode_claims).unwrap();
        assert_eq!(
            read_project_claims_file(&dir, &unicode_key)
                .unwrap()
                .unwrap(),
            unicode_claims
        );
        remove_project_claims_file(&dir, &unicode_key);
        assert!(
            read_project_claims_file(&dir, &unicode_key)
                .unwrap()
                .is_none()
        );

        let claims = vec![sample_claim("proj-a", "term-1", &["src/auth"])];
        write_project_claims_file(&dir, "proj-a", &claims).unwrap();
        let loaded = read_project_claims_file(&dir, "proj-a")
            .unwrap()
            .expect("claims present");
        assert_eq!(loaded, claims);

        // Corrupt JSON fails closed.
        let path_a = dir.join(project_claims_file_name("proj-a"));
        fs::write(&path_a, b"{not json").unwrap();
        assert!(read_project_claims_file(&dir, "proj-a").is_err());

        // Version mismatch fails closed.
        fs::write(
            &path_a,
            r#"{"version":99,"projectKey":"proj-a","claims":[]}"#,
        )
        .unwrap();
        assert!(read_project_claims_file(&dir, "proj-a").is_err());

        // Project key mismatch fails closed.
        fs::write(
            &path_a,
            r#"{"version":1,"projectKey":"proj-other","claims":[]}"#,
        )
        .unwrap();
        assert!(read_project_claims_file(&dir, "proj-a").is_err());

        // Writing empty slice removes file.
        write_project_claims_file(&dir, "proj-a", &[]).unwrap();
        assert!(!path_a.exists());

        // Reap removes only inactive project claims files.
        write_project_claims_file(&dir, "proj-active", &claims).unwrap();
        write_project_claims_file(&dir, "proj-stale", &claims).unwrap();
        let active: BTreeSet<String> = ["proj-active".to_string()].into_iter().collect();
        assert_eq!(reap_stale_project_claims(&dir, &active), 1);
        assert!(dir.join(project_claims_file_name("proj-active")).exists());
        assert!(!dir.join(project_claims_file_name("proj-stale")).exists());

        #[cfg(unix)]
        {
            let target = dir.join("real.json");
            fs::write(
                &target,
                r#"{"version":1,"projectKey":"proj-sym","claims":[]}"#,
            )
            .unwrap();
            let sym = dir.join(project_claims_file_name("proj-sym"));
            let _ = std::os::unix::fs::symlink(&target, &sym);
            assert!(read_project_claims_file(&dir, "proj-sym").is_err());
        }

        let _ = fs::remove_dir_all(&dir);
    }
}
