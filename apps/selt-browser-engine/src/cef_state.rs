//! Shared browser state, per-project `RequestContext` cache, and stdout event emitter.

#![cfg(feature = "cef")]

use std::collections::HashMap;
use std::io::{self, BufWriter, Write};
use std::path::{Path, PathBuf};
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
    pub(crate) hover_js_url: Option<String>,
    pub(crate) last_frame_sent: Instant,
    pub(crate) closed: bool,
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
}

pub(crate) struct SharedState {
    pub(crate) emitter: Sender<Option<BrowserEngineEvent>>,
    pub(crate) root_cache_dir: PathBuf,
    pub(crate) sessions: HashMap<String, CefSessionState>,
    pub(crate) ephemeral_contexts: HashMap<String, RequestContext>,
    pub(crate) persistent_contexts: HashMap<String, RequestContext>,
    pub(crate) pending_dom: HashMap<String, PendingDomEntry>,
    pub(crate) pending_waits: Vec<PendingWait>,
    pub(crate) wait_probe_seq: u64,
    pub(crate) wait_probe_results:
        HashMap<String, (bool, Option<serde_json::Value>, Option<String>)>,
    pub(crate) last_input_at: Instant,
}

impl SharedState {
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
        let frames_dir = self.root_cache_dir.join("frames");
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
        let dirty_px: u64 = sess
            .pending_dirty_rects
            .iter()
            .map(|&[_, _, rw, rh]| (rw as u64).saturating_mul(rh as u64))
            .sum();
        let cur_slot = sess.frame_slot;
        let use_partial = !sess.full_frame_dirty
            && !sess.pending_dirty_rects.is_empty()
            && sess.mapped_slots[cur_slot].is_some()
            && sess.mapped_slot_dims[cur_slot] == (w, h)
            && total_px > 0
            && dirty_px.saturating_mul(100) < total_px.saturating_mul(40);
        let dirty_rects = if use_partial {
            std::mem::take(&mut sess.pending_dirty_rects)
        } else {
            sess.pending_dirty_rects.clear();
            Vec::new()
        };
        sess.full_frame_dirty = false;

        let slot = if use_partial {
            cur_slot
        } else {
            let next = cur_slot ^ 1;
            sess.frame_slot = next;
            next
        };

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
            let frame_path = frames_dir.join(format!("frame-{safe_id}-{slot}.rgba"));
            if let Ok(writer) = MappedFrameWriter::open(frame_path, sess.latest_rgba.len()) {
                sess.mapped_slots[slot] = Some(writer);
            }
        }

        let write_ok = if let Some(writer) = sess.mapped_slots[slot].as_mut() {
            let res = if use_partial {
                writer.write_rects(w, h, &sess.latest_rgba, &dirty_rects)
            } else {
                writer.write_full(&sess.latest_rgba)
            };
            if res.is_ok() {
                sess.mapped_slot_dims[slot] = (w, h);
                Some(writer.path().to_string_lossy().into_owned())
            } else {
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
        let _ = std::fs::create_dir_all(&proj_dir);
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
