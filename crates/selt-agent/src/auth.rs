//! Credential store and resolution compatible with `v0.1.80` `~/.selt/agent/auth.json`.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use selt_shared::durable_write::durable_atomic_write;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::providers::{
    AUTH_PROVIDER_ORDER, HeaderOptions, ProviderId, encode_mistral_tenant, provider_definition,
    provider_headers,
};

pub const ANTHROPIC_SUBSCRIPTION_LOGIN_REMOVED: &str = "anthropic subscription login is not supported — run /login anthropic key or set ANTHROPIC_API_KEY";
pub const OAUTH_EXPIRE_MARGIN_MS: u64 = 300_000;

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
        #[serde(
            default,
            rename = "expires",
            alias = "expires_at",
            skip_serializing_if = "Option::is_none"
        )]
        expires_at: Option<u64>,
        #[serde(
            default,
            rename = "accountId",
            alias = "account_id",
            skip_serializing_if = "Option::is_none"
        )]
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
                let expires_at = obj
                    .get("expires")
                    .or_else(|| obj.get("expires_at"))
                    .and_then(Value::as_u64);
                let account_id = obj
                    .get("accountId")
                    .or_else(|| obj.get("account_id"))
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(ToString::to_string);
                let extra = extra_fields(
                    obj,
                    &[
                        "type",
                        "access",
                        "refresh",
                        "expires",
                        "expires_at",
                        "accountId",
                        "account_id",
                    ],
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
    pub account_id: Option<String>,
    pub expires_at: Option<u64>,
    pub base_url: String,
    pub headers: BTreeMap<String, String>,
}

/// Resolve the default host auth store path (`SELT_AUTH_PATH` or `~/.selt/agent/auth.json`).
pub fn default_auth_path() -> Option<PathBuf> {
    if let Ok(raw) = std::env::var("SELT_AUTH_PATH") {
        let trimmed = raw.trim();
        if !trimmed.is_empty() {
            return Some(PathBuf::from(trimmed));
        }
    }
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
                        None,
                        None,
                        &env_lookup,
                    ));
                }
                StoredCredential::Oauth {
                    access,
                    expires_at,
                    account_id,
                    extra,
                    ..
                } => {
                    if provider == ProviderId::Anthropic {
                        subscription_rejected = true;
                    } else {
                        let stored_api_url = extra
                            .get("apiUrl")
                            .and_then(Value::as_str)
                            .map(ToString::to_string);
                        let effective_account_id = account_id.or_else(|| {
                            if provider == ProviderId::Mistral {
                                let org = extra.get("organizationId").and_then(Value::as_str)?;
                                let ws = extra.get("workspaceId").and_then(Value::as_str);
                                encode_mistral_tenant(org, ws)
                            } else {
                                None
                            }
                        });
                        return Ok(build_resolved(
                            provider,
                            access,
                            CredentialSource::Oauth,
                            None,
                            effective_account_id,
                            expires_at,
                            stored_api_url,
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
                        None,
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

    /// Resolve credentials, refreshing an OAuth token proactively when expired (or when `force_refresh`
    /// is set after HTTP 401) under a cross-process lock file (`v0.1.80:auth/oauth.ts`).
    pub fn resolve_or_refresh_credential<F>(
        &self,
        provider: ProviderId,
        env_lookup: F,
        force_refresh: bool,
    ) -> Result<ResolvedAuth, String>
    where
        F: Fn(&str) -> Option<String>,
    {
        let resolved = self.resolve_credential(provider, &env_lookup)?;
        if resolved.source != CredentialSource::Oauth {
            return Ok(resolved);
        }
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0);
        let expired = resolved.expires_at.is_some_and(|exp| now >= exp);
        if !force_refresh && !expired {
            return Ok(resolved);
        }
        let _lock = AuthFileLock::acquire(&self.path);
        // Re-read after waiting/acquiring lock in case another process already refreshed it.
        let now_after_wait = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0);
        if let Ok(rechecked) = self.resolve_credential(provider, &env_lookup)
            && rechecked.source == CredentialSource::Oauth
        {
            let token_rotated = rechecked.token != resolved.token;
            let fresh = rechecked.expires_at.is_none_or(|exp| now_after_wait < exp);
            if fresh && (token_rotated || !force_refresh) {
                return Ok(rechecked);
            }
        }
        if _lock.is_none() {
            return Err("timed out waiting for OAuth refresh lock".to_string());
        }
        crate::oauth::refresh_oauth_token(&self.path, provider)?;
        self.resolve_credential(provider, &env_lookup)
    }

    pub fn first_authenticated_provider<F>(&self, env_lookup: F) -> Option<ProviderId>
    where
        F: Fn(&str) -> Option<String>,
    {
        // Stored credentials win globally over ambient env so a leftover env key never masks login.
        if let AuthReadResult::Ok(map) = self.read() {
            for id in AUTH_PROVIDER_ORDER {
                if let Some(entry) = map.get(id.as_str())
                    && let Some(cred) = StoredCredential::parse(entry)
                    && !(id == ProviderId::Anthropic
                        && matches!(cred, StoredCredential::Oauth { .. }))
                {
                    return Some(id);
                }
            }
        }
        for id in AUTH_PROVIDER_ORDER {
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

struct AuthFileLock {
    file: fs::File,
}

impl AuthFileLock {
    fn acquire(auth_path: &Path) -> Option<Self> {
        Self::acquire_with_timeout(auth_path, crate::oauth::AUTH_TIMEOUT * 2)
    }

    fn acquire_with_timeout(auth_path: &Path, timeout: std::time::Duration) -> Option<Self> {
        let lock_path = PathBuf::from(format!("{}.lock", auth_path.display()));
        if let Some(parent) = lock_path.parent() {
            let _ = fs::create_dir_all(parent);
            let _ = set_dir_private(parent);
        }
        let mut opts = fs::OpenOptions::new();
        opts.read(true).write(true).create(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt as _;
            opts.mode(0o600);
        }
        let file = opts.open(&lock_path).ok()?;
        let _ = set_file_private(&lock_path);
        let deadline = std::time::Instant::now() + timeout;
        loop {
            match file.try_lock() {
                Ok(()) => return Some(Self { file }),
                Err(fs::TryLockError::WouldBlock) => {
                    if std::time::Instant::now() >= deadline {
                        return None;
                    }
                    std::thread::sleep(std::time::Duration::from_millis(50));
                }
                Err(fs::TryLockError::Error(_)) => return None,
            }
        }
    }
}

impl Drop for AuthFileLock {
    fn drop(&mut self) {
        let _ = self.file.unlock();
    }
}

fn validated_copilot_api_url(raw: &str) -> Option<String> {
    let parsed = url::Url::parse(raw.trim()).ok()?;
    if parsed.scheme() != "https" || !parsed.username().is_empty() || parsed.password().is_some() {
        return None;
    }
    let host = parsed.host_str()?.to_ascii_lowercase();
    if host == "githubcopilot.com" || host.ends_with(".githubcopilot.com") {
        Some(raw.trim().trim_end_matches('/').to_string())
    } else {
        None
    }
}

#[allow(clippy::too_many_arguments)]
fn build_resolved<F>(
    provider: ProviderId,
    token: String,
    source: CredentialSource,
    env_name: Option<String>,
    account_id: Option<String>,
    expires_at: Option<u64>,
    stored_api_url: Option<String>,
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
        .or_else(|| {
            if provider == ProviderId::GithubCopilot {
                stored_api_url
                    .as_deref()
                    .and_then(validated_copilot_api_url)
            } else {
                None
            }
        })
        .unwrap_or_else(|| def.base_url.to_string());
    let opts = HeaderOptions {
        env_name: env_name.clone(),
        account_id: account_id.clone(),
        session_id: None,
        protocol: None,
        codex_turn_state: None,
    };
    let headers = provider_headers(provider, &token, &opts);
    ResolvedAuth {
        provider,
        token,
        source,
        env_name,
        account_id,
        expires_at,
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

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn resolve_or_refresh_rechecks_after_waiting_for_peer_lock_holder() {
        let dir = std::env::temp_dir().join(format!(
            "selt-auth-lock-test-{}-{}",
            std::process::id(),
            uuid::Uuid::new_v4()
        ));
        fs::create_dir_all(&dir).unwrap();
        let auth_path = dir.join("auth.json");
        let lock_path = PathBuf::from(format!("{}.lock", auth_path.display()));
        let store = AuthStore::new(&auth_path);

        // Seed an expired OAuth credential.
        store
            .modify_provider(ProviderId::Xai, false, |_| {
                Some(StoredCredential::Oauth {
                    access: "old-token".into(),
                    refresh: "ref-1".into(),
                    expires_at: Some(1),
                    account_id: None,
                    extra: BTreeMap::new(),
                })
            })
            .unwrap();

        // Simulate a peer holding the OS advisory lock, refreshing the token, then releasing it.
        let peer_lock = AuthFileLock::acquire(&auth_path).unwrap();

        let peer_store = store.clone();
        let peer = std::thread::spawn(move || {
            let _held = peer_lock;
            std::thread::sleep(std::time::Duration::from_millis(120));
            let future_ms = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_millis() as u64
                + 3_600_000;
            peer_store
                .modify_provider(ProviderId::Xai, false, |_| {
                    Some(StoredCredential::Oauth {
                        access: "peer-refreshed-token".into(),
                        refresh: "ref-2".into(),
                        expires_at: Some(future_ms),
                        account_id: None,
                        extra: BTreeMap::from([("note".into(), json!("rotated-by-peer"))]),
                    })
                })
                .unwrap();
        });

        // Even with force_refresh = true, seeing the rotated fresh token after lock acquisition
        // returns it directly without attempting a duplicate network refresh.
        let resolved = store
            .resolve_or_refresh_credential(ProviderId::Xai, |_| None, true)
            .unwrap();
        peer.join().unwrap();
        assert_eq!(resolved.token, "peer-refreshed-token");
        // Persistent lockfile is kept intact (not unlinked on Drop) to avoid inode TOCTOU races.
        assert!(lock_path.exists());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn auth_file_lock_enforces_mutual_exclusion_and_persists_private_lockfile() {
        let dir = std::env::temp_dir().join(format!(
            "selt-auth-flock-test-{}-{}",
            std::process::id(),
            uuid::Uuid::new_v4()
        ));
        fs::create_dir_all(&dir).unwrap();
        let auth_path = dir.join("auth.json");
        let lock_path = PathBuf::from(format!("{}.lock", auth_path.display()));

        let first = AuthFileLock::acquire(&auth_path).expect("first lock should succeed");
        let contended =
            AuthFileLock::acquire_with_timeout(&auth_path, std::time::Duration::from_millis(80));
        assert!(
            contended.is_none(),
            "second acquisition must block/timeout while first lock is held"
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let mode = fs::metadata(&lock_path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }

        drop(first);
        assert!(
            lock_path.exists(),
            "lockfile must remain on disk after unlock to avoid unlink TOCTOU"
        );

        let second =
            AuthFileLock::acquire_with_timeout(&auth_path, std::time::Duration::from_millis(200));
        assert!(
            second.is_some(),
            "re-acquiring lock after release must succeed"
        );
        drop(second);
        let _ = fs::remove_dir_all(&dir);
    }
}
