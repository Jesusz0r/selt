//! Selt native Rust agent kernel (`selt-agent`).
//!
//! Pure domain crate (zero UI dependencies): providers, auth store compatibility,
//! deterministic Zone 1 front matter, skills, append-only session bundles,
//! reclamation/compaction planners, prompt-cache accounting, stall & No Quiet
//! Wins safety guards, and tool eligibility/batching.
#![forbid(unsafe_code)]

pub mod auth;
pub mod cache;
pub mod compaction;
pub mod front_matter;
pub mod hash;
pub mod models;
pub mod providers;
pub mod quiet_wins;
pub mod reclaim;
pub mod session;
pub mod skills;
pub mod stall;
pub mod tool_dispatch;
pub mod tool_eligibility;
