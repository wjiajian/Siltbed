//! Tests for `TruthStore::open_or_init`, `TruthStore::init_new`, `TruthStore::quarantine`,
//! `TruthStore::startup_maintenance`, usage-trace protection, corruption handling, and symlink
//! defenses (§3.11, §4 M2b).

use std::collections::BTreeMap;
use std::fs::{self, OpenOptions};
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Path, PathBuf};

use rusqlite::{Connection, OpenFlags};
use siltbed_core::paths::SiltbedPaths;

use super::m2a_ingest::{make_cursor, make_event, make_session, unwrap_resolved};
use super::m2b_safety::store_with_a_purge_in_its_wal;
use crate::{
    IndexStore, IngestBatch, IngestOutcome, ProjectIdentity, PurgeOutcome, PurgeTarget,
    STORE_SCHEMA_VERSION, StoreError, TruthStore,
};

fn dir_byte_snapshot(dir: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
    let mut out = BTreeMap::new();
    collect_snapshot(dir, dir, &mut out);
    out
}

fn collect_snapshot(base: &Path, cur: &Path, out: &mut BTreeMap<PathBuf, Vec<u8>>) {
    let Ok(rd) = fs::read_dir(cur) else {
        return;
    };
    for entry in rd {
        let entry = entry.unwrap();
        let path = entry.path();
        let rel = path.strip_prefix(base).unwrap().to_path_buf();
        let meta = fs::symlink_metadata(&path).unwrap();
        if meta.file_type().is_dir() {
            out.insert(rel, b"<DIR>".to_vec());
            collect_snapshot(base, &path, out);
        } else if meta.file_type().is_file() {
            out.insert(rel, fs::read(&path).unwrap());
        } else if meta.file_type().is_symlink() {
            let target = fs::read_link(&path).unwrap();
            out.insert(rel, format!("SYMLINK:{}", target.display()).into_bytes());
        }
    }
}

fn file_mode(path: &Path) -> u32 {
    fs::symlink_metadata(path).unwrap().permissions().mode() & 0o777
}

fn seed_one_event(store: &mut TruthStore, tag: &str, now_ms: i64) -> siltbed_core::ids::SessionId {
    let pid = unwrap_resolved(
        store
            .ensure_project(
                &ProjectIdentity {
                    cwd: Some("/repo/open-test".into()),
                    ..ProjectIdentity::default()
                },
                now_ms,
            )
            .unwrap(),
    )
    .project_id;
    let sess_name = format!("sess-open-{tag}");
    let mut sess = make_session(&sess_name);
    sess.project_id = Some(pid);
    let ev = make_event(
        "claude_code",
        &sess_name,
        &format!("dk-open-{tag}"),
        0,
        "hello world",
    );
    let batch = IngestBatch {
        provider: "claude_code".into(),
        locator: format!("/logs/open-{tag}.jsonl"),
        expected_cursor: None,
        next_cursor: make_cursor(32),
        fingerprint: None,
        parser_version: 1,
        author_rule_version: 1,
        file: None,
        reread: false,
        sessions: vec![sess],
        events: vec![ev],
        issues: Vec::new(),
    };
    assert!(matches!(
        store.ingest_batch(&batch, now_ms + 1).unwrap(),
        IngestOutcome::Applied(_)
    ));
    siltbed_core::ingest::derive_session_id("claude_code", &sess_name)
}

#[test]
fn m2b_open_or_init_fresh_dir_creates_private_permissions_and_reopens_cleanly() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("fresh_siltbed");
    let paths = SiltbedPaths::from_root(&root);

    let mut store = TruthStore::open_or_init(&paths).unwrap();
    assert_eq!(store.schema_version().unwrap(), STORE_SCHEMA_VERSION);
    assert_eq!(store.store_epoch().unwrap(), 1);
    assert!(store.integrity_check().unwrap());

    assert_eq!(file_mode(&root), 0o700);
    assert_eq!(file_mode(&paths.store_db()), 0o600);
    if paths.store_db_wal().exists() {
        assert_eq!(file_mode(&paths.store_db_wal()), 0o600);
    }
    if paths.store_db_shm().exists() {
        assert_eq!(file_mode(&paths.store_db_shm()), 0o600);
    }

    let original_id = store.store_id().unwrap();
    let original_device = store.device_id().unwrap();
    let _ = seed_one_event(&mut store, "open-1", 1_000);
    drop(store);

    let reopened = TruthStore::open_or_init(&paths).unwrap();
    assert_eq!(reopened.store_id().unwrap(), original_id);
    assert_eq!(reopened.device_id().unwrap(), original_device);
    assert_eq!(reopened.store_epoch().unwrap(), 1);
    let event_count: i64 = reopened
        .connection()
        .query_row("SELECT count(*) FROM events", [], |r| r.get(0))
        .unwrap();
    assert_eq!(event_count, 1);
}

#[test]
fn m2b_open_or_init_zero_byte_store_without_traces_initializes_and_hardens_mode() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("empty_store_root");
    fs::create_dir(&root).unwrap();
    fs::set_permissions(&root, fs::Permissions::from_mode(0o755)).unwrap();
    let paths = SiltbedPaths::from_root(&root);

    // Pre-create 0-byte store.db with loose permissions and a 0-byte WAL + unrelated backup note
    // (none of which count as prior usage traces).
    fs::write(paths.store_db(), b"").unwrap();
    fs::set_permissions(paths.store_db(), fs::Permissions::from_mode(0o644)).unwrap();
    fs::write(paths.store_db_wal(), b"").unwrap();
    fs::create_dir(paths.backups_dir()).unwrap();
    fs::write(paths.backups_dir().join("README.txt"), b"unrelated").unwrap();

    let store = TruthStore::open_or_init(&paths).unwrap();
    assert_eq!(store.schema_version().unwrap(), STORE_SCHEMA_VERSION);
    assert!(store.integrity_check().unwrap());
    assert_eq!(file_mode(&root) & 0o077, 0);
    assert_eq!(file_mode(&paths.store_db()), 0o600);
}

#[test]
fn m2b_open_or_init_refuses_silent_create_on_every_usage_trace_with_zero_writes() {
    enum TraceKind {
        NonEmptyWal,
        IndexDb,
        BackupFile,
        QuarantineEntry,
        VectorStoreFile,
    }

    for with_zero_byte_store in [false, true] {
        for trace in [
            TraceKind::NonEmptyWal,
            TraceKind::IndexDb,
            TraceKind::BackupFile,
            TraceKind::QuarantineEntry,
            TraceKind::VectorStoreFile,
        ] {
            let tmp = tempfile::tempdir().unwrap();
            let paths = SiltbedPaths::from_root(tmp.path());

            if with_zero_byte_store {
                fs::write(paths.store_db(), b"").unwrap();
            }

            match trace {
                TraceKind::NonEmptyWal => {
                    fs::write(paths.store_db_wal(), b"wal-bytes").unwrap();
                }
                TraceKind::IndexDb => {
                    fs::write(paths.index_db(), b"").unwrap();
                }
                TraceKind::BackupFile => {
                    fs::create_dir(paths.backups_dir()).unwrap();
                    fs::write(paths.backups_dir().join("store-1700000000000.db"), b"bak").unwrap();
                }
                TraceKind::QuarantineEntry => {
                    fs::create_dir_all(paths.quarantine_dir().join("store-1700000000000")).unwrap();
                }
                TraceKind::VectorStoreFile => {
                    fs::create_dir(paths.vectors_dir()).unwrap();
                    let spec = "a".repeat(64);
                    fs::write(paths.vectors_dir().join(format!("{spec}.db")), b"vec").unwrap();
                }
            }

            let before = dir_byte_snapshot(tmp.path());
            let err = TruthStore::open_or_init(&paths).err().unwrap();
            assert!(
                matches!(err, StoreError::StoreMissing),
                "expected StoreMissing, got {err:?}"
            );
            assert_eq!(
                dir_byte_snapshot(tmp.path()),
                before,
                "open_or_init must not touch any file on StoreMissing"
            );
        }
    }
}

#[test]
fn m2b_open_or_init_corrupt_notadb_and_bad_meta_never_modify_files() {
    // 1. Non-SQLite text bytes -> StoreCorrupt, zero file changes.
    {
        let tmp = tempfile::tempdir().unwrap();
        let paths = SiltbedPaths::from_root(tmp.path());
        fs::write(paths.store_db(), b"not a sqlite database file at all").unwrap();
        let before = dir_byte_snapshot(tmp.path());
        let err = TruthStore::open_or_init(&paths).err().unwrap();
        assert!(matches!(
            err,
            StoreError::StoreCorrupt {
                reason: "sqlite_notadb"
            }
        ));
        assert_eq!(dir_byte_snapshot(tmp.path()), before);
    }

    // 2. Truncated SQLite file (< 100 bytes) -> StoreCorrupt, zero file changes.
    {
        let tmp = tempfile::tempdir().unwrap();
        let paths = SiltbedPaths::from_root(tmp.path());
        let store = TruthStore::open_or_init(&paths).unwrap();
        drop(store);
        let full = fs::read(paths.store_db()).unwrap();
        fs::write(paths.store_db(), &full[..64]).unwrap();
        let before = dir_byte_snapshot(tmp.path());
        let err = TruthStore::open_or_init(&paths).err().unwrap();
        assert!(matches!(err, StoreError::StoreCorrupt { .. }));
        assert_eq!(dir_byte_snapshot(tmp.path()), before);
    }

    // 3. Corrupted SQLite page 1 schema -> StoreCorrupt, zero file changes (no -wal/-shm created).
    {
        let tmp = tempfile::tempdir().unwrap();
        let paths = SiltbedPaths::from_root(tmp.path());
        let store = TruthStore::open_or_init(&paths).unwrap();
        drop(store);
        let mut raw = fs::read(paths.store_db()).unwrap();
        for b in &mut raw[100..220] {
            *b ^= 0xFF;
        }
        fs::write(paths.store_db(), &raw).unwrap();
        let before = dir_byte_snapshot(tmp.path());
        let err = TruthStore::open_or_init(&paths).err().unwrap();
        assert!(matches!(err, StoreError::StoreCorrupt { .. }));
        assert_eq!(dir_byte_snapshot(tmp.path()), before);
    }

    // 4. Non-empty SQLite file with user_version = 0 -> StoreCorrupt, zero file changes.
    {
        let tmp = tempfile::tempdir().unwrap();
        let paths = SiltbedPaths::from_root(tmp.path());
        let conn = Connection::open(paths.store_db()).unwrap();
        conn.execute("CREATE TABLE stray(x INTEGER)", []).unwrap();
        drop(conn);
        let before = dir_byte_snapshot(tmp.path());
        let err = TruthStore::open_or_init(&paths).err().unwrap();
        assert!(matches!(
            err,
            StoreError::StoreCorrupt {
                reason: "schema_version_zero"
            }
        ));
        assert_eq!(dir_byte_snapshot(tmp.path()), before);
    }

    // 5. Missing required meta row -> StoreCorrupt, zero file changes.
    {
        let tmp = tempfile::tempdir().unwrap();
        let paths = SiltbedPaths::from_root(tmp.path());
        let store = TruthStore::open_or_init(&paths).unwrap();
        store
            .connection()
            .execute("DELETE FROM meta WHERE key = 'tombstone_hmac_key'", [])
            .unwrap();
        drop(store);
        let before = dir_byte_snapshot(tmp.path());
        let err = TruthStore::open_or_init(&paths).err().unwrap();
        assert!(matches!(err, StoreError::StoreCorrupt { .. }));
        assert_eq!(dir_byte_snapshot(tmp.path()), before);
    }
}

#[test]
fn m2b_open_or_init_future_version_closed_and_uncheckpointed_wal_never_modify_files() {
    // 1. Future schema version on closed WAL db -> UnsupportedSchemaVersion, zero file changes.
    {
        let tmp = tempfile::tempdir().unwrap();
        let paths = SiltbedPaths::from_root(tmp.path());
        let store = TruthStore::open_or_init(&paths).unwrap();
        store
            .connection()
            .pragma_update(None, "user_version", 42)
            .unwrap();
        drop(store);
        let before = dir_byte_snapshot(tmp.path());
        let err = TruthStore::open_or_init(&paths).err().unwrap();
        assert!(matches!(
            err,
            StoreError::UnsupportedSchemaVersion { found: 42 }
        ));
        assert_eq!(dir_byte_snapshot(tmp.path()), before);
    }

    // 2. Future schema version living only in an uncheckpointed -wal file -> detected without
    //    modifying store.db or store.db-wal.
    {
        let src = tempfile::tempdir().unwrap();
        let src_paths = SiltbedPaths::from_root(src.path());
        let store = TruthStore::open_or_init(&src_paths).unwrap();
        let blocker = Connection::open_with_flags(
            src_paths.store_db(),
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )
        .unwrap();
        blocker.execute_batch("BEGIN DEFERRED").unwrap();
        let _: i64 = blocker.query_row("SELECT 1", [], |r| r.get(0)).unwrap();
        store
            .connection()
            .pragma_update(None, "user_version", 77)
            .unwrap();

        let dst = tempfile::tempdir().unwrap();
        let dst_paths = SiltbedPaths::from_root(dst.path());
        fs::copy(src_paths.store_db(), dst_paths.store_db()).unwrap();
        fs::copy(src_paths.store_db_wal(), dst_paths.store_db_wal()).unwrap();
        let db_before = fs::read(dst_paths.store_db()).unwrap();
        let wal_before = fs::read(dst_paths.store_db_wal()).unwrap();

        let err = TruthStore::open_or_init(&dst_paths).err().unwrap();
        assert!(matches!(
            err,
            StoreError::UnsupportedSchemaVersion { found: 77 }
        ));
        assert_eq!(fs::read(dst_paths.store_db()).unwrap(), db_before);
        assert_eq!(fs::read(dst_paths.store_db_wal()).unwrap(), wal_before);
        drop(blocker);
        drop(store);
    }
}

#[test]
fn m2b_quarantine_blocks_silent_recreate_and_init_new_recovers_explicitly() {
    let tmp = tempfile::tempdir().unwrap();
    let paths = SiltbedPaths::from_root(tmp.path());

    // Quarantine on empty root fails with StoreMissing and creates no quarantine dir.
    assert!(matches!(
        TruthStore::quarantine(&paths, 1_700_000_000_000),
        Err(StoreError::StoreMissing)
    ));
    assert!(!paths.quarantine_dir().exists());

    let mut store = TruthStore::open_or_init(&paths).unwrap();
    let old_store_id = store.store_id().unwrap();
    let _ = seed_one_event(&mut store, "quarantine-1", 1_000);
    // Synthesize sidecar WAL/SHM after close so all three files are exercised.
    drop(store);
    fs::write(paths.store_db_wal(), b"wal-copy").unwrap();
    fs::write(paths.store_db_shm(), b"shm-copy").unwrap();

    let qdir = TruthStore::quarantine(&paths, 1_700_000_000_000).unwrap();
    assert_eq!(qdir, paths.quarantine_dir().join("store-1700000000000"));
    assert_eq!(file_mode(&paths.quarantine_dir()), 0o700);
    assert_eq!(file_mode(&qdir), 0o700);
    assert!(!paths.store_db().exists());
    assert!(!paths.store_db_wal().exists());
    assert!(!paths.store_db_shm().exists());
    assert!(qdir.join("store.db").is_file());
    assert_eq!(fs::read(qdir.join("store.db-wal")).unwrap(), b"wal-copy");
    assert_eq!(fs::read(qdir.join("store.db-shm")).unwrap(), b"shm-copy");

    // Even without index.db or backups/, quarantine trace forbids open_or_init from recreating.
    assert!(matches!(
        TruthStore::open_or_init(&paths),
        Err(StoreError::StoreMissing)
    ));
    assert!(!paths.store_db().exists());

    // Explicit init_new succeeds despite quarantine trace and assigns a fresh store_id.
    let fresh = TruthStore::init_new(&paths).unwrap();
    assert_eq!(file_mode(&paths.store_db()), 0o600);
    assert_ne!(fresh.store_id().unwrap(), old_store_id);
    drop(fresh);

    // init_new refuses when store.db already exists.
    assert!(matches!(
        TruthStore::init_new(&paths),
        Err(StoreError::StoreAlreadyExists)
    ));

    // Quarantining again with the exact same timestamp never overwrites the prior dir.
    let qdir2 = TruthStore::quarantine(&paths, 1_700_000_000_000).unwrap();
    assert_eq!(qdir2, paths.quarantine_dir().join("store-1700000000000-1"));
    assert!(qdir.join("store.db").is_file());
    assert!(qdir2.join("store.db").is_file());

    // Leftover store.db-wal alone also causes init_new to refuse.
    fs::write(paths.store_db_wal(), b"stray-wal").unwrap();
    assert!(matches!(
        TruthStore::init_new(&paths),
        Err(StoreError::StoreAlreadyExists)
    ));
}

#[test]
fn m2b_open_and_quarantine_refuse_symlinks_and_directories() {
    let tmp = tempfile::tempdir().unwrap();
    let outside_dir = tmp.path().join("outside");
    fs::create_dir(&outside_dir).unwrap();
    let outside_file = outside_dir.join("precious.db");
    fs::write(&outside_file, b"precious").unwrap();

    // 1. Root is a symlink -> refused by open_or_init, init_new, quarantine.
    let sym_root = tmp.path().join("sym_root");
    symlink(&outside_dir, &sym_root).unwrap();
    let sym_paths = SiltbedPaths::from_root(&sym_root);
    assert!(matches!(
        TruthStore::open_or_init(&sym_paths),
        Err(StoreError::UnsafePath { .. })
    ));
    assert!(matches!(
        TruthStore::init_new(&sym_paths),
        Err(StoreError::UnsafePath { .. })
    ));
    assert!(matches!(
        TruthStore::quarantine(&sym_paths, 100),
        Err(StoreError::UnsafePath { .. })
    ));

    // 2. store.db is a symlink -> refused; target untouched.
    let root2 = tmp.path().join("root2");
    fs::create_dir(&root2).unwrap();
    let paths2 = SiltbedPaths::from_root(&root2);
    symlink(&outside_file, paths2.store_db()).unwrap();
    assert!(matches!(
        TruthStore::open_or_init(&paths2),
        Err(StoreError::UnsafePath { .. })
    ));
    assert!(matches!(
        TruthStore::quarantine(&paths2, 100),
        Err(StoreError::UnsafePath { .. })
    ));
    assert_eq!(fs::read(&outside_file).unwrap(), b"precious");

    // 3. store.db is real, but store.db-wal is a symlink -> quarantine refuses and moves nothing.
    let root3 = tmp.path().join("root3");
    fs::create_dir(&root3).unwrap();
    let paths3 = SiltbedPaths::from_root(&root3);
    let store3 = TruthStore::init_new(&paths3).unwrap();
    drop(store3);
    symlink(&outside_file, paths3.store_db_wal()).unwrap();
    assert!(matches!(
        TruthStore::quarantine(&paths3, 100),
        Err(StoreError::UnsafePath { .. })
    ));
    assert!(paths3.store_db().is_file());
    assert!(!paths3.quarantine_dir().exists());
    assert_eq!(fs::read(&outside_file).unwrap(), b"precious");

    // 4. store.db is a directory -> refused.
    let root4 = tmp.path().join("root4");
    fs::create_dir_all(root4.join("store.db")).unwrap();
    let paths4 = SiltbedPaths::from_root(&root4);
    assert!(matches!(
        TruthStore::open_or_init(&paths4),
        Err(StoreError::UnsafePath { .. })
    ));
}

#[test]
fn m2b_startup_maintenance_truncates_wal_cleans_only_backup_temps_and_reports_pending() {
    let tmp = tempfile::tempdir().unwrap();
    let paths = SiltbedPaths::from_root(tmp.path());
    let mut store = TruthStore::open_or_init(&paths).unwrap();
    let sid = seed_one_event(&mut store, "maint-1", 1_000);

    // Before any purge, pending flag is None.
    assert_eq!(store.purge_cleanup_pending().unwrap(), None);

    // Seed backups/ with a valid backup, two valid temp orphans, unrelated files, and a symlink
    // disguised as a temp file pointing outside.
    let outside = tmp.path().join("outside-target.txt");
    fs::write(&outside, b"do-not-delete").unwrap();
    fs::create_dir(paths.backups_dir()).unwrap();
    let valid_bak = paths.backups_dir().join("store-1700000000001.db");
    let temp1_name = ".store-1700000000002-0123456789abcdef0123456789abcdef.db.tmp";
    let temp2_name = ".store-1700000000003-fedcba9876543210fedcba9876543210.db.tmp";
    let temp_sym_name = ".store-1700000000004-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa.db.tmp";
    let unrelated = paths.backups_dir().join("custom.db.tmp");
    fs::write(&valid_bak, b"keep-backup").unwrap();
    fs::write(paths.backups_dir().join(temp1_name), b"orphan1").unwrap();
    fs::write(paths.backups_dir().join(temp2_name), b"orphan2").unwrap();
    fs::write(&unrelated, b"keep-custom").unwrap();
    symlink(&outside, paths.backups_dir().join(temp_sym_name)).unwrap();

    // Trigger purge -> writes meta.purge_cleanup_pending = 5_000.
    assert!(matches!(
        store.purge(&PurgeTarget::Session(sid), 5_000).unwrap(),
        PurgeOutcome::Purged(_)
    ));

    // Hold a reader snapshot BEFORE writing a new WAL frame so WAL truncation is blocked.
    let reader = Connection::open_with_flags(
        paths.store_db(),
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .unwrap();
    reader.execute_batch("BEGIN DEFERRED").unwrap();
    let _: i64 = reader
        .query_row("SELECT count(*) FROM events", [], |r| r.get(0))
        .unwrap();

    // Write a new event while reader holds the older snapshot so store.db-wal is non-empty and pinned.
    let _ = seed_one_event(&mut store, "maint-2", 6_000);
    assert!(fs::metadata(paths.store_db_wal()).unwrap().len() > 0);

    let blocked_report = store.startup_maintenance(&paths, 7_000).unwrap();
    assert!(!blocked_report.wal_truncated);
    assert_eq!(
        blocked_report.temp_files_removed,
        vec![temp1_name.to_string(), temp2_name.to_string()]
    );
    assert_eq!(blocked_report.purge_cleanup_pending, Some(5_000));
    assert!(blocked_report.has_pending_purge_cleanup());
    assert!(valid_bak.is_file());
    assert!(unrelated.is_file());
    assert!(
        fs::symlink_metadata(paths.backups_dir().join(temp_sym_name))
            .unwrap()
            .file_type()
            .is_symlink()
    );
    assert_eq!(fs::read(&outside).unwrap(), b"do-not-delete");

    drop(reader);

    // Once reader releases, WAL truncates to 0 bytes.
    let ok_report = store.startup_maintenance(&paths, 7_100).unwrap();
    assert!(ok_report.wal_truncated);
    assert_eq!(ok_report.temp_files_removed, Vec::<String>::new());
    assert_eq!(ok_report.purge_cleanup_pending, Some(5_000));
    assert_eq!(fs::metadata(paths.store_db_wal()).unwrap().len(), 0);
}

#[test]
fn m2b_open_read_only_maps_corrupt_and_notadb_to_store_corrupt() {
    let tmp = tempfile::tempdir().unwrap();
    let notadb = tmp.path().join("bad.db");
    fs::write(&notadb, b"plain text not sqlite").unwrap();
    let err = TruthStore::open_read_only(&notadb).err().unwrap();
    assert!(matches!(
        err,
        StoreError::StoreCorrupt {
            reason: "sqlite_notadb"
        }
    ));

    // Also make sure invalid negative timestamp on startup_maintenance is rejected cleanly.
    let paths = SiltbedPaths::from_root(tmp.path().join("ok"));
    let store = TruthStore::open_or_init(&paths).unwrap();
    assert!(matches!(
        store.startup_maintenance(&paths, -1),
        Err(StoreError::InvalidTimestamp { .. })
    ));

    // OpenOptions touch unused check avoidance: test create_new on pre-existing store.
    let _ = OpenOptions::new()
        .read(true)
        .open(paths.store_db())
        .unwrap();
}

#[test]
fn m2b_open_or_init_finishes_a_creation_that_was_cut_off() {
    for journal_mode in ["DELETE", "WAL"] {
        let tmp = tempfile::tempdir().unwrap();
        let paths = SiltbedPaths::from_root(tmp.path());
        let blank = Connection::open(paths.store_db()).unwrap();
        blank
            .execute_batch(&format!(
                "PRAGMA journal_mode = {journal_mode}; CREATE TABLE t(x); DROP TABLE t;"
            ))
            .unwrap();
        // Copied while open, so that the rows of a WAL are not folded into the main file.
        let cut_off = tempfile::tempdir().unwrap();
        for entry in fs::read_dir(tmp.path()).unwrap() {
            let entry = entry.unwrap();
            if entry.file_name() != "store.db-shm" {
                fs::copy(entry.path(), cut_off.path().join(entry.file_name())).unwrap();
            }
        }
        let paths = SiltbedPaths::from_root(cut_off.path());

        // Any sign of earlier use still wins.
        fs::write(paths.index_db(), b"").unwrap();
        let err = TruthStore::open_or_init(&paths).err().unwrap();
        assert!(matches!(err, StoreError::StoreMissing), "{err:?}");
        fs::remove_file(paths.index_db()).unwrap();

        let store = TruthStore::open_or_init(&paths).unwrap();
        assert_eq!(store.schema_version().unwrap(), STORE_SCHEMA_VERSION);
        assert_eq!(file_mode(&paths.store_db()), 0o600);
    }
}

#[test]
fn m2b_copies_left_by_an_interrupted_restore_are_removed() {
    let tmp = tempfile::tempdir().unwrap();
    let paths = SiltbedPaths::from_root(tmp.path());
    let store = TruthStore::open_or_init(&paths).unwrap();
    let left = ".store-restore-0123456789abcdef0123456789abcdef.db.tmp";
    let similar = ".store-restore-mine.db.tmp";
    for name in [left, similar] {
        fs::write(tmp.path().join(name), b"copy of the store").unwrap();
    }
    let report = store.startup_maintenance(&paths, 1_000).unwrap();
    assert_eq!(report.temp_files_removed, vec![left.to_string()]);
    assert!(!tmp.path().join(left).exists());
    assert!(tmp.path().join(similar).exists());
}

#[test]
fn m2b_no_connection_writes_temporary_data_to_disk() {
    let tmp = tempfile::tempdir().unwrap();
    let paths = SiltbedPaths::from_root(tmp.path());
    let created = TruthStore::open_or_init(&paths).unwrap();
    let reopened = TruthStore::open_or_init(&paths).unwrap();
    let plain = TruthStore::open(&paths.store_db()).unwrap();
    let read_only = TruthStore::open_read_only(&paths.store_db()).unwrap();
    for store in [created, reopened, plain, read_only] {
        let temp_store: i64 = store
            .connection()
            .pragma_query_value(None, "temp_store", |row| row.get(0))
            .unwrap();
        assert_eq!(temp_store, 2);
    }
}

#[test]
fn m2b_truth_write_connections_set_fullfsync_and_index_does_not() {
    let check_truth = |store: &TruthStore, label: &str| {
        let sync: i64 = store
            .connection()
            .pragma_query_value(None, "synchronous", |r| r.get(0))
            .unwrap();
        let full: i64 = store
            .connection()
            .pragma_query_value(None, "fullfsync", |r| r.get(0))
            .unwrap();
        let ckpt_full: i64 = store
            .connection()
            .pragma_query_value(None, "checkpoint_fullfsync", |r| r.get(0))
            .unwrap();
        assert_eq!((sync, full, ckpt_full), (2, 1, 1), "{label}");
    };
    let check_index = |index: &IndexStore, label: &str| {
        let sync: i64 = index
            .connection()
            .pragma_query_value(None, "synchronous", |r| r.get(0))
            .unwrap();
        let full: i64 = index
            .connection()
            .pragma_query_value(None, "fullfsync", |r| r.get(0))
            .unwrap();
        let ckpt_full: i64 = index
            .connection()
            .pragma_query_value(None, "checkpoint_fullfsync", |r| r.get(0))
            .unwrap();
        assert_eq!((sync, full, ckpt_full), (1, 0, 0), "{label}");
    };

    let tmp1 = tempfile::tempdir().unwrap();
    let p1 = SiltbedPaths::from_root(tmp1.path());
    let created = TruthStore::open_or_init(&p1).unwrap();
    check_truth(&created, "open_or_init_fresh");
    let identity = created.identity().unwrap();
    drop(created);

    let reopened = TruthStore::open_or_init(&p1).unwrap();
    check_truth(&reopened, "open_or_init_existing");
    drop(reopened);

    let plain = TruthStore::open(&p1.store_db()).unwrap();
    check_truth(&plain, "open");
    drop(plain);

    let (idx_fresh, _) = IndexStore::open(&p1, &identity).unwrap();
    check_index(&idx_fresh, "index_fresh");
    drop(idx_fresh);

    let (idx_reopen, _) = IndexStore::open(&p1, &identity).unwrap();
    check_index(&idx_reopen, "index_reopen");
    drop(idx_reopen);

    let tmp2 = tempfile::tempdir().unwrap();
    let p2 = SiltbedPaths::from_root(tmp2.path());
    let initialized = TruthStore::init_new(&p2).unwrap();
    check_truth(&initialized, "init_new");
}

#[test]
fn m2b_wal_check_header_byte_flips_reject_without_modifying_root() {
    let base = store_with_a_purge_in_its_wal();
    let base_db = fs::read(base.paths.store_db()).unwrap();
    let base_wal = fs::read(base.paths.store_db_wal()).unwrap();
    assert!(base_wal.len() > 32);

    let cases: Vec<(usize, u8)> = (0..32usize)
        .flat_map(|offset| [(offset, 0x01u8), (offset, 0x80u8)])
        .collect();
    let worker_count = 8usize;
    let chunk_size = cases.len().div_ceil(worker_count);
    std::thread::scope(|scope| {
        for chunk in cases.chunks(chunk_size) {
            let base_db = &base_db;
            let base_wal = &base_wal;
            scope.spawn(move || {
                for &(offset, mask) in chunk {
                    let dir = tempfile::tempdir().unwrap();
                    let paths = SiltbedPaths::from_root(dir.path());
                    fs::write(paths.store_db(), base_db).unwrap();
                    let mut wal = base_wal.clone();
                    wal[offset] ^= mask;
                    fs::write(paths.store_db_wal(), &wal).unwrap();

                    let before = dir_byte_snapshot(dir.path());
                    let err = TruthStore::open_or_init(&paths).err().unwrap_or_else(|| {
                        panic!("expected StoreCorrupt for header byte {offset} mask {mask:#x}")
                    });
                    assert!(
                        matches!(
                            err,
                            StoreError::StoreCorrupt {
                                reason: "wal_header"
                            }
                        ),
                        "byte={offset} mask={mask:#x}: {err:?}"
                    );
                    assert_eq!(
                        dir_byte_snapshot(dir.path()),
                        before,
                        "byte={offset} mask={mask:#x}: root modified or -shm created"
                    );
                }
            });
        }
    });
}

fn read_event_state(store: &TruthStore) -> Vec<(String, String)> {
    let mut stmt = store
        .connection()
        .prepare("SELECT dedupe_key, text FROM events ORDER BY dedupe_key")
        .unwrap();
    stmt.query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
        .unwrap()
        .map(Result::unwrap)
        .collect()
}

struct MultiCommitWalFixture {
    db_bytes: Vec<u8>,
    wal_bytes: Vec<u8>,
    page_size: usize,
    states: Vec<Vec<(String, String)>>,
}

fn build_multi_commit_wal_fixture() -> MultiCommitWalFixture {
    let tmp = tempfile::tempdir().unwrap();
    let paths = SiltbedPaths::from_root(tmp.path());
    let mut store = TruthStore::open_or_init(&paths).unwrap();
    let pid = unwrap_resolved(
        store
            .ensure_project(
                &ProjectIdentity {
                    cwd: Some("/repo/wal-multi".into()),
                    ..ProjectIdentity::default()
                },
                1_000,
            )
            .unwrap(),
    )
    .project_id;
    assert!(store.checkpoint_wal_truncate().unwrap());

    // Disable autocheckpoint and hold a reader snapshot so all 6 commits stay in the WAL.
    store
        .connection()
        .pragma_update(None, "wal_autocheckpoint", 0)
        .unwrap();
    let reader = Connection::open_with_flags(
        paths.store_db(),
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .unwrap();
    reader.execute_batch("BEGIN DEFERRED").unwrap();
    let _: i64 = reader
        .query_row("SELECT count(*) FROM events", [], |r| r.get(0))
        .unwrap();

    let mut states = vec![read_event_state(&store)];
    let payload_lens = [40usize, 10_000, 26_000, 60, 18_000, 34_000];
    let mut cursor = None;
    for (idx, payload_len) in payload_lens.into_iter().enumerate() {
        let mut sess = make_session("s-wal-multi");
        sess.project_id = Some(pid.clone());
        let text = format!(
            "commit-{idx}-{}",
            char::from(b'a' + u8::try_from(idx).unwrap())
                .to_string()
                .repeat(payload_len)
        );
        let ev = make_event(
            "claude_code",
            "s-wal-multi",
            &format!("dk-wal-{idx}"),
            i64::try_from(idx).unwrap(),
            &text,
        );
        let next = make_cursor(u64::try_from(idx + 1).unwrap());
        let batch = IngestBatch {
            provider: "claude_code".into(),
            locator: "/logs/wal-multi.jsonl".into(),
            expected_cursor: cursor,
            next_cursor: next.clone(),
            fingerprint: None,
            parser_version: 1,
            author_rule_version: 1,
            file: None,
            reread: false,
            sessions: vec![sess],
            events: vec![ev],
            issues: Vec::new(),
        };
        assert!(matches!(
            store
                .ingest_batch(&batch, 2_000 + i64::try_from(idx).unwrap())
                .unwrap(),
            IngestOutcome::Applied(_)
        ));
        cursor = Some(next);
        states.push(read_event_state(&store));
    }

    let page_size = usize::try_from(
        store
            .connection()
            .pragma_query_value::<i64, _>(None, "page_size", |r| r.get(0))
            .unwrap(),
    )
    .unwrap();
    let db_bytes = fs::read(paths.store_db()).unwrap();
    let wal_bytes = fs::read(paths.store_db_wal()).unwrap();
    drop(reader);
    drop(store);
    MultiCommitWalFixture {
        db_bytes,
        wal_bytes,
        page_size,
        states,
    }
}

#[test]
fn m2b_wal_check_multi_commit_random_frame_bit_flips() {
    let MultiCommitWalFixture {
        db_bytes,
        wal_bytes,
        page_size,
        states,
    } = build_multi_commit_wal_fixture();
    let frame_size = 24 + page_size;
    let total_frames = (wal_bytes.len() - 32) / frame_size;
    assert_eq!(wal_bytes.len(), 32 + total_frames * frame_size);

    // Independently locate every commit frame and confirm >= 5 commits with varying frame counts.
    let mut is_commit = Vec::with_capacity(total_frames);
    let mut commit_frame_counts = Vec::new();
    let mut frames_in_cur_commit = 0usize;
    for f in 0..total_frames {
        let hdr = &wal_bytes[32 + f * frame_size..32 + f * frame_size + 24];
        let db_size = u32::from_be_bytes([hdr[4], hdr[5], hdr[6], hdr[7]]);
        frames_in_cur_commit += 1;
        let commit = db_size != 0;
        is_commit.push(commit);
        if commit {
            commit_frame_counts.push(frames_in_cur_commit);
            frames_in_cur_commit = 0;
        }
    }
    assert!(
        commit_frame_counts.len() >= 5,
        "expected >= 5 commits, got {commit_frame_counts:?}"
    );
    let unique_counts: std::collections::BTreeSet<usize> =
        commit_frame_counts.iter().copied().collect();
    assert!(
        unique_counts.len() >= 3,
        "expected varying commit frame counts, got {commit_frame_counts:?}"
    );

    let mut rng: u64 = 0x5117_0029_CAFE_BABE;
    let mut next_u64 = || -> u64 {
        rng ^= rng << 13;
        rng ^= rng >> 7;
        rng ^= rng << 17;
        rng
    };

    let frame_area_len = wal_bytes.len() - 32;
    let mut cases = Vec::with_capacity(320);
    for _ in 0..320 {
        let rel = usize::try_from(next_u64() % u64::try_from(frame_area_len).unwrap()).unwrap();
        let bit = u8::try_from(next_u64() % 8).unwrap();
        let byte_offset = 32 + rel;
        let frame_idx = rel / frame_size;
        let commits_after = is_commit[frame_idx + 1..].iter().filter(|&&c| c).count();
        cases.push((byte_offset, bit, frame_idx, commits_after));
    }

    let must_reject_count = cases.iter().filter(|c| c.3 >= 2).count();
    let tail_count = cases.iter().filter(|c| c.3 < 2).count();
    assert!(must_reject_count > 50 && tail_count > 20);

    let worker_count = 8usize;
    let chunk_size = cases.len().div_ceil(worker_count);
    std::thread::scope(|scope| {
        for chunk in cases.chunks(chunk_size) {
            let db_bytes = &db_bytes;
            let wal_bytes = &wal_bytes;
            let states = &states;
            scope.spawn(move || {
                for &(byte_offset, bit, frame_idx, commits_after) in chunk {
                    let dir = tempfile::tempdir().unwrap();
                    let paths = SiltbedPaths::from_root(dir.path());
                    fs::write(paths.store_db(), db_bytes).unwrap();
                    let mut wal = wal_bytes.clone();
                    wal[byte_offset] ^= 1u8 << bit;
                    fs::write(paths.store_db_wal(), &wal).unwrap();

                    let before = dir_byte_snapshot(dir.path());
                    match TruthStore::open_or_init(&paths) {
                        Err(StoreError::StoreCorrupt {
                            reason: "wal_frames",
                        }) => {
                            assert_eq!(
                                dir_byte_snapshot(dir.path()),
                                before,
                                "rejected frame={frame_idx} offset={byte_offset} modified root"
                            );
                        }
                        Err(other) => {
                            panic!(
                                "unexpected error at frame={frame_idx} offset={byte_offset}: {other:?}"
                            );
                        }
                        Ok(store) => {
                            assert!(
                                commits_after < 2,
                                "must reject when commits_after={commits_after} >= 2 (frame={frame_idx}, offset={byte_offset})"
                            );
                            let actual = read_event_state(&store);
                            assert!(
                                states.contains(&actual),
                                "opened state did not match any committed snapshot (frame={frame_idx}, offset={byte_offset})"
                            );
                        }
                    }
                }
            });
        }
    });
}

fn assert_wal_reuse_old_salt_tail_accepted() {
    let src = tempfile::tempdir().unwrap();
    let src_paths = SiltbedPaths::from_root(src.path());
    let mut store = TruthStore::open_or_init(&src_paths).unwrap();
    store
        .connection()
        .pragma_update(None, "wal_autocheckpoint", 0)
        .unwrap();
    let pid = unwrap_resolved(
        store
            .ensure_project(
                &ProjectIdentity {
                    cwd: Some("/repo/wal-reuse".into()),
                    ..ProjectIdentity::default()
                },
                1_000,
            )
            .unwrap(),
    )
    .project_id;
    // Cycle 1: many large frames.
    for i in 0..5i64 {
        let mut sess = make_session(&format!("reuse-old-{i}"));
        sess.project_id = Some(pid.clone());
        let ev = make_event(
            "claude_code",
            &format!("reuse-old-{i}"),
            &format!("dk-ro-{i}"),
            i,
            &"Z".repeat(20_000),
        );
        let batch = IngestBatch {
            provider: "claude_code".into(),
            locator: format!("/logs/ro-{i}.jsonl"),
            expected_cursor: None,
            next_cursor: make_cursor(1),
            fingerprint: None,
            parser_version: 1,
            author_rule_version: 1,
            file: None,
            reread: false,
            sessions: vec![sess],
            events: vec![ev],
            issues: Vec::new(),
        };
        store.ingest_batch(&batch, 2_000 + i).unwrap();
    }
    // Checkpoint with RESTART so WAL file is NOT truncated, then write 2 tiny commits.
    let _: (i64, i64, i64) = store
        .connection()
        .query_row("PRAGMA wal_checkpoint(RESTART)", [], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?))
        })
        .unwrap();
    let reader = Connection::open_with_flags(
        src_paths.store_db(),
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .unwrap();
    reader.execute_batch("BEGIN DEFERRED").unwrap();
    let _: i64 = reader
        .query_row("SELECT count(*) FROM events", [], |r| r.get(0))
        .unwrap();
    for i in 0..2i64 {
        let mut sess = make_session(&format!("reuse-new-{i}"));
        sess.project_id = Some(pid.clone());
        let ev = make_event(
            "claude_code",
            &format!("reuse-new-{i}"),
            &format!("dk-rn-{i}"),
            i,
            "tiny",
        );
        let batch = IngestBatch {
            provider: "claude_code".into(),
            locator: format!("/logs/rn-{i}.jsonl"),
            expected_cursor: None,
            next_cursor: make_cursor(1),
            fingerprint: None,
            parser_version: 1,
            author_rule_version: 1,
            file: None,
            reread: false,
            sessions: vec![sess],
            events: vec![ev],
            issues: Vec::new(),
        };
        store.ingest_batch(&batch, 3_000 + i).unwrap();
    }
    let dst = tempfile::tempdir().unwrap();
    let dst_paths = SiltbedPaths::from_root(dst.path());
    fs::copy(src_paths.store_db(), dst_paths.store_db()).unwrap();
    fs::copy(src_paths.store_db_wal(), dst_paths.store_db_wal()).unwrap();
    drop(reader);
    drop(store);

    let reopened = TruthStore::open_or_init(&dst_paths).unwrap();
    let count: i64 = reopened
        .connection()
        .query_row("SELECT count(*) FROM events", [], |r| r.get(0))
        .unwrap();
    assert_eq!(count, 7);
}

fn assert_uncommitted_spill_wal_accepted() {
    let src = tempfile::tempdir().unwrap();
    let src_paths = SiltbedPaths::from_root(src.path());
    let mut store = TruthStore::open_or_init(&src_paths).unwrap();
    let _ = seed_one_event(&mut store, "committed", 1_000);
    assert!(store.checkpoint_wal_truncate().unwrap());
    store
        .connection()
        .pragma_update(None, "cache_size", -16)
        .unwrap();
    store.connection().execute_batch("BEGIN IMMEDIATE").unwrap();
    for i in 0..30i64 {
        store
            .connection()
            .execute(
                "INSERT INTO projects(id, name, kind, no_egress, allow_l1_sync, created_at)
                 VALUES (?1, ?2, 'dir', 0, 0, 2000)",
                rusqlite::params![format!("spill-{i}"), "S".repeat(4_000)],
            )
            .unwrap();
    }
    assert!(
        fs::metadata(src_paths.store_db_wal()).unwrap().len() > 32,
        "expected uncommitted spill frames in WAL"
    );
    let dst = tempfile::tempdir().unwrap();
    let dst_paths = SiltbedPaths::from_root(dst.path());
    fs::copy(src_paths.store_db(), dst_paths.store_db()).unwrap();
    fs::copy(src_paths.store_db_wal(), dst_paths.store_db_wal()).unwrap();
    store.connection().execute_batch("ROLLBACK").unwrap();
    drop(store);

    let reopened = TruthStore::open_or_init(&dst_paths).unwrap();
    let spill_count: i64 = reopened
        .connection()
        .query_row(
            "SELECT count(*) FROM projects WHERE id LIKE 'spill-%'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(spill_count, 0);
}

#[test]
fn m2b_wal_check_normal_cases_and_page_size_mismatch() {
    let MultiCommitWalFixture {
        db_bytes,
        wal_bytes,
        page_size,
        states,
    } = build_multi_commit_wal_fixture();
    let frame_size = 24 + page_size;
    let total_frames = (wal_bytes.len() - 32) / frame_size;

    // Locate the start of the last commit so we can simulate partial last-commit writes.
    let mut prev_commit_frame = 0usize;
    for f in 0..total_frames - 1 {
        let hdr = &wal_bytes[32 + f * frame_size..32 + f * frame_size + 24];
        if u32::from_be_bytes([hdr[4], hdr[5], hdr[6], hdr[7]]) != 0 {
            prev_commit_frame = f;
        }
    }
    let last_commit_start = 32 + (prev_commit_frame + 1) * frame_size;

    // 1. Truncated at various bytes (header <= 32, partial frame 0, mid-last-commit).
    for trunc_len in [
        0usize,
        1,
        16,
        31,
        32,
        33,
        55,
        56,
        100,
        last_commit_start,
        last_commit_start + 12,
        last_commit_start + 24,
        last_commit_start + frame_size / 2,
        wal_bytes.len() - 1,
    ] {
        let dir = tempfile::tempdir().unwrap();
        let paths = SiltbedPaths::from_root(dir.path());
        fs::write(paths.store_db(), &db_bytes).unwrap();
        fs::write(paths.store_db_wal(), &wal_bytes[..trunc_len]).unwrap();
        let store = TruthStore::open_or_init(&paths)
            .unwrap_or_else(|e| panic!("trunc_len={trunc_len} falsely rejected: {e:?}"));
        assert!(states.contains(&read_event_state(&store)));
    }

    // 2. Trailing zero-filled last commit.
    {
        let dir = tempfile::tempdir().unwrap();
        let paths = SiltbedPaths::from_root(dir.path());
        fs::write(paths.store_db(), &db_bytes).unwrap();
        let mut wal = wal_bytes.clone();
        wal[last_commit_start..].fill(0);
        fs::write(paths.store_db_wal(), &wal).unwrap();
        let store = TruthStore::open_or_init(&paths).unwrap();
        assert!(states.contains(&read_event_state(&store)));
    }

    // 3. Trailing frames replaced with old-salt content.
    {
        let dir = tempfile::tempdir().unwrap();
        let paths = SiltbedPaths::from_root(dir.path());
        fs::write(paths.store_db(), &db_bytes).unwrap();
        let mut wal = wal_bytes.clone();
        let old_salt1 = u32::from_be_bytes([wal[16], wal[17], wal[18], wal[19]]).wrapping_sub(1);
        for f in (prev_commit_frame + 1)..total_frames {
            let off = 32 + f * frame_size;
            wal[off + 8..off + 12].copy_from_slice(&old_salt1.to_be_bytes());
        }
        fs::write(paths.store_db_wal(), &wal).unwrap();
        let store = TruthStore::open_or_init(&paths).unwrap();
        assert!(states.contains(&read_event_state(&store)));
    }

    // 4. WAL reuse leaving old-salt frames after new commits.
    assert_wal_reuse_old_salt_tail_accepted();

    // 5. Uncommitted spill frames (small cache_size spilling uncommitted pages to WAL).
    assert_uncommitted_spill_wal_accepted();

    // 6. Page size mismatch (swap WAL from an 8192-byte-page database onto our 4096-byte store).
    {
        let other = tempfile::tempdir().unwrap();
        let other_db = other.path().join("other.db");
        let conn = Connection::open(&other_db).unwrap();
        conn.execute_batch(
            "PRAGMA page_size = 8192;
             PRAGMA journal_mode = WAL;
             PRAGMA wal_autocheckpoint = 0;
             CREATE TABLE t(x TEXT);
             INSERT INTO t VALUES ('hello');",
        )
        .unwrap();
        let other_wal = fs::read(other.path().join("other.db-wal")).unwrap();
        assert!(other_wal.len() > 32);
        drop(conn);

        let dir = tempfile::tempdir().unwrap();
        let paths = SiltbedPaths::from_root(dir.path());
        fs::write(paths.store_db(), &db_bytes).unwrap();
        fs::write(paths.store_db_wal(), &other_wal).unwrap();
        let before = dir_byte_snapshot(dir.path());
        let err = TruthStore::open_or_init(&paths).err().unwrap();
        assert!(
            matches!(
                err,
                StoreError::StoreCorrupt {
                    reason: "wal_header"
                }
            ),
            "{err:?}"
        );
        assert_eq!(dir_byte_snapshot(dir.path()), before);
    }
}

#[test]
fn m2b_wal_check_concurrent_writer_does_not_false_positive() {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::time::{Duration, Instant};

    let tmp = tempfile::tempdir().unwrap();
    let paths = SiltbedPaths::from_root(tmp.path());
    let mut store = TruthStore::open_or_init(&paths).unwrap();
    store
        .connection()
        .execute_batch(
            "PRAGMA wal_autocheckpoint = 0;
             PRAGMA synchronous = OFF;
             PRAGMA fullfsync = OFF;
             PRAGMA checkpoint_fullfsync = OFF;",
        )
        .unwrap();
    let page_size = u32::try_from(
        store
            .connection()
            .pragma_query_value::<i64, _>(None, "page_size", |r| r.get(0))
            .unwrap(),
    )
    .unwrap();
    let pid = unwrap_resolved(
        store
            .ensure_project(
                &ProjectIdentity {
                    cwd: Some("/repo/wal-conc".into()),
                    ..ProjectIdentity::default()
                },
                1_000,
            )
            .unwrap(),
    )
    .project_id;

    let stop = Arc::new(AtomicBool::new(false));
    let cycles = Arc::new(AtomicUsize::new(0));
    let stop_writer = Arc::clone(&stop);
    let cycles_writer = Arc::clone(&cycles);
    let wal_path = paths.store_db_wal();

    let writer = std::thread::spawn(move || {
        let mut seq = 0i64;
        // Repeatedly write multi-commit bursts and RESTART-checkpoint the WAL so header salts and
        // early frames are constantly rewritten over older frames.
        while !stop_writer.load(Ordering::Relaxed) {
            for burst in 0..5i64 {
                seq += 1;
                let tx = store.write_tx().unwrap();
                tx.execute(
                    "INSERT INTO projects(id, name, kind, no_egress, allow_l1_sync, created_at)
                     VALUES (?1, ?2, 'dir', 0, 0, ?3)",
                    rusqlite::params![
                        format!("conc-{seq}"),
                        format!(
                            "payload-{seq}-{}",
                            "X".repeat(if burst == 0 { 200 } else { 8_000 })
                        ),
                        2_000 + seq
                    ],
                )
                .unwrap();
                tx.commit().unwrap();
            }
            let _: (i64, i64, i64) = store
                .connection()
                .query_row("PRAGMA wal_checkpoint(RESTART)", [], |r| {
                    Ok((r.get(0)?, r.get(1)?, r.get(2)?))
                })
                .unwrap();
            cycles_writer.fetch_add(1, Ordering::Relaxed);
        }
        drop(pid);
        store
    });

    let deadline = Instant::now() + Duration::from_secs(2);
    let mut checks = 0usize;
    while Instant::now() < deadline || cycles.load(Ordering::Relaxed) < 10 {
        if Instant::now() >= deadline + Duration::from_secs(3) {
            break;
        }
        crate::wal_check::verify_wal(&wal_path, page_size).unwrap_or_else(|err| {
            panic!("concurrent writer caused false positive at check {checks}: {err:?}")
        });
        checks += 1;
    }

    stop.store(true, Ordering::Relaxed);
    let store = writer.join().unwrap();
    assert!(
        checks >= 50,
        "expected many concurrent checks, got {checks}"
    );
    assert!(
        cycles.load(Ordering::Relaxed) >= 5,
        "expected multiple WAL cycles"
    );
    assert!(store.integrity_check().unwrap());
}

#[test]
#[allow(clippy::too_many_lines)]
fn m2b_wal_check_first_bad_frame_is_commit_frame_in_two_commit_wal() {
    let tmp = tempfile::tempdir().unwrap();
    let paths = SiltbedPaths::from_root(tmp.path());
    let mut store = TruthStore::open_or_init(&paths).unwrap();
    let pid = unwrap_resolved(
        store
            .ensure_project(
                &ProjectIdentity {
                    cwd: Some("/repo/wal-two-commits".into()),
                    ..ProjectIdentity::default()
                },
                1_000,
            )
            .unwrap(),
    )
    .project_id;
    assert!(store.checkpoint_wal_truncate().unwrap());

    // Keep both commits strictly inside the WAL.
    store
        .connection()
        .pragma_update(None, "wal_autocheckpoint", 0)
        .unwrap();
    let reader = Connection::open_with_flags(
        paths.store_db(),
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .unwrap();
    reader.execute_batch("BEGIN DEFERRED").unwrap();
    let _: i64 = reader
        .query_row("SELECT count(*) FROM events", [], |r| r.get(0))
        .unwrap();

    let commit_event =
        |store: &mut TruthStore, idx: i64, cursor: Option<siltbed_core::ingest::SourceCursor>| {
            let mut sess = make_session("s-wal-two");
            sess.project_id = Some(pid.clone());
            let ev = make_event(
                "claude_code",
                "s-wal-two",
                &format!("dk-two-{idx}"),
                idx,
                &format!("commit-{idx}-payload"),
            );
            let next = make_cursor(u64::try_from(idx + 1).unwrap());
            let batch = IngestBatch {
                provider: "claude_code".into(),
                locator: "/logs/wal-two.jsonl".into(),
                expected_cursor: cursor,
                next_cursor: next.clone(),
                fingerprint: None,
                parser_version: 1,
                author_rule_version: 1,
                file: None,
                reread: false,
                sessions: vec![sess],
                events: vec![ev],
                issues: Vec::new(),
            };
            assert!(matches!(
                store.ingest_batch(&batch, 2_000 + idx).unwrap(),
                IngestOutcome::Applied(_)
            ));
            next
        };

    let c1 = commit_event(&mut store, 0, None);
    let state_after_first = read_event_state(&store);
    let _c2 = commit_event(&mut store, 1, Some(c1));
    let state_after_second = read_event_state(&store);
    assert_eq!(state_after_first.len(), 1);
    assert_eq!(state_after_second.len(), 2);

    let page_size = usize::try_from(
        store
            .connection()
            .pragma_query_value::<i64, _>(None, "page_size", |r| r.get(0))
            .unwrap(),
    )
    .unwrap();
    let db_bytes = fs::read(paths.store_db()).unwrap();
    let wal_bytes = fs::read(paths.store_db_wal()).unwrap();
    drop(reader);
    drop(store);

    let frame_size = 24 + page_size;
    assert!(wal_bytes.len() > 32);
    assert_eq!((wal_bytes.len() - 32) % frame_size, 0);
    let total_frames = (wal_bytes.len() - 32) / frame_size;
    let hdr_salt1 =
        u32::from_be_bytes([wal_bytes[16], wal_bytes[17], wal_bytes[18], wal_bytes[19]]);
    let hdr_salt2 =
        u32::from_be_bytes([wal_bytes[20], wal_bytes[21], wal_bytes[22], wal_bytes[23]]);

    let mut commit_frames = Vec::new();
    for f in 0..total_frames {
        let hdr = &wal_bytes[32 + f * frame_size..32 + f * frame_size + 24];
        let db_size = u32::from_be_bytes([hdr[4], hdr[5], hdr[6], hdr[7]]);
        let s1 = u32::from_be_bytes([hdr[8], hdr[9], hdr[10], hdr[11]]);
        let s2 = u32::from_be_bytes([hdr[12], hdr[13], hdr[14], hdr[15]]);
        if db_size != 0 && s1 == hdr_salt1 && s2 == hdr_salt2 {
            commit_frames.push(f);
        }
    }
    assert_eq!(
        commit_frames.len(),
        2,
        "expected exactly 2 commits in WAL, got {commit_frames:?}"
    );
    let [first_commit_frame, second_commit_frame] = [commit_frames[0], commit_frames[1]];

    // Sanity check: intact WAL opens with both commits.
    {
        let dir = tempfile::tempdir().unwrap();
        let p = SiltbedPaths::from_root(dir.path());
        fs::write(p.store_db(), &db_bytes).unwrap();
        fs::write(p.store_db_wal(), &wal_bytes).unwrap();
        let reopened = TruthStore::open_or_init(&p).unwrap();
        assert_eq!(read_event_state(&reopened), state_after_second);
    }

    // Corrupt page data (offset 24) and frame checksum (offset 16), leaving commit marker (4..8)
    // and salts (8..16) untouched.
    for (label, rel_offset) in [("page_data", 24usize), ("frame_checksum", 16usize)] {
        // 1. Corrupt the first commit's commit frame: it is the first invalid frame and only one
        //    commit frame follows it, so counting inclusively sees 2 same-salt commits -> reject.
        {
            let dir = tempfile::tempdir().unwrap();
            let p = SiltbedPaths::from_root(dir.path());
            fs::write(p.store_db(), &db_bytes).unwrap();
            let mut bad = wal_bytes.clone();
            bad[32 + first_commit_frame * frame_size + rel_offset] ^= 0x01;
            fs::write(p.store_db_wal(), &bad).unwrap();

            let before = dir_byte_snapshot(dir.path());
            let err = TruthStore::open_or_init(&p)
                .err()
                .unwrap_or_else(|| panic!("{label}: corrupting first commit frame must reject"));
            assert!(
                matches!(
                    err,
                    StoreError::StoreCorrupt {
                        reason: "wal_frames"
                    }
                ),
                "{label}: {err:?}"
            );
            assert_eq!(
                dir_byte_snapshot(dir.path()),
                before,
                "{label}: rejected open must not modify root"
            );
        }

        // 2. Control: corrupt the second (final) commit's commit frame -> opens cleanly with the
        //    exact state after the first commit.
        {
            let dir = tempfile::tempdir().unwrap();
            let p = SiltbedPaths::from_root(dir.path());
            fs::write(p.store_db(), &db_bytes).unwrap();
            let mut bad = wal_bytes.clone();
            bad[32 + second_commit_frame * frame_size + rel_offset] ^= 0x01;
            fs::write(p.store_db_wal(), &bad).unwrap();

            let reopened = TruthStore::open_or_init(&p)
                .unwrap_or_else(|e| panic!("{label}: corrupting final commit frame failed: {e:?}"));
            assert_eq!(
                read_event_state(&reopened),
                state_after_first,
                "{label}: control open should see state after commit 1"
            );
        }
    }
}
