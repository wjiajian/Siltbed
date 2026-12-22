//! Provider-agnostic traits and normalized intermediate event types for L1 ingestion.
//!
//! This crate intentionally does **not** depend on `rusqlite` or `siltbed-store` so
//! community contributors can develop and unit-test adapters in complete isolation.

use std::path::PathBuf;

use serde::{Deserialize, Serialize};
use siltbed_core::model::{AuthorKind, OriginKind, TranscriptRole};
use thiserror::Error;

/// Lightweight summary of a tool call without storing full tool outputs or raw reasoning.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolAction {
    pub kind: String,
    pub tool: String,
    pub target: String,
    pub ok: Option<bool>,
}

/// Byte/char span inside a human message identified as pasted/quoted external material.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct QuotedSpan {
    pub char_start: usize,
    pub char_end: usize,
}

/// Normalized L1 intermediate event emitted by a `TranscriptAdapter`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NormalizedEvent {
    pub provider: String,
    pub native_session_id: String,
    pub dedupe_key: String,
    pub native_event_id: Option<String>,
    pub ordinal: i64,
    pub inherited: bool,
    pub role: TranscriptRole,
    pub author_kind: AuthorKind,
    pub author_basis: String,
    pub author_rule_version: i64,
    pub origin_kind: OriginKind,
    pub text: String,
    pub quoted_spans: Vec<QuotedSpan>,
    pub actions: Vec<ToolAction>,
    /// Allowlisted vendor metadata required to recompute `author_kind` when rules evolve.
    pub vendor_meta: serde_json::Value,
    pub parser_version: i64,
    pub occurred_at: Option<i64>,
}

/// Coverage/anomaly report emitted when a parser encounters unknown line shapes or errors.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IngestIssue {
    pub position: String,
    pub reason: String,
    pub line_type: Option<String>,
    pub shape: Option<String>,
    pub byte_len: usize,
    pub redacted_snippet: Option<String>,
}

/// Opaque persisted cursor for incremental streaming ingestion.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SourceCursor {
    pub byte_offset: u64,
    pub extra: serde_json::Value,
}

/// Output of parsing one incremental batch from a vendor log source.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ParseBatch {
    pub events: Vec<NormalizedEvent>,
    pub issues: Vec<IngestIssue>,
    pub next_cursor: SourceCursor,
}

/// Discovered log source descriptor.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiscoveredSource {
    pub provider: String,
    pub locator: PathBuf,
}

/// Enrichment metadata supplied asynchronously by an optional host enricher (e.g. T3 Code).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionEnrichment {
    pub provider: String,
    pub native_session_id: String,
    pub title: Option<String>,
    pub parent_provider: Option<String>,
    pub parent_native_session_id: Option<String>,
    pub workspace_root: Option<String>,
}

#[derive(Debug, Error)]
pub enum AdapterError {
    #[error("adapter I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("unsupported or drifted vendor schema: {0}")]
    SchemaDrift(String),
    #[error("line exceeded maximum allowed byte budget ({actual} > {limit})")]
    LineTooLong { actual: usize, limit: usize },
}

/// Implemented per vendor (`claude/`, `codex/`, `antigravity/`, etc.) after Phase 0 verification.
pub trait TranscriptAdapter: Send + Sync {
    /// Stable lowercase identifier, e.g. `"claude_code"`, `"codex"`, `"antigravity"`.
    fn provider_id(&self) -> &'static str;

    /// Monotonic parser version bumped whenever extraction logic changes.
    fn parser_version(&self) -> i64;

    /// Stream-parse new complete records from `source` starting at `cursor`.
    fn parse_incremental(
        &self,
        source: &DiscoveredSource,
        cursor: &SourceCursor,
    ) -> Result<ParseBatch, AdapterError>;
}

/// Optional read-only metadata enricher (e.g., cross-provider parent-child linkage and author attribution).
pub trait MetadataEnricher: Send + Sync {
    fn enricher_id(&self) -> &'static str;

    /// Check whether this host environment is present and schema-compatible.
    fn probe_available(&self) -> bool;

    /// Read-only lookup of enrichment records; must fail softly on lock or schema drift.
    fn collect_enrichments(&self) -> Result<Vec<SessionEnrichment>, AdapterError>;
}
