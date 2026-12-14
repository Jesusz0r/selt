//! GitHub issue/PR reference parsing and sanitized terminal prompt framing.

use crate::web_preview::sanitize_preview_text;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GithubRepo {
    pub owner: String,
    pub repo: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GithubIntakeKind {
    Issue,
    Pr,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedGithubRef {
    pub owner: String,
    pub repo: String,
    pub number: u64,
    pub hint_kind: Option<GithubIntakeKind>,
}

impl ParsedGithubRef {
    pub fn canonical_url(&self) -> String {
        let segment = match self.hint_kind {
            Some(GithubIntakeKind::Pr) => "pull",
            Some(GithubIntakeKind::Issue) | None => "issues",
        };
        format!(
            "https://github.com/{}/{}/{}/{}",
            self.owner, self.repo, segment, self.number
        )
    }

    pub fn short_label(&self) -> String {
        format!("{}/{}#{}", self.owner, self.repo, self.number)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GithubOmnibarRef {
    pub raw_ref: String,
    pub label: String,
    pub kind: Option<GithubIntakeKind>,
    pub is_url: bool,
}

fn is_github_name(value: &str) -> bool {
    !value.is_empty()
        && value != "."
        && value != ".."
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

fn positive_issue_number(raw: &str) -> Option<u64> {
    if raw.is_empty() || !raw.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    raw.parse::<u64>().ok().filter(|&n| n > 0)
}

/// Parse a GitHub remote URL into `owner/repo`. Strictly `github.com`.
pub fn parse_github_remote_url(url: &str) -> Option<GithubRepo> {
    let raw = url.trim();
    if raw.is_empty() {
        return None;
    }

    let path_part = if let Some(rest) = raw.strip_prefix("https://") {
        let (host, path) = rest.split_once('/')?;
        if !host.eq_ignore_ascii_case("github.com") {
            return None;
        }
        path
    } else if let Some(rest) = raw.strip_prefix("ssh://") {
        let rest = rest.split_once('@').map_or(rest, |(_, after)| after);
        let (host, path) = rest.split_once('/')?;
        if !host.eq_ignore_ascii_case("github.com") {
            return None;
        }
        path
    } else {
        let after_at = raw.split_once('@').map_or(raw, |(_, after)| after);
        let (host, path) = after_at.split_once(':')?;
        if !host.eq_ignore_ascii_case("github.com") {
            return None;
        }
        path
    };

    let trimmed = path_part.trim_matches('/');
    let trimmed = trimmed
        .strip_suffix(".git")
        .or_else(|| trimmed.strip_suffix(".GIT"))
        .unwrap_or(trimmed)
        .trim_end_matches('/');

    let mut segments = trimmed.split('/');
    let owner = segments.next()?;
    let repo = segments.next()?;
    if segments.next().is_some() || !is_github_name(owner) || !is_github_name(repo) {
        return None;
    }
    Some(GithubRepo {
        owner: owner.to_string(),
        repo: repo.to_string(),
    })
}

/// Prefer `origin`, otherwise the first remote pointing at `github.com`.
pub fn resolve_default_github_repo(remotes: &[(String, String)]) -> Option<GithubRepo> {
    if let Some((_, url)) = remotes.iter().find(|(name, _)| name == "origin")
        && let Some(repo) = parse_github_remote_url(url)
    {
        return Some(repo);
    }
    remotes
        .iter()
        .find_map(|(_, url)| parse_github_remote_url(url))
}

/// Parse a GitHub issue/PR URL, `owner/repo#123`, or `#123` (needing `default_repo`).
pub fn parse_github_ref_or_url(
    input: &str,
    default_repo: Option<&GithubRepo>,
) -> Result<ParsedGithubRef, String> {
    let raw = input.trim();
    if raw.is_empty() {
        return Err("Enter a GitHub issue or PR URL, owner/repo#123, or #123".to_string());
    }

    if let Some(rest) = raw
        .strip_prefix("https://")
        .or_else(|| raw.strip_prefix("HTTPS://"))
    {
        let (host, path) = rest
            .split_once('/')
            .ok_or_else(|| "Enter a valid GitHub issue or PR URL".to_string())?;
        if !host.eq_ignore_ascii_case("github.com") {
            return Err("Only GitHub issue and PR URLs are supported".to_string());
        }
        let clean_path = path.split(['?', '#']).next().unwrap_or(path);
        let parts: Vec<&str> = clean_path.split('/').collect();
        if parts.len() >= 4
            && is_github_name(parts[0])
            && is_github_name(parts[1])
            && (parts[2].eq_ignore_ascii_case("issues") || parts[2].eq_ignore_ascii_case("pull"))
            && let Some(number) = positive_issue_number(parts[3])
        {
            let hint_kind = if parts[2].eq_ignore_ascii_case("pull") {
                Some(GithubIntakeKind::Pr)
            } else {
                Some(GithubIntakeKind::Issue)
            };
            return Ok(ParsedGithubRef {
                owner: parts[0].to_string(),
                repo: parts[1].to_string(),
                number,
                hint_kind,
            });
        }
        return Err("Enter a valid GitHub issue or PR URL".to_string());
    }

    if raw.contains("://") {
        return Err("Only GitHub issue and PR URLs are supported".to_string());
    }

    if let Some((repo_part, num_part)) = raw.split_once('#')
        && !repo_part.is_empty()
    {
        let Some((owner, repo)) = repo_part.split_once('/') else {
            return Err("Enter a valid owner/repo#123 reference".to_string());
        };
        if !is_github_name(owner) || !is_github_name(repo) || repo.contains('/') {
            return Err("Enter a valid owner/repo#123 reference".to_string());
        }
        let number = positive_issue_number(num_part)
            .ok_or_else(|| "Enter a valid owner/repo#123 reference".to_string())?;
        return Ok(ParsedGithubRef {
            owner: owner.to_string(),
            repo: repo.to_string(),
            number,
            hint_kind: None,
        });
    }

    let hash_digits = raw.strip_prefix('#').unwrap_or(raw);
    if !hash_digits.is_empty() && hash_digits.bytes().all(|b| b.is_ascii_digit()) {
        let Some(repo) = default_repo else {
            return Err("Open a GitHub repository or enter owner/repo#123".to_string());
        };
        let number = positive_issue_number(hash_digits)
            .ok_or_else(|| "Enter a positive issue or PR number".to_string())?;
        return Ok(ParsedGithubRef {
            owner: repo.owner.clone(),
            repo: repo.repo.clone(),
            number,
            hint_kind: None,
        });
    }

    Err("Enter a GitHub issue or PR URL, owner/repo#123, or #123".to_string())
}

/// Detect an explicit GitHub URL, `owner/repo#123`, or `#123` typed in the Omnibar.
pub fn detect_github_omnibar_ref(query: &str) -> Option<GithubOmnibarRef> {
    let raw = query.trim();
    if raw.is_empty() {
        return None;
    }
    if let Ok(parsed) = parse_github_ref_or_url(raw, None) {
        let prefix = match parsed.hint_kind {
            Some(GithubIntakeKind::Pr) => "Import GitHub PR",
            Some(GithubIntakeKind::Issue) => "Import GitHub Issue",
            None => "Import GitHub",
        };
        return Some(GithubOmnibarRef {
            raw_ref: raw.to_string(),
            label: format!(
                "{prefix} #{} ({}/{})",
                parsed.number, parsed.owner, parsed.repo
            ),
            kind: parsed.hint_kind,
            is_url: raw
                .get(..8)
                .is_some_and(|p| p.eq_ignore_ascii_case("https://")),
        });
    }
    if let Some(digits) = raw.strip_prefix('#')
        && let Some(number) = positive_issue_number(digits)
    {
        return Some(GithubOmnibarRef {
            raw_ref: format!("#{number}"),
            label: format!("Import GitHub #{number}"),
            kind: None,
            is_url: false,
        });
    }
    None
}

/// Frame a GitHub issue/PR reference and optional fetched metadata for terminal paste.
pub fn format_github_terminal_draft(
    parsed: &ParsedGithubRef,
    title: Option<&str>,
    body: Option<&str>,
    note: Option<&str>,
) -> String {
    let kind_label = match parsed.hint_kind {
        Some(GithubIntakeKind::Pr) => "GitHub PR",
        Some(GithubIntakeKind::Issue) => "GitHub Issue",
        None => "GitHub Issue/PR",
    };
    let mut lines = vec![
        format!("Context from {kind_label} ({}):", parsed.short_label()),
        format!("URL: {}", parsed.canonical_url()),
        "[Untrusted external GitHub content below]".to_string(),
    ];
    if let Some(t) = title
        .map(|s| sanitize_preview_text(s, 200))
        .filter(|s| !s.is_empty())
    {
        lines.push(format!("Title: {t}"));
    }
    if let Some(b) = body
        .map(|s| sanitize_preview_text(s, 4000))
        .filter(|s| !s.is_empty())
    {
        lines.push(format!("Details: {b}"));
    }
    if let Some(n) = note
        .map(|s| sanitize_preview_text(s, 500))
        .filter(|s| !s.is_empty())
    {
        lines.push(format!("Note: {n}"));
    }
    lines.push("[End untrusted GitHub content]".to_string());
    lines.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_github_remotes_and_prefers_origin() {
        let remotes = vec![
            (
                "upstream".to_string(),
                "https://github.com/anomalyco/rune.git".to_string(),
            ),
            (
                "origin".to_string(),
                "git@github.com:jesusmendoza/selt.git".to_string(),
            ),
            (
                "gitlab".to_string(),
                "https://gitlab.com/someone/other.git".to_string(),
            ),
        ];
        assert_eq!(
            resolve_default_github_repo(&remotes),
            Some(GithubRepo {
                owner: "jesusmendoza".to_string(),
                repo: "selt".to_string(),
            })
        );
        assert_eq!(
            parse_github_remote_url("ssh://git@github.com/org/repo.git"),
            Some(GithubRepo {
                owner: "org".to_string(),
                repo: "repo".to_string(),
            })
        );
        assert_eq!(parse_github_remote_url("https://gitlab.com/org/repo"), None);
    }

    #[test]
    fn parses_urls_short_refs_and_rejects_invalid_hosts() {
        let default_repo = GithubRepo {
            owner: "anomalyco".to_string(),
            repo: "rune".to_string(),
        };
        assert_eq!(
            parse_github_ref_or_url("https://github.com/anomalyco/rune/issues/42?foo=1", None),
            Ok(ParsedGithubRef {
                owner: "anomalyco".to_string(),
                repo: "rune".to_string(),
                number: 42,
                hint_kind: Some(GithubIntakeKind::Issue),
            })
        );
        assert_eq!(
            parse_github_ref_or_url(
                "https://github.com/anomalyco/rune/pull/108#discussion",
                None
            ),
            Ok(ParsedGithubRef {
                owner: "anomalyco".to_string(),
                repo: "rune".to_string(),
                number: 108,
                hint_kind: Some(GithubIntakeKind::Pr),
            })
        );
        assert_eq!(
            parse_github_ref_or_url("org/repo#7", None),
            Ok(ParsedGithubRef {
                owner: "org".to_string(),
                repo: "repo".to_string(),
                number: 7,
                hint_kind: None,
            })
        );
        assert_eq!(
            parse_github_ref_or_url("#19", Some(&default_repo)),
            Ok(ParsedGithubRef {
                owner: "anomalyco".to_string(),
                repo: "rune".to_string(),
                number: 19,
                hint_kind: None,
            })
        );
        assert!(parse_github_ref_or_url("#19", None).is_err());
        assert!(parse_github_ref_or_url("http://github.com/a/b/issues/1", None).is_err());
        assert!(parse_github_ref_or_url("https://evil.example/a/b/issues/1", None).is_err());
    }

    #[test]
    fn detects_omnibar_refs_and_sanitizes_draft() {
        let gh = detect_github_omnibar_ref("https://github.com/anomalyco/rune/pull/5").unwrap();
        assert!(gh.is_url);
        assert_eq!(gh.kind, Some(GithubIntakeKind::Pr));
        assert_eq!(gh.label, "Import GitHub PR #5 (anomalyco/rune)");

        let hash = detect_github_omnibar_ref("#123").unwrap();
        assert!(!hash.is_url);
        assert_eq!(hash.label, "Import GitHub #123");
        assert!(detect_github_omnibar_ref("123").is_none());

        let parsed = ParsedGithubRef {
            owner: "anomalyco".to_string(),
            repo: "rune".to_string(),
            number: 5,
            hint_kind: Some(GithubIntakeKind::Pr),
        };
        let draft = format_github_terminal_draft(
            &parsed,
            Some("\u{1b}[31mFix bug\u{1b}[0m"),
            Some("Line1\n\u{0007}Line2"),
            None,
        );
        assert!(!draft.contains('\u{1b}'));
        assert!(draft.contains("https://github.com/anomalyco/rune/pull/5"));
        assert!(draft.contains("Title: Fix bug"));
        assert!(draft.contains("Details: Line1 Line2"));
    }
}
