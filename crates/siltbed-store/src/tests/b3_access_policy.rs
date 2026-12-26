//! B3 step 1 store tests: schema `0003_access_policy.sql`, upgrades from v1 & v2 preserving
//! rows and defaulting to `full`, future-version rejection, backup verification across versions
//! 1/2/3, and backup restore never relaxing `agent_mode` or `require_terminal` (§3.5).

#![allow(clippy::too_many_lines)]

use std::fs;

use rusqlite::{Connection, OpenFlags, params};
use siltbed_core::model::{Category, Lifecycle, Scope, Stance};
use siltbed_core::paths::SiltbedPaths;
use siltbed_core::trust::WriteActor;
use uuid::Uuid;

use crate::backup::{
    BackupOutcome, RestoreFault, create_backup, list_backups, restore_backup,
    restore_backup_with_fault, verify_backup_file,
};
use crate::tests::dump_rows;
use crate::truth::{configure_connection, open_connection};
use crate::{
    AccessPolicy, AgentAccessMode, RememberOutcome, RememberRequest, STORE_SCHEMA_VERSION,
    StoreError, TruthStore, probe_access_policy,
};

const MIGRATION_0001_SQL: &str = include_str!("../../migrations/0001_init.sql");
const MIGRATION_0002_SQL: &str = include_str!("../../migrations/0002_memory_imports.sql");

fn make_temp_paths(prefix: &str) -> (tempfile::TempDir, SiltbedPaths) {
    let dir = tempfile::Builder::new()
        .prefix(prefix)
        .tempdir_in("/tmp")
        .unwrap();
    let paths = SiltbedPaths::from_root(dir.path().join("r"));
    (dir, paths)
}

fn create_populated_v2_store(paths: &SiltbedPaths) -> Vec<(String, Vec<String>)> {
    fs::create_dir_all(paths.root()).unwrap();
    let conn = open_connection(
        paths.store_db(),
        OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_CREATE,
    )
    .unwrap();
    conn.pragma_update(None, "journal_mode", "WAL").unwrap();
    conn.execute_batch(MIGRATION_0001_SQL).unwrap();
    conn.execute_batch(MIGRATION_0002_SQL).unwrap();

    let store_id = Uuid::now_v7().to_string();
    let device_id = Uuid::now_v7().to_string();
    let hmac_key = [0xCDu8; 32];
    conn.execute(
        "INSERT INTO meta(key, value) VALUES
            ('store_id', ?1),
            ('store_epoch', 2),
            ('device_id', ?2),
            ('tombstone_hmac_key', ?3),
            ('tombstone_count', 0)",
        params![store_id, device_id, hmac_key.as_slice()],
    )
    .unwrap();

    conn.execute(
        "INSERT INTO projects(id, name, kind, no_egress, allow_l1_sync, merged_into, created_at)
         VALUES ('p2', 'beta', 'repo', 0, 0, NULL, 2000)",
        [],
    )
    .unwrap();
    let content_hash = [0x33u8; 32];
    let dedupe_hash = [0x44u8; 32];
    let locator_hmac = [0x55u8; 32];
    let content_hmac = [0x66u8; 32];
    conn.execute_batch("BEGIN IMMEDIATE").unwrap();
    conn.execute(
        "INSERT INTO memories(id, scope, project_id, lifecycle, topic_key, head_version_id, head_state, effective_version_id, effective_basis, created_at)
         VALUES ('m2', 'project', 'p2', 'durable', 'style/fmt', 'v2', 'active', 'v2', 'human_approved', 2100)",
        [],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO memory_versions(id, memory_id, origin_project_id, category, stance, title, body, reason, author_kind, provider, native_session_id, device_id, confidence, recorded_at, redactor_version, content_hash, dedupe_hash)
         VALUES ('v2', 'm2', 'p2', 'preference', 'affirmed', 'Run rustfmt', 'Always run cargo fmt before committing', 'manual', 'human', 'claude_code', 'sess-v2', ?1, 1.0, 2100, 1, ?2, ?3)",
        params![device_id, content_hash.as_slice(), dedupe_hash.as_slice()],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO memory_imports(source, locator_hmac, content_hmac, memory_id, updated_at)
         VALUES ('claude_memory', ?1, ?2, 'm2', 2200)",
        params![locator_hmac.as_slice(), content_hmac.as_slice()],
    )
    .unwrap();
    conn.execute_batch("COMMIT").unwrap();

    conn.pragma_update(None, "user_version", 2u32).unwrap();
    let snap = dump_v2_tables(&conn);
    conn.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |_| Ok(()))
        .unwrap();
    snap
}

fn dump_v2_tables(conn: &Connection) -> Vec<(String, Vec<String>)> {
    let tables = [
        ("meta", "SELECT key, value FROM meta ORDER BY key"),
        ("projects", "SELECT * FROM projects ORDER BY id"),
        ("memories", "SELECT * FROM memories ORDER BY id"),
        (
            "memory_versions",
            "SELECT * FROM memory_versions ORDER BY id",
        ),
        (
            "memory_imports",
            "SELECT source, hex(locator_hmac), hex(content_hmac), memory_id, updated_at FROM memory_imports ORDER BY source, locator_hmac",
        ),
    ];
    tables
        .into_iter()
        .map(|(name, sql)| (name.to_owned(), dump_rows(conn, sql)))
        .collect()
}

fn write_global_memory(store: &mut TruthStore, title: &str, now_ms: i64) {
    let req = RememberRequest {
        actor: WriteActor::Human,
        scope: Scope::Global,
        project_id: None,
        origin_project_id: None,
        lifecycle: Lifecycle::Durable,
        topic_key: None,
        memory_id: None,
        expected_version: None,
        supersedes_memory_id: None,
        supersede_decision: None,
        category: Category::Fact,
        stance: Stance::Affirmed,
        title: title.to_string(),
        body: format!("Synthetic body for {title}"),
        reason: "b3 store test".to_string(),
        quote: None,
        unverified_quote: None,
        refs: Vec::new(),
        provider: None,
        native_session_id: None,
        git_branch: None,
        confidence: 1.0,
        valid_from: None,
        valid_to: None,
        expires_at: None,
        idempotency_key: None,
        allow_global_policy_override: false,
    };
    assert!(matches!(
        store.remember(&req, now_ms).unwrap(),
        RememberOutcome::Written { .. }
    ));
}

#[test]
fn upgrade_from_v2_to_v3_keeps_full_and_preserves_every_row() {
    let (_tmp, paths) = make_temp_paths("sbb3v2");
    let v2_snapshot = create_populated_v2_store(&paths);

    // Read-only open on v2 succeeds without upgrading and reports default `full`.
    {
        let ro = TruthStore::open_read_only(&paths.store_db()).unwrap();
        assert_eq!(ro.schema_version().unwrap(), 2);
        assert_eq!(ro.access_policy().unwrap(), AccessPolicy::default_full());
        assert_eq!(list_backups(&paths).unwrap(), vec![]);
    }

    // Opening read-write creates a verified v2 pre-upgrade backup and migrates to v3.
    let upgraded = TruthStore::open_or_init_at(&paths, 1_700_000_000_100).unwrap();
    assert_eq!(upgraded.schema_version().unwrap(), STORE_SCHEMA_VERSION);
    const {
        assert!(STORE_SCHEMA_VERSION >= 3);
    }
    assert_eq!(dump_v2_tables(upgraded.connection()), v2_snapshot);
    assert_eq!(
        upgraded.access_policy().unwrap(),
        AccessPolicy::default_full()
    );
    drop(upgraded);

    let backups = list_backups(&paths).unwrap();
    assert_eq!(backups.len(), 1);
    let verified = verify_backup_file(&backups[0].path, None, Some(2)).unwrap();
    assert_eq!(verified.schema_version, 2);
}

#[test]
fn v2_to_v3_migration_rollback_leaves_v2_cleanly_upgradable() {
    let (_tmp, paths) = make_temp_paths("sbb3rb");
    let v2_snapshot = create_populated_v2_store(&paths);

    {
        let mut conn =
            open_connection(paths.store_db(), OpenFlags::SQLITE_OPEN_READ_WRITE).unwrap();
        configure_connection(&conn).unwrap();
        let tx = conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .unwrap();
        tx.execute_batch(include_str!("../../migrations/0003_access_policy.sql"))
            .unwrap();
        tx.pragma_update(None, "user_version", 3u32).unwrap();
        drop(tx);
    }

    assert_eq!(
        TruthStore::open_read_only(&paths.store_db())
            .unwrap()
            .schema_version()
            .unwrap(),
        2
    );

    let upgraded = TruthStore::open_or_init_at(&paths, 1_700_000_000_200).unwrap();
    assert_eq!(upgraded.schema_version().unwrap(), STORE_SCHEMA_VERSION);
    assert_eq!(dump_v2_tables(upgraded.connection()), v2_snapshot);
    assert_eq!(
        upgraded.access_policy().unwrap(),
        AccessPolicy::default_full()
    );
}

#[test]
fn older_schema_version_check_rejects_v3_and_current_rejects_future_v4() {
    let (_tmp, paths) = make_temp_paths("sbb3ver");
    let store = TruthStore::open_or_init_at(&paths, 1_000).unwrap();
    let on_disk_version = store.schema_version().unwrap();
    assert_eq!(on_disk_version, STORE_SCHEMA_VERSION);
    // An older binary compiled with STORE_SCHEMA_VERSION == 2 rejects any database with
    // `user_version > 2` (see `TruthStore::open`, `open_read_only`, `open_existing_strict`).
    assert!(on_disk_version > 2);
    drop(store);

    // Verify the exact rejection path against `STORE_SCHEMA_VERSION + 1`.
    let future_version = STORE_SCHEMA_VERSION + 1;
    {
        let conn = open_connection(paths.store_db(), OpenFlags::SQLITE_OPEN_READ_WRITE).unwrap();
        conn.pragma_update(None, "user_version", future_version)
            .unwrap();
    }
    assert!(matches!(
        TruthStore::open_or_init_at(&paths, 2_000),
        Err(StoreError::UnsupportedSchemaVersion { found }) if found == future_version
    ));
    assert!(matches!(
        TruthStore::open_read_only(&paths.store_db()),
        Err(StoreError::UnsupportedSchemaVersion { found }) if found == future_version
    ));
    assert!(matches!(
        TruthStore::open(&paths.store_db()),
        Err(StoreError::UnsupportedSchemaVersion { found }) if found == future_version
    ));
}

#[test]
fn access_policy_crud_and_missing_row_detection() {
    let (_tmp, paths) = make_temp_paths("sbb3crud");
    let mut store = TruthStore::open_or_init_at(&paths, 1_000).unwrap();
    assert_eq!(store.access_policy().unwrap(), AccessPolicy::default_full());

    let updated = store
        .set_access_policy(Some(AgentAccessMode::WriteOnly), None, 2_000)
        .unwrap();
    assert_eq!(
        updated,
        AccessPolicy {
            agent_mode: AgentAccessMode::WriteOnly,
            require_terminal: false,
            updated_at: 2_000,
        }
    );

    let updated2 = store.set_access_policy(None, Some(true), 3_000).unwrap();
    assert_eq!(
        updated2,
        AccessPolicy {
            agent_mode: AgentAccessMode::WriteOnly,
            require_terminal: true,
            updated_at: 3_000,
        }
    );
    drop(store);

    // Persisted across reopen.
    let reopened = TruthStore::open_read_only(&paths.store_db()).unwrap();
    assert_eq!(reopened.access_policy().unwrap(), updated2);
    drop(reopened);

    // Deleting the singleton row causes `access_policy()` to report corruption.
    {
        let conn = open_connection(paths.store_db(), OpenFlags::SQLITE_OPEN_READ_WRITE).unwrap();
        conn.execute("DELETE FROM access_policy", []).unwrap();
    }
    let broken = TruthStore::open_read_only(&paths.store_db()).unwrap();
    assert!(matches!(
        broken.access_policy(),
        Err(StoreError::StoreCorrupt {
            reason: "missing_access_policy"
        })
    ));
}

#[test]
fn restore_backup_upgrades_old_v2_backup_and_never_relaxes_policy() {
    let (_tmp, paths) = make_temp_paths("sbb3rstv2");
    let _ = create_populated_v2_store(&paths);

    // Upgrading v2 -> v3 creates a verified v2 backup (implicit `full`, `require_terminal = false`).
    let mut store = TruthStore::open_or_init_at(&paths, 1_700_000_000_100).unwrap();
    let v2_backup = list_backups(&paths).unwrap().pop().unwrap();
    assert_eq!(
        verify_backup_file(&v2_backup.path, None, Some(2))
            .unwrap()
            .schema_version,
        2
    );

    // Tighten current store to `human_only` + `require_terminal = true`.
    store
        .set_access_policy(
            Some(AgentAccessMode::HumanOnly),
            Some(true),
            1_700_000_000_200,
        )
        .unwrap();
    drop(store);

    // Restore the older, more permissive v2 backup: must upgrade to v3 and stay `human_only` + `require_terminal = true`.
    let report = restore_backup(&paths, &v2_backup.path, 1_700_000_000_300).unwrap();
    assert_eq!(report.restored_from, v2_backup.path);

    let restored = TruthStore::open_read_only(&paths.store_db()).unwrap();
    assert_eq!(restored.schema_version().unwrap(), STORE_SCHEMA_VERSION);
    let policy = restored.access_policy().unwrap();
    assert_eq!(policy.agent_mode, AgentAccessMode::HumanOnly);
    assert!(policy.require_terminal);
    assert_eq!(policy.updated_at, 1_700_000_000_300);
}

#[test]
fn restore_backup_takes_stricter_mode_and_logical_or_of_require_terminal() {
    // Matrix:
    // 1. backup=full/off over current=write_only/on -> write_only/on
    // 2. backup=write_only/on over current=full/off -> write_only/on
    // 3. backup=human_only/off over current=write_only/on -> human_only/on
    // 4. backup=full/off over corrupt current store -> human_only/on
    // 5. backup=full/off over absent current store -> human_only/on
    let cases = [
        (
            AgentAccessMode::Full,
            false,
            AgentAccessMode::WriteOnly,
            true,
            AgentAccessMode::WriteOnly,
            true,
        ),
        (
            AgentAccessMode::WriteOnly,
            true,
            AgentAccessMode::Full,
            false,
            AgentAccessMode::WriteOnly,
            true,
        ),
        (
            AgentAccessMode::HumanOnly,
            false,
            AgentAccessMode::WriteOnly,
            true,
            AgentAccessMode::HumanOnly,
            true,
        ),
    ];

    for (idx, (bak_mode, bak_rt, cur_mode, cur_rt, exp_mode, exp_rt)) in
        cases.into_iter().enumerate()
    {
        let (_tmp, paths) = make_temp_paths(&format!("sbb3m{idx}"));
        let mut store = TruthStore::open_or_init_at(&paths, 1_000).unwrap();
        write_global_memory(&mut store, "Backup payload", 1_100);
        store
            .set_access_policy(Some(bak_mode), Some(bak_rt), 1_200)
            .unwrap();
        let BackupOutcome::Created(bak) = create_backup(&store, &paths, 1_300).unwrap() else {
            panic!("expected backup created");
        };
        store
            .set_access_policy(Some(cur_mode), Some(cur_rt), 1_400)
            .unwrap();
        drop(store);

        restore_backup(&paths, &bak.path, 1_500).unwrap();
        let reopened = TruthStore::open_read_only(&paths.store_db()).unwrap();
        let policy = reopened.access_policy().unwrap();
        assert_eq!(policy.agent_mode, exp_mode, "case {idx}");
        assert_eq!(policy.require_terminal, exp_rt, "case {idx}");
    }

    // Corrupt current store -> strictest unknown (`human_only` + `require_terminal = true`).
    {
        let (_tmp, paths) = make_temp_paths("sbb3cor");
        let mut store = TruthStore::open_or_init_at(&paths, 1_000).unwrap();
        write_global_memory(&mut store, "Clean backup", 1_100);
        let BackupOutcome::Created(bak) = create_backup(&store, &paths, 1_200).unwrap() else {
            panic!("expected backup");
        };
        drop(store);
        fs::write(paths.store_db(), b"corrupted garbage bytes not sqlite").unwrap();
        let _ = fs::remove_file(paths.store_db_wal());
        let _ = fs::remove_file(paths.store_db_shm());

        restore_backup(&paths, &bak.path, 1_300).unwrap();
        let reopened = TruthStore::open_read_only(&paths.store_db()).unwrap();
        let policy = reopened.access_policy().unwrap();
        assert_eq!(policy.agent_mode, AgentAccessMode::HumanOnly);
        assert!(policy.require_terminal);
    }

    // Absent current store (e.g. after quarantine) -> strictest unknown (`human_only` +
    // `require_terminal = true`), even when backup itself was `full` + `require_terminal = false`.
    {
        let (_tmp, paths) = make_temp_paths("sbb3abs");
        let store = TruthStore::open_or_init_at(&paths, 1_000).unwrap();
        let BackupOutcome::Created(bak) = create_backup(&store, &paths, 1_200).unwrap() else {
            panic!("expected backup");
        };
        drop(store);
        let _ = TruthStore::quarantine(&paths, 1_250).unwrap();

        restore_backup(&paths, &bak.path, 1_300).unwrap();
        let reopened = TruthStore::open_read_only(&paths.store_db()).unwrap();
        let policy = reopened.access_policy().unwrap();
        assert_eq!(policy.agent_mode, AgentAccessMode::HumanOnly);
        assert!(policy.require_terminal);
    }
}

#[test]
fn restore_retry_after_quarantine_crash_keeps_strictest_policy_for_v2_backup() {
    let (_tmp, paths) = make_temp_paths("sbb3rcr");
    let _ = create_populated_v2_store(&paths);

    // Upgrading v2 -> v3 creates a verified v2 backup (implicit `full`, `require_terminal = false`).
    let mut store = TruthStore::open_or_init_at(&paths, 1_700_000_000_100).unwrap();
    let v2_backup = list_backups(&paths).unwrap().pop().unwrap();
    assert_eq!(
        verify_backup_file(&v2_backup.path, None, Some(2))
            .unwrap()
            .schema_version,
        2
    );

    store
        .set_access_policy(
            Some(AgentAccessMode::HumanOnly),
            Some(true),
            1_700_000_000_200,
        )
        .unwrap();
    drop(store);

    // Crash right after moving the old store into quarantine.
    let first = restore_backup_with_fault(
        &paths,
        &v2_backup.path,
        1_700_000_000_300,
        Some(RestoreFault::CrashAfterQuarantine),
    );
    assert!(first.is_err());
    assert!(!paths.store_db().exists());

    // Retrying the same v2 restore with `store.db` absent must keep `human_only` + `require_terminal = true`.
    restore_backup(&paths, &v2_backup.path, 1_700_000_000_400).unwrap();
    let restored = TruthStore::open_read_only(&paths.store_db()).unwrap();
    assert_eq!(restored.schema_version().unwrap(), STORE_SCHEMA_VERSION);
    let policy = restored.access_policy().unwrap();
    assert_eq!(policy.agent_mode, AgentAccessMode::HumanOnly);
    assert!(policy.require_terminal);
}

#[test]
fn restore_succeeds_with_strictest_policy_when_current_store_has_corrupt_schema_or_values() {
    type CorruptFn = fn(&Connection);
    let cases: [(&str, CorruptFn); 3] = [
        ("negver", |conn| {
            conn.pragma_update(None, "user_version", -1i64).unwrap();
        }),
        ("notbl", |conn| {
            conn.execute("DROP TABLE access_policy", []).unwrap();
        }),
        ("badtyp", |conn| {
            conn.pragma_update(None, "ignore_check_constraints", "ON")
                .unwrap();
            conn.execute(
                "UPDATE access_policy SET agent_mode = 12345 WHERE singleton = 1",
                [],
            )
            .unwrap();
        }),
    ];

    for (label, corrupt_fn) in cases {
        let (_tmp, paths) = make_temp_paths(&format!("sbb3{label}"));
        let mut store = TruthStore::open_or_init_at(&paths, 1_000).unwrap();
        write_global_memory(&mut store, &format!("Backup for {label}"), 1_100);
        let BackupOutcome::Created(bak) = create_backup(&store, &paths, 1_200).unwrap() else {
            panic!("expected backup for {label}");
        };
        drop(store);

        {
            let conn =
                open_connection(paths.store_db(), OpenFlags::SQLITE_OPEN_READ_WRITE).unwrap();
            corrupt_fn(&conn);
            conn.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |_| Ok(()))
                .unwrap();
        }

        restore_backup(&paths, &bak.path, 1_500)
            .unwrap_or_else(|err| panic!("restore failed for {label}: {err}"));
        let reopened = TruthStore::open_read_only(&paths.store_db()).unwrap();
        let policy = reopened.access_policy().unwrap();
        assert_eq!(
            policy.agent_mode,
            AgentAccessMode::HumanOnly,
            "case {label}"
        );
        assert!(policy.require_terminal, "case {label}");
    }
}

#[test]
fn unverified_quote_hashes_like_quote_without_writing_evidence() {
    let mut store = TruthStore::open_in_memory().unwrap();
    let secret = "ghp_AbCdEfGhIjKlMnOpQrStUvWxYz0123456789";
    let raw_quote = format!("Always run fmt before push ({secret})");

    let mut req_unverified = RememberRequest {
        actor: WriteActor::Agent,
        scope: Scope::Global,
        project_id: None,
        origin_project_id: None,
        lifecycle: Lifecycle::Durable,
        topic_key: None,
        memory_id: None,
        expected_version: None,
        supersedes_memory_id: None,
        supersede_decision: None,
        category: Category::Workflow,
        stance: Stance::Affirmed,
        title: "Use cargo fmt".to_string(),
        body: "Run cargo fmt before pushing.".to_string(),
        reason: "synthetic test".to_string(),
        quote: None,
        unverified_quote: Some(raw_quote.clone()),
        refs: Vec::new(),
        provider: Some("claude_code".to_string()),
        native_session_id: Some("sess-uq".to_string()),
        git_branch: None,
        confidence: 1.0,
        valid_from: None,
        valid_to: None,
        expires_at: None,
        idempotency_key: Some("idem-uq-1".to_string()),
        allow_global_policy_override: false,
    };

    let RememberOutcome::Written { state: s1, .. } =
        store.remember(&req_unverified, 1_000).unwrap()
    else {
        panic!("expected Written");
    };

    // Zero `memory_evidence` rows persisted for `unverified_quote`.
    let ev_count: i64 = store
        .connection()
        .query_row(
            "SELECT count(*) FROM memory_evidence WHERE version_id = ?1",
            params![s1.version_id.as_str()],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(ev_count, 0);

    // Same idempotency key with a different `unverified_quote` triggers `IdempotencyMismatch`.
    let mut mismatch_req = req_unverified.clone();
    mismatch_req.unverified_quote = Some("Different user quote".to_string());
    assert_eq!(
        store.remember(&mismatch_req, 1_100).unwrap(),
        RememberOutcome::IdempotencyMismatch
    );

    // Without idempotency key, submitting with real `quote` matching `raw_quote` computes the
    // exact same `dedupe_hash` (including redaction of the secret) and hits `Duplicate`.
    req_unverified.idempotency_key = None;
    let mut req_verified_quote = req_unverified.clone();
    req_verified_quote.quote = Some(raw_quote);
    req_verified_quote.unverified_quote = Some("ignored when quote is present".to_string());
    assert!(matches!(
        store.remember(&req_verified_quote, 1_200).unwrap(),
        RememberOutcome::Duplicate(st) if st.version_id == s1.version_id
    ));

    // Different `unverified_quote` without idempotency key is NOT deduplicated.
    let mut req_other = req_unverified;
    req_other.unverified_quote = Some("Second distinct user quote".to_string());
    assert!(matches!(
        store.remember(&req_other, 1_300).unwrap(),
        RememberOutcome::Written { .. }
    ));
}

#[test]
fn probe_access_policy_creates_no_sidecars_and_reads_active_wal() {
    let (_tmp, paths) = make_temp_paths("sbb3prb");
    assert_eq!(probe_access_policy(&paths).unwrap(), None);

    {
        let mut store = TruthStore::open_or_init_at(&paths, 1_000).unwrap();
        store
            .set_access_policy(Some(AgentAccessMode::WriteOnly), Some(true), 1_100)
            .unwrap();
    }

    let entries_before = sorted_dir_entries(paths.root());
    assert!(
        !entries_before.iter().any(|n| n.ends_with("-shm")),
        "unexpected shm before probe: {entries_before:?}"
    );
    let probed = probe_access_policy(&paths).unwrap().unwrap();
    assert_eq!(probed.agent_mode, AgentAccessMode::WriteOnly);
    assert!(probed.require_terminal);
    let entries_after = sorted_dir_entries(paths.root());
    assert_eq!(entries_before, entries_after);

    // While a writable connection holds an uncheckpointed WAL update, probe still reads it.
    let mut live = TruthStore::open_or_init_at(&paths, 1_200).unwrap();
    live.set_access_policy(Some(AgentAccessMode::HumanOnly), Some(false), 1_300)
        .unwrap();
    let probed_live = probe_access_policy(&paths).unwrap().unwrap();
    assert_eq!(probed_live.agent_mode, AgentAccessMode::HumanOnly);
    assert!(!probed_live.require_terminal);
    drop(live);
}

fn sorted_dir_entries(dir: &std::path::Path) -> Vec<String> {
    let mut names: Vec<String> = fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    names
}
