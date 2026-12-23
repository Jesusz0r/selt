//! Provider definitions, wire protocols, endpoint routing, and header policies.
//!
//! Live provider documentation verified:
//! - Anthropic: https://platform.claude.com/docs/en/build-with-claude/prompt-caching
//!   and https://platform.claude.com/docs/en/about-claude/models/overview
//! - OpenAI: https://developers.openai.com/api/docs/guides/prompt-caching
//!   and https://developers.openai.com/api/docs/models
//! - Gemini: https://ai.google.dev/gemini-api/docs/caching
//!   and https://ai.google.dev/gemini-api/docs/models
//! - xAI: https://docs.x.ai/developers/advanced-api-usage/prompt-caching
//!   and https://docs.x.ai
//! - OpenRouter: https://openrouter.ai/docs/guides/best-practices/prompt-caching
//!   and https://openrouter.ai/docs
//! - OpenCode Zen / Go: https://opencode.ai/docs/zen and https://opencode.ai/docs/go
//! - GitHub Copilot: https://docs.github.com/en/copilot
//! - Alibaba Cloud Coding Plan: https://www.alibabacloud.com/help/en/model-studio/coding-plan
//!   and https://www.alibabacloud.com/help/en/model-studio/deep-thinking
//! - Mistral AI: https://docs.mistral.ai, https://docs.mistral.ai/studio/conversations/reasoning,
//!   https://docs.mistral.ai/inference/conversations/advanced/prompt-caching,
//!   https://auth.mistral.ai/.well-known/openid-configuration,
//!   and https://github.com/mistralai/mistral-vibe

use std::collections::BTreeMap;

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use serde::{Deserialize, Serialize};

pub const OPENAI_CODEX_ORIGINATOR: &str = "codex_cli_rs";
pub const OPENAI_CODEX_CLIENT_VERSION: &str = "1.0.0";
pub const ANTHROPIC_VERSION: &str = "2023-06-01";
const OPENAI_JWT_AUTH: &str = "https://api.openai.com/auth";

/// All 11 supported providers in canonical authentication priority order.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub enum ProviderId {
    #[serde(rename = "anthropic")]
    Anthropic,
    #[serde(rename = "openai")]
    OpenAi,
    #[serde(rename = "openai-codex")]
    OpenAiCodex,
    #[serde(rename = "github-copilot")]
    GithubCopilot,
    #[serde(rename = "xai")]
    Xai,
    #[serde(rename = "google")]
    Google,
    #[serde(rename = "mistral")]
    Mistral,
    #[serde(rename = "openrouter")]
    OpenRouter,
    #[serde(rename = "alibaba-coding-plan")]
    AlibabaCodingPlan,
    #[serde(rename = "opencode-go")]
    OpenCodeGo,
    #[serde(rename = "opencode-zen")]
    OpenCodeZen,
}

pub const SUPPORTED_PROVIDERS: [ProviderId; 11] = [
    ProviderId::Anthropic,
    ProviderId::OpenAi,
    ProviderId::OpenAiCodex,
    ProviderId::GithubCopilot,
    ProviderId::Xai,
    ProviderId::Google,
    ProviderId::Mistral,
    ProviderId::OpenRouter,
    ProviderId::AlibabaCodingPlan,
    ProviderId::OpenCodeGo,
    ProviderId::OpenCodeZen,
];

/// Canonical authentication discovery order (`v0.1.80:auth/providers/index.ts`).
pub const AUTH_PROVIDER_ORDER: [ProviderId; 11] = [
    ProviderId::Anthropic,
    ProviderId::OpenAiCodex,
    ProviderId::GithubCopilot,
    ProviderId::OpenAi,
    ProviderId::Xai,
    ProviderId::Google,
    ProviderId::Mistral,
    ProviderId::OpenRouter,
    ProviderId::AlibabaCodingPlan,
    ProviderId::OpenCodeGo,
    ProviderId::OpenCodeZen,
];

impl ProviderId {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Anthropic => "anthropic",
            Self::OpenAi => "openai",
            Self::OpenAiCodex => "openai-codex",
            Self::GithubCopilot => "github-copilot",
            Self::Xai => "xai",
            Self::Google => "google",
            Self::Mistral => "mistral",
            Self::OpenRouter => "openrouter",
            Self::AlibabaCodingPlan => "alibaba-coding-plan",
            Self::OpenCodeGo => "opencode-go",
            Self::OpenCodeZen => "opencode-zen",
        }
    }

    pub fn from_id(raw: &str) -> Option<Self> {
        match raw.trim() {
            "anthropic" => Some(Self::Anthropic),
            "openai" => Some(Self::OpenAi),
            "openai-codex" => Some(Self::OpenAiCodex),
            "github-copilot" => Some(Self::GithubCopilot),
            "xai" => Some(Self::Xai),
            "google" => Some(Self::Google),
            "mistral" => Some(Self::Mistral),
            "openrouter" => Some(Self::OpenRouter),
            "alibaba-coding-plan" => Some(Self::AlibabaCodingPlan),
            "opencode-go" => Some(Self::OpenCodeGo),
            "opencode-zen" => Some(Self::OpenCodeZen),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum ProviderProtocol {
    #[serde(rename = "anthropic-messages")]
    AnthropicMessages,
    #[serde(rename = "openai-completions")]
    OpenAiCompletions,
    #[serde(rename = "openai-codex-responses")]
    OpenAiCodexResponses,
    #[serde(rename = "openai-responses")]
    OpenAiResponses,
    #[serde(rename = "google-generate")]
    GoogleGenerate,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum LoginMode {
    Browser,
    Code,
    Key,
    Device,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DefaultModels {
    pub main: &'static str,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProviderDefinition {
    pub id: ProviderId,
    pub base_url: &'static str,
    pub base_env: Option<&'static str>,
    pub env_keys: &'static [&'static str],
    pub default_models: DefaultModels,
    pub login_mode: LoginMode,
    pub unified_reasoning_levels: &'static [&'static str],
}

#[derive(Debug, Clone, Default)]
pub struct HeaderOptions {
    pub env_name: Option<String>,
    pub account_id: Option<String>,
    pub session_id: Option<String>,
    pub protocol: Option<ProviderProtocol>,
    pub codex_turn_state: Option<String>,
}

/// Strip optional `provider/` prefix to recover the bare model leaf.
pub fn model_leaf(model: &str) -> &str {
    model
        .rsplit_once('/')
        .map(|(_, leaf)| leaf)
        .unwrap_or(model)
}

pub fn model_looks_claude(model: &str) -> bool {
    let lower = model_leaf(model).to_ascii_lowercase();
    lower.contains("claude") || lower.contains("haiku")
}

pub fn model_looks_gemma(model: &str) -> bool {
    model_leaf(model).to_ascii_lowercase().contains("gemma")
}

pub fn model_looks_gemini(model: &str) -> bool {
    let lower = model_leaf(model).to_ascii_lowercase();
    lower.contains("gemini") || lower.contains("gemma")
}

pub fn model_looks_grok(model: &str) -> bool {
    model_leaf(model).to_ascii_lowercase().contains("grok")
}

pub fn model_looks_qwen(model: &str) -> bool {
    model_leaf(model).to_ascii_lowercase().contains("qwen")
}

pub fn model_looks_mistral(model: &str) -> bool {
    let lower = model_leaf(model).to_ascii_lowercase();
    lower.starts_with("mistral-")
        || lower.starts_with("codestral")
        || lower.starts_with("devstral")
        || lower.starts_with("magistral")
        || lower.starts_with("ministral")
        || lower.starts_with("pixtral")
}

pub fn model_looks_muse_spark(model: &str) -> bool {
    model_leaf(model)
        .to_ascii_lowercase()
        .starts_with("muse-spark")
}

pub fn model_looks_codex(model: &str) -> bool {
    model_leaf(model).to_ascii_lowercase().contains("codex")
}

pub fn model_looks_openai(model: &str) -> bool {
    let lower = model_leaf(model).to_ascii_lowercase();
    lower.starts_with("gpt-")
        || lower.starts_with("codex")
        || (lower.starts_with('o') && lower.as_bytes().get(1).is_some_and(u8::is_ascii_digit))
}

pub fn provider_definition(id: ProviderId) -> ProviderDefinition {
    match id {
        ProviderId::Anthropic => ProviderDefinition {
            id,
            base_url: "https://api.anthropic.com",
            base_env: Some("ANTHROPIC_BASE_URL"),
            env_keys: &["ANTHROPIC_API_KEY", "ANTHROPIC_AUTH_TOKEN"],
            default_models: DefaultModels {
                main: "claude-sonnet-5-5",
            },
            login_mode: LoginMode::Key,
            unified_reasoning_levels: &[],
        },
        ProviderId::OpenAi => ProviderDefinition {
            id,
            base_url: "https://api.openai.com/v1",
            base_env: Some("OPENAI_BASE_URL"),
            env_keys: &["OPENAI_API_KEY"],
            default_models: DefaultModels {
                main: "gpt-6.3-astra",
            },
            login_mode: LoginMode::Key,
            unified_reasoning_levels: &[],
        },
        ProviderId::OpenAiCodex => ProviderDefinition {
            id,
            base_url: "https://chatgpt.com/backend-api",
            base_env: None,
            env_keys: &[],
            default_models: DefaultModels {
                main: "gpt-6.3-astra",
            },
            login_mode: LoginMode::Browser,
            unified_reasoning_levels: &[],
        },
        ProviderId::GithubCopilot => ProviderDefinition {
            id,
            base_url: "https://api.individual.githubcopilot.com",
            base_env: None,
            env_keys: &[],
            default_models: DefaultModels {
                main: "gpt-6.1-terra",
            },
            login_mode: LoginMode::Device,
            unified_reasoning_levels: &[],
        },
        ProviderId::Xai => ProviderDefinition {
            id,
            base_url: "https://api.x.ai/v1",
            base_env: Some("XAI_BASE_URL"),
            env_keys: &["XAI_API_KEY"],
            default_models: DefaultModels { main: "grok-4.7" },
            login_mode: LoginMode::Device,
            unified_reasoning_levels: &[],
        },
        ProviderId::Google => ProviderDefinition {
            id,
            base_url: "https://generativelanguage.googleapis.com/v1beta/openai",
            base_env: None,
            env_keys: &["GEMINI_API_KEY", "GOOGLE_API_KEY"],
            default_models: DefaultModels {
                main: "gemini-4-neon",
            },
            login_mode: LoginMode::Key,
            unified_reasoning_levels: &[],
        },
        ProviderId::Mistral => ProviderDefinition {
            id,
            base_url: "https://api.mistral.ai/v1",
            base_env: Some("MISTRAL_BASE_URL"),
            env_keys: &["MISTRAL_API_KEY"],
            default_models: DefaultModels {
                main: "mistral-large-latest",
            },
            login_mode: LoginMode::Browser,
            unified_reasoning_levels: &[],
        },
        ProviderId::OpenRouter => ProviderDefinition {
            id,
            base_url: "https://openrouter.ai/api/v1",
            base_env: Some("OPENROUTER_BASE_URL"),
            env_keys: &["OPENROUTER_API_KEY"],
            default_models: DefaultModels {
                main: "openai/gpt-6-sol",
            },
            login_mode: LoginMode::Browser,
            unified_reasoning_levels: &["low", "medium", "high"],
        },
        ProviderId::AlibabaCodingPlan => ProviderDefinition {
            id,
            base_url: "https://coding-intl.dashscope.aliyuncs.com/v1",
            base_env: Some("ALIBABA_CODING_PLAN_BASE_URL"),
            env_keys: &["ALIBABA_CODING_PLAN_API_KEY"],
            default_models: DefaultModels {
                main: "qwen3.7-plus",
            },
            login_mode: LoginMode::Key,
            unified_reasoning_levels: &[],
        },
        ProviderId::OpenCodeGo => ProviderDefinition {
            id,
            base_url: "https://opencode.ai/zen/go/v1",
            base_env: None,
            env_keys: &["OPENCODE_GO_API_KEY"],
            default_models: DefaultModels { main: "glm-5.4" },
            login_mode: LoginMode::Key,
            unified_reasoning_levels: &["low", "medium", "high"],
        },
        ProviderId::OpenCodeZen => ProviderDefinition {
            id,
            base_url: "https://opencode.ai/zen/v1",
            base_env: None,
            env_keys: &["OPENCODE_API_KEY"],
            default_models: DefaultModels {
                main: "gpt-6.1-sol",
            },
            login_mode: LoginMode::Key,
            unified_reasoning_levels: &["low", "medium", "high"],
        },
    }
}

/// Map catalog advertised endpoints to the kernel wire protocol.
pub fn opencode_endpoint_protocol(supported_endpoints: &[&str]) -> Option<ProviderProtocol> {
    if supported_endpoints.contains(&"/responses") {
        Some(ProviderProtocol::OpenAiResponses)
    } else if supported_endpoints.contains(&"/messages")
        || supported_endpoints.contains(&"/v1/messages")
    {
        Some(ProviderProtocol::AnthropicMessages)
    } else if supported_endpoints.contains(&"/generateContent") {
        Some(ProviderProtocol::GoogleGenerate)
    } else if supported_endpoints.contains(&"/chat/completions") {
        Some(ProviderProtocol::OpenAiCompletions)
    } else {
        None
    }
}

/// Route an OpenCode Zen model using advertised endpoints first, then family heuristics.
pub fn zen_wire_protocol(model: &str, supported_endpoints: Option<&[&str]>) -> ProviderProtocol {
    if let Some(endpoints) = supported_endpoints
        && let Some(proto) = opencode_endpoint_protocol(endpoints)
    {
        return proto;
    }
    if model_looks_claude(model) || model_looks_qwen(model) {
        ProviderProtocol::AnthropicMessages
    } else if model_looks_gemini(model) {
        ProviderProtocol::GoogleGenerate
    } else if model_looks_openai(model)
        || model_looks_codex(model)
        || model_looks_grok(model)
        || model_looks_muse_spark(model)
    {
        ProviderProtocol::OpenAiResponses
    } else {
        ProviderProtocol::OpenAiCompletions
    }
}

/// Determine the wire protocol for a provider, model, and optional catalog endpoints.
pub fn provider_protocol(
    id: ProviderId,
    model: &str,
    supported_endpoints: Option<&[&str]>,
) -> ProviderProtocol {
    match id {
        ProviderId::Anthropic => ProviderProtocol::AnthropicMessages,
        ProviderId::OpenAi | ProviderId::Xai | ProviderId::OpenRouter => {
            ProviderProtocol::OpenAiResponses
        }
        ProviderId::OpenAiCodex => ProviderProtocol::OpenAiCodexResponses,
        ProviderId::GithubCopilot => match supported_endpoints {
            Some(eps) if model_looks_claude(model) && eps.contains(&"/v1/messages") => {
                ProviderProtocol::AnthropicMessages
            }
            Some(eps) if eps.contains(&"/responses") => ProviderProtocol::OpenAiResponses,
            Some(eps) if eps.contains(&"/chat/completions") => ProviderProtocol::OpenAiCompletions,
            Some(eps) if eps.contains(&"/v1/messages") => ProviderProtocol::AnthropicMessages,
            _ => ProviderProtocol::OpenAiCompletions,
        },
        ProviderId::Google | ProviderId::Mistral | ProviderId::AlibabaCodingPlan => {
            ProviderProtocol::OpenAiCompletions
        }
        ProviderId::OpenCodeGo => opencode_endpoint_protocol(supported_endpoints.unwrap_or(&[]))
            .unwrap_or_else(|| {
                if model_leaf(model).starts_with("minimax-") {
                    ProviderProtocol::AnthropicMessages
                } else {
                    zen_wire_protocol(model, None)
                }
            }),
        ProviderId::OpenCodeZen => zen_wire_protocol(model, supported_endpoints),
    }
}

/// Build the full HTTP endpoint URL for a provider protocol.
pub fn protocol_endpoint(
    base_url: &str,
    model: &str,
    proto: ProviderProtocol,
    stream: bool,
) -> String {
    let base = base_url.trim_end_matches('/');
    match proto {
        ProviderProtocol::AnthropicMessages => {
            if base.ends_with("/v1") {
                format!("{base}/messages")
            } else {
                format!("{base}/v1/messages")
            }
        }
        ProviderProtocol::OpenAiCodexResponses => {
            if base.ends_with("/codex/responses") {
                base.to_string()
            } else if base.ends_with("/codex") {
                format!("{base}/responses")
            } else {
                format!("{base}/codex/responses")
            }
        }
        ProviderProtocol::OpenAiResponses => {
            if base.ends_with("/responses") {
                base.to_string()
            } else {
                format!("{base}/responses")
            }
        }
        ProviderProtocol::GoogleGenerate => {
            let leaf = model_leaf(model);
            let model_name = if leaf.is_empty() {
                provider_definition(ProviderId::Google).default_models.main
            } else {
                leaf
            };
            if stream {
                format!("{base}/models/{model_name}:streamGenerateContent?alt=sse")
            } else {
                format!("{base}/models/{model_name}:generateContent")
            }
        }
        ProviderProtocol::OpenAiCompletions => format!("{base}/chat/completions"),
    }
}

/// Encode a Mistral OIDC `(organization_id, workspace_id)` pair for `account_id` transport.
pub fn encode_mistral_tenant(organization_id: &str, workspace_id: Option<&str>) -> Option<String> {
    let org = organization_id.trim();
    if org.is_empty() {
        return None;
    }
    match workspace_id.map(str::trim).filter(|s| !s.is_empty()) {
        Some(ws) => Some(format!("{org}:{ws}")),
        None => Some(org.to_string()),
    }
}

/// Decode a Mistral OIDC tenant token (`org_id` or `org_id:workspace_id`).
pub fn decode_mistral_tenant(raw: &str) -> Option<(&str, Option<&str>)> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    match trimmed.split_once(':') {
        Some((org, ws)) => {
            let org = org.trim();
            if org.is_empty() {
                return None;
            }
            let ws = ws.trim();
            Some((org, (!ws.is_empty()).then_some(ws)))
        }
        None => Some((trimmed, None)),
    }
}

/// Decode `chatgpt_account_id` from a Codex JWT access token payload.
pub fn extract_codex_account_id(token: &str) -> Option<String> {
    let mut parts = token.split('.');
    let _header = parts.next()?;
    let payload_b64 = parts.next()?;
    let _sig = parts.next()?;
    if parts.next().is_some() {
        return None;
    }
    let normalized = payload_b64.trim_end_matches('=');
    let bytes = URL_SAFE_NO_PAD.decode(normalized).ok()?;
    let payload: serde_json::Value = serde_json::from_slice(&bytes).ok()?;
    let raw = payload
        .get(OPENAI_JWT_AUTH)
        .and_then(|v| v.get("chatgpt_account_id"))
        .or_else(|| payload.get("chatgpt_account_id"))
        .and_then(serde_json::Value::as_str)?;
    if raw.is_empty() {
        None
    } else {
        Some(raw.to_string())
    }
}

/// Build provider HTTP request headers aligned with documented provider contracts.
pub fn provider_headers(
    id: ProviderId,
    token: &str,
    opts: &HeaderOptions,
) -> BTreeMap<String, String> {
    let mut headers = BTreeMap::new();
    headers.insert("content-type".to_string(), "application/json".to_string());
    match id {
        ProviderId::Anthropic => {
            headers.insert(
                "anthropic-version".to_string(),
                ANTHROPIC_VERSION.to_string(),
            );
            if opts.env_name.as_deref() == Some("ANTHROPIC_AUTH_TOKEN") {
                headers.insert("authorization".to_string(), format!("Bearer {token}"));
            } else {
                headers.insert("x-api-key".to_string(), token.to_string());
            }
        }
        ProviderId::OpenAiCodex => {
            headers.insert("authorization".to_string(), format!("Bearer {token}"));
            headers.insert(
                "originator".to_string(),
                OPENAI_CODEX_ORIGINATOR.to_string(),
            );
            headers.insert(
                "user-agent".to_string(),
                format!("{OPENAI_CODEX_ORIGINATOR}/{OPENAI_CODEX_CLIENT_VERSION}"),
            );
            headers.insert(
                "openai-beta".to_string(),
                "responses=experimental".to_string(),
            );
            if let Some(account) = opts
                .account_id
                .as_deref()
                .filter(|s| !s.is_empty())
                .map(ToString::to_string)
                .or_else(|| extract_codex_account_id(token))
            {
                headers.insert("chatgpt-account-id".to_string(), account);
            }
            if let Some(session_id) = opts.session_id.as_deref().filter(|s| !s.is_empty()) {
                headers.insert("session-id".to_string(), session_id.to_string());
                headers.insert("x-client-request-id".to_string(), session_id.to_string());
            }
            if let Some(turn_state) = opts.codex_turn_state.as_deref().filter(|s| !s.is_empty()) {
                headers.insert("x-codex-turn-state".to_string(), turn_state.to_string());
            }
        }
        ProviderId::GithubCopilot => {
            headers.insert("authorization".to_string(), format!("Bearer {token}"));
            headers.insert(
                "user-agent".to_string(),
                "GitHubCopilotChat/0.35.0".to_string(),
            );
            headers.insert("editor-version".to_string(), "vscode/1.107.0".to_string());
            headers.insert(
                "editor-plugin-version".to_string(),
                "copilot-chat/0.35.0".to_string(),
            );
            headers.insert(
                "copilot-integration-id".to_string(),
                "vscode-chat".to_string(),
            );
            if opts.protocol == Some(ProviderProtocol::AnthropicMessages) {
                headers.insert(
                    "anthropic-version".to_string(),
                    ANTHROPIC_VERSION.to_string(),
                );
            }
        }
        ProviderId::Xai => {
            headers.insert("authorization".to_string(), format!("Bearer {token}"));
            headers.insert("user-agent".to_string(), "selt-agent-core/1".to_string());
            if let Some(conv) = opts.session_id.as_deref().filter(|s| !s.is_empty()) {
                headers.insert("x-grok-conv-id".to_string(), conv.to_string());
            }
        }
        ProviderId::Google => {
            if opts.protocol == Some(ProviderProtocol::GoogleGenerate) {
                headers.insert("x-goog-api-key".to_string(), token.to_string());
            } else {
                headers.insert("authorization".to_string(), format!("Bearer {token}"));
            }
            headers.insert("user-agent".to_string(), "selt-agent-core/1".to_string());
        }
        ProviderId::OpenRouter => {
            headers.insert("authorization".to_string(), format!("Bearer {token}"));
            headers.insert("user-agent".to_string(), "selt-agent-core/1".to_string());
            headers.insert("http-referer".to_string(), "https://selt.local".to_string());
            headers.insert("x-title".to_string(), "Selt agent-core".to_string());
            if let Some(session_id) = opts.session_id.as_deref().filter(|s| !s.is_empty()) {
                headers.insert("x-session-id".to_string(), session_id.to_string());
            }
        }
        ProviderId::OpenCodeGo | ProviderId::OpenCodeZen => {
            headers.insert("authorization".to_string(), format!("Bearer {token}"));
            headers.insert("x-api-key".to_string(), token.to_string());
            headers.insert(
                "anthropic-version".to_string(),
                ANTHROPIC_VERSION.to_string(),
            );
            headers.insert("user-agent".to_string(), "selt-agent-core/1".to_string());
            if let Some(session_id) = opts.session_id.as_deref().filter(|s| !s.is_empty()) {
                headers.insert("x-opencode-session".to_string(), session_id.to_string());
            }
        }
        ProviderId::Mistral => {
            headers.insert("authorization".to_string(), format!("Bearer {token}"));
            headers.insert("user-agent".to_string(), "selt-agent-core/1".to_string());
            if let Some((org_id, ws_id)) =
                opts.account_id.as_deref().and_then(decode_mistral_tenant)
            {
                headers.insert("x-external-organization-id".to_string(), org_id.to_string());
                if let Some(ws) = ws_id {
                    headers.insert("x-external-workspace-id".to_string(), ws.to_string());
                }
            }
        }
        ProviderId::OpenAi | ProviderId::AlibabaCodingPlan => {
            headers.insert("authorization".to_string(), format!("Bearer {token}"));
            headers.insert("user-agent".to_string(), "selt-agent-core/1".to_string());
        }
    }
    if opts.protocol == Some(ProviderProtocol::GoogleGenerate) {
        headers.remove("authorization");
        headers.remove("x-api-key");
        headers.remove("anthropic-version");
        headers.insert("x-goog-api-key".to_string(), token.to_string());
    }
    headers
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn copilot_claude_prefers_messages_and_xai_always_sends_conv_id() {
        assert_eq!(
            provider_protocol(
                ProviderId::GithubCopilot,
                "claude-sonnet-4-6",
                Some(&["/chat/completions", "/v1/messages"])
            ),
            ProviderProtocol::AnthropicMessages
        );
        assert_eq!(
            provider_protocol(
                ProviderId::GithubCopilot,
                "gpt-6.1-terra",
                Some(&["/responses", "/chat/completions"])
            ),
            ProviderProtocol::OpenAiResponses
        );

        let xai_resp = provider_headers(
            ProviderId::Xai,
            "xai-tok",
            &HeaderOptions {
                session_id: Some("conv-42".into()),
                protocol: Some(ProviderProtocol::OpenAiResponses),
                ..Default::default()
            },
        );
        assert_eq!(
            xai_resp.get("x-grok-conv-id").map(String::as_str),
            Some("conv-42")
        );

        // Mistral OIDC sends tenant headers; Mistral API key omits them.
        let mistral_oidc = provider_headers(
            ProviderId::Mistral,
            "id-tok-1",
            &HeaderOptions {
                account_id: encode_mistral_tenant("org-1", Some("ws-2")),
                ..Default::default()
            },
        );
        assert_eq!(
            mistral_oidc.get("authorization").map(String::as_str),
            Some("Bearer id-tok-1")
        );
        assert_eq!(
            mistral_oidc
                .get("x-external-organization-id")
                .map(String::as_str),
            Some("org-1")
        );
        assert_eq!(
            mistral_oidc
                .get("x-external-workspace-id")
                .map(String::as_str),
            Some("ws-2")
        );

        let mistral_key = provider_headers(ProviderId::Mistral, "key-1", &HeaderOptions::default());
        assert!(!mistral_key.contains_key("x-external-organization-id"));

        // Alibaba Coding Plan routes to coding-intl OpenAI Completions with Bearer auth.
        assert_eq!(
            provider_definition(ProviderId::AlibabaCodingPlan).base_url,
            "https://coding-intl.dashscope.aliyuncs.com/v1"
        );
        assert_eq!(
            provider_protocol(ProviderId::AlibabaCodingPlan, "qwen3.7-plus", None),
            ProviderProtocol::OpenAiCompletions
        );
    }
}
