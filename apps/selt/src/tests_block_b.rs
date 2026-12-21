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

    // Filter Catalog to "github" (20-preset catalog scrolls cleanly) and install it.
    rt.update(|s, _| {
        s.mcp_ui.catalog_search.text = "github".into();
    });
    rt.frame(1.0 / 60.0);
    rt.click("mcp-preset-github");
    rt.frame(1.0 / 60.0);
    assert!(data_dir.join("mcp.json").is_file());

    // Switch to Installed sub-tab, edit Bearer token inline, verify SecretInput redaction &
    // sibling header preservation, staged Escape, and clear.
    rt.click("mcp-subtab-installed");
    rt.frame(1.0 / 60.0);
    assert!(rt.find("mcp-server-github").is_some());

    // Seed a sibling custom header on github so we prove token save/clear never wipes it.
    let cfg_path = data_dir.join("mcp.json");
    let mut raw: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&cfg_path).unwrap()).unwrap();
    raw["mcpServers"]["github"]["headers"] = serde_json::json!({ "X-Org-Id": "org_9" });
    fs::write(&cfg_path, serde_json::to_string_pretty(&raw).unwrap()).unwrap();

    rt.click("mcp-token-github");
    rt.frame(1.0 / 60.0);
    rt.update(|s, _| {
        s.mcp_ui.token_input.replace_str("ghp_secret_test_token");
        s.mcp_ui.token_input.set_focused(true);
    });
    rt.frame(1.0 / 60.0);
    let tree_json = format!("{:?}", rt.accessibility_tree());
    assert!(
        !tree_json.contains("ghp_secret_test_token"),
        "secret token leaked into accessibility tree"
    );

    // Edit -> Copy/Cut must be ignored on focused SecretInput (no leak or destructive cut).
    rt.update(|s, tx| {
        s.mcp_ui
            .token_input
            .set_selection(0, "ghp_secret_test_token".len());
        s.dispatch_edit_command("copy", tx);
        s.dispatch_edit_command("cut", tx);
    });
    assert!(
        rt.state
            .mcp_ui
            .token_input
            .expose_secret(|t| t == "ghp_secret_test_token")
    );

    // Pressing Escape while editing a token closes only the token editor, NOT Settings.
    rt.update(|s, _| {
        s.handle_settings_escape();
    });
    rt.frame(1.0 / 60.0);
    assert_eq!(rt.state.active_modal, ActiveModal::Settings);
    assert!(rt.state.mcp_ui.editing_token_for.is_none());
    assert!(rt.state.mcp_ui.token_input.is_empty());

    // Re-open token editor, save token, verify sibling header preserved.
    rt.click("mcp-token-github");
    rt.frame(1.0 / 60.0);
    rt.update(|s, _| {
        s.mcp_ui.token_input.replace_str("Bearer ghp_test_token");
    });
    rt.frame(1.0 / 60.0);
    rt.click("mcp-token-save");
    rt.frame(1.0 / 60.0);
    assert_eq!(
        rt.state.mcp_ui.servers[0].auth,
        selt_agent::mcp::config::McpAuthPosture::Header
    );
    let saved: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&cfg_path).unwrap()).unwrap();
    assert_eq!(
        saved["mcpServers"]["github"]["headers"]["X-Org-Id"],
        "org_9"
    );
    assert_eq!(
        saved["mcpServers"]["github"]["headers"]["Authorization"],
        "Bearer ghp_test_token"
    );

    rt.click("mcp-token-github");
    rt.frame(1.0 / 60.0);
    rt.click("mcp-token-clear");
    rt.frame(1.0 / 60.0);
    assert_eq!(
        rt.state.mcp_ui.servers[0].auth,
        selt_agent::mcp::config::McpAuthPosture::None
    );
    let cleared: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&cfg_path).unwrap()).unwrap();
    assert_eq!(
        cleared["mcpServers"]["github"]["headers"]["X-Org-Id"],
        "org_9"
    );

    // Disable and re-enable it.
    rt.click("mcp-toggle-github");
    rt.frame(1.0 / 60.0);
    assert!(rt.state.mcp_ui.servers[0].disabled);
    rt.click("mcp-toggle-github");
    rt.frame(1.0 / 60.0);
    assert!(!rt.state.mcp_ui.servers[0].disabled);

    // Removing a server while its token editor is open clears token state cleanly.
    rt.click("mcp-token-github");
    rt.frame(1.0 / 60.0);
    rt.update(|s, _| {
        s.mcp_ui.token_input.replace_str("ephemeral_secret");
    });
    rt.click("mcp-remove-github");
    rt.frame(1.0 / 60.0);
    assert!(rt.state.mcp_ui.servers.is_empty());
    assert!(rt.state.mcp_ui.editing_token_for.is_none());
    assert!(rt.state.mcp_ui.token_input.is_empty());

    // Closing Settings resets transient MCP UI state & blurs hidden inputs.
    rt.update(|s, _| {
        s.mcp_ui.catalog_search.text = "posthog".into();
        s.mcp_ui.catalog_search.focused = true;
        s.mcp_ui.installed_search.text = "foo".into();
        s.mcp_ui.sub_tab_initialized = true;
        s.close_settings_modal();
    });
    rt.frame(1.0 / 60.0);
    assert!(!rt.state.mcp_ui.sub_tab_initialized);
    assert!(rt.state.mcp_ui.catalog_search.text.is_empty());
    assert!(rt.state.mcp_ui.installed_search.text.is_empty());
    assert!(!rt.state.has_focused_text_input());

    // Reopen Settings -> switch to Agent & Alerts -> add/remove per-project allow rules.
    rt.update(|s, _| s.set_active_modal(ActiveModal::Settings));
    rt.frame(1.0 / 60.0);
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
fn settings_mcp_narrow_viewport_and_installed_search_layout_cleanly() {
    use selt_agent::mcp::config::{McpAuthPosture, McpInventoryEntry, McpTransportKind};

    let data_dir = temp_dir("blockb-mcp-narrow-data");
    let proj = temp_dir("blockb-mcp-narrow-proj");
    fs::create_dir_all(&proj).unwrap();

    let mut state = AppState::with_data_dir(data_dir.clone());
    state.open_project_dir(&proj).unwrap();
    state.set_active_modal(ActiveModal::Settings);
    state.settings_tab = SettingsTab::Mcp;
    state.window_span = [800.0, 600.0];
    state.mcp_ui.sub_tab = crate::settings_mcp_ops::McpSubTab::Installed;
    state.mcp_ui.sub_tab_initialized = true;
    state.mcp_ui.servers = vec![McpInventoryEntry {
        name: "very-long-custom-posthog-analytics-mcp-server-name".into(),
        disabled: false,
        transport: McpTransportKind::Http,
        auth: McpAuthPosture::None,
        has_oauth: false,
        has_header_auth: false,
        target: "mcp.very-long-internal-domain.example.com".into(),
        url: Some("https://mcp.very-long-internal-domain.example.com/mcp".into()),
        problem: None,
    }];

    let env = rune::Env {
        system_dark: true,
        scale: 2.0,
    };
    let mut rt = rune::Runtime::new(state, crate::view, (800.0, 600.0), env);
    rt.frame(1.0 / 60.0);

    let elem_rect = |rt: &rune::Runtime<AppState>, key: &str| {
        rt.elements()
            .into_iter()
            .find(|e| e.key.as_deref() == Some(key))
            .map(|e| e.rect)
    };

    // Modal fits strictly inside 800x600 viewport.
    let modal_rect = elem_rect(&rt, "settings-modal").expect("settings-modal rect");
    assert!(modal_rect[0] >= 0.0 && modal_rect[1] >= 0.0);
    assert!(modal_rect[0] + modal_rect[2] <= 801.0);
    assert!(modal_rect[1] + modal_rect[3] <= 601.0);

    // 5-button installed card stays strictly inside card bounds.
    let name = "very-long-custom-posthog-analytics-mcp-server-name";
    let card_rect = elem_rect(&rt, &format!("mcp-server-{name}")).expect("installed card rect");
    for btn_key in [
        format!("mcp-oauth-{name}"),
        format!("mcp-token-{name}"),
        format!("mcp-test-{name}"),
        format!("mcp-toggle-{name}"),
        format!("mcp-remove-{name}"),
    ] {
        let br = elem_rect(&rt, &btn_key).expect("action button rect");
        assert!(
            br[0] >= card_rect[0] - 1.0 && br[0] + br[2] <= card_rect[0] + card_rect[2] + 1.0,
            "{btn_key} overflowed card horizontally: btn={br:?} card={card_rect:?}"
        );
        assert!(
            br[1] >= card_rect[1] - 1.0 && br[1] + br[3] <= card_rect[1] + card_rect[3] + 1.0,
            "{btn_key} overflowed card vertically: btn={br:?} card={card_rect:?}"
        );
    }

    // Installed search empty-filter state + clear button work cleanly.
    rt.update(|s, _| {
        s.mcp_ui.installed_search.text = "no-such-server".into();
    });
    rt.frame(1.0 / 60.0);
    assert!(rt.find(&format!("mcp-server-{name}")).is_none());
    assert!(rt.find("mcp-installed-reset").is_some());
    rt.click("mcp-installed-reset");
    rt.frame(1.0 / 60.0);
    assert!(rt.find(&format!("mcp-server-{name}")).is_some());

    // At 640x480, Settings modal still fits inside viewport without clipping.
    rt.update(|s, _| {
        s.window_span = [640.0, 480.0];
        s.mcp_ui.sub_tab = crate::settings_mcp_ops::McpSubTab::Catalog;
    });
    let mut rt_tiny = rune::Runtime::new(
        rt.state,
        crate::view,
        (640.0, 480.0),
        rune::Env {
            system_dark: true,
            scale: 2.0,
        },
    );
    rt_tiny.frame(1.0 / 60.0);
    let tiny_rect = elem_rect(&rt_tiny, "settings-modal").expect("tiny modal rect");
    assert!(tiny_rect[0] >= 0.0 && tiny_rect[1] >= 0.0);
    assert!(tiny_rect[0] + tiny_rect[2] <= 641.0);
    assert!(tiny_rect[1] + tiny_rect[3] <= 481.0);

    let _ = fs::remove_dir_all(&data_dir);
    let _ = fs::remove_dir_all(&proj);
}

#[test]
fn settings_search_and_mcp_catalog_categories_scale_cleanly() {
    let data_dir = temp_dir("blockb-mcp-scale-data");
    let proj = temp_dir("blockb-mcp-scale-proj");
    fs::create_dir_all(&proj).unwrap();

    let mut state = AppState::with_data_dir(data_dir.clone());
    state.open_project_dir(&proj).unwrap();
    state.set_active_modal(ActiveModal::Settings);
    state.settings_tab = SettingsTab::General;

    let mut rt = test_runtime_with(state);
    rt.frame(1.0 / 60.0);

    // Searching "posthog" in Settings nav filters down to MCP Servers and pre-filters Catalog.
    rt.update(|s, _| {
        s.settings_search.text = "posthog".into();
    });
    rt.frame(1.0 / 60.0);
    assert!(rt.find("settings-tab-mcp").is_some());
    assert!(rt.find("settings-tab-general").is_none());
    rt.click("settings-tab-mcp");
    rt.frame(1.0 / 60.0);
    assert_eq!(rt.state.settings_tab, SettingsTab::Mcp);
    assert_eq!(rt.state.mcp_ui.catalog_search.text, "posthog");
    assert!(rt.find("mcp-preset-posthog").is_some());
    assert!(rt.find("mcp-preset-github").is_none());

    // Clear catalog search and filter by Observability category.
    rt.click("mcp-catalog-search-clear");
    rt.frame(1.0 / 60.0);
    rt.click("mcp-cat-observability");
    rt.frame(1.0 / 60.0);
    assert!(rt.find("mcp-preset-sentry").is_some());
    assert!(rt.find("mcp-preset-posthog").is_some());
    assert!(rt.find("mcp-preset-datadog").is_some());
    assert!(rt.find("mcp-preset-grafana").is_some());
    assert!(rt.find("mcp-preset-axiom").is_some());
    assert!(rt.find("mcp-preset-stripe").is_none());

    // Install Sentry and PostHog from the filtered grid.
    rt.click("mcp-preset-sentry");
    rt.frame(1.0 / 60.0);
    rt.click("mcp-preset-posthog");
    rt.frame(1.0 / 60.0);
    assert_eq!(rt.state.mcp_ui.servers.len(), 2);

    // Add a custom server -> automatically jumps to Installed sub-tab.
    rt.click("mcp-subtab-custom");
    rt.frame(1.0 / 60.0);
    rt.update(|s, _| {
        s.mcp_ui.name_input.text = "internal-api".into();
        s.mcp_ui.target_input.text = "https://mcp.example.com/mcp".into();
    });
    rt.frame(1.0 / 60.0);
    rt.click("mcp-custom-add");
    rt.frame(1.0 / 60.0);
    assert!(rt.find("mcp-server-sentry").is_some());
    assert!(rt.find("mcp-server-posthog").is_some());
    assert!(rt.find("mcp-server-internal-api").is_some());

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
    rt.click("commit-modal-copy");
    rt.frame(1.0 / 60.0);
    assert!(rt.state.stacked_toasts.is_empty());

    rt.click("commit-modal-send");
    rt.frame(1.0 / 60.0);
    assert!(rt.find("commit-message-modal").is_none());
    let sent = rt.state.last_preview_draft.as_deref().unwrap_or("");
    assert!(sent.contains("fix(app): harden run handler"));
    assert!(sent.contains("Ensures errors surface cleanly."));

    let _ = fs::remove_dir_all(&data_dir);
    let _ = fs::remove_dir_all(&proj);
}

#[test]
fn settings_memories_lists_switches_scope_expands_deletes_and_clears() {
    use selt_shared::memory::{MemorySaveInput, MemoryScope, save_memory};

    let data_dir = temp_dir("blockb-memories-data");
    let proj = temp_dir("blockb-memories-proj");
    fs::create_dir_all(&proj).unwrap();

    let mut state = AppState::with_data_dir(data_dir.clone());
    state.open_project_dir(&proj).unwrap();
    let proj_key = state.active_project_key();
    let mem_root = data_dir.join("memories");

    save_memory(
        &mem_root,
        Some(&proj_key),
        &MemorySaveInput {
            scope: MemoryScope::Project,
            slug: "proj-rule".into(),
            title: "Project Rule".into(),
            summary: "Use ReviewScope for diffs".into(),
            content: "Project body details.".into(),
        },
    )
    .unwrap();
    save_memory(
        &mem_root,
        None,
        &MemorySaveInput {
            scope: MemoryScope::User,
            slug: "user-rule".into(),
            title: "User Rule".into(),
            summary: "Prefer Spanish responses".into(),
            content: "User body details.".into(),
        },
    )
    .unwrap();

    state.set_active_modal(ActiveModal::Settings);
    state.settings_tab = SettingsTab::AgentAlerts;
    state.refresh_settings_memories();

    let mut rt = test_runtime_with(state);
    rt.frame(1.0 / 60.0);
    assert!(rt.find("settings-memories-box").is_some());
    assert!(rt.find("memory-item-0").is_some());
    assert!(rt.find("memory-body-0").is_none());

    // Expand project memory body.
    rt.update(|_, tx| {
        tx.scroll_into_view_in("settings-body", "memory-toggle-0");
    });
    rt.frame(1.0 / 60.0);
    rt.click("memory-toggle-0");
    rt.frame(1.0 / 60.0);
    assert!(rt.find("memory-body-0").is_some());

    // Remove project memory.
    rt.update(|_, tx| {
        tx.scroll_into_view_in("settings-body", "memory-remove-0");
    });
    rt.frame(1.0 / 60.0);
    rt.click("memory-remove-0");
    rt.frame(1.0 / 60.0);
    assert!(rt.state.settings_memories.project_memories.is_empty());
    assert!(rt.find("settings-memories-empty").is_some());

    // Switch to User scope and clear via 2-step confirmation.
    rt.update(|_, tx| {
        tx.scroll_into_view_in("settings-body", "memory-scope-user");
    });
    rt.frame(1.0 / 60.0);
    rt.click("memory-scope-user");
    rt.frame(1.0 / 60.0);
    assert_eq!(rt.state.settings_memories.user_memories.len(), 1);
    rt.update(|_, tx| {
        tx.scroll_into_view_in("settings-body", "memory-clear-all");
    });
    rt.frame(1.0 / 60.0);
    rt.click("memory-clear-all");
    rt.frame(1.0 / 60.0);
    assert_eq!(
        rt.state.settings_memories.confirm_clear,
        Some(MemoryScope::User)
    );
    assert_eq!(rt.state.settings_memories.user_memories.len(), 1);
    rt.click("memory-clear-all");
    rt.frame(1.0 / 60.0);
    assert!(rt.state.settings_memories.user_memories.is_empty());

    let _ = fs::remove_dir_all(&data_dir);
    let _ = fs::remove_dir_all(&proj);
}
