//! Canonical permission modes and per-project allow-rule shapes.

use std::collections::HashSet;

use serde::{Deserialize, Serialize};
use serde_json::Value;

pub const MAX_PERMISSION_RULES_PER_KIND: usize = 100;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AgentPermissionMode {
    #[default]
    Ask,
    Dangerous,
    Always,
}

impl AgentPermissionMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Ask => "ask",
            Self::Dangerous => "dangerous",
            Self::Always => "always",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim() {
            "ask" => Some(Self::Ask),
            "dangerous" => Some(Self::Dangerous),
            "always" => Some(Self::Always),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PermissionRuleKind {
    Bash,
    Mcp,
    Preview,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProjectPermissionRules {
    pub bash_allow: Vec<String>,
    pub mcp_allow: Vec<String>,
    pub preview_origins: Vec<String>,
}

pub fn sanitize_permission_mode(
    raw: Option<&Value>,
    fallback: AgentPermissionMode,
) -> AgentPermissionMode {
    let Some(Value::String(s)) = raw else {
        return fallback;
    };
    match s.trim() {
        "ask" => AgentPermissionMode::Ask,
        "dangerous" => AgentPermissionMode::Dangerous,
        "always" => AgentPermissionMode::Always,
        _ => fallback,
    }
}

fn has_control_chars(s: &str) -> bool {
    s.bytes().any(|b| b < 0x20 || b == 0x7f)
}

fn has_bash_meta_chars(s: &str) -> bool {
    s.chars().any(|c| {
        matches!(
            c,
            ';' | '&' | '|' | '`' | '$' | '>' | '<' | '\\' | '\n' | '\r'
        )
    })
}

pub fn normalize_bash_prefix_rule(raw: &str) -> Option<String> {
    let collapsed = raw.split_whitespace().collect::<Vec<_>>().join(" ");
    if collapsed.is_empty() || collapsed.len() > 128 {
        return None;
    }
    if has_control_chars(&collapsed) || has_bash_meta_chars(&collapsed) {
        return None;
    }
    Some(collapsed)
}

pub fn normalize_mcp_rule(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.len() > 160 || has_control_chars(trimmed) {
        return None;
    }
    let (server, tool) = trimmed.split_once('/')?;
    if server.is_empty()
        || tool.is_empty()
        || server.contains(char::is_whitespace)
        || tool.contains(char::is_whitespace)
        || tool.contains('/')
    {
        return None;
    }
    Some(format!("{server}/{tool}"))
}

pub fn normalize_preview_origin_rule(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.len() > 512 || has_control_chars(trimmed) {
        return None;
    }
    let (scheme, rest) = trimmed
        .strip_prefix("http://")
        .map(|r| ("http", r))
        .or_else(|| trimmed.strip_prefix("https://").map(|r| ("https", r)))?;
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    if authority.is_empty() || authority.contains(char::is_whitespace) || authority.contains('@') {
        return None;
    }
    // Lowercase host while preserving port if present.
    let origin = if let Some(bracket_end) = authority.rfind(']') {
        let host = &authority[..=bracket_end];
        let after = &authority[bracket_end + 1..];
        format!("{scheme}://{}{after}", host.to_ascii_lowercase())
    } else if let Some((host, port)) = authority.split_once(':') {
        if port.is_empty() || !port.chars().all(|c| c.is_ascii_digit()) {
            return None;
        }
        let port_num: u16 = port.parse().ok()?;
        let is_default =
            (scheme == "http" && port_num == 80) || (scheme == "https" && port_num == 443);
        if is_default {
            format!("{scheme}://{}", host.to_ascii_lowercase())
        } else {
            format!("{scheme}://{}:{port_num}", host.to_ascii_lowercase())
        }
    } else {
        format!("{scheme}://{}", authority.to_ascii_lowercase())
    };
    Some(origin)
}

pub fn normalize_permission_rule(kind: PermissionRuleKind, raw: &str) -> Option<String> {
    match kind {
        PermissionRuleKind::Bash => normalize_bash_prefix_rule(raw),
        PermissionRuleKind::Mcp => normalize_mcp_rule(raw),
        PermissionRuleKind::Preview => normalize_preview_origin_rule(raw),
    }
}

fn dedupe_capped(values: Option<&Value>, normalize: fn(&str) -> Option<String>) -> Vec<String> {
    let Some(Value::Array(items)) = values else {
        return Vec::new();
    };
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for entry in items {
        let Some(raw) = entry.as_str() else {
            continue;
        };
        let Some(norm) = normalize(raw) else {
            continue;
        };
        if seen.insert(norm.clone()) {
            out.push(norm);
            if out.len() >= MAX_PERMISSION_RULES_PER_KIND {
                break;
            }
        }
    }
    out
}

pub fn normalize_project_permission_rules(raw: &Value) -> ProjectPermissionRules {
    let Some(obj) = raw.as_object() else {
        return ProjectPermissionRules::default();
    };
    ProjectPermissionRules {
        bash_allow: dedupe_capped(obj.get("bashAllow"), normalize_bash_prefix_rule),
        mcp_allow: dedupe_capped(obj.get("mcpAllow"), normalize_mcp_rule),
        preview_origins: dedupe_capped(obj.get("previewOrigins"), normalize_preview_origin_rule),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn permission_rule_normalization_rejects_unsafe_inputs() {
        assert_eq!(
            normalize_bash_prefix_rule("  cargo   test "),
            Some("cargo test".into())
        );
        assert_eq!(normalize_bash_prefix_rule("rm -rf / && echo"), None);
        assert_eq!(
            normalize_mcp_rule("github/get_issue"),
            Some("github/get_issue".into())
        );
        assert_eq!(normalize_mcp_rule("github/a/b"), None);
        assert_eq!(
            normalize_preview_origin_rule("https://LOCALHOST:3000/app?x=1"),
            Some("https://localhost:3000".into())
        );
        assert_eq!(
            normalize_preview_origin_rule("https://example.com:443/path"),
            Some("https://example.com".into())
        );
        assert_eq!(normalize_preview_origin_rule("file:///etc/passwd"), None);
    }

    #[test]
    fn sanitize_mode_and_rules_dedupes() {
        assert_eq!(
            sanitize_permission_mode(Some(&json!("dangerous")), AgentPermissionMode::Ask),
            AgentPermissionMode::Dangerous
        );
        assert_eq!(
            sanitize_permission_mode(Some(&json!("unknown")), AgentPermissionMode::Ask),
            AgentPermissionMode::Ask
        );
        let rules = normalize_project_permission_rules(&json!({
            "bashAllow": ["cargo test", "cargo   test", "bad;cmd"],
            "mcpAllow": ["a/b", "invalid"],
            "previewOrigins": ["http://localhost:5173/foo"]
        }));
        assert_eq!(rules.bash_allow, vec!["cargo test"]);
        assert_eq!(rules.mcp_allow, vec!["a/b"]);
        assert_eq!(rules.preview_origins, vec!["http://localhost:5173"]);
    }
}
