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
    let (scheme_raw, rest) = trimmed.split_once("://")?;
    let scheme = if scheme_raw.eq_ignore_ascii_case("http") {
        "http"
    } else if scheme_raw.eq_ignore_ascii_case("https") {
        "https"
    } else {
        return None;
    };
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    let (raw_host, port) = crate::web_preview::parse_authority(authority).ok()?;
    let host = if raw_host == "0.0.0.0" {
        "localhost".to_string()
    } else {
        raw_host
    };
    let normalized_port = match (scheme, port) {
        ("http", Some(80)) | ("https", Some(443)) => None,
        (_, other) => other,
    };
    Some(match normalized_port {
        Some(p) => format!("{scheme}://{host}:{p}"),
        None => format!("{scheme}://{host}"),
    })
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
        assert_eq!(
            normalize_preview_origin_rule("HTTPS://EXAMPLE.COM:443/path"),
            Some("https://example.com".into())
        );
        assert_eq!(
            normalize_preview_origin_rule("HTTP://localhost:80/app"),
            Some("http://localhost".into())
        );
        assert_eq!(
            normalize_preview_origin_rule("http://[::1]:80/app"),
            Some("http://[::1]".into())
        );
        assert_eq!(
            normalize_preview_origin_rule("HTTPS://[2001:DB8::1]:443/app"),
            Some("https://[2001:db8::1]".into())
        );
        assert_eq!(
            normalize_preview_origin_rule("https://[::1]:8443/app"),
            Some("https://[::1]:8443".into())
        );
        assert_eq!(normalize_preview_origin_rule("http://:8080"), None);
        assert_eq!(normalize_preview_origin_rule("http://foo]:8080"), None);
        assert_eq!(
            normalize_preview_origin_rule("http://[not-ipv6]:8080"),
            None
        );
        assert_eq!(normalize_preview_origin_rule("http://[::1]trailing"), None);
        assert_eq!(
            normalize_preview_origin_rule(r"https://169.254.169.254\latest"),
            None
        );
        assert_eq!(
            normalize_preview_origin_rule("http://0.0.0.0:3000/app"),
            Some("http://localhost:3000".into())
        );
        assert_eq!(
            normalize_preview_origin_rule("http://0.0.0.0:80/"),
            Some("http://localhost".into())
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
