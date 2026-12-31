//! Background reflection storage rules (`docs/REFLECT_PLAN.md` §10.1–§10.3):
//! consent persistence, shared agent-visibility predicate, session selection,
//! sanitized material assembly, atomic proposal writing, and status counts.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};

use rusqlite::{Connection, OptionalExtension, Transaction, params};
use siltbed_core::claims::is_content_conflict;
use siltbed_core::ids::{EventId, MemoryId, ProjectId, SessionId, VersionId};
use siltbed_core::ingest::is_author_pending;
use siltbed_core::model::{
    AgentAccessMode, AuthorKind, Category, EffectiveBasis, Lifecycle, QuotedSpan, Scope,
    SourceProvider, TranscriptRole, merge_quoted_spans,
};
use siltbed_core::own_words::{extract_reflect_user_words, t3_added_ranges};
use siltbed_core::quote::locate_quote;
use siltbed_core::redact::RedactorConfig;
use siltbed_core::reflect::{
    REFLECT_ASSISTANT_PREVIEW_CHARS, REFLECT_EXISTING_MEMORY_BODY_CHARS,
    REFLECT_MAX_EXISTING_MEMORIES, REFLECT_MAX_PROPOSALS_PER_SESSION, REFLECT_MAX_REQUEST_CHARS,
    REFLECT_USER_TURN_MAX_CHARS, ReflectAbortReason, ReflectCandidate, ReflectCandidatesRequest,
    ReflectCandidatesResponse, ReflectConsent, ReflectConsentSetRequest, ReflectConsentSource,
    ReflectConsentState, ReflectConsentValidationError, ReflectDropReason, ReflectDroppedProposal,
    ReflectEngineKind, ReflectExistingMemory, ReflectMaterial, ReflectMaterialChunk,
    ReflectMaterialOutcome, ReflectMaterialRequest, ReflectSeenMessage, ReflectSessionRecord,
    ReflectSessionState, ReflectStatusCounts, ReflectStatusCountsRequest, ReflectTurn,
    ReflectWrittenProposal, WriteReflectProposalsOutcome, WriteReflectProposalsReport,
    WriteReflectProposalsRequest, is_path_inside_dir_lexical, rendered_reflect_prompt_chars,
};
use siltbed_core::trust::WriteActor;

use crate::egress::{
    ConsentValidationError, is_event_allowed_in_set, is_memory_egress_allowed_in_set,
    is_project_allowed_in_set, is_valid_hex64, text_is_secret_free,
    validate_single_consent_project,
};
use crate::evidence::{QuoteOrigin, examine_message};
use crate::ingest::is_session_tombstoned;
use crate::memory::{
    bind_reflect_evidence_in_tx, load_memory, load_version, remember_in_tx,
    validate_and_redact_remember,
};
use crate::projects::{collect_project_merge_group, resolve_merged_project};
use crate::truth::{load_tombstone_hmac_key, map_sqlite_err, read_access_policy_in_conn};
use crate::types::{RememberOutcome, RememberRequest};
use crate::{StoreError, parse_json, parse_stored};

/// Single authoritative SQL predicate for whether memory version `v` of memory `m` is visible
/// to agents with respect to background reflection (§10.2).
///
/// A version recorded in `reflect_outputs` that is not the memory's current
/// `effective_version_id` does not exist for agents.
macro_rules! agent_visible_version_sql {
    () => {
        "(v.id IS m.effective_version_id OR NOT EXISTS (SELECT 1 FROM reflect_outputs ro WHERE ro.version_id = v.id))"
    };
}
pub(crate) use agent_visible_version_sql;

/// Check whether `version_id` is recorded in `reflect_outputs` (§10.1).
pub(crate) fn is_version_reflect_output(
    conn: &Connection,
    version_id: &str,
) -> Result<bool, StoreError> {
    let found: Option<i64> = conn
        .prepare_cached("SELECT 1 FROM reflect_outputs WHERE version_id = ?1")
        .map_err(map_sqlite_err)?
        .query_row([version_id], |r| r.get(0))
        .optional()
        .map_err(map_sqlite_err)?;
    Ok(found.is_some())
}

/// Load `reflect_outputs.anchor_at` for `version_id`, if it was produced by background reflection.
pub(crate) fn load_reflect_anchor_at(
    conn: &Connection,
    version_id: &str,
) -> Result<Option<i64>, StoreError> {
    conn.prepare_cached("SELECT anchor_at FROM reflect_outputs WHERE version_id = ?1")
        .map_err(map_sqlite_err)?
        .query_row([version_id], |r| r.get(0))
        .optional()
        .map_err(map_sqlite_err)
}

/// Check whether a single version `(version_id, effective_version_id)` is hidden from agents
/// (§10.2): true iff `version_id` is in `reflect_outputs` and is NOT `effective_version_id`.
pub(crate) fn is_version_hidden_from_agent(
    conn: &Connection,
    version_id: &str,
    effective_version_id: Option<&str>,
) -> Result<bool, StoreError> {
    if effective_version_id == Some(version_id) {
        return Ok(false);
    }
    is_version_reflect_output(conn, version_id)
}

/// Check whether a memory as a whole is hidden from agents (§10.2): true iff the memory has no
/// agent-visible version (i.e. `effective_version_id` is `None` and every version of the memory
/// is an unapproved background reflection output).
pub(crate) fn is_memory_hidden_from_agent(
    conn: &Connection,
    memory_id: &str,
    effective_version_id: Option<&str>,
) -> Result<bool, StoreError> {
    if effective_version_id.is_some() {
        return Ok(false);
    }
    let has_visible: bool = conn
        .prepare_cached(concat!(
            "SELECT EXISTS (
                SELECT 1
                FROM memory_versions v
                JOIN memories m ON m.id = v.memory_id
                WHERE m.id = ?1 AND ",
            agent_visible_version_sql!(),
            ")"
        ))
        .map_err(map_sqlite_err)?
        .query_row([memory_id], |r| r.get(0))
        .map_err(map_sqlite_err)?;
    Ok(!has_visible)
}

/// Read the single-row `reflect_consent` + `reflect_consent_sources` + `reflect_consent_projects`
/// tables from a schema v6+ connection (§10.1).
#[allow(clippy::too_many_lines)]
pub(crate) fn read_reflect_consent_in_conn(
    conn: &Connection,
) -> Result<ReflectConsentState, StoreError> {
    let row: Option<(i64, Option<i64>, i64)> = conn
        .query_row(
            "SELECT revision, granted_at, include_backlog
             FROM reflect_consent
             WHERE singleton = 1",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()
        .map_err(map_sqlite_err)?;

    let Some((revision, granted_at, include_backlog_raw)) = row else {
        return Err(StoreError::StoreCorrupt {
            reason: "missing_reflect_consent",
        });
    };
    if revision < 0 {
        return Err(StoreError::CorruptData {
            context: "reflect_consent.revision",
        });
    }
    let include_backlog = match include_backlog_raw {
        0 => false,
        1 => true,
        _ => {
            return Err(StoreError::CorruptData {
                context: "reflect_consent.include_backlog",
            });
        }
    };

    let Some(granted_at) = granted_at else {
        if include_backlog {
            return Err(StoreError::CorruptData {
                context: "reflect_consent.include_backlog",
            });
        }
        return Ok(ReflectConsentState {
            active: None,
            revision,
        });
    };

    let mut sources = Vec::new();
    {
        let mut stmt = conn
            .prepare_cached(
                "SELECT provider, engine_id, engine_kind, destination, model
                 FROM reflect_consent_sources
                 ORDER BY provider ASC",
            )
            .map_err(map_sqlite_err)?;
        let mut rows = stmt.query([]).map_err(map_sqlite_err)?;
        while let Some(r) = rows.next().map_err(map_sqlite_err)? {
            let provider_s: String = r.get(0).map_err(map_sqlite_err)?;
            let engine_id: String = r.get(1).map_err(map_sqlite_err)?;
            let engine_kind_s: String = r.get(2).map_err(map_sqlite_err)?;
            let destination: String = r.get(3).map_err(map_sqlite_err)?;
            let model: String = r.get(4).map_err(map_sqlite_err)?;

            let provider: SourceProvider =
                parse_stored(&provider_s, "reflect_consent_sources.provider")?;
            if !is_valid_hex64(&engine_id) {
                return Err(StoreError::CorruptData {
                    context: "reflect_consent_sources.engine_id",
                });
            }
            let engine_kind: ReflectEngineKind =
                parse_stored(&engine_kind_s, "reflect_consent_sources.engine_kind")?;
            if destination.trim().is_empty() {
                return Err(StoreError::CorruptData {
                    context: "reflect_consent_sources.destination",
                });
            }
            if model.trim().is_empty() {
                return Err(StoreError::CorruptData {
                    context: "reflect_consent_sources.model",
                });
            }
            sources.push(ReflectConsentSource {
                provider,
                engine_id,
                engine_kind,
                destination,
                model,
            });
        }
    }

    if sources.is_empty() {
        return Err(StoreError::CorruptData {
            context: "reflect_consent_sources",
        });
    }

    let allowed_projects = {
        let mut stmt = conn
            .prepare_cached(
                "SELECT project_id FROM reflect_consent_projects ORDER BY project_id ASC",
            )
            .map_err(map_sqlite_err)?;
        let rows = stmt
            .query_map([], |r| r.get::<_, String>(0))
            .map_err(map_sqlite_err)?;
        rows.map(|r| r.map(ProjectId::from_raw))
            .collect::<Result<Vec<_>, _>>()
            .map_err(map_sqlite_err)?
    };

    Ok(ReflectConsentState {
        active: Some(ReflectConsent {
            revision,
            granted_at,
            include_backlog,
            sources,
            allowed_projects,
        }),
        revision,
    })
}

/// Void any active background reflection consent and advance `revision` to `new_revision` inside
/// an active transaction (used by revocation and backup restore, §10.1).
pub(crate) fn write_voided_reflect_consent_in_tx(
    tx: &Transaction<'_>,
    new_revision: i64,
) -> Result<(), StoreError> {
    tx.execute("DELETE FROM reflect_consent_sources", [])
        .map_err(map_sqlite_err)?;
    tx.execute("DELETE FROM reflect_consent_projects", [])
        .map_err(map_sqlite_err)?;
    tx.execute(
        "INSERT INTO reflect_consent(singleton, revision, granted_at, include_backlog)
         VALUES (1, ?1, NULL, 0)
         ON CONFLICT(singleton) DO UPDATE SET
           revision = excluded.revision,
           granted_at = NULL,
           include_backlog = 0",
        params![new_revision],
    )
    .map_err(map_sqlite_err)?;
    Ok(())
}

/// Atomically grant or replace background reflection consent in an `IMMEDIATE` transaction (§10.1).
///
/// Reuses `egress.rs`'s project eligibility rules (`validate_single_consent_project`).
pub(crate) fn set_reflect_consent_in_tx(
    tx: &Transaction<'_>,
    req: &ReflectConsentSetRequest,
    now_ms: i64,
) -> Result<ReflectConsent, ReflectConsentValidationError> {
    if req.sources.is_empty() {
        return Err(ReflectConsentValidationError::NoSources);
    }
    let mut seen_providers = BTreeSet::new();
    let mut sources = Vec::with_capacity(req.sources.len());
    for src in &req.sources {
        if !seen_providers.insert(src.provider) {
            return Err(ReflectConsentValidationError::DuplicateSource(src.provider));
        }
        if !is_valid_hex64(&src.engine_id) {
            return Err(ReflectConsentValidationError::InvalidEngineId);
        }
        if src.destination.trim().is_empty() {
            return Err(ReflectConsentValidationError::InvalidDestination);
        }
        if src.model.trim().is_empty() {
            return Err(ReflectConsentValidationError::InvalidModel);
        }
        sources.push(src.clone());
    }
    sources.sort_by(|a, b| a.provider.as_str().cmp(b.provider.as_str()));

    if req.project_ids.is_empty() {
        return Err(ReflectConsentValidationError::NoProjects);
    }
    let mut seen_projects = BTreeSet::new();
    let mut unique_projects = Vec::new();
    for pid in &req.project_ids {
        if seen_projects.insert(pid.as_str().to_owned()) {
            unique_projects.push(pid.clone());
        }
    }
    unique_projects.sort();

    let current_rev: i64 = tx
        .query_row(
            "SELECT revision FROM reflect_consent WHERE singleton = 1",
            [],
            |r| r.get(0),
        )
        .optional()
        .map_err(|err| ReflectConsentValidationError::Store(err.to_string()))?
        .unwrap_or(0);
    if let Some(expected) = req.expected_revision
        && current_rev != expected
    {
        return Err(ReflectConsentValidationError::ConsentChanged);
    }

    for pid in &unique_projects {
        validate_single_consent_project(tx, pid, &seen_projects).map_err(map_project_err)?;
    }

    let next_rev = current_rev.checked_add(1).ok_or_else(|| {
        ReflectConsentValidationError::Store("reflect_consent.revision overflow".to_owned())
    })?;

    tx.execute("DELETE FROM reflect_consent_sources", [])
        .map_err(|err| ReflectConsentValidationError::Store(err.to_string()))?;
    tx.execute("DELETE FROM reflect_consent_projects", [])
        .map_err(|err| ReflectConsentValidationError::Store(err.to_string()))?;
    tx.execute(
        "INSERT INTO reflect_consent(singleton, revision, granted_at, include_backlog)
         VALUES (1, ?1, ?2, ?3)
         ON CONFLICT(singleton) DO UPDATE SET
           revision = excluded.revision,
           granted_at = excluded.granted_at,
           include_backlog = excluded.include_backlog",
        params![next_rev, now_ms, i64::from(req.include_backlog)],
    )
    .map_err(|err| ReflectConsentValidationError::Store(err.to_string()))?;

    {
        let mut stmt = tx
            .prepare_cached(
                "INSERT INTO reflect_consent_sources(provider, engine_id, engine_kind, destination, model)
                 VALUES (?1, ?2, ?3, ?4, ?5)",
            )
            .map_err(|err| ReflectConsentValidationError::Store(err.to_string()))?;
        for src in &sources {
            stmt.execute(params![
                src.provider.as_str(),
                src.engine_id,
                src.engine_kind.as_str(),
                src.destination,
                src.model,
            ])
            .map_err(|err| ReflectConsentValidationError::Store(err.to_string()))?;
        }
    }

    {
        let mut stmt = tx
            .prepare_cached("INSERT INTO reflect_consent_projects(project_id) VALUES (?1)")
            .map_err(|err| ReflectConsentValidationError::Store(err.to_string()))?;
        for pid in &unique_projects {
            stmt.execute(params![pid.as_str()])
                .map_err(|err| ReflectConsentValidationError::Store(err.to_string()))?;
        }
    }

    Ok(ReflectConsent {
        revision: next_rev,
        granted_at: now_ms,
        include_backlog: req.include_backlog,
        sources,
        allowed_projects: unique_projects,
    })
}

fn map_project_err(err: ConsentValidationError) -> ReflectConsentValidationError {
    match err {
        ConsentValidationError::NoProjects => ReflectConsentValidationError::NoProjects,
        ConsentValidationError::ProjectNotFound(pid) => {
            ReflectConsentValidationError::ProjectNotFound(pid)
        }
        ConsentValidationError::ProjectNotEligible { project_id, reason } => {
            ReflectConsentValidationError::ProjectNotEligible { project_id, reason }
        }
        ConsentValidationError::ConsentChanged => ReflectConsentValidationError::ConsentChanged,
        ConsentValidationError::Store(msg) => ReflectConsentValidationError::Store(msg),
        ConsentValidationError::InvalidSpecId
        | ConsentValidationError::InvalidEndpoint
        | ConsentValidationError::InvalidModel => {
            ReflectConsentValidationError::Store("unexpected project validation error".to_owned())
        }
    }
}

struct RawSessionMeta {
    session_id: String,
    provider: SourceProvider,
    native_session_id: String,
    project_id: Option<String>,
    parent_session_id: Option<String>,
    cwd: Option<String>,
    last_event_at: Option<i64>,
    text_purged_at: Option<i64>,
    rs_state: Option<ReflectSessionState>,
    rs_consecutive_failures: u32,
}

struct RawSessionEvent {
    id: String,
    provider: String,
    dedupe_key: String,
    role: TranscriptRole,
    author_kind: AuthorKind,
    author_basis: String,
    text: String,
    quoted_spans: Vec<QuotedSpan>,
    t3_quoted_spans: Vec<QuotedSpan>,
    occurred_at: Option<i64>,
    recorded_at: i64,
    already_reflected: bool,
}

impl RawSessionEvent {
    fn is_valid_human_user(&self) -> bool {
        self.role == TranscriptRole::User
            && self.author_kind == AuthorKind::Human
            && !is_content_conflict(&self.author_basis)
            && !is_author_pending(&self.author_basis)
    }

    fn event_time(&self) -> i64 {
        self.occurred_at.unwrap_or(self.recorded_at)
    }
}

/// Shared consent timestamp filter (§3, §10.3):
/// when `include_backlog == false`, any message (user or assistant) whose `event_time()` precedes
/// `granted_at` is neither counted as new nor included as background context nor sent.
fn is_event_eligible_for_consent(ev: &RawSessionEvent, consent: &ReflectConsent) -> bool {
    consent.include_backlog || ev.event_time() >= consent.granted_at
}

fn normalize_with_existing_prefix(path: &Path) -> PathBuf {
    if let Ok(canon) = std::fs::canonicalize(path) {
        return canon;
    }
    let mut tail = Vec::new();
    let mut cur = path;
    while let Some(parent) = cur.parent() {
        if let Some(name) = cur.file_name() {
            tail.push(name.to_os_string());
        }
        if let Ok(mut base) = std::fs::canonicalize(parent) {
            for part in tail.into_iter().rev() {
                base.push(part);
            }
            return base;
        }
        cur = parent;
    }
    path.to_path_buf()
}

/// Component-based check whether `cwd` lies inside `reflect_run_dir`, accounting for symlinks
/// on `root` (even after ephemeral subdirectories are removed) and macOS `/private` prefixes (§10.4).
pub fn is_cwd_inside_reflect_run_dir_path(cwd: &str, reflect_run_dir: &str) -> bool {
    if cwd.is_empty() || reflect_run_dir.is_empty() {
        return false;
    }
    let cwd_p = Path::new(cwd);
    let dir_p = Path::new(reflect_run_dir);
    if is_path_inside_dir_lexical(cwd_p, dir_p) {
        return true;
    }
    let cwd_canon = normalize_with_existing_prefix(cwd_p);
    let dir_canon = normalize_with_existing_prefix(dir_p);
    is_path_inside_dir_lexical(&cwd_canon, &dir_canon)
        || is_path_inside_dir_lexical(&cwd_canon, dir_p)
        || is_path_inside_dir_lexical(cwd_p, &dir_canon)
}

fn is_cwd_inside_reflect_run_dir(cwd: Option<&str>, reflect_run_dir: Option<&str>) -> bool {
    let (Some(cwd), Some(run_dir)) = (cwd, reflect_run_dir) else {
        return false;
    };
    is_cwd_inside_reflect_run_dir_path(cwd, run_dir)
}

fn is_quiet_enough(now_ms: i64, last_event_at: i64, quiet_ms: i64) -> bool {
    (i128::from(now_ms) - i128::from(last_event_at)) >= i128::from(quiet_ms)
}

fn truncate_chars_trimmed(text: &str, max_chars: usize) -> Option<String> {
    let trimmed = text.trim();
    if trimmed.is_empty() || max_chars == 0 {
        return None;
    }
    let sliced = match trimmed.char_indices().nth(max_chars) {
        Some((cut, _)) => &trimmed[..cut],
        None => trimmed,
    };
    let out = sliced.trim_end();
    (!out.is_empty()).then(|| out.to_owned())
}

fn parse_optional_spans(raw: &str, context: &'static str) -> Result<Vec<QuotedSpan>, StoreError> {
    if raw == "[]" {
        return Ok(Vec::new());
    }
    parse_json(raw, context)
}

/// Load all events linked to `session_id` in chronological order `(se.ordinal ASC, e.id ASC)`,
/// annotated with whether `(e.provider, e.dedupe_key)` has already been recorded in
/// `reflect_messages` (§10.1, §10.8).
fn load_session_events_chronological(
    conn: &Connection,
    session_id: &str,
) -> Result<Vec<RawSessionEvent>, StoreError> {
    let mut stmt = conn
        .prepare_cached(
            "SELECT e.id, e.provider, e.dedupe_key, e.role, e.author_kind, e.author_basis,
                    e.text, e.quoted_spans, e.t3_quoted_spans, e.occurred_at, e.recorded_at,
                    EXISTS (
                        SELECT 1
                        FROM reflect_messages rm
                        WHERE rm.provider = e.provider AND rm.dedupe_key = e.dedupe_key
                    ) AS already_reflected
             FROM session_events se
             JOIN events e ON e.id = se.event_id
             WHERE se.session_id = ?1
             ORDER BY se.ordinal ASC, e.id ASC",
        )
        .map_err(map_sqlite_err)?;
    let mut rows = stmt.query([session_id]).map_err(map_sqlite_err)?;
    let mut out = Vec::new();
    while let Some(r) = rows.next().map_err(map_sqlite_err)? {
        let role_s: String = r.get(3).map_err(map_sqlite_err)?;
        let author_kind_s: String = r.get(4).map_err(map_sqlite_err)?;
        let quoted_raw: String = r.get(7).map_err(map_sqlite_err)?;
        let t3_raw: String = r.get(8).map_err(map_sqlite_err)?;
        out.push(RawSessionEvent {
            id: r.get(0).map_err(map_sqlite_err)?,
            provider: r.get(1).map_err(map_sqlite_err)?,
            dedupe_key: r.get(2).map_err(map_sqlite_err)?,
            role: parse_stored(&role_s, "events.role")?,
            author_kind: parse_stored(&author_kind_s, "events.author_kind")?,
            author_basis: r.get(5).map_err(map_sqlite_err)?,
            text: r.get(6).map_err(map_sqlite_err)?,
            quoted_spans: parse_optional_spans(&quoted_raw, "events.quoted_spans")?,
            t3_quoted_spans: parse_optional_spans(&t3_raw, "events.t3_quoted_spans")?,
            occurred_at: r.get(9).map_err(map_sqlite_err)?,
            recorded_at: r.get(10).map_err(map_sqlite_err)?,
            already_reflected: r.get::<_, i64>(11).map_err(map_sqlite_err)? != 0,
        });
    }
    Ok(out)
}

/// Fast indexed query returning only unreflected, consent-eligible, timestamped human user events
/// for `session_id` (uses `ix_se_order`, `events(id)`, and `ix_reflect_messages_provider_key` with
/// zero `SCAN events`).
///
/// Matches the exact new-turn predicate of [`build_reflect_turns`] so candidate selection, quiet
/// scheduling, preview, and status counts never disagree with [`load_reflect_material_in_conn`].
fn count_unreflected_sendable_user_messages(
    conn: &Connection,
    allowed_projects: &BTreeSet<String>,
    redactor_override: Option<RedactorConfig>,
    session_id: &str,
    include_backlog: bool,
    cutoff_ms: i64,
    stop_after_one: bool,
) -> Result<usize, StoreError> {
    let mut stmt = conn
        .prepare_cached(
            "SELECT e.id, e.provider, e.dedupe_key, e.role, e.author_kind, e.author_basis,
                    e.text, e.quoted_spans, e.t3_quoted_spans, e.occurred_at, e.recorded_at
             FROM session_events se
             JOIN events e ON e.id = se.event_id
             WHERE se.session_id = ?1
               AND e.role = 'user'
               AND e.author_kind = 'human'
               AND e.occurred_at IS NOT NULL
               AND (?2 = 1 OR e.occurred_at >= ?3)
               AND NOT EXISTS (
                   SELECT 1
                   FROM reflect_messages rm
                   WHERE rm.provider = e.provider AND rm.dedupe_key = e.dedupe_key
               )
             ORDER BY se.ordinal ASC, e.id ASC",
        )
        .map_err(map_sqlite_err)?;
    let mut rows = stmt
        .query(params![session_id, i64::from(include_backlog), cutoff_ms])
        .map_err(map_sqlite_err)?;
    let mut count = 0usize;
    while let Some(r) = rows.next().map_err(map_sqlite_err)? {
        let role_s: String = r.get(3).map_err(map_sqlite_err)?;
        let author_kind_s: String = r.get(4).map_err(map_sqlite_err)?;
        let quoted_raw: String = r.get(7).map_err(map_sqlite_err)?;
        let t3_raw: String = r.get(8).map_err(map_sqlite_err)?;
        let ev = RawSessionEvent {
            id: r.get(0).map_err(map_sqlite_err)?,
            provider: r.get(1).map_err(map_sqlite_err)?,
            dedupe_key: r.get(2).map_err(map_sqlite_err)?,
            role: parse_stored(&role_s, "events.role")?,
            author_kind: parse_stored(&author_kind_s, "events.author_kind")?,
            author_basis: r.get(5).map_err(map_sqlite_err)?,
            text: r.get(6).map_err(map_sqlite_err)?,
            quoted_spans: parse_optional_spans(&quoted_raw, "events.quoted_spans")?,
            t3_quoted_spans: parse_optional_spans(&t3_raw, "events.t3_quoted_spans")?,
            occurred_at: r.get(9).map_err(map_sqlite_err)?,
            recorded_at: r.get(10).map_err(map_sqlite_err)?,
            already_reflected: false,
        };
        if extract_sendable_user_text(conn, allowed_projects, redactor_override, &ev).is_some() {
            count += 1;
            if stop_after_one {
                return Ok(count);
            }
        }
    }
    Ok(count)
}

fn load_session_max_event_time(
    conn: &Connection,
    session_id: &str,
) -> Result<Option<i64>, StoreError> {
    conn.prepare_cached(
        "SELECT MAX(COALESCE(e.occurred_at, e.recorded_at))
         FROM session_events se
         JOIN events e ON e.id = se.event_id
         WHERE se.session_id = ?1",
    )
    .map_err(map_sqlite_err)?
    .query_row([session_id], |r| r.get(0))
    .map_err(map_sqlite_err)
}

struct BuiltReflectTurns {
    turns: Vec<ReflectTurn>,
    seen_messages: Vec<ReflectSeenMessage>,
}

/// Shared turn extraction and assistant-reply attachment loop used by both
/// `load_reflect_material_in_conn` and `preview_reflect_scope_in_conn` (§10.3, §10.8).
///
/// - Progress (`is_new`) comes strictly from `!ev.already_reflected` (`reflect_messages`).
/// - Every consent-eligible valid human user message (including messages withheld for secrets,
///   cross-project egress, or missing timestamps) is collected into `seen_messages`.
/// - ANY `role == 'user'` event (including compaction summaries, harness/injected prompts,
///   pre-consent messages, or withheld messages) breaks attachment so subsequent assistant replies
///   never attach to an earlier human user turn.
fn build_reflect_turns(
    conn: &Connection,
    allowed_projects: &BTreeSet<String>,
    redactor_override: Option<RedactorConfig>,
    events: &[RawSessionEvent],
    include_backlog: bool,
    cutoff_ms: i64,
) -> BuiltReflectTurns {
    let mut turns: Vec<ReflectTurn> = Vec::new();
    let mut seen_messages: Vec<ReflectSeenMessage> = Vec::new();
    let mut seen_keys: HashSet<(SourceProvider, String)> = HashSet::new();
    let mut current_turn_idx: Option<usize> = None;

    for ev in events {
        let eligible = include_backlog || ev.event_time() >= cutoff_ms;
        if ev.role == TranscriptRole::User {
            if !eligible || !ev.is_valid_human_user() {
                // Any non-eligible or non-human user turn (compaction summary, harness prompt,
                // pending/conflict attribution) breaks assistant attachment (§10.8).
                current_turn_idx = None;
                continue;
            }
            if !ev.dedupe_key.is_empty()
                && let Ok(provider) = ev.provider.parse::<SourceProvider>()
                && seen_keys.insert((provider, ev.dedupe_key.clone()))
            {
                seen_messages.push(ReflectSeenMessage {
                    provider,
                    dedupe_key: ev.dedupe_key.clone(),
                });
            }
            if let Some((occurred_at, user_text)) =
                extract_sendable_user_text(conn, allowed_projects, redactor_override, ev)
            {
                let short_id = format!("U{}", turns.len() + 1);
                turns.push(ReflectTurn {
                    short_id,
                    event_id: EventId::from_raw(ev.id.clone()),
                    occurred_at,
                    is_new: !ev.already_reflected,
                    user_text,
                    assistant_preview: None,
                });
                current_turn_idx = Some(turns.len() - 1);
            } else {
                // Withheld user message also breaks assistant attachment.
                current_turn_idx = None;
            }
        } else if ev.role == TranscriptRole::Assistant
            && eligible
            && let Some(idx) = current_turn_idx
        {
            if ev.text.trim().is_empty() {
                continue;
            }
            if !is_event_allowed_in_set(conn, allowed_projects, &ev.id)
                || !text_is_secret_free(&ev.text, redactor_override)
            {
                turns[idx].assistant_preview = None;
                continue;
            }
            let preview = truncate_chars_trimmed(&ev.text, REFLECT_ASSISTANT_PREVIEW_CHARS)
                .filter(|p| text_is_secret_free(p, redactor_override));
            turns[idx].assistant_preview = preview;
        }
    }

    BuiltReflectTurns {
        turns,
        seen_messages,
    }
}

fn extract_sendable_user_text(
    conn: &Connection,
    allowed_projects: &BTreeSet<String>,
    redactor_override: Option<RedactorConfig>,
    ev: &RawSessionEvent,
) -> Option<(i64, String)> {
    if !ev.is_valid_human_user() {
        return None;
    }
    let occurred_at = ev.occurred_at?;
    if !is_event_allowed_in_set(conn, allowed_projects, &ev.id) {
        return None;
    }
    if !text_is_secret_free(&ev.text, redactor_override) {
        return None;
    }
    let own = extract_reflect_user_words(
        &ev.text,
        &ev.quoted_spans,
        &ev.t3_quoted_spans,
        REFLECT_USER_TURN_MAX_CHARS,
    )?;
    if !text_is_secret_free(&own, redactor_override) {
        return None;
    }
    Some((occurred_at, own))
}

fn allowed_projects_set(consent: &ReflectConsent) -> BTreeSet<String> {
    consent
        .allowed_projects
        .iter()
        .map(|p| p.as_str().to_owned())
        .collect()
}

fn consent_source_map(consent: &ReflectConsent) -> HashMap<SourceProvider, &ReflectConsentSource> {
    consent.sources.iter().map(|s| (s.provider, s)).collect()
}

#[allow(clippy::too_many_arguments)]
fn check_session_reflect_eligibility<'a>(
    conn: &Connection,
    hmac_key: &[u8; crate::truth::TOMBSTONE_HMAC_KEY_BYTES],
    sources: &HashMap<SourceProvider, &'a ReflectConsentSource>,
    allowed_projects: &BTreeSet<String>,
    session: &RawSessionMeta,
    expected_engine_id: Option<&str>,
    reflect_run_dir: Option<&str>,
    max_session_failures: Option<u32>,
) -> Result<Result<(&'a ReflectConsentSource, String), ReflectAbortReason>, StoreError> {
    if is_session_tombstoned(
        conn,
        hmac_key,
        session.provider.as_str(),
        &session.native_session_id,
    )? || session.rs_state == Some(ReflectSessionState::Blocked)
    {
        return Ok(Err(ReflectAbortReason::SessionBlocked));
    }
    if let Some(max_fail) = max_session_failures
        && session.rs_state == Some(ReflectSessionState::Failed)
        && session.rs_consecutive_failures >= max_fail
    {
        return Ok(Err(ReflectAbortReason::SessionNotEligible));
    }
    if session.parent_session_id.is_some()
        || session.text_purged_at.is_some()
        || is_cwd_inside_reflect_run_dir(session.cwd.as_deref(), reflect_run_dir)
    {
        return Ok(Err(ReflectAbortReason::SessionNotEligible));
    }
    let Some(src) = sources.get(&session.provider) else {
        let reason = if expected_engine_id.is_some() {
            ReflectAbortReason::ConsentChanged
        } else {
            ReflectAbortReason::SessionNotEligible
        };
        return Ok(Err(reason));
    };
    if let Some(eid) = expected_engine_id
        && src.engine_id != eid
    {
        return Ok(Err(ReflectAbortReason::EngineChanged));
    }
    let Some(project_id) = session.project_id.as_deref() else {
        return Ok(Err(ReflectAbortReason::ProjectNotAllowed));
    };
    if !is_project_allowed_in_set(conn, allowed_projects, project_id) {
        return Ok(Err(ReflectAbortReason::ProjectNotAllowed));
    }
    Ok(Ok((src, project_id.to_owned())))
}

fn load_session_meta(
    conn: &Connection,
    session_id: &str,
) -> Result<Option<RawSessionMeta>, StoreError> {
    let row = conn
        .prepare_cached(
            "SELECT s.id, s.provider, s.native_session_id, s.project_id,
                    s.parent_session_id, s.cwd, s.last_event_at, s.text_purged_at,
                    rs.state, rs.consecutive_failures
             FROM sessions s
             LEFT JOIN reflect_sessions rs ON rs.session_id = s.id
             WHERE s.id = ?1",
        )
        .map_err(map_sqlite_err)?
        .query_row([session_id], parse_raw_session_meta_row)
        .optional()
        .map_err(map_sqlite_err)?;
    row.transpose()
}

fn load_sessions_for_allowed_projects(
    conn: &Connection,
    allowed_projects: &BTreeSet<String>,
) -> Result<Vec<RawSessionMeta>, StoreError> {
    let mut sessions = Vec::new();
    let mut stmt = conn
        .prepare_cached(
            "SELECT s.id, s.provider, s.native_session_id, s.project_id,
                    s.parent_session_id, s.cwd, s.last_event_at, s.text_purged_at,
                    rs.state, rs.consecutive_failures
             FROM sessions s
             LEFT JOIN reflect_sessions rs ON rs.session_id = s.id
             WHERE s.project_id = ?1
               AND s.parent_session_id IS NULL
               AND s.text_purged_at IS NULL",
        )
        .map_err(map_sqlite_err)?;
    for pid in allowed_projects {
        let mut rows = stmt.query([pid]).map_err(map_sqlite_err)?;
        while let Some(r) = rows.next().map_err(map_sqlite_err)? {
            sessions.push(parse_raw_session_meta_row(r).map_err(map_sqlite_err)??);
        }
    }
    Ok(sessions)
}

fn parse_raw_session_meta_row(
    r: &rusqlite::Row<'_>,
) -> rusqlite::Result<Result<RawSessionMeta, StoreError>> {
    let session_id: String = r.get(0)?;
    let provider_s: String = r.get(1)?;
    let native_session_id: String = r.get(2)?;
    let project_id: Option<String> = r.get(3)?;
    let parent_session_id: Option<String> = r.get(4)?;
    let cwd: Option<String> = r.get(5)?;
    let last_event_at: Option<i64> = r.get(6)?;
    let text_purged_at: Option<i64> = r.get(7)?;
    let rs_state_s: Option<String> = r.get(8)?;
    let rs_failures_raw: Option<i64> = r.get(9)?;

    let res = (|| {
        let provider: SourceProvider = parse_stored(&provider_s, "sessions.provider")?;
        let rs_state = rs_state_s
            .as_deref()
            .map(|s| parse_stored::<ReflectSessionState>(s, "reflect_sessions.state"))
            .transpose()?;
        let rs_consecutive_failures = match rs_failures_raw {
            None => 0,
            Some(v) => u32::try_from(v).map_err(|_| StoreError::CorruptData {
                context: "reflect_sessions.consecutive_failures",
            })?,
        };
        Ok(RawSessionMeta {
            session_id,
            provider,
            native_session_id,
            project_id,
            parent_session_id,
            cwd,
            last_event_at,
            text_purged_at,
            rs_state,
            rs_consecutive_failures,
        })
    })();
    Ok(res)
}

/// Select sessions eligible for background reflection (`docs/REFLECT_PLAN.md` §3, §10.3, §10.8).
///
/// Ordered new-before-backlog, newest-first (`last_event_at DESC`, tie-broken by `session_id ASC`).
#[allow(clippy::too_many_lines)]
pub(crate) fn list_reflect_candidates_in_conn(
    conn: &Connection,
    redactor_override: Option<RedactorConfig>,
    req: &ReflectCandidatesRequest,
) -> Result<ReflectCandidatesResponse, StoreError> {
    let consent_state = read_reflect_consent_in_conn(conn)?;
    let policy = read_access_policy_in_conn(conn)?;
    if policy.agent_mode == AgentAccessMode::HumanOnly {
        return Ok(ReflectCandidatesResponse {
            consent_revision: consent_state.revision,
            candidates: Vec::new(),
        });
    }
    let Some(active) = consent_state.active else {
        return Ok(ReflectCandidatesResponse {
            consent_revision: consent_state.revision,
            candidates: Vec::new(),
        });
    };

    let sources = consent_source_map(&active);
    let allowed_projects = allowed_projects_set(&active);
    let sessions = load_sessions_for_allowed_projects(conn, &allowed_projects)?;

    let hmac_key = load_tombstone_hmac_key(conn)?;
    let mut candidates = Vec::new();
    for s in sessions {
        let Ok((src, project_id)) = check_session_reflect_eligibility(
            conn,
            &hmac_key,
            &sources,
            &allowed_projects,
            &s,
            None,
            req.reflect_run_dir.as_deref(),
            Some(req.max_session_failures),
        )?
        else {
            continue;
        };

        let effective_last_event_at = match s.last_event_at {
            Some(ts) => Some(ts),
            None => load_session_max_event_time(conn, &s.session_id)?,
        };
        let Some(last_event_at) = effective_last_event_at else {
            continue;
        };
        if !is_quiet_enough(req.now_ms, last_event_at, req.quiet_ms) {
            continue;
        }
        let is_backlog = last_event_at < active.granted_at;
        if is_backlog && !active.include_backlog {
            continue;
        }

        let new_user_messages = count_unreflected_sendable_user_messages(
            conn,
            &allowed_projects,
            redactor_override,
            &s.session_id,
            active.include_backlog,
            active.granted_at,
            false,
        )?;
        if new_user_messages == 0 {
            continue;
        }

        candidates.push(ReflectCandidate {
            session_id: SessionId::from_raw(s.session_id),
            provider: s.provider,
            native_session_id: s.native_session_id,
            project_id: ProjectId::from_raw(project_id),
            engine_id: src.engine_id.clone(),
            engine_kind: src.engine_kind,
            last_event_at,
            is_backlog,
            new_user_messages,
        });
    }

    candidates.sort_by(|a, b| {
        a.is_backlog
            .cmp(&b.is_backlog)
            .then_with(|| b.last_event_at.cmp(&a.last_event_at))
            .then_with(|| a.session_id.cmp(&b.session_id))
    });
    if let Some(limit) = req.limit {
        candidates.truncate(limit);
    }

    Ok(ReflectCandidatesResponse {
        consent_revision: active.revision,
        candidates,
    })
}

/// Assemble sanitized, egress-verified, bounded reflection material for one session (§3, §10.3, §10.8).
#[allow(clippy::too_many_lines)]
pub(crate) fn load_reflect_material_in_conn(
    conn: &Connection,
    redactor_override: Option<RedactorConfig>,
    req: &ReflectMaterialRequest,
) -> Result<ReflectMaterialOutcome, StoreError> {
    let policy = read_access_policy_in_conn(conn)?;
    if policy.agent_mode == AgentAccessMode::HumanOnly {
        return Ok(ReflectMaterialOutcome::Aborted(
            ReflectAbortReason::HumanOnly,
        ));
    }
    let consent_state = read_reflect_consent_in_conn(conn)?;
    let Some(active) = consent_state.active else {
        return Ok(ReflectMaterialOutcome::Aborted(
            ReflectAbortReason::NoConsent,
        ));
    };
    if let Some(expected_rev) = req.expected_consent_revision
        && active.revision != expected_rev
    {
        return Ok(ReflectMaterialOutcome::Aborted(
            ReflectAbortReason::ConsentChanged,
        ));
    }

    let Some(s) = load_session_meta(conn, req.session_id.as_str())? else {
        return Ok(ReflectMaterialOutcome::Aborted(
            ReflectAbortReason::SessionNotFound,
        ));
    };
    let hmac_key = load_tombstone_hmac_key(conn)?;
    let sources = consent_source_map(&active);
    let allowed_projects = allowed_projects_set(&active);
    let (src, project_id) = match check_session_reflect_eligibility(
        conn,
        &hmac_key,
        &sources,
        &allowed_projects,
        &s,
        None,
        req.reflect_run_dir.as_deref(),
        None,
    )? {
        Ok(ok) => ok,
        Err(reason) => return Ok(ReflectMaterialOutcome::Aborted(reason)),
    };

    let events = load_session_events_chronological(conn, &s.session_id)?;
    let effective_last_event_at = s
        .last_event_at
        .or_else(|| events.iter().map(RawSessionEvent::event_time).max());
    if let Some(last_at) = effective_last_event_at
        && last_at < active.granted_at
        && !active.include_backlog
    {
        return Ok(ReflectMaterialOutcome::Aborted(
            ReflectAbortReason::SessionNotEligible,
        ));
    }

    let built = build_reflect_turns(
        conn,
        &allowed_projects,
        redactor_override,
        &events,
        active.include_backlog,
        active.granted_at,
    );
    let mut existing_memories = load_existing_memories_for_reflect(
        conn,
        &project_id,
        &allowed_projects,
        redactor_override,
    )?;
    let chunks = chunk_reflect_turns_within_budget(built.turns, &mut existing_memories);

    Ok(ReflectMaterialOutcome::Ready(ReflectMaterial {
        consent_revision: active.revision,
        session_id: SessionId::from_raw(s.session_id),
        provider: s.provider,
        native_session_id: s.native_session_id,
        project_id: ProjectId::from_raw(project_id),
        engine_id: src.engine_id.clone(),
        existing_memories,
        chunks,
        seen_messages: built.seen_messages,
    }))
}

fn load_existing_memories_for_reflect(
    conn: &Connection,
    session_project_id: &str,
    allowed_projects: &BTreeSet<String>,
    redactor_override: Option<RedactorConfig>,
) -> Result<Vec<ReflectExistingMemory>, StoreError> {
    struct RawExistingMem {
        memory_id: String,
        project_id: String,
        effective_version_id: String,
        effective_basis: Option<EffectiveBasis>,
        category: Category,
        title: String,
        body: String,
        recorded_at: i64,
    }

    let canonical = resolve_merged_project(conn, session_project_id)?;
    let group = collect_project_merge_group(conn, &canonical)?;

    let mut raw_rows = Vec::new();
    {
        let mut stmt = conn
            .prepare_cached(
                "SELECT m.id, m.project_id, m.effective_version_id, m.effective_basis,
                        v.category, v.title, v.body, v.recorded_at
                 FROM memories m
                 JOIN memory_versions v ON v.id = m.effective_version_id
                 WHERE m.scope = 'project'
                   AND m.project_id = ?1
                   AND m.archived_at IS NULL
                   AND m.superseded_by IS NULL
                   AND m.effective_version_id IS NOT NULL",
            )
            .map_err(map_sqlite_err)?;
        for pid in &group {
            let mut rows = stmt.query([pid]).map_err(map_sqlite_err)?;
            while let Some(r) = rows.next().map_err(map_sqlite_err)? {
                let basis_s: Option<String> = r.get(3).map_err(map_sqlite_err)?;
                let category_s: String = r.get(4).map_err(map_sqlite_err)?;
                raw_rows.push(RawExistingMem {
                    memory_id: r.get(0).map_err(map_sqlite_err)?,
                    project_id: r.get(1).map_err(map_sqlite_err)?,
                    effective_version_id: r.get(2).map_err(map_sqlite_err)?,
                    effective_basis: basis_s
                        .as_deref()
                        .map(|s| parse_stored::<EffectiveBasis>(s, "memories.effective_basis"))
                        .transpose()?,
                    category: parse_stored(&category_s, "memory_versions.category")?,
                    title: r.get(5).map_err(map_sqlite_err)?,
                    body: r.get(6).map_err(map_sqlite_err)?,
                    recorded_at: r.get(7).map_err(map_sqlite_err)?,
                });
            }
        }
    }

    // Newest first, deterministic tie-breaker by memory_id (§10.3).
    raw_rows.sort_by(|a, b| {
        b.recorded_at
            .cmp(&a.recorded_at)
            .then_with(|| a.memory_id.cmp(&b.memory_id))
    });

    let mut out = Vec::new();
    for item in raw_rows {
        if out.len() >= REFLECT_MAX_EXISTING_MEMORIES {
            break;
        }
        if !is_memory_egress_allowed_in_set(
            conn,
            allowed_projects,
            &item.memory_id,
            redactor_override,
        ) {
            continue;
        }
        let body_preview = truncate_chars_trimmed(&item.body, REFLECT_EXISTING_MEMORY_BODY_CHARS)
            .unwrap_or_default();
        if !text_is_secret_free(&body_preview, redactor_override) {
            continue;
        }
        let can_supersede = item.project_id == session_project_id
            && item
                .effective_basis
                .is_some_and(EffectiveBasis::is_human_verified);
        let short_id = format!("M{}", out.len() + 1);
        out.push(ReflectExistingMemory {
            short_id,
            memory_id: MemoryId::from_raw(item.memory_id),
            effective_version_id: VersionId::from_raw(item.effective_version_id),
            can_supersede,
            category: item.category,
            title: item.title,
            body_preview,
        });
    }
    Ok(out)
}

/// Find the largest prefix `k` in `0..=existing_memories.len()` such that EVERY bucket in
/// `buckets` renders within [`REFLECT_MAX_REQUEST_CHARS`].
fn max_fitting_memories_prefix(
    buckets: &[Vec<ReflectTurn>],
    existing_memories: &[ReflectExistingMemory],
) -> usize {
    let fits = |k: usize| {
        let mems = &existing_memories[..k];
        buckets
            .iter()
            .all(|b| rendered_reflect_prompt_chars(b, mems) <= REFLECT_MAX_REQUEST_CHARS)
    };
    if fits(existing_memories.len()) {
        return existing_memories.len();
    }
    let mut lo = 0usize;
    let mut hi = existing_memories.len();
    while lo < hi {
        let mid = lo + (hi - lo).div_ceil(2);
        if fits(mid) {
            lo = mid;
        } else {
            hi = mid - 1;
        }
    }
    lo
}

fn pack_turns_into_buckets(
    new_turns: &[ReflectTurn],
    per_chunk_limit: usize,
) -> Vec<Vec<ReflectTurn>> {
    let mut buckets: Vec<Vec<ReflectTurn>> = Vec::new();
    for turn in new_turns {
        if let Some(last) = buckets.last_mut() {
            last.push(turn.clone());
            if rendered_reflect_prompt_chars(last, &[]) > per_chunk_limit && last.len() > 1 {
                let overflow = last.pop().expect("non-empty");
                buckets.push(vec![overflow]);
            }
        } else {
            buckets.push(vec![turn.clone()]);
        }
    }
    buckets
}

/// Split `new_turns` into the minimum number of chunks within [`REFLECT_MAX_REQUEST_CHARS`],
/// balancing load across chunks when `>= 2` chunks are needed so attached `existing_memories`
/// retain maximum headroom without creating extra chunks.
fn split_segment_turns_balanced(new_turns: &[ReflectTurn]) -> Vec<Vec<ReflectTurn>> {
    let min_buckets = pack_turns_into_buckets(new_turns, REFLECT_MAX_REQUEST_CHARS);
    if min_buckets.len() <= 1 {
        return min_buckets;
    }
    let target_count = min_buckets.len();
    let max_single = new_turns
        .iter()
        .map(|t| rendered_reflect_prompt_chars(std::slice::from_ref(t), &[]))
        .max()
        .unwrap_or(0);
    let mut lo = max_single;
    let mut hi = REFLECT_MAX_REQUEST_CHARS;
    let mut best = min_buckets;
    while lo < hi {
        let mid = lo + (hi - lo) / 2;
        let candidate = pack_turns_into_buckets(new_turns, mid);
        if candidate.len() <= target_count {
            best = candidate;
            hi = mid;
        } else {
            lo = mid + 1;
        }
    }
    best
}

/// Pack turns into chunks bounded strictly by the exact rendered prompt length
/// (`<= REFLECT_MAX_REQUEST_CHARS`, §10.8):
/// - First trim oldest attached `existing_memories` (keeping the newest prefix) before splitting
///   user turns.
/// - Preserve chronological order and keep backfill-prefix runs (`new` before covered middle)
///   separate from tail runs (`new` after covered middle), never attaching trailing covered turns
///   after a backfill run.
fn chunk_reflect_turns_within_budget(
    turns: Vec<ReflectTurn>,
    existing_memories: &mut Vec<ReflectExistingMemory>,
) -> Vec<ReflectMaterialChunk> {
    // Decompose into chronological segments: each segment is `(preceding_covered, new_turns)`.
    let mut segments: Vec<(Vec<ReflectTurn>, Vec<ReflectTurn>)> = Vec::new();
    let mut pending_prior: Vec<ReflectTurn> = Vec::new();
    let mut cur_new: Vec<ReflectTurn> = Vec::new();
    let mut cur_prior: Vec<ReflectTurn> = Vec::new();

    for turn in turns {
        if turn.is_new {
            if cur_new.is_empty() {
                cur_prior = std::mem::take(&mut pending_prior);
            }
            cur_new.push(turn);
        } else {
            if !cur_new.is_empty() {
                segments.push((std::mem::take(&mut cur_prior), std::mem::take(&mut cur_new)));
            }
            pending_prior.push(turn);
        }
    }
    if !cur_new.is_empty() {
        segments.push((cur_prior, cur_new));
    }
    if segments.is_empty() {
        return Vec::new();
    }

    // Split each segment's `new_turns` into minimal chunks (balanced across chunks if >= 2).
    let mut segment_buckets: Vec<(Vec<ReflectTurn>, Vec<Vec<ReflectTurn>>)> = Vec::new();
    let mut flat_buckets: Vec<Vec<ReflectTurn>> = Vec::new();
    for (prior, new_turns) in segments {
        let buckets = split_segment_turns_balanced(&new_turns);
        flat_buckets.extend(buckets.iter().cloned());
        segment_buckets.push((prior, buckets));
    }

    // Keep the largest newest prefix of `existing_memories` that fits every chunk within 40,000 chars.
    let kept_memories = max_fitting_memories_prefix(&flat_buckets, existing_memories);
    existing_memories.truncate(kept_memories);

    // Greedily prepend trailing preceding covered turns to the first chunk of each segment while
    // staying strictly within `REFLECT_MAX_REQUEST_CHARS`.
    let mut chunks = Vec::new();
    for (prior, mut buckets) in segment_buckets {
        if let Some(first_bucket) = buckets.first_mut()
            && !prior.is_empty()
        {
            let mut selected_prior: Vec<ReflectTurn> = Vec::new();
            for turn in prior.into_iter().rev() {
                let mut candidate =
                    Vec::with_capacity(selected_prior.len() + 1 + first_bucket.len());
                candidate.push(turn.clone());
                for p in selected_prior.iter().rev() {
                    candidate.push(p.clone());
                }
                candidate.extend(first_bucket.iter().cloned());
                if rendered_reflect_prompt_chars(&candidate, existing_memories)
                    <= REFLECT_MAX_REQUEST_CHARS
                {
                    selected_prior.push(turn);
                } else {
                    break;
                }
            }
            if !selected_prior.is_empty() {
                selected_prior.reverse();
                selected_prior.append(first_bucket);
                *first_bucket = selected_prior;
            }
        }

        for bucket in buckets {
            if !bucket.iter().any(|t| t.is_new) {
                continue;
            }
            let total_chars = rendered_reflect_prompt_chars(&bucket, existing_memories);
            chunks.push(ReflectMaterialChunk {
                turns: bucket,
                total_chars,
            });
        }
    }

    chunks
}

/// Atomically re-verify consent/session/project/events/quotes and write valid background
/// reflection proposals inside a single `IMMEDIATE` transaction (`docs/REFLECT_PLAN.md` §10.2).
#[allow(clippy::too_many_lines)]
pub(crate) fn write_reflect_proposals_in_tx(
    tx: &Transaction<'_>,
    redactor_override: Option<RedactorConfig>,
    req: &WriteReflectProposalsRequest,
    now_ms: i64,
) -> Result<WriteReflectProposalsOutcome, StoreError> {
    let policy = read_access_policy_in_conn(tx)?;
    if policy.agent_mode == AgentAccessMode::HumanOnly {
        return Ok(WriteReflectProposalsOutcome::Aborted(
            ReflectAbortReason::HumanOnly,
        ));
    }
    let consent_state = read_reflect_consent_in_conn(tx)?;
    let Some(active) = consent_state.active else {
        return Ok(WriteReflectProposalsOutcome::Aborted(
            ReflectAbortReason::NoConsent,
        ));
    };
    if active.revision != req.expected_consent_revision {
        return Ok(WriteReflectProposalsOutcome::Aborted(
            ReflectAbortReason::ConsentChanged,
        ));
    }

    let Some(session) = load_session_meta(tx, req.session_id.as_str())? else {
        return Ok(WriteReflectProposalsOutcome::Aborted(
            ReflectAbortReason::SessionNotFound,
        ));
    };
    let hmac_key = load_tombstone_hmac_key(tx)?;
    let sources = consent_source_map(&active);
    let allowed_projects = allowed_projects_set(&active);
    let (_, project_id) = match check_session_reflect_eligibility(
        tx,
        &hmac_key,
        &sources,
        &allowed_projects,
        &session,
        Some(&req.engine_id),
        req.reflect_run_dir.as_deref(),
        None,
    )? {
        Ok(ok) => ok,
        Err(reason) => return Ok(WriteReflectProposalsOutcome::Aborted(reason)),
    };

    // Final whole-material verification inside the `IMMEDIATE` write transaction (§10.8):
    // re-run the exact same `load_reflect_material_in_conn` assembly path under the write lock so
    // any concurrent event reparse, new message, deletion, or memory change between the initial
    // material load and this commit atomically aborts with zero written proposals or progress rows.
    if let Some(expected_material) = req.expected_material.as_ref() {
        match load_reflect_material_in_conn(
            tx,
            redactor_override,
            &ReflectMaterialRequest {
                session_id: req.session_id.clone(),
                expected_consent_revision: Some(req.expected_consent_revision),
                now_ms,
                reflect_run_dir: req.reflect_run_dir.clone(),
            },
        )? {
            ReflectMaterialOutcome::Ready(fresh) => {
                if fresh != *expected_material {
                    return Ok(WriteReflectProposalsOutcome::Aborted(
                        ReflectAbortReason::MaterialChanged,
                    ));
                }
            }
            ReflectMaterialOutcome::Aborted(reason) => {
                return Ok(WriteReflectProposalsOutcome::Aborted(reason));
            }
        }
    }

    let canonical_project = resolve_merged_project(tx, &project_id)?;
    let project_group = collect_project_merge_group(tx, &canonical_project)?;

    let mut written = Vec::new();
    let mut dropped = Vec::new();
    let mut last_commit_seq = None;
    let mut accepted_spans_by_msg: HashMap<(String, String), Vec<QuotedSpan>> = HashMap::new();
    let mut accepted_title_body: HashSet<(String, String)> = HashSet::new();

    for (index, prop) in req.proposals.iter().enumerate() {
        if written.len() >= REFLECT_MAX_PROPOSALS_PER_SESSION {
            dropped.push(ReflectDroppedProposal {
                index,
                reason: ReflectDropReason::OverLimit,
            });
            continue;
        }

        if prop.quote.trim().is_empty() {
            dropped.push(ReflectDroppedProposal {
                index,
                reason: ReflectDropReason::InvalidQuote,
            });
            continue;
        }

        let Some(ev) = load_event_in_session(tx, &session.session_id, prop.event_id.as_str())?
        else {
            dropped.push(ReflectDroppedProposal {
                index,
                reason: ReflectDropReason::EventNotInSession,
            });
            continue;
        };
        if !is_event_eligible_for_consent(&ev, &active)
            || !is_event_allowed_in_set(tx, &allowed_projects, &ev.id)
        {
            dropped.push(ReflectDroppedProposal {
                index,
                reason: ReflectDropReason::EventNotAllowed,
            });
            continue;
        }
        if !ev.is_valid_human_user() {
            dropped.push(ReflectDroppedProposal {
                index,
                reason: ReflectDropReason::NotHumanEvent,
            });
            continue;
        }
        let Some(anchor_at) = ev.occurred_at else {
            dropped.push(ReflectDroppedProposal {
                index,
                reason: ReflectDropReason::EventMissingTimestamp,
            });
            continue;
        };

        let rem_req = RememberRequest {
            actor: WriteActor::Agent,
            scope: Scope::Project,
            project_id: Some(ProjectId::from_raw(project_id.clone())),
            origin_project_id: Some(ProjectId::from_raw(project_id.clone())),
            lifecycle: Lifecycle::Durable,
            topic_key: None,
            memory_id: None,
            expected_version: None,
            supersedes_memory_id: prop.supersedes_memory_id.clone(),
            supersede_decision: None,
            category: prop.category,
            stance: prop.stance,
            title: prop.title.clone(),
            body: prop.body.clone(),
            reason: prop.reason.clone(),
            quote: Some(prop.quote.clone()),
            unverified_quote: None,
            refs: Vec::new(),
            provider: Some(session.provider.as_str().to_owned()),
            native_session_id: Some(session.native_session_id.clone()),
            git_branch: None,
            confidence: 1.0,
            valid_from: None,
            valid_to: None,
            expires_at: None,
            idempotency_key: None,
            allow_global_policy_override: false,
        };
        let Ok(redacted) = validate_and_redact_remember(redactor_override, &rem_req, now_ms)?
        else {
            dropped.push(ReflectDroppedProposal {
                index,
                reason: ReflectDropReason::ValidationFailed,
            });
            continue;
        };
        let Some(redacted_quote) = redacted.quote.as_deref() else {
            dropped.push(ReflectDroppedProposal {
                index,
                reason: ReflectDropReason::InvalidQuote,
            });
            continue;
        };

        // Locate quote verbatim in the full DB raw event text (never truncated), excluding all
        // quoted, pasted, T3, and fallback-T3 spans (§10.2, §10.3).
        let mut excluded = ev.quoted_spans.clone();
        excluded.extend(ev.t3_quoted_spans.iter().copied());
        for range in t3_added_ranges(&ev.text, &ev.quoted_spans, &ev.t3_quoted_spans) {
            excluded.push(QuotedSpan::new(range.start, range.end));
        }
        let excluded = merge_quoted_spans(&excluded);

        let non_excluded: Vec<QuotedSpan> = locate_quote(&ev.text, redacted_quote)
            .into_iter()
            .filter(|span| !excluded.iter().any(|ex| ex.overlaps(*span)))
            .collect();
        if non_excluded.is_empty() {
            dropped.push(ReflectDroppedProposal {
                index,
                reason: ReflectDropReason::QuoteNotFoundOrPasted,
            });
            continue;
        }

        // Check overlap against all prior background-reflected evidence spans on this message
        // (including dismissed proposals, §3 & §10.2) and earlier accepted proposals in this batch.
        let msg_key = (ev.provider.clone(), ev.dedupe_key.clone());
        let mut existing_spans =
            load_existing_reflect_spans_for_message(tx, &ev.provider, &ev.dedupe_key)?;
        if let Some(batch_spans) = accepted_spans_by_msg.get(&msg_key) {
            existing_spans.extend(batch_spans.iter().copied());
        }
        let Some(chosen_span) = non_excluded
            .into_iter()
            .find(|span| !existing_spans.iter().any(|prev| prev.overlaps(*span)))
        else {
            dropped.push(ReflectDroppedProposal {
                index,
                reason: ReflectDropReason::QuoteOverlapsExisting,
            });
            continue;
        };

        // Verify the message holistically through `evidence::examine_message` using `anchor_at`.
        let origin = QuoteOrigin {
            scope: Scope::Project,
            project_id: Some(&project_id),
            origin_project_id: Some(&project_id),
            provider: Some(session.provider.as_str()),
            native_session_id: Some(&session.native_session_id),
            recorded_at: anchor_at,
        };
        let Ok(testimony) = examine_message(
            tx,
            &origin,
            (&ev.provider, &ev.dedupe_key),
            Some(redacted_quote),
        )?
        else {
            dropped.push(ReflectDroppedProposal {
                index,
                reason: ReflectDropReason::QuoteNotFoundOrPasted,
            });
            continue;
        };
        let has_matching_reading = testimony
            .readings
            .iter()
            .any(|r| r.events.iter().any(|(id, _)| id == &ev.id));
        if !has_matching_reading {
            dropped.push(ReflectDroppedProposal {
                index,
                reason: ReflectDropReason::QuoteNotFoundOrPasted,
            });
            continue;
        }

        // Duplicate trimmed (title, body) against existing active project memories or this batch (§3).
        let tb_key = (
            redacted.title.trim().to_owned(),
            redacted.body.trim().to_owned(),
        );
        if accepted_title_body.contains(&tb_key)
            || has_active_memory_with_title_body(tx, &project_group, &tb_key.0, &tb_key.1)?
        {
            dropped.push(ReflectDroppedProposal {
                index,
                reason: ReflectDropReason::DuplicateContent,
            });
            continue;
        }

        // Supersede target must be an active same-project memory with a human-verified effective
        // version matching `expected_target_effective_version` (§3, §10.2) — never immediate supersede.
        if let Some(target_id) = prop.supersedes_memory_id.as_ref()
            && !is_valid_reflect_supersede_target(
                tx,
                target_id.as_str(),
                &project_id,
                prop.expected_target_effective_version.as_ref(),
            )?
        {
            dropped.push(ReflectDroppedProposal {
                index,
                reason: ReflectDropReason::InvalidSupersedeTarget,
            });
            continue;
        }

        match remember_in_tx(tx, &rem_req, &redacted, now_ms)? {
            RememberOutcome::Written {
                state,
                commit_seq,
                supersede_applied,
                ..
            } => {
                debug_assert!(!supersede_applied);
                tx.execute(
                    "INSERT INTO reflect_outputs(version_id, anchor_at, engine_id, created_at)
                     VALUES (?1, ?2, ?3, ?4)",
                    params![state.version_id.as_str(), anchor_at, req.engine_id, now_ms],
                )
                .map_err(map_sqlite_err)?;

                let mem =
                    load_memory(tx, state.memory_id.as_str())?.ok_or(StoreError::CorruptData {
                        context: "reflect.written_memory",
                    })?;
                let ver = load_version(tx, state.version_id.as_str())?.ok_or(
                    StoreError::CorruptData {
                        context: "reflect.written_version",
                    },
                )?;
                bind_reflect_evidence_in_tx(
                    tx,
                    &mem,
                    &ver,
                    &testimony,
                    &ev.id,
                    chosen_span,
                    now_ms,
                )?;

                accepted_spans_by_msg
                    .entry(msg_key)
                    .or_default()
                    .push(chosen_span);
                accepted_title_body.insert(tb_key);
                last_commit_seq = Some(commit_seq);
                written.push(ReflectWrittenProposal {
                    index,
                    memory_id: state.memory_id,
                    version_id: state.version_id,
                });
            }
            RememberOutcome::RejectedPurged => {
                dropped.push(ReflectDroppedProposal {
                    index,
                    reason: ReflectDropReason::Tombstoned,
                });
            }
            RememberOutcome::Duplicate(_) | RememberOutcome::IdempotentReplay(_) => {
                dropped.push(ReflectDroppedProposal {
                    index,
                    reason: ReflectDropReason::DuplicateContent,
                });
            }
            RememberOutcome::ValidationFailed(_) => {
                dropped.push(ReflectDroppedProposal {
                    index,
                    reason: ReflectDropReason::ValidationFailed,
                });
            }
            _ => {
                dropped.push(ReflectDroppedProposal {
                    index,
                    reason: ReflectDropReason::WriteRejected,
                });
            }
        }
    }

    // Record every consent-eligible human user message examined in this round in the same
    // transaction as proposal writes (`reflect_messages`, §10.1, §10.8).
    {
        let mut stmt = tx
            .prepare_cached(
                "INSERT OR IGNORE INTO reflect_messages(session_id, provider, dedupe_key)
                 VALUES (?1, ?2, ?3)",
            )
            .map_err(map_sqlite_err)?;
        for msg in &req.seen_messages {
            if msg.dedupe_key.is_empty() {
                continue;
            }
            stmt.execute(params![
                session.session_id,
                msg.provider.as_str(),
                msg.dedupe_key
            ])
            .map_err(map_sqlite_err)?;
        }
    }

    tx.execute(
        "INSERT INTO reflect_sessions(
             session_id, state, consecutive_failures, last_error, last_reflected_at, updated_at
         )
         VALUES (?1, 'done', 0, NULL, ?2, ?2)
         ON CONFLICT(session_id) DO UPDATE SET
             state = 'done',
             consecutive_failures = 0,
             last_error = NULL,
             last_reflected_at = excluded.last_reflected_at,
             updated_at = excluded.updated_at",
        params![session.session_id, now_ms],
    )
    .map_err(map_sqlite_err)?;

    Ok(WriteReflectProposalsOutcome::Committed(
        WriteReflectProposalsReport {
            written,
            dropped,
            commit_seq: last_commit_seq,
        },
    ))
}

fn load_event_in_session(
    conn: &Connection,
    session_id: &str,
    event_id: &str,
) -> Result<Option<RawSessionEvent>, StoreError> {
    let row = conn
        .prepare_cached(
            "SELECT e.id, e.provider, e.dedupe_key, e.role, e.author_kind, e.author_basis,
                    e.text, e.quoted_spans, e.t3_quoted_spans, e.occurred_at, e.recorded_at
             FROM session_events se
             JOIN events e ON e.id = se.event_id
             WHERE se.session_id = ?1 AND se.event_id = ?2",
        )
        .map_err(map_sqlite_err)?
        .query_row(params![session_id, event_id], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, String>(3)?,
                r.get::<_, String>(4)?,
                r.get::<_, String>(5)?,
                r.get::<_, String>(6)?,
                r.get::<_, String>(7)?,
                r.get::<_, String>(8)?,
                r.get::<_, Option<i64>>(9)?,
                r.get::<_, i64>(10)?,
            ))
        })
        .optional()
        .map_err(map_sqlite_err)?;

    let Some((
        id,
        provider,
        dedupe_key,
        role_s,
        author_kind_s,
        author_basis,
        text,
        quoted_raw,
        t3_raw,
        occurred_at,
        recorded_at,
    )) = row
    else {
        return Ok(None);
    };
    Ok(Some(RawSessionEvent {
        id,
        provider,
        dedupe_key,
        role: parse_stored(&role_s, "events.role")?,
        author_kind: parse_stored(&author_kind_s, "events.author_kind")?,
        author_basis,
        text,
        quoted_spans: parse_optional_spans(&quoted_raw, "events.quoted_spans")?,
        t3_quoted_spans: parse_optional_spans(&t3_raw, "events.t3_quoted_spans")?,
        occurred_at,
        recorded_at,
        already_reflected: false,
    }))
}

fn load_existing_reflect_spans_for_message(
    conn: &Connection,
    provider: &str,
    dedupe_key: &str,
) -> Result<Vec<QuotedSpan>, StoreError> {
    let mut stmt = conn
        .prepare_cached(
            "SELECT me.span_start, me.span_end
             FROM reflect_outputs ro
             JOIN memory_evidence me ON me.version_id = ro.version_id
             JOIN events e ON e.id = me.event_id
             WHERE e.provider = ?1
               AND e.dedupe_key = ?2
               AND me.span_start IS NOT NULL
               AND me.span_end IS NOT NULL",
        )
        .map_err(map_sqlite_err)?;
    let mut rows = stmt
        .query(params![provider, dedupe_key])
        .map_err(map_sqlite_err)?;
    let mut out = Vec::new();
    while let Some(r) = rows.next().map_err(map_sqlite_err)? {
        let s: i64 = r.get(0).map_err(map_sqlite_err)?;
        let e: i64 = r.get(1).map_err(map_sqlite_err)?;
        if let (Ok(start), Ok(end)) = (usize::try_from(s), usize::try_from(e))
            && start < end
        {
            out.push(QuotedSpan::new(start, end));
        }
    }
    Ok(out)
}

fn has_active_memory_with_title_body(
    conn: &Connection,
    project_group: &BTreeSet<String>,
    trimmed_title: &str,
    trimmed_body: &str,
) -> Result<bool, StoreError> {
    let mut stmt = conn
        .prepare_cached(
            "SELECT v.title, v.body
             FROM memories m
             JOIN memory_versions v
               ON v.id = m.effective_version_id
               OR (v.id = m.head_version_id AND m.head_state <> 'dismissed')
             WHERE m.scope = 'project'
               AND m.project_id = ?1
               AND m.archived_at IS NULL
               AND m.superseded_by IS NULL",
        )
        .map_err(map_sqlite_err)?;
    for pid in project_group {
        let mut rows = stmt.query([pid]).map_err(map_sqlite_err)?;
        while let Some(r) = rows.next().map_err(map_sqlite_err)? {
            let t: String = r.get(0).map_err(map_sqlite_err)?;
            let b: String = r.get(1).map_err(map_sqlite_err)?;
            if t.trim() == trimmed_title && b.trim() == trimmed_body {
                return Ok(true);
            }
        }
    }
    Ok(false)
}

fn is_valid_reflect_supersede_target(
    conn: &Connection,
    target_id: &str,
    session_project_id: &str,
    expected_effective_version: Option<&VersionId>,
) -> Result<bool, StoreError> {
    struct TargetRow {
        scope_s: String,
        pid: Option<String>,
        archived_at: Option<i64>,
        superseded_by: Option<String>,
        eff_vid: Option<String>,
        eff_basis_s: Option<String>,
    }

    let row = conn
        .prepare_cached(
            "SELECT scope, project_id, archived_at, superseded_by,
                    effective_version_id, effective_basis
             FROM memories
             WHERE id = ?1",
        )
        .map_err(map_sqlite_err)?
        .query_row([target_id], |r| {
            Ok(TargetRow {
                scope_s: r.get(0)?,
                pid: r.get(1)?,
                archived_at: r.get(2)?,
                superseded_by: r.get(3)?,
                eff_vid: r.get(4)?,
                eff_basis_s: r.get(5)?,
            })
        })
        .optional()
        .map_err(map_sqlite_err)?;

    let Some(TargetRow {
        scope_s,
        pid,
        archived_at,
        superseded_by,
        eff_vid,
        eff_basis_s,
    }) = row
    else {
        return Ok(false);
    };
    let scope: Scope = parse_stored(&scope_s, "memories.scope")?;
    if scope != Scope::Project || pid.as_deref() != Some(session_project_id) {
        return Ok(false);
    }
    if archived_at.is_some() || superseded_by.is_some() {
        return Ok(false);
    }
    let Some(eff_vid) = eff_vid else {
        return Ok(false);
    };
    let eff_basis = eff_basis_s
        .as_deref()
        .map(|s| parse_stored::<EffectiveBasis>(s, "memories.effective_basis"))
        .transpose()?;
    if !eff_basis.is_some_and(EffectiveBasis::is_human_verified) {
        return Ok(false);
    }
    if let Some(expected) = expected_effective_version
        && eff_vid != expected.as_str()
    {
        return Ok(false);
    }
    Ok(true)
}

/// Read one session's persisted `reflect_sessions` record, if any (§10.1, §10.8).
pub(crate) fn load_reflect_session_in_conn(
    conn: &Connection,
    session_id: &str,
) -> Result<Option<ReflectSessionRecord>, StoreError> {
    struct RawSessionRecord {
        session_id: String,
        state_s: String,
        failures_raw: i64,
        last_error: Option<String>,
        last_reflected_at: Option<i64>,
        updated_at: i64,
    }

    let row = conn
        .prepare_cached(
            "SELECT session_id, state, consecutive_failures, last_error, last_reflected_at, updated_at
             FROM reflect_sessions
             WHERE session_id = ?1",
        )
        .map_err(map_sqlite_err)?
        .query_row([session_id], |r| {
            Ok(RawSessionRecord {
                session_id: r.get(0)?,
                state_s: r.get(1)?,
                failures_raw: r.get(2)?,
                last_error: r.get(3)?,
                last_reflected_at: r.get(4)?,
                updated_at: r.get(5)?,
            })
        })
        .optional()
        .map_err(map_sqlite_err)?;

    let Some(RawSessionRecord {
        session_id,
        state_s,
        failures_raw,
        last_error,
        last_reflected_at,
        updated_at,
    }) = row
    else {
        return Ok(None);
    };
    let state: ReflectSessionState = parse_stored(&state_s, "reflect_sessions.state")?;
    let consecutive_failures =
        u32::try_from(failures_raw).map_err(|_| StoreError::CorruptData {
            context: "reflect_sessions.consecutive_failures",
        })?;
    Ok(Some(ReflectSessionRecord {
        session_id: SessionId::from_raw(session_id),
        state,
        consecutive_failures,
        last_error,
        last_reflected_at,
        updated_at,
    }))
}

fn sanitize_reflect_error_code(error_code: &str) -> &str {
    let valid = (1..=64).contains(&error_code.len())
        && error_code
            .bytes()
            .all(|b| matches!(b, b'a'..=b'z' | b'0'..=b'9' | b'_'));
    if valid { error_code } else { "unknown_error" }
}

/// Record one per-session reflection failure (`bad_output` / `exit_failed`) without ever
/// overwriting `state = 'blocked'` (§10.1, §10.5).
pub(crate) fn record_reflect_session_failure_in_tx(
    tx: &Transaction<'_>,
    session_id: &SessionId,
    error_code: &str,
    now_ms: i64,
) -> Result<Option<ReflectSessionRecord>, StoreError> {
    let exists: Option<i64> = tx
        .prepare_cached("SELECT 1 FROM sessions WHERE id = ?1")
        .map_err(map_sqlite_err)?
        .query_row([session_id.as_str()], |r| r.get(0))
        .optional()
        .map_err(map_sqlite_err)?;
    if exists.is_none() {
        return Ok(None);
    }

    if let Some(existing) = load_reflect_session_in_conn(tx, session_id.as_str())?
        && existing.state == ReflectSessionState::Blocked
    {
        return Ok(Some(existing));
    }

    let code = sanitize_reflect_error_code(error_code);
    tx.execute(
        "INSERT INTO reflect_sessions(
             session_id, state, consecutive_failures, last_error, last_reflected_at, updated_at
         )
         VALUES (?1, 'failed', 1, ?2, NULL, ?3)
         ON CONFLICT(session_id) DO UPDATE SET
             state = 'failed',
             consecutive_failures = reflect_sessions.consecutive_failures + 1,
             last_error = excluded.last_error,
             updated_at = excluded.updated_at",
        params![session_id.as_str(), code, now_ms],
    )
    .map_err(map_sqlite_err)?;

    load_reflect_session_in_conn(tx, session_id.as_str())
}

/// Mark surviving sessions permanently `blocked` inside a hard-delete transaction (§10.2).
pub(crate) fn mark_reflect_sessions_blocked_in_tx(
    tx: &Transaction<'_>,
    session_ids: &BTreeSet<String>,
    now_ms: i64,
) -> Result<(), StoreError> {
    if session_ids.is_empty() {
        return Ok(());
    }
    let mut stmt = tx
        .prepare_cached(
            "INSERT INTO reflect_sessions(
                 session_id, state, consecutive_failures, last_error, last_reflected_at, updated_at
             )
             VALUES (?1, 'blocked', 0, NULL, NULL, ?2)
             ON CONFLICT(session_id) DO UPDATE SET
                 state = 'blocked',
                 updated_at = excluded.updated_at",
        )
        .map_err(map_sqlite_err)?;
    for sid in session_ids {
        stmt.execute(params![sid, now_ms]).map_err(map_sqlite_err)?;
    }
    Ok(())
}

/// Pure-count reflection status snapshot (zero titles/bodies, §4 & §10.5).
pub(crate) fn reflect_status_counts_in_conn(
    conn: &Connection,
    redactor_override: Option<RedactorConfig>,
    req: &ReflectStatusCountsRequest,
) -> Result<ReflectStatusCounts, StoreError> {
    let candidates = list_reflect_candidates_in_conn(
        conn,
        redactor_override,
        &ReflectCandidatesRequest {
            now_ms: req.now_ms,
            quiet_ms: req.quiet_ms,
            max_session_failures: req.max_session_failures,
            reflect_run_dir: req.reflect_run_dir.clone(),
            limit: None,
        },
    )?;

    let waiting_new_sessions = candidates
        .candidates
        .iter()
        .filter(|c| !c.is_backlog)
        .count();
    let waiting_backlog_sessions = candidates
        .candidates
        .iter()
        .filter(|c| c.is_backlog)
        .count();
    let waiting_sessions = waiting_new_sessions.saturating_add(waiting_backlog_sessions);

    let reflected_today = count_u64(
        conn,
        "SELECT COUNT(*) FROM reflect_sessions
         WHERE last_reflected_at IS NOT NULL AND last_reflected_at >= ?1",
        params![req.day_start_ms],
    )?;
    let blocked_sessions = count_u64(
        conn,
        "SELECT COUNT(*) FROM reflect_sessions WHERE state = 'blocked'",
        [],
    )?;
    let failed_sessions = count_u64(
        conn,
        "SELECT COUNT(*) FROM reflect_sessions WHERE state = 'failed'",
        [],
    )?;
    let total_proposals = count_u64(conn, "SELECT COUNT(*) FROM reflect_outputs", [])?;
    let pending_proposals = count_u64(
        conn,
        "SELECT COUNT(*)
         FROM reflect_outputs ro
         JOIN memory_versions mv ON mv.id = ro.version_id
         JOIN memories m ON m.id = mv.memory_id
         WHERE m.head_version_id = ro.version_id
           AND m.head_state = 'proposed'
           AND m.archived_at IS NULL
           AND m.superseded_by IS NULL",
        [],
    )?;

    let mut approved_proposals = 0usize;
    let mut dismissed_proposals = 0usize;
    {
        let mut stmt = conn
            .prepare_cached(
                "SELECT (
                     SELECT mr.action
                     FROM memory_reviews mr
                     WHERE mr.version_id = ro.version_id
                       AND mr.actor = 'human'
                       AND mr.action IN ('approve', 'dismiss')
                     ORDER BY mr.seq DESC
                     LIMIT 1
                 )
                 FROM reflect_outputs ro",
            )
            .map_err(map_sqlite_err)?;
        let mut rows = stmt.query([]).map_err(map_sqlite_err)?;
        while let Some(r) = rows.next().map_err(map_sqlite_err)? {
            match r
                .get::<_, Option<String>>(0)
                .map_err(map_sqlite_err)?
                .as_deref()
            {
                Some("approve") => approved_proposals = approved_proposals.saturating_add(1),
                Some("dismiss") => dismissed_proposals = dismissed_proposals.saturating_add(1),
                _ => {}
            }
        }
    }

    Ok(ReflectStatusCounts {
        reflected_today,
        waiting_sessions,
        waiting_new_sessions,
        waiting_backlog_sessions,
        pending_proposals,
        approved_proposals,
        dismissed_proposals,
        total_proposals,
        blocked_sessions,
        failed_sessions,
    })
}

fn count_u64<P: rusqlite::Params>(
    conn: &Connection,
    sql: &str,
    params: P,
) -> Result<usize, StoreError> {
    let raw: i64 = conn
        .prepare_cached(sql)
        .map_err(map_sqlite_err)?
        .query_row(params, |r| r.get(0))
        .map_err(map_sqlite_err)?;
    Ok(usize::try_from(raw).unwrap_or(0))
}

/// Fast read-only preflight check run right before sending each reflection chunk (§10.5).
pub(crate) fn verify_reflect_preflight_in_conn(
    conn: &Connection,
    session_id: &SessionId,
    expected_consent_revision: i64,
    expected_engine_id: &str,
    reflect_run_dir: Option<&str>,
) -> Result<Result<(), ReflectAbortReason>, StoreError> {
    let policy = read_access_policy_in_conn(conn)?;
    if policy.agent_mode == AgentAccessMode::HumanOnly {
        return Ok(Err(ReflectAbortReason::HumanOnly));
    }
    let consent_state = read_reflect_consent_in_conn(conn)?;
    let Some(active) = consent_state.active else {
        return Ok(Err(ReflectAbortReason::NoConsent));
    };
    if active.revision != expected_consent_revision {
        return Ok(Err(ReflectAbortReason::ConsentChanged));
    }
    let Some(session) = load_session_meta(conn, session_id.as_str())? else {
        return Ok(Err(ReflectAbortReason::SessionNotFound));
    };
    let hmac_key = load_tombstone_hmac_key(conn)?;
    let sources = consent_source_map(&active);
    let allowed_projects = allowed_projects_set(&active);
    match check_session_reflect_eligibility(
        conn,
        &hmac_key,
        &sources,
        &allowed_projects,
        &session,
        Some(expected_engine_id),
        reflect_run_dir,
        None,
    )? {
        Ok(_) => Ok(Ok(())),
        Err(reason) => Ok(Err(reason)),
    }
}

/// Find the earliest timestamp (`last_event_at + quiet_ms`) at which an otherwise-eligible
/// session will finish its quiet period, allowing the reflect thread to sleep without polling (§10.5).
pub(crate) fn next_quiet_reflect_session_at_in_conn(
    conn: &Connection,
    redactor_override: Option<RedactorConfig>,
    req: &ReflectCandidatesRequest,
    allowed_engine_ids: &HashMap<SourceProvider, String>,
) -> Result<Option<i64>, StoreError> {
    let policy = read_access_policy_in_conn(conn)?;
    if policy.agent_mode == AgentAccessMode::HumanOnly {
        return Ok(None);
    }
    let consent_state = read_reflect_consent_in_conn(conn)?;
    let Some(active) = consent_state.active else {
        return Ok(None);
    };
    let sources = consent_source_map(&active);
    let allowed_projects = allowed_projects_set(&active);
    let sessions = load_sessions_for_allowed_projects(conn, &allowed_projects)?;

    let hmac_key = load_tombstone_hmac_key(conn)?;
    let mut earliest: Option<i64> = None;
    for s in sessions {
        let Ok((src, _)) = check_session_reflect_eligibility(
            conn,
            &hmac_key,
            &sources,
            &allowed_projects,
            &s,
            None,
            req.reflect_run_dir.as_deref(),
            Some(req.max_session_failures),
        )?
        else {
            continue;
        };
        if allowed_engine_ids.get(&s.provider).map(String::as_str) != Some(src.engine_id.as_str()) {
            continue;
        }
        let effective_last_event_at = match s.last_event_at {
            Some(ts) => Some(ts),
            None => load_session_max_event_time(conn, &s.session_id)?,
        };
        let Some(last_event_at) = effective_last_event_at else {
            continue;
        };
        if is_quiet_enough(req.now_ms, last_event_at, req.quiet_ms) {
            continue;
        }
        if last_event_at < active.granted_at && !active.include_backlog {
            continue;
        }
        let has_sendable = count_unreflected_sendable_user_messages(
            conn,
            &allowed_projects,
            redactor_override,
            &s.session_id,
            active.include_backlog,
            active.granted_at,
            true,
        )? > 0;
        if !has_sendable {
            continue;
        }
        let ready_at = last_event_at.saturating_add(req.quiet_ms);
        earliest = Some(earliest.map_or(ready_at, |cur| cur.min(ready_at)));
    }
    Ok(earliest)
}

/// Scope counts computed for `POST /v1/human/reflect` consent preview (§10.6).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ReflectPreviewScopeStats {
    pub sessions: usize,
    pub chars: usize,
    pub additional_party_sessions_by_project: HashMap<String, usize>,
}

/// Preview how many sessions and sendable characters would be covered under a candidate consent
/// `(providers, allowed_projects, include_backlog)` (§3, §10.6).
#[allow(clippy::too_many_arguments, clippy::too_many_lines)]
pub(crate) fn preview_reflect_scope_in_conn(
    conn: &Connection,
    redactor_override: Option<RedactorConfig>,
    providers: &HashSet<SourceProvider>,
    additional_party_providers: &HashSet<SourceProvider>,
    allowed_projects: &BTreeSet<String>,
    include_backlog: bool,
    cutoff_ms: i64,
    max_session_failures: u32,
    reflect_run_dir: Option<&str>,
) -> Result<ReflectPreviewScopeStats, StoreError> {
    if providers.is_empty() || allowed_projects.is_empty() {
        return Ok(ReflectPreviewScopeStats::default());
    }

    let sessions = load_sessions_for_allowed_projects(conn, allowed_projects)?;

    let hmac_key = load_tombstone_hmac_key(conn)?;
    let mut stats = ReflectPreviewScopeStats::default();
    for s in sessions {
        if !providers.contains(&s.provider) {
            continue;
        }
        let Some(project_id) = s.project_id.as_deref() else {
            continue;
        };
        if is_session_tombstoned(conn, &hmac_key, s.provider.as_str(), &s.native_session_id)? {
            continue;
        }
        if !is_project_allowed_in_set(conn, allowed_projects, project_id) {
            continue;
        }
        if is_cwd_inside_reflect_run_dir(s.cwd.as_deref(), reflect_run_dir) {
            continue;
        }
        match s.rs_state {
            Some(ReflectSessionState::Blocked) => continue,
            Some(ReflectSessionState::Failed)
                if s.rs_consecutive_failures >= max_session_failures =>
            {
                continue;
            }
            _ => {}
        }

        let events = load_session_events_chronological(conn, &s.session_id)?;
        let effective_last_event_at = s
            .last_event_at
            .or_else(|| events.iter().map(RawSessionEvent::event_time).max());
        if let Some(last_at) = effective_last_event_at
            && last_at < cutoff_ms
            && !include_backlog
        {
            continue;
        }

        let built = build_reflect_turns(
            conn,
            allowed_projects,
            redactor_override,
            &events,
            include_backlog,
            cutoff_ms,
        );
        let session_new_users = built.turns.iter().filter(|t| t.is_new).count();
        if session_new_users == 0 {
            continue;
        }
        let session_chars: usize = built
            .turns
            .iter()
            .map(|t| {
                t.user_text.chars().count()
                    + t.assistant_preview
                        .as_deref()
                        .map_or(0, |p| p.chars().count())
            })
            .sum();
        stats.sessions += 1;
        stats.chars = stats.chars.saturating_add(session_chars);
        if additional_party_providers.contains(&s.provider) {
            *stats
                .additional_party_sessions_by_project
                .entry(project_id.to_owned())
                .or_insert(0) += 1;
        }
    }

    Ok(stats)
}
