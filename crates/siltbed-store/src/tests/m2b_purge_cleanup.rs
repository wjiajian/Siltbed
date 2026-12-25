//! End-to-end hard-delete cleanup (`finish_purge`), full-root zero-byte residue scan
//! (UTF-8 plaintext, CJK bigrams, identifier terms), real and injected per-step fault
//! recovery, quarantine reporting, and 100k-event project purge lock-time measurement
//! (§3.10, §3.11, §4 M2b).

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::time::Instant;

use rusqlite::{Connection, OpenFlags};
use siltbed_core::ids::{EventId, ProjectId};
use siltbed_core::paths::SiltbedPaths;

use super::m2a_ingest::{
    ingest_by_session, make_cursor, make_event, make_session, unwrap_resolved,
};
use super::{approve_head, base_project_req, unwrap_written};
use crate::maintenance::{CleanupStep, finish_purge_failing_at};
use crate::{
    BackupOutcome, CleanupStepStatus, IndexStore, IngestBatch, ProjectIdentity, PurgeOutcome,
    PurgeTarget, RetainedMemoryReason, TruthStore, count_events_sharing_text, create_backup,
    finish_purge, list_backups, restore_backup,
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

/// Recursively scan every regular file under `root` (optionally skipping `quarantine/`)
/// and return relative paths of files whose raw bytes contain `needle`.
fn find_byte_residue_under(root: &Path, needle: &[u8], skip_quarantine: bool) -> Vec<PathBuf> {
    let mut hits = Vec::new();
    scan_dir_recursive(root, root, needle, skip_quarantine, &mut hits);
    hits.sort();
    hits
}

fn scan_dir_recursive(
    root: &Path,
    cur: &Path,
    needle: &[u8],
    skip_quarantine: bool,
    hits: &mut Vec<PathBuf>,
) {
    let Ok(rd) = fs::read_dir(cur) else {
        return;
    };
    for entry in rd {
        let entry = entry.unwrap();
        let path = entry.path();
        if skip_quarantine && cur == root && entry.file_name() == "quarantine" {
            continue;
        }
        let meta = fs::symlink_metadata(&path).unwrap();
        if meta.file_type().is_dir() {
            scan_dir_recursive(root, &path, needle, skip_quarantine, hits);
        } else if meta.file_type().is_file() {
            let bytes = fs::read(&path).unwrap();
            if !needle.is_empty() && bytes.windows(needle.len()).any(|w| w == needle) {
                hits.push(path.strip_prefix(root).unwrap().to_path_buf());
            }
        }
    }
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

struct ResidueFixture {
    m_ret: siltbed_core::ids::MemoryId,
    old_bak1_name: String,
    old_bak2_name: String,
    orphan_tmp: String,
}

fn setup_residue_fixture(
    truth: &mut TruthStore,
    index: &mut IndexStore,
    paths: &SiltbedPaths,
    pid: &ProjectId,
    purged_text: &str,
    retained_body: &str,
    surviving_text: &str,
) -> ResidueFixture {
    let mut s_del = make_session("s-del");
    s_del.project_id = Some(pid.clone());
    s_del.title = Some("标题含 幽篁秘钥零残留测试词".into());
    let mut ev_del = make_event("claude_code", "s-del", "dk-del-1", 0, purged_text);
    ev_del.occurred_at = Some(9_500);

    let mut s_keep = make_session("s-keep");
    s_keep.project_id = Some(pid.clone());
    let mut ev_keep = make_event("claude_code", "s-keep", "dk-keep-1", 0, surviving_text);
    ev_keep.occurred_at = Some(9_600);

    let batch = IngestBatch {
        provider: "claude_code".into(),
        locator: "/logs/residue.jsonl".into(),
        expected_cursor: None,
        next_cursor: make_cursor(512),
        fingerprint: None,
        parser_version: 1,
        author_rule_version: 1,
        file: None,
        reread: false,
        sessions: vec![s_del, s_keep],
        events: vec![ev_del, ev_keep],
        issues: Vec::new(),
    };
    ingest_by_session(truth, &batch, 9_700);

    let mut r_verb = base_project_req(pid.as_str(), "Verbatim rule", purged_text);
    r_verb.native_session_id = Some("s-del".into());
    r_verb.quote = Some(purged_text.into());
    let (_, _v_verb, _) = unwrap_written(truth.remember(&r_verb, 10_000).unwrap());
    assert_eq!(
        super::m2a_boundaries::drain_verify(truth, 10_050).promoted,
        1
    );

    let mut r_retained = base_project_req(pid.as_str(), "Approved rule", retained_body);
    r_retained.native_session_id = Some("s-del".into());
    r_retained.quote = Some(purged_text.into());
    let (m_ret, v_ret, _) = unwrap_written(truth.remember(&r_retained, 10_100).unwrap());
    approve_head(truth, &m_ret, &v_ret, 10_150);
    assert_eq!(
        truth
            .verify_written_version(&v_ret, 10_160)
            .unwrap()
            .unwrap()
            .matched_not_promoted,
        1
    );

    index.catch_up(truth).unwrap();
    assert!(index.checkpoint_truncate().unwrap());

    let BackupOutcome::Created(old_bak1) = create_backup(truth, paths, 1_700_000_100_001).unwrap()
    else {
        panic!("expected backup 1");
    };
    let BackupOutcome::Created(old_bak2) = create_backup(truth, paths, 1_700_000_100_002).unwrap()
    else {
        panic!("expected backup 2");
    };
    let orphan_tmp = ".store-1700000100003-0123456789abcdef0123456789abcdef.db.tmp".to_string();
    fs::write(
        paths.backups_dir().join(&orphan_tmp),
        purged_text.as_bytes(),
    )
    .unwrap();

    ResidueFixture {
        m_ret,
        old_bak1_name: old_bak1.file_name,
        old_bak2_name: old_bak2.file_name,
        orphan_tmp,
    }
}

/// Those of `needles` that some file below `root` contains.
fn found_under<'a>(root: &Path, needles: &[&'a str]) -> Vec<&'a str> {
    let is_found =
        |needle: &&str| !find_byte_residue_under(root, needle.as_bytes(), false).is_empty();
    needles.iter().copied().filter(is_found).collect()
}

#[test]
fn m2b_finish_purge_real_pipeline_leaves_zero_byte_residue_across_all_root_files() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("siltbed_home");
    let paths = SiltbedPaths::from_root(&root);
    let mut truth = TruthStore::open_or_init(&paths).unwrap();
    let pid = create_proj(&mut truth, "/repo/zero-residue", 1_000);
    let (mut index, _) = IndexStore::open(&paths, &truth.identity().unwrap()).unwrap();

    let purged_text =
        "记住，以后禁止泄露 幽篁秘钥零残留测试词 xylophone_ephemeral_token_987654 版本 98.76.543。";
    let retained_body = "SAFE_RETAINED_HUMAN_APPROVED_SUMMARY_554433";
    let surviving_text = "KEEP_SURVIVING_EVENT_PLAINTEXT_112233";

    let fx = setup_residue_fixture(
        &mut truth,
        &mut index,
        &paths,
        &pid,
        purged_text,
        retained_body,
        surviving_text,
    );

    let needles: &[&str] = &[
        purged_text,
        "xylophone_ephemeral_token_987654",
        "xylophone",
        "ephemeral",
        "987654",
        "98.76.543",
        "幽篁秘钥零残留测试词",
        "幽篁",
        "篁秘",
        "秘钥",
        "钥零",
        "零残",
        "残留",
    ];
    assert_eq!(found_under(&root, needles), needles);
    assert!(
        find_byte_residue_under(&root, "幽篁".as_bytes(), false)
            .iter()
            .any(|p| p == Path::new("index.db")),
        "positive control failed: bigram should appear in index.db before purge"
    );

    // A restore that was interrupted before the purge left its copy in the root.
    let restore_tmp = ".store-restore-0123456789abcdef0123456789abcdef.db.tmp";
    fs::copy(
        paths.backups_dir().join(&fx.old_bak2_name),
        root.join(restore_tmp),
    )
    .unwrap();

    let s_del_id = siltbed_core::ingest::derive_session_id("claude_code", "s-del");
    let PurgeOutcome::Purged(purge_report) = truth
        .purge(&PurgeTarget::Session(s_del_id), 1_700_000_100_500)
        .unwrap()
    else {
        panic!("expected Purged");
    };
    assert_eq!(purge_report.sessions_deleted, 1);
    assert_eq!(purge_report.events_deleted, 1);
    assert_eq!(purge_report.memories_deleted, 1);
    assert_eq!(purge_report.retained_memories.len(), 1);
    assert_eq!(purge_report.retained_memories[0].memory_id, fx.m_ret);
    assert_eq!(
        purge_report.retained_memories[0].reason,
        RetainedMemoryReason::HumanConfirmedCopy
    );
    assert_eq!(
        truth.purge_cleanup_pending().unwrap(),
        Some(1_700_000_100_500)
    );

    let cleanup =
        finish_purge(&mut truth, &mut index, &mut None, &paths, 1_700_000_101_000).unwrap();
    assert!(cleanup.complete, "expected complete cleanup: {cleanup:?}");
    assert_eq!(cleanup.index_caught_up, CleanupStepStatus::Done);
    assert_eq!(cleanup.truth_wal_truncated, CleanupStepStatus::Done);
    assert_eq!(cleanup.index_wal_truncated, CleanupStepStatus::Done);
    assert_eq!(cleanup.new_backup, CleanupStepStatus::Done);
    assert_eq!(cleanup.old_backups_removed, CleanupStepStatus::Done);
    assert_eq!(cleanup.pending_flag_cleared, CleanupStepStatus::Done);
    assert_eq!(cleanup.undeleted_backups, Vec::<String>::new());
    assert_eq!(cleanup.quarantine_entries, Vec::<PathBuf>::new());
    assert!(cleanup.deleted_backups.contains(&fx.old_bak1_name));
    assert!(cleanup.deleted_backups.contains(&fx.old_bak2_name));
    assert!(cleanup.deleted_backups.contains(&fx.orphan_tmp));
    assert!(cleanup.deleted_backups.contains(&restore_tmp.to_string()));
    assert_eq!(truth.purge_cleanup_pending().unwrap(), None);
    // Restoring this backup later must not start a cleanup that deletes the others.
    let replacement = TruthStore::open_read_only(cleanup.new_backup_path.as_ref().unwrap());
    assert_eq!(replacement.unwrap().purge_cleanup_pending().unwrap(), None);

    let backups_after = list_backups(&paths).unwrap();
    assert_eq!(backups_after.len(), 1);
    assert_eq!(Some(backups_after[0].path.clone()), cleanup.new_backup_path);

    assert_eq!(found_under(&root, needles), [""; 0]);
    assert_ne!(
        find_byte_residue_under(&root, retained_body.as_bytes(), false),
        Vec::<PathBuf>::new()
    );
    assert_ne!(
        find_byte_residue_under(&root, surviving_text.as_bytes(), false),
        Vec::<PathBuf>::new()
    );
}

#[test]
fn m2b_finish_purge_real_fault_readonly_backups_and_ro_index_retry() {
    let tmp = tempfile::tempdir().unwrap();
    let paths = SiltbedPaths::from_root(tmp.path().join("sb"));
    let mut truth = TruthStore::open_or_init(&paths).unwrap();
    let pid = create_proj(&mut truth, "/repo/real-faults-1", 1_000);
    let (m1, _, _) = unwrap_written(
        truth
            .remember(&base_project_req(pid.as_str(), "R1", "Body 1"), 1_100)
            .unwrap(),
    );
    let (m2, _, _) = unwrap_written(
        truth
            .remember(&base_project_req(pid.as_str(), "R2", "Body 2"), 1_200)
            .unwrap(),
    );

    let (mut index, _) = IndexStore::open(&paths, &truth.identity().unwrap()).unwrap();
    index.catch_up(&truth).unwrap();
    let BackupOutcome::Created(old_bak) = create_backup(&truth, &paths, 1_700_000_200_000).unwrap()
    else {
        panic!("expected backup");
    };

    // Real fault 1: read-only backups/ dir -> new backup fails, old backup MUST NOT be deleted.
    assert!(matches!(
        truth.purge(&PurgeTarget::Memory(m1), 2_000).unwrap(),
        PurgeOutcome::Purged(_)
    ));
    {
        let _guard = ModeGuard::set(&paths.backups_dir(), 0o500, 0o700);
        let rep =
            finish_purge(&mut truth, &mut index, &mut None, &paths, 1_700_000_200_100).unwrap();
        assert!(!rep.complete);
        assert_eq!(rep.index_caught_up, CleanupStepStatus::Done);
        assert_eq!(rep.truth_wal_truncated, CleanupStepStatus::Done);
        assert_eq!(rep.index_wal_truncated, CleanupStepStatus::Done);
        assert!(matches!(rep.new_backup, CleanupStepStatus::Failed { .. }));
        assert_eq!(
            rep.old_backups_removed,
            CleanupStepStatus::Skipped {
                reason: "new_backup_not_created"
            }
        );
        assert!(old_bak.path.is_file());
        assert_eq!(truth.purge_cleanup_pending().unwrap(), Some(2_000));
    }
    let rep_ok =
        finish_purge(&mut truth, &mut index, &mut None, &paths, 1_700_000_200_200).unwrap();
    assert!(rep_ok.complete);
    assert!(!old_bak.path.exists());
    assert_eq!(truth.purge_cleanup_pending().unwrap(), None);

    // Real fault 2: read-only IndexStore fails index catch_up & index WAL truncate.
    assert!(matches!(
        truth.purge(&PurgeTarget::Memory(m2), 2_300).unwrap(),
        PurgeOutcome::Purged(_)
    ));
    let mut ro_index = IndexStore::open_read_only(&paths, &truth.identity().unwrap()).unwrap();
    let rep_ro = finish_purge(
        &mut truth,
        &mut ro_index,
        &mut None,
        &paths,
        1_700_000_200_700,
    )
    .unwrap();
    assert!(!rep_ro.complete);
    assert_eq!(
        rep_ro.index_caught_up,
        CleanupStepStatus::Failed {
            reason: "index_read_only"
        }
    );
    assert_eq!(
        rep_ro.index_wal_truncated,
        CleanupStepStatus::Failed {
            reason: "index_read_only"
        }
    );
    assert_eq!(rep_ro.truth_wal_truncated, CleanupStepStatus::Done);
    assert_eq!(truth.purge_cleanup_pending().unwrap(), Some(2_300));
    drop(ro_index);

    let rep2 = finish_purge(&mut truth, &mut index, &mut None, &paths, 1_700_000_200_800).unwrap();
    assert!(rep2.complete);
    assert_eq!(truth.purge_cleanup_pending().unwrap(), None);
}

#[test]
fn m2b_finish_purge_is_not_done_while_an_old_backup_is_left() {
    let tmp = tempfile::tempdir().unwrap();
    let paths = SiltbedPaths::from_root(tmp.path().join("sb"));
    let mut truth = TruthStore::open_or_init(&paths).unwrap();
    let project = create_proj(&mut truth, "/repo/old-backups", 1_000);
    let req = base_project_req(project.as_str(), "Rule", "Body");
    let (memory, _, _) = unwrap_written(truth.remember(&req, 1_100).unwrap());
    let (mut index, _) = IndexStore::open(&paths, &truth.identity().unwrap()).unwrap();
    let back_up = |truth: &TruthStore, now_ms| match create_backup(truth, &paths, now_ms).unwrap() {
        BackupOutcome::Created(info) => info,
        BackupOutcome::SourceCorrupt => panic!("expected a backup"),
    };
    let before = back_up(&truth, 1_700_000_300_000);
    truth.purge(&PurgeTarget::Memory(memory), 2_000).unwrap();

    // An ordinary backup says as well that there is something to clean up.
    let between = back_up(&truth, 1_700_000_300_001);
    let copy = TruthStore::open_read_only(&between.path).unwrap();
    assert_eq!(copy.purge_cleanup_pending().unwrap(), Some(2_000));
    drop(copy);
    // Whoever restores it gets to know, because the next cleanup deletes all other backups.
    let elsewhere = SiltbedPaths::from_root(tmp.path().join("elsewhere"));
    for (backup, pending) in [(&before, None), (&between, Some(2_000))] {
        let report = restore_backup(&elsewhere, &backup.path, 1_700_000_300_001).unwrap();
        assert_eq!(report.purge_cleanup_pending, pending);
    }

    #[cfg(target_os = "macos")]
    {
        let set_flag = |flag: &str| {
            let mut chflags = std::process::Command::new("/usr/bin/chflags");
            assert!(
                chflags
                    .arg(flag)
                    .arg(&before.path)
                    .status()
                    .unwrap()
                    .success()
            );
        };
        set_flag("uchg");
        let report =
            finish_purge(&mut truth, &mut index, &mut None, &paths, 1_700_000_300_002).unwrap();
        set_flag("nouchg");
        assert!(!report.complete);
        let reason = "backup_delete_failed";
        assert_eq!(
            report.old_backups_removed,
            CleanupStepStatus::Failed { reason }
        );
        assert_eq!(report.undeleted_backups, [before.file_name.as_str()]);
        assert_eq!(report.deleted_backups, [between.file_name.as_str()]);
        assert_eq!(truth.purge_cleanup_pending().unwrap(), Some(2_000));
    }

    let report =
        finish_purge(&mut truth, &mut index, &mut None, &paths, 1_700_000_300_003).unwrap();
    assert!(report.complete);
    assert!(!before.path.exists() && !between.path.exists());
}

#[test]
fn m2b_finish_purge_real_fault_wal_readers_blocking_truth_and_index() {
    let tmp = tempfile::tempdir().unwrap();
    let paths = SiltbedPaths::from_root(tmp.path().join("sb"));
    let mut truth = TruthStore::open_or_init(&paths).unwrap();
    let pid = create_proj(&mut truth, "/repo/real-faults-2", 1_000);
    let (m1, _, _) = unwrap_written(
        truth
            .remember(&base_project_req(pid.as_str(), "R1", "Body 1"), 1_100)
            .unwrap(),
    );
    let (m2, _, _) = unwrap_written(
        truth
            .remember(&base_project_req(pid.as_str(), "R2", "Body 2"), 1_200)
            .unwrap(),
    );

    let (mut index, _) = IndexStore::open(&paths, &truth.identity().unwrap()).unwrap();
    index.catch_up(&truth).unwrap();

    // Real fault: reader holding pre-purge snapshot on store.db blocks truth WAL truncation.
    {
        let truth_reader = Connection::open_with_flags(
            paths.store_db(),
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )
        .unwrap();
        truth_reader.execute_batch("BEGIN DEFERRED").unwrap();
        let _: i64 = truth_reader
            .query_row("SELECT count(*) FROM memories", [], |r| r.get(0))
            .unwrap();

        let PurgeOutcome::Purged(p_rep) = truth.purge(&PurgeTarget::Memory(m1), 2_100).unwrap()
        else {
            panic!("expected Purged");
        };
        assert!(!p_rep.wal_truncated);

        let rep =
            finish_purge(&mut truth, &mut index, &mut None, &paths, 1_700_000_200_300).unwrap();
        assert!(!rep.complete);
        assert_eq!(rep.index_caught_up, CleanupStepStatus::Done);
        assert_eq!(
            rep.truth_wal_truncated,
            CleanupStepStatus::Failed {
                reason: "wal_checkpoint_busy"
            }
        );
        assert_eq!(rep.index_wal_truncated, CleanupStepStatus::Done);
        assert_eq!(rep.new_backup, CleanupStepStatus::Done);
        assert_eq!(rep.old_backups_removed, CleanupStepStatus::Done);
        assert_eq!(truth.purge_cleanup_pending().unwrap(), Some(2_100));
    }
    let rep1 = finish_purge(&mut truth, &mut index, &mut None, &paths, 1_700_000_200_400).unwrap();
    assert!(rep1.complete);
    assert_eq!(truth.purge_cleanup_pending().unwrap(), None);

    // Real fault: reader holding snapshot on index.db blocks index WAL truncation.
    assert!(matches!(
        truth.purge(&PurgeTarget::Memory(m2), 2_200).unwrap(),
        PurgeOutcome::Purged(_)
    ));
    {
        let idx_reader = Connection::open_with_flags(
            paths.index_db(),
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )
        .unwrap();
        idx_reader.execute_batch("BEGIN DEFERRED").unwrap();
        let _: i64 = idx_reader
            .query_row("SELECT count(*) FROM docs", [], |r| r.get(0))
            .unwrap();

        let rep =
            finish_purge(&mut truth, &mut index, &mut None, &paths, 1_700_000_200_500).unwrap();
        assert!(!rep.complete);
        assert_eq!(rep.index_caught_up, CleanupStepStatus::Done);
        assert_eq!(rep.truth_wal_truncated, CleanupStepStatus::Done);
        assert_eq!(
            rep.index_wal_truncated,
            CleanupStepStatus::Failed {
                reason: "wal_checkpoint_busy"
            }
        );
        assert_eq!(truth.purge_cleanup_pending().unwrap(), Some(2_200));
    }
    let rep2 = finish_purge(&mut truth, &mut index, &mut None, &paths, 1_700_000_200_600).unwrap();
    assert!(rep2.complete);
    assert_eq!(truth.purge_cleanup_pending().unwrap(), None);
}

fn assert_fault_report(
    fault: CleanupStep,
    rep: &crate::PurgeCleanupReport,
    old_bak: &crate::BackupInfo,
) {
    match fault {
        CleanupStep::IndexCatchUp => {
            assert!(matches!(
                rep.index_caught_up,
                CleanupStepStatus::Failed { .. }
            ));
            assert_eq!(rep.truth_wal_truncated, CleanupStepStatus::Done);
            assert_eq!(rep.new_backup, CleanupStepStatus::Done);
        }
        CleanupStep::TruthWalTruncate => {
            assert_eq!(rep.index_caught_up, CleanupStepStatus::Done);
            assert!(matches!(
                rep.truth_wal_truncated,
                CleanupStepStatus::Failed { .. }
            ));
            assert_eq!(rep.index_wal_truncated, CleanupStepStatus::Done);
        }
        CleanupStep::IndexWalTruncate => {
            assert_eq!(rep.index_caught_up, CleanupStepStatus::Done);
            assert_eq!(rep.truth_wal_truncated, CleanupStepStatus::Done);
            assert!(matches!(
                rep.index_wal_truncated,
                CleanupStepStatus::Failed { .. }
            ));
        }
        CleanupStep::VectorsClean => {
            assert_eq!(rep.index_caught_up, CleanupStepStatus::Done);
            assert_eq!(rep.truth_wal_truncated, CleanupStepStatus::Done);
            assert_eq!(rep.index_wal_truncated, CleanupStepStatus::Done);
            assert!(matches!(
                rep.vectors_cleaned,
                CleanupStepStatus::Failed { .. }
            ));
        }
        CleanupStep::NewBackup => {
            assert!(matches!(rep.new_backup, CleanupStepStatus::Failed { .. }));
            assert_eq!(
                rep.old_backups_removed,
                CleanupStepStatus::Skipped {
                    reason: "new_backup_not_created"
                }
            );
            assert!(old_bak.path.is_file());
        }
        CleanupStep::DeleteOldBackups => {
            assert_eq!(rep.new_backup, CleanupStepStatus::Done);
            assert!(matches!(
                rep.old_backups_removed,
                CleanupStepStatus::Failed { .. }
            ));
            assert_eq!(rep.undeleted_backups, vec![old_bak.file_name.clone()]);
        }
        CleanupStep::ClearPendingFlag => {
            assert_eq!(rep.index_caught_up, CleanupStepStatus::Done);
            assert_eq!(rep.old_backups_removed, CleanupStepStatus::Done);
            assert!(matches!(
                rep.pending_flag_cleared,
                CleanupStepStatus::Failed { .. }
            ));
        }
    }
}

#[test]
fn m2b_finish_purge_every_step_fault_matrix_and_retry() {
    let faults = [
        CleanupStep::IndexCatchUp,
        CleanupStep::TruthWalTruncate,
        CleanupStep::IndexWalTruncate,
        CleanupStep::VectorsClean,
        CleanupStep::NewBackup,
        CleanupStep::DeleteOldBackups,
        CleanupStep::ClearPendingFlag,
    ];

    for (idx_case, fault) in faults.into_iter().enumerate() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = SiltbedPaths::from_root(tmp.path().join("sb"));
        let mut truth = TruthStore::open_or_init(&paths).unwrap();
        let pid = create_proj(&mut truth, "/repo/matrix", 1_000);
        let (mid, _, _) = unwrap_written(
            truth
                .remember(&base_project_req(pid.as_str(), "M", "Body"), 1_100)
                .unwrap(),
        );
        let (mut index, _) = IndexStore::open(&paths, &truth.identity().unwrap()).unwrap();
        index.catch_up(&truth).unwrap();
        let BackupOutcome::Created(old_bak) =
            create_backup(&truth, &paths, 1_700_000_300_000).unwrap()
        else {
            panic!("expected old backup");
        };

        let purge_ts = 5_000 + i64::try_from(idx_case).unwrap();
        assert!(matches!(
            truth.purge(&PurgeTarget::Memory(mid), purge_ts).unwrap(),
            PurgeOutcome::Purged(_)
        ));

        let rep = finish_purge_failing_at(
            Some(fault),
            &mut truth,
            &mut index,
            &mut None,
            &paths,
            1_700_000_300_100,
        )
        .unwrap();
        assert!(!rep.complete, "fault {fault:?} must not report complete");
        assert_eq!(
            truth.purge_cleanup_pending().unwrap(),
            Some(purge_ts),
            "fault {fault:?} must keep meta.purge_cleanup_pending"
        );
        assert_fault_report(fault, &rep, &old_bak);

        let retry =
            finish_purge(&mut truth, &mut index, &mut None, &paths, 1_700_000_300_200).unwrap();
        assert!(retry.complete, "retry after {fault:?} must complete");
        assert_eq!(truth.purge_cleanup_pending().unwrap(), None);
        assert!(!old_bak.path.exists());
    }
}

#[test]
fn m2b_finish_purge_reports_quarantine_entries_without_auto_deleting_them() {
    let tmp = tempfile::tempdir().unwrap();
    let paths = SiltbedPaths::from_root(tmp.path().join("sb"));

    // Create an initial store and quarantine it so quarantine/ holds an old database.
    let old_store = TruthStore::open_or_init(&paths).unwrap();
    drop(old_store);
    let qdir = TruthStore::quarantine(&paths, 1_700_000_400_000).unwrap();

    // Explicitly initialize a fresh store, purge one memory, and run finish_purge.
    let mut truth = TruthStore::init_new(&paths).unwrap();
    let pid = create_proj(&mut truth, "/repo/q-report", 1_000);
    let (mid, _, _) = unwrap_written(
        truth
            .remember(&base_project_req(pid.as_str(), "Q", "Body"), 1_100)
            .unwrap(),
    );
    let (mut index, _) = IndexStore::open(&paths, &truth.identity().unwrap()).unwrap();
    index.catch_up(&truth).unwrap();

    assert!(matches!(
        truth.purge(&PurgeTarget::Memory(mid), 2_000).unwrap(),
        PurgeOutcome::Purged(_)
    ));
    let cleanup =
        finish_purge(&mut truth, &mut index, &mut None, &paths, 1_700_000_401_000).unwrap();
    assert!(cleanup.complete);
    assert_eq!(cleanup.quarantine_entries, vec![qdir.clone()]);
    assert!(
        qdir.is_dir(),
        "quarantine entries must never be auto-deleted"
    );
    assert!(qdir.join("store.db").is_file());
}

fn seed_bench_100k_events(
    store: &mut TruthStore,
    p_del: &ProjectId,
    p_keep: &ProjectId,
    sessions: usize,
    events_per_session: usize,
) {
    let tx = store.write_tx().unwrap();
    let mut ins_sess = tx
        .prepare(
            "INSERT INTO sessions(id, provider, native_session_id, project_id, title, started_at, last_event_at)
             VALUES (?1, 'claude_code', ?2, ?3, ?4, 1000, 2000)",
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
                X'0102030405060708090a0b0c0d0e0f101112131415161718191a1b1c1d1e1f20',
                ?4, 2000
             )",
        )
        .unwrap();
    let mut ins_se = tx
        .prepare(
            "INSERT INTO session_events(
                session_id, event_id, ordinal,
                parser_version, author_rule_version, redactor_version
             ) VALUES (?1, ?2, ?3, 1, 1, 2)",
        )
        .unwrap();

    let filler = "a".repeat(300);
    for s in 0..sessions {
        let sid = format!("bench-sess-{s:04}");
        let nsid = format!("ns-{s:04}");
        ins_sess
            .execute(rusqlite::params![
                sid,
                nsid,
                p_del.as_str(),
                format!("title-{s}")
            ])
            .unwrap();
        for j in 0..events_per_session {
            let idx = s * events_per_session + j;
            let eid = format!("bench-ev-{idx:06}");
            let dk = format!("bench-dk-{idx:06}");
            let text = format!("bench event {idx:06} in session {s:04}: {filler}");
            let ts = 1_700_000_000_000i64 + i64::try_from(idx).unwrap();
            ins_ev
                .execute(rusqlite::params![eid, dk, text, ts])
                .unwrap();
            ins_se
                .execute(rusqlite::params![sid, eid, i64::try_from(j).unwrap()])
                .unwrap();
        }
    }

    ins_sess
        .execute(rusqlite::params![
            "keep-sess",
            "ns-keep",
            p_keep.as_str(),
            "keep"
        ])
        .unwrap();
    for k in 0..10i64 {
        let eid = format!("keep-ev-{k}");
        ins_ev
            .execute(rusqlite::params![
                eid,
                format!("keep-dk-{k}"),
                format!("keep event {k}"),
                1_700_000_999_000 + k
            ])
            .unwrap();
        ins_se
            .execute(rusqlite::params!["keep-sess", eid, k])
            .unwrap();
    }
    drop(ins_se);
    drop(ins_ev);
    drop(ins_sess);
    tx.commit().unwrap();
}

#[test]
#[ignore = "manual release benchmark for §4 M2b 100k-event project purge lock-time measurement"]
fn m2b_bench_purge_100k_events_project_lock_time() {
    const TOTAL_EVENTS: usize = 100_000;
    const SESSIONS: usize = 200;
    const EVENTS_PER_SESSION: usize = TOTAL_EVENTS / SESSIONS;

    let tmp = tempfile::tempdir().unwrap();
    let paths = SiltbedPaths::from_root(tmp.path().join("bench100k"));
    let mut store = TruthStore::open_or_init(&paths).unwrap();
    let p_del = create_proj(&mut store, "/repo/bench-del", 1_000);
    let p_keep = create_proj(&mut store, "/repo/bench-keep", 1_000);

    let seed_start = Instant::now();
    seed_bench_100k_events(&mut store, &p_del, &p_keep, SESSIONS, EVENTS_PER_SESSION);
    for m in 0..10i64 {
        let _ = unwrap_written(
            store
                .remember(
                    &base_project_req(
                        p_del.as_str(),
                        &format!("Bench mem {m}"),
                        &format!("Memory body {m} for project purge benchmark"),
                    ),
                    3_000 + m,
                )
                .unwrap(),
        );
    }
    assert!(store.checkpoint_wal_truncate().unwrap());
    let seed_ms = seed_start.elapsed().as_millis();

    let plan_start = Instant::now();
    let _plan = store
        .plan_purge(&PurgeTarget::Project(p_del.clone()))
        .unwrap();
    let plan_ms = plan_start.elapsed().as_millis();

    // Counting the copies of a deleted text reads all 100,000 events.
    let one = PurgeTarget::Event(EventId::from_raw("bench-ev-000000"));
    let sharing_start = Instant::now();
    assert_eq!(count_events_sharing_text(&store, &one).unwrap(), Some(0));
    println!(
        "M2b count_events_sharing_text over 100k events: {} ms",
        sharing_start.elapsed().as_millis()
    );

    let purge_start = Instant::now();
    let PurgeOutcome::Purged(report) = store
        .purge(&PurgeTarget::Project(p_del), 1_700_000_500_000)
        .unwrap()
    else {
        panic!("expected Purged");
    };
    let purge_ms = purge_start.elapsed().as_millis();

    println!(
        "M2b 100k-event project purge benchmark: seed={seed_ms} ms, plan_purge={plan_ms} ms, purge(write-tx + wal_truncate)={purge_ms} ms, wal_truncated={}, tombstones={}",
        report.wal_truncated, report.tombstones_written
    );

    assert_eq!(report.sessions_deleted, SESSIONS);
    assert_eq!(report.events_deleted, TOTAL_EVENTS);
    assert_eq!(report.memories_deleted, 10);
    assert!(report.wal_truncated);

    let remaining: i64 = store
        .connection()
        .query_row("SELECT count(*) FROM events", [], |r| r.get(0))
        .unwrap();
    assert_eq!(remaining, 10);
}

#[test]
#[ignore = "manual release benchmark: 100k events + 100k tombstones check_purged_content <= 300ms"]
fn m2b_bench_check_purged_content_100k_events_100k_tombstones() {
    use siltbed_core::hash::tombstone_event_hmac;

    const EVENTS: usize = 100_000;
    const TOMBSTONES: usize = 100_000;
    const SESSIONS: usize = 200;
    const EVENTS_PER_SESSION: usize = EVENTS / SESSIONS;

    let tmp = tempfile::tempdir().unwrap();
    let paths = SiltbedPaths::from_root(tmp.path().join("bench_purged_check"));
    let mut store = TruthStore::open_or_init(&paths).unwrap();
    let p_live = create_proj(&mut store, "/repo/bench-live", 1_000);
    let p_keep = create_proj(&mut store, "/repo/bench-keep", 1_000);

    let seed_start = Instant::now();
    seed_bench_100k_events(&mut store, &p_live, &p_keep, SESSIONS, EVENTS_PER_SESSION);

    let hmac_key = crate::truth::load_tombstone_hmac_key(store.connection()).unwrap();
    {
        let tx = store.write_tx().unwrap();
        let mut ins = tx
            .prepare(
                "INSERT INTO tombstones(target, provider, key_hmac, key_kind, created_at)
                 VALUES ('event', 'claude_code', ?1, 'native', 2000)",
            )
            .unwrap();
        for i in 0..TOMBSTONES {
            let mac = tombstone_event_hmac(&hmac_key, "claude_code", &format!("purged-dk-{i:06}"));
            ins.execute(rusqlite::params![mac.as_slice()]).unwrap();
        }
        drop(ins);
        tx.execute(
            "INSERT OR REPLACE INTO meta(key, value)
             VALUES ('tombstone_count', (SELECT count(*) FROM tombstones))",
            [],
        )
        .unwrap();
        tx.commit().unwrap();
    }
    assert!(store.checkpoint_wal_truncate().unwrap());
    let seed_ms = seed_start.elapsed().as_millis();

    let mut samples_ms = Vec::new();
    for _ in 0..3 {
        let t0 = Instant::now();
        crate::purge::check_purged_content(store.connection()).unwrap();
        samples_ms.push(t0.elapsed().as_secs_f64() * 1_000.0);
    }
    let min_ms = samples_ms.iter().copied().fold(f64::INFINITY, f64::min);
    let max_ms = samples_ms.iter().copied().fold(0.0_f64, f64::max);
    println!(
        "M2b check_purged_content (100k events + 100k tombstones): seed={seed_ms} ms, runs_ms={samples_ms:.2?}, min={min_ms:.2} ms, max={max_ms:.2} ms"
    );
    assert!(
        min_ms <= 300.0,
        "check_purged_content took {min_ms:.2} ms (> 300 ms budget)"
    );
}
