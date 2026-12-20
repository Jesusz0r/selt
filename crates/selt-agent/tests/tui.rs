//! Block 4C unit tests for native `selt-agent` TUI rendering, key decoding,
//! folding, slash commands, masked `/login`, and bash intervention sidecar events.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use selt_shared::permissions::AgentPermissionMode;

use selt_agent::auth::{AuthStore, CredentialSource};
use selt_agent::catalog::ModelInfo;
use selt_agent::engine::EngineEvent;
use selt_agent::front_matter::{FrontMatterDiagnostics, InstructionLoad};
use selt_agent::models::EffortLevel;
use selt_agent::providers::{LoginMode, ProviderId};
use selt_agent::session::{
    MessageRole, ReplayContent, ReplayMessage, SessionBundle, StoredSessionRecord,
};
use selt_agent::sidecar::SidecarWriter;
use selt_agent::skills::SkillIndexSkill;
use selt_agent::tui::{
    ChoiceItem, ChoiceKind, ChoiceOverlay, ParsedAuthCmd, ScreenDiffState, SlashOutcome,
    TranscriptEntry, TuiAction, TuiApp, TuiKey, TuiSessionConfig, apply_choice_selection,
    apply_list_models, apply_model_switch, apply_resume_session, emit_bash_intervention,
    execute_slash_command, parse_auth_command, parse_bang_command, parse_key_bytes,
    persist_bang_to_session, render_frame, render_frame_diff, run_compact_session, run_logout,
    save_api_key_credential,
};

static TUI_SEQ: AtomicU64 = AtomicU64::new(0);

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(label: &str) -> Self {
        let id = TUI_SEQ.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "selt-agent-tui-test-{label}-{}-{id}",
            std::process::id()
        ));
        fs::create_dir_all(&path).expect("create temp dir");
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

fn demo_app(cwd: PathBuf) -> TuiApp {
    TuiApp::new(TuiSessionConfig {
        provider: Some(ProviderId::Anthropic),
        model: "claude-sonnet-5".to_string(),
        cwd,
        effort: EffortLevel::Medium,
        context_window: 1_000_000,
        permission_mode: AgentPermissionMode::Ask,
        plan_mode: false,
        diagnostics: FrontMatterDiagnostics {
            skills_discovered: 1,
            skills_omitted: 0,
            scan_capped: false,
            user_instructions: InstructionLoad::Loaded,
            project_instructions: InstructionLoad::Loaded,
        },
        skills: Vec::new(),
    })
}

#[test]
fn tui_renders_two_row_header_folds_and_toggles_thinking() {
    let dir = TempDir::new("render-fold");
    let mut app = demo_app(dir.path().to_path_buf());
    app.tokens_in = 1200;
    app.tokens_out = 340;
    app.cache_share = Some(0.95);
    app.estimated_context_tokens = 200_000;

    app.push_user("Explain main.rs");
    app.apply_engine_event(&EngineEvent::ThinkingDelta("Reading structure".into()));
    // While streaming, thinking starts expanded.
    assert!(matches!(
        app.entries.last(),
        Some(TranscriptEntry::Thinking {
            expanded: true,
            streaming: true,
            ..
        })
    ));

    // Assistant text collapses active thinking unless manually opened.
    app.apply_engine_event(&EngineEvent::TextDelta("Here is main.rs.".into()));
    assert!(matches!(
        &app.entries[1],
        TranscriptEntry::Thinking {
            expanded: false,
            streaming: false,
            ..
        }
    ));

    // Empty Enter toggles latest foldable entry.
    app.apply_engine_event(&EngineEvent::ToolStart {
        call_id: "call-1".into(),
        name: "read_file".into(),
        path: Some("src/main.rs".into()),
    });
    app.apply_engine_event(&EngineEvent::ToolEnd {
        call_id: "call-1".into(),
        name: "read_file".into(),
        ok: true,
        entry_id: 4,
        output: "fn main() {}".into(),
    });
    assert!(matches!(
        app.entries.last(),
        Some(TranscriptEntry::Tool {
            expanded: false,
            ok: true,
            ..
        })
    ));
    assert_eq!(app.handle_key(TuiKey::Enter), TuiAction::None);
    assert!(matches!(
        app.entries.last(),
        Some(TranscriptEntry::Tool { expanded: true, .. })
    ));

    // Ctrl+H / ToggleThinking hides thinking blocks in rendered ANSI frame.
    let frame_with = render_frame(&app, 100, 24);
    assert!(frame_with.contains("\x1b[?2026h"));
    assert!(frame_with.contains("selt"));
    assert!(frame_with.contains("claude-sonnet-5"));
    assert!(frame_with.contains("perm ask"));
    assert!(!frame_with.contains("Selt agent-core"));
    assert!(frame_with.contains("▸ thinking ("));

    app.handle_key(TuiKey::ToggleThinking);
    let frame_hidden = render_frame(&app, 100, 24);
    assert!(!frame_hidden.contains("▸ thinking ("));
    assert!(!frame_hidden.contains("▾ thinking ("));
    assert!(frame_hidden.contains("thinking (off)"));

    // ANSI key decoding covers arrows, 0x08 Backspace, Kitty Ctrl+Shift+H ToggleThinking, and bracketed paste.
    let decoded = parse_key_bytes(b"\x1b[A\t\x08\x1b[72;6u\x1b[200~hello\x1b[201~\r");
    assert_eq!(
        decoded,
        vec![
            TuiKey::Up,
            TuiKey::Tab,
            TuiKey::Backspace,
            TuiKey::ToggleThinking,
            TuiKey::Paste("hello".into()),
            TuiKey::Enter
        ]
    );
}

#[test]
fn tui_slash_commands_secret_login_and_permission_sidecar_picker() {
    let dir = TempDir::new("slash-login");
    let auth_store = AuthStore::new(dir.path().join("auth.json"));
    let bundle = SessionBundle::new(dir.path().join("sess"));
    let events_dir = dir.path().join("events");
    let sidecar = SidecarWriter::new(Some(events_dir.clone()), Some("term-1".into()), 3);

    let mut app = demo_app(dir.path().to_path_buf());

    // Slash menu filters & Tab completes `/ef` -> `/effort `.
    for ch in "/ef".chars() {
        app.handle_key(TuiKey::Char(ch));
    }
    assert_eq!(app.matching_slash()[0].name, "/effort");
    app.handle_key(TuiKey::Tab);
    assert_eq!(app.composer, "/effort ");

    app.composer.clear();
    assert_eq!(
        execute_slash_command(&mut app, "/effort max", &auth_store, &bundle, dir.path()),
        SlashOutcome::Handled
    );
    // Anthropic claude-sonnet-5 supports `max` explicitly.
    assert_eq!(app.effort, EffortLevel::Max);

    assert!(matches!(
        execute_slash_command(&mut app, "/plan", &auth_store, &bundle, dir.path()),
        SlashOutcome::StartSkillPrompt(ref p) if p.contains("Plan Board")
    ));
    assert!(app.plan_mode);
    assert!(app.single_turn_plan);

    assert_eq!(
        execute_slash_command(&mut app, "/doctor", &auth_store, &bundle, dir.path()),
        SlashOutcome::Handled
    );
    assert!(matches!(
        app.entries.last(),
        Some(TranscriptEntry::System { text, .. }) if text.contains("User AGENTS.md: loaded")
    ));

    // `/permissions` opens arrow-key choice overlay and Down+Enter switches Ask -> Dangerous.
    execute_slash_command(&mut app, "/permissions", &auth_store, &bundle, dir.path());
    assert!(app.choice.is_some());
    app.handle_key(TuiKey::Down);
    if let TuiAction::SelectChoice { kind, value } = app.handle_key(TuiKey::Enter) {
        apply_choice_selection(&mut app, kind, &value);
    }
    assert_eq!(app.permission_mode, AgentPermissionMode::Dangerous);

    // `/login openai key` enters masked secret mode (`********` display, never echoes key).
    execute_slash_command(
        &mut app,
        "/login openai key",
        &auth_store,
        &bundle,
        dir.path(),
    );
    for ch in "sk-secret-value".chars() {
        app.handle_key(TuiKey::Char(ch));
    }
    assert_eq!(app.composer_display(), "********");
    match app.handle_key(TuiKey::Enter) {
        TuiAction::SubmitSecret { provider, secret } => {
            assert_eq!(provider, ProviderId::OpenAi);
            save_api_key_credential(&auth_store, provider, &secret).unwrap();
        }
        other => panic!("expected SubmitSecret, got {other:?}"),
    }
    let resolved = auth_store
        .resolve_credential(ProviderId::OpenAi, |_| None)
        .unwrap();
    assert_eq!(resolved.token, "sk-secret-value");
    assert_eq!(resolved.source, CredentialSource::ApiKey);
    let frame = render_frame(&app, 100, 24);
    assert!(!frame.contains("sk-secret-value"));

    // `/clear` archives non-empty session bundle cleanly.
    bundle
        .append_record(&StoredSessionRecord::Message {
            storage_seq: 1,
            message: ReplayMessage {
                role: MessageRole::User,
                content: ReplayContent::Text("hi".into()),
                sseq: 1,
                tokens: None,
            },
        })
        .unwrap();
    assert_eq!(
        execute_slash_command(&mut app, "/clear", &auth_store, &bundle, dir.path()),
        SlashOutcome::ClearSession
    );
    assert!(!bundle.current_dir().exists());

    // Inline bash approval picker emits intervention_requested then intervention_resolved.
    emit_bash_intervention(&sidecar, "req-42", "rm -rf build");
    app.choice = Some(ChoiceOverlay {
        kind: ChoiceKind::BashApproval {
            request_id: "req-42".into(),
            command: "rm -rf build".into(),
        },
        prompt: "Approve bash?".into(),
        items: vec![
            ChoiceItem {
                label: "Approve once".into(),
                value: "approve".into(),
                description: "".into(),
            },
            ChoiceItem {
                label: "Deny".into(),
                value: "deny".into(),
                description: "".into(),
            },
        ],
        selected: 0,
    });
    if let TuiAction::SelectChoice { kind, value } = app.handle_key(TuiKey::Enter) {
        let eff = apply_choice_selection(&mut app, kind, &value);
        assert!(eff.is_some());
        sidecar.emit_intervention_resolved("req-42");
    }
    let sidecar_log = fs::read_to_string(events_dir.join("term-1.jsonl")).unwrap();
    assert!(sidecar_log.contains("intervention_requested"));
    assert!(sidecar_log.contains("intervention_resolved"));

    // Narrow split pane (58 cols x 44 rows) fills full vertical height with zero wrapping.
    let narrow_frame = render_frame(&app, 58, 44);
    assert_eq!(narrow_frame.matches("\r\n").count(), 43);
}

#[test]
fn tui_slash_command_parity_covers_new_resume_plan_skills_logout_mcp_and_bang() {
    let dir = TempDir::new("slash-parity");
    let auth_store = AuthStore::new(dir.path().join("auth.json"));
    save_api_key_credential(&auth_store, ProviderId::OpenAi, "sk-openai").unwrap();
    fs::write(
        dir.path().join(".mcp.json"),
        r#"{"mcpServers":{"filesystem":{},"github":{}}}"#,
    )
    .unwrap();
    let skill_path = dir.path().join("SKILL.md");
    fs::write(&skill_path, "# Demo\n").unwrap();

    let bundle = SessionBundle::new(dir.path().join("sess"));
    let mut app = demo_app(dir.path().to_path_buf());
    app.skills.push(SkillIndexSkill {
        name: "review-diff".into(),
        description: "Review git diff".into(),
        abs_path: skill_path.clone(),
        root_dir: dir.path().to_path_buf(),
        rel_path: "SKILL.md".into(),
        paths: Vec::new(),
    });

    // `/plan <request>` enables plan_mode and returns Plan Board prompt.
    match execute_slash_command(
        &mut app,
        "/plan refactor auth",
        &auth_store,
        &bundle,
        dir.path(),
    ) {
        SlashOutcome::StartSkillPrompt(p) => {
            assert!(p.contains("Write a Plan Board list"));
            assert!(p.contains("refactor auth"));
        }
        other => panic!("expected StartSkillPrompt, got {other:?}"),
    }
    assert!(app.plan_mode);

    // `/skills <name> <req>` and direct `/<name> <req>` both resolve cleanly.
    match execute_slash_command(
        &mut app,
        "/skills review-diff check errors",
        &auth_store,
        &bundle,
        dir.path(),
    ) {
        SlashOutcome::StartSkillPrompt(p) => {
            assert!(p.contains("review-diff"));
            assert!(p.contains("check errors"));
        }
        other => panic!("expected StartSkillPrompt, got {other:?}"),
    }
    match execute_slash_command(
        &mut app,
        "/review-diff quick pass",
        &auth_store,
        &bundle,
        dir.path(),
    ) {
        SlashOutcome::StartSkillPrompt(p) => {
            assert!(p.contains("review-diff"));
            assert!(p.contains("quick pass"));
        }
        other => panic!("expected StartSkillPrompt, got {other:?}"),
    }

    // `/resume` and `/permissions reset` and `/new`.
    assert_eq!(
        execute_slash_command(&mut app, "/resume", &auth_store, &bundle, dir.path()),
        SlashOutcome::ResumeSession
    );
    assert_eq!(
        execute_slash_command(
            &mut app,
            "/permissions reset",
            &auth_store,
            &bundle,
            dir.path()
        ),
        SlashOutcome::ResetPermissions
    );
    assert_eq!(
        execute_slash_command(&mut app, "/new", &auth_store, &bundle, dir.path()),
        SlashOutcome::ClearSession
    );

    // `/models` returns ListModels and filters live catalogs; `/mcp` lists configured servers.
    assert_eq!(
        execute_slash_command(
            &mut app,
            "/models refresh anthropic",
            &auth_store,
            &bundle,
            dir.path(),
        ),
        SlashOutcome::ListModels {
            refresh: true,
            query: "anthropic".into(),
        }
    );
    apply_list_models(
        &mut app,
        "anthropic",
        BTreeMap::from([(
            ProviderId::Anthropic,
            vec![ModelInfo {
                id: "claude-sonnet-5-5".into(),
                name: Some("Claude Sonnet 5.5".into()),
                context: Some(1_000_000),
                context_ceiling: None,
                output_limit: None,
                supported_endpoints: Vec::new(),
                reasoning_levels: vec!["low".into(), "high".into()],
                aliases: Vec::new(),
                supported_parameters: vec!["tools".into()],
                reasoning_supported: None,
            }],
        )]),
        Vec::new(),
    );
    let last_sys = match app.entries.last() {
        Some(TranscriptEntry::System { text, .. }) => text.as_str(),
        _ => "",
    };
    assert!(last_sys.contains("anthropic") && last_sys.contains("claude-sonnet-5-5"));

    execute_slash_command(&mut app, "/mcp", &auth_store, &bundle, dir.path());
    assert!(matches!(
        app.entries.last(),
        Some(TranscriptEntry::System { text, .. }) if text.contains("filesystem") && text.contains("github")
    ));

    // `/logout` without args opens ChoiceKind::LogoutProvider listing stored OpenAI credential.
    execute_slash_command(&mut app, "/logout", &auth_store, &bundle, dir.path());
    let choice = app.choice.as_ref().expect("logout picker");
    assert_eq!(choice.kind, ChoiceKind::LogoutProvider);
    assert_eq!(choice.items.len(), 1);
    assert_eq!(choice.items[0].value, "openai");
    app.choice = None;

    // `!<cmd>` routes to `TuiAction::RunBang`.
    assert_eq!(parse_bang_command("!echo hi"), Some("echo hi"));
    for ch in "!ls -la".chars() {
        app.handle_key(TuiKey::Char(ch));
    }
    assert_eq!(
        app.handle_key(TuiKey::Enter),
        TuiAction::RunBang("ls -la".into())
    );
}

#[test]
fn tui_model_and_models_live_catalog_parity() {
    let dir = TempDir::new("model-parity");
    let auth_store = AuthStore::new(dir.path().join("auth.json"));
    save_api_key_credential(&auth_store, ProviderId::Anthropic, "sk-ant").unwrap();
    save_api_key_credential(&auth_store, ProviderId::OpenAi, "sk-oai").unwrap();
    let bundle = SessionBundle::new(dir.path().join("sess"));
    let mut app = demo_app(dir.path().to_path_buf());
    app.model = "claude-sonnet-5-5".into();

    // Empty catalog reports login hint; unmatched query reports no-match message.
    apply_list_models(&mut app, "", BTreeMap::new(), Vec::new());
    assert!(matches!(
        app.entries.last(),
        Some(TranscriptEntry::System { text, .. }) if text == "(no model list — run /login)"
    ));

    // Bare `/model` prints `model <provider>/<model>`.
    assert_eq!(
        execute_slash_command(&mut app, "/model", &auth_store, &bundle, dir.path()),
        SlashOutcome::Handled
    );
    assert!(matches!(
        app.entries.last(),
        Some(TranscriptEntry::System { text, .. }) if text == "model anthropic/claude-sonnet-5-5"
    ));

    // `/models` formats loaded catalogs with `*` marker on active route, hiding toolless from picker.
    let fetched = BTreeMap::from([
        (
            ProviderId::Anthropic,
            vec![ModelInfo {
                id: "claude-sonnet-5-5".into(),
                name: Some("Claude Sonnet 5.5".into()),
                context: Some(1_000_000),
                context_ceiling: None,
                output_limit: None,
                supported_endpoints: Vec::new(),
                reasoning_levels: vec!["low".into(), "high".into(), "max".into()],
                aliases: Vec::new(),
                supported_parameters: Vec::new(),
                reasoning_supported: None,
            }],
        ),
        (
            ProviderId::OpenAi,
            vec![
                ModelInfo {
                    id: "gpt-6.2-sol".into(),
                    name: Some("GPT-6.2 Sol".into()),
                    context: Some(1_050_000),
                    context_ceiling: None,
                    output_limit: None,
                    supported_endpoints: Vec::new(),
                    reasoning_levels: vec!["low".into(), "medium".into(), "high".into()],
                    aliases: Vec::new(),
                    supported_parameters: vec!["tools".into()],
                    reasoning_supported: None,
                },
                ModelInfo {
                    id: "gpt-no-tools".into(),
                    name: Some("Toolless".into()),
                    context: Some(128_000),
                    context_ceiling: None,
                    output_limit: None,
                    supported_endpoints: Vec::new(),
                    reasoning_levels: Vec::new(),
                    aliases: Vec::new(),
                    supported_parameters: vec!["temperature".into()],
                    reasoning_supported: None,
                },
            ],
        ),
    ]);
    apply_list_models(&mut app, "", fetched, Vec::new());
    let listed = match app.entries.last() {
        Some(TranscriptEntry::System { text, .. }) => text.clone(),
        other => panic!("expected system text, got {other:?}"),
    };
    assert!(listed.contains("* anthropic  claude-sonnet-5-5  Claude Sonnet 5.5"));
    assert!(listed.contains("  openai     gpt-6.2-sol  GPT-6.2 Sol"));
    assert!(!listed.contains("gpt-no-tools"));

    // Unmatched query prints `(no models match "...")`.
    apply_list_models(&mut app, "nonexistent-xyz", BTreeMap::new(), Vec::new());
    assert!(matches!(
        app.entries.last(),
        Some(TranscriptEntry::System { text, .. }) if text == "(no models match \"nonexistent-xyz\")"
    ));

    // Ctrl+P opens `/model ` picker; filtering `"sol"` ranks exact substring `openai/gpt-6.2-sol` first.
    assert_eq!(app.handle_key(TuiKey::ModelPicker), TuiAction::None);
    assert_eq!(app.composer, "/model ");
    for ch in "sol".chars() {
        app.handle_key(TuiKey::Char(ch));
    }
    assert_eq!(app.matching_slash()[0].name, "openai/gpt-6.2-sol");
    assert_eq!(
        app.handle_key(TuiKey::Enter),
        TuiAction::RunSlash("/model openai/gpt-6.2-sol".into())
    );

    // Bare `/models` opens navigable model rows; Down + Enter selects the next model.
    app.composer.clear();
    app.cursor_chars = 0;
    for ch in "/models".chars() {
        app.handle_key(TuiKey::Char(ch));
    }
    let bare_rows = app.matching_slash();
    assert_eq!(bare_rows.len(), 2);
    assert_eq!(bare_rows[0].name, "anthropic/claude-sonnet-5-5");
    assert!(bare_rows[0].description.contains("(active)"));
    assert_eq!(app.slash_index, 0);
    app.handle_key(TuiKey::Down);
    assert_eq!(app.slash_index, 1);
    assert_eq!(
        app.handle_key(TuiKey::Enter),
        TuiAction::RunSlash("/model openai/gpt-6.2-sol".into())
    );
    assert!(app.composer.is_empty());

    // Typing `/mod` shows `/model` and `/models` commands; selecting `/models` + Enter opens picker.
    for ch in "/mod".chars() {
        app.handle_key(TuiKey::Char(ch));
    }
    let cmd_rows = app.matching_slash();
    let models_idx = cmd_rows
        .iter()
        .position(|r| r.name == "/models")
        .expect("/models command should match /mod");
    app.slash_index = models_idx;
    assert_eq!(app.handle_key(TuiKey::Enter), TuiAction::None);
    assert_eq!(app.composer, "/models ");
    assert!(!app.matching_slash().is_empty());

    // Filtering via `/models sol` narrows to `openai/gpt-6.2-sol`.
    for ch in "sol".chars() {
        app.handle_key(TuiKey::Char(ch));
    }
    assert_eq!(app.matching_slash()[0].name, "openai/gpt-6.2-sol");

    // Esc suppresses picker until composer is edited.
    assert_eq!(app.handle_key(TuiKey::Esc), TuiAction::None);
    assert!(app.matching_slash().is_empty());
    app.handle_key(TuiKey::Backspace);
    assert!(!app.matching_slash().is_empty());

    // `/models refresh` bypasses picker and submits directly on Enter.
    app.composer.clear();
    app.cursor_chars = 0;
    for ch in "/models refresh".chars() {
        app.handle_key(TuiKey::Char(ch));
    }
    assert!(app.matching_slash().is_empty());
    assert_eq!(
        app.handle_key(TuiKey::Enter),
        TuiAction::RunSlash("/models refresh".into())
    );

    // Switching updates provider, model, context_window, and clamps `Max` -> `High` per catalog.
    app.effort = EffortLevel::Max;
    assert_eq!(
        execute_slash_command(
            &mut app,
            "/model openai/gpt-6.2-sol",
            &auth_store,
            &bundle,
            dir.path(),
        ),
        SlashOutcome::SwitchModel("openai/gpt-6.2-sol".into())
    );
    apply_model_switch(
        &mut app,
        "openai/gpt-6.2-sol",
        &auth_store,
        &|_| None,
        |_| Ok(Vec::new()),
    );
    assert_eq!(app.provider, Some(ProviderId::OpenAi));
    assert_eq!(app.model, "gpt-6.2-sol");
    assert_eq!(app.context_window, 1_050_000);
    assert_eq!(app.effort, EffortLevel::High);

    // Switching to an unauthenticated provider fails without mutating active route.
    apply_model_switch(&mut app, "xai/grok-4.7", &auth_store, &|_| None, |_| {
        Ok(Vec::new())
    });
    assert_eq!(app.provider, Some(ProviderId::OpenAi));
    assert_eq!(app.model, "gpt-6.2-sol");
    assert!(matches!(
        app.entries.last(),
        Some(TranscriptEntry::System { text, is_error: true }) if text.contains("no credentials configured for xai")
    ));

    // Switching to a toolless model emits warning.
    apply_model_switch(
        &mut app,
        "openai/gpt-no-tools",
        &auth_store,
        &|_| None,
        |_| Ok(Vec::new()),
    );
    assert!(matches!(
        app.entries.last(),
        Some(TranscriptEntry::System { text, is_error: true }) if text.contains("does not advertise tool support")
    ));

    // `/logout openai` clears its cached catalog.
    execute_slash_command(&mut app, "/logout openai", &auth_store, &bundle, dir.path());
    assert!(!app.catalogs.contains_key(&ProviderId::OpenAi));
}

#[test]
fn tui_full_command_parity_oauth_effort_resume_compact_queue_and_permissions() {
    let dir = TempDir::new("full-cmd-parity");
    let auth_path = dir.path().join("auth.json");
    let auth_store = AuthStore::new(&auth_path);
    save_api_key_credential(&auth_store, ProviderId::OpenAi, "sk-oai").unwrap();
    let bundle = SessionBundle::new(dir.path().join("sess"));
    let mut app = demo_app(dir.path().to_path_buf());
    app.skills.push(SkillIndexSkill {
        name: "audit-repo".into(),
        description: "Inspect architecture".into(),
        abs_path: dir.path().join("SKILL.md"),
        root_dir: dir.path().to_path_buf(),
        rel_path: "SKILL.md".into(),
        paths: Vec::new(),
    });

    // `/login openai oauth` resolves to OpenAiCodex Browser flow; `/login anthropic oauth` fails.
    assert_eq!(
        parse_auth_command("/login openai oauth"),
        Ok(ParsedAuthCmd::Login {
            provider: ProviderId::OpenAiCodex,
            mode: LoginMode::Browser,
        })
    );
    assert_eq!(
        execute_slash_command(
            &mut app,
            "/login openai oauth",
            &auth_store,
            &bundle,
            dir.path(),
        ),
        SlashOutcome::StartOauthLogin {
            provider: ProviderId::OpenAiCodex,
            mode: LoginMode::Browser,
        }
    );
    execute_slash_command(
        &mut app,
        "/login anthropic oauth",
        &auth_store,
        &bundle,
        dir.path(),
    );
    assert!(matches!(
        app.entries.last(),
        Some(TranscriptEntry::System { text, is_error: true }) if text.contains("anthropic subscription login")
    ));

    // Corrupt auth file can be recovered via run_logout.
    let bad_store = AuthStore::new(dir.path().join("bad-auth.json"));
    fs::write(bad_store.path(), "{corrupt").unwrap();
    assert!(
        run_logout(&bad_store, ProviderId::OpenAi)
            .unwrap()
            .contains("discarded unreadable")
    );

    // Interactive pickers for `/effort `, `/permissions `, `/skills `, `/login `.
    app.composer = "/effort ".into();
    assert!(
        app.matching_slash()
            .iter()
            .any(|i| i.submit == "/effort high")
    );
    app.composer = "/permissions ".into();
    assert_eq!(app.matching_slash().len(), 4);
    app.composer = "/skills aud".into();
    assert_eq!(app.matching_slash()[0].submit, "/skills audit-repo");
    app.composer = "/login codex".into();
    assert!(
        app.matching_slash()
            .iter()
            .any(|i| i.submit == "/login openai oauth")
    );
    app.composer.clear();

    // `/permissions` displays `.selt/permissions.json` rules; `/permissions reset` removes the file.
    fs::create_dir_all(dir.path().join(".selt")).unwrap();
    let perm_file = dir.path().join(".selt/permissions.json");
    fs::write(
        &perm_file,
        r#"{"bashAllow":["cargo check"],"mcpAllow":[],"previewOrigins":[]}"#,
    )
    .unwrap();
    execute_slash_command(&mut app, "/permissions", &auth_store, &bundle, dir.path());
    app.choice = None;
    assert!(app.entries.iter().any(|e| matches!(
        e,
        TranscriptEntry::System { text, .. } if text.contains("cargo check")
    )));
    execute_slash_command(
        &mut app,
        "/permissions reset",
        &auth_store,
        &bundle,
        dir.path(),
    );
    assert!(!perm_file.exists());

    // `/effort` reads live catalog reasoning_levels + clamps cleanly.
    app.catalogs.insert(
        ProviderId::Anthropic,
        vec![ModelInfo {
            id: "claude-sonnet-5-5".into(),
            name: None,
            context: Some(1_000_000),
            context_ceiling: None,
            output_limit: None,
            supported_endpoints: Vec::new(),
            reasoning_levels: vec!["low".into(), "medium".into()],
            aliases: Vec::new(),
            supported_parameters: Vec::new(),
            reasoning_supported: None,
        }],
    );
    app.model = "claude-sonnet-5-5".into();
    execute_slash_command(&mut app, "/effort high", &auth_store, &bundle, dir.path());
    assert_eq!(app.effort, EffortLevel::Medium);
    assert!(matches!(
        app.entries.last(),
        Some(TranscriptEntry::System { text, .. }) if text == "(effort medium; high is unavailable)"
    ));

    // Seed SessionBundle -> `/resume` restores messages, route, effort, and token estimate; `/compact` writes revisions.
    let big_tool_out = "x".repeat(4000);
    bundle
        .append_record(&StoredSessionRecord::Settings {
            storage_seq: 1,
            effort: "low".into(),
            model: Some("openai/gpt-6.2-sol".into()),
        })
        .unwrap();
    for i in 0..4u64 {
        let base = 2 + i * 2;
        bundle
            .append_record(&StoredSessionRecord::Message {
                storage_seq: base,
                message: ReplayMessage {
                    role: MessageRole::User,
                    content: ReplayContent::Text(format!("turn {i}")),
                    sseq: base,
                    tokens: None,
                },
            })
            .unwrap();
        bundle
            .append_record(&StoredSessionRecord::Message {
                storage_seq: base + 1,
                message: ReplayMessage {
                    role: MessageRole::Assistant,
                    content: ReplayContent::Blocks(vec![serde_json::json!({
                        "type": "tool_result",
                        "tool_use_id": format!("t{i}"),
                        "content": big_tool_out,
                    })]),
                    sseq: base + 1,
                    tokens: None,
                },
            })
            .unwrap();
    }
    let mut fresh = demo_app(dir.path().to_path_buf());
    apply_resume_session(&mut fresh, &bundle, 10);
    assert_eq!(fresh.provider, Some(ProviderId::OpenAi));
    assert_eq!(fresh.model, "gpt-6.2-sol");
    assert_eq!(fresh.effort, EffortLevel::Low);
    assert!(fresh.estimated_context_tokens > 0);
    assert!(
        fresh
            .entries
            .iter()
            .any(|e| matches!(e, TranscriptEntry::User { text } if text == "turn 0"))
    );

    run_compact_session(&mut fresh, &bundle);
    assert!(matches!(
        fresh.entries.last(),
        Some(TranscriptEntry::System { text, .. }) if text.starts_with("(compacted")
    ));

    // `persist_bang_to_session` appends `<local-shell-command>` context into the bundle.
    persist_bang_to_session(&bundle, "pwd", "/tmp\n").unwrap();
    let after_bang = bundle.replay(None).unwrap();
    assert!(after_bang.messages.iter().any(|m| matches!(
        &m.content,
        ReplayContent::Text(t) if t.contains("<local-shell-command>\npwd\n</local-shell-command>")
    )));

    // Prompt queue + `/clear` metric reset + `/doctor` format.
    assert_eq!(fresh.enqueue_prompt("follow up 1".into()), Ok(1));
    assert_eq!(fresh.enqueue_prompt("follow up 2".into()), Ok(2));
    assert!(render_frame(&fresh, 100, 24).contains("queued 2"));
    assert_eq!(fresh.dequeue_prompt().as_deref(), Some("follow up 1"));
    fresh.estimated_context_tokens = 12_345;
    fresh.last_call_cost_usd = Some(0.42);
    execute_slash_command(&mut fresh, "/clear", &auth_store, &bundle, dir.path());
    assert_eq!(fresh.estimated_context_tokens, 0);
    assert_eq!(fresh.last_call_cost_usd, None);
    execute_slash_command(&mut fresh, "/doctor", &auth_store, &bundle, dir.path());
    assert!(matches!(
        fresh.entries.last(),
        Some(TranscriptEntry::System { text, .. }) if text.contains("Doctor (") && text.contains("MCP connection failures:")
    ));

    // Full `/mcp` subcommands + picker work isolated inside dir.path()/mcp.json.
    fresh.composer = "/mcp ".into();
    assert!(
        fresh
            .matching_slash()
            .iter()
            .any(|i| i.submit == "/mcp add railway")
    );
    fresh.composer.clear();
    execute_slash_command(&mut fresh, "/mcp presets", &auth_store, &bundle, dir.path());
    assert!(matches!(
        fresh.entries.last(),
        Some(TranscriptEntry::System { text, .. }) if text.contains("Built-in MCP presets") && text.contains("vercel")
    ));
    assert_eq!(
        execute_slash_command(
            &mut fresh,
            "/mcp add vercel",
            &auth_store,
            &bundle,
            dir.path()
        ),
        SlashOutcome::McpReconnect
    );
    assert_eq!(
        execute_slash_command(
            &mut fresh,
            "/mcp disable vercel",
            &auth_store,
            &bundle,
            dir.path()
        ),
        SlashOutcome::McpReconnect
    );
    execute_slash_command(&mut fresh, "/mcp", &auth_store, &bundle, dir.path());
    assert!(matches!(
        fresh.entries.last(),
        Some(TranscriptEntry::System { text, .. }) if text.contains("vercel") && text.contains("disabled")
    ));
    assert_eq!(
        execute_slash_command(
            &mut fresh,
            "/mcp auth vercel",
            &auth_store,
            &bundle,
            dir.path()
        ),
        SlashOutcome::McpAuth {
            name: "vercel".into(),
            url: "https://mcp.vercel.com".into()
        }
    );
    execute_slash_command(
        &mut fresh,
        "/mcp logout vercel",
        &auth_store,
        &bundle,
        dir.path(),
    );
    assert!(matches!(
        fresh.entries.last(),
        Some(TranscriptEntry::System { text, .. }) if text.contains("No stored OAuth token for 'vercel'")
    ));
    assert_eq!(
        execute_slash_command(
            &mut fresh,
            "/mcp remove vercel",
            &auth_store,
            &bundle,
            dir.path()
        ),
        SlashOutcome::McpReconnect
    );
}

#[test]
fn default_model_picks_live_catalog_and_sidecar_emits_agent_settings() {
    use selt_agent::catalog::{ModelInfo, pick_latest_or_preferred_model};
    use selt_agent::providers::{ProviderId, provider_definition};
    use selt_agent::sidecar::SidecarWriter;

    assert_eq!(
        provider_definition(ProviderId::OpenAi).default_models.main,
        "gpt-6.3-astra"
    );
    assert_eq!(
        provider_definition(ProviderId::OpenAiCodex)
            .default_models
            .main,
        "gpt-6.3-astra"
    );

    let live = vec![
        ModelInfo {
            id: "gpt-6.4-nova".into(),
            name: Some("GPT-6.4 Nova".into()),
            context: Some(400_000),
            context_ceiling: None,
            output_limit: None,
            supported_endpoints: Vec::new(),
            reasoning_levels: Vec::new(),
            aliases: Vec::new(),
            supported_parameters: vec!["tools".into()],
            reasoning_supported: Some(true),
        },
        ModelInfo {
            id: "gpt-6.2-sol".into(),
            name: None,
            context: Some(400_000),
            context_ceiling: None,
            output_limit: None,
            supported_endpoints: Vec::new(),
            reasoning_levels: Vec::new(),
            aliases: Vec::new(),
            supported_parameters: vec!["tools".into()],
            reasoning_supported: Some(true),
        },
    ];
    // Preferred absent from live catalog falls back to first tool-capable live model.
    assert_eq!(
        pick_latest_or_preferred_model(&live, "gpt-6.3-astra").as_deref(),
        Some("gpt-6.4-nova")
    );
    // Exact preferred match is honored.
    assert_eq!(
        pick_latest_or_preferred_model(&live, "gpt-6.2-sol").as_deref(),
        Some("gpt-6.2-sol")
    );

    let dir = TempDir::new("sidecar-settings");
    let writer = SidecarWriter::new(Some(dir.path().to_path_buf()), Some("term-1".into()), 1);
    writer.emit_agent_settings(Some("openai-codex/gpt-6.3-astra"), Some("high"), None, None);
    let raw = fs::read_to_string(dir.path().join("term-1.jsonl")).unwrap();
    assert!(raw.contains("\"type\":\"agent_settings\""));
    assert!(raw.contains("\"model\":\"openai-codex/gpt-6.3-astra\""));
    assert!(raw.contains("\"thinkingLevel\":\"high\""));
}

#[test]
fn tui_transcript_selection_survives_scroll_and_copy_command_works() {
    use selt_agent::tui::term::KeyDecoder;

    let dir = TempDir::new("tui-select-copy");
    let auth_store = AuthStore::new(dir.path().join("auth.json"));
    let bundle = SessionBundle::new(dir.path().join("sess"));
    let mut app = demo_app(dir.path().to_path_buf());

    app.push_user("Generate a long numbered list");
    let mut long_reply = String::new();
    for i in 1..=50 {
        long_reply.push_str(&format!("ITEM_{i:02}_PAYLOAD\n"));
    }
    app.entries.push(TranscriptEntry::Assistant {
        text: long_reply.trim_end().to_string(),
    });

    // Render at 80x18 so the 50-line reply spans multiple screens.
    let _frame0 = render_frame(&app, 80, 18);
    let vp0 = app.transcript_viewport.get();
    assert!(vp0.total > vp0.height, "expected multi-screen transcript");

    // Verify KeyDecoder parses host selection & copy CSI sequences.
    let mut dec = KeyDecoder::default();
    let decoded = dec.push_bytes(
        b"\x1b[?9003;2;0;1h\x1b[<64;1;1M\x1b[?9004;0;15h\x1b[?9006h\x1b[?9007h\x1b[?9005h",
    );
    assert_eq!(
        decoded,
        vec![
            TuiKey::HostSelectStart {
                row: 2,
                col: 0,
                clicks: 1
            },
            TuiKey::ScrollUp(3),
            TuiKey::HostSelectUpdate { row: 0, col: 15 },
            TuiKey::HostCopySelection,
            TuiKey::HostSelectAll,
            TuiKey::HostSelectClear,
        ]
    );

    // Start selection near the bottom, scroll up 25 lines, and extend selection to top row.
    let start_row = vp0.height.saturating_sub(2);
    app.handle_key(TuiKey::HostSelectStart {
        row: start_row,
        col: 20,
        clicks: 1,
    });
    for _ in 0..8 {
        app.handle_key(TuiKey::ScrollUp(3));
        app.handle_key(TuiKey::HostSelectUpdate { row: 0, col: 0 });
    }
    let frame_sel = render_frame(&app, 80, 18);
    assert!(
        frame_sel.contains("\x1b[7m"),
        "expected reverse-video highlight on selected transcript lines"
    );

    // Copy produces all lines spanning across the scrolled range (far more than one viewport!).
    let action = app.handle_key(TuiKey::HostCopySelection);
    let copied = match action {
        TuiAction::CopyClipboard(text) => text,
        other => panic!("expected CopyClipboard, got {other:?}"),
    };
    assert!(
        copied.lines().count() > vp0.height,
        "selection must span multiple screens after scrolling, got {} lines",
        copied.lines().count()
    );
    assert!(copied.contains("ITEM_49_PAYLOAD") || copied.contains("ITEM_50_PAYLOAD"));

    // Typing `/copy` preserves active selection, while toggling thinking clears it so line indices
    // cannot go stale.
    for ch in "/copy".chars() {
        app.handle_key(TuiKey::Char(ch));
    }
    assert!(
        app.transcript_selection.is_some(),
        "typing /copy must keep active transcript selection"
    );
    app.composer.clear();
    app.cursor_chars = 0;

    // `/copy` with active selection copies selection; `/copy last` copies full last assistant reply;
    // `/copy all` includes user prompt and assistant reply.
    match execute_slash_command(&mut app, "/copy", &auth_store, &bundle, dir.path()) {
        SlashOutcome::CopyClipboard(t) => assert_eq!(t, copied),
        other => panic!("expected CopyClipboard for /copy with selection, got {other:?}"),
    }

    // Toggling thinking clears transcript selection so absolute indices never go stale.
    app.handle_key(TuiKey::HostSetThinking(false));
    assert!(app.transcript_selection.is_none());

    // Clicking & dragging horizontally inside the composer area must not create a phantom selection.
    let composer_row = vp0.height + 1;
    app.handle_key(TuiKey::HostSelectStart {
        row: composer_row,
        col: 2,
        clicks: 1,
    });
    app.handle_key(TuiKey::HostSelectUpdate {
        row: composer_row,
        col: 12,
    });
    assert!(app.transcript_selection.is_none());

    app.handle_key(TuiKey::HostSelectClear);
    match execute_slash_command(&mut app, "/copy", &auth_store, &bundle, dir.path()) {
        SlashOutcome::CopyClipboard(t) => {
            assert!(t.contains("ITEM_01_PAYLOAD"));
            assert!(t.contains("ITEM_50_PAYLOAD"));
        }
        other => panic!("expected CopyClipboard for /copy without selection, got {other:?}"),
    }
    match execute_slash_command(&mut app, "/copy all", &auth_store, &bundle, dir.path()) {
        SlashOutcome::CopyClipboard(t) => {
            assert!(t.contains("> Generate a long numbered list"));
            assert!(t.contains("ITEM_50_PAYLOAD"));
        }
        other => panic!("expected CopyClipboard for /copy all, got {other:?}"),
    }
}

#[test]
fn tui_row_diffing_status_bar_metrics_and_markdown_word_wrap_work() {
    use selt_agent::tui::text::render_markdown_lines;

    let dir = TempDir::new("diff-md-status");
    let mut app = demo_app(dir.path().to_path_buf());
    app.estimated_context_tokens = 250_000;
    app.context_window = 1_000_000;
    for i in 1..=30 {
        app.entries.push(TranscriptEntry::Assistant {
            text: format!("Line {i:02} with **bold wrapped phrase** across boundary"),
        });
    }

    let mut diff = ScreenDiffState::default();
    let full = render_frame_diff(&app, 80, 18, &mut diff);
    assert!(full.contains("ctx 25%"));
    assert_eq!(full.matches("\r\n").count(), 17);

    // Identical state emits 0 bytes on diff render.
    let noop = render_frame_diff(&app, 80, 18, &mut diff);
    assert!(
        noop.is_empty(),
        "expected empty diff, got {} bytes",
        noop.len()
    );

    // Typing a single character only repaints the changed composer row, not all 18 rows.
    app.handle_key(TuiKey::Char('a'));
    let partial = render_frame_diff(&app, 80, 18, &mut diff);
    assert!(!partial.is_empty());
    assert!(!partial.contains("\r\n"));
    assert!(partial.len() < full.len() / 2);

    // Scrolling up surfaces scroll indicator `↑` in status bar.
    app.handle_key(TuiKey::ScrollUp(5));
    let scrolled = render_frame(&app, 80, 18);
    assert!(scrolled.contains("↑5"), "expected ↑5 in status bar");

    // Inline markdown parsed before word-wrapping keeps bold intact without literal `**`.
    let md_lines = render_markdown_lines("Check **very important bold phrase** here", 20);
    assert!(md_lines.len() >= 2);
    for l in &md_lines {
        assert!(!l.contains("**"), "raw ** leaked into wrapped line: {l:?}");
    }

    // Markdown file links (including inside tables and wrapped across lines) become OSC 8 file links.
    let table_md = "| [Plan de la Fase 1](docs/seo/01-base-tecnica.md) | Avance |\n\
                    | [`README.md`](docs/seo/README.md#fase-1) | `src/main.rs:42` |\n\
                    | [mail](mailto:hi@example.com) | [anchor](#top) |";
    let rendered = render_markdown_lines(table_md, 24);
    let joined = rendered.join("\n");
    assert!(
        joined.contains("file://selt.local/?target=docs%2Fseo%2F01-base-tecnica.md"),
        "expected OSC 8 file link for relative markdown link: {joined:?}"
    );
    assert!(
        !joined.contains("[Plan de la Fase 1]("),
        "raw markdown link syntax should not leak: {joined:?}"
    );
    assert!(
        joined.contains("file://selt.local/?target=docs%2Fseo%2FREADME.md%23fase-1"),
        "expected OSC 8 file link with heading fragment: {joined:?}"
    );
    assert!(
        joined.contains("file://selt.local/?target=src%2Fmain.rs%3A42"),
        "expected OSC 8 file link for inline-code file path: {joined:?}"
    );
    assert!(
        !joined.contains("mailto%3A"),
        "non-file schemes must not become selt file links: {joined:?}"
    );
    assert!(
        !joined.contains("target=%23top"),
        "pure heading anchors must not become selt file links: {joined:?}"
    );

    // Bold spanning wrapped lines and links nested inside `**...**` render cleanly without raw `**` or `[...](...)`.
    let nested_md = "**Con esos datos podremos tomar decisiones basadas en las búsquedas reales de Xalli**, y entra en **[Google Search Console — Xalli](https://search.google.com/search-console?resource_id=sc-domain%3Axalli.app)** o **[Plan](docs/seo/01-base-tecnica.md)**.";
    let nested_lines = render_markdown_lines(nested_md, 60);
    let nested_joined = nested_lines.join("\n");
    assert!(nested_lines.len() >= 3);
    assert!(
        !nested_joined.contains("**"),
        "raw ** leaked into wrapped bold: {nested_joined:?}"
    );
    assert!(
        !nested_joined.contains("](https://") && !nested_joined.contains("](docs/"),
        "raw markdown link leaked inside bold: {nested_joined:?}"
    );
    assert!(
        nested_joined
            .contains("https://search.google.com/search-console?resource_id=sc-domain%3Axalli.app"),
        "expected OSC 8 web link inside bold: {nested_joined:?}"
    );
    assert!(
        nested_joined.contains("file://selt.local/?target=docs%2Fseo%2F01-base-tecnica.md"),
        "expected OSC 8 file link inside bold: {nested_joined:?}"
    );
}

#[test]
fn file_picker_quotes_special_paths_and_preserves_mid_line_cursor() {
    let dir = TempDir::new("at-picker");
    fs::create_dir_all(dir.path().join("docs")).unwrap();
    fs::write(dir.path().join("docs/Informe anual.csv"), "a,b\n1,2\n").unwrap();
    fs::write(dir.path().join("docs/foo@bar.txt"), "at\n").unwrap();

    let mut app = demo_app(dir.path().to_path_buf());
    app.composer = "revisa @Inf porfa".to_string();
    app.cursor_chars = "revisa @Inf".chars().count();

    // Accepting mid-line @file completion avoids double spaces and lands cursor right before `porfa`.
    let action = app.handle_key(TuiKey::Tab);
    assert_eq!(action, TuiAction::None);
    assert_eq!(app.composer, "revisa @'docs/Informe anual.csv' porfa");
    assert_eq!(
        app.cursor_chars,
        "revisa @'docs/Informe anual.csv' ".chars().count()
    );

    // Filenames containing `@` are also quoted and parenthesized `(@...` triggers the picker.
    app.composer = "(@foo)".to_string();
    app.cursor_chars = "(@foo".chars().count();
    let action2 = app.handle_key(TuiKey::Enter);
    assert_eq!(action2, TuiAction::None);
    assert_eq!(app.composer, "(@'docs/foo@bar.txt' )");
    assert_eq!(app.cursor_chars, "(@'docs/foo@bar.txt' ".chars().count());
}

#[test]
fn empty_deltas_do_not_fragment_thinking_and_collapsed_thinking_starts_new_block() {
    let dir = TempDir::new("thinking-empty-deltas");
    let mut app = demo_app(dir.path().to_path_buf());
    app.apply_engine_event(&EngineEvent::ThinkingDelta(String::new()));
    assert!(app.entries.is_empty());

    app.apply_engine_event(&EngineEvent::ThinkingDelta("Let's ".into()));
    app.apply_engine_event(&EngineEvent::TextDelta(String::new()));
    app.apply_engine_event(&EngineEvent::ThinkingDelta("inspect.".into()));
    assert_eq!(app.entries.len(), 1);
    assert!(matches!(
        &app.entries[0],
        TranscriptEntry::Thinking {
            text,
            streaming: true,
            expanded: true,
            ..
        } if text == "Let's inspect."
    ));

    // Once collapsed, a subsequent ThinkingDelta starts a fresh thinking block.
    app.collapse_streaming_thinking();
    app.apply_engine_event(&EngineEvent::ThinkingDelta("Next thought.".into()));
    assert_eq!(app.entries.len(), 2);
    assert!(matches!(
        &app.entries[1],
        TranscriptEntry::Thinking {
            text,
            streaming: true,
            expanded: true,
            ..
        } if text == "Next thought."
    ));
}

#[test]
fn expanding_thinking_above_tools_keeps_header_visible_and_adds_separator_gap() {
    let dir = TempDir::new("thinking-expand-anchor");
    let mut app = demo_app(dir.path().to_path_buf());
    let long_thought = (1..=12)
        .map(|i| format!("Thought line {i}: inspecting module details carefully."))
        .collect::<Vec<_>>()
        .join("\n");
    app.push_user("Inspect repo");
    app.apply_engine_event(&EngineEvent::ThinkingDelta(long_thought));
    let thinking_id = match &app.entries[1] {
        TranscriptEntry::Thinking { entry_id, .. } => *entry_id,
        other => panic!("expected Thinking entry, got {other:?}"),
    };
    for i in 0..8 {
        app.apply_engine_event(&EngineEvent::ToolStart {
            call_id: format!("c{i}"),
            name: "read_file".into(),
            path: Some(format!("src/file_{i}.rs")),
        });
        app.apply_engine_event(&EngineEvent::ToolEnd {
            call_id: format!("c{i}"),
            name: "read_file".into(),
            ok: true,
            entry_id: i + 1,
            output: "ok".into(),
        });
    }

    // First render while following bottom establishes viewport dimensions.
    let before = render_frame(&app, 80, 16);
    assert!(before.contains("▸ thinking ("));
    assert!(app.follow.get());

    // Expand thinking above tool calls: header & body stay visible, follow detaches,
    // and there is a blank separator line before the following tool card.
    assert!(app.toggle_fold_by_id(&format!("selt-transcript://{thinking_id}")));
    assert!(!app.follow.get());
    let after = render_frame(&app, 80, 16);
    let plain = selt_agent::tui::selection::strip_ansi(&after);
    assert!(
        plain.contains("▾ thinking ("),
        "expanded thinking header scrolled off viewport: {plain:?}"
    );
    assert!(plain.contains("Thought line 1:"));

    // Unknown numeric ID does not toggle an unrelated entry.
    let before_expanded = app
        .entries
        .iter()
        .filter(|e| {
            matches!(
                e,
                TranscriptEntry::Thinking { expanded: true, .. }
                    | TranscriptEntry::Tool { expanded: true, .. }
            )
        })
        .count();
    assert!(!app.toggle_fold_by_id("selt-transcript://999999"));
    let after_expanded = app
        .entries
        .iter()
        .filter(|e| {
            matches!(
                e,
                TranscriptEntry::Thinking { expanded: true, .. }
                    | TranscriptEntry::Tool { expanded: true, .. }
            )
        })
        .count();
    assert_eq!(before_expanded, after_expanded);

    // Check rendered lines directly for a blank separator line between expanded thinking and first tool.
    let full = render_frame(&app, 80, 40);
    let lines: Vec<String> = full
        .lines()
        .map(selt_agent::tui::selection::strip_ansi)
        .collect();
    let last_thought_idx = lines
        .iter()
        .position(|l| l.contains("Thought line 12:"))
        .expect("thought line 12 present");
    let first_tool_idx = lines
        .iter()
        .position(|l| l.contains("read_file src/file_0.rs"))
        .expect("first tool present");
    assert_eq!(
        first_tool_idx,
        last_thought_idx + 2,
        "expected blank separator line between expanded thinking and tool"
    );
    assert_eq!(lines[last_thought_idx + 1].trim(), "");
}

#[test]
fn resume_skips_empty_thinking_and_coalesces_adjacent_fragmented_thinking_blocks() {
    let dir = TempDir::new("thinking-resume-coalesce");
    let bundle = SessionBundle::new(dir.path().join("sess"));
    bundle
        .append_record(&StoredSessionRecord::Message {
            storage_seq: 1,
            message: ReplayMessage {
                role: MessageRole::Assistant,
                content: ReplayContent::Blocks(vec![
                    serde_json::json!({ "type": "thinking", "thinking": "", "signature": "sig_only" }),
                    serde_json::json!({ "type": "thinking", "thinking": "Let's " }),
                    serde_json::json!({ "type": "thinking", "thinking": "check " }),
                    serde_json::json!({ "type": "thinking", "thinking": "files." }),
                    serde_json::json!({ "type": "text", "text": "All set." }),
                ]),
                sseq: 1,
                tokens: None,
            },
        })
        .unwrap();

    let mut app = demo_app(dir.path().to_path_buf());
    apply_resume_session(&mut app, &bundle, 0);
    let thinking_entries: Vec<&str> = app
        .entries
        .iter()
        .filter_map(|e| match e {
            TranscriptEntry::Thinking { text, .. } => Some(text.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(thinking_entries, vec!["Let's check files."]);
}

#[test]
fn session_messages_show_directional_icons_expand_and_resume_cleanly() {
    use selt_agent::tui::SessionMessageDirection;
    use selt_shared::session_inbox::{
        SessionInboxKind, SessionInboxMessage, format_inbox_messages_for_prompt,
    };

    let dir = TempDir::new("session-msg-cards");
    let mut app = demo_app(dir.path().to_path_buf());

    // Incoming message renders with ← in cyan and expands to full multi-line body.
    let mut incoming = SessionInboxMessage::new(
        SessionInboxKind::SessionMessage,
        "First incoming line\nSecond incoming line",
    );
    incoming.from_title = Some("Backend".into());
    incoming.from_terminal_id = Some("term-2".into());
    app.push_incoming_session_message(&incoming);
    let in_id = match &app.entries[0] {
        TranscriptEntry::SessionMessage {
            entry_id,
            direction,
            expanded,
            ..
        } => {
            assert_eq!(*direction, SessionMessageDirection::Incoming);
            assert!(!*expanded);
            *entry_id
        }
        other => panic!("expected incoming SessionMessage, got {other:?}"),
    };

    let collapsed_in = render_frame(&app, 100, 20);
    assert!(collapsed_in.contains("\x1b[36m"));
    let plain_in = selt_agent::tui::selection::strip_ansi(&collapsed_in);
    assert!(
        plain_in.contains("▸ ← Message from Backend (First incoming line Second incoming line)")
    );

    assert!(app.toggle_fold_by_id(&format!("selt-transcript://{in_id}")));
    let expanded_in = selt_agent::tui::selection::strip_ansi(&render_frame(&app, 100, 20));
    assert!(expanded_in.contains("▾ ← Message from Backend"));
    assert!(expanded_in.contains("│ First incoming line"));
    assert!(expanded_in.contains("│ Second incoming line"));

    // Outgoing sessions(action="send") replaces its Tool card in-place with → in yellow.
    app.apply_engine_event(&EngineEvent::ToolStart {
        call_id: "call-send-1".into(),
        name: "sessions".into(),
        path: None,
    });
    app.apply_engine_event(&EngineEvent::ToolEnd {
        call_id: "call-send-1".into(),
        name: "sessions".into(),
        ok: true,
        entry_id: 10,
        output: "Sent message to Backend (term-2)".into(),
    });
    app.apply_engine_event(&EngineEvent::SessionMessageSent {
        call_id: "call-send-1".into(),
        header: "Message to Backend (term-2)".into(),
        body: "Please return { id, status }".into(),
    });
    assert_eq!(app.entries.len(), 2);
    let out_id = match &app.entries[1] {
        TranscriptEntry::SessionMessage {
            entry_id,
            direction,
            header,
            body,
            expanded,
        } => {
            assert_eq!(*direction, SessionMessageDirection::Outgoing);
            assert_eq!(header, "Message to Backend (term-2)");
            assert_eq!(body, "Please return { id, status }");
            assert!(!*expanded);
            *entry_id
        }
        other => panic!("expected outgoing SessionMessage, got {other:?}"),
    };

    let collapsed_out = render_frame(&app, 100, 20);
    assert!(collapsed_out.contains("\x1b[33m"));
    let plain_out = selt_agent::tui::selection::strip_ansi(&collapsed_out);
    assert!(plain_out.contains("▸ → Message to Backend (term-2) (Please return { id, status })"));

    assert!(app.toggle_fold_by_id(&format!("selt-transcript://{out_id}")));
    let expanded_out = selt_agent::tui::selection::strip_ansi(&render_frame(&app, 100, 20));
    assert!(expanded_out.contains("▾ → Message to Backend (term-2)"));
    assert!(expanded_out.contains("│ Please return { id, status }"));

    // `/resume` restores incoming inbox messages as ← cards, successful outgoing sends/board posts
    // as → cards, and keeps failed sends as red Tool error cards.
    let bundle = SessionBundle::new(dir.path().join("sess-msg-resume"));
    let inbox_prompt = format_inbox_messages_for_prompt(&[incoming]);
    bundle
        .append_record(&StoredSessionRecord::Message {
            storage_seq: 1,
            message: ReplayMessage {
                role: MessageRole::User,
                content: ReplayContent::Text(inbox_prompt),
                sseq: 1,
                tokens: None,
            },
        })
        .unwrap();
    bundle
        .append_record(&StoredSessionRecord::Message {
            storage_seq: 2,
            message: ReplayMessage {
                role: MessageRole::Assistant,
                content: ReplayContent::Blocks(vec![
                    serde_json::json!({
                        "type": "tool_use",
                        "id": "send_ok",
                        "name": "sessions",
                        "input": { "action": "send", "terminal_id": "term-2", "message": "API ready" },
                    }),
                    serde_json::json!({
                        "type": "tool_use",
                        "id": "send_err",
                        "name": "sessions",
                        "input": { "action": "send", "terminal_id": "term-9", "message": "lost" },
                    }),
                    serde_json::json!({
                        "type": "tool_use",
                        "id": "board_ok",
                        "name": "sessions",
                        "input": { "action": "board_post", "topic": "api", "message": "schema v2" },
                    }),
                ]),
                sseq: 2,
                tokens: None,
            },
        })
        .unwrap();
    bundle
        .append_record(&StoredSessionRecord::Message {
            storage_seq: 3,
            message: ReplayMessage {
                role: MessageRole::User,
                content: ReplayContent::Blocks(vec![
                    serde_json::json!({
                        "type": "tool_result",
                        "tool_use_id": "send_ok",
                        "content": "Sent message to Backend (term-2)",
                        "is_error": false,
                    }),
                    serde_json::json!({
                        "type": "tool_result",
                        "tool_use_id": "send_err",
                        "content": "error: target not found",
                        "is_error": true,
                    }),
                    serde_json::json!({
                        "type": "tool_result",
                        "tool_use_id": "board_ok",
                        "content": "Posted note to Plan Board",
                        "is_error": false,
                    }),
                ]),
                sseq: 3,
                tokens: None,
            },
        })
        .unwrap();

    let mut resumed = demo_app(dir.path().to_path_buf());
    apply_resume_session(&mut resumed, &bundle, 0);
    assert!(matches!(
        &resumed.entries[0],
        TranscriptEntry::SessionMessage {
            direction: SessionMessageDirection::Incoming,
            header,
            body,
            ..
        } if header == "Message from Backend" && body == "First incoming line\nSecond incoming line"
    ));
    assert!(matches!(
        &resumed.entries[1],
        TranscriptEntry::SessionMessage {
            direction: SessionMessageDirection::Outgoing,
            header,
            body,
            ..
        } if header == "Message to Backend (term-2)" && body == "API ready"
    ));
    assert!(matches!(
        &resumed.entries[2],
        TranscriptEntry::Tool { name, ok: false, output, .. }
            if name == "sessions" && output == "error: target not found"
    ));
    assert!(matches!(
        &resumed.entries[3],
        TranscriptEntry::SessionMessage {
            direction: SessionMessageDirection::Outgoing,
            header,
            body,
            ..
        } if header == "Plan Board [api]" && body == "schema v2"
    ));

    // When thinking is hidden, toggle_latest_foldable skips the hidden thinking entry
    // and toggles the latest visible Tool/SessionMessage instead.
    let mut fold_app = demo_app(dir.path().to_path_buf());
    fold_app.apply_engine_event(&EngineEvent::ToolStart {
        call_id: "t-vis".into(),
        name: "read_file".into(),
        path: Some("lib.rs".into()),
    });
    fold_app.apply_engine_event(&EngineEvent::ThinkingDelta("hidden thought".into()));
    fold_app.collapse_streaming_thinking();
    fold_app.thinking_visible = false;
    assert!(fold_app.toggle_latest_foldable());
    assert!(matches!(
        &fold_app.entries[0],
        TranscriptEntry::Tool { expanded: true, .. }
    ));
    assert!(matches!(
        &fold_app.entries[1],
        TranscriptEntry::Thinking {
            expanded: false,
            ..
        }
    ));
}
