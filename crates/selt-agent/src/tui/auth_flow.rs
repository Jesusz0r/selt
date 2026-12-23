//! 1:1 `/login` and `/logout` command parsing, picker rows, and background OAuth/device flows.

use std::collections::BTreeMap;
use std::io::{ErrorKind, Read as _, Write as _};
use std::net::TcpListener;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use serde_json::Value;
use url::form_urlencoded;
use uuid::Uuid;

use crate::auth::{ANTHROPIC_SUBSCRIPTION_LOGIN_REMOVED, AuthReadResult, AuthStore};
use crate::oauth::{
    COPILOT_USER_AGENT, GITHUB_ACCESS_TOKEN_URL, GITHUB_COPILOT_CLIENT_ID, GITHUB_DEVICE_GRANT,
    MISTRAL_AUDIENCE, MISTRAL_AUTHORIZE, MISTRAL_CLIENT_ID, MISTRAL_DEVICE_GRANT,
    MISTRAL_REDIRECT_PATH, MISTRAL_REDIRECT_PORT, MISTRAL_SCOPES, OPENAI_CODEX_AUTHORIZE,
    OPENAI_CODEX_CLIENT_ID, OPENAI_CODEX_REDIRECT_PATH, OPENAI_CODEX_REDIRECT_PORT,
    OPENAI_CODEX_SCOPES, OPENROUTER_AUTHORIZE, OPENROUTER_REDIRECT_PORT, XAI_CLIENT_ID,
    XAI_DEVICE_GRANT, XAI_POLL_MARGIN_MS, XAI_SLOW_DOWN_MS, XAI_TOKEN_URL,
    discover_mistral_oidc_tenant, exchange_github_copilot_token, generate_pkce, now_ms,
    parse_device_token, parse_mistral_oidc_token, parse_oauth_token, persist_api_key,
    persist_oauth, post_form_json, post_json_body, request_github_device_code,
    request_mistral_device_code, request_xai_device_code, test_loopback_override, token_url,
};
use crate::providers::{LoginMode, ProviderId, SUPPORTED_PROVIDERS, provider_definition};
use crate::tui::state::SlashPickerItem;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LoginKind {
    Oauth,
    Key,
}

#[derive(Debug, Clone, Copy)]
pub struct LoginMethodRow {
    pub group: &'static str,
    pub id: ProviderId,
    pub kind: LoginKind,
    pub mode: LoginMode,
    pub name: &'static str,
    pub hint: &'static str,
}

pub const LOGIN_METHODS: &[LoginMethodRow] = &[
    LoginMethodRow {
        group: "anthropic",
        id: ProviderId::Anthropic,
        kind: LoginKind::Key,
        mode: LoginMode::Key,
        name: "Anthropic",
        hint: "API key",
    },
    LoginMethodRow {
        group: "openai",
        id: ProviderId::OpenAiCodex,
        kind: LoginKind::Oauth,
        mode: LoginMode::Browser,
        name: "OpenAI",
        hint: "ChatGPT Plus/Pro (Codex)",
    },
    LoginMethodRow {
        group: "openai",
        id: ProviderId::OpenAi,
        kind: LoginKind::Key,
        mode: LoginMode::Key,
        name: "OpenAI",
        hint: "API key",
    },
    LoginMethodRow {
        group: "github-copilot",
        id: ProviderId::GithubCopilot,
        kind: LoginKind::Oauth,
        mode: LoginMode::Device,
        name: "GitHub Copilot",
        hint: "Copilot subscription",
    },
    LoginMethodRow {
        group: "github-copilot",
        id: ProviderId::GithubCopilot,
        kind: LoginKind::Key,
        mode: LoginMode::Key,
        name: "GitHub Copilot",
        hint: "GitHub token",
    },
    LoginMethodRow {
        group: "xai",
        id: ProviderId::Xai,
        kind: LoginKind::Oauth,
        mode: LoginMode::Device,
        name: "xAI",
        hint: "Grok/X subscription",
    },
    LoginMethodRow {
        group: "xai",
        id: ProviderId::Xai,
        kind: LoginKind::Key,
        mode: LoginMode::Key,
        name: "xAI",
        hint: "API key",
    },
    LoginMethodRow {
        group: "openrouter",
        id: ProviderId::OpenRouter,
        kind: LoginKind::Oauth,
        mode: LoginMode::Browser,
        name: "OpenRouter",
        hint: "sign-in mints an API key",
    },
    LoginMethodRow {
        group: "openrouter",
        id: ProviderId::OpenRouter,
        kind: LoginKind::Key,
        mode: LoginMode::Key,
        name: "OpenRouter",
        hint: "API key",
    },
    LoginMethodRow {
        group: "google",
        id: ProviderId::Google,
        kind: LoginKind::Key,
        mode: LoginMode::Key,
        name: "Google Gemini",
        hint: "API key",
    },
    LoginMethodRow {
        group: "mistral",
        id: ProviderId::Mistral,
        kind: LoginKind::Oauth,
        mode: LoginMode::Browser,
        name: "Mistral AI",
        hint: "Pro/Team subscription (OIDC)",
    },
    LoginMethodRow {
        group: "mistral",
        id: ProviderId::Mistral,
        kind: LoginKind::Key,
        mode: LoginMode::Key,
        name: "Mistral AI",
        hint: "API key",
    },
    LoginMethodRow {
        group: "alibaba-coding-plan",
        id: ProviderId::AlibabaCodingPlan,
        kind: LoginKind::Key,
        mode: LoginMode::Key,
        name: "Alibaba Coding Plan",
        hint: "Coding Plan API key (sk-sp-...)",
    },
    LoginMethodRow {
        group: "opencode-go",
        id: ProviderId::OpenCodeGo,
        kind: LoginKind::Key,
        mode: LoginMode::Key,
        name: "OpenCode Go",
        hint: "subscription API key",
    },
    LoginMethodRow {
        group: "opencode-zen",
        id: ProviderId::OpenCodeZen,
        kind: LoginKind::Key,
        mode: LoginMode::Key,
        name: "OpenCode Zen",
        hint: "pay-as-you-go API key",
    },
];

pub fn login_picker_items(cmd: &str) -> Vec<SlashPickerItem> {
    LOGIN_METHODS
        .iter()
        .map(|m| {
            let kind_str = match m.kind {
                LoginKind::Oauth => "oauth",
                LoginKind::Key => "key",
            };
            let label = if m.kind == LoginKind::Key {
                format!("{} (key)", m.name)
            } else {
                m.name.to_string()
            };
            SlashPickerItem::new(label, m.hint, format!("{cmd} {} {kind_str}", m.group))
        })
        .collect()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ParsedAuthCmd {
    Login {
        provider: ProviderId,
        mode: LoginMode,
    },
    Logout {
        provider: ProviderId,
    },
}

fn is_kind_word(word: &str) -> bool {
    matches!(word, "key" | "oauth" | "code" | "device" | "browser")
}

fn kind_from_word(word: &str) -> Option<LoginKind> {
    match word {
        "key" => Some(LoginKind::Key),
        "oauth" | "code" | "device" | "browser" => Some(LoginKind::Oauth),
        _ => None,
    }
}

fn resolve_login_pick(
    group_or_id: &str,
    kind_word: Option<&str>,
) -> Result<(ProviderId, LoginMode), String> {
    let canonical = match group_or_id {
        "alibaba" | "alibaba-coding" | "alibaba_coding_plan" | "dashscope" => "alibaba-coding-plan",
        other => other,
    };
    let by_id: Vec<&LoginMethodRow> = LOGIN_METHODS
        .iter()
        .filter(|m| m.id.as_str() == canonical)
        .collect();
    let by_group: Vec<&LoginMethodRow> = LOGIN_METHODS
        .iter()
        .filter(|m| m.group == canonical)
        .collect();
    let methods = if kind_word.is_some() {
        if !by_group.is_empty() {
            by_group
        } else {
            by_id
        }
    } else if !by_id.is_empty() {
        by_id
    } else {
        by_group
    };

    if methods.is_empty() {
        return Err(format!(
            "unsupported provider: {group_or_id} (supported: {})",
            SUPPORTED_PROVIDERS
                .iter()
                .map(|p| p.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        ));
    }

    let kind = kind_word.and_then(kind_from_word);
    let picked = if let Some(k) = kind {
        methods.iter().copied().find(|m| m.kind == k)
    } else {
        let default_mode = |id: ProviderId| provider_definition(id).login_mode;
        methods
            .iter()
            .copied()
            .find(|m| m.mode == default_mode(m.id))
            .or_else(|| methods.first().copied())
    };
    let Some(picked) = picked else {
        if canonical == "anthropic" && kind == Some(LoginKind::Oauth) {
            return Err(ANTHROPIC_SUBSCRIPTION_LOGIN_REMOVED.to_string());
        }
        return Err(format!(
            "{group_or_id} has no {} login",
            kind_word.unwrap_or("")
        ));
    };

    let mistral_device = picked.id == ProviderId::Mistral
        && picked.kind == LoginKind::Oauth
        && kind_word == Some("device");
    if (matches!(
        (kind_word, picked.mode),
        (Some("device"), m) if m != LoginMode::Device
    ) && !mistral_device)
        || matches!(
            (kind_word, picked.mode),
            (Some("browser"), m) if m != LoginMode::Browser
        )
        || matches!(
            (kind_word, picked.mode),
            (Some("code"), m) if m != LoginMode::Browser
        )
    {
        return Err(format!(
            "{group_or_id} has no {} login",
            kind_word.unwrap_or("")
        ));
    }

    let mode = if kind_word == Some("code") {
        LoginMode::Code
    } else if mistral_device {
        LoginMode::Device
    } else {
        picked.mode
    };
    Ok((picked.id, mode))
}

pub fn parse_auth_command(line: &str) -> Result<ParsedAuthCmd, String> {
    let parts: Vec<&str> = line.split_whitespace().collect();
    let cmd = parts.first().copied().unwrap_or("");
    let first = parts.get(1).map(|s| s.to_ascii_lowercase());
    let second = parts.get(2).map(|s| s.to_ascii_lowercase());

    match cmd {
        "/logout" => {
            let Some(first) = first.as_deref() else {
                return Err("pick a provider".to_string());
            };
            if is_kind_word(first)
                && let Some(sec) = second.as_deref()
            {
                let (provider, _) = resolve_login_pick(sec, Some(first))?;
                return Ok(ParsedAuthCmd::Logout { provider });
            }
            if let Some(sec) = second.as_deref()
                && is_kind_word(sec)
            {
                let (provider, _) = resolve_login_pick(first, Some(sec))?;
                return Ok(ParsedAuthCmd::Logout { provider });
            }
            if let Some(pid) = ProviderId::from_id(first) {
                return Ok(ParsedAuthCmd::Logout { provider: pid });
            }
            let (provider, _) = resolve_login_pick(first, None)?;
            Ok(ParsedAuthCmd::Logout { provider })
        }
        "/login" => {
            let Some(first) = first.as_deref() else {
                return Err("pick a provider".to_string());
            };
            let (provider, mode) = if is_kind_word(first) {
                resolve_login_pick(second.as_deref().unwrap_or("anthropic"), Some(first))?
            } else {
                resolve_login_pick(first, second.as_deref())?
            };
            Ok(ParsedAuthCmd::Login { provider, mode })
        }
        _ => Err(format!("unknown command: {line}")),
    }
}

pub fn run_logout(auth_store: &AuthStore, provider: ProviderId) -> Result<String, String> {
    let discarded = auth_store.modify_provider(provider, true, |_| None)?;
    if discarded {
        Ok(format!(
            "logged out {} (discarded unreadable auth file)",
            provider.as_str()
        ))
    } else {
        Ok(format!("logged out {}", provider.as_str()))
    }
}

pub fn spawn_browser(url: &str) {
    #[cfg(target_os = "macos")]
    let _ = Command::new("open")
        .arg(url)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn();
    #[cfg(not(target_os = "macos"))]
    let _ = Command::new("xdg-open")
        .arg(url)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn();
}

fn sleep_or_cancel(dur: Duration, cancel: &AtomicBool) -> bool {
    let deadline = Instant::now() + dur;
    while Instant::now() < deadline {
        if cancel.load(Ordering::Relaxed) {
            return false;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    !cancel.load(Ordering::Relaxed)
}

fn bind_oauth_callback_listener(port: u16) -> Result<TcpListener, String> {
    let listener = TcpListener::bind(("127.0.0.1", port))
        .map_err(|e| format!("failed to bind callback on 127.0.0.1:{port}: {e}"))?;
    listener
        .set_nonblocking(true)
        .map_err(|e| format!("failed to configure callback listener: {e}"))?;
    Ok(listener)
}

fn accept_oauth_callback(
    listener: TcpListener,
    port: u16,
    expected_path: &str,
    expected_state: Option<&str>,
    cancel: &AtomicBool,
) -> Result<String, String> {
    let deadline = Instant::now() + Duration::from_secs(180);

    while Instant::now() < deadline {
        if cancel.load(Ordering::Relaxed) {
            return Err("login cancelled".to_string());
        }
        match listener.accept() {
            Ok((mut stream, _)) => {
                let mut buf = [0u8; 4096];
                let n = stream.read(&mut buf).unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]);
                let first_line = req.lines().next().unwrap_or("");
                let target = first_line.split_whitespace().nth(1).unwrap_or("/");
                let full = format!("http://127.0.0.1:{port}{target}");
                if let Ok(parsed) = url::Url::parse(&full)
                    && parsed.path() == expected_path
                {
                    let mut code = None;
                    let mut state = None;
                    let mut oauth_error = None;
                    let mut oauth_error_desc = None;
                    for (k, v) in parsed.query_pairs() {
                        if k == "code" {
                            code = Some(v.into_owned());
                        } else if k == "state" {
                            state = Some(v.into_owned());
                        } else if k == "error" {
                            oauth_error = Some(v.into_owned());
                        } else if k == "error_description" {
                            oauth_error_desc = Some(v.into_owned());
                        }
                    }
                    let state_ok = expected_state.is_none_or(|exp| state.as_deref() == Some(exp));
                    let body = if code.is_some() && state_ok {
                        "<html><body><h3>Login complete. You can close this window.</h3></body></html>"
                    } else {
                        "<html><body><h3>Login callback rejected.</h3></body></html>"
                    };
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        body.len(),
                        body
                    );
                    let _ = stream.write_all(resp.as_bytes());
                    if let Some(c) = code
                        && state_ok
                    {
                        return Ok(c);
                    }
                    if let Some(err) = oauth_error {
                        return Err(match oauth_error_desc.filter(|d| !d.trim().is_empty()) {
                            Some(desc) => format!("OAuth callback returned error: {err} ({desc})"),
                            None => format!("OAuth callback returned error: {err}"),
                        });
                    }
                    return Err("OAuth callback missing code or mismatched state".to_string());
                }
            }
            Err(e) if e.kind() == ErrorKind::WouldBlock => {
                std::thread::sleep(Duration::from_millis(80));
            }
            Err(e) => return Err(format!("OAuth callback accept error: {e}")),
        }
    }
    Err("OAuth login timed out waiting for browser callback".to_string())
}

fn wait_for_oauth_callback(
    port: u16,
    expected_path: &str,
    expected_state: Option<&str>,
    cancel: &AtomicBool,
) -> Result<String, String> {
    let listener = bind_oauth_callback_listener(port)?;
    accept_oauth_callback(listener, port, expected_path, expected_state, cancel)
}

fn finish_mistral_oidc_login(auth_path: &Path, val: &Value) -> Result<String, String> {
    let tok = parse_mistral_oidc_token(val, now_ms(), true, None, None)?;
    let (org_id, ws_id) = discover_mistral_oidc_tenant(&tok.access, |k| std::env::var(k).ok())?;
    let mut extra = BTreeMap::new();
    extra.insert("organizationId".into(), Value::String(org_id));
    if let Some(ws) = ws_id {
        extra.insert("workspaceId".into(), Value::String(ws));
    }
    persist_oauth(auth_path, ProviderId::Mistral, &tok, extra)?;
    Ok("logged in mistral".to_string())
}

fn run_mistral_device_flow(
    auth_path: &Path,
    cancel: &AtomicBool,
    on_status: &dyn Fn(String),
) -> Result<String, String> {
    let prompt = request_mistral_device_code()?;
    on_status(format!(
        "Open {} and enter code: {}",
        prompt.verification_uri, prompt.user_code
    ));
    let token_endpoint = token_url(ProviderId::Mistral);
    let mut interval_ms = prompt.interval_ms;
    let expires_at = Instant::now() + Duration::from_millis(prompt.expires_ms);
    while Instant::now() < expires_at {
        if !sleep_or_cancel(Duration::from_millis(interval_ms), cancel) {
            return Err("login cancelled".to_string());
        }
        let (st, val) = post_form_json(
            &token_endpoint,
            &[
                ("grant_type", MISTRAL_DEVICE_GRANT),
                ("device_code", &prompt.device_code),
                ("client_id", MISTRAL_CLIENT_ID),
            ],
        )?;
        if st == 429 {
            interval_ms = interval_ms.saturating_add(5_000);
            continue;
        }
        if let Some(dev) = parse_device_token(&val) {
            match dev.error.as_deref() {
                Some("authorization_pending") => continue,
                Some("slow_down") => {
                    interval_ms = interval_ms.saturating_add(5_000);
                    continue;
                }
                Some(other) => return Err(format!("Mistral login error: {other}")),
                None => {}
            }
        }
        if (200..300).contains(&st) {
            return finish_mistral_oidc_login(auth_path, &val);
        }
        return Err(format!("Mistral device token failed (HTTP {st})"));
    }
    Err("Mistral device authorization expired".to_string())
}

pub fn run_oauth_login_flow(
    auth_path: &Path,
    provider: ProviderId,
    mode: LoginMode,
    cancel: &AtomicBool,
    on_status: &dyn Fn(String),
) -> Result<String, String> {
    if provider == ProviderId::Anthropic {
        return Err(ANTHROPIC_SUBSCRIPTION_LOGIN_REMOVED.to_string());
    }
    if let AuthReadResult::Corrupt(_) = AuthStore::new(auth_path).read() {
        return Err(format!(
            "auth file is unreadable: {} — run /logout {} to discard it and start over",
            auth_path.display(),
            provider.as_str()
        ));
    }

    match provider {
        ProviderId::GithubCopilot => {
            let prompt = request_github_device_code()?;
            on_status(format!(
                "Open {} and enter code: {}",
                prompt.verification_uri, prompt.user_code
            ));
            let token_endpoint = test_loopback_override("SELT_TEST_TOKEN_URL")
                .unwrap_or_else(|| GITHUB_ACCESS_TOKEN_URL.to_string());
            let mut interval_ms = prompt.interval_ms;
            let expires_at = Instant::now() + Duration::from_millis(prompt.expires_ms);
            while Instant::now() < expires_at {
                if !sleep_or_cancel(Duration::from_millis(interval_ms), cancel) {
                    return Err("login cancelled".to_string());
                }
                let (st, val) = post_json_body(
                    &token_endpoint,
                    &serde_json::json!({
                        "client_id": GITHUB_COPILOT_CLIENT_ID,
                        "device_code": prompt.device_code,
                        "grant_type": GITHUB_DEVICE_GRANT
                    }),
                    &[("user-agent", COPILOT_USER_AGENT)],
                )?;
                if !(200..300).contains(&st) {
                    return Err(format!("GitHub device token failed (HTTP {st})"));
                }
                if let Some(parsed) = parse_device_token(&val) {
                    if let Some(access) = parsed.access_token {
                        let session = exchange_github_copilot_token(&access)?;
                        let mut extra = BTreeMap::new();
                        extra.insert("apiUrl".into(), Value::String(session.api_url));
                        let tok = crate::oauth::ParsedOauthToken {
                            access: session.access,
                            refresh: access,
                            expires_at: session.expires_at,
                        };
                        persist_oauth(auth_path, ProviderId::GithubCopilot, &tok, extra)?;
                        return Ok("logged in github-copilot".to_string());
                    }
                    match parsed.error.as_deref() {
                        Some("authorization_pending") => continue,
                        Some("slow_down") => {
                            interval_ms = interval_ms.saturating_add(5_000);
                            continue;
                        }
                        Some(other) => return Err(format!("GitHub login error: {other}")),
                        None => {}
                    }
                }
            }
            Err("GitHub device authorization expired".to_string())
        }
        ProviderId::Xai => {
            let prompt = request_xai_device_code()?;
            on_status(format!(
                "Open {} and enter code: {}",
                prompt.verification_uri, prompt.user_code
            ));
            let token_endpoint = test_loopback_override("SELT_TEST_TOKEN_URL")
                .unwrap_or_else(|| XAI_TOKEN_URL.to_string());
            let mut interval_ms = prompt.interval_ms;
            let expires_at = Instant::now() + Duration::from_millis(prompt.expires_ms);
            while Instant::now() < expires_at {
                if !sleep_or_cancel(
                    Duration::from_millis(interval_ms.saturating_add(XAI_POLL_MARGIN_MS)),
                    cancel,
                ) {
                    return Err("login cancelled".to_string());
                }
                let (st, val) = post_form_json(
                    &token_endpoint,
                    &[
                        ("grant_type", XAI_DEVICE_GRANT),
                        ("device_code", &prompt.device_code),
                        ("client_id", XAI_CLIENT_ID),
                    ],
                )?;
                if (200..300).contains(&st)
                    && let Ok(tok) = parse_oauth_token(&val, now_ms(), false)
                {
                    persist_oauth(auth_path, ProviderId::Xai, &tok, BTreeMap::new())?;
                    return Ok("logged in xai".to_string());
                }
                if let Some(dev) = parse_device_token(&val) {
                    match dev.error.as_deref() {
                        Some("authorization_pending") => continue,
                        Some("slow_down") => {
                            interval_ms = interval_ms.saturating_add(XAI_SLOW_DOWN_MS);
                            continue;
                        }
                        Some(other) => return Err(format!("xAI login error: {other}")),
                        None => {}
                    }
                }
            }
            Err("xAI device authorization expired".to_string())
        }
        ProviderId::OpenAiCodex => {
            let pkce = generate_pkce();
            let state = Uuid::new_v4().simple().to_string();
            let redirect_uri = format!(
                "http://localhost:{OPENAI_CODEX_REDIRECT_PORT}{OPENAI_CODEX_REDIRECT_PATH}"
            );
            let q = form_urlencoded::Serializer::new(String::new())
                .extend_pairs([
                    ("response_type", "code"),
                    ("client_id", OPENAI_CODEX_CLIENT_ID),
                    ("redirect_uri", redirect_uri.as_str()),
                    ("scope", OPENAI_CODEX_SCOPES),
                    ("code_challenge", pkce.challenge.as_str()),
                    ("code_challenge_method", "S256"),
                    ("state", state.as_str()),
                ])
                .finish();
            let auth_url = format!("{OPENAI_CODEX_AUTHORIZE}?{q}");
            on_status(format!("Opening browser for OpenAI Codex: {auth_url}"));
            spawn_browser(&auth_url);
            let code = wait_for_oauth_callback(
                OPENAI_CODEX_REDIRECT_PORT,
                OPENAI_CODEX_REDIRECT_PATH,
                Some(&state),
                cancel,
            )?;
            let (st, val) = post_form_json(
                &token_url(ProviderId::OpenAiCodex),
                &[
                    ("grant_type", "authorization_code"),
                    ("code", &code),
                    ("redirect_uri", &redirect_uri),
                    ("client_id", OPENAI_CODEX_CLIENT_ID),
                    ("code_verifier", &pkce.verifier),
                ],
            )?;
            if !(200..300).contains(&st) {
                return Err(format!("OpenAI Codex token exchange failed (HTTP {st})"));
            }
            let tok = parse_oauth_token(&val, now_ms(), true)?;
            let mut extra = BTreeMap::new();
            if let Some(id_tok) = val
                .get("id_token")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                extra.insert("idToken".into(), Value::String(id_tok.to_string()));
            }
            persist_oauth(auth_path, ProviderId::OpenAiCodex, &tok, extra)?;
            Ok("logged in openai-codex".to_string())
        }
        ProviderId::Mistral => {
            if mode == LoginMode::Device {
                return run_mistral_device_flow(auth_path, cancel, on_status);
            }
            let listener = match bind_oauth_callback_listener(MISTRAL_REDIRECT_PORT) {
                Ok(listener) => listener,
                Err(bind_err) => {
                    on_status(format!(
                        "Local callback port {MISTRAL_REDIRECT_PORT} unavailable ({bind_err}); falling back to Mistral device login..."
                    ));
                    return run_mistral_device_flow(auth_path, cancel, on_status);
                }
            };
            let pkce = generate_pkce();
            let state = Uuid::new_v4().simple().to_string();
            let nonce = Uuid::new_v4().simple().to_string();
            let redirect_uri =
                format!("http://127.0.0.1:{MISTRAL_REDIRECT_PORT}{MISTRAL_REDIRECT_PATH}");
            let q = form_urlencoded::Serializer::new(String::new())
                .extend_pairs([
                    ("response_type", "code"),
                    ("client_id", MISTRAL_CLIENT_ID),
                    ("redirect_uri", redirect_uri.as_str()),
                    ("scope", MISTRAL_SCOPES),
                    ("audience", MISTRAL_AUDIENCE),
                    ("code_challenge", pkce.challenge.as_str()),
                    ("code_challenge_method", "S256"),
                    ("state", state.as_str()),
                    ("nonce", nonce.as_str()),
                ])
                .finish();
            let auth_url = format!("{MISTRAL_AUTHORIZE}?{q}");
            on_status(format!("Opening browser for Mistral AI: {auth_url}"));
            spawn_browser(&auth_url);
            let code = accept_oauth_callback(
                listener,
                MISTRAL_REDIRECT_PORT,
                MISTRAL_REDIRECT_PATH,
                Some(&state),
                cancel,
            )?;
            let (st, val) = post_form_json(
                &token_url(ProviderId::Mistral),
                &[
                    ("grant_type", "authorization_code"),
                    ("code", &code),
                    ("redirect_uri", &redirect_uri),
                    ("client_id", MISTRAL_CLIENT_ID),
                    ("code_verifier", &pkce.verifier),
                ],
            )?;
            if !(200..300).contains(&st) {
                return Err(format!("Mistral token exchange failed (HTTP {st})"));
            }
            finish_mistral_oidc_login(auth_path, &val)
        }
        ProviderId::OpenRouter => {
            let pkce = generate_pkce();
            let redirect_uri = format!("http://127.0.0.1:{OPENROUTER_REDIRECT_PORT}/callback");
            let q = form_urlencoded::Serializer::new(String::new())
                .extend_pairs([
                    ("callback_url", redirect_uri.as_str()),
                    ("code_challenge", pkce.challenge.as_str()),
                    ("code_challenge_method", "S256"),
                ])
                .finish();
            let auth_url = format!("{OPENROUTER_AUTHORIZE}?{q}");
            on_status(format!("Opening browser for OpenRouter: {auth_url}"));
            spawn_browser(&auth_url);
            let code =
                wait_for_oauth_callback(OPENROUTER_REDIRECT_PORT, "/callback", None, cancel)?;
            let (st, val) = post_json_body(
                &token_url(ProviderId::OpenRouter),
                &serde_json::json!({
                    "code": code,
                    "code_verifier": pkce.verifier,
                    "code_challenge_method": "S256"
                }),
                &[],
            )?;
            if !(200..300).contains(&st) {
                return Err(format!("OpenRouter key exchange failed (HTTP {st})"));
            }
            let key = val
                .get("key")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| "OpenRouter response missing key".to_string())?;
            persist_api_key(auth_path, ProviderId::OpenRouter, key)?;
            Ok("logged in openrouter".to_string())
        }
        _ => Err(format!("{} has no OAuth login", provider.as_str())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use std::sync::atomic::AtomicU64;

    static SEQ: AtomicU64 = AtomicU64::new(0);

    fn temp_path() -> PathBuf {
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("selt-auth-flow-{}-{n}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        dir.join("auth.json")
    }

    #[test]
    fn parses_auth_commands_and_aliases() {
        assert_eq!(
            parse_auth_command("/login openai oauth"),
            Ok(ParsedAuthCmd::Login {
                provider: ProviderId::OpenAiCodex,
                mode: LoginMode::Browser
            })
        );
        assert_eq!(
            parse_auth_command("/login key openai"),
            Ok(ParsedAuthCmd::Login {
                provider: ProviderId::OpenAi,
                mode: LoginMode::Key
            })
        );
        assert_eq!(
            parse_auth_command("/logout openai oauth"),
            Ok(ParsedAuthCmd::Logout {
                provider: ProviderId::OpenAiCodex
            })
        );
        assert!(
            parse_auth_command("/login anthropic oauth")
                .unwrap_err()
                .contains("anthropic subscription login")
        );
        assert_eq!(
            parse_auth_command("/login mistral"),
            Ok(ParsedAuthCmd::Login {
                provider: ProviderId::Mistral,
                mode: LoginMode::Browser
            })
        );
        assert_eq!(
            parse_auth_command("/login mistral oauth"),
            Ok(ParsedAuthCmd::Login {
                provider: ProviderId::Mistral,
                mode: LoginMode::Browser
            })
        );
        assert_eq!(
            parse_auth_command("/login mistral device"),
            Ok(ParsedAuthCmd::Login {
                provider: ProviderId::Mistral,
                mode: LoginMode::Device
            })
        );
        assert_eq!(
            parse_auth_command("/login mistral key"),
            Ok(ParsedAuthCmd::Login {
                provider: ProviderId::Mistral,
                mode: LoginMode::Key
            })
        );
        assert_eq!(
            parse_auth_command("/login alibaba"),
            Ok(ParsedAuthCmd::Login {
                provider: ProviderId::AlibabaCodingPlan,
                mode: LoginMode::Key
            })
        );
        assert_eq!(
            parse_auth_command("/login alibaba-coding-plan"),
            Ok(ParsedAuthCmd::Login {
                provider: ProviderId::AlibabaCodingPlan,
                mode: LoginMode::Key
            })
        );
        assert!(
            parse_auth_command("/login alibaba-coding-plan oauth")
                .unwrap_err()
                .contains("has no oauth login")
        );
        assert_eq!(
            parse_auth_command("/logout mistral"),
            Ok(ParsedAuthCmd::Logout {
                provider: ProviderId::Mistral
            })
        );
        assert_eq!(
            parse_auth_command("/logout alibaba"),
            Ok(ParsedAuthCmd::Logout {
                provider: ProviderId::AlibabaCodingPlan
            })
        );
        assert!(login_picker_items("/login").len() >= 15);
    }

    #[test]
    fn logout_repairs_corrupt_auth_file() {
        let path = temp_path();
        std::fs::write(&path, "{bad json").unwrap();
        let store = AuthStore::new(path);
        let msg = run_logout(&store, ProviderId::OpenAi).unwrap();
        assert!(msg.contains("discarded unreadable auth file"));
        assert!(matches!(store.read(), AuthReadResult::Ok(_)));
    }
}
