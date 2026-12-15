//! Streaming HTTP provider protocols, SSE framing, request serialization, and response parsing.

pub mod client;
pub mod request;
pub mod sse;
pub mod wire;
mod wire_compat;
