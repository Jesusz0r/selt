//! Shared browser state, shared/private `RequestContext` cache, and stdout event emitter.

#![cfg(feature = "cef")]

use std::collections::{HashMap, VecDeque};
use std::io::{self, BufWriter, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc::{self, Sender};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use cef::{
    Browser, ImplBrowser, ImplFrame, ImplListValue, ImplProcessMessage, ProcessId, Registration,
    RequestContext, RequestContextSettings,
};
use selt_computer::{
    CausalSettleMachine, ComputerBatchAbortReason, ComputerObserveMode, IntentQuery,
    LocatorFingerprint, ScreenRect, SemanticNode, TileGrid, UiMemory,
};
use selt_shared::frame_shm::{MappedFrameWriter, copy_rgba_rects};
use selt_shared::web_preview::{
    BrowserEngineEvent, PreviewBatchStep, PreviewCursor, PreviewErrorSource, PreviewMouseButton,
    WebPreviewViewport, format_preview_error_line, normalize_preview_url,
};

pub(crate) const FRAME_MIN_INTERVAL: Duration = Duration::from_millis(12);
pub(crate) const CLICK_SETTLE_GRACE: Duration = Duration::from_millis(80);
pub(crate) const NATIVE_ACTION_SETTLE_GRACE: Duration = Duration::from_millis(40);
pub(crate) const CLICK_SETTLE_MAX: Duration = Duration::from_secs(5);
pub(crate) const DOM_ACTION_TIMEOUT: Duration = Duration::from_secs(15);
pub(crate) const DRAG_STEP_INTERVAL: Duration = Duration::from_millis(16);
pub(crate) const BATCH_INNER_PREFIX: &str = "__batch_inner__:";
pub(crate) const MAX_FRAMEBUFFER_DIM: u32 = 4096;
pub(crate) const MAX_TRACKED_DIRTY_RECTS: usize = 16;
const MAX_IN_FLIGHT_PER_SESSION: usize = 256;
const PARTIAL_PAINT_AREA_PCT: u64 = 50;
const PARTIAL_EVENT_AREA_PCT: u64 = 40;

#[derive(Default)]
struct SessionNetState {
    in_flight: Vec<(String, Instant)>,
    request_seq: u64,
}

/// Lock-isolated tracker for in-flight HTTP/XHR/subresource requests per preview session.
/// Kept in its own `Arc<Mutex<...>>` so `TID_IO` resource callbacks never contend on `SharedState`.
#[derive(Default)]
pub(crate) struct InFlightNetTracker {
    sessions: HashMap<String, SessionNetState>,
}

impl InFlightNetTracker {
    pub(crate) fn record_start(&mut self, preview_id: &str, url: &str, now: Instant) {
        let entry = self.sessions.entry(preview_id.to_string()).or_default();
        entry.request_seq = entry.request_seq.saturating_add(1);
        if entry.in_flight.len() >= MAX_IN_FLIGHT_PER_SESSION {
            entry.in_flight.remove(0);
        }
        entry.in_flight.push((url.to_string(), now));
    }

    pub(crate) fn record_finish(&mut self, preview_id: &str, url: &str) {
        if let Some(entry) = self.sessions.get_mut(preview_id)
            && let Some(pos) = entry.in_flight.iter().position(|(u, _)| u == url)
        {
            entry.in_flight.remove(pos);
        }
    }

    /// Prunes entries older than `max_age` and returns how many in-flight requests
    /// were initiated at or after `since`.
    pub(crate) fn in_flight_since(
        &mut self,
        preview_id: &str,
        since: Instant,
        now: Instant,
        max_age: Duration,
    ) -> usize {
        let Some(entry) = self.sessions.get_mut(preview_id) else {
            return 0;
        };
        entry
            .in_flight
            .retain(|(_, started)| now.saturating_duration_since(*started) < max_age);
        entry
            .in_flight
            .iter()
            .filter(|(_, started)| *started >= since)
            .count()
    }

    pub(crate) fn session_seq(&self, preview_id: &str) -> u64 {
        self.sessions
            .get(preview_id)
            .map(|e| e.request_seq)
            .unwrap_or(0)
    }

    pub(crate) fn clear_session(&mut self, preview_id: &str) {
        self.sessions.remove(preview_id);
    }
}

pub(crate) static SHUTTING_DOWN: AtomicBool = AtomicBool::new(false);

/// Creates `path` with owner-only `0o700` permissions on Unix so directories that
/// host CEF Unix sockets (`SingletonSocket`), persistent profiles, or SHM frames
/// have no world-accessible creation window, and tightens existing directories.
pub(crate) fn ensure_private_dir(path: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::{DirBuilderExt as _, PermissionsExt as _};
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(path)?;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700))?;
        Ok(())
    }
    #[cfg(not(unix))]
    {
        std::fs::create_dir_all(path)
    }
}

/// Exclusively creates a fresh `0o700` directory under `std::env::temp_dir()`,
/// retrying on collisions to prevent symlink/pre-creation races in shared `/tmp`.
pub(crate) fn create_private_temp_dir(prefix: &str, seq: &AtomicU64) -> io::Result<PathBuf> {
    let base = std::env::temp_dir();
    let pid = std::process::id();
    for _ in 0..64 {
        let id = seq.fetch_add(1, Ordering::Relaxed);
        let candidate = base.join(format!("{prefix}-{pid}-{id}"));
        let mut builder = std::fs::DirBuilder::new();
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt as _;
            builder.mode(0o700);
        }
        match builder.create(&candidate) {
            Ok(()) => return Ok(candidate),
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(err) => return Err(err),
        }
    }
    Err(io::Error::new(
        io::ErrorKind::AlreadyExists,
        "Could not allocate unique private cache directory",
    ))
}

pub(crate) struct EventEmitter {
    tx: Option<Sender<Option<BrowserEngineEvent>>>,
    handle: Option<JoinHandle<()>>,
}

impl EventEmitter {
    pub(crate) fn new() -> io::Result<(Self, Sender<Option<BrowserEngineEvent>>)> {
        let (tx, rx) = mpsc::channel::<Option<BrowserEngineEvent>>();
        let handle = thread::Builder::new()
            .name("selt-cef-stdout".to_string())
            .spawn(move || {
                let stdout = io::stdout();
                let mut out = BufWriter::new(stdout.lock());
                while let Ok(Some(ev)) = rx.recv() {
                    if serde_json::to_writer(&mut out, &ev).is_err() {
                        break;
                    }
                    if out.write_all(b"\n").is_err() || out.flush().is_err() {
                        break;
                    }
                }
            })
            .map_err(io::Error::other)?;
        let clone_tx = tx.clone();
        Ok((
            Self {
                tx: Some(tx),
                handle: Some(handle),
            },
            clone_tx,
        ))
    }
}

impl Drop for EventEmitter {
    fn drop(&mut self) {
        if let Some(tx) = self.tx.take() {
            let _ = tx.send(None);
        }
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

#[derive(Clone, Copy)]
pub(crate) struct PendingClick {
    pub(crate) saw_loading: bool,
    pub(crate) settled_deadline: Instant,
    pub(crate) max_deadline: Instant,
}

pub(crate) enum PendingNativeAction {
    Click {
        button: PreviewMouseButton,
        clicks: u32,
    },
    Hover,
    Press {
        key: String,
    },
    Type {
        text: String,
    },
}

pub(crate) struct PendingDrag {
    pub(crate) request_id: String,
    pub(crate) preview_id: String,
    pub(crate) expected_origin: Option<String>,
    pub(crate) from_x: i32,
    pub(crate) from_y: i32,
    pub(crate) to_x: i32,
    pub(crate) to_y: i32,
    pub(crate) total_steps: u8,
    pub(crate) current_step: u8,
    pub(crate) next_tick: Instant,
}

#[derive(Clone)]
pub(crate) struct ActiveBatchStep {
    pub(crate) step_index: usize,
    pub(crate) step_action: &'static str,
    pub(crate) step_started_at: Instant,
    pub(crate) pre_url: String,
    pub(crate) pre_url_seq: u64,
    pub(crate) pre_signal_paint_seq: u64,
    pub(crate) pre_net_seq: u64,
    pub(crate) pre_dialog_seq: u64,
    pub(crate) pre_popup_seq: u64,
    pub(crate) is_mutating: bool,
    pub(crate) skip_settle: bool,
    pub(crate) expects_nav: bool,
    pub(crate) is_wait_step: bool,
    /// When this step was dispatched speculatively from `UiMemory`, stores `(scope, query, original_step)`
    /// so a stale selector self-heals transparently via semantic probe without failing the batch.
    pub(crate) memory_fallback: Option<(String, IntentQuery, PreviewBatchStep)>,
    /// Verified `(scope, query, css_selector, fingerprint)` to commit into `UiMemory` once settled.
    pub(crate) resolved_memory: Option<(String, IntentQuery, String, LocatorFingerprint)>,
}

pub(crate) enum BatchPhase {
    WaitingInitialLoad {
        deadline: Instant,
    },
    ReadyNextStep,
    ResolvingStep {
        inner_req_id: String,
        step_index: usize,
        step: PreviewBatchStep,
        deadline: Instant,
        scroll_remaining: u8,
    },
    WaitingStepDom {
        inner_req_id: String,
        active: ActiveBatchStep,
    },
    SettlingStep {
        active: ActiveBatchStep,
        step_data: serde_json::Value,
        settle: CausalSettleMachine,
        settle_origin_ms: Instant,
    },
    ObservingDom {
        inner_req_id: String,
        deadline: Instant,
    },
}

pub(crate) struct PendingBatch {
    pub(crate) request_id: String,
    pub(crate) preview_id: String,
    pub(crate) expected_origin: Option<String>,
    pub(crate) steps: Vec<PreviewBatchStep>,
    pub(crate) reactive_queue: VecDeque<(usize, PreviewBatchStep)>,
    pub(crate) scroll_until_resume: Option<(usize, PreviewBatchStep, u8)>,
    pub(crate) cached_probe_nodes: Option<(u64, String, Vec<SemanticNode>)>,
    pub(crate) skip_memory_for_step: Option<usize>,
    pub(crate) stop_on_navigation: bool,
    pub(crate) stop_on_dialog: bool,
    pub(crate) stop_on_popup: bool,
    pub(crate) abort_on_no_effect: bool,
    pub(crate) observe: ComputerObserveMode,
    pub(crate) started_at: Instant,
    pub(crate) deadline: Instant,
    pub(crate) next_index: usize,
    pub(crate) phase: BatchPhase,
    pub(crate) step_results: Vec<serde_json::Value>,
    pub(crate) aborted_reason: Option<ComputerBatchAbortReason>,
    pub(crate) abort_detail: Option<serde_json::Value>,
    pub(crate) failed_step: Option<usize>,
    pub(crate) error_message: Option<String>,
    pub(crate) observe_error: Option<String>,
}

pub(crate) struct PendingDomEntry {
    pub(crate) preview_id: String,
    pub(crate) action_kind: &'static str,
    pub(crate) ok: bool,
    pub(crate) data: Option<serde_json::Value>,
    pub(crate) error: Option<String>,
    pub(crate) deferred_click: Option<PendingClick>,
    pub(crate) native_action: Option<PendingNativeAction>,
    pub(crate) deadline: Instant,
}

pub(crate) struct PendingClearSession {
    pub(crate) preview_id: String,
    pub(crate) done: Arc<AtomicBool>,
    pub(crate) _registration: Option<Registration>,
    pub(crate) deadline: Instant,
}

pub(crate) struct PendingWait {
    pub(crate) request_id: String,
    pub(crate) preview_id: String,
    pub(crate) js: Option<String>,
    pub(crate) deadline: Instant,
    pub(crate) next_probe: Instant,
    pub(crate) probe_id: Option<String>,
    pub(crate) probe_sent_at: Option<Instant>,
    pub(crate) last_error: Option<String>,
}

pub(crate) struct PendingHistoryFallback {
    pub(crate) script: &'static str,
    pub(crate) initial_url: String,
    pub(crate) deadline: Instant,
}

pub(crate) struct CefSessionState {
    #[allow(dead_code)]
    pub(crate) project_id: String,
    pub(crate) browser_gen: u64,
    pub(crate) nav_seq: u64,
    pub(crate) private: bool,
    pub(crate) inspect: bool,
    pub(crate) viewport: WebPreviewViewport,
    pub(crate) custom_size: Option<(u32, u32)>,
    pub(crate) host_scale_factor: f32,
    pub(crate) device_scale_factor: f32,
    pub(crate) pending_url: Option<String>,
    pub(crate) requested_url: Option<String>,
    pub(crate) pending_reload: bool,
    pub(crate) pending_history_fallback: Option<PendingHistoryFallback>,
    pub(crate) pending_history_settle: Option<Instant>,
    pub(crate) browser_history_nav_until: Option<Instant>,
    pub(crate) opener_is_external: bool,
    pub(crate) url: String,
    pub(crate) title: String,
    pub(crate) loading: bool,
    pub(crate) painted_for_nav: bool,
    pub(crate) can_go_back: bool,
    pub(crate) can_go_forward: bool,
    pub(crate) main_is_localhost: Arc<AtomicBool>,
    pub(crate) cursor: PreviewCursor,
    pub(crate) last_progress_pct: Option<u8>,
    pub(crate) pending_viewport_applied: bool,
    pub(crate) browser: Option<Browser>,
    pub(crate) context: Option<RequestContext>,
    pub(crate) latest_rgba: Vec<u8>,
    pub(crate) frame_w: u32,
    pub(crate) frame_h: u32,
    pub(crate) popup_visible: bool,
    pub(crate) popup_rect: [i32; 4],
    pub(crate) popup_rgba: Vec<u8>,
    pub(crate) popup_w: u32,
    pub(crate) popup_h: u32,
    pub(crate) last_composited_popup_rect: Option<[u32; 4]>,
    pub(crate) composite_rgba: Vec<u8>,
    pub(crate) frame_dirty: bool,
    pub(crate) full_frame_dirty: bool,
    pub(crate) created_at: Instant,
    pub(crate) tile_grid: TileGrid,
    pub(crate) paint_seq: u64,
    pub(crate) url_change_seq: u64,
    pub(crate) dialog_seq: u64,
    pub(crate) last_dialog: Option<(String, String)>,
    pub(crate) popup_opened_seq: u64,
    pub(crate) last_popup: Option<(String, String)>,
    pub(crate) pending_dirty_rects: Vec<[u32; 4]>,
    pub(crate) frame_slot: usize,
    pub(crate) mapped_slots: [Option<MappedFrameWriter>; 2],
    pub(crate) mapped_slot_dims: [(u32, u32); 2],
    pub(crate) slot_full_dirty: [bool; 2],
    pub(crate) slot_dirty_rects: [Vec<[u32; 4]>; 2],
    pub(crate) hover_js_url: Option<String>,
    pub(crate) last_frame_sent: Instant,
    pub(crate) closed: bool,
}

fn push_dirty_rects(target: &mut Vec<[u32; 4]>, full_dirty: &mut bool, rects: &[[u32; 4]]) {
    if *full_dirty {
        return;
    }
    for &rect in rects {
        if !target.contains(&rect) {
            if target.len() >= MAX_TRACKED_DIRTY_RECTS {
                *full_dirty = true;
                target.clear();
                return;
            }
            target.push(rect);
        }
    }
}

fn union_rects(a: Option<[u32; 4]>, b: Option<[u32; 4]>) -> Option<[u32; 4]> {
    match (a, b) {
        (None, None) => None,
        (Some(r), None) | (None, Some(r)) => Some(r),
        (Some([ax, ay, aw, ah]), Some([bx, by, bw, bh])) => {
            let x0 = ax.min(bx);
            let y0 = ay.min(by);
            let x1 = ax.saturating_add(aw).max(bx.saturating_add(bw));
            let y1 = ay.saturating_add(ah).max(by.saturating_add(bh));
            (x1 > x0 && y1 > y0).then_some([x0, y0, x1 - x0, y1 - y0])
        }
    }
}

fn overlay_popup_rgba(
    dst: &mut [u8],
    frame_w: u32,
    popup_rgba: &[u8],
    popup_w: u32,
    dst_x0: i32,
    dst_y0: i32,
    [rx, ry, rw, rh]: [u32; 4],
) {
    if rw == 0 || rh == 0 || popup_w == 0 || frame_w == 0 {
        return;
    }
    let x_start = rx as i32;
    let y_start = ry as i32;
    let x_end = rx.saturating_add(rw) as i32;
    let y_end = ry.saturating_add(rh) as i32;
    let copy_cols = (x_end - x_start).max(0) as usize;
    let src_x_off = (x_start - dst_x0).max(0) as usize;
    let src_stride = (popup_w as usize) * 4;
    let dst_stride = (frame_w as usize) * 4;
    let span = copy_cols * 4;
    for y in y_start..y_end {
        let sy = (y - dst_y0) as usize;
        let src_off = sy * src_stride + src_x_off * 4;
        let dst_off = (y as usize) * dst_stride + (x_start as usize) * 4;
        if src_off + span <= popup_rgba.len() && dst_off + span <= dst.len() {
            dst[dst_off..dst_off + span].copy_from_slice(&popup_rgba[src_off..src_off + span]);
        }
    }
}

pub(crate) fn clamp_scale_for_dims(w: u32, h: u32, scale: f32) -> f32 {
    let s = scale.clamp(1.0, 4.0);
    let max_dim = w.max(h).max(1) as f32;
    // Subtract 1px headroom before dividing (clamped >= 1.0) so float rounding never
    // produces a 4097px framebuffer that `on_paint` would drop.
    let limit = ((MAX_FRAMEBUFFER_DIM.saturating_sub(1)) as f32 / max_dim).max(1.0);
    s.min(limit)
}

impl CefSessionState {
    pub(crate) fn new(project_id: String, viewport: WebPreviewViewport, private: bool) -> Self {
        Self {
            project_id,
            browser_gen: 1,
            nav_seq: 0,
            private,
            inspect: false,
            viewport,
            custom_size: None,
            host_scale_factor: 1.0,
            device_scale_factor: 1.0,
            pending_url: None,
            requested_url: None,
            pending_reload: false,
            pending_history_fallback: None,
            pending_history_settle: None,
            browser_history_nav_until: None,
            opener_is_external: false,
            url: "about:blank".to_string(),
            title: String::new(),
            loading: false,
            painted_for_nav: false,
            can_go_back: false,
            can_go_forward: false,
            main_is_localhost: Arc::new(AtomicBool::new(false)),
            cursor: PreviewCursor::Default,
            last_progress_pct: None,
            pending_viewport_applied: false,
            browser: None,
            context: None,
            latest_rgba: Vec::new(),
            frame_w: 0,
            frame_h: 0,
            popup_visible: false,
            popup_rect: [0; 4],
            popup_rgba: Vec::new(),
            popup_w: 0,
            popup_h: 0,
            last_composited_popup_rect: None,
            composite_rgba: Vec::new(),
            frame_dirty: false,
            full_frame_dirty: true,
            created_at: Instant::now(),
            tile_grid: TileGrid::new(),
            paint_seq: 0,
            url_change_seq: 0,
            dialog_seq: 0,
            last_dialog: None,
            popup_opened_seq: 0,
            last_popup: None,
            pending_dirty_rects: Vec::new(),
            frame_slot: 0,
            mapped_slots: [None, None],
            mapped_slot_dims: [(0, 0), (0, 0)],
            slot_full_dirty: [true, true],
            slot_dirty_rects: [Vec::new(), Vec::new()],
            hover_js_url: None,
            last_frame_sent: Instant::now() - FRAME_MIN_INTERVAL,
            closed: false,
        }
    }

    pub(crate) fn recompute_device_scale(&mut self) -> bool {
        let (ew, eh) = self.effective_dimensions();
        let next = clamp_scale_for_dims(ew, eh, self.host_scale_factor);
        let changed = (self.device_scale_factor - next).abs() > 0.01;
        self.device_scale_factor = next;
        changed
    }

    pub(crate) fn effective_dimensions(&self) -> (u32, u32) {
        if self.viewport == WebPreviewViewport::Desktop
            && let Some(sz) = self.custom_size
        {
            return sz;
        }
        self.viewport.dimensions()
    }

    /// Updates the single persistent backing RGBA buffer in-place from CEF's BGRA
    /// paint buffer (converting only dirty rects when eligible) and records per-slot
    /// dirty state so the inactive SHM slot can be brought up to date without tearing.
    /// Returns `true` when the paint dimensions matched the existing backing buffer.
    pub(crate) fn record_bgra_paint(
        &mut self,
        bgra: &[u8],
        w: u32,
        h: u32,
        clamped_rects: &[[u32; 4]],
    ) -> bool {
        let len = (w as usize).saturating_mul(h as usize).saturating_mul(4);
        let same_size = self.frame_w == w && self.frame_h == h && self.latest_rgba.len() == len;
        let total_area = (w as u64).saturating_mul(h as u64);
        let dirty_area: u64 = clamped_rects
            .iter()
            .map(|&[_, _, rw, rh]| (rw as u64).saturating_mul(rh as u64))
            .sum();
        let do_partial = same_size
            && !clamped_rects.is_empty()
            && total_area > 0
            && dirty_area.saturating_mul(100) < total_area.saturating_mul(PARTIAL_PAINT_AREA_PCT);

        if do_partial {
            crate::cef_dom::bgra_to_rgba_rects(bgra, w, h, clamped_rects, &mut self.latest_rgba);
            push_dirty_rects(
                &mut self.pending_dirty_rects,
                &mut self.full_frame_dirty,
                clamped_rects,
            );
            for slot in 0..2 {
                push_dirty_rects(
                    &mut self.slot_dirty_rects[slot],
                    &mut self.slot_full_dirty[slot],
                    clamped_rects,
                );
            }
        } else {
            crate::cef_dom::bgra_to_rgba_into(bgra, &mut self.latest_rgba);
            self.frame_w = w;
            self.frame_h = h;
            self.full_frame_dirty = true;
            self.pending_dirty_rects.clear();
            for slot in 0..2 {
                self.slot_full_dirty[slot] = true;
                self.slot_dirty_rects[slot].clear();
            }
        }
        self.frame_dirty = true;
        self.painted_for_nav = true;
        self.paint_seq = self.paint_seq.saturating_add(1);
        let now_ms = self.created_at.elapsed().as_millis() as u64;
        self.tile_grid.update_rgba(
            w,
            h,
            &self.latest_rgba,
            if do_partial { clamped_rects } else { &[] },
            now_ms,
        );
        same_size
    }

    /// Converts the accumulated non-noise changed tile bounding box from framebuffer pixels
    /// into unified post-zoom logical viewport DIPs (1:1 with `effective_dimensions()`).
    pub(crate) fn signal_changed_bbox_logical(&self) -> Option<ScreenRect> {
        let raw = self.tile_grid.accumulated_signal_bbox()?;
        let (lw, lh) = self.effective_dimensions();
        if lw == 0 || lh == 0 || self.frame_w == 0 || self.frame_h == 0 {
            return None;
        }
        let sx = (self.frame_w as f64 / lw as f64).max(1.0);
        let sy = (self.frame_h as f64 / lh as f64).max(1.0);
        let x0 = ((f64::from(raw.x) / sx).floor() as i32).clamp(0, lw as i32);
        let y0 = ((f64::from(raw.y) / sy).floor() as i32).clamp(0, lh as i32);
        let x1 = ((f64::from(raw.right()) / sx).ceil() as i32).clamp(x0, lw as i32);
        let y1 = ((f64::from(raw.bottom()) / sy).ceil() as i32).clamp(y0, lh as i32);
        let rect = ScreenRect::new(x0, y0, (x1 - x0) as u32, (y1 - y0) as u32);
        (!rect.is_empty()).then_some(rect)
    }

    pub(crate) fn is_browser_history_nav_active(&self, now: Instant) -> bool {
        self.browser_history_nav_until
            .is_some_and(|until| now <= until)
    }

    pub(crate) fn update_main_is_localhost(&self, url: &str) {
        let is_local = !url.is_empty()
            && url != "about:blank"
            && normalize_preview_url(url).is_ok_and(|n| n.is_localhost);
        self.main_is_localhost.store(is_local, Ordering::Release);
    }

    fn popup_scale(&self) -> (f32, f32) {
        let (ew, eh) = self.effective_dimensions();
        let fallback = self.device_scale_factor.max(1.0);
        let sx = if ew > 0 && self.frame_w > 0 {
            self.frame_w as f32 / ew as f32
        } else {
            fallback
        };
        let sy = if eh > 0 && self.frame_h > 0 {
            self.frame_h as f32 / eh as f32
        } else {
            fallback
        };
        (sx, sy)
    }

    fn compute_popup_pixel_rect(&self) -> Option<(i32, i32, [u32; 4])> {
        if self.frame_w == 0 || self.frame_h == 0 {
            return None;
        }
        let (sx, sy) = self.popup_scale();
        let dst_x0 = ((self.popup_rect[0] as f32) * sx).round() as i32;
        let dst_y0 = ((self.popup_rect[1] as f32) * sy).round() as i32;
        let pw = if self.popup_w > 0 {
            self.popup_w as i32
        } else {
            ((self.popup_rect[2].max(0) as f32) * sx).round() as i32
        };
        let ph = if self.popup_h > 0 {
            self.popup_h as i32
        } else {
            ((self.popup_rect[3].max(0) as f32) * sy).round() as i32
        };
        if pw <= 0 || ph <= 0 {
            return None;
        }
        let fw = self.frame_w as i32;
        let fh = self.frame_h as i32;
        let x_start = dst_x0.max(0);
        let y_start = dst_y0.max(0);
        let x_end = dst_x0.saturating_add(pw).min(fw);
        let y_end = dst_y0.saturating_add(ph).min(fh);
        if x_end <= x_start || y_end <= y_start {
            return None;
        }
        Some((
            dst_x0,
            dst_y0,
            [
                x_start as u32,
                y_start as u32,
                (x_end - x_start) as u32,
                (y_end - y_start) as u32,
            ],
        ))
    }

    fn mark_popup_dirty(&mut self, old_rect: Option<[u32; 4]>, new_rect: Option<[u32; 4]>) {
        if let Some(rect) = union_rects(old_rect, new_rect) {
            push_dirty_rects(
                &mut self.pending_dirty_rects,
                &mut self.full_frame_dirty,
                &[rect],
            );
            for slot in 0..2 {
                push_dirty_rects(
                    &mut self.slot_dirty_rects[slot],
                    &mut self.slot_full_dirty[slot],
                    &[rect],
                );
            }
            self.frame_dirty = true;
        }
    }

    pub(crate) fn hide_popup(&mut self) -> bool {
        let old_rect = self
            .last_composited_popup_rect
            .take()
            .or_else(|| self.compute_popup_pixel_rect().map(|(_, _, r)| r));
        let was_visible = self.popup_visible;
        self.popup_visible = false;
        self.popup_rgba.clear();
        self.popup_w = 0;
        self.popup_h = 0;
        self.popup_rect = [0; 4];
        self.composite_rgba = Vec::new();
        if old_rect.is_some() {
            self.mark_popup_dirty(old_rect, None);
            self.paint_seq = self.paint_seq.saturating_add(1);
            true
        } else {
            if was_visible {
                self.paint_seq = self.paint_seq.saturating_add(1);
            }
            was_visible
        }
    }

    pub(crate) fn set_popup_rect(&mut self, rect: [i32; 4]) {
        let old_rect = self
            .last_composited_popup_rect
            .or_else(|| self.compute_popup_pixel_rect().map(|(_, _, r)| r));
        self.popup_rect = rect;
        if self.popup_visible {
            let new_rect = self.compute_popup_pixel_rect().map(|(_, _, r)| r);
            self.mark_popup_dirty(old_rect, new_rect);
            self.last_composited_popup_rect = new_rect;
        }
    }

    pub(crate) fn record_popup_bgra(&mut self, bgra: &[u8], w: u32, h: u32) -> bool {
        if !self.popup_visible {
            return false;
        }
        let old_rect = self
            .last_composited_popup_rect
            .or_else(|| self.compute_popup_pixel_rect().map(|(_, _, r)| r));
        crate::cef_dom::bgra_to_rgba_into(bgra, &mut self.popup_rgba);
        self.popup_w = w;
        self.popup_h = h;
        let new_rect = self.compute_popup_pixel_rect().map(|(_, _, r)| r);
        self.mark_popup_dirty(old_rect, new_rect);
        self.last_composited_popup_rect = new_rect;
        self.paint_seq = self.paint_seq.saturating_add(1);
        true
    }
    pub(crate) fn effective_url(&self) -> Option<String> {
        self.pending_url
            .clone()
            .or_else(|| self.requested_url.clone())
            .filter(|u| !u.is_empty() && u != "about:blank")
            .or_else(|| {
                (!self.url.is_empty() && self.url != "about:blank").then(|| self.url.clone())
            })
    }

    pub(crate) fn reset_for_context_swap(&mut self, target_url: Option<String>) {
        self.latest_rgba.clear();
        self.frame_w = 0;
        self.frame_h = 0;
        self.popup_visible = false;
        self.popup_rect = [0; 4];
        self.popup_rgba.clear();
        self.popup_w = 0;
        self.popup_h = 0;
        self.last_composited_popup_rect = None;
        self.composite_rgba = Vec::new();
        self.frame_dirty = false;
        self.full_frame_dirty = true;
        self.tile_grid.clear();
        self.paint_seq = 0;
        self.url_change_seq = 0;
        self.dialog_seq = 0;
        self.last_dialog = None;
        self.popup_opened_seq = 0;
        self.last_popup = None;
        self.painted_for_nav = false;
        self.pending_dirty_rects.clear();
        self.slot_full_dirty = [true, true];
        self.slot_dirty_rects = [Vec::new(), Vec::new()];
        self.url = "about:blank".to_string();
        self.title.clear();
        self.can_go_back = false;
        self.can_go_forward = false;
        self.hover_js_url = None;
        self.pending_reload = false;
        self.pending_history_fallback = None;
        self.pending_history_settle = None;
        self.browser_history_nav_until = None;
        self.opener_is_external = false;
        self.pending_url = target_url.clone();
        self.requested_url = target_url.clone();
        self.loading = target_url.is_some();
        self.last_progress_pct = None;
        if let Some(ref u) = target_url {
            self.update_main_is_localhost(u);
        } else {
            self.main_is_localhost.store(false, Ordering::Release);
        }
    }
}

pub(crate) struct SharedState {
    pub(crate) emitter: Sender<Option<BrowserEngineEvent>>,
    pub(crate) root_cache_dir: PathBuf,
    pub(crate) fallback_frames_dir: PathBuf,
    pub(crate) sessions: HashMap<String, CefSessionState>,
    pub(crate) shared_context: Option<RequestContext>,
    pub(crate) private_contexts: HashMap<String, RequestContext>,
    pub(crate) pending_dom: HashMap<String, PendingDomEntry>,
    pub(crate) pending_waits: Vec<PendingWait>,
    pub(crate) pending_drags: Vec<PendingDrag>,
    pub(crate) pending_batches: Vec<PendingBatch>,
    pub(crate) batch_inner_seq: u64,
    pub(crate) batch_inner_results:
        HashMap<String, (bool, Option<serde_json::Value>, Option<String>)>,
    pub(crate) ui_memory: UiMemory,
    pub(crate) net_tracker: Arc<Mutex<InFlightNetTracker>>,
    pub(crate) wait_probe_seq: u64,
    pub(crate) wait_probe_results:
        HashMap<String, (bool, Option<serde_json::Value>, Option<String>)>,
    pub(crate) pending_clears: Vec<PendingClearSession>,
    pub(crate) pending_stale_closes: Vec<Browser>,
    pub(crate) retired_contexts: Vec<(RequestContext, Instant)>,
    pub(crate) open_browsers: Arc<AtomicUsize>,
    pub(crate) pending_browser_creations: Arc<AtomicUsize>,
    pub(crate) pending_popups: HashMap<(String, i32), String>,
    pub(crate) popup_seq: u64,
    pub(crate) last_input_at: Instant,
    pub(crate) last_paint_at: Instant,
    pub(crate) last_activity_at: Instant,
}

impl SharedState {
    pub(crate) fn note_activity(&mut self) {
        self.last_activity_at = Instant::now();
    }

    pub(crate) fn note_input(&mut self) {
        let now = Instant::now();
        self.last_input_at = now;
        self.last_activity_at = now;
    }

    pub(crate) fn note_paint(&mut self) {
        let now = Instant::now();
        self.last_paint_at = now;
        self.last_activity_at = now;
    }

    pub(crate) fn record_dialog(
        &mut self,
        preview_id: &str,
        browser_gen: u64,
        kind: &str,
        msg: String,
    ) {
        if let Some(sess) = self.sessions.get_mut(preview_id)
            && sess.browser_gen == browser_gen
        {
            sess.dialog_seq = sess.dialog_seq.saturating_add(1);
            sess.last_dialog = Some((kind.to_string(), msg));
            self.note_activity();
        }
    }

    pub(crate) fn record_popup_opened(
        &mut self,
        parent_id: &str,
        browser_gen: u64,
        child_id: String,
        url: String,
    ) {
        if let Some(parent) = self.sessions.get_mut(parent_id)
            && parent.browser_gen == browser_gen
        {
            parent.popup_opened_seq = parent.popup_opened_seq.saturating_add(1);
            parent.last_popup = Some((child_id, url));
        }
    }

    pub(crate) fn emit(&self, ev: BrowserEngineEvent) {
        let _ = self.emitter.send(Some(ev));
    }

    pub(crate) fn complete_dom_action(
        &mut self,
        request_id: String,
        preview_id: String,
        ok: bool,
        data: Option<serde_json::Value>,
        error: Option<String>,
    ) {
        if request_id.starts_with(BATCH_INNER_PREFIX) {
            self.batch_inner_results
                .insert(request_id, (ok, data, error));
        } else {
            self.emit(BrowserEngineEvent::DomActionResult {
                request_id,
                preview_id,
                ok,
                data,
                error,
            });
        }
    }

    #[must_use]
    pub(crate) fn purge_session_pending(
        &mut self,
        preview_id: &str,
        reason: &str,
    ) -> Vec<PendingClearSession> {
        if let Ok(mut tracker) = self.net_tracker.lock() {
            tracker.clear_session(preview_id);
        }
        let dom_ids: Vec<String> = self
            .pending_dom
            .iter()
            .filter(|(_, e)| e.preview_id == preview_id)
            .map(|(k, _)| k.clone())
            .collect();
        for req_id in dom_ids {
            if let Some(entry) = self.pending_dom.remove(&req_id)
                && !req_id.starts_with(BATCH_INNER_PREFIX)
            {
                self.emit(BrowserEngineEvent::DomActionResult {
                    request_id: req_id,
                    preview_id: entry.preview_id,
                    ok: false,
                    data: None,
                    error: Some(reason.to_string()),
                });
            }
        }
        let old_waits = std::mem::take(&mut self.pending_waits);
        for w in old_waits {
            if w.preview_id == preview_id {
                if let Some(pid) = w.probe_id {
                    self.wait_probe_results.remove(&pid);
                }
                if !w.request_id.starts_with(BATCH_INNER_PREFIX) {
                    self.emit(BrowserEngineEvent::DomActionResult {
                        request_id: w.request_id,
                        preview_id: w.preview_id,
                        ok: false,
                        data: None,
                        error: Some(reason.to_string()),
                    });
                }
            } else {
                self.pending_waits.push(w);
            }
        }
        let old_drags = std::mem::take(&mut self.pending_drags);
        for d in old_drags {
            if d.preview_id == preview_id {
                if !d.request_id.starts_with(BATCH_INNER_PREFIX) {
                    self.emit(BrowserEngineEvent::DomActionResult {
                        request_id: d.request_id,
                        preview_id: d.preview_id,
                        ok: false,
                        data: None,
                        error: Some(reason.to_string()),
                    });
                }
            } else {
                self.pending_drags.push(d);
            }
        }
        let old_batches = std::mem::take(&mut self.pending_batches);
        for b in old_batches {
            if b.preview_id == preview_id {
                match &b.phase {
                    BatchPhase::ResolvingStep { inner_req_id, .. }
                    | BatchPhase::WaitingStepDom { inner_req_id, .. }
                    | BatchPhase::ObservingDom { inner_req_id, .. } => {
                        self.batch_inner_results.remove(inner_req_id);
                    }
                    BatchPhase::WaitingInitialLoad { .. }
                    | BatchPhase::ReadyNextStep
                    | BatchPhase::SettlingStep { .. } => {}
                }
                self.emit(BrowserEngineEvent::DomActionResult {
                    request_id: b.request_id,
                    preview_id: b.preview_id,
                    ok: false,
                    data: None,
                    error: Some(reason.to_string()),
                });
            } else {
                self.pending_batches.push(b);
            }
        }
        let mut drained_clears = Vec::new();
        let old_clears = std::mem::take(&mut self.pending_clears);
        for c in old_clears {
            if c.preview_id == preview_id {
                drained_clears.push(c);
            } else {
                self.pending_clears.push(c);
            }
        }
        drained_clears
    }

    pub(crate) fn retire_private_context(
        &mut self,
        preview_id: &str,
        sess_ctx: Option<RequestContext>,
    ) {
        let now = Instant::now();
        if let Some(ctx) = self.private_contexts.remove(preview_id) {
            self.retired_contexts.push((ctx, now));
        }
        if let Some(ctx) = sess_ctx {
            self.retired_contexts.push((ctx, now));
        }
    }

    pub(crate) fn emit_error(
        &self,
        preview_id: &str,
        source: PreviewErrorSource,
        msg: &str,
        url: Option<&str>,
    ) {
        self.emit(BrowserEngineEvent::Error {
            preview_id: preview_id.to_string(),
            line: format_preview_error_line(source, msg, url, None),
        });
    }

    pub(crate) fn flush_dirty_frame(&mut self, preview_id: &str, force: bool) -> bool {
        let now = Instant::now();
        let fallback_dir = &self.fallback_frames_dir;
        let Some(sess) = self.sessions.get_mut(preview_id) else {
            return false;
        };
        if sess.closed
            || !sess.frame_dirty
            || sess.latest_rgba.is_empty()
            || sess.frame_w == 0
            || sess.frame_h == 0
        {
            return false;
        }
        if !force && now.duration_since(sess.last_frame_sent) < FRAME_MIN_INTERVAL {
            return false;
        }
        sess.frame_dirty = false;
        sess.last_frame_sent = now;
        let w = sess.frame_w;
        let h = sess.frame_h;
        let total_px = (w as u64).saturating_mul(h as u64);

        let event_dirty_px: u64 = sess
            .pending_dirty_rects
            .iter()
            .map(|&[_, _, rw, rh]| (rw as u64).saturating_mul(rh as u64))
            .sum();
        let emit_partial = !sess.full_frame_dirty
            && !sess.pending_dirty_rects.is_empty()
            && total_px > 0
            && event_dirty_px.saturating_mul(100) < total_px.saturating_mul(PARTIAL_EVENT_AREA_PCT);
        let dirty_rects = if emit_partial {
            std::mem::take(&mut sess.pending_dirty_rects)
        } else {
            sess.pending_dirty_rects.clear();
            Vec::new()
        };
        sess.full_frame_dirty = false;

        // Always publish into the inactive double-buffered SHM slot so we never
        // mutate the slot that `selt-runtime` may still be reading from the previous frame.
        let slot = sess.frame_slot ^ 1;

        if sess.mapped_slots[slot].is_none() {
            let safe_id: String = preview_id
                .chars()
                .map(|c| {
                    if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                        c
                    } else {
                        '_'
                    }
                })
                .collect();
            let filename = format!("frame-{safe_id}-{slot}.rgba");
            if let Ok(writer) =
                MappedFrameWriter::open_ram(fallback_dir, &filename, sess.latest_rgba.len())
            {
                sess.mapped_slots[slot] = Some(writer);
                sess.slot_full_dirty[slot] = true;
                sess.slot_dirty_rects[slot].clear();
            }
        }

        let popup_geom = if sess.popup_visible
            && !sess.popup_rgba.is_empty()
            && sess.popup_w > 0
            && sess.popup_h > 0
        {
            sess.compute_popup_pixel_rect()
        } else {
            None
        };
        if let Some((_, _, prect)) = popup_geom {
            sess.last_composited_popup_rect = Some(prect);
        }

        let write_ok = if sess.mapped_slots[slot].is_some() {
            let slot_dirty_px: u64 = sess.slot_dirty_rects[slot]
                .iter()
                .map(|&[_, _, rw, rh]| (rw as u64).saturating_mul(rh as u64))
                .sum();
            let write_slot_partial = !sess.slot_full_dirty[slot]
                && sess.mapped_slot_dims[slot] == (w, h)
                && !sess.slot_dirty_rects[slot].is_empty()
                && total_px > 0
                && slot_dirty_px.saturating_mul(100)
                    < total_px.saturating_mul(PARTIAL_EVENT_AREA_PCT);
            let res = if let Some((dst_x0, dst_y0, prect)) = popup_geom {
                let needed = sess.latest_rgba.len();
                let latest = &sess.latest_rgba;
                let popup = &sess.popup_rgba;
                let popup_w = sess.popup_w;
                let slot_rects = &sess.slot_dirty_rects[slot];
                sess.mapped_slots[slot]
                    .as_mut()
                    .unwrap()
                    .write_in_place(needed, |dst| {
                        if write_slot_partial {
                            copy_rgba_rects(dst, latest, w, h, slot_rects);
                        } else {
                            dst.copy_from_slice(latest);
                        }
                        overlay_popup_rgba(dst, w, popup, popup_w, dst_x0, dst_y0, prect);
                    })
            } else if write_slot_partial {
                sess.mapped_slots[slot].as_mut().unwrap().write_rects(
                    w,
                    h,
                    &sess.latest_rgba,
                    &sess.slot_dirty_rects[slot],
                )
            } else {
                sess.mapped_slots[slot]
                    .as_mut()
                    .unwrap()
                    .write_full(&sess.latest_rgba)
            };
            if res.is_ok() {
                sess.mapped_slot_dims[slot] = (w, h);
                sess.slot_full_dirty[slot] = false;
                sess.slot_dirty_rects[slot].clear();
                sess.frame_slot = slot;
                Some(
                    sess.mapped_slots[slot]
                        .as_ref()
                        .unwrap()
                        .path()
                        .to_string_lossy()
                        .into_owned(),
                )
            } else {
                sess.slot_full_dirty[slot] = true;
                sess.slot_dirty_rects[slot].clear();
                None
            }
        } else {
            None
        };

        let paint_seq = sess.paint_seq;
        let frame_ev = if let Some(path) = write_ok {
            BrowserEngineEvent::FrameFile {
                preview_id: preview_id.to_string(),
                width: w,
                height: h,
                path,
                dirty_rects,
                paint_seq,
            }
        } else {
            let encoded = if let Some((dst_x0, dst_y0, prect)) = popup_geom {
                if sess.composite_rgba.len() != sess.latest_rgba.len() {
                    sess.composite_rgba.resize(sess.latest_rgba.len(), 0);
                }
                sess.composite_rgba.copy_from_slice(&sess.latest_rgba);
                overlay_popup_rgba(
                    &mut sess.composite_rgba,
                    w,
                    &sess.popup_rgba,
                    sess.popup_w,
                    dst_x0,
                    dst_y0,
                    prect,
                );
                STANDARD.encode(&sess.composite_rgba)
            } else {
                STANDARD.encode(&sess.latest_rgba)
            };
            BrowserEngineEvent::Frame {
                preview_id: preview_id.to_string(),
                width: w,
                height: h,
                rgba_b64: encoded,
                paint_seq,
            }
        };
        self.emit(frame_ev);
        true
    }

    /// Emits a frame event for the latest painted image (e.g. when navigation settles).
    /// When no new pixels were painted since the last flush, re-emits the already-synced
    /// SHM slot path with zero pixel copies and zero SHM mutation.
    pub(crate) fn republish_current_frame(&mut self, preview_id: &str) -> bool {
        let reuse = self.sessions.get(preview_id).and_then(|sess| {
            if !sess.painted_for_nav
                || sess.frame_dirty
                || sess.latest_rgba.is_empty()
                || sess.frame_w == 0
                || sess.frame_h == 0
            {
                return None;
            }
            let cur = sess.frame_slot;
            if !sess.slot_full_dirty[cur]
                && sess.slot_dirty_rects[cur].is_empty()
                && sess.mapped_slot_dims[cur] == (sess.frame_w, sess.frame_h)
            {
                sess.mapped_slots[cur].as_ref().map(|writer| {
                    (
                        sess.frame_w,
                        sess.frame_h,
                        writer.path().to_string_lossy().into_owned(),
                        sess.paint_seq,
                    )
                })
            } else {
                None
            }
        });
        if let Some((width, height, path, paint_seq)) = reuse {
            self.emit(BrowserEngineEvent::FrameFile {
                preview_id: preview_id.to_string(),
                width,
                height,
                path,
                dirty_rects: Vec::new(),
                paint_seq,
            });
            return true;
        }
        if let Some(sess) = self.sessions.get_mut(preview_id) {
            if !sess.painted_for_nav || sess.latest_rgba.is_empty() {
                return false;
            }
            sess.frame_dirty = true;
            sess.full_frame_dirty = true;
        } else {
            return false;
        }
        self.flush_dirty_frame(preview_id, true)
    }
}

pub(crate) fn build_shared_request_context(root_cache_dir: &Path) -> Option<RequestContext> {
    let mut settings = RequestContextSettings::default();
    let shared_dir = root_cache_dir.join("shared");
    let _ = ensure_private_dir(&shared_dir);
    settings.cache_path = cef::CefString::from(shared_dir.to_string_lossy().as_ref());
    settings.persist_session_cookies = 1;
    let mut handler = crate::cef_requests::create_request_context_handler();
    // Never fall back to the global context so Worker/SW SSRF policy fails closed.
    let ctx = cef::request_context_create_context(Some(&settings), Some(&mut handler));
    if ctx.is_none() {
        selt_shared::println_stderr_safe(&format!(
            "Failed to create CEF shared RequestContext for {}",
            shared_dir.display()
        ));
    }
    ctx
}

pub(crate) fn build_private_request_context() -> Option<RequestContext> {
    // Empty `cache_path` creates an isolated in-memory (incognito) RequestContext.
    // Never fall back to the global context so private tabs fail closed.
    let settings = RequestContextSettings::default();
    let mut handler = crate::cef_requests::create_request_context_handler();
    let ctx = cef::request_context_create_context(Some(&settings), Some(&mut handler));
    if ctx.is_none() {
        selt_shared::println_stderr_safe("Failed to create CEF private RequestContext");
    }
    ctx
}

/// Returns or creates the `RequestContext` without ever creating or dropping a CEF
/// handle while holding `shared.lock()`.
pub(crate) fn get_or_create_context(
    shared: &Arc<Mutex<SharedState>>,
    private: bool,
) -> Option<RequestContext> {
    if private {
        return build_private_request_context();
    }
    let root_cache_dir = {
        let s = shared.lock().ok()?;
        if let Some(ctx) = &s.shared_context {
            return Some(ctx.clone());
        }
        s.root_cache_dir.clone()
    };
    let created = build_shared_request_context(&root_cache_dir)?;
    let mut extra: Option<RequestContext> = None;
    let chosen = {
        let Ok(mut s) = shared.lock() else {
            drop(created);
            return None;
        };
        if let Some(existing) = &s.shared_context {
            extra = Some(created);
            existing.clone()
        } else {
            s.shared_context = Some(created.clone());
            created
        }
    };
    drop(extra);
    Some(chosen)
}

pub(crate) fn browser_for(shared: &Arc<Mutex<SharedState>>, preview_id: &str) -> Option<Browser> {
    shared.lock().ok().and_then(|s| {
        s.sessions
            .get(preview_id)
            .and_then(|sess| sess.browser.clone())
    })
}

pub(crate) fn send_frame_message(
    browser: &Browser,
    msg_name: &str,
    req_id: &str,
    js: &str,
) -> bool {
    let Some(frame) = browser.main_frame() else {
        return false;
    };
    let Some(mut msg) = cef::process_message_create(Some(&cef::CefString::from(msg_name))) else {
        return false;
    };
    if let Some(args) = msg.argument_list() {
        args.set_string(0, Some(&cef::CefString::from(req_id)));
        args.set_string(1, Some(&cef::CefString::from(js)));
    }
    frame.send_process_message(ProcessId::RENDERER, Some(&mut msg));
    true
}

#[cfg(test)]
mod tests {
    use selt_shared::frame_shm::MappedFrameReader;

    use super::*;

    fn make_test_shared(
        root_cache_dir: PathBuf,
    ) -> (SharedState, mpsc::Receiver<Option<BrowserEngineEvent>>) {
        let (tx, rx) = mpsc::channel();
        let now = Instant::now();
        let state = SharedState {
            emitter: tx,
            fallback_frames_dir: root_cache_dir.join("fallback-frames"),
            root_cache_dir,
            sessions: HashMap::new(),
            shared_context: None,
            private_contexts: HashMap::new(),
            pending_dom: HashMap::new(),
            pending_waits: Vec::new(),
            pending_drags: Vec::new(),
            pending_batches: Vec::new(),
            batch_inner_seq: 0,
            batch_inner_results: HashMap::new(),
            net_tracker: Arc::new(Mutex::new(InFlightNetTracker::default())),
            wait_probe_seq: 0,
            wait_probe_results: HashMap::new(),
            pending_clears: Vec::new(),
            pending_stale_closes: Vec::new(),
            retired_contexts: Vec::new(),
            open_browsers: Arc::new(AtomicUsize::new(0)),
            pending_browser_creations: Arc::new(AtomicUsize::new(0)),
            pending_popups: HashMap::new(),
            popup_seq: 0,
            last_input_at: now - Duration::from_secs(30),
            last_paint_at: now - Duration::from_secs(30),
            last_activity_at: now - Duration::from_secs(30),
            ui_memory: selt_computer::UiMemory::new(),
        };
        (state, rx)
    }

    fn bgra_fill(w: u32, h: u32, bgra: [u8; 4]) -> Vec<u8> {
        let mut out = vec![0u8; (w * h * 4) as usize];
        for px in out.as_chunks_mut::<4>().0 {
            px.copy_from_slice(&bgra);
        }
        out
    }

    fn paint_rect_bgra(buf: &mut [u8], w: u32, rect: [u32; 4], bgra: [u8; 4]) {
        let [rx, ry, rw, rh] = rect;
        for y in ry..ry + rh {
            for x in rx..rx + rw {
                let off = ((y * w + x) * 4) as usize;
                buf[off..off + 4].copy_from_slice(&bgra);
            }
        }
    }

    #[test]
    fn double_buffered_partial_frames_alternate_slots_without_tearing_or_stale_pixels() {
        static TEST_SEQ: AtomicU64 = AtomicU64::new(1);
        let dir = create_private_temp_dir("selt-cef-state-test", &TEST_SEQ).unwrap();
        let (mut shared, rx) = make_test_shared(dir.clone());
        let pid = "p1";
        shared.sessions.insert(
            pid.to_string(),
            CefSessionState::new("proj".to_string(), WebPreviewViewport::Desktop, false),
        );

        let w = 16u32;
        let h = 16u32;
        let mut bgra = bgra_fill(w, h, [10, 20, 30, 255]); // RGBA = [30, 20, 10, 255]

        // Frame 1: initial full paint -> writes to slot 1.
        let same = shared
            .sessions
            .get_mut(pid)
            .unwrap()
            .record_bgra_paint(&bgra, w, h, &[]);
        assert!(!same);
        assert!(shared.flush_dirty_frame(pid, true));
        let ev1 = rx.try_recv().unwrap().unwrap();
        let (path1, rects1) = match ev1 {
            BrowserEngineEvent::FrameFile {
                path, dirty_rects, ..
            } => (path, dirty_rects),
            other => panic!("expected FrameFile, got {other:?}"),
        };
        assert!(!path1.is_empty());
        assert!(!dir.join("frames").exists());
        assert!(rects1.is_empty());

        let expected_len = (w * h * 4) as usize;
        let snapshot1 = MappedFrameReader::open(Path::new(&path1), expected_len)
            .unwrap()
            .slice(expected_len)
            .unwrap()
            .to_vec();
        assert_eq!(snapshot1, shared.sessions[pid].latest_rgba);

        // Frame 2: small dirty rect R1 -> MUST write to slot 0 (never mutating active slot 1).
        let r1 = [2, 2, 3, 3];
        paint_rect_bgra(&mut bgra, w, r1, [40, 50, 60, 255]);
        let same2 = shared
            .sessions
            .get_mut(pid)
            .unwrap()
            .record_bgra_paint(&bgra, w, h, &[r1]);
        assert!(same2);
        assert!(shared.flush_dirty_frame(pid, true));
        let ev2 = rx.try_recv().unwrap().unwrap();
        let (path2, rects2) = match ev2 {
            BrowserEngineEvent::FrameFile {
                path, dirty_rects, ..
            } => (path, dirty_rects),
            other => panic!("expected FrameFile, got {other:?}"),
        };
        assert_ne!(path2, path1);
        assert_eq!(rects2, vec![r1]);
        // Slot 1 must still hold the untouched Frame 1 snapshot (no in-place tearing).
        let slot1_after_frame2 = MappedFrameReader::open(Path::new(&path1), expected_len)
            .unwrap()
            .slice(expected_len)
            .unwrap()
            .to_vec();
        assert_eq!(slot1_after_frame2, snapshot1);
        // Slot 0 must contain the complete up-to-date frame including R1.
        let slot0_after_frame2 = MappedFrameReader::open(Path::new(&path2), expected_len)
            .unwrap()
            .slice(expected_len)
            .unwrap()
            .to_vec();
        assert_eq!(slot0_after_frame2, shared.sessions[pid].latest_rgba);

        // Frame 3: small dirty rect R2 -> alternates back to slot 1 using partial rect copy
        // applying BOTH R1 and R2 so slot 1 is 100% consistent with latest_rgba!
        let r2 = [10, 10, 2, 2];
        paint_rect_bgra(&mut bgra, w, r2, [70, 80, 90, 255]);
        assert!(
            shared
                .sessions
                .get_mut(pid)
                .unwrap()
                .record_bgra_paint(&bgra, w, h, &[r2])
        );
        // Slot 1 should have accumulated both R1 and R2 before flush.
        assert_eq!(shared.sessions[pid].slot_dirty_rects[1], vec![r1, r2]);
        assert!(!shared.sessions[pid].slot_full_dirty[1]);
        assert!(shared.flush_dirty_frame(pid, true));
        let ev3 = rx.try_recv().unwrap().unwrap();
        let (path3, rects3) = match ev3 {
            BrowserEngineEvent::FrameFile {
                path, dirty_rects, ..
            } => (path, dirty_rects),
            other => panic!("expected FrameFile, got {other:?}"),
        };
        assert_eq!(path3, path1);
        assert_eq!(rects3, vec![r2]);
        // Slot 1 now has full byte-for-byte parity with latest_rgba (base + R1 + R2).
        let slot1_after_frame3 = MappedFrameReader::open(Path::new(&path3), expected_len)
            .unwrap()
            .slice(expected_len)
            .unwrap()
            .to_vec();
        assert_eq!(slot1_after_frame3, shared.sessions[pid].latest_rgba);
        // Slot 0 remains untouched from Frame 2.
        let slot0_after_frame3 = MappedFrameReader::open(Path::new(&path2), expected_len)
            .unwrap()
            .slice(expected_len)
            .unwrap()
            .to_vec();
        assert_eq!(slot0_after_frame3, slot0_after_frame2);

        // Republish when clean reuses active slot 1 with zero copies, no slot flip, and unchanged paint_seq.
        let seq_before_republish = shared.sessions[pid].paint_seq;
        assert_eq!(seq_before_republish, 3);
        assert!(shared.republish_current_frame(pid));
        let ev4 = rx.try_recv().unwrap().unwrap();
        match ev4 {
            BrowserEngineEvent::FrameFile {
                path,
                dirty_rects,
                paint_seq,
                ..
            } => {
                assert_eq!(path, path3);
                assert!(dirty_rects.is_empty());
                assert_eq!(paint_seq, seq_before_republish);
            }
            other => panic!("expected FrameFile, got {other:?}"),
        }
        assert_eq!(shared.sessions[pid].frame_slot, 1);

        // Removing the session must drop and unlink both mapped RAM/temp slots.
        shared.sessions.remove(pid);
        assert!(MappedFrameReader::open(Path::new(&path1), expected_len).is_err());
        assert!(MappedFrameReader::open(Path::new(&path2), expected_len).is_err());
        assert!(!dir.join("frames").exists());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn private_directories_use_0700_permissions() {
        use std::os::unix::fs::PermissionsExt as _;

        static TEST_SEQ: AtomicU64 = AtomicU64::new(100);
        let root = create_private_temp_dir("selt-cef-perm-test", &TEST_SEQ).unwrap();
        let root_mode = std::fs::metadata(&root).unwrap().permissions().mode() & 0o777;
        assert_eq!(root_mode, 0o700);

        let nested = root.join("frames");
        ensure_private_dir(&nested).unwrap();
        let nested_mode = std::fs::metadata(&nested).unwrap().permissions().mode() & 0o777;
        assert_eq!(nested_mode, 0o700);

        // Even if permissions were loosened externally, ensure_private_dir tightens back to 0o700.
        std::fs::set_permissions(&nested, std::fs::Permissions::from_mode(0o755)).unwrap();
        ensure_private_dir(&nested).unwrap();
        let tightened_mode = std::fs::metadata(&nested).unwrap().permissions().mode() & 0o777;
        assert_eq!(tightened_mode, 0o700);

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn popup_compositing_keeps_latest_rgba_clean_and_restores_on_hide() {
        static TEST_SEQ: AtomicU64 = AtomicU64::new(200);
        let dir = create_private_temp_dir("selt-cef-popup-test", &TEST_SEQ).unwrap();
        let (mut shared, rx) = make_test_shared(dir.clone());
        let pid = "p1";
        let mut sess = CefSessionState::new("proj".to_string(), WebPreviewViewport::Desktop, false);
        sess.custom_size = Some((8, 8));
        shared.sessions.insert(pid.to_string(), sess);

        let w = 8u32;
        let h = 8u32;
        let bgra = bgra_fill(w, h, [10, 20, 30, 255]); // RGBA [30, 20, 10, 255]
        shared
            .sessions
            .get_mut(pid)
            .unwrap()
            .record_bgra_paint(&bgra, w, h, &[]);
        let clean_view = shared.sessions[pid].latest_rgba.clone();
        assert!(shared.flush_dirty_frame(pid, true));
        let _ = rx.try_recv();

        // Stray popup paint while hidden is ignored.
        let pop_bgra = bgra_fill(2, 2, [0, 0, 255, 255]); // RGBA [255, 0, 0, 255]
        assert!(
            !shared
                .sessions
                .get_mut(pid)
                .unwrap()
                .record_popup_bgra(&pop_bgra, 2, 2)
        );

        // Show popup at (2, 2) and paint it.
        {
            let s = shared.sessions.get_mut(pid).unwrap();
            s.popup_visible = true;
            s.set_popup_rect([2, 2, 2, 2]);
            assert!(s.record_popup_bgra(&pop_bgra, 2, 2));
        }
        // `latest_rgba` must remain untouched.
        assert_eq!(shared.sessions[pid].latest_rgba, clean_view);
        assert!(shared.flush_dirty_frame(pid, true));
        let path_with_popup = match rx.try_recv().unwrap().unwrap() {
            BrowserEngineEvent::FrameFile { path, .. } => path,
            other => panic!("expected FrameFile, got {other:?}"),
        };
        let expected_len = (w * h * 4) as usize;
        let with_popup = MappedFrameReader::open(Path::new(&path_with_popup), expected_len)
            .unwrap()
            .slice(expected_len)
            .unwrap()
            .to_vec();
        let off = ((2 * w + 2) * 4) as usize;
        assert_eq!(&with_popup[off..off + 4], &[255, 0, 0, 255]);

        // Hide popup -> restores clean pixels without needing another VIEW paint.
        assert!(shared.sessions.get_mut(pid).unwrap().hide_popup());
        assert!(shared.flush_dirty_frame(pid, true));
        let path_restored = match rx.try_recv().unwrap().unwrap() {
            BrowserEngineEvent::FrameFile { path, .. } => path,
            other => panic!("expected FrameFile, got {other:?}"),
        };
        let restored = MappedFrameReader::open(Path::new(&path_restored), expected_len)
            .unwrap()
            .slice(expected_len)
            .unwrap()
            .to_vec();
        assert_eq!(restored, clean_view);

        shared.sessions.remove(pid);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn clamp_scale_and_recompute_keep_framebuffer_within_max_dim() {
        let mut sess = CefSessionState::new("p".into(), WebPreviewViewport::Mobile, false);
        sess.host_scale_factor = 2.0;
        sess.recompute_device_scale();
        assert!((sess.device_scale_factor - 2.0).abs() < 0.01);

        // Large desktop canvas clamps scale below 2.0 so ceil(dim * scale) <= MAX_FRAMEBUFFER_DIM.
        sess.viewport = WebPreviewViewport::Desktop;
        sess.custom_size = Some((2400, 1400));
        let changed = sess.recompute_device_scale();
        assert!(changed);
        let (ew, eh) = sess.effective_dimensions();
        assert!((ew as f32 * sess.device_scale_factor).ceil() as u32 <= MAX_FRAMEBUFFER_DIM);
        assert!((eh as f32 * sess.device_scale_factor).ceil() as u32 <= MAX_FRAMEBUFFER_DIM);

        // Shrinking back restores full host DPI.
        sess.custom_size = Some((1200, 800));
        assert!(sess.recompute_device_scale());
        assert!((sess.device_scale_factor - 2.0).abs() < 0.01);
    }
}
