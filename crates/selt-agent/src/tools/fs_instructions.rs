//! Lazy per-session attachment of hierarchical `<directory_instructions>` (`AGENTS.md`)
//! and path-scoped `<path_rule>` skill bodies onto tool outputs and `@path` prompt expansions.
//!
//! Both share a single `(session_id, canonical_project_root)` freshness-stamped deduplication map
//! so Zone 1 stays frozen for prompt caching while compaction/prune/clear reset both together.

use std::collections::{HashMap, HashSet};
use std::ffi::OsStr;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

use crate::front_matter::{
    NESTED_AGENTS_CALL_CAP_BYTES, NESTED_AGENTS_FILE_CAP_BYTES, discover_nested_agents_files,
    read_bounded_instruction,
};
use crate::skills::{
    ATTACHED_RULES_CAP_BYTES, FileStamp, file_freshness_stamp, is_under_root, match_path_rules,
};
use crate::tools::ToolContext;
use crate::tools::fs_tools::xml_escape;

type InjectedRulesKey = (Option<String>, PathBuf);
type InjectedRulesMap = HashMap<InjectedRulesKey, HashMap<PathBuf, Option<FileStamp>>>;

const MAX_TRACKED_RULE_SESSIONS: usize = 64;

fn injected_path_rules() -> &'static Mutex<InjectedRulesMap> {
    static MAP: OnceLock<Mutex<InjectedRulesMap>> = OnceLock::new();
    MAP.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Clear tracked per-session/per-root injected `<path_rule>` and `<directory_instructions>`
/// records (e.g. on `/clear`, compaction, prune, or overflow recovery).
pub fn clear_injected_path_rules(session_id: Option<&str>, project_root: Option<&Path>) {
    let Ok(mut guard) = injected_path_rules().lock() else {
        return;
    };
    match (session_id, project_root) {
        (None, None) => guard.clear(),
        (sid, root) => {
            let canon_root = root.map(|r| fs::canonicalize(r).unwrap_or_else(|_| r.to_path_buf()));
            guard.retain(|(k_sid, k_root), _| {
                let sid_matches = sid.is_none_or(|s| k_sid.as_deref() == Some(s));
                let root_matches = canon_root.as_ref().is_none_or(|r| k_root == r);
                !(sid_matches && root_matches)
            });
        }
    }
}

/// Record a directly read nested `AGENTS.md` as already seen in this session so subsequent reads
/// inside its subtree do not re-inject it until it changes or context is cleared.
pub(super) fn mark_instruction_file_seen(session_id: Option<&str>, root: &Path, canon_file: &Path) {
    if canon_file.file_name() != Some(OsStr::new("AGENTS.md")) {
        return;
    }
    let canon_root = fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
    if !is_under_root(canon_file, &canon_root) {
        return;
    }
    if fs::canonicalize(canon_root.join("AGENTS.md"))
        .ok()
        .as_deref()
        == Some(canon_file)
    {
        return;
    }
    let dedup_key = (session_id.map(str::to_string), canon_root);
    let stamp = file_freshness_stamp(canon_file);
    let Ok(mut guard) = injected_path_rules().lock() else {
        return;
    };
    if guard.len() >= MAX_TRACKED_RULE_SESSIONS && !guard.contains_key(&dedup_key) {
        guard.clear();
    }
    guard
        .entry(dedup_key)
        .or_default()
        .insert(canon_file.to_path_buf(), stamp);
}

/// Attach unseen or updated nested `AGENTS.md` files along the ancestor chains of `canon_files`,
/// ordered top-down from shallowest directory to deepest.
pub(super) fn attach_nested_agents_for_files(
    session_id: Option<&str>,
    root: &Path,
    canon_files: &[&Path],
    output: &mut String,
) {
    if canon_files.is_empty() {
        return;
    }
    let canon_root = fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
    let mut seen_candidates: HashSet<PathBuf> = HashSet::new();
    let mut candidates: Vec<PathBuf> = Vec::new();
    for &canon in canon_files {
        for nested in discover_nested_agents_files(&canon_root, canon) {
            if seen_candidates.insert(nested.clone()) {
                candidates.push(nested);
            }
        }
    }
    if candidates.is_empty() {
        return;
    }

    let dedup_key = (session_id.map(str::to_string), canon_root.clone());
    let mut used_bytes = 0usize;
    let mut truncated = false;
    let mut omitted_paths: Vec<String> = Vec::new();

    let Ok(mut guard) = injected_path_rules().lock() else {
        return;
    };
    if guard.len() >= MAX_TRACKED_RULE_SESSIONS && !guard.contains_key(&dedup_key) {
        guard.clear();
    }
    let entry = guard.entry(dedup_key).or_default();

    for canon_agents in candidates {
        let stamp = file_freshness_stamp(&canon_agents);
        if entry.get(&canon_agents).copied() == Some(stamp) {
            continue;
        }
        let Some((text, _load)) =
            read_bounded_instruction(&canon_agents, NESTED_AGENTS_FILE_CAP_BYTES)
        else {
            continue;
        };
        let trimmed = text.trim();
        if trimmed.is_empty() {
            entry.insert(canon_agents, stamp);
            continue;
        }
        let rel_display = canon_agents
            .strip_prefix(&canon_root)
            .map(|r| r.to_string_lossy().replace('\\', "/"))
            .unwrap_or_else(|_| canon_agents.display().to_string());
        if used_bytes + trimmed.len() > NESTED_AGENTS_CALL_CAP_BYTES {
            truncated = true;
            if !omitted_paths.contains(&rel_display) {
                omitted_paths.push(rel_display);
            }
            continue;
        }
        used_bytes += trimmed.len();
        output.push_str(&format!(
            "\n\n<directory_instructions path=\"{}\">\n{}\n</directory_instructions>",
            xml_escape(&rel_display),
            trimmed
        ));
        entry.insert(canon_agents, stamp);
    }
    drop(guard);

    if truncated && !omitted_paths.is_empty() {
        output.push_str(&format!(
            "\n[directory instructions truncated at {} KiB — read_file: {}]",
            NESTED_AGENTS_CALL_CAP_BYTES / 1024,
            omitted_paths.join(", ")
        ));
    }
}

pub(super) fn attach_rule_bodies(
    ctx: &ToolContext,
    root: &Path,
    canon: &Path,
    output: &mut String,
) {
    attach_rule_bodies_for_files(ctx, root, &[canon], output);
}

pub(super) fn attach_rule_bodies_for_files(
    ctx: &ToolContext,
    root: &Path,
    canon_files: &[&Path],
    output: &mut String,
) {
    if canon_files.is_empty() {
        return;
    }
    attach_nested_agents_for_files(ctx.current_session_id.as_deref(), root, canon_files, output);
    if ctx.skills.is_empty() {
        return;
    }
    let canon_root = fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
    let dedup_key = (ctx.current_session_id.clone(), canon_root);

    let mut seen_in_call: HashSet<PathBuf> = HashSet::new();
    let mut used_bytes = 0usize;
    let mut truncated = false;
    let mut omitted_paths: Vec<PathBuf> = Vec::new();
    let mut matched_batches = Vec::with_capacity(canon_files.len());
    for &canon in canon_files {
        matched_batches.push(match_path_rules(&ctx.skills, root, canon));
    }

    let Ok(mut guard) = injected_path_rules().lock() else {
        return;
    };
    if guard.len() >= MAX_TRACKED_RULE_SESSIONS && !guard.contains_key(&dedup_key) {
        guard.clear();
    }
    let entry = guard.entry(dedup_key).or_default();

    for matched in matched_batches {
        for rule in matched.rules {
            if !seen_in_call.insert(rule.abs_path.clone()) {
                continue;
            }
            let stamp = file_freshness_stamp(&rule.abs_path);
            if entry.get(&rule.abs_path).copied() == Some(stamp) {
                continue;
            }
            if used_bytes + rule.content.len() > ATTACHED_RULES_CAP_BYTES {
                truncated = true;
                if !omitted_paths.contains(&rule.abs_path) {
                    omitted_paths.push(rule.abs_path);
                }
                continue;
            }
            used_bytes += rule.content.len();
            output.push_str(&format!(
                "\n\n<path_rule name=\"{}\" path=\"{}\">\n{}\n</path_rule>",
                rule.name,
                rule.abs_path.display(),
                rule.content.trim()
            ));
            entry.insert(rule.abs_path, stamp);
        }
        if matched.truncated {
            for p in matched.omitted_paths {
                let stamp = file_freshness_stamp(&p);
                if entry.get(&p).copied() == Some(stamp) {
                    continue;
                }
                truncated = true;
                if !omitted_paths.contains(&p) {
                    omitted_paths.push(p);
                }
            }
        }
    }
    drop(guard);

    if truncated && !omitted_paths.is_empty() {
        let paths: Vec<String> = omitted_paths
            .iter()
            .map(|p| p.display().to_string())
            .collect();
        output.push_str(&format!(
            "\n[path rules truncated at 8 KiB — read_file: {}]",
            paths.join(", ")
        ));
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;
    use std::sync::Arc;
    use std::sync::atomic::AtomicBool;
    use std::time::{SystemTime, UNIX_EPOCH};

    use selt_shared::permissions::AgentPermissionMode;
    use serde_json::json;

    use super::*;
    use crate::front_matter::{FrontMatterOpts, build_frozen_system};
    use crate::tools::ToolExecResult;
    use crate::tools::fs_tools::{
        expand_file_tags_for_session, run_edit, run_read_file, run_write_file,
    };

    fn test_ctx(cwd: &Path, session_id: &str) -> ToolContext {
        ToolContext {
            cwd: cwd.to_path_buf(),
            allow_paths: BTreeSet::new(),
            protected_paths: BTreeSet::new(),
            skills: Vec::new(),
            permission_mode: AgentPermissionMode::Always,
            permission_rules: Default::default(),
            cancel: Arc::new(AtomicBool::new(false)),
            approve_bash: None,
            subagent_claims_ctx: None,
            sessions_root: None,
            current_session_id: Some(session_id.to_string()),
            provider: None,
            worldline_candidate: false,
            project_key: None,
            memory_root: None,
        }
    }

    fn unique_dir(label: &str) -> PathBuf {
        let ns = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        std::env::temp_dir().join(format!(
            "selt-hier-agents-{label}-{}-{ns}",
            std::process::id()
        ))
    }

    #[test]
    fn nested_agents_load_top_down_dedup_and_keep_zone1_frozen() {
        let dir = unique_dir("order");
        fs::create_dir_all(dir.join("dashboard/src/app")).unwrap();
        fs::create_dir_all(dir.join("dashboard/src/components")).unwrap();
        fs::write(dir.join("AGENTS.md"), "ROOT_ONLY_RULE").unwrap();
        // Create nested AGENTS.md files before snapshot so depth-2 listing is identical;
        // then populate their contents to prove nested rule bodies never mutate Zone 1.
        fs::write(dir.join("dashboard/AGENTS.md"), "").unwrap();
        fs::write(dir.join("dashboard/src/AGENTS.md"), "").unwrap();
        fs::write(dir.join("dashboard/src/app/AGENTS.md"), "").unwrap();
        fs::write(dir.join("dashboard/src/components/AGENTS.md"), "").unwrap();

        let opts = FrontMatterOpts {
            cwd: dir.clone(),
            user_agents_path: None,
            user_skill_dir: None,
            date_override: Some("2026-12-20".to_string()),
            include_probes: false,
            memory_root: None,
            project_key: None,
        };
        let frozen_before = build_frozen_system(&opts);

        fs::write(dir.join("dashboard/AGENTS.md"), "DASHBOARD_RULE").unwrap();
        fs::write(dir.join("dashboard/src/AGENTS.md"), "SRC_RULE").unwrap();
        fs::write(dir.join("dashboard/src/app/AGENTS.md"), "APP_RULE").unwrap();
        fs::write(
            dir.join("dashboard/src/components/AGENTS.md"),
            "COMPONENTS_RULE",
        )
        .unwrap();
        fs::write(
            dir.join("dashboard/src/app/page.tsx"),
            "export default 1;\n",
        )
        .unwrap();
        fs::write(
            dir.join("dashboard/src/app/layout.tsx"),
            "export default 2;\n",
        )
        .unwrap();
        fs::write(
            dir.join("dashboard/src/components/Button.tsx"),
            "export const B = 3;\n",
        )
        .unwrap();

        let frozen_after = build_frozen_system(&opts);
        assert_eq!(frozen_before.system, frozen_after.system);
        assert!(!frozen_after.system.contains("DASHBOARD_RULE"));

        let sid = format!("sess-hier-order-{}", uuid::Uuid::new_v4().simple());
        let ctx = test_ctx(&dir, &sid);

        let r1 = run_read_file(&ctx, &json!({ "path": "dashboard/src/app/page.tsx" }));
        assert!(!r1.is_error, "{}", r1.content);
        assert!(!r1.content.contains("ROOT_ONLY_RULE"));
        let p_dash = r1
            .content
            .find("<directory_instructions path=\"dashboard/AGENTS.md\">")
            .unwrap();
        let p_src = r1
            .content
            .find("<directory_instructions path=\"dashboard/src/AGENTS.md\">")
            .unwrap();
        let p_app = r1
            .content
            .find("<directory_instructions path=\"dashboard/src/app/AGENTS.md\">")
            .unwrap();
        assert!(p_dash < p_src && p_src < p_app);
        assert!(!r1.content.contains("COMPONENTS_RULE"));

        // Second read in the same subtree injects nothing new.
        let r2 = run_read_file(&ctx, &json!({ "path": "dashboard/src/app/layout.tsx" }));
        assert!(!r2.is_error, "{}", r2.content);
        assert!(!r2.content.contains("<directory_instructions "));

        // Sibling subtree attaches only its own unseen AGENTS.md.
        let r3 = run_read_file(
            &ctx,
            &json!({ "path": "dashboard/src/components/Button.tsx" }),
        );
        assert!(!r3.is_error, "{}", r3.content);
        assert_eq!(r3.content.matches("<directory_instructions ").count(), 1);
        assert!(
            r3.content
                .contains("<directory_instructions path=\"dashboard/src/components/AGENTS.md\">")
        );

        // Modifying dashboard/src/AGENTS.md (changing length) refreshes only that file.
        fs::write(
            dir.join("dashboard/src/AGENTS.md"),
            "SRC_RULE_UPDATED_WITH_NEW_CONTENT",
        )
        .unwrap();
        let r4 = run_read_file(&ctx, &json!({ "path": "dashboard/src/app/page.tsx" }));
        assert!(!r4.is_error, "{}", r4.content);
        assert_eq!(r4.content.matches("<directory_instructions ").count(), 1);
        assert!(r4.content.contains("SRC_RULE_UPDATED_WITH_NEW_CONTENT"));
        assert!(!r4.content.contains("DASHBOARD_RULE"));
        assert!(!r4.content.contains("APP_RULE"));

        clear_injected_path_rules(Some(&sid), Some(&dir));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn nested_agents_deduplicate_across_parallel_reads() {
        let dir = unique_dir("parallel");
        fs::create_dir_all(dir.join("dashboard/src/app")).unwrap();
        fs::write(dir.join("dashboard/AGENTS.md"), "PAR_DASH_RULE").unwrap();
        fs::write(dir.join("dashboard/src/AGENTS.md"), "PAR_SRC_RULE").unwrap();
        for i in 1..=6 {
            fs::write(
                dir.join(format!("dashboard/src/app/f{i}.tsx")),
                format!("export const x{i} = {i};\n"),
            )
            .unwrap();
        }
        let sid = format!("sess-hier-par-{}", uuid::Uuid::new_v4().simple());
        let ctx = test_ctx(&dir, &sid);

        let results: Vec<ToolExecResult> = std::thread::scope(|s| {
            let handles: Vec<_> = (1..=6)
                .map(|i| {
                    let ctx_ref = &ctx;
                    s.spawn(move || {
                        run_read_file(
                            ctx_ref,
                            &json!({ "path": format!("dashboard/src/app/f{i}.tsx") }),
                        )
                    })
                })
                .collect();
            handles.into_iter().map(|h| h.join().unwrap()).collect()
        });

        let dash_count: usize = results
            .iter()
            .map(|r| {
                r.content
                    .matches("<directory_instructions path=\"dashboard/AGENTS.md\">")
                    .count()
            })
            .sum();
        let src_count: usize = results
            .iter()
            .map(|r| {
                r.content
                    .matches("<directory_instructions path=\"dashboard/src/AGENTS.md\">")
                    .count()
            })
            .sum();
        assert_eq!(dash_count, 1);
        assert_eq!(src_count, 1);

        clear_injected_path_rules(Some(&sid), Some(&dir));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn direct_agents_read_marks_full_read_seen_and_skips_self_echo() {
        let dir = unique_dir("direct");
        fs::create_dir_all(dir.join("dashboard/src")).unwrap();
        fs::write(dir.join("dashboard/AGENTS.md"), "DASH_RULE").unwrap();
        fs::write(
            dir.join("dashboard/src/AGENTS.md"),
            "LINE_ONE\nLINE_TWO_SRC_RULE\n",
        )
        .unwrap();
        fs::write(dir.join("dashboard/src/index.ts"), "export {};\n").unwrap();

        let sid = format!("sess-hier-direct-{}", uuid::Uuid::new_v4().simple());
        let ctx = test_ctx(&dir, &sid);

        // Partial read does not self-echo and does NOT suppress later full injection.
        let partial = run_read_file(
            &ctx,
            &json!({ "path": "dashboard/src/AGENTS.md", "start_line": 1, "end_line": 1 }),
        );
        assert!(!partial.is_error, "{}", partial.content);
        assert!(
            partial
                .content
                .contains("<directory_instructions path=\"dashboard/AGENTS.md\">")
        );
        assert!(
            !partial
                .content
                .contains("<directory_instructions path=\"dashboard/src/AGENTS.md\">")
        );

        let after_partial = run_read_file(&ctx, &json!({ "path": "dashboard/src/index.ts" }));
        assert!(!after_partial.is_error, "{}", after_partial.content);
        assert!(
            after_partial
                .content
                .contains("<directory_instructions path=\"dashboard/src/AGENTS.md\">")
        );

        // Reset, then full read marks dashboard/src/AGENTS.md seen without self-echo.
        clear_injected_path_rules(Some(&sid), Some(&dir));
        let full = run_read_file(&ctx, &json!({ "path": "dashboard/src/AGENTS.md" }));
        assert!(!full.is_error, "{}", full.content);
        assert!(
            full.content
                .contains("<directory_instructions path=\"dashboard/AGENTS.md\">")
        );
        assert!(
            !full
                .content
                .contains("<directory_instructions path=\"dashboard/src/AGENTS.md\">")
        );

        let after_full = run_read_file(&ctx, &json!({ "path": "dashboard/src/index.ts" }));
        assert!(!after_full.is_error, "{}", after_full.content);
        assert!(!after_full.content.contains("<directory_instructions "));

        clear_injected_path_rules(Some(&sid), Some(&dir));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn edit_write_dir_read_and_file_tags_attach_and_dedup_nested_agents() {
        let dir = unique_dir("entrypoints");
        fs::create_dir_all(dir.join("dashboard/src/app")).unwrap();
        fs::write(dir.join("dashboard/AGENTS.md"), "DASH_ENTRY_RULE").unwrap();
        fs::write(dir.join("dashboard/src/app/page.tsx"), "hello\n").unwrap();

        // edit
        let sid_edit = format!("sess-hier-edit-{}", uuid::Uuid::new_v4().simple());
        let ctx_edit = test_ctx(&dir, &sid_edit);
        let edited = run_edit(
            &ctx_edit,
            &json!({ "path": "dashboard/src/app/page.tsx", "old_text": "hello", "new_text": "world" }),
        );
        assert!(!edited.is_error, "{}", edited.content);
        assert!(
            edited
                .content
                .contains("<directory_instructions path=\"dashboard/AGENTS.md\">")
        );
        clear_injected_path_rules(Some(&sid_edit), Some(&dir));

        // write_file
        let sid_write = format!("sess-hier-write-{}", uuid::Uuid::new_v4().simple());
        let ctx_write = test_ctx(&dir, &sid_write);
        let written = run_write_file(
            &ctx_write,
            &json!({ "path": "dashboard/src/app/new.tsx", "content": "new\n" }),
        );
        assert!(!written.is_error, "{}", written.content);
        assert!(
            written
                .content
                .contains("<directory_instructions path=\"dashboard/AGENTS.md\">")
        );
        clear_injected_path_rules(Some(&sid_write), Some(&dir));

        // directory read_file
        let sid_dir = format!("sess-hier-dir-{}", uuid::Uuid::new_v4().simple());
        let ctx_dir = test_ctx(&dir, &sid_dir);
        let dir_res = run_read_file(&ctx_dir, &json!({ "path": "dashboard/src/app" }));
        assert!(!dir_res.is_error, "{}", dir_res.content);
        assert!(
            dir_res
                .content
                .contains("<directory_instructions path=\"dashboard/AGENTS.md\">")
        );
        clear_injected_path_rules(Some(&sid_dir), Some(&dir));

        // @path prompt tag attaches once and deduplicates against subsequent read_file.
        let sid_tag = format!("sess-hier-tag-{}", uuid::Uuid::new_v4().simple());
        let ctx_tag = test_ctx(&dir, &sid_tag);
        let expanded = expand_file_tags_for_session(
            &dir,
            "Revisa @dashboard/src/app/page.tsx",
            false,
            Some(&sid_tag),
        );
        assert!(expanded.contains("<directory_instructions path=\"dashboard/AGENTS.md\">"));
        let follow = run_read_file(&ctx_tag, &json!({ "path": "dashboard/src/app/page.tsx" }));
        assert!(!follow.is_error, "{}", follow.content);
        assert!(!follow.content.contains("<directory_instructions "));
        clear_injected_path_rules(Some(&sid_tag), Some(&dir));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn nested_agents_enforce_symlinks_and_byte_caps() {
        let base = unique_dir("caps");
        let dir = base.join("proj");
        let external = base.join("external");
        fs::create_dir_all(dir.join("a/b/c")).unwrap();
        fs::create_dir_all(&external).unwrap();
        fs::write(dir.join("AGENTS.md"), "ROOT_AGENTS_SENTINEL").unwrap();
        fs::write(external.join("AGENTS.md"), "EXTERNAL_ESCAPE_SENTINEL").unwrap();

        #[cfg(unix)]
        {
            fs::create_dir_all(dir.join("sym_ext")).unwrap();
            std::os::unix::fs::symlink(external.join("AGENTS.md"), dir.join("sym_ext/AGENTS.md"))
                .unwrap();
            fs::write(dir.join("sym_ext/file.txt"), "ok").unwrap();

            fs::create_dir_all(dir.join("sym_root")).unwrap();
            std::os::unix::fs::symlink(dir.join("AGENTS.md"), dir.join("sym_root/AGENTS.md"))
                .unwrap();
            fs::write(dir.join("sym_root/file.txt"), "ok").unwrap();
        }

        fs::write(
            dir.join("a/AGENTS.md"),
            "A".repeat(NESTED_AGENTS_FILE_CAP_BYTES + 200),
        )
        .unwrap();
        fs::write(
            dir.join("a/b/AGENTS.md"),
            "B".repeat(NESTED_AGENTS_FILE_CAP_BYTES + 200),
        )
        .unwrap();
        fs::write(dir.join("a/b/c/AGENTS.md"), "C".repeat(4_000)).unwrap();
        fs::write(dir.join("a/b/c/file.txt"), "hello").unwrap();

        let sid = format!("sess-hier-caps-{}", uuid::Uuid::new_v4().simple());
        let ctx = test_ctx(&dir, &sid);

        #[cfg(unix)]
        {
            let ext_res = run_read_file(&ctx, &json!({ "path": "sym_ext/file.txt" }));
            assert!(!ext_res.is_error, "{}", ext_res.content);
            assert!(!ext_res.content.contains("EXTERNAL_ESCAPE_SENTINEL"));

            let root_res = run_read_file(&ctx, &json!({ "path": "sym_root/file.txt" }));
            assert!(!root_res.is_error, "{}", root_res.content);
            assert!(!root_res.content.contains("ROOT_AGENTS_SENTINEL"));
        }

        // First read emits a/AGENTS.md (truncated at 8 KiB) and omits a/b/AGENTS.md due to the
        // 16 KiB call cap (each truncated 8 KiB file includes the 51-byte truncation marker), while
        // the smaller 4 KiB a/b/c/AGENTS.md still fits.
        let r1 = run_read_file(&ctx, &json!({ "path": "a/b/c/file.txt" }));
        assert!(!r1.is_error, "{}", r1.content);
        assert!(
            r1.content
                .contains("<directory_instructions path=\"a/AGENTS.md\">")
        );
        assert!(
            r1.content
                .contains("[truncated — overflow-recoverable with read_file]")
        );
        assert!(
            r1.content.contains(
                "[directory instructions truncated at 16 KiB — read_file: a/b/AGENTS.md]"
            )
        );
        assert!(
            r1.content
                .contains("<directory_instructions path=\"a/b/c/AGENTS.md\">")
        );

        // Second read picks up omitted a/b/AGENTS.md because it was not marked seen.
        let r2 = run_read_file(&ctx, &json!({ "path": "a/b/c/file.txt" }));
        assert!(!r2.is_error, "{}", r2.content);
        assert!(
            !r2.content
                .contains("<directory_instructions path=\"a/AGENTS.md\">")
        );
        assert!(
            r2.content
                .contains("<directory_instructions path=\"a/b/AGENTS.md\">")
        );
        assert!(
            !r2.content
                .contains("<directory_instructions path=\"a/b/c/AGENTS.md\">")
        );

        clear_injected_path_rules(Some(&sid), Some(&dir));
        let _ = fs::remove_dir_all(&base);
    }
}
