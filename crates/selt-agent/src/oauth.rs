//! OAuth endpoints, PKCE generation, payload parsing, persistence, and token refresh.
//!
//! 1:1 port of `v0.1.80:agent-core/auth/{endpoints.ts, oauth.ts, oauth-payload.ts}`.

use std::collections::BTreeMap;
use std::io::Read as _;
use std::path::Path;
use std::time::Duration;

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use serde_json::Value;
use sha2::{Digest, Sha256};
use ureq::Agent;
use url::{Host, Url, form_urlencoded};
use uuid::Uuid;

use crate::auth::{
    ANTHROPIC_SUBSCRIPTION_LOGIN_REMOVED, AuthReadResult, AuthStore, StoredCredential,
};
use crate::providers::{
    ProviderId, encode_mistral_tenant, extract_codex_account_id, provider_definition,
};

pub const OPENAI_CODEX_CLIENT_ID: &str = "app_EMoamEEZ73f0CkXaXp7hrann";
pub const OPENAI_CODEX_AUTHORIZE: &str = "https://auth.openai.com/oauth/authorize";
pub const OPENAI_CODEX_TOKEN: &str = "https://auth.openai.com/oauth/token";
pub const OPENAI_CODEX_SCOPES: &str = "openid profile email offline_access";
pub const OPENAI_CODEX_REDIRECT_PORT: u16 = 1455;
pub const OPENAI_CODEX_REDIRECT_PATH: &str = "/auth/callback";

pub const XAI_CLIENT_ID: &str = "b1a00492-073a-47ea-816f-4c329264a828";
pub const XAI_SCOPE: &str = "openid profile email offline_access grok-cli:access api:access";
pub const XAI_DEVICE_URL: &str = "https://auth.x.ai/oauth2/device/code";
pub const XAI_TOKEN_URL: &str = "https://auth.x.ai/oauth2/token";
pub const XAI_DEVICE_GRANT: &str = "urn:ietf:params:oauth:grant-type:device_code";
pub const XAI_DEFAULT_INTERVAL_MS: u64 = 5_000;
pub const XAI_MIN_INTERVAL_MS: u64 = 1_000;
pub const XAI_SLOW_DOWN_MS: u64 = 5_000;
pub const XAI_DEFAULT_EXPIRES_MS: u64 = 5 * 60 * 1_000;
pub const XAI_POLL_MARGIN_MS: u64 = 3_000;

pub const OPENROUTER_AUTHORIZE: &str = "https://openrouter.ai/auth";
pub const OPENROUTER_TOKEN: &str = "https://openrouter.ai/api/v1/auth/keys";
pub const OPENROUTER_REDIRECT_PORT: u16 = 53693;

pub const GITHUB_COPILOT_CLIENT_ID: &str = "Iv1.b507a08c87ecfe98";
pub const GITHUB_DEVICE_URL: &str = "https://github.com/login/device/code";
pub const GITHUB_ACCESS_TOKEN_URL: &str = "https://github.com/login/oauth/access_token";
pub const GITHUB_COPILOT_TOKEN_URL: &str = "https://api.github.com/copilot_internal/v2/token";
pub const GITHUB_DEVICE_GRANT: &str = "urn:ietf:params:oauth:grant-type:device_code";
pub const COPILOT_USER_AGENT: &str = "GitHubCopilotChat/0.35.0";

pub const MISTRAL_CLIENT_ID: &str = "829da7e7-628f-4795-829a-8cca609c76d4";
pub const MISTRAL_AUDIENCE: &str = "https://api.mistral.ai";
pub const MISTRAL_AUTHORIZE: &str = "https://auth.mistral.ai/oauth2/auth";
pub const MISTRAL_DEVICE_URL: &str = "https://auth.mistral.ai/oauth2/device/auth";
pub const MISTRAL_TOKEN_URL: &str = "https://auth.mistral.ai/oauth2/token";
pub const MISTRAL_WORKSPACES_URL: &str = "https://api.mistral.ai/v1/users/me/workspaces";
pub const MISTRAL_SCOPES: &str = "openid offline_access email profile";
pub const MISTRAL_REDIRECT_PORT: u16 = 8766;
pub const MISTRAL_REDIRECT_PATH: &str = "/callback";
pub const MISTRAL_DEVICE_GRANT: &str = "urn:ietf:params:oauth:grant-type:device_code";

const AUTH_BODY_CAP_BYTES: usize = 256 * 1024;
pub(crate) const AUTH_TIMEOUT: Duration = Duration::from_secs(20);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PkcePair {
    pub verifier: String,
    pub challenge: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedOauthToken {
    pub access: String,
    pub refresh: String,
    pub expires_at: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedDeviceCode {
    pub device_code: String,
    pub user_code: String,
    pub verification_uri: String,
    pub interval_secs: Option<u64>,
    pub expires_in_secs: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedDeviceToken {
    pub access_token: Option<String>,
    pub error: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedCopilotSession {
    pub access: String,
    pub expires_at: u64,
    pub api_url: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeviceCodePrompt {
    pub device_code: String,
    pub user_code: String,
    pub verification_uri: String,
    pub interval_ms: u64,
    pub expires_ms: u64,
}

pub(crate) use selt_shared::now_ms;

/// Generate a high-entropy PKCE verifier and S256 challenge.
pub fn generate_pkce() -> PkcePair {
    let raw = format!("{}{}", Uuid::new_v4().simple(), Uuid::new_v4().simple());
    let verifier = URL_SAFE_NO_PAD.encode(raw.as_bytes());
    let digest = Sha256::digest(verifier.as_bytes());
    let challenge = URL_SAFE_NO_PAD.encode(digest);
    PkcePair {
        verifier,
        challenge,
    }
}

/// Allow test loopback URL overrides ONLY when `SELT_CORE_TEST=1` and targeting loopback HTTP.
pub fn test_loopback_override(env_name: &str) -> Option<String> {
    if std::env::var("SELT_CORE_TEST").as_deref() != Ok("1") {
        return None;
    }
    let raw = std::env::var(env_name).ok()?;
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let url = Url::parse(trimmed).ok()?;
    if url.scheme() != "http" || !url.username().is_empty() || url.password().is_some() {
        return None;
    }
    let host_ok = match url.host()? {
        Host::Domain(d) => d.eq_ignore_ascii_case("localhost"),
        Host::Ipv4(ip) => ip.is_loopback(),
        Host::Ipv6(ip) => ip.is_loopback(),
    };
    host_ok.then(|| url.to_string())
}

pub fn validate_https_verification_uri(
    raw: &str,
    allowed_hosts: &[&str],
    label: &str,
) -> Result<String, String> {
    let url =
        Url::parse(raw.trim()).map_err(|_| format!("{label} returned invalid verification URL"))?;
    if url.scheme() != "https" {
        return Err(format!("{label} verification URL must use https"));
    }
    let host = url
        .host_str()
        .ok_or_else(|| format!("{label} verification URL missing host"))?
        .to_ascii_lowercase();
    if !allowed_hosts.iter().any(|h| h.eq_ignore_ascii_case(&host)) {
        return Err(format!(
            "{label} returned unexpected verification host: {host}"
        ));
    }
    Ok(url.to_string())
}

pub fn token_url(provider: ProviderId) -> String {
    if let Some(ov) = test_loopback_override("SELT_TEST_TOKEN_URL") {
        return ov;
    }
    match provider {
        ProviderId::OpenAiCodex => OPENAI_CODEX_TOKEN.to_string(),
        ProviderId::Xai => XAI_TOKEN_URL.to_string(),
        ProviderId::Mistral => MISTRAL_TOKEN_URL.to_string(),
        ProviderId::OpenRouter => OPENROUTER_TOKEN.to_string(),
        ProviderId::GithubCopilot => GITHUB_ACCESS_TOKEN_URL.to_string(),
        other => provider_definition(other).base_url.to_string(),
    }
}

pub fn parse_oauth_token_with_fallback(
    payload: &Value,
    current_ms: u64,
    require_refresh: bool,
    previous_refresh: Option<&str>,
) -> Result<ParsedOauthToken, String> {
    let obj = payload
        .as_object()
        .ok_or_else(|| "token response is not a JSON object".to_string())?;
    let access = obj
        .get("access_token")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "token response missing access_token".to_string())?
        .to_string();
    let refresh = obj
        .get("refresh_token")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string);
    let refresh = match refresh {
        Some(r) => r,
        None if require_refresh => return Err("token response missing refresh_token".to_string()),
        None => previous_refresh
            .filter(|s| !s.trim().is_empty())
            .map(ToString::to_string)
            .unwrap_or_else(|| access.clone()),
    };
    let expires_in_secs = obj
        .get("expires_in")
        .and_then(Value::as_u64)
        .filter(|&s| s > 0)
        .unwrap_or(3600);
    let raw_expires = current_ms.saturating_add(expires_in_secs.saturating_mul(1_000));
    let expires_at = raw_expires
        .saturating_sub(crate::auth::OAUTH_EXPIRE_MARGIN_MS)
        .max(current_ms);
    Ok(ParsedOauthToken {
        access,
        refresh,
        expires_at,
    })
}

/// Extract the JWT `exp` claim (as milliseconds since UNIX epoch) without verifying signature.
pub fn extract_jwt_exp_ms(token: &str) -> Option<u64> {
    let mut parts = token.split('.');
    let _header = parts.next()?;
    let payload_b64 = parts.next()?;
    let _sig = parts.next()?;
    if parts.next().is_some() {
        return None;
    }
    let bytes = URL_SAFE_NO_PAD
        .decode(payload_b64.trim_end_matches('='))
        .ok()?;
    let payload: Value = serde_json::from_slice(&bytes).ok()?;
    payload
        .get("exp")
        .and_then(Value::as_u64)
        .filter(|&s| s > 0)
        .map(|s| s.saturating_mul(1_000))
}

/// Parse a Mistral OIDC token payload (`id_token` is used as the Bearer token for `api.mistral.ai`).
pub fn parse_mistral_oidc_token(
    payload: &Value,
    current_ms: u64,
    require_refresh: bool,
    previous_refresh: Option<&str>,
    previous_id_token: Option<&str>,
) -> Result<ParsedOauthToken, String> {
    let obj = payload
        .as_object()
        .ok_or_else(|| "Mistral OIDC token response is not a JSON object".to_string())?;
    let id_token = obj
        .get("id_token")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .or_else(|| previous_id_token.map(str::trim).filter(|s| !s.is_empty()))
        .ok_or_else(|| "Mistral OIDC token response missing id_token".to_string())?
        .to_string();
    let refresh = obj
        .get("refresh_token")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string);
    let refresh = match refresh {
        Some(r) => r,
        None if require_refresh => {
            return Err("Mistral OIDC token response missing refresh_token".to_string());
        }
        None => previous_refresh
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToString::to_string)
            .ok_or_else(|| "Mistral OIDC token response missing refresh_token".to_string())?,
    };
    let raw_expires_ms = extract_jwt_exp_ms(&id_token).unwrap_or_else(|| {
        let expires_in_secs = obj
            .get("expires_in")
            .and_then(Value::as_u64)
            .filter(|&s| s > 0)
            .unwrap_or(3600);
        current_ms.saturating_add(expires_in_secs.saturating_mul(1_000))
    });
    let expires_at = raw_expires_ms
        .saturating_sub(crate::auth::OAUTH_EXPIRE_MARGIN_MS)
        .max(current_ms);
    Ok(ParsedOauthToken {
        access: id_token,
        refresh,
        expires_at,
    })
}

/// Discover the active Mistral `(organization_id, workspace_id)` for an OIDC `id_token`
/// via `GET <MISTRAL_BASE_URL>/users/me/workspaces` (defaulting to `https://api.mistral.ai/v1`).
pub fn discover_mistral_oidc_tenant<F>(
    id_token: &str,
    env_lookup: F,
) -> Result<(String, Option<String>), String>
where
    F: Fn(&str) -> Option<String>,
{
    const PAGE_SIZE: usize = 100;
    const MAX_PAGES: usize = 10;

    let preferred_org = env_lookup("MISTRAL_ORGANIZATION_ID")
        .or_else(|| env_lookup("VIBE_CLI_OIDC_ORGANIZATION_ID"))
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let preferred_ws = env_lookup("MISTRAL_WORKSPACE_ID")
        .or_else(|| env_lookup("VIBE_CLI_OIDC_WORKSPACE_ID"))
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    if let Some(org) = preferred_org {
        return Ok((org, preferred_ws));
    }

    let base_endpoint = test_loopback_override("SELT_TEST_MISTRAL_WORKSPACES_URL")
        .or_else(|| {
            env_lookup("MISTRAL_BASE_URL")
                .map(|s| s.trim().trim_end_matches('/').to_string())
                .filter(|s| s.starts_with("http://") || s.starts_with("https://"))
                .map(|b| format!("{b}/users/me/workspaces"))
        })
        .unwrap_or_else(|| MISTRAL_WORKSPACES_URL.to_string());

    for page in 0..MAX_PAGES {
        let offset = page * PAGE_SIZE;
        let sep = if base_endpoint.contains('?') {
            '&'
        } else {
            '?'
        };
        let url = format!("{base_endpoint}{sep}limit={PAGE_SIZE}&offset={offset}");
        let resp = auth_agent()
            .get(&url)
            .header("accept", "application/json")
            .header("authorization", &format!("Bearer {id_token}"))
            .call()
            .map_err(|e| format!("Mistral workspace discovery failed: {e}"))?;
        let (status, val) = read_json_response(resp)?;
        if !(200..300).contains(&status) {
            return Err(format!(
                "Mistral workspace discovery failed (HTTP {status})"
            ));
        }
        let workspaces = val
            .get("workspaces")
            .and_then(Value::as_array)
            .ok_or_else(|| "Mistral workspace discovery response missing workspaces".to_string())?;
        for ws in workspaces {
            let Some(ws_id) = ws
                .get("id")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            else {
                continue;
            };
            let Some(org_id) = ws
                .get("organization_id")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            else {
                continue;
            };
            if preferred_ws.as_deref().is_none_or(|want| want == ws_id) {
                return Ok((org_id.to_string(), Some(ws_id.to_string())));
            }
        }
        if workspaces.len() < PAGE_SIZE {
            break;
        }
    }
    if let Some(ws) = preferred_ws {
        return Err(format!(
            "Mistral workspace '{ws}' was not found for this account (check MISTRAL_WORKSPACE_ID or set MISTRAL_ORGANIZATION_ID)"
        ));
    }
    Err("No accessible Mistral workspace found for this account (set MISTRAL_ORGANIZATION_ID to override)".to_string())
}

pub fn parse_oauth_token(
    payload: &Value,
    current_ms: u64,
    require_refresh: bool,
) -> Result<ParsedOauthToken, String> {
    parse_oauth_token_with_fallback(payload, current_ms, require_refresh, None)
}

pub fn parse_device_code(payload: &Value) -> Result<ParsedDeviceCode, String> {
    let obj = payload
        .as_object()
        .ok_or_else(|| "device code response is invalid".to_string())?;
    let device_code = obj
        .get("device_code")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "device code response is missing fields".to_string())?;
    let user_code = obj
        .get("user_code")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "device code response is missing fields".to_string())?;
    let verification_uri = obj
        .get("verification_uri")
        .or_else(|| obj.get("verification_url"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "device code response is missing fields".to_string())?;
    Ok(ParsedDeviceCode {
        device_code: device_code.to_string(),
        user_code: user_code.to_string(),
        verification_uri: verification_uri.to_string(),
        interval_secs: obj.get("interval").and_then(Value::as_u64),
        expires_in_secs: obj.get("expires_in").and_then(Value::as_u64),
    })
}

pub fn parse_device_token(payload: &Value) -> Option<ParsedDeviceToken> {
    let obj = payload.as_object()?;
    let access_token = obj
        .get("access_token")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string);
    let error = obj
        .get("error")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string);
    if access_token.is_none() && error.is_none() {
        return None;
    }
    Some(ParsedDeviceToken {
        access_token,
        error,
    })
}

pub fn parse_copilot_session(payload: &Value) -> Option<ParsedCopilotSession> {
    let obj = payload.as_object()?;
    let access = obj
        .get("token")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())?
        .to_string();
    let now = now_ms();
    let expires_at = obj
        .get("refresh_in")
        .and_then(Value::as_u64)
        .filter(|&s| s > 0)
        .map(|s| now.saturating_add(s.saturating_mul(1_000)))
        .or_else(|| {
            obj.get("expires_at")
                .and_then(Value::as_u64)
                .map(|s| if s < 1_000_000_000_000 { s * 1_000 } else { s })
                .map(|ms| {
                    ms.saturating_sub(crate::auth::OAUTH_EXPIRE_MARGIN_MS)
                        .max(now)
                })
        })
        .unwrap_or_else(|| now.saturating_add(25 * 60 * 1_000));
    let api_url = obj
        .get("endpoints")
        .and_then(Value::as_object)
        .and_then(|e| e.get("api"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| s.starts_with("https://"))
        .unwrap_or_else(|| provider_definition(ProviderId::GithubCopilot).base_url)
        .to_string();
    Some(ParsedCopilotSession {
        access,
        expires_at,
        api_url,
    })
}

pub fn persist_oauth(
    auth_path: &Path,
    provider: ProviderId,
    parsed: &ParsedOauthToken,
    mut extra: BTreeMap<String, Value>,
) -> Result<(), String> {
    if provider == ProviderId::Anthropic {
        return Err(ANTHROPIC_SUBSCRIPTION_LOGIN_REMOVED.to_string());
    }
    let account_id = if provider == ProviderId::OpenAiCodex {
        extract_codex_account_id(&parsed.access)
            .or_else(|| {
                extra
                    .get("idToken")
                    .and_then(Value::as_str)
                    .and_then(extract_codex_account_id)
            })
            .or_else(|| {
                extra
                    .remove("accountId")
                    .and_then(|v| v.as_str().map(String::from))
            })
    } else if provider == ProviderId::Mistral {
        extra
            .get("organizationId")
            .and_then(Value::as_str)
            .and_then(|org| {
                let ws = extra.get("workspaceId").and_then(Value::as_str);
                encode_mistral_tenant(org, ws)
            })
    } else {
        None
    };
    AuthStore::new(auth_path).modify_provider(provider, false, |_| {
        Some(StoredCredential::Oauth {
            access: parsed.access.clone(),
            refresh: parsed.refresh.clone(),
            expires_at: Some(parsed.expires_at),
            account_id,
            extra,
        })
    })?;
    Ok(())
}

pub fn persist_api_key(auth_path: &Path, provider: ProviderId, key: &str) -> Result<(), String> {
    let trimmed = key.trim();
    if trimmed.is_empty() {
        return Err("API key must not be empty".to_string());
    }
    AuthStore::new(auth_path).modify_provider(provider, false, |_| {
        Some(StoredCredential::ApiKey {
            key: trimmed.to_string(),
            extra: BTreeMap::new(),
        })
    })?;
    Ok(())
}

fn auth_agent() -> Agent {
    Agent::config_builder()
        .http_status_as_error(false)
        .timeout_connect(Some(AUTH_TIMEOUT))
        .timeout_recv_body(Some(AUTH_TIMEOUT))
        .build()
        .new_agent()
}

pub(crate) fn post_form_json(url: &str, pairs: &[(&str, &str)]) -> Result<(u16, Value), String> {
    let body: String = form_urlencoded::Serializer::new(String::new())
        .extend_pairs(pairs.iter().copied())
        .finish();
    let resp = auth_agent()
        .post(url)
        .header("content-type", "application/x-www-form-urlencoded")
        .header("accept", "application/json")
        .send(body.as_bytes())
        .map_err(|e| format!("auth request failed: {e}"))?;
    read_json_response(resp)
}

pub(crate) fn post_json_body(
    url: &str,
    payload: &Value,
    headers: &[(&str, &str)],
) -> Result<(u16, Value), String> {
    let bytes = serde_json::to_vec(payload).map_err(|e| e.to_string())?;
    let mut req = auth_agent()
        .post(url)
        .header("content-type", "application/json")
        .header("accept", "application/json");
    for &(k, v) in headers {
        req = req.header(k, v);
    }
    let resp = req
        .send(&bytes[..])
        .map_err(|e| format!("auth request failed: {e}"))?;
    read_json_response(resp)
}

fn read_json_response(resp: ureq::http::Response<ureq::Body>) -> Result<(u16, Value), String> {
    let status = resp.status().as_u16();
    let mut reader = resp
        .into_body()
        .into_reader()
        .take(AUTH_BODY_CAP_BYTES as u64);
    let mut buf = Vec::new();
    reader
        .read_to_end(&mut buf)
        .map_err(|e| format!("read auth body: {e}"))?;
    let val = serde_json::from_slice(&buf).unwrap_or(Value::Null);
    Ok((status, val))
}

pub fn exchange_github_copilot_token(github_token: &str) -> Result<ParsedCopilotSession, String> {
    let url = test_loopback_override("SELT_TEST_COPILOT_TOKEN_URL")
        .unwrap_or_else(|| GITHUB_COPILOT_TOKEN_URL.to_string());
    let resp = auth_agent()
        .get(&url)
        .header("accept", "application/json")
        .header("user-agent", COPILOT_USER_AGENT)
        .header("authorization", &format!("Bearer {github_token}"))
        .call()
        .map_err(|e| format!("copilot token exchange failed: {e}"))?;
    let (status, val) = read_json_response(resp)?;
    if !(200..300).contains(&status) {
        return Err(format!("Copilot session token failed (HTTP {status})"));
    }
    parse_copilot_session(&val).ok_or_else(|| "Invalid Copilot session token payload".to_string())
}

pub fn request_github_device_code() -> Result<DeviceCodePrompt, String> {
    let url = test_loopback_override("SELT_TEST_DEVICE_URL")
        .unwrap_or_else(|| GITHUB_DEVICE_URL.to_string());
    let (status, val) = post_json_body(
        &url,
        &serde_json::json!({ "client_id": GITHUB_COPILOT_CLIENT_ID, "scope": "read:user" }),
        &[("user-agent", COPILOT_USER_AGENT)],
    )?;
    if !(200..300).contains(&status) {
        return Err(format!(
            "GitHub device authorization failed (HTTP {status})"
        ));
    }
    let parsed = parse_device_code(&val)?;
    let verification_uri =
        validate_https_verification_uri(&parsed.verification_uri, &["github.com"], "GitHub")?;
    Ok(DeviceCodePrompt {
        device_code: parsed.device_code,
        user_code: parsed.user_code,
        verification_uri,
        interval_ms: parsed
            .interval_secs
            .unwrap_or(5)
            .saturating_mul(1_000)
            .max(5_000),
        expires_ms: parsed.expires_in_secs.unwrap_or(900).saturating_mul(1_000),
    })
}

pub fn request_xai_device_code() -> Result<DeviceCodePrompt, String> {
    let url = test_loopback_override("SELT_TEST_DEVICE_URL")
        .unwrap_or_else(|| XAI_DEVICE_URL.to_string());
    let (status, val) =
        post_form_json(&url, &[("client_id", XAI_CLIENT_ID), ("scope", XAI_SCOPE)])?;
    if !(200..300).contains(&status) {
        return Err(format!("xAI device authorization failed (HTTP {status})"));
    }
    let parsed = parse_device_code(&val)?;
    let verification_uri = validate_https_verification_uri(
        &parsed.verification_uri,
        &["auth.x.ai", "accounts.x.ai"],
        "xAI",
    )?;
    Ok(DeviceCodePrompt {
        device_code: parsed.device_code,
        user_code: parsed.user_code,
        verification_uri,
        interval_ms: parsed
            .interval_secs
            .unwrap_or(5)
            .saturating_mul(1_000)
            .max(XAI_MIN_INTERVAL_MS),
        expires_ms: parsed
            .expires_in_secs
            .map(|s| s.saturating_mul(1_000))
            .unwrap_or(XAI_DEFAULT_EXPIRES_MS),
    })
}

pub fn request_mistral_device_code() -> Result<DeviceCodePrompt, String> {
    let url = test_loopback_override("SELT_TEST_DEVICE_URL")
        .unwrap_or_else(|| MISTRAL_DEVICE_URL.to_string());
    let (status, val) = post_form_json(
        &url,
        &[
            ("client_id", MISTRAL_CLIENT_ID),
            ("scope", MISTRAL_SCOPES),
            ("audience", MISTRAL_AUDIENCE),
        ],
    )?;
    if !(200..300).contains(&status) {
        return Err(format!(
            "Mistral device authorization failed (HTTP {status})"
        ));
    }
    let parsed = parse_device_code(&val)?;
    const ALLOWED_HOSTS: &[&str] = &["auth.mistral.ai", "console.mistral.ai", "chat.mistral.ai"];
    let base_uri =
        validate_https_verification_uri(&parsed.verification_uri, ALLOWED_HOSTS, "Mistral")?;
    let verification_uri = if let Some(complete_raw) = val
        .get("verification_uri_complete")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        let complete = validate_https_verification_uri(complete_raw, ALLOWED_HOSTS, "Mistral")?;
        let base_origin = Url::parse(&base_uri).ok().map(|u| u.origin());
        let complete_origin = Url::parse(&complete).ok().map(|u| u.origin());
        if base_origin != complete_origin {
            return Err(
                "Mistral verification_uri_complete origin does not match verification_uri"
                    .to_string(),
            );
        }
        complete
    } else {
        base_uri
    };
    Ok(DeviceCodePrompt {
        device_code: parsed.device_code,
        user_code: parsed.user_code,
        verification_uri,
        interval_ms: parsed
            .interval_secs
            .unwrap_or(5)
            .saturating_mul(1_000)
            .max(1_000),
        expires_ms: parsed.expires_in_secs.unwrap_or(900).saturating_mul(1_000),
    })
}

pub fn refresh_oauth_token(auth_path: &Path, provider: ProviderId) -> Result<(), String> {
    if provider == ProviderId::Anthropic {
        return Err(ANTHROPIC_SUBSCRIPTION_LOGIN_REMOVED.to_string());
    }
    let store = AuthStore::new(auth_path);
    let AuthReadResult::Ok(map) = store.read() else {
        return Err("auth store unreadable — run /login".to_string());
    };
    let Some(cred) = map.get(provider.as_str()).and_then(StoredCredential::parse) else {
        return Err("auth expired — run /login".to_string());
    };
    let StoredCredential::Oauth {
        access: prev_access,
        refresh,
        mut extra,
        ..
    } = cred
    else {
        return Err("auth expired — run /login".to_string());
    };

    let url = token_url(provider);
    let parsed = match provider {
        ProviderId::OpenAiCodex => {
            let (status, val) = post_form_json(
                &url,
                &[
                    ("grant_type", "refresh_token"),
                    ("refresh_token", &refresh),
                    ("client_id", OPENAI_CODEX_CLIENT_ID),
                ],
            )?;
            if !(200..300).contains(&status) {
                return Err(format!("OpenAI Codex refresh failed (HTTP {status})"));
            }
            if let Some(id_tok) = val.get("id_token").and_then(Value::as_str) {
                extra.insert("idToken".into(), Value::String(id_tok.to_string()));
            }
            parse_oauth_token_with_fallback(&val, now_ms(), true, Some(&refresh))?
        }
        ProviderId::Xai => {
            let (status, val) = post_form_json(
                &url,
                &[
                    ("grant_type", "refresh_token"),
                    ("refresh_token", &refresh),
                    ("client_id", XAI_CLIENT_ID),
                ],
            )?;
            if !(200..300).contains(&status) {
                return Err(format!("xAI refresh failed (HTTP {status})"));
            }
            parse_oauth_token_with_fallback(&val, now_ms(), false, Some(&refresh))?
        }
        ProviderId::Mistral => {
            let (status, val) = post_form_json(
                &url,
                &[
                    ("grant_type", "refresh_token"),
                    ("refresh_token", &refresh),
                    ("client_id", MISTRAL_CLIENT_ID),
                ],
            )?;
            if !(200..300).contains(&status) {
                return Err(format!("Mistral OIDC refresh failed (HTTP {status})"));
            }
            let parsed = parse_mistral_oidc_token(
                &val,
                now_ms(),
                false,
                Some(&refresh),
                Some(&prev_access),
            )?;
            if extra
                .get("organizationId")
                .and_then(Value::as_str)
                .is_none()
                && let Ok((org_id, ws_id)) =
                    discover_mistral_oidc_tenant(&parsed.access, |k| std::env::var(k).ok())
            {
                extra.insert("organizationId".into(), Value::String(org_id));
                if let Some(ws) = ws_id {
                    extra.insert("workspaceId".into(), Value::String(ws));
                }
            }
            parsed
        }
        ProviderId::GithubCopilot => {
            let session = exchange_github_copilot_token(&refresh)?;
            extra.insert("apiUrl".into(), Value::String(session.api_url));
            ParsedOauthToken {
                access: session.access,
                refresh,
                expires_at: session.expires_at,
            }
        }
        _ => {
            return Err(format!(
                "OAuth refresh unsupported for {}",
                provider.as_str()
            ));
        }
    };
    persist_oauth(auth_path, provider, &parsed, extra)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn pkce_generation_and_payload_parsers_work() {
        let pkce = generate_pkce();
        assert!(!pkce.verifier.is_empty());
        assert!(!pkce.challenge.is_empty());
        assert_ne!(pkce.verifier, pkce.challenge);

        let tok = parse_oauth_token(
            &json!({"access_token":"at","refresh_token":"rt","expires_in":600}),
            1_000,
            true,
        )
        .unwrap();
        assert_eq!(tok.access, "at");
        assert_eq!(tok.refresh, "rt");
        assert_eq!(
            tok.expires_at,
            1_000 + 600_000 - crate::auth::OAUTH_EXPIRE_MARGIN_MS
        );

        // Omitting refresh_token on xAI refresh retains previous_refresh instead of clobbering.
        let xai_refreshed = parse_oauth_token_with_fallback(
            &json!({"access_token":"new-at","expires_in":600}),
            1_000,
            false,
            Some("keep-refresh"),
        )
        .unwrap();
        assert_eq!(xai_refreshed.refresh, "keep-refresh");

        assert!(parse_oauth_token(&json!({"access_token":"at"}), 1_000, true).is_err());
        let dev = parse_device_code(&json!({
            "device_code": "dc",
            "user_code": "ABCD-1234",
            "verification_uri": "https://github.com/login/device"
        }))
        .unwrap();
        assert_eq!(dev.user_code, "ABCD-1234");
        assert!(
            validate_https_verification_uri(&dev.verification_uri, &["github.com"], "GitHub")
                .is_ok()
        );
        assert!(
            validate_https_verification_uri(
                "https://evil.example/login",
                &["github.com"],
                "GitHub"
            )
            .is_err()
        );
    }

    #[test]
    fn persist_oauth_and_api_key_round_trip_in_temp_store() {
        let dir = std::env::temp_dir().join(format!("selt-oauth-test-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("auth.json");

        persist_api_key(&path, ProviderId::OpenAi, "sk-test-123").unwrap();
        persist_oauth(
            &path,
            ProviderId::Xai,
            &ParsedOauthToken {
                access: "xai-acc".into(),
                refresh: "xai-ref".into(),
                expires_at: 99_999,
            },
            BTreeMap::new(),
        )
        .unwrap();
        assert!(
            persist_oauth(
                &path,
                ProviderId::Anthropic,
                &ParsedOauthToken {
                    access: "a".into(),
                    refresh: "b".into(),
                    expires_at: 1,
                },
                BTreeMap::new(),
            )
            .is_err()
        );

        let AuthReadResult::Ok(map) = AuthStore::new(&path).read() else {
            panic!("expected readable store");
        };
        assert!(matches!(
            StoredCredential::parse(map.get("openai").unwrap()),
            Some(StoredCredential::ApiKey { .. })
        ));
        assert!(matches!(
            StoredCredential::parse(map.get("xai").unwrap()),
            Some(StoredCredential::Oauth { .. })
        ));

        // Mistral OIDC token parsing (JWT exp + tenant encoding) and Alibaba API key persist.
        let jwt_payload = URL_SAFE_NO_PAD.encode(r#"{"sub":"u1","exp":2000000000}"#);
        let fake_id_tok = format!("hdr.{jwt_payload}.sig");
        let parsed_mistral = parse_mistral_oidc_token(
            &json!({
                "access_token": "acc-1",
                "id_token": fake_id_tok,
                "refresh_token": "ref-1",
                "expires_in": 600
            }),
            1_000,
            true,
            None,
            None,
        )
        .unwrap();
        assert_eq!(parsed_mistral.access, fake_id_tok);
        assert_eq!(parsed_mistral.refresh, "ref-1");
        assert_eq!(
            parsed_mistral.expires_at,
            2_000_000_000_000 - crate::auth::OAUTH_EXPIRE_MARGIN_MS
        );
        let mut mistral_extra = BTreeMap::new();
        mistral_extra.insert("organizationId".into(), json!("org-42"));
        mistral_extra.insert("workspaceId".into(), json!("ws-9"));
        persist_oauth(&path, ProviderId::Mistral, &parsed_mistral, mistral_extra).unwrap();
        persist_api_key(&path, ProviderId::AlibabaCodingPlan, "sk-sp-test-key").unwrap();

        let resolved_mistral = AuthStore::new(&path)
            .resolve_credential(ProviderId::Mistral, |_| None)
            .unwrap();
        assert_eq!(
            resolved_mistral
                .headers
                .get("x-external-organization-id")
                .map(String::as_str),
            Some("org-42")
        );
        assert_eq!(
            resolved_mistral
                .headers
                .get("x-external-workspace-id")
                .map(String::as_str),
            Some("ws-9")
        );

        let resolved_ali = AuthStore::new(&path)
            .resolve_credential(ProviderId::AlibabaCodingPlan, |_| None)
            .unwrap();
        assert_eq!(resolved_ali.token, "sk-sp-test-key");
        assert_eq!(
            resolved_ali.base_url,
            "https://coding-intl.dashscope.aliyuncs.com/v1"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn discover_mistral_oidc_tenant_supports_env_overrides_and_pagination() {
        use std::io::Write as _;
        use std::net::TcpListener;

        // Direct env override bypasses HTTP discovery completely.
        let direct = discover_mistral_oidc_tenant("unused-tok", |k| match k {
            "MISTRAL_ORGANIZATION_ID" => Some("org-env".to_string()),
            "MISTRAL_WORKSPACE_ID" => Some("ws-env".to_string()),
            _ => None,
        })
        .unwrap();
        assert_eq!(direct, ("org-env".to_string(), Some("ws-env".to_string())));

        // Regional MISTRAL_BASE_URL + multi-page workspace lookup.
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = std::thread::spawn(move || {
            for page in 0..2 {
                let (mut stream, _) = listener.accept().unwrap();
                let mut buf = [0u8; 1024];
                let n = stream.read(&mut buf).unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]);
                assert!(
                    req.contains("Authorization: Bearer id-tok-page")
                        || req.contains("authorization: Bearer id-tok-page")
                );
                let body = if page == 0 {
                    assert!(req.contains("/v1/users/me/workspaces?limit=100&offset=0"));
                    let items: Vec<Value> = (0..100)
                        .map(|i| json!({"id": format!("ws-{i}"), "organization_id": "org-a"}))
                        .collect();
                    json!({ "workspaces": items }).to_string()
                } else {
                    assert!(req.contains("/v1/users/me/workspaces?limit=100&offset=100"));
                    json!({
                        "workspaces": [
                            {"id": "ws-target", "organization_id": "org-b"}
                        ]
                    })
                    .to_string()
                };
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                stream.write_all(resp.as_bytes()).unwrap();
            }
        });

        let base = format!("http://{addr}/v1/");
        let found = discover_mistral_oidc_tenant("id-tok-page", |k| match k {
            "MISTRAL_BASE_URL" => Some(base.clone()),
            "MISTRAL_WORKSPACE_ID" => Some("ws-target".to_string()),
            _ => None,
        })
        .unwrap();
        assert_eq!(found, ("org-b".to_string(), Some("ws-target".to_string())));
        srv.join().unwrap();
    }
}
