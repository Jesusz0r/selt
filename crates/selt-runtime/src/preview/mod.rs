//! Isolated Web Preview orchestration, frame decoding, PNG/JPEG screenshots,
//! and lazy out-of-process browser sidecar lifecycle. Zero Rune deps.

pub mod codec;
pub mod manager;
mod rpc;
pub mod sidecar;

#[cfg(test)]
mod tests;

pub use manager::{
    AsyncPreviewRpcId, PreviewFrame, PreviewPollOutcome, PreviewSession, ScreenshotOutput,
    WebPreviewManager,
};
