//! Skill discovery, bounded XML skill index, and on-demand path-scoped rule matching.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs::{self, File};
use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock, RwLock};

use globset::{GlobBuilder, GlobMatcher};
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

    // Terminate front-matter ONLY on a full `---` line.
    let mut header_lines: Vec<&str> = Vec::new();
    let mut closed = false;
    for raw_line in rest.split('\n') {
        let line = raw_line.trim_end_matches('\r');
        if line == "---" {
            closed = true;
            break;
        }
        header_lines.push(line);
    }
    if !closed {
        return meta;
    }

    let mut i = 0usize;
    while i < header_lines.len() {
        let raw_line = header_lines[i];
        let trimmed_line = raw_line.trim();
        if trimmed_line.is_empty() || trimmed_line.starts_with('#') {
            i += 1;
            continue;
        }
        let Some((key, val)) = raw_line.split_once(':') else {
            i += 1;
            continue;
        };
        let k = key.trim();
        let v = val.trim();
        match k {
            "name" => {
                meta.name = Some(unquote_yaml_scalar(v));
                i += 1;
            }
            "description" => {
                if matches!(v, ">" | "|-" | ">-" | "|" | ">+" | "|+") {
                    let folded = v.starts_with('>');
                    i += 1;
                    let mut block_lines: Vec<&str> = Vec::new();
                    let mut block_indent: Option<usize> = None;
                    while i < header_lines.len() {
                        let cand = header_lines[i];
                        if cand.trim().is_empty() {
                            block_lines.push("");
                            i += 1;
                            continue;
                        }
                        let indent = cand
                            .bytes()
                            .take_while(|b| *b == b' ' || *b == b'\t')
                            .count();
                        if indent == 0 {
                            break;
                        }
                        let base = *block_indent.get_or_insert(indent);
                        let strip = indent.min(base);
                        block_lines.push(&cand[strip..]);
                        i += 1;
                    }
                    while block_lines.last().is_some_and(|l| l.is_empty()) {
                        block_lines.pop();
                    }
                    let combined = if folded {
                        block_lines
                            .into_iter()
                            .map(str::trim)
                            .filter(|l| !l.is_empty())
                            .collect::<Vec<_>>()
                            .join(" ")
                    } else {
                        block_lines.join("\n")
                    };
                    meta.description = Some(combined);
                } else {
                    meta.description = Some(unquote_yaml_scalar(v));
                    i += 1;
                }
            }
            "disable-model-invocation" | "disable_model_invocation" => {
                meta.disable_model_invocation = matches!(v, "true" | "TRUE" | "True" | "1");
                i += 1;
            }
            "paths" => {
                if v.is_empty() || v.starts_with('#') {
                    // YAML block-list:
                    // paths:
                    //   - "crates/**"
                    i += 1;
                    let mut items = Vec::new();
                    while i < header_lines.len() {
                        let cand = header_lines[i];
                        let ct = cand.trim();
                        if ct.is_empty() || ct.starts_with('#') {
                            i += 1;
                            continue;
                        }
                        if let Some(after_dash) = ct.strip_prefix("- ") {
                            let item = unquote_yaml_scalar(after_dash.trim());
                            if is_valid_path_rule(&item) && items.len() < MAX_PATH_RULES_PER_SKILL {
                                items.push(item);
                            }
                            i += 1;
                        } else {
                            break;
                        }
                    }
                    meta.paths = items;
                } else if let Ok(items) = serde_json::from_str::<Vec<String>>(v) {
                    meta.paths = items
                        .into_iter()
                        .filter(|p| is_valid_path_rule(p))
                        .take(MAX_PATH_RULES_PER_SKILL)
                        .collect();
                    i += 1;
                } else if v.starts_with('[') && v.ends_with(']') {
                    // Tolerate single-quoted or unquoted YAML flow sequences: `['src/**', "lib/**"]`
                    let inner = &v[1..v.len() - 1];
                    meta.paths = inner
                        .split(',')
                        .map(|seg| unquote_yaml_scalar(seg.trim()))
                        .filter(|p| is_valid_path_rule(p))
                        .take(MAX_PATH_RULES_PER_SKILL)
                        .collect();
                    i += 1;
                } else {
                    i += 1;
                }
            }
            _ => {
                i += 1;
            }
        }
    }
    meta
}

fn read_bounded_utf8_file(path: &Path, max_bytes: usize) -> Option<String> {
    let file = File::open(path).ok()?;
    let mut bytes = Vec::new();
    file.take((max_bytes + 1) as u64)
        .read_to_end(&mut bytes)
        .ok()?;
    if bytes.len() > max_bytes {
        return None;
    }
    String::from_utf8(bytes).ok()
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
            let Some(text) = read_bounded_utf8_file(&canon_file, MAX_SKILL_MD_BYTES) else {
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
            let Ok(lmeta) = fs::symlink_metadata(&cand) else {
                continue;
            };
            if !lmeta.file_type().is_symlink() {
                if lmeta.is_dir() {
                    stack.push(cand);
                } else if lmeta.is_file() && name == "SKILL.md" {
                    found.push(cand);
                }
                continue;
            }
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

fn render_skill_xml_tiered(
    skills: &[(&SkillIndexSkill, usize)],
    include_header: bool,
    capped: bool,
    omitted_count: usize,
) -> String {
    let mut lines = Vec::new();
    lines.push("<skill-index>".to_string());
    if include_header {
        lines.push("<!-- Read applicable SKILL.md with read_file on demand -->".to_string());
    }
    let mut by_root: Vec<(&PathBuf, Vec<(&SkillIndexSkill, usize)>)> = Vec::new();
    for &(skill, trig_chars) in skills {
        if let Some((_, list)) = by_root.iter_mut().find(|(r, _)| *r == &skill.root_dir) {
            list.push((skill, trig_chars));
        } else {
            by_root.push((&skill.root_dir, vec![(skill, trig_chars)]));
        }
    }
    for (root, group) in by_root {
        lines.push(format!(
            "<skill-root path=\"{}\">",
            xml_escape_attr(&root.to_string_lossy())
        ));
        for (entry, max_trigger_chars) in group {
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
    if omitted_count > 0 {
        lines.push(format!("<!-- {omitted_count} skills omitted -->"));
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
    format_skill_index_prioritized(skills, &[], cap_bytes, scan_capped)
}

/// Format discovered skills into `<skill-index>` XML within `cap_bytes`, budgeting skills
/// under `priority_roots` (project-local `<cwd>/.agents/skills`) first with full triggers,
/// then fitting remaining skills in the remaining budget, and falling back to greedy partial
/// inclusion with `<!-- N skills omitted -->` rather than collapsing to `<skill-index/>`.
pub fn format_skill_index_prioritized(
    skills: &[SkillIndexSkill],
    priority_roots: &[PathBuf],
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

    // Fast path: all skills fit with full default trigger length.
    let all_full: Vec<(&SkillIndexSkill, usize)> = skills
        .iter()
        .map(|s| (s, DEFAULT_SKILL_TRIGGER_CHARS))
        .collect();
    let full_xml = render_skill_xml_tiered(&all_full, true, scan_capped, 0);
    if full_xml.len() <= cap_bytes {
        return SkillIndexOutput {
            text: full_xml,
            omitted: 0,
        };
    }

    let is_priority = |s: &SkillIndexSkill| priority_roots.iter().any(|r| r == &s.root_dir);
    let priority_skills: Vec<&SkillIndexSkill> = skills.iter().filter(|s| is_priority(s)).collect();
    let secondary_skills: Vec<&SkillIndexSkill> =
        skills.iter().filter(|s| !is_priority(s)).collect();

    // When priority (project-local) roots exist alongside secondary (user) roots,
    // protect project-local triggers first before shrinking or omitting user skills.
    if !priority_skills.is_empty() && !secondary_skills.is_empty() {
        let mut prio_trig = DEFAULT_SKILL_TRIGGER_CHARS;
        let prio_only_full: Vec<(&SkillIndexSkill, usize)> =
            priority_skills.iter().map(|&s| (s, prio_trig)).collect();
        if render_skill_xml_tiered(&prio_only_full, true, scan_capped, secondary_skills.len()).len()
            <= cap_bytes
        {
            // Project-local skills fit with full triggers; binary search trigger length for secondary skills.
            let mut low = 0usize;
            let mut high = DEFAULT_SKILL_TRIGGER_CHARS;
            let mut best_all: Option<String> = None;
            while low <= high {
                let mid = (low + high) / 2;
                let items: Vec<(&SkillIndexSkill, usize)> = skills
                    .iter()
                    .map(|s| (s, if is_priority(s) { prio_trig } else { mid }))
                    .collect();
                let cand = render_skill_xml_tiered(&items, true, scan_capped, 0);
                if cand.len() <= cap_bytes {
                    best_all = Some(cand);
                    low = mid + 1;
                } else {
                    if mid == 0 {
                        break;
                    }
                    high = mid - 1;
                }
            }
            if let Some(text) = best_all {
                return SkillIndexOutput { text, omitted: 0 };
            }

            // Try without header before omitting any secondary skills.
            let no_hdr_items: Vec<(&SkillIndexSkill, usize)> = skills
                .iter()
                .map(|s| (s, if is_priority(s) { prio_trig } else { 0 }))
                .collect();
            let no_hdr = render_skill_xml_tiered(&no_hdr_items, false, scan_capped, 0);
            if no_hdr.len() <= cap_bytes {
                return SkillIndexOutput {
                    text: no_hdr,
                    omitted: 0,
                };
            }

            // Greedily include as many secondary skills (names only) as fit after all priority skills.
            let mut chosen: Vec<(&SkillIndexSkill, usize)> =
                priority_skills.iter().map(|&s| (s, prio_trig)).collect();
            let mut best_partial =
                render_skill_xml_tiered(&chosen, true, scan_capped, secondary_skills.len());
            let mut omitted = secondary_skills.len();
            for &sec in &secondary_skills {
                chosen.push((sec, 0));
                let next_omitted = omitted.saturating_sub(1);
                let cand = render_skill_xml_tiered(&chosen, true, scan_capped, next_omitted);
                if cand.len() <= cap_bytes {
                    best_partial = cand;
                    omitted = next_omitted;
                } else {
                    chosen.pop();
                    break;
                }
            }
            return SkillIndexOutput {
                text: best_partial,
                omitted,
            };
        } else {
            // Even priority skills alone exceed cap_bytes at full trigger length; fall through
            // ordering priority skills ahead of secondary skills in greedy/binary search below.
            prio_trig = 0;
            let _ = prio_trig;
        }
    }

    // Order priority skills first so greedy truncation always keeps project-local skills first.
    let ordered: Vec<&SkillIndexSkill> = if priority_skills.is_empty() {
        skills.iter().collect()
    } else {
        priority_skills
            .into_iter()
            .chain(secondary_skills)
            .collect()
    };

    // Binary search largest uniform trigger hint length that keeps complete XML within `cap_bytes`.
    let mut low = 0usize;
    let mut high = DEFAULT_SKILL_TRIGGER_CHARS;
    let mut best: Option<String> = None;
    while low <= high {
        let mid = (low + high) / 2;
        let items: Vec<(&SkillIndexSkill, usize)> = ordered.iter().map(|&s| (s, mid)).collect();
        let cand = render_skill_xml_tiered(&items, true, scan_capped, 0);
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

    let names_only: Vec<(&SkillIndexSkill, usize)> = ordered.iter().map(|&s| (s, 0)).collect();
    let compact_no_header = render_skill_xml_tiered(&names_only, false, scan_capped, 0);
    if compact_no_header.len() <= cap_bytes {
        return SkillIndexOutput {
            text: compact_no_header,
            omitted: 0,
        };
    }

    // Greedily include entries up to `cap_bytes` with `<!-- N skills omitted -->` instead of
    // collapsing everything to `<skill-index/>`.
    let mut chosen: Vec<(&SkillIndexSkill, usize)> = Vec::new();
    let mut best_greedy: Option<(String, usize)> = None;
    for (idx, &skill) in ordered.iter().enumerate() {
        chosen.push((skill, 0));
        let omitted = ordered.len().saturating_sub(idx + 1);
        let cand = render_skill_xml_tiered(&chosen, false, scan_capped, omitted);
        if cand.len() <= cap_bytes {
            best_greedy = Some((cand, omitted));
        } else {
            chosen.pop();
            break;
        }
    }
    if let Some((text, omitted)) = best_greedy {
        return SkillIndexOutput { text, omitted };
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

pub(crate) use selt_shared::FileStamp;

pub(crate) fn file_freshness_stamp(path: &Path) -> Option<FileStamp> {
    FileStamp::for_file(path)
}

struct CachedRuleBody {
    stamp: FileStamp,
    body: Arc<str>,
}

#[derive(Default)]
struct PathRuleCache {
    globs: HashMap<String, Option<GlobMatcher>>,
    bodies: HashMap<PathBuf, CachedRuleBody>,
}

const MAX_CACHED_GLOBS: usize = 1_024;
const MAX_CACHED_RULE_BODIES: usize = 256;

fn path_rule_cache() -> &'static RwLock<PathRuleCache> {
    static CACHE: OnceLock<RwLock<PathRuleCache>> = OnceLock::new();
    CACHE.get_or_init(|| RwLock::new(PathRuleCache::default()))
}

fn compile_and_match_missing_globs(missing: &[&str], rel_str: &str) -> bool {
    let mut compiled_entries: Vec<(String, Option<GlobMatcher>)> =
        Vec::with_capacity(missing.len());
    let mut any_match = false;
    for &pat in missing {
        let compiled = GlobBuilder::new(pat)
            .literal_separator(true)
            .build()
            .ok()
            .map(|g| g.compile_matcher());
        if compiled.as_ref().is_some_and(|m| m.is_match(rel_str)) {
            any_match = true;
        }
        compiled_entries.push((pat.to_string(), compiled));
    }
    let mut guard = match path_rule_cache().write() {
        Ok(g) => g,
        Err(poisoned) => poisoned.into_inner(),
    };
    if guard.globs.len() + compiled_entries.len() > MAX_CACHED_GLOBS {
        guard.globs.clear();
    }
    for (pat, compiled) in compiled_entries {
        guard.globs.insert(pat, compiled);
    }
    any_match
}

pub(crate) fn match_path_rule_skills_canonical<'a>(
    skills: &'a [SkillIndexSkill],
    canon_root: &Path,
    canon_file: &Path,
) -> Vec<&'a SkillIndexSkill> {
    if skills.is_empty() || !is_under_root(canon_file, canon_root) {
        return Vec::new();
    }
    let Ok(rel) = canon_file.strip_prefix(canon_root) else {
        return Vec::new();
    };
    let rel_cow = rel.to_string_lossy();
    let rel_str: std::borrow::Cow<'_, str> = if rel_cow.as_bytes().contains(&b'\\') {
        std::borrow::Cow::Owned(rel_cow.replace('\\', "/"))
    } else {
        rel_cow
    };

    // Fast path: match all cached globs under a single shared read lock.
    let mut matched: Vec<(usize, &'a SkillIndexSkill)> = Vec::new();
    let mut uncached_skills: Vec<(usize, &'a SkillIndexSkill, Vec<&str>)> = Vec::new();
    {
        let guard = match path_rule_cache().read() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        };
        for (idx, skill) in skills.iter().enumerate() {
            if skill.paths.is_empty() {
                continue;
            }
            let mut hit = false;
            let mut missing = Vec::new();
            for pat in &skill.paths {
                if !is_valid_path_rule(pat) {
                    continue;
                }
                if let Some(entry) = guard.globs.get(pat.as_str()) {
                    if entry.as_ref().is_some_and(|m| m.is_match(rel_str.as_ref())) {
                        hit = true;
                        break;
                    }
                } else {
                    missing.push(pat.as_str());
                }
            }
            if hit {
                matched.push((idx, skill));
            } else if !missing.is_empty() {
                uncached_skills.push((idx, skill, missing));
            }
        }
    }

    if !uncached_skills.is_empty() {
        for (idx, skill, missing) in uncached_skills {
            if compile_and_match_missing_globs(&missing, rel_str.as_ref()) {
                matched.push((idx, skill));
            }
        }
        // Preserve deterministic `skills` declaration order when uncached globs were appended.
        if matched.len() > 1 {
            matched.sort_unstable_by_key(|&(idx, _)| idx);
        }
    }
    matched.into_iter().map(|(_, s)| s).collect()
}

pub(crate) fn read_rule_body_arc(path: &Path) -> Option<(FileStamp, Arc<str>)> {
    let stamp = file_freshness_stamp(path)?;
    if stamp.len as usize > MAX_SKILL_MD_BYTES {
        return None;
    }
    if !stamp.is_coarse_recent(selt_shared::now_secs()) {
        let guard = match path_rule_cache().read() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        };
        if let Some(cached) = guard.bodies.get(path)
            && cached.stamp == stamp
        {
            return Some((stamp, Arc::clone(&cached.body)));
        }
    }
    let body: Arc<str> = Arc::from(read_bounded_utf8_file(path, MAX_SKILL_MD_BYTES)?);
    if let Ok(mut guard) = path_rule_cache().write() {
        if guard.bodies.len() >= MAX_CACHED_RULE_BODIES {
            guard.bodies.clear();
        }
        guard.bodies.insert(
            path.to_path_buf(),
            CachedRuleBody {
                stamp,
                body: Arc::clone(&body),
            },
        );
    }
    Some((stamp, body))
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
    let matched = match_path_rule_skills_canonical(skills, &canon_root, &canon_file);

    let mut used_bytes = 0usize;
    for skill in matched {
        let Some((_stamp, body)) = read_rule_body_arc(&skill.abs_path) else {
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
            content: body.to_string(),
        });
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn front_matter_supports_yaml_block_lists_multiline_desc_and_exact_fence() {
        let doc = "---\nname: rust-rules\ndescription: >-\n  Enforce safe Rust patterns\n  --- not a fence line\n  across crates.\npaths:\n  - \"crates/**/*.rs\"\n  - 'apps/**/*.rs'\n---\n# Body\n";
        let fm = parse_skill_front_matter(doc);
        assert_eq!(fm.name.as_deref(), Some("rust-rules"));
        assert_eq!(
            fm.description.as_deref(),
            Some("Enforce safe Rust patterns --- not a fence line across crates.")
        );
        assert_eq!(fm.paths, vec!["crates/**/*.rs", "apps/**/*.rs"]);

        let literal = "---\nname: lit\ndescription: |\n  line one\n  line two\npaths: [\"src/**\"]\n---\nbody\n";
        let fm2 = parse_skill_front_matter(literal);
        assert_eq!(fm2.description.as_deref(), Some("line one\nline two"));
        assert_eq!(fm2.paths, vec!["src/**"]);
    }

    #[test]
    fn format_skill_index_prioritizes_project_skills_and_greedily_packs_without_cliff() {
        let proj_root = PathBuf::from("/proj/.agents/skills");
        let user_root = PathBuf::from("/home/.agents/skills");
        let mut skills = vec![SkillIndexSkill {
            name: "project-critical".into(),
            description: "Critical project governance trigger text".into(),
            abs_path: proj_root.join("project-critical/SKILL.md"),
            root_dir: proj_root.clone(),
            rel_path: "project-critical/SKILL.md".into(),
            paths: Vec::new(),
        }];
        for i in 0..30 {
            skills.push(SkillIndexSkill {
                name: format!("user-skill-{i:02}"),
                description: format!(
                    "User global skill description number {i:02} with extra words"
                ),
                abs_path: user_root.join(format!("user-skill-{i:02}/SKILL.md")),
                root_dir: user_root.clone(),
                rel_path: format!("user-skill-{i:02}/SKILL.md"),
                paths: Vec::new(),
            });
        }

        // Tight budget that fits project skill + some user skills, but not all 31 names.
        let out = format_skill_index_prioritized(&skills, &[proj_root], 480, false);
        assert!(out.text.len() <= 480, "len={} > 480", out.text.len());
        assert!(out.text.contains("project-critical"));
        assert!(
            out.text
                .contains("Critical project governance trigger text")
        );
        assert!(out.omitted > 0 && out.omitted < 30);
        assert!(
            out.text
                .contains(&format!("<!-- {} skills omitted -->", out.omitted))
        );
        assert_ne!(out.text, "<skill-index/>");
    }
}
