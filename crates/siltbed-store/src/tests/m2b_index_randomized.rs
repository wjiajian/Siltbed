//! Randomized incremental-vs-rebuild equivalence tests for `index.db` (§3.7, §4 M2b).
//!
//! Directly reuses `tests/m2a_randomized.rs` world state and all L1/L2/verify/purge actions
//! across multiple fixed seeds, asserting every N steps that incremental `IndexStore::catch_up`
//! matches a brand-new `IndexStore::rebuild` row-for-row (ignoring `docid`) and that `recall`
//! never returns entities absent from `store.db`.

use std::time::Instant;

use super::m2a_randomized::{
    M2aCounters, World, step_classify_unassigned, step_fork_event, step_human_or_agent_l2,
    step_ingest_new, step_purge_any, step_remember, step_replay_existing, step_rescan_after_purge,
    step_verify, step_version_upgrade_or_late_author,
};
use super::m2b_index::normalized_index_rows;
use super::randomized::{MemorySnap, XorShift64, load_all_memories};
use crate::{IndexStore, RecallHitItem, RecallOutcome, RecallRequest, TruthStore, recall};

fn assert_incremental_equals_rebuild(
    truth: &TruthStore,
    incremental: &mut IndexStore,
    seed: u64,
    step: usize,
) {
    let _ = incremental.catch_up(truth).unwrap();

    let mut fresh =
        IndexStore::open_in_memory(&truth.store_id().unwrap(), truth.store_epoch().unwrap())
            .unwrap();
    let rebuild_rep = fresh.rebuild(truth).unwrap();

    assert_eq!(
        incremental.applied_seq().unwrap(),
        rebuild_rep.applied_seq,
        "seed {seed:#x} step {step}: applied_seq diverged"
    );
    assert_eq!(
        normalized_index_rows(incremental),
        normalized_index_rows(&fresh),
        "seed {seed:#x} step {step}: incremental index diverged from full rebuild"
    );
    for (label, idx) in [("incremental", &*incremental), ("rebuild", &fresh)] {
        let bad_sign: i64 = idx
            .connection()
            .query_row(
                "SELECT COUNT(*) FROM docs
                 WHERE (entity = 'memory' AND docid >= 0) OR (entity = 'event' AND docid <= 0)",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(
            bad_sign, 0,
            "seed {seed:#x} step {step} ({label}): violated signed docid invariant"
        );
    }
}

fn assert_recall_only_returns_live_truth_entities(
    truth: &TruthStore,
    index: &IndexStore,
    query: &str,
    now_ms: i64,
    step: usize,
) {
    let req = RecallRequest {
        queries: vec![query.to_string()],
        limit: 20,
        ..RecallRequest::default()
    };
    let RecallOutcome::Ok(res) = recall(truth, index, &req, now_ms).unwrap() else {
        panic!("step {step}: unexpected InvalidRequest for {query:?}");
    };
    let conn = truth.connection();
    for hit in res.hits {
        match hit.item {
            RecallHitItem::Memory(m) => {
                let live: i64 = conn
                    .query_row(
                        "SELECT COUNT(*) FROM memories
                         WHERE id = ?1 AND archived_at IS NULL AND superseded_by IS NULL",
                        [m.memory_id.as_str()],
                        |r| r.get(0),
                    )
                    .unwrap();
                assert_eq!(
                    live, 1,
                    "step {step}: recall returned non-live memory {}",
                    m.memory_id
                );
            }
            RecallHitItem::Event(e) => {
                let live: i64 = conn
                    .query_row(
                        "SELECT COUNT(*) FROM events WHERE id = ?1",
                        [e.event_id.as_str()],
                        |r| r.get(0),
                    )
                    .unwrap();
                assert_eq!(
                    live, 1,
                    "step {step}: recall returned deleted event {}",
                    e.event_id
                );
            }
        }
    }
}

fn run_seed(seed: u64, steps: usize, counters: &mut M2aCounters) {
    let mut truth = TruthStore::open_in_memory().unwrap();
    let mut index =
        IndexStore::open_in_memory(&truth.store_id().unwrap(), truth.store_epoch().unwrap())
            .unwrap();
    let mut world = World::new(&mut truth);
    let mut rng = XorShift64(seed);

    for i in 0..6usize {
        step_ingest_new(
            &mut truth,
            &mut world,
            &mut rng,
            counters,
            10_000 + i64::try_from(i).unwrap() * 10,
        );
    }
    assert_incremental_equals_rebuild(&truth, &mut index, seed, 0);

    for step in 1..=steps {
        let now_ms = 20_000 + i64::try_from(step).unwrap() * 10;
        let mems_map = load_all_memories(&truth);
        let mut mem_list: Vec<MemorySnap> = mems_map.values().cloned().collect();
        mem_list.sort_by(|a, b| a.id.cmp(&b.id));

        match rng.next_usize(18) {
            0 | 1 => step_ingest_new(&mut truth, &mut world, &mut rng, counters, now_ms),
            2 => step_replay_existing(&mut truth, &mut world, &mut rng, counters, now_ms),
            3 => step_version_upgrade_or_late_author(
                &mut truth, &mut world, &mut rng, counters, now_ms,
            ),
            4 => step_fork_event(&mut truth, &mut world, &mut rng, counters, now_ms),
            5 => step_classify_unassigned(&mut truth, &mut world, counters, now_ms),
            6 | 7 => step_verify(
                &mut truth, &mut world, &mut rng, &mem_list, counters, now_ms,
            ),
            8..=10 => step_remember(
                &mut truth, &mut world, &mut rng, &mem_list, counters, step, now_ms,
            ),
            11..=14 => {
                let _ = step_human_or_agent_l2(&mut truth, &mut rng, &mem_list, counters, now_ms);
            }
            15 | 16 => {
                let _ = step_purge_any(
                    &mut truth, &mut world, &mut rng, &mem_list, counters, now_ms,
                );
            }
            _ => step_rescan_after_purge(&mut truth, &mut world, &mut rng, counters, now_ms),
        }

        // Also test recall while index is intentionally lagging BEFORE catch_up.
        if step % 15 == 7 {
            assert_recall_only_returns_live_truth_entities(&truth, &index, "记住", now_ms, step);
        }

        // Every 15 steps (and on the final step), catch up incrementally and assert exact
        // row-for-row equivalence against a brand-new full rebuild.
        if step % 15 == 0 || step == steps {
            assert_incremental_equals_rebuild(&truth, &mut index, seed, step);
            assert_recall_only_returns_live_truth_entities(&truth, &index, "记住", now_ms, step);
            assert_recall_only_returns_live_truth_entities(&truth, &index, "cargo", now_ms, step);
        }

        counters.total_steps += 1;
    }
}

#[test]
fn m2b_randomized_incremental_catch_up_equals_full_rebuild() {
    let start = Instant::now();
    let seeds = [
        0x2026_1223_0000_0001_u64,
        0xFEED_FACE_DEAD_BEEF_u64,
        0x1357_9BDF_2468_ACE0_u64,
    ];
    let mut counters = M2aCounters::default();
    for seed in seeds {
        run_seed(seed, 240, &mut counters);
    }
    eprintln!(
        "m2b randomized index equivalence ({:?}): {:?}",
        start.elapsed(),
        counters
    );

    assert!(counters.total_steps >= 720);
    assert!(counters.ingest_new > 0);
    assert!(counters.version_upgrade > 0);
    assert!(counters.fork_event > 0);
    assert!(counters.classify_project > 0);
    assert!(counters.remember_create > 0);
    assert!(counters.human_approve > 0);
    assert!(counters.human_archive > 0);
    assert!(counters.purge_memory > 0);
    assert!(counters.purge_event > 0);
    assert!(counters.purge_session > 0);
    assert!(counters.purge_project > 0);
}
