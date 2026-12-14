//! Credential store and resolution compatible with `v0.1.80` `~/.selt/agent/auth.json`.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use selt_shared::durable_write::durable_atomic_write;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::providers::{
    HeaderOptions, ProviderId, SUPPORTED_PROVIDERS, provider_definition, provider_headers,
};

pub const ANTHROPIC_SUBSCRIPTION_LOGIN_REMOVED: &str = "anthropic subscription login is not supported — run /login anthropic key or set ANTHROPIC_API_KEY";

/// Stored credential shape matching `~/.selt/agent/auth.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type")]
pub enum StoredCredential {
    #[serde(rename = "api_key")]
    ApiKey {
        key: String,
        #[serde(flatten)]
        extra: BTreeMap<String, Value>,
    },
    #[serde(rename = "oauth")]
    Oauth {
        access: String,
        refresh: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        expires_at: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        account_id: Option<String>,
        #[serde(flatten)]
        extra: BTreeMap<String, Value>,
    },
}

impl StoredCredential {
    /// Parse a raw JSON value while preserving unknown extra fields.
    pub fn parse(value: &Value) -> Option<Self> {
        let obj = value.as_object()?;
        match obj.get("type").and_then(Value::as_str)? {
            "api_key" => {
                let key = obj.get("key")?.as_str()?.trim();
                if key.is_empty() {
                    return None;
                }
                let extra = extra_fields(obj, &["type", "key"]);
                Some(Self::ApiKey {
                    key: key.to_string(),
                    extra,
                })
            }
            "oauth" => {
                let access = obj.get("access")?.as_str()?.trim();
                let refresh = obj.get("refresh")?.as_str()?.trim();
                if access.is_empty() || refresh.is_empty() {
                    return None;
                }
                let expires_at = obj.get("expires_at").and_then(Value::as_u64);
                let account_id = obj
                    .get("account_id")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(ToString::to_string);
                let extra = extra_fields(
                    obj,
                    &["type", "access", "refresh", "expires_at", "account_id"],
                );
                Some(Self::Oauth {
                    access: access.to_string(),
                    refresh: refresh.to_string(),
                    expires_at,
                    account_id,
                    extra,
                })
            }
            _ => None,
        }
    }
}

fn extra_fields(obj: &Map<String, Value>, known: &[&str]) -> BTreeMap<String, Value> {
    obj.iter()
        .filter(|(k, _)| !known.contains(&k.as_str()))
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect()
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AuthReadResult {
    Missing,
    Ok(Map<String, Value>),
    Corrupt(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CredentialSource {
    Oauth,
    ApiKey,
    Env,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedAuth {
    pub provider: ProviderId,
    pub token: String,
    pub source: CredentialSource,
    pub env_name: Option<String>,
    pub base_url: String,
    pub headers: BTreeMap<String, String>,
}

/// Resolve the default host auth store path (`~/.selt/agent/auth.json`).
pub fn default_auth_path() -> Option<PathBuf> {
    let home = std::env::var_os("HOME")?;
    if home.is_empty() {
        return None;
    }
    Some(
        PathBuf::from(home)
            .join(".selt")
            .join("agent")
            .join("auth.json"),
    )
}

/// Credential store bound to an explicit file path (isolated in tests).
#[derive(Debug, Clone)]
pub struct AuthStore {
    path: PathBuf,
}

impl AuthStore {
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self { path: path.into() }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn read(&self) -> AuthReadResult {
        let raw = match fs::read_to_string(&self.path) {
            Ok(text) => text,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                return AuthReadResult::Missing;
            }
            Err(err) => return AuthReadResult::Corrupt(err.to_string()),
        };
        match serde_json::from_str::<Value>(&raw) {
            Ok(Value::Object(map)) => AuthReadResult::Ok(map),
            Ok(_) => AuthReadResult::Corrupt("auth.json root must be a JSON object".to_string()),
            Err(err) => AuthReadResult::Corrupt(err.to_string()),
        }
    }

    /// Update one provider entry atomically and enforce `0o600` permissions on Unix.
    pub fn modify_provider<F>(
        &self,
        provider: ProviderId,
        discard_corrupt: bool,
        updater: F,
    ) -> Result<bool, String>
    where
        F: FnOnce(Option<&Value>) -> Option<StoredCredential>,
    {
        let (mut map, discarded_corrupt) = match self.read() {
            AuthReadResult::Missing => (Map::new(), false),
            AuthReadResult::Ok(map) => (map, false),
            AuthReadResult::Corrupt(reason) => {
                if !discard_corrupt {
                    return Err(format!(
                        "auth.json is unreadable — refusing to write ({reason})"
                    ));
                }
                (Map::new(), true)
            }
        };

        let key = provider.as_str();
        let next = updater(map.get(key));
        match next {
            None => {
                map.remove(key);
            }
            Some(cred) => {
                let val = serde_json::to_value(cred)
                    .map_err(|e| format!("failed to serialize credential: {e}"))?;
                map.insert(key.to_string(), val);
            }
        }

        if let Some(parent) = self.path.parent() {
            fs::create_dir_all(parent).map_err(|e| format!("failed to create auth dir: {e}"))?;
            set_dir_private(parent)?;
        }

        let mut payload = serde_json::to_string_pretty(&Value::Object(map))
            .map_err(|e| format!("failed to encode auth.json: {e}"))?;
        payload.push('\n');
        durable_atomic_write(&self.path, payload.as_bytes())
            .map_err(|e| format!("failed to persist auth.json: {e}"))?;
        set_file_private(&self.path)?;
        Ok(discarded_corrupt)
    }

    /// Resolve active credential for `provider`: stored credentials override ambient env vars.
    pub fn resolve_credential<F>(
        &self,
        provider: ProviderId,
        env_lookup: F,
    ) -> Result<ResolvedAuth, String>
    where
        F: Fn(&str) -> Option<String>,
    {
        let def = provider_definition(provider);
        let stored_map = match self.read() {
            AuthReadResult::Ok(map) => Some(map),
            AuthReadResult::Missing | AuthReadResult::Corrupt(_) => None,
        };

        let mut subscription_rejected = false;
        if let Some(map) = &stored_map
            && let Some(raw_entry) = map.get(provider.as_str())
            && let Some(stored) = StoredCredential::parse(raw_entry)
        {
            match stored {
                StoredCredential::ApiKey { key, .. } => {
                    return Ok(build_resolved(
                        provider,
                        key,
                        CredentialSource::ApiKey,
                        None,
                        None,
                        &env_lookup,
                    ));
                }
                StoredCredential::Oauth {
                    access, account_id, ..
                } => {
                    if provider == ProviderId::Anthropic {
                        subscription_rejected = true;
                    } else {
                        return Ok(build_resolved(
                            provider,
                            access,
                            CredentialSource::Oauth,
                            None,
                            account_id,
                            &env_lookup,
                        ));
                    }
                }
            }
        }

        for env_key in def.env_keys {
            if let Some(val) = env_lookup(env_key) {
                let trimmed = val.trim();
                if !trimmed.is_empty() {
                    return Ok(build_resolved(
                        provider,
                        trimmed.to_string(),
                        CredentialSource::Env,
                        Some((*env_key).to_string()),
                        None,
                        &env_lookup,
                    ));
                }
            }
        }

        if subscription_rejected {
            return Err(ANTHROPIC_SUBSCRIPTION_LOGIN_REMOVED.to_string());
        }
        Err(format!(
            "no credentials configured for {}",
            provider.as_str()
        ))
    }

    pub fn first_authenticated_provider<F>(&self, env_lookup: F) -> Option<ProviderId>
    where
        F: Fn(&str) -> Option<String>,
    {
        // Stored credentials win globally over ambient env so a leftover env key never masks login.
        if let AuthReadResult::Ok(map) = self.read() {
            for id in SUPPORTED_PROVIDERS {
                if let Some(entry) = map.get(id.as_str())
                    && let Some(cred) = StoredCredential::parse(entry)
                    && !(id == ProviderId::Anthropic
                        && matches!(cred, StoredCredential::Oauth { .. }))
                {
                    return Some(id);
                }
            }
        }
        for id in SUPPORTED_PROVIDERS {
            let def = provider_definition(id);
            if def
                .env_keys
                .iter()
                .any(|k| env_lookup(k).map(|v| !v.trim().is_empty()).unwrap_or(false))
            {
                return Some(id);
            }
        }
        None
    }
}

fn build_resolved<F>(
    provider: ProviderId,
    token: String,
    source: CredentialSource,
    env_name: Option<String>,
    account_id: Option<String>,
    env_lookup: &F,
) -> ResolvedAuth
where
    F: Fn(&str) -> Option<String>,
{
    let def = provider_definition(provider);
    let base_url = def
        .base_env
        .and_then(env_lookup)
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| def.base_url.to_string());
    let opts = HeaderOptions {
        env_name: env_name.clone(),
        account_id,
        session_id: None,
        protocol: None,
    };
    let headers = provider_headers(provider, &token, &opts);
    ResolvedAuth {
        provider,
        token,
        source,
        env_name,
        base_url,
        headers,
    }
}

#[cfg(unix)]
fn set_dir_private(path: &Path) -> Result<(), String> {
    use std::os::unix::fs::PermissionsExt as _;
    fs::set_permissions(path, fs::Permissions::from_mode(0o700))
        .map_err(|e| format!("failed to chmod auth dir: {e}"))
}

#[cfg(not(unix))]
fn set_dir_private(_path: &Path) -> Result<(), String> {
    Ok(())
}

#[cfg(unix)]
fn set_file_private(path: &Path) -> Result<(), String> {
    use std::os::unix::fs::PermissionsExt as _;
    fs::set_permissions(path, fs::Permissions::from_mode(0o600))
        .map_err(|e| format!("failed to chmod auth.json: {e}"))
}

#[cfg(not(unix))]
fn set_file_private(_path: &Path) -> Result<(), String> {
    Ok(())
}
