//! Checked preferences loading, layout state persistence, and project-list helpers.

use std::fs;
use std::io;
use std::path::Path;

use selt_shared::durable_write::{atomic_write_no_sync, durable_atomic_write};
use selt_shared::preferences::{
    AppPreferences, default_app_preferences, normalize_app_preferences,
};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LayoutState {
    pub show_explorer: bool,
    pub show_editor: bool,
    pub explorer_width: f32,
    pub split_ratio: f32,
    pub terminal_layout: String,
}

impl Default for LayoutState {
    fn default() -> Self {
        Self {
            show_explorer: false,
            show_editor: false,
            explorer_width: 224.0,
            split_ratio: 0.50,
            terminal_layout: "left".to_string(),
        }
    }
}

/// Load `preferences.json` fail-closed: missing file returns defaults,
/// while unreadable or corrupt JSON returns `Err` so the UI refuses to clobber it.
pub fn load_preferences_checked(data_dir: &Path) -> Result<AppPreferences, String> {
    let path = data_dir.join("preferences.json");
    let raw = match fs::read_to_string(&path) {
        Ok(s) => s,
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            return Ok(default_app_preferences());
        }
        Err(err) => return Err(format!("Could not read preferences.json: {err}")),
    };
    let value = serde_json::from_str::<serde_json::Value>(&raw)
        .map_err(|err| format!("preferences.json is invalid JSON: {err}"))?;
    Ok(normalize_app_preferences(&value))
}

pub fn save_preferences_to(
    data_dir: &Path,
    prefs: &AppPreferences,
    open_projects: Vec<String>,
    active_project: Option<String>,
) -> io::Result<()> {
    fs::create_dir_all(data_dir)?;
    let path = data_dir.join("preferences.json");
    let mut to_save = prefs.clone();
    to_save.open_projects = open_projects;
    to_save.active_project = active_project;
    let json = serde_json::to_string_pretty(&to_save).map_err(io::Error::other)?;
    durable_atomic_write(&path, format!("{json}\n").as_bytes()).map_err(|e| e.source)
}

pub fn load_layout_state(data_dir: &Path) -> Option<LayoutState> {
    let raw = fs::read_to_string(data_dir.join("layout.json")).ok()?;
    let mut parsed: LayoutState = serde_json::from_str(&raw).ok()?;
    parsed.explorer_width = parsed.explorer_width.clamp(160.0, 460.0);
    parsed.split_ratio = parsed.split_ratio.clamp(0.18, 0.82);
    Some(parsed)
}

pub fn save_layout_state(data_dir: &Path, layout: &LayoutState) -> io::Result<()> {
    fs::create_dir_all(data_dir)?;
    let path = data_dir.join("layout.json");
    let json = serde_json::to_string_pretty(layout).map_err(io::Error::other)?;
    atomic_write_no_sync(&path, format!("{json}\n").as_bytes()).map_err(|e| e.source)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn corrupt_preferences_returns_err_and_layout_round_trips() {
        let dir = std::env::temp_dir().join(format!("selt-ws-layout-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&dir).unwrap();

        // Missing file -> defaults.
        assert!(load_preferences_checked(&dir).is_ok());

        // Corrupt JSON -> Err (does not silently default).
        fs::write(dir.join("preferences.json"), "{not-json").unwrap();
        assert!(load_preferences_checked(&dir).is_err());

        // Layout round-trip with clamping.
        let layout = LayoutState {
            show_explorer: true,
            show_editor: true,
            explorer_width: 300.0,
            split_ratio: 0.62,
            terminal_layout: "right".into(),
        };
        save_layout_state(&dir, &layout).unwrap();
        assert_eq!(load_layout_state(&dir), Some(layout));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn copy_entry_and_project_reorder_work_safely() {
        use crate::workspace::WorkspaceManager;
        let root = std::env::temp_dir().join(format!("selt-ws-copy-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&root).unwrap();
        WorkspaceManager::create_folder(&root, "src").unwrap();
        WorkspaceManager::write_text_file(&root, "src/lib.rs", "pub fn x() {}\n").unwrap();
        WorkspaceManager::write_text_file(&root, "README.md", "# Doc\n").unwrap();

        let next = WorkspaceManager::next_available_copy_name(&root, "", "README.md").unwrap();
        assert_eq!(next, "README copy.md");
        WorkspaceManager::copy_entry(&root, "README.md", &next).unwrap();
        assert_eq!(
            WorkspaceManager::read_text_file(&root, "README copy.md").unwrap(),
            "# Doc\n"
        );
        assert_eq!(
            WorkspaceManager::next_available_copy_name(&root, "", "README.md").unwrap(),
            "README copy 2.md"
        );
        WorkspaceManager::copy_entry(&root, "src", "src-bak").unwrap();
        assert!(WorkspaceManager::copy_entry(&root, "src", "src/sub").is_err());
        assert!(WorkspaceManager::rename_entry(&root, "src", "src/sub").is_err());
        assert!(WorkspaceManager::copy_entry(&root, "../evil", "out").is_err());

        let _ = fs::remove_dir_all(&root);
    }
}
