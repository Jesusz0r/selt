use std::collections::BTreeSet;
use std::fs;
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt as _;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use selt_agent::tools::browser::{
    BROWSER_TOOL_NAME, build_browser_cli_args, parse_browser_request,
};
use selt_agent::tools::desktop::{
    DESKTOP_TOOL_NAME, build_desktop_cli_args, parse_desktop_request,
};
use selt_agent::tools::{ToolContext, builtin_tool_definitions, execute_builtin_tool};
use selt_shared::permissions::{AgentPermissionMode, ProjectPermissionRules};
use serde_json::json;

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

    // Desktop parser validation: narrow semantic actions only.
    let find = parse_desktop_request(&json!({
        "action": "find",
        "app": "Calculator",
        "role": "button",
        "name": "7",
        "first": true
    }))
    .unwrap();
    assert_eq!(
        build_desktop_cli_args(&find),
        vec![
            "--json",
            "find",
            "--app",
            "Calculator",
            "--role",
            "button",
            "--name",
            "7",
            "--first"
        ]
    );
    assert!(parse_desktop_request(&json!({ "action": "screenshot" })).is_err());
    assert!(parse_desktop_request(&json!({ "action": "clipboard" })).is_err());
    assert!(parse_desktop_request(&json!({ "action": "find" })).is_err());
    assert!(
        parse_desktop_request(&json!({ "action": "is", "ref": "@e1", "property": "bogus" }))
            .is_err()
    );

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

    // Real bounded execution via mock CLI helper script (Unix).
    #[cfg(unix)]
    {
        let dir = std::env::temp_dir().join(format!("selt-bh-cli-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let mock_bin = dir.join("mock-agent-desktop");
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
