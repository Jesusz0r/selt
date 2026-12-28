//! Rune `Runtime` responsive bounds regression tests for right-hand workbench panes.

use std::fs;
use std::process::Command;

use rune::{Env, Runtime};
use selt_runtime::sidecar::{SidecarEvent, SidecarEventKind};

use crate::app::{AppState, RightPane, RightPaneTier};
use crate::tests::temp_dir;
use crate::view;

fn runtime_at(state: AppState, size: (f32, f32)) -> Runtime<AppState> {
    let env = Env {
        system_dark: true,
        scale: 2.0,
    };
    let mut rt = Runtime::new(state, view, size, env);
    rt.frame(0.0);
    rt.frame(1.0 / 60.0);
    rt.frame(0.5);
    rt
}

fn settle_viewport(rt: &mut Runtime<AppState>, size: (f32, f32)) {
    rt.set_viewport(size, 2.0);
    rt.frame(1.0 / 60.0);
    rt.frame(1.0 / 60.0);
    rt.frame(0.5);
}

fn assert_in_pane_x(rt: &Runtime<AppState>, pane_key: &str, child_key: &str) {
    let pane = rt
        .presented(pane_key)
        .unwrap_or_else(|| panic!("expected pane '{pane_key}' to be presented"))
        .0;
    let child = rt
        .presented(child_key)
        .unwrap_or_else(|| panic!("expected child '{child_key}' to be presented"))
        .0;
    assert!(
        child[0] >= pane[0] - 1.0,
        "'{child_key}' left ({}) clipped past '{pane_key}' left ({})",
        child[0],
        pane[0]
    );
    assert!(
        child[0] + child[2] <= pane[0] + pane[2] + 1.0,
        "'{child_key}' right ({}) overflowed '{pane_key}' right ({})",
        child[0] + child[2],
        pane[0] + pane[2]
    );
}

#[test]
fn preview_responsive_across_compact_medium_and_wide() {
    let data_dir = temp_dir("resp-preview");
    let mut state = AppState::with_data_dir(data_dir.clone());
    state.seed_preview_scene();
    state.show_explorer = false;

    let mut rt = runtime_at(state, (960.0, 680.0));
    assert_eq!(rt.state.right_pane_tier(), RightPaneTier::Compact);
    for key in [
        "preview-back",
        "preview-url-input",
        "preview-more-toggle",
        "preview-inspect",
        "preview-viewport",
        "preview-errors-toggle",
        "preview-minimize",
    ] {
        assert_in_pane_x(&rt, "web-preview-pane", key);
    }

    rt.click("preview-more-toggle");
    rt.click("preview-errors-toggle");
    rt.frame(1.0 / 60.0);
    rt.frame(1.0 / 60.0);
    assert_in_pane_x(&rt, "web-preview-pane", "preview-more-bar");
    assert_in_pane_x(&rt, "web-preview-pane", "preview-errors-drawer");
    assert_in_pane_x(&rt, "web-preview-pane", "preview-send-errors");
    assert_in_pane_x(&rt, "web-preview-pane", "preview-clear-errors");

    settle_viewport(&mut rt, (1280.0, 800.0));
    assert_eq!(rt.state.right_pane_tier(), RightPaneTier::Medium);
    for key in [
        "preview-back",
        "preview-url-input",
        "preview-inspect",
        "preview-viewport",
        "preview-errors-toggle",
        "preview-more-toggle",
    ] {
        assert_in_pane_x(&rt, "web-preview-pane", key);
    }

    settle_viewport(&mut rt, (1560.0, 860.0));
    assert_eq!(rt.state.right_pane_tier(), RightPaneTier::Wide);
    for key in [
        "preview-back",
        "preview-url-input",
        "preview-inspect",
        "preview-viewport",
        "preview-errors-toggle",
        "preview-more-toggle",
    ] {
        assert_in_pane_x(&rt, "web-preview-pane", key);
    }

    let _ = fs::remove_dir_all(&data_dir);
}

#[test]
fn worldlines_stacks_candidates_when_narrow_and_side_by_side_when_wide() {
    let data_dir = temp_dir("resp-wl-data");
    let proj_dir = temp_dir("resp-wl-proj");
    fs::write(
        proj_dir.join("main.rs"),
        "fn main() { println!(\"base\"); }\n",
    )
    .unwrap();
    assert!(
        Command::new("git")
            .args(["init", "--quiet"])
            .arg(&proj_dir)
            .status()
            .unwrap()
            .success()
    );
    assert!(
        Command::new("git")
            .args(["-C"])
            .arg(&proj_dir)
            .args(["add", "--all"])
            .status()
            .unwrap()
            .success()
    );

    let mut state = AppState::with_data_dir(data_dir.clone());
    state.show_explorer = false;
    state.open_project_dir(&proj_dir).unwrap();
    state.open_worldlines_panel();

    let mut rt = runtime_at(state, (960.0, 680.0));
    assert_eq!(rt.state.right_pane_tier(), RightPaneTier::Compact);
    rt.click("worldlines-fork-btn");
    rt.frame(1.0 / 60.0);
    rt.frame(0.5);
    assert!(
        !rt.state.worldlines.comparisons().is_empty(),
        "expected worldline fork to succeed; toasts={:?}",
        rt.state
            .stacked_toasts
            .iter()
            .map(|t| t.message.as_str())
            .collect::<Vec<_>>()
    );

    assert_in_pane_x(&rt, "worldlines-pane", "worldlines-back");
    assert_in_pane_x(&rt, "worldlines-pane", "worldline-cand-a-0");
    assert_in_pane_x(&rt, "worldlines-pane", "worldline-cand-b-0");
    let a_narrow = rt.presented("worldline-cand-a-0").unwrap().0;
    let b_narrow = rt.presented("worldline-cand-b-0").unwrap().0;
    assert!(
        b_narrow[1] >= a_narrow[1] + a_narrow[3] - 1.0,
        "expected Candidate B ({}) to stack below Candidate A ({}) in Compact tier",
        b_narrow[1],
        a_narrow[1] + a_narrow[3]
    );

    settle_viewport(&mut rt, (1560.0, 860.0));
    assert_eq!(rt.state.right_pane_tier(), RightPaneTier::Wide);
    let a_wide = rt.presented("worldline-cand-a-0").unwrap().0;
    let b_wide = rt.presented("worldline-cand-b-0").unwrap().0;
    assert!(
        b_wide[0] >= a_wide[0] + a_wide[2] - 1.0,
        "expected Candidate B ({}) beside Candidate A ({}) in Wide tier",
        b_wide[0],
        a_wide[0] + a_wide[2]
    );

    let _ = fs::remove_dir_all(&data_dir);
    let _ = fs::remove_dir_all(&proj_dir);
}

#[test]
fn review_auto_fallbacks_split_to_unified_in_compact_and_keeps_header_in_bounds() {
    let data_dir = temp_dir("resp-rev-data");
    let proj_dir = temp_dir("resp-rev-proj");
    fs::create_dir_all(proj_dir.join("src")).unwrap();
    fs::write(proj_dir.join("src/lib.rs"), "pub fn a() -> i32 { 1 }\n").unwrap();

    let mut state = AppState::with_data_dir(data_dir.clone());
    state.show_explorer = false;
    state.open_project_dir(&proj_dir).unwrap();
    let tid = state.terminals.seed_demo_tab("agent", b"ready\r\n");
    state.timeline.record_sidecar_event(
        Some(&proj_dir),
        &SidecarEvent {
            terminal_id: tid.clone(),
            generation: 1,
            kind: SidecarEventKind::AgentStart {
                run_id: Some("run-resp".into()),
            },
        },
    );
    state.timeline.record_sidecar_event(
        Some(&proj_dir),
        &SidecarEvent {
            terminal_id: tid.clone(),
            generation: 1,
            kind: SidecarEventKind::ToolStart {
                name: "edit_file".into(),
                path: Some("src/lib.rs".into()),
            },
        },
    );
    fs::write(proj_dir.join("src/lib.rs"), "pub fn a() -> i32 { 2 }\n").unwrap();
    state.timeline.record_sidecar_event(
        Some(&proj_dir),
        &SidecarEvent {
            terminal_id: tid,
            generation: 1,
            kind: SidecarEventKind::ToolEnd {
                name: "edit_file".into(),
                ok: true,
                path: Some("src/lib.rs".into()),
            },
        },
    );

    state.open_review_for_active_terminal();
    state.review_ui.side_by_side = true;

    let mut rt = runtime_at(state, (960.0, 680.0));
    assert_eq!(rt.state.right_pane_tier(), RightPaneTier::Compact);
    assert_in_pane_x(&rt, "review-pane", "review-back");
    assert_in_pane_x(&rt, "review-pane", "review-accept-all");
    assert_in_pane_x(&rt, "review-pane", "review-revert-all");
    assert_in_pane_x(&rt, "review-pane", "review-commit");
    assert_in_pane_x(&rt, "review-pane", "review-actions-bar");
    assert_in_pane_x(&rt, "review-pane", "review-mode-toggle");
    assert_in_pane_x(&rt, "review-pane", "review-open");
    assert_in_pane_x(&rt, "review-pane", "review-accept");
    assert_in_pane_x(&rt, "review-pane", "review-revert");
    assert!(
        rt.presented("review-hunk-scroll-0").is_some(),
        "expected Compact review to fall back to unified diff"
    );
    assert!(
        rt.presented("review-hunk-split-0").is_none(),
        "did not expect split diff columns in Compact tier"
    );

    settle_viewport(&mut rt, (1280.0, 800.0));
    assert_eq!(rt.state.right_pane_tier(), RightPaneTier::Medium);
    assert!(
        rt.presented("review-hunk-split-0").is_some(),
        "expected split diff columns to return in Medium tier"
    );

    let _ = fs::remove_dir_all(&data_dir);
    let _ = fs::remove_dir_all(&proj_dir);
}

#[test]
fn remaining_right_panels_keep_controls_in_bounds_when_narrow() {
    let data_dir = temp_dir("resp-other-data");
    let proj_dir = temp_dir("resp-other-proj");
    fs::write(proj_dir.join("main.rs"), "fn main() {}\n").unwrap();

    let mut state = AppState::with_data_dir(data_dir.clone());
    state.show_explorer = false;
    state.open_project_dir(&proj_dir).unwrap();
    let _tid = state.terminals.seed_demo_tab("agent", b"ready\r\n");

    let mut rt = runtime_at(state, (960.0, 680.0));

    // Schedules
    rt.update(|s, _| s.open_schedules_panel());
    rt.frame(1.0 / 60.0);
    rt.frame(1.0 / 60.0);
    assert_eq!(rt.state.right_pane_tier(), RightPaneTier::Compact);
    assert_in_pane_x(&rt, "schedules-pane", "schedules-new-btn");
    assert_in_pane_x(&rt, "schedules-pane", "schedules-close");

    // Plan Board
    rt.update(|s, _| s.open_plan_board_panel());
    rt.frame(1.0 / 60.0);
    rt.frame(1.0 / 60.0);
    assert_in_pane_x(&rt, "plan-board-pane", "plan-back");
    assert_in_pane_x(&rt, "plan-board-pane", "plan-notes-add-toggle");

    // Checks
    rt.update(|s, _| s.open_checks_panel());
    rt.frame(1.0 / 60.0);
    rt.frame(1.0 / 60.0);
    assert_in_pane_x(&rt, "checks-pane", "checks-back");
    assert_in_pane_x(&rt, "checks-pane", "checks-run-btn");

    // Editor
    rt.update(|s, _| s.open_file("main.rs", false));
    rt.frame(1.0 / 60.0);
    rt.frame(1.0 / 60.0);
    assert_in_pane_x(&rt, "editor-pane", "editor-expand-toggle");
    assert_in_pane_x(&rt, "editor-pane", "editor-minimize");
    assert_in_pane_x(&rt, "editor-pane", "editor-compact-actions");
    assert_in_pane_x(&rt, "editor-pane", "editor-save");

    // Shell
    rt.update(|s, _| s.set_right_pane(RightPane::Shell));
    rt.frame(1.0 / 60.0);
    rt.frame(1.0 / 60.0);
    assert_in_pane_x(&rt, "shell-terminal-pane", "shell-terminal-expand-toggle");
    assert_in_pane_x(&rt, "shell-terminal-pane", "shell-terminal-minimize");

    let _ = fs::remove_dir_all(&data_dir);
    let _ = fs::remove_dir_all(&proj_dir);
}

#[test]
fn ultra_narrow_right_panels_keep_close_controls_in_bounds() {
    let data_dir = temp_dir("resp-ultra-data");
    let proj_dir = temp_dir("resp-ultra-proj");
    fs::write(proj_dir.join("main.rs"), "fn main() {}\n").unwrap();

    let mut state = AppState::with_data_dir(data_dir.clone());
    state.show_explorer = true;
    state.open_project_dir(&proj_dir).unwrap();
    let _tid = state.terminals.seed_demo_tab("agent", b"ready\r\n");

    let mut rt = runtime_at(state, (960.0, 680.0));

    // Preview
    rt.update(|s, _| s.set_right_pane(RightPane::Preview));
    rt.frame(1.0 / 60.0);
    rt.frame(0.5);
    assert_eq!(rt.state.right_pane_tier(), RightPaneTier::Compact);
    for key in [
        "preview-back",
        "preview-url-input",
        "preview-inspect",
        "preview-viewport",
        "preview-errors-toggle",
        "preview-more-toggle",
        "preview-minimize",
        "preview-empty",
    ] {
        assert_in_pane_x(&rt, "web-preview-pane", key);
    }

    // Schedules
    rt.update(|s, _| s.open_schedules_panel());
    rt.frame(1.0 / 60.0);
    rt.frame(0.5);
    for key in [
        "schedules-new-btn",
        "schedules-close",
        "schedules-scope-project",
        "schedules-scope-all",
    ] {
        assert_in_pane_x(&rt, "schedules-pane", key);
    }

    // Plan Board
    rt.update(|s, _| s.open_plan_board_panel());
    rt.frame(1.0 / 60.0);
    rt.frame(0.5);
    for key in [
        "plan-collab-toggle",
        "plan-notes-add-toggle",
        "plan-back",
        "plan-tab-sessions",
        "plan-tab-notes",
        "plan-tab-messages",
        "plan-tab-tasks",
    ] {
        assert_in_pane_x(&rt, "plan-board-pane", key);
    }

    // Checks
    rt.update(|s, _| s.open_checks_panel());
    rt.frame(1.0 / 60.0);
    rt.frame(0.5);
    for key in ["checks-sandbox-toggle", "checks-run-btn", "checks-back"] {
        assert_in_pane_x(&rt, "checks-pane", key);
    }

    // Worldlines
    rt.update(|s, _| s.open_worldlines_panel());
    rt.frame(1.0 / 60.0);
    rt.frame(0.5);
    for key in [
        "worldlines-new-toggle",
        "worldlines-back",
        "worldlines-tab-pairs",
        "worldlines-tab-compare",
        "worldlines-tab-evidence",
    ] {
        assert_in_pane_x(&rt, "worldlines-pane", key);
    }

    // Review
    rt.update(|s, _| s.set_right_pane(RightPane::Review));
    rt.frame(1.0 / 60.0);
    rt.frame(0.5);
    assert_in_pane_x(&rt, "review-pane", "review-back");

    // Editor
    rt.update(|s, _| s.open_file("main.rs", false));
    rt.frame(1.0 / 60.0);
    rt.frame(0.5);
    for key in [
        "editor-minimize",
        "editor-compact-actions",
        "editor-save",
        "editor-find-toggle",
        "editor-diff-toggle",
        "editor-wrap-toggle",
    ] {
        assert_in_pane_x(&rt, "editor-pane", key);
    }

    // Shell (including centered empty placeholder alignment and shortcut hints check)
    rt.update(|s, _| s.set_right_pane(RightPane::Shell));
    rt.frame(1.0 / 60.0);
    rt.frame(0.5);
    assert_in_pane_x(&rt, "shell-terminal-pane", "shell-terminal-minimize");
    let shell_pane = rt.presented("shell-terminal-pane").unwrap().0;
    let empty_btn = rt.presented("shell-terminal-empty-agent").unwrap().0;
    assert_in_pane_x(&rt, "shell-terminal-pane", "shell-terminal-empty-hints");
    assert_in_pane_x(&rt, "shell-terminal-pane", "shell-terminal-empty-agent");
    assert_in_pane_x(&rt, "shell-terminal-pane", "shell-terminal-empty-shell");
    assert!(
        empty_btn[0] >= shell_pane[0] - 1.0
            && empty_btn[0] + empty_btn[2] <= shell_pane[0] + shell_pane[2] + 1.0
    );

    // Primary terminal pane with project open and no terminal tabs
    rt.update(|s, _| s.terminals.tabs.clear());
    rt.frame(1.0 / 60.0);
    rt.frame(0.5);
    assert!(rt.presented("terminal-empty-hints").is_some());
    assert_in_pane_x(&rt, "terminal-pane", "terminal-empty-hints");

    let _ = fs::remove_dir_all(&data_dir);
    let _ = fs::remove_dir_all(&proj_dir);
}
