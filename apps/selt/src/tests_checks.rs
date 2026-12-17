use std::fs;
use std::time::{Duration, Instant};

use selt_runtime::verify::VerifyState;

use crate::app::{ActivePane, AppState, RightPane};
use crate::tests::{temp_dir, test_runtime_with};

#[test]
fn checks_panel_runs_verify_displays_report_invalidates_and_sends_to_terminal() {
    let data_dir = temp_dir("checks-ui-data");
    let proj_dir = temp_dir("checks-ui-proj");
    fs::write(proj_dir.join("Cargo.toml"), "[package]\nname=\"demo\"\n").unwrap();

    let mut state = AppState::with_data_dir(data_dir.clone());
    state.open_project_dir(&proj_dir).unwrap();
    let tid = state.terminals.seed_demo_tab("agent", b"ready\r\n");
    state.checks_ui.sandbox_offline = false;
    state.open_checks_panel();

    let mut rt = test_runtime_with(state);
    rt.frame(1.0 / 60.0);

    assert!(rt.find("checks-pane").is_some());
    assert_eq!(
        rt.state.checks_ui.detected_label.as_deref(),
        Some("cargo test")
    );
    assert_eq!(rt.state.verify.info_for(&tid).state, VerifyState::Untested);

    // Override with a fast deterministic command and click Run Verify.
    rt.update(|s, _| {
        s.checks_ui.custom_command.text = "echo verify-smoke-ok".into();
    });
    rt.frame(1.0 / 60.0);
    rt.click("checks-run-btn");
    rt.frame(1.0 / 60.0);

    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        if rt.state.verify.poll() {
            break;
        }
        std::thread::sleep(Duration::from_millis(15));
    }
    rt.frame(1.0 / 60.0);

    assert_eq!(rt.state.verify.info_for(&tid).state, VerifyState::Pass);
    assert!(rt.find("checks-report").is_some());

    // Send report to terminal captures formatted markdown draft.
    rt.click("checks-send-btn");
    rt.frame(1.0 / 60.0);
    let draft = rt.state.last_preview_draft.as_deref().unwrap_or("");
    assert!(draft.contains("PASSED"));
    assert!(draft.contains("verify-smoke-ok"));

    // Invalidating marks the verify result stale (`Outdated`).
    rt.update(|s, _| {
        s.verify.invalidate_all("workspace files modified");
    });
    rt.frame(1.0 / 60.0);
    assert_eq!(rt.state.verify.info_for(&tid).state, VerifyState::Stale);

    let _ = fs::remove_dir_all(&data_dir);
    let _ = fs::remove_dir_all(&proj_dir);
}

#[test]
fn right_pane_close_buttons_and_topbar_toggles_close_completely() {
    let data_dir = temp_dir("right-pane-close-data");
    let proj_dir = temp_dir("right-pane-close-proj");
    fs::write(proj_dir.join("README.md"), "# Demo\n").unwrap();

    let mut state = AppState::with_data_dir(data_dir.clone());
    state.open_project_dir(&proj_dir).unwrap();
    let _tid = state.terminals.seed_demo_tab("agent", b"ready\r\n");

    let mut rt = test_runtime_with(state);
    rt.frame(1.0 / 60.0);
    assert!(rt.presented("editor-pane").is_none());

    // Checks: opening must not show Editor active; clicking X closes the right pane completely.
    rt.update(|s, _| s.open_checks_panel());
    rt.frame(1.0 / 60.0);
    assert!(rt.find("checks-pane").is_some());
    assert_eq!(rt.state.right_pane, RightPane::Checks);
    rt.click("checks-back");
    rt.frame(1.0 / 60.0);
    assert!(rt.find("checks-pane").is_none());
    assert!(rt.find("editor-pane").is_none());
    assert_eq!(rt.state.right_pane, RightPane::None);
    assert_eq!(rt.state.active_pane, ActivePane::Terminal);

    // Plan Board: clicking X closes completely.
    rt.update(|s, _| s.open_plan_board_panel());
    rt.frame(1.0 / 60.0);
    assert!(rt.find("plan-board-pane").is_some());
    rt.click("plan-back");
    rt.frame(1.0 / 60.0);
    assert!(rt.find("plan-board-pane").is_none());
    assert!(rt.find("editor-pane").is_none());
    assert_eq!(rt.state.right_pane, RightPane::None);
    assert_eq!(rt.state.active_pane, ActivePane::Terminal);

    // Worldlines: clicking X closes completely.
    rt.update(|s, _| s.open_worldlines_panel());
    rt.frame(1.0 / 60.0);
    assert!(rt.find("worldlines-pane").is_some());
    rt.click("worldlines-back");
    rt.frame(1.0 / 60.0);
    assert!(rt.find("worldlines-pane").is_none());
    assert!(rt.find("editor-pane").is_none());
    assert_eq!(rt.state.right_pane, RightPane::None);
    assert_eq!(rt.state.active_pane, ActivePane::Terminal);

    // Review: clicking X closes completely.
    rt.update(|s, _| s.open_review_for_active_terminal());
    rt.frame(1.0 / 60.0);
    assert!(rt.find("review-pane").is_some());
    rt.click("review-back");
    rt.frame(1.0 / 60.0);
    assert!(rt.find("review-pane").is_none());
    assert!(rt.find("editor-pane").is_none());
    assert_eq!(rt.state.right_pane, RightPane::None);
    assert_eq!(rt.state.active_pane, ActivePane::Terminal);

    // Topbar Editor toggle switches from Checks -> Editor, then closes Editor completely.
    rt.update(|s, _| s.open_checks_panel());
    rt.frame(1.0 / 60.0);
    rt.click("topbar-toggle-editor");
    rt.frame(1.0 / 60.0);
    assert!(rt.find("checks-pane").is_none());
    assert!(rt.find("editor-pane").is_some());
    assert_eq!(rt.state.right_pane, RightPane::Editor);
    rt.click("topbar-toggle-editor");
    rt.frame(1.0 / 60.0);
    assert!(rt.find("editor-pane").is_none());
    assert_eq!(rt.state.right_pane, RightPane::None);
    assert_eq!(rt.state.active_pane, ActivePane::Terminal);

    // Topbar Preview toggle opens Preview and closes it completely.
    rt.click("topbar-toggle-preview");
    rt.frame(1.0 / 60.0);
    assert!(rt.find("web-preview-pane").is_some());
    assert_eq!(rt.state.right_pane, RightPane::Preview);
    rt.click("topbar-toggle-preview");
    rt.frame(1.0 / 60.0);
    assert!(rt.find("web-preview-pane").is_none());
    assert!(rt.find("editor-pane").is_none());
    assert_eq!(rt.state.active_pane, ActivePane::Terminal);

    let _ = fs::remove_dir_all(&data_dir);
    let _ = fs::remove_dir_all(&proj_dir);
}
