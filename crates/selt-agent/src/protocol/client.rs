//! HTTP streaming provider client with retry, cancellation, and cache-marker fallback.

use std::collections::BTreeMap;
use std::io::{BufReader, Read as _};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde_json::Value;
use ureq::Agent;
use uuid::Uuid;

use crate::auth::AuthStore;
use crate::cache::{strip_anthropic_cache_markers, strip_responses_cache_fields};
use crate::cache_policy::{CacheCapabilityGate, CacheFeature, is_anthropic_probed_relay};
use crate::models::{is_reasoning_effort_rejected, strip_reasoning_effort_from_body};
use crate::protocol::sse::SseReader;
use crate::protocol::wire::{
    ModelResponse, StreamAccumulator, StreamDelta, TurnRequestParams, build_request_body,
};
use crate::providers::{
    HeaderOptions, ProviderId, ProviderProtocol, protocol_endpoint, provider_headers,
};
use crate::retry::{is_retryable_network_error, jitter_retry_delay_ms, retry_after_ms};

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
    session_id: Option<String>,
    protocol: ProviderProtocol,
    account_id: Option<String>,
    expires_at: Mutex<Option<u64>>,
}

#[derive(Debug)]
pub struct UreqProviderClient {
    agent: Agent,
    provider: ProviderId,
    base_url: String,
    headers: Mutex<BTreeMap<String, String>>,
    cache_gate: Arc<CacheCapabilityGate>,
    codex_turn_state: Mutex<Option<String>>,
    auth_refresh: Option<AuthRefreshState>,
}

impl UreqProviderClient {
    pub fn new(provider: ProviderId, base_url: String, headers: BTreeMap<String, String>) -> Self {
        let config = Agent::config_builder()
            .http_status_as_error(false)
            .timeout_connect(Some(Duration::from_secs(15)))
            .timeout_recv_body(Some(Duration::from_secs(180)))
            .build();
        Self {
            agent: config.new_agent(),
            provider,
            base_url,
            headers: Mutex::new(headers),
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
        session_id: Option<String>,
        protocol: ProviderProtocol,
        account_id: Option<String>,
        expires_at: Option<u64>,
    ) -> Self {
        self.auth_refresh = Some(AuthRefreshState {
            store,
            env_name,
            session_id,
            protocol,
            account_id,
            expires_at: Mutex::new(expires_at),
        });
        self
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
        let new_headers = provider_headers(
            self.provider,
            &resolved.token,
            &HeaderOptions {
                env_name: resolved.env_name.or_else(|| state.env_name.clone()),
                account_id: resolved.account_id.or_else(|| state.account_id.clone()),
                session_id: state.session_id.clone(),
                protocol: Some(state.protocol),
                codex_turn_state: None,
            },
        );
        if let Ok(mut guard) = self.headers.lock() {
            *guard = new_headers;
        }
        if let Ok(mut guard) = state.expires_at.lock() {
            *guard = resolved.expires_at;
        }
        true
    }
}

impl ProviderTransport for UreqProviderClient {
    fn cache_gate(&self) -> Option<&CacheCapabilityGate> {
        Some(&self.cache_gate)
    }

    fn base_url(&self) -> Option<&str> {
        Some(&self.base_url)
    }

    fn stream_turn(
        &self,
        params: &TurnRequestParams<'_>,
        cancel: &AtomicBool,
        on_delta: &mut dyn FnMut(StreamDelta),
    ) -> Result<ModelResponse, String> {
        let endpoint = protocol_endpoint(&self.base_url, params.model, params.protocol, true);
        let mut body = build_request_body(params);
        if params.protocol == ProviderProtocol::AnthropicMessages
            && self
                .cache_gate
                .observe(
                    self.provider,
                    params.protocol,
                    &self.base_url,
                    params.model,
                    CacheFeature::AnthropicCacheControl,
                )
                .status
                == crate::cache_policy::CapabilityStatus::Rejected
        {
            body = strip_anthropic_cache_markers(&body);
        }

        self.maybe_refresh_oauth(false);

        let mut attempt = 0usize;
        let mut stripped_markers_once = false;
        let mut stripped_responses_cache_once = false;
        let mut stripped_effort_once = false;
        let mut refreshed_401_once = false;
        loop {
            if cancel.load(Ordering::Relaxed) {
                return Err("request aborted".to_string());
            }

            let body_bytes = serde_json::to_vec(&body)
                .map_err(|e| format!("failed to serialize request body: {e}"))?;
            let req_headers = self.headers.lock().map(|g| g.clone()).unwrap_or_default();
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
                        if let Some(ts) = resp_headers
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
                        loop {
                            match sse.next_frame() {
                                Ok(Some(frame)) => {
                                    if cancel.load(Ordering::Relaxed) {
                                        return Err("request aborted".to_string());
                                    }
                                    if let Err(err) = acc.feed(&frame, on_delta) {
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
                        let salvaged = acc.salvage_blocks();
                        if let Some(err) = stream_err {
                            if salvaged.is_empty()
                                && is_retryable_network_error(&err)
                                && let Some(delay_ms) =
                                    retry_after_ms(503, &BTreeMap::new(), attempt)
                            {
                                attempt += 1;
                                sleep_cancellable(
                                    jitter_retry_delay_ms(delay_ms, random_unit_f64()),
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
                                if salvaged.is_empty()
                                    && let Some(delay_ms) =
                                        retry_after_ms(503, &BTreeMap::new(), attempt)
                                {
                                    attempt += 1;
                                    sleep_cancellable(
                                        jitter_retry_delay_ms(delay_ms, random_unit_f64()),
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
                        && is_anthropic_probed_relay(self.provider, &self.base_url)
                        && !stripped_markers_once
                        && err_text.to_ascii_lowercase().contains("cache_control")
                    {
                        stripped_markers_once = true;
                        self.cache_gate.record_rejected(
                            self.provider,
                            params.protocol,
                            &self.base_url,
                            params.model,
                            CacheFeature::AnthropicCacheControl,
                            &err_text,
                        );
                        body = strip_anthropic_cache_markers(&body);
                        continue;
                    }

                    // Responses API cache field fallback on HTTP 400.
                    if status == 400
                        && matches!(
                            params.protocol,
                            ProviderProtocol::OpenAiResponses
                                | ProviderProtocol::OpenAiCodexResponses
                        )
                        && !stripped_responses_cache_once
                    {
                        let present_options = body.get("prompt_cache_options").is_some();
                        let present_key = body.get("prompt_cache_key").is_some();
                        let present_bp =
                            body.get("input")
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
                                    })
                                });
                        let (rej_opt, rej_bp, rej_key) =
                            self.cache_gate.record_rejected_responses_fields(
                                self.provider,
                                params.protocol,
                                &self.base_url,
                                params.model,
                                present_options,
                                present_bp,
                                present_key,
                                &err_text,
                            );
                        if rej_opt || rej_bp || rej_key {
                            stripped_responses_cache_once = true;
                            body = strip_responses_cache_fields(&body, rej_opt, rej_bp, rej_key);
                            continue;
                        }
                    }

                    // Reasoning effort fallback on HTTP 400.
                    if status == 400
                        && !stripped_effort_once
                        && is_reasoning_effort_rejected(status, &err_text)
                        && let Some(next_body) =
                            strip_reasoning_effort_from_body(&body, params.protocol)
                    {
                        stripped_effort_once = true;
                        body = next_body;
                        continue;
                    }

                    if let Some(delay_ms) = retry_after_ms(status, &resp_headers, attempt) {
                        attempt += 1;
                        sleep_cancellable(
                            jitter_retry_delay_ms(delay_ms, random_unit_f64()),
                            cancel,
                        )?;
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
                        && let Some(delay_ms) = retry_after_ms(503, &BTreeMap::new(), attempt)
                    {
                        attempt += 1;
                        sleep_cancellable(
                            jitter_retry_delay_ms(delay_ms, random_unit_f64()),
                            cancel,
                        )?;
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
