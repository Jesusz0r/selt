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

    // Seed two isolated project sessions under `data_dir/agent-sessions/<proj_key>`.
    let sessions_root = data_dir.join("agent-sessions").join(&proj_key);
    let s1 = sessions_root.join("sess-oauth").join("current");
    let s2 = sessions_root.join("sess-layout").join("current");
    fs::create_dir_all(&s1).unwrap();
    fs::create_dir_all(&s2).unwrap();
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

    let mut rt = test_runtime_with(state);
    rt.update(|s, tx| s.run_command("session-search", tx));
    rt.frame(1.0 / 60.0);

    assert!(rt.state.palette.open);
    assert_eq!(rt.state.palette.mode, PaletteMode::Sessions);
    assert!(rt.find("palette-session-0").is_some());
    assert!(rt.find("palette-session-1").is_some());

    // Filter to `"pkce"` -> narrows to `sess-oauth`.
    rt.update(|s, _| {
        s.palette.query.text = "pkce".into();
        let root = s.active_root();
        s.palette.refresh_results(root.as_deref());
    });
    rt.frame(1.0 / 60.0);
    assert_eq!(rt.state.palette.session_matches.len(), 1);
    assert_eq!(rt.state.palette.session_matches[0].session_id, "sess-oauth");
    assert!(rt.find("palette-session-0").is_some());
    assert!(rt.find("palette-session-1").is_none());

    // Clicking the hit closes the palette and triggers session resume.
    rt.click("palette-session-0");
    rt.frame(1.0 / 60.0);
    assert!(!rt.state.palette.open);
    assert_eq!(
        rt.state.status_message.as_deref(),
        Some("Resuming session sess-oauth")
    );

    let _ = fs::remove_dir_all(&data_dir);
    let _ = fs::remove_dir_all(&proj_dir);
}
