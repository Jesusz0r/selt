//! Domain runtime for Selt: workspace management, single-writer leases,
//! filesystem watching, quick-open/content search, durable editor drafts,
//! and LSP client orchestration. Zero UI framework dependencies.

pub mod drafts;
pub mod leases;
pub mod lsp;
pub mod search;
pub mod watcher;
pub mod workspace;
