//! HTTP streaming provider client with retry, cancellation, and cache-marker fallback.

use std::collections::BTreeMap;
use std::io::{BufReader, Read as _};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde_json::Value;
use ureq::Agent;
use uuid::Uuid;

use crate::auth::{AuthStore, CredentialSource};
use crate::cache::{strip_anthropic_cache_markers, strip_responses_cache_fields};
use crate::cache_policy::{
    CacheCapabilityGate, CacheFeature, CacheRole, CapabilityStatus, is_anthropic_probed_relay,
};
use crate::models::{
    is_include_encrypted_reasoning_rejected, is_reasoning_effort_rejected,
    strip_reasoning_effort_from_body,
};
use crate::protocol::sse::SseReader;
use crate::protocol::wire::{
    ModelResponse, StreamAccumulator, StreamDelta, TurnRequestParams, build_request_body,
};
use crate::providers::{
    HeaderOptions, ProviderId, ProviderProtocol, encode_mistral_tenant, protocol_endpoint,
    provider_headers,
};
use crate::retry::{
    is_retryable_network_error, is_retryable_stream_error, jitter_retry_delay, retry_delay,
    stream_error_retry_status,
};

/// Abstract transport trait enabling deterministic loopback mocks and live HTTP streaming.
pub trait ProviderTransport: Send + Sync {
    fn stream_turn(
        &self,
        params: &TurnRequestParams<'_>,
        cancel: &AtomicBool,
        on_delta: &mut dyn FnMut(StreamDelta),
    ) -> Result<ModelResponse, String>;

    fn cache_gate(&self) -> Option<&CacheCapabilityGate> {
        None
    }

    fn base_url(&self) -> Option<&str> {
        None
    }
}

#[derive(Debug)]
struct AuthRefreshState {
    store: AuthStore,
    env_name: Option<String>,
    account_id: Option<String>,
    expires_at: Mutex<Option<u64>>,
}

#[derive(Debug)]
struct ClientAuthCredentials {
    token: Option<String>,
    env_name: Option<String>,
    account_id: Option<String>,
    base_headers: BTreeMap<String, String>,
}

const PROTOCOL_MANAGED_HEADERS: [&str; 14] = [
    "authorization",
    "x-api-key",
    "x-goog-api-key",
    "anthropic-version",
    "content-type",
    "session-id",
    "x-client-request-id",
    "x-codex-turn-state",
    "x-grok-conv-id",
    "x-session-id",
    "x-opencode-session",
    "chatgpt-account-id",
    "x-external-organization-id",
    "x-external-workspace-id",
];

fn lookup_header_ci<'a>(headers: &'a BTreeMap<String, String>, name: &str) -> Option<&'a str> {
    headers
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case(name))
        .map(|(_, v)| v.as_str())
}

fn extract_credentials_from_headers(
    provider: ProviderId,
    headers: &BTreeMap<String, String>,
) -> (Option<String>, Option<String>, Option<String>) {
    let mut env_name = None;
    let token = if let Some(auth) = lookup_header_ci(headers, "authorization") {
        let trimmed = auth.trim();
        let bearer = trimmed
            .strip_prefix("Bearer ")
            .or_else(|| trimmed.strip_prefix("bearer "))
            .map(str::trim)
            .filter(|s| !s.is_empty());
        if bearer.is_some() && provider == ProviderId::Anthropic {
            env_name = Some("ANTHROPIC_AUTH_TOKEN".to_string());
        }
        bearer.map(ToString::to_string)
    } else {
        None
    }
    .or_else(|| {
        lookup_header_ci(headers, "x-api-key")
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToString::to_string)
    })
    .or_else(|| {
        lookup_header_ci(headers, "x-goog-api-key")
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToString::to_string)
    });
    let account_id = if provider == ProviderId::Mistral {
        lookup_header_ci(headers, "x-external-organization-id").and_then(|org| {
            let ws = lookup_header_ci(headers, "x-external-workspace-id");
            encode_mistral_tenant(org, ws)
        })
    } else {
        lookup_header_ci(headers, "chatgpt-account-id")
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToString::to_string)
    };
    (token, env_name, account_id)
}

#[derive(Debug)]
pub struct UreqProviderClient {
    agent: Agent,
    provider: ProviderId,
    initial_base_url: String,
    base_url: Mutex<String>,
    creds: Mutex<ClientAuthCredentials>,
    cache_gate: Arc<CacheCapabilityGate>,
    codex_turn_state: Mutex<Option<String>>,
    auth_refresh: Option<AuthRefreshState>,
}

impl UreqProviderClient {
    pub fn new(provider: ProviderId, base_url: String, headers: BTreeMap<String, String>) -> Self {
        let config = Agent::config_builder()
            .http_status_as_error(false)
            .timeout_connect(Some(Duration::from_secs(15)))
            .timeout_recv_response(Some(Duration::from_secs(120)))
            .timeout_recv_body(Some(Duration::from_secs(900)))
            .build();
        let (token, env_name, account_id) = extract_credentials_from_headers(provider, &headers);
        Self {
            agent: config.new_agent(),
            provider,
            initial_base_url: base_url.clone(),
            base_url: Mutex::new(base_url),
            creds: Mutex::new(ClientAuthCredentials {
                token,
                env_name,
                account_id,
                base_headers: headers,
            }),
            cache_gate: Arc::new(CacheCapabilityGate::new()),
            codex_turn_state: Mutex::new(None),
            auth_refresh: None,
        }
    }

    pub fn with_cache_gate(mut self, gate: Arc<CacheCapabilityGate>) -> Self {
        self.cache_gate = gate;
        self
    }

    pub fn with_auth_refresh(
        mut self,
        store: AuthStore,
        env_name: Option<String>,
        _session_id: Option<String>,
        _protocol: ProviderProtocol,
        account_id: Option<String>,
        expires_at: Option<u64>,
    ) -> Self {
        if let Ok(mut creds) = self.creds.lock() {
            if creds.env_name.is_none() {
                creds.env_name = env_name.clone();
            }
            if creds.account_id.is_none() {
                creds.account_id = account_id.clone();
            }
        }
        self.auth_refresh = Some(AuthRefreshState {
            store,
            env_name,
            account_id,
            expires_at: Mutex::new(expires_at),
        });
        self
    }

    pub fn current_base_url(&self) -> String {
        self.base_url
            .lock()
            .map(|g| g.clone())
            .unwrap_or_else(|_| self.initial_base_url.clone())
    }

    fn build_request_headers(&self, params: &TurnRequestParams<'_>) -> BTreeMap<String, String> {
        let Ok(creds) = self.creds.lock() else {
            return BTreeMap::new();
        };
        let Some(ref token) = creds.token else {
            return creds.base_headers.clone();
        };
        let session_id = params
            .cache_identity
            .map(|c| c.key.clone())
            .filter(|s| !s.is_empty());
        let mut req_headers = provider_headers(
            self.provider,
            token,
            &HeaderOptions {
                env_name: creds.env_name.clone(),
                account_id: creds.account_id.clone(),
                session_id,
                protocol: Some(params.protocol),
                codex_turn_state: None,
            },
        );
        for (k, v) in &creds.base_headers {
            if !PROTOCOL_MANAGED_HEADERS
                .iter()
                .any(|m| k.eq_ignore_ascii_case(m))
                && !req_headers.keys().any(|rk| rk.eq_ignore_ascii_case(k))
            {
                req_headers.insert(k.clone(), v.clone());
            }
        }
        req_headers
    }

    fn maybe_refresh_oauth(&self, force: bool) -> bool {
        let Some(ref state) = self.auth_refresh else {
            return false;
        };
        let now_ms = current_time_ms();
        if !force {
            let exp = state.expires_at.lock().ok().and_then(|g| *g);
            if exp.is_none_or(|e| now_ms < e) {
                return false;
            }
        }
        let Ok(resolved) = state.store.resolve_or_refresh_credential(
            self.provider,
            |k| std::env::var(k).ok(),
            force,
        ) else {
            return false;
        };
        let mut changed = false;
        if let Ok(mut guard) = self.base_url.lock()
            && !resolved.base_url.is_empty()
            && *guard != resolved.base_url
        {
            *guard = resolved.base_url.clone();
            changed = true;
        }
        if let Ok(mut creds) = self.creds.lock() {
            if creds.token.as_deref() != Some(resolved.token.as_str()) {
                changed = true;
            }
            creds.token = Some(resolved.token);
            if resolved.env_name.is_some() {
                creds.env_name = resolved.env_name;
            } else if creds.env_name.is_none() {
                creds.env_name = state.env_name.clone();
            }
            if resolved.source != CredentialSource::Oauth {
                creds.account_id = resolved.account_id;
            } else if resolved.account_id.is_some() {
                creds.account_id = resolved.account_id;
            } else if creds.account_id.is_none() {
                creds.account_id = state.account_id.clone();
            }
        }
        if let Ok(mut guard) = state.expires_at.lock() {
            *guard = resolved.expires_at;
        }
        resolved.source == CredentialSource::Oauth || changed
    }
}

impl ProviderTransport for UreqProviderClient {
    fn cache_gate(&self) -> Option<&CacheCapabilityGate> {
        Some(&self.cache_gate)
    }

    fn base_url(&self) -> Option<&str> {
        Some(&self.initial_base_url)
    }

    fn stream_turn(
        &self,
        params: &TurnRequestParams<'_>,
        cancel: &AtomicBool,
        on_delta: &mut dyn FnMut(StreamDelta),
    ) -> Result<ModelResponse, String> {
        self.maybe_refresh_oauth(false);

        let initial_url = self.current_base_url();
        let mut body = build_request_body(params);
        if params.protocol == ProviderProtocol::AnthropicMessages
            && self
                .cache_gate
                .observe(
                    self.provider,
                    params.protocol,
                    &initial_url,
                    params.model,
                    CacheFeature::AnthropicCacheControl,
                )
                .status
                == CapabilityStatus::Rejected
        {
            body = strip_anthropic_cache_markers(&body);
        }
        if self
            .cache_gate
            .observe(
                self.provider,
                params.protocol,
                &initial_url,
                params.model,
                CacheFeature::ReasoningEffort,
            )
            .status
            == CapabilityStatus::Rejected
            && let Some(stripped) = strip_reasoning_effort_from_body(&body, params.protocol)
        {
            body = stripped;
        }

        let mut body_bytes = serde_json::to_vec(&body)
            .map_err(|e| format!("failed to serialize request body: {e}"))?;

        let is_main_turn = params
            .cache_identity
            .is_some_and(|c| c.role == CacheRole::Main);

        let mut attempt = 0usize;
        let mut stripped_markers_once = false;
        let mut stripped_options_once = false;
        let mut stripped_bp_once = false;
        let mut stripped_key_once = false;
        let mut stripped_reasoning_content_once = false;
        let mut stripped_effort_once = false;
        let mut stripped_include_once = false;
        let mut refreshed_401_once = false;
        loop {
            if cancel.load(Ordering::Relaxed) {
                return Err("request aborted".to_string());
            }

            let active_base_url = self.current_base_url();
            let endpoint = protocol_endpoint(&active_base_url, params.model, params.protocol, true);
            let req_headers = self.build_request_headers(params);
            let mut req = self.agent.post(&endpoint);
            if !req_headers
                .keys()
                .any(|k| k.eq_ignore_ascii_case("content-type"))
            {
                req = req.header("content-type", "application/json");
            }
            if !req_headers.keys().any(|k| k.eq_ignore_ascii_case("accept")) {
                req = req.header("accept", "text/event-stream");
            }
            for (k, v) in &req_headers {
                req = req.header(k.as_str(), v.as_str());
            }
            if self.provider == ProviderId::OpenAiCodex
                && is_main_turn
                && !req_headers
                    .keys()
                    .any(|k| k.eq_ignore_ascii_case("x-codex-turn-state"))
                && let Some(ts) = self.codex_turn_state.lock().ok().and_then(|g| g.clone())
            {
                req = req.header("x-codex-turn-state", ts.as_str());
            }

            match req.send(&body_bytes[..]) {
                Ok(resp) => {
                    let status = resp.status().as_u16();
                    let resp_headers = collect_response_headers(resp.headers());
                    if (200..300).contains(&status) {
                        if self.provider == ProviderId::OpenAiCodex
                            && is_main_turn
                            && let Some(ts) = resp_headers
                                .get("x-codex-turn-state")
                                .filter(|s| !s.is_empty())
                            && let Ok(mut guard) = self.codex_turn_state.lock()
                        {
                            *guard = Some(ts.clone());
                        }
                        let reader = BufReader::new(resp.into_body().into_reader());
                        let mut sse = SseReader::new(reader);
                        let mut acc = StreamAccumulator::new(params.protocol);
                        let mut stream_err: Option<String> = None;
                        let mut emitted_any_delta = false;
                        {
                            let mut tracking_on_delta = |delta: StreamDelta| {
                                emitted_any_delta = true;
                                on_delta(delta);
                            };
                            loop {
                                match sse.next_frame() {
                                    Ok(Some(frame)) => {
                                        if cancel.load(Ordering::Relaxed) {
                                            return Err("request aborted".to_string());
                                        }
                                        if let Err(err) = acc.feed(&frame, &mut tracking_on_delta) {
                                            stream_err = Some(err);
                                            break;
                                        }
                                    }
                                    Ok(None) => break,
                                    Err(err) => {
                                        stream_err = Some(err);
                                        break;
                                    }
                                }
                            }
                        }
                        let salvaged = acc.salvage_blocks();
                        if let Some(err) = stream_err {
                            if !emitted_any_delta
                                && salvaged.is_empty()
                                && is_retryable_stream_error(&err)
                                && let Some(delay) = retry_delay(
                                    stream_error_retry_status(&err),
                                    &BTreeMap::new(),
                                    attempt,
                                )
                            {
                                attempt += 1;
                                sleep_cancellable(
                                    jitter_retry_delay(delay, random_unit_f64()),
                                    cancel,
                                )?;
                                continue;
                            }
                            if !salvaged.is_empty() && !cancel.load(Ordering::Relaxed) {
                                let partial = acc.finish();
                                return Ok(ModelResponse {
                                    blocks: salvaged,
                                    stop_reason: crate::protocol::wire::StopReason::Other(
                                        "stream_interrupted".to_string(),
                                    ),
                                    usage: partial.usage,
                                });
                            }
                            return Err(err);
                        }
                        let salvaged_usage = acc.usage;
                        match acc.finish_checked(sse.saw_done()) {
                            Ok(done) => return Ok(done),
                            Err(err) => {
                                if !emitted_any_delta
                                    && salvaged.is_empty()
                                    && let Some(delay) = retry_delay(503, &BTreeMap::new(), attempt)
                                {
                                    attempt += 1;
                                    sleep_cancellable(
                                        jitter_retry_delay(delay, random_unit_f64()),
                                        cancel,
                                    )?;
                                    continue;
                                }
                                if !salvaged.is_empty() && !cancel.load(Ordering::Relaxed) {
                                    return Ok(ModelResponse {
                                        blocks: salvaged,
                                        stop_reason: crate::protocol::wire::StopReason::Other(
                                            "stream_interrupted".to_string(),
                                        ),
                                        usage: salvaged_usage,
                                    });
                                }
                                return Err(err);
                            }
                        }
                    }

                    let mut err_text = String::new();
                    let _ = resp
                        .into_body()
                        .into_reader()
                        .take(16 * 1024)
                        .read_to_string(&mut err_text);

                    if status == 401 && !refreshed_401_once && self.maybe_refresh_oauth(true) {
                        refreshed_401_once = true;
                        continue;
                    }

                    // Only strip Anthropic cache_control on probed relays (never direct Anthropic).
                    if status == 400
                        && params.protocol == ProviderProtocol::AnthropicMessages
                        && is_anthropic_probed_relay(self.provider, &active_base_url)
                        && !stripped_markers_once
                        && err_text.to_ascii_lowercase().contains("cache_control")
                    {
                        stripped_markers_once = true;
                        self.cache_gate.record_rejected(
                            self.provider,
                            params.protocol,
                            &active_base_url,
                            params.model,
                            CacheFeature::AnthropicCacheControl,
                            &err_text,
                        );
                        body = strip_anthropic_cache_markers(&body);
                        body_bytes = serde_json::to_vec(&body)
                            .map_err(|e| format!("failed to serialize request body: {e}"))?;
                        continue;
                    }

                    // Completions `reasoning_content` fallback on HTTP 400.
                    if status == 400
                        && params.protocol == ProviderProtocol::OpenAiCompletions
                        && !stripped_reasoning_content_once
                        && err_text.to_ascii_lowercase().contains("reasoning_content")
                        && let Some(next_body) = strip_completions_reasoning_content(&body)
                    {
                        stripped_reasoning_content_once = true;
                        body = next_body;
                        body_bytes = serde_json::to_vec(&body)
                            .map_err(|e| format!("failed to serialize request body: {e}"))?;
                        continue;
                    }

                    // Completions `prompt_cache_key` fallback on HTTP 400/422.
                    if matches!(status, 400 | 422)
                        && params.protocol == ProviderProtocol::OpenAiCompletions
                        && !stripped_key_once
                        && body.get("prompt_cache_key").is_some()
                    {
                        let (_, _, rej_key) = self.cache_gate.record_rejected_responses_fields(
                            self.provider,
                            params.protocol,
                            &active_base_url,
                            params.model,
                            false,
                            false,
                            true,
                            &err_text,
                        );
                        if rej_key {
                            stripped_key_once = true;
                            if let Some(obj) = body.as_object_mut() {
                                obj.remove("prompt_cache_key");
                            }
                            body_bytes = serde_json::to_vec(&body)
                                .map_err(|e| format!("failed to serialize request body: {e}"))?;
                            continue;
                        }
                    }

                    // Responses API cache field fallback on HTTP 400 (independent per-field flags).
                    if status == 400
                        && matches!(
                            params.protocol,
                            ProviderProtocol::OpenAiResponses
                                | ProviderProtocol::OpenAiCodexResponses
                        )
                    {
                        let present_options =
                            !stripped_options_once && body.get("prompt_cache_options").is_some();
                        let present_key =
                            !stripped_key_once && body.get("prompt_cache_key").is_some();
                        let present_bp = !stripped_bp_once
                            && body
                                .get("input")
                                .and_then(Value::as_array)
                                .is_some_and(|arr| {
                                    arr.iter().any(|item| {
                                        item.get("prompt_cache_breakpoint").is_some()
                                            || item
                                                .get("content")
                                                .and_then(Value::as_array)
                                                .is_some_and(|parts| {
                                                    parts.iter().any(|p| {
                                                        p.get("prompt_cache_breakpoint").is_some()
                                                    })
                                                })
                                            || item
                                                .get("output")
                                                .and_then(Value::as_array)
                                                .is_some_and(|parts| {
                                                    parts.iter().any(|p| {
                                                        p.get("prompt_cache_breakpoint").is_some()
                                                    })
                                                })
                                    })
                                });
                        let (rej_opt, rej_bp, rej_key) =
                            self.cache_gate.record_rejected_responses_fields(
                                self.provider,
                                params.protocol,
                                &active_base_url,
                                params.model,
                                present_options,
                                present_bp,
                                present_key,
                                &err_text,
                            );
                        let strip_opt = rej_opt
                            || (rej_bp
                                && body
                                    .pointer("/prompt_cache_options/mode")
                                    .and_then(Value::as_str)
                                    == Some("explicit"));
                        if strip_opt || rej_bp || rej_key {
                            if strip_opt {
                                stripped_options_once = true;
                            }
                            if rej_bp {
                                stripped_bp_once = true;
                            }
                            if rej_key {
                                stripped_key_once = true;
                            }
                            body = strip_responses_cache_fields(&body, strip_opt, rej_bp, rej_key);
                            body_bytes = serde_json::to_vec(&body)
                                .map_err(|e| format!("failed to serialize request body: {e}"))?;
                            continue;
                        }
                    }

                    // Strip Responses `include: ["reasoning.encrypted_content"]` on HTTP 400 rejection.
                    if status == 400
                        && matches!(
                            params.protocol,
                            ProviderProtocol::OpenAiResponses
                                | ProviderProtocol::OpenAiCodexResponses
                        )
                        && !stripped_include_once
                        && body.get("include").is_some()
                        && is_include_encrypted_reasoning_rejected(status, &err_text)
                    {
                        stripped_include_once = true;
                        if let Some(obj) = body.as_object_mut() {
                            obj.remove("include");
                        }
                        body_bytes = serde_json::to_vec(&body)
                            .map_err(|e| format!("failed to serialize request body: {e}"))?;
                        continue;
                    }

                    // Reasoning effort fallback on HTTP 400/422.
                    if matches!(status, 400 | 422)
                        && !stripped_effort_once
                        && is_reasoning_effort_rejected(status, &err_text)
                        && let Some(next_body) =
                            strip_reasoning_effort_from_body(&body, params.protocol)
                    {
                        stripped_effort_once = true;
                        self.cache_gate.record_rejected(
                            self.provider,
                            params.protocol,
                            &active_base_url,
                            params.model,
                            CacheFeature::ReasoningEffort,
                            &err_text,
                        );
                        body = next_body;
                        body_bytes = serde_json::to_vec(&body)
                            .map_err(|e| format!("failed to serialize request body: {e}"))?;
                        continue;
                    }

                    if let Some(delay) = retry_delay(status, &resp_headers, attempt) {
                        attempt += 1;
                        sleep_cancellable(jitter_retry_delay(delay, random_unit_f64()), cancel)?;
                        continue;
                    }

                    let preview: String = err_text.chars().take(400).collect();
                    return Err(format!(
                        "provider {} HTTP {}: {}",
                        self.provider.as_str(),
                        status,
                        preview.trim()
                    ));
                }
                Err(err) => {
                    let msg = err.to_string();
                    if is_retryable_network_error(&msg)
                        && let Some(delay) = retry_delay(503, &BTreeMap::new(), attempt)
                    {
                        attempt += 1;
                        sleep_cancellable(jitter_retry_delay(delay, random_unit_f64()), cancel)?;
                        continue;
                    }
                    return Err(format!(
                        "provider {} transport error: {msg}",
                        self.provider.as_str()
                    ));
                }
            }
        }
    }
}

fn strip_completions_reasoning_content(body: &Value) -> Option<Value> {
    let mut next = body.clone();
    let messages = next.get_mut("messages")?.as_array_mut()?;
    let mut changed = false;
    messages.retain_mut(|msg| {
        if let Some(obj) = msg.as_object_mut()
            && obj.remove("reasoning_content").is_some()
        {
            changed = true;
            let is_empty_assistant = obj.get("role").and_then(Value::as_str) == Some("assistant")
                && obj.get("content").is_none_or(Value::is_null)
                && obj.get("tool_calls").is_none();
            return !is_empty_assistant;
        }
        true
    });
    changed.then_some(next)
}

fn current_time_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

fn random_unit_f64() -> f64 {
    let bytes = Uuid::new_v4().into_bytes();
    let sample = u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
    (sample as f64) / (u32::MAX as f64)
}

fn collect_response_headers(map: &ureq::http::HeaderMap) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    for (k, v) in map {
        if let Ok(val) = v.to_str() {
            out.insert(k.as_str().to_ascii_lowercase(), val.to_string());
        }
    }
    out
}

fn sleep_cancellable(total_ms: u64, cancel: &AtomicBool) -> Result<(), String> {
    let mut remaining = total_ms;
    while remaining > 0 {
        if cancel.load(Ordering::Relaxed) {
            return Err("request aborted".to_string());
        }
        let step = remaining.min(50);
        std::thread::sleep(Duration::from_millis(step));
        remaining -= step;
    }
    Ok(())
}

/// Inspect provider wire payloads in tests or diagnostics without modifying headers.
pub fn parse_error_message(raw_json: &str) -> Option<String> {
    let val: Value = serde_json::from_str(raw_json).ok()?;
    val.pointer("/error/message")
        .or_else(|| val.get("message"))
        .and_then(Value::as_str)
        .map(ToString::to_string)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cache_policy::{CacheIdentity, cache_identity_for, cache_session_seed};
    use crate::models::{EffortControl, EffortLevel};
    use crate::projection::WireMessage;
    use crate::session::MessageRole;
    use serde_json::json;
    use std::io::{BufRead as _, Write as _};
    use std::net::TcpListener;
    use std::thread;

    fn read_http_request(
        stream: &mut std::net::TcpStream,
    ) -> (String, BTreeMap<String, String>, Value) {
        let mut reader = BufReader::new(stream.try_clone().unwrap());
        let mut req_line = String::new();
        let _ = reader.read_line(&mut req_line);
        let mut hdrs = BTreeMap::new();
        let mut content_len = 0usize;
        let mut line = String::new();
        loop {
            line.clear();
            let n = reader.read_line(&mut line).unwrap();
            if n == 0 || line == "\r\n" || line == "\n" {
                break;
            }
            if let Some((k, v)) = line.split_once(':') {
                let key = k.trim().to_ascii_lowercase();
                let val = v.trim().to_string();
                if key == "content-length" {
                    content_len = val.parse().unwrap_or(0);
                }
                hdrs.insert(key, val);
            }
        }
        let mut buf = vec![0u8; content_len];
        reader.read_exact(&mut buf).unwrap();
        let body = serde_json::from_slice(&buf).unwrap_or(Value::Null);
        (req_line, hdrs, body)
    }

    #[test]
    fn per_request_headers_switch_protocols_and_isolate_codex_turn_state() {
        // 1. OpenCodeZen initialized with GoogleGenerate headers switches cleanly to OpenAiResponses for summary.
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let seen_hdrs = Arc::new(Mutex::new(Vec::<BTreeMap<String, String>>::new()));
        let seen_srv = Arc::clone(&seen_hdrs);
        let srv = thread::spawn(move || {
            for idx in 0..2 {
                let (mut stream, _) = listener.accept().unwrap();
                let (_, hdrs, _) = read_http_request(&mut stream);
                seen_srv.lock().unwrap().push(hdrs);
                let sse = if idx == 0 {
                    "data: {\"candidates\":[{\"content\":{\"parts\":[{\"text\":\"ok\"}]},\"finishReason\":\"STOP\"}]}\n\n"
                } else {
                    "data: {\"type\":\"response.output_text.delta\",\"delta\":\"sum\"}\n\ndata: {\"type\":\"response.completed\",\"response\":{\"usage\":{\"input_tokens\":10,\"output_tokens\":2}}}\n\n"
                };
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    sse.len(),
                    sse
                );
                stream.write_all(resp.as_bytes()).unwrap();
            }
        });

        let init_headers = provider_headers(
            ProviderId::OpenCodeZen,
            "zen-secret",
            &HeaderOptions {
                protocol: Some(ProviderProtocol::GoogleGenerate),
                ..Default::default()
            },
        );
        let client = UreqProviderClient::new(
            ProviderId::OpenCodeZen,
            format!("http://{addr}"),
            init_headers,
        );
        let cancel = AtomicBool::new(false);
        let msgs = vec![WireMessage {
            role: MessageRole::User,
            content: json!("hi"),
        }];
        let main_ident = cache_identity_for(
            &cache_session_seed(Some("s1")),
            CacheRole::Main,
            ProviderId::OpenCodeZen,
            ProviderProtocol::GoogleGenerate,
            &format!("http://{addr}"),
        )
        .unwrap();
        let main_params = TurnRequestParams {
            provider: ProviderId::OpenCodeZen,
            protocol: ProviderProtocol::GoogleGenerate,
            model: "gemini-4-neon",
            system: "sys",
            messages: &msgs,
            tools: &[],
            max_tokens: 512,
            effort: EffortLevel::Medium,
            effort_control: EffortControl::ProviderDefault,
            session_id: "s1",
            include_anthropic_web_search: false,
            read_only: false,
            cache_identity: Some(&main_ident),
            anthropic_cache_markers: false,
            prompt_cache_key: false,
            prompt_cache_options: false,
            prompt_cache_breakpoints: false,
        };
        client
            .stream_turn(&main_params, &cancel, &mut |_| {})
            .unwrap();

        let summary_params = TurnRequestParams {
            protocol: ProviderProtocol::OpenAiResponses,
            model: "gpt-6-luna",
            cache_identity: None,
            ..main_params.clone()
        };
        client
            .stream_turn(&summary_params, &cancel, &mut |_| {})
            .unwrap();
        srv.join().unwrap();

        let hdrs = seen_hdrs.lock().unwrap();
        assert_eq!(
            hdrs[0].get("x-goog-api-key").map(String::as_str),
            Some("zen-secret")
        );
        assert!(!hdrs[0].contains_key("authorization"));
        assert_eq!(
            hdrs[1].get("authorization").map(String::as_str),
            Some("Bearer zen-secret")
        );
        assert!(!hdrs[1].contains_key("x-goog-api-key"));
        assert!(!hdrs[1].contains_key("x-opencode-session"));

        // 2. Codex turn_state is read/written ONLY for CacheRole::Main, never summary.
        let listener2 = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr2 = listener2.local_addr().unwrap();
        let codex_hdrs = Arc::new(Mutex::new(Vec::<BTreeMap<String, String>>::new()));
        let codex_srv_h = Arc::clone(&codex_hdrs);
        let srv2 = thread::spawn(move || {
            for idx in 0..3 {
                let (mut stream, _) = listener2.accept().unwrap();
                let (_, hdrs, _) = read_http_request(&mut stream);
                codex_srv_h.lock().unwrap().push(hdrs);
                let ts = if idx == 1 {
                    "summary-ts-must-ignore"
                } else {
                    "main-ts-1"
                };
                let sse = "data: {\"type\":\"response.output_text.delta\",\"delta\":\"ok\"}\n\ndata: {\"type\":\"response.completed\",\"response\":{\"usage\":{\"input_tokens\":10,\"output_tokens\":2}}}\n\n";
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nx-codex-turn-state: {ts}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    sse.len(),
                    sse
                );
                stream.write_all(resp.as_bytes()).unwrap();
            }
        });
        let codex_client = UreqProviderClient::new(
            ProviderId::OpenAiCodex,
            format!("http://{addr2}"),
            BTreeMap::new(),
        );
        let codex_main_id = CacheIdentity {
            key: "tc1_main".into(),
            role: CacheRole::Main,
            provider: ProviderId::OpenAiCodex,
            protocol: ProviderProtocol::OpenAiCodexResponses,
            route: "127.0.0.1".into(),
        };
        let codex_sum_id = CacheIdentity {
            role: CacheRole::Summary,
            key: "tc1_sum".into(),
            ..codex_main_id.clone()
        };
        let codex_main = TurnRequestParams {
            provider: ProviderId::OpenAiCodex,
            protocol: ProviderProtocol::OpenAiCodexResponses,
            model: "gpt-6-sol",
            system: "sys",
            messages: &msgs,
            tools: &[],
            max_tokens: 512,
            effort: EffortLevel::Medium,
            effort_control: EffortControl::ProviderDefault,
            session_id: "s1",
            include_anthropic_web_search: false,
            read_only: false,
            cache_identity: Some(&codex_main_id),
            anthropic_cache_markers: false,
            prompt_cache_key: false,
            prompt_cache_options: false,
            prompt_cache_breakpoints: false,
        };
        let codex_sum = TurnRequestParams {
            cache_identity: Some(&codex_sum_id),
            ..codex_main.clone()
        };
        codex_client
            .stream_turn(&codex_main, &cancel, &mut |_| {})
            .unwrap();
        codex_client
            .stream_turn(&codex_sum, &cancel, &mut |_| {})
            .unwrap();
        codex_client
            .stream_turn(&codex_main, &cancel, &mut |_| {})
            .unwrap();
        srv2.join().unwrap();

        let ch = codex_hdrs.lock().unwrap();
        assert!(!ch[0].contains_key("x-codex-turn-state"));
        assert!(!ch[1].contains_key("x-codex-turn-state"));
        assert_eq!(
            ch[2].get("x-codex-turn-state").map(String::as_str),
            Some("main-ts-1")
        );
    }

    #[test]
    fn effort_rejection_is_cached_and_inband_overloaded_sse_retries_cleanly() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let bodies = Arc::new(Mutex::new(Vec::<Value>::new()));
        let bodies_srv = Arc::clone(&bodies);
        let srv = thread::spawn(move || {
            for idx in 0..4 {
                let (mut stream, _) = listener.accept().unwrap();
                let (_, _, body) = read_http_request(&mut stream);
                bodies_srv.lock().unwrap().push(body);
                if idx == 0 {
                    let err = r#"{"error":{"message":"Unsupported parameter: reasoning.effort"}}"#;
                    let resp = format!(
                        "HTTP/1.1 400 Bad Request\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        err.len(),
                        err
                    );
                    stream.write_all(resp.as_bytes()).unwrap();
                } else if idx == 1 {
                    let sse = "data: {\"type\":\"error\",\"error\":{\"type\":\"overloaded_error\",\"message\":\"Overloaded\"}}\n\n";
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        sse.len(),
                        sse
                    );
                    stream.write_all(resp.as_bytes()).unwrap();
                } else {
                    let sse = "data: {\"type\":\"response.output_text.delta\",\"delta\":\"recovered\"}\n\ndata: {\"type\":\"response.completed\",\"response\":{\"usage\":{\"input_tokens\":20,\"output_tokens\":4}}}\n\n";
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        sse.len(),
                        sse
                    );
                    stream.write_all(resp.as_bytes()).unwrap();
                }
            }
        });

        let gate = Arc::new(CacheCapabilityGate::new());
        let client = UreqProviderClient::new(
            ProviderId::OpenAi,
            format!("http://{addr}"),
            BTreeMap::new(),
        )
        .with_cache_gate(Arc::clone(&gate));
        let cancel = AtomicBool::new(false);
        let msgs = vec![WireMessage {
            role: MessageRole::User,
            content: json!("hi"),
        }];
        let params = TurnRequestParams {
            provider: ProviderId::OpenAi,
            protocol: ProviderProtocol::OpenAiResponses,
            model: "gpt-6-sol",
            system: "sys",
            messages: &msgs,
            tools: &[],
            max_tokens: 512,
            effort: EffortLevel::High,
            effort_control: EffortControl::Explicit,
            session_id: "s1",
            include_anthropic_web_search: false,
            read_only: false,
            cache_identity: None,
            anthropic_cache_markers: false,
            prompt_cache_key: false,
            prompt_cache_options: false,
            prompt_cache_breakpoints: false,
        };
        let r1 = client.stream_turn(&params, &cancel, &mut |_| {}).unwrap();
        assert_eq!(r1.blocks[0]["text"], "recovered");

        // Turn 2 must pre-strip reasoning without triggering another 400 round-trip.
        let r2 = client.stream_turn(&params, &cancel, &mut |_| {}).unwrap();
        assert_eq!(r2.blocks[0]["text"], "recovered");
        srv.join().unwrap();

        let b = bodies.lock().unwrap();
        assert_eq!(b.len(), 4);
        assert!(b[0].get("reasoning").is_some());
        assert!(b[1].get("reasoning").is_none());
        assert!(b[2].get("reasoning").is_none());
        assert!(b[3].get("reasoning").is_none());
    }

    #[test]
    fn completions_400_fallback_strips_reasoning_content_and_retries() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let bodies = Arc::new(Mutex::new(Vec::<Value>::new()));
        let bodies_srv = Arc::clone(&bodies);
        let srv = thread::spawn(move || {
            for idx in 0..2 {
                let (mut stream, _) = listener.accept().unwrap();
                let (_, _, body) = read_http_request(&mut stream);
                bodies_srv.lock().unwrap().push(body);
                if idx == 0 {
                    let err = r#"{"error":{"message":"Unknown field: reasoning_content"}}"#;
                    let resp = format!(
                        "HTTP/1.1 400 Bad Request\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        err.len(),
                        err
                    );
                    stream.write_all(resp.as_bytes()).unwrap();
                } else {
                    let sse = "data: {\"choices\":[{\"delta\":{\"content\":\"ok\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n";
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        sse.len(),
                        sse
                    );
                    stream.write_all(resp.as_bytes()).unwrap();
                }
            }
        });

        let client = UreqProviderClient::new(
            ProviderId::OpenCodeGo,
            format!("http://{addr}"),
            BTreeMap::new(),
        );
        let cancel = AtomicBool::new(false);
        let msgs = vec![
            WireMessage {
                role: MessageRole::User,
                content: json!("hi"),
            },
            WireMessage {
                role: MessageRole::Assistant,
                content: json!([
                    { "type": "thinking", "thinking": "plan" },
                    { "type": "tool_use", "id": "tc_1", "name": "read_file", "input": {} },
                ]),
            },
            WireMessage {
                role: MessageRole::User,
                content: json!([
                    { "type": "tool_result", "tool_use_id": "tc_1", "content": "done" },
                ]),
            },
        ];
        let params = TurnRequestParams {
            provider: ProviderId::OpenCodeGo,
            protocol: ProviderProtocol::OpenAiCompletions,
            model: "glm-5.4",
            system: "sys",
            messages: &msgs,
            tools: &[],
            max_tokens: 512,
            effort: EffortLevel::Medium,
            effort_control: EffortControl::ProviderDefault,
            session_id: "s1",
            include_anthropic_web_search: false,
            read_only: false,
            cache_identity: None,
            anthropic_cache_markers: false,
            prompt_cache_key: false,
            prompt_cache_options: false,
            prompt_cache_breakpoints: false,
        };
        let res = client.stream_turn(&params, &cancel, &mut |_| {}).unwrap();
        srv.join().unwrap();
        assert_eq!(res.blocks[0]["text"], "ok");

        let b = bodies.lock().unwrap();
        assert_eq!(b.len(), 2);
        assert_eq!(b[0]["messages"][2]["reasoning_content"], "plan");
        assert!(b[1]["messages"][2].get("reasoning_content").is_none());
    }

    #[test]
    fn responses_cache_fallback_strips_independently_and_clears_orphaned_explicit_options() {
        // 1) Sequential 400s: options -> breakpoint (including function_call_output) -> key.
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let bodies = Arc::new(Mutex::new(Vec::<Value>::new()));
        let bodies_srv = Arc::clone(&bodies);
        let srv = thread::spawn(move || {
            let errs = [
                r#"{"error":{"message":"Unknown parameter: prompt_cache_options"}}"#,
                r#"{"error":{"message":"Unknown field: prompt_cache_breakpoint"}}"#,
                r#"{"error":{"message":"Unknown parameter: prompt_cache_key"}}"#,
            ];
            for idx in 0..4 {
                let (mut stream, _) = listener.accept().unwrap();
                let (_, _, body) = read_http_request(&mut stream);
                bodies_srv.lock().unwrap().push(body);
                if let Some(&err) = errs.get(idx) {
                    let resp = format!(
                        "HTTP/1.1 400 Bad Request\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        err.len(),
                        err
                    );
                    stream.write_all(resp.as_bytes()).unwrap();
                } else {
                    let sse = "data: {\"type\":\"response.output_text.delta\",\"delta\":\"all3\"}\n\ndata: {\"type\":\"response.completed\",\"response\":{\"usage\":{\"input_tokens\":10,\"output_tokens\":2}}}\n\n";
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        sse.len(),
                        sse
                    );
                    stream.write_all(resp.as_bytes()).unwrap();
                }
            }
        });

        let client = UreqProviderClient::new(
            ProviderId::OpenAi,
            format!("http://{addr}"),
            BTreeMap::new(),
        );
        let cancel = AtomicBool::new(false);
        let msgs = vec![
            WireMessage {
                role: MessageRole::User,
                content: json!("hi"),
            },
            WireMessage {
                role: MessageRole::User,
                content: json!([
                    { "type": "tool_result", "tool_use_id": "c1", "content": "tool-out" }
                ]),
            },
        ];
        let params = TurnRequestParams {
            provider: ProviderId::OpenAi,
            protocol: ProviderProtocol::OpenAiResponses,
            model: "gpt-5.6-sol",
            system: "sys",
            messages: &msgs,
            tools: &[],
            max_tokens: 512,
            effort: EffortLevel::Medium,
            effort_control: EffortControl::ProviderDefault,
            session_id: "s1",
            include_anthropic_web_search: false,
            read_only: false,
            cache_identity: None,
            anthropic_cache_markers: false,
            prompt_cache_key: true,
            prompt_cache_options: true,
            prompt_cache_breakpoints: true,
        };
        let res = client.stream_turn(&params, &cancel, &mut |_| {}).unwrap();
        srv.join().unwrap();
        assert_eq!(res.blocks[0]["text"], "all3");

        let b = bodies.lock().unwrap();
        assert_eq!(b.len(), 4);
        assert!(b[0].get("prompt_cache_options").is_some());
        assert!(b[0].get("prompt_cache_key").is_some());
        assert!(b[1].get("prompt_cache_options").is_none());
        assert!(b[1].to_string().contains("prompt_cache_breakpoint"));
        assert!(!b[2].to_string().contains("prompt_cache_breakpoint"));
        assert_eq!(b[2]["input"][2]["output"], json!("tool-out"));
        assert!(b[2].get("prompt_cache_key").is_some());
        assert!(b[3].get("prompt_cache_key").is_none());

        // 2) Rejecting prompt_cache_breakpoint first MUST also strip explicit prompt_cache_options.
        let listener2 = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr2 = listener2.local_addr().unwrap();
        let bodies2 = Arc::new(Mutex::new(Vec::<Value>::new()));
        let bodies2_srv = Arc::clone(&bodies2);
        let srv2 = thread::spawn(move || {
            for idx in 0..2 {
                let (mut stream, _) = listener2.accept().unwrap();
                let (_, _, body) = read_http_request(&mut stream);
                bodies2_srv.lock().unwrap().push(body);
                if idx == 0 {
                    let err = r#"{"error":{"message":"Unknown field: prompt_cache_breakpoint"}}"#;
                    let resp = format!(
                        "HTTP/1.1 400 Bad Request\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        err.len(),
                        err
                    );
                    stream.write_all(resp.as_bytes()).unwrap();
                } else {
                    let sse = "data: {\"type\":\"response.output_text.delta\",\"delta\":\"coupled\"}\n\ndata: {\"type\":\"response.completed\",\"response\":{\"usage\":{\"input_tokens\":10,\"output_tokens\":2}}}\n\n";
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        sse.len(),
                        sse
                    );
                    stream.write_all(resp.as_bytes()).unwrap();
                }
            }
        });
        let client2 = UreqProviderClient::new(
            ProviderId::OpenAi,
            format!("http://{addr2}"),
            BTreeMap::new(),
        );
        let res2 = client2.stream_turn(&params, &cancel, &mut |_| {}).unwrap();
        srv2.join().unwrap();
        assert_eq!(res2.blocks[0]["text"], "coupled");
        let b2 = bodies2.lock().unwrap();
        assert_eq!(b2.len(), 2);
        assert_eq!(b2[0]["prompt_cache_options"]["mode"], "explicit");
        assert!(b2[1].get("prompt_cache_options").is_none());
        assert!(!b2[1].to_string().contains("prompt_cache_breakpoint"));
    }

    #[test]
    fn bad_api_key_401_does_not_retry_and_stream_error_after_tool_delta_does_not_retry() {
        // 1) Stored API key receiving HTTP 401 must NOT trigger a duplicate retry.
        let dir = std::env::temp_dir().join(format!(
            "selt-client-401-test-{}-{}",
            std::process::id(),
            Uuid::new_v4()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let auth_path = dir.join("auth.json");
        let store = AuthStore::new(&auth_path);
        store
            .modify_provider(ProviderId::OpenAi, false, |_| {
                Some(crate::auth::StoredCredential::ApiKey {
                    key: "sk-bad-key".into(),
                    extra: BTreeMap::new(),
                })
            })
            .unwrap();

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let req_count = Arc::new(Mutex::new(0usize));
        let req_count_srv = Arc::clone(&req_count);
        let srv = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let _ = read_http_request(&mut stream);
            *req_count_srv.lock().unwrap() += 1;
            let err = r#"{"error":{"message":"Incorrect API key"}}"#;
            let resp = format!(
                "HTTP/1.1 401 Unauthorized\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                err.len(),
                err
            );
            stream.write_all(resp.as_bytes()).unwrap();
        });

        let init_headers =
            provider_headers(ProviderId::OpenAi, "sk-bad-key", &HeaderOptions::default());
        let client =
            UreqProviderClient::new(ProviderId::OpenAi, format!("http://{addr}"), init_headers)
                .with_auth_refresh(
                    store,
                    None,
                    None,
                    ProviderProtocol::OpenAiResponses,
                    None,
                    None,
                );
        let cancel = AtomicBool::new(false);
        let msgs = vec![WireMessage {
            role: MessageRole::User,
            content: json!("hi"),
        }];
        let params = TurnRequestParams {
            provider: ProviderId::OpenAi,
            protocol: ProviderProtocol::OpenAiResponses,
            model: "gpt-6-sol",
            system: "sys",
            messages: &msgs,
            tools: &[],
            max_tokens: 512,
            effort: EffortLevel::Medium,
            effort_control: EffortControl::ProviderDefault,
            session_id: "s1",
            include_anthropic_web_search: false,
            read_only: false,
            cache_identity: None,
            anthropic_cache_markers: false,
            prompt_cache_key: false,
            prompt_cache_options: false,
            prompt_cache_breakpoints: false,
        };
        let err = client
            .stream_turn(&params, &cancel, &mut |_| {})
            .unwrap_err();
        assert!(err.contains("HTTP 401"), "unexpected err: {err}");
        srv.join().unwrap();
        assert_eq!(*req_count.lock().unwrap(), 1);
        let _ = std::fs::remove_dir_all(&dir);

        // 2) Stream error after a ToolCallStart delta was emitted must NOT retry even though
        // salvage_blocks() is empty (no text/thinking blocks).
        let listener2 = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr2 = listener2.local_addr().unwrap();
        let req_count2 = Arc::new(Mutex::new(0usize));
        let req_count2_srv = Arc::clone(&req_count2);
        let srv2 = thread::spawn(move || {
            let (mut stream, _) = listener2.accept().unwrap();
            let _ = read_http_request(&mut stream);
            *req_count2_srv.lock().unwrap() += 1;
            let sse = concat!(
                "data: {\"type\":\"response.output_item.added\",\"item\":{\"type\":\"function_call\",\"id\":\"fc_1\",\"call_id\":\"call_1\",\"name\":\"read_file\",\"arguments\":\"\"}}\n\n",
                "data: {\"type\":\"error\",\"error\":{\"type\":\"overloaded_error\",\"message\":\"Overloaded\"}}\n\n"
            );
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                sse.len(),
                sse
            );
            stream.write_all(resp.as_bytes()).unwrap();
        });

        let client2 = UreqProviderClient::new(
            ProviderId::OpenAi,
            format!("http://{addr2}"),
            BTreeMap::new(),
        );
        let mut saw_tool_delta = false;
        let err2 = client2
            .stream_turn(&params, &cancel, &mut |d| {
                if matches!(d, StreamDelta::ToolCallStart { .. }) {
                    saw_tool_delta = true;
                }
            })
            .unwrap_err();
        assert!(saw_tool_delta);
        assert!(err2.contains("Overloaded"), "unexpected err2: {err2}");
        srv2.join().unwrap();
        assert_eq!(*req_count2.lock().unwrap(), 1);
    }

    #[test]
    fn mistral_oidc_headers_422_fallback_and_auth_switch_work() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let captured = Arc::new(Mutex::new(Vec::<(BTreeMap<String, String>, Value)>::new()));
        let captured_srv = Arc::clone(&captured);
        let srv = thread::spawn(move || {
            for attempt in 0..3 {
                let (mut stream, _) = listener.accept().unwrap();
                let (_, hdrs, body) = read_http_request(&mut stream);
                captured_srv.lock().unwrap().push((hdrs, body));
                let resp = match attempt {
                    0 => {
                        let err =
                            r#"{"message":"Extra inputs are not permitted: prompt_cache_key"}"#;
                        format!(
                            "HTTP/1.1 422 Unprocessable Entity\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                            err.len(),
                            err
                        )
                    }
                    1 => {
                        let err = r#"{"message":"Unsupported reasoning_effort"}"#;
                        format!(
                            "HTTP/1.1 422 Unprocessable Entity\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                            err.len(),
                            err
                        )
                    }
                    _ => {
                        let sse = concat!(
                            "data: {\"choices\":[{\"delta\":{\"content\":[{\"type\":\"text\",\"text\":\"ok\"}]},\"finish_reason\":\"stop\"}]}\n\n",
                            "data: [DONE]\n\n"
                        );
                        format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                            sse.len(),
                            sse
                        )
                    }
                };
                stream.write_all(resp.as_bytes()).unwrap();
            }
        });

        let init_headers = provider_headers(
            ProviderId::Mistral,
            "oidc-id-token",
            &HeaderOptions {
                account_id: encode_mistral_tenant("org-99", Some("ws-77")),
                ..Default::default()
            },
        );
        let client =
            UreqProviderClient::new(ProviderId::Mistral, format!("http://{addr}"), init_headers);
        let cancel = AtomicBool::new(false);
        let msgs = vec![WireMessage {
            role: MessageRole::User,
            content: json!("hi"),
        }];
        let params = TurnRequestParams {
            provider: ProviderId::Mistral,
            protocol: ProviderProtocol::OpenAiCompletions,
            model: "mistral-large-latest",
            system: "sys",
            messages: &msgs,
            tools: &[],
            max_tokens: 512,
            effort: EffortLevel::High,
            effort_control: EffortControl::Explicit,
            session_id: "sess-m1",
            include_anthropic_web_search: false,
            read_only: false,
            cache_identity: None,
            anthropic_cache_markers: false,
            prompt_cache_key: true,
            prompt_cache_options: false,
            prompt_cache_breakpoints: false,
        };
        let mut out_text = String::new();
        let res = client
            .stream_turn(&params, &cancel, &mut |d| {
                if let StreamDelta::Text(t) = d {
                    out_text.push_str(&t);
                }
            })
            .unwrap();
        srv.join().unwrap();
        assert_eq!(out_text, "ok");
        assert_eq!(res.blocks.len(), 1);

        let seen = captured.lock().unwrap();
        assert_eq!(seen.len(), 3);
        for (hdrs, _) in seen.iter() {
            assert_eq!(
                hdrs.get("x-external-organization-id").map(String::as_str),
                Some("org-99")
            );
            assert_eq!(
                hdrs.get("x-external-workspace-id").map(String::as_str),
                Some("ws-77")
            );
        }
        assert!(seen[0].1.get("prompt_cache_key").is_some());
        assert!(seen[0].1.get("reasoning_effort").is_some());
        assert!(seen[1].1.get("prompt_cache_key").is_none());
        assert!(seen[1].1.get("reasoning_effort").is_some());
        assert!(seen[2].1.get("prompt_cache_key").is_none());
        assert!(seen[2].1.get("reasoning_effort").is_none());

        // Switching auth.json from Mistral OIDC to Mistral API key clears stale tenant headers on refresh.
        let dir =
            std::env::temp_dir().join(format!("selt-mistral-switch-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let store = AuthStore::new(dir.join("auth.json"));
        store
            .modify_provider(ProviderId::Mistral, false, |_| {
                Some(crate::auth::StoredCredential::ApiKey {
                    key: "mistral-api-key-new".to_string(),
                    extra: BTreeMap::new(),
                })
            })
            .unwrap();
        let oidc_headers = provider_headers(
            ProviderId::Mistral,
            "old-oidc-id-token",
            &HeaderOptions {
                account_id: encode_mistral_tenant("org-99", Some("ws-77")),
                ..Default::default()
            },
        );
        let switch_client = UreqProviderClient::new(
            ProviderId::Mistral,
            "https://api.mistral.ai/v1".to_string(),
            oidc_headers,
        )
        .with_auth_refresh(
            store,
            None,
            None,
            ProviderProtocol::OpenAiCompletions,
            encode_mistral_tenant("org-99", Some("ws-77")),
            None,
        );
        assert!(switch_client.maybe_refresh_oauth(true));
        let refreshed_hdrs = switch_client.build_request_headers(&params);
        assert_eq!(
            refreshed_hdrs.get("authorization").map(String::as_str),
            Some("Bearer mistral-api-key-new")
        );
        assert!(!refreshed_hdrs.contains_key("x-external-organization-id"));
        assert!(!refreshed_hdrs.contains_key("x-external-workspace-id"));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
