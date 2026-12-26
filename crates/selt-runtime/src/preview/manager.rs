//! Canonical Web Preview session manager, bounded log buffers, and agent RPC dispatch.

use std::collections::{HashMap, VecDeque};
use std::io::Read as _;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use selt_shared::durable_write::atomic_write_no_sync;
use selt_shared::frame_shm::{
    MappedFrameReader, SHM_URI_PREFIX, cleanup_frame_slot, copy_rgba_rects,
};
use selt_shared::project_keys::GENERAL_WORKSPACE_KEY;
use selt_shared::web_preview::{
    BrowserEngineCommand, BrowserEngineEvent, HandoffDecision, MAX_OPEN_PREVIEWS,
    MAX_PREVIEW_CONSOLE_LOGS, MAX_PREVIEW_ERRORS, MAX_PREVIEW_NETWORK_LOGS, PickKind,
    PreviewAgentRequest, PreviewAgentResponse, PreviewBatchStep, PreviewCursor, PreviewDomAction,
    PreviewErrorSource, PreviewLogKind, PreviewMouseButton, PreviewPointerPhase, ScreenshotFormat,
    WebPreviewHandoff, WebPreviewPickedElement, WebPreviewRect, WebPreviewState,
    WebPreviewViewport, format_preview_error_line, format_preview_errors_draft,
    format_preview_selection_draft, normalize_preview_url, sanitize_preview_text,
    sanitize_preview_url_for_prompt, validate_preview_batch_steps,
};

use crate::preview::codec::{
    DEFAULT_JPEG_QUALITY, checked_rgba_len, crop_rgba, downscale_rgba, encode_jpeg, encode_png,
};
use crate::preview::rpc::{
    DEFAULT_SIDECAR_WAIT, DeadlineWaker, HIDDEN_REPAINT_WAIT, PendingAgentRpc, PendingRpcKind,
    derive_dom_timeout,
};
use crate::preview::sidecar::{
    BrowserEngineProcess, SidecarRecv, is_profile_active_or_stopping, profile_cache_lock,
    wait_for_profile_shutdown,
};
use crate::terminal::WakeCallback;

const MAX_TEMP_IMAGES: usize = 64;
const MAX_PENDING_DOM_ENTRIES: usize = 64;
const MAX_ACCUMULATED_DIRTY_RECTS: usize = 64;
const MAX_AUTO_RESTARTS_IN_WINDOW: usize = 2;
const CRASH_WINDOW: Duration = Duration::from_secs(30);
static NEXT_PREVIEW_SEQ: AtomicU64 = AtomicU64::new(1);
static NEXT_REQ_SEQ: AtomicU64 = AtomicU64::new(1);
static NEXT_RPC_SEQ: AtomicU64 = AtomicU64::new(1);
static NEXT_HANDOFF_SEQ: AtomicU64 = AtomicU64::new(1);

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PreviewPollOutcome {
    pub state_changed: bool,
    pub frame_changed: bool,
}

impl PreviewPollOutcome {
    pub const fn any_changed(self) -> bool {
        self.state_changed || self.frame_changed
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct AsyncPreviewRpcId(pub u64);

#[derive(Clone, Debug)]
pub struct PreviewFrame {
    pub width: u32,
    pub height: u32,
    pub logical_width: u32,
    pub logical_height: u32,
    pub rgba: Vec<u8>,
    pub generation: u64,
    pub dirty_rects: Vec<[u32; 4]>,
}

#[derive(Clone, Debug)]
pub struct PreviewSession {
    pub state: WebPreviewState,
    pub errors: Vec<String>,
    pub console_logs: Vec<String>,
    pub network_logs: Vec<String>,
    pub picked: Option<WebPreviewPickedElement>,
    pub frame: Option<PreviewFrame>,
    pub frame_generation: u64,
    pub paint_seq: u64,
    error_total_seq: u64,
    awaiting_nav_frame: bool,
    nav_seq: u64,
}

#[derive(Clone, Debug)]
pub struct ScreenshotOutput {
    pub preview_id: String,
    pub url: String,
    pub title: String,
    pub viewport: WebPreviewViewport,
    pub width: u32,
    pub height: u32,
    pub logical_width: u32,
    pub logical_height: u32,
    pub bytes: usize,
    pub format: ScreenshotFormat,
    pub image_path: PathBuf,
    pub errors: Vec<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct ScreenshotCacheKey {
    paint_seq: u64,
    logical_w: u32,
    logical_h: u32,
    rect: Option<WebPreviewRect>,
    format: ScreenshotFormat,
    full_scale: bool,
}

#[derive(Clone, Debug)]
pub(crate) struct CachedScreenshot {
    key: ScreenshotCacheKey,
    width: u32,
    height: u32,
    logical_width: u32,
    logical_height: u32,
    encoded: Vec<u8>,
}

pub(crate) struct ScreenshotEncodeOutcome {
    pub(crate) output: ScreenshotOutput,
    pub(crate) cache_fill: Option<(String, CachedScreenshot)>,
}

pub struct WebPreviewManager {
    sessions: Vec<PreviewSession>,
    active: Option<usize>,
    active_project_key: String,
    project_scope_pinned: bool,
    last_active_by_project: HashMap<String, String>,
    process: Option<BrowserEngineProcess>,
    waker: Option<WakeCallback>,
    pending_dom: HashMap<String, (String, bool, Option<serde_json::Value>, Option<String>)>,
    pending_dom_order: VecDeque<String>,
    temp_dir: PathBuf,
    cache_dir: PathBuf,
    temp_images: VecDeque<PathBuf>,
    canvas_span: [f32; 2],
    canvas_scale: f32,
    desktop_logical_sizes: HashMap<String, (u32, u32)>,
    last_desktop_resize: Option<(String, u32, u32, u32)>,
    last_hover: Option<(String, i32, i32, bool, Instant)>,
    mapped_readers: HashMap<String, MappedFrameReader>,
    mapped_paths_by_session: HashMap<String, Vec<String>>,
    sidecar_crashed: bool,
    sidecar_crash_message: Option<String>,
    recent_crashes: VecDeque<Instant>,
    auto_restart_blocked: bool,
    pending_rpcs: Vec<PendingAgentRpc>,
    completed_rpcs: Vec<(AsyncPreviewRpcId, PreviewAgentResponse)>,
    deadline_waker: DeadlineWaker,
    viewport_applied_seq: HashMap<String, u64>,
    applied_logical_sizes: HashMap<String, (u32, u32)>,
    applied_scale_millis: HashMap<String, u32>,
    pane_visible: bool,
    sync_agent_awake_id: Option<String>,
    tab_visibility: HashMap<String, (bool, bool)>,
    zoom_levels: HashMap<String, i32>,
    screenshot_cache: HashMap<String, CachedScreenshot>,
}

impl Default for WebPreviewManager {
    fn default() -> Self {
        Self::new(None)
    }
}

impl WebPreviewManager {
    pub fn new(temp_dir: Option<PathBuf>) -> Self {
        let (dir, cache_dir) = match temp_dir {
            Some(dir) => {
                let cache = dir.join("cef-profiles");
                (dir, cache)
            }
            None => {
                let dir = std::env::temp_dir().join("selt-preview");
                let cache = std::env::var_os("HOME")
                    .map(|h| PathBuf::from(h).join(".selt/preview-profiles"))
                    .unwrap_or_else(|| std::env::temp_dir().join("selt-preview-profiles"));
                (dir, cache)
            }
        };
        reap_stale_preview_shots(&dir);
        reap_stale_preview_shots(&dir.join("preview-shots"));
        Self {
            sessions: Vec::new(),
            active: None,
            active_project_key: GENERAL_WORKSPACE_KEY.to_string(),
            project_scope_pinned: false,
            last_active_by_project: HashMap::new(),
            process: None,
            waker: None,
            pending_dom: HashMap::new(),
            pending_dom_order: VecDeque::new(),
            temp_dir: dir,
            cache_dir,
            temp_images: VecDeque::new(),
            canvas_span: [0.0, 0.0],
            canvas_scale: 1.0,
            desktop_logical_sizes: HashMap::new(),
            last_desktop_resize: None,
            last_hover: None,
            mapped_readers: HashMap::new(),
            mapped_paths_by_session: HashMap::new(),
            sidecar_crashed: false,
            sidecar_crash_message: None,
            recent_crashes: VecDeque::new(),
            auto_restart_blocked: false,
            pending_rpcs: Vec::new(),
            completed_rpcs: Vec::new(),
            deadline_waker: DeadlineWaker::default(),
            viewport_applied_seq: HashMap::new(),
            applied_logical_sizes: HashMap::new(),
            applied_scale_millis: HashMap::new(),
            pane_visible: false,
            sync_agent_awake_id: None,
            tab_visibility: HashMap::new(),
            zoom_levels: HashMap::new(),
            screenshot_cache: HashMap::new(),
        }
    }

    pub fn set_canvas_span(&mut self, span: [f32; 2]) {
        self.canvas_span = span;
    }

    pub fn canvas_span(&self) -> [f32; 2] {
        self.canvas_span
    }

    pub fn logical_viewport_size(&self, preview_id: &str) -> (u32, u32) {
        let Some(sess) = self.session_by_id(preview_id) else {
            return WebPreviewViewport::Desktop.dimensions();
        };
        if sess.state.viewport == WebPreviewViewport::Desktop
            && let Some(&sz) = self.desktop_logical_sizes.get(preview_id)
        {
            return sz;
        }
        sess.state.viewport.dimensions()
    }

    pub fn resize_active_to_canvas(&mut self, width: u32, height: u32, scale: f32) {
        let clamped_scale = if scale.is_finite() {
            scale.clamp(1.0, 4.0)
        } else {
            1.0
        };
        self.canvas_scale = clamped_scale;
        let scale_millis = (clamped_scale * 1000.0).round() as u32;
        let Some((id, is_desktop)) = self.active_session().map(|s| {
            (
                s.state.preview_id.clone(),
                s.state.viewport == WebPreviewViewport::Desktop,
            )
        }) else {
            return;
        };
        let w = width.clamp(320, 3840);
        let h = height.clamp(240, 2160);
        if let Some((prev_id, pw, ph, pscale)) = &self.last_desktop_resize
            && prev_id == &id
            && *pscale == scale_millis
            && (!is_desktop || (pw.abs_diff(w) < 4 && ph.abs_diff(h) < 4))
        {
            return;
        }
        if is_desktop {
            self.desktop_logical_sizes.insert(id.clone(), (w, h));
        }
        self.applied_scale_millis.insert(id.clone(), scale_millis);
        self.last_desktop_resize = Some((id.clone(), w, h, scale_millis));
        // Passive layout resizes must never spawn or auto-restart a crashed sidecar;
        // the cached size is applied once the user/session restarts the engine.
        if self.sidecar_crashed || self.process.is_none() {
            return;
        }
        let _ = self.send_cmd(&BrowserEngineCommand::Resize {
            preview_id: id,
            width: w,
            height: h,
            scale_millis: Some(scale_millis),
        });
    }

    pub fn set_waker(&mut self, waker: WakeCallback) {
        self.waker = Some(waker);
    }

    pub fn handle_agent_request_with_context(
        &mut self,
        req: PreviewAgentRequest,
        project_id: Option<&str>,
        expected_origin: Option<&str>,
        terminal_id: Option<&str>,
    ) -> PreviewAgentResponse {
        self.handle_agent_request_inner(req, project_id, expected_origin, terminal_id)
    }

    pub fn submit_agent_rpc(
        &mut self,
        req: PreviewAgentRequest,
        project_id: Option<&str>,
        expected_origin: Option<&str>,
        terminal_id: Option<&str>,
    ) -> Result<AsyncPreviewRpcId, PreviewAgentResponse> {
        self.submit_agent_rpc_inner(req, project_id, expected_origin, terminal_id)
    }

    pub fn poll_completed_agent_rpcs(&mut self) -> Vec<(AsyncPreviewRpcId, PreviewAgentResponse)> {
        self.advance_pending_rpcs();
        std::mem::take(&mut self.completed_rpcs)
    }

    pub fn cancel_agent_rpc(&mut self, id: AsyncPreviewRpcId) {
        self.pending_rpcs.retain(|rpc| rpc.id != id);
        self.completed_rpcs.retain(|(cid, _)| *cid != id);
        if self.pending_rpcs.is_empty() {
            self.deadline_waker.clear();
        }
        self.sync_tab_visibility(self.pane_visible);
    }

    pub fn has_pending_agent_rpcs(&self) -> bool {
        !self.pending_rpcs.is_empty() || !self.completed_rpcs.is_empty()
    }

    pub fn stop_loading(&mut self, preview_id: &str) {
        let _ = self.send_cmd(&BrowserEngineCommand::Stop {
            preview_id: preview_id.to_string(),
        });
    }

    pub fn commit_text(&mut self, preview_id: &str, text: &str) {
        let _ = self.send_cmd(&BrowserEngineCommand::CommitText {
            preview_id: preview_id.to_string(),
            text: text.to_string(),
        });
    }

    pub fn set_tab_visibility(&mut self, preview_id: &str, visible: bool, muted: bool) {
        if self.sidecar_crashed || self.process.is_none() {
            return;
        }
        let _ = self.send_cmd(&BrowserEngineCommand::SetTabVisibility {
            preview_id: preview_id.to_string(),
            visible,
            muted,
        });
    }

    fn has_active_agent_rpc_for(&self, preview_id: &str) -> bool {
        self.sync_agent_awake_id.as_deref() == Some(preview_id)
            || self
                .pending_rpcs
                .iter()
                .any(|r| r.preview_id == preview_id && !r.is_encoding())
    }

    fn is_tab_render_visible(&self, preview_id: &str) -> bool {
        self.tab_visibility
            .get(preview_id)
            .map(|&(v, _)| v)
            .unwrap_or_else(|| {
                self.pane_visible
                    && self
                        .active_session()
                        .is_some_and(|s| s.state.preview_id == preview_id)
            })
    }

    fn with_sync_agent_awake<T>(&mut self, preview_id: &str, f: impl FnOnce(&mut Self) -> T) -> T {
        let prev = self.sync_agent_awake_id.replace(preview_id.to_string());
        self.sync_tab_visibility(self.pane_visible);
        let res = f(self);
        self.sync_agent_awake_id = prev;
        self.sync_tab_visibility(self.pane_visible);
        res
    }

    #[cfg(test)]
    pub(crate) fn tab_visibility_state(&self, preview_id: &str) -> Option<(bool, bool)> {
        self.tab_visibility.get(preview_id).copied()
    }

    pub fn sync_tab_visibility(&mut self, pane_visible: bool) {
        self.pane_visible = pane_visible;
        if self.process.is_none() {
            return;
        }
        let active_id = self.active_session().map(|s| s.state.preview_id.clone());
        let updates: Vec<(String, bool, bool)> = self
            .sessions
            .iter()
            .filter_map(|s| {
                let pid = &s.state.preview_id;
                let ui_visible = pane_visible && active_id.as_deref() == Some(pid.as_str());
                let visible = ui_visible || self.has_active_agent_rpc_for(pid);
                let muted = !ui_visible;
                (self.tab_visibility.get(pid) != Some(&(visible, muted)))
                    .then(|| (pid.clone(), visible, muted))
            })
            .collect();
        for (pid, visible, muted) in updates {
            self.tab_visibility.insert(pid.clone(), (visible, muted));
            let _ = self.send_cmd(&BrowserEngineCommand::SetTabVisibility {
                preview_id: pid,
                visible,
                muted,
            });
        }
    }

    pub fn adjust_zoom(&mut self, preview_id: &str, delta_hundredths: i32) {
        if self.session_by_id(preview_id).is_none() {
            return;
        }
        let next = self
            .zoom_levels
            .get(preview_id)
            .copied()
            .unwrap_or(0)
            .saturating_add(delta_hundredths)
            .clamp(-500, 500);
        if next == 0 {
            self.zoom_levels.remove(preview_id);
        } else {
            self.zoom_levels.insert(preview_id.to_string(), next);
        }
        let _ = self.send_cmd(&BrowserEngineCommand::SetZoom {
            preview_id: preview_id.to_string(),
            level_hundredths: next,
        });
    }

    pub fn reset_zoom(&mut self, preview_id: &str) {
        self.zoom_levels.remove(preview_id);
        let _ = self.send_cmd(&BrowserEngineCommand::SetZoom {
            preview_id: preview_id.to_string(),
            level_hundredths: 0,
        });
    }

    pub fn zoom_percent(&self, preview_id: &str) -> u32 {
        let level = self.zoom_levels.get(preview_id).copied().unwrap_or(0) as f64 / 100.0;
        (1.2_f64.powf(level) * 100.0).round().clamp(25.0, 500.0) as u32
    }

    #[allow(clippy::too_many_arguments)]
    pub fn pointer_event_with(
        &mut self,
        preview_id: &str,
        phase: PreviewPointerPhase,
        x: i32,
        y: i32,
        clicks: u32,
        button: PreviewMouseButton,
        modifiers: u32,
    ) {
        let _ = self.send_cmd(&BrowserEngineCommand::Pointer {
            preview_id: preview_id.to_string(),
            phase,
            x,
            y,
            clicks,
            button,
            modifiers,
        });
    }

    pub fn hover_with(&mut self, preview_id: &str, x: i32, y: i32, leave: bool, modifiers: u32) {
        if self.sidecar_crashed || self.process.is_none() {
            return;
        }
        let _ = self.send_cmd(&BrowserEngineCommand::Hover {
            preview_id: preview_id.to_string(),
            x,
            y,
            leave,
            modifiers,
        });
    }

    pub fn scroll_with(
        &mut self,
        preview_id: &str,
        dx: i32,
        dy: i32,
        x: Option<i32>,
        y: Option<i32>,
        modifiers: u32,
    ) {
        let _ = self.send_cmd(&BrowserEngineCommand::Scroll {
            preview_id: preview_id.to_string(),
            dx,
            dy,
            x,
            y,
            modifiers,
        });
    }

    pub fn sidecar_crashed(&self) -> bool {
        self.sidecar_crashed
    }

    pub fn sidecar_crash_message(&self) -> Option<&str> {
        self.sidecar_crash_message.as_deref()
    }

    pub fn restart_sidecar(&mut self) -> Result<(), String> {
        let was_crashed = self.sidecar_crashed;
        let prev_crash_msg = self.sidecar_crash_message.clone();
        self.fail_all_pending_rpcs("Web Preview browser engine restarted");
        self.reset_dead_sidecar();
        self.recent_crashes.clear();
        self.auto_restart_blocked = false;
        if let Err(err) = self.ensure_sidecar_and_recreate_sessions() {
            if was_crashed || !self.sessions.is_empty() {
                self.sidecar_crashed = true;
                self.sidecar_crash_message = Some(prev_crash_msg.unwrap_or_else(|| err.clone()));
            }
            return Err(err);
        }
        self.sidecar_crashed = false;
        self.sidecar_crash_message = None;
        Ok(())
    }

    pub fn consume_frame_dirty_rects(&mut self, preview_id: &str) -> Vec<[u32; 4]> {
        self.sessions
            .iter_mut()
            .find(|s| s.state.preview_id == preview_id)
            .and_then(|s| s.frame.as_mut())
            .map(|f| std::mem::take(&mut f.dirty_rects))
            .unwrap_or_default()
    }

    pub fn any_pending_handoff_in_project(&self, project_key: &str) -> Option<String> {
        self.sessions
            .iter()
            .find(|s| s.state.project_id == project_key && s.state.handoff.is_some())
            .map(|s| s.state.preview_id.clone())
    }

    pub fn cancel_handoff_for_preview(&mut self, preview_id: &str) {
        if let Some(sess) = self
            .sessions
            .iter_mut()
            .find(|s| s.state.preview_id == preview_id)
        {
            sess.state.handoff = None;
        }
    }

    pub fn open_tabs_json_for_project_and_terminal(
        &self,
        project_key: &str,
        terminal_id: Option<&str>,
    ) -> Vec<serde_json::Value> {
        self.open_tabs_json_filtered(project_key, terminal_id, None)
    }

    pub fn sessions(&self) -> &[PreviewSession] {
        &self.sessions
    }

    pub fn active_project_key(&self) -> &str {
        &self.active_project_key
    }

    pub fn visible_session_indices(&self) -> Vec<usize> {
        self.session_indices_for_project(&self.active_project_key)
    }

    pub fn session_indices_for_project(&self, project_key: &str) -> Vec<usize> {
        self.sessions
            .iter()
            .enumerate()
            .filter_map(|(i, s)| (s.state.project_id == project_key).then_some(i))
            .collect()
    }

    pub fn set_active_project(&mut self, project_key: impl Into<String>) {
        let next = project_key.into();
        self.project_scope_pinned = true;
        if self.active_project_key == next {
            return;
        }
        if let Some(cur) = self.active_session() {
            self.last_active_by_project.insert(
                self.active_project_key.clone(),
                cur.state.preview_id.clone(),
            );
        }
        self.active_project_key = next;
        let remembered = self
            .last_active_by_project
            .get(&self.active_project_key)
            .and_then(|id| {
                self.sessions.iter().position(|s| {
                    s.state.preview_id == *id && s.state.project_id == self.active_project_key
                })
            });
        self.active = remembered.or_else(|| self.visible_session_indices().last().copied());
        self.maybe_resize_active_desktop();
    }

    pub fn close_project_sessions(&mut self, project_key: &str) {
        self.last_active_by_project.remove(project_key);
        let indices: Vec<usize> = self
            .sessions
            .iter()
            .enumerate()
            .filter_map(|(i, s)| (s.state.project_id == project_key).then_some(i))
            .collect();
        for idx in indices.into_iter().rev() {
            self.close_preview(idx);
        }
    }

    pub fn active_index(&self) -> Option<usize> {
        self.active.filter(|&i| {
            self.sessions
                .get(i)
                .is_some_and(|s| s.state.project_id == self.active_project_key)
        })
    }

    pub fn active_session(&self) -> Option<&PreviewSession> {
        self.active_index().and_then(|i| self.sessions.get(i))
    }

    pub fn session_by_id(&self, preview_id: &str) -> Option<&PreviewSession> {
        self.sessions
            .iter()
            .find(|s| s.state.preview_id == preview_id)
    }

    pub fn latest_frame(&self, preview_id: &str) -> Option<&PreviewFrame> {
        self.session_by_id(preview_id)?.frame.as_ref()
    }

    pub fn is_sidecar_running(&mut self) -> bool {
        self.process
            .as_mut()
            .is_some_and(BrowserEngineProcess::is_alive)
    }

    pub fn sidecar_backend_name(&self) -> Option<&str> {
        self.process
            .as_ref()
            .map(BrowserEngineProcess::backend_name)
    }

    pub fn activate_tab(&mut self, idx: usize) {
        if let Some(sess) = self.sessions.get(idx)
            && sess.state.project_id == self.active_project_key
        {
            self.active = Some(idx);
            self.last_active_by_project.insert(
                self.active_project_key.clone(),
                sess.state.preview_id.clone(),
            );
            self.maybe_resize_active_desktop();
        }
    }

    pub fn cache_dir(&self) -> &std::path::Path {
        &self.cache_dir
    }

    pub fn open_preview(&mut self, project_id: &str, raw_url: &str) -> Result<String, String> {
        if self.sessions.len() >= MAX_OPEN_PREVIEWS {
            return Err(format!(
                "Maximum of {MAX_OPEN_PREVIEWS} open previews reached"
            ));
        }
        let validated = normalize_preview_url(raw_url)?;
        if self.is_crash_loop_blocked() {
            return Err(self.crash_loop_error());
        }
        let id_num = NEXT_PREVIEW_SEQ.fetch_add(1, Ordering::Relaxed);
        let preview_id = format!("preview-{id_num}");
        if !self.is_sidecar_running() && !self.sessions.is_empty() {
            self.ensure_sidecar_and_recreate_sessions()?;
        } else {
            self.ensure_sidecar()?;
        }

        let viewport = WebPreviewViewport::Desktop;
        let initial_dims = if self.canvas_span[0] >= 100.0 && self.canvas_span[1] >= 100.0 {
            let w = (self.canvas_span[0].round() as u32).clamp(320, 3840);
            let h = (self.canvas_span[1].round() as u32).clamp(240, 2160);
            let scale_millis = (self.canvas_scale.clamp(1.0, 4.0) * 1000.0).round() as u32;
            Some((w, h, scale_millis))
        } else {
            None
        };
        self.send_cmd(&BrowserEngineCommand::CreateSession {
            preview_id: preview_id.clone(),
            project_id: project_id.to_string(),
            viewport,
            private: false,
            width: initial_dims.map(|(w, _, _)| w),
            height: initial_dims.map(|(_, h, _)| h),
            scale_millis: initial_dims.map(|(_, _, s)| s),
        })?;
        if let Err(err) = self.send_cmd(&BrowserEngineCommand::Navigate {
            preview_id: preview_id.clone(),
            url: validated.url.clone(),
            nav_seq: 1,
        }) {
            let _ = self.send_cmd(&BrowserEngineCommand::CloseSession { preview_id });
            return Err(err);
        }
        if let Some((w, h, scale_millis)) = initial_dims {
            self.desktop_logical_sizes
                .insert(preview_id.clone(), (w, h));
            self.applied_logical_sizes
                .insert(preview_id.clone(), (w, h));
            self.applied_scale_millis
                .insert(preview_id.clone(), scale_millis);
            self.last_desktop_resize = Some((preview_id.clone(), w, h, scale_millis));
        }

        self.sessions.push(PreviewSession {
            state: WebPreviewState {
                preview_id: preview_id.clone(),
                project_id: project_id.to_string(),
                url: validated.url,
                title: String::new(),
                loading: true,
                can_go_back: false,
                can_go_forward: false,
                viewport,
                inspect: false,
                private: false,
                error_count: 0,
                handoff: None,
                owner_terminal_id: None,
                loading_progress: None,
                cursor: PreviewCursor::Default,
                last_load_error: None,
            },
            errors: Vec::new(),
            console_logs: Vec::new(),
            network_logs: Vec::new(),
            picked: None,
            frame: None,
            frame_generation: 0,
            paint_seq: 0,
            error_total_seq: 0,
            awaiting_nav_frame: true,
            nav_seq: 1,
        });
        let new_idx = self.sessions.len() - 1;
        if !self.project_scope_pinned {
            self.active_project_key = project_id.to_string();
        }
        if self.active_project_key == project_id {
            self.active = Some(new_idx);
        }
        self.last_active_by_project
            .insert(project_id.to_string(), preview_id.clone());
        Ok(preview_id)
    }

    pub fn navigate(&mut self, preview_id: &str, raw_url: &str) -> Result<(), String> {
        let validated = normalize_preview_url(raw_url)?;
        self.ensure_session_exists(preview_id)?;
        self.ensure_sidecar_if_crashed()?;
        let cur_seq = self
            .session_by_id(preview_id)
            .ok_or_else(|| format!("Preview not found: {preview_id}"))?
            .nav_seq;
        let next_seq = cur_seq.saturating_add(1);
        self.send_cmd(&BrowserEngineCommand::Navigate {
            preview_id: preview_id.to_string(),
            url: validated.url,
            nav_seq: next_seq,
        })?;
        if let Some(session) = self.session_mut(preview_id) {
            session.nav_seq = next_seq;
            session.state.loading = true;
            session.awaiting_nav_frame = true;
            session.picked = None;
        }
        Ok(())
    }

    pub fn reload(&mut self, preview_id: &str) -> Result<(), String> {
        self.ensure_session_exists(preview_id)?;
        self.ensure_sidecar_if_crashed()?;
        let (cur_seq, will_reload) = {
            let session = self
                .session_by_id(preview_id)
                .ok_or_else(|| format!("Preview not found: {preview_id}"))?;
            (session.nav_seq, session.state.url != "about:blank")
        };
        let next_seq = if will_reload {
            cur_seq.saturating_add(1)
        } else {
            cur_seq
        };
        self.send_cmd(&BrowserEngineCommand::Reload {
            preview_id: preview_id.to_string(),
            nav_seq: next_seq,
        })?;
        if let Some(session) = self.session_mut(preview_id) {
            session.nav_seq = next_seq;
            session.state.loading = will_reload;
            session.awaiting_nav_frame = will_reload;
        }
        Ok(())
    }

    pub fn back(&mut self, preview_id: &str) -> Result<(), String> {
        let can_back = self
            .session_by_id(preview_id)
            .ok_or_else(|| format!("Preview not found: {preview_id}"))?
            .state
            .can_go_back;
        if !can_back {
            return Ok(());
        }
        self.ensure_sidecar_if_crashed()?;
        let cur_seq = self
            .session_by_id(preview_id)
            .ok_or_else(|| format!("Preview not found: {preview_id}"))?
            .nav_seq;
        let next_seq = cur_seq.saturating_add(1);
        self.send_cmd(&BrowserEngineCommand::Back {
            preview_id: preview_id.to_string(),
            nav_seq: next_seq,
        })?;
        if let Some(session) = self.session_mut(preview_id) {
            session.nav_seq = next_seq;
            session.state.loading = true;
            session.awaiting_nav_frame = true;
        }
        Ok(())
    }

    pub fn forward(&mut self, preview_id: &str) -> Result<(), String> {
        let can_fwd = self
            .session_by_id(preview_id)
            .ok_or_else(|| format!("Preview not found: {preview_id}"))?
            .state
            .can_go_forward;
        if !can_fwd {
            return Ok(());
        }
        self.ensure_sidecar_if_crashed()?;
        let cur_seq = self
            .session_by_id(preview_id)
            .ok_or_else(|| format!("Preview not found: {preview_id}"))?
            .nav_seq;
        let next_seq = cur_seq.saturating_add(1);
        self.send_cmd(&BrowserEngineCommand::Forward {
            preview_id: preview_id.to_string(),
            nav_seq: next_seq,
        })?;
        if let Some(session) = self.session_mut(preview_id) {
            session.nav_seq = next_seq;
            session.state.loading = true;
            session.awaiting_nav_frame = true;
        }
        Ok(())
    }

    pub fn set_viewport(
        &mut self,
        preview_id: &str,
        viewport: WebPreviewViewport,
    ) -> Result<(), String> {
        let session = self
            .session_mut(preview_id)
            .ok_or_else(|| format!("Preview not found: {preview_id}"))?;
        session.state.viewport = viewport;
        if self.process.is_some() {
            self.send_cmd(&BrowserEngineCommand::SetViewport {
                preview_id: preview_id.to_string(),
                viewport,
            })?;
        }
        if viewport == WebPreviewViewport::Desktop {
            if self
                .last_desktop_resize
                .as_ref()
                .is_some_and(|(pid, _, _, _)| pid == preview_id)
            {
                self.last_desktop_resize = None;
            }
            if self.canvas_span[0] >= 100.0
                && self.canvas_span[1] >= 100.0
                && self
                    .active_session()
                    .is_some_and(|s| s.state.preview_id == preview_id)
            {
                let w = self.canvas_span[0].round() as u32;
                let h = self.canvas_span[1].round() as u32;
                let scale = self.canvas_scale;
                self.resize_active_to_canvas(w, h, scale);
            }
        }
        Ok(())
    }

    pub fn set_inspect(&mut self, preview_id: &str, enabled: bool) -> Result<(), String> {
        let session = self
            .session_mut(preview_id)
            .ok_or_else(|| format!("Preview not found: {preview_id}"))?;
        session.state.inspect = enabled;
        if !enabled {
            session.picked = None;
        }
        if self.process.is_some() {
            self.send_cmd(&BrowserEngineCommand::SetInspect {
                preview_id: preview_id.to_string(),
                enabled,
            })?;
        }
        Ok(())
    }

    pub fn exit_inspect_keep_selection(&mut self, preview_id: &str) -> Result<(), String> {
        let session = self
            .session_mut(preview_id)
            .ok_or_else(|| format!("Preview not found: {preview_id}"))?;
        session.state.inspect = false;
        if self.process.is_some() {
            self.send_cmd(&BrowserEngineCommand::SetInspect {
                preview_id: preview_id.to_string(),
                enabled: false,
            })?;
        }
        Ok(())
    }

    pub fn pick_at(&mut self, preview_id: &str, x: i32, y: i32) -> Result<(), String> {
        self.ensure_session_exists(preview_id)?;
        self.send_cmd(&BrowserEngineCommand::PickAt {
            preview_id: preview_id.to_string(),
            x,
            y,
        })
    }

    pub fn pointer_click(&mut self, preview_id: &str, x: i32, y: i32) -> Result<(), String> {
        self.ensure_session_exists(preview_id)?;
        self.send_cmd(&BrowserEngineCommand::PointerClick {
            preview_id: preview_id.to_string(),
            x,
            y,
        })
    }

    pub fn pointer_event(
        &mut self,
        preview_id: &str,
        phase: selt_shared::web_preview::PreviewPointerPhase,
        x: i32,
        y: i32,
        clicks: u32,
    ) -> Result<(), String> {
        self.ensure_session_exists(preview_id)?;
        self.send_cmd(&BrowserEngineCommand::Pointer {
            preview_id: preview_id.to_string(),
            phase,
            x,
            y,
            clicks,
            button: PreviewMouseButton::Left,
            modifiers: 0,
        })
    }

    pub fn key_press(&mut self, preview_id: &str, key: &str) -> Result<(), String> {
        self.ensure_session_exists(preview_id)?;
        self.send_cmd(&BrowserEngineCommand::KeyPress {
            preview_id: preview_id.to_string(),
            key: key.to_string(),
        })
    }

    pub fn edit_action(
        &mut self,
        preview_id: &str,
        action: selt_shared::web_preview::PreviewEditAction,
    ) -> Result<(), String> {
        self.ensure_session_exists(preview_id)?;
        self.send_cmd(&BrowserEngineCommand::EditAction {
            preview_id: preview_id.to_string(),
            action,
        })
    }

    pub fn scroll(&mut self, preview_id: &str, dx: i32, dy: i32) -> Result<(), String> {
        self.scroll_at(preview_id, dx, dy, None, None)
    }

    pub fn scroll_at(
        &mut self,
        preview_id: &str,
        dx: i32,
        dy: i32,
        x: Option<i32>,
        y: Option<i32>,
    ) -> Result<(), String> {
        self.ensure_session_exists(preview_id)?;
        self.send_cmd(&BrowserEngineCommand::Scroll {
            preview_id: preview_id.to_string(),
            dx,
            dy,
            x,
            y,
            modifiers: 0,
        })
    }

    pub fn hover_at(
        &mut self,
        preview_id: &str,
        x: i32,
        y: i32,
        leave: bool,
    ) -> Result<(), String> {
        self.ensure_session_exists(preview_id)?;
        let now = Instant::now();
        if let Some((prev_id, px, py, prev_leave, prev_at)) = &self.last_hover
            && prev_id == preview_id
        {
            if *prev_leave == leave && *px == x && *py == y {
                return Ok(());
            }
            if !leave && !*prev_leave && now.duration_since(*prev_at) < Duration::from_millis(16) {
                return Ok(());
            }
        }
        self.last_hover = Some((preview_id.to_string(), x, y, leave, now));
        self.send_cmd(&BrowserEngineCommand::Hover {
            preview_id: preview_id.to_string(),
            x,
            y,
            leave,
            modifiers: 0,
        })
    }

    pub fn clear_selection(&mut self, preview_id: &str) {
        if let Some(session) = self.session_mut(preview_id) {
            session.picked = None;
        }
    }

    pub fn clear_errors(&mut self, preview_id: &str) {
        if let Some(session) = self.session_mut(preview_id) {
            session.errors.clear();
            session.state.error_count = 0;
        }
    }

    pub fn clear_logs(&mut self, preview_id: &str, kind: PreviewLogKind) {
        if let Some(session) = self.session_mut(preview_id) {
            match kind {
                PreviewLogKind::All => {
                    session.console_logs.clear();
                    session.network_logs.clear();
                    session.errors.clear();
                    session.state.error_count = 0;
                }
                PreviewLogKind::Console => session.console_logs.clear(),
                PreviewLogKind::Network => session.network_logs.clear(),
                PreviewLogKind::Errors => {
                    session.errors.clear();
                    session.state.error_count = 0;
                }
            }
        }
    }

    pub fn clear_session(&mut self, preview_id: &str) -> Result<(), String> {
        let (is_private, will_reload, cur_seq) = {
            let session = self
                .session_by_id(preview_id)
                .ok_or_else(|| format!("Preview not found: {preview_id}"))?;
            (
                session.state.private,
                session.state.url != "about:blank",
                session.nav_seq,
            )
        };
        let next_seq = if is_private && will_reload {
            cur_seq.saturating_add(1)
        } else {
            cur_seq
        };
        self.clear_logs(preview_id, PreviewLogKind::All);
        self.screenshot_cache.remove(preview_id);
        if let Some(session) = self.session_mut(preview_id) {
            session.picked = None;
            if is_private {
                session.paint_seq = 0;
            }
        }
        let has_process = self.process.is_some();
        if has_process {
            self.send_cmd(&BrowserEngineCommand::ClearSession {
                preview_id: preview_id.to_string(),
                nav_seq: next_seq,
            })?;
        }
        if is_private && let Some(session) = self.session_mut(preview_id) {
            if has_process {
                session.nav_seq = next_seq;
            }
            session.state.can_go_back = false;
            session.state.can_go_forward = false;
            session.state.loading = has_process && will_reload;
            session.awaiting_nav_frame = has_process && will_reload;
        }
        Ok(())
    }

    pub fn set_private(&mut self, preview_id: &str, private: bool) -> Result<(), String> {
        let (already, will_reload, cur_seq) = {
            let session = self
                .session_by_id(preview_id)
                .ok_or_else(|| format!("Preview not found: {preview_id}"))?;
            (
                session.state.private == private,
                session.state.url != "about:blank",
                session.nav_seq,
            )
        };
        if already {
            return Ok(());
        }
        let leaving_private = !private;
        let next_seq = if will_reload || leaving_private {
            cur_seq.saturating_add(1)
        } else {
            cur_seq
        };
        let has_process = self.process.is_some();
        if has_process {
            self.send_cmd(&BrowserEngineCommand::SetPrivate {
                preview_id: preview_id.to_string(),
                private,
                nav_seq: next_seq,
            })?;
        }
        self.screenshot_cache.remove(preview_id);
        if let Some(session) = self.session_mut(preview_id) {
            session.state.private = private;
            session.paint_seq = 0;
            if has_process {
                session.nav_seq = next_seq;
            }
            session.state.can_go_back = false;
            session.state.can_go_forward = false;
            session.console_logs.clear();
            session.network_logs.clear();
            session.errors.clear();
            session.state.error_count = 0;
            session.state.last_load_error = None;
            session.state.loading_progress = None;
            session.picked = None;
            session.frame = None;
            if leaving_private {
                session.state.url = "about:blank".to_string();
                session.state.title.clear();
                session.state.loading = false;
                session.awaiting_nav_frame = false;
            } else {
                session.state.loading = has_process && will_reload;
                session.awaiting_nav_frame = has_process && will_reload;
            }
        }
        Ok(())
    }

    pub fn request_handoff(&mut self, preview_id: &str, reason: &str) -> Result<(), String> {
        let clean = sanitize_preview_text(reason, 400);
        let session = self
            .session_mut(preview_id)
            .ok_or_else(|| format!("Preview not found: {preview_id}"))?;
        let id = NEXT_HANDOFF_SEQ.fetch_add(1, Ordering::Relaxed);
        session.state.handoff = Some(WebPreviewHandoff {
            id,
            reason: if clean.is_empty() {
                "Waiting for manual step in Web Preview".to_string()
            } else {
                clean
            },
        });
        Ok(())
    }

    pub fn resolve_handoff(
        &mut self,
        preview_id: &str,
        _decision: HandoffDecision,
    ) -> Result<(), String> {
        let session = self
            .session_mut(preview_id)
            .ok_or_else(|| format!("Preview not found: {preview_id}"))?;
        session.state.handoff = None;
        Ok(())
    }

    pub fn close_preview(&mut self, idx: usize) {
        self.remove_session_at(idx, true);
    }

    pub fn close_all_sessions(&mut self) {
        while !self.sessions.is_empty() {
            let last = self.sessions.len() - 1;
            self.close_preview(last);
        }
    }

    fn remove_session_at(&mut self, idx: usize, notify_sidecar: bool) {
        if idx >= self.sessions.len() {
            return;
        }
        let removed = self.sessions.remove(idx);
        let removed_id = removed.state.preview_id;
        let removed_project = removed.state.project_id;
        self.desktop_logical_sizes.remove(&removed_id);
        self.applied_logical_sizes.remove(&removed_id);
        self.applied_scale_millis.remove(&removed_id);
        self.viewport_applied_seq.remove(&removed_id);
        self.tab_visibility.remove(&removed_id);
        if self.sync_agent_awake_id.as_deref() == Some(removed_id.as_str()) {
            self.sync_agent_awake_id = None;
        }
        self.zoom_levels.remove(&removed_id);
        self.screenshot_cache.remove(&removed_id);
        self.fail_pending_rpcs_for_preview(&removed_id, "Preview session was closed");
        if let Some(paths) = self.mapped_paths_by_session.remove(&removed_id) {
            for path in paths {
                self.mapped_readers.remove(&path);
                cleanup_frame_slot(&path);
            }
        }
        self.pending_dom
            .retain(|_, (pid, _, _, _)| pid != &removed_id);
        self.pending_dom_order
            .retain(|req_id| self.pending_dom.contains_key(req_id));
        if self
            .last_desktop_resize
            .as_ref()
            .is_some_and(|(pid, _, _, _)| pid == &removed_id)
        {
            self.last_desktop_resize = None;
        }
        if self
            .last_hover
            .as_ref()
            .is_some_and(|(pid, _, _, _, _)| pid == &removed_id)
        {
            self.last_hover = None;
        }
        if notify_sidecar && let Some(proc) = self.process.as_mut() {
            let _ = proc.send(&BrowserEngineCommand::CloseSession {
                preview_id: removed_id,
            });
        }
        if self.sessions.is_empty() {
            self.active = None;
            self.last_active_by_project.clear();
            self.mapped_readers.clear();
            for (_, paths) in self.mapped_paths_by_session.drain() {
                for path in paths {
                    cleanup_frame_slot(&path);
                }
            }
            self.pending_dom.clear();
            self.pending_dom_order.clear();
            self.tab_visibility.clear();
            self.sync_agent_awake_id = None;
            self.sidecar_crashed = false;
            self.sidecar_crash_message = None;
            // Tear down sidecar cleanly when no preview remains open.
            self.process.take();
        } else {
            let vis = self.visible_session_indices();
            self.active = if vis.is_empty() {
                None
            } else {
                match self.active {
                    Some(a) if a == idx => Some(
                        *vis.iter()
                            .find(|&&i| i >= idx)
                            .unwrap_or(&vis[vis.len() - 1]),
                    ),
                    Some(a) if a > idx && vis.contains(&(a - 1)) => Some(a - 1),
                    Some(a) if vis.contains(&a) => Some(a),
                    _ => vis.last().copied(),
                }
            };
            let proj_remaining = self.session_indices_for_project(&removed_project);
            if proj_remaining.is_empty() {
                self.last_active_by_project.remove(&removed_project);
            } else {
                let remembered_still_present = self
                    .last_active_by_project
                    .get(&removed_project)
                    .is_some_and(|id| {
                        proj_remaining
                            .iter()
                            .any(|&i| self.sessions[i].state.preview_id == *id)
                    });
                if !remembered_still_present && let Some(&last_idx) = proj_remaining.last() {
                    self.last_active_by_project.insert(
                        removed_project,
                        self.sessions[last_idx].state.preview_id.clone(),
                    );
                }
            }
            if let Some(cur) = self.active_session() {
                self.last_active_by_project.insert(
                    self.active_project_key.clone(),
                    cur.state.preview_id.clone(),
                );
            } else {
                self.last_active_by_project.remove(&self.active_project_key);
            }
        }
    }

    fn reset_dead_sidecar(&mut self) {
        self.process.take();
        self.mapped_readers.clear();
        for (_, paths) in self.mapped_paths_by_session.drain() {
            for path in paths {
                cleanup_frame_slot(&path);
            }
        }
        self.pending_dom.clear();
        self.pending_dom_order.clear();
        self.screenshot_cache.clear();
        self.tab_visibility.clear();
        self.sync_agent_awake_id = None;
        self.viewport_applied_seq.clear();
        self.applied_logical_sizes.clear();
        self.applied_scale_millis.clear();
        self.last_desktop_resize = None;
        self.last_hover = None;
    }

    fn sidecar_crash_diagnostic(&mut self) -> String {
        self.process
            .as_mut()
            .map(BrowserEngineProcess::crash_diagnostic)
            .unwrap_or_else(|| "Web Preview browser engine exited unexpectedly".to_string())
    }

    fn is_crash_loop_blocked(&mut self) -> bool {
        let now = Instant::now();
        while self
            .recent_crashes
            .front()
            .is_some_and(|t| now.saturating_duration_since(*t) > CRASH_WINDOW)
        {
            self.recent_crashes.pop_front();
        }
        if self.recent_crashes.len() < MAX_AUTO_RESTARTS_IN_WINDOW {
            self.auto_restart_blocked = false;
        }
        self.auto_restart_blocked
    }

    fn crash_loop_error(&self) -> String {
        let detail = self
            .sidecar_crash_message
            .as_deref()
            .unwrap_or("Web Preview browser engine exited unexpectedly");
        format!(
            "Web Preview engine is stopped after repeated crashes ({detail}). Do not retry preview; ask the user to click 'Restart Preview Engine' or check for another Selt instance."
        )
    }

    fn mark_sidecar_crashed(&mut self, message: impl Into<String>) {
        let msg = message.into();
        let has_sessions = !self.sessions.is_empty();
        self.reset_dead_sidecar();
        if has_sessions {
            let now = Instant::now();
            while self
                .recent_crashes
                .front()
                .is_some_and(|t| now.saturating_duration_since(*t) > CRASH_WINDOW)
            {
                self.recent_crashes.pop_front();
            }
            self.recent_crashes.push_back(now);
            if self.recent_crashes.len() >= MAX_AUTO_RESTARTS_IN_WINDOW {
                self.auto_restart_blocked = true;
            }
            self.sidecar_crashed = true;
            self.sidecar_crash_message = Some(msg.clone());
            for s in &mut self.sessions {
                s.state.loading = false;
                s.awaiting_nav_frame = false;
                s.paint_seq = 0;
                s.state.loading_progress = None;
                s.state.last_load_error = Some(msg.clone());
            }
            self.fail_all_pending_rpcs(&msg);
        }
    }

    pub fn set_region_selection(&mut self, preview_id: &str, rect: WebPreviewRect) {
        if let Some(session) = self
            .sessions
            .iter_mut()
            .find(|s| s.state.preview_id == preview_id)
        {
            session.picked = Some(WebPreviewPickedElement {
                kind: PickKind::Region,
                selector: format!(
                    "region({},{},{}x{})",
                    rect.x, rect.y, rect.width, rect.height
                ),
                tag: "region".to_string(),
                text: String::new(),
                rect,
                url: session.state.url.clone(),
            });
        }
    }

    pub fn draft_for_selection(
        &self,
        preview_id: &str,
        note: Option<&str>,
        include_errors: bool,
    ) -> Option<String> {
        self.draft_for_selection_with_image(preview_id, note, None, include_errors)
    }

    pub fn draft_for_selection_with_image(
        &self,
        preview_id: &str,
        note: Option<&str>,
        image_path: Option<&str>,
        include_errors: bool,
    ) -> Option<String> {
        let session = self.session_by_id(preview_id)?;
        let picked = session.picked.as_ref()?;
        let errs = if include_errors {
            session.errors.as_slice()
        } else {
            &[]
        };
        Some(format_preview_selection_draft(
            picked, note, image_path, errs,
        ))
    }

    pub fn draft_for_errors(&self, preview_id: &str, note: Option<&str>) -> Option<String> {
        let session = self.session_by_id(preview_id)?;
        if session.errors.is_empty() {
            return None;
        }
        Some(format_preview_errors_draft(
            &session.state.url,
            &session.errors,
            note,
        ))
    }

    pub fn screenshot(
        &mut self,
        preview_id: &str,
        rect_override: Option<WebPreviewRect>,
        format: ScreenshotFormat,
    ) -> Result<ScreenshotOutput, String> {
        self.screenshot_with_scale(preview_id, rect_override, format, true, None)
    }

    fn prepare_screenshot_job(
        &self,
        preview_id: &str,
        rect_override: Option<WebPreviewRect>,
        format: ScreenshotFormat,
        full_scale: bool,
    ) -> Result<ScreenshotJob, String> {
        let session = self
            .session_by_id(preview_id)
            .ok_or_else(|| format!("Preview not found: {preview_id}"))?;
        let frame = session
            .frame
            .clone()
            .ok_or_else(|| "Preview frame is not ready yet".to_string())?;
        let (lw, lh) = if frame.logical_width > 0 && frame.logical_height > 0 {
            (frame.logical_width, frame.logical_height)
        } else {
            self.logical_viewport_size(preview_id)
        };
        let cache_key = (session.paint_seq > 0).then_some(ScreenshotCacheKey {
            paint_seq: session.paint_seq,
            logical_w: lw,
            logical_h: lh,
            rect: rect_override,
            format,
            full_scale,
        });
        let cached = cache_key.and_then(|key| {
            self.screenshot_cache
                .get(preview_id)
                .filter(|c| c.key == key)
                .cloned()
        });
        Ok(ScreenshotJob {
            preview_id: preview_id.to_string(),
            url: session.state.url.clone(),
            title: session.state.title.clone(),
            viewport: session.state.viewport,
            errors: session.errors.clone(),
            frame,
            logical_w: lw,
            logical_h: lh,
            rect_override,
            format,
            full_scale,
            temp_dir: self.temp_dir.clone(),
            cache_key,
            cached,
        })
    }

    fn record_screenshot_cache(&mut self, cache_fill: Option<(String, CachedScreenshot)>) {
        if let Some((pid, entry)) = cache_fill
            && self
                .session_by_id(&pid)
                .is_some_and(|s| s.paint_seq > 0 && s.paint_seq == entry.key.paint_seq)
        {
            self.screenshot_cache.insert(pid, entry);
        }
    }

    fn register_temp_image(&mut self, path: PathBuf) {
        self.temp_images.push_back(path);
        while self.temp_images.len() > MAX_TEMP_IMAGES {
            if let Some(old) = self.temp_images.pop_front() {
                let _ = std::fs::remove_file(old);
            }
        }
    }

    fn screenshot_with_scale(
        &mut self,
        preview_id: &str,
        rect_override: Option<WebPreviewRect>,
        format: ScreenshotFormat,
        full_scale: bool,
        expected_origin: Option<&str>,
    ) -> Result<ScreenshotOutput, String> {
        self.check_session_expected_origin(preview_id, expected_origin)?;
        let job = self.prepare_screenshot_job(preview_id, rect_override, format, full_scale)?;
        let outcome = execute_screenshot_job(job)?;
        self.record_screenshot_cache(outcome.cache_fill);
        self.register_temp_image(outcome.output.image_path.clone());
        Ok(outcome.output)
    }

    pub fn poll(&mut self) -> bool {
        self.poll_detailed().any_changed()
    }

    pub fn poll_detailed(&mut self) -> PreviewPollOutcome {
        let (events, disconnected) = match self.process.as_mut() {
            Some(proc) => proc.drain_events(),
            None => return PreviewPollOutcome::default(),
        };
        let mut outcome = PreviewPollOutcome::default();
        if !events.is_empty() {
            // Coalesce burst frames per preview_id while preserving the union of partial dirty_rects.
            struct CoalescedFrame {
                last_idx: usize,
                dirty_rects: Option<Vec<[u32; 4]>>,
            }
            let mut frame_plan: HashMap<String, CoalescedFrame> = HashMap::new();
            for (idx, ev) in events.iter().enumerate() {
                match ev {
                    BrowserEngineEvent::Frame { preview_id, .. } => {
                        frame_plan.insert(
                            preview_id.clone(),
                            CoalescedFrame {
                                last_idx: idx,
                                dirty_rects: None,
                            },
                        );
                    }
                    BrowserEngineEvent::FrameFile {
                        preview_id,
                        dirty_rects,
                        ..
                    } => {
                        frame_plan
                            .entry(preview_id.clone())
                            .and_modify(|plan| {
                                plan.last_idx = idx;
                                if dirty_rects.is_empty() {
                                    plan.dirty_rects = None;
                                } else if let Some(rects) = &mut plan.dirty_rects {
                                    if rects.len() + dirty_rects.len() <= 16 {
                                        rects.extend_from_slice(dirty_rects);
                                    } else {
                                        plan.dirty_rects = None;
                                    }
                                }
                            })
                            .or_insert_with(|| CoalescedFrame {
                                last_idx: idx,
                                dirty_rects: (!dirty_rects.is_empty()).then(|| dirty_rects.clone()),
                            });
                    }
                    _ => {}
                }
            }
            for (idx, mut ev) in events.into_iter().enumerate() {
                let is_frame = matches!(
                    ev,
                    BrowserEngineEvent::Frame { .. } | BrowserEngineEvent::FrameFile { .. }
                );
                if is_frame {
                    let pid = match &ev {
                        BrowserEngineEvent::Frame { preview_id, .. }
                        | BrowserEngineEvent::FrameFile { preview_id, .. } => preview_id.as_str(),
                        _ => unreachable!(),
                    };
                    let Some(plan) = frame_plan.get(pid) else {
                        continue;
                    };
                    if plan.last_idx != idx {
                        continue;
                    }
                    if let BrowserEngineEvent::FrameFile { dirty_rects, .. } = &mut ev {
                        *dirty_rects = plan.dirty_rects.clone().unwrap_or_default();
                    }
                    outcome.frame_changed = true;
                } else if !matches!(
                    ev,
                    BrowserEngineEvent::Ready { .. } | BrowserEngineEvent::SessionCreated { .. }
                ) {
                    outcome.state_changed = true;
                }
                self.apply_event(ev);
            }
        }
        if disconnected {
            let diag = self.sidecar_crash_diagnostic();
            self.mark_sidecar_crashed(diag);
            outcome.state_changed = true;
        }
        outcome
    }

    pub fn run_dom_action(
        &mut self,
        preview_id: &str,
        action: PreviewDomAction,
    ) -> Result<serde_json::Value, String> {
        self.run_dom_action_with_origin(preview_id, action, None)
    }

    fn wake_tab_for_agent_action(&mut self, preview_id: &str) {
        if self.process.is_none() || self.sidecar_crashed {
            return;
        }
        let ui_visible = self.pane_visible
            && self
                .active_session()
                .is_some_and(|s| s.state.preview_id == preview_id);
        let muted = !ui_visible;
        if self.tab_visibility.get(preview_id) != Some(&(true, muted)) {
            self.tab_visibility
                .insert(preview_id.to_string(), (true, muted));
            let _ = self.send_cmd(&BrowserEngineCommand::SetTabVisibility {
                preview_id: preview_id.to_string(),
                visible: true,
                muted,
            });
        }
    }

    fn dispatch_dom_action(
        &mut self,
        preview_id: &str,
        action: PreviewDomAction,
        expected_origin: Option<String>,
    ) -> Result<(String, Duration), String> {
        self.ensure_session_exists(preview_id)?;
        if self.sidecar_crashed {
            if self.is_crash_loop_blocked() {
                return Err(self.crash_loop_error());
            }
            self.ensure_sidecar_if_crashed()?;
            return Err(
                "Web Preview engine restarted after a crash and is reloading the page; call action='status' or 'open' once ready instead of retrying stale DOM refs"
                    .to_string(),
            );
        }
        // Wake hidden tabs BEFORE sending DomAction so Chromium RAF/paint cadence is active.
        self.wake_tab_for_agent_action(preview_id);
        let timeout = derive_dom_timeout(&action);
        let req_id = format!("req-{}", NEXT_REQ_SEQ.fetch_add(1, Ordering::Relaxed));
        self.send_cmd(&BrowserEngineCommand::DomAction {
            request_id: req_id.clone(),
            preview_id: preview_id.to_string(),
            action,
            expected_origin,
        })?;
        Ok((req_id, timeout))
    }

    fn run_dom_action_with_origin(
        &mut self,
        preview_id: &str,
        action: PreviewDomAction,
        expected_origin: Option<&str>,
    ) -> Result<serde_json::Value, String> {
        let norm_origin = expected_origin
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        let (req_id, timeout) = self.dispatch_dom_action(preview_id, action, norm_origin)?;

        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            let connected = self.pump_once(Duration::from_millis(25));
            if let Some((_, ok, data, error)) = self.pending_dom.remove(&req_id) {
                self.pending_dom_order.retain(|id| id != &req_id);
                return if ok {
                    Ok(data.unwrap_or(serde_json::Value::Null))
                } else {
                    Err(error.unwrap_or_else(|| "DOM action failed".to_string()))
                };
            }
            if !connected {
                return Err("Browser engine sidecar exited unexpectedly".to_string());
            }
        }
        Err("Timed out waiting for preview DOM action".to_string())
    }

    pub fn handle_agent_request(&mut self, req: PreviewAgentRequest) -> PreviewAgentResponse {
        self.handle_agent_request_with_origin(req, None)
    }

    pub fn handle_agent_request_with_origin(
        &mut self,
        req: PreviewAgentRequest,
        expected_origin: Option<&str>,
    ) -> PreviewAgentResponse {
        self.handle_agent_request_for_project(req, None, expected_origin)
    }

    pub fn handle_agent_request_for_project(
        &mut self,
        req: PreviewAgentRequest,
        project_scope: Option<&str>,
        expected_origin: Option<&str>,
    ) -> PreviewAgentResponse {
        self.handle_agent_request_with_context(req, project_scope, expected_origin, None)
    }

    fn check_session_expected_origin(
        &self,
        preview_id: &str,
        expected_origin: Option<&str>,
    ) -> Result<(), String> {
        let Some(exp_raw) = expected_origin.map(str::trim).filter(|s| !s.is_empty()) else {
            return Ok(());
        };
        let Some(session) = self.session_by_id(preview_id) else {
            return Err(format!("Preview not found: {preview_id}"));
        };
        let cur = selt_shared::permissions::normalize_preview_origin_rule(&session.state.url);
        let exp = selt_shared::permissions::normalize_preview_origin_rule(exp_raw);
        if exp.is_none() {
            return Err(format!(
                "Preview origin mismatch: expected {}, got {}",
                exp_raw,
                cur.as_deref().unwrap_or(&session.state.url)
            ));
        }
        selt_computer::verify_origin_match(cur.as_deref(), exp.as_deref()).map_err(|e| {
            let detail = e
                .strip_prefix(selt_computer::PREVIEW_ORIGIN_MISMATCH_PREFIX)
                .unwrap_or(&e);
            format!("Preview origin mismatch: {detail}")
        })?;
        Ok(())
    }

    fn verify_expected_origin(
        &self,
        req: &PreviewAgentRequest,
        project_scope: Option<&str>,
        expected_origin: Option<&str>,
        terminal_id: Option<&str>,
    ) -> Result<(), PreviewAgentResponse> {
        let Some(exp_raw) = expected_origin.map(str::trim).filter(|s| !s.is_empty()) else {
            return Ok(());
        };
        if matches!(
            req,
            PreviewAgentRequest::Open { .. } | PreviewAgentRequest::Close { .. }
        ) {
            return Ok(());
        }
        let pid = request_preview_id(req);
        if let Ok(resolved) =
            self.resolve_id_for_project_and_terminal(pid, project_scope, terminal_id)
        {
            self.check_session_expected_origin(&resolved, Some(exp_raw))
                .map_err(PreviewAgentResponse::err)?;
        }
        Ok(())
    }

    /// Resolve normalized `(origin, is_localhost)` entries touched by an incoming preview
    /// request without mutating preview state.
    ///
    /// - `Close` returns empty (closing tabs never reads page content).
    /// - `Open` returns the destination `url` origin plus, when targeting an existing tab
    ///   (via explicit `preview_id` or implicit `!new_tab` reuse), that existing tab's current
    ///   origin so callers cannot hijack or read logs from an unapproved external tab.
    /// - All other actions return the resolved target session's current origin.
    pub fn target_origins_for_request(
        &self,
        req: &PreviewAgentRequest,
        project_scope: Option<&str>,
        terminal_id: Option<&str>,
    ) -> Vec<(String, bool)> {
        let tid = terminal_id.map(str::trim).filter(|s| !s.is_empty());
        let mut out: Vec<(String, bool)> = Vec::new();
        let mut push_url = |raw_url: &str| {
            if let Ok(norm) = normalize_preview_url(raw_url)
                && let Some(origin) =
                    selt_shared::permissions::normalize_preview_origin_rule(&norm.url)
                && !out.iter().any(|(o, _)| o.as_str() == origin)
            {
                out.push((origin, norm.is_localhost));
            }
        };
        match req {
            PreviewAgentRequest::Close { .. } => {}
            PreviewAgentRequest::Open {
                url,
                preview_id,
                project_id,
                new_tab,
                ..
            } => {
                push_url(url);
                let target_project = project_id
                    .as_deref()
                    .or(project_scope)
                    .unwrap_or(&self.active_project_key);
                if let Some(id) = preview_id
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    if let Some(session) = self.session_by_id(id)
                        && session.state.project_id == target_project
                    {
                        push_url(&session.state.url);
                    }
                } else if !new_tab
                    && let Some(reuse_id) =
                        self.find_reusable_tab_for_project_and_terminal(target_project, tid)
                    && let Some(session) = self.session_by_id(&reuse_id)
                {
                    push_url(&session.state.url);
                }
            }
            _ => {
                let pid = request_preview_id(req);
                if let Ok(resolved) =
                    self.resolve_id_for_project_and_terminal(pid, project_scope, tid)
                    && let Some(session) = self.session_by_id(&resolved)
                {
                    push_url(&session.state.url);
                }
            }
        }
        out
    }

    #[allow(clippy::too_many_arguments)]
    fn begin_agent_open(
        &mut self,
        url: &str,
        preview_id: Option<String>,
        project_id: Option<String>,
        project_scope: Option<&str>,
        new_tab: bool,
        clear_errors: bool,
        terminal_id: Option<&str>,
    ) -> Result<String, PreviewAgentResponse> {
        let explicit_project = project_id.as_deref().or(project_scope);
        let target_project = explicit_project
            .unwrap_or(&self.active_project_key)
            .to_string();
        if new_tab && preview_id.is_some() {
            return Err(PreviewAgentResponse::err(
                "preview_id and new_tab cannot both be set",
            ));
        }
        let target_id = if let Some(id) = preview_id {
            let Some(session) = self.session_by_id(&id) else {
                return Err(PreviewAgentResponse::err(format!(
                    "Preview not found: {id}"
                )));
            };
            if explicit_project.is_some_and(|p| session.state.project_id != p) {
                return Err(PreviewAgentResponse::err(format!(
                    "Preview {id} belongs to another project"
                )));
            }
            if session.state.handoff.is_some() {
                return Err(PreviewAgentResponse::err(format!(
                    "Preview {id} has an active user handoff; wait for it to finish or pass new_tab: true"
                )));
            }
            let session_project = session.state.project_id.clone();
            if let Err(err) = self.navigate(&id, url) {
                return Err(PreviewAgentResponse::err(err));
            }
            self.focus_session_for_project(&id, &session_project);
            id
        } else if !new_tab
            && let Some(reuse_id) =
                self.find_reusable_tab_for_project_and_terminal(&target_project, terminal_id)
        {
            if self
                .session_by_id(&reuse_id)
                .is_some_and(|s| s.state.inspect)
            {
                let _ = self.set_inspect(&reuse_id, false);
            }
            if let Some(session) = self.session_mut(&reuse_id) {
                session.errors.clear();
                session.state.error_count = 0;
                session.console_logs.clear();
                session.network_logs.clear();
            }
            if let Err(err) = self.navigate(&reuse_id, url) {
                return Err(PreviewAgentResponse::err(err));
            }
            self.focus_session_for_project(&reuse_id, &target_project);
            reuse_id
        } else {
            match self.open_preview(&target_project, url) {
                Ok(id) => {
                    if let Some(tid) = terminal_id
                        && let Some(session) = self.session_mut(&id)
                    {
                        session.state.owner_terminal_id = Some(tid.to_string());
                    }
                    id
                }
                Err(err) => return Err(PreviewAgentResponse::err(err)),
            }
        };
        if clear_errors {
            self.clear_errors(&target_id);
        }
        Ok(target_id)
    }

    fn handle_agent_status(
        &mut self,
        preview_id: Option<&str>,
        clear_errors: bool,
        project_scope: Option<&str>,
        terminal_id: Option<&str>,
    ) -> PreviewAgentResponse {
        self.poll();
        let explicit = preview_id.map(str::trim).filter(|s| !s.is_empty());
        if let Some(id) = explicit {
            return match self.resolve_id_for_project_and_terminal(
                Some(id),
                project_scope,
                terminal_id,
            ) {
                Ok(resolved) => {
                    let resp =
                        self.status_response_for_terminal(&resolved, terminal_id, Some(&resolved));
                    if clear_errors {
                        self.clear_errors(&resolved);
                    }
                    resp
                }
                Err(err) => PreviewAgentResponse::err(err),
            };
        }
        match self.resolve_id_for_project_and_terminal(None, project_scope, terminal_id) {
            Ok(resolved) => {
                let resp = self.status_response_for_terminal(&resolved, terminal_id, None);
                if clear_errors {
                    self.clear_errors(&resolved);
                }
                resp
            }
            Err(_) => {
                let target_project = project_scope
                    .unwrap_or(&self.active_project_key)
                    .to_string();
                let open_tabs = self.open_tabs_json_filtered(&target_project, terminal_id, None);
                let mut data = serde_json::json!({
                    "projectId": target_project,
                    "openTabs": open_tabs,
                    "sidecarCrashed": self.sidecar_crashed,
                });
                if self.sidecar_crashed
                    && let Some(msg) = &self.sidecar_crash_message
                {
                    data["sidecarCrashMessage"] = serde_json::json!(msg);
                }
                PreviewAgentResponse {
                    ok: true,
                    preview_id: None,
                    data: Some(data),
                    error: None,
                }
            }
        }
    }

    fn handle_agent_close(
        &mut self,
        preview_id: Option<String>,
        all: bool,
        project_scope: Option<&str>,
        terminal_id: Option<&str>,
    ) -> PreviewAgentResponse {
        if all && preview_id.is_some() {
            return PreviewAgentResponse::err("preview_id and all cannot both be set");
        }
        if all {
            let target_project = project_scope
                .unwrap_or(&self.active_project_key)
                .to_string();
            let closable_indices: Vec<usize> = self
                .session_indices_for_project(&target_project)
                .into_iter()
                .filter(|&idx| {
                    let s = &self.sessions[idx];
                    s.state.handoff.is_none() && !s.state.private && tab_owned_by(s, terminal_id)
                })
                .collect();
            let mut closed_ids = Vec::with_capacity(closable_indices.len());
            for idx in closable_indices.into_iter().rev() {
                closed_ids.push(self.sessions[idx].state.preview_id.clone());
                self.close_preview(idx);
            }
            closed_ids.reverse();
            let open_tabs = self.open_tabs_json_filtered(&target_project, terminal_id, None);
            let primary = closed_ids.first().cloned().unwrap_or_default();
            return PreviewAgentResponse {
                ok: true,
                preview_id: (!primary.is_empty()).then_some(primary),
                data: Some(serde_json::json!({
                    "closed": !closed_ids.is_empty(),
                    "closedIds": closed_ids,
                    "openTabs": open_tabs,
                })),
                error: None,
            };
        }
        let id = match preview_id.as_deref() {
            Some(explicit) if !explicit.trim().is_empty() => {
                match self.resolve_id_for_project_and_terminal(
                    Some(explicit),
                    project_scope,
                    terminal_id,
                ) {
                    Ok(id) => id,
                    Err(err) => return PreviewAgentResponse::err(err),
                }
            }
            _ => {
                let target_project = project_scope.unwrap_or(&self.active_project_key);
                if let Some(reusable) =
                    self.find_reusable_tab_for_project_and_terminal(target_project, terminal_id)
                {
                    reusable
                } else if !self.session_indices_for_project(target_project).is_empty() {
                    return PreviewAgentResponse::err(
                        "Only private, active-handoff, or other-terminal preview tab(s) remain; pass preview_id explicitly to close one",
                    );
                } else {
                    return PreviewAgentResponse::err(
                        "No active Web Preview session for this project",
                    );
                }
            }
        };
        let closed_project = self
            .session_by_id(&id)
            .map(|s| s.state.project_id.clone())
            .unwrap_or_else(|| {
                project_scope
                    .unwrap_or(&self.active_project_key)
                    .to_string()
            });
        if let Some(idx) = self.sessions.iter().position(|s| s.state.preview_id == id) {
            self.close_preview(idx);
        }
        let open_tabs = self.open_tabs_json_filtered(&closed_project, terminal_id, None);
        PreviewAgentResponse::ok(
            id.clone(),
            serde_json::json!({
                "closed": true,
                "closedIds": [id],
                "openTabs": open_tabs,
            }),
        )
    }

    fn handle_agent_logs(
        &mut self,
        kind: PreviewLogKind,
        clear: bool,
        preview_id: Option<&str>,
        project_scope: Option<&str>,
        terminal_id: Option<&str>,
    ) -> PreviewAgentResponse {
        let id = match self.resolve_id_for_project_and_terminal(
            preview_id,
            project_scope,
            terminal_id,
        ) {
            Ok(id) => id,
            Err(err) => return PreviewAgentResponse::err(err),
        };
        self.poll();
        let resp = {
            let Some(s) = self.session_by_id(&id) else {
                return PreviewAgentResponse::err("Preview not found");
            };
            PreviewAgentResponse::ok(
                id.clone(),
                serde_json::json!({
                    "url": sanitize_preview_url_for_prompt(&s.state.url),
                    "title": s.state.title,
                    "viewport": s.state.viewport,
                    "kind": kind,
                    "console": if matches!(kind, PreviewLogKind::All | PreviewLogKind::Console) { s.console_logs.clone() } else { Vec::new() },
                    "network": if matches!(kind, PreviewLogKind::All | PreviewLogKind::Network) { s.network_logs.clone() } else { Vec::new() },
                    "errors": if matches!(kind, PreviewLogKind::All | PreviewLogKind::Errors) { s.errors.clone() } else { Vec::new() },
                }),
            )
        };
        if clear {
            self.clear_logs(&id, kind);
        }
        resp
    }

    fn merge_batch_errors(
        &self,
        preview_id: &str,
        pre_error_seq: u64,
        data: &mut serde_json::Value,
    ) {
        let Some(sess) = self.session_by_id(preview_id) else {
            return;
        };
        let delta_count = sess
            .error_total_seq
            .saturating_sub(pre_error_seq)
            .min(sess.errors.len() as u64) as usize;
        if delta_count == 0 {
            return;
        }
        let new_slice = &sess.errors[sess.errors.len() - delta_count..];
        let mut console_errs = Vec::new();
        let mut network_errs = Vec::new();
        let mut other_errs = Vec::new();
        for line in new_slice {
            if line.starts_with("[console]") {
                console_errs.push(line.clone());
            } else if line.starts_with("[network]") {
                network_errs.push(line.clone());
            } else {
                other_errs.push(line.clone());
            }
        }
        if let Some(obj) = data.as_object_mut() {
            if !console_errs.is_empty() {
                obj.insert("newConsoleErrors".into(), serde_json::json!(console_errs));
            }
            if !network_errs.is_empty() {
                obj.insert("newNetworkErrors".into(), serde_json::json!(network_errs));
            }
            if !other_errs.is_empty() {
                obj.insert("newLoadErrors".into(), serde_json::json!(other_errs));
            }
        }
    }

    fn handle_agent_request_inner(
        &mut self,
        req: PreviewAgentRequest,
        project_scope: Option<&str>,
        expected_origin: Option<&str>,
        terminal_id: Option<&str>,
    ) -> PreviewAgentResponse {
        if let Err(err) = validate_agent_request_security(&req) {
            return PreviewAgentResponse::err(err);
        }
        let tid = terminal_id.map(str::trim).filter(|s| !s.is_empty());
        let norm_origin = expected_origin
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .and_then(|raw| {
                selt_shared::permissions::normalize_preview_origin_rule(raw)
                    .or_else(|| Some(raw.to_string()))
            });
        if let Err(resp) = self.verify_expected_origin(&req, project_scope, expected_origin, tid) {
            return resp;
        }
        match req {
            PreviewAgentRequest::Open {
                url,
                preview_id,
                project_id,
                clear_errors,
                new_tab,
            } => {
                let target_id = match self.begin_agent_open(
                    &url,
                    preview_id,
                    project_id,
                    project_scope,
                    new_tab,
                    clear_errors,
                    tid,
                ) {
                    Ok(id) => id,
                    Err(resp) => return resp,
                };
                self.with_sync_agent_awake(&target_id.clone(), |mgr| {
                    mgr.wait_until_settled(&target_id, DEFAULT_SIDECAR_WAIT);
                });
                self.status_response_for_terminal(&target_id, tid, None)
            }
            PreviewAgentRequest::Reload {
                preview_id,
                clear_errors,
            } => {
                let id = match self.resolve_id_for_project_and_terminal(
                    preview_id.as_deref(),
                    project_scope,
                    tid,
                ) {
                    Ok(id) => id,
                    Err(err) => return PreviewAgentResponse::err(err),
                };
                if clear_errors {
                    self.clear_errors(&id);
                }
                if let Err(err) = self.reload(&id) {
                    return PreviewAgentResponse::err(err);
                }
                self.with_sync_agent_awake(&id.clone(), |mgr| {
                    mgr.wait_until_settled(&id, DEFAULT_SIDECAR_WAIT);
                });
                self.status_response_for_terminal(&id, tid, None)
            }
            PreviewAgentRequest::Status {
                preview_id,
                clear_errors,
            } => self.handle_agent_status(preview_id.as_deref(), clear_errors, project_scope, tid),
            PreviewAgentRequest::Viewport {
                viewport,
                preview_id,
            } => {
                let id = match self.resolve_id_for_project_and_terminal(
                    preview_id.as_deref(),
                    project_scope,
                    tid,
                ) {
                    Ok(id) => id,
                    Err(err) => return PreviewAgentResponse::err(err),
                };
                let start_seq = self.viewport_applied_seq.get(&id).copied().unwrap_or(0);
                if let Err(err) = self.set_viewport(&id, viewport) {
                    return PreviewAgentResponse::err(err);
                }
                let (w, h) = self.logical_viewport_size(&id);
                self.with_sync_agent_awake(&id.clone(), |mgr| {
                    mgr.wait_for_viewport_applied(&id, w, h, start_seq, DEFAULT_SIDECAR_WAIT);
                });
                self.status_response_for_terminal(&id, tid, None)
            }
            PreviewAgentRequest::Close { preview_id, all } => {
                self.handle_agent_close(preview_id, all, project_scope, tid)
            }
            PreviewAgentRequest::Screenshot {
                selector,
                rect,
                format,
                preview_id,
                full_scale,
            } => {
                let id = match self.resolve_id_for_project_and_terminal(
                    preview_id.as_deref(),
                    project_scope,
                    tid,
                ) {
                    Ok(id) => id,
                    Err(err) => return PreviewAgentResponse::err(err),
                };
                let needs_fresh_frame = self.process.is_some() && !self.is_tab_render_visible(&id);
                let min_frame_gen = needs_fresh_frame.then(|| {
                    self.session_by_id(&id)
                        .map(|s| s.frame_generation)
                        .unwrap_or(0)
                        .saturating_add(1)
                });
                let wait = if needs_fresh_frame && self.is_session_settled(&id) {
                    HIDDEN_REPAINT_WAIT
                } else {
                    DEFAULT_SIDECAR_WAIT
                };
                self.with_sync_agent_awake(&id.clone(), |mgr| {
                    mgr.wait_until_settled_with_frame(&id, min_frame_gen, wait);
                    let crop_rect = if let Some(sel) = selector {
                        match mgr.run_dom_action_with_origin(
                            &id,
                            PreviewDomAction::Rect { selector: sel },
                            norm_origin.as_deref(),
                        ) {
                            Ok(data) => {
                                serde_json::from_value::<WebPreviewRect>(data["rect"].clone()).ok()
                            }
                            Err(err) => return PreviewAgentResponse::err(err),
                        }
                    } else {
                        rect
                    };
                    let (resolved_fmt, keep_full) =
                        resolve_agent_screenshot_options(format, full_scale);
                    match mgr.screenshot_with_scale(
                        &id,
                        crop_rect,
                        resolved_fmt,
                        keep_full,
                        norm_origin.as_deref(),
                    ) {
                        Ok(out) => screenshot_response(out),
                        Err(err) => PreviewAgentResponse::err(err),
                    }
                })
            }
            PreviewAgentRequest::Back { preview_id } => {
                let id = match self.resolve_id_for_project_and_terminal(
                    preview_id.as_deref(),
                    project_scope,
                    tid,
                ) {
                    Ok(id) => id,
                    Err(err) => return PreviewAgentResponse::err(err),
                };
                if let Err(err) = self.back(&id) {
                    return PreviewAgentResponse::err(err);
                }
                self.with_sync_agent_awake(&id.clone(), |mgr| {
                    mgr.wait_until_settled(&id, DEFAULT_SIDECAR_WAIT);
                });
                self.status_response_for_terminal(&id, tid, None)
            }
            PreviewAgentRequest::Forward { preview_id } => {
                let id = match self.resolve_id_for_project_and_terminal(
                    preview_id.as_deref(),
                    project_scope,
                    tid,
                ) {
                    Ok(id) => id,
                    Err(err) => return PreviewAgentResponse::err(err),
                };
                if let Err(err) = self.forward(&id) {
                    return PreviewAgentResponse::err(err);
                }
                self.with_sync_agent_awake(&id.clone(), |mgr| {
                    mgr.wait_until_settled(&id, DEFAULT_SIDECAR_WAIT);
                });
                self.status_response_for_terminal(&id, tid, None)
            }
            PreviewAgentRequest::Logs {
                kind,
                clear,
                preview_id,
            } => self.handle_agent_logs(kind, clear, preview_id.as_deref(), project_scope, tid),
            PreviewAgentRequest::Handoff { reason, preview_id } => {
                let id = match self.resolve_id_for_project_and_terminal(
                    preview_id.as_deref(),
                    project_scope,
                    tid,
                ) {
                    Ok(id) => id,
                    Err(err) => return PreviewAgentResponse::err(err),
                };
                match self.request_handoff(&id, &reason) {
                    Ok(()) => self.status_response_for_terminal(&id, tid, None),
                    Err(err) => PreviewAgentResponse::err(err),
                }
            }
            PreviewAgentRequest::Batch {
                steps,
                stop_on_navigation,
                stop_on_dialog,
                stop_on_popup,
                abort_on_no_effect,
                observe,
                preview_id,
            } => {
                let id = match self.resolve_id_for_project_and_terminal(
                    preview_id.as_deref(),
                    project_scope,
                    tid,
                ) {
                    Ok(id) => id,
                    Err(err) => return PreviewAgentResponse::err(err),
                };
                let pre_error_seq = self
                    .session_by_id(&id)
                    .map(|s| s.error_total_seq)
                    .unwrap_or(0);
                let action = PreviewDomAction::Batch {
                    steps,
                    stop_on_navigation,
                    stop_on_dialog,
                    stop_on_popup,
                    abort_on_no_effect,
                    observe,
                };
                self.with_sync_agent_awake(&id.clone(), |mgr| {
                    let mut batch_data =
                        match mgr.run_dom_action_with_origin(&id, action, norm_origin.as_deref()) {
                            Ok(d) => d,
                            Err(err) => return PreviewAgentResponse::err(err),
                        };
                    mgr.merge_batch_errors(&id, pre_error_seq, &mut batch_data);
                    let is_cross_origin = batch_data.get("abortReason").and_then(|v| v.as_str())
                        == Some("cross_origin_navigation");
                    let foveated_rect = foveated_crop_from_batch_data(&batch_data);
                    let skip_unchanged_foveated =
                        observe.wants_foveated() && batch_visual_unchanged(&batch_data);
                    let wants_ambiguous_crop =
                        batch_data.get("abortReason").and_then(|v| v.as_str())
                            == Some("ambiguous_target")
                            && foveated_rect.is_some();
                    if ((observe.wants_screenshot() && !skip_unchanged_foveated)
                        || wants_ambiguous_crop)
                        && !is_cross_origin
                    {
                        if mgr
                            .check_session_expected_origin(&id, norm_origin.as_deref())
                            .is_err()
                        {
                            if let Some(obj) = batch_data.as_object_mut() {
                                obj.insert("aborted".into(), serde_json::json!(true));
                                obj.insert(
                                    "abortReason".into(),
                                    serde_json::json!("cross_origin_navigation"),
                                );
                            }
                        } else {
                            let (resolved_fmt, keep_full) =
                                resolve_agent_screenshot_options(None, false);
                            match mgr.screenshot_with_scale(
                                &id,
                                foveated_rect,
                                resolved_fmt,
                                keep_full,
                                norm_origin.as_deref(),
                            ) {
                                Ok(out) => merge_screenshot_into_batch_data(&mut batch_data, &out),
                                Err(err) => {
                                    if let Some(obj) = batch_data.as_object_mut() {
                                        obj.insert(
                                            "screenshotError".into(),
                                            serde_json::json!(err),
                                        );
                                    }
                                }
                            }
                        }
                    }
                    PreviewAgentResponse::ok(id, batch_data)
                })
            }
            other => {
                let (preview_id, action) = match into_dom_action(other) {
                    Ok(pair) => pair,
                    Err(err) => return PreviewAgentResponse::err(err),
                };
                self.agent_dom_action(
                    preview_id.as_deref(),
                    project_scope,
                    tid,
                    norm_origin.as_deref(),
                    action,
                )
            }
        }
    }

    fn enqueue_pending_rpc(
        &mut self,
        preview_id: String,
        terminal_id: Option<&str>,
        timeout: Duration,
        kind: PendingRpcKind,
    ) -> AsyncPreviewRpcId {
        let id = AsyncPreviewRpcId(NEXT_RPC_SEQ.fetch_add(1, Ordering::Relaxed));
        let deadline = Instant::now() + timeout;
        self.pending_rpcs.push(PendingAgentRpc {
            id,
            preview_id,
            terminal_id: terminal_id.map(str::to_string),
            deadline,
            kind,
        });
        self.deadline_waker.arm(deadline, self.waker.as_ref());
        self.sync_tab_visibility(self.pane_visible);
        id
    }

    fn spawn_screenshot_encode(
        &self,
        preview_id: &str,
        rect: Option<WebPreviewRect>,
        format: Option<ScreenshotFormat>,
        full_scale: bool,
        expected_origin: Option<&str>,
    ) -> Result<mpsc::Receiver<Result<ScreenshotEncodeOutcome, String>>, String> {
        self.check_session_expected_origin(preview_id, expected_origin)?;
        let (resolved_fmt, keep_full) = resolve_agent_screenshot_options(format, full_scale);
        let job = self.prepare_screenshot_job(preview_id, rect, resolved_fmt, keep_full)?;
        let (tx, rx) = mpsc::channel();
        let waker = self.waker.clone();
        thread::Builder::new()
            .name("selt-preview-encode".to_string())
            .spawn(move || {
                let res = execute_screenshot_job(job);
                if let Err(mpsc::SendError(Ok(outcome))) = tx.send(res) {
                    let _ = std::fs::remove_file(outcome.output.image_path);
                }
                if let Some(wake) = waker {
                    wake();
                }
            })
            .map_err(|e| format!("Failed to spawn screenshot encoder thread: {e}"))?;
        Ok(rx)
    }

    fn submit_agent_rpc_inner(
        &mut self,
        req: PreviewAgentRequest,
        project_scope: Option<&str>,
        expected_origin: Option<&str>,
        terminal_id: Option<&str>,
    ) -> Result<AsyncPreviewRpcId, PreviewAgentResponse> {
        if let Err(err) = validate_agent_request_security(&req) {
            return Err(PreviewAgentResponse::err(err));
        }
        let tid = terminal_id.map(str::trim).filter(|s| !s.is_empty());
        let norm_origin = expected_origin
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .and_then(|raw| {
                selt_shared::permissions::normalize_preview_origin_rule(raw)
                    .or_else(|| Some(raw.to_string()))
            });
        self.verify_expected_origin(&req, project_scope, expected_origin, tid)?;

        match req {
            PreviewAgentRequest::Status {
                preview_id,
                clear_errors,
            } => Err(self.handle_agent_status(
                preview_id.as_deref(),
                clear_errors,
                project_scope,
                tid,
            )),
            PreviewAgentRequest::Close { preview_id, all } => {
                Err(self.handle_agent_close(preview_id, all, project_scope, tid))
            }
            PreviewAgentRequest::Logs {
                kind,
                clear,
                preview_id,
            } => {
                Err(self.handle_agent_logs(kind, clear, preview_id.as_deref(), project_scope, tid))
            }
            PreviewAgentRequest::Handoff { reason, preview_id } => {
                let id = self
                    .resolve_id_for_project_and_terminal(preview_id.as_deref(), project_scope, tid)
                    .map_err(PreviewAgentResponse::err)?;
                match self.request_handoff(&id, &reason) {
                    Ok(()) => Err(self.status_response_for_terminal(&id, tid, None)),
                    Err(err) => Err(PreviewAgentResponse::err(err)),
                }
            }
            PreviewAgentRequest::Open {
                url,
                preview_id,
                project_id,
                clear_errors,
                new_tab,
            } => {
                let target_id = self.begin_agent_open(
                    &url,
                    preview_id,
                    project_id,
                    project_scope,
                    new_tab,
                    clear_errors,
                    tid,
                )?;
                Ok(self.enqueue_pending_rpc(
                    target_id,
                    tid,
                    DEFAULT_SIDECAR_WAIT,
                    PendingRpcKind::WaitSettled {
                        clear_errors: false,
                    },
                ))
            }
            PreviewAgentRequest::Reload {
                preview_id,
                clear_errors,
            } => {
                let id = self
                    .resolve_id_for_project_and_terminal(preview_id.as_deref(), project_scope, tid)
                    .map_err(PreviewAgentResponse::err)?;
                if clear_errors {
                    self.clear_errors(&id);
                }
                self.reload(&id).map_err(PreviewAgentResponse::err)?;
                if self.is_session_settled(&id) {
                    return Err(self.status_response_for_terminal(&id, tid, None));
                }
                Ok(self.enqueue_pending_rpc(
                    id,
                    tid,
                    DEFAULT_SIDECAR_WAIT,
                    PendingRpcKind::WaitSettled {
                        clear_errors: false,
                    },
                ))
            }
            PreviewAgentRequest::Back { preview_id } => {
                let id = self
                    .resolve_id_for_project_and_terminal(preview_id.as_deref(), project_scope, tid)
                    .map_err(PreviewAgentResponse::err)?;
                self.back(&id).map_err(PreviewAgentResponse::err)?;
                if self.is_session_settled(&id) {
                    return Err(self.status_response_for_terminal(&id, tid, None));
                }
                Ok(self.enqueue_pending_rpc(
                    id,
                    tid,
                    DEFAULT_SIDECAR_WAIT,
                    PendingRpcKind::WaitSettled {
                        clear_errors: false,
                    },
                ))
            }
            PreviewAgentRequest::Forward { preview_id } => {
                let id = self
                    .resolve_id_for_project_and_terminal(preview_id.as_deref(), project_scope, tid)
                    .map_err(PreviewAgentResponse::err)?;
                self.forward(&id).map_err(PreviewAgentResponse::err)?;
                if self.is_session_settled(&id) {
                    return Err(self.status_response_for_terminal(&id, tid, None));
                }
                Ok(self.enqueue_pending_rpc(
                    id,
                    tid,
                    DEFAULT_SIDECAR_WAIT,
                    PendingRpcKind::WaitSettled {
                        clear_errors: false,
                    },
                ))
            }
            PreviewAgentRequest::Viewport {
                viewport,
                preview_id,
            } => {
                let id = self
                    .resolve_id_for_project_and_terminal(preview_id.as_deref(), project_scope, tid)
                    .map_err(PreviewAgentResponse::err)?;
                let start_seq = self.viewport_applied_seq.get(&id).copied().unwrap_or(0);
                self.set_viewport(&id, viewport)
                    .map_err(PreviewAgentResponse::err)?;
                let (w, h) = self.logical_viewport_size(&id);
                if self.viewport_matches_frame(&id, w, h, start_seq) {
                    return Err(self.status_response_for_terminal(&id, tid, None));
                }
                Ok(self.enqueue_pending_rpc(
                    id,
                    tid,
                    DEFAULT_SIDECAR_WAIT,
                    PendingRpcKind::WaitViewport {
                        target_w: w,
                        target_h: h,
                        start_seq,
                    },
                ))
            }
            PreviewAgentRequest::Screenshot {
                selector,
                rect,
                format,
                preview_id,
                full_scale,
            } => {
                let id = self
                    .resolve_id_for_project_and_terminal(preview_id.as_deref(), project_scope, tid)
                    .map_err(PreviewAgentResponse::err)?;
                let needs_fresh_frame = self.process.is_some() && !self.is_tab_render_visible(&id);
                if !needs_fresh_frame && self.is_session_settled(&id) {
                    if let Some(sel) = selector {
                        let (request_id, timeout) = self
                            .dispatch_dom_action(
                                &id,
                                PreviewDomAction::Rect { selector: sel },
                                norm_origin.clone(),
                            )
                            .map_err(PreviewAgentResponse::err)?;
                        return Ok(self.enqueue_pending_rpc(
                            id,
                            tid,
                            timeout,
                            PendingRpcKind::ScreenshotWaitRect {
                                request_id,
                                format,
                                full_scale,
                                expected_origin: norm_origin,
                            },
                        ));
                    }
                    let rx = self
                        .spawn_screenshot_encode(
                            &id,
                            rect,
                            format,
                            full_scale,
                            norm_origin.as_deref(),
                        )
                        .map_err(PreviewAgentResponse::err)?;
                    return Ok(self.enqueue_pending_rpc(
                        id,
                        tid,
                        DEFAULT_SIDECAR_WAIT,
                        PendingRpcKind::ScreenshotEncoding { rx },
                    ));
                }
                let min_frame_gen = needs_fresh_frame.then(|| {
                    self.session_by_id(&id)
                        .map(|s| s.frame_generation)
                        .unwrap_or(0)
                        .saturating_add(1)
                });
                let wait = if needs_fresh_frame && self.is_session_settled(&id) {
                    HIDDEN_REPAINT_WAIT
                } else {
                    DEFAULT_SIDECAR_WAIT
                };
                Ok(self.enqueue_pending_rpc(
                    id,
                    tid,
                    wait,
                    PendingRpcKind::ScreenshotWaitSettled {
                        selector,
                        rect,
                        format,
                        full_scale,
                        expected_origin: norm_origin,
                        min_frame_gen,
                    },
                ))
            }
            PreviewAgentRequest::Batch {
                steps,
                stop_on_navigation,
                stop_on_dialog,
                stop_on_popup,
                abort_on_no_effect,
                observe,
                preview_id,
            } => {
                let id = self
                    .resolve_id_for_project_and_terminal(preview_id.as_deref(), project_scope, tid)
                    .map_err(PreviewAgentResponse::err)?;
                let pre_error_seq = self
                    .session_by_id(&id)
                    .map(|s| s.error_total_seq)
                    .unwrap_or(0);
                let action = PreviewDomAction::Batch {
                    steps,
                    stop_on_navigation,
                    stop_on_dialog,
                    stop_on_popup,
                    abort_on_no_effect,
                    observe,
                };
                let (request_id, timeout) = self
                    .dispatch_dom_action(&id, action, norm_origin.clone())
                    .map_err(PreviewAgentResponse::err)?;
                Ok(self.enqueue_pending_rpc(
                    id,
                    tid,
                    timeout,
                    PendingRpcKind::BatchWaitDom {
                        request_id,
                        observe,
                        expected_origin: norm_origin,
                        pre_error_seq,
                    },
                ))
            }
            other => {
                let (preview_id, action) =
                    into_dom_action(other).map_err(PreviewAgentResponse::err)?;
                let id = self
                    .resolve_id_for_project_and_terminal(preview_id.as_deref(), project_scope, tid)
                    .map_err(PreviewAgentResponse::err)?;
                let (request_id, timeout) = self
                    .dispatch_dom_action(&id, action, norm_origin)
                    .map_err(PreviewAgentResponse::err)?;
                Ok(self.enqueue_pending_rpc(
                    id,
                    tid,
                    timeout,
                    PendingRpcKind::WaitDom { request_id },
                ))
            }
        }
    }

    fn is_session_settled(&self, preview_id: &str) -> bool {
        self.session_by_id(preview_id)
            .is_some_and(|s| !s.state.loading && !s.awaiting_nav_frame && s.frame.is_some())
    }

    fn advance_pending_rpcs(&mut self) {
        if self.pending_rpcs.is_empty() {
            return;
        }
        let now = Instant::now();
        let pending = std::mem::take(&mut self.pending_rpcs);
        let mut still_pending = Vec::with_capacity(pending.len());
        let mut earliest: Option<Instant> = None;

        for rpc in pending {
            let timed_out = now >= rpc.deadline;
            if self.sidecar_crashed && !rpc.is_encoding() {
                let msg = self
                    .sidecar_crash_message
                    .clone()
                    .unwrap_or_else(|| "Browser engine sidecar exited unexpectedly".to_string());
                self.completed_rpcs
                    .push((rpc.id, PreviewAgentResponse::err(msg)));
                continue;
            }
            match rpc.kind {
                PendingRpcKind::WaitSettled { clear_errors } => {
                    if self.is_session_settled(&rpc.preview_id) || timed_out {
                        if clear_errors {
                            self.clear_errors(&rpc.preview_id);
                        }
                        let resp = self.status_response_for_terminal(
                            &rpc.preview_id,
                            rpc.terminal_id.as_deref(),
                            None,
                        );
                        self.completed_rpcs.push((rpc.id, resp));
                    } else {
                        earliest = Some(earliest.map_or(rpc.deadline, |e| e.min(rpc.deadline)));
                        still_pending.push(rpc);
                    }
                }
                PendingRpcKind::WaitViewport {
                    target_w,
                    target_h,
                    start_seq,
                } => {
                    if self.viewport_matches_frame(&rpc.preview_id, target_w, target_h, start_seq)
                        || timed_out
                    {
                        let resp = self.status_response_for_terminal(
                            &rpc.preview_id,
                            rpc.terminal_id.as_deref(),
                            None,
                        );
                        self.completed_rpcs.push((rpc.id, resp));
                    } else {
                        earliest = Some(earliest.map_or(rpc.deadline, |e| e.min(rpc.deadline)));
                        still_pending.push(rpc);
                    }
                }
                PendingRpcKind::WaitDom { ref request_id } => {
                    if let Some((_, ok, data, error)) = self.pending_dom.remove(request_id) {
                        self.pending_dom_order.retain(|id| id != request_id);
                        let resp = if ok {
                            PreviewAgentResponse::ok(
                                rpc.preview_id,
                                data.unwrap_or(serde_json::Value::Null),
                            )
                        } else {
                            PreviewAgentResponse::err(
                                error.unwrap_or_else(|| "DOM action failed".to_string()),
                            )
                        };
                        self.completed_rpcs.push((rpc.id, resp));
                    } else if timed_out {
                        self.completed_rpcs.push((
                            rpc.id,
                            PreviewAgentResponse::err("Timed out waiting for preview DOM action"),
                        ));
                    } else {
                        earliest = Some(earliest.map_or(rpc.deadline, |e| e.min(rpc.deadline)));
                        still_pending.push(rpc);
                    }
                }
                PendingRpcKind::BatchWaitDom {
                    request_id,
                    observe,
                    expected_origin,
                    pre_error_seq,
                } => {
                    if let Some((_, ok, data, error)) = self.pending_dom.remove(&request_id) {
                        self.pending_dom_order.retain(|id| id != &request_id);
                        if !ok {
                            self.completed_rpcs.push((
                                rpc.id,
                                PreviewAgentResponse::err(
                                    error.unwrap_or_else(|| "Batch action failed".to_string()),
                                ),
                            ));
                            continue;
                        }
                        let mut batch_data = data.unwrap_or_else(|| serde_json::json!({}));
                        self.merge_batch_errors(&rpc.preview_id, pre_error_seq, &mut batch_data);
                        let is_cross_origin =
                            batch_data.get("abortReason").and_then(|v| v.as_str())
                                == Some("cross_origin_navigation");
                        let foveated_rect = foveated_crop_from_batch_data(&batch_data);
                        let skip_unchanged_foveated =
                            observe.wants_foveated() && batch_visual_unchanged(&batch_data);
                        let wants_ambiguous_crop =
                            batch_data.get("abortReason").and_then(|v| v.as_str())
                                == Some("ambiguous_target")
                                && foveated_rect.is_some();
                        if ((observe.wants_screenshot() && !skip_unchanged_foveated)
                            || wants_ambiguous_crop)
                            && !is_cross_origin
                        {
                            if self
                                .check_session_expected_origin(
                                    &rpc.preview_id,
                                    expected_origin.as_deref(),
                                )
                                .is_err()
                            {
                                if let Some(obj) = batch_data.as_object_mut() {
                                    obj.insert("aborted".into(), serde_json::json!(true));
                                    obj.insert(
                                        "abortReason".into(),
                                        serde_json::json!("cross_origin_navigation"),
                                    );
                                }
                                self.completed_rpcs.push((
                                    rpc.id,
                                    PreviewAgentResponse::ok(rpc.preview_id, batch_data),
                                ));
                                continue;
                            }
                            match self.spawn_screenshot_encode(
                                &rpc.preview_id,
                                foveated_rect,
                                None,
                                false,
                                expected_origin.as_deref(),
                            ) {
                                Ok(rx) => {
                                    let next_deadline = now + DEFAULT_SIDECAR_WAIT;
                                    earliest = Some(
                                        earliest.map_or(next_deadline, |e| e.min(next_deadline)),
                                    );
                                    still_pending.push(PendingAgentRpc {
                                        id: rpc.id,
                                        preview_id: rpc.preview_id,
                                        terminal_id: rpc.terminal_id,
                                        deadline: next_deadline,
                                        kind: PendingRpcKind::BatchEncodingScreenshot {
                                            batch_data,
                                            rx,
                                        },
                                    });
                                    continue;
                                }
                                Err(err) => {
                                    if let Some(obj) = batch_data.as_object_mut() {
                                        obj.insert(
                                            "screenshotError".into(),
                                            serde_json::json!(err),
                                        );
                                    }
                                    self.completed_rpcs.push((
                                        rpc.id,
                                        PreviewAgentResponse::ok(rpc.preview_id, batch_data),
                                    ));
                                    continue;
                                }
                            }
                        }
                        self.completed_rpcs
                            .push((rpc.id, PreviewAgentResponse::ok(rpc.preview_id, batch_data)));
                    } else if timed_out {
                        self.completed_rpcs.push((
                            rpc.id,
                            PreviewAgentResponse::err("Timed out waiting for preview batch action"),
                        ));
                    } else {
                        earliest = Some(earliest.map_or(rpc.deadline, |e| e.min(rpc.deadline)));
                        still_pending.push(PendingAgentRpc {
                            id: rpc.id,
                            preview_id: rpc.preview_id,
                            terminal_id: rpc.terminal_id,
                            deadline: rpc.deadline,
                            kind: PendingRpcKind::BatchWaitDom {
                                request_id,
                                observe,
                                expected_origin,
                                pre_error_seq,
                            },
                        });
                    }
                }
                PendingRpcKind::BatchEncodingScreenshot { mut batch_data, rx } => match rx
                    .try_recv()
                {
                    Ok(Ok(outcome)) => {
                        self.record_screenshot_cache(outcome.cache_fill);
                        self.register_temp_image(outcome.output.image_path.clone());
                        merge_screenshot_into_batch_data(&mut batch_data, &outcome.output);
                        self.completed_rpcs
                            .push((rpc.id, PreviewAgentResponse::ok(rpc.preview_id, batch_data)));
                    }
                    Ok(Err(err)) => {
                        if let Some(obj) = batch_data.as_object_mut() {
                            obj.insert("screenshotError".into(), serde_json::json!(err));
                        }
                        self.completed_rpcs
                            .push((rpc.id, PreviewAgentResponse::ok(rpc.preview_id, batch_data)));
                    }
                    Err(mpsc::TryRecvError::Disconnected) => {
                        if let Some(obj) = batch_data.as_object_mut() {
                            obj.insert(
                                "screenshotError".into(),
                                serde_json::json!("Screenshot encoder worker disconnected"),
                            );
                        }
                        self.completed_rpcs
                            .push((rpc.id, PreviewAgentResponse::ok(rpc.preview_id, batch_data)));
                    }
                    Err(mpsc::TryRecvError::Empty) => {
                        if timed_out {
                            if let Some(obj) = batch_data.as_object_mut() {
                                obj.insert(
                                    "screenshotError".into(),
                                    serde_json::json!("Timed out encoding batch screenshot"),
                                );
                            }
                            self.completed_rpcs.push((
                                rpc.id,
                                PreviewAgentResponse::ok(rpc.preview_id, batch_data),
                            ));
                        } else {
                            earliest = Some(earliest.map_or(rpc.deadline, |e| e.min(rpc.deadline)));
                            still_pending.push(PendingAgentRpc {
                                id: rpc.id,
                                preview_id: rpc.preview_id,
                                terminal_id: rpc.terminal_id,
                                deadline: rpc.deadline,
                                kind: PendingRpcKind::BatchEncodingScreenshot { batch_data, rx },
                            });
                        }
                    }
                },
                PendingRpcKind::ScreenshotWaitSettled {
                    selector,
                    rect,
                    format,
                    full_scale,
                    expected_origin,
                    min_frame_gen,
                } => {
                    let frame_ready = match min_frame_gen {
                        Some(req_gen) => self
                            .session_by_id(&rpc.preview_id)
                            .is_some_and(|s| s.frame_generation >= req_gen),
                        None => true,
                    };
                    if (self.is_session_settled(&rpc.preview_id) && frame_ready) || timed_out {
                        if let Some(sel) = selector {
                            match self.dispatch_dom_action(
                                &rpc.preview_id,
                                PreviewDomAction::Rect { selector: sel },
                                expected_origin.clone(),
                            ) {
                                Ok((request_id, timeout)) => {
                                    let next_deadline = now + timeout;
                                    earliest = Some(
                                        earliest.map_or(next_deadline, |e| e.min(next_deadline)),
                                    );
                                    still_pending.push(PendingAgentRpc {
                                        id: rpc.id,
                                        preview_id: rpc.preview_id,
                                        terminal_id: rpc.terminal_id,
                                        deadline: next_deadline,
                                        kind: PendingRpcKind::ScreenshotWaitRect {
                                            request_id,
                                            format,
                                            full_scale,
                                            expected_origin,
                                        },
                                    });
                                }
                                Err(err) => {
                                    self.completed_rpcs
                                        .push((rpc.id, PreviewAgentResponse::err(err)));
                                }
                            }
                        } else {
                            match self.spawn_screenshot_encode(
                                &rpc.preview_id,
                                rect,
                                format,
                                full_scale,
                                expected_origin.as_deref(),
                            ) {
                                Ok(rx) => {
                                    let next_deadline = now + DEFAULT_SIDECAR_WAIT;
                                    earliest = Some(
                                        earliest.map_or(next_deadline, |e| e.min(next_deadline)),
                                    );
                                    still_pending.push(PendingAgentRpc {
                                        id: rpc.id,
                                        preview_id: rpc.preview_id,
                                        terminal_id: rpc.terminal_id,
                                        deadline: next_deadline,
                                        kind: PendingRpcKind::ScreenshotEncoding { rx },
                                    });
                                }
                                Err(err) => {
                                    self.completed_rpcs
                                        .push((rpc.id, PreviewAgentResponse::err(err)));
                                }
                            }
                        }
                    } else {
                        earliest = Some(earliest.map_or(rpc.deadline, |e| e.min(rpc.deadline)));
                        still_pending.push(PendingAgentRpc {
                            id: rpc.id,
                            preview_id: rpc.preview_id,
                            terminal_id: rpc.terminal_id,
                            deadline: rpc.deadline,
                            kind: PendingRpcKind::ScreenshotWaitSettled {
                                selector,
                                rect,
                                format,
                                full_scale,
                                expected_origin,
                                min_frame_gen,
                            },
                        });
                    }
                }
                PendingRpcKind::ScreenshotWaitRect {
                    request_id,
                    format,
                    full_scale,
                    expected_origin,
                } => {
                    if let Some((_, ok, data, error)) = self.pending_dom.remove(&request_id) {
                        self.pending_dom_order.retain(|id| id != &request_id);
                        if !ok {
                            self.completed_rpcs.push((
                                rpc.id,
                                PreviewAgentResponse::err(
                                    error.unwrap_or_else(|| "DOM rect query failed".to_string()),
                                ),
                            ));
                            continue;
                        }
                        let crop_rect = data.and_then(|d| {
                            serde_json::from_value::<WebPreviewRect>(d["rect"].clone()).ok()
                        });
                        match self.spawn_screenshot_encode(
                            &rpc.preview_id,
                            crop_rect,
                            format,
                            full_scale,
                            expected_origin.as_deref(),
                        ) {
                            Ok(rx) => {
                                let next_deadline = now + DEFAULT_SIDECAR_WAIT;
                                earliest =
                                    Some(earliest.map_or(next_deadline, |e| e.min(next_deadline)));
                                still_pending.push(PendingAgentRpc {
                                    id: rpc.id,
                                    preview_id: rpc.preview_id,
                                    terminal_id: rpc.terminal_id,
                                    deadline: next_deadline,
                                    kind: PendingRpcKind::ScreenshotEncoding { rx },
                                });
                            }
                            Err(err) => {
                                self.completed_rpcs
                                    .push((rpc.id, PreviewAgentResponse::err(err)));
                            }
                        }
                    } else if timed_out {
                        self.completed_rpcs.push((
                            rpc.id,
                            PreviewAgentResponse::err("Timed out waiting for preview element rect"),
                        ));
                    } else {
                        earliest = Some(earliest.map_or(rpc.deadline, |e| e.min(rpc.deadline)));
                        still_pending.push(PendingAgentRpc {
                            id: rpc.id,
                            preview_id: rpc.preview_id,
                            terminal_id: rpc.terminal_id,
                            deadline: rpc.deadline,
                            kind: PendingRpcKind::ScreenshotWaitRect {
                                request_id,
                                format,
                                full_scale,
                                expected_origin,
                            },
                        });
                    }
                }
                PendingRpcKind::ScreenshotEncoding { rx } => match rx.try_recv() {
                    Ok(Ok(outcome)) => {
                        self.record_screenshot_cache(outcome.cache_fill);
                        self.register_temp_image(outcome.output.image_path.clone());
                        self.completed_rpcs
                            .push((rpc.id, screenshot_response(outcome.output)));
                    }
                    Ok(Err(err)) => {
                        self.completed_rpcs
                            .push((rpc.id, PreviewAgentResponse::err(err)));
                    }
                    Err(mpsc::TryRecvError::Disconnected) => {
                        self.completed_rpcs.push((
                            rpc.id,
                            PreviewAgentResponse::err("Screenshot encoder worker exited"),
                        ));
                    }
                    Err(mpsc::TryRecvError::Empty) => {
                        if timed_out {
                            self.completed_rpcs.push((
                                rpc.id,
                                PreviewAgentResponse::err("Timed out encoding preview screenshot"),
                            ));
                        } else {
                            earliest = Some(earliest.map_or(rpc.deadline, |e| e.min(rpc.deadline)));
                            still_pending.push(PendingAgentRpc {
                                id: rpc.id,
                                preview_id: rpc.preview_id,
                                terminal_id: rpc.terminal_id,
                                deadline: rpc.deadline,
                                kind: PendingRpcKind::ScreenshotEncoding { rx },
                            });
                        }
                    }
                },
            }
        }

        self.pending_rpcs = still_pending;
        if let Some(next) = earliest {
            self.deadline_waker.arm(next, self.waker.as_ref());
        } else {
            self.deadline_waker.clear();
        }
        self.sync_tab_visibility(self.pane_visible);
    }

    fn fail_pending_rpcs_for_preview(&mut self, preview_id: &str, message: &str) {
        let mut keep = Vec::with_capacity(self.pending_rpcs.len());
        let mut failed_any = false;
        for rpc in self.pending_rpcs.drain(..) {
            if rpc.preview_id == preview_id && !rpc.is_encoding() {
                failed_any = true;
                self.completed_rpcs
                    .push((rpc.id, PreviewAgentResponse::err(message)));
            } else {
                keep.push(rpc);
            }
        }
        self.pending_rpcs = keep;
        if self.pending_rpcs.is_empty() {
            self.deadline_waker.clear();
        }
        self.sync_tab_visibility(self.pane_visible);
        if failed_any && let Some(wake) = self.waker.as_ref() {
            wake();
        }
    }

    fn fail_all_pending_rpcs(&mut self, message: &str) {
        let mut keep = Vec::with_capacity(self.pending_rpcs.len());
        let mut failed_any = false;
        for rpc in self.pending_rpcs.drain(..) {
            if !rpc.is_encoding() {
                failed_any = true;
                self.completed_rpcs
                    .push((rpc.id, PreviewAgentResponse::err(message)));
            } else {
                keep.push(rpc);
            }
        }
        self.pending_rpcs = keep;
        if self.pending_rpcs.is_empty() {
            self.deadline_waker.clear();
        }
        self.sync_tab_visibility(self.pane_visible);
        if failed_any && let Some(wake) = self.waker.as_ref() {
            wake();
        }
    }

    /// Seeds an in-memory Web Preview session for headless UI tests and `--scene preview`
    /// without spawning `selt-browser-engine` or touching disk.
    pub fn seed_demo_preview(&mut self, project_id: &str, url: &str, title: &str) -> String {
        let preview_id = format!("preview-demo-{project_id}");
        let (w, h) = (960u32, 600u32);
        let mut rgba = vec![0u8; (w * h * 4) as usize];
        for y in 0..h {
            for x in 0..w {
                let idx = ((y * w + x) * 4) as usize;
                let (r, g, b) = if y < 44 {
                    (22, 26, 36)
                } else if (28..280).contains(&x) && (72..140).contains(&y) {
                    (44, 96, 206)
                } else if (28..420).contains(&x) && (160..240).contains(&y) {
                    (22, 27, 38)
                } else {
                    (15, 18, 26)
                };
                rgba[idx] = r;
                rgba[idx + 1] = g;
                rgba[idx + 2] = b;
                rgba[idx + 3] = 255;
            }
        }
        let session = PreviewSession {
            state: WebPreviewState {
                preview_id: preview_id.clone(),
                project_id: project_id.to_string(),
                url: url.to_string(),
                title: title.to_string(),
                loading: false,
                can_go_back: true,
                can_go_forward: false,
                viewport: WebPreviewViewport::Desktop,
                inspect: true,
                private: false,
                error_count: 1,
                handoff: Some(WebPreviewHandoff {
                    id: 1,
                    reason: "Complete SSO login in the preview and press Continue".to_string(),
                }),
                owner_terminal_id: None,
                loading_progress: None,
                cursor: PreviewCursor::Default,
                last_load_error: None,
            },
            errors: vec!["[console] ReferenceError: sessionToken is not defined".to_string()],
            console_logs: vec!["[console.log] Preview initialized".to_string()],
            network_logs: vec!["[network] GET http://localhost:3000/ -> 200".to_string()],
            picked: Some(WebPreviewPickedElement {
                kind: PickKind::Element,
                selector: "#deploy-btn".to_string(),
                tag: "button".to_string(),
                text: "Deploy workspace".to_string(),
                rect: WebPreviewRect {
                    x: 28,
                    y: 72,
                    width: 252,
                    height: 68,
                },
                url: url.to_string(),
            }),
            frame: Some(PreviewFrame {
                width: w,
                height: h,
                logical_width: w,
                logical_height: h,
                rgba,
                generation: 1,
                dirty_rects: Vec::new(),
            }),
            frame_generation: 1,
            paint_seq: 1,
            error_total_seq: 1,
            awaiting_nav_frame: false,
            nav_seq: 0,
        };
        self.sessions.retain(|s| s.state.preview_id != preview_id);
        self.sessions.push(session);
        self.active_project_key = project_id.to_string();
        self.active = Some(self.sessions.len() - 1);
        self.last_active_by_project
            .insert(project_id.to_string(), preview_id.clone());
        preview_id
    }

    /// Sets simulated sidecar crash and/or load-error state for headless UI tests.
    pub fn seed_demo_preview_failure(
        &mut self,
        preview_id: &str,
        sidecar_crash: Option<&str>,
        load_error: Option<&str>,
    ) {
        self.sidecar_crashed = sidecar_crash.is_some();
        self.sidecar_crash_message = sidecar_crash.map(str::to_string);
        if let Some(sess) = self
            .sessions
            .iter_mut()
            .find(|s| s.state.preview_id == preview_id)
        {
            sess.state.last_load_error = load_error.map(str::to_string);
        }
    }

    fn ensure_sidecar(&mut self) -> Result<(), String> {
        if !self.is_sidecar_running() {
            self.reset_dead_sidecar();
            let proc =
                BrowserEngineProcess::spawn(self.waker.clone(), Some(self.cache_dir.as_path()))?;
            self.process = Some(proc);
            self.sidecar_crashed = false;
            self.sidecar_crash_message = None;
        }
        Ok(())
    }

    fn ensure_sidecar_if_crashed(&mut self) -> Result<(), String> {
        if self.process.is_none() && self.sidecar_crashed && !self.sessions.is_empty() {
            if self.is_crash_loop_blocked() {
                return Err(self.crash_loop_error());
            }
            self.ensure_sidecar_and_recreate_sessions()?;
        }
        Ok(())
    }

    fn ensure_sidecar_and_recreate_sessions(&mut self) -> Result<(), String> {
        self.ensure_sidecar()?;
        let scale_millis = (self.canvas_scale.clamp(1.0, 4.0) * 1000.0).round() as u32;
        let snapshot: Vec<(String, String, WebPreviewViewport, bool, bool, String, u64)> = self
            .sessions
            .iter_mut()
            .map(|s| {
                let will_nav = !s.state.url.is_empty() && s.state.url != "about:blank";
                s.nav_seq = u64::from(will_nav);
                s.state.last_load_error = None;
                s.state.can_go_back = false;
                s.state.can_go_forward = false;
                s.state.loading_progress = None;
                s.state.loading = will_nav;
                s.awaiting_nav_frame = will_nav;
                s.frame = None;
                s.picked = None;
                (
                    s.state.preview_id.clone(),
                    s.state.project_id.clone(),
                    s.state.viewport,
                    s.state.private,
                    s.state.inspect,
                    s.state.url.clone(),
                    s.nav_seq,
                )
            })
            .collect();
        for (preview_id, project_id, viewport, private, inspect, url, nav_seq) in snapshot {
            let (w, h) = if viewport == WebPreviewViewport::Desktop
                && self.canvas_span[0] >= 100.0
                && self.canvas_span[1] >= 100.0
            {
                (
                    Some((self.canvas_span[0].round() as u32).clamp(320, 3840)),
                    Some((self.canvas_span[1].round() as u32).clamp(240, 2160)),
                )
            } else {
                (None, None)
            };
            let zoom_level = self.zoom_levels.get(&preview_id).copied().unwrap_or(0);
            let Some(proc) = self.process.as_mut() else {
                return Err("Browser engine is not running".to_string());
            };
            proc.send(&BrowserEngineCommand::CreateSession {
                preview_id: preview_id.clone(),
                project_id,
                viewport,
                private,
                width: w,
                height: h,
                scale_millis: Some(scale_millis),
            })?;
            let (lw, lh) = match (w, h) {
                (Some(w), Some(h)) => (w, h),
                _ => viewport.dimensions(),
            };
            self.applied_logical_sizes
                .insert(preview_id.clone(), (lw, lh));
            self.applied_scale_millis
                .insert(preview_id.clone(), scale_millis);
            if let (Some(w), Some(h)) = (w, h) {
                self.desktop_logical_sizes
                    .insert(preview_id.clone(), (w, h));
            }
            let Some(proc) = self.process.as_mut() else {
                return Err("Browser engine is not running".to_string());
            };
            if inspect {
                let _ = proc.send(&BrowserEngineCommand::SetInspect {
                    preview_id: preview_id.clone(),
                    enabled: true,
                });
            }
            if zoom_level != 0 {
                let _ = proc.send(&BrowserEngineCommand::SetZoom {
                    preview_id: preview_id.clone(),
                    level_hundredths: zoom_level,
                });
            }
            if !url.is_empty() && url != "about:blank" {
                proc.send(&BrowserEngineCommand::Navigate {
                    preview_id,
                    url,
                    nav_seq,
                })?;
            }
        }
        self.sync_tab_visibility(self.pane_visible);
        Ok(())
    }

    fn send_cmd(&mut self, cmd: &BrowserEngineCommand) -> Result<(), String> {
        self.ensure_sidecar_if_crashed()?;
        let Some(proc) = self.process.as_mut() else {
            return Err("Browser engine is not running".to_string());
        };
        let res = proc.send(cmd);
        if res.is_err() && !proc.is_alive() {
            let diag = self.sidecar_crash_diagnostic();
            self.mark_sidecar_crashed(diag);
        }
        res
    }

    fn maybe_resize_active_desktop(&mut self) {
        if self.canvas_span[0] < 100.0 || self.canvas_span[1] < 100.0 {
            return;
        }
        let is_desktop = self
            .active_session()
            .is_some_and(|s| s.state.viewport == WebPreviewViewport::Desktop);
        if is_desktop {
            let w = self.canvas_span[0].round() as u32;
            let h = self.canvas_span[1].round() as u32;
            let scale = self.canvas_scale;
            self.resize_active_to_canvas(w, h, scale);
        }
    }

    fn pump_once(&mut self, timeout: Duration) -> bool {
        let mut drained = Vec::new();
        let mut disconnected;
        if let Some(proc) = self.process.as_mut() {
            let (evs, disc) = proc.drain_events();
            drained.extend(evs);
            disconnected = disc;
            if drained.is_empty() && !disconnected {
                match proc.recv_timeout(timeout) {
                    SidecarRecv::Event(ev) => {
                        drained.push(ev);
                        let (more, disc2) = proc.drain_events();
                        drained.extend(more);
                        disconnected = disc2;
                    }
                    SidecarRecv::Timeout => {}
                    SidecarRecv::Disconnected => {
                        disconnected = true;
                    }
                }
            }
        } else {
            return false;
        }
        for ev in drained {
            self.apply_event(ev);
        }
        if disconnected {
            let diag = self.sidecar_crash_diagnostic();
            self.mark_sidecar_crashed(diag);
            return false;
        }
        true
    }

    fn wait_until_settled(&mut self, preview_id: &str, timeout: Duration) {
        self.wait_until_settled_with_frame(preview_id, None, timeout);
    }

    fn wait_until_settled_with_frame(
        &mut self,
        preview_id: &str,
        min_frame_gen: Option<u64>,
        timeout: Duration,
    ) {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            let connected = self.pump_once(Duration::from_millis(20));
            let frame_ready = min_frame_gen.is_none_or(|req| {
                self.session_by_id(preview_id)
                    .is_some_and(|s| s.frame_generation >= req)
            });
            if self.is_session_settled(preview_id) && frame_ready {
                return;
            }
            if !connected {
                return;
            }
        }
    }

    fn viewport_matches_frame(
        &self,
        preview_id: &str,
        target_w: u32,
        target_h: u32,
        start_seq: u64,
    ) -> bool {
        let Some(f) = self
            .session_by_id(preview_id)
            .and_then(|s| s.frame.as_ref())
        else {
            return false;
        };
        let seq_advanced = self
            .viewport_applied_seq
            .get(preview_id)
            .copied()
            .unwrap_or(0)
            > start_seq;
        let logical_match = (f.width.abs_diff(target_w) <= 2 && f.height.abs_diff(target_h) <= 2)
            || (f.logical_width == target_w && f.logical_height == target_h);
        if logical_match {
            return true;
        }
        let scale = self.session_scale(preview_id);
        let pw = (target_w as f32 * scale).round() as u32;
        let ph = (target_h as f32 * scale).round() as u32;
        (f.width.abs_diff(pw) <= 2 && f.height.abs_diff(ph) <= 2)
            && (seq_advanced || (f.logical_width == target_w && f.logical_height == target_h))
    }

    fn wait_for_viewport_applied(
        &mut self,
        preview_id: &str,
        w: u32,
        h: u32,
        start_seq: u64,
        timeout: Duration,
    ) {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            let connected = self.pump_once(Duration::from_millis(20));
            if self.viewport_matches_frame(preview_id, w, h, start_seq) {
                return;
            }
            if !connected {
                return;
            }
        }
    }

    fn session_scale(&self, preview_id: &str) -> f32 {
        self.applied_scale_millis
            .get(preview_id)
            .copied()
            .filter(|&m| m > 0)
            .map_or(self.canvas_scale, |m| m as f32 / 1000.0)
            .clamp(1.0, 4.0)
    }

    fn compute_frame_logical_size(&self, preview_id: &str, phys_w: u32, phys_h: u32) -> (u32, u32) {
        let scale = self.session_scale(preview_id);
        if let Some(&(aw, ah)) = self.applied_logical_sizes.get(preview_id)
            && ((aw == phys_w && ah == phys_h)
                || (phys_w.abs_diff((aw as f32 * scale).round() as u32) <= 2
                    && phys_h.abs_diff((ah as f32 * scale).round() as u32) <= 2))
        {
            return (aw, ah);
        }
        if scale > 1.01 {
            (
                ((phys_w as f32) / scale).round().max(1.0) as u32,
                ((phys_h as f32) / scale).round().max(1.0) as u32,
            )
        } else {
            (phys_w, phys_h)
        }
    }

    fn is_allowed_frame_file_path(&self, path: &Path) -> bool {
        if path.components().any(|c| matches!(c, Component::ParentDir)) {
            return false;
        }
        let Ok(meta) = std::fs::symlink_metadata(path) else {
            return false;
        };
        if !meta.file_type().is_file() || meta.file_type().is_symlink() {
            return false;
        }
        let Some(parent) = path.parent() else {
            return false;
        };
        let Ok(canon_parent) = std::fs::canonicalize(parent) else {
            return false;
        };
        let is_selt_frames_dir =
            std::fs::canonicalize(std::env::temp_dir()).is_ok_and(|canon_tmp| {
                canon_parent.parent() == Some(canon_tmp.as_path())
                    && canon_parent
                        .file_name()
                        .and_then(|n| n.to_str())
                        .is_some_and(|n| n.starts_with("selt-frames-"))
            });
        if is_selt_frames_dir {
            return true;
        }
        std::fs::canonicalize(&self.temp_dir)
            .is_ok_and(|canon_root| canon_parent.starts_with(&canon_root))
    }

    fn agent_dom_action(
        &mut self,
        preview_id: Option<&str>,
        project_scope: Option<&str>,
        terminal_id: Option<&str>,
        expected_origin: Option<&str>,
        action: PreviewDomAction,
    ) -> PreviewAgentResponse {
        let id = match self.resolve_id_for_project_and_terminal(
            preview_id,
            project_scope,
            terminal_id,
        ) {
            Ok(id) => id,
            Err(err) => return PreviewAgentResponse::err(err),
        };
        let awake_id = id.clone();
        match self.with_sync_agent_awake(&awake_id, |mgr| {
            mgr.run_dom_action_with_origin(&id, action, expected_origin)
        }) {
            Ok(data) => PreviewAgentResponse::ok(id, data),
            Err(err) => PreviewAgentResponse::err(err),
        }
    }

    pub fn open_tabs_json_for_project(&self, project_id: &str) -> Vec<serde_json::Value> {
        self.open_tabs_json_filtered(project_id, None, None)
    }

    fn open_tabs_json_filtered(
        &self,
        project_id: &str,
        terminal_id: Option<&str>,
        targeted_preview_id: Option<&str>,
    ) -> Vec<serde_json::Value> {
        let active_for_proj = self
            .last_active_by_project
            .get(project_id)
            .map(String::as_str);
        self.sessions
            .iter()
            .filter(|sess| sess.state.project_id == project_id)
            .map(|sess| {
                let owned_by_you =
                    terminal_id.is_some() && sess.state.owner_terminal_id.as_deref() == terminal_id;
                let explicitly_targeted =
                    targeted_preview_id == Some(sess.state.preview_id.as_str());
                let redact_private = sess.state.private && !owned_by_you && !explicitly_targeted;
                let mut obj = serde_json::Map::new();
                obj.insert("previewId".into(), serde_json::json!(sess.state.preview_id));
                if !redact_private {
                    obj.insert(
                        "url".into(),
                        serde_json::json!(sanitize_preview_url_for_prompt(&sess.state.url)),
                    );
                    obj.insert(
                        "title".into(),
                        serde_json::json!(sanitize_preview_text(&sess.state.title, 160)),
                    );
                }
                obj.insert(
                    "active".into(),
                    serde_json::json!(active_for_proj == Some(sess.state.preview_id.as_str())),
                );
                obj.insert(
                    "handoff".into(),
                    serde_json::json!(sess.state.handoff.is_some()),
                );
                obj.insert("private".into(), serde_json::json!(sess.state.private));
                obj.insert(
                    "ownerTerminalId".into(),
                    serde_json::json!(sess.state.owner_terminal_id),
                );
                obj.insert("ownedByYou".into(), serde_json::json!(owned_by_you));
                serde_json::Value::Object(obj)
            })
            .collect()
    }

    fn status_response_for_terminal(
        &self,
        preview_id: &str,
        terminal_id: Option<&str>,
        targeted_preview_id: Option<&str>,
    ) -> PreviewAgentResponse {
        let Some(s) = self.session_by_id(preview_id) else {
            return PreviewAgentResponse::err("Preview not found");
        };
        let (w, h) = s
            .frame
            .as_ref()
            .map_or_else(|| s.state.viewport.dimensions(), |f| (f.width, f.height));
        let open_tabs =
            self.open_tabs_json_filtered(&s.state.project_id, terminal_id, targeted_preview_id);
        let mut data = serde_json::json!({
            "previewId": s.state.preview_id,
            "projectId": s.state.project_id,
            "url": sanitize_preview_url_for_prompt(&s.state.url),
            "title": sanitize_preview_text(&s.state.title, 200),
            "loading": s.state.loading,
            "canGoBack": s.state.can_go_back,
            "canGoForward": s.state.can_go_forward,
            "viewport": s.state.viewport,
            "private": s.state.private,
            "ownerTerminalId": s.state.owner_terminal_id,
            "ownedByYou": terminal_id.is_some() && s.state.owner_terminal_id.as_deref() == terminal_id,
            "bounds": { "width": w, "height": h },
            "errors": s.errors,
            "openTabs": open_tabs,
            "sidecarCrashed": self.sidecar_crashed,
        });
        if self.sidecar_crashed
            && let Some(msg) = &self.sidecar_crash_message
        {
            data["sidecarCrashMessage"] = serde_json::json!(msg);
        }
        PreviewAgentResponse::ok(preview_id, data)
    }

    fn apply_event(&mut self, ev: BrowserEngineEvent) {
        match ev {
            BrowserEngineEvent::Ready { .. } | BrowserEngineEvent::SessionCreated { .. } => {}
            BrowserEngineEvent::Navigated {
                preview_id,
                url,
                title,
                loading,
                can_go_back,
                can_go_forward,
                nav_seq,
            } => {
                if let Some(s) = self.session_mut(&preview_id) {
                    if nav_seq < s.nav_seq {
                        return;
                    }
                    s.nav_seq = nav_seq;
                    s.state.url = url;
                    s.state.title = title;
                    s.state.loading = loading;
                    s.state.can_go_back = can_go_back;
                    s.state.can_go_forward = can_go_forward;
                    if loading {
                        s.state.loading_progress = Some(0);
                    } else {
                        s.state.loading_progress = None;
                    }
                }
            }
            BrowserEngineEvent::Frame {
                preview_id,
                width,
                height,
                rgba_b64,
                paint_seq,
            } => {
                let Some(expected) = checked_rgba_len(width, height) else {
                    return;
                };
                if rgba_b64.len() > expected.div_ceil(3).saturating_mul(4).saturating_add(4) {
                    return;
                }
                if let Ok(rgba) = STANDARD.decode(rgba_b64) {
                    if rgba.len() != expected {
                        return;
                    }
                    let (lw, lh) = self.compute_frame_logical_size(&preview_id, width, height);
                    let mut invalidate_cache = paint_seq == 0;
                    if let Some(s) = self.session_mut(&preview_id) {
                        let next_gen = s.frame_generation + 1;
                        s.frame_generation = next_gen;
                        if paint_seq != s.paint_seq {
                            invalidate_cache = true;
                        }
                        s.paint_seq = paint_seq;
                        if !s.state.loading {
                            s.awaiting_nav_frame = false;
                        }
                        s.frame = Some(PreviewFrame {
                            width,
                            height,
                            logical_width: lw,
                            logical_height: lh,
                            rgba,
                            generation: next_gen,
                            dirty_rects: vec![[0, 0, width, height]],
                        });
                    }
                    if invalidate_cache {
                        self.screenshot_cache.remove(&preview_id);
                    }
                }
            }
            BrowserEngineEvent::FrameFile {
                preview_id,
                width,
                height,
                path,
                dirty_rects,
                paint_seq,
            } => {
                let Some(expected) = checked_rgba_len(width, height) else {
                    return;
                };
                if self.session_by_id(&preview_id).is_none() {
                    return;
                }
                if !path.starts_with(SHM_URI_PREFIX)
                    && !self.is_allowed_frame_file_path(Path::new(&path))
                {
                    return;
                }
                let (lw, lh) = self.compute_frame_logical_size(&preview_id, width, height);
                if !self.mapped_readers.contains_key(&path)
                    && let Ok(reader) = MappedFrameReader::open(Path::new(&path), expected)
                {
                    self.mapped_readers.insert(path.clone(), reader);
                }
                let mapped_ok = self
                    .mapped_readers
                    .get_mut(&path)
                    .and_then(|r| r.slice(expected).ok());
                if let Some(mapped) = mapped_ok {
                    let mut invalidate_cache = paint_seq == 0;
                    if let Some(s) = self
                        .sessions
                        .iter_mut()
                        .find(|s| s.state.preview_id == preview_id)
                    {
                        let next_gen = s.frame_generation + 1;
                        s.frame_generation = next_gen;
                        if paint_seq != s.paint_seq {
                            invalidate_cache = true;
                        }
                        s.paint_seq = paint_seq;
                        if !s.state.loading {
                            s.awaiting_nav_frame = false;
                        }
                        if let Some(existing) = s.frame.as_mut()
                            && existing.width == width
                            && existing.height == height
                            && existing.rgba.len() == expected
                        {
                            if dirty_rects.is_empty() {
                                existing.rgba.copy_from_slice(mapped);
                            } else {
                                copy_rgba_rects(
                                    &mut existing.rgba,
                                    mapped,
                                    width,
                                    height,
                                    &dirty_rects,
                                );
                            }
                            existing.logical_width = lw;
                            existing.logical_height = lh;
                            existing.generation = next_gen;
                            merge_dirty_rects(
                                &mut existing.dirty_rects,
                                &dirty_rects,
                                width,
                                height,
                            );
                        } else {
                            s.frame = Some(PreviewFrame {
                                width,
                                height,
                                logical_width: lw,
                                logical_height: lh,
                                rgba: mapped.to_vec(),
                                generation: next_gen,
                                dirty_rects: vec![[0, 0, width, height]],
                            });
                        }
                    }
                    if invalidate_cache {
                        self.screenshot_cache.remove(&preview_id);
                    }
                    // Mutate LRU slot tracking only after opening/mapping succeeds so an
                    // unopenable frame cannot evict a live reader. Never call
                    // `cleanup_frame_slot` on eviction while the writer may still own the slot.
                    let slot_paths = self
                        .mapped_paths_by_session
                        .entry(preview_id.clone())
                        .or_default();
                    if let Some(pos) = slot_paths.iter().position(|p| p == &path) {
                        if pos + 1 < slot_paths.len() {
                            let existing = slot_paths.remove(pos);
                            slot_paths.push(existing);
                        }
                    } else {
                        slot_paths.push(path);
                        while slot_paths.len() > 2 {
                            let evicted = slot_paths.remove(0);
                            self.mapped_readers.remove(&evicted);
                        }
                    }
                } else {
                    self.mapped_readers.remove(&path);
                    if let Some(paths) = self.mapped_paths_by_session.get_mut(&preview_id) {
                        paths.retain(|p| p != &path);
                    }
                    if !path.starts_with(SHM_URI_PREFIX)
                        && let Ok(rgba) = read_frame_file_nofollow(Path::new(&path), expected)
                    {
                        let mut invalidate_cache = paint_seq == 0;
                        if let Some(s) = self.session_mut(&preview_id) {
                            let next_gen = s.frame_generation + 1;
                            s.frame_generation = next_gen;
                            if paint_seq != s.paint_seq {
                                invalidate_cache = true;
                            }
                            s.paint_seq = paint_seq;
                            if !s.state.loading {
                                s.awaiting_nav_frame = false;
                            }
                            s.frame = Some(PreviewFrame {
                                width,
                                height,
                                logical_width: lw,
                                logical_height: lh,
                                rgba,
                                generation: next_gen,
                                dirty_rects: vec![[0, 0, width, height]],
                            });
                        }
                        if invalidate_cache {
                            self.screenshot_cache.remove(&preview_id);
                        }
                    }
                }
            }
            BrowserEngineEvent::ConsoleLog {
                preview_id, line, ..
            } => {
                if let Some(s) = self.session_mut(&preview_id) {
                    push_bounded(&mut s.console_logs, line, MAX_PREVIEW_CONSOLE_LOGS);
                }
            }
            BrowserEngineEvent::NetworkLog {
                preview_id, line, ..
            } => {
                if let Some(s) = self.session_mut(&preview_id) {
                    push_bounded(&mut s.network_logs, line, MAX_PREVIEW_NETWORK_LOGS);
                }
            }
            BrowserEngineEvent::Error { preview_id, line } => {
                if let Some(s) = self.session_mut(&preview_id) {
                    push_bounded(&mut s.errors, line, MAX_PREVIEW_ERRORS);
                    s.error_total_seq = s.error_total_seq.saturating_add(1);
                    s.state.error_count = s.errors.len();
                }
            }
            BrowserEngineEvent::Picked {
                preview_id,
                element,
            } => {
                if let Some(s) = self.session_mut(&preview_id) {
                    s.picked = Some(element);
                }
            }
            BrowserEngineEvent::DomActionResult {
                request_id,
                preview_id,
                ok,
                data,
                error,
            } => {
                if self
                    .pending_dom
                    .insert(request_id.clone(), (preview_id, ok, data, error))
                    .is_none()
                {
                    self.pending_dom_order.push_back(request_id);
                }
                while self.pending_dom.len() > MAX_PENDING_DOM_ENTRIES {
                    let Some(oldest) = self.pending_dom_order.pop_front() else {
                        break;
                    };
                    self.pending_dom.remove(&oldest);
                }
            }
            BrowserEngineEvent::SessionClosed { preview_id } => {
                if let Some(idx) = self
                    .sessions
                    .iter()
                    .position(|s| s.state.preview_id == preview_id)
                {
                    self.remove_session_at(idx, false);
                } else {
                    if let Some(paths) = self.mapped_paths_by_session.remove(&preview_id) {
                        for path in paths {
                            self.mapped_readers.remove(&path);
                            cleanup_frame_slot(&path);
                        }
                    }
                    self.pending_dom
                        .retain(|_, (pid, _, _, _)| pid != &preview_id);
                    self.pending_dom_order
                        .retain(|req_id| self.pending_dom.contains_key(req_id));
                    self.screenshot_cache.remove(&preview_id);
                }
            }
            BrowserEngineEvent::Fault {
                preview_id,
                message,
            } => {
                if let Some(id) = preview_id
                    && let Some(s) = self.session_mut(&id)
                {
                    let line =
                        format_preview_error_line(PreviewErrorSource::Load, &message, None, None);
                    push_bounded(&mut s.errors, line, MAX_PREVIEW_ERRORS);
                    s.error_total_seq = s.error_total_seq.saturating_add(1);
                    s.state.error_count = s.errors.len();
                    s.state.loading = false;
                    s.awaiting_nav_frame = false;
                }
            }
            BrowserEngineEvent::CursorChanged { preview_id, cursor } => {
                if let Some(s) = self.session_mut(&preview_id) {
                    s.state.cursor = cursor;
                }
            }
            BrowserEngineEvent::LoadingProgress {
                preview_id,
                progress_pct,
            } => {
                if let Some(s) = self.session_mut(&preview_id) {
                    s.state.loading_progress = Some(progress_pct.min(100));
                }
            }
            BrowserEngineEvent::ViewportApplied {
                preview_id,
                width,
                height,
                scale_millis,
            } => {
                *self
                    .viewport_applied_seq
                    .entry(preview_id.clone())
                    .or_insert(0) += 1;
                if scale_millis > 0 {
                    let prev_scale = self
                        .applied_scale_millis
                        .insert(preview_id.clone(), scale_millis);
                    if prev_scale != Some(scale_millis) {
                        self.screenshot_cache.remove(&preview_id);
                    }
                }
                if width > 0 && height > 0 {
                    let prev_logical = self
                        .applied_logical_sizes
                        .insert(preview_id.clone(), (width, height));
                    if prev_logical != Some((width, height)) {
                        self.screenshot_cache.remove(&preview_id);
                    }
                    let scale = self.session_scale(&preview_id);
                    let expected_pw = (width as f32 * scale).round() as u32;
                    let expected_ph = (height as f32 * scale).round() as u32;
                    if let Some(s) = self.session_mut(&preview_id) {
                        if let Some(f) = s.frame.as_mut()
                            && ((f.width == width && f.height == height)
                                || (f.width.abs_diff(expected_pw) <= 2
                                    && f.height.abs_diff(expected_ph) <= 2))
                        {
                            f.logical_width = width;
                            f.logical_height = height;
                        }
                        if s.state.viewport == WebPreviewViewport::Desktop {
                            self.desktop_logical_sizes
                                .insert(preview_id, (width, height));
                        }
                    }
                }
            }
            BrowserEngineEvent::RenderProcessCrashed { preview_id, status } => {
                let msg = format!("Preview renderer process crashed ({status})");
                if let Some(s) = self.session_mut(&preview_id) {
                    let line =
                        format_preview_error_line(PreviewErrorSource::Load, &msg, None, None);
                    push_bounded(&mut s.errors, line, MAX_PREVIEW_ERRORS);
                    s.error_total_seq = s.error_total_seq.saturating_add(1);
                    s.state.error_count = s.errors.len();
                    s.state.loading = false;
                    s.awaiting_nav_frame = false;
                    s.state.loading_progress = None;
                    s.state.last_load_error = Some(msg.clone());
                }
                self.mark_sidecar_crashed(msg);
            }
            BrowserEngineEvent::PopupOpened {
                parent_preview_id,
                preview_id,
                url,
            } => {
                if self.session_by_id(&preview_id).is_some() {
                    return;
                }
                if self.sessions.len() >= MAX_OPEN_PREVIEWS {
                    if let Some(proc) = self.process.as_mut() {
                        let _ = proc.send(&BrowserEngineCommand::CloseSession { preview_id });
                    }
                    return;
                }
                let clean_url = normalize_preview_url(&url)
                    .map(|n| n.url)
                    .unwrap_or_else(|_| "about:blank".to_string());
                let is_loading = clean_url != "about:blank";
                let (project_id, private, owner_terminal_id) = self
                    .session_by_id(&parent_preview_id)
                    .map(|p| {
                        (
                            p.state.project_id.clone(),
                            p.state.private,
                            p.state.owner_terminal_id.clone(),
                        )
                    })
                    .unwrap_or_else(|| (self.active_project_key.clone(), false, None));
                self.sessions.push(PreviewSession {
                    state: WebPreviewState {
                        preview_id: preview_id.clone(),
                        project_id: project_id.clone(),
                        url: clean_url,
                        title: String::new(),
                        loading: is_loading,
                        can_go_back: false,
                        can_go_forward: false,
                        viewport: WebPreviewViewport::Desktop,
                        inspect: false,
                        private,
                        error_count: 0,
                        handoff: None,
                        owner_terminal_id,
                        loading_progress: is_loading.then_some(0),
                        cursor: PreviewCursor::Default,
                        last_load_error: None,
                    },
                    errors: Vec::new(),
                    console_logs: Vec::new(),
                    network_logs: Vec::new(),
                    picked: None,
                    frame: None,
                    frame_generation: 0,
                    paint_seq: 0,
                    error_total_seq: 0,
                    awaiting_nav_frame: is_loading,
                    nav_seq: 1,
                });
                self.focus_session_for_project(&preview_id, &project_id);
                self.maybe_resize_active_desktop();
                self.sync_tab_visibility(self.pane_visible);
            }
        }
    }

    fn find_reusable_tab_for_project_and_terminal(
        &self,
        project_id: &str,
        terminal_id: Option<&str>,
    ) -> Option<String> {
        if let Some(remembered) = self.last_active_by_project.get(project_id)
            && self.session_by_id(remembered).is_some_and(|s| {
                s.state.project_id == project_id
                    && s.state.handoff.is_none()
                    && !s.state.private
                    && tab_owned_by(s, terminal_id)
            })
        {
            return Some(remembered.clone());
        }
        self.session_indices_for_project(project_id)
            .into_iter()
            .rev()
            .find_map(|idx| {
                let s = &self.sessions[idx];
                (s.state.handoff.is_none() && !s.state.private && tab_owned_by(s, terminal_id))
                    .then(|| s.state.preview_id.clone())
            })
    }

    fn focus_session_for_project(&mut self, preview_id: &str, project_id: &str) {
        self.last_active_by_project
            .insert(project_id.to_string(), preview_id.to_string());
        if self.active_project_key == project_id {
            self.active = self
                .sessions
                .iter()
                .position(|s| s.state.preview_id == preview_id);
        }
    }

    fn resolve_id_for_project_and_terminal(
        &self,
        preview_id: Option<&str>,
        project_scope: Option<&str>,
        terminal_id: Option<&str>,
    ) -> Result<String, String> {
        if let Some(id) = preview_id
            && !id.trim().is_empty()
        {
            if let Some(session) = self.session_by_id(id) {
                if let Some(proj) = project_scope
                    && session.state.project_id != proj
                {
                    return Err(format!("Preview {id} belongs to another project"));
                }
                return Ok(id.to_string());
            }
            return Err(format!("Preview not found: {id}"));
        }
        let target_project = project_scope.unwrap_or(&self.active_project_key);
        if let Some(remembered) = self.last_active_by_project.get(target_project)
            && self.session_by_id(remembered).is_some_and(|s| {
                s.state.project_id == target_project
                    && !s.state.private
                    && tab_owned_by(s, terminal_id)
            })
        {
            return Ok(remembered.clone());
        }
        let indices = self.session_indices_for_project(target_project);
        if let Some(&last_idx) = indices.iter().rev().find(|&&i| {
            let s = &self.sessions[i];
            !s.state.private && tab_owned_by(s, terminal_id)
        }) {
            return Ok(self.sessions[last_idx].state.preview_id.clone());
        }
        if !indices.is_empty() {
            return Err(
                "No accessible Web Preview session for this terminal (pass preview_id explicitly to target a private or other-terminal tab)"
                    .to_string(),
            );
        }
        if project_scope.is_some() {
            Err("No active Web Preview session for this project".to_string())
        } else {
            Err("No active Web Preview session".to_string())
        }
    }

    fn ensure_session_exists(&self, preview_id: &str) -> Result<(), String> {
        if self.session_by_id(preview_id).is_some() {
            Ok(())
        } else {
            Err(format!("Preview not found: {preview_id}"))
        }
    }

    fn session_mut(&mut self, preview_id: &str) -> Option<&mut PreviewSession> {
        self.sessions
            .iter_mut()
            .find(|s| s.state.preview_id == preview_id)
    }

    /// Synchronously requests sidecar shutdown and waits (bounded by the reaper barrier)
    /// for CEF to flush storage and exit before process termination (`libc::_exit`).
    pub fn shutdown_blocking(&mut self) {
        self.process.take();
        wait_for_profile_shutdown(Some(&self.cache_dir));
    }
}

impl Drop for WebPreviewManager {
    fn drop(&mut self) {
        self.process.take();
        self.mapped_readers.clear();
        for (_, paths) in self.mapped_paths_by_session.drain() {
            for path in paths {
                cleanup_frame_slot(&path);
            }
        }
        while let Some(path) = self.temp_images.pop_front() {
            let _ = std::fs::remove_file(path);
        }
    }
}

const MAX_PROFILE_HTTP_CACHE_BYTES: u64 = 20 * 1024 * 1024;
const MAX_PROFILE_CODE_CACHE_BYTES: u64 = 16 * 1024 * 1024;
const CEF_BLOAT_DIRS: &[&str] = &[
    "frames",
    "component_crx_cache",
    "extensions_crx_cache",
    "WasmTtsEngine",
    "WidevineCdm",
    "OnDeviceHeadSuggestModel",
    "ZxcvbnData",
    "OptimizationHints",
    "OptGuidePredictionModels",
    "OptimizationGuideModelsManifest",
    "ActorSafetyLists",
    "Crowd Deny",
    "SafetyTips",
    "Subresource Filter",
    "MEIPreload",
    "CertificateRevocation",
    "segmentation_platform",
    "AmountExtractionHeuristicRegexes",
    "CaptchaProviders",
    "FileTypePolicies",
    "SSLErrorAssistant",
    "Variations",
    "GraphiteDawnCache",
];

fn is_real_dir(path: &std::path::Path) -> bool {
    std::fs::symlink_metadata(path)
        .is_ok_and(|m| m.file_type().is_dir() && !m.file_type().is_symlink())
}

#[cfg(unix)]
fn local_hostname() -> Option<String> {
    let mut buf = [0u8; 256];
    // SAFETY: `buf` is writable for `buf.len()` bytes.
    if unsafe { libc::gethostname(buf.as_mut_ptr().cast::<libc::c_char>(), buf.len()) } != 0 {
        return None;
    }
    let nul = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
    std::str::from_utf8(&buf[..nul]).ok().map(str::to_string)
}

fn has_live_singleton_lock(cache_dir: &std::path::Path) -> bool {
    let lock_path = cache_dir.join("SingletonLock");
    let Ok(meta) = std::fs::symlink_metadata(&lock_path) else {
        return false;
    };
    #[cfg(unix)]
    if meta.file_type().is_symlink()
        && let Ok(target) = std::fs::read_link(&lock_path)
        && let Some(target_str) = target.to_str()
        && let Some((host, pid_str)) = target_str.rsplit_once('-')
        && let Ok(pid) = pid_str.parse::<libc::pid_t>()
        && pid > 0
        && local_hostname().as_deref() == Some(host)
    {
        // SAFETY: `kill(pid, 0)` performs only a PID liveness/permission check.
        let rc = unsafe { libc::kill(pid, 0) };
        if rc == -1 && std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH) {
            return false;
        }
    }
    #[cfg(not(unix))]
    let _ = meta;
    true
}

fn dir_size_bytes(root: &std::path::Path) -> u64 {
    let mut total = 0u64;
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let Ok(meta) = std::fs::symlink_metadata(&path) else {
                continue;
            };
            let ft = meta.file_type();
            if ft.is_symlink() {
                continue;
            }
            if ft.is_file() {
                total = total.saturating_add(meta.len());
            } else if ft.is_dir() {
                stack.push(path);
            }
        }
    }
    total
}

/// Removes legacy disk-backed RGBA frame buffers (`frames/`), Chromium
/// component-updater bloat directories, and oversized HTTP/Code caches from
/// `cache_dir` while strictly preserving shared and legacy cookies and storage.
///
/// No-ops safely if a live sidecar/shutdown barrier or `SingletonLock` owns `cache_dir`.
pub fn prune_legacy_preview_cache(cache_dir: &std::path::Path) -> u64 {
    let lock = profile_cache_lock(cache_dir);
    let _guard = lock.lock().ok();
    if !is_real_dir(cache_dir)
        || is_profile_active_or_stopping(cache_dir)
        || has_live_singleton_lock(cache_dir)
    {
        return 0;
    }
    let mut reclaimed = 0u64;
    for name in CEF_BLOAT_DIRS {
        let target = cache_dir.join(name);
        if is_real_dir(&target) {
            let sz = dir_size_bytes(&target);
            if std::fs::remove_dir_all(&target).is_ok() {
                reclaimed = reclaimed.saturating_add(sz);
            }
        }
    }
    if let Ok(entries) = std::fs::read_dir(cache_dir) {
        for entry in entries.flatten() {
            let fname = entry.file_name();
            let name = fname.to_string_lossy();
            if name != "shared" && !name.starts_with("p_") {
                continue;
            }
            let proj_dir = entry.path();
            if !is_real_dir(&proj_dir) {
                continue;
            }
            for (sub, cap) in [
                ("Cache", MAX_PROFILE_HTTP_CACHE_BYTES),
                ("Code Cache", MAX_PROFILE_CODE_CACHE_BYTES),
            ] {
                let sub_dir = proj_dir.join(sub);
                if is_real_dir(&sub_dir) {
                    let sz = dir_size_bytes(&sub_dir);
                    if sz > cap && std::fs::remove_dir_all(&sub_dir).is_ok() {
                        reclaimed = reclaimed.saturating_add(sz);
                    }
                }
            }
        }
    }
    reclaimed
}

#[cfg(any(target_os = "macos", test))]
fn code_sign_clone_dir_from_tmpdir(tmpdir: &std::path::Path) -> Option<PathBuf> {
    if !(tmpdir.starts_with("/var/folders") || tmpdir.starts_with("/private/var/folders")) {
        return None;
    }
    if tmpdir.file_name().and_then(|n| n.to_str()) != Some("T") {
        return None;
    }
    tmpdir
        .parent()
        .map(|p| p.join("X").join("com.selt.browser-engine.code_sign_clone"))
}

#[cfg(any(target_os = "macos", test))]
fn prune_stale_code_sign_clones_in(clone_root: &std::path::Path) -> u64 {
    if !is_real_dir(clone_root) {
        return 0;
    }
    let mut reclaimed = 0u64;
    if let Ok(entries) = std::fs::read_dir(clone_root) {
        for entry in entries.flatten() {
            let fname = entry.file_name();
            let name = fname.to_string_lossy();
            if !name.starts_with("code_sign_clone.") {
                continue;
            }
            let path = entry.path();
            if !is_real_dir(&path) {
                continue;
            }
            let sz = dir_size_bytes(&path);
            if std::fs::remove_dir_all(&path).is_ok() {
                reclaimed = reclaimed.saturating_add(sz);
            }
        }
    }
    let _ = std::fs::remove_dir(clone_root);
    reclaimed
}

/// Removes orphaned macOS Chromium `code_sign_clone.*` directories left behind by
/// crashed or hard-killed `SeltBrowserEngine` runs when no live preview profile owns them.
pub fn prune_stale_code_sign_clones(cache_dir: &std::path::Path) -> u64 {
    #[cfg(not(target_os = "macos"))]
    {
        let _ = cache_dir;
        0
    }
    #[cfg(target_os = "macos")]
    {
        let lock = profile_cache_lock(cache_dir);
        let _guard = lock.lock().ok();
        if is_profile_active_or_stopping(cache_dir) || has_live_singleton_lock(cache_dir) {
            return 0;
        }
        if let Some(home) = std::env::var_os("HOME").filter(|h| !h.is_empty()) {
            let default_cache = PathBuf::from(home)
                .join(".selt")
                .join("app")
                .join("preview-shots")
                .join("cef-profiles");
            if default_cache != cache_dir && has_live_singleton_lock(&default_cache) {
                return 0;
            }
        }
        let Some(raw_tmpdir) = std::env::var_os("TMPDIR").filter(|v| !v.is_empty()) else {
            return 0;
        };
        let Some(clone_root) = code_sign_clone_dir_from_tmpdir(std::path::Path::new(&raw_tmpdir))
        else {
            return 0;
        };
        prune_stale_code_sign_clones_in(&clone_root)
    }
}

/// Removes the shared browser profile (`shared/`), any legacy per-project
/// profiles (`p_*/`), and Chromium bloat directories from `cache_dir`.
///
/// Waits for any in-flight sidecar shutdown on `cache_dir` and returns an error
/// if a browser engine still owns `cache_dir`. Never follows symlinks.
pub fn wipe_preview_browser_data(cache_dir: &std::path::Path) -> Result<u64, String> {
    wait_for_profile_shutdown(Some(cache_dir));
    let lock = profile_cache_lock(cache_dir);
    let _guard = lock.lock().ok();
    if !is_real_dir(cache_dir) {
        return Ok(0);
    }
    if is_profile_active_or_stopping(cache_dir) || has_live_singleton_lock(cache_dir) {
        return Err(
            "Web Preview browser engine is still running or shutting down; try again in a moment"
                .to_string(),
        );
    }
    const CEF_SINGLETON_ENTRIES: &[&str] = &["SingletonLock", "SingletonCookie", "SingletonSocket"];

    let mut reclaimed = 0u64;
    for name in CEF_SINGLETON_ENTRIES {
        let target = cache_dir.join(name);
        if std::fs::symlink_metadata(&target).is_ok() {
            let _ = std::fs::remove_file(&target);
        }
    }
    reclaimed = reclaimed.saturating_add(remove_dir_contents_no_follow(cache_dir)?);

    // Also wipe cached screenshot files without following symlinks.
    if let Some(parent) = cache_dir.parent() {
        reclaimed =
            reclaimed.saturating_add(reap_stale_preview_shots(&parent.join("preview-shots")));
        if cache_dir.file_name().and_then(|n| n.to_str()) == Some("cef-profiles") {
            reclaimed = reclaimed.saturating_add(reap_stale_preview_shots(parent));
        }
    }
    reclaimed = reclaimed.saturating_add(reap_stale_preview_shots(
        &std::env::temp_dir().join("selt-preview"),
    ));
    Ok(reclaimed)
}

fn remove_dir_contents_no_follow(dir: &Path) -> Result<u64, String> {
    let mut reclaimed = 0u64;
    let entries = std::fs::read_dir(dir)
        .map_err(|e| format!("Failed to read preview profile directory: {e}"))?;
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(meta) = std::fs::symlink_metadata(&path) else {
            continue;
        };
        let ft = meta.file_type();
        if ft.is_symlink() {
            // Never follow symlinks when wiping browser data.
            continue;
        }
        if ft.is_dir() {
            reclaimed = reclaimed.saturating_add(remove_dir_contents_no_follow(&path)?);
            let _ = std::fs::remove_dir(&path);
        } else if ft.is_file() && std::fs::remove_file(&path).is_ok() {
            reclaimed = reclaimed.saturating_add(meta.len());
        }
    }
    Ok(reclaimed)
}

struct ScreenshotJob {
    preview_id: String,
    url: String,
    title: String,
    viewport: WebPreviewViewport,
    errors: Vec<String>,
    frame: PreviewFrame,
    logical_w: u32,
    logical_h: u32,
    rect_override: Option<WebPreviewRect>,
    format: ScreenshotFormat,
    full_scale: bool,
    temp_dir: PathBuf,
    cache_key: Option<ScreenshotCacheKey>,
    cached: Option<CachedScreenshot>,
}

fn resolve_agent_screenshot_options(
    format: Option<ScreenshotFormat>,
    full_scale: bool,
) -> (ScreenshotFormat, bool) {
    let resolved = format.unwrap_or(if full_scale {
        ScreenshotFormat::Png
    } else {
        ScreenshotFormat::Jpeg
    });
    (resolved, full_scale)
}

fn execute_screenshot_job(job: ScreenshotJob) -> Result<ScreenshotEncodeOutcome, String> {
    let ext = match job.format {
        ScreenshotFormat::Png => "png",
        ScreenshotFormat::Jpeg => "jpg",
    };
    if let Some(hit) = job.cached {
        ensure_private_dir(&job.temp_dir)?;
        let path = job
            .temp_dir
            .join(format!("preview-{}.{ext}", uuid::Uuid::new_v4()));
        atomic_write_no_sync(&path, &hit.encoded)
            .map_err(|e| format!("Failed to write cached preview screenshot: {e}"))?;
        return Ok(ScreenshotEncodeOutcome {
            output: ScreenshotOutput {
                preview_id: job.preview_id,
                url: job.url,
                title: job.title,
                viewport: job.viewport,
                width: hit.width,
                height: hit.height,
                logical_width: hit.logical_width,
                logical_height: hit.logical_height,
                bytes: hit.encoded.len(),
                format: job.format,
                image_path: path,
                errors: job.errors,
            },
            cache_fill: None,
        });
    }

    let (lw, lh) = (job.logical_w, job.logical_h);
    let is_hidpi = lw > 0 && lh > 0 && (job.frame.width > lw || job.frame.height > lh);
    let (raw_w, raw_h, raw_rgba, target_1x) = if let Some(rect) = job.rect_override {
        if rect.width == 0 || rect.height == 0 {
            return Err("Capture region is empty or outside the viewport".to_string());
        }
        let (scaled, sx, sy) =
            if lw > 0 && lh > 0 && (job.frame.width != lw || job.frame.height != lh) {
                let sx = job.frame.width as f32 / lw as f32;
                let sy = job.frame.height as f32 / lh as f32;
                (
                    WebPreviewRect {
                        x: (rect.x as f32 * sx).round() as i32,
                        y: (rect.y as f32 * sy).round() as i32,
                        width: ((rect.width as f32 * sx).round() as u32).max(1),
                        height: ((rect.height as f32 * sy).round() as u32).max(1),
                    },
                    sx,
                    sy,
                )
            } else {
                (rect, 1.0, 1.0)
            };
        let (cw, ch, cropped) =
            crop_rgba(job.frame.width, job.frame.height, &job.frame.rgba, scaled)?;
        let target_w = ((cw as f32) / sx).round().max(1.0) as u32;
        let target_h = ((ch as f32) / sy).round().max(1.0) as u32;
        (cw, ch, cropped, (target_w, target_h))
    } else {
        (job.frame.width, job.frame.height, job.frame.rgba, (lw, lh))
    };

    let (out_w, out_h, rgba) = if !job.full_scale && is_hidpi {
        downscale_rgba(raw_w, raw_h, &raw_rgba, target_1x.0, target_1x.1)
    } else {
        (raw_w, raw_h, raw_rgba)
    };

    let encoded = match job.format {
        ScreenshotFormat::Png => encode_png(out_w, out_h, &rgba)?,
        ScreenshotFormat::Jpeg => encode_jpeg(out_w, out_h, &rgba, DEFAULT_JPEG_QUALITY)?,
    };

    ensure_private_dir(&job.temp_dir)?;
    let path = job
        .temp_dir
        .join(format!("preview-{}.{ext}", uuid::Uuid::new_v4()));
    atomic_write_no_sync(&path, &encoded)
        .map_err(|e| format!("Failed to write preview screenshot: {e}"))?;

    let bytes = encoded.len();
    let cache_fill = job.cache_key.map(|key| {
        (
            job.preview_id.clone(),
            CachedScreenshot {
                key,
                width: out_w,
                height: out_h,
                logical_width: lw,
                logical_height: lh,
                encoded,
            },
        )
    });

    Ok(ScreenshotEncodeOutcome {
        output: ScreenshotOutput {
            preview_id: job.preview_id,
            url: job.url,
            title: job.title,
            viewport: job.viewport,
            width: out_w,
            height: out_h,
            logical_width: lw,
            logical_height: lh,
            bytes,
            format: job.format,
            image_path: path,
            errors: job.errors,
        },
        cache_fill,
    })
}

fn merge_screenshot_into_batch_data(data: &mut serde_json::Value, out: &ScreenshotOutput) {
    if let Some(obj) = data.as_object_mut() {
        obj.insert("width".into(), serde_json::json!(out.width));
        obj.insert("height".into(), serde_json::json!(out.height));
        obj.insert("logicalWidth".into(), serde_json::json!(out.logical_width));
        obj.insert(
            "logicalHeight".into(),
            serde_json::json!(out.logical_height),
        );
        obj.insert("bytes".into(), serde_json::json!(out.bytes));
        obj.insert(
            "mediaType".into(),
            serde_json::json!(match out.format {
                ScreenshotFormat::Png => "image/png",
                ScreenshotFormat::Jpeg => "image/jpeg",
            }),
        );
        obj.insert("imagePath".into(), serde_json::json!(out.image_path));
    }
}

fn screenshot_response(out: ScreenshotOutput) -> PreviewAgentResponse {
    PreviewAgentResponse::ok(
        out.preview_id,
        serde_json::json!({
            "url": sanitize_preview_url_for_prompt(&out.url),
            "title": out.title,
            "viewport": out.viewport,
            "width": out.width,
            "height": out.height,
            "logicalWidth": out.logical_width,
            "logicalHeight": out.logical_height,
            "bytes": out.bytes,
            "mediaType": match out.format {
                ScreenshotFormat::Png => "image/png",
                ScreenshotFormat::Jpeg => "image/jpeg",
            },
            "imagePath": out.image_path,
            "errors": out.errors,
        }),
    )
}

fn ensure_private_dir(dir: &Path) -> Result<(), String> {
    if !dir.exists() {
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt as _;
            let mut builder = std::fs::DirBuilder::new();
            builder.recursive(true).mode(0o700);
            builder
                .create(dir)
                .map_err(|e| format!("Failed to create preview screenshot dir: {e}"))?;
        }
        #[cfg(not(unix))]
        {
            std::fs::create_dir_all(dir)
                .map_err(|e| format!("Failed to create preview screenshot dir: {e}"))?;
        }
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let _ = std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700));
    }
    Ok(())
}

fn reap_stale_preview_shots(dir: &Path) -> u64 {
    let mut reclaimed = 0u64;
    let Ok(entries) = std::fs::read_dir(dir) else {
        return 0;
    };
    for entry in entries.flatten() {
        let fname = entry.file_name();
        let Some(name) = fname.to_str() else {
            continue;
        };
        let is_shot = name.starts_with("preview-")
            && (name.ends_with(".png") || name.ends_with(".jpg") || name.ends_with(".tmp"));
        if !is_shot {
            continue;
        }
        let path = entry.path();
        let Ok(meta) = std::fs::symlink_metadata(&path) else {
            continue;
        };
        if meta.file_type().is_file()
            && !meta.file_type().is_symlink()
            && std::fs::remove_file(&path).is_ok()
        {
            reclaimed = reclaimed.saturating_add(meta.len());
        }
    }
    reclaimed
}

fn merge_dirty_rects(dst: &mut Vec<[u32; 4]>, incoming: &[[u32; 4]], width: u32, height: u32) {
    let full = [0, 0, width, height];
    if incoming.is_empty()
        || dst.as_slice() == [full]
        || dst.len().saturating_add(incoming.len()) > MAX_ACCUMULATED_DIRTY_RECTS
    {
        dst.clear();
        dst.push(full);
    } else {
        dst.extend_from_slice(incoming);
    }
}

fn read_frame_file_nofollow(path: &Path, expected: usize) -> std::io::Result<Vec<u8>> {
    let mut opts = std::fs::OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        opts.custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC);
    }
    let file = opts.open(path)?;
    let meta = file.metadata()?;
    if !meta.is_file() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "frame path is not a regular file",
        ));
    }
    if meta.len() < expected as u64 {
        return Err(std::io::Error::new(
            std::io::ErrorKind::UnexpectedEof,
            "frame file shorter than expected",
        ));
    }
    let mut buf = Vec::with_capacity(expected);
    file.take(expected as u64).read_to_end(&mut buf)?;
    if buf.len() != expected {
        return Err(std::io::Error::new(
            std::io::ErrorKind::UnexpectedEof,
            "frame file shorter than expected",
        ));
    }
    Ok(buf)
}

fn tab_owned_by(sess: &PreviewSession, terminal_id: Option<&str>) -> bool {
    match terminal_id {
        Some(tid) => sess.state.owner_terminal_id.as_deref() == Some(tid),
        None => sess.state.owner_terminal_id.is_none(),
    }
}

fn foveated_crop_from_batch_data(data: &serde_json::Value) -> Option<WebPreviewRect> {
    data.get("foveatedCrop")
        .and_then(|v| serde_json::from_value::<WebPreviewRect>(v.clone()).ok())
        .filter(|r| !r.is_empty())
}

fn batch_visual_unchanged(data: &serde_json::Value) -> bool {
    data.get("visualUnchanged")
        .and_then(|v| v.as_bool())
        .unwrap_or(false)
}

fn reject_vaulted_secrets_in_batch(steps: &[PreviewBatchStep]) -> Result<(), String> {
    for step in steps {
        match step {
            PreviewBatchStep::Fill { text, .. } | PreviewBatchStep::Type { text, .. }
                if text.contains("{{secret:") =>
            {
                return Err(
                    "Vaulted {{secret:...}} handles are not allowed inside batch steps; use standalone fill or type"
                        .to_string(),
                );
            }
            PreviewBatchStep::IfPresent { then, .. } => {
                reject_vaulted_secrets_in_batch(then)?;
            }
            _ => {}
        }
    }
    Ok(())
}

fn validate_agent_request_security(req: &PreviewAgentRequest) -> Result<(), String> {
    if let PreviewAgentRequest::Batch { steps, .. } = req {
        validate_preview_batch_steps(steps)?;
        reject_vaulted_secrets_in_batch(steps)?;
    }
    Ok(())
}

fn request_preview_id(req: &PreviewAgentRequest) -> Option<&str> {
    match req {
        PreviewAgentRequest::Reload { preview_id, .. }
        | PreviewAgentRequest::Status { preview_id, .. }
        | PreviewAgentRequest::Screenshot { preview_id, .. }
        | PreviewAgentRequest::Viewport { preview_id, .. }
        | PreviewAgentRequest::Snapshot { preview_id, .. }
        | PreviewAgentRequest::Click { preview_id, .. }
        | PreviewAgentRequest::Drag { preview_id, .. }
        | PreviewAgentRequest::Batch { preview_id, .. }
        | PreviewAgentRequest::Fill { preview_id, .. }
        | PreviewAgentRequest::Type { preview_id, .. }
        | PreviewAgentRequest::Press { preview_id, .. }
        | PreviewAgentRequest::Wait { preview_id, .. }
        | PreviewAgentRequest::Get { preview_id, .. }
        | PreviewAgentRequest::Scroll { preview_id, .. }
        | PreviewAgentRequest::Hover { preview_id, .. }
        | PreviewAgentRequest::Back { preview_id }
        | PreviewAgentRequest::Forward { preview_id }
        | PreviewAgentRequest::Logs { preview_id, .. }
        | PreviewAgentRequest::SelectOption { preview_id, .. }
        | PreviewAgentRequest::Handoff { preview_id, .. } => preview_id.as_deref(),
        PreviewAgentRequest::Open { .. } | PreviewAgentRequest::Close { .. } => None,
    }
}

fn into_dom_action(req: PreviewAgentRequest) -> Result<(Option<String>, PreviewDomAction), String> {
    Ok(match req {
        PreviewAgentRequest::Snapshot {
            interactive,
            compact,
            urls,
            selector,
            delta_since_last,
            preview_id,
        } => (
            preview_id,
            PreviewDomAction::Snapshot {
                interactive,
                compact,
                urls,
                selector,
                delta_since_last,
            },
        ),
        PreviewAgentRequest::Click {
            selector,
            x,
            y,
            button,
            clicks,
            preview_id,
        } => {
            let btn = button.unwrap_or(PreviewMouseButton::Left);
            let count = clicks.unwrap_or(1).clamp(1, 3);
            let has_sel = selector
                .as_deref()
                .map(str::trim)
                .is_some_and(|s| !s.is_empty());
            let has_xy = x.is_some() || y.is_some();
            if has_sel && has_xy {
                return Err("click accepts either selector or (x, y), not both".to_string());
            }
            if x.is_some() != y.is_some() {
                return Err("click requires both x and y coordinates".to_string());
            }
            if let Some(sel) = selector.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                (
                    preview_id,
                    PreviewDomAction::Click {
                        selector: sel.to_string(),
                        button: btn,
                        clicks: count,
                    },
                )
            } else if let (Some(cx), Some(cy)) = (x, y) {
                (
                    preview_id,
                    PreviewDomAction::ClickAt {
                        x: cx,
                        y: cy,
                        button: btn,
                        clicks: count,
                    },
                )
            } else {
                return Err("click requires either selector or both x and y".to_string());
            }
        }
        PreviewAgentRequest::Drag {
            from_x,
            from_y,
            to_x,
            to_y,
            steps,
            preview_id,
        } => (
            preview_id,
            PreviewDomAction::Drag {
                from_x,
                from_y,
                to_x,
                to_y,
                steps,
            },
        ),
        PreviewAgentRequest::Fill {
            selector,
            text,
            preview_id,
        } => (preview_id, PreviewDomAction::Fill { selector, text }),
        PreviewAgentRequest::Type {
            selector,
            text,
            preview_id,
        } => (
            preview_id,
            PreviewDomAction::Type {
                selector: Some(selector),
                text,
            },
        ),
        PreviewAgentRequest::Press {
            key,
            selector,
            preview_id,
        } => (preview_id, PreviewDomAction::Press { key, selector }),
        PreviewAgentRequest::Wait {
            ms,
            selector,
            text,
            preview_id,
            timeout_ms,
            state,
            url_contains,
        } => (
            preview_id,
            PreviewDomAction::Wait {
                ms,
                selector,
                text,
                timeout_ms,
                state,
                url_contains,
            },
        ),
        PreviewAgentRequest::SelectOption {
            selector,
            value,
            label,
            preview_id,
        } => (
            preview_id,
            PreviewDomAction::SelectOption {
                selector,
                value,
                label,
            },
        ),
        PreviewAgentRequest::Get {
            property,
            selector,
            preview_id,
        } => (preview_id, PreviewDomAction::Get { property, selector }),
        PreviewAgentRequest::Scroll {
            direction,
            amount,
            selector,
            preview_id,
        } => (
            preview_id,
            PreviewDomAction::Scroll {
                direction,
                amount,
                selector,
            },
        ),
        PreviewAgentRequest::Hover {
            selector,
            x,
            y,
            preview_id,
        } => {
            let has_sel = selector
                .as_deref()
                .map(str::trim)
                .is_some_and(|s| !s.is_empty());
            let has_xy = x.is_some() || y.is_some();
            if has_sel && has_xy {
                return Err("hover accepts either selector or (x, y), not both".to_string());
            }
            if x.is_some() != y.is_some() {
                return Err("hover requires both x and y coordinates".to_string());
            }
            if let Some(sel) = selector.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                (
                    preview_id,
                    PreviewDomAction::Hover {
                        selector: sel.to_string(),
                    },
                )
            } else if let (Some(cx), Some(cy)) = (x, y) {
                (preview_id, PreviewDomAction::HoverAt { x: cx, y: cy })
            } else {
                return Err("hover requires either selector or both x and y".to_string());
            }
        }
        other => unreachable!("non-DOM request passed to into_dom_action: {other:?}"),
    })
}

fn push_bounded(buf: &mut Vec<String>, line: String, cap: usize) {
    if line.is_empty() {
        return;
    }
    buf.push(line);
    if buf.len() > cap {
        let excess = buf.len() - cap;
        buf.drain(0..excess);
    }
}

#[cfg(test)]
mod unit_tests {
    use super::*;

    fn make_session(preview_id: &str, project_id: &str) -> PreviewSession {
        PreviewSession {
            state: WebPreviewState {
                preview_id: preview_id.to_string(),
                project_id: project_id.to_string(),
                url: "http://127.0.0.1:3000/".to_string(),
                title: "Test".to_string(),
                viewport: WebPreviewViewport::Desktop,
                loading: false,
                can_go_back: false,
                can_go_forward: false,
                inspect: false,
                private: false,
                error_count: 0,
                handoff: None,
                owner_terminal_id: None,
                loading_progress: None,
                cursor: PreviewCursor::Default,
                last_load_error: None,
            },
            errors: Vec::new(),
            console_logs: Vec::new(),
            network_logs: Vec::new(),
            picked: None,
            frame: None,
            frame_generation: 0,
            paint_seq: 0,
            error_total_seq: 0,
            awaiting_nav_frame: false,
            nav_seq: 0,
        }
    }

    #[test]
    fn double_buffered_shm_slots_stay_warm_and_clean_both_on_close() {
        let dir = std::env::temp_dir().join(format!(
            "selt-preview-shm-unit-{}-{}",
            std::process::id(),
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir_all(&dir).unwrap();

        let slot0 = dir.join("preview-1.0.rgba");
        let slot1 = dir.join("preview-1.1.rgba");
        let slot2 = dir.join("preview-1.2.rgba");
        let frame_a = vec![0xAAu8; 4 * 4 * 4];
        let frame_b = vec![0xBBu8; 4 * 4 * 4];
        let frame_c = vec![0xCCu8; 4 * 4 * 4];
        std::fs::write(&slot0, &frame_a).unwrap();
        std::fs::write(&slot1, &frame_b).unwrap();
        std::fs::write(&slot2, &frame_c).unwrap();

        let slot0_str = slot0.to_string_lossy().into_owned();
        let slot1_str = slot1.to_string_lossy().into_owned();
        let slot2_str = slot2.to_string_lossy().into_owned();

        let mut mgr = WebPreviewManager::new(Some(dir.clone()));
        // Keep a second session alive so closing preview-1 exercises per-session cleanup
        // rather than the all-sessions-empty clear path.
        mgr.sessions.push(make_session("preview-1", "proj-1"));
        mgr.sessions.push(make_session("preview-2", "proj-1"));

        // Alternate slot 0 and slot 1 frames multiple times; both readers must remain mapped.
        for _ in 0..4 {
            mgr.apply_event(BrowserEngineEvent::FrameFile {
                preview_id: "preview-1".to_string(),
                width: 4,
                height: 4,
                path: slot0_str.clone(),
                dirty_rects: Vec::new(),
                paint_seq: 0,
            });
            assert_eq!(mgr.latest_frame("preview-1").unwrap().rgba[0], 0xAA);

            mgr.apply_event(BrowserEngineEvent::FrameFile {
                preview_id: "preview-1".to_string(),
                width: 4,
                height: 4,
                path: slot1_str.clone(),
                dirty_rects: Vec::new(),
                paint_seq: 0,
            });
            assert_eq!(mgr.latest_frame("preview-1").unwrap().rgba[0], 0xBB);
            assert!(mgr.mapped_readers.contains_key(&slot0_str));
            assert!(mgr.mapped_readers.contains_key(&slot1_str));
            assert_eq!(mgr.mapped_readers.len(), 2);
            assert_eq!(
                mgr.mapped_paths_by_session.get("preview-1").map(Vec::len),
                Some(2)
            );
        }

        // A 3rd distinct slot path evicts only the oldest slot (slot0), capping at 2.
        mgr.apply_event(BrowserEngineEvent::FrameFile {
            preview_id: "preview-1".to_string(),
            width: 4,
            height: 4,
            path: slot2_str.clone(),
            dirty_rects: Vec::new(),
            paint_seq: 0,
        });
        assert!(!mgr.mapped_readers.contains_key(&slot0_str));
        assert!(mgr.mapped_readers.contains_key(&slot1_str));
        assert!(mgr.mapped_readers.contains_key(&slot2_str));
        assert_eq!(mgr.mapped_readers.len(), 2);

        // Closing preview-1 removes both active slot readers while preview-2 stays open.
        mgr.remove_session_at(0, false);
        assert!(mgr.mapped_readers.is_empty());
        assert!(!mgr.mapped_paths_by_session.contains_key("preview-1"));
        assert_eq!(mgr.sessions.len(), 1);

        // SessionClosed for an already-removed session also clears all tracked slot readers.
        let orphan0 = dir.join("preview-orphan.0.rgba");
        let orphan1 = dir.join("preview-orphan.1.rgba");
        std::fs::write(&orphan0, &frame_a).unwrap();
        std::fs::write(&orphan1, &frame_b).unwrap();
        let o0 = orphan0.to_string_lossy().into_owned();
        let o1 = orphan1.to_string_lossy().into_owned();
        mgr.mapped_readers.insert(
            o0.clone(),
            MappedFrameReader::open(&orphan0, frame_a.len()).unwrap(),
        );
        mgr.mapped_readers.insert(
            o1.clone(),
            MappedFrameReader::open(&orphan1, frame_b.len()).unwrap(),
        );
        mgr.mapped_paths_by_session
            .insert("preview-orphan".to_string(), vec![o0.clone(), o1.clone()]);
        mgr.apply_event(BrowserEngineEvent::SessionClosed {
            preview_id: "preview-orphan".to_string(),
        });
        assert!(!mgr.mapped_readers.contains_key(&o0));
        assert!(!mgr.mapped_readers.contains_key(&o1));
        assert!(!mgr.mapped_paths_by_session.contains_key("preview-orphan"));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn prune_legacy_preview_cache_removes_bloat_preserves_cookies_and_respects_lock() {
        let dir = std::env::temp_dir().join(format!(
            "selt-preview-prune-unit-{}-{}",
            std::process::id(),
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir_all(dir.join("frames")).unwrap();
        std::fs::create_dir_all(dir.join("component_crx_cache")).unwrap();
        std::fs::create_dir_all(dir.join("WasmTtsEngine")).unwrap();
        let proj = dir.join("p_deadbeef");
        std::fs::create_dir_all(proj.join("Cache")).unwrap();
        std::fs::create_dir_all(proj.join("Local Storage")).unwrap();
        let shared = dir.join("shared");
        std::fs::create_dir_all(shared.join("Cache")).unwrap();
        std::fs::create_dir_all(shared.join("Local Storage")).unwrap();

        std::fs::write(dir.join("frames/frame-1-0.rgba"), vec![1u8; 4096]).unwrap();
        std::fs::write(dir.join("component_crx_cache/pkg"), vec![2u8; 4096]).unwrap();
        std::fs::write(dir.join("WasmTtsEngine/tts.wasm"), vec![3u8; 4096]).unwrap();
        std::fs::write(proj.join("Cookies"), b"session-cookie").unwrap();
        std::fs::write(proj.join("Local Storage/leveldb"), b"ls-data").unwrap();
        // Keep Cache under 20 MiB -> preserved.
        std::fs::write(proj.join("Cache/small"), vec![4u8; 1024]).unwrap();
        std::fs::write(shared.join("Cookies"), b"shared-cookie").unwrap();
        std::fs::write(shared.join("Local Storage/leveldb"), b"shared-ls").unwrap();
        std::fs::write(
            shared.join("Cache/oversized"),
            vec![5u8; (MAX_PROFILE_HTTP_CACHE_BYTES as usize) + 1024],
        )
        .unwrap();

        // While SingletonLock exists as a regular file, pruning must be a complete no-op.
        std::fs::write(dir.join("SingletonLock"), b"live").unwrap();
        assert_eq!(prune_legacy_preview_cache(&dir), 0);
        assert!(dir.join("frames").exists());
        assert!(dir.join("WasmTtsEngine").exists());
        std::fs::remove_file(dir.join("SingletonLock")).unwrap();

        #[cfg(unix)]
        let external = {
            let ext = std::env::temp_dir().join(format!(
                "selt-preview-prune-ext-{}-{}",
                std::process::id(),
                uuid::Uuid::new_v4()
            ));
            std::fs::create_dir_all(ext.join("Cache")).unwrap();
            std::fs::write(
                ext.join("Cache/huge"),
                vec![7u8; (MAX_PROFILE_HTTP_CACHE_BYTES as usize) + 1024],
            )
            .unwrap();
            std::os::unix::fs::symlink(&ext, dir.join("p_evil")).unwrap();

            if let Some(host) = local_hostname() {
                let live_target = format!("{host}-{}", std::process::id());
                std::os::unix::fs::symlink(&live_target, dir.join("SingletonLock")).unwrap();
                assert_eq!(prune_legacy_preview_cache(&dir), 0);
                std::fs::remove_file(dir.join("SingletonLock")).unwrap();

                let stale_target = format!("{host}-99999999");
                std::os::unix::fs::symlink(&stale_target, dir.join("SingletonLock")).unwrap();
            }
            ext
        };

        let reclaimed = prune_legacy_preview_cache(&dir);
        assert!(
            reclaimed >= 12_288,
            "expected >= 12 KiB reclaimed, got {reclaimed}"
        );
        assert!(!dir.join("frames").exists());
        assert!(!dir.join("component_crx_cache").exists());
        assert!(!dir.join("WasmTtsEngine").exists());
        assert_eq!(
            std::fs::read(proj.join("Cookies")).unwrap(),
            b"session-cookie"
        );
        assert_eq!(
            std::fs::read(proj.join("Local Storage/leveldb")).unwrap(),
            b"ls-data"
        );
        assert!(proj.join("Cache/small").exists());
        assert_eq!(
            std::fs::read(shared.join("Cookies")).unwrap(),
            b"shared-cookie"
        );
        assert_eq!(
            std::fs::read(shared.join("Local Storage/leveldb")).unwrap(),
            b"shared-ls"
        );
        assert!(!shared.join("Cache").exists());
        #[cfg(unix)]
        {
            assert!(external.join("Cache/huge").exists());
            let _ = std::fs::remove_dir_all(&external);
        }

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn code_sign_clone_dir_from_tmpdir_validates_darwin_folders_path() {
        assert_eq!(
            code_sign_clone_dir_from_tmpdir(std::path::Path::new("/var/folders/jv/abc/T/")),
            Some(PathBuf::from(
                "/var/folders/jv/abc/X/com.selt.browser-engine.code_sign_clone"
            ))
        );
        assert_eq!(
            code_sign_clone_dir_from_tmpdir(std::path::Path::new("/private/var/folders/jv/abc/T")),
            Some(PathBuf::from(
                "/private/var/folders/jv/abc/X/com.selt.browser-engine.code_sign_clone"
            ))
        );
        assert_eq!(
            code_sign_clone_dir_from_tmpdir(std::path::Path::new("/tmp")),
            None
        );
        assert_eq!(
            code_sign_clone_dir_from_tmpdir(std::path::Path::new("/var/folders/jv/abc/C")),
            None
        );
        assert_eq!(
            code_sign_clone_dir_from_tmpdir(std::path::Path::new("/Users/foo/T")),
            None
        );
    }

    #[test]
    fn prune_stale_code_sign_clones_in_removes_only_clone_dirs_and_preserves_unrelated() {
        let base = std::env::temp_dir().join(format!(
            "selt-clone-prune-test-{}",
            uuid::Uuid::new_v4().simple()
        ));
        let clone_root = base.join("com.selt.browser-engine.code_sign_clone");
        let c1 = clone_root.join("code_sign_clone.AAA");
        let c2 = clone_root.join("code_sign_clone.BBB");
        let keep = clone_root.join("keep-me");
        std::fs::create_dir_all(&c1).unwrap();
        std::fs::create_dir_all(&c2).unwrap();
        std::fs::create_dir_all(&keep).unwrap();
        std::fs::write(c1.join("a.bin"), vec![1u8; 1024]).unwrap();
        std::fs::write(c2.join("b.bin"), vec![2u8; 2048]).unwrap();
        std::fs::write(keep.join("note.txt"), b"stay").unwrap();

        let reclaimed = prune_stale_code_sign_clones_in(&clone_root);
        assert_eq!(reclaimed, 3072);
        assert!(!c1.exists());
        assert!(!c2.exists());
        assert!(keep.exists());
        assert!(clone_root.exists());

        std::fs::remove_dir_all(&keep).unwrap();
        assert_eq!(prune_stale_code_sign_clones_in(&clone_root), 0);
        assert!(!clone_root.exists());

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn coalesced_resize_eviction_does_not_unlink_live_slot_file() {
        let dir = std::env::temp_dir().join(format!(
            "selt-frames-evict-test-{}-{}",
            std::process::id(),
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let bytes = vec![0x11u8; 4 * 4 * 4];
        let s0 = dir.join("frame-0.rgba");
        let s1 = dir.join("frame-1.rgba");
        let s2 = dir.join("frame-2.rgba");
        std::fs::write(&s0, &bytes).unwrap();
        std::fs::write(&s1, &bytes).unwrap();
        std::fs::write(&s2, &bytes).unwrap();

        let mut mgr = WebPreviewManager::new(Some(dir.clone()));
        mgr.sessions.push(make_session("preview-1", "proj-1"));
        for p in [&s0, &s1, &s2] {
            mgr.apply_event(BrowserEngineEvent::FrameFile {
                preview_id: "preview-1".to_string(),
                width: 4,
                height: 4,
                path: p.to_string_lossy().into_owned(),
                dirty_rects: Vec::new(),
                paint_seq: 0,
            });
        }
        assert!(
            s0.exists(),
            "evicting slot 0 from reader cache must not unlink a live writer-owned slot"
        );
        // Unopenable frame must not evict existing readers.
        mgr.apply_event(BrowserEngineEvent::FrameFile {
            preview_id: "preview-1".to_string(),
            width: 4,
            height: 4,
            path: dir.join("missing.rgba").to_string_lossy().into_owned(),
            dirty_rects: Vec::new(),
            paint_seq: 0,
        });
        assert!(mgr.mapped_readers.contains_key(&*s1.to_string_lossy()));
        assert!(mgr.mapped_readers.contains_key(&*s2.to_string_lossy()));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn wipe_preview_browser_data_removes_shared_and_legacy_profiles_and_respects_lock() {
        let dir = std::env::temp_dir().join(format!(
            "selt-preview-wipe-unit-{}-{}",
            std::process::id(),
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir_all(dir.join("shared")).unwrap();
        std::fs::create_dir_all(dir.join("p_legacy")).unwrap();
        std::fs::create_dir_all(dir.join("Default")).unwrap();
        std::fs::create_dir_all(dir.join("keep_other")).unwrap();
        std::fs::write(dir.join("shared/Cookies"), vec![1u8; 2048]).unwrap();
        std::fs::write(dir.join("p_legacy/Cookies"), vec![2u8; 1024]).unwrap();
        std::fs::write(dir.join("Default/History"), vec![3u8; 512]).unwrap();
        std::fs::write(dir.join("Local State"), vec![4u8; 256]).unwrap();
        std::fs::write(dir.join("TransportSecurity"), vec![5u8; 128]).unwrap();
        std::fs::write(dir.join("keep_other/meta"), b"keep").unwrap();

        std::fs::write(dir.join("SingletonLock"), b"live").unwrap();
        assert!(wipe_preview_browser_data(&dir).is_err());
        assert!(dir.join("shared/Cookies").exists());
        std::fs::remove_file(dir.join("SingletonLock")).unwrap();

        #[cfg(unix)]
        let external = {
            let ext = std::env::temp_dir().join(format!(
                "selt-preview-wipe-ext-{}-{}",
                std::process::id(),
                uuid::Uuid::new_v4()
            ));
            std::fs::create_dir_all(&ext).unwrap();
            std::fs::write(ext.join("secret"), b"do-not-delete").unwrap();
            std::os::unix::fs::symlink(&ext, dir.join("p_symlink")).unwrap();
            ext
        };

        let reclaimed = wipe_preview_browser_data(&dir).unwrap();
        assert!(reclaimed >= 3072, "expected >= 3072 bytes, got {reclaimed}");
        assert!(!dir.join("shared").exists());
        assert!(!dir.join("p_legacy").exists());
        assert!(!dir.join("Default").exists());
        assert!(!dir.join("Local State").exists());
        assert!(!dir.join("TransportSecurity").exists());
        assert!(
            !dir.join("keep_other").exists(),
            "all non-symlink entries in cache_dir must be wiped"
        );

        #[cfg(unix)]
        {
            assert!(external.join("secret").exists());
            let _ = std::fs::remove_dir_all(&external);
        }

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn apply_event_ignores_stale_navigated_events() {
        let mut mgr = WebPreviewManager::new(None);
        let pid = mgr.seed_demo_preview("proj-a", "http://localhost:3000/old", "Old");
        {
            let s = mgr.session_mut(&pid).unwrap();
            s.nav_seq = 5;
            s.state.loading = true;
            s.awaiting_nav_frame = true;
        }
        mgr.apply_event(BrowserEngineEvent::Navigated {
            preview_id: pid.clone(),
            url: "http://localhost:3000/old".to_string(),
            title: "Guest".to_string(),
            loading: false,
            can_go_back: false,
            can_go_forward: false,
            nav_seq: 4,
        });
        let s = mgr.session_by_id(&pid).unwrap();
        assert!(s.state.loading, "stale Navigated must not clear loading");
        assert!(
            s.awaiting_nav_frame,
            "stale Navigated must not clear awaiting_nav_frame"
        );
        assert_eq!(s.state.title, "Old");

        mgr.apply_event(BrowserEngineEvent::Navigated {
            preview_id: pid.clone(),
            url: "http://localhost:3000/new".to_string(),
            title: "Authed".to_string(),
            loading: false,
            can_go_back: true,
            can_go_forward: false,
            nav_seq: 5,
        });
        let s = mgr.session_by_id(&pid).unwrap();
        assert!(!s.state.loading);
        assert_eq!(s.state.title, "Authed");
        assert_eq!(s.state.url, "http://localhost:3000/new");
        assert!(s.state.can_go_back);
    }

    #[test]
    fn popup_opened_frame_bounds_scale_and_screenshot_hardening() {
        let dir = std::env::temp_dir().join(format!(
            "selt-preview-hardening-{}-{}",
            std::process::id(),
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let mut mgr = WebPreviewManager::new(Some(dir.clone()));

        // Parent session in Mobile viewport.
        let mut parent = make_session("preview-parent", "proj-1");
        parent.state.viewport = WebPreviewViewport::Mobile;
        parent.state.private = true;
        mgr.sessions.push(parent);

        // PopupOpened with about:blank -> nav_seq=1, loading=false, awaiting_nav_frame=false, viewport=Desktop.
        mgr.apply_event(BrowserEngineEvent::PopupOpened {
            parent_preview_id: "preview-parent".into(),
            preview_id: "preview-pop-blank".into(),
            url: "about:blank".into(),
        });
        let pop = mgr.session_by_id("preview-pop-blank").unwrap();
        assert_eq!(pop.nav_seq, 1);
        assert!(!pop.state.loading);
        assert!(!pop.awaiting_nav_frame);
        assert_eq!(pop.state.viewport, WebPreviewViewport::Desktop);
        assert!(pop.state.private);

        // PopupOpened with real URL -> loading=true, awaiting_nav_frame=true.
        mgr.apply_event(BrowserEngineEvent::PopupOpened {
            parent_preview_id: "preview-parent".into(),
            preview_id: "preview-pop-live".into(),
            url: "http://127.0.0.1:4000/auth".into(),
        });
        let pop_live = mgr.session_by_id("preview-pop-live").unwrap();
        assert_eq!(pop_live.nav_seq, 1);
        assert!(pop_live.state.loading);
        assert!(pop_live.awaiting_nav_frame);
        assert_eq!(pop_live.state.viewport, WebPreviewViewport::Desktop);

        // Frame bounds: reject > 4096 and mismatched rgba length.
        let small_b64 = STANDARD.encode(vec![0u8; 4]);
        mgr.apply_event(BrowserEngineEvent::Frame {
            preview_id: "preview-parent".into(),
            width: 5000,
            height: 1,
            rgba_b64: small_b64.clone(),
            paint_seq: 0,
        });
        assert!(mgr.latest_frame("preview-parent").is_none());
        mgr.apply_event(BrowserEngineEvent::Frame {
            preview_id: "preview-parent".into(),
            width: 2,
            height: 2,
            rgba_b64: small_b64,
            paint_seq: 0,
        });
        assert!(mgr.latest_frame("preview-parent").is_none());

        // Valid 200x100 frame at 2x scale.
        let rgba = vec![255u8; 200 * 100 * 4];
        mgr.apply_event(BrowserEngineEvent::ViewportApplied {
            preview_id: "preview-parent".into(),
            width: 100,
            height: 50,
            scale_millis: 2000,
        });
        assert_eq!(mgr.applied_scale_millis.get("preview-parent"), Some(&2000));
        mgr.apply_event(BrowserEngineEvent::Frame {
            preview_id: "preview-parent".into(),
            width: 200,
            height: 100,
            rgba_b64: STANDARD.encode(&rgba),
            paint_seq: 0,
        });
        let f = mgr.latest_frame("preview-parent").unwrap();
        assert_eq!((f.logical_width, f.logical_height), (100, 50));

        // Mismatched ViewportApplied must NOT overwrite existing frame logical size.
        mgr.apply_event(BrowserEngineEvent::ViewportApplied {
            preview_id: "preview-parent".into(),
            width: 500,
            height: 300,
            scale_millis: 2000,
        });
        let f = mgr.latest_frame("preview-parent").unwrap();
        assert_eq!((f.logical_width, f.logical_height), (100, 50));

        // 0x0 crop rect rejected before scaling.
        assert!(
            mgr.screenshot_with_scale(
                "preview-parent",
                Some(WebPreviewRect {
                    x: 10,
                    y: 10,
                    width: 0,
                    height: 0,
                }),
                ScreenshotFormat::Png,
                false,
                None,
            )
            .is_err()
        );

        // Clipped crop rect computes target_1x from clipped (cw, ch) / (sx, sy).
        let out = mgr
            .screenshot_with_scale(
                "preview-parent",
                Some(WebPreviewRect {
                    x: 80,
                    y: 30,
                    width: 100,  // clips to 20 logical px
                    height: 100, // clips to 20 logical px
                }),
                ScreenshotFormat::Png,
                false,
                Some("http://127.0.0.1:3000"),
            )
            .unwrap();
        assert_eq!((out.width, out.height), (20, 20));
        let _ = std::fs::remove_file(&out.image_path);

        // Origin mismatch rejected in screenshot_with_scale.
        assert!(
            mgr.screenshot_with_scale(
                "preview-parent",
                None,
                ScreenshotFormat::Png,
                false,
                Some("http://127.0.0.1:9999"),
            )
            .is_err()
        );

        // set_private / clear_session without sidecar process must NOT set loading = true.
        mgr.clear_session("preview-parent").unwrap();
        assert!(!mgr.session_by_id("preview-parent").unwrap().state.loading);
        mgr.set_private("preview-parent", false).unwrap();
        assert!(!mgr.session_by_id("preview-parent").unwrap().state.loading);
        mgr.session_mut("preview-parent").unwrap().state.url = "http://127.0.0.1:3000/".into();
        mgr.set_private("preview-parent", true).unwrap();
        assert!(!mgr.session_by_id("preview-parent").unwrap().state.loading);

        // is_allowed_frame_file_path narrows temp_dir() to direct selt-frames-* + self.temp_dir.
        let outside_tmp =
            std::env::temp_dir().join(format!("selt-not-frames-{}.rgba", uuid::Uuid::new_v4()));
        std::fs::write(&outside_tmp, [0u8; 4]).unwrap();
        assert!(!mgr.is_allowed_frame_file_path(&outside_tmp));
        let _ = std::fs::remove_file(&outside_tmp);

        let frames_dir = std::env::temp_dir().join(format!("selt-frames-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(frames_dir.join("nested")).unwrap();
        let direct = frames_dir.join("a.rgba");
        let nested = frames_dir.join("nested/b.rgba");
        std::fs::write(&direct, [0u8; 4]).unwrap();
        std::fs::write(&nested, [0u8; 4]).unwrap();
        assert!(mgr.is_allowed_frame_file_path(&direct));
        assert!(!mgr.is_allowed_frame_file_path(&nested));
        assert!(read_frame_file_nofollow(&frames_dir, 4).is_err());
        assert!(read_frame_file_nofollow(&direct, 16).is_err());
        let _ = std::fs::remove_dir_all(&frames_dir);

        // Conditional Wait defaults to 23s in derive_dom_timeout.
        assert_eq!(
            derive_dom_timeout(&PreviewDomAction::Wait {
                ms: None,
                selector: Some("#ready".into()),
                text: None,
                timeout_ms: None,
                state: None,
                url_contains: None,
            }),
            Duration::from_secs(23)
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn crash_circuit_breaker_blocks_auto_respawn_and_exposes_status_until_restart() {
        let dir = std::env::temp_dir().join(format!("selt-mgr-cb-{}", uuid::Uuid::new_v4()));
        let mut mgr = WebPreviewManager::new(Some(dir.clone()));
        let pid = mgr.seed_demo_preview("proj-cb", "http://127.0.0.1:3000/", "Demo");
        assert!(!mgr.sidecar_crashed());

        mgr.mark_sidecar_crashed("cef::initialize returned 0");
        assert!(mgr.sidecar_crashed());
        assert!(!mgr.is_crash_loop_blocked());

        let status = mgr.handle_agent_status(Some(&pid), false, Some("proj-cb"), None);
        assert!(status.ok);
        let data = status.data.expect("status data");
        assert_eq!(data["sidecarCrashed"], true);
        assert_eq!(data["sidecarCrashMessage"], "cef::initialize returned 0");

        mgr.mark_sidecar_crashed("cef::initialize returned 0");
        assert!(mgr.is_crash_loop_blocked());
        let err = mgr.ensure_sidecar_if_crashed().unwrap_err();
        assert!(
            err.contains("stopped after repeated crashes"),
            "unexpected error: {err}"
        );

        // Manual restart clears the circuit breaker state.
        mgr.recent_crashes.clear();
        mgr.auto_restart_blocked = false;
        assert!(!mgr.is_crash_loop_blocked());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn hidden_tab_wakes_muted_during_pending_agent_rpc_and_rehides_on_completion() {
        let dir = std::env::temp_dir().join(format!("selt-mgr-wake-{}", uuid::Uuid::new_v4()));
        let mut mgr = WebPreviewManager::new(Some(dir.clone()));
        let pid = mgr.seed_demo_preview("proj-wake", "http://127.0.0.1:3000/", "Demo");
        assert!(!mgr.has_active_agent_rpc_for(&pid));
        assert!(!mgr.is_tab_render_visible(&pid));

        // Synchronous guard toggles awake flag cleanly and restores afterward.
        let saw_awake = mgr.with_sync_agent_awake(&pid, |m| m.has_active_agent_rpc_for(&pid));
        assert!(saw_awake);
        assert!(!mgr.has_active_agent_rpc_for(&pid));

        // Pending DOM/ScreenshotWaitSettled RPC keeps the tab awake; ScreenshotEncoding does not.
        let rpc_id = mgr.enqueue_pending_rpc(
            pid.clone(),
            None,
            DEFAULT_SIDECAR_WAIT,
            PendingRpcKind::WaitDom {
                request_id: "req-1".into(),
            },
        );
        assert!(mgr.has_active_agent_rpc_for(&pid));
        mgr.cancel_agent_rpc(rpc_id);
        assert!(!mgr.has_active_agent_rpc_for(&pid));

        let (tx, rx) = mpsc::channel();
        drop(tx);
        let enc_id = mgr.enqueue_pending_rpc(
            pid.clone(),
            None,
            DEFAULT_SIDECAR_WAIT,
            PendingRpcKind::ScreenshotEncoding { rx },
        );
        assert!(!mgr.has_active_agent_rpc_for(&pid));
        mgr.cancel_agent_rpc(enc_id);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn check_session_expected_origin_allows_localhost_subdomain_only() {
        let dir = std::env::temp_dir().join(format!("selt-mgr-origin-{}", uuid::Uuid::new_v4()));
        let mut mgr = WebPreviewManager::new(Some(dir.clone()));
        let mut sess = make_session("p1", "proj");
        sess.state.url = "http://tenant.docklyx.localhost:3000/".to_string();
        mgr.sessions.push(sess);
        assert!(
            mgr.check_session_expected_origin("p1", Some("http://docklyx.localhost:3000"))
                .is_ok()
        );

        {
            let sess = mgr
                .sessions
                .iter_mut()
                .find(|s| s.state.preview_id == "p1")
                .unwrap();
            sess.state.url = "http://evil.localhost:3000/".to_string();
        }
        let err = mgr
            .check_session_expected_origin("p1", Some("http://localhost:3000"))
            .unwrap_err();
        assert!(err.starts_with("Preview origin mismatch: "), "{err}");

        {
            let sess = mgr
                .sessions
                .iter_mut()
                .find(|s| s.state.preview_id == "p1")
                .unwrap();
            sess.state.url = "https://sub.example.com/".to_string();
        }
        let err = mgr
            .check_session_expected_origin("p1", Some("https://example.com"))
            .unwrap_err();
        assert!(err.starts_with("Preview origin mismatch: "), "{err}");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
