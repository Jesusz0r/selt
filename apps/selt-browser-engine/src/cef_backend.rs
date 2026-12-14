//! Optional Chromium Embedded Framework (`cef-rs`) OSR backend seam.
//!
//! Enabled once the CEF binary distribution is installed (`--features cef`).
//! Keeps the exact `BrowserEngineCommand` / `BrowserEngineEvent` IPC contract intact.

#![cfg(feature = "cef")]

use selt_shared::web_preview::{BrowserEngineCommand, BrowserEngineEvent};

use crate::backend::BrowserBackend;

#[derive(Default)]
pub(crate) struct CefBackend;

impl BrowserBackend for CefBackend {
    fn backend_name(&self) -> &'static str {
        "cef-osr"
    }

    fn handle(&mut self, cmd: BrowserEngineCommand) -> Vec<BrowserEngineEvent> {
        match cmd {
            BrowserEngineCommand::Shutdown => Vec::new(),
            other => vec![BrowserEngineEvent::Fault {
                preview_id: None,
                message: format!("CEF backend command not initialized: {other:?}"),
            }],
        }
    }
}
