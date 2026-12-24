//! Single-transaction L1 batch ingestion (`TruthStore::ingest_batch`) per §3.8.
//!
//! Enforces cursor CAS, mandatory in-store redaction, tombstone
//! filtering on raw vendor keys (including `sessions.text_purged_at`), deterministic
//! `UUIDv8` IDs, per-record fault isolation via structure-only `ingest_issues`, and replay
//! idempotency.
//!
//! An event is what a transcript says about one message, and never changes. A session is linked to
//! the one event per message that it says itself; sessions that say the same share it. So whatever
//! one session comes to say, nothing changes about what another has said.

use std::collections::{BTreeSet, HashMap, HashSet};

use rusqlite::{OptionalExtension, Row, Transaction, params};
use siltbed_core::claims::{Author, Claim, Merged, Versions};
use siltbed_core::hash::{sha256_hex_prefixed, tombstone_event_hmac, tombstone_session_hmac};
use siltbed_core::ids::{EventId, ProjectId};
use siltbed_core::ingest::{
    EventReading, INGEST_ISSUE_TTL_MS, IngestIssue, MAX_ALIAS_PATH_BYTES, MAX_INGEST_BATCH_EVENTS,
    MAX_VENDOR_META_STR_CHARS, NormalizedEvent, SourceCursor, ToolAction, derive_event_id,
    derive_session_id, event_content_hash, is_author_pending, is_t3_verdict, is_valid_event_key,
    is_valid_fingerprint, is_valid_issue_line_type, is_valid_issue_shape, is_valid_snake_code,
    is_valid_vendor_meta_key, normalize_alias_path,
};
use siltbed_core::model::{
    AuthorKind, OriginKind, TranscriptRole, is_valid_native_session_id, is_valid_provider,
    merge_quoted_spans,
};
use siltbed_core::redact::REDACTOR_VERSION;

use crate::maintenance::mark_purge_cleanup_pending;
use crate::memory::append_change_log;
use crate::projects::{resolve_merged_project, resolve_project_by_normalized_path};
use crate::purge::delete_issues_of_session;
use crate::truth::{TOMBSTONE_HMAC_KEY_BYTES, TruthStore, load_tombstone_hmac_key};
use crate::{StoreError, parse_json, parse_stored};

const LOCATOR_DIGEST_PREFIX: &str = "sha256:";

/// Maximum expired `ingest_issues` rows pruned opportunistically per batch (§3.8).
const INGEST_ISSUE_PRUNE_LIMIT: i64 = 100;

/// Maximum events updated in a single [`TruthStore::finish_attribution`] transaction (§3.8).
const FINISH_ATTRIBUTION_UPDATE_LIMIT: usize = MAX_INGEST_BATCH_EVENTS;

/// Maximum `session_events` rows scanned per [`TruthStore::finish_attribution`] transaction so
/// large sessions stay bounded per transaction while total work remains linear in session size.
const FINISH_ATTRIBUTION_SCAN_LIMIT: usize = 1_000;

/// Scans one page of a session's linked events via `session_events`'s primary key
/// `(session_id, event_id)`, avoiding re-scanning prior pages or touching other sessions (§3.8).
pub(crate) const FINISH_ATTRIBUTION_SCAN_SQL: &str = "
SELECT e.id, e.dedupe_key, e.content_hash, e.occurred_at, e.native_event_id, e.vendor_meta,
       e.author_basis, se.ordinal, se.inherited, se.source_id,
       se.parser_version, se.author_rule_version, se.redactor_version,
       e.author_kind, e.origin_kind, e.quoted_spans, e.t3_quoted_spans,
       e.role, e.provider
FROM session_events se
JOIN events e ON e.id = se.event_id
WHERE se.session_id = ?1
  AND se.event_id > ?2
ORDER BY se.event_id ASC
LIMIT ?3
";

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
    TooManyEvents {
        actual: usize,
        limit: usize,
    },
    InvalidProvider,
    EmptyLocator,
    InvalidFingerprint,
    ContainsNul {
        field: &'static str,
    },
    ProviderMismatch,
    /// Events of one batch come from one parser. Otherwise what a batch does would depend on
    /// whether part of it was stored before.
    MixedVersions,
    /// A batch comes from one transcript, and so from one session.
    SeveralSessions,
    UndeclaredSession,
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
    /// Text stored earlier was removed because it belongs to a deleted event. Like after a purge,
    /// [`crate::finish_purge`] has to remove the remaining traces of it.
    pub cleanup_needed: bool,
    pub affected_event_ids: Vec<EventId>,
    pub commit_seq: Option<i64>,
    /// Deduplicated, sorted `dedupe_key`s of accepted events in this batch that carried a T3
    /// verdict and whose author matches the session's final merged author (§3.8).
    pub judged_keys: Vec<String>,
}

/// Summary of one page of [`TruthStore::finish_attribution`] (§3.8).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AttributionReport {
    pub events_updated: usize,
    /// Pass back as `after` to continue with the next page, or `None` when done.
    pub next: Option<String>,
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
    InsertEvents,
    UpsertLinks,
    DropEvents,
    UpsertIssues,
    AdvanceCursor,
    AppendChangeLog,
    MarkCleanup,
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

/// How a session reads a message: its event, and what its link to it says.
struct Reading<'a> {
    claim: Claim,
    /// Role, text and actions. `None` if they are those of the stored event.
    content: Option<&'a PreparedEvent>,
    native_event_id: Option<String>,
    vendor_meta: String,
    ordinal: i64,
    inherited: bool,
    /// `None` if the source was deleted.
    source_id: Option<i64>,
}

/// A message that a batch says something about.
struct ReadMessage<'a> {
    dedupe_key: String,
    session_id: &'a str,
    /// The event that the session is linked to so far.
    stored_as: Option<String>,
    reading: Reading<'a>,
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
    claim: Claim,
    native_event_id: Option<String>,
    role: TranscriptRole,
    redacted_text: String,
    actions_json: String,
    vendor_meta_json: String,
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
    cleanup_needed: bool,
    changed_event_ids: BTreeSet<String>,
    dropped_event_ids: BTreeSet<String>,
    /// Memories with evidence that now points to another event.
    changed_memory_ids: BTreeSet<String>,
    judged_keys: BTreeSet<String>,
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
            cleanup_needed: self.cleanup_needed,
            affected_event_ids,
            commit_seq,
            judged_keys: self.judged_keys.into_iter().collect(),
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

    /// Finalize one T3 attribution pass for a session (§3.8, §3.13).
    ///
    /// Any user message linked to `(provider, native_session_id)` whose current author is pending
    /// or a T3 verdict and whose `dedupe_key` is not in `judged` is revoked to `t3_unmatched` with
    /// empty `t3_quoted_spans` (preserving text, transcript-marked `quoted_spans`, versions,
    /// `ordinal`, and `source_id`). Runs one transaction per page, updating at most 200 messages
    /// and rolling back with zero writes when nothing changes.
    pub fn finish_attribution(
        &mut self,
        provider: &str,
        native_session_id: &str,
        judged: &HashSet<String>,
        after: Option<&str>,
        now_ms: i64,
    ) -> Result<AttributionReport, StoreError> {
        self.is_round_verified = false;
        if !is_valid_provider(provider) || !is_valid_native_session_id(native_session_id) {
            return Ok(AttributionReport::default());
        }
        let session_id = derive_session_id(provider, native_session_id);
        let tx = self.write_tx()?;
        let hmac_key = load_tombstone_hmac_key(&tx)?;
        if is_session_tombstoned(&tx, &hmac_key, provider, native_session_id)?
            || load_session(&tx, session_id.as_str())?.is_none()
        {
            tx.rollback()?;
            return Ok(AttributionReport::default());
        }

        let (revocations, next) = collect_unjudged_revocations(
            &tx,
            session_id.as_str(),
            provider,
            judged,
            after.unwrap_or(""),
        )?;
        if revocations.is_empty() {
            tx.rollback()?;
            return Ok(AttributionReport {
                next,
                ..AttributionReport::default()
            });
        }

        let messages: Vec<ReadMessage<'_>> = revocations
            .into_iter()
            .map(|(dedupe_key, event_id, reading)| ReadMessage {
                dedupe_key,
                session_id: session_id.as_str(),
                stored_as: Some(event_id),
                reading,
            })
            .collect();

        let mut acc = BatchAccum::default();
        let _ = apply_event_readings(
            &tx,
            provider,
            now_ms,
            &messages,
            &mut acc,
            #[cfg(test)]
            None,
        )?;
        let (affected_event_ids, commit_seq) = flush_change_log(&tx, &acc)?;
        tx.commit()?;
        Ok(AttributionReport {
            events_updated: acc.events_updated,
            next,
            affected_event_ids,
            commit_seq,
        })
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
        self.is_round_verified = false;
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

        if batch.sessions.len() > 1 {
            return Ok(Some(InvalidBatchReason::SeveralSessions));
        }
        let declared = batch.sessions.first();
        let first = batch.events.first();
        for ev in &batch.events {
            if ev.provider != batch.provider {
                return Ok(Some(InvalidBatchReason::ProviderMismatch));
            }
            if ev.parser_version != batch.parser_version
                || first.is_some_and(|first| first.author_rule_version != ev.author_rule_version)
            {
                return Ok(Some(InvalidBatchReason::MixedVersions));
            }
            if declared.is_none_or(|session| session.native_session_id != ev.native_session_id) {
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

        // 2. Validate both span lists against original text bounds BEFORE redaction (§3.8).
        let orig_char_len = ev.text.chars().count();
        for span in ev.quoted_spans.iter().chain(&ev.t3_quoted_spans) {
            if span.is_empty() || span.char_end > orig_char_len {
                return PreparedEventOutcome::InvalidSpan;
            }
        }

        // 3. Redact text, actions, and filter single-layer `vendor_meta`; map both span lists.
        if ev.text.contains('\0') {
            return PreparedEventOutcome::RedactionFailed;
        }
        let Ok(redacted_text_res) = self.redact_text(&ev.text) else {
            return PreparedEventOutcome::RedactionFailed;
        };
        let quoted_spans = merge_quoted_spans(
            &redacted_text_res
                .offset_map
                .map_quoted_spans(&ev.quoted_spans),
        );
        // Only a T3 verdict may carry `t3_quoted_spans`; drop caller-supplied spans otherwise.
        let t3_quoted_spans = if is_t3_verdict(&ev.author_basis) {
            merge_quoted_spans(
                &redacted_text_res
                    .offset_map
                    .map_quoted_spans(&ev.t3_quoted_spans),
            )
        } else {
            Vec::new()
        };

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

        let vendor_meta = self.sanitize_vendor_meta(&ev.vendor_meta);
        let (Ok(actions_json), Ok(vendor_meta_json)) = (
            serde_json::to_string(&redacted_actions),
            serde_json::to_string(&vendor_meta),
        ) else {
            return PreparedEventOutcome::RedactionFailed;
        };

        let content_hash = event_content_hash(ev.role, &redacted_text_res.text, &redacted_actions);
        PreparedEventOutcome::Ready(Box::new(PreparedEvent {
            claim: Claim {
                content_hash,
                occurred_at: ev.occurred_at,
                author: Author {
                    kind: ev.author_kind,
                    origin: ev.origin_kind,
                    basis: ev.author_basis.clone(),
                },
                quoted_spans,
                t3_quoted_spans,
                versions: Versions {
                    parser: ev.parser_version,
                    author_rule: ev.author_rule_version,
                    redactor: i64::from(REDACTOR_VERSION),
                },
            },
            native_event_id: ev.native_event_id.clone(),
            role: ev.role,
            redacted_text: redacted_text_res.text,
            actions_json,
            vendor_meta_json,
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

/// A link that a session gets, in place of the one to `replaces`.
struct DeferredLink {
    session_id: String,
    event_id: String,
    replaces: Option<String>,
    ordinal: i64,
    inherited: bool,
    source_id: Option<i64>,
    versions: Versions,
}

/// Stable event issue position independent of batch framing or cursor (§3.8, M2A-09).
fn event_position(native_session_id: Option<&str>, ordinal: i64) -> String {
    format!("event:{}#{ordinal}", native_session_id.unwrap_or("?"))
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

    let messages = read_messages(&tx, &ctx, &session_resolutions, &mut acc)?;
    let crashed = apply_event_readings(
        &tx,
        &batch.provider,
        now_ms,
        &messages,
        &mut acc,
        #[cfg(test)]
        crash_after,
    )?;
    #[cfg(test)]
    if crashed {
        return simulate_abrupt_crash(tx);
    }
    #[cfg(not(test))]
    let _ = crashed;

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

    let (affected_event_ids, commit_seq) = flush_change_log(&tx, &acc)?;
    #[cfg(test)]
    if crash_after == Some(CrashAfterStep::AppendChangeLog) {
        return simulate_abrupt_crash(tx);
    }

    if acc.cleanup_needed {
        mark_purge_cleanup_pending(&tx, now_ms)?;
    }
    #[cfg(test)]
    if crash_after == Some(CrashAfterStep::MarkCleanup) {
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

fn flush_change_log(
    tx: &Transaction<'_>,
    acc: &BatchAccum,
) -> Result<(Vec<EventId>, Option<i64>), StoreError> {
    let mut commit_seq = None;
    for event_id in &acc.dropped_event_ids {
        commit_seq = Some(append_change_log(tx, "event", event_id, "delete")?);
    }
    let mut affected = Vec::with_capacity(acc.changed_event_ids.len());
    for event_id in &acc.changed_event_ids {
        commit_seq = Some(append_change_log(tx, "event", event_id, "upsert")?);
        affected.push(EventId::from_raw(event_id.clone()));
    }
    for memory_id in &acc.changed_memory_ids {
        commit_seq = Some(append_change_log(tx, "memory", memory_id, "upsert")?);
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

pub(crate) fn is_session_tombstoned(
    conn: &rusqlite::Connection,
    hmac_key: &[u8; TOMBSTONE_HMAC_KEY_BYTES],
    provider: &str,
    native_session_id: &str,
) -> Result<bool, StoreError> {
    let mac = tombstone_session_hmac(hmac_key, provider, native_session_id);
    let found: Option<i64> = conn
        .prepare_cached(
            "SELECT 1 FROM tombstones
             WHERE target = 'session' AND provider = ?1 AND key_hmac = ?2",
        )?
        .query_row(params![provider, mac.as_slice()], |r| r.get(0))
        .optional()?;
    Ok(found.is_some())
}

pub(crate) fn is_event_tombstoned(
    conn: &rusqlite::Connection,
    hmac_key: &[u8; TOMBSTONE_HMAC_KEY_BYTES],
    provider: &str,
    dedupe_key: &str,
) -> Result<bool, StoreError> {
    let mac = tombstone_event_hmac(hmac_key, provider, dedupe_key);
    let found: Option<i64> = conn
        .prepare_cached(
            "SELECT 1 FROM tombstones
             WHERE target = 'event' AND provider = ?1 AND key_hmac = ?2",
        )?
        .query_row(params![provider, mac.as_slice()], |r| r.get(0))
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
            link_parent_session(
                tx,
                &batch.provider,
                &session_id,
                parent_native,
                hmac_key,
                acc,
            )?;
        }
        resolutions.insert(
            sess.native_session_id.clone(),
            SessionResolution::Active {
                session_id,
                text_purged,
            },
        );
    }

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
    let old = load_session(tx, args.session_id)?;
    if args.hit_event_tombstone && old.as_ref().is_none_or(|row| row.text_purged_at.is_none()) {
        // An earlier batch may have stored text before one of them got to the deleted event.
        let issues = delete_issues_of_session(tx, args.provider, args.native_session_id)?;
        let had_text = old
            .as_ref()
            .is_some_and(|row| row.title.is_some() || row.vendor_meta != "{}");
        acc.cleanup_needed |= issues > 0 || had_text;
    }
    let Some(old) = old else {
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

/// Make a session the child of the one it names, unless that was deleted or descends from it.
fn link_parent_session(
    tx: &Transaction<'_>,
    provider: &str,
    child: &str,
    parent_native: &str,
    hmac_key: &[u8; TOMBSTONE_HMAC_KEY_BYTES],
    acc: &mut BatchAccum,
) -> Result<(), StoreError> {
    if is_session_tombstoned(tx, hmac_key, provider, parent_native)? {
        return Ok(());
    }
    let parent = derive_session_id(provider, parent_native);
    let parent = parent.as_str();
    if load_session(tx, parent)?.is_none() {
        tx.execute(
            "INSERT INTO sessions(
                id, provider, native_session_id, project_id, parent_session_id,
                title, cwd, vendor_meta, started_at, last_event_at, text_purged_at
             ) VALUES (?1, ?2, ?3, NULL, NULL, NULL, NULL, '{}', NULL, NULL, NULL)",
            params![parent, provider, parent_native],
        )?;
        acc.sessions_inserted += 1;
    }
    if leads_to(tx, parent, child)? {
        return Ok(());
    }
    acc.sessions_updated += tx.execute(
        "UPDATE sessions SET parent_session_id = ?1
         WHERE id = ?2 AND parent_session_id IS NOT ?1",
        params![parent, child],
    )?;
    Ok(())
}

/// Whether following parents from `start` arrives at `target`.
fn leads_to(tx: &Transaction<'_>, start: &str, target: &str) -> Result<bool, StoreError> {
    let mut visited: HashSet<String> = HashSet::new();
    let mut current = Some(start.to_string());
    while let Some(id) = current {
        // A loop that is already stored must not be extended either.
        if id == target || visited.contains(&id) {
            return Ok(true);
        }
        current = load_session(tx, &id)?.and_then(|row| row.parent_session_id);
        visited.insert(id);
    }
    Ok(false)
}

/// Commit a set of updated/new session readings using the single shared path: insert missing
/// events, update `session_events` links, move evidence, and drop unlinked old rows (§3.8).
///
/// Returns `true` only when a test crash-injection point triggered so the caller can drop `tx`
/// abruptly without rollback.
fn apply_event_readings(
    tx: &Transaction<'_>,
    provider: &str,
    now_ms: i64,
    messages: &[ReadMessage<'_>],
    acc: &mut BatchAccum,
    #[cfg(test)] crash_after: Option<CrashAfterStep>,
) -> Result<bool, StoreError> {
    let mut deferred_links = Vec::with_capacity(messages.len());
    for message in messages {
        let (event_id, is_new) = insert_event_if_missing(tx, provider, now_ms, message)?;
        let replaces = message.stored_as.clone().filter(|old| *old != event_id);
        if replaces.is_some() {
            acc.events_updated += 1;
        } else if is_new {
            acc.events_inserted += 1;
        } else {
            acc.events_unchanged += 1;
        }
        deferred_links.push(DeferredLink {
            session_id: message.session_id.to_string(),
            event_id,
            replaces,
            ordinal: message.reading.ordinal,
            inherited: message.reading.inherited,
            source_id: message.reading.source_id,
            versions: message.reading.claim.versions,
        });
    }
    #[cfg(test)]
    if crash_after == Some(CrashAfterStep::InsertEvents) {
        return Ok(true);
    }

    for link in &deferred_links {
        upsert_session_event_link(tx, link, acc)?;
    }
    #[cfg(test)]
    if crash_after == Some(CrashAfterStep::UpsertLinks) {
        return Ok(true);
    }

    for link in &deferred_links {
        if let Some(old) = link.replaces.as_deref() {
            leave_event(tx, link, old, acc)?;
        }
    }
    #[cfg(test)]
    if crash_after == Some(CrashAfterStep::DropEvents) {
        return Ok(true);
    }

    Ok(false)
}

/// The messages to revoke, as `(dedupe_key, event_id, reading)`, and where the next page starts.
type RevocationBatch = (Vec<(String, String, Reading<'static>)>, Option<String>);

/// Scan one page of at most [`FINISH_ATTRIBUTION_SCAN_LIMIT`] `session_events` rows for
/// `session_id` after `after_event_id`, collecting up to [`FINISH_ATTRIBUTION_UPDATE_LIMIT`] user
/// messages whose pending or T3 author must be revoked because their `dedupe_key` is absent from
/// `judged`. Returns a continuation cursor immediately upon hitting either cap (without reading
/// an extra lookahead row), so the following page may be empty.
fn collect_unjudged_revocations(
    tx: &Transaction<'_>,
    session_id: &str,
    provider: &str,
    judged: &HashSet<String>,
    after_event_id: &str,
) -> Result<RevocationBatch, StoreError> {
    let scan_fetch_limit = i64::try_from(FINISH_ATTRIBUTION_SCAN_LIMIT).unwrap_or(i64::MAX);
    let mut stmt = tx.prepare_cached(FINISH_ATTRIBUTION_SCAN_SQL)?;
    let mut rows = stmt.query(params![session_id, after_event_id, scan_fetch_limit])?;

    let mut updates = Vec::new();
    let mut scanned = 0usize;

    while let Some(row) = rows.next()? {
        scanned += 1;
        let event_id: String = row.get(0)?;

        let role: String = row.get(17)?;
        let row_provider: String = row.get(18)?;
        if role == "user" && row_provider == provider {
            let dedupe_key: String = row.get(1)?;
            if !judged.contains(&dedupe_key) {
                let author_basis: String = row.get(6)?;
                if is_author_pending(&author_basis) || is_t3_verdict(&author_basis) {
                    let mut reading = parse_reading_row(row, 2)?;
                    if reading.claim.revoke_t3_verdict() {
                        updates.push((dedupe_key, event_id.clone(), reading));
                    }
                }
            }
        }
        if updates.len() >= FINISH_ATTRIBUTION_UPDATE_LIMIT
            || scanned >= FINISH_ATTRIBUTION_SCAN_LIMIT
        {
            return Ok((updates, Some(event_id)));
        }
    }

    Ok((updates, None))
}

/// How the session reads each message of the batch in the end, starting from what is stored.
///
/// What is stored takes no part in between, so a batch ends the same if it is repeated or split.
fn read_messages<'a>(
    tx: &Transaction<'_>,
    ctx: &IngestTxCtx<'a>,
    session_resolutions: &'a HashMap<String, SessionResolution>,
    acc: &mut BatchAccum,
) -> Result<Vec<ReadMessage<'a>>, StoreError> {
    let mut messages: Vec<ReadMessage<'a>> = Vec::with_capacity(ctx.batch.events.len());
    let mut incoming_t3: Vec<Vec<Author>> = Vec::with_capacity(ctx.batch.events.len());
    let mut index_of: HashMap<&str, usize> = HashMap::with_capacity(ctx.batch.events.len());
    for (ev, outcome) in ctx.batch.events.iter().zip(&ctx.prep.events) {
        let resolution = session_resolutions.get(&ev.native_session_id);
        let Some((session_id, prep)) = accept_event(tx, ctx, resolution, ev, outcome, acc)? else {
            continue;
        };
        let incoming_author =
            is_t3_verdict(&prep.claim.author.basis).then(|| prep.claim.author.clone());
        let index = if let Some(&index) = index_of.get(ev.dedupe_key.as_str()) {
            acc.events_unchanged += 1;
            Some(index)
        } else {
            index_of.insert(&ev.dedupe_key, messages.len());
            load_reading(tx, session_id, &ev.provider, &ev.dedupe_key)?.map(
                |(event_id, reading)| {
                    messages.push(ReadMessage {
                        dedupe_key: ev.dedupe_key.clone(),
                        session_id,
                        stored_as: Some(event_id),
                        reading,
                    });
                    incoming_t3.push(Vec::new());
                    messages.len() - 1
                },
            )
        };
        let new = Reading::new(ev, prep, ctx.source_id);
        let Some(idx) = index else {
            messages.push(ReadMessage {
                dedupe_key: ev.dedupe_key.clone(),
                session_id,
                stored_as: None,
                reading: new,
            });
            incoming_t3.push(incoming_author.into_iter().collect());
            continue;
        };
        let Some(message) = messages.get_mut(idx) else {
            continue;
        };
        match message.reading.read_again(new) {
            Merged::Replaced | Merged::Agreed => {
                if let Some(author) = incoming_author
                    && let Some(authors) = incoming_t3.get_mut(idx)
                {
                    authors.push(author);
                }
            }
            Merged::Outdated => {}
            Merged::Contradicted => {
                // Where it was first, for the issue to be the same one when the batch is repeated.
                acc.internal_issues.push(internal_issue(
                    Some(&ev.native_session_id),
                    &event_position(Some(&ev.native_session_id), message.reading.ordinal),
                    "dedupe_content_conflict",
                    prep.redacted_text.len(),
                ));
            }
        }
    }
    for (message, authors) in messages.iter().zip(&incoming_t3) {
        if authors.contains(&message.reading.claim.author) {
            acc.judged_keys.insert(message.dedupe_key.clone());
        }
    }
    Ok(messages)
}

/// The session of an event that can be stored and its prepared content. Anything else is counted,
/// and recorded as an issue unless it was deleted.
fn accept_event<'a>(
    tx: &Transaction<'_>,
    ctx: &IngestTxCtx<'_>,
    resolution: Option<&'a SessionResolution>,
    ev: &NormalizedEvent,
    outcome: &'a PreparedEventOutcome,
    acc: &mut BatchAccum,
) -> Result<Option<(&'a str, &'a PreparedEvent)>, StoreError> {
    let session_id = match resolution {
        Some(SessionResolution::Tombstoned) => {
            acc.skipped_tombstoned_events += 1;
            return Ok(None);
        }
        Some(SessionResolution::Invalid) | None => {
            acc.skipped_invalid_events += 1;
            acc.internal_issues.push(internal_issue(
                None,
                &event_position(None, ev.ordinal),
                "invalid_identity",
                ev.text.len(),
            ));
            return Ok(None);
        }
        Some(SessionResolution::Active { session_id, .. }) => session_id.as_str(),
    };
    let mut skip = |reason: &'static str| {
        acc.internal_issues.push(internal_issue(
            Some(&ev.native_session_id),
            &event_position(Some(&ev.native_session_id), ev.ordinal),
            reason,
            ev.text.len(),
        ));
    };
    if matches!(outcome, PreparedEventOutcome::InvalidKey) {
        skip("invalid_identity");
        acc.skipped_invalid_events += 1;
        return Ok(None);
    }

    // The vendor key alone decides, before any other check: an event that is malformed now may
    // still be one the user deleted.
    if is_event_tombstoned(tx, ctx.hmac_key, &ctx.batch.provider, &ev.dedupe_key)? {
        acc.skipped_tombstoned_events += 1;
        return Ok(None);
    }

    let prep = match outcome {
        PreparedEventOutcome::InvalidKey => return Ok(None),
        PreparedEventOutcome::InvalidIdentity => {
            skip("invalid_identity");
            acc.skipped_invalid_events += 1;
            return Ok(None);
        }
        PreparedEventOutcome::InvalidSpan => {
            skip("invalid_span");
            acc.skipped_invalid_events += 1;
            return Ok(None);
        }
        PreparedEventOutcome::RedactionFailed => {
            skip("redaction_failed");
            acc.skipped_redaction_failed_events += 1;
            return Ok(None);
        }
        PreparedEventOutcome::Ready(prep) => prep,
    };
    Ok(Some((session_id, prep)))
}

impl<'a> Reading<'a> {
    fn new(ev: &NormalizedEvent, prep: &'a PreparedEvent, source_id: i64) -> Self {
        Self {
            claim: prep.claim.clone(),
            content: Some(prep),
            native_event_id: prep.native_event_id.clone(),
            vendor_meta: prep.vendor_meta_json.clone(),
            ordinal: ev.ordinal,
            inherited: ev.inherited,
            source_id: Some(source_id),
        }
    }

    /// The session says the message once more.
    fn read_again(&mut self, new: Self) -> Merged {
        let merged = self.claim.merge(new.claim);
        match merged {
            Merged::Replaced => {
                let claim = self.claim.clone();
                *self = Self { claim, ..new };
            }
            Merged::Agreed => self.source_id = self.source_id.or(new.source_id),
            Merged::Outdated | Merged::Contradicted => {}
        }
        merged
    }
}

/// Returns the ID of the event, and whether it was missing.
fn insert_event_if_missing(
    tx: &Transaction<'_>,
    provider: &str,
    now_ms: i64,
    message: &ReadMessage<'_>,
) -> Result<(String, bool), StoreError> {
    let reading = &message.reading;
    let claim = &reading.claim;
    let author = &claim.author;
    let quoted_spans =
        serde_json::to_string(&claim.quoted_spans).map_err(|_| StoreError::CorruptData {
            context: "events.quoted_spans",
        })?;
    let t3_quoted_spans =
        serde_json::to_string(&claim.t3_quoted_spans).map_err(|_| StoreError::CorruptData {
            context: "events.t3_quoted_spans",
        })?;
    let id = derive_event_id(&EventReading {
        provider,
        dedupe_key: &message.dedupe_key,
        native_event_id: reading.native_event_id.as_deref(),
        content_hash: &claim.content_hash,
        author_kind: author.kind,
        origin_kind: author.origin,
        author_basis: &author.basis,
        quoted_spans: &quoted_spans,
        t3_quoted_spans: &t3_quoted_spans,
        vendor_meta: &reading.vendor_meta,
        occurred_at: claim.occurred_at,
    });
    let content = reading.content;
    // What was read before and is kept is copied, for only the event has it.
    let inserted = tx.execute(
        "INSERT INTO events(
            id, provider, dedupe_key, native_event_id, role,
            author_kind, author_basis, origin_kind,
            text, quoted_spans, t3_quoted_spans, actions, vendor_meta, content_hash,
            occurred_at, recorded_at
         )
         SELECT ?1, ?2, ?3, ?4, COALESCE(?5, old.role),
                ?6, ?7, ?8,
                COALESCE(?9, old.text), ?10, ?11, COALESCE(?12, old.actions), ?13, ?14,
                ?15, ?16
         FROM (SELECT 1) LEFT JOIN events old ON old.id = ?17
         WHERE true
         ON CONFLICT(id) DO NOTHING",
        params![
            id.as_str(),
            provider,
            message.dedupe_key,
            reading.native_event_id.as_deref(),
            content.map(|content| content.role.as_str()),
            author.kind.as_str(),
            author.basis,
            author.origin.as_str(),
            content.map(|content| content.redacted_text.as_str()),
            quoted_spans,
            t3_quoted_spans,
            content.map(|content| content.actions_json.as_str()),
            reading.vendor_meta,
            claim.content_hash.as_slice(),
            claim.occurred_at,
            now_ms,
            message.stored_as.as_deref(),
        ],
    )?;
    Ok((id.as_str().to_string(), inserted > 0))
}

/// A session is no longer linked to `old` but to `new`. Drop `old` if that was the last one.
fn leave_event(
    tx: &Transaction<'_>,
    link: &DeferredLink,
    old: &str,
    acc: &mut BatchAccum,
) -> Result<(), StoreError> {
    let is_linked: bool = tx.query_row(
        "SELECT EXISTS (SELECT 1 FROM session_events WHERE event_id = ?1)",
        params![old],
        |r| r.get(0),
    )?;
    // What this session proved is still about the message as this session says it. The rest is
    // about the message too, so it moves as well before it points to nothing. Non-matched
    // unknown-session evidence also follows when this was the last session of its project on `old`,
    // so an unrelated project's surviving link cannot strand it on another project's reading.
    let mut moved = tx.prepare_cached(
        "SELECT e.version_id, e.ord, v.memory_id
         FROM memory_evidence e
         JOIN memory_versions v ON v.id = e.version_id
         JOIN memories m ON m.id = v.memory_id
         WHERE e.event_id = ?1
           AND (NOT ?2
                OR EXISTS (
                    SELECT 1 FROM sessions s
                    WHERE s.id = ?3 AND s.provider = v.provider
                      AND (s.native_session_id = v.native_session_id
                           OR (v.native_session_id IS NULL
                               AND e.source_state <> 'matched'
                               AND s.project_id IS NOT NULL
                               AND s.project_id = CASE m.scope
                                   WHEN 'project' THEN m.project_id
                                   ELSE v.origin_project_id
                               END
                               AND NOT EXISTS (
                                   SELECT 1
                                   FROM session_events se2
                                   CROSS JOIN sessions s2 ON s2.id = se2.session_id
                                   WHERE se2.event_id = ?1
                                     AND s2.provider = s.provider
                                     AND s2.project_id = s.project_id
                               )))))",
    )?;
    let moved: Vec<(String, i64, String)> = moved
        .query_map(params![old, is_linked, link.session_id], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?))
        })?
        .collect::<Result<_, _>>()?;
    for (version_id, ord, memory_id) in moved {
        tx.execute(
            "UPDATE memory_evidence SET event_id = ?1 WHERE version_id = ?2 AND ord = ?3",
            params![link.event_id, version_id, ord],
        )?;
        acc.changed_memory_ids.insert(memory_id);
    }
    if is_linked {
        acc.changed_event_ids.insert(old.to_string());
        return Ok(());
    }
    tx.execute("DELETE FROM events WHERE id = ?1", params![old])?;
    acc.changed_event_ids.remove(old);
    acc.dropped_event_ids.insert(old.to_string());
    Ok(())
}

fn upsert_session_event_link(
    tx: &Transaction<'_>,
    link: &DeferredLink,
    acc: &mut BatchAccum,
) -> Result<(), StoreError> {
    if let Some(old) = link.replaces.as_deref() {
        tx.execute(
            "DELETE FROM session_events WHERE session_id = ?1 AND event_id = ?2",
            params![link.session_id, old],
        )?;
    }
    let changed = tx.execute(
        "INSERT INTO session_events(
            session_id, event_id, ordinal, inherited, source_id,
            parser_version, author_rule_version, redactor_version
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
         ON CONFLICT(session_id, event_id) DO UPDATE SET
            ordinal = excluded.ordinal,
            inherited = excluded.inherited,
            source_id = excluded.source_id,
            parser_version = excluded.parser_version,
            author_rule_version = excluded.author_rule_version,
            redactor_version = excluded.redactor_version
         WHERE (ordinal, inherited, source_id,
                parser_version, author_rule_version, redactor_version)
            IS NOT (excluded.ordinal, excluded.inherited, excluded.source_id,
                    excluded.parser_version, excluded.author_rule_version,
                    excluded.redactor_version)",
        params![
            link.session_id,
            link.event_id,
            link.ordinal,
            i64::from(link.inherited),
            link.source_id,
            link.versions.parser,
            link.versions.author_rule,
            link.versions.redactor,
        ],
    )?;
    if changed > 0 {
        acc.links_upserted += 1;
        acc.changed_event_ids.insert(link.event_id.clone());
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

/// Parse a `Reading` whose 15 columns start at `base`:
/// `(content_hash, occurred_at, native_event_id, vendor_meta, author_basis, ordinal, inherited,
///   source_id, parser_version, author_rule_version, redactor_version, author_kind, origin_kind,
///   quoted_spans, t3_quoted_spans)`.
fn parse_reading_row(row: &Row<'_>, base: usize) -> Result<Reading<'static>, StoreError> {
    let mut reading = Reading {
        claim: Claim {
            content_hash: row.get(base)?,
            occurred_at: row.get(base + 1)?,
            author: Author {
                kind: AuthorKind::Unknown,
                origin: OriginKind::Unknown,
                basis: row.get(base + 4)?,
            },
            quoted_spans: Vec::new(),
            t3_quoted_spans: Vec::new(),
            versions: Versions {
                parser: row.get(base + 8)?,
                author_rule: row.get(base + 9)?,
                redactor: row.get(base + 10)?,
            },
        },
        content: None,
        native_event_id: row.get(base + 2)?,
        vendor_meta: row.get(base + 3)?,
        ordinal: row.get(base + 5)?,
        inherited: row.get(base + 6)?,
        source_id: row.get(base + 7)?,
    };
    let kind: String = row.get(base + 11)?;
    let origin: String = row.get(base + 12)?;
    let quoted_spans: String = row.get(base + 13)?;
    let t3_quoted_spans: String = row.get(base + 14)?;
    reading.claim.author.kind = parse_stored(&kind, "events.author_kind")?;
    reading.claim.author.origin = parse_stored(&origin, "events.origin_kind")?;
    reading.claim.quoted_spans = parse_json(&quoted_spans, "events.quoted_spans")?;
    reading.claim.t3_quoted_spans = parse_json(&t3_quoted_spans, "events.t3_quoted_spans")?;
    Ok(reading)
}

/// The event that a session is linked to for a message, and how it reads the message so far.
fn load_reading(
    tx: &Transaction<'_>,
    session_id: &str,
    provider: &str,
    dedupe_key: &str,
) -> Result<Option<(String, Reading<'static>)>, StoreError> {
    let mut stmt = tx.prepare_cached(
        "SELECT e.id, e.content_hash, e.occurred_at, e.native_event_id, e.vendor_meta,
                e.author_basis, se.ordinal, se.inherited, se.source_id,
                se.parser_version, se.author_rule_version, se.redactor_version,
                e.author_kind, e.origin_kind, e.quoted_spans, e.t3_quoted_spans
         FROM events e
         JOIN session_events se ON se.event_id = e.id AND se.session_id = ?1
         WHERE e.provider = ?2 AND e.dedupe_key = ?3",
    )?;
    let mut rows = stmt.query(params![session_id, provider, dedupe_key])?;
    let Some(row) = rows.next()? else {
        return Ok(None);
    };
    let event_id: String = row.get(0)?;
    let reading = parse_reading_row(row, 1)?;
    Ok(Some((event_id, reading)))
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
