//! Bash command safety classification, 3-pillar permission checks, and sensitive-path guards.

use std::path::{Path, PathBuf};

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

fn strip_env_prefix(mut tokens: &[String]) -> Option<&[String]> {
    while let Some(head) = tokens.first() {
        let s = head.as_str();
        let base = s.rsplit('/').next().unwrap_or(s).to_ascii_lowercase();
        if WRAPPER_BINS.contains(&base.as_str()) {
            tokens = &tokens[1..];
            if tokens.first().is_some_and(|next| next.starts_with('-')) {
                return None;
            }
        } else if s.contains('=') && !s.starts_with('=') {
            tokens = &tokens[1..];
        } else {
            break;
        }
    }
    Some(tokens)
}

/// Quote-aware bash command segmenter (`v0.1.80:main/permissions.ts:scanBashCommand`).
/// Returns `None` if shell command substitution or output redirection is detected outside single quotes.
fn scan_bash_segments(cmd: &str) -> Option<Vec<Vec<String>>> {
    scan_bash_segments_meta(cmd).map(|(segments, _)| segments)
}

/// Same quote-aware scanner as `scan_bash_segments`, also reporting whether any unquoted
/// single `&` (background operator or `|&` / `&>` style token) appeared outside `&&`.
fn scan_bash_segments_meta(cmd: &str) -> Option<(Vec<Vec<String>>, bool)> {
    let mut segments: Vec<Vec<String>> = Vec::new();
    let mut cur_seg: Vec<String> = Vec::new();
    let mut cur_tok = String::new();
    let mut in_single = false;
    let mut in_double = false;
    let mut escaped = false;
    let mut has_bg_amp = false;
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
            '>' | '(' | ')' | '{' | '}' => return None,
            '<' if chars.get(i + 1) == Some(&'(') => return None,
            '&' => {
                if !cur_tok.is_empty() {
                    cur_seg.push(std::mem::take(&mut cur_tok));
                }
                if !cur_seg.is_empty() {
                    segments.push(std::mem::take(&mut cur_seg));
                }
                if chars.get(i + 1) == Some(&'&') {
                    i += 2;
                    continue;
                }
                has_bg_amp = true;
            }
            ';' | '|' | '\n' => {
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
    Some((segments, has_bg_amp))
}

/// Extract canonical `"<bin> [subcommand]"` prefix for "Always allow" rules.
pub fn bash_command_prefix(command: &str) -> Option<String> {
    let segs = scan_bash_segments(command)?;
    if segs.len() != 1 {
        return None;
    }
    let core = strip_env_prefix(&segs[0])?;
    let bin = core.first()?;
    let bin_name = bin.rsplit('/').next().unwrap_or(bin).to_ascii_lowercase();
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
        let Some(core) = strip_env_prefix(seg) else {
            return BashSafety::Dangerous("command wrapper uses flags".to_string());
        };
        let Some(bin) = core.first() else {
            continue;
        };
        let bin_lower = bin
            .rsplit('/')
            .next()
            .unwrap_or(bin.as_str())
            .to_ascii_lowercase();
        let bin_name = bin_lower.as_str();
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
        if bin_name == "selt" {
            let sub = core.get(1).map(String::as_str).unwrap_or("");
            if matches!(sub, "preview" | "secret") {
                return BashSafety::Dangerous(format!(
                    "selt {sub} accesses live desktop preview or secrets; use the dedicated tool"
                ));
            }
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

const READ_ONLY_BASH_BINS: [&str; 30] = [
    "ls", "ll", "pwd", "echo", "printf", "cat", "head", "wc", "stat", "file", "which", "type",
    "whoami", "uname", "date", "env", "printenv", "true", "false", "test", "[", "grep", "egrep",
    "fgrep", "ag", "diff", "cmp", "comm", "cut", "tr",
];

const READ_ONLY_BASH_EXTRA_BINS: [&str; 9] = [
    "basename", "dirname", "realpath", "readlink", "du", "df", "ps", "pgrep", "lsof",
];

const READ_ONLY_GIT_SUBCOMMANDS: [&str; 12] = [
    "status",
    "log",
    "diff",
    "show",
    "rev-parse",
    "rev-list",
    "describe",
    "ls-files",
    "ls-tree",
    "blame",
    "shortlog",
    "merge-base",
];

fn is_read_only_git_segment(args: &[String]) -> bool {
    let mut i = 0usize;
    while i < args.len() {
        let a = args[i].as_str();
        if matches!(a, "-C" | "--git-dir" | "--work-tree") {
            i += 2;
            continue;
        }
        if matches!(a, "--no-pager" | "-P" | "--paginate")
            || a.starts_with("--git-dir=")
            || a.starts_with("--work-tree=")
        {
            i += 1;
            continue;
        }
        if a.starts_with('-') {
            return false;
        }
        break;
    }
    let Some(sub) = args.get(i).map(String::as_str) else {
        return false;
    };
    let rest = &args[i + 1..];
    if READ_ONLY_GIT_SUBCOMMANDS.contains(&sub) {
        return !rest
            .iter()
            .any(|a| a == "--output" || a.starts_with("--output=") || a == "--ext-diff");
    }
    match sub {
        "branch" => rest.iter().all(|a| {
            matches!(
                a.as_str(),
                "-a" | "--all"
                    | "-r"
                    | "--remotes"
                    | "-v"
                    | "-vv"
                    | "--verbose"
                    | "-l"
                    | "--list"
                    | "--show-current"
                    | "--no-color"
                    | "--color"
                    | "--merged"
                    | "--no-merged"
            )
        }),
        "tag" => {
            rest.is_empty()
                || rest
                    .iter()
                    .all(|a| matches!(a.as_str(), "-l" | "--list" | "-n" | "--sort"))
        }
        "cat-file" => true,
        _ => false,
    }
}

/// Returns `true` strictly when every segment of `command` is a verified read-only shell command
/// with no redirections, command substitutions, subshells, background `&`, or file mutations.
/// Safe to execute concurrently alongside other read tools in `plan_tool_waves`.
pub fn is_read_only_bash_command(command: &str) -> bool {
    let trimmed = command.trim();
    if trimmed.is_empty() {
        return false;
    }
    let Some((segments, has_bg_amp)) = scan_bash_segments_meta(trimmed) else {
        return false;
    };
    if has_bg_amp || segments.is_empty() {
        return false;
    }
    for seg in &segments {
        let Some(core) = strip_env_prefix(seg) else {
            return false;
        };
        let Some(bin) = core.first() else {
            return false;
        };
        let bin_lower = bin
            .rsplit('/')
            .next()
            .unwrap_or(bin.as_str())
            .to_ascii_lowercase();
        let bin_name = bin_lower.as_str();
        let args = &core[1..];
        let ok = if READ_ONLY_BASH_BINS.contains(&bin_name)
            || READ_ONLY_BASH_EXTRA_BINS.contains(&bin_name)
        {
            true
        } else {
            match bin_name {
                "git" => is_read_only_git_segment(args),
                "rg" => !args.iter().any(|a| {
                    a == "--pre"
                        || a.starts_with("--pre=")
                        || a == "--pre-glob"
                        || a.starts_with("--pre-glob=")
                }),
                "fd" => !args.iter().any(|a| {
                    matches!(a.as_str(), "-x" | "-X" | "--exec" | "--exec-batch")
                        || a.starts_with("--exec=")
                        || a.starts_with("--exec-batch=")
                }),
                "tail" => !args.iter().any(|a| {
                    a == "--follow"
                        || a.starts_with("--follow=")
                        || (a.starts_with('-')
                            && !a.starts_with("--")
                            && a[1..].chars().any(|c| matches!(c, 'f' | 'F')))
                }),
                "find" => !args.iter().any(|a| {
                    matches!(
                        a.as_str(),
                        "-delete"
                            | "-exec"
                            | "-execdir"
                            | "-ok"
                            | "-okdir"
                            | "-fprint"
                            | "-fprint0"
                            | "-fprintf"
                            | "-fls"
                    )
                }),
                "sort" => !args.iter().any(|a| {
                    a.starts_with("--output")
                        || (a.starts_with('-') && !a.starts_with("--") && a[1..].contains('o'))
                }),
                "tree" => !args.iter().any(|a| {
                    a.starts_with("--output")
                        || (a.starts_with('-') && !a.starts_with("--") && a[1..].contains('o'))
                }),
                // `uniq [flags] [input [output]]` writes to its 2nd positional arg if given.
                "uniq" => {
                    let mut positional = 0usize;
                    let mut skip_next = false;
                    let mut ok_uniq = true;
                    for a in args {
                        if skip_next {
                            skip_next = false;
                            continue;
                        }
                        if a == "--" {
                            ok_uniq = false;
                            break;
                        }
                        if matches!(a.as_str(), "-f" | "-s" | "-w") {
                            skip_next = true;
                            continue;
                        }
                        if a.starts_with('-') {
                            continue;
                        }
                        positional += 1;
                        if positional > 1 {
                            ok_uniq = false;
                            break;
                        }
                    }
                    ok_uniq
                }
                "jq" => !args.iter().any(|a| a == "-i" || a == "--in-place"),
                _ => false,
            }
        };
        if !ok {
            return false;
        }
    }
    true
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
        || base == ".gitmodules"
        || has_path_segment(&lower, ".husky")
        || base == ".env"
        || base.starts_with(".env.")
        || base == ".npmrc"
        || base == ".netrc"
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

fn is_under_selt_state_dir(canon: &Path, lower_norm: &str) -> bool {
    if has_path_segment(lower_norm, ".selt")
        || has_path_segment(lower_norm, "library/application support/selt")
        || has_path_segment(lower_norm, ".local/share/selt")
        || has_path_segment(lower_norm, ".config/selt")
    {
        return true;
    }
    for var in ["SELT_DATA_DIR", "SELT_AGENT_DIR"] {
        if let Some(val) = std::env::var_os(var)
            && !val.is_empty()
        {
            let dir = PathBuf::from(val);
            let dir_canon = std::fs::canonicalize(&dir).unwrap_or(dir);
            if canon.starts_with(&dir_canon) {
                return true;
            }
        }
    }
    false
}

/// Unconditionally blocked internal Selt runtime, credential, and preview paths.
/// Enforced before `is_under_root` so even opening `~/.selt` or `/tmp` as a workspace
/// cannot expose live IPC sockets/tokens, auth stores, vault secrets, or preview profiles.
pub fn is_blocked_selt_internal_path(canon: &Path) -> bool {
    let norm = canon.to_string_lossy().replace('\\', "/");
    let lower = norm.to_ascii_lowercase();
    let base = lower.rsplit('/').next().unwrap_or("");
    if matches!(base, "cli-control.json" | "mcp-auth.json")
        || has_path_segment(&lower, "cef-profiles")
        || has_path_segment(&lower, "preview-profiles")
        || has_path_segment(&lower, "preview-shots")
        || has_path_segment(&lower, "selt-preview")
        || has_path_segment(&lower, "selt-preview-profiles")
    {
        return true;
    }
    (base == "auth.json" || has_path_segment(&lower, "secrets"))
        && is_under_selt_state_dir(canon, &lower)
}

/// Fail-closed sensitive credential/secret locations hard-blocked for reads outside project root
/// (even in `Always` permission mode).
pub fn is_blocked_external_read_path(canon: &Path) -> bool {
    if is_blocked_selt_internal_path(canon) {
        return true;
    }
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
        || has_path_segment(&lower, ".config/gcloud");
    if blocked_dir {
        return true;
    }

    let blocked_file = lower.ends_with("/.docker/config.json")
        || lower.ends_with("/.config/gh/hosts.yml")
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn blocked_external_read_paths_cover_preview_and_cli_control() {
        assert!(is_blocked_external_read_path(Path::new(
            "/Users/dev/.selt/app/cli-control.json"
        )));
        assert!(is_blocked_external_read_path(Path::new(
            "/Users/dev/.selt/app/cef-profiles/default/Cookies"
        )));
        assert!(is_blocked_external_read_path(Path::new(
            "/Users/dev/.selt/app/preview-profiles/p1/Local Storage"
        )));
        assert!(is_blocked_external_read_path(Path::new(
            "/Users/dev/.selt/app/preview-shots/shot-1.png"
        )));
        assert!(!is_blocked_external_read_path(Path::new(
            "/Users/dev/project/README.md"
        )));
    }

    #[test]
    fn selt_preview_and_secret_are_not_classified_safe() {
        assert!(matches!(
            classify_bash_command("selt preview open https://example.com"),
            BashSafety::Dangerous(_)
        ));
        assert!(matches!(
            classify_bash_command("/usr/local/bin/selt secret list"),
            BashSafety::Dangerous(_)
        ));
        assert!(matches!(
            classify_bash_command("FOO=1 selt preview status"),
            BashSafety::Dangerous(_)
        ));
    }

    #[test]
    fn classify_bash_command_hardens_grouping_wrappers_and_case() {
        for cmd in [
            "(rm -rf /)",
            "{ echo hi; }",
            "cat <(echo hi)",
            "tee >(cat)",
            "echo )oops",
            "echo }oops",
            "env -i rm -rf /",
            "env -u PATH git status",
            "env -S 'rm -rf /'",
            "env -- git status",
            "command -p rm -rf /",
            "time -p ls",
            "/usr/bin/ENV -i ls",
            "ENV rm -rf /",
            "/usr/bin/Env SUDO ls",
            "RM -rf /tmp/x",
            "Sudo ls",
            "/BIN/SH -c 'echo hi'",
            "Python3 -c 'import os'",
            "SELT preview open https://example.com",
            "GIT push --force",
        ] {
            assert!(
                matches!(classify_bash_command(cmd), BashSafety::Dangerous(_)),
                "expected Dangerous for: {cmd}"
            );
        }
        assert_eq!(
            classify_bash_command(r#"echo "(safe)" "{ok}""#),
            BashSafety::Safe
        );
        assert_eq!(
            classify_bash_command("ENV FOO=1 cargo test"),
            BashSafety::Safe
        );
        assert_eq!(bash_command_prefix("env -i cargo test"), None);
        assert_eq!(
            bash_command_prefix("ENV Cargo test").as_deref(),
            Some("cargo test")
        );
    }

    #[test]
    fn blocked_selt_internal_paths_cover_all_sensitive_names() {
        for p in [
            "/tmp/cli-control.json",
            "/Users/dev/.selt/agent/auth.json",
            "/Users/dev/.selt/agent/mcp-auth.json",
            "/Users/dev/.selt/app/secrets/vault.bin",
            "/Users/dev/.selt/app/cef-profiles/default/Cookies",
            "/Users/dev/.selt/preview-profiles/p1/db",
            "/Users/dev/.selt/app/preview-shots/s.png",
            "/tmp/selt-preview/sock",
            "/tmp/selt-preview-profiles/p1",
        ] {
            assert!(
                is_blocked_selt_internal_path(Path::new(p)),
                "expected blocked: {p}"
            );
        }
        assert!(!is_blocked_selt_internal_path(Path::new(
            "/Users/dev/project/src/main.rs"
        )));
        assert!(!is_blocked_selt_internal_path(Path::new(
            "/Users/dev/project/src/secrets/mod.rs"
        )));
        assert!(!is_blocked_selt_internal_path(Path::new(
            "/Users/dev/project/fixtures/auth.json"
        )));
    }

    #[test]
    fn sensitive_path_matches_nested_netrc_and_gitmodules() {
        assert!(is_sensitive_path(".netrc"));
        assert!(is_sensitive_path("sub/.netrc"));
        assert!(is_sensitive_path(".gitmodules"));
        assert!(is_sensitive_path("sub/.gitmodules"));
    }

    #[test]
    fn read_only_bash_classifier_allows_pure_reads_and_blocks_mutations() {
        for ro in [
            "git status -s",
            "git -C /tmp/repo log -n 10 --oneline",
            "git diff --stat HEAD~3..HEAD",
            "git branch --show-current",
            "git show HEAD:src/lib.rs",
            "find crates apps -name '*.rs' | wc -l",
            "ls -la && pwd",
            "rg -n foo crates/ | head -n 20",
            "tail -n 20 Cargo.toml",
            "fd -e rs crates/",
            "sort Cargo.toml | uniq",
        ] {
            assert!(is_read_only_bash_command(ro), "expected read-only: {ro}");
            assert_eq!(
                classify_bash_command(ro),
                BashSafety::Safe,
                "every read-only bash command must also classify Safe: {ro}"
            );
        }

        for mutating in [
            "",
            "cargo test",
            "npm run build",
            "rm -f foo.txt",
            "git commit -m 'msg'",
            "git branch new-feature",
            "git checkout main",
            "sed -i '' 's/a/b/' file.txt",
            "sed -n '1,10w out.txt' file.txt",
            "find . -name '*.tmp' -delete",
            "find . -exec rm {} +",
            "fd -x rm {}",
            "fd --exec-batch rm",
            "rg --pre sh foo crates/",
            "tail -f app.log",
            "tail -n 20 -F app.log",
            "git diff --output=out.patch",
            "sort -o out.txt in.txt",
            "sort -uo out.txt in.txt",
            "tree -o tree.txt",
            "uniq in.txt out.txt",
            "echo hi > out.txt",
            "ls & echo hi",
            "echo $(whoami)",
            "git status && cargo test",
        ] {
            assert!(
                !is_read_only_bash_command(mutating),
                "expected non-read-only: {mutating}"
            );
        }
    }
}
