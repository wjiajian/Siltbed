#![allow(clippy::too_many_lines)]

//! Tests for `VectorStore::search`, `recall_with_semantic`, RRF merge, truth-store filtering,
//! deduplication, and semantic/keyword cursor pagination (`docs/MODULES_AND_ACCESS.md` §4.6).

use std::collections::HashSet;

use siltbed_core::hash::sha256;
use siltbed_core::ids::{EventId, MemoryId, ProjectId};
use siltbed_core::model::{Category, Lifecycle, MatchQuality, Scope, Stance};
use siltbed_core::paths::SiltbedPaths;
use siltbed_core::recall::{
    ExcludeSession, RecallInvalidReason, RecallProjectFilter, SEMANTIC_MAX_CANDIDATES,
    compute_rrf_score,
};
use siltbed_core::trust::WriteActor;

use super::m2a_ingest::{make_cursor, make_event, make_session, unwrap_resolved};
use super::{approve_head, base_project_req, unwrap_written};
use crate::{
    ArchiveOutcome, ArchiveRequest, EntityVectors, IndexStore, IngestBatch, IngestOutcome,
    PartVector, ProjectIdentity, PurgeOutcome, PurgePlanOutcome, PurgeTarget, RecallHitItem,
    RecallOutcome, RecallRequest, RecallResult, SemanticRecallInput, StoreError, TruthStore,
    VectorEntity, VectorHit, VectorStore, recall, recall_with_semantic,
};

const SPEC_A: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const SPEC_B: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
const DIMS: usize = 4;

fn unit_vec(raw: [f32; DIMS]) -> Vec<f32> {
    let norm = raw
        .iter()
        .map(|&v| f64::from(v) * f64::from(v))
        .sum::<f64>()
        .sqrt();
    raw.into_iter()
        .map(|v| {
            #[allow(clippy::cast_possible_truncation)]
            {
                (f64::from(v) / norm) as f32
            }
        })
        .collect()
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
fn add_approved_memory(
    truth: &mut TruthStore,
    project_id: Option<ProjectId>,
    topic_key: &str,
    title: &str,
    body: &str,
    expires_at: Option<i64>,
    now_ms: i64,
) -> (MemoryId, String) {
    let mut req = base_project_req(
        project_id.as_ref().map_or("unused", ProjectId::as_str),
        title,
        body,
    );
    if project_id.is_some() {
        req.scope = Scope::Project;
        req.project_id = project_id;
    } else {
        req.scope = Scope::Global;
        req.project_id = None;
    }
    req.topic_key = Some(topic_key.to_string());
    req.category = Category::Decision;
    req.stance = Stance::Affirmed;
    req.lifecycle = if expires_at.is_some() {
        Lifecycle::Handoff
    } else {
        Lifecycle::Durable
    };
    req.expires_at = expires_at;
    let (mid, vid, _) = unwrap_written(truth.remember(&req, now_ms).unwrap());
    approve_head(truth, &mid, &vid, now_ms + 1);
    (mid, vid.as_str().to_string())
}

#[allow(clippy::too_many_arguments)]
fn ingest_event(
    truth: &mut TruthStore,
    project_id: Option<ProjectId>,
    provider: &str,
    session_id: &str,
    locator: &str,
    dedupe_key: &str,
    ordinal: i64,
    text: &str,
    occurred_at: i64,
    now_ms: i64,
) -> EventId {
    let mut ev = make_event(provider, session_id, dedupe_key, ordinal, text);
    ev.occurred_at = Some(occurred_at);
    let mut sess = make_session(session_id);
    sess.project_id = project_id;
    let batch = IngestBatch {
        provider: provider.into(),
        locator: locator.into(),
        fingerprint: Some("0123456789abcdef".into()),
        expected_cursor: None,
        next_cursor: make_cursor(u64::try_from(ordinal + 10).unwrap()),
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

fn unwrap_ok(outcome: RecallOutcome) -> RecallResult {
    match outcome {
        RecallOutcome::Ok(r) => r,
        other @ RecallOutcome::InvalidRequest(_) => {
            panic!("expected RecallOutcome::Ok, got {other:?}")
        }
    }
}

fn hit_id(hit: &RecallHitItem) -> String {
    match hit {
        RecallHitItem::Memory(m) => format!("m:{}", m.memory_id),
        RecallHitItem::Event(e) => format!("e:{}", e.event_id),
    }
}

#[test]
fn vector_store_search_filters_threshold_dedupes_per_entity_version_and_breaks_ties() {
    let tmp = tempfile::tempdir().unwrap();
    let paths = SiltbedPaths::from_root(tmp.path().join("sb"));
    let mut truth = TruthStore::open_or_init(&paths).unwrap();
    let p1 = create_proj(&mut truth, "/repo/vs", 1_000);

    let (m1, m1_v1) =
        add_approved_memory(&mut truth, Some(p1.clone()), "t/1", "M1", "b1", None, 1_000);
    let (m2, m2_v1) =
        add_approved_memory(&mut truth, Some(p1.clone()), "t/2", "M2", "b2", None, 1_010);
    // Long multi-chunk event (> 1200 chars -> 2 chunks).
    let long_ev_text = format!(
        "{} {}",
        "chunk0word ".repeat(140),
        "chunk1word ".repeat(140)
    );
    let ev1 = ingest_event(
        &mut truth,
        Some(p1),
        "claude_code",
        "s1",
        "/tmp/loc1",
        "dk-long",
        1,
        &long_ev_text,
        2_000,
        2_000,
    );

    let identity = truth.identity().unwrap();
    let mut vs = VectorStore::open(&paths, &identity, SPEC_A, DIMS).unwrap();
    vs.catch_up(&truth, 3_000).unwrap();

    let batch = vs.pending_texts(&truth, 10, 100_000).unwrap();
    let q0 = unit_vec([1.0, 0.0, 0.0, 0.0]);
    let q1 = unit_vec([0.0, 1.0, 0.0, 0.0]);
    let low = unit_vec([0.0, 0.0, 1.0, 0.0]);
    let mid = unit_vec([0.8, 0.6, 0.0, 0.0]); // dot(q0)=0.8, dot(q1)=0.6

    let mut done = Vec::new();
    for item in batch {
        let mut parts = Vec::new();
        match &item.entity {
            VectorEntity::Memory(id) if *id == m1 => {
                // Two parts for the same memory version: part 0 matches q1 (1.0), part 1 is low (0.0).
                parts.push(PartVector {
                    version_id: m1_v1.clone(),
                    chunk_no: 0,
                    part_no: 0,
                    text_hash: sha256(b"m1-p0"),
                    vector: q1.clone(),
                });
                parts.push(PartVector {
                    version_id: m1_v1.clone(),
                    chunk_no: 0,
                    part_no: 1,
                    text_hash: sha256(b"m1-p1"),
                    vector: low.clone(),
                });
            }
            VectorEntity::Memory(id) if *id == m2 => {
                // Identical 1.0 similarity to q0 to verify tie-breaking against m1.
                parts.push(PartVector {
                    version_id: m2_v1.clone(),
                    chunk_no: 0,
                    part_no: 0,
                    text_hash: sha256(b"m2-p0"),
                    vector: q0.clone(),
                });
            }
            VectorEntity::Event(id) if *id == ev1 => {
                // Chunk 0 is orthogonal (below threshold), chunk 1 matches q0 at 0.8.
                assert!(item.chunks.len() >= 2);
                parts.push(PartVector {
                    version_id: String::new(),
                    chunk_no: 0,
                    part_no: 0,
                    text_hash: sha256(b"ev1-c0"),
                    vector: low.clone(),
                });
                parts.push(PartVector {
                    version_id: String::new(),
                    chunk_no: 1,
                    part_no: 0,
                    text_hash: sha256(b"ev1-c1"),
                    vector: mid.clone(),
                });
            }
            _ => unreachable!(),
        }
        done.push(EntityVectors {
            entity: item.entity,
            texts_hash: item.texts_hash,
            parts,
        });
    }
    assert_eq!(vs.commit(&truth, done).unwrap().committed, 3);

    // Search with two queries at threshold 0.75: m1 (1.0 via q1), m2 (1.0 via q0), ev1 chunk 1 (0.8 via q0).
    let hits = vs.search(&[q0.clone(), q1.clone()], 0.75, None).unwrap();
    assert_eq!(hits.len(), 3);
    // m1 and m2 tie at 1.0, so they are ordered deterministically by entity ID.
    let mut expected_top2 = [
        VectorEntity::Memory(m1.clone()),
        VectorEntity::Memory(m2.clone()),
    ];
    expected_top2.sort();
    assert_eq!(hits[0].entity, expected_top2[0]);
    assert_eq!(hits[1].entity, expected_top2[1]);
    let m1_hit = hits
        .iter()
        .find(|h| h.entity == VectorEntity::Memory(m1.clone()))
        .unwrap();
    assert_eq!(m1_hit.query_index, 1);
    assert_eq!(m1_hit.version_id, m1_v1);
    assert_eq!(hits[2].entity, VectorEntity::Event(ev1));
    assert_eq!(hits[2].chunk_no, 1);
    assert_eq!(hits[2].query_index, 0);
    assert!((hits[2].similarity - 0.8).abs() < 1e-6);

    // Higher threshold (0.9) excludes ev1 (0.8).
    let strict = vs.search(&[q0.clone(), q1], 0.9, None).unwrap();
    assert_eq!(strict.len(), 2);

    // Invalid query dimensions or non-finite values return an error.
    assert!(matches!(
        vs.search(&[vec![1.0, 0.0]], 0.5, None),
        Err(StoreError::VectorStore {
            reason: "query_vector_invalid"
        })
    ));
    assert!(matches!(
        vs.search(&[vec![f32::NAN; DIMS]], 0.5, None),
        Err(StoreError::VectorStore {
            reason: "query_vector_invalid"
        })
    ));
    assert_eq!(vs.search(&[], 0.5, None).unwrap(), Vec::<VectorHit>::new());
}

#[test]
fn baseline_recall_without_semantic_is_byte_for_byte_identical_and_omits_semantic_field() {
    let tmp = tempfile::tempdir().unwrap();
    let paths = SiltbedPaths::from_root(tmp.path().join("sb"));
    let mut truth = TruthStore::open_or_init(&paths).unwrap();
    let p1 = create_proj(&mut truth, "/repo/base", 1_000);
    add_approved_memory(
        &mut truth,
        Some(p1.clone()),
        "t/wal",
        "SQLite WAL durability",
        "Always run WAL checkpoints before backup.",
        None,
        1_000,
    );
    let (mut index, _) = IndexStore::open(&paths, &truth.identity().unwrap()).unwrap();
    index.catch_up(&truth).unwrap();

    let req = RecallRequest {
        queries: vec!["WAL durability".into()],
        projects: RecallProjectFilter::Only(p1),
        limit: 10,
        ..RecallRequest::default()
    };

    let old_out = recall(&truth, &index, &req, 2_000).unwrap();
    let new_none = recall_with_semantic(&truth, &index, &req, 2_000, None).unwrap();
    let old_bytes = serde_json::to_vec(&old_out).unwrap();
    let new_bytes = serde_json::to_vec(&new_none).unwrap();
    assert_eq!(old_bytes, new_bytes);
    let json_val: serde_json::Value = serde_json::from_slice(&new_bytes).unwrap();
    assert!(json_val["detail"].get("semantic").is_none());
}

#[test]
fn keyword_empty_abstains_even_with_top_vector_candidates_and_reports_semantic_true() {
    let tmp = tempfile::tempdir().unwrap();
    let paths = SiltbedPaths::from_root(tmp.path().join("sb"));
    let mut truth = TruthStore::open_or_init(&paths).unwrap();
    let p1 = create_proj(&mut truth, "/repo/empty", 1_000);
    let (m1, v1) = add_approved_memory(
        &mut truth,
        Some(p1.clone()),
        "t/other",
        "Rust ownership",
        "Borrow checker guarantees memory safety.",
        None,
        1_000,
    );
    let (mut index, _) = IndexStore::open(&paths, &truth.identity().unwrap()).unwrap();
    index.catch_up(&truth).unwrap();

    let vec_hits = vec![VectorHit {
        entity: VectorEntity::Memory(m1),
        version_id: v1,
        chunk_no: 0,
        query_index: 0,
        similarity: 1.0,
    }];
    let req = RecallRequest {
        queries: vec!["nonexistent_xylophone_token".into()],
        projects: RecallProjectFilter::Only(p1),
        limit: 10,
        ..RecallRequest::default()
    };

    let res = unwrap_ok(
        recall_with_semantic(
            &truth,
            &index,
            &req,
            2_000,
            Some(SemanticRecallInput {
                spec_id: SPEC_A,
                threshold: 0.5,
                hits: &vec_hits,
            }),
        )
        .unwrap(),
    );
    assert_eq!(res.hits.len(), 0);
    assert_eq!(res.match_quality, Some(MatchQuality::None));
    assert_eq!(res.semantic, Some(true));
}

#[test]
fn rrf_merge_keeps_keyword_excerpt_adds_zero_coverage_vector_hit_and_handles_multi_chunk_events() {
    let tmp = tempfile::tempdir().unwrap();
    let paths = SiltbedPaths::from_root(tmp.path().join("sb"));
    let mut truth = TruthStore::open_or_init(&paths).unwrap();
    let p1 = create_proj(&mut truth, "/repo/rrf", 1_000);

    // m_kw: matched by keyword rank 1 AND semantic rank 2.
    let (m_kw, v_kw) = add_approved_memory(
        &mut truth,
        Some(p1.clone()),
        "t/kw",
        "WAL checkpoint tuning",
        "Configure WAL checkpoint interval to 1000 pages for steady flush latency.",
        None,
        1_000,
    );
    // m_sem_only: zero keyword overlap (coverage = 0.0 < MIN_HIT_COVERAGE), semantic rank 1!
    let (m_sem_only, v_sem_only) = add_approved_memory(
        &mut truth,
        Some(p1.clone()),
        "t/sem",
        "Journal compaction strategy",
        "Keep write-ahead log segments compact by truncating periodically.",
        None,
        1_010,
    );
    // Multi-chunk event where chunk 1 has no keyword overlap and matches semantically at rank 3.
    let chunk0 = "alpha_padding ".repeat(88); // ~1232 chars -> chunk 1 starts around char ~1050
    let chunk1_marker = "SECOND_CHUNK_SEMANTIC_START durable journal flushing details";
    let ev_text = format!("{chunk0}{chunk1_marker}");
    let ev_multi = ingest_event(
        &mut truth,
        Some(p1.clone()),
        "claude_code",
        "s1",
        "/tmp/ev-multi",
        "dk-multi",
        1,
        &ev_text,
        1_500,
        1_500,
    );

    let (mut index, _) = IndexStore::open(&paths, &truth.identity().unwrap()).unwrap();
    index.catch_up(&truth).unwrap();

    // Include a punctuation-only query at index 0 alongside the real query at index 1 to ensure
    // `query_index` mapping never panics or mis-indexes `Ranking::queries`.
    let vec_hits = vec![
        VectorHit {
            entity: VectorEntity::Memory(m_sem_only.clone()),
            version_id: v_sem_only,
            chunk_no: 0,
            query_index: 0, // points to punctuation-only query
            similarity: 0.99,
        },
        VectorHit {
            entity: VectorEntity::Memory(m_kw.clone()),
            version_id: v_kw,
            chunk_no: 0,
            query_index: 1,
            similarity: 0.95,
        },
        VectorHit {
            entity: VectorEntity::Event(ev_multi.clone()),
            version_id: String::new(),
            chunk_no: 1,
            query_index: 1,
            similarity: 0.90,
        },
    ];

    let req = RecallRequest {
        queries: vec!["!!!".into(), "WAL checkpoint".into()],
        projects: RecallProjectFilter::Only(p1),
        limit: 10,
        ..RecallRequest::default()
    };
    let res = unwrap_ok(
        recall_with_semantic(
            &truth,
            &index,
            &req,
            2_000,
            Some(SemanticRecallInput {
                spec_id: SPEC_A,
                threshold: 0.5,
                hits: &vec_hits,
            }),
        )
        .unwrap(),
    );
    assert_eq!(res.semantic, Some(true));
    assert_eq!(res.match_quality, Some(MatchQuality::Strong));
    assert_eq!(res.hits.len(), 3);

    // m_kw is in both lists (kw=1, sem=2) -> highest RRF score.
    let expected_kw_score = compute_rrf_score(Some(1), Some(2));
    let expected_sem_score = compute_rrf_score(None, Some(1));
    let expected_ev_score = compute_rrf_score(None, Some(3));

    assert_eq!(hit_id(&res.hits[0].item), format!("m:{m_kw}"));
    assert!((res.hits[0].score - expected_kw_score).abs() < 1e-12);
    assert!(res.hits[0].coverage >= 0.9);

    assert_eq!(hit_id(&res.hits[1].item), format!("m:{m_sem_only}"));
    assert!((res.hits[1].score - expected_sem_score).abs() < 1e-12);
    assert_eq!(res.hits[1].coverage, 0.0);
    if let RecallHitItem::Memory(m) = &res.hits[1].item {
        assert_eq!(m.snippet.char_start, 0);
        assert!(m.snippet.text.starts_with("Journal compaction strategy"));
    } else {
        panic!("expected memory hit");
    }

    assert_eq!(hit_id(&res.hits[2].item), format!("e:{ev_multi}"));
    assert!((res.hits[2].score - expected_ev_score).abs() < 1e-12);
    assert_eq!(res.hits[2].coverage, 0.0);
    if let RecallHitItem::Event(e) = &res.hits[2].item {
        // Excerpt must start inside chunk 1 (char_start > 0), not chunk 0!
        assert!(
            e.snippet.char_start > 1_000,
            "char_start={}",
            e.snippet.char_start
        );
        assert!(
            e.snippet.text.contains("SECOND_CHUNK_SEMANTIC_START"),
            "snippet={}",
            e.snippet.text
        );
    } else {
        panic!("expected event hit");
    }
}

#[test]
fn vector_hits_never_leak_deleted_archived_expired_other_project_or_excluded_session() {
    let tmp = tempfile::tempdir().unwrap();
    let paths = SiltbedPaths::from_root(tmp.path().join("sb"));
    let mut truth = TruthStore::open_or_init(&paths).unwrap();
    let p1 = create_proj(&mut truth, "/repo/p1", 1_000);
    let p2 = create_proj(&mut truth, "/repo/p2", 1_000);

    // Surviving keyword anchor in p1 so keyword search produces Strong quality.
    let (m_anchor, _) = add_approved_memory(
        &mut truth,
        Some(p1.clone()),
        "t/anchor",
        "Anchor wal topic",
        "Wal anchor text in project one.",
        None,
        1_000,
    );
    // 1. Deleted (purged) memory.
    let (m_deleted, v_deleted) = add_approved_memory(
        &mut truth,
        Some(p1.clone()),
        "t/del",
        "Deleted secret",
        "Should never appear after purge.",
        None,
        1_010,
    );
    // 2. Archived memory.
    let (m_archived, v_archived) = add_approved_memory(
        &mut truth,
        Some(p1.clone()),
        "t/arch",
        "Archived note",
        "Should never appear once archived.",
        None,
        1_020,
    );
    // 3. Expired handoff memory (expires_at = 2_000, queried at now_ms = 5_000).
    let (m_expired, v_expired) = add_approved_memory(
        &mut truth,
        Some(p1.clone()),
        "t/exp",
        "Expired handoff",
        "Should never appear after expiry.",
        Some(2_000),
        1_030,
    );
    // 4. Other project memory.
    let (m_other_proj, v_other_proj) = add_approved_memory(
        &mut truth,
        Some(p2.clone()),
        "t/p2",
        "Project two secret",
        "Belongs exclusively to project two.",
        None,
        1_040,
    );
    // 5. Excluded session event in p1.
    let ev_excluded = ingest_event(
        &mut truth,
        Some(p1.clone()),
        "claude_code",
        "sess-excluded",
        "/tmp/excl",
        "dk-excl",
        1,
        "Message from the excluded current session.",
        1_050,
        1_050,
    );
    // 6. Unassigned/global memory (docs.project_id IS NULL) MUST pass coarse docs filter!
    let (m_global, v_global) = add_approved_memory(
        &mut truth,
        None,
        "t/global",
        "Global convention",
        "Global memory has null project_id and must survive coarse filter.",
        None,
        1_060,
    );

    // Index BEFORE archiving/purging so stale rows even exist in `docs` if index lags!
    let (mut index, _) = IndexStore::open(&paths, &truth.identity().unwrap()).unwrap();
    index.catch_up(&truth).unwrap();

    // Archive m_archived.
    assert!(matches!(
        truth
            .archive(
                &ArchiveRequest {
                    memory_id: m_archived.clone(),
                    actor: WriteActor::Human,
                    expected_version: None,
                    reason: "archive for test".into(),
                },
                3_000
            )
            .unwrap(),
        ArchiveOutcome::Archived { .. }
    ));

    // Purge m_deleted (do NOT catch up index so `docs` still has m_deleted, proving truth-store gate!).
    let PurgePlanOutcome::Planned(plan) = truth
        .plan_purge(&PurgeTarget::Memory(m_deleted.clone()))
        .unwrap()
    else {
        panic!("expected plan");
    };
    assert!(matches!(
        truth
            .purge_planned(
                &PurgeTarget::Memory(m_deleted.clone()),
                &plan.plan_token,
                3_010
            )
            .unwrap(),
        PurgeOutcome::Purged(_)
    ));

    // Put all forbidden entities at rank 1..5 in vector hits, plus a nonexistent doc, plus m_global.
    let vec_hits = vec![
        VectorHit {
            entity: VectorEntity::Memory(m_deleted.clone()),
            version_id: v_deleted,
            chunk_no: 0,
            query_index: 0,
            similarity: 1.0,
        },
        VectorHit {
            entity: VectorEntity::Memory(m_archived.clone()),
            version_id: v_archived,
            chunk_no: 0,
            query_index: 0,
            similarity: 0.99,
        },
        VectorHit {
            entity: VectorEntity::Memory(m_expired.clone()),
            version_id: v_expired,
            chunk_no: 0,
            query_index: 0,
            similarity: 0.98,
        },
        VectorHit {
            entity: VectorEntity::Memory(m_other_proj.clone()),
            version_id: v_other_proj,
            chunk_no: 0,
            query_index: 0,
            similarity: 0.97,
        },
        VectorHit {
            entity: VectorEntity::Event(ev_excluded.clone()),
            version_id: String::new(),
            chunk_no: 0,
            query_index: 0,
            similarity: 0.96,
        },
        VectorHit {
            entity: VectorEntity::Event(EventId::from_raw("evt-not-in-docs")),
            version_id: String::new(),
            chunk_no: 0,
            query_index: 0,
            similarity: 0.95,
        },
        VectorHit {
            entity: VectorEntity::Memory(m_global.clone()),
            version_id: v_global,
            chunk_no: 0,
            query_index: 0,
            similarity: 0.94,
        },
    ];

    let req = RecallRequest {
        queries: vec!["Anchor wal topic".into()],
        projects: RecallProjectFilter::Only(p1),
        exclude_session: Some(ExcludeSession {
            provider: "claude_code".into(),
            native_session_id: "sess-excluded".into(),
        }),
        limit: 20,
        ..RecallRequest::default()
    };

    let res = unwrap_ok(
        recall_with_semantic(
            &truth,
            &index,
            &req,
            5_000,
            Some(SemanticRecallInput {
                spec_id: SPEC_A,
                threshold: 0.5,
                hits: &vec_hits,
            }),
        )
        .unwrap(),
    );
    let ids: Vec<String> = res.hits.iter().map(|h| hit_id(&h.item)).collect();
    assert_eq!(ids.len(), 2, "only anchor + global must survive: {ids:?}");
    assert!(ids.contains(&format!("m:{m_anchor}")));
    assert!(ids.contains(&format!("m:{m_global}")));
    // Verify global got semantic rank 1 (all forbidden items were skipped before assigning rank).
    let global_hit = res
        .hits
        .iter()
        .find(|h| hit_id(&h.item) == format!("m:{m_global}"))
        .unwrap();
    let expected = compute_rrf_score(None, Some(1));
    assert!((global_hit.score - expected).abs() < 1e-12);
}

#[test]
fn duplicate_message_readings_count_once_and_semantic_list_caps_at_50() {
    let tmp = tempfile::tempdir().unwrap();
    let paths = SiltbedPaths::from_root(tmp.path().join("sb"));
    let mut truth = TruthStore::open_or_init(&paths).unwrap();
    let p1 = create_proj(&mut truth, "/repo/dedupe", 1_000);

    add_approved_memory(
        &mut truth,
        Some(p1.clone()),
        "t/anchor",
        "Anchor wal query",
        "Anchor wal query body.",
        None,
        1_000,
    );

    // Same message (`provider`, `dedupe_key`) ingested via two sessions -> two event IDs.
    let ev_a = ingest_event(
        &mut truth,
        Some(p1.clone()),
        "claude_code",
        "s-read-1",
        "/tmp/r1",
        "shared-msg-key",
        1,
        "Duplicate reading content A",
        2_000,
        2_000,
    );
    let ev_b = ingest_event(
        &mut truth,
        Some(p1.clone()),
        "claude_code",
        "s-read-2",
        "/tmp/r2",
        "shared-msg-key",
        1,
        "Duplicate reading content A variant",
        2_000,
        2_001,
    );
    assert_ne!(ev_a, ev_b);

    // Create 55 distinct extra memories so we exceed the 50-result semantic cap.
    let mut extras = Vec::new();
    for i in 0..55 {
        let (mid, vid) = add_approved_memory(
            &mut truth,
            Some(p1.clone()),
            &format!("t/extra-{i:02}"),
            &format!("Extra semantic note {i:02}"),
            "Completely unrelated semantic vocabulary.",
            None,
            3_000 + i64::from(i),
        );
        extras.push((mid, vid));
    }

    let (mut index, _) = IndexStore::open(&paths, &truth.identity().unwrap()).unwrap();
    index.catch_up(&truth).unwrap();

    let mut vec_hits = vec![
        VectorHit {
            entity: VectorEntity::Event(ev_a.clone()),
            version_id: String::new(),
            chunk_no: 0,
            query_index: 0,
            similarity: 1.0,
        },
        VectorHit {
            entity: VectorEntity::Event(ev_b.clone()),
            version_id: String::new(),
            chunk_no: 0,
            query_index: 0,
            similarity: 0.999,
        },
    ];
    for (idx, (mid, vid)) in extras.iter().enumerate() {
        vec_hits.push(VectorHit {
            entity: VectorEntity::Memory(mid.clone()),
            version_id: vid.clone(),
            chunk_no: 0,
            query_index: 0,
            #[allow(clippy::cast_precision_loss)]
            similarity: 0.99 - (idx as f64) * 0.001,
        });
    }

    // Fetch all pages (limit 25) to inspect every surviving hit.
    let mut all_ids = Vec::new();
    let mut cursor = None;
    loop {
        let req = RecallRequest {
            queries: vec!["Anchor wal query".into()],
            projects: RecallProjectFilter::Only(p1.clone()),
            limit: 25,
            cursor: cursor.clone(),
            ..RecallRequest::default()
        };
        let page = unwrap_ok(
            recall_with_semantic(
                &truth,
                &index,
                &req,
                5_000,
                Some(SemanticRecallInput {
                    spec_id: SPEC_A,
                    threshold: 0.5,
                    hits: &vec_hits,
                }),
            )
            .unwrap(),
        );
        for h in &page.hits {
            all_ids.push(hit_id(&h.item));
        }
        cursor = page.next_cursor;
        if cursor.is_none() {
            break;
        }
    }

    // Deduplicated message (1) + 49 extra memories = 50 semantic candidates + 1 keyword anchor = 51 total.
    assert_eq!(all_ids.len(), SEMANTIC_MAX_CANDIDATES + 1);
    assert!(all_ids.contains(&format!("e:{ev_a}")));
    assert!(!all_ids.contains(&format!("e:{ev_b}")));
    let unique: HashSet<&String> = all_ids.iter().collect();
    assert_eq!(unique.len(), all_ids.len());
}

#[test]
fn pagination_handles_semantic_pages_keyword_cursor_stickiness_and_model_or_threshold_change() {
    let tmp = tempfile::tempdir().unwrap();
    let paths = SiltbedPaths::from_root(tmp.path().join("sb"));
    let mut truth = TruthStore::open_or_init(&paths).unwrap();
    let p1 = create_proj(&mut truth, "/repo/page", 1_000);

    let mut mems = Vec::new();
    for i in 0..6 {
        let body = if i < 4 {
            format!("WAL checkpoint detail number {i}.")
        } else {
            format!("Semantic-only journal detail {i}.")
        };
        mems.push(add_approved_memory(
            &mut truth,
            Some(p1.clone()),
            &format!("t/p-{i}"),
            &format!("Entry {i}"),
            &body,
            None,
            1_000 + i64::from(i) * 10,
        ));
    }

    let (mut index, _) = IndexStore::open(&paths, &truth.identity().unwrap()).unwrap();
    index.catch_up(&truth).unwrap();

    let vec_hits: Vec<VectorHit> = mems
        .iter()
        .enumerate()
        .rev()
        .map(|(i, (mid, vid))| VectorHit {
            entity: VectorEntity::Memory(mid.clone()),
            version_id: vid.clone(),
            chunk_no: 0,
            query_index: 0,
            #[allow(clippy::cast_precision_loss)]
            similarity: 0.90 + (i as f64) * 0.01,
        })
        .collect();

    let sem_a = SemanticRecallInput {
        spec_id: SPEC_A,
        threshold: 0.80,
        hits: &vec_hits,
    };

    // 1. Full single page vs paginated (limit=2): identical IDs and order, zero duplicates/omissions.
    let single_req = RecallRequest {
        queries: vec!["WAL checkpoint".into()],
        projects: RecallProjectFilter::Only(p1.clone()),
        limit: 20,
        ..RecallRequest::default()
    };
    let full =
        unwrap_ok(recall_with_semantic(&truth, &index, &single_req, 5_000, Some(sem_a)).unwrap());
    assert_eq!(full.hits.len(), 6);
    let full_ids: Vec<String> = full.hits.iter().map(|h| hit_id(&h.item)).collect();

    let mut paged_ids = Vec::new();
    let mut cursor = None;
    let mut first_sem_cursor = None;
    loop {
        let req = RecallRequest {
            queries: vec!["WAL checkpoint".into()],
            projects: RecallProjectFilter::Only(p1.clone()),
            limit: 2,
            cursor: cursor.clone(),
            ..RecallRequest::default()
        };
        let page =
            unwrap_ok(recall_with_semantic(&truth, &index, &req, 5_000, Some(sem_a)).unwrap());
        assert_eq!(page.semantic, Some(true));
        if first_sem_cursor.is_none() {
            first_sem_cursor.clone_from(&page.next_cursor);
        }
        for h in &page.hits {
            paged_ids.push(hit_id(&h.item));
        }
        cursor = page.next_cursor;
        if cursor.is_none() {
            break;
        }
    }
    assert_eq!(paged_ids, full_ids);
    let sem_cursor = first_sem_cursor.expect("semantic page 1 cursor");

    // 2. Semantic cursor fails with CursorQueryMismatch when model is unavailable, changed, or threshold changed.
    let sem_page2_req = RecallRequest {
        queries: vec!["WAL checkpoint".into()],
        projects: RecallProjectFilter::Only(p1.clone()),
        limit: 2,
        cursor: Some(sem_cursor),
        ..RecallRequest::default()
    };
    assert_eq!(
        recall_with_semantic(&truth, &index, &sem_page2_req, 5_000, None).unwrap(),
        RecallOutcome::InvalidRequest(RecallInvalidReason::CursorQueryMismatch)
    );
    assert_eq!(
        recall_with_semantic(
            &truth,
            &index,
            &sem_page2_req,
            5_000,
            Some(SemanticRecallInput {
                spec_id: SPEC_B,
                ..sem_a
            })
        )
        .unwrap(),
        RecallOutcome::InvalidRequest(RecallInvalidReason::CursorQueryMismatch)
    );
    assert_eq!(
        recall_with_semantic(
            &truth,
            &index,
            &sem_page2_req,
            5_000,
            Some(SemanticRecallInput {
                threshold: 0.85,
                ..sem_a
            })
        )
        .unwrap(),
        RecallOutcome::InvalidRequest(RecallInvalidReason::CursorQueryMismatch)
    );

    // 3. Keyword-only cursor stays keyword-only on subsequent pages even when semantic is available.
    let kw_req_p1 = RecallRequest {
        queries: vec!["WAL checkpoint".into()],
        projects: RecallProjectFilter::Only(p1.clone()),
        limit: 2,
        ..RecallRequest::default()
    };
    let kw_full = unwrap_ok(recall(&truth, &index, &single_req, 5_000).unwrap());
    assert_eq!(kw_full.hits.len(), 4);
    let kw_full_ids: Vec<String> = kw_full.hits.iter().map(|h| hit_id(&h.item)).collect();

    let kw_p1 = unwrap_ok(recall(&truth, &index, &kw_req_p1, 5_000).unwrap());
    let mut kw_paged_ids: Vec<String> = kw_p1.hits.iter().map(|h| hit_id(&h.item)).collect();
    let mut kw_cursor = kw_p1.next_cursor;
    while let Some(c) = kw_cursor {
        let req = RecallRequest {
            queries: vec!["WAL checkpoint".into()],
            projects: RecallProjectFilter::Only(p1.clone()),
            limit: 2,
            cursor: Some(c),
            ..RecallRequest::default()
        };
        // Even though `Some(sem_a)` is passed, the keyword cursor keeps pagination keyword-only!
        let page =
            unwrap_ok(recall_with_semantic(&truth, &index, &req, 5_000, Some(sem_a)).unwrap());
        assert_eq!(page.semantic, Some(false));
        for h in &page.hits {
            kw_paged_ids.push(hit_id(&h.item));
        }
        kw_cursor = page.next_cursor;
    }
    assert_eq!(kw_paged_ids, kw_full_ids);
}

#[test]
fn vector_only_hit_with_low_nonzero_coverage_keeps_truthful_coverage_and_centers_snippet() {
    let tmp = tempfile::tempdir().unwrap();
    let paths = SiltbedPaths::from_root(tmp.path().join("sb"));
    let mut truth = TruthStore::open_or_init(&paths).unwrap();
    let p1 = create_proj(&mut truth, "/repo/lowcov", 1_000);

    // Anchor matches all 6 query words so keyword search achieves Strong quality.
    let _ = add_approved_memory(
        &mut truth,
        Some(p1.clone()),
        "t/anchor",
        "alpha beta gamma delta epsilon zeta",
        "All six query words appear here.",
        None,
        1_000,
    );

    // Vector-only memory matches only 1 of 6 query words (coverage ~ 1/6 < 0.25 MIN_HIT_COVERAGE),
    // placed far into the body (> 600 chars) so snippet centering must shift away from offset 0.
    let prefix = "unrelated filler words ".repeat(35); // ~805 chars
    let body = format!("{prefix}here is the lone zeta token near the tail");
    let (m_low, v_low) = add_approved_memory(
        &mut truth,
        Some(p1.clone()),
        "t/lowcov",
        "Long technical note",
        &body,
        None,
        1_010,
    );

    let (mut index, _) = IndexStore::open(&paths, &truth.identity().unwrap()).unwrap();
    index.catch_up(&truth).unwrap();

    let req = RecallRequest {
        queries: vec!["alpha beta gamma delta epsilon zeta".into()],
        projects: RecallProjectFilter::Only(p1),
        limit: 10,
        ..RecallRequest::default()
    };

    // Keyword-only drops m_low because coverage < 0.25.
    let kw_only = unwrap_ok(recall(&truth, &index, &req, 2_000).unwrap());
    assert_eq!(kw_only.hits.len(), 1);

    // With semantic candidate, m_low survives with truthful low coverage and snippet centered on `zeta`.
    let vec_hits = vec![VectorHit {
        entity: VectorEntity::Memory(m_low.clone()),
        version_id: v_low,
        chunk_no: 0,
        query_index: 0,
        similarity: 0.99,
    }];
    let merged = unwrap_ok(
        recall_with_semantic(
            &truth,
            &index,
            &req,
            2_000,
            Some(SemanticRecallInput {
                spec_id: SPEC_A,
                threshold: 0.5,
                hits: &vec_hits,
            }),
        )
        .unwrap(),
    );
    let low_hit = merged
        .hits
        .iter()
        .find(|h| hit_id(&h.item) == format!("m:{m_low}"))
        .expect("low-coverage vector-only hit must survive");
    assert!(
        low_hit.coverage > 0.0 && low_hit.coverage < 0.25,
        "expected truthful low coverage in (0, 0.25), got {}",
        low_hit.coverage
    );
    if let RecallHitItem::Memory(m) = &low_hit.item {
        assert!(
            m.snippet.char_start > 400,
            "char_start={}",
            m.snippet.char_start
        );
        assert!(
            m.snippet.text.contains("zeta"),
            "snippet={}",
            m.snippet.text
        );
    } else {
        panic!("expected memory hit");
    }
}
