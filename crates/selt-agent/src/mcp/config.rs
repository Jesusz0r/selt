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
    pub description: &'static str,
    pub url: &'static str,
    pub auth: McpPresetAuth,
    pub token_label: Option<&'static str>,
}

pub const MCP_CATALOG: &[McpPreset] = &[
    McpPreset {
        id: "railway",
        label: "Railway",
        description: "Deployments, services, variables, and logs on Railway",
        url: "https://mcp.railway.com",
        auth: McpPresetAuth::OauthOrBearer,
        token_label: Some("API Token"),
    },
    McpPreset {
        id: "vercel",
        label: "Vercel",
        description: "Projects, deployments, domains, and logs on Vercel",
        url: "https://mcp.vercel.com",
        auth: McpPresetAuth::Oauth,
        token_label: None,
    },
    McpPreset {
        id: "cloudflare",
        label: "Cloudflare",
        description: "Workers, R2, D1, KV, DNS, and Cloudflare APIs",
        url: "https://mcp.cloudflare.com/mcp",
        auth: McpPresetAuth::OauthOrBearer,
        token_label: Some("API Token"),
    },
    McpPreset {
        id: "stripe",
        label: "Stripe",
        description: "Payments, customers, subscriptions, and Stripe docs",
        url: "https://mcp.stripe.com",
        auth: McpPresetAuth::OauthOrBearer,
        token_label: Some("Restricted / Agent API Key"),
    },
    McpPreset {
        id: "github",
        label: "GitHub",
        description: "Repositories, issues, pull requests, and actions on GitHub",
        url: "https://api.githubcopilot.com/mcp/",
        auth: McpPresetAuth::Bearer,
        token_label: Some("Personal Access Token"),
    },
    McpPreset {
        id: "supabase",
        label: "Supabase",
        description: "Database, auth, migrations, and projects on Supabase",
        url: "https://mcp.supabase.com/mcp",
        auth: McpPresetAuth::OauthOrBearer,
        token_label: Some("Personal Access Token"),
    },
];

pub fn find_mcp_preset(id: &str) -> Option<&'static McpPreset> {
    let norm = id.trim().to_ascii_lowercase();
    if norm.is_empty() {
        return None;
    }
    MCP_CATALOG.iter().find(|p| p.id == norm)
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
    SetHeaders {
        name: String,
        headers: BTreeMap<String, String>,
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
            let auth = if canonical.as_deref().is_some_and(|c| oauth_urls.contains(c)) {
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
        McpConfigEdit::SetHeaders { name, headers } => {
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
            let filtered = parse_header_map(Some(&json!(headers)));
            if filtered.is_empty() {
                obj.remove("headers");
            } else {
                obj.insert("headers".into(), json!(filtered));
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
            let filtered = parse_header_map(Some(&json!(headers)));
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
        .map_err(|e| format!("failed to write MCP config: {e}"))
}
