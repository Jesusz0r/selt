//! Live read-only loader for `AppPreferences` shared with the desktop app.

use std::path::{Path, PathBuf};

use selt_shared::preferences::{
    AppPreferences, default_app_preferences, normalize_app_preferences,
};

use crate::providers::ProviderId;

/// Resolve the active app's `preferences.json` path without touching host state when unset.
pub fn default_preferences_path() -> Option<PathBuf> {
    if let Some(dir) = std::env::var_os("SELT_DATA_DIR").filter(|s| !s.is_empty()) {
        return Some(PathBuf::from(dir).join("preferences.json"));
    }
    let home = std::env::var_os("HOME").filter(|s| !s.is_empty())?;
    Some(
        PathBuf::from(home)
            .join(".selt")
            .join("app")
            .join("preferences.json"),
    )
}

/// Load and normalize `AppPreferences` from `path`, returning defaults when absent or invalid.
pub fn load_app_preferences_from(path: Option<&Path>) -> AppPreferences {
    let Some(path) = path else {
        return default_app_preferences();
    };
    let Ok(raw) = std::fs::read_to_string(path) else {
        return default_app_preferences();
    };
    let Ok(value) = serde_json::from_str::<serde_json::Value>(&raw) else {
        return default_app_preferences();
    };
    normalize_app_preferences(&value)
}

/// Parse a `provider/model` string (preserving nested slashes such as `openrouter/meta/muse-ember-1.1`).
pub fn parse_qualified_provider_model(raw: &str) -> Option<(ProviderId, String)> {
    let (prov_raw, model_raw) = raw.trim().split_once('/')?;
    let provider = ProviderId::from_id(prov_raw.trim())?;
    let model = model_raw.trim();
    if model.is_empty() {
        return None;
    }
    Some((provider, model.to_string()))
}

/// Return true when `provider` has a configured credential in the default auth store or env.
pub fn default_provider_has_credential(provider: ProviderId) -> bool {
    let Some(auth_path) = crate::auth::default_auth_path() else {
        return false;
    };
    let store = crate::auth::AuthStore::new(auth_path);
    let env_lookup = |k: &str| std::env::var(k).ok();
    crate::catalog::provider_has_credential(&store, provider, &env_lookup)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_qualified_provider_model_including_nested_slashes() {
        assert_eq!(
            parse_qualified_provider_model("openrouter/meta/muse-ember-1.1"),
            Some((ProviderId::OpenRouter, "meta/muse-ember-1.1".to_string()))
        );
        assert_eq!(
            parse_qualified_provider_model("  openai-codex/gpt-6.3-astra  "),
            Some((ProviderId::OpenAiCodex, "gpt-6.3-astra".to_string()))
        );
        assert_eq!(parse_qualified_provider_model("gpt-6-luna"), None);
        assert_eq!(parse_qualified_provider_model("unknown/model"), None);
        assert_eq!(parse_qualified_provider_model("openai/   "), None);
    }

    #[test]
    fn load_returns_defaults_when_path_is_none_or_missing() {
        let defs = load_app_preferences_from(None);
        assert_eq!(defs.summary_model, None);
        assert_eq!(defs.subagent_model, None);
        assert_eq!(defs.subagent_effort, None);

        let missing = std::env::temp_dir().join(format!(
            "selt-prefs-missing-{}.json",
            uuid::Uuid::new_v4().simple()
        ));
        let loaded = load_app_preferences_from(Some(&missing));
        assert_eq!(loaded.summary_model, None);
    }

    #[test]
    fn load_reads_and_normalizes_temp_preferences_file() {
        let path = std::env::temp_dir().join(format!(
            "selt-prefs-test-{}.json",
            uuid::Uuid::new_v4().simple()
        ));
        std::fs::write(
            &path,
            r#"{"summaryModel":"openrouter/meta/muse-ember-1.1","subagentModel":"openai-codex/gpt-6.3-astra","subagentEffort":"LOW"}"#,
        )
        .unwrap();
        let loaded = load_app_preferences_from(Some(&path));
        let _ = std::fs::remove_file(&path);
        assert_eq!(
            loaded.summary_model.as_deref(),
            Some("openrouter/meta/muse-ember-1.1")
        );
        assert_eq!(
            loaded.subagent_model.as_deref(),
            Some("openai-codex/gpt-6.3-astra")
        );
        assert_eq!(loaded.subagent_effort.as_deref(), Some("low"));
    }
}
