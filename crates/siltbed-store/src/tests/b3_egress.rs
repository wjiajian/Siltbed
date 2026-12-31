#![allow(clippy::too_many_lines)]

//! Store-layer tests for migration `0004_embedding_consent.sql`, centralized egress rules
//! (`egress.rs`), backup restore consent voiding, v1 vector store compatibility with `withheld`,
//! and `finish_purge` cleanup (`docs/MODULES_AND_ACCESS.md` §4.7).

use std::collections::BTreeSet;

use rusqlite::{Connection, OpenFlags, params};
use siltbed_core::api::human::HumanEmbeddingConsentSetRequest;
use siltbed_core::api::rpc::ReadProjectSelector;
use siltbed_core::hash::sha256;
use siltbed_core::ids::{EventId, MemoryId, ProjectId};
use siltbed_core::ingest::{NormalizedEvent, SourceCursor};
use siltbed_core::model::{AuthorKind, Category, Lifecycle, Scope, Stance, TranscriptRole};
use siltbed_core::paths::SiltbedPaths;
use siltbed_core::recall::RecallProjectFilter;
use siltbed_core::trust::WriteActor;
use tempfile::TempDir;

use crate::backup::verify_backup_file;
use crate::truth::{configure_connection, open_connection};
use crate::{
    BackupOutcome, DocumentGroupItem, EgressDecision, EgressGrant, EnsureProjectOutcome,
    EntityVectors, IndexStore, IngestBatch, PartVector, ProjectIdentity, PurgePlanOutcome,
    PurgeTarget, QueryProjectCheck, RememberOutcome, RememberRequest, STORE_SCHEMA_VERSION,
    SessionInput, TruthStore, VectorEntity, VectorStore, WithholdReason, authorize_document_group,
    authorize_query_batch, check_entity_egress_in_truth, compute_egress_scope_stats, create_backup,
    finish_purge, list_backups, restore_backup,
};

fn make_temp_paths(prefix: &str) -> (TempDir, SiltbedPaths) {
    let dir = tempfile::Builder::new()
        .prefix(prefix)
        .tempdir_in("/tmp")
        .unwrap();
    let paths = SiltbedPaths::from_root(dir.path().join("s"));
    (dir, paths)
}

fn spec_id_a() -> String {
    "a".repeat(64)
}

fn spec_id_b() -> String {
    "b".repeat(64)
}

fn dump_tables(conn: &Connection, tables: &[&str]) -> Vec<(String, Vec<Vec<String>>)> {
    let mut out = Vec::new();
    for &table in tables {
        let mut stmt = conn
            .prepare(&format!("SELECT * FROM {table} ORDER BY 1"))
            .unwrap();
        let col_count = stmt.column_count();
        let rows = stmt
            .query_map([], |r| {
                let mut vals = Vec::with_capacity(col_count);
                for i in 0..col_count {
                    vals.push(format!("{:?}", r.get_ref(i).unwrap()));
                }
                Ok(vals)
            })
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
        out.push((table.to_owned(), rows));
    }
    out
}

fn create_store_at_version(paths: &SiltbedPaths, target_version: u32) {
    std::fs::create_dir_all(paths.root()).unwrap();
    let conn = open_connection(
        paths.store_db(),
        OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_CREATE,
    )
    .unwrap();
    configure_connection(&conn).unwrap();
    let migrations: [&str; 3] = [
        include_str!("../../migrations/0001_init.sql"),
        include_str!("../../migrations/0002_memory_imports.sql"),
        include_str!("../../migrations/0003_access_policy.sql"),
    ];
    for sql in migrations.iter().take(target_version as usize) {
        conn.execute_batch(sql).unwrap();
    }
    let hmac = [7u8; 32];
    let hash32 = [9u8; 32];
    conn.execute(
        "INSERT INTO meta(key, value) VALUES
            ('store_id', 'store-mig-test'),
            ('store_epoch', 1),
            ('device_id', 'dev-mig-test'),
            ('tombstone_hmac_key', ?1),
            ('tombstone_count', 0)",
        params![hmac.as_slice()],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO projects(id, name, kind, no_egress, allow_l1_sync, created_at)
         VALUES ('p-old', 'old-proj', 'repo', 0, 0, 1000),
                ('p-priv', 'priv-proj', 'dir', 1, 0, 1001)",
        [],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO project_aliases(kind, value, project_id)
         VALUES ('cwd', '/work/old-proj', 'p-old'),
                ('git_remote', 'github.com/org/old-proj', 'p-old'),
                ('cwd', '/work/priv-proj', 'p-priv')",
        [],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO sources(id, provider, locator, fingerprint, cursor, parser_version, author_rule_version, last_ok_at)
         VALUES (1, 'claude_code', '/fake/s1.jsonl', 'fp1234', '{\"byte_offset\":42}', 1, 1, 2000)",
        [],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO sessions(id, provider, native_session_id, project_id, title, cwd, started_at, last_event_at)
         VALUES ('sess-1', 'claude_code', 'nat-1', 'p-old', 'Migration Session', '/work/old-proj', 2000, 2500)",
        [],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO events(id, provider, dedupe_key, role, author_kind, author_basis, origin_kind, text, vendor_meta, content_hash, occurred_at, recorded_at)
         VALUES ('ev-1', 'claude_code', 'dk-1', 'user', 'human', 'test', 'direct', 'Remember to keep WAL checkpoints tidy.', '{}', ?1, 2100, 2105)",
        params![hash32.as_slice()],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO session_events(session_id, event_id, ordinal, source_id, parser_version, author_rule_version, redactor_version)
         VALUES ('sess-1', 'ev-1', 0, 1, 1, 1, 12)",
        [],
    )
    .unwrap();
    conn.execute_batch("BEGIN IMMEDIATE;").unwrap();
    conn.execute(
        "INSERT INTO memories(id, scope, project_id, lifecycle, topic_key, head_version_id, head_state, effective_version_id, effective_basis, created_at)
         VALUES ('mem-1', 'project', 'p-old', 'durable', 'wal-policy', 'ver-1', 'active', 'ver-1', 'human_approved', 3000)",
        [],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO memory_versions(id, memory_id, origin_project_id, category, stance, title, body, reason, author_kind, provider, native_session_id, device_id, confidence, recorded_at, redactor_version, content_hash, dedupe_hash)
         VALUES ('ver-1', 'mem-1', 'p-old', 'decision', 'affirmed', 'WAL policy', 'Use WAL mode with TRUNCATE checkpoints.', 'user requested', 'human', 'claude_code', 'nat-1', 'dev-mig-test', 1.0, 3000, 12, ?1, ?1)",
        params![hash32.as_slice()],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO memory_evidence(version_id, ord, quote, event_id, source_state, evidence_stamp, span_start, span_end, gate_version, checked_at)
         VALUES ('ver-1', 0, 'Remember to keep WAL checkpoints tidy.', 'ev-1', 'matched', ?1, 0, 38, 1, 3001)",
        params![hash32.as_slice()],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO memory_refs(version_id, kind, value)
         VALUES ('ver-1', 'file', 'crates/siltbed-store/src/truth.rs')",
        [],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO memory_reviews(id, memory_id, version_id, action, actor, content_hash, reason, recorded_at)
         VALUES ('rev-1', 'mem-1', 'ver-1', 'approve', 'human', ?1, 'looks good', 3002)",
        params![hash32.as_slice()],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO change_log(entity, entity_id, op, nonce)
         VALUES ('event', 'ev-1', 'upsert', X'0102030405060708090a0b0c0d0e0f10'),
                ('memory', 'mem-1', 'upsert', X'1112131415161718191a1b1c1d1e1f20')",
        [],
    )
    .unwrap();
    if target_version >= 2 {
        conn.execute(
            "INSERT INTO memory_imports(source, locator_hmac, content_hmac, memory_id, updated_at)
             VALUES ('claude_memory', ?1, ?1, 'mem-1', 3500)",
            params![hash32.as_slice()],
        )
        .unwrap();
    }
    if target_version >= 3 {
        conn.execute(
            "UPDATE access_policy SET agent_mode = 'write_only', require_terminal = 1, updated_at = 4000 WHERE singleton = 1",
            [],
        )
        .unwrap();
    }
    conn.execute_batch("COMMIT;").unwrap();
    conn.pragma_update(None, "user_version", target_version)
        .unwrap();
}

#[test]
fn upgrade_from_v1_v2_v3_to_v4_preserves_rows_and_starts_without_consent() {
    for from_ver in [1u32, 2, 3] {
        let (_tmp, paths) = make_temp_paths(&format!("sbe4v{from_ver}"));
        create_store_at_version(&paths, from_ver);

        let mut tables = vec![
            "meta",
            "projects",
            "project_aliases",
            "sources",
            "sessions",
            "events",
            "session_events",
            "memories",
            "memory_versions",
            "memory_evidence",
            "memory_refs",
            "memory_reviews",
            "change_log",
        ];
        if from_ver >= 2 {
            tables.push("memory_imports");
        }
        if from_ver >= 3 {
            tables.push("access_policy");
        }

        let before = {
            let ro = TruthStore::open_read_only(&paths.store_db()).unwrap();
            assert_eq!(ro.schema_version().unwrap(), from_ver);
            let consent = ro.embedding_consent().unwrap();
            assert_eq!(consent.active, None);
            assert_eq!(consent.revision, 0);
            dump_tables(ro.connection(), &tables)
        };

        let upgraded = TruthStore::open_or_init_at(&paths, 1_700_000_000_000).unwrap();
        assert_eq!(upgraded.schema_version().unwrap(), STORE_SCHEMA_VERSION);
        assert_eq!(STORE_SCHEMA_VERSION, 6);
        assert_eq!(
            dump_tables(upgraded.connection(), &tables),
            before,
            "all rows across every table must remain identical after v{from_ver} -> v4 migration"
        );

        let consent = upgraded.embedding_consent().unwrap();
        assert_eq!(consent.active, None);
        assert_eq!(consent.revision, 0);
        assert!(EgressGrant::load_from_truth(&upgraded, &spec_id_a()).is_none());

        let backups = list_backups(&paths).unwrap();
        assert_eq!(backups.len(), 1);
        let verified = verify_backup_file(&backups[0].path, None, Some(from_ver)).unwrap();
        assert_eq!(verified.schema_version, from_ver);
    }
}

#[test]
fn restore_backup_voids_consent_and_advances_revision_including_corrupt_current() {
    let (_tmp, paths) = make_temp_paths("sbe4rst");
    let mut store = TruthStore::open_or_init_at(&paths, 1_000).unwrap();

    let EnsureProjectOutcome::Resolved(proj) = store
        .ensure_project(
            &ProjectIdentity {
                cwd: Some("/work/alpha".into()),
                ..ProjectIdentity::default()
            },
            1_000,
        )
        .unwrap()
    else {
        panic!("expected resolved project");
    };

    // Grant consent (revision = 1), take backup containing active consent.
    let c1 = store
        .set_embedding_consent(
            &HumanEmbeddingConsentSetRequest {
                spec_id: spec_id_a(),
                endpoint: "https://api.example.com/v1".into(),
                model: "embed-1".into(),
                project_ids: vec![proj.project_id.clone()],
                include_events: true,
                expected_revision: None,
            },
            2_000,
        )
        .unwrap();
    assert_eq!(c1.revision, 1);

    let BackupOutcome::Created(backup_info) =
        create_backup(&store, &paths, 1_700_000_001_000).unwrap()
    else {
        panic!("expected created backup");
    };

    // Advance current store revision further: revoke (rev=2), grant (rev=3).
    let r2 = store.revoke_embedding_consent(3_000).unwrap();
    assert_eq!(r2.revision, 2);
    let c3 = store
        .set_embedding_consent(
            &HumanEmbeddingConsentSetRequest {
                spec_id: spec_id_a(),
                endpoint: "https://api.example.com/v1".into(),
                model: "embed-1".into(),
                project_ids: vec![proj.project_id.clone()],
                include_events: false,
                expected_revision: None,
            },
            4_000,
        )
        .unwrap();
    assert_eq!(c3.revision, 3);
    drop(store);

    // Restore backup (backup rev=1, current rev=3 -> new rev=4, consent voided!).
    let _rep = restore_backup(&paths, &backup_info.path, 1_700_000_002_000).unwrap();
    let restored = TruthStore::open_or_init_at(&paths, 1_700_000_002_500).unwrap();
    let state = restored.embedding_consent().unwrap();
    assert_eq!(state.active, None);
    assert_eq!(state.revision, 4);
    assert!(EgressGrant::load_from_truth(&restored, &spec_id_a()).is_none());

    // Corrupt current store's embedding_consent row: restore must still succeed and void consent.
    restored
        .connection()
        .execute("DELETE FROM embedding_consent", [])
        .unwrap();
    drop(restored);

    let _rep2 = restore_backup(&paths, &backup_info.path, 1_700_000_003_000).unwrap();
    let restored2 = TruthStore::open_or_init_at(&paths, 1_700_000_003_500).unwrap();
    let state2 = restored2.embedding_consent().unwrap();
    assert_eq!(state2.active, None);
    assert_eq!(state2.revision, 2); // max(backup=1, corrupt_current=0) + 1
}

#[test]
fn existing_v1_vector_store_without_withheld_table_preserves_vectors_on_open() {
    let (_tmp, paths) = make_temp_paths("sbe4v1vec");
    let mut truth = TruthStore::open_or_init_at(&paths, 1_000).unwrap();
    let identity = truth.identity().unwrap();

    let EnsureProjectOutcome::Resolved(proj) = truth
        .ensure_project(
            &ProjectIdentity {
                cwd: Some("/work/v1keep".into()),
                ..ProjectIdentity::default()
            },
            1_000,
        )
        .unwrap()
    else {
        panic!("expected project");
    };
    let RememberOutcome::Written { state: mem, .. } = truth
        .remember(
            &RememberRequest {
                actor: WriteActor::Human,
                scope: Scope::Project,
                project_id: Some(proj.project_id.clone()),
                origin_project_id: Some(proj.project_id.clone()),
                lifecycle: Lifecycle::Durable,
                topic_key: None,
                memory_id: None,
                expected_version: None,
                supersedes_memory_id: None,
                supersede_decision: None,
                category: Category::Fact,
                stance: Stance::Affirmed,
                title: "Precomputed title".into(),
                body: "Precomputed body".into(),
                reason: "keep me".into(),
                quote: None,
                unverified_quote: None,
                refs: vec![],
                provider: Some("cli".into()),
                native_session_id: None,
                git_branch: None,
                confidence: 1.0,
                valid_from: None,
                valid_to: None,
                expires_at: None,
                idempotency_key: None,
                allow_global_policy_override: false,
            },
            2_000,
        )
        .unwrap()
    else {
        panic!("expected written memory");
    };

    let spec = spec_id_a();
    let mut vs = VectorStore::open(&paths, &identity, &spec, 4).unwrap();
    vs.catch_up(&truth, 3_000).unwrap();
    let batch = vs.pending_texts(&truth, 10, 10_000).unwrap();
    assert_eq!(batch.len(), 1);
    let text_hash = sha256(batch[0].chunks[0].text.trim().as_bytes());
    let done = vec![EntityVectors {
        entity: VectorEntity::Memory(mem.memory_id.clone()),
        texts_hash: batch[0].texts_hash,
        parts: vec![PartVector {
            version_id: mem.version_id.as_str().to_owned(),
            chunk_no: 0,
            part_no: 0,
            text_hash,
            vector: vec![1.0, 0.0, 0.0, 0.0],
        }],
    }];
    vs.commit(&truth, done).unwrap();

    // Simulate a legacy v1 vector store file on disk that pre-dates the `withheld` table.
    vs.connection().execute("DROP TABLE withheld", []).unwrap();
    drop(vs);

    // Reopening must add `withheld` in place without discarding or recomputing existing vectors.
    let mut reopened = VectorStore::open(&paths, &identity, &spec, 4).unwrap();
    reopened.catch_up(&truth, 4_000).unwrap();
    let progress = reopened.progress().unwrap();
    assert_eq!(progress.vectors_stored, 1);
    assert_eq!(progress.entities_stored, 1);
    assert_eq!(progress.pending_memories, 0);
    assert_eq!(progress.withheld_unapproved, 0);
    assert_eq!(progress.withheld_secret, 0);
    assert!(reopened.vector_of_text(&text_hash).unwrap().is_some());
}

#[test]
fn finish_purge_cleans_withheld_rows_and_removes_other_vector_stores() {
    let (_tmp, paths) = make_temp_paths("sbe4prg");
    let mut truth = TruthStore::open_or_init_at(&paths, 1_000).unwrap();
    let identity = truth.identity().unwrap();
    let (mut index, _) = IndexStore::open(&paths, &identity).unwrap();

    let EnsureProjectOutcome::Resolved(proj) = truth
        .ensure_project(
            &ProjectIdentity {
                cwd: Some("/work/purge-withheld".into()),
                ..ProjectIdentity::default()
            },
            1_000,
        )
        .unwrap()
    else {
        panic!("expected project");
    };
    let RememberOutcome::Written { state: mem, .. } = truth
        .remember(
            &RememberRequest {
                actor: WriteActor::Human,
                scope: Scope::Project,
                project_id: Some(proj.project_id.clone()),
                origin_project_id: Some(proj.project_id.clone()),
                lifecycle: Lifecycle::Durable,
                topic_key: None,
                memory_id: None,
                expected_version: None,
                supersedes_memory_id: None,
                supersede_decision: None,
                category: Category::Fact,
                stance: Stance::Affirmed,
                title: "Secret memory".into(),
                body: "Body to purge".into(),
                reason: "test".into(),
                quote: None,
                unverified_quote: None,
                refs: vec![],
                provider: Some("cli".into()),
                native_session_id: None,
                git_branch: None,
                confidence: 1.0,
                valid_from: None,
                valid_to: None,
                expires_at: None,
                idempotency_key: None,
                allow_global_policy_override: false,
            },
            2_000,
        )
        .unwrap()
    else {
        panic!("expected memory");
    };

    let spec_active = spec_id_a();
    let spec_other = spec_id_b();
    let mut vs = VectorStore::open(&paths, &identity, &spec_active, 4).unwrap();
    let other_vs = VectorStore::open(&paths, &identity, &spec_other, 4).unwrap();
    drop(other_vs);

    vs.catch_up(&truth, 3_000).unwrap();
    vs.mark_withheld(
        &truth,
        &[(
            VectorEntity::Memory(mem.memory_id.clone()),
            WithholdReason::Unapproved,
        )],
    )
    .unwrap();
    assert_eq!(vs.progress().unwrap().withheld_unapproved, 1);

    let target = PurgeTarget::Memory(mem.memory_id.clone());
    let PurgePlanOutcome::Planned(plan) = truth.plan_purge(&target).unwrap() else {
        panic!("expected purge plan");
    };
    truth
        .purge_planned(&target, &plan.plan_token, 4_000)
        .unwrap();

    let mut vec_opt = Some(vs);
    let report = finish_purge(&mut truth, &mut index, &mut vec_opt, &paths, 5_000).unwrap();
    assert!(report.complete);
    let cleaned_vs = vec_opt.as_ref().unwrap();
    assert_eq!(cleaned_vs.progress().unwrap().withheld_unapproved, 0);
    assert!(
        !paths
            .vectors_dir()
            .join(format!("{spec_other}.db"))
            .exists(),
        "other vector store must be removed on finish_purge"
    );

    // Search raw bytes of the vector DB file for the purged memory ID: zero residue.
    drop(vec_opt);
    let db_bytes = std::fs::read(paths.vectors_dir().join(format!("{spec_active}.db"))).unwrap();
    let needle = mem.memory_id.as_str().as_bytes();
    assert!(
        !db_bytes.windows(needle.len()).any(|w| w == needle),
        "purged memory id must not remain in withheld/vectors raw bytes"
    );
}

#[test]
#[allow(clippy::too_many_lines)]
fn egress_rules_and_query_authorization_enforce_all_boundaries() {
    let (_tmp, paths) = make_temp_paths("sbe4rules");
    let mut truth = TruthStore::open_or_init_at(&paths, 1_000).unwrap();

    // Create projects: allowed, denied, no_egress, unsorted, old_merged_into_allowed.
    let mk_proj = |store: &mut TruthStore, path: &str| -> ProjectId {
        match store
            .ensure_project(
                &ProjectIdentity {
                    cwd: Some(path.into()),
                    ..ProjectIdentity::default()
                },
                1_000,
            )
            .unwrap()
        {
            EnsureProjectOutcome::Resolved(r) => r.project_id,
            EnsureProjectOutcome::InvalidIdentity => panic!("invalid"),
        }
    };
    let p_allowed = mk_proj(&mut truth, "/work/allowed");
    let p_denied = mk_proj(&mut truth, "/work/denied");
    let p_no_egress = mk_proj(&mut truth, "/work/no-egress");
    let p_old_merged = mk_proj(&mut truth, "/work/old-merged");

    truth
        .connection()
        .execute(
            "UPDATE projects SET no_egress = 1 WHERE id = ?1",
            [p_no_egress.as_str()],
        )
        .unwrap();
    truth
        .connection()
        .execute(
            "UPDATE projects SET merged_into = ?1 WHERE id = ?2",
            params![p_allowed.as_str(), p_old_merged.as_str()],
        )
        .unwrap();
    truth
        .connection()
        .execute(
            "INSERT INTO projects(id, name, kind, no_egress, allow_l1_sync, created_at)
             VALUES ('p-unsorted', 'Unsorted', 'unsorted', 1, 0, 1000)",
            [],
        )
        .unwrap();
    let p_unsorted = ProjectId::from_raw("p-unsorted");

    // Grant consent for `p_allowed` ONLY (with `include_events = true`).
    let consent = truth
        .set_embedding_consent(
            &HumanEmbeddingConsentSetRequest {
                spec_id: spec_id_a(),
                endpoint: "https://api.example.com/v1".into(),
                model: "embed-1".into(),
                project_ids: vec![p_allowed.clone()],
                include_events: true,
                expected_revision: None,
            },
            2_000,
        )
        .unwrap();

    // Helper to write a memory.
    let mk_mem = |store: &mut TruthStore,
                  scope: Scope,
                  project_id: Option<ProjectId>,
                  origin: Option<ProjectId>,
                  title: &str,
                  body: &str|
     -> MemoryId {
        match store
            .remember(
                &RememberRequest {
                    actor: WriteActor::Human,
                    scope,
                    project_id,
                    origin_project_id: origin,
                    lifecycle: Lifecycle::Durable,
                    topic_key: None,
                    memory_id: None,
                    expected_version: None,
                    supersedes_memory_id: None,
                    supersede_decision: None,
                    category: Category::Fact,
                    stance: Stance::Affirmed,
                    title: title.into(),
                    body: body.into(),
                    reason: "test".into(),
                    quote: None,
                    unverified_quote: None,
                    refs: vec![],
                    provider: Some("cli".into()),
                    native_session_id: None,
                    git_branch: None,
                    confidence: 1.0,
                    valid_from: None,
                    valid_to: None,
                    expires_at: None,
                    idempotency_key: None,
                    allow_global_policy_override: false,
                },
                3_000,
            )
            .unwrap()
        {
            RememberOutcome::Written { state, .. } => state.memory_id,
            other => panic!("unexpected remember outcome: {other:?}"),
        }
    };

    let m_ok = mk_mem(
        &mut truth,
        Scope::Project,
        Some(p_allowed.clone()),
        Some(p_allowed.clone()),
        "Allowed memory",
        "Safe architecture note",
    );
    let m_denied = mk_mem(
        &mut truth,
        Scope::Project,
        Some(p_denied.clone()),
        Some(p_denied.clone()),
        "Denied memory",
        "Must stay local",
    );
    let m_no_egress = mk_mem(
        &mut truth,
        Scope::Project,
        Some(p_no_egress.clone()),
        Some(p_no_egress.clone()),
        "No egress memory",
        "Private",
    );
    let m_unsorted = mk_mem(
        &mut truth,
        Scope::Project,
        Some(p_unsorted.clone()),
        Some(p_unsorted.clone()),
        "Unsorted memory",
        "Unsorted",
    );
    let m_old_merged = mk_mem(
        &mut truth,
        Scope::Project,
        Some(p_old_merged.clone()),
        Some(p_old_merged.clone()),
        "Old merged memory",
        "Old project merged into allowed",
    );
    let m_global_ok = mk_mem(
        &mut truth,
        Scope::Global,
        None,
        Some(p_allowed.clone()),
        "Global allowed",
        "Global preference from allowed",
    );
    let m_global_unknown_origin = mk_mem(
        &mut truth,
        Scope::Global,
        None,
        None,
        "Global unknown origin",
        "No origin project",
    );

    // Memory with a secret injected directly into `memory_versions.body` (simulating legacy pre-v12 row).
    let m_secret = mk_mem(
        &mut truth,
        Scope::Project,
        Some(p_allowed.clone()),
        Some(p_allowed.clone()),
        "Legacy secret mem",
        "Placeholder body",
    );
    let fabricated_secret = ["sk-", "demo-key-", "Z9x8C7v6B5n4M3q2W1e0R9t8Y7u6"].concat();
    truth
        .connection()
        .execute("DROP TRIGGER memory_versions_immutable", [])
        .unwrap();
    truth
        .connection()
        .execute(
            "UPDATE memory_versions SET body = ?1 WHERE memory_id = ?2",
            params![
                format!("use {fabricated_secret} in prod"),
                m_secret.as_str()
            ],
        )
        .unwrap();

    // Events: one in allowed project, one shared across allowed + denied projects.
    let ingest = |store: &mut TruthStore,
                  pid: &ProjectId,
                  sid: &str,
                  cwd: &str,
                  dedupe: &str,
                  text: &str|
     -> EventId {
        let rep = store
            .ingest_batch(
                &IngestBatch {
                    provider: "claude_code".into(),
                    locator: format!("/fake/{sid}.jsonl"),
                    expected_cursor: None,
                    next_cursor: SourceCursor {
                        byte_offset: 10,
                        item: 0,
                    },
                    fingerprint: Some("0123456789abcdef".into()),
                    parser_version: 1,
                    author_rule_version: 1,
                    file: None,
                    reread: false,
                    sessions: vec![SessionInput {
                        native_session_id: sid.into(),
                        project_id: Some(pid.clone()),
                        parent_native_session_id: None,
                        parent_from_t3: false,
                        title: None,
                        cwd: Some(cwd.into()),
                        vendor_meta: None,
                        started_at: Some(4_000),
                        last_event_at: Some(4_000),
                    }],
                    events: vec![NormalizedEvent {
                        provider: "claude_code".into(),
                        native_session_id: sid.into(),
                        dedupe_key: dedupe.into(),
                        native_event_id: None,
                        ordinal: 0,
                        role: TranscriptRole::User,
                        author_kind: AuthorKind::Human,
                        author_basis: "test".into(),
                        author_rule_version: 1,
                        origin_kind: siltbed_core::model::OriginKind::Direct,
                        text: text.into(),
                        quoted_spans: vec![],
                        t3_quoted_spans: vec![],
                        actions: vec![],
                        vendor_meta: serde_json::json!({}),
                        parser_version: 1,
                        occurred_at: Some(4_000),
                    }],
                    issues: vec![],
                },
                4_000,
            )
            .unwrap();
        match rep {
            crate::IngestOutcome::Applied(r) => r.affected_event_ids[0].clone(),
            other => panic!("unexpected ingest outcome: {other:?}"),
        }
    };

    let ev_allowed = ingest(
        &mut truth,
        &p_allowed,
        "s-a",
        "/work/allowed",
        "k-a",
        "Allowed conversation",
    );
    let ev_shared = ingest(
        &mut truth,
        &p_allowed,
        "s-sh1",
        "/work/allowed",
        "k-sh",
        "Shared across two projects",
    );
    let _ev_shared_2 = ingest(
        &mut truth,
        &p_denied,
        "s-sh2",
        "/work/denied",
        "k-sh",
        "Shared across two projects",
    );

    // Memory in `p_allowed` whose evidence points to an event in `p_denied`.
    let ev_denied = ingest(
        &mut truth,
        &p_denied,
        "s-d",
        "/work/denied",
        "k-d",
        "Denied conversation text",
    );
    let m_bad_evidence = mk_mem(
        &mut truth,
        Scope::Project,
        Some(p_allowed.clone()),
        Some(p_allowed.clone()),
        "Allowed mem with denied evidence",
        "Derived from denied project",
    );
    let bad_ev_vid: String = truth
        .connection()
        .query_row(
            "SELECT head_version_id FROM memories WHERE id = ?1",
            [m_bad_evidence.as_str()],
            |r| r.get(0),
        )
        .unwrap();
    truth
        .connection()
        .execute(
            "INSERT INTO memory_evidence(version_id, ord, quote, event_id, source_state)
             VALUES (?1, 0, 'Denied conversation text', ?2, 'pending')",
            params![bad_ev_vid, ev_denied.as_str()],
        )
        .unwrap();

    // Verify every single entity decision via `check_entity_egress_in_truth`.
    assert!(matches!(
        check_entity_egress_in_truth(
            &truth,
            &spec_id_a(),
            consent.revision,
            &VectorEntity::Memory(m_ok)
        ),
        Ok(EgressDecision::Allow(_))
    ));
    assert!(matches!(
        check_entity_egress_in_truth(
            &truth,
            &spec_id_a(),
            consent.revision,
            &VectorEntity::Memory(m_global_ok)
        ),
        Ok(EgressDecision::Allow(_))
    ));
    assert!(matches!(
        check_entity_egress_in_truth(
            &truth,
            &spec_id_a(),
            consent.revision,
            &VectorEntity::Event(ev_allowed)
        ),
        Ok(EgressDecision::Allow(_))
    ));
    for blocked in [
        VectorEntity::Memory(m_denied),
        VectorEntity::Memory(m_no_egress),
        VectorEntity::Memory(m_unsorted),
        VectorEntity::Memory(m_old_merged),
        VectorEntity::Memory(m_global_unknown_origin),
        VectorEntity::Memory(m_bad_evidence),
        VectorEntity::Event(ev_shared),
        VectorEntity::Event(ev_denied),
    ] {
        assert!(
            matches!(
                check_entity_egress_in_truth(&truth, &spec_id_a(), consent.revision, &blocked),
                Ok(EgressDecision::Withhold(WithholdReason::Unapproved))
            ),
            "expected Unapproved for {blocked:?}"
        );
    }
    assert!(matches!(
        check_entity_egress_in_truth(
            &truth,
            &spec_id_a(),
            consent.revision,
            &VectorEntity::Memory(m_secret)
        ),
        Ok(EgressDecision::Withhold(WithholdReason::Secret))
    ));

    // Preview stats must agree with the exact same egress rules!
    let stats = compute_egress_scope_stats(
        &truth,
        &BTreeSet::from([p_allowed.as_str().to_owned()]),
        true,
    )
    .unwrap();
    assert_eq!(stats.memories, 2); // m_ok + m_global_ok
    assert_eq!(stats.events, 1); // ev_allowed
    assert_eq!(stats.withheld_secret, 1); // m_secret
    assert_eq!(stats.withheld_unapproved, 8); // 6 blocked memories + 2 blocked events

    // Query authorization checks:
    let allowed_id = ProjectIdentity {
        cwd: Some("/work/allowed".into()),
        ..ProjectIdentity::default()
    };
    let denied_id = ProjectIdentity {
        cwd: Some("/work/denied".into()),
        ..ProjectIdentity::default()
    };
    let unknown_id = ProjectIdentity {
        cwd: Some("/work/never-registered".into()),
        ..ProjectIdentity::default()
    };

    // Allowed caller + Current + clean query -> Some
    assert!(
        authorize_query_batch(
            &truth,
            &spec_id_a(),
            &QueryProjectCheck::Agent {
                selector: ReadProjectSelector::Current,
                target_identity: allowed_id.clone(),
                caller: Some(allowed_id.clone()),
            },
            &["sqlite durability".into()],
        )
        .is_some()
    );
    // Missing caller (legacy client) -> None even when target_identity is allowed
    assert!(
        authorize_query_batch(
            &truth,
            &spec_id_a(),
            &QueryProjectCheck::Agent {
                selector: ReadProjectSelector::Current,
                target_identity: allowed_id.clone(),
                caller: None,
            },
            &["sqlite durability".into()],
        )
        .is_none()
    );
    // Allowed caller + denied target project -> None
    assert!(
        authorize_query_batch(
            &truth,
            &spec_id_a(),
            &QueryProjectCheck::Agent {
                selector: ReadProjectSelector::Id(p_denied.clone()),
                target_identity: allowed_id.clone(),
                caller: Some(allowed_id.clone()),
            },
            &["sqlite durability".into()],
        )
        .is_none()
    );
    // Denied caller + allowed target project (by ID or by path) -> None
    assert!(
        authorize_query_batch(
            &truth,
            &spec_id_a(),
            &QueryProjectCheck::Agent {
                selector: ReadProjectSelector::Id(p_allowed.clone()),
                target_identity: denied_id.clone(),
                caller: Some(denied_id.clone()),
            },
            &["sqlite durability".into()],
        )
        .is_none()
    );
    assert!(
        authorize_query_batch(
            &truth,
            &spec_id_a(),
            &QueryProjectCheck::Agent {
                selector: ReadProjectSelector::Current,
                target_identity: allowed_id.clone(),
                caller: Some(denied_id.clone()),
            },
            &["sqlite durability".into()],
        )
        .is_none()
    );
    // Unknown caller -> None
    assert!(
        authorize_query_batch(
            &truth,
            &spec_id_a(),
            &QueryProjectCheck::Agent {
                selector: ReadProjectSelector::Current,
                target_identity: unknown_id.clone(),
                caller: Some(unknown_id),
            },
            &["sqlite durability".into()],
        )
        .is_none()
    );
    // Human CLI: missing caller -> None even with `Only(p_allowed)`; allowed caller enables
    // `All`, `GlobalOnly`, and `Only(p_allowed)`, while `Only(p_denied)` and denied caller fail.
    assert!(
        authorize_query_batch(
            &truth,
            &spec_id_a(),
            &QueryProjectCheck::Human {
                filter: RecallProjectFilter::Only(p_allowed.clone()),
                caller: None,
            },
            &["sqlite".into()],
        )
        .is_none()
    );
    assert!(
        authorize_query_batch(
            &truth,
            &spec_id_a(),
            &QueryProjectCheck::Human {
                filter: RecallProjectFilter::All,
                caller: Some(allowed_id.clone()),
            },
            &["sqlite".into()],
        )
        .is_some()
    );
    assert!(
        authorize_query_batch(
            &truth,
            &spec_id_a(),
            &QueryProjectCheck::Human {
                filter: RecallProjectFilter::GlobalOnly,
                caller: Some(allowed_id.clone()),
            },
            &["sqlite".into()],
        )
        .is_some()
    );
    assert!(
        authorize_query_batch(
            &truth,
            &spec_id_a(),
            &QueryProjectCheck::Human {
                filter: RecallProjectFilter::Only(p_allowed.clone()),
                caller: Some(allowed_id.clone()),
            },
            &["sqlite".into()],
        )
        .is_some()
    );
    assert!(
        authorize_query_batch(
            &truth,
            &spec_id_a(),
            &QueryProjectCheck::Human {
                filter: RecallProjectFilter::Only(p_allowed.clone()),
                caller: Some(denied_id),
            },
            &["sqlite".into()],
        )
        .is_none()
    );
    assert!(
        authorize_query_batch(
            &truth,
            &spec_id_a(),
            &QueryProjectCheck::Human {
                filter: RecallProjectFilter::Only(p_denied),
                caller: Some(allowed_id.clone()),
            },
            &["sqlite".into()],
        )
        .is_none()
    );
    // Secret in ANY query blocks the whole batch!
    assert!(
        authorize_query_batch(
            &truth,
            &spec_id_a(),
            &QueryProjectCheck::Agent {
                selector: ReadProjectSelector::Current,
                target_identity: allowed_id.clone(),
                caller: Some(allowed_id.clone()),
            },
            &["safe query".into(), format!("key {fabricated_secret}")],
        )
        .is_none()
    );
    // Wrong spec_id -> None
    assert!(
        authorize_query_batch(
            &truth,
            &spec_id_b(),
            &QueryProjectCheck::Human {
                filter: RecallProjectFilter::Only(p_allowed),
                caller: Some(allowed_id),
            },
            &["sqlite".into()],
        )
        .is_none()
    );
}

#[test]
fn merged_project_raw_id_is_checked_across_exact_borrowed_ancestor_and_multi_alias_matches() {
    let (_tmp, paths) = make_temp_paths("sbe4mrg");
    let mut truth = TruthStore::open_or_init_at(&paths, 1_000).unwrap();

    // Canonical repo project `p_allowed` (allowed)
    let EnsureProjectOutcome::Resolved(r_allowed) = truth
        .ensure_project(
            &ProjectIdentity {
                cwd: Some("/work/main-repo".into()),
                git_remote: Some("https://github.com/org/main-repo.git".into()),
                ..ProjectIdentity::default()
            },
            1_000,
        )
        .unwrap()
    else {
        panic!("expected project");
    };
    let p_allowed = r_allowed.project_id;

    // Old project `p_old_unlisted` merged into `p_allowed` (not in allowlist, owns `cwd` + `t3_workspace`)
    let EnsureProjectOutcome::Resolved(r_old_unlisted) = truth
        .ensure_project(
            &ProjectIdentity {
                cwd: Some("/work/old-unlisted".into()),
                t3_workspace: Some("/work/old-borrowed".into()),
                ..ProjectIdentity::default()
            },
            1_000,
        )
        .unwrap()
    else {
        panic!("expected project");
    };
    let p_old_unlisted = r_old_unlisted.project_id;

    // Old project `p_old_no_egress` merged into `p_allowed` (`no_egress = 1`)
    let EnsureProjectOutcome::Resolved(r_old_no_egress) = truth
        .ensure_project(
            &ProjectIdentity {
                cwd: Some("/work/old-no-egress".into()),
                ..ProjectIdentity::default()
            },
            1_000,
        )
        .unwrap()
    else {
        panic!("expected project");
    };
    let p_old_no_egress = r_old_no_egress.project_id;

    truth
        .connection()
        .execute(
            "UPDATE projects SET merged_into = ?1 WHERE id = ?2",
            params![p_allowed.as_str(), p_old_unlisted.as_str()],
        )
        .unwrap();
    truth
        .connection()
        .execute(
            "UPDATE projects SET no_egress = 1, merged_into = ?1 WHERE id = ?2",
            params![p_allowed.as_str(), p_old_no_egress.as_str()],
        )
        .unwrap();

    truth
        .set_embedding_consent(
            &HumanEmbeddingConsentSetRequest {
                spec_id: spec_id_a(),
                endpoint: "https://api.example.com/v1".into(),
                model: "embed-1".into(),
                project_ids: vec![p_allowed.clone()],
                include_events: false,
                expected_revision: None,
            },
            2_000,
        )
        .unwrap();

    // Baseline: real allowed directory passes!
    let ok_id = ProjectIdentity {
        cwd: Some("/work/main-repo".into()),
        ..ProjectIdentity::default()
    };
    assert!(
        authorize_query_batch(
            &truth,
            &spec_id_a(),
            &QueryProjectCheck::Human {
                filter: RecallProjectFilter::All,
                caller: Some(ok_id.clone()),
            },
            &["wal".into()],
        )
        .is_some()
    );

    // 1. Exact match on old unlisted project merged into allowed -> blocked!
    let exact_old = ProjectIdentity {
        cwd: Some("/work/old-unlisted".into()),
        ..ProjectIdentity::default()
    };
    assert!(
        authorize_query_batch(
            &truth,
            &spec_id_a(),
            &QueryProjectCheck::Human {
                filter: RecallProjectFilter::All,
                caller: Some(exact_old),
            },
            &["wal".into()],
        )
        .is_none()
    );

    // 2. Borrowed cross-kind match (`cwd` borrowing `t3_workspace` on `p_old_unlisted`) -> blocked!
    let borrowed_old = ProjectIdentity {
        cwd: Some("/work/old-borrowed".into()),
        ..ProjectIdentity::default()
    };
    assert!(
        authorize_query_batch(
            &truth,
            &spec_id_a(),
            &QueryProjectCheck::Human {
                filter: RecallProjectFilter::All,
                caller: Some(borrowed_old),
            },
            &["wal".into()],
        )
        .is_none()
    );

    // 3. Ancestor prefix match on old project merged into canonical repo -> blocked!
    let ancestor_old = ProjectIdentity {
        cwd: Some("/work/old-unlisted/nested/subdir".into()),
        ..ProjectIdentity::default()
    };
    assert!(
        authorize_query_batch(
            &truth,
            &spec_id_a(),
            &QueryProjectCheck::Human {
                filter: RecallProjectFilter::All,
                caller: Some(ancestor_old),
            },
            &["wal".into()],
        )
        .is_none()
    );

    // 4. Old merged project with `no_egress = 1` (exact and ancestor) -> blocked!
    for path in ["/work/old-no-egress", "/work/old-no-egress/sub"] {
        let id = ProjectIdentity {
            cwd: Some(path.into()),
            ..ProjectIdentity::default()
        };
        assert!(
            authorize_query_batch(
                &truth,
                &spec_id_a(),
                &QueryProjectCheck::Human {
                    filter: RecallProjectFilter::All,
                    caller: Some(id),
                },
                &["wal".into()],
            )
            .is_none(),
            "old no_egress merged path {path} must be blocked"
        );
    }

    // 5. Multiple aliases matching different raw projects (`git_remote -> p_allowed`, `cwd -> p_old_unlisted`) -> blocked!
    let multi_alias = ProjectIdentity {
        git_remote: Some("https://github.com/org/main-repo.git".into()),
        cwd: Some("/work/old-unlisted".into()),
        ..ProjectIdentity::default()
    };
    assert!(
        authorize_query_batch(
            &truth,
            &spec_id_a(),
            &QueryProjectCheck::Human {
                filter: RecallProjectFilter::All,
                caller: Some(multi_alias),
            },
            &["wal".into()],
        )
        .is_none()
    );

    // 6. Agent in allowed dir targeting old merged path -> blocked!
    assert!(
        authorize_query_batch(
            &truth,
            &spec_id_a(),
            &QueryProjectCheck::Agent {
                selector: ReadProjectSelector::Current,
                target_identity: ProjectIdentity {
                    cwd: Some("/work/old-unlisted".into()),
                    ..ProjectIdentity::default()
                },
                caller: Some(ok_id),
            },
            &["wal".into()],
        )
        .is_none()
    );
}

#[test]
fn authorize_document_group_drops_earlier_clean_segment_when_later_segment_of_same_entity_hits_secret()
 {
    let (_tmp, paths) = make_temp_paths("sbe4seg");
    let mut truth = TruthStore::open_or_init_at(&paths, 1_000).unwrap();
    let EnsureProjectOutcome::Resolved(proj) = truth
        .ensure_project(
            &ProjectIdentity {
                cwd: Some("/work/seg".into()),
                ..ProjectIdentity::default()
            },
            1_000,
        )
        .unwrap()
    else {
        panic!("expected project");
    };
    let consent = truth
        .set_embedding_consent(
            &HumanEmbeddingConsentSetRequest {
                spec_id: spec_id_a(),
                endpoint: "https://api.example.com/v1".into(),
                model: "embed-1".into(),
                project_ids: vec![proj.project_id.clone()],
                include_events: false,
                expected_revision: None,
            },
            2_000,
        )
        .unwrap();

    let mk_clean_mem = |store: &mut TruthStore, title: &str, body: &str| -> MemoryId {
        match store
            .remember(
                &RememberRequest {
                    actor: WriteActor::Human,
                    scope: Scope::Project,
                    project_id: Some(proj.project_id.clone()),
                    origin_project_id: Some(proj.project_id.clone()),
                    lifecycle: Lifecycle::Durable,
                    topic_key: None,
                    memory_id: None,
                    expected_version: None,
                    supersedes_memory_id: None,
                    supersede_decision: None,
                    category: Category::Fact,
                    stance: Stance::Affirmed,
                    title: title.into(),
                    body: body.into(),
                    reason: "test".into(),
                    quote: None,
                    unverified_quote: None,
                    refs: vec![],
                    provider: Some("cli".into()),
                    native_session_id: None,
                    git_branch: None,
                    confidence: 1.0,
                    valid_from: None,
                    valid_to: None,
                    expires_at: None,
                    idempotency_key: None,
                    allow_global_policy_override: false,
                },
                3_000,
            )
            .unwrap()
        {
            RememberOutcome::Written { state, .. } => state.memory_id,
            other => panic!("unexpected: {other:?}"),
        }
    };

    let m_tainted = mk_clean_mem(&mut truth, "Tainted", "Clean text in db");
    let m_other = mk_clean_mem(&mut truth, "Other", "Other clean text");
    let EgressDecision::Allow(et_tainted) = check_entity_egress_in_truth(
        &truth,
        &spec_id_a(),
        consent.revision,
        &VectorEntity::Memory(m_tainted.clone()),
    )
    .unwrap() else {
        panic!("expected allow");
    };
    let EgressDecision::Allow(et_other) = check_entity_egress_in_truth(
        &truth,
        &spec_id_a(),
        consent.revision,
        &VectorEntity::Memory(m_other.clone()),
    )
    .unwrap() else {
        panic!("expected allow");
    };

    let secret_seg = ["ghp_", "AbCdEfGhIjKlMnOpQrStUvWxYz0123456789"].concat();
    let items = vec![
        // Segment 1 of `m_tainted` (only owned by `m_tainted`) -> MUST be dropped!
        DocumentGroupItem {
            text_hash: sha256(b"TAINTED_ONLY_SEG1"),
            text: "TAINTED_ONLY_SEG1".into(),
            owners: vec![(
                VectorEntity::Memory(m_tainted.clone()),
                et_tainted.texts_hash,
            )],
        },
        // Segment shared by `m_tainted` and clean `m_other` -> kept because `m_other` still needs it!
        DocumentGroupItem {
            text_hash: sha256(b"SHARED_CLEAN_SEG"),
            text: "SHARED_CLEAN_SEG".into(),
            owners: vec![
                (
                    VectorEntity::Memory(m_tainted.clone()),
                    et_tainted.texts_hash,
                ),
                (VectorEntity::Memory(m_other), et_other.texts_hash),
            ],
        },
        // Segment 2 of `m_tainted` triggers redaction!
        DocumentGroupItem {
            text_hash: sha256(secret_seg.as_bytes()),
            text: secret_seg,
            owners: vec![(
                VectorEntity::Memory(m_tainted.clone()),
                et_tainted.texts_hash,
            )],
        },
    ];

    let auth = authorize_document_group(&truth, &spec_id_a(), consent.revision, &items).unwrap();
    let verified = auth.verified.expect("shared clean segment remains");
    assert_eq!(verified.texts(), &["SHARED_CLEAN_SEG".to_string()]);
    assert!(
        auth.newly_withheld
            .contains(&(VectorEntity::Memory(m_tainted), WithholdReason::Secret))
    );
}

#[test]
fn memory_written_from_other_session_is_withheld_until_matching_allowed_session_arrives() {
    let (_tmp, paths) = make_temp_paths("sbe4ses");
    let mut truth = TruthStore::open_or_init_at(&paths, 1_000).unwrap();
    let identity = truth.identity().unwrap();

    let EnsureProjectOutcome::Resolved(ra) = truth
        .ensure_project(
            &ProjectIdentity {
                cwd: Some("/work/proj-a".into()),
                ..ProjectIdentity::default()
            },
            1_000,
        )
        .unwrap()
    else {
        panic!("expected a");
    };
    let EnsureProjectOutcome::Resolved(rb) = truth
        .ensure_project(
            &ProjectIdentity {
                cwd: Some("/work/proj-b".into()),
                ..ProjectIdentity::default()
            },
            1_000,
        )
        .unwrap()
    else {
        panic!("expected b");
    };
    let p_a = ra.project_id;
    let p_b = rb.project_id;

    let consent = truth
        .set_embedding_consent(
            &HumanEmbeddingConsentSetRequest {
                spec_id: spec_id_a(),
                endpoint: "https://api.example.com/v1".into(),
                model: "embed-1".into(),
                project_ids: vec![p_a.clone()],
                include_events: false,
                expected_revision: None,
            },
            2_000,
        )
        .unwrap();

    // Ingest session `sess-b` belonging to unapproved project B.
    truth
        .ingest_batch(
            &IngestBatch {
                provider: "claude_code".into(),
                locator: "/fake/sb.jsonl".into(),
                expected_cursor: None,
                next_cursor: SourceCursor {
                    byte_offset: 10,
                    item: 0,
                },
                fingerprint: Some("0123456789abcdef".into()),
                parser_version: 1,
                author_rule_version: 1,
                file: None,
                reread: false,
                sessions: vec![SessionInput {
                    native_session_id: "sess-b".into(),
                    project_id: Some(p_b),
                    parent_native_session_id: None,
                    parent_from_t3: false,
                    title: None,
                    cwd: Some("/work/proj-b".into()),
                    vendor_meta: None,
                    started_at: Some(2_500),
                    last_event_at: Some(2_500),
                }],
                events: vec![NormalizedEvent {
                    provider: "claude_code".into(),
                    native_session_id: "sess-b".into(),
                    dedupe_key: "dk-b".into(),
                    native_event_id: None,
                    ordinal: 0,
                    role: TranscriptRole::User,
                    author_kind: AuthorKind::Human,
                    author_basis: "test".into(),
                    author_rule_version: 1,
                    origin_kind: siltbed_core::model::OriginKind::Direct,
                    text: "Session B message".into(),
                    quoted_spans: vec![],
                    t3_quoted_spans: vec![],
                    actions: vec![],
                    vendor_meta: serde_json::json!({}),
                    parser_version: 1,
                    occurred_at: Some(2_500),
                }],
                issues: vec![],
            },
            2_500,
        )
        .unwrap();

    // Write memory into project A from session B (`sess-b`) -> must be withheld (`unapproved`)!
    let RememberOutcome::Written {
        state: mem_from_b, ..
    } = truth
        .remember(
            &RememberRequest {
                actor: WriteActor::Agent,
                scope: Scope::Project,
                project_id: Some(p_a.clone()),
                origin_project_id: Some(p_a.clone()),
                lifecycle: Lifecycle::Durable,
                topic_key: None,
                memory_id: None,
                expected_version: None,
                supersedes_memory_id: None,
                supersede_decision: None,
                category: Category::Fact,
                stance: Stance::Affirmed,
                title: "Written from B into A".into(),
                body: "Must not leave".into(),
                reason: "test".into(),
                quote: None,
                unverified_quote: None,
                refs: vec![],
                provider: Some("claude_code".into()),
                native_session_id: Some("sess-b".into()),
                git_branch: None,
                confidence: 1.0,
                valid_from: None,
                valid_to: None,
                expires_at: None,
                idempotency_key: None,
                allow_global_policy_override: false,
            },
            3_000,
        )
        .unwrap()
    else {
        panic!("expected written");
    };
    assert!(matches!(
        check_entity_egress_in_truth(
            &truth,
            &spec_id_a(),
            consent.revision,
            &VectorEntity::Memory(mem_from_b.memory_id.clone())
        ),
        Ok(EgressDecision::Withhold(WithholdReason::Unapproved))
    ));

    // Write memory into project A from `sess-late-a` BEFORE `sess-late-a` is ingested!
    let RememberOutcome::Written {
        state: mem_late, ..
    } = truth
        .remember(
            &RememberRequest {
                actor: WriteActor::Agent,
                scope: Scope::Project,
                project_id: Some(p_a.clone()),
                origin_project_id: Some(p_a.clone()),
                lifecycle: Lifecycle::Durable,
                topic_key: None,
                memory_id: None,
                expected_version: None,
                supersedes_memory_id: None,
                supersede_decision: None,
                category: Category::Fact,
                stance: Stance::Affirmed,
                title: "Written before session ingest".into(),
                body: "Should be allowed once session arrives".into(),
                reason: "test".into(),
                quote: None,
                unverified_quote: None,
                refs: vec![],
                provider: Some("claude_code".into()),
                native_session_id: Some("sess-late-a".into()),
                git_branch: None,
                confidence: 1.0,
                valid_from: None,
                valid_to: None,
                expires_at: None,
                idempotency_key: None,
                allow_global_policy_override: false,
            },
            3_100,
        )
        .unwrap()
    else {
        panic!("expected written");
    };
    assert!(matches!(
        check_entity_egress_in_truth(
            &truth,
            &spec_id_a(),
            consent.revision,
            &VectorEntity::Memory(mem_late.memory_id.clone())
        ),
        Ok(EgressDecision::Withhold(WithholdReason::Unapproved))
    ));

    // Mark both withheld in VectorStore; verify no-op `catch_up_with_revision` does NOT spin/re-enqueue.
    let mut vs = VectorStore::open(&paths, &identity, &spec_id_a(), 4).unwrap();
    vs.catch_up_with_revision(&truth, 3_200, Some(consent.revision))
        .unwrap();
    vs.mark_withheld(
        &truth,
        &[
            (
                VectorEntity::Memory(mem_from_b.memory_id.clone()),
                WithholdReason::Unapproved,
            ),
            (
                VectorEntity::Memory(mem_late.memory_id.clone()),
                WithholdReason::Unapproved,
            ),
        ],
    )
    .unwrap();
    assert_eq!(vs.progress().unwrap().pending_memories, 0);
    assert_eq!(vs.progress().unwrap().withheld_unapproved, 2);

    // Calling catch_up_with_revision again with no new event changes must NOT re-enqueue (no spin).
    vs.catch_up_with_revision(&truth, 3_300, Some(consent.revision))
        .unwrap();
    assert_eq!(vs.progress().unwrap().pending_memories, 0);
    assert_eq!(vs.progress().unwrap().withheld_unapproved, 2);

    // Now ingest `sess-late-a` under project A -> `catch_up_with_revision` re-enqueues unapproved memories!
    truth
        .ingest_batch(
            &IngestBatch {
                provider: "claude_code".into(),
                locator: "/fake/sa.jsonl".into(),
                expected_cursor: None,
                next_cursor: SourceCursor {
                    byte_offset: 10,
                    item: 0,
                },
                fingerprint: Some("fedcba9876543210".into()),
                parser_version: 1,
                author_rule_version: 1,
                file: None,
                reread: false,
                sessions: vec![SessionInput {
                    native_session_id: "sess-late-a".into(),
                    project_id: Some(p_a),
                    parent_native_session_id: None,
                    parent_from_t3: false,
                    title: None,
                    cwd: Some("/work/proj-a".into()),
                    vendor_meta: None,
                    started_at: Some(3_400),
                    last_event_at: Some(3_400),
                }],
                events: vec![NormalizedEvent {
                    provider: "claude_code".into(),
                    native_session_id: "sess-late-a".into(),
                    dedupe_key: "dk-a".into(),
                    native_event_id: None,
                    ordinal: 0,
                    role: TranscriptRole::User,
                    author_kind: AuthorKind::Human,
                    author_basis: "test".into(),
                    author_rule_version: 1,
                    origin_kind: siltbed_core::model::OriginKind::Direct,
                    text: "Session A late event".into(),
                    quoted_spans: vec![],
                    t3_quoted_spans: vec![],
                    actions: vec![],
                    vendor_meta: serde_json::json!({}),
                    parser_version: 1,
                    occurred_at: Some(3_400),
                }],
                issues: vec![],
            },
            3_400,
        )
        .unwrap();

    vs.catch_up_with_revision(&truth, 3_500, Some(consent.revision))
        .unwrap();
    assert_eq!(vs.progress().unwrap().pending_memories, 2);
    assert_eq!(vs.progress().unwrap().withheld_unapproved, 0);

    // Now `mem_late` is allowed while `mem_from_b` remains withheld!
    assert!(matches!(
        check_entity_egress_in_truth(
            &truth,
            &spec_id_a(),
            consent.revision,
            &VectorEntity::Memory(mem_late.memory_id)
        ),
        Ok(EgressDecision::Allow(_))
    ));
    assert!(matches!(
        check_entity_egress_in_truth(
            &truth,
            &spec_id_a(),
            consent.revision,
            &VectorEntity::Memory(mem_from_b.memory_id)
        ),
        Ok(EgressDecision::Withhold(WithholdReason::Unapproved))
    ));
}

#[test]
fn shared_message_copies_with_different_event_ids_are_withheld_by_vector_egress_and_use_index() {
    let (_tmp, paths) = make_temp_paths("sbe4dup");
    let mut truth = TruthStore::open_or_init_at(&paths, 1_000).unwrap();

    let EnsureProjectOutcome::Resolved(p_allowed) = truth
        .ensure_project(
            &ProjectIdentity {
                cwd: Some("/work/dup-allowed".into()),
                ..ProjectIdentity::default()
            },
            1_000,
        )
        .unwrap()
    else {
        panic!("expected allowed project");
    };
    let EnsureProjectOutcome::Resolved(p_denied) = truth
        .ensure_project(
            &ProjectIdentity {
                cwd: Some("/work/dup-denied".into()),
                ..ProjectIdentity::default()
            },
            1_000,
        )
        .unwrap()
    else {
        panic!("expected denied project");
    };

    let consent = truth
        .set_embedding_consent(
            &HumanEmbeddingConsentSetRequest {
                spec_id: spec_id_a(),
                endpoint: "https://api.example.com/v1".into(),
                model: "embed-1".into(),
                project_ids: vec![p_allowed.project_id.clone()],
                include_events: true,
                expected_revision: None,
            },
            2_000,
        )
        .unwrap();

    // Same `(provider, dedupe_key)` ingested into two sessions with DIFFERENT `occurred_at`
    // -> produces two distinct `events.id` rows! One is in `p_allowed`, one is in `p_denied`.
    for (loc, nsid, pid, ts) in [
        (
            "/tmp/dup-a.jsonl",
            "sess-dup-a",
            p_allowed.project_id.clone(),
            3_000,
        ),
        (
            "/tmp/dup-b.jsonl",
            "sess-dup-b",
            p_denied.project_id.clone(),
            3_001,
        ),
    ] {
        truth
            .ingest_batch(
                &IngestBatch {
                    provider: "claude_code".into(),
                    locator: loc.into(),
                    expected_cursor: None,
                    next_cursor: SourceCursor {
                        byte_offset: 64,
                        item: 0,
                    },
                    fingerprint: None,
                    parser_version: 1,
                    author_rule_version: 1,
                    file: None,
                    reread: false,
                    sessions: vec![SessionInput {
                        native_session_id: nsid.into(),
                        project_id: Some(pid),
                        parent_native_session_id: None,
                        parent_from_t3: false,
                        title: None,
                        cwd: None,
                        vendor_meta: None,
                        started_at: Some(ts),
                        last_event_at: Some(ts),
                    }],
                    events: vec![NormalizedEvent {
                        provider: "claude_code".into(),
                        native_session_id: nsid.into(),
                        dedupe_key: "shared-dedupe-key".into(),
                        native_event_id: None,
                        ordinal: 0,
                        role: TranscriptRole::User,
                        author_kind: AuthorKind::Human,
                        author_basis: "test".into(),
                        author_rule_version: 1,
                        origin_kind: siltbed_core::model::OriginKind::Direct,
                        text: "Shared message copied across allowed and denied projects.".into(),
                        quoted_spans: vec![],
                        t3_quoted_spans: vec![],
                        actions: vec![],
                        vendor_meta: serde_json::json!({}),
                        parser_version: 1,
                        occurred_at: Some(ts),
                    }],
                    issues: vec![],
                },
                ts,
            )
            .unwrap();
    }

    let event_ids: Vec<String> = truth
        .connection()
        .prepare("SELECT id FROM events WHERE provider = 'claude_code' AND dedupe_key = 'shared-dedupe-key' ORDER BY occurred_at ASC")
        .unwrap()
        .query_map([], |r| r.get(0))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    assert_eq!(
        event_ids.len(),
        2,
        "distinct timestamps must create 2 event rows sharing (provider, dedupe_key)"
    );

    // Even the copy linked to `p_allowed` MUST be withheld because its sibling copy is in `p_denied`.
    for eid in &event_ids {
        assert!(
            matches!(
                check_entity_egress_in_truth(
                    &truth,
                    &spec_id_a(),
                    consent.revision,
                    &VectorEntity::Event(EventId::from_raw(eid.clone())),
                ),
                Ok(EgressDecision::Withhold(WithholdReason::Unapproved))
            ),
            "event copy {eid} must be withheld when another copy with same (provider, dedupe_key) is in a disallowed project"
        );
    }

    // Verify the exact lookup query uses existing indexes (`ix_events_key_id` & `ix_se_event`) with zero table SCAN.
    let plan_lines: Vec<String> = truth
        .connection()
        .prepare(
            "EXPLAIN QUERY PLAN
             SELECT se.event_id, s.project_id
             FROM events e
             JOIN session_events se ON se.event_id = e.id
             LEFT JOIN sessions s ON s.id = se.session_id
             WHERE e.provider = 'claude_code' AND e.dedupe_key = 'shared-dedupe-key'",
        )
        .unwrap()
        .query_map([], |r| r.get::<_, String>(3))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    let plan_joined = plan_lines.join(" | ");
    assert!(
        !plan_joined.contains("SCAN "),
        "egress dedupe_key lookup must use indexes, got plan: {plan_joined}"
    );
    assert!(
        plan_joined.contains("ix_events_key"),
        "expected events (provider, dedupe_key) index in plan: {plan_joined}"
    );
    assert!(
        plan_joined.contains("ix_se_event"),
        "expected session_events(event_id) index in plan: {plan_joined}"
    );
}
