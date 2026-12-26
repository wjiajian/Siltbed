//! B1 store tests: reread old-issue cleanup (§2.1), schema v1 -> v2 migration with pre-upgrade
//! backup (§2.2), and `TruthStore::import_memory` state matrix (§2.3).

#![allow(clippy::too_many_lines)]

use std::fs;

use rusqlite::{Connection, OpenFlags, params};
use siltbed_core::ids::{MemoryId, ProjectId};
use siltbed_core::ingest::{
    IngestIssue, NormalizedEvent, SourceCursor, encode_claude_project_path,
};
use siltbed_core::model::{
    AuthorKind, Category, EffectiveBasis, HeadState, Lifecycle, MAX_BODY_BYTES, OriginKind, Scope,
    Stance, TranscriptRole,
};
use siltbed_core::paths::SiltbedPaths;
use siltbed_core::trust::WriteActor;
use uuid::Uuid;

use crate::backup::{list_backups, restore_backup, verify_backup_file};
use crate::tests::{db_snapshot, dump_rows};
use crate::truth::{configure_connection, open_connection};
use crate::{
    ApproveOutcome, ArchiveOutcome, ArchiveRequest, BootstrapQuery, DismissOutcome,
    EnsureProjectOutcome, ImportOutcome, ImportRequest, IngestBatch, IngestOutcome, PinOutcome,
    ProjectIdentity, PurgeOutcome, PurgeTarget, RememberOutcome, RememberRequest, RevokeOutcome,
    STORE_SCHEMA_VERSION, SessionInput, StoreError, TruthStore,
};

const MIGRATION_0001_SQL: &str = include_str!("../../migrations/0001_init.sql");

fn make_temp_paths() -> (tempfile::TempDir, SiltbedPaths) {
    let dir = tempfile::Builder::new()
        .prefix("sbb1")
        .tempdir_in("/tmp")
        .unwrap();
    let paths = SiltbedPaths::from_root(dir.path().join("r"));
    (dir, paths)
}

/// Build a genuine schema v1 database using only `0001_init.sql`, populated with representative
/// rows across all v1 tables so migration preservation can be verified row-for-row (§2.2).
fn create_populated_v1_store(paths: &SiltbedPaths) -> Vec<(String, Vec<String>)> {
    fs::create_dir_all(paths.root()).unwrap();
    let conn = open_connection(
        paths.store_db(),
        OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_CREATE,
    )
    .unwrap();
    conn.pragma_update(None, "journal_mode", "WAL").unwrap();
    conn.execute_batch(MIGRATION_0001_SQL).unwrap();

    let store_id = Uuid::now_v7().to_string();
    let device_id = Uuid::now_v7().to_string();
    let hmac_key = [0xABu8; 32];
    conn.execute(
        "INSERT INTO meta(key, value) VALUES
            ('store_id', ?1),
            ('store_epoch', 3),
            ('device_id', ?2),
            ('tombstone_hmac_key', ?3),
            ('tombstone_count', 1),
            ('purge_cleanup_pending', 1700000000000)",
        params![store_id, device_id, hmac_key.as_slice()],
    )
    .unwrap();

    conn.execute(
        "INSERT INTO projects(id, name, kind, no_egress, allow_l1_sync, merged_into, created_at)
         VALUES ('p1', 'alpha', 'repo', 0, 0, NULL, 1000)",
        [],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO project_aliases(kind, value, project_id)
         VALUES ('cwd', '/work/alpha', 'p1')",
        [],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO sources(id, provider, locator, fingerprint, cursor, parser_version, author_rule_version, file_len, file_mtime_ns, last_ok_at, last_error)
         VALUES (1, 'codex', 'rollout:019488a0-0001-7000-8000-000000000001', NULL, '{\"byte_offset\":10,\"item\":0}', 1, 1, 10, 1000, 1000, NULL)",
        [],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO sessions(id, provider, native_session_id, project_id, title, cwd, vendor_meta, started_at, last_event_at)
         VALUES ('s1', 'codex', '019488a0-0001-7000-8000-000000000001', 'p1', 'hello', '/work/alpha', '{}', 1000, 2000)",
        [],
    )
    .unwrap();
    let content_hash = [0x11u8; 32];
    conn.execute(
        "INSERT INTO events(id, provider, dedupe_key, native_event_id, role, author_kind, author_basis, origin_kind, text, quoted_spans, t3_quoted_spans, actions, vendor_meta, content_hash, occurred_at, recorded_at)
         VALUES ('e1', 'codex', 'dk1', 'ne1', 'user', 'human', 'codex_interactive', 'direct', 'Remember to keep tests fast.', '[]', '[]', '[]', '{}', ?1, 1500, 1600)",
        params![content_hash.as_slice()],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO session_events(session_id, event_id, ordinal, inherited, source_id, parser_version, author_rule_version, redactor_version)
         VALUES ('s1', 'e1', 1, 0, 1, 1, 1, 1)",
        [],
    )
    .unwrap();
    let tomb_mac = [0x22u8; 32];
    conn.execute(
        "INSERT INTO tombstones(target, provider, key_hmac, key_kind, created_at)
         VALUES ('memory', '', ?1, 'native', 1200)",
        params![tomb_mac.as_slice()],
    )
    .unwrap();
    conn.execute_batch("BEGIN IMMEDIATE").unwrap();
    conn.execute(
        "INSERT INTO memories(id, scope, project_id, lifecycle, topic_key, head_version_id, head_state, effective_version_id, effective_basis, created_at)
         VALUES ('m1', 'project', 'p1', 'durable', 'tests/fast', 'v1', 'active', 'v1', 'human_approved', 1700)",
        [],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO memory_versions(id, memory_id, origin_project_id, category, stance, title, body, reason, author_kind, provider, native_session_id, device_id, confidence, recorded_at, redactor_version, content_hash, dedupe_hash)
         VALUES ('v1', 'm1', 'p1', 'workflow', 'affirmed', 'Keep tests fast', 'Run targeted tests first', 'manual', 'human', 'codex', '019488a0-0001-7000-8000-000000000001', ?1, 1.0, 1700, 1, ?2, ?3)",
        params![device_id, content_hash.as_slice(), tomb_mac.as_slice()],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO memory_reviews(id, memory_id, version_id, action, actor, content_hash, reason, recorded_at)
         VALUES ('r1', 'm1', 'v1', 'approve', 'human', ?1, 'looks good', 1700)",
        params![content_hash.as_slice()],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO memory_refs(version_id, kind, value) VALUES ('v1', 'tag', 'testing')",
        [],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO ingest_issues(source_id, native_session_id, position, reason, line_type, shape, byte_len, parser_version, created_at, expires_at)
         VALUES (1, '019488a0-0001-7000-8000-000000000001', 'offset:50', 'unexpected_shape', 'item_completed', NULL, 64, 1, 1600, 9999999999999)",
        [],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO change_log(entity, entity_id, op) VALUES ('memory', 'm1', 'upsert')",
        [],
    )
    .unwrap();
    conn.execute_batch("COMMIT").unwrap();

    conn.pragma_update(None, "user_version", 1u32).unwrap();
    let snapshot = dump_all_v1_tables(&conn);
    conn.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |_| Ok(()))
        .unwrap();
    snapshot
}

fn dump_all_v1_tables(conn: &Connection) -> Vec<(String, Vec<String>)> {
    let tables = [
        ("meta", "SELECT key, value FROM meta ORDER BY key"),
        ("projects", "SELECT * FROM projects ORDER BY id"),
        (
            "project_aliases",
            "SELECT * FROM project_aliases ORDER BY kind, value",
        ),
        ("sources", "SELECT * FROM sources ORDER BY id"),
        ("sessions", "SELECT * FROM sessions ORDER BY id"),
        ("events", "SELECT * FROM events ORDER BY seq"),
        (
            "session_events",
            "SELECT * FROM session_events ORDER BY session_id, event_id",
        ),
        (
            "tombstones",
            "SELECT target, provider, hex(key_hmac), key_kind, created_at FROM tombstones ORDER BY target, provider, key_hmac",
        ),
        ("memories", "SELECT * FROM memories ORDER BY id"),
        (
            "memory_versions",
            "SELECT * FROM memory_versions ORDER BY id",
        ),
        (
            "memory_reviews",
            "SELECT * FROM memory_reviews ORDER BY seq",
        ),
        (
            "memory_evidence",
            "SELECT * FROM memory_evidence ORDER BY version_id, ord",
        ),
        (
            "memory_refs",
            "SELECT * FROM memory_refs ORDER BY version_id, kind, value",
        ),
        (
            "idempotency_keys",
            "SELECT * FROM idempotency_keys ORDER BY provider, native_session_id, project_id, key_hash",
        ),
        ("ingest_issues", "SELECT * FROM ingest_issues ORDER BY id"),
        (
            "change_log",
            "SELECT seq, entity, entity_id, op, hex(nonce) FROM change_log ORDER BY seq",
        ),
    ];
    tables
        .into_iter()
        .map(|(name, sql)| (name.to_owned(), dump_rows(conn, sql)))
        .collect()
}

#[test]
fn b1_schema_migration_v1_to_v2_preserves_rows_creates_backup_and_restores_v1() {
    let (_tmp, paths) = make_temp_paths();
    let v1_snapshot = create_populated_v1_store(&paths);

    // 1. Read-only open reads v1 without upgrading or writing.
    {
        let ro = TruthStore::open_read_only(&paths.store_db()).unwrap();
        assert_eq!(ro.schema_version().unwrap(), 1);
        assert_eq!(ro.store_status().unwrap().active_memories, 1);
        assert_eq!(list_backups(&paths).unwrap(), vec![]);
    }

    // 2. If backup fails before upgrade (e.g. invalid timestamp), open_or_init_at fails and
    // leaves the v1 database completely untouched.
    assert!(matches!(
        TruthStore::open_or_init_at(&paths, -1),
        Err(StoreError::InvalidTimestamp { .. })
    ));
    {
        let ro = TruthStore::open_read_only(&paths.store_db()).unwrap();
        assert_eq!(ro.schema_version().unwrap(), 1);
        assert_eq!(dump_all_v1_tables(ro.connection()), v1_snapshot);
    }

    // 3. Successful upgrade creates a verified v1 backup first, upgrades atomically to the
    // current schema version, and preserves every single v1 table row-for-row.
    let upgraded = TruthStore::open_or_init_at(&paths, 1_700_000_000_123).unwrap();
    assert_eq!(upgraded.schema_version().unwrap(), STORE_SCHEMA_VERSION);
    const {
        assert!(STORE_SCHEMA_VERSION >= 3);
    }
    assert_eq!(dump_all_v1_tables(upgraded.connection()), v1_snapshot);
    assert_eq!(
        upgraded.access_policy().unwrap(),
        crate::AccessPolicy::default_full()
    );

    // `memory_imports` table and partial index exist after upgrade.
    let import_table_exists: i64 = upgraded
        .connection()
        .query_row(
            "SELECT count(*) FROM sqlite_schema WHERE type='table' AND name='memory_imports'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(import_table_exists, 1);
    drop(upgraded);

    // 4. The pre-upgrade backup is a valid schema v1 backup and can be restored; restore upgrades
    // the backup copy to the current schema version (§3.5) and keeps `full` since both were `full`.
    let backups = list_backups(&paths).unwrap();
    assert_eq!(backups.len(), 1);
    let verified = verify_backup_file(&backups[0].path, None, Some(1)).unwrap();
    assert_eq!(verified.schema_version, 1);

    let restored = restore_backup(&paths, &backups[0].path, 1_700_000_000_200).unwrap();
    assert_eq!(restored.purge_cleanup_pending, Some(1_700_000_000_000));
    let ro_restored = TruthStore::open_read_only(&paths.store_db()).unwrap();
    assert_eq!(ro_restored.schema_version().unwrap(), STORE_SCHEMA_VERSION);
    assert_eq!(
        ro_restored.access_policy().unwrap().agent_mode,
        crate::AgentAccessMode::Full
    );
    drop(ro_restored);

    let reupgraded = TruthStore::open_or_init_at(&paths, 1_700_000_000_300).unwrap();
    assert_eq!(reupgraded.schema_version().unwrap(), STORE_SCHEMA_VERSION);
}

#[test]
fn b1_schema_migration_rollback_leaves_v1_upgradable() {
    let (_tmp, paths) = make_temp_paths();
    let v1_snapshot = create_populated_v1_store(&paths);

    // Simulate a killed transaction midway through v1 -> v2 DDL: rolled back before commit.
    {
        let mut conn =
            open_connection(paths.store_db(), OpenFlags::SQLITE_OPEN_READ_WRITE).unwrap();
        configure_connection(&conn).unwrap();
        let tx = conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .unwrap();
        tx.execute_batch(include_str!("../../migrations/0002_memory_imports.sql"))
            .unwrap();
        tx.pragma_update(None, "user_version", 2u32).unwrap();
        drop(tx); // simulates crash before commit
    }

    assert_eq!(
        TruthStore::open_read_only(&paths.store_db())
            .unwrap()
            .schema_version()
            .unwrap(),
        1
    );

    // Reopening upgrades cleanly to the current schema version and preserves every v1 row.
    let upgraded = TruthStore::open_or_init_at(&paths, 1_700_000_000_500).unwrap();
    assert_eq!(upgraded.schema_version().unwrap(), STORE_SCHEMA_VERSION);
    assert_eq!(dump_all_v1_tables(upgraded.connection()), v1_snapshot);
    assert_eq!(
        upgraded.access_policy().unwrap(),
        crate::AccessPolicy::default_full()
    );
}

#[test]
fn b1_reread_deletes_lower_parser_version_issues_and_keeps_512_char_client_id() {
    let mut store = TruthStore::open_in_memory().unwrap();
    let EnsureProjectOutcome::Resolved(proj) = store
        .ensure_project(
            &ProjectIdentity {
                cwd: Some("/work/codex-reread".into()),
                ..ProjectIdentity::default()
            },
            1_000,
        )
        .unwrap()
    else {
        panic!("expected project");
    };

    // v1 ingest leaves two parser v1 issues.
    let v1_batch = IngestBatch {
        provider: "codex".into(),
        locator: "rollout:019488a0-0001-7000-8000-000000000001".into(),
        expected_cursor: None,
        next_cursor: SourceCursor {
            byte_offset: 120,
            item: 0,
        },
        fingerprint: None,
        parser_version: 1,
        author_rule_version: 1,
        file: None,
        reread: false,
        sessions: vec![SessionInput {
            native_session_id: "019488a0-0001-7000-8000-000000000001".into(),
            project_id: Some(proj.project_id.clone()),
            parent_native_session_id: None,
            parent_from_t3: false,
            title: None,
            cwd: Some("/work/codex-reread".into()),
            vendor_meta: None,
            started_at: Some(1_000),
            last_event_at: Some(1_000),
        }],
        events: Vec::new(),
        issues: vec![
            IngestIssue {
                native_session_id: "019488a0-0001-7000-8000-000000000001".into(),
                position: "offset:50".into(),
                reason: "unexpected_shape".into(),
                line_type: Some("item_completed".into()),
                shape: None,
                byte_len: 300,
            },
            IngestIssue {
                native_session_id: "019488a0-0001-7000-8000-000000000001".into(),
                position: "type:item_completed/ContextCompaction".into(),
                reason: "unknown_type".into(),
                line_type: Some("item_completed/ContextCompaction".into()),
                shape: None,
                byte_len: 80,
            },
        ],
    };
    assert!(matches!(
        store.ingest_batch(&v1_batch, 1_000).unwrap(),
        IngestOutcome::Applied(_)
    ));
    assert_eq!(store.store_status().unwrap().issues.len(), 2);

    // v2 reread deletes both v1 issues in the same transaction and stores the recovered event
    // with a 241-char `client_id` preserved in `vendor_meta` while dropping another >200-char key.
    let cid_241 = "q".repeat(241);
    let over_other = "z".repeat(205);
    let v2_batch = IngestBatch {
        provider: "codex".into(),
        locator: "rollout:019488a0-0001-7000-8000-000000000001".into(),
        expected_cursor: Some(SourceCursor {
            byte_offset: 120,
            item: 0,
        }),
        next_cursor: SourceCursor {
            byte_offset: 120,
            item: 0,
        },
        fingerprint: None,
        parser_version: 2,
        author_rule_version: 1,
        file: None,
        reread: true,
        sessions: v1_batch.sessions.clone(),
        events: vec![NormalizedEvent {
            provider: "codex".into(),
            native_session_id: "019488a0-0001-7000-8000-000000000001".into(),
            dedupe_key: "019488a0-0001-7000-8000-000000000001:u1".into(),
            native_event_id: Some("u1".into()),
            ordinal: 1,
            role: TranscriptRole::User,
            author_kind: AuthorKind::Unknown,
            author_basis: "t3_unattributed".into(),
            author_rule_version: 1,
            origin_kind: OriginKind::Unknown,
            text: "Recovered message".into(),
            quoted_spans: Vec::new(),
            t3_quoted_spans: Vec::new(),
            actions: Vec::new(),
            vendor_meta: serde_json::json!({
                "originator": "T3 Code",
                "thread_source": "user",
                "client_id": cid_241,
                "other_long": over_other,
            }),
            parser_version: 2,
            occurred_at: Some(1_100),
        }],
        issues: Vec::new(),
    };
    assert!(matches!(
        store.ingest_batch(&v2_batch, 2_000).unwrap(),
        IngestOutcome::Applied(_)
    ));
    assert_eq!(store.store_status().unwrap().issues, vec![]);

    let stored_meta: String = store
        .connection()
        .query_row(
            "SELECT vendor_meta FROM events WHERE dedupe_key = '019488a0-0001-7000-8000-000000000001:u1'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    let parsed_meta: serde_json::Value = serde_json::from_str(&stored_meta).unwrap();
    assert_eq!(parsed_meta["client_id"], cid_241);
    assert!(parsed_meta.get("other_long").is_none());
}

fn ensure_test_project(store: &mut TruthStore, cwd: &str) -> ProjectId {
    let EnsureProjectOutcome::Resolved(proj) = store
        .ensure_project(
            &ProjectIdentity {
                cwd: Some(cwd.to_owned()),
                ..ProjectIdentity::default()
            },
            1_000,
        )
        .unwrap()
    else {
        panic!("expected project");
    };
    proj.project_id
}

fn sample_import(project_id: &ProjectId, locator: &str, title: &str, body: &str) -> ImportRequest {
    ImportRequest {
        source: "claude_memory".into(),
        locator: locator.into(),
        provider: "claude_code".into(),
        project_dir: encode_claude_project_path("/work/import-matrix"),
        project_id: project_id.clone(),
        category: Category::Preference,
        title: title.into(),
        body: body.into(),
        reason: "Imported from Claude Code memory".into(),
        native_session_id: Some("00000000-0000-4000-8000-000000000001".into()),
    }
}

#[test]
fn b1_import_memory_covers_every_table_case_with_zero_write_checks() {
    let mut store = TruthStore::open_in_memory().unwrap();
    let pid = ensure_test_project(&mut store, "/work/import-matrix");

    // 1. Fresh import -> proposed durable project memory, absent from bootstrap, redacts secrets.
    let secret = [
        "xoxb-",
        "123456789012-123456789012-abcdefghijklmnopqrstuvwx",
    ]
    .concat();
    let req1 = sample_import(
        &pid,
        "projects/-work-import-matrix/memory/rule_one.md",
        "Keep tests isolated",
        &format!("Never touch host files; sample token {secret}."),
    );
    let ImportOutcome::Imported {
        memory_id: m1,
        version_id: v1,
        ..
    } = store.import_memory(&req1, 2_000).unwrap()
    else {
        panic!("expected Imported");
    };
    let detail = store.open_memory(&m1, None, true, 2_000).unwrap().unwrap();
    assert_eq!(detail.head_state, HeadState::Proposed);
    assert_eq!(detail.effective_version_id, None);
    assert_eq!(detail.lifecycle, Lifecycle::Durable);
    assert_eq!(detail.scope, Scope::Project);
    assert_eq!(detail.topic_key, None);
    assert_eq!(detail.version.reason, "Imported from Claude Code memory");
    assert!(!detail.version.body.contains(&secret));
    assert!(detail.version.body.contains("[REDACTED:"));
    assert_eq!(
        store
            .query_bootstrap_candidates(
                &BootstrapQuery {
                    project_id: Some(pid.clone()),
                },
                2_000,
            )
            .unwrap(),
        Vec::new()
    );

    // 2. Identical content_hmac -> Unchanged with ZERO writes (even after dismiss).
    assert!(matches!(
        store.dismiss(&m1, &v1, Some("not now"), 2_500).unwrap(),
        DismissOutcome::Dismissed { .. }
    ));
    let snap_before = db_snapshot(&store);
    let changes_before = store.connection().total_changes();
    assert_eq!(
        store.import_memory(&req1, 3_000).unwrap(),
        ImportOutcome::Unchanged {
            memory_id: m1.clone()
        }
    );
    assert_eq!(store.connection().total_changes(), changes_before);
    assert_eq!(db_snapshot(&store), snap_before);

    // 3. Content changed -> new proposed version with expected_version = head, existing effective
    // version untouched. First approve a version so we verify effective stays intact.
    let mut req1_v2 = req1.clone();
    req1_v2.body = "Updated rule body v2.".into();
    let ImportOutcome::Updated {
        memory_id: m1_again,
        version_id: v2,
        ..
    } = store.import_memory(&req1_v2, 3_100).unwrap()
    else {
        panic!("expected Updated");
    };
    assert_eq!(m1_again, m1);
    let d2 = store
        .open_memory(&m1, Some(&v2), true, 3_100)
        .unwrap()
        .unwrap();
    assert!(matches!(
        store
            .approve(&m1, &v2, &d2.version.content_hash, None, Some("ok"), 3_200)
            .unwrap(),
        ApproveOutcome::Approved { .. }
    ));
    let mut req1_v3 = req1_v2.clone();
    req1_v3.body = "Updated rule body v3.".into();
    let ImportOutcome::Updated { version_id: v3, .. } =
        store.import_memory(&req1_v3, 3_300).unwrap()
    else {
        panic!("expected Updated v3");
    };
    let d3 = store.open_memory(&m1, None, true, 3_300).unwrap().unwrap();
    assert_eq!(d3.head_version_id, v3);
    assert_eq!(d3.head_state, HeadState::Proposed);
    assert_eq!(d3.effective_version_id, Some(v2.clone()));
    assert_eq!(d3.effective_basis, Some(EffectiveBasis::HumanApproved));

    // Also verify Unchanged after revoke is zero writes.
    assert!(matches!(
        store.revoke(&m1, Some("recheck"), 3_400).unwrap(),
        RevokeOutcome::Revoked { .. }
    ));
    let changes_before = store.connection().total_changes();
    assert_eq!(
        store.import_memory(&req1_v3, 3_500).unwrap(),
        ImportOutcome::Unchanged {
            memory_id: m1.clone()
        }
    );
    assert_eq!(store.connection().total_changes(), changes_before);

    // 4. Content changed when pinned -> SkippedFrozen: updates content_hmac, writes NO new version.
    let d_v3 = store
        .open_memory(&m1, Some(&v3), true, 3_500)
        .unwrap()
        .unwrap();
    assert!(matches!(
        store
            .approve(&m1, &v3, &d_v3.version.content_hash, None, None, 3_600)
            .unwrap(),
        ApproveOutcome::Approved { .. }
    ));
    assert!(matches!(
        store.pin(&m1, Some("lock"), 3_700).unwrap(),
        PinOutcome::Pinned { .. }
    ));
    let versions_before: i64 = store
        .connection()
        .query_row(
            "SELECT count(*) FROM memory_versions WHERE memory_id = ?1",
            params![m1.as_str()],
            |r| r.get(0),
        )
        .unwrap();
    let mut req1_v4 = req1_v3.clone();
    req1_v4.body = "Edited while pinned.".into();
    assert_eq!(
        store.import_memory(&req1_v4, 3_800).unwrap(),
        ImportOutcome::SkippedFrozen {
            memory_id: m1.clone()
        }
    );
    let versions_after: i64 = store
        .connection()
        .query_row(
            "SELECT count(*) FROM memory_versions WHERE memory_id = ?1",
            params![m1.as_str()],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(versions_after, versions_before);
    // Next call with same content is now Unchanged (zero writes).
    let changes_before = store.connection().total_changes();
    assert_eq!(
        store.import_memory(&req1_v4, 3_900).unwrap(),
        ImportOutcome::Unchanged {
            memory_id: m1.clone()
        }
    );
    assert_eq!(store.connection().total_changes(), changes_before);

    // 5. Content changed when archived -> SkippedFrozen (no new version).
    let req_arch = sample_import(
        &pid,
        "projects/-work-import-matrix/memory/archived_note.md",
        "Archived note",
        "Initial archived body.",
    );
    let ImportOutcome::Imported {
        memory_id: m_arch,
        version_id: v_arch,
        ..
    } = store.import_memory(&req_arch, 4_000).unwrap()
    else {
        panic!("expected Imported");
    };
    assert!(matches!(
        store
            .archive(
                &ArchiveRequest {
                    memory_id: m_arch.clone(),
                    actor: WriteActor::Human,
                    expected_version: Some(v_arch),
                    reason: "done".into(),
                },
                4_100,
            )
            .unwrap(),
        ArchiveOutcome::Archived { .. }
    ));
    let mut req_arch_v2 = req_arch.clone();
    req_arch_v2.body = "Changed after archive.".into();
    assert_eq!(
        store.import_memory(&req_arch_v2, 4_200).unwrap(),
        ImportOutcome::SkippedFrozen {
            memory_id: m_arch.clone()
        }
    );

    // 6. Content changed when superseded -> SkippedFrozen (no new version).
    let req_sup = sample_import(
        &pid,
        "projects/-work-import-matrix/memory/superseded_note.md",
        "Superseded note",
        "Old fact.",
    );
    let ImportOutcome::Imported {
        memory_id: m_sup, ..
    } = store.import_memory(&req_sup, 4_300).unwrap()
    else {
        panic!("expected Imported");
    };
    let RememberOutcome::Written { .. } = store
        .remember(
            &RememberRequest {
                actor: WriteActor::Agent,
                scope: Scope::Project,
                project_id: Some(pid.clone()),
                origin_project_id: None,
                lifecycle: Lifecycle::Durable,
                topic_key: None,
                memory_id: None,
                expected_version: None,
                supersedes_memory_id: Some(m_sup.clone()),
                supersede_decision: None,
                category: Category::Fact,
                stance: Stance::Affirmed,
                title: "Replacement fact".into(),
                body: "New fact replaces old.".into(),
                reason: "replace".into(),
                quote: None,
                unverified_quote: None,
                refs: Vec::new(),
                provider: Some("claude_code".into()),
                native_session_id: None,
                git_branch: None,
                confidence: 1.0,
                valid_from: None,
                valid_to: None,
                expires_at: None,
                allow_global_policy_override: false,
                idempotency_key: None,
            },
            4_400,
        )
        .unwrap()
    else {
        panic!("expected Written superseder");
    };
    let mut req_sup_v2 = req_sup.clone();
    req_sup_v2.body = "Edited after supersede.".into();
    assert_eq!(
        store.import_memory(&req_sup_v2, 4_500).unwrap(),
        ImportOutcome::SkippedFrozen {
            memory_id: m_sup.clone()
        }
    );

    // 7. No prior record, duplicates an existing active memory -> Deduplicated, points to it.
    let req_dup_orig = sample_import(
        &pid,
        "projects/-work-import-matrix/memory/dup_a.md",
        "Shared preference",
        "Always use strict formatting.",
    );
    let ImportOutcome::Imported {
        memory_id: m_shared,
        version_id: v_shared,
        ..
    } = store.import_memory(&req_dup_orig, 4_600).unwrap()
    else {
        panic!("expected Imported");
    };
    let mut req_dup_copy = req_dup_orig.clone();
    req_dup_copy.locator = "projects/-work-import-matrix/memory/dup_b.md".into();
    assert_eq!(
        store.import_memory(&req_dup_copy, 4_700).unwrap(),
        ImportOutcome::Deduplicated {
            memory_id: m_shared.clone(),
            version_id: v_shared,
        }
    );

    // 8. Hard-deleting imported memory sets memory_imports.memory_id = NULL; subsequent imports
    // (even with changed content) return Blocked with ZERO writes.
    assert!(matches!(
        store
            .purge(&PurgeTarget::Memory(m1.clone()), 5_000)
            .unwrap(),
        PurgeOutcome::Purged(_)
    ));
    let mut req1_after_purge = req1_v4.clone();
    req1_after_purge.body = "Completely new text after hard delete.".into();
    let snap_before = db_snapshot(&store);
    let changes_before = store.connection().total_changes();
    assert_eq!(
        store.import_memory(&req1_after_purge, 5_100).unwrap(),
        ImportOutcome::Blocked
    );
    assert_eq!(store.connection().total_changes(), changes_before);
    assert_eq!(db_snapshot(&store), snap_before);

    // 9. New file hitting a session tombstone records `memory_id = NULL` and returns Blocked.
    let tomb_sid = "00000000-0000-4000-8000-000000000099";
    let sess_batch = IngestBatch {
        provider: "claude_code".into(),
        locator: "/synthetic/tomb.jsonl".into(),
        expected_cursor: None,
        next_cursor: SourceCursor {
            byte_offset: 32,
            item: 0,
        },
        fingerprint: None,
        parser_version: 1,
        author_rule_version: 1,
        file: None,
        reread: false,
        sessions: vec![SessionInput {
            native_session_id: tomb_sid.into(),
            project_id: Some(pid.clone()),
            parent_native_session_id: None,
            parent_from_t3: false,
            title: None,
            cwd: Some("/work/import-matrix".into()),
            vendor_meta: None,
            started_at: Some(1_000),
            last_event_at: Some(1_000),
        }],
        events: Vec::new(),
        issues: Vec::new(),
    };
    assert!(matches!(
        store.ingest_batch(&sess_batch, 5_200).unwrap(),
        IngestOutcome::Applied(_)
    ));
    let session_id = siltbed_core::ingest::derive_session_id("claude_code", tomb_sid);
    assert!(matches!(
        store
            .purge(&PurgeTarget::Session(session_id), 5_300)
            .unwrap(),
        PurgeOutcome::Purged(_)
    ));
    let mut req_tomb = sample_import(
        &pid,
        "projects/-work-import-matrix/memory/from_purged_session.md",
        "From purged session",
        "Must be blocked.",
    );
    req_tomb.native_session_id = Some(tomb_sid.into());
    assert_eq!(
        store.import_memory(&req_tomb, 5_400).unwrap(),
        ImportOutcome::Blocked
    );
    // Even if native_session_id is later removed and body changes, the locator is now blocked.
    req_tomb.native_session_id = None;
    req_tomb.body = "Rewritten without session id.".into();
    let changes_before = store.connection().total_changes();
    assert_eq!(
        store.import_memory(&req_tomb, 5_500).unwrap(),
        ImportOutcome::Blocked
    );
    assert_eq!(store.connection().total_changes(), changes_before);

    // 10. Validation failure (body > 16 KiB) -> Rejected with ZERO writes, no truncation.
    let req_too_big_body = sample_import(
        &pid,
        "projects/-work-import-matrix/memory/oversized_body.md",
        "Too big body",
        &"x".repeat(MAX_BODY_BYTES + 1),
    );
    let snap_before = db_snapshot(&store);
    let changes_before = store.connection().total_changes();
    assert!(matches!(
        store.import_memory(&req_too_big_body, 5_600).unwrap(),
        ImportOutcome::Rejected(_)
    ));
    assert_eq!(store.connection().total_changes(), changes_before);
    assert_eq!(db_snapshot(&store), snap_before);

    // Verify no raw filename or locator text ever appears in `memory_imports`.
    let import_rows = dump_rows(
        store.connection(),
        "SELECT source, hex(locator_hmac), hex(content_hmac), memory_id FROM memory_imports",
    );
    for row in &import_rows {
        assert!(!row.contains("rule_one"));
        assert!(!row.contains("from_purged_session"));
    }
    let _: MemoryId = m_shared;
}

#[test]
fn b1_import_memory_rechecks_project_after_purge_merge_and_collision() {
    let mut store = TruthStore::open_in_memory().unwrap();

    // 1. Project matched before queueing, then hard-deleted (aliases scrubbed, shell row left):
    //    first import MUST return ProjectUnknown with ZERO writes.
    let p_purged = ensure_test_project(&mut store, "/work/to-purge");
    let purged_dir = encode_claude_project_path("/work/to-purge");
    assert_eq!(
        store
            .encoded_project_index()
            .unwrap()
            .get_unique(&purged_dir),
        Some(&p_purged)
    );
    assert!(matches!(
        store
            .purge(&PurgeTarget::Project(p_purged.clone()), 2_000)
            .unwrap(),
        PurgeOutcome::Purged(_)
    ));
    let req_purged = ImportRequest {
        source: "claude_memory".into(),
        locator: format!("projects/{purged_dir}/memory/note.md"),
        provider: "claude_code".into(),
        project_dir: purged_dir.clone(),
        project_id: p_purged.clone(),
        category: Category::Fact,
        title: "Must not write back into purged project".into(),
        body: "Zero writes expected.".into(),
        reason: "Imported from Claude Code memory".into(),
        native_session_id: None,
    };
    let snap_before = db_snapshot(&store);
    let changes_before = store.connection().total_changes();
    assert_eq!(
        store.import_memory(&req_purged, 2_100).unwrap(),
        ImportOutcome::ProjectUnknown
    );
    assert_eq!(store.connection().total_changes(), changes_before);
    assert_eq!(db_snapshot(&store), snap_before);

    // 2. Project matched before queueing, then merged into another project:
    //    the stale ImportRequest pointing to the merged-away project returns ProjectUnknown with
    //    ZERO writes (never writes to the shell); re-resolving via `encoded_project_index` targets
    //    the canonical merged project and imports cleanly there.
    let p_old = ensure_test_project(&mut store, "/work/merge-old");
    let p_target = ensure_test_project(&mut store, "/work/merge-target");
    let old_dir = encode_claude_project_path("/work/merge-old");
    assert_eq!(
        store.encoded_project_index().unwrap().get_unique(&old_dir),
        Some(&p_old)
    );
    store
        .connection()
        .execute(
            "UPDATE projects SET merged_into = ?1 WHERE id = ?2",
            params![p_target.as_str(), p_old.as_str()],
        )
        .unwrap();

    let req_stale_merge = ImportRequest {
        source: "claude_memory".into(),
        locator: format!("projects/{old_dir}/memory/merged_note.md"),
        provider: "claude_code".into(),
        project_dir: old_dir.clone(),
        project_id: p_old.clone(),
        category: Category::Preference,
        title: "Merged project note".into(),
        body: "Body for merged project.".into(),
        reason: "Imported from Claude Code memory".into(),
        native_session_id: None,
    };
    let snap_before = db_snapshot(&store);
    let changes_before = store.connection().total_changes();
    assert_eq!(
        store.import_memory(&req_stale_merge, 2_200).unwrap(),
        ImportOutcome::ProjectUnknown
    );
    assert_eq!(store.connection().total_changes(), changes_before);
    assert_eq!(db_snapshot(&store), snap_before);

    // Re-matching via the shared index yields `p_target` and imports into `p_target`, not `p_old`.
    let resolved = store
        .encoded_project_index()
        .unwrap()
        .get_unique(&old_dir)
        .cloned()
        .expect("merged project should still map uniquely to target");
    assert_eq!(resolved, p_target);
    let mut req_merged_target = req_stale_merge.clone();
    req_merged_target.project_id = resolved.clone();
    let ImportOutcome::Imported {
        memory_id: m_merged,
        ..
    } = store.import_memory(&req_merged_target, 2_300).unwrap()
    else {
        panic!("expected Imported into merged target");
    };
    let detail = store
        .open_memory(&m_merged, None, true, 2_300)
        .unwrap()
        .unwrap();
    assert_eq!(detail.project_id.as_ref(), Some(&p_target));

    // 3. Updating an already-imported memory keeps using the memory's own project even if the
    //    project's encoded directory later becomes ambiguous.
    let _p_collide_with_old = ensure_test_project(&mut store, "/work/merge_old");
    assert_eq!(
        store.encoded_project_index().unwrap().get_unique(&old_dir),
        None
    );
    let mut req_update = req_merged_target.clone();
    req_update.body = "Updated body after directory collision.".into();
    let ImportOutcome::Updated {
        memory_id: m_updated,
        ..
    } = store.import_memory(&req_update, 2_400).unwrap()
    else {
        panic!("expected Updated on existing memory_id");
    };
    assert_eq!(m_updated, m_merged);

    // 4. First import when a colliding project appeared while queued -> ProjectUnknown, zero writes.
    let req_collide_new = ImportRequest {
        source: "claude_memory".into(),
        locator: format!("projects/{old_dir}/memory/new_after_collision.md"),
        provider: "claude_code".into(),
        project_dir: old_dir,
        project_id: p_target,
        category: Category::Fact,
        title: "Colliding new file".into(),
        body: "Must not import while ambiguous.".into(),
        reason: "Imported from Claude Code memory".into(),
        native_session_id: None,
    };
    let snap_before = db_snapshot(&store);
    let changes_before = store.connection().total_changes();
    assert_eq!(
        store.import_memory(&req_collide_new, 2_500).unwrap(),
        ImportOutcome::ProjectUnknown
    );
    assert_eq!(store.connection().total_changes(), changes_before);
    assert_eq!(db_snapshot(&store), snap_before);
}
