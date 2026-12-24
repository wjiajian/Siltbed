//! Comprehensive §3.7 & §4 M2b `index.db` consistency tests:
//! mismatch/corrupt/truncated/incomplete-rebuild recreation, `applied_seq` ahead detection,
//! read-only open never modifying or deleting files, symlink refusal, 500-row batch `catch_up`,
//! entity inclusion rules, zero-byte residue scan after purge + `catch_up` + WAL truncate,
//! and the `#[ignore]` 100k-event rebuild / 1k-change catch-up release benchmark.

use std::fs::{self, OpenOptions};
use std::io::{Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::time::Instant;

use rusqlite::params;
use siltbed_core::ids::ProjectId;
use siltbed_core::ingest::ToolAction;
use siltbed_core::lexical::{FtsColumn, tokenize};
use siltbed_core::model::{Lifecycle, Scope};
use siltbed_core::paths::SiltbedPaths;

use super::m2a_ingest::{
    make_cursor, make_event, make_session, scan_dir_for_needle, unwrap_resolved,
};
use super::{approve_head, base_project_req, dump_rows, unwrap_written};
use crate::{
    ArchiveRequest, CATCH_UP_BATCH_SIZE, DismissOutcome, INDEX_RENDER_VERSION,
    INDEX_TOKENIZER_VERSION, IndexMismatchReason, IndexOpenOutcome, IndexStore, IngestBatch,
    IngestOutcome, ProjectIdentity, PurgeOutcome, PurgeTarget, StoreError, StoreIdentity,
    SupersedeDecision, TruthStore,
};

/// Deterministic row-for-row comparison snapshot of `docs` + `docs_fts`, ignoring `docid`.
pub(super) fn normalized_index_rows(index: &IndexStore) -> Vec<String> {
    // Rows that only one of the two tables has must show up as well.
    dump_rows(
        index.connection(),
        "SELECT d.entity, d.entity_id, d.version_id, d.chunk_no, d.char_start, d.char_end,
                d.scope, d.project_id, d.provider, d.author_kind, d.occurred_at,
                f.bi, f.uni, f.ident, f.rowid IS NULL
         FROM docs d
         FULL JOIN docs_fts f ON f.rowid = d.docid
         ORDER BY d.entity, d.entity_id, d.version_id, d.chunk_no, f.bi, f.uni, f.ident",
    )
}

fn assert_index_equals_fresh_rebuild(truth: &TruthStore, index: &IndexStore) {
    let mut fresh = IndexStore::open_in_memory(&truth.identity().unwrap()).unwrap();
    let rep = fresh.rebuild(truth).unwrap();
    assert_eq!(index.applied_seq().unwrap(), rep.applied_seq);
    assert_eq!(normalized_index_rows(index), normalized_index_rows(&fresh));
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

fn seed_basic_truth(dir: &Path) -> (TruthStore, ProjectId) {
    let mut truth = TruthStore::open(&dir.join("store.db")).unwrap();
    let pid = create_proj(&mut truth, "/repo/idx", 1_000);
    let mut sess = make_session("s1");
    sess.project_id = Some(pid.clone());
    let ev = make_event(
        "claude_code",
        "s1",
        "dk-1",
        0,
        "死锁检测 SQLite 3.51.3 WAL mode",
    );
    let batch = IngestBatch {
        provider: "claude_code".into(),
        locator: "/logs/s1.jsonl".into(),
        expected_cursor: None,
        next_cursor: make_cursor(10),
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
        truth.ingest_batch(&batch, 1_100).unwrap(),
        IngestOutcome::Applied(_)
    ));
    let (mid, vid, _) = unwrap_written(
        truth
            .remember(
                &base_project_req(pid.as_str(), "WAL rule", "Always use WAL"),
                1_200,
            )
            .unwrap(),
    );
    approve_head(&mut truth, &mid, &vid, 1_300);
    (truth, pid)
}

fn assert_recreated_and_recovers(
    paths: &SiltbedPaths,
    truth: &TruthStore,
    expected_reasons: &[IndexMismatchReason],
) {
    let (mut idx, outcome) = IndexStore::open(paths, &truth.identity().unwrap()).unwrap();
    match outcome {
        IndexOpenOutcome::Recreated { reason } => {
            assert!(
                expected_reasons.contains(&reason),
                "unexpected recreate reason {reason:?}, expected one of {expected_reasons:?}"
            );
        }
        IndexOpenOutcome::Ready => {
            panic!("expected Recreated({expected_reasons:?}), got Ready");
        }
    }
    assert_eq!(idx.applied_seq().unwrap(), 0);
    assert_eq!(normalized_index_rows(&idx), Vec::<String>::new());

    idx.catch_up(truth).unwrap();
    assert_index_equals_fresh_rebuild(truth, &idx);
}

fn tamper_meta_i64(paths: &SiltbedPaths, truth: &TruthStore, key: &str, val: i64) {
    let (idx, _) = IndexStore::open(paths, &truth.identity().unwrap()).unwrap();
    idx.connection()
        .execute(
            "UPDATE index_meta SET value = ?1 WHERE key = ?2",
            params![val, key],
        )
        .unwrap();
}

#[test]
fn m2b_index_open_recreates_on_missing_and_meta_mismatches() {
    let tmp = tempfile::tempdir().unwrap();
    let paths = SiltbedPaths::from_root(tmp.path());
    let (truth, _) = seed_basic_truth(tmp.path());
    let epoch = truth.store_epoch().unwrap();

    assert_recreated_and_recovers(&paths, &truth, &[IndexMismatchReason::Missing]);
    let (idx_ready, outcome) = IndexStore::open(&paths, &truth.identity().unwrap()).unwrap();
    assert_eq!(outcome, IndexOpenOutcome::Ready);
    assert_index_equals_fresh_rebuild(&truth, &idx_ready);
    drop(idx_ready);

    {
        let (idx, _) = IndexStore::open(&paths, &truth.identity().unwrap()).unwrap();
        idx.connection()
            .execute(
                "UPDATE index_meta SET value = 'other-store' WHERE key = 'store_id'",
                [],
            )
            .unwrap();
    }
    assert_recreated_and_recovers(&paths, &truth, &[IndexMismatchReason::StoreIdMismatch]);

    tamper_meta_i64(&paths, &truth, "store_epoch", epoch + 1);
    assert_recreated_and_recovers(&paths, &truth, &[IndexMismatchReason::StoreEpochMismatch]);

    tamper_meta_i64(
        &paths,
        &truth,
        "tokenizer_version",
        i64::from(INDEX_TOKENIZER_VERSION) + 1,
    );
    assert_recreated_and_recovers(
        &paths,
        &truth,
        &[IndexMismatchReason::TokenizerVersionMismatch],
    );

    tamper_meta_i64(
        &paths,
        &truth,
        "render_version",
        i64::from(INDEX_RENDER_VERSION) + 1,
    );
    assert_recreated_and_recovers(
        &paths,
        &truth,
        &[IndexMismatchReason::RenderVersionMismatch],
    );

    tamper_meta_i64(&paths, &truth, "applied_seq", -5);
    assert_recreated_and_recovers(&paths, &truth, &[IndexMismatchReason::MetaCorrupt]);

    // A malformed nonce triggers MetaCorrupt.
    {
        let (idx, _) = IndexStore::open(&paths, &truth.identity().unwrap()).unwrap();
        idx.connection()
            .execute(
                "UPDATE index_meta SET value = X'0102' WHERE key = 'seen_nonce'",
                [],
            )
            .unwrap();
    }
    assert_recreated_and_recovers(&paths, &truth, &[IndexMismatchReason::MetaCorrupt]);

    // Without it, deleted text would stay readable in the file.
    {
        let (idx, _) = IndexStore::open(&paths, &truth.identity().unwrap()).unwrap();
        idx.connection()
            .execute(
                "INSERT INTO docs_fts(docs_fts, rank) VALUES ('secure-delete', 0)",
                [],
            )
            .unwrap();
    }
    assert_recreated_and_recovers(&paths, &truth, &[IndexMismatchReason::SchemaMissing]);
}

#[test]
fn m2b_index_in_use_is_not_taken_for_a_broken_one() {
    let tmp = tempfile::tempdir().unwrap();
    let paths = SiltbedPaths::from_root(tmp.path());
    let (truth, _) = seed_basic_truth(tmp.path());
    let (mut idx, _) = IndexStore::open(&paths, &truth.identity().unwrap()).unwrap();
    idx.catch_up(&truth).unwrap();
    drop(idx);

    let other = rusqlite::Connection::open(paths.index_db()).unwrap();
    other
        .execute_batch(
            "PRAGMA locking_mode = EXCLUSIVE;
             BEGIN IMMEDIATE;
             UPDATE index_meta SET value = value;
             COMMIT;",
        )
        .unwrap();
    let error = IndexStore::open(&paths, &truth.identity().unwrap())
        .err()
        .unwrap();
    assert!(matches!(error, StoreError::Sqlite(_)), "{error:?}");
    drop(other);
    let (idx, outcome) = IndexStore::open(&paths, &truth.identity().unwrap()).unwrap();
    assert_eq!(outcome, IndexOpenOutcome::Ready);
    assert_index_equals_fresh_rebuild(&truth, &idx);
}

#[test]
fn m2b_index_open_recreates_on_corrupt_truncated_and_integrity_check_failure() {
    let tmp = tempfile::tempdir().unwrap();
    let paths = SiltbedPaths::from_root(tmp.path());
    let (truth, _) = seed_basic_truth(tmp.path());
    let idx_path = paths.index_db();
    let corrupt_reasons = [
        IndexMismatchReason::OpenFailed,
        IndexMismatchReason::IntegrityCheckFailed,
    ];

    fs::write(&idx_path, b"this is definitely not a sqlite database").unwrap();
    assert_recreated_and_recovers(&paths, &truth, &corrupt_reasons);

    {
        let f = OpenOptions::new().write(true).open(&idx_path).unwrap();
        f.set_len(200).unwrap();
    }
    assert_recreated_and_recovers(&paths, &truth, &corrupt_reasons);

    {
        let (idx, _) = IndexStore::open(&paths, &truth.identity().unwrap()).unwrap();
        assert!(idx.checkpoint_truncate().unwrap());
    }
    {
        let mut f = OpenOptions::new().write(true).open(&idx_path).unwrap();
        let len = f.metadata().unwrap().len();
        assert!(len > 8192);
        f.seek(SeekFrom::Start(4096)).unwrap();
        f.write_all(&[0xFFu8; 4096]).unwrap();
    }
    assert_recreated_and_recovers(&paths, &truth, &corrupt_reasons);
}

#[test]
fn m2b_index_applied_seq_ahead_triggers_recreate_and_catch_up() {
    let tmp = tempfile::tempdir().unwrap();
    let paths = SiltbedPaths::from_root(tmp.path());
    let (truth, _) = seed_basic_truth(tmp.path());

    let (mut idx, _) = IndexStore::open(&paths, &truth.identity().unwrap()).unwrap();
    idx.catch_up(&truth).unwrap();
    let real_seq = idx.applied_seq().unwrap();

    // Tamper index so applied_seq is ahead of truth and contains a phantom row.
    idx.connection()
        .execute(
            "INSERT INTO docs (docid, entity, entity_id, version_id, chunk_no, char_start, char_end)
             VALUES (999999, 'event', 'phantom-ev', '', 0, 0, 5)",
            [],
        )
        .unwrap();
    idx.connection()
        .execute(
            "INSERT INTO docs_fts (rowid, bi, uni, ident) VALUES (999999, '', '', 'phantom')",
            [],
        )
        .unwrap();
    idx.connection()
        .execute(
            "UPDATE index_meta SET value = ?1 WHERE key IN ('applied_seq', 'seen_seq')",
            params![real_seq + 500],
        )
        .unwrap();

    let rep = idx.catch_up(&truth).unwrap();
    assert!(rep.rebuilt_from_mismatch);
    assert_eq!(rep.final_seq, real_seq);
    assert_eq!(idx.applied_seq().unwrap(), real_seq);
    assert_index_equals_fresh_rebuild(&truth, &idx);
}

#[test]
fn m2b_index_mid_rebuild_failure_detected_on_reopen_and_recovers() {
    let tmp = tempfile::tempdir().unwrap();
    let paths = SiltbedPaths::from_root(tmp.path());
    let (mut truth, pid) = seed_basic_truth(tmp.path());
    for i in 2..=6 {
        let _ = unwrap_written(
            truth
                .remember(
                    &base_project_req(pid.as_str(), &format!("Title {i}"), &format!("Body {i}")),
                    2_000 + i,
                )
                .unwrap(),
        );
    }

    let idx_path = paths.index_db();

    {
        let (mut idx, _) = IndexStore::open(&paths, &truth.identity().unwrap()).unwrap();
        let err = idx.rebuild_fail_after_entities(&truth, 2).unwrap_err();
        assert!(matches!(err, StoreError::Io(_)));
    }

    // Read-only open must report IncompleteRebuild without modifying or deleting files.
    let bytes_before = fs::read(&idx_path).unwrap();
    let ro_err = IndexStore::open_read_only(&paths, &truth.identity().unwrap())
        .err()
        .expect("expected read-only mismatch");
    assert!(matches!(
        ro_err,
        StoreError::IndexMismatch {
            reason: IndexMismatchReason::IncompleteRebuild
        }
    ));
    assert_eq!(fs::read(&idx_path).unwrap(), bytes_before);

    // Read-write open must recreate empty and recover cleanly via rebuild.
    let (mut idx, outcome) = IndexStore::open(&paths, &truth.identity().unwrap()).unwrap();
    assert_eq!(
        outcome,
        IndexOpenOutcome::Recreated {
            reason: IndexMismatchReason::IncompleteRebuild
        }
    );
    assert_eq!(idx.applied_seq().unwrap(), 0);
    idx.rebuild(&truth).unwrap();
    assert_index_equals_fresh_rebuild(&truth, &idx);
}

#[test]
fn m2b_index_open_read_only_never_deletes_or_modifies_files_and_refuses_writes() {
    let tmp = tempfile::tempdir().unwrap();
    let paths = SiltbedPaths::from_root(tmp.path());
    let (truth, _) = seed_basic_truth(tmp.path());
    let idx_path = paths.index_db();

    // Missing -> IndexMismatch(Missing) and still missing.
    assert!(matches!(
        IndexStore::open_read_only(&paths, &truth.identity().unwrap()),
        Err(StoreError::IndexMismatch {
            reason: IndexMismatchReason::Missing
        })
    ));
    assert!(!idx_path.exists());

    // Corrupt -> IndexMismatch and bytes untouched.
    fs::write(&idx_path, b"corrupt-index-bytes").unwrap();
    assert!(matches!(
        IndexStore::open_read_only(&paths, &truth.identity().unwrap()),
        Err(StoreError::IndexMismatch { .. })
    ));
    assert_eq!(fs::read(&idx_path).unwrap(), b"corrupt-index-bytes");

    // Valid index opened with wrong store_id / epoch -> IndexMismatch, file untouched.
    let (mut idx, _) = IndexStore::open(&paths, &truth.identity().unwrap()).unwrap();
    idx.catch_up(&truth).unwrap();
    assert!(idx.checkpoint_truncate().unwrap());
    drop(idx);

    let snapshot_bytes = fs::read(&idx_path).unwrap();
    let identity = truth.identity().unwrap();
    assert!(matches!(
        IndexStore::open_read_only(
            &paths,
            &StoreIdentity {
                store_id: "wrong-id".into(),
                ..identity.clone()
            }
        ),
        Err(StoreError::IndexMismatch {
            reason: IndexMismatchReason::StoreIdMismatch
        })
    ));
    assert!(matches!(
        IndexStore::open_read_only(
            &paths,
            &StoreIdentity {
                store_epoch: identity.store_epoch + 99,
                ..identity
            }
        ),
        Err(StoreError::IndexMismatch {
            reason: IndexMismatchReason::StoreEpochMismatch
        })
    ));
    assert_eq!(fs::read(&idx_path).unwrap(), snapshot_bytes);

    // Valid read-only handle succeeds for reads and rejects all writes.
    let mut ro = IndexStore::open_read_only(&paths, &truth.identity().unwrap()).unwrap();
    assert!(ro.applied_seq().unwrap() > 0);
    assert!(matches!(
        ro.catch_up(&truth),
        Err(StoreError::IndexReadOnly)
    ));
    assert!(matches!(ro.rebuild(&truth), Err(StoreError::IndexReadOnly)));
    assert!(matches!(
        ro.checkpoint_truncate(),
        Err(StoreError::IndexReadOnly)
    ));
}

#[cfg(unix)]
#[test]
#[allow(clippy::too_many_lines)]
fn m2b_index_refuses_symlinks_directories_and_store_hard_links_without_deleting() {
    use std::os::unix::fs::symlink;

    let tmp = tempfile::tempdir().unwrap();
    let identity = TruthStore::open_in_memory().unwrap().identity().unwrap();
    let target = tmp.path().join("victim.txt");
    fs::write(&target, b"do-not-delete").unwrap();

    // 1. index.db itself is a symlink.
    let r1 = tmp.path().join("r1");
    fs::create_dir(&r1).unwrap();
    let p1 = SiltbedPaths::from_root(&r1);
    symlink(&target, p1.index_db()).unwrap();
    assert!(matches!(
        IndexStore::open(&p1, &identity),
        Err(StoreError::InvalidIndexPath { .. })
    ));
    assert!(matches!(
        IndexStore::open_read_only(&p1, &identity),
        Err(StoreError::InvalidIndexPath { .. })
    ));
    assert!(
        p1.index_db()
            .symlink_metadata()
            .unwrap()
            .file_type()
            .is_symlink()
    );
    assert_eq!(fs::read(&target).unwrap(), b"do-not-delete");

    // 2. Sidecar -wal is a symlink.
    let r2 = tmp.path().join("r2");
    fs::create_dir(&r2).unwrap();
    let p2 = SiltbedPaths::from_root(&r2);
    symlink(&target, p2.index_db_wal()).unwrap();
    assert!(matches!(
        IndexStore::open(&p2, &identity),
        Err(StoreError::InvalidIndexPath { .. })
    ));
    assert!(
        p2.index_db_wal()
            .symlink_metadata()
            .unwrap()
            .file_type()
            .is_symlink()
    );
    assert_eq!(fs::read(&target).unwrap(), b"do-not-delete");

    // 3. index.db path is a directory.
    let r3 = tmp.path().join("r3");
    fs::create_dir(&r3).unwrap();
    let p3 = SiltbedPaths::from_root(&r3);
    fs::create_dir(p3.index_db()).unwrap();
    assert!(matches!(
        IndexStore::open(&p3, &identity),
        Err(StoreError::InvalidIndexPath { .. })
    ));
    assert!(p3.index_db().is_dir());

    // 4. index.db (or its -wal) is a hard link to store.db -> refused, store.db untouched.
    let r4 = tmp.path().join("r4");
    fs::create_dir(&r4).unwrap();
    let p4 = SiltbedPaths::from_root(&r4);
    let (truth4, _) = seed_basic_truth(&r4);
    let id4 = truth4.identity().unwrap();
    drop(truth4);
    let store_bytes = fs::read(p4.store_db()).unwrap();

    fs::hard_link(p4.store_db(), p4.index_db()).unwrap();
    assert!(matches!(
        IndexStore::open(&p4, &id4),
        Err(StoreError::InvalidIndexPath {
            context: "index_same_as_store"
        })
    ));
    assert!(matches!(
        IndexStore::open_read_only(&p4, &id4),
        Err(StoreError::InvalidIndexPath {
            context: "index_same_as_store"
        })
    ));
    assert_eq!(fs::read(p4.store_db()).unwrap(), store_bytes);
    fs::remove_file(p4.index_db()).unwrap();

    fs::hard_link(p4.store_db(), p4.index_db_wal()).unwrap();
    assert!(matches!(
        IndexStore::open(&p4, &id4),
        Err(StoreError::InvalidIndexPath {
            context: "index_same_as_store"
        })
    ));
    assert!(matches!(
        IndexStore::open_read_only(&p4, &id4),
        Err(StoreError::InvalidIndexPath {
            context: "index_same_as_store"
        })
    ));
    assert_eq!(fs::read(p4.store_db()).unwrap(), store_bytes);
    fs::remove_file(p4.index_db_wal()).unwrap();

    // Even if index.db is swapped for a hard link to store.db AFTER opening, mismatch rebuild
    // refuses to delete store.db.
    let truth4 = TruthStore::open(&p4.store_db()).unwrap();
    let (mut live_idx, _) = IndexStore::open(&p4, &truth4.identity().unwrap()).unwrap();
    live_idx.catch_up(&truth4).unwrap();
    let seq = live_idx.applied_seq().unwrap();
    live_idx
        .connection()
        .execute(
            "UPDATE index_meta SET value = ?1 WHERE key IN ('applied_seq', 'seen_seq')",
            params![seq + 10],
        )
        .unwrap();
    fs::remove_file(p4.index_db()).unwrap();
    fs::hard_link(p4.store_db(), p4.index_db()).unwrap();
    assert!(matches!(
        live_idx.catch_up(&truth4),
        Err(StoreError::InvalidIndexPath {
            context: "index_same_as_store"
        })
    ));
    drop(live_idx);
    drop(truth4);
    let reopened = TruthStore::open_or_init(&p4).unwrap();
    assert!(reopened.integrity_check().unwrap());
    let ev_cnt: i64 = reopened
        .connection()
        .query_row("SELECT COUNT(*) FROM events", [], |r| r.get(0))
        .unwrap();
    assert_eq!(ev_cnt, 1);
}

fn seed_over_500_events(truth: &mut TruthStore, pid: &ProjectId) {
    let mut cursor = None;
    let mut seq_offset = 0u64;
    for batch_no in 0..4usize {
        let mut sess = make_session("s-batch");
        sess.project_id = Some(pid.clone());
        let mut events = Vec::new();
        for j in 0..160usize {
            let n = batch_no * 160 + j;
            let mut ev = make_event(
                "claude_code",
                "s-batch",
                &format!("dk-{n}"),
                i64::try_from(n).unwrap(),
                &format!("Batch event #{n} discussing storage engine"),
            );
            ev.occurred_at = Some(10_000 + i64::try_from(n).unwrap());
            events.push(ev);
        }
        seq_offset += 100;
        let next_cur = make_cursor(seq_offset);
        let batch = IngestBatch {
            provider: "claude_code".into(),
            locator: "/logs/batch.jsonl".into(),
            expected_cursor: cursor,
            next_cursor: next_cur.clone(),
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
            truth
                .ingest_batch(&batch, 20_000 + i64::try_from(batch_no).unwrap())
                .unwrap(),
            IngestOutcome::Applied(_)
        ));
        cursor = Some(next_cur);
    }

    let mut sess_extra = make_session("s-extra");
    sess_extra.project_id = Some(pid.clone());
    let mut ev_action_only = make_event("claude_code", "s-extra", "dk-act", 0, "   ");
    ev_action_only.actions = vec![ToolAction {
        kind: "command".into(),
        tool: "cargo".into(),
        target: "unique_action_target_xyz".into(),
        ok: Some(true),
    }];
    let long_body = format!(
        "{}\n{}\n{}",
        "第一段测试文本。".repeat(120),
        "MIDDLE_CHUNK_ANCHOR_9988 ",
        "第三段结束文本。".repeat(120)
    );
    let ev_long = make_event("claude_code", "s-extra", "dk-long", 1, &long_body);
    let extra_batch = IngestBatch {
        provider: "claude_code".into(),
        locator: "/logs/extra.jsonl".into(),
        expected_cursor: None,
        next_cursor: make_cursor(50),
        fingerprint: None,
        parser_version: 1,
        author_rule_version: 1,
        file: None,
        reread: false,
        sessions: vec![sess_extra],
        events: vec![ev_action_only, ev_long],
        issues: Vec::new(),
    };
    assert!(matches!(
        truth.ingest_batch(&extra_batch, 25_000).unwrap(),
        IngestOutcome::Applied(_)
    ));
}

fn seed_superseded_pair(
    truth: &mut TruthStore,
    pid: &ProjectId,
) -> (siltbed_core::ids::MemoryId, siltbed_core::ids::MemoryId) {
    let (m_old, vo, _) = unwrap_written(
        truth
            .remember(&base_project_req(pid.as_str(), "Old", "Old rule"), 30_900)
            .unwrap(),
    );
    approve_head(truth, &m_old, &vo, 31_000);
    let mut r_new = base_project_req(pid.as_str(), "New", "Replacement rule");
    r_new.supersedes_memory_id = Some(m_old.clone());
    let (m_new, vn, _) = unwrap_written(truth.remember(&r_new, 31_100).unwrap());
    let vn_hash: [u8; 32] = truth
        .connection()
        .query_row(
            "SELECT content_hash FROM memory_versions WHERE id = ?1",
            [vn.as_str()],
            |r| r.get::<_, Vec<u8>>(0),
        )
        .unwrap()
        .try_into()
        .unwrap();
    let _ = truth
        .approve(
            &m_new,
            &vn,
            &vn_hash,
            Some(&SupersedeDecision::Apply {
                expected_target_effective_version: Some(vo),
            }),
            None,
            31_200,
        )
        .unwrap();
    (m_old, m_new)
}

#[test]
fn m2b_index_catch_up_batches_over_500_dedupes_and_applies_inclusion_rules() {
    let mut truth = TruthStore::open_in_memory().unwrap();
    let pid = create_proj(&mut truth, "/repo/batch", 1_000);
    let mut idx = IndexStore::open_in_memory(&truth.identity().unwrap()).unwrap();

    seed_over_500_events(&mut truth, &pid);

    let (m_both, v1, _) = unwrap_written(
        truth
            .remember(
                &base_project_req(pid.as_str(), "Eff V1", "Effective body"),
                30_000,
            )
            .unwrap(),
    );
    approve_head(&mut truth, &m_both, &v1, 30_100);
    let mut upd = base_project_req(pid.as_str(), "Prop V2", "Proposed head body");
    upd.memory_id = Some(m_both);
    upd.expected_version = Some(v1.clone());
    let (_, v2, _) = unwrap_written(truth.remember(&upd, 30_200).unwrap());

    let (m_dism, vd1, _) = unwrap_written(
        truth
            .remember(
                &base_project_req(pid.as_str(), "Keep Eff", "Kept body"),
                30_300,
            )
            .unwrap(),
    );
    approve_head(&mut truth, &m_dism, &vd1, 30_400);
    let mut upd_d = base_project_req(pid.as_str(), "Bad Head", "Dismissed head body");
    upd_d.memory_id = Some(m_dism.clone());
    upd_d.expected_version = Some(vd1.clone());
    let (_, vd2, _) = unwrap_written(truth.remember(&upd_d, 30_500).unwrap());
    assert!(matches!(
        truth.dismiss(&m_dism, &vd2, None, 30_600).unwrap(),
        DismissOutcome::Dismissed { .. }
    ));

    let (m_arch, _, _) = unwrap_written(
        truth
            .remember(
                &base_project_req(pid.as_str(), "Arch", "Archived body"),
                30_700,
            )
            .unwrap(),
    );
    let _ = truth
        .archive(
            &ArchiveRequest {
                memory_id: m_arch.clone(),
                actor: siltbed_core::trust::WriteActor::Human,
                expected_version: None,
                reason: "done".into(),
            },
            30_800,
        )
        .unwrap();

    let (m_old, m_new) = seed_superseded_pair(&mut truth, &pid);

    let rep = idx.catch_up(&truth).unwrap();
    assert!(
        rep.batches >= 2,
        "expected multiple 500-row batches: {rep:?}"
    );
    const { assert!(CATCH_UP_BATCH_SIZE == 500) };
    assert_index_equals_fresh_rebuild(&truth, &idx);

    let joined = normalized_index_rows(&idx).join("\n");
    assert!(joined.contains("unique_action_target_xyz"));
    assert!(joined.contains("middle_chunk_anchor_9988"));
    assert!(joined.contains(v1.as_str()));
    assert!(joined.contains(v2.as_str()));
    assert!(joined.contains(vd1.as_str()));
    assert!(!joined.contains(vd2.as_str()));
    assert!(!joined.contains(m_arch.as_str()));
    assert!(!joined.contains(m_old.as_str()));
    assert!(joined.contains(m_new.as_str()));
}

#[test]
fn m2b_index_purge_catch_up_and_checkpoint_truncate_leaves_zero_byte_residue() {
    let tmp = tempfile::tempdir().unwrap();
    let paths = SiltbedPaths::from_root(tmp.path());
    let mut truth = TruthStore::open(&paths.store_db()).unwrap();
    let pid = create_proj(&mut truth, "/repo/scrub", 1_000);
    let (mut idx, _) = IndexStore::open(&paths, &truth.identity().unwrap()).unwrap();

    let zh_secret = "绝密翡翠琥珀凤凰";
    let asc_secret = "XyZ_PurgeIndexResidueToken_77419";
    let mut sess = make_session("s-purge");
    sess.project_id = Some(pid.clone());
    let ev = make_event(
        "claude_code",
        "s-purge",
        "dk-purge",
        0,
        &format!("请记录 {zh_secret} 以及标识符 {asc_secret} 以便验证零残留。"),
    );
    let batch = IngestBatch {
        provider: "claude_code".into(),
        locator: "/logs/purge.jsonl".into(),
        expected_cursor: None,
        next_cursor: make_cursor(10),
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
        truth.ingest_batch(&batch, 1_100).unwrap(),
        IngestOutcome::Applied(_)
    ));

    let mut mem_req = base_project_req(
        pid.as_str(),
        "待删记忆",
        &format!("{zh_secret} {asc_secret}"),
    );
    mem_req.scope = Scope::Project;
    mem_req.lifecycle = Lifecycle::Durable;
    let (mid, _, _) = unwrap_written(truth.remember(&mem_req, 1_200).unwrap());

    idx.catch_up(&truth).unwrap();

    // Before purge, confirm the index directory actually contains the indexed tokens.
    let tok = tokenize(&format!("{zh_secret} {asc_secret}"));
    let idx_dir = tmp.path();
    assert!(
        !scan_index_files_for_needle(idx_dir, asc_secret.to_lowercase().as_bytes()).is_empty(),
        "expected identifier token to appear in index.db/-wal prior to purge"
    );

    // Purge both the session (and its event) and the memory, then catch_up + checkpoint_truncate.
    let ev_id = super::event_id(&truth, "dk-purge");
    assert!(matches!(
        truth.purge(&PurgeTarget::Event(ev_id), 2_000).unwrap(),
        PurgeOutcome::Purged(_)
    ));
    let _ = truth.purge(&PurgeTarget::Memory(mid), 2_001).unwrap();
    idx.catch_up(&truth).unwrap();

    // Verify a concurrent reader blocks WAL truncation (returns Ok(false)), and releasing it allows Ok(true).
    let ro = IndexStore::open_read_only(&paths, &truth.identity().unwrap()).unwrap();
    ro.connection().execute_batch("BEGIN DEFERRED").unwrap();
    let _: i64 = ro
        .connection()
        .query_row("SELECT COUNT(*) FROM docs", [], |r| r.get(0))
        .unwrap();
    assert!(!idx.checkpoint_truncate().unwrap());
    ro.connection().execute_batch("ROLLBACK").unwrap();
    drop(ro);

    assert!(idx.checkpoint_truncate().unwrap());
    drop(idx);

    // Byte-level scan of index.db, index.db-wal, index.db-shm for UTF-8 text, bigrams, and ident tokens.
    let mut needles: Vec<String> = vec![
        zh_secret.to_string(),
        asc_secret.to_string(),
        asc_secret.to_lowercase(),
        "purgeindexresiduetoken".to_string(),
        "77419".to_string(),
    ];
    let pairs = tok
        .into_iter()
        .filter(|token| token.column == FtsColumn::Bi);
    needles.extend(pairs.map(|token| token.term));
    for needle in needles {
        let hits = scan_index_files_for_needle(idx_dir, needle.as_bytes());
        assert!(
            hits.is_empty(),
            "byte residue for {needle:?} found in index files: {hits:?}"
        );
    }
    // Also check the whole tmp dir (including store.db & store.db-wal).
    let store_hits = scan_dir_for_needle(idx_dir, zh_secret.as_bytes());
    assert_eq!(store_hits, Vec::<PathBuf>::new());
}

fn assert_docid_signs(index: &IndexStore) {
    let bad_mems: i64 = index
        .connection()
        .query_row(
            "SELECT COUNT(*) FROM docs WHERE entity = 'memory' AND docid >= 0",
            [],
            |r| r.get(0),
        )
        .unwrap();
    let bad_evs: i64 = index
        .connection()
        .query_row(
            "SELECT COUNT(*) FROM docs WHERE entity = 'event' AND docid <= 0",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(bad_mems, 0, "all memory docs must have negative docid");
    assert_eq!(bad_evs, 0, "all event docs must have positive docid");
}

#[test]
fn m2b_index_docid_signs_enforced_in_catch_up_rebuild_and_check_constraint() {
    let tmp = tempfile::tempdir().unwrap();
    let paths = SiltbedPaths::from_root(tmp.path());
    let (truth, _) = seed_basic_truth(tmp.path());

    let (mut idx, _) = IndexStore::open(&paths, &truth.identity().unwrap()).unwrap();
    idx.catch_up(&truth).unwrap();
    assert_docid_signs(&idx);
    let mem_count: i64 = idx
        .connection()
        .query_row(
            "SELECT COUNT(*) FROM docs WHERE entity = 'memory' AND docid < 0",
            [],
            |r| r.get(0),
        )
        .unwrap();
    let ev_count: i64 = idx
        .connection()
        .query_row(
            "SELECT COUNT(*) FROM docs WHERE entity = 'event' AND docid > 0",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert!(mem_count > 0);
    assert!(ev_count > 0);

    idx.rebuild(&truth).unwrap();
    assert_docid_signs(&idx);

    assert!(
        idx.connection()
            .execute(
                "INSERT INTO docs (docid, entity, entity_id, version_id, chunk_no, char_start, char_end)
                 VALUES (100, 'memory', 'bad-m', 'v1', 0, 0, 5)",
                [],
            )
            .is_err()
    );
    assert!(
        idx.connection()
            .execute(
                "INSERT INTO docs (docid, entity, entity_id, version_id, chunk_no, char_start, char_end)
                 VALUES (-100, 'event', 'bad-e', '', 0, 0, 5)",
                [],
            )
            .is_err()
    );
}

#[cfg(unix)]
#[test]
fn m2b_index_permissions_0600_on_create_rebuild_and_recreate() {
    use std::os::unix::fs::PermissionsExt;

    let tmp = tempfile::tempdir().unwrap();
    let paths = SiltbedPaths::from_root(tmp.path());
    let (truth, _) = seed_basic_truth(tmp.path());
    let epoch = truth.store_epoch().unwrap();
    let idx_path = paths.index_db();

    // 1. Fresh creation -> 0600.
    let (mut idx, outcome) = IndexStore::open(&paths, &truth.identity().unwrap()).unwrap();
    assert_eq!(
        outcome,
        IndexOpenOutcome::Recreated {
            reason: IndexMismatchReason::Missing
        }
    );
    assert_eq!(
        fs::metadata(&idx_path).unwrap().permissions().mode() & 0o777,
        0o600
    );

    // 2. In-place rebuild tightens permissions back to 0600.
    fs::set_permissions(&idx_path, fs::Permissions::from_mode(0o644)).unwrap();
    idx.rebuild(&truth).unwrap();
    assert_eq!(
        fs::metadata(&idx_path).unwrap().permissions().mode() & 0o777,
        0o600
    );

    // 3. Mismatch recreation (store_epoch mismatch) -> 0600.
    drop(idx);
    tamper_meta_i64(&paths, &truth, "store_epoch", epoch + 7);
    fs::set_permissions(&idx_path, fs::Permissions::from_mode(0o644)).unwrap();
    let (mut idx2, outcome2) = IndexStore::open(&paths, &truth.identity().unwrap()).unwrap();
    assert_eq!(
        outcome2,
        IndexOpenOutcome::Recreated {
            reason: IndexMismatchReason::StoreEpochMismatch
        }
    );
    assert_eq!(
        fs::metadata(&idx_path).unwrap().permissions().mode() & 0o777,
        0o600
    );

    // 4. applied_seq ahead recreation inside catch_up -> 0600.
    idx2.catch_up(&truth).unwrap();
    let real_seq = idx2.applied_seq().unwrap();
    idx2.connection()
        .execute(
            "UPDATE index_meta SET value = ?1 WHERE key IN ('applied_seq', 'seen_seq')",
            params![real_seq + 50],
        )
        .unwrap();
    fs::set_permissions(&idx_path, fs::Permissions::from_mode(0o644)).unwrap();
    let rep = idx2.catch_up(&truth).unwrap();
    assert!(rep.rebuilt_from_mismatch);
    assert_eq!(
        fs::metadata(&idx_path).unwrap().permissions().mode() & 0o777,
        0o600
    );
}

#[test]
fn m2b_index_temp_store_memory_on_all_connections() {
    let assert_temp_store_memory = |idx: &IndexStore, label: &str| {
        let mode: i64 = idx
            .connection()
            .pragma_query_value(None, "temp_store", |r| r.get(0))
            .unwrap();
        assert_eq!(mode, 2, "{label}: expected PRAGMA temp_store = 2 (MEMORY)");
    };

    let tmp = tempfile::tempdir().unwrap();
    let paths = SiltbedPaths::from_root(tmp.path());
    let (truth, _) = seed_basic_truth(tmp.path());
    let epoch = truth.store_epoch().unwrap();

    // In-memory handle.
    let mem_idx = IndexStore::open_in_memory(&truth.identity().unwrap()).unwrap();
    assert_temp_store_memory(&mem_idx, "open_in_memory");

    // Fresh file creation.
    let (mut fresh_idx, outcome) = IndexStore::open(&paths, &truth.identity().unwrap()).unwrap();
    assert_eq!(
        outcome,
        IndexOpenOutcome::Recreated {
            reason: IndexMismatchReason::Missing
        }
    );
    assert_temp_store_memory(&fresh_idx, "open_fresh");
    fresh_idx.catch_up(&truth).unwrap();
    drop(fresh_idx);

    // Reopen existing file.
    let (existing_idx, outcome) = IndexStore::open(&paths, &truth.identity().unwrap()).unwrap();
    assert_eq!(outcome, IndexOpenOutcome::Ready);
    assert_temp_store_memory(&existing_idx, "open_existing");
    drop(existing_idx);

    // Read-only handle.
    let ro_idx = IndexStore::open_read_only(&paths, &truth.identity().unwrap()).unwrap();
    assert_temp_store_memory(&ro_idx, "open_read_only");
    drop(ro_idx);

    // Recreated on mismatch.
    tamper_meta_i64(&paths, &truth, "store_epoch", epoch + 3);
    let (mut recreated_idx, outcome) =
        IndexStore::open(&paths, &truth.identity().unwrap()).unwrap();
    assert_eq!(
        outcome,
        IndexOpenOutcome::Recreated {
            reason: IndexMismatchReason::StoreEpochMismatch
        }
    );
    assert_temp_store_memory(&recreated_idx, "open_recreated");

    // Recreated inside catch_up due to applied_seq ahead.
    recreated_idx.catch_up(&truth).unwrap();
    let seq = recreated_idx.applied_seq().unwrap();
    recreated_idx
        .connection()
        .execute(
            "UPDATE index_meta SET value = ?1 WHERE key IN ('applied_seq', 'seen_seq')",
            params![seq + 100],
        )
        .unwrap();
    let rep = recreated_idx.catch_up(&truth).unwrap();
    assert!(rep.rebuilt_from_mismatch);
    assert_temp_store_memory(&recreated_idx, "catch_up_recreated");
}

fn scan_index_files_for_needle(dir: &Path, needle: &[u8]) -> Vec<PathBuf> {
    let mut hits = Vec::new();
    for name in ["index.db", "index.db-wal", "index.db-shm"] {
        let p = dir.join(name);
        if let Ok(bytes) = fs::read(&p)
            && !needle.is_empty()
            && bytes.windows(needle.len()).any(|w| w == needle)
        {
            hits.push(p);
        }
    }
    hits
}

fn insert_bench_events(truth: &TruthStore, range: std::ops::Range<usize>, filler: &str) {
    let conn = truth.connection();
    conn.execute_batch("BEGIN IMMEDIATE").unwrap();
    let mut ins_ev = conn
        .prepare(
            "INSERT INTO events(
                id, provider, dedupe_key, role, author_kind, author_basis,
                origin_kind, text, quoted_spans, actions, vendor_meta,
                content_hash, occurred_at, recorded_at
             ) VALUES (
                ?1, 'claude_code', ?2, 'user', 'human', 'direct',
                'direct', ?3, '[]', '[]', '{}',
                X'01', ?4, ?4
             )",
        )
        .unwrap();
    let mut ins_se = conn
        .prepare(
            "INSERT INTO session_events(
                session_id, event_id, ordinal,
                parser_version, author_rule_version, redactor_version
             ) VALUES ('s-bench', ?1, ?2, 1, 1, 2)",
        )
        .unwrap();
    let mut ins_cl = conn
        .prepare("INSERT INTO change_log(entity, entity_id, op) VALUES ('event', ?1, 'upsert')")
        .unwrap();

    for i in range {
        let id = format!("ev-{i:06}");
        let topic = format!("topic_{:04}", i % 1000);
        let text =
            format!("事件编号 {i} 专题 {topic}：{filler}{filler}{filler} 结尾标记 marker_{i:06}");
        let ts = 1_700_000_000_000_i64 + i64::try_from(i).unwrap() * 10;
        ins_ev.execute(params![id, id, text, ts]).unwrap();
        ins_se
            .execute(params![id, i64::try_from(i).unwrap()])
            .unwrap();
        ins_cl.execute(params![id]).unwrap();
    }
    conn.execute_batch("COMMIT").unwrap();
}

/// Performance benchmark per §3.7:
/// - 100k events (~500 chars each) full rebuild <= 60s (release)
/// - 1k `change_log` rows incremental `catch_up` <= 2s (release)
#[test]
#[ignore = "release performance benchmark: run with `cargo test --release -p siltbed-store m2b_bench_index -- --ignored --nocapture`"]
fn m2b_bench_index_100k_rebuild_and_1k_catch_up() {
    let tmp = tempfile::tempdir().unwrap();
    let paths = SiltbedPaths::from_root(tmp.path());
    let mut truth = TruthStore::open(&paths.store_db()).unwrap();
    let pid = create_proj(&mut truth, "/repo/bench-idx", 1_000);
    truth
        .connection()
        .execute(
            "INSERT INTO sessions(id, provider, native_session_id, project_id, started_at, last_event_at)
             VALUES ('s-bench', 'claude_code', 'ns-bench', ?1, 1000, 1000)",
            params![pid.as_str()],
        )
        .unwrap();

    let filler = "数据库索引性能与事务一致性验证文档片段 SQLite 3.51.3 WAL checkpoint_truncate camelCase_ident /crates/siltbed-store/src/index.rs ";
    let seed_start = Instant::now();
    insert_bench_events(&truth, 0..100_000, filler);
    eprintln!("Seeded 100k events in {:?}", seed_start.elapsed());

    let (mut idx, _) = IndexStore::open(&paths, &truth.identity().unwrap()).unwrap();

    let t_rebuild = Instant::now();
    let rep = idx.rebuild(&truth).unwrap();
    let rebuild_dur = t_rebuild.elapsed();
    eprintln!(
        "100k full rebuild: {:?} (events={}, docs={}, applied_seq={})",
        rebuild_dur, rep.events_indexed, rep.docs_written, rep.applied_seq
    );
    assert_eq!(rep.events_indexed, 100_000);
    assert!(
        rebuild_dur.as_secs_f64() <= 60.0,
        "100k rebuild exceeded 60s budget: {rebuild_dur:?}"
    );

    // Measure quick_check(1) vs integrity_check(1) on the 100k-event index (after dropping cache).
    assert!(idx.checkpoint_truncate().unwrap());
    let _ = idx.connection().execute_batch("PRAGMA shrink_memory;");
    let quick_started = Instant::now();
    let qc: String = idx
        .connection()
        .query_row("PRAGMA quick_check(1)", [], |r| r.get(0))
        .unwrap();
    let qc_dur = quick_started.elapsed();
    assert_eq!(qc, "ok");

    let _ = idx.connection().execute_batch("PRAGMA shrink_memory;");
    let integrity_started = Instant::now();
    let ic: String = idx
        .connection()
        .query_row("PRAGMA integrity_check(1)", [], |r| r.get(0))
        .unwrap();
    let ic_dur = integrity_started.elapsed();
    assert_eq!(ic, "ok");
    eprintln!("100k index check: quick_check(1)={qc_dur:?}, integrity_check(1)={ic_dur:?}");

    insert_bench_events(&truth, 100_000..101_000, filler);
    let t_catchup = Instant::now();
    let cu = idx.catch_up(&truth).unwrap();
    let catchup_dur = t_catchup.elapsed();
    eprintln!(
        "1k incremental catch_up: {:?} (batches={}, entities={}, docs={})",
        catchup_dur, cu.batches, cu.entities_processed, cu.docs_written
    );
    assert_eq!(cu.entities_processed, 1_000);
    assert_eq!(cu.batches, 2);
    assert!(
        catchup_dur.as_secs_f64() <= 2.0,
        "1k catch_up exceeded 2s budget: {catchup_dur:?}"
    );
}

#[test]
fn m2b_index_catch_up_commits_early_at_8_mib_and_keeps_applied_seq_consistent() {
    let mut truth = TruthStore::open_in_memory().unwrap();
    let pid = create_proj(&mut truth, "/repo/batch-bytes", 1_000);

    // Insert 12 events of ~900 KiB each (~10.8 MiB total text, far below 500 change_log rows).
    let block = "batch_cap_token_alpha ".repeat(40_960); // ~901 KiB
    let mut event_ids = Vec::new();
    for i in 0..12usize {
        let mut sess = make_session("s-big");
        sess.project_id = Some(pid.clone());
        let text = format!("unique_batch_marker_{i:02} {block}");
        let dk = format!("dk-big-{i:02}");
        let ev = make_event(
            "claude_code",
            "s-big",
            &dk,
            i64::try_from(i).unwrap(),
            &text,
        );
        let batch = IngestBatch {
            provider: "claude_code".into(),
            locator: format!("/logs/big-{i:02}.jsonl"),
            expected_cursor: None,
            next_cursor: make_cursor(10),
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
            truth
                .ingest_batch(&batch, 10_000 + i64::try_from(i).unwrap())
                .unwrap(),
            IngestOutcome::Applied(_)
        ));
        let eid: String = truth
            .connection()
            .query_row(
                "SELECT id FROM events WHERE provider = 'claude_code' AND dedupe_key = ?1",
                [&dk],
                |r| r.get(0),
            )
            .unwrap();
        event_ids.push(eid);
    }

    let target_seq = truth.max_change_seq().unwrap();
    assert_eq!(target_seq, 12);

    // Run only batch 1: must stop early around 8 MiB and commit a consistent prefix.
    let mut idx = IndexStore::open_in_memory(&truth.identity().unwrap()).unwrap();
    let partial = idx.catch_up_max_batches(&truth, 1).unwrap();
    assert_eq!(partial.batches, 1);
    assert!(
        partial.final_seq > 0 && partial.final_seq < target_seq,
        "expected early commit before all 12 events: {partial:?}"
    );
    assert_eq!(idx.applied_seq().unwrap(), partial.final_seq);

    // Every entity with seq <= final_seq is already indexed; none strictly after it are present.
    let indexed_count = usize::try_from(partial.final_seq).unwrap();
    for (i, eid) in event_ids.iter().enumerate() {
        let count: i64 = idx
            .connection()
            .query_row(
                "SELECT COUNT(*) FROM docs WHERE entity = 'event' AND entity_id = ?1",
                [eid],
                |r| r.get(0),
            )
            .unwrap();
        if i < indexed_count {
            assert!(count > 0, "event {i} (<= applied_seq) must be indexed");
        } else {
            assert_eq!(
                count, 0,
                "event {i} (> applied_seq) must not be indexed yet"
            );
        }
    }

    // Finishing catch_up completes the remaining batches and matches a fresh rebuild row-for-row.
    let rest = idx.catch_up(&truth).unwrap();
    assert!(rest.batches >= 1);
    assert_eq!(rest.final_seq, target_seq);
    assert_index_equals_fresh_rebuild(&truth, &idx);
}
