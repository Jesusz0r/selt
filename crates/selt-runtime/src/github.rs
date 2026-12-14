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
    pub draft: String,
    pub fetched_metadata: bool,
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
        .stdin(Stdio::null());
    cmd.env_clear();
    for (k, v) in sanitize_child_env(&[("GH_PROMPT_DISABLED", "1")]) {
        cmd.env(k, v);
    }
    let output = cmd.output().ok()?;
    if !output.status.success() {
        return None;
    }
    let val: Value = serde_json::from_slice(&output.stdout).ok()?;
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
        let draft = match fetched {
            Some((title, body)) => {
                format_github_terminal_draft(&parsed, Some(&title), Some(&body), None)
            }
            None => format_github_terminal_draft(&parsed, None, None, None),
        };
        let _ = tx.send(GithubIntakeResult {
            reference_label: parsed.short_label(),
            draft,
            fetched_metadata,
        });
        if let Some(wake) = wake {
            wake();
        }
    });
    rx
}
