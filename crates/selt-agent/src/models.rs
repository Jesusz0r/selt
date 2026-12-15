//! Model context-window fallbacks, effort-level clamping, and token cost estimation.

use serde::{Deserialize, Serialize};

use crate::providers::{
    ProviderId, ProviderProtocol, model_leaf, model_looks_claude, model_looks_gemini,
    model_looks_gemma, model_looks_grok, model_looks_muse_spark, model_looks_openai,
};

pub const UNKNOWN_CONTEXT_FLOOR: u64 = 128_000;
pub const ANTHROPIC_HAIKU_CONTEXT_WINDOW: u64 = 200_000;
pub const ANTHROPIC_DEFAULT_CONTEXT_WINDOW: u64 = 1_000_000;
pub const GOOGLE_DEFAULT_CONTEXT_WINDOW: u64 = 1_048_576;
pub const XAI_DEFAULT_CONTEXT_WINDOW: u64 = 500_000;
pub const OPENAI_MODERN_CONTEXT_WINDOW: u64 = 1_050_000;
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

/// Grok rejects OpenAI encrypted-reasoning `include` on xAI, Zen, and OpenRouter.
pub fn include_encrypted_reasoning(provider: ProviderId, model: &str) -> bool {
    if provider == ProviderId::Xai {
        return false;
    }
    if model_looks_grok(model) {
        return false;
    }
    true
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
    if model_looks_muse_spark(&leaf) {
        return GOOGLE_DEFAULT_CONTEXT_WINDOW;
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
            } else if model_looks_muse_spark(&leaf) || model_looks_grok(&leaf) {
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

/// Detect HTTP 400 responses that reject reasoning/effort request parameters.
pub fn is_reasoning_effort_rejected(status: u16, detail: &str) -> bool {
    if status != 400 || detail.is_empty() {
        return false;
    }
    let lower = detail.to_ascii_lowercase();
    if lower.contains("reasoning_effort")
        || lower.contains("reasoning.effort")
        || lower.contains("thinking_level")
        || lower.contains("thinkinglevel")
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
        .replace("reasoning_tokens", "");
    scrubbed.contains("reasoning") || scrubbed.contains("effort")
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
        }
        ProviderProtocol::OpenAiCompletions => {
            if obj.remove("reasoning_effort").is_some() {
                changed = true;
            }
            if obj.remove("reasoning").is_some() {
                changed = true;
            }
            if let Some(extra) = obj.get_mut("extra_body").and_then(|v| v.as_object_mut())
                && let Some(google) = extra.get_mut("google").and_then(|v| v.as_object_mut())
                && google.remove("thinking_config").is_some()
            {
                changed = true;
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
