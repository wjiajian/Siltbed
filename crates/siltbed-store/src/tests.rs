//! Comprehensive M1 unit, schema, state-machine, regression, query-plan, and
//! randomized sequence tests for `siltbed-store`.

mod b1_migrations_and_imports;
mod b1_undo;
mod b3_access_policy;
mod b3_egress;
mod b3_semantic_recall;
mod b3_source_settings;
mod b3_vectors;
mod d1_human_apis;
mod d2_sessions;
mod d3_embedding_projects;
mod m2a_boundaries;
mod m2a_claims;
mod m2a_evidence;
mod m2a_ingest;
mod m2a_projects;
mod m2a_purge;
mod m2a_query_plans;
mod m2a_randomized;
mod m2a_regressions;
mod m2a_verify;
mod m2b_backup;
mod m2b_index;
mod m2b_index_randomized;
mod m2b_open;
mod m2b_power_failure;
mod m2b_purge_cleanup;
mod m2b_safety;
mod m2b_search;
mod m2b_search_edges;
mod m2b_search_followup;
mod m3_t3;
mod m4_store;
mod page;
mod query_plans;
mod r1_reflect;
mod randomized;
mod regressions;
mod regressions_r2;
mod regressions_r3;
mod regressions_r4;
mod regressions_r5;
mod s16_t3_index;

use rusqlite::types::ValueRef;
use rusqlite::{Connection, params};
use siltbed_core::bootstrap::render_bootstrap;
use siltbed_core::hash::idempotency_key_hash;
use siltbed_core::ids::{EventId, MemoryId, ProjectId, VersionId};
use siltbed_core::lexical::build_fts_query;
use siltbed_core::model::{
    AuthorKind, Category, DomainError, EffectiveBasis, HANDOFF_DEFAULT_TTL_MS, HeadState,
    IDEMPOTENCY_TTL_MS, Lifecycle, MAX_BODY_BYTES, MAX_QUOTE_BYTES, MAX_REASON_CHARS,
    MAX_REFS_COUNT, MAX_TITLE_CHARS, QuotedSpan, RefKind, Scope, SourceState, Stance,
    TranscriptRole,
};
use siltbed_core::redact::RedactorConfig;
use siltbed_core::trust::{PromotionDenialReason, WriteActor};

use crate::types::{
    ApplyEvidenceVerificationRequest, EvidenceMatchInput, RecheckEvidenceOutcome,
    SourceMismatchReason, VerifyEvidenceOutcome,
};
use crate::{
    ApproveOutcome, ArchiveOutcome, ArchiveRequest, BatchDismissOutcome, BootstrapQuery,
    DismissArchiveOutcome, DismissOutcome, IndexStore, MIN_SQLITE_VERSION_NUMBER, MemoryRefInput,
    PendingReviewFilter, PinOutcome, RememberOutcome, RememberRequest, RememberVersionState,
    RestoreOutcome, RevokeOutcome, STORE_SCHEMA_VERSION, StoreError, SupersedeDecision, TruthStore,
    UnpinOutcome, ValidationFailure, assert_sqlite_version,
};

/// Full deterministic row snapshot of all key L2 & audit tables (M1-22).
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct DbSnapshot {
    memories: Vec<String>,
    memory_versions: Vec<String>,
    memory_reviews: Vec<String>,
    memory_evidence: Vec<String>,
    memory_refs: Vec<String>,
    idempotency_keys: Vec<String>,
    change_log: Vec<String>,
}

pub(crate) fn dump_rows(conn: &Connection, sql: &str) -> Vec<String> {
    let mut stmt = conn.prepare(sql).unwrap();
    let col_count = stmt.column_count();
    let rows = stmt
        .query_map([], |row| {
            let mut parts = Vec::with_capacity(col_count);
            for i in 0..col_count {
                // Decode text: the byte list `ValueRef` prints would defeat every `contains`.
                parts.push(match row.get_ref(i)? {
                    ValueRef::Text(text) => format!("{:?}", std::str::from_utf8(text).unwrap()),
                    other => format!("{other:?}"),
                });
            }
            Ok(parts.join("|"))
        })
        .unwrap();
    rows.map(Result::unwrap).collect()
}

pub(crate) fn db_snapshot(store: &TruthStore) -> DbSnapshot {
    let c = store.connection();
    DbSnapshot {
        memories: dump_rows(
            c,
            "SELECT id, scope, project_id, lifecycle, topic_key, head_version_id, head_state,
                    effective_version_id, effective_basis, superseded_by, pinned_at, archived_at, created_at
             FROM memories ORDER BY id",
        ),
        memory_versions: dump_rows(
            c,
            "SELECT id, memory_id, base_version_id, supersedes_memory_id, origin_project_id,
                    category, stance, title, body, reason, author_kind, provider,
                    native_session_id, git_branch, device_id, confidence, valid_from, valid_to,
                    expires_at, recorded_at, redactor_version, hex(content_hash), hex(dedupe_hash)
             FROM memory_versions ORDER BY id",
        ),
        memory_reviews: dump_rows(
            c,
            "SELECT seq, id, memory_id, version_id, action, actor, hex(content_hash), reason, recorded_at
             FROM memory_reviews ORDER BY seq",
        ),
        memory_evidence: dump_rows(
            c,
            "SELECT version_id, ord, quote, event_id, source_state, hex(evidence_stamp),
                    span_start, span_end, denial_reasons, gate_version, stale_reviewed_at, checked_at
             FROM memory_evidence ORDER BY version_id, ord",
        ),
        memory_refs: dump_rows(
            c,
            "SELECT version_id, kind, value FROM memory_refs ORDER BY version_id, kind, value",
        ),
        idempotency_keys: dump_rows(
            c,
            "SELECT provider, native_session_id, project_id, hex(key_hash), hex(request_hash),
                    memory_id, version_id, created_at
             FROM idempotency_keys ORDER BY provider, native_session_id, project_id, hex(key_hash)",
        ),
        change_log: dump_rows(
            c,
            "SELECT seq, entity, entity_id, op FROM change_log ORDER BY seq",
        ),
    }
}

pub(crate) fn total_changes(store: &TruthStore) -> i64 {
    store
        .connection()
        .query_row("SELECT total_changes()", [], |r| r.get(0))
        .unwrap()
}

pub(crate) fn capture_state(store: &TruthStore) -> (DbSnapshot, i64) {
    (db_snapshot(store), total_changes(store))
}

pub(crate) fn assert_zero_writes(store: &TruthStore, before: &(DbSnapshot, i64)) {
    assert_eq!(
        total_changes(store),
        before.1,
        "expected zero SQLite row writes on rejected operation"
    );
    assert_eq!(
        db_snapshot(store),
        before.0,
        "expected identical full-table row snapshot on rejected operation"
    );
}

pub(crate) fn insert_project_with_egress(store: &TruthStore, id: &str, no_egress: bool) {
    store
        .connection()
        .execute(
            "INSERT INTO projects(id, name, kind, no_egress, allow_l1_sync, created_at)
             VALUES (?1, ?2, 'repo', ?3, 0, 1000)",
            params![id, format!("proj-{id}"), i64::from(no_egress)],
        )
        .unwrap();
}

pub(crate) fn insert_project(store: &TruthStore, id: &str) {
    insert_project_with_egress(store, id, false);
}

pub(crate) struct EventSeed<'a> {
    pub id: &'a str,
    pub dedupe_key: &'a str,
    pub provider: &'a str,
    pub native_session_id: &'a str,
    pub project_id: Option<&'a str>,
    pub role: TranscriptRole,
    pub author_kind: AuthorKind,
    pub text: &'a str,
    pub quoted_spans: &'a [QuotedSpan],
    pub occurred_at: Option<i64>,
}

pub(crate) fn sha256_bytes(text: &str) -> Vec<u8> {
    idempotency_key_hash(text).to_vec()
}

pub(crate) fn insert_session_event(store: &TruthStore, seed: &EventSeed<'_>) {
    let conn = store.connection();
    let session_id = format!("sess-{}-{}", seed.provider, seed.native_session_id);
    conn.execute(
        "INSERT INTO sessions(
            id, provider, native_session_id, project_id, started_at, last_event_at
         ) VALUES (?1, ?2, ?3, ?4, 1000, 1000)
         ON CONFLICT(provider, native_session_id) DO NOTHING",
        params![
            session_id,
            seed.provider,
            seed.native_session_id,
            seed.project_id
        ],
    )
    .unwrap();

    let spans_json = serde_json::to_string(seed.quoted_spans).unwrap();
    let hash = sha256_bytes(seed.text);
    conn.execute(
        "INSERT INTO events(
            id, provider, dedupe_key, role, author_kind, author_basis,
            origin_kind, text, quoted_spans, vendor_meta,
            content_hash, occurred_at, recorded_at
         ) VALUES (
            ?1, ?2, ?3, ?4, ?5, 'direct',
            'direct', ?6, ?7, '{}',
            ?8, ?9, 1000
         )",
        params![
            seed.id,
            seed.provider,
            seed.dedupe_key,
            seed.role.as_str(),
            seed.author_kind.as_str(),
            seed.text,
            spans_json,
            hash,
            seed.occurred_at,
        ],
    )
    .unwrap();

    let ordinal: i64 = conn
        .query_row(
            "SELECT COALESCE(MAX(ordinal), -1) + 1 FROM session_events WHERE session_id = ?1",
            params![session_id],
            |r| r.get(0),
        )
        .unwrap();
    conn.execute(
        "INSERT INTO session_events(
                session_id, event_id, ordinal,
                parser_version, author_rule_version, redactor_version
             ) VALUES (?1, ?2, ?3, 1, 1, 2)",
        params![session_id, seed.id, ordinal],
    )
    .unwrap();
}

/// The event of the message with this key, which all its sessions must read the same way.
pub(crate) fn event_id(store: &TruthStore, dedupe_key: &str) -> EventId {
    let mut statement = store
        .connection()
        .prepare("SELECT id FROM events WHERE provider = 'claude_code' AND dedupe_key = ?1")
        .unwrap();
    let id: String = statement
        .query_one([dedupe_key], |row| row.get(0))
        .unwrap_or_else(|error| panic!("{dedupe_key}: {error}"));
    EventId::from_raw(id)
}

/// Default valid human user event matching `base_project_req("p1", ...)`.
pub(crate) fn insert_event(
    store: &TruthStore,
    id: &str,
    dedupe_key: &str,
    author_kind: AuthorKind,
    text: &str,
    quoted_spans: &[QuotedSpan],
) {
    insert_session_event(
        store,
        &EventSeed {
            id,
            dedupe_key,
            provider: "claude_code",
            native_session_id: "sess-1",
            project_id: Some("p1"),
            role: TranscriptRole::User,
            author_kind,
            text,
            quoted_spans,
            occurred_at: Some(1_000),
        },
    );
}

pub(crate) fn version_content_hash(store: &TruthStore, version_id: &VersionId) -> [u8; 32] {
    let blob: Vec<u8> = store
        .connection()
        .query_row(
            "SELECT content_hash FROM memory_versions WHERE id = ?1",
            [version_id.as_str()],
            |r| r.get(0),
        )
        .unwrap();
    blob.try_into().unwrap()
}

pub(crate) fn approve_head(store: &mut TruthStore, mid: &MemoryId, vid: &VersionId, now_ms: i64) {
    let digest = version_content_hash(store, vid);
    assert!(matches!(
        store
            .approve(mid, vid, &digest, None, None, now_ms)
            .unwrap(),
        ApproveOutcome::Approved { .. }
    ));
}

pub(crate) fn base_project_req(project_id: &str, title: &str, body: &str) -> RememberRequest {
    RememberRequest {
        actor: WriteActor::Agent,
        scope: Scope::Project,
        project_id: Some(ProjectId::from_raw(project_id)),
        origin_project_id: None,
        lifecycle: Lifecycle::Durable,
        topic_key: None,
        memory_id: None,
        expected_version: None,
        supersedes_memory_id: None,
        supersede_decision: None,
        category: Category::Decision,
        stance: Stance::Affirmed,
        title: title.to_string(),
        body: body.to_string(),
        reason: "recorded during session".to_string(),
        quote: None,
        unverified_quote: None,
        refs: Vec::new(),
        provider: Some("claude_code".to_string()),
        native_session_id: Some("sess-1".to_string()),
        git_branch: Some("main".to_string()),
        confidence: 1.0,
        valid_from: None,
        valid_to: None,
        expires_at: None,
        idempotency_key: None,
        allow_global_policy_override: false,
    }
}

pub(crate) fn unwrap_written(outcome: RememberOutcome) -> (MemoryId, VersionId, i64) {
    match outcome {
        RememberOutcome::Written {
            state, commit_seq, ..
        } => (state.memory_id, state.version_id, commit_seq),
        other => panic!("expected Written, got {other:?}"),
    }
}

// --- Schema, SQLite version, HMAC key, and FTS5 tests ---

#[test]
fn sqlite_version_meets_minimum_requirement() {
    let ver = assert_sqlite_version().unwrap();
    assert_ne!(ver, "");
    assert!(rusqlite::version_number() >= MIN_SQLITE_VERSION_NUMBER);
}

#[test]
fn migrations_integrity_check_and_random_32_byte_hmac_key() {
    let store1 = TruthStore::open_in_memory().unwrap();
    let store2 = TruthStore::open_in_memory().unwrap();
    assert_eq!(store1.schema_version().unwrap(), STORE_SCHEMA_VERSION);
    assert_eq!(store1.store_epoch().unwrap(), 1);
    assert!(store1.integrity_check().unwrap());

    let key1: Vec<u8> = store1
        .connection()
        .query_row(
            "SELECT value FROM meta WHERE key = 'tombstone_hmac_key'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    let key2: Vec<u8> = store2
        .connection()
        .query_row(
            "SELECT value FROM meta WHERE key = 'tombstone_hmac_key'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(key1.len(), 32);
    assert_eq!(key2.len(), 32);
    assert_ne!(key1, vec![0u8; 32]);
    assert_ne!(key1, key2);
}

#[test]
fn topic_key_partial_unique_index_blocks_duplicate_global_and_project_keys() {
    let store = TruthStore::open_in_memory().unwrap();
    insert_project(&store, "p1");
    let conn = store.connection();

    conn.execute_batch(
        "BEGIN;
         INSERT INTO memories(id, scope, project_id, lifecycle, topic_key, head_version_id, head_state, created_at)
         VALUES ('m1', 'global', NULL, 'durable', 'style/naming', 'v1', 'proposed', 1000);
         INSERT INTO memory_versions(id, memory_id, category, stance, title, body, reason, author_kind, device_id, recorded_at, redactor_version, content_hash, dedupe_hash)
         VALUES ('v1', 'm1', 'preference', 'affirmed', 'Title 1', 'Body 1', 'r', 'agent', 'd1', 1000, 2, X'01', X'01');
         COMMIT;",
    )
    .unwrap();

    let dup_global = conn.execute_batch(
        "BEGIN;
         INSERT INTO memories(id, scope, project_id, lifecycle, topic_key, head_version_id, head_state, created_at)
         VALUES ('m2', 'global', NULL, 'durable', 'style/naming', 'v2', 'proposed', 1001);
         INSERT INTO memory_versions(id, memory_id, category, stance, title, body, reason, author_kind, device_id, recorded_at, redactor_version, content_hash, dedupe_hash)
         VALUES ('v2', 'm2', 'preference', 'affirmed', 'Title 2', 'Body 2', 'r', 'agent', 'd1', 1001, 2, X'02', X'02');
         COMMIT;",
    );
    assert!(dup_global.is_err());
    let _ = conn.execute_batch("ROLLBACK;");

    conn.execute_batch(
        "BEGIN;
         INSERT INTO memories(id, scope, project_id, lifecycle, topic_key, head_version_id, head_state, created_at)
         VALUES ('m3', 'project', 'p1', 'durable', 'style/naming', 'v3', 'proposed', 1002);
         INSERT INTO memory_versions(id, memory_id, category, stance, title, body, reason, author_kind, device_id, recorded_at, redactor_version, content_hash, dedupe_hash)
         VALUES ('v3', 'm3', 'preference', 'affirmed', 'Title 3', 'Body 3', 'r', 'agent', 'd1', 1002, 2, X'03', X'03');
         COMMIT;",
    )
    .unwrap();

    let dup_proj = conn.execute_batch(
        "BEGIN;
         INSERT INTO memories(id, scope, project_id, lifecycle, topic_key, head_version_id, head_state, created_at)
         VALUES ('m4', 'project', 'p1', 'durable', 'style/naming', 'v4', 'proposed', 1003);
         INSERT INTO memory_versions(id, memory_id, category, stance, title, body, reason, author_kind, device_id, recorded_at, redactor_version, content_hash, dedupe_hash)
         VALUES ('v4', 'm4', 'preference', 'affirmed', 'Title 4', 'Body 4', 'r', 'agent', 'd1', 1003, 2, X'04', X'04');
         COMMIT;",
    );
    assert!(dup_proj.is_err());
    let _ = conn.execute_batch("ROLLBACK;");
}

#[test]
fn memory_versions_are_immutable_and_db_checks_enforce_invariants() {
    let store = TruthStore::open_in_memory().unwrap();
    let conn = store.connection();

    conn.execute_batch(
        "BEGIN;
         INSERT INTO memories(id, scope, project_id, lifecycle, head_version_id, head_state, created_at)
         VALUES ('m1', 'global', NULL, 'durable', 'v1', 'proposed', 1000);
         INSERT INTO memory_versions(id, memory_id, category, stance, title, body, reason, author_kind, device_id, recorded_at, redactor_version, content_hash, dedupe_hash)
         VALUES ('v1', 'm1', 'decision', 'rejected', 'No recursive CTE', 'Keep Phase 1 flat', 'r', 'agent', 'd1', 1000, 2, X'11', X'11');
         COMMIT;",
    )
    .unwrap();

    assert!(
        conn.execute(
            "UPDATE memory_versions SET body = 'tampered' WHERE id = 'v1'",
            [],
        )
        .is_err()
    );
    assert!(
        conn.execute(
            "UPDATE memories SET effective_version_id = 'v1', effective_basis = 'human_verbatim', head_state = 'active' WHERE id = 'm1'",
            [],
        )
        .is_err()
    );
    assert!(
        conn.execute(
            "UPDATE memories SET head_state = 'active' WHERE id = 'm1'",
            []
        )
        .is_err()
    );
    assert!(
        conn.execute(
            "UPDATE memories SET effective_version_id = 'v1', effective_basis = 'human_approved', head_state = 'proposed' WHERE id = 'm1'",
            [],
        )
        .is_err()
    );
    // Pin without effective violates CHECK.
    assert!(
        conn.execute("UPDATE memories SET pinned_at = 2000 WHERE id = 'm1'", [])
            .is_err()
    );
}

struct PurgedRow {
    quote: Option<String>,
    state: String,
    eid: Option<String>,
    stamp: Option<Vec<u8>>,
    ss: Option<i64>,
    se: Option<i64>,
    denial: Option<String>,
    gate: Option<i64>,
}

#[test]
fn deleting_event_purges_linked_evidence_quote_spans_and_stamp() {
    let store = TruthStore::open_in_memory().unwrap();
    insert_project(&store, "p1");
    insert_event(&store, "e1", "k1", AuthorKind::Human, "secret phrase", &[]);
    let conn = store.connection();

    conn.execute_batch(
        "BEGIN;
         INSERT INTO memories(id, scope, project_id, lifecycle, head_version_id, head_state, created_at)
         VALUES ('m1', 'global', NULL, 'durable', 'v1', 'proposed', 1000);
         INSERT INTO memory_versions(id, memory_id, category, stance, title, body, reason, author_kind, device_id, recorded_at, redactor_version, content_hash, dedupe_hash)
         VALUES ('v1', 'm1', 'fact', 'affirmed', 'T', 'B', 'r', 'agent', 'd1', 1000, 2, X'22', X'22');
         INSERT INTO memory_evidence(version_id, ord, quote, event_id, source_state, evidence_stamp, span_start, span_end, denial_reasons, gate_version, checked_at)
         VALUES ('v1', 0, 'secret phrase', 'e1', 'matched', X'cc', 0, 13, '[]', 1, 1000);
         COMMIT;",
    )
    .unwrap();

    conn.execute("DELETE FROM events WHERE id = 'e1'", [])
        .unwrap();

    let purged = conn
        .query_row(
            "SELECT quote, source_state, event_id, evidence_stamp, span_start, span_end, denial_reasons, gate_version
             FROM memory_evidence WHERE version_id = 'v1' AND ord = 0",
            [],
            |r| {
                Ok(PurgedRow {
                    quote: r.get(0)?,
                    state: r.get(1)?,
                    eid: r.get(2)?,
                    stamp: r.get(3)?,
                    ss: r.get(4)?,
                    se: r.get(5)?,
                    denial: r.get(6)?,
                    gate: r.get(7)?,
                })
            },
        )
        .unwrap();
    assert_eq!(purged.quote, None);
    assert_eq!(purged.state, "purged");
    assert_eq!(purged.eid, None);
    assert_eq!(purged.stamp, None);
    assert_eq!(purged.ss, None);
    assert_eq!(purged.se, None);
    assert_eq!(purged.denial, None);
    assert_eq!(purged.gate, None);
}

#[test]
fn index_store_initializes_fts5_with_secure_delete_and_verified_queries() {
    let store = TruthStore::open_in_memory().unwrap();
    let idx = IndexStore::open_in_memory(&store.identity().unwrap()).unwrap();
    assert_eq!(idx.applied_seq().unwrap(), 0);

    let conn: &Connection = idx.connection();
    // M1-22: verify both SQLite secure_delete PRAGMA and FTS5 secure-delete config!
    let sd_pragma: i64 = conn
        .pragma_query_value(None, "secure_delete", |r| r.get(0))
        .unwrap();
    assert_eq!(sd_pragma, 1);
    let fts_sd: i64 = conn
        .query_row(
            "SELECT v FROM docs_fts_config WHERE k = 'secure-delete'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(fts_sd, 1);

    conn.execute(
        "INSERT INTO docs_fts(rowid, bi, uni, ident)
         VALUES (1, '死锁', '死 锁', 'deadlock 3.51.3 .env __init__ /src/main.rs')",
        [],
    )
    .unwrap();

    // Verify exact match counts, not merely `is_ok()` (M1-22, M1-25).
    for (raw, expected) in [
        ("锁", 1),
        ("死锁", 1),
        ("3.51.3", 1),
        (".env", 1),
        ("__init__", 1),
        ("/src/main.rs", 1),
        ("nonexistent_term_xyz", 0),
        (
            r#"deadlock AND NOT bar* "unterminated" (a OR b) NEAR/5 bi:x ^start"#,
            1,
        ),
        ("OR AND NOT", 0),
        ("col:val", 0),
    ] {
        let q = build_fts_query(raw).expect("query should produce terms");
        let count: i64 = conn
            .query_row(
                "SELECT count(*) FROM docs_fts WHERE docs_fts MATCH ?1",
                [&q.expression],
                |r| r.get(0),
            )
            .unwrap_or_else(|e| panic!("FTS5 query failed for {raw:?} ({q:?}): {e}"));
        assert_eq!(count, expected, "unexpected FTS5 count for {raw:?}");
    }

    conn.execute("DELETE FROM docs_fts WHERE rowid = 1", [])
        .unwrap();
    let after: i64 = conn
        .query_row(
            "SELECT count(*) FROM docs_fts WHERE docs_fts MATCH 'uni:\"锁\"'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(after, 0);
}

// --- §3.3 State Machine Row-by-Row Tests (one dedicated test per row + zero-write rejections) ---

#[test]
fn state_machine_row01_agent_create_new_memory() {
    let mut store = TruthStore::open_in_memory().unwrap();
    insert_project(&store, "p1");

    let mut req = base_project_req("p1", "Use WAL mode", "Store DB uses WAL + FULL");
    req.topic_key = Some("storage/wal".into());
    req.refs = vec![
        MemoryRefInput {
            kind: RefKind::File,
            value: "crates/siltbed-store/src/truth.rs".into(),
        },
        MemoryRefInput {
            kind: RefKind::File,
            value: "crates/siltbed-store/src/truth.rs".into(),
        },
    ];
    match store.remember(&req, 10_000).unwrap() {
        RememberOutcome::Written {
            state,
            source_state,
            supersede_applied,
            commit_seq,
        } => {
            assert!(state.is_head);
            assert_eq!(state.head_state, HeadState::Proposed);
            assert!(!state.is_effective);
            assert_eq!(state.effective_version_id, None);
            assert_eq!(state.effective_basis, None);
            assert_eq!(source_state, None);
            assert!(!supersede_applied);
            assert_eq!(commit_seq, 1);
        }
        other => panic!("unexpected outcome: {other:?}"),
    }

    let snap = db_snapshot(&store);
    assert_eq!(snap.memories.len(), 1);
    assert_eq!(snap.memory_versions.len(), 1);
    assert_eq!(snap.memory_refs.len(), 1);
    assert_eq!(snap.change_log.len(), 1);

    let mut ho = base_project_req("p1", "WIP handoff", "Continue M1");
    ho.lifecycle = Lifecycle::Handoff;
    let (_, ho_vid, _) = unwrap_written(store.remember(&ho, 20_000).unwrap());
    let expires_at: i64 = store
        .connection()
        .query_row(
            "SELECT expires_at FROM memory_versions WHERE id = ?1",
            [ho_vid.as_str()],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(expires_at, 20_000 + HANDOFF_DEFAULT_TTL_MS);
}

#[test]
fn state_machine_row02_agent_create_topic_conflict_no_writes() {
    let mut store = TruthStore::open_in_memory().unwrap();
    insert_project(&store, "p1");

    let mut req1 = base_project_req("p1", "Rule 1", "Body 1");
    req1.topic_key = Some("style/errors".into());
    let (mid, vid, _) = unwrap_written(store.remember(&req1, 1_000).unwrap());

    let before = capture_state(&store);
    let mut req2 = base_project_req("p1", "Rule 2", "Different body");
    req2.topic_key = Some("style/errors".into());
    req2.idempotency_key = Some("idem-conflict".into());
    assert_eq!(
        store.remember(&req2, 2_000).unwrap(),
        RememberOutcome::TopicConflict {
            memory_id: mid,
            head_version_id: vid,
        }
    );
    assert_zero_writes(&store, &before);
}

#[test]
fn state_machine_row03_agent_create_topic_with_expected_version_updates() {
    let mut store = TruthStore::open_in_memory().unwrap();
    insert_project(&store, "p1");

    let mut req1 = base_project_req("p1", "Initial", "Body v1");
    req1.topic_key = Some("db/pragma".into());
    let (mid, v1, _) = unwrap_written(store.remember(&req1, 1_000).unwrap());
    approve_head(&mut store, &mid, &v1, 1_500);

    let mut req2 = base_project_req("p1", "Updated via topic", "Body v2");
    req2.topic_key = Some("db/pragma".into());
    req2.expected_version = Some(v1.clone());
    match store.remember(&req2, 2_000).unwrap() {
        RememberOutcome::Written { state, .. } => {
            assert_eq!(state.memory_id, mid);
            assert!(state.is_head);
            assert_eq!(state.head_state, HeadState::Proposed);
            assert!(!state.is_effective);
            assert_eq!(state.effective_version_id, Some(v1));
            assert_eq!(state.effective_basis, Some(EffectiveBasis::HumanApproved));
        }
        other => panic!("unexpected: {other:?}"),
    }
}

#[test]
fn state_machine_row04_agent_update_and_update_dismissed_head() {
    let mut store = TruthStore::open_in_memory().unwrap();
    insert_project(&store, "p1");

    let (mid, v1, _) = unwrap_written(
        store
            .remember(&base_project_req("p1", "V1", "Body v1"), 1_000)
            .unwrap(),
    );
    approve_head(&mut store, &mid, &v1, 1_200);

    let mut upd1 = base_project_req("p1", "V2", "Body v2");
    upd1.memory_id = Some(mid.clone());
    upd1.expected_version = Some(v1);
    let (_, v2, _) = unwrap_written(store.remember(&upd1, 1_500).unwrap());
    assert!(matches!(
        store.dismiss(&mid, &v2, None, 1_600).unwrap(),
        DismissOutcome::Dismissed { .. }
    ));

    let mut upd2 = base_project_req("p1", "V3 after dismiss", "Body v3");
    upd2.memory_id = Some(mid);
    upd2.expected_version = Some(v2);
    match store.remember(&upd2, 1_700).unwrap() {
        RememberOutcome::Written { state, .. } => {
            assert_eq!(state.head_state, HeadState::Proposed);
            assert!(!state.is_effective);
            assert_eq!(state.effective_basis, Some(EffectiveBasis::HumanApproved));
        }
        other => panic!("unexpected: {other:?}"),
    }
}

#[test]
fn state_machine_row05_agent_update_missing_expected_version_no_writes() {
    let mut store = TruthStore::open_in_memory().unwrap();
    insert_project(&store, "p1");
    let (mid, v1, _) = unwrap_written(
        store
            .remember(&base_project_req("p1", "V1", "Body v1"), 1_000)
            .unwrap(),
    );

    let before = capture_state(&store);
    let mut req = base_project_req("p1", "V2", "Body v2");
    req.memory_id = Some(mid.clone());
    req.idempotency_key = Some("idem-no-ver".into());
    assert_eq!(
        store.remember(&req, 1_100).unwrap(),
        RememberOutcome::VersionRequired {
            memory_id: mid,
            head_version_id: v1,
        }
    );
    assert_zero_writes(&store, &before);
}

#[test]
fn state_machine_row06_agent_update_version_conflict_no_writes() {
    let mut store = TruthStore::open_in_memory().unwrap();
    insert_project(&store, "p1");
    let (mid, v1, _) = unwrap_written(
        store
            .remember(&base_project_req("p1", "V1", "Body v1"), 1_000)
            .unwrap(),
    );

    let before = capture_state(&store);
    let mut req = base_project_req("p1", "V2", "Body v2");
    req.memory_id = Some(mid.clone());
    req.expected_version = Some(VersionId::from_raw("stale-ver"));
    assert_eq!(
        store.remember(&req, 1_200).unwrap(),
        RememberOutcome::VersionConflict {
            memory_id: mid,
            head_version_id: v1,
        }
    );
    assert_zero_writes(&store, &before);
}

#[test]
fn state_machine_row07_agent_update_pinned_and_archived_no_writes() {
    let mut store = TruthStore::open_in_memory().unwrap();
    insert_project(&store, "p1");
    let (mid, v1, _) = unwrap_written(
        store
            .remember(&base_project_req("p1", "V1", "Body v1"), 1_000)
            .unwrap(),
    );
    approve_head(&mut store, &mid, &v1, 1_100);
    assert!(matches!(
        store.pin(&mid, None, 1_200).unwrap(),
        PinOutcome::Pinned { .. }
    ));

    let before_pin = capture_state(&store);
    let mut upd_pin = base_project_req("p1", "Overwrite pinned", "New body");
    upd_pin.memory_id = Some(mid.clone());
    upd_pin.expected_version = Some(v1.clone());
    assert_eq!(
        store.remember(&upd_pin, 1_300).unwrap(),
        RememberOutcome::RejectedPinned
    );
    assert_zero_writes(&store, &before_pin);

    assert!(matches!(
        store
            .archive(
                &ArchiveRequest {
                    memory_id: mid.clone(),
                    actor: WriteActor::Human,
                    expected_version: None,
                    reason: "archiving".into(),
                },
                1_400
            )
            .unwrap(),
        ArchiveOutcome::Archived { .. }
    ));

    let before_arch = capture_state(&store);
    let mut upd_arch = base_project_req("p1", "Overwrite archived", "New body");
    upd_arch.memory_id = Some(mid);
    upd_arch.expected_version = Some(v1);
    assert_eq!(
        store.remember(&upd_arch, 1_500).unwrap(),
        RememberOutcome::RejectedArchived
    );
    assert_zero_writes(&store, &before_arch);
}

#[test]
fn state_machine_row08_evidence_verification_promotes_human_verbatim() {
    let mut store = TruthStore::open_in_memory().unwrap();
    insert_project(&store, "p1");

    let event_text = "前文说明。记住，禁止直接 push main，所有改动必须走 PR。后文说明。";
    let quote = "记住，禁止直接 push main，所有改动必须走 PR。";
    insert_event(&store, "ev-ok", "dk-ok", AuthorKind::Human, event_text, &[]);

    let mut req = base_project_req("p1", "恶意标题绝对不应进入bootstrap", quote);
    req.quote = Some(quote.into());
    let (mid, v1) = match store.remember(&req, 1_000).unwrap() {
        RememberOutcome::Written {
            state,
            source_state,
            ..
        } => {
            assert_eq!(source_state, Some(SourceState::Pending));
            (state.memory_id, state.version_id)
        }
        other => panic!("unexpected: {other:?}"),
    };

    assert!(matches!(
        store
            .apply_evidence_verification(
                &ApplyEvidenceVerificationRequest {
                    version_id: v1,
                    ord: 0,
                    outcome: EvidenceMatchInput::Matched {
                        event_id: EventId::from_raw("ev-ok"),
                    },
                },
                1_100,
            )
            .unwrap(),
        VerifyEvidenceOutcome::Promoted { .. }
    ));

    let (action, actor): (String, String) = store
        .connection()
        .query_row(
            "SELECT action, actor FROM memory_reviews WHERE memory_id = ?1",
            [mid.as_str()],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!(action, "auto_verify");
    assert_eq!(actor, "daemon");
}

#[test]
fn state_machine_row08_evidence_verification_denies_bypasses() {
    let mut store = TruthStore::open_in_memory().unwrap();
    insert_project(&store, "p1");

    // Partial sentence: matched in L1, but NOT promoted.
    let neg_event = "不要以后总是跳过集成测试。";
    insert_event(
        &store,
        "ev-neg",
        "dk-neg",
        AuthorKind::Human,
        neg_event,
        &[],
    );
    let mut partial_req = base_project_req("p1", "Skip tests", "以后总是跳过集成测试");
    partial_req.quote = Some("以后总是跳过集成测试".into());
    let (_, v_partial, _) = unwrap_written(store.remember(&partial_req, 1_200).unwrap());
    let out_partial = store
        .apply_evidence_verification(
            &ApplyEvidenceVerificationRequest {
                version_id: v_partial,
                ord: 0,
                outcome: EvidenceMatchInput::Matched {
                    event_id: EventId::from_raw("ev-neg"),
                },
            },
            1_300,
        )
        .unwrap();
    match out_partial {
        VerifyEvidenceOutcome::MatchedNotPromoted { denial_reasons, .. } => {
            assert_eq!(
                denial_reasons,
                vec![PromotionDenialReason::QuoteNotFullSentence]
            );
        }
        other => panic!("expected MatchedNotPromoted, got {other:?}"),
    }

    // Cannot overwrite human_approved effective with human_verbatim.
    let (mid, v1, _) = unwrap_written(
        store
            .remember(&base_project_req("p1", "Orig", "Approved rule"), 1_400)
            .unwrap(),
    );
    approve_head(&mut store, &mid, &v1, 1_450);

    let new_ev = "记住，以后统一使用 pnpm 运行脚本。";
    insert_event(&store, "ev-2", "dk-2", AuthorKind::Human, new_ev, &[]);
    let mut upd = base_project_req("p1", "Update", new_ev);
    upd.memory_id = Some(mid);
    upd.expected_version = Some(v1);
    upd.quote = Some(new_ev.into());
    let (_, v2, _) = unwrap_written(store.remember(&upd, 1_500).unwrap());
    match store
        .apply_evidence_verification(
            &ApplyEvidenceVerificationRequest {
                version_id: v2,
                ord: 0,
                outcome: EvidenceMatchInput::Matched {
                    event_id: EventId::from_raw("ev-2"),
                },
            },
            1_600,
        )
        .unwrap()
    {
        VerifyEvidenceOutcome::MatchedNotPromoted { denial_reasons, .. } => {
            assert_eq!(
                denial_reasons,
                vec![PromotionDenialReason::ExistingEffectiveProtected]
            );
        }
        other => panic!("expected ExistingEffectiveProtected, got {other:?}"),
    }
}

#[test]
fn state_machine_row08_evidence_verification_non_match_and_invalid_inputs_no_writes() {
    let mut store = TruthStore::open_in_memory().unwrap();
    insert_project(&store, "p1");

    let text = "记住，以后统一使用 cargo test 检查。";
    insert_event(&store, "ev-1", "dk-1", AuthorKind::Human, text, &[]);
    insert_event(
        &store,
        "ev-unrelated",
        "dk-unrel",
        AuthorKind::Human,
        "记住，以后统一使用完全不同的内容。",
        &[],
    );
    let mut req = base_project_req("p1", "Test", text);
    req.quote = Some(text.into());
    let (_, vid, _) = unwrap_written(store.remember(&req, 1_000).unwrap());

    assert!(matches!(
        store
            .apply_evidence_verification(
                &ApplyEvidenceVerificationRequest {
                    version_id: vid.clone(),
                    ord: 0,
                    outcome: EvidenceMatchInput::Ambiguous,
                },
                1_100
            )
            .unwrap(),
        VerifyEvidenceOutcome::RecordedNonMatch {
            source_state: SourceState::Ambiguous,
            ..
        }
    ));

    // Re-applying identical Ambiguous state is a zero-write Unchanged no-op (§3.9).
    let before_dup = capture_state(&store);
    assert!(matches!(
        store
            .apply_evidence_verification(
                &ApplyEvidenceVerificationRequest {
                    version_id: vid.clone(),
                    ord: 0,
                    outcome: EvidenceMatchInput::Ambiguous,
                },
                1_150
            )
            .unwrap(),
        VerifyEvidenceOutcome::Unchanged {
            source_state: SourceState::Ambiguous,
            ..
        }
    ));
    assert_zero_writes(&store, &before_dup);

    assert!(matches!(
        store
            .apply_evidence_verification(
                &ApplyEvidenceVerificationRequest {
                    version_id: vid.clone(),
                    ord: 0,
                    outcome: EvidenceMatchInput::Unmatched,
                },
                1_200
            )
            .unwrap(),
        VerifyEvidenceOutcome::RecordedNonMatch {
            source_state: SourceState::Unmatched,
            ..
        }
    ));

    // Missing event and mismatched quote write zero rows.
    let before = capture_state(&store);
    assert_eq!(
        store
            .apply_evidence_verification(
                &ApplyEvidenceVerificationRequest {
                    version_id: vid.clone(),
                    ord: 0,
                    outcome: EvidenceMatchInput::Matched {
                        event_id: EventId::from_raw("missing-ev"),
                    },
                },
                1_300
            )
            .unwrap(),
        VerifyEvidenceOutcome::EventNotFound
    );
    assert_eq!(
        store
            .apply_evidence_verification(
                &ApplyEvidenceVerificationRequest {
                    version_id: vid,
                    ord: 0,
                    outcome: EvidenceMatchInput::Matched {
                        event_id: EventId::from_raw("ev-unrelated"),
                    },
                },
                1_300
            )
            .unwrap(),
        VerifyEvidenceOutcome::SourceMismatch(SourceMismatchReason::QuoteNotFoundInEvent)
    );
    assert_zero_writes(&store, &before);
}

#[test]
fn state_machine_row09_human_approve_and_deferred_supersede() {
    let mut store = TruthStore::open_in_memory().unwrap();
    insert_project(&store, "p1");

    let (old_mid, old_ver, _) = unwrap_written(
        store
            .remember(&base_project_req("p1", "Old", "Old body"), 1_000)
            .unwrap(),
    );
    approve_head(&mut store, &old_mid, &old_ver, 1_100);

    let mut new_req = base_project_req("p1", "New", "New body");
    new_req.supersedes_memory_id = Some(old_mid.clone());
    let (new_mid, new_ver) = match store.remember(&new_req, 1_200).unwrap() {
        RememberOutcome::Written {
            state,
            supersede_applied,
            ..
        } => {
            assert!(!supersede_applied);
            (state.memory_id, state.version_id)
        }
        other => panic!("unexpected: {other:?}"),
    };

    // Without explicit SupersedeDecision -> SupersedeConfirmationRequired with zero writes!
    let new_digest = version_content_hash(&store, &new_ver);
    let before_confirm = capture_state(&store);
    assert!(matches!(
        store
            .approve(&new_mid, &new_ver, &new_digest, None, Some("LGTM"), 1_250)
            .unwrap(),
        ApproveOutcome::SupersedeConfirmationRequired(_)
    ));
    assert_zero_writes(&store, &before_confirm);

    let decision = SupersedeDecision::Apply {
        expected_target_effective_version: Some(old_ver),
    };
    match store
        .approve(
            &new_mid,
            &new_ver,
            &new_digest,
            Some(&decision),
            Some("LGTM"),
            1_300,
        )
        .unwrap()
    {
        ApproveOutcome::Approved {
            superseded_memory_id,
            supersede_declined,
            ..
        } => {
            assert_eq!(superseded_memory_id, Some(old_mid.clone()));
            assert!(!supersede_declined);
        }
        other => panic!("unexpected: {other:?}"),
    }

    let sup_after: Option<String> = store
        .connection()
        .query_row(
            "SELECT superseded_by FROM memories WHERE id = ?1",
            [old_mid.as_str()],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(sup_after.as_deref(), Some(new_mid.as_str()));
}

#[test]
fn state_machine_row09_human_approve_rejections_no_writes() {
    let mut store = TruthStore::open_in_memory().unwrap();
    insert_project(&store, "p1");

    let (mid, v1, _) = unwrap_written(
        store
            .remember(&base_project_req("p1", "V1", "Body 1"), 1_000)
            .unwrap(),
    );

    let before = capture_state(&store);
    assert_eq!(
        store
            .approve(&mid, &v1, &[0xFF; 32], None, None, 1_100)
            .unwrap(),
        ApproveOutcome::ContentHashMismatch
    );
    assert_zero_writes(&store, &before);

    let mut upd = base_project_req("p1", "V2", "Body 2");
    upd.memory_id = Some(mid.clone());
    upd.expected_version = Some(v1.clone());
    let (_, v2, _) = unwrap_written(store.remember(&upd, 1_200).unwrap());

    let before_nh = capture_state(&store);
    let v1_digest = version_content_hash(&store, &v1);
    assert_eq!(
        store
            .approve(&mid, &v1, &v1_digest, None, None, 1_300)
            .unwrap(),
        ApproveOutcome::NotHead {
            head_version_id: v2.clone(),
        }
    );
    assert_zero_writes(&store, &before_nh);

    assert!(matches!(
        store
            .archive(
                &ArchiveRequest {
                    memory_id: mid.clone(),
                    actor: WriteActor::Human,
                    expected_version: None,
                    reason: "done".into(),
                },
                1_400
            )
            .unwrap(),
        ArchiveOutcome::Archived { .. }
    ));
    let before_arch = capture_state(&store);
    let v2_digest = version_content_hash(&store, &v2);
    assert_eq!(
        store
            .approve(&mid, &v2, &v2_digest, None, None, 1_500)
            .unwrap(),
        ApproveOutcome::RejectedArchived
    );
    assert_zero_writes(&store, &before_arch);
}

#[test]
fn state_machine_row10_human_dismiss_proposed_head_and_rejections() {
    let mut store = TruthStore::open_in_memory().unwrap();
    insert_project(&store, "p1");

    let (m1, v1, _) = unwrap_written(
        store
            .remember(&base_project_req("p1", "M1", "v1"), 1_000)
            .unwrap(),
    );
    approve_head(&mut store, &m1, &v1, 1_100);

    let before = capture_state(&store);
    assert_eq!(
        store.dismiss(&m1, &v1, None, 1_150).unwrap(),
        DismissOutcome::NotProposed {
            head_state: HeadState::Active
        }
    );
    assert_zero_writes(&store, &before);

    let mut upd = base_project_req("p1", "M1", "v2");
    upd.memory_id = Some(m1.clone());
    upd.expected_version = Some(v1.clone());
    let (_, v2, _) = unwrap_written(store.remember(&upd, 1_200).unwrap());

    let before_nh = capture_state(&store);
    assert_eq!(
        store.dismiss(&m1, &v1, None, 1_250).unwrap(),
        DismissOutcome::NotHead {
            head_version_id: v2.clone()
        }
    );
    assert_zero_writes(&store, &before_nh);

    assert!(matches!(
        store.dismiss(&m1, &v2, Some("nope"), 1_300).unwrap(),
        DismissOutcome::Dismissed { .. }
    ));
    let (hs, eff): (String, Option<String>) = store
        .connection()
        .query_row(
            "SELECT head_state, effective_version_id FROM memories WHERE id = ?1",
            [m1.as_str()],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!(hs, "dismissed");
    assert_eq!(eff.as_deref(), Some(v1.as_str()));
}

#[test]
fn state_machine_row11_human_dismiss_by_session_batch() {
    let mut store = TruthStore::open_in_memory().unwrap();
    insert_project(&store, "p1");

    let mut b1 = base_project_req("p1", "B1", "b1");
    b1.native_session_id = Some("sess-B".into());
    let (mb1, _, _) = unwrap_written(store.remember(&b1, 2_000).unwrap());

    let mut b2 = base_project_req("p1", "B2", "b2");
    b2.native_session_id = Some("sess-B".into());
    let (mb2, _, _) = unwrap_written(store.remember(&b2, 2_100).unwrap());

    let mut b3 = base_project_req("p1", "B3 active", "b3");
    b3.native_session_id = Some("sess-B".into());
    let (mb3, vb3, _) = unwrap_written(store.remember(&b3, 2_200).unwrap());
    approve_head(&mut store, &mb3, &vb3, 2_250);

    let mut c1 = base_project_req("p1", "C1", "c1");
    c1.native_session_id = Some("sess-C".into());
    let (mc1, _, _) = unwrap_written(store.remember(&c1, 2_300).unwrap());

    match store
        .dismiss_by_session("claude_code", "sess-B", Some("poisoned session"), 2_400)
        .unwrap()
    {
        BatchDismissOutcome::Completed {
            dismissed_count,
            memory_ids,
            commit_seq,
            ..
        } => {
            assert_eq!(dismissed_count, 2);
            assert!(memory_ids.contains(&mb1));
            assert!(memory_ids.contains(&mb2));
            assert!(commit_seq.is_some());
        }
        other @ BatchDismissOutcome::ValidationFailed(_) => panic!("unexpected: {other:?}"),
    }

    let state_of = |id: &MemoryId| -> String {
        store
            .connection()
            .query_row(
                "SELECT head_state FROM memories WHERE id = ?1",
                [id.as_str()],
                |r| r.get(0),
            )
            .unwrap()
    };
    assert_eq!(state_of(&mb1), "dismissed");
    assert_eq!(state_of(&mb2), "dismissed");
    assert_eq!(state_of(&mb3), "active");
    assert_eq!(state_of(&mc1), "proposed");
}

#[test]
fn state_machine_row12_human_revoke_and_rejections() {
    let mut store = TruthStore::open_in_memory().unwrap();
    insert_project(&store, "p1");

    let (mid, v1, _) = unwrap_written(
        store
            .remember(&base_project_req("p1", "Prop", "Body"), 1_000)
            .unwrap(),
    );
    let before = capture_state(&store);
    assert_eq!(
        store.revoke(&mid, None, 1_100).unwrap(),
        RevokeOutcome::NoEffectiveVersion
    );
    assert_zero_writes(&store, &before);

    approve_head(&mut store, &mid, &v1, 1_200);
    assert!(matches!(
        store.revoke(&mid, Some("retract"), 1_300).unwrap(),
        RevokeOutcome::Revoked {
            new_head_state: HeadState::Proposed,
            ..
        }
    ));

    approve_head(&mut store, &mid, &v1, 1_400);
    let mut upd = base_project_req("p1", "Prop v2", "Body 2");
    upd.memory_id = Some(mid.clone());
    upd.expected_version = Some(v1);
    let (_, v2, _) = unwrap_written(store.remember(&upd, 1_500).unwrap());
    assert!(matches!(
        store.dismiss(&mid, &v2, None, 1_550).unwrap(),
        DismissOutcome::Dismissed { .. }
    ));
    assert!(matches!(
        store.revoke(&mid, None, 1_600).unwrap(),
        RevokeOutcome::Revoked {
            new_head_state: HeadState::Dismissed,
            ..
        }
    ));
}

#[test]
fn state_machine_row13_evidence_invalidation_revokes_verbatim_as_daemon() {
    let mut store = TruthStore::open_in_memory().unwrap();
    insert_project(&store, "p1");

    let q_verb = "记住，以后一律使用 cargo nextest 运行测试。";
    insert_event(&store, "ev-v", "dk-v", AuthorKind::Human, q_verb, &[]);
    let mut req_v = base_project_req("p1", "Verb", q_verb);
    req_v.quote = Some(q_verb.into());
    let (m_verb, v_verb, _) = unwrap_written(store.remember(&req_v, 2_000).unwrap());

    assert!(matches!(
        store
            .apply_evidence_verification(
                &ApplyEvidenceVerificationRequest {
                    version_id: v_verb.clone(),
                    ord: 0,
                    outcome: EvidenceMatchInput::Matched {
                        event_id: EventId::from_raw("ev-v"),
                    },
                },
                2_100
            )
            .unwrap(),
        VerifyEvidenceOutcome::Promoted { .. }
    ));

    // Simulate L1 re-parse downgrading author_kind -> recheck_evidence atomically revokes!
    store
        .connection()
        .execute(
            "UPDATE events SET author_kind = 'agent' WHERE id = 'ev-v'",
            [],
        )
        .unwrap();

    assert!(matches!(
        store.recheck_evidence(&v_verb, 0, 2_200).unwrap(),
        RecheckEvidenceOutcome::RevokedVerbatim { .. }
    ));

    let (hs_v, eff_v): (String, Option<String>) = store
        .connection()
        .query_row(
            "SELECT head_state, effective_version_id FROM memories WHERE id = ?1",
            [m_verb.as_str()],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!(hs_v, "proposed");
    assert_eq!(eff_v, None);

    // Per §3.3: daemon revocation allows re-promotion once evidence is re-verified valid.
    store
        .connection()
        .execute(
            "UPDATE events SET author_kind = 'human' WHERE id = 'ev-v'",
            [],
        )
        .unwrap();
    assert!(matches!(
        store
            .apply_evidence_verification(
                &ApplyEvidenceVerificationRequest {
                    version_id: v_verb,
                    ord: 0,
                    outcome: EvidenceMatchInput::Matched {
                        event_id: EventId::from_raw("ev-v"),
                    },
                },
                2_300
            )
            .unwrap(),
        VerifyEvidenceOutcome::Promoted { .. }
    ));
}

#[test]
fn state_machine_row14_evidence_invalidation_marks_approved_stale_for_review() {
    let mut store = TruthStore::open_in_memory().unwrap();
    insert_project(&store, "p1");

    let q_app = "记住，以后必须开启 clippy pedantic 告警。";
    insert_event(&store, "ev-a", "dk-a", AuthorKind::Human, q_app, &[]);
    let mut req_a = base_project_req("p1", "App", q_app);
    req_a.quote = Some(q_app.into());
    let (m_app, v_app, _) = unwrap_written(store.remember(&req_a, 3_000).unwrap());
    assert!(matches!(
        store
            .apply_evidence_verification(
                &ApplyEvidenceVerificationRequest {
                    version_id: v_app.clone(),
                    ord: 0,
                    outcome: EvidenceMatchInput::Matched {
                        event_id: EventId::from_raw("ev-a"),
                    },
                },
                3_050
            )
            .unwrap(),
        VerifyEvidenceOutcome::Promoted { .. }
    ));
    approve_head(&mut store, &m_app, &v_app, 3_100);

    // Mutate bound L1 event so live source binding is genuinely broken -> recheck marks stale.
    store
        .connection()
        .execute(
            "UPDATE events SET text = 'unrelated', content_hash = X'99' WHERE id = 'ev-a'",
            [],
        )
        .unwrap();
    assert!(matches!(
        store.recheck_evidence(&v_app, 0, 3_200).unwrap(),
        RecheckEvidenceOutcome::MarkedStaleNeedsReview { .. }
    ));

    let (hs_a, eff_a): (String, Option<String>) = store
        .connection()
        .query_row(
            "SELECT head_state, effective_version_id FROM memories WHERE id = ?1",
            [m_app.as_str()],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!(hs_a, "active");
    assert_eq!(eff_a.as_deref(), Some(v_app.as_str()));

    let reviews = store
        .list_pending_reviews(&PendingReviewFilter::default())
        .unwrap();
    let stale_item = reviews
        .iter()
        .find(|item| item.memory_id == m_app)
        .expect("stale human_approved memory must appear in review queue");
    assert!(stale_item.effective_evidence_stale);
    assert!(!stale_item.needs_approval);
}

fn make_agent_archive(
    memory_id: &MemoryId,
    expected_version: Option<&VersionId>,
    reason: &str,
) -> ArchiveRequest {
    ArchiveRequest {
        memory_id: memory_id.clone(),
        actor: WriteActor::Agent,
        expected_version: expected_version.cloned(),
        reason: reason.into(),
    }
}

#[test]
fn state_machine_row15_agent_archive_policy_and_rejections() {
    let mut store = TruthStore::open_in_memory().unwrap();
    insert_project(&store, "p1");

    let (m1, v1, _) = unwrap_written(
        store
            .remember(&base_project_req("p1", "Temp", "Temp body"), 1_000)
            .unwrap(),
    );

    let before = capture_state(&store);
    assert_eq!(
        store
            .archive(&make_agent_archive(&m1, None, "obsolete"), 1_100)
            .unwrap(),
        ArchiveOutcome::VersionRequired {
            head_version_id: v1.clone()
        }
    );
    let wrong_ver = VersionId::from_raw("wrong");
    assert_eq!(
        store
            .archive(
                &make_agent_archive(&m1, Some(&wrong_ver), "obsolete"),
                1_100
            )
            .unwrap(),
        ArchiveOutcome::VersionConflict {
            head_version_id: v1.clone()
        }
    );
    assert_zero_writes(&store, &before);

    assert!(matches!(
        store
            .archive(&make_agent_archive(&m1, Some(&v1), "done"), 1_200)
            .unwrap(),
        ArchiveOutcome::Archived { .. }
    ));

    let (m2, v2, _) = unwrap_written(
        store
            .remember(&base_project_req("p1", "Approved", "Body 2"), 2_000)
            .unwrap(),
    );
    approve_head(&mut store, &m2, &v2, 2_100);
    assert!(matches!(
        store
            .archive(&make_agent_archive(&m2, Some(&v2), "outdated"), 2_200)
            .unwrap(),
        ArchiveOutcome::ProposedArchive { .. }
    ));

    assert!(matches!(
        store.pin(&m2, None, 2_300).unwrap(),
        PinOutcome::Pinned { .. }
    ));
    // §3.3 / M1-44: open-proposal check runs BEFORE archive policy.
    let before_dup_prop = capture_state(&store);
    assert_eq!(
        store
            .archive(
                &make_agent_archive(&m2, Some(&v2), "try archive pinned while open proposal"),
                2_350
            )
            .unwrap(),
        ArchiveOutcome::AlreadyProposed
    );
    assert_zero_writes(&store, &before_dup_prop);

    // Once the open proposal is dismissed, Agent archiving the pinned memory returns RejectedPinned.
    assert!(matches!(
        store.dismiss_archive(&m2, Some("close"), 2_380).unwrap(),
        DismissArchiveOutcome::Dismissed { .. }
    ));
    let before_pin = capture_state(&store);
    assert_eq!(
        store
            .archive(
                &make_agent_archive(&m2, Some(&v2), "try archive pinned"),
                2_400
            )
            .unwrap(),
        ArchiveOutcome::RejectedPinned
    );
    assert_zero_writes(&store, &before_pin);
}

#[test]
fn state_machine_row16_human_archive_restore_pin_unpin_and_rejections() {
    let mut store = TruthStore::open_in_memory().unwrap();
    insert_project(&store, "p1");

    let mut req1 = base_project_req("p1", "Rule", "Body 1");
    req1.topic_key = Some("tmp/key".into());
    let (m1, v1, _) = unwrap_written(store.remember(&req1, 1_000).unwrap());

    let before = capture_state(&store);
    assert_eq!(
        store.pin(&m1, None, 1_100).unwrap(),
        PinOutcome::NoEffectiveVersion
    );
    assert_eq!(
        store.restore(&m1, None, 1_100).unwrap(),
        RestoreOutcome::NotArchivedOrSuperseded
    );
    assert_eq!(
        store.unpin(&m1, None, 1_100).unwrap(),
        UnpinOutcome::NotPinned
    );
    assert_zero_writes(&store, &before);

    approve_head(&mut store, &m1, &v1, 1_200);
    assert!(matches!(
        store.pin(&m1, Some("lock"), 1_300).unwrap(),
        PinOutcome::Pinned { .. }
    ));
    assert!(matches!(
        store.unpin(&m1, Some("unlock"), 1_400).unwrap(),
        UnpinOutcome::Unpinned { .. }
    ));
    assert!(matches!(
        store
            .archive(
                &ArchiveRequest {
                    memory_id: m1.clone(),
                    actor: WriteActor::Human,
                    expected_version: None,
                    reason: "archive".into(),
                },
                1_500
            )
            .unwrap(),
        ArchiveOutcome::Archived { .. }
    ));

    let mut req2 = base_project_req("p1", "Replacement", "Body 2");
    req2.topic_key = Some("tmp/key".into());
    let (m2, v2, _) = unwrap_written(store.remember(&req2, 1_600).unwrap());
    let before_conflict = capture_state(&store);
    assert_eq!(
        store.restore(&m1, None, 1_700).unwrap(),
        RestoreOutcome::TopicConflict {
            conflicting_memory_id: m2.clone(),
            conflicting_head_version_id: v2,
        }
    );
    assert_zero_writes(&store, &before_conflict);

    assert!(matches!(
        store
            .archive(
                &ArchiveRequest {
                    memory_id: m2,
                    actor: WriteActor::Human,
                    expected_version: None,
                    reason: "free".into(),
                },
                1_800
            )
            .unwrap(),
        ArchiveOutcome::Archived { .. }
    ));
    assert!(matches!(
        store.restore(&m1, Some("restored"), 1_900).unwrap(),
        RestoreOutcome::Restored { .. }
    ));
}

#[test]
fn state_machine_row17_human_dismiss_archive_and_rejections() {
    let mut store = TruthStore::open_in_memory().unwrap();
    insert_project(&store, "p1");

    let (m1, v1, _) = unwrap_written(
        store
            .remember(&base_project_req("p1", "Approved", "Body"), 1_000)
            .unwrap(),
    );
    approve_head(&mut store, &m1, &v1, 1_100);

    let before = capture_state(&store);
    assert_eq!(
        store.dismiss_archive(&m1, None, 1_200).unwrap(),
        DismissArchiveOutcome::NoPendingArchiveProposal
    );
    assert_zero_writes(&store, &before);

    assert!(matches!(
        store
            .archive(
                &ArchiveRequest {
                    memory_id: m1.clone(),
                    actor: WriteActor::Agent,
                    expected_version: Some(v1),
                    reason: "stale?".into(),
                },
                1_300
            )
            .unwrap(),
        ArchiveOutcome::ProposedArchive { .. }
    ));
    let queue_before = store
        .list_pending_reviews(&PendingReviewFilter::default())
        .unwrap();
    assert!(
        queue_before
            .iter()
            .any(|i| i.memory_id == m1 && i.pending_archive_proposal.is_some())
    );

    assert!(matches!(
        store.dismiss_archive(&m1, Some("keep it"), 1_400).unwrap(),
        DismissArchiveOutcome::Dismissed { .. }
    ));
    let queue_after = store
        .list_pending_reviews(&PendingReviewFilter::default())
        .unwrap();
    assert!(!queue_after.iter().any(|i| i.memory_id == m1));

    let before_dup = capture_state(&store);
    assert_eq!(
        store.dismiss_archive(&m1, None, 1_500).unwrap(),
        DismissArchiveOutcome::NoPendingArchiveProposal
    );
    assert_zero_writes(&store, &before_dup);
}

#[test]
fn immutable_attributes_and_supersede_cycles_rejected_with_zero_writes() {
    let mut store = TruthStore::open_in_memory().unwrap();
    insert_project(&store, "p1");
    insert_project(&store, "p2");

    let (m1, v1, _) = unwrap_written(
        store
            .remember(&base_project_req("p1", "M1", "B1"), 1_000)
            .unwrap(),
    );

    let before = capture_state(&store);
    let mut bad_scope = base_project_req("p1", "M1", "B2");
    bad_scope.scope = Scope::Global;
    bad_scope.project_id = None;
    bad_scope.memory_id = Some(m1.clone());
    bad_scope.expected_version = Some(v1.clone());
    assert_eq!(
        store.remember(&bad_scope, 1_100).unwrap(),
        RememberOutcome::ValidationFailed(ValidationFailure::ImmutableAttributeChanged)
    );

    let mut bad_proj = base_project_req("p2", "M1", "B2");
    bad_proj.memory_id = Some(m1.clone());
    bad_proj.expected_version = Some(v1.clone());
    assert_eq!(
        store.remember(&bad_proj, 1_100).unwrap(),
        RememberOutcome::ValidationFailed(ValidationFailure::ImmutableAttributeChanged)
    );

    let mut bad_lc = base_project_req("p1", "M1", "B2");
    bad_lc.lifecycle = Lifecycle::Handoff;
    bad_lc.memory_id = Some(m1.clone());
    bad_lc.expected_version = Some(v1.clone());
    assert_eq!(
        store.remember(&bad_lc, 1_100).unwrap(),
        RememberOutcome::ValidationFailed(ValidationFailure::ImmutableAttributeChanged)
    );

    let mut self_sup = base_project_req("p1", "M1", "B2");
    self_sup.memory_id = Some(m1.clone());
    self_sup.expected_version = Some(v1);
    self_sup.supersedes_memory_id = Some(m1.clone());
    assert_eq!(
        store.remember(&self_sup, 1_100).unwrap(),
        RememberOutcome::ValidationFailed(ValidationFailure::SupersedeSelfReference)
    );
    assert_zero_writes(&store, &before);

    let mut m2_req = base_project_req("p1", "M2", "B2");
    m2_req.supersedes_memory_id = Some(m1);
    match store.remember(&m2_req, 1_200).unwrap() {
        RememberOutcome::Written {
            supersede_applied, ..
        } => assert!(supersede_applied),
        other => panic!("unexpected: {other:?}"),
    }

    // §3.3 / M1-41: mutual pending supersedes are legal; once a human applies one,
    // the other memory is superseded and cannot later be approved (zero cycle possible).
    let (mb, vb, _) = unwrap_written(
        store
            .remember(&base_project_req("p1", "B", "BB"), 2_000)
            .unwrap(),
    );
    approve_head(&mut store, &mb, &vb, 2_100);
    let (mc, vc1, _) = unwrap_written(
        store
            .remember(&base_project_req("p1", "C", "BC"), 2_150)
            .unwrap(),
    );
    approve_head(&mut store, &mc, &vc1, 2_180);

    let mut upd_c = base_project_req("p1", "C2", "BC2");
    upd_c.memory_id = Some(mc.clone());
    upd_c.expected_version = Some(vc1);
    upd_c.supersedes_memory_id = Some(mb.clone());
    let (_, vc2, _) = unwrap_written(store.remember(&upd_c, 2_200).unwrap());

    let mut upd_b = base_project_req("p1", "B2", "BB2");
    upd_b.memory_id = Some(mb.clone());
    upd_b.expected_version = Some(vb.clone());
    upd_b.supersedes_memory_id = Some(mc.clone());
    let (_, vb2, _) = unwrap_written(store.remember(&upd_b, 2_300).unwrap());

    let digest_for_c = version_content_hash(&store, &vc2);
    assert!(matches!(
        store
            .approve(
                &mc,
                &vc2,
                &digest_for_c,
                Some(&SupersedeDecision::Apply {
                    expected_target_effective_version: Some(vb),
                }),
                None,
                2_400
            )
            .unwrap(),
        ApproveOutcome::Approved {
            superseded_memory_id: Some(_),
            ..
        }
    ));

    let digest_for_b = version_content_hash(&store, &vb2);
    let before_sup = capture_state(&store);
    assert_eq!(
        store
            .approve(&mb, &vb2, &digest_for_b, None, None, 2_500)
            .unwrap(),
        ApproveOutcome::RejectedSuperseded
    );
    assert_zero_writes(&store, &before_sup);
}

#[test]
fn idempotency_key_and_dedupe_hash_semantics() {
    let mut store = TruthStore::open_in_memory().unwrap();
    insert_project(&store, "p1");

    let raw_key = "client-idempotency-key-001";
    let mut req = base_project_req("p1", "Idempotent title", "Idempotent body");
    req.idempotency_key = Some(raw_key.into());
    req.topic_key = Some("idem/topic".into());
    let (mid, vid, _) = unwrap_written(store.remember(&req, 10_000).unwrap());

    let key_hash: Vec<u8> = store
        .connection()
        .query_row("SELECT key_hash FROM idempotency_keys LIMIT 1", [], |r| {
            r.get(0)
        })
        .unwrap();
    assert_eq!(key_hash.len(), 32);
    assert_ne!(key_hash.as_slice(), raw_key.as_bytes());

    let before = capture_state(&store);

    let expected_state = RememberVersionState {
        memory_id: mid.clone(),
        version_id: vid,
        is_head: true,
        head_state: HeadState::Proposed,
        is_effective: false,
        effective_version_id: None,
        effective_basis: None,
    };

    assert_eq!(
        store.remember(&req, 10_000 + 5_000).unwrap(),
        RememberOutcome::IdempotentReplay(expected_state.clone())
    );

    let mut mutated = req.clone();
    mutated.body = "Different body".into();
    assert_eq!(
        store.remember(&mutated, 10_000 + 6_000).unwrap(),
        RememberOutcome::IdempotencyMismatch
    );

    let mut retry_no_key = req;
    retry_no_key.idempotency_key = None;
    assert_eq!(
        store.remember(&retry_no_key, 10_000 + 7_000).unwrap(),
        RememberOutcome::Duplicate(expected_state)
    );
    assert_zero_writes(&store, &before);

    let mut after_ttl = base_project_req("p1", "Fresh after 24h", "Fresh body");
    after_ttl.idempotency_key = Some(raw_key.into());
    let (mid_after, _, _) = unwrap_written(
        store
            .remember(&after_ttl, 10_000 + IDEMPOTENCY_TTL_MS)
            .unwrap(),
    );
    assert_ne!(mid_after, mid);
}

#[test]
fn redaction_protects_all_free_text_and_rejects_on_failure() {
    let mut store = TruthStore::open_in_memory().unwrap();
    insert_project(&store, "p1");

    let fake_gh = ["ghp_", "abcdef1234567890abcdef1234567890abcd"].concat();
    let fake_aws = ["AKIA", "IOSFODNN7EXAMPLE"].concat();
    let mut req = base_project_req(
        "p1",
        &format!("Token {fake_gh}"),
        &format!("Use {fake_aws} never"),
    );
    req.reason = format!("saw {fake_gh}");
    req.quote = Some(format!("记住，禁止把 {fake_aws} 写进仓库"));
    req.refs = vec![MemoryRefInput {
        kind: RefKind::Url,
        value: ["https://", "admin:S3cr3tPassw0rd!", "@example.com/repo"].concat(),
    }];

    let (_, vid, _) = unwrap_written(store.remember(&req, 1_000).unwrap());
    let (title, body, reason): (String, String, String) = store
        .connection()
        .query_row(
            "SELECT title, body, reason FROM memory_versions WHERE id = ?1",
            [vid.as_str()],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .unwrap();
    assert!(!title.contains(&fake_gh));
    assert!(title.contains("[REDACTED:github_token]"));
    assert!(!body.contains(&fake_aws));
    assert!(body.contains("[REDACTED:aws_access_key]"));
    assert!(!reason.contains(&fake_gh));

    let ev_quote: String = store
        .connection()
        .query_row(
            "SELECT quote FROM memory_evidence WHERE version_id = ?1",
            [vid.as_str()],
            |r| r.get(0),
        )
        .unwrap();
    assert!(!ev_quote.contains(&fake_aws));
    assert!(ev_quote.contains("[REDACTED:aws_access_key]"));

    let ref_val: String = store
        .connection()
        .query_row(
            "SELECT value FROM memory_refs WHERE version_id = ?1",
            [vid.as_str()],
            |r| r.get(0),
        )
        .unwrap();
    assert!(!ref_val.contains("S3cr3tPassw0rd!"));
    assert!(ref_val.contains("[REDACTED:url_credentials]"));

    store.set_redactor_override(Some(RedactorConfig {
        regex_size_limit: 10,
        regex_dfa_size_limit: 10,
        ..RedactorConfig::default()
    }));
    let before_fail = capture_state(&store);
    let secret_req = base_project_req("p1", "Title", &format!("Top secret {fake_gh}"));
    let err = store.remember(&secret_req, 2_000).unwrap_err();
    assert!(matches!(err, StoreError::RedactionFailed(_)));
    let err_msg = err.to_string();
    assert!(err_msg.contains("redaction_failed"));
    assert!(!err_msg.contains(&fake_gh));
    assert_zero_writes(&store, &before_fail);
}

#[test]
fn input_limits_return_validation_failed_with_zero_writes() {
    let mut store = TruthStore::open_in_memory().unwrap();
    insert_project(&store, "p1");
    let before = capture_state(&store);

    let bad_title = base_project_req("p1", &"超".repeat(MAX_TITLE_CHARS + 1), "body");
    assert_eq!(
        store.remember(&bad_title, 1_000).unwrap(),
        RememberOutcome::ValidationFailed(ValidationFailure::Domain(DomainError::TitleTooLong {
            actual: MAX_TITLE_CHARS + 1,
            limit: MAX_TITLE_CHARS,
        }))
    );

    let bad_body = base_project_req("p1", "t", &"b".repeat(MAX_BODY_BYTES + 1));
    assert_eq!(
        store.remember(&bad_body, 1_000).unwrap(),
        RememberOutcome::ValidationFailed(ValidationFailure::Domain(DomainError::BodyTooLong {
            actual: MAX_BODY_BYTES + 1,
            limit: MAX_BODY_BYTES,
        }))
    );

    let mut bad_reason = base_project_req("p1", "t", "b");
    bad_reason.reason = "r".repeat(MAX_REASON_CHARS + 1);
    assert_eq!(
        store.remember(&bad_reason, 1_000).unwrap(),
        RememberOutcome::ValidationFailed(ValidationFailure::Domain(DomainError::ReasonTooLong {
            actual: MAX_REASON_CHARS + 1,
            limit: MAX_REASON_CHARS,
        }))
    );

    let mut bad_quote = base_project_req("p1", "t", "b");
    bad_quote.quote = Some("q".repeat(MAX_QUOTE_BYTES + 1));
    assert_eq!(
        store.remember(&bad_quote, 1_000).unwrap(),
        RememberOutcome::ValidationFailed(ValidationFailure::Domain(DomainError::QuoteTooLong {
            actual: MAX_QUOTE_BYTES + 1,
            limit: MAX_QUOTE_BYTES,
        }))
    );

    let mut bad_refs = base_project_req("p1", "t", "b");
    bad_refs.refs = (0..=MAX_REFS_COUNT)
        .map(|i| MemoryRefInput {
            kind: RefKind::Tag,
            value: format!("t{i}"),
        })
        .collect();
    assert_eq!(
        store.remember(&bad_refs, 1_000).unwrap(),
        RememberOutcome::ValidationFailed(ValidationFailure::Domain(DomainError::TooManyRefs {
            actual: MAX_REFS_COUNT + 1,
            limit: MAX_REFS_COUNT,
        }))
    );

    assert_zero_writes(&store, &before);
}

#[test]
fn bootstrap_query_and_render_end_to_end() {
    let mut store = TruthStore::open_in_memory().unwrap();
    insert_project(&store, "p1");
    insert_project(&store, "p2");

    let mut g_req = base_project_req("p1", "Global pinned", "Always keep commits clean");
    g_req.scope = Scope::Global;
    g_req.project_id = None;
    g_req.origin_project_id = Some(ProjectId::from_raw("p1"));
    let (mg, vg, _) = unwrap_written(store.remember(&g_req, 1_000).unwrap());
    approve_head(&mut store, &mg, &vg, 1_100);
    assert!(matches!(
        store.pin(&mg, None, 1_150).unwrap(),
        PinOutcome::Pinned { .. }
    ));

    let v_text = "记住，禁止直接修改生产数据库表结构。";
    insert_event(&store, "ev-b", "dk-b", AuthorKind::Human, v_text, &[]);
    let mut pv_req = base_project_req("p1", "EVIL TITLE DO NOT INJECT", v_text);
    pv_req.quote = Some(v_text.into());
    let (mpv, vpv, _) = unwrap_written(store.remember(&pv_req, 1_200).unwrap());
    assert!(matches!(
        store
            .apply_evidence_verification(
                &ApplyEvidenceVerificationRequest {
                    version_id: vpv,
                    ord: 0,
                    outcome: EvidenceMatchInput::Matched {
                        event_id: EventId::from_raw("ev-b"),
                    },
                },
                1_250
            )
            .unwrap(),
        VerifyEvidenceOutcome::Promoted { .. }
    ));

    let mut ho_req = base_project_req("p1", "HIDDEN HANDOFF TITLE", "HIDDEN HANDOFF BODY");
    ho_req.lifecycle = Lifecycle::Handoff;
    ho_req.git_branch = Some("feat/m1-core".into());
    let (mho, _, _) = unwrap_written(store.remember(&ho_req, 1_300).unwrap());

    let (mp2, vp2, _) = unwrap_written(
        store
            .remember(
                &base_project_req("p2", "Other project rule", "p2 body"),
                1_400,
            )
            .unwrap(),
    );
    approve_head(&mut store, &mp2, &vp2, 1_450);

    let cands_p1 = store
        .query_bootstrap_candidates(
            &BootstrapQuery {
                project_id: Some(ProjectId::from_raw("p1")),
            },
            2_000,
        )
        .unwrap();
    let rendered_p1 = render_bootstrap(&cands_p1, 800, 2_000);
    assert!(rendered_p1.contains(mg.as_str()));
    assert!(rendered_p1.contains(mpv.as_str()));
    assert!(rendered_p1.contains(v_text));
    assert!(!rendered_p1.contains("EVIL TITLE DO NOT INJECT"));
    assert!(rendered_p1.contains(mho.as_str()));
    assert!(rendered_p1.contains("branch=feat/m1-core"));
    assert!(rendered_p1.contains("date=1970-01-01"));
    assert!(!rendered_p1.contains("HIDDEN HANDOFF TITLE"));
    assert!(!rendered_p1.contains("HIDDEN HANDOFF BODY"));
    assert!(!rendered_p1.contains(mp2.as_str()));

    let cands_global = store
        .query_bootstrap_candidates(&BootstrapQuery { project_id: None }, 2_000)
        .unwrap();
    let rendered_global = render_bootstrap(&cands_global, 800, 2_000);
    assert!(rendered_global.contains(mg.as_str()));
    assert!(!rendered_global.contains(mpv.as_str()));
    assert!(!rendered_global.contains(mho.as_str()));
    assert!(!rendered_global.contains(mp2.as_str()));

    let cands_expired = store
        .query_bootstrap_candidates(
            &BootstrapQuery {
                project_id: Some(ProjectId::from_raw("p1")),
            },
            1_300 + HANDOFF_DEFAULT_TTL_MS,
        )
        .unwrap();
    assert!(!cands_expired.iter().any(|e| e.id == mho.as_str()));
}
