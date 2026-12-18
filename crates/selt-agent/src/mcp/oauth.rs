//! MCP OAuth 2.1 client (RFC 9728 + RFC 8414 + RFC 7591 + PKCE S256)
//! (`v0.1.80:agent-core/mcp/oauth.ts`).
//!
//! Tokens live in `mcp-auth.json` (`0o600`), strictly keyed by canonical resource URL
//! (`origin + pathname`) so credentials cannot leak across hosts.

use std::io::{ErrorKind, Read as _, Write as _};
use std::net::TcpListener;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use serde_json::{Value, json};
use sha2::{Digest as _, Sha256};
use ureq::Agent;
use url::{Url, form_urlencoded};
use uuid::Uuid;

use crate::mcp::config::{MCP_HANDSHAKE_MS, MCP_PROTOCOL, canonical_mcp_resource_url};
pub use crate::mcp::oauth_store::{
    McpOAuthTokenRecord, mcp_oauth_resource_urls, mcp_oauth_resource_urls_with_loopback,
    parse_www_authenticate, read_mcp_auth_store, read_mcp_auth_store_with_loopback,
    remove_mcp_oauth_token, remove_mcp_oauth_token_with_loopback, write_mcp_auth_store,
};
use crate::mcp::oauth_store::{read_mcp_auth_store_inner, update_mcp_auth_store, url_allowed};

pub const TOKEN_REFRESH_MARGIN_MS: u64 = 60_000;
pub const DISCOVERY_TIMEOUT_MS: u64 = 10_000;
pub const DEFAULT_OAUTH_TIMEOUT_MS: u64 = 180_000;
pub const OAUTH_HTTP_BODY_BYTES: usize = 256 * 1024;

#[derive(Debug, Clone)]
struct ProtectedResourceInfo {
    authorization_server: String,
    resource: String,
    scope: Option<String>,
}

#[derive(Debug, Clone)]
struct AuthorizationServerMetadata {
    authorization_endpoint: String,
    token_endpoint: String,
    registration_endpoint: Option<String>,
    supports_offline_access: bool,
}

fn now_epoch_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

fn oauth_agent(timeout_ms: u64) -> Agent {
    Agent::config_builder()
        .http_status_as_error(false)
        .max_redirects(0)
        .timeout_connect(Some(Duration::from_millis(timeout_ms)))
        .timeout_recv_body(Some(Duration::from_millis(timeout_ms)))
        .build()
        .new_agent()
}

fn fetch_json_checked(
    url: &str,
    method: &str,
    content_type: Option<&str>,
    body: Option<&[u8]>,
    allow_loopback: bool,
) -> Result<(u16, Option<Value>), String> {
    if !url_allowed(url, allow_loopback) {
        return Err(format!("SSRF-blocked OAuth URL: {url}"));
    }
    let agent = oauth_agent(DISCOVERY_TIMEOUT_MS);
    let resp = if method == "POST" {
        let mut req = agent.post(url).header("accept", "application/json");
        if let Some(ct) = content_type {
            req = req.header("content-type", ct);
        }
        req.send(body.unwrap_or(&[]))
            .map_err(|e| format!("OAuth HTTP error: {e}"))?
    } else {
        agent
            .get(url)
            .header("accept", "application/json")
            .call()
            .map_err(|e| format!("OAuth HTTP error: {e}"))?
    };
    let status = resp.status().as_u16();
    let mut buf = Vec::new();
    resp.into_body()
        .into_reader()
        .take((OAUTH_HTTP_BODY_BYTES + 1) as u64)
        .read_to_end(&mut buf)
        .map_err(|e| format!("OAuth HTTP body error: {e}"))?;
    if buf.len() > OAUTH_HTTP_BODY_BYTES {
        return Err("OAuth HTTP response exceeded cap".to_string());
    }
    if !(200..300).contains(&status) {
        return Ok((status, None));
    }
    let parsed = serde_json::from_slice::<Value>(&buf)
        .ok()
        .filter(Value::is_object);
    Ok((status, parsed))
}

fn probe_challenge_header(server_url: &str, allow_loopback: bool) -> Option<String> {
    if !url_allowed(server_url, allow_loopback) {
        return None;
    }
    let agent = oauth_agent(MCP_HANDSHAKE_MS);
    let payload = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": {
            "protocolVersion": MCP_PROTOCOL,
            "capabilities": {},
            "clientInfo": { "name": "selt", "version": env!("CARGO_PKG_VERSION") }
        }
    });
    let body = serde_json::to_vec(&payload).ok()?;
    let resp = agent
        .post(server_url)
        .header("content-type", "application/json")
        .header("accept", "application/json, text/event-stream")
        .send(&body[..])
        .ok()?;
    let status = resp.status().as_u16();
    let header = resp
        .headers()
        .get("www-authenticate")
        .and_then(|v| v.to_str().ok())
        .map(ToString::to_string);
    if status == 401 { header } else { None }
}

fn discover_protected_resource(
    server_url: &str,
    canonical_url: &str,
    allow_loopback: bool,
) -> ProtectedResourceInfo {
    let parsed = Url::parse(canonical_url).ok();
    let origin = parsed
        .as_ref()
        .map(|u| u.origin().ascii_serialization())
        .unwrap_or_default();
    let challenge = probe_challenge_header(server_url, allow_loopback)
        .map(|h| parse_www_authenticate(&h))
        .unwrap_or_default();

    let mut candidates = Vec::new();
    if let Some(rm) = challenge.get("resource_metadata")
        && url_allowed(rm, allow_loopback)
    {
        candidates.push(rm.clone());
    }
    if let Some(ref u) = parsed {
        let path = u.path();
        if path.len() > 1 {
            candidates.push(format!(
                "{origin}/.well-known/oauth-protected-resource{path}"
            ));
        }
        candidates.push(format!("{origin}/.well-known/oauth-protected-resource"));
    }

    for candidate in candidates {
        let Ok((_, Some(meta))) = fetch_json_checked(&candidate, "GET", None, None, allow_loopback)
        else {
            continue;
        };
        let Some(first_valid) = meta
            .get("authorization_servers")
            .and_then(Value::as_array)
            .and_then(|arr| {
                arr.iter()
                    .filter_map(Value::as_str)
                    .find(|s| url_allowed(s, allow_loopback))
            })
        else {
            continue;
        };
        let scopes_supported = meta
            .get("scopes_supported")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .collect::<Vec<_>>()
                    .join(" ")
            })
            .filter(|s| !s.is_empty());
        let resource = meta
            .get("resource")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|r| url_allowed(r, allow_loopback))
            .unwrap_or(canonical_url)
            .to_string();
        return ProtectedResourceInfo {
            authorization_server: first_valid.trim_end_matches('/').to_string(),
            resource,
            scope: challenge.get("scope").cloned().or(scopes_supported),
        };
    }

    ProtectedResourceInfo {
        authorization_server: origin,
        resource: canonical_url.to_string(),
        scope: challenge.get("scope").cloned(),
    }
}

fn discover_authorization_server(
    as_url: &str,
    allow_loopback: bool,
) -> Result<AuthorizationServerMetadata, String> {
    let parsed = Url::parse(as_url).map_err(|_| "invalid authorization server URL".to_string())?;
    let origin = parsed.origin().ascii_serialization();
    let suffix = parsed.path().trim_end_matches('/');
    let candidates = if !suffix.is_empty() {
        vec![
            format!("{origin}/.well-known/oauth-authorization-server{suffix}"),
            format!("{origin}/.well-known/openid-configuration{suffix}"),
            format!("{origin}/.well-known/oauth-authorization-server"),
            format!("{origin}/.well-known/openid-configuration"),
        ]
    } else {
        vec![
            format!("{origin}/.well-known/oauth-authorization-server"),
            format!("{origin}/.well-known/openid-configuration"),
        ]
    };

    for candidate in candidates {
        let Ok((_, Some(meta))) = fetch_json_checked(&candidate, "GET", None, None, allow_loopback)
        else {
            continue;
        };
        let auth_ep = meta
            .get("authorization_endpoint")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("");
        let token_ep = meta
            .get("token_endpoint")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("");
        if auth_ep.is_empty()
            || token_ep.is_empty()
            || !url_allowed(auth_ep, allow_loopback)
            || !url_allowed(token_ep, allow_loopback)
        {
            continue;
        }
        if let Some(methods) = meta
            .get("code_challenge_methods_supported")
            .and_then(Value::as_array)
            && !methods.is_empty()
            && !methods.iter().any(|m| m.as_str() == Some("S256"))
        {
            return Err("authorization server does not support PKCE S256".to_string());
        }
        let reg_ep = meta
            .get("registration_endpoint")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|u| !u.is_empty() && url_allowed(u, allow_loopback))
            .map(ToString::to_string);
        let scopes = meta.get("scopes_supported").and_then(Value::as_array);
        let grants = meta.get("grant_types_supported").and_then(Value::as_array);
        let supports_offline_access = scopes
            .is_some_and(|s| s.iter().any(|v| v.as_str() == Some("offline_access")))
            && grants.is_none_or(|g| g.iter().any(|v| v.as_str() == Some("refresh_token")));

        return Ok(AuthorizationServerMetadata {
            authorization_endpoint: auth_ep.to_string(),
            token_endpoint: token_ep.to_string(),
            registration_endpoint: reg_ep,
            supports_offline_access,
        });
    }
    Err("could not discover MCP OAuth authorization server metadata".to_string())
}

fn pkce_pair() -> (String, String, String) {
    let mut raw = [0u8; 32];
    raw[..16].copy_from_slice(Uuid::new_v4().as_bytes());
    raw[16..].copy_from_slice(Uuid::new_v4().as_bytes());
    let verifier = URL_SAFE_NO_PAD.encode(raw);
    let challenge = URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()));
    let state = Uuid::new_v4().simple().to_string();
    (verifier, challenge, state)
}

struct LoopbackHandle {
    redirect_uri: String,
    rx: mpsc::Receiver<Result<String, String>>,
    stop: Arc<AtomicBool>,
    handle: Option<std::thread::JoinHandle<()>>,
}

impl LoopbackHandle {
    fn wait(mut self, timeout_ms: u64, cancel: &AtomicBool) -> Result<String, String> {
        let deadline = Instant::now() + Duration::from_millis(timeout_ms);
        let res = loop {
            if cancel.load(Ordering::Relaxed) {
                break Err("login cancelled".to_string());
            }
            if Instant::now() >= deadline {
                break Err("OAuth sign-in timed out".to_string());
            }
            match self.rx.recv_timeout(Duration::from_millis(50)) {
                Ok(outcome) => break outcome,
                Err(mpsc::RecvTimeoutError::Timeout) => {}
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    break Err("OAuth callback listener closed".to_string());
                }
            }
        };
        self.stop.store(true, Ordering::Relaxed);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
        res
    }
}

impl Drop for LoopbackHandle {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

fn start_loopback_callback(expected_state: String) -> Result<LoopbackHandle, String> {
    let listener = TcpListener::bind("127.0.0.1:0")
        .map_err(|_| "could not bind OAuth loopback callback port".to_string())?;
    let port = listener
        .local_addr()
        .map_err(|_| "could not inspect OAuth loopback port".to_string())?
        .port();
    listener
        .set_nonblocking(true)
        .map_err(|e| format!("failed to configure callback listener: {e}"))?;
    let redirect_uri = format!("http://127.0.0.1:{port}/callback");
    let stop = Arc::new(AtomicBool::new(false));
    let stop_bg = Arc::clone(&stop);
    let (tx, rx) = mpsc::channel();

    let handle = std::thread::spawn(move || {
        while !stop_bg.load(Ordering::Relaxed) {
            match listener.accept() {
                Ok((mut stream, _)) => {
                    let mut buf = [0u8; 4096];
                    let n = stream.read(&mut buf).unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let target = req
                        .lines()
                        .next()
                        .and_then(|l| l.split_whitespace().nth(1))
                        .unwrap_or("/");
                    let Ok(parsed) = Url::parse(&format!("http://127.0.0.1{target}")) else {
                        continue;
                    };
                    if parsed.path() != "/callback" {
                        let _ = stream
                            .write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n");
                        continue;
                    }
                    let mut err = None;
                    let mut state = None;
                    let mut code = None;
                    for (k, v) in parsed.query_pairs() {
                        match k.as_ref() {
                            "error" => err = Some(v.into_owned()),
                            "state" => state = Some(v.into_owned()),
                            "code" => code = Some(v.into_owned()),
                            _ => {}
                        }
                    }
                    let (body, result) = if let Some(e) = err {
                        let cancelled = matches!(
                            e.as_str(),
                            "access_denied" | "user_cancelled" | "login_cancelled"
                        );
                        let msg = if cancelled {
                            "login cancelled".to_string()
                        } else {
                            format!("login failed: {e}")
                        };
                        let html = if cancelled {
                            "<p>Sign-in cancelled. You can close this tab.</p>"
                        } else {
                            "<p>Sign-in failed. You can close this tab.</p>"
                        };
                        (html, Err(msg))
                    } else if state.as_deref() != Some(expected_state.as_str()) {
                        (
                            "<p>Sign-in failed (state mismatch). You can close this tab.</p>",
                            Err("login failed: state mismatch".to_string()),
                        )
                    } else if let Some(c) = code.filter(|c| !c.is_empty()) {
                        (
                            "<p>Selt connected to MCP server. You can close this tab.</p>",
                            Ok(c),
                        )
                    } else {
                        (
                            "<p>Sign-in failed (missing code). You can close this tab.</p>",
                            Err("login failed: missing code".to_string()),
                        )
                    };
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        body.len(),
                        body
                    );
                    let _ = stream.write_all(resp.as_bytes());
                    let _ = tx.send(result);
                    break;
                }
                Err(e) if e.kind() == ErrorKind::WouldBlock => {
                    std::thread::sleep(Duration::from_millis(30));
                }
                Err(_) => break,
            }
        }
    });

    Ok(LoopbackHandle {
        redirect_uri,
        rx,
        stop,
        handle: Some(handle),
    })
}

fn register_dynamic_client(
    registration_endpoint: &str,
    redirect_uri: &str,
    allow_loopback: bool,
) -> Result<(String, Option<String>), String> {
    let payload = json!({
        "client_name": "Selt",
        "redirect_uris": [redirect_uri],
        "grant_types": ["authorization_code", "refresh_token"],
        "response_types": ["code"],
        "token_endpoint_auth_method": "none",
    });
    let body = serde_json::to_vec(&payload).map_err(|e| e.to_string())?;
    let (_, Some(res)) = fetch_json_checked(
        registration_endpoint,
        "POST",
        Some("application/json"),
        Some(&body),
        allow_loopback,
    )?
    else {
        return Err("dynamic OAuth client registration failed".to_string());
    };
    let client_id = res
        .get("client_id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "dynamic OAuth client registration failed".to_string())?
        .to_string();
    let client_secret = res
        .get("client_secret")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string);
    Ok((client_id, client_secret))
}

struct ExchangedToken {
    access_token: String,
    refresh_token: Option<String>,
    expires_at_ms: Option<u64>,
    scope: Option<String>,
}

fn post_token_form(
    token_endpoint: &str,
    params: &[(&str, &str)],
    allow_loopback: bool,
) -> Result<ExchangedToken, String> {
    let mut ser = form_urlencoded::Serializer::new(String::new());
    for (k, v) in params {
        ser.append_pair(k, v);
    }
    let body = ser.finish();
    let (status, json) = fetch_json_checked(
        token_endpoint,
        "POST",
        Some("application/x-www-form-urlencoded"),
        Some(body.as_bytes()),
        allow_loopback,
    )?;
    let Some(res) = json else {
        return Err(format!("OAuth token endpoint failed (HTTP {status})"));
    };
    let access_token = res
        .get("access_token")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| format!("OAuth token endpoint failed (HTTP {status})"))?
        .to_string();
    let refresh_token = res
        .get("refresh_token")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string);
    let expires_at_ms = res
        .get("expires_in")
        .and_then(Value::as_u64)
        .filter(|&s| s > 0)
        .map(|s| now_epoch_ms().saturating_add(s.saturating_mul(1000)));
    let scope = res
        .get("scope")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string);
    Ok(ExchangedToken {
        access_token,
        refresh_token,
        expires_at_ms,
        scope,
    })
}

fn check_cancelled(cancel: &AtomicBool) -> Result<(), String> {
    if cancel.load(Ordering::Relaxed) {
        Err("login cancelled".to_string())
    } else {
        Ok(())
    }
}

pub fn authenticate_mcp_server<F>(
    auth_path: &Path,
    server_url: &str,
    allow_loopback: bool,
    open_url: F,
    cancel: &AtomicBool,
    timeout_ms: Option<u64>,
) -> Result<(), String>
where
    F: FnOnce(&str) -> Result<(), String>,
{
    check_cancelled(cancel)?;
    let Some(canonical_url) = canonical_mcp_resource_url(server_url, allow_loopback) else {
        return Err("invalid MCP HTTPS URL".to_string());
    };
    let resource_info = discover_protected_resource(server_url, &canonical_url, allow_loopback);
    check_cancelled(cancel)?;
    let as_meta =
        discover_authorization_server(&resource_info.authorization_server, allow_loopback)?;
    check_cancelled(cancel)?;
    let Some(reg_ep) = as_meta.registration_endpoint.as_deref() else {
        return Err(
            "server does not support dynamic OAuth registration; configure a Bearer token instead"
                .to_string(),
        );
    };

    let (verifier, challenge, state) = pkce_pair();
    let callback = start_loopback_callback(state.clone())?;

    let mut scope_tokens: Vec<&str> = resource_info
        .scope
        .as_deref()
        .unwrap_or("")
        .split_whitespace()
        .collect();
    if as_meta.supports_offline_access && !scope_tokens.contains(&"offline_access") {
        scope_tokens.push("offline_access");
    }
    let requested_scope = (!scope_tokens.is_empty()).then(|| scope_tokens.join(" "));

    let (client_id, client_secret) =
        register_dynamic_client(reg_ep, &callback.redirect_uri, allow_loopback)?;
    check_cancelled(cancel)?;
    let mut auth_url = Url::parse(&as_meta.authorization_endpoint)
        .map_err(|_| "invalid authorization endpoint".to_string())?;
    {
        let mut qp = auth_url.query_pairs_mut();
        qp.append_pair("response_type", "code");
        qp.append_pair("client_id", &client_id);
        qp.append_pair("redirect_uri", &callback.redirect_uri);
        qp.append_pair("code_challenge", &challenge);
        qp.append_pair("code_challenge_method", "S256");
        qp.append_pair("state", &state);
        qp.append_pair("resource", &resource_info.resource);
        if let Some(ref sc) = requested_scope {
            qp.append_pair("scope", sc);
        }
    }
    let auth_url_str = auth_url.to_string();
    if !url_allowed(&auth_url_str, allow_loopback) {
        return Err(format!("SSRF-blocked authorization URL: {auth_url_str}"));
    }

    check_cancelled(cancel)?;
    open_url(&auth_url_str)?;
    let redirect_uri = callback.redirect_uri.clone();
    let code = callback.wait(timeout_ms.unwrap_or(DEFAULT_OAUTH_TIMEOUT_MS), cancel)?;
    check_cancelled(cancel)?;

    let mut params: Vec<(&str, &str)> = vec![
        ("grant_type", "authorization_code"),
        ("code", &code),
        ("redirect_uri", &redirect_uri),
        ("client_id", &client_id),
        ("code_verifier", &verifier),
        ("resource", &resource_info.resource),
    ];
    if let Some(ref sec) = client_secret {
        params.push(("client_secret", sec));
    }
    let exchanged = post_token_form(&as_meta.token_endpoint, &params, allow_loopback)?;
    check_cancelled(cancel)?;
    let resource_opt = (resource_info.resource != canonical_url).then_some(resource_info.resource);
    let record = McpOAuthTokenRecord {
        server_url: canonical_url.clone(),
        resource: resource_opt,
        authorization_server: resource_info.authorization_server,
        token_endpoint: as_meta.token_endpoint,
        client_id,
        client_secret,
        access_token: exchanged.access_token,
        refresh_token: exchanged.refresh_token,
        expires_at_ms: exchanged.expires_at_ms,
        scope: exchanged.scope.or(requested_scope),
    };
    update_mcp_auth_store(auth_path, allow_loopback, |store| {
        if cancel.load(Ordering::Relaxed) {
            return false;
        }
        store.insert(canonical_url, record);
        true
    })?;
    check_cancelled(cancel)?;
    Ok(())
}

pub fn mcp_oauth_token_for_request(
    auth_path: &Path,
    server_url: &str,
    allow_loopback: bool,
    force_refresh: bool,
) -> Option<String> {
    let key = canonical_mcp_resource_url(server_url, allow_loopback)?;
    let store = read_mcp_auth_store_inner(auth_path, allow_loopback);
    let record = store.get(&key)?.clone();

    let is_expired = record
        .expires_at_ms
        .is_some_and(|exp| now_epoch_ms().saturating_add(TOKEN_REFRESH_MARGIN_MS) >= exp);
    if !force_refresh && !is_expired {
        return Some(record.access_token);
    }
    let refresh_tok = record.refresh_token.as_deref()?;
    let resource = record.resource.as_deref().unwrap_or(&key);
    let mut params: Vec<(&str, &str)> = vec![
        ("grant_type", "refresh_token"),
        ("refresh_token", refresh_tok),
        ("client_id", &record.client_id),
        ("resource", resource),
    ];
    if let Some(ref sec) = record.client_secret {
        params.push(("client_secret", sec));
    }
    let refreshed = post_token_form(&record.token_endpoint, &params, allow_loopback).ok()?;
    let updated = McpOAuthTokenRecord {
        server_url: record.server_url.clone(),
        resource: record.resource.clone(),
        authorization_server: record.authorization_server.clone(),
        token_endpoint: record.token_endpoint.clone(),
        client_id: record.client_id.clone(),
        client_secret: record.client_secret.clone(),
        access_token: refreshed.access_token.clone(),
        refresh_token: refreshed.refresh_token.or(record.refresh_token.clone()),
        expires_at_ms: refreshed.expires_at_ms.or(record.expires_at_ms),
        scope: refreshed.scope.or(record.scope.clone()),
    };
    let _ = update_mcp_auth_store(auth_path, allow_loopback, |latest| {
        if latest.get(&key).map(|r| &r.access_token) != Some(&record.access_token) {
            return false;
        }
        latest.insert(key, updated);
        true
    });
    Some(refreshed.access_token)
}
