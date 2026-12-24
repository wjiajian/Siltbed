//! Tests for `create_backup`, `list_backups`, `rotate_backups`, and `restore_backup`,
//! including concurrent WAL writers, permission bits, symlink safety, corruption rejection,
//! epoch bumping, tombstone preservation, and mid-flight failure recovery (§3.11, §4 M2b).

use std::fs;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use rusqlite::{Connection, OpenFlags};
use siltbed_core::ids::ProjectId;
use siltbed_core::paths::SiltbedPaths;

use super::m2a_ingest::{make_cursor, make_event, make_session, unwrap_resolved};
use super::{base_project_req, unwrap_written};
use crate::backup::{
    BackupFault, RestoreFault, create_backup_with_fault, restore_backup_with_fault,
};
use crate::{
    BackupOutcome, DEFAULT_BACKUP_KEEP, IndexMismatchReason, IndexOpenOutcome, IndexStore,
    IngestBatch, IngestOutcome, MAX_BACKUP_TIMESTAMP_MS, ProjectIdentity, PurgeOutcome,
    PurgeTarget, RememberOutcome, StoreError, TruthStore, create_backup, list_backups,
    restore_backup, rotate_backups,
};

struct ModeGuard {
    path: PathBuf,
    restore_mode: u32,
}

impl ModeGuard {
    fn set(path: &Path, new_mode: u32, restore_mode: u32) -> Self {
        fs::set_permissions(path, fs::Permissions::from_mode(new_mode)).unwrap();
        Self {
            path: path.to_path_buf(),
            restore_mode,
        }
    }
}

impl Drop for ModeGuard {
    fn drop(&mut self) {
        let _ = fs::set_permissions(&self.path, fs::Permissions::from_mode(self.restore_mode));
    }
}

fn file_mode(path: &Path) -> u32 {
    fs::symlink_metadata(path).unwrap().permissions().mode() & 0o777
}

fn contains_bytes(haystack: &[u8], needle: &[u8]) -> bool {
    !needle.is_empty() && haystack.windows(needle.len()).any(|w| w == needle)
}

fn create_proj(store: &mut TruthStore, cwd: &str, now_ms: i64) -> ProjectId {
    unwrap_resolved(
        store
            .ensure_project(
                &ProjectIdentity {
                    cwd: Some(cwd.into()),
                    ..ProjectIdentity::default()
                },
                now_ms,
            )
            .unwrap(),
    )
    .project_id
}

#[test]
fn m2b_backup_permissions_metadata_listing_and_no_deleted_bytes() {
    let tmp = tempfile::tempdir().unwrap();
    let paths = SiltbedPaths::from_root(tmp.path().join("sb"));
    let mut store = TruthStore::open_or_init(&paths).unwrap();
    let pid = create_proj(&mut store, "/repo/bak1", 1_000);

    let secret_phrase = "EPHEMERAL_PURGED_BACKUP_SENTINEL_774411";
    let kept_phrase = "SURVIVING_BACKUP_SENTINEL_885522";

    let mut sess = make_session("s-bak");
    sess.project_id = Some(pid.clone());
    let ev1 = make_event("claude_code", "s-bak", "dk-del", 0, secret_phrase);
    let ev2 = make_event("claude_code", "s-bak", "dk-keep", 1, kept_phrase);
    let batch = IngestBatch {
        provider: "claude_code".into(),
        locator: "/logs/bak.jsonl".into(),
        expected_cursor: None,
        next_cursor: make_cursor(100),
        fingerprint: None,
        parser_version: 1,
        author_rule_version: 1,
        file: None,
        reread: false,
        sessions: vec![sess],
        events: vec![ev1, ev2],
        issues: Vec::new(),
    };
    assert!(matches!(
        store.ingest_batch(&batch, 1_500).unwrap(),
        IngestOutcome::Applied(_)
    ));

    // Hold a reader open so purge cannot truncate WAL; VACUUM INTO must still exclude deleted bytes.
    let reader = Connection::open_with_flags(
        paths.store_db(),
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .unwrap();
    reader.execute_batch("BEGIN DEFERRED").unwrap();
    let _: i64 = reader
        .query_row("SELECT count(*) FROM events", [], |r| r.get(0))
        .unwrap();

    let ev1_id = super::event_id(&store, "dk-del");
    let PurgeOutcome::Purged(purge_report) =
        store.purge(&PurgeTarget::Event(ev1_id), 2_000).unwrap()
    else {
        panic!("expected purged");
    };
    assert!(!purge_report.wal_truncated);

    let ts1 = 1_700_000_000_123i64;
    let BackupOutcome::Created(info1) = create_backup(&store, &paths, ts1).unwrap() else {
        panic!("expected Created");
    };
    assert_eq!(info1.file_name, "store-1700000000123.db");
    assert_eq!(
        info1.path,
        paths.backups_dir().join("store-1700000000123.db")
    );
    assert_eq!(info1.timestamp_ms, ts1);
    assert!(info1.size_bytes > 0);
    assert_eq!(file_mode(&paths.backups_dir()), 0o700);
    assert_eq!(file_mode(&info1.path), 0o600);

    // No temp or WAL/SHM sidecar left inside backups/.
    let entries: Vec<String> = fs::read_dir(paths.backups_dir())
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    assert_eq!(entries, vec!["store-1700000000123.db"]);

    let bak_bytes = fs::read(&info1.path).unwrap();
    assert!(!contains_bytes(&bak_bytes, secret_phrase.as_bytes()));
    assert!(contains_bytes(&bak_bytes, kept_phrase.as_bytes()));

    let ro = TruthStore::open_read_only(&info1.path).unwrap();
    assert_eq!(
        ro.schema_version().unwrap(),
        store.schema_version().unwrap()
    );
    assert_eq!(ro.store_id().unwrap(), store.store_id().unwrap());
    assert_eq!(ro.store_epoch().unwrap(), store.store_epoch().unwrap());
    assert!(ro.integrity_check().unwrap());

    let ts2 = 1_700_000_000_999i64;
    let reader2 = TruthStore::open_read_only(&paths.store_db()).unwrap();
    let BackupOutcome::Created(info2) = create_backup(&reader2, &paths, ts2).unwrap() else {
        panic!("a read-only connection is enough to back up");
    };
    let listed = list_backups(&paths).unwrap();
    assert_eq!(listed, vec![info2, info1]);

    drop(reader);
}

#[test]
fn m2b_backup_returns_source_corrupt_without_creating_or_deleting_backups() {
    let tmp = tempfile::tempdir().unwrap();
    let paths = SiltbedPaths::from_root(tmp.path().join("sb"));
    let mut store = TruthStore::open_or_init(&paths).unwrap();
    let pid = create_proj(&mut store, "/repo/corrupt-src", 1_000);

    // Write enough rows to allocate multiple database pages past page 1 and meta.
    let mut sess = make_session("s-many");
    sess.project_id = Some(pid);
    let mut events = Vec::new();
    for i in 0..120 {
        events.push(make_event(
            "claude_code",
            "s-many",
            &format!("dk-{i}"),
            i,
            &format!("payload-block-{i}-{}", "x".repeat(400)),
        ));
    }
    let batch = IngestBatch {
        provider: "claude_code".into(),
        locator: "/logs/many.jsonl".into(),
        expected_cursor: None,
        next_cursor: make_cursor(1_000),
        fingerprint: None,
        parser_version: 1,
        author_rule_version: 1,
        file: None,
        reread: false,
        sessions: vec![sess],
        events,
        issues: Vec::new(),
    };
    assert!(matches!(
        store.ingest_batch(&batch, 1_500).unwrap(),
        IngestOutcome::Applied(_)
    ));

    let BackupOutcome::Created(existing_bak) =
        create_backup(&store, &paths, 1_700_000_001_000).unwrap()
    else {
        panic!("expected good initial backup");
    };
    let existing_bytes = fs::read(&existing_bak.path).unwrap();
    drop(store);

    // Corrupt a deep data page (last page of store.db) while keeping page 1 & meta intact,
    // so open succeeds and create_backup's quick_check catches the corruption.
    let mut raw = fs::read(paths.store_db()).unwrap();
    assert!(raw.len() >= 16_384, "expected multi-page database");
    let start = raw.len() - 4096;
    for b in &mut raw[start..start + 512] {
        *b ^= 0xA5;
    }
    fs::write(paths.store_db(), &raw).unwrap();

    let corrupt_store = TruthStore::open_or_init(&paths).unwrap();
    let outcome = create_backup(&corrupt_store, &paths, 1_700_000_002_000).unwrap();
    assert_eq!(outcome, BackupOutcome::SourceCorrupt);

    let listed = list_backups(&paths).unwrap();
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].file_name, existing_bak.file_name);
    assert_eq!(fs::read(&existing_bak.path).unwrap(), existing_bytes);
}

fn has_non_empty_backup_temp_file(backups_dir: &Path) -> bool {
    let Ok(entries) = fs::read_dir(backups_dir) else {
        return false;
    };
    entries.flatten().any(|entry| {
        entry
            .file_name()
            .to_str()
            .is_some_and(|name| name.starts_with(".store-") && name.ends_with(".db.tmp"))
            && entry.metadata().is_ok_and(|meta| meta.len() > 0)
    })
}

#[test]
#[allow(clippy::too_many_lines)]
fn m2b_backup_under_concurrent_wal_writer_yields_consistent_snapshots() {
    #[derive(Default)]
    struct SyncState {
        vacuum_in_progress: bool,
        writer_done: bool,
        backup_finished: bool,
        commits_during_vacuum: usize,
        commits_before_vacuum_resumed: usize,
    }

    let tmp = tempfile::tempdir().unwrap();
    let paths = SiltbedPaths::from_root(tmp.path().join("sb"));
    let mut store = TruthStore::open_or_init(&paths).unwrap();
    let pid = create_proj(&mut store, "/repo/concurrent", 1_000);

    // Seed enough payload (> 2 MiB default pager cache) so VACUUM INTO flushes pages into its
    // temp file mid-execution while the progress handler is running.
    let filler = "concurrent_vacuum_payload_block_".repeat(256); // ~8 KiB
    let mut pre_cursor = None;
    let initial_batches = 200i64;
    for batch_no in 1..=initial_batches {
        let mut sess = make_session("s-conc");
        sess.project_id = Some(pid.clone());
        let e1 = make_event(
            "claude_code",
            "s-conc",
            &format!("pre-{batch_no}-a"),
            batch_no * 2,
            &format!("pre-batch-{batch_no}-a {filler}"),
        );
        let e2 = make_event(
            "claude_code",
            "s-conc",
            &format!("pre-{batch_no}-b"),
            batch_no * 2 + 1,
            &format!("pre-batch-{batch_no}-b {filler}"),
        );
        let next = make_cursor(u64::try_from(batch_no).unwrap());
        let batch = IngestBatch {
            provider: "claude_code".into(),
            locator: "/logs/conc.jsonl".into(),
            expected_cursor: pre_cursor,
            next_cursor: next.clone(),
            fingerprint: None,
            parser_version: 1,
            author_rule_version: 1,
            file: None,
            reread: false,
            sessions: vec![sess],
            events: vec![e1, e2],
            issues: Vec::new(),
        };
        assert!(matches!(
            store.ingest_batch(&batch, 2_000 + batch_no).unwrap(),
            IngestOutcome::Applied(_)
        ));
        pre_cursor = Some(next);
    }

    let sync = Arc::new((Mutex::new(SyncState::default()), Condvar::new()));
    let sync_writer = Arc::clone(&sync);
    let db_path = paths.store_db();
    let pid_writer = pid.clone();
    let concurrent_batches = 5i64;
    let timeout = Duration::from_secs(10);

    let writer = thread::spawn(move || {
        let mut wstore = TruthStore::open(&db_path).unwrap();
        let (lock, cvar) = &*sync_writer;
        let deadline = Instant::now() + timeout;
        {
            let mut st = lock.lock().unwrap();
            while !st.vacuum_in_progress && !st.backup_finished {
                let remaining = deadline.saturating_duration_since(Instant::now());
                assert!(!remaining.is_zero(), "timed out waiting for VACUUM INTO");
                let (guard, wait_res) = cvar.wait_timeout(st, remaining).unwrap();
                st = guard;
                assert!(!wait_res.timed_out(), "timed out waiting for VACUUM INTO");
            }
            assert!(
                st.vacuum_in_progress && !st.backup_finished,
                "backup finished before progress handler observed non-empty temp file"
            );
        }

        let mut cur = pre_cursor;
        for step in 1..=concurrent_batches {
            let pair = initial_batches + step;
            let mut sess = make_session("s-conc");
            sess.project_id = Some(pid_writer.clone());
            let e1 = make_event(
                "claude_code",
                "s-conc",
                &format!("during-{step}-a"),
                pair * 2,
                &format!("DURING_VACUUM_COMMIT_{step}_A"),
            );
            let e2 = make_event(
                "claude_code",
                "s-conc",
                &format!("during-{step}-b"),
                pair * 2 + 1,
                &format!("DURING_VACUUM_COMMIT_{step}_B"),
            );
            let next = make_cursor(u64::try_from(pair).unwrap());
            let batch = IngestBatch {
                provider: "claude_code".into(),
                locator: "/logs/conc.jsonl".into(),
                expected_cursor: cur,
                next_cursor: next.clone(),
                fingerprint: None,
                parser_version: 1,
                author_rule_version: 1,
                file: None,
                reread: false,
                sessions: vec![sess],
                events: vec![e1, e2],
                issues: Vec::new(),
            };
            assert!(matches!(
                wstore.ingest_batch(&batch, 5_000 + step).unwrap(),
                IngestOutcome::Applied(_)
            ));
            cur = Some(next);
            lock.lock().unwrap().commits_during_vacuum += 1;
        }

        let mut st = lock.lock().unwrap();
        st.writer_done = true;
        cvar.notify_all();
    });

    // Pause VACUUM INTO via SQLite's progress handler once its temp file is non-empty, signal
    // the writer thread to commit a batch of transactions, and wait for it before resuming.
    let mut backup_reader = TruthStore::open_read_only(&paths.store_db()).unwrap();
    let backups_dir = paths.backups_dir();
    let sync_cb = Arc::clone(&sync);
    let mut fired = false;
    backup_reader
        .connection_mut()
        .progress_handler(
            50,
            Some(move || {
                if !fired && has_non_empty_backup_temp_file(&backups_dir) {
                    fired = true;
                    let (lock, cvar) = &*sync_cb;
                    let mut st = lock.lock().unwrap();
                    st.vacuum_in_progress = true;
                    cvar.notify_all();
                    let deadline = Instant::now() + timeout;
                    while !st.writer_done {
                        let remaining = deadline.saturating_duration_since(Instant::now());
                        if remaining.is_zero() {
                            break;
                        }
                        let (guard, wait_res) = cvar.wait_timeout(st, remaining).unwrap();
                        st = guard;
                        if wait_res.timed_out() {
                            break;
                        }
                    }
                    st.commits_before_vacuum_resumed = st.commits_during_vacuum;
                }
                false
            }),
        )
        .unwrap();

    let backup_result = create_backup(&backup_reader, &paths, 1_700_000_010_000);
    backup_reader
        .connection_mut()
        .progress_handler(0, None::<fn() -> bool>)
        .unwrap();
    {
        let (lock, cvar) = &*sync;
        lock.lock().unwrap().backup_finished = true;
        cvar.notify_all();
    }
    writer.join().unwrap();

    let st = sync.0.lock().unwrap();
    assert!(
        st.vacuum_in_progress,
        "progress handler never observed an in-flight non-empty temp backup file"
    );
    assert_eq!(
        st.commits_before_vacuum_resumed,
        usize::try_from(concurrent_batches).unwrap(),
        "writer did not finish committing before VACUUM INTO resumed"
    );
    assert!(
        st.writer_done,
        "writer did not finish committing while VACUUM INTO was in flight"
    );
    assert_eq!(
        st.commits_during_vacuum,
        usize::try_from(concurrent_batches).unwrap()
    );
    drop(st);

    let BackupOutcome::Created(info) = backup_result.unwrap() else {
        panic!("expected Created during concurrent writes");
    };
    let ro = TruthStore::open_read_only(&info.path).unwrap();
    assert!(ro.integrity_check().unwrap());
    let bak_total: i64 = ro
        .connection()
        .query_row("SELECT count(*) FROM events", [], |r| r.get(0))
        .unwrap();
    let bak_during: i64 = ro
        .connection()
        .query_row(
            "SELECT count(*) FROM events WHERE text LIKE 'DURING_VACUUM_COMMIT_%'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(bak_total, initial_batches * 2);
    assert_eq!(
        bak_during, 0,
        "snapshot must not include writes committed during VACUUM INTO"
    );

    let live_total: i64 = store
        .connection()
        .query_row("SELECT count(*) FROM events", [], |r| r.get(0))
        .unwrap();
    assert_eq!(live_total, (initial_batches + concurrent_batches) * 2);

    // A subsequent backup sees all concurrently committed transactions.
    let BackupOutcome::Created(after_info) =
        create_backup(&store, &paths, 1_700_000_010_001).unwrap()
    else {
        panic!("expected Created after concurrent writes");
    };
    let ro_after = TruthStore::open_read_only(&after_info.path).unwrap();
    let after_total: i64 = ro_after
        .connection()
        .query_row("SELECT count(*) FROM events", [], |r| r.get(0))
        .unwrap();
    assert_eq!(after_total, (initial_batches + concurrent_batches) * 2);
}

#[test]
fn m2b_backup_failure_paths_clean_up_temp_files() {
    let tmp = tempfile::tempdir().unwrap();
    let paths = SiltbedPaths::from_root(tmp.path().join("sb"));
    let store = TruthStore::open_or_init(&paths).unwrap();

    // Invalid timestamps rejected cleanly.
    assert!(matches!(
        create_backup(&store, &paths, -1),
        Err(StoreError::InvalidTimestamp { .. })
    ));
    assert!(matches!(
        create_backup(&store, &paths, MAX_BACKUP_TIMESTAMP_MS + 1),
        Err(StoreError::InvalidTimestamp { .. })
    ));

    // Good baseline backup.
    let BackupOutcome::Created(good) = create_backup(&store, &paths, 1_700_000_020_000).unwrap()
    else {
        panic!("expected Created");
    };
    let good_bytes = fs::read(&good.path).unwrap();

    // Real fault 1: read-only backups/ directory -> Err(Io), no extra files.
    {
        let _guard = ModeGuard::set(&paths.backups_dir(), 0o500, 0o700);
        let err = create_backup(&store, &paths, 1_700_000_020_001)
            .err()
            .unwrap();
        assert!(matches!(err, StoreError::Io(_)));
    }
    assert_eq!(list_backups(&paths).unwrap().len(), 1);

    // A name that is taken, by whatever it may be, is left alone.
    let placeholder_dir = paths.backups_dir().join("store-1700000020002.db");
    fs::create_dir(&placeholder_dir).unwrap();
    let BackupOutcome::Created(next) = create_backup(&store, &paths, 1_700_000_020_002).unwrap()
    else {
        panic!("expected Created");
    };
    assert_eq!(next.timestamp_ms, 1_700_000_020_003);
    fs::remove_dir(&placeholder_dir).unwrap();
    fs::remove_file(&next.path).unwrap();

    // Injected fault 3: corrupted temp after VACUUM -> verify catches StoreCorrupt, temp cleaned.
    let err = create_backup_with_fault(
        &store,
        &paths,
        1_700_000_020_000,
        Some(BackupFault::CorruptTempAfterVacuum),
    )
    .err()
    .unwrap();
    assert!(matches!(err, StoreError::StoreCorrupt { .. }));
    assert_eq!(fs::read(&good.path).unwrap(), good_bytes);

    // Injected fault 4: failure right before rename -> temp cleaned, baseline untouched.
    let err = create_backup_with_fault(
        &store,
        &paths,
        1_700_000_020_000,
        Some(BackupFault::FailBeforeRename),
    )
    .err()
    .unwrap();
    assert!(matches!(err, StoreError::Io(_)));
    assert_eq!(fs::read(&good.path).unwrap(), good_bytes);

    // Confirm zero leftover temp files in backups/.
    let leftover: Vec<String> = fs::read_dir(paths.backups_dir())
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    assert_eq!(leftover, vec![good.file_name]);
}

#[test]
fn m2b_rotate_backups_deletes_only_strict_regular_files_and_ignores_symlinks() {
    let tmp = tempfile::tempdir().unwrap();
    let paths = SiltbedPaths::from_root(tmp.path().join("sb"));
    let store = TruthStore::open_or_init(&paths).unwrap();

    for i in 1..=10i64 {
        let BackupOutcome::Created(_) =
            create_backup(&store, &paths, 1_700_000_030_000 + i).unwrap()
        else {
            panic!("expected Created");
        };
    }

    let backups_dir = paths.backups_dir();
    let outside = tmp.path().join("outside-precious.db");
    fs::write(&outside, b"must-survive").unwrap();

    // Symlink named like an old valid backup -> MUST NOT be followed or deleted.
    let sym_bak = backups_dir.join("store-1700000030000.db");
    symlink(&outside, &sym_bak).unwrap();
    // Directory named like an old valid backup -> MUST NOT be deleted.
    let dir_bak = backups_dir.join("store-1699999999999.db");
    fs::create_dir(&dir_bak).unwrap();
    // Non-conforming filenames -> MUST NOT be deleted.
    for stray in [
        "store-123.db",
        "store-17000000300001.db",
        "store-170000003000a.db",
        "manual.db",
        ".store-1700000030001-0123456789abcdef0123456789abcdef.db.tmp",
    ] {
        fs::write(backups_dir.join(stray), b"stray").unwrap();
    }

    let report = rotate_backups(&paths, DEFAULT_BACKUP_KEEP).unwrap();
    assert_eq!(report.kept.len(), 7);
    assert_eq!(
        report.deleted,
        vec![
            "store-1700000030003.db",
            "store-1700000030002.db",
            "store-1700000030001.db",
        ]
    );
    assert_eq!(report.kept[0].file_name, "store-1700000030010.db");
    assert_eq!(report.kept[6].file_name, "store-1700000030004.db");

    // All non-qualifying items and symlink target remain intact.
    assert!(
        fs::symlink_metadata(&sym_bak)
            .unwrap()
            .file_type()
            .is_symlink()
    );
    assert_eq!(fs::read(&outside).unwrap(), b"must-survive");
    assert!(dir_bak.is_dir());
    assert!(backups_dir.join("store-123.db").is_file());
    assert!(backups_dir.join("manual.db").is_file());
}

fn count_memory(store: &TruthStore, mid: &siltbed_core::ids::MemoryId) -> i64 {
    store
        .connection()
        .query_row(
            "SELECT count(*) FROM memories WHERE id = ?1",
            [mid.as_str()],
            |r| r.get(0),
        )
        .unwrap()
}

struct RestoreSeed {
    sess: crate::SessionInput,
    ev1: siltbed_core::ingest::NormalizedEvent,
    req_m1: crate::RememberRequest,
    m2: siltbed_core::ids::MemoryId,
    m3: siltbed_core::ids::MemoryId,
    store_id: String,
    bak1_path: PathBuf,
    saved_old_index: PathBuf,
}

fn seed_restore_e2e(tmp: &Path, paths: &SiltbedPaths) -> RestoreSeed {
    let mut store = TruthStore::open_or_init(paths).unwrap();
    let pid = create_proj(&mut store, "/repo/restore-e2e", 1_000);

    let mut sess = make_session("s-res");
    sess.project_id = Some(pid.clone());
    let ev1 = make_event("claude_code", "s-res", "dk-ev-deleted", 0, "deleted event");
    let ev2 = make_event("claude_code", "s-res", "dk-ev-kept", 1, "kept event");
    let b1 = IngestBatch {
        provider: "claude_code".into(),
        locator: "/logs/res.jsonl".into(),
        expected_cursor: None,
        next_cursor: make_cursor(10),
        fingerprint: None,
        parser_version: 1,
        author_rule_version: 1,
        file: None,
        reread: false,
        sessions: vec![sess.clone()],
        events: vec![ev1.clone(), ev2],
        issues: Vec::new(),
    };
    assert!(matches!(
        store.ingest_batch(&b1, 1_100).unwrap(),
        IngestOutcome::Applied(_)
    ));

    let req_m1 = base_project_req(pid.as_str(), "Deleted rule", "Never resurrect M1");
    let (m1, _, _) = unwrap_written(store.remember(&req_m1, 1_200).unwrap());
    let req_m2 = base_project_req(pid.as_str(), "Kept rule", "Keep M2 across restore");
    let (m2, _, _) = unwrap_written(store.remember(&req_m2, 1_300).unwrap());

    let ev1_id = super::event_id(&store, "dk-ev-deleted");
    assert!(matches!(
        store.purge(&PurgeTarget::Event(ev1_id), 1_400).unwrap(),
        PurgeOutcome::Purged(_)
    ));
    assert!(matches!(
        store.purge(&PurgeTarget::Memory(m1), 1_500).unwrap(),
        PurgeOutcome::Purged(_)
    ));

    let BackupOutcome::Created(bak1) = create_backup(&store, paths, 1_700_000_040_000).unwrap()
    else {
        panic!("expected Created");
    };

    let req_m3 = base_project_req(pid.as_str(), "Post-backup rule", "Only in live store");
    let (m3, _, _) = unwrap_written(store.remember(&req_m3, 2_000).unwrap());
    store
        .connection()
        .execute("UPDATE meta SET value = 5 WHERE key = 'store_epoch'", [])
        .unwrap();
    let store_id = store.store_id().unwrap();
    let (mut idx, _) = IndexStore::open(paths, &store.identity().unwrap()).unwrap();
    idx.catch_up(&store).unwrap();
    let saved_old_index = tmp.join("saved-old-index.db");
    idx.checkpoint_truncate().unwrap();
    drop(idx);
    fs::copy(paths.index_db(), &saved_old_index).unwrap();

    RestoreSeed {
        sess,
        ev1,
        req_m1,
        m2,
        m3,
        store_id,
        bak1_path: bak1.path,
        saved_old_index,
    }
}

#[test]
fn m2b_restore_bumps_epoch_rebuilds_index_and_preserves_tombstones() {
    let tmp = tempfile::tempdir().unwrap();
    let paths = SiltbedPaths::from_root(tmp.path().join("sb"));
    let seed = seed_restore_e2e(tmp.path(), &paths);

    let report = restore_backup(&paths, &seed.bak1_path, 1_700_000_045_000).unwrap();
    assert_eq!(
        (report.previous_epoch, report.backup_epoch, report.new_epoch),
        (Some(5), 1, 6)
    );
    assert_eq!(report.store_id, seed.store_id);
    assert!(report.index_files_removed.contains(&"index.db".to_string()));
    assert!(!paths.index_db().exists());
    assert_eq!(file_mode(&paths.store_db()), 0o600);

    let qdir = report.quarantined_dir.as_ref().unwrap();
    assert_eq!(file_mode(qdir), 0o700);
    assert_eq!(
        count_memory(
            &TruthStore::open_read_only(&qdir.join("store.db")).unwrap(),
            &seed.m3
        ),
        1
    );

    let mut restored = TruthStore::open_or_init(&paths).unwrap();
    assert_eq!(restored.store_epoch().unwrap(), 6);
    assert_eq!(
        (
            count_memory(&restored, &seed.m2),
            count_memory(&restored, &seed.m3)
        ),
        (1, 0)
    );

    let replay_ev1 = IngestBatch {
        provider: "claude_code".into(),
        locator: "/logs/res-replay.jsonl".into(),
        expected_cursor: None,
        next_cursor: make_cursor(20),
        fingerprint: None,
        parser_version: 1,
        author_rule_version: 1,
        file: None,
        reread: false,
        sessions: vec![seed.sess],
        events: vec![seed.ev1],
        issues: Vec::new(),
    };
    let IngestOutcome::Applied(ing_rep) = restored.ingest_batch(&replay_ev1, 3_000).unwrap() else {
        panic!("expected Applied");
    };
    assert_eq!(
        (ing_rep.events_inserted, ing_rep.skipped_tombstoned_events),
        (0, 1)
    );
    assert_eq!(
        restored.remember(&seed.req_m1, 3_100).unwrap(),
        RememberOutcome::RejectedPurged
    );

    fs::copy(&seed.saved_old_index, paths.index_db()).unwrap();
    let (mut rebuilt_idx, open_outcome) =
        IndexStore::open(&paths, &restored.identity().unwrap()).unwrap();
    assert_eq!(
        open_outcome,
        IndexOpenOutcome::Recreated {
            reason: IndexMismatchReason::StoreEpochMismatch
        }
    );
    rebuilt_idx.catch_up(&restored).unwrap();
    assert!(rebuilt_idx.applied_seq().unwrap() > 0);

    // A backup may come from a later epoch than the store it replaces.
    let BackupOutcome::Created(late) = create_backup(&restored, &paths, 1_700_000_046_000).unwrap()
    else {
        panic!("expected Created");
    };
    drop((rebuilt_idx, restored));
    restore_backup(&paths, &seed.bak1_path, 1_700_000_047_000).unwrap();
    let store = TruthStore::open_or_init(&paths).unwrap();
    store
        .connection()
        .execute("UPDATE meta SET value = 2 WHERE key = 'store_epoch'", [])
        .unwrap();
    drop(store);
    let report = restore_backup(&paths, &late.path, 1_700_000_048_000).unwrap();
    assert_eq!(
        (report.previous_epoch, report.backup_epoch, report.new_epoch),
        (Some(2), 6, 7)
    );
}

#[test]
fn m2b_restore_rejects_corrupt_and_unsafe_backups_leaving_live_store_untouched() {
    let tmp = tempfile::tempdir().unwrap();
    let paths = SiltbedPaths::from_root(tmp.path().join("sb"));
    let mut store = TruthStore::open_or_init(&paths).unwrap();
    let pid = create_proj(&mut store, "/repo/restore-reject", 1_000);
    let _ = unwrap_written(
        store
            .remember(&base_project_req(pid.as_str(), "Live", "Live body"), 1_100)
            .unwrap(),
    );
    let BackupOutcome::Created(valid_bak) =
        create_backup(&store, &paths, 1_700_000_050_000).unwrap()
    else {
        panic!("expected Created");
    };
    let (mut idx, _) = IndexStore::open(&paths, &store.identity().unwrap()).unwrap();
    idx.catch_up(&store).unwrap();
    drop(idx);
    drop(store);

    let live_bytes = fs::read(paths.store_db()).unwrap();

    // 1. Non-SQLite text file -> StoreCorrupt.
    let notadb = tmp.path().join("notadb.db");
    fs::write(&notadb, b"corrupt garbage bytes").unwrap();
    assert!(matches!(
        restore_backup(&paths, &notadb, 10_000),
        Err(StoreError::StoreCorrupt { .. })
    ));

    // 2. Empty file -> StoreCorrupt.
    let empty = tmp.path().join("empty.db");
    fs::write(&empty, b"").unwrap();
    assert!(matches!(
        restore_backup(&paths, &empty, 10_000),
        Err(StoreError::StoreCorrupt { .. })
    ));

    // 3. Corrupted SQLite pages -> StoreCorrupt.
    let bad_pages = tmp.path().join("bad_pages.db");
    let mut raw = fs::read(&valid_bak.path).unwrap();
    for b in &mut raw[100..260] {
        *b ^= 0xFF;
    }
    fs::write(&bad_pages, &raw).unwrap();
    assert!(matches!(
        restore_backup(&paths, &bad_pages, 10_000),
        Err(StoreError::StoreCorrupt { .. })
    ));

    // 4. Future schema version -> UnsupportedSchemaVersion.
    let future_bak = tmp.path().join("future.db");
    fs::copy(&valid_bak.path, &future_bak).unwrap();
    {
        let c = Connection::open(&future_bak).unwrap();
        c.pragma_update(None, "user_version", 99).unwrap();
    }
    assert!(matches!(
        restore_backup(&paths, &future_bak, 10_000),
        Err(StoreError::UnsupportedSchemaVersion { found: 99 })
    ));

    // 5. Symlink to valid backup -> UnsafePath (never follow symlinks).
    let sym_bak = tmp.path().join("sym.db");
    symlink(&valid_bak.path, &sym_bak).unwrap();
    assert!(matches!(
        restore_backup(&paths, &sym_bak, 10_000),
        Err(StoreError::UnsafePath { .. })
    ));

    // 6. Backup path is store.db itself -> UnsafePath.
    assert!(matches!(
        restore_backup(&paths, &paths.store_db(), 10_000),
        Err(StoreError::UnsafePath { .. })
    ));

    // Live store, index.db, and absence of quarantine/ must be completely unchanged.
    assert_eq!(fs::read(paths.store_db()).unwrap(), live_bytes);
    assert!(paths.index_db().is_file());
    assert!(!paths.quarantine_dir().exists());
}

fn setup_restore_fault_fixture(
    paths: &SiltbedPaths,
) -> (
    siltbed_core::ids::MemoryId,
    siltbed_core::ids::MemoryId,
    PathBuf,
) {
    let mut store = TruthStore::open_or_init(paths).unwrap();
    let pid = create_proj(&mut store, "/repo/restore-faults", 1_000);
    let (m_bak, _, _) = unwrap_written(
        store
            .remember(&base_project_req(pid.as_str(), "InBak", "In backup"), 1_100)
            .unwrap(),
    );
    let BackupOutcome::Created(bak) = create_backup(&store, paths, 1_700_000_060_000).unwrap()
    else {
        panic!("expected Created");
    };
    let (m_live, _, _) = unwrap_written(
        store
            .remember(
                &base_project_req(pid.as_str(), "InLive", "Only in live"),
                1_200,
            )
            .unwrap(),
    );
    let (mut idx, _) = IndexStore::open(paths, &store.identity().unwrap()).unwrap();
    idx.catch_up(&store).unwrap();
    (m_bak, m_live, bak.path)
}

#[test]
fn m2b_restore_midway_failures_and_corrupt_or_missing_old_store() {
    let tmp = tempfile::tempdir().unwrap();
    let paths = SiltbedPaths::from_root(tmp.path().join("sb"));
    let (m_bak, m_live, bak_path) = setup_restore_fault_fixture(&paths);

    // Fault 1: BeforeQuarantine -> old store completely untouched, temp cleaned.
    assert!(
        restore_backup_with_fault(
            &paths,
            &bak_path,
            20_000,
            Some(RestoreFault::BeforeQuarantine)
        )
        .is_err()
    );
    assert!(!paths.quarantine_dir().exists());
    assert_eq!(
        count_memory(&TruthStore::open_or_init(&paths).unwrap(), &m_live),
        1
    );

    // Fault 2: Rename -> rollback restores old store cleanly.
    assert!(
        restore_backup_with_fault(&paths, &bak_path, 20_001, Some(RestoreFault::Rename),).is_err()
    );
    assert_eq!(
        count_memory(&TruthStore::open_or_init(&paths).unwrap(), &m_live),
        1
    );

    // Fault 3: CrashAfterQuarantine -> old store stays in quarantine for manual recovery.
    assert!(
        restore_backup_with_fault(
            &paths,
            &bak_path,
            20_002,
            Some(RestoreFault::CrashAfterQuarantine),
        )
        .is_err()
    );
    assert!(!paths.store_db().exists());
    assert!(matches!(
        TruthStore::open_or_init(&paths),
        Err(StoreError::StoreMissing)
    ));
    let q_store = paths.quarantine_dir().join("store-20002").join("store.db");
    assert_eq!(
        count_memory(&TruthStore::open_read_only(&q_store).unwrap(), &m_live),
        1
    );

    // Restoring when no live store.db exists succeeds with quarantined_dir = None.
    let rep_no_old = restore_backup(&paths, &bak_path, 20_003).unwrap();
    assert_eq!(
        (
            rep_no_old.quarantined_dir,
            rep_no_old.previous_epoch,
            rep_no_old.new_epoch
        ),
        (None, None, 2)
    );

    // Fault 4: AfterIndexDelete -> the old store is untouched, only its index is gone.
    let live_now = TruthStore::open_or_init(&paths).unwrap();
    let (mut old_idx, _) = IndexStore::open(&paths, &live_now.identity().unwrap()).unwrap();
    old_idx.catch_up(&live_now).unwrap();
    drop((old_idx, live_now));

    assert!(
        restore_backup_with_fault(
            &paths,
            &bak_path,
            20_004,
            Some(RestoreFault::AfterIndexDelete),
        )
        .is_err()
    );
    assert!(!paths.index_db().exists());
    let after_f4 = TruthStore::open_or_init(&paths).unwrap();
    assert_eq!(after_f4.store_epoch().unwrap(), 2);
    drop(after_f4);

    // Restoring over a corrupt unopenable store.db still works.
    fs::write(paths.store_db(), b"totally corrupt live store").unwrap();
    let rep_corrupt = restore_backup(&paths, &bak_path, 20_005).unwrap();
    assert!(rep_corrupt.quarantined_dir.is_some());
    assert_eq!(
        (rep_corrupt.previous_epoch, rep_corrupt.new_epoch),
        (None, 2)
    );
    let recovered = TruthStore::open_or_init(&paths).unwrap();
    assert!(recovered.integrity_check().unwrap());
    assert_eq!(recovered.store_epoch().unwrap(), 2);
    assert_eq!(count_memory(&recovered, &m_bak), 1);
    assert_eq!(count_memory(&recovered, &m_live), 0);
}

#[test]
fn m2b_restore_after_quarantine_never_meets_an_index_of_the_same_epoch() {
    let tmp = tempfile::tempdir().unwrap();
    let paths = SiltbedPaths::from_root(tmp.path());
    let store = TruthStore::open_or_init(&paths).unwrap();
    let BackupOutcome::Created(backup) = create_backup(&store, &paths, 1_000).unwrap() else {
        panic!("expected a backup");
    };
    drop(store);
    restore_backup(&paths, &backup.path, 2_000).unwrap();
    let store = TruthStore::open_or_init(&paths).unwrap();
    let (index, _) = IndexStore::open(&paths, &store.identity().unwrap()).unwrap();
    drop((index, store));

    // The old epoch can no longer be read, so the next one repeats it.
    TruthStore::quarantine(&paths, 3_000).unwrap();
    let report = restore_backup(&paths, &backup.path, 3_001).unwrap();
    assert_eq!((report.previous_epoch, report.new_epoch), (None, 2));
    assert_eq!(report.index_files_removed.first().unwrap(), "index.db");
    assert!(!paths.index_db().exists());
}

#[test]
fn m2b_restore_refuses_a_copy_whose_wal_still_holds_rows() {
    let tmp = tempfile::tempdir().unwrap();
    let paths = SiltbedPaths::from_root(tmp.path());
    let mut store = TruthStore::open_or_init(&paths).unwrap();
    create_proj(&mut store, "/only/in/wal", 1_000);
    let aside = tmp.path().join("aside");
    fs::create_dir(&aside).unwrap();
    for name in ["store.db", "store.db-wal"] {
        fs::copy(tmp.path().join(name), aside.join(name)).unwrap();
    }
    drop(store);

    let live = fs::read(paths.store_db()).unwrap();
    let err = restore_backup(&paths, &aside.join("store.db"), 2_000).unwrap_err();
    assert!(
        matches!(
            err,
            StoreError::StoreCorrupt {
                reason: "backup_has_wal"
            }
        ),
        "{err:?}"
    );
    assert_eq!(fs::read(paths.store_db()).unwrap(), live);
    assert!(!paths.quarantine_dir().exists());
}

#[test]
fn m2b_rotate_backups_deletes_sidecars_before_main_and_cleans_strict_orphans() {
    use crate::backup::{FsOp, start_fs_recording, take_fs_recording};

    let tmp = tempfile::tempdir().unwrap();
    let paths = SiltbedPaths::from_root(tmp.path().join("sb"));
    let store = TruthStore::open_or_init(&paths).unwrap();

    let BackupOutcome::Created(old_bak) = create_backup(&store, &paths, 1_700_000_040_001).unwrap()
    else {
        panic!("expected Created");
    };
    let BackupOutcome::Created(new_bak) = create_backup(&store, &paths, 1_700_000_040_002).unwrap()
    else {
        panic!("expected Created");
    };

    let backups_dir = paths.backups_dir();
    // Attach sidecars to both evicted and kept backups.
    for suffix in ["-wal", "-shm", "-journal"] {
        fs::write(
            backups_dir.join(format!("{}{suffix}", old_bak.file_name)),
            b"old-sidecar",
        )
        .unwrap();
    }
    let kept_wal = backups_dir.join(format!("{}-wal", new_bak.file_name));
    fs::write(&kept_wal, b"kept-sidecar").unwrap();

    // Orphaned strict-named sidecars (no main file).
    let orphan_wal = "store-1700000040000.db-wal";
    let orphan_shm = "store-1700000040000.db-shm";
    let orphan_journal = "store-1700000040000.db-journal";
    for name in [orphan_wal, orphan_shm, orphan_journal] {
        fs::write(backups_dir.join(name), b"orphan").unwrap();
    }

    // Non-conforming files and symlinks must NOT be touched.
    let outside = tmp.path().join("outside.wal");
    fs::write(&outside, b"keep-me").unwrap();
    let sym_orphan = backups_dir.join("store-1700000039999.db-wal");
    symlink(&outside, &sym_orphan).unwrap();
    for stray in [
        "manual.db-wal",
        "store-123.db-wal",
        "store-1700000040000.db-extra",
    ] {
        fs::write(backups_dir.join(stray), b"stray").unwrap();
    }

    start_fs_recording();
    let report = rotate_backups(&paths, 1).unwrap();
    let ops = take_fs_recording();

    // Verify sidecars of `old_bak` were unlinked strictly BEFORE `old_bak`'s main `.db` file.
    let removed_files: Vec<String> = ops
        .into_iter()
        .filter_map(|op| match op {
            FsOp::RemoveFile(p) => p.file_name().and_then(|n| n.to_str()).map(str::to_string),
            _ => None,
        })
        .collect();
    let pos = |name: &str| {
        removed_files
            .iter()
            .position(|f| f == name)
            .unwrap_or_else(|| panic!("missing unlink for {name} in {removed_files:?}"))
    };
    let main_pos = pos(&old_bak.file_name);
    for suffix in ["-wal", "-shm", "-journal"] {
        let sidecar = format!("{}{suffix}", old_bak.file_name);
        assert!(
            pos(&sidecar) < main_pos,
            "sidecar {sidecar} must be deleted before main {}: {removed_files:?}",
            old_bak.file_name
        );
    }

    assert_eq!(report.kept.len(), 1);
    assert_eq!(report.kept[0].file_name, new_bak.file_name);
    assert!(report.deleted.contains(&old_bak.file_name));
    assert!(report.deleted.contains(&orphan_wal.to_string()));
    assert!(report.deleted.contains(&orphan_shm.to_string()));
    assert!(report.deleted.contains(&orphan_journal.to_string()));

    // Evicted backup & strict orphans are gone.
    assert!(!old_bak.path.exists());
    for name in [orphan_wal, orphan_shm, orphan_journal] {
        assert!(!backups_dir.join(name).exists(), "{name} should be removed");
    }

    // Kept backup + sidecar, non-conforming sidecars, and symlink survive untouched.
    assert!(new_bak.path.exists());
    assert!(kept_wal.exists());
    assert!(
        fs::symlink_metadata(&sym_orphan)
            .unwrap()
            .file_type()
            .is_symlink()
    );
    assert_eq!(fs::read(&outside).unwrap(), b"keep-me");
    for stray in [
        "manual.db-wal",
        "store-123.db-wal",
        "store-1700000040000.db-extra",
    ] {
        assert!(backups_dir.join(stray).is_file(), "{stray} must survive");
    }
}

#[test]
fn m2b_startup_maintenance_cleans_orphaned_strict_backup_sidecars_only() {
    let tmp = tempfile::tempdir().unwrap();
    let paths = SiltbedPaths::from_root(tmp.path().join("sb"));
    let store = TruthStore::open_or_init(&paths).unwrap();

    let BackupOutcome::Created(live_bak) =
        create_backup(&store, &paths, 1_700_000_050_001).unwrap()
    else {
        panic!("expected Created");
    };
    let backups_dir = paths.backups_dir();
    let live_wal = backups_dir.join(format!("{}-wal", live_bak.file_name));
    fs::write(&live_wal, b"live").unwrap();

    let orphan_wal = "store-1700000050000.db-wal";
    let orphan_journal = "store-1700000050000.db-journal";
    fs::write(backups_dir.join(orphan_wal), b"orphan").unwrap();
    fs::write(backups_dir.join(orphan_journal), b"orphan").unwrap();

    let stray = "notes.db-wal";
    fs::write(backups_dir.join(stray), b"stray").unwrap();
    let outside = tmp.path().join("outside-start.wal");
    fs::write(&outside, b"keep").unwrap();
    let sym = backups_dir.join("store-1700000049999.db-shm");
    symlink(&outside, &sym).unwrap();

    let report = store
        .startup_maintenance(&paths, 1_700_000_050_500)
        .unwrap();
    assert_eq!(
        report.temp_files_removed,
        vec![orphan_journal.to_string(), orphan_wal.to_string()]
    );
    assert!(!backups_dir.join(orphan_wal).exists());
    assert!(!backups_dir.join(orphan_journal).exists());
    assert!(live_bak.path.exists());
    assert!(live_wal.exists());
    assert!(backups_dir.join(stray).exists());
    assert!(fs::symlink_metadata(&sym).unwrap().file_type().is_symlink());
    assert_eq!(fs::read(&outside).unwrap(), b"keep");
}
