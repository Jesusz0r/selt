//! Tab lifecycle, dirty tracking, live disk reload, diff toggling, and image/PDF decoding.

use std::collections::BTreeMap;
use std::sync::Arc;

use rune::{ImageCache, PdfPreview, Pixels, TextEdit};
use rune_kit_core::diff::{DiffMode, DiffState, FileDiff};

use crate::kit::language_for_path;
use crate::model::{EditorContent, EditorDiagnostic, EditorTab};

const PDF_PREVIEW_MAX_EDGE_PX: u32 = 1600;

pub struct EditorState {
    pub tabs: Vec<EditorTab>,
    pub active: Option<usize>,
    pub word_wrap: bool,
    pub show_minimap: bool,
    pub font_size: u8,
    pub font_family: String,
    pub find_open: bool,
    pub find_input: TextEdit,
    pub find_matches: Vec<(usize, usize)>,
    pub find_index: Option<usize>,
    image_cache: ImageCache,
    diagnostics_by_path: BTreeMap<String, Vec<EditorDiagnostic>>,
    next_id: u64,
}

impl Default for EditorState {
    fn default() -> Self {
        Self::new(Arc::new(|| {}))
    }
}

impl EditorState {
    pub fn new(waker: Arc<dyn Fn() + Send + Sync>) -> Self {
        Self {
            tabs: Vec::new(),
            active: None,
            word_wrap: false,
            show_minimap: true,
            font_size: 13,
            font_family: String::new(),
            find_open: false,
            find_input: TextEdit::new(""),
            find_matches: Vec::new(),
            find_index: None,
            image_cache: ImageCache::new(waker),
            diagnostics_by_path: BTreeMap::new(),
            next_id: 1,
        }
    }

    pub fn set_waker(&mut self, waker: Arc<dyn Fn() + Send + Sync>) {
        self.image_cache = ImageCache::new(waker);
    }

    pub(crate) fn alloc_id(&mut self) -> String {
        let id = self.next_id;
        self.next_id += 1;
        format!("tab-{id}")
    }

    fn title_of(rel_path: &str) -> String {
        rel_path.rsplit('/').next().unwrap_or(rel_path).to_string()
    }

    pub fn active_tab(&self) -> Option<&EditorTab> {
        self.active.and_then(|idx| self.tabs.get(idx))
    }

    pub fn active_tab_mut(&mut self) -> Option<&mut EditorTab> {
        self.active.and_then(|idx| self.tabs.get_mut(idx))
    }

    pub fn active_text_edit_mut(&mut self) -> Option<&mut TextEdit> {
        let tab = self.active_tab_mut()?;
        if tab.read_only {
            return None;
        }
        match &mut tab.content {
            EditorContent::Code { edit, .. } => Some(edit),
            _ => None,
        }
    }

    /// Returns the active code `TextEdit` even when the tab is read-only (for Copy, Select All, Find).
    pub fn active_text_edit_any_mut(&mut self) -> Option<&mut TextEdit> {
        match &mut self.active_tab_mut()?.content {
            EditorContent::Code { edit, .. } => Some(edit),
            _ => None,
        }
    }

    pub fn active_diff_state_mut(&mut self) -> Option<&mut DiffState> {
        let tab = self.active_tab_mut()?;
        match &mut tab.content {
            EditorContent::Code { diff_state, .. } => Some(diff_state),
            _ => None,
        }
    }

    pub fn open_text(&mut self, rel_path: &str, content: &str, preview: bool) -> usize {
        if let Some(existing_idx) = self.tabs.iter().position(|t| t.rel_path == rel_path) {
            if !preview {
                self.tabs[existing_idx].is_preview = false;
            }
            self.active = Some(existing_idx);
            return existing_idx;
        }

        let language = language_for_path(rel_path).to_string();
        let diagnostics = self
            .diagnostics_by_path
            .get(rel_path)
            .cloned()
            .unwrap_or_default();
        let id = self.alloc_id();
        let tab = EditorTab {
            id,
            rel_path: rel_path.to_string(),
            title: Self::title_of(rel_path),
            is_preview: preview,
            read_only: false,
            dirty: false,
            disk_conflict: false,
            diagnostics,
            content: EditorContent::Code {
                edit: Box::new(TextEdit::new(content)),
                saved_text: content.to_string(),
                version: 1,
                language,
                show_diff: false,
                diff_state: Box::new(DiffState::default()),
            },
        };

        if preview && let Some(prev_idx) = self.tabs.iter().position(|t| t.is_preview && !t.dirty) {
            self.tabs[prev_idx] = tab;
            self.active = Some(prev_idx);
            return prev_idx;
        }

        self.tabs.push(tab);
        let idx = self.tabs.len() - 1;
        self.active = Some(idx);
        idx
    }

    pub fn open_image(&mut self, rel_path: &str, bytes: Vec<u8>) -> usize {
        if let Some(existing_idx) = self.tabs.iter().position(|t| t.rel_path == rel_path) {
            self.active = Some(existing_idx);
            return existing_idx;
        }
        let image = self.image_cache.load(bytes);
        let id = self.alloc_id();
        let tab = EditorTab {
            id,
            rel_path: rel_path.to_string(),
            title: Self::title_of(rel_path),
            is_preview: false,
            read_only: false,
            dirty: false,
            disk_conflict: false,
            diagnostics: Vec::new(),
            content: EditorContent::Image { image, zoom: 1.0 },
        };
        self.tabs.push(tab);
        let idx = self.tabs.len() - 1;
        self.active = Some(idx);
        idx
    }

    pub fn open_pdf(&mut self, rel_path: &str, bytes: Vec<u8>) -> usize {
        if let Some(existing_idx) = self.tabs.iter().position(|t| t.rel_path == rel_path) {
            self.active = Some(existing_idx);
            return existing_idx;
        }
        let (preview, page_count, rendered_page, error) = match PdfPreview::open(Arc::from(bytes)) {
            Ok(doc) => {
                let count = doc.page_count();
                let rendered = if count > 0 {
                    doc.rasterize(0, PDF_PREVIEW_MAX_EDGE_PX)
                        .ok()
                        .map(|img| Pixels::from_rgba(img.width, img.height, img.rgba))
                } else {
                    None
                };
                (Some(Arc::new(doc)), count, rendered, None)
            }
            Err(err) => (None, 0, None, Some(err.to_string())),
        };
        let id = self.alloc_id();
        let tab = EditorTab {
            id,
            rel_path: rel_path.to_string(),
            title: Self::title_of(rel_path),
            is_preview: false,
            read_only: false,
            dirty: false,
            disk_conflict: false,
            diagnostics: Vec::new(),
            content: EditorContent::Pdf {
                preview,
                page: 0,
                page_count,
                rendered_page,
                error,
            },
        };
        self.tabs.push(tab);
        let idx = self.tabs.len() - 1;
        self.active = Some(idx);
        idx
    }

    pub fn step_pdf_page(&mut self, delta: isize) {
        let Some(tab) = self.active_tab_mut() else {
            return;
        };
        let EditorContent::Pdf {
            preview: Some(doc),
            page,
            page_count,
            rendered_page,
            ..
        } = &mut tab.content
        else {
            return;
        };
        if *page_count == 0 {
            return;
        }
        let next = (*page as isize + delta).clamp(0, (*page_count as isize) - 1) as usize;
        if next != *page {
            *page = next;
            *rendered_page = doc
                .rasterize(next, PDF_PREVIEW_MAX_EDGE_PX)
                .ok()
                .map(|img| Pixels::from_rgba(img.width, img.height, img.rgba));
        }
    }

    pub fn adjust_image_zoom(&mut self, factor: f32) {
        let Some(tab) = self.active_tab_mut() else {
            return;
        };
        if let EditorContent::Image { zoom, .. } = &mut tab.content {
            if factor == 0.0 {
                *zoom = 1.0;
            } else {
                *zoom = (*zoom * factor).clamp(0.25, 4.0);
            }
        }
    }

    pub fn sync_dirty_after_edit(&mut self) -> Option<(String, String, i32, String)> {
        let tab = self.active_tab_mut()?;
        if tab.read_only {
            return None;
        }
        let EditorContent::Code {
            edit,
            saved_text,
            version,
            language,
            show_diff,
            diff_state,
        } = &mut tab.content
        else {
            return None;
        };
        let current = edit.text.clone();
        tab.dirty = current != *saved_text;
        if tab.dirty {
            tab.is_preview = false;
        }
        *version += 1;
        if *show_diff {
            let file_diff = FileDiff::from_texts(&tab.rel_path, saved_text, &current);
            diff_state.set_files(vec![file_diff]);
        }
        let result = (tab.rel_path.clone(), language.clone(), *version, current);
        self.refresh_find_matches_if_open();
        Some(result)
    }

    pub fn mark_saved(&mut self, rel_path: &str, saved_content: &str) {
        for tab in &mut self.tabs {
            if tab.rel_path == rel_path
                && let EditorContent::Code {
                    saved_text,
                    show_diff,
                    diff_state,
                    ..
                } = &mut tab.content
            {
                *saved_text = saved_content.to_string();
                tab.dirty = false;
                tab.disk_conflict = false;
                tab.is_preview = false;
                if *show_diff {
                    diff_state.set_files(Vec::new());
                }
            }
        }
    }

    /// Applies an external disk update without clobbering unsaved user edits.
    pub fn apply_disk_change(&mut self, rel_path: &str, disk_text: &str) {
        for tab in &mut self.tabs {
            if tab.rel_path == rel_path
                && !tab.read_only
                && let EditorContent::Code {
                    edit,
                    saved_text,
                    version,
                    show_diff,
                    diff_state,
                    ..
                } = &mut tab.content
            {
                if tab.dirty {
                    tab.disk_conflict = true;
                } else if edit.text != disk_text {
                    **edit = TextEdit::new(disk_text);
                    *saved_text = disk_text.to_string();
                    *version += 1;
                    tab.disk_conflict = false;
                    if *show_diff {
                        diff_state.set_files(Vec::new());
                    }
                }
            }
        }
    }

    pub fn toggle_diff(&mut self) {
        let Some(tab) = self.active_tab_mut() else {
            return;
        };
        let rel_path = tab.rel_path.clone();
        if let EditorContent::Code {
            edit,
            saved_text,
            show_diff,
            diff_state,
            ..
        } = &mut tab.content
        {
            *show_diff = !*show_diff;
            if *show_diff {
                let file_diff = FileDiff::from_texts(&rel_path, saved_text, &edit.text);
                diff_state.set_files(vec![file_diff]);
                diff_state.set_mode(DiffMode::Split);
            }
        }
    }

    pub fn set_diagnostics(&mut self, rel_path: &str, items: Vec<EditorDiagnostic>) {
        if items.is_empty() {
            self.diagnostics_by_path.remove(rel_path);
        } else {
            self.diagnostics_by_path
                .insert(rel_path.to_string(), items.clone());
        }
        for tab in &mut self.tabs {
            if tab.rel_path == rel_path {
                tab.diagnostics = items.clone();
            }
        }
    }

    pub fn close_tab(&mut self, index: usize) -> Option<(String, String)> {
        if index >= self.tabs.len() {
            return None;
        }
        let removed = self.tabs.remove(index);
        self.active = if self.tabs.is_empty() {
            None
        } else {
            match self.active {
                Some(active) if active == index => Some(index.min(self.tabs.len() - 1)),
                Some(active) if active > index => Some(active - 1),
                other => other,
            }
        };
        let result = match removed.content {
            EditorContent::Code { language, .. } => Some((removed.rel_path, language)),
            _ => None,
        };
        self.refresh_find_matches_if_open();
        result
    }

    pub fn move_tab(&mut self, from: usize, to: usize) {
        if from >= self.tabs.len() || to >= self.tabs.len() || from == to {
            return;
        }
        let item = self.tabs.remove(from);
        self.tabs.insert(to, item);
        self.active = Some(to);
    }

    pub fn dirty_paths(&self) -> Vec<String> {
        self.tabs
            .iter()
            .filter(|t| t.dirty)
            .map(|t| t.rel_path.clone())
            .collect()
    }

    pub fn pin_tab(&mut self, index: usize) {
        if let Some(tab) = self.tabs.get_mut(index) {
            tab.is_preview = false;
        }
    }

    pub fn close_other_tabs(&mut self, keep_index: usize) -> Vec<(String, String)> {
        if keep_index >= self.tabs.len() {
            return Vec::new();
        }
        let mut closed = Vec::new();
        let mut kept = None;
        for (idx, tab) in self.tabs.drain(..).enumerate() {
            if idx == keep_index {
                kept = Some(tab);
            } else if let EditorContent::Code { language, .. } = tab.content {
                closed.push((tab.rel_path, language));
            }
        }
        if let Some(tab) = kept {
            self.tabs.push(tab);
            self.active = Some(0);
        } else {
            self.active = None;
        }
        self.refresh_find_matches_if_open();
        closed
    }

    pub fn close_tabs_range(&mut self, range: std::ops::Range<usize>) -> Vec<(String, String)> {
        let (start, end) = (
            range.start.min(self.tabs.len()),
            range.end.min(self.tabs.len()),
        );
        if start >= end {
            return Vec::new();
        }
        let removed = end - start;
        let closed = self
            .tabs
            .drain(start..end)
            .filter_map(|t| match t.content {
                EditorContent::Code { language, .. } => Some((t.rel_path, language)),
                _ => None,
            })
            .collect();
        self.active = if self.tabs.is_empty() {
            None
        } else {
            match self.active {
                Some(active) if active >= end => Some(active - removed),
                Some(active) if active >= start => Some(start.min(self.tabs.len() - 1)),
                Some(active) => Some(active.min(self.tabs.len() - 1)),
                None => Some(0),
            }
        };
        self.refresh_find_matches_if_open();
        closed
    }

    pub fn apply_disk_deleted(&mut self, rel_path: &str) {
        let mut to_close = Vec::new();
        for (i, tab) in self
            .tabs
            .iter_mut()
            .enumerate()
            .filter(|(_, t)| t.rel_path == rel_path)
        {
            if tab.dirty {
                tab.disk_conflict = true;
            } else {
                to_close.push(i);
            }
        }
        for i in to_close.into_iter().rev() {
            let _ = self.close_tab(i);
        }
    }

    pub fn remap_renamed_path(&mut self, from_rel: &str, to_rel: &str) {
        let prefix = format!("{from_rel}/");
        for tab in &mut self.tabs {
            let mut changed = false;
            if tab.rel_path == from_rel {
                tab.rel_path = to_rel.to_string();
                tab.title = Self::title_of(to_rel);
                changed = true;
            } else if let Some(rest) = tab.rel_path.strip_prefix(&prefix) {
                let updated = format!("{to_rel}/{rest}");
                tab.rel_path = updated;
                tab.title = Self::title_of(&tab.rel_path);
                changed = true;
            }
            if changed && let EditorContent::Code { language, .. } = &mut tab.content {
                *language = language_for_path(&tab.rel_path).to_string();
            }
        }
        let mut remapped = BTreeMap::new();
        for (path, diags) in std::mem::take(&mut self.diagnostics_by_path) {
            if path == from_rel {
                remapped.insert(to_rel.to_string(), diags);
            } else if let Some(rest) = path.strip_prefix(&prefix) {
                remapped.insert(format!("{to_rel}/{rest}"), diags);
            } else {
                remapped.insert(path, diags);
            }
        }
        self.diagnostics_by_path = remapped;
    }

    pub fn close_paths_under(&mut self, rel_path: &str) -> Vec<(String, String)> {
        let prefix = format!("{rel_path}/");
        let active_rel = self.active_tab().map(|t| t.rel_path.clone());
        let mut closed = Vec::new();
        let mut kept = Vec::with_capacity(self.tabs.len());
        for tab in self.tabs.drain(..) {
            if tab.rel_path == rel_path || tab.rel_path.starts_with(&prefix) {
                if let EditorContent::Code { language, .. } = tab.content {
                    closed.push((tab.rel_path, language));
                }
            } else {
                kept.push(tab);
            }
        }
        self.tabs = kept;
        self.active = if self.tabs.is_empty() {
            None
        } else if let Some(prev) = active_rel
            && let Some(pos) = self.tabs.iter().position(|t| t.rel_path == prev)
        {
            Some(pos)
        } else {
            Some(self.active.unwrap_or(0).min(self.tabs.len() - 1))
        };
        closed
    }

    pub fn open_find(&mut self) {
        if let Some(tab) = self.active_tab_mut()
            && let EditorContent::Code { show_diff, .. } = &mut tab.content
        {
            *show_diff = false;
        }
        self.find_open = true;
        if let Some(edit) = self.active_text_edit_any_mut() {
            let sel = edit.selected();
            if !sel.is_empty() && !sel.contains('\n') {
                self.find_input = TextEdit::new(sel);
            }
        }
        let len = self.find_input.text.len();
        self.find_input.set_selection(0, len);
        self.refresh_find_matches();
    }

    pub fn close_find(&mut self) {
        self.find_open = false;
    }

    pub fn refresh_find_matches(&mut self) {
        let query = self.find_input.text.clone();
        let matches = self
            .active_tab()
            .and_then(|t| match &t.content {
                EditorContent::Code { edit, .. } => Some(find_case_insensitive(&edit.text, &query)),
                _ => None,
            })
            .unwrap_or_default();
        self.find_matches = matches;
        if self.find_matches.is_empty() {
            self.find_index = None;
        } else {
            self.find_index = Some(0);
            self.select_current_find_match();
        }
    }

    pub fn step_find(&mut self, forward: bool) {
        if self.find_matches.is_empty() {
            self.find_index = None;
            return;
        }
        let len = self.find_matches.len();
        let next = match (self.find_index, forward) {
            (Some(i), true) => (i + 1) % len,
            (Some(i), false) => (i + len - 1) % len,
            (None, true) => 0,
            (None, false) => len - 1,
        };
        self.find_index = Some(next);
        self.select_current_find_match();
    }

    fn select_current_find_match(&mut self) {
        let Some(idx) = self.find_index else {
            return;
        };
        let Some(&(start, end)) = self.find_matches.get(idx) else {
            return;
        };
        if let Some(edit) = self.active_text_edit_any_mut() {
            edit.set_selection(start, end);
        }
    }

    pub fn refresh_find_matches_if_open(&mut self) {
        if !self.find_open {
            return;
        }
        let query = self.find_input.text.clone();
        self.find_matches = self
            .active_tab()
            .and_then(|t| match &t.content {
                EditorContent::Code { edit, .. } => Some(find_case_insensitive(&edit.text, &query)),
                _ => None,
            })
            .unwrap_or_default();
        if self.find_matches.is_empty() {
            self.find_index = None;
        } else {
            self.find_index = Some(
                self.find_index
                    .unwrap_or(0)
                    .min(self.find_matches.len().saturating_sub(1)),
            );
        }
    }

    /// Estimate the vertical scroll offset (in pixels) that brings the active code caret
    /// near the top of `"editor-code-scroll"` with 3 lines of context above.
    pub fn scroll_y_for_active_caret(&self) -> Option<f32> {
        let tab = self.active_tab()?;
        let EditorContent::Code { edit, .. } = &tab.content else {
            return None;
        };
        let caret = edit.focus.min(edit.text.len());
        let line_idx = edit.text[..caret].bytes().filter(|&b| b == b'\n').count();
        let line_h = (f32::from(self.font_size.clamp(10, 20)) * 1.45).round();
        Some((line_idx.saturating_sub(3) as f32) * line_h)
    }

    pub fn scroll_active_caret_into_view(&self, tx: &mut rune::Tx) {
        if let Some(y) = self.scroll_y_for_active_caret() {
            tx.scroll_to_y("editor-code-scroll", y);
        }
    }

    /// Place the active code editor caret at a 1-based line and column (clamped safely).
    pub fn goto_line_col(&mut self, line: usize, col: usize) {
        let Some(edit) = self.active_text_edit_any_mut() else {
            return;
        };
        let target_line = line.max(1);
        let target_col = col.max(1);
        let mut current_line = 1usize;
        let mut line_start = 0usize;
        for (idx, ch) in edit.text.char_indices() {
            if current_line == target_line {
                break;
            }
            if ch == '\n' {
                current_line += 1;
                line_start = idx + 1;
            }
        }
        if current_line < target_line {
            let end = edit.text.len();
            edit.set_selection(end, end);
            return;
        }
        let line_slice = &edit.text[line_start..];
        let line_end_rel = line_slice.find('\n').unwrap_or(line_slice.len());
        let line_text = &line_slice[..line_end_rel];
        let mut offset = line_start + line_end_rel;
        for (col_idx, (rel_idx, _)) in line_text.char_indices().enumerate() {
            if col_idx + 1 >= target_col {
                offset = line_start + rel_idx;
                break;
            }
        }
        edit.set_selection(offset, offset);
    }
}

fn find_case_insensitive(haystack: &str, needle: &str) -> Vec<(usize, usize)> {
    if needle.is_empty() {
        return Vec::new();
    }
    let needle_chars: Vec<char> = needle.chars().flat_map(|c| c.to_lowercase()).collect();
    if needle_chars.is_empty() {
        return Vec::new();
    }
    let mut matches = Vec::new();
    let starts: Vec<(usize, char)> = haystack.char_indices().collect();
    let mut i = 0;
    while i < starts.len() {
        let mut h_idx = i;
        let mut matched = true;
        let mut pending: Vec<char> = Vec::new();
        for &nc in &needle_chars {
            if pending.is_empty() {
                let Some((_, hc)) = starts.get(h_idx) else {
                    matched = false;
                    break;
                };
                pending.extend(hc.to_lowercase());
                h_idx += 1;
            }
            if pending.first().copied() == Some(nc) {
                pending.remove(0);
            } else {
                matched = false;
                break;
            }
        }
        if matched && pending.is_empty() {
            let start_byte = starts[i].0;
            let end_byte = starts.get(h_idx).map(|(b, _)| *b).unwrap_or(haystack.len());
            matches.push((start_byte, end_byte));
            i = h_idx;
        } else {
            i += 1;
        }
    }
    matches
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preview_tab_reuses_clean_slot_and_pins_on_edit() {
        let mut st = EditorState::default();
        st.open_text("a.rs", "fn a() {}\n", true);
        assert_eq!(st.tabs.len(), 1);
        assert!(st.tabs[0].is_preview);

        // Opening another preview tab replaces the clean preview tab.
        st.open_text("b.rs", "fn b() {}\n", true);
        assert_eq!(st.tabs.len(), 1);
        assert_eq!(st.tabs[0].rel_path, "b.rs");

        // Editing marks dirty and pins the tab.
        st.active_text_edit_mut()
            .unwrap()
            .text
            .push_str("// edited\n");
        let sync = st.sync_dirty_after_edit().unwrap();
        assert_eq!(sync.0, "b.rs");
        assert!(st.tabs[0].dirty);
        assert!(!st.tabs[0].is_preview);

        // Opening a new preview tab now keeps the dirty pinned tab.
        st.open_text("c.rs", "fn c() {}\n", true);
        assert_eq!(st.tabs.len(), 2);
        assert_eq!(st.active, Some(1));
    }

    #[test]
    fn disk_change_updates_clean_tab_but_preserves_dirty_tab() {
        let mut st = EditorState::default();
        st.open_text("a.rs", "v1\n", false);
        st.apply_disk_change("a.rs", "v2\n");
        assert!(!st.tabs[0].dirty && !st.tabs[0].disk_conflict);
        assert_eq!(st.active_text_edit_mut().unwrap().text, "v2\n");

        // Dirty tab sets disk_conflict without discarding user text.
        st.active_text_edit_mut().unwrap().text = "local edit\n".into();
        st.sync_dirty_after_edit();
        st.apply_disk_change("a.rs", "v3\n");
        assert!(st.tabs[0].dirty && st.tabs[0].disk_conflict);
        assert_eq!(st.active_text_edit_mut().unwrap().text, "local edit\n");

        st.mark_saved("a.rs", "local edit\n");
        assert!(!st.tabs[0].dirty && !st.tabs[0].disk_conflict);
    }

    #[test]
    fn close_and_move_tabs_maintain_active_index() {
        let mut st = EditorState::default();
        st.open_text("a.rs", "a", false);
        st.open_text("b.rs", "b", false);
        st.open_text("c.rs", "c", false);
        assert_eq!(st.active, Some(2));

        st.move_tab(2, 0);
        assert_eq!(st.tabs[0].rel_path, "c.rs");
        assert_eq!(st.active, Some(0));

        st.close_tab(0);
        assert_eq!(st.tabs.len(), 2);
        assert_eq!(st.active, Some(0));
    }

    #[test]
    fn pin_and_close_other_tabs_work() {
        let mut st = EditorState::default();
        st.open_text("a.rs", "a", true);
        st.pin_tab(0);
        assert!(!st.tabs[0].is_preview);

        st.open_text("b.rs", "b", false);
        st.open_text("c.rs", "c", false);
        let closed = st.close_other_tabs(1);
        assert_eq!(closed.len(), 2);
        assert_eq!(st.tabs.len(), 1);
        assert_eq!(st.tabs[0].rel_path, "b.rs");
        assert_eq!(st.active, Some(0));
    }

    #[test]
    fn find_matches_and_step_select_in_active_editor() {
        let mut st = EditorState::default();
        st.open_text("a.rs", "Foo bar foo baz FOO", false);
        st.find_input = TextEdit::new("foo");
        st.open_find();
        assert_eq!(st.find_matches, vec![(0, 3), (8, 11), (16, 19)]);
        assert_eq!(st.find_index, Some(0));
        assert_eq!(st.active_text_edit_mut().unwrap().selected(), "Foo");

        st.step_find(true);
        assert_eq!(st.find_index, Some(1));
        assert_eq!(st.active_text_edit_mut().unwrap().selected(), "foo");

        st.step_find(false);
        assert_eq!(st.find_index, Some(0));
        st.step_find(false);
        assert_eq!(st.find_index, Some(2));
        assert_eq!(st.active_text_edit_mut().unwrap().selected(), "FOO");
    }

    #[test]
    fn remap_and_close_paths_under_update_open_tabs() {
        let mut st = EditorState::default();
        st.open_text("src/a.rs", "fn a() {}", false);
        st.open_text("src/sub/b.rs", "fn b() {}", false);
        st.open_text("README.md", "# Hi", false);

        st.remap_renamed_path("src", "pkg");
        assert_eq!(st.tabs[0].rel_path, "pkg/a.rs");
        assert_eq!(st.tabs[1].rel_path, "pkg/sub/b.rs");
        assert_eq!(st.tabs[2].rel_path, "README.md");

        let closed = st.close_paths_under("pkg");
        assert_eq!(closed.len(), 2);
        assert_eq!(st.tabs.len(), 1);
        assert_eq!(st.tabs[0].rel_path, "README.md");
        assert_eq!(st.active, Some(0));
    }
}
