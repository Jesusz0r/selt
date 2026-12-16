//! GitHub repository remote resolution and non-blocking bounded issue/PR intake.

use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::{Arc, mpsc};
use std::thread;

use selt_shared::github_ref::{
    GithubIntakeKind, GithubRepo, ParsedGithubRef, format_github_terminal_draft,
    resolve_default_github_repo,
};
use serde_json::Value;

use crate::terminal::sanitize_child_env;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GithubIntakeResult {
    pub reference_label: String,
    pub kind_label: String,
    pub title: String,
    pub body_preview: String,
    pub checklist_items: Vec<String>,
    pub draft: String,
    pub fetched_metadata: bool,
}

/// Extract unchecked/checked Markdown checklist items (`- [ ] ...`, `* [ ] ...`)
/// from an issue or PR body for one-click Plan Board import.
pub fn extract_github_checklist_items(body: &str) -> Vec<String> {
    let mut out = Vec::new();
    for raw in body.lines() {
        let trimmed = raw.trim();
        let rest = trimmed
            .strip_prefix("- [ ]")
            .or_else(|| trimmed.strip_prefix("* [ ]"))
            .or_else(|| trimmed.strip_prefix("+ [ ]"))
            .map(str::trim);
        if let Some(item) = rest
            && !item.is_empty()
        {
            out.push(item.chars().take(240).collect());
            if out.len() >= 20 {
                break;
            }
        }
    }
    out
}

/// Resolve the default GitHub `owner/repo` from configured remotes via `selt-core`.
pub fn resolve_repo_for_root(root: &Path) -> Option<GithubRepo> {
    let val = selt_core::dispatch("git-remotes", &serde_json::json!({ "root": root })).ok()?;
    let arr = val.get("remotes")?.as_array()?;
    let remotes: Vec<(String, String)> = arr
        .iter()
        .filter_map(|item| {
            let name = item.get("name")?.as_str()?.to_string();
            let url = item.get("url")?.as_str()?.to_string();
            Some((name, url))
        })
        .collect();
    resolve_default_github_repo(&remotes)
}

fn run_gh_view(subcmd: &str, repo_arg: &str, num_arg: &str) -> Option<(String, String)> {
    let mut cmd = Command::new("gh");
    cmd.arg(subcmd)
        .arg("view")
        .arg(num_arg)
        .arg("--repo")
        .arg(repo_arg)
        .arg("--json")
        .arg("title,body")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    cmd.env_clear();
    for (k, v) in sanitize_child_env(&[("GH_PROMPT_DISABLED", "1")]) {
        cmd.env(k, v);
    }
    let mut child = cmd.spawn().ok()?;
    let stdout_h = child.stdout.take().map(|mut p| {
        std::thread::spawn(move || {
            let mut buf = Vec::new();
            let _ =
                std::io::Read::read_to_end(&mut std::io::Read::take(&mut p, 512 * 1024), &mut buf);
            buf
        })
    });
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
    let status = loop {
        match child.try_wait() {
            Ok(Some(st)) => break Some(st),
            Ok(None) if std::time::Instant::now() >= deadline => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
            Ok(None) => std::thread::sleep(std::time::Duration::from_millis(25)),
            Err(_) => return None,
        }
    }?;
    if !status.success() {
        return None;
    }
    let stdout = stdout_h.and_then(|h| h.join().ok())?;
    let val: Value = serde_json::from_slice(&stdout).ok()?;
    let title = val
        .get("title")
        .and_then(|v| v.as_str())
        .unwrap_or_default()
        .to_string();
    let body = val
        .get("body")
        .and_then(|v| v.as_str())
        .unwrap_or_default()
        .to_string();
    Some((title, body))
}

fn fetch_with_gh(parsed: &mut ParsedGithubRef) -> Option<(String, String)> {
    let repo_arg = format!("{}/{}", parsed.owner, parsed.repo);
    let num_arg = parsed.number.to_string();
    match parsed.hint_kind {
        Some(GithubIntakeKind::Pr) => run_gh_view("pr", &repo_arg, &num_arg),
        Some(GithubIntakeKind::Issue) => run_gh_view("issue", &repo_arg, &num_arg),
        None => {
            if let Some(hit) = run_gh_view("issue", &repo_arg, &num_arg) {
                parsed.hint_kind = Some(GithubIntakeKind::Issue);
                return Some(hit);
            }
            if let Some(hit) = run_gh_view("pr", &repo_arg, &num_arg) {
                parsed.hint_kind = Some(GithubIntakeKind::Pr);
                return Some(hit);
            }
            None
        }
    }
}

/// Fetch bounded GitHub issue/PR context off the UI thread and fall back cleanly to the URL.
pub fn spawn_github_intake(
    mut parsed: ParsedGithubRef,
    wake: Option<Arc<dyn Fn() + Send + Sync>>,
) -> mpsc::Receiver<GithubIntakeResult> {
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        let fetched = fetch_with_gh(&mut parsed);
        let fetched_metadata = fetched.is_some();
        let kind_label = match parsed.hint_kind {
            Some(GithubIntakeKind::Pr) => "PR".to_string(),
            _ => "Issue".to_string(),
        };
        let (title, body_preview, checklist_items, draft) = match fetched {
            Some((title, body)) => {
                let checklist = extract_github_checklist_items(&body);
                let preview: String = body.chars().take(4_000).collect();
                let draft = format_github_terminal_draft(&parsed, Some(&title), Some(&body), None);
                (title, preview, checklist, draft)
            }
            None => (
                parsed.short_label(),
                String::new(),
                Vec::new(),
                format_github_terminal_draft(&parsed, None, None, None),
            ),
        };
        let _ = tx.send(GithubIntakeResult {
            reference_label: parsed.short_label(),
            kind_label,
            title,
            body_preview,
            checklist_items,
            draft,
            fetched_metadata,
        });
        if let Some(wake) = wake {
            wake();
        }
    });
    rx
}
