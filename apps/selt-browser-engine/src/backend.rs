//! Backend trait implemented by the local offline engine and the optional `cef-rs` backend.

use selt_shared::web_preview::{BrowserEngineCommand, BrowserEngineEvent};

pub(crate) trait BrowserBackend {
    fn backend_name(&self) -> &'static str;
    fn handle(&mut self, cmd: BrowserEngineCommand) -> Vec<BrowserEngineEvent>;
}
