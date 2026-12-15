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

/// True when a project-relative path touches sensitive configuration or credential directories.
pub fn is_sensitive_path(rel_path: &str) -> bool {
    let norm = rel_path.replace('\\', "/");
    let lower = norm.trim_start_matches("./").to_ascii_lowercase();
    lower == ".git"
        || lower.starts_with(".git/")
        || lower == ".gitmodules"
        || lower == ".husky"
        || lower.starts_with(".husky/")
        || lower == ".env"
        || lower.starts_with(".env.")
        || lower.contains("/.env.")
        || lower.ends_with("/.env")
        || lower == ".npmrc"
        || lower.ends_with("/.npmrc")
        || lower == ".netrc"
        || lower.starts_with(".ssh/")
        || lower.contains("/.ssh/")
        || lower.starts_with(".aws/")
        || lower.contains("/.aws/")
}
