//! Commit message drafting (`v0.1.80:electron/commit-message.ts` + `shared/commit-message.ts`).
//!
//! Builds a deterministic UTF-8 bounded diff context, parses structured or plain
//! model replies, provides a fast local heuristic draft from changed files, and
//! formats a shell-safe `git commit -m ...` text command (never spawns `git`).

use std::io::Write as _;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::{Arc, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use selt_shared::review_hunk::compute_review_hunks;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::terminal::sanitize_child_env;

pub const MAX_COMMIT_DIFF_BYTES: usize = 24 * 1024;
const TRUNCATED_DIFF_MARKER: &str = "... (truncated diff)\n";
const MAX_SUBJECT_CHARS: usize = 72;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CommitFileStatus {
    Created,
    Modified,
    Deleted,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommitDiffFile {
    pub rel_path: String,
    pub before: Option<String>,
    pub after: Option<String>,
    pub status: CommitFileStatus,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommitMessageDraft {
    pub subject: String,
    pub body: String,
}

fn utf8_prefix(text: &str, max_bytes: usize) -> &str {
    if max_bytes == 0 {
        return "";
    }
    if text.len() <= max_bytes {
        return text;
    }
    let mut end = max_bytes;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}

fn diff_section(file: &CommitDiffFile) -> String {
    let before_label = if file.before.is_none() {
        "/dev/null".to_string()
    } else {
        format!("a/{}", file.rel_path)
    };
    let after_label = if file.after.is_none() {
        "/dev/null".to_string()
    } else {
        format!("b/{}", file.rel_path)
    };
    let mut out = format!(
        "diff --git a/{p} b/{p}\n--- {before_label}\n+++ {after_label}\n",
        p = file.rel_path
    );
    let before = file.before.as_deref().unwrap_or("");
    let after = file.after.as_deref().unwrap_or("");
    let hunks = compute_review_hunks(before, after);
    if hunks.is_empty() {
        out.push_str("[no textual changes]\n");
        return out;
    }
    for h in hunks {
        out.push_str(&format!(
            "@@ -{},{} +{},{} @@\n",
            h.spec.original_start_line_number,
            h.original_lines.len(),
            h.spec.modified_start_line_number,
            h.modified_lines.len()
        ));
        for l in h.original_lines {
            out.push_str(&format!("-{l}\n"));
        }
        for l in h.modified_lines {
            out.push_str(&format!("+{l}\n"));
        }
    }
    out
}

/// Deterministic, UTF-8 bounded diff summary ordered by relative path.
pub fn build_commit_diff_context(files: &[CommitDiffFile], max_bytes: usize) -> String {
    let mut ordered: Vec<&CommitDiffFile> = files.iter().collect();
    ordered.sort_by(|a, b| a.rel_path.cmp(&b.rel_path));
    let mut out = String::new();
    let mut used = 0usize;
    for file in ordered {
        let section = diff_section(file);
        if used + section.len() <= max_bytes {
            out.push_str(&section);
            used += section.len();
            continue;
        }
        let budget = max_bytes.saturating_sub(used + TRUNCATED_DIFF_MARKER.len());
        if budget > 0 {
            let prefix = utf8_prefix(&section, budget);
            out.push_str(prefix);
            used += prefix.len();
        }
        out.push_str(utf8_prefix(
            TRUNCATED_DIFF_MARKER,
            max_bytes.saturating_sub(used),
        ));
        return out;
    }
    out
}

fn strip_ansi_and_controls(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut chars = raw.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\x1b' {
            match chars.peek().copied() {
                Some('[') => {
                    chars.next();
                    for c in chars.by_ref() {
                        if ('@'..='~').contains(&c) {
                            break;
                        }
                    }
                }
                Some(']') => {
                    chars.next();
                    let mut prev_esc = false;
                    for c in chars.by_ref() {
                        if c == '\x07' || (prev_esc && c == '\\') {
                            break;
                        }
                        prev_esc = c == '\x1b';
                    }
                }
                _ => {}
            }
            continue;
        }
        if ch == '\r' {
            if chars.peek() == Some(&'\n') {
                chars.next();
            }
            out.push('\n');
            continue;
        }
        let code = ch as u32;
        if (code < 0x20 && ch != '\n' && ch != '\t') || code == 0x7f {
            continue;
        }
        out.push(ch);
    }
    out
}

fn unwrap_fence(raw: &str) -> String {
    let trimmed = raw.trim();
    if let Some(rest) = trimmed.strip_prefix("```")
        && let Some(nl) = rest.find('\n')
        && let Some(inner) = rest[nl + 1..].strip_suffix("```")
    {
        return inner.trim().to_string();
    }
    trimmed.to_string()
}

fn clamp_subject(raw: &str) -> String {
    let first = raw
        .lines()
        .find(|l| !l.trim().is_empty())
        .unwrap_or("")
        .trim();
    if first.chars().count() <= MAX_SUBJECT_CHARS {
        first.to_string()
    } else {
        first.chars().take(MAX_SUBJECT_CHARS).collect()
    }
}

/// Parse JSON (`{subject, body}`) or plain-text commit draft, stripping ANSI/controls.
pub fn parse_commit_message_output(raw: &str) -> CommitMessageDraft {
    let cleaned = unwrap_fence(&strip_ansi_and_controls(raw));
    if let Ok(Value::Object(map)) = serde_json::from_str::<Value>(&cleaned)
        && let Some(subj) = map.get("subject").and_then(Value::as_str)
    {
        let body = map
            .get("body")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_string();
        return CommitMessageDraft {
            subject: clamp_subject(subj),
            body,
        };
    }
    let mut lines = cleaned.lines();
    let subject = clamp_subject(
        lines
            .by_ref()
            .find(|l| !l.trim().is_empty())
            .unwrap_or("chore: update files"),
    );
    let body = lines.collect::<Vec<_>>().join("\n").trim().to_string();
    CommitMessageDraft { subject, body }
}

/// Instant deterministic conventional-commit suggestion from reviewed files.
pub fn suggest_commit_draft(files: &[CommitDiffFile]) -> CommitMessageDraft {
    if files.is_empty() {
        return CommitMessageDraft {
            subject: "chore: update workspace".to_string(),
            body: String::new(),
        };
    }
    let mut ordered: Vec<&CommitDiffFile> = files.iter().collect();
    ordered.sort_by(|a, b| a.rel_path.cmp(&b.rel_path));

    let all_docs = ordered
        .iter()
        .all(|f| f.rel_path.ends_with(".md") || f.rel_path.starts_with("docs/"));
    let all_tests = ordered
        .iter()
        .all(|f| f.rel_path.contains("test") || f.rel_path.starts_with("tests/"));
    let all_created = ordered
        .iter()
        .all(|f| f.status == CommitFileStatus::Created);
    let kind = if all_docs {
        "docs"
    } else if all_tests {
        "test"
    } else if all_created {
        "feat"
    } else {
        "chore"
    };

    let scope = ordered
        .first()
        .and_then(|f| f.rel_path.split('/').next())
        .filter(|seg| !seg.is_empty() && ordered.iter().all(|f| f.rel_path.starts_with(seg)))
        .map(|s| format!("({s})"))
        .unwrap_or_default();

    let summary = if ordered.len() == 1 {
        let f = ordered[0];
        let verb = match f.status {
            CommitFileStatus::Created => "add",
            CommitFileStatus::Modified => "update",
            CommitFileStatus::Deleted => "remove",
        };
        let name = f.rel_path.rsplit('/').next().unwrap_or(&f.rel_path);
        format!("{verb} {name}")
    } else {
        format!("update {} files", ordered.len())
    };

    let subject = clamp_subject(&format!("{kind}{scope}: {summary}"));
    let body = ordered
        .iter()
        .take(15)
        .map(|f| {
            let tag = match f.status {
                CommitFileStatus::Created => "added",
                CommitFileStatus::Modified => "modified",
                CommitFileStatus::Deleted => "deleted",
            };
            format!("- {tag}: {}", f.rel_path)
        })
        .collect::<Vec<_>>()
        .join("\n");

    CommitMessageDraft { subject, body }
}

fn quote_posix_single(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\"'\"'"))
}

/// Format a shell-safe `git commit -m '...'` command string (text only; never executes git).
pub fn format_git_commit_command(draft: &CommitMessageDraft) -> String {
    let subj = draft.subject.trim();
    let body = draft.body.trim();
    if body.is_empty() {
        format!("git commit -m {}", quote_posix_single(subj))
    } else {
        format!(
            "git commit -m {} -m {}",
            quote_posix_single(subj),
            quote_posix_single(body)
        )
    }
}

/// Spawn an asynchronous commit-message draft via `selt-agent --complete`
/// (15s timeout, sanitized env), falling back to `suggest_commit_draft` when
/// offline, unauthenticated, or timed out.
pub fn spawn_commit_message_draft(
    files: Vec<CommitDiffFile>,
    agent_bin: PathBuf,
    cwd: PathBuf,
    wake: Option<Arc<dyn Fn() + Send + Sync>>,
) -> mpsc::Receiver<CommitMessageDraft> {
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        let fallback = suggest_commit_draft(&files);
        let diff_ctx = build_commit_diff_context(&files, MAX_COMMIT_DIFF_BYTES);
        let prompt = format!(
            "Draft a concise Conventional Commit message for this diff. Return JSON {{\"subject\":\"...\",\"body\":\"...\"}} only (subject <= 72 chars).\n\n{diff_ctx}"
        );
        let draft = run_agent_complete(&agent_bin, &cwd, &prompt)
            .filter(|raw| !raw.trim().is_empty())
            .map(|raw| parse_commit_message_output(&raw))
            .unwrap_or(fallback);
        let _ = tx.send(draft);
        if let Some(wake) = wake {
            wake();
        }
    });
    rx
}

fn run_agent_complete(agent_bin: &PathBuf, cwd: &PathBuf, prompt: &str) -> Option<String> {
    let mut cmd = Command::new(agent_bin);
    cmd.arg("--complete")
        .current_dir(cwd)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    cmd.env_clear();
    for (k, v) in sanitize_child_env(&[]) {
        cmd.env(k, v);
    }
    let mut child = cmd.spawn().ok()?;
    if let Some(mut stdin) = child.stdin.take() {
        let _ = stdin.write_all(prompt.as_bytes());
    }
    let stdout_pipe = child.stdout.take();
    let reader = thread::spawn(move || {
        use std::io::Read as _;
        let mut buf = Vec::new();
        if let Some(pipe) = stdout_pipe {
            let _ = pipe.take(64 * 1024).read_to_end(&mut buf);
        }
        buf
    });
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        if let Ok(Some(status)) = child.try_wait() {
            let out = reader.join().ok()?;
            if !status.success() {
                return None;
            }
            return String::from_utf8(out).ok();
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            let _ = reader.join();
            return None;
        }
        thread::sleep(Duration::from_millis(50));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builds_bounded_diff_context_parses_output_and_formats_shell_safe_command() {
        let files = vec![
            CommitDiffFile {
                rel_path: "src/b.rs".into(),
                before: Some("fn b() { 1 }\n".into()),
                after: Some("fn b() { 2 }\n".into()),
                status: CommitFileStatus::Modified,
            },
            CommitDiffFile {
                rel_path: "src/a.rs".into(),
                before: None,
                after: Some("pub fn a() {}\n".into()),
                status: CommitFileStatus::Created,
            },
        ];
        let ctx = build_commit_diff_context(&files, MAX_COMMIT_DIFF_BYTES);
        assert!(ctx.find("src/a.rs").unwrap() < ctx.find("src/b.rs").unwrap());
        assert!(ctx.contains("+pub fn a() {}"));

        let small = build_commit_diff_context(&files, 64);
        assert!(small.len() <= 64);
        assert!(small.ends_with(TRUNCATED_DIFF_MARKER) || small.contains("..."));

        let parsed = parse_commit_message_output(
            "```json\n\x1b[32m{\"subject\":\"feat(ui): add commit helper\",\"body\":\"- wire button\"}\x1b[0m\n```",
        );
        assert_eq!(parsed.subject, "feat(ui): add commit helper");
        assert_eq!(parsed.body, "- wire button");

        let draft = suggest_commit_draft(&files);
        assert_eq!(draft.subject, "chore(src): update 2 files");
        let cmd = format_git_commit_command(&CommitMessageDraft {
            subject: "fix: handle user's quote".into(),
            body: String::new(),
        });
        assert_eq!(cmd, "git commit -m 'fix: handle user'\"'\"'s quote'");
    }
}
