//! Web Preview session lifecycle and terminal-handoff helpers on `AppState`.

use rune::TextEdit;

use crate::app::{ActivePane, AppState};

impl AppState {
    /// Synchronizes decoded Web Preview frames into Rune `Pixels` handles.
    ///
    /// Returns `true` only when a structural UI rebuild (`view()`) is needed
    /// (new tab frame, frame dimensions changed, tab removed, or URL changed).
    /// Same-size updates patch `Pixels` in-place via `Pixels::update_rects`, which
    /// activates Rune's zero-rebuild pixels-only fast path and partial GPU upload.
    pub(crate) fn sync_preview_pixels(&mut self) -> bool {
        let mut need_rebuild = false;
        let active_id = self
            .previews
            .active_session()
            .map(|s| (s.state.preview_id.clone(), s.state.url.clone()));

        for session in self.previews.sessions() {
            let id = &session.state.preview_id;
            if let Some(frame) = &session.frame
                && self.preview_synced_gen.get(id).copied() != Some(frame.generation)
            {
                let is_new = !self.preview_pixels.contains_key(id);
                let pixels = self.preview_pixels.entry(id.clone()).or_default();
                let same_size = !is_new && pixels.size() == (frame.width, frame.height);
                if same_size {
                    if frame.dirty_rects.is_empty() {
                        pixels.update_rects(
                            frame.width,
                            frame.height,
                            &frame.rgba,
                            &[[0, 0, frame.width, frame.height]],
                        );
                    } else {
                        pixels.update_rects(
                            frame.width,
                            frame.height,
                            &frame.rgba,
                            &frame.dirty_rects,
                        );
                    }
                } else {
                    pixels.set(frame.width, frame.height, frame.rgba.clone());
                    need_rebuild = true;
                }
                self.preview_synced_gen.insert(id.clone(), frame.generation);
            }
        }
        let prev_len = self.preview_pixels.len();
        self.preview_pixels
            .retain(|id, _| self.previews.session_by_id(id).is_some());
        if self.preview_pixels.len() != prev_len {
            need_rebuild = true;
        }
        self.preview_synced_gen
            .retain(|id, _| self.previews.session_by_id(id).is_some());

        if let Some((id, url)) = active_id {
            if url != "about:blank" {
                let key = (id, url.clone());
                if self.preview_synced_url.as_ref() != Some(&key) {
                    self.preview_url_input.text = url;
                    self.preview_synced_url = Some(key);
                    need_rebuild = true;
                }
            }
        } else if self.preview_synced_url.is_some() {
            self.preview_synced_url = None;
            self.preview_url_input.text = "http://localhost:3000".to_string();
            need_rebuild = true;
        }
        need_rebuild
    }

    fn apply_saved_preview_persistence(&mut self, project_id: &str, preview_id: &str) {
        if self
            .prefs
            .preview_persist_projects
            .iter()
            .any(|p| p == project_id)
        {
            let _ = self.previews.set_persistent(preview_id, true);
        }
    }

    pub(crate) fn open_preview_url(&mut self, raw_url: &str) {
        let project_id = self.active_project_key();
        let active_id = self
            .previews
            .active_session()
            .map(|s| s.state.preview_id.clone());
        let res = if let Some(id) = active_id {
            self.previews.navigate(&id, raw_url).map(|()| None)
        } else {
            self.previews.open_preview(&project_id, raw_url).map(Some)
        };
        match res {
            Err(err) => self.status_message = Some(err),
            Ok(new_id) => {
                if let Some(id) = new_id {
                    self.apply_saved_preview_persistence(&project_id, &id);
                }
                self.terminal_fullscreen = false;
                self.clear_right_pane_overlays();
                self.show_editor = false;
                self.show_preview = true;
                self.active_pane = ActivePane::Preview;
                let _ = self.sync_preview_pixels();
            }
        }
    }

    pub(crate) fn open_new_preview_tab(&mut self, raw_url: &str) {
        let project_id = self.active_project_key();
        match self.previews.open_preview(&project_id, raw_url) {
            Ok(id) => {
                self.apply_saved_preview_persistence(&project_id, &id);
                self.terminal_fullscreen = false;
                self.clear_right_pane_overlays();
                self.show_editor = false;
                self.show_preview = true;
                self.active_pane = ActivePane::Preview;
                let _ = self.sync_preview_pixels();
            }
            Err(err) => self.status_message = Some(err),
        }
    }

    pub(crate) fn send_preview_selection_to_terminal(&mut self) {
        if self
            .terminals
            .active_tab()
            .is_none_or(|t| t.exited_code.is_some())
        {
            let msg = "Open an active terminal before sending preview selection".to_string();
            self.push_toast(crate::notifications::ToastTone::Warning, msg.clone());
            self.status_message = Some(msg);
            return;
        }
        let Some((id, picked_rect)) = self.previews.active_session().map(|s| {
            (
                s.state.preview_id.clone(),
                s.picked.as_ref().map(|p| p.rect),
            )
        }) else {
            return;
        };
        let mut image_path_str: Option<String> = None;
        if let Some(rect) = picked_rect
            && let Ok(shot) = self.previews.screenshot(
                &id,
                Some(rect),
                selt_shared::web_preview::ScreenshotFormat::Png,
            )
        {
            if let Ok(png_bytes) = std::fs::read(&shot.image_path) {
                crate::terminal_images::stage_clipboard_image(self, &png_bytes);
            }
            image_path_str = Some(shot.image_path.to_string_lossy().into_owned());
        }
        let note = self.preview_note_input.text.clone();
        let Some(draft) = self.previews.draft_for_selection_with_image(
            &id,
            Some(&note),
            image_path_str.as_deref(),
            self.preview_include_errors,
        ) else {
            return;
        };
        self.terminals.send_paste(&draft);
        self.last_preview_draft = Some(draft);
        self.preview_note_input = TextEdit::new("");
        self.previews.clear_selection(&id);
        self.show_terminal = true;
        self.status_message = Some("Sent preview selection to terminal".to_string());
    }

    pub(crate) fn send_preview_errors_to_terminal(&mut self) {
        if self
            .terminals
            .active_tab()
            .is_none_or(|t| t.exited_code.is_some())
        {
            let msg = "Open an active terminal before sending preview errors".to_string();
            self.push_toast(crate::notifications::ToastTone::Warning, msg.clone());
            self.status_message = Some(msg);
            return;
        }
        let Some(id) = self
            .previews
            .active_session()
            .map(|s| s.state.preview_id.clone())
        else {
            return;
        };
        let note = self.preview_errors_note_input.text.clone();
        let Some(draft) = self.previews.draft_for_errors(&id, Some(&note)) else {
            return;
        };
        self.terminals.send_paste(&draft);
        self.last_preview_draft = Some(draft);
        self.preview_errors_note_input = TextEdit::new("");
        self.preview_errors_open = false;
        self.show_terminal = true;
        self.status_message = Some("Sent preview errors to terminal".to_string());
    }
}
