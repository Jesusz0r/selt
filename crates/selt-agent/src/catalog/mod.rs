//! Live model catalog fetching, filtering, formatting, and switch resolution.
//!
//! 1:1 port of `v0.1.80:agent-core/models.ts` and `models/catalog/{copilot,opencode}.ts`.

use std::collections::{BTreeMap, BTreeSet};

use serde_json::Value;
use url::Url;

use crate::models::EffortLevel;
use crate::oauth::test_loopback_override;
use crate::providers::{
    OPENAI_CODEX_CLIENT_VERSION, ProviderId, ProviderProtocol, SUPPORTED_PROVIDERS,
    model_looks_claude, model_looks_gemini, model_looks_grok, model_looks_mistral,
    model_looks_openai, provider_definition, provider_protocol,
};

mod fetch;
pub use fetch::{
    catalog_context_or_fallback, catalog_effort_levels, load_authenticated_catalogs,
    load_provider_models, load_provider_models_with_url, provider_has_credential,
};

pub const MODEL_LIST_CAP: usize = 200;
pub const MODELS_DISPLAY_CAP: usize = MODEL_LIST_CAP;
pub const OPENROUTER_MODEL_LIST_CAP: usize = 1_000;
pub const CATALOG_TIMEOUT_SECS: u64 = 10;
pub const CATALOG_BODY_LIMIT: usize = 1_048_576;
pub const OPENROUTER_BODY_LIMIT: usize = 4 * 1_048_576;
pub const CATALOG_REDIRECT_LIMIT: usize = 3;
pub const ANTHROPIC_PAGE_CAP: usize = 4;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelInfo {
    pub id: String,
    pub name: Option<String>,
    pub context: Option<u64>,
    pub context_ceiling: Option<u64>,
    pub output_limit: Option<u64>,
    pub supported_endpoints: Vec<String>,
    pub reasoning_levels: Vec<String>,
    pub aliases: Vec<String>,
    pub supported_parameters: Vec<String>,
    pub reasoning_supported: Option<bool>,
}

/// Catalog-advertised route hints passed from callers/TUI into `AgentEngine`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CatalogRouteHints {
    pub supported_endpoints: Vec<String>,
    pub effort_levels: Vec<EffortLevel>,
    pub protocol_override: Option<ProviderProtocol>,
}

impl CatalogRouteHints {
    pub fn from_model(info: &ModelInfo) -> Self {
        let effort_levels = info
            .reasoning_levels
            .iter()
            .filter_map(|raw| EffortLevel::parse(raw))
            .collect();
        Self {
            supported_endpoints: info.supported_endpoints.clone(),
            effort_levels,
            protocol_override: None,
        }
    }

    pub fn resolve_protocol(&self, provider: ProviderId, model: &str) -> ProviderProtocol {
        if let Some(proto) = self.protocol_override {
            return proto;
        }
        let refs: Vec<&str> = self
            .supported_endpoints
            .iter()
            .map(String::as_str)
            .collect();
        provider_protocol(
            provider,
            model,
            (!refs.is_empty()).then_some(refs.as_slice()),
        )
    }

    pub fn effort_slice(&self) -> Option<&[EffortLevel]> {
        (!self.effort_levels.is_empty()).then_some(self.effort_levels.as_slice())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CatalogModel {
    pub provider: ProviderId,
    pub id: String,
    pub name: Option<String>,
    pub supports_tools: Option<bool>,
    pub output_limit: Option<u64>,
}

pub fn models_url(provider: ProviderId, base_url: &str) -> String {
    if let Some(override_url) = test_loopback_override("SELT_TEST_MODELS_URL") {
        return override_url;
    }
    let base = base_url.trim_end_matches('/');
    match provider {
        ProviderId::Anthropic => {
            if base.ends_with("/v1") {
                format!("{base}/models?limit=100")
            } else {
                format!("{base}/v1/models?limit=100")
            }
        }
        ProviderId::OpenAiCodex => {
            let path = if base.ends_with("/codex/responses") {
                format!("{}/models", base.trim_end_matches("/responses"))
            } else if base.ends_with("/codex") {
                format!("{base}/models")
            } else {
                format!("{base}/codex/models")
            };
            if let Ok(mut parsed) = Url::parse(&path) {
                parsed
                    .query_pairs_mut()
                    .append_pair("client_version", OPENAI_CODEX_CLIENT_VERSION);
                parsed.to_string()
            } else {
                let sep = if path.contains('?') { '&' } else { '?' };
                format!("{path}{sep}client_version={OPENAI_CODEX_CLIENT_VERSION}")
            }
        }
        _ => format!("{base}/models"),
    }
}

/// Catalog GET is not a POST Responses call; drop POST-only headers.
pub fn catalog_headers(auth_headers: &BTreeMap<String, String>) -> BTreeMap<String, String> {
    let mut headers = BTreeMap::new();
    headers.insert("accept".to_string(), "application/json".to_string());
    for (k, v) in auth_headers {
        if v.is_empty()
            || k.eq_ignore_ascii_case("content-type")
            || k.eq_ignore_ascii_case("openai-beta")
        {
            continue;
        }
        headers.insert(k.clone(), v.clone());
    }
    headers
}

pub fn is_chat_model(id: &str, provider: ProviderId) -> bool {
    let lower = id.to_ascii_lowercase();
    if lower.is_empty() || lower.len() > 200 {
        return false;
    }
    const NON_CHAT_FRAGMENTS: [&str; 13] = [
        "embedding",
        "whisper",
        "tts",
        "dall-e",
        "dalle",
        "moderation",
        "transcribe",
        "sora",
        "gpt-image",
        "image",
        "omni-moderation",
        "realtime",
        "computer-use",
    ];
    if NON_CHAT_FRAGMENTS.iter().any(|f| lower.contains(f))
        || lower == "ada"
        || lower.contains("babbage")
        || lower.contains("davinci")
    {
        return false;
    }
    match provider {
        ProviderId::Anthropic => lower.contains("claude") || lower.contains("haiku"),
        ProviderId::OpenAi => model_looks_openai(&lower),
        ProviderId::OpenAiCodex => {
            lower.starts_with("gpt-")
                || lower.starts_with("codex")
                || (lower.starts_with('o')
                    && lower.as_bytes().get(1).is_some_and(u8::is_ascii_digit))
        }
        ProviderId::GithubCopilot => {
            lower.starts_with("gpt-")
                || lower.starts_with("claude")
                || lower.starts_with("gemini")
                || lower.starts_with("copilot")
                || (lower.starts_with('o')
                    && lower.as_bytes().get(1).is_some_and(u8::is_ascii_digit))
        }
        ProviderId::Google => lower.contains("gemini") || lower.contains("gemma"),
        ProviderId::Xai => lower.contains("grok") && !lower.starts_with("grok-imagine-"),
        ProviderId::Mistral => {
            !lower.contains("embed") && !lower.contains("ocr") && !lower.contains("voxtral")
        }
        ProviderId::OpenRouter => lower.contains('/'),
        ProviderId::AlibabaCodingPlan | ProviderId::OpenCodeGo | ProviderId::OpenCodeZen => true,
    }
}

fn accepted_positive_u64(val: Option<&Value>, floor: u64) -> Option<u64> {
    let v = val?;
    let n = match v {
        Value::Number(num) => num.as_u64().or_else(|| {
            num.as_f64()
                .filter(|f| f.is_finite() && *f > 0.0)
                .map(|f| f as u64)
        })?,
        Value::String(s) => s
            .trim()
            .parse::<f64>()
            .ok()
            .filter(|f| f.is_finite() && *f > 0.0)? as u64,
        _ => return None,
    };
    (n >= floor && n > 0).then_some(n)
}

fn openrouter_body_and_cap(provider: ProviderId) -> (usize, usize) {
    match provider {
        ProviderId::OpenRouter => (OPENROUTER_BODY_LIMIT, OPENROUTER_MODEL_LIST_CAP),
        _ => (CATALOG_BODY_LIMIT, MODEL_LIST_CAP),
    }
}

fn opencode_recommended_endpoint(raw: &str) -> Option<&'static str> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "chat-completions" => Some("/chat/completions"),
        "responses" => Some("/responses"),
        "messages" => Some("/messages"),
        "interactions" => Some("/generateContent"),
        _ => None,
    }
}

fn parse_string_list(val: Option<&Value>) -> Vec<String> {
    val.and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToString::to_string)
                .collect()
        })
        .unwrap_or_default()
}

fn parse_reasoning_levels(val: Option<&Value>) -> Vec<String> {
    val.and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|item| {
                    item.as_str()
                        .or_else(|| item.get("effort").and_then(Value::as_str))
                        .map(|s| s.trim().to_ascii_lowercase())
                        .filter(|s| !s.is_empty())
                })
                .collect()
        })
        .unwrap_or_default()
}

fn parse_anthropic_effort_levels(val: Option<&Value>) -> Vec<String> {
    let Some(obj) = val.and_then(Value::as_object) else {
        return Vec::new();
    };
    if obj.get("supported").and_then(Value::as_bool) != Some(true) {
        return Vec::new();
    }
    ["low", "medium", "high", "xhigh", "max"]
        .into_iter()
        .filter(|lvl| {
            obj.get(*lvl)
                .and_then(|v| v.get("supported"))
                .and_then(Value::as_bool)
                == Some(true)
        })
        .map(ToString::to_string)
        .collect()
}

fn parse_model_row(value: &Value, provider: ProviderId) -> Result<Option<ModelInfo>, String> {
    let Some(row) = value.as_object() else {
        return Err("models: invalid response".to_string());
    };
    let raw = ["id", "slug", "name", "model"]
        .into_iter()
        .find_map(|k| row.get(k).and_then(Value::as_str))
        .unwrap_or("");
    let id = raw
        .trim()
        .strip_prefix("models/")
        .unwrap_or(raw.trim())
        .to_string();
    if id.is_empty() {
        return Err("models: invalid response".to_string());
    }
    let name = row
        .get("display_name")
        .or_else(|| row.get("displayName"))
        .and_then(Value::as_str)
        .map(ToString::to_string)
        .or_else(|| {
            row.get("name")
                .and_then(Value::as_str)
                .filter(|n| *n != raw)
                .map(ToString::to_string)
        });

    if provider == ProviderId::OpenAiCodex
        && row.get("visibility").and_then(Value::as_str) == Some("hide")
    {
        return Ok(None);
    }
    let is_opencode = matches!(provider, ProviderId::OpenCodeGo | ProviderId::OpenCodeZen);
    if is_opencode
        && let Some(kind) = row.get("type").and_then(Value::as_str)
        && !kind.trim().eq_ignore_ascii_case("chat")
    {
        return Ok(None);
    }

    let capabilities = row.get("capabilities").and_then(Value::as_object);
    if provider == ProviderId::Mistral
        && capabilities
            .and_then(|c| c.get("completion_chat"))
            .and_then(Value::as_bool)
            == Some(false)
    {
        return Ok(None);
    }
    let limits = capabilities
        .and_then(|c| c.get("limits"))
        .and_then(Value::as_object);
    let limit = row.get("limit").and_then(Value::as_object);
    let reasoning = capabilities
        .and_then(|c| c.get("reasoning"))
        .and_then(Value::as_object);

    let generic_ctx = accepted_positive_u64(
        row.get("context_length")
            .or_else(|| row.get("max_context_length"))
            .or_else(|| row.get("context_window"))
            .or_else(|| row.get("max_input_tokens"))
            .or_else(|| row.get("context"))
            .or_else(|| limit.and_then(|l| l.get("context"))),
        1,
    );
    let copilot_ctx = if provider == ProviderId::GithubCopilot && generic_ctx.is_none() {
        accepted_positive_u64(
            limits.and_then(|l| {
                l.get("max_context_window_tokens")
                    .or_else(|| l.get("max_prompt_tokens"))
            }),
            1,
        )
    } else {
        None
    };
    let (context, context_ceiling) = if provider == ProviderId::OpenAiCodex {
        let base = accepted_positive_u64(row.get("context_window"), 1);
        let max = accepted_positive_u64(row.get("max_context_window"), 1);
        let ceiling = match (base, max) {
            (Some(b), Some(m)) if m > b => Some(m),
            _ => None,
        };
        (base.or(max), ceiling)
    } else {
        (generic_ctx.or(copilot_ctx), None)
    };

    let supported_endpoints = if provider == ProviderId::GithubCopilot {
        let advertised = parse_string_list(row.get("supported_endpoints"));
        ["/responses", "/chat/completions", "/v1/messages"]
            .into_iter()
            .filter(|ep| advertised.iter().any(|a| a == ep))
            .map(ToString::to_string)
            .collect()
    } else if is_opencode {
        row.get("recommended_api")
            .and_then(Value::as_str)
            .and_then(opencode_recommended_endpoint)
            .map(|ep| vec![ep.to_string()])
            .unwrap_or_default()
    } else {
        Vec::new()
    };

    let top_provider = row.get("top_provider").and_then(Value::as_object);
    let output_limit = accepted_positive_u64(
        top_provider
            .and_then(|tp| tp.get("max_completion_tokens"))
            .or_else(|| limit.and_then(|l| l.get("output"))),
        1_000,
    );

    let reasoning_levels = match provider {
        ProviderId::Anthropic => {
            parse_anthropic_effort_levels(capabilities.and_then(|c| c.get("effort")))
        }
        ProviderId::OpenAiCodex => parse_reasoning_levels(row.get("supported_reasoning_levels")),
        ProviderId::Xai => {
            parse_reasoning_levels(capabilities.and_then(|c| c.get("reasoning_effort")))
        }
        _ if is_opencode => parse_reasoning_levels(reasoning.and_then(|r| r.get("effort"))),
        _ => Vec::new(),
    };
    let reasoning_supported = if is_opencode {
        reasoning
            .and_then(|r| r.get("supported"))
            .and_then(Value::as_bool)
    } else {
        None
    };
    let aliases = if provider == ProviderId::Xai {
        parse_string_list(row.get("aliases"))
            .into_iter()
            .filter(|a| a != &id)
            .collect()
    } else {
        Vec::new()
    };
    let supported_parameters = parse_string_list(row.get("supported_parameters"));

    Ok(Some(ModelInfo {
        id,
        name,
        context,
        context_ceiling,
        output_limit,
        supported_endpoints,
        reasoning_levels,
        aliases,
        supported_parameters,
        reasoning_supported,
    }))
}

pub fn parse_models_page(
    payload: &Value,
    provider: ProviderId,
    anthropic_pagination: bool,
) -> Result<(Vec<ModelInfo>, bool, String), String> {
    let Some(obj) = payload.as_object() else {
        return Err("models: invalid response".to_string());
    };
    let raw_list = if anthropic_pagination {
        let Some(data) = obj.get("data").and_then(Value::as_array) else {
            return Err("models: invalid response".to_string());
        };
        if !obj.get("has_more").is_some_and(Value::is_boolean) {
            return Err("models: invalid response".to_string());
        }
        data
    } else {
        obj.get("data")
            .or_else(|| obj.get("models"))
            .and_then(Value::as_array)
            .ok_or_else(|| "models: invalid response".to_string())?
    };

    let has_more =
        anthropic_pagination && obj.get("has_more").and_then(Value::as_bool) == Some(true);
    let last_id = obj
        .get("last_id")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("")
        .to_string();
    if has_more && last_id.is_empty() {
        return Err("models: invalid pagination".to_string());
    }

    let (_, cap) = openrouter_body_and_cap(provider);
    let mut seen = BTreeSet::new();
    let mut models = Vec::new();
    for item in raw_list {
        let Some(parsed) = parse_model_row(item, provider)? else {
            continue;
        };
        if !is_chat_model(&parsed.id, provider) || !seen.insert(parsed.id.clone()) {
            continue;
        }
        models.push(parsed);
        if models.len() >= cap {
            break;
        }
    }
    Ok((models, has_more, last_id))
}

pub fn parse_models_payload(
    payload: &Value,
    provider: ProviderId,
) -> Result<Vec<ModelInfo>, String> {
    parse_models_page(payload, provider, false).map(|(models, _, _)| models)
}

pub fn catalog_supports_tools(entry: &ModelInfo) -> Option<bool> {
    if entry.supported_parameters.is_empty() {
        return None;
    }
    Some(entry.supported_parameters.iter().any(|p| p == "tools"))
}

pub fn find_catalog_model<'a>(models: &'a [ModelInfo], id: &str) -> Option<&'a ModelInfo> {
    models
        .iter()
        .find(|m| m.id == id)
        .or_else(|| models.iter().find(|m| m.aliases.iter().any(|a| a == id)))
}

pub fn pick_default_model(models: &[ModelInfo], preferred: &str) -> Option<String> {
    if models.is_empty() || preferred.is_empty() {
        return None;
    }
    if let Some(exact) = models.iter().find(|m| m.id == preferred) {
        return Some(exact.id.clone());
    }
    let prefix = format!("{preferred}-");
    models
        .iter()
        .find(|m| m.id.starts_with(&prefix))
        .map(|m| m.id.clone())
}

/// Resolve `preferred` against the live catalog, falling back to the first tool-capable
/// model in the catalog when `preferred` is absent/deprecated on this provider.
pub fn pick_latest_or_preferred_model(models: &[ModelInfo], preferred: &str) -> Option<String> {
    pick_default_model(models, preferred).or_else(|| {
        models
            .iter()
            .find(|m| catalog_supports_tools(m) != Some(false))
            .or_else(|| models.first())
            .map(|m| m.id.clone())
    })
}

pub fn to_selectable_catalog(provider: ProviderId, models: &[ModelInfo]) -> Vec<CatalogModel> {
    models
        .iter()
        .filter(|m| catalog_supports_tools(m) != Some(false))
        .map(|m| CatalogModel {
            provider,
            id: m.id.clone(),
            name: m.name.clone(),
            supports_tools: catalog_supports_tools(m),
            output_limit: m.output_limit,
        })
        .collect()
}

pub fn all_catalog_models(catalogs: &BTreeMap<ProviderId, Vec<ModelInfo>>) -> Vec<CatalogModel> {
    let mut out = Vec::new();
    for id in SUPPORTED_PROVIDERS {
        if let Some(models) = catalogs.get(&id) {
            out.extend(to_selectable_catalog(id, models));
        }
    }
    out
}

pub fn subsequence_spread(haystack: &str, needle: &str) -> Option<usize> {
    if needle.is_empty() {
        return Some(0);
    }
    let mut needle_chars = needle.chars().peekable();
    let mut first: Option<usize> = None;
    for (idx, ch) in haystack.chars().enumerate() {
        if needle_chars.peek().is_some_and(|n| *n == ch) {
            if first.is_none() {
                first = Some(idx);
            }
            needle_chars.next();
            if needle_chars.peek().is_none() {
                return Some(idx - first.unwrap_or(idx));
            }
        }
    }
    None
}

pub fn filter_catalog_models(models: &[CatalogModel], query: &str) -> Vec<CatalogModel> {
    let q = query.trim().to_ascii_lowercase();
    if q.is_empty() {
        return models.to_vec();
    }
    let words: Vec<&str> = q.split_whitespace().collect();
    let mut ranked: Vec<(usize, usize, usize, CatalogModel)> = Vec::new();
    for (orig_idx, model) in models.iter().enumerate() {
        let text = format!(
            "{}/{} {}",
            model.provider.as_str(),
            model.id,
            model.name.as_deref().unwrap_or("")
        )
        .to_ascii_lowercase();
        let mut fuzzy = 0usize;
        let mut spread = 0usize;
        let mut matches = true;
        for word in &words {
            if text.contains(word) {
                continue;
            }
            let Some(span) = subsequence_spread(&text, word) else {
                matches = false;
                break;
            };
            fuzzy += 1;
            spread += span;
        }
        if matches {
            ranked.push((fuzzy, spread, orig_idx, model.clone()));
        }
    }
    ranked.sort_by_key(|a| (a.0, a.1, a.2));
    ranked.into_iter().map(|(_, _, _, m)| m).collect()
}

pub fn format_catalog_lines(
    models: &[CatalogModel],
    current_provider: Option<ProviderId>,
    current_model: &str,
) -> String {
    if models.is_empty() {
        return String::new();
    }
    let shown = &models[..models.len().min(MODELS_DISPLAY_CAP)];
    let pw = shown
        .iter()
        .map(|m| m.provider.as_str().len())
        .max()
        .unwrap_or(0);
    let mut lines: Vec<String> = shown
        .iter()
        .map(|m| {
            let mark = if current_provider == Some(m.provider) && m.id == current_model {
                '*'
            } else {
                ' '
            };
            let extra = match m.name.as_deref() {
                Some(name) if name != m.id => format!("  {name}"),
                _ => String::new(),
            };
            format!("{mark} {:<pw$}  {}{extra}", m.provider.as_str(), m.id)
        })
        .collect();
    if models.len() > shown.len() {
        lines.push(format!(
            "  (+{} more — refine with /models <query>)",
            models.len() - shown.len()
        ));
    }
    lines.join("\n")
}

pub fn format_model_banner(models: &[ModelInfo], current: &str) -> String {
    let names: Vec<String> = models
        .iter()
        .take(8)
        .map(|m| {
            if m.id == current {
                format!("*{current}")
            } else {
                m.id.clone()
            }
        })
        .collect();
    let more = if models.len() > 8 {
        format!(" +{}", models.len() - 8)
    } else {
        String::new()
    };
    let cap = if models.len() >= MODEL_LIST_CAP {
        " (capped)"
    } else {
        ""
    };
    format!("models: {}{cap} · {}{more}", models.len(), names.join(", "))
}

pub fn parse_model_ref(
    raw: &str,
    override_provider: Option<ProviderId>,
) -> Option<(ProviderId, String)> {
    let trimmed = raw.trim();
    if let Some(ov) = override_provider {
        let prefix = format!("{}/", ov.as_str());
        let model = trimmed.strip_prefix(&prefix).unwrap_or(trimmed);
        let picked = if model.is_empty() {
            provider_definition(ov).default_models.main.to_string()
        } else {
            model.to_string()
        };
        return Some((ov, picked));
    }
    if let Some((head, tail)) = trimmed.split_once('/')
        && !head.is_empty()
    {
        let prov = ProviderId::from_id(head)?;
        let model = if tail.is_empty() {
            provider_definition(prov).default_models.main.to_string()
        } else {
            tail.to_string()
        };
        return Some((prov, model));
    }
    if trimmed.is_empty() {
        return None;
    }
    if model_looks_claude(trimmed) {
        return Some((ProviderId::Anthropic, trimmed.to_string()));
    }
    if model_looks_grok(trimmed) {
        return Some((ProviderId::Xai, trimmed.to_string()));
    }
    if model_looks_gemini(trimmed) {
        return Some((ProviderId::Google, trimmed.to_string()));
    }
    if model_looks_mistral(trimmed) {
        return Some((ProviderId::Mistral, trimmed.to_string()));
    }
    if model_looks_openai(trimmed) {
        return Some((ProviderId::OpenAi, trimmed.to_string()));
    }
    None
}

pub fn parse_model_switch(raw: &str, current: Option<ProviderId>) -> Option<(ProviderId, String)> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Some((head, tail)) = trimmed.split_once('/')
        && !head.is_empty()
        && let Some(prov) = ProviderId::from_id(head)
        && current != Some(prov)
        && current != Some(ProviderId::OpenRouter)
    {
        let model = if tail.trim().is_empty() {
            provider_definition(prov).default_models.main.to_string()
        } else {
            tail.trim().to_string()
        };
        return Some((prov, model));
    }
    parse_model_ref(trimmed, current)
}
