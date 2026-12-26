//! Structured Trace v2 turn records, manifest index, and retention pruning.
//!
//! 1:1 port of `v0.1.80:agent-core/trace/{schema.ts, records.ts, runtime.ts}`.

use std::fs;
use std::path::{Path, PathBuf};

use selt_shared::durable_write::atomic_write_no_sync;
use serde::{Deserialize, Serialize};

use crate::rates::TraceCostResult;

pub const TRACE_SCHEMA_VERSION: u32 = 2;
pub const DEFAULT_TRACE_RETENTION_CAP: usize = 32;
pub const DEFAULT_TRACE_MAX_RECORD_BYTES: usize = 256 * 1024;
pub const MANIFEST_FILE: &str = "trace-manifest.json";
pub const INDEX_FILE: &str = "trace-index.json";
pub const MAX_STRING_CHARS: usize = 16_384;
pub const MAX_TOOL_OUTCOMES: usize = 256;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TraceToolOutcome {
    pub name: String,
    pub ok: bool,
    pub exit_code: Option<i32>,
    pub output_preview: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TraceRecord {
    pub schema_version: u32,
    pub turn: u64,
    pub session_id: String,
    pub provider: String,
    pub model: String,
    pub settled: bool,
    pub disposition: String,
    pub finish_reason: Option<String>,
    pub prompt_preview: String,
    pub response_preview: String,
    pub input_tokens: u64,
    pub output_tokens: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_tokens: Option<u64>,
    pub cache_read_tokens: u64,
    pub cache_write_tokens: u64,
    pub cost: Option<TraceCostResult>,
    pub tools: Vec<TraceToolOutcome>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_duration_ms: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TraceManifestEntry {
    pub turn: u64,
    pub file: String,
    pub model: String,
    pub settled: bool,
    pub disposition: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TraceManifest {
    pub schema_version: u32,
    pub retention_cap: usize,
    pub entries: Vec<TraceManifestEntry>,
}

fn clamp_chars(s: &str, max_chars: usize) -> String {
    if s.chars().count() <= max_chars {
        return s.to_string();
    }
    let end = s
        .char_indices()
        .nth(max_chars)
        .map_or(s.len(), |(idx, _)| idx);
    format!("{}…", &s[..end])
}

fn normalize_record(record: &TraceRecord, max_str: usize) -> TraceRecord {
    let mut out = record.clone();
    out.schema_version = TRACE_SCHEMA_VERSION;
    out.prompt_preview = clamp_chars(&out.prompt_preview, max_str);
    out.response_preview = clamp_chars(&out.response_preview, max_str);
    out.tools.truncate(MAX_TOOL_OUTCOMES);
    for t in &mut out.tools {
        t.output_preview = clamp_chars(&t.output_preview, max_str.min(4_096));
    }
    out
}

pub struct TraceWriter {
    dir: PathBuf,
    retention_cap: usize,
}

impl TraceWriter {
    pub fn new(dir: PathBuf, retention_cap: usize) -> Self {
        Self {
            dir,
            retention_cap: retention_cap.max(1),
        }
    }

    pub fn load_manifest(dir: &Path) -> Result<Option<TraceManifest>, String> {
        let path = dir.join(MANIFEST_FILE);
        let raw = match fs::read_to_string(&path) {
            Ok(s) => s,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(format!("read trace manifest: {e}")),
        };
        serde_json::from_str(&raw)
            .map(Some)
            .map_err(|e| format!("parse trace manifest: {e}"))
    }

    /// Return the highest recorded trace turn number in `dir`, or `0` if none exist,
    /// so resumed sessions continue numbering monotonically instead of overwriting `turn-0001.json`.
    pub fn last_recorded_turn(dir: &Path) -> u64 {
        if let Ok(Some(manifest)) = Self::load_manifest(dir)
            && let Some(max_turn) = manifest.entries.iter().map(|e| e.turn).max()
        {
            return max_turn;
        }
        let Ok(entries) = fs::read_dir(dir) else {
            return 0;
        };
        entries
            .flatten()
            .filter_map(|e| {
                let name = e.file_name();
                let s = name.to_str()?;
                let digits = s.strip_prefix("turn-")?.strip_suffix(".json")?;
                digits.parse::<u64>().ok()
            })
            .max()
            .unwrap_or(0)
    }

    fn rebuild_manifest(dir: &Path, retention_cap: usize) -> TraceManifest {
        let mut entries = Vec::new();
        if let Ok(rd) = fs::read_dir(dir) {
            for ent in rd.flatten() {
                let name = ent.file_name();
                let Some(file_name) = name.to_str() else {
                    continue;
                };
                if !file_name.starts_with("turn-") || !file_name.ends_with(".json") {
                    continue;
                }
                let Ok(raw) = fs::read_to_string(ent.path()) else {
                    continue;
                };
                if let Ok(rec) = serde_json::from_str::<TraceRecord>(&raw) {
                    entries.push(TraceManifestEntry {
                        turn: rec.turn,
                        file: file_name.to_string(),
                        model: rec.model,
                        settled: rec.settled,
                        disposition: rec.disposition,
                        duration_ms: rec.duration_ms,
                    });
                }
            }
        }
        entries.sort_by_key(|e| e.turn);
        TraceManifest {
            schema_version: TRACE_SCHEMA_VERSION,
            retention_cap,
            entries,
        }
    }

    pub fn write_turn(&mut self, record: &TraceRecord) -> Result<PathBuf, String> {
        fs::create_dir_all(&self.dir).map_err(|e| format!("create trace dir: {e}"))?;

        let mut normalized = normalize_record(record, MAX_STRING_CHARS);
        let mut bytes =
            serde_json::to_vec(&normalized).map_err(|e| format!("serialize trace record: {e}"))?;
        if bytes.len() > DEFAULT_TRACE_MAX_RECORD_BYTES {
            normalized = normalize_record(&normalized, 1_024);
            bytes = serde_json::to_vec(&normalized)
                .map_err(|e| format!("serialize bounded trace record: {e}"))?;
        }
        if bytes.len() > DEFAULT_TRACE_MAX_RECORD_BYTES {
            return Err("trace record exceeded max record byte cap".to_string());
        }

        let file_name = format!("turn-{:04}.json", normalized.turn);
        let turn_path = self.dir.join(&file_name);
        atomic_write_no_sync(&turn_path, &bytes).map_err(|e| format!("write trace turn: {e}"))?;

        let mut manifest = match Self::load_manifest(&self.dir) {
            Ok(Some(m)) => m,
            Ok(None) => TraceManifest {
                schema_version: TRACE_SCHEMA_VERSION,
                retention_cap: self.retention_cap,
                entries: Vec::new(),
            },
            Err(_) => Self::rebuild_manifest(&self.dir, self.retention_cap),
        };
        manifest.retention_cap = self.retention_cap;
        manifest.entries.retain(|e| e.turn != normalized.turn);
        manifest.entries.push(TraceManifestEntry {
            turn: normalized.turn,
            file: file_name,
            model: normalized.model.clone(),
            settled: normalized.settled,
            disposition: normalized.disposition.clone(),
            duration_ms: normalized.duration_ms,
        });
        manifest.entries.sort_by_key(|e| e.turn);

        while manifest.entries.len() > self.retention_cap {
            let evicted = manifest.entries.remove(0);
            let _ = fs::remove_file(self.dir.join(evicted.file));
        }

        let manifest_bytes =
            serde_json::to_vec(&manifest).map_err(|e| format!("serialize trace manifest: {e}"))?;
        atomic_write_no_sync(&self.dir.join(MANIFEST_FILE), &manifest_bytes)
            .map_err(|e| format!("write trace manifest: {e}"))?;
        let index_json = serde_json::json!({
            "schemaVersion": TRACE_SCHEMA_VERSION,
            "sessionId": normalized.session_id,
            "turnCount": manifest.entries.len(),
            "lastTurn": normalized.turn,
            "lastDisposition": normalized.disposition,
            "entries": manifest.entries,
        });
        if let Ok(index_bytes) = serde_json::to_vec(&index_json) {
            let _ = atomic_write_no_sync(&self.dir.join(INDEX_FILE), &index_bytes);
        }
        Ok(turn_path)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use uuid::Uuid;

    fn sample_record(turn: u64, prompt: String) -> TraceRecord {
        TraceRecord {
            schema_version: TRACE_SCHEMA_VERSION,
            turn,
            session_id: "sess-1".into(),
            provider: "anthropic".into(),
            model: "claude-sonnet-4-6".into(),
            settled: true,
            disposition: "settled".into(),
            finish_reason: Some("end_turn".into()),
            prompt_preview: prompt,
            response_preview: "done".into(),
            input_tokens: 100,
            output_tokens: 20,
            reasoning_tokens: None,
            cache_read_tokens: 0,
            cache_write_tokens: 0,
            cost: None,
            tools: Vec::new(),
            duration_ms: None,
            model_duration_ms: None,
        }
    }

    #[test]
    fn clamps_oversized_fields_and_enforces_retention_cap() {
        let dir = std::env::temp_dir().join(format!("selt-trace-{}", Uuid::new_v4()));
        let mut writer = TraceWriter::new(dir.clone(), 3);

        let huge_prompt = "x".repeat(MAX_STRING_CHARS + 500);
        for turn in 1..=5 {
            writer
                .write_turn(&sample_record(turn, huge_prompt.clone()))
                .unwrap();
        }

        let manifest = TraceWriter::load_manifest(&dir).unwrap().unwrap();
        let turns: Vec<u64> = manifest.entries.iter().map(|e| e.turn).collect();
        assert_eq!(turns, vec![3, 4, 5]);
        assert!(!dir.join("turn-0001.json").exists());
        assert!(!dir.join("turn-0002.json").exists());
        assert!(dir.join("turn-0005.json").exists());

        let saved: TraceRecord =
            serde_json::from_str(&fs::read_to_string(dir.join("turn-0005.json")).unwrap()).unwrap();
        assert!(saved.prompt_preview.chars().count() <= MAX_STRING_CHARS + 1);
        assert_eq!(TraceWriter::last_recorded_turn(&dir), 5);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn write_turn_recovers_from_zero_byte_manifest() {
        let dir = std::env::temp_dir().join(format!("selt-trace-heal-{}", Uuid::new_v4()));
        let mut writer = TraceWriter::new(dir.clone(), 2);
        writer.write_turn(&sample_record(1, "a".into())).unwrap();
        writer.write_turn(&sample_record(2, "b".into())).unwrap();
        // Simulate power-loss 0-byte truncation of trace-manifest.json.
        fs::write(dir.join(MANIFEST_FILE), b"").unwrap();
        writer.write_turn(&sample_record(3, "c".into())).unwrap();
        let manifest = TraceWriter::load_manifest(&dir).unwrap().unwrap();
        let turns: Vec<u64> = manifest.entries.iter().map(|e| e.turn).collect();
        assert_eq!(turns, vec![2, 3]);
        assert!(!dir.join("turn-0001.json").exists());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn durations_serialize_to_turn_manifest_and_index() {
        let dir = std::env::temp_dir().join(format!("selt-trace-dur-{}", Uuid::new_v4()));
        let mut writer = TraceWriter::new(dir.clone(), 4);
        let mut rec = sample_record(1, "hi".into());
        rec.duration_ms = Some(1_234);
        rec.model_duration_ms = Some(1_000);
        rec.tools = vec![TraceToolOutcome {
            name: "read_file".into(),
            ok: true,
            exit_code: None,
            output_preview: "done".into(),
            duration_ms: Some(42),
        }];
        writer.write_turn(&rec).unwrap();

        let turn_raw = fs::read_to_string(dir.join("turn-0001.json")).unwrap();
        let turn_json: serde_json::Value = serde_json::from_str(&turn_raw).unwrap();
        assert_eq!(turn_json["durationMs"], 1_234);
        assert_eq!(turn_json["modelDurationMs"], 1_000);
        assert_eq!(turn_json["tools"][0]["durationMs"], 42);

        let manifest_raw = fs::read_to_string(dir.join(MANIFEST_FILE)).unwrap();
        let manifest_json: serde_json::Value = serde_json::from_str(&manifest_raw).unwrap();
        assert_eq!(manifest_json["entries"][0]["durationMs"], 1_234);
        let manifest = TraceWriter::load_manifest(&dir).unwrap().unwrap();
        assert_eq!(manifest.entries[0].duration_ms, Some(1_234));

        let index_raw = fs::read_to_string(dir.join(INDEX_FILE)).unwrap();
        let index_json: serde_json::Value = serde_json::from_str(&index_raw).unwrap();
        assert_eq!(index_json["entries"][0]["durationMs"], 1_234);

        let saved: TraceRecord = serde_json::from_str(&turn_raw).unwrap();
        assert_eq!(saved.duration_ms, Some(1_234));
        assert_eq!(saved.model_duration_ms, Some(1_000));
        assert_eq!(saved.tools[0].duration_ms, Some(42));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn legacy_trace_json_without_durations_deserializes_as_none() {
        let legacy_record = r#"{
            "schemaVersion": 2, "turn": 7, "sessionId": "s", "provider": "anthropic",
            "model": "m", "settled": true, "disposition": "settled", "finishReason": null,
            "promptPreview": "p", "responsePreview": "r", "inputTokens": 1,
            "outputTokens": 2, "cacheReadTokens": 0, "cacheWriteTokens": 0, "cost": null,
            "tools": [{"name": "read_file", "ok": true, "exitCode": null, "outputPreview": "x"}]
        }"#;
        let rec: TraceRecord = serde_json::from_str(legacy_record).unwrap();
        assert_eq!(rec.duration_ms, None);
        assert_eq!(rec.model_duration_ms, None);
        assert_eq!(rec.reasoning_tokens, None);
        assert_eq!(rec.tools[0].duration_ms, None);

        let legacy_entry = r#"{
            "turn": 7, "file": "turn-0007.json", "model": "m", "settled": true,
            "disposition": "settled"
        }"#;
        let entry: TraceManifestEntry = serde_json::from_str(legacy_entry).unwrap();
        assert_eq!(entry.duration_ms, None);

        // Round-trip with `None` omits the fields entirely.
        let serialized = serde_json::to_string(&rec).unwrap();
        assert!(!serialized.contains("durationMs"));
        assert!(!serialized.contains("modelDurationMs"));
        assert!(!serialized.contains("reasoningTokens"));
    }
}
