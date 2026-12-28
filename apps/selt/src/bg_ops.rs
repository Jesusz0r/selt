//! Off-UI-thread background workers for Palette searches, file listing,
//! Explorer tree scanning, debounced draft fsyncs, Session Search,
//! Session Retention, and long-running Web Preview agent RPCs.
//!
//! Keeps Rune UI frames at 60–120 Hz while allowing headless Rune tests
//! (`bg_wake == None`) to stay deterministic and synchronous.

use std::collections::{BTreeSet, HashMap, HashSet, VecDeque};
use std::fmt;
use std::path::PathBuf;
use std::sync::{Arc, Condvar, Mutex, mpsc};

use selt_runtime::cli_server::CliControlResponse;
use selt_runtime::drafts::DraftStore;
use selt_runtime::preview::AsyncPreviewRpcId;
use selt_runtime::search::{ContentMatch, content_search, list_project_files};
use selt_runtime::session_retention::{RetentionPolicy, RetentionReport, SessionRetentionOwner};
use selt_runtime::session_search::{SessionHit, search_sessions};
use selt_runtime::timeline::{GitReviewSnapshot, ReviewScope, scan_git_review_status};
use selt_runtime::workspace::{TreeNode, scan_tree};
use selt_shared::web_preview::PreviewGetProperty;

struct LatestWorkerState<J> {
    pending: Option<(J, Arc<dyn Fn() + Send + Sync>)>,
    closed: bool,
}

/// Single lazily-spawned named background worker with latest-wins coalescing.
///
/// Rapid dispatches (e.g. bursts of filesystem watcher events or keystrokes) overwrite the
/// single pending job slot instead of spawning unbounded OS threads, preventing
/// `pthread_create` `EAGAIN` crashes and skipping superseded scans.
pub(crate) struct LatestJobWorker<J, R> {
    state: Arc<(Mutex<LatestWorkerState<J>>, Condvar)>,
    rx: Option<mpsc::Receiver<R>>,
    thread_name: &'static str,
    run: fn(J) -> R,
}

impl<J, R> fmt::Debug for LatestJobWorker<J, R> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("LatestJobWorker")
            .field("thread_name", &self.thread_name)
            .field("active", &self.rx.is_some())
            .finish()
    }
}

impl<J: Send + 'static, R: Send + 'static> LatestJobWorker<J, R> {
    pub(crate) fn new(thread_name: &'static str, run: fn(J) -> R) -> Self {
        Self {
            state: Arc::new((
                Mutex::new(LatestWorkerState {
                    pending: None,
                    closed: false,
                }),
                Condvar::new(),
            )),
            rx: None,
            thread_name,
            run,
        }
    }

    pub(crate) fn is_active(&self) -> bool {
        self.rx.is_some()
    }

    pub(crate) fn submit(&mut self, job: J, waker: Arc<dyn Fn() + Send + Sync>) -> bool {
        if self.rx.is_none() {
            let (tx, rx) = mpsc::channel::<R>();
            let state = Arc::clone(&self.state);
            let run = self.run;
            let spawn_res = std::thread::Builder::new()
                .name(self.thread_name.to_string())
                .spawn(move || {
                    loop {
                        let next_item = {
                            let (lock, cvar) = &*state;
                            let mut guard = match lock.lock() {
                                Ok(g) => g,
                                Err(poisoned) => poisoned.into_inner(),
                            };
                            while guard.pending.is_none() && !guard.closed {
                                guard = match cvar.wait(guard) {
                                    Ok(g) => g,
                                    Err(poisoned) => poisoned.into_inner(),
                                };
                            }
                            if guard.closed {
                                break;
                            }
                            guard.pending.take()
                        };
                        let Some((next_job, next_waker)) = next_item else {
                            continue;
                        };
                        let result = run(next_job);
                        if tx.send(result).is_err() {
                            break;
                        }
                        next_waker();
                    }
                });
            match spawn_res {
                Ok(_) => self.rx = Some(rx),
                Err(_) => return false,
            }
        }
        let (lock, cvar) = &*self.state;
        let mut guard = match lock.lock() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        };
        if guard.closed {
            return false;
        }
        guard.pending = Some((job, waker));
        cvar.notify_one();
        true
    }

    pub(crate) fn cancel(&mut self) {
        let (lock, _) = &*self.state;
        let mut guard = match lock.lock() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        };
        guard.pending = None;
    }

    pub(crate) fn drain(&mut self) -> Vec<R> {
        let Some(rx) = &self.rx else {
            return Vec::new();
        };
        let mut out = Vec::new();
        let mut disconnected = false;
        loop {
            match rx.try_recv() {
                Ok(msg) => out.push(msg),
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
        out
    }
}

impl<J, R> Drop for LatestJobWorker<J, R> {
    fn drop(&mut self) {
        let (lock, cvar) = &*self.state;
        let mut guard = match lock.lock() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        };
        guard.pending = None;
        guard.closed = true;
        cvar.notify_one();
    }
}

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

enum SearchJob {
    ProjectFiles {
        generation: u64,
        root: PathBuf,
        max_files: usize,
    },
    Content {
        generation: u64,
        root: PathBuf,
        query: String,
        max_results: usize,
    },
    Sessions {
        generation: u64,
        sessions_root: PathBuf,
        query: String,
    },
}

fn run_search_job(job: SearchJob) -> BgSearchResult {
    match job {
        SearchJob::ProjectFiles {
            generation,
            root,
            max_files,
        } => {
            let files = list_project_files(&root, max_files);
            BgSearchResult::ProjectFiles {
                generation,
                root,
                files,
            }
        }
        SearchJob::Content {
            generation,
            root,
            query,
            max_results,
        } => {
            let result = content_search(&root, &query, true, max_results);
            BgSearchResult::Content { generation, result }
        }
        SearchJob::Sessions {
            generation,
            sessions_root,
            query,
        } => {
            let hits = search_sessions(&sessions_root, &query);
            BgSearchResult::Sessions { generation, hits }
        }
    }
}

pub(crate) struct AsyncSearchHub {
    generation: u64,
    worker: LatestJobWorker<SearchJob, BgSearchResult>,
    pub(crate) searching: bool,
}

impl Default for AsyncSearchHub {
    fn default() -> Self {
        Self {
            generation: 0,
            worker: LatestJobWorker::new("selt-bg-search", run_search_job),
            searching: false,
        }
    }
}

impl AsyncSearchHub {
    pub(crate) fn cancel(&mut self) {
        self.generation = self.generation.wrapping_add(1);
        self.worker.cancel();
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
        self.searching = self.worker.submit(
            SearchJob::ProjectFiles {
                generation,
                root,
                max_files,
            },
            waker,
        );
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
        self.searching = self.worker.submit(
            SearchJob::Content {
                generation,
                root,
                query,
                max_results,
            },
            waker,
        );
    }

    pub(crate) fn dispatch_session_search(
        &mut self,
        sessions_root: PathBuf,
        query: String,
        waker: Arc<dyn Fn() + Send + Sync>,
    ) {
        self.generation = self.generation.wrapping_add(1);
        let generation = self.generation;
        self.searching = self.worker.submit(
            SearchJob::Sessions {
                generation,
                sessions_root,
                query,
            },
            waker,
        );
    }

    pub(crate) fn dispatch_retention_prune(
        sessions_root: PathBuf,
        active_ids: BTreeSet<String>,
        policy: RetentionPolicy,
        now_ms: u64,
        waker: Option<Arc<dyn Fn() + Send + Sync>>,
    ) -> mpsc::Receiver<BgSearchResult> {
        let (tx, rx) = mpsc::channel();
        let _ = std::thread::Builder::new()
            .name("selt-session-retention".into())
            .spawn(move || {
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
        let mut ready = Vec::new();
        for msg in self.worker.drain() {
            let stale = match &msg {
                BgSearchResult::ProjectFiles { generation, .. }
                | BgSearchResult::Content { generation, .. }
                | BgSearchResult::Sessions { generation, .. } => *generation != self.generation,
                BgSearchResult::Retention(_) => false,
            };
            if !stale {
                self.searching = false;
                ready.push(msg);
            }
        }
        if !self.worker.is_active() {
            self.searching = false;
        }
        ready
    }
}

struct TreeJob {
    generation: u64,
    project_key: String,
    root: PathBuf,
    filter: String,
    expanded: HashSet<String>,
    mine_paths: BTreeSet<String>,
    max_entries: usize,
}

fn run_tree_job(job: TreeJob) -> (u64, String, Vec<TreeNode>) {
    let nodes = scan_tree(
        &job.root,
        &job.filter,
        &job.expanded,
        &job.mine_paths,
        job.max_entries,
    );
    (job.generation, job.project_key, nodes)
}

/// Off-UI-thread directory tree scanner with single-worker coalescing and monotonic generation filtering.
pub(crate) struct AsyncTreeHub {
    generation: u64,
    worker: LatestJobWorker<TreeJob, (u64, String, Vec<TreeNode>)>,
}

impl Default for AsyncTreeHub {
    fn default() -> Self {
        Self {
            generation: 0,
            worker: LatestJobWorker::new("selt-bg-tree", run_tree_job),
        }
    }
}

impl AsyncTreeHub {
    pub(crate) fn cancel(&mut self) {
        self.generation = self.generation.wrapping_add(1);
        self.worker.cancel();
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
        self.worker.submit(
            TreeJob {
                generation,
                project_key,
                root,
                filter,
                expanded,
                mine_paths,
                max_entries,
            },
            waker,
        );
    }

    pub(crate) fn poll(&mut self) -> Option<(String, Vec<TreeNode>)> {
        let mut latest = None;
        for (gen_id, key, nodes) in self.worker.drain() {
            if gen_id == self.generation {
                latest = Some((key, nodes));
            }
        }
        latest
    }
}

struct ReviewJob {
    generation: u64,
    scope: ReviewScope,
    root: PathBuf,
}

fn run_review_job(job: ReviewJob) -> (u64, ReviewScope, PathBuf, GitReviewSnapshot) {
    let snapshot = scan_git_review_status(&job.root);
    (job.generation, job.scope, job.root, snapshot)
}

/// Off-UI-thread Git working-tree review scanner with single-worker coalescing and
/// monotonic generation filtering (prevents piling up threads behind `selt-core::DISPATCH_LOCK`).
pub(crate) struct AsyncReviewHub {
    generation: u64,
    worker: LatestJobWorker<ReviewJob, (u64, ReviewScope, PathBuf, GitReviewSnapshot)>,
}

impl Default for AsyncReviewHub {
    fn default() -> Self {
        Self {
            generation: 0,
            worker: LatestJobWorker::new("selt-bg-review", run_review_job),
        }
    }
}

impl AsyncReviewHub {
    pub(crate) fn cancel(&mut self) {
        self.generation = self.generation.wrapping_add(1);
        self.worker.cancel();
    }

    pub(crate) fn dispatch(
        &mut self,
        scope: ReviewScope,
        root: PathBuf,
        waker: Arc<dyn Fn() + Send + Sync>,
    ) {
        self.generation = self.generation.wrapping_add(1);
        let generation = self.generation;
        self.worker.submit(
            ReviewJob {
                generation,
                scope,
                root,
            },
            waker,
        );
    }

    pub(crate) fn poll(&mut self) -> Option<(ReviewScope, PathBuf, GitReviewSnapshot)> {
        let mut latest = None;
        for (gen_id, scope, root, snapshot) in self.worker.drain() {
            if gen_id == self.generation {
                latest = Some((scope, root, snapshot));
            }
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
        let _ = std::thread::Builder::new()
            .name("selt-bg-draft-writer".into())
            .spawn(move || {
                let store = DraftStore::new(data_dir);
                while let Ok(job) = rx.recv() {
                    match job {
                        DraftJob::Save {
                            storage_key,
                            rel_path,
                            body,
                        } => {
                            if let Err(err) = store.save_draft(&storage_key, &rel_path, &body) {
                                let _ =
                                    err_tx.send(format!("Draft save failed ({rel_path}): {err}"));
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

/// Continuation metadata for an in-flight non-blocking Web Preview agent RPC
/// dispatched through `WebPreviewManager::submit_agent_rpc`.
pub(crate) enum PendingPreviewRpc {
    Agent {
        target_project: String,
        is_handoff: bool,
        is_close: bool,
        is_open: bool,
        terminal_id: Option<String>,
        handoff_request_id: Option<u64>,
        reply_tx: mpsc::Sender<CliControlResponse>,
    },
    SecretCapture {
        selector: String,
        preview_id: Option<String>,
        target_project: String,
        expected_origin: Option<String>,
        terminal_id: Option<String>,
        label: String,
        remaining_props: VecDeque<PreviewGetProperty>,
        last_err: Option<String>,
        reply_tx: mpsc::Sender<CliControlResponse>,
    },
    SecretFill {
        selector: String,
        handle: String,
        target_project: String,
        reply_tx: mpsc::Sender<CliControlResponse>,
    },
}

impl PendingPreviewRpc {
    pub(crate) fn target_project(&self) -> &str {
        match self {
            Self::Agent { target_project, .. }
            | Self::SecretCapture { target_project, .. }
            | Self::SecretFill { target_project, .. } => target_project,
        }
    }

    pub(crate) fn reply_err(self, msg: impl Into<String>) {
        let reply_tx = match self {
            Self::Agent { reply_tx, .. }
            | Self::SecretCapture { reply_tx, .. }
            | Self::SecretFill { reply_tx, .. } => reply_tx,
        };
        let _ = reply_tx.send(CliControlResponse::err(msg));
    }
}

/// Lightweight correlation table mapping `AsyncPreviewRpcId` handles returned
/// by `WebPreviewManager::submit_agent_rpc` to their UI-thread continuation.
///
/// `AppState::previews` always stays owned by `AppState` so live frames, human
/// input, and handoffs are never frozen while an agent RPC is in flight.
#[derive(Default)]
pub(crate) struct AsyncPreviewRpcTable {
    pending: HashMap<AsyncPreviewRpcId, PendingPreviewRpc>,
}

impl AsyncPreviewRpcTable {
    pub(crate) fn insert(&mut self, id: AsyncPreviewRpcId, meta: PendingPreviewRpc) {
        self.pending.insert(id, meta);
    }

    pub(crate) fn remove(&mut self, id: AsyncPreviewRpcId) -> Option<PendingPreviewRpc> {
        self.pending.remove(&id)
    }

    pub(crate) fn drain_for_project(
        &mut self,
        project_key: &str,
    ) -> Vec<(AsyncPreviewRpcId, PendingPreviewRpc)> {
        let matching: Vec<AsyncPreviewRpcId> = self
            .pending
            .iter()
            .filter_map(|(id, meta)| (meta.target_project() == project_key).then_some(*id))
            .collect();
        matching
            .into_iter()
            .filter_map(|id| self.pending.remove(&id).map(|meta| (id, meta)))
            .collect()
    }

    #[cfg(test)]
    pub(crate) fn len(&self) -> usize {
        self.pending.len()
    }

    #[cfg(test)]
    pub(crate) fn is_empty(&self) -> bool {
        self.pending.is_empty()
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
    fn async_preview_rpc_table_tracks_and_drains_by_project() {
        let mut table = AsyncPreviewRpcTable::default();
        assert!(table.is_empty());

        let (tx1, rx1) = mpsc::channel();
        let (tx2, rx2) = mpsc::channel();
        let (tx3, _rx3) = mpsc::channel();

        table.insert(
            AsyncPreviewRpcId(1),
            PendingPreviewRpc::Agent {
                target_project: "proj-a".to_string(),
                is_handoff: false,
                is_close: false,
                is_open: true,
                terminal_id: Some("term-1".to_string()),
                handoff_request_id: None,
                reply_tx: tx1,
            },
        );
        table.insert(
            AsyncPreviewRpcId(2),
            PendingPreviewRpc::SecretCapture {
                selector: "#tok".to_string(),
                preview_id: Some("prev-1".to_string()),
                target_project: "proj-a".to_string(),
                expected_origin: None,
                terminal_id: None,
                label: "tok".to_string(),
                remaining_props: VecDeque::from([PreviewGetProperty::Text]),
                last_err: None,
                reply_tx: tx2,
            },
        );
        table.insert(
            AsyncPreviewRpcId(3),
            PendingPreviewRpc::SecretFill {
                selector: "#pw".to_string(),
                handle: "sec_12345678".to_string(),
                target_project: "proj-b".to_string(),
                reply_tx: tx3,
            },
        );
        assert_eq!(table.len(), 3);

        let drained = table.drain_for_project("proj-a");
        assert_eq!(drained.len(), 2);
        assert_eq!(table.len(), 1);
        for (_, pending) in drained {
            pending.reply_err("Project closed");
        }
        assert_eq!(
            rx1.try_recv().unwrap().error.as_deref(),
            Some("Project closed")
        );
        assert_eq!(
            rx2.try_recv().unwrap().error.as_deref(),
            Some("Project closed")
        );

        let remaining = table.remove(AsyncPreviewRpcId(3));
        assert!(remaining.is_some());
        assert!(table.is_empty());
    }

    #[test]
    fn latest_job_worker_coalesces_burst_onto_single_thread_and_skips_superseded_jobs() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::time::{Duration, Instant};

        let run_count = Arc::new(AtomicUsize::new(0));
        let gate = Arc::new((Mutex::new(false), Condvar::new()));
        let seen_threads = Arc::new(Mutex::new(HashSet::new()));
        let wakes = Arc::new(AtomicUsize::new(0));

        struct BurstJob {
            id: usize,
            block_first: bool,
            run_count: Arc<AtomicUsize>,
            gate: Arc<(Mutex<bool>, Condvar)>,
            seen_threads: Arc<Mutex<HashSet<std::thread::ThreadId>>>,
        }

        fn exec_burst(job: BurstJob) -> usize {
            job.seen_threads
                .lock()
                .unwrap()
                .insert(std::thread::current().id());
            job.run_count.fetch_add(1, Ordering::SeqCst);
            if job.block_first {
                let (lock, cvar) = &*job.gate;
                let mut ready = lock.lock().unwrap();
                while !*ready {
                    ready = cvar.wait(ready).unwrap();
                }
            }
            job.id
        }

        let mut worker: LatestJobWorker<BurstJob, usize> =
            LatestJobWorker::new("selt-test-coalesce", exec_burst);
        let wake_cb: Arc<dyn Fn() + Send + Sync> = {
            let w = Arc::clone(&wakes);
            Arc::new(move || {
                w.fetch_add(1, Ordering::SeqCst);
            })
        };

        // Submit job 0 which blocks until released, then flood 200 superseded jobs.
        assert!(worker.submit(
            BurstJob {
                id: 0,
                block_first: true,
                run_count: Arc::clone(&run_count),
                gate: Arc::clone(&gate),
                seen_threads: Arc::clone(&seen_threads),
            },
            Arc::clone(&wake_cb),
        ));
        let start = Instant::now();
        while run_count.load(Ordering::SeqCst) == 0 && start.elapsed() < Duration::from_secs(2) {
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(run_count.load(Ordering::SeqCst), 1);

        for id in 1..=200 {
            assert!(worker.submit(
                BurstJob {
                    id,
                    block_first: false,
                    run_count: Arc::clone(&run_count),
                    gate: Arc::clone(&gate),
                    seen_threads: Arc::clone(&seen_threads),
                },
                Arc::clone(&wake_cb),
            ));
        }

        // Release job 0; only the latest job (200) should execute next.
        {
            let (lock, cvar) = &*gate;
            *lock.lock().unwrap() = true;
            cvar.notify_all();
        }

        let mut results = Vec::new();
        let deadline = Instant::now() + Duration::from_secs(2);
        while !results.contains(&200) && Instant::now() < deadline {
            results.extend(worker.drain());
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(results.last(), Some(&200));
        assert_eq!(
            seen_threads.lock().unwrap().len(),
            1,
            "all 201 dispatches must execute on a single worker thread"
        );
        assert!(
            run_count.load(Ordering::SeqCst) <= 3,
            "superseded jobs must be coalesced, ran {}",
            run_count.load(Ordering::SeqCst)
        );
        assert!(wakes.load(Ordering::SeqCst) >= 2);
    }
}
