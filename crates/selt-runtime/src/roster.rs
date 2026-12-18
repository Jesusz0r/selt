//! Durable per-project terminal roster (`v0.1.80:electron/terminal-roster.ts` & `roster-store.ts`).

use std::collections::{BTreeSet, HashSet};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use selt_shared::durable_write::{durable_atomic_write, reap_write_temps};
use selt_shared::fsync::sync_parent_dir;
use selt_shared::session_meta::normalize_session_name;
use serde::{Deserialize, Serialize};
use serde_json::Value;

pub const MAX_ROSTER_FILE_BYTES: u64 = 16 * 1024 * 1024;
const KNOWN_CLIS: [&str; 5] = ["codex", "claude", "grok", "gemini", "muse"];

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum RosterTerminalType {
    Agent,
    Shell,
}

fn is_false(v: &bool) -> bool {
    !*v
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TerminalRosterEntry {
    pub id: String,
    #[serde(rename = "type")]
    pub kind: RosterTerminalType,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub engine: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shell: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cli: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cli_session: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_file: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub custom_title: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LoadedRoster {
    pub exists: bool,
    pub entries: Vec<TerminalRosterEntry>,
    pub set_aside: Option<PathBuf>,
}

#[derive(Debug, Serialize)]
struct RosterEnvelope<'a> {
    terminals: &'a [TerminalRosterEntry],
}

#[derive(Debug, Clone)]
pub struct TerminalRosterStore {
    base_dir: PathBuf,
}

impl TerminalRosterStore {
    pub fn new(base_dir: PathBuf) -> Self {
        Self { base_dir }
    }

    pub fn roster_path(&self, storage_key: &str) -> PathBuf {
        self.base_dir
            .join("terminal-rosters")
            .join(format!("{storage_key}.json"))
    }

    pub fn load(&self, storage_key: &str) -> LoadedRoster {
        let path = self.roster_path(storage_key);
        reap_write_temps(&path);

        let meta = match fs::metadata(&path) {
            Ok(m) => m,
            Err(err) if err.kind() == io::ErrorKind::NotFound => {
                return LoadedRoster {
                    exists: false,
                    entries: Vec::new(),
                    set_aside: None,
                };
            }
            Err(_) => {
                return LoadedRoster {
                    exists: true,
                    entries: Vec::new(),
                    set_aside: None,
                };
            }
        };

        if !meta.is_file() {
            return LoadedRoster {
                exists: true,
                entries: Vec::new(),
                set_aside: None,
            };
        }
        if meta.len() > MAX_ROSTER_FILE_BYTES {
            return set_aside_damaged(&path);
        }

        let Ok(raw_text) = fs::read_to_string(&path) else {
            return LoadedRoster {
                exists: true,
                entries: Vec::new(),
                set_aside: None,
            };
        };
        let Ok(raw_val) = serde_json::from_str::<Value>(&raw_text) else {
            return set_aside_damaged(&path);
        };

        LoadedRoster {
            exists: true,
            entries: parse_terminal_roster(&raw_val),
            set_aside: None,
        }
    }

    pub fn save(&self, storage_key: &str, entries: &[TerminalRosterEntry]) -> io::Result<()> {
        let path = self.roster_path(storage_key);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        let mut payload = serde_json::to_string(&RosterEnvelope { terminals: entries })
            .map_err(io::Error::other)?;
        payload.push('\n');
        durable_atomic_write(&path, payload.as_bytes()).map_err(|e| e.source)
    }

    /// Read-only scan of all persisted non-symlink `*.json` rosters under
    /// `<base_dir>/terminal-rosters/`, returning every referenced session ID so
    /// background retention never prunes sessions belonging to inactive projects.
    pub fn all_rostered_session_ids(&self) -> BTreeSet<String> {
        let mut ids = BTreeSet::new();
        let dir = self.base_dir.join("terminal-rosters");
        let Ok(dir_meta) = fs::symlink_metadata(&dir) else {
            return ids;
        };
        if !dir_meta.file_type().is_dir() || dir_meta.file_type().is_symlink() {
            return ids;
        }
        let Ok(entries) = fs::read_dir(&dir) else {
            return ids;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) != Some("json") {
                continue;
            }
            let Ok(meta) = fs::symlink_metadata(&path) else {
                continue;
            };
            if !meta.file_type().is_file()
                || meta.file_type().is_symlink()
                || meta.len() > MAX_ROSTER_FILE_BYTES
            {
                continue;
            }
            let Ok(raw_text) = fs::read_to_string(&path) else {
                continue;
            };
            let Ok(raw_val) = serde_json::from_str::<Value>(&raw_text) else {
                continue;
            };
            for item in parse_terminal_roster(&raw_val) {
                if let Some(sid) = item.session_id {
                    ids.insert(sid);
                }
                if let Some(cid) = item.cli_session {
                    ids.insert(cid);
                }
            }
        }
        ids
    }
}

fn set_aside_damaged(path: &Path) -> LoadedRoster {
    let ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    let aside = PathBuf::from(format!("{}.corrupt-{ms}", path.display()));
    if fs::rename(path, &aside).is_ok() {
        let _ = sync_parent_dir(path);
        LoadedRoster {
            exists: true,
            entries: Vec::new(),
            set_aside: Some(aside),
        }
    } else {
        LoadedRoster {
            exists: true,
            entries: Vec::new(),
            set_aside: None,
        }
    }
}

fn is_valid_term_id(id: &str) -> bool {
    let Some(rest) = id.strip_prefix("term-") else {
        return false;
    };
    !rest.is_empty()
        && rest.len() <= 6
        && !rest.starts_with('0')
        && rest.bytes().all(|b| b.is_ascii_digit())
}

fn is_valid_abs_path(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 1024
        && !value.bytes().any(|b| b < 0x20)
        && (value.starts_with('/') || Path::new(value).is_absolute())
}

pub fn parse_terminal_roster(raw: &Value) -> Vec<TerminalRosterEntry> {
    let items = if let Some(arr) = raw.as_array() {
        arr
    } else if let Some(arr) = raw.get("terminals").and_then(|v| v.as_array()) {
        arr
    } else {
        return Vec::new();
    };

    let mut out = Vec::new();
    let mut seen = HashSet::new();
    for item in items {
        let Some(obj) = item.as_object() else {
            continue;
        };
        let Some(id) = obj.get("id").and_then(|v| v.as_str()) else {
            continue;
        };
        if !is_valid_term_id(id) || seen.contains(id) {
            continue;
        }
        let kind = match obj.get("type").and_then(|v| v.as_str()) {
            Some("agent") => RosterTerminalType::Agent,
            Some("shell") => RosterTerminalType::Shell,
            _ => continue,
        };

        let mut cli = None;
        if kind == RosterTerminalType::Shell
            && let Some(cli_val) = obj.get("cli")
            && !cli_val.is_null()
        {
            let Some(s) = cli_val.as_str() else {
                continue;
            };
            if !KNOWN_CLIS.contains(&s) {
                continue;
            }
            cli = Some(s.to_string());
        }

        let shell = if kind == RosterTerminalType::Shell {
            obj.get("shell")
                .and_then(|v| v.as_str())
                .filter(|s| is_valid_abs_path(s))
                .map(ToString::to_string)
        } else {
            None
        };
        let cwd = obj
            .get("cwd")
            .and_then(|v| v.as_str())
            .filter(|s| is_valid_abs_path(s))
            .map(ToString::to_string);
        let session_id = obj
            .get("sessionId")
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty() && !s.bytes().any(|b| b < 0x20))
            .map(ToString::to_string);
        let cli_session = obj
            .get("cliSession")
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty() && !s.bytes().any(|b| b < 0x20))
            .map(ToString::to_string);
        let model = obj
            .get("model")
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty() && !s.bytes().any(|b| b < 0x20))
            .map(ToString::to_string);
        let session_file = obj
            .get("sessionFile")
            .and_then(|v| v.as_str())
            .filter(|s| is_valid_abs_path(s))
            .map(ToString::to_string);
        let title = obj
            .get("title")
            .and_then(|v| v.as_str())
            .and_then(normalize_session_name);
        let custom_title = obj
            .get("customTitle")
            .and_then(|v| v.as_bool())
            .unwrap_or(false)
            && title.is_some();

        seen.insert(id.to_string());
        out.push(TerminalRosterEntry {
            id: id.to_string(),
            kind: kind.clone(),
            engine: (kind == RosterTerminalType::Agent).then(|| "core".to_string()),
            shell,
            cli,
            cwd,
            session_id: session_id.or_else(|| cli_session.clone()),
            cli_session,
            model,
            session_file,
            title,
            custom_title,
        });
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn temp_base(prefix: &str) -> PathBuf {
        let ns = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir =
            std::env::temp_dir().join(format!("selt-roster-{prefix}-{}-{ns}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn roster_round_trip_v0180_compat_corrupt_and_absent_handling() {
        let base = temp_base("rt");
        let store = TerminalRosterStore::new(base.clone());

        // Absent roster reports exists == false so caller knows nothing is stored yet.
        let absent = store.load("missing-key");
        assert!(!absent.exists);
        assert!(absent.entries.is_empty());
        assert!(absent.set_aside.is_none());

        let entries = vec![
            TerminalRosterEntry {
                id: "term-1".into(),
                kind: RosterTerminalType::Agent,
                engine: Some("core".into()),
                shell: None,
                cli: None,
                cwd: Some("/tmp".into()),
                session_id: Some("core-123".into()),
                cli_session: None,
                model: None,
                session_file: Some("/tmp/session.jsonl".into()),
                title: Some("OAuth PKCE fix".into()),
                custom_title: true,
            },
            TerminalRosterEntry {
                id: "term-2".into(),
                kind: RosterTerminalType::Shell,
                engine: None,
                shell: Some("/bin/zsh".into()),
                cli: None,
                cwd: Some("/tmp".into()),
                session_id: None,
                cli_session: None,
                model: None,
                session_file: None,
                title: Some("dev-shell".into()),
                custom_title: false,
            },
            TerminalRosterEntry {
                id: "term-3".into(),
                kind: RosterTerminalType::Shell,
                engine: None,
                shell: None,
                cli: Some("gemini".into()),
                cwd: Some("/tmp".into()),
                session_id: None,
                cli_session: None,
                model: None,
                session_file: None,
                title: None,
                custom_title: false,
            },
        ];
        store.save("proj-a", &entries).expect("save roster");
        let loaded = store.load("proj-a");
        assert!(loaded.exists);
        assert_eq!(loaded.entries, entries);

        // Compatible with v0.1.80 JSON shape including extra plan/verify/model fields.
        let v0180_json = r#"{
            "terminals": [
                {
                    "id": "term-1",
                    "type": "agent",
                    "engine": "core",
                    "sessionId": "core-9",
                    "sessionFile": "/tmp/s9.jsonl",
                    "model": "anthropic/claude-sonnet-5",
                    "plan": [{"text": "task", "paths": [], "state": "pending"}],
                    "verify": {"state": "passed"}
                },
                {"id": "term-1", "type": "shell", "shell": "/bin/sh"},
                {"id": "bad-id", "type": "shell", "shell": "/bin/sh"}
            ]
        }"#;
        fs::write(store.roster_path("v0180"), v0180_json).unwrap();
        let parsed = store.load("v0180");
        assert!(parsed.exists);
        assert_eq!(parsed.entries.len(), 1);
        assert_eq!(parsed.entries[0].id, "term-1");
        assert_eq!(parsed.entries[0].kind, RosterTerminalType::Agent);
        assert_eq!(parsed.entries[0].title, None);
        assert!(!parsed.entries[0].custom_title);

        // Corrupt JSON is moved aside cleanly rather than crashing or pretending first launch.
        let corrupt_path = store.roster_path("corrupt");
        fs::write(&corrupt_path, "{broken json").unwrap();
        let corrupt = store.load("corrupt");
        assert!(corrupt.exists);
        assert!(corrupt.entries.is_empty());
        assert!(corrupt.set_aside.as_ref().is_some_and(|p| p.is_file()));
        assert!(!corrupt_path.exists());

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn all_rostered_session_ids_collects_across_projects_and_skips_symlinks() {
        let base = temp_base("all-ids");
        let store = TerminalRosterStore::new(base.clone());
        store
            .save(
                "proj-a",
                &[TerminalRosterEntry {
                    id: "term-1".into(),
                    kind: RosterTerminalType::Agent,
                    engine: Some("core".into()),
                    shell: None,
                    cli: None,
                    cwd: Some("/tmp".into()),
                    session_id: Some("sess-a".into()),
                    cli_session: None,
                    model: None,
                    session_file: None,
                    title: None,
                    custom_title: false,
                }],
            )
            .unwrap();
        store
            .save(
                "proj-b",
                &[TerminalRosterEntry {
                    id: "term-2".into(),
                    kind: RosterTerminalType::Agent,
                    engine: Some("core".into()),
                    shell: None,
                    cli: None,
                    cwd: Some("/tmp".into()),
                    session_id: Some("sess-b".into()),
                    cli_session: Some("cli-b".into()),
                    model: None,
                    session_file: None,
                    title: None,
                    custom_title: false,
                }],
            )
            .unwrap();
        #[cfg(unix)]
        {
            let ext = base.join("external.json");
            fs::write(
                &ext,
                r#"{"terminals":[{"id":"term-9","type":"agent","sessionId":"sess-evil"}]}"#,
            )
            .unwrap();
            std::os::unix::fs::symlink(&ext, store.roster_path("evil")).unwrap();
        }
        let ids = store.all_rostered_session_ids();
        assert!(ids.contains("sess-a"));
        assert!(ids.contains("sess-b"));
        assert!(ids.contains("cli-b"));
        assert!(!ids.contains("sess-evil"));
        let _ = fs::remove_dir_all(&base);
    }
}
