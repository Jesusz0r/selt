//! Isolated Web Preview orchestration, frame decoding, PNG/JPEG screenshots,
//! lazy out-of-process browser sidecar lifecycle, and agent IPC. Zero Rune deps.

pub mod codec;
pub mod ipc;
pub mod manager;
pub mod sidecar;

#[cfg(test)]
mod tests;

pub use ipc::PreviewIpcServer;
pub use manager::{
    PreviewFrame, PreviewPollOutcome, PreviewSession, ScreenshotOutput, WebPreviewManager,
};
