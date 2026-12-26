//! Canonical JSONL sidecar event writer compatible with `selt-runtime::sidecar::SidecarTailer`.

use std::fs::{self, OpenOptions};
use std::io::Write as _;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use serde_json::{Value, json};

/// Appends sequenced, generation-fenced JSONL sidecar events for `SELT_EVENTS_DIR/<terminal_id>.jsonl`.
#[derive(Debug)]
pub struct SidecarWriter {
    events_dir: Option<PathBuf>,
    terminal_id: Option<String>,
    generation: u64,
    seq: AtomicU64,
}

impl SidecarWriter {
    pub fn new(events_dir: Option<PathBuf>, terminal_id: Option<String>, generation: u64) -> Self {
        Self {
            events_dir,
            terminal_id,
            generation,
            seq: AtomicU64::new(0),
        }
    }

    pub fn noop() -> Self {
        Self::new(None, None, 1)
    }

    pub fn sidecar_path(&self) -> Option<PathBuf> {
        let dir = self.events_dir.as_ref()?;
        let id = self.terminal_id.as_deref().filter(|s| !s.is_empty())?;
        Some(dir.join(format!("{id}.jsonl")))
    }

    fn emit(&self, mut obj: serde_json::Map<String, Value>) {
        let Some(path) = self.sidecar_path() else {
            return;
        };
        let Some(parent) = path.parent() else {
            return;
        };
        if fs::create_dir_all(parent).is_err() {
            return;
        }
        let seq = self.seq.fetch_add(1, Ordering::Relaxed) + 1;
        obj.insert("generation".into(), json!(self.generation));
        obj.insert("producerPid".into(), json!(std::process::id()));
        obj.insert("seq".into(), json!(seq));

        let Ok(mut line) = serde_json::to_string(&Value::Object(obj)) else {
            return;
        };
        line.push('\n');

        // Ephemeral live IPC between `selt-agent` and `SidecarTailer`: POSIX `write` is
        // immediately visible through the unified kernel page cache, so omit `sync_data`
        // to avoid an SSD journal commit on every single sidecar event.
        if let Ok(mut file) = OpenOptions::new().create(true).append(true).open(&path) {
            let _ = file.write_all(line.as_bytes());
        }
    }

    pub fn emit_agent_start(&self, run_id: &str) {
        let mut obj = serde_json::Map::new();
        obj.insert("type".into(), json!("agent_start"));
        obj.insert("runId".into(), json!(run_id));
        self.emit(obj);
    }

    pub fn emit_tool_start(&self, name: &str, path: Option<&str>) {
        let mut obj = serde_json::Map::new();
        obj.insert("type".into(), json!("tool_start"));
        obj.insert("name".into(), json!(name));
        if let Some(p) = path {
            obj.insert("path".into(), json!(p));
        }
        self.emit(obj);
    }

    /// Must only be called strictly AFTER `tool_result` has been persisted to `SessionBundle`.
    pub fn emit_tool_end(&self, name: &str, ok: bool, path: Option<&str>, entry_id: Option<u64>) {
        let mut obj = serde_json::Map::new();
        obj.insert("type".into(), json!("tool_end"));
        obj.insert("name".into(), json!(name));
        obj.insert("ok".into(), json!(ok));
        if let Some(p) = path {
            obj.insert("path".into(), json!(p));
        }
        if let Some(seq) = entry_id {
            obj.insert("entryId".into(), json!(seq));
        }
        self.emit(obj);
    }

    pub fn emit_agent_settled(&self, outcome: &str, critical_class: Option<&str>) {
        self.emit_agent_settled_with_error(outcome, critical_class, None);
    }

    pub fn emit_agent_settled_with_error(
        &self,
        outcome: &str,
        critical_class: Option<&str>,
        error: Option<&str>,
    ) {
        const MAX_SETTLED_ERROR_CHARS: usize = 512;
        let mut obj = serde_json::Map::new();
        obj.insert("type".into(), json!("agent_settled"));
        obj.insert("outcome".into(), json!(outcome));
        if let Some(cls) = critical_class {
            obj.insert("criticalClass".into(), json!(cls));
        }
        if let Some(err) = error.map(str::trim).filter(|s| !s.is_empty()) {
            let single_line: String = err.split_whitespace().collect::<Vec<_>>().join(" ");
            let bounded: String = single_line.chars().take(MAX_SETTLED_ERROR_CHARS).collect();
            if !bounded.is_empty() {
                obj.insert("error".into(), json!(bounded));
            }
        }
        self.emit(obj);
    }

    pub fn emit_intervention_requested(
        &self,
        request_id: &str,
        summary: &str,
        choices: &[&str],
        resolvable_remotely: bool,
    ) {
        let mut obj = serde_json::Map::new();
        obj.insert("type".into(), json!("intervention_requested"));
        obj.insert("kind".into(), json!("permission"));
        obj.insert("requestId".into(), json!(request_id));
        obj.insert("promptSummary".into(), json!(summary));
        obj.insert("choices".into(), json!(choices));
        obj.insert("resolvableRemotely".into(), json!(resolvable_remotely));
        self.emit(obj);
    }

    pub fn emit_intervention_resolved(&self, request_id: &str) {
        let mut obj = serde_json::Map::new();
        obj.insert("type".into(), json!("intervention_resolved"));
        obj.insert("requestId".into(), json!(request_id));
        self.emit(obj);
    }

    pub fn emit_subagent_spawn(&self, run_id: &str, task_file: &str, user_requested: bool) {
        let mut obj = serde_json::Map::new();
        obj.insert("type".into(), json!("subagent_spawn"));
        obj.insert("runId".into(), json!(run_id));
        obj.insert("taskFile".into(), json!(task_file));
        obj.insert("userRequested".into(), json!(user_requested));
        self.emit(obj);
    }

    pub fn emit_subagent_cancel(&self, run_id: &str) {
        let mut obj = serde_json::Map::new();
        obj.insert("type".into(), json!("subagent_cancel"));
        obj.insert("runId".into(), json!(run_id));
        self.emit(obj);
    }

    pub fn emit_session_ready(&self, session_id: &str, model: &str) {
        let mut obj = serde_json::Map::new();
        obj.insert("type".into(), json!("session_ready"));
        obj.insert("sessionId".into(), json!(session_id));
        obj.insert("model".into(), json!(model));
        self.emit(obj);
    }

    pub fn emit_session_title(&self, title: &str, custom: bool) {
        let mut obj = serde_json::Map::new();
        obj.insert("type".into(), json!("session_title"));
        obj.insert("title".into(), json!(title));
        obj.insert("custom".into(), json!(custom));
        self.emit(obj);
    }

    pub fn emit_plan(&self, text: &str) {
        let trimmed = text.trim();
        if trimmed.is_empty() {
            return;
        }
        let mut obj = serde_json::Map::new();
        obj.insert("type".into(), json!("plan"));
        obj.insert("text".into(), json!(trimmed));
        self.emit(obj);
    }

    pub fn emit_agent_settings(
        &self,
        model: Option<&str>,
        thinking_level: Option<&str>,
        usage: Option<&str>,
        permissions: Option<&str>,
    ) {
        self.emit_agent_settings_with_usage(model, thinking_level, usage, None, permissions);
    }

    pub fn emit_agent_settings_with_usage(
        &self,
        model: Option<&str>,
        thinking_level: Option<&str>,
        usage: Option<&str>,
        usage_totals: Option<&selt_shared::usage::UsageTotals>,
        permissions: Option<&str>,
    ) {
        let mut obj = serde_json::Map::new();
        obj.insert("type".into(), json!("agent_settings"));
        if let Some(m) = model {
            obj.insert("model".into(), json!(m));
        }
        if let Some(t) = thinking_level {
            obj.insert("thinkingLevel".into(), json!(t));
        }
        if let Some(u) = usage {
            obj.insert("usage".into(), json!(u));
        }
        if let Some(totals) = usage_totals
            && !totals.is_empty()
            && let Ok(val) = serde_json::to_value(totals)
        {
            obj.insert("usageTotals".into(), val);
        }
        if let Some(p) = permissions {
            obj.insert("permissions".into(), json!(p));
        }
        self.emit(obj);
    }
}
