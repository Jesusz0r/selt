//! Off-UI-thread background workers for Palette searches, Session Search,
//! Session Retention, and Worldlines Evidence evaluation.
//!
//! Keeps Rune UI frames at 60–120 Hz while allowing headless Rune tests
//! (`bg_wake == None`) to stay deterministic and synchronous.

use std::collections::BTreeSet;
use std::path::PathBuf;
use std::sync::{Arc, mpsc};

use selt_runtime::search::{ContentMatch, content_search};
use selt_runtime::session_retention::{RetentionPolicy, RetentionReport, SessionRetentionOwner};
use selt_runtime::session_search::{SessionHit, search_sessions};

pub(crate) enum BgSearchResult {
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
                        BgSearchResult::Content { generation, .. }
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
