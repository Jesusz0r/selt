//! MCP OAuth 2.1 `mcp-auth.json` (`0o600`) token store and `WWW-Authenticate` parser
//! (`v0.1.80:agent-core/mcp/oauth.ts`).

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::Path;
use std::sync::{Mutex, OnceLock};

use selt_shared::durable_write::durable_atomic_write;
use serde::{Deserialize, Serialize};
use url::Url;

use crate::mcp::config::{
    MAX_MCP_JSON_BYTES, allow_loopback_mcp, canonical_mcp_resource_url, mcp_http_url_error,
};
use crate::tools::net::resolved_host_error;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct McpOAuthTokenRecord {
    pub server_url: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resource: Option<String>,
    pub authorization_server: String,
    pub token_endpoint: String,
    pub client_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_secret: Option<String>,
    pub access_token: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub refresh_token: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_at_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scope: Option<String>,
}

fn store_lock() -> &'static Mutex<()> {
    static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| Mutex::new(()))
}

pub(super) fn url_allowed(raw: &str, allow_loopback: bool) -> bool {
    if mcp_http_url_error(raw, allow_loopback).is_some() {
        return false;
    }
    let Ok(parsed) = Url::parse(raw.trim()) else {
        return false;
    };
    let (Some(host), Some(port)) = (parsed.host_str(), parsed.port_or_known_default()) else {
        return false;
    };
    resolved_host_error(host, port, allow_loopback).is_none()
}

fn validate_record(
    key: &str,
    rec: &McpOAuthTokenRecord,
    allow_loopback: bool,
) -> Option<(String, McpOAuthTokenRecord)> {
    let server_url = canonical_mcp_resource_url(&rec.server_url, allow_loopback)
        .or_else(|| canonical_mcp_resource_url(key, allow_loopback))?;
    if server_url != key {
        return None;
    }
    if rec.authorization_server.trim().is_empty()
        || rec.token_endpoint.trim().is_empty()
        || rec.client_id.is_empty()
        || rec.access_token.is_empty()
    {
        return None;
    }
    if mcp_http_url_error(&rec.authorization_server, allow_loopback).is_some()
        || mcp_http_url_error(&rec.token_endpoint, allow_loopback).is_some()
    {
        return None;
    }
    let resource = rec
        .resource
        .as_deref()
        .map(str::trim)
        .filter(|r| !r.is_empty() && mcp_http_url_error(r, allow_loopback).is_none())
        .map(ToString::to_string);
    Some((
        server_url.clone(),
        McpOAuthTokenRecord {
            server_url,
            resource,
            authorization_server: rec.authorization_server.trim().to_string(),
            token_endpoint: rec.token_endpoint.trim().to_string(),
            client_id: rec.client_id.clone(),
            client_secret: rec.client_secret.clone().filter(|s| !s.is_empty()),
            access_token: rec.access_token.clone(),
            refresh_token: rec.refresh_token.clone().filter(|s| !s.is_empty()),
            expires_at_ms: rec.expires_at_ms.filter(|&ms| ms > 0),
            scope: rec
                .scope
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToString::to_string),
        },
    ))
}

pub(super) fn read_mcp_auth_store_inner(
    path: &Path,
    allow_loopback: bool,
) -> BTreeMap<String, McpOAuthTokenRecord> {
    let Ok(meta) = fs::metadata(path) else {
        return BTreeMap::new();
    };
    if !meta.is_file() || meta.len() == 0 || meta.len() > MAX_MCP_JSON_BYTES as u64 {
        return BTreeMap::new();
    }
    let Ok(raw) = fs::read_to_string(path) else {
        return BTreeMap::new();
    };
    let Ok(parsed) = serde_json::from_str::<BTreeMap<String, McpOAuthTokenRecord>>(&raw) else {
        return BTreeMap::new();
    };
    parsed
        .into_iter()
        .filter_map(|(k, v)| validate_record(&k, &v, allow_loopback))
        .collect()
}

pub fn read_mcp_auth_store(path: &Path) -> BTreeMap<String, McpOAuthTokenRecord> {
    read_mcp_auth_store_with_loopback(path, allow_loopback_mcp())
}

pub fn read_mcp_auth_store_with_loopback(
    path: &Path,
    allow_loopback: bool,
) -> BTreeMap<String, McpOAuthTokenRecord> {
    read_mcp_auth_store_inner(path, allow_loopback)
}

pub fn write_mcp_auth_store(
    path: &Path,
    store: &BTreeMap<String, McpOAuthTokenRecord>,
) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|e| format!("failed to create MCP auth dir: {e}"))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let _ = fs::set_permissions(parent, fs::Permissions::from_mode(0o700));
        }
    }
    let mut encoded = serde_json::to_string_pretty(store)
        .map_err(|e| format!("failed to encode MCP auth store: {e}"))?;
    encoded.push('\n');
    durable_atomic_write(path, encoded.as_bytes())
        .map_err(|e| format!("failed to write MCP auth store: {e}"))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o600));
    }
    Ok(())
}

pub(super) fn update_mcp_auth_store<F>(
    path: &Path,
    allow_loopback: bool,
    mutate: F,
) -> Result<bool, String>
where
    F: FnOnce(&mut BTreeMap<String, McpOAuthTokenRecord>) -> bool,
{
    let _guard = store_lock()
        .lock()
        .map_err(|_| "store lock poisoned".to_string())?;
    let mut store = read_mcp_auth_store_inner(path, allow_loopback);
    let changed = mutate(&mut store);
    if changed {
        write_mcp_auth_store(path, &store)?;
    }
    Ok(changed)
}

/// Canonical server URLs currently holding a stored OAuth token. No secrets returned.
pub fn mcp_oauth_resource_urls(path: &Path) -> BTreeSet<String> {
    mcp_oauth_resource_urls_with_loopback(path, allow_loopback_mcp())
}

pub fn mcp_oauth_resource_urls_with_loopback(
    path: &Path,
    allow_loopback: bool,
) -> BTreeSet<String> {
    read_mcp_auth_store_inner(path, allow_loopback)
        .into_keys()
        .collect()
}

pub fn remove_mcp_oauth_token(path: &Path, server_url: &str) -> Result<bool, String> {
    remove_mcp_oauth_token_with_loopback(path, server_url, allow_loopback_mcp())
}

pub fn remove_mcp_oauth_token_with_loopback(
    path: &Path,
    server_url: &str,
    allow_loopback: bool,
) -> Result<bool, String> {
    let Some(key) = canonical_mcp_resource_url(server_url, allow_loopback) else {
        return Ok(false);
    };
    update_mcp_auth_store(path, allow_loopback, |store| store.remove(&key).is_some())
}

pub fn parse_www_authenticate(header: &str) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    let trimmed = header.trim();
    let rest = trimmed
        .strip_prefix("Bearer ")
        .or_else(|| trimmed.strip_prefix("bearer "))
        .unwrap_or(trimmed);
    let chars: Vec<char> = rest.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        while i < chars.len() && (chars[i].is_whitespace() || chars[i] == ',') {
            i += 1;
        }
        let key_start = i;
        while i < chars.len() && chars[i] != '=' && !chars[i].is_whitespace() && chars[i] != ',' {
            i += 1;
        }
        let key: String = chars[key_start..i].iter().collect();
        while i < chars.len() && chars[i].is_whitespace() {
            i += 1;
        }
        if i >= chars.len() || chars[i] != '=' {
            while i < chars.len() && chars[i] != ',' {
                i += 1;
            }
            continue;
        }
        i += 1;
        while i < chars.len() && chars[i].is_whitespace() {
            i += 1;
        }
        let mut val = String::new();
        if i < chars.len() && chars[i] == '"' {
            i += 1;
            while i < chars.len() && chars[i] != '"' {
                if chars[i] == '\\' && i + 1 < chars.len() {
                    i += 1;
                }
                val.push(chars[i]);
                i += 1;
            }
            if i < chars.len() && chars[i] == '"' {
                i += 1;
            }
        } else {
            while i < chars.len() && chars[i] != ',' && !chars[i].is_whitespace() {
                val.push(chars[i]);
                i += 1;
            }
        }
        let k_low = key.trim().to_ascii_lowercase();
        let v_trim = val.trim().to_string();
        if !k_low.is_empty() && !v_trim.is_empty() {
            out.insert(k_low, v_trim);
        }
    }
    out
}
