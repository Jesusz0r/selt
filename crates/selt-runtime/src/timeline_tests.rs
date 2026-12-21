use super::*;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

static SEQ: AtomicU64 = AtomicU64::new(0);

fn temp_root(label: &str) -> PathBuf {
    let n = SEQ.fetch_add(1, Ordering::Relaxed);
    let dir =
        std::env::temp_dir().join(format!("selt-timeline-{label}-{}-{n}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

#[test]
fn sidecar_lifecycle_captures_baseline_snapshot_and_supports_hunk_and_file_revert() {
    let root = temp_root("lifecycle");
    fs::create_dir_all(root.join("src")).unwrap();
    fs::write(root.join("src/app.rs"), "fn a() {}\nfn b() {}\nfn c() {}\n").unwrap();

    let mut store = TimelineReviewStore::new();
    store.record_sidecar_event(
        Some(&root),
        &SidecarEvent {
            terminal_id: "term-1".into(),
            generation: 1,
            kind: SidecarEventKind::AgentStart {
                run_id: Some("run-1".into()),
            },
        },
    );
    store.record_sidecar_event(
        Some(&root),
        &SidecarEvent {
            terminal_id: "term-1".into(),
            generation: 1,
            kind: SidecarEventKind::ToolStart {
                name: "edit_file".into(),
                path: Some("src/app.rs".into()),
            },
        },
    );

    let edited = "fn a() { 1 }\nfn b() {}\nfn c() { 3 }\n";
    fs::write(root.join("src/app.rs"), edited).unwrap();
    store.record_sidecar_event(
        Some(&root),
        &SidecarEvent {
            terminal_id: "term-1".into(),
            generation: 1,
            kind: SidecarEventKind::ToolEnd {
                name: "edit_file".into(),
                ok: true,
                path: Some("src/app.rs".into()),
            },
        },
    );

    let evs = store.events_for("term-1");
    assert_eq!(evs.len(), 2);
    assert!(
        evs.iter()
            .all(|e| e.state_id.as_deref().is_some_and(|s| s.len() == 16))
    );
    assert_ne!(evs[0].state_id, evs[1].state_id);
    assert_eq!(store.modified_count("term-1"), 1);
    let (_, _, hunks) = store.hunks_for_file("term-1", &root, "src/app.rs").unwrap();
    assert_eq!(hunks.len(), 2);

    // Accept first hunk -> baseline advances, still 1 hunk left.
    let acc = store
        .accept_hunk("term-1", "src/app.rs", edited, &hunks[0].spec)
        .unwrap();
    assert!(!acc.fully_accepted);
    let (_, cur2, hunks2) = store.hunks_for_file("term-1", &root, "src/app.rs").unwrap();
    assert_eq!(hunks2.len(), 1);

    // Revert remaining hunk -> disk matches accepted baseline, review entry cleared.
    let rev = store
        .revert_hunk("term-1", &root, "src/app.rs", &cur2, &hunks2[0].spec)
        .unwrap();
    assert!(rev.fully_reverted);
    assert_eq!(store.modified_count("term-1"), 0);
    assert_eq!(
        fs::read_to_string(root.join("src/app.rs")).unwrap(),
        "fn a() { 1 }\nfn b() {}\nfn c() {}\n"
    );

    // Newly created file revert removes the file and returns previous content + baseline for Undo.
    store.capture_baseline_if_missing("term-1", &root, "src/new.rs");
    fs::write(root.join("src/new.rs"), "pub const X: i32 = 1;\n").unwrap();
    store.record_sidecar_event(
        Some(&root),
        &SidecarEvent {
            terminal_id: "term-1".into(),
            generation: 1,
            kind: SidecarEventKind::ToolEnd {
                name: "write_file".into(),
                ok: true,
                path: Some("src/new.rs".into()),
            },
        },
    );
    assert_eq!(
        store.reviewed_file("term-1", "src/new.rs").unwrap().status,
        ReviewFileStatus::Created
    );
    let outcome = store.revert_file("term-1", &root, "src/new.rs").unwrap();
    assert_eq!(
        outcome.previous_disk.as_deref(),
        Some("pub const X: i32 = 1;\n")
    );
    assert_eq!(outcome.baseline, None);
    assert!(!root.join("src/new.rs").exists());

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn fail_closed_revert_rejects_stale_hash_and_undo_restores_review_tracking() {
    let root = temp_root("fail-closed");
    fs::create_dir_all(root.join("src")).unwrap();
    let baseline = "let x = 1;\n";
    let first_edit = "let x = 2;\n";
    fs::write(root.join("src/main.rs"), baseline).unwrap();

    let mut store = TimelineReviewStore::new();
    store.capture_baseline_if_missing("term-1", &root, "src/main.rs");
    fs::write(root.join("src/main.rs"), first_edit).unwrap();
    store.record_sidecar_event(
        Some(&root),
        &SidecarEvent {
            terminal_id: "term-1".into(),
            generation: 1,
            kind: SidecarEventKind::ToolEnd {
                name: "edit_file".into(),
                ok: true,
                path: Some("src/main.rs".into()),
            },
        },
    );

    let sha_v1 = content_sha256_hex(first_edit.as_bytes());
    // Concurrent external modification invalidates the expected SHA.
    fs::write(root.join("src/main.rs"), "let x = 999;\n").unwrap();
    let err = store
        .revert_file_checked("term-1", &root, "src/main.rs", Some(&sha_v1))
        .unwrap_err();
    assert!(err.contains("changed on disk"));
    assert_eq!(store.modified_count("term-1"), 1);

    // Refresh digest -> revert succeeds and returns baseline for Undo.
    let sha_v2 = content_sha256_hex(b"let x = 999;\n");
    let out = store
        .revert_file_checked("term-1", &root, "src/main.rs", Some(&sha_v2))
        .unwrap();
    assert_eq!(out.baseline.as_deref(), Some(baseline));
    assert_eq!(out.previous_disk.as_deref(), Some("let x = 999;\n"));
    assert_eq!(store.modified_count("term-1"), 0);

    // Undo restores both disk and TimelineReviewStore baseline/modified tracking.
    fs::write(root.join("src/main.rs"), "let x = 999;\n").unwrap();
    store.restore_reverted_file("term-1", "src/main.rs", out.baseline, "let x = 999;\n");
    assert_eq!(store.modified_count("term-1"), 1);
    let (_, _, hunks) = store
        .hunks_for_file("term-1", &root, "src/main.rs")
        .unwrap();
    assert_eq!(hunks.len(), 1);

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn restore_event_snapshot_and_accept_all_work_atomically() {
    let root = temp_root("restore-snap");
    fs::create_dir_all(root.join("src")).unwrap();
    fs::write(root.join("src/a.rs"), "v0\n").unwrap();

    let mut store = TimelineReviewStore::new();
    store.capture_baseline_if_missing("term-1", &root, "src/a.rs");
    fs::write(root.join("src/a.rs"), "v1\n").unwrap();
    store.record_sidecar_event(
        Some(&root),
        &SidecarEvent {
            terminal_id: "term-1".into(),
            generation: 1,
            kind: SidecarEventKind::ToolEnd {
                name: "edit_file".into(),
                ok: true,
                path: Some("src/a.rs".into()),
            },
        },
    );
    let seq_v1 = store.events_for("term-1").last().unwrap().seq;

    fs::write(root.join("src/a.rs"), "v2\n").unwrap();
    store.record_disk_change("term-1", &root, "src/a.rs");

    let (rel, restored) = store
        .restore_event_snapshot("term-1", &root, seq_v1)
        .unwrap();
    assert_eq!(rel, "src/a.rs");
    assert_eq!(restored, "v1\n");
    assert_eq!(fs::read_to_string(root.join("src/a.rs")).unwrap(), "v1\n");
    assert_eq!(store.modified_count("term-1"), 1);

    assert_eq!(store.accept_all_files("term-1"), 1);
    assert_eq!(store.modified_count("term-1"), 0);

    let _ = fs::remove_dir_all(&root);
}

#[cfg(unix)]
#[test]
fn fail_closed_revert_rejects_symlinks() {
    use std::os::unix::fs::symlink;

    let root = temp_root("symlink");
    let outside = temp_root("symlink-outside");
    let target = outside.join("secret.txt");
    fs::write(&target, "do not touch\n").unwrap();
    symlink(&target, root.join("link.txt")).unwrap();

    let mut store = TimelineReviewStore::new();
    store.capture_baseline_if_missing("term-1", &root, "link.txt");
    let err = store.revert_file("term-1", &root, "link.txt").unwrap_err();
    assert!(err.contains("symlink"));
    assert_eq!(fs::read_to_string(&target).unwrap(), "do not touch\n");

    let _ = fs::remove_dir_all(&root);
    let _ = fs::remove_dir_all(&outside);
}

#[test]
fn timeline_evicts_oldest_past_400_cap_and_steps_clamped() {
    let mut store = TimelineReviewStore::new();
    for i in 0..420 {
        store.record_sidecar_event(
            None,
            &SidecarEvent {
                terminal_id: "term-1".into(),
                generation: 1,
                kind: SidecarEventKind::ToolEnd {
                    name: "edit_file".into(),
                    ok: true,
                    path: Some(format!("src/f{i}.rs")),
                },
            },
        );
    }
    let evs = store.events_for("term-1");
    assert_eq!(evs.len(), MAX_TIMELINE_EVENTS);
    assert_eq!(evs.first().unwrap().seq, 21);
    assert_eq!(evs.last().unwrap().seq, 420);
    assert_eq!(step_timeline_index(3, 0, -1), None);
    assert_eq!(step_timeline_index(3, 0, 1), Some(1));
    assert_eq!(step_timeline_index(3, 2, 1), None);
}

#[test]
fn timeline_filters_readonly_tools_dedups_watcher_echoes_and_coalesces_bursts() {
    let root = temp_root("burst");
    fs::create_dir_all(root.join("src")).unwrap();
    fs::write(root.join("src/app.rs"), "v0\n").unwrap();

    let mut store = TimelineReviewStore::new();
    for tool in ["read_file", "grep", "glob", "list_files", "bash"] {
        store.record_sidecar_event(
            Some(&root),
            &SidecarEvent {
                terminal_id: "term-1".into(),
                generation: 1,
                kind: SidecarEventKind::ToolEnd {
                    name: tool.into(),
                    ok: true,
                    path: Some("src/app.rs".into()),
                },
            },
        );
    }
    assert!(
        store.events_for("term-1").is_empty(),
        "read-only and bash tools must not spam timeline dots"
    );

    // Mutating edit creates 1 dot; identical watcher echo creates 0 extra dots.
    store.capture_baseline_if_missing("term-1", &root, "src/app.rs");
    fs::write(root.join("src/app.rs"), "v1\n").unwrap();
    store.record_sidecar_event(
        Some(&root),
        &SidecarEvent {
            terminal_id: "term-1".into(),
            generation: 1,
            kind: SidecarEventKind::ToolEnd {
                name: "edit_file".into(),
                ok: true,
                path: Some("src/app.rs".into()),
            },
        },
    );
    store.record_disk_change("term-1", &root, "src/app.rs");
    store.record_disk_change("term-1", &root, "src");
    assert_eq!(store.events_for("term-1").len(), 1);

    // Burst of 50 file writes during a build coalesces into a single DiskChange dot.
    for i in 0..50 {
        let rel = format!("src/gen_{i}.rs");
        fs::write(root.join(&rel), format!("pub const N: usize = {i};\n")).unwrap();
        store.record_disk_change("term-1", &root, &rel);
    }
    assert_eq!(
        store.events_for("term-1").len(),
        2,
        "burst writes must coalesce into one DiskChange dot"
    );

    let _ = fs::remove_dir_all(&root);
}

#[cfg(unix)]
#[test]
fn revert_hunk_rejects_symlinks() {
    use std::os::unix::fs::symlink;

    let root = temp_root("hunk-symlink");
    let outside = temp_root("hunk-symlink-outside");
    let target = outside.join("secret.txt");
    fs::write(&target, "line1\nline2\n").unwrap();
    symlink(&target, root.join("link.txt")).unwrap();

    let mut store = TimelineReviewStore::new();
    store.capture_baseline_if_missing("term-1", &root, "link.txt");
    let hunks = compute_review_hunks("line1\nline2\n", "line1\nchanged\n");
    let err = store
        .revert_hunk(
            "term-1",
            &root,
            "link.txt",
            "line1\nchanged\n",
            &hunks[0].spec,
        )
        .unwrap_err();
    assert!(err.contains("symlink"), "got: {err}");
    assert_eq!(fs::read_to_string(&target).unwrap(), "line1\nline2\n");

    let _ = fs::remove_dir_all(&root);
    let _ = fs::remove_dir_all(&outside);
}

#[test]
fn last_snapshot_cache_is_bounded_and_cleared_on_accept_all() {
    let mut store = TimelineReviewStore::new();
    let st = store.by_terminal.entry("term-1".into()).or_default();
    for i in 0..320 {
        st.record_last_snapshot(format!("src/f{i}.rs"), Some("x".repeat(128)));
    }
    assert!(
        st.last_snapshot_by_path.len() <= MAX_LAST_SNAPSHOT_ENTRIES,
        "len={}",
        st.last_snapshot_by_path.len()
    );
    assert!(st.last_snapshot_bytes <= MAX_LAST_SNAPSHOT_TOTAL_BYTES);

    // Byte cap evicts older large entries.
    for i in 0..10 {
        st.record_last_snapshot(format!("big/b{i}.txt"), Some("y".repeat(2 * 1024 * 1024)));
    }
    assert!(st.last_snapshot_bytes <= MAX_LAST_SNAPSHOT_TOTAL_BYTES);
    assert!(st.last_snapshot_by_path.len() <= 5);

    store.accept_all_files("term-1");
    let st = store.by_terminal.get("term-1").unwrap();
    assert!(st.last_snapshot_by_path.is_empty());
    assert_eq!(st.last_snapshot_bytes, 0);
}

#[test]
fn timeline_coalesces_inflight_watcher_races_failed_edits_same_file_edits_and_empty_runs() {
    let root = temp_root("coalesce");
    fs::create_dir_all(root.join("src")).unwrap();
    fs::write(root.join("src/a.rs"), "v0\n").unwrap();

    let mut store = TimelineReviewStore::new();

    // 1. In-flight watcher race: ToolStart -> write -> premature DiskChange -> ToolEnd = 1 Tool dot.
    store.record_sidecar_event(
        Some(&root),
        &SidecarEvent {
            terminal_id: "term-1".into(),
            generation: 1,
            kind: SidecarEventKind::ToolStart {
                name: "edit_file".into(),
                path: Some("src/a.rs".into()),
            },
        },
    );
    fs::write(root.join("src/a.rs"), "v1\n").unwrap();
    store.record_disk_change("term-1", &root, "src/a.rs");
    store.record_sidecar_event(
        Some(&root),
        &SidecarEvent {
            terminal_id: "term-1".into(),
            generation: 1,
            kind: SidecarEventKind::ToolEnd {
                name: "edit_file".into(),
                ok: true,
                path: Some("src/a.rs".into()),
            },
        },
    );
    let evs = store.events_for("term-1");
    assert_eq!(evs.len(), 1);
    assert!(matches!(
        &evs[0].kind,
        TimelineEventKind::Tool {
            rel_path: Some(p),
            ok: true,
            ..
        } if p == "src/a.rs"
    ));
    assert_eq!(evs[0].snapshot_content.as_deref(), Some("v1\n"));

    // 2. Failed edit with unchanged disk produces 0 extra dots.
    store.record_sidecar_event(
        Some(&root),
        &SidecarEvent {
            terminal_id: "term-1".into(),
            generation: 1,
            kind: SidecarEventKind::ToolStart {
                name: "edit_file".into(),
                path: Some("src/a.rs".into()),
            },
        },
    );
    store.record_sidecar_event(
        Some(&root),
        &SidecarEvent {
            terminal_id: "term-1".into(),
            generation: 1,
            kind: SidecarEventKind::ToolEnd {
                name: "edit_file".into(),
                ok: false,
                path: Some("src/a.rs".into()),
            },
        },
    );
    assert_eq!(store.events_for("term-1").len(), 1);

    // 3. Consecutive edits to the same file coalesce into 1 Tool dot holding the latest snapshot.
    for content in ["v2\n", "v3\n"] {
        store.record_sidecar_event(
            Some(&root),
            &SidecarEvent {
                terminal_id: "term-1".into(),
                generation: 1,
                kind: SidecarEventKind::ToolStart {
                    name: "edit_file".into(),
                    path: Some("src/a.rs".into()),
                },
            },
        );
        fs::write(root.join("src/a.rs"), content).unwrap();
        store.record_sidecar_event(
            Some(&root),
            &SidecarEvent {
                terminal_id: "term-1".into(),
                generation: 1,
                kind: SidecarEventKind::ToolEnd {
                    name: "edit_file".into(),
                    ok: true,
                    path: Some("src/a.rs".into()),
                },
            },
        );
    }
    let evs = store.events_for("term-1");
    assert_eq!(evs.len(), 1);
    assert_eq!(evs[0].snapshot_content.as_deref(), Some("v3\n"));

    // 4. Empty read-only run (AgentStart -> AgentSettled) collapses to 1 AgentSettled dot.
    store.record_sidecar_event(
        Some(&root),
        &SidecarEvent {
            terminal_id: "term-1".into(),
            generation: 1,
            kind: SidecarEventKind::AgentStart {
                run_id: Some("run-ro".into()),
            },
        },
    );
    store.record_sidecar_event(
        Some(&root),
        &SidecarEvent {
            terminal_id: "term-1".into(),
            generation: 1,
            kind: SidecarEventKind::AgentSettled {
                outcome: Some("success".into()),
                critical_class: None,
            },
        },
    );
    let evs = store.events_for("term-1");
    assert_eq!(evs.len(), 2);
    assert!(matches!(
        &evs[1].kind,
        TimelineEventKind::AgentSettled {
            outcome: Some(o),
        } if o == "success"
    ));

    // 5. Un-restorable binary/non-UTF-8 disk change produces 0 extra dots.
    fs::write(root.join("src/blob.bin"), [0xff, 0xfe, 0x00, 0x80]).unwrap();
    store.record_disk_change("term-1", &root, "src/blob.bin");
    assert_eq!(store.events_for("term-1").len(), 2);

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn review_scope_shares_project_state_and_reconciles_git_snapshots() {
    let root = temp_root("timeline-review-scope");
    fs::create_dir_all(root.join("src")).unwrap();
    fs::write(root.join("src/shared.rs"), "pub fn v() -> i32 { 1 }\n").unwrap();

    let mut store = TimelineReviewStore::new();
    let proj_scope = ReviewScope::Project("proj-1".into());
    store.bind_terminal_scope("root-term", proj_scope.clone());
    store.bind_terminal_scope("child-term", proj_scope.clone());

    // Child edits src/shared.rs; root sees the same single-owner project scope.
    store.record_sidecar_event(
        Some(&root),
        &SidecarEvent {
            terminal_id: "child-term".into(),
            generation: 1,
            kind: SidecarEventKind::ToolStart {
                name: "edit_file".into(),
                path: Some("src/shared.rs".into()),
            },
        },
    );
    fs::write(root.join("src/shared.rs"), "pub fn v() -> i32 { 42 }\n").unwrap();
    store.record_sidecar_event(
        Some(&root),
        &SidecarEvent {
            terminal_id: "child-term".into(),
            generation: 1,
            kind: SidecarEventKind::ToolEnd {
                name: "edit_file".into(),
                ok: true,
                path: Some("src/shared.rs".into()),
            },
        },
    );
    assert_eq!(store.modified_count_for_scope(&proj_scope), 1);
    assert_eq!(store.modified_count("root-term"), 1);

    // Closing the child tab clears its timeline dots but preserves the project review state.
    store.remove_terminal("child-term");
    assert!(store.events_for("child-term").is_empty());
    assert_eq!(store.modified_count_for_scope(&proj_scope), 1);

    // Git snapshot adds an external edit, keeps accepted files hidden until re-edited,
    // and clears files once no longer dirty in Git (e.g. external commit).
    fs::write(root.join("src/ext.rs"), "pub const E: i32 = 2;\n").unwrap();
    let snap = GitReviewSnapshot {
        is_repo: true,
        changes: vec![
            GitReviewEntry {
                rel_path: "src/shared.rs".into(),
                status: ReviewFileStatus::Modified,
                head_text: Some("pub fn v() -> i32 { 1 }\n".into()),
                disk_text: None,
                disk_sha256: None,
            },
            GitReviewEntry {
                rel_path: "src/ext.rs".into(),
                status: ReviewFileStatus::Modified,
                head_text: Some("pub const E: i32 = 1;\n".into()),
                disk_text: None,
                disk_sha256: None,
            },
        ],
    };
    assert!(store.reconcile_git_snapshot(&proj_scope, &root, &snap));
    assert_eq!(store.modified_count_for_scope(&proj_scope), 2);

    // Accept src/ext.rs: stays hidden across identical Git snapshot polls.
    store.accept_file_in_scope(&proj_scope, Some(&root), "src/ext.rs");
    assert_eq!(store.modified_count_for_scope(&proj_scope), 1);
    assert!(!store.reconcile_git_snapshot(&proj_scope, &root, &snap));
    assert_eq!(store.modified_count_for_scope(&proj_scope), 1);

    // Re-editing src/ext.rs re-surfaces it immediately.
    fs::write(root.join("src/ext.rs"), "pub const E: i32 = 3;\n").unwrap();
    assert!(store.reconcile_git_snapshot(&proj_scope, &root, &snap));
    assert_eq!(store.modified_count_for_scope(&proj_scope), 2);

    // External commit (empty Git dirty list) clears git-backed entries cleanly.
    let clean = GitReviewSnapshot {
        is_repo: true,
        changes: Vec::new(),
    };
    assert!(store.reconcile_git_snapshot(&proj_scope, &root, &clean));
    assert_eq!(store.modified_count_for_scope(&proj_scope), 0);

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn tool_end_without_tool_start_does_not_fabricate_created_and_yields_to_git_head() {
    let root = temp_root("unknown-baseline");
    let file = root.join("tracked.rs");
    fs::write(&file, "fn v1() {}\n").unwrap();

    let mut store = TimelineReviewStore::new();
    // ToolEnd arrives without a preceding ToolStart baseline capture.
    store.record_sidecar_event(
        Some(&root),
        &SidecarEvent {
            terminal_id: "term-1".into(),
            generation: 1,
            kind: SidecarEventKind::ToolEnd {
                name: "edit_file".into(),
                ok: true,
                path: Some("tracked.rs".into()),
            },
        },
    );
    let reviewed = store.reviewed_file("term-1", "tracked.rs").unwrap();
    assert_eq!(reviewed.status, ReviewFileStatus::Modified);

    // Must refuse destructive revert while baseline is unknown.
    let err = store
        .revert_file("term-1", &root, "tracked.rs")
        .unwrap_err();
    assert!(err.contains("unknown"));
    assert_eq!(fs::read_to_string(&file).unwrap(), "fn v1() {}\n");

    let hunks = compute_review_hunks("", "fn v1() {}\n");
    let hunk_err = store
        .revert_hunk(
            "term-1",
            &root,
            "tracked.rs",
            "fn v1() {}\n",
            &hunks[0].spec,
        )
        .unwrap_err();
    assert!(hunk_err.contains("unknown"));
    assert_eq!(fs::read_to_string(&file).unwrap(), "fn v1() {}\n");

    // Git reconcile supplies the real HEAD baseline so revert restores v0 cleanly.
    let scope = store.scope_for_terminal("term-1");
    let snap = GitReviewSnapshot {
        is_repo: true,
        changes: vec![GitReviewEntry {
            rel_path: "tracked.rs".into(),
            status: ReviewFileStatus::Modified,
            head_text: Some("fn v0() {}\n".into()),
            disk_text: None,
            disk_sha256: None,
        }],
    };
    assert!(store.reconcile_git_snapshot(&scope, &root, &snap));
    store.revert_file("term-1", &root, "tracked.rs").unwrap();
    assert_eq!(fs::read_to_string(&file).unwrap(), "fn v0() {}\n");

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn accept_while_mutating_tool_in_flight_preserves_baseline_anchor() {
    let root = temp_root("accept-inflight");
    let file = root.join("app.rs");
    fs::write(&file, "v0\n").unwrap();

    let mut store = TimelineReviewStore::new();
    let scope = store.scope_for_terminal("term-1");
    store.record_sidecar_event(
        Some(&root),
        &SidecarEvent {
            terminal_id: "term-1".into(),
            generation: 1,
            kind: SidecarEventKind::ToolStart {
                name: "edit_file".into(),
                path: Some("app.rs".into()),
            },
        },
    );
    store.accept_file_in_scope(&scope, Some(&root), "app.rs");
    fs::write(&file, "v1\n").unwrap();
    store.record_sidecar_event(
        Some(&root),
        &SidecarEvent {
            terminal_id: "term-1".into(),
            generation: 1,
            kind: SidecarEventKind::ToolEnd {
                name: "edit_file".into(),
                ok: true,
                path: Some("app.rs".into()),
            },
        },
    );

    let reviewed = store.reviewed_file("term-1", "app.rs").unwrap();
    assert_eq!(reviewed.status, ReviewFileStatus::Modified);
    store.revert_file("term-1", &root, "app.rs").unwrap();
    assert_eq!(fs::read_to_string(&file).unwrap(), "v0\n");

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn delegated_file_change_upgrades_watcher_folds_same_source_and_restores_snapshot() {
    let root = temp_root("delegated-timeline");
    fs::create_dir_all(root.join("src")).unwrap();
    fs::write(root.join("src/a.rs"), "v0\n").unwrap();

    let mut store = TimelineReviewStore::new();
    store.capture_baseline_if_missing("parent", &root, "src/a.rs");

    // Non-mutating tool and traversal path are ignored.
    assert!(!store.record_delegated_file_change(
        "parent",
        "worker-a",
        &root,
        "read_file",
        "src/a.rs",
    ));
    assert!(!store.record_delegated_file_change(
        "parent",
        "worker-a",
        &root,
        "edit_file",
        "../outside.rs",
    ));
    assert!(store.events_for("parent").is_empty());

    // Watcher fires before delegated attribution arrives -> upgraded in place.
    fs::write(root.join("src/a.rs"), "v1\n").unwrap();
    store.record_disk_change("parent", &root, "src/a.rs");
    assert_eq!(store.events_for("parent").len(), 1);
    assert!(matches!(
        store.events_for("parent")[0].kind,
        TimelineEventKind::DiskChange { .. }
    ));

    assert!(store.record_delegated_file_change(
        "parent",
        "worker-a",
        &root,
        "edit_file",
        "src/a.rs",
    ));
    let evs1 = store.events_for("parent");
    assert_eq!(evs1.len(), 1);
    assert_eq!(evs1[0].source_label.as_deref(), Some("worker-a"));
    assert_eq!(evs1[0].snapshot_content.as_deref(), Some("v1\n"));
    assert!(matches!(
        &evs1[0].kind,
        TimelineEventKind::Tool {
            name,
            rel_path: Some(p),
            ok: true,
        } if name == "edit_file" && p == "src/a.rs"
    ));

    // Consecutive edit on same file from same delegated source folds into one dot.
    fs::write(root.join("src/a.rs"), "v2\n").unwrap();
    assert!(store.record_delegated_file_change(
        "parent",
        "worker-a",
        &root,
        "edit_file",
        "src/a.rs",
    ));
    let evs2 = store.events_for("parent");
    assert_eq!(evs2.len(), 1);
    assert_eq!(evs2[0].snapshot_content.as_deref(), Some("v2\n"));
    let seq_v2 = evs2[0].seq;
    let state_v2 = evs2[0].state_id.clone();

    // Edit from a distinct delegated source (`bg-1`) preserves a separate dot.
    fs::write(root.join("src/a.rs"), "v3\n").unwrap();
    assert!(store.record_delegated_file_change("parent", "bg-1", &root, "edit", "src/a.rs"));
    let evs3 = store.events_for("parent");
    assert_eq!(evs3.len(), 2);
    assert_eq!(evs3[1].source_label.as_deref(), Some("bg-1"));
    assert_eq!(evs3[1].snapshot_content.as_deref(), Some("v3\n"));
    assert_ne!(evs3[1].state_id, state_v2);

    // Snapshot restore works on delegated dots.
    let (rel, restored) = store
        .restore_event_snapshot("parent", &root, seq_v2)
        .unwrap();
    assert_eq!(rel, "src/a.rs");
    assert_eq!(restored, "v2\n");
    assert_eq!(fs::read_to_string(root.join("src/a.rs")).unwrap(), "v2\n");

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn parent_own_edit_after_delegated_edit_does_not_overwrite_or_inherit_source_label() {
    let root = temp_root("parent-after-delegated");
    fs::create_dir_all(root.join("src")).unwrap();
    fs::write(root.join("src/a.rs"), "v0\n").unwrap();

    let mut store = TimelineReviewStore::new();
    store.capture_baseline_if_missing("parent", &root, "src/a.rs");

    fs::write(root.join("src/a.rs"), "v1\n").unwrap();
    assert!(store.record_delegated_file_change(
        "parent",
        "worker-a",
        &root,
        "edit_file",
        "src/a.rs",
    ));

    fs::write(root.join("src/a.rs"), "v2\n").unwrap();
    store.record_sidecar_event(
        Some(&root),
        &SidecarEvent {
            terminal_id: "parent".into(),
            generation: 1,
            kind: SidecarEventKind::ToolEnd {
                name: "edit_file".into(),
                ok: true,
                path: Some("src/a.rs".into()),
            },
        },
    );

    let evs = store.events_for("parent");
    assert_eq!(evs.len(), 2);
    assert_eq!(evs[0].source_label.as_deref(), Some("worker-a"));
    assert_eq!(evs[0].snapshot_content.as_deref(), Some("v1\n"));
    assert_eq!(evs[1].source_label, None);
    assert_eq!(evs[1].snapshot_content.as_deref(), Some("v2\n"));

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn delegated_multi_file_subagent_survives_watcher_burst_coalescing_and_parent_settle() {
    let root = temp_root("delegated-burst-settle");
    fs::create_dir_all(root.join("src")).unwrap();
    fs::write(root.join("src/a.rs"), "v0a\n").unwrap();
    fs::write(root.join("src/b.rs"), "v0b\n").unwrap();

    let mut store = TimelineReviewStore::new();
    store.record_sidecar_event(
        Some(&root),
        &SidecarEvent {
            terminal_id: "parent".into(),
            generation: 1,
            kind: SidecarEventKind::AgentStart {
                run_id: Some("run-1".into()),
            },
        },
    );
    store.capture_baseline_if_missing("parent", &root, "src/a.rs");
    store.capture_baseline_if_missing("parent", &root, "src/b.rs");

    // Watcher fires for both files inside CHANGE_BURST_MS, coalescing `a.rs` into `b.rs`.
    fs::write(root.join("src/a.rs"), "v1a\n").unwrap();
    store.record_disk_change("parent", &root, "src/a.rs");
    fs::write(root.join("src/b.rs"), "v1b\n").unwrap();
    store.record_disk_change("parent", &root, "src/b.rs");

    // Parent settles before bg-1 finishes.
    store.record_sidecar_event(
        Some(&root),
        &SidecarEvent {
            terminal_id: "parent".into(),
            generation: 1,
            kind: SidecarEventKind::AgentSettled {
                outcome: Some("success".into()),
                critical_class: None,
            },
        },
    );

    assert!(store.record_delegated_file_change("parent", "bg-1", &root, "edit", "src/a.rs"));
    assert!(store.record_delegated_file_change("parent", "bg-1", &root, "edit", "src/b.rs"));

    let evs = store.events_for("parent");
    assert!(
        evs.iter()
            .all(|ev| !matches!(ev.kind, TimelineEventKind::DiskChange { .. })),
        "no DiskChange dot should remain after delegated attribution: {evs:?}"
    );
    let delegated: Vec<_> = evs
        .iter()
        .filter(|ev| ev.source_label.as_deref() == Some("bg-1"))
        .collect();
    assert_eq!(delegated.len(), 2);
    assert!(matches!(
        &delegated[0].kind,
        TimelineEventKind::Tool {
            rel_path: Some(p),
            ok: true,
            ..
        } if p == "src/b.rs"
    ));
    assert_eq!(delegated[0].snapshot_content.as_deref(), Some("v1b\n"));
    assert!(matches!(
        &delegated[1].kind,
        TimelineEventKind::Tool {
            rel_path: Some(p),
            ok: true,
            ..
        } if p == "src/a.rs"
    ));
    assert_eq!(delegated[1].snapshot_content.as_deref(), Some("v1a\n"));

    let _ = fs::remove_dir_all(&root);
}
