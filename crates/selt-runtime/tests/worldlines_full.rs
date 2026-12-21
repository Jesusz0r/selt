use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};

use selt_runtime::worldline_journal::{
    PROMOTION_JOURNAL_FILE_NAME, PromotionJournal, PromotionJournalEntry, PromotionPhase,
    recover_interrupted_promotions, write_promotion_journal,
};
use selt_runtime::worldlines::{WorldlineFileStatus, WorldlineLabel, WorldlineManager};

static SEQ: AtomicU64 = AtomicU64::new(0);

fn temp_dir(label: &str) -> PathBuf {
    let n = SEQ.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "selt-worldlines-{label}-{}-{n}",
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn init_git_repo(root: &Path) {
    assert!(
        Command::new("git")
            .args(["init", "--quiet"])
            .arg(root)
            .status()
            .unwrap()
            .success()
    );
    assert!(
        Command::new("git")
            .args(["-C"])
            .arg(root)
            .args(["add", "--all"])
            .status()
            .unwrap()
            .success()
    );
}

#[test]
fn fork_compare_export_promote_conflict_guard_session_fork_and_discard() {
    let data_dir = temp_dir("data");
    let repo_dir = temp_dir("repo");
    fs::write(repo_dir.join("a.txt"), "base-a\n").unwrap();
    fs::write(repo_dir.join("b.txt"), "base-b\n").unwrap();
    init_git_repo(&repo_dir);

    let src_sess = temp_dir("sess-src");
    fs::create_dir_all(src_sess.join("current")).unwrap();
    fs::write(
        src_sess.join("current/000001.jsonl"),
        "{\"storageSeq\":1,\"kind\":\"msg\"}\n{\"storageSeq\":2,\"kind\":\"msg\"}\n{\"storageSeq\":3,\"kind\":\"msg\"}\n",
    )
    .unwrap();

    let mut mgr = WorldlineManager::new(data_dir.clone());
    let cmp = mgr
        .fork_comparison(&repo_dir, Some(&src_sess), Some(2))
        .unwrap();
    assert!(cmp.candidate_a.root.join("a.txt").is_file());
    assert!(cmp.candidate_b.root.join("a.txt").is_file());
    assert!(
        data_dir
            .join("worlds")
            .join(&cmp.id)
            .join("manifest.json")
            .is_file()
    );
    let forked_a = fs::read_to_string(
        cmp.candidate_a
            .session_dir
            .as_ref()
            .unwrap()
            .join("current/session.jsonl"),
    )
    .unwrap();
    assert_eq!(forked_a.lines().count(), 2);

    fs::write(cmp.candidate_a.root.join("a.txt"), "winner-a\n").unwrap();
    fs::write(cmp.candidate_b.root.join("a.txt"), "alt-b\n").unwrap();

    let refreshed = mgr.refresh_comparison(&cmp.id).unwrap();
    assert_eq!(refreshed.candidate_a.changed_files.len(), 1);
    assert_eq!(refreshed.candidate_a.changed_files[0].rel_path, "a.txt");

    // Persistence across manager restart.
    let reloaded = WorldlineManager::new(data_dir.clone());
    assert!(reloaded.comparison(&cmp.id).is_some());

    let ab_diff = mgr.diff_ab(&cmp.id).unwrap();
    assert_eq!(ab_diff.len(), 1);
    assert_eq!(ab_diff[0].rel_path, "a.txt");

    let patch = mgr.export_patch(&cmp.id, WorldlineLabel::A).unwrap();
    assert!(patch.contains("-base-a"));
    assert!(patch.contains("+winner-a"));

    // Export disk bundle (`patch.diff`, `summary.md`, `skipped.txt`).
    let bundle_dir = mgr.export_bundle(&cmp.id, WorldlineLabel::A).unwrap();
    assert!(bundle_dir.join("patch.diff").is_file());
    assert!(bundle_dir.join("summary.md").is_file());
    assert!(bundle_dir.join("skipped.txt").is_file());

    // Mine conflict guard rejects promotion when `a.txt` is marked Mine and `allow_mine = false`.
    let mine = BTreeSet::from(["a.txt".to_string()]);
    let mine_err = mgr
        .promote_candidate_checked(&cmp.id, WorldlineLabel::A, &mine, false)
        .unwrap_err();
    assert!(mine_err.contains("Mine"));

    // Primary edits disjoint `b.txt` -> 3-way merge of Candidate A succeeds cleanly!
    fs::write(repo_dir.join("b.txt"), "primary-b\n").unwrap();
    let promoted = mgr.promote_candidate(&cmp.id, WorldlineLabel::A).unwrap();
    assert_eq!(promoted.label, WorldlineLabel::A);
    assert_eq!(
        fs::read_to_string(repo_dir.join("a.txt")).unwrap(),
        "winner-a\n"
    );
    assert_eq!(
        fs::read_to_string(repo_dir.join("b.txt")).unwrap(),
        "primary-b\n"
    );
    assert!(
        !data_dir
            .join("worlds")
            .join(&cmp.id)
            .join(PROMOTION_JOURNAL_FILE_NAME)
            .exists()
    );

    // Now primary has `winner-a` on `a.txt` while Candidate B has `alt-b` -> conflict fails closed!
    let conflict_err = mgr
        .promote_candidate(&cmp.id, WorldlineLabel::B)
        .unwrap_err();
    assert!(conflict_err.contains("a.txt"));
    assert_eq!(
        fs::read_to_string(repo_dir.join("a.txt")).unwrap(),
        "winner-a\n"
    );

    let cmp_root = data_dir.join("worlds").join(&cmp.id);
    mgr.discard_comparison(&cmp.id).unwrap();
    assert!(!cmp_root.exists());
    assert!(mgr.comparisons().is_empty());

    for d in [data_dir, repo_dir, src_sess] {
        let _ = fs::remove_dir_all(d);
    }
}

#[test]
fn interrupted_promotion_journal_recovers_on_startup_and_challenge_registers_runs() {
    let data_dir = temp_dir("recovery-data");
    let repo_dir = temp_dir("recovery-repo");
    fs::write(repo_dir.join("app.rs"), "fn original() {}\n").unwrap();
    init_git_repo(&repo_dir);

    let mut mgr = WorldlineManager::new(data_dir.clone());
    let cmp = mgr
        .start_challenge(&repo_dir, "Optimize parser latency", None, None)
        .unwrap();
    assert_eq!(
        cmp.challenge_prompt.as_deref(),
        Some("Optimize parser latency")
    );
    assert!(cmp.candidate_a.session_dir.is_some());
    assert!(cmp.candidate_b.session_dir.is_some());
    assert_eq!(mgr.run_registry().runs_for_comparison(&cmp.id).len(), 2);

    // Simulate a crash mid-promotion: primary file corrupted, backup exists, journal in `Applying`.
    let worlds_root = data_dir.join("worlds");
    let backup_dir = worlds_root.join(&cmp.id).join("promotion-backups");
    fs::create_dir_all(&backup_dir).unwrap();
    let backup_path = backup_dir.join("entry-0.bak");
    fs::write(&backup_path, "fn original() {}\n").unwrap();
    fs::write(repo_dir.join("app.rs"), "CORRUPTED_HALF_PROMOTE").unwrap();

    let journal = PromotionJournal {
        version: 1,
        comparison_id: cmp.id.clone(),
        label: WorldlineLabel::A,
        primary_root: fs::canonicalize(&repo_dir).unwrap(),
        merged_tree: "deadbeef".into(),
        phase: PromotionPhase::Applying,
        created_at_ms: 100,
        owner_pid: None,
        entries: vec![PromotionJournalEntry {
            rel_path: "app.rs".into(),
            status: WorldlineFileStatus::Modified,
            existed_before: true,
            backup_path: Some(backup_path),
            applied: true,
        }],
    };
    write_promotion_journal(&worlds_root, &journal).unwrap();

    // Startup recovery rolls back `app.rs` to backup and removes the stale journal.
    let reports = recover_interrupted_promotions(&worlds_root);
    assert_eq!(reports.len(), 1);
    assert_eq!(reports[0].action, "rolled-back");
    assert_eq!(reports[0].restored_files, 1);
    assert_eq!(
        fs::read_to_string(repo_dir.join("app.rs")).unwrap(),
        "fn original() {}\n"
    );

    for d in [data_dir, repo_dir] {
        let _ = fs::remove_dir_all(d);
    }
}

#[cfg(unix)]
#[test]
fn promote_rejects_ancestor_symlink_in_primary_root() {
    use selt_runtime::worldline_journal::stage_promotion_journal;
    use selt_runtime::worldlines::WorldlineChangedFile;
    use std::os::unix::fs::symlink;

    let data_dir = temp_dir("sym-data");
    let repo_dir = temp_dir("sym-repo");
    let outside_dir = temp_dir("sym-outside");
    fs::write(repo_dir.join("base.txt"), "base\n").unwrap();
    init_git_repo(&repo_dir);

    let mut mgr = WorldlineManager::new(data_dir.clone());
    let cmp = mgr.fork_comparison(&repo_dir, None, None).unwrap();

    // Primary has `sub` pointing outside the repo via symlink; staging a promotion
    // targeting `sub/nested.txt` must fail closed before writing or backing up.
    symlink(&outside_dir, repo_dir.join("sub")).unwrap();

    let applied = vec![WorldlineChangedFile {
        rel_path: "sub/nested.txt".into(),
        status: WorldlineFileStatus::Created,
    }];
    let err = stage_promotion_journal(
        &data_dir.join("worlds"),
        &cmp,
        WorldlineLabel::A,
        "deadbeef",
        &applied,
    )
    .unwrap_err();
    assert!(
        err.to_ascii_lowercase().contains("symlink"),
        "expected symlink rejection, got: {err}"
    );
    assert!(!outside_dir.join("nested.txt").exists());

    for d in [data_dir, repo_dir, outside_dir] {
        let _ = fs::remove_dir_all(d);
    }
}

#[test]
fn worker_manager_new_and_locked_or_live_pid_journal_are_not_rolled_back() {
    use selt_runtime::worldline_journal::try_lock_promotions;

    let data_dir = temp_dir("lock-data");
    let repo_dir = temp_dir("lock-repo");
    fs::write(repo_dir.join("app.rs"), "fn original() {}\n").unwrap();
    init_git_repo(&repo_dir);

    let mut mgr = WorldlineManager::new(data_dir.clone());
    let cmp = mgr.fork_comparison(&repo_dir, None, None).unwrap();
    let worlds_root = data_dir.join("worlds");
    let backup_dir = worlds_root.join(&cmp.id).join("promotion-backups");
    fs::create_dir_all(&backup_dir).unwrap();
    let backup_path = backup_dir.join("entry-0.bak");
    fs::write(&backup_path, "fn original() {}\n").unwrap();
    fs::write(repo_dir.join("app.rs"), "IN_FLIGHT_WRITE").unwrap();

    let journal_path = worlds_root.join(&cmp.id).join("promotion-journal.json");
    let make_journal = |owner_pid: Option<u32>| PromotionJournal {
        version: 1,
        comparison_id: cmp.id.clone(),
        label: WorldlineLabel::A,
        primary_root: fs::canonicalize(&repo_dir).unwrap(),
        merged_tree: "deadbeef".into(),
        phase: PromotionPhase::Applying,
        created_at_ms: 100,
        owner_pid,
        entries: vec![PromotionJournalEntry {
            rel_path: "app.rs".into(),
            status: WorldlineFileStatus::Modified,
            existed_before: true,
            backup_path: Some(backup_path.clone()),
            applied: true,
        }],
    };
    write_promotion_journal(&worlds_root, &make_journal(None)).unwrap();

    // 1. Background worker `WorldlineManager::new` must NOT roll back active journals.
    let mut worker_mgr = WorldlineManager::new(data_dir.clone());
    assert!(worker_mgr.take_recovery_reports().is_empty());
    assert!(journal_path.exists());
    assert_eq!(
        fs::read_to_string(repo_dir.join("app.rs")).unwrap(),
        "IN_FLIGHT_WRITE"
    );

    // 2. While promotion lock is held, recovery skips immediately.
    let lock = try_lock_promotions(&worlds_root).unwrap().unwrap();
    assert!(recover_interrupted_promotions(&worlds_root).is_empty());
    assert!(journal_path.exists());
    drop(lock);

    // 3. While owner_pid is alive, recovery leaves the journal untouched.
    write_promotion_journal(&worlds_root, &make_journal(Some(std::process::id()))).unwrap();
    assert!(recover_interrupted_promotions(&worlds_root).is_empty());
    assert!(journal_path.exists());
    assert_eq!(
        fs::read_to_string(repo_dir.join("app.rs")).unwrap(),
        "IN_FLIGHT_WRITE"
    );

    // 4. Unlocked journal with no live owner_pid recovers on `open_with_recovery`.
    write_promotion_journal(&worlds_root, &make_journal(None)).unwrap();
    let mut startup_mgr = WorldlineManager::open_with_recovery(data_dir.clone());
    let reports = startup_mgr.take_recovery_reports();
    assert_eq!(reports.len(), 1);
    assert_eq!(reports[0].action, "rolled-back");
    assert_eq!(
        fs::read_to_string(repo_dir.join("app.rs")).unwrap(),
        "fn original() {}\n"
    );

    for d in [data_dir, repo_dir] {
        let _ = fs::remove_dir_all(d);
    }
}
