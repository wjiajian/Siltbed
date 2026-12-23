//! Single-transaction L1 batch ingestion (`TruthStore::ingest_batch`) per §3.8.
//!
//! Enforces cursor CAS, mandatory in-store redaction, tombstone
//! filtering on raw vendor keys (including `sessions.text_purged_at`), deterministic
//! `UUIDv8` IDs, version-gated event upsert with late-author updates, content-conflict
//! link isolation (M2A-01), per-record fault isolation via structure-only `ingest_issues`,
//! and replay idempotency.

use std::collections::{BTreeSet, HashMap, HashSet};

use rusqlite::{OptionalExtension, Transaction, params};
use siltbed_core::hash::{sha256_hex_prefixed, tombstone_event_hmac, tombstone_session_hmac};
use siltbed_core::ids::{EventId, ProjectId};
use siltbed_core::ingest::{
    INGEST_ISSUE_TTL_MS, IngestIssue, MAX_ALIAS_PATH_BYTES, MAX_INGEST_BATCH_EVENTS,
    MAX_VENDOR_META_STR_CHARS, NormalizedEvent, SourceCursor, ToolAction, derive_event_id,
    derive_session_id, event_content_hash, is_valid_event_key, is_valid_fingerprint,
    is_valid_issue_line_type, is_valid_issue_shape, is_valid_snake_code, is_valid_vendor_meta_key,
    normalize_alias_path,
};
use siltbed_core::model::{
    AuthorKind, OriginKind, QuotedSpan, is_valid_native_session_id, is_valid_provider,
};
use siltbed_core::redact::REDACTOR_VERSION;

use crate::memory::append_change_log;
use crate::projects::{resolve_merged_project, resolve_project_by_normalized_path};
use crate::truth::{TOMBSTONE_HMAC_KEY_BYTES, TruthStore, load_tombstone_hmac_key};
use crate::{StoreError, parse_json, parse_stored};

const LOCATOR_DIGEST_PREFIX: &str = "sha256:";

/// Maximum expired `ingest_issues` rows pruned opportunistically per batch (§3.8).
const INGEST_ISSUE_PRUNE_LIMIT: i64 = 100;

/// Session metadata declared in an [`IngestBatch`] (§3.8).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionInput {
    pub native_session_id: String,
    pub project_id: Option<ProjectId>,
    pub parent_native_session_id: Option<String>,
    pub title: Option<String>,
    pub cwd: Option<String>,
    pub vendor_meta: Option<serde_json::Value>,
    pub started_at: Option<i64>,
    pub last_event_at: Option<i64>,
}

/// Incremental L1 ingestion batch belonging to one `(provider, locator)` source (§3.8).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IngestBatch {
    pub provider: String,
    pub locator: String,
    /// `None` requires the source not to exist yet; `Some(c)` requires the stored cursor to be equal.
    pub expected_cursor: Option<SourceCursor>,
    pub next_cursor: SourceCursor,
    pub fingerprint: Option<String>,
    pub parser_version: i64,
    pub sessions: Vec<SessionInput>,
    pub events: Vec<NormalizedEvent>,
    pub issues: Vec<IngestIssue>,
}

/// Caller-side batch contract violation (returned as business outcome with zero writes, §3.8).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InvalidBatchReason {
    TooManyEvents { actual: usize, limit: usize },
    InvalidProvider,
    EmptyLocator,
    InvalidFingerprint,
    ContainsNul { field: &'static str },
    ProviderMismatch,
    UndeclaredSession,
    DuplicateSessionDeclaration,
    ProjectNotFound,
}

/// Counts and affected events produced by a committed [`TruthStore::ingest_batch`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IngestReport {
    pub source_id: i64,
    /// The cursor as stored (identical to `next_cursor`).
    pub cursor: SourceCursor,
    pub sessions_inserted: usize,
    pub sessions_updated: usize,
    pub events_inserted: usize,
    pub events_updated: usize,
    pub events_unchanged: usize,
    pub links_upserted: usize,
    pub issues_recorded: usize,
    pub skipped_tombstoned_sessions: usize,
    pub skipped_tombstoned_events: usize,
    pub skipped_tombstoned_issues: usize,
    pub skipped_invalid_events: usize,
    pub skipped_redaction_failed_events: usize,
    pub affected_event_ids: Vec<EventId>,
    pub commit_seq: Option<i64>,
}

/// Business outcome of [`TruthStore::ingest_batch`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IngestOutcome {
    Applied(IngestReport),
    /// Stored cursor did not match `expected_cursor`; zero writes.
    CursorConflict {
        current_cursor: Option<SourceCursor>,
    },
    /// Batch violated caller contract (`> 200` events, invalid fingerprint, etc.); zero writes.
    InvalidBatch(InvalidBatchReason),
}

/// Internal crash-injection points used strictly by §4 M2a transaction atomicity tests.
#[cfg(test)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CrashAfterStep {
    InsertSource,
    UpsertSessions,
    UpsertEvents,
    UpsertLinks,
    UpsertIssues,
    AdvanceCursor,
    AppendChangeLog,
}

#[derive(Debug, Clone)]
enum SessionResolution {
    Active {
        session_id: String,
        /// Text of this session was deleted; free-form fields are no longer accepted.
        text_purged: bool,
    },
    Tombstoned,
    Invalid,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum EventUpsertLinkAction {
    AllowLink,
    SkipLink,
}

struct StoredSourceRow {
    id: i64,
    fingerprint: Option<String>,
    cursor: SourceCursor,
    parser_version: i64,
    last_error: Option<String>,
}

struct StoredSessionRow {
    project_id: Option<String>,
    parent_session_id: Option<String>,
    title: Option<String>,
    cwd: Option<String>,
    vendor_meta: String,
    started_at: Option<i64>,
    last_event_at: Option<i64>,
    text_purged_at: Option<i64>,
}

struct StoredEventRow {
    parser_version: i64,
    author_rule_version: i64,
    redactor_version: i64,
    content_hash: Vec<u8>,
    author_kind: AuthorKind,
    author_basis: String,
    origin_kind: OriginKind,
    quoted_spans: Vec<QuotedSpan>,
}

#[derive(Debug, Clone)]
struct SafeIssueRecord {
    native_session_id: Option<String>,
    position: String,
    reason: String,
    line_type: Option<String>,
    shape: Option<String>,
    byte_len: i64,
}

struct PreparedEvent {
    event_id: String,
    native_event_id: Option<String>,
    role: siltbed_core::model::TranscriptRole,
    author_kind: AuthorKind,
    author_basis: String,
    author_rule_version: i64,
    origin_kind: OriginKind,
    redacted_text: String,
    mapped_spans: Vec<QuotedSpan>,
    mapped_spans_json: String,
    actions_json: String,
    vendor_meta_json: String,
    content_hash: [u8; 32],
    parser_version: i64,
    occurred_at: Option<i64>,
}

#[derive(Default)]
struct BatchAccum {
    sessions_inserted: usize,
    sessions_updated: usize,
    events_inserted: usize,
    events_updated: usize,
    events_unchanged: usize,
    links_upserted: usize,
    issues_recorded: usize,
    skipped_tombstoned_sessions: usize,
    skipped_tombstoned_events: usize,
    skipped_tombstoned_issues: usize,
    skipped_invalid_events: usize,
    skipped_redaction_failed_events: usize,
    changed_event_ids: BTreeSet<String>,
    internal_issues: Vec<SafeIssueRecord>,
}

impl BatchAccum {
    fn into_report(
        self,
        source_id: i64,
        cursor: SourceCursor,
        affected_event_ids: Vec<EventId>,
        commit_seq: Option<i64>,
    ) -> IngestReport {
        IngestReport {
            source_id,
            cursor,
            sessions_inserted: self.sessions_inserted,
            sessions_updated: self.sessions_updated,
            events_inserted: self.events_inserted,
            events_updated: self.events_updated,
            events_unchanged: self.events_unchanged,
            links_upserted: self.links_upserted,
            issues_recorded: self.issues_recorded,
            skipped_tombstoned_sessions: self.skipped_tombstoned_sessions,
            skipped_tombstoned_events: self.skipped_tombstoned_events,
            skipped_tombstoned_issues: self.skipped_tombstoned_issues,
            skipped_invalid_events: self.skipped_invalid_events,
            skipped_redaction_failed_events: self.skipped_redaction_failed_events,
            affected_event_ids,
            commit_seq,
        }
    }
}

struct RedactedSessionFields {
    title: Option<String>,
    cwd: Option<String>,
    vendor_meta: Option<String>,
}

struct PreparedBatchData {
    stored_locator: String,
    next_cursor_json: String,
    sessions: Vec<PreparedSessionInput>,
    events: Vec<PreparedEventOutcome>,
    caller_issues: Vec<PreparedCallerIssue>,
}

impl TruthStore {
    /// Atomically ingest one L1 batch for a single `(provider, locator)` source (§3.8).
    pub fn ingest_batch(
        &mut self,
        batch: &IngestBatch,
        now_ms: i64,
    ) -> Result<IngestOutcome, StoreError> {
        self.ingest_batch_inner(
            batch,
            now_ms,
            #[cfg(test)]
            None,
        )
    }

    #[cfg(test)]
    pub(crate) fn ingest_batch_crash_after(
        &mut self,
        batch: &IngestBatch,
        now_ms: i64,
        crash_step: CrashAfterStep,
    ) -> Result<IngestOutcome, StoreError> {
        self.ingest_batch_inner(batch, now_ms, Some(crash_step))
    }

    fn ingest_batch_inner(
        &mut self,
        batch: &IngestBatch,
        now_ms: i64,
        #[cfg(test)] crash_after: Option<CrashAfterStep>,
    ) -> Result<IngestOutcome, StoreError> {
        if let Some(reason) = self.validate_batch_contract(batch)? {
            return Ok(IngestOutcome::InvalidBatch(reason));
        }

        let prep = self.prepare_batch_data(batch)?;

        let tx = self.write_tx()?;

        // 1. Verify source existence & cursor CAS (zero writes on mismatch).
        let existing_source = load_source(&tx, &batch.provider, &prep.stored_locator)?;
        if let Some(conflict) =
            cursor_conflict(existing_source.as_ref(), batch.expected_cursor.as_ref())
        {
            return Ok(conflict);
        }

        // 2. Validate explicit session `project_id`s exist and follow `merged_into` (zero writes on error).
        let Some(resolved_session_projects) =
            resolve_explicit_session_projects(&tx, batch, &prep.sessions)?
        else {
            return Ok(IngestOutcome::InvalidBatch(
                InvalidBatchReason::ProjectNotFound,
            ));
        };

        execute_ingest_tx(
            tx,
            existing_source.as_ref(),
            batch,
            &prep,
            &resolved_session_projects,
            now_ms,
            #[cfg(test)]
            crash_after,
        )
    }

    fn validate_batch_contract(
        &self,
        batch: &IngestBatch,
    ) -> Result<Option<InvalidBatchReason>, StoreError> {
        if batch.events.len() > MAX_INGEST_BATCH_EVENTS {
            return Ok(Some(InvalidBatchReason::TooManyEvents {
                actual: batch.events.len(),
                limit: MAX_INGEST_BATCH_EVENTS,
            }));
        }
        if batch.provider.contains('\0') {
            return Ok(Some(InvalidBatchReason::ContainsNul { field: "provider" }));
        }
        if !is_valid_provider(&batch.provider)
            || self.redact_text(&batch.provider)?.redaction_count() > 0
        {
            return Ok(Some(InvalidBatchReason::InvalidProvider));
        }
        if batch.locator.contains('\0') {
            return Ok(Some(InvalidBatchReason::ContainsNul { field: "locator" }));
        }
        if batch.locator.trim().is_empty() {
            return Ok(Some(InvalidBatchReason::EmptyLocator));
        }
        if let Some(fp) = batch.fingerprint.as_deref() {
            if fp.contains('\0') {
                return Ok(Some(InvalidBatchReason::ContainsNul {
                    field: "fingerprint",
                }));
            }
            if !is_valid_fingerprint(fp) || self.redact_text(fp)?.redaction_count() > 0 {
                return Ok(Some(InvalidBatchReason::InvalidFingerprint));
            }
        }

        let mut declared_sessions: HashSet<&str> = HashSet::with_capacity(batch.sessions.len());
        for sess in &batch.sessions {
            if !declared_sessions.insert(sess.native_session_id.as_str()) {
                return Ok(Some(InvalidBatchReason::DuplicateSessionDeclaration));
            }
        }
        for ev in &batch.events {
            if ev.provider != batch.provider {
                return Ok(Some(InvalidBatchReason::ProviderMismatch));
            }
            if !declared_sessions.contains(ev.native_session_id.as_str()) {
                return Ok(Some(InvalidBatchReason::UndeclaredSession));
            }
        }

        Ok(None)
    }

    fn prepare_batch_data(&self, batch: &IngestBatch) -> Result<PreparedBatchData, StoreError> {
        let next_cursor_json =
            serde_json::to_string(&batch.next_cursor).map_err(|_| StoreError::CorruptData {
                context: "ingest.next_cursor",
            })?;

        // A locator that already looks like a digest is digested too, so it can never take the
        // place of another source's digest.
        let stored_locator = if batch.locator.starts_with(LOCATOR_DIGEST_PREFIX)
            || self.redact_text(&batch.locator)?.redaction_count() > 0
        {
            sha256_hex_prefixed(&batch.locator)
        } else {
            batch.locator.clone()
        };

        Ok(PreparedBatchData {
            stored_locator,
            next_cursor_json,
            sessions: self.prepare_session_inputs(batch),
            events: self.prepare_event_inputs(batch),
            caller_issues: self.prepare_caller_issues(batch),
        })
    }

    /// Whether no secret shows once `value` is read next to its key, as JSON or as plain text.
    fn meta_entry_clean(&self, key: &str, value: &serde_json::Value) -> bool {
        let as_text = match value {
            serde_json::Value::String(s) => s.clone(),
            other => other.to_string(),
        };
        let quoted = serde_json::Value::String(as_text.clone());
        [
            format!("{key}: {quoted}"),
            format!("{key}: {as_text}"),
            as_text,
        ]
        .iter()
        .all(|probe| self.is_clean(probe))
    }

    fn is_clean(&self, text: &str) -> bool {
        self.redact_text(text)
            .is_ok_and(|r| r.redaction_count() == 0)
    }

    /// Filter `vendor_meta` per §3.8 / M2A-06: single-layer object only, keys `[A-Za-z0-9_.]{1,64}`,
    /// values Null/Bool/Number or <= 200-char String; any invalid entry or entry matching redactor
    /// as key, value, or `key: "value"` is dropped individually without failing the event/session.
    fn sanitize_vendor_meta(&self, val: &serde_json::Value) -> serde_json::Value {
        let serde_json::Value::Object(map) = val else {
            return serde_json::Value::Object(serde_json::Map::new());
        };
        let mut out = serde_json::Map::new();
        for (k, v) in map {
            if !is_valid_vendor_meta_key(k) {
                continue;
            }
            if !self.redact_text(k).is_ok_and(|r| r.redaction_count() == 0) {
                continue;
            }
            let keep = match v {
                serde_json::Value::Null | serde_json::Value::Bool(_) => true,
                serde_json::Value::Number(_) => self.meta_entry_clean(k, v),
                serde_json::Value::String(s) => {
                    !s.contains('\0')
                        && s.chars().count() <= MAX_VENDOR_META_STR_CHARS
                        && self.meta_entry_clean(k, v)
                }
                serde_json::Value::Array(_) | serde_json::Value::Object(_) => false,
            };
            if keep {
                out.insert(k.clone(), v.clone());
            }
        }
        serde_json::Value::Object(out)
    }

    fn prepare_session_inputs(&self, batch: &IngestBatch) -> Vec<PreparedSessionInput> {
        let mut out = Vec::with_capacity(batch.sessions.len());
        for sess in &batch.sessions {
            let valid_id = !sess.native_session_id.contains('\0')
                && is_valid_native_session_id(&sess.native_session_id)
                && self
                    .redact_text(&sess.native_session_id)
                    .is_ok_and(|r| r.redaction_count() == 0);
            if !valid_id {
                out.push(PreparedSessionInput::Invalid);
                continue;
            }

            let valid_parent = sess
                .parent_native_session_id
                .as_deref()
                .filter(|p| {
                    !p.contains('\0')
                        && *p != sess.native_session_id.as_str()
                        && is_valid_native_session_id(p)
                        && self.redact_text(p).is_ok_and(|r| r.redaction_count() == 0)
                })
                .map(ToString::to_string);

            let mut issues = Vec::new();
            let title = match sess.title.as_deref() {
                None | Some("") => None,
                Some(raw) if raw.contains('\0') => {
                    issues.push(internal_issue(
                        Some(&sess.native_session_id),
                        &format!("session:{}:title", sess.native_session_id),
                        "redaction_failed",
                        raw.len(),
                    ));
                    None
                }
                Some(raw) => match self.redact_text(raw) {
                    Ok(res) if !res.text.is_empty() => Some(res.text),
                    Ok(_) => None,
                    Err(_) => {
                        issues.push(internal_issue(
                            Some(&sess.native_session_id),
                            &format!("session:{}:title", sess.native_session_id),
                            "redaction_failed",
                            raw.len(),
                        ));
                        None
                    }
                },
            };

            // §3.8: `cwd` must be absolute <= 4096B and pass redaction both before and after normalization.
            let cwd = match sess.cwd.as_deref() {
                None => None,
                Some(raw) if raw.contains('\0') => {
                    issues.push(internal_issue(
                        Some(&sess.native_session_id),
                        &format!("session:{}:cwd", sess.native_session_id),
                        "redaction_failed",
                        raw.len(),
                    ));
                    None
                }
                Some(raw) if raw.len() > MAX_ALIAS_PATH_BYTES || !raw.starts_with('/') => None,
                Some(raw) => match self.redact_text(raw) {
                    Ok(res) if res.redaction_count() == 0 => {
                        normalize_alias_path(raw).filter(|norm| {
                            self.redact_text(norm)
                                .is_ok_and(|r| r.redaction_count() == 0)
                        })
                    }
                    Ok(_) => None,
                    Err(_) => {
                        issues.push(internal_issue(
                            Some(&sess.native_session_id),
                            &format!("session:{}:cwd", sess.native_session_id),
                            "redaction_failed",
                            raw.len(),
                        ));
                        None
                    }
                },
            };

            let vendor_meta = sess.vendor_meta.as_ref().and_then(|val| {
                let sanitized = self.sanitize_vendor_meta(val);
                serde_json::to_string(&sanitized).ok()
            });

            out.push(PreparedSessionInput::Valid {
                parent_native_session_id: valid_parent,
                fields: RedactedSessionFields {
                    title,
                    cwd,
                    vendor_meta,
                },
                issues,
            });
        }
        out
    }

    fn prepare_event_inputs(&self, batch: &IngestBatch) -> Vec<PreparedEventOutcome> {
        let mut out = Vec::with_capacity(batch.events.len());
        for ev in &batch.events {
            out.push(self.prepare_single_event(ev));
        }
        out
    }

    fn prepare_single_event(&self, ev: &NormalizedEvent) -> PreparedEventOutcome {
        // 1. Validate event identity fields (`dedupe_key`, `native_event_id`, `author_basis`).
        let dedupe_ok = is_valid_event_key(&ev.dedupe_key)
            && self
                .redact_text(&ev.dedupe_key)
                .is_ok_and(|r| r.redaction_count() == 0);
        let native_id_ok = ev.native_event_id.as_deref().is_none_or(|nid| {
            is_valid_event_key(nid)
                && self
                    .redact_text(nid)
                    .is_ok_and(|r| r.redaction_count() == 0)
        });
        let basis_ok = is_valid_snake_code(&ev.author_basis)
            && self
                .redact_text(&ev.author_basis)
                .is_ok_and(|r| r.redaction_count() == 0);

        if !dedupe_ok {
            return PreparedEventOutcome::InvalidKey;
        }
        if !native_id_ok || !basis_ok {
            return PreparedEventOutcome::InvalidIdentity;
        }

        // 2. Validate `quoted_spans` against original text bounds BEFORE redaction (§3.8).
        let orig_char_len = ev.text.chars().count();
        for span in &ev.quoted_spans {
            if span.is_empty() || span.char_end > orig_char_len {
                return PreparedEventOutcome::InvalidSpan;
            }
        }

        // 3. Redact text, actions, and filter single-layer `vendor_meta`; map `quoted_spans`.
        if ev.text.contains('\0') {
            return PreparedEventOutcome::RedactionFailed;
        }
        let Ok(redacted_text_res) = self.redact_text(&ev.text) else {
            return PreparedEventOutcome::RedactionFailed;
        };
        let mapped_spans = redacted_text_res
            .offset_map
            .map_quoted_spans(&ev.quoted_spans);

        let mut redacted_actions = Vec::with_capacity(ev.actions.len());
        for action in &ev.actions {
            if action.kind.contains('\0')
                || action.tool.contains('\0')
                || action.target.contains('\0')
            {
                return PreparedEventOutcome::RedactionFailed;
            }
            let (Ok(rk), Ok(rt), Ok(rtgt)) = (
                self.redact_text(&action.kind),
                self.redact_text(&action.tool),
                self.redact_text(&action.target),
            ) else {
                return PreparedEventOutcome::RedactionFailed;
            };
            redacted_actions.push(ToolAction {
                kind: rk.text,
                tool: rt.text,
                target: rtgt.text,
                ok: action.ok,
            });
        }

        let sanitized_meta = self.sanitize_vendor_meta(&ev.vendor_meta);
        let (Ok(mapped_spans_json), Ok(actions_json), Ok(vendor_meta_json)) = (
            serde_json::to_string(&mapped_spans),
            serde_json::to_string(&redacted_actions),
            serde_json::to_string(&sanitized_meta),
        ) else {
            return PreparedEventOutcome::RedactionFailed;
        };

        let content_hash = event_content_hash(ev.role, &redacted_text_res.text, &redacted_actions);
        let event_id = derive_event_id(&ev.provider, &ev.dedupe_key)
            .as_str()
            .to_string();

        PreparedEventOutcome::Ready(Box::new(PreparedEvent {
            event_id,
            native_event_id: ev.native_event_id.clone(),
            role: ev.role,
            author_kind: ev.author_kind,
            author_basis: ev.author_basis.clone(),
            author_rule_version: ev.author_rule_version,
            origin_kind: ev.origin_kind,
            redacted_text: redacted_text_res.text,
            mapped_spans,
            mapped_spans_json,
            actions_json,
            vendor_meta_json,
            content_hash,
            parser_version: ev.parser_version,
            occurred_at: ev.occurred_at,
        }))
    }

    fn prepare_caller_issues(&self, batch: &IngestBatch) -> Vec<PreparedCallerIssue> {
        let mut out = Vec::with_capacity(batch.issues.len());
        for issue in &batch.issues {
            let session_ok = is_valid_native_session_id(&issue.native_session_id)
                && self.is_clean(&issue.native_session_id);
            if !session_ok {
                // Nothing that cannot be found again when its session is deleted (§3.10).
                out.push(PreparedCallerIssue {
                    session: None,
                    record: SafeIssueRecord {
                        native_session_id: None,
                        position: "invalid".to_string(),
                        reason: "invalid_identity".to_string(),
                        line_type: None,
                        shape: None,
                        byte_len: i64::try_from(issue.byte_len).unwrap_or(i64::MAX),
                    },
                });
                continue;
            }

            // §3.8: strict structural charsets; invalid values fall back to safe literals or NULL.
            let position = if is_valid_event_key(&issue.position)
                && self
                    .redact_text(&issue.position)
                    .is_ok_and(|r| r.redaction_count() == 0)
            {
                issue.position.clone()
            } else {
                "invalid".to_string()
            };
            let reason = if is_valid_snake_code(&issue.reason)
                && self
                    .redact_text(&issue.reason)
                    .is_ok_and(|r| r.redaction_count() == 0)
            {
                issue.reason.clone()
            } else {
                "invalid_reason".to_string()
            };
            let line_type = issue
                .line_type
                .as_deref()
                .filter(|s| {
                    is_valid_issue_line_type(s)
                        && self.redact_text(s).is_ok_and(|r| r.redaction_count() == 0)
                })
                .map(ToString::to_string);
            let shape = issue
                .shape
                .as_deref()
                .filter(|s| {
                    is_valid_issue_shape(s)
                        && self.redact_text(s).is_ok_and(|r| r.redaction_count() == 0)
                })
                .map(ToString::to_string);

            out.push(PreparedCallerIssue {
                session: Some(issue.native_session_id.clone()),
                record: SafeIssueRecord {
                    native_session_id: Some(issue.native_session_id.clone()),
                    position,
                    reason,
                    line_type,
                    shape,
                    byte_len: i64::try_from(issue.byte_len).unwrap_or(i64::MAX),
                },
            });
        }
        out
    }
}

enum PreparedSessionInput {
    Invalid,
    Valid {
        parent_native_session_id: Option<String>,
        fields: RedactedSessionFields,
        issues: Vec<SafeIssueRecord>,
    },
}

enum PreparedEventOutcome {
    /// Never stored under this `dedupe_key`, so there is no tombstone to look for either.
    InvalidKey,
    /// Unusable for another reason; a tombstone still takes precedence.
    InvalidIdentity,
    InvalidSpan,
    RedactionFailed,
    Ready(Box<PreparedEvent>),
}

struct PreparedCallerIssue {
    /// `None` if the caller named no valid session.
    session: Option<String>,
    record: SafeIssueRecord,
}

struct DeferredLink {
    session_id: String,
    event_id: String,
    ordinal: i64,
    inherited: bool,
    source_id: i64,
}

/// Stable event issue position independent of batch framing or cursor (§3.8, M2A-09).
fn event_position(valid_session: bool, ev: &NormalizedEvent) -> String {
    if valid_session {
        format!("event:{}#{}", ev.native_session_id, ev.ordinal)
    } else {
        format!("event:?#{}", ev.ordinal)
    }
}

fn internal_issue(
    safe_session_id: Option<&str>,
    position: &str,
    reason: &'static str,
    byte_len: usize,
) -> SafeIssueRecord {
    SafeIssueRecord {
        native_session_id: safe_session_id.map(ToString::to_string),
        position: position.to_string(),
        reason: reason.to_string(),
        line_type: None,
        shape: None,
        byte_len: i64::try_from(byte_len).unwrap_or(i64::MAX),
    }
}

fn execute_ingest_tx(
    tx: Transaction<'_>,
    existing_source: Option<&StoredSourceRow>,
    batch: &IngestBatch,
    prep: &PreparedBatchData,
    resolved_session_projects: &[Option<String>],
    now_ms: i64,
    #[cfg(test)] crash_after: Option<CrashAfterStep>,
) -> Result<IngestOutcome, StoreError> {
    let hmac_key = load_tombstone_hmac_key(&tx)?;

    let (source_id, source_newly_inserted) = ensure_source_row(
        &tx,
        existing_source,
        batch,
        &prep.stored_locator,
        &prep.next_cursor_json,
        now_ms,
    )?;
    #[cfg(test)]
    if crash_after == Some(CrashAfterStep::InsertSource) {
        return simulate_abrupt_crash(tx);
    }

    // Pre-scan which sessions in this batch hit an event tombstone so their `title` and
    // `vendor_meta` are cleared immediately (never transiently written to a SQLite page, §3.8 / M2A-02).
    let sessions_hitting_event_tombstone =
        collect_sessions_hitting_event_tombstone(&tx, batch, &prep.events, &hmac_key)?;

    let mut acc = BatchAccum::default();

    let ctx = IngestTxCtx {
        batch,
        prep,
        hmac_key: &hmac_key,
        source_id,
        now_ms,
    };
    let session_resolutions = upsert_sessions_in_tx(
        &tx,
        &ctx,
        resolved_session_projects,
        &sessions_hitting_event_tombstone,
        &mut acc,
    )?;
    #[cfg(test)]
    if crash_after == Some(CrashAfterStep::UpsertSessions) {
        return simulate_abrupt_crash(tx);
    }

    let deferred_links = upsert_events_in_tx(&tx, &ctx, &session_resolutions, &mut acc)?;
    #[cfg(test)]
    if crash_after == Some(CrashAfterStep::UpsertEvents) {
        return simulate_abrupt_crash(tx);
    }

    // §3.8 / M2A-09: coalesce multiple declarations for the same `(session, event)` in a batch
    // (taking the last occurrence) before comparing against `session_events`.
    for link in coalesce_deferred_links(deferred_links) {
        upsert_session_event_link(&tx, &link, &mut acc)?;
    }
    #[cfg(test)]
    if crash_after == Some(CrashAfterStep::UpsertLinks) {
        return simulate_abrupt_crash(tx);
    }

    let pruned_issues = record_all_issues_in_tx(&tx, &ctx, &session_resolutions, &mut acc)?;
    #[cfg(test)]
    if crash_after == Some(CrashAfterStep::UpsertIssues) {
        return simulate_abrupt_crash(tx);
    }

    let cursor_updated = maybe_advance_source_cursor(&tx, existing_source, &ctx, &acc)?;
    #[cfg(test)]
    if crash_after == Some(CrashAfterStep::AdvanceCursor) {
        return simulate_abrupt_crash(tx);
    }

    let (affected_event_ids, commit_seq) = flush_event_change_log(&tx, &acc.changed_event_ids)?;
    #[cfg(test)]
    if crash_after == Some(CrashAfterStep::AppendChangeLog) {
        return simulate_abrupt_crash(tx);
    }

    let any_tx_writes = has_any_tx_writes(
        source_newly_inserted,
        cursor_updated,
        commit_seq,
        &acc,
        pruned_issues,
    );
    if any_tx_writes {
        tx.commit()?;
    } else {
        tx.rollback()?;
    }

    Ok(IngestOutcome::Applied(acc.into_report(
        source_id,
        batch.next_cursor.clone(),
        affected_event_ids,
        commit_seq,
    )))
}

const fn has_any_tx_writes(
    source_newly_inserted: bool,
    cursor_updated: bool,
    commit_seq: Option<i64>,
    acc: &BatchAccum,
    pruned_issues: usize,
) -> bool {
    source_newly_inserted
        || cursor_updated
        || commit_seq.is_some()
        || acc.sessions_inserted > 0
        || acc.sessions_updated > 0
        || acc.issues_recorded > 0
        || pruned_issues > 0
}

fn collect_sessions_hitting_event_tombstone(
    tx: &Transaction<'_>,
    batch: &IngestBatch,
    prepared_events: &[PreparedEventOutcome],
    hmac_key: &[u8; TOMBSTONE_HMAC_KEY_BYTES],
) -> Result<HashSet<String>, StoreError> {
    let mut hit = HashSet::new();
    for (idx, ev) in batch.events.iter().enumerate() {
        if matches!(
            prepared_events.get(idx),
            Some(PreparedEventOutcome::InvalidKey) | None
        ) {
            continue;
        }
        if is_event_tombstoned(tx, hmac_key, &batch.provider, &ev.dedupe_key)? {
            hit.insert(ev.native_session_id.clone());
        }
    }
    Ok(hit)
}

fn coalesce_deferred_links(links: Vec<DeferredLink>) -> Vec<DeferredLink> {
    let mut coalesced: Vec<DeferredLink> = Vec::with_capacity(links.len());
    let mut positions: HashMap<(String, String), usize> = HashMap::with_capacity(links.len());
    for link in links {
        let key = (link.session_id.clone(), link.event_id.clone());
        if let Some(&slot) = positions.get(&key) {
            if let Some(target) = coalesced.get_mut(slot) {
                *target = link;
            }
        } else {
            let slot = coalesced.len();
            positions.insert(key, slot);
            coalesced.push(link);
        }
    }
    coalesced
}

#[cfg(test)]
fn simulate_abrupt_crash(mut tx: Transaction<'_>) -> Result<IngestOutcome, StoreError> {
    tx.set_drop_behavior(rusqlite::DropBehavior::Ignore);
    drop(tx);
    Err(StoreError::CorruptData {
        context: "test_injected_crash",
    })
}

fn load_source(
    tx: &Transaction<'_>,
    provider: &str,
    locator: &str,
) -> Result<Option<StoredSourceRow>, StoreError> {
    let Some((mut row, cursor_json)) = tx
        .query_row(
            "SELECT id, fingerprint, cursor, parser_version, last_error
             FROM sources
             WHERE provider = ?1 AND locator = ?2",
            params![provider, locator],
            |r| {
                let row = StoredSourceRow {
                    id: r.get(0)?,
                    fingerprint: r.get(1)?,
                    cursor: SourceCursor::default(),
                    parser_version: r.get(3)?,
                    last_error: r.get(4)?,
                };
                Ok((row, r.get::<_, String>(2)?))
            },
        )
        .optional()?
    else {
        return Ok(None);
    };
    row.cursor = parse_json(&cursor_json, "sources.cursor")?;
    Ok(Some(row))
}

fn cursor_conflict(
    existing_source: Option<&StoredSourceRow>,
    expected: Option<&SourceCursor>,
) -> Option<IngestOutcome> {
    let current = existing_source.map(|src| &src.cursor);
    (current != expected).then(|| IngestOutcome::CursorConflict {
        current_cursor: current.cloned(),
    })
}

/// Resolve the project each session names, or return `None` if one does not exist. Sessions that
/// will be skipped anyway are not looked at, so they cannot fail the batch.
fn resolve_explicit_session_projects(
    tx: &Transaction<'_>,
    batch: &IngestBatch,
    prepared: &[PreparedSessionInput],
) -> Result<Option<Vec<Option<String>>>, StoreError> {
    let hmac_key = load_tombstone_hmac_key(tx)?;
    let mut resolved: Vec<Option<String>> = Vec::with_capacity(batch.sessions.len());
    for (sess, prep) in batch.sessions.iter().zip(prepared) {
        let Some(pid) = sess.project_id.as_ref() else {
            resolved.push(None);
            continue;
        };
        if matches!(prep, PreparedSessionInput::Invalid)
            || is_session_tombstoned(tx, &hmac_key, &batch.provider, &sess.native_session_id)?
        {
            resolved.push(None);
            continue;
        }
        if !project_exists(tx, pid.as_str())? {
            return Ok(None);
        }
        resolved.push(Some(resolve_merged_project(tx, pid.as_str())?));
    }
    Ok(Some(resolved))
}

fn ensure_source_row(
    tx: &Transaction<'_>,
    existing_source: Option<&StoredSourceRow>,
    batch: &IngestBatch,
    stored_locator: &str,
    next_cursor_json: &str,
    now_ms: i64,
) -> Result<(i64, bool), StoreError> {
    if let Some(src) = existing_source {
        return Ok((src.id, false));
    }
    tx.execute(
        "INSERT INTO sources(
            provider, locator, fingerprint, cursor, parser_version, last_ok_at, last_error
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, NULL)",
        params![
            batch.provider,
            stored_locator,
            batch.fingerprint.as_deref(),
            next_cursor_json,
            batch.parser_version,
            now_ms,
        ],
    )?;
    Ok((tx.last_insert_rowid(), true))
}

struct IngestTxCtx<'a> {
    batch: &'a IngestBatch,
    prep: &'a PreparedBatchData,
    hmac_key: &'a [u8; TOMBSTONE_HMAC_KEY_BYTES],
    source_id: i64,
    now_ms: i64,
}

fn maybe_advance_source_cursor(
    tx: &Transaction<'_>,
    existing_source: Option<&StoredSourceRow>,
    ctx: &IngestTxCtx<'_>,
    acc: &BatchAccum,
) -> Result<bool, StoreError> {
    let Some(src) = existing_source else {
        return Ok(false);
    };
    let meta_changed = src.cursor != ctx.batch.next_cursor
        || src.fingerprint != ctx.batch.fingerprint
        || src.parser_version != ctx.batch.parser_version
        || src.last_error.is_some();
    let data_changed = acc.sessions_inserted > 0
        || acc.sessions_updated > 0
        || acc.events_inserted > 0
        || acc.events_updated > 0
        || acc.links_upserted > 0
        || acc.issues_recorded > 0;
    if !(meta_changed || data_changed) {
        return Ok(false);
    }
    tx.execute(
        "UPDATE sources
         SET fingerprint = ?1,
             cursor = ?2,
             parser_version = ?3,
             last_ok_at = ?4,
             last_error = NULL
         WHERE id = ?5",
        params![
            ctx.batch.fingerprint.as_deref(),
            ctx.prep.next_cursor_json,
            ctx.batch.parser_version,
            ctx.now_ms,
            ctx.source_id,
        ],
    )?;
    Ok(true)
}

fn flush_event_change_log(
    tx: &Transaction<'_>,
    changed_event_ids: &BTreeSet<String>,
) -> Result<(Vec<EventId>, Option<i64>), StoreError> {
    let mut commit_seq = None;
    let mut affected = Vec::with_capacity(changed_event_ids.len());
    for eid in changed_event_ids {
        commit_seq = Some(append_change_log(tx, "event", eid, "upsert")?);
        affected.push(EventId::from_raw(eid.clone()));
    }
    Ok((affected, commit_seq))
}

fn project_exists(tx: &Transaction<'_>, project_id: &str) -> Result<bool, StoreError> {
    let found: Option<i64> = tx
        .query_row(
            "SELECT 1 FROM projects WHERE id = ?1",
            params![project_id],
            |r| r.get(0),
        )
        .optional()?;
    Ok(found.is_some())
}

fn is_session_tombstoned(
    tx: &Transaction<'_>,
    hmac_key: &[u8; TOMBSTONE_HMAC_KEY_BYTES],
    provider: &str,
    native_session_id: &str,
) -> Result<bool, StoreError> {
    let mac = tombstone_session_hmac(hmac_key, provider, native_session_id);
    let found: Option<i64> = tx
        .query_row(
            "SELECT 1 FROM tombstones
             WHERE target = 'session' AND provider = ?1 AND key_hmac = ?2",
            params![provider, mac.as_slice()],
            |r| r.get(0),
        )
        .optional()?;
    Ok(found.is_some())
}

fn is_event_tombstoned(
    tx: &Transaction<'_>,
    hmac_key: &[u8; TOMBSTONE_HMAC_KEY_BYTES],
    provider: &str,
    dedupe_key: &str,
) -> Result<bool, StoreError> {
    let mac = tombstone_event_hmac(hmac_key, provider, dedupe_key);
    let found: Option<i64> = tx
        .query_row(
            "SELECT 1 FROM tombstones
             WHERE target = 'event' AND provider = ?1 AND key_hmac = ?2",
            params![provider, mac.as_slice()],
            |r| r.get(0),
        )
        .optional()?;
    Ok(found.is_some())
}

fn upsert_sessions_in_tx(
    tx: &Transaction<'_>,
    ctx: &IngestTxCtx<'_>,
    explicit_projects: &[Option<String>],
    sessions_hitting_event_tombstone: &HashSet<String>,
    acc: &mut BatchAccum,
) -> Result<HashMap<String, SessionResolution>, StoreError> {
    let batch = ctx.batch;
    let prepared = &ctx.prep.sessions;
    let hmac_key = ctx.hmac_key;
    let now_ms = ctx.now_ms;
    let mut resolutions: HashMap<String, SessionResolution> =
        HashMap::with_capacity(batch.sessions.len());
    let mut pending_parents: Vec<(String, String)> = Vec::new();

    // Pass 1: validate, check session tombstones, upsert core fields (without parent link yet).
    for (idx, sess) in batch.sessions.iter().enumerate() {
        let Some(prep) = prepared.get(idx) else {
            continue;
        };
        let PreparedSessionInput::Valid {
            parent_native_session_id,
            fields,
            issues,
        } = prep
        else {
            resolutions.insert(sess.native_session_id.clone(), SessionResolution::Invalid);
            let has_events = batch
                .events
                .iter()
                .any(|e| e.native_session_id == sess.native_session_id);
            if !has_events {
                acc.internal_issues.push(internal_issue(
                    None,
                    "session:?:identity",
                    "invalid_identity",
                    sess.native_session_id.len(),
                ));
            }
            continue;
        };

        if is_session_tombstoned(tx, hmac_key, &batch.provider, &sess.native_session_id)? {
            resolutions.insert(
                sess.native_session_id.clone(),
                SessionResolution::Tombstoned,
            );
            acc.skipped_tombstoned_sessions += 1;
            continue;
        }

        acc.internal_issues.extend(issues.iter().cloned());

        let session_id = derive_session_id(&batch.provider, &sess.native_session_id)
            .as_str()
            .to_string();
        let explicit_proj = explicit_projects.get(idx).and_then(Clone::clone);
        let inferred_proj = match (&explicit_proj, fields.cwd.as_deref()) {
            (None, Some(norm_cwd)) => {
                resolve_project_by_normalized_path(tx, norm_cwd)?.map(|p| p.as_str().to_string())
            }
            _ => None,
        };

        let text_purged = upsert_single_session_core(
            tx,
            &SessionCoreUpsert {
                session_id: &session_id,
                provider: &batch.provider,
                native_session_id: &sess.native_session_id,
                explicit_project_id: explicit_proj.as_deref(),
                inferred_project_id: inferred_proj.as_deref(),
                fields,
                started_at: sess.started_at,
                last_event_at: sess.last_event_at,
                hit_event_tombstone: sessions_hitting_event_tombstone
                    .contains(&sess.native_session_id),
                now_ms,
            },
            acc,
        )?;

        if let Some(parent_native) = parent_native_session_id.as_ref() {
            pending_parents.push((session_id.clone(), parent_native.clone()));
        }
        resolutions.insert(
            sess.native_session_id.clone(),
            SessionResolution::Active {
                session_id,
                text_purged,
            },
        );
    }

    link_parent_sessions_in_tx(tx, &batch.provider, pending_parents, hmac_key, acc)?;

    Ok(resolutions)
}

struct SessionCoreUpsert<'a> {
    session_id: &'a str,
    provider: &'a str,
    native_session_id: &'a str,
    explicit_project_id: Option<&'a str>,
    inferred_project_id: Option<&'a str>,
    fields: &'a RedactedSessionFields,
    started_at: Option<i64>,
    last_event_at: Option<i64>,
    hit_event_tombstone: bool,
    now_ms: i64,
}

/// Returns whether the session's text has been purged.
fn upsert_single_session_core(
    tx: &Transaction<'_>,
    args: &SessionCoreUpsert<'_>,
    acc: &mut BatchAccum,
) -> Result<bool, StoreError> {
    let Some(old) = load_session(tx, args.session_id)? else {
        insert_new_session_row(tx, args, acc)?;
        return Ok(args.hit_event_tombstone);
    };

    // Merge rules (§3.8): once `text_purged_at` is set (or an event tombstone hits now),
    // `title` and `vendor_meta` are permanently cleared and ignored on subsequent batches.
    let is_text_purged = old.text_purged_at.is_some() || args.hit_event_tombstone;
    let next_text_purged_at = if is_text_purged {
        old.text_purged_at.or(Some(args.now_ms))
    } else {
        None
    };

    let next_project_id = match args.explicit_project_id {
        Some(explicit) => Some(explicit.to_string()),
        None => old
            .project_id
            .clone()
            .or_else(|| args.inferred_project_id.map(ToString::to_string)),
    };
    let next_title = if is_text_purged {
        None
    } else {
        args.fields
            .title
            .clone()
            .filter(|t| !t.is_empty())
            .or_else(|| old.title.clone())
    };
    let next_cwd = args
        .fields
        .cwd
        .clone()
        .filter(|c| !c.is_empty())
        .or_else(|| old.cwd.clone());
    let next_vendor_meta = if is_text_purged {
        "{}".to_string()
    } else {
        match args.fields.vendor_meta.as_deref() {
            Some(new_vm) if new_vm != "{}" && new_vm != "null" => new_vm.to_string(),
            _ => old.vendor_meta.clone(),
        }
    };
    let next_started_at = merge_min_opt(old.started_at, args.started_at);
    let next_last_event_at = merge_max_opt(old.last_event_at, args.last_event_at);

    let project_changed = next_project_id != old.project_id;
    let changed = project_changed
        || next_title != old.title
        || next_cwd != old.cwd
        || next_vendor_meta != old.vendor_meta
        || next_started_at != old.started_at
        || next_last_event_at != old.last_event_at
        || next_text_purged_at != old.text_purged_at;

    if changed {
        tx.execute(
            "UPDATE sessions
             SET project_id = ?1,
                 title = ?2,
                 cwd = ?3,
                 vendor_meta = ?4,
                 started_at = ?5,
                 last_event_at = ?6,
                 text_purged_at = ?7
             WHERE id = ?8",
            params![
                next_project_id.as_deref(),
                next_title.as_deref(),
                next_cwd.as_deref(),
                next_vendor_meta,
                next_started_at,
                next_last_event_at,
                next_text_purged_at,
                args.session_id,
            ],
        )?;
        acc.sessions_updated += 1;

        if project_changed {
            let mut stmt =
                tx.prepare("SELECT event_id FROM session_events WHERE session_id = ?1")?;
            let rows = stmt.query_map(params![args.session_id], |r| r.get::<_, String>(0))?;
            for row in rows {
                acc.changed_event_ids.insert(row?);
            }
        }
    }

    Ok(is_text_purged)
}

fn insert_new_session_row(
    tx: &Transaction<'_>,
    args: &SessionCoreUpsert<'_>,
    acc: &mut BatchAccum,
) -> Result<(), StoreError> {
    let project_id = args.explicit_project_id.or(args.inferred_project_id);
    let (title, vendor_meta, text_purged_at) = if args.hit_event_tombstone {
        (None, "{}", Some(args.now_ms))
    } else {
        (
            args.fields.title.as_deref(),
            args.fields.vendor_meta.as_deref().unwrap_or("{}"),
            None,
        )
    };
    tx.execute(
        "INSERT INTO sessions(
            id, provider, native_session_id, project_id, parent_session_id,
            title, cwd, vendor_meta, started_at, last_event_at, text_purged_at
         ) VALUES (?1, ?2, ?3, ?4, NULL, ?5, ?6, ?7, ?8, ?9, ?10)",
        params![
            args.session_id,
            args.provider,
            args.native_session_id,
            project_id,
            title,
            args.fields.cwd.as_deref(),
            vendor_meta,
            args.started_at,
            args.last_event_at,
            text_purged_at,
        ],
    )?;
    acc.sessions_inserted += 1;
    Ok(())
}

struct ParentClaim {
    child: String,
    parent: String,
    old_parent: Option<String>,
}

/// Apply the parents declared by this batch.
///
/// The declarations are judged against each other and against sessions outside the batch, never
/// against the links they replace, so replaying the batch reaches the same decisions.
fn link_parent_sessions_in_tx(
    tx: &Transaction<'_>,
    provider: &str,
    pending: Vec<(String, String)>,
    hmac_key: &[u8; TOMBSTONE_HMAC_KEY_BYTES],
    acc: &mut BatchAccum,
) -> Result<(), StoreError> {
    let mut claims: Vec<ParentClaim> = Vec::with_capacity(pending.len());
    for (child, parent_native) in pending {
        if is_session_tombstoned(tx, hmac_key, provider, &parent_native)? {
            continue;
        }
        let parent = derive_session_id(provider, &parent_native)
            .as_str()
            .to_string();
        if parent == child {
            continue;
        }
        if load_session(tx, &parent)?.is_none() {
            tx.execute(
                "INSERT INTO sessions(
                    id, provider, native_session_id, project_id, parent_session_id,
                    title, cwd, vendor_meta, started_at, last_event_at, text_purged_at
                 ) VALUES (?1, ?2, ?3, NULL, NULL, NULL, NULL, '{}', NULL, NULL, NULL)",
                params![parent, provider, parent_native],
            )?;
            acc.sessions_inserted += 1;
        }
        let old_parent = load_session(tx, &child)?.and_then(|row| row.parent_session_id);
        claims.push(ParentClaim {
            child,
            parent,
            old_parent,
        });
    }
    if claims
        .iter()
        .all(|c| c.old_parent.as_ref() == Some(&c.parent))
    {
        return Ok(());
    }

    let mut decided: HashMap<&str, Option<&str>> =
        claims.iter().map(|c| (c.child.as_str(), None)).collect();
    for claim in &claims {
        if !leads_to(tx, &decided, &claim.parent, &claim.child)? {
            decided.insert(&claim.child, Some(&claim.parent));
        }
    }
    for claim in &claims {
        if decided.get(claim.child.as_str()) == Some(&None)
            && let Some(old) = claim.old_parent.as_deref()
            && !leads_to(tx, &decided, old, &claim.child)?
        {
            decided.insert(&claim.child, Some(old));
        }
    }

    for claim in &claims {
        let next = decided.get(claim.child.as_str()).copied().flatten();
        if next != claim.old_parent.as_deref() {
            tx.execute(
                "UPDATE sessions SET parent_session_id = ?1 WHERE id = ?2",
                params![next, claim.child],
            )?;
            acc.sessions_updated += 1;
        }
    }
    Ok(())
}

/// Whether following parents from `start` arrives at `target`; `decided` overrides stored links.
fn leads_to(
    tx: &Transaction<'_>,
    decided: &HashMap<&str, Option<&str>>,
    start: &str,
    target: &str,
) -> Result<bool, StoreError> {
    let mut visited: HashSet<String> = HashSet::new();
    let mut current = start.to_string();
    loop {
        // A loop that is already stored must not be extended either.
        if current == target || !visited.insert(current.clone()) {
            return Ok(true);
        }
        let next = match decided.get(current.as_str()) {
            Some(parent) => parent.map(ToString::to_string),
            None => load_session(tx, &current)?.and_then(|row| row.parent_session_id),
        };
        match next {
            Some(parent) => current = parent,
            None => return Ok(false),
        }
    }
}

fn upsert_events_in_tx(
    tx: &Transaction<'_>,
    ctx: &IngestTxCtx<'_>,
    session_resolutions: &HashMap<String, SessionResolution>,
    acc: &mut BatchAccum,
) -> Result<Vec<DeferredLink>, StoreError> {
    let batch = ctx.batch;
    let prepared = &ctx.prep.events;
    let hmac_key = ctx.hmac_key;
    let source_id = ctx.source_id;
    let now_ms = ctx.now_ms;
    let mut deferred_links = Vec::with_capacity(batch.events.len());

    for (idx, ev) in batch.events.iter().enumerate() {
        let session_id = match session_resolutions.get(&ev.native_session_id) {
            Some(SessionResolution::Tombstoned) => {
                acc.skipped_tombstoned_events += 1;
                continue;
            }
            Some(SessionResolution::Invalid) | None => {
                acc.skipped_invalid_events += 1;
                acc.internal_issues.push(internal_issue(
                    None,
                    &event_position(false, ev),
                    "invalid_identity",
                    ev.text.len(),
                ));
                continue;
            }
            Some(SessionResolution::Active { session_id, .. }) => session_id.as_str(),
        };

        let Some(prep_outcome) = prepared.get(idx) else {
            continue;
        };
        if matches!(prep_outcome, PreparedEventOutcome::InvalidKey) {
            acc.skipped_invalid_events += 1;
            acc.internal_issues.push(internal_issue(
                Some(&ev.native_session_id),
                &event_position(true, ev),
                "invalid_identity",
                ev.text.len(),
            ));
            continue;
        }

        // The vendor key alone decides, before any other check: an event that is malformed now may
        // still be one the user deleted.
        if is_event_tombstoned(tx, hmac_key, &batch.provider, &ev.dedupe_key)? {
            acc.skipped_tombstoned_events += 1;
            continue;
        }

        let prep = match prep_outcome {
            PreparedEventOutcome::InvalidKey => continue,
            PreparedEventOutcome::InvalidIdentity | PreparedEventOutcome::InvalidSpan => {
                let reason = if matches!(prep_outcome, PreparedEventOutcome::InvalidSpan) {
                    "invalid_span"
                } else {
                    "invalid_identity"
                };
                acc.skipped_invalid_events += 1;
                acc.internal_issues.push(internal_issue(
                    Some(&ev.native_session_id),
                    &event_position(true, ev),
                    reason,
                    ev.text.len(),
                ));
                continue;
            }
            PreparedEventOutcome::RedactionFailed => {
                acc.skipped_redaction_failed_events += 1;
                acc.internal_issues.push(internal_issue(
                    Some(&ev.native_session_id),
                    &event_position(true, ev),
                    "redaction_failed",
                    ev.text.len(),
                ));
                continue;
            }
            PreparedEventOutcome::Ready(p) => p,
        };

        let link_action = upsert_single_event_row(tx, session_id, ev, prep, now_ms, acc)?;

        if link_action == EventUpsertLinkAction::AllowLink {
            deferred_links.push(DeferredLink {
                session_id: session_id.to_string(),
                event_id: prep.event_id.clone(),
                ordinal: ev.ordinal,
                inherited: ev.inherited,
                source_id,
            });
        }
    }

    Ok(deferred_links)
}

fn upsert_single_event_row(
    tx: &Transaction<'_>,
    session_id: &str,
    ev: &NormalizedEvent,
    prep: &PreparedEvent,
    now_ms: i64,
    acc: &mut BatchAccum,
) -> Result<EventUpsertLinkAction, StoreError> {
    let new_rv = i64::from(REDACTOR_VERSION);
    let Some(existing) = load_event_for_upsert(tx, &prep.event_id)? else {
        insert_new_event_row(tx, ev, prep, new_rv, now_ms)?;
        acc.events_inserted += 1;
        acc.changed_event_ids.insert(prep.event_id.clone());
        return Ok(EventUpsertLinkAction::AllowLink);
    };

    // §3.8 version comparison over `(parser_version, author_rule_version, redactor_version)`.
    let any_higher = prep.parser_version > existing.parser_version
        || prep.author_rule_version > existing.author_rule_version
        || new_rv > existing.redactor_version;
    let any_lower = prep.parser_version < existing.parser_version
        || prep.author_rule_version < existing.author_rule_version
        || new_rv < existing.redactor_version;

    let same_content = prep.content_hash.as_slice() == existing.content_hash.as_slice();

    if any_higher && !any_lower {
        // Not knowing the author is no reason to forget one the same rules established, unless what
        // that author is taken to have written themselves changed too.
        let keep_author = same_content
            && prep.mapped_spans == existing.quoted_spans
            && prep.author_kind == AuthorKind::Unknown
            && existing.author_kind != AuthorKind::Unknown
            && prep.author_rule_version == existing.author_rule_version;
        if keep_author {
            tx.execute(
                "UPDATE events
                 SET native_event_id = ?1, parser_version = ?2, redactor_version = ?3,
                     occurred_at = ?4
                 WHERE id = ?5",
                params![
                    prep.native_event_id.as_deref(),
                    prep.parser_version,
                    new_rv,
                    prep.occurred_at,
                    prep.event_id,
                ],
            )?;
        } else {
            replace_existing_event_row(tx, prep, new_rv)?;
        }
        acc.events_updated += 1;
        acc.changed_event_ids.insert(prep.event_id.clone());
        return Ok(EventUpsertLinkAction::AllowLink);
    }
    if any_lower {
        acc.events_unchanged += 1;
        if same_content {
            return Ok(EventUpsertLinkAction::AllowLink);
        }
        // An older parser may read the same line differently, but it must not give a session that
        // never had this event a claim to it.
        if !is_event_linked(tx, session_id, &prep.event_id)? {
            acc.internal_issues.push(content_conflict_issue(ev, prep));
        }
        return Ok(EventUpsertLinkAction::SkipLink);
    }
    if !same_content {
        acc.events_unchanged += 1;
        acc.internal_issues.push(content_conflict_issue(ev, prep));
        return Ok(EventUpsertLinkAction::SkipLink);
    }

    reconcile_same_version_event(tx, ev, prep, &existing, acc)
}

fn content_conflict_issue(ev: &NormalizedEvent, prep: &PreparedEvent) -> SafeIssueRecord {
    internal_issue(
        Some(&ev.native_session_id),
        &event_position(true, ev),
        "dedupe_content_conflict",
        prep.redacted_text.len(),
    )
}

fn is_event_linked(
    tx: &Transaction<'_>,
    session_id: &str,
    event_id: &str,
) -> Result<bool, StoreError> {
    let found: Option<i64> = tx
        .query_row(
            "SELECT 1 FROM session_events WHERE session_id = ?1 AND event_id = ?2",
            params![session_id, event_id],
            |r| r.get(0),
        )
        .optional()?;
    Ok(found.is_some())
}

fn insert_new_event_row(
    tx: &Transaction<'_>,
    ev: &NormalizedEvent,
    prep: &PreparedEvent,
    new_rv: i64,
    now_ms: i64,
) -> Result<(), StoreError> {
    tx.execute(
        "INSERT INTO events(
            id, provider, dedupe_key, native_event_id, role,
            author_kind, author_basis, author_rule_version, origin_kind,
            text, quoted_spans, actions, vendor_meta, content_hash,
            parser_version, redactor_version, occurred_at, recorded_at
         ) VALUES (
            ?1, ?2, ?3, ?4, ?5,
            ?6, ?7, ?8, ?9,
            ?10, ?11, ?12, ?13, ?14,
            ?15, ?16, ?17, ?18
         )",
        params![
            prep.event_id,
            ev.provider,
            ev.dedupe_key,
            prep.native_event_id.as_deref(),
            prep.role.as_str(),
            prep.author_kind.as_str(),
            prep.author_basis,
            prep.author_rule_version,
            prep.origin_kind.as_str(),
            prep.redacted_text,
            prep.mapped_spans_json,
            prep.actions_json,
            prep.vendor_meta_json,
            prep.content_hash.as_slice(),
            prep.parser_version,
            new_rv,
            prep.occurred_at,
            now_ms,
        ],
    )?;
    Ok(())
}

fn replace_existing_event_row(
    tx: &Transaction<'_>,
    prep: &PreparedEvent,
    new_rv: i64,
) -> Result<(), StoreError> {
    tx.execute(
        "UPDATE events
         SET native_event_id = ?1,
             role = ?2,
             author_kind = ?3,
             author_basis = ?4,
             author_rule_version = ?5,
             origin_kind = ?6,
             text = ?7,
             quoted_spans = ?8,
             actions = ?9,
             vendor_meta = ?10,
             content_hash = ?11,
             parser_version = ?12,
             redactor_version = ?13,
             occurred_at = ?14
         WHERE id = ?15",
        params![
            prep.native_event_id.as_deref(),
            prep.role.as_str(),
            prep.author_kind.as_str(),
            prep.author_basis,
            prep.author_rule_version,
            prep.origin_kind.as_str(),
            prep.redacted_text,
            prep.mapped_spans_json,
            prep.actions_json,
            prep.vendor_meta_json,
            prep.content_hash.as_slice(),
            prep.parser_version,
            new_rv,
            prep.occurred_at,
            prep.event_id,
        ],
    )?;
    Ok(())
}

fn reconcile_same_version_event(
    tx: &Transaction<'_>,
    ev: &NormalizedEvent,
    prep: &PreparedEvent,
    existing: &StoredEventRow,
    acc: &mut BatchAccum,
) -> Result<EventUpsertLinkAction, StoreError> {
    let author_identical = prep.author_kind == existing.author_kind
        && prep.author_basis == existing.author_basis
        && prep.origin_kind == existing.origin_kind
        && prep.mapped_spans == existing.quoted_spans;
    if author_identical || prep.author_kind == AuthorKind::Unknown {
        acc.events_unchanged += 1;
        return Ok(EventUpsertLinkAction::AllowLink);
    }

    // Late author attribution (e.g. T3 enrichment arriving after initial ingest): unknown -> concrete.
    if existing.author_kind == AuthorKind::Unknown {
        tx.execute(
            "UPDATE events
             SET author_kind = ?1,
                 author_basis = ?2,
                 origin_kind = ?3,
                 quoted_spans = ?4,
                 vendor_meta = ?5
             WHERE id = ?6",
            params![
                prep.author_kind.as_str(),
                prep.author_basis,
                prep.origin_kind.as_str(),
                prep.mapped_spans_json,
                prep.vendor_meta_json,
                prep.event_id,
            ],
        )?;
        acc.events_updated += 1;
        acc.changed_event_ids.insert(prep.event_id.clone());
        return Ok(EventUpsertLinkAction::AllowLink);
    }

    acc.events_unchanged += 1;
    acc.internal_issues.push(internal_issue(
        Some(&ev.native_session_id),
        &event_position(true, ev),
        "author_conflict",
        prep.redacted_text.len(),
    ));
    Ok(EventUpsertLinkAction::AllowLink)
}

fn upsert_session_event_link(
    tx: &Transaction<'_>,
    link: &DeferredLink,
    acc: &mut BatchAccum,
) -> Result<(), StoreError> {
    let inherited_i = i64::from(link.inherited);
    let existing: Option<(i64, i64, Option<i64>)> = tx
        .query_row(
            "SELECT ordinal, inherited, source_id
             FROM session_events
             WHERE session_id = ?1 AND event_id = ?2",
            params![link.session_id, link.event_id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()?;

    match existing {
        None => {
            tx.execute(
                "INSERT INTO session_events(session_id, event_id, ordinal, inherited, source_id)
                 VALUES (?1, ?2, ?3, ?4, ?5)",
                params![
                    link.session_id,
                    link.event_id,
                    link.ordinal,
                    inherited_i,
                    link.source_id,
                ],
            )?;
            acc.links_upserted += 1;
            acc.changed_event_ids.insert(link.event_id.clone());
        }
        Some((old_ord, old_inh, old_src))
            if old_ord == link.ordinal
                && old_inh == inherited_i
                && old_src == Some(link.source_id) => {}
        Some(_) => {
            tx.execute(
                "UPDATE session_events
                 SET ordinal = ?1, inherited = ?2, source_id = ?3
                 WHERE session_id = ?4 AND event_id = ?5",
                params![
                    link.ordinal,
                    inherited_i,
                    link.source_id,
                    link.session_id,
                    link.event_id,
                ],
            )?;
            acc.links_upserted += 1;
            acc.changed_event_ids.insert(link.event_id.clone());
        }
    }

    Ok(())
}

fn record_all_issues_in_tx(
    tx: &Transaction<'_>,
    ctx: &IngestTxCtx<'_>,
    session_resolutions: &HashMap<String, SessionResolution>,
    acc: &mut BatchAccum,
) -> Result<usize, StoreError> {
    let source_id = ctx.source_id;
    let provider = &ctx.batch.provider;
    let parser_version = ctx.batch.parser_version;
    let caller_issues = &ctx.prep.caller_issues;
    let hmac_key = ctx.hmac_key;
    let now_ms = ctx.now_ms;
    let expires_at = now_ms.saturating_add(INGEST_ISSUE_TTL_MS);

    let mut pending_records: Vec<SafeIssueRecord> =
        Vec::with_capacity(caller_issues.len() + acc.internal_issues.len());
    for issue in caller_issues {
        if let Some(native_id) = issue.session.as_deref() {
            let text_purged = match session_resolutions.get(native_id) {
                Some(SessionResolution::Tombstoned) => true,
                Some(SessionResolution::Active { text_purged, .. }) => *text_purged,
                Some(SessionResolution::Invalid) => false,
                None => {
                    let session_id = derive_session_id(provider, native_id);
                    is_session_tombstoned(tx, hmac_key, provider, native_id)?
                        || load_session(tx, session_id.as_str())?
                            .is_some_and(|s| s.text_purged_at.is_some())
                }
            };
            if text_purged {
                acc.skipped_tombstoned_issues += 1;
                continue;
            }
        }
        pending_records.push(issue.record.clone());
    }
    pending_records.extend(std::mem::take(&mut acc.internal_issues));

    // Coalesce duplicate `(position, reason)` within the same batch (keep last) for zero-write replay.
    let mut coalesced: Vec<SafeIssueRecord> = Vec::with_capacity(pending_records.len());
    let mut positions: HashMap<(String, String), usize> =
        HashMap::with_capacity(pending_records.len());
    for rec in pending_records {
        let key = (rec.position.clone(), rec.reason.clone());
        if let Some(&slot) = positions.get(&key) {
            if let Some(target) = coalesced.get_mut(slot) {
                *target = rec;
            }
        } else {
            let slot = coalesced.len();
            positions.insert(key, slot);
            coalesced.push(rec);
        }
    }

    for rec in &coalesced {
        if upsert_single_issue(tx, source_id, parser_version, rec, now_ms, expires_at)? {
            acc.issues_recorded += 1;
        }
    }

    prune_expired_issues(tx, now_ms)
}

struct StoredIssueRow {
    native_session_id: Option<String>,
    line_type: Option<String>,
    shape: Option<String>,
    byte_len: i64,
    parser_version: i64,
    expires_at: i64,
}

fn upsert_single_issue(
    tx: &Transaction<'_>,
    source_id: i64,
    parser_version: i64,
    rec: &SafeIssueRecord,
    now_ms: i64,
    expires_at: i64,
) -> Result<bool, StoreError> {
    let existing: Option<StoredIssueRow> = tx
        .query_row(
            "SELECT native_session_id, line_type, shape, byte_len, parser_version, expires_at
             FROM ingest_issues
             WHERE source_id = ?1 AND position = ?2 AND reason = ?3",
            params![source_id, rec.position, rec.reason],
            |r| {
                Ok(StoredIssueRow {
                    native_session_id: r.get(0)?,
                    line_type: r.get(1)?,
                    shape: r.get(2)?,
                    byte_len: r.get(3)?,
                    parser_version: r.get(4)?,
                    expires_at: r.get(5)?,
                })
            },
        )
        .optional()?;

    if let Some(old) = existing
        && old.native_session_id == rec.native_session_id
        && old.line_type == rec.line_type
        && old.shape == rec.shape
        && old.byte_len == rec.byte_len
        && old.parser_version == parser_version
        && old.expires_at > now_ms
    {
        return Ok(false);
    }

    tx.execute(
        "INSERT INTO ingest_issues(
            source_id, native_session_id, position, reason, line_type,
            shape, byte_len, parser_version, created_at, expires_at
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)
         ON CONFLICT(source_id, position, reason) DO UPDATE SET
            native_session_id = excluded.native_session_id,
            line_type = excluded.line_type,
            shape = excluded.shape,
            byte_len = excluded.byte_len,
            parser_version = excluded.parser_version,
            created_at = excluded.created_at,
            expires_at = excluded.expires_at",
        params![
            source_id,
            rec.native_session_id.as_deref(),
            rec.position,
            rec.reason,
            rec.line_type.as_deref(),
            rec.shape.as_deref(),
            rec.byte_len,
            parser_version,
            now_ms,
            expires_at,
        ],
    )?;
    Ok(true)
}

fn prune_expired_issues(tx: &Transaction<'_>, now_ms: i64) -> Result<usize, StoreError> {
    let expired_ids: Vec<i64> = {
        let mut stmt = tx.prepare(
            "SELECT id FROM ingest_issues
             WHERE expires_at <= ?1
             ORDER BY expires_at ASC
             LIMIT ?2",
        )?;
        let rows = stmt.query_map(params![now_ms, INGEST_ISSUE_PRUNE_LIMIT], |r| r.get(0))?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        out
    };
    let count = expired_ids.len();
    for id in expired_ids {
        tx.execute("DELETE FROM ingest_issues WHERE id = ?1", params![id])?;
    }
    Ok(count)
}

fn load_session(
    tx: &Transaction<'_>,
    session_id: &str,
) -> Result<Option<StoredSessionRow>, StoreError> {
    tx.query_row(
        "SELECT project_id, parent_session_id, title, cwd, vendor_meta,
                started_at, last_event_at, text_purged_at
         FROM sessions
         WHERE id = ?1",
        params![session_id],
        |r| {
            Ok(StoredSessionRow {
                project_id: r.get(0)?,
                parent_session_id: r.get(1)?,
                title: r.get(2)?,
                cwd: r.get(3)?,
                vendor_meta: r.get(4)?,
                started_at: r.get(5)?,
                last_event_at: r.get(6)?,
                text_purged_at: r.get(7)?,
            })
        },
    )
    .optional()
    .map_err(StoreError::from)
}

fn load_event_for_upsert(
    tx: &Transaction<'_>,
    event_id: &str,
) -> Result<Option<StoredEventRow>, StoreError> {
    let raw = tx
        .query_row(
            "SELECT parser_version, author_rule_version, redactor_version, content_hash,
                    author_kind, author_basis, origin_kind, quoted_spans
             FROM events
             WHERE id = ?1",
            params![event_id],
            |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, i64>(1)?,
                    r.get::<_, i64>(2)?,
                    r.get::<_, Vec<u8>>(3)?,
                    r.get::<_, String>(4)?,
                    r.get::<_, String>(5)?,
                    r.get::<_, String>(6)?,
                    r.get::<_, String>(7)?,
                ))
            },
        )
        .optional()?;

    let Some((pv, arv, rv, c_hash, ak_s, basis, ok_s, spans_json)) = raw else {
        return Ok(None);
    };

    let author_kind = parse_stored::<AuthorKind>(&ak_s, "events.author_kind")?;
    let origin_kind = parse_stored::<OriginKind>(&ok_s, "events.origin_kind")?;
    let quoted_spans: Vec<QuotedSpan> = parse_json(&spans_json, "events.quoted_spans")?;

    Ok(Some(StoredEventRow {
        parser_version: pv,
        author_rule_version: arv,
        redactor_version: rv,
        content_hash: c_hash,
        author_kind,
        author_basis: basis,
        origin_kind,
        quoted_spans,
    }))
}

const fn merge_min_opt(a: Option<i64>, b: Option<i64>) -> Option<i64> {
    match (a, b) {
        (Some(x), Some(y)) => {
            if x <= y {
                Some(x)
            } else {
                Some(y)
            }
        }
        (Some(x), None) | (None, Some(x)) => Some(x),
        (None, None) => None,
    }
}

const fn merge_max_opt(a: Option<i64>, b: Option<i64>) -> Option<i64> {
    match (a, b) {
        (Some(x), Some(y)) => {
            if x >= y {
                Some(x)
            } else {
                Some(y)
            }
        }
        (Some(x), None) | (None, Some(x)) => Some(x),
        (None, None) => None,
    }
}
