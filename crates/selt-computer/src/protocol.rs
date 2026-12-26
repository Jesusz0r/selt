//! Core Computer Use wire contracts, screen geometry, timeout hierarchy, and origin validation.

use serde::{Deserialize, Serialize};

/// Hard upper bound on steps per speculative batch RPC.
pub const MAX_COMPUTER_BATCH_STEPS: usize = 12;
/// Hard wall-clock budget (ms) for executing a single batch inside a sidecar.
pub const DEFAULT_BATCH_BUDGET_MS: u64 = 20_000;
/// Default quiet window (ms) for causal settle after the last signal activity.
pub const DEFAULT_SETTLE_QUIET_MS: u64 = 100;
/// Default maximum settle duration (ms) per mutating step or trailing batch settle.
pub const DEFAULT_SETTLE_MAX_MS: u64 = 1_500;
/// Maximum time (ms) spent waiting on continuous paint-only animations when network/load are idle.
pub const DEFAULT_SETTLE_ANIMATION_CAP_MS: u64 = 320;
/// Extended maximum settle duration (ms) when a real main-frame navigation (`loading == true`) is in flight.
pub const DEFAULT_SETTLE_NAVIGATION_MAX_MS: u64 = 5_000;
/// Maximum bytes for a semantic delta/snapshot text payload inside a batch envelope.
pub const COMPUTER_DELTA_MAX_BYTES: usize = 12 * 1024;
/// Maximum viewport area percentage eligible for foveated delta-crop vision.
pub const FOVEATED_MAX_AREA_PCT: u64 = 45;

/// Canonical error prefix emitted whenever a live origin check fails.
pub const PREVIEW_ORIGIN_MISMATCH_PREFIX: &str = "Origin mismatch: ";

/// Monotonic IPC timeout hierarchy (ms):
/// sidecar budget (20s) < manager DOM timeout (26s) < CLI control server/bridge (38s) < agent tool (43s).
pub const DEFAULT_DOM_TIMEOUT_MS: u64 = 12_000;
pub const BATCH_DOM_TIMEOUT_MS: u64 = 26_000;
pub const DEFAULT_CLI_SERVER_TIMEOUT_MS: u64 = 20_000;
pub const BATCH_CLI_SERVER_TIMEOUT_MS: u64 = 38_000;
pub const DEFAULT_AGENT_TOOL_TIMEOUT_MS: u64 = 25_000;
pub const BATCH_AGENT_TOOL_TIMEOUT_MS: u64 = 43_000;

/// Integer rectangle in unified post-zoom logical viewport/window coordinates (1:1 with 1x screenshots).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScreenRect {
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
}

impl ScreenRect {
    pub const fn new(x: i32, y: i32, width: u32, height: u32) -> Self {
        Self {
            x,
            y,
            width,
            height,
        }
    }

    pub const fn is_empty(self) -> bool {
        self.width == 0 || self.height == 0
    }

    pub const fn area(self) -> u64 {
        (self.width as u64).saturating_mul(self.height as u64)
    }

    pub const fn right(self) -> i32 {
        self.x.saturating_add(self.width as i32)
    }

    pub const fn bottom(self) -> i32 {
        self.y.saturating_add(self.height as i32)
    }

    pub const fn center(self) -> (i32, i32) {
        (
            self.x.saturating_add((self.width / 2) as i32),
            self.y.saturating_add((self.height / 2) as i32),
        )
    }

    pub const fn contains(self, px: i32, py: i32) -> bool {
        !self.is_empty() && px >= self.x && px < self.right() && py >= self.y && py < self.bottom()
    }

    pub fn union(self, other: Self) -> Self {
        if self.is_empty() {
            return other;
        }
        if other.is_empty() {
            return self;
        }
        let x0 = self.x.min(other.x);
        let y0 = self.y.min(other.y);
        let x1 = self.right().max(other.right());
        let y1 = self.bottom().max(other.bottom());
        Self {
            x: x0,
            y: y0,
            width: x1.saturating_sub(x0).max(0) as u32,
            height: y1.saturating_sub(y0).max(0) as u32,
        }
    }

    /// Expands the rectangle by `pad` pixels on every side and clamps to `[0..bounds_w, 0..bounds_h]`.
    pub fn expand_clamped(self, pad: u32, bounds_w: u32, bounds_h: u32) -> Self {
        if self.is_empty() || bounds_w == 0 || bounds_h == 0 {
            return Self::default();
        }
        let pad_i = pad as i32;
        let max_x = bounds_w as i32;
        let max_y = bounds_h as i32;
        let x0 = self.x.saturating_sub(pad_i).clamp(0, max_x);
        let y0 = self.y.saturating_sub(pad_i).clamp(0, max_y);
        let x1 = self.right().saturating_add(pad_i).clamp(x0, max_x);
        let y1 = self.bottom().saturating_add(pad_i).clamp(y0, max_y);
        Self {
            x: x0,
            y: y0,
            width: (x1 - x0) as u32,
            height: (y1 - y0) as u32,
        }
    }

    /// Squared Euclidean distance from `(px, py)` to the nearest point inside this rectangle (0 if inside).
    pub fn squared_distance_to_point(self, px: i32, py: i32) -> i64 {
        let rx = if self.width == 0 {
            self.x
        } else {
            px.clamp(self.x, self.right().saturating_sub(1))
        };
        let ry = if self.height == 0 {
            self.y
        } else {
            py.clamp(self.y, self.bottom().saturating_sub(1))
        };
        let dx = i64::from(px) - i64::from(rx);
        let dy = i64::from(py) - i64::from(ry);
        dx * dx + dy * dy
    }
}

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
    /// Return a full screenshot of the settled surface alongside batch metadata.
    Screenshot,
    /// Return compact semantic delta + a foveated delta-crop screenshot of `changed_bbox`
    /// when changed area <= 45% of viewport, falling back to full viewport when > 45%.
    Foveated,
    /// Return both semantic snapshot/delta and a full screenshot in the same RPC.
    SnapshotAndScreenshot,
    /// Return only step outcomes and metadata without capturing DOM/AX or pixels.
    None,
}

impl ComputerObserveMode {
    pub const ALL: &[&str] = &[
        "delta",
        "snapshot",
        "screenshot",
        "foveated",
        "snapshot_and_screenshot",
        "none",
    ];

    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "delta" => Some(Self::Delta),
            "snapshot" => Some(Self::Snapshot),
            "screenshot" => Some(Self::Screenshot),
            "foveated" | "delta_crop" => Some(Self::Foveated),
            "snapshot_and_screenshot" | "both" => Some(Self::SnapshotAndScreenshot),
            "none" => Some(Self::None),
            _ => None,
        }
    }

    pub const fn wants_screenshot(self) -> bool {
        matches!(
            self,
            Self::Screenshot | Self::Foveated | Self::SnapshotAndScreenshot
        )
    }

    pub const fn wants_foveated(self) -> bool {
        matches!(self, Self::Foveated)
    }

    pub const fn wants_semantic(self) -> bool {
        matches!(
            self,
            Self::Delta | Self::Snapshot | Self::Foveated | Self::SnapshotAndScreenshot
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
    AmbiguousTarget,
    AssertionFailed,
}

impl ComputerBatchAbortReason {
    /// Returns `true` when this abort reason represents an execution failure that should
    /// surface `is_error: true` / non-zero CLI exit code (while preserving partial payload).
    pub const fn is_hard_error(self) -> bool {
        matches!(
            self,
            Self::CrossOriginNavigation
                | Self::Timeout
                | Self::StepFailed
                | Self::AmbiguousTarget
                | Self::AssertionFailed
        )
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "navigation" => Some(Self::Navigation),
            "cross_origin_navigation" => Some(Self::CrossOriginNavigation),
            "dialog" => Some(Self::Dialog),
            "popup" => Some(Self::Popup),
            "no_effect" => Some(Self::NoEffect),
            "timeout" => Some(Self::Timeout),
            "step_failed" => Some(Self::StepFailed),
            "ambiguous_target" => Some(Self::AmbiguousTarget),
            "assertion_failed" => Some(Self::AssertionFailed),
            _ => None,
        }
    }
}

/// Inspects a serialized batch result JSON object and returns `true` when it aborted with
/// a hard error (used by CLI and agent tool layers so partial payloads still halt multi-call turns).
pub fn batch_result_is_hard_error(data: &serde_json::Value) -> bool {
    if !data
        .get("aborted")
        .and_then(|v| v.as_bool())
        .unwrap_or(false)
    {
        return false;
    }
    data.get("abortReason")
        .and_then(|v| v.as_str())
        .and_then(ComputerBatchAbortReason::parse)
        .is_some_and(ComputerBatchAbortReason::is_hard_error)
}

fn parse_origin_parts(origin: &str) -> Option<(String, String, Option<u16>)> {
    let (scheme, rest) = origin.trim().split_once("://")?;
    if scheme.is_empty()
        || !scheme
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'+' || b == b'-' || b == b'.')
    {
        return None;
    }
    let authority = match rest.find(['/', '?', '#']) {
        Some(idx) => &rest[..idx],
        None => rest,
    };
    if authority.is_empty()
        || authority.contains('@')
        || authority.contains('[')
        || authority.contains(']')
    {
        return None;
    }
    let scheme = scheme.to_ascii_lowercase();
    let (host_raw, mut port) = if let Some((host_part, port_part)) = authority.rsplit_once(':') {
        if port_part.is_empty() || !port_part.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        let parsed: u16 = port_part.parse().ok()?;
        (host_part, Some(parsed))
    } else {
        (authority, None)
    };
    if matches!(
        (scheme.as_str(), port),
        ("http", Some(80)) | ("https", Some(443))
    ) {
        port = None;
    }
    let host = host_raw
        .strip_suffix('.')
        .unwrap_or(host_raw)
        .to_ascii_lowercase();
    if host.is_empty() {
        return None;
    }
    Some((scheme, host, port))
}

fn is_valid_dns_label(label: &str) -> bool {
    !label.is_empty()
        && label.len() <= 63
        && !label.starts_with('-')
        && !label.ends_with('-')
        && label
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-')
}

fn is_valid_dns_host(host: &str) -> bool {
    !host.is_empty() && host.len() <= 253 && host.split('.').all(is_valid_dns_label)
}

/// Parses `origin` and returns `(scheme, host, port)` when the host is a valid
/// `.localhost` root host (non-empty label before `.localhost`, valid DNS host).
pub fn parse_localhost_root_origin(origin: &str) -> Option<(String, String, Option<u16>)> {
    let (scheme, host, port) = parse_origin_parts(origin)?;
    if host.len() <= ".localhost".len() || !host.ends_with(".localhost") {
        return None;
    }
    if !is_valid_dns_host(&host) {
        return None;
    }
    Some((scheme, host, port))
}

/// Returns `true` iff `live` is a same-root-host `.localhost` subdomain of `expected`:
/// identical scheme and port, `expected` host ends with `.localhost` with a non-empty
/// root label before it (bare `localhost` never matches), `live` host ends with
/// `.<expected_host>` at an exact dot boundary, and the subdomain prefix consists of
/// valid DNS labels. Public domains never match (`sub.example.com` vs `example.com` fails).
pub fn is_same_localhost_subdomain_origin(live: &str, expected: &str) -> bool {
    let Some((live_scheme, live_host, live_port)) = parse_origin_parts(live) else {
        return false;
    };
    let Some((exp_scheme, exp_host, exp_port)) = parse_origin_parts(expected) else {
        return false;
    };
    if live_scheme != exp_scheme || live_port != exp_port {
        return false;
    }
    if exp_host.len() <= ".localhost".len() || !exp_host.ends_with(".localhost") {
        return false;
    }
    if !is_valid_dns_host(&exp_host) || !is_valid_dns_host(&live_host) {
        return false;
    }
    let suffix = format!(".{exp_host}");
    let Some(prefix) = live_host.strip_suffix(&suffix) else {
        return false;
    };
    !prefix.is_empty() && prefix.split('.').all(is_valid_dns_label)
}

/// Canonical origin guard comparing a caller-supplied `expected_origin` against a normalized
/// live origin string. Returns `Err` prefixed with `PREVIEW_ORIGIN_MISMATCH_PREFIX` on mismatch.
pub fn verify_origin_match(
    live_origin: Option<&str>,
    expected_origin: Option<&str>,
) -> Result<(), String> {
    let Some(expected) = expected_origin.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(());
    };
    if live_origin == Some(expected) {
        return Ok(());
    }
    if live_origin
        .and_then(parse_origin_parts)
        .zip(parse_origin_parts(expected))
        .is_some_and(|(live_parts, exp_parts)| live_parts == exp_parts)
    {
        return Ok(());
    }
    if live_origin.is_some_and(|live| is_same_localhost_subdomain_origin(live, expected)) {
        return Ok(());
    }
    Err(format!(
        "{PREVIEW_ORIGIN_MISMATCH_PREFIX}page origin changed (expected {expected}, got {})",
        live_origin.unwrap_or("unknown")
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn observe_mode_and_abort_reason_contracts() {
        assert_eq!(ComputerObserveMode::default(), ComputerObserveMode::Delta);
        assert_eq!(
            ComputerObserveMode::parse("foveated"),
            Some(ComputerObserveMode::Foveated)
        );
        assert_eq!(
            ComputerObserveMode::parse("snapshot_and_screenshot"),
            Some(ComputerObserveMode::SnapshotAndScreenshot)
        );
        assert!(ComputerObserveMode::Foveated.wants_screenshot());
        assert!(ComputerObserveMode::Foveated.wants_foveated());
        assert!(ComputerObserveMode::Foveated.wants_semantic());
        assert!(ComputerObserveMode::Screenshot.wants_screenshot());
        assert!(!ComputerObserveMode::Screenshot.wants_semantic());
        assert!(!ComputerObserveMode::None.wants_semantic());

        assert!(ComputerBatchAbortReason::StepFailed.is_hard_error());
        assert!(ComputerBatchAbortReason::CrossOriginNavigation.is_hard_error());
        assert!(ComputerBatchAbortReason::AmbiguousTarget.is_hard_error());
        assert!(!ComputerBatchAbortReason::Navigation.is_hard_error());
        assert!(!ComputerBatchAbortReason::Dialog.is_hard_error());

        let hard = serde_json::json!({ "aborted": true, "abortReason": "step_failed" });
        let soft = serde_json::json!({ "aborted": true, "abortReason": "navigation" });
        let clean = serde_json::json!({ "aborted": false });
        assert!(batch_result_is_hard_error(&hard));
        assert!(!batch_result_is_hard_error(&soft));
        assert!(!batch_result_is_hard_error(&clean));
    }

    #[test]
    fn screen_rect_geometry_and_origin_guard() {
        let a = ScreenRect::new(10, 20, 40, 30);
        let b = ScreenRect::new(30, 10, 50, 60);
        let u = a.union(b);
        assert_eq!(u, ScreenRect::new(10, 10, 70, 60));
        assert!(a.contains(10, 20));
        assert!(!a.contains(50, 50));
        assert_eq!(a.squared_distance_to_point(25, 30), 0);
        assert_eq!(a.squared_distance_to_point(7, 20), 9);

        let expanded = a.expand_clamped(25, 100, 100);
        assert_eq!(expanded, ScreenRect::new(0, 0, 75, 75));

        assert!(
            verify_origin_match(Some("http://localhost:3000"), Some("http://localhost:3000"))
                .is_ok()
        );
        let err = verify_origin_match(Some("https://evil.example"), Some("http://localhost:3000"))
            .unwrap_err();
        assert!(err.starts_with(PREVIEW_ORIGIN_MISMATCH_PREFIX));
    }

    #[test]
    fn verify_origin_match_rejects_unparseable_origins() {
        assert!(
            verify_origin_match(Some("file:///etc/passwd"), Some("http://[::1]:3000")).is_err()
        );
        assert!(verify_origin_match(Some("null"), Some("http://[::1]:3000")).is_err());
        assert!(verify_origin_match(Some("http://[::1]:3000"), Some("http://[::1]:3000")).is_ok());
    }

    #[test]
    fn localhost_subdomain_origin_allows_same_root_only() {
        let expected = "http://docklyx.localhost:3000";
        for live in [
            "http://tenant.docklyx.localhost:3000",
            "http://a.b.docklyx.localhost:3000",
            "http://docklyx.localhost:3000",
        ] {
            assert!(
                is_same_localhost_subdomain_origin(live, expected) || live == expected,
                "should allow {live}"
            );
            assert!(
                verify_origin_match(Some(live), Some(expected)).is_ok(),
                "{live}"
            );
        }
        for (live, exp) in [
            // Suffix spoof: no dot boundary before expected host.
            ("http://notdocklyx.localhost:3000", expected),
            ("http://other.localhost:3000", expected),
            // Bare localhost expected never matches a subdomain.
            ("http://evil.localhost:3000", "http://localhost:3000"),
            ("http://tenant.localhost:3000", "http://localhost:3000"),
            // Port / scheme mismatch.
            ("http://tenant.docklyx.localhost:4000", expected),
            ("https://tenant.docklyx.localhost:3000", expected),
            ("http://tenant.docklyx.localhost", expected),
            // Public domains never loosen.
            ("https://sub.example.com", "https://example.com"),
            ("https://example.com.evil.com", "https://example.com"),
            // Invalid DNS-label prefixes.
            ("http://-bad.docklyx.localhost:3000", expected),
            ("http://bad-.docklyx.localhost:3000", expected),
            ("http://a..docklyx.localhost:3000", expected),
            ("http://.docklyx.localhost:3000", expected),
        ] {
            assert!(
                !is_same_localhost_subdomain_origin(live, exp),
                "should reject {live} vs {exp}"
            );
            let err = verify_origin_match(Some(live), Some(exp)).unwrap_err();
            assert!(err.starts_with(PREVIEW_ORIGIN_MISMATCH_PREFIX), "{live}");
        }
        // No-port localhost roots still match subdomains on the same (absent) port.
        assert!(!is_same_localhost_subdomain_origin(
            "https://app.localhost",
            "https://web.localhost"
        ));
        assert!(is_same_localhost_subdomain_origin(
            "https://tenant.web.localhost",
            "https://web.localhost"
        ));
    }
}
