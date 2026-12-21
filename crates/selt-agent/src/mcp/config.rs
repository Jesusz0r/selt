//! MCP server configuration parsing, preset catalog, SSRF-safe URL validation,
//! cwd jailing, and atomic file mutation (`v0.1.80:agent-core/mcp/{config,catalog}.ts`).

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Component, Path, PathBuf};

use selt_shared::durable_write::durable_atomic_write;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use url::Url;

use crate::tools::net::outbound_url_error;

pub const MAX_MCP_SERVERS: usize = 8;
pub const MAX_MCP_TOOLS: usize = 512;
pub const MAX_MCP_TOOL_BYTES: usize = 4 * 1024 * 1024;
pub const MAX_MCP_JSON_BYTES: usize = 64 * 1024;
pub const MCP_HANDSHAKE_MS: u64 = 10_000;
pub const MCP_CALL_MS: u64 = 60_000;
pub const MCP_RESULT_BYTES: usize = 20 * 1024;
pub const MCP_PROTOCOL: &str = "2025-06-18";
pub const MCP_HTTP_BODY_BYTES: usize = 4 * 1024 * 1024;
pub const SCHEMA_CAP: usize = 56 * 1024;
pub const SCHEMA_MAX_DEPTH: usize = 64;

const HEADER_SKIP: [&str; 8] = [
    "host",
    "content-length",
    "transfer-encoding",
    "connection",
    "content-type",
    "accept",
    "mcp-session-id",
    "mcp-protocol-version",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum McpPresetCategory {
    Observability,
    Cloud,
    DataAuth,
    CodeWork,
    DesignDocs,
    Payments,
}

impl McpPresetCategory {
    pub const ALL: &'static [Self] = &[
        Self::Observability,
        Self::Cloud,
        Self::DataAuth,
        Self::CodeWork,
        Self::DesignDocs,
        Self::Payments,
    ];

    pub const fn label(self) -> &'static str {
        match self {
            Self::Observability => "Observability",
            Self::Cloud => "Cloud",
            Self::DataAuth => "Data & Auth",
            Self::CodeWork => "Code & Work",
            Self::DesignDocs => "Design & Docs",
            Self::Payments => "Payments",
        }
    }

    pub const fn key_slug(self) -> &'static str {
        match self {
            Self::Observability => "observability",
            Self::Cloud => "cloud",
            Self::DataAuth => "data-auth",
            Self::CodeWork => "code-work",
            Self::DesignDocs => "design-docs",
            Self::Payments => "payments",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum McpPresetAuth {
    Oauth,
    OauthOrBearer,
    Bearer,
    None,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct McpPreset {
    pub id: &'static str,
    pub label: &'static str,
    pub category: McpPresetCategory,
    pub description: &'static str,
    pub keywords: &'static str,
    pub url: &'static str,
    pub auth: McpPresetAuth,
    pub token_label: Option<&'static str>,
}

pub const MCP_CATALOG: &[McpPreset] = &[
    // Observability
    McpPreset {
        id: "sentry",
        label: "Sentry",
        category: McpPresetCategory::Observability,
        description: "Errors, issues, traces, releases, and root-cause analysis on Sentry",
        keywords: "errors issues traces crashes monitoring alerts seer",
        url: "https://mcp.sentry.dev/mcp",
        auth: McpPresetAuth::Oauth,
        token_label: None,
    },
    McpPreset {
        id: "posthog",
        label: "PostHog",
        category: McpPresetCategory::Observability,
        description: "Product analytics, feature flags, experiments, and session insights",
        keywords: "analytics feature flags experiments funnels session replay",
        url: "https://mcp.posthog.com/mcp",
        auth: McpPresetAuth::OauthOrBearer,
        token_label: Some("Personal API Key"),
    },
    McpPreset {
        id: "datadog",
        label: "Datadog",
        category: McpPresetCategory::Observability,
        description: "Logs, metrics, APM traces, monitors, and incidents on Datadog",
        keywords: "apm logs metrics monitors traces incidents observability",
        url: "https://mcp.datadoghq.com/v1/mcp",
        auth: McpPresetAuth::Oauth,
        token_label: None,
    },
    McpPreset {
        id: "grafana",
        label: "Grafana",
        category: McpPresetCategory::Observability,
        description: "Dashboards, Prometheus/Loki queries, and alerts on Grafana Cloud",
        keywords: "dashboards prometheus loki metrics alerts tempo",
        url: "https://mcp.grafana.com/mcp",
        auth: McpPresetAuth::Oauth,
        token_label: None,
    },
    McpPreset {
        id: "axiom",
        label: "Axiom",
        category: McpPresetCategory::Observability,
        description: "High-speed log search, APL queries, and datasets on Axiom",
        keywords: "logs apl datasets events observability",
        url: "https://mcp.axiom.co/mcp",
        auth: McpPresetAuth::OauthOrBearer,
        token_label: Some("API Token"),
    },
    // Cloud
    McpPreset {
        id: "vercel",
        label: "Vercel",
        category: McpPresetCategory::Cloud,
        description: "Projects, deployments, domains, and logs on Vercel",
        keywords: "deploy preview domains functions nextjs hosting",
        url: "https://mcp.vercel.com",
        auth: McpPresetAuth::Oauth,
        token_label: None,
    },
    McpPreset {
        id: "cloudflare",
        label: "Cloudflare",
        category: McpPresetCategory::Cloud,
        description: "Workers, R2, D1, KV, DNS, and Cloudflare APIs",
        keywords: "workers r2 d1 kv dns pages edge",
        url: "https://mcp.cloudflare.com/mcp",
        auth: McpPresetAuth::OauthOrBearer,
        token_label: Some("API Token"),
    },
    McpPreset {
        id: "railway",
        label: "Railway",
        category: McpPresetCategory::Cloud,
        description: "Deployments, services, variables, and logs on Railway",
        keywords: "deploy services postgres containers logs hosting",
        url: "https://mcp.railway.com",
        auth: McpPresetAuth::OauthOrBearer,
        token_label: Some("API Token"),
    },
    McpPreset {
        id: "render",
        label: "Render",
        category: McpPresetCategory::Cloud,
        description: "Services, deploys, Postgres, and runtime logs on Render",
        keywords: "deploy services web postgres logs hosting",
        url: "https://mcp.render.com/mcp",
        auth: McpPresetAuth::OauthOrBearer,
        token_label: Some("API Key"),
    },
    // Data & Auth
    McpPreset {
        id: "supabase",
        label: "Supabase",
        category: McpPresetCategory::DataAuth,
        description: "Database, auth, migrations, and projects on Supabase",
        keywords: "postgres database sql auth migrations storage",
        url: "https://mcp.supabase.com/mcp",
        auth: McpPresetAuth::OauthOrBearer,
        token_label: Some("Personal Access Token"),
    },
    McpPreset {
        id: "neon",
        label: "Neon",
        category: McpPresetCategory::DataAuth,
        description: "Serverless Postgres branches, SQL queries, and migrations on Neon",
        keywords: "postgres serverless database branches sql",
        url: "https://mcp.neon.tech/mcp",
        auth: McpPresetAuth::OauthOrBearer,
        token_label: Some("API Key"),
    },
    McpPreset {
        id: "clerk",
        label: "Clerk",
        category: McpPresetCategory::DataAuth,
        description: "Users, organizations, auth config, and SDK docs on Clerk",
        keywords: "auth authentication users organizations sessions",
        url: "https://mcp.clerk.com/mcp",
        auth: McpPresetAuth::Oauth,
        token_label: None,
    },
    // Code & Work
    McpPreset {
        id: "github",
        label: "GitHub",
        category: McpPresetCategory::CodeWork,
        description: "Repositories, issues, pull requests, and actions on GitHub",
        keywords: "git repos issues pull requests actions pr",
        url: "https://api.githubcopilot.com/mcp/",
        auth: McpPresetAuth::Bearer,
        token_label: Some("Personal Access Token"),
    },
    McpPreset {
        id: "gitlab",
        label: "GitLab",
        category: McpPresetCategory::CodeWork,
        description: "Merge requests, issues, CI pipelines, and repos on GitLab",
        keywords: "git repos merge requests pipelines ci issues",
        url: "https://gitlab.com/api/v4/mcp",
        auth: McpPresetAuth::OauthOrBearer,
        token_label: Some("Personal Access Token"),
    },
    McpPreset {
        id: "linear",
        label: "Linear",
        category: McpPresetCategory::CodeWork,
        description: "Issues, cycles, projects, and roadmaps on Linear",
        keywords: "issues tickets cycles projects sprints roadmap",
        url: "https://mcp.linear.app/mcp",
        auth: McpPresetAuth::OauthOrBearer,
        token_label: Some("Personal API Key"),
    },
    McpPreset {
        id: "atlassian",
        label: "Atlassian",
        category: McpPresetCategory::CodeWork,
        description: "Jira issues, Confluence docs, and Compass services",
        keywords: "jira confluence issues tickets wiki docs compass",
        url: "https://mcp.atlassian.com/v2/mcp",
        auth: McpPresetAuth::Oauth,
        token_label: None,
    },
    McpPreset {
        id: "notion",
        label: "Notion",
        category: McpPresetCategory::CodeWork,
        description: "Pages, databases, specs, and workspace search on Notion",
        keywords: "docs wiki notes pages databases specs",
        url: "https://mcp.notion.com/mcp",
        auth: McpPresetAuth::Oauth,
        token_label: None,
    },
    // Design & Docs
    McpPreset {
        id: "figma",
        label: "Figma",
        category: McpPresetCategory::DesignDocs,
        description: "Frames, design tokens, components, and Dev Mode specs on Figma",
        keywords: "design ui frames tokens components dev mode",
        url: "https://mcp.figma.com/mcp",
        auth: McpPresetAuth::Oauth,
        token_label: None,
    },
    McpPreset {
        id: "context7",
        label: "Context7",
        category: McpPresetCategory::DesignDocs,
        description: "Up-to-date library and framework documentation lookup",
        keywords: "docs documentation upstash libraries sdk",
        url: "https://mcp.context7.com/mcp",
        auth: McpPresetAuth::Bearer,
        token_label: Some("Optional API Key"),
    },
    // Payments
    McpPreset {
        id: "stripe",
        label: "Stripe",
        category: McpPresetCategory::Payments,
        description: "Payments, customers, subscriptions, and Stripe docs",
        keywords: "payments billing checkout subscriptions customers invoices",
        url: "https://mcp.stripe.com",
        auth: McpPresetAuth::OauthOrBearer,
        token_label: Some("Restricted / Agent API Key"),
    },
];

pub fn find_mcp_preset(id: &str) -> Option<&'static McpPreset> {
    let norm = id.trim().to_ascii_lowercase();
    if norm.is_empty() {
        return None;
    }
    MCP_CATALOG.iter().find(|p| p.id == norm)
}

/// Multi-word ASCII case-insensitive search across a preset's metadata.
pub fn preset_matches_query(preset: &McpPreset, query: &str) -> bool {
    let words: Vec<String> = query
        .split_whitespace()
        .map(str::to_ascii_lowercase)
        .collect();
    if words.is_empty() {
        return true;
    }
    let auth_terms = match preset.auth {
        McpPresetAuth::Oauth => "oauth",
        McpPresetAuth::OauthOrBearer => "oauth api key token bearer",
        McpPresetAuth::Bearer => "api key token bearer",
        McpPresetAuth::None => "public no auth",
    };
    let host_url = preset
        .url
        .strip_prefix("https://")
        .or_else(|| preset.url.strip_prefix("http://"))
        .unwrap_or(preset.url);
    let hay = format!(
        "{} {} {} {} {} {} {} {}",
        preset.id,
        preset.label,
        preset.description,
        preset.category.label(),
        preset.keywords,
        auth_terms,
        preset.token_label.unwrap_or(""),
        host_url
    )
    .to_ascii_lowercase();
    words.iter().all(|w| hay.contains(w.as_str()))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct McpServerConfig {
    pub name: String,
    pub command: Option<String>,
    pub args: Vec<String>,
    pub env: BTreeMap<String, String>,
    pub cwd: Option<String>,
    pub url: Option<String>,
    pub headers: BTreeMap<String, String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum McpTransportKind {
    Stdio,
    Http,
    Invalid,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum McpAuthPosture {
    Oauth,
    Header,
    Env,
    None,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct McpInventoryEntry {
    pub name: String,
    pub disabled: bool,
    pub transport: McpTransportKind,
    pub auth: McpAuthPosture,
    pub has_oauth: bool,
    pub has_header_auth: bool,
    pub target: String,
    pub url: Option<String>,
    pub problem: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum McpConfigEdit {
    AddHttp {
        name: String,
        url: String,
        headers: BTreeMap<String, String>,
    },
    AddStdio {
        name: String,
        command: String,
        args: Vec<String>,
        env: BTreeMap<String, String>,
        cwd: Option<String>,
    },
    SetBearerToken {
        name: String,
        token: Option<String>,
    },
    Remove {
        name: String,
    },
    Disable {
        name: String,
    },
    Enable {
        name: String,
    },
}

fn parse_string_map(raw: Option<&Value>, max_keys: usize) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    let Some(obj) = raw.and_then(Value::as_object) else {
        return out;
    };
    for (k, v) in obj {
        if k.is_empty() || k.len() > 128 {
            continue;
        }
        let Some(s) = v.as_str() else {
            continue;
        };
        if s.len() > 4096 {
            continue;
        }
        out.insert(k.clone(), s.to_string());
        if out.len() >= max_keys {
            break;
        }
    }
    out
}

/// Validates and normalizes a raw Bearer token into an `Authorization` header value.
pub fn format_bearer_header_value(raw: &str) -> Result<String, String> {
    if raw.contains(['\r', '\n', '\0']) {
        return Err("token must not contain newlines or control characters".to_string());
    }
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("bearer") {
        return Err("token cannot be empty".to_string());
    }
    let tok = if trimmed
        .as_bytes()
        .get(..7)
        .is_some_and(|head| head.eq_ignore_ascii_case(b"bearer "))
    {
        trimmed[7..].trim()
    } else {
        trimmed
    };
    if tok.is_empty() {
        return Err("token cannot be empty".to_string());
    }
    let value = format!("Bearer {tok}");
    if value.len() > 4096 {
        return Err("token exceeds 4096-byte limit".to_string());
    }
    Ok(value)
}

fn validate_explicit_headers(
    headers: &BTreeMap<String, String>,
) -> Result<BTreeMap<String, String>, String> {
    let mut out = BTreeMap::new();
    if headers.len() > 32 {
        return Err("at most 32 headers are allowed".to_string());
    }
    for (k, v) in headers {
        if k.is_empty() || k.len() > 128 {
            return Err(format!("invalid header name '{k}'"));
        }
        let lower = k.to_ascii_lowercase();
        if HEADER_SKIP.contains(&lower.as_str()) {
            return Err(format!("header '{k}' is reserved and cannot be set"));
        }
        if k.contains(['\0', '\n', '\r']) || v.contains(['\0', '\n', '\r']) {
            return Err(format!(
                "header '{k}' must not contain newlines or control characters"
            ));
        }
        if v.len() > 4096 {
            return Err(format!("header '{k}' exceeds 4096-byte limit"));
        }
        out.insert(k.clone(), v.clone());
    }
    Ok(out)
}

pub fn parse_header_map(raw: Option<&Value>) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    for (k, v) in parse_string_map(raw, 32) {
        let lower = k.to_ascii_lowercase();
        if HEADER_SKIP.contains(&lower.as_str())
            || k.contains(['\0', '\n', '\r'])
            || v.contains(['\0', '\n', '\r'])
        {
            continue;
        }
        out.insert(k, v);
    }
    out
}

pub fn allow_loopback_mcp() -> bool {
    std::env::var("SELT_TEST_ALLOW_LOOPBACK_MCP").is_ok_and(|v| v == "1")
        || std::env::var("SELT_CORE_TEST").is_ok_and(|v| v == "1")
}

pub fn mcp_http_url_error(url: &str, allow_loopback: bool) -> Option<String> {
    if url.is_empty() || url.len() > 2048 {
        return Some("error: invalid URL".to_string());
    }
    outbound_url_error(url, allow_loopback)
}

enum ParsedRow {
    Disabled,
    Skip,
    Ok(McpServerConfig),
}

fn parse_one_server(name: &str, rec: &Value, allow_loopback: bool) -> ParsedRow {
    if name.is_empty() || name.len() > 64 {
        return ParsedRow::Skip;
    }
    let Some(obj) = rec.as_object() else {
        return ParsedRow::Skip;
    };
    if obj.get("disabled").and_then(Value::as_bool) == Some(true) {
        return ParsedRow::Disabled;
    }
    let mut args = Vec::new();
    if let Some(arr) = obj.get("args").and_then(Value::as_array) {
        for item in arr {
            let Some(s) = item.as_str() else {
                continue;
            };
            if s.len() > 4096 || s.contains('\0') {
                continue;
            }
            args.push(s.to_string());
            if args.len() >= 32 {
                break;
            }
        }
    }
    let env = parse_string_map(obj.get("env"), 32);
    let cwd = obj
        .get("cwd")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty() && s.len() <= 1024 && !s.contains('\0'))
        .map(ToString::to_string);
    let url = obj
        .get("url")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("");
    let http_type = obj
        .get("type")
        .and_then(Value::as_str)
        .is_some_and(|t| t == "http" || t == "sse");
    if !url.is_empty() || http_type {
        if url.is_empty() || mcp_http_url_error(url, allow_loopback).is_some() {
            return ParsedRow::Skip;
        }
        return ParsedRow::Ok(McpServerConfig {
            name: name.to_string(),
            command: None,
            args,
            env,
            cwd,
            url: Some(url.to_string()),
            headers: parse_header_map(obj.get("headers")),
        });
    }
    let Some(cmd) = obj
        .get("command")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty() && s.len() <= 512 && !s.contains(['\0', '\n']))
    else {
        return ParsedRow::Skip;
    };
    ParsedRow::Ok(McpServerConfig {
        name: name.to_string(),
        command: Some(cmd.to_string()),
        args,
        env,
        cwd,
        url: None,
        headers: BTreeMap::new(),
    })
}

pub fn parse_mcp_config(raw: &Value, allow_loopback: bool) -> Vec<McpServerConfig> {
    let Some(servers) = raw.get("mcpServers").and_then(Value::as_object) else {
        return Vec::new();
    };
    let mut by_name = BTreeMap::new();
    for (name, rec) in servers {
        match parse_one_server(name, rec, allow_loopback) {
            ParsedRow::Disabled => {
                by_name.remove(name);
            }
            ParsedRow::Skip => {}
            ParsedRow::Ok(cfg) => {
                by_name.insert(name.clone(), cfg);
            }
        }
    }
    by_name.into_values().take(MAX_MCP_SERVERS).collect()
}

pub fn user_mcp_path(home: &Path) -> PathBuf {
    home.join(".selt").join("agent").join("mcp.json")
}

pub fn load_mcp_configs(user_file: &Path, allow_loopback: bool) -> Vec<McpServerConfig> {
    let Ok(meta) = fs::metadata(user_file) else {
        return Vec::new();
    };
    if !meta.is_file() || meta.len() == 0 || meta.len() > MAX_MCP_JSON_BYTES as u64 {
        return Vec::new();
    }
    let Ok(raw) = fs::read_to_string(user_file) else {
        return Vec::new();
    };
    let Ok(val) = serde_json::from_str::<Value>(&raw) else {
        return Vec::new();
    };
    parse_mcp_config(&val, allow_loopback)
}

fn lexically_clean(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other),
        }
    }
    out
}

pub fn jail_mcp_cwd(project_root: &Path, requested: Option<&str>) -> Option<PathBuf> {
    let root = fs::canonicalize(project_root).unwrap_or_else(|_| lexically_clean(project_root));
    let Some(req) = requested else {
        return Some(root);
    };
    let req_path = Path::new(req);
    let candidate = if req_path.is_absolute() {
        req_path.to_path_buf()
    } else {
        root.join(req_path)
    };
    let resolved = fs::canonicalize(&candidate).unwrap_or_else(|_| lexically_clean(&candidate));
    resolved.starts_with(&root).then_some(resolved)
}

pub fn canonical_mcp_resource_url(raw_url: &str, allow_loopback: bool) -> Option<String> {
    let trimmed = raw_url.trim();
    if trimmed.is_empty() || mcp_http_url_error(trimmed, allow_loopback).is_some() {
        return None;
    }
    let parsed = Url::parse(trimmed).ok()?;
    let origin = parsed.origin().ascii_serialization();
    let path = if parsed.path().len() > 1 {
        parsed.path().trim_end_matches('/')
    } else {
        ""
    };
    Some(format!("{origin}{path}"))
}

fn public_http_target(url: &str) -> String {
    Url::parse(url)
        .ok()
        .and_then(|u| u.host_str().map(ToString::to_string))
        .unwrap_or_else(|| "http".to_string())
}

fn auth_posture(obj: &Map<String, Value>) -> McpAuthPosture {
    if let Some(headers) = obj.get("headers").and_then(Value::as_object)
        && headers.iter().any(|(k, v)| {
            k.eq_ignore_ascii_case("authorization") && v.as_str().is_some_and(|s| !s.is_empty())
        })
    {
        return McpAuthPosture::Header;
    }
    if obj
        .get("env")
        .and_then(Value::as_object)
        .is_some_and(|e| !e.is_empty())
    {
        return McpAuthPosture::Env;
    }
    McpAuthPosture::None
}

pub fn inspect_mcp_config(
    raw: &Value,
    oauth_urls: &BTreeSet<String>,
    allow_loopback: bool,
) -> Vec<McpInventoryEntry> {
    let Some(servers) = raw.get("mcpServers").and_then(Value::as_object) else {
        return Vec::new();
    };
    let mut rows = Vec::new();
    for (name, rec) in servers {
        let Some(obj) = rec.as_object() else {
            rows.push(McpInventoryEntry {
                name: name.clone(),
                disabled: false,
                transport: McpTransportKind::Invalid,
                auth: McpAuthPosture::None,
                has_oauth: false,
                has_header_auth: false,
                target: String::new(),
                url: None,
                problem: Some("server entry is not an object".to_string()),
            });
            continue;
        };
        let disabled = obj.get("disabled").and_then(Value::as_bool) == Some(true);
        let url = obj
            .get("url")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("");
        let http_type = obj
            .get("type")
            .and_then(Value::as_str)
            .is_some_and(|t| t == "http" || t == "sse");
        let base_auth = auth_posture(obj);
        if !url.is_empty() || http_type {
            let err = if url.is_empty() {
                Some("missing HTTP URL".to_string())
            } else {
                mcp_http_url_error(url, allow_loopback)
            };
            let canonical = canonical_mcp_resource_url(url, allow_loopback);
            let has_oauth = canonical.as_deref().is_some_and(|c| oauth_urls.contains(c));
            let has_header_auth = base_auth == McpAuthPosture::Header;
            // Match `McpHttpConn` runtime precedence: explicit Authorization header overrides OAuth.
            let auth = if has_header_auth {
                McpAuthPosture::Header
            } else if has_oauth {
                McpAuthPosture::Oauth
            } else {
                base_auth
            };
            rows.push(McpInventoryEntry {
                name: name.clone(),
                disabled,
                transport: if err.is_some() {
                    McpTransportKind::Invalid
                } else {
                    McpTransportKind::Http
                },
                auth,
                has_oauth,
                has_header_auth,
                target: public_http_target(url),
                url: canonical,
                problem: err,
            });
            continue;
        }
        let cmd = obj
            .get("command")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("");
        if cmd.is_empty() || cmd.len() > 512 || cmd.contains(['\0', '\n']) {
            rows.push(McpInventoryEntry {
                name: name.clone(),
                disabled,
                transport: McpTransportKind::Invalid,
                auth: base_auth,
                has_oauth: false,
                has_header_auth: base_auth == McpAuthPosture::Header,
                target: String::new(),
                url: None,
                problem: Some("missing command or url".to_string()),
            });
        } else {
            rows.push(McpInventoryEntry {
                name: name.clone(),
                disabled,
                transport: McpTransportKind::Stdio,
                auth: base_auth,
                has_oauth: false,
                has_header_auth: base_auth == McpAuthPosture::Header,
                target: cmd.to_string(),
                url: None,
                problem: None,
            });
        }
    }
    rows
}

fn server_name_error(name: &str) -> Option<&'static str> {
    if name.is_empty() || name.len() > 64 || name.chars().any(|c| c.is_whitespace() || c == '\0') {
        Some("server name must be 1-64 characters without whitespace")
    } else {
        None
    }
}

fn enabled_server_count(servers: &Map<String, Value>) -> usize {
    servers
        .values()
        .filter(|v| {
            v.as_object()
                .is_some_and(|o| o.get("disabled").and_then(Value::as_bool) != Some(true))
        })
        .count()
}

pub fn apply_mcp_config_edit(
    raw: &Value,
    edit: &McpConfigEdit,
    allow_loopback: bool,
) -> Result<Value, String> {
    let mut root = match raw.as_object() {
        Some(o) => o.clone(),
        None => Map::new(),
    };
    let mut servers = root
        .get("mcpServers")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();

    match edit {
        McpConfigEdit::Remove { name } => {
            if let Some(e) = server_name_error(name) {
                return Err(e.to_string());
            }
            if servers.remove(name).is_none() {
                return Err(format!("no MCP server {name}"));
            }
        }
        McpConfigEdit::Disable { name } => {
            if let Some(e) = server_name_error(name) {
                return Err(e.to_string());
            }
            let Some(mut obj) = servers.get(name).and_then(Value::as_object).cloned() else {
                return Err(format!("no MCP server {name}"));
            };
            obj.insert("disabled".into(), Value::Bool(true));
            servers.insert(name.clone(), Value::Object(obj));
        }
        McpConfigEdit::Enable { name } => {
            if let Some(e) = server_name_error(name) {
                return Err(e.to_string());
            }
            let Some(mut obj) = servers.get(name).and_then(Value::as_object).cloned() else {
                return Err(format!("no MCP server {name}"));
            };
            let was_disabled = obj.remove("disabled").and_then(|v| v.as_bool()) == Some(true);
            if was_disabled && enabled_server_count(&servers) >= MAX_MCP_SERVERS {
                return Err(format!(
                    "at most {MAX_MCP_SERVERS} MCP servers can be enabled"
                ));
            }
            servers.insert(name.clone(), Value::Object(obj));
        }
        McpConfigEdit::SetBearerToken { name, token } => {
            if let Some(e) = server_name_error(name) {
                return Err(e.to_string());
            }
            let Some(mut obj) = servers.get(name).and_then(Value::as_object).cloned() else {
                return Err(format!("no MCP server {name}"));
            };
            let is_http = obj
                .get("url")
                .and_then(Value::as_str)
                .is_some_and(|s| !s.is_empty())
                || matches!(
                    obj.get("type").and_then(Value::as_str),
                    Some("http" | "sse")
                );
            if !is_http {
                return Err(format!("{name} is not an HTTP MCP server"));
            }
            let mut merged = parse_header_map(obj.get("headers"));
            merged.retain(|k, _| !k.eq_ignore_ascii_case("authorization"));
            if let Some(raw_tok) = token {
                let header_val = format_bearer_header_value(raw_tok)?;
                merged.insert("Authorization".into(), header_val);
            }
            if merged.is_empty() {
                obj.remove("headers");
            } else {
                obj.insert("headers".into(), json!(merged));
            }
            servers.insert(name.clone(), Value::Object(obj));
        }
        McpConfigEdit::AddHttp { name, url, headers } => {
            if let Some(e) = server_name_error(name) {
                return Err(e.to_string());
            }
            if servers.get(name).is_some_and(Value::is_object) {
                return Err(format!("{name} already exists; remove it first"));
            }
            if enabled_server_count(&servers) >= MAX_MCP_SERVERS {
                return Err(format!(
                    "at most {MAX_MCP_SERVERS} MCP servers can be enabled"
                ));
            }
            if let Some(err) = mcp_http_url_error(url, allow_loopback) {
                return Err(err);
            }
            let filtered = validate_explicit_headers(headers)?;
            let mut obj = Map::new();
            obj.insert("type".into(), Value::String("http".into()));
            obj.insert("url".into(), Value::String(url.clone()));
            if !filtered.is_empty() {
                obj.insert("headers".into(), json!(filtered));
            }
            servers.insert(name.clone(), Value::Object(obj));
        }
        McpConfigEdit::AddStdio {
            name,
            command,
            args,
            env,
            cwd,
        } => {
            if let Some(e) = server_name_error(name) {
                return Err(e.to_string());
            }
            if servers.get(name).is_some_and(Value::is_object) {
                return Err(format!("{name} already exists; remove it first"));
            }
            if enabled_server_count(&servers) >= MAX_MCP_SERVERS {
                return Err(format!(
                    "at most {MAX_MCP_SERVERS} MCP servers can be enabled"
                ));
            }
            if command.is_empty() || command.len() > 512 || command.contains(['\0', '\n']) {
                return Err("invalid MCP command".to_string());
            }
            if args.len() > 32 || args.iter().any(|a| a.len() > 4096 || a.contains('\0')) {
                return Err("invalid MCP arguments".to_string());
            }
            let mut obj = Map::new();
            obj.insert("command".into(), Value::String(command.clone()));
            obj.insert("args".into(), json!(args));
            if !env.is_empty() {
                obj.insert("env".into(), json!(parse_string_map(Some(&json!(env)), 32)));
            }
            if let Some(c) = cwd.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                if c.len() > 1024 || c.contains('\0') {
                    return Err("invalid MCP cwd".to_string());
                }
                obj.insert("cwd".into(), Value::String(c.to_string()));
            }
            servers.insert(name.clone(), Value::Object(obj));
        }
    }

    root.insert("mcpServers".into(), Value::Object(servers));
    Ok(Value::Object(root))
}

pub fn read_mcp_config_file(path: &Path) -> Result<(Value, bool), String> {
    let meta = match fs::metadata(path) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Ok((json!({ "mcpServers": {} }), true));
        }
        Err(_) => return Err("cannot read MCP config".to_string()),
    };
    if !meta.is_file() {
        return Err("MCP config is not a file".to_string());
    }
    if meta.len() > MAX_MCP_JSON_BYTES as u64 {
        return Err("MCP config exceeds its size cap".to_string());
    }
    if meta.len() == 0 {
        return Ok((json!({ "mcpServers": {} }), false));
    }
    let raw = fs::read_to_string(path).map_err(|_| "cannot read MCP config".to_string())?;
    let val = serde_json::from_str::<Value>(&raw)
        .map_err(|_| "MCP config is not valid JSON".to_string())?;
    Ok((val, false))
}

pub fn write_mcp_config_file(path: &Path, value: &Value) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|e| format!("failed to create MCP dir: {e}"))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let _ = fs::set_permissions(parent, fs::Permissions::from_mode(0o700));
        }
    }
    let mut encoded = serde_json::to_string_pretty(value)
        .map_err(|e| format!("failed to encode MCP config: {e}"))?;
    encoded.push('\n');
    durable_atomic_write(path, encoded.as_bytes())
        .map_err(|e| format!("failed to write MCP config: {e}"))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o600));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn format_bearer_header_value_handles_multibyte_utf8_across_byte_7() {
        assert_eq!(
            format_bearer_header_value("BeArEr tok123").unwrap(),
            "Bearer tok123"
        );
        assert_eq!(
            format_bearer_header_value("───token").unwrap(),
            "Bearer ───token"
        );
        assert_eq!(
            format_bearer_header_value("abc───xyz").unwrap(),
            "Bearer abc───xyz"
        );
    }
}
