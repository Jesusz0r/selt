//! Web Preview session lifecycle and terminal-handoff helpers on `AppState`.

use std::sync::mpsc;

use selt_runtime::cli_server::CliControlResponse;
use selt_runtime::preview::codec::{crop_rgba, encode_png};
use selt_runtime::secret_vault::normalize_handle;
use selt_shared::web_preview::{PreviewAgentResponse, WebPreviewRect};
use selt_terminal::state::{TerminalTab, TerminalTabKind};
use serde_json::{Value, json};

use crate::app::{ActivePane, AppState, RightPane};
use crate::bg_ops::PendingPreviewRpc;
use crate::notifications::ToastTone;
use crate::schedules_runner::now_epoch_ms;

/// Completed off-UI-thread crop + PNG encode for a Web Preview selection draft.
pub(crate) struct PreviewSelectionExport {
    pub(crate) project_key: String,
    pub(crate) terminal_id: String,
    pub(crate) draft: String,
    pub(crate) png_bytes: Result<Option<Vec<u8>>, String>,
}

fn is_live_agent_tab(tab: &TerminalTab) -> bool {
    tab.exited_code.is_none()
        && matches!(
            tab.kind,
            TerminalTabKind::Agent { .. } | TerminalTabKind::ExternalCli { .. }
        )
}

fn scale_rect_to_frame(
    rect: WebPreviewRect,
    frame_w: u32,
    frame_h: u32,
    logical_w: u32,
    logical_h: u32,
) -> WebPreviewRect {
    if logical_w > 0 && logical_h > 0 && (frame_w != logical_w || frame_h != logical_h) {
        let sx = frame_w as f32 / logical_w as f32;
        let sy = frame_h as f32 / logical_h as f32;
        WebPreviewRect {
            x: (rect.x as f32 * sx).round() as i32,
            y: (rect.y as f32 * sy).round() as i32,
            width: ((rect.width as f32 * sx).round() as u32).max(1),
            height: ((rect.height as f32 * sy).round() as u32).max(1),
        }
    } else {
        rect
    }
}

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

        let dirty_ids: Vec<String> = self
            .previews
            .sessions()
            .iter()
            .filter_map(|s| {
                let frame = s.frame.as_ref()?;
                (self.preview_synced_gen.get(&s.state.preview_id).copied()
                    != Some(frame.generation))
                .then(|| s.state.preview_id.clone())
            })
            .collect();

        for id in dirty_ids {
            let rects = self.previews.consume_frame_dirty_rects(&id);
            if let Some(session) = self.previews.session_by_id(&id)
                && let Some(frame) = &session.frame
            {
                let is_new = !self.preview_pixels.contains_key(&id);
                let pixels = self.preview_pixels.entry(id.clone()).or_default();
                let same_size = !is_new && pixels.size() == (frame.width, frame.height);
                if same_size {
                    if rects.is_empty() {
                        pixels.update_rects(
                            frame.width,
                            frame.height,
                            &frame.rgba,
                            &[[0, 0, frame.width, frame.height]],
                        );
                    } else {
                        pixels.update_rects(frame.width, frame.height, &frame.rgba, &rects);
                    }
                } else {
                    pixels.set(frame.width, frame.height, frame.rgba.clone());
                    need_rebuild = true;
                }
                self.preview_synced_gen.insert(id, frame.generation);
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
                if self.preview_synced_url.as_ref() != Some(&key) && !self.preview_url_input.focused
                {
                    self.preview_url_input.replace_text(url);
                    self.preview_synced_url = Some(key);
                    need_rebuild = true;
                }
            }
        } else if self.preview_synced_url.is_some() && !self.preview_url_input.focused {
            self.preview_synced_url = None;
            self.preview_url_input.replace_text("http://localhost:3000");
            need_rebuild = true;
        }
        need_rebuild
    }

    pub(crate) fn guard_preview_busy(&mut self) -> bool {
        if self.bg_clear_browser_data.is_some() {
            self.push_toast(
                ToastTone::Info,
                "Clearing browser data; try again in a moment",
            );
            true
        } else {
            false
        }
    }

    pub(crate) fn open_preview_url(&mut self, raw_url: &str) {
        if self.guard_preview_busy() {
            return;
        }
        self.preview_synced_url = None;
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
            Err(err) => self.push_toast(ToastTone::Error, err),
            Ok(_) => {
                self.terminal_fullscreen = false;
                self.set_right_pane(RightPane::Preview);
                self.previews.sync_tab_visibility(true);
                self.active_pane = ActivePane::Preview;
                let _ = self.sync_preview_pixels();
            }
        }
    }

    pub(crate) fn open_new_preview_tab(&mut self, raw_url: &str) {
        if self.guard_preview_busy() {
            return;
        }
        self.preview_synced_url = None;
        let project_id = self.active_project_key();
        match self.previews.open_preview(&project_id, raw_url) {
            Ok(_) => {
                self.terminal_fullscreen = false;
                self.set_right_pane(RightPane::Preview);
                self.previews.sync_tab_visibility(true);
                self.active_pane = ActivePane::Preview;
                let _ = self.sync_preview_pixels();
            }
            Err(err) => self.push_toast(ToastTone::Error, err),
        }
    }

    fn resolve_agent_terminal_index(&self, project_key: &str) -> Option<(usize, String)> {
        if let Some(active_idx) = self.terminals.active
            && let Some(tab) = self.terminals.tabs.get(active_idx)
            && tab.project_key == project_key
            && is_live_agent_tab(tab)
        {
            return Some((active_idx, tab.id.clone()));
        }
        self.terminals
            .tabs
            .iter()
            .enumerate()
            .rev()
            .find(|(_, tab)| tab.project_key == project_key && is_live_agent_tab(tab))
            .map(|(idx, tab)| (idx, tab.id.clone()))
    }

    pub(crate) fn send_preview_selection_to_terminal(&mut self) {
        if self.guard_preview_busy() {
            return;
        }
        let project_key = self.active_project_key();
        let Some((_, terminal_id)) = self.resolve_agent_terminal_index(&project_key) else {
            self.push_toast(
                ToastTone::Warning,
                "Open an active agent terminal before sending preview selection",
            );
            return;
        };
        if self.preview_selection_export_rx.is_some() {
            self.push_toast(
                ToastTone::Info,
                "Already exporting a preview selection; try again in a moment",
            );
            return;
        }
        let Some((id, picked_rect, frame_snapshot)) = self.previews.active_session().map(|s| {
            let snap = s
                .frame
                .as_ref()
                .filter(|f| !f.rgba.is_empty() && f.width > 0 && f.height > 0)
                .map(|f| {
                    (
                        f.width,
                        f.height,
                        f.logical_width,
                        f.logical_height,
                        f.rgba.clone(),
                    )
                });
            (
                s.state.preview_id.clone(),
                s.picked.as_ref().map(|p| p.rect),
                snap,
            )
        }) else {
            return;
        };
        let note = self.preview_note_input.text.clone();
        // Omit the temp file path from the draft; the cropped PNG is staged directly into the agent terminal.
        let Some(raw_draft) =
            self.previews
                .draft_for_selection(&id, Some(&note), self.preview_include_errors)
        else {
            return;
        };
        let draft = self.secret_vault.redact_str(&raw_draft);
        self.preview_note_input.replace_text("");
        self.previews.clear_selection(&id);

        if let (Some(rect), Some((fw, fh, flw, flh, rgba))) = (picked_rect, frame_snapshot) {
            let (lw, lh) = if flw > 0 && flh > 0 {
                (flw, flh)
            } else {
                self.previews.logical_viewport_size(&id)
            };
            let scaled = scale_rect_to_frame(rect, fw, fh, lw, lh);
            if let Some(wake) = self.bg_wake.clone() {
                let (tx, rx) = mpsc::channel();
                self.preview_selection_export_rx = Some(rx);
                let _ = std::thread::Builder::new()
                    .name("selt-preview-export".into())
                    .spawn(move || {
                        let png_bytes = crop_rgba(fw, fh, &rgba, scaled)
                            .and_then(|(cw, ch, cropped)| encode_png(cw, ch, &cropped))
                            .map(Some);
                        let _ = tx.send(PreviewSelectionExport {
                            project_key,
                            terminal_id,
                            draft,
                            png_bytes,
                        });
                        wake();
                    });
                return;
            }
            let png_bytes = crop_rgba(fw, fh, &rgba, scaled)
                .and_then(|(cw, ch, cropped)| encode_png(cw, ch, &cropped))
                .map(Some);
            self.finish_preview_selection_export(PreviewSelectionExport {
                project_key,
                terminal_id,
                draft,
                png_bytes,
            });
        } else {
            self.finish_preview_selection_export(PreviewSelectionExport {
                project_key,
                terminal_id,
                draft,
                png_bytes: Ok(None),
            });
        }
    }

    pub(crate) fn poll_preview_selection_export(&mut self) -> bool {
        let Some(rx) = &self.preview_selection_export_rx else {
            return false;
        };
        match rx.try_recv() {
            Ok(export) => {
                self.preview_selection_export_rx = None;
                self.finish_preview_selection_export(export);
                true
            }
            Err(mpsc::TryRecvError::Empty) => false,
            Err(mpsc::TryRecvError::Disconnected) => {
                self.preview_selection_export_rx = None;
                self.push_toast(
                    ToastTone::Warning,
                    "Preview selection export cancelled unexpectedly",
                );
                true
            }
        }
    }

    fn finish_preview_selection_export(&mut self, export: PreviewSelectionExport) {
        let target = self
            .terminals
            .tabs
            .iter()
            .position(|t| {
                t.id == export.terminal_id
                    && t.project_key == export.project_key
                    && is_live_agent_tab(t)
            })
            .map(|idx| (idx, export.terminal_id.clone()))
            .or_else(|| self.resolve_agent_terminal_index(&export.project_key));
        let Some((tab_idx, tab_id)) = target else {
            self.push_toast(
                ToastTone::Warning,
                "Open an active agent terminal before sending preview selection",
            );
            return;
        };
        self.activate_terminal_tab(tab_idx);
        match export.png_bytes {
            Ok(Some(png)) => {
                if let Err(err) = crate::terminal_images::stage_preview_image(self, &tab_id, &png) {
                    self.push_toast(
                        ToastTone::Warning,
                        format!("Preview image skipped ({err}); sent text draft"),
                    );
                }
            }
            Ok(None) => {}
            Err(err) => {
                self.push_toast(
                    ToastTone::Warning,
                    format!("Preview screenshot skipped ({err}); sent text draft"),
                );
            }
        }
        let draft = self.secret_vault.redact_str(&export.draft);
        self.terminals.send_paste(&draft);
        self.last_preview_draft = Some(draft);
        self.show_terminal = true;
        self.active_pane = ActivePane::Terminal;
        self.pending_focus_terminal = true;
    }

    pub(crate) fn send_preview_errors_to_terminal(&mut self) {
        if self.guard_preview_busy() {
            return;
        }
        let project_key = self.active_project_key();
        let Some((tab_idx, _)) = self.resolve_agent_terminal_index(&project_key) else {
            self.push_toast(
                ToastTone::Warning,
                "Open an active agent terminal before sending preview errors",
            );
            return;
        };
        let Some(id) = self
            .previews
            .active_session()
            .map(|s| s.state.preview_id.clone())
        else {
            return;
        };
        let note = self.preview_errors_note_input.text.clone();
        let Some(raw_draft) = self.previews.draft_for_errors(&id, Some(&note)) else {
            return;
        };
        let draft = self.secret_vault.redact_str(&raw_draft);
        self.activate_terminal_tab(tab_idx);
        self.terminals.send_paste(&draft);
        self.last_preview_draft = Some(draft);
        self.preview_errors_note_input.replace_text("");
        self.preview_errors_open = false;
        self.show_terminal = true;
        self.active_pane = ActivePane::Terminal;
        self.pending_focus_terminal = true;
    }

    pub(crate) fn poll_bg_preview_rpc(&mut self) -> bool {
        let completed = self.previews.poll_completed_agent_rpcs();
        if completed.is_empty() {
            return false;
        }
        let mut dispatched = false;
        for (rpc_id, resp) in completed {
            let Some(meta) = self.bg_preview_rpc.remove(rpc_id) else {
                continue;
            };
            dispatched = true;
            match meta {
                PendingPreviewRpc::Agent {
                    target_project,
                    is_handoff,
                    is_close,
                    is_open,
                    terminal_id,
                    handoff_request_id,
                    reply_tx,
                } => {
                    self.finish_agent_preview_response(
                        &target_project,
                        is_handoff,
                        is_close,
                        is_open,
                        terminal_id.as_deref(),
                        handoff_request_id,
                        resp,
                        reply_tx,
                    );
                }
                PendingPreviewRpc::SecretCapture {
                    selector,
                    preview_id,
                    target_project,
                    expected_origin,
                    terminal_id,
                    label,
                    remaining_props,
                    last_err,
                    reply_tx,
                } => {
                    self.handle_secret_capture_step_response(
                        selector,
                        preview_id,
                        target_project,
                        expected_origin,
                        terminal_id,
                        label,
                        remaining_props,
                        last_err,
                        resp,
                        reply_tx,
                    );
                }
                PendingPreviewRpc::SecretFill {
                    selector,
                    handle,
                    reply_tx,
                    ..
                } => {
                    self.finish_secret_fill_preview(&selector, &handle, resp, reply_tx);
                }
            }
        }
        dispatched
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn finish_agent_preview_response(
        &mut self,
        target_project: &str,
        is_handoff: bool,
        is_close: bool,
        is_open: bool,
        terminal_id: Option<&str>,
        handoff_request_id: Option<u64>,
        mut resp: PreviewAgentResponse,
        reply_tx: mpsc::Sender<CliControlResponse>,
    ) {
        if self.secret_vault.has_redactions() {
            if let Some(d) = resp.data.as_mut() {
                self.secret_vault.redact_json(d);
            }
            if let Some(e) = resp.error.as_mut() {
                *e = self.secret_vault.redact_str(e);
            }
        }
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
                let open_tabs = self
                    .previews
                    .open_tabs_json_for_project_and_terminal(target_project, terminal_id);
                for closed_id in closed_ids {
                    if let Some(waiters) = self.pending_cli_handoffs.remove(&closed_id) {
                        for (_, tx) in waiters {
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
                            self.sync_preview_visibility();
                            self.request_terminal_focus_if_unoccupied();
                        }
                    }
                } else if is_handoff {
                    if let Some(pid) = resp.preview_id.as_deref()
                        && let Some(idx) = self
                            .previews
                            .sessions()
                            .iter()
                            .position(|s| s.state.preview_id == pid)
                    {
                        self.previews.activate_tab(idx);
                    }
                    self.terminal_fullscreen = false;
                    self.set_right_pane(RightPane::Preview);
                    self.sync_preview_visibility();
                } else if is_open && self.right_pane == RightPane::None {
                    self.set_right_pane(RightPane::Preview);
                    self.sync_preview_visibility();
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
                } else if is_handoff || (is_open && bg_ui.right_pane == RightPane::None) {
                    bg_ui.right_pane = RightPane::Preview;
                }
            }
            let _ = self.sync_preview_pixels();
            if is_handoff && let Some(pid) = resp.preview_id.clone() {
                self.pending_cli_handoffs
                    .entry(pid)
                    .or_default()
                    .push((handoff_request_id, reply_tx));
                self.sync_attention_and_notifications();
                return;
            }
            let hard_err = resp
                .data
                .as_ref()
                .is_some_and(selt_computer::batch_result_is_hard_error);
            if hard_err {
                let err_msg = resp
                    .data
                    .as_ref()
                    .and_then(|d| d.get("error").and_then(Value::as_str))
                    .unwrap_or("Batch aborted with error")
                    .to_string();
                let _ = reply_tx.send(CliControlResponse {
                    ok: false,
                    exit_code: 1,
                    message: None,
                    error: Some(err_msg),
                    data: resp.data,
                });
                return;
            }
            let msg = resp
                .data
                .as_ref()
                .filter(|d| d.get("steps").is_none())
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tests::temp_dir;
    use selt_runtime::preview::AsyncPreviewRpcId;
    use std::fs;

    #[test]
    fn guard_preview_busy_only_checks_clear_browser_data() {
        let data_dir = temp_dir("preview-ops-busy");
        let mut state = AppState::with_data_dir(data_dir.clone());
        let (tx, _rx) = mpsc::channel();
        state.bg_preview_rpc.insert(
            AsyncPreviewRpcId(7),
            PendingPreviewRpc::Agent {
                target_project: state.active_project_key(),
                is_handoff: false,
                is_close: false,
                is_open: false,
                terminal_id: None,
                handoff_request_id: None,
                reply_tx: tx,
            },
        );
        assert!(
            !state.guard_preview_busy(),
            "in-flight async agent RPC must not block human preview interactions"
        );
        let (_clear_tx, clear_rx) = mpsc::channel();
        state.bg_clear_browser_data = Some(clear_rx);
        assert!(state.guard_preview_busy());
        let _ = fs::remove_dir_all(&data_dir);
    }

    #[test]
    fn sync_preview_pixels_skips_url_overwrite_while_focused() {
        let data_dir = temp_dir("preview-ops-url-focus");
        let mut state = AppState::with_data_dir(data_dir.clone());
        let key = state.active_project_key();
        state
            .previews
            .seed_demo_preview(&key, "http://localhost:3000/home", "Home");
        state.preview_url_input.replace_text("http://localhost:9");
        state.preview_url_input.focused = true;

        let _ = state.sync_preview_pixels();
        assert_eq!(state.preview_url_input.text, "http://localhost:9");

        state.preview_url_input.focused = false;
        let _ = state.sync_preview_pixels();
        assert_eq!(state.preview_url_input.text, "http://localhost:3000/home");
        let _ = fs::remove_dir_all(&data_dir);
    }

    #[test]
    fn finish_agent_preview_response_does_not_hijack_pane_and_redacts_secrets() {
        let data_dir = temp_dir("preview-ops-hijack");
        let mut state = AppState::with_data_dir(data_dir.clone());
        let secret = "selt_test_live_secret_xyz98765";
        state
            .secret_vault
            .store("api", "test", secret, 1_000)
            .unwrap();
        let proj = state.active_project_key();
        state.set_right_pane(RightPane::Editor);

        // Passive read/click must NOT hijack the Editor pane, and must redact secrets.
        let (tx, rx) = mpsc::channel();
        state.finish_agent_preview_response(
            &proj,
            false,
            false,
            false,
            None,
            None,
            PreviewAgentResponse::ok("prev-1", json!({ "snapshot": format!("tok={secret}") })),
            tx,
        );
        assert_eq!(state.right_pane, RightPane::Editor);
        let resp = rx.recv().unwrap();
        let body = resp.data.unwrap()["snapshot"].as_str().unwrap().to_string();
        assert!(!body.contains(secret));
        assert!(body.contains("[REDACTED:"));

        // `is_open` when Editor is open must NOT hijack the Editor pane.
        let (tx, _rx) = mpsc::channel();
        state.finish_agent_preview_response(
            &proj,
            false,
            false,
            true,
            None,
            None,
            PreviewAgentResponse::ok("prev-1", json!({})),
            tx,
        );
        assert_eq!(state.right_pane, RightPane::Editor);

        // `is_open` when right pane is None opens Preview.
        state.set_right_pane(RightPane::None);
        let (tx, _rx) = mpsc::channel();
        state.finish_agent_preview_response(
            &proj,
            false,
            false,
            true,
            None,
            None,
            PreviewAgentResponse::ok("prev-1", json!({})),
            tx,
        );
        assert_eq!(state.right_pane, RightPane::Preview);

        // `is_handoff` always opens Preview and clears terminal_fullscreen.
        state.set_right_pane(RightPane::Editor);
        state.terminal_fullscreen = true;
        let (tx, _rx) = mpsc::channel();
        state.finish_agent_preview_response(
            &proj,
            true,
            false,
            false,
            None,
            None,
            PreviewAgentResponse::ok("prev-1", json!({})),
            tx,
        );
        assert_eq!(state.right_pane, RightPane::Preview);
        assert!(!state.terminal_fullscreen);
        assert!(state.pending_cli_handoffs.contains_key("prev-1"));

        let _ = fs::remove_dir_all(&data_dir);
    }

    #[test]
    fn send_preview_selection_warns_when_only_plain_shell_and_redacts_draft_for_agent() {
        let data_dir = temp_dir("preview-ops-agent-target");
        let mut state = AppState::with_data_dir(data_dir.clone());
        let proj = state.active_project_key();
        state.terminals.set_active_project(proj.clone());
        state
            .previews
            .seed_demo_preview(&proj, "http://localhost:3000", "Demo");
        let secret = "selt_selection_secret_token_555";
        state
            .secret_vault
            .store("tok", "test", secret, 1_000)
            .unwrap();
        state
            .preview_note_input
            .replace_text(format!("fix using {secret}"));

        // Plain shell only -> must refuse and not set `last_preview_draft`.
        let _shell_id = state.terminals.seed_demo_tab("zsh", b"");
        state.send_preview_selection_to_terminal();
        assert!(state.last_preview_draft.is_none());

        // Add an agent tab while keeping the plain shell active -> must pick the agent tab and redact.
        let agent_id = state.terminals.seed_demo_tab("Agent", b"");
        state
            .terminals
            .tabs
            .iter_mut()
            .find(|t| t.id == agent_id)
            .unwrap()
            .kind = TerminalTabKind::Agent {
            session_id: None,
            session_file: None,
        };
        state.terminals.activate_tab(0); // back to plain shell
        state.send_preview_selection_to_terminal();
        assert_eq!(
            state.terminals.active_tab().map(|t| t.id.as_str()),
            Some(agent_id.as_str())
        );
        let draft = state
            .last_preview_draft
            .as_deref()
            .expect("draft should be sent to agent tab");
        assert!(!draft.contains(secret));
        assert!(draft.contains("[REDACTED:"));
        assert!(state.pending_focus_terminal);

        let _ = fs::remove_dir_all(&data_dir);
    }
}
