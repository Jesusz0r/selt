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

fn is_legacy_haiku(leaf: &str) -> bool {
    if !leaf.contains("haiku") {
        return false;
    }
    leaf.contains("haiku-4")
        || leaf.contains("haiku-3")
        || leaf.contains("haiku-2")
        || !leaf.contains("haiku-5")
}

fn openai_context_window(leaf: &str) -> Option<u64> {
    if leaf.ends_with("-chat-latest") || leaf == "gpt-5.3-codex-spark" {
        return Some(UNKNOWN_CONTEXT_FLOOR);
    }
    if leaf.starts_with("gpt-6") {
        return Some(OPENAI_MODERN_CONTEXT_WINDOW);
    }
    if let Some(rest) = leaf.strip_prefix("gpt-5.")
        && let Some(minor) = rest
            .chars()
            .take_while(|c| c.is_ascii_digit())
            .collect::<String>()
            .parse::<u32>()
            .ok()
    {
        if (4..=9).contains(&minor) && !leaf.ends_with("-mini") && !leaf.ends_with("-nano") {
            return Some(OPENAI_MODERN_CONTEXT_WINDOW);
        }
        return Some(OPENAI_GPT5_CONTEXT_WINDOW);
    }
    if leaf == "gpt-5" || leaf.starts_with("gpt-5-") {
        return Some(OPENAI_GPT5_CONTEXT_WINDOW);
    }
    if leaf.starts_with('o') && leaf.as_bytes().get(1).is_some_and(u8::is_ascii_digit) {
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
    if is_legacy_haiku(&leaf) {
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
    if provider == ProviderId::Anthropic || model_looks_claude(&leaf) {
        return ANTHROPIC_DEFAULT_CONTEXT_WINDOW;
    }
    if model_looks_gemini(&leaf) && !model_looks_gemma(&leaf) {
        return GOOGLE_DEFAULT_CONTEXT_WINDOW;
    }
    openai_context_window(&leaf).unwrap_or(UNKNOWN_CONTEXT_FLOOR)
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
