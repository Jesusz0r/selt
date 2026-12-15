//! Per-project saved agent permission rules (`v0.1.80:src/settings-permissions.ts`).
//!
//! Stores normalized `ProjectPermissionRules` (`bashAllow`, `mcpAllow`,
//! `previewOrigins`) atomically under `<data_dir>/permissions/<project_key>.json`.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use selt_shared::durable_write::durable_atomic_write;
use selt_shared::permissions::{
    MAX_PERMISSION_RULES_PER_KIND, PermissionRuleKind, ProjectPermissionRules,
    normalize_permission_rule, normalize_project_permission_rules,
};
use serde_json::Value;

pub fn permissions_file_path(data_dir: &Path, project_key: &str) -> PathBuf {
    let safe_key: String = project_key
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect();
    data_dir
        .join("permissions")
        .join(format!("{safe_key}.json"))
}

pub fn load_project_permissions(data_dir: &Path, project_key: &str) -> ProjectPermissionRules {
    let path = permissions_file_path(data_dir, project_key);
    let Ok(raw) = fs::read_to_string(&path) else {
        return ProjectPermissionRules::default();
    };
    let Ok(val) = serde_json::from_str::<Value>(&raw) else {
        return ProjectPermissionRules::default();
    };
    normalize_project_permission_rules(&val)
}

pub fn save_project_permissions(
    data_dir: &Path,
    project_key: &str,
    rules: &ProjectPermissionRules,
) -> io::Result<()> {
    let path = permissions_file_path(data_dir, project_key);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let json = serde_json::to_string_pretty(rules).map_err(io::Error::other)?;
    durable_atomic_write(&path, format!("{json}\n").as_bytes()).map_err(|e| e.source)
}

pub fn add_project_permission_rule(
    data_dir: &Path,
    project_key: &str,
    kind: PermissionRuleKind,
    raw_rule: &str,
) -> Result<ProjectPermissionRules, String> {
    let Some(norm) = normalize_permission_rule(kind, raw_rule) else {
        return Err(match kind {
            PermissionRuleKind::Bash => "Invalid bash prefix rule (no shell metacharacters)".into(),
            PermissionRuleKind::Mcp => "Invalid MCP rule (expected server/tool)".into(),
            PermissionRuleKind::Preview => {
                "Invalid preview origin (expected http:// or https:// origin)".into()
            }
        });
    };
    let mut rules = load_project_permissions(data_dir, project_key);
    let list = match kind {
        PermissionRuleKind::Bash => &mut rules.bash_allow,
        PermissionRuleKind::Mcp => &mut rules.mcp_allow,
        PermissionRuleKind::Preview => &mut rules.preview_origins,
    };
    if !list.iter().any(|r| r == &norm) {
        if list.len() >= MAX_PERMISSION_RULES_PER_KIND {
            return Err(format!(
                "Maximum of {MAX_PERMISSION_RULES_PER_KIND} rules reached"
            ));
        }
        list.push(norm);
    }
    save_project_permissions(data_dir, project_key, &rules)
        .map_err(|e| format!("Failed to save permission rules: {e}"))?;
    Ok(rules)
}

pub fn remove_project_permission_rule(
    data_dir: &Path,
    project_key: &str,
    kind: PermissionRuleKind,
    rule: &str,
) -> Result<ProjectPermissionRules, String> {
    let mut rules = load_project_permissions(data_dir, project_key);
    let list = match kind {
        PermissionRuleKind::Bash => &mut rules.bash_allow,
        PermissionRuleKind::Mcp => &mut rules.mcp_allow,
        PermissionRuleKind::Preview => &mut rules.preview_origins,
    };
    list.retain(|r| r != rule);
    save_project_permissions(data_dir, project_key, &rules)
        .map_err(|e| format!("Failed to save permission rules: {e}"))?;
    Ok(rules)
}

pub fn clear_project_permissions(
    data_dir: &Path,
    project_key: &str,
) -> Result<ProjectPermissionRules, String> {
    let empty = ProjectPermissionRules::default();
    save_project_permissions(data_dir, project_key, &empty)
        .map_err(|e| format!("Failed to clear permission rules: {e}"))?;
    Ok(empty)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn adds_removes_dedupes_and_clears_project_permission_rules() {
        let dir = std::env::temp_dir().join(format!("selt-perms-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&dir).unwrap();

        let rules =
            add_project_permission_rule(&dir, "proj-a", PermissionRuleKind::Bash, "cargo test")
                .unwrap();
        assert_eq!(rules.bash_allow, vec!["cargo test"]);

        // Reject shell metacharacters.
        assert!(
            add_project_permission_rule(
                &dir,
                "proj-a",
                PermissionRuleKind::Bash,
                "cargo test; rm -rf /"
            )
            .is_err()
        );

        let rules = add_project_permission_rule(
            &dir,
            "proj-a",
            PermissionRuleKind::Mcp,
            "github/list_issues",
        )
        .unwrap();
        assert_eq!(rules.mcp_allow, vec!["github/list_issues"]);

        let rules = add_project_permission_rule(
            &dir,
            "proj-a",
            PermissionRuleKind::Preview,
            "https://Example.COM:443/path",
        )
        .unwrap();
        assert_eq!(rules.preview_origins, vec!["https://example.com"]);

        let loaded = load_project_permissions(&dir, "proj-a");
        assert_eq!(loaded, rules);

        let after_rm =
            remove_project_permission_rule(&dir, "proj-a", PermissionRuleKind::Bash, "cargo test")
                .unwrap();
        assert!(after_rm.bash_allow.is_empty());

        let cleared = clear_project_permissions(&dir, "proj-a").unwrap();
        assert!(cleared.mcp_allow.is_empty() && cleared.preview_origins.is_empty());

        let _ = fs::remove_dir_all(&dir);
    }
}
