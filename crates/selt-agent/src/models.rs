//! Model context-window fallbacks, effort-level clamping, and token cost estimation.

use serde::{Deserialize, Serialize};

use crate::providers::{
    ProviderId, ProviderProtocol, model_leaf, model_looks_claude, model_looks_gemini,
    model_looks_gemma, model_looks_grok, model_looks_muse, model_looks_openai,
};

pub const UNKNOWN_CONTEXT_FLOOR: u64 = 128_000;
pub const ANTHROPIC_HAIKU_CONTEXT_WINDOW: u64 = 200_000;
pub const ANTHROPIC_DEFAULT_CONTEXT_WINDOW: u64 = 1_000_000;
pub const GOOGLE_DEFAULT_CONTEXT_WINDOW: u64 = 1_048_576;
pub const DEEPSEEK_V4_CONTEXT_WINDOW: u64 = 1_048_576;
pub const XAI_DEFAULT_CONTEXT_WINDOW: u64 = 500_000;
pub const OPENAI_MODERN_CONTEXT_WINDOW: u64 = 1_050_000;
pub const OPENAI_CODEX_DEFAULT_CONTEXT_WINDOW: u64 = 272_000;
pub const OPENAI_GPT5_CONTEXT_WINDOW: u64 = 400_000;
pub const OPENAI_O_SERIES_CONTEXT_WINDOW: u64 = 200_000;

#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default, Serialize, Deserialize,
)]
#[serde(rename_all = "lowercase")]
pub enum EffortLevel {
    Off,
    Minimal,
    Low,
    #[default]
    Medium,
    High,
    XHigh,
    Max,
}

impl EffortLevel {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Minimal => "minimal",
            Self::Low => "low",
            Self::Medium => "medium",
            Self::High => "high",
            Self::XHigh => "xhigh",
            Self::Max => "max",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "off" | "none" => Some(Self::Off),
            "minimal" => Some(Self::Minimal),
            "low" => Some(Self::Low),
            "medium" => Some(Self::Medium),
            "high" => Some(Self::High),
            "xhigh" => Some(Self::XHigh),
            "max" => Some(Self::Max),
            _ => None,
        }
    }
}

pub const ALL_EFFORT_LEVELS: [EffortLevel; 7] = [
    EffortLevel::Off,
    EffortLevel::Minimal,
    EffortLevel::Low,
    EffortLevel::Medium,
    EffortLevel::High,
    EffortLevel::XHigh,
    EffortLevel::Max,
];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ModelRole {
    Main,
    Summary,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum EffortControl {
    Explicit,
    ProviderDefault,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ClaudeThinkingApi {
    Adaptive,
    Budget,
    None,
}

pub const FIXED_THINK_BUDGET: u64 = 16_384;

/// Parse `(major, minor)` from a Claude model leaf (e.g. `claude-sonnet-4-6`, `claude-opus-5.0`).
fn parse_claude_version(model: &str) -> Option<(u32, u32)> {
    let leaf = model_leaf(model).to_ascii_lowercase();
    if !model_looks_claude(&leaf) {
        return None;
    }
    let bytes = leaf.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i].is_ascii_digit() && (i == 0 || bytes[i - 1] == b'-' || bytes[i - 1] == b'_') {
            let start = i;
            while i < bytes.len() && bytes[i].is_ascii_digit() {
                i += 1;
            }
            if let Ok(major) = leaf[start..i].parse::<u32>()
                && major < 20
            {
                let minor = if i + 1 < bytes.len()
                    && (bytes[i] == b'-' || bytes[i] == b'.')
                    && bytes[i + 1].is_ascii_digit()
                {
                    let mstart = i + 1;
                    let mut mend = mstart;
                    while mend < bytes.len() && bytes[mend].is_ascii_digit() {
                        mend += 1;
                    }
                    leaf[mstart..mend]
                        .parse::<u32>()
                        .ok()
                        .filter(|&m| m < 100)
                        .unwrap_or(0)
                } else {
                    0
                };
                return Some((major, minor));
            }
        }
        i += 1;
    }
    None
}

/// Thinking API family for a Claude model (`Adaptive` on 4.6+/5+, `Budget` on 4.0–4.5, `None` otherwise).
pub fn claude_thinking_api(model: &str) -> ClaudeThinkingApi {
    let Some((major, minor)) = parse_claude_version(model) else {
        return ClaudeThinkingApi::None;
    };
    if major >= 5 || (major == 4 && minor >= 6) {
        ClaudeThinkingApi::Adaptive
    } else if major == 4 {
        ClaudeThinkingApi::Budget
    } else {
        ClaudeThinkingApi::None
    }
}

/// Claude Opus 4.5 composes `output_config.effort` alongside budget thinking.
pub fn opus45_composes_effort(model: &str) -> bool {
    let leaf = model_leaf(model).to_ascii_lowercase();
    leaf.contains("opus") && parse_claude_version(&leaf) == Some((4, 5))
}

/// Token budget for legacy Claude 4.0–4.5 budget thinking.
pub fn claude_budget_tokens(effort: EffortLevel) -> Option<u64> {
    match effort {
        EffortLevel::Off => None,
        EffortLevel::Minimal => Some(1_024),
        EffortLevel::Low => Some(2_048),
        EffortLevel::Medium => Some(8_192),
        EffortLevel::High | EffortLevel::XHigh | EffortLevel::Max => Some(FIXED_THINK_BUDGET),
    }
}

/// Anthropic server-side web_search tool version supported by `model`.
pub fn anthropic_web_search_tool_type(model: &str) -> &'static str {
    match parse_claude_version(model) {
        Some((major, minor)) if major >= 5 || (major == 4 && minor >= 6) => "web_search_20260209",
        _ => "web_search_20250305",
    }
}

fn parse_gpt_version(leaf: &str) -> Option<(u32, u32)> {
    let rest = leaf.strip_prefix("gpt-")?;
    let mut parts = rest.split(['.', '-']);
    let major: u32 = parts.next()?.parse().ok()?;
    let minor: u32 = parts
        .next()
        .and_then(|s| s.parse::<u32>().ok())
        .unwrap_or(0);
    Some((major, minor))
}

/// True for GPT-5.6+ and GPT-6+ families that accept explicit Responses cache options/breakpoints.
pub fn is_gpt56_or_later_model(model: &str) -> bool {
    let leaf = model_leaf(model).to_ascii_lowercase();
    matches!(
        parse_gpt_version(&leaf),
        Some((major, minor)) if major >= 6 || (major == 5 && minor >= 6)
    )
}

/// True for OpenAI o-series reasoning models (`o1*`, `o3*`, `o4*`).
pub fn is_o_series_model(model: &str) -> bool {
    let leaf = model_leaf(model).to_ascii_lowercase();
    leaf.starts_with('o') && leaf.as_bytes().get(1).is_some_and(u8::is_ascii_digit)
}

/// OpenAI/Codex and Meta Muse reasoning models accept `include: ["reasoning.encrypted_content"]`
/// on Responses endpoints (verified against OpenRouter `/api/v1/responses` for `meta/muse-ember-1.1`).
pub fn include_encrypted_reasoning(provider: ProviderId, model: &str) -> bool {
    if provider == ProviderId::Xai || model_looks_grok(model) {
        return false;
    }
    provider == ProviderId::OpenAiCodex || model_looks_openai(model) || model_looks_muse(model)
}

fn openai_context_window(leaf: &str) -> Option<u64> {
    if leaf.ends_with("-chat-latest") || leaf == "gpt-5.3-codex-spark" {
        return Some(UNKNOWN_CONTEXT_FLOOR);
    }
    if leaf.starts_with("gpt-6") {
        return Some(OPENAI_MODERN_CONTEXT_WINDOW);
    }
    if let Some((major, minor)) = parse_gpt_version(leaf)
        && major == 5
    {
        if (4..=9).contains(&minor) && !leaf.ends_with("-mini") && !leaf.ends_with("-nano") {
            return Some(OPENAI_MODERN_CONTEXT_WINDOW);
        }
        return Some(OPENAI_GPT5_CONTEXT_WINDOW);
    }
    if is_o_series_model(leaf) {
        return Some(OPENAI_O_SERIES_CONTEXT_WINDOW);
    }
    if leaf.starts_with("gpt-4o") {
        return Some(UNKNOWN_CONTEXT_FLOOR);
    }
    None
}

/// Fallback context window when live catalog metadata is unavailable.
pub fn fallback_context_window(provider: ProviderId, model: &str) -> u64 {
    let leaf = model_leaf(model).to_ascii_lowercase();
    if leaf.contains("haiku") {
        return ANTHROPIC_HAIKU_CONTEXT_WINDOW;
    }
    if provider == ProviderId::Xai || model_looks_grok(&leaf) {
        return XAI_DEFAULT_CONTEXT_WINDOW;
    }
    if model_looks_muse(&leaf) {
        return if leaf.starts_with("muse-glimmer-30b") {
            131_072
        } else {
            GOOGLE_DEFAULT_CONTEXT_WINDOW
        };
    }
    if leaf.starts_with("deepseek-v4") {
        return DEEPSEEK_V4_CONTEXT_WINDOW;
    }
    if provider == ProviderId::OpenAiCodex {
        // OpenAI Codex /codex/models reports `context_window = 272_000` (operational / long-context
        // pricing boundary) separately from `max_context_window = 1_050_000`. Match that base
        // boundary before the live catalog arrives so ctx% and compaction never jump mid-session.
        return openai_context_window(&leaf).map_or(OPENAI_CODEX_DEFAULT_CONTEXT_WINDOW, |w| {
            w.min(OPENAI_CODEX_DEFAULT_CONTEXT_WINDOW)
        });
    }
    if provider == ProviderId::Google {
        return if model_looks_gemini(&leaf) && !model_looks_gemma(&leaf) {
            GOOGLE_DEFAULT_CONTEXT_WINDOW
        } else {
            UNKNOWN_CONTEXT_FLOOR
        };
    }
    if provider == ProviderId::Anthropic {
        return ANTHROPIC_DEFAULT_CONTEXT_WINDOW;
    }
    if provider == ProviderId::AlibabaCodingPlan {
        if leaf.starts_with("qwen3") {
            return 1_000_000;
        }
        if leaf.starts_with("kimi-k2") {
            return 262_144;
        }
        if leaf.starts_with("glm-5") {
            return 202_752;
        }
        if leaf.starts_with("minimax-m2") {
            return 196_608;
        }
        return 200_000;
    }
    if provider == ProviderId::Mistral {
        if leaf.starts_with("mistral-large-4") || leaf == "mistral-large-latest" {
            return 1_048_576;
        }
        if leaf.starts_with("codestral")
            || leaf.starts_with("devstral")
            || leaf.starts_with("mistral-medium")
            || leaf.starts_with("mistral-small")
            || leaf.starts_with("magistral")
        {
            return 262_144;
        }
        return 131_072;
    }
    openai_context_window(&leaf).unwrap_or(UNKNOWN_CONTEXT_FLOOR)
}

fn gemini_supported_efforts(leaf: &str) -> Vec<EffortLevel> {
    if !model_looks_gemini(leaf) || model_looks_gemma(leaf) {
        return Vec::new();
    }
    if leaf.contains("gemini-3") && leaf.contains("pro") {
        vec![EffortLevel::Low, EffortLevel::High]
    } else if leaf.contains("gemini-3.7") && leaf.contains("flash") {
        vec![EffortLevel::Low, EffortLevel::Medium, EffortLevel::High]
    } else if leaf.contains("gemini-4") {
        vec![
            EffortLevel::Minimal,
            EffortLevel::Low,
            EffortLevel::Medium,
            EffortLevel::High,
            EffortLevel::XHigh,
        ]
    } else {
        vec![
            EffortLevel::Minimal,
            EffortLevel::Low,
            EffortLevel::Medium,
            EffortLevel::High,
        ]
    }
}

fn grok_is_non_reasoning(leaf: &str) -> bool {
    leaf.contains("non-reasoning") || leaf.ends_with("-fast-non-reasoning")
}

/// Supported reasoning effort levels for a provider/model/protocol route.
pub fn supported_effort_levels(
    provider: ProviderId,
    model: &str,
    protocol: ProviderProtocol,
    catalog_levels: Option<&[EffortLevel]>,
) -> Vec<EffortLevel> {
    if let Some(levels) = catalog_levels
        && !levels.is_empty()
    {
        return levels.to_vec();
    }
    let leaf = model_leaf(model).to_ascii_lowercase();
    match protocol {
        ProviderProtocol::AnthropicMessages => match claude_thinking_api(&leaf) {
            ClaudeThinkingApi::Adaptive => vec![
                EffortLevel::Off,
                EffortLevel::Low,
                EffortLevel::Medium,
                EffortLevel::High,
                EffortLevel::XHigh,
                EffortLevel::Max,
            ],
            ClaudeThinkingApi::Budget => vec![
                EffortLevel::Off,
                EffortLevel::Low,
                EffortLevel::Medium,
                EffortLevel::High,
                EffortLevel::XHigh,
            ],
            ClaudeThinkingApi::None => Vec::new(),
        },
        ProviderProtocol::OpenAiResponses | ProviderProtocol::OpenAiCodexResponses => {
            if grok_is_non_reasoning(&leaf) {
                Vec::new()
            } else if model_looks_muse(&leaf) || model_looks_grok(&leaf) {
                vec![EffortLevel::Low, EffortLevel::Medium, EffortLevel::High]
            } else if model_looks_openai(&leaf)
                || matches!(provider, ProviderId::OpenAi | ProviderId::OpenAiCodex)
            {
                vec![
                    EffortLevel::Off,
                    EffortLevel::Minimal,
                    EffortLevel::Low,
                    EffortLevel::Medium,
                    EffortLevel::High,
                    EffortLevel::XHigh,
                ]
            } else {
                vec![EffortLevel::Low, EffortLevel::Medium, EffortLevel::High]
            }
        }
        ProviderProtocol::GoogleGenerate => gemini_supported_efforts(&leaf),
        ProviderProtocol::OpenAiCompletions => {
            if provider == ProviderId::Google {
                gemini_supported_efforts(&leaf)
            } else if provider == ProviderId::AlibabaCodingPlan {
                if leaf.starts_with("minimax-m2") {
                    Vec::new()
                } else {
                    vec![EffortLevel::Off, EffortLevel::High]
                }
            } else if provider == ProviderId::Mistral {
                if leaf.starts_with("mistral-large-4") || leaf == "mistral-large-latest" {
                    vec![EffortLevel::Low, EffortLevel::Medium, EffortLevel::High]
                } else if leaf.starts_with("mistral-small")
                    || leaf.starts_with("mistral-medium")
                    || leaf.starts_with("magistral")
                {
                    vec![EffortLevel::Off, EffortLevel::High]
                } else {
                    Vec::new()
                }
            } else if matches!(
                provider,
                ProviderId::OpenCodeGo | ProviderId::OpenCodeZen | ProviderId::OpenRouter
            ) {
                vec![EffortLevel::Low, EffortLevel::Medium, EffortLevel::High]
            } else {
                Vec::new()
            }
        }
    }
}

/// Clamp `requested` effort to the nearest supported level on the active route.
/// Walks **up** first (`v0.1.80:capabilities.ts:clampEffortLevel`), then falls back downward.
pub fn clamp_effort(
    requested: EffortLevel,
    supported: &[EffortLevel],
) -> (EffortLevel, EffortControl) {
    if supported.is_empty() {
        return (EffortLevel::Medium, EffortControl::ProviderDefault);
    }
    if supported.contains(&requested) {
        return (requested, EffortControl::Explicit);
    }
    if let Some(higher) = supported
        .iter()
        .copied()
        .filter(|&lvl| lvl > requested)
        .min()
    {
        return (higher, EffortControl::Explicit);
    }
    let lower = supported
        .iter()
        .copied()
        .filter(|&lvl| lvl < requested)
        .max()
        .unwrap_or(requested);
    (lower, EffortControl::Explicit)
}

fn extract_error_text(detail: &str) -> String {
    crate::protocol::client::parse_error_message(detail)
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| detail.to_string())
}

const HISTORY_OR_SIGNATURE_EXCLUSIONS: [&str; 7] = [
    "messages.",
    "input[",
    "redacted_thinking",
    "signature",
    "`thinking`",
    "of type 'reasoning'",
    "of type \"reasoning\"",
];

/// Detect HTTP 400/422 responses that reject reasoning/effort/thinking request parameters.
pub fn is_reasoning_effort_rejected(status: u16, detail: &str) -> bool {
    if !matches!(status, 400 | 422) || detail.is_empty() {
        return false;
    }
    let lower = extract_error_text(detail).to_ascii_lowercase();
    if HISTORY_OR_SIGNATURE_EXCLUSIONS
        .iter()
        .any(|kw| lower.contains(kw))
    {
        return false;
    }
    if lower.contains("reasoning_effort")
        || lower.contains("reasoning.effort")
        || lower.contains("enable_thinking")
        || lower.contains("thinking_level")
        || lower.contains("thinkinglevel")
        || lower.contains("budget_tokens")
        || lower.contains("thinking_config")
        || lower.contains("thinkingconfig")
        || lower.contains("output_config")
    {
        return true;
    }
    let has_reject_verb = [
        "unsupported",
        "invalid",
        "unknown",
        "unrecognized",
        "not supported",
        "not allowed",
        "does not support",
        "cannot",
        "must be",
        "expected",
        "bad value",
    ]
    .iter()
    .any(|kw| lower.contains(kw));
    if !has_reject_verb {
        return false;
    }
    let scrubbed = lower
        .replace("reasoning_content", "")
        .replace("reasoning_details", "")
        .replace("reasoning_tokens", "")
        .replace("thinking block", "")
        .replace("thinking_block", "");
    scrubbed.contains("reasoning") || scrubbed.contains("effort") || scrubbed.contains("thinking")
}

/// Detect HTTP 400 responses that reject `include: ["reasoning.encrypted_content"]`.
pub fn is_include_encrypted_reasoning_rejected(status: u16, detail: &str) -> bool {
    if status != 400 || detail.is_empty() {
        return false;
    }
    let lower = extract_error_text(detail).to_ascii_lowercase();
    if lower.contains("encrypted_content") {
        return true;
    }
    let mentions_include_param = [
        "'include'",
        "\"include\"",
        "`include`",
        "parameter: include",
        "unknown field include",
        "unrecognized field include",
    ]
    .iter()
    .any(|kw| lower.contains(kw));
    mentions_include_param
        && [
            "unsupported",
            "invalid",
            "unknown",
            "unrecognized",
            "not supported",
            "not allowed",
            "unexpected",
            "does not support",
        ]
        .iter()
        .any(|kw| lower.contains(kw))
}

/// Strip protocol-specific reasoning/effort controls from a request body for 400 fallback retry.
pub fn strip_reasoning_effort_from_body(
    body: &serde_json::Value,
    protocol: ProviderProtocol,
) -> Option<serde_json::Value> {
    let mut next = body.clone();
    let obj = next.as_object_mut()?;
    let mut changed = false;
    match protocol {
        ProviderProtocol::OpenAiResponses | ProviderProtocol::OpenAiCodexResponses => {
            if obj.remove("reasoning").is_some() {
                changed = true;
            }
            if obj.remove("include").is_some() {
                changed = true;
            }
        }
        ProviderProtocol::OpenAiCompletions => {
            if obj.remove("reasoning_effort").is_some() {
                changed = true;
            }
            if obj.remove("enable_thinking").is_some() {
                changed = true;
            }
            if obj.remove("reasoning").is_some() {
                changed = true;
            }
            if let Some(google) = obj.get_mut("google").and_then(|v| v.as_object_mut())
                && google.remove("thinking_config").is_some()
            {
                changed = true;
                if google.is_empty() {
                    obj.remove("google");
                }
            }
        }
        ProviderProtocol::AnthropicMessages => {
            if obj.remove("thinking").is_some() {
                changed = true;
            }
            if obj.remove("output_config").is_some() {
                changed = true;
            }
        }
        ProviderProtocol::GoogleGenerate => {
            if let Some(cfg) = obj
                .get_mut("generationConfig")
                .and_then(|v| v.as_object_mut())
                && cfg.remove("thinkingConfig").is_some()
            {
                changed = true;
            }
        }
    }
    changed.then_some(next)
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct ModelRates {
    pub input_per_m: f64,
    pub output_per_m: f64,
    pub cache_read_per_m: f64,
    pub cache_write_per_m: f64,
}

/// Disjoint per-turn token counts normalized across all wire protocols.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct TurnTokenUsage {
    pub uncached_input_tokens: u64,
    pub output_tokens: u64,
    pub cache_read_tokens: u64,
    pub cache_write_tokens: u64,
    pub reported_usd: Option<f64>,
}

/// Estimate turn dollar cost from provider-reported USD or `models.dev` per-1M rates.
pub fn estimate_turn_cost_usd(usage: TurnTokenUsage, rates: ModelRates) -> f64 {
    if let Some(usd) = usage.reported_usd
        && usd.is_finite()
        && usd >= 0.0
    {
        return usd;
    }
    let m = 1_000_000.0;
    (usage.uncached_input_tokens as f64 * rates.input_per_m
        + usage.cache_read_tokens as f64 * rates.cache_read_per_m
        + usage.cache_write_tokens as f64 * rates.cache_write_per_m
        + usage.output_tokens as f64 * rates.output_per_m)
        / m
}

/// Estimate extra dollar cost above the cache-read rate for missed prefix tokens.
pub fn estimate_waste_cost_usd(missed_tokens: u64, rates: ModelRates) -> f64 {
    let delta_per_m = (rates.input_per_m - rates.cache_read_per_m).max(0.0);
    (missed_tokens as f64 * delta_per_m) / 1_000_000.0
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn effort_rejection_detection_and_body_stripping_cover_thinking_google_and_include() {
        assert!(is_reasoning_effort_rejected(
            400,
            "thinking.budget_tokens must be less than max_tokens"
        ));
        assert!(is_reasoning_effort_rejected(
            400,
            "thinking is not supported for this model"
        ));
        assert!(!is_reasoning_effort_rejected(
            400,
            "invalid signature in thinking block"
        ));
        assert!(is_include_encrypted_reasoning_rejected(
            400,
            "Unknown parameter: include"
        ));
        assert!(is_include_encrypted_reasoning_rejected(
            400,
            "reasoning.encrypted_content is not supported"
        ));

        let google_body = json!({
            "model": "gemini-4-neon",
            "google": { "thinking_config": { "thinking_level": "xhigh", "include_thoughts": true } }
        });
        let stripped =
            strip_reasoning_effort_from_body(&google_body, ProviderProtocol::OpenAiCompletions)
                .unwrap();
        assert!(stripped.get("google").is_none());

        let resp_body = json!({
            "model": "gpt-6-sol",
            "reasoning": { "effort": "high" },
            "include": ["reasoning.encrypted_content"]
        });
        let stripped_resp =
            strip_reasoning_effort_from_body(&resp_body, ProviderProtocol::OpenAiResponses)
                .unwrap();
        assert!(stripped_resp.get("reasoning").is_none());
        assert!(stripped_resp.get("include").is_none());

        assert!(include_encrypted_reasoning(ProviderId::OpenAi, "gpt-6-sol"));
        assert!(include_encrypted_reasoning(
            ProviderId::OpenRouter,
            "openai/gpt-6-sol"
        ));
        assert!(include_encrypted_reasoning(
            ProviderId::OpenRouter,
            "meta/muse-ember-1.1"
        ));
        assert!(!include_encrypted_reasoning(
            ProviderId::OpenRouter,
            "anthropic/claude-sonnet-5"
        ));
        assert!(!include_encrypted_reasoning(ProviderId::Xai, "grok-4.7"));
        assert_eq!(
            fallback_context_window(ProviderId::OpenRouter, "meta/muse-ember-1.1"),
            GOOGLE_DEFAULT_CONTEXT_WINDOW
        );
        assert_eq!(
            fallback_context_window(ProviderId::OpenRouter, "meta/muse-glimmer-30b"),
            131_072
        );

        let g4 = supported_effort_levels(
            ProviderId::Google,
            "gemini-4-neon",
            ProviderProtocol::OpenAiCompletions,
            None,
        );
        assert!(g4.contains(&EffortLevel::XHigh));

        // Alibaba Coding Plan: enable_thinking rejection/stripping and effort clamping.
        assert!(is_reasoning_effort_rejected(
            400,
            "Unknown parameter: enable_thinking"
        ));
        assert!(is_reasoning_effort_rejected(
            422,
            "Extra inputs are not permitted: reasoning_effort"
        ));
        let ali_body = json!({ "model": "MiniMax-M2.5", "enable_thinking": false });
        let stripped_ali =
            strip_reasoning_effort_from_body(&ali_body, ProviderProtocol::OpenAiCompletions)
                .unwrap();
        assert!(stripped_ali.get("enable_thinking").is_none());
        assert_eq!(
            supported_effort_levels(
                ProviderId::AlibabaCodingPlan,
                "qwen3.7-plus",
                ProviderProtocol::OpenAiCompletions,
                None,
            ),
            vec![EffortLevel::Off, EffortLevel::High]
        );
        assert!(
            supported_effort_levels(
                ProviderId::AlibabaCodingPlan,
                "MiniMax-M2.5",
                ProviderProtocol::OpenAiCompletions,
                None,
            )
            .is_empty()
        );
        assert_eq!(
            fallback_context_window(ProviderId::AlibabaCodingPlan, "qwen3.7-plus"),
            1_000_000
        );

        // Mistral: model-specific reasoning effort levels and context fallbacks.
        assert_eq!(
            supported_effort_levels(
                ProviderId::Mistral,
                "mistral-large-latest",
                ProviderProtocol::OpenAiCompletions,
                None,
            ),
            vec![EffortLevel::Low, EffortLevel::Medium, EffortLevel::High]
        );
        assert_eq!(
            supported_effort_levels(
                ProviderId::Mistral,
                "mistral-small-latest",
                ProviderProtocol::OpenAiCompletions,
                None,
            ),
            vec![EffortLevel::Off, EffortLevel::High]
        );
        assert!(
            supported_effort_levels(
                ProviderId::Mistral,
                "codestral-latest",
                ProviderProtocol::OpenAiCompletions,
                None,
            )
            .is_empty()
        );
        assert_eq!(
            fallback_context_window(ProviderId::Mistral, "mistral-large-latest"),
            1_048_576
        );

        // OpenAI Codex operational context boundary (272k) vs direct OpenAI API (1.05M),
        // and DeepSeek V4/V4.1 native 1M context window.
        assert_eq!(
            fallback_context_window(ProviderId::OpenAiCodex, "gpt-6.3-astra"),
            OPENAI_CODEX_DEFAULT_CONTEXT_WINDOW
        );
        assert_eq!(
            fallback_context_window(ProviderId::OpenAiCodex, "gpt-5.4"),
            OPENAI_CODEX_DEFAULT_CONTEXT_WINDOW
        );
        assert_eq!(
            fallback_context_window(ProviderId::OpenAiCodex, "gpt-5.3-codex-spark"),
            UNKNOWN_CONTEXT_FLOOR
        );
        assert_eq!(
            fallback_context_window(ProviderId::OpenAi, "gpt-6.3-astra"),
            OPENAI_MODERN_CONTEXT_WINDOW
        );
        assert_eq!(
            fallback_context_window(ProviderId::OpenCodeGo, "deepseek-v4.1-flash"),
            DEEPSEEK_V4_CONTEXT_WINDOW
        );
        assert_eq!(
            fallback_context_window(ProviderId::OpenRouter, "deepseek/deepseek-v4-pro"),
            DEEPSEEK_V4_CONTEXT_WINDOW
        );
    }

    #[test]
    fn rejection_classifiers_avoid_json_envelope_and_history_false_positives() {
        // JSON envelope with "invalid_request_error" must not trigger effort rejection on prose.
        assert!(!is_reasoning_effort_rejected(
            400,
            r#"{"type":"error","error":{"type":"invalid_request_error","message":"Request failed while reasoning about tool schema"}}"#
        ));
        assert!(!is_reasoning_effort_rejected(
            400,
            r#"{"error":{"type":"invalid_request_error","message":"messages.1.content.0: `thinking` or `redacted_thinking` blocks in the latest assistant message cannot be modified"}}"#
        ));
        assert!(!is_reasoning_effort_rejected(
            400,
            r#"{"error":{"type":"invalid_request_error","message":"Item 'rs_1' of type 'reasoning' was provided without its required following item."}}"#
        ));
        assert!(!is_reasoning_effort_rejected(
            400,
            r#"{"error":{"type":"invalid_request_error","message":"input[2]: unsupported reasoning item"}}"#
        ));
        assert!(!is_reasoning_effort_rejected(
            400,
            r#"{"error":{"type":"invalid_request_error","message":"Invalid signature on thinking block"}}"#
        ));
        // True positives inside JSON envelopes still match.
        assert!(is_reasoning_effort_rejected(
            400,
            r#"{"error":{"type":"invalid_request_error","message":"Unsupported parameter: reasoning.effort"}}"#
        ));
        assert!(is_reasoning_effort_rejected(
            400,
            r#"{"error":{"type":"invalid_request_error","message":"thinking is not supported for this model"}}"#
        ));

        // Bare English "include" must NOT trigger include rejection even inside invalid_request_error.
        assert!(!is_include_encrypted_reasoning_rejected(
            400,
            r#"{"error":{"type":"invalid_request_error","message":"Messages must include at least one user turn"}}"#
        ));
        assert!(!is_include_encrypted_reasoning_rejected(
            400,
            "Invalid request: tools array must include name"
        ));
        // Parameter-specific phrasings still match.
        assert!(is_include_encrypted_reasoning_rejected(
            400,
            r#"{"error":{"type":"invalid_request_error","message":"Unknown parameter: 'include'."}}"#
        ));
        assert!(is_include_encrypted_reasoning_rejected(
            400,
            r#"{"error":{"message":"unrecognized field \"include\""}}"#
        ));
        assert!(is_include_encrypted_reasoning_rejected(
            400,
            "unknown field include"
        ));
        assert!(is_include_encrypted_reasoning_rejected(
            400,
            "unrecognized field include"
        ));
    }
}
