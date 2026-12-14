//! Data model for open editor tabs, media previews, diffs, and diagnostics.

use std::sync::Arc;

use rune::{Image, PdfPreview, Pixels, TextEdit};
use rune_kit_core::diff::DiffState;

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
        error: Option<String>,
    },
}

pub struct EditorTab {
    pub id: String,
    pub rel_path: String,
    pub title: String,
    pub is_preview: bool,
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
