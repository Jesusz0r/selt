//! Block 4C unit tests for native `selt-agent` TUI rendering, key decoding,
//! folding, slash commands, masked `/login`, and bash intervention sidecar events.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use selt_shared::permissions::AgentPermissionMode;

use selt_agent::auth::{AuthStore, CredentialSource};
use selt_agent::engine::EngineEvent;
use selt_agent::front_matter::{FrontMatterDiagnostics, InstructionLoad};
use selt_agent::models::EffortLevel;
use selt_agent::providers::ProviderId;
use selt_agent::session::{
    MessageRole, ReplayContent, ReplayMessage, SessionBundle, StoredSessionRecord,
};
use selt_agent::sidecar::SidecarWriter;
use selt_agent::tui::{
    ChoiceItem, ChoiceKind, ChoiceOverlay, SlashOutcome, TranscriptEntry, TuiAction, TuiApp,
    TuiKey, TuiSessionConfig, apply_choice_selection, emit_bash_intervention,
    execute_slash_command, parse_key_bytes, render_frame, save_api_key_credential,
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
        name: "read_file".into(),
        path: Some("src/main.rs".into()),
    });
    app.apply_engine_event(&EngineEvent::ToolEnd {
        name: "read_file".into(),
        ok: true,
        entry_id: 4,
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
    assert!(frame_with.contains("Selt agent-core"));
    assert!(frame_with.contains("claude-sonnet-5"));
    assert!(frame_with.contains("cache:95%"));
    assert!(frame_with.contains("▸ thinking ("));

    app.handle_key(TuiKey::ToggleThinking);
    let frame_hidden = render_frame(&app, 100, 24);
    assert!(!frame_hidden.contains("▸ thinking ("));
    assert!(!frame_hidden.contains("▾ thinking ("));
    assert!(frame_hidden.contains("thinking (off)"));

    // ANSI key decoding covers arrows, Ctrl+H, and bracketed paste.
    let decoded = parse_key_bytes(b"\x1b[A\t\x08\x1b[200~hello\x1b[201~\r");
    assert_eq!(
        decoded,
        vec![
            TuiKey::Up,
            TuiKey::Tab,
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

    assert_eq!(
        execute_slash_command(&mut app, "/plan", &auth_store, &bundle, dir.path()),
        SlashOutcome::Handled
    );
    assert!(app.plan_mode);

    assert_eq!(
        execute_slash_command(&mut app, "/doctor", &auth_store, &bundle, dir.path()),
        SlashOutcome::Handled
    );
    assert!(app.entries.iter().any(|e| matches!(
        e,
        TranscriptEntry::System { text, .. } if text.contains("user_instructions: loaded")
    )));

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
