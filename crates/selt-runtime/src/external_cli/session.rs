//! Conversation resume extraction & launch arguments for external CLI tabs.
//!
//! 1:1 port of `v0.1.80:electron/external-cli/session.ts`.

use serde_json::Value;

use super::ExternalCli;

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
        ExternalCli::Claude | ExternalCli::Codex => Some("session_id"),
        ExternalCli::Grok => Some("sessionId"),
        ExternalCli::Gemini => Some("conversationId"),
        ExternalCli::Muse => None,
    }
}

/// Extract a validated resume session ID from an external CLI hook payload.
pub fn hook_session_id(cli: ExternalCli, payload: &Value) -> Option<String> {
    let field = field_for_cli(cli)?;
    let val = payload.as_object()?.get(field)?.as_str()?;
    is_external_session_id(val).then(|| val.to_string())
}

/// Build CLI resume arguments when the CLI and saved session ID support resume.
pub fn external_cli_resume_args(cli: ExternalCli, session_id: Option<&str>) -> Vec<String> {
    let Some(id) = session_id.filter(|s| is_external_session_id(s)) else {
        return Vec::new();
    };
    match cli {
        ExternalCli::Claude | ExternalCli::Grok => vec!["--resume".into(), id.into()],
        ExternalCli::Codex => vec!["resume".into(), id.into()],
        ExternalCli::Gemini => vec!["--conversation".into(), id.into()],
        ExternalCli::Muse => Vec::new(),
    }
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
    let mut args = Vec::new();
    let prompt = prompt.trim();
    match cli {
        ExternalCli::Claude | ExternalCli::Codex | ExternalCli::Grok => {
            if let Some(m) = model.filter(|m| is_safe_cli_flag_value(m)) {
                args.push("--model".into());
                args.push(m.into());
            }
            if !prompt.is_empty() {
                args.push("--".into());
                args.push(prompt.into());
            }
        }
        ExternalCli::Gemini => {
            if let Some(m) = model.filter(|m| is_safe_cli_flag_value(m)) {
                args.push("--model".into());
                args.push(m.into());
            }
            if let Some(e) = effort.filter(|e| is_safe_cli_flag_value(e)) {
                let mapped = if e == "off" { "none" } else { e };
                args.push("--effort".into());
                args.push(mapped.into());
            }
            if !prompt.is_empty() {
                args.push(format!("--prompt-interactive={prompt}"));
            }
        }
        ExternalCli::Muse => {
            if !prompt.is_empty() {
                args.push("--".into());
                args.push(prompt.into());
            }
        }
    }
    args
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
        assert!(external_cli_resume_args(ExternalCli::Muse, Some("m1")).is_empty());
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
}
