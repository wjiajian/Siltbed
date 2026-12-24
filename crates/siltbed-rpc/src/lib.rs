//! Connection to `memoryd`: HTTP over a Unix socket, `/v1/*` paths and error codes (§3.14).
//!
//! [`Connector`] can post to any route, so `siltbed-mcp` must not depend on this crate. It gets
//! `siltbed_api::agent::AgentClient`, which keeps its connector private.

mod connector;
mod error;
pub mod routes;

pub use connector::{Connector, DAEMON_LOG_FILENAME};
pub use error::ApiError;
pub use siltbed_core::api::rpc::{HelloResponse, RPC_VERSION};
