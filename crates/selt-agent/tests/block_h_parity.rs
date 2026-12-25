use std::collections::BTreeSet;
use std::fs;
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt as _;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use selt_agent::tools::browser::{
    BROWSER_TOOL_NAME, build_browser_cli_args, parse_browser_request,
};
use selt_agent::tools::desktop::{
    DESKTOP_TOOL_NAME, DesktopToolRequest, parse_desktop_request, run_desktop_with_binary,
};
use selt_agent::tools::{ToolContext, builtin_tool_definitions, execute_builtin_tool};
use selt_shared::permissions::{AgentPermissionMode, ProjectPermissionRules};
use serde_json::{Value, json};

fn locate_built_desktop_engine() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?;
    let target_profile_dir = exe.parent()?.parent()?;
    let candidate = target_profile_dir.join("selt-desktop-engine");
    candidate.is_file().then_some(candidate)
}

#[test]
fn browser_and_desktop_schemas_parsers_and_guards_work() {
    let defs = builtin_tool_definitions();
    assert!(defs.iter().any(|d| d.name == BROWSER_TOOL_NAME));
    assert!(defs.iter().any(|d| d.name == DESKTOP_TOOL_NAME));

    // Browser parser validation & security guards.
    let open = parse_browser_request(&json!({
        "action": "open",
        "url": "http://127.0.0.1:3000/login"
    }))
    .unwrap();
    assert_eq!(
        build_browser_cli_args(&open, "selt-1"),
        vec!["--session", "selt-1", "open", "http://127.0.0.1:3000/login"]
    );
    assert!(
        parse_browser_request(&json!({ "action": "open", "url": "file:///etc/passwd" })).is_err()
    );
    assert!(
        parse_browser_request(&json!({ "action": "open", "url": "http://user:pass@localhost/" }))
            .is_err()
    );
    assert!(
        parse_browser_request(&json!({
            "action": "open",
            "url": "http://169.254.169.254/latest/meta-data"
        }))
        .is_err()
    );
    assert!(parse_browser_request(&json!({ "action": "wait", "ms": 25000 })).is_err());
    assert!(parse_browser_request(&json!({ "action": "get", "property": "text" })).is_err());

    // Desktop parser validation: canonical 5-breakthrough contract + hard security guards.
    let attach = parse_desktop_request(&json!({
        "action": "attach",
        "app": "Selt Studio",
        "bundle_id": "com.selt.studio"
    }))
    .unwrap();
    assert!(matches!(
        attach,
        DesktopToolRequest::Attach {
            ref session_id,
            ..
        } if session_id == "default"
    ));

    // Hard denylist blocks password managers and system credential prompts at parse time.
    assert!(
        parse_desktop_request(&json!({
            "action": "attach",
            "bundle_id": "com.1password.1password"
        }))
        .is_err()
    );
    assert!(
        parse_desktop_request(&json!({
            "action": "attach",
            "app": "Keychain Access"
        }))
        .is_err()
    );
    assert!(
        parse_desktop_request(&json!({
            "action": "batch",
            "expected_bundle_id": "com.apple.SecurityAgent",
            "steps": [{ "action": "press", "key": "Return" }]
        }))
        .is_err()
    );

    // Clipboard paste chords and MenuGraph Paste commands are allowed for copy/paste & secret workflows.
    assert!(
        parse_desktop_request(&json!({
            "action": "batch",
            "steps": [{ "action": "press", "key": "Meta+v" }]
        }))
        .is_ok()
    );
    assert!(
        parse_desktop_request(&json!({
            "action": "batch",
            "steps": [{ "action": "command", "command": "Paste" }]
        }))
        .is_ok()
    );

    // Unsupported actions and malformed inputs are rejected.
    assert!(parse_desktop_request(&json!({ "action": "clipboard" })).is_err());
    assert!(parse_desktop_request(&json!({ "action": "attach" })).is_err());
    assert!(parse_desktop_request(&json!({ "action": "batch", "steps": [] })).is_err());
    assert!(parse_desktop_request(&json!({ "action": "run_reflex" })).is_err());

    // Valid compiled DesktopBatch + ProceduralReflex requests parse cleanly.
    let batch = parse_desktop_request(&json!({
        "action": "batch",
        "steps": [
            { "action": "command", "command": "Export PDF", "menu": "File", "expect": { "sheetOpened": true } },
            { "action": "click", "intent": { "role": "button", "name": "Confirm Export" } }
        ],
        "observe": "foveated",
        "allow_foreground": false,
        "stop_on_sheet": false,
        "save_reflex": "export_pdf"
    }))
    .unwrap();
    assert_eq!(batch.action_name(), "batch");

    // Approval denial in Ask mode when no approval hook is attached.
    let ctx_ask = ToolContext {
        cwd: std::env::temp_dir(),
        allow_paths: BTreeSet::new(),
        protected_paths: BTreeSet::new(),
        skills: Vec::new(),
        permission_mode: AgentPermissionMode::Ask,
        permission_rules: ProjectPermissionRules::default(),
        cancel: Arc::new(AtomicBool::new(false)),
        approve_bash: None,
        subagent_claims_ctx: None,
        sessions_root: None,
        current_session_id: None,
        provider: None,
        worldline_candidate: false,
        project_key: None,
        memory_root: None,
    };
    let denied_b = execute_builtin_tool(&ctx_ask, "browser", &json!({ "action": "snapshot" }));
    assert!(denied_b.is_error && denied_b.content.contains("denied"));
    let denied_d = execute_builtin_tool(&ctx_ask, "desktop", &json!({ "action": "snapshot" }));
    assert!(denied_d.is_error && denied_d.content.contains("denied"));

    // End-to-end persistent sidecar test against real `selt-desktop-engine --mock` when built.
    if let Some(engine_bin) = locate_built_desktop_engine() {
        let cancel = AtomicBool::new(false);
        let list_res = run_desktop_with_binary(
            &engine_bin,
            true,
            parse_desktop_request(&json!({ "action": "list_windows" })).unwrap(),
            &cancel,
        );
        assert!(
            !list_res.is_error,
            "list_windows failed: {}",
            list_res.content
        );
        assert!(list_res.content.contains("SeltStudioFixture"));

        let att_res = run_desktop_with_binary(
            &engine_bin,
            true,
            parse_desktop_request(&json!({
                "action": "attach",
                "app": "SeltStudioFixture",
                "bundle_id": "com.selt.fixture.studio"
            }))
            .unwrap(),
            &cancel,
        );
        assert!(!att_res.is_error, "attach failed: {}", att_res.content);

        let menu_res = run_desktop_with_binary(
            &engine_bin,
            true,
            parse_desktop_request(&json!({ "action": "menu_graph" })).unwrap(),
            &cancel,
        );
        assert!(
            !menu_res.is_error,
            "menu_graph failed: {}",
            menu_res.content
        );
        assert!(menu_res.content.contains("Export"));

        let batch_res = run_desktop_with_binary(&engine_bin, true, batch, &cancel);
        assert!(!batch_res.is_error, "batch failed: {}", batch_res.content);
        let parsed: Value = serde_json::from_str(&batch_res.content).unwrap();
        assert_eq!(parsed["completed"], json!(true));
        assert_eq!(parsed["focusStolen"], json!(false));

        // Hard batch abort must surface `is_error == true` so engine_runtime halts follow-up UI calls.
        let abort_res = run_desktop_with_binary(
            &engine_bin,
            true,
            parse_desktop_request(&json!({
                "action": "batch",
                "steps": [{ "action": "assert", "text": "NEVER_PRESENT_SENTINEL" }]
            }))
            .unwrap(),
            &cancel,
        );
        assert!(
            abort_res.is_error,
            "hard desktop batch abort should mark is_error=true: {}",
            abort_res.content
        );

        let reflex_res = run_desktop_with_binary(
            &engine_bin,
            true,
            parse_desktop_request(&json!({
                "action": "run_reflex",
                "name": "export_pdf",
                "observe": "delta"
            }))
            .unwrap(),
            &cancel,
        );
        assert!(
            !reflex_res.is_error,
            "run_reflex failed: {}",
            reflex_res.content
        );
        let reflex_json: Value = serde_json::from_str(&reflex_res.content).unwrap();
        assert_eq!(reflex_json["completed"], json!(true));

        let close_res = run_desktop_with_binary(
            &engine_bin,
            true,
            parse_desktop_request(&json!({ "action": "close" })).unwrap(),
            &cancel,
        );
        assert!(!close_res.is_error, "close failed: {}", close_res.content);
    }

    // Real bounded CLI execution helper test (Unix).
    #[cfg(unix)]
    {
        let dir = std::env::temp_dir().join(format!("selt-bh-cli-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let mock_bin = dir.join("mock-bounded-cli");
        fs::write(
            &mock_bin,
            "#!/bin/sh\necho '{\"ok\":true,\"args\":\"'\"$*\"'\"}'\n",
        )
        .unwrap();
        fs::set_permissions(&mock_bin, fs::Permissions::from_mode(0o755)).unwrap();

        let out = selt_agent::tools::browser::run_bounded_cli(
            &mock_bin,
            &["--json".into(), "snapshot".into()],
            &dir,
            5_000,
            4_096,
            &AtomicBool::new(false),
        );
        assert!(!out.is_error);
        assert!(out.content.contains("--json snapshot"));
        let _ = fs::remove_dir_all(&dir);
    }
}
