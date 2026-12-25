//! Non-blocking async agent RPC state machine and shared deadline waker for Web Preview.

use std::sync::mpsc;
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use selt_shared::computer_use::{ComputerObserveMode, DEFAULT_BATCH_BUDGET_MS};
use selt_shared::web_preview::{PreviewDomAction, ScreenshotFormat, WebPreviewRect};

use crate::preview::manager::{AsyncPreviewRpcId, ScreenshotEncodeOutcome};
use crate::terminal::WakeCallback;

pub(crate) const DEFAULT_SIDECAR_WAIT: Duration = Duration::from_secs(12);
pub(crate) const HIDDEN_REPAINT_WAIT: Duration = Duration::from_millis(1500);
const DEFAULT_CONDITIONAL_WAIT_MS: u64 = 20_000;
const WAIT_TIMEOUT_MARGIN_MS: u64 = 3_000;
const MAX_WAIT_TIMEOUT_MS: u64 = 65_000;

/// Derives the host-side wait deadline for a DOM action.
/// For `Wait`, honors `max(ms, timeout_ms) + 3s` (capped at 65s) when specified,
/// or defaults conditional waits (`selector`/`text`/`state`/`url_contains`) to `20s + 3s`.
pub(crate) fn derive_dom_timeout(action: &PreviewDomAction) -> Duration {
    match action {
        PreviewDomAction::Wait {
            ms,
            timeout_ms,
            selector,
            text,
            state,
            url_contains,
        } => {
            let base = ms.unwrap_or(0).max(timeout_ms.unwrap_or(0));
            if base > 0 {
                let total = base
                    .saturating_add(WAIT_TIMEOUT_MARGIN_MS)
                    .min(MAX_WAIT_TIMEOUT_MS);
                return Duration::from_millis(total);
            }
            if selector.is_some() || text.is_some() || state.is_some() || url_contains.is_some() {
                return Duration::from_millis(DEFAULT_CONDITIONAL_WAIT_MS + WAIT_TIMEOUT_MARGIN_MS);
            }
            DEFAULT_SIDECAR_WAIT
        }
        PreviewDomAction::Batch { .. } => {
            Duration::from_millis(DEFAULT_BATCH_BUDGET_MS + WAIT_TIMEOUT_MARGIN_MS)
        }
        _ => DEFAULT_SIDECAR_WAIT,
    }
}

pub(crate) enum PendingRpcKind {
    WaitSettled {
        clear_errors: bool,
    },
    WaitViewport {
        target_w: u32,
        target_h: u32,
        start_seq: u64,
    },
    WaitDom {
        request_id: String,
    },
    BatchWaitDom {
        request_id: String,
        observe: ComputerObserveMode,
        expected_origin: Option<String>,
        pre_error_seq: u64,
    },
    BatchEncodingScreenshot {
        batch_data: serde_json::Value,
        rx: mpsc::Receiver<Result<ScreenshotEncodeOutcome, String>>,
    },
    ScreenshotWaitSettled {
        selector: Option<String>,
        rect: Option<WebPreviewRect>,
        format: Option<ScreenshotFormat>,
        full_scale: bool,
        expected_origin: Option<String>,
        min_frame_gen: Option<u64>,
    },
    ScreenshotWaitRect {
        request_id: String,
        format: Option<ScreenshotFormat>,
        full_scale: bool,
        expected_origin: Option<String>,
    },
    ScreenshotEncoding {
        rx: mpsc::Receiver<Result<ScreenshotEncodeOutcome, String>>,
    },
}

pub(crate) struct PendingAgentRpc {
    pub(crate) id: AsyncPreviewRpcId,
    pub(crate) preview_id: String,
    pub(crate) terminal_id: Option<String>,
    pub(crate) deadline: Instant,
    pub(crate) kind: PendingRpcKind,
}

impl PendingAgentRpc {
    pub(crate) fn is_encoding(&self) -> bool {
        matches!(
            self.kind,
            PendingRpcKind::ScreenshotEncoding { .. }
                | PendingRpcKind::BatchEncodingScreenshot { .. }
        )
    }
}

struct DeadlineState {
    next: Option<Instant>,
    waker: Option<WakeCallback>,
    stop: bool,
}

/// Single lazy background timer that fires the manager's `WakeCallback` at the
/// earliest pending async RPC deadline. Never joins on `Drop`.
pub(crate) struct DeadlineWaker {
    state: Arc<(Mutex<DeadlineState>, Condvar)>,
    spawned: bool,
}

impl Default for DeadlineWaker {
    fn default() -> Self {
        Self {
            state: Arc::new((
                Mutex::new(DeadlineState {
                    next: None,
                    waker: None,
                    stop: false,
                }),
                Condvar::new(),
            )),
            spawned: false,
        }
    }
}

impl DeadlineWaker {
    pub(crate) fn arm(&mut self, deadline: Instant, waker: Option<&WakeCallback>) {
        let Some(wake_cb) = waker else {
            return;
        };
        let should_spawn = {
            let Ok(mut guard) = self.state.0.lock() else {
                return;
            };
            guard.waker = Some(Arc::clone(wake_cb));
            let update = guard.next.is_none_or(|cur| deadline < cur);
            if update {
                guard.next = Some(deadline);
                self.state.1.notify_one();
            }
            !self.spawned
        };
        if should_spawn {
            let state = Arc::clone(&self.state);
            if thread::Builder::new()
                .name("selt-preview-rpc-timer".to_string())
                .spawn(move || {
                    let (lock, cv) = &*state;
                    let Ok(mut guard) = lock.lock() else {
                        return;
                    };
                    loop {
                        if guard.stop {
                            return;
                        }
                        match guard.next {
                            None => match cv.wait(guard) {
                                Ok(g) => guard = g,
                                Err(_) => return,
                            },
                            Some(target) => {
                                let now = Instant::now();
                                if now >= target {
                                    guard.next = None;
                                    let cb = guard.waker.clone();
                                    drop(guard);
                                    if let Some(cb) = cb {
                                        cb();
                                    }
                                    match lock.lock() {
                                        Ok(g) => guard = g,
                                        Err(_) => return,
                                    }
                                } else {
                                    let rem = target.saturating_duration_since(now);
                                    match cv.wait_timeout(guard, rem) {
                                        Ok((g, _)) => guard = g,
                                        Err(_) => return,
                                    }
                                }
                            }
                        }
                    }
                })
                .is_ok()
            {
                self.spawned = true;
            }
        }
    }

    pub(crate) fn clear(&self) {
        if let Ok(mut guard) = self.state.0.lock() {
            guard.next = None;
        }
    }
}

impl Drop for DeadlineWaker {
    fn drop(&mut self) {
        if let Ok(mut guard) = self.state.0.lock() {
            guard.stop = true;
            guard.waker = None;
            self.state.1.notify_all();
        }
    }
}
