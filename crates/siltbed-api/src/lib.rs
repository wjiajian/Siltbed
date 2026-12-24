//! What an agent may ask of `memoryd` (§3.14).
//!
//! Approval, locking and hard delete live in `siltbed-human-api`, which `siltbed-mcp` does not
//! depend on. Do not re-export `siltbed_rpc::Connector` here: it can post to any route.

pub mod agent;
pub mod scene;

pub use siltbed_core::api::rpc::{HelloResponse, RPC_VERSION};
pub use siltbed_rpc::{ApiError, DAEMON_LOG_FILENAME, routes};
