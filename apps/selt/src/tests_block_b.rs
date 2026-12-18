use std::fs;

use selt_runtime::commit_message::{CommitDiffFile, CommitFileStatus};
use selt_runtime::github::{GithubIntakeResult, extract_github_checklist_items};

use crate::app::{ActiveModal, AppState};
use crate::settings::SettingsTab;
use crate::tests::{temp_dir, test_runtime_with};

#[test]
fn settings_mcp_tab_and_project_permission_rules_work_end_to_end() {
    let data_dir = temp_dir("blockb-mcp-data");
    let proj = temp_dir("blockb-mcp-proj");
    fs::create_dir_all(&proj).unwrap();

    let mut state = AppState::with_data_dir(data_dir.clone());
    state.open_project_dir(&proj).unwrap();
    state.set_active_modal(ActiveModal::Settings);
    state.settings_tab = SettingsTab::Mcp;
    state.refresh_mcp_inventory();

    let mut rt = test_runtime_with(state);
    rt.frame(1.0 / 60.0);

    // Add GitHub preset MCP server -> persisted to isolated data_dir/mcp.json.
    rt.click("mcp-preset-github");
    rt.frame(1.0 / 60.0);
    assert!(rt.find("mcp-server-github").is_some());
    assert!(data_dir.join("mcp.json").is_file());

    // Disable and re-enable it.
    rt.click("mcp-toggle-github");
    rt.frame(1.0 / 60.0);
    assert!(rt.state.mcp_ui.servers[0].disabled);
    rt.click("mcp-toggle-github");
    rt.frame(1.0 / 60.0);
    assert!(!rt.state.mcp_ui.servers[0].disabled);

    // Remove preset server.
    rt.click("mcp-remove-github");
    rt.frame(1.0 / 60.0);
    assert!(rt.state.mcp_ui.servers.is_empty());

    // Switch to Agent & Alerts -> add/remove/clear per-project allow rules.
    rt.click("settings-tab-agent");
    rt.frame(1.0 / 60.0);
    rt.update(|s, _| {
        s.perm_rule_input.text = "cargo test".into();
    });
    rt.frame(1.0 / 60.0);
    rt.click("perm-add-btn");
    rt.frame(1.0 / 60.0);
    assert_eq!(rt.state.project_permissions.bash_allow, vec!["cargo test"]);
    assert!(rt.find("perm-rule-0").is_some());

    rt.click("perm-remove-0");
    rt.frame(1.0 / 60.0);
    assert!(rt.state.project_permissions.bash_allow.is_empty());

    let _ = fs::remove_dir_all(&data_dir);
    let _ = fs::remove_dir_all(&proj);
}

#[test]
fn github_intake_modal_imports_checklist_to_plan_board_and_commit_modal_edits_and_toasts() {
    let data_dir = temp_dir("blockb-modals-data");
    let proj = temp_dir("blockb-modals-proj");
    fs::create_dir_all(proj.join("src")).unwrap();
    fs::write(proj.join("src/app.rs"), "pub fn run() {}\n").unwrap();

    let mut state = AppState::with_data_dir(data_dir.clone());
    state.open_project_dir(&proj).unwrap();
    let _tid = state.terminals.seed_demo_tab("agent", b"ready\r\n");

    let mut rt = test_runtime_with(state);
    rt.frame(1.0 / 60.0);

    // Populate GitHub modal with a PR containing checklist items.
    let body =
        "Fixes auth:\n- [ ] Update `src/app.rs` error handling\n- [ ] Add regression tests\n";
    let checklist = extract_github_checklist_items(body);
    assert_eq!(checklist.len(), 2);
    rt.update(|s, _| {
        s.set_active_modal(ActiveModal::Github);
        s.apply_github_intake_result(GithubIntakeResult {
            reference_label: "acme/selt#99".into(),
            kind_label: "PR".into(),
            title: "Fix auth error handling".into(),
            body_preview: body.into(),
            checklist_items: checklist,
            draft: "Work on acme/selt#99".into(),
            fetched_metadata: true,
        });
    });
    rt.frame(1.0 / 60.0);
    assert!(rt.find("github-intake-modal").is_some());
    assert!(rt.find("github-check-0").is_some());
    assert!(rt.find("github-check-1").is_some());

    // Uncheck item 1 and import remaining 1 item into Plan Board.
    rt.click("github-check-1");
    rt.frame(1.0 / 60.0);
    rt.click("github-import-plan-btn");
    rt.frame(1.0 / 60.0);
    assert!(rt.find("github-intake-modal").is_none());
    assert!(rt.find("plan-board-pane").is_some());
    assert_eq!(rt.state.plan_board_ui.tasks.len(), 1);
    assert!(rt.state.plan_board_ui.tasks[0].source.is_some());

    // Open editable Commit Message modal, edit subject/body, Copy (spawns stacked toast), then Send.
    rt.update(|s, _| {
        s.open_commit_modal_for_files(
            "Change Review",
            vec![CommitDiffFile {
                rel_path: "src/app.rs".into(),
                before: Some("pub fn run() {}\n".into()),
                after: Some("pub fn run() { /* fixed */ }\n".into()),
                status: CommitFileStatus::Modified,
            }],
        );
    });
    rt.frame(1.0 / 60.0);
    assert!(rt.find("commit-message-modal").is_some());

    rt.update(|s, _| {
        s.commit_modal.subject_input.text = "fix(app): harden run handler".into();
        s.commit_modal.body_input.text = "Ensures errors surface cleanly.".into();
    });
    rt.frame(1.0 / 60.0);
    let before_toasts = rt.state.stacked_toasts.len();
    rt.click("commit-modal-copy");
    rt.frame(1.0 / 60.0);
    assert!(rt.find("stacked-toasts").is_some());
    assert_eq!(rt.state.stacked_toasts.len(), before_toasts + 1);

    rt.click("commit-modal-send");
    rt.frame(1.0 / 60.0);
    assert!(rt.find("commit-message-modal").is_none());
    let sent = rt.state.last_preview_draft.as_deref().unwrap_or("");
    assert!(sent.contains("fix(app): harden run handler"));
    assert!(sent.contains("Ensures errors surface cleanly."));

    let _ = fs::remove_dir_all(&data_dir);
    let _ = fs::remove_dir_all(&proj);
}
