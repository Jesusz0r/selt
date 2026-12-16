//! Canonical JSONL sidecar tailer for `SELT_EVENTS_DIR/<terminal_id>.jsonl`.
//!
//! Reads appended event lines incrementally without blocking the UI thread,
//! preserves partial line remainders across reads, and enforces per-terminal
//! generation fences so stale events from previous processes never leak.

use std::collections::BTreeMap;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::PathBuf;

use serde_json::Value;

const MAX_READ_BYTES_PER_POLL: usize = 256 * 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SidecarEventKind {
    AgentStart {
        run_id: Option<String>,
    },
    AgentSettled {
        outcome: Option<String>,
    },
    ToolStart {
        name: String,
        path: Option<String>,
    },
    ToolEnd {
        name: String,
        ok: bool,
        path: Option<String>,
    },
    AdmissionWait {
        reason: String,
    },
    PermissionRequest {
        reason: String,
    },
    InterventionRequested {
        request_id: String,
        reason: String,
    },
    InterventionResolved {
        request_id: String,
    },
    SubagentSpawn {
        run_id: String,
        task_file: String,
        user_requested: bool,
    },
    SubagentCancel {
        run_id: String,
    },
    Plan {
        text: String,
    },
    AgentSettings {
        model: Option<String>,
        thinking_level: Option<String>,
        usage: Option<String>,
    },
    SessionReady {
        session_id: Option<String>,
    },
    Unknown(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SidecarEvent {
    pub terminal_id: String,
    pub generation: u64,
    pub kind: SidecarEventKind,
}

#[derive(Default)]
struct TailCursor {
    generation: u64,
    offset: u64,
    partial: Vec<u8>,
}

pub struct SidecarTailer {
    events_dir: Option<PathBuf>,
    cursors: BTreeMap<String, TailCursor>,
}

impl SidecarTailer {
    pub fn new(events_dir: Option<PathBuf>) -> Self {
        Self {
            events_dir,
            cursors: BTreeMap::new(),
        }
    }

    pub fn events_dir(&self) -> Option<&PathBuf> {
        self.events_dir.as_ref()
    }

    /// Remove any leftover `<terminal_id>.jsonl` from a prior app run before spawning a new PTY
    /// so stale un-settled `agent_start`/`tool_start` lines can never replay as `Working`.
    pub fn prepare_terminal_file(&self, terminal_id: &str) {
        if let Some(dir) = &self.events_dir {
            let path = dir.join(format!("{terminal_id}.jsonl"));
            let _ = std::fs::remove_file(path);
        }
    }

    pub fn register_terminal(&mut self, terminal_id: &str, generation: u64) {
        self.cursors.insert(
            terminal_id.to_string(),
            TailCursor {
                generation,
                offset: 0,
                partial: Vec::new(),
            },
        );
    }

    pub fn unregister_terminal(&mut self, terminal_id: &str) {
        self.cursors.remove(terminal_id);
    }

    pub fn poll(&mut self) -> Vec<SidecarEvent> {
        let Some(dir) = &self.events_dir else {
            return Vec::new();
        };

        let mut events = Vec::new();
        for (terminal_id, cursor) in &mut self.cursors {
            let path = dir.join(format!("{terminal_id}.jsonl"));
            let Ok(mut file) = File::open(&path) else {
                continue;
            };
            let Ok(meta) = file.metadata() else {
                continue;
            };
            let file_len = meta.len();
            if file_len < cursor.offset {
                // File rotated/truncated: reset cleanly to start.
                cursor.offset = 0;
                cursor.partial.clear();
            }
            if file_len == cursor.offset {
                continue;
            }
            if file.seek(SeekFrom::Start(cursor.offset)).is_err() {
                continue;
            }

            let to_read = usize::try_from(file_len - cursor.offset)
                .unwrap_or(MAX_READ_BYTES_PER_POLL)
                .min(MAX_READ_BYTES_PER_POLL);
            let mut buf = vec![0u8; to_read];
            let Ok(n) = file.read(&mut buf) else {
                continue;
            };
            if n == 0 {
                continue;
            }
            cursor.offset += n as u64;
            cursor.partial.extend_from_slice(&buf[..n]);

            while let Some(nl_idx) = cursor.partial.iter().position(|&b| b == b'\n') {
                let raw_line: Vec<u8> = cursor.partial.drain(..=nl_idx).collect();
                let line = String::from_utf8_lossy(&raw_line[..nl_idx])
                    .trim()
                    .to_string();
                if line.is_empty() {
                    continue;
                }
                if let Some(ev) = parse_line(terminal_id, cursor.generation, &line) {
                    events.push(ev);
                }
            }
        }
        events
    }
}

fn parse_line(terminal_id: &str, expected_generation: u64, line: &str) -> Option<SidecarEvent> {
    let val: Value = serde_json::from_str(line).ok()?;
    let obj = val.as_object()?;

    let event_gen = obj
        .get("generation")
        .and_then(Value::as_u64)
        .unwrap_or(expected_generation);
    if event_gen < expected_generation {
        return None;
    }

    let ty = obj
        .get("type")
        .or_else(|| obj.get("event"))
        .and_then(Value::as_str)?;

    let str_field = |key: &str| {
        obj.get(key)
            .and_then(Value::as_str)
            .map(ToString::to_string)
    };
    let kind = match ty {
        "agent_start" => SidecarEventKind::AgentStart {
            run_id: str_field("runId").or_else(|| str_field("run_id")),
        },
        "agent_settled" => SidecarEventKind::AgentSettled {
            outcome: str_field("outcome"),
        },
        "tool" | "tool_start" => SidecarEventKind::ToolStart {
            name: str_field("name")
                .or_else(|| str_field("tool"))
                .unwrap_or_else(|| "tool".to_string()),
            path: str_field("path"),
        },
        "tool_end" => SidecarEventKind::ToolEnd {
            name: str_field("name")
                .or_else(|| str_field("tool"))
                .unwrap_or_else(|| "tool".to_string()),
            ok: obj.get("ok").and_then(Value::as_bool).unwrap_or(true),
            path: str_field("path"),
        },
        "admission_wait" | "blocked" => SidecarEventKind::AdmissionWait {
            reason: str_field("reason").unwrap_or_else(|| "Waiting for admission".to_string()),
        },
        "permission_request" => SidecarEventKind::PermissionRequest {
            reason: str_field("reason")
                .unwrap_or_else(|| "Permission approval requested".to_string()),
        },
        "intervention_requested" => SidecarEventKind::InterventionRequested {
            request_id: str_field("requestId")
                .or_else(|| str_field("request_id"))
                .unwrap_or_default(),
            reason: str_field("promptSummary")
                .or_else(|| str_field("reason"))
                .unwrap_or_else(|| "Permission approval requested".to_string()),
        },
        "intervention_resolved" => SidecarEventKind::InterventionResolved {
            request_id: str_field("requestId")
                .or_else(|| str_field("request_id"))
                .unwrap_or_default(),
        },
        "subagent_spawn" => SidecarEventKind::SubagentSpawn {
            run_id: str_field("runId")
                .or_else(|| str_field("run_id"))
                .unwrap_or_default(),
            task_file: str_field("taskFile")
                .or_else(|| str_field("task_file"))
                .unwrap_or_default(),
            user_requested: obj
                .get("userRequested")
                .or_else(|| obj.get("user_requested"))
                .and_then(Value::as_bool)
                .unwrap_or(false),
        },
        "subagent_cancel" => SidecarEventKind::SubagentCancel {
            run_id: str_field("runId")
                .or_else(|| str_field("run_id"))
                .unwrap_or_default(),
        },
        "plan" => SidecarEventKind::Plan {
            text: str_field("text").unwrap_or_default(),
        },
        "agent_settings" => SidecarEventKind::AgentSettings {
            model: str_field("model"),
            thinking_level: str_field("thinkingLevel").or_else(|| str_field("thinking_level")),
            usage: str_field("usage"),
        },
        "session_ready" => SidecarEventKind::SessionReady {
            session_id: str_field("sessionId").or_else(|| str_field("session_id")),
        },
        other => SidecarEventKind::Unknown(other.to_string()),
    };

    Some(SidecarEvent {
        terminal_id: terminal_id.to_string(),
        generation: event_gen,
        kind,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs::{self, OpenOptions};
    use std::io::Write;
    use std::sync::atomic::{AtomicU64, Ordering};

    static SEQ: AtomicU64 = AtomicU64::new(0);

    #[test]
    fn sidecar_tailer_handles_partial_lines_appends_and_generation_fence() {
        let dir = std::env::temp_dir().join(format!(
            "selt-sidecar-test-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&dir).unwrap();
        let file_path = dir.join("term-1.jsonl");

        let mut tailer = SidecarTailer::new(Some(dir.clone()));
        tailer.register_terminal("term-1", 2);

        // Write stale generation event + partial valid line + invalid JSON line.
        {
            let mut f = OpenOptions::new()
                .create(true)
                .append(true)
                .open(&file_path)
                .unwrap();
            writeln!(f, "{{\"type\":\"agent_start\",\"generation\":1}}").unwrap();
            writeln!(f, "not-valid-json").unwrap();
            write!(f, "{{\"type\":\"tool_start\",\"name\":\"edit\",\"gen").unwrap();
        }
        assert!(tailer.poll().is_empty());

        // Finish partial line + append agent_settled.
        {
            let mut f = OpenOptions::new().append(true).open(&file_path).unwrap();
            writeln!(f, "eration\":2}}").unwrap();
            writeln!(
                f,
                "{{\"type\":\"agent_settled\",\"outcome\":\"ok\",\"generation\":2}}"
            )
            .unwrap();
        }

        let got = tailer.poll();
        assert_eq!(got.len(), 2);
        assert_eq!(
            got[0].kind,
            SidecarEventKind::ToolStart {
                name: "edit".to_string(),
                path: None,
            }
        );
        assert_eq!(
            got[1].kind,
            SidecarEventKind::AgentSettled {
                outcome: Some("ok".to_string()),
            }
        );

        {
            let mut f = OpenOptions::new().append(true).open(&file_path).unwrap();
            writeln!(
                f,
                "{{\"type\":\"intervention_requested\",\"requestId\":\"req-1\",\"promptSummary\":\"Approve bash: rm -rf tmp\",\"generation\":2}}"
            )
            .unwrap();
            writeln!(
                f,
                "{{\"type\":\"intervention_resolved\",\"requestId\":\"req-1\",\"generation\":2}}"
            )
            .unwrap();
        }
        let got2 = tailer.poll();
        assert_eq!(
            got2[0].kind,
            SidecarEventKind::InterventionRequested {
                request_id: "req-1".to_string(),
                reason: "Approve bash: rm -rf tmp".to_string(),
            }
        );
        assert_eq!(
            got2[1].kind,
            SidecarEventKind::InterventionResolved {
                request_id: "req-1".to_string(),
            }
        );

        {
            let mut f = OpenOptions::new().append(true).open(&file_path).unwrap();
            writeln!(
                f,
                "{{\"type\":\"subagent_spawn\",\"runId\":\"bg-1\",\"taskFile\":\"subagent-task-term-1-bg-1.json\",\"userRequested\":true,\"generation\":2}}"
            )
            .unwrap();
            writeln!(
                f,
                "{{\"type\":\"subagent_cancel\",\"runId\":\"bg-1\",\"generation\":2}}"
            )
            .unwrap();
            writeln!(
                f,
                "{{\"type\":\"plan\",\"text\":\"## Plan\\n- Fix src/lib.rs\",\"generation\":2}}"
            )
            .unwrap();
        }
        let got3 = tailer.poll();
        assert_eq!(got3.len(), 3);
        assert_eq!(
            got3[0].kind,
            SidecarEventKind::SubagentSpawn {
                run_id: "bg-1".into(),
                task_file: "subagent-task-term-1-bg-1.json".into(),
                user_requested: true,
            }
        );
        assert_eq!(
            got3[1].kind,
            SidecarEventKind::SubagentCancel {
                run_id: "bg-1".into(),
            }
        );
        assert_eq!(
            got3[2].kind,
            SidecarEventKind::Plan {
                text: "## Plan\n- Fix src/lib.rs".into(),
            }
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn prepare_terminal_file_clears_stale_working_events_and_session_ready_resets_idle() {
        use crate::activity::{ActivityReducer, ActivityStatus};

        let dir = std::env::temp_dir().join(format!(
            "selt-sidecar-stale-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&dir).unwrap();
        let file_path = dir.join("term-1.jsonl");
        fs::write(
            &file_path,
            "{\"type\":\"agent_start\",\"generation\":1}\n{\"type\":\"tool_start\",\"name\":\"bash\",\"generation\":1}\n",
        )
        .unwrap();

        let mut tailer = SidecarTailer::new(Some(dir.clone()));
        tailer.prepare_terminal_file("term-1");
        assert!(!file_path.exists());
        tailer.register_terminal("term-1", 1);
        assert!(tailer.poll().is_empty());

        // Even if a reducer was Working, a fresh SessionReady resets it cleanly to Idle.
        let mut reducer = ActivityReducer::new();
        reducer.apply_sidecar_event(&SidecarEvent {
            terminal_id: "term-1".into(),
            generation: 1,
            kind: SidecarEventKind::AgentStart { run_id: None },
        });
        assert_eq!(
            reducer.activity_for("term-1").unwrap().status,
            ActivityStatus::Working
        );

        fs::write(
            &file_path,
            "{\"type\":\"session_ready\",\"sessionId\":\"core-1\",\"generation\":1}\n",
        )
        .unwrap();
        let events = tailer.poll();
        assert_eq!(events.len(), 1);
        assert_eq!(
            events[0].kind,
            SidecarEventKind::SessionReady {
                session_id: Some("core-1".into()),
            }
        );
        reducer.apply_sidecar_event(&events[0]);
        let act = reducer.activity_for("term-1").unwrap();
        assert_eq!(act.status, ActivityStatus::Idle);
        assert!(!act.run_active);
        assert!(act.active_tool.is_none());

        let _ = fs::remove_dir_all(&dir);
    }
}
