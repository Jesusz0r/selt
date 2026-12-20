use std::collections::BTreeSet;
use std::fs;
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::time::Duration;

use selt_runtime::session_retention::{RetentionPolicy, RetentionReport};
use selt_runtime::worldline_evidence::EvidenceProfile;
use selt_runtime::worldlines::WorldlineLabel;

use crate::app::AppState;
use crate::bg_ops::{AsyncSearchHub, BgSearchResult};
use crate::notifications::ToastTone;
use crate::palette::PaletteMode;
use crate::tests::{temp_dir, test_runtime_with};

#[test]
fn worldlines_challenge_evidence_profiles_clickable_diff_bundle_and_mine_guard() {
    let data_dir = temp_dir("block-g-wl-data");
    let proj_dir = temp_dir("block-g-wl-proj");
    fs::create_dir_all(proj_dir.join("src")).unwrap();
    fs::write(
        proj_dir.join("Cargo.toml"),
        "[package]\nname = \"demo\"\nversion = \"0.1.0\"\n\n[dependencies]\n",
    )
    .unwrap();
    fs::write(
        proj_dir.join("src/lib.rs"),
        "pub fn stable_api() -> i32 { 1 }\n",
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
    // Mark `src/lib.rs` as Mine to verify the Mine conflict guard on Promote.
    state.explorer_toggle_mine("src/lib.rs");
    state.open_worldlines_panel();

    let mut rt = test_runtime_with(state);
    rt.frame(1.0 / 60.0);

    // Start a Challenge A/B pair via the UI challenge input & button.
    rt.update(|s, _| {
        s.worldlines_ui.challenge_input.text = "Improve stable_api cleanly".into();
    });
    rt.frame(1.0 / 60.0);
    rt.click("worldlines-challenge-btn");
    rt.frame(1.0 / 60.0);

    assert!(rt.find("worldline-pair-0").is_some());
    let (cmp_id, a_root, b_root) = {
        let cmp = rt.state.worldlines.comparisons()[0];
        assert_eq!(
            cmp.challenge_prompt.as_deref(),
            Some("Improve stable_api cleanly")
        );
        (
            cmp.id.clone(),
            cmp.candidate_a.root.clone(),
            cmp.candidate_b.root.clone(),
        )
    };

    // Candidate A: clean 1-line tweak preserving API & zero new deps.
    fs::write(
        a_root.join("src/lib.rs"),
        "pub fn stable_api() -> i32 { 2 }\n",
    )
    .unwrap();
    // Candidate B: removes public API symbol + adds a new dependency in Cargo.toml.
    fs::write(
        b_root.join("src/lib.rs"),
        "fn internal_only() -> i32 { 3 }\n",
    )
    .unwrap();
    fs::write(
        b_root.join("Cargo.toml"),
        "[package]\nname = \"demo\"\nversion = \"0.1.0\"\n\n[dependencies]\nextra-dep = \"1.0\"\n",
    )
    .unwrap();

    rt.click("worldlines-refresh-btn");
    rt.frame(1.0 / 60.0);

    // Expand changed files chip on Candidate A -> click file -> switches to Compare.
    rt.click("worldline-cand-files-a-0");
    rt.frame(1.0 / 60.0);
    assert!(rt.find("worldline-file-diff-a-0-0").is_some());
    rt.click("worldline-file-diff-a-0-0");
    rt.frame(1.0 / 60.0);
    assert!(rt.find("worldlines-file-diff-preview").is_some());

    // Return to Pairs, expand More ▾ on Candidate A, and export bundle to disk.
    rt.click("worldlines-tab-pairs");
    rt.frame(1.0 / 60.0);
    rt.click("worldline-cand-more-a-0");
    rt.frame(1.0 / 60.0);
    rt.click("worldline-bundle-a-0");
    rt.frame(1.0 / 60.0);
    assert!(
        rt.state
            .stacked_toasts
            .iter()
            .any(|t| t.message.contains("Exported Candidate A bundle"))
    );

    // Switch to Evidence tab to select `Fewer Deps`, then return to Pairs and evaluate.
    rt.click("worldlines-tab-evidence");
    rt.frame(1.0 / 60.0);
    rt.click("evidence-profile-fewer-dependencies");
    rt.frame(1.0 / 60.0);
    assert_eq!(
        rt.state.worldlines_ui.evidence_profile,
        EvidenceProfile::FewerDependencies
    );
    rt.click("worldlines-tab-pairs");
    rt.frame(1.0 / 60.0);
    rt.click("worldline-evidence-btn-0");
    rt.frame(1.0 / 60.0);
    assert!(rt.find("worldline-evidence-card-0").is_some());
    let verdict = rt.state.worldlines_ui.evidence_by_cmp.get(&cmp_id).unwrap();
    assert_eq!(verdict.winner, Some(WorldlineLabel::A));
    assert_eq!(verdict.candidate_b.dependencies.added, vec!["extra-dep"]);
    assert_eq!(verdict.candidate_b.api.removed_symbols, vec!["stable_api"]);
    assert_eq!(
        verdict.candidate_a.trajectory.mine_conflicts,
        vec!["src/lib.rs"]
    );

    // Return to Pairs for Mine conflict guard checks on Promote A.
    rt.click("worldlines-tab-pairs");
    rt.frame(1.0 / 60.0);

    // 1st click on Promote A is blocked by Mine conflict guard.
    rt.click("worldline-promote-a-0");
    rt.frame(1.0 / 60.0);
    assert!(
        rt.state
            .stacked_toasts
            .iter()
            .any(|t| t.message.contains("Mine-protected"))
    );
    assert!(
        fs::read_to_string(proj_dir.join("src/lib.rs"))
            .unwrap()
            .contains("{ 1 }")
    );

    // 2nd click confirms Mine override and promotes atomically via Promotion Journal.
    rt.click("worldline-promote-a-0");
    rt.frame(1.0 / 60.0);
    assert!(
        fs::read_to_string(proj_dir.join("src/lib.rs"))
            .unwrap()
            .contains("{ 2 }")
    );

    let _ = fs::remove_dir_all(&data_dir);
    let _ = fs::remove_dir_all(&proj_dir);
}

#[test]
fn async_search_hub_runs_content_search_and_retention_off_ui_thread() {
    let data_dir = temp_dir("block-g-bg-data");
    let proj_dir = temp_dir("block-g-bg-proj");
    fs::create_dir_all(proj_dir.join("src")).unwrap();
    fs::write(
        proj_dir.join("src/needle.rs"),
        "pub fn unique_async_token() -> bool { true }\n",
    )
    .unwrap();

    let mut state = AppState::with_data_dir(data_dir.clone());
    state.open_project_dir(&proj_dir).unwrap();

    let woke = Arc::new(AtomicBool::new(false));
    let woke_ref = Arc::clone(&woke);
    let waker: Arc<dyn Fn() + Send + Sync> = Arc::new(move || {
        woke_ref.store(true, Ordering::Release);
    });

    state
        .palette
        .open_with(PaletteMode::ContentSearch, Some(&proj_dir), Vec::new());
    state.palette.query.text = "unique_async_token".into();
    state
        .palette
        .refresh_results_with_waker(Some(&proj_dir), Some(Arc::clone(&waker)));
    assert!(state.palette.bg_search.searching);

    let mut settled = false;
    for _ in 0..80 {
        if state.palette.poll_bg_search() {
            settled = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(15));
    }
    assert!(settled);
    assert!(woke.load(Ordering::Acquire));
    assert_eq!(state.palette.content_matches.len(), 1);
    assert_eq!(state.palette.content_matches[0].rel_path, "src/needle.rs");

    // Verify off-UI-thread transactional SessionRetentionOwner prune.
    let sess_root = data_dir.join("sessions");
    for id in ["s1", "s2", "s3"] {
        fs::create_dir_all(sess_root.join(id).join("current")).unwrap();
        fs::write(
            sess_root.join(id).join("current/000001.jsonl"),
            "{\"ok\":1}\n",
        )
        .unwrap();
    }
    let rx = AsyncSearchHub::dispatch_retention_prune(
        sess_root,
        BTreeSet::from(["s1".to_string()]),
        RetentionPolicy {
            max_sessions: 1,
            max_age_ms: 0,
            max_total_bytes: 1024 * 1024,
        },
        10_000,
        Some(waker),
    );
    let msg = rx.recv_timeout(Duration::from_secs(3)).unwrap();
    let rep = match msg {
        BgSearchResult::Retention(rep) => {
            assert_eq!(rep.scanned, 3);
            assert_eq!(rep.kept, 1);
            assert_eq!(rep.pruned, 2);
            assert!(rep.reclaimed_bytes > 0 && rep.reclaimed_bytes < 1024);
            rep
        }
        _ => panic!("expected Retention result"),
    };

    let (ret_tx, ret_rx) = mpsc::channel();
    ret_tx.send(BgSearchResult::Retention(rep)).unwrap();
    state.worldlines_ui.bg_retention_rx = Some(ret_rx);
    assert!(state.poll_worldlines_background());
    assert!(state.worldlines_ui.bg_retention_rx.is_none());
    let toast = state
        .stacked_toasts
        .last()
        .expect("retention success toast");
    assert_eq!(toast.tone, ToastTone::Success);
    assert!(toast.message.contains("Pruned 2 old session(s)"));
    assert!(toast.message.contains("B reclaimed"));
    assert!(!toast.message.contains("0 KB"));

    let (ret_tx, ret_rx) = mpsc::channel();
    ret_tx
        .send(BgSearchResult::Retention(RetentionReport {
            scanned: 1,
            kept: 1,
            pruned: 0,
            reclaimed_bytes: 0,
        }))
        .unwrap();
    state.worldlines_ui.bg_retention_rx = Some(ret_rx);
    assert!(state.poll_worldlines_background());
    assert!(state.worldlines_ui.bg_retention_rx.is_none());
    let toast = state.stacked_toasts.last().expect("retention info toast");
    assert_eq!(toast.tone, ToastTone::Info);
    assert_eq!(toast.message, "No old sessions to prune (1 kept)");

    let _ = fs::remove_dir_all(&data_dir);
    let _ = fs::remove_dir_all(&proj_dir);
}
