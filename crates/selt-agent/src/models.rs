//! Model context-window fallbacks, effort-level clamping, and token cost estimation.

use serde::{Deserialize, Serialize};

use crate::providers::{
    ProviderId, ProviderProtocol, model_leaf, model_looks_claude, model_looks_gemini,
    model_looks_grok, model_looks_openai,
};

pub const UNKNOWN_CONTEXT_FLOOR: u64 = 128_000;
pub const ANTHROPIC_HAIKU_CONTEXT_WINDOW: u64 = 200_000;
pub const ANTHROPIC_DEFAULT_CONTEXT_WINDOW: u64 = 1_000_000;
pub const GOOGLE_DEFAULT_CONTEXT_WINDOW: u64 = 1_048_576;
pub const XAI_DEFAULT_CONTEXT_WINDOW: u64 = 500_000;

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

/// Fallback context window when live catalog metadata is unavailable.
pub fn fallback_context_window(provider: ProviderId, model: &str) -> u64 {
    let leaf = model_leaf(model).to_ascii_lowercase();
    match provider {
        ProviderId::Anthropic => {
            if leaf.contains("haiku") {
                ANTHROPIC_HAIKU_CONTEXT_WINDOW
            } else {
                ANTHROPIC_DEFAULT_CONTEXT_WINDOW
            }
        }
        ProviderId::Google => GOOGLE_DEFAULT_CONTEXT_WINDOW,
        ProviderId::Xai => XAI_DEFAULT_CONTEXT_WINDOW,
        _ => {
            if model_looks_claude(&leaf) {
                if leaf.contains("haiku") {
                    ANTHROPIC_HAIKU_CONTEXT_WINDOW
                } else {
                    ANTHROPIC_DEFAULT_CONTEXT_WINDOW
                }
            } else if model_looks_gemini(&leaf) {
                GOOGLE_DEFAULT_CONTEXT_WINDOW
            } else if model_looks_grok(&leaf) {
                XAI_DEFAULT_CONTEXT_WINDOW
            } else {
                UNKNOWN_CONTEXT_FLOOR
            }
        }
    }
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
        ProviderProtocol::AnthropicMessages => {
            if model_looks_claude(&leaf) {
                vec![
                    EffortLevel::Off,
                    EffortLevel::Low,
                    EffortLevel::Medium,
                    EffortLevel::High,
                    EffortLevel::XHigh,
                    EffortLevel::Max,
                ]
            } else {
                Vec::new()
            }
        }
        ProviderProtocol::OpenAiResponses | ProviderProtocol::OpenAiCodexResponses => {
            if model_looks_openai(&leaf) || provider == ProviderId::OpenAi {
                vec![
                    EffortLevel::Off,
                    EffortLevel::Minimal,
                    EffortLevel::Low,
                    EffortLevel::Medium,
                    EffortLevel::High,
                    EffortLevel::XHigh,
                ]
            } else if leaf.contains("non-reasoning") || leaf.ends_with("-fast-non-reasoning") {
                Vec::new()
            } else {
                vec![EffortLevel::Low, EffortLevel::Medium, EffortLevel::High]
            }
        }
        ProviderProtocol::GoogleGenerate => {
            if model_looks_gemini(&leaf) {
                vec![EffortLevel::Low, EffortLevel::Medium, EffortLevel::High]
            } else {
                Vec::new()
            }
        }
        ProviderProtocol::OpenAiCompletions => {
            if matches!(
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
    // Walk down first, then fall back to nearest higher level.
    if let Some(&lower) = supported.iter().rev().find(|&&lvl| lvl < requested) {
        return (lower, EffortControl::Explicit);
    }
    let lowest_supported = supported.iter().copied().min().unwrap_or(requested);
    (lowest_supported, EffortControl::Explicit)
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct ModelRates {
    pub input_per_m: f64,
    pub output_per_m: f64,
    pub cache_read_per_m: f64,
    pub cache_write_per_m: f64,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct TurnTokenUsage {
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cache_read_tokens: u64,
    pub cache_write_tokens: u64,
}

/// Estimate turn dollar cost from `models.dev` per-1M token rates.
pub fn estimate_turn_cost_usd(usage: TurnTokenUsage, rates: ModelRates) -> f64 {
    let uncached_input = usage
        .input_tokens
        .saturating_sub(usage.cache_read_tokens)
        .saturating_sub(usage.cache_write_tokens);
    let m = 1_000_000.0;
    (uncached_input as f64 * rates.input_per_m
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
