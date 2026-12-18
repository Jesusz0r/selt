//! Off-UI-thread background workers for Palette searches, file listing,
//! Explorer tree scanning, debounced draft fsyncs, Session Search,
//! Session Retention, and long-running Web Preview agent RPCs.
//!
//! Keeps Rune UI frames at 60–120 Hz while allowing headless Rune tests
//! (`bg_wake == None`) to stay deterministic and synchronous.

use std::collections::{BTreeSet, HashSet, VecDeque};
use std::path::PathBuf;
use std::sync::{Arc, mpsc};

use selt_runtime::cli_server::CliControlResponse;
use selt_runtime::drafts::DraftStore;
use selt_runtime::preview::{PreviewSession, WebPreviewManager};
use selt_runtime::search::{ContentMatch, content_search, list_project_files};
use selt_runtime::secret_vault::SecretRedactor;
use selt_runtime::session_retention::{RetentionPolicy, RetentionReport, SessionRetentionOwner};
use selt_runtime::session_search::{SessionHit, search_sessions};
use selt_runtime::workspace::{TreeNode, scan_tree};
use selt_shared::web_preview::{PreviewAgentRequest, PreviewAgentResponse, PreviewGetProperty};

pub(crate) enum BgSearchResult {
    ProjectFiles {
        generation: u64,
        root: PathBuf,
        files: Vec<String>,
    },
    Content {
        generation: u64,
        result: Result<Vec<ContentMatch>, String>,
    },
    Sessions {
        generation: u64,
        hits: Vec<SessionHit>,
    },
    Retention(RetentionReport),
}

#[derive(Default)]
pub(crate) struct AsyncSearchHub {
    generation: u64,
    rx: Option<mpsc::Receiver<BgSearchResult>>,
    pub(crate) searching: bool,
}

impl AsyncSearchHub {
    pub(crate) fn cancel(&mut self) {
        self.generation = self.generation.wrapping_add(1);
        self.rx = None;
        self.searching = false;
    }

    pub(crate) fn dispatch_project_files(
        &mut self,
        root: PathBuf,
        max_files: usize,
        waker: Arc<dyn Fn() + Send + Sync>,
    ) {
        self.generation = self.generation.wrapping_add(1);
        let generation = self.generation;
        let (tx, rx) = mpsc::channel();
        self.rx = Some(rx);
        self.searching = true;
        std::thread::spawn(move || {
            let files = list_project_files(&root, max_files);
            let _ = tx.send(BgSearchResult::ProjectFiles {
                generation,
                root,
                files,
            });
            waker();
        });
    }

    pub(crate) fn dispatch_content_search(
        &mut self,
        root: PathBuf,
        query: String,
        max_results: usize,
        waker: Arc<dyn Fn() + Send + Sync>,
    ) {
        self.generation = self.generation.wrapping_add(1);
        let generation = self.generation;
        let (tx, rx) = mpsc::channel();
        self.rx = Some(rx);
        self.searching = true;
        std::thread::spawn(move || {
            let result = content_search(&root, &query, true, max_results);
            let _ = tx.send(BgSearchResult::Content { generation, result });
            waker();
        });
    }

    pub(crate) fn dispatch_session_search(
        &mut self,
        sessions_root: PathBuf,
        query: String,
        waker: Arc<dyn Fn() + Send + Sync>,
    ) {
        self.generation = self.generation.wrapping_add(1);
        let generation = self.generation;
        let (tx, rx) = mpsc::channel();
        self.rx = Some(rx);
        self.searching = true;
        std::thread::spawn(move || {
            let hits = search_sessions(&sessions_root, &query);
            let _ = tx.send(BgSearchResult::Sessions { generation, hits });
            waker();
        });
    }

    pub(crate) fn dispatch_retention_prune(
        sessions_root: PathBuf,
        active_ids: BTreeSet<String>,
        policy: RetentionPolicy,
        now_ms: u64,
        waker: Option<Arc<dyn Fn() + Send + Sync>>,
    ) -> mpsc::Receiver<BgSearchResult> {
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            let report =
                SessionRetentionOwner::new(sessions_root).prune(&active_ids, &policy, now_ms);
            let _ = tx.send(BgSearchResult::Retention(report));
            if let Some(w) = waker {
                w();
            }
        });
        rx
    }

    pub(crate) fn poll(&mut self) -> Vec<BgSearchResult> {
        let Some(rx) = &self.rx else {
            return Vec::new();
        };
        let mut ready = Vec::new();
        let mut disconnected = false;
        loop {
            match rx.try_recv() {
                Ok(msg) => {
                    let stale = match &msg {
                        BgSearchResult::ProjectFiles { generation, .. }
                        | BgSearchResult::Content { generation, .. }
                        | BgSearchResult::Sessions { generation, .. } => {
                            *generation != self.generation
                        }
                        BgSearchResult::Retention(_) => false,
                    };
                    if !stale {
                        self.searching = false;
                        ready.push(msg);
                    }
                }
                Err(mpsc::TryRecvError::Empty) => break,
                Err(mpsc::TryRecvError::Disconnected) => {
                    disconnected = true;
                    break;
                }
            }
        }
        if disconnected {
            self.rx = None;
            self.searching = false;
        }
        ready
    }
}

/// Off-UI-thread directory tree scanner with monotonic generation filtering.
#[derive(Default)]
pub(crate) struct AsyncTreeHub {
    generation: u64,
    rx: Option<mpsc::Receiver<(u64, String, Vec<TreeNode>)>>,
}

impl AsyncTreeHub {
    pub(crate) fn cancel(&mut self) {
        self.generation = self.generation.wrapping_add(1);
        self.rx = None;
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn dispatch(
        &mut self,
        project_key: String,
        root: PathBuf,
        filter: String,
        expanded: HashSet<String>,
        mine_paths: BTreeSet<String>,
        max_entries: usize,
        waker: Arc<dyn Fn() + Send + Sync>,
    ) {
        self.generation = self.generation.wrapping_add(1);
        let generation = self.generation;
        let (tx, rx) = mpsc::channel();
        self.rx = Some(rx);
        std::thread::spawn(move || {
            let nodes = scan_tree(&root, &filter, &expanded, &mine_paths, max_entries);
            let _ = tx.send((generation, project_key, nodes));
            waker();
        });
    }

    pub(crate) fn poll(&mut self) -> Option<(String, Vec<TreeNode>)> {
        let rx = self.rx.as_ref()?;
        let mut latest = None;
        let mut disconnected = false;
        loop {
            match rx.try_recv() {
                Ok((gen_id, key, nodes)) => {
                    if gen_id == self.generation {
                        latest = Some((key, nodes));
                    }
                }
                Err(mpsc::TryRecvError::Empty) => break,
                Err(mpsc::TryRecvError::Disconnected) => {
                    disconnected = true;
                    break;
                }
            }
        }
        if disconnected {
            self.rx = None;
        }
        latest
    }
}

/// Single FIFO background worker for atomic (no-`fsync`) editor draft saves
/// so periodic draft debounces never stall the Rune UI thread or amplify SSD writes.
pub(crate) struct BgDraftWriter {
    tx: mpsc::Sender<DraftJob>,
    err_rx: mpsc::Receiver<String>,
}

enum DraftJob {
    Save {
        storage_key: String,
        rel_path: String,
        body: String,
    },
    Clear {
        storage_key: String,
        rel_path: String,
    },
    Flush(mpsc::SyncSender<()>),
}

impl BgDraftWriter {
    pub(crate) fn spawn(data_dir: PathBuf, waker: Arc<dyn Fn() + Send + Sync>) -> Self {
        let (tx, rx) = mpsc::channel::<DraftJob>();
        let (err_tx, err_rx) = mpsc::channel::<String>();
        std::thread::spawn(move || {
            let store = DraftStore::new(data_dir);
            while let Ok(job) = rx.recv() {
                match job {
                    DraftJob::Save {
                        storage_key,
                        rel_path,
                        body,
                    } => {
                        if let Err(err) = store.save_draft(&storage_key, &rel_path, &body) {
                            let _ = err_tx.send(format!("Draft save failed ({rel_path}): {err}"));
                            waker();
                        }
                    }
                    DraftJob::Clear {
                        storage_key,
                        rel_path,
                    } => {
                        let _ = store.clear_draft(&storage_key, &rel_path);
                    }
                    DraftJob::Flush(ack) => {
                        let _ = ack.send(());
                    }
                }
            }
        });
        Self { tx, err_rx }
    }

    pub(crate) fn save(&self, storage_key: String, rel_path: String, body: String) {
        let _ = self.tx.send(DraftJob::Save {
            storage_key,
            rel_path,
            body,
        });
    }

    pub(crate) fn clear(&self, storage_key: String, rel_path: String) {
        let _ = self.tx.send(DraftJob::Clear {
            storage_key,
            rel_path,
        });
    }

    /// Blocks until every previously queued `Save`/`Clear` job has completed on disk.
    pub(crate) fn flush_sync(&self) {
        let (ack_tx, ack_rx) = mpsc::sync_channel(1);
        if self.tx.send(DraftJob::Flush(ack_tx)).is_ok() {
            let _ = ack_rx.recv();
        }
    }

    pub(crate) fn poll_error(&self) -> Option<String> {
        let mut last = None;
        while let Ok(err) = self.err_rx.try_recv() {
            last = Some(err);
        }
        last
    }
}

/// Lightweight UI-side snapshot of `WebPreviewManager` sessions rendered while a
/// blocking CEF agent RPC runs on a background worker thread.
#[derive(Clone, Debug)]
pub(crate) struct PreviewShadow {
    pub(crate) sessions: Vec<PreviewSession>,
    pub(crate) active: Option<usize>,
    pub(crate) active_project_key: String,
    pub(crate) canvas_span: [f32; 2],
}

impl PreviewShadow {
    pub(crate) fn capture(mgr: &WebPreviewManager) -> Self {
        let sessions = mgr
            .sessions()
            .iter()
            .map(|s| {
                let mut cloned = s.clone();
                // GPU `Pixels` handles already live in `AppState::preview_pixels`;
                // avoid duplicating multi-MB raw RGBA frame buffers in the shadow.
                if let Some(frame) = cloned.frame.as_mut() {
                    frame.rgba.clear();
                    frame.dirty_rects.clear();
                }
                cloned
            })
            .collect();
        Self {
            sessions,
            active: mgr.active_index(),
            active_project_key: mgr.active_project_key().to_string(),
            canvas_span: mgr.canvas_span(),
        }
    }

    pub(crate) fn active_session(&self) -> Option<&PreviewSession> {
        self.active.and_then(|i| self.sessions.get(i))
    }

    pub(crate) fn visible_session_indices(&self) -> Vec<usize> {
        self.sessions
            .iter()
            .enumerate()
            .filter_map(|(i, s)| (s.state.project_id == self.active_project_key).then_some(i))
            .collect()
    }
}

pub(crate) enum QueuedPreviewRpc {
    Agent {
        req: PreviewAgentRequest,
        target_project: String,
        expected_origin: Option<String>,
        is_handoff: bool,
        is_close: bool,
        redactor: SecretRedactor,
        reply_tx: mpsc::Sender<CliControlResponse>,
    },
    SecretCapture {
        selector: String,
        preview_id: Option<String>,
        target_project: String,
        expected_origin: Option<String>,
        label: String,
        props_to_try: Vec<PreviewGetProperty>,
        redactor: SecretRedactor,
        reply_tx: mpsc::Sender<CliControlResponse>,
    },
    SecretFill {
        req: PreviewAgentRequest,
        selector: String,
        handle: String,
        target_project: String,
        expected_origin: Option<String>,
        redactor: SecretRedactor,
        reply_tx: mpsc::Sender<CliControlResponse>,
    },
}

pub(crate) enum PreviewRpcCompletion {
    Agent {
        target_project: String,
        is_handoff: bool,
        is_close: bool,
        resp: PreviewAgentResponse,
        reply_tx: mpsc::Sender<CliControlResponse>,
    },
    SecretCapture {
        label: String,
        captured: Result<String, String>,
        reply_tx: mpsc::Sender<CliControlResponse>,
    },
    SecretFill {
        selector: String,
        handle: String,
        resp: PreviewAgentResponse,
        reply_tx: mpsc::Sender<CliControlResponse>,
    },
}

#[derive(Default)]
pub(crate) struct BgPreviewRpcHub {
    pub(crate) shadow: Option<PreviewShadow>,
    rx: Option<mpsc::Receiver<(WebPreviewManager, PreviewRpcCompletion)>>,
    queue: VecDeque<QueuedPreviewRpc>,
    pending_active_project: Option<String>,
    pending_activate_preview_id: Option<String>,
    pending_closed_projects: Vec<String>,
    pending_canvas_span: Option<[f32; 2]>,
    pending_canvas_resize: Option<(u32, u32, f32)>,
}

impl BgPreviewRpcHub {
    pub(crate) fn is_busy(&self) -> bool {
        self.rx.is_some()
    }

    pub(crate) fn defer_set_active_project(&mut self, project_key: String) {
        self.pending_active_project = Some(project_key.clone());
        if let Some(shadow) = self.shadow.as_mut() {
            shadow.active_project_key = project_key;
            let still_visible = shadow.active.is_some_and(|i| {
                shadow
                    .sessions
                    .get(i)
                    .is_some_and(|s| s.state.project_id == shadow.active_project_key)
            });
            if !still_visible {
                shadow.active = shadow.visible_session_indices().last().copied();
            }
        }
    }

    pub(crate) fn defer_close_project(&mut self, project_key: String) {
        if !self.pending_closed_projects.contains(&project_key) {
            self.pending_closed_projects.push(project_key.clone());
        }
        if let Some(shadow) = self.shadow.as_mut() {
            shadow
                .sessions
                .retain(|s| s.state.project_id != project_key);
            shadow.active = shadow.visible_session_indices().last().copied();
        }
    }

    pub(crate) fn defer_activate_preview_id(&mut self, preview_id: String) {
        self.pending_activate_preview_id = Some(preview_id.clone());
        if let Some(shadow) = self.shadow.as_mut()
            && let Some(idx) = shadow
                .sessions
                .iter()
                .position(|s| s.state.preview_id == preview_id)
        {
            shadow.active = Some(idx);
        }
    }

    pub(crate) fn defer_canvas_span(&mut self, span: [f32; 2], resize: Option<(u32, u32, f32)>) {
        self.pending_canvas_span = Some(span);
        if let Some(r) = resize {
            self.pending_canvas_resize = Some(r);
        }
        if let Some(shadow) = self.shadow.as_mut() {
            shadow.canvas_span = span;
        }
    }

    fn apply_deferred(&mut self, previews: &mut WebPreviewManager) {
        for closed in self.pending_closed_projects.drain(..) {
            previews.close_project_sessions(&closed);
        }
        if let Some(project_key) = self.pending_active_project.take() {
            previews.set_active_project(project_key);
        }
        if let Some(preview_id) = self.pending_activate_preview_id.take()
            && let Some(idx) = previews
                .sessions()
                .iter()
                .position(|s| s.state.preview_id == preview_id)
        {
            previews.activate_tab(idx);
        }
        if let Some(span) = self.pending_canvas_span.take() {
            previews.set_canvas_span(span);
        }
        if let Some((w, h, scale)) = self.pending_canvas_resize.take() {
            previews.resize_active_to_canvas(w, h, scale);
        }
    }

    fn fail_queued(&mut self, msg: &str) {
        while let Some(job) = self.queue.pop_front() {
            let reply_tx = match job {
                QueuedPreviewRpc::Agent { reply_tx, .. }
                | QueuedPreviewRpc::SecretCapture { reply_tx, .. }
                | QueuedPreviewRpc::SecretFill { reply_tx, .. } => reply_tx,
            };
            let _ = reply_tx.send(CliControlResponse::err(msg));
        }
    }

    pub(crate) fn enqueue_or_start(
        &mut self,
        previews: &mut WebPreviewManager,
        job: QueuedPreviewRpc,
        waker: Arc<dyn Fn() + Send + Sync>,
    ) {
        if self.rx.is_some() {
            self.queue.push_back(job);
        } else {
            self.start_job(previews, job, waker);
        }
    }

    fn start_job(
        &mut self,
        previews: &mut WebPreviewManager,
        job: QueuedPreviewRpc,
        waker: Arc<dyn Fn() + Send + Sync>,
    ) {
        self.shadow = Some(PreviewShadow::capture(previews));
        let mut mgr = std::mem::take(previews);
        let (tx, rx) = mpsc::channel();
        self.rx = Some(rx);
        std::thread::spawn(move || {
            let completion = match job {
                QueuedPreviewRpc::Agent {
                    req,
                    target_project,
                    expected_origin,
                    is_handoff,
                    is_close,
                    redactor,
                    reply_tx,
                } => {
                    let mut resp = mgr.handle_agent_request_for_project(
                        req,
                        Some(&target_project),
                        expected_origin.as_deref(),
                    );
                    if !redactor.is_empty() {
                        if let Some(d) = resp.data.as_mut() {
                            redactor.redact_json(d);
                        }
                        if let Some(e) = resp.error.as_mut() {
                            *e = redactor.redact_str(e);
                        }
                    }
                    PreviewRpcCompletion::Agent {
                        target_project,
                        is_handoff,
                        is_close,
                        resp,
                        reply_tx,
                    }
                }
                QueuedPreviewRpc::SecretCapture {
                    selector,
                    preview_id,
                    target_project,
                    expected_origin,
                    label,
                    props_to_try,
                    redactor,
                    reply_tx,
                } => {
                    let mut captured: Option<String> = None;
                    let mut last_err: Option<String> = None;
                    for prop in props_to_try {
                        let resp = mgr.handle_agent_request_for_project(
                            PreviewAgentRequest::Get {
                                property: prop,
                                selector: Some(selector.clone()),
                                preview_id: preview_id.clone(),
                            },
                            Some(&target_project),
                            expected_origin.as_deref(),
                        );
                        if resp.ok {
                            if resp
                                .data
                                .as_ref()
                                .and_then(|d| d.get("masked").and_then(serde_json::Value::as_bool))
                                == Some(true)
                            {
                                last_err = Some(
                                    "Target input is masked (type=password); reveal it first or click the page's Copy button and use capture_clipboard".to_string(),
                                );
                                continue;
                            }
                            let val = resp
                                .data
                                .as_ref()
                                .and_then(|d| d.get("value").and_then(serde_json::Value::as_str))
                                .map(str::trim)
                                .unwrap_or("");
                            if !val.is_empty() {
                                captured = Some(val.to_string());
                                break;
                            }
                        } else {
                            last_err = resp.error;
                        }
                    }
                    let outcome = match captured {
                        Some(raw) => Ok(raw),
                        None => Err(redactor.redact_str(&last_err.unwrap_or_else(|| {
                            format!("No non-empty secret found at selector '{selector}'")
                        }))),
                    };
                    PreviewRpcCompletion::SecretCapture {
                        label,
                        captured: outcome,
                        reply_tx,
                    }
                }
                QueuedPreviewRpc::SecretFill {
                    req,
                    selector,
                    handle,
                    target_project,
                    expected_origin,
                    redactor,
                    reply_tx,
                } => {
                    let mut resp = mgr.handle_agent_request_for_project(
                        req,
                        Some(&target_project),
                        expected_origin.as_deref(),
                    );
                    if let Some(e) = resp.error.as_mut() {
                        *e = redactor.redact_str(e);
                    }
                    PreviewRpcCompletion::SecretFill {
                        selector,
                        handle,
                        resp,
                        reply_tx,
                    }
                }
            };
            let _ = tx.send((mgr, completion));
            waker();
        });
    }

    pub(crate) fn poll_completion(
        &mut self,
        previews: &mut WebPreviewManager,
    ) -> Option<PreviewRpcCompletion> {
        let rx = self.rx.as_ref()?;
        match rx.try_recv() {
            Ok((mgr, completion)) => {
                *previews = mgr;
                self.rx = None;
                self.shadow = None;
                self.apply_deferred(previews);
                Some(completion)
            }
            Err(mpsc::TryRecvError::Empty) => None,
            Err(mpsc::TryRecvError::Disconnected) => {
                self.rx = None;
                self.shadow = None;
                self.apply_deferred(previews);
                self.fail_queued("Preview RPC worker terminated");
                None
            }
        }
    }

    pub(crate) fn pump_queue(
        &mut self,
        previews: &mut WebPreviewManager,
        waker: Option<Arc<dyn Fn() + Send + Sync>>,
    ) {
        if self.rx.is_none()
            && let Some(next_job) = self.queue.pop_front()
            && let Some(wake) = waker
        {
            self.start_job(previews, next_job, wake);
        }
    }

    #[cfg(test)]
    pub(crate) fn poll(
        &mut self,
        previews: &mut WebPreviewManager,
        waker: Option<Arc<dyn Fn() + Send + Sync>>,
    ) -> Option<PreviewRpcCompletion> {
        let completion = self.poll_completion(previews);
        if completion.is_some() {
            self.pump_queue(previews, waker);
        }
        completion
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tests::temp_dir;
    use std::fs;

    #[test]
    fn bg_draft_writer_fifo_save_then_clear_never_resurrects_draft() {
        let data_dir = temp_dir("bg-draft-fifo");
        let writer = BgDraftWriter::spawn(data_dir.clone(), Arc::new(|| {}));
        let store = DraftStore::new(data_dir.clone());

        // Queue many saves followed immediately by a clear on the same file.
        for i in 0..20 {
            writer.save(
                "proj-a".to_string(),
                "src/lib.rs".to_string(),
                format!("stale draft {i}"),
            );
        }
        writer.clear("proj-a".to_string(), "src/lib.rs".to_string());
        writer.flush_sync();

        assert!(
            store.load_drafts("proj-a").is_empty(),
            "FIFO Clear after queued Saves must never resurrect the draft"
        );
        let _ = fs::remove_dir_all(&data_dir);
    }

    #[test]
    fn bg_preview_rpc_hub_replays_deferred_project_switch_close_and_drains_queue_on_disconnect() {
        let mut mgr = WebPreviewManager::default();
        mgr.seed_demo_preview("proj-a", "https://a.local", "A");
        mgr.seed_demo_preview("proj-b", "https://b.local", "B");
        mgr.set_active_project("proj-a");
        assert_eq!(mgr.active_project_key(), "proj-a");

        // Simulate an in-flight background RPC holding `mgr`.
        let shadow = PreviewShadow::capture(&mgr);
        let taken_mgr = std::mem::take(&mut mgr);
        let (tx, rx) = mpsc::channel();
        let mut hub = BgPreviewRpcHub {
            shadow: Some(shadow),
            rx: Some(rx),
            ..Default::default()
        };
        assert!(hub.is_busy());

        // While busy: close proj-a, switch active project to proj-b, and update canvas span.
        hub.defer_close_project("proj-a".to_string());
        hub.defer_set_active_project("proj-b".to_string());
        hub.defer_canvas_span([900.0, 640.0], None);

        // Shadow immediately reflects the UI mutations for rendering.
        let shadow = hub.shadow.as_ref().unwrap();
        assert_eq!(shadow.active_project_key, "proj-b");
        assert_eq!(shadow.canvas_span, [900.0, 640.0]);
        assert!(
            shadow
                .sessions
                .iter()
                .all(|s| s.state.project_id != "proj-a"),
            "closed project must be hidden from shadow immediately"
        );

        // Complete the RPC and return `taken_mgr`.
        let (reply_tx, _reply_rx) = mpsc::channel();
        tx.send((
            taken_mgr,
            PreviewRpcCompletion::Agent {
                target_project: "proj-a".to_string(),
                is_handoff: false,
                is_close: false,
                resp: PreviewAgentResponse::ok("prev-1", serde_json::json!({})),
                reply_tx,
            },
        ))
        .unwrap();

        let completion = hub.poll(&mut mgr, None);
        assert!(completion.is_some());
        assert!(!hub.is_busy());
        assert_eq!(mgr.active_project_key(), "proj-b");
        assert_eq!(mgr.canvas_span(), [900.0, 640.0]);
        assert!(
            mgr.session_indices_for_project("proj-a").is_empty(),
            "deferred close_project_sessions must replay onto restored manager"
        );
        assert_eq!(mgr.session_indices_for_project("proj-b").len(), 1);

        // Now verify Disconnected drains all queued jobs with an explicit error response.
        let (tx_drop, rx_drop) = mpsc::channel();
        hub.rx = Some(rx_drop);
        let (q1_tx, q1_rx) = mpsc::channel();
        let (q2_tx, q2_rx) = mpsc::channel();
        hub.queue.push_back(QueuedPreviewRpc::Agent {
            req: PreviewAgentRequest::Reload {
                preview_id: None,
                clear_errors: false,
            },
            target_project: "proj-b".to_string(),
            expected_origin: None,
            is_handoff: false,
            is_close: false,
            redactor: SecretRedactor::default(),
            reply_tx: q1_tx,
        });
        hub.queue.push_back(QueuedPreviewRpc::SecretCapture {
            selector: "#tok".to_string(),
            preview_id: None,
            target_project: "proj-b".to_string(),
            expected_origin: None,
            label: "tok".to_string(),
            props_to_try: vec![PreviewGetProperty::Value],
            redactor: SecretRedactor::default(),
            reply_tx: q2_tx,
        });
        drop(tx_drop);

        assert!(hub.poll(&mut mgr, None).is_none());
        assert!(!hub.is_busy());
        assert!(hub.queue.is_empty());

        let r1 = q1_rx.try_recv().expect("queued job 1 must get error");
        assert!(!r1.ok);
        assert_eq!(r1.error.as_deref(), Some("Preview RPC worker terminated"));
        let r2 = q2_rx.try_recv().expect("queued job 2 must get error");
        assert!(!r2.ok);
        assert_eq!(r2.error.as_deref(), Some("Preview RPC worker terminated"));
    }
}
