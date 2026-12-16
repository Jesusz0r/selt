use std::fs;
use std::io::{Read, Write};
use std::net::TcpStream;
use std::time::Duration;

use crate::app::AppState;
use crate::tests::{temp_dir, test_runtime_with};

#[test]
fn settings_remote_companion_starts_pairs_receives_prompt_and_revokes() {
    let data_dir = temp_dir("block-h-comp-data");
    let proj_dir = temp_dir("block-h-comp-proj");
    fs::create_dir_all(&proj_dir).unwrap();

    let mut state = AppState::with_data_dir(data_dir.clone());
    state.open_project_dir(&proj_dir).unwrap();
    let tid = state.terminals.seed_demo_tab("agent", b"ready\r\n");
    state.settings_open = true;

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

    // Poll companion server in app state -> prompt arrives cleanly.
    assert!(rt.state.poll_companion_server());
    assert_eq!(
        rt.state.last_preview_draft.as_deref(),
        Some("summarize git status")
    );
    assert_eq!(rt.state.mcp_ui.companion.status.active_sessions, 1);

    // Revoke all sessions & stop server via Settings UI buttons.
    rt.frame(1.0 / 60.0);
    rt.click("companion-revoke-btn");
    rt.frame(1.0 / 60.0);
    assert_eq!(rt.state.mcp_ui.companion.status.active_sessions, 0);

    rt.click("companion-toggle-btn");
    rt.frame(1.0 / 60.0);
    assert!(!rt.state.mcp_ui.companion.status.running);

    let _ = fs::remove_dir_all(&data_dir);
    let _ = fs::remove_dir_all(&proj_dir);
}
