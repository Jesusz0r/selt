//! Explorer file/folder creation, copy, cut, paste, duplicate, rename, delete, and reveal actions.

use std::path::PathBuf;
use std::process::Command;

use rune::{Color, TextEdit, Tx};
use selt_runtime::workspace::WorkspaceManager;

use crate::app::AppState;
use crate::explorer::NewEntryKind;
use crate::theme::SeltPalette;

pub(crate) fn project_monogram(name: &str) -> String {
    let words: Vec<&str> = name
        .split(['-', '_', ' ', '.'])
        .filter(|w| !w.is_empty())
        .collect();
    let chars: Vec<char> = if words.len() >= 2 {
        words
            .iter()
            .filter_map(|w| w.chars().next())
            .take(2)
            .collect()
    } else {
        name.chars().take(2).collect()
    };
    let code: String = chars.into_iter().collect();
    if code.is_empty() {
        "SE".to_string()
    } else {
        code.to_ascii_uppercase()
    }
}

pub(crate) fn split_name_and_ext(name: &str) -> (&str, Option<&str>) {
    if let Some(dot) = name.rfind('.')
        && dot > 0
        && dot + 1 < name.len()
    {
        return (&name[..dot], Some(&name[dot..]));
    }
    (name, None)
}

pub(crate) fn file_kind_color(name: &str, p: SeltPalette) -> Color {
    let ext = name.rsplit('.').next().unwrap_or("").to_ascii_lowercase();
    match ext.as_str() {
        "rs" | "ts" | "tsx" | "js" | "jsx" | "py" | "go" | "c" | "cpp" => p.purple,
        "toml" | "json" | "yaml" | "yml" | "lock" => p.yellow,
        "md" | "txt" | "rst" => p.green,
        _ => p.text_dim,
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ExplorerClipboard {
    pub(crate) project_root: PathBuf,
    pub(crate) rel_path: String,
    pub(crate) is_dir: bool,
    pub(crate) cut: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct RenameTarget {
    pub(crate) rel_path: String,
    pub(crate) is_dir: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct DeleteTarget {
    pub(crate) rel_path: String,
    pub(crate) is_dir: bool,
}

pub(crate) fn parent_dir_of(rel_path: &str) -> &str {
    rel_path
        .rsplit_once('/')
        .map(|(parent, _)| parent)
        .unwrap_or("")
}

pub(crate) fn base_name_of(rel_path: &str) -> &str {
    rel_path.rsplit('/').next().unwrap_or(rel_path)
}

impl AppState {
    pub(crate) fn start_new_entry_in(
        &mut self,
        kind: NewEntryKind,
        parent_dir: Option<&str>,
        tx: &mut Tx,
    ) {
        if self.active_root().is_none() {
            self.status_message = Some("Open a project folder first".to_string());
            return;
        }
        self.terminal_fullscreen = false;
        self.show_explorer = true;
        self.rename_target = None;
        self.pending_delete = None;
        self.new_entry_kind = Some(kind);
        if let Some(dir) = parent_dir
            && !dir.is_empty()
        {
            self.expanded_dirs.insert(dir.to_string());
            self.refresh_tree();
            let prefix = format!("{dir}/");
            let len = prefix.len();
            self.new_entry_input = TextEdit::new(&prefix);
            self.new_entry_input.set_caret(len);
        } else {
            self.new_entry_input = TextEdit::new("");
        }
        tx.focus("explorer-new-input", false);
    }

    pub(crate) fn start_rename_entry(&mut self, rel_path: &str, is_dir: bool, tx: &mut Tx) {
        self.show_explorer = true;
        self.new_entry_kind = None;
        self.pending_delete = None;
        let name = base_name_of(rel_path);
        let mut edit = TextEdit::new(name);
        if !is_dir
            && let Some(dot) = name.rfind('.')
            && dot > 0
        {
            edit.set_selection(0, dot);
        } else {
            edit.set_selection(0, name.len());
        }
        self.rename_target = Some(RenameTarget {
            rel_path: rel_path.to_string(),
            is_dir,
        });
        self.rename_input = edit;
        tx.focus("explorer-rename-input", false);
    }

    pub(crate) fn cancel_rename_entry(&mut self) {
        self.rename_target = None;
        self.rename_input = TextEdit::new("");
    }

    pub(crate) fn confirm_rename_entry(&mut self) {
        let Some(target) = self.rename_target.clone() else {
            return;
        };
        let Some(root) = self.active_root() else {
            return;
        };
        let new_name = self.rename_input.text.trim().to_string();
        if new_name.is_empty()
            || new_name.contains(['/', '\\'])
            || new_name == "."
            || new_name == ".."
        {
            self.status_message = Some("Invalid name".to_string());
            return;
        }
        let parent = parent_dir_of(&target.rel_path);
        let to_rel = if parent.is_empty() {
            new_name
        } else {
            format!("{parent}/{new_name}")
        };
        if to_rel == target.rel_path {
            self.cancel_rename_entry();
            return;
        }

        let lease = match self.leases.acquire(&root, "editor") {
            Ok(lease) => lease,
            Err(err) => {
                self.status_message = Some(err.to_string());
                return;
            }
        };
        let res = WorkspaceManager::rename_entry(&root, &target.rel_path, &to_rel);
        self.leases.release(&lease);

        match res {
            Ok(()) => {
                self.remap_open_editor_and_lsp(&root, &target.rel_path, &to_rel);
                self.remap_expanded_and_clipboard(&target.rel_path, &to_rel);
                self.cancel_rename_entry();
                self.refresh_tree();
                self.status_message = Some(format!("Renamed to {to_rel}"));
            }
            Err(err) => {
                self.status_message = Some(format!("Rename failed: {err}"));
            }
        }
    }

    pub(crate) fn request_delete_entry(&mut self, rel_path: &str, is_dir: bool, tx: &mut Tx) {
        self.show_explorer = true;
        self.new_entry_kind = None;
        self.cancel_rename_entry();
        self.pending_delete = Some(DeleteTarget {
            rel_path: rel_path.to_string(),
            is_dir,
        });
        tx.focus_when_shown("explorer-delete-confirm", false);
    }

    pub(crate) fn cancel_delete_entry(&mut self) {
        self.pending_delete = None;
    }

    pub(crate) fn confirm_delete_entry(&mut self) {
        let Some(target) = self.pending_delete.clone() else {
            return;
        };
        let Some(root) = self.active_root() else {
            return;
        };
        let lease = match self.leases.acquire(&root, "editor") {
            Ok(lease) => lease,
            Err(err) => {
                self.status_message = Some(err.to_string());
                return;
            }
        };
        let res = WorkspaceManager::delete_entry(&root, &target.rel_path);
        self.leases.release(&lease);

        match res {
            Ok(()) => {
                let storage_key = self
                    .workspace
                    .active_project()
                    .map(|p| p.storage_key.clone());
                let closed = self.editor.close_paths_under(&target.rel_path);
                for (rel_path, language) in closed {
                    if let Some(key) = &storage_key {
                        self.pending_draft_writes
                            .remove(&format!("{key}::{rel_path}"));
                        let _ = self.drafts.clear_draft(key, &rel_path);
                    }
                    self.lsp.did_close(&root, &rel_path, &language);
                }
                let prefix = format!("{}/", target.rel_path);
                self.expanded_dirs
                    .retain(|d| d != &target.rel_path && !d.starts_with(&prefix));
                if let Some(project) = self.workspace.active_project_mut() {
                    project
                        .mine_paths
                        .retain(|p| p != &target.rel_path && !p.starts_with(&prefix));
                }
                self.workspace.persist_active_mine_paths();
                if self.explorer_clipboard.as_ref().is_some_and(|clip| {
                    clip.project_root == root
                        && (clip.rel_path == target.rel_path || clip.rel_path.starts_with(&prefix))
                }) {
                    self.explorer_clipboard = None;
                }
                self.pending_delete = None;
                self.refresh_tree();
                self.status_message = Some(format!("Deleted {}", target.rel_path));
            }
            Err(err) => {
                self.status_message = Some(format!("Delete failed: {err}"));
            }
        }
    }

    pub(crate) fn explorer_copy_entry(&mut self, rel_path: &str, is_dir: bool, cut: bool) {
        let Some(root) = self.active_root() else {
            return;
        };
        self.explorer_clipboard = Some(ExplorerClipboard {
            project_root: root,
            rel_path: rel_path.to_string(),
            is_dir,
            cut,
        });
        self.status_message = Some(format!("{} {rel_path}", if cut { "Cut" } else { "Copied" }));
    }

    pub(crate) fn explorer_can_paste(&self) -> bool {
        self.active_root().is_some_and(|root| {
            self.explorer_clipboard
                .as_ref()
                .is_some_and(|clip| clip.project_root == root)
        })
    }

    pub(crate) fn explorer_paste_into(&mut self, dest_dir: &str) {
        let Some(root) = self.active_root() else {
            return;
        };
        let Some(clip) = self.explorer_clipboard.clone() else {
            return;
        };
        if clip.project_root != root {
            self.status_message = Some("Clipboard belongs to another project".to_string());
            return;
        }
        let base_name = base_name_of(&clip.rel_path);
        let lease = match self.leases.acquire(&root, "editor") {
            Ok(lease) => lease,
            Err(err) => {
                self.status_message = Some(err.to_string());
                return;
            }
        };

        let res: Result<String, String> = if clip.cut {
            let dst = if dest_dir.is_empty() {
                base_name.to_string()
            } else {
                format!("{dest_dir}/{base_name}")
            };
            if dst == clip.rel_path {
                Ok(dst)
            } else {
                WorkspaceManager::rename_entry(&root, &clip.rel_path, &dst)
                    .map(|()| dst)
                    .map_err(|e| e.to_string())
            }
        } else {
            WorkspaceManager::next_available_copy_name(&root, dest_dir, base_name)
                .and_then(|dst| {
                    WorkspaceManager::copy_entry(&root, &clip.rel_path, &dst).map(|()| dst)
                })
                .map_err(|e| e.to_string())
        };
        self.leases.release(&lease);

        match res {
            Ok(dst) => {
                if clip.cut {
                    if dst != clip.rel_path {
                        self.remap_open_editor_and_lsp(&root, &clip.rel_path, &dst);
                        self.remap_expanded_and_clipboard(&clip.rel_path, &dst);
                    }
                    self.explorer_clipboard = None;
                }
                if !dest_dir.is_empty() {
                    self.expanded_dirs.insert(dest_dir.to_string());
                }
                self.refresh_tree();
                self.status_message = Some(format!("Pasted {dst}"));
            }
            Err(err) => {
                self.status_message = Some(format!("Paste failed: {err}"));
            }
        }
    }

    pub(crate) fn explorer_duplicate_entry(&mut self, rel_path: &str) {
        let Some(root) = self.active_root() else {
            return;
        };
        let parent = parent_dir_of(rel_path);
        let base_name = base_name_of(rel_path);
        let lease = match self.leases.acquire(&root, "editor") {
            Ok(lease) => lease,
            Err(err) => {
                self.status_message = Some(err.to_string());
                return;
            }
        };
        let res = WorkspaceManager::next_available_copy_name(&root, parent, base_name)
            .and_then(|dst| WorkspaceManager::copy_entry(&root, rel_path, &dst).map(|()| dst));
        self.leases.release(&lease);

        match res {
            Ok(dst) => {
                self.refresh_tree();
                self.status_message = Some(format!("Duplicated to {dst}"));
            }
            Err(err) => {
                self.status_message = Some(format!("Duplicate failed: {err}"));
            }
        }
    }

    pub(crate) fn explorer_toggle_mine(&mut self, rel_path: &str) {
        match self.workspace.toggle_mine(rel_path) {
            Ok(marked) => {
                self.refresh_tree();
                self.status_message = Some(if marked {
                    format!("Marked {rel_path} as Mine")
                } else {
                    format!("Unmarked {rel_path}")
                });
            }
            Err(err) => {
                self.status_message = Some(format!("Mine toggle failed: {err}"));
            }
        }
    }

    pub(crate) fn explorer_reveal_in_os(&mut self, rel_path: &str) {
        let Some(root) = self.active_root() else {
            return;
        };
        let full = root.join(rel_path);
        #[cfg(target_os = "macos")]
        {
            if let Err(err) = Command::new("open").arg("-R").arg(&full).spawn() {
                self.status_message = Some(format!("Reveal failed: {err}"));
            }
        }
        #[cfg(target_os = "windows")]
        {
            let arg = format!("/select,{}", full.display());
            if let Err(err) = Command::new("explorer").arg(arg).spawn() {
                self.status_message = Some(format!("Reveal failed: {err}"));
            }
        }
        #[cfg(all(not(target_os = "macos"), not(target_os = "windows")))]
        {
            let dir = if full.is_dir() {
                full.as_path()
            } else {
                full.parent().unwrap_or(full.as_path())
            };
            if let Err(err) = Command::new("xdg-open").arg(dir).spawn() {
                self.status_message = Some(format!("Reveal failed: {err}"));
            }
        }
    }

    fn remap_open_editor_and_lsp(
        &mut self,
        root: &std::path::Path,
        from_rel: &str,
        to_rel: &str,
    ) {
        let prefix = format!("{from_rel}/");
        let affected: Vec<(String, String, String, Option<String>)> = self
            .editor
            .tabs
            .iter()
            .filter_map(|tab| {
                let new_rel = if tab.rel_path == from_rel {
                    Some(to_rel.to_string())
                } else {
                    tab.rel_path
                        .strip_prefix(&prefix)
                        .map(|rest| format!("{to_rel}/{rest}"))
                }?;
                match &tab.content {
                    selt_editor::model::EditorContent::Code { language, edit, .. } => Some((
                        tab.rel_path.clone(),
                        new_rel,
                        language.clone(),
                        tab.dirty.then(|| edit.text.clone()),
                    )),
                    _ => None,
                }
            })
            .collect();
        let storage_key = self
            .workspace
            .active_project()
            .map(|p| p.storage_key.clone());
        for (old_rel, new_rel, old_lang, dirty_text) in &affected {
            self.lsp.did_close(root, old_rel, old_lang);
            if let Some(key) = &storage_key {
                self.pending_draft_writes
                    .remove(&format!("{key}::{old_rel}"));
                let _ = self.drafts.clear_draft(key, old_rel);
                if let Some(text) = dirty_text {
                    let _ = self.drafts.save_draft(key, new_rel, text);
                }
            }
        }
        self.editor.remap_renamed_path(from_rel, to_rel);
        for (_, new_rel, _, _) in affected {
            if let Some(tab) = self.editor.tabs.iter().find(|t| t.rel_path == new_rel)
                && let selt_editor::model::EditorContent::Code {
                    language,
                    edit,
                    version,
                    ..
                } = &tab.content
            {
                self.lsp
                    .did_open(root, &new_rel, language, *version, &edit.text);
            }
        }
    }

    fn remap_expanded_and_clipboard(&mut self, from_rel: &str, to_rel: &str) {
        let prefix = format!("{from_rel}/");
        let prev_expanded = std::mem::take(&mut self.expanded_dirs);
        for d in prev_expanded {
            if d == from_rel {
                self.expanded_dirs.insert(to_rel.to_string());
            } else if let Some(rest) = d.strip_prefix(&prefix) {
                self.expanded_dirs.insert(format!("{to_rel}/{rest}"));
            } else {
                self.expanded_dirs.insert(d);
            }
        }
        if let Some(sel) = self.explorer_kbd.selected_rel.as_deref() {
            if sel == from_rel {
                self.explorer_kbd.selected_rel = Some(to_rel.to_string());
            } else if let Some(rest) = sel.strip_prefix(&prefix) {
                self.explorer_kbd.selected_rel = Some(format!("{to_rel}/{rest}"));
            }
        }
        if let Some(project) = self.workspace.active_project_mut() {
            let prev_mine = std::mem::take(&mut project.mine_paths);
            for path in prev_mine {
                if path == from_rel {
                    project.mine_paths.insert(to_rel.to_string());
                } else if let Some(rest) = path.strip_prefix(&prefix) {
                    project.mine_paths.insert(format!("{to_rel}/{rest}"));
                } else {
                    project.mine_paths.insert(path);
                }
            }
        }
        self.workspace.persist_active_mine_paths();
        if let Some(clip) = &mut self.explorer_clipboard {
            if clip.rel_path == from_rel {
                clip.rel_path = to_rel.to_string();
            } else if let Some(rest) = clip.rel_path.strip_prefix(&prefix) {
                clip.rel_path = format!("{to_rel}/{rest}");
            }
        }
    }
}
