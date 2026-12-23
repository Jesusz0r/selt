//! Live HTTP catalog fetching, redirect safety, Anthropic pagination, and 401 refresh.

use std::collections::{BTreeMap, BTreeSet};
use std::io::Read as _;
use std::time::Duration;

use serde_json::Value;
use ureq::Agent;
use url::Url;

use super::{
    ANTHROPIC_PAGE_CAP, CATALOG_BODY_LIMIT, CATALOG_REDIRECT_LIMIT, CATALOG_TIMEOUT_SECS,
    ModelInfo, OPENROUTER_BODY_LIMIT, catalog_headers, find_catalog_model, models_url,
    openrouter_body_and_cap, parse_models_page,
};
use crate::auth::{AuthReadResult, AuthStore, CredentialSource, StoredCredential};
use crate::models::{EffortLevel, fallback_context_window};
use crate::oauth::test_loopback_override;
use crate::providers::{
    ProviderId, ProviderProtocol, SUPPORTED_PROVIDERS, provider_definition, provider_protocol,
};

fn validate_catalog_url(raw: &str) -> Result<Url, String> {
    let url = Url::parse(raw).map_err(|_| "models URL is not HTTP(S)".to_string())?;
    let scheme = url.scheme();
    if (scheme != "http" && scheme != "https")
        || !url.username().is_empty()
        || url.password().is_some()
    {
        return Err("models URL is not HTTP(S)".to_string());
    }
    Ok(url)
}

fn is_redirect_status(status: u16) -> bool {
    matches!(status, 301 | 302 | 303 | 307 | 308)
}

fn http_error_message(status: u16, raw: &str) -> String {
    let compact: String = raw
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .chars()
        .take(200)
        .collect();
    if compact.is_empty() {
        format!("models HTTP {status}")
    } else {
        format!("models HTTP {status}: {compact}")
    }
}

fn read_bounded_utf8(
    resp: ureq::http::Response<ureq::Body>,
    max_bytes: usize,
) -> Result<String, String> {
    let mut reader = resp.into_body().into_reader().take((max_bytes + 1) as u64);
    let mut buf = Vec::new();
    reader
        .read_to_end(&mut buf)
        .map_err(|e| format!("models request failed: {e}"))?;
    if buf.len() > max_bytes {
        return Err("models response too large".to_string());
    }
    String::from_utf8(buf).map_err(|_| "models response is not valid UTF-8".to_string())
}

fn fetch_catalog_get(
    agent: &Agent,
    raw_url: &str,
    headers: &BTreeMap<String, String>,
) -> Result<(u16, String), String> {
    let mut url = validate_catalog_url(raw_url)?;
    let origin = url.origin();
    for redirects in 0..=CATALOG_REDIRECT_LIMIT {
        let mut req = agent.get(url.as_str());
        for (k, v) in headers {
            req = req.header(k.as_str(), v.as_str());
        }
        let resp = req
            .call()
            .map_err(|e| format!("models request failed: {e}"))?;
        let status = resp.status().as_u16();
        if !is_redirect_status(status) {
            let body = read_bounded_utf8(resp, OPENROUTER_BODY_LIMIT)?;
            return Ok((status, body));
        }
        let Some(loc) = resp
            .headers()
            .get("location")
            .and_then(|v| v.to_str().ok())
            .map(ToString::to_string)
        else {
            let body = read_bounded_utf8(resp, CATALOG_BODY_LIMIT)?;
            return Ok((status, body));
        };
        if redirects >= CATALOG_REDIRECT_LIMIT {
            return Err("models redirect limit exceeded".to_string());
        }
        let joined = url
            .join(&loc)
            .map_err(|_| "models redirect is invalid".to_string())?;
        let next = validate_catalog_url(joined.as_str())
            .map_err(|_| "models redirect is invalid".to_string())?;
        if next.origin() != origin {
            return Err("models redirect changed origin".to_string());
        }
        url = next;
    }
    Err("models redirect limit exceeded".to_string())
}

pub fn load_provider_models_with_url<F>(
    auth_store: &AuthStore,
    provider: ProviderId,
    env_lookup: F,
    url_override: Option<&str>,
) -> Result<Vec<ModelInfo>, String>
where
    F: Fn(&str) -> Option<String>,
{
    let agent: Agent = Agent::config_builder()
        .http_status_as_error(false)
        .max_redirects(0)
        .timeout_connect(Some(Duration::from_secs(CATALOG_TIMEOUT_SECS)))
        .timeout_recv_body(Some(Duration::from_secs(CATALOG_TIMEOUT_SECS)))
        .build()
        .new_agent();

    let (max_body_bytes, model_cap) = openrouter_body_and_cap(provider);
    let mut replayed = false;
    loop {
        let auth = auth_store.resolve_credential(provider, &env_lookup)?;
        let url = url_override
            .map(ToString::to_string)
            .unwrap_or_else(|| models_url(provider, &auth.base_url));
        let headers = catalog_headers(&auth.headers);
        let (status, raw) = fetch_catalog_get(&agent, &url, &headers)?;
        if raw.len() > max_body_bytes {
            return Err("models response too large".to_string());
        }
        if status == 401 {
            if auth.source == CredentialSource::Oauth && !replayed {
                auth_store.resolve_or_refresh_credential(provider, &env_lookup, true)?;
                replayed = true;
                continue;
            }
            return Err(if auth.source == CredentialSource::Oauth {
                "auth expired — run /login".to_string()
            } else {
                "invalid API key".to_string()
            });
        }
        if !(200..300).contains(&status) {
            return Err(http_error_message(status, &raw));
        }
        let payload: Value =
            serde_json::from_str(&raw).map_err(|_| "models: invalid JSON".to_string())?;
        let anthropic =
            provider_protocol(provider, "", None) == ProviderProtocol::AnthropicMessages;
        let (mut models, has_more, mut cursor) = parse_models_page(&payload, provider, anthropic)?;
        if has_more
            && models.len() < model_cap
            && url_override.is_none()
            && test_loopback_override("SELT_TEST_MODELS_URL").is_none()
        {
            let mut seen_models: BTreeSet<String> = models.iter().map(|m| m.id.clone()).collect();
            let mut seen_cursors = BTreeSet::from([cursor.clone()]);
            let base = auth.base_url.trim_end_matches('/');
            let models_base = if base.ends_with("/v1") {
                format!("{base}/models")
            } else {
                format!("{base}/v1/models")
            };
            for page in 0..ANTHROPIC_PAGE_CAP {
                let page_url = format!(
                    "{models_base}?limit=100&after_id={}",
                    url::form_urlencoded::byte_serialize(cursor.as_bytes()).collect::<String>()
                );
                let (st, page_raw) = fetch_catalog_get(&agent, &page_url, &headers)?;
                if !(200..300).contains(&st) {
                    return Err(http_error_message(st, &page_raw));
                }
                let page_val: Value = serde_json::from_str(&page_raw)
                    .map_err(|_| "models: invalid JSON".to_string())?;
                let (more, next_has_more, next_cursor) =
                    parse_models_page(&page_val, ProviderId::Anthropic, true)?;
                if next_has_more && seen_cursors.contains(&next_cursor) {
                    return Err("models: invalid pagination".to_string());
                }
                for m in more {
                    if seen_models.insert(m.id.clone()) {
                        models.push(m);
                        if models.len() >= model_cap {
                            return Ok(models);
                        }
                    }
                }
                if !next_has_more {
                    return Ok(models);
                }
                if page + 1 >= ANTHROPIC_PAGE_CAP {
                    return Err("models: pagination limit exceeded".to_string());
                }
                seen_cursors.insert(next_cursor.clone());
                cursor = next_cursor;
            }
            return Err("models: pagination limit exceeded".to_string());
        }
        return Ok(models);
    }
}

pub fn load_provider_models<F>(
    auth_store: &AuthStore,
    provider: ProviderId,
    env_lookup: F,
) -> Result<Vec<ModelInfo>, String>
where
    F: Fn(&str) -> Option<String>,
{
    load_provider_models_with_url(auth_store, provider, env_lookup, None)
}

pub fn provider_has_credential<F>(
    auth_store: &AuthStore,
    provider: ProviderId,
    env_lookup: &F,
) -> bool
where
    F: Fn(&str) -> Option<String>,
{
    if let AuthReadResult::Ok(map) = auth_store.read()
        && let Some(entry) = map.get(provider.as_str())
        && let Some(cred) = StoredCredential::parse(entry)
        && !(provider == ProviderId::Anthropic && matches!(cred, StoredCredential::Oauth { .. }))
    {
        return true;
    }
    provider_definition(provider)
        .env_keys
        .iter()
        .any(|k| env_lookup(k).is_some_and(|v| !v.trim().is_empty()))
}

pub fn load_authenticated_catalogs<F>(
    auth_store: &AuthStore,
    env_lookup: F,
    existing: &BTreeMap<ProviderId, Vec<ModelInfo>>,
    refresh: bool,
) -> (BTreeMap<ProviderId, Vec<ModelInfo>>, Vec<String>)
where
    F: Fn(&str) -> Option<String>,
{
    let mut loaded = BTreeMap::new();
    let mut errors = Vec::new();
    for id in SUPPORTED_PROVIDERS {
        if !provider_has_credential(auth_store, id, &env_lookup) {
            continue;
        }
        if !refresh && existing.contains_key(&id) {
            continue;
        }
        match load_provider_models(auth_store, id, &env_lookup) {
            Ok(models) => {
                loaded.insert(id, models);
            }
            Err(err) => errors.push(format!("{}: {err}", id.as_str())),
        }
    }
    (loaded, errors)
}

pub fn catalog_context_or_fallback(
    provider: ProviderId,
    model: &str,
    catalogs: &BTreeMap<ProviderId, Vec<ModelInfo>>,
) -> u64 {
    catalogs
        .get(&provider)
        .and_then(|list| find_catalog_model(list, model))
        .and_then(|m| m.context)
        .unwrap_or_else(|| fallback_context_window(provider, model))
}

pub fn catalog_effort_levels(
    provider: ProviderId,
    model: &str,
    catalogs: &BTreeMap<ProviderId, Vec<ModelInfo>>,
) -> Option<Vec<EffortLevel>> {
    let entry = catalogs
        .get(&provider)
        .and_then(|list| find_catalog_model(list, model))?;
    let levels: Vec<EffortLevel> = entry
        .reasoning_levels
        .iter()
        .filter_map(|raw| EffortLevel::parse(raw))
        .collect();
    (!levels.is_empty()).then_some(levels)
}

#[cfg(test)]
mod tests {
    use super::super::*;
    use super::*;
    use serde_json::json;
    use std::io::Write as _;
    use std::net::TcpListener;
    use std::sync::atomic::{AtomicU64, Ordering};

    static SEQ: AtomicU64 = AtomicU64::new(0);

    fn temp_auth_store() -> AuthStore {
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let dir =
            std::env::temp_dir().join(format!("selt-catalog-test-{}-{n}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        AuthStore::new(dir.join("auth.json"))
    }

    #[test]
    fn parses_provider_catalogs_and_capabilities() {
        let anthropic = json!({
            "data": [
                {"id": "claude-sonnet-5-5", "display_name": "Claude Sonnet 5.5", "capabilities": {"effort": {"supported": true, "low": {"supported": true}, "high": {"supported": true}}}},
                {"id": "claude-opus-5-5", "display_name": "Claude Opus 5.5"}
            ],
            "has_more": false,
            "last_id": "claude-opus-5-5"
        });
        let (rows, has_more, _) =
            parse_models_page(&anthropic, ProviderId::Anthropic, true).unwrap();
        assert!(!has_more);
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].reasoning_levels, vec!["low", "high"]);

        let openrouter = json!({
            "data": [
                {"id": "openai/gpt-6-sol", "name": "GPT-6 Sol", "context_length": 1_050_000, "top_provider": {"max_completion_tokens": 64000}, "supported_parameters": ["tools", "reasoning"]},
                {"id": "meta/toolless-chat", "name": "Toolless", "supported_parameters": ["temperature"]}
            ]
        });
        let or_rows = parse_models_payload(&openrouter, ProviderId::OpenRouter).unwrap();
        assert_eq!(or_rows.len(), 2);
        assert_eq!(catalog_supports_tools(&or_rows[0]), Some(true));
        assert_eq!(catalog_supports_tools(&or_rows[1]), Some(false));
        let selectable = to_selectable_catalog(ProviderId::OpenRouter, &or_rows);
        assert_eq!(selectable.len(), 1);
        assert_eq!(selectable[0].id, "openai/gpt-6-sol");

        let mistral = json!({
            "data": [
                {"id": "mistral-large-latest", "max_context_length": 1_048_576, "capabilities": {"completion_chat": true}},
                {"id": "mistral-embed", "max_context_length": 8192, "capabilities": {"completion_chat": false}},
                {"id": "mistral-ocr-latest", "max_context_length": 8192, "capabilities": {"completion_chat": true}}
            ]
        });
        let m_rows = parse_models_payload(&mistral, ProviderId::Mistral).unwrap();
        assert_eq!(m_rows.len(), 1);
        assert_eq!(m_rows[0].id, "mistral-large-latest");
        assert_eq!(m_rows[0].context, Some(1_048_576));
        assert_eq!(
            parse_model_ref("mistral-large-latest", None),
            Some((ProviderId::Mistral, "mistral-large-latest".to_string()))
        );

        let alibaba = json!({
            "data": [
                {"id": "qwen3.7-plus"},
                {"id": "MiniMax-M2.5"},
                {"id": "glm-5"}
            ]
        });
        let a_rows = parse_models_payload(&alibaba, ProviderId::AlibabaCodingPlan).unwrap();
        assert_eq!(a_rows.len(), 3);
        assert_eq!(a_rows[0].id, "qwen3.7-plus");
    }

    #[test]
    fn filters_ranks_and_formats_catalog_lines() {
        let items = vec![
            CatalogModel {
                provider: ProviderId::Anthropic,
                id: "claude-sonnet-5-5".into(),
                name: Some("Claude Sonnet 5.5".into()),
                supports_tools: None,
                output_limit: None,
            },
            CatalogModel {
                provider: ProviderId::OpenAi,
                id: "gpt-6.2-sol".into(),
                name: Some("GPT-6.2 Sol".into()),
                supports_tools: None,
                output_limit: None,
            },
            CatalogModel {
                provider: ProviderId::Google,
                id: "gemini-4-neon".into(),
                name: None,
                supports_tools: None,
                output_limit: None,
            },
        ];
        let filtered = filter_catalog_models(&items, "anth son");
        assert_eq!(filtered.len(), 1);
        assert_eq!(filtered[0].id, "claude-sonnet-5-5");

        let formatted = format_catalog_lines(&items, Some(ProviderId::OpenAi), "gpt-6.2-sol");
        assert!(formatted.contains("* openai     gpt-6.2-sol  GPT-6.2 Sol"));
        assert!(formatted.contains("  anthropic  claude-sonnet-5-5  Claude Sonnet 5.5"));
    }

    #[test]
    fn parses_model_switch_and_fetches_over_loopback_http() {
        assert_eq!(
            parse_model_switch("openai/gpt-6.2-sol", Some(ProviderId::Anthropic)),
            Some((ProviderId::OpenAi, "gpt-6.2-sol".to_string()))
        );
        assert_eq!(
            parse_model_switch("openai", Some(ProviderId::Anthropic)),
            Some((ProviderId::Anthropic, "openai".to_string()))
        );
        assert_eq!(
            parse_model_switch("openai/gpt-6-sol", Some(ProviderId::OpenRouter)),
            Some((ProviderId::OpenRouter, "openai/gpt-6-sol".to_string()))
        );

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        std::thread::spawn(move || {
            if let Ok((mut stream, _)) = listener.accept() {
                let mut buf = [0u8; 512];
                let _ = stream.read(&mut buf);
                let body = r#"{"data":[{"id":"gpt-6.2-sol","name":"GPT-6.2 Sol"},{"id":"text-embedding-3-large"}]}"#;
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = stream.write_all(resp.as_bytes());
            }
        });

        let store = temp_auth_store();
        store
            .modify_provider(ProviderId::OpenAi, false, |_| {
                Some(StoredCredential::ApiKey {
                    key: "sk-test".into(),
                    extra: BTreeMap::new(),
                })
            })
            .unwrap();
        let url = format!("http://{addr}/v1/models");
        let models =
            load_provider_models_with_url(&store, ProviderId::OpenAi, |_| None, Some(&url))
                .unwrap();
        assert_eq!(models.len(), 1);
        assert_eq!(models[0].id, "gpt-6.2-sol");
    }

    #[test]
    fn anthropic_models_url_avoids_double_v1_on_custom_proxies() {
        assert_eq!(
            models_url(ProviderId::Anthropic, "https://api.anthropic.com"),
            "https://api.anthropic.com/v1/models?limit=100"
        );
        assert_eq!(
            models_url(ProviderId::Anthropic, "https://proxy.example/v1"),
            "https://proxy.example/v1/models?limit=100"
        );
        assert_eq!(
            models_url(ProviderId::Anthropic, "https://proxy.example/v1/"),
            "https://proxy.example/v1/models?limit=100"
        );
    }
}
