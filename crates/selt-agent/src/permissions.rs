//! Bash command safety classification, 3-pillar permission checks, and sensitive-path guards.

use std::path::Path;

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

fn strip_env_prefix(mut tokens: &[String]) -> &[String] {
    while let Some(head) = tokens.first() {
        let s = head.as_str();
        if WRAPPER_BINS.contains(&s) || (s.contains('=') && !s.starts_with('=')) {
            tokens = &tokens[1..];
        } else {
            break;
        }
    }
    tokens
}

/// Quote-aware bash command segmenter (`v0.1.80:main/permissions.ts:scanBashCommand`).
/// Returns `None` if shell command substitution or output redirection is detected outside single quotes.
fn scan_bash_segments(cmd: &str) -> Option<Vec<Vec<String>>> {
    let mut segments: Vec<Vec<String>> = Vec::new();
    let mut cur_seg: Vec<String> = Vec::new();
    let mut cur_tok = String::new();
    let mut in_single = false;
    let mut in_double = false;
    let mut escaped = false;
    let chars: Vec<char> = cmd.chars().collect();
    let mut i = 0usize;

    while i < chars.len() {
        let ch = chars[i];
        if escaped {
            cur_tok.push(ch);
            escaped = false;
            i += 1;
            continue;
        }
        if in_single {
            if ch == '\'' {
                in_single = false;
            } else {
                cur_tok.push(ch);
            }
            i += 1;
            continue;
        }
        if ch == '\\' {
            escaped = true;
            i += 1;
            continue;
        }
        if ch == '`' || (ch == '$' && chars.get(i + 1) == Some(&'(')) {
            return None;
        }
        if in_double {
            if ch == '"' {
                in_double = false;
            } else {
                cur_tok.push(ch);
            }
            i += 1;
            continue;
        }
        match ch {
            '\'' => in_single = true,
            '"' => in_double = true,
            '>' => return None,
            ';' | '|' | '&' | '\n' => {
                if !cur_tok.is_empty() {
                    cur_seg.push(std::mem::take(&mut cur_tok));
                }
                if !cur_seg.is_empty() {
                    segments.push(std::mem::take(&mut cur_seg));
                }
            }
            c if c.is_whitespace() => {
                if !cur_tok.is_empty() {
                    cur_seg.push(std::mem::take(&mut cur_tok));
                }
            }
            other => cur_tok.push(other),
        }
        i += 1;
    }
    if in_single || in_double {
        return None;
    }
    if !cur_tok.is_empty() {
        cur_seg.push(cur_tok);
    }
    if !cur_seg.is_empty() {
        segments.push(cur_seg);
    }
    Some(segments)
}

/// Extract canonical `"<bin> [subcommand]"` prefix for "Always allow" rules.
pub fn bash_command_prefix(command: &str) -> Option<String> {
    let segs = scan_bash_segments(command)?;
    if segs.len() != 1 {
        return None;
    }
    let core = strip_env_prefix(&segs[0]);
    let bin = core.first()?;
    let bin_name = bin.rsplit('/').next().unwrap_or(bin);
    if bin_name.is_empty() {
        return None;
    }
    if let Some(sub) = core.get(1)
        && !sub.starts_with('-')
        && !sub.contains('/')
    {
        return Some(format!("{bin_name} {sub}"));
    }
    Some(bin_name.to_string())
}

/// Classify a bash command line into `Safe` vs `Dangerous(reason)` by inspecting quote-aware segments.
pub fn classify_bash_command(command: &str) -> BashSafety {
    let trimmed = command.trim();
    if trimmed.is_empty() {
        return BashSafety::Dangerous("empty command".to_string());
    }
    let Some(segments) = scan_bash_segments(trimmed) else {
        return BashSafety::Dangerous(
            "command contains shell redirection, substitution, or unclosed quotes".to_string(),
        );
    };

    for seg in &segments {
        let core = strip_env_prefix(seg);
        let Some(bin) = core.first() else {
            continue;
        };
        let bin_name = bin.rsplit('/').next().unwrap_or(bin.as_str());
        if DESTRUCTIVE_BINS.contains(&bin_name) || bin_name == "source" {
            return BashSafety::Dangerous(format!(
                "destructive or privileged command '{bin_name}'"
            ));
        }
        if matches!(bin_name, "sh" | "bash" | "zsh" | "dash")
            && core.iter().skip(1).any(|a| a == "-c" || a == "-lc")
        {
            return BashSafety::Dangerous(format!("inline shell execution '{bin_name} -c'"));
        }
        if matches!(bin_name, "node" | "python" | "python3" | "ruby" | "perl")
            && core.iter().skip(1).any(|a| a == "-e" || a == "-c")
        {
            return BashSafety::Dangerous(format!("inline script execution via '{bin_name}'"));
        }
        if bin_name == "git" {
            let sub = core.get(1).map(String::as_str).unwrap_or("");
            let args = &core[1..];
            if sub == "reset" && args.iter().any(|a| a == "--hard") {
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
                    .any(|a| a == "--force" || a == "-f" || a.starts_with("--force-"))
            {
                return BashSafety::Dangerous("force git push rewrites remote history".to_string());
            }
        }
    }

    BashSafety::Safe
}

fn matches_allow_prefix(command: &str, allow_rules: &[String]) -> bool {
    let Some(segments) = scan_bash_segments(command) else {
        return false;
    };
    if segments.len() != 1 {
        return false;
    }
    let normalized = segments[0].join(" ");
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

fn is_secret_credential_basename(base: &str) -> bool {
    if matches!(
        base,
        ".env.example" | ".env.sample" | ".env.template" | ".env.dist"
    ) {
        return false;
    }
    base == ".env" || base.starts_with(".env.") || base == ".npmrc" || base == ".netrc"
}

fn has_path_segment(lower_norm: &str, seg: &str) -> bool {
    lower_norm == seg
        || lower_norm.starts_with(&format!("{seg}/"))
        || lower_norm.contains(&format!("/{seg}/"))
        || lower_norm.ends_with(&format!("/{seg}"))
}

/// True when a project-relative path touches sensitive configuration or credential directories
/// (used to guard writes/edits and in-project `@file` auto-attachments).
pub fn is_sensitive_path(rel_path: &str) -> bool {
    let norm = rel_path.replace('\\', "/");
    let lower = norm.trim_start_matches("./").to_ascii_lowercase();
    let base = lower.rsplit('/').next().unwrap_or(lower.as_str());
    has_path_segment(&lower, ".git")
        || lower == ".gitmodules"
        || has_path_segment(&lower, ".husky")
        || base == ".env"
        || base.starts_with(".env.")
        || base == ".npmrc"
        || lower == ".netrc"
        || has_path_segment(&lower, ".ssh")
        || has_path_segment(&lower, ".aws")
}

/// True when a project-relative path points to a credential/env file that requires explicit
/// approval before reading or grepping (allows non-secret `.env.example`/`.sample`/`.template`/`.dist`).
pub fn is_secret_credential_read_path(rel_path: &str) -> bool {
    let norm = rel_path.replace('\\', "/");
    let lower = norm.trim_start_matches("./").to_ascii_lowercase();
    let base = lower.rsplit('/').next().unwrap_or(lower.as_str());
    is_secret_credential_basename(base)
        || has_path_segment(&lower, ".ssh")
        || has_path_segment(&lower, ".aws")
}

/// Fail-closed sensitive credential/secret locations hard-blocked for reads outside project root
/// (even in `Always` permission mode).
pub fn is_blocked_external_read_path(canon: &Path) -> bool {
    let norm = canon.to_string_lossy().replace('\\', "/");
    let lower = norm.to_ascii_lowercase();
    let base = lower.rsplit('/').next().unwrap_or("");

    let blocked_dir = has_path_segment(&lower, ".ssh")
        || has_path_segment(&lower, ".aws")
        || has_path_segment(&lower, ".gnupg")
        || has_path_segment(&lower, ".kube")
        || has_path_segment(&lower, ".password-store")
        || has_path_segment(&lower, ".azure")
        || has_path_segment(&lower, "library/keychains")
        || has_path_segment(&lower, ".config/gcloud")
        || has_path_segment(&lower, ".selt/app/secrets");
    if blocked_dir {
        return true;
    }

    let blocked_file = lower.ends_with("/.docker/config.json")
        || lower.ends_with("/.config/gh/hosts.yml")
        || lower.ends_with("/.selt/agent/auth.json")
        || lower.ends_with("/.selt/agent/mcp-auth.json")
        || lower == "/etc/shadow"
        || lower == "/etc/gshadow"
        || lower == "/etc/master.passwd";
    if blocked_file {
        return true;
    }

    if is_secret_credential_basename(base) {
        return true;
    }

    matches!(
        base,
        ".pypirc"
            | ".git-credentials"
            | ".vault-token"
            | "id_rsa"
            | "id_ed25519"
            | "id_ecdsa"
            | "id_dsa"
    ) || base.ends_with(".pem")
        || base.ends_with(".key")
        || base.ends_with(".p8")
        || base.ends_with(".p12")
        || base.ends_with(".pfx")
        || base.ends_with(".jks")
        || base.ends_with(".keystore")
        || base.ends_with(".kdbx")
}
