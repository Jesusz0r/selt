//! Rune `Runtime` integration tests for Slice P2-C: persistent Explorer
//! content-search results and external CLI hook activity.

use std::fs;
use std::path::PathBuf;

use rune::{Key, KeyEvent};
use selt_runtime::activity::ActivityStatus;
use selt_runtime::external_cli::ExternalCli;
use selt_runtime::external_cli::server::HookServer;
use selt_terminal::state::TerminalTabKind;

use crate::app::AppState;
use crate::palette::PaletteMode;
use crate::terminal_chooser::apply_external_hook_message;
use crate::tests::{temp_dir, test_runtime_with};

#[test]
fn explorer_content_search_persists_grouped_hits_reruns_navigates_and_clears() {
    let data_dir = temp_dir("p2c-content-data");
    let proj = temp_dir("p2c-content-proj");
    fs::create_dir_all(proj.join("src")).unwrap();
    fs::write(
        proj.join("src/alpha.rs"),
        "fn first() {}\nfn magic_token_here() {}\n",
    )
    .unwrap();
    fs::write(
        proj.join("src/beta.rs"),
        "fn zero() {}\nfn one() {}\nfn magic_token_here() {}\n",
    )
    .unwrap();

    let mut state = AppState::with_data_dir(data_dir.clone());
    state.open_project_dir(&proj).unwrap();
    let mut rt = test_runtime_with(state);

    // Search via ContentSearch palette and open first match -> persistent Explorer results appear.
    rt.update(|s, _| {
        s.palette
            .open_with(PaletteMode::ContentSearch, Some(&proj), Vec::new());
        s.palette.query.text = "magic_token_here".into();
        s.palette.refresh_results(Some(&proj));
    });
    rt.frame(1.0 / 60.0);
    assert_eq!(rt.state.palette.content_matches.len(), 2);

    rt.click("palette-grep-0");
    rt.frame(1.0 / 60.0);
    assert!(!rt.state.palette.open);
    assert!(rt.state.show_explorer);
    assert!(rt.presented("explorer-content").is_some());
    assert!(rt.presented("explorer-content-hit-0").is_some());
    assert!(rt.presented("explorer-content-hit-1").is_some());

    // Keyboard Down + Enter inside `explorer-content-results` opens hit 1 cleanly.
    rt.update(|_, tx| tx.focus("explorer-content-results", true));
    rt.frame(1.0 / 60.0);
    rt.key(Key::Down.into());
    rt.frame(1.0 / 60.0);
    rt.key(Key::Enter.into());
    rt.frame(1.0 / 60.0);
    assert_eq!(
        rt.state.editor.active_tab().map(|t| t.rel_path.as_str()),
        Some("src/beta.rs")
    );
    let expected_off = "fn zero() {}\nfn one() {}\nfn ".len();
    let ed = rt.state.editor.active_text_edit_mut().unwrap();
    assert_eq!((ed.anchor, ed.focus), (expected_off, expected_off));

    // Edit file on disk so another match appears, then click Rerun.
    fs::write(proj.join("src/gamma.rs"), "pub fn magic_token_here() {}\n").unwrap();
    rt.click("explorer-content-rerun");
    assert_eq!(rt.state.explorer_content.hits.len(), 3);
    assert!(rt.presented("explorer-content-hit-2").is_some());

    // Clear removes the persistent section cleanly.
    rt.click("explorer-content-clear");
    assert!(!rt.state.explorer_content.is_visible());
    assert!(rt.find("explorer-content").is_none());

    let _ = fs::remove_dir_all(&data_dir);
    let _ = fs::remove_dir_all(&proj);
}

#[test]
fn external_cli_hook_messages_drive_working_blocked_and_idle_activity() {
    let data_dir = temp_dir("p2c-hooks-data");
    let mut state = AppState::with_data_dir(data_dir.clone());
    let term_id = state.terminals.seed_demo_tab("Claude · term-1", b"ready");
    let generation = state
        .terminals
        .tabs
        .iter_mut()
        .find(|t| t.id == term_id)
        .map(|tab| {
            tab.kind = TerminalTabKind::ExternalCli {
                id: "claude".into(),
                label: "Claude".into(),
                program: "/usr/local/bin/claude".into(),
                session_id: None,
            };
            tab.generation
        })
        .expect("seeded external cli tab");

    let srv = HookServer::new_offline(PathBuf::from("/tmp/p2c-offline.sock"));
    let tok = srv.issue(&term_id, generation);

    let send = |state: &mut AppState, cli: Option<&str>, inner: &str| {
        let cli_part = cli.map(|c| format!(r#","cli":"{c}""#)).unwrap_or_default();
        let escaped = inner.replace('\\', "\\\\").replace('"', "\\\"");
        let raw = format!(
            r#"{{"v":1,"token":"{tok}","terminalId":"{term_id}","generation":{generation}{cli_part},"payload":"{escaped}"}}"#
        );
        let msg = srv.accept_raw(&raw).expect("valid hook message");
        assert!(apply_external_hook_message(state, &msg));
    };

    // PreToolUse infers CLI from tab (`claude`) -> Working + captures `session_id`.
    send(
        &mut state,
        None,
        r#"{"hook_event_name":"PreToolUse","tool_name":"Bash","tool_use_id":"u1","session_id":"sess-42"}"#,
    );
    assert_eq!(
        state.terminals.activity.status_for(&term_id),
        ActivityStatus::Working
    );
    assert!(matches!(
        &state.terminals.tabs[0].kind,
        TerminalTabKind::ExternalCli { session_id: Some(s), .. } if s == "sess-42"
    ));

    // PermissionRequest -> Blocked + AttentionItem.
    send(
        &mut state,
        Some("claude"),
        r#"{"hook_event_name":"PermissionRequest","tool_name":"Bash"}"#,
    );
    assert_eq!(
        state.terminals.activity.status_for(&term_id),
        ActivityStatus::Blocked
    );
    assert_eq!(state.terminals.activity.attention_items().len(), 1);

    // PostToolUse resolves permission -> Working.
    send(
        &mut state,
        Some("claude"),
        r#"{"hook_event_name":"PostToolUse","tool_name":"Bash","tool_use_id":"u1"}"#,
    );
    assert_eq!(
        state.terminals.activity.status_for(&term_id),
        ActivityStatus::Working
    );

    // Stop -> Idle.
    send(&mut state, Some("claude"), r#"{"hook_event_name":"Stop"}"#);
    assert_eq!(
        state.terminals.activity.status_for(&term_id),
        ActivityStatus::Idle
    );

    // Muse Notification -> Blocked; Gemini PreInvocation -> Working.
    send(
        &mut state,
        Some("muse"),
        r#"{"hook_event_name":"Notification"}"#,
    );
    assert_eq!(
        state.terminals.activity.status_for(&term_id),
        ActivityStatus::Blocked
    );
    send(
        &mut state,
        Some(ExternalCli::Gemini.id()),
        r#"{"hook_event_name":"PreInvocation"}"#,
    );
    assert_eq!(
        state.terminals.activity.status_for(&term_id),
        ActivityStatus::Working
    );

    let _ = fs::remove_dir_all(&data_dir);
}

#[test]
fn terminal_find_escape_closes_bar_and_toggle_thinking_updates_pref() {
    let data_dir = temp_dir("r1-find-think");
    let mut state = AppState::with_data_dir(data_dir.clone());
    state.seed_workspace_scene();
    let mut rt = test_runtime_with(state);

    rt.update(|s, tx| s.run_command("terminal-find", tx));
    rt.frame(1.0 / 60.0);
    assert!(rt.state.terminals.find.open);
    assert!(rt.find("terminal-find-bar").is_some());

    rt.key(KeyEvent::from(Key::Escape));
    rt.frame(1.0 / 60.0);
    assert!(!rt.state.terminals.find.open);
    assert!(rt.find("terminal-find-bar").is_none());

    let before_thinking = rt.state.prefs.show_thinking;
    rt.update(|s, tx| s.run_command("toggle-thinking", tx));
    assert_eq!(rt.state.prefs.show_thinking, !before_thinking);

    let _ = fs::remove_dir_all(&data_dir);
}
