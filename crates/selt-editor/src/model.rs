//! Data model for open editor tabs, media previews, diffs, and diagnostics.

use std::cell::RefCell;
use std::sync::Arc;

use rune::{Image, PdfPreview, Pixels, TextEdit};
use rune_kit_core::diff::DiffState;

use crate::kit::language_for_path;
use crate::minimap::MinimapCache;
use crate::tabs::EditorState;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EditorDiagnostic {
    pub line: u32,
    pub col: u32,
    pub is_error: bool,
    pub message: String,
    pub source: Option<String>,
}

pub enum EditorContent {
    Code {
        edit: Box<TextEdit>,
        saved_text: String,
        version: i32,
        language: String,
        show_diff: bool,
        diff_state: Box<DiffState>,
        minimap_cache: RefCell<Option<MinimapCache>>,
    },
    Image {
        image: Image,
        zoom: f32,
    },
    Pdf {
        preview: Option<Arc<PdfPreview>>,
        page: usize,
        page_count: usize,
        rendered_page: Option<Pixels>,
        loading: bool,
        zoom: f32,
        error: Option<String>,
    },
}

pub struct EditorTab {
    pub id: String,
    pub rel_path: String,
    pub title: String,
    pub is_preview: bool,
    pub read_only: bool,
    pub dirty: bool,
    pub disk_conflict: bool,
    pub diagnostics: Vec<EditorDiagnostic>,
    pub content: EditorContent,
}

impl EditorTab {
    pub fn is_code(&self) -> bool {
        matches!(self.content, EditorContent::Code { .. })
    }
}

impl EditorState {
    /// Open or focus an immutable read-only code tab for a captured timeline snapshot.
    pub fn open_readonly_snapshot(
        &mut self,
        rel_key: &str,
        title: String,
        content: &str,
        language_hint: &str,
    ) -> usize {
        if let Some(existing_idx) = self.tabs.iter().position(|t| t.rel_path == rel_key) {
            if let EditorContent::Code {
                edit,
                saved_text,
                version,
                minimap_cache,
                ..
            } = &mut self.tabs[existing_idx].content
            {
                **edit = TextEdit::new(content);
                *saved_text = content.to_string();
                *version += 1;
                *minimap_cache.borrow_mut() = None;
            }
            self.tabs[existing_idx].title = title;
            self.tabs[existing_idx].read_only = true;
            self.tabs[existing_idx].dirty = false;
            self.active = Some(existing_idx);
            self.refresh_find_matches_if_open();
            return existing_idx;
        }
        let language = language_for_path(language_hint).to_string();
        let id = self.alloc_id();
        let tab = EditorTab {
            id,
            rel_path: rel_key.to_string(),
            title,
            is_preview: false,
            read_only: true,
            dirty: false,
            disk_conflict: false,
            diagnostics: Vec::new(),
            content: EditorContent::Code {
                edit: Box::new(TextEdit::new(content)),
                saved_text: content.to_string(),
                version: 1,
                language,
                show_diff: false,
                diff_state: Box::new(DiffState::default()),
                minimap_cache: RefCell::new(None),
            },
        };
        self.tabs.push(tab);
        let idx = self.tabs.len() - 1;
        self.active = Some(idx);
        self.refresh_find_matches_if_open();
        idx
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn readonly_snapshot_tab_blocks_mutation_and_disk_reload() {
        let mut st = EditorState::default();
        let idx = st.open_readonly_snapshot(
            "snapshot://term-1/2/src/lib.rs",
            "lib.rs @ #2 (RO)".into(),
            "pub fn snap() {}\n",
            "src/lib.rs",
        );
        assert_eq!(st.active, Some(idx));
        assert!(st.tabs[idx].read_only);
        assert!(st.active_text_edit_mut().is_none());
        assert!(st.sync_dirty_after_edit().is_none());
        st.apply_disk_change("snapshot://term-1/2/src/lib.rs", "mutated");
        match &st.tabs[idx].content {
            EditorContent::Code { edit, language, .. } => {
                assert_eq!(edit.text, "pub fn snap() {}\n");
                assert_eq!(language, "rust");
            }
            _ => panic!("expected code tab"),
        }
    }
}
