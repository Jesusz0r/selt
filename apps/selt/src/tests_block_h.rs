use std::fs;
use std::io::{Read, Write};
use std::net::TcpStream;
use std::time::Duration;

use selt_terminal::state::TerminalTabKind;

use crate::app::{ActiveModal, AppState};
use crate::tests::{temp_dir, test_runtime_with};

#[test]
fn settings_remote_companion_starts_pairs_receives_prompt_and_revokes() {
    let data_dir = temp_dir("block-h-comp-data");
    let proj_dir = temp_dir("block-h-comp-proj");
    fs::create_dir_all(&proj_dir).unwrap();

    let mut state = AppState::with_data_dir(data_dir.clone());
    state.open_project_dir(&proj_dir).unwrap();
    let tid = state.terminals.seed_demo_tab("agent", b"ready\r\n");
    if let Some(tab) = state.terminals.tabs.iter_mut().find(|t| t.id == tid) {
        tab.kind = TerminalTabKind::Agent {
            session_id: None,
            session_file: None,
        };
    }
    let shell_tid = state.terminals.seed_demo_tab("shell", b"$ ");
    state.set_active_modal(ActiveModal::Settings);

    let mut rt = test_runtime_with(state);
    rt.frame(1.0 / 60.0);

    // Open Settings -> Remote tab.
    rt.click("settings-tab-remote");
    rt.frame(1.0 / 60.0);
    assert!(rt.presented("settings-remote-tab").is_some());
    assert!(!rt.state.mcp_ui.companion.status.running);

    // Start Remote Companion and generate a single-use pairing code.
    rt.click("companion-toggle-btn");
    rt.frame(1.0 / 60.0);
    assert!(rt.state.mcp_ui.companion.status.running);

    rt.click("companion-pair-btn");
    rt.frame(1.0 / 60.0);
    assert!(rt.presented("companion-pairing-code").is_some());

    let (addr, url, code) = {
        let srv = rt.state.mcp_ui.companion.server.as_ref().unwrap();
        let st = srv.status();
        (srv.addr(), srv.url(), st.pairing.unwrap().code)
    };

    // Exchange pairing code over HTTP and send a remote prompt.
    let pair_body = format!("{{\"code\":\"{code}\"}}");
    let mut s1 = TcpStream::connect(addr).unwrap();
    s1.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
    s1.write_all(
        format!(
            "POST /api/pair HTTP/1.1\r\nHost: localhost\r\nOrigin: {url}\r\nContent-Length: {}\r\n\r\n{pair_body}",
            pair_body.len()
        )
        .as_bytes(),
    )
    .unwrap();
    let mut resp1 = String::new();
    let _ = s1.read_to_string(&mut resp1);
    assert!(resp1.starts_with("HTTP/1.1 200"));
    let cookie = resp1
        .lines()
        .find(|l| l.to_ascii_lowercase().starts_with("set-cookie:"))
        .unwrap()
        .split_once(':')
        .unwrap()
        .1
        .trim()
        .split(';')
        .next()
        .unwrap()
        .to_string();

    let prompt_body = format!("{{\"terminalId\":\"{tid}\",\"text\":\"summarize git status\"}}");
    let mut s2 = TcpStream::connect(addr).unwrap();
    s2.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
    s2.write_all(
        format!(
            "POST /api/prompt HTTP/1.1\r\nHost: localhost\r\nOrigin: {url}\r\nCookie: {cookie}\r\nContent-Length: {}\r\n\r\n{prompt_body}",
            prompt_body.len()
        )
        .as_bytes(),
    )
    .unwrap();
    let mut resp2 = String::new();
    let _ = s2.read_to_string(&mut resp2);
    assert!(resp2.starts_with("HTTP/1.1 200"));

    // Poll companion server in app state -> prompt arrives cleanly for Agent tab.
    assert!(rt.state.poll_companion_server());
    assert_eq!(
        rt.state.last_preview_draft.as_deref(),
        Some("summarize git status")
    );
    assert_eq!(rt.state.mcp_ui.companion.status.active_sessions, 1);

    // Sending a remote prompt targeting an interactive Shell tab must be rejected.
    let shell_body = format!("{{\"terminalId\":\"{shell_tid}\",\"text\":\"rm -rf /tmp/nope\"}}");
    let mut s3 = TcpStream::connect(addr).unwrap();
    s3.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
    s3.write_all(
        format!(
            "POST /api/prompt HTTP/1.1\r\nHost: localhost\r\nOrigin: {url}\r\nCookie: {cookie}\r\nContent-Length: {}\r\n\r\n{shell_body}",
            shell_body.len()
        )
        .as_bytes(),
    )
    .unwrap();
    let mut resp3 = String::new();
    let _ = s3.read_to_string(&mut resp3);
    assert!(rt.state.poll_companion_server());
    assert_eq!(
        rt.state.last_preview_draft.as_deref(),
        Some("summarize git status"),
        "remote companion must reject SendPrompt targeting Shell tabs"
    );
    assert!(
        rt.state
            .stacked_toasts
            .iter()
            .any(|t| t.message.contains("agent tabs only")),
        "expected rejection toast, got {:?}",
        rt.state.stacked_toasts
    );

    // Revoke all sessions & stop server via Settings UI buttons.
    rt.frame(1.0 / 60.0);
    rt.click("companion-revoke-btn");
    rt.frame(1.0 / 60.0);
    assert_eq!(rt.state.mcp_ui.companion.status.active_sessions, 0);

    rt.click("companion-toggle-btn");
    rt.frame(1.0 / 60.0);
    assert!(!rt.state.mcp_ui.companion.status.running);

    // Switching to Tunnel (HTTPS) mode persists preference and shows the on-demand
    // cloudflared installer card whenever cloudflared is unavailable.
    rt.click("companion-bind-tunnel");
    rt.frame(1.0 / 60.0);
    assert_eq!(
        rt.state.mcp_ui.companion.bind_mode,
        selt_runtime::companion::CompanionBindMode::Tunnel
    );
    assert_eq!(
        rt.state.prefs.companion_bind_mode,
        selt_shared::preferences::CompanionBindMode::Tunnel
    );
    rt.update(|s, _| {
        s.mcp_ui.companion.cloudflared_available = false;
    });
    rt.frame(1.0 / 60.0);
    assert!(rt.presented("companion-cloudflared-install").is_some());
    assert!(rt.presented("companion-install-cloudflared-btn").is_some());

    // When a shareable remote URL is ready, the QR card renders cached Pixels cleanly.
    rt.update(|s, _| {
        s.mcp_ui.companion.cloudflared_available = true;
        let url = "https://selt-demo-77.trycloudflare.com".to_string();
        let (w, h, rgba) = crate::qr_code::qr_to_rgba(&url, 4).unwrap();
        s.mcp_ui.companion.qr_url = Some(url);
        s.mcp_ui.companion.qr_pixels = Some(rune::Pixels::from_rgba(w, h, rgba));
    });
    rt.frame(1.0 / 60.0);
    assert!(rt.presented("companion-qr-card").is_some());
    assert!(rt.presented("companion-qr-image").is_some());

    let _ = fs::remove_dir_all(&data_dir);
    let _ = fs::remove_dir_all(&proj_dir);
}

#[test]
fn companion_send_prompt_rejects_shell_tab_and_allows_agent_tab() {
    use selt_runtime::companion::CompanionCommand;

    let data_dir = temp_dir("block-h-shell-guard-data");
    let proj_dir = temp_dir("block-h-shell-guard-proj");
    fs::create_dir_all(&proj_dir).unwrap();

    let mut state = AppState::with_data_dir(data_dir.clone());
    state.open_project_dir(&proj_dir).unwrap();
    let agent_tid = state.terminals.seed_demo_tab("agent", b"ready\r\n");
    if let Some(tab) = state.terminals.tabs.iter_mut().find(|t| t.id == agent_tid) {
        tab.kind = TerminalTabKind::Agent {
            session_id: None,
            session_file: None,
        };
    }
    let shell_tid = state.terminals.seed_demo_tab("shell", b"$ ");

    // Shell tab MUST be rejected for both SendPrompt and Interrupt.
    assert!(state.apply_companion_command(CompanionCommand::SendPrompt {
        terminal_id: shell_tid.clone(),
        text: "rm -rf /tmp/nope".into(),
    }));
    assert!(state.last_preview_draft.is_none());
    assert!(
        state
            .stacked_toasts
            .iter()
            .any(|t| t.message.contains("agent tabs only"))
    );
    assert!(state.apply_companion_command(CompanionCommand::Interrupt {
        terminal_id: shell_tid.clone(),
    }));
    assert!(
        state
            .stacked_toasts
            .iter()
            .any(|t| t.message.contains("Rejected remote interrupt"))
    );

    // Agent tab MUST succeed for both SendPrompt and Interrupt.
    assert!(state.apply_companion_command(CompanionCommand::SendPrompt {
        terminal_id: agent_tid.clone(),
        text: "summarize diff".into(),
    }));
    assert_eq!(state.last_preview_draft.as_deref(), Some("summarize diff"));
    assert!(state.apply_companion_command(CompanionCommand::Interrupt {
        terminal_id: agent_tid,
    }));

    let _ = fs::remove_dir_all(&data_dir);
    let _ = fs::remove_dir_all(&proj_dir);
}
