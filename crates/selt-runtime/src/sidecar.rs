//! Canonical JSONL sidecar tailer for `SELT_EVENTS_DIR/<terminal_id>.jsonl`.
//!
//! Reads appended event lines incrementally without blocking the UI thread,
//! preserves partial line remainders across reads, and enforces per-terminal
//! generation fences so stale events from previous processes never leak.

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File};
use std::io::{Read, Seek, SeekFrom};
#[cfg(unix)]
use std::os::unix::fs::MetadataExt as _;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime};

use selt_shared::is_pid_alive;
use selt_shared::subagent_wire::open_regular_readonly_nofollow;
use serde_json::Value;

const MAX_READ_BYTES_PER_POLL: usize = 256 * 1024;
const MAX_PARTIAL_LINE_BYTES: usize = 512 * 1024;

fn sidecar_file_lock() -> &'static Mutex<()> {
    static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| Mutex::new(()))
}

fn last_producer_pid(path: &Path) -> Option<u32> {
    let mut file = open_regular_readonly_nofollow(path).ok()?;
    let len = file.metadata().ok()?.len();
    let tail_len = len.min(64 * 1024);
    if len > tail_len {
        file.seek(SeekFrom::End(-(tail_len as i64))).ok()?;
    }
    let mut buf = Vec::with_capacity(tail_len as usize);
    file.take(tail_len.saturating_add(1))
        .read_to_end(&mut buf)
        .ok()?;
    let text = String::from_utf8_lossy(&buf);
    for line in text.lines().rev() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let val: Value = serde_json::from_str(trimmed).ok()?;
        let pid = val.get("producerPid").and_then(Value::as_u64)?;
        return u32::try_from(pid).ok();
    }
    None
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SidecarEventKind {
    AgentStart {
        run_id: Option<String>,
    },
    AgentSettled {
        outcome: Option<String>,
        critical_class: Option<String>,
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
        usage_totals: Option<selt_shared::usage::UsageTotals>,
        permissions: Option<String>,
    },
    SessionReady {
        session_id: Option<String>,
    },
    SessionTitle {
        title: String,
        custom: bool,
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
    path: PathBuf,
    offset: u64,
    partial: Vec<u8>,
    dropping_oversized_line: bool,
    file: Option<File>,
    last_stat_check: Option<Instant>,
    #[cfg(unix)]
    file_id: Option<(u64, u64)>,
}

impl TailCursor {
    fn reset_stream(&mut self) {
        self.offset = 0;
        self.partial.clear();
        self.dropping_oversized_line = false;
        self.file = None;
        self.last_stat_check = None;
        #[cfg(unix)]
        {
            self.file_id = None;
        }
    }
}

pub struct SidecarTailer {
    events_dir: Option<PathBuf>,
    cursors: BTreeMap<String, TailCursor>,
    read_buf: Vec<u8>,
}

impl SidecarTailer {
    pub fn new(events_dir: Option<PathBuf>) -> Self {
        Self {
            events_dir,
            cursors: BTreeMap::new(),
            read_buf: vec![0u8; 64 * 1024],
        }
    }

    pub fn events_dir(&self) -> Option<&PathBuf> {
        self.events_dir.as_ref()
    }

    /// Remove any leftover `<terminal_id>.jsonl` and per-terminal subagent/mailbox/inbox
    /// artifacts from a prior app run before spawning a new PTY so stale events or orphaned
    /// `bg-*` outboxes can never replay into a brand-new session reusing `term-N`.
    pub fn prepare_terminal_file(&self, terminal_id: &str) {
        if let Some(dir) = &self.events_dir {
            let _guard = sidecar_file_lock().lock().ok();
            let path = dir.join(format!("{terminal_id}.jsonl"));
            let _ = std::fs::remove_file(path);
            selt_shared::subagent_wire::clear_terminal_events_artifacts(dir, terminal_id);
        }
    }

    /// Reaps stale `term-*.jsonl` sidecar files under `events_dir` older than `max_age`,
    /// skipping active terminal IDs, symlinks, non-regular files, and files whose last
    /// JSONL event names a still-alive `producerPid`.
    pub fn reap_stale_files(
        events_dir: &Path,
        max_age: Duration,
        active_terminal_ids: &BTreeSet<String>,
    ) -> usize {
        let Ok(dir_meta) = fs::symlink_metadata(events_dir) else {
            return 0;
        };
        if !dir_meta.file_type().is_dir() || dir_meta.file_type().is_symlink() {
            return 0;
        }
        let Ok(entries) = fs::read_dir(events_dir) else {
            return 0;
        };
        let now = SystemTime::now();
        let mut removed = 0usize;
        for entry in entries.flatten() {
            let name = entry.file_name();
            let name_str = name.to_string_lossy();
            let Some(tid) = name_str.strip_suffix(".jsonl") else {
                continue;
            };
            if !tid.starts_with("term-") || active_terminal_ids.contains(tid) {
                continue;
            }
            let path = entry.path();
            let _guard = sidecar_file_lock().lock().ok();
            let Ok(meta) = fs::symlink_metadata(&path) else {
                continue;
            };
            if !meta.file_type().is_file() || meta.file_type().is_symlink() {
                continue;
            }
            let is_old = meta
                .modified()
                .ok()
                .and_then(|m| now.duration_since(m).ok())
                .is_some_and(|age| age > max_age);
            if !is_old {
                continue;
            }
            if last_producer_pid(&path).is_some_and(is_pid_alive) {
                continue;
            }
            if fs::remove_file(&path).is_ok() {
                removed += 1;
            }
        }
        removed
    }

    pub fn register_terminal(&mut self, terminal_id: &str, generation: u64) {
        let path = self
            .events_dir
            .as_ref()
            .map(|d| d.join(format!("{terminal_id}.jsonl")))
            .unwrap_or_default();
        self.cursors.insert(
            terminal_id.to_string(),
            TailCursor {
                generation,
                path,
                offset: 0,
                partial: Vec::new(),
                dropping_oversized_line: false,
                file: None,
                last_stat_check: None,
                #[cfg(unix)]
                file_id: None,
            },
        );
    }

    pub fn unregister_terminal(&mut self, terminal_id: &str) {
        self.cursors.remove(terminal_id);
    }

    pub fn cursor_offset(&self, terminal_id: &str) -> u64 {
        self.cursors
            .get(terminal_id)
            .map_or(0, |c| c.offset.saturating_sub(c.partial.len() as u64))
    }

    pub fn poll(&mut self) -> Vec<SidecarEvent> {
        let SidecarTailer {
            events_dir,
            cursors,
            read_buf,
        } = self;
        if events_dir.is_none() {
            return Vec::new();
        }

        let mut events = Vec::new();
        for (terminal_id, cursor) in cursors.iter_mut() {
            let path = &cursor.path;

            // Open lazily if we don't currently hold an active handle.
            if cursor.file.is_none() {
                let Ok(mut file) = open_regular_readonly_nofollow(path) else {
                    continue;
                };
                #[cfg(unix)]
                let fid = file.metadata().ok().map(|m| (m.dev(), m.ino()));
                if cursor.offset > 0 {
                    let file_len = file.metadata().map(|m| m.len()).unwrap_or(0);
                    if file_len < cursor.offset {
                        cursor.offset = 0;
                        cursor.partial.clear();
                        cursor.dropping_oversized_line = false;
                    } else if file.seek(SeekFrom::Start(cursor.offset)).is_err() {
                        continue;
                    }
                }
                cursor.file = Some(file);
                #[cfg(unix)]
                {
                    cursor.file_id = fid;
                }
            }

            let mut total_read = 0usize;
            let mut needs_reopen = false;
            let mut saw_data = false;

            while total_read < MAX_READ_BYTES_PER_POLL {
                let Some(file) = cursor.file.as_mut() else {
                    break;
                };
                let want = (MAX_READ_BYTES_PER_POLL - total_read).min(read_buf.len());
                match file.read(&mut read_buf[..want]) {
                    Ok(0) => break,
                    Ok(n) => {
                        saw_data = true;
                        total_read += n;
                        cursor.offset += n as u64;
                        append_bounded_chunk(
                            &mut cursor.partial,
                            &mut cursor.dropping_oversized_line,
                            &read_buf[..n],
                            terminal_id,
                            cursor.generation,
                            &mut events,
                        );
                    }
                    Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
                    Err(_) => {
                        needs_reopen = true;
                        break;
                    }
                }
            }

            if saw_data {
                cursor.last_stat_check = None;
            }

            // Throttle stat/inode rotation or truncation checks when idle at EOF.
            if !saw_data && !needs_reopen {
                let should_stat = cursor
                    .last_stat_check
                    .is_none_or(|t| t.elapsed() >= Duration::from_millis(250));
                if !should_stat {
                    continue;
                }
                cursor.last_stat_check = Some(Instant::now());
                let truncated = cursor
                    .file
                    .as_ref()
                    .and_then(|f| f.metadata().ok())
                    .is_some_and(|m| m.len() < cursor.offset);
                #[cfg(unix)]
                let rotated = match fs::symlink_metadata(path) {
                    Ok(path_meta) if path_meta.file_type().is_file() => {
                        cursor.file_id != Some((path_meta.dev(), path_meta.ino()))
                    }
                    _ => true,
                };
                #[cfg(not(unix))]
                let rotated = !fs::symlink_metadata(path)
                    .is_ok_and(|m| m.file_type().is_file() && !m.file_type().is_symlink());

                if truncated || rotated {
                    let reopen_path = cursor.path.clone();
                    cursor.reset_stream();
                    if let Ok(mut file) = open_regular_readonly_nofollow(&reopen_path) {
                        #[cfg(unix)]
                        {
                            cursor.file_id = file.metadata().ok().map(|m| (m.dev(), m.ino()));
                        }
                        if let Ok(n) = file.read(read_buf)
                            && n > 0
                        {
                            cursor.offset += n as u64;
                            append_bounded_chunk(
                                &mut cursor.partial,
                                &mut cursor.dropping_oversized_line,
                                &read_buf[..n],
                                terminal_id,
                                cursor.generation,
                                &mut events,
                            );
                        }
                        cursor.file = Some(file);
                    }
                }
            } else if needs_reopen {
                cursor.file = None;
                cursor.last_stat_check = None;
                #[cfg(unix)]
                {
                    cursor.file_id = None;
                }
            }
        }
        events
    }
}

/// Process a newly read chunk in O(N) time (no per-line `Vec::drain` shifts) while bounding
/// `partial` to `MAX_PARTIAL_LINE_BYTES` so an unterminated huge line can never cause OOM.
fn append_bounded_chunk(
    partial: &mut Vec<u8>,
    dropping_oversized_line: &mut bool,
    chunk: &[u8],
    terminal_id: &str,
    generation: u64,
    events: &mut Vec<SidecarEvent>,
) {
    let mut pos = 0usize;
    while pos < chunk.len() {
        if *dropping_oversized_line {
            if let Some(rel_nl) = chunk[pos..].iter().position(|&b| b == b'\n') {
                *dropping_oversized_line = false;
                pos += rel_nl + 1;
            } else {
                return;
            }
            continue;
        }
        if let Some(rel_nl) = chunk[pos..].iter().position(|&b| b == b'\n') {
            let slice = &chunk[pos..pos + rel_nl];
            if partial.is_empty() {
                if slice.len() <= MAX_PARTIAL_LINE_BYTES {
                    let line = String::from_utf8_lossy(slice);
                    let trimmed = line.trim();
                    if !trimmed.is_empty()
                        && let Some(ev) = parse_line(terminal_id, generation, trimmed)
                    {
                        events.push(ev);
                    }
                }
            } else if partial.len().saturating_add(slice.len()) <= MAX_PARTIAL_LINE_BYTES {
                partial.extend_from_slice(slice);
                let line = String::from_utf8_lossy(partial);
                let trimmed = line.trim();
                if !trimmed.is_empty()
                    && let Some(ev) = parse_line(terminal_id, generation, trimmed)
                {
                    events.push(ev);
                }
                partial.clear();
            } else {
                partial.clear();
            }
            pos += rel_nl + 1;
        } else {
            let rem = &chunk[pos..];
            if partial.len().saturating_add(rem.len()) > MAX_PARTIAL_LINE_BYTES {
                partial.clear();
                *dropping_oversized_line = true;
            } else {
                partial.extend_from_slice(rem);
            }
            break;
        }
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
            critical_class: str_field("criticalClass").or_else(|| str_field("critical_class")),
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
            usage_totals: obj
                .get("usageTotals")
                .or_else(|| obj.get("usage_totals"))
                .and_then(|v| serde_json::from_value(v.clone()).ok()),
            permissions: str_field("permissions"),
        },
        "session_ready" => SidecarEventKind::SessionReady {
            session_id: str_field("sessionId").or_else(|| str_field("session_id")),
        },
        "session_title" => SidecarEventKind::SessionTitle {
            title: obj
                .get("title")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string(),
            custom: obj.get("custom").and_then(Value::as_bool).unwrap_or(false),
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
                critical_class: None,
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
        let stale_outbox = dir.join("subagent-term-1-bg-7.outbox.json");
        let stale_mailbox = dir.join("mailbox-term-1.txt");
        let other_outbox = dir.join("subagent-term-10-bg-1.outbox.json");
        fs::write(&stale_outbox, "{}").unwrap();
        fs::write(&stale_mailbox, "old note").unwrap();
        fs::write(&other_outbox, "{}").unwrap();

        let mut tailer = SidecarTailer::new(Some(dir.clone()));
        tailer.prepare_terminal_file("term-1");
        assert!(!file_path.exists());
        assert!(!stale_outbox.exists());
        assert!(!stale_mailbox.exists());
        assert!(other_outbox.exists());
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

    #[test]
    fn sidecar_tailer_handles_inode_rotation_and_bounds_oversized_partial_lines() {
        let dir = std::env::temp_dir().join(format!(
            "selt-sidecar-rot-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&dir).unwrap();
        let file_path = dir.join("term-1.jsonl");
        fs::write(
            &file_path,
            "{\"type\":\"agent_start\",\"runId\":\"r1\",\"generation\":1}\n",
        )
        .unwrap();

        let mut tailer = SidecarTailer::new(Some(dir.clone()));
        tailer.register_terminal("term-1", 1);
        let evs = tailer.poll();
        assert_eq!(evs.len(), 1);
        assert_eq!(
            evs[0].kind,
            SidecarEventKind::AgentStart {
                run_id: Some("r1".into()),
            }
        );

        // Rotate/replace the file with a new inode: tailer detects it and reads from offset 0.
        fs::remove_file(&file_path).unwrap();
        fs::write(
            &file_path,
            "{\"type\":\"agent_settled\",\"outcome\":\"ok\",\"generation\":1}\n",
        )
        .unwrap();
        let evs2 = tailer.poll();
        assert_eq!(evs2.len(), 1);
        assert_eq!(
            evs2[0].kind,
            SidecarEventKind::AgentSettled {
                outcome: Some("ok".into()),
                critical_class: None,
            }
        );

        // An oversized unterminated line is dropped without unbounded buffering, and the next line parses.
        let mut big = vec![b'x'; MAX_PARTIAL_LINE_BYTES + 1024];
        big.push(b'\n');
        big.extend_from_slice(b"{\"type\":\"agent_start\",\"runId\":\"r2\",\"generation\":1}\n");
        let mut f = OpenOptions::new().append(true).open(&file_path).unwrap();
        f.write_all(&big).unwrap();
        drop(f);

        let mut got_r2 = false;
        for _ in 0..8 {
            for ev in tailer.poll() {
                if ev.kind
                    == (SidecarEventKind::AgentStart {
                        run_id: Some("r2".into()),
                    })
                {
                    got_r2 = true;
                }
            }
        }
        assert!(
            got_r2,
            "expected recovery on line after oversized partial line"
        );
        assert!(tailer.cursors["term-1"].partial.len() <= MAX_PARTIAL_LINE_BYTES);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn reap_stale_files_skips_active_live_producer_and_symlinks() {
        let dir = std::env::temp_dir().join(format!(
            "selt-sidecar-reap-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&dir).unwrap();
        let active_path = dir.join("term-1.jsonl");
        let live_path = dir.join("term-2.jsonl");
        let dead_path = dir.join("term-3.jsonl");
        fs::write(&active_path, "{\"type\":\"agent_start\"}\n").unwrap();
        fs::write(
            &live_path,
            format!(
                "{{\"type\":\"agent_start\",\"producerPid\":{}}}\n",
                std::process::id()
            ),
        )
        .unwrap();
        let mut child = std::process::Command::new("/bin/sh")
            .args(["-c", "exit 0"])
            .spawn()
            .unwrap();
        let dead_pid = child.id();
        let _ = child.wait();
        fs::write(
            &dead_path,
            format!("{{\"type\":\"agent_start\",\"producerPid\":{dead_pid}}}\n"),
        )
        .unwrap();
        #[cfg(unix)]
        let victim = {
            let v = dir.join("victim.txt");
            fs::write(&v, "keep").unwrap();
            std::os::unix::fs::symlink(&v, dir.join("term-4.jsonl")).unwrap();
            v
        };

        let active = BTreeSet::from(["term-1".to_string()]);
        std::thread::sleep(Duration::from_millis(5));
        let reaped = SidecarTailer::reap_stale_files(&dir, Duration::ZERO, &active);
        assert_eq!(reaped, 1);
        assert!(active_path.exists());
        assert!(live_path.exists());
        assert!(!dead_path.exists());
        #[cfg(unix)]
        assert!(victim.exists());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn parses_session_title_event_with_custom_flag() {
        let auto = parse_line(
            "term-1",
            1,
            r#"{"type":"session_title","title":"Fix OAuth PKCE","custom":false}"#,
        )
        .unwrap();
        assert_eq!(
            auto.kind,
            SidecarEventKind::SessionTitle {
                title: "Fix OAuth PKCE".to_string(),
                custom: false,
            }
        );
        let custom = parse_line(
            "term-1",
            2,
            r#"{"type":"session_title","generation":2,"title":"Billing","custom":true}"#,
        )
        .unwrap();
        assert_eq!(
            custom.kind,
            SidecarEventKind::SessionTitle {
                title: "Billing".to_string(),
                custom: true,
            }
        );
    }
}
