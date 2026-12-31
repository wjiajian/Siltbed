//! Single authoritative remote embedding egress policy (`docs/MODULES_AND_ACCESS.md` §4.7).
//!
//! Backfill, query recall, and `silt embedding allow` preview statistics all route through this
//! module so there is one source of truth for what may leave the local machine. Every check is
//! fail-closed: any missing row, unreadable metadata, unresolved project, or redaction match
//! prevents egress.

use std::collections::{BTreeSet, HashMap, HashSet};

use rusqlite::{Connection, OptionalExtension, Transaction, params};
use siltbed_core::api::human::{
    EgressScopeStats, EmbeddingConsent, EmbeddingConsentState, EmbeddingProjectBlockReason,
    EmbeddingProjectItem, HumanEmbeddingConsentSetRequest, HumanEmbeddingProjectsResponse,
    MergedEmbeddingProject,
};
use siltbed_core::api::read::ProjectSummary;
use siltbed_core::api::rpc::ReadProjectSelector;
use siltbed_core::chunk::format_memory_index_text;
use siltbed_core::embedding::{EmbedKind, VerifiedEgressTexts};
use siltbed_core::ids::{EventId, MemoryId, ProjectId};
use siltbed_core::model::ProjectKind;
use siltbed_core::recall::RecallProjectFilter;
use siltbed_core::redact::RedactorConfig;

use crate::index_render::{ChunkText, IndexEntity, active_memory_version_ids, load_event_source};
use crate::projects::{ProjectIdentity, resolve_merged_project};
use crate::truth::{ReadSnapshotGuard, TruthStore, map_sqlite_err, redact_text_with};
use crate::vectors::{EntityTexts, VectorEntity, compute_entity_texts_hash};
use crate::{StoreError, parse_stored};

/// Why a remote-eligible entity was withheld from egress (§4.7).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum WithholdReason {
    Unapproved,
    Secret,
}

impl WithholdReason {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Unapproved => "unapproved",
            Self::Secret => "secret",
        }
    }
}

/// Active remote egress consent matching one exact `spec_id`, loaded from `store.db` (§4.7).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EgressGrant {
    pub spec_id: String,
    pub revision: i64,
    pub include_events: bool,
    pub allowed_projects: BTreeSet<String>,
}

/// Result of checking a single entity under an [`EgressGrant`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EgressDecision<T> {
    Allow(T),
    Withhold(WithholdReason),
    /// Entity disappeared, was archived/superseded, or has no indexable text.
    Empty,
}

/// Why an in-flight document backfill group cannot be sent under the expected grant revision.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EgressGroupAbort {
    NoConsent,
    RevisionChanged { new_revision: i64 },
}

/// One candidate text segment in a remote backfill HTTP request, tagged with all pending entities
/// that depend on it so every owner is re-verified right before the HTTP call.
#[derive(Debug, Clone)]
pub struct DocumentGroupItem {
    pub text_hash: [u8; 32],
    pub text: String,
    /// `(entity, expected_texts_hash)` pairs that need this segment.
    pub owners: Vec<(VectorEntity, [u8; 32])>,
}

/// Verified remote backfill group returned by [`authorize_document_group`].
#[derive(Debug)]
pub struct AuthorizedDocumentGroup {
    /// Verified payload to pass directly to `HttpEmbedder::embed`; `None` if all items were dropped.
    pub verified: Option<VerifiedEgressTexts>,
    /// `text_hash` values corresponding 1-to-1 with `verified.texts()`.
    pub approved_hashes: Vec<[u8; 32]>,
    /// Owners that became disallowed or secret between initial check and this HTTP request.
    pub newly_withheld: Vec<(VectorEntity, WithholdReason)>,
    /// Owners that disappeared or changed text between initial check and this HTTP request.
    pub stale_entities: Vec<VectorEntity>,
}

/// Caller project context for checking whether a recall query may be sent to a remote embedder.
#[derive(Debug, Clone)]
pub enum QueryProjectCheck {
    Human {
        filter: RecallProjectFilter,
        caller: Option<ProjectIdentity>,
    },
    Agent {
        selector: ReadProjectSelector,
        target_identity: ProjectIdentity,
        caller: Option<ProjectIdentity>,
    },
}

/// Verified remote query batch ready for `HttpEmbedder::embed`.
#[derive(Debug, Clone)]
pub struct AuthorizedQueryBatch {
    pub verified: VerifiedEgressTexts,
    /// Original index into the recall request's `queries` slice for each item in `verified.texts()`.
    pub orig_indices: Vec<usize>,
}

/// Validation failure when attempting to grant remote embedding consent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConsentValidationError {
    InvalidSpecId,
    InvalidEndpoint,
    InvalidModel,
    NoProjects,
    ProjectNotFound(ProjectId),
    ProjectNotEligible {
        project_id: ProjectId,
        reason: &'static str,
    },
    ConsentChanged,
    Store(String),
}

impl EgressGrant {
    /// Load active consent matching `spec_id` from `truth` in a read snapshot.
    ///
    /// Fail-closed: returns `None` on missing consent, `spec_id` mismatch, older schema, or any error.
    pub fn load_from_truth(truth: &TruthStore, spec_id: &str) -> Option<Self> {
        let conn = truth.connection();
        let _snap = ReadSnapshotGuard::begin(conn).ok()?;
        Self::load_in_snapshot(conn, spec_id)
    }

    pub(crate) fn load_in_snapshot(conn: &Connection, spec_id: &str) -> Option<Self> {
        if !is_valid_hex64(spec_id) {
            return None;
        }
        let ver: u32 = conn
            .pragma_query_value(None, "user_version", |row| row.get(0))
            .ok()?;
        if ver < 4 {
            return None;
        }
        let state = read_embedding_consent_in_conn(conn).ok()?;
        let active = state.active?;
        if active.spec_id != spec_id {
            return None;
        }
        Some(Self {
            spec_id: active.spec_id,
            revision: active.revision,
            include_events: active.include_events,
            allowed_projects: active
                .allowed_projects
                .into_iter()
                .map(|p| p.as_str().to_owned())
                .collect(),
        })
    }

    fn for_preview(allowed_projects: BTreeSet<String>, include_events: bool) -> Self {
        Self {
            spec_id: String::new(),
            revision: 0,
            include_events,
            allowed_projects,
        }
    }
}

/// Check one entity in a live read snapshot of `truth` against active consent matching `spec_id`
/// and `expected_revision` (§4.7).
pub fn check_entity_egress_in_truth(
    truth: &TruthStore,
    spec_id: &str,
    expected_revision: i64,
    entity: &VectorEntity,
) -> Result<EgressDecision<EntityTexts>, EgressGroupAbort> {
    let conn = truth.connection();
    let Ok(_snap) = ReadSnapshotGuard::begin(conn) else {
        return Err(EgressGroupAbort::NoConsent);
    };
    let Some(grant) = EgressGrant::load_in_snapshot(conn, spec_id) else {
        return Err(EgressGroupAbort::NoConsent);
    };
    if grant.revision != expected_revision {
        return Err(EgressGroupAbort::RevisionChanged {
            new_revision: grant.revision,
        });
    }
    Ok(check_entity_in_snapshot(
        conn,
        &grant,
        entity,
        truth.redactor_override(),
    ))
}

/// Re-verify consent revision, every owning entity's live eligibility & unchanged text hash, and
/// latest-rule redaction right before sending one HTTP embedding request (§4.7).
pub fn authorize_document_group(
    truth: &TruthStore,
    spec_id: &str,
    expected_revision: i64,
    items: &[DocumentGroupItem],
) -> Result<AuthorizedDocumentGroup, EgressGroupAbort> {
    let conn = truth.connection();
    let Ok(_snap) = ReadSnapshotGuard::begin(conn) else {
        return Err(EgressGroupAbort::NoConsent);
    };
    let Some(grant) = EgressGrant::load_in_snapshot(conn, spec_id) else {
        return Err(EgressGroupAbort::NoConsent);
    };
    if grant.revision != expected_revision {
        return Err(EgressGroupAbort::RevisionChanged {
            new_revision: grant.revision,
        });
    }

    let redactor_override = truth.redactor_override();
    let mut owner_status: HashMap<VectorEntity, OwnerCheck> = HashMap::new();
    let mut newly_withheld = Vec::new();
    let mut stale_entities = Vec::new();

    for item in items {
        for (owner, expected_hash) in &item.owners {
            if owner_status.contains_key(owner) {
                continue;
            }
            let status = match check_entity_in_snapshot(conn, &grant, owner, redactor_override) {
                EgressDecision::Allow(et) if et.texts_hash == *expected_hash => OwnerCheck::Allowed,
                EgressDecision::Allow(_) | EgressDecision::Empty => {
                    stale_entities.push(owner.clone());
                    OwnerCheck::Stale
                }
                EgressDecision::Withhold(reason) => {
                    newly_withheld.push((owner.clone(), reason));
                    OwnerCheck::Withheld
                }
            };
            owner_status.insert(owner.clone(), status);
        }
    }

    // Pass 1: inspect EVERY segment in the group first so that if ANY segment of an entity hits
    // redaction, that owner is immediately withheld and none of its other segments in this group
    // (unless also needed by a separate allowed owner) will be sent (§4.7).
    let mut item_clean = vec![true; items.len()];
    for (idx, item) in items.iter().enumerate() {
        if !text_is_secret_free(&item.text, redactor_override) {
            item_clean[idx] = false;
            for (owner, _) in &item.owners {
                if matches!(owner_status.get(owner), Some(OwnerCheck::Allowed)) {
                    owner_status.insert(owner.clone(), OwnerCheck::Withheld);
                    newly_withheld.push((owner.clone(), WithholdReason::Secret));
                }
            }
        }
    }

    // Pass 2: include only clean segments that still have at least one allowed owner.
    let mut approved_texts = Vec::new();
    let mut approved_hashes = Vec::new();
    for (idx, item) in items.iter().enumerate() {
        if !item_clean[idx] {
            continue;
        }
        let has_allowed_owner = item
            .owners
            .iter()
            .any(|(owner, _)| matches!(owner_status.get(owner), Some(OwnerCheck::Allowed)));
        if !has_allowed_owner {
            continue;
        }
        approved_texts.push(item.text.clone());
        approved_hashes.push(item.text_hash);
    }

    let verified = (!approved_texts.is_empty()).then(|| {
        VerifiedEgressTexts::from_store_egress_check(
            grant.spec_id,
            grant.revision,
            EmbedKind::Document,
            approved_texts,
        )
    });

    Ok(AuthorizedDocumentGroup {
        verified,
        approved_hashes,
        newly_withheld,
        stale_entities,
    })
}

/// Check whether `text` passes latest-rule redaction without any hits using `truth`'s redactor
/// configuration (§4.7). Fail-closed: returns `false` on any redaction hit or redactor error.
pub fn is_egress_text_secret_free(truth: &TruthStore, text: &str) -> bool {
    text_is_secret_free(text, truth.redactor_override())
}

fn is_identity_allowed(
    truth: &TruthStore,
    conn: &Connection,
    grant: &EgressGrant,
    identity: &ProjectIdentity,
) -> bool {
    let Ok(matched_ids) = truth.find_project_egress_ids_in_snapshot(identity) else {
        return false;
    };
    !matched_ids.is_empty()
        && matched_ids
            .iter()
            .all(|pid| is_project_allowed(conn, grant, pid))
}

/// Check whether a recall query batch may be sent to the active remote embedding provider (§4.7).
///
/// Runs inside a single read snapshot on `truth`. Fail-closed: returns `None` if consent is
/// missing/mismatched, caller identity is absent or unresolved, any matched raw/canonical project
/// fails eligibility, or ANY query triggers latest-rule redaction.
pub fn authorize_query_batch(
    truth: &TruthStore,
    spec_id: &str,
    project_check: &QueryProjectCheck,
    queries: &[String],
) -> Option<AuthorizedQueryBatch> {
    let non_blank: Vec<(usize, String)> = queries
        .iter()
        .enumerate()
        .filter(|(_, q)| !q.trim().is_empty())
        .map(|(idx, q)| (idx, q.clone()))
        .collect();
    if non_blank.is_empty() {
        return None;
    }

    let conn = truth.connection();
    let _snap = ReadSnapshotGuard::begin(conn).ok()?;
    let grant = EgressGrant::load_in_snapshot(conn, spec_id)?;

    let project_ok = match project_check {
        QueryProjectCheck::Human { filter, caller } => {
            let caller_id = caller.as_ref()?;
            if is_identity_allowed(truth, conn, &grant, caller_id) {
                match filter {
                    RecallProjectFilter::All | RecallProjectFilter::GlobalOnly => true,
                    RecallProjectFilter::Only(target_pid) => {
                        is_project_allowed(conn, &grant, target_pid.as_str())
                    }
                }
            } else {
                false
            }
        }
        QueryProjectCheck::Agent {
            selector,
            target_identity,
            caller,
        } => {
            let caller_id = caller.as_ref()?;
            if is_identity_allowed(truth, conn, &grant, caller_id) {
                match selector {
                    ReadProjectSelector::All | ReadProjectSelector::Global => true,
                    ReadProjectSelector::Id(target_pid) => {
                        is_project_allowed(conn, &grant, target_pid.as_str())
                    }
                    ReadProjectSelector::Current => {
                        is_identity_allowed(truth, conn, &grant, target_identity)
                    }
                }
            } else {
                false
            }
        }
    };
    if !project_ok {
        return None;
    }

    // Re-redact every raw query and the combined query string with latest rules; any match
    // blocks the entire query batch (§4.7).
    let redactor_override = truth.redactor_override();
    for q in queries {
        if !text_is_secret_free(q, redactor_override) {
            return None;
        }
    }
    if queries.len() > 1 {
        let joined = queries.join("\n");
        if !text_is_secret_free(&joined, redactor_override) {
            return None;
        }
    }

    let (orig_indices, texts): (Vec<usize>, Vec<String>) = non_blank.into_iter().unzip();
    let verified = VerifiedEgressTexts::from_store_egress_check(
        grant.spec_id,
        grant.revision,
        EmbedKind::Query,
        texts,
    );
    Some(AuthorizedQueryBatch {
        verified,
        orig_indices,
    })
}

/// Compute sendable and withheld entity counts for a candidate or active consent scope using the
/// exact same rules as backfill (§4.7).
pub fn compute_egress_scope_stats(
    truth: &TruthStore,
    allowed_projects: &BTreeSet<String>,
    include_events: bool,
) -> Result<EgressScopeStats, StoreError> {
    let conn = truth.connection();
    let _snap = ReadSnapshotGuard::begin(conn)?;
    let grant = EgressGrant::for_preview(allowed_projects.clone(), include_events);
    let redactor_override = truth.redactor_override();

    let mut stats = EgressScopeStats::default();

    // Active (non-archived, non-superseded) memories.
    let memory_ids: Vec<String> = {
        let mut stmt = conn
            .prepare_cached(
                "SELECT id FROM memories WHERE archived_at IS NULL AND superseded_by IS NULL",
            )
            .map_err(map_sqlite_err)?;
        let rows = stmt
            .query_map([], |r| r.get::<_, String>(0))
            .map_err(map_sqlite_err)?;
        rows.collect::<Result<Vec<_>, _>>()
            .map_err(map_sqlite_err)?
    };
    for mid in memory_ids {
        match check_memory_in_snapshot(conn, &grant, &mid, redactor_override) {
            EgressDecision::Allow(et) => {
                stats.memories = stats.memories.saturating_add(1);
                let chars: usize = et
                    .chunks
                    .iter()
                    .map(|c| c.text.trim().chars().count())
                    .sum();
                stats.memory_chars = stats.memory_chars.saturating_add(chars);
            }
            EgressDecision::Withhold(WithholdReason::Unapproved) => {
                stats.withheld_unapproved = stats.withheld_unapproved.saturating_add(1);
            }
            EgressDecision::Withhold(WithholdReason::Secret) => {
                stats.withheld_secret = stats.withheld_secret.saturating_add(1);
            }
            EgressDecision::Empty => {}
        }
    }

    // All events.
    let event_ids: Vec<String> = {
        let mut stmt = conn
            .prepare_cached("SELECT id FROM events")
            .map_err(map_sqlite_err)?;
        let rows = stmt
            .query_map([], |r| r.get::<_, String>(0))
            .map_err(map_sqlite_err)?;
        rows.collect::<Result<Vec<_>, _>>()
            .map_err(map_sqlite_err)?
    };
    for eid in event_ids {
        match check_event_in_snapshot(conn, &grant, &eid, redactor_override) {
            EgressDecision::Allow(et) => {
                stats.events = stats.events.saturating_add(1);
                let chars: usize = et
                    .chunks
                    .iter()
                    .map(|c| c.text.trim().chars().count())
                    .sum();
                stats.event_chars = stats.event_chars.saturating_add(chars);
            }
            EgressDecision::Withhold(WithholdReason::Unapproved) => {
                stats.withheld_unapproved = stats.withheld_unapproved.saturating_add(1);
            }
            EgressDecision::Withhold(WithholdReason::Secret) => {
                stats.withheld_secret = stats.withheld_secret.saturating_add(1);
            }
            EgressDecision::Empty => {}
        }
    }

    Ok(stats)
}

/// Single source of truth for whether a project itself is blocked from remote embedding egress
/// (`no_egress` or `unsorted`), shared between [`validate_consent_projects`] and
/// [`list_embedding_projects`] (§17.3).
pub(crate) const fn project_self_block_reason(
    kind: ProjectKind,
    no_egress: i64,
) -> Option<EmbeddingProjectBlockReason> {
    if matches!(kind, ProjectKind::Unsorted) {
        Some(EmbeddingProjectBlockReason::Unsorted)
    } else if no_egress != 0 {
        Some(EmbeddingProjectBlockReason::NoEgress)
    } else {
        None
    }
}

/// List canonical projects with merged eligible children and memory/event counts for the remote
/// embedding consent picker (`POST /v1/human/embedding_projects`, §17.3) in a single read snapshot.
#[allow(clippy::too_many_lines)]
pub fn list_embedding_projects(
    truth: &TruthStore,
) -> Result<HumanEmbeddingProjectsResponse, StoreError> {
    struct RawProject {
        id: String,
        name: String,
        kind: ProjectKind,
        no_egress: i64,
        merged_into: Option<String>,
    }

    let conn = truth.connection();
    let _snap = ReadSnapshotGuard::begin(conn)?;

    let mut raw_projects = Vec::new();
    {
        let mut stmt = conn
            .prepare_cached("SELECT id, name, kind, no_egress, merged_into FROM projects")
            .map_err(map_sqlite_err)?;
        let mut rows = stmt.query([]).map_err(map_sqlite_err)?;
        while let Some(row) = rows.next().map_err(map_sqlite_err)? {
            let id: String = row.get(0).map_err(map_sqlite_err)?;
            let name: String = row.get(1).map_err(map_sqlite_err)?;
            let kind_s: String = row.get(2).map_err(map_sqlite_err)?;
            let no_egress: i64 = row.get(3).map_err(map_sqlite_err)?;
            let merged_into: Option<String> = row.get(4).map_err(map_sqlite_err)?;
            let kind: ProjectKind = parse_stored(&kind_s, "projects.kind")?;
            raw_projects.push(RawProject {
                id,
                name,
                kind,
                no_egress,
                merged_into,
            });
        }
    }

    let mut projects = Vec::new();
    let mut canonical_index: HashMap<String, usize> = HashMap::new();
    for p in &raw_projects {
        if p.merged_into.is_none() {
            let idx = projects.len();
            canonical_index.insert(p.id.clone(), idx);
            projects.push(EmbeddingProjectItem {
                project_id: ProjectId::from_raw(p.id.clone()),
                name: p.name.clone(),
                merged: Vec::new(),
                memories: 0,
                events: 0,
                blocked: project_self_block_reason(p.kind, p.no_egress),
            });
        }
    }

    // Map each contributing project ID -> canonical index. Canonical projects always count their
    // own rows; merged projects contribute only when BOTH they themselves AND their canonical
    // target can be allowed (same eligibility predicate as `validate_consent_projects`, §17.3).
    let mut contributing_to_canonical: HashMap<String, usize> = canonical_index.clone();
    for p in &raw_projects {
        if p.merged_into.is_none() {
            continue;
        }
        if project_self_block_reason(p.kind, p.no_egress).is_some() {
            continue;
        }
        let Ok(canonical_id) = resolve_merged_project(conn, &p.id) else {
            continue;
        };
        if let Some(&idx) = canonical_index.get(&canonical_id)
            && projects[idx].blocked.is_none()
        {
            projects[idx].merged.push(MergedEmbeddingProject {
                project_id: ProjectId::from_raw(p.id.clone()),
                name: p.name.clone(),
            });
            contributing_to_canonical.insert(p.id.clone(), idx);
        }
    }

    // Count active (non-archived, non-superseded) project memories in one grouped query.
    {
        let mut stmt = conn
            .prepare_cached(
                "SELECT project_id, COUNT(*)
                 FROM memories
                 WHERE archived_at IS NULL
                   AND superseded_by IS NULL
                   AND project_id IS NOT NULL
                 GROUP BY project_id",
            )
            .map_err(map_sqlite_err)?;
        let mut rows = stmt.query([]).map_err(map_sqlite_err)?;
        while let Some(row) = rows.next().map_err(map_sqlite_err)? {
            let pid: String = row.get(0).map_err(map_sqlite_err)?;
            let count_i64: i64 = row.get(1).map_err(map_sqlite_err)?;
            let count = usize::try_from(count_i64).unwrap_or(0);
            if let Some(&idx) = contributing_to_canonical.get(&pid) {
                projects[idx].memories = projects[idx].memories.saturating_add(count);
            }
        }
    }

    // Count distinct events per canonical project (deduplicating both across sessions of the same
    // project and across merged projects belonging to the same canonical project, §17.3).
    let mut merged_event_sets: HashMap<usize, HashSet<String>> = projects
        .iter()
        .enumerate()
        .filter(|(_, p)| !p.merged.is_empty())
        .map(|(idx, _)| (idx, HashSet::new()))
        .collect();
    {
        let mut stmt = conn
            .prepare_cached(
                "SELECT DISTINCT s.project_id, se.event_id
                 FROM session_events se
                 JOIN sessions s ON s.id = se.session_id
                 WHERE s.project_id IS NOT NULL",
            )
            .map_err(map_sqlite_err)?;
        let mut rows = stmt.query([]).map_err(map_sqlite_err)?;
        while let Some(row) = rows.next().map_err(map_sqlite_err)? {
            let pid: String = row.get(0).map_err(map_sqlite_err)?;
            let Some(&idx) = contributing_to_canonical.get(&pid) else {
                continue;
            };
            if let Some(set) = merged_event_sets.get_mut(&idx) {
                let eid: String = row.get(1).map_err(map_sqlite_err)?;
                set.insert(eid);
            } else {
                projects[idx].events = projects[idx].events.saturating_add(1);
            }
        }
    }
    for (idx, set) in merged_event_sets {
        projects[idx].events = set.len();
    }

    for item in &mut projects {
        item.merged.sort_by(|a, b| {
            a.name
                .cmp(&b.name)
                .then_with(|| a.project_id.cmp(&b.project_id))
        });
    }
    projects.sort_by(|a, b| {
        a.name
            .cmp(&b.name)
            .then_with(|| a.project_id.cmp(&b.project_id))
    });

    Ok(HumanEmbeddingProjectsResponse { projects })
}

/// Validate candidate projects for granting consent and return their summaries.
pub fn validate_consent_projects(
    truth: &TruthStore,
    project_ids: &[ProjectId],
) -> Result<Vec<ProjectSummary>, ConsentValidationError> {
    if project_ids.is_empty() {
        return Err(ConsentValidationError::NoProjects);
    }
    let conn = truth.connection();
    let _snap = ReadSnapshotGuard::begin(conn)
        .map_err(|err| ConsentValidationError::Store(err.to_string()))?;

    let mut seen = BTreeSet::new();
    let mut unique_ids = Vec::new();
    for pid in project_ids {
        if seen.insert(pid.as_str().to_owned()) {
            unique_ids.push(pid.clone());
        }
    }

    for pid in &unique_ids {
        validate_single_consent_project(conn, pid, &seen)?;
    }

    collect_project_summaries(truth, &unique_ids)
}

/// Clean non-leaking project summary lookup for `validate_consent_projects`.
fn collect_project_summaries(
    truth: &TruthStore,
    unique_ids: &[ProjectId],
) -> Result<Vec<ProjectSummary>, ConsentValidationError> {
    let all_projects = truth
        .list_projects_in_snapshot()
        .map_err(|err| ConsentValidationError::Store(err.to_string()))?;
    let mut map: HashMap<String, ProjectSummary> = all_projects
        .into_iter()
        .map(|p| (p.project_id.as_str().to_owned(), p))
        .collect();
    let mut out = Vec::with_capacity(unique_ids.len());
    for pid in unique_ids {
        let Some(summary) = map.remove(pid.as_str()) else {
            return Err(ConsentValidationError::ProjectNotFound(pid.clone()));
        };
        out.push(summary);
    }
    Ok(out)
}

#[derive(Clone, Copy)]
enum OwnerCheck {
    Allowed,
    Withheld,
    Stale,
}

fn check_entity_in_snapshot(
    conn: &Connection,
    grant: &EgressGrant,
    entity: &VectorEntity,
    redactor_override: Option<RedactorConfig>,
) -> EgressDecision<EntityTexts> {
    match entity {
        VectorEntity::Memory(id) => {
            check_memory_in_snapshot(conn, grant, id.as_str(), redactor_override)
        }
        VectorEntity::Event(id) => {
            check_event_in_snapshot(conn, grant, id.as_str(), redactor_override)
        }
    }
}

/// Check whether `project_id` is allowed under `grant` (§4.7):
/// - ID is in `grant.allowed_projects`
/// - `no_egress = 0`
/// - `kind != 'unsorted'`
/// - If merged into another project, its final canonical target satisfies the exact same rules.
///
/// Fail-closed: any missing row, cycle, depth overflow, or SQLite error returns `false`.
pub(crate) fn is_project_allowed(conn: &Connection, grant: &EgressGrant, project_id: &str) -> bool {
    is_project_allowed_in_set(conn, &grant.allowed_projects, project_id)
}

/// Check whether `project_id` is allowed under `allowed_projects` (§4.7, §10.3):
/// - ID is in `allowed_projects`
/// - `no_egress = 0`
/// - `kind != 'unsorted'`
/// - If merged into another project, its final canonical target satisfies the exact same rules.
///
/// Fail-closed: any missing row, cycle, depth overflow, or SQLite error returns `false`.
pub(crate) fn is_project_allowed_in_set(
    conn: &Connection,
    allowed_projects: &BTreeSet<String>,
    project_id: &str,
) -> bool {
    if !allowed_projects.contains(project_id) {
        return false;
    }
    let Ok(Some((kind_s, no_egress, merged_into))) = conn
        .prepare_cached("SELECT kind, no_egress, merged_into FROM projects WHERE id = ?1")
        .and_then(|mut s| {
            s.query_row([project_id], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, i64>(1)?,
                    r.get::<_, Option<String>>(2)?,
                ))
            })
            .optional()
        })
    else {
        return false;
    };
    if no_egress != 0 || kind_s == ProjectKind::Unsorted.as_str() {
        return false;
    }
    if merged_into.is_some() {
        let Ok(canonical) = resolve_merged_project(conn, project_id) else {
            return false;
        };
        if !allowed_projects.contains(&canonical) {
            return false;
        }
        let Ok(Some((c_kind, c_no_egress))) = conn
            .prepare_cached("SELECT kind, no_egress FROM projects WHERE id = ?1")
            .and_then(|mut s| {
                s.query_row([&canonical], |r| {
                    Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?))
                })
                .optional()
            })
        else {
            return false;
        };
        if c_no_egress != 0 || c_kind == ProjectKind::Unsorted.as_str() {
            return false;
        }
    }
    true
}

/// Check whether every session containing `event_id` belongs to an allowed project (§4.7).
///
/// Requires at least one linked session, every linked session to have a non-null `project_id`,
/// and every such project to satisfy [`is_project_allowed`]. Fail-closed on any error.
fn is_event_allowed_by_projects(conn: &Connection, grant: &EgressGrant, event_id: &str) -> bool {
    is_event_allowed_in_set(conn, &grant.allowed_projects, event_id)
}

/// Shared event-level project egress check reused by both remote embeddings and reflection (§4.7, §10.3, §10.8).
///
/// Checks EVERY copy of the message sharing `(provider, dedupe_key)` across all sessions, even
/// when copies have different timestamps and therefore distinct `events.id` rows. Fail-closed if
/// `event_id` has no linked session or if any linked session of any copy belongs to a disallowed,
/// unsorted, `no_egress`, or unassigned project.
pub(crate) fn is_event_allowed_in_set(
    conn: &Connection,
    allowed_projects: &BTreeSet<String>,
    event_id: &str,
) -> bool {
    let Ok(Some((provider, dedupe_key))) = conn
        .prepare_cached("SELECT provider, dedupe_key FROM events WHERE id = ?1")
        .and_then(|mut s| {
            s.query_row([event_id], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
            })
            .optional()
        })
    else {
        return false;
    };

    let Ok(mut stmt) = conn.prepare_cached(
        "SELECT se.event_id, s.project_id
         FROM events e
         JOIN session_events se ON se.event_id = e.id
         LEFT JOIN sessions s ON s.id = se.session_id
         WHERE e.provider = ?1 AND e.dedupe_key = ?2",
    ) else {
        return false;
    };
    let Ok(mut rows) = stmt.query(params![provider, dedupe_key]) else {
        return false;
    };
    let mut saw_self = false;
    loop {
        match rows.next() {
            Ok(Some(row)) => {
                let Ok(se_eid) = row.get::<_, String>(0) else {
                    return false;
                };
                if se_eid == event_id {
                    saw_self = true;
                }
                let Ok(Some(pid)) = row.get::<_, Option<String>>(1) else {
                    return false;
                };
                if !is_project_allowed_in_set(conn, allowed_projects, &pid) {
                    return false;
                }
            }
            Ok(None) => break,
            Err(_) => return false,
        }
    }
    saw_self
}

/// Shared memory-level egress check reused by background reflection when attaching existing
/// effective project memories (§4.7, §10.3).
pub(crate) fn is_memory_egress_allowed_in_set(
    conn: &Connection,
    allowed_projects: &BTreeSet<String>,
    memory_id: &str,
    redactor_override: Option<RedactorConfig>,
) -> bool {
    let grant = EgressGrant::for_preview(allowed_projects.clone(), false);
    matches!(
        check_memory_in_snapshot(conn, &grant, memory_id, redactor_override),
        EgressDecision::Allow(_)
    )
}

fn check_event_in_snapshot(
    conn: &Connection,
    grant: &EgressGrant,
    event_id: &str,
    redactor_override: Option<RedactorConfig>,
) -> EgressDecision<EntityTexts> {
    let src = match load_event_source(conn, event_id) {
        Ok(Some(src)) => src,
        Ok(None) => return EgressDecision::Empty,
        Err(_) => return EgressDecision::Withhold(WithholdReason::Unapproved),
    };

    if !grant.include_events || !is_event_allowed_by_projects(conn, grant, event_id) {
        return EgressDecision::Withhold(WithholdReason::Unapproved);
    }

    // Re-redact the raw event text, full effective text, and every individual chunk (§4.7).
    if !text_is_secret_free(src.raw_text(), redactor_override)
        || !text_is_secret_free(&src.effective, redactor_override)
    {
        return EgressDecision::Withhold(WithholdReason::Secret);
    }
    let mut chunks = Vec::with_capacity(src.chunks.len());
    for chunk in src.chunks {
        let slice = src.effective.get(chunk.bytes).unwrap_or("");
        if !text_is_secret_free(slice, redactor_override) {
            return EgressDecision::Withhold(WithholdReason::Secret);
        }
        chunks.push(ChunkText {
            version_id: String::new(),
            chunk_no: chunk.chunk_no,
            text: slice.to_owned(),
        });
    }

    let texts_hash = compute_entity_texts_hash(IndexEntity::Event, &chunks);
    EgressDecision::Allow(EntityTexts {
        entity: VectorEntity::Event(EventId::from_raw(event_id.to_owned())),
        texts_hash,
        chunks,
    })
}

struct RawMemoryEgressRow {
    scope: String,
    project_id: Option<String>,
    head_version_id: String,
    head_state: String,
    effective_version_id: Option<String>,
    archived_at: Option<i64>,
    superseded_by: Option<String>,
}

#[allow(clippy::too_many_lines)]
fn check_memory_in_snapshot(
    conn: &Connection,
    grant: &EgressGrant,
    memory_id: &str,
    redactor_override: Option<RedactorConfig>,
) -> EgressDecision<EntityTexts> {
    let Ok(row) = conn
        .prepare_cached(
            "SELECT scope, project_id, head_version_id, head_state,
                    effective_version_id, archived_at, superseded_by
             FROM memories
             WHERE id = ?1",
        )
        .and_then(|mut s| {
            s.query_row([memory_id], |r| {
                Ok(RawMemoryEgressRow {
                    scope: r.get(0)?,
                    project_id: r.get(1)?,
                    head_version_id: r.get(2)?,
                    head_state: r.get(3)?,
                    effective_version_id: r.get(4)?,
                    archived_at: r.get(5)?,
                    superseded_by: r.get(6)?,
                })
            })
            .optional()
        })
    else {
        return EgressDecision::Withhold(WithholdReason::Unapproved);
    };
    let Some(mem) = row else {
        return EgressDecision::Empty;
    };
    if mem.archived_at.is_some() || mem.superseded_by.is_some() {
        return EgressDecision::Empty;
    }
    let active_vids = active_memory_version_ids(
        mem.effective_version_id.as_deref(),
        &mem.head_version_id,
        &mem.head_state,
    );
    if active_vids.is_empty() {
        return EgressDecision::Empty;
    }

    // 1. Check owning project (for project-scoped memories).
    match mem.scope.as_str() {
        "project" => {
            let Some(ref pid) = mem.project_id else {
                return EgressDecision::Withhold(WithholdReason::Unapproved);
            };
            if !is_project_allowed(conn, grant, pid) {
                return EgressDecision::Withhold(WithholdReason::Unapproved);
            }
        }
        "global" => {
            if mem.project_id.is_some() {
                return EgressDecision::Withhold(WithholdReason::Unapproved);
            }
        }
        _ => return EgressDecision::Withhold(WithholdReason::Unapproved),
    }

    // 2. Check EVERY version's `origin_project_id` and (when recorded) writing session's project
    //    (both project and global memories, §4.7).
    let Ok(versions) = load_all_memory_versions(conn, memory_id) else {
        return EgressDecision::Withhold(WithholdReason::Unapproved);
    };
    if versions.is_empty() {
        return EgressDecision::Withhold(WithholdReason::Unapproved);
    }
    for ver in &versions {
        let Some(ref origin_pid) = ver.origin_project_id else {
            return EgressDecision::Withhold(WithholdReason::Unapproved);
        };
        if !is_project_allowed(conn, grant, origin_pid) {
            return EgressDecision::Withhold(WithholdReason::Unapproved);
        }
        if let Some(ref native_sid) = ver.native_session_id {
            let Some(ref provider) = ver.provider else {
                return EgressDecision::Withhold(WithholdReason::Unapproved);
            };
            let Ok(Some(Some(session_pid))) = conn
                .prepare_cached(
                    "SELECT project_id FROM sessions WHERE provider = ?1 AND native_session_id = ?2",
                )
                .and_then(|mut s| {
                    s.query_row(params![provider, native_sid], |r| {
                        r.get::<_, Option<String>>(0)
                    })
                    .optional()
                })
            else {
                return EgressDecision::Withhold(WithholdReason::Unapproved);
            };
            if !is_project_allowed(conn, grant, &session_pid) {
                return EgressDecision::Withhold(WithholdReason::Unapproved);
            }
        }
    }

    // 3. Check EVERY evidence row with non-null `event_id` across all versions (§4.7).
    let Ok(evidence_events) = load_memory_evidence_event_ids(conn, memory_id) else {
        return EgressDecision::Withhold(WithholdReason::Unapproved);
    };
    for eid in evidence_events {
        if !is_event_allowed_by_projects(conn, grant, &eid) {
            return EgressDecision::Withhold(WithholdReason::Unapproved);
        }
    }

    // 4. Render active versions and re-redact every active version's title, body, and combined text.
    let by_vid: HashMap<&str, &MemoryVersionRow> =
        versions.iter().map(|v| (v.id.as_str(), v)).collect();
    let mut chunks = Vec::with_capacity(active_vids.len());
    for vid in active_vids {
        let Some(ver) = by_vid.get(vid.as_str()) else {
            return EgressDecision::Withhold(WithholdReason::Unapproved);
        };
        let combined = format_memory_index_text(&ver.title, &ver.body);
        if !text_is_secret_free(&ver.title, redactor_override)
            || !text_is_secret_free(&ver.body, redactor_override)
            || !text_is_secret_free(&combined, redactor_override)
        {
            return EgressDecision::Withhold(WithholdReason::Secret);
        }
        chunks.push(ChunkText {
            version_id: vid,
            chunk_no: 0,
            text: combined,
        });
    }

    // Also check all active chunks joined together so no secret can span version texts.
    if chunks.len() > 1 {
        let joined: String = chunks
            .iter()
            .map(|c| c.text.as_str())
            .collect::<Vec<_>>()
            .join("\n");
        if !text_is_secret_free(&joined, redactor_override) {
            return EgressDecision::Withhold(WithholdReason::Secret);
        }
    }

    let texts_hash = compute_entity_texts_hash(IndexEntity::Memory, &chunks);
    EgressDecision::Allow(EntityTexts {
        entity: VectorEntity::Memory(MemoryId::from_raw(memory_id.to_owned())),
        texts_hash,
        chunks,
    })
}

struct MemoryVersionRow {
    id: String,
    origin_project_id: Option<String>,
    provider: Option<String>,
    native_session_id: Option<String>,
    title: String,
    body: String,
}

fn load_all_memory_versions(
    conn: &Connection,
    memory_id: &str,
) -> Result<Vec<MemoryVersionRow>, StoreError> {
    let mut stmt = conn
        .prepare_cached(
            "SELECT id, origin_project_id, provider, native_session_id, title, body
             FROM memory_versions
             WHERE memory_id = ?1",
        )
        .map_err(map_sqlite_err)?;
    let rows = stmt
        .query_map([memory_id], |r| {
            Ok(MemoryVersionRow {
                id: r.get(0)?,
                origin_project_id: r.get(1)?,
                provider: r.get(2)?,
                native_session_id: r.get(3)?,
                title: r.get(4)?,
                body: r.get(5)?,
            })
        })
        .map_err(map_sqlite_err)?;
    rows.collect::<Result<Vec<_>, _>>().map_err(map_sqlite_err)
}

fn load_memory_evidence_event_ids(
    conn: &Connection,
    memory_id: &str,
) -> Result<Vec<String>, StoreError> {
    let mut stmt = conn
        .prepare_cached(
            "SELECT DISTINCT me.event_id
             FROM memory_evidence me
             JOIN memory_versions mv ON mv.id = me.version_id
             WHERE mv.memory_id = ?1 AND me.event_id IS NOT NULL",
        )
        .map_err(map_sqlite_err)?;
    let rows = stmt
        .query_map([memory_id], |r| r.get::<_, String>(0))
        .map_err(map_sqlite_err)?;
    rows.collect::<Result<Vec<_>, _>>().map_err(map_sqlite_err)
}

pub(crate) fn text_is_secret_free(text: &str, redactor_override: Option<RedactorConfig>) -> bool {
    match redact_text_with(redactor_override, text) {
        Ok(res) => res.redaction_count() == 0,
        Err(_) => false,
    }
}

pub(crate) fn validate_single_consent_project(
    conn: &Connection,
    pid: &ProjectId,
    selected: &BTreeSet<String>,
) -> Result<(), ConsentValidationError> {
    let row: Option<(String, i64, Option<String>)> = conn
        .query_row(
            "SELECT kind, no_egress, merged_into FROM projects WHERE id = ?1",
            [pid.as_str()],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()
        .map_err(|err| ConsentValidationError::Store(err.to_string()))?;
    let Some((kind_s, no_egress, merged_into)) = row else {
        return Err(ConsentValidationError::ProjectNotFound(pid.clone()));
    };
    let kind: ProjectKind = parse_stored(&kind_s, "projects.kind")
        .map_err(|err| ConsentValidationError::Store(err.to_string()))?;
    if let Some(blocked) = project_self_block_reason(kind, no_egress) {
        let reason = match blocked {
            EmbeddingProjectBlockReason::Unsorted => "project_unsorted",
            EmbeddingProjectBlockReason::NoEgress => "project_no_egress",
        };
        return Err(ConsentValidationError::ProjectNotEligible {
            project_id: pid.clone(),
            reason,
        });
    }
    if merged_into.is_some() {
        let canonical = resolve_merged_project(conn, pid.as_str())
            .map_err(|err| ConsentValidationError::Store(err.to_string()))?;
        if !selected.contains(&canonical) {
            return Err(ConsentValidationError::ProjectNotEligible {
                project_id: pid.clone(),
                reason: "merged_target_not_allowed",
            });
        }
        let c_row: Option<(String, i64)> = conn
            .query_row(
                "SELECT kind, no_egress FROM projects WHERE id = ?1",
                [&canonical],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()
            .map_err(|err| ConsentValidationError::Store(err.to_string()))?;
        let Some((c_kind_s, c_no_egress)) = c_row else {
            return Err(ConsentValidationError::ProjectNotFound(
                ProjectId::from_raw(canonical),
            ));
        };
        let c_kind: ProjectKind = parse_stored(&c_kind_s, "projects.kind")
            .map_err(|err| ConsentValidationError::Store(err.to_string()))?;
        if let Some(blocked) = project_self_block_reason(c_kind, c_no_egress) {
            let reason = match blocked {
                EmbeddingProjectBlockReason::Unsorted => "merged_target_unsorted",
                EmbeddingProjectBlockReason::NoEgress => "merged_target_no_egress",
            };
            return Err(ConsentValidationError::ProjectNotEligible {
                project_id: pid.clone(),
                reason,
            });
        }
    }
    Ok(())
}

/// Read the single-row `embedding_consent` + `embedding_consent_projects` tables from a schema v4+
/// connection (§4.7).
pub(crate) fn read_embedding_consent_in_conn(
    conn: &Connection,
) -> Result<EmbeddingConsentState, StoreError> {
    struct ConsentRow {
        spec_id: Option<String>,
        endpoint: Option<String>,
        model: Option<String>,
        include_events: i64,
        revision: i64,
        granted_at: Option<i64>,
    }
    let row = conn
        .query_row(
            "SELECT spec_id, endpoint, model, include_events, revision, granted_at
             FROM embedding_consent
             WHERE singleton = 1",
            [],
            |r| {
                Ok(ConsentRow {
                    spec_id: r.get(0)?,
                    endpoint: r.get(1)?,
                    model: r.get(2)?,
                    include_events: r.get(3)?,
                    revision: r.get(4)?,
                    granted_at: r.get(5)?,
                })
            },
        )
        .optional()
        .map_err(map_sqlite_err)?;

    let Some(row) = row else {
        return Err(StoreError::StoreCorrupt {
            reason: "missing_embedding_consent",
        });
    };
    if row.revision < 0 {
        return Err(StoreError::CorruptData {
            context: "embedding_consent.revision",
        });
    }
    let include_events = match row.include_events {
        0 => false,
        1 => true,
        _ => {
            return Err(StoreError::CorruptData {
                context: "embedding_consent.include_events",
            });
        }
    };

    let active = match (row.spec_id, row.endpoint, row.model, row.granted_at) {
        (None, None, None, None) if !include_events => None,
        (Some(spec_id), Some(endpoint), Some(model), Some(granted_at))
            if is_valid_hex64(&spec_id) && !endpoint.is_empty() && !model.is_empty() =>
        {
            let mut stmt = conn
                .prepare_cached(
                    "SELECT project_id FROM embedding_consent_projects ORDER BY project_id ASC",
                )
                .map_err(map_sqlite_err)?;
            let projects = stmt
                .query_map([], |r| r.get::<_, String>(0))
                .map_err(map_sqlite_err)?
                .map(|r| r.map(ProjectId::from_raw))
                .collect::<Result<Vec<_>, _>>()
                .map_err(map_sqlite_err)?;
            Some(EmbeddingConsent {
                spec_id,
                endpoint,
                model,
                include_events,
                revision: row.revision,
                granted_at,
                allowed_projects: projects,
            })
        }
        _ => {
            return Err(StoreError::CorruptData {
                context: "embedding_consent",
            });
        }
    };

    Ok(EmbeddingConsentState {
        active,
        revision: row.revision,
    })
}

/// Void any active remote embedding consent and advance `revision` to `new_revision` inside an
/// active transaction (used by backup restore, §4.7).
pub(crate) fn write_voided_embedding_consent_in_tx(
    tx: &Transaction<'_>,
    new_revision: i64,
) -> Result<(), StoreError> {
    tx.execute("DELETE FROM embedding_consent_projects", [])
        .map_err(map_sqlite_err)?;
    tx.execute(
        "INSERT INTO embedding_consent(singleton, spec_id, endpoint, model, include_events, revision, granted_at)
         VALUES (1, NULL, NULL, NULL, 0, ?1, NULL)
         ON CONFLICT(singleton) DO UPDATE SET
           spec_id = NULL,
           endpoint = NULL,
           model = NULL,
           include_events = 0,
           revision = excluded.revision,
           granted_at = NULL",
        params![new_revision],
    )
    .map_err(map_sqlite_err)?;
    Ok(())
}

/// Persist a new full-replacement remote embedding consent in an `IMMEDIATE` transaction (§4.7).
pub(crate) fn set_embedding_consent_in_tx(
    tx: &Transaction<'_>,
    req: &HumanEmbeddingConsentSetRequest,
    now_ms: i64,
) -> Result<EmbeddingConsent, ConsentValidationError> {
    if !is_valid_hex64(&req.spec_id) {
        return Err(ConsentValidationError::InvalidSpecId);
    }
    if req.endpoint.trim().is_empty() {
        return Err(ConsentValidationError::InvalidEndpoint);
    }
    if req.model.trim().is_empty() {
        return Err(ConsentValidationError::InvalidModel);
    }
    if req.project_ids.is_empty() {
        return Err(ConsentValidationError::NoProjects);
    }

    let mut seen = BTreeSet::new();
    let mut unique_ids = Vec::new();
    for pid in &req.project_ids {
        if seen.insert(pid.as_str().to_owned()) {
            unique_ids.push(pid.clone());
        }
    }
    unique_ids.sort();

    let current_rev: i64 = tx
        .query_row(
            "SELECT revision FROM embedding_consent WHERE singleton = 1",
            [],
            |r| r.get(0),
        )
        .optional()
        .map_err(|err| ConsentValidationError::Store(err.to_string()))?
        .unwrap_or(0);
    if let Some(expected) = req.expected_revision
        && current_rev != expected
    {
        return Err(ConsentValidationError::ConsentChanged);
    }

    for pid in &unique_ids {
        validate_single_consent_project(tx, pid, &seen)?;
    }

    let next_rev = current_rev.checked_add(1).ok_or_else(|| {
        ConsentValidationError::Store("embedding_consent.revision overflow".to_owned())
    })?;

    tx.execute("DELETE FROM embedding_consent_projects", [])
        .map_err(|err| ConsentValidationError::Store(err.to_string()))?;
    tx.execute(
        "INSERT INTO embedding_consent(singleton, spec_id, endpoint, model, include_events, revision, granted_at)
         VALUES (1, ?1, ?2, ?3, ?4, ?5, ?6)
         ON CONFLICT(singleton) DO UPDATE SET
           spec_id = excluded.spec_id,
           endpoint = excluded.endpoint,
           model = excluded.model,
           include_events = excluded.include_events,
           revision = excluded.revision,
           granted_at = excluded.granted_at",
        params![
            req.spec_id,
            req.endpoint,
            req.model,
            i64::from(req.include_events),
            next_rev,
            now_ms,
        ],
    )
    .map_err(|err| ConsentValidationError::Store(err.to_string()))?;

    {
        let mut stmt = tx
            .prepare_cached("INSERT INTO embedding_consent_projects(project_id) VALUES (?1)")
            .map_err(|err| ConsentValidationError::Store(err.to_string()))?;
        for pid in &unique_ids {
            stmt.execute(params![pid.as_str()])
                .map_err(|err| ConsentValidationError::Store(err.to_string()))?;
        }
    }

    Ok(EmbeddingConsent {
        spec_id: req.spec_id.clone(),
        endpoint: req.endpoint.clone(),
        model: req.model.clone(),
        include_events: req.include_events,
        revision: next_rev,
        granted_at: now_ms,
        allowed_projects: unique_ids,
    })
}

pub(crate) fn is_valid_hex64(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}
