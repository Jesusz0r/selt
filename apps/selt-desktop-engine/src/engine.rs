//! Safe-Rust Desktop Computer Use engine orchestrating all 5 breakthroughs:
//! 1. `MenuGraph` Plane-0 native command execution.
//! 2. Tile-gated incremental Fusion Graph (`AX` ∪ `Dirty-Tile ANE OCR` ∪ `IconHash`).
//! 3. 3-Plane zero-interference execution (`MenuGraph` -> `ShadowAx` -> `TargetedPid` -> `MicroLeaseTeleport`).
//! 4. Compiled `DesktopBatch` with local `expect` postconditions, `Wait`, `IfPresent`, `ScrollUntil`, `Assert`.
//! 5. `ProceduralReflex` compilation & self-healing replay + `UiMemory` + Net-Diff `foveated` / `visualUnchanged`.

use std::collections::{HashMap, HashSet, VecDeque};
use std::time::{Duration, Instant};

use selt_computer::{
    CausalSettleConfig, CausalSettleMachine, ComputerBatchAbortReason, ComputerObserveMode,
    DEFAULT_ICON_MAX_HAMMING, DEFAULT_MAGNETIC_SNAP_RADIUS, FoveatedDecision, IconLandmark,
    IntentQuery, IntentResolution, LocatorFingerprint, MagneticSnapResult, MenuGraph,
    MenuResolution, ProceduralReflex, ReflexStep, ReflexStore, ScreenRect, ScreenTextMap,
    SemanticNode, SettleDecision, SettleSignals, TileGrid, UiMemory, compute_gradient_dhash_rgba,
    find_icon_in_region_rgba, heal_locator, magnetic_snap, resolve_intent, resolve_menu_command,
};
use selt_shared::desktop_use::{
    DESKTOP_AX_SCAN_TIMEOUT_MS, DESKTOP_SNAPSHOT_MAX_BYTES, DESKTOP_SNAPSHOT_MAX_NODES,
    DesktopBatchStep, DesktopEngineCommand, DesktopEngineEvent, DesktopExecutionPlane,
    DesktopWindowInfo, check_desktop_app_allowed, validate_desktop_batch_steps,
};
use selt_shared::web_preview::{
    BatchResultEnvelope, PreviewMouseButton, PreviewScrollDirection, build_batch_result_json,
};

use crate::backend::{
    CapturedWindowFrame, DesktopBackend, reconcile_capture_bounds, select_best_window,
};

const MAX_DESKTOP_BATCH_BUDGET_MS: u64 = 20_000;
/// Maximum edge (px) for non-`full_scale` screenshot PNGs; Retina frames downscale to fit.
const SCREENSHOT_PNG_MAX_DIM: u32 = 1568;
static SCREENSHOT_TEMP_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Encodes an RGBA8 crop (logical coordinates scaled to pixels) as a PNG temp file with
/// `0o600` permissions on Unix. Downscales bilinearly to `SCREENSHOT_PNG_MAX_DIM` unless
/// `full_scale`. The caller owns unlinking the returned path after consumption.
fn encode_rgba_crop_to_temp_png(
    rgba: &[u8],
    frame_w: u32,
    frame_h: u32,
    logical_w: u32,
    logical_h: u32,
    crop_logical: Option<ScreenRect>,
    full_scale: bool,
) -> Result<(std::path::PathBuf, u32, u32), String> {
    if frame_w == 0 || frame_h == 0 {
        return Err("desktop screenshot frame is empty".to_string());
    }
    let expected_len = (frame_w as usize)
        .checked_mul(frame_h as usize)
        .and_then(|n| n.checked_mul(4))
        .ok_or_else(|| "desktop screenshot frame dimensions overflow".to_string())?;
    if rgba.len() < expected_len {
        return Err("desktop screenshot frame buffer is truncated".to_string());
    }
    let sx = if logical_w > 0 {
        f64::from(frame_w) / f64::from(logical_w)
    } else {
        1.0
    };
    let sy = if logical_h > 0 {
        f64::from(frame_h) / f64::from(logical_h)
    } else {
        1.0
    };
    let (crop_x, crop_y, crop_w, crop_h) = match crop_logical.filter(|r| !r.is_empty()) {
        Some(r) => {
            let x0 = (f64::from(r.x) * sx).round().clamp(0.0, f64::from(frame_w)) as u32;
            let y0 = (f64::from(r.y) * sy).round().clamp(0.0, f64::from(frame_h)) as u32;
            let x1 = ((f64::from(r.x) + f64::from(r.width)) * sx)
                .round()
                .clamp(0.0, f64::from(frame_w)) as u32;
            let y1 = ((f64::from(r.y) + f64::from(r.height)) * sy)
                .round()
                .clamp(0.0, f64::from(frame_h)) as u32;
            if x1 <= x0 || y1 <= y0 {
                return Err("desktop screenshot crop is outside the frame".to_string());
            }
            (x0, y0, x1 - x0, y1 - y0)
        }
        None => (0, 0, frame_w, frame_h),
    };

    let max_dim = crop_w.max(crop_h);
    let (out_w, out_h) = if !full_scale && max_dim > SCREENSHOT_PNG_MAX_DIM {
        let scale = f64::from(SCREENSHOT_PNG_MAX_DIM) / f64::from(max_dim);
        (
            ((f64::from(crop_w) * scale).round() as u32).max(1),
            ((f64::from(crop_h) * scale).round() as u32).max(1),
        )
    } else {
        (crop_w, crop_h)
    };

    let row_bytes = frame_w as usize * 4;
    let mut out_rgba: Vec<u8> = Vec::with_capacity((out_w as usize) * (out_h as usize) * 4);
    if (out_w, out_h) == (crop_w, crop_h) {
        for row in 0..crop_h {
            let start = ((crop_y + row) as usize) * row_bytes + (crop_x as usize) * 4;
            out_rgba.extend_from_slice(&rgba[start..start + (crop_w as usize) * 4]);
        }
    } else {
        // Bilinear resample of the crop into the capped output size.
        for dy in 0..out_h {
            let src_y = ((f64::from(dy) + 0.5) * f64::from(crop_h) / f64::from(out_h) - 0.5)
                .clamp(0.0, f64::from(crop_h.saturating_sub(1)));
            let y0 = src_y.floor() as u32;
            let y1 = (y0 + 1).min(crop_h - 1);
            let fy = (src_y - f64::from(y0)) as f32;
            for dx in 0..out_w {
                let src_x = ((f64::from(dx) + 0.5) * f64::from(crop_w) / f64::from(out_w) - 0.5)
                    .clamp(0.0, f64::from(crop_w.saturating_sub(1)));
                let x0 = src_x.floor() as u32;
                let x1 = (x0 + 1).min(crop_w - 1);
                let fx = (src_x - f64::from(x0)) as f32;
                let px = |cx: u32, cy: u32| -> [f32; 4] {
                    let idx = (((crop_y + cy) as usize) * row_bytes) + ((crop_x + cx) as usize) * 4;
                    let mut v = [0f32; 4];
                    for (i, slot) in v.iter_mut().enumerate() {
                        *slot = f32::from(rgba[idx + i]);
                    }
                    v
                };
                let (p00, p10, p01, p11) = (px(x0, y0), px(x1, y0), px(x0, y1), px(x1, y1));
                for c in 0..4 {
                    let top = p00[c] + (p10[c] - p00[c]) * fx;
                    let bottom = p01[c] + (p11[c] - p01[c]) * fx;
                    let val = (top + (bottom - top) * fy).round().clamp(0.0, 255.0) as u8;
                    out_rgba.push(val);
                }
            }
        }
    }

    let mut created: Option<(std::path::PathBuf, std::fs::File)> = None;
    for _ in 0..16 {
        let seq = SCREENSHOT_TEMP_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let candidate = std::env::temp_dir().join(format!(
            "selt-desktop-shot-{}-{seq}.png",
            std::process::id()
        ));
        let mut open_opts = std::fs::OpenOptions::new();
        open_opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            open_opts.mode(0o600);
        }
        match open_opts.open(&candidate) {
            Ok(file) => {
                created = Some((candidate, file));
                break;
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => {
                return Err(format!(
                    "failed to create desktop screenshot temp file: {e}"
                ));
            }
        }
    }
    let (path, file) =
        created.ok_or_else(|| "failed to allocate desktop screenshot temp file".to_string())?;
    let mut writer = std::io::BufWriter::new(file);
    let encode_res = (|| -> Result<(), String> {
        use std::io::Write as _;
        let mut encoder = png::Encoder::new(&mut writer, out_w, out_h);
        encoder.set_color(png::ColorType::Rgba);
        encoder.set_depth(png::BitDepth::Eight);
        encoder.set_compression(png::Compression::Fast);
        let mut png_writer = encoder
            .write_header()
            .map_err(|e| format!("failed to encode desktop screenshot PNG: {e}"))?;
        png_writer
            .write_image_data(&out_rgba)
            .map_err(|e| format!("failed to encode desktop screenshot PNG: {e}"))?;
        png_writer
            .finish()
            .map_err(|e| format!("failed to encode desktop screenshot PNG: {e}"))?;
        writer
            .flush()
            .map_err(|e| format!("failed to encode desktop screenshot PNG: {e}"))?;
        Ok(())
    })();
    if let Err(e) = encode_res {
        let _ = std::fs::remove_file(&path);
        return Err(e);
    }
    Ok((path, out_w, out_h))
}

struct DesktopSession {
    window: DesktopWindowInfo,
    /// Exact logical screen rectangle represented by the captured framebuffer (e.g. from
    /// `SCContentFilter.contentRect`), covering composited fullscreen chrome across any display.
    capture_bounds: Option<ScreenRect>,
    tile_grid: TileGrid,
    text_map: ScreenTextMap,
    latest_rgba: Vec<u8>,
    frame_w: u32,
    frame_h: u32,
    created_at: Instant,
    prev_semantics: HashMap<String, (String, String)>,
    last_sheet_present: bool,
    last_ocr_frame_seq: u64,
    ocr_dirty_bbox: Option<ScreenRect>,
    last_ax_warning: Option<String>,
    last_snapshot_nodes: Option<Vec<SemanticNode>>,
    last_snapshot_interactive: bool,
}

impl DesktopSession {
    fn new(window: DesktopWindowInfo) -> Self {
        Self {
            window,
            capture_bounds: None,
            tile_grid: TileGrid::new(),
            text_map: ScreenTextMap::new(),
            latest_rgba: Vec::new(),
            frame_w: 0,
            frame_h: 0,
            created_at: Instant::now(),
            prev_semantics: HashMap::new(),
            last_sheet_present: false,
            last_ocr_frame_seq: 0,
            ocr_dirty_bbox: None,
            last_ax_warning: None,
            last_snapshot_nodes: None,
            last_snapshot_interactive: true,
        }
    }

    fn rebind_window(&mut self, window: DesktopWindowInfo) {
        self.window = window;
        self.capture_bounds = None;
        self.tile_grid = TileGrid::new();
        self.text_map = ScreenTextMap::new();
        self.latest_rgba.clear();
        self.frame_w = 0;
        self.frame_h = 0;
        self.prev_semantics.clear();
        self.last_sheet_present = false;
        self.last_ocr_frame_seq = 0;
        self.ocr_dirty_bbox = None;
        self.last_ax_warning = None;
        self.last_snapshot_nodes = None;
        self.last_snapshot_interactive = true;
    }

    /// Canonical logical screen-space rectangle matching the captured framebuffer, OCR spans,
    /// AX node rects, and pointer dispatch coordinates.
    fn effective_bounds(&self) -> ScreenRect {
        self.capture_bounds.unwrap_or(self.window.bounds)
    }

    fn logical_size(&self) -> (u32, u32) {
        let b = self.effective_bounds();
        (b.width.max(1), b.height.max(1))
    }

    fn scope_key(&self) -> String {
        UiMemory::sanitize_scope(&self.window.bundle_id, &self.window.title)
    }

    fn app_scope(&self) -> String {
        self.window.bundle_id.trim().to_ascii_lowercase()
    }
}

pub struct DesktopEngine<B: DesktopBackend> {
    backend: B,
    sessions: HashMap<String, DesktopSession>,
    menu_cache: HashMap<String, MenuGraph>,
    icon_landmarks: HashMap<String, Vec<IconLandmark>>,
    ui_memory: UiMemory,
    reflexes: ReflexStore,
}

type TargetResolveOk = (SemanticNode, Option<LocatorFingerprint>);
type TargetResolveErr = (ComputerBatchAbortReason, Option<serde_json::Value>, String);

impl<B: DesktopBackend> DesktopEngine<B> {
    pub fn new(backend: B) -> Self {
        Self {
            backend,
            sessions: HashMap::new(),
            menu_cache: HashMap::new(),
            icon_landmarks: HashMap::new(),
            ui_memory: UiMemory::new(),
            reflexes: ReflexStore::new(),
        }
    }

    pub fn backend_name(&self) -> &'static str {
        self.backend.backend_name()
    }

    pub fn capabilities_json(&self) -> serde_json::Value {
        serde_json::json!({
            "menu_graph": true,
            "fused_ax_ocr_icon": true,
            "three_plane_input": true,
            "batch": true,
            "reactive_foveated": true,
            "procedural_reflex": true,
        })
    }

    pub fn handle_command(&mut self, cmd: DesktopEngineCommand) -> DesktopEngineEvent {
        match cmd {
            DesktopEngineCommand::ListWindows { request_id } => match self.backend.list_windows() {
                Ok(wins) => {
                    let allowed: Vec<DesktopWindowInfo> = wins
                        .into_iter()
                        .filter(|w| check_desktop_app_allowed(&w.bundle_id, &w.app_name).is_ok())
                        .collect();
                    ok_event(request_id, serde_json::json!({ "windows": allowed }))
                }
                Err(e) => err_event(request_id, e),
            },
            DesktopEngineCommand::Attach {
                request_id,
                session_id,
                app,
                bundle_id,
                window_id,
            } => self.handle_attach(request_id, session_id, app, bundle_id, window_id),
            DesktopEngineCommand::Detach {
                request_id,
                session_id,
            } => {
                self.sessions.remove(&session_id);
                ok_event(request_id, serde_json::json!({ "detached": true }))
            }
            DesktopEngineCommand::MenuGraph {
                request_id,
                session_id,
                refresh,
            } => self.handle_menu_graph(request_id, &session_id, refresh),
            DesktopEngineCommand::Snapshot {
                request_id,
                session_id,
                interactive,
                compact,
                delta_since_last,
            } => self.handle_snapshot(
                request_id,
                &session_id,
                interactive,
                compact,
                delta_since_last,
            ),
            DesktopEngineCommand::Batch {
                request_id,
                session_id,
                steps,
                observe,
                expected_bundle_id,
                allow_foreground,
                stop_on_app_switch,
                stop_on_sheet,
                abort_on_no_effect,
                save_reflex,
            } => self.handle_batch(
                request_id,
                &session_id,
                steps,
                observe,
                expected_bundle_id.as_deref(),
                allow_foreground,
                stop_on_app_switch,
                stop_on_sheet,
                abort_on_no_effect,
                save_reflex.as_deref(),
            ),
            DesktopEngineCommand::RunReflex {
                request_id,
                session_id,
                name,
                params,
                observe,
            } => self.handle_run_reflex(request_id, &session_id, &name, &params, observe),
            DesktopEngineCommand::Screenshot {
                request_id,
                session_id,
                rect,
            } => self.handle_screenshot(request_id, &session_id, rect),
            DesktopEngineCommand::Shutdown => {
                ok_event(String::new(), serde_json::json!({ "shutdown": true }))
            }
        }
    }

    fn handle_attach(
        &mut self,
        request_id: String,
        session_id: String,
        app: Option<String>,
        bundle_id: Option<String>,
        window_id: Option<u32>,
    ) -> DesktopEngineEvent {
        if let Err(e) = check_desktop_app_allowed(
            bundle_id.as_deref().unwrap_or(""),
            app.as_deref().unwrap_or(""),
        ) {
            return err_event(request_id, e);
        }
        let mut window =
            match self
                .backend
                .find_window(app.as_deref(), bundle_id.as_deref(), window_id)
            {
                Ok(w) => w,
                Err(first_err) if window_id.is_none() && (app.is_some() || bundle_id.is_some()) => {
                    match self
                        .backend
                        .launch_or_activate_app(app.as_deref(), bundle_id.as_deref())
                    {
                        Ok(true) => {
                            let mut found = None;
                            for attempt in 0..16 {
                                if attempt > 0 {
                                    std::thread::sleep(Duration::from_millis(150));
                                }
                                if let Ok(w) = self.backend.find_window(
                                    app.as_deref(),
                                    bundle_id.as_deref(),
                                    None,
                                ) {
                                    found = Some(w);
                                    break;
                                }
                            }
                            match found {
                                Some(w) => w,
                                None => return err_event(request_id, first_err),
                            }
                        }
                        Ok(false) => return err_event(request_id, first_err),
                        Err(e) => return err_event(request_id, e),
                    }
                }
                Err(e) => return err_event(request_id, e),
            };
        if let Err(e) = check_desktop_app_allowed(&window.bundle_id, &window.app_name) {
            return err_event(request_id, e);
        }
        // Bring off-screen or hidden windows to the foreground on attach and wait for any
        // Space-switch slide animation to settle before reading bounds or capturing.
        if (!window.is_on_screen || window.is_minimized)
            && matches!(
                self.backend
                    .launch_or_activate_app(Some(&window.app_name), Some(&window.bundle_id)),
                Ok(true)
            )
        {
            self.backend
                .wait_window_settled(window.pid, window.window_id);
            if let Ok(refreshed) = self.backend.find_window(None, None, Some(window.window_id)) {
                window = refreshed;
            }
        }
        let mut sess = DesktopSession::new(window.clone());
        // Warm initial visual baseline so TileGrid has a clean pre-batch frame and
        // `capture_bounds` reflects the true composited rect (e.g. Immersive Fullscreen).
        let _ = self.refresh_frame(&mut sess, false);
        let mut reported_window = sess.window.clone();
        reported_window.bounds = sess.effective_bounds();
        // Warm MenuGraph in cache once per bundle_id.
        let bid = sess.app_scope();
        if !self.menu_cache.contains_key(&bid)
            && let Ok(graph) = self
                .backend
                .extract_menu_graph(window.pid, &window.bundle_id)
        {
            self.menu_cache.insert(bid, graph);
        }
        let menu_count = self
            .menu_cache
            .get(&sess.app_scope())
            .map_or(0, |g| g.commands.len());
        self.sessions.insert(session_id.clone(), sess);
        ok_event(
            request_id,
            serde_json::json!({
                "sessionId": session_id,
                "window": reported_window,
                "menuCommands": menu_count,
            }),
        )
    }

    fn handle_menu_graph(
        &mut self,
        request_id: String,
        session_id: &str,
        refresh: bool,
    ) -> DesktopEngineEvent {
        let Some((pid, bundle_id, app_scope)) = self
            .sessions
            .get(session_id)
            .map(|s| (s.window.pid, s.window.bundle_id.clone(), s.app_scope()))
        else {
            return err_event(request_id, "Desktop session not found");
        };
        if refresh || !self.menu_cache.contains_key(&app_scope) {
            match self.backend.extract_menu_graph(pid, &bundle_id) {
                Ok(graph) => {
                    self.menu_cache.insert(app_scope.clone(), graph);
                }
                Err(e) => return err_event(request_id, e),
            }
        }
        let graph = self.menu_cache.get(&app_scope).cloned().unwrap_or_default();
        let summary = graph.compact_summary(4096);
        ok_event(
            request_id,
            serde_json::json!({
                "app": bundle_id,
                "count": graph.commands.len(),
                "summary": summary,
            }),
        )
    }

    fn handle_snapshot(
        &mut self,
        request_id: String,
        session_id: &str,
        interactive: bool,
        compact: bool,
        delta_since_last: bool,
    ) -> DesktopEngineEvent {
        let Some(mut sess) = self.sessions.remove(session_id) else {
            return err_event(request_id, "Desktop session not found");
        };
        let res = self.capture_fused_observation(&mut sess, interactive, compact, delta_since_last);
        self.sessions.insert(session_id.to_string(), sess);
        match res {
            Ok(obs) => ok_event(request_id, obs),
            Err(e) => err_event(request_id, e),
        }
    }

    fn handle_screenshot(
        &mut self,
        request_id: String,
        session_id: &str,
        rect: Option<ScreenRect>,
    ) -> DesktopEngineEvent {
        let Some(mut sess) = self.sessions.remove(session_id) else {
            return err_event(request_id, "Desktop session not found");
        };
        let cap_res = self.refresh_frame(&mut sess, false);
        let (lw, lh) = sess.logical_size();
        let (fw, fh) = (sess.frame_w, sess.frame_h);
        let paint_seq = sess.tile_grid.signal_paint_seq();
        let full_scale = rect.is_some();
        let crop = rect.unwrap_or_else(|| ScreenRect::new(0, 0, lw, lh));
        let encoded_res: Result<Option<(std::path::PathBuf, u32, u32)>, String> = if cap_res.is_ok()
        {
            if sess.latest_rgba.is_empty() || fw == 0 || fh == 0 {
                Err("desktop screenshot frame is empty".to_string())
            } else {
                encode_rgba_crop_to_temp_png(
                    &sess.latest_rgba,
                    fw,
                    fh,
                    lw,
                    lh,
                    Some(crop),
                    full_scale,
                )
                .map(Some)
            }
        } else {
            Ok(None)
        };
        self.sessions.insert(session_id.to_string(), sess);
        match cap_res {
            Ok(()) => match encoded_res {
                Ok(encoded) => {
                    let mut obj = serde_json::json!({
                        "logicalWidth": lw,
                        "logicalHeight": lh,
                        "pixelWidth": fw,
                        "pixelHeight": fh,
                        "coordinateSpace": "logical",
                        "rect": crop,
                        "paintSeq": paint_seq,
                    });
                    if let Some((path, enc_w, enc_h)) = encoded {
                        obj["imagePath"] = serde_json::json!(path.to_string_lossy().into_owned());
                        obj["mediaType"] = serde_json::json!("image/png");
                        obj["imageWidth"] = serde_json::json!(enc_w);
                        obj["imageHeight"] = serde_json::json!(enc_h);
                    }
                    ok_event(request_id, obj)
                }
                Err(e) => err_event(request_id, e),
            },
            Err(e) => err_event(request_id, e),
        }
    }

    /// Keeps `sess.window` synchronized with live OS windows.
    ///
    /// - If `follow_new_window` is true and the same app process opened a new substantial window
    ///   (e.g. `Cmd+N` creating "Untitled 2"), rebinds `sess` to it automatically.
    /// - If the attached `window_id` disappeared (e.g. an Open dialog closed after creating a new
    ///   document), rebinds to the best remaining window of the same app.
    ///
    /// Returns `true` when `sess.window` switched to a different `window_id`.
    fn sync_or_rebind_window(
        &mut self,
        sess: &mut DesktopSession,
        known_pid_windows: &mut HashSet<u32>,
        follow_new_window: bool,
    ) -> bool {
        let Ok(windows) = self.backend.list_windows() else {
            return false;
        };
        let pid = sess.window.pid;
        let bundle_lower = sess.window.bundle_id.to_ascii_lowercase();
        let current_wid = sess.window.window_id;

        let same_pid: Vec<DesktopWindowInfo> =
            windows.iter().filter(|w| w.pid == pid).cloned().collect();

        if follow_new_window {
            let newly_opened: Vec<DesktopWindowInfo> = same_pid
                .iter()
                .filter(|w| {
                    w.window_id != current_wid
                        && !known_pid_windows.contains(&w.window_id)
                        && !w.is_minimized
                        && w.bounds.width >= 120
                        && w.bounds.height >= 120
                })
                .cloned()
                .collect();
            if let Some(best_new) = select_best_window(newly_opened) {
                for w in &same_pid {
                    known_pid_windows.insert(w.window_id);
                }
                sess.rebind_window(best_new);
                return true;
            }
        }

        if let Some(existing) = windows.iter().find(|w| w.window_id == current_wid).cloned() {
            let old_bounds = sess.window.bounds;
            if existing.bounds != old_bounds {
                sess.last_snapshot_nodes = None;
            }
            sess.capture_bounds =
                reconcile_capture_bounds(old_bounds, existing.bounds, sess.capture_bounds);
            sess.window = existing;
            for w in &same_pid {
                known_pid_windows.insert(w.window_id);
            }
            return false;
        }

        // Attached window closed (e.g. Open dialog dismissed -> new document window opened).
        let fallback: Vec<DesktopWindowInfo> = if !same_pid.is_empty() {
            same_pid
        } else if !bundle_lower.is_empty() {
            windows
                .into_iter()
                .filter(|w| w.bundle_id.to_ascii_lowercase() == bundle_lower)
                .collect()
        } else {
            Vec::new()
        };
        if let Some(replacement) = select_best_window(fallback) {
            known_pid_windows.insert(replacement.window_id);
            sess.rebind_window(replacement);
            return true;
        }
        false
    }

    /// Ensures an off-screen or non-frontmost window is activated and has finished any
    /// Space-switch animation before reading its `effective_bounds()` for Plane-3 pointer input.
    /// Returns `true` when activation was actually triggered.
    fn sync_before_foreground_pointer(
        &mut self,
        sess: &mut DesktopSession,
        known_pid_windows: &mut HashSet<u32>,
        allow_foreground: bool,
    ) -> bool {
        if !allow_foreground {
            return false;
        }
        let is_front = self
            .backend
            .frontmost_bundle_id()
            .as_deref()
            .is_some_and(|f| f.eq_ignore_ascii_case(&sess.window.bundle_id));
        if sess.window.is_on_screen && is_front {
            return false;
        }
        if matches!(
            self.backend
                .launch_or_activate_app(Some(&sess.window.app_name), Some(&sess.window.bundle_id)),
            Ok(true)
        ) {
            self.backend
                .wait_window_settled(sess.window.pid, sess.window.window_id);
            let _ = self.sync_or_rebind_window(sess, known_pid_windows, false);
            return true;
        }
        false
    }

    /// Multi-step recovery for transient ScreenCaptureKit failures (Space transitions, Chrome
    /// IOSurface reallocation, off-screen/minimized windows when foreground recovery is permitted,
    /// or a closed/replaced window ID).
    fn recover_window_capture(
        &mut self,
        sess: &mut DesktopSession,
        allow_activate_offscreen: bool,
    ) -> Result<CapturedWindowFrame, String> {
        if let Ok(windows) = self.backend.list_windows() {
            if let Some(live) = windows
                .iter()
                .find(|w| w.window_id == sess.window.window_id)
                .cloned()
            {
                let old_bounds = sess.window.bounds;
                if live.bounds != old_bounds {
                    sess.last_snapshot_nodes = None;
                }
                sess.capture_bounds =
                    reconcile_capture_bounds(old_bounds, live.bounds, sess.capture_bounds);
                sess.window = live.clone();
                if allow_activate_offscreen
                    && (!live.is_on_screen || live.is_minimized)
                    && matches!(
                        self.backend
                            .launch_or_activate_app(Some(&live.app_name), Some(&live.bundle_id)),
                        Ok(true)
                    )
                {
                    self.backend.wait_window_settled(live.pid, live.window_id);
                    if let Ok(refreshed) =
                        self.backend.find_window(None, None, Some(live.window_id))
                    {
                        sess.window = refreshed;
                    }
                }
            } else {
                let mut known = HashSet::new();
                if self.sync_or_rebind_window(sess, &mut known, false) {
                    return self.backend.capture_window_rgba(sess.window.window_id);
                }
                return Err(format!(
                    "Attached window {} ({}) is no longer open; call list_windows or attach",
                    sess.window.window_id, sess.window.app_name
                ));
            }
        }

        // First backoff: brief pause covers single-frame compositor / Space-animation glitches.
        std::thread::sleep(Duration::from_millis(120));
        if let Ok(frame) = self.backend.capture_window_rgba(sess.window.window_id) {
            return Ok(frame);
        }

        // Second backoff: passively wait for window settle + longer pause, re-checking for
        // replacement windows before the final ScreenCaptureKit attempt.
        self.backend
            .wait_window_settled(sess.window.pid, sess.window.window_id);
        std::thread::sleep(Duration::from_millis(200));
        if let Ok(windows) = self.backend.list_windows()
            && !windows.iter().any(|w| w.window_id == sess.window.window_id)
        {
            let mut known = HashSet::new();
            if self.sync_or_rebind_window(sess, &mut known, false) {
                return self.backend.capture_window_rgba(sess.window.window_id);
            }
            return Err(format!(
                "Attached window {} ({}) is no longer open; call list_windows or attach",
                sess.window.window_id, sess.window.app_name
            ));
        }
        self.backend.capture_window_rgba(sess.window.window_id)
    }

    /// Captures a new RGBA8 frame into `sess.latest_rgba`, updates `TileGrid`, and when
    /// `run_dirty_ocr` is true, runs Apple Vision ANE OCR **only** on the changed `TileGrid` region!
    fn refresh_frame(
        &mut self,
        sess: &mut DesktopSession,
        run_dirty_ocr: bool,
    ) -> Result<(), String> {
        self.refresh_frame_with_recovery(sess, run_dirty_ocr, false)
    }

    fn refresh_frame_with_recovery(
        &mut self,
        sess: &mut DesktopSession,
        run_dirty_ocr: bool,
        allow_activate_offscreen: bool,
    ) -> Result<(), String> {
        let cap = match self.backend.capture_window_rgba(sess.window.window_id) {
            Ok(frame) => Ok(frame),
            Err(_first_err) => self.recover_window_capture(sess, allow_activate_offscreen),
        };
        let mut full_reset = false;
        match cap {
            Ok(frame) => {
                let prev_effective = sess.effective_bounds();
                if let Some(lb) = frame.logical_bounds {
                    sess.capture_bounds = Some(lb);
                }
                let bounds_changed = sess.effective_bounds() != prev_effective;
                let (fw, fh, rgba) = (frame.width, frame.height, frame.rgba);
                let now_ms = sess.created_at.elapsed().as_millis() as u64;
                let summary = sess.tile_grid.update_rgba(fw, fh, &rgba, &[], now_ms);
                sess.frame_w = fw;
                sess.frame_h = fh;
                sess.latest_rgba = rgba;
                full_reset = summary.full_reset || bounds_changed;
                if bounds_changed {
                    sess.text_map = ScreenTextMap::new();
                    sess.last_ocr_frame_seq = 0;
                    sess.last_snapshot_nodes = None;
                }
                if full_reset && fw > 0 && fh > 0 {
                    sess.ocr_dirty_bbox = Some(ScreenRect::new(0, 0, fw, fh));
                } else if let Some(b) = summary.signal_changed_bbox {
                    sess.ocr_dirty_bbox = union_opt_rect(sess.ocr_dirty_bbox, Some(b));
                }
            }
            Err(err) => {
                // If we already hold a valid frame and caller requested OCR, fall through to run
                // OCR over the cached pixels rather than returning an empty snapshot.
                if !run_dirty_ocr
                    || sess.latest_rgba.is_empty()
                    || sess.frame_w == 0
                    || sess.frame_h == 0
                {
                    return Err(err);
                }
            }
        }

        let (fw, fh) = (sess.frame_w, sess.frame_h);
        if run_dirty_ocr && fw > 0 && fh > 0 {
            let (lw, lh) = sess.logical_size();
            let needs_full_ocr =
                sess.last_ocr_frame_seq == 0 || full_reset || sess.text_map.spans().is_empty();
            let crop_px = if needs_full_ocr {
                sess.ocr_dirty_bbox = None;
                Some(ScreenRect::new(0, 0, fw, fh))
            } else {
                sess.ocr_dirty_bbox
                    .take()
                    .map(|r| r.expand_clamped(24, fw, fh))
            };
            if let Some(crop) = crop_px
                && !crop.is_empty()
                && let Ok(spans) =
                    self.backend
                        .ocr_rgba_region(&sess.latest_rgba, fw, fh, crop, lw, lh)
            {
                let got_spans = !spans.is_empty();
                let sx = (fw as f64 / lw as f64).max(0.01);
                let sy = (fh as f64 / lh as f64).max(0.01);
                let dirty_logical = ScreenRect::new(
                    (f64::from(crop.x) / sx).floor() as i32,
                    (f64::from(crop.y) / sy).floor() as i32,
                    (f64::from(crop.width) / sx).ceil() as u32,
                    (f64::from(crop.height) / sy).ceil() as u32,
                );
                sess.text_map.patch_dirty_region(dirty_logical, spans);
                if got_spans || !sess.text_map.spans().is_empty() {
                    sess.last_ocr_frame_seq = sess.tile_grid.raw_paint_seq();
                }
            }
        }
        Ok(())
    }

    /// Builds the Breakthrough #2 **Fused Surface Graph** (`AX` ∪ `Dirty-Tile ANE OCR` ∪ `IconHash`).
    fn build_fused_nodes(
        &mut self,
        sess: &mut DesktopSession,
        interactive_only: bool,
        include_ocr: bool,
    ) -> Result<(Vec<SemanticNode>, bool), String> {
        let mut ax_error: Option<String> = None;
        let (mut nodes, has_sheet) = match self.backend.scan_ax_nodes(
            sess.window.pid,
            sess.window.window_id,
            sess.effective_bounds(),
            interactive_only,
            DESKTOP_AX_SCAN_TIMEOUT_MS,
        ) {
            Ok(pair) => {
                sess.last_ax_warning = None;
                pair
            }
            // When OCR is requested (e.g. zero-AX surfaces or read-only observation without
            // Accessibility TCC), degrade gracefully to ScreenCaptureKit + Dirty-Tile ANE OCR.
            Err(err) if include_ocr => {
                sess.last_ax_warning = Some(err.clone());
                ax_error = Some(err);
                (Vec::new(), false)
            }
            Err(err) => {
                sess.last_ax_warning = Some(err.clone());
                return Err(err);
            }
        };
        sess.last_sheet_present = has_sheet;

        // If AX has few interactive nodes (zero-AX canvas / Electron / Flutter) or caller
        // explicitly needs OCR text, incrementally patch OCR over dirty tiles only!
        let ax_interactive_count = nodes.iter().filter(|n| n.interactive).count();
        if include_ocr || ax_interactive_count < 2 {
            if let Err(cap_err) = self.refresh_frame(sess, true)
                && let Some(ax_err) = ax_error
            {
                return Err(format!("{ax_err}; OCR fallback also failed: {cap_err}"));
            }
            let ocr_nodes = sess.text_map.to_fused_nodes(&nodes);
            nodes.extend(ocr_nodes);
        }

        // Cold-start baseline seeding so the very first batch can return a compact `ax_delta`!
        if sess.prev_semantics.is_empty() && !nodes.is_empty() {
            sess.prev_semantics = build_semantic_map(&nodes);
        }

        Ok((nodes, has_sheet))
    }

    /// Locates a learned `IconLandmark` in `< 0.5 ms` by searching a `±64 px` neighborhood
    /// around its last known rect first, falling back to full-window search only on miss.
    fn locate_icon_landmark(
        &mut self,
        sess: &DesktopSession,
        icon_label: &str,
    ) -> Option<(IconLandmark, ScreenRect)> {
        let app_scope = sess.app_scope();
        let lm = self
            .icon_landmarks
            .get(&app_scope)?
            .iter()
            .find(|l| l.label.eq_ignore_ascii_case(icon_label))?
            .clone();
        if sess.latest_rgba.is_empty() || sess.frame_w == 0 || sess.frame_h == 0 {
            return None;
        }
        let (lw, lh) = sess.logical_size();
        let sx = (sess.frame_w as f64 / lw as f64).max(0.01);
        let sy = (sess.frame_h as f64 / lh as f64).max(0.01);
        let hint_px = ScreenRect::new(
            (f64::from(lm.last_rect.x) * sx).round() as i32,
            (f64::from(lm.last_rect.y) * sy).round() as i32,
            (f64::from(lm.last_rect.width) * sx).round().max(8.0) as u32,
            (f64::from(lm.last_rect.height) * sy).round().max(8.0) as u32,
        );
        let local_band = hint_px.expand_clamped(64, sess.frame_w, sess.frame_h);
        let found_px = find_icon_in_region_rgba(
            &sess.latest_rgba,
            sess.frame_w,
            sess.frame_h,
            local_band,
            &lm.signature,
            DEFAULT_ICON_MAX_HAMMING,
        )
        .or_else(|| {
            find_icon_in_region_rgba(
                &sess.latest_rgba,
                sess.frame_w,
                sess.frame_h,
                ScreenRect::new(0, 0, sess.frame_w, sess.frame_h),
                &lm.signature,
                DEFAULT_ICON_MAX_HAMMING,
            )
        })
        .map(|(r, _)| r)?;

        let logical_rect = ScreenRect::new(
            (f64::from(found_px.x) / sx).round() as i32,
            (f64::from(found_px.y) / sy).round() as i32,
            (f64::from(found_px.width) / sx).round().max(1.0) as u32,
            (f64::from(found_px.height) / sy).round().max(1.0) as u32,
        );
        if let Some(list) = self.icon_landmarks.get_mut(&app_scope)
            && let Some(slot) = list
                .iter_mut()
                .find(|l| l.label.eq_ignore_ascii_case(icon_label))
        {
            slot.last_rect = logical_rect;
        }
        Some((lm, logical_rect))
    }

    fn capture_fused_observation(
        &mut self,
        sess: &mut DesktopSession,
        interactive: bool,
        _compact: bool,
        delta_since_last: bool,
    ) -> Result<serde_json::Value, String> {
        let (nodes, has_sheet) = self.build_fused_nodes(sess, interactive, false)?;
        sess.last_snapshot_nodes = Some(nodes.clone());
        sess.last_snapshot_interactive = interactive;
        let cur_map = build_semantic_map(&nodes);
        let total = nodes.len().min(DESKTOP_SNAPSHOT_MAX_NODES);

        let mut lines = Vec::with_capacity(total);
        let mut used_bytes = 0usize;
        let mut truncated = nodes.len() > DESKTOP_SNAPSHOT_MAX_NODES;
        for n in nodes.iter().take(DESKTOP_SNAPSHOT_MAX_NODES) {
            let line = format_node_line(n);
            if used_bytes + line.len() + 1 > DESKTOP_SNAPSHOT_MAX_BYTES {
                truncated = true;
                break;
            }
            used_bytes += line.len() + 1;
            lines.push(line);
        }

        let prev = std::mem::replace(&mut sess.prev_semantics, cur_map.clone());
        let mut out = if delta_since_last && !prev.is_empty() {
            let mut added = Vec::new();
            let mut changed = Vec::new();
            let mut removed = Vec::new();
            for (id, (sig, line)) in &cur_map {
                match prev.get(id) {
                    None => added.push(format!("+ {line}")),
                    Some((prev_sig, _)) if prev_sig != sig => changed.push(format!("~ {line}")),
                    _ => {}
                }
            }
            for id in prev.keys() {
                if !cur_map.contains_key(id) {
                    removed.push(format!("- [{id}]"));
                }
            }
            let denom = prev.len().max(cur_map.len()).max(1) as f32;
            let churn = (added.len() + changed.len() + removed.len()) as f32 / denom;
            if churn <= 0.40 {
                let mut delta_lines = Vec::new();
                delta_lines.extend(added.iter().cloned());
                delta_lines.extend(changed.iter().cloned());
                delta_lines.extend(removed.iter().cloned());
                serde_json::json!({
                    "mode": "delta",
                    "delta": if delta_lines.is_empty() { "(no semantic changes)".to_string() } else { delta_lines.join("\n") },
                    "addedCount": added.len(),
                    "removedCount": removed.len(),
                    "changedCount": changed.len(),
                    "total": total,
                    "truncated": truncated,
                    "hasSheet": has_sheet,
                })
            } else {
                serde_json::json!({
                    "mode": "snapshot",
                    "deltaFallback": "high_churn",
                    "snapshot": lines.join("\n"),
                    "total": total,
                    "truncated": truncated,
                    "hasSheet": has_sheet,
                })
            }
        } else {
            serde_json::json!({
                "mode": "snapshot",
                "snapshot": lines.join("\n"),
                "total": total,
                "truncated": truncated,
                "hasSheet": has_sheet,
            })
        };
        if let Some(ref warn) = sess.last_ax_warning {
            out["axWarning"] = serde_json::json!(warn);
        }
        Ok(out)
    }

    fn secure_input_error(&self, kind: &str) -> String {
        match self.backend.secure_input_holder() {
            Some(holder) => format!(
                "SecureInputActive: {kind} blocked (held by {holder}; close any password prompt or disable Secure Keyboard Entry in that app)"
            ),
            None => format!(
                "SecureInputActive: {kind} blocked (a macOS app currently holds Secure Keyboard Entry)"
            ),
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn handle_batch(
        &mut self,
        request_id: String,
        session_id: &str,
        steps: Vec<DesktopBatchStep>,
        observe: ComputerObserveMode,
        expected_bundle_id: Option<&str>,
        allow_foreground: bool,
        stop_on_app_switch: bool,
        stop_on_sheet: bool,
        abort_on_no_effect: bool,
        save_reflex: Option<&str>,
    ) -> DesktopEngineEvent {
        if let Err(e) = validate_desktop_batch_steps(&steps) {
            return err_event(request_id, e);
        }
        let Some(mut sess) = self.sessions.remove(session_id) else {
            return err_event(request_id, "Desktop session not found");
        };
        if let Err(e) = check_desktop_app_allowed(&sess.window.bundle_id, &sess.window.app_name) {
            self.sessions.insert(session_id.to_string(), sess);
            return err_event(request_id, e);
        }
        if let Some(exp) = expected_bundle_id
            && !exp.trim().is_empty()
            && !sess.window.bundle_id.eq_ignore_ascii_case(exp.trim())
        {
            let got = sess.window.bundle_id.clone();
            self.sessions.insert(session_id.to_string(), sess);
            return err_event(
                request_id,
                format!(
                    "{}expected '{}', got '{}'",
                    selt_shared::desktop_use::DESKTOP_APP_MISMATCH_PREFIX,
                    exp,
                    got
                ),
            );
        }

        let started_at = Instant::now();
        let deadline = started_at + Duration::from_millis(MAX_DESKTOP_BATCH_BUDGET_MS);
        let total_steps = steps.len();

        let initial_window_id = sess.window.window_id;
        let mut known_pid_windows: HashSet<u32> = self
            .backend
            .list_windows()
            .unwrap_or_default()
            .into_iter()
            .filter(|w| w.pid == sess.window.pid)
            .map(|w| w.window_id)
            .collect();
        known_pid_windows.insert(initial_window_id);

        // Sync raw window bounds FIRST so moving/resizing across displays invalidates stale
        // `capture_bounds` before `refresh_frame` captures the fresh composited bounds.
        let _ = self.sync_or_rebind_window(&mut sess, &mut known_pid_windows, false);

        // Snapshot pre-batch TileGrid hashes for exact Net-Diff foveation & `visualUnchanged`.
        let _ = self.refresh_frame(&mut sess, false);
        sess.tile_grid.reset_accumulated_bbox();

        let mut queue: VecDeque<(usize, DesktopBatchStep)> =
            steps.into_iter().enumerate().collect();
        let mut step_results: Vec<serde_json::Value> = Vec::with_capacity(total_steps);
        let mut cached_nodes: Option<Vec<SemanticNode>> = sess.last_snapshot_nodes.clone();
        let mut mutated_ui = false;
        let mut aborted_reason: Option<ComputerBatchAbortReason> = None;
        let mut abort_detail: Option<serde_json::Value> = None;
        let mut failed_step: Option<usize> = None;
        let mut error_message: Option<String> = None;
        let mut used_foreground_plane = false;
        let initial_frontmost = self.backend.frontmost_bundle_id();
        let started_frontmost = initial_frontmost
            .as_deref()
            .is_some_and(|f| f.eq_ignore_ascii_case(&sess.window.bundle_id));
        let mut saw_target_frontmost = started_frontmost;
        let mut compiled_reflex_steps: Vec<ReflexStep> = Vec::new();
        let mut fill_slot_counter: usize = 0;
        let mut reflex_param_names: Vec<String> = Vec::new();
        let mut last_clicked_point: Option<(i32, i32)> = None;

        while let Some((step_idx, step)) = queue.pop_front() {
            if Instant::now() >= deadline {
                aborted_reason = Some(ComputerBatchAbortReason::Timeout);
                failed_step = Some(step_idx);
                error_message = Some("Desktop batch budget exceeded".into());
                break;
            }

            // Refresh window title/bounds and follow new/replacement windows opened mid-batch
            // (e.g. `Cmd+N` creating a new document or dismissing an Open dialog).
            if self.sync_or_rebind_window(&mut sess, &mut known_pid_windows, true) {
                cached_nodes = None;
            }
            if let Err(err) =
                check_desktop_app_allowed(&sess.window.bundle_id, &sess.window.app_name)
            {
                aborted_reason = Some(ComputerBatchAbortReason::CrossOriginNavigation);
                failed_step = Some(step_idx);
                error_message = Some(err);
                break;
            }
            if let Some(exp) = expected_bundle_id
                && !exp.trim().is_empty()
                && !sess.window.bundle_id.eq_ignore_ascii_case(exp.trim())
            {
                aborted_reason = Some(ComputerBatchAbortReason::CrossOriginNavigation);
                failed_step = Some(step_idx);
                error_message = Some(format!(
                    "Target window switched bundle_id to '{}'",
                    sess.window.bundle_id
                ));
                break;
            }

            let pre_paint_seq = sess.tile_grid.signal_paint_seq();
            let pre_sheet = sess.last_sheet_present;
            let pre_title = sess.window.title.clone();
            let step_expect = step.expect().cloned();
            let action_name = step.action_name();
            let has_more = !queue.is_empty();

            match step {
                DesktopBatchStep::LearnIcon { label, rect } => {
                    let _ = self.refresh_frame(&mut sess, false);
                    let (lw, lh) = sess.logical_size();
                    let sx = (sess.frame_w as f64 / lw as f64).max(0.01);
                    let sy = (sess.frame_h as f64 / lh as f64).max(0.01);
                    let px_rect = ScreenRect::new(
                        (f64::from(rect.x) * sx).round() as i32,
                        (f64::from(rect.y) * sy).round() as i32,
                        (f64::from(rect.width) * sx).round().max(8.0) as u32,
                        (f64::from(rect.height) * sy).round().max(8.0) as u32,
                    );
                    match compute_gradient_dhash_rgba(
                        &sess.latest_rgba,
                        sess.frame_w,
                        sess.frame_h,
                        px_rect,
                    ) {
                        Some(sig) => {
                            let app_scope = sess.app_scope();
                            let entry = self.icon_landmarks.entry(app_scope).or_default();
                            entry.retain(|l| !l.label.eq_ignore_ascii_case(&label));
                            entry.push(IconLandmark {
                                id: format!("i{:x}", sig.hash & 0xffff),
                                label: label.clone(),
                                role: "button".into(),
                                signature: sig,
                                last_rect: rect,
                            });
                            cached_nodes = None;
                            step_results.push(serde_json::json!({
                                "index": step_idx,
                                "action": "learn_icon",
                                "ok": true,
                                "label": label,
                            }));
                        }
                        None => {
                            let msg =
                                format!("Could not compute icon hash for '{label}' (flat region)");
                            step_results.push(serde_json::json!({
                                "index": step_idx,
                                "action": "learn_icon",
                                "ok": false,
                                "error": msg,
                            }));
                            aborted_reason = Some(ComputerBatchAbortReason::StepFailed);
                            failed_step = Some(step_idx);
                            error_message = Some(msg);
                            break;
                        }
                    }
                    continue;
                }
                DesktopBatchStep::Command {
                    command,
                    menu,
                    shortcut,
                    ..
                } => {
                    let app_scope = sess.app_scope();
                    if !self.menu_cache.contains_key(&app_scope) {
                        match self
                            .backend
                            .extract_menu_graph(sess.window.pid, &sess.window.bundle_id)
                        {
                            Ok(g) => {
                                self.menu_cache.insert(app_scope.clone(), g);
                            }
                            Err(err) => {
                                aborted_reason = Some(ComputerBatchAbortReason::StepFailed);
                                failed_step = Some(step_idx);
                                error_message = Some(err.clone());
                                step_results.push(serde_json::json!({
                                    "index": step_idx,
                                    "action": "command",
                                    "ok": false,
                                    "error": err,
                                }));
                                break;
                            }
                        }
                    }
                    let q = selt_computer::MenuQuery {
                        command,
                        menu,
                        shortcut,
                    };
                    let graph = self.menu_cache.get(&app_scope).cloned().unwrap_or_default();
                    match resolve_menu_command(&graph, &q) {
                        MenuResolution::Resolved { candidate, .. } => {
                            if let Err(err) = self.backend.invoke_menu_command(
                                sess.window.pid,
                                &candidate.command.ax_index_path,
                            ) {
                                aborted_reason = Some(ComputerBatchAbortReason::StepFailed);
                                failed_step = Some(step_idx);
                                error_message = Some(err.clone());
                                step_results.push(serde_json::json!({
                                    "index": step_idx,
                                    "action": "command",
                                    "ok": false,
                                    "error": err,
                                }));
                                break;
                            }
                            compiled_reflex_steps.push(ReflexStep::MenuCommand { query: q });
                            mutated_ui = true;
                            cached_nodes = None;
                            let _ = self.settle_step(&mut sess, pre_paint_seq, has_more, false);
                            step_results.push(serde_json::json!({
                                "index": step_idx,
                                "action": "command",
                                "ok": true,
                                "plane": DesktopExecutionPlane::MenuGraph,
                                "matched": candidate.command.full_path(),
                            }));
                        }
                        MenuResolution::Ambiguous { candidates } => {
                            let msg = format!(
                                "Ambiguous menu command matched {} items",
                                candidates.len()
                            );
                            aborted_reason = Some(ComputerBatchAbortReason::AmbiguousTarget);
                            abort_detail = Some(serde_json::json!({ "candidates": candidates }));
                            failed_step = Some(step_idx);
                            error_message = Some(msg);
                            break;
                        }
                        MenuResolution::NotFound => {
                            let msg = format!("Menu command '{}' not found", q.command);
                            aborted_reason = Some(ComputerBatchAbortReason::StepFailed);
                            failed_step = Some(step_idx);
                            error_message = Some(msg);
                            break;
                        }
                    }
                }
                DesktopBatchStep::IfPresent {
                    selector,
                    intent,
                    text,
                    then,
                } => {
                    let needs_ocr = text.is_some();
                    let interactive_only = selector.is_none() || sess.last_snapshot_interactive;
                    let nodes = match self.ensure_nodes(
                        &mut sess,
                        &mut cached_nodes,
                        interactive_only,
                        needs_ocr,
                    ) {
                        Ok(n) => n,
                        Err(e) => {
                            aborted_reason = Some(ComputerBatchAbortReason::StepFailed);
                            failed_step = Some(step_idx);
                            error_message = Some(e);
                            break;
                        }
                    };
                    let mut matched = true;
                    if let Some(ref q) = intent {
                        matched &=
                            matches!(resolve_intent(&nodes, q), IntentResolution::Resolved { .. });
                    }
                    if let Some(ref sel) = selector {
                        matched &= selector_matches(&nodes, sel);
                    }
                    if let Some(ref txt) = text {
                        matched &= text_matches(&nodes, &sess.text_map, txt);
                    }
                    step_results.push(serde_json::json!({
                        "index": step_idx,
                        "action": "if_present",
                        "ok": true,
                        "matched": matched,
                    }));
                    if matched {
                        for sub in then.into_iter().rev() {
                            queue.push_front((step_idx, sub));
                        }
                    }
                    continue;
                }
                DesktopBatchStep::ScrollUntil {
                    selector,
                    intent,
                    text,
                    direction,
                    amount,
                    max_scrolls,
                } => {
                    let limit = max_scrolls.unwrap_or(8).clamp(1, 12);
                    let dir = direction.unwrap_or(PreviewScrollDirection::Down);
                    let amt = amount.unwrap_or(500);
                    let mut found = false;
                    for _ in 0..=limit {
                        cached_nodes = None;
                        let nodes = match self.build_fused_nodes(&mut sess, true, text.is_some()) {
                            Ok((n, _)) => n,
                            Err(e) => {
                                error_message = Some(e);
                                break;
                            }
                        };
                        let mut ok_here = true;
                        if let Some(ref q) = intent {
                            ok_here &= matches!(
                                resolve_intent(&nodes, q),
                                IntentResolution::Resolved { .. }
                            );
                        }
                        if let Some(ref sel) = selector {
                            ok_here &= selector_matches(&nodes, sel);
                        }
                        if let Some(ref txt) = text {
                            ok_here &= text_matches(&nodes, &sess.text_map, txt);
                        }
                        if ok_here {
                            cached_nodes = Some(nodes);
                            found = true;
                            break;
                        }
                        if self.sync_before_foreground_pointer(
                            &mut sess,
                            &mut known_pid_windows,
                            allow_foreground,
                        ) {
                            used_foreground_plane = true;
                        }
                        mutated_ui = true;
                        if let Ok(plane) = self.backend.ax_scroll(
                            sess.window.pid,
                            sess.window.window_id,
                            sess.effective_bounds(),
                            dir,
                            amt,
                            allow_foreground,
                        ) && plane == DesktopExecutionPlane::MicroLeaseTeleport
                        {
                            used_foreground_plane = true;
                        }
                        let _ = self.refresh_frame(&mut sess, text.is_some());
                    }
                    if found {
                        step_results.push(serde_json::json!({
                            "index": step_idx,
                            "action": "scroll_until",
                            "ok": true,
                            "found": true,
                        }));
                    } else {
                        let msg = error_message.take().unwrap_or_else(|| {
                            "scroll_until exhausted max_scrolls without finding target".into()
                        });
                        aborted_reason = Some(ComputerBatchAbortReason::StepFailed);
                        failed_step = Some(step_idx);
                        error_message = Some(msg);
                        break;
                    }
                    continue;
                }
                DesktopBatchStep::Assert {
                    selector,
                    intent,
                    text,
                    title_contains,
                    absent,
                } => {
                    let interactive_only = selector.is_none() || sess.last_snapshot_interactive;
                    let nodes = match self.ensure_nodes(
                        &mut sess,
                        &mut cached_nodes,
                        interactive_only,
                        text.is_some(),
                    ) {
                        Ok(n) => n,
                        Err(e) => {
                            aborted_reason = Some(ComputerBatchAbortReason::StepFailed);
                            failed_step = Some(step_idx);
                            error_message = Some(e);
                            break;
                        }
                    };
                    let mut present = true;
                    if let Some(ref q) = intent {
                        present &= match resolve_intent(&nodes, q) {
                            IntentResolution::Resolved { .. } => true,
                            IntentResolution::Ambiguous { .. } => absent,
                            IntentResolution::NotFound => false,
                        };
                    }
                    if let Some(ref sel) = selector {
                        present &= selector_matches(&nodes, sel);
                    }
                    if let Some(ref txt) = text {
                        present &= text_matches(&nodes, &sess.text_map, txt);
                    }
                    if let Some(ref sub) = title_contains {
                        present &= sess
                            .window
                            .title
                            .to_ascii_lowercase()
                            .contains(&sub.to_ascii_lowercase());
                    }
                    let passed = if absent { !present } else { present };
                    if passed {
                        step_results.push(serde_json::json!({
                            "index": step_idx,
                            "action": "assert",
                            "ok": true,
                        }));
                    } else {
                        aborted_reason = Some(ComputerBatchAbortReason::AssertionFailed);
                        failed_step = Some(step_idx);
                        error_message = Some("Desktop assertion failed".into());
                        break;
                    }
                    continue;
                }
                DesktopBatchStep::Wait {
                    ms,
                    text_contains,
                    title_contains,
                    visual_stable_ms,
                    timeout_ms,
                } => {
                    let has_cond = text_contains.is_some()
                        || title_contains.is_some()
                        || visual_stable_ms.is_some();
                    if !has_cond {
                        if let Some(delay) = ms {
                            std::thread::sleep(Duration::from_millis(delay.min(5_000)));
                        }
                        let _ = self.refresh_frame(&mut sess, false);
                        step_results.push(serde_json::json!({
                            "index": step_idx,
                            "action": "wait",
                            "ok": true,
                        }));
                        continue;
                    }
                    let cap = Duration::from_millis(timeout_ms.unwrap_or(8_000).min(15_000));
                    let wait_deadline = (Instant::now() + cap).min(deadline);
                    let mut last_change = Instant::now();
                    let mut last_seq = sess.tile_grid.signal_paint_seq();
                    let mut satisfied = false;
                    while Instant::now() < wait_deadline {
                        let _ = self.refresh_frame(&mut sess, text_contains.is_some());
                        if let Ok(win) =
                            self.backend
                                .find_window(None, None, Some(sess.window.window_id))
                        {
                            sess.window = win;
                        }
                        let cur_seq = sess.tile_grid.signal_paint_seq();
                        if cur_seq != last_seq {
                            last_seq = cur_seq;
                            last_change = Instant::now();
                        }
                        let mut ok_now = true;
                        if let Some(ref needle) = text_contains {
                            let ax_hit = self
                                .build_fused_nodes(&mut sess, false, true)
                                .map(|(n, _)| text_matches(&n, &sess.text_map, needle))
                                .unwrap_or(false);
                            ok_now &= ax_hit || sess.text_map.contains_text(needle);
                        }
                        if let Some(ref title_sub) = title_contains {
                            ok_now &= sess
                                .window
                                .title
                                .to_ascii_lowercase()
                                .contains(&title_sub.to_ascii_lowercase());
                        }
                        if let Some(stable) = visual_stable_ms {
                            ok_now &= last_change.elapsed().as_millis() as u64 >= stable;
                        }
                        if ok_now {
                            satisfied = true;
                            break;
                        }
                        std::thread::sleep(Duration::from_millis(25));
                    }
                    cached_nodes = None;
                    if satisfied {
                        // Store only non-PII structural title assertions in compiled reflexes.
                        if title_contains.is_some() {
                            compiled_reflex_steps.push(ReflexStep::Expect {
                                text_contains: None,
                                title_contains,
                                visual_changed: false,
                            });
                        }
                        step_results.push(serde_json::json!({
                            "index": step_idx,
                            "action": "wait",
                            "ok": true,
                        }));
                    } else {
                        aborted_reason = Some(ComputerBatchAbortReason::Timeout);
                        failed_step = Some(step_idx);
                        error_message = Some("Timed out waiting for desktop condition".into());
                        break;
                    }
                    continue;
                }
                DesktopBatchStep::Click {
                    selector,
                    intent,
                    icon,
                    x,
                    y,
                    button,
                    clicks,
                    snap,
                    ..
                } => {
                    let btn = button.unwrap_or(PreviewMouseButton::Left);
                    let click_count = clicks.unwrap_or(1).clamp(1, 3);
                    let plane = if let Some(icon_label) = icon {
                        // Breakthrough #2: 64-bit theme-invariant IconHash click (< 0.5 ms)!
                        let _ = self.refresh_frame(&mut sess, false);
                        let Some((lm, logical_rect)) =
                            self.locate_icon_landmark(&sess, &icon_label)
                        else {
                            aborted_reason = Some(ComputerBatchAbortReason::StepFailed);
                            failed_step = Some(step_idx);
                            error_message = Some(format!(
                                "Icon '{icon_label}' not found on screen (learn_icon first if new)"
                            ));
                            break;
                        };
                        let (lx, ly) = logical_rect.center();
                        last_clicked_point = Some((lx, ly));
                        compiled_reflex_steps.push(ReflexStep::IconClick {
                            label: icon_label,
                            signature: lm.signature,
                        });
                        if self.sync_before_foreground_pointer(
                            &mut sess,
                            &mut known_pid_windows,
                            allow_foreground,
                        ) {
                            used_foreground_plane = true;
                        }
                        match self.backend.post_targeted_click(
                            sess.window.pid,
                            sess.effective_bounds(),
                            lx,
                            ly,
                            btn,
                            click_count,
                            allow_foreground,
                        ) {
                            Ok(p) => p,
                            Err(e) => {
                                aborted_reason = Some(ComputerBatchAbortReason::StepFailed);
                                failed_step = Some(step_idx);
                                error_message = Some(e);
                                break;
                            }
                        }
                    } else if let (Some(px), Some(py)) = (x, y) {
                        let (lw, lh) = sess.logical_size();
                        if px < 0 || py < 0 || px >= lw as i32 || py >= lh as i32 {
                            aborted_reason = Some(ComputerBatchAbortReason::StepFailed);
                            failed_step = Some(step_idx);
                            error_message = Some(format!(
                                "Click coordinate ({px}, {py}) is outside logical window bounds {lw}x{lh} (use logicalWidth/logicalHeight, not Retina imageWidth/imageHeight)"
                            ));
                            break;
                        }
                        let (fx, fy) = if snap != Some(false) {
                            let nodes = self
                                .ensure_nodes(&mut sess, &mut cached_nodes, true, false)
                                .unwrap_or_default();
                            match magnetic_snap(&nodes, px, py, DEFAULT_MAGNETIC_SNAP_RADIUS) {
                                MagneticSnapResult::Snapped {
                                    target_x, target_y, ..
                                } => (target_x, target_y),
                                MagneticSnapResult::Ambiguous {
                                    candidates,
                                    union_bbox,
                                } => {
                                    aborted_reason =
                                        Some(ComputerBatchAbortReason::AmbiguousTarget);
                                    abort_detail = Some(serde_json::json!({
                                        "candidates": candidates,
                                        "unionBbox": union_bbox,
                                    }));
                                    failed_step = Some(step_idx);
                                    error_message = Some("Ambiguous desktop click point".into());
                                    break;
                                }
                                MagneticSnapResult::RawPoint { x, y } => (x, y),
                            }
                        } else {
                            (px, py)
                        };
                        last_clicked_point = Some((fx, fy));
                        if self.sync_before_foreground_pointer(
                            &mut sess,
                            &mut known_pid_windows,
                            allow_foreground,
                        ) {
                            used_foreground_plane = true;
                        }
                        match self.backend.post_targeted_click(
                            sess.window.pid,
                            sess.effective_bounds(),
                            fx,
                            fy,
                            btn,
                            click_count,
                            allow_foreground,
                        ) {
                            Ok(p) => p,
                            Err(e) => {
                                aborted_reason = Some(ComputerBatchAbortReason::StepFailed);
                                failed_step = Some(step_idx);
                                error_message = Some(e);
                                break;
                            }
                        }
                    } else {
                        // Resolve selector or IntentQuery over Fused Surface Graph + UiMemory!
                        match self.resolve_desktop_target(
                            &mut sess,
                            &mut cached_nodes,
                            selector.as_deref(),
                            intent.as_ref(),
                        ) {
                            Ok((node, used_fp)) => {
                                let (cx, cy) = node.rect.center();
                                last_clicked_point = Some((cx, cy));
                                if let Some(ref q) = intent {
                                    compiled_reflex_steps.push(ReflexStep::IntentAction {
                                        action: "click".into(),
                                        intent: q.clone(),
                                        param_slot: None,
                                        fingerprint: used_fp.clone(),
                                    });
                                }
                                // Plane 1: Try background Shadow-AX `AXPress` first when left single-click on AX node!
                                let is_ax_node = node.selector.starts_with("ax:");
                                let shadow_ok = btn == PreviewMouseButton::Left
                                    && click_count == 1
                                    && is_ax_node
                                    && self
                                        .backend
                                        .ax_press(
                                            sess.window.pid,
                                            sess.window.window_id,
                                            &node.selector,
                                        )
                                        .unwrap_or(false);
                                if shadow_ok {
                                    if let (Some(q), Some(fp)) = (intent.as_ref(), used_fp) {
                                        let sc = sess.scope_key();
                                        self.ui_memory.remember_intent(&sc, q, &node.selector, fp);
                                    }
                                    DesktopExecutionPlane::ShadowAx
                                } else {
                                    if self.sync_before_foreground_pointer(
                                        &mut sess,
                                        &mut known_pid_windows,
                                        allow_foreground,
                                    ) {
                                        used_foreground_plane = true;
                                    }
                                    match self.backend.post_targeted_click(
                                        sess.window.pid,
                                        sess.effective_bounds(),
                                        cx,
                                        cy,
                                        btn,
                                        click_count,
                                        allow_foreground,
                                    ) {
                                        Ok(p) => {
                                            if let (Some(q), Some(fp)) = (intent.as_ref(), used_fp)
                                            {
                                                let sc = sess.scope_key();
                                                self.ui_memory.remember_intent(
                                                    &sc,
                                                    q,
                                                    &node.selector,
                                                    fp,
                                                );
                                            }
                                            p
                                        }
                                        Err(e) => {
                                            aborted_reason =
                                                Some(ComputerBatchAbortReason::StepFailed);
                                            failed_step = Some(step_idx);
                                            error_message = Some(e);
                                            break;
                                        }
                                    }
                                }
                            }
                            Err((reason, detail, msg)) => {
                                aborted_reason = Some(reason);
                                abort_detail = detail;
                                failed_step = Some(step_idx);
                                error_message = Some(msg);
                                break;
                            }
                        }
                    };
                    if plane == DesktopExecutionPlane::MicroLeaseTeleport {
                        used_foreground_plane = true;
                    }
                    mutated_ui = true;
                    cached_nodes = None;
                    let _ = self.settle_step(&mut sess, pre_paint_seq, has_more, false);
                    step_results.push(serde_json::json!({
                        "index": step_idx,
                        "action": "click",
                        "ok": true,
                        "plane": plane,
                    }));
                }
                DesktopBatchStep::Fill {
                    selector,
                    intent,
                    text,
                    ..
                } => {
                    if self.backend.is_secure_input_enabled() {
                        aborted_reason = Some(ComputerBatchAbortReason::StepFailed);
                        failed_step = Some(step_idx);
                        error_message = Some(self.secure_input_error("keyboard/fill"));
                        break;
                    }
                    match self.resolve_desktop_target(
                        &mut sess,
                        &mut cached_nodes,
                        selector.as_deref(),
                        intent.as_ref(),
                    ) {
                        Ok((node, used_fp)) => {
                            let is_ax_node = node.selector.starts_with("ax:");
                            let shadow_ok = is_ax_node
                                && self
                                    .backend
                                    .ax_set_value(
                                        sess.window.pid,
                                        sess.window.window_id,
                                        &node.selector,
                                        &text,
                                    )
                                    .unwrap_or(false);
                            let plane = if shadow_ok {
                                DesktopExecutionPlane::ShadowAx
                            } else {
                                let (cx, cy) = node.rect.center();
                                if self.sync_before_foreground_pointer(
                                    &mut sess,
                                    &mut known_pid_windows,
                                    allow_foreground,
                                ) {
                                    used_foreground_plane = true;
                                }
                                let p1 = self.backend.post_targeted_click(
                                    sess.window.pid,
                                    sess.effective_bounds(),
                                    cx,
                                    cy,
                                    PreviewMouseButton::Left,
                                    1,
                                    allow_foreground,
                                );
                                let p2 = self.backend.post_targeted_text(
                                    sess.window.pid,
                                    &text,
                                    allow_foreground,
                                );
                                match (p1, p2) {
                                    (Ok(a), Ok(b)) => {
                                        if a == DesktopExecutionPlane::MicroLeaseTeleport
                                            || b == DesktopExecutionPlane::MicroLeaseTeleport
                                        {
                                            DesktopExecutionPlane::MicroLeaseTeleport
                                        } else {
                                            DesktopExecutionPlane::TargetedPid
                                        }
                                    }
                                    (Err(e), _) | (_, Err(e)) => {
                                        aborted_reason = Some(ComputerBatchAbortReason::StepFailed);
                                        failed_step = Some(step_idx);
                                        error_message = Some(e);
                                        break;
                                    }
                                }
                            };
                            if plane == DesktopExecutionPlane::MicroLeaseTeleport {
                                used_foreground_plane = true;
                            }
                            mutated_ui = true;
                            if let (Some(q), Some(fp)) = (intent.as_ref(), used_fp.clone()) {
                                let sc = sess.scope_key();
                                self.ui_memory.remember_intent(&sc, q, &node.selector, fp);
                                let slot = format!("arg_{fill_slot_counter}");
                                fill_slot_counter += 1;
                                reflex_param_names.push(slot.clone());
                                compiled_reflex_steps.push(ReflexStep::IntentAction {
                                    action: "fill".into(),
                                    intent: q.clone(),
                                    param_slot: Some(slot),
                                    fingerprint: used_fp,
                                });
                            }
                            let _ = self.settle_step(&mut sess, pre_paint_seq, has_more, true);
                            step_results.push(serde_json::json!({
                                "index": step_idx,
                                "action": "fill",
                                "ok": true,
                                "plane": plane,
                            }));
                        }
                        Err((reason, detail, msg)) => {
                            aborted_reason = Some(reason);
                            abort_detail = detail;
                            failed_step = Some(step_idx);
                            error_message = Some(msg);
                            break;
                        }
                    }
                }
                DesktopBatchStep::Type {
                    selector,
                    intent,
                    text,
                    ..
                } => {
                    if self.backend.is_secure_input_enabled() {
                        aborted_reason = Some(ComputerBatchAbortReason::StepFailed);
                        failed_step = Some(step_idx);
                        error_message = Some(self.secure_input_error("keyboard input"));
                        break;
                    }
                    if selector.is_some() || intent.is_some() {
                        match self.resolve_desktop_target(
                            &mut sess,
                            &mut cached_nodes,
                            selector.as_deref(),
                            intent.as_ref(),
                        ) {
                            Ok((node, _)) => {
                                let (cx, cy) = node.rect.center();
                                if self.sync_before_foreground_pointer(
                                    &mut sess,
                                    &mut known_pid_windows,
                                    allow_foreground,
                                ) {
                                    used_foreground_plane = true;
                                }
                                match self.backend.post_targeted_click(
                                    sess.window.pid,
                                    sess.effective_bounds(),
                                    cx,
                                    cy,
                                    PreviewMouseButton::Left,
                                    1,
                                    allow_foreground,
                                ) {
                                    Ok(DesktopExecutionPlane::MicroLeaseTeleport) => {
                                        used_foreground_plane = true;
                                    }
                                    Ok(_) => {}
                                    Err(e) => {
                                        aborted_reason = Some(ComputerBatchAbortReason::StepFailed);
                                        failed_step = Some(step_idx);
                                        error_message = Some(e);
                                        break;
                                    }
                                }
                            }
                            Err((reason, detail, msg)) => {
                                aborted_reason = Some(reason);
                                abort_detail = detail;
                                failed_step = Some(step_idx);
                                error_message = Some(msg);
                                break;
                            }
                        }
                    }
                    match self
                        .backend
                        .post_targeted_text(sess.window.pid, &text, allow_foreground)
                    {
                        Ok(plane) => {
                            if plane == DesktopExecutionPlane::MicroLeaseTeleport {
                                used_foreground_plane = true;
                            }
                            mutated_ui = true;
                            let _ = self.settle_step(&mut sess, pre_paint_seq, has_more, true);
                            step_results.push(serde_json::json!({
                                "index": step_idx,
                                "action": "type",
                                "ok": true,
                                "plane": plane,
                            }));
                        }
                        Err(e) => {
                            aborted_reason = Some(ComputerBatchAbortReason::StepFailed);
                            failed_step = Some(step_idx);
                            error_message = Some(e);
                            break;
                        }
                    }
                }
                DesktopBatchStep::Press {
                    key,
                    selector,
                    intent,
                    ..
                } => {
                    if self.backend.is_secure_input_enabled() {
                        aborted_reason = Some(ComputerBatchAbortReason::StepFailed);
                        failed_step = Some(step_idx);
                        error_message = Some(self.secure_input_error("key press"));
                        break;
                    }
                    if selector.is_some() || intent.is_some() {
                        match self.resolve_desktop_target(
                            &mut sess,
                            &mut cached_nodes,
                            selector.as_deref(),
                            intent.as_ref(),
                        ) {
                            Ok((node, _)) => {
                                let (cx, cy) = node.rect.center();
                                if self.sync_before_foreground_pointer(
                                    &mut sess,
                                    &mut known_pid_windows,
                                    allow_foreground,
                                ) {
                                    used_foreground_plane = true;
                                }
                                match self.backend.post_targeted_click(
                                    sess.window.pid,
                                    sess.effective_bounds(),
                                    cx,
                                    cy,
                                    PreviewMouseButton::Left,
                                    1,
                                    allow_foreground,
                                ) {
                                    Ok(DesktopExecutionPlane::MicroLeaseTeleport) => {
                                        used_foreground_plane = true;
                                    }
                                    Ok(_) => {}
                                    Err(e) => {
                                        aborted_reason = Some(ComputerBatchAbortReason::StepFailed);
                                        failed_step = Some(step_idx);
                                        error_message = Some(e);
                                        break;
                                    }
                                }
                            }
                            Err((reason, detail, msg)) => {
                                aborted_reason = Some(reason);
                                abort_detail = detail;
                                failed_step = Some(step_idx);
                                error_message = Some(msg);
                                break;
                            }
                        }
                    }
                    match self
                        .backend
                        .post_targeted_key(sess.window.pid, &key, allow_foreground)
                    {
                        Ok(plane) => {
                            if plane == DesktopExecutionPlane::MicroLeaseTeleport {
                                used_foreground_plane = true;
                            }
                            mutated_ui = true;
                            cached_nodes = None;
                            let _ = self.settle_step(&mut sess, pre_paint_seq, has_more, false);
                            step_results.push(serde_json::json!({
                                "index": step_idx,
                                "action": "press",
                                "ok": true,
                                "plane": plane,
                            }));
                        }
                        Err(e) => {
                            aborted_reason = Some(ComputerBatchAbortReason::StepFailed);
                            failed_step = Some(step_idx);
                            error_message = Some(e);
                            break;
                        }
                    }
                }
                DesktopBatchStep::Scroll {
                    direction, amount, ..
                } => {
                    let dir = direction.unwrap_or(PreviewScrollDirection::Down);
                    let amt = amount.unwrap_or(400);
                    if self.sync_before_foreground_pointer(
                        &mut sess,
                        &mut known_pid_windows,
                        allow_foreground,
                    ) {
                        used_foreground_plane = true;
                    }
                    match self.backend.ax_scroll(
                        sess.window.pid,
                        sess.window.window_id,
                        sess.effective_bounds(),
                        dir,
                        amt,
                        allow_foreground,
                    ) {
                        Ok(plane) => {
                            if plane == DesktopExecutionPlane::MicroLeaseTeleport {
                                used_foreground_plane = true;
                            }
                            mutated_ui = true;
                            cached_nodes = None;
                            let _ = self.settle_step(&mut sess, pre_paint_seq, has_more, true);
                            step_results.push(serde_json::json!({
                                "index": step_idx,
                                "action": "scroll",
                                "ok": true,
                                "plane": plane,
                            }));
                        }
                        Err(e) => {
                            aborted_reason = Some(ComputerBatchAbortReason::StepFailed);
                            failed_step = Some(step_idx);
                            error_message = Some(e);
                            break;
                        }
                    }
                }
                DesktopBatchStep::Drag {
                    from_x,
                    from_y,
                    to_x,
                    to_y,
                    steps: drag_steps,
                    ..
                } => {
                    if self.sync_before_foreground_pointer(
                        &mut sess,
                        &mut known_pid_windows,
                        allow_foreground,
                    ) {
                        used_foreground_plane = true;
                    }
                    match self.backend.post_drag(
                        sess.window.pid,
                        sess.effective_bounds(),
                        from_x,
                        from_y,
                        to_x,
                        to_y,
                        drag_steps.unwrap_or(10).clamp(2, 30),
                        allow_foreground,
                    ) {
                        Ok(plane) => {
                            if plane == DesktopExecutionPlane::MicroLeaseTeleport {
                                used_foreground_plane = true;
                            }
                            mutated_ui = true;
                            cached_nodes = None;
                            let _ = self.settle_step(&mut sess, pre_paint_seq, has_more, false);
                            step_results.push(serde_json::json!({
                                "index": step_idx,
                                "action": "drag",
                                "ok": true,
                                "plane": plane,
                            }));
                        }
                        Err(e) => {
                            aborted_reason = Some(ComputerBatchAbortReason::StepFailed);
                            failed_step = Some(step_idx);
                            error_message = Some(e);
                            break;
                        }
                    }
                }
            }

            // Breakthrough #4: Local `< 5 ms` postcondition (`expect`) + sheet/no-effect guards!
            let post_paint_seq = sess.tile_grid.signal_paint_seq();
            let visual_changed = post_paint_seq > pre_paint_seq;
            if let Some(exp) = step_expect {
                let mut exp_ok = true;
                let mut exp_err = String::new();
                if let Some(want_vis) = exp.visual_changed
                    && visual_changed != want_vis
                {
                    exp_ok = false;
                    exp_err = format!(
                        "Postcondition failed: expected visual_changed={want_vis}, got {visual_changed}"
                    );
                }
                if exp_ok && let Some(ref title_sub) = exp.title_contains {
                    if let Ok(win) =
                        self.backend
                            .find_window(None, None, Some(sess.window.window_id))
                    {
                        sess.window = win;
                    }
                    if !sess
                        .window
                        .title
                        .to_ascii_lowercase()
                        .contains(&title_sub.to_ascii_lowercase())
                    {
                        exp_ok = false;
                        exp_err = format!(
                            "Postcondition failed: title '{}' missing '{}'",
                            sess.window.title, title_sub
                        );
                    }
                }
                if exp_ok && (exp.sheet_opened.is_some() || exp.text_contains.is_some()) {
                    let (nodes, has_sheet) = self
                        .build_fused_nodes(&mut sess, false, exp.text_contains.is_some())
                        .unwrap_or_default();
                    if let Some(want_sheet) = exp.sheet_opened
                        && has_sheet != want_sheet
                    {
                        exp_ok = false;
                        exp_err = format!(
                            "Postcondition failed: expected sheet_opened={want_sheet}, got {has_sheet}"
                        );
                    }
                    if exp_ok
                        && let Some(ref txt) = exp.text_contains
                        && !text_matches(&nodes, &sess.text_map, txt)
                    {
                        exp_ok = false;
                        exp_err = format!("Postcondition failed: text '{txt}' not observed");
                    }
                }
                if !exp_ok {
                    aborted_reason = Some(ComputerBatchAbortReason::AssertionFailed);
                    failed_step = Some(step_idx);
                    error_message = Some(exp_err);
                    if let Some((cx, cy)) = last_clicked_point {
                        let (lw, lh) = sess.logical_size();
                        let local_box =
                            ScreenRect::new(cx - 120, cy - 80, 240, 160).expand_clamped(0, lw, lh);
                        abort_detail = Some(serde_json::json!({ "unionBbox": local_box }));
                    }
                    break;
                }
            }

            if stop_on_sheet && !pre_sheet && sess.last_sheet_present && !queue.is_empty() {
                aborted_reason = Some(ComputerBatchAbortReason::Dialog);
                abort_detail = Some(serde_json::json!({ "sheetOpened": true }));
                break;
            }
            if let Some(front) = self.backend.frontmost_bundle_id() {
                if front.eq_ignore_ascii_case(&sess.window.bundle_id) {
                    saw_target_frontmost = true;
                } else if stop_on_app_switch
                    && !queue.is_empty()
                    && used_foreground_plane
                    && pre_title == sess.window.title
                {
                    // Ignore the pre-batch host app (e.g. Selt) if target focus hasn't settled yet;
                    // abort immediately if focus leaves the target after activation or jumps to a
                    // different third-party application.
                    let is_pre_batch_host = !saw_target_frontmost
                        && initial_frontmost
                            .as_deref()
                            .is_some_and(|init| init.eq_ignore_ascii_case(&front));
                    if !is_pre_batch_host {
                        aborted_reason = Some(ComputerBatchAbortReason::Navigation);
                        abort_detail = Some(serde_json::json!({ "frontmost": front }));
                        break;
                    }
                }
            }
            if abort_on_no_effect
                && !visual_changed
                && !matches!(action_name, "fill" | "type")
                && !queue.is_empty()
            {
                aborted_reason = Some(ComputerBatchAbortReason::NoEffect);
                abort_detail = Some(serde_json::json!({ "stepIndex": step_idx }));
                break;
            }
        }

        // Breakthrough #5: Save verified flow as a zero-PII ProceduralReflex if requested!
        let saved_reflex_id = if aborted_reason.is_none()
            && let Some(rname) = save_reflex
            && !compiled_reflex_steps.is_empty()
        {
            self.reflexes
                .save_reflex(&sess.app_scope(), rname, compiled_reflex_steps)
        } else {
            None
        };

        // Re-check for newly opened/replaced windows from the final step before capturing.
        let _ = self.sync_or_rebind_window(&mut sess, &mut known_pid_windows, true);

        // Final observation (semantic ax_delta + Net-Diff foveated crop + `visualUnchanged`).
        let final_frame_res = self.refresh_frame_with_recovery(&mut sess, false, allow_foreground);
        let final_frame_ok = final_frame_res.is_ok();
        let (lw, lh) = sess.logical_size();
        let net_decision = sess.tile_grid.plan_net_foveated_crop(lw, lh);
        let foveated_crop = if aborted_reason == Some(ComputerBatchAbortReason::AmbiguousTarget)
            || aborted_reason == Some(ComputerBatchAbortReason::AssertionFailed)
        {
            abort_detail
                .as_ref()
                .and_then(|d| d.get("unionBbox"))
                .and_then(|v| serde_json::from_value::<ScreenRect>(v.clone()).ok())
                .filter(|r| !r.is_empty())
        } else if observe.wants_foveated() && final_frame_ok {
            match net_decision {
                FoveatedDecision::Crop(r) => Some(r),
                FoveatedDecision::Unchanged | FoveatedDecision::FullViewport => None,
            }
        } else {
            None
        };
        let visual_unchanged = final_frame_ok
            && sess.frame_w > 0
            && sess.frame_h > 0
            && observe.wants_foveated()
            && foveated_crop.is_none()
            && matches!(net_decision, FoveatedDecision::Unchanged);

        let semantic_obs = if observe.wants_semantic() {
            let delta = matches!(
                observe,
                ComputerObserveMode::Delta | ComputerObserveMode::Foveated
            );
            self.capture_fused_observation(&mut sess, true, true, delta)
                .ok()
        } else {
            if mutated_ui {
                sess.last_snapshot_nodes = None;
            }
            None
        };

        let mut payload = build_batch_result_json(BatchResultEnvelope {
            steps: &step_results,
            total: total_steps,
            aborted_reason,
            abort_detail: abort_detail.as_ref(),
            failed_step,
            error_message: error_message.as_deref(),
            url: &sess.window.bundle_id,
            title: &sess.window.title,
            observe,
            observe_data: semantic_obs.as_ref(),
            observe_error: None,
            changed_bbox: match net_decision {
                FoveatedDecision::Crop(r) => Some(r),
                _ => None,
            },
            foveated_crop,
            visual_unchanged,
            elapsed_ms: started_at.elapsed().as_millis() as u64,
        });
        let focus_stolen = used_foreground_plane && !started_frontmost;
        payload["focusStolen"] = serde_json::json!(focus_stolen);
        if used_foreground_plane {
            payload["usedForeground"] = serde_json::json!(true);
        }
        if sess.window.window_id != initial_window_id {
            payload["reboundWindow"] = serde_json::json!({
                "windowId": sess.window.window_id,
                "title": sess.window.title,
                "bounds": sess.effective_bounds(),
            });
        }
        if observe.wants_foveated() || observe.wants_screenshot() || foveated_crop.is_some() {
            payload["logicalWidth"] = serde_json::json!(lw);
            payload["logicalHeight"] = serde_json::json!(lh);
            payload["coordinateSpace"] = serde_json::json!("logical");
        }
        if let Some(rid) = saved_reflex_id {
            payload["savedReflex"] = serde_json::json!(rid);
            if !reflex_param_names.is_empty() {
                payload["reflexParams"] = serde_json::json!(reflex_param_names);
            }
        }
        let wants_ambiguous_crop = matches!(
            aborted_reason,
            Some(
                ComputerBatchAbortReason::AmbiguousTarget
                    | ComputerBatchAbortReason::AssertionFailed
            )
        ) && foveated_crop.is_some();
        if let Err(ref cap_err) = final_frame_res
            && (observe.wants_screenshot() || wants_ambiguous_crop)
        {
            payload["screenshotError"] = serde_json::json!(cap_err);
        }
        if ((observe.wants_screenshot() && !visual_unchanged) || wants_ambiguous_crop)
            && final_frame_ok
            && !sess.latest_rgba.is_empty()
            && sess.frame_w > 0
            && sess.frame_h > 0
        {
            let (crop_opt, full_scale) =
                if (observe.wants_foveated() || wants_ambiguous_crop) && foveated_crop.is_some() {
                    (foveated_crop, true)
                } else {
                    (None, false)
                };
            // Ambiguous/assertion crops encode even when observe does not want a
            // full screenshot; a plain screenshot request uses the full frame.
            if crop_opt.is_some() || observe.wants_screenshot() {
                match encode_rgba_crop_to_temp_png(
                    &sess.latest_rgba,
                    sess.frame_w,
                    sess.frame_h,
                    lw,
                    lh,
                    crop_opt,
                    full_scale,
                ) {
                    Ok((path, enc_w, enc_h)) => {
                        payload["imagePath"] =
                            serde_json::json!(path.to_string_lossy().into_owned());
                        payload["mediaType"] = serde_json::json!("image/png");
                        payload["imageWidth"] = serde_json::json!(enc_w);
                        payload["imageHeight"] = serde_json::json!(enc_h);
                    }
                    Err(e) => {
                        payload["screenshotError"] = serde_json::json!(e);
                    }
                }
            }
        }

        self.sessions.insert(session_id.to_string(), sess);
        ok_event(request_id, payload)
    }

    fn handle_run_reflex(
        &mut self,
        request_id: String,
        session_id: &str,
        name: &str,
        params: &HashMap<String, String>,
        observe: ComputerObserveMode,
    ) -> DesktopEngineEvent {
        let Some(app_scope) = self.sessions.get(session_id).map(DesktopSession::app_scope) else {
            return err_event(request_id, "Desktop session not found");
        };
        let Some(reflex) = self.reflexes.lookup(&app_scope, name).cloned() else {
            return err_event(
                request_id,
                format!("No compiled reflex '{name}' for '{app_scope}'"),
            );
        };
        let steps = match expand_reflex_steps(&reflex, params) {
            Ok(s) => s,
            Err(e) => return err_event(request_id, e),
        };
        let ev = self.handle_batch(
            request_id,
            session_id,
            steps,
            observe,
            Some(&app_scope),
            false,
            true,
            false,
            false,
            None,
        );
        let succeeded = matches!(
            &ev,
            DesktopEngineEvent::Result { ok: true, data: Some(d), .. }
                if d.get("completed").and_then(|v| v.as_bool()).unwrap_or(false)
        );
        self.reflexes.record_outcome(&app_scope, name, succeeded);
        ev
    }

    fn ensure_nodes(
        &mut self,
        sess: &mut DesktopSession,
        cached: &mut Option<Vec<SemanticNode>>,
        interactive_only: bool,
        include_ocr: bool,
    ) -> Result<Vec<SemanticNode>, String> {
        if !include_ocr && let Some(nodes) = cached.as_ref() {
            return Ok(nodes.clone());
        }
        let (nodes, _) = self.build_fused_nodes(sess, interactive_only, include_ocr)?;
        *cached = Some(nodes.clone());
        Ok(nodes)
    }

    fn resolve_desktop_target(
        &mut self,
        sess: &mut DesktopSession,
        cached: &mut Option<Vec<SemanticNode>>,
        selector: Option<&str>,
        intent: Option<&IntentQuery>,
    ) -> Result<TargetResolveOk, TargetResolveErr> {
        let (lw, lh) = sess.logical_size();
        // Fast path 0: if a selector matches the cached snapshot from `desktop:snapshot` (or a
        // prior step in this batch), resolve it directly so `@dN`/`@ocrN` refs never shift when
        // the prior snapshot used `interactive: false`.
        if let Some(sel) = selector {
            if let Some(nodes) = cached.as_ref()
                && let Some(found) = nodes
                    .iter()
                    .find(|n| n.ref_id == sel || n.selector == sel)
                    .cloned()
            {
                return Ok((found, None));
            }
            if cached.is_some() {
                *cached = None;
            }
        }

        // Fast path 1: check `UiMemory` remembered AX selector before even scanning if cache is cold!
        let sc = sess.scope_key();
        let mem_hint = intent.and_then(|q| self.ui_memory.lookup_intent(&sc, q).cloned());

        let interactive_only = selector.is_none() || sess.last_snapshot_interactive;
        let want_ocr = selector.is_some_and(|s| s.starts_with("@ocr") || s.starts_with("ocr:"));
        let nodes = match self.ensure_nodes(sess, cached, interactive_only, want_ocr) {
            Ok(n) => n,
            Err(_) => self
                .ensure_nodes(sess, cached, interactive_only, true)
                .map_err(|e| (ComputerBatchAbortReason::StepFailed, None, e))?,
        };

        if let Some(sel) = selector {
            if let Some(found) = nodes
                .iter()
                .find(|n| n.ref_id == sel || n.selector == sel)
                .cloned()
            {
                return Ok((found, None));
            }
            if !want_ocr
                && let Ok(with_ocr) = self.ensure_nodes(sess, cached, interactive_only, true)
                && let Some(found) = with_ocr
                    .into_iter()
                    .find(|n| n.ref_id == sel || n.selector == sel)
            {
                return Ok((found, None));
            }
            return Err((
                ComputerBatchAbortReason::StepFailed,
                None,
                format!("Desktop target '{sel}' not found"),
            ));
        }

        let Some(query) = intent else {
            return Err((
                ComputerBatchAbortReason::StepFailed,
                None,
                "Missing selector or intent".into(),
            ));
        };

        // Try direct resolution on current Fused Graph.
        match resolve_intent(&nodes, query) {
            IntentResolution::Resolved { candidate, .. } => {
                let fp = LocatorFingerprint::from_node(&candidate.node, lw, lh);
                return Ok((candidate.node, Some(fp)));
            }
            IntentResolution::Ambiguous {
                candidates,
                union_bbox,
            } => {
                return Err((
                    ComputerBatchAbortReason::AmbiguousTarget,
                    Some(serde_json::json!({
                        "candidates": candidates,
                        "unionBbox": union_bbox,
                    })),
                    format!(
                        "Ambiguous desktop intent matched {} targets",
                        candidates.len()
                    ),
                ));
            }
            IntentResolution::NotFound => {}
        }

        // Fast path 2: Self-heal via `UiMemory` structural `LocatorFingerprint`!
        if let Some(ref remembered) = mem_hint
            && let Some((healed, _score)) = heal_locator(&remembered.fingerprint, &nodes, lw, lh)
        {
            let fp = LocatorFingerprint::from_node(healed, lw, lh);
            return Ok((healed.clone(), Some(fp)));
        }

        // Fast path 2b: Check learned `IconLandmark` by intent name (`< 0.5 ms` local band)!
        if let Some(want_name) = query.name.as_deref().or(query.text.as_deref())
            && let Some((lm, logical_rect)) = self.locate_icon_landmark(sess, want_name)
        {
            let (cx, cy) = logical_rect.center();
            let icon_node = SemanticNode {
                ref_id: format!("@icon:{}", lm.id),
                role: lm.role,
                tag: "icon".into(),
                name: lm.label.clone(),
                text: lm.label,
                selector: format!("icon:{cx},{cy}"),
                rect: logical_rect,
                interactive: true,
                disabled: false,
                ancestor_text: String::new(),
            };
            let fp = LocatorFingerprint::from_node(&icon_node, lw, lh);
            return Ok((icon_node, Some(fp)));
        }

        // Fast path 3: Trigger Dirty-Tile Apple Vision ANE OCR fallback for zero-AX custom views!
        let ocr_nodes = self
            .ensure_nodes(sess, cached, true, true)
            .map_err(|e| (ComputerBatchAbortReason::StepFailed, None, e))?;
        match resolve_intent(&ocr_nodes, query) {
            IntentResolution::Resolved { candidate, .. } => {
                let fp = LocatorFingerprint::from_node(&candidate.node, lw, lh);
                Ok((candidate.node, Some(fp)))
            }
            IntentResolution::Ambiguous {
                candidates,
                union_bbox,
            } => Err((
                ComputerBatchAbortReason::AmbiguousTarget,
                Some(serde_json::json!({
                    "candidates": candidates,
                    "unionBbox": union_bbox,
                })),
                format!(
                    "Ambiguous desktop OCR intent matched {} targets",
                    candidates.len()
                ),
            )),
            IntentResolution::NotFound => Err((
                ComputerBatchAbortReason::StepFailed,
                None,
                format!("Desktop intent target not found ({:?})", query.name),
            )),
        }
    }

    fn settle_step(
        &mut self,
        sess: &mut DesktopSession,
        pre_paint_seq: u64,
        has_more: bool,
        is_fast_write: bool,
    ) -> Result<(), String> {
        let cfg = if is_fast_write && has_more {
            CausalSettleConfig {
                ack_window_ms: 0,
                quiet_ms: 4,
                max_ms: 80,
                animation_cap_ms: 60,
                navigation_max_ms: 200,
            }
        } else if has_more {
            CausalSettleConfig {
                ack_window_ms: 24,
                quiet_ms: 16,
                max_ms: 300,
                animation_cap_ms: 160,
                navigation_max_ms: 500,
            }
        } else {
            CausalSettleConfig {
                ack_window_ms: 32,
                quiet_ms: 20,
                max_ms: 400,
                animation_cap_ms: 180,
                navigation_max_ms: 600,
            }
        };
        let mut machine = CausalSettleMachine::new(cfg, 0, 1_000, pre_paint_seq, 0);
        let t0 = Instant::now();
        loop {
            let _ = self.refresh_frame(sess, false);
            let now_ms = t0.elapsed().as_millis() as u64;
            let dec = machine.tick(SettleSignals {
                now_ms,
                loading: false,
                in_flight_requests: 0,
                signal_paint_seq: sess.tile_grid.signal_paint_seq(),
                raw_paint_seq: sess.tile_grid.raw_paint_seq(),
                net_seq: 0,
                navigated: false,
                dialog_or_popup: false,
            });
            match dec {
                SettleDecision::Settled(_) => return Ok(()),
                SettleDecision::Pending { next_poll_ms } => {
                    std::thread::sleep(Duration::from_millis(next_poll_ms.clamp(4, 16)));
                }
            }
        }
    }
}

fn union_opt_rect(a: Option<ScreenRect>, b: Option<ScreenRect>) -> Option<ScreenRect> {
    match (a, b) {
        (None, r) | (r, None) => r,
        (Some(ra), Some(rb)) => {
            if ra.is_empty() {
                return Some(rb);
            }
            if rb.is_empty() {
                return Some(ra);
            }
            let min_x = ra.x.min(rb.x);
            let min_y = ra.y.min(rb.y);
            let max_x = (ra.x + ra.width as i32).max(rb.x + rb.width as i32);
            let max_y = (ra.y + ra.height as i32).max(rb.y + rb.height as i32);
            Some(ScreenRect::new(
                min_x,
                min_y,
                (max_x - min_x).max(0) as u32,
                (max_y - min_y).max(0) as u32,
            ))
        }
    }
}

fn expand_reflex_steps(
    reflex: &ProceduralReflex,
    params: &HashMap<String, String>,
) -> Result<Vec<DesktopBatchStep>, String> {
    let mut out = Vec::with_capacity(reflex.steps.len());
    for step in &reflex.steps {
        match step {
            ReflexStep::MenuCommand { query } => out.push(DesktopBatchStep::Command {
                command: query.command.clone(),
                menu: query.menu.clone(),
                shortcut: query.shortcut.clone(),
                expect: None,
            }),
            ReflexStep::IntentAction {
                action,
                intent,
                param_slot,
                ..
            } => match action.as_str() {
                "click" => out.push(DesktopBatchStep::Click {
                    selector: None,
                    intent: Some(intent.clone()),
                    icon: None,
                    x: None,
                    y: None,
                    button: None,
                    clicks: None,
                    snap: None,
                    expect: None,
                }),
                "fill" => {
                    let val = match param_slot.as_deref() {
                        Some(slot) => params.get(slot).cloned().ok_or_else(|| {
                            format!("Reflex '{}' requires parameter '{slot}'", reflex.name)
                        })?,
                        None => String::new(),
                    };
                    out.push(DesktopBatchStep::Fill {
                        selector: None,
                        intent: Some(intent.clone()),
                        text: val,
                        expect: None,
                    });
                }
                _ => {}
            },
            ReflexStep::IconClick { label, .. } => out.push(DesktopBatchStep::Click {
                selector: None,
                intent: None,
                icon: Some(label.clone()),
                x: None,
                y: None,
                button: None,
                clicks: None,
                snap: None,
                expect: None,
            }),
            ReflexStep::Expect {
                text_contains,
                title_contains,
                ..
            } => out.push(DesktopBatchStep::Assert {
                selector: None,
                intent: None,
                text: text_contains.clone(),
                title_contains: title_contains.clone(),
                absent: false,
            }),
        }
    }
    Ok(out)
}

fn format_node_line(n: &SemanticNode) -> String {
    let mut s = format!("[{}] {} \"{}\"", n.ref_id, n.role, n.name);
    if n.disabled {
        s.push_str(" [disabled]");
    }
    if !n.text.is_empty() && n.text != n.name {
        s.push_str(" = \"");
        s.push_str(&n.text);
        s.push('"');
    }
    s
}

fn build_semantic_map(nodes: &[SemanticNode]) -> HashMap<String, (String, String)> {
    let mut map = HashMap::with_capacity(nodes.len());
    for n in nodes.iter().take(DESKTOP_SNAPSHOT_MAX_NODES) {
        let sig = format!("{}\0{}\0{}\0{}", n.role, n.name, n.text, n.disabled);
        map.insert(n.ref_id.clone(), (sig, format_node_line(n)));
    }
    map
}

fn selector_matches(nodes: &[SemanticNode], selector: &str) -> bool {
    let s = selector.trim();
    !s.is_empty() && nodes.iter().any(|n| n.ref_id == s || n.selector == s)
}

fn text_matches(nodes: &[SemanticNode], text_map: &ScreenTextMap, needle: &str) -> bool {
    let q = needle.trim().to_ascii_lowercase();
    if q.is_empty() {
        return false;
    }
    text_map.contains_text(&q)
        || nodes.iter().any(|n| {
            n.name.to_ascii_lowercase().contains(&q)
                || n.text.to_ascii_lowercase().contains(&q)
                || n.ancestor_text.to_ascii_lowercase().contains(&q)
        })
}

fn ok_event(request_id: String, data: serde_json::Value) -> DesktopEngineEvent {
    DesktopEngineEvent::Result {
        request_id,
        ok: true,
        data: Some(data),
        error: None,
    }
}

fn err_event(request_id: String, msg: impl Into<String>) -> DesktopEngineEvent {
    DesktopEngineEvent::Result {
        request_id,
        ok: false,
        data: None,
        error: Some(msg.into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn solid_rgba(w: u32, h: u32) -> Vec<u8> {
        vec![200u8; (w * h * 4) as usize]
    }

    fn png_ihdr_dims(path: &std::path::Path) -> (u32, u32) {
        let bytes = std::fs::read(path).unwrap();
        assert!(bytes.starts_with(b"\x89PNG\r\n\x1a\n"), "PNG signature");
        assert_eq!(&bytes[12..16], b"IHDR");
        let w = u32::from_be_bytes(bytes[16..20].try_into().unwrap());
        let h = u32::from_be_bytes(bytes[20..24].try_into().unwrap());
        (w, h)
    }

    #[test]
    fn encode_crop_respects_retina_scale_and_writes_png() {
        // 2x Retina: 8x6 px frame for a 4x3 logical window; crop (1,1,2,1) logical -> 4x2 px.
        let rgba = solid_rgba(8, 6);
        let (path, w, h) = encode_rgba_crop_to_temp_png(
            &rgba,
            8,
            6,
            4,
            3,
            Some(ScreenRect::new(1, 1, 2, 1)),
            true,
        )
        .unwrap();
        assert_eq!((w, h), (4, 2));
        assert_eq!(png_ihdr_dims(&path), (4, 2));
        std::fs::remove_file(&path).unwrap();

        // No crop -> full frame.
        let (path, w, h) = encode_rgba_crop_to_temp_png(&rgba, 8, 6, 4, 3, None, false).unwrap();
        assert_eq!((w, h), (8, 6));
        assert_eq!(png_ihdr_dims(&path), (8, 6));
        std::fs::remove_file(&path).unwrap();
    }

    #[test]
    fn encode_downscales_to_max_dim_unless_full_scale() {
        let rgba = solid_rgba(2000, 40);
        let (path, w, h) =
            encode_rgba_crop_to_temp_png(&rgba, 2000, 40, 2000, 40, None, false).unwrap();
        assert_eq!(w, SCREENSHOT_PNG_MAX_DIM);
        assert_eq!(h, 31);
        assert_eq!(png_ihdr_dims(&path), (w, h));
        std::fs::remove_file(&path).unwrap();

        let (path, w, h) =
            encode_rgba_crop_to_temp_png(&rgba, 2000, 40, 2000, 40, None, true).unwrap();
        assert_eq!((w, h), (2000, 40));
        std::fs::remove_file(&path).unwrap();
    }

    #[test]
    fn encode_rejects_empty_and_truncated_frames() {
        assert!(encode_rgba_crop_to_temp_png(&[], 0, 0, 0, 0, None, false).is_err());
        assert!(encode_rgba_crop_to_temp_png(&[0u8; 4], 2, 2, 2, 2, None, false).is_err());
        let rgba = solid_rgba(4, 4);
        assert!(
            encode_rgba_crop_to_temp_png(
                &rgba,
                4,
                4,
                4,
                4,
                Some(ScreenRect::new(100, 100, 10, 10)),
                true,
            )
            .is_err()
        );
    }
}
