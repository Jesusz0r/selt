use std::fs;

use crate::app::AppState;
use crate::palette::PaletteMode;
use crate::tests::{temp_dir, test_runtime_with};

#[test]
fn session_search_palette_lists_filters_and_resumes_past_core_sessions() {
    let data_dir = temp_dir("sess-ui-data");
    let proj_dir = temp_dir("sess-ui-proj");
    fs::write(proj_dir.join("README.md"), "# Demo\n").unwrap();

    let mut state = AppState::with_data_dir(data_dir.clone());
    state.open_project_dir(&proj_dir).unwrap();
    let proj_key = state.active_project_key();

    // Seed isolated project sessions under `data_dir/agent-sessions/<proj_key>`.
    let sessions_root = data_dir.join("agent-sessions").join(&proj_key);
    let s1 = sessions_root.join("sess-oauth").join("current");
    let s2 = sessions_root.join("sess-layout").join("current");
    let s3_dir = sessions_root.join("sess-billing");
    let s3 = s3_dir.join("current");
    fs::create_dir_all(&s1).unwrap();
    fs::create_dir_all(&s2).unwrap();
    fs::create_dir_all(&s3).unwrap();
    fs::write(
        s1.join("session.jsonl"),
        "{\"storageSeq\":1,\"message\":{\"role\":\"user\",\"content\":\"Fix OAuth PKCE refresh\"}}\n",
    )
    .unwrap();
    fs::write(
        s2.join("session.jsonl"),
        "{\"storageSeq\":1,\"message\":{\"role\":\"user\",\"content\":\"Tune Rune grid layout\"}}\n",
    )
    .unwrap();
    fs::write(
        s3.join("session.jsonl"),
        "{\"storageSeq\":1,\"message\":{\"role\":\"user\",\"content\":\"Verify webhook HMAC signature\"}}\n",
    )
    .unwrap();
    selt_shared::session_meta::write_session_meta(
        &s3_dir,
        &selt_shared::session_meta::SessionMeta {
            name: "Stripe Billing Audit".to_string(),
            custom: true,
        },
    )
    .unwrap();

    let mut rt = test_runtime_with(state);
    rt.update(|s, tx| s.run_command("session-search", tx));
    rt.frame(1.0 / 60.0);

    assert!(rt.state.palette.open);
    assert_eq!(rt.state.palette.mode, PaletteMode::Sessions);
    assert!(rt.find("palette-session-0").is_some());
    assert!(rt.find("palette-session-1").is_some());
    assert!(rt.find("palette-session-2").is_some());

    // Filter to `"pkce"` -> narrows to `sess-oauth` with derived title.
    rt.update(|s, _| {
        s.palette.query.text = "pkce".into();
        let root = s.active_root();
        s.palette.refresh_results(root.as_deref());
    });
    rt.frame(1.0 / 60.0);
    assert_eq!(rt.state.palette.session_matches.len(), 1);
    assert_eq!(rt.state.palette.session_matches[0].session_id, "sess-oauth");
    assert_eq!(
        rt.state.palette.session_matches[0].title.as_deref(),
        Some("Fix OAuth PKCE refresh")
    );
    assert!(rt.find("palette-session-0").is_some());
    assert!(rt.find("palette-session-1").is_none());

    // Clicking the hit closes the palette and focuses the terminal pane without chatter toasts.
    rt.click("palette-session-0");
    rt.frame(1.0 / 60.0);
    assert!(!rt.state.palette.open);
    assert!(rt.state.show_terminal);
    assert_eq!(rt.state.active_pane, crate::app::ActivePane::Terminal);
    assert!(rt.state.stacked_toasts.is_empty());

    // Searching by custom session name matches even though "billing" isn't in message text.
    rt.update(|s, tx| {
        s.run_command("session-search", tx);
        s.palette.query.text = "billing".into();
        let root = s.active_root();
        s.palette.refresh_results(root.as_deref());
    });
    rt.frame(1.0 / 60.0);
    assert_eq!(rt.state.palette.session_matches.len(), 1);
    assert_eq!(
        rt.state.palette.session_matches[0].title.as_deref(),
        Some("Stripe Billing Audit")
    );
    rt.click("palette-session-0");
    rt.frame(1.0 / 60.0);
    assert!(!rt.state.palette.open);
    assert!(rt.state.show_terminal);
    assert_eq!(rt.state.active_pane, crate::app::ActivePane::Terminal);
    assert!(rt.state.stacked_toasts.is_empty());

    let _ = fs::remove_dir_all(&data_dir);
    let _ = fs::remove_dir_all(&proj_dir);
}

#[test]
fn terminal_tab_inline_rename_context_menu_sidecar_title_and_roster_persistence() {
    let data_dir = temp_dir("sess-rename-data");
    let proj_dir = temp_dir("sess-rename-proj");
    fs::write(proj_dir.join("README.md"), "# Demo\n").unwrap();

    let mut state = AppState::with_data_dir(data_dir.clone());
    state.open_project_dir(&proj_dir).unwrap();
    let proj_key = state.active_project_key();

    // Spawn a real shell tab so it persists to the roster, and attach a temp agent session file
    // to verify `meta.json` persistence without touching host `~/.selt`.
    let tid = state
        .terminals
        .spawn_shell_path(proj_dir.clone(), "/bin/sh".to_string())
        .unwrap();
    let bundle_dir = data_dir
        .join("agent-sessions")
        .join(&proj_key)
        .join("sess-ui-rename");
    let session_file = bundle_dir.join("current").join("session.jsonl");
    if let Some(tab) = state.terminals.tabs.iter_mut().find(|t| t.id == tid) {
        tab.title = "Session 1".to_string();
        tab.kind = selt_terminal::state::TerminalTabKind::Agent {
            session_id: Some("sess-ui-rename".to_string()),
            session_file: Some(session_file),
        };
    }

    let mut rt = test_runtime_with(state);
    rt.frame(1.0 / 60.0);

    // Double-click tab 0 -> opens inline rename input.
    let (tx_pos, ty_pos) = rt.find("terminal-tab-0").expect("terminal-tab-0");
    rt.pointer_down(tx_pos, ty_pos);
    rt.pointer_up(tx_pos, ty_pos);
    rt.pointer_down(tx_pos, ty_pos);
    rt.pointer_up(tx_pos, ty_pos);
    rt.frame(1.0 / 60.0);
    assert!(rt.state.terminals.tab_rename.is_open());
    assert!(rt.find("terminal-tab-rename-input").is_some());

    // Confirming unchanged "Session 1" does NOT lock `custom_title = true`.
    rt.click("terminal-tab-rename-confirm");
    rt.frame(1.0 / 60.0);
    assert!(!rt.state.terminals.tab_rename.is_open());
    assert_eq!(rt.state.terminals.tabs[0].title, "Session 1");
    assert!(!rt.state.terminals.tabs[0].custom_title);

    // Right-click tab 0 -> opens context menu with "Rename Session" and enters inline rename.
    let (tx_pos, ty_pos) = rt.find("terminal-tab-0").expect("terminal-tab-0");
    rt.secondary_down(tx_pos, ty_pos);
    rt.secondary_up(tx_pos, ty_pos);
    rt.frame(1.0 / 60.0);
    assert_eq!(
        rt.state
            .context_menu
            .as_ref()
            .and_then(|m| m.items.first())
            .map(|i| i.label.as_str()),
        Some("Rename Session")
    );
    rt.click("context-menu-item-0");
    rt.frame(1.0 / 60.0);
    assert!(rt.state.terminals.tab_rename.is_open());

    // Edit name and confirm via ✓ button.
    rt.update(|s, _| {
        s.terminals.tab_rename.edit.text = "Payments Refactor".to_string();
    });
    rt.click("terminal-tab-rename-confirm");
    rt.frame(1.0 / 60.0);
    assert!(!rt.state.terminals.tab_rename.is_open());
    assert_eq!(rt.state.terminals.tabs[0].title, "Payments Refactor");
    assert!(rt.state.terminals.tabs[0].custom_title);
    assert_eq!(
        selt_shared::session_meta::read_session_meta(&bundle_dir),
        Some(selt_shared::session_meta::SessionMeta {
            name: "Payments Refactor".to_string(),
            custom: true,
        })
    );

    // Roster file recorded the custom title.
    let loaded = rt.state.roster.load(&proj_key);
    assert_eq!(loaded.entries.len(), 1);
    assert_eq!(
        loaded.entries[0].title.as_deref(),
        Some("Payments Refactor")
    );
    assert!(loaded.entries[0].custom_title);

    // Command palette `rename-session` opens inline rename; cancel button closes without mutating.
    rt.update(|s, tx| s.run_command("rename-session", tx));
    rt.frame(1.0 / 60.0);
    assert!(rt.state.terminals.tab_rename.is_open());
    rt.update(|s, _| {
        s.terminals.tab_rename.edit.text = "Should Cancel".to_string();
    });
    rt.click("terminal-tab-rename-cancel");
    rt.frame(1.0 / 60.0);
    assert!(!rt.state.terminals.tab_rename.is_open());
    assert_eq!(rt.state.terminals.tabs[0].title, "Payments Refactor");

    // Opening a modal cancels an open inline tab rename.
    rt.update(|s, tx| {
        s.run_command("rename-session", tx);
        assert!(s.terminals.tab_rename.is_open());
        s.set_active_modal(crate::app::ActiveModal::Settings);
        assert!(!s.terminals.tab_rename.is_open());
        s.close_active_modal();
    });

    // Non-custom sidecar title does not overwrite custom title; custom sidecar title does.
    let tab_gen = rt.state.terminals.tabs[0].generation;
    rt.update(|s, _| {
        assert!(
            s.terminals
                .apply_tab_title(&tid, tab_gen, "Auto prompt title", false)
                .is_none()
        );
        assert_eq!(s.terminals.tabs[0].title, "Payments Refactor");
        assert!(
            s.terminals
                .apply_tab_title(&tid, tab_gen, "Renamed in TUI", true)
                .is_some()
        );
        assert_eq!(s.terminals.tabs[0].title, "Renamed in TUI");
    });

    // Shell tab rename survives save/restore in a fresh AppState.
    rt.update(|s, _| {
        let sh_id = s
            .terminals
            .spawn_shell_path(proj_dir.clone(), "/bin/sh".to_string())
            .unwrap();
        let sh_idx = s.terminals.tabs.iter().position(|t| t.id == sh_id).unwrap();
        s.terminals.tabs[sh_idx].title = "API server".to_string();
        s.terminals.tabs[sh_idx].custom_title = true;
        // Remove the agent tab (no selt-agent binary spawned here) before testing restore.
        s.terminals.close_tab(0);
        crate::terminal_chooser::save_active_roster(s);
    });

    let mut reopened = AppState::with_data_dir(data_dir.clone());
    reopened.open_project_dir(&proj_dir).unwrap();
    crate::terminal_chooser::restore_active_roster(&mut reopened);
    assert_eq!(reopened.terminals.tabs.len(), 1);
    assert_eq!(reopened.terminals.tabs[0].title, "API server");
    assert!(reopened.terminals.tabs[0].custom_title);

    let _ = fs::remove_dir_all(&data_dir);
    let _ = fs::remove_dir_all(&proj_dir);
}

#[test]
fn agent_settings_persists_per_tab_roster_model() {
    let data_dir = temp_dir("sess-model-roster-data");
    let proj_dir = temp_dir("sess-model-roster-proj");
    fs::write(proj_dir.join("README.md"), "# Demo\n").unwrap();

    let mut state = AppState::with_data_dir(data_dir.clone());
    state.open_project_dir(&proj_dir).unwrap();
    let proj_key = state.active_project_key();

    let tid_a = state
        .terminals
        .spawn_shell_path(proj_dir.clone(), "/bin/sh".to_string())
        .unwrap();
    let tid_b = state
        .terminals
        .spawn_shell_path(proj_dir.clone(), "/bin/sh".to_string())
        .unwrap();
    if let Some(tab) = state.terminals.tabs.iter_mut().find(|t| t.id == tid_a) {
        tab.kind = selt_terminal::state::TerminalTabKind::Agent {
            session_id: Some("sess-deepseek".to_string()),
            session_file: None,
        };
    }
    if let Some(tab) = state.terminals.tabs.iter_mut().find(|t| t.id == tid_b) {
        tab.kind = selt_terminal::state::TerminalTabKind::Agent {
            session_id: Some("sess-openai".to_string()),
            session_file: None,
        };
    }

    let ev_a = selt_runtime::sidecar::SidecarEvent {
        terminal_id: tid_a.clone(),
        generation: 1,
        kind: selt_runtime::sidecar::SidecarEventKind::AgentSettings {
            model: Some("opencode-go/deepseek-v3.2".to_string()),
            thinking_level: None,
            usage: None,
            usage_totals: None,
            permissions: None,
        },
    };
    state.terminals.activity.apply_sidecar_event(&ev_a);
    state.handle_sidecar_workflow_event(&ev_a);

    let ev_b = selt_runtime::sidecar::SidecarEvent {
        terminal_id: tid_b.clone(),
        generation: 1,
        kind: selt_runtime::sidecar::SidecarEventKind::AgentSettings {
            model: Some("openai/gpt-5.4".to_string()),
            thinking_level: None,
            usage: None,
            usage_totals: None,
            permissions: None,
        },
    };
    state.terminals.activity.apply_sidecar_event(&ev_b);
    state.handle_sidecar_workflow_event(&ev_b);

    let reopened = AppState::with_data_dir(data_dir.clone());
    let loaded = reopened.roster.load(&proj_key);
    assert_eq!(loaded.entries.len(), 2);
    let entry_a = loaded
        .entries
        .iter()
        .find(|e| e.session_id.as_deref() == Some("sess-deepseek"))
        .expect("sess-deepseek entry");
    let entry_b = loaded
        .entries
        .iter()
        .find(|e| e.session_id.as_deref() == Some("sess-openai"))
        .expect("sess-openai entry");
    assert_eq!(entry_a.model.as_deref(), Some("opencode-go/deepseek-v3.2"));
    assert_eq!(entry_b.model.as_deref(), Some("openai/gpt-5.4"));

    let _ = fs::remove_dir_all(&data_dir);
    let _ = fs::remove_dir_all(&proj_dir);
}
