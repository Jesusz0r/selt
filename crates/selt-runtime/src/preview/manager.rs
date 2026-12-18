//! Canonical Web Preview session manager, bounded log buffers, and agent RPC dispatch.

use std::collections::{HashMap, HashSet, VecDeque};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use selt_shared::preview_shm::{
    MappedFrameReader, SHM_URI_PREFIX, cleanup_frame_slot, copy_rgba_rects,
};
use selt_shared::project_keys::GENERAL_WORKSPACE_KEY;
use selt_shared::web_preview::{
    BrowserEngineCommand, BrowserEngineEvent, HandoffDecision, MAX_OPEN_PREVIEWS,
    MAX_PREVIEW_CONSOLE_LOGS, MAX_PREVIEW_ERRORS, MAX_PREVIEW_NETWORK_LOGS, PickKind,
    PreviewAgentRequest, PreviewAgentResponse, PreviewDomAction, PreviewErrorSource,
    PreviewLogKind, ScreenshotFormat, WebPreviewHandoff, WebPreviewPickedElement, WebPreviewRect,
    WebPreviewState, WebPreviewViewport, format_preview_error_line, format_preview_errors_draft,
    format_preview_selection_draft, normalize_preview_url, sanitize_preview_text,
    sanitize_preview_url_for_prompt,
};

use crate::preview::codec::{crop_rgba, encode_jpeg, encode_png};
use crate::preview::sidecar::{
    BrowserEngineProcess, SidecarRecv, is_profile_active_or_stopping, profile_cache_lock,
};
use crate::terminal::WakeCallback;

const MAX_TEMP_IMAGES: usize = 64;
const MAX_PENDING_DOM_ENTRIES: usize = 64;
const DEFAULT_SIDECAR_WAIT: Duration = Duration::from_secs(12);
static NEXT_PREVIEW_SEQ: AtomicU64 = AtomicU64::new(1);
static NEXT_REQ_SEQ: AtomicU64 = AtomicU64::new(1);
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

#[derive(Clone, Debug)]
pub struct PreviewFrame {
    pub width: u32,
    pub height: u32,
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
    awaiting_nav_frame: bool,
}

#[derive(Clone, Debug)]
pub struct ScreenshotOutput {
    pub preview_id: String,
    pub url: String,
    pub title: String,
    pub viewport: WebPreviewViewport,
    pub width: u32,
    pub height: u32,
    pub bytes: usize,
    pub format: ScreenshotFormat,
    pub image_path: PathBuf,
    pub errors: Vec<String>,
}

pub struct WebPreviewManager {
    sessions: Vec<PreviewSession>,
    active: Option<usize>,
    active_project_key: String,
    project_scope_pinned: bool,
    last_active_by_project: HashMap<String, String>,
    persistent_projects: HashSet<String>,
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
        Self {
            sessions: Vec::new(),
            active: None,
            active_project_key: GENERAL_WORKSPACE_KEY.to_string(),
            project_scope_pinned: false,
            last_active_by_project: HashMap::new(),
            persistent_projects: HashSet::new(),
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
        if is_desktop {
            self.desktop_logical_sizes.insert(id.clone(), (w, h));
        }
        if let Some((prev_id, pw, ph, pscale)) = &self.last_desktop_resize
            && prev_id == &id
            && *pscale == scale_millis
            && (!is_desktop || (pw.abs_diff(w) < 4 && ph.abs_diff(h) < 4))
        {
            return;
        }
        self.last_desktop_resize = Some((id.clone(), w, h, scale_millis));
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
        }
    }

    pub fn set_persistent_projects(&mut self, projects: impl IntoIterator<Item = String>) {
        self.persistent_projects = projects.into_iter().collect();
    }

    pub fn set_project_persistent(&mut self, project_id: &str, persistent: bool) {
        if persistent {
            self.persistent_projects.insert(project_id.to_string());
        } else {
            self.persistent_projects.remove(project_id);
        }
    }

    pub fn open_preview(&mut self, project_id: &str, raw_url: &str) -> Result<String, String> {
        if self.sessions.len() >= MAX_OPEN_PREVIEWS {
            return Err(format!(
                "Maximum of {MAX_OPEN_PREVIEWS} open previews reached"
            ));
        }
        let validated = normalize_preview_url(raw_url)?;
        let id_num = NEXT_PREVIEW_SEQ.fetch_add(1, Ordering::Relaxed);
        let preview_id = format!("preview-{id_num}");
        self.ensure_sidecar()?;

        let viewport = WebPreviewViewport::Desktop;
        let persistent = self.persistent_projects.contains(project_id);
        self.send_cmd(&BrowserEngineCommand::CreateSession {
            preview_id: preview_id.clone(),
            project_id: project_id.to_string(),
            viewport,
            persistent,
        })?;
        if self.canvas_span[0] >= 100.0 && self.canvas_span[1] >= 100.0 {
            let w = (self.canvas_span[0].round() as u32).clamp(320, 3840);
            let h = (self.canvas_span[1].round() as u32).clamp(240, 2160);
            let scale_millis = (self.canvas_scale.clamp(1.0, 4.0) * 1000.0).round() as u32;
            self.desktop_logical_sizes
                .insert(preview_id.clone(), (w, h));
            self.last_desktop_resize = Some((preview_id.clone(), w, h, scale_millis));
            let _ = self.send_cmd(&BrowserEngineCommand::Resize {
                preview_id: preview_id.clone(),
                width: w,
                height: h,
                scale_millis: Some(scale_millis),
            });
        }
        if let Err(err) = self.send_cmd(&BrowserEngineCommand::Navigate {
            preview_id: preview_id.clone(),
            url: validated.url.clone(),
        }) {
            let _ = self.send_cmd(&BrowserEngineCommand::CloseSession { preview_id });
            return Err(err);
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
                persistent,
                error_count: 0,
                handoff: None,
            },
            errors: Vec::new(),
            console_logs: Vec::new(),
            network_logs: Vec::new(),
            picked: None,
            frame: None,
            frame_generation: 0,
            awaiting_nav_frame: true,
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
        if let Some(session) = self.session_mut(preview_id) {
            session.state.loading = true;
            session.awaiting_nav_frame = true;
            session.picked = None;
        }
        self.send_cmd(&BrowserEngineCommand::Navigate {
            preview_id: preview_id.to_string(),
            url: validated.url,
        })
    }

    pub fn reload(&mut self, preview_id: &str) -> Result<(), String> {
        self.ensure_session_exists(preview_id)?;
        if let Some(session) = self.session_mut(preview_id) {
            session.state.loading = true;
            session.awaiting_nav_frame = true;
        }
        self.send_cmd(&BrowserEngineCommand::Reload {
            preview_id: preview_id.to_string(),
        })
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
        if let Some(session) = self.session_mut(preview_id) {
            session.state.loading = true;
            session.awaiting_nav_frame = true;
        }
        self.send_cmd(&BrowserEngineCommand::Back {
            preview_id: preview_id.to_string(),
        })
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
        if let Some(session) = self.session_mut(preview_id) {
            session.state.loading = true;
            session.awaiting_nav_frame = true;
        }
        self.send_cmd(&BrowserEngineCommand::Forward {
            preview_id: preview_id.to_string(),
        })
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
        self.ensure_session_exists(preview_id)?;
        self.clear_logs(preview_id, PreviewLogKind::All);
        if let Some(session) = self.session_mut(preview_id) {
            session.picked = None;
        }
        if self.process.is_some() {
            self.send_cmd(&BrowserEngineCommand::ClearSession {
                preview_id: preview_id.to_string(),
            })?;
        }
        Ok(())
    }

    pub fn set_persistent(&mut self, preview_id: &str, persistent: bool) -> Result<(), String> {
        let session = self
            .session_mut(preview_id)
            .ok_or_else(|| format!("Preview not found: {preview_id}"))?;
        session.state.persistent = persistent;
        if self.process.is_some() {
            self.send_cmd(&BrowserEngineCommand::SetPersistent {
                preview_id: preview_id.to_string(),
                persistent,
            })?;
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

    fn remove_session_at(&mut self, idx: usize, notify_sidecar: bool) {
        if idx >= self.sessions.len() {
            return;
        }
        let removed = self.sessions.remove(idx);
        let removed_id = removed.state.preview_id;
        let removed_project = removed.state.project_id;
        self.desktop_logical_sizes.remove(&removed_id);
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
        let (url, title, viewport, errors, frame) = {
            let session = self
                .session_by_id(preview_id)
                .ok_or_else(|| format!("Preview not found: {preview_id}"))?;
            let frame = session
                .frame
                .clone()
                .ok_or_else(|| "Preview frame is not ready yet".to_string())?;
            (
                session.state.url.clone(),
                session.state.title.clone(),
                session.state.viewport,
                session.errors.clone(),
                frame,
            )
        };

        let (out_w, out_h, rgba) = if let Some(rect) = rect_override {
            let (lw, lh) = self.logical_viewport_size(preview_id);
            let scaled = if lw > 0 && lh > 0 && (frame.width != lw || frame.height != lh) {
                let sx = frame.width as f32 / lw as f32;
                let sy = frame.height as f32 / lh as f32;
                WebPreviewRect {
                    x: (rect.x as f32 * sx).round() as i32,
                    y: (rect.y as f32 * sy).round() as i32,
                    width: ((rect.width as f32 * sx).round() as u32).max(1),
                    height: ((rect.height as f32 * sy).round() as u32).max(1),
                }
            } else {
                rect
            };
            crop_rgba(frame.width, frame.height, &frame.rgba, scaled)?
        } else {
            (frame.width, frame.height, frame.rgba)
        };

        let encoded = match format {
            ScreenshotFormat::Png => encode_png(out_w, out_h, &rgba)?,
            ScreenshotFormat::Jpeg => encode_jpeg(out_w, out_h, &rgba, 88)?,
        };

        std::fs::create_dir_all(&self.temp_dir)
            .map_err(|e| format!("Failed to create preview screenshot dir: {e}"))?;
        let ext = match format {
            ScreenshotFormat::Png => "png",
            ScreenshotFormat::Jpeg => "jpg",
        };
        let path = self
            .temp_dir
            .join(format!("preview-{}.{ext}", uuid::Uuid::new_v4()));
        std::fs::write(&path, &encoded)
            .map_err(|e| format!("Failed to write preview screenshot: {e}"))?;

        self.temp_images.push_back(path.clone());
        while self.temp_images.len() > MAX_TEMP_IMAGES {
            if let Some(old) = self.temp_images.pop_front() {
                let _ = std::fs::remove_file(old);
            }
        }

        Ok(ScreenshotOutput {
            preview_id: preview_id.to_string(),
            url,
            title,
            viewport,
            width: out_w,
            height: out_h,
            bytes: encoded.len(),
            format,
            image_path: path,
            errors,
        })
    }

    pub fn poll(&mut self) -> bool {
        self.poll_detailed().any_changed()
    }

    pub fn poll_detailed(&mut self) -> PreviewPollOutcome {
        let (events, disconnected) = match self.process.as_mut() {
            Some(proc) => proc.drain_events(),
            None => return PreviewPollOutcome::default(),
        };
        if disconnected {
            self.reset_dead_sidecar();
        }
        if events.is_empty() {
            return PreviewPollOutcome::default();
        }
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
        let mut outcome = PreviewPollOutcome::default();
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
        outcome
    }

    pub fn run_dom_action(
        &mut self,
        preview_id: &str,
        action: PreviewDomAction,
    ) -> Result<serde_json::Value, String> {
        self.ensure_session_exists(preview_id)?;
        let req_id = format!("req-{}", NEXT_REQ_SEQ.fetch_add(1, Ordering::Relaxed));
        self.send_cmd(&BrowserEngineCommand::DomAction {
            request_id: req_id.clone(),
            preview_id: preview_id.to_string(),
            action,
        })?;

        let deadline = Instant::now() + DEFAULT_SIDECAR_WAIT;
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
        if let Some(exp_raw) = expected_origin.map(str::trim).filter(|s| !s.is_empty())
            && !matches!(
                req,
                PreviewAgentRequest::Open { .. } | PreviewAgentRequest::Close { .. }
            )
        {
            let pid = match &req {
                PreviewAgentRequest::Reload { preview_id, .. }
                | PreviewAgentRequest::Status { preview_id, .. }
                | PreviewAgentRequest::Screenshot { preview_id, .. }
                | PreviewAgentRequest::Viewport { preview_id, .. }
                | PreviewAgentRequest::Snapshot { preview_id, .. }
                | PreviewAgentRequest::Click { preview_id, .. }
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
                | PreviewAgentRequest::Handoff { preview_id, .. } => preview_id.as_deref(),
                PreviewAgentRequest::Open { .. } | PreviewAgentRequest::Close { .. } => None,
            };
            if let Ok(resolved) = self.resolve_id_for_project(pid, project_scope)
                && let Some(session) = self.session_by_id(&resolved)
            {
                let cur =
                    selt_shared::permissions::normalize_preview_origin_rule(&session.state.url);
                let exp = selt_shared::permissions::normalize_preview_origin_rule(exp_raw);
                if cur.is_none() || cur != exp {
                    return PreviewAgentResponse::err(format!(
                        "Preview origin mismatch: expected {}, got {}",
                        exp.as_deref().unwrap_or(exp_raw),
                        cur.as_deref().unwrap_or(&session.state.url)
                    ));
                }
            }
        }
        match req {
            PreviewAgentRequest::Open {
                url,
                preview_id,
                project_id,
                clear_errors,
                new_tab,
            } => {
                let explicit_project = project_id.as_deref().or(project_scope);
                let target_project = explicit_project.unwrap_or("default");
                if new_tab && preview_id.is_some() {
                    return PreviewAgentResponse::err("preview_id and new_tab cannot both be set");
                }
                let target_id = if let Some(id) = preview_id {
                    let Some(session) = self.session_by_id(&id) else {
                        return PreviewAgentResponse::err(format!("Preview not found: {id}"));
                    };
                    if explicit_project.is_some_and(|p| session.state.project_id != p) {
                        return PreviewAgentResponse::err(format!(
                            "Preview {id} belongs to another project"
                        ));
                    }
                    if session.state.handoff.is_some() {
                        return PreviewAgentResponse::err(format!(
                            "Preview {id} has an active user handoff; wait for it to finish or pass new_tab: true"
                        ));
                    }
                    let session_project = session.state.project_id.clone();
                    if let Err(err) = self.navigate(&id, &url) {
                        return PreviewAgentResponse::err(err);
                    }
                    self.focus_session_for_project(&id, &session_project);
                    id
                } else if !new_tab
                    && let Some(reuse_id) = self.find_reusable_tab_for_project(target_project)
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
                    if let Err(err) = self.navigate(&reuse_id, &url) {
                        return PreviewAgentResponse::err(err);
                    }
                    self.focus_session_for_project(&reuse_id, target_project);
                    reuse_id
                } else {
                    match self.open_preview(target_project, &url) {
                        Ok(id) => id,
                        Err(err) => return PreviewAgentResponse::err(err),
                    }
                };
                if clear_errors {
                    self.clear_errors(&target_id);
                }
                self.wait_until_settled(&target_id, DEFAULT_SIDECAR_WAIT);
                self.status_response(&target_id)
            }
            PreviewAgentRequest::Reload {
                preview_id,
                clear_errors,
            } => {
                let id = match self.resolve_id_for_project(preview_id.as_deref(), project_scope) {
                    Ok(id) => id,
                    Err(err) => return PreviewAgentResponse::err(err),
                };
                if clear_errors {
                    self.clear_errors(&id);
                }
                if let Err(err) = self.reload(&id) {
                    return PreviewAgentResponse::err(err);
                }
                self.wait_until_settled(&id, DEFAULT_SIDECAR_WAIT);
                self.status_response(&id)
            }
            PreviewAgentRequest::Status {
                preview_id,
                clear_errors,
            } => {
                let id = match self.resolve_id_for_project(preview_id.as_deref(), project_scope) {
                    Ok(id) => id,
                    Err(err) => return PreviewAgentResponse::err(err),
                };
                self.poll();
                let resp = self.status_response(&id);
                if clear_errors {
                    self.clear_errors(&id);
                }
                resp
            }
            PreviewAgentRequest::Viewport {
                viewport,
                preview_id,
            } => {
                let id = match self.resolve_id_for_project(preview_id.as_deref(), project_scope) {
                    Ok(id) => id,
                    Err(err) => return PreviewAgentResponse::err(err),
                };
                if let Err(err) = self.set_viewport(&id, viewport) {
                    return PreviewAgentResponse::err(err);
                }
                let (w, h) = viewport.dimensions();
                self.wait_for_frame_size(&id, w, h, DEFAULT_SIDECAR_WAIT);
                self.status_response(&id)
            }
            PreviewAgentRequest::Close { preview_id, all } => {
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
                        .filter(|&idx| self.sessions[idx].state.handoff.is_none())
                        .collect();
                    let mut closed_ids = Vec::with_capacity(closable_indices.len());
                    for idx in closable_indices.into_iter().rev() {
                        closed_ids.push(self.sessions[idx].state.preview_id.clone());
                        self.close_preview(idx);
                    }
                    closed_ids.reverse();
                    let open_tabs = self.open_tabs_json_for_project(&target_project);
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
                        match self.resolve_id_for_project(Some(explicit), project_scope) {
                            Ok(id) => id,
                            Err(err) => return PreviewAgentResponse::err(err),
                        }
                    }
                    _ => {
                        let target_project = project_scope.unwrap_or(&self.active_project_key);
                        if let Some(reusable) = self.find_reusable_tab_for_project(target_project) {
                            reusable
                        } else if !self.session_indices_for_project(target_project).is_empty() {
                            return PreviewAgentResponse::err(
                                "Only preview tab(s) with active user handoff remain; pass preview_id explicitly to cancel/close one",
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
                let open_tabs = self.open_tabs_json_for_project(&closed_project);
                PreviewAgentResponse::ok(
                    id.clone(),
                    serde_json::json!({
                        "closed": true,
                        "closedIds": [id],
                        "openTabs": open_tabs,
                    }),
                )
            }
            PreviewAgentRequest::Screenshot {
                selector,
                rect,
                format,
                preview_id,
            } => {
                let id = match self.resolve_id_for_project(preview_id.as_deref(), project_scope) {
                    Ok(id) => id,
                    Err(err) => return PreviewAgentResponse::err(err),
                };
                self.wait_until_settled(&id, DEFAULT_SIDECAR_WAIT);
                let crop_rect = if let Some(sel) = selector {
                    match self.run_dom_action(&id, PreviewDomAction::Rect { selector: sel }) {
                        Ok(data) => {
                            serde_json::from_value::<WebPreviewRect>(data["rect"].clone()).ok()
                        }
                        Err(err) => return PreviewAgentResponse::err(err),
                    }
                } else {
                    rect
                };
                match self.screenshot(&id, crop_rect, format.unwrap_or(ScreenshotFormat::Png)) {
                    Ok(out) => PreviewAgentResponse::ok(
                        id,
                        serde_json::json!({
                            "url": out.url,
                            "title": out.title,
                            "viewport": out.viewport,
                            "width": out.width,
                            "height": out.height,
                            "bytes": out.bytes,
                            "mediaType": match out.format {
                                ScreenshotFormat::Png => "image/png",
                                ScreenshotFormat::Jpeg => "image/jpeg",
                            },
                            "imagePath": out.image_path,
                            "errors": out.errors,
                        }),
                    ),
                    Err(err) => PreviewAgentResponse::err(err),
                }
            }
            PreviewAgentRequest::Snapshot {
                interactive,
                compact,
                urls,
                selector,
                preview_id,
            } => self.agent_dom_action(
                preview_id.as_deref(),
                project_scope,
                PreviewDomAction::Snapshot {
                    interactive,
                    compact,
                    urls,
                    selector,
                },
            ),
            PreviewAgentRequest::Click {
                selector,
                preview_id,
            } => self.agent_dom_action(
                preview_id.as_deref(),
                project_scope,
                PreviewDomAction::Click { selector },
            ),
            PreviewAgentRequest::Fill {
                selector,
                text,
                preview_id,
            } => self.agent_dom_action(
                preview_id.as_deref(),
                project_scope,
                PreviewDomAction::Fill { selector, text },
            ),
            PreviewAgentRequest::Type {
                selector,
                text,
                preview_id,
            } => self.agent_dom_action(
                preview_id.as_deref(),
                project_scope,
                PreviewDomAction::Type { selector, text },
            ),
            PreviewAgentRequest::Press {
                key,
                selector,
                preview_id,
            } => self.agent_dom_action(
                preview_id.as_deref(),
                project_scope,
                PreviewDomAction::Press { key, selector },
            ),
            PreviewAgentRequest::Wait {
                ms,
                selector,
                text,
                preview_id,
            } => self.agent_dom_action(
                preview_id.as_deref(),
                project_scope,
                PreviewDomAction::Wait { ms, selector, text },
            ),
            PreviewAgentRequest::Get {
                property,
                selector,
                preview_id,
            } => self.agent_dom_action(
                preview_id.as_deref(),
                project_scope,
                PreviewDomAction::Get { property, selector },
            ),
            PreviewAgentRequest::Scroll {
                direction,
                amount,
                selector,
                preview_id,
            } => self.agent_dom_action(
                preview_id.as_deref(),
                project_scope,
                PreviewDomAction::Scroll {
                    direction,
                    amount,
                    selector,
                },
            ),
            PreviewAgentRequest::Hover {
                selector,
                preview_id,
            } => self.agent_dom_action(
                preview_id.as_deref(),
                project_scope,
                PreviewDomAction::Hover { selector },
            ),
            PreviewAgentRequest::Back { preview_id } => {
                let id = match self.resolve_id_for_project(preview_id.as_deref(), project_scope) {
                    Ok(id) => id,
                    Err(err) => return PreviewAgentResponse::err(err),
                };
                if let Err(err) = self.back(&id) {
                    return PreviewAgentResponse::err(err);
                }
                self.wait_until_settled(&id, DEFAULT_SIDECAR_WAIT);
                self.status_response(&id)
            }
            PreviewAgentRequest::Forward { preview_id } => {
                let id = match self.resolve_id_for_project(preview_id.as_deref(), project_scope) {
                    Ok(id) => id,
                    Err(err) => return PreviewAgentResponse::err(err),
                };
                if let Err(err) = self.forward(&id) {
                    return PreviewAgentResponse::err(err);
                }
                self.wait_until_settled(&id, DEFAULT_SIDECAR_WAIT);
                self.status_response(&id)
            }
            PreviewAgentRequest::Logs {
                kind,
                clear,
                preview_id,
            } => {
                let id = match self.resolve_id_for_project(preview_id.as_deref(), project_scope) {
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
                            "url": s.state.url,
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
            PreviewAgentRequest::Handoff { reason, preview_id } => {
                let id = match self.resolve_id_for_project(preview_id.as_deref(), project_scope) {
                    Ok(id) => id,
                    Err(err) => return PreviewAgentResponse::err(err),
                };
                match self.request_handoff(&id, &reason) {
                    Ok(()) => self.status_response(&id),
                    Err(err) => PreviewAgentResponse::err(err),
                }
            }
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
                persistent: false,
                error_count: 1,
                handoff: Some(WebPreviewHandoff {
                    id: 1,
                    reason: "Complete SSO login in the preview and press Continue".to_string(),
                }),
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
                rgba,
                generation: 1,
                dirty_rects: Vec::new(),
            }),
            frame_generation: 1,
            awaiting_nav_frame: false,
        };
        self.sessions.retain(|s| s.state.preview_id != preview_id);
        self.sessions.push(session);
        self.active_project_key = project_id.to_string();
        self.active = Some(self.sessions.len() - 1);
        self.last_active_by_project
            .insert(project_id.to_string(), preview_id.clone());
        preview_id
    }

    fn ensure_sidecar(&mut self) -> Result<(), String> {
        if !self.is_sidecar_running() {
            self.reset_dead_sidecar();
            let proc =
                BrowserEngineProcess::spawn(self.waker.clone(), Some(self.cache_dir.as_path()))?;
            self.process = Some(proc);
        }
        Ok(())
    }

    fn send_cmd(&mut self, cmd: &BrowserEngineCommand) -> Result<(), String> {
        let Some(proc) = self.process.as_mut() else {
            return Err("Browser engine is not running".to_string());
        };
        let res = proc.send(cmd);
        if res.is_err() && !proc.is_alive() {
            self.reset_dead_sidecar();
        }
        res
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
            self.reset_dead_sidecar();
            return false;
        }
        true
    }

    fn wait_until_settled(&mut self, preview_id: &str, timeout: Duration) {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            let connected = self.pump_once(Duration::from_millis(20));
            if let Some(s) = self.session_by_id(preview_id)
                && !s.state.loading
                && !s.awaiting_nav_frame
                && s.frame.is_some()
            {
                return;
            }
            if !connected {
                return;
            }
        }
    }

    fn wait_for_frame_size(&mut self, preview_id: &str, w: u32, h: u32, timeout: Duration) {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            let connected = self.pump_once(Duration::from_millis(20));
            if let Some(s) = self.session_by_id(preview_id)
                && s.frame
                    .as_ref()
                    .is_some_and(|f| f.width == w && f.height == h)
            {
                return;
            }
            if !connected {
                return;
            }
        }
    }

    fn agent_dom_action(
        &mut self,
        preview_id: Option<&str>,
        project_scope: Option<&str>,
        action: PreviewDomAction,
    ) -> PreviewAgentResponse {
        let id = match self.resolve_id_for_project(preview_id, project_scope) {
            Ok(id) => id,
            Err(err) => return PreviewAgentResponse::err(err),
        };
        match self.run_dom_action(&id, action) {
            Ok(data) => PreviewAgentResponse::ok(id, data),
            Err(err) => PreviewAgentResponse::err(err),
        }
    }

    pub fn open_tabs_json_for_project(&self, project_id: &str) -> Vec<serde_json::Value> {
        let active_for_proj = self
            .last_active_by_project
            .get(project_id)
            .map(String::as_str);
        self.sessions
            .iter()
            .filter(|sess| sess.state.project_id == project_id)
            .map(|sess| {
                serde_json::json!({
                    "previewId": sess.state.preview_id,
                    "url": sanitize_preview_url_for_prompt(&sess.state.url),
                    "title": sanitize_preview_text(&sess.state.title, 160),
                    "active": active_for_proj == Some(sess.state.preview_id.as_str()),
                    "handoff": sess.state.handoff.is_some(),
                })
            })
            .collect()
    }

    fn status_response(&self, preview_id: &str) -> PreviewAgentResponse {
        let Some(s) = self.session_by_id(preview_id) else {
            return PreviewAgentResponse::err("Preview not found");
        };
        let (w, h) = s
            .frame
            .as_ref()
            .map_or_else(|| s.state.viewport.dimensions(), |f| (f.width, f.height));
        let open_tabs = self.open_tabs_json_for_project(&s.state.project_id);
        PreviewAgentResponse::ok(
            preview_id,
            serde_json::json!({
                "previewId": s.state.preview_id,
                "projectId": s.state.project_id,
                "url": sanitize_preview_url_for_prompt(&s.state.url),
                "title": sanitize_preview_text(&s.state.title, 200),
                "loading": s.state.loading,
                "canGoBack": s.state.can_go_back,
                "canGoForward": s.state.can_go_forward,
                "viewport": s.state.viewport,
                "bounds": { "width": w, "height": h },
                "errors": s.errors,
                "openTabs": open_tabs,
            }),
        )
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
            } => {
                if let Some(s) = self.session_mut(&preview_id) {
                    s.state.url = url;
                    s.state.title = title;
                    s.state.loading = loading;
                    s.state.can_go_back = can_go_back;
                    s.state.can_go_forward = can_go_forward;
                }
            }
            BrowserEngineEvent::Frame {
                preview_id,
                width,
                height,
                rgba_b64,
            } => {
                if let Ok(rgba) = STANDARD.decode(rgba_b64)
                    && let Some(s) = self.session_mut(&preview_id)
                {
                    let next_gen = s.frame_generation + 1;
                    s.frame_generation = next_gen;
                    if !s.state.loading {
                        s.awaiting_nav_frame = false;
                    }
                    s.frame = Some(PreviewFrame {
                        width,
                        height,
                        rgba,
                        generation: next_gen,
                        dirty_rects: Vec::new(),
                    });
                }
            }
            BrowserEngineEvent::FrameFile {
                preview_id,
                width,
                height,
                path,
                dirty_rects,
            } => {
                let expected = (width as usize)
                    .saturating_mul(height as usize)
                    .saturating_mul(4);
                if expected == 0 {
                    return;
                }
                if self.session_by_id(&preview_id).is_none() {
                    return;
                }
                if !self.mapped_readers.contains_key(&path)
                    && let Ok(reader) =
                        MappedFrameReader::open(std::path::Path::new(&path), expected)
                {
                    self.mapped_readers.insert(path.clone(), reader);
                }
                let mapped_ok = self
                    .mapped_readers
                    .get_mut(&path)
                    .and_then(|r| r.slice(expected).ok());
                if let Some(mapped) = mapped_ok {
                    if let Some(s) = self
                        .sessions
                        .iter_mut()
                        .find(|s| s.state.preview_id == preview_id)
                    {
                        let next_gen = s.frame_generation + 1;
                        s.frame_generation = next_gen;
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
                            existing.generation = next_gen;
                            existing.dirty_rects = dirty_rects;
                        } else {
                            s.frame = Some(PreviewFrame {
                                width,
                                height,
                                rgba: mapped.to_vec(),
                                generation: next_gen,
                                dirty_rects: Vec::new(),
                            });
                        }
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
                        && let Ok(rgba) = std::fs::read(&path)
                        && rgba.len() >= expected
                        && let Some(s) = self.session_mut(&preview_id)
                    {
                        let next_gen = s.frame_generation + 1;
                        s.frame_generation = next_gen;
                        if !s.state.loading {
                            s.awaiting_nav_frame = false;
                        }
                        s.frame = Some(PreviewFrame {
                            width,
                            height,
                            rgba: rgba[..expected].to_vec(),
                            generation: next_gen,
                            dirty_rects: Vec::new(),
                        });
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
                    s.state.error_count = s.errors.len();
                    s.state.loading = false;
                    s.awaiting_nav_frame = false;
                }
            }
        }
    }

    fn find_reusable_tab_for_project(&self, project_id: &str) -> Option<String> {
        if let Some(remembered) = self.last_active_by_project.get(project_id)
            && self
                .session_by_id(remembered)
                .is_some_and(|s| s.state.project_id == project_id && s.state.handoff.is_none())
        {
            return Some(remembered.clone());
        }
        self.session_indices_for_project(project_id)
            .into_iter()
            .rev()
            .find_map(|idx| {
                let s = &self.sessions[idx];
                s.state
                    .handoff
                    .is_none()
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

    fn resolve_id_for_project(
        &self,
        preview_id: Option<&str>,
        project_scope: Option<&str>,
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
        if let Some(proj) = project_scope {
            if let Some(remembered) = self.last_active_by_project.get(proj)
                && self
                    .session_by_id(remembered)
                    .is_some_and(|s| s.state.project_id == proj)
            {
                return Ok(remembered.clone());
            }
            if let Some(&last_idx) = self.session_indices_for_project(proj).last() {
                return Ok(self.sessions[last_idx].state.preview_id.clone());
            }
            return Err("No active Web Preview session for this project".to_string());
        }
        self.active_session()
            .map(|s| s.state.preview_id.clone())
            .ok_or_else(|| "No active Web Preview session".to_string())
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
/// `cache_dir` while strictly preserving per-project cookies and storage.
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
            if !fname.to_string_lossy().starts_with("p_") {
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
                persistent: false,
                error_count: 0,
                handoff: None,
            },
            errors: Vec::new(),
            console_logs: Vec::new(),
            network_logs: Vec::new(),
            picked: None,
            frame: None,
            frame_generation: 0,
            awaiting_nav_frame: false,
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
            });
            assert_eq!(mgr.latest_frame("preview-1").unwrap().rgba[0], 0xAA);

            mgr.apply_event(BrowserEngineEvent::FrameFile {
                preview_id: "preview-1".to_string(),
                width: 4,
                height: 4,
                path: slot1_str.clone(),
                dirty_rects: Vec::new(),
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

        std::fs::write(dir.join("frames/frame-1-0.rgba"), vec![1u8; 4096]).unwrap();
        std::fs::write(dir.join("component_crx_cache/pkg"), vec![2u8; 4096]).unwrap();
        std::fs::write(dir.join("WasmTtsEngine/tts.wasm"), vec![3u8; 4096]).unwrap();
        std::fs::write(proj.join("Cookies"), b"session-cookie").unwrap();
        std::fs::write(proj.join("Local Storage/leveldb"), b"ls-data").unwrap();
        // Keep Cache under 20 MiB -> preserved.
        std::fs::write(proj.join("Cache/small"), vec![4u8; 1024]).unwrap();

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
        #[cfg(unix)]
        {
            assert!(external.join("Cache/huge").exists());
            let _ = std::fs::remove_dir_all(&external);
        }

        let _ = std::fs::remove_dir_all(&dir);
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
        });
        assert!(mgr.mapped_readers.contains_key(&*s1.to_string_lossy()));
        assert!(mgr.mapped_readers.contains_key(&*s2.to_string_lossy()));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
