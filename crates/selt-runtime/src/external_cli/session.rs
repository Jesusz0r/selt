//! Conversation resume extraction & launch arguments for external CLI tabs.
//!
//! 1:1 port of `v0.1.80:electron/external-cli/session.ts`.

use serde_json::{Value, json};

use super::ExternalCli;

/// Launch options assembled centrally across fresh launch, resume, and handoff.
#[derive(Debug, Default, Clone, Copy)]
pub struct ExternalCliLaunchOpts<'a> {
    pub session_id: Option<&'a str>,
    pub prompt: Option<&'a str>,
    pub model: Option<&'a str>,
    pub effort: Option<&'a str>,
    pub mcp_bridge_bin: Option<&'a str>,
    pub muse_hooks_path: Option<&'a str>,
    pub worldline_candidate: bool,
}

fn toml_basic_string(value: &str) -> String {
    let mut out = String::with_capacity(value.len() + 2);
    out.push('"');
    for ch in value.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c.is_control() => {
                out.push_str(&format!("\\u{:04x}", c as u32));
            }
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// Leading alphanumeric keeps a saved ID from ever parsing as a CLI flag.
pub fn is_external_session_id(value: &str) -> bool {
    let mut chars = value.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    if !first.is_ascii_alphanumeric() || value.len() > 128 {
        return false;
    }
    chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | ':' | '-'))
}

fn field_for_cli(cli: ExternalCli) -> Option<&'static str> {
    match cli {
        ExternalCli::Claude | ExternalCli::Codex | ExternalCli::Muse => Some("session_id"),
        ExternalCli::Grok => Some("sessionId"),
        ExternalCli::Gemini => Some("conversationId"),
    }
}

/// Extract a validated resume session ID from an external CLI hook payload.
pub fn hook_session_id(cli: ExternalCli, payload: &Value) -> Option<String> {
    let field = field_for_cli(cli)?;
    let val = payload.as_object()?.get(field)?.as_str()?;
    is_external_session_id(val).then(|| val.to_string())
}

/// Build canonical CLI launch arguments across fresh launch, resume, and handoff.
///
/// Claude, Codex, and Muse accept per-launch MCP overrides without mutating global config;
/// Grok and Gemini (`agy`) cleanly fall back to Phase 1 `selt board`/`selt sessions`/`selt preview`.
pub fn external_cli_launch_args(cli: ExternalCli, opts: &ExternalCliLaunchOpts<'_>) -> Vec<String> {
    let mut args = Vec::new();
    let session_id = opts.session_id.filter(|s| is_external_session_id(s));
    let prompt = opts.prompt.map(str::trim).filter(|s| !s.is_empty());
    let model = opts.model.filter(|m| is_safe_cli_flag_value(m));
    let effort = opts.effort.filter(|e| is_safe_cli_flag_value(e));
    let mcp_bin = opts.mcp_bridge_bin.map(str::trim).filter(|s| !s.is_empty());

    match cli {
        ExternalCli::Claude => {
            if let Some(bin) = mcp_bin {
                let cfg = json!({
                    "mcpServers": {
                        "selt": {
                            "command": bin,
                            "args": ["--mcp-bridge"],
                        }
                    }
                });
                // Use `--mcp-config=<json>` (`=` syntax) so positional prompts cannot be swallowed.
                args.push(format!("--mcp-config={cfg}"));
            }
            if let Some(id) = session_id {
                args.push("--resume".into());
                args.push(id.into());
            }
            if let Some(m) = model {
                args.push("--model".into());
                args.push(m.into());
            }
            if let Some(p) = prompt {
                args.push("--".into());
                args.push(p.into());
            }
        }
        ExternalCli::Codex => {
            if let Some(bin) = mcp_bin {
                // Codex strips host env from stdio MCP children unless explicitly allowlisted.
                let override_toml = format!(
                    "mcp_servers.selt={{command={},args=[\"--mcp-bridge\"],env_vars=[\"SELT_CLI_SOCK\",\"SELT_CLI_TOKEN\",\"SELT_TERMINAL_ID\",\"SELT_PROJECT_KEY\",\"SELT_WORLDLINE_CANDIDATE\"]}}",
                    toml_basic_string(bin),
                );
                args.push("-c".into());
                args.push(override_toml);
            }
            if let Some(m) = model {
                args.push("--model".into());
                args.push(m.into());
            }
            if let Some(id) = session_id {
                args.push("resume".into());
                args.push(id.into());
            } else if let Some(p) = prompt {
                args.push("--".into());
                args.push(p.into());
            }
        }
        ExternalCli::Grok => {
            if let Some(id) = session_id {
                args.push("--resume".into());
                args.push(id.into());
            }
            if let Some(m) = model {
                args.push("--model".into());
                args.push(m.into());
            }
            if let Some(p) = prompt {
                args.push("--".into());
                args.push(p.into());
            }
        }
        ExternalCli::Gemini => {
            if let Some(id) = session_id {
                args.push("--conversation".into());
                args.push(id.into());
            }
            if let Some(m) = model {
                args.push("--model".into());
                args.push(m.into());
            }
            if let Some(e) = effort {
                let mapped = if e == "off" { "none" } else { e };
                args.push("--effort".into());
                args.push(mapped.into());
            }
            if let Some(p) = prompt {
                args.push(format!("--prompt-interactive={p}"));
            }
        }
        ExternalCli::Muse => {
            if let Some(bin) = mcp_bin {
                let mut env_obj = serde_json::Map::new();
                env_obj.insert("SELT_CLI_SOCK".into(), json!("${SELT_CLI_SOCK}"));
                env_obj.insert("SELT_CLI_TOKEN".into(), json!("${SELT_CLI_TOKEN}"));
                env_obj.insert("SELT_TERMINAL_ID".into(), json!("${SELT_TERMINAL_ID}"));
                env_obj.insert("SELT_PROJECT_KEY".into(), json!("${SELT_PROJECT_KEY}"));
                if opts.worldline_candidate {
                    env_obj.insert(
                        "SELT_WORLDLINE_CANDIDATE".into(),
                        json!("${SELT_WORLDLINE_CANDIDATE}"),
                    );
                }
                let cfg = json!({
                    "command": bin,
                    "args": ["--mcp-bridge"],
                    "env": Value::Object(env_obj),
                });
                args.push("-c".into());
                args.push(format!("mcpServers.selt={cfg}"));
            }
            if let Some(hooks_path) = opts
                .muse_hooks_path
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                args.push("-c".into());
                args.push(format!("managed_hooks_path={}", json!(hooks_path)));
                args.push("-c".into());
                args.push(format!(
                    "managed_hooks_env_vars={}",
                    json!(super::config::MUSE_HOOK_ENV_VARS)
                ));
            }
            if let Some(m) = model {
                args.push("--model".into());
                args.push(m.into());
            }
            if let Some(e) = effort {
                let mapped = if e == "off" { "none" } else { e };
                args.push("--effort".into());
                args.push(mapped.into());
            }
            if let Some(id) = session_id {
                args.push("resume".into());
                args.push(id.into());
            } else if let Some(p) = prompt {
                args.push("--".into());
                args.push(p.into());
            }
        }
    }
    args
}

/// Build CLI resume arguments when the CLI and saved session ID support resume.
pub fn external_cli_resume_args(cli: ExternalCli, session_id: Option<&str>) -> Vec<String> {
    external_cli_launch_args(
        cli,
        &ExternalCliLaunchOpts {
            session_id,
            ..Default::default()
        },
    )
}

fn is_safe_cli_flag_value(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 128
        && !value.starts_with('-')
        && value
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | ':' | '/' | '-'))
}

/// Build interactive handoff CLI arguments (optional model/effort + initial prompt).
pub fn external_cli_handoff_args(
    cli: ExternalCli,
    prompt: &str,
    model: Option<&str>,
    effort: Option<&str>,
) -> Vec<String> {
    external_cli_launch_args(
        cli,
        &ExternalCliLaunchOpts {
            prompt: Some(prompt),
            model,
            effort,
            ..Default::default()
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn validates_ids_and_maps_per_cli_resume_args() {
        assert!(!is_external_session_id("--exec"));
        assert!(!is_external_session_id(""));
        assert!(is_external_session_id("sess_01-ABC:9.2"));

        assert_eq!(
            hook_session_id(ExternalCli::Claude, &json!({"session_id": "abc-123"})),
            Some("abc-123".into())
        );
        assert_eq!(
            hook_session_id(ExternalCli::Grok, &json!({"sessionId": "grok_99"})),
            Some("grok_99".into())
        );
        assert_eq!(
            hook_session_id(
                ExternalCli::Gemini,
                &json!({"conversationId": "--bad-flag"})
            ),
            None
        );

        assert_eq!(
            external_cli_resume_args(ExternalCli::Claude, Some("s1")),
            vec!["--resume", "s1"]
        );
        assert_eq!(
            external_cli_resume_args(ExternalCli::Codex, Some("s2")),
            vec!["resume", "s2"]
        );
        assert_eq!(
            external_cli_resume_args(ExternalCli::Gemini, Some("c3")),
            vec!["--conversation", "c3"]
        );
        assert_eq!(
            hook_session_id(ExternalCli::Muse, &json!({"session_id": "muse-42"})),
            Some("muse-42".into())
        );
        assert_eq!(
            external_cli_resume_args(ExternalCli::Muse, Some("m1")),
            vec!["resume", "m1"]
        );
        assert!(external_cli_resume_args(ExternalCli::Claude, Some("-bad")).is_empty());

        assert_eq!(
            external_cli_handoff_args(
                ExternalCli::Claude,
                "finish auth",
                Some("claude-opus-4-6"),
                Some("high")
            ),
            vec!["--model", "claude-opus-4-6", "--", "finish auth"]
        );
        assert_eq!(
            external_cli_handoff_args(
                ExternalCli::Gemini,
                "audit ui",
                Some("gemini-2.5-pro"),
                Some("off")
            ),
            vec![
                "--model",
                "gemini-2.5-pro",
                "--effort",
                "none",
                "--prompt-interactive=audit ui"
            ]
        );
        assert_eq!(
            external_cli_handoff_args(ExternalCli::Codex, "-flag-like", Some("--bad"), None),
            vec!["--", "-flag-like"]
        );
    }

    #[test]
    fn launch_args_inject_mcp_only_for_claude_and_codex_with_escaping() {
        let bin = "/Applications/My \"Selt\"\\selt-agent";

        // Claude: inline --mcp-config= with valid JSON, before --resume and -- prompt.
        let claude = external_cli_launch_args(
            ExternalCli::Claude,
            &ExternalCliLaunchOpts {
                session_id: Some("sess-1"),
                prompt: Some("-dash prompt"),
                model: Some("claude-sonnet-4-6"),
                mcp_bridge_bin: Some(bin),
                ..Default::default()
            },
        );
        let cfg_raw = claude[0].strip_prefix("--mcp-config=").unwrap();
        let cfg: Value = serde_json::from_str(cfg_raw).unwrap();
        assert_eq!(cfg["mcpServers"]["selt"]["command"], bin);
        assert_eq!(cfg["mcpServers"]["selt"]["args"], json!(["--mcp-bridge"]));
        assert_eq!(
            &claude[1..],
            &[
                "--resume",
                "sess-1",
                "--model",
                "claude-sonnet-4-6",
                "--",
                "-dash prompt"
            ]
        );
        assert!(!claude.iter().any(|a| a == "--strict-mcp-config"));

        // Codex: TOML-escaped -c with mandatory env_vars allowlist, ordered before `resume <id>`.
        let codex = external_cli_launch_args(
            ExternalCli::Codex,
            &ExternalCliLaunchOpts {
                session_id: Some("codex-9"),
                model: Some("o4-mini"),
                mcp_bridge_bin: Some(bin),
                ..Default::default()
            },
        );
        assert_eq!(codex[0], "-c");
        assert!(codex[1].contains(r#"command="/Applications/My \"Selt\"\\selt-agent""#));
        assert!(codex[1].contains(
            r#"env_vars=["SELT_CLI_SOCK","SELT_CLI_TOKEN","SELT_TERMINAL_ID","SELT_PROJECT_KEY","SELT_WORLDLINE_CANDIDATE"]"#
        ));
        assert_eq!(&codex[2..], &["--model", "o4-mini", "resume", "codex-9"]);
        assert!(!codex.iter().any(|a| a.contains("secret-token")));

        // Codex fresh handoff uses `-- <prompt>` after `-c`.
        let codex_ho = external_cli_launch_args(
            ExternalCli::Codex,
            &ExternalCliLaunchOpts {
                prompt: Some("ship it"),
                mcp_bridge_bin: Some("/usr/local/bin/selt-agent"),
                ..Default::default()
            },
        );
        assert_eq!(codex_ho[0], "-c");
        assert_eq!(&codex_ho[2..], &["--", "ship it"]);

        // Muse: per-launch `-c mcpServers.selt=...`, managed hook overrides, model/effort, and resume.
        let muse = external_cli_launch_args(
            ExternalCli::Muse,
            &ExternalCliLaunchOpts {
                mcp_bridge_bin: Some(bin),
                muse_hooks_path: Some("/tmp/selt-hooks.json"),
                model: Some("claude-sonnet-4-6"),
                effort: Some("off"),
                prompt: Some("hi"),
                worldline_candidate: true,
                ..Default::default()
            },
        );
        assert_eq!(muse[0], "-c");
        let muse_mcp_raw = muse[1].strip_prefix("mcpServers.selt=").unwrap();
        let muse_mcp: Value = serde_json::from_str(muse_mcp_raw).unwrap();
        assert_eq!(muse_mcp["command"], bin);
        assert_eq!(muse_mcp["args"], json!(["--mcp-bridge"]));
        assert_eq!(muse_mcp["env"]["SELT_CLI_SOCK"], "${SELT_CLI_SOCK}");
        assert_eq!(muse_mcp["env"]["SELT_CLI_TOKEN"], "${SELT_CLI_TOKEN}");
        assert_eq!(muse_mcp["env"]["SELT_TERMINAL_ID"], "${SELT_TERMINAL_ID}");
        assert_eq!(muse_mcp["env"]["SELT_PROJECT_KEY"], "${SELT_PROJECT_KEY}");
        assert_eq!(
            muse_mcp["env"]["SELT_WORLDLINE_CANDIDATE"],
            "${SELT_WORLDLINE_CANDIDATE}"
        );
        assert_eq!(muse[2], "-c");
        assert_eq!(muse[3], r#"managed_hooks_path="/tmp/selt-hooks.json""#);
        assert_eq!(muse[4], "-c");
        assert!(muse[5].starts_with("managed_hooks_env_vars="));
        assert!(muse[5].contains("SELT_CLI_SOCK"));
        assert!(muse[5].contains("SELT_EXTERNAL_CLI"));
        assert!(muse[5].contains("SELT_EXTERNAL_HOOK_SOCKET"));
        assert_eq!(
            &muse[6..],
            &[
                "--model",
                "claude-sonnet-4-6",
                "--effort",
                "none",
                "--",
                "hi"
            ]
        );

        let muse_resume = external_cli_launch_args(
            ExternalCli::Muse,
            &ExternalCliLaunchOpts {
                session_id: Some("muse-99"),
                model: Some("claude-opus-4-6"),
                effort: Some("high"),
                mcp_bridge_bin: Some(bin),
                ..Default::default()
            },
        );
        let muse_resume_mcp: Value =
            serde_json::from_str(muse_resume[1].strip_prefix("mcpServers.selt=").unwrap()).unwrap();
        assert!(
            muse_resume_mcp["env"]
                .get("SELT_WORLDLINE_CANDIDATE")
                .is_none()
        );
        assert_eq!(
            &muse_resume[2..],
            &[
                "--model",
                "claude-opus-4-6",
                "--effort",
                "high",
                "resume",
                "muse-99"
            ]
        );

        // Grok and Gemini receive zero MCP flags.
        for cli in [ExternalCli::Grok, ExternalCli::Gemini] {
            let args = external_cli_launch_args(
                cli,
                &ExternalCliLaunchOpts {
                    mcp_bridge_bin: Some(bin),
                    prompt: Some("hi"),
                    ..Default::default()
                },
            );
            assert!(
                !args.iter().any(|a| a.contains("mcp")),
                "{cli:?} must not receive MCP flags: {args:?}"
            );
        }
    }
}
