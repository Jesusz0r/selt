//! Comprehensive Phase 4 Block 4A invariant suite covering `v0.1.80` contracts.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use base64::Engine as _;
use base64::engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD};
use serde_json::{Value, json};
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex};

use selt_agent::auth::{
    ANTHROPIC_SUBSCRIPTION_LOGIN_REMOVED, AuthReadResult, AuthStore, CredentialSource,
    StoredCredential,
};
use selt_agent::catalog::CatalogRouteHints;
use selt_agent::compaction::{IMAGE_TOKEN_ESTIMATE, estimate_message_tokens};
use selt_agent::engine::{AgentConfig, AgentEngine, SubagentRuntimeConfig};
use selt_agent::front_matter::{
    FROZEN_IDENTITY, FrontMatterOpts, InstructionLoad, PROJECT_AGENTS_CAP, USER_AGENTS_CAP,
    build_frozen_system, format_environment,
};
use selt_agent::models::{
    ANTHROPIC_DEFAULT_CONTEXT_WINDOW, ANTHROPIC_HAIKU_CONTEXT_WINDOW, EffortControl, EffortLevel,
    GOOGLE_DEFAULT_CONTEXT_WINDOW, OPENAI_MODERN_CONTEXT_WINDOW, UNKNOWN_CONTEXT_FLOOR,
    XAI_DEFAULT_CONTEXT_WINDOW, clamp_effort, fallback_context_window, supported_effort_levels,
};
use selt_agent::projection::{
    WireMessage, expand_image_refs, project_request_messages, validate_tool_sequences,
};
use selt_agent::protocol::client::ProviderTransport;
use selt_agent::protocol::wire::{
    ModelResponse, ResponseUsage, StopReason, StreamDelta, TurnRequestParams, build_request_body,
};
use selt_agent::providers::{
    ProviderId, ProviderProtocol, extract_codex_account_id, protocol_endpoint, provider_definition,
    provider_protocol, zen_wire_protocol,
};
use selt_agent::reclaim::{ReclaimPlanOptions, build_reclaim_receipt, plan_reclamation};
use selt_agent::session::{
    MAX_SESSION_RECORD_BYTES, MessageRole, ReplayContent, ReplayMessage, SessionBundle,
    SessionRevisionKind, StoredSessionRecord, format_stub,
};
use selt_agent::sidecar::SidecarWriter;
use selt_agent::skills::{
    ATTACHED_RULES_CAP_BYTES, format_skill_index, is_valid_path_rule, match_path_rules, scan_skills,
};
use selt_shared::permissions::{AgentPermissionMode, ProjectPermissionRules};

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
        ANTHROPIC_HAIKU_CONTEXT_WINDOW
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
        memory_root: None,
        project_key: None,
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
        memory_root: None,
        project_key: None,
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

#[test]
fn session_externalizes_large_images_expands_on_wire_and_prunes_cleanly() {
    let dir = TempDir::new("large-image-bundle");
    let bundle = SessionBundle::new(dir.path().join("bundle"));

    // 900 KiB raw PNG -> ~1.2 MiB base64, which would exceed MAX_SESSION_RECORD_BYTES (1 MiB) inline.
    let mut raw_png = vec![0x89, b'P', b'N', b'G', b'\r', b'\n', 0x1a, b'\n'];
    raw_png.resize(900 * 1024, 0xAB);
    let b64 = STANDARD.encode(&raw_png);
    assert!(b64.len() > MAX_SESSION_RECORD_BYTES);

    let mut tool_msg = ReplayMessage {
        role: MessageRole::User,
        content: ReplayContent::Blocks(vec![
            json!({
                "type": "tool_result",
                "tool_use_id": "call_shot",
                "is_error": false,
                "content": [
                    { "type": "text", "text": "{\"viewport\":\"mobile\"}" },
                    {
                        "type": "image",
                        "source": {
                            "type": "base64",
                            "media_type": "image/png",
                            "data": b64,
                        }
                    }
                ]
            }),
            json!({ "type": "text", "text": "[meter] turn 1" }),
        ]),
        sseq: 2,
        tokens: None,
    };

    let asst_msg = ReplayMessage {
        role: MessageRole::Assistant,
        content: ReplayContent::Blocks(vec![json!({
            "type": "tool_use",
            "id": "call_shot",
            "name": "preview",
            "input": { "action": "screenshot" }
        })]),
        sseq: 1,
        tokens: None,
    };
    bundle
        .append_record(&StoredSessionRecord::Message {
            storage_seq: 1,
            message: asst_msg.clone(),
        })
        .unwrap();

    bundle.externalize_message_images(&mut tool_msg).unwrap();
    bundle
        .append_record(&StoredSessionRecord::Message {
            storage_seq: 2,
            message: tool_msg.clone(),
        })
        .unwrap();

    // JSONL segment stayed tiny while full PNG bytes live under `<bundle>/images/`.
    let seg_bytes = fs::read(bundle.active_file()).unwrap();
    assert!(seg_bytes.len() < 8 * 1024);
    let rel_path = match &tool_msg.content {
        ReplayContent::Blocks(b) => b[0]["content"][1]["source"]["path"]
            .as_str()
            .expect("file ref path")
            .to_string(),
        _ => panic!("expected blocks"),
    };
    assert!(rel_path.starts_with("images/") && rel_path.ends_with(".png"));
    assert_eq!(
        fs::read(bundle.bundle_dir().join(&rel_path)).unwrap(),
        raw_png
    );

    // Token estimator counts the nested image as IMAGE_TOKEN_ESTIMATE (not 300k, not 50).
    let est = estimate_message_tokens(&tool_msg);
    assert!((IMAGE_TOKEN_ESTIMATE..IMAGE_TOKEN_ESTIMATE + 200).contains(&est));

    // Replay + projection + wire expansion restores exact base64 inside tool_result.
    let replayed = bundle.replay(None).unwrap();
    let mut projected = project_request_messages(&replayed.messages, &[]);
    expand_image_refs(&mut projected.messages, bundle.bundle_dir());
    let expanded_src =
        &projected.messages[1].content.as_array().unwrap()[0]["content"][1]["source"];
    assert_eq!(expanded_src["type"], "base64");
    assert_eq!(expanded_src["media_type"], "image/png");
    assert_eq!(expanded_src["data"].as_str().unwrap(), b64);

    // Reclamation prunes nested-image tool_result behind protect_turns cleanly to a stub string.
    let later_user = ReplayMessage {
        role: MessageRole::User,
        content: ReplayContent::Text("next question".into()),
        sseq: 3,
        tokens: None,
    };
    bundle
        .append_record(&StoredSessionRecord::Message {
            storage_seq: 3,
            message: later_user.clone(),
        })
        .unwrap();
    let history = bundle.replay(None).unwrap().messages;
    let picks = plan_reclamation(
        &history,
        &ReclaimPlanOptions {
            usable_window: 2_000,
            protect_turns: 1,
            ..ReclaimPlanOptions::default()
        },
    );
    assert_eq!(picks.len(), 1);
    let receipt = build_reclaim_receipt("rev-img-1", &picks);
    bundle
        .append_record(&StoredSessionRecord::Revision {
            storage_seq: 4,
            revision: SessionRevisionKind::Prune {
                revision_id: receipt.revision_id,
                targets: receipt.targets,
            },
        })
        .unwrap();
    let pruned = bundle.replay(None).unwrap();
    let pruned_content = &match &pruned.messages[1].content {
        ReplayContent::Blocks(b) => b[0]["content"].clone(),
        _ => panic!("expected blocks"),
    };
    assert!(
        pruned_content
            .as_str()
            .is_some_and(|s| s.starts_with("[cleared:") && s.contains("preview")),
        "expected stub string without image source, got {pruned_content}"
    );

    // Missing image file degrades gracefully to a text placeholder on wire expansion.
    fs::remove_file(bundle.bundle_dir().join(&rel_path)).unwrap();
    let mut projected_missing = project_request_messages(&replayed.messages, &[]);
    expand_image_refs(&mut projected_missing.messages, bundle.bundle_dir());
    let fallback = &projected_missing.messages[1].content.as_array().unwrap()[0]["content"][1];
    assert_eq!(fallback["type"], "text");
    assert!(
        fallback["text"]
            .as_str()
            .unwrap()
            .contains("image unavailable")
    );
}

#[test]
fn mid_history_orphan_tool_use_recovers_across_projection_and_responses_wire() {
    let dir = TempDir::new("mid-history-orphan");
    let bundle = SessionBundle::new(dir.path().join("bundle"));

    // Reproduce the exact on-disk state when tool_result failed to persist before user typed `continua`.
    bundle
        .append_record(&StoredSessionRecord::Message {
            storage_seq: 100,
            message: ReplayMessage {
                role: MessageRole::Assistant,
                content: ReplayContent::Blocks(vec![
                    json!({
                        "type": "tool_use",
                        "id": "call_f8735e4b1a794b0698f86c27359fb680",
                        "name": "preview",
                        "input": { "action": "screenshot" }
                    }),
                    json!({
                        "type": "tool_use",
                        "id": "call_8ef328bb032d402b8be9e791dacb1c7f",
                        "name": "bash",
                        "input": { "command": "echo hi" }
                    }),
                ]),
                sseq: 100,
                tokens: Some(293),
            },
        })
        .unwrap();
    bundle
        .append_record(&StoredSessionRecord::Message {
            storage_seq: 102,
            message: ReplayMessage {
                role: MessageRole::User,
                content: ReplayContent::Text("continua".into()),
                sseq: 102,
                tokens: None,
            },
        })
        .unwrap();

    let replayed = bundle.replay(None).unwrap();
    let projected = project_request_messages(&replayed.messages, &[]);
    let body = build_request_body(&TurnRequestParams {
        provider: ProviderId::OpenAiCodex,
        protocol: ProviderProtocol::OpenAiCodexResponses,
        model: "gpt-6.3-astra",
        system: "sys",
        messages: &projected.messages,
        tools: &[],
        max_tokens: 1024,
        effort: EffortLevel::Medium,
        effort_control: EffortControl::Explicit,
        session_id: "sess-orphan",
        include_anthropic_web_search: false,
        read_only: false,
        cache_identity: None,
        anthropic_cache_markers: false,
        prompt_cache_key: false,
        prompt_cache_options: false,
        prompt_cache_breakpoints: false,
    });
    let input = body["input"].as_array().expect("responses input array");
    let output_ids: Vec<&str> = input
        .iter()
        .filter(|item| item["type"] == "function_call_output")
        .filter_map(|item| item["call_id"].as_str())
        .collect();
    assert_eq!(
        output_ids,
        vec![
            "call_f8735e4b1a794b0698f86c27359fb680",
            "call_8ef328bb032d402b8be9e791dacb1c7f",
        ]
    );
    let last_user = input.last().expect("trailing user text");
    assert_eq!(last_user["role"], "user");
    assert_eq!(last_user["content"][0]["text"], "continua");

    // Partial results + consecutive assistant turns also stay well-formed.
    let repaired = validate_tool_sequences(vec![
        WireMessage {
            role: MessageRole::Assistant,
            content: json!([
                { "type": "tool_use", "id": "c1", "name": "bash", "input": {} },
                { "type": "tool_use", "id": "c2", "name": "bash", "input": {} }
            ]),
        },
        WireMessage {
            role: MessageRole::User,
            content: json!([
                { "type": "tool_result", "tool_use_id": "c1", "content": "ok" },
                { "type": "text", "text": "go on" }
            ]),
        },
        WireMessage {
            role: MessageRole::Assistant,
            content: json!([{ "type": "tool_use", "id": "c3", "name": "bash", "input": {} }]),
        },
        WireMessage {
            role: MessageRole::Assistant,
            content: json!([{ "type": "text", "text": "done" }]),
        },
    ]);
    let u1 = repaired[1].content.as_array().unwrap();
    assert_eq!(u1[0]["tool_use_id"], "c1");
    assert_eq!(u1[1]["tool_use_id"], "c2");
    assert_eq!(u1[1]["is_error"], true);
    assert_eq!(u1[2]["type"], "text");
    assert_eq!(repaired[3].role, MessageRole::User);
    assert_eq!(
        repaired[3].content.as_array().unwrap()[0]["tool_use_id"],
        "c3"
    );
    assert_eq!(repaired[4].role, MessageRole::Assistant);
}

struct CaptureTransport {
    requests: Arc<Mutex<Vec<Value>>>,
}

impl ProviderTransport for CaptureTransport {
    fn stream_turn(
        &self,
        params: &TurnRequestParams<'_>,
        _cancel: &AtomicBool,
        on_delta: &mut dyn FnMut(StreamDelta),
    ) -> Result<ModelResponse, String> {
        let body = build_request_body(params);
        self.requests.lock().unwrap().push(body);
        on_delta(StreamDelta::Text("Listo.".into()));
        Ok(ModelResponse {
            blocks: vec![json!({ "type": "text", "text": "Listo." })],
            stop_reason: StopReason::EndTurn,
            usage: ResponseUsage {
                uncached_input_tokens: Some(100),
                output_tokens: 5,
                cache_read_tokens: Some(0),
                cache_write_tokens: Some(0),
                reasoning_tokens: None,
                reported_usd: None,
            },
        })
    }
}

#[test]
fn engine_persists_large_user_image_and_recovers_mid_history_orphan_session() {
    let dir = TempDir::new("engine-large-img-orphan");
    let proj = dir.path().join("proj");
    fs::create_dir_all(&proj).unwrap();
    let bundle = SessionBundle::new(dir.path().join("bundle"));

    // Pre-seed a broken session ending with unanswered tool_use + `"continua"`.
    bundle
        .append_record(&StoredSessionRecord::Message {
            storage_seq: 1,
            message: ReplayMessage {
                role: MessageRole::Assistant,
                content: ReplayContent::Blocks(vec![json!({
                    "type": "tool_use",
                    "id": "call_orphan_1",
                    "name": "preview",
                    "input": { "action": "screenshot" }
                })]),
                sseq: 1,
                tokens: Some(20),
            },
        })
        .unwrap();
    bundle
        .append_record(&StoredSessionRecord::Message {
            storage_seq: 3,
            message: ReplayMessage {
                role: MessageRole::User,
                content: ReplayContent::Text("continua".into()),
                sseq: 3,
                tokens: None,
            },
        })
        .unwrap();

    let captured = Arc::new(Mutex::new(Vec::new()));
    let mut engine = AgentEngine::new(
        AgentConfig {
            provider: ProviderId::OpenAiCodex,
            model: "gpt-6.3-astra".into(),
            cwd: proj,
            user_agents_path: None,
            user_skill_dir: None,
            session_id: "sess-engine-img".into(),
            session_bundle: bundle.clone(),
            sidecar: SidecarWriter::new(None, None, 1),
            effort: EffortLevel::Medium,
            max_tokens: 1024,
            context_window: Some(200_000),
            catalog_hints: CatalogRouteHints::default(),
            permission_mode: AgentPermissionMode::default(),
            permission_rules: ProjectPermissionRules::default(),
            plan_mode: false,
            read_only: false,
            worldline_candidate: false,
            mcp_config_path: None,
            mcp_auth_path: None,
            allow_loopback_mcp: false,
            subagent: SubagentRuntimeConfig::default(),
            approve_bash: None,
            cancel: Arc::new(AtomicBool::new(false)),
        },
        CaptureTransport {
            requests: Arc::clone(&captured),
        },
    );
    engine.replay_existing().unwrap();

    // Attach a > 900 KiB PNG (base64 > MAX_SESSION_RECORD_BYTES) in a live user prompt.
    let mut raw_png = vec![0x89, b'P', b'N', b'G', b'\r', b'\n', 0x1a, b'\n'];
    raw_png.resize(900 * 1024, 0x5A);
    let b64 = STANDARD.encode(&raw_png);
    let img_block = json!({
        "type": "image",
        "source": {
            "type": "base64",
            "media_type": "image/png",
            "data": b64,
        }
    });

    let summary = engine
        .run_prompt_with_images("revisa esta captura", &[img_block], None, &mut |_| {})
        .expect("large image prompt + broken orphan session should succeed");
    assert_eq!(summary.status, "success");

    // Verify wire request had BOTH the synthesized function_call_output AND expanded data URI image.
    let reqs = captured.lock().unwrap();
    assert_eq!(reqs.len(), 1);
    let input = reqs[0]["input"].as_array().unwrap();
    assert!(input.iter().any(|item| {
        item["type"] == "function_call_output" && item["call_id"] == "call_orphan_1"
    }));
    let expected_url = format!("data:image/png;base64,{b64}");
    assert!(input.iter().any(|item| {
        item["content"]
            .as_array()
            .is_some_and(|arr| arr.iter().any(|p| p["image_url"] == expected_url))
    }));
    // And session.jsonl remained compact (< 8 KiB) with image externalized to images/.
    assert!(fs::read(bundle.active_file()).unwrap().len() < 8 * 1024);
}

#[test]
fn format_environment_lists_depth_two_bounded_and_respects_gitignore() {
    let dir = TempDir::new("env-depth2");
    let root = dir.path();

    fs::create_dir_all(root.join("src/nested")).unwrap();
    fs::create_dir_all(root.join("test")).unwrap();
    fs::create_dir_all(root.join(".hidden")).unwrap();
    fs::create_dir_all(root.join("empty_dir")).unwrap();
    fs::create_dir_all(root.join("big")).unwrap();

    fs::write(root.join("README.md"), "# demo\n").unwrap();
    fs::write(root.join("src/math.mjs"), "export const x = 1;\n").unwrap();
    fs::write(root.join("src/nested/deep.mjs"), "export const y = 2;\n").unwrap();
    fs::write(root.join("src/ignored.mjs"), "ignored\n").unwrap();
    fs::write(root.join("test/math.test.mjs"), "// test\n").unwrap();
    fs::write(root.join(".hidden/secret.txt"), "secret\n").unwrap();
    fs::write(root.join("ignored.txt"), "ignored\n").unwrap();
    fs::write(root.join(".gitignore"), "ignored.txt\nsrc/ignored.mjs\n").unwrap();

    for i in 0..35 {
        fs::write(root.join(format!("big/f{i:02}.txt")), "x\n").unwrap();
    }

    let a = format_environment(root, Some("2026-12-14"), false);
    let b = format_environment(root, Some("2026-12-14"), false);
    assert_eq!(a, b);

    for expected in [
        "\"README.md\"",
        "\"src/math.mjs\"",
        "\"src/nested/\"",
        "\"test/math.test.mjs\"",
        "\".hidden/\"",
        "\"empty_dir/\"",
        "\"big/...\"",
    ] {
        assert!(
            a.contains(expected),
            "expected listing to contain {expected}, got:\n{a}"
        );
    }

    for forbidden in [
        "\".hidden/secret.txt\"",
        "\"ignored.txt\"",
        "\"src/ignored.mjs\"",
        "\"src/nested/deep.mjs\"",
        "\"big/f34.txt\"",
    ] {
        assert!(
            !a.contains(forbidden),
            "expected listing NOT to contain {forbidden}, got:\n{a}"
        );
    }
}
