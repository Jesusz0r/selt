//! Selt native Rust agent kernel (`selt-agent`).
//!
//! Pure domain crate (zero UI dependencies): providers, auth store compatibility,
//! deterministic Zone 1 front matter, skills, append-only session bundles,
//! reclamation/compaction planners, prompt-cache accounting, stall & No Quiet
//! Wins safety guards, tool eligibility/batching, wire protocols, core tools,
//! sidecar writer, and agent execution loop.
#![forbid(unsafe_code)]

pub mod auth;
pub mod cache;
pub mod cache_policy;
pub mod catalog;
pub mod compaction;
pub mod engine;
mod engine_compaction;
mod engine_completion;
pub mod engine_runtime;
mod engine_subagents;
pub mod front_matter;
pub mod hash;
pub mod host;
pub mod host_images;
pub mod mcp;
pub mod models;
pub mod oauth;
pub mod permissions;
pub mod prefs;
pub mod projection;
pub mod protocol;
pub mod providers;
pub mod quiet_wins;
pub mod rates;
pub mod reclaim;
pub mod retry;
pub mod session;
pub mod sidecar;
pub mod skills;
pub mod stall;
pub mod subagents;
pub mod tool_dispatch;
pub mod tool_eligibility;
pub mod tools;
pub mod trace;
pub mod tui;
