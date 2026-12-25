//! Tests for `VectorStore`, `remove_other_vector_stores`, and `finish_purge` vector cleanup.

use std::fs;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Path, PathBuf};

use rusqlite::{Connection, OpenFlags, params};
use siltbed_core::hash::sha256;
use siltbed_core::ids::{EventId, ProjectId};
use siltbed_core::paths::SiltbedPaths;
use siltbed_core::trust::WriteActor;

use super::m2a_ingest::{make_cursor, make_event, make_session, unwrap_resolved};
use super::{approve_head, base_project_req, unwrap_written};
use crate::maintenance::{CleanupStep, finish_purge_failing_at};
use crate::{
    ArchiveOutcome, ArchiveRequest, BackupOutcome, CleanupStepStatus, CommitReport, EntityTexts,
    EntityVectors, IndexStore, IngestBatch, IngestOutcome, PartVector, PinOutcome, ProjectIdentity,
    PurgeOutcome, PurgeTarget, RestoreOutcome, StoreError, TruthStore, VECTOR_STORE_VERSION,
    VectorEntity, VectorStore, create_backup, finish_purge, remove_other_vector_stores,
    restore_backup,
};

const SPEC_A: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const SPEC_B: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
const SPEC_C: &str = "cccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc";
const DIMS: usize = 4;

/// Deterministic fake vector derived solely from text bytes (no model needed).
#[allow(clippy::cast_possible_truncation)]
fn fake_vector(text: &str, dims: usize) -> Vec<f32> {
    let hash = sha256(text.as_bytes());
    let mut out = Vec::with_capacity(dims);
    for i in 0..dims {
        let base = (i * 4) % 28;
        let raw = u32::from_le_bytes([hash[base], hash[base + 1], hash[base + 2], hash[base + 3]]);
        // Map to non-zero finite values in [0.1, 1.1] so bytes are distinctive and non-zero.
        out.push(0.1 + f64::from(raw) / f64::from(u32::MAX));
    }
    let norm = out.iter().map(|v| v * v).sum::<f64>().sqrt();
    out.into_iter().map(|v| (v / norm) as f32).collect()
}

fn vector_le_bytes(v: &[f32]) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(v.len() * 4);
    for &x in v {
        bytes.extend_from_slice(&x.to_le_bytes());
    }
    bytes
}

/// Convert `EntityTexts` into `EntityVectors`, reusing existing vectors via `vector_of_text`
/// and counting how many parts actually needed "computation".
fn embed_batch(
    vs: &VectorStore,
    batch: &[EntityTexts],
    dims: usize,
) -> (Vec<EntityVectors>, usize) {
    let mut computed = 0usize;
    let mut out = Vec::with_capacity(batch.len());
    for item in batch {
        let mut parts = Vec::with_capacity(item.chunks.len());
        for chunk in &item.chunks {
            let text_hash = sha256(chunk.text.as_bytes());
            let vector = if let Some(existing) = vs.vector_of_text(&text_hash).unwrap() {
                existing
            } else {
                computed += 1;
                fake_vector(&chunk.text, dims)
            };
            parts.push(PartVector {
                version_id: chunk.version_id.clone(),
                chunk_no: chunk.chunk_no,
                part_no: 0,
                text_hash,
                vector,
            });
        }
        out.push(EntityVectors {
            entity: item.entity.clone(),
            texts_hash: item.texts_hash,
            parts,
        });
    }
    (out, computed)
}

fn create_proj(truth: &mut TruthStore, cwd: &str, now_ms: i64) -> ProjectId {
    unwrap_resolved(
        truth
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

#[allow(clippy::too_many_arguments)]
fn ingest_one_event(
    truth: &mut TruthStore,
    project_id: &ProjectId,
    session_id: &str,
    locator: &str,
    dedupe_key: &str,
    text: &str,
    occurred_at: Option<i64>,
    now_ms: i64,
) -> EventId {
    let mut ev = make_event("claude_code", session_id, dedupe_key, 1, text);
    ev.occurred_at = occurred_at;
    let mut sess = make_session(session_id);
    sess.project_id = Some(project_id.clone());
    sess.cwd = Some("/repo/vec-test".into());
    let batch = IngestBatch {
        provider: "claude_code".into(),
        locator: locator.into(),
        fingerprint: Some("0123456789abcdef".into()),
        expected_cursor: None,
        next_cursor: make_cursor(10),
        parser_version: 1,
        author_rule_version: 1,
        file: None,
        reread: false,
        sessions: vec![sess],
        events: vec![ev],
        issues: vec![],
    };
    let IngestOutcome::Applied(rep) = truth.ingest_batch(&batch, now_ms).unwrap() else {
        panic!("expected applied ingest");
    };
    rep.affected_event_ids[0].clone()
}

fn find_bytes_in_dir(dir: &Path, needle: &[u8]) -> Vec<PathBuf> {
    let mut hits = Vec::new();
    let Ok(rd) = fs::read_dir(dir) else {
        return hits;
    };
    for entry in rd {
        let entry = entry.unwrap();
        let path = entry.path();
        let meta = fs::symlink_metadata(&path).unwrap();
        if meta.file_type().is_file() {
            let data = fs::read(&path).unwrap();
            if data.windows(needle.len()).any(|w| w == needle) {
                hits.push(path);
            }
        }
    }
    hits.sort();
    hits
}

struct ModeGuard {
    path: PathBuf,
    restore: u32,
}

impl ModeGuard {
    fn set(path: &Path, mode: u32, restore: u32) -> Self {
        fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
        Self {
            path: path.to_path_buf(),
            restore,
        }
    }
}

impl Drop for ModeGuard {
    fn drop(&mut self) {
        let _ = fs::set_permissions(&self.path, fs::Permissions::from_mode(self.restore));
    }
}

#[test]
fn new_store_creates_private_files_validates_inputs_and_reports_empty_progress() {
    let tmp = tempfile::tempdir().unwrap();
    let paths = SiltbedPaths::from_root(tmp.path().join("sb"));
    let truth = TruthStore::open_or_init(&paths).unwrap();
    let identity = truth.identity().unwrap();

    // Invalid spec_id and zero dimensions are rejected before creating any vector file.
    assert!(matches!(
        VectorStore::open(&paths, &identity, "not-64-hex", DIMS),
        Err(StoreError::UnsafePath {
            context: "vector_spec_id"
        })
    ));
    assert!(matches!(
        VectorStore::open(&paths, &identity, &SPEC_A.to_uppercase(), DIMS),
        Err(StoreError::UnsafePath {
            context: "vector_spec_id"
        })
    ));
    assert!(matches!(
        VectorStore::open(&paths, &identity, SPEC_A, 0),
        Err(StoreError::CorruptData {
            context: "vector_dimensions"
        })
    ));
    assert!(!paths.vectors_dir().exists());

    let mut vs = VectorStore::open(&paths, &identity, SPEC_A, DIMS).unwrap();
    assert_eq!(vs.spec_id(), SPEC_A);
    assert_eq!(vs.dimensions(), DIMS);
    assert_eq!(
        fs::symlink_metadata(paths.vectors_dir())
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o700
    );
    assert_eq!(
        fs::symlink_metadata(paths.vectors_dir().join(format!("{SPEC_A}.db")))
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o600
    );

    vs.catch_up(&truth, 1_000).unwrap();
    let prog = vs.progress().unwrap();
    assert_eq!(prog.vectors_stored, 0);
    assert_eq!(prog.entities_stored, 0);
    assert_eq!(prog.pending_memories, 0);
    assert_eq!(prog.pending_events, 0);
    assert_eq!(prog.skipped_entities, 0);
    assert_eq!(prog.oldest_enqueued_at, None);
    assert!(prog.file_bytes > 0);
    assert_eq!(vs.pending_texts(&truth, 10, 10_000).unwrap(), Vec::new());

    // Symlink at target vector path must be rejected without following or deleting.
    let target = tmp.path().join("outside.txt");
    fs::write(&target, b"keep-me").unwrap();
    let sym = paths.vectors_dir().join(format!("{SPEC_B}.db"));
    symlink(&target, &sym).unwrap();
    assert!(matches!(
        VectorStore::open(&paths, &identity, SPEC_B, DIMS),
        Err(StoreError::UnsafePath {
            context: "vector_file"
        })
    ));
    assert_eq!(fs::read(&target).unwrap(), b"keep-me");
}

#[test]
#[allow(clippy::too_many_lines)]
fn catch_up_handles_insert_update_delete_archive_and_pending_order() {
    let tmp = tempfile::tempdir().unwrap();
    let paths = SiltbedPaths::from_root(tmp.path().join("sb"));
    let mut truth = TruthStore::open_or_init(&paths).unwrap();
    let pid = create_proj(&mut truth, "/repo/order", 1_000);

    let (mid, vid1, _) = unwrap_written(
        truth
            .remember(
                &base_project_req(pid.as_str(), "Memory Alpha", "First version body"),
                1_100,
            )
            .unwrap(),
    );
    let e_old = ingest_one_event(
        &mut truth,
        &pid,
        "s1",
        "/logs/s1.jsonl",
        "k-old",
        "older event text",
        Some(2_000),
        2_500,
    );
    // occurred_at = None falls back to recorded_at (4_000), making it newer than e_mid (3_000).
    let e_mid = ingest_one_event(
        &mut truth,
        &pid,
        "s2",
        "/logs/s2.jsonl",
        "k-mid",
        "middle event text",
        Some(3_000),
        3_100,
    );
    let e_new = ingest_one_event(
        &mut truth,
        &pid,
        "s3",
        "/logs/s3.jsonl",
        "k-new",
        "newest event via recorded_at fallback",
        None,
        4_000,
    );

    let mut vs = VectorStore::open(&paths, &truth.identity().unwrap(), SPEC_A, DIMS).unwrap();
    vs.catch_up(&truth, 5_000).unwrap();

    let prog = vs.progress().unwrap();
    assert_eq!(prog.pending_memories, 1);
    assert_eq!(prog.pending_events, 3);
    assert_eq!(prog.oldest_enqueued_at, Some(5_000));

    // Memories come first, then events from newest to oldest.
    let all = vs.pending_texts(&truth, 10, 100_000).unwrap();
    let entities: Vec<VectorEntity> = all.iter().map(|e| e.entity.clone()).collect();
    assert_eq!(
        entities,
        vec![
            VectorEntity::Memory(mid.clone()),
            VectorEntity::Event(e_new.clone()),
            VectorEntity::Event(e_mid.clone()),
            VectorEntity::Event(e_old.clone()),
        ]
    );

    // max_chars stops once exceeded, while still returning at least one entity.
    let one = vs.pending_texts(&truth, 10, 1).unwrap();
    assert_eq!(one.len(), 1);
    assert_eq!(one[0].entity, VectorEntity::Memory(mid.clone()));

    let (vecs, _) = embed_batch(&vs, &all, DIMS);
    assert_eq!(
        vs.commit(&truth, vecs).unwrap(),
        CommitReport {
            committed: 4,
            stale: 0
        }
    );
    assert_eq!(vs.progress().unwrap().entities_stored, 4);

    // Update memory -> re-enqueued; archive memory -> vectors and pending removed on catch_up.
    let mut upd = base_project_req(pid.as_str(), "Memory Alpha", "Second version body");
    upd.memory_id = Some(mid.clone());
    upd.expected_version = Some(vid1);
    let (_, vid2, _) = unwrap_written(truth.remember(&upd, 5_100).unwrap());
    vs.catch_up(&truth, 5_200).unwrap();
    assert_eq!(vs.progress().unwrap().pending_memories, 1);

    assert!(matches!(
        truth
            .archive(
                &ArchiveRequest {
                    memory_id: mid.clone(),
                    expected_version: Some(vid2.clone()),
                    actor: WriteActor::Human,
                    reason: "done".into(),
                },
                5_300,
            )
            .unwrap(),
        ArchiveOutcome::Archived { .. }
    ));
    vs.catch_up(&truth, 5_400).unwrap();
    assert_eq!(vs.progress().unwrap().pending_memories, 0);
    assert_eq!(vs.progress().unwrap().entities_stored, 3);

    // Restore memory -> re-enqueued.
    assert!(matches!(
        truth.restore(&mid, None, 5_500).unwrap(),
        RestoreOutcome::Restored { .. }
    ));
    vs.catch_up(&truth, 5_600).unwrap();
    assert_eq!(vs.progress().unwrap().pending_memories, 1);

    // Delete event -> vectors removed immediately on catch_up.
    assert!(matches!(
        truth
            .purge(&PurgeTarget::Event(e_old.clone()), 5_700)
            .unwrap(),
        PurgeOutcome::Purged(_)
    ));
    vs.catch_up(&truth, 5_800).unwrap();
    assert_eq!(vs.progress().unwrap().entities_stored, 2);
}

#[test]
fn resume_after_interruption_continues_from_checkpoint() {
    let tmp = tempfile::tempdir().unwrap();
    let paths = SiltbedPaths::from_root(tmp.path().join("sb"));
    let mut truth = TruthStore::open_or_init(&paths).unwrap();
    let pid = create_proj(&mut truth, "/repo/resume", 1_000);

    for i in 0..5 {
        ingest_one_event(
            &mut truth,
            &pid,
            &format!("s{i}"),
            &format!("/logs/s{i}.jsonl"),
            &format!("k{i}"),
            &format!("message payload number {i}"),
            Some(2_000 + i),
            2_000 + i,
        );
    }

    let identity = truth.identity().unwrap();
    {
        let mut vs = VectorStore::open(&paths, &identity, SPEC_A, DIMS).unwrap();
        vs.catch_up(&truth, 3_000).unwrap();
        let first_two = vs.pending_texts(&truth, 2, 100_000).unwrap();
        assert_eq!(first_two.len(), 2);
        let (vecs, computed) = embed_batch(&vs, &first_two, DIMS);
        assert_eq!(computed, 2);
        vs.commit(&truth, vecs).unwrap();
    }

    // Reopen as if daemon restarted after processing 2 of 5 events.
    let mut vs = VectorStore::open(&paths, &identity, SPEC_A, DIMS).unwrap();
    vs.catch_up(&truth, 4_000).unwrap();
    let prog = vs.progress().unwrap();
    assert_eq!(prog.entities_stored, 2);
    assert_eq!(prog.pending_events, 3);

    let rest = vs.pending_texts(&truth, 10, 100_000).unwrap();
    assert_eq!(rest.len(), 3);
    let (vecs, computed) = embed_batch(&vs, &rest, DIMS);
    assert_eq!(computed, 3);
    vs.commit(&truth, vecs).unwrap();
    assert_eq!(vs.progress().unwrap().pending_events, 0);
    assert_eq!(vs.progress().unwrap().entities_stored, 5);
}

#[test]
fn unchanged_text_avoids_recompute_and_changed_text_recomputes() {
    let tmp = tempfile::tempdir().unwrap();
    let paths = SiltbedPaths::from_root(tmp.path().join("sb"));
    let mut truth = TruthStore::open_or_init(&paths).unwrap();
    let pid = create_proj(&mut truth, "/repo/reuse", 1_000);

    let (mid, vid1, hash1) = unwrap_written(
        truth
            .remember(
                &base_project_req(pid.as_str(), "Config Rule", "Use strict mode"),
                1_100,
            )
            .unwrap(),
    );

    let mut vs = VectorStore::open(&paths, &truth.identity().unwrap(), SPEC_A, DIMS).unwrap();
    vs.catch_up(&truth, 1_200).unwrap();
    let batch1 = vs.pending_texts(&truth, 10, 100_000).unwrap();
    let (vecs1, computed1) = embed_batch(&vs, &batch1, DIMS);
    assert_eq!(computed1, 1);
    vs.commit(&truth, vecs1).unwrap();

    // Approving and pinning emit change_log upserts without changing rendered text.
    approve_head(&mut truth, &mid, &vid1, hash1);
    assert!(matches!(
        truth.pin(&mid, None, 1_400).unwrap(),
        PinOutcome::Pinned { .. }
    ));
    vs.catch_up(&truth, 1_500).unwrap();
    let batch2 = vs.pending_texts(&truth, 10, 100_000).unwrap();
    assert_eq!(batch2.len(), 1);
    let (vecs2, computed2) = embed_batch(&vs, &batch2, DIMS);
    assert_eq!(computed2, 0, "unchanged text must reuse stored vector");
    vs.commit(&truth, vecs2).unwrap();

    // Unpin and write a new version with different text: v1 (effective) reuses, v2 (head) computes.
    truth.unpin(&mid, None, 1_600).unwrap();
    let mut upd = base_project_req(pid.as_str(), "Config Rule", "Use relaxed mode instead");
    upd.memory_id = Some(mid.clone());
    upd.expected_version = Some(vid1);
    let (_, vid2, hash2) = unwrap_written(truth.remember(&upd, 1_700).unwrap());

    vs.catch_up(&truth, 1_800).unwrap();
    let batch3 = vs.pending_texts(&truth, 10, 100_000).unwrap();
    assert_eq!(batch3[0].chunks.len(), 2);
    let (vecs3, computed3) = embed_batch(&vs, &batch3, DIMS);
    assert_eq!(computed3, 1, "only the new version needs embedding");
    vs.commit(&truth, vecs3).unwrap();
    assert_eq!(vs.progress().unwrap().vectors_stored, 2);

    // Approving v2 makes v1 unindexed; commit replaces the entity's rows with only v2.
    approve_head(&mut truth, &mid, &vid2, hash2);
    vs.catch_up(&truth, 2_000).unwrap();
    let batch4 = vs.pending_texts(&truth, 10, 100_000).unwrap();
    assert_eq!(batch4[0].chunks.len(), 1);
    let (vecs4, computed4) = embed_batch(&vs, &batch4, DIMS);
    assert_eq!(computed4, 0);
    vs.commit(&truth, vecs4).unwrap();
    assert_eq!(vs.progress().unwrap().vectors_stored, 1);
}

#[test]
fn commit_skips_changed_or_deleted_entities_and_validates_vectors() {
    let tmp = tempfile::tempdir().unwrap();
    let paths = SiltbedPaths::from_root(tmp.path().join("sb"));
    let mut truth = TruthStore::open_or_init(&paths).unwrap();
    let pid = create_proj(&mut truth, "/repo/commit", 1_000);

    let (m_keep, _, _) = unwrap_written(
        truth
            .remember(
                &base_project_req(pid.as_str(), "Keep", "Stable body"),
                1_100,
            )
            .unwrap(),
    );
    let (m_edit, v_edit, _) = unwrap_written(
        truth
            .remember(
                &base_project_req(pid.as_str(), "Edit", "Before edit"),
                1_200,
            )
            .unwrap(),
    );
    let (m_del, _, _) = unwrap_written(
        truth
            .remember(
                &base_project_req(pid.as_str(), "Delete", "Soon gone"),
                1_300,
            )
            .unwrap(),
    );

    let mut vs = VectorStore::open(&paths, &truth.identity().unwrap(), SPEC_A, DIMS).unwrap();
    vs.catch_up(&truth, 1_400).unwrap();
    let batch = vs.pending_texts(&truth, 10, 100_000).unwrap();
    assert_eq!(batch.len(), 3);
    let (vecs, _) = embed_batch(&vs, &batch, DIMS);

    // Input validation: wrong dimension, NaN, and duplicate PK fail with zero writes.
    let mut bad_dim = vecs.clone();
    bad_dim[0].parts[0].vector.pop();
    assert!(matches!(
        vs.commit(&truth, bad_dim),
        Err(StoreError::CorruptData {
            context: "vector_commit_dimensions"
        })
    ));
    let mut bad_nan = vecs.clone();
    bad_nan[0].parts[0].vector[0] = f32::NAN;
    assert!(matches!(
        vs.commit(&truth, bad_nan),
        Err(StoreError::CorruptData {
            context: "vector_commit_non_finite"
        })
    ));
    let mut dup_pk = vecs.clone();
    let cloned_part = dup_pk[0].parts[0].clone();
    dup_pk[0].parts.push(cloned_part);
    assert!(matches!(
        vs.commit(&truth, dup_pk),
        Err(StoreError::CorruptData {
            context: "vector_commit_duplicate_pk"
        })
    ));
    assert_eq!(vs.progress().unwrap().vectors_stored, 0);

    // Mutate m_edit and delete m_del AFTER pending_texts was read, BEFORE commit.
    let mut upd = base_project_req(pid.as_str(), "Edit", "After edit");
    upd.memory_id = Some(m_edit.clone());
    upd.expected_version = Some(v_edit);
    unwrap_written(truth.remember(&upd, 1_500).unwrap());
    assert!(matches!(
        truth
            .purge(&PurgeTarget::Memory(m_del.clone()), 1_600)
            .unwrap(),
        PurgeOutcome::Purged(_)
    ));

    let rep = vs.commit(&truth, vecs).unwrap();
    assert_eq!(
        rep,
        CommitReport {
            committed: 1,
            stale: 2
        }
    );

    // Only m_keep was written; m_edit remains pending; m_del is neither in vectors nor pending.
    let prog = vs.progress().unwrap();
    assert_eq!(prog.entities_stored, 1);
    assert_eq!(prog.pending_memories, 1);
    let next = vs.pending_texts(&truth, 10, 100_000).unwrap();
    assert_eq!(next.len(), 1);
    assert_eq!(next[0].entity, VectorEntity::Memory(m_edit));
    let keep_hash = sha256(b"Keep\nStable body");
    assert!(vs.vector_of_text(&keep_hash).unwrap().is_some());
    assert!(
        vs.vector_of_text(&sha256(b"Delete\nSoon gone"))
            .unwrap()
            .is_none()
    );
    assert!(
        vs.vector_of_text(&sha256(b"Edit\nBefore edit"))
            .unwrap()
            .is_none()
    );
    let _ = m_keep;
}

#[test]
#[allow(clippy::too_many_lines)]
fn restore_backup_and_nonce_divergence_keep_reusable_vectors_and_prune_missing() {
    let tmp = tempfile::tempdir().unwrap();
    let paths = SiltbedPaths::from_root(tmp.path().join("sb"));
    let mut truth = TruthStore::open_or_init(&paths).unwrap();
    let pid = create_proj(&mut truth, "/repo/restore", 1_000);

    let (m_keep, _, _) = unwrap_written(
        truth
            .remember(
                &base_project_req(pid.as_str(), "Before Backup", "Keep this vector"),
                1_100,
            )
            .unwrap(),
    );
    let e_keep = ingest_one_event(
        &mut truth,
        &pid,
        "s-keep",
        "/logs/keep.jsonl",
        "k-keep",
        "event before backup",
        Some(1_200),
        1_200,
    );

    let BackupOutcome::Created(backup) = create_backup(&truth, &paths, 1_700_000_000_000).unwrap()
    else {
        panic!("expected backup");
    };

    // Add extra entities after the backup and compute vectors for all four.
    let (m_after, _, _) = unwrap_written(
        truth
            .remember(
                &base_project_req(pid.as_str(), "After Backup", "Only after backup"),
                1_300,
            )
            .unwrap(),
    );
    let e_after = ingest_one_event(
        &mut truth,
        &pid,
        "s-after",
        "/logs/after.jsonl",
        "k-after",
        "event after backup",
        Some(1_400),
        1_400,
    );

    let mut vs = VectorStore::open(&paths, &truth.identity().unwrap(), SPEC_A, DIMS).unwrap();
    vs.catch_up(&truth, 1_500).unwrap();
    let batch = vs.pending_texts(&truth, 10, 100_000).unwrap();
    assert_eq!(batch.len(), 4);
    let (vecs, _) = embed_batch(&vs, &batch, DIMS);
    vs.commit(&truth, vecs).unwrap();
    assert_eq!(vs.progress().unwrap().entities_stored, 4);

    // Restore the earlier backup (which bumps store_epoch).
    drop((vs, truth));
    restore_backup(&paths, &backup.path, 1_700_000_000_500).unwrap();

    let truth = TruthStore::open_or_init(&paths).unwrap();
    let mut vs = VectorStore::open(&paths, &truth.identity().unwrap(), SPEC_A, DIMS).unwrap();

    // Before catch_up reconciles the epoch mismatch, pending_texts must refuse.
    assert!(matches!(
        vs.pending_texts(&truth, 10, 100_000),
        Err(StoreError::VectorStore {
            reason: "resync_required"
        })
    ));

    // catch_up prunes m_after/e_after, keeps m_keep/e_keep vectors, and re-enqueues survivors.
    vs.catch_up(&truth, 2_000).unwrap();
    let prog = vs.progress().unwrap();
    assert_eq!(prog.entities_stored, 2);
    assert_eq!(prog.pending_memories, 1);
    assert_eq!(prog.pending_events, 1);
    assert!(
        vs.vector_of_text(&sha256(b"Before Backup\nKeep this vector"))
            .unwrap()
            .is_some()
    );
    assert!(
        vs.vector_of_text(&sha256(b"event before backup"))
            .unwrap()
            .is_some()
    );
    assert!(
        vs.vector_of_text(&sha256(b"After Backup\nOnly after backup"))
            .unwrap()
            .is_none()
    );
    assert!(
        vs.vector_of_text(&sha256(b"event after backup"))
            .unwrap()
            .is_none()
    );

    // Re-processing reuses every surviving vector with 0 recomputations.
    let batch = vs.pending_texts(&truth, 10, 100_000).unwrap();
    assert_eq!(batch.len(), 2);
    let (vecs, computed) = embed_batch(&vs, &batch, DIMS);
    assert_eq!(computed, 0);
    vs.commit(&truth, vecs).unwrap();

    // Empty change_log + nonce divergence must also reconcile cleanly without dropping vectors.
    truth
        .connection()
        .execute("DELETE FROM change_log", [])
        .unwrap();
    assert!(matches!(
        vs.pending_texts(&truth, 10, 100_000),
        Err(StoreError::VectorStore {
            reason: "resync_required"
        })
    ));
    vs.catch_up(&truth, 2_500).unwrap();
    assert_eq!(vs.progress().unwrap().entities_stored, 2);
    assert_eq!(vs.progress().unwrap().pending_memories, 1);
    assert_eq!(vs.progress().unwrap().pending_events, 1);
    let _ = (m_keep, e_keep, m_after, e_after);
}

#[test]
fn open_recreates_on_corruption_version_store_id_or_dimension_mismatch() {
    let tmp = tempfile::tempdir().unwrap();
    let paths = SiltbedPaths::from_root(tmp.path().join("sb"));
    let mut truth = TruthStore::open_or_init(&paths).unwrap();
    let pid = create_proj(&mut truth, "/repo/recreate", 1_000);
    unwrap_written(
        truth
            .remember(
                &base_project_req(pid.as_str(), "Seed", "Vector seed"),
                1_100,
            )
            .unwrap(),
    );
    let identity = truth.identity().unwrap();

    let seed_one = |paths: &SiltbedPaths, truth: &TruthStore| -> PathBuf {
        let mut vs = VectorStore::open(paths, &truth.identity().unwrap(), SPEC_A, DIMS).unwrap();
        vs.catch_up(truth, 1_200).unwrap();
        let batch = vs.pending_texts(truth, 10, 100_000).unwrap();
        let (vecs, _) = embed_batch(&vs, &batch, DIMS);
        vs.commit(truth, vecs).unwrap();
        assert_eq!(vs.progress().unwrap().vectors_stored, 1);
        paths.vectors_dir().join(format!("{SPEC_A}.db"))
    };

    // Unrelated file in vectors/ must survive every recreation.
    let db_path = seed_one(&paths, &truth);
    let keep_note = paths.vectors_dir().join("keep-note.txt");
    fs::write(&keep_note, b"do not touch").unwrap();

    // 1. Corrupt bytes (not a database).
    fs::write(&db_path, b"not a sqlite database").unwrap();
    let vs = VectorStore::open(&paths, &identity, SPEC_A, DIMS).unwrap();
    assert_eq!(vs.progress().unwrap().vectors_stored, 0);
    drop(vs);

    // 2. Wrong format_version.
    let db_path = seed_one(&paths, &truth);
    {
        let conn = Connection::open(&db_path).unwrap();
        conn.execute(
            "UPDATE meta SET value = ?1 WHERE key = 'format_version'",
            [i64::from(VECTOR_STORE_VERSION) + 9],
        )
        .unwrap();
    }
    let vs = VectorStore::open(&paths, &identity, SPEC_A, DIMS).unwrap();
    assert_eq!(vs.progress().unwrap().vectors_stored, 0);
    drop(vs);

    // 3. Wrong store_id.
    let db_path = seed_one(&paths, &truth);
    {
        let conn = Connection::open(&db_path).unwrap();
        conn.execute(
            "UPDATE meta SET value = 'other-store-id' WHERE key = 'store_id'",
            [],
        )
        .unwrap();
    }
    let vs = VectorStore::open(&paths, &identity, SPEC_A, DIMS).unwrap();
    assert_eq!(vs.progress().unwrap().vectors_stored, 0);
    drop(vs);

    // 4. Wrong dimensions.
    let _ = seed_one(&paths, &truth);
    let vs = VectorStore::open(&paths, &identity, SPEC_A, DIMS + 2).unwrap();
    assert_eq!(vs.dimensions(), DIMS + 2);
    assert_eq!(vs.progress().unwrap().vectors_stored, 0);
    drop(vs);

    // 5. Real B-tree corruption with valid SQLite header (caught by integrity_check(1)).
    let db_path = seed_one(&paths, &truth);
    {
        // Flush WAL into main DB file so page 2 holds real B-tree data, then corrupt page 2.
        let conn = Connection::open(&db_path).unwrap();
        let _: i64 = conn
            .query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |r| r.get(0))
            .unwrap();
        drop(conn);
        let mut bytes = fs::read(&db_path).unwrap();
        assert!(bytes.len() >= 8192, "expected multi-page sqlite db");
        // Corrupt B-tree page header on page 2 while leaving the 100-byte SQLite header intact.
        for b in &mut bytes[4096..4160] {
            *b ^= 0xff;
        }
        fs::write(&db_path, bytes).unwrap();
    }
    let vs = VectorStore::open(&paths, &identity, SPEC_A, DIMS).unwrap();
    assert_eq!(vs.progress().unwrap().vectors_stored, 0);
    drop(vs);

    assert_eq!(fs::read(&keep_note).unwrap(), b"do not touch");
}

#[test]
#[allow(clippy::too_many_lines)]
fn finish_purge_erases_deleted_vector_and_hash_bytes_and_cleans_other_stores() {
    let tmp = tempfile::tempdir().unwrap();
    let paths = SiltbedPaths::from_root(tmp.path().join("sb"));
    let mut truth = TruthStore::open_or_init(&paths).unwrap();
    let pid = create_proj(&mut truth, "/repo/purge-vec", 1_000);

    let keep_mem_body = "Keep this ordinary project memory";
    let doomed_mem_body = "TOPSECRET_PURGE_MEMORY_PAYLOAD_7741";
    let keep_ev_text = "Keep this ordinary transcript message";
    let doomed_ev_text = "TOPSECRET_PURGE_EVENT_PAYLOAD_9912";

    let (_, _, _) = unwrap_written(
        truth
            .remember(
                &base_project_req(pid.as_str(), "KeepMem", keep_mem_body),
                1_100,
            )
            .unwrap(),
    );
    let (doomed_memory, _, _) = unwrap_written(
        truth
            .remember(
                &base_project_req(pid.as_str(), "DoomedMem", doomed_mem_body),
                1_200,
            )
            .unwrap(),
    );
    let _keep_event = ingest_one_event(
        &mut truth,
        &pid,
        "s-keep",
        "/logs/keep.jsonl",
        "k-keep",
        keep_ev_text,
        Some(1_300),
        1_300,
    );
    let doomed_event = ingest_one_event(
        &mut truth,
        &pid,
        "s-doom",
        "/logs/doom.jsonl",
        "k-doom",
        doomed_ev_text,
        Some(1_400),
        1_400,
    );

    let identity = truth.identity().unwrap();
    let (mut index, _) = IndexStore::open(&paths, &identity).unwrap();
    index.catch_up(&truth).unwrap();

    // Populate active vector store (SPEC_A) and an older vector store (SPEC_B).
    let mut vs_a = VectorStore::open(&paths, &identity, SPEC_A, DIMS).unwrap();
    vs_a.catch_up(&truth, 1_500).unwrap();
    let batch = vs_a.pending_texts(&truth, 10, 100_000).unwrap();
    let (vecs, _) = embed_batch(&vs_a, &batch, DIMS);
    vs_a.commit(&truth, vecs).unwrap();

    let mut vs_b = VectorStore::open(&paths, &identity, SPEC_B, DIMS).unwrap();
    vs_b.catch_up(&truth, 1_500).unwrap();
    let batch_b = vs_b.pending_texts(&truth, 10, 100_000).unwrap();
    let (vecs_b, _) = embed_batch(&vs_b, &batch_b, DIMS);
    vs_b.commit(&truth, vecs_b).unwrap();
    drop(vs_b);

    // Place an unrelated regular file and a symlink with a valid spec name inside vectors/.
    let unrelated = paths.vectors_dir().join("notes.txt");
    fs::write(&unrelated, b"unrelated-user-file").unwrap();
    let sym_spec = paths.vectors_dir().join(format!("{SPEC_C}.db"));
    symlink(&unrelated, &sym_spec).unwrap();

    // When nothing is pending, finish_purge skips vectors and leaves SPEC_B intact.
    let mut active = Some(vs_a);
    let idle = finish_purge(
        &mut truth,
        &mut index,
        &mut active,
        &paths,
        1_700_000_010_000,
    )
    .unwrap();
    assert!(idle.complete);
    assert_eq!(
        idle.vectors_cleaned,
        CleanupStepStatus::Skipped {
            reason: "nothing_pending"
        }
    );
    assert!(paths.vectors_dir().join(format!("{SPEC_B}.db")).exists());

    // Record exact doomed vector bytes and hashes before purging.
    let doomed_mem_text = format!("DoomedMem\n{doomed_mem_body}");
    let doomed_mem_hash = sha256(doomed_mem_text.as_bytes());
    let doomed_mem_vec_bytes = vector_le_bytes(&fake_vector(&doomed_mem_text, DIMS));
    let doomed_ev_hash = sha256(doomed_ev_text.as_bytes());
    let doomed_ev_vec_bytes = vector_le_bytes(&fake_vector(doomed_ev_text, DIMS));

    // Confirm the bytes are present on disk before purge (so the post-purge scan is meaningful).
    assert_ne!(
        find_bytes_in_dir(&paths.vectors_dir(), &doomed_mem_vec_bytes),
        Vec::<PathBuf>::new()
    );
    assert_ne!(
        find_bytes_in_dir(&paths.vectors_dir(), &doomed_ev_vec_bytes),
        Vec::<PathBuf>::new()
    );

    // Purge doomed memory and event (do NOT call vs.catch_up beforehand; finish_purge must still
    // remove them by checking truth tables directly).
    assert!(matches!(
        truth
            .purge(&PurgeTarget::Memory(doomed_memory), 2_000)
            .unwrap(),
        PurgeOutcome::Purged(_)
    ));
    assert!(matches!(
        truth
            .purge(&PurgeTarget::Event(doomed_event), 2_100)
            .unwrap(),
        PurgeOutcome::Purged(_)
    ));

    let report = finish_purge(
        &mut truth,
        &mut index,
        &mut active,
        &paths,
        1_700_000_020_000,
    )
    .unwrap();
    assert!(report.complete, "{report:?}");
    assert_eq!(report.vectors_cleaned, CleanupStepStatus::Done);
    assert!(active.is_some());
    assert_eq!(
        active.as_ref().unwrap().progress().unwrap().entities_stored,
        2
    );

    // Every raw file under vectors/ must contain zero bytes of doomed vectors or hashes.
    for (label, needle) in [
        ("doomed_mem_vec", doomed_mem_vec_bytes.as_slice()),
        ("doomed_mem_hash", doomed_mem_hash.as_slice()),
        ("doomed_ev_vec", doomed_ev_vec_bytes.as_slice()),
        ("doomed_ev_hash", doomed_ev_hash.as_slice()),
    ] {
        assert!(
            find_bytes_in_dir(&paths.vectors_dir(), needle).is_empty(),
            "found residual bytes for {label} under vectors/"
        );
    }

    // SPEC_B and its sidecars are gone; unrelated file and symlink target survive untouched.
    assert!(!paths.vectors_dir().join(format!("{SPEC_B}.db")).exists());
    assert!(
        !paths
            .vectors_dir()
            .join(format!("{SPEC_B}.db-wal"))
            .exists()
    );
    assert!(
        !paths
            .vectors_dir()
            .join(format!("{SPEC_B}.db-shm"))
            .exists()
    );
    assert_eq!(fs::read(&unrelated).unwrap(), b"unrelated-user-file");
    assert!(
        fs::symlink_metadata(&sym_spec)
            .unwrap()
            .file_type()
            .is_symlink()
    );

    // Removing all vector stores with keep=None cleans SPEC_A while keeping unrelated files.
    drop(active);
    let removed = remove_other_vector_stores(&paths, None).unwrap();
    assert!(removed.iter().any(|name| name == &format!("{SPEC_A}.db")));
    assert!(!paths.vectors_dir().join(format!("{SPEC_A}.db")).exists());
    assert_eq!(fs::read(&unrelated).unwrap(), b"unrelated-user-file");
}

#[test]
#[allow(clippy::too_many_lines)]
fn finish_purge_handles_missing_dir_wrong_path_broken_vector_db_and_fault_recovery() {
    // 1. Missing vectors/ directory counts as Done and does NOT create vectors/.
    {
        let tmp = tempfile::tempdir().unwrap();
        let paths = SiltbedPaths::from_root(tmp.path().join("sb"));
        let mut truth = TruthStore::open_or_init(&paths).unwrap();
        let pid = create_proj(&mut truth, "/repo/no-vec", 1_000);
        let (mid, _, _) = unwrap_written(
            truth
                .remember(&base_project_req(pid.as_str(), "M", "Body"), 1_100)
                .unwrap(),
        );
        let (mut index, _) = IndexStore::open(&paths, &truth.identity().unwrap()).unwrap();
        index.catch_up(&truth).unwrap();
        truth.purge(&PurgeTarget::Memory(mid), 1_200).unwrap();

        let rep =
            finish_purge(&mut truth, &mut index, &mut None, &paths, 1_700_000_030_000).unwrap();
        assert!(rep.complete);
        assert_eq!(rep.vectors_cleaned, CleanupStepStatus::Done);
        assert!(!paths.vectors_dir().exists());
    }

    // 2. Active VectorStore from another SiltbedPaths is rejected before touching anything.
    {
        let tmp1 = tempfile::tempdir().unwrap();
        let tmp2 = tempfile::tempdir().unwrap();
        let paths1 = SiltbedPaths::from_root(tmp1.path().join("sb1"));
        let paths2 = SiltbedPaths::from_root(tmp2.path().join("sb2"));
        let mut truth1 = TruthStore::open_or_init(&paths1).unwrap();
        let truth2 = TruthStore::open_or_init(&paths2).unwrap();
        let pid1 = create_proj(&mut truth1, "/repo/p1", 1_000);
        let (mid1, _, _) = unwrap_written(
            truth1
                .remember(&base_project_req(pid1.as_str(), "M1", "Body1"), 1_100)
                .unwrap(),
        );
        let (mut index1, _) = IndexStore::open(&paths1, &truth1.identity().unwrap()).unwrap();
        index1.catch_up(&truth1).unwrap();
        truth1.purge(&PurgeTarget::Memory(mid1), 1_200).unwrap();

        let vs2 = VectorStore::open(&paths2, &truth2.identity().unwrap(), SPEC_A, DIMS).unwrap();
        let mut wrong = Some(vs2);
        assert!(matches!(
            finish_purge(
                &mut truth1,
                &mut index1,
                &mut wrong,
                &paths1,
                1_700_000_040_000
            ),
            Err(StoreError::UnsafePath {
                context: "purge_cleanup_vector_db"
            })
        ));
        assert_eq!(truth1.purge_cleanup_pending().unwrap(), Some(1_200));
    }

    // 3. Broken active VectorStore (busy WAL or corrupt meta) is dropped, set to None, and deleted.
    {
        let tmp = tempfile::tempdir().unwrap();
        let paths = SiltbedPaths::from_root(tmp.path().join("sb"));
        let mut truth = TruthStore::open_or_init(&paths).unwrap();
        let pid = create_proj(&mut truth, "/repo/broken-vec", 1_000);
        let (mid, _, _) = unwrap_written(
            truth
                .remember(&base_project_req(pid.as_str(), "M", "Doomed"), 1_100)
                .unwrap(),
        );
        let identity = truth.identity().unwrap();
        let (mut index, _) = IndexStore::open(&paths, &identity).unwrap();
        index.catch_up(&truth).unwrap();

        let mut vs = VectorStore::open(&paths, &identity, SPEC_A, DIMS).unwrap();
        vs.catch_up(&truth, 1_200).unwrap();
        let batch = vs.pending_texts(&truth, 10, 100_000).unwrap();
        let (vecs, _) = embed_batch(&vs, &batch, DIMS);
        vs.commit(&truth, vecs).unwrap();

        // Hold an open read transaction on the vector DB so WAL truncation fails during purge.
        let vec_db_path = paths.vectors_dir().join(format!("{SPEC_A}.db"));
        let reader =
            Connection::open_with_flags(&vec_db_path, OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
        reader
            .execute_batch("BEGIN DEFERRED; SELECT COUNT(*) FROM vectors;")
            .unwrap();

        truth.purge(&PurgeTarget::Memory(mid), 1_300).unwrap();
        let mut active = Some(vs);
        let rep = finish_purge(
            &mut truth,
            &mut index,
            &mut active,
            &paths,
            1_700_000_050_000,
        )
        .unwrap();
        drop(reader);

        assert!(rep.complete, "{rep:?}");
        assert_eq!(rep.vectors_cleaned, CleanupStepStatus::Done);
        assert!(
            active.is_none(),
            "broken vector store must be closed and cleared"
        );
        assert!(
            !vec_db_path.exists(),
            "broken vector store file must be removed"
        );
    }

    // 4. Fault at VectorsClean (both injected and read-only directory) retains pending flag.
    {
        let tmp = tempfile::tempdir().unwrap();
        let paths = SiltbedPaths::from_root(tmp.path().join("sb"));
        let mut truth = TruthStore::open_or_init(&paths).unwrap();
        let pid = create_proj(&mut truth, "/repo/fault-vec", 1_000);
        let (mid, _, _) = unwrap_written(
            truth
                .remember(&base_project_req(pid.as_str(), "M", "Body"), 1_100)
                .unwrap(),
        );
        let identity = truth.identity().unwrap();
        let (mut index, _) = IndexStore::open(&paths, &identity).unwrap();
        index.catch_up(&truth).unwrap();
        let vs_old = VectorStore::open(&paths, &identity, SPEC_B, DIMS).unwrap();
        drop(vs_old);

        truth.purge(&PurgeTarget::Memory(mid), 1_400).unwrap();

        let rep_inj = finish_purge_failing_at(
            Some(CleanupStep::VectorsClean),
            &mut truth,
            &mut index,
            &mut None,
            &paths,
            1_700_000_060_000,
        )
        .unwrap();
        assert!(!rep_inj.complete);
        assert_eq!(
            rep_inj.vectors_cleaned,
            CleanupStepStatus::Failed {
                reason: "injected_failure"
            }
        );
        assert_eq!(truth.purge_cleanup_pending().unwrap(), Some(1_400));

        // Real permission fault on vectors/ directory also keeps pending flag.
        {
            let _ro = ModeGuard::set(&paths.vectors_dir(), 0o500, 0o700);
            let rep_perm =
                finish_purge(&mut truth, &mut index, &mut None, &paths, 1_700_000_060_100).unwrap();
            assert!(!rep_perm.complete);
            assert!(matches!(
                rep_perm.vectors_cleaned,
                CleanupStepStatus::Failed { .. }
            ));
            assert_eq!(truth.purge_cleanup_pending().unwrap(), Some(1_400));
        }

        // Retry after restoring directory permissions completes and clears pending flag.
        let rep_ok =
            finish_purge(&mut truth, &mut index, &mut None, &paths, 1_700_000_060_200).unwrap();
        assert!(rep_ok.complete, "{rep_ok:?}");
        assert_eq!(rep_ok.vectors_cleaned, CleanupStepStatus::Done);
        assert_eq!(truth.purge_cleanup_pending().unwrap(), None);
        assert!(!paths.vectors_dir().join(format!("{SPEC_B}.db")).exists());
    }

    // 5. Truth-store errors during vector cleanup are never mistaken for vector-store errors
    //    (vector store stays intact and is not deleted).
    {
        let tmp = tempfile::tempdir().unwrap();
        let paths = SiltbedPaths::from_root(tmp.path().join("sb"));
        let mut truth = TruthStore::open_or_init(&paths).unwrap();
        let pid = create_proj(&mut truth, "/repo/truth-err", 1_000);
        unwrap_written(
            truth
                .remember(&base_project_req(pid.as_str(), "M", "Keep"), 1_100)
                .unwrap(),
        );
        let identity = truth.identity().unwrap();
        let mut vs = VectorStore::open(&paths, &identity, SPEC_A, DIMS).unwrap();
        vs.catch_up(&truth, 1_200).unwrap();
        let batch = vs.pending_texts(&truth, 10, 100_000).unwrap();
        let (vecs, _) = embed_batch(&vs, &batch, DIMS);
        vs.commit(&truth, vecs).unwrap();

        // Drop `events` table in truth to force a truth-side SQLite error inside clean_for_purge.
        truth
            .connection()
            .execute_batch("PRAGMA foreign_keys = OFF; DROP TABLE memory_versions;")
            .unwrap();
        let res = vs.clean_for_purge(&truth);
        assert!(matches!(
            res,
            Err(crate::vectors::VectorCleanError::Truth(_))
        ));
        assert!(paths.vectors_dir().join(format!("{SPEC_A}.db")).is_file());
    }
}

#[test]
fn duplicate_text_copies_vector_without_recomputing() {
    let tmp = tempfile::tempdir().unwrap();
    let paths = SiltbedPaths::from_root(tmp.path().join("sb"));
    let mut truth = TruthStore::open_or_init(&paths).unwrap();
    let pid = create_proj(&mut truth, "/repo/dup", 1_000);

    let shared_text = "Exact same repeated conversation text across sessions";
    ingest_one_event(
        &mut truth,
        &pid,
        "s1",
        "/logs/s1.jsonl",
        "k1",
        shared_text,
        Some(1_100),
        1_100,
    );
    ingest_one_event(
        &mut truth,
        &pid,
        "s2",
        "/logs/s2.jsonl",
        "k2",
        shared_text,
        Some(1_200),
        1_200,
    );

    let mut vs = VectorStore::open(&paths, &truth.identity().unwrap(), SPEC_A, DIMS).unwrap();
    vs.catch_up(&truth, 1_300).unwrap();

    // Commit first entity (computes 1 vector).
    let first = vs.pending_texts(&truth, 1, 100_000).unwrap();
    assert_eq!(first.len(), 1);
    let (vecs1, computed1) = embed_batch(&vs, &first, DIMS);
    assert_eq!(computed1, 1);
    vs.commit(&truth, vecs1).unwrap();

    // Commit second entity with identical text: vector_of_text hits and avoids recomputation.
    let second = vs.pending_texts(&truth, 1, 100_000).unwrap();
    assert_eq!(second.len(), 1);
    let (vecs2, computed2) = embed_batch(&vs, &second, DIMS);
    assert_eq!(computed2, 0);
    vs.commit(&truth, vecs2).unwrap();

    let prog = vs.progress().unwrap();
    assert_eq!(prog.entities_stored, 2);
    assert_eq!(prog.vectors_stored, 2);
    assert_eq!(
        vs.vector_of_text(&sha256(shared_text.as_bytes())).unwrap(),
        Some(fake_vector(shared_text, DIMS))
    );
}

#[test]
fn mark_failed_skips_after_three_failures_and_recovers_on_reset_or_edit() {
    let tmp = tempfile::tempdir().unwrap();
    let paths = SiltbedPaths::from_root(tmp.path().join("sb"));
    let mut truth = TruthStore::open_or_init(&paths).unwrap();
    let pid = create_proj(&mut truth, "/repo/fail", 1_000);

    let (mid, vid1, _) = unwrap_written(
        truth
            .remember(&base_project_req(pid.as_str(), "Flaky", "Initial"), 1_100)
            .unwrap(),
    );
    let entity = VectorEntity::Memory(mid.clone());

    let mut vs = VectorStore::open(&paths, &truth.identity().unwrap(), SPEC_A, DIMS).unwrap();
    vs.catch_up(&truth, 1_200).unwrap();

    // Failures 1 and 2 still allow pending_texts to return the entity.
    for _ in 0..2 {
        vs.mark_failed(&[entity.clone(), entity.clone()]).unwrap();
        assert_eq!(vs.progress().unwrap().skipped_entities, 0);
        assert_eq!(vs.pending_texts(&truth, 10, 100_000).unwrap().len(), 1);
    }

    // 3rd failure skips the entity and excludes it from pending counts and oldest_enqueued_at.
    vs.mark_failed(std::slice::from_ref(&entity)).unwrap();
    let prog = vs.progress().unwrap();
    assert_eq!(prog.skipped_entities, 1);
    assert_eq!(prog.pending_memories, 0);
    assert_eq!(prog.oldest_enqueued_at, None);
    assert_eq!(vs.pending_texts(&truth, 10, 100_000).unwrap(), Vec::new());

    // reset_failures makes it pending again.
    vs.reset_failures().unwrap();
    assert_eq!(vs.progress().unwrap().skipped_entities, 0);
    assert_eq!(vs.progress().unwrap().pending_memories, 1);
    assert_eq!(vs.pending_texts(&truth, 10, 100_000).unwrap().len(), 1);

    // Reaching 3 failures again, then editing the entity + catch_up also resets failures to 0.
    for _ in 0..3 {
        vs.mark_failed(std::slice::from_ref(&entity)).unwrap();
    }
    assert_eq!(vs.progress().unwrap().skipped_entities, 1);

    let mut upd = base_project_req(pid.as_str(), "Flaky", "Updated body");
    upd.memory_id = Some(mid);
    upd.expected_version = Some(vid1);
    let (_, vid2, _) = unwrap_written(truth.remember(&upd, 1_300).unwrap());

    vs.catch_up(&truth, 1_400).unwrap();
    assert_eq!(vs.progress().unwrap().skipped_entities, 0);
    assert_eq!(vs.progress().unwrap().pending_memories, 1);
    assert_eq!(vs.progress().unwrap().oldest_enqueued_at, Some(1_400));

    // Another edit while it is still waiting keeps the time it has been waiting since.
    let mut again = base_project_req(pid.as_str(), "Flaky", "Updated body, twice");
    again.memory_id = upd.memory_id.clone();
    again.expected_version = Some(vid2);
    unwrap_written(truth.remember(&again, 1_500).unwrap());
    vs.catch_up(&truth, 1_600).unwrap();
    assert_eq!(vs.progress().unwrap().oldest_enqueued_at, Some(1_400));
    assert_eq!(vs.pending_texts(&truth, 10, 100_000).unwrap().len(), 1);

    // Ensure direct connection helper compiles cleanly without warnings if inspected.
    let count: i64 = vs
        .connection()
        .query_row("SELECT COUNT(*) FROM pending", params![], |r| r.get(0))
        .unwrap();
    assert_eq!(count, 1);
}

#[test]
fn clean_for_purge_removes_stale_journal_and_fails_when_unremovable() {
    let tmp = tempfile::tempdir().unwrap();
    let paths = SiltbedPaths::from_root(tmp.path().join("sb"));
    let mut truth = TruthStore::open_or_init(&paths).unwrap();
    let pid = create_proj(&mut truth, "/repo/journal", 1_000);
    let (mid, _, _) = unwrap_written(
        truth
            .remember(&base_project_req(pid.as_str(), "M", "Doomed"), 1_100)
            .unwrap(),
    );
    let identity = truth.identity().unwrap();
    let (mut index, _) = IndexStore::open(&paths, &identity).unwrap();
    index.catch_up(&truth).unwrap();

    let mut vs = VectorStore::open(&paths, &identity, SPEC_A, DIMS).unwrap();
    vs.catch_up(&truth, 1_200).unwrap();
    let batch = vs.pending_texts(&truth, 10, 100_000).unwrap();
    let (vecs, _) = embed_batch(&vs, &batch, DIMS);
    vs.commit(&truth, vecs).unwrap();

    // Plant an unexpected `-journal` file for the active vector DB.
    let journal_path = paths.vectors_dir().join(format!("{SPEC_A}.db-journal"));
    fs::write(&journal_path, b"stale-rollback-journal-bytes").unwrap();

    truth.purge(&PurgeTarget::Memory(mid), 1_300).unwrap();
    let mut active = Some(vs);
    let rep = finish_purge(
        &mut truth,
        &mut index,
        &mut active,
        &paths,
        1_700_000_070_000,
    )
    .unwrap();
    assert!(rep.complete, "{rep:?}");
    assert_eq!(rep.vectors_cleaned, CleanupStepStatus::Done);
    assert!(active.is_some());
    assert!(
        !journal_path.exists(),
        "stale -journal next to active vector store must be deleted"
    );

    // A symlink at `<spec_id>.db-journal` cannot be removed safely and must fail this step.
    let (mid2, _, _) = unwrap_written(
        truth
            .remember(&base_project_req(pid.as_str(), "M2", "Doomed2"), 1_400)
            .unwrap(),
    );
    index.catch_up(&truth).unwrap();
    let outside = tmp.path().join("outside-journal-target");
    fs::write(&outside, b"do-not-delete").unwrap();
    symlink(&outside, &journal_path).unwrap();

    truth.purge(&PurgeTarget::Memory(mid2), 1_500).unwrap();
    let rep_fail = finish_purge(
        &mut truth,
        &mut index,
        &mut active,
        &paths,
        1_700_000_071_000,
    )
    .unwrap();
    assert!(!rep_fail.complete);
    assert!(
        matches!(rep_fail.vectors_cleaned, CleanupStepStatus::Failed { .. }),
        "unremovable -journal symlink must fail VectorsClean, got {:?}",
        rep_fail.vectors_cleaned
    );
    assert_eq!(fs::read(&outside).unwrap(), b"do-not-delete");
    fs::remove_file(&journal_path).unwrap();

    // A regular `-journal` in a read-only vectors directory also fails this step.
    fs::write(&journal_path, b"locked-journal").unwrap();
    {
        let _ro = ModeGuard::set(&paths.vectors_dir(), 0o500, 0o700);
        let rep_ro = finish_purge(
            &mut truth,
            &mut index,
            &mut active,
            &paths,
            1_700_000_072_000,
        )
        .unwrap();
        assert!(!rep_ro.complete);
        assert!(
            matches!(rep_ro.vectors_cleaned, CleanupStepStatus::Failed { .. }),
            "unremovable -journal in ro dir must fail VectorsClean, got {:?}",
            rep_ro.vectors_cleaned
        );
    }
    let rep_ok = finish_purge(
        &mut truth,
        &mut index,
        &mut active,
        &paths,
        1_700_000_073_000,
    )
    .unwrap();
    assert!(rep_ok.complete, "{rep_ok:?}");
    assert!(!journal_path.exists());
}

#[test]
fn commit_records_seen_position_so_lost_truth_commit_triggers_resync() {
    let tmp = tempfile::tempdir().unwrap();
    let paths = SiltbedPaths::from_root(tmp.path().join("sb"));
    let mut truth = TruthStore::open_or_init(&paths).unwrap();
    let pid = create_proj(&mut truth, "/repo/seen", 1_000);

    let (mid, vid1, _) = unwrap_written(
        truth
            .remember(&base_project_req(pid.as_str(), "Title", "Body v1"), 1_100)
            .unwrap(),
    );

    let mut vs = VectorStore::open(&paths, &truth.identity().unwrap(), SPEC_A, DIMS).unwrap();
    // Catch up to seq N (entity is now pending).
    vs.catch_up(&truth, 1_200).unwrap();
    assert_eq!(vs.progress().unwrap().pending_memories, 1);

    // Snapshot truth store at seq N (same store_epoch) before committing N+1.
    let copy_dir = tmp.path().join("truth-at-n");
    fs::create_dir_all(&copy_dir).unwrap();
    let _: i64 = truth
        .connection()
        .query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |r| r.get(0))
        .unwrap();
    let snapshot_db = copy_dir.join("store.db");
    fs::copy(paths.store_db(), &snapshot_db).unwrap();

    // Advance truth to seq N+1 without calling catch_up on the vector store.
    let mut upd = base_project_req(pid.as_str(), "Title", "Body v2");
    upd.memory_id = Some(mid.clone());
    upd.expected_version = Some(vid1);
    unwrap_written(truth.remember(&upd, 1_300).unwrap());

    // Read current text (sees N+1) and commit vectors.
    let batch = vs.pending_texts(&truth, 10, 100_000).unwrap();
    assert_eq!(batch.len(), 1);
    let (vecs, _) = embed_batch(&vs, &batch, DIMS);
    assert_eq!(
        vs.commit(&truth, vecs).unwrap(),
        CommitReport {
            committed: 1,
            stale: 0
        }
    );
    assert_eq!(vs.progress().unwrap().pending_memories, 0);

    // Simulate truth losing its last commit: swap back the seq N copy (same store_epoch).
    drop(truth);
    for sidecar in [paths.store_db_wal(), paths.store_db_shm()] {
        let _ = fs::remove_file(sidecar);
    }
    fs::copy(&snapshot_db, paths.store_db()).unwrap();

    let truth_n = TruthStore::open_or_init(&paths).unwrap();
    vs.catch_up(&truth_n, 1_400).unwrap();
    assert_eq!(
        vs.progress().unwrap().pending_memories,
        1,
        "entity must be re-enqueued after truth lost the commit seen during vector commit"
    );
    let pending = vs.pending_texts(&truth_n, 10, 100_000).unwrap();
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0].entity, VectorEntity::Memory(mid));
}

#[test]
fn vector_of_text_returns_none_for_malformed_or_zero_vectors_and_keeps_sqlite_errors() {
    let tmp = tempfile::tempdir().unwrap();
    let paths = SiltbedPaths::from_root(tmp.path().join("sb"));
    let truth = TruthStore::open_or_init(&paths).unwrap();
    let vs = VectorStore::open(&paths, &truth.identity().unwrap(), SPEC_A, DIMS).unwrap();

    let wrong_len_hash = sha256(b"wrong-len");
    let nan_hash = sha256(b"non-finite-nan");
    let inf_hash = sha256(b"non-finite-inf");
    let zero_hash = sha256(b"zero-norm");
    let good_hash = sha256(b"good-vec");

    let good_vec = fake_vector("good-vec", DIMS);
    let rows: [(&str, &[u8; 32], Vec<u8>); 5] = [
        ("e1", &wrong_len_hash, vec![1u8, 2, 3]),
        ("e2", &nan_hash, vector_le_bytes(&[f32::NAN, 0.5, 0.5, 0.5])),
        (
            "e3",
            &inf_hash,
            vector_le_bytes(&[f32::INFINITY, 0.5, 0.5, 0.5]),
        ),
        ("e4", &zero_hash, vector_le_bytes(&[0.0; DIMS])),
        ("e5", &good_hash, vector_le_bytes(&good_vec)),
    ];
    for (eid, hash, blob) in rows {
        vs.connection()
            .execute(
                "INSERT INTO vectors(entity, entity_id, version_id, chunk_no, part_no, text_hash, vector)
                 VALUES ('event', ?1, '', 0, 0, ?2, ?3)",
                params![eid, hash.as_slice(), blob],
            )
            .unwrap();
    }

    assert_eq!(vs.vector_of_text(&wrong_len_hash).unwrap(), None);
    assert_eq!(vs.vector_of_text(&nan_hash).unwrap(), None);
    assert_eq!(vs.vector_of_text(&inf_hash).unwrap(), None);
    assert_eq!(vs.vector_of_text(&zero_hash).unwrap(), None);
    assert_eq!(vs.vector_of_text(&good_hash).unwrap(), Some(good_vec));

    // Real SQLite errors must still propagate as Err.
    vs.connection().execute("DROP TABLE vectors", []).unwrap();
    assert!(vs.vector_of_text(&good_hash).is_err());
}
