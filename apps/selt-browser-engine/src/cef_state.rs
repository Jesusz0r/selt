//! Shared browser state, per-project `RequestContext` cache, and stdout event emitter.

#![cfg(feature = "cef")]

use std::collections::HashMap;
use std::io::{self, BufWriter, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, Sender};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use cef::{
    Browser, ImplBrowser, ImplFrame, ImplListValue, ImplProcessMessage, ProcessId, RequestContext,
    RequestContextSettings,
};
use selt_shared::preview_shm::MappedFrameWriter;
use selt_shared::web_preview::{
    BrowserEngineEvent, PreviewErrorSource, WebPreviewViewport, format_preview_error_line,
};
use sha2::{Digest, Sha256};

pub(crate) const FRAME_MIN_INTERVAL: Duration = Duration::from_millis(12);
pub(crate) const CLICK_SETTLE_GRACE: Duration = Duration::from_millis(80);
pub(crate) const CLICK_SETTLE_MAX: Duration = Duration::from_secs(5);
pub(crate) const MAX_TRACKED_DIRTY_RECTS: usize = 16;
const PARTIAL_PAINT_AREA_PCT: u64 = 50;
const PARTIAL_EVENT_AREA_PCT: u64 = 40;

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

pub(crate) struct PendingDomEntry {
    pub(crate) preview_id: String,
    pub(crate) action_kind: &'static str,
    pub(crate) ok: bool,
    pub(crate) data: Option<serde_json::Value>,
    pub(crate) error: Option<String>,
    pub(crate) deferred_click: Option<PendingClick>,
}

pub(crate) struct PendingWait {
    pub(crate) request_id: String,
    pub(crate) preview_id: String,
    pub(crate) js: Option<String>,
    pub(crate) deadline: Instant,
    pub(crate) next_probe: Instant,
    pub(crate) probe_id: Option<String>,
    pub(crate) probe_sent_at: Option<Instant>,
}

pub(crate) struct PendingHistoryFallback {
    pub(crate) script: &'static str,
    pub(crate) initial_url: String,
    pub(crate) deadline: Instant,
}

pub(crate) struct CefSessionState {
    pub(crate) project_id: String,
    pub(crate) browser_gen: u64,
    pub(crate) persistent: bool,
    pub(crate) inspect: bool,
    pub(crate) viewport: WebPreviewViewport,
    pub(crate) custom_size: Option<(u32, u32)>,
    pub(crate) device_scale_factor: f32,
    pub(crate) pending_url: Option<String>,
    pub(crate) pending_history_fallback: Option<PendingHistoryFallback>,
    pub(crate) url: String,
    pub(crate) title: String,
    pub(crate) loading: bool,
    pub(crate) can_go_back: bool,
    pub(crate) can_go_forward: bool,
    pub(crate) browser: Option<Browser>,
    pub(crate) context: Option<RequestContext>,
    pub(crate) latest_rgba: Vec<u8>,
    pub(crate) frame_w: u32,
    pub(crate) frame_h: u32,
    pub(crate) frame_dirty: bool,
    pub(crate) full_frame_dirty: bool,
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

impl CefSessionState {
    pub(crate) fn new(project_id: String, viewport: WebPreviewViewport, persistent: bool) -> Self {
        Self {
            project_id,
            browser_gen: 1,
            persistent,
            inspect: false,
            viewport,
            custom_size: None,
            device_scale_factor: 1.0,
            pending_url: None,
            pending_history_fallback: None,
            url: "about:blank".to_string(),
            title: String::new(),
            loading: false,
            can_go_back: false,
            can_go_forward: false,
            browser: None,
            context: None,
            latest_rgba: Vec::new(),
            frame_w: 0,
            frame_h: 0,
            frame_dirty: false,
            full_frame_dirty: true,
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
        same_size
    }
}

pub(crate) struct SharedState {
    pub(crate) emitter: Sender<Option<BrowserEngineEvent>>,
    pub(crate) root_cache_dir: PathBuf,
    pub(crate) fallback_frames_dir: PathBuf,
    pub(crate) sessions: HashMap<String, CefSessionState>,
    pub(crate) ephemeral_contexts: HashMap<String, RequestContext>,
    pub(crate) persistent_contexts: HashMap<String, RequestContext>,
    pub(crate) pending_dom: HashMap<String, PendingDomEntry>,
    pub(crate) pending_waits: Vec<PendingWait>,
    pub(crate) wait_probe_seq: u64,
    pub(crate) wait_probe_results:
        HashMap<String, (bool, Option<serde_json::Value>, Option<String>)>,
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

    pub(crate) fn emit(&self, ev: BrowserEngineEvent) {
        let _ = self.emitter.send(Some(ev));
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

    pub(crate) fn context_for(&mut self, project_id: &str, persistent: bool) -> RequestContext {
        let map = if persistent {
            &mut self.persistent_contexts
        } else {
            &mut self.ephemeral_contexts
        };
        if let Some(ctx) = map.get(project_id) {
            return ctx.clone();
        }
        let ctx = build_request_context(&self.root_cache_dir, project_id, persistent);
        map.insert(project_id.to_string(), ctx.clone());
        ctx
    }

    pub(crate) fn flush_dirty_frame(&mut self, preview_id: &str, force: bool) -> bool {
        let now = Instant::now();
        let fallback_dir = &self.fallback_frames_dir;
        let Some(sess) = self.sessions.get_mut(preview_id) else {
            return false;
        };
        if !sess.frame_dirty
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

        let write_ok = if let Some(writer) = sess.mapped_slots[slot].as_mut() {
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
            let res = if write_slot_partial {
                writer.write_rects(w, h, &sess.latest_rgba, &sess.slot_dirty_rects[slot])
            } else {
                writer.write_full(&sess.latest_rgba)
            };
            if res.is_ok() {
                sess.mapped_slot_dims[slot] = (w, h);
                sess.slot_full_dirty[slot] = false;
                sess.slot_dirty_rects[slot].clear();
                sess.frame_slot = slot;
                Some(writer.path().to_string_lossy().into_owned())
            } else {
                sess.slot_full_dirty[slot] = true;
                sess.slot_dirty_rects[slot].clear();
                None
            }
        } else {
            None
        };

        let frame_ev = if let Some(path) = write_ok {
            BrowserEngineEvent::FrameFile {
                preview_id: preview_id.to_string(),
                width: w,
                height: h,
                path,
                dirty_rects,
            }
        } else {
            let encoded = STANDARD.encode(&sess.latest_rgba);
            BrowserEngineEvent::Frame {
                preview_id: preview_id.to_string(),
                width: w,
                height: h,
                rgba_b64: encoded,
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
            if sess.frame_dirty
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
                    )
                })
            } else {
                None
            }
        });
        if let Some((width, height, path)) = reuse {
            self.emit(BrowserEngineEvent::FrameFile {
                preview_id: preview_id.to_string(),
                width,
                height,
                path,
                dirty_rects: Vec::new(),
            });
            return true;
        }
        if let Some(sess) = self.sessions.get_mut(preview_id) {
            if sess.latest_rgba.is_empty() {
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

fn build_request_context(
    root_cache_dir: &Path,
    project_id: &str,
    persistent: bool,
) -> RequestContext {
    let mut settings = RequestContextSettings::default();
    if persistent {
        let mut hasher = Sha256::new();
        hasher.update(project_id.as_bytes());
        let digest = hasher.finalize();
        let hex: String = digest[..12].iter().map(|b| format!("{b:02x}")).collect();
        let proj_dir = root_cache_dir.join(format!("p_{hex}"));
        let _ = ensure_private_dir(&proj_dir);
        settings.cache_path = cef::CefString::from(proj_dir.to_string_lossy().as_ref());
        settings.persist_session_cookies = 1;
    }
    cef::request_context_create_context(Some(&settings), None)
        .or_else(cef::request_context_get_global_context)
        .expect("Failed to create CEF RequestContext")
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
    use selt_shared::preview_shm::MappedFrameReader;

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
            ephemeral_contexts: HashMap::new(),
            persistent_contexts: HashMap::new(),
            pending_dom: HashMap::new(),
            pending_waits: Vec::new(),
            wait_probe_seq: 0,
            wait_probe_results: HashMap::new(),
            last_input_at: now - Duration::from_secs(30),
            last_paint_at: now - Duration::from_secs(30),
            last_activity_at: now - Duration::from_secs(30),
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

        // Republish when clean reuses active slot 1 with zero copies and no slot flip.
        assert!(shared.republish_current_frame(pid));
        let ev4 = rx.try_recv().unwrap().unwrap();
        match ev4 {
            BrowserEngineEvent::FrameFile {
                path, dirty_rects, ..
            } => {
                assert_eq!(path, path3);
                assert!(dirty_rects.is_empty());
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
}
