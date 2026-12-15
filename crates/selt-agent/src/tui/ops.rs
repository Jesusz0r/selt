//! TUI operational helpers: permissions persistence, route settings, `/resume`, `/compact`,
//! `!<cmd>` shell execution + session persistence, and `/doctor`.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use selt_shared::permissions::{AgentPermissionMode, ProjectPermissionRules};
use serde_json::Value;

use crate::auth::AuthStore;
use crate::catalog::{
    ModelInfo, all_catalog_models, catalog_context_or_fallback, catalog_effort_levels,
    catalog_supports_tools, filter_catalog_models, find_catalog_model, format_catalog_lines,
    parse_model_ref, parse_model_switch, pick_default_model,
};
use crate::compaction::{estimate_message_tokens, estimate_tokens, plan_summarization_span};
use crate::front_matter::FrontMatterDiagnostics;
use crate::models::{ALL_EFFORT_LEVELS, EffortLevel, clamp_effort, supported_effort_levels};
use crate::providers::{ProviderId, provider_definition, provider_protocol};
use crate::reclaim::{ReclaimPlanOptions, build_reclaim_receipt, plan_reclamation};
use crate::session::{
    MessageRole, ReplayContent, ReplayMessage, SessionBundle, SessionRevisionKind,
    StoredSessionRecord,
};
use crate::skills::SkillIndexSkill;
use crate::tui::state::{SlashPickerItem, TranscriptEntry, TuiApp};

const BANG_OUTPUT_CAP_BYTES: usize = 16 * 1024;

pub fn project_permissions_path(project_root: &Path) -> PathBuf {
    project_root.join(".selt").join("permissions.json")
}

pub fn load_project_permission_rules(project_root: &Path) -> ProjectPermissionRules {
    let Ok(raw) = fs::read_to_string(project_permissions_path(project_root)) else {
        return ProjectPermissionRules::default();
    };
    serde_json::from_str::<ProjectPermissionRules>(&raw).unwrap_or_default()
}

pub fn clear_project_permission_rules(project_root: &Path) -> Result<(), String> {
    let path = project_permissions_path(project_root);
    match fs::remove_file(&path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(format!("failed to clear {}: {e}", path.display())),
    }
}

pub fn format_permissions_status(
    mode: AgentPermissionMode,
    rules: &ProjectPermissionRules,
) -> String {
    let mode_str = match mode {
        AgentPermissionMode::Ask => "ask",
        AgentPermissionMode::Dangerous => "dangerous",
        AgentPermissionMode::Always => "always",
    };
    let mut lines = vec![format!(
        "(permissions {mode_str}; choose: always, dangerous, ask, reset)"
    )];
    if !rules.bash_allow.is_empty() {
        lines.push(format!("  bash allow: {}", rules.bash_allow.join(", ")));
    }
    if !rules.mcp_allow.is_empty() {
        lines.push(format!("  mcp allow: {}", rules.mcp_allow.join(", ")));
    }
    if !rules.preview_origins.is_empty() {
        lines.push(format!(
            "  preview origins: {}",
            rules.preview_origins.join(", ")
        ));
    }
    lines.join("\n")
}

pub fn persist_route_settings(
    bundle: &SessionBundle,
    provider: Option<ProviderId>,
    model: &str,
    effort: EffortLevel,
) -> Result<(), String> {
    let last_seq = bundle.replay(None).map(|r| r.last_seq).unwrap_or(0);
    let model_ref = provider.map(|p| format!("{}/{model}", p.as_str()));
    bundle.append_record(&StoredSessionRecord::Settings {
        storage_seq: last_seq + 1,
        effort: effort.as_str().to_string(),
        model: model_ref,
    })
}

fn push_replay_message_entries(app: &mut TuiApp, msg: &ReplayMessage) {
    match (&msg.role, &msg.content) {
        (MessageRole::User, ReplayContent::Text(t)) => {
            app.entries.push(TranscriptEntry::User { text: t.clone() });
        }
        (MessageRole::Assistant, ReplayContent::Text(t)) => {
            app.entries
                .push(TranscriptEntry::Assistant { text: t.clone() });
        }
        (MessageRole::User, ReplayContent::Blocks(blocks)) => {
            let mut text_parts = Vec::new();
            for b in blocks {
                match b.get("type").and_then(Value::as_str) {
                    Some("text") => {
                        if let Some(t) = b.get("text").and_then(Value::as_str) {
                            text_parts.push(t.to_string());
                        }
                    }
                    Some("tool_result") => {
                        let out = b.get("content").and_then(Value::as_str).unwrap_or("");
                        let is_err = b.get("is_error").and_then(Value::as_bool) == Some(true);
                        app.entries.push(TranscriptEntry::Tool {
                            name: "tool_result".into(),
                            path: None,
                            output: out.to_string(),
                            ok: !is_err,
                            expanded: false,
                        });
                    }
                    _ => {}
                }
            }
            if !text_parts.is_empty() {
                app.entries.push(TranscriptEntry::User {
                    text: text_parts.join("\n"),
                });
            }
        }
        (MessageRole::Assistant, ReplayContent::Blocks(blocks)) => {
            let mut text_parts = Vec::new();
            for b in blocks {
                match b.get("type").and_then(Value::as_str) {
                    Some("text") => {
                        if let Some(t) = b.get("text").and_then(Value::as_str) {
                            text_parts.push(t.to_string());
                        }
                    }
                    Some("thinking") => {
                        if let Some(t) = b.get("thinking").and_then(Value::as_str) {
                            app.entries.push(TranscriptEntry::Thinking {
                                text: t.to_string(),
                                expanded: false,
                                manual_override: false,
                                streaming: false,
                            });
                        }
                    }
                    Some("tool_use") => {
                        let name = b
                            .get("name")
                            .and_then(Value::as_str)
                            .unwrap_or("tool")
                            .to_string();
                        app.entries.push(TranscriptEntry::Tool {
                            name,
                            path: b
                                .get("input")
                                .and_then(|i| i.get("path"))
                                .and_then(Value::as_str)
                                .map(ToString::to_string),
                            output: "completed".into(),
                            ok: true,
                            expanded: false,
                        });
                    }
                    _ => {}
                }
            }
            if !text_parts.is_empty() {
                app.entries.push(TranscriptEntry::Assistant {
                    text: text_parts.join("\n"),
                });
            }
        }
    }
}

pub fn apply_resume_session(app: &mut TuiApp, bundle: &SessionBundle, stamp_ms: u64) {
    match bundle.replay(None) {
        Ok(replayed) => {
            if let Some(model_str) = replayed.model.as_deref()
                && let Some((prov, model_id)) = parse_model_ref(model_str, None)
                    .or_else(|| parse_model_ref(model_str, app.provider))
            {
                app.provider = Some(prov);
                app.model = model_id;
                app.context_window = catalog_context_or_fallback(prov, &app.model, &app.catalogs);
            }
            if let Some(eff_str) = replayed.effort.as_deref()
                && let Some(eff) = EffortLevel::parse(eff_str)
            {
                app.effort = eff;
            }
            for msg in &replayed.messages {
                push_replay_message_entries(app, msg);
            }
            app.estimated_context_tokens = replayed
                .messages
                .iter()
                .map(estimate_message_tokens)
                .sum::<u64>();
            app.push_system(
                format!(
                    "Resumed session ({} stored messages).",
                    replayed.messages.len()
                ),
                false,
            );
        }
        Err(err) => {
            let _ = bundle.quarantine_bad(stamp_ms);
            app.push_system(
                format!("Replay failed ({err}); quarantined bad bundle."),
                true,
            );
        }
    }
}

pub fn run_compact_session(app: &mut TuiApp, bundle: &SessionBundle) {
    let replayed = match bundle.replay(None) {
        Ok(r) => r,
        Err(e) => {
            app.push_system(format!("(compact failed: {e})"), true);
            return;
        }
    };
    if replayed.messages.is_empty() {
        app.push_system("(nothing to compact)", false);
        return;
    }

    let mut next_seq = replayed.last_seq + 1;
    let mut reclaimed = 0usize;
    let picks = plan_reclamation(
        &replayed.messages,
        &ReclaimPlanOptions {
            usable_window: app.context_window.max(1_000),
            protect_turns: 1,
            ..ReclaimPlanOptions::default()
        },
    );
    if !picks.is_empty() {
        reclaimed = picks.len();
        let receipt = build_reclaim_receipt(format!("compact-{next_seq}"), &picks);
        if let Err(e) = bundle.append_record(&StoredSessionRecord::Revision {
            storage_seq: next_seq,
            revision: SessionRevisionKind::Prune {
                revision_id: receipt.revision_id,
                targets: receipt.targets,
            },
        }) {
            app.push_system(format!("(storage failed: {e})"), true);
            return;
        }
        next_seq += 1;
    }

    let mut summarized = false;
    if let Some(plan) = plan_summarization_span(
        &replayed.messages,
        app.context_window,
        app.estimated_context_tokens,
        true,
    ) {
        let mut handoff = format!(
            "<compaction_handoff evicted=\"{}\">\nCompacted {} earlier messages (~{} tokens).",
            plan.evict_count, plan.evict_count, plan.estimated_evicted_tokens
        );
        if !plan.inventory.files_read.is_empty() {
            handoff.push_str(&format!(
                "\nFiles read: {}",
                plan.inventory.files_read.join(", ")
            ));
        }
        if !plan.inventory.files_modified.is_empty() {
            handoff.push_str(&format!(
                "\nFiles modified: {}",
                plan.inventory.files_modified.join(", ")
            ));
        }
        handoff.push_str("\n</compaction_handoff>");
        let msg = ReplayMessage {
            role: MessageRole::User,
            content: ReplayContent::Text(handoff.clone()),
            sseq: next_seq,
            tokens: Some(estimate_tokens(&handoff)),
        };
        if let Err(e) = bundle.append_record(&StoredSessionRecord::Revision {
            storage_seq: next_seq,
            revision: SessionRevisionKind::Summarize {
                evicted: plan.evict_count,
                message: msg,
            },
        }) {
            app.push_system(format!("(storage failed: {e})"), true);
            return;
        }
        summarized = true;
    }

    if let Ok(updated) = bundle.replay(None) {
        app.estimated_context_tokens = updated
            .messages
            .iter()
            .map(estimate_message_tokens)
            .sum::<u64>();
    }

    let mut note = "(compacted".to_string();
    if reclaimed > 0 {
        note.push_str(&format!("; reclaimed {reclaimed}"));
    }
    if summarized {
        note.push_str("; summarized");
    }
    note.push(')');
    app.push_system(note, false);
}

pub fn bang_command_context(command: &str, output: &str) -> String {
    format!(
        "<local-shell-command>\n{command}\n</local-shell-command>\n<local-shell-output>\n{output}\n</local-shell-output>"
    )
}

pub fn run_bang_command_blocking(cmd: &str, cwd: &Path) -> (bool, String) {
    let mut builder = Command::new("/bin/sh");
    builder.arg("-c").arg(cmd).current_dir(cwd).env_clear();
    for (k, v) in std::env::vars() {
        if !k.starts_with("PI_") {
            builder.env(k, v);
        }
    }
    let (ok, mut output) = match builder.output() {
        Ok(out) => {
            let mut combined = String::from_utf8_lossy(&out.stdout).into_owned();
            if !out.stderr.is_empty() {
                if !combined.is_empty() && !combined.ends_with('\n') {
                    combined.push('\n');
                }
                combined.push_str(&String::from_utf8_lossy(&out.stderr));
            }
            if combined.trim().is_empty() {
                combined = format!("exit {}", out.status.code().unwrap_or(-1));
            }
            (out.status.success(), combined)
        }
        Err(err) => (false, format!("failed to run `{cmd}`: {err}")),
    };
    if output.len() > BANG_OUTPUT_CAP_BYTES {
        let mut end = BANG_OUTPUT_CAP_BYTES;
        while end > 0 && !output.is_char_boundary(end) {
            end -= 1;
        }
        output.truncate(end);
        output.push_str("\n[truncated]");
    }
    (ok, output)
}

pub fn persist_bang_to_session(
    bundle: &SessionBundle,
    command: &str,
    output: &str,
) -> Result<(), String> {
    let last_seq = bundle.replay(None).map(|r| r.last_seq).unwrap_or(0);
    let seq = last_seq + 1;
    let body = bang_command_context(command, output);
    bundle.append_record(&StoredSessionRecord::Message {
        storage_seq: seq,
        message: ReplayMessage {
            role: MessageRole::User,
            content: ReplayContent::Text(body.clone()),
            sseq: seq,
            tokens: Some(estimate_tokens(&body)),
        },
    })
}

pub fn configured_mcp_servers(project_root: &Path) -> Vec<String> {
    let mut servers = Vec::new();
    let mut paths = vec![project_root.join(".mcp.json")];
    if let Some(home) = std::env::var_os("HOME") {
        paths.push(Path::new(&home).join(".selt/agent/mcp.json"));
    }
    for path in paths {
        let Ok(raw) = fs::read_to_string(path) else {
            continue;
        };
        let Ok(val) = serde_json::from_str::<Value>(&raw) else {
            continue;
        };
        if let Some(obj) = val.get("mcpServers").and_then(Value::as_object) {
            for k in obj.keys() {
                if !servers.contains(k) {
                    servers.push(k.clone());
                }
            }
        }
    }
    servers
}

pub fn format_doctor(d: &FrontMatterDiagnostics, project_root: &Path) -> String {
    let indexed = d.skills_discovered.saturating_sub(d.skills_omitted);
    let mcp = configured_mcp_servers(project_root);
    let mcp_line = if mcp.is_empty() {
        "MCP configured: none".to_string()
    } else {
        format!("MCP configured: {} ({})", mcp.len(), mcp.join(", "))
    };
    [
        format!("Doctor ({})", project_root.display()),
        format!(
            "Skills: {indexed} indexed, {} omitted by index limit",
            d.skills_omitted
        ),
        format!(
            "Skill scan: {}",
            if d.scan_capped {
                "capped; additional omissions unknown"
            } else {
                "complete"
            }
        ),
        format!("User AGENTS.md: {}", d.user_instructions.as_str()),
        format!("Project AGENTS.md: {}", d.project_instructions.as_str()),
        mcp_line,
    ]
    .join("\n")
}

pub fn apply_list_models(
    app: &mut TuiApp,
    query: &str,
    fetched: BTreeMap<ProviderId, Vec<ModelInfo>>,
    errors: Vec<String>,
) {
    for (prov, list) in fetched {
        app.catalogs.insert(prov, list);
    }
    for err in errors {
        app.push_system(format!("({err})"), true);
    }
    let all = all_catalog_models(&app.catalogs);
    let listed = filter_catalog_models(&all, query);
    if !listed.is_empty() {
        app.push_system(
            format_catalog_lines(&listed, app.provider, &app.model),
            false,
        );
    } else if !query.trim().is_empty() {
        app.push_system(format!("(no models match \"{}\")", query.trim()), false);
    } else {
        app.push_system("(no model list — run /login)", false);
    }
}

pub fn apply_model_switch<F>(
    app: &mut TuiApp,
    raw_arg: &str,
    auth_store: &AuthStore,
    env_lookup: &dyn Fn(&str) -> Option<String>,
    fetch_provider_catalog: F,
) where
    F: FnOnce(ProviderId) -> Result<Vec<ModelInfo>, String>,
{
    let rest = raw_arg.trim();
    if rest.is_empty() {
        match app.provider {
            Some(p) => app.push_system(format!("model {}/{}", p.as_str(), app.model), false),
            None => app.push_system(
                format!("model {} (no provider — run /login)", app.model),
                false,
            ),
        }
        return;
    }

    let all = all_catalog_models(&app.catalogs);
    let listed = all.iter().find(|m| {
        format!("{}/{}", m.provider.as_str(), m.id) == rest
            || (app.provider == Some(m.provider) && m.id == rest)
    });

    let (next_provider, mut next_model) = if let Some(hit) = listed {
        (hit.provider, hit.id.clone())
    } else {
        let Some((prov, model)) = parse_model_switch(rest, app.provider) else {
            app.push_system(format!("(unknown model \"{rest}\")"), true);
            return;
        };
        if let Err(err) = auth_store.resolve_credential(prov, env_lookup) {
            app.push_system(format!("({err})"), true);
            return;
        }
        let mut resolved_model = model.clone();
        if app.provider != Some(prov) {
            match fetch_provider_catalog(prov) {
                Ok(list) => {
                    if let Some(picked) = pick_default_model(&list, &model) {
                        resolved_model = picked;
                    }
                    app.catalogs.insert(prov, list);
                }
                Err(err) => {
                    app.push_system(format!("({err})"), true);
                    return;
                }
            }
        }
        (prov, resolved_model)
    };

    if listed.is_some()
        && app.provider != Some(next_provider)
        && let Err(err) = auth_store.resolve_credential(next_provider, env_lookup)
    {
        app.push_system(format!("({err})"), true);
        return;
    }
    if next_model.trim().is_empty() {
        next_model = provider_definition(next_provider)
            .default_models
            .main
            .to_string();
    }

    app.provider = Some(next_provider);
    app.model = next_model.clone();
    app.context_window = catalog_context_or_fallback(next_provider, &app.model, &app.catalogs);

    let entry = app
        .catalogs
        .get(&next_provider)
        .and_then(|list| find_catalog_model(list, &app.model));
    let endpoints: Vec<&str> = entry
        .map(|e| e.supported_endpoints.iter().map(String::as_str).collect())
        .unwrap_or_default();
    let proto = provider_protocol(
        next_provider,
        &app.model,
        (!endpoints.is_empty()).then_some(endpoints.as_slice()),
    );
    let levels = catalog_effort_levels(next_provider, &app.model, &app.catalogs);
    let supp = supported_effort_levels(next_provider, &app.model, proto, levels.as_deref());
    if !supp.is_empty() {
        let (clamped, _) = clamp_effort(app.effort, &supp);
        app.effort = clamped;
    }

    let lacks_tools = entry.is_some_and(|m| catalog_supports_tools(m) == Some(false));

    app.push_system(
        format!("model {}/{}", next_provider.as_str(), app.model),
        false,
    );
    if lacks_tools {
        app.push_system(
            format!(
                "(warning: {}/{} does not advertise tool support)",
                next_provider.as_str(),
                app.model
            ),
            true,
        );
    }
}

pub fn effort_picker_rows(
    provider: Option<ProviderId>,
    model: &str,
    catalogs: &BTreeMap<ProviderId, Vec<ModelInfo>>,
) -> Vec<SlashPickerItem> {
    let levels = match provider {
        Some(p) => {
            let endpoints: Vec<&str> = catalogs
                .get(&p)
                .and_then(|list| find_catalog_model(list, model))
                .map(|m| m.supported_endpoints.iter().map(String::as_str).collect())
                .unwrap_or_default();
            let proto = provider_protocol(
                p,
                model,
                (!endpoints.is_empty()).then_some(endpoints.as_slice()),
            );
            let cat = catalog_effort_levels(p, model, catalogs);
            let supp = supported_effort_levels(p, model, proto, cat.as_deref());
            if supp.is_empty() {
                return Vec::new();
            }
            supp
        }
        None => ALL_EFFORT_LEVELS.to_vec(),
    };
    levels
        .into_iter()
        .map(|lvl| {
            let s = lvl.as_str();
            let hint = match lvl {
                EffortLevel::Off => "disable reasoning",
                EffortLevel::Minimal => "use minimal reasoning effort",
                EffortLevel::Low => "use low reasoning effort",
                EffortLevel::Medium => "use medium reasoning effort",
                EffortLevel::High => "use high reasoning effort",
                EffortLevel::XHigh => "use extra-high reasoning effort",
                EffortLevel::Max => "use maximum reasoning effort",
            };
            SlashPickerItem {
                name: s.to_string(),
                description: hint.to_string(),
                submit: format!("/effort {s}"),
            }
        })
        .collect()
}

pub fn permission_picker_rows() -> Vec<SlashPickerItem> {
    vec![
        SlashPickerItem {
            name: "Always ask".into(),
            description: "ask before bash, MCP writes, and sensitive files".into(),
            submit: "/permissions ask".into(),
        },
        SlashPickerItem {
            name: "Ask on dangerous requests".into(),
            description: "ask before recognized destructive commands".into(),
            submit: "/permissions dangerous".into(),
        },
        SlashPickerItem {
            name: "Always approve".into(),
            description: "run commands without asking this terminal".into(),
            submit: "/permissions always".into(),
        },
        SlashPickerItem {
            name: "Reset saved project rules".into(),
            description: "clear allowed bash prefixes, MCP tools, and preview origins".into(),
            submit: "/permissions reset".into(),
        },
    ]
}

pub fn skill_picker_rows(skills: &[SkillIndexSkill]) -> Vec<SlashPickerItem> {
    skills
        .iter()
        .filter(|s| !s.name.trim().is_empty())
        .map(|s| SlashPickerItem {
            name: s.name.clone(),
            description: s.description.clone(),
            submit: format!("/skills {}", s.name.trim()),
        })
        .collect()
}

pub fn filter_picker_items(rows: &[SlashPickerItem], query: &str) -> Vec<SlashPickerItem> {
    if query.is_empty() {
        return rows.to_vec();
    }
    let words: Vec<String> = query
        .split_whitespace()
        .map(str::to_ascii_lowercase)
        .collect();
    rows.iter()
        .filter(|row| {
            let hay =
                format!("{} {} {}", row.name, row.submit, row.description).to_ascii_lowercase();
            words.iter().all(|w| hay.contains(w))
        })
        .cloned()
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    static SEQ: AtomicU64 = AtomicU64::new(0);

    fn temp_dir(label: &str) -> PathBuf {
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let dir =
            std::env::temp_dir().join(format!("selt-tui-ops-{label}-{}-{n}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn permissions_rules_and_bang_context_persist_cleanly() {
        let root = temp_dir("perm-bang");
        fs::create_dir_all(root.join(".selt")).unwrap();
        fs::write(
            project_permissions_path(&root),
            r#"{"bashAllow":["cargo test"],"mcpAllow":[],"previewOrigins":[]}"#,
        )
        .unwrap();
        let rules = load_project_permission_rules(&root);
        assert_eq!(rules.bash_allow, vec!["cargo test"]);
        let text = format_permissions_status(AgentPermissionMode::Dangerous, &rules);
        assert!(text.contains("(permissions dangerous; choose: always, dangerous, ask, reset)"));
        assert!(text.contains("bash allow: cargo test"));
        clear_project_permission_rules(&root).unwrap();
        assert!(load_project_permission_rules(&root).bash_allow.is_empty());

        let bundle = SessionBundle::new(root.join("sess"));
        persist_bang_to_session(&bundle, "echo hi", "hi\n").unwrap();
        let rep = bundle.replay(None).unwrap();
        assert_eq!(rep.messages.len(), 1);
        assert!(matches!(
            &rep.messages[0].content,
            ReplayContent::Text(s) if s.contains("<local-shell-command>\necho hi\n</local-shell-command>")
        ));
    }
}
