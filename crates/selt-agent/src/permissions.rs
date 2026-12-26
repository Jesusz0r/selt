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
            if matches!(sub, "preview" | "secret" | "desktop") {
                return BashSafety::Dangerous(format!(
                    "selt {sub} accesses live desktop/preview or secrets; use the dedicated tool"
                ));
            }
        }
        if matches!(bin_name, "selt-desktop-engine" | "selt-browser-engine") {
            return BashSafety::Dangerous(format!(
                "direct invocation of '{bin_name}' bypasses Selt tool guards; use the dedicated tool"
            ));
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

/// Suggested native tool when a `bash` command only reads, searches, or lists workspace files.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NativeReadSearchRedirect {
    Read,
    Search,
    Glob,
    ReadAndSearch,
}

impl NativeReadSearchRedirect {
    pub fn suggestion(self) -> &'static str {
        match self {
            Self::Read => {
                "read_file or read_files (use files: [{path, start_line, end_line}] for line ranges)"
            }
            Self::Search => {
                "grep (supports regex, paths, globs, case_insensitive, files_only, context) or symbols"
            }
            Self::Glob => "glob or read_file (on a directory)",
            Self::ReadAndSearch => "read_file/read_files, grep, glob, or symbols",
        }
    }
}

/// Strip benign stderr redirections (`2>/dev/null`, `2>&1`) outside quotes so read/search
/// commands like `rg -n foo src/ 2>/dev/null | head -n 40` can still be classified safely.
fn strip_benign_stderr_redirects(cmd: &str) -> String {
    let bytes = cmd.as_bytes();
    let mut out = String::with_capacity(cmd.len());
    let mut in_single = false;
    let mut in_double = false;
    let mut escaped = false;
    let mut i = 0usize;

    while i < bytes.len() {
        let ch = cmd[i..].chars().next().unwrap_or('\0');
        if escaped {
            out.push(ch);
            escaped = false;
            i += ch.len_utf8();
            continue;
        }
        if in_single {
            if ch == '\'' {
                in_single = false;
            }
            out.push(ch);
            i += ch.len_utf8();
            continue;
        }
        if ch == '\\' {
            escaped = true;
            out.push(ch);
            i += 1;
            continue;
        }
        if in_double {
            if ch == '"' {
                in_double = false;
            }
            out.push(ch);
            i += ch.len_utf8();
            continue;
        }
        if ch == '\'' {
            in_single = true;
            out.push(ch);
            i += 1;
            continue;
        }
        if ch == '"' {
            in_double = true;
            out.push(ch);
            i += 1;
            continue;
        }
        let prev_boundary =
            i == 0 || matches!(bytes[i - 1], b' ' | b'\t' | b'\n' | b';' | b'|' | b'&');
        if prev_boundary {
            let rest = &cmd[i..];
            let matched = if rest.starts_with("2>/dev/null") {
                Some("2>/dev/null".len())
            } else if rest.starts_with("2>&1") {
                Some("2>&1".len())
            } else {
                None
            };
            if let Some(len) = matched {
                let end = i + len;
                let next_boundary = end == bytes.len()
                    || matches!(bytes[end], b' ' | b'\t' | b'\n' | b';' | b'|' | b'&');
                if next_boundary {
                    out.push(' ');
                    i = end;
                    continue;
                }
            }
        }
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn is_pure_sed_print_script(script: &str) -> bool {
    let trimmed = script.trim();
    if trimmed.is_empty() {
        return false;
    }
    let mut saw_print = false;
    for b in trimmed.bytes() {
        match b {
            b'0'..=b'9' | b',' | b';' | b'$' | b' ' | b'\t' | b'q' => {}
            b'p' => saw_print = true,
            _ => return false,
        }
    }
    saw_print
}

fn is_virtual_fs_arg(arg: &str) -> bool {
    arg.starts_with("/dev/") || arg.starts_with("/proc/") || arg.starts_with("/sys/")
}

fn is_tmp_or_log_path(arg: &str) -> bool {
    arg.starts_with("/tmp/")
        || arg.starts_with("/private/tmp/")
        || arg.starts_with("/var/folders/")
        || arg.ends_with(".log")
}

fn short_flag_contains(arg: &str, needle: &[char]) -> bool {
    arg.starts_with('-')
        && !arg.starts_with("--")
        && arg.len() > 1
        && arg[1..].chars().any(|c| needle.contains(&c))
}

/// Returns `Some(redirect)` when every segment of `command` is purely reading, searching, or
/// listing workspace files (plus optional `echo`/`printf` separators or pipe filters like `head`/
/// `sort`/`uniq`) and could be served directly by native `read_file`, `read_files`, `grep`,
/// `glob`, or `symbols`. Returns `None` for any build/test/git/CLI/mutation/counting/redirection
/// command so legitimate `bash` usage is never intercepted.
pub fn classify_redundant_read_search_bash(command: &str) -> Option<NativeReadSearchRedirect> {
    let trimmed = command.trim();
    if trimmed.is_empty() {
        return None;
    }
    let cleaned = strip_benign_stderr_redirects(trimmed);
    // Reject unquoted stdin redirection as well as any redirection/subshell rejected by scanner.
    let (segments, has_bg_amp) = scan_bash_segments_meta(&cleaned)?;
    if has_bg_amp || segments.is_empty() {
        return None;
    }
    if segments
        .iter()
        .flatten()
        .any(|tok| tok.starts_with('<') || is_virtual_fs_arg(tok))
    {
        return None;
    }

    let mut has_read = false;
    let mut has_search = false;
    let mut has_glob = false;

    for seg in &segments {
        let core = strip_env_prefix(seg)?;
        let Some(bin) = core.first() else {
            continue;
        };
        let bin_lower = bin
            .rsplit('/')
            .next()
            .unwrap_or(bin.as_str())
            .to_ascii_lowercase();
        let bin_name = bin_lower.as_str();
        let args = &core[1..];

        match bin_name {
            "cat" => {
                if args.iter().any(|a| {
                    matches!(
                        a.as_str(),
                        "--show-all"
                            | "--show-nonprinting"
                            | "--show-ends"
                            | "--show-tabs"
                            | "--squeeze-blank"
                    ) || short_flag_contains(a, &['A', 'v', 'e', 'E', 't', 'T', 's'])
                }) {
                    return None;
                }
                let positionals: Vec<&String> = args
                    .iter()
                    .filter(|a| !a.starts_with('-') && a.as_str() != "-")
                    .collect();
                if !positionals.is_empty() {
                    if positionals.iter().any(|p| is_tmp_or_log_path(p)) {
                        return None;
                    }
                    has_read = true;
                }
                // `cat` with no positional args is a pipeline pass-through filter.
            }
            "nl" => {
                let positionals: Vec<&String> =
                    args.iter().filter(|a| !a.starts_with('-')).collect();
                if positionals.is_empty() || positionals.iter().any(|p| is_tmp_or_log_path(p)) {
                    return None;
                }
                has_read = true;
            }
            "head" | "tail" => {
                if bin_name == "tail"
                    && args.iter().any(|a| {
                        a == "--follow"
                            || a.starts_with("--follow=")
                            || short_flag_contains(a, &['f', 'F'])
                    })
                {
                    return None;
                }
                // Extract positional file args, skipping values bound to `-n`/`-c`.
                let mut positionals: Vec<&str> = Vec::new();
                let mut skip_next = false;
                for a in args {
                    if skip_next {
                        skip_next = false;
                        continue;
                    }
                    if matches!(a.as_str(), "-n" | "-c" | "--lines" | "--bytes") {
                        skip_next = true;
                        continue;
                    }
                    if a.starts_with('-') {
                        continue;
                    }
                    positionals.push(a.as_str());
                }
                if !positionals.is_empty() {
                    if positionals.iter().any(|p| is_tmp_or_log_path(p)) {
                        return None;
                    }
                    has_read = true;
                }
                // Otherwise acts as a pipe slicer (e.g. `grep ... | head -n 40`).
            }
            "sed" => {
                let mut has_n = false;
                let mut scripts: Vec<&str> = Vec::new();
                let mut positionals: Vec<&str> = Vec::new();
                let mut expect_expr = false;
                for a in args {
                    if expect_expr {
                        scripts.push(a.as_str());
                        expect_expr = false;
                        continue;
                    }
                    if a == "-n" || a == "--quiet" || a == "--silent" {
                        has_n = true;
                        continue;
                    }
                    if a == "-e" || a == "--expression" {
                        expect_expr = true;
                        continue;
                    }
                    if a == "-i"
                        || a.starts_with("-i")
                        || a == "--in-place"
                        || a.starts_with("--in-place=")
                        || a == "-f"
                        || a == "--file"
                        || a.starts_with("--file=")
                    {
                        return None;
                    }
                    if a.starts_with('-') {
                        return None;
                    }
                    if scripts.is_empty() {
                        scripts.push(a.as_str());
                    } else {
                        positionals.push(a.as_str());
                    }
                }
                if !has_n
                    || scripts.is_empty()
                    || positionals.is_empty()
                    || !scripts.iter().all(|s| is_pure_sed_print_script(s))
                    || positionals.iter().any(|p| is_tmp_or_log_path(p))
                {
                    return None;
                }
                has_read = true;
            }
            "grep" | "egrep" | "fgrep" | "rg" | "ag" => {
                if bin_name == "rg" && args.iter().any(|a| a == "--files") {
                    has_glob = true;
                    continue;
                }
                if args.iter().any(|a| {
                    matches!(
                        a.as_str(),
                        "--count"
                            | "--count-matches"
                            | "--only-matching"
                            | "--stats"
                            | "--type-list"
                            | "--pcre2"
                            | "--multiline"
                            | "--text"
                            | "--pre"
                            | "--pre-glob"
                    ) || a.starts_with("--pre=")
                        || a.starts_with("--pre-glob=")
                        || short_flag_contains(a, &['c', 'o', 'P', 'U', 'a', 'z'])
                }) {
                    return None;
                }
                has_search = true;
            }
            "find" => {
                if args.iter().any(|a| {
                    matches!(
                        a.as_str(),
                        "-delete"
                            | "-exec"
                            | "-execdir"
                            | "-ok"
                            | "-okdir"
                            | "-printf"
                            | "-fprintf"
                            | "-fprint"
                            | "-fprint0"
                            | "-fls"
                            | "-mtime"
                            | "-mmin"
                            | "-atime"
                            | "-amin"
                            | "-ctime"
                            | "-cmin"
                            | "-newer"
                            | "-size"
                            | "-perm"
                            | "-user"
                            | "-group"
                            | "-empty"
                            | "-links"
                            | "-inum"
                            | "-samefile"
                    )
                }) {
                    return None;
                }
                has_glob = true;
            }
            "fd" => {
                if args.iter().any(|a| {
                    matches!(
                        a.as_str(),
                        "-x" | "-X"
                            | "--exec"
                            | "--exec-batch"
                            | "--changed-within"
                            | "--changed-before"
                            | "-S"
                            | "--size"
                            | "-o"
                            | "--owner"
                    ) || a.starts_with("--exec=")
                        || a.starts_with("--exec-batch=")
                        || a.starts_with("--size=")
                }) {
                    return None;
                }
                has_glob = true;
            }
            "ls" => {
                // Allow `ls -l` / `-lh` / `-S` / `-t` (metadata, sizes, timestamps, symlinks).
                if args.iter().any(|a| {
                    matches!(a.as_str(), "--long" | "--human-readable" | "--size")
                        || short_flag_contains(a, &['l', 'h', 'S', 't'])
                }) {
                    return None;
                }
                has_glob = true;
            }
            "tree" => {
                if args.iter().any(|a| {
                    a.starts_with("--output")
                        || short_flag_contains(a, &['o', 's', 'h', 'p', 'u', 'g'])
                }) {
                    return None;
                }
                has_glob = true;
            }
            // Pure formatting/pipe helpers allowed only alongside a primary read/search segment.
            "sort" => {
                if args
                    .iter()
                    .any(|a| a.starts_with("--output") || short_flag_contains(a, &['o']))
                {
                    return None;
                }
            }
            "uniq" => {
                if args
                    .iter()
                    .any(|a| a == "--count" || short_flag_contains(a, &['c']))
                {
                    return None;
                }
                let positionals = args.iter().filter(|a| !a.starts_with('-')).count();
                if positionals > 1 {
                    return None;
                }
            }
            "cut" | "tr" | "echo" | "printf" | "true" => {}
            _ => return None,
        }
    }

    match (has_read, has_search, has_glob) {
        (false, false, false) => None,
        (true, false, false) => Some(NativeReadSearchRedirect::Read),
        (false, true, false) => Some(NativeReadSearchRedirect::Search),
        (false, false, true) => Some(NativeReadSearchRedirect::Glob),
        _ => Some(NativeReadSearchRedirect::ReadAndSearch),
    }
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

#[inline]
fn starts_with_ascii_icase(s: &str, prefix: &str) -> bool {
    s.len() >= prefix.len() && s.as_bytes()[..prefix.len()].eq_ignore_ascii_case(prefix.as_bytes())
}

fn is_secret_credential_basename_icase(base: &str) -> bool {
    if base.eq_ignore_ascii_case(".env.example")
        || base.eq_ignore_ascii_case(".env.sample")
        || base.eq_ignore_ascii_case(".env.template")
        || base.eq_ignore_ascii_case(".env.dist")
    {
        return false;
    }
    base.eq_ignore_ascii_case(".env")
        || starts_with_ascii_icase(base, ".env.")
        || base.eq_ignore_ascii_case(".npmrc")
        || base.eq_ignore_ascii_case(".netrc")
}

#[inline]
fn ends_with_ascii_icase(s: &str, suffix: &str) -> bool {
    s.len() >= suffix.len()
        && s.as_bytes()[s.len() - suffix.len()..].eq_ignore_ascii_case(suffix.as_bytes())
}

/// True when a project-relative path touches sensitive configuration or credential directories
/// (used to guard writes/edits and in-project `@file` auto-attachments).
pub fn is_sensitive_path(rel_path: &str) -> bool {
    let mut base = "";
    for seg in rel_path.split(['/', '\\']) {
        if seg.is_empty() {
            continue;
        }
        base = seg;
        if seg.eq_ignore_ascii_case(".git")
            || seg.eq_ignore_ascii_case(".husky")
            || seg.eq_ignore_ascii_case(".ssh")
            || seg.eq_ignore_ascii_case(".aws")
        {
            return true;
        }
    }
    base.eq_ignore_ascii_case(".gitmodules")
        || base.eq_ignore_ascii_case(".env")
        || starts_with_ascii_icase(base, ".env.")
        || base.eq_ignore_ascii_case(".npmrc")
        || base.eq_ignore_ascii_case(".netrc")
}

/// True when a project-relative path points to a credential/env file that requires explicit
/// approval before reading or grepping (allows non-secret `.env.example`/`.sample`/`.template`/`.dist`).
pub fn is_secret_credential_read_path(rel_path: &str) -> bool {
    let mut base = "";
    for seg in rel_path.split(['/', '\\']) {
        if seg.is_empty() {
            continue;
        }
        base = seg;
        if seg.eq_ignore_ascii_case(".ssh") || seg.eq_ignore_ascii_case(".aws") {
            return true;
        }
    }
    is_secret_credential_basename_icase(base)
}

fn is_under_selt_state_dir(canon: &Path, path_str: &str) -> bool {
    let mut prev2 = "";
    let mut prev1 = "";
    for seg in path_str.split(['/', '\\']) {
        if seg.is_empty() {
            continue;
        }
        if seg.eq_ignore_ascii_case(".selt") {
            return true;
        }
        if seg.eq_ignore_ascii_case("selt")
            && (prev1.eq_ignore_ascii_case(".config")
                || (prev2.eq_ignore_ascii_case(".local") && prev1.eq_ignore_ascii_case("share"))
                || (prev2.eq_ignore_ascii_case("library")
                    && prev1.eq_ignore_ascii_case("application support")))
        {
            return true;
        }
        prev2 = prev1;
        prev1 = seg;
    }
    for var in [
        "SELT_DATA_DIR",
        "SELT_AGENT_DIR",
        "SELT_EVENTS_DIR",
        "SELT_AUTH_PATH",
    ] {
        if let Some(val) = std::env::var_os(var)
            && !val.is_empty()
        {
            let dir = PathBuf::from(val);
            if canon.starts_with(&dir) {
                return true;
            }
            if let Ok(dir_canon) = std::fs::canonicalize(&dir)
                && canon.starts_with(&dir_canon)
            {
                return true;
            }
        }
    }
    false
}

/// Returns true when `canon` lies inside Selt's own configuration, state, or event directories
/// (`~/.selt`, `<project>/.selt`, platform Selt config/data dirs, `$SELT_DATA_DIR`,
/// `$SELT_AGENT_DIR`, `$SELT_EVENTS_DIR`, `$SELT_AUTH_PATH`). Used to prevent agent write/edit/patch
/// mutations from altering Selt config, MCP definitions, permissions, or sidecar/gate state.
pub fn is_selt_state_dir_path(canon: &Path) -> bool {
    let path_str = canon.to_string_lossy();
    is_under_selt_state_dir(canon, &path_str)
}

/// Unconditionally blocked internal Selt runtime, credential, and preview paths.
/// Enforced before `is_under_root` so even opening `~/.selt` or `/tmp` as a workspace
/// cannot expose live IPC sockets/tokens, auth stores, vault secrets, or preview profiles.
pub fn is_blocked_selt_internal_path(canon: &Path) -> bool {
    let path_str = canon.to_string_lossy();
    let mut base = "";
    let mut has_secrets = false;
    for seg in path_str.split(['/', '\\']) {
        if seg.is_empty() {
            continue;
        }
        base = seg;
        if seg.eq_ignore_ascii_case("cef-profiles")
            || seg.eq_ignore_ascii_case("preview-profiles")
            || seg.eq_ignore_ascii_case("preview-shots")
            || seg.eq_ignore_ascii_case("selt-preview")
            || seg.eq_ignore_ascii_case("selt-preview-profiles")
        {
            return true;
        }
        if seg.eq_ignore_ascii_case("secrets") {
            has_secrets = true;
        }
    }
    if base.eq_ignore_ascii_case("cli-control.json") || base.eq_ignore_ascii_case("mcp-auth.json") {
        return true;
    }
    (base.eq_ignore_ascii_case("auth.json") || has_secrets)
        && is_under_selt_state_dir(canon, &path_str)
}

/// Fail-closed sensitive credential/secret locations hard-blocked for reads outside project root
/// (even in `Always` permission mode).
pub fn is_blocked_external_read_path(canon: &Path) -> bool {
    if is_blocked_selt_internal_path(canon) {
        return true;
    }
    let path_str = canon.to_string_lossy();
    let is_rooted = path_str.starts_with(['/', '\\']);
    let mut prev2 = "";
    let mut prev1 = "";
    let mut base = "";
    let mut seg_count = 0usize;
    for seg in path_str.split(['/', '\\']) {
        if seg.is_empty() {
            continue;
        }
        seg_count += 1;
        prev2 = prev1;
        prev1 = base;
        base = seg;
        if seg.eq_ignore_ascii_case(".ssh")
            || seg.eq_ignore_ascii_case(".aws")
            || seg.eq_ignore_ascii_case(".gnupg")
            || seg.eq_ignore_ascii_case(".kube")
            || seg.eq_ignore_ascii_case(".password-store")
            || seg.eq_ignore_ascii_case(".azure")
            || (prev1.eq_ignore_ascii_case("library") && seg.eq_ignore_ascii_case("keychains"))
            || (prev1.eq_ignore_ascii_case(".config") && seg.eq_ignore_ascii_case("gcloud"))
        {
            return true;
        }
    }

    let is_etc_passwd_file = is_rooted
        && ((seg_count == 2 && prev1.eq_ignore_ascii_case("etc"))
            || (seg_count == 3
                && prev2.eq_ignore_ascii_case("private")
                && prev1.eq_ignore_ascii_case("etc")))
        && (base.eq_ignore_ascii_case("shadow")
            || base.eq_ignore_ascii_case("gshadow")
            || base.eq_ignore_ascii_case("master.passwd"));
    let blocked_file = (prev1.eq_ignore_ascii_case(".docker")
        && base.eq_ignore_ascii_case("config.json"))
        || (prev2.eq_ignore_ascii_case(".config")
            && prev1.eq_ignore_ascii_case("gh")
            && base.eq_ignore_ascii_case("hosts.yml"))
        || is_etc_passwd_file;
    if blocked_file {
        return true;
    }

    if is_secret_credential_basename_icase(base) {
        return true;
    }

    base.eq_ignore_ascii_case(".pypirc")
        || base.eq_ignore_ascii_case(".git-credentials")
        || base.eq_ignore_ascii_case(".vault-token")
        || base.eq_ignore_ascii_case("id_rsa")
        || base.eq_ignore_ascii_case("id_ed25519")
        || base.eq_ignore_ascii_case("id_ecdsa")
        || base.eq_ignore_ascii_case("id_dsa")
        || ends_with_ascii_icase(base, ".pem")
        || ends_with_ascii_icase(base, ".key")
        || ends_with_ascii_icase(base, ".p8")
        || ends_with_ascii_icase(base, ".p12")
        || ends_with_ascii_icase(base, ".pfx")
        || ends_with_ascii_icase(base, ".jks")
        || ends_with_ascii_icase(base, ".keystore")
        || ends_with_ascii_icase(base, ".kdbx")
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
        for p in [
            "/Users/dev/.selt/agent/mcp.json",
            "/Users/dev/.selt/app/preferences.json",
            "/Users/dev/project/.selt/permissions.json",
            "/Users/dev/Library/Application Support/selt/preferences.json",
            "/home/dev/.config/selt/config.json",
        ] {
            assert!(
                is_selt_state_dir_path(Path::new(p)),
                "expected Selt state dir path: {p}"
            );
        }
        assert!(!is_selt_state_dir_path(Path::new(
            "/Users/dev/project/src/main.rs"
        )));
        assert!(!is_selt_state_dir_path(Path::new(
            "/Users/dev/.agents/skills/demo/SKILL.md"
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

    #[test]
    fn path_security_guards_reject_dot_env_dot_trailing_and_repeated_slashes() {
        assert!(is_sensitive_path(".env."));
        assert!(is_sensitive_path(".env/"));
        assert!(is_secret_credential_read_path(".env."));
        assert!(is_secret_credential_read_path(".env/"));
        assert!(!is_secret_credential_read_path(".env.example"));

        assert!(is_blocked_selt_internal_path(Path::new(
            "/tmp/cli-control.json/"
        )));
        assert!(is_blocked_selt_internal_path(Path::new(
            "/Users/u/Library//Application Support/selt/auth.json"
        )));
        assert!(is_blocked_external_read_path(Path::new("/etc/shadow/")));
        assert!(is_blocked_external_read_path(Path::new("//etc//shadow")));
        assert!(is_blocked_external_read_path(Path::new(
            "/private/etc/master.passwd"
        )));
        assert!(!is_blocked_external_read_path(Path::new("etc/shadow")));
        assert!(is_blocked_external_read_path(Path::new(
            "/home/u/.docker/config.json/"
        )));
        assert!(is_blocked_external_read_path(Path::new(
            "/home/u/.docker//config.json"
        )));
        assert!(is_blocked_external_read_path(Path::new(
            "/home/u/.config//gh/hosts.yml"
        )));
        assert!(is_blocked_external_read_path(Path::new(
            "/Users/u/Library//Keychains/login.keychain"
        )));
        assert!(is_blocked_external_read_path(Path::new("/tmp/.env./")));
    }

    #[test]
    fn classify_redundant_read_search_bash_catches_pure_reads_and_allows_cli_work() {
        for (cmd, expected) in [
            ("cat src/lib.rs", NativeReadSearchRedirect::Read),
            ("sed -n '1,80p' src/lib.rs", NativeReadSearchRedirect::Read),
            (
                "echo '=== a ===' && sed -n '1,40p' a.rs && echo '=== b ===' && head -n 50 b.rs",
                NativeReadSearchRedirect::Read,
            ),
            ("nl -ba src/main.rs", NativeReadSearchRedirect::Read),
            ("rg -n 'foo' crates/", NativeReadSearchRedirect::Search),
            (
                "grep -rn 'bar' src/ 2>/dev/null | head -n 40",
                NativeReadSearchRedirect::Search,
            ),
            (
                "grep -rn 'bar' src/ 2>&1 | sort | head -n 30",
                NativeReadSearchRedirect::Search,
            ),
            (
                "find src -maxdepth 3 -name '*.rs'",
                NativeReadSearchRedirect::Glob,
            ),
            ("ls src/tools", NativeReadSearchRedirect::Glob),
            ("rg --files src/", NativeReadSearchRedirect::Glob),
            (
                "rg -n foo src/ && sed -n '1,40p' src/a.rs",
                NativeReadSearchRedirect::ReadAndSearch,
            ),
        ] {
            assert_eq!(
                classify_redundant_read_search_bash(cmd),
                Some(expected),
                "expected {expected:?} for: {cmd}"
            );
        }

        for allowed in [
            "git status",
            "git log -n 10 | grep fix",
            "npm test | head -n 40",
            "cargo test --offline",
            "mkdir -p packages/discounts && ls packages/discounts",
            "grep -rn 'foo' src/ | wc -l",
            "grep -c 'foo' src/a.rs",
            "rg -o 'foo\\w+' src/a.rs",
            "sed -i '' 's/a/b/g' src/a.rs",
            "sed -n '1,10w out.txt' src/a.rs",
            "tail -f app.log",
            "tail -n 30 /tmp/selt-bash-bg-123.log",
            "cat /tmp/output.log",
            "ls -la src/",
            "cat package.json | jq '.scripts'",
            "echo hello",
            "cat a.rs > b.rs",
            "find . -mtime -1",
            "find . -name '*.tmp' -delete",
            "cat /proc/cpuinfo",
        ] {
            assert_eq!(
                classify_redundant_read_search_bash(allowed),
                None,
                "expected allowed (None) for: {allowed}"
            );
        }
    }
}
