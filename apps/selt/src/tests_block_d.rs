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
use selt_terminal::state::TerminalTabKind;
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
        (hooks.on_canvas_pointer)(
            s,
            PreviewPointerPhase::Down,
            20,
            30,
            1,
            selt_shared::web_preview::PreviewMouseButton::Left,
            0,
            tx,
        );
        (hooks.on_canvas_pointer)(
            s,
            PreviewPointerPhase::Move,
            140,
            110,
            1,
            selt_shared::web_preview::PreviewMouseButton::Left,
            0,
            tx,
        );
    });
    rt.frame(1.0 / 60.0);
    assert!(rt.presented("preview-inspect-highlight").is_some());

    rt.update(|s, tx| {
        (hooks.on_canvas_pointer)(
            s,
            PreviewPointerPhase::Up,
            140,
            110,
            1,
            selt_shared::web_preview::PreviewMouseButton::Left,
            0,
            tx,
        );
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
            delivered_inbox: Vec::new(),
            undelivered_inbox: Vec::new(),
            remaining_on_disk: 0,
            authoritative_on_disk: None,
            observed_at: None,
            stop_continued: false,
            pre_tool_denied_reason: None,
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

#[test]
fn late_external_hook_after_tab_close_does_not_resurrect_working_count() {
    let data_dir = temp_dir("ext-late-hook");
    let mut state = AppState::with_data_dir(data_dir.clone());
    let closed_tid = state.terminals.seed_demo_tab("claude", b"c\r\n");
    state.close_terminal_tab_by_index(0);

    let late_msg = HookMessage {
        terminal_id: closed_tid.clone(),
        generation: 1,
        token: "tok-late".to_string(),
        cli: Some(ExternalCli::Claude),
        payload: Some(
            r#"{"hook_event_name":"PreToolUse","tool_name":"Bash","tool_use_id":"u1"}"#.to_string(),
        ),
        head: None,
        tail: None,
        delivered_inbox: Vec::new(),
        undelivered_inbox: Vec::new(),
        remaining_on_disk: 0,
        authoritative_on_disk: None,
        observed_at: None,
        stop_continued: false,
        pre_tool_denied_reason: None,
    };
    assert!(!crate::terminal_chooser::apply_external_hook_message(
        &mut state, &late_msg
    ));
    assert!(state.terminals.activity.activity_for(&closed_tid).is_none());
    assert_eq!(state.terminals.activity.working_count(), 0);

    // Exited tab also rejects late PreToolUse and does not increment project_work_counts.
    let exited_tid = state.terminals.seed_demo_tab("claude", b"e\r\n");
    let proj_key = state.active_project_key();
    let generation = if let Some(tab) = state.terminals.tabs.iter_mut().find(|t| t.id == exited_tid)
    {
        tab.project_key = proj_key.clone();
        tab.exited_code = Some(0);
        tab.generation
    } else {
        panic!("exited tab missing");
    };
    let exited_msg = HookMessage {
        terminal_id: exited_tid,
        generation,
        token: "tok-exited".to_string(),
        cli: Some(ExternalCli::Claude),
        payload: Some(
            r#"{"hook_event_name":"PreToolUse","tool_name":"Bash","tool_use_id":"u2"}"#.to_string(),
        ),
        head: None,
        tail: None,
        delivered_inbox: Vec::new(),
        undelivered_inbox: Vec::new(),
        remaining_on_disk: 0,
        authoritative_on_disk: None,
        observed_at: None,
        stop_continued: false,
        pre_tool_denied_reason: None,
    };
    assert!(!crate::terminal_chooser::apply_external_hook_message(
        &mut state,
        &exited_msg
    ));
    assert_eq!(
        crate::notifications::project_work_counts(&state, &proj_key, &[]).0,
        0
    );

    let _ = fs::remove_dir_all(&data_dir);
}

#[test]
fn muse_post_stop_subagent_interrupt_and_permission_notifications_stay_accurate() {
    let data_dir = temp_dir("muse-lifecycle");
    let mut state = AppState::with_data_dir(data_dir.clone());
    let tid = state.terminals.seed_demo_tab("muse", b"m\r\n");
    let generation = state
        .terminals
        .tabs
        .iter_mut()
        .find(|t| t.id == tid)
        .map(|t| {
            t.kind = TerminalTabKind::ExternalCli {
                id: "muse".to_string(),
                label: "Muse Code".to_string(),
                program: "muse".to_string(),
                session_id: Some("parent-sess-1".to_string()),
            };
            t.generation
        })
        .expect("muse tab");

    let send = |state: &mut AppState, payload: &str| {
        let msg = HookMessage {
            terminal_id: tid.clone(),
            generation,
            token: "tok-muse".to_string(),
            cli: Some(ExternalCli::Muse),
            payload: Some(payload.to_string()),
            head: None,
            tail: None,
            delivered_inbox: Vec::new(),
            undelivered_inbox: Vec::new(),
            remaining_on_disk: 0,
            authoritative_on_disk: None,
            observed_at: None,
            stop_continued: false,
            pre_tool_denied_reason: None,
        };
        crate::terminal_chooser::apply_external_hook_message(state, &msg);
    };

    // 1. Main turn starts, requests approval via Notification, resumes on PostToolUse, then Stops.
    send(&mut state, r#"{"hook_event_name":"SessionStart"}"#);
    assert_eq!(
        state.terminals.activity.status_for(&tid),
        ActivityStatus::Idle
    );

    send(&mut state, r#"{"hook_event_name":"UserPromptSubmit"}"#);
    assert_eq!(
        state.terminals.activity.status_for(&tid),
        ActivityStatus::Working
    );

    send(
        &mut state,
        r#"{"hook_event_name":"Notification","notification_type":"permission_prompt","message":"Muse Code needs approval"}"#,
    );
    assert_eq!(
        state.terminals.activity.status_for(&tid),
        ActivityStatus::Blocked
    );
    assert_eq!(
        state
            .terminals
            .activity
            .activity_for(&tid)
            .unwrap()
            .blocked_reason
            .as_deref(),
        Some("Muse Code needs approval")
    );

    send(
        &mut state,
        r#"{"hook_event_name":"ToolUseStart","tool_name":"shell","tool_use_id":"u1"}"#,
    );
    assert_eq!(
        state.terminals.activity.status_for(&tid),
        ActivityStatus::Working
    );

    send(
        &mut state,
        r#"{"hook_event_name":"PostToolUse","tool_name":"shell","tool_use_id":"u1"}"#,
    );
    assert_eq!(
        state.terminals.activity.status_for(&tid),
        ActivityStatus::Working
    );

    // Stop with pending_async_questions keeps the tab Blocked (Waiting for your input).
    send(
        &mut state,
        r#"{"hook_event_name":"Stop","pending_async_questions":true}"#,
    );
    assert_eq!(
        state.terminals.activity.status_for(&tid),
        ActivityStatus::Blocked
    );

    // Answering starts a new turn and clears Blocked -> Working, then real Stop settles to Idle.
    send(&mut state, r#"{"hook_event_name":"UserPromptSubmit"}"#);
    assert_eq!(
        state.terminals.activity.status_for(&tid),
        ActivityStatus::Working
    );

    send(&mut state, r#"{"hook_event_name":"Stop"}"#);
    assert_eq!(
        state.terminals.activity.status_for(&tid),
        ActivityStatus::Idle
    );
    assert_eq!(state.terminals.activity.working_count(), 0);

    // Post-Stop event stamped `post_stop: true` never flips Idle back to Working.
    send(
        &mut state,
        r#"{"hook_event_name":"PreToolUse","tool_name":"read_file","tool_use_id":"ps1","post_stop":true}"#,
    );
    assert_eq!(
        state.terminals.activity.status_for(&tid),
        ActivityStatus::Idle
    );
    assert_eq!(state.terminals.activity.working_count(), 0);

    // Late async `ToolUseStart` arriving after `Stop` (even without `post_stop: true`)
    // never flips an already-Idle tab back to Working.
    send(
        &mut state,
        r#"{"hook_event_name":"ToolUseStart","tool_name":"read_file","tool_use_id":"late-1"}"#,
    );
    assert_eq!(
        state.terminals.activity.status_for(&tid),
        ActivityStatus::Idle
    );
    assert_eq!(state.terminals.activity.working_count(), 0);

    // 2. Post-Stop background observer (`goal-reminder`) runs tools and emits duplicate SubagentStop.
    // Must NEVER flip the Idle main tab back into Working or overwrite parent session_id.
    send(
        &mut state,
        r#"{"hook_event_name":"SubagentStart","subagent_id":"goal-reminder","child_session_id":"child-sess-99","session_id":"child-sess-99"}"#,
    );
    send(
        &mut state,
        r#"{"hook_event_name":"PreToolUse","tool_name":"read_file","tool_use_id":"su1","turn_id":"child-sess-99","session_id":"child-sess-99"}"#,
    );
    send(
        &mut state,
        r#"{"hook_event_name":"PostToolUse","tool_name":"read_file","tool_use_id":"su1","turn_id":"child-sess-99","session_id":"child-sess-99"}"#,
    );
    send(
        &mut state,
        r#"{"hook_event_name":"PreToolUse","tool_name":"submit_reminder_decision","tool_use_id":"su2","turn_id":"child-sess-99"}"#,
    );
    send(
        &mut state,
        r#"{"hook_event_name":"PostToolUse","tool_name":"submit_reminder_decision","tool_use_id":"su2","turn_id":"child-sess-99"}"#,
    );
    send(
        &mut state,
        r#"{"hook_event_name":"SubagentStop","subagent_id":"goal-reminder","child_session_id":"child-sess-99"}"#,
    );
    send(
        &mut state,
        r#"{"hook_event_name":"SubagentStop","subagent_id":"goal-reminder","child_session_id":"child-sess-99"}"#,
    );
    assert_eq!(
        state.terminals.activity.status_for(&tid),
        ActivityStatus::Idle
    );
    assert_eq!(state.terminals.activity.working_count(), 0);
    let tab = state.terminals.tabs.iter().find(|t| t.id == tid).unwrap();
    assert!(tab.active_subagent_ids.is_empty());
    assert!(matches!(
        &tab.kind,
        TerminalTabKind::ExternalCli { session_id, .. } if session_id.as_deref() == Some("parent-sess-1")
    ));

    // 3. Interrupt during an active turn settles cleanly to Idle with last_interrupted = true.
    send(&mut state, r#"{"hook_event_name":"UserPromptSubmit"}"#);
    assert_eq!(
        state.terminals.activity.status_for(&tid),
        ActivityStatus::Working
    );
    send(&mut state, r#"{"hook_event_name":"Interrupt"}"#);
    let act = state.terminals.activity.activity_for(&tid).unwrap();
    assert_eq!(act.status, ActivityStatus::Idle);
    assert!(act.last_interrupted);
    assert!(act.last_failure.is_none());
    assert_eq!(state.terminals.activity.working_count(), 0);

    let _ = fs::remove_dir_all(&data_dir);
}

#[test]
fn cli_handoff_validates_payload_and_dispatches_targets() {
    use selt_runtime::cli_server::PendingCliCommand;
    use serde_json::json;
    use std::sync::mpsc;

    let data_dir = temp_dir("cli-handoff");
    let mut state = AppState::with_data_dir(data_dir.clone());

    let (tx, rx) = mpsc::channel();
    state.handle_cli_command(PendingCliCommand {
        command: json!({ "type": "handoff", "prompt": "   " }),
        reply_tx: tx,
    });
    let resp = rx.recv().unwrap();
    assert!(!resp.ok);
    assert!(resp.error.unwrap_or_default().contains("prompt"));

    let (tx2, rx2) = mpsc::channel();
    state.handle_cli_command(PendingCliCommand {
        command: json!({ "type": "handoff", "target": "unknown_cli", "prompt": "hello" }),
        reply_tx: tx2,
    });
    let resp2 = rx2.recv().unwrap();
    assert!(!resp2.ok);
    assert!(resp2.error.unwrap_or_default().contains("Unsupported"));

    // End-to-end PTY handoff spawn verifying env propagation, focus control, and project isolation.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;

        let proj_a = data_dir.join("proj-a");
        let proj_b = data_dir.join("proj-b");
        fs::create_dir_all(&proj_a).unwrap();
        fs::create_dir_all(&proj_b).unwrap();
        state.open_project_dir(&proj_a).unwrap();
        let proj_a_key = state.active_project_key();
        state.open_project_dir(&proj_b).unwrap();
        let proj_b_key = state.active_project_key();
        assert_ne!(proj_a_key, proj_b_key);

        let dump_file = data_dir.join("handoff-env.txt");
        let dump_tmp = data_dir.join("handoff-env.tmp");
        let mock_agent = data_dir.join("mock-selt-agent.sh");
        fs::write(
            &mock_agent,
            format!(
                "#!/bin/sh\nprintf 'PROV=%s\\nMODEL=%s\\nEFF=%s\\nPROMPT=%s\\nSFILE=%s\\n' \"$SELT_CORE_PROVIDER\" \"$SELT_CORE_MODEL\" \"$SELT_CORE_EFFORT\" \"$SELT_INITIAL_PROMPT\" \"$SELT_CORE_SESSION_FILE\" > '{}' && mv '{}' '{}'\n",
                dump_tmp.display(),
                dump_tmp.display(),
                dump_file.display()
            ),
        )
        .unwrap();
        let mut perms = fs::metadata(&mock_agent).unwrap().permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&mock_agent, perms).unwrap();

        // 1. Background-project handoff (proj_a while proj_b is active): stays isolated to proj_a.
        let prev_active = state.terminals.active;
        let (bg_tid, bg_sid) = state
            .spawn_core_agent_with_bin(
                mock_agent.clone(),
                Some(proj_a.clone()),
                Some(proj_a_key.clone()),
                None,
                None,
                None,
                Some("openai".into()),
                Some("gpt-5.4".into()),
                Some("high".into()),
                Some("Finish PKCE handoff".into()),
                Some("PKCE Handoff".into()),
                true,
                false,
            )
            .expect("background handoff spawn");
        assert_eq!(state.terminals.active, prev_active);
        let bg_tab = state
            .terminals
            .tabs
            .iter()
            .find(|t| t.id == bg_tid)
            .unwrap();
        assert_eq!(bg_tab.project_key, proj_a_key);
        assert_eq!(bg_tab.title, "PKCE Handoff");
        assert!(!bg_sid.is_empty());

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
        while !dump_file.is_file() && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(25));
        }
        let dumped = fs::read_to_string(&dump_file).expect("mock agent env dump");
        assert!(dumped.contains("PROV=openai"), "got: {dumped}");
        assert!(dumped.contains("MODEL=gpt-5.4"), "got: {dumped}");
        assert!(dumped.contains("EFF=high"), "got: {dumped}");
        assert!(
            dumped.contains("PROMPT=Finish PKCE handoff"),
            "got: {dumped}"
        );
        assert!(
            dumped.contains(&proj_a_key),
            "expected proj_a session dir, got: {dumped}"
        );

        // 2. Active-project handoff with focus=true focuses new tab; focus=false preserves it.
        let (fg_tid, _) = state
            .spawn_core_agent_with_bin(
                mock_agent.clone(),
                Some(proj_b.clone()),
                Some(proj_b_key.clone()),
                None,
                None,
                None,
                Some("anthropic".into()),
                Some("claude-opus-4-6".into()),
                Some("medium".into()),
                Some("Continue active project".into()),
                Some("Active Handoff".into()),
                true,
                false,
            )
            .expect("foreground handoff spawn");
        let fg_idx = state
            .terminals
            .tabs
            .iter()
            .position(|t| t.id == fg_tid)
            .unwrap();
        assert_eq!(state.terminals.active, Some(fg_idx));

        let (no_focus_tid, _) = state
            .spawn_core_agent_with_bin(
                mock_agent,
                Some(proj_b),
                Some(proj_b_key),
                None,
                None,
                None,
                None,
                None,
                None,
                Some("Background tab in active project".into()),
                Some("Quiet Tab".into()),
                false,
                false,
            )
            .expect("focus=false handoff spawn");
        assert_ne!(no_focus_tid, fg_tid);
        assert_eq!(state.terminals.active, Some(fg_idx));
    }

    let _ = fs::remove_dir_all(&data_dir);
}

#[test]
fn cli_secret_broker_keeps_secrets_blind_across_env_auth_and_exec() {
    use selt_agent::auth::{AuthReadResult, AuthStore, StoredCredential};
    use selt_runtime::cli_server::PendingCliCommand;
    use serde_json::json;
    use std::sync::mpsc;

    let data_dir = temp_dir("cli-secret-data");
    let proj_dir = temp_dir("cli-secret-proj");
    fs::write(proj_dir.join(".gitignore"), ".env*\n").unwrap();
    fs::write(proj_dir.join(".env.local"), "# existing\nPORT=3000\n").unwrap();

    let mut state = AppState::with_data_dir(data_dir.clone());
    state.open_project_dir(&proj_dir).unwrap();

    let raw_stripe = "selt_test_51BlindSecretValue99887766";
    let meta = state
        .secret_vault
        .store("Stripe test key", "preview", raw_stripe, 1_000)
        .unwrap();

    // 1. `list` returns metadata ONLY — never the raw secret.
    let (tx, rx) = mpsc::channel();
    state.handle_cli_command(PendingCliCommand {
        command: json!({ "type": "secret", "action": "list" }),
        reply_tx: tx,
    });
    let list_resp = rx.recv().unwrap();
    assert!(list_resp.ok);
    let list_json = serde_json::to_string(&list_resp.data).unwrap();
    assert!(list_json.contains(&meta.handle));
    assert!(!list_json.contains(raw_stripe));

    // 2. `set_env` writes the raw secret to `.env.local` (preserving PORT=3000) without echoing it.
    let (tx, rx) = mpsc::channel();
    state.handle_cli_command(PendingCliCommand {
        command: json!({
            "type": "secret",
            "action": "set_env",
            "handle": meta.handle,
            "key": "STRIPE_SECRET_KEY",
            "file": ".env.local",
            "cwd": proj_dir.to_string_lossy(),
        }),
        reply_tx: tx,
    });
    let env_resp = rx.recv().unwrap();
    assert!(env_resp.ok, "set_env failed: {:?}", env_resp.error);
    assert!(
        !env_resp
            .message
            .as_deref()
            .unwrap_or("")
            .contains(raw_stripe)
    );
    let env_disk = fs::read_to_string(proj_dir.join(".env.local")).unwrap();
    assert!(env_disk.contains("PORT=3000"));
    assert!(env_disk.contains(&format!("STRIPE_SECRET_KEY={raw_stripe}")));

    // 3. `save_provider_key` writes directly into temp auth.json (never host ~/.selt/agent!).
    let auth_path = data_dir.join("auth.json");
    let auth_resp =
        state.save_secret_provider_key_to(&meta.handle, "opencode-go", auth_path.clone());
    assert!(
        auth_resp.ok,
        "save_provider_key failed: {:?}",
        auth_resp.error
    );
    assert!(
        !auth_resp
            .message
            .as_deref()
            .unwrap_or("")
            .contains(raw_stripe)
    );
    let AuthReadResult::Ok(map) = AuthStore::new(auth_path).read() else {
        panic!("expected valid temp auth.json");
    };
    assert!(matches!(
        StoredCredential::parse(map.get("opencode-go").unwrap()),
        Some(StoredCredential::ApiKey { ref key, .. }) if key == raw_stripe
    ));

    // 4. `exec` injects the real secret into child env while scrubbing raw AND base64 leaks from stdout/stderr.
    let (tx, rx) = mpsc::channel();
    state.handle_cli_command(PendingCliCommand {
        command: json!({
            "type": "secret",
            "action": "exec",
            "command": "printf 'len=%d raw=%s b64=%s\\n' \"${#STRIPE_SECRET_KEY}\" \"$STRIPE_SECRET_KEY\" \"$(printf '%s' \"$STRIPE_SECRET_KEY\" | base64)\"; printf 'err=%s\\n' \"$STRIPE_SECRET_KEY\" >&2",
            "env": { "STRIPE_SECRET_KEY": meta.handle },
            "cwd": proj_dir.to_string_lossy(),
            "timeout_s": 10,
        }),
        reply_tx: tx,
    });
    let exec_resp = rx.recv_timeout(Duration::from_secs(10)).unwrap();
    assert!(exec_resp.ok, "secret exec failed: {:?}", exec_resp.error);
    let combined = format!(
        "{}\n{}",
        exec_resp.message.as_deref().unwrap_or(""),
        serde_json::to_string(&exec_resp.data).unwrap_or_default()
    );
    assert!(
        combined.contains(&format!("len={}", raw_stripe.len())),
        "child process must receive real secret env var, got: {combined}"
    );
    assert!(
        !combined.contains(raw_stripe),
        "raw secret must NEVER leak in exec output: {combined}"
    );
    assert!(
        combined.contains(&format!("[REDACTED:{}]", meta.handle)),
        "expected redaction marker in exec output: {combined}"
    );

    // 5. Generic `capture_env` -> `write_file` -> `replace_in_file` work blindly for ANY file format.
    let (tx, rx) = mpsc::channel();
    state.handle_cli_command(PendingCliCommand {
        command: json!({
            "type": "secret",
            "action": "capture_env",
            "file": ".env.local",
            "key": "STRIPE_SECRET_KEY",
            "cwd": proj_dir.to_string_lossy(),
        }),
        reply_tx: tx,
    });
    let cap_env_resp = rx.recv().unwrap();
    assert!(
        cap_env_resp.ok,
        "capture_env failed: {:?}",
        cap_env_resp.error
    );
    let cap_token = cap_env_resp
        .data
        .as_ref()
        .and_then(|d| d.get("token"))
        .and_then(|v| v.as_str())
        .unwrap()
        .to_string();
    assert!(
        !cap_env_resp
            .message
            .as_deref()
            .unwrap_or("")
            .contains(raw_stripe)
    );

    let (tx, rx) = mpsc::channel();
    state.handle_cli_command(PendingCliCommand {
        command: json!({
            "type": "secret",
            "action": "write_file",
            "file": "config/local.toml",
            "content": format!("api_token = \"{cap_token}\"\nother = \"PLACEHOLDER\"\n"),
            "cwd": proj_dir.to_string_lossy(),
        }),
        reply_tx: tx,
    });
    let wr_resp = rx.recv().unwrap();
    assert!(wr_resp.ok, "write_file failed: {:?}", wr_resp.error);
    assert!(
        !wr_resp
            .message
            .as_deref()
            .unwrap_or("")
            .contains(raw_stripe)
    );

    let (tx, rx) = mpsc::channel();
    state.handle_cli_command(PendingCliCommand {
        command: json!({
            "type": "secret",
            "action": "replace_in_file",
            "file": "config/local.toml",
            "target": "PLACEHOLDER",
            "replacement": cap_token,
            "cwd": proj_dir.to_string_lossy(),
        }),
        reply_tx: tx,
    });
    let rep_resp = rx.recv().unwrap();
    assert!(rep_resp.ok, "replace_in_file failed: {:?}", rep_resp.error);
    let toml_disk = fs::read_to_string(proj_dir.join("config/local.toml")).unwrap();
    assert_eq!(
        toml_disk,
        format!("api_token = \"{raw_stripe}\"\nother = \"{raw_stripe}\"\n")
    );

    // 6. `copy_to_clipboard` queues copy cleanly, and `clear` wipes the RAM vault.
    let (tx, rx) = mpsc::channel();
    state.handle_cli_command(PendingCliCommand {
        command: json!({
            "type": "secret",
            "action": "copy_to_clipboard",
            "handle": meta.handle,
        }),
        reply_tx: tx,
    });
    assert!(rx.recv().unwrap().ok);
    assert_eq!(state.pending_secret_clipboard_writes.len(), 1);
    assert_eq!(state.pending_secret_clipboard_writes[0], raw_stripe);

    let (tx, rx) = mpsc::channel();
    state.handle_cli_command(PendingCliCommand {
        command: json!({ "type": "secret", "action": "clear" }),
        reply_tx: tx,
    });
    assert!(rx.recv().unwrap().ok);
    assert!(state.secret_vault.is_empty());

    let _ = fs::remove_dir_all(&data_dir);
    let _ = fs::remove_dir_all(&proj_dir);
}

#[cfg(unix)]
#[test]
fn background_handoff_persists_to_target_roster_and_merges_with_unrestored_tabs() {
    use selt_runtime::roster::{RosterTerminalType, TerminalRosterEntry};
    use std::os::unix::fs::PermissionsExt as _;

    let data_dir = temp_dir("bg-handoff-roster-data");
    let proj_a = data_dir.join("proj-a");
    let proj_b = data_dir.join("proj-b");
    fs::create_dir_all(&proj_a).unwrap();
    fs::create_dir_all(&proj_b).unwrap();

    let mock_agent = data_dir.join("mock-agent.sh");
    fs::write(&mock_agent, "#!/bin/sh\nsleep 1\n").unwrap();
    let mut perms = fs::metadata(&mock_agent).unwrap().permissions();
    perms.set_mode(0o755);
    fs::set_permissions(&mock_agent, perms).unwrap();

    let mut state = AppState::with_data_dir(data_dir.clone());
    state.open_project_dir(&proj_a).unwrap();
    let proj_a_key = state.active_project_key();
    state.open_project_dir(&proj_b).unwrap();
    let proj_b_key = state.active_project_key();
    assert_ne!(proj_a_key, proj_b_key);

    // Seed an existing saved roster entry for `proj_a` (not restored into memory yet).
    let existing_entry = TerminalRosterEntry {
        id: "term-1".into(),
        kind: RosterTerminalType::Shell,
        engine: None,
        shell: Some("/bin/sh".into()),
        cli: None,
        cwd: Some(proj_a.to_string_lossy().into_owned()),
        session_id: None,
        cli_session: None,
        model: None,
        session_file: None,
        title: Some("Existing Shell".into()),
        custom_title: true,
    };
    state
        .roster
        .save(&proj_a_key, std::slice::from_ref(&existing_entry))
        .unwrap();

    // Seed a saved roster entry for General Workspace (`__general__`).
    let general_entry = TerminalRosterEntry {
        id: "term-1".into(),
        kind: RosterTerminalType::Shell,
        engine: None,
        shell: Some("/bin/sh".into()),
        cli: None,
        cwd: Some(data_dir.to_string_lossy().into_owned()),
        session_id: None,
        cli_session: None,
        model: None,
        session_file: None,
        title: Some("General Shell".into()),
        custom_title: true,
    };
    state
        .roster
        .save(
            crate::unsaved::GENERAL_WORKSPACE_KEY,
            std::slice::from_ref(&general_entry),
        )
        .unwrap();

    // Spawn a background-project agent handoff into `proj_a` while `proj_b` is active,
    // using an isolated `session_file` under `data_dir` (never host `~/.selt`).
    let isolated_session_file = data_dir
        .join("agent-sessions")
        .join(&proj_a_key)
        .join("bg-sess-1")
        .join("current")
        .join("session.jsonl");
    let (bg_tid, bg_sid) = state
        .spawn_core_agent_with_bin(
            mock_agent,
            Some(proj_a.clone()),
            Some(proj_a_key.clone()),
            None,
            Some("bg-sess-1".into()),
            Some(isolated_session_file),
            Some("openai".into()),
            Some("gpt-5.4".into()),
            Some("medium".into()),
            Some("Work on proj_a".into()),
            Some("BG Handoff".into()),
            true,
            true,
        )
        .expect("background handoff spawn");
    assert_eq!(bg_sid, "bg-sess-1");

    // Both the pre-existing unrestored entry and the new handoff entry must be persisted
    // with distinct `term-N` IDs so `parse_terminal_roster` keeps both.
    let saved = state.roster.load(&proj_a_key).entries;
    assert_eq!(saved.len(), 2, "expected merged roster, got: {saved:?}");
    assert_ne!(saved[0].id, saved[1].id);
    assert!(
        saved
            .iter()
            .any(|e| e.title.as_deref() == Some("Existing Shell"))
    );
    assert!(
        saved
            .iter()
            .any(|e| e.session_id.as_deref() == Some("bg-sess-1")
                && e.title.as_deref() == Some("BG Handoff"))
    );

    // Switching to `proj_a` restores `Existing Shell` alongside the live handoff tab
    // without duplicating the live handoff tab.
    state.select_project_index(0);
    let proj_a_tabs: Vec<_> = state
        .terminals
        .tabs
        .iter()
        .filter(|t| t.project_key == proj_a_key)
        .collect();
    assert_eq!(proj_a_tabs.len(), 2);
    assert_eq!(
        proj_a_tabs.iter().filter(|t| t.id == bg_tid).count(),
        1,
        "live handoff tab must not be duplicated on restore"
    );
    assert!(
        proj_a_tabs.iter().any(|t| t.title == "Existing Shell"),
        "existing saved tab must still restore when a background handoff tab is already live"
    );

    // Switching to General Workspace restores `__general__`'s saved roster.
    state.select_general_workspace();
    assert!(state.terminals.tabs.iter().any(|t| {
        t.project_key == crate::unsaved::GENERAL_WORKSPACE_KEY && t.title == "General Shell"
    }));

    let _ = fs::remove_dir_all(&data_dir);
}

#[test]
fn general_workspace_fallback_cwd_avoids_filesystem_root() {
    use std::path::PathBuf;

    let home = temp_dir("general-cwd-home");
    let proj = temp_dir("general-cwd-proj");

    // macOS .app bundles launched from Finder/Dock inherit current_dir() == "/".
    let root = PathBuf::from("/");
    assert_eq!(
        crate::app::resolve_fallback_terminal_cwd(Some(root), Some(home.clone())),
        home,
        "filesystem root must fall back to HOME"
    );

    // Launching from a real non-root directory (e.g. CLI) preserves that directory.
    assert_eq!(
        crate::app::resolve_fallback_terminal_cwd(Some(proj.clone()), Some(home.clone())),
        proj,
        "non-root working directory should be preserved"
    );

    // Missing current_dir falls back to HOME.
    assert_eq!(
        crate::app::resolve_fallback_terminal_cwd(None, Some(home.clone())),
        home
    );

    let _ = fs::remove_dir_all(&home);
    let _ = fs::remove_dir_all(&proj);
}
