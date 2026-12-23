//! Prompt cache identity derivation, documented cache-policy matrix, and bounded
//! LRU capability cache (`v0.1.80:auth/cache-identity.ts`, `auth/cache-policy.ts`,
//! `main/cache-capabilities.ts`).

use std::collections::VecDeque;
use std::sync::Mutex;

use sha2::{Digest, Sha256};
use uuid::Uuid;

use crate::models::is_gpt56_or_later_model;
use crate::providers::{
    ProviderId, ProviderProtocol, model_leaf, model_looks_claude, model_looks_gemini,
};

pub const CACHE_KEY_MAX_LENGTH: usize = 64;
const CACHE_KEY_PREFIX: &str = "tc1_";
const CACHE_IDENTITY_DOMAIN: &str = "selt-cache-identity-v1";
const CAPABILITY_CACHE_MAX_ENTRIES: usize = 256;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum CacheRole {
    Main,
    Summary,
}

impl CacheRole {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Main => "main",
            Self::Summary => "summary",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum CacheFeature {
    AnthropicCacheControl,
    PromptCacheKey,
    PromptCacheBreakpoint,
    PromptCacheOptions,
    Ttl,
    ReasoningEffort,
}

impl CacheFeature {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::AnthropicCacheControl => "anthropic-cache-control",
            Self::PromptCacheKey => "prompt-cache-key",
            Self::PromptCacheBreakpoint => "prompt-cache-breakpoint",
            Self::PromptCacheOptions => "prompt-cache-options",
            Self::Ttl => "ttl",
            Self::ReasoningEffort => "reasoning-effort",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CacheIdentity {
    pub key: String,
    pub role: CacheRole,
    pub provider: ProviderId,
    pub protocol: ProviderProtocol,
    pub route: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CapabilityStatus {
    Supported,
    Rejected,
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CapabilityDecision {
    pub supported: bool,
    pub status: CapabilityStatus,
    pub reason: String,
}

fn normalized_cache_text(raw: &str) -> Option<String> {
    if raw.chars().any(char::is_control) {
        return None;
    }
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_string())
    }
}

/// Stable seed for one logical session/run boundary; never sent raw to providers.
pub fn cache_session_seed(session: Option<&str>) -> String {
    if let Some(raw) = session {
        if raw.chars().any(char::is_control) {
            return String::new();
        }
        if let Some(norm) = normalized_cache_text(raw) {
            return format!("durable:{norm}");
        }
    }
    format!(
        "ephemeral:{}{}",
        Uuid::new_v4().simple(),
        Uuid::new_v4().simple()
    )
}

/// Normalize a base URL or route label to its lowercase `host[:port]` domain.
pub fn cache_route_domain(route: &str) -> String {
    let Some(norm) = normalized_cache_text(route) else {
        return String::new();
    };
    if let Ok(parsed) = url::Url::parse(&norm)
        && let Some(host) = parsed.host_str()
    {
        return match parsed.port() {
            Some(port) => format!("{}:{port}", host.to_ascii_lowercase()),
            None => host.to_ascii_lowercase(),
        };
    }
    norm.to_ascii_lowercase()
}

fn length_prefixed(label: &str, value: &str) -> Option<String> {
    let norm = normalized_cache_text(value)?;
    Some(format!("{}:{}{}:{}", label.len(), label, norm.len(), norm))
}

fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut out = String::with_capacity(digest.len() * 2);
    for b in digest {
        out.push_str(&format!("{b:02x}"));
    }
    out
}

/// Derive a bounded <= 64-char ASCII provider-facing cache key (`tc1_<sha256>`).
pub fn derive_cache_identity_key(
    session_seed: &str,
    role: CacheRole,
    provider: ProviderId,
    protocol: ProviderProtocol,
    route: &str,
) -> Option<String> {
    let seed = length_prefixed("seed", session_seed)?;
    let prov = length_prefixed("provider", provider.as_str())?;
    let proto = length_prefixed("protocol", protocol_label(protocol))?;
    let role_s = length_prefixed("role", role.as_str())?;
    let domain = cache_route_domain(route);
    let route_s = length_prefixed("route", &domain)?;

    let material = [
        CACHE_IDENTITY_DOMAIN,
        &seed,
        &prov,
        &proto,
        &role_s,
        &route_s,
    ]
    .join("\0");
    let full = format!("{CACHE_KEY_PREFIX}{}", sha256_hex(material.as_bytes()));
    Some(full.chars().take(CACHE_KEY_MAX_LENGTH).collect())
}

pub fn cache_identity_for(
    session_seed: &str,
    role: CacheRole,
    provider: ProviderId,
    protocol: ProviderProtocol,
    route: &str,
) -> Option<CacheIdentity> {
    let domain = cache_route_domain(route);
    let key = derive_cache_identity_key(session_seed, role, provider, protocol, &domain)?;
    Some(CacheIdentity {
        key,
        role,
        provider,
        protocol,
        route: domain,
    })
}

fn protocol_label(protocol: ProviderProtocol) -> &'static str {
    match protocol {
        ProviderProtocol::AnthropicMessages => "anthropic-messages",
        ProviderProtocol::OpenAiResponses => "openai-responses",
        ProviderProtocol::OpenAiCodexResponses => "openai-codex-responses",
        ProviderProtocol::OpenAiCompletions => "openai-completions",
        ProviderProtocol::GoogleGenerate => "google-generate",
    }
}

fn openrouter_breakpoint_model(model: &str) -> bool {
    let leaf = model_leaf(model).to_ascii_lowercase();
    is_gpt56_or_later_model(&leaf) || model_looks_claude(&leaf) || model_looks_gemini(&leaf)
}

/// Documented cache-capability matrix (`v0.1.80:auth/cache-policy.ts`).
pub fn documented_cache_capability(
    provider: ProviderId,
    protocol: ProviderProtocol,
    route: &str,
    model: &str,
    feature: CacheFeature,
) -> CapabilityDecision {
    let domain = cache_route_domain(route);
    let supported = |reason: &str| CapabilityDecision {
        supported: true,
        status: CapabilityStatus::Supported,
        reason: reason.to_string(),
    };
    let unknown = |reason: &str| CapabilityDecision {
        supported: false,
        status: CapabilityStatus::Unknown,
        reason: reason.to_string(),
    };

    match (provider, protocol) {
        (ProviderId::Anthropic, ProviderProtocol::AnthropicMessages)
            if domain == "api.anthropic.com" =>
        {
            if feature == CacheFeature::AnthropicCacheControl {
                return supported("direct Anthropic Messages documents cache_control");
            }
        }
        (ProviderId::OpenAi, ProviderProtocol::OpenAiResponses) if domain == "api.openai.com" => {
            match feature {
                CacheFeature::PromptCacheKey if !model.trim().is_empty() => {
                    return supported("direct OpenAI Responses documents prompt_cache_key");
                }
                CacheFeature::PromptCacheBreakpoint if is_gpt56_or_later_model(model) => {
                    return supported("direct OpenAI GPT-5.6+ documents prompt_cache_breakpoint");
                }
                CacheFeature::PromptCacheOptions if is_gpt56_or_later_model(model) => {
                    return supported("direct OpenAI GPT-5.6+ documents prompt_cache_options");
                }
                CacheFeature::Ttl if is_gpt56_or_later_model(model) => {
                    return supported("direct OpenAI GPT-5.6+ documents cache TTL");
                }
                _ => {}
            }
        }
        (ProviderId::OpenRouter, ProviderProtocol::OpenAiResponses)
            if domain == "openrouter.ai" =>
        {
            match feature {
                CacheFeature::PromptCacheKey if !model.trim().is_empty() => {
                    return supported("OpenRouter Responses accepts prompt_cache_key");
                }
                CacheFeature::PromptCacheBreakpoint if openrouter_breakpoint_model(model) => {
                    return supported("OpenRouter Responses translates prompt_cache_breakpoint");
                }
                CacheFeature::PromptCacheOptions | CacheFeature::Ttl
                    if is_gpt56_or_later_model(model) =>
                {
                    return supported("OpenRouter documents prompt_cache_options for GPT-5.6+");
                }
                _ => {}
            }
        }
        (ProviderId::Xai, ProviderProtocol::OpenAiResponses)
            if domain == "api.x.ai" && feature == CacheFeature::PromptCacheKey =>
        {
            return supported("direct xAI Responses documents prompt_cache_key");
        }
        (ProviderId::Mistral, ProviderProtocol::OpenAiCompletions)
            if matches!(
                domain.as_str(),
                "api.mistral.ai" | "api.eu.mistral.ai" | "api.us.mistral.ai"
            ) && feature == CacheFeature::PromptCacheKey
                && !model.trim().is_empty() =>
        {
            return supported("direct Mistral Chat Completions documents prompt_cache_key");
        }
        (
            ProviderId::OpenCodeZen | ProviderId::OpenCodeGo | ProviderId::GithubCopilot,
            ProviderProtocol::OpenAiResponses,
        ) => match feature {
            CacheFeature::PromptCacheKey if !model.trim().is_empty() => {
                return supported("Responses proxy accepts prompt_cache_key");
            }
            CacheFeature::PromptCacheBreakpoint if is_gpt56_or_later_model(model) => {
                return supported("GPT-5.6+ Responses proxy accepts prompt_cache_breakpoint");
            }
            CacheFeature::PromptCacheOptions if is_gpt56_or_later_model(model) => {
                return supported("GPT-5.6+ Responses proxy accepts prompt_cache_options");
            }
            _ => {}
        },
        _ => {}
    }

    unknown("feature-not-documented-for-route")
}

/// True when an Anthropic Messages route goes through a relay or custom base URL
/// where `cache_control` must be probed with a 400 fallback rather than treated as guaranteed.
pub fn is_anthropic_probed_relay(provider: ProviderId, base_url: &str) -> bool {
    provider != ProviderId::Anthropic || cache_route_domain(base_url) != "api.anthropic.com"
}

fn capability_cache_key(
    provider: ProviderId,
    protocol: ProviderProtocol,
    route: &str,
    model: &str,
    feature: CacheFeature,
) -> String {
    let domain = cache_route_domain(route);
    let material = format!(
        "{}\0{}\0{}\0{}\0{}",
        provider.as_str(),
        protocol_label(protocol),
        domain,
        model.trim().to_ascii_lowercase(),
        feature.as_str()
    );
    format!("cap1_{}", sha256_hex(material.as_bytes()))
}

#[derive(Debug, Default)]
struct CapabilityLru {
    entries: VecDeque<(String, CapabilityDecision)>,
}

impl CapabilityLru {
    fn get(&mut self, key: &str) -> Option<CapabilityDecision> {
        let pos = self.entries.iter().position(|(k, _)| k == key)?;
        let entry = self.entries.remove(pos)?;
        let decision = entry.1.clone();
        self.entries.push_back(entry);
        Some(decision)
    }

    fn insert(&mut self, key: String, decision: CapabilityDecision) {
        if let Some(pos) = self.entries.iter().position(|(k, _)| k == &key) {
            self.entries.remove(pos);
        }
        if self.entries.len() >= CAPABILITY_CACHE_MAX_ENTRIES {
            self.entries.pop_front();
        }
        self.entries.push_back((key, decision));
    }
}

/// Process-scoped bounded 256-entry LRU cache capability gate (`v0.1.80:main/cache-capabilities.ts`).
#[derive(Debug, Default)]
pub struct CacheCapabilityGate {
    lru: Mutex<CapabilityLru>,
}

impl CacheCapabilityGate {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn observe(
        &self,
        provider: ProviderId,
        protocol: ProviderProtocol,
        route: &str,
        model: &str,
        feature: CacheFeature,
    ) -> CapabilityDecision {
        let key = capability_cache_key(provider, protocol, route, model, feature);
        let Ok(mut guard) = self.lru.lock() else {
            return documented_cache_capability(provider, protocol, route, model, feature);
        };
        if let Some(cached) = guard.get(&key) {
            return cached;
        }
        let decision = documented_cache_capability(provider, protocol, route, model, feature);
        guard.insert(key, decision.clone());
        decision
    }

    pub fn supported(
        &self,
        provider: ProviderId,
        protocol: ProviderProtocol,
        route: &str,
        model: &str,
        feature: CacheFeature,
    ) -> bool {
        self.observe(provider, protocol, route, model, feature)
            .supported
    }

    pub fn record_rejected(
        &self,
        provider: ProviderId,
        protocol: ProviderProtocol,
        route: &str,
        model: &str,
        feature: CacheFeature,
        reason: &str,
    ) {
        let key = capability_cache_key(provider, protocol, route, model, feature);
        if let Ok(mut guard) = self.lru.lock() {
            guard.insert(
                key,
                CapabilityDecision {
                    supported: false,
                    status: CapabilityStatus::Rejected,
                    reason: reason.chars().take(512).collect(),
                },
            );
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub fn record_rejected_responses_fields(
        &self,
        provider: ProviderId,
        protocol: ProviderProtocol,
        route: &str,
        model: &str,
        present_options: bool,
        present_breakpoint: bool,
        present_key: bool,
        detail: &str,
    ) -> (bool, bool, bool) {
        let lower = detail.to_ascii_lowercase();
        let reject_options = present_options
            && (lower.contains("prompt_cache_options") || lower.contains("cache options"));
        let reject_bp = present_breakpoint
            && (lower.contains("prompt_cache_breakpoint") || lower.contains("cache breakpoint"));
        let reject_key =
            present_key && (lower.contains("prompt_cache_key") || lower.contains("cache key"));
        if reject_options {
            self.record_rejected(
                provider,
                protocol,
                route,
                model,
                CacheFeature::PromptCacheOptions,
                detail,
            );
        }
        if reject_bp {
            self.record_rejected(
                provider,
                protocol,
                route,
                model,
                CacheFeature::PromptCacheBreakpoint,
                detail,
            );
        }
        if reject_key {
            self.record_rejected(
                provider,
                protocol,
                route,
                model,
                CacheFeature::PromptCacheKey,
                detail,
            );
        }
        (reject_options, reject_bp, reject_key)
    }

    pub fn identity_for_role(
        &self,
        session_seed: &str,
        role: CacheRole,
        provider: ProviderId,
        protocol: ProviderProtocol,
        route: &str,
        _model: &str,
    ) -> Option<CacheIdentity> {
        cache_identity_for(session_seed, role, provider, protocol, route)
    }
}

/// Effective cache controls resolved for a specific provider/protocol/route/model tuple.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RouteCacheFlags {
    pub anthropic_cache_markers: bool,
    pub prompt_cache_key: bool,
    pub prompt_cache_options: bool,
    pub prompt_cache_breakpoints: bool,
}

impl CacheCapabilityGate {
    pub fn route_flags(
        &self,
        provider: ProviderId,
        protocol: ProviderProtocol,
        route: &str,
        model: &str,
    ) -> RouteCacheFlags {
        let anthropic_cache_markers = protocol == ProviderProtocol::AnthropicMessages
            && self
                .observe(
                    provider,
                    protocol,
                    route,
                    model,
                    CacheFeature::AnthropicCacheControl,
                )
                .status
                != CapabilityStatus::Rejected;
        let prompt_cache_breakpoints = self.supported(
            provider,
            protocol,
            route,
            model,
            CacheFeature::PromptCacheBreakpoint,
        );
        let prompt_cache_options = prompt_cache_breakpoints
            && self.supported(
                provider,
                protocol,
                route,
                model,
                CacheFeature::PromptCacheOptions,
            );
        RouteCacheFlags {
            anthropic_cache_markers,
            prompt_cache_key: self.supported(
                provider,
                protocol,
                route,
                model,
                CacheFeature::PromptCacheKey,
            ),
            prompt_cache_options,
            prompt_cache_breakpoints,
        }
    }
}

/// Resolve route cache flags using `gate` when present, or stateless documented defaults otherwise.
pub fn resolve_route_cache_flags(
    gate: Option<&CacheCapabilityGate>,
    provider: ProviderId,
    protocol: ProviderProtocol,
    route: &str,
    model: &str,
) -> RouteCacheFlags {
    if let Some(g) = gate {
        return g.route_flags(provider, protocol, route, model);
    }
    let prompt_cache_breakpoints = documented_cache_capability(
        provider,
        protocol,
        route,
        model,
        CacheFeature::PromptCacheBreakpoint,
    )
    .supported;
    let prompt_cache_options = prompt_cache_breakpoints
        && documented_cache_capability(
            provider,
            protocol,
            route,
            model,
            CacheFeature::PromptCacheOptions,
        )
        .supported;
    RouteCacheFlags {
        anthropic_cache_markers: protocol == ProviderProtocol::AnthropicMessages,
        prompt_cache_key: documented_cache_capability(
            provider,
            protocol,
            route,
            model,
            CacheFeature::PromptCacheKey,
        )
        .supported,
        prompt_cache_options,
        prompt_cache_breakpoints,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cache_identity_is_bounded_role_scoped_and_rejects_control_chars() {
        assert_eq!(cache_session_seed(Some("bad\nid")), "");
        let seed = cache_session_seed(Some("core-session-42"));
        assert_eq!(seed, "durable:core-session-42");

        let main_id = cache_identity_for(
            &seed,
            CacheRole::Main,
            ProviderId::OpenAi,
            ProviderProtocol::OpenAiResponses,
            "https://api.openai.com/v1",
        )
        .unwrap();
        let sum_id = cache_identity_for(
            &seed,
            CacheRole::Summary,
            ProviderId::OpenAi,
            ProviderProtocol::OpenAiResponses,
            "https://api.openai.com/v1",
        )
        .unwrap();
        assert!(main_id.key.starts_with("tc1_"));
        assert!(main_id.key.len() <= CACHE_KEY_MAX_LENGTH);
        assert_ne!(main_id.key, sum_id.key);
        assert!(!main_id.key.contains("core-session-42"));
        assert_eq!(main_id.route, "api.openai.com");
    }

    #[test]
    fn capability_gate_enforces_documented_matrix_and_records_rejections() {
        let gate = CacheCapabilityGate::new();
        assert!(gate.supported(
            ProviderId::Anthropic,
            ProviderProtocol::AnthropicMessages,
            "https://api.anthropic.com",
            "claude-sonnet-5",
            CacheFeature::AnthropicCacheControl,
        ));
        assert!(!is_anthropic_probed_relay(
            ProviderId::Anthropic,
            "https://api.anthropic.com"
        ));
        assert!(is_anthropic_probed_relay(
            ProviderId::OpenCodeZen,
            "https://opencode.ai/zen/v1"
        ));

        // Codex does not support prompt_cache_key; direct OpenAI GPT-5.6+ supports breakpoints.
        assert!(!gate.supported(
            ProviderId::OpenAiCodex,
            ProviderProtocol::OpenAiCodexResponses,
            "https://chatgpt.com/backend-api/codex",
            "gpt-5.6-codex",
            CacheFeature::PromptCacheKey,
        ));
        assert!(gate.supported(
            ProviderId::OpenAi,
            ProviderProtocol::OpenAiResponses,
            "https://api.openai.com/v1",
            "gpt-5.6-sol",
            CacheFeature::PromptCacheBreakpoint,
        ));

        gate.record_rejected(
            ProviderId::OpenAi,
            ProviderProtocol::OpenAiResponses,
            "https://api.openai.com/v1",
            "gpt-5.6-sol",
            CacheFeature::PromptCacheBreakpoint,
            "unknown field prompt_cache_breakpoint",
        );
        assert!(!gate.supported(
            ProviderId::OpenAi,
            ProviderProtocol::OpenAiResponses,
            "https://api.openai.com/v1",
            "gpt-5.6-sol",
            CacheFeature::PromptCacheBreakpoint,
        ));

        // OpenCodeZen / OpenCodeGo / GithubCopilot Responses cache capabilities.
        for prov in [
            ProviderId::OpenCodeZen,
            ProviderId::OpenCodeGo,
            ProviderId::GithubCopilot,
        ] {
            assert!(gate.supported(
                prov,
                ProviderProtocol::OpenAiResponses,
                "https://proxy.example/v1",
                "gpt-5.6-sol",
                CacheFeature::PromptCacheKey,
            ));
            assert!(gate.supported(
                prov,
                ProviderProtocol::OpenAiResponses,
                "https://proxy.example/v1",
                "gpt-5.6-sol",
                CacheFeature::PromptCacheBreakpoint,
            ));
            assert!(gate.supported(
                prov,
                ProviderProtocol::OpenAiResponses,
                "https://proxy.example/v1",
                "gpt-5.6-sol",
                CacheFeature::PromptCacheOptions,
            ));
            assert!(!gate.supported(
                prov,
                ProviderProtocol::OpenAiResponses,
                "https://proxy.example/v1",
                "gpt-4o",
                CacheFeature::PromptCacheBreakpoint,
            ));
        }

        // Custom XAI_BASE_URL still yields a CacheIdentity for x-grok-conv-id.
        let xai_ident = gate.identity_for_role(
            "durable:s1",
            CacheRole::Main,
            ProviderId::Xai,
            ProviderProtocol::OpenAiResponses,
            "https://custom-xai-proxy.example/v1",
            "grok-4.7",
        );
        assert!(xai_ident.is_some());

        // Mistral direct hosts support prompt_cache_key on Chat Completions.
        assert!(gate.supported(
            ProviderId::Mistral,
            ProviderProtocol::OpenAiCompletions,
            "https://api.mistral.ai/v1",
            "mistral-large-latest",
            CacheFeature::PromptCacheKey,
        ));
        assert!(gate.supported(
            ProviderId::Mistral,
            ProviderProtocol::OpenAiCompletions,
            "https://api.eu.mistral.ai/v1",
            "mistral-large-latest",
            CacheFeature::PromptCacheKey,
        ));
        assert!(!gate.supported(
            ProviderId::Mistral,
            ProviderProtocol::OpenAiCompletions,
            "https://custom-mistral-proxy.example/v1",
            "mistral-large-latest",
            CacheFeature::PromptCacheKey,
        ));

        // ReasoningEffort rejection sticks in the capability gate.
        gate.record_rejected(
            ProviderId::OpenRouter,
            ProviderProtocol::OpenAiCompletions,
            "https://openrouter.ai/api/v1",
            "acme/no-reasoning",
            CacheFeature::ReasoningEffort,
            "unsupported reasoning_effort",
        );
        assert_eq!(
            gate.observe(
                ProviderId::OpenRouter,
                ProviderProtocol::OpenAiCompletions,
                "https://openrouter.ai/api/v1",
                "acme/no-reasoning",
                CacheFeature::ReasoningEffort,
            )
            .status,
            CapabilityStatus::Rejected
        );
    }

    #[test]
    fn rejecting_breakpoints_disables_explicit_prompt_cache_options_in_route_flags() {
        let gate = CacheCapabilityGate::new();
        let before = gate.route_flags(
            ProviderId::OpenAi,
            ProviderProtocol::OpenAiResponses,
            "https://api.openai.com/v1",
            "gpt-5.6-sol",
        );
        assert!(before.prompt_cache_breakpoints);
        assert!(before.prompt_cache_options);

        gate.record_rejected(
            ProviderId::OpenAi,
            ProviderProtocol::OpenAiResponses,
            "https://api.openai.com/v1",
            "gpt-5.6-sol",
            CacheFeature::PromptCacheBreakpoint,
            "unknown field prompt_cache_breakpoint",
        );
        let after = gate.route_flags(
            ProviderId::OpenAi,
            ProviderProtocol::OpenAiResponses,
            "https://api.openai.com/v1",
            "gpt-5.6-sol",
        );
        assert!(!after.prompt_cache_breakpoints);
        assert!(!after.prompt_cache_options);
    }
}
