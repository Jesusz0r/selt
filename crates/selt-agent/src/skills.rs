//! Skill discovery, bounded XML skill index, and on-demand path-scoped rule matching.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

use globset::GlobBuilder;
use serde::{Deserialize, Serialize};

pub const SKILL_XML_CAP: usize = 8_192;
pub const DEFAULT_SKILL_TRIGGER_CHARS: usize = 120;
pub const MAX_PATH_RULES_PER_SKILL: usize = 16;
pub const MAX_PATH_RULE_LEN: usize = 256;
pub const ATTACHED_RULES_CAP_BYTES: usize = 8 * 1024;
pub const MAX_SKILL_FILES_SCANNED: usize = 512;
const MAX_SKILL_MD_BYTES: usize = 128 * 1024;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SkillIndexSkill {
    pub name: String,
    pub description: String,
    pub abs_path: PathBuf,
    pub root_dir: PathBuf,
    pub rel_path: String,
    pub paths: Vec<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SkillScanResult {
    pub skills: Vec<SkillIndexSkill>,
    pub scan_capped: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SkillIndexOutput {
    pub text: String,
    pub omitted: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MatchedRule {
    pub name: String,
    pub abs_path: PathBuf,
    pub content: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AttachedRules {
    pub rules: Vec<MatchedRule>,
    pub truncated: bool,
    pub omitted_paths: Vec<PathBuf>,
}

/// True when `candidate` is `root` or strictly inside `root` without escaping.
pub fn is_under_root(candidate: &Path, root: &Path) -> bool {
    candidate == root || candidate.starts_with(root)
}

/// Validate one path-scoped glob rule (`*`, `**`, `?` only; no `..`, absolute paths, braces, or classes).
pub fn is_valid_path_rule(raw: &str) -> bool {
    if raw.is_empty() || raw.len() > MAX_PATH_RULE_LEN || raw.starts_with('/') {
        return false;
    }
    if raw.contains('\\') || raw.contains('\0') {
        return false;
    }
    if raw.contains('{') || raw.contains('}') || raw.contains('[') || raw.contains(']') {
        return false;
    }
    for seg in raw.split('/') {
        if seg == ".." {
            return false;
        }
    }
    true
}

#[derive(Default)]
struct FrontMatterMeta {
    name: Option<String>,
    description: Option<String>,
    paths: Vec<String>,
    disable_model_invocation: bool,
}

fn parse_skill_front_matter(text: &str) -> FrontMatterMeta {
    let mut meta = FrontMatterMeta::default();
    let trimmed = text.trim_start_matches('\u{feff}');
    let Some(rest) = trimmed
        .strip_prefix("---\n")
        .or_else(|| trimmed.strip_prefix("---\r\n"))
    else {
        return meta;
    };
    let Some(end) = rest
        .find("\n---\n")
        .or_else(|| rest.find("\r\n---\r\n"))
        .or_else(|| rest.find("\n---"))
    else {
        return meta;
    };
    let header = &rest[..end];
    for raw_line in header.lines() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let Some((key, val)) = line.split_once(':') else {
            continue;
        };
        let k = key.trim();
        let v = val.trim();
        match k {
            "name" => meta.name = Some(unquote_yaml_scalar(v)),
            "description" => meta.description = Some(unquote_yaml_scalar(v)),
            "disable-model-invocation" | "disable_model_invocation" => {
                meta.disable_model_invocation = matches!(v, "true" | "TRUE" | "True" | "1");
            }
            "paths" => {
                if let Ok(items) = serde_json::from_str::<Vec<String>>(v) {
                    meta.paths = items
                        .into_iter()
                        .filter(|p| is_valid_path_rule(p))
                        .take(MAX_PATH_RULES_PER_SKILL)
                        .collect();
                }
            }
            _ => {}
        }
    }
    meta
}

fn unquote_yaml_scalar(raw: &str) -> String {
    if raw.len() >= 2
        && ((raw.starts_with('"') && raw.ends_with('"'))
            || (raw.starts_with('\'') && raw.ends_with('\'')))
    {
        return raw[1..raw.len() - 1].to_string();
    }
    raw.to_string()
}

/// Scan `skill_dirs` in priority order (later directories override earlier ones by name).
/// Walks nested subdirectories, skipping `node_modules` and symlinks escaping `canon_root`.
pub fn scan_skills(skill_dirs: &[PathBuf]) -> SkillScanResult {
    let mut by_name: BTreeMap<String, SkillIndexSkill> = BTreeMap::new();
    let mut scan_capped = false;

    for root in skill_dirs {
        let Ok(canon_root) = fs::canonicalize(root) else {
            continue;
        };
        let (found_files, capped) = walk_skill_files(&canon_root);
        if capped {
            scan_capped = true;
        }
        for canon_file in found_files {
            let Ok(meta_fs) = fs::metadata(&canon_file) else {
                continue;
            };
            if !meta_fs.is_file() || meta_fs.len() as usize > MAX_SKILL_MD_BYTES {
                continue;
            }
            let Ok(text) = fs::read_to_string(&canon_file) else {
                continue;
            };
            let fm = parse_skill_front_matter(&text);
            if fm.disable_model_invocation {
                continue;
            }
            let dir_fallback = canon_file
                .parent()
                .and_then(|p| p.file_name())
                .map(|n| n.to_string_lossy().to_string())
                .unwrap_or_default();
            let skill_name = fm
                .name
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .unwrap_or(dir_fallback);
            if skill_name.is_empty() {
                continue;
            }
            let description = fm.description.unwrap_or_default().trim().to_string();
            let rel_path = canon_file
                .strip_prefix(&canon_root)
                .map(|p| p.to_string_lossy().replace('\\', "/"))
                .unwrap_or_else(|_| format!("{skill_name}/SKILL.md"));
            by_name.insert(
                skill_name.clone(),
                SkillIndexSkill {
                    name: skill_name,
                    description,
                    abs_path: canon_file,
                    root_dir: canon_root.clone(),
                    rel_path,
                    paths: fm.paths,
                },
            );
        }
    }

    let mut skills: Vec<SkillIndexSkill> = by_name.into_values().collect();
    skills.sort_by(|a, b| {
        a.name.as_bytes().cmp(b.name.as_bytes()).then_with(|| {
            a.abs_path
                .to_string_lossy()
                .as_bytes()
                .cmp(b.abs_path.to_string_lossy().as_bytes())
        })
    });

    SkillScanResult {
        skills,
        scan_capped,
    }
}

fn walk_skill_files(canon_root: &Path) -> (Vec<PathBuf>, bool) {
    let mut found = Vec::new();
    let mut visited: BTreeSet<PathBuf> = BTreeSet::new();
    let mut stack = vec![canon_root.to_path_buf()];
    let mut visits = 0usize;
    let mut capped = false;

    while let Some(dir) = stack.pop() {
        let Ok(canon_dir) = fs::canonicalize(&dir) else {
            continue;
        };
        if !is_under_root(&canon_dir, canon_root) || !visited.insert(canon_dir.clone()) {
            continue;
        }
        let Ok(entries) = fs::read_dir(&canon_dir) else {
            continue;
        };
        let mut names: Vec<String> = entries
            .filter_map(Result::ok)
            .map(|e| e.file_name().to_string_lossy().to_string())
            .filter(|name| {
                name != "." && name != ".." && name != "node_modules" && !name.starts_with('.')
            })
            .collect();
        names.sort_by(|a, b| a.as_bytes().cmp(b.as_bytes()));

        for name in names {
            visits += 1;
            if visits > MAX_SKILL_FILES_SCANNED {
                capped = true;
                break;
            }
            let cand = canon_dir.join(&name);
            let Ok(canon_cand) = fs::canonicalize(&cand) else {
                continue;
            };
            if !is_under_root(&canon_cand, canon_root) {
                continue;
            }
            if canon_cand.is_dir() {
                stack.push(canon_cand);
            } else if canon_cand.is_file() && name == "SKILL.md" {
                found.push(canon_cand);
            }
        }
        if capped {
            break;
        }
    }

    found.sort_by(|a, b| {
        a.to_string_lossy()
            .as_bytes()
            .cmp(b.to_string_lossy().as_bytes())
    });
    (found, capped)
}

fn line_safe(raw: &str) -> String {
    raw.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn compact_trigger(desc: &str, max_chars: usize) -> String {
    if max_chars == 0 {
        return String::new();
    }
    let clean = line_safe(desc);
    let mut out = String::new();
    for (idx, ch) in clean.chars().enumerate() {
        if idx >= max_chars {
            out.push_str("...");
            break;
        }
        out.push(ch);
    }
    out
}

fn xml_escape_attr(raw: &str) -> String {
    raw.replace('&', "&amp;")
        .replace('"', "&quot;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

fn render_skill_xml(
    skills: &[SkillIndexSkill],
    max_trigger_chars: usize,
    include_header: bool,
    capped: bool,
) -> String {
    let mut lines = Vec::new();
    lines.push("<skill-index>".to_string());
    if include_header {
        lines.push("<!-- Read applicable SKILL.md with read_file on demand -->".to_string());
    }
    let mut by_root: Vec<(&PathBuf, Vec<&SkillIndexSkill>)> = Vec::new();
    for skill in skills {
        if let Some((_, list)) = by_root.iter_mut().find(|(r, _)| *r == &skill.root_dir) {
            list.push(skill);
        } else {
            by_root.push((&skill.root_dir, vec![skill]));
        }
    }
    for (root, group) in by_root {
        lines.push(format!(
            "<skill-root path=\"{}\">",
            xml_escape_attr(&root.to_string_lossy())
        ));
        for entry in group {
            let mut fields = vec![line_safe(&entry.name)];
            if entry.rel_path != format!("{}/SKILL.md", entry.name) {
                fields.push(line_safe(&entry.rel_path));
            }
            let trigger = compact_trigger(&entry.description, max_trigger_chars);
            if !trigger.is_empty() {
                fields.push(trigger);
            }
            lines.push(fields.join("\t"));
        }
        lines.push("</skill-root>".to_string());
    }
    if capped {
        lines.push("<!-- skill scan capped -->".to_string());
    }
    lines.push("</skill-index>".to_string());
    lines.join("\n")
}

/// Format discovered skills into deterministic `<skill-index>` XML within `cap_bytes`.
pub fn format_skill_index(
    skills: &[SkillIndexSkill],
    cap_bytes: usize,
    scan_capped: bool,
) -> SkillIndexOutput {
    if cap_bytes == 0 {
        return SkillIndexOutput {
            text: String::new(),
            omitted: skills.len(),
        };
    }
    if skills.is_empty() && !scan_capped {
        return SkillIndexOutput {
            text: String::new(),
            omitted: 0,
        };
    }

    // Binary search largest trigger hint length that keeps complete XML within `cap_bytes`.
    let mut low = 0usize;
    let mut high = DEFAULT_SKILL_TRIGGER_CHARS;
    let mut best: Option<String> = None;
    while low <= high {
        let mid = (low + high) / 2;
        let cand = render_skill_xml(skills, mid, true, scan_capped);
        if cand.len() <= cap_bytes {
            best = Some(cand);
            low = mid + 1;
        } else {
            if mid == 0 {
                break;
            }
            high = mid - 1;
        }
    }
    if let Some(text) = best {
        return SkillIndexOutput { text, omitted: 0 };
    }

    let compact_no_header = render_skill_xml(skills, 0, false, scan_capped);
    if compact_no_header.len() <= cap_bytes {
        return SkillIndexOutput {
            text: compact_no_header,
            omitted: 0,
        };
    }

    let minimal = "<skill-index/>";
    if minimal.len() <= cap_bytes {
        SkillIndexOutput {
            text: minimal.to_string(),
            omitted: skills.len(),
        }
    } else {
        SkillIndexOutput {
            text: String::new(),
            omitted: skills.len(),
        }
    }
}

/// Match `canonical_file` against indexed skills' `paths` front-matter globs,
/// reading matching rule bodies up to `ATTACHED_RULES_CAP_BYTES`.
pub fn match_path_rules(
    skills: &[SkillIndexSkill],
    project_root: &Path,
    canonical_file: &Path,
) -> AttachedRules {
    let mut out = AttachedRules::default();
    let Ok(canon_root) = fs::canonicalize(project_root) else {
        return out;
    };
    let Ok(canon_file) = fs::canonicalize(canonical_file) else {
        return out;
    };
    if !is_under_root(&canon_file, &canon_root) {
        return out;
    }
    let Ok(rel) = canon_file.strip_prefix(&canon_root) else {
        return out;
    };
    let rel_str = rel.to_string_lossy().replace('\\', "/");

    let mut used_bytes = 0usize;
    for skill in skills {
        if skill.paths.is_empty() {
            continue;
        }
        let matched = skill.paths.iter().any(|pattern| {
            if !is_valid_path_rule(pattern) {
                return false;
            }
            GlobBuilder::new(pattern)
                .literal_separator(true)
                .build()
                .map(|g| g.compile_matcher().is_match(&rel_str))
                .unwrap_or(false)
        });
        if !matched {
            continue;
        }
        let Ok(body) = fs::read_to_string(&skill.abs_path) else {
            continue;
        };
        if used_bytes + body.len() > ATTACHED_RULES_CAP_BYTES {
            out.truncated = true;
            out.omitted_paths.push(skill.abs_path.clone());
            continue;
        }
        used_bytes += body.len();
        out.rules.push(MatchedRule {
            name: skill.name.clone(),
            abs_path: skill.abs_path.clone(),
            content: body,
        });
    }
    out
}
