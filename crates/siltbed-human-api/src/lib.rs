//! What only a person may ask of `memoryd`: review, approval, locking, hard delete and upkeep
//! (§3.14). For the `silt` commands and the later desktop app; never a dependency of `siltbed-mcp`.

mod client;

#[cfg(all(test, unix))]
mod tests;

pub use client::HumanClient;
