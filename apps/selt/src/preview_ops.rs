//! Web Preview session lifecycle and terminal-handoff helpers on `AppState`.

use std::sync::mpsc;

use rune::TextEdit;
use selt_runtime::cli_server::CliControlResponse;
use selt_runtime::secret_vault::normalize_handle;
use selt_shared::web_preview::PreviewAgentResponse;
use serde_json::{Value, json};

use crate::app::{ActivePane, AppState, RightPane};
use crate::bg_ops::PreviewRpcCompletion;
use crate::notifications::ToastTone;
use crate::schedules_runner::now_epoch_ms;

impl AppState {
    /// Synchronizes decoded Web Preview frames into Rune `Pixels` handles.
    ///
    /// Returns `true` only when a structural UI rebuild (`view()`) is needed
    /// (new tab frame, frame dimensions changed, tab removed, or URL changed).
    /// Same-size updates patch `Pixels` in-place via `Pixels::update_rects`, which
    /// activates Rune's zero-rebuild pixels-only fast path and partial GPU upload.
    pub(crate) fn sync_preview_pixels(&mut self) -> bool {
        if self.bg_preview_rpc.is_busy() {
            return false;
        }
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

    pub(crate) fn guard_preview_busy(&mut self) -> bool {
        if self.bg_preview_rpc.is_busy() {
            let msg = "Web Preview is busy running an agent action; try again in a moment";
            self.status_message = Some(msg.to_string());
            self.push_toast(ToastTone::Info, msg);
            true
        } else {
            false
        }
    }

    pub(crate) fn open_preview_url(&mut self, raw_url: &str) {
        if self.guard_preview_busy() {
            return;
        }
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
            Ok(_) => {
                self.terminal_fullscreen = false;
                self.set_right_pane(RightPane::Preview);
                self.active_pane = ActivePane::Preview;
                let _ = self.sync_preview_pixels();
            }
        }
    }

    pub(crate) fn open_new_preview_tab(&mut self, raw_url: &str) {
        if self.guard_preview_busy() {
            return;
        }
        let project_id = self.active_project_key();
        match self.previews.open_preview(&project_id, raw_url) {
            Ok(_) => {
                self.terminal_fullscreen = false;
                self.set_right_pane(RightPane::Preview);
                self.active_pane = ActivePane::Preview;
                let _ = self.sync_preview_pixels();
            }
            Err(err) => self.status_message = Some(err),
        }
    }

    pub(crate) fn send_preview_selection_to_terminal(&mut self) {
        if self.guard_preview_busy() {
            return;
        }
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
        if self.guard_preview_busy() {
            return;
        }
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

    pub(crate) fn poll_bg_preview_rpc(&mut self) -> bool {
        let was_busy = self.bg_preview_rpc.is_busy();
        let Some(completion) = self.bg_preview_rpc.poll_completion(&mut self.previews) else {
            return was_busy && !self.bg_preview_rpc.is_busy();
        };
        match completion {
            PreviewRpcCompletion::Agent {
                target_project,
                is_handoff,
                is_close,
                resp,
                reply_tx,
            } => {
                self.finish_agent_preview_response(
                    &target_project,
                    is_handoff,
                    is_close,
                    resp,
                    reply_tx,
                );
            }
            PreviewRpcCompletion::SecretCapture {
                label,
                captured,
                reply_tx,
            } => {
                self.finish_secret_capture_preview(&label, captured, reply_tx);
            }
            PreviewRpcCompletion::SecretFill {
                selector,
                handle,
                resp,
                reply_tx,
            } => {
                self.finish_secret_fill_preview(&selector, &handle, resp, reply_tx);
            }
        }
        let _ = self.sync_preview_pixels();
        let wake = self.bg_wake.clone();
        self.bg_preview_rpc.pump_queue(&mut self.previews, wake);
        true
    }

    pub(crate) fn finish_agent_preview_response(
        &mut self,
        target_project: &str,
        is_handoff: bool,
        is_close: bool,
        resp: PreviewAgentResponse,
        reply_tx: mpsc::Sender<CliControlResponse>,
    ) {
        let active_project = self.active_project_key();
        if resp.ok {
            if is_close {
                let mut closed_ids: Vec<String> = resp
                    .data
                    .as_ref()
                    .and_then(|d| d.get("closedIds"))
                    .and_then(Value::as_array)
                    .map(|arr| {
                        arr.iter()
                            .filter_map(Value::as_str)
                            .map(ToString::to_string)
                            .collect()
                    })
                    .unwrap_or_default();
                if closed_ids.is_empty()
                    && let Some(closed_id) = resp.preview_id.as_ref()
                {
                    closed_ids.push(closed_id.clone());
                }
                let open_tabs = self.previews.open_tabs_json_for_project(target_project);
                for closed_id in closed_ids {
                    if let Some(waiters) = self.pending_cli_handoffs.remove(&closed_id) {
                        for tx in waiters {
                            let _ = tx.send(CliControlResponse::ok_data(serde_json::json!({
                                "previewId": closed_id,
                                "decision": "cancel",
                                "reason": "preview tab closed",
                                "openTabs": open_tabs,
                            })));
                        }
                    }
                }
            }
            if target_project == active_project {
                if is_close {
                    if self.previews.visible_session_indices().is_empty() {
                        self.preview_errors_open = false;
                        if self.right_pane == RightPane::Preview {
                            self.close_right_pane_completely();
                            self.request_terminal_focus_if_unoccupied();
                        }
                    }
                } else {
                    self.set_right_pane(RightPane::Preview);
                }
            } else {
                let bg_ui = self
                    .project_ui
                    .entry(target_project.to_string())
                    .or_default();
                if is_close {
                    if self
                        .previews
                        .session_indices_for_project(target_project)
                        .is_empty()
                    {
                        bg_ui.preview_errors_open = false;
                        if bg_ui.right_pane == RightPane::Preview {
                            bg_ui.right_pane = RightPane::None;
                        }
                    }
                } else {
                    bg_ui.right_pane = RightPane::Preview;
                }
            }
            let _ = self.sync_preview_pixels();
            if is_handoff && let Some(pid) = resp.preview_id.clone() {
                self.pending_cli_handoffs
                    .entry(pid)
                    .or_default()
                    .push(reply_tx);
                self.push_toast(
                    ToastTone::Warning,
                    "Web Preview awaits your handoff decision (Continue / Cancel)",
                );
                return;
            }
            let msg = resp
                .data
                .as_ref()
                .and_then(|d| d.get("snapshot").and_then(Value::as_str))
                .map(ToString::to_string);
            let _ = reply_tx.send(CliControlResponse {
                ok: true,
                exit_code: 0,
                message: msg,
                error: None,
                data: resp.data,
            });
        } else {
            let _ = reply_tx.send(CliControlResponse::err(
                resp.error.unwrap_or_else(|| "Preview error".to_string()),
            ));
        }
    }

    pub(crate) fn finish_secret_capture_preview(
        &mut self,
        label: &str,
        captured: Result<String, String>,
        reply_tx: mpsc::Sender<CliControlResponse>,
    ) {
        let now = now_epoch_ms();
        let raw = match captured {
            Ok(v) => v,
            Err(msg) => {
                let _ = reply_tx.send(CliControlResponse::err(self.secret_vault.redact_str(&msg)));
                return;
            }
        };
        match self.secret_vault.store(label, "preview", &raw, now) {
            Ok(meta) => {
                self.push_toast(
                    ToastTone::Success,
                    format!(
                        "Captured secret '{}' blindly ({}, {} chars)",
                        meta.label, meta.handle, meta.length
                    ),
                );
                let _ = reply_tx.send(CliControlResponse::ok_msg(
                    format!(
                        "Captured secret '{}' into RAM vault as {} ({} chars, sha256:{}). Use {} or handle '{}' — raw value is hidden.",
                        meta.label,
                        meta.handle,
                        meta.length,
                        meta.sha256_prefix,
                        meta.token,
                        meta.handle
                    ),
                    serde_json::to_value(&meta).ok(),
                ));
            }
            Err(err) => {
                let _ = reply_tx.send(CliControlResponse::err(err));
            }
        }
    }

    pub(crate) fn finish_secret_fill_preview(
        &mut self,
        selector: &str,
        handle: &str,
        resp: PreviewAgentResponse,
        reply_tx: mpsc::Sender<CliControlResponse>,
    ) {
        if resp.ok {
            let _ = reply_tx.send(CliControlResponse::ok_msg(
                format!(
                    "Filled '{}' blindly with secret {}.",
                    selector,
                    normalize_handle(handle)
                ),
                Some(json!({
                    "selector": selector,
                    "handle": normalize_handle(handle),
                })),
            ));
        } else {
            let err = resp.error.unwrap_or_else(|| "Preview fill failed".into());
            let _ = reply_tx.send(CliControlResponse::err(self.secret_vault.redact_str(&err)));
        }
    }
}
