//! Regression and safety tests for M2b: ways in which deleted text could stay or come back,
//! files that cleaning up must not touch, crash-safe hard-link quarantine/rollback, secondary
//! index corruption, and snippet accuracy.

use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::{Path, PathBuf};

use rusqlite::{Connection, OpenFlags};
use siltbed_core::ids::{EventId, ProjectId};
use siltbed_core::model::{AuthorKind, MatchQuality};
use siltbed_core::paths::SiltbedPaths;
use siltbed_core::recall::RecallProjectFilter;

use super::m2a_ingest::{ingest_by_session, make_cursor, make_event, make_session};
use super::m2b_index::normalized_index_rows;
use super::m2b_search_followup::{create_proj, ingest_one, unwrap_ok};
use super::{base_project_req, unwrap_written};
use crate::backup::{
    FsOp, RemoveBackupsResult, RestoreFault, reconcile_quarantine, remove_all_backups_except,
    restore_backup_with_fault, set_fail_hard_link, set_fs_crash_before, start_fs_recording,
    take_fs_recording,
};
use crate::maintenance::{CleanupStep, finish_purge_failing_at};
use crate::truth::{open_connection, open_probe};
use crate::{
    BackupInfo, BackupOutcome, CleanupStepStatus, EventHit, ExcludeSession, IndexMismatchReason,
    IndexOpenOutcome, IndexStore, IngestBatch, PurgeOutcome, PurgeTarget, RecallHitItem,
    RecallRequest, RecallResult, StoreError, TruthStore, count_events_sharing_text, create_backup,
    finish_purge, list_backups, recall, restore_backup, rotate_backups,
};

const SECRET: &str = "zebrafish_only_in_the_deleted_event";

/// Look up an event ID from the database by `(provider, dedupe_key)` without calling
/// `derive_event_id` directly.
fn lookup_event_id(truth: &TruthStore, provider: &str, dedupe_key: &str) -> EventId {
    let raw: String = truth
        .connection()
        .query_row(
            "SELECT id FROM events WHERE provider = ?1 AND dedupe_key = ?2",
            [provider, dedupe_key],
            |row| row.get(0),
        )
        .unwrap();
    EventId::from_raw(raw)
}

/// A store in a directory of its own, with an index that is up to date.
pub(super) struct Home {
    _dir: tempfile::TempDir,
    pub(super) paths: SiltbedPaths,
    pub(super) truth: TruthStore,
    index: IndexStore,
    project: ProjectId,
}

impl Home {
    pub(super) fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let paths = SiltbedPaths::from_root(dir.path());
        let mut truth = TruthStore::open_or_init(&paths).unwrap();
        let project = create_proj(&mut truth, "/repo/safety", 1_000);
        let (index, _) = IndexStore::open(&paths, &truth.identity().unwrap()).unwrap();
        let mut home = Self {
            _dir: dir,
            paths,
            truth,
            index,
            project,
        };
        home.catch_up();
        home
    }

    pub(super) fn with_secret() -> (Self, EventId) {
        let mut home = Self::new();
        let event = home.say("secret", &format!("Remember {SECRET} for me"));
        home.catch_up();
        (home, event)
    }

    pub(super) fn say(&mut self, session: &str, text: &str) -> EventId {
        let _ = ingest_one(
            &mut self.truth,
            &format!("/logs/{session}.jsonl"),
            session,
            Some(&self.project),
            session,
            text,
            AuthorKind::Human,
            Some(2_000),
            2_000,
        );
        lookup_event_id(&self.truth, "claude_code", session)
    }

    fn catch_up(&mut self) {
        self.index.catch_up(&self.truth).unwrap();
        assert!(self.index.checkpoint_truncate().unwrap());
    }

    fn reopen_index(&mut self) -> IndexOpenOutcome {
        let identity = self.truth.identity().unwrap();
        let (index, outcome) = IndexStore::open(&self.paths, &identity).unwrap();
        self.index = index;
        outcome
    }

    pub(super) fn purge(&mut self, event: EventId) {
        let outcome = self.truth.purge(&PurgeTarget::Event(event), 3_000).unwrap();
        assert!(matches!(outcome, PurgeOutcome::Purged(_)));
    }

    pub(super) fn finish(&mut self, now_ms: i64) -> crate::PurgeCleanupReport {
        finish_purge(
            &mut self.truth,
            &mut self.index,
            &mut None,
            &self.paths,
            now_ms,
        )
        .unwrap()
    }

    pub(super) fn back_up(&self, now_ms: i64) -> BackupInfo {
        match create_backup(&self.truth, &self.paths, now_ms).unwrap() {
            BackupOutcome::Created(info) => info,
            BackupOutcome::SourceCorrupt => panic!("expected a backup"),
        }
    }
}

fn files_with(dir: &Path, text: &str) -> Vec<PathBuf> {
    let mut found = Vec::new();
    for entry in fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            found.extend(files_with(&path, text));
        } else {
            let bytes = fs::read(&path).unwrap();
            if bytes
                .windows(text.len())
                .any(|part| part == text.as_bytes())
            {
                found.push(path);
            }
        }
    }
    found
}

fn failed(reason: &'static str) -> CleanupStepStatus {
    CleanupStepStatus::Failed { reason }
}

fn number(conn: &Connection, sql: &str) -> i64 {
    conn.query_row(sql, [], |row| row.get(0)).unwrap()
}

fn snapshot_dir_bytes(dir: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
    fn walk(base: &Path, cur: &Path, out: &mut BTreeMap<PathBuf, Vec<u8>>) {
        for entry in fs::read_dir(cur).unwrap() {
            let entry = entry.unwrap();
            let path = entry.path();
            let rel = path.strip_prefix(base).unwrap().to_path_buf();
            let meta = fs::symlink_metadata(&path).unwrap();
            if meta.file_type().is_dir() {
                out.insert(rel, b"<DIR>".to_vec());
                walk(base, &path, out);
            } else if meta.file_type().is_file() {
                out.insert(rel, fs::read(&path).unwrap());
            }
        }
    }
    let mut out = BTreeMap::new();
    walk(dir, dir, &mut out);
    out
}

// --- M2B-01: index ahead & same-seq diverged nonce ---

#[test]
fn m2b_01_index_ahead_1_and_many_in_both_open_orders_leaves_zero_residue() {
    for ahead_by in [1i64, 5] {
        for open_before_purge in [true, false] {
            let (mut home, event) = Home::with_secret();
            home.index
                .connection()
                .execute(
                    "UPDATE index_meta SET value = value + ?1
                     WHERE key IN ('applied_seq', 'seen_seq')",
                    [ahead_by],
                )
                .unwrap();
            assert!(home.index.checkpoint_truncate().unwrap());

            // Close index before testing startup order.
            let id = home.truth.identity().unwrap();
            home.index = IndexStore::open_in_memory(&id).unwrap();

            if open_before_purge {
                assert_eq!(home.reopen_index(), IndexOpenOutcome::Ready);
                home.purge(event);
            } else {
                home.purge(event);
                assert_eq!(home.reopen_index(), IndexOpenOutcome::Ready);
            }

            let report = home.finish(5_000);
            assert!(
                report.complete,
                "ahead_by={ahead_by} open_before_purge={open_before_purge}: {report:?}"
            );
            assert_eq!(
                files_with(home.paths.root(), SECRET),
                Vec::<PathBuf>::new(),
                "ahead_by={ahead_by} open_before_purge={open_before_purge}: secret remained"
            );
        }
    }
}

#[test]
fn m2b_01_same_seq_different_nonce_after_truth_rollback_triggers_rebuild() {
    let mut home = Home::new();
    let _ = home.say("base", "baseline_event_kept");
    home.catch_up();
    assert!(home.truth.checkpoint_wal_truncate().unwrap());

    // Snapshot truth at seq 1 (same store_id & store_epoch).
    let snap_dir = tempfile::tempdir().unwrap();
    let snap_store = snap_dir.path().join("store.db");
    fs::copy(home.paths.store_db(), &snap_store).unwrap();

    // Commit two more events (seq 2, 3) and catch up the index.
    let _ = home.say("lost1", "obsidian_lost_one");
    let _ = home.say("lost2", "topaz_lost_two");
    home.catch_up();
    let seq_before = home.index.applied_seq().unwrap();

    // Simulate power loss rolling truth back to seq 1 (without changing store_epoch), followed by
    // the exact same number of brand-new commits so MAX(seq) matches but nonces differ.
    let paths = home.paths.clone();
    let project = home.project.clone();
    drop(home.truth);
    let _ = fs::remove_file(paths.store_db_wal());
    let _ = fs::remove_file(paths.store_db_shm());
    fs::copy(&snap_store, paths.store_db()).unwrap();

    let mut truth = TruthStore::open_or_init(&paths).unwrap();
    let _ = ingest_one(
        &mut truth,
        "/logs/new1.jsonl",
        "new1",
        Some(&project),
        "new1",
        "emerald_alpha",
        AuthorKind::Human,
        Some(2_100),
        2_100,
    );
    let _ = ingest_one(
        &mut truth,
        "/logs/new2.jsonl",
        "new2",
        Some(&project),
        "new2",
        "sapphire_beta",
        AuthorKind::Human,
        Some(2_200),
        2_200,
    );
    assert_eq!(truth.max_change_seq().unwrap(), seq_before);

    let rep = home.index.catch_up(&truth).unwrap();
    assert!(rep.rebuilt_from_mismatch, "{rep:?}");
    assert_eq!(rep.final_seq, seq_before);

    // Lost content is gone from index; new content is searchable.
    let lost_res = found(
        &truth,
        &home.index,
        &RecallRequest {
            queries: vec!["obsidian_lost_one".into()],
            ..RecallRequest::default()
        },
    );
    assert_eq!(lost_res.hits.len(), 0);
    let fresh_res = found(
        &truth,
        &home.index,
        &RecallRequest {
            queries: vec!["emerald_alpha".into()],
            ..RecallRequest::default()
        },
    );
    assert_eq!(fresh_res.hits.len(), 1);
}

#[test]
fn m2b_01_an_index_that_saw_lost_commits_while_catching_up_is_rebuilt() {
    let mut home = Home::new();
    let event = home.say("s1", "obsidian deleted later");
    // More changes than one batch takes in, all of them before the deletion.
    for _ in 0..500 {
        home.truth
            .connection()
            .execute(
                "INSERT INTO change_log(entity, entity_id, op) VALUES ('event', 'none', 'delete')",
                [],
            )
            .unwrap();
    }
    assert!(home.truth.checkpoint_wal_truncate().unwrap());
    let before = tempfile::tempdir().unwrap();
    let before = SiltbedPaths::from_root(before.path());
    fs::copy(home.paths.store_db(), before.store_db()).unwrap();

    home.purge(event);
    let report = home.index.catch_up_max_batches(&home.truth, 1).unwrap();
    assert!(report.final_seq < report.target_seq);

    let truth = TruthStore::open_or_init(&before).unwrap();
    let report = home.index.catch_up(&truth).unwrap();
    assert!(report.rebuilt_from_mismatch, "{report:?}");
    let request = RecallRequest {
        queries: vec!["obsidian".into()],
        ..RecallRequest::default()
    };
    assert_eq!(found(&truth, &home.index, &request).hits.len(), 1);
}

#[test]
fn m2b_01_a_reader_may_know_an_older_state_of_the_store_than_the_index() {
    let mut home = Home::new();
    let before = home.truth.identity().unwrap();
    let before_seq = home.truth.max_change_seq().unwrap();
    home.say("later", "something said later");
    home.catch_up();
    let reader = IndexStore::open_read_only(&home.paths, &before).unwrap();
    assert!(reader.applied_seq().unwrap() > before_seq);
}

/// Change one byte that directly follows `key` in the metadata of an index file.
fn damage_index_meta(paths: &SiltbedPaths, key: &[u8], from: &[u8], to: &[u8]) {
    let mut bytes = fs::read(paths.index_db()).unwrap();
    let places: Vec<usize> = bytes
        .windows(key.len() + from.len())
        .enumerate()
        .filter(|(_, part)| part.starts_with(key) && part.ends_with(from))
        .map(|(at, _)| at + key.len())
        .collect();
    assert_eq!(places.len(), 1, "expected the value once");
    bytes[places[0]..places[0] + to.len()].copy_from_slice(to);
    fs::write(paths.index_db(), bytes).unwrap();
}

#[test]
fn m2b_01_a_damaged_position_in_an_open_index_does_not_skip_a_deletion() {
    let (mut home, event) = Home::with_secret();
    home.say("kept", "something else that stays");
    home.catch_up();
    damage_index_meta(&home.paths, b"applied_seq", &[2], &[3]);

    home.purge(event);
    let report = home.finish(5_000);
    assert!(report.complete, "{report:?}");
    assert_eq!(files_with(home.paths.root(), SECRET), Vec::<PathBuf>::new());
}

#[test]
fn m2b_01_a_damaged_position_between_two_batches_does_not_skip_a_deletion() {
    let (mut home, event) = Home::with_secret();
    for _ in 0..500 {
        home.truth
            .connection()
            .execute(
                "INSERT INTO change_log(entity, entity_id, op) VALUES ('event', 'none', 'delete')",
                [],
            )
            .unwrap();
    }
    home.purge(event);
    let report = home.index.catch_up_max_batches(&home.truth, 1).unwrap();
    assert_eq!((report.final_seq, report.target_seq), (501, 502));
    assert!(home.index.checkpoint_truncate().unwrap());
    home.index = IndexStore::open_in_memory(&home.truth.identity().unwrap()).unwrap();
    // 501 becomes 502, which is as good a position as any other.
    damage_index_meta(&home.paths, b"applied_seq", &[1, 245], &[1, 246]);
    assert_eq!(home.reopen_index(), IndexOpenOutcome::Ready);

    let report = home.finish(5_000);
    assert!(report.complete, "{report:?}");
    assert_eq!(files_with(home.paths.root(), SECRET), Vec::<PathBuf>::new());
}

#[test]
fn m2b_01_cleaning_up_finds_documents_of_what_is_gone_whatever_the_positions_say() {
    let (mut home, event) = Home::with_secret();
    let positions = |home: &Home| -> Vec<(String, rusqlite::types::Value)> {
        let mut statement = home
            .index
            .connection()
            .prepare(
                "SELECT key, value FROM index_meta WHERE key GLOB '*_seq' OR key GLOB '*_nonce'",
            )
            .unwrap();
        let rows = statement.query_map([], |row| Ok((row.get(0)?, row.get(1)?)));
        rows.unwrap().map(Result::unwrap).collect()
    };
    home.purge(event);
    let index = &home.index;
    index
        .connection()
        .execute_batch("CREATE TEMP TABLE kept_docs AS SELECT * FROM docs")
        .unwrap();
    home.index.catch_up(&home.truth).unwrap();
    // Everything says that the deletion was applied, and yet the document is there.
    home.index
        .connection()
        .execute_batch(&format!(
            "INSERT INTO docs SELECT * FROM kept_docs;
             INSERT INTO docs_fts(rowid, bi, uni, ident) SELECT docid, '', '', '{SECRET}' FROM kept_docs;"
        ))
        .unwrap();
    let before = positions(&home);
    assert_eq!(before.len(), 4);

    let report = home
        .index
        .verify_integrity_and_catch_up(&home.truth)
        .unwrap();
    assert!(report.rebuilt_from_mismatch, "{report:?}");
    assert_eq!(
        number(home.index.connection(), "SELECT count(*) FROM docs"),
        0
    );
    assert_eq!(positions(&home), before);
}

#[test]
fn m2b_01_an_index_that_cannot_say_where_it_is_is_rebuilt() {
    for damage in [
        "DELETE FROM index_meta WHERE key = 'applied_seq'",
        "DELETE FROM index_meta WHERE key = 'applied_nonce'",
        "UPDATE index_meta SET value = 'x' WHERE key = 'seen_seq'",
        "UPDATE index_meta SET value = randomblob(16) WHERE key = 'applied_nonce'",
        "UPDATE index_meta SET value = randomblob(16) WHERE key = 'seen_nonce'",
        "UPDATE index_meta SET value = 0 WHERE key = 'applied_seq'",
        "INSERT INTO index_meta VALUES ('rebuild_in_progress', 1)",
    ] {
        let (mut home, _) = Home::with_secret();
        home.index.connection().execute(damage, []).unwrap();
        let report = home.index.catch_up(&home.truth).unwrap();
        assert!(report.rebuilt_from_mismatch, "{damage}: {report:?}");
        assert_eq!((report.target_seq, report.final_seq), (1, 1), "{damage}");
        assert_eq!(home.reopen_index(), IndexOpenOutcome::Ready, "{damage}");
        let report = home.index.catch_up(&home.truth).unwrap();
        assert!(!report.rebuilt_from_mismatch, "{damage}: {report:?}");
    }
}

// --- M2B-21: an index that could not be replaced ---

#[test]
fn m2b_21_cleaning_up_goes_on_after_the_index_could_not_be_replaced() {
    let (mut home, event) = Home::with_secret();
    let kept = home.say("kept", "ordinary words that stay");
    home.catch_up();
    let old = home.back_up(1_700);
    home.purge(event);
    home.index
        .connection()
        .execute(
            "UPDATE index_meta SET value = randomblob(16) WHERE key = 'seen_nonce'",
            [],
        )
        .unwrap();

    let root = home.paths.root().to_path_buf();
    fs::set_permissions(&root, fs::Permissions::from_mode(0o500)).unwrap();
    let report = finish_purge(
        &mut home.truth,
        &mut home.index,
        &mut None,
        &home.paths,
        5_000,
    );
    let query = RecallRequest {
        queries: vec!["ordinary".into()],
        ..RecallRequest::default()
    };
    let search = recall(&home.truth, &home.index, &query, 9_000);
    fs::set_permissions(&root, fs::Permissions::from_mode(0o700)).unwrap();

    let report = report.unwrap();
    assert_eq!(report.index_caught_up, failed("io_error"));
    assert_eq!(report.index_wal_truncated, failed("index_mismatch"));
    assert_eq!(report.index_applied_seq, None);
    assert!(!report.complete);
    assert!(matches!(search, Err(StoreError::IndexMismatch { .. })));
    assert_eq!(home.truth.purge_cleanup_pending().unwrap(), Some(3_000));

    // Another store's directory is still refused.
    let other = Home::new();
    let result = finish_purge(
        &mut home.truth,
        &mut home.index,
        &mut None,
        &other.paths,
        5_001,
    );
    assert!(matches!(result, Err(StoreError::UnsafePath { .. })));

    let report = home.finish(5_002);
    assert!(report.complete, "{report:?}");
    assert!(!old.path.exists());
    assert_eq!(files_with(&root, SECRET), Vec::<PathBuf>::new());
    let hits = found(&home.truth, &home.index, &query).hits;
    assert!(matches!(&hits[0].item, RecallHitItem::Event(hit) if hit.event_id == kept));
}

#[test]
fn m2b_21_a_closed_index_is_not_taken_for_one_of_another_store() {
    let (mut home, event) = Home::with_secret();
    home.purge(event);
    home.index
        .connection()
        .execute("DELETE FROM index_meta WHERE key = 'seen_nonce'", [])
        .unwrap();
    fs::set_permissions(home.paths.root(), fs::Permissions::from_mode(0o500)).unwrap();
    let failure = home.index.catch_up(&home.truth);
    fs::set_permissions(home.paths.root(), fs::Permissions::from_mode(0o700)).unwrap();
    assert!(matches!(failure, Err(StoreError::Io(_))), "{failure:?}");

    let mut other = Home::new();
    let result = finish_purge(
        &mut other.truth,
        &mut home.index,
        &mut None,
        &other.paths,
        5_000,
    );
    assert!(
        matches!(
            result,
            Err(StoreError::UnsafePath {
                context: "purge_cleanup_index_db"
            })
        ),
        "{result:?}"
    );
    // A rebuild replaces it as well.
    home.index.rebuild(&home.truth).unwrap();
    assert!(home.finish(5_001).complete);
}

// --- M2B-02: docs/docs_fts mismatch ---

#[test]
fn m2b_02_an_index_whose_tables_disagree_is_rebuilt() {
    for loss in ["DELETE FROM docs", "DELETE FROM docs_fts"] {
        let (mut home, event) = Home::with_secret();
        home.index.connection().execute(loss, []).unwrap();
        let identity = home.truth.identity().unwrap();

        // Read-only open checks schema & meta only (does not scan the whole DB).
        assert!(IndexStore::open_read_only(&home.paths, &identity).is_ok());

        // Writer open detects the mismatch and recreates the index.
        let reason = IndexMismatchReason::DocsMismatch;
        assert_eq!(home.reopen_index(), IndexOpenOutcome::Recreated { reason });

        home.purge(event);
        assert!(home.finish(5_000).complete);
        assert_eq!(files_with(home.paths.root(), SECRET), Vec::<PathBuf>::new());
    }
}

// --- M2B-03: inseparable hard-link quarantine, rollback, reconciliation, fsync order ---

/// A store whose main file is sound but still holds an event that its WAL deletes, with a backup
/// from before and an existing completed quarantine directory `store-1000` that must stay
/// byte-for-byte unchanged.
pub(super) struct WalPurgeFixture {
    _dir: tempfile::TempDir,
    pub(super) paths: SiltbedPaths,
    backup: PathBuf,
    existing_quarantine_dir: PathBuf,
    existing_quarantine_snap: BTreeMap<PathBuf, Vec<u8>>,
}

pub(super) fn store_with_a_purge_in_its_wal() -> WalPurgeFixture {
    let (mut home, event) = Home::with_secret();
    let backup = home.back_up(1_000);
    assert!(home.truth.checkpoint_wal_truncate().unwrap());
    let no_waiting = std::time::Duration::ZERO;
    home.truth.connection().busy_timeout(no_waiting).unwrap();
    let reader =
        Connection::open_with_flags(home.paths.store_db(), OpenFlags::SQLITE_OPEN_READ_ONLY)
            .unwrap();
    reader.execute_batch("BEGIN").unwrap();
    assert_eq!(number(&reader, "SELECT count(*) FROM events"), 1);
    home.purge(event);

    let copy = tempfile::tempdir().unwrap();
    let paths = SiltbedPaths::from_root(copy.path());
    for name in ["store.db", "store.db-wal", "store.db-shm"] {
        fs::copy(home.paths.root().join(name), copy.path().join(name)).unwrap();
    }
    fs::create_dir(paths.backups_dir()).unwrap();
    let copied_backup = paths.backups_dir().join(&backup.file_name);
    fs::copy(&backup.path, &copied_backup).unwrap();

    // Seed an earlier completed quarantine entry that must never be touched by later ops.
    let existing_q = paths.quarantine_dir().join("store-1000");
    fs::create_dir_all(&existing_q).unwrap();
    fs::write(existing_q.join("store.db"), b"earlier-quarantined-main").unwrap();
    fs::write(existing_q.join("store.db-wal"), b"earlier-quarantined-wal").unwrap();
    let existing_snap = snapshot_dir_bytes(&existing_q);

    WalPurgeFixture {
        _dir: copy,
        paths,
        backup: copied_backup,
        existing_quarantine_dir: existing_q,
        existing_quarantine_snap: existing_snap,
    }
}

fn clone_fixture(src: &WalPurgeFixture) -> WalPurgeFixture {
    let dst = tempfile::tempdir().unwrap();
    copy_dir_recursive(src.paths.root(), dst.path());
    let paths = SiltbedPaths::from_root(dst.path());
    let backup = paths.backups_dir().join(src.backup.file_name().unwrap());
    let existing_q = paths.quarantine_dir().join("store-1000");
    WalPurgeFixture {
        _dir: dst,
        paths,
        backup,
        existing_quarantine_dir: existing_q,
        existing_quarantine_snap: src.existing_quarantine_snap.clone(),
    }
}

fn copy_dir_recursive(src: &Path, dst: &Path) {
    fs::create_dir_all(dst).unwrap();
    for entry in fs::read_dir(src).unwrap() {
        let entry = entry.unwrap();
        let src_path = entry.path();
        let dst_path = dst.join(entry.file_name());
        let meta = fs::symlink_metadata(&src_path).unwrap();
        if meta.file_type().is_dir() {
            copy_dir_recursive(&src_path, &dst_path);
        } else if meta.file_type().is_file() {
            fs::copy(&src_path, &dst_path).unwrap();
        }
    }
}

pub(super) fn count_events(truth: &TruthStore) -> i64 {
    number(truth.connection(), "SELECT count(*) FROM events")
}

#[test]
#[allow(clippy::too_many_lines)]
fn m2b_03_fsync_order_matches_spec_for_quarantine_restore_and_rollback() {
    // 1. First-time quarantine (creates quarantine/ and fsyncs root immediately).
    let (mut home, event) = Home::with_secret();
    assert!(home.truth.checkpoint_wal_truncate().unwrap());
    let reader =
        Connection::open_with_flags(home.paths.store_db(), OpenFlags::SQLITE_OPEN_READ_ONLY)
            .unwrap();
    reader.execute_batch("BEGIN").unwrap();
    let _ = number(&reader, "SELECT count(*) FROM events");
    home.purge(event);

    let tmp = tempfile::tempdir().unwrap();
    let paths = SiltbedPaths::from_root(tmp.path());
    for name in ["store.db", "store.db-wal", "store.db-shm"] {
        fs::copy(home.paths.root().join(name), tmp.path().join(name)).unwrap();
    }
    fs::write(paths.store_db_journal(), b"hot-journal-placeholder").unwrap();
    let root = paths.root().to_path_buf();
    let qroot = paths.quarantine_dir();

    start_fs_recording();
    let qdir = TruthStore::quarantine(&paths, 4_000).unwrap();
    let ops = take_fs_recording();

    // Find the generated temp dir name from the recorded CreateDir inside quarantine/.
    let temp_dir = ops
        .iter()
        .find_map(|op| match op {
            FsOp::CreateDir(p) if p.parent() == Some(qroot.as_path()) => Some(p.clone()),
            _ => None,
        })
        .expect("expected temporary quarantine directory creation");

    let root_parent = root.parent().unwrap().to_path_buf();
    assert_eq!(
        ops,
        vec![
            FsOp::FsyncFile(root.join("store.db")),
            FsOp::FsyncFile(root.join("store.db-wal")),
            FsOp::FsyncFile(root.join("store.db-shm")),
            FsOp::FsyncFile(root.join("store.db-journal")),
            FsOp::FsyncDir(root_parent),
            FsOp::CreateDir(qroot.clone()),
            FsOp::FsyncDir(root.clone()),
            FsOp::CreateDir(temp_dir.clone()),
            FsOp::HardLink {
                from: root.join("store.db"),
                to: temp_dir.join("store.db"),
            },
            FsOp::HardLink {
                from: root.join("store.db-wal"),
                to: temp_dir.join("store.db-wal"),
            },
            FsOp::HardLink {
                from: root.join("store.db-shm"),
                to: temp_dir.join("store.db-shm"),
            },
            FsOp::HardLink {
                from: root.join("store.db-journal"),
                to: temp_dir.join("store.db-journal"),
            },
            FsOp::FsyncDir(temp_dir.clone()),
            FsOp::Rename {
                from: temp_dir,
                to: qdir.clone(),
            },
            FsOp::FsyncDir(qroot.clone()),
            FsOp::FsyncDir(root.clone()),
            FsOp::RemoveFile(root.join("store.db")),
            FsOp::FsyncDir(root.clone()),
            FsOp::RemoveFile(root.join("store.db-wal")),
            FsOp::RemoveFile(root.join("store.db-shm")),
            FsOp::RemoveFile(root.join("store.db-journal")),
            FsOp::FsyncDir(root.clone()),
        ],
        "first-time quarantine fsync/op order must match §3.11"
    );

    // 2. Rollback fsync/op order on failed restore rename (including store.db-journal).
    let fx = store_with_a_purge_in_its_wal();
    fs::write(fx.paths.store_db_journal(), b"rollback-journal").unwrap();
    let root_dir = fx.paths.root().to_path_buf();
    let quarantine_root = fx.paths.quarantine_dir();
    let qdir_4000 = quarantine_root.join("store-4000");

    start_fs_recording();
    assert!(
        restore_backup_with_fault(&fx.paths, &fx.backup, 4_000, Some(RestoreFault::Rename))
            .is_err()
    );
    let rollback_ops = take_fs_recording();
    let undone_dir = rollback_ops
        .iter()
        .find_map(|op| match op {
            FsOp::Rename { from, to } if *from == qdir_4000 => Some(to.clone()),
            _ => None,
        })
        .expect("expected the quarantine directory to lose its final name");
    let temp_name = undone_dir.file_name().unwrap().to_str().unwrap();
    assert!(
        temp_name.starts_with(".undo-") && temp_name.ends_with("-store-4000"),
        "{temp_name}"
    );
    let temp_copy = match rollback_ops.last() {
        Some(FsOp::RemoveFile(path)) => path.clone(),
        other => panic!("expected the staged copy to go last, got {other:?}"),
    };
    // Rollback begins right after the last FsyncDir(root) before the rename that fails.
    let expected_rollback_tail = vec![
        FsOp::FsyncDir(root_dir.clone()),
        FsOp::HardLink {
            from: qdir_4000.join("store.db-wal"),
            to: root_dir.join("store.db-wal"),
        },
        FsOp::HardLink {
            from: qdir_4000.join("store.db-shm"),
            to: root_dir.join("store.db-shm"),
        },
        FsOp::HardLink {
            from: qdir_4000.join("store.db-journal"),
            to: root_dir.join("store.db-journal"),
        },
        FsOp::FsyncDir(root_dir.clone()),
        FsOp::HardLink {
            from: qdir_4000.join("store.db"),
            to: root_dir.join("store.db"),
        },
        FsOp::FsyncDir(root_dir),
        FsOp::Rename {
            from: qdir_4000,
            to: undone_dir.clone(),
        },
        FsOp::FsyncDir(quarantine_root.clone()),
        FsOp::RemoveFile(undone_dir.join("store.db-wal")),
        FsOp::RemoveFile(undone_dir.join("store.db-shm")),
        FsOp::RemoveFile(undone_dir.join("store.db-journal")),
        FsOp::FsyncDir(undone_dir.clone()),
        FsOp::RemoveFile(undone_dir.join("store.db")),
        FsOp::RemoveDir(undone_dir),
        FsOp::FsyncDir(quarantine_root),
        FsOp::RemoveFile(temp_copy),
    ];
    let tail_start = rollback_ops.len() - expected_rollback_tail.len();
    assert_eq!(
        &rollback_ops[tail_start..],
        expected_rollback_tail.as_slice(),
        "rollback fsync/op order must match §3.11"
    );

    // 3. Normal restore with existing index.db: fsync(tmp_path), fsync(root) after index delete,
    //    quarantine ops, rename(tmp_path -> store.db), fsync(root).
    let fx_restore = store_with_a_purge_in_its_wal();
    fs::write(fx_restore.paths.index_db(), b"stale-index").unwrap();
    let r_root = fx_restore.paths.root().to_path_buf();
    start_fs_recording();
    restore_backup(&fx_restore.paths, &fx_restore.backup, 4_100).unwrap();
    let restore_ops = take_fs_recording();
    let r_parent = r_root.parent().unwrap().to_path_buf();
    assert_eq!(
        restore_ops[0],
        FsOp::FsyncDir(r_parent),
        "restore must sync parent of root before staging"
    );
    let tmp_path = match &restore_ops[1] {
        FsOp::CreateFile(p) if p.parent() == Some(r_root.as_path()) => p.clone(),
        other => panic!("expected CreateFile(restore temp) after parent sync, got {other:?}"),
    };
    assert_eq!(
        restore_ops[2],
        FsOp::FsyncFile(tmp_path.clone()),
        "restore must fsync staged temp file after creation"
    );
    assert_eq!(
        &restore_ops[3..5],
        &[
            FsOp::RemoveFile(fx_restore.paths.index_db()),
            FsOp::FsyncDir(r_root.clone()),
        ],
        "restore must fsync root after removing index.db files"
    );
    assert_eq!(
        &restore_ops[restore_ops.len() - 3..],
        &[
            FsOp::FsyncDir(r_root.clone()),
            FsOp::Rename {
                from: tmp_path,
                to: r_root.join("store.db"),
            },
            FsOp::FsyncDir(r_root),
        ],
        "restore must rename staged backup into store.db then fsync root"
    );

    // 4. Reconcile finishing an interrupted step 3 (root/store.db already unlinked):
    //    fsync(root) in case that unlink is not on the disk yet, unlink leftover
    //    -wal/-shm/-journal, then fsync(root).
    let fx_rec = store_with_a_purge_in_its_wal();
    fs::write(fx_rec.paths.store_db_journal(), b"reconcile-journal").unwrap();
    let rec_root = fx_rec.paths.root().to_path_buf();
    let full_q_ops = {
        let fx_measure = clone_fixture(&fx_rec);
        start_fs_recording();
        TruthStore::quarantine(&fx_measure.paths, 4_200).unwrap();
        take_fs_recording()
    };
    let after_unlink_main = full_q_ops
        .iter()
        .position(|op| matches!(op, FsOp::RemoveFile(p) if p.ends_with("store.db")))
        .unwrap()
        + 2;
    set_fs_crash_before(Some(after_unlink_main));
    let _ = catch_unwind(AssertUnwindSafe(|| {
        TruthStore::quarantine(&fx_rec.paths, 4_200)
    }));
    set_fs_crash_before(None);

    start_fs_recording();
    assert!(matches!(
        TruthStore::open_or_init(&fx_rec.paths),
        Err(StoreError::StoreMissing)
    ));
    let rec_ops = take_fs_recording();
    assert_eq!(
        rec_ops,
        vec![
            FsOp::FsyncDir(rec_root.clone()),
            FsOp::RemoveFile(rec_root.join("store.db-wal")),
            FsOp::RemoveFile(rec_root.join("store.db-shm")),
            FsOp::RemoveFile(rec_root.join("store.db-journal")),
            FsOp::FsyncDir(rec_root),
        ],
        "reconcile must fsync root before and after removing leftover sidecars"
    );

    // 5. Reconcile undoing a quarantine that never got its final name: fsync(root), then
    //    fsync(quarantine/) before the first link is removed.
    let fx_undo = store_with_a_purge_in_its_wal();
    fs::write(fx_undo.paths.store_db_journal(), b"undo-journal").unwrap();
    let before_rename = full_q_ops
        .iter()
        .position(|op| matches!(op, FsOp::Rename { .. }))
        .unwrap();
    set_fs_crash_before(Some(before_rename));
    let _ = catch_unwind(AssertUnwindSafe(|| {
        TruthStore::quarantine(&fx_undo.paths, 4_200)
    }));
    set_fs_crash_before(None);
    start_fs_recording();
    reconcile_quarantine(&fx_undo.paths).unwrap();
    let undo_ops = take_fs_recording();
    assert_eq!(undo_ops[0], FsOp::FsyncDir(fx_undo.paths.root().into()));
    assert_eq!(undo_ops[1], FsOp::FsyncDir(fx_undo.paths.quarantine_dir()));
    assert!(matches!(undo_ops[2], FsOp::RemoveFile(_)), "{undo_ops:?}");

    // 6. A brand-new store arrives only after its parent and root are synced, and a backup syncs
    //    both root and backups/ before reporting success.
    let fx_new = store_with_a_purge_in_its_wal();
    TruthStore::quarantine(&fx_new.paths, 4_200).unwrap();
    start_fs_recording();
    let fresh = TruthStore::init_new(&fx_new.paths).unwrap();
    let root = fx_new.paths.root().to_path_buf();
    let root_parent = root.parent().unwrap().to_path_buf();
    assert_eq!(
        take_fs_recording(),
        vec![
            FsOp::FsyncDir(root_parent.clone()),
            FsOp::FsyncDir(root.clone()),
            FsOp::CreateFile(fx_new.paths.store_db()),
            FsOp::FsyncDir(root.clone()),
        ]
    );
    fs::remove_dir_all(fx_new.paths.backups_dir()).unwrap();
    start_fs_recording();
    create_backup(&fresh, &fx_new.paths, 6_000).unwrap();
    let backup_ops = take_fs_recording();
    let bak_tmp = match &backup_ops[4] {
        FsOp::CreateFile(p) if p.parent() == Some(fx_new.paths.backups_dir().as_path()) => {
            p.clone()
        }
        other => panic!("expected CreateFile(backup temp), got {other:?}"),
    };
    assert_eq!(
        backup_ops,
        vec![
            FsOp::FsyncDir(root_parent.clone()),
            FsOp::FsyncDir(root_parent),
            FsOp::CreateDir(fx_new.paths.backups_dir()),
            FsOp::FsyncDir(root),
            FsOp::CreateFile(bak_tmp),
            FsOp::FsyncDir(fx_new.paths.backups_dir()),
        ]
    );
}

#[test]
fn m2b_03_unreadable_quarantine_fails_without_changes_and_fast_path_skips_it() {
    // 1. Steady state (store.db exists with nlink == 1): open_or_init checks quarantine/ for
    //    `.undo-...` directories (propagating unreadable quarantine/) without inspecting inside
    //    unrelated finished quarantine subdirectories.
    {
        let fx = store_with_a_purge_in_its_wal();
        fs::set_permissions(
            &fx.existing_quarantine_dir,
            fs::Permissions::from_mode(0o000),
        )
        .unwrap();
        let opened = TruthStore::open_or_init(&fx.paths);
        fs::set_permissions(
            &fx.existing_quarantine_dir,
            fs::Permissions::from_mode(0o700),
        )
        .unwrap();
        let truth = opened.expect("nlink == 1 fast path must not inspect finished subdirs");
        assert_eq!(count_events(&truth), 0);
        assert_eq!(truth.purge_cleanup_pending().unwrap(), Some(3_000));
    }

    // 2. Interrupted quarantine both BEFORE unlinking root/store.db (nlink == 2) and AFTER
    //    unlinking root/store.db (only -wal/-shm left in root), with chmod 000 on quarantine/
    //    and on the interrupted quarantine subdirectory.
    let base = store_with_a_purge_in_its_wal();
    let ops_snapshot = {
        let fx = clone_fixture(&base);
        start_fs_recording();
        TruthStore::quarantine(&fx.paths, 4_000).unwrap();
        take_fs_recording()
    };
    let before_unlink_main = ops_snapshot
        .iter()
        .position(|op| matches!(op, FsOp::RemoveFile(p) if p.ends_with("store.db")))
        .unwrap();
    let after_unlink_main = before_unlink_main + 2; // after RemoveFile(store.db) + FsyncDir(root)

    for (phase, crash_at) in [
        ("before_unlink_main", before_unlink_main),
        ("after_unlink_main", after_unlink_main),
    ] {
        for lock_subdir in [false, true] {
            let fx = clone_fixture(&base);
            set_fs_crash_before(Some(crash_at));
            let _ = catch_unwind(AssertUnwindSafe(|| {
                TruthStore::quarantine(&fx.paths, 4_000)
            }));
            set_fs_crash_before(None);

            let locked_path = if lock_subdir {
                fx.paths.quarantine_dir().join("store-4000")
            } else {
                fx.paths.quarantine_dir()
            };
            let root_files_before: BTreeMap<String, Vec<u8>> =
                ["store.db", "store.db-wal", "store.db-shm"]
                    .into_iter()
                    .filter_map(|name| {
                        fs::read(fx.paths.root().join(name))
                            .ok()
                            .map(|b| (name.to_string(), b))
                    })
                    .collect();

            fs::set_permissions(&locked_path, fs::Permissions::from_mode(0o000)).unwrap();

            assert!(
                matches!(TruthStore::open_or_init(&fx.paths), Err(StoreError::Io(_))),
                "{phase} lock_subdir={lock_subdir}: open_or_init must error"
            );
            assert!(
                matches!(TruthStore::init_new(&fx.paths), Err(StoreError::Io(_))),
                "{phase} lock_subdir={lock_subdir}: init_new must error"
            );
            assert!(
                matches!(
                    TruthStore::quarantine(&fx.paths, 4_001),
                    Err(StoreError::Io(_))
                ),
                "{phase} lock_subdir={lock_subdir}: quarantine must error"
            );
            assert!(
                matches!(
                    restore_backup(&fx.paths, &fx.backup, 4_001),
                    Err(StoreError::Io(_))
                ),
                "{phase} lock_subdir={lock_subdir}: restore_backup must error"
            );

            // Nothing in root changed while quarantine was unreadable.
            let root_files_after: BTreeMap<String, Vec<u8>> =
                ["store.db", "store.db-wal", "store.db-shm"]
                    .into_iter()
                    .filter_map(|name| {
                        fs::read(fx.paths.root().join(name))
                            .ok()
                            .map(|b| (name.to_string(), b))
                    })
                    .collect();
            assert_eq!(root_files_after, root_files_before);

            // Unlock permissions -> recovery succeeds cleanly without resurrecting deleted rows.
            fs::set_permissions(&locked_path, fs::Permissions::from_mode(0o700)).unwrap();
            let qdir = TruthStore::quarantine(&fx.paths, 4_002).unwrap();
            let old = Connection::open(qdir.join("store.db")).unwrap();
            assert_eq!(number(&old, "SELECT count(*) FROM events"), 0);
            assert_eq!(
                snapshot_dir_bytes(&fx.existing_quarantine_dir),
                fx.existing_quarantine_snap
            );
        }
    }
}

#[test]
fn m2b_03_unrelated_files_and_unsupported_hard_link() {
    let base = store_with_a_purge_in_its_wal();
    let ops = {
        let fx = clone_fixture(&base);
        start_fs_recording();
        TruthStore::quarantine(&fx.paths, 4_000).unwrap();
        take_fs_recording()
    };
    let before_unlink_main = ops
        .iter()
        .position(|op| matches!(op, FsOp::RemoveFile(p) if p.ends_with("store.db")))
        .unwrap();

    // 1. Unrelated non-linked file inside the interrupted quarantine dir must not be deleted.
    {
        let fx = clone_fixture(&base);
        set_fs_crash_before(Some(before_unlink_main));
        let _ = catch_unwind(AssertUnwindSafe(|| {
            TruthStore::quarantine(&fx.paths, 4_000)
        }));
        set_fs_crash_before(None);

        let qdir = fx.paths.quarantine_dir().join("store-4000");
        let note = qdir.join("user-note.txt");
        fs::write(&note, b"keep-me").unwrap();

        let truth = TruthStore::open_or_init(&fx.paths).unwrap();
        assert_eq!(count_events(&truth), 0);
        assert_eq!(fs::read(&note).unwrap(), b"keep-me");
        assert!(!qdir.join("store.db").exists());
        assert!(!qdir.join("store.db-wal").exists());
        assert!(!qdir.join("store.db-shm").exists());
    }

    // 2. Filesystem without hard-link support fails without changing root or leaving quarantine/.
    {
        let tmp = tempfile::tempdir().unwrap();
        let paths = SiltbedPaths::from_root(tmp.path());
        let store = TruthStore::open_or_init(&paths).unwrap();
        drop(store);
        let before = snapshot_dir_bytes(tmp.path());

        set_fail_hard_link(true);
        let err = TruthStore::quarantine(&paths, 4_000).unwrap_err();
        set_fail_hard_link(false);
        assert!(matches!(err, StoreError::Io(_)), "{err:?}");
        assert_eq!(snapshot_dir_bytes(tmp.path()), before);
        assert!(!paths.quarantine_dir().exists());
    }
}

#[test]
fn m2b_03_only_a_file_of_its_own_can_be_restored() {
    let home = Home::new();
    let backup = home.back_up(1_000).path;
    let dir = tempfile::tempdir().unwrap();
    let restore = |source: &Path| {
        let target = tempfile::tempdir().unwrap();
        let outcome = restore_backup(&SiltbedPaths::from_root(target.path()), source, 5_000);
        outcome.map(|_| ()).map_err(|error| match error {
            StoreError::StoreCorrupt { reason } => reason,
            other => panic!("{other:?}"),
        })
    };
    assert_eq!(restore(&backup), Ok(()));

    // The WAL that belongs to a file may be next to one of its other links.
    let link = dir.path().join("store.db");
    fs::hard_link(&backup, &link).unwrap();
    assert_eq!(restore(&link), Err("backup_has_other_links"));
    assert_eq!(restore(&backup), Err("backup_has_other_links"));
    fs::remove_file(&link).unwrap();

    let unfinished = ".store-4000-0123456789abcdef0123456789abcdef";
    for (name, expected) in [
        (unfinished, Err("backup_in_unfinished_quarantine")),
        ("store-4000", Ok(())),
        ("store-4000-1", Ok(())),
        ("mine", Ok(())),
    ] {
        let copy = dir.path().join(name);
        fs::create_dir(&copy).unwrap();
        fs::copy(&backup, copy.join("store.db")).unwrap();
        assert_eq!(restore(&copy.join("store.db")), expected, "{name}");
    }
    let alias = dir.path().join("alias");
    std::os::unix::fs::symlink(dir.path().join(unfinished), &alias).unwrap();
    let through_alias = restore(&alias.join("store.db"));
    assert_eq!(through_alias, Err("backup_in_unfinished_quarantine"));
}

// --- M2B-15: secondary index corruption in index.db ---

fn corrupt_docs_autoindex_event_id(index_path: &Path, event_id: &str) {
    let mut data = fs::read(index_path).unwrap();
    let needle = event_id.as_bytes();
    let positions: Vec<usize> = data
        .windows(needle.len())
        .enumerate()
        .filter(|(_, slice)| *slice == needle)
        .map(|(i, _)| i)
        .collect();
    for pos in positions {
        data[pos] ^= 1;
        fs::write(index_path, &data).unwrap();
        let conn = Connection::open(index_path).unwrap();
        let qc: String = conn
            .query_row("PRAGMA quick_check(1)", [], |r| r.get(0))
            .unwrap();
        let ic: String = conn
            .query_row("PRAGMA integrity_check(1)", [], |r| r.get(0))
            .unwrap();
        let table_still_has_row: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM docs NOT INDEXED WHERE entity_id = ?1",
                [event_id],
                |r| r.get(0),
            )
            .unwrap();
        drop(conn);
        if table_still_has_row == 1
            && qc.eq_ignore_ascii_case("ok")
            && ic.contains("sqlite_autoindex_docs")
        {
            return;
        }
        data[pos] ^= 1;
        fs::write(index_path, &data).unwrap();
    }
    panic!("failed to locate sqlite_autoindex_docs_1 entry for {event_id}");
}

#[test]
fn m2b_15_corrupt_docs_autoindex_detected_on_open_and_after_open_in_finish_purge() {
    // Case 1: corruption present before IndexStore::open.
    {
        let (mut home, event) = Home::with_secret();
        let id = home.truth.identity().unwrap();
        home.index = IndexStore::open_in_memory(&id).unwrap();

        corrupt_docs_autoindex_event_id(&home.paths.index_db(), event.as_str());

        // Read-only open intentionally skips full integrity_check.
        assert!(IndexStore::open_read_only(&home.paths, &id).is_ok());

        // Writer open runs integrity_check(1), detects the damaged secondary index, and recreates.
        assert_eq!(
            home.reopen_index(),
            IndexOpenOutcome::Recreated {
                reason: IndexMismatchReason::IntegrityCheckFailed
            }
        );

        home.purge(event);
        let report = home.finish(5_000);
        assert!(report.complete, "{report:?}");
        assert_eq!(files_with(home.paths.root(), SECRET), Vec::<PathBuf>::new());
    }

    // Case 2a: corruption occurs AFTER IndexStore::open and the pager cache no longer holds the
    // clean page -> without verify_integrity_and_catch_up, catch_up looks up the broken secondary
    // index and fails to delete SECRET from index.db.
    {
        let (mut home, event) = Home::with_secret();
        assert_eq!(home.reopen_index(), IndexOpenOutcome::Ready);
        assert!(home.index.checkpoint_truncate().unwrap());

        corrupt_docs_autoindex_event_id(&home.paths.index_db(), event.as_str());
        home.index
            .connection()
            .execute_batch("PRAGMA shrink_memory;")
            .unwrap();

        home.purge(event);
        let report = home.finish(5_100);
        assert!(report.complete, "{report:?}");
        assert_eq!(files_with(home.paths.root(), SECRET), Vec::<PathBuf>::new());
    }

    // Case 2b: corruption occurs AFTER IndexStore::open even while clean pages may still be cached
    // -> finish_purge must itself evict clean pages, detect the broken secondary index on another
    // surviving row, and rebuild a clean index.db.
    {
        let (mut home, event) = Home::with_secret();
        let kept = home.say("kept", "surviving_event_body");
        home.catch_up();
        assert_eq!(home.reopen_index(), IndexOpenOutcome::Ready);
        assert!(home.index.checkpoint_truncate().unwrap());

        corrupt_docs_autoindex_event_id(&home.paths.index_db(), kept.as_str());

        home.purge(event);
        let report = home.finish(5_200);
        assert!(report.complete, "{report:?}");
        assert_eq!(files_with(home.paths.root(), SECRET), Vec::<PathBuf>::new());

        let fresh = Connection::open(home.paths.index_db()).unwrap();
        let ic: String = fresh
            .query_row("PRAGMA integrity_check(1)", [], |r| r.get(0))
            .unwrap();
        assert_eq!(
            ic, "ok",
            "index.db must be rebuilt cleanly during finish_purge"
        );
    }
}

// --- M2B-16: secondary index corruption in backup & backup source ---

fn corrupt_ix_events_time_2000_to_2001(db_path: &Path) {
    let conn = Connection::open(db_path).unwrap();
    let root_page = usize::try_from(number(
        &conn,
        "SELECT rootpage FROM sqlite_schema WHERE name = 'ix_events_time'",
    ))
    .unwrap();
    let page_size = usize::try_from(number(&conn, "PRAGMA page_size")).unwrap();
    drop(conn);

    let mut data = fs::read(db_path).unwrap();
    let page_start = (root_page - 1) * page_size;
    let page_end = root_page * page_size;
    let needle = 2000i16.to_be_bytes();
    let offset = data[page_start..page_end]
        .windows(needle.len())
        .position(|w| w == needle)
        .expect("expected occurred_at=2000 in ix_events_time page");
    data[page_start + offset + 1] ^= 1;
    fs::write(db_path, &data).unwrap();

    // Confirm quick_check misses it while integrity_check(1) catches it.
    let conn = Connection::open(db_path).unwrap();
    let qc: String = conn
        .query_row("PRAGMA quick_check(1)", [], |r| r.get(0))
        .unwrap();
    let ic: String = conn
        .query_row("PRAGMA integrity_check(1)", [], |r| r.get(0))
        .unwrap();
    assert_eq!(qc, "ok");
    assert!(
        ic.contains("ix_events_time"),
        "unexpected integrity_check: {ic}"
    );
}

#[test]
fn m2b_16_corrupt_secondary_index_in_backup_or_source_is_rejected() {
    // 1. Corrupt ix_events_time in a backup -> verify_backup_file (used by both create_backup and
    //    restore_backup) and restore_backup both refuse, leaving live store untouched.
    let (home, _) = Home::with_secret();
    let bak = home.back_up(4_000);
    corrupt_ix_events_time_2000_to_2001(&bak.path);

    let verify_err = crate::backup::verify_backup_file(&bak.path, None, None).unwrap_err();
    assert!(
        matches!(
            verify_err,
            StoreError::StoreCorrupt {
                reason: "integrity_check_failed"
            }
        ),
        "verify_backup_file must reject secondary index corruption: {verify_err:?}"
    );

    let mut live_home = Home::new();
    live_home.say("other", "surviving_live_store_event");
    let live_paths = live_home.paths.clone();
    drop((live_home.truth, live_home.index));
    let live_bytes = fs::read(live_paths.store_db()).unwrap();

    let err = restore_backup(&live_paths, &bak.path, 5_000).unwrap_err();
    assert!(
        matches!(
            err,
            StoreError::StoreCorrupt {
                reason: "integrity_check_failed"
            }
        ),
        "{err:?}"
    );
    assert_eq!(fs::read(live_paths.store_db()).unwrap(), live_bytes);
    assert!(!live_paths.quarantine_dir().exists());

    // 2. Same corruption in live store.db -> create_backup reports SourceCorrupt and touches nothing.
    let (src_home, _) = Home::with_secret();
    assert!(src_home.truth.checkpoint_wal_truncate().unwrap());
    let src_paths = src_home.paths.clone();
    drop((src_home.truth, src_home.index));
    corrupt_ix_events_time_2000_to_2001(&src_paths.store_db());

    let corrupt_src = TruthStore::open_or_init(&src_paths).unwrap();
    assert_eq!(
        create_backup(&corrupt_src, &src_paths, 6_000).unwrap(),
        BackupOutcome::SourceCorrupt
    );
    assert_eq!(list_backups(&src_paths).unwrap(), Vec::new());
}

// --- M2B-19: snippet anchors on winning query's actually matched whole-word terms ---

#[test]
fn m2b_16_damage_on_the_disk_is_found_while_the_store_is_open() {
    let (mut home, event) = Home::with_secret();
    home.say("kept", "something else that stays");
    home.catch_up();
    let old = home.back_up(1_700);
    home.purge(event);
    assert!(home.truth.checkpoint_wal_truncate().unwrap());
    // Now the connection has read every page while all of them were sound.
    assert!(home.truth.integrity_check().unwrap());
    corrupt_ix_events_time_2000_to_2001(&home.paths.store_db());

    let outcome = create_backup(&home.truth, &home.paths, 4_000).unwrap();
    assert_eq!(outcome, BackupOutcome::SourceCorrupt);

    let report = home.finish(5_000);
    assert_eq!(report.new_backup, failed("source_corrupt"));
    assert!(!report.complete);
    assert!(old.path.exists());
    assert_eq!(list_backups(&home.paths).unwrap().len(), 1);
    assert_eq!(home.truth.purge_cleanup_pending().unwrap(), Some(3_000));
}

#[test]
#[allow(clippy::too_many_lines)]
fn m2b_19_snippet_anchors_on_winning_query_actual_matched_terms() {
    let mut home = Home::new();
    let body = format!("scattered {} dog", "words ".repeat(120));
    home.say("multi", &body);
    let mem_req = base_project_req(home.project.as_str(), "Note", &body);
    let _ = unwrap_written(home.truth.remember(&mem_req, 2_100).unwrap());
    home.catch_up();

    // Multi-query ["cat", "dog"]: "cat" is only a substring of "scattered" and did NOT match;
    // "dog" won with Strong quality and must appear in the snippet.
    let multi_res = found(
        &home.truth,
        &home.index,
        &RecallRequest {
            queries: vec!["cat".into(), "dog".into()],
            ..RecallRequest::default()
        },
    );
    assert_eq!(multi_res.match_quality, Some(MatchQuality::Strong));
    assert_eq!(multi_res.hits.len(), 2);
    for hit in &multi_res.hits {
        let snip = match &hit.item {
            RecallHitItem::Event(e) => &e.snippet.text,
            RecallHitItem::Memory(m) => &m.snippet.text,
        };
        assert!(
            snip.contains("dog"),
            "multi-query snippet missed winning match 'dog': {snip:?}"
        );
    }

    // Single-query ["cat dog"] where "cat" is rarer than "dog" (so IDF weight of "cat" is higher
    // yet "dog" still clears the Weak coverage threshold): "cat" did NOT match as a token, so
    // snippet must still anchor on "dog".
    for i in 0..8 {
        home.say(&format!("bg-{i}"), &format!("background filler {i}"));
    }
    home.catch_up();
    let single_res = found(
        &home.truth,
        &home.index,
        &RecallRequest {
            queries: vec!["cat dog".into()],
            ..RecallRequest::default()
        },
    );
    assert_eq!(single_res.match_quality, Some(MatchQuality::Weak));
    assert_eq!(single_res.hits.len(), 2);
    for hit in &single_res.hits {
        let snip = match &hit.item {
            RecallHitItem::Event(e) => &e.snippet.text,
            RecallHitItem::Memory(m) => &m.snippet.text,
        };
        assert!(
            snip.contains("dog"),
            "single-query snippet missed matched term 'dog': {snip:?}"
        );
    }

    // Human-only memory scan also centers on the winning query's matched term.
    let human_res = found(
        &home.truth,
        &home.index,
        &RecallRequest {
            queries: vec!["cat".into(), "dog".into()],
            include_human_only_states: true,
            ..RecallRequest::default()
        },
    );
    for hit in &human_res.hits {
        let snip = match &hit.item {
            RecallHitItem::Event(e) => &e.snippet.text,
            RecallHitItem::Memory(m) => &m.snippet.text,
        };
        assert!(
            snip.contains("dog"),
            "human-only snippet missed 'dog': {snip:?}"
        );
    }

    // A part of a camelCase word is as good a match as any, and the rarest one is shown.
    let mut home2 = Home::new();
    for i in 0..5 {
        home2.say(&format!("dog-{i}"), "dog only");
    }
    home2.say("camel", &format!("dog {} getCat", "words ".repeat(120)));
    home2.catch_up();
    let res2 = found(
        &home2.truth,
        &home2.index,
        &RecallRequest {
            queries: vec!["cat dog".into()],
            ..RecallRequest::default()
        },
    );
    let camel_hit = res2
        .hits
        .iter()
        .find(|h| matches!(&h.item, RecallHitItem::Event(e) if e.sessions[0].native_session_id == "camel"))
        .unwrap();
    let RecallHitItem::Event(ev) = &camel_hit.item else {
        unreachable!()
    };
    assert!(ev.snippet.text.contains("getCat"), "{:?}", ev.snippet);

    // Winning-query isolation: query 0 contains a rarer whole-word term ("quartz", df=1)
    // alongside unmatched terms so query 0 loses to query 1 ("copper", df=6, coverage=1.0).
    // Snippet must anchor on query 1's "copper", not query 0's rarer "quartz".
    let mut win_home = Home::new();
    let win_body = format!("quartz {} copper", "filler ".repeat(120));
    win_home.say("target", &win_body);
    for i in 0..5 {
        win_home.say(&format!("bg-copper-{i}"), "unrelated copper discussion");
    }
    win_home.catch_up();
    let win_res = found(
        &win_home.truth,
        &win_home.index,
        &RecallRequest {
            queries: vec![
                "quartz missingone missingtwo missingthree".into(),
                "copper".into(),
            ],
            ..RecallRequest::default()
        },
    );
    let target_hit = win_res
        .hits
        .iter()
        .find(|hit| {
            matches!(
                &hit.item,
                RecallHitItem::Event(e) if e.sessions.iter().any(|s| s.native_session_id == "target")
            )
        })
        .expect("expected target event in results");
    let RecallHitItem::Event(ref ev) = target_hit.item else {
        panic!("expected event hit");
    };
    assert!(
        ev.snippet.text.contains("copper"),
        "snippet must anchor on winning query's 'copper', not losing query's rarer 'quartz': {:?}",
        ev.snippet
    );
}

/// The only event that a query finds in a store that has nothing but `text`.
fn find_only_event(text: &str, query: &str) -> Option<EventHit> {
    let mut home = Home::new();
    home.say("only", text);
    home.catch_up();
    let request = RecallRequest {
        queries: vec![query.into()],
        ..RecallRequest::default()
    };
    let mut result = found(&home.truth, &home.index, &request);
    assert!(result.hits.len() <= 1);
    match result.hits.pop()?.item {
        RecallHitItem::Event(event) => Some(event),
        RecallHitItem::Memory(memory) => panic!("{memory:?}"),
    }
}

#[test]
fn m2b_19_a_snippet_shows_what_matched_wherever_it_is_and_however_long() {
    let start = format!("scattered {}", "words ".repeat(110));
    let long = "a".repeat(390);
    for (query, matching) in [
        ("cat", "getCat"),
        // The last sigma of a word has a form of its own when it is written small.
        ("ΟΣ", "ΟΣ"),
        (long.as_str(), long.as_str()),
    ] {
        let event = find_only_event(&format!("{start}{matching}"), query).unwrap();
        assert!(event.snippet.text.ends_with(matching), "{event:?}");
    }
}

#[test]
fn m2b_23_the_end_of_a_chunk_makes_no_words() {
    let text = format!("{}catalog", "字".repeat(1197));
    assert_eq!(find_only_event(&text, "cat"), None);
    let event = find_only_event(&text, "catalog").unwrap();
    assert!(event.snippet.text.ends_with("catalog"), "{event:?}");
}

// M2B-04
#[test]
fn m2b_04_a_new_backup_never_lands_next_to_the_wal_of_an_old_one() {
    let (mut home, event) = Home::with_secret();
    let old = home.back_up(7_000);
    let left_behind: Vec<PathBuf> = ["-wal", "-shm", "-journal"]
        .iter()
        .map(|suffix| {
            home.paths
                .backups_dir()
                .join(format!("{}{suffix}", old.file_name))
        })
        .collect();
    for path in &left_behind {
        fs::write(path, SECRET).unwrap();
    }
    let unrelated = home.paths.backups_dir().join("store-notes.db-wal");
    fs::write(&unrelated, "mine").unwrap();

    home.purge(event);
    let report = home.finish(7_000);
    assert!(report.complete, "{report:?}");
    assert_eq!(files_with(home.paths.root(), SECRET), Vec::<PathBuf>::new());
    assert!(unrelated.exists());

    let backup = report.new_backup_path.unwrap();
    assert_eq!(backup.file_name().unwrap(), "store-0000000007001.db");
    let paths = home.paths.clone();
    drop((home.truth, home.index));
    restore_backup(&paths, &backup, 8_000).unwrap();
    assert_eq!(count_events(&TruthStore::open_or_init(&paths).unwrap()), 0);
}

#[test]
fn m2b_04_a_name_is_taken_as_long_as_any_file_of_an_old_backup_is_left() {
    let home = Home::new();
    fs::create_dir(home.paths.backups_dir()).unwrap();
    for (at, suffix) in [(1_000, "-wal"), (1_001, "-shm"), (1_002, "-journal")] {
        let name = format!("store-{at:013}.db{suffix}");
        fs::write(home.paths.backups_dir().join(name), "rows").unwrap();
    }
    assert_eq!(home.back_up(1_000).timestamp_ms, 1_003);
}

#[test]
fn m2b_04_a_backup_with_an_unfinished_transaction_is_refused() {
    let home = Home::new();
    let backup = home.back_up(1_000);
    for (suffix, expected) in [
        ("-wal", "backup_has_wal"),
        ("-journal", "backup_has_journal"),
    ] {
        let copy = home.paths.root().join(format!("copy{suffix}.db"));
        fs::copy(&backup.path, &copy).unwrap();
        let mut left = copy.clone().into_os_string();
        left.push(suffix);
        fs::write(&left, "rows").unwrap();
        let error = restore_backup(&home.paths, &copy, 2_000).unwrap_err();
        assert!(
            matches!(error, StoreError::StoreCorrupt { reason } if reason == expected),
            "{error:?}"
        );
        // An empty one holds nothing.
        fs::write(&left, "").unwrap();
        let elsewhere = SiltbedPaths::from_root(home.paths.root().join(suffix));
        restore_backup(&elsewhere, &copy, 2_000).unwrap();
    }
}

#[test]
fn m2b_04_rotation_takes_the_files_next_to_an_old_backup_with_it() {
    let home = Home::new();
    let (old, new) = (home.back_up(1_000), home.back_up(2_000));
    let wal_of = |backup: &BackupInfo| {
        let path = home
            .paths
            .backups_dir()
            .join(format!("{}-wal", backup.file_name));
        fs::write(&path, "rows").unwrap();
        path
    };
    let (old_wal, new_wal) = (wal_of(&old), wal_of(&new));
    let report = rotate_backups(&home.paths, 1).unwrap();
    assert_eq!(
        report.deleted,
        [format!("{}-wal", old.file_name), old.file_name.clone()]
    );
    assert!(!old.path.exists() && !old_wal.exists());
    assert!(new.path.exists() && new_wal.exists());
}

// M2B-05
#[test]
fn m2b_05_cleaning_up_touches_only_the_files_of_the_store_that_needs_it() {
    let (mut home, event) = Home::with_secret();
    let mut other = Home::new();
    let backups = [home.back_up(1_000), other.back_up(1_000)];
    let all_left = || backups.iter().all(|backup| backup.path.exists());

    // Nothing was deleted yet, so there is no reason to give up the older backups.
    let report = home.finish(5_000);
    assert!(report.complete);
    let reason = "nothing_pending";
    assert_eq!(report.new_backup, CleanupStepStatus::Skipped { reason });
    assert!(all_left());
    assert_eq!(list_backups(&home.paths).unwrap().len(), 1);

    home.purge(event);
    let mut in_memory = IndexStore::open_in_memory(&home.truth.identity().unwrap()).unwrap();
    let refusals = [
        (
            finish_purge(
                &mut home.truth,
                &mut home.index,
                &mut None,
                &other.paths,
                5_000,
            ),
            "purge_cleanup_store_db",
        ),
        (
            finish_purge(
                &mut home.truth,
                &mut other.index,
                &mut None,
                &home.paths,
                5_000,
            ),
            "purge_cleanup_index_db",
        ),
        (
            finish_purge(
                &mut home.truth,
                &mut in_memory,
                &mut None,
                &home.paths,
                5_000,
            ),
            "purge_cleanup_index_db",
        ),
    ];
    for (result, expected) in refusals {
        let error = result.unwrap_err();
        assert!(
            matches!(error, StoreError::UnsafePath { context } if context == expected),
            "{expected}: {error:?}"
        );
    }
    assert!(all_left());
    assert_eq!(home.truth.purge_cleanup_pending().unwrap(), Some(3_000));

    assert!(home.finish(5_000).complete);
    assert!(!backups[0].path.exists() && backups[1].path.exists());
}

#[test]
fn m2b_05_cleaning_up_refuses_files_that_were_replaced_after_they_were_opened() {
    for name in ["store.db", "index.db"] {
        let (mut home, event) = Home::with_secret();
        let backup = home.back_up(1_000);
        home.purge(event);
        let path = home.paths.root().join(name);
        let aside = home.paths.root().join("aside.db");
        fs::rename(&path, &aside).unwrap();
        fs::copy(&aside, &path).unwrap();

        let result = finish_purge(
            &mut home.truth,
            &mut home.index,
            &mut None,
            &home.paths,
            5_000,
        );
        assert!(
            matches!(result, Err(StoreError::UnsafePath { .. })),
            "{name}"
        );
        assert!(backup.path.exists(), "{name}");
        assert_eq!(home.truth.purge_cleanup_pending().unwrap(), Some(3_000));
    }
}

#[test]
fn m2b_05_restoring_the_new_backup_before_the_old_ones_are_gone_goes_on_cleaning_up() {
    let (mut home, event) = Home::with_secret();
    let old = home.back_up(1_000);
    home.purge(event);
    let report = finish_purge_failing_at(
        Some(CleanupStep::DeleteOldBackups),
        &mut home.truth,
        &mut home.index,
        &mut None,
        &home.paths,
        4_000,
    )
    .unwrap();
    assert!(!report.complete && old.path.exists());

    let Home {
        _dir,
        paths,
        truth,
        index,
        ..
    } = home;
    drop((truth, index));
    let restored = restore_backup(&paths, &report.new_backup_path.unwrap(), 4_001).unwrap();
    assert_eq!(restored.purge_cleanup_pending, Some(3_000));
    let mut truth = TruthStore::open_or_init(&paths).unwrap();
    let (mut index, _) = IndexStore::open(&paths, &truth.identity().unwrap()).unwrap();
    let report = finish_purge(&mut truth, &mut index, &mut None, &paths, 4_002).unwrap();
    assert!(report.complete, "{report:?}");
    assert_eq!(
        files_with(&paths.backups_dir(), SECRET),
        Vec::<PathBuf>::new()
    );

    // The backup that is left has nothing to clean up any more, however often it is restored.
    drop((truth, index));
    let backups = list_backups(&paths).unwrap();
    assert_eq!(backups.len(), 1);
    let restored = restore_backup(&paths, &backups[0].path, 4_003).unwrap();
    assert_eq!(restored.purge_cleanup_pending, None);
}

// M2B-06
#[test]
fn m2b_06_a_backup_whose_rows_refer_to_missing_ones_is_refused() {
    let home = Home::new();
    let backup = home.back_up(1_000);
    let conn = Connection::open(&backup.path).unwrap();
    conn.execute_batch(
        "PRAGMA foreign_keys = OFF;
         INSERT INTO project_aliases(kind, value, project_id) VALUES ('cwd', '/x', 'missing');",
    )
    .unwrap();
    drop(conn);
    let error = restore_backup(&home.paths, &backup.path, 2_000).unwrap_err();
    let expected = "foreign_key_check_failed";
    assert!(
        matches!(error, StoreError::StoreCorrupt { reason } if reason == expected),
        "{error:?}"
    );
    assert!(!home.paths.quarantine_dir().exists());
}

#[test]
fn m2b_06_a_backup_with_other_tables_than_the_store_is_refused() {
    let home = Home::new();
    let good = home.back_up(1_000);
    let live = fs::read(home.paths.store_db()).unwrap();
    for change in [
        "DROP TABLE tombstones",
        "DROP INDEX ix_events_time",
        "ALTER TABLE events RENAME COLUMN text TO body",
        "CREATE TABLE extra (x)",
    ] {
        let bad = home.paths.root().join("bad.db");
        fs::copy(&good.path, &bad).unwrap();
        let conn = Connection::open(&bad).unwrap();
        conn.execute_batch(&format!("PRAGMA journal_mode = DELETE; {change};"))
            .unwrap();
        drop(conn);
        let error = restore_backup(&home.paths, &bad, 2_000).unwrap_err();
        let expected = "backup_schema_mismatch";
        assert!(
            matches!(error, StoreError::StoreCorrupt { reason } if reason == expected),
            "{change}: {error:?}"
        );
    }
    assert_eq!(fs::read(home.paths.store_db()).unwrap(), live);
    assert!(!home.paths.quarantine_dir().exists());
}

fn only(project: &ProjectId) -> RecallRequest {
    RecallRequest {
        projects: RecallProjectFilter::Only(project.clone()),
        ..RecallRequest::default()
    }
}

fn found(truth: &TruthStore, index: &IndexStore, req: &RecallRequest) -> RecallResult {
    unwrap_ok(recall(truth, index, req, 9_000).unwrap())
}

// M2B-07
#[test]
fn m2b_07_a_hit_names_only_sessions_of_the_projects_asked_for() {
    let mut home = Home::new();
    let merged = create_proj(&mut home.truth, "/repo/merged", 1_000);
    let other = create_proj(&mut home.truth, "/repo/other", 1_000);
    home.truth
        .connection()
        .execute(
            "UPDATE projects SET merged_into = ?1 WHERE id = ?2",
            [home.project.as_str(), merged.as_str()],
        )
        .unwrap();

    let projects = [
        ("own", Some(&home.project)),
        ("merged", Some(&merged)),
        ("other", Some(&other)),
        ("unsorted", None),
    ];
    let sessions = projects.map(|(name, project)| {
        let mut session = make_session(name);
        session.project_id = project.cloned();
        session
    });
    let events = projects.map(|(name, _)| make_event("claude_code", name, "shared", 0, "one word"));
    let batch = IngestBatch {
        provider: "claude_code".into(),
        locator: "/logs/shared.jsonl".into(),
        expected_cursor: None,
        next_cursor: make_cursor(10),
        fingerprint: None,
        parser_version: 1,
        author_rule_version: 1,
        file: None,
        reread: false,
        sessions: sessions.to_vec(),
        events: events.to_vec(),
        issues: Vec::new(),
    };
    ingest_by_session(&mut home.truth, &batch, 2_000);
    home.catch_up();

    let asked = [
        (only(&home.project), vec!["merged", "own"]),
        (only(&other), vec!["other"]),
        (
            RecallRequest::default(),
            vec!["merged", "other", "own", "unsorted"],
        ),
    ];
    for (req, expected) in asked {
        for queries in [vec![], vec!["word".to_string()]] {
            let req = RecallRequest {
                queries,
                ..req.clone()
            };
            let result = found(&home.truth, &home.index, &req);
            let [hit] = result.hits.as_slice() else {
                panic!("expected one hit: {result:?}");
            };
            let RecallHitItem::Event(event) = &hit.item else {
                panic!("expected an event");
            };
            let mut names: Vec<&str> = event
                .sessions
                .iter()
                .map(|session| session.native_session_id.as_str())
                .collect();
            names.sort_unstable();
            assert_eq!(names, expected);
        }
    }
}

// M2B-08
#[test]
fn m2b_08_copies_are_counted_wherever_a_text_starts() {
    let long = "x".repeat(5_000);
    for (deleted, copy, expected) in [
        ("abcdefghijklmnop", "xxabcdefghijklmnopyy", 1),
        ("abcdefghijklmno", "xxabcdefghijklmnoyy", 0),
        (
            "规则规则规则规则 项目项目项目项目",
            &format!("规则规则规则规则{}项目项目项目项目", " ".repeat(1_500)),
            1,
        ),
        // Only the start is the same.
        (
            &format!("{long} and one end"),
            &format!("{long} and another end"),
            0,
        ),
        (
            &format!("{long} end"),
            &format!("so {long} end, he said"),
            1,
        ),
        ("exactly8", "exactly8", 1),
        ("exactly8", "not exactly8", 0),
        ("seven77", "seven77", 0),
    ] {
        let mut home = Home::new();
        let event = home.say("deleted", deleted);
        home.say("copy", copy);
        home.say("unrelated", "nothing of the kind");
        let counted = count_events_sharing_text(&home.truth, &PurgeTarget::Event(event));
        assert_eq!(counted.unwrap(), Some(expected), "{deleted:.20}");
    }
}

// M2B-10
#[test]
fn m2b_10_every_connection_is_configured_before_its_first_query() {
    let home = Home::new();
    let settings = |conn: &Connection| {
        [
            "temp_store",
            "secure_delete",
            "foreign_keys",
            "busy_timeout",
        ]
        .map(|name| number(conn, &format!("PRAGMA {name}")))
    };
    let expected = [2, 1, 1, 5_000];
    let store_db = home.paths.store_db();
    let connections = [
        open_connection(&store_db, OpenFlags::SQLITE_OPEN_READ_WRITE).unwrap(),
        open_probe(&store_db, true).unwrap(),
        open_probe(&store_db, false).unwrap(),
    ];
    for conn in connections.iter().chain([
        home.truth.connection(),
        home.index.connection(),
        TruthStore::open_in_memory().unwrap().connection(),
    ]) {
        assert_eq!(settings(conn), expected);
    }

    // Nothing else in this crate opens a database file.
    let source = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let mut opening = Vec::new();
    for dir in [source.clone(), source.join("search")] {
        for entry in fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_file() {
                let code = fs::read_to_string(&path).unwrap();
                let name = path.file_name().unwrap().to_str().unwrap().to_string();
                opening.extend(
                    code.matches("Connection::open_with_flags(")
                        .chain(code.matches("Connection::open("))
                        .map(|_| name.clone()),
                );
            }
        }
    }
    opening.sort();
    assert_eq!(opening, ["t3.rs", "truth.rs"]);
}

// M2B-11
#[test]
fn m2b_11_a_quarantine_that_cannot_be_read_does_not_hide_what_was_done() {
    let (mut home, event) = Home::with_secret();
    let old = home.back_up(1_000);
    home.purge(event);
    let quarantine = home.paths.quarantine_dir();
    fs::write(&quarantine, "not a directory").unwrap();

    let report = home.finish(5_000);
    assert!(!report.complete);
    assert_eq!(report.quarantine_listed, failed("unsafe_path"));
    assert_eq!(report.quarantine_entries, std::slice::from_ref(&quarantine));
    assert_eq!(report.deleted_backups, [old.file_name]);
    assert!(report.new_backup_path.unwrap().exists());
    assert_eq!(home.truth.purge_cleanup_pending().unwrap(), Some(3_000));

    fs::remove_file(&quarantine).unwrap();
    assert!(home.finish(5_001).complete);
}

#[test]
fn m2b_11_a_directory_that_cannot_be_read_counts_as_not_cleaned_up() {
    let home = Home::new();
    let old = home.back_up(1_000);
    let dir = home.paths.backups_dir();
    let restore_tmp = ".store-restore-0123456789abcdef0123456789abcdef.db.tmp";
    fs::write(home.paths.root().join(restore_tmp), "copy").unwrap();

    fs::set_permissions(&dir, fs::Permissions::from_mode(0o300)).unwrap();
    let removed = remove_all_backups_except(&home.paths, "store-0000000002000.db");
    fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).unwrap();
    assert_eq!(
        removed,
        RemoveBackupsResult {
            deleted: vec![restore_tmp.to_string()],
            failed: vec![dir.display().to_string()],
        }
    );
    assert!(old.path.exists());
}

// M2B-12
#[test]
fn m2b_12_nothing_is_earlier_than_the_first_moment() {
    let mut home = Home::new();
    ingest_one(
        &mut home.truth,
        "/logs/first.jsonl",
        "first",
        None,
        "first",
        "the first word",
        AuthorKind::Human,
        Some(i64::MIN),
        2_000,
    );
    home.catch_up();
    for queries in [vec![], vec!["word".to_string()]] {
        for (before, hits) in [(i64::MIN, 0), (i64::MIN + 1, 1)] {
            let req = RecallRequest {
                queries: queries.clone(),
                before: Some(before),
                ..RecallRequest::default()
            };
            assert_eq!(found(&home.truth, &home.index, &req).hits.len(), hits);
        }
    }
}

// M2B-13
#[test]
fn m2b_13_people_see_the_text_of_every_memory_on_the_page() {
    let mut home = Home::new();
    for number in 0..30 {
        let body = format!("shared words {}number{number}", "filler ".repeat(200));
        let req = base_project_req(home.project.as_str(), &format!("Memory {number}"), &body);
        unwrap_written(home.truth.remember(&req, 2_000 + number).unwrap());
    }
    for queries in [vec![], vec!["shared".to_string()]] {
        let mut req = RecallRequest {
            queries,
            include_human_only_states: true,
            limit: 7,
            ..RecallRequest::default()
        };
        let mut seen = Vec::new();
        loop {
            let page = found(&home.truth, &home.index, &req);
            for hit in &page.hits {
                let RecallHitItem::Memory(memory) = &hit.item else {
                    panic!("expected a memory");
                };
                assert!(memory.snippet.text.contains("shared words"));
                assert!(memory.snippet.text.starts_with(&memory.title));
                seen.push(memory.title.clone());
            }
            req.cursor = page.next_cursor;
            if req.cursor.is_none() {
                break;
            }
        }
        let latest_first: Vec<String> = (0..30).rev().map(|n| format!("Memory {n}")).collect();
        assert_eq!(seen, latest_first);
    }
}

/// `count` events that the index offers first and the truth store turns down, then one that counts.
fn found_behind(count: usize) -> usize {
    let mut home = Home::new();
    let mut said = |session: &str, numbers: std::ops::Range<usize>, text: &str| {
        let first = numbers.start;
        let batch = IngestBatch {
            provider: "claude_code".into(),
            locator: format!("/logs/{session}-{first}.jsonl"),
            expected_cursor: None,
            next_cursor: make_cursor(10),
            fingerprint: None,
            parser_version: 1,
            author_rule_version: 1,
            file: None,
            reread: false,
            sessions: vec![make_session(session)],
            events: numbers
                .map(|n| {
                    let key = format!("{session}-{n}");
                    let ordinal = i64::try_from(n).unwrap();
                    make_event("claude_code", session, &key, ordinal, text)
                })
                .collect(),
            issues: Vec::new(),
        };
        ingest_by_session(&mut home.truth, &batch, 2_000);
    };
    for start in (0..count).step_by(200) {
        said("excluded", start..count.min(start + 200), "needle");
    }
    said("wanted", 0..1, &format!("needle {}", "straw ".repeat(100)));
    home.catch_up();

    let req = RecallRequest {
        queries: vec!["needle".into()],
        exclude_session: Some(ExcludeSession {
            provider: "claude_code".into(),
            native_session_id: "excluded".into(),
        }),
        ..RecallRequest::default()
    };
    let result = found(&home.truth, &home.index, &req);
    let wanted = super::event_id(&home.truth, "wanted-0");
    for hit in &result.hits {
        assert!(matches!(&hit.item, RecallHitItem::Event(event) if event.event_id == wanted));
    }
    result.hits.len()
}

#[test]
fn m2b_search_looks_at_exactly_a_thousand_documents_of_a_layer() {
    assert_eq!(found_behind(999), 1);
    assert_eq!(found_behind(1_000), 0);
}

#[test]
fn fts5vocab_matches_rust_tokenize_random_combinations() {
    use siltbed_core::lexical::{FtsColumn, tokenize};
    use std::collections::BTreeSet;

    let mut state: u64 = 0x00C0_FFEE_2026_1224;
    let mut next_u32 = || -> u32 {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        u32::try_from((state >> 16) & 0xFFFF_FFFF).unwrap()
    };

    let specials = [
        'İ',
        'ẞ',
        'ß',
        'ﬁ',
        'Σ',
        'σ',
        'ς',
        'Ο',
        '\u{0301}',
        '\u{0307}',
        '\u{3099}',
        '\u{30FB}',
        '\u{30A0}',
        '\u{1100}',
        'あ',
        'カ',
        '한',
        '𰀀',
        '\u{323B0}',
        '\u{E000}',
        '\u{F8FF}',
        '\u{10400}',
        '\u{1F600}',
        '_',
        '-',
        '.',
        '/',
        ':',
        '@',
        '#',
        '+',
        '$',
        ' ',
        '\n',
    ];

    let mut home = Home::new();
    let mut expected: BTreeSet<(String, String)> = BTreeSet::new();

    for doc_idx in 0..80usize {
        let mut text = String::new();
        for _ in 0..40 {
            let ch = match next_u32() % 6 {
                0 => specials[usize::try_from(next_u32()).unwrap() % specials.len()],
                1 => {
                    // Valid non-ASCII scalar across the full Unicode range (including new scripts & PUA).
                    loop {
                        let cp = 0x0080 + (next_u32() % (0x10_FFFF - 0x0080));
                        if let Some(c) = char::from_u32(cp) {
                            break c;
                        }
                    }
                }
                2 => char::from_u32(0x0300 + (next_u32() % 0x70)).unwrap(), // Combining diacritics
                3 => char::from_u32(0x4E00 + (next_u32() % 0x100)).unwrap(), // CJK
                4 => char::from_u32(0x0370 + (next_u32() % 0x80)).unwrap(), // Greek
                _ => {
                    let ascii = b"abcABC012_-./:@#+$ !?;,";
                    char::from(ascii[usize::try_from(next_u32()).unwrap() % ascii.len()])
                }
            };
            text.push(ch);
        }
        // Keep the text short enough to stay in a single chunk so every token is indexed directly.
        for token in tokenize(&text) {
            let col = match token.column {
                FtsColumn::Bi => "bi",
                FtsColumn::Uni => "uni",
                FtsColumn::Ident => "ident",
            };
            expected.insert((col.to_string(), token.term));
        }
        home.say(&format!("u-{doc_idx}"), &text);
    }
    home.catch_up();

    home.index
        .connection()
        .execute_batch(
            "CREATE VIRTUAL TABLE IF NOT EXISTS temp.unicode_vocab USING fts5vocab(main, docs_fts, col);",
        )
        .unwrap();
    let mut stmt = home
        .index
        .connection()
        .prepare("SELECT col, term FROM temp.unicode_vocab")
        .unwrap();
    let actual: BTreeSet<(String, String)> = stmt
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();

    assert_eq!(actual, expected);
}

fn seed_all_unicode_scalar_events(home: &mut Home, scalars: &[char], scalars_per_event: usize) {
    let tx = home.truth.write_tx().unwrap();
    tx.execute(
        "INSERT INTO sessions(id, provider, native_session_id, project_id, started_at, last_event_at)
         VALUES ('s-unicode', 'claude_code', 'ns-unicode', ?1, 1000, 1000)",
        [home.project.as_str()],
    )
    .unwrap();
    let mut ins_ev = tx
        .prepare(
            "INSERT INTO events(
                id, provider, dedupe_key, role, author_kind, author_basis,
                origin_kind, text, quoted_spans, actions, vendor_meta,
                content_hash, occurred_at, recorded_at
             ) VALUES (
                ?1, 'claude_code', ?2, 'user', 'human', 'direct',
                'direct', ?3, '[]', '[]', '{}',
                X'01', 2000, 2000
             )",
        )
        .unwrap();
    let mut ins_se = tx
        .prepare(
            "INSERT INTO session_events(
                session_id, event_id, ordinal,
                parser_version, author_rule_version, redactor_version
             ) VALUES ('s-unicode', ?1, ?2, 1, 1, 2)",
        )
        .unwrap();

    let mut text = String::with_capacity(scalars_per_event * 16 + 1);
    for (batch_idx, chunk) in scalars.chunks(scalars_per_event).enumerate() {
        text.clear();
        let base = batch_idx * scalars_per_event;
        for (offset, &ch) in chunk.iter().enumerate() {
            let next = scalars[(base + offset + 1) % scalars.len()];
            // Every scalar appears isolated between spaces, adjacent to `甲` (for CJK bigrams),
            // and adjacent to the next Unicode scalar value.
            text.push(' ');
            text.push(ch);
            text.push(' ');
            text.push('甲');
            text.push(ch);
            text.push(next);
        }
        text.push(' ');
        let eid = format!("uni-{batch_idx:05}");
        let ord = i64::try_from(batch_idx).unwrap();
        ins_ev.execute(rusqlite::params![eid, eid, text]).unwrap();
        ins_se.execute(rusqlite::params![eid, ord]).unwrap();
    }
    drop(ins_se);
    drop(ins_ev);
    tx.commit().unwrap();
}

#[test]
fn fts5vocab_matches_rust_tokenize_all_unicode_scalars() {
    use siltbed_core::lexical::{FtsColumn, tokenize};
    use std::collections::HashSet;

    const SCALARS_PER_EVENT: usize = 190;

    let scalars: Vec<char> = (0u32..=0x10_FFFF).filter_map(char::from_u32).collect();
    assert_eq!(scalars.len(), 1_112_064);

    let mut home = Home::new();
    // Insert directly into truth tables in one transaction so redaction and NUL filtering cannot
    // alter or drop any of the 1,112,064 Unicode scalars, then build index.db through the real
    // `IndexStore::rebuild` -> `index_render::render_entity` path.
    let total_events = scalars.len().div_ceil(SCALARS_PER_EVENT);
    seed_all_unicode_scalar_events(&mut home, &scalars, SCALARS_PER_EVENT);

    let rebuilt = home.index.rebuild(&home.truth).unwrap();
    assert_eq!(rebuilt.events_indexed, total_events);

    // Compute expected `(col, term)` set from the exact texts stored in truth `events`.
    let mut expected: HashSet<(String, String)> = HashSet::with_capacity(300_000);
    let mut stored_events = 0usize;
    {
        let mut stmt = home
            .truth
            .connection()
            .prepare("SELECT text FROM events")
            .unwrap();
        let mut rows = stmt.query([]).unwrap();
        while let Some(row) = rows.next().unwrap() {
            let stored_text: String = row.get(0).unwrap();
            stored_events += 1;
            for token in tokenize(&stored_text) {
                let col = match token.column {
                    FtsColumn::Bi => "bi",
                    FtsColumn::Uni => "uni",
                    FtsColumn::Ident => "ident",
                };
                expected.insert((col.to_string(), token.term));
            }
        }
    }
    assert_eq!(stored_events, total_events);

    home.index
        .connection()
        .execute_batch(
            "CREATE VIRTUAL TABLE IF NOT EXISTS temp.all_unicode_vocab USING fts5vocab(main, docs_fts, col);",
        )
        .unwrap();
    let mut stmt = home
        .index
        .connection()
        .prepare("SELECT col, term FROM temp.all_unicode_vocab")
        .unwrap();
    let actual: HashSet<(String, String)> = stmt
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();

    let only_in_actual: Vec<_> = actual.difference(&expected).take(10).collect();
    let only_in_expected: Vec<_> = expected.difference(&actual).take(10).collect();
    assert!(
        only_in_actual.is_empty() && only_in_expected.is_empty(),
        "vocab mismatch across 1,112,064 scalars: only_in_actual={only_in_actual:?}, only_in_expected={only_in_expected:?}"
    );
    assert_eq!(actual.len(), expected.len());
}

#[test]
fn greek_final_sigma_coverage_matches_spec_formula() {
    let mut home = Home::new();
    home.say("one", "ΟΣ");
    home.say("two", "ΟΣ");
    home.say("three", "rareword");
    home.catch_up();

    let req = RecallRequest {
        queries: vec!["ΟΣ rareword".into()],
        ..RecallRequest::default()
    };
    let res = found(&home.truth, &home.index, &req);
    assert_eq!(res.hits.len(), 3);

    // Independently compute expected IDF-weighted coverages per §3.6:
    // idf(N, df) = ln(1 + (N - df + 0.5) / (df + 0.5)), with N = 3, df("οσ") = 2, df("rareword") = 1.
    let n = 3.0_f64;
    let idf_sigma = (1.0 + (n - 2.0 + 0.5) / (2.0 + 0.5)).ln();
    let idf_rare = (1.0 + (n - 1.0 + 0.5) / (1.0 + 0.5)).ln();
    let total = idf_sigma + idf_rare;
    let expected_sigma_cov = idf_sigma / total;
    let expected_rare_cov = idf_rare / total;

    for hit in &res.hits {
        let RecallHitItem::Event(ref ev) = hit.item else {
            panic!("expected event hit");
        };
        if ev.snippet.text == "rareword" {
            assert!(
                (hit.coverage - expected_rare_cov).abs() < 1e-6,
                "rareword coverage {}, expected {expected_rare_cov}",
                hit.coverage
            );
        } else if ev.snippet.text == "ΟΣ" {
            assert!(
                (hit.coverage - expected_sigma_cov).abs() < 1e-6,
                "ΟΣ coverage {}, expected {expected_sigma_cov}",
                hit.coverage
            );
        } else {
            panic!("unexpected snippet {:?}", ev.snippet.text);
        }
    }
}

#[test]
fn long_dot_run_chunking_does_not_fabricate_whole_word_match() {
    let text = format!("cat-dog{}bird", ".".repeat(3_000));
    let mut home = Home::new();
    home.say("dots", &text);
    home.catch_up();

    let req = RecallRequest {
        queries: vec!["cat-dog".into()],
        ..RecallRequest::default()
    };
    let res = found(&home.truth, &home.index, &req);
    // Only the split parts "cat" and "dog" exist in the text; "cat-dog" itself is not a token,
    // so coverage cannot reach 1.0.
    let hit = res.hits.first().expect("expected split parts to match");
    assert!(
        hit.coverage < 0.99,
        "fabricated whole-word 'cat-dog' gave coverage {}",
        hit.coverage
    );
}

#[test]
fn overlong_version_is_not_searchable_by_numeric_fragment() {
    let overlong_bare = format!("{}1", "1.".repeat(256));
    assert_eq!(find_only_event(&overlong_bare, "1"), None);

    let overlong_v = format!("v{}1", "1.".repeat(256));
    assert_eq!(find_only_event(&overlong_v, "1"), None);
    assert!(
        find_only_event(&overlong_v, "v1").is_some(),
        "letter-attached leading segment `v1` in >512 dotted run is an ordinary word"
    );

    let bare_512 = format!("{}.5", "1".repeat(510));
    let v_513 = format!("v{bare_512}");
    let hit = find_only_event(&v_513, &bare_512);
    assert!(
        hit.is_some(),
        "512-char bare version should remain searchable"
    );
}

#[test]
fn snippet_prefers_longer_term_by_char_count_not_bytes() {
    let text = format!("中文 {}abcd", "other ".repeat(110));
    let event = find_only_event(&text, "中文 abcd").unwrap();
    assert!(
        event.snippet.text.contains("abcd"),
        "expected 4-char 'abcd' over 2-char '中文': {:?}",
        event.snippet
    );
    assert!(
        !event.snippet.text.contains("中文"),
        "snippet should anchor on 'abcd', not '中文': {:?}",
        event.snippet
    );
}

#[test]
fn snippet_prefers_longer_equally_rare_term_even_when_lexicographically_later() {
    // "aaa" is shorter, earlier, and lexicographically smaller than "zzzzz"; both have df = 1.
    // Removing the length comparison makes "aaa" win on tie-breakers and fails this test.
    let text = format!("aaa {}zzzzz", "other ".repeat(110));
    let event = find_only_event(&text, "aaa zzzzz").unwrap();
    assert!(
        event.snippet.text.contains("zzzzz"),
        "expected longer term 'zzzzz' over 'aaa': {:?}",
        event.snippet
    );
    assert!(
        !event.snippet.text.contains("aaa"),
        "snippet should anchor on 'zzzzz', not 'aaa': {:?}",
        event.snippet
    );
}

#[test]
fn finish_purge_rebuilds_index_when_fts_secure_delete_disabled() {
    let mut home = Home::new();
    let id = home.say("remove", "zebrafishlist");
    home.say("remains", "the other event");
    home.catch_up();

    home.index
        .connection()
        .execute_batch("INSERT INTO docs_fts(docs_fts, rank) VALUES('secure-delete', 0);")
        .unwrap();

    home.purge(id);
    let report = home.finish(5_000);
    assert!(report.complete, "{report:?}");
    assert!(
        files_with(home.paths.root(), "zebrafishlist").is_empty(),
        "deleted text remained after finish_purge with disabled FTS secure-delete"
    );
    let secure_delete: i64 = home
        .index
        .connection()
        .query_row(
            "SELECT v FROM docs_fts_config WHERE k = 'secure-delete'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(secure_delete, 1);
}

/// Words without a row in `docs` belong to nobody, so neither catching up nor comparing `docs` with
/// the store can find them. Only the full check of the index does.
#[test]
fn finish_purge_rebuilds_index_when_words_have_lost_their_docs_row() {
    let mut home = Home::new();
    let id = home.say("remove", "zebrafishlist");
    home.say("remains", "the other event");
    home.catch_up();

    let removed = home
        .index
        .connection()
        .execute("DELETE FROM docs WHERE entity_id = ?1", [id.as_str()])
        .unwrap();
    assert_eq!(removed, 1);

    home.purge(id);
    let report = home.finish(5_000);
    assert!(report.complete, "{report:?}");
    assert_eq!(
        files_with(home.paths.root(), "zebrafishlist"),
        Vec::<PathBuf>::new()
    );
}

#[test]
fn undo_quarantine_finishes_when_root_store_has_single_link() {
    // 1. Interrupted undo after store.db link was already unlinked (root nlink == 1):
    //    must still rename `.undo-<uuid>-<orig>` back to `<orig>` preserving user files.
    {
        let home = Home::new();
        let qroot = home.paths.quarantine_dir();
        fs::create_dir(&qroot).unwrap();
        let undo_dir = qroot.join(".undo-0123456789abcdef0123456789abcdef-store-4000-2");
        fs::create_dir(&undo_dir).unwrap();
        fs::write(undo_dir.join("user-note.txt"), b"keep-me").unwrap();

        let truth = TruthStore::open_or_init(&home.paths).unwrap();
        drop(truth);
        assert!(!undo_dir.exists(), "undo dir must be renamed back");
        assert_eq!(
            fs::read(qroot.join("store-4000-2").join("user-note.txt")).unwrap(),
            b"keep-me"
        );
    }

    // 2. If original name is already occupied, choose the next free `-<n>` without overwriting it.
    {
        let home = Home::new();
        let qroot = home.paths.quarantine_dir();
        fs::create_dir(&qroot).unwrap();
        let occupied = qroot.join("store-4000");
        fs::create_dir(&occupied).unwrap();
        fs::write(occupied.join("existing.txt"), b"do-not-overwrite").unwrap();
        let undo_dir = qroot.join(".undo-0123456789abcdef0123456789abcdef-store-4000");
        fs::create_dir(&undo_dir).unwrap();
        fs::write(undo_dir.join("user-note.txt"), b"keep-me").unwrap();

        let _ = TruthStore::open_or_init(&home.paths).unwrap();
        assert!(!undo_dir.exists());
        assert_eq!(
            fs::read(occupied.join("existing.txt")).unwrap(),
            b"do-not-overwrite"
        );
        assert_eq!(
            fs::read(qroot.join("store-4000-1").join("user-note.txt")).unwrap(),
            b"keep-me"
        );
    }

    // 3. Empty `.undo-...` dir with root nlink == 1 is removed cleanly.
    {
        let home = Home::new();
        let qroot = home.paths.quarantine_dir();
        fs::create_dir(&qroot).unwrap();
        let undo_dir = qroot.join(".undo-0123456789abcdef0123456789abcdef-store-4000");
        fs::create_dir(&undo_dir).unwrap();

        let _ = TruthStore::open_or_init(&home.paths).unwrap();
        assert!(!undo_dir.exists());
        assert!(!qroot.join("store-4000").exists());
    }

    // 4. When root has NO store.db, `.undo-...` containing store.db is left untouched because it
    //    may be the only copy left; `.undo-...` without store.db is still finished.
    {
        let fx = store_with_a_purge_in_its_wal();
        let (paths, root) = (&fx.paths, fx.paths.root());
        let undo_with_store = paths
            .quarantine_dir()
            .join(".undo-0123456789abcdef0123456789abcdef-store-4000");
        fs::create_dir(&undo_with_store).unwrap();
        for name in ["store.db", "store.db-wal", "store.db-shm"] {
            fs::hard_link(root.join(name), undo_with_store.join(name)).unwrap();
        }
        fs::remove_file(paths.store_db()).unwrap();

        let undo_note_only = paths
            .quarantine_dir()
            .join(".undo-fedcba9876543210fedcba9876543210-store-5000");
        fs::create_dir(&undo_note_only).unwrap();
        fs::write(undo_note_only.join("note.txt"), b"alone").unwrap();

        assert_eq!(reconcile_quarantine(paths).unwrap(), None);
        for name in ["store.db", "store.db-wal", "store.db-shm"] {
            assert!(undo_with_store.join(name).exists(), "{name}");
        }
        assert!(!paths.quarantine_dir().join("store-4000").exists());
        assert!(!undo_note_only.exists());
        assert_eq!(
            fs::read(paths.quarantine_dir().join("store-5000").join("note.txt")).unwrap(),
            b"alone"
        );
    }

    // 5. When quarantine/ exists and is unreadable, open_or_init propagates the error even if
    //    root store.db has nlink == 1, because it must check for `.undo-...` directories.
    {
        let fx = store_with_a_purge_in_its_wal();
        fs::set_permissions(fx.paths.quarantine_dir(), fs::Permissions::from_mode(0o000)).unwrap();
        let res = TruthStore::open_or_init(&fx.paths);
        fs::set_permissions(fx.paths.quarantine_dir(), fs::Permissions::from_mode(0o700)).unwrap();
        assert!(matches!(res, Err(StoreError::Io(_))));
    }
}

#[test]
fn undo_quarantine_keeps_undo_name_if_store_db_remains_and_blocks_restore() {
    let mut home = Home::new();
    let backup = home.back_up(1_000).path;
    let qroot = home.paths.quarantine_dir();
    fs::create_dir(&qroot).unwrap();

    // `.undo-...` contains a separate unlinked copy of store.db alongside a user file.
    let undo_dir = qroot.join(".undo-0123456789abcdef0123456789abcdef-store-4000");
    fs::create_dir(&undo_dir).unwrap();
    fs::copy(&backup, undo_dir.join("store.db")).unwrap();
    fs::write(undo_dir.join("user-note.txt"), b"keep-me").unwrap();

    // Reconcile must NOT rename it back to formal `store-4000` while `store.db` is still inside.
    let _ = TruthStore::open_or_init(&home.paths).unwrap();
    assert!(
        undo_dir.exists(),
        "undo dir with store.db must not become formal"
    );
    assert!(!qroot.join("store-4000").exists());
    assert_eq!(
        fs::read(undo_dir.join("user-note.txt")).unwrap(),
        b"keep-me"
    );

    // Restoring from an `.undo-...` directory must be rejected (both directly and via symlink).
    let target = tempfile::tempdir().unwrap();
    let direct = restore_backup(
        &SiltbedPaths::from_root(target.path()),
        &undo_dir.join("store.db"),
        5_000,
    );
    assert!(
        matches!(
            direct,
            Err(StoreError::StoreCorrupt {
                reason: "backup_in_unfinished_quarantine"
            })
        ),
        "{direct:?}"
    );
    let alias_holder = tempfile::tempdir().unwrap();
    let alias = alias_holder.path().join("alias");
    std::os::unix::fs::symlink(&undo_dir, &alias).unwrap();
    let via_alias = restore_backup(
        &SiltbedPaths::from_root(target.path()),
        &alias.join("store.db"),
        5_000,
    );
    assert!(
        matches!(
            via_alias,
            Err(StoreError::StoreCorrupt {
                reason: "backup_in_unfinished_quarantine"
            })
        ),
        "{via_alias:?}"
    );

    // Purge cleanup report still lists `.undo-...` among quarantine entries.
    let id = home.say("to-purge", SECRET);
    home.catch_up();
    home.purge(id);
    let report = home.finish(6_000);
    assert!(report.complete, "{report:?}");
    assert!(
        report.quarantine_entries.contains(&undo_dir),
        "quarantine_entries missed undo dir: {:?}",
        report.quarantine_entries
    );
}

#[test]
fn retry_after_kill_syncs_root_parent_and_backups_parent() {
    // 1. Root directory created by a killed prior attempt before syncing its parent:
    //    retrying `open_or_init` must sync the parent directory of `root` as well as `root`.
    {
        let outer = tempfile::tempdir().unwrap();
        let root = outer.path().join("root");
        fs::create_dir(&root).unwrap();

        start_fs_recording();
        let _truth = TruthStore::open_or_init(&SiltbedPaths::from_root(&root)).unwrap();
        let ops = take_fs_recording();
        assert!(
            ops.contains(&FsOp::FsyncDir(outer.path().to_path_buf())),
            "retrying open_or_init on existing root must sync parent dir: {ops:?}"
        );
        assert!(
            ops.contains(&FsOp::FsyncDir(root.clone())),
            "open_or_init must sync root dir: {ops:?}"
        );
    }

    // 2. Multi-level root where an intermediate dir already existed from a killed prior attempt:
    //    `create_private_dir_recursive` must sync the parent of that existing stopping dir,
    //    and ignore `PermissionDenied` when that ancestor's parent cannot be opened.
    {
        let outer = tempfile::tempdir().unwrap();
        let mid = outer.path().join("mid");
        fs::create_dir(&mid).unwrap();
        let leaf = mid.join("leaf");

        start_fs_recording();
        let _truth = TruthStore::open_or_init(&SiltbedPaths::from_root(&leaf)).unwrap();
        let ops = take_fs_recording();
        assert!(
            ops.contains(&FsOp::FsyncDir(outer.path().to_path_buf())),
            "must sync parent of stopping existing dir `mid`: {ops:?}"
        );
        assert!(
            ops.contains(&FsOp::FsyncDir(mid.clone())),
            "must sync `mid` after creating `leaf`: {ops:?}"
        );

        // Execute-only outer dir (PermissionDenied on open) must not block creating `mid/leaf`.
        let restricted = tempfile::tempdir().unwrap();
        let restricted_mid = restricted.path().join("mid");
        fs::create_dir(&restricted_mid).unwrap();
        fs::set_permissions(restricted.path(), fs::Permissions::from_mode(0o111)).unwrap();
        let created =
            TruthStore::open_or_init(&SiltbedPaths::from_root(restricted_mid.join("leaf")));
        fs::set_permissions(restricted.path(), fs::Permissions::from_mode(0o700)).unwrap();
        assert!(
            created.is_ok(),
            "PermissionDenied on ancestor sync must be ignored: {:?}",
            created.err()
        );
    }

    // 3. `backups/` created by a killed prior attempt before syncing `root`:
    //    retrying `create_backup` must still sync `root` (and `backups/`) before reporting success.
    {
        let outer = tempfile::tempdir().unwrap();
        let root = outer.path().join("root");
        let paths = SiltbedPaths::from_root(&root);
        let truth = TruthStore::open_or_init(&paths).unwrap();
        fs::create_dir(paths.backups_dir()).unwrap();

        start_fs_recording();
        let outcome = create_backup(&truth, &paths, 5_000).unwrap();
        let ops = take_fs_recording();
        assert!(matches!(outcome, BackupOutcome::Created(_)));
        assert!(
            ops.contains(&FsOp::FsyncDir(root)),
            "create_backup with pre-existing backups/ must still sync root: {ops:?}"
        );
        assert!(
            ops.contains(&FsOp::FsyncDir(paths.backups_dir())),
            "create_backup must sync backups/: {ops:?}"
        );
    }

    // 4. `restore_backup` retrying into a target root already created by a killed prior attempt
    //    must sync the parent directory of `root` so `root` survives a subsequent power failure.
    {
        let src = Home::new();
        let backup = src.back_up(1_000);
        let outer = tempfile::tempdir().unwrap();
        let root = outer.path().join("fresh-restore-root");
        fs::create_dir(&root).unwrap();
        let paths = SiltbedPaths::from_root(&root);

        start_fs_recording();
        let report = restore_backup(&paths, &backup.path, 5_000).unwrap();
        let ops = take_fs_recording();
        assert_eq!(report.new_epoch, 2);
        assert!(
            ops.contains(&FsOp::FsyncDir(outer.path().to_path_buf())),
            "restore_backup retry on existing root must sync parent dir: {ops:?}"
        );
    }

    // 5. `quarantine` with a pre-existing `quarantine/` created by a killed prior attempt must
    //    still sync `root` before creating the temporary quarantine subdir.
    {
        let fx = store_with_a_purge_in_its_wal();
        let root = fx.paths.root().to_path_buf();
        let qroot = fx.paths.quarantine_dir();

        start_fs_recording();
        let _qdir = TruthStore::quarantine(&fx.paths, 4_000).unwrap();
        let ops = take_fs_recording();
        let temp_create = ops
            .iter()
            .position(|op| matches!(op, FsOp::CreateDir(p) if p.parent() == Some(qroot.as_path())))
            .expect("expected temp quarantine dir creation");
        let root_sync_before_temp = ops[..temp_create]
            .iter()
            .any(|op| *op == FsOp::FsyncDir(root.clone()));
        assert!(
            root_sync_before_temp,
            "quarantine with pre-existing quarantine/ must sync root before creating temp dir: {ops:?}"
        );
    }
}

fn assert_index_recreate_sync_order(existing_stale_files: bool) {
    let home = Home::new();
    let identity = home.truth.identity().unwrap();
    drop(home.index);
    if existing_stale_files {
        fs::write(home.paths.index_db(), b"corrupt-index-bytes").unwrap();
        fs::write(home.paths.index_db_wal(), b"stale-wal").unwrap();
        fs::write(home.paths.index_db_shm(), b"stale-shm").unwrap();
        fs::write(home.paths.index_db_journal(), b"stale-journal").unwrap();
    } else {
        for p in [
            home.paths.index_db(),
            home.paths.index_db_wal(),
            home.paths.index_db_shm(),
            home.paths.index_db_journal(),
        ] {
            let _ = fs::remove_file(p);
        }
    }
    let root = home.paths.root().to_path_buf();

    start_fs_recording();
    let (_recreated, outcome) = IndexStore::open(&home.paths, &identity).unwrap();
    let ops = take_fs_recording();
    if existing_stale_files {
        assert!(matches!(outcome, IndexOpenOutcome::Recreated { .. }));
    } else {
        assert_eq!(
            outcome,
            IndexOpenOutcome::Recreated {
                reason: IndexMismatchReason::Missing
            }
        );
    }

    let create_idx = ops
        .iter()
        .position(|op| *op == FsOp::CreateFile(home.paths.index_db()))
        .unwrap_or_else(|| panic!("expected CreateFile(index.db): {ops:?}"));
    let after_removals = if existing_stale_files {
        let last_remove = ops
            .iter()
            .rposition(|op| {
                matches!(
                    op,
                    FsOp::RemoveFile(p)
                        if *p == home.paths.index_db()
                            || *p == home.paths.index_db_wal()
                            || *p == home.paths.index_db_shm()
                            || *p == home.paths.index_db_journal()
                )
            })
            .unwrap_or_else(|| panic!("expected RemoveFile for old index files: {ops:?}"));
        assert!(
            last_remove < create_idx,
            "removals must precede CreateFile(index.db): {ops:?}"
        );
        last_remove + 1
    } else {
        0
    };
    assert!(
        ops[after_removals..create_idx]
            .iter()
            .any(|op| *op == FsOp::FsyncDir(root.clone())),
        "must FsyncDir(root) after last old index removal (or 0 removals) and before CreateFile(index.db): {ops:?}"
    );
}

#[test]
fn retry_after_kill_syncs_cleanup_and_index_recreate_dirs() {
    // 1. Previous `finish_purge` removed a restore temp file in `root` and was killed before
    //    syncing `root`: retrying `finish_purge` must still sync `root` and `backups/` before
    //    clearing `purge_cleanup_pending`.
    {
        let (mut home, id) = Home::with_secret();
        let backup = home.back_up(1_000);
        let tmp = home
            .paths
            .root()
            .join(".store-restore-0123456789abcdef0123456789abcdef.db.tmp");
        fs::copy(&backup.path, &tmp).unwrap();
        home.purge(id);
        // Simulate prior attempt unlinking the restore temp file and getting killed before fsync.
        fs::remove_file(&tmp).unwrap();

        start_fs_recording();
        let report = home.finish(6_000);
        let ops = take_fs_recording();
        assert!(report.complete, "{report:?}");
        assert_eq!(home.truth.purge_cleanup_pending().unwrap(), None);
        assert!(
            ops.contains(&FsOp::FsyncDir(home.paths.root().to_path_buf())),
            "finish_purge retry must sync root even when restore temp file is already gone: {ops:?}"
        );
        assert!(
            ops.contains(&FsOp::FsyncDir(home.paths.backups_dir())),
            "finish_purge retry must sync backups/: {ops:?}"
        );

        // Also check `remove_all_backups_except` directly when nothing matches in either dir.
        start_fs_recording();
        let keep = report
            .new_backup_path
            .as_ref()
            .unwrap()
            .file_name()
            .unwrap()
            .to_str()
            .unwrap();
        let removed = remove_all_backups_except(&home.paths, keep);
        let ops = take_fs_recording();
        assert_eq!(removed.failed, Vec::<String>::new());
        assert_eq!(removed.deleted, Vec::<String>::new());
        assert!(
            ops.contains(&FsOp::FsyncDir(home.paths.root().to_path_buf())),
            "remove_files must sync existing root even when 0 files removed: {ops:?}"
        );
        assert!(
            ops.contains(&FsOp::FsyncDir(home.paths.backups_dir())),
            "remove_files must sync existing backups/ even when 0 files removed: {ops:?}"
        );
    }

    // 2. Recreating an index (both with existing stale index files and with 0 files to remove)
    //    must order: last RemoveFile(old index file) -> FsyncDir(root) -> CreateFile(index.db).
    assert_index_recreate_sync_order(true);
    assert_index_recreate_sync_order(false);
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct EntryMetaSnap {
    is_dir: bool,
    ino: u64,
    mode: u32,
    bytes: Option<Vec<u8>>,
}

fn snapshot_tree_full(dir: &Path) -> BTreeMap<PathBuf, EntryMetaSnap> {
    fn walk(base: &Path, cur: &Path, out: &mut BTreeMap<PathBuf, EntryMetaSnap>) {
        for entry in fs::read_dir(cur).unwrap() {
            let entry = entry.unwrap();
            let path = entry.path();
            let rel = path.strip_prefix(base).unwrap().to_path_buf();
            let meta = fs::symlink_metadata(&path).unwrap();
            let is_dir = meta.file_type().is_dir();
            let bytes = if meta.file_type().is_file() {
                Some(fs::read(&path).unwrap())
            } else {
                None
            };
            out.insert(
                rel,
                EntryMetaSnap {
                    is_dir,
                    ino: meta.ino(),
                    mode: meta.permissions().mode() & 0o777,
                    bytes,
                },
            );
            if is_dir {
                walk(base, &path, out);
            }
        }
    }
    let mut out = BTreeMap::new();
    walk(dir, dir, &mut out);
    out
}

#[test]
#[allow(clippy::too_many_lines)]
fn quarantine_incomplete_permissions_make_zero_changes_across_all_modes_and_entries() {
    let modes = [0o000u32, 0o100, 0o300, 0o500, 0o600];

    // Case 1: reconcile_quarantine_with_root_store (root has store.db + -wal/-shm/-journal
    //         linked into store-4000 alongside a user file).
    for mode in modes {
        for lock_subdir in [true, false] {
            let fx = store_with_a_purge_in_its_wal();
            fs::write(fx.paths.store_db_journal(), b"perm-journal").unwrap();
            let qdir = fx.paths.quarantine_dir().join("store-4000");
            fs::create_dir(&qdir).unwrap();
            for name in [
                "store.db",
                "store.db-wal",
                "store.db-shm",
                "store.db-journal",
            ] {
                fs::hard_link(fx.paths.root().join(name), qdir.join(name)).unwrap();
            }
            fs::write(qdir.join("user.txt"), b"keep-user-data").unwrap();
            let locked = if lock_subdir {
                qdir.clone()
            } else {
                fx.paths.quarantine_dir()
            };

            let before = snapshot_tree_full(fx.paths.root());
            let orig_mode = fs::symlink_metadata(&locked).unwrap().permissions().mode() & 0o777;
            fs::set_permissions(&locked, fs::Permissions::from_mode(mode)).unwrap();

            assert!(
                matches!(TruthStore::open_or_init(&fx.paths), Err(StoreError::Io(_))),
                "with_root mode={mode:#o} lock_subdir={lock_subdir}: open_or_init"
            );
            assert!(
                matches!(TruthStore::init_new(&fx.paths), Err(StoreError::Io(_))),
                "with_root mode={mode:#o} lock_subdir={lock_subdir}: init_new"
            );
            assert!(
                matches!(
                    TruthStore::quarantine(&fx.paths, 4_001),
                    Err(StoreError::Io(_))
                ),
                "with_root mode={mode:#o} lock_subdir={lock_subdir}: quarantine"
            );
            assert!(
                matches!(
                    restore_backup(&fx.paths, &fx.backup, 4_001),
                    Err(StoreError::Io(_))
                ),
                "with_root mode={mode:#o} lock_subdir={lock_subdir}: restore_backup"
            );

            assert_eq!(
                fs::symlink_metadata(&locked).unwrap().permissions().mode() & 0o777,
                mode
            );
            fs::set_permissions(&locked, fs::Permissions::from_mode(orig_mode)).unwrap();
            assert_eq!(
                snapshot_tree_full(fx.paths.root()),
                before,
                "with_root mode={mode:#o} lock_subdir={lock_subdir}: tree modified on error"
            );

            // Once permissions are restored, retry completes cleanly and keeps user.txt.
            reconcile_quarantine(&fx.paths).unwrap();
            assert_eq!(fs::read(qdir.join("user.txt")).unwrap(), b"keep-user-data");
            assert!(!qdir.join("store.db").exists());
            assert!(!qdir.join("store.db-wal").exists());
            assert!(!qdir.join("store.db-shm").exists());
            assert!(!qdir.join("store.db-journal").exists());
            assert!(fx.paths.store_db().exists());
            assert!(fx.paths.store_db_journal().exists());
        }
    }

    // Case 1b: reconcile_quarantine_with_root_store with a real DELETE-mode store + hot journal
    //          linked into store-4000 (verifies open_or_init succeeds cleanly after permissions
    //          are restored, rolling back the hot journal).
    for mode in modes {
        for lock_subdir in [true, false] {
            let mut seed = Home::new();
            seed.say("perm-hot", "hot journal perm test");
            let bak = seed.back_up(1_000);
            let (hot_db, hot_journal) = make_real_hot_journal_pair(&bak.path);

            let dir = tempfile::tempdir().unwrap();
            let paths = SiltbedPaths::from_root(dir.path());
            fs::write(paths.store_db(), &hot_db).unwrap();
            fs::write(paths.store_db_journal(), &hot_journal).unwrap();
            let qdir = paths.quarantine_dir().join("store-4000");
            fs::create_dir_all(&qdir).unwrap();
            fs::hard_link(paths.store_db(), qdir.join("store.db")).unwrap();
            fs::hard_link(paths.store_db_journal(), qdir.join("store.db-journal")).unwrap();
            fs::write(qdir.join("user.txt"), b"keep-hot-user").unwrap();
            let locked = if lock_subdir {
                qdir.clone()
            } else {
                paths.quarantine_dir()
            };

            let before = snapshot_tree_full(paths.root());
            let orig_mode = fs::symlink_metadata(&locked).unwrap().permissions().mode() & 0o777;
            fs::set_permissions(&locked, fs::Permissions::from_mode(mode)).unwrap();

            assert!(
                matches!(TruthStore::open_or_init(&paths), Err(StoreError::Io(_))),
                "with_root_hot mode={mode:#o} lock_subdir={lock_subdir}: open_or_init"
            );
            assert!(
                matches!(TruthStore::init_new(&paths), Err(StoreError::Io(_))),
                "with_root_hot mode={mode:#o} lock_subdir={lock_subdir}: init_new"
            );
            assert!(
                matches!(
                    TruthStore::quarantine(&paths, 4_001),
                    Err(StoreError::Io(_))
                ),
                "with_root_hot mode={mode:#o} lock_subdir={lock_subdir}: quarantine"
            );
            assert!(
                matches!(
                    restore_backup(&paths, &bak.path, 4_001),
                    Err(StoreError::Io(_))
                ),
                "with_root_hot mode={mode:#o} lock_subdir={lock_subdir}: restore_backup"
            );

            assert_eq!(
                fs::symlink_metadata(&locked).unwrap().permissions().mode() & 0o777,
                mode
            );
            fs::set_permissions(&locked, fs::Permissions::from_mode(orig_mode)).unwrap();
            assert_eq!(
                snapshot_tree_full(paths.root()),
                before,
                "with_root_hot mode={mode:#o} lock_subdir={lock_subdir}: tree modified on error"
            );

            let opened = TruthStore::open_or_init(&paths).unwrap();
            assert!(opened.integrity_check().unwrap());
            assert_eq!(count_events(&opened), 1);
            assert_eq!(fs::read(qdir.join("user.txt")).unwrap(), b"keep-hot-user");
            assert!(!qdir.join("store.db").exists());
            assert!(!qdir.join("store.db-journal").exists());
        }
    }

    // Case 2: reconcile_quarantine_without_root_store (no root store.db; `.undo-...` holds a user
    //         file waiting to be restored to its formal name).
    for mode in modes {
        for lock_subdir in [true, false] {
            let fx = store_with_a_purge_in_its_wal();
            for name in ["store.db", "store.db-wal", "store.db-shm"] {
                fs::remove_file(fx.paths.root().join(name)).unwrap();
            }
            let undo_dir = fx
                .paths
                .quarantine_dir()
                .join(".undo-0123456789abcdef0123456789abcdef-store-4000");
            fs::create_dir(&undo_dir).unwrap();
            fs::write(undo_dir.join("user.txt"), b"keep-undo-user").unwrap();
            let locked = if lock_subdir {
                undo_dir.clone()
            } else {
                fx.paths.quarantine_dir()
            };

            let before = snapshot_tree_full(fx.paths.root());
            let orig_mode = fs::symlink_metadata(&locked).unwrap().permissions().mode() & 0o777;
            fs::set_permissions(&locked, fs::Permissions::from_mode(mode)).unwrap();

            assert!(
                matches!(TruthStore::open_or_init(&fx.paths), Err(StoreError::Io(_))),
                "without_root mode={mode:#o} lock_subdir={lock_subdir}: open_or_init"
            );
            assert!(
                matches!(TruthStore::init_new(&fx.paths), Err(StoreError::Io(_))),
                "without_root mode={mode:#o} lock_subdir={lock_subdir}: init_new"
            );
            assert!(
                matches!(
                    TruthStore::quarantine(&fx.paths, 4_001),
                    Err(StoreError::Io(_))
                ),
                "without_root mode={mode:#o} lock_subdir={lock_subdir}: quarantine"
            );
            assert!(
                matches!(
                    restore_backup(&fx.paths, &fx.backup, 4_001),
                    Err(StoreError::Io(_))
                ),
                "without_root mode={mode:#o} lock_subdir={lock_subdir}: restore_backup"
            );

            assert_eq!(
                fs::symlink_metadata(&locked).unwrap().permissions().mode() & 0o777,
                mode
            );
            fs::set_permissions(&locked, fs::Permissions::from_mode(orig_mode)).unwrap();
            assert_eq!(
                snapshot_tree_full(fx.paths.root()),
                before,
                "without_root mode={mode:#o} lock_subdir={lock_subdir}: tree modified on error"
            );

            // Restore permissions -> retry finishes undo and puts user.txt back in store-4000.
            let _ = TruthStore::init_new(&fx.paths).unwrap();
            assert!(!undo_dir.exists());
            assert_eq!(
                fs::read(
                    fx.paths
                        .quarantine_dir()
                        .join("store-4000")
                        .join("user.txt")
                )
                .unwrap(),
                b"keep-undo-user"
            );
        }
    }

    // Case 2b: reconcile_quarantine_without_root_store with `final_matches` (no root store.db;
    //          only -wal, -shm, -journal remain in root hard-linked to formal `quarantine/store-4000`).
    for mode in modes {
        for lock_subdir in [true, false] {
            let fx = store_with_a_purge_in_its_wal();
            fs::write(fx.paths.store_db_journal(), b"perm-final-journal").unwrap();
            let qdir = fx.paths.quarantine_dir().join("store-4000");
            fs::create_dir(&qdir).unwrap();
            for name in [
                "store.db",
                "store.db-wal",
                "store.db-shm",
                "store.db-journal",
            ] {
                fs::hard_link(fx.paths.root().join(name), qdir.join(name)).unwrap();
            }
            fs::remove_file(fx.paths.store_db()).unwrap();
            let locked = if lock_subdir {
                qdir.clone()
            } else {
                fx.paths.quarantine_dir()
            };

            let before = snapshot_tree_full(fx.paths.root());
            let orig_mode = fs::symlink_metadata(&locked).unwrap().permissions().mode() & 0o777;
            fs::set_permissions(&locked, fs::Permissions::from_mode(mode)).unwrap();

            assert!(
                matches!(TruthStore::open_or_init(&fx.paths), Err(StoreError::Io(_))),
                "without_root_final mode={mode:#o} lock_subdir={lock_subdir}: open_or_init"
            );
            assert!(
                matches!(TruthStore::init_new(&fx.paths), Err(StoreError::Io(_))),
                "without_root_final mode={mode:#o} lock_subdir={lock_subdir}: init_new"
            );
            assert!(
                matches!(
                    TruthStore::quarantine(&fx.paths, 4_001),
                    Err(StoreError::Io(_))
                ),
                "without_root_final mode={mode:#o} lock_subdir={lock_subdir}: quarantine"
            );
            assert!(
                matches!(
                    restore_backup(&fx.paths, &fx.backup, 4_001),
                    Err(StoreError::Io(_))
                ),
                "without_root_final mode={mode:#o} lock_subdir={lock_subdir}: restore_backup"
            );

            assert_eq!(
                fs::symlink_metadata(&locked).unwrap().permissions().mode() & 0o777,
                mode
            );
            fs::set_permissions(&locked, fs::Permissions::from_mode(orig_mode)).unwrap();
            assert_eq!(
                snapshot_tree_full(fx.paths.root()),
                before,
                "without_root_final mode={mode:#o} lock_subdir={lock_subdir}: tree modified on error"
            );

            // Restore permissions -> retry removes all leftover sidecars cleanly and leaves the
            // formal quarantine directory intact.
            let finished = TruthStore::quarantine(&fx.paths, 4_002).unwrap();
            assert_eq!(finished, qdir);
            assert!(!fx.paths.store_db_wal().exists());
            assert!(!fx.paths.store_db_shm().exists());
            assert!(!fx.paths.store_db_journal().exists());
            assert!(qdir.join("store.db").is_file());
            assert!(qdir.join("store.db-wal").is_file());
            assert!(qdir.join("store.db-shm").is_file());
            assert!(qdir.join("store.db-journal").is_file());
        }
    }

    // Case 3: Nothing to undo in quarantine/, but quarantine/ itself has incomplete permissions
    //         while index.db exists: quarantine() and restore_backup() must fail before removing
    //         index.db or creating temp files.
    for mode in modes {
        let fx = store_with_a_purge_in_its_wal();
        fs::write(fx.paths.index_db(), b"index-must-survive").unwrap();
        let qroot = fx.paths.quarantine_dir();
        let before = snapshot_tree_full(fx.paths.root());
        let orig_mode = fs::symlink_metadata(&qroot).unwrap().permissions().mode() & 0o777;
        fs::set_permissions(&qroot, fs::Permissions::from_mode(mode)).unwrap();

        assert!(
            matches!(
                TruthStore::quarantine(&fx.paths, 4_001),
                Err(StoreError::Io(_))
            ),
            "clean_q mode={mode:#o}: quarantine"
        );
        assert!(
            matches!(
                restore_backup(&fx.paths, &fx.backup, 4_001),
                Err(StoreError::Io(_))
            ),
            "clean_q mode={mode:#o}: restore_backup"
        );

        fs::set_permissions(&qroot, fs::Permissions::from_mode(orig_mode)).unwrap();
        assert_eq!(
            snapshot_tree_full(fx.paths.root()),
            before,
            "clean_q mode={mode:#o}: tree modified on error"
        );
        let report = restore_backup(&fx.paths, &fx.backup, 4_002).unwrap();
        assert!(report.quarantined_dir.is_some());
    }

    // Case 4 (macOS): directory keeps Unix mode 0700, but an ACL denies listing (`read_dir`).
    // Verifies the explicit `read_dir` walk catches non-mode read restrictions before any change.
    #[cfg(target_os = "macos")]
    {
        let fx = store_with_a_purge_in_its_wal();
        let qdir = fx.paths.quarantine_dir().join("store-4000");
        fs::create_dir(&qdir).unwrap();
        fs::set_permissions(&qdir, fs::Permissions::from_mode(0o700)).unwrap();
        for name in ["store.db", "store.db-wal", "store.db-shm"] {
            fs::hard_link(fx.paths.root().join(name), qdir.join(name)).unwrap();
        }
        fs::write(qdir.join("user.txt"), b"acl-keep").unwrap();
        let before = snapshot_tree_full(fx.paths.root());

        assert!(
            std::process::Command::new("/bin/chmod")
                .args(["+a", "everyone deny list"])
                .arg(&qdir)
                .status()
                .unwrap()
                .success()
        );
        assert!(matches!(
            TruthStore::open_or_init(&fx.paths),
            Err(StoreError::Io(_))
        ));
        assert!(
            std::process::Command::new("/bin/chmod")
                .arg("-N")
                .arg(&qdir)
                .status()
                .unwrap()
                .success()
        );
        assert_eq!(
            snapshot_tree_full(fx.paths.root()),
            before,
            "ACL deny-list subdir must be untouched on error"
        );
        let opened = TruthStore::open_or_init(&fx.paths).unwrap();
        assert_eq!(count_events(&opened), 0);
        assert_eq!(fs::read(qdir.join("user.txt")).unwrap(), b"acl-keep");
    }
}

#[test]
fn quarantine_name_conflict_has_no_1000_cap() {
    let seed = Home::new();
    let backup = seed.back_up(1_000);

    for max_occupied in [999u64, 1_500] {
        let next_free = max_occupied + 1;
        let expected_name = format!("store-4000-{next_free}");

        // 1. open_or_init undoing `.undo-...-store-4000` with user file.
        {
            let home = Home::new();
            let qroot = home.paths.quarantine_dir();
            fs::create_dir(&qroot).unwrap();
            fs::create_dir(qroot.join("store-4000")).unwrap();
            fs::write(qroot.join("store-4000").join("keep.txt"), b"existing-0").unwrap();
            for i in 1..=max_occupied {
                fs::create_dir(qroot.join(format!("store-4000-{i}"))).unwrap();
            }
            let undo = qroot.join(".undo-0123456789abcdef0123456789abcdef-store-4000");
            fs::create_dir(&undo).unwrap();
            fs::write(undo.join("user.txt"), b"undo-open-content").unwrap();

            let _opened = TruthStore::open_or_init(&home.paths).unwrap();
            assert!(!undo.exists());
            assert_eq!(
                fs::read(qroot.join(&expected_name).join("user.txt")).unwrap(),
                b"undo-open-content"
            );
            assert_eq!(
                fs::read(qroot.join("store-4000").join("keep.txt")).unwrap(),
                b"existing-0"
            );
        }

        // 2. restore_backup reconciling `.undo-...-store-4000` AND quarantining live store at 4000.
        {
            let home = Home::new();
            let qroot = home.paths.quarantine_dir();
            fs::create_dir(&qroot).unwrap();
            fs::create_dir(qroot.join("store-4000")).unwrap();
            for i in 1..=max_occupied {
                fs::create_dir(qroot.join(format!("store-4000-{i}"))).unwrap();
            }
            let undo = qroot.join(".undo-fedcba9876543210fedcba9876543210-store-4000");
            fs::create_dir(&undo).unwrap();
            fs::write(undo.join("user.txt"), b"undo-restore-content").unwrap();

            let paths = home.paths.clone();
            drop((home.truth, home.index));
            let report = restore_backup(&paths, &backup.path, 4_000).unwrap();
            assert!(!undo.exists());
            assert_eq!(
                fs::read(qroot.join(&expected_name).join("user.txt")).unwrap(),
                b"undo-restore-content"
            );
            assert_eq!(
                report.quarantined_dir,
                Some(qroot.join(format!("store-4000-{}", next_free + 1)))
            );
        }

        // 3. quarantine() itself when store-4000..store-4000-{max_occupied} are all taken.
        {
            let home = Home::new();
            let qroot = home.paths.quarantine_dir();
            fs::create_dir(&qroot).unwrap();
            fs::create_dir(qroot.join("store-4000")).unwrap();
            for i in 1..=max_occupied {
                fs::create_dir(qroot.join(format!("store-4000-{i}"))).unwrap();
            }
            let paths = home.paths.clone();
            drop((home.truth, home.index));
            let qdir = TruthStore::quarantine(&paths, 4_000).unwrap();
            assert_eq!(qdir, qroot.join(&expected_name));
            assert!(qdir.join("store.db").is_file());
        }
    }
}

#[test]
fn finish_purge_rebuilds_index_on_meta_mismatch_sql_and_on_disk() {
    let assert_matches_fresh_rebuild = |home: &Home| {
        let mut fresh = IndexStore::open_in_memory(&home.truth.identity().unwrap()).unwrap();
        let rep = fresh.rebuild(&home.truth).unwrap();
        assert_eq!(home.index.applied_seq().unwrap(), rep.applied_seq);
        assert_eq!(
            normalized_index_rows(&home.index),
            normalized_index_rows(&fresh)
        );
    };

    // 1. Tamper each of the 4 metadata keys via SQL on an already-open IndexStore.
    for key in [
        "tokenizer_version",
        "render_version",
        "store_id",
        "store_epoch",
    ] {
        let (mut home, id) = Home::with_secret();
        home.say("kept", "surviving words for rebuild comparison");
        home.catch_up();
        home.index
            .connection()
            .execute(
                "UPDATE index_meta
                 SET value = CASE WHEN key = 'store_id' THEN 'wrong-store-id' ELSE value + 1 END
                 WHERE key = ?1",
                [key],
            )
            .unwrap();
        home.purge(id);
        let report = home.finish(5_000);
        assert!(report.complete, "key={key}: {report:?}");
        assert_eq!(
            home.reopen_index(),
            IndexOpenOutcome::Ready,
            "key={key}: reopen after finish_purge must be Ready"
        );
        assert_matches_fresh_rebuild(&home);
        assert_eq!(files_with(home.paths.root(), SECRET), Vec::<PathBuf>::new());
    }

    // 2. Flip the `tokenizer_version` byte directly on disk while the connection stays open.
    {
        let (mut home, id) = Home::with_secret();
        home.say("kept", "surviving words for cold disk tamper");
        home.catch_up();
        let cur = u8::try_from(crate::INDEX_TOKENIZER_VERSION).unwrap();
        damage_index_meta(&home.paths, b"tokenizer_version", &[cur], &[cur + 1]);

        home.purge(id);
        let report = home.finish(5_000);
        assert!(report.complete, "on-disk tamper: {report:?}");
        assert_eq!(
            home.reopen_index(),
            IndexOpenOutcome::Ready,
            "on-disk tamper: reopen after finish_purge must be Ready"
        );
        assert_matches_fresh_rebuild(&home);
        assert_eq!(files_with(home.paths.root(), SECRET), Vec::<PathBuf>::new());
    }
}

/// Produce a real SQLite `(store.db, store.db-journal)` hot-journal pair from a `DELETE`-mode
/// backup without any unsafe VFS: open in `DELETE` mode with a tiny page cache so an uncommitted
/// write transaction spills modified pages to `store.db` while syncing originals into
/// `store.db-journal`, copy both files mid-transaction, then verify SQLite actually rolls back the
/// spilled transaction when the pair is opened together.
#[allow(clippy::too_many_lines)]
pub(super) fn make_real_hot_journal_pair(backup: &Path) -> (Vec<u8>, Vec<u8>) {
    const JOURNAL_MAGIC: [u8; 8] = [0xd9, 0xd5, 0x05, 0xf9, 0x20, 0xa1, 0x63, 0xd7];

    let scratch = tempfile::tempdir().unwrap();
    let db_path = scratch.path().join("store.db");
    let journal_path = scratch.path().join("store.db-journal");
    fs::copy(backup, &db_path).unwrap();

    let conn = Connection::open(&db_path).unwrap();
    let orig_size = fs::metadata(&db_path).unwrap().len();
    let orig_device_id: String = conn
        .query_row("SELECT value FROM meta WHERE key = 'device_id'", [], |r| {
            r.get(0)
        })
        .unwrap();
    conn.execute_batch(
        "PRAGMA journal_mode = DELETE;
         PRAGMA cache_size = -16;
         PRAGMA synchronous = FULL;
         BEGIN IMMEDIATE;",
    )
    .unwrap();
    conn.execute(
        "UPDATE meta SET value = 'HOT_SPILL_UNCOMMITTED_DEVICE' WHERE key = 'device_id'",
        [],
    )
    .unwrap();
    for i in 0..80i64 {
        let name = format!("HOT_SPILL_UNCOMMITTED_{i}_{}", "X".repeat(3_800));
        conn.execute(
            "INSERT INTO projects(id, name, kind, no_egress, allow_l1_sync, created_at)
             VALUES (?1, ?2, 'dir', 0, 0, 9000)",
            rusqlite::params![format!("hot-spill-{i}"), name],
        )
        .unwrap();
    }

    let db_bytes = fs::read(&db_path).unwrap();
    let journal_bytes = fs::read(&journal_path).unwrap();
    conn.execute_batch("ROLLBACK;").unwrap();
    drop(conn);

    assert!(
        journal_bytes.len() > 512 && journal_bytes.starts_with(&JOURNAL_MAGIC),
        "expected valid SQLite hot journal header, len={}",
        journal_bytes.len()
    );
    assert!(
        db_bytes.len() as u64 > orig_size,
        "expected store.db to grow from spilled pages"
    );
    assert!(
        db_bytes
            .windows(b"HOT_SPILL_UNCOMMITTED_".len())
            .any(|w| w == b"HOT_SPILL_UNCOMMITTED_"),
        "expected spilled uncommitted bytes inside store.db"
    );

    // Prove the pair is genuinely hot: without `-journal` the spilled pages are visible or corrupt,
    // while opening the pair together rolls back cleanly to the original state.
    {
        let alone = tempfile::tempdir().unwrap();
        let alone_db = alone.path().join("store.db");
        fs::write(&alone_db, &db_bytes).unwrap();
        let alone_conn = Connection::open(&alone_db).unwrap();
        let alone_corrupt_or_dirty = match alone_conn.query_row(
            "PRAGMA integrity_check(1)",
            [],
            |r| r.get::<_, String>(0),
        ) {
            Ok(status) if status.eq_ignore_ascii_case("ok") => {
                let spilled_projects: i64 = alone_conn
                    .query_row(
                        "SELECT count(*) FROM projects WHERE id LIKE 'hot-spill-%'",
                        [],
                        |r| r.get(0),
                    )
                    .unwrap_or(1);
                let dev: String = alone_conn
                    .query_row("SELECT value FROM meta WHERE key = 'device_id'", [], |r| {
                        r.get(0)
                    })
                    .unwrap_or_default();
                spilled_projects > 0 || dev != orig_device_id
            }
            _ => true,
        };
        assert!(
            alone_corrupt_or_dirty,
            "store.db without hot journal must reflect spilled dirty pages"
        );
    }
    {
        let probe = tempfile::tempdir().unwrap();
        let probe_paths = SiltbedPaths::from_root(probe.path());
        fs::write(probe_paths.store_db(), &db_bytes).unwrap();
        fs::write(probe_paths.store_db_journal(), &journal_bytes).unwrap();
        let opened = TruthStore::open_or_init(&probe_paths).unwrap();
        assert!(opened.integrity_check().unwrap());
        assert_eq!(
            opened.device_id().unwrap(),
            orig_device_id,
            "opening with hot journal must roll back meta.device_id"
        );
        let spilled: i64 = opened
            .connection()
            .query_row(
                "SELECT count(*) FROM projects WHERE id LIKE 'hot-spill-%'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(spilled, 0, "opening with hot journal must roll back spill");
        assert!(
            !probe_paths.store_db_journal().exists(),
            "SQLite must remove hot journal after rollback"
        );
    }

    (db_bytes, journal_bytes)
}

#[test]
fn hot_journal_restore_small_and_large_in_both_orders() {
    let mut small = Home::new();
    small.say("small-only", "small backup sentence");
    let small_id = small.truth.store_id().unwrap();
    let small_bak = small.back_up(1_000);

    let mut large = Home::new();
    large.say(
        "large-only",
        &format!("large backup {}", "cedar ".repeat(4_000)),
    );
    let large_id = large.truth.store_id().unwrap();
    let large_bak = large.back_up(2_000);
    assert!(large_bak.size_bytes > small_bak.size_bytes);

    let cases = [
        (
            "small_then_large",
            (&small_bak, small_id.as_str(), "small-only"),
            (&large_bak, large_id.as_str(), "large-only"),
        ),
        (
            "large_then_small",
            (&large_bak, large_id.as_str(), "large-only"),
            (&small_bak, small_id.as_str(), "small-only"),
        ),
    ];

    for (label, (first_bak, first_id, first_key), (second_bak, second_id, second_key)) in cases {
        let target_dir = tempfile::tempdir().unwrap();
        let target = SiltbedPaths::from_root(target_dir.path());
        restore_backup(&target, &first_bak.path, 3_000).unwrap();

        let (hot_db, hot_journal) = make_real_hot_journal_pair(&target.store_db());
        fs::write(target.store_db(), &hot_db).unwrap();
        fs::write(target.store_db_journal(), &hot_journal).unwrap();

        let report = restore_backup(&target, &second_bak.path, 4_000).unwrap();
        assert!(
            !target.store_db_journal().exists(),
            "{label}: old hot journal remained in root next to newly restored store"
        );
        let qdir = report
            .quarantined_dir
            .expect("expected quarantined dir for replaced hot-journal store");
        assert!(
            qdir.join("store.db").is_file() && qdir.join("store.db-journal").is_file(),
            "{label}: quarantine dir must contain both store.db and store.db-journal"
        );

        let opened = TruthStore::open_or_init(&target)
            .unwrap_or_else(|e| panic!("{label}: opening restored store failed: {e:?}"));
        assert!(
            opened.integrity_check().unwrap(),
            "{label}: restored store failed integrity_check"
        );
        assert_eq!(opened.store_id().unwrap(), second_id, "{label}");
        assert_eq!(count_events(&opened), 1, "{label}");
        let got_key: String = opened
            .connection()
            .query_row("SELECT dedupe_key FROM events", [], |r| r.get(0))
            .unwrap();
        assert_eq!(got_key, second_key, "{label}");

        // Moving the quarantined (store.db, store.db-journal) pair out and opening it recovers
        // the exact first store with the uncommitted spilled rows rolled back.
        let recovered_dir = tempfile::tempdir().unwrap();
        let recovered_paths = SiltbedPaths::from_root(recovered_dir.path());
        fs::copy(qdir.join("store.db"), recovered_paths.store_db()).unwrap();
        fs::copy(
            qdir.join("store.db-journal"),
            recovered_paths.store_db_journal(),
        )
        .unwrap();
        let recovered = TruthStore::open_or_init(&recovered_paths).unwrap();
        assert!(recovered.integrity_check().unwrap(), "{label}");
        assert_eq!(recovered.store_id().unwrap(), first_id, "{label}");
        let rec_key: String = recovered
            .connection()
            .query_row("SELECT dedupe_key FROM events", [], |r| r.get(0))
            .unwrap();
        assert_eq!(rec_key, first_key, "{label}");
        assert_eq!(
            number(
                recovered.connection(),
                "SELECT count(*) FROM projects WHERE id LIKE 'hot-spill-%'"
            ),
            0,
            "{label}"
        );
    }
}

#[test]
fn standalone_hot_journal_is_not_usage_trace_but_blocks_init_new() {
    let mut seed = Home::new();
    seed.say("seed", "seed payload");
    let bak = seed.back_up(1_000);
    let (_, hot_journal) = make_real_hot_journal_pair(&bak.path);

    // 1. 0-byte store.db + real hot journal -> open_or_init initializes a healthy new store.
    for with_empty_store in [true, false] {
        let dir = tempfile::tempdir().unwrap();
        let paths = SiltbedPaths::from_root(dir.path());
        if with_empty_store {
            fs::write(paths.store_db(), b"").unwrap();
        }
        fs::write(paths.store_db_journal(), &hot_journal).unwrap();

        let store = TruthStore::open_or_init(&paths).unwrap_or_else(|e| {
            panic!("with_empty_store={with_empty_store}: open_or_init failed: {e:?}")
        });
        assert!(store.integrity_check().unwrap());
        assert_eq!(store.schema_version().unwrap(), crate::STORE_SCHEMA_VERSION);
        assert_eq!(count_events(&store), 0);
        assert!(!paths.store_db_journal().exists());
    }

    // 2. Standalone store.db-journal still blocks explicit init_new with zero writes.
    {
        let dir = tempfile::tempdir().unwrap();
        let paths = SiltbedPaths::from_root(dir.path());
        fs::write(paths.store_db_journal(), &hot_journal).unwrap();
        let before = snapshot_dir_bytes(dir.path());
        assert!(matches!(
            TruthStore::init_new(&paths),
            Err(StoreError::StoreAlreadyExists)
        ));
        assert_eq!(snapshot_dir_bytes(dir.path()), before);
    }

    // 3. Symlink store.db-journal is rejected everywhere without touching target.
    {
        let outer = tempfile::tempdir().unwrap();
        let target = outer.path().join("outside.journal");
        fs::write(&target, b"keep").unwrap();
        let root = outer.path().join("root");
        fs::create_dir(&root).unwrap();
        let paths = SiltbedPaths::from_root(&root);
        std::os::unix::fs::symlink(&target, paths.store_db_journal()).unwrap();

        assert!(matches!(
            TruthStore::open_or_init(&paths),
            Err(StoreError::UnsafePath { .. })
        ));
        assert!(matches!(
            TruthStore::init_new(&paths),
            Err(StoreError::UnsafePath { .. })
        ));
        assert!(matches!(
            TruthStore::quarantine(&paths, 1_000),
            Err(StoreError::UnsafePath { .. })
        ));
        assert_eq!(fs::read(&target).unwrap(), b"keep");
    }
}

#[test]
#[allow(clippy::too_many_lines)]
fn index_journal_and_temp_sidecars_are_cleaned_and_store_journal_is_protected() {
    // 1. IndexStore::open deletes index.db-journal on recreate, and refuses hard links to
    //    store.db-journal without deleting store.db-journal.
    {
        let home = Home::new();
        let id = home.truth.identity().unwrap();
        drop(home.index);
        let _ = fs::remove_file(home.paths.index_db());
        fs::write(home.paths.index_db_journal(), b"stale-index-journal").unwrap();

        start_fs_recording();
        let res = IndexStore::open(&home.paths, &id);
        let ops = take_fs_recording();
        let (idx, outcome) = res.unwrap();
        assert!(matches!(
            outcome,
            IndexOpenOutcome::Recreated {
                reason: IndexMismatchReason::Missing
            }
        ));
        let rm_pos = ops
            .iter()
            .position(|op| *op == FsOp::RemoveFile(home.paths.index_db_journal()))
            .unwrap_or_else(|| panic!("recreate must explicitly remove index.db-journal: {ops:?}"));
        let create_pos = ops
            .iter()
            .position(|op| *op == FsOp::CreateFile(home.paths.index_db()))
            .unwrap_or_else(|| panic!("recreate must create fresh index.db: {ops:?}"));
        assert!(
            rm_pos < create_pos,
            "index.db-journal must be removed before creating fresh index.db: {ops:?}"
        );
        assert!(
            !home.paths.index_db_journal().exists(),
            "recreate must delete index.db-journal"
        );
        drop(idx);

        // Hard-link index.db-journal to store.db-journal -> must reject and preserve both.
        fs::write(home.paths.store_db_journal(), b"precious-store-journal").unwrap();
        fs::hard_link(home.paths.store_db_journal(), home.paths.index_db_journal()).unwrap();
        assert!(matches!(
            IndexStore::open(&home.paths, &id),
            Err(StoreError::InvalidIndexPath {
                context: "index_same_as_store"
            })
        ));
        assert_eq!(
            fs::read(home.paths.store_db_journal()).unwrap(),
            b"precious-store-journal"
        );
        fs::remove_file(home.paths.index_db_journal()).unwrap();

        // restore_backup also removes index.db-journal.
        let BackupOutcome::Created(bak) = create_backup(&home.truth, &home.paths, 1_000).unwrap()
        else {
            panic!("expected backup");
        };
        let paths = home.paths.clone();
        drop(home.truth);
        fs::write(paths.index_db_journal(), b"old-index-journal").unwrap();
        let report = restore_backup(&paths, &bak.path, 2_000).unwrap();
        assert!(
            !paths.index_db_journal().exists(),
            "restore_backup must delete index.db-journal"
        );
        assert!(
            report
                .index_files_removed
                .contains(&"index.db-journal".to_string()),
            "{:?}",
            report.index_files_removed
        );
    }

    // 2. Temp file sidecars (-journal, -wal, -shm) for both restore temps and backup temps are
    //    cleaned by startup_maintenance and finish_purge, while unrelated temp sidecars survive.
    {
        let (mut home, event) = Home::with_secret();
        let _old = home.back_up(1_000);
        let restore_base = ".store-restore-0123456789abcdef0123456789abcdef.db.tmp";
        let backup_base = ".store-0000000001000-0123456789abcdef0123456789abcdef.db.tmp";
        let unrelated_root = home.paths.root().join("custom.db.tmp-journal");
        let unrelated_bak = home.paths.backups_dir().join("custom.db.tmp-journal");
        fs::write(&unrelated_root, b"keep-root").unwrap();
        fs::write(&unrelated_bak, b"keep-bak").unwrap();

        for suffix in ["-journal", "-wal", "-shm"] {
            fs::write(
                home.paths.root().join(format!("{restore_base}{suffix}")),
                SECRET,
            )
            .unwrap();
            fs::write(
                home.paths
                    .backups_dir()
                    .join(format!("{backup_base}{suffix}")),
                SECRET,
            )
            .unwrap();
        }

        let maint = home.truth.startup_maintenance(&home.paths, 2_000).unwrap();
        assert_eq!(maint.temp_files_removed.len(), 6, "{maint:?}");
        for suffix in ["-journal", "-wal", "-shm"] {
            assert!(
                !home
                    .paths
                    .root()
                    .join(format!("{restore_base}{suffix}"))
                    .exists()
            );
            assert!(
                !home
                    .paths
                    .backups_dir()
                    .join(format!("{backup_base}{suffix}"))
                    .exists()
            );
        }
        assert!(unrelated_root.exists());
        assert!(unrelated_bak.exists());

        // Same sidecars left during finish_purge are removed as well.
        for suffix in ["-journal", "-wal", "-shm"] {
            fs::write(
                home.paths.root().join(format!("{restore_base}{suffix}")),
                SECRET,
            )
            .unwrap();
            fs::write(
                home.paths
                    .backups_dir()
                    .join(format!("{backup_base}{suffix}")),
                SECRET,
            )
            .unwrap();
        }
        home.purge(event);
        let report = home.finish(5_000);
        assert!(report.complete, "{report:?}");
        assert_eq!(files_with(home.paths.root(), SECRET), Vec::<PathBuf>::new());
        assert!(unrelated_root.exists());
        assert!(unrelated_bak.exists());
    }
}

fn snapshot_dir_bytes_except_shm(dir: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
    let mut snap = snapshot_dir_bytes(dir);
    snap.retain(|rel, _| {
        !rel.file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| n.ends_with("-shm"))
    });
    snap
}

#[test]
#[allow(clippy::too_many_lines)]
fn mixed_wal_and_main_pages_after_passive_checkpoint_are_rejected_everywhere() {
    for revert_pending_flag in [false, true] {
        let (mut home, event) = Home::with_secret();
        let old_backup = home.back_up(1_000);
        assert!(home.truth.checkpoint_wal_truncate().unwrap());
        home.truth
            .connection()
            .busy_timeout(std::time::Duration::ZERO)
            .unwrap();

        let reader =
            Connection::open_with_flags(home.paths.store_db(), OpenFlags::SQLITE_OPEN_READ_ONLY)
                .unwrap();
        reader.execute_batch("BEGIN").unwrap();
        assert_eq!(number(&reader, "SELECT count(*) FROM events"), 1);

        // Commit before purge inside the same WAL; when `revert_pending_flag` is true, also touch
        // `meta` in this earlier WAL commit so the `meta` page reverts when the purge commit is
        // damaged, making `meta.purge_cleanup_pending` disappear too.
        home.say("second", "keep this other event");
        if revert_pending_flag {
            home.truth
                .connection()
                .execute(
                    "INSERT OR REPLACE INTO meta(key, value) VALUES ('verified_seq', 1)",
                    [],
                )
                .unwrap();
        }
        let wal_len_before_purge = fs::metadata(home.paths.store_db_wal()).unwrap().len();
        home.purge(event);
        drop(reader);

        // PASSIVE checkpoint writes all pages back to `store.db` without truncating the WAL.
        let (busy, log_frames, ckpt_frames): (i64, i64, i64) = home
            .truth
            .connection()
            .query_row("PRAGMA wal_checkpoint(PASSIVE)", [], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?))
            })
            .unwrap();
        assert_eq!(busy, 0);
        assert_eq!(log_frames, ckpt_frames);

        let db_bytes = fs::read(home.paths.store_db()).unwrap();
        let mut wal_bytes = fs::read(home.paths.store_db_wal()).unwrap();
        // Flip one bit in the checksum of the first frame belonging to the purge commit.
        let flip_at = usize::try_from(wal_len_before_purge).unwrap() + 16;
        wal_bytes[flip_at] ^= 0x01;

        let target_dir = tempfile::tempdir().unwrap();
        let p = SiltbedPaths::from_root(target_dir.path());
        fs::write(p.store_db(), &db_bytes).unwrap();
        fs::write(p.store_db_wal(), &wal_bytes).unwrap();
        fs::create_dir(p.backups_dir()).unwrap();
        let copied_backup = p.backups_dir().join(&old_backup.file_name);
        fs::copy(&old_backup.path, &copied_backup).unwrap();

        // The daemon does not even open it, and nothing changes.
        let snap_unopened = snapshot_dir_bytes_except_shm(p.root());
        let Err(open_err) = TruthStore::open_or_init(&p) else {
            panic!("a store that lost a purge must not open");
        };
        assert!(matches!(open_err, StoreError::StoreCorrupt { .. }));
        assert_eq!(snapshot_dir_bytes_except_shm(p.root()), snap_unopened);

        // Open the mixed store and confirm the exact precondition: tombstones are present,
        // erased text came back, integrity_check passes, and pending flag matches the variant.
        let mut truth = TruthStore::open(&p.store_db()).unwrap();
        assert!(
            truth.integrity_check().unwrap(),
            "revert_pending={revert_pending_flag}: precondition expects integrity_check ok"
        );
        assert!(
            number(truth.connection(), "SELECT count(*) FROM tombstones") >= 1,
            "revert_pending={revert_pending_flag}: precondition expects tombstones present"
        );
        assert_eq!(
            number(
                truth.connection(),
                &format!("SELECT count(*) FROM events NOT INDEXED WHERE text LIKE '%{SECRET}%'"),
            ),
            1,
            "revert_pending={revert_pending_flag}: precondition expects erased event back"
        );
        if revert_pending_flag {
            assert_eq!(
                truth.purge_cleanup_pending().unwrap(),
                None,
                "precondition expects purge_cleanup_pending reverted away"
            );
        } else {
            assert_eq!(
                truth.purge_cleanup_pending().unwrap(),
                Some(3_000),
                "precondition expects purge_cleanup_pending still set"
            );
        }

        let (mut index, _) = IndexStore::open(&p, &truth.identity().unwrap()).unwrap();
        let snap_before = snapshot_dir_bytes_except_shm(p.root());

        // 1. startup_maintenance -> StoreCorrupt, zero file changes.
        let maint_err = truth.startup_maintenance(&p, 4_100).unwrap_err();
        assert!(
            matches!(maint_err, StoreError::StoreCorrupt { .. }),
            "revert_pending={revert_pending_flag}: startup_maintenance={maint_err:?}"
        );
        assert_eq!(
            snapshot_dir_bytes_except_shm(p.root()),
            snap_before,
            "revert_pending={revert_pending_flag}: startup_maintenance modified root"
        );

        // 2. finish_purge -> StoreCorrupt, zero file changes, old backup kept.
        let finish_err = finish_purge(&mut truth, &mut index, &mut None, &p, 4_100).unwrap_err();
        assert!(
            matches!(finish_err, StoreError::StoreCorrupt { .. }),
            "revert_pending={revert_pending_flag}: finish_purge={finish_err:?}"
        );
        assert_eq!(
            snapshot_dir_bytes_except_shm(p.root()),
            snap_before,
            "revert_pending={revert_pending_flag}: finish_purge modified root"
        );

        // 3. create_backup -> SourceCorrupt, zero file changes, old backup kept.
        let backup_out = create_backup(&truth, &p, 4_100).unwrap();
        assert_eq!(
            backup_out,
            BackupOutcome::SourceCorrupt,
            "revert_pending={revert_pending_flag}: create_backup must report SourceCorrupt"
        );
        assert_eq!(
            snapshot_dir_bytes_except_shm(p.root()),
            snap_before,
            "revert_pending={revert_pending_flag}: create_backup modified root"
        );
        assert!(copied_backup.is_file());
    }
}

#[test]
#[allow(clippy::too_many_lines)]
fn check_purged_content_detects_count_mismatches_and_each_entity_kind() {
    use crate::purge::{CHECK_PURGED_EVENT_KEYS_SQL, check_purged_content};
    use crate::truth::load_tombstone_hmac_key;
    use siltbed_core::hash::{
        tombstone_event_hmac, tombstone_memory_id_hmac, tombstone_session_hmac,
    };

    // 1. Covering-index query plan check: event-key traversal must use ix_events_key_id with no
    //    temporary B-tree.
    {
        let home = Home::new();
        let plan: Vec<String> = home
            .truth
            .connection()
            .prepare(&format!("EXPLAIN QUERY PLAN {CHECK_PURGED_EVENT_KEYS_SQL}"))
            .unwrap()
            .query_map([], |r| r.get::<_, String>(3))
            .unwrap()
            .map(Result::unwrap)
            .collect();
        let joined = plan.join(" | ");
        assert!(
            joined.contains("COVERING INDEX ix_events_key"),
            "expected covering index on (provider, dedupe_key), got: {joined}"
        );
        assert!(
            !joined.contains("TEMP B-TREE"),
            "unexpected temp B-tree in event key scan: {joined}"
        );
    }

    // 2. Count mismatch: tombstone page reverted (fewer tombstones than meta.tombstone_count).
    {
        let (mut home, event) = Home::with_secret();
        home.purge(event);
        assert!(check_purged_content(home.truth.connection()).is_ok());

        home.truth
            .connection()
            .execute("DELETE FROM tombstones", [])
            .unwrap();
        assert!(matches!(
            check_purged_content(home.truth.connection()),
            Err(StoreError::StoreCorrupt {
                reason: "tombstone_count"
            })
        ));
        assert!(matches!(
            home.truth.startup_maintenance(&home.paths, 4_000),
            Err(StoreError::StoreCorrupt {
                reason: "tombstone_count"
            })
        ));
        assert!(matches!(
            finish_purge(
                &mut home.truth,
                &mut home.index,
                &mut None,
                &home.paths,
                4_000
            ),
            Err(StoreError::StoreCorrupt {
                reason: "tombstone_count"
            })
        ));
        assert_eq!(
            create_backup(&home.truth, &home.paths, 4_000).unwrap(),
            BackupOutcome::SourceCorrupt
        );
    }

    // 3. Count mismatch: content deleted, but meta reverted (meta.tombstone_count < actual rows).
    {
        let (mut home, event) = Home::with_secret();
        home.purge(event);
        home.truth
            .connection()
            .execute(
                "UPDATE meta SET value = 0 WHERE key = 'tombstone_count'",
                [],
            )
            .unwrap();
        assert!(matches!(
            check_purged_content(home.truth.connection()),
            Err(StoreError::StoreCorrupt {
                reason: "tombstone_count"
            })
        ));
        assert!(matches!(
            home.truth.startup_maintenance(&home.paths, 4_000),
            Err(StoreError::StoreCorrupt {
                reason: "tombstone_count"
            })
        ));
        assert!(matches!(
            finish_purge(
                &mut home.truth,
                &mut home.index,
                &mut None,
                &home.paths,
                4_000
            ),
            Err(StoreError::StoreCorrupt {
                reason: "tombstone_count"
            })
        ));
        assert_eq!(
            create_backup(&home.truth, &home.paths, 4_000).unwrap(),
            BackupOutcome::SourceCorrupt
        );
    }

    // 3b. Missing or negative meta.tombstone_count is also rejected on open_or_init and
    //     check_purged_content.
    for sql in [
        "DELETE FROM meta WHERE key = 'tombstone_count'",
        "UPDATE meta SET value = -1 WHERE key = 'tombstone_count'",
    ] {
        let home = Home::new();
        home.truth.connection().execute(sql, []).unwrap();
        assert!(
            matches!(
                check_purged_content(home.truth.connection()),
                Err(StoreError::StoreCorrupt {
                    reason: "tombstone_count"
                })
            ),
            "{sql}"
        );
        let paths = home.paths.clone();
        drop((home.truth, home.index));
        assert!(
            matches!(
                TruthStore::open_or_init(&paths),
                Err(StoreError::StoreCorrupt { .. })
            ),
            "{sql}: open_or_init must reject invalid tombstone_count"
        );
    }

    // 4. Individual entity checks (session, event, memory) when meta.tombstone_count matches.
    let insert_matching_tombstone =
        |conn: &Connection, target: &str, provider: &str, mac: [u8; 32]| {
            conn.execute(
                "INSERT INTO tombstones(target, provider, key_hmac, key_kind, created_at)
                 VALUES (?1, ?2, ?3, 'native', 3000)",
                rusqlite::params![target, provider, mac.as_slice()],
            )
            .unwrap();
            conn.execute(
                "UPDATE meta SET value = (SELECT count(*) FROM tombstones)
                 WHERE key = 'tombstone_count'",
                [],
            )
            .unwrap();
        };

    // 4a. Session matches tombstone.
    {
        let mut home = Home::new();
        home.say("sess-clash", "some text");
        let key = load_tombstone_hmac_key(home.truth.connection()).unwrap();
        let mac = tombstone_session_hmac(&key, "claude_code", "sess-clash");
        insert_matching_tombstone(home.truth.connection(), "session", "claude_code", mac);
        assert!(matches!(
            check_purged_content(home.truth.connection()),
            Err(StoreError::StoreCorrupt {
                reason: "purged_content"
            })
        ));
    }

    // 4b. Event key matches tombstone.
    {
        let mut home = Home::new();
        home.say("ev-clash", "some event text");
        let key = load_tombstone_hmac_key(home.truth.connection()).unwrap();
        let mac = tombstone_event_hmac(&key, "claude_code", "ev-clash");
        insert_matching_tombstone(home.truth.connection(), "event", "claude_code", mac);
        assert!(matches!(
            check_purged_content(home.truth.connection()),
            Err(StoreError::StoreCorrupt {
                reason: "purged_content"
            })
        ));
    }

    // 4c. Memory ID matches tombstone.
    {
        let mut home = Home::new();
        let req = base_project_req(home.project.as_str(), "Title", "Memory body text");
        let (mid, _, _) = unwrap_written(home.truth.remember(&req, 2_000).unwrap());
        let key = load_tombstone_hmac_key(home.truth.connection()).unwrap();
        let mac = tombstone_memory_id_hmac(&key, mid.as_str());
        insert_matching_tombstone(home.truth.connection(), "memory", "", mac);
        assert!(matches!(
            check_purged_content(home.truth.connection()),
            Err(StoreError::StoreCorrupt {
                reason: "purged_content"
            })
        ));
    }
}

#[test]
#[allow(clippy::too_many_lines)]
fn check_purged_content_has_no_false_positives_including_concurrent_purge() {
    use crate::purge::check_purged_content;

    // 1. Retained memory sharing the exact same `dedupe_hash` as a purged memory must pass.
    {
        let mut home = Home::new();
        let req = base_project_req(home.project.as_str(), "Same Title", "Same Body Text");
        let (m1_id, first_version, _) = unwrap_written(home.truth.remember(&req, 2_000).unwrap());
        // Archive m1 so creating an identical request produces m2 with the exact same dedupe_hash.
        home.truth
            .archive(
                &crate::ArchiveRequest {
                    actor: siltbed_core::trust::WriteActor::Human,
                    memory_id: m1_id.clone(),
                    expected_version: None,
                    reason: "archive".into(),
                },
                2_100,
            )
            .unwrap();
        let (m2_id, second_version, _) = unwrap_written(home.truth.remember(&req, 2_200).unwrap());
        assert_ne!(m1_id, m2_id);
        let h1: Vec<u8> = home
            .truth
            .connection()
            .query_row(
                "SELECT dedupe_hash FROM memory_versions WHERE id = ?1",
                [first_version.as_str()],
                |r| r.get(0),
            )
            .unwrap();
        let h2: Vec<u8> = home
            .truth
            .connection()
            .query_row(
                "SELECT dedupe_hash FROM memory_versions WHERE id = ?1",
                [second_version.as_str()],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(h1, h2, "expected identical dedupe_hash across m1 and m2");

        // Purge m1 (writes memory_id + dedupe_hash tombstones); m2 stays with same dedupe_hash.
        assert!(matches!(
            home.truth
                .purge(&PurgeTarget::Memory(m1_id), 2_300)
                .unwrap(),
            PurgeOutcome::Purged(_)
        ));
        check_purged_content(home.truth.connection()).unwrap();
    }

    // 2. Purging the same target twice and overlapping event+session purge (INSERT OR IGNORE)
    //    plus backup + restore round-trip must all pass.
    {
        let mut home = Home::new();
        let ev = home.say("dup-sess", "event to purge first");
        let sid = siltbed_core::ingest::derive_session_id("claude_code", "dup-sess");
        assert!(matches!(
            home.truth
                .purge(&PurgeTarget::Event(ev.clone()), 3_000)
                .unwrap(),
            PurgeOutcome::Purged(_)
        ));
        assert_eq!(
            home.truth.purge(&PurgeTarget::Event(ev), 3_001).unwrap(),
            PurgeOutcome::NotFound
        );
        assert!(matches!(
            home.truth.purge(&PurgeTarget::Session(sid), 3_002).unwrap(),
            PurgeOutcome::Purged(_)
        ));
        check_purged_content(home.truth.connection()).unwrap();

        let bak = home.back_up(3_100);
        let restored_dir = tempfile::tempdir().unwrap();
        let restored_paths = SiltbedPaths::from_root(restored_dir.path());
        restore_backup(&restored_paths, &bak.path, 3_200).unwrap();
        let restored = TruthStore::open_or_init(&restored_paths).unwrap();
        check_purged_content(restored.connection()).unwrap();
    }

    // 3. Repeated calls from a concurrent reader connection while another connection purges
    //    must never report StoreCorrupt (snapshot isolation).
    {
        let mut home = Home::new();
        let mut events = Vec::new();
        for i in 0..40usize {
            events.push(home.say(
                &format!("conc-p-{i}"),
                &format!("concurrent purge payload {i}"),
            ));
        }
        let db_path = home.paths.store_db();
        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let checks = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let stop_r = std::sync::Arc::clone(&stop);
        let checks_r = std::sync::Arc::clone(&checks);

        let reader = std::thread::spawn(move || {
            let ro = TruthStore::open_read_only(&db_path).unwrap();
            while !stop_r.load(std::sync::atomic::Ordering::Relaxed) {
                match check_purged_content(ro.connection()) {
                    Ok(()) => {
                        checks_r.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    }
                    Err(StoreError::Sqlite(ref e)) if crate::truth::is_busy_or_locked(e) => {}
                    Err(other) => panic!("concurrent check_purged_content failed: {other:?}"),
                }
            }
        });

        for (i, ev) in events.into_iter().enumerate() {
            assert!(matches!(
                home.truth
                    .purge(&PurgeTarget::Event(ev), 4_000 + i64::try_from(i).unwrap())
                    .unwrap(),
                PurgeOutcome::Purged(_)
            ));
        }
        stop.store(true, std::sync::atomic::Ordering::Relaxed);
        reader.join().unwrap();
        assert!(
            checks.load(std::sync::atomic::Ordering::Relaxed) >= 10,
            "expected concurrent reader checks to run during purges"
        );
        check_purged_content(home.truth.connection()).unwrap();
    }
}

#[test]
#[allow(clippy::too_many_lines)]
fn recall_reverifies_human_verbatim_mid_round_across_query_enum_human_only_and_pagination() {
    use super::m2a_boundaries::{
        PHRASE, batch, drain_verify, ingest, store_with_projects, verified,
    };
    use super::m2a_claims::{as_harness, remember_quote, reread};
    use crate::{BootstrapQuery, RecallLayer, RecallTrustTier};
    use siltbed_core::model::{EffectiveBasis, Scope};
    use siltbed_core::trust::WriteActor;

    let mut store = store_with_projects(&["p1"]);
    let src = batch("/a", "s1", "p1", &[("k", PHRASE)]);
    ingest(&mut store, &src, 1_900);

    // 1. human_verbatim memory.
    let verbatim_vid = remember_quote(&mut store, "p1", Some("s1"));
    assert_eq!(verified(&mut store, &verbatim_vid, 2_100).promoted, 1);
    let verbatim_memory_id: String = store
        .connection()
        .query_row(
            "SELECT memory_id FROM memory_versions WHERE id = ?1",
            [verbatim_vid.as_str()],
            |r| r.get(0),
        )
        .unwrap();

    // 2. human_approved memory containing the same phrase.
    let mut approved_req = base_project_req("p1", "Approved Policy", PHRASE);
    approved_req.actor = WriteActor::Human;
    let (approved_mid, _, _) = unwrap_written(store.remember(&approved_req, 2_110).unwrap());

    // 3. policy_override memory containing the same phrase.
    let mut policy_req = base_project_req("p1", "Override Policy", PHRASE);
    policy_req.scope = Scope::Global;
    policy_req.project_id = None;
    policy_req.origin_project_id = Some(ProjectId::from_raw("p1"));
    policy_req.allow_global_policy_override = true;
    let (policy_mid, _, _) = unwrap_written(store.remember(&policy_req, 2_120).unwrap());

    // 4. proposed memory containing the same phrase.
    let proposed_req = base_project_req("p1", "Proposed Policy", PHRASE);
    let (proposed_mid, _, _) = unwrap_written(store.remember(&proposed_req, 2_130).unwrap());

    let mut index = IndexStore::open_in_memory(&store.identity().unwrap()).unwrap();
    index.catch_up(&store).unwrap();

    let collect_all_pages = |s: &TruthStore,
                             i: &IndexStore,
                             queries: Vec<String>,
                             human_only: bool|
     -> Vec<crate::RecallHit> {
        let mut req = RecallRequest {
            queries,
            layer: RecallLayer::Refined,
            include_human_only_states: human_only,
            limit: 2,
            ..RecallRequest::default()
        };
        let mut all = Vec::new();
        loop {
            let page = unwrap_ok(recall(s, i, &req, 2_250).unwrap());
            all.extend(page.hits);
            req.cursor = page.next_cursor;
            if req.cursor.is_none() {
                break;
            }
        }
        all
    };

    // Snapshot baseline (ID, score_bits, coverage_bits) before the mid-round change.
    let modes = [
        ("query_normal", vec![PHRASE.to_string()], false),
        ("query_human_only", vec![PHRASE.to_string()], true),
        ("enum_normal", Vec::new(), false),
        ("enum_human_only", Vec::new(), true),
    ];
    let baseline: Vec<_> = modes
        .iter()
        .map(|(_, q, h)| {
            collect_all_pages(&store, &index, q.clone(), *h)
                .into_iter()
                .map(|hit| {
                    let RecallHitItem::Memory(m) = hit.item else {
                        panic!("expected memory hit");
                    };
                    (
                        m.memory_id.as_str().to_string(),
                        hit.score.to_bits(),
                        hit.coverage.to_bits(),
                    )
                })
                .collect::<Vec<_>>()
        })
        .collect();

    // Mid-round re-read changes the author from human to harness, before verification runs.
    let changed = reread(&src, as_harness);
    ingest(&mut store, &changed, 2_200);

    // Bootstrap immediately omits the unverified verbatim memory.
    let boot = store
        .query_bootstrap_candidates(
            &BootstrapQuery {
                project_id: Some(ProjectId::from_raw("p1")),
            },
            2_250,
        )
        .unwrap();
    assert!(
        !boot.iter().any(|e| e.id == verbatim_memory_id),
        "bootstrap must omit verbatim memory once live author changed"
    );

    // Check both with index lag and after index.catch_up (still before drain_verify).
    for phase in ["with_lag", "caught_up"] {
        if phase == "caught_up" {
            index.catch_up(&store).unwrap();
        }
        for ((label, queries, human_only), expected_ranking) in modes.iter().zip(&baseline) {
            let hits = collect_all_pages(&store, &index, queries.clone(), *human_only);
            let actual_ranking: Vec<_> = hits
                .iter()
                .map(|hit| {
                    let RecallHitItem::Memory(m) = &hit.item else {
                        panic!("expected memory hit");
                    };
                    (
                        m.memory_id.as_str().to_string(),
                        hit.score.to_bits(),
                        hit.coverage.to_bits(),
                    )
                })
                .collect();
            assert_eq!(
                &actual_ranking, expected_ranking,
                "{phase}/{label}: pagination hits, order, scores, and coverage must stay unchanged"
            );

            for hit in &hits {
                let RecallHitItem::Memory(m) = &hit.item else {
                    continue;
                };
                if m.memory_id.as_str() == verbatim_memory_id {
                    assert_eq!(
                        m.effective_basis, None,
                        "{phase}/{label}: verbatim memory must drop effective_basis"
                    );
                    assert_eq!(
                        m.trust_tier,
                        RecallTrustTier::Proposed,
                        "{phase}/{label}: verbatim memory must downgrade trust_tier to Proposed"
                    );
                } else if m.memory_id == approved_mid {
                    assert_eq!(
                        m.effective_basis,
                        Some(EffectiveBasis::HumanApproved),
                        "{phase}/{label}: human_approved must stay unaffected"
                    );
                    assert_eq!(m.trust_tier, RecallTrustTier::HumanApproved);
                } else if m.memory_id == policy_mid {
                    assert_eq!(
                        m.effective_basis,
                        Some(EffectiveBasis::PolicyOverride),
                        "{phase}/{label}: policy_override must stay unaffected"
                    );
                    assert_eq!(m.trust_tier, RecallTrustTier::PolicyOverride);
                } else if m.memory_id == proposed_mid {
                    assert_eq!(m.effective_basis, None);
                    assert_eq!(m.trust_tier, RecallTrustTier::Proposed);
                }
            }
        }
    }

    // After verification revokes the verbatim memory, bootstrap and recall agree.
    assert_eq!(drain_verify(&mut store, 2_202).revoked, 1);
    index.catch_up(&store).unwrap();
    for (label, queries, human_only) in &modes {
        let hits = collect_all_pages(&store, &index, queries.clone(), *human_only);
        let verbatim_hit = hits
            .iter()
            .find_map(|h| match &h.item {
                RecallHitItem::Memory(m) if m.memory_id.as_str() == verbatim_memory_id => Some(m),
                _ => None,
            })
            .unwrap_or_else(|| panic!("post_verify/{label}: missing verbatim memory"));
        assert_eq!(verbatim_hit.effective_basis, None);
        assert_eq!(verbatim_hit.trust_tier, RecallTrustTier::Proposed);
    }
}

#[test]
#[allow(clippy::too_many_lines)]
fn recall_only_reverifies_human_verbatim_hits_on_final_page() {
    use super::m2a_boundaries::{batch, drain_verify, ingest, store_with_projects};
    use crate::RecallLayer;
    use crate::queries::take_verbatim_reverify_calls;
    use siltbed_core::model::EffectiveBasis;
    use siltbed_core::trust::WriteActor;

    let mut store = store_with_projects(&["p1"]);

    // Seed 70 distinct human events and promote 70 corresponding `human_verbatim` memories, plus
    // 10 `human_approved` memories, all matching the query word "blossom".
    let mut phrases = Vec::new();
    for i in 0..70usize {
        phrases.push((
            format!("k-{i:02}"),
            format!("Always keep blossom marker number {i:02} in every report"),
        ));
    }
    let borrowed: Vec<(&str, &str)> = phrases
        .iter()
        .map(|(k, p)| (k.as_str(), p.as_str()))
        .collect();
    let src = batch("/blossom", "s-blossom", "p1", &borrowed);
    ingest(&mut store, &src, 1_900);

    for (i, (_, phrase)) in phrases.iter().enumerate() {
        let mut req = base_project_req("p1", &format!("Verbatim {i:02}"), phrase);
        req.native_session_id = Some("s-blossom".into());
        req.quote = Some(phrase.clone());
        unwrap_written(
            store
                .remember(&req, 2_000 + i64::try_from(i).unwrap())
                .unwrap(),
        );
    }
    assert_eq!(drain_verify(&mut store, 2_100).promoted, 70);

    for i in 0..10usize {
        let mut req = base_project_req(
            "p1",
            &format!("Approved {i:02}"),
            &format!("Approved blossom note {i:02}"),
        );
        req.actor = WriteActor::Human;
        unwrap_written(
            store
                .remember(&req, 2_200 + i64::try_from(i).unwrap())
                .unwrap(),
        );
    }

    // Also add 60 newer events at timestamp 5_000 so a queryless `All` page of 50 holds 0 memories.
    let mut newer_events = Vec::new();
    for i in 0..60usize {
        newer_events.push((
            format!("new-{i:02}"),
            format!("newer event without memory {i:02}"),
        ));
    }
    let mut newer_batch = batch(
        "/newer",
        "s-newer",
        "p1",
        &newer_events
            .iter()
            .map(|(k, t)| (k.as_str(), t.as_str()))
            .collect::<Vec<_>>(),
    );
    for (i, ev) in newer_batch.events.iter_mut().enumerate() {
        ev.occurred_at = Some(5_000 + i64::try_from(i).unwrap());
    }
    ingest(&mut store, &newer_batch, 5_100);

    let mut index = IndexStore::open_in_memory(&store.identity().unwrap()).unwrap();
    index.catch_up(&store).unwrap();

    for (label, queries, human_only) in [
        ("query_normal", vec!["blossom".to_string()], false),
        ("query_human_only", vec!["blossom".to_string()], true),
        ("enum_normal", Vec::new(), false),
        ("enum_human_only", Vec::new(), true),
    ] {
        let mut req = RecallRequest {
            queries,
            layer: RecallLayer::Refined,
            include_human_only_states: human_only,
            limit: 50,
            ..RecallRequest::default()
        };

        let _ = take_verbatim_reverify_calls();
        let page1 = unwrap_ok(recall(&store, &index, &req, 6_000).unwrap());
        let calls1 = take_verbatim_reverify_calls();
        let verbatim_on_page1 = page1
            .hits
            .iter()
            .filter(|h| {
                matches!(
                    &h.item,
                    RecallHitItem::Memory(m) if m.effective_basis == Some(EffectiveBasis::HumanVerbatim)
                )
            })
            .count();
        assert_eq!(page1.hits.len(), 50, "{label} page1 size");
        assert!(
            calls1 <= 50 && calls1 == verbatim_on_page1,
            "{label} page1: expected {verbatim_on_page1} reverifies (<= 50), got {calls1}"
        );
        assert!(
            page1.next_cursor.is_some(),
            "{label}: expected page 2 for 80 memories"
        );

        req.cursor = page1.next_cursor;
        let _ = take_verbatim_reverify_calls();
        let page2 = unwrap_ok(recall(&store, &index, &req, 6_000).unwrap());
        let calls2 = take_verbatim_reverify_calls();
        let verbatim_on_page2 = page2
            .hits
            .iter()
            .filter(|h| {
                matches!(
                    &h.item,
                    RecallHitItem::Memory(m) if m.effective_basis == Some(EffectiveBasis::HumanVerbatim)
                )
            })
            .count();
        assert_eq!(page2.hits.len(), 30, "{label} page2 size");
        assert_eq!(
            verbatim_on_page1 + verbatim_on_page2,
            70,
            "{label}: expected all 70 human_verbatim memories across both pages"
        );
        assert_eq!(
            calls2, verbatim_on_page2,
            "{label} page2: expected {verbatim_on_page2} reverifies, got {calls2}"
        );
    }

    // When 50 newer events fill page 1 in `RecallLayer::All` enumeration, zero memories appear on
    // the final page and zero reverifications may run.
    let _ = take_verbatim_reverify_calls();
    let all_page = unwrap_ok(
        recall(
            &store,
            &index,
            &RecallRequest {
                queries: Vec::new(),
                layer: RecallLayer::All,
                limit: 50,
                ..RecallRequest::default()
            },
            6_000,
        )
        .unwrap(),
    );
    let calls_all = take_verbatim_reverify_calls();
    assert_eq!(all_page.hits.len(), 50);
    assert!(
        all_page
            .hits
            .iter()
            .all(|h| matches!(h.item, RecallHitItem::Event(_)))
    );
    assert_eq!(
        calls_all, 0,
        "enumeration page holding only events must run 0 verbatim reverifies"
    );
}

/// Two hard deletes are in the main file, but the damaged WAL ends after the first. Tombstones,
/// their count and the deleted text all go back together, so only the main file shows it.
#[test]
fn a_wal_that_ends_before_the_last_purge_in_the_main_file_is_refused() {
    let (mut home, event) = Home::with_secret();
    let other = home.say("second", "other event");
    assert!(home.truth.checkpoint_wal_truncate().unwrap());
    home.truth
        .connection()
        .busy_timeout(std::time::Duration::ZERO)
        .unwrap();
    let reader = TruthStore::open_read_only(&home.paths.store_db()).unwrap();
    reader
        .connection()
        .execute_batch("BEGIN; SELECT count(*) FROM events;")
        .unwrap();
    home.purge(other);
    let before_last = fs::metadata(home.paths.store_db_wal()).unwrap().len();
    home.purge(event);
    drop(reader);
    let (log_frames, copied): (i64, i64) = home
        .truth
        .connection()
        .query_row("PRAGMA wal_checkpoint(PASSIVE)", [], |r| {
            Ok((r.get(1)?, r.get(2)?))
        })
        .unwrap();
    assert_eq!(log_frames, copied);

    let dir = tempfile::tempdir().unwrap();
    let p = SiltbedPaths::from_root(dir.path());
    fs::copy(home.paths.store_db(), p.store_db()).unwrap();
    let mut wal = fs::read(home.paths.store_db_wal()).unwrap();
    // An undamaged WAL is accepted.
    fs::write(p.store_db_wal(), &wal).unwrap();
    drop(TruthStore::open_or_init(&p).unwrap());

    fs::copy(home.paths.store_db(), p.store_db()).unwrap();
    wal[usize::try_from(before_last).unwrap() + 16] ^= 1;
    fs::write(p.store_db_wal(), &wal).unwrap();
    let _ = fs::remove_file(p.store_db_shm());
    let before = snapshot_dir_bytes_except_shm(p.root());
    let Err(err) = TruthStore::open_or_init(&p) else {
        panic!("a store that lost a purge must not open");
    };
    assert!(matches!(
        err,
        StoreError::StoreCorrupt {
            reason: "tombstone_count"
        }
    ));
    assert_eq!(snapshot_dir_bytes_except_shm(p.root()), before);
}

#[test]
fn a_backup_with_a_wrong_tombstone_count_is_not_restored() {
    let home = Home::new();
    let backup = home.back_up(1_000);
    let conn = Connection::open(&backup.path).unwrap();
    conn.execute(
        "UPDATE meta SET value = 1 WHERE key = 'tombstone_count'",
        [],
    )
    .unwrap();
    drop(conn);

    let dir = tempfile::tempdir().unwrap();
    let p = SiltbedPaths::from_root(dir.path());
    drop(TruthStore::open_or_init(&p).unwrap());
    let before = snapshot_dir_bytes_except_shm(p.root());
    let err = restore_backup(&p, &backup.path, 2_000).unwrap_err();
    assert!(matches!(
        err,
        StoreError::StoreCorrupt {
            reason: "tombstone_count"
        }
    ));
    assert_eq!(snapshot_dir_bytes_except_shm(p.root()), before);
}
