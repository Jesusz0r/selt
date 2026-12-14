//! Bash command safety classification, 3-pillar permission checks, and sensitive-path guards.

use selt_shared::permissions::{
    AgentPermissionMode, ProjectPermissionRules, normalize_bash_prefix_rule,
};

const DESTRUCTIVE_BINS: [&str; 22] = [
    "sudo", "doas", "su", "rm", "rmdir", "unlink", "shred", "truncate", "mkfs", "fdisk", "parted",
    "shutdown", "reboot", "halt", "poweroff", "chmod", "chown", "kill", "pkill", "killall", "eval",
    "exec",
];

const WRAPPER_BINS: [&str; 6] = ["env", "command", "builtin", "noglob", "nohup", "time"];

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BashSafety {
    Safe,
    Dangerous(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PermissionDecision {
    Allow,
    Prompt(String),
}

fn strip_env_prefix<'a>(mut tokens: &'a [&'a str]) -> &'a [&'a str] {
    while let Some(&head) = tokens.first() {
        if WRAPPER_BINS.contains(&head) || (head.contains('=') && !head.starts_with('=')) {
            tokens = &tokens[1..];
        } else {
            break;
        }
    }
    tokens
}

fn has_command_substitution_or_redirect(cmd: &str) -> bool {
    let mut in_single = false;
    let mut escaped = false;
    let bytes = cmd.as_bytes();
    for (idx, &b) in bytes.iter().enumerate() {
        if escaped {
            escaped = false;
            continue;
        }
        if b == b'\\' && !in_single {
            escaped = true;
            continue;
        }
        if b == b'\'' {
            in_single = !in_single;
            continue;
        }
        if in_single {
            continue;
        }
        if b == b'`' || b == b'>' {
            return true;
        }
        if b == b'$' && bytes.get(idx + 1) == Some(&b'(') {
            return true;
        }
    }
    false
}

/// Classify a bash command line into `Safe` vs `Dangerous(reason)` by inspecting segments.
pub fn classify_bash_command(command: &str) -> BashSafety {
    let trimmed = command.trim();
    if trimmed.is_empty() {
        return BashSafety::Dangerous("empty command".to_string());
    }
    if has_command_substitution_or_redirect(trimmed) {
        return BashSafety::Dangerous(
            "command contains shell redirection or substitution".to_string(),
        );
    }

    for segment in trimmed.split([';', '|', '&', '\n']) {
        let seg = segment.trim();
        if seg.is_empty() {
            continue;
        }
        let tokens: Vec<&str> = seg.split_whitespace().collect();
        let core = strip_env_prefix(&tokens);
        let Some(&bin) = core.first() else {
            continue;
        };
        let bin_name = bin.rsplit('/').next().unwrap_or(bin);
        if DESTRUCTIVE_BINS.contains(&bin_name) || bin_name == "source" {
            return BashSafety::Dangerous(format!(
                "destructive or privileged command '{bin_name}'"
            ));
        }
        if bin_name == "git" {
            let sub = core.get(1).copied().unwrap_or("");
            let args = &core[1..];
            if sub == "reset" && args.contains(&"--hard") {
                return BashSafety::Dangerous(
                    "git reset --hard discards uncommitted work".to_string(),
                );
            }
            if sub == "clean" && args.iter().any(|a| a.starts_with('-') && a.contains('f')) {
                return BashSafety::Dangerous("git clean -f removes untracked files".to_string());
            }
            if sub == "push"
                && args
                    .iter()
                    .any(|a| *a == "--force" || *a == "-f" || a.starts_with("--force-"))
            {
                return BashSafety::Dangerous("force git push rewrites remote history".to_string());
            }
        }
    }

    BashSafety::Safe
}

fn matches_allow_prefix(command: &str, allow_rules: &[String]) -> bool {
    if has_command_substitution_or_redirect(command)
        || command.contains(';')
        || command.contains('|')
        || command.contains('&')
        || command.contains('\n')
    {
        return false;
    }
    let normalized = command.split_whitespace().collect::<Vec<_>>().join(" ");
    allow_rules.iter().any(|rule| {
        let Some(clean_rule) = normalize_bash_prefix_rule(rule) else {
            return false;
        };
        normalized == clean_rule
            || normalized
                .strip_prefix(&clean_rule)
                .is_some_and(|rest| rest.starts_with(' '))
    })
}

/// Evaluate whether `command` may execute directly or must prompt the user.
pub fn evaluate_bash_permission(
    mode: AgentPermissionMode,
    rules: &ProjectPermissionRules,
    command: &str,
) -> PermissionDecision {
    if mode == AgentPermissionMode::Always {
        return PermissionDecision::Allow;
    }
    if matches_allow_prefix(command, &rules.bash_allow) {
        return PermissionDecision::Allow;
    }
    match mode {
        AgentPermissionMode::Always => PermissionDecision::Allow,
        AgentPermissionMode::Ask => {
            PermissionDecision::Prompt(format!("Run shell command: {}", command.trim()))
        }
        AgentPermissionMode::Dangerous => match classify_bash_command(command) {
            BashSafety::Safe => PermissionDecision::Allow,
            BashSafety::Dangerous(reason) => PermissionDecision::Prompt(reason),
        },
    }
}

/// True when a project-relative path touches sensitive configuration or credential directories.
pub fn is_sensitive_path(rel_path: &str) -> bool {
    let norm = rel_path.replace('\\', "/");
    let lower = norm.trim_start_matches("./").to_ascii_lowercase();
    lower == ".git"
        || lower.starts_with(".git/")
        || lower == ".env"
        || lower.starts_with(".env.")
        || lower.contains("/.env.")
        || lower.ends_with("/.env")
        || lower.starts_with(".ssh/")
        || lower.contains("/.ssh/")
}
