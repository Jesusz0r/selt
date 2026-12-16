use std::fs;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Duration;

use selt_agent::engine::EngineEvent;
use selt_agent::front_matter::{FrontMatterDiagnostics, InstructionLoad};
use selt_agent::models::EffortLevel;
use selt_agent::providers::ProviderId;
use selt_agent::session::{
    MessageRole, ReplayContent, ReplayMessage, SessionBundle, StoredSessionRecord,
};
use selt_agent::sidecar::SidecarWriter;
use selt_agent::tui::commands::json_marker::ChoiceEffect;
use selt_agent::tui::text::{sanitize_terminal_text, truncate_ansi_line, visible_width};
use selt_agent::tui::{
    ChoiceItem, ChoiceKind, ChoiceOverlay, KeyDecoder, TranscriptEntry, TuiApp, TuiKey,
    TuiSessionConfig, apply_choice_selection, apply_resume_session, emit_bash_intervention,
    load_project_permission_rules, parse_key_bytes, render_frame, run_bang_command_blocking,
    save_project_bash_allow_prefix,
};
use selt_shared::permissions::AgentPermissionMode;

static SEQ: AtomicU64 = AtomicU64::new(0);

struct TempDir(PathBuf);

impl TempDir {
    fn new(label: &str) -> Self {
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let dir =
            std::env::temp_dir().join(format!("selt-tui-r4-{label}-{}-{n}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }

    fn path(&self) -> &PathBuf {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn demo_app(cwd: PathBuf) -> TuiApp {
    TuiApp::new(TuiSessionConfig {
        provider: Some(ProviderId::Anthropic),
        model: "claude-sonnet-4-6".into(),
        cwd,
        effort: EffortLevel::Medium,
        context_window: 200_000,
        permission_mode: AgentPermissionMode::Ask,
        plan_mode: false,
        diagnostics: FrontMatterDiagnostics {
            skills_discovered: 0,
            skills_omitted: 0,
            scan_capped: false,
            user_instructions: InstructionLoad::Loaded,
            project_instructions: InstructionLoad::Loaded,
        },
        skills: Vec::new(),
    })
}

#[test]
fn sanitizer_ansi_truncation_and_hardware_cursor_placement() {
    let dirty = "hello\x1b[31mred\x1b]52;c;YmFk\x07\x1b[2Jworld";
    let clean = sanitize_terminal_text(dirty);
    assert_eq!(clean, "helloredworld");
    assert!(!clean.contains('\x1b'));

    let styled = "\x1b[34mabcdefghij\x1b[0m";
    let cut = truncate_ansi_line(styled, 5);
    assert!(visible_width(&cut) <= 5);
    assert!(cut.ends_with("\x1b[0m"));

    let link = "\x1b]8;;https://example.com\x1b\\very-long-link-text\x1b]8;;\x1b\\";
    let cut_link = truncate_ansi_line(link, 6);
    assert!(visible_width(&cut_link) <= 6);
    assert!(cut_link.contains("\x1b]8;;\x1b\\"));

    let dir = TempDir::new("render-cursor");
    let mut app = demo_app(dir.path().clone());
    app.entries.push(TranscriptEntry::Assistant {
        text: "Unsafe \x1b]52;c;c2VjcmV0\x07 [docs](https://example.com)".into(),
    });
    app.composer = "hello".into();
    app.cursor_chars = 5;

    let frame = render_frame(&app, 80, 24);
    assert_eq!(frame.matches("\r\n").count(), 23);
    assert!(!frame.contains("\x1b]52;"));
    assert!(frame.contains("\x1b]8;;https://example.com\x1b\\"));
    assert!(frame.contains("docs\x1b[0m\x1b]8;;\x1b\\"));
    // Real hardware cursor is positioned and made visible at the end of the frame.
    assert!(frame.contains("\x1b[?25h"));
    assert!(frame.contains("\x1b["));
}

#[test]
fn decoder_preserves_split_utf8_paste_ignores_unknown_csi_and_supports_chords() {
    let mut dec = KeyDecoder::default();
    let mut keys = Vec::new();
    // Split UTF-8 euro sign (€ = E2 82 AC) across three bracketed paste chunks.
    keys.extend(dec.push_bytes(b"\x1b[200~price \xe2"));
    keys.extend(dec.push_bytes(b"\x82"));
    keys.extend(dec.push_bytes(b"\xac!\x1b[201~"));
    assert_eq!(keys, vec![TuiKey::Paste("price €!".into())]);

    // Unknown CSI sequences (focus-in/out, unknown mouse) are ignored, never emitting Esc.
    let ignored = parse_key_bytes(b"\x1b[I\x1b[O\x1b[<0;10;5M");
    assert!(ignored.is_empty(), "expected no Esc, got {ignored:?}");

    // Wheel scroll, Shift+Tab, Ctrl+J newline, Kitty Shift+Enter, Alt word motion, and host CSIs.
    let chords = parse_key_bytes(
        b"\x1b[<64;1;1M\x1b[<65;1;1M\x1b[Z\x0a\x1b[13;2u\x1bb\x1bf\x1b[?9001l\x1b[?9001h",
    );
    assert_eq!(
        chords,
        vec![
            TuiKey::ScrollUp(3),
            TuiKey::ScrollDown(3),
            TuiKey::ShiftTab,
            TuiKey::Newline,
            TuiKey::Newline,
            TuiKey::WordLeft,
            TuiKey::WordRight,
            TuiKey::HostSetThinking(false),
            TuiKey::HostSetThinking(true),
        ]
    );
}

#[test]
fn multiline_composer_file_mentions_login_prefill_draft_save_and_scroll_anchor() {
    let dir = TempDir::new("composer-parity");
    fs::create_dir_all(dir.path().join("src")).unwrap();
    fs::write(dir.path().join("src/alpha.rs"), "fn a() {}\n").unwrap();
    let mut app = demo_app(dir.path().clone());

    // Bare `/login` immediately surfaces provider picker rows.
    app.composer = "/login".into();
    app.cursor_chars = 6;
    assert!(!app.matching_slash().is_empty());

    // `@al` triggers live file completion.
    app.composer = "check @al".into();
    app.cursor_chars = app.composer.chars().count();
    let mentions = app.matching_slash();
    assert!(mentions.iter().any(|m| m.name == "@src/alpha.rs"));
    app.handle_key(TuiKey::Enter);
    assert_eq!(app.composer, "check @src/alpha.rs ");

    // Multiline editing + Emacs chords.
    app.composer.clear();
    app.cursor_chars = 0;
    for ch in "one two".chars() {
        app.handle_key(TuiKey::Char(ch));
    }
    app.handle_key(TuiKey::Newline);
    for ch in "three four".chars() {
        app.handle_key(TuiKey::Char(ch));
    }
    app.handle_key(TuiKey::CtrlA);
    app.handle_key(TuiKey::WordRight);
    app.handle_key(TuiKey::CtrlK);
    assert_eq!(app.composer, "one two\nthree");
    app.handle_key(TuiKey::Up);
    assert_eq!(app.cursor_chars, 5);

    // Opening a choice overlay preserves and restores the composer draft.
    app.open_choice(ChoiceOverlay {
        kind: ChoiceKind::Permissions,
        prompt: "Pick".into(),
        items: vec![ChoiceItem {
            label: "Ask".into(),
            value: "ask".into(),
            description: "".into(),
        }],
        selected: 0,
    });
    assert!(app.composer.is_empty());
    app.handle_key(TuiKey::Esc);
    assert_eq!(app.composer, "one two\nthree");

    // Scrolling up disables `follow`; subsequent streaming does NOT hijack the scroll anchor.
    app.handle_key(TuiKey::ScrollUp(4));
    assert!(!app.follow);
    assert_eq!(app.scroll_lines, 4);
    app.apply_engine_event(&EngineEvent::TextDelta("streaming chunk".into()));
    assert!(!app.follow);
    assert_eq!(app.scroll_lines, 4);

    // Meter updates live `estimated_context_tokens` without printing `[meter]` into the chat transcript.
    let entries_before = app.entries.len();
    app.apply_engine_event(&EngineEvent::Meter(
        "[meter] in=14320 out=512 cache=88%".into(),
    ));
    assert_eq!(app.estimated_context_tokens, 14_320);
    assert_eq!(app.entries.len(), entries_before);
}

#[test]
fn concurrent_tool_call_id_matching_resume_correlation_bash_allow_and_cancel() {
    let dir = TempDir::new("tools-ops-r4");
    let mut app = demo_app(dir.path().clone());

    // Two concurrent calls to the same tool name finish out of order — matched by call_id.
    app.apply_engine_event(&EngineEvent::ToolStart {
        call_id: "c-a".into(),
        name: "read_file".into(),
        path: Some("a.rs".into()),
    });
    app.apply_engine_event(&EngineEvent::ToolStart {
        call_id: "c-b".into(),
        name: "read_file".into(),
        path: Some("b.rs".into()),
    });
    app.apply_engine_event(&EngineEvent::ToolEnd {
        call_id: "c-b".into(),
        name: "read_file".into(),
        ok: true,
        entry_id: 2,
        output: "contents-of-b".into(),
    });
    app.apply_engine_event(&EngineEvent::ToolEnd {
        call_id: "c-a".into(),
        name: "read_file".into(),
        ok: false,
        entry_id: 3,
        output: "missing-a".into(),
    });
    assert!(matches!(
        &app.entries[0],
        TranscriptEntry::Tool { call_id: Some(id), ok: false, output, .. }
            if id == "c-a" && output == "missing-a"
    ));
    assert!(matches!(
        &app.entries[1],
        TranscriptEntry::Tool { call_id: Some(id), ok: true, output, .. }
            if id == "c-b" && output == "contents-of-b"
    ));

    // Resume correlates `tool_use` + `tool_result` by `tool_use_id` into one tool card and skips `[meter] `.
    let bundle = SessionBundle::new(dir.path().join("sess"));
    bundle
        .append_record(&StoredSessionRecord::Message {
            storage_seq: 1,
            message: ReplayMessage {
                role: MessageRole::Assistant,
                content: ReplayContent::Blocks(vec![
                    serde_json::json!({"type": "text", "text": "[meter] in=10 out=5"}),
                    serde_json::json!({
                        "type": "tool_use",
                        "id": "tu-9",
                        "name": "read_file",
                        "input": {"path": "README.md"}
                    }),
                ]),
                sseq: 1,
                tokens: None,
            },
        })
        .unwrap();
    bundle
        .append_record(&StoredSessionRecord::Message {
            storage_seq: 2,
            message: ReplayMessage {
                role: MessageRole::User,
                content: ReplayContent::Blocks(vec![serde_json::json!({
                    "type": "tool_result",
                    "tool_use_id": "tu-9",
                    "content": "# Readme Body",
                    "is_error": false
                })]),
                sseq: 2,
                tokens: None,
            },
        })
        .unwrap();
    let mut resumed = demo_app(dir.path().clone());
    apply_resume_session(&mut resumed, &bundle, 1);
    let tool_cards: Vec<_> = resumed
        .entries
        .iter()
        .filter(|e| matches!(e, TranscriptEntry::Tool { .. }))
        .collect();
    assert_eq!(tool_cards.len(), 1);
    assert!(matches!(
        tool_cards[0],
        TranscriptEntry::Tool { name, output, ok: true, .. }
            if name == "read_file" && output == "# Readme Body"
    ));
    assert!(
        !resumed
            .entries
            .iter()
            .any(|e| matches!(e, TranscriptEntry::Assistant { text } if text.contains("[meter] ")))
    );

    // 5-option bash approval supports `allow_prefix:` and persists `.selt/permissions.json`.
    let eff = apply_choice_selection(
        &mut app,
        ChoiceKind::BashApproval {
            request_id: "r1".into(),
            command: "cargo test -p selt-agent".into(),
        },
        "allow_prefix:cargo test",
    );
    assert_eq!(
        eff,
        Some(ChoiceEffect::BashApproval {
            request_id: "r1".into(),
            command: "cargo test -p selt-agent".into(),
            approved: true,
            allow_prefix: Some("cargo test".into()),
        })
    );
    save_project_bash_allow_prefix(dir.path(), "cargo test").unwrap();
    assert_eq!(
        load_project_permission_rules(dir.path()).bash_allow,
        vec!["cargo test".to_string()]
    );

    // Sidecar intervention hides raw command by default (no secret leak into JSONL).
    let events_dir = dir.path().join("events");
    let sidecar = SidecarWriter::new(Some(events_dir.clone()), Some("term-9".into()), 1);
    emit_bash_intervention(&sidecar, "req-sec", "curl -H 'Authorization: secret-tok'");
    let log = fs::read_to_string(events_dir.join("term-9.jsonl")).unwrap();
    assert!(log.contains("Bash command approval requested"));
    assert!(!log.contains("secret-tok"));

    // `!cmd` respects cancel flag and terminates promptly.
    let cancel = Arc::new(AtomicBool::new(false));
    let cancel_bg = Arc::clone(&cancel);
    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(60));
        cancel_bg.store(true, Ordering::Relaxed);
    });
    let (ok, out) = run_bang_command_blocking("sleep 5", dir.path(), &cancel);
    assert!(!ok);
    assert_eq!(out, "[command cancelled]");
}
