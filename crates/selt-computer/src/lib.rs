//! Shared Computer Use algorithms and wire contracts for Selt.
//!
//! Pure Rust (`#![forbid(unsafe_code)]`, zero UI or OS dependencies) shared across
//! Web Preview (`selt-browser-engine`) and future Desktop Computer Use (`selt-desktop-engine`):
//! - `protocol`: observation modes, abort reasons, screen geometry, timeout profiles, origin guards.
//! - `tile_diff`: scale-invariant adaptive `TileGrid`, periodic background-noise mask, and foveated crop planner.
//! - `settle`: two-phase causal settle state machine (input-ack + noise-masked quiescence + slow-nav extension).
//! - `intent`: local semantic intent resolver with confidence-margin gating + magnetic coordinate snapping.
//! - `memory`: zero-PII self-healing multi-locator fingerprints and bounded per-origin affordance memory.

#![forbid(unsafe_code)]

pub mod icon_hash;
pub mod intent;
pub mod memory;
pub mod menu;
pub mod protocol;
pub mod reflex;
pub mod settle;
pub mod tile_diff;

pub use icon_hash::{
    DEFAULT_ICON_MAX_HAMMING, IconLandmark, IconSignature, OcrTextSpan, ScreenTextMap,
    compute_gradient_dhash_rgba, find_icon_in_region_rgba, hamming_distance,
};
pub use intent::{
    DEFAULT_MAGNETIC_SNAP_RADIUS, INTENT_MIN_CONFIDENCE, INTENT_MIN_MARGIN, IntentCandidate,
    IntentQuery, IntentResolution, MagneticSnapResult, SemanticNode, magnetic_snap, resolve_intent,
};
pub use memory::{LocatorFingerprint, RememberedTarget, UiMemory, heal_locator};
pub use menu::{
    MENU_MIN_CONFIDENCE, MENU_MIN_MARGIN, MenuCandidate, MenuCommand, MenuGraph, MenuQuery,
    MenuResolution, resolve_menu_command,
};
pub use protocol::{
    BATCH_AGENT_TOOL_TIMEOUT_MS, BATCH_CLI_SERVER_TIMEOUT_MS, BATCH_DOM_TIMEOUT_MS,
    COMPUTER_DELTA_MAX_BYTES, ComputerBatchAbortReason, ComputerObserveMode,
    DEFAULT_AGENT_TOOL_TIMEOUT_MS, DEFAULT_BATCH_BUDGET_MS, DEFAULT_CLI_SERVER_TIMEOUT_MS,
    DEFAULT_DOM_TIMEOUT_MS, DEFAULT_SETTLE_ANIMATION_CAP_MS, DEFAULT_SETTLE_MAX_MS,
    DEFAULT_SETTLE_NAVIGATION_MAX_MS, DEFAULT_SETTLE_QUIET_MS, FOVEATED_MAX_AREA_PCT,
    MAX_COMPUTER_BATCH_STEPS, PREVIEW_ORIGIN_MISMATCH_PREFIX, ScreenRect,
    batch_result_is_hard_error, is_same_localhost_subdomain_origin, parse_localhost_root_origin,
    verify_origin_match,
};
pub use reflex::{ProceduralReflex, ReflexStep, ReflexStore};
pub use settle::{
    CausalSettleConfig, CausalSettleMachine, SettleDecision, SettleReason, SettleReport,
    SettleSignals,
};
pub use tile_diff::{
    FoveatedDecision, TileDiffSummary, TileGrid, choose_tile_size, plan_foveated_crop,
};
