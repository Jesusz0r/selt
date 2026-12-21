//! TUI operational helpers: permissions persistence, route settings, `/resume`, `/compact`,
//! `!<cmd>` shell execution + session persistence, and `/doctor`.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use selt_shared::durable_write::durable_atomic_write;
use selt_shared::permissions::{
    AgentPermissionMode, MAX_PERMISSION_RULES_PER_KIND, ProjectPermissionRules,
    normalize_bash_prefix_rule, normalize_mcp_rule, normalize_preview_origin_rule,
    normalize_project_permission_rules,
};
use selt_shared::session_meta::{
    SessionMeta, derive_session_name_from_prompt, normalize_session_name, read_session_meta,
    write_session_meta,
};
use serde_json::Value;

use crate::auth::AuthStore;
use crate::catalog::{
    ModelInfo, all_catalog_models, catalog_context_or_fallback, catalog_effort_levels,
    catalog_supports_tools, filter_catalog_models, find_catalog_model, format_catalog_lines,
    parse_model_ref, parse_model_switch, pick_default_model,
};
use crate::compaction::{
    build_handoff_message, estimate_message_tokens, estimate_tokens, plan_summarization_span,
};
use crate::front_matter::FrontMatterDiagnostics;
use crate::mcp::client::{McpServerReport, McpServerState};
use crate::models::{EffortLevel, clamp_effort, supported_effort_levels};
use crate::providers::{ProviderId, provider_definition, provider_protocol};
use crate::reclaim::{ReclaimPlanOptions, build_reclaim_receipt, plan_reclamation};
use crate::session::{
    MessageRole, ReplayContent, ReplayMessage, SessionBundle, SessionRevisionKind,
    StoredSessionRecord, apply_revision_in_memory,
};
use crate::tui::state::{TranscriptEntry, TuiApp};

const BANG_OUTPUT_CAP_BYTES: usize = 16 * 1024;

pub fn project_permissions_path_with_env(
    project_root: &Path,
    env_override: Option<&std::ffi::OsStr>,
) -> PathBuf {
    if let Some(env_path) = env_override
        && !env_path.is_empty()
    {
        return PathBuf::from(env_path);
    }
    project_root.join(".selt").join("permissions.json")
}

pub fn project_permissions_path(project_root: &Path) -> PathBuf {
    let env_val = std::env::var_os("SELT_PERMISSIONS_FILE");
    project_permissions_path_with_env(project_root, env_val.as_deref())
}

pub fn load_project_permission_rules(project_root: &Path) -> ProjectPermissionRules {
    let Ok(raw) = fs::read_to_string(project_permissions_path(project_root)) else {
        return ProjectPermissionRules::default();
    };
    let Ok(val) = serde_json::from_str::<Value>(&raw) else {
        return ProjectPermissionRules::default();
    };
    normalize_project_permission_rules(&val)
}

fn persist_project_permission_rules(
    project_root: &Path,
    rules: &ProjectPermissionRules,
) -> Result<(), String> {
    let path = project_permissions_path(project_root);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .map_err(|e| format!("failed to create {}: {e}", parent.display()))?;
    }
    let body = serde_json::to_vec_pretty(rules)
        .map_err(|e| format!("failed to serialize permissions: {e}"))?;
    durable_atomic_write(&path, &body)
        .map_err(|e| format!("failed to persist {}: {e}", path.display()))
}

pub fn save_project_bash_allow_prefix(project_root: &Path, prefix: &str) -> Result<(), String> {
    let Some(norm) = normalize_bash_prefix_rule(prefix) else {
        return Err(format!("invalid bash allow prefix: {prefix}"));
    };
    let mut rules = load_project_permission_rules(project_root);
    if !rules.bash_allow.iter().any(|existing| existing == &norm) {
        if rules.bash_allow.len() >= MAX_PERMISSION_RULES_PER_KIND {
            return Err("project bash allow list is full".to_string());
        }
        rules.bash_allow.push(norm);
    }
    persist_project_permission_rules(project_root, &rules)
}

pub fn save_project_mcp_allow(project_root: &Path, target: &str) -> Result<(), String> {
    let Some(norm) = normalize_mcp_rule(target) else {
        return Err(format!("invalid MCP allow rule: {target}"));
    };
    let mut rules = load_project_permission_rules(project_root);
    if !rules.mcp_allow.iter().any(|existing| existing == &norm) {
        if rules.mcp_allow.len() >= MAX_PERMISSION_RULES_PER_KIND {
            return Err("project MCP allow list is full".to_string());
        }
        rules.mcp_allow.push(norm);
    }
    persist_project_permission_rules(project_root, &rules)
}

pub fn save_project_preview_origin(project_root: &Path, origin: &str) -> Result<(), String> {
    let Some(norm) = normalize_preview_origin_rule(origin) else {
        return Err(format!("invalid preview origin rule: {origin}"));
    };
    let mut rules = load_project_permission_rules(project_root);
    if !rules
        .preview_origins
        .iter()
        .any(|existing| existing == &norm)
    {
        if rules.preview_origins.len() >= MAX_PERMISSION_RULES_PER_KIND {
            return Err("project preview origins list is full".to_string());
        }
        rules.preview_origins.push(norm);
    }
    persist_project_permission_rules(project_root, &rules)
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
    let last_seq = bundle.last_storage_seq()?;
    let model_ref = provider.map(|p| format!("{}/{model}", p.as_str()));
    bundle.append_record(&StoredSessionRecord::Settings {
        storage_seq: last_seq + 1,
        effort: effort.as_str().to_string(),
        model: model_ref,
    })
}

/// Ensure the session bundle records the active `provider/model` and `effort`.
///
/// Idempotent: skips appending when the persisted session already matches both
/// values, or when no provider is configured.
pub fn ensure_route_settings_persisted(
    bundle: &SessionBundle,
    provider: Option<ProviderId>,
    model: &str,
    effort: EffortLevel,
) -> Result<(), String> {
    let Some(provider) = provider else {
        return Ok(());
    };
    let expected_model_ref = format!("{}/{model}", provider.as_str());
    let (last_seq, current_model, current_effort) = bundle.last_route_settings()?;
    if current_model.as_deref() == Some(expected_model_ref.as_str())
        && current_effort.as_deref() == Some(effort.as_str())
    {
        return Ok(());
    }
    bundle.append_record(&StoredSessionRecord::Settings {
        storage_seq: last_seq + 1,
        effort: effort.as_str().to_string(),
        model: Some(expected_model_ref),
    })
}

/// Load a persisted session title from an explicit startup env override or
/// `<bundle_dir>/meta.json`, or derive one from the first replayed user message
/// for legacy sessions lacking `meta.json`.
pub fn load_session_title_into_app(
    app: &mut TuiApp,
    bundle: &SessionBundle,
    explicit_title: Option<&str>,
) -> Option<(String, bool)> {
    if let Some(name) = explicit_title.and_then(normalize_session_name) {
        app.session_title = Some(name.clone());
        app.session_title_custom = true;
        let _ = write_session_meta(
            bundle.bundle_dir(),
            &SessionMeta {
                name: name.clone(),
                custom: true,
            },
        );
        return Some((name, true));
    }
    if let Some(meta) = read_session_meta(bundle.bundle_dir()) {
        app.session_title = Some(meta.name.clone());
        app.session_title_custom = meta.custom;
        return Some((meta.name, meta.custom));
    }
    let first_user = app.entries.iter().find_map(|entry| match entry {
        TranscriptEntry::User { text } => Some(text.as_str()),
        _ => None,
    })?;
    let name = derive_session_name_from_prompt(first_user)?;
    app.session_title = Some(name.clone());
    app.session_title_custom = false;
    let _ = write_session_meta(
        bundle.bundle_dir(),
        &SessionMeta {
            name: name.clone(),
            custom: false,
        },
    );
    Some((name, false))
}

/// Automatically name an untitled session from its first user prompt without
/// overwriting a custom title set either in-TUI or concurrently from the UI.
pub fn maybe_auto_title_session(
    app: &mut TuiApp,
    bundle: &SessionBundle,
    sidecar: &crate::sidecar::SidecarWriter,
    raw_prompt: &str,
) {
    if app.session_title_custom || app.session_title.is_some() {
        return;
    }
    if let Some(meta) = read_session_meta(bundle.bundle_dir()) {
        app.session_title = Some(meta.name);
        app.session_title_custom = meta.custom;
        return;
    }
    let Some(name) = derive_session_name_from_prompt(raw_prompt) else {
        return;
    };
    app.session_title = Some(name.clone());
    app.session_title_custom = false;
    let _ = write_session_meta(
        bundle.bundle_dir(),
        &SessionMeta {
            name: name.clone(),
            custom: false,
        },
    );
    sidecar.emit_session_title(&name, false);
}

fn push_replay_text(app: &mut TuiApp, role: &MessageRole, text: &str) {
    let trimmed = text.trim();
    if trimmed.is_empty() || trimmed.starts_with("[meter] ") {
        return;
    }
    if trimmed.starts_with("<context-handoff>") && trimmed.ends_with("</context-handoff>") {
        let inner = trimmed
            .trim_start_matches("<context-handoff>")
            .trim_end_matches("</context-handoff>")
            .trim();
        let summary = if inner.is_empty() {
            "(compacted context handoff)".to_string()
        } else {
            format!("(compacted context)\n{inner}")
        };
        app.entries.push(TranscriptEntry::System {
            text: summary,
            is_error: false,
        });
        return;
    }
    match role {
        MessageRole::User => {
            if selt_shared::session_inbox::is_session_inbox_prompt_text(trimmed) {
                let sections = selt_shared::session_inbox::parse_inbox_prompt_sections(trimmed);
                if !sections.is_empty() {
                    for (header, body) in sections {
                        let entry_id = app.alloc_entry_id();
                        app.entries.push(TranscriptEntry::SessionMessage {
                            entry_id,
                            direction: crate::tui::state::SessionMessageDirection::Incoming,
                            header,
                            body,
                            expanded: false,
                        });
                    }
                    return;
                }
            }
            app.entries.push(TranscriptEntry::User {
                text: text.to_string(),
            });
        }
        MessageRole::Assistant => app.entries.push(TranscriptEntry::Assistant {
            text: text.to_string(),
        }),
    }
}

fn push_replay_message_entries(
    app: &mut TuiApp,
    msg: &ReplayMessage,
    tool_indices: &mut BTreeMap<String, usize>,
    outgoing_indices: &mut BTreeMap<String, (usize, Value)>,
) {
    match (&msg.role, &msg.content) {
        (MessageRole::User, ReplayContent::Text(t)) => {
            push_replay_text(app, &MessageRole::User, t);
        }
        (MessageRole::Assistant, ReplayContent::Text(t)) => {
            push_replay_text(app, &MessageRole::Assistant, t);
        }
        (MessageRole::User, ReplayContent::Blocks(blocks)) => {
            let mut text_parts = Vec::new();
            for b in blocks {
                match b.get("type").and_then(Value::as_str) {
                    Some("text") => {
                        if let Some(t) = b.get("text").and_then(Value::as_str)
                            && !t.trim_start().starts_with("[meter] ")
                        {
                            if selt_shared::session_inbox::is_session_inbox_prompt_text(t.trim()) {
                                if !text_parts.is_empty() {
                                    push_replay_text(
                                        app,
                                        &MessageRole::User,
                                        &text_parts.join("\n"),
                                    );
                                    text_parts.clear();
                                }
                                push_replay_text(app, &MessageRole::User, t);
                            } else {
                                text_parts.push(t.to_string());
                            }
                        }
                    }
                    Some("tool_result") => {
                        let out = b.get("content").and_then(Value::as_str).unwrap_or("");
                        let is_err = b.get("is_error").and_then(Value::as_bool) == Some(true);
                        let call_id = b.get("tool_use_id").and_then(Value::as_str);
                        if let Some(cid) = call_id
                            && let Some((idx, saved_input)) = outgoing_indices.remove(cid)
                        {
                            if let Some(entry) = app.entries.get_mut(idx) {
                                if is_err {
                                    let entry_id = match entry {
                                        TranscriptEntry::SessionMessage { entry_id, .. } => {
                                            *entry_id
                                        }
                                        _ => 0,
                                    };
                                    *entry = TranscriptEntry::Tool {
                                        entry_id,
                                        call_id: Some(cid.to_string()),
                                        name: "sessions".into(),
                                        path: None,
                                        output: out.to_string(),
                                        ok: false,
                                        expanded: false,
                                    };
                                } else if let Some((new_header, _)) =
                                    crate::engine::format_outgoing_session_message(
                                        &saved_input,
                                        out,
                                    )
                                    && let TranscriptEntry::SessionMessage { header, .. } = entry
                                {
                                    *header = new_header;
                                }
                            }
                            continue;
                        }
                        if let Some(cid) = call_id
                            && let Some(&idx) = tool_indices.get(cid)
                            && let Some(TranscriptEntry::Tool { output, ok, .. }) =
                                app.entries.get_mut(idx)
                        {
                            *output = out.to_string();
                            *ok = !is_err;
                            continue;
                        }
                        let entry_id = app.alloc_entry_id();
                        app.entries.push(TranscriptEntry::Tool {
                            entry_id,
                            call_id: call_id.map(ToString::to_string),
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
                push_replay_text(app, &MessageRole::User, &text_parts.join("\n"));
            }
        }
        (MessageRole::Assistant, ReplayContent::Blocks(blocks)) => {
            let mut text_parts = Vec::new();
            let mut prev_block_was_thinking = false;
            for b in blocks {
                match b.get("type").and_then(Value::as_str) {
                    Some("text") => {
                        if let Some(t) = b.get("text").and_then(Value::as_str)
                            && !t.is_empty()
                            && !t.trim_start().starts_with("[meter] ")
                        {
                            text_parts.push(t.to_string());
                            prev_block_was_thinking = false;
                        }
                    }
                    Some("thinking") => {
                        if let Some(t) = b.get("thinking").and_then(Value::as_str)
                            && !t.is_empty()
                        {
                            let has_signature = b
                                .get("signature")
                                .and_then(Value::as_str)
                                .is_some_and(|s| !s.is_empty());
                            if prev_block_was_thinking
                                && let Some(TranscriptEntry::Thinking { text, .. }) =
                                    app.entries.last_mut()
                            {
                                if has_signature && !text.is_empty() && !text.ends_with('\n') {
                                    text.push_str("\n\n");
                                }
                                text.push_str(t);
                            } else {
                                let entry_id = app.alloc_entry_id();
                                app.entries.push(TranscriptEntry::Thinking {
                                    entry_id,
                                    text: t.to_string(),
                                    expanded: false,
                                    manual_override: false,
                                    streaming: false,
                                });
                            }
                            prev_block_was_thinking = true;
                        }
                    }
                    Some("tool_use") => {
                        prev_block_was_thinking = false;
                        let call_id = b.get("id").and_then(Value::as_str).map(ToString::to_string);
                        let name = b
                            .get("name")
                            .and_then(Value::as_str)
                            .unwrap_or("tool")
                            .to_string();
                        let idx = app.entries.len();
                        let input_val = b.get("input").cloned().unwrap_or(Value::Null);
                        if name == "sessions"
                            && let Some((header, body)) =
                                crate::engine::format_outgoing_session_message(&input_val, "")
                        {
                            if let Some(cid) = call_id.clone() {
                                outgoing_indices.insert(cid, (idx, input_val));
                            }
                            let entry_id = app.alloc_entry_id();
                            app.entries.push(TranscriptEntry::SessionMessage {
                                entry_id,
                                direction: crate::tui::state::SessionMessageDirection::Outgoing,
                                header,
                                body,
                                expanded: false,
                            });
                            continue;
                        }
                        if let Some(cid) = call_id.clone() {
                            tool_indices.insert(cid, idx);
                        }
                        let entry_id = app.alloc_entry_id();
                        app.entries.push(TranscriptEntry::Tool {
                            entry_id,
                            call_id,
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
                push_replay_text(app, &MessageRole::Assistant, &text_parts.join("\n"));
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
            let mut tool_indices = BTreeMap::new();
            let mut outgoing_indices = BTreeMap::new();
            for msg in &replayed.messages {
                push_replay_message_entries(app, msg, &mut tool_indices, &mut outgoing_indices);
            }
            app.estimated_context_tokens = replayed
                .messages
                .iter()
                .map(estimate_message_tokens)
                .sum::<u64>();
            app.session_usage = replayed.combined_usage_totals();
            app.delegated_workers = replayed.delegated_worker_count();
            app.push_system(
                format!(
                    "Resumed session ({} stored messages).",
                    replayed.messages.len()
                ),
                false,
            );
            app.scroll_to_bottom();
        }
        Err(err) => {
            let _ = bundle.quarantine_bad(stamp_ms);
            app.push_system(
                format!("Replay failed ({err}); quarantined bad bundle."),
                true,
            );
            app.scroll_to_bottom();
        }
    }
}

pub fn run_compact_session(app: &mut TuiApp, bundle: &SessionBundle) {
    let mut replayed = match bundle.replay(None) {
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
        let revision = SessionRevisionKind::Prune {
            revision_id: receipt.revision_id,
            targets: receipt.targets,
        };
        if let Err(e) = bundle.append_record(&StoredSessionRecord::Revision {
            storage_seq: next_seq,
            revision: revision.clone(),
        }) {
            app.push_system(format!("(storage failed: {e})"), true);
            return;
        }
        if let Err(e) = apply_revision_in_memory(&mut replayed.messages, next_seq, &revision) {
            app.push_system(format!("(compact failed: {e})"), true);
            return;
        }
        next_seq += 1;
    }

    let mut summarized = false;
    let current_tokens = replayed
        .messages
        .iter()
        .map(estimate_message_tokens)
        .sum::<u64>();
    if let Some(plan) =
        plan_summarization_span(&replayed.messages, app.context_window, current_tokens, true)
    {
        let evicted_chars = (plan.estimated_evicted_tokens as usize).saturating_mul(4);
        let excerpt_budget = (evicted_chars / 3).min(1_200);
        let serialized = if excerpt_budget >= 160 {
            crate::compaction::serialize_for_summary(
                &replayed.messages[..plan.evict_count],
                excerpt_budget,
            )
        } else {
            String::new()
        };
        let summary = if serialized.is_empty() {
            format!(
                "Compacted {} earlier messages (~{} tokens).",
                plan.evict_count, plan.estimated_evicted_tokens
            )
        } else {
            format!(
                "Compacted {} earlier messages (~{} tokens).\n{serialized}",
                plan.evict_count, plan.estimated_evicted_tokens
            )
        };
        let mut msg = build_handoff_message(&summary, &plan.inventory, next_seq);
        if let ReplayContent::Text(ref body) = msg.content {
            msg.tokens = Some(estimate_tokens(body));
        }
        let revision = SessionRevisionKind::Summarize {
            evicted: plan.evict_count,
            message: msg,
        };
        if let Err(e) = bundle.append_record(&StoredSessionRecord::Revision {
            storage_seq: next_seq,
            revision: revision.clone(),
        }) {
            app.push_system(format!("(storage failed: {e})"), true);
            return;
        }
        if let Err(e) = apply_revision_in_memory(&mut replayed.messages, next_seq, &revision) {
            app.push_system(format!("(compact failed: {e})"), true);
            return;
        }
        summarized = true;
    }

    app.estimated_context_tokens = replayed
        .messages
        .iter()
        .map(estimate_message_tokens)
        .sum::<u64>();
    crate::tools::fs_tools::clear_injected_path_rules(None, Some(&app.cwd));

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

#[derive(Default)]
struct BangTailCapture {
    buf: Vec<u8>,
    truncated: bool,
}

impl BangTailCapture {
    fn push(&mut self, chunk: &[u8]) {
        if chunk.len() >= BANG_OUTPUT_CAP_BYTES {
            self.buf.clear();
            self.buf
                .extend_from_slice(&chunk[chunk.len() - BANG_OUTPUT_CAP_BYTES..]);
            self.truncated = true;
            return;
        }
        let combined = self.buf.len().saturating_add(chunk.len());
        if combined > BANG_OUTPUT_CAP_BYTES {
            let drop_n = combined - BANG_OUTPUT_CAP_BYTES;
            self.buf.drain(..drop_n);
            self.truncated = true;
        }
        self.buf.extend_from_slice(chunk);
    }

    fn into_string(self) -> (String, bool) {
        let mut start = 0usize;
        if self.truncated {
            while start < self.buf.len() && (self.buf[start] & 0b1100_0000) == 0b1000_0000 {
                start += 1;
            }
        }
        (
            String::from_utf8_lossy(&self.buf[start..]).into_owned(),
            self.truncated,
        )
    }
}

fn spawn_bang_reader<R: std::io::Read + Send + 'static>(
    mut pipe: R,
    sink: Arc<Mutex<BangTailCapture>>,
) -> std::thread::JoinHandle<()> {
    std::thread::spawn(move || {
        let mut chunk = [0u8; 4096];
        loop {
            match pipe.read(&mut chunk) {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    if let Ok(mut guard) = sink.lock() {
                        guard.push(&chunk[..n]);
                    }
                }
            }
        }
    })
}

fn join_bang_reader(handle: Option<std::thread::JoinHandle<()>>, budget: Duration) {
    let Some(h) = handle else {
        return;
    };
    let deadline = Instant::now() + budget;
    while !h.is_finished() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(10));
    }
    if h.is_finished() {
        let _ = h.join();
    }
}

#[cfg(unix)]
fn kill_bang_process_group(child: &mut Child) {
    let pid = child.id();
    if pid > 1 {
        let _ = selt_shared::kill_process_group(pid, true);
    }
    let _ = child.kill();
}

#[cfg(not(unix))]
fn kill_bang_process_group(child: &mut Child) {
    let _ = child.kill();
}

pub fn run_bang_command_blocking(cmd: &str, cwd: &Path, cancel: &AtomicBool) -> (bool, String) {
    let mut builder = Command::new("/bin/sh");
    builder
        .arg("-c")
        .arg(cmd)
        .current_dir(cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .env_clear();
    for (k, v) in std::env::vars() {
        if !crate::tools::is_stripped_child_env_key(&k) {
            builder.env(k, v);
        }
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt as _;
        builder.process_group(0);
    }
    let mut child = match builder.spawn() {
        Ok(c) => c,
        Err(err) => return (false, format!("failed to run `{cmd}`: {err}")),
    };
    let stdout_cap = Arc::new(Mutex::new(BangTailCapture::default()));
    let stderr_cap = Arc::new(Mutex::new(BangTailCapture::default()));
    let stdout_handle = child
        .stdout
        .take()
        .map(|pipe| spawn_bang_reader(pipe, Arc::clone(&stdout_cap)));
    let stderr_handle = child
        .stderr
        .take()
        .map(|pipe| spawn_bang_reader(pipe, Arc::clone(&stderr_cap)));
    let status = loop {
        if cancel.load(Ordering::Relaxed) {
            kill_bang_process_group(&mut child);
            let _ = child.wait();
            join_bang_reader(stdout_handle, Duration::from_millis(250));
            join_bang_reader(stderr_handle, Duration::from_millis(250));
            return (false, "[command cancelled]".to_string());
        }
        match child.try_wait() {
            Ok(Some(st)) => break Ok(st),
            Ok(None) => std::thread::sleep(Duration::from_millis(20)),
            Err(e) => {
                kill_bang_process_group(&mut child);
                let _ = child.wait();
                break Err(e);
            }
        }
    };
    join_bang_reader(stdout_handle, Duration::from_millis(1_500));
    join_bang_reader(stderr_handle, Duration::from_millis(1_500));
    let (stdout_str, stdout_trunc) = stdout_cap
        .lock()
        .map(|mut g| std::mem::take(&mut *g))
        .unwrap_or_default()
        .into_string();
    let (stderr_str, stderr_trunc) = stderr_cap
        .lock()
        .map(|mut g| std::mem::take(&mut *g))
        .unwrap_or_default()
        .into_string();
    let (ok, mut output) = match status {
        Ok(st) => {
            let mut combined = stdout_str;
            if !stderr_str.is_empty() {
                if !combined.is_empty() && !combined.ends_with('\n') {
                    combined.push('\n');
                }
                combined.push_str(&stderr_str);
            }
            if combined.trim().is_empty() {
                combined = format!("exit {}", st.code().unwrap_or(-1));
            }
            (st.success(), combined)
        }
        Err(err) => (false, format!("failed to run `{cmd}`: {err}")),
    };
    let mut was_truncated = stdout_trunc || stderr_trunc;
    if output.len() > BANG_OUTPUT_CAP_BYTES {
        let mut start = output.len() - BANG_OUTPUT_CAP_BYTES;
        while start < output.len() && !output.is_char_boundary(start) {
            start += 1;
        }
        output = output[start..].to_string();
        was_truncated = true;
    }
    if was_truncated {
        output = format!("[truncated]\n{output}");
    }
    (ok, output)
}

pub fn persist_bang_to_session(
    bundle: &SessionBundle,
    command: &str,
    output: &str,
) -> Result<(), String> {
    let last_seq = bundle.last_storage_seq()?;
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

pub fn format_doctor(
    d: &FrontMatterDiagnostics,
    project_root: &Path,
    mcp_reports: &[McpServerReport],
) -> String {
    let indexed = d.skills_discovered.saturating_sub(d.skills_omitted);
    let failures: Vec<&McpServerReport> = mcp_reports
        .iter()
        .filter(|s| s.state != McpServerState::Connected)
        .collect();
    let fail_line = if mcp_reports.is_empty() {
        "MCP connection failures: 0 (no connection results)".to_string()
    } else {
        format!("MCP connection failures: {}", failures.len())
    };
    let mut lines = vec![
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
        fail_line,
    ];
    for s in failures {
        lines.push(format!(
            "  {}: {:?} ({})",
            s.name,
            s.state,
            s.error_code.as_deref().unwrap_or("unknown")
        ));
    }
    lines.join("\n")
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

        let custom_perm = root.join("desktop-perms.json");
        assert_eq!(
            project_permissions_path_with_env(&root, Some(custom_perm.as_os_str())),
            custom_perm
        );
        assert_eq!(
            project_permissions_path_with_env(&root, None),
            root.join(".selt").join("permissions.json")
        );

        let bundle = SessionBundle::new(root.join("sess"));
        persist_bang_to_session(&bundle, "echo hi", "hi\n").unwrap();
        let rep = bundle.replay(None).unwrap();
        assert_eq!(rep.messages.len(), 1);
        assert!(matches!(
            &rep.messages[0].content,
            ReplayContent::Text(s) if s.contains("<local-shell-command>\necho hi\n</local-shell-command>")
        ));

        // Bounded bang capture truncates large output safely without OOM.
        let cancel = AtomicBool::new(false);
        let (ok, out) = run_bang_command_blocking(
            "i=0; while [ $i -lt 500 ]; do printf '0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef\\n'; i=$((i+1)); done",
            &root,
            &cancel,
        );
        assert!(ok);
        assert!(out.starts_with("[truncated]\n"));
        assert!(out.len() <= BANG_OUTPUT_CAP_BYTES + 32);
    }

    #[test]
    fn run_compact_session_clears_injected_path_rules_for_cwd() {
        use crate::tools::ToolContext;
        use crate::tools::fs_tools::run_read_file;
        use crate::tui::state::TuiSessionConfig;

        let root = temp_dir("compact-path-rules");
        fs::create_dir_all(root.join("src")).unwrap();
        let skill_dir = root.join(".agents/skills/rs-rule");
        fs::create_dir_all(&skill_dir).unwrap();
        fs::write(
            skill_dir.join("SKILL.md"),
            "---\nname: rs-rule\npaths: [\"src/**/*.rs\"]\n---\nCOMPACT_RULE_BODY",
        )
        .unwrap();
        fs::write(root.join("src/lib.rs"), "pub fn ok() {}\n").unwrap();

        let skills = crate::skills::scan_skills(&[root.join(".agents/skills")]).skills;
        let ctx = ToolContext {
            cwd: root.clone(),
            allow_paths: std::collections::BTreeSet::new(),
            protected_paths: std::collections::BTreeSet::new(),
            skills,
            permission_mode: AgentPermissionMode::Always,
            permission_rules: Default::default(),
            cancel: Arc::new(AtomicBool::new(false)),
            approve_bash: None,
            subagent_claims_ctx: None,
            sessions_root: None,
            current_session_id: Some("sess-compact-rules".to_string()),
            provider: None,
            worldline_candidate: false,
            project_key: None,
            memory_root: None,
        };

        let first = run_read_file(&ctx, &serde_json::json!({ "path": "src/lib.rs" }));
        assert!(first.content.contains("COMPACT_RULE_BODY"));
        let second = run_read_file(&ctx, &serde_json::json!({ "path": "src/lib.rs" }));
        assert!(!second.content.contains("COMPACT_RULE_BODY"));

        let bundle = SessionBundle::new(root.join("sess"));
        bundle
            .append_record(&StoredSessionRecord::Message {
                storage_seq: 1,
                message: ReplayMessage {
                    role: MessageRole::User,
                    content: ReplayContent::Text("hello".to_string()),
                    sseq: 1,
                    tokens: Some(10),
                },
            })
            .unwrap();
        let mut app = TuiApp::new(TuiSessionConfig {
            provider: None,
            model: "test-model".to_string(),
            cwd: root.clone(),
            effort: EffortLevel::Medium,
            context_window: 100_000,
            permission_mode: AgentPermissionMode::Always,
            plan_mode: false,
            diagnostics: FrontMatterDiagnostics {
                skills_discovered: 0,
                skills_omitted: 0,
                scan_capped: false,
                user_instructions: crate::front_matter::InstructionLoad::NotLoaded,
                project_instructions: crate::front_matter::InstructionLoad::NotLoaded,
            },
            skills: Vec::new(),
        });
        run_compact_session(&mut app, &bundle);

        let third = run_read_file(&ctx, &serde_json::json!({ "path": "src/lib.rs" }));
        assert!(third.content.contains("COMPACT_RULE_BODY"));

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn run_compact_session_updates_tokens_in_memory_and_serializes_handoff() {
        use crate::tui::state::TuiSessionConfig;

        let root = temp_dir("compact-in-memory");
        let bundle = SessionBundle::new(root.join("sess"));
        for i in 0u64..12 {
            let seq = i + 1;
            let text = format!("turn {i} marker_{i} {}", "word ".repeat(80));
            bundle
                .append_record(&StoredSessionRecord::Message {
                    storage_seq: seq,
                    message: ReplayMessage {
                        role: if i % 2 == 0 {
                            MessageRole::User
                        } else {
                            MessageRole::Assistant
                        },
                        content: ReplayContent::Text(text.clone()),
                        sseq: seq,
                        tokens: Some(estimate_tokens(&text)),
                    },
                })
                .unwrap();
        }
        let mut app = TuiApp::new(TuiSessionConfig {
            provider: None,
            model: "test-model".to_string(),
            cwd: root.clone(),
            effort: EffortLevel::Medium,
            context_window: 1_200,
            permission_mode: AgentPermissionMode::Always,
            plan_mode: false,
            diagnostics: FrontMatterDiagnostics {
                skills_discovered: 0,
                skills_omitted: 0,
                scan_capped: false,
                user_instructions: crate::front_matter::InstructionLoad::NotLoaded,
                project_instructions: crate::front_matter::InstructionLoad::NotLoaded,
            },
            skills: Vec::new(),
        });
        let initial_tokens = bundle
            .replay(None)
            .unwrap()
            .messages
            .iter()
            .map(estimate_message_tokens)
            .sum::<u64>();
        app.estimated_context_tokens = initial_tokens;

        run_compact_session(&mut app, &bundle);

        let after = bundle.replay(None).unwrap();
        let disk_tokens = after
            .messages
            .iter()
            .map(estimate_message_tokens)
            .sum::<u64>();
        assert_eq!(app.estimated_context_tokens, disk_tokens);
        assert!(disk_tokens < initial_tokens);
        if let Some(first) = after.messages.first()
            && let ReplayContent::Text(ref body) = first.content
        {
            assert!(
                body.contains("marker_0"),
                "expected serialized excerpt in handoff: {body}"
            );
        } else {
            panic!("expected compacted handoff message");
        }

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn ensure_route_settings_persisted_is_idempotent_and_resumes_model() {
        use crate::tui::state::TuiSessionConfig;

        let root = temp_dir("ensure-route-settings");
        let bundle = SessionBundle::new(root.join("sess"));

        ensure_route_settings_persisted(
            &bundle,
            Some(ProviderId::OpenAi),
            "gpt-6.2-sol",
            EffortLevel::High,
        )
        .unwrap();
        let after_first = bundle.replay(None).unwrap();
        assert_eq!(after_first.model.as_deref(), Some("openai/gpt-6.2-sol"));
        assert_eq!(after_first.effort.as_deref(), Some("high"));
        assert_eq!(after_first.last_seq, 1);

        ensure_route_settings_persisted(
            &bundle,
            Some(ProviderId::OpenAi),
            "gpt-6.2-sol",
            EffortLevel::High,
        )
        .unwrap();
        let after_repeat = bundle.replay(None).unwrap();
        assert_eq!(after_repeat.last_seq, 1);

        ensure_route_settings_persisted(
            &bundle,
            Some(ProviderId::Anthropic),
            "claude-sonnet-4-6",
            EffortLevel::Low,
        )
        .unwrap();
        let after_switch = bundle.replay(None).unwrap();
        assert_eq!(
            after_switch.model.as_deref(),
            Some("anthropic/claude-sonnet-4-6")
        );
        assert_eq!(after_switch.effort.as_deref(), Some("low"));
        assert_eq!(after_switch.last_seq, 2);

        let mut resumed = TuiApp::new(TuiSessionConfig {
            provider: Some(ProviderId::OpenAi),
            model: "default-other-model".to_string(),
            cwd: root.clone(),
            effort: EffortLevel::Medium,
            context_window: 100_000,
            permission_mode: AgentPermissionMode::Always,
            plan_mode: false,
            diagnostics: FrontMatterDiagnostics {
                skills_discovered: 0,
                skills_omitted: 0,
                scan_capped: false,
                user_instructions: crate::front_matter::InstructionLoad::NotLoaded,
                project_instructions: crate::front_matter::InstructionLoad::NotLoaded,
            },
            skills: Vec::new(),
        });
        apply_resume_session(&mut resumed, &bundle, 42);
        assert_eq!(resumed.provider, Some(ProviderId::Anthropic));
        assert_eq!(resumed.model, "claude-sonnet-4-6");
        assert_eq!(resumed.effort, EffortLevel::Low);

        let _ = fs::remove_dir_all(&root);
    }
}
