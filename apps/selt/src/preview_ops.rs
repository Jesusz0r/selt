//! Web Preview session lifecycle and terminal-handoff helpers on `AppState`.

use rune::TextEdit;

use crate::app::AppState;

impl AppState {
    pub(crate) fn sync_preview_pixels(&mut self) -> bool {
        let mut changed = false;
        let active_id = self
            .previews
            .active_session()
            .map(|s| (s.state.preview_id.clone(), s.state.url.clone()));

        for session in self.previews.sessions() {
            let id = &session.state.preview_id;
            if let Some(frame) = &session.frame
                && self.preview_synced_gen.get(id).copied() != Some(frame.generation)
            {
                let pixels = self.preview_pixels.entry(id.clone()).or_default();
                pixels.set(frame.width, frame.height, frame.rgba.clone());
                self.preview_synced_gen.insert(id.clone(), frame.generation);
                changed = true;
            }
        }
        self.preview_pixels
            .retain(|id, _| self.previews.session_by_id(id).is_some());
        self.preview_synced_gen
            .retain(|id, _| self.previews.session_by_id(id).is_some());

        if let Some((id, url)) = active_id {
            if url != "about:blank" {
                let key = (id, url.clone());
                if self.preview_synced_url.as_ref() != Some(&key) {
                    self.preview_url_input.text = url;
                    self.preview_synced_url = Some(key);
                }
            }
        } else {
            self.preview_synced_url = None;
        }
        changed
    }

    pub(crate) fn open_preview_url(&mut self, raw_url: &str) {
        let project_id = self.active_project_key();
        let active_id = self
            .previews
            .active_session()
            .map(|s| s.state.preview_id.clone());
        let res = if let Some(id) = active_id {
            self.previews.navigate(&id, raw_url)
        } else {
            self.previews.open_preview(&project_id, raw_url).map(|_| ())
        };
        if let Err(err) = res {
            self.status_message = Some(err);
        } else {
            self.show_preview = true;
            let _ = self.sync_preview_pixels();
        }
    }

    pub(crate) fn open_new_preview_tab(&mut self, raw_url: &str) {
        let project_id = self.active_project_key();
        match self.previews.open_preview(&project_id, raw_url) {
            Ok(_) => {
                self.show_preview = true;
                let _ = self.sync_preview_pixels();
            }
            Err(err) => self.status_message = Some(err),
        }
    }

    pub(crate) fn send_preview_selection_to_terminal(&mut self) {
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
        self.status_message = Some("Sent preview selection to terminal".to_string());
    }

    pub(crate) fn send_preview_errors_to_terminal(&mut self) {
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
        self.status_message = Some("Sent preview errors to terminal".to_string());
    }
}
