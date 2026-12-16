//! Shared contracts, validation, preferences, and crash-durability helpers
//! for Selt. Pure Rust with zero UI framework dependencies.

pub mod commands;
pub mod durable_write;
pub mod fsync;
pub mod github_ref;
pub mod permissions;
pub mod plan_task;
pub mod preferences;
pub mod preview_shm;
pub mod project_keys;
pub mod review_hunk;
pub mod subagent_approval;
pub mod subagent_wire;
pub mod web_preview;
