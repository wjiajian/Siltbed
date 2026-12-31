//! SQLite storage layer for Siltbed (`store.db` truth store + `index.db` rebuildable index).
//!
//! This is the **only** crate in the workspace that depends on `rusqlite`.

mod backup;
mod egress;
mod evidence;
mod imports;
mod index;
mod index_render;
mod ingest;
mod maintenance;
mod memory;
mod open;
mod projects;
mod purge;
mod queries;
mod reflect;
mod search;
mod sessions;
pub mod t3;
#[cfg(test)]
mod tests;
mod truth;
mod types;
mod undo;
mod vectors;
mod verify;
mod wal_check;

pub use backup::{
    BackupInfo, BackupOutcome, DEFAULT_BACKUP_KEEP, MAX_BACKUP_TIMESTAMP_MS, RestoreReport,
    RotateBackupsReport, create_backup, list_backups, list_quarantine_names, restore_backup,
    rotate_backups,
};
pub use egress::{
    AuthorizedDocumentGroup, AuthorizedQueryBatch, ConsentValidationError, DocumentGroupItem,
    EgressDecision, EgressGrant, EgressGroupAbort, QueryProjectCheck, WithholdReason,
    authorize_document_group, authorize_query_batch, check_entity_egress_in_truth,
    compute_egress_scope_stats, is_egress_text_secret_free, list_embedding_projects,
    validate_consent_projects,
};
pub use imports::{ImportOutcome, ImportRequest};
pub use index::{
    CATCH_UP_BATCH_SIZE, CatchUpReport, IndexMismatchReason, IndexOpenOutcome, IndexStore,
    RebuildReport,
};
pub use ingest::{
    AttributionCandidate, AttributionReport, IngestBatch, IngestOutcome, IngestReport,
    InvalidBatchReason, SessionInput, SourceFile, SourceState,
};
pub use maintenance::{
    CleanupStepStatus, PurgeCleanupReport, StartupMaintenanceReport, finish_purge,
};
pub use open::SourceProviderStats;
pub use projects::{
    AliasConflict, EncodedProjectIndex, EnsureProjectOutcome, EnsureProjectReport,
    MAX_MERGE_CHAIN_DEPTH, ProjectIdentity,
};
pub use purge::{
    DeletedMemoryNotice, DeletedMemoryReason, MAX_PURGE_PREVIEW_EXCERPT_CHARS,
    MAX_PURGE_PREVIEW_ITEMS, PurgeEventPreview, PurgeMemoryPreview, PurgeOutcome, PurgePlan,
    PurgePlanOutcome, PurgePlanPreview, PurgeProjectPreview, PurgeReport, PurgeSessionPreview,
    PurgeTarget, RetainedMemoryNotice, RetainedMemoryReason, SUPERSEDER_PURGED_REASON,
};
pub use queries::PageSnapshot;
pub use reflect::{ReflectPreviewScopeStats, is_cwd_inside_reflect_run_dir_path};
pub use search::{
    EventHit, EventSessionRef, MemoryHit, RecallHit, RecallHitItem, RecallOutcome, RecallRequest,
    RecallResult, SemanticRecallInput, count_events_sharing_text, recall, recall_with_semantic,
};
pub use siltbed_core::api::human::{AccessPolicy, SourceSetting};
pub use siltbed_core::lexical::INDEX_TOKENIZER_VERSION;
pub use siltbed_core::model::{AgentAccessMode, SourceProvider};
pub use siltbed_core::recall::{
    ExcludeSession, RecallInvalidReason, RecallLayer, RecallProjectFilter, RecallTrustTier, Snippet,
};
pub use siltbed_core::reflect::{
    ReflectAbortReason, ReflectCandidate, ReflectCandidatesRequest, ReflectCandidatesResponse,
    ReflectConsent, ReflectConsentSetRequest, ReflectConsentSource, ReflectConsentState,
    ReflectConsentValidationError, ReflectDropReason, ReflectDroppedProposal, ReflectEngineKind,
    ReflectExistingMemory, ReflectMaterial, ReflectMaterialChunk, ReflectMaterialOutcome,
    ReflectMaterialRequest, ReflectProposalInput, ReflectSessionRecord, ReflectSessionState,
    ReflectStatusCounts, ReflectStatusCountsRequest, ReflectTurn, ReflectWrittenProposal,
    WriteReflectProposalsOutcome, WriteReflectProposalsReport, WriteReflectProposalsRequest,
};
pub use t3::{T3Reader, T3Unavailable};
pub use truth::{
    StoreIdentity, TruthStore, probe_access_policy, probe_embedding_consent, probe_reflect_consent,
    probe_source_settings,
};
pub use types::{
    ApproveOutcome, ArchiveOutcome, ArchiveRequest, BatchDismissOutcome, BootstrapQuery,
    DismissArchiveOutcome, DismissOutcome, EffectiveVersionReviewInfo, EvidenceSummary,
    ExpectedMemoryState, ExpectedSupersedeTarget, MemoryRefInput, PendingArchiveProposal,
    PendingReviewFilter, PendingReviewItem, PinOutcome, RememberOutcome, RememberRequest,
    RememberVersionState, RestoreOutcome, RevokeOutcome, SupersedeDecision,
    SupersedeTargetSnapshot, UnpinOutcome, ValidationFailure,
};
pub use undo::{
    UNDO_SESSION_REASON_PREFIX, UndoAction, UndoMemoryPlan, UndoMemoryResult, UndoPlan,
    UndoSessionOutcome, UndoSessionPlanOutcome, UndoSessionReport, UndoSkipReason,
    UndoSkippedMemory,
};
pub use vectors::{
    ChunkText, CommitReport, EntityTexts, EntityVectors, MAX_VECTOR_FAILURES, PartVector,
    VECTOR_STORE_VERSION, VectorEntity, VectorHit, VectorProgress, VectorStore,
    remove_other_vector_stores,
};
pub use verify::{VerifyBatchReport, VerifyPosition, VerifyProgress};

use std::str::FromStr;

use siltbed_core::redact::RedactError;
use thiserror::Error;

/// Minimum required SQLite version (3.51.3 fixes a WAL corruption defect in 3.7.0..=3.51.2).
pub const MIN_SQLITE_VERSION_NUMBER: i32 = 3_051_003;
pub const STORE_SCHEMA_VERSION: u32 = 6;
pub const INDEX_RENDER_VERSION: u32 = 2;

#[derive(Debug, Error)]
pub enum StoreError {
    #[error("SQLite version {found} ({found_num}) is below minimum required 3.51.3")]
    SqliteTooOld { found: String, found_num: i32 },
    #[error("unsupported store schema version {found} (expected <= {STORE_SCHEMA_VERSION})")]
    UnsupportedSchemaVersion { found: u32 },
    #[error("failed to generate cryptographic random bytes: {0}")]
    RandomFailed(String),
    #[error("redaction_failed: {0}")]
    RedactionFailed(#[from] RedactError),
    #[error("corrupt stored data in {context}")]
    CorruptData { context: &'static str },
    #[error("failed to enable SQLite WAL journal mode (actual mode: {actual})")]
    WalModeFailed { actual: String },
    #[error("index mismatch ({reason})")]
    IndexMismatch { reason: IndexMismatchReason },
    #[error("index path is not a regular file ({context})")]
    InvalidIndexPath { context: &'static str },
    #[error("attempted write operation on a read-only index handle")]
    IndexReadOnly,
    #[error("vector store error ({reason})")]
    VectorStore { reason: &'static str },
    #[error("truth store database is corrupt ({reason})")]
    StoreCorrupt { reason: &'static str },
    #[error("truth store database is missing while prior usage traces exist")]
    StoreMissing,
    #[error("truth store database already exists at target path")]
    StoreAlreadyExists,
    #[error("unsafe or unexpected storage path in {context}")]
    UnsafePath { context: &'static str },
    #[error("invalid timestamp for {context}")]
    InvalidTimestamp { context: &'static str },
    #[error("memory state changed since caller observed it")]
    MemoryChanged,
    #[error("i/o error: {0}")]
    Io(#[from] std::io::Error),
    #[error("sqlite error: {0}")]
    Sqlite(#[from] rusqlite::Error),
}

impl StoreError {
    /// Why nothing more may be written to the truth store, if this error says it is damaged.
    pub fn corruption(&self) -> Option<&'static str> {
        match self {
            Self::StoreCorrupt { reason } => Some(reason),
            Self::Sqlite(err) => match err.sqlite_error_code()? {
                rusqlite::ErrorCode::DatabaseCorrupt => Some("sqlite_corrupt"),
                rusqlite::ErrorCode::NotADatabase => Some("sqlite_notadb"),
                _ => None,
            },
            _ => None,
        }
    }

    /// Whether the data being handled caused this error, so that other data may still go through.
    /// A full disk, for example, fails everything.
    pub fn concerns_only_the_data(&self) -> bool {
        match self {
            Self::CorruptData { .. }
            | Self::RedactionFailed(_)
            | Self::InvalidTimestamp { .. }
            | Self::MemoryChanged => true,
            Self::Sqlite(err) => matches!(
                err.sqlite_error_code(),
                Some(
                    rusqlite::ErrorCode::ConstraintViolation
                        | rusqlite::ErrorCode::TypeMismatch
                        | rusqlite::ErrorCode::TooBig
                )
            ),
            _ => false,
        }
    }
}

/// Read a stored name, such as one of the kinds of author.
pub(crate) fn parse_stored<T: FromStr>(name: &str, context: &'static str) -> Result<T, StoreError> {
    name.parse()
        .map_err(|_| StoreError::CorruptData { context })
}

/// Read JSON that the store itself has written.
pub(crate) fn parse_json<T: serde::de::DeserializeOwned>(
    json: &str,
    context: &'static str,
) -> Result<T, StoreError> {
    serde_json::from_str(json).map_err(|_| StoreError::CorruptData { context })
}

/// Assert that the linked/bundled SQLite runtime satisfies `>= 3.51.3`.
pub fn assert_sqlite_version() -> Result<String, StoreError> {
    let num = rusqlite::version_number();
    let version = rusqlite::version().to_string();
    if num < MIN_SQLITE_VERSION_NUMBER {
        return Err(StoreError::SqliteTooOld {
            found: version,
            found_num: num,
        });
    }
    Ok(version)
}
