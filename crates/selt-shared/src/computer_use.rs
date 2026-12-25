//! Narrow shared Computer Use vocabulary used across Web Preview (`selt-browser-engine`)
//! and future Desktop Computer Use (`selt-desktop-engine`). Zero UI or OS dependencies.

use serde::{Deserialize, Serialize};

/// Hard upper bound on steps per speculative batch RPC.
pub const MAX_COMPUTER_BATCH_STEPS: usize = 12;
/// Hard wall-clock budget (ms) for executing a single batch inside a sidecar.
pub const DEFAULT_BATCH_BUDGET_MS: u64 = 20_000;
/// Default quiet window (ms) for adaptive UI settle after the last network/paint activity.
pub const DEFAULT_SETTLE_QUIET_MS: u64 = 100;
/// Default maximum settle duration (ms) per mutating step or trailing batch settle.
pub const DEFAULT_SETTLE_MAX_MS: u64 = 1_500;
/// Maximum bytes for a semantic delta/snapshot text payload inside a batch envelope.
pub const COMPUTER_DELTA_MAX_BYTES: usize = 12 * 1024;

/// Controls what post-action observation is returned in the same RPC after a batch finishes.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ComputerObserveMode {
    /// Return a compact semantic delta (`added`/`removed`/`changed` refs), falling back
    /// automatically to a full compact snapshot on cold start, route change, or >40% churn.
    #[default]
    Delta,
    /// Always return a full compact semantic snapshot.
    Snapshot,
    /// Return a screenshot of the settled surface alongside batch metadata.
    Screenshot,
    /// Return both semantic snapshot/delta and a screenshot in the same RPC.
    SnapshotAndScreenshot,
    /// Return only step outcomes and metadata without capturing DOM/AX or pixels.
    None,
}

impl ComputerObserveMode {
    pub const ALL: &[&str] = &[
        "delta",
        "snapshot",
        "screenshot",
        "snapshot_and_screenshot",
        "none",
    ];

    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "delta" => Some(Self::Delta),
            "snapshot" => Some(Self::Snapshot),
            "screenshot" => Some(Self::Screenshot),
            "snapshot_and_screenshot" | "both" => Some(Self::SnapshotAndScreenshot),
            "none" => Some(Self::None),
            _ => None,
        }
    }

    pub const fn wants_screenshot(self) -> bool {
        matches!(self, Self::Screenshot | Self::SnapshotAndScreenshot)
    }

    pub const fn wants_semantic(self) -> bool {
        matches!(
            self,
            Self::Delta | Self::Snapshot | Self::SnapshotAndScreenshot
        )
    }
}

/// Structured reason why a speculative batch stopped early before executing every step.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ComputerBatchAbortReason {
    Navigation,
    CrossOriginNavigation,
    Dialog,
    Popup,
    NoEffect,
    Timeout,
    StepFailed,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn observe_mode_and_abort_reason_roundtrip() {
        assert_eq!(ComputerObserveMode::default(), ComputerObserveMode::Delta);
        assert_eq!(
            ComputerObserveMode::parse("snapshot_and_screenshot"),
            Some(ComputerObserveMode::SnapshotAndScreenshot)
        );
        assert!(ComputerObserveMode::Screenshot.wants_screenshot());
        assert!(!ComputerObserveMode::Screenshot.wants_semantic());
        assert!(ComputerObserveMode::Delta.wants_semantic());
        assert!(!ComputerObserveMode::Delta.wants_screenshot());
        assert!(!ComputerObserveMode::None.wants_semantic());

        let reason_json = serde_json::to_string(&ComputerBatchAbortReason::CrossOriginNavigation)
            .expect("serialize abort reason");
        assert_eq!(reason_json, "\"cross_origin_navigation\"");
    }
}
