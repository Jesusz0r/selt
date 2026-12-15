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

    // Fork A/B pair directly from UI button.
    rt.click("worldlines-fork-btn");
    rt.frame(1.0 / 60.0);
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

    // Export Candidate A patch.
    rt.click("worldline-export-a-0");
    rt.frame(1.0 / 60.0);
    assert!(rt.find("worldlines-patch-preview").is_some());

    // Promote Candidate A into primary workspace.
    rt.click("worldline-promote-a-0");
    rt.frame(1.0 / 60.0);
    assert_eq!(
        fs::read_to_string(proj_dir.join("main.rs")).unwrap(),
        "fn main() { println!(\"candidate-a\"); }\n"
    );

    // Discard cleans up pair card and store.
    rt.click("worldline-discard-0");
    rt.frame(1.0 / 60.0);
    assert!(rt.find("worldline-pair-0").is_none());

    let _ = fs::remove_dir_all(&data_dir);
    let _ = fs::remove_dir_all(&proj_dir);
}
