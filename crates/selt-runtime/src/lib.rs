//! Domain runtime for Selt: workspace management, single-writer leases,
//! filesystem watching, quick-open/content search, durable editor drafts,
//! LSP client orchestration, PTY terminal sessions, sidecar tailing, and
//! agent activity reduction. Zero UI framework dependencies.

pub mod activity;
pub mod app_update;
pub mod candidate_sandbox;
pub mod cli_install;
pub mod cli_server;
pub mod commit_message;
pub mod companion;
pub mod companion_tunnel;
pub mod drafts;
pub mod external_cli;
pub mod github;
pub mod leases;
pub mod lsp;
pub mod os_notify;
pub mod permissions_store;
pub mod plan_board;
pub mod preview;
pub(crate) mod process_cleanup;
pub mod project_claims;
pub mod roster;
pub mod scheduler;
pub mod search;
pub mod secret_vault;
pub mod session_retention;
pub mod session_search;
mod shell_env;
pub mod sidecar;
pub mod sound;
pub mod subagent_host;
pub mod terminal;
pub mod timeline;
pub mod verify;
pub mod watcher;
pub mod workspace;
pub mod workspace_layout;
pub mod worldline_evidence;
pub mod worldline_journal;
pub mod worldlines;
