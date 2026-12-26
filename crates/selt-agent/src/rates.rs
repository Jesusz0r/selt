//! Provider rate catalog (`models.dev`) and fail-closed per-turn cost accounting.
//!
//! 1:1 port of `v0.1.80:agent-core/rates.ts` and `main/rate-catalog.ts`.

use std::collections::{BTreeMap, BTreeSet};
use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::Value;
use ureq::Agent;

use crate::providers::{ProviderId, ProviderProtocol, SUPPORTED_PROVIDERS, provider_protocol};

pub const RATE_CATALOG_URL: &str = "https://models.dev/api.json";
pub const RATE_CATALOG_CACHE_FILE: &str = "rate-catalog-v1.json";
const RATE_CATALOG_BODY_CAP_BYTES: usize = 16 * 1024 * 1024;
const ONE_MILLION: f64 = 1_000_000.0;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum RateRole {
    Main,
    Summary,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RateScope {
    pub provider: String,
    pub protocol: String,
    pub model: String,
    pub route: String,
    pub role: RateRole,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RateValues {
    pub input: Option<f64>,
    pub cache_read: Option<f64>,
    pub cache_write: Option<f64>,
    pub output: Option<f64>,
    pub reasoning: Option<f64>,
    pub storage: Option<f64>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RateSnapshot {
    pub scope: RateScope,
    pub source: String,
    pub version: Option<String>,
    pub looked_up_at: String,
    pub cache_write_ttl_class: Option<String>,
    pub reasoning_billing: Option<String>,
    pub rates: RateValues,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UsageTokens {
    pub input: u64,
    pub cache_read: u64,
    pub cache_write: u64,
    pub output: u64,
    pub reasoning: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TraceCostResult {
    pub role: RateRole,
    pub scope: RateScope,
    pub usd: Option<f64>,
    pub source: Option<String>,
    pub version: Option<String>,
    pub looked_up_at: Option<String>,
    pub known_fields: Vec<String>,
    pub unknown_fields: Vec<String>,
    pub components: RateValues,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct RateCatalog {
    pub rates: BTreeMap<String, RateSnapshot>,
    pub contexts: BTreeMap<String, u32>,
    pub reasoning: BTreeMap<String, bool>,
}

pub fn catalog_key(provider: ProviderId, model: &str, role: RateRole) -> String {
    let role_s = match role {
        RateRole::Main => "main",
        RateRole::Summary => "summary",
    };
    format!("{}::{model}::{role_s}", provider.as_str())
}

pub fn context_catalog_key(provider: ProviderId, model: &str) -> String {
    format!("{}::{model}", provider.as_str())
}

fn catalog_provider_id(provider: ProviderId) -> &'static str {
    match provider {
        ProviderId::OpenAiCodex | ProviderId::GithubCopilot => "openai",
        ProviderId::OpenCodeZen => "opencode",
        other => other.as_str(),
    }
}

fn fallback_rate_catalog_provider_id(provider: ProviderId) -> Option<&'static str> {
    match provider {
        ProviderId::OpenCodeGo => Some("opencode"),
        _ => None,
    }
}

fn protocol_str(proto: ProviderProtocol) -> &'static str {
    match proto {
        ProviderProtocol::AnthropicMessages => "anthropic-messages",
        ProviderProtocol::OpenAiResponses => "openai-responses",
        ProviderProtocol::OpenAiCodexResponses => "openai-codex-responses",
        ProviderProtocol::OpenAiCompletions => "openai-completions",
        ProviderProtocol::GoogleGenerate => "google-generate",
    }
}

fn finite_nonneg(val: Option<&Value>) -> Option<f64> {
    let n = val.and_then(Value::as_f64)?;
    (n.is_finite() && n >= 0.0).then_some(n)
}

fn insert_provider_model_rates(
    out: &mut RateCatalog,
    provider: ProviderId,
    models_obj: &serde_json::Map<String, Value>,
    version: Option<&str>,
    looked_up_at: &str,
    overwrite: bool,
) {
    for (model, entry) in models_obj {
        let Some(obj) = entry.as_object() else {
            continue;
        };
        if let Some(ctx) = obj
            .get("limit")
            .and_then(|l| l.get("context"))
            .and_then(Value::as_u64)
            .and_then(|c| u32::try_from(c).ok())
            .filter(|&c| c > 0 && c <= 10_000_000)
        {
            let ctx_key = context_catalog_key(provider, model);
            if overwrite {
                out.contexts.insert(ctx_key, ctx);
            } else {
                out.contexts.entry(ctx_key).or_insert(ctx);
            }
        }
        if let Some(reasoning) = obj.get("reasoning").and_then(Value::as_bool) {
            let ctx_key = context_catalog_key(provider, model);
            if overwrite {
                out.reasoning.insert(ctx_key, reasoning);
            } else {
                out.reasoning.entry(ctx_key).or_insert(reasoning);
            }
        }
        let Some(cost) = obj.get("cost").and_then(Value::as_object) else {
            continue;
        };
        let input = finite_nonneg(cost.get("input"));
        let output = finite_nonneg(cost.get("output"));
        let cache_read = finite_nonneg(cost.get("cache_read"));
        let cache_write = finite_nonneg(cost.get("cache_write"));
        if input.is_none() && output.is_none() {
            continue;
        }
        let proto = protocol_str(provider_protocol(provider, model, None)).to_string();
        for role in [RateRole::Main, RateRole::Summary] {
            let snapshot = RateSnapshot {
                scope: RateScope {
                    provider: provider.as_str().to_string(),
                    protocol: proto.clone(),
                    model: model.clone(),
                    route: "direct".to_string(),
                    role,
                },
                source: "models.dev".to_string(),
                version: version.map(ToString::to_string),
                looked_up_at: looked_up_at.to_string(),
                cache_write_ttl_class: cache_write.map(|_| "ephemeral_5m".to_string()),
                reasoning_billing: Some("included_in_output".to_string()),
                rates: RateValues {
                    input,
                    cache_read,
                    cache_write,
                    output,
                    reasoning: output,
                    storage: None,
                },
            };
            let key = catalog_key(provider, model, role);
            if overwrite {
                out.rates.insert(key, snapshot);
            } else {
                out.rates.entry(key).or_insert(snapshot);
            }
        }
    }
}

/// Normalize a parsed `models.dev/api.json` payload into rates, context windows, and reasoning flags.
pub fn parse_models_dev_catalog(db: &Value, looked_up_at: &str) -> RateCatalog {
    let Some(root) = db.as_object() else {
        return RateCatalog::default();
    };
    let version = root
        .get("version")
        .or_else(|| root.get("updatedAt"))
        .and_then(Value::as_str)
        .map(ToString::to_string);

    let mut out = RateCatalog::default();
    for provider in SUPPORTED_PROVIDERS {
        if let Some(models_obj) = root
            .get(catalog_provider_id(provider))
            .and_then(|c| c.get("models"))
            .and_then(Value::as_object)
        {
            insert_provider_model_rates(
                &mut out,
                provider,
                models_obj,
                version.as_deref(),
                looked_up_at,
                true,
            );
        }
        if let Some(fallback_id) = fallback_rate_catalog_provider_id(provider)
            && let Some(models_obj) = root
                .get(fallback_id)
                .and_then(|c| c.get("models"))
                .and_then(Value::as_object)
        {
            insert_provider_model_rates(
                &mut out,
                provider,
                models_obj,
                version.as_deref(),
                looked_up_at,
                false,
            );
        }
    }
    out
}

pub fn fetch_models_dev_catalog(
    timeout: Duration,
    looked_up_at: &str,
) -> Result<RateCatalog, String> {
    let agent: Agent = Agent::config_builder()
        .http_status_as_error(false)
        .timeout_connect(Some(timeout))
        .timeout_recv_body(Some(timeout))
        .build()
        .new_agent();
    let resp = agent
        .get(RATE_CATALOG_URL)
        .header("accept", "application/json")
        .call()
        .map_err(|e| format!("models.dev fetch failed: {e}"))?;
    let status = resp.status().as_u16();
    if !(200..300).contains(&status) {
        return Err(format!("models.dev returned HTTP {status}"));
    }
    let mut reader = resp
        .into_body()
        .into_reader()
        .take((RATE_CATALOG_BODY_CAP_BYTES + 1) as u64);
    let mut buf = Vec::new();
    reader
        .read_to_end(&mut buf)
        .map_err(|e| format!("models.dev read failed: {e}"))?;
    if buf.len() > RATE_CATALOG_BODY_CAP_BYTES {
        return Err("models.dev response exceeded byte cap".to_string());
    }
    let val: Value = serde_json::from_slice(&buf).map_err(|e| format!("models.dev JSON: {e}"))?;
    Ok(parse_models_dev_catalog(&val, looked_up_at))
}

pub fn default_rate_catalog_cache_path() -> Option<PathBuf> {
    crate::auth::default_auth_path()
        .and_then(|p| p.parent().map(|d| d.join(RATE_CATALOG_CACHE_FILE)))
}

pub fn load_cached_rate_catalog(path: &Path) -> Option<RateCatalog> {
    let lmeta = std::fs::symlink_metadata(path).ok()?;
    if lmeta.file_type().is_symlink()
        || !lmeta.is_file()
        || lmeta.len() > RATE_CATALOG_BODY_CAP_BYTES as u64
    {
        return None;
    }
    let mut file = std::fs::File::open(path).ok()?;
    if !file.metadata().ok()?.is_file() {
        return None;
    }
    let mut buf = Vec::new();
    file.by_ref()
        .take((RATE_CATALOG_BODY_CAP_BYTES + 1) as u64)
        .read_to_end(&mut buf)
        .ok()?;
    if buf.len() > RATE_CATALOG_BODY_CAP_BYTES {
        return None;
    }
    let cat: RateCatalog = serde_json::from_slice(&buf).ok()?;
    (!cat.rates.is_empty() || !cat.contexts.is_empty()).then_some(cat)
}

pub fn load_default_cached_rate_catalog() -> Option<RateCatalog> {
    default_rate_catalog_cache_path().and_then(|p| load_cached_rate_catalog(&p))
}

pub fn save_cached_rate_catalog(path: &Path, catalog: &RateCatalog) -> Result<(), String> {
    if std::fs::symlink_metadata(path).is_ok_and(|m| m.file_type().is_symlink()) {
        return Err("refusing to overwrite symlink rate catalog cache".to_string());
    }
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent)
            .map_err(|e| format!("create rate catalog cache dir: {e}"))?;
    }
    let bytes =
        serde_json::to_vec(catalog).map_err(|e| format!("serialize rate catalog cache: {e}"))?;
    selt_shared::durable_write::atomic_write_no_sync(path, &bytes)
        .map_err(|e| format!("write rate catalog cache: {e}"))
}

fn price_tokens(tokens: u64, rate_per_million: Option<f64>) -> Option<f64> {
    if tokens == 0 {
        return Some(0.0);
    }
    let r = rate_per_million?;
    if !r.is_finite() || r < 0.0 {
        return None;
    }
    let usd = (tokens as f64) * r / ONE_MILLION;
    (usd.is_finite() && usd >= 0.0).then_some(usd)
}

/// Fail-closed cost attribution: missing rate for any non-zero usage leaves `usd: None`.
pub fn compute_trace_cost(
    role: RateRole,
    scope: RateScope,
    usage: &UsageTokens,
    snapshot: Option<&RateSnapshot>,
) -> TraceCostResult {
    let mut unknown = BTreeSet::new();
    let mut known = Vec::new();

    if usage.cache_write > 0
        && snapshot.is_none_or(|s| {
            s.cache_write_ttl_class
                .as_deref()
                .is_none_or(|c| c == "unknown")
        })
    {
        unknown.insert("cacheWriteTtlClass".to_string());
    }

    let r = snapshot.map(|s| &s.rates);
    let p_in = price_tokens(usage.input, r.and_then(|v| v.input));
    let p_cr = price_tokens(usage.cache_read, r.and_then(|v| v.cache_read));
    let p_cw = price_tokens(usage.cache_write, r.and_then(|v| v.cache_write));
    let p_out = price_tokens(usage.output, r.and_then(|v| v.output));

    for (name, val) in [
        ("input", p_in),
        ("cacheRead", p_cr),
        ("cacheWrite", p_cw),
        ("output", p_out),
    ] {
        if val.is_some() {
            known.push(name.to_string());
        } else {
            unknown.insert(name.to_string());
        }
    }

    let unknown_fields: Vec<String> = unknown.into_iter().collect();
    let usd = if unknown_fields.is_empty() {
        let sum =
            p_in.unwrap_or(0.0) + p_cr.unwrap_or(0.0) + p_cw.unwrap_or(0.0) + p_out.unwrap_or(0.0);
        (sum.is_finite() && sum >= 0.0).then_some(sum)
    } else {
        None
    };

    TraceCostResult {
        role,
        scope,
        usd,
        source: snapshot.map(|s| s.source.clone()),
        version: snapshot.and_then(|s| s.version.clone()),
        looked_up_at: snapshot.map(|s| s.looked_up_at.clone()),
        known_fields: known,
        unknown_fields,
        components: RateValues {
            input: p_in,
            cache_read: p_cr,
            cache_write: p_cw,
            output: p_out,
            reasoning: None,
            storage: None,
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn parses_catalog_and_computes_fail_closed_costs() {
        let fixture = json!({
            "version": "2026-12",
            "anthropic": {
                "models": {
                    "claude-sonnet-4-6": {
                        "reasoning": true,
                        "limit": { "context": 200000 },
                        "cost": { "input": 3.0, "output": 15.0, "cache_read": 0.3, "cache_write": 3.75 }
                    }
                }
            }
        });
        let catalog = parse_models_dev_catalog(&fixture, "2026-12-15T00:00:00Z");
        assert_eq!(
            catalog
                .contexts
                .get(&context_catalog_key(
                    ProviderId::Anthropic,
                    "claude-sonnet-4-6"
                ))
                .copied(),
            Some(200_000)
        );
        let snap = catalog
            .rates
            .get(&catalog_key(
                ProviderId::Anthropic,
                "claude-sonnet-4-6",
                RateRole::Main,
            ))
            .unwrap();

        let cost = compute_trace_cost(
            RateRole::Main,
            snap.scope.clone(),
            &UsageTokens {
                input: 1_000_000,
                cache_read: 1_000_000,
                cache_write: 0,
                output: 100_000,
                reasoning: None,
            },
            Some(snap),
        );
        assert_eq!(cost.usd, Some(3.0 + 0.3 + 1.5));
        assert!(cost.unknown_fields.is_empty());

        // Fail closed when snapshot missing for non-zero usage.
        let unknown = compute_trace_cost(
            RateRole::Main,
            snap.scope.clone(),
            &UsageTokens {
                input: 100,
                ..Default::default()
            },
            None,
        );
        assert_eq!(unknown.usd, None);
        assert!(unknown.unknown_fields.contains(&"input".to_string()));
    }

    #[test]
    fn opencode_zen_maps_to_opencode_provider_rates() {
        let fixture = json!({
            "version": "2026-12",
            "opencode": {
                "models": {
                    "gpt-6.1-sol": {
                        "reasoning": true,
                        "limit": { "context": 1050000 },
                        "cost": { "input": 2.0, "output": 8.0, "cache_read": 0.2 }
                    }
                }
            }
        });
        let catalog = parse_models_dev_catalog(&fixture, "2026-12-17T00:00:00Z");
        let snap = catalog
            .rates
            .get(&catalog_key(
                ProviderId::OpenCodeZen,
                "gpt-6.1-sol",
                RateRole::Main,
            ))
            .expect("OpenCodeZen should resolve rates from opencode catalog entry");
        assert_eq!(snap.rates.input, Some(2.0));
        assert_eq!(snap.rates.output, Some(8.0));
    }

    #[test]
    fn opencode_go_falls_back_to_opencode_rates() {
        // `opencode-go` absent entirely.
        let fixture = json!({
            "version": "2026-12",
            "opencode": {
                "models": {
                    "deepseek-v4": {
                        "limit": { "context": 128000 },
                        "cost": { "input": 0.5, "output": 1.5 }
                    }
                }
            }
        });
        let catalog = parse_models_dev_catalog(&fixture, "2026-12-17T00:00:00Z");
        let snap = catalog
            .rates
            .get(&catalog_key(
                ProviderId::OpenCodeGo,
                "deepseek-v4",
                RateRole::Main,
            ))
            .expect("OpenCodeGo should resolve rates from opencode fallback");
        assert_eq!(snap.rates.input, Some(0.5));
        assert_eq!(snap.rates.output, Some(1.5));

        // `opencode-go` present but lacking `cost` on the model.
        let fixture = json!({
            "version": "2026-12",
            "opencode-go": {
                "models": {
                    "deepseek-v4": { "limit": { "context": 128000 } }
                }
            },
            "opencode": {
                "models": {
                    "deepseek-v4": {
                        "cost": { "input": 0.5, "output": 1.5 }
                    }
                }
            }
        });
        let catalog = parse_models_dev_catalog(&fixture, "2026-12-17T00:00:00Z");
        let snap = catalog
            .rates
            .get(&catalog_key(
                ProviderId::OpenCodeGo,
                "deepseek-v4",
                RateRole::Main,
            ))
            .expect("OpenCodeGo should fall back when opencode-go lacks cost");
        assert_eq!(snap.rates.input, Some(0.5));
    }

    #[test]
    fn opencode_go_prefers_its_own_rates_over_fallback() {
        let fixture = json!({
            "version": "2026-12",
            "opencode-go": {
                "models": {
                    "deepseek-v4": {
                        "cost": { "input": 9.0, "output": 9.0 }
                    }
                }
            },
            "opencode": {
                "models": {
                    "deepseek-v4": {
                        "cost": { "input": 0.5, "output": 1.5 }
                    }
                }
            }
        });
        let catalog = parse_models_dev_catalog(&fixture, "2026-12-17T00:00:00Z");
        let snap = catalog
            .rates
            .get(&catalog_key(
                ProviderId::OpenCodeGo,
                "deepseek-v4",
                RateRole::Main,
            ))
            .expect("OpenCodeGo should resolve its own rates");
        assert_eq!(snap.rates.input, Some(9.0));
        assert_eq!(snap.rates.output, Some(9.0));
        // Unknown models still fail closed.
        assert!(
            catalog
                .rates
                .get(&catalog_key(
                    ProviderId::OpenCodeGo,
                    "no-such-model",
                    RateRole::Main
                ))
                .is_none()
        );
    }

    #[test]
    fn opencode_go_primary_context_and_reasoning_win_over_fallback() {
        let fixture = json!({
            "version": "2026-12",
            "opencode-go": {
                "models": {
                    "deepseek-v4": {
                        "limit": { "context": 256000 },
                        "reasoning": true
                    }
                }
            },
            "opencode": {
                "models": {
                    "deepseek-v4": {
                        "limit": { "context": 128000 },
                        "reasoning": false,
                        "cost": { "input": 0.5, "output": 1.5 }
                    }
                }
            }
        });
        let catalog = parse_models_dev_catalog(&fixture, "2026-12-17T00:00:00Z");
        assert_eq!(
            catalog
                .contexts
                .get(&context_catalog_key(ProviderId::OpenCodeGo, "deepseek-v4"))
                .copied(),
            Some(256_000)
        );
        assert_eq!(
            catalog
                .reasoning
                .get(&context_catalog_key(ProviderId::OpenCodeGo, "deepseek-v4"))
                .copied(),
            Some(true)
        );
        let snap = catalog
            .rates
            .get(&catalog_key(
                ProviderId::OpenCodeGo,
                "deepseek-v4",
                RateRole::Main,
            ))
            .expect("OpenCodeGo should fall back to opencode rates when primary lacks cost");
        assert_eq!(snap.rates.input, Some(0.5));
        assert_eq!(snap.rates.output, Some(1.5));
    }

    #[test]
    fn cached_rate_catalog_round_trips_and_rejects_bad_files() {
        let dir = std::env::temp_dir().join(format!("selt-rates-cache-{}", uuid::Uuid::new_v4()));
        let path = dir.join("nested").join(RATE_CATALOG_CACHE_FILE);
        assert_eq!(load_cached_rate_catalog(&path), None);

        let fixture = json!({
            "version": "2026-12",
            "anthropic": {
                "models": {
                    "claude-sonnet-4-6": {
                        "reasoning": true,
                        "limit": { "context": 200000 },
                        "cost": { "input": 3.0, "output": 15.0 }
                    }
                }
            }
        });
        let catalog = parse_models_dev_catalog(&fixture, "2026-12-15T00:00:00Z");
        save_cached_rate_catalog(&path, &catalog).unwrap();
        assert_eq!(load_cached_rate_catalog(&path), Some(catalog));

        // Corrupt JSON -> None.
        std::fs::write(&path, b"not json").unwrap();
        assert_eq!(load_cached_rate_catalog(&path), None);

        // Oversized file -> None.
        let f = std::fs::File::create(&path).unwrap();
        f.set_len((RATE_CATALOG_BODY_CAP_BYTES + 1) as u64).unwrap();
        drop(f);
        assert_eq!(load_cached_rate_catalog(&path), None);

        let _ = std::fs::remove_dir_all(&dir);
    }
}
