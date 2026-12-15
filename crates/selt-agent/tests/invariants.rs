//! Comprehensive Phase 4 Block 4A invariant suite covering `v0.1.80` contracts.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use serde_json::{Value, json};

use selt_agent::auth::{
    ANTHROPIC_SUBSCRIPTION_LOGIN_REMOVED, AuthReadResult, AuthStore, CredentialSource,
    StoredCredential,
};
use selt_agent::front_matter::{
    FROZEN_IDENTITY, FrontMatterOpts, InstructionLoad, PROJECT_AGENTS_CAP, USER_AGENTS_CAP,
    build_frozen_system,
};
use selt_agent::models::{
    ANTHROPIC_DEFAULT_CONTEXT_WINDOW, ANTHROPIC_HAIKU_CONTEXT_WINDOW, EffortControl, EffortLevel,
    GOOGLE_DEFAULT_CONTEXT_WINDOW, OPENAI_MODERN_CONTEXT_WINDOW, UNKNOWN_CONTEXT_FLOOR,
    XAI_DEFAULT_CONTEXT_WINDOW, clamp_effort, fallback_context_window, supported_effort_levels,
};
use selt_agent::providers::{
    ProviderId, ProviderProtocol, extract_codex_account_id, protocol_endpoint, provider_definition,
    provider_protocol, zen_wire_protocol,
};
use selt_agent::reclaim::{ReclaimPlanOptions, build_reclaim_receipt, plan_reclamation};
use selt_agent::session::{
    MessageRole, ReplayContent, ReplayMessage, SessionBundle, SessionRevisionKind,
    StoredSessionRecord, format_stub,
};
use selt_agent::skills::{
    ATTACHED_RULES_CAP_BYTES, format_skill_index, is_valid_path_rule, match_path_rules, scan_skills,
};

static TEST_SEQ: AtomicU64 = AtomicU64::new(0);

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(label: &str) -> Self {
        let id = TEST_SEQ.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "selt-agent-test-{label}-{}-{id}",
            std::process::id()
        ));
        fs::create_dir_all(&path).expect("create test temp dir");
        Self { path }
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

#[test]
fn auth_store_v0180_compat_permissions_precedence_and_corrupt_refusal() {
    let dir = TempDir::new("auth");
    let auth_path = dir.path().join("auth.json");
    let store = AuthStore::new(&auth_path);

    assert_eq!(store.read(), AuthReadResult::Missing);

    // Write v0.1.80-compatible api_key + oauth entries atomically.
    store
        .modify_provider(ProviderId::OpenAi, false, |_| {
            Some(StoredCredential::ApiKey {
                key: "sk-stored-openai".to_string(),
                extra: BTreeMap::new(),
            })
        })
        .unwrap();
    store
        .modify_provider(ProviderId::OpenAiCodex, false, |_| {
            Some(StoredCredential::Oauth {
                access: "codex-access-1".to_string(),
                refresh: "codex-refresh-1".to_string(),
                expires_at: Some(1_900_000_000),
                account_id: Some("acct_123".to_string()),
                extra: BTreeMap::new(),
            })
        })
        .unwrap();

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let mode = fs::metadata(&auth_path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
    }

    // Stored credentials win over ambient env vars.
    let resolved = store
        .resolve_credential(ProviderId::OpenAi, |name| {
            (name == "OPENAI_API_KEY").then(|| "sk-env-ignored".to_string())
        })
        .unwrap();
    assert_eq!(resolved.token, "sk-stored-openai");
    assert_eq!(resolved.source, CredentialSource::ApiKey);
    assert_eq!(
        resolved.headers.get("authorization").map(String::as_str),
        Some("Bearer sk-stored-openai")
    );

    // ANTHROPIC_AUTH_TOKEN env picks Bearer rather than x-api-key.
    let anthropic_bearer = store
        .resolve_credential(ProviderId::Anthropic, |name| {
            (name == "ANTHROPIC_AUTH_TOKEN").then(|| "gateway-tok".to_string())
        })
        .unwrap();
    assert_eq!(
        anthropic_bearer
            .headers
            .get("authorization")
            .map(String::as_str),
        Some("Bearer gateway-tok")
    );
    assert!(!anthropic_bearer.headers.contains_key("x-api-key"));

    // Stored Anthropic subscription oauth is ignored/rejected when no API key fallback exists.
    fs::write(
        &auth_path,
        r#"{"anthropic":{"type":"oauth","access":"sub-tok","refresh":"sub-ref"}}"#,
    )
    .unwrap();
    let sub_err = store
        .resolve_credential(ProviderId::Anthropic, |_| None)
        .unwrap_err();
    assert_eq!(sub_err, ANTHROPIC_SUBSCRIPTION_LOGIN_REMOVED);

    // Corrupt auth.json refuses modification unless discard_corrupt = true.
    fs::write(&auth_path, "{corrupt json").unwrap();
    assert!(matches!(store.read(), AuthReadResult::Corrupt(_)));
    assert!(
        store
            .modify_provider(ProviderId::Xai, false, |_| Some(StoredCredential::ApiKey {
                key: "xai-key".to_string(),
                extra: BTreeMap::new(),
            }))
            .is_err()
    );
    let discarded = store
        .modify_provider(ProviderId::Xai, true, |_| {
            Some(StoredCredential::ApiKey {
                key: "xai-key".to_string(),
                extra: BTreeMap::new(),
            })
        })
        .unwrap();
    assert!(discarded);
    let xai = store.resolve_credential(ProviderId::Xai, |_| None).unwrap();
    assert_eq!(xai.token, "xai-key");
}

#[test]
fn providers_endpoints_codex_jwt_and_model_efforts() {
    assert_eq!(
        protocol_endpoint(
            "https://api.anthropic.com",
            "claude-sonnet-5",
            ProviderProtocol::AnthropicMessages,
            true
        ),
        "https://api.anthropic.com/v1/messages"
    );
    assert_eq!(
        protocol_endpoint(
            "https://api.openai.com/v1",
            "gpt-5.6-sol",
            ProviderProtocol::OpenAiResponses,
            true
        ),
        "https://api.openai.com/v1/responses"
    );
    assert_eq!(
        protocol_endpoint(
            "https://chatgpt.com/backend-api",
            "gpt-5.6-sol",
            ProviderProtocol::OpenAiCodexResponses,
            true
        ),
        "https://chatgpt.com/backend-api/codex/responses"
    );
    assert_eq!(
        protocol_endpoint(
            "https://generativelanguage.googleapis.com/v1beta",
            "google/gemini-3.7-flash",
            ProviderProtocol::GoogleGenerate,
            true
        ),
        "https://generativelanguage.googleapis.com/v1beta/models/gemini-3.7-flash:streamGenerateContent?alt=sse"
    );
    assert_eq!(
        protocol_endpoint(
            provider_definition(ProviderId::Google).base_url,
            "gemini-3.7-flash",
            ProviderProtocol::OpenAiCompletions,
            true
        ),
        "https://generativelanguage.googleapis.com/v1beta/openai/chat/completions"
    );

    assert_eq!(
        zen_wire_protocol("claude-sonnet-5", None),
        ProviderProtocol::AnthropicMessages
    );
    assert_eq!(
        zen_wire_protocol("gemini-3.7-flash", None),
        ProviderProtocol::GoogleGenerate
    );
    assert_eq!(
        zen_wire_protocol("gpt-5.6-sol", None),
        ProviderProtocol::OpenAiResponses
    );
    assert_eq!(
        provider_protocol(ProviderId::OpenCodeGo, "minimax-m1", None),
        ProviderProtocol::AnthropicMessages
    );

    let jwt_payload = URL_SAFE_NO_PAD
        .encode(br#"{"https://api.openai.com/auth":{"chatgpt_account_id":"acct_jwt_77"}}"#);
    let jwt = format!("hdr.{jwt_payload}.sig");
    assert_eq!(
        extract_codex_account_id(&jwt).as_deref(),
        Some("acct_jwt_77")
    );

    assert_eq!(
        fallback_context_window(ProviderId::Anthropic, "claude-sonnet-5-5"),
        ANTHROPIC_DEFAULT_CONTEXT_WINDOW
    );
    assert_eq!(
        fallback_context_window(ProviderId::Anthropic, "claude-haiku-5-5"),
        ANTHROPIC_DEFAULT_CONTEXT_WINDOW
    );
    assert_eq!(
        fallback_context_window(ProviderId::Anthropic, "claude-haiku-4-5"),
        ANTHROPIC_HAIKU_CONTEXT_WINDOW
    );
    assert_eq!(
        fallback_context_window(ProviderId::Google, "gemini-4-neon"),
        GOOGLE_DEFAULT_CONTEXT_WINDOW
    );
    assert_eq!(
        fallback_context_window(ProviderId::Google, "gemma-3-27b-it"),
        UNKNOWN_CONTEXT_FLOOR
    );
    assert_eq!(
        fallback_context_window(ProviderId::OpenAi, "gpt-6.2-sol"),
        OPENAI_MODERN_CONTEXT_WINDOW
    );
    assert_eq!(
        fallback_context_window(ProviderId::Xai, "grok-4.7"),
        XAI_DEFAULT_CONTEXT_WINDOW
    );
    assert_eq!(
        fallback_context_window(ProviderId::OpenRouter, "custom-unknown-model"),
        UNKNOWN_CONTEXT_FLOOR
    );

    let openai_levels = supported_effort_levels(
        ProviderId::OpenAi,
        "gpt-5.6-sol",
        ProviderProtocol::OpenAiResponses,
        None,
    );
    assert_eq!(
        clamp_effort(EffortLevel::Max, &openai_levels),
        (EffortLevel::XHigh, EffortControl::Explicit)
    );
    assert_eq!(
        clamp_effort(EffortLevel::High, &[]),
        (EffortLevel::Medium, EffortControl::ProviderDefault)
    );
}

#[test]
fn front_matter_determinism_and_skill_rule_caps() {
    let dir = TempDir::new("front-matter");
    let proj = dir.path().join("project");
    let home = dir.path().join("home");
    let external = dir.path().join("external");
    fs::create_dir_all(proj.join("src")).unwrap();
    fs::create_dir_all(proj.join(".agents/skills/good-rule")).unwrap();
    fs::create_dir_all(proj.join(".agents/skills/disabled-skill")).unwrap();
    fs::create_dir_all(home.join(".agents/skills/user-skill")).unwrap();
    fs::create_dir_all(&external).unwrap();
    fs::write(
        proj.join("AGENTS.md"),
        "# Project Rules\nKeep tests fast.\n",
    )
    .unwrap();
    fs::write(proj.join("Cargo.toml"), "[package]\nname = \"demo\"\n").unwrap();
    fs::write(proj.join("src/lib.rs"), "pub fn ok() {}\n").unwrap();
    fs::write(
        home.join(".agents/AGENTS.md"),
        "# User Rules\nPrefer clarity.\n",
    )
    .unwrap();

    fs::write(
        proj.join(".agents/skills/good-rule/SKILL.md"),
        "---\nname: good-rule\ndescription: Rust guide\npaths: [\"src/**/*.rs\"]\n---\nAlways check boundaries.\n",
    )
    .unwrap();
    fs::write(
        proj.join(".agents/skills/disabled-skill/SKILL.md"),
        "---\nname: disabled-skill\ndisable-model-invocation: true\n---\nHidden body\n",
    )
    .unwrap();
    fs::write(
        home.join(".agents/skills/user-skill/SKILL.md"),
        "---\nname: user-skill\ndescription: Global skill\n---\nUser skill body\n",
    )
    .unwrap();
    fs::write(
        external.join("secret.md"),
        "---\nname: escaped\n---\nNope\n",
    )
    .unwrap();

    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(&external, proj.join(".agents/skills/escaped-symlink")).unwrap();
    }

    let opts = FrontMatterOpts {
        cwd: proj.clone(),
        user_agents_path: Some(home.join(".agents/AGENTS.md")),
        user_skill_dir: Some(home.join(".agents/skills")),
        date_override: Some("2026-12-14".to_string()),
        include_probes: false,
    };
    let a = build_frozen_system(&opts);
    let b = build_frozen_system(&opts);

    assert_eq!(a.system, b.system);
    assert!(a.system.starts_with(FROZEN_IDENTITY));
    assert_eq!(a.diagnostics.user_instructions, InstructionLoad::Loaded);
    assert_eq!(a.diagnostics.project_instructions, InstructionLoad::Loaded);
    assert_eq!(a.diagnostics.skills_discovered, 2);
    assert!(!a.system.contains("Always check boundaries."));
    assert!(!a.system.contains("disabled-skill"));
    assert!(!a.system.contains("escaped"));

    let id_pos = a.system.find("<agent_core>").unwrap();
    let env_pos = a.system.find("<environment>").unwrap();
    let user_pos = a.system.find("<user_instructions>").unwrap();
    let skill_pos = a.system.find("<skill-index>").unwrap();
    let proj_pos = a.system.find("<project_instructions>").unwrap();
    assert!(id_pos < env_pos && env_pos < user_pos && user_pos < skill_pos && skill_pos < proj_pos);

    assert!(is_valid_path_rule("src/**/*.rs"));
    assert!(!is_valid_path_rule("../escape"));
    assert!(!is_valid_path_rule("/abs/path"));
    assert!(!is_valid_path_rule("src/{a,b}.rs"));

    let matched = match_path_rules(&a.skills, &proj, &proj.join("src/lib.rs"));
    assert_eq!(matched.rules.len(), 1);
    assert_eq!(matched.rules[0].name, "good-rule");

    let tight = format_skill_index(&a.skills, 20, false);
    assert!(tight.text.len() <= 20);
    assert_eq!(tight.omitted, a.skills.len());

    // Verify 8 KiB attached rules cap truncates cleanly.
    fs::write(
        proj.join(".agents/skills/good-rule/SKILL.md"),
        format!(
            "---\nname: good-rule\npaths: [\"src/**/*.rs\"]\n---\n{}",
            "x".repeat(ATTACHED_RULES_CAP_BYTES + 100)
        ),
    )
    .unwrap();
    let big = match_path_rules(&a.skills, &proj, &proj.join("src/lib.rs"));
    assert!(big.truncated);
    assert_eq!(big.omitted_paths.len(), 1);
}

#[test]
fn session_rotation_replay_orphan_recovery_and_archive() {
    let dir = TempDir::new("session");
    let bundle = SessionBundle::new(dir.path().join("sess-1")).with_limits(256, 64 * 1024);

    let big_output = "A".repeat(2600);
    let tool_msg = ReplayMessage {
        role: MessageRole::User,
        content: ReplayContent::Blocks(vec![json!({
            "type": "tool_result",
            "tool_use_id": "call_1",
            "content": big_output,
        })]),
        sseq: 2,
        tokens: None,
    };
    let asst_orphan = ReplayMessage {
        role: MessageRole::Assistant,
        content: ReplayContent::Blocks(vec![json!({
            "type": "tool_use",
            "id": "call_orphan",
            "name": "bash",
            "input": { "command": "echo hi" },
        })]),
        sseq: 3,
        tokens: None,
    };

    bundle
        .append_record(&StoredSessionRecord::Settings {
            storage_seq: 1,
            effort: "high".to_string(),
            model: Some("anthropic/claude-sonnet-5".to_string()),
        })
        .unwrap();
    bundle
        .append_record(&StoredSessionRecord::Message {
            storage_seq: 2,
            message: tool_msg.clone(),
        })
        .unwrap();

    // Plan reclamation for message 2 with high pressure and append prune revision.
    let picks = plan_reclamation(
        &[tool_msg, asst_orphan.clone()],
        &ReclaimPlanOptions {
            system_tokens: 1_000,
            tool_schema_tokens: 0,
            usable_window: 100,
            protect_turns: 0,
            billed_tokens: None,
        },
    );
    assert!(!picks.is_empty());
    let receipt = build_reclaim_receipt("rev-1", &picks);
    bundle
        .append_record(&StoredSessionRecord::Revision {
            storage_seq: 3,
            revision: SessionRevisionKind::Prune {
                revision_id: receipt.revision_id,
                targets: receipt.targets,
            },
        })
        .unwrap();
    bundle
        .append_record(&StoredSessionRecord::Message {
            storage_seq: 4,
            message: asst_orphan,
        })
        .unwrap();

    let segs = bundle.list_segments().unwrap();
    assert!(
        segs.len() >= 2,
        "expected segment rotation into part-*.jsonl"
    );

    let replayed = bundle.replay(None).unwrap();
    assert_eq!(replayed.effort.as_deref(), Some("high"));
    assert_eq!(replayed.model.as_deref(), Some("anthropic/claude-sonnet-5"));
    assert_eq!(
        replayed.recovered_orphan_tool_calls,
        vec!["call_orphan".to_string()]
    );
    // Stubbed message + assistant orphan + synthetic tool_result = 3 messages.
    assert_eq!(replayed.messages.len(), 3);
    if let ReplayContent::Blocks(b) = &replayed.messages[0].content {
        assert_eq!(b[0].get("stubbed").and_then(Value::as_bool), Some(true));
        let expected_prefix = format_stub(2600, "tool", 2, None);
        assert_eq!(
            b[0].get("content").and_then(Value::as_str),
            Some(expected_prefix.as_str())
        );
    } else {
        panic!("expected blocks on pruned message");
    }

    let archived = bundle.archive_current(12345).unwrap().unwrap();
    assert!(archived.exists());
    assert!(!bundle.current_dir().exists());
}

#[test]
fn skills_override_nested_and_instruction_caps_and_v0180_session_jsonl() {
    let dir = TempDir::new("parity-fixes");
    let proj = dir.path().join("proj");
    let user_skills = dir.path().join("user-skills");
    fs::create_dir_all(proj.join(".agents/skills/nested/sub")).unwrap();
    fs::create_dir_all(user_skills.join("shared-skill")).unwrap();
    fs::create_dir_all(user_skills.join("node_modules/ignored-skill")).unwrap();

    fs::write(
        user_skills.join("shared-skill/SKILL.md"),
        "---\nname: shared-skill\ndescription: User version\n---\nuser body\n",
    )
    .unwrap();
    fs::write(
        user_skills.join("node_modules/ignored-skill/SKILL.md"),
        "---\nname: ignored-skill\ndescription: Should be skipped\n---\n",
    )
    .unwrap();
    fs::write(
        proj.join(".agents/skills/nested/sub/SKILL.md"),
        "---\nname: shared-skill\ndescription: Project version overrides user\n---\nproject body\n",
    )
    .unwrap();

    let scanned = scan_skills(&[user_skills.clone(), proj.join(".agents/skills")]);
    assert_eq!(scanned.skills.len(), 1);
    assert_eq!(scanned.skills[0].name, "shared-skill");
    assert_eq!(
        scanned.skills[0].description,
        "Project version overrides user"
    );

    // Instruction display caps match v0.1.80 (8 KiB user, 24 KiB project).
    let user_agents = dir.path().join("USER_AGENTS.md");
    fs::write(&user_agents, "U".repeat(USER_AGENTS_CAP + 500)).unwrap();
    fs::write(proj.join("AGENTS.md"), "P".repeat(PROJECT_AGENTS_CAP + 500)).unwrap();
    let frozen = build_frozen_system(&FrontMatterOpts {
        cwd: proj.clone(),
        user_agents_path: Some(user_agents),
        user_skill_dir: Some(user_skills),
        date_override: Some("2026-12-14".to_string()),
        include_probes: false,
    });
    assert_eq!(
        frozen.diagnostics.user_instructions,
        InstructionLoad::Truncated
    );
    assert_eq!(
        frozen.diagnostics.project_instructions,
        InstructionLoad::Truncated
    );

    // Replay raw v0.1.80 JSONL record without inner `sseq`.
    let legacy_bundle = SessionBundle::new(dir.path().join("legacy-sess"));
    fs::create_dir_all(legacy_bundle.current_dir()).unwrap();
    fs::write(
        legacy_bundle.active_file(),
        "{\"type\":\"message\",\"storageSeq\":7,\"message\":{\"role\":\"user\",\"content\":\"hello v0.1.80\"}}\n",
    )
    .unwrap();
    let replayed = legacy_bundle.replay(None).unwrap();
    assert_eq!(replayed.last_seq, 7);
    assert_eq!(replayed.messages.len(), 1);
    assert_eq!(replayed.messages[0].sseq, 7);
}
