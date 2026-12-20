use std::fs;
use std::process::Command;

use crate::app::AppState;
use crate::tests::{temp_dir, test_runtime_with};

#[test]
fn worldlines_panel_forks_compares_exports_promotes_and_discards() {
    let data_dir = temp_dir("wl-ui-data");
    let proj_dir = temp_dir("wl-ui-proj");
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
    state.open_project_dir(&proj_dir).unwrap();
    state.open_worldlines_panel();

    let mut rt = test_runtime_with(state);
    rt.frame(1.0 / 60.0);
    assert!(rt.find("worldlines-pane").is_some());

    // Fork A/B pair directly from UI button (composer is open when empty).
    rt.click("worldlines-fork-btn");
    rt.frame(1.0 / 60.0);
    assert!(rt.find("worldlines-subtabs").is_some());
    assert!(rt.find("worldline-pair-0").is_some());
    assert!(rt.find("worldline-cand-a-0").is_some());
    assert!(rt.find("worldline-cand-b-0").is_some());

    // Mutate Candidate A and Candidate B independently, then click Compare A ⇄ B.
    let (a_root, b_root) = {
        let cmp = rt.state.worldlines.comparisons()[0];
        (cmp.candidate_a.root.clone(), cmp.candidate_b.root.clone())
    };
    fs::write(
        a_root.join("main.rs"),
        "fn main() { println!(\"candidate-a\"); }\n",
    )
    .unwrap();
    fs::write(
        b_root.join("main.rs"),
        "fn main() { println!(\"candidate-b\"); }\n",
    )
    .unwrap();

    rt.click("worldline-compare-ab-0");
    rt.frame(1.0 / 60.0);
    assert!(rt.find("worldlines-ab-diff").is_some());

    // Return to Pairs, expand More ▾ on Candidate A, and export patch (switches to Compare).
    rt.click("worldlines-tab-pairs");
    rt.frame(1.0 / 60.0);
    rt.click("worldline-cand-more-a-0");
    rt.frame(1.0 / 60.0);
    rt.click("worldline-export-a-0");
    rt.frame(1.0 / 60.0);
    assert!(rt.find("worldlines-patch-preview").is_some());

    // Return to Pairs and promote Candidate A into primary workspace.
    rt.click("worldlines-tab-pairs");
    rt.frame(1.0 / 60.0);
    rt.click("worldline-promote-a-0");
    rt.frame(1.0 / 60.0);
    assert_eq!(
        fs::read_to_string(proj_dir.join("main.rs")).unwrap(),
        "fn main() { println!(\"candidate-a\"); }\n"
    );

    // Open ••• pair menu and discard pair.
    rt.click("worldline-pair-more-0");
    rt.frame(1.0 / 60.0);
    rt.click("worldline-discard-0");
    rt.frame(1.0 / 60.0);
    assert!(rt.find("worldline-pair-0").is_none());

    let _ = fs::remove_dir_all(&data_dir);
    let _ = fs::remove_dir_all(&proj_dir);
}

#[test]
fn worldlines_bg_disconnect_releases_promote_lease_and_clears_busy_state() {
    use std::sync::mpsc;

    let data_dir = temp_dir("wl-disc-data");
    let proj_dir = temp_dir("wl-disc-proj");
    fs::create_dir_all(&proj_dir).unwrap();

    let mut state = AppState::with_data_dir(data_dir.clone());
    state.open_project_dir(&proj_dir).unwrap();
    let root = state.active_root().unwrap();

    // Hold a promote lease as if an async promote worker panicked/disconnected.
    let lease = state.leases.acquire(&root, "worldline-promote").unwrap();
    assert!(
        state.leases.acquire(&root, "editor").is_err(),
        "lease must be held before disconnect"
    );

    let (op_tx, op_rx) = mpsc::channel();
    drop(op_tx);
    let (ev_tx, ev_rx) = mpsc::channel();
    drop(ev_tx);
    let (ret_tx, ret_rx) = mpsc::channel();
    drop(ret_tx);

    state.worldlines_ui.recovery_notified = true;
    state.worldlines_ui.pending_promote_lease = Some(lease);
    state.worldlines_ui.busy_op = Some("Promoting Candidate A…".to_string());
    state.worldlines_ui.bg_op_rx = Some(op_rx);
    state.worldlines_ui.evaluating_cmp = Some("cmp-1".to_string());
    state.worldlines_ui.bg_evidence_rx = Some(ev_rx);
    state.worldlines_ui.bg_retention_rx = Some(ret_rx);

    assert!(state.poll_worldlines_background());
    assert!(state.worldlines_ui.bg_op_rx.is_none());
    assert!(state.worldlines_ui.busy_op.is_none());
    assert!(state.worldlines_ui.pending_promote_lease.is_none());
    assert!(state.worldlines_ui.bg_evidence_rx.is_none());
    assert!(state.worldlines_ui.evaluating_cmp.is_none());
    assert!(state.worldlines_ui.bg_retention_rx.is_none());
    assert!(
        !state.stacked_toasts.is_empty(),
        "worker disconnect must surface an error toast"
    );

    // Confirm the write lease was actually released.
    let reacquired = state
        .leases
        .acquire(&root, "editor")
        .expect("promote lease must be released on worker disconnect");
    state.leases.release(&reacquired);

    let _ = fs::remove_dir_all(&data_dir);
    let _ = fs::remove_dir_all(&proj_dir);
}

#[test]
fn worldlines_promote_updates_target_project_editor_not_active_other_project() {
    use selt_runtime::worldlines::{
        PromoteOutcome, WorldlineChangedFile, WorldlineFileStatus, WorldlineLabel,
    };

    let data_dir = temp_dir("wl-proj-iso-data");
    let proj_a = temp_dir("wl-proj-iso-a");
    let proj_b = temp_dir("wl-proj-iso-b");
    fs::create_dir_all(&proj_a).unwrap();
    fs::create_dir_all(&proj_b).unwrap();
    fs::write(proj_a.join("shared.rs"), "const WHO: &str = \"A-old\";\n").unwrap();
    fs::write(proj_b.join("shared.rs"), "const WHO: &str = \"B-orig\";\n").unwrap();

    let mut state = AppState::with_data_dir(data_dir.clone());
    state.open_project_dir(&proj_a).unwrap();
    let key_a = state.active_project_key();
    let root_a = state.active_root().unwrap();
    state.open_file("shared.rs", false);

    // Switch to Project B and open its own `shared.rs`.
    state.open_project_dir(&proj_b).unwrap();
    state.open_file("shared.rs", false);
    assert_eq!(
        state.editor.active_code_text(),
        Some("const WHO: &str = \"B-orig\";\n")
    );

    // Simulate Project A's async promote finishing while Project B is active.
    fs::write(
        root_a.join("shared.rs"),
        "const WHO: &str = \"A-promoted\";\n",
    )
    .unwrap();
    state.apply_promote_worldline_result(
        &root_a,
        "cmp-a",
        WorldlineLabel::A,
        Ok(PromoteOutcome {
            comparison_id: "cmp-a".to_string(),
            label: WorldlineLabel::A,
            merged_tree: "tree-1".to_string(),
            applied_files: vec![WorldlineChangedFile {
                rel_path: "shared.rs".to_string(),
                status: WorldlineFileStatus::Modified,
            }],
        }),
    );

    // Project B's active editor must remain untouched!
    assert_eq!(
        state.editor.active_code_text(),
        Some("const WHO: &str = \"B-orig\";\n"),
        "promoting project A must not overwrite project B's active editor"
    );
    // Project A's parked editor must receive the promoted text!
    let ed_a = state.project_editors.get(&key_a).expect("project A editor");
    assert_eq!(
        ed_a.active_code_text(),
        Some("const WHO: &str = \"A-promoted\";\n")
    );

    let _ = fs::remove_dir_all(&data_dir);
    let _ = fs::remove_dir_all(&proj_a);
    let _ = fs::remove_dir_all(&proj_b);
}
