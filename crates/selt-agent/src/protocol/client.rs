//! HTTP streaming provider client with retry, cancellation, and cache-marker fallback.

use std::collections::BTreeMap;
use std::io::{BufReader, Read as _};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use serde_json::Value;
use ureq::Agent;

use crate::cache::strip_anthropic_cache_markers;
use crate::protocol::sse::SseReader;
use crate::protocol::wire::{
    ModelResponse, StreamAccumulator, StreamDelta, TurnRequestParams, build_request_body,
};
use crate::providers::{ProviderId, ProviderProtocol, protocol_endpoint};
use crate::retry::{is_retryable_network_error, jitter_retry_delay_ms, retry_after_ms};

/// Abstract transport trait enabling deterministic loopback mocks and live HTTP streaming.
pub trait ProviderTransport: Send + Sync {
    fn stream_turn(
        &self,
        params: &TurnRequestParams<'_>,
        cancel: &AtomicBool,
        on_delta: &mut dyn FnMut(StreamDelta),
    ) -> Result<ModelResponse, String>;
}

#[derive(Debug, Clone)]
pub struct UreqProviderClient {
    agent: Agent,
    provider: ProviderId,
    base_url: String,
    headers: BTreeMap<String, String>,
    allow_cache_control: Arc<AtomicBool>,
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
            headers,
            allow_cache_control: Arc::new(AtomicBool::new(true)),
        }
    }
}

impl ProviderTransport for UreqProviderClient {
    fn stream_turn(
        &self,
        params: &TurnRequestParams<'_>,
        cancel: &AtomicBool,
        on_delta: &mut dyn FnMut(StreamDelta),
    ) -> Result<ModelResponse, String> {
        let endpoint = protocol_endpoint(&self.base_url, params.model, params.protocol, true);
        let mut body = build_request_body(params);
        if params.protocol == ProviderProtocol::AnthropicMessages
            && !self.allow_cache_control.load(Ordering::Relaxed)
        {
            body = strip_anthropic_cache_markers(&body);
        }

        let mut attempt = 0usize;
        let mut stripped_markers_once = false;
        loop {
            if cancel.load(Ordering::Relaxed) {
                return Err("request aborted".to_string());
            }

            let body_bytes = serde_json::to_vec(&body)
                .map_err(|e| format!("failed to serialize request body: {e}"))?;
            let mut req = self.agent.post(&endpoint);
            if !self
                .headers
                .keys()
                .any(|k| k.eq_ignore_ascii_case("content-type"))
            {
                req = req.header("content-type", "application/json");
            }
            for (k, v) in &self.headers {
                req = req.header(k.as_str(), v.as_str());
            }

            match req.send(&body_bytes[..]) {
                Ok(resp) => {
                    let status = resp.status().as_u16();
                    let resp_headers = collect_response_headers(resp.headers());
                    if (200..300).contains(&status) {
                        let reader = BufReader::new(resp.into_body().into_reader());
                        let mut sse = SseReader::new(reader);
                        let mut acc = StreamAccumulator::new(params.protocol);
                        while let Some(frame) = sse.next_frame()? {
                            if cancel.load(Ordering::Relaxed) {
                                return Err("request aborted".to_string());
                            }
                            acc.feed(&frame, on_delta)?;
                        }
                        return Ok(acc.finish());
                    }

                    let mut err_text = String::new();
                    let _ = resp
                        .into_body()
                        .into_reader()
                        .take(16 * 1024)
                        .read_to_string(&mut err_text);

                    // If a relay rejects Anthropic cache_control, strip markers once and retry.
                    if status == 400
                        && params.protocol == ProviderProtocol::AnthropicMessages
                        && !stripped_markers_once
                        && err_text.to_ascii_lowercase().contains("cache_control")
                    {
                        stripped_markers_once = true;
                        self.allow_cache_control.store(false, Ordering::Relaxed);
                        body = strip_anthropic_cache_markers(&body);
                        continue;
                    }

                    if let Some(delay_ms) = retry_after_ms(status, &resp_headers, attempt) {
                        attempt += 1;
                        sleep_cancellable(jitter_retry_delay_ms(delay_ms, 0.5), cancel)?;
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
                        sleep_cancellable(jitter_retry_delay_ms(delay_ms, 0.5), cancel)?;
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
