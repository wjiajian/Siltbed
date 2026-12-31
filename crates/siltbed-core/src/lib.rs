//! Pure domain types and business invariants for Siltbed.
//!
//! This crate intentionally performs **no I/O** (no filesystem, database, or network access).

pub mod api;
pub mod bootstrap;
pub mod budget;
pub mod chunk;
pub mod claims;
pub mod embedding;
pub mod hash;
pub mod ids;
pub mod ingest;
pub mod lexical;
pub mod model;
pub mod own_words;
pub mod page;
pub mod paths;
pub mod quote;
pub mod recall;
pub mod redact;
pub mod reflect;
pub mod t3;
pub mod time;
pub mod trust;

/// Serializes heavy timing-ratio and parallel worker-pool performance tests within
/// `siltbed-core` so 8-thread D2 matrices do not starve wall-clock D4 doubling checks.
#[cfg(test)]
pub(crate) static PERF_TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
