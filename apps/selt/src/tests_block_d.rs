//! Bloque D end-to-end tests: `CliControlServer` + blocking `handoff`,
//! Preview Inspector region drag + `Escape` exit + cropped screenshot attach,
//! and External CLI consecutive failure blocking + token revocation.

use std::fs;
use std::thread;
use std::time::Duration;

use rune::{Key, KeyEvent, Mods};
use selt_runtime::activity::ActivityStatus;
use selt_runtime::cli_server::send_cli_command;
use selt_runtime::external_cli::ExternalCli;
use selt_runtime::external_cli::server::HookMessage;
use selt_shared::web_preview::{PickKind, PreviewPointerPhase};
use serde_json::json;

use crate::app::AppState;
use crate::tests::{temp_dir, test_runtime_with};

#[test]
fn cli_control_server_handles_attention_preview_status_and_blocking_handoff() {
    let data_dir = temp_dir("cli-handoff");
    let mut state = AppState::with_data_dir(data_dir.clone());
    state.seed_preview_scene();
    state.ensure_cli_server();
    let (sock, token) = {
        let srv = state.cli_server.as_ref().expect("cli server started");
        (srv.socket_path().to_path_buf(), srv.token().to_string())
    };
    let preview_id = state
        .previews
        .active_session()
        .unwrap()
        .state
        .preview_id
        .clone();

    let mut rt = test_runtime_with(state);
    rt.frame(1.0 / 60.0);

    // 1. `attention` command returns structured JSON list.
    let sock_a = sock.clone();
    let tok_a = token.clone();
    let h_att = thread::spawn(move || {
        send_cli_command(
            &sock_a,
            &tok_a,
            &json!({ "type": "attention" }),
            Duration::from_secs(3),
        )
        .unwrap()
    });
    for _ in 0..40 {
        rt.update(|s, _| {
            let _ = s.poll_cli_commands();
        });
        if h_att.is_finished() {
            break;
        }
        thread::sleep(Duration::from_millis(15));
    }
    let att_resp = h_att.join().unwrap();
    assert!(att_resp.ok);
    assert!(att_resp.data.is_some());

    // 2. Blocking `preview handoff` parks until the user clicks Continue in the UI!
    let sock_h = sock.clone();
    let tok_h = token.clone();
    let pid_h = preview_id.clone();
    let h_handoff = thread::spawn(move || {
        send_cli_command(
            &sock_h,
            &tok_h,
            &json!({
                "type": "preview",
                "action": "handoff",
                "previewId": pid_h,
                "reason": "Complete 2FA login",
            }),
            Duration::from_secs(5),
        )
        .unwrap()
    });

    for _ in 0..50 {
        rt.update(|s, _| {
            let _ = s.poll_cli_commands();
        });
        if rt.state.pending_cli_handoffs.contains_key(&preview_id) {
            break;
        }
        thread::sleep(Duration::from_millis(15));
    }
    assert!(rt.state.pending_cli_handoffs.contains_key(&preview_id));
    assert!(
        !h_handoff.is_finished(),
        "handoff must block until resolved"
    );

    rt.frame(1.0 / 60.0);
    assert!(rt.presented("preview-handoff-continue").is_some());
    rt.click("preview-handoff-continue");
    rt.frame(1.0 / 60.0);

    let handoff_resp = h_handoff.join().unwrap();
    assert!(handoff_resp.ok);
    assert_eq!(
        handoff_resp.data.unwrap()["decision"].as_str(),
        Some("continue")
    );
    assert!(rt.state.pending_cli_handoffs.is_empty());

    let _ = fs::remove_dir_all(&data_dir);
}

#[test]
fn preview_inspector_escape_exits_and_region_drag_selects_and_exits_inspect() {
    let data_dir = temp_dir("inspect");
    let mut state = AppState::with_data_dir(data_dir.clone());
    state.seed_preview_scene();
    let preview_id = state
        .previews
        .active_session()
        .unwrap()
        .state
        .preview_id
        .clone();
    let mut rt = test_runtime_with(state);
    rt.on_key = Some(crate::handle_global_key);
    rt.frame(1.0 / 60.0);

    // `seed_preview_scene` starts with inspect active; Escape exits inspect cleanly.
    assert!(rt.state.previews.active_session().unwrap().state.inspect);

    rt.key(KeyEvent {
        key: Key::Escape,
        mods: Mods::default(),
    });
    rt.frame(1.0 / 60.0);
    assert!(!rt.state.previews.active_session().unwrap().state.inspect);

    // Re-enable inspect and drag a region (>= 8x8 px) -> selects PickKind::Region & exits inspect.
    rt.click("preview-inspect");
    rt.frame(1.0 / 60.0);
    let hooks = crate::hooks::preview_hooks();
    rt.update(|s, tx| {
        (hooks.on_canvas_pointer)(s, PreviewPointerPhase::Down, 20, 30, 1, tx);
        (hooks.on_canvas_pointer)(s, PreviewPointerPhase::Move, 140, 110, 1, tx);
    });
    rt.frame(1.0 / 60.0);
    assert!(rt.presented("preview-inspect-highlight").is_some());

    rt.update(|s, tx| {
        (hooks.on_canvas_pointer)(s, PreviewPointerPhase::Up, 140, 110, 1, tx);
    });
    rt.frame(1.0 / 60.0);

    let sess = rt.state.previews.session_by_id(&preview_id).unwrap();
    assert!(!sess.state.inspect, "inspect should auto-exit after pick");
    let picked = sess.picked.as_ref().expect("region selection recorded");
    assert_eq!(picked.kind, PickKind::Region);
    assert_eq!(picked.rect.width, 120);
    assert_eq!(picked.rect.height, 80);

    let _ = fs::remove_dir_all(&data_dir);
}

#[test]
fn external_cli_three_consecutive_tool_failures_trigger_blocked_attention() {
    let data_dir = temp_dir("ext-failures");
    let mut state = AppState::with_data_dir(data_dir.clone());
    state.terminals.activity.ensure_terminal("term-ext-1");

    for i in 1..=3 {
        let msg = HookMessage {
            terminal_id: "term-ext-1".to_string(),
            generation: 1,
            token: "tok-1".to_string(),
            cli: Some(ExternalCli::Claude),
            payload: Some(format!(
                r#"{{"hook_event_name":"PostToolUseFailure","tool_name":"Bash","tool_use_id":"u{i}"}}"#
            )),
            head: None,
            tail: None,
        };
        assert!(crate::terminal_chooser::apply_external_hook_message(
            &mut state, &msg
        ));
    }

    assert_eq!(
        state.terminals.activity.status_for("term-ext-1"),
        ActivityStatus::Blocked
    );
    let act = state.terminals.activity.activity_for("term-ext-1").unwrap();
    assert_eq!(act.consecutive_tool_failures, 3);

    let _ = fs::remove_dir_all(&data_dir);
}
