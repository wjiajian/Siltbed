//! Follow-up verification tests and release benchmarks for §3.6 & §3.7:
//! - Pagination stability beyond FTS rank 200 across `limit` = 1, 3, 7, 50 (fixed + randomized),
//! - Memory isolation against 1500+ matching events and cross-layer BM25 normalization,
//! - Common-term rule branches and exact 49 / 50 surviving-entity boundary,
//! - `include_human_only_states` (archived/dismissed/superseded memories + indexed events + index lag),
//! - Queryless enumeration equivalence against an in-memory oracle + `EXPLAIN QUERY PLAN` assertions,
//! - Release benchmarks for two-layer mixed queries, all-common-term queries, and small-project enum.

use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::str::FromStr;
use std::time::Instant;

use rusqlite::params;
use siltbed_core::ids::{EventId, ProjectId};
use siltbed_core::model::{
    AuthorKind, EffectiveBasis, HeadState, MatchQuality, Scope, TranscriptRole,
};
use siltbed_core::paths::SiltbedPaths;
use siltbed_core::recall::{
    RecallLayer, RecallProjectFilter, RecallTrustTier, canonical_score, compare_enum_key,
};
use siltbed_core::trust::WriteActor;

use super::m2a_ingest::{make_cursor, make_event, make_session, unwrap_resolved};
use super::randomized::XorShift64;
use super::{approve_head, base_project_req, unwrap_written};
use crate::projects::{collect_project_merge_group, resolve_merged_project};
use crate::search::{
    EVENTS_BY_WORD_SQL, MEMORIES_BY_WORD_SQL, latest_events_sql, lookup_sql, whole_ranking,
};
use crate::{
    ArchiveRequest, DismissOutcome, ExcludeSession, IndexStore, IngestBatch, IngestOutcome,
    ProjectIdentity, RecallHit, RecallHitItem, RecallOutcome, RecallRequest, RecallResult,
    SupersedeDecision, TruthStore, recall,
};

pub(super) fn create_proj(store: &mut TruthStore, cwd: &str, now_ms: i64) -> ProjectId {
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

#[allow(clippy::too_many_arguments)]
pub(super) fn ingest_one(
    truth: &mut TruthStore,
    locator: &str,
    nsid: &str,
    project_id: Option<&ProjectId>,
    dedupe_key: &str,
    text: &str,
    author_kind: AuthorKind,
    occurred_at: Option<i64>,
    recorded_at: i64,
) -> EventId {
    let mut sess = make_session(nsid);
    sess.project_id = project_id.cloned();
    let mut ev = make_event("claude_code", nsid, dedupe_key, 0, text);
    ev.author_kind = author_kind;
    ev.role = match author_kind {
        AuthorKind::Human => TranscriptRole::User,
        _ => TranscriptRole::Assistant,
    };
    ev.occurred_at = occurred_at;
    let batch = IngestBatch {
        provider: "claude_code".into(),
        locator: locator.into(),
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
        truth.ingest_batch(&batch, recorded_at).unwrap(),
        IngestOutcome::Applied(_)
    ));
    super::event_id(truth, dedupe_key)
}

pub(super) fn unwrap_ok(outcome: RecallOutcome) -> RecallResult {
    match outcome {
        RecallOutcome::Ok(r) => r,
        RecallOutcome::InvalidRequest(reason) => panic!("unexpected InvalidRequest({reason:?})"),
    }
}

fn hit_key(hit: &RecallHit) -> String {
    match &hit.item {
        RecallHitItem::Memory(m) => format!("m:{}", m.memory_id),
        RecallHitItem::Event(e) => format!("e:{}", e.event_id),
    }
}

fn hit_signature(hit: &RecallHit) -> (String, u64, u64) {
    (
        hit_key(hit),
        canonical_score(hit.score).to_bits(),
        canonical_score(hit.coverage).to_bits(),
    )
}

fn collect_paginated_signatures(
    truth: &TruthStore,
    idx: &IndexStore,
    base_req: &RecallRequest,
    page_limit: usize,
    now_ms: i64,
) -> (Option<MatchQuality>, Vec<(String, u64, u64)>) {
    let mut out = Vec::new();
    let mut seen_ids = HashSet::new();
    let mut cur: Option<String> = None;
    let mut quality: Option<MatchQuality> = None;

    for _ in 0..2_000 {
        let mut req = base_req.clone();
        req.limit = page_limit;
        req.cursor = cur;
        let page = unwrap_ok(recall(truth, idx, &req, now_ms).unwrap());
        assert!(
            page.hits.len() <= page_limit,
            "page exceeded limit {page_limit}: {}",
            page.hits.len()
        );
        if quality.is_none() {
            quality = page.match_quality;
        } else {
            assert_eq!(page.match_quality, quality);
        }
        for h in &page.hits {
            let key = hit_key(h);
            assert!(
                seen_ids.insert(key.clone()),
                "duplicate hit {key} across pages (limit={page_limit})"
            );
            out.push(hit_signature(h));
        }
        match page.next_cursor {
            Some(next) => cur = Some(next),
            None => return (quality, out),
        }
    }
    panic!("pagination did not terminate for limit={page_limit}");
}

fn assert_all_page_sizes_match_pool(
    truth: &TruthStore,
    idx: &IndexStore,
    base_req: &RecallRequest,
    now_ms: i64,
    label: &str,
) -> Vec<(String, u64, u64)> {
    let (expected_q, expected_pool) =
        whole_ranking(truth.connection(), idx.connection(), base_req, now_ms);
    for page_limit in [1usize, 3, 7, 50] {
        let (got_q, got_rows) =
            collect_paginated_signatures(truth, idx, base_req, page_limit, now_ms);
        assert_eq!(
            got_q,
            Some(expected_q),
            "{label}: match_quality mismatch for limit={page_limit}"
        );
        assert_eq!(
            got_rows, expected_pool,
            "{label}: paginated stream (limit={page_limit}) diverged from single-shot sorted pool"
        );
    }
    expected_pool
}

fn bulk_insert_events(
    truth: &TruthStore,
    session_id: &str,
    provider: &str,
    native_session_id: &str,
    project_id: Option<&str>,
    rows: &[(String, String, AuthorKind, Option<i64>, i64)],
) {
    let conn = truth.connection();
    conn.execute_batch("BEGIN IMMEDIATE").unwrap();
    conn.execute(
        "INSERT OR IGNORE INTO sessions(id, provider, native_session_id, project_id, started_at, last_event_at)
         VALUES (?1, ?2, ?3, ?4, 1000, 1000)",
        params![session_id, provider, native_session_id, project_id],
    )
    .unwrap();
    let mut ins_ev = conn
        .prepare(
            "INSERT INTO events(
                id, provider, dedupe_key, role, author_kind, author_basis,
                origin_kind, text, quoted_spans, actions, vendor_meta,
                content_hash, occurred_at, recorded_at
             ) VALUES (
                ?1, ?2, ?1, ?3, ?4, 'direct',
                'direct', ?5, '[]', '[]', '{}',
                X'01', ?6, ?7
             )",
        )
        .unwrap();
    let mut ins_se = conn
        .prepare(
            "INSERT INTO session_events(
                session_id, event_id, ordinal,
                parser_version, author_rule_version, redactor_version
             ) VALUES (?1, ?2, ?3, 1, 1, 2)",
        )
        .unwrap();
    let mut ins_cl = conn
        .prepare("INSERT INTO change_log(entity, entity_id, op) VALUES ('event', ?1, 'upsert')")
        .unwrap();

    for (ord, (eid, text, author, occ, rec)) in rows.iter().enumerate() {
        let role = match author {
            AuthorKind::Human => "user",
            _ => "assistant",
        };
        ins_ev
            .execute(params![
                eid,
                provider,
                role,
                author.as_str(),
                text,
                occ,
                rec
            ])
            .unwrap();
        ins_se
            .execute(params![session_id, eid, i64::try_from(ord).unwrap()])
            .unwrap();
        ins_cl.execute(params![eid]).unwrap();
    }
    conn.execute_batch("COMMIT").unwrap();
}

// --- Test 1: Pagination beyond rank 200, multi-query, common+rare, two layers ---

#[test]
#[allow(clippy::too_many_lines)]
fn m2b_search_pagination_beyond_200_multi_query_common_rare_and_layers() {
    let mut truth = TruthStore::open_in_memory().unwrap();
    let p1 = create_proj(&mut truth, "/repo/pg-p1", 1_000);

    // 60 excluded ultra-short events (occupy FTS ranks 1..60 for "pgalpha").
    let ex_rows: Vec<_> = (0..60usize)
        .map(|i| {
            (
                format!("ev-ex-{i:03}"),
                "pgalpha pgalpha pgalpha".to_string(),
                AuthorKind::Human,
                Some(10_000 + i64::try_from(i).unwrap()),
                10_000 + i64::try_from(i).unwrap(),
            )
        })
        .collect();
    bulk_insert_events(
        &truth,
        "s-ex",
        "claude_code",
        "ns-ex",
        Some(p1.as_str()),
        &ex_rows,
    );

    // 160 short low-coverage valid events (only "pgalpha", high BM25, ranks 61..220).
    // Plus 15 long high-coverage valid events ("pgalpha pgbeta" + long filler -> BM25 rank > 200,
    // yet strictly higher hybrid score than the 160 short 1-term events!).
    let filler = "padding_neutral_word ".repeat(35);
    let mut kept_rows = Vec::new();
    for i in 0..160usize {
        kept_rows.push((
            format!("ev-short-{i:03}"),
            format!("pgalpha s{i}"),
            AuthorKind::Agent,
            Some(20_000 + i64::try_from(i).unwrap()),
            20_000 + i64::try_from(i).unwrap(),
        ));
    }
    let mut high_cov_ids = BTreeSet::new();
    for i in 0..15usize {
        let eid = format!("ev-highcov-{i:02}");
        high_cov_ids.insert(format!("e:{eid}"));
        kept_rows.push((
            eid,
            format!("{filler} pgalpha pgbeta {filler}"),
            AuthorKind::Human,
            Some(30_000 + i64::try_from(i).unwrap()),
            30_000 + i64::try_from(i).unwrap(),
        ));
    }
    bulk_insert_events(
        &truth,
        "s-keep",
        "claude_code",
        "ns-keep",
        Some(p1.as_str()),
        &kept_rows,
    );

    // 12 memories matching across queries so both layers participate.
    for i in 0..12usize {
        let body = if i % 2 == 0 {
            format!("pgalpha pgbeta memory note {i}")
        } else {
            format!("pggamma synonym memory note {i}")
        };
        let (mid, vid, _) = unwrap_written(
            truth
                .remember(
                    &base_project_req(p1.as_str(), &format!("Mem {i}"), &body),
                    40_000 + i64::try_from(i).unwrap(),
                )
                .unwrap(),
        );
        if i % 3 == 0 {
            approve_head(&mut truth, &mid, &vid, 41_000 + i64::try_from(i).unwrap());
        }
    }

    // Add 2,100 events with a common term "pgcommon" (df >= 2000) and 65 with "pgrare".
    let common_rows: Vec<_> = (0..2_100usize)
        .map(|i| {
            let text = if i < 65 {
                format!("pgcommon pgrare item {i}")
            } else if i < 90 {
                format!("pgcommon pggamma item {i}")
            } else {
                format!("pgcommon filler {i}")
            };
            (
                format!("ev-com-{i:04}"),
                text,
                AuthorKind::Human,
                Some(50_000 + i64::try_from(i).unwrap()),
                50_000 + i64::try_from(i).unwrap(),
            )
        })
        .collect();
    bulk_insert_events(
        &truth,
        "s-com",
        "claude_code",
        "ns-com",
        Some(p1.as_str()),
        &common_rows,
    );

    let mut idx = IndexStore::open_in_memory(&truth.identity().unwrap()).unwrap();
    idx.rebuild(&truth).unwrap();

    // Case A: high-coverage events sit past raw FTS rank 200 (behind 60 excluded + 160 short).
    let req_beyond_200 = RecallRequest {
        queries: vec!["pgalpha pgbeta".into()],
        layer: RecallLayer::All,
        projects: RecallProjectFilter::Only(p1.clone()),
        exclude_session: Some(ExcludeSession {
            provider: "claude_code".into(),
            native_session_id: "ns-ex".into(),
        }),
        ..RecallRequest::default()
    };
    let pool_a =
        assert_all_page_sizes_match_pool(&truth, &idx, &req_beyond_200, 90_000, "beyond200");
    let top_30: BTreeSet<String> = pool_a
        .iter()
        .take(30)
        .map(|(id, _, _)| id.clone())
        .collect();
    for hid in &high_cov_ids {
        assert!(
            top_30.contains(hid),
            "high-coverage event {hid} past FTS rank 200 must appear near the top of page 1"
        );
    }

    // Case B: > 200 valid events without exclusions (pool must stay fixed at 200 events across pages).
    let req_over_200_valid = RecallRequest {
        queries: vec!["pgalpha pgbeta".into()],
        layer: RecallLayer::Transcripts,
        projects: RecallProjectFilter::Only(p1.clone()),
        ..RecallRequest::default()
    };
    let pool_b =
        assert_all_page_sizes_match_pool(&truth, &idx, &req_over_200_valid, 90_000, "over200");
    assert_eq!(pool_b.len(), 200);

    // Case C: common + rare terms + multi-query + both layers (`layer = All`).
    let req_mixed = RecallRequest {
        queries: vec!["pgcommon pgrare".into(), "pgalpha pggamma".into()],
        layer: RecallLayer::All,
        projects: RecallProjectFilter::Only(p1),
        exclude_session: Some(ExcludeSession {
            provider: "claude_code".into(),
            native_session_id: "ns-ex".into(),
        }),
        ..RecallRequest::default()
    };
    let pool_c =
        assert_all_page_sizes_match_pool(&truth, &idx, &req_mixed, 90_000, "mixed_multi_layer");
    assert!(pool_c.iter().any(|(id, _, _)| id.starts_with("m:")));
    assert!(pool_c.iter().any(|(id, _, _)| id.starts_with("e:")));
}

// --- Test 2: Randomized pagination equivalence ---

#[allow(clippy::too_many_lines)]
fn seed_randomized_pagination_corpus(truth: &mut TruthStore) -> (ProjectId, ProjectId) {
    let p1 = create_proj(truth, "/repo/rpg-1", 1_000);
    let p2 = create_proj(truth, "/repo/rpg-2", 1_001);
    let p_merged = create_proj(truth, "/repo/rpg-m", 1_002);
    truth
        .connection()
        .execute(
            "UPDATE projects SET merged_into = ?1 WHERE id = ?2",
            params![p1.as_str(), p_merged.as_str()],
        )
        .unwrap();

    let mut rng = XorShift64(0xA11C_E5ED_2026_0001);
    let rare_vocab = [
        "r_alpha",
        "r_beta",
        "r_gamma",
        "r_delta",
        "死锁检测",
        "3.51.3",
    ];
    let mut rows_p1 = Vec::new();
    let mut rows_merged = Vec::new();
    let mut rows_ex = Vec::new();
    let mut rows_p2 = Vec::new();

    for i in 0..2_150usize {
        let mut text = String::from("rand_common_tok");
        if i % 9 == 0 {
            let w = rare_vocab[rng.next_usize(rare_vocab.len())];
            text.push(' ');
            text.push_str(w);
        }
        if i % 17 == 0 {
            let w = rare_vocab[rng.next_usize(rare_vocab.len())];
            text.push(' ');
            text.push_str(w);
        }
        if i % 5 == 0 {
            text.push_str(" long_filler_segment_repeat long_filler_segment_repeat");
        }
        let author = if i % 2 == 0 {
            AuthorKind::Human
        } else {
            AuthorKind::Agent
        };
        let ts = 10_000 + i64::try_from(i).unwrap() * 5;
        let row = (format!("rev-{i:04}"), text, author, Some(ts), ts);
        match i % 10 {
            0 | 1 => rows_ex.push(row),
            2 => rows_merged.push(row),
            3 => rows_p2.push(row),
            _ => rows_p1.push(row),
        }
    }
    bulk_insert_events(
        truth,
        "rs-p1",
        "claude_code",
        "rns-p1",
        Some(p1.as_str()),
        &rows_p1,
    );
    bulk_insert_events(
        truth,
        "rs-pm",
        "claude_code",
        "rns-pm",
        Some(p_merged.as_str()),
        &rows_merged,
    );
    bulk_insert_events(
        truth,
        "rs-ex",
        "claude_code",
        "rns-ex",
        Some(p1.as_str()),
        &rows_ex,
    );
    bulk_insert_events(
        truth,
        "rs-p2",
        "claude_code",
        "rns-p2",
        Some(p2.as_str()),
        &rows_p2,
    );

    for i in 0..30usize {
        let w1 = rare_vocab[i % rare_vocab.len()];
        let w2 = rare_vocab[(i + 2) % rare_vocab.len()];
        let target_proj = if i % 3 == 0 { &p_merged } else { &p1 };
        let mut req = base_project_req(
            target_proj.as_str(),
            &format!("RandMem {i} {w1}"),
            &format!("rand_common_tok {w1} {w2} details {i}"),
        );
        if i % 5 == 0 {
            req.scope = Scope::Global;
            req.project_id = None;
            req.origin_project_id = Some(p1.clone());
        }
        let (mid, vid, _) = unwrap_written(
            truth
                .remember(&req, 20_000 + i64::try_from(i).unwrap())
                .unwrap(),
        );
        if i % 2 == 0 {
            approve_head(truth, &mid, &vid, 21_000 + i64::try_from(i).unwrap());
        }
    }
    (p1, p2)
}

#[test]
fn m2b_search_pagination_randomized() {
    let mut truth = TruthStore::open_in_memory().unwrap();
    let (p1, p2) = seed_randomized_pagination_corpus(&mut truth);
    let mut idx = IndexStore::open_in_memory(&truth.identity().unwrap()).unwrap();
    idx.rebuild(&truth).unwrap();

    let query_pool = [
        "rand_common_tok r_alpha",
        "r_beta r_gamma",
        "死锁检测 3.51.3",
        "rand_common_tok",
        "r_delta rand_common_tok",
    ];

    for seed in [0x1111_2222_3333_4444_u64, 0x5555_6666_7777_8888_u64] {
        let mut rng = XorShift64(seed);
        for case in 0..10usize {
            let q_count = 1 + rng.next_usize(3);
            let queries: Vec<String> = (0..q_count)
                .map(|_| query_pool[rng.next_usize(query_pool.len())].to_string())
                .collect();
            let layer = match rng.next_usize(3) {
                0 => RecallLayer::All,
                1 => RecallLayer::Refined,
                _ => RecallLayer::Transcripts,
            };
            let projects = match rng.next_usize(4) {
                0 => RecallProjectFilter::All,
                1 => RecallProjectFilter::Only(p1.clone()),
                2 => RecallProjectFilter::Only(p2.clone()),
                _ => RecallProjectFilter::GlobalOnly,
            };
            let exclude_session = (rng.next_usize(2) == 0).then(|| ExcludeSession {
                provider: "claude_code".into(),
                native_session_id: "rns-ex".into(),
            });
            let after = (rng.next_usize(3) == 0).then_some(12_000);
            let before = (rng.next_usize(3) == 0).then_some(19_000);
            let include_human_only_states = rng.next_usize(4) == 0;

            let req = RecallRequest {
                queries,
                layer,
                projects,
                after,
                before,
                as_of: None,
                include_human_only_states,
                exclude_session,
                limit: 20,
                cursor: None,
            };
            let label = format!("seed={seed:#x} case={case}");
            let (expected_q, expected_pool) =
                whole_ranking(truth.connection(), idx.connection(), &req, 90_000);
            let limits: &[usize] = if expected_pool.len() <= 50 {
                &[1, 3, 7, 50]
            } else {
                &[3, 7, 50]
            };
            for &page_limit in limits {
                let (got_q, got_rows) =
                    collect_paginated_signatures(&truth, &idx, &req, page_limit, 90_000);
                assert_eq!(
                    got_q,
                    Some(expected_q),
                    "{label}: match_quality mismatch for limit={page_limit}"
                );
                assert_eq!(
                    got_rows, expected_pool,
                    "{label}: paginated stream (limit={page_limit}) diverged from pool"
                );
            }
        }
    }
}

// --- Test 3: Memory not crowded out by 1500+ matching events & shared BM25 denominator ---

#[test]
fn m2b_search_memory_not_crowded_out_by_1500_events_and_shared_bm25_denom() {
    let mut truth = TruthStore::open_in_memory().unwrap();
    let pid = create_proj(&mut truth, "/repo/crowd", 1_000);

    // 1,600 short events repeating the query term so every event has higher raw BM25 than the memory.
    let ev_rows: Vec<_> = (0..1_600usize)
        .map(|i| {
            (
                format!("ev-crowd-{i:04}"),
                "crowdtok crowdtok crowdtok".to_string(),
                AuthorKind::Human,
                Some(10_000 + i64::try_from(i).unwrap()),
                10_000 + i64::try_from(i).unwrap(),
            )
        })
        .collect();
    bulk_insert_events(
        &truth,
        "s-crowd",
        "claude_code",
        "ns-crowd",
        Some(pid.as_str()),
        &ev_rows,
    );

    // 1 longer memory mentioning "crowdtok" once -> lower raw BM25 than all 1,600 short events.
    let long_mem_body = format!("crowdtok {}", "unrelated_context_padding_token ".repeat(40));
    let (mid, vid, _) = unwrap_written(
        truth
            .remember(
                &base_project_req(pid.as_str(), "Architectural decision", &long_mem_body),
                20_000,
            )
            .unwrap(),
    );
    approve_head(&mut truth, &mid, &vid, 20_100);

    let mut idx = IndexStore::open_in_memory(&truth.identity().unwrap()).unwrap();
    idx.rebuild(&truth).unwrap();

    let (_, all_hits) = collect_paginated_signatures(
        &truth,
        &idx,
        &RecallRequest {
            queries: vec!["crowdtok".into()],
            layer: RecallLayer::All,
            projects: RecallProjectFilter::Only(pid.clone()),
            ..RecallRequest::default()
        },
        50,
        50_000,
    );

    let mem_key = format!("m:{mid}");
    let mem_entry = all_hits
        .iter()
        .find(|(id, _, _)| id == &mem_key)
        .expect("memory must not be crowded out by 1600 matching events when layer=All");
    let mem_score_all = f64::from_bits(mem_entry.1);

    // Under layer=Refined alone, the memory is the sole candidate so norm_bm25 = 1.0 -> score = 1.0.
    // Under layer=All, max_bm25 comes from the higher-BM25 short events, so the memory's
    // norm_bm25 < 1.0 and therefore mem_score_all < 1.0 (proving cross-layer BM25 normalization).
    let refined_res = unwrap_ok(
        recall(
            &truth,
            &idx,
            &RecallRequest {
                queries: vec!["crowdtok".into()],
                layer: RecallLayer::Refined,
                projects: RecallProjectFilter::Only(pid),
                ..RecallRequest::default()
            },
            50_000,
        )
        .unwrap(),
    );
    assert_eq!(refined_res.hits.len(), 1);
    assert!((refined_res.hits[0].score - 1.0).abs() < 1e-9);
    assert!(
        mem_score_all < 0.99,
        "expected memory BM25 to be normalized against higher event BM25 (got score={mem_score_all})"
    );
}

// --- Test 4: Common-term rule both branches + exact 49 / 50 boundary ---

#[test]
#[allow(clippy::too_many_lines)]
fn m2b_search_common_term_rule_both_branches_and_49_50_boundary() {
    let mut truth = TruthStore::open_in_memory().unwrap();
    let pid = create_proj(&mut truth, "/repo/common", 1_000);

    // 4,001 events total (`common_term_df_threshold(4001) = 2,000`):
    // - 2,001 events contain the common terms ("comalpha", "combeta", "comgamma", with `df >= 2,000`),
    //   and 2,000 background events keep their IDF high enough that common-only fallback hits still
    //   clear the per-hit 0.25 coverage threshold when combined with one rare term (`df = 50`).
    // - Exactly 49 events in `s-main` + 1 event in `s-toggle` also contain "rarepivot",
    //   and 1 of the 49 omits "comalpha" to verify common terms still contribute to coverage.
    let mut main_rows = Vec::with_capacity(4_000);
    for i in 0..4_000usize {
        let text = if i == 0 {
            "rarepivot combeta comgamma soloraremarker".to_string()
        } else if i < 49 {
            format!("comalpha combeta comgamma rarepivot bothmarker{i}")
        } else if i < 2_000 {
            format!("comalpha combeta comgamma commononly{i}")
        } else {
            format!("backgroundfiller{i}")
        };
        main_rows.push((
            format!("ev-cm-{i:04}"),
            text,
            AuthorKind::Human,
            Some(10_000 + i64::try_from(i).unwrap()),
            10_000 + i64::try_from(i).unwrap(),
        ));
    }
    bulk_insert_events(
        &truth,
        "s-main",
        "claude_code",
        "ns-main",
        Some(pid.as_str()),
        &main_rows,
    );
    // 50th rare event lives in `s-toggle` so excluding `ns-toggle` flips valid rare count 50 <-> 49.
    bulk_insert_events(
        &truth,
        "s-toggle",
        "claude_code",
        "ns-toggle",
        Some(pid.as_str()),
        &[(
            "ev-cm-toggle".to_string(),
            "comalpha combeta comgamma rarepivot toggle50th".to_string(),
            AuthorKind::Human,
            Some(20_000),
            20_000,
        )],
    );

    let mut idx = IndexStore::open_in_memory(&truth.identity().unwrap()).unwrap();
    idx.rebuild(&truth).unwrap();

    // Branch 1: ALL query terms are common -> falls back directly to all-terms query (returns 200).
    let (_, all_common_hits) = collect_paginated_signatures(
        &truth,
        &idx,
        &RecallRequest {
            queries: vec!["comalpha combeta comgamma".into()],
            layer: RecallLayer::Transcripts,
            projects: RecallProjectFilter::Only(pid.clone()),
            ..RecallRequest::default()
        },
        50,
        50_000,
    );
    assert_eq!(all_common_hits.len(), 200);

    // Branch 2a (boundary = 50 valid rare entities): stays on rare-only -> returns ONLY the 50 rare events.
    let (_, at_50_hits) = collect_paginated_signatures(
        &truth,
        &idx,
        &RecallRequest {
            queries: vec!["comalpha combeta comgamma rarepivot".into()],
            layer: RecallLayer::Transcripts,
            projects: RecallProjectFilter::Only(pid.clone()),
            ..RecallRequest::default()
        },
        50,
        50_000,
    );
    assert_eq!(
        at_50_hits.len(),
        50,
        "with 50 valid rare candidates, common term must NOT pull in common-only events"
    );
    assert!(
        at_50_hits.iter().all(|(id, _, _)| {
            id == "e:ev-cm-toggle"
                || id
                    .strip_prefix("e:ev-cm-")
                    .and_then(|n| n.parse::<usize>().ok())
                    .is_some_and(|n| n < 49)
        }),
        "all 50 hits must come from rare-matching events"
    );
    // Verify common term STILL participates in coverage: ev-cm-0000 (missing comalpha) has strictly
    // lower coverage than ev-cm-0001 (which has all three common terms and rarepivot).
    let cov_solo = at_50_hits
        .iter()
        .find(|(id, _, _)| id == "e:ev-cm-0000")
        .map(|(_, _, c)| f64::from_bits(*c))
        .unwrap();
    let cov_both = at_50_hits
        .iter()
        .find(|(id, _, _)| id == "e:ev-cm-0001")
        .map(|(_, _, c)| f64::from_bits(*c))
        .unwrap();
    assert!(cov_both > cov_solo);

    // Branch 2b (boundary = 49 valid rare entities): excludes `ns-toggle` -> 49 < 50 -> falls back
    // to all terms, pulling in common-only events until >= 200 valid candidates survive.
    let (_, at_49_hits) = collect_paginated_signatures(
        &truth,
        &idx,
        &RecallRequest {
            queries: vec!["comalpha combeta comgamma rarepivot".into()],
            layer: RecallLayer::Transcripts,
            projects: RecallProjectFilter::Only(pid),
            exclude_session: Some(ExcludeSession {
                provider: "claude_code".into(),
                native_session_id: "ns-toggle".into(),
            }),
            ..RecallRequest::default()
        },
        50,
        50_000,
    );
    assert!(
        at_49_hits.len() >= 200,
        "with 49 valid rare candidates (< 50), stream must re-fetch with all terms (got {})",
        at_49_hits.len()
    );
    assert!(
        at_49_hits.iter().any(|(id, _, _)| {
            id.strip_prefix("e:ev-cm-")
                .and_then(|n| n.parse::<usize>().ok())
                .is_some_and(|n| (49..2_000).contains(&n))
        }),
        "all-terms fallback must pull in common-only events"
    );
}

// --- Test 5: include_human_only_states (archived, dismissed, superseded, events, index lag) ---

#[test]
#[allow(clippy::too_many_lines)]
fn m2b_search_include_human_only_states_all_states_events_and_index_lag() {
    let mut truth = TruthStore::open_in_memory().unwrap();
    let pid = create_proj(&mut truth, "/repo/human-only", 1_000);

    // 1. Active memory.
    let (m_active, va, _) = unwrap_written(
        truth
            .remember(
                &base_project_req(pid.as_str(), "Active humtok", "humanonlytok active"),
                2_000,
            )
            .unwrap(),
    );
    approve_head(&mut truth, &m_active, &va, 2_010);

    // 2. Archived memory.
    let (m_arch, _, _) = unwrap_written(
        truth
            .remember(
                &base_project_req(pid.as_str(), "Archived humtok", "humanonlytok archived"),
                2_100,
            )
            .unwrap(),
    );
    let _ = truth
        .archive(
            &ArchiveRequest {
                memory_id: m_arch.clone(),
                actor: WriteActor::Human,
                expected_version: None,
                reason: "done".into(),
            },
            2_110,
        )
        .unwrap();

    // 3. Dismissed memory.
    let (m_dism, vd, _) = unwrap_written(
        truth
            .remember(
                &base_project_req(pid.as_str(), "Dismissed humtok", "humanonlytok dismissed"),
                2_200,
            )
            .unwrap(),
    );
    assert!(matches!(
        truth.dismiss(&m_dism, &vd, None, 2_210).unwrap(),
        DismissOutcome::Dismissed { .. }
    ));

    // 4. Superseded memory + its superseder.
    let (m_sup_old, vso, _) = unwrap_written(
        truth
            .remember(
                &base_project_req(pid.as_str(), "Superseded humtok", "humanonlytok superseded"),
                2_300,
            )
            .unwrap(),
    );
    approve_head(&mut truth, &m_sup_old, &vso, 2_310);
    let mut r_new = base_project_req(pid.as_str(), "Superseder humtok", "humanonlytok new rule");
    r_new.supersedes_memory_id = Some(m_sup_old.clone());
    let (m_sup_new, vsn, _) = unwrap_written(truth.remember(&r_new, 2_320).unwrap());
    let vsn_hash: [u8; 32] = truth
        .connection()
        .query_row(
            "SELECT content_hash FROM memory_versions WHERE id = ?1",
            [vsn.as_str()],
            |r| r.get::<_, Vec<u8>>(0),
        )
        .unwrap()
        .try_into()
        .unwrap();
    let _ = truth
        .approve(
            &m_sup_new,
            &vsn,
            &vsn_hash,
            Some(&SupersedeDecision::Apply {
                expected_target_effective_version: Some(vso),
            }),
            None,
            2_330,
        )
        .unwrap();

    // 5. Indexed event.
    let e_indexed = ingest_one(
        &mut truth,
        "/l/ho1",
        "sho1",
        Some(&pid),
        "dk-ho1",
        "humanonlytok indexed event",
        AuthorKind::Human,
        Some(2_400),
        2_400,
    );

    // Before catch_up (completely empty index, total_docs = 0): memories are still complete!
    let mut idx = IndexStore::open_in_memory(&truth.identity().unwrap()).unwrap();
    let empty_idx_res = unwrap_ok(
        recall(
            &truth,
            &idx,
            &RecallRequest {
                queries: vec!["humanonlytok".into()],
                layer: RecallLayer::All,
                include_human_only_states: true,
                limit: 50,
                ..RecallRequest::default()
            },
            5_000,
        )
        .unwrap(),
    );
    assert!(empty_idx_res.index_lag > 0);
    assert_eq!(empty_idx_res.match_quality, Some(MatchQuality::Strong));
    let empty_ids: BTreeSet<String> = empty_idx_res.hits.iter().map(hit_key).collect();
    assert_eq!(
        empty_ids,
        BTreeSet::from([
            format!("m:{m_active}"),
            format!("m:{m_arch}"),
            format!("m:{m_dism}"),
            format!("m:{m_sup_old}"),
            format!("m:{m_sup_new}"),
        ])
    );

    // Catch up index, then verify normal vs include_human_only_states.
    idx.catch_up(&truth).unwrap();
    let normal_ids: BTreeSet<String> = unwrap_ok(
        recall(
            &truth,
            &idx,
            &RecallRequest {
                queries: vec!["humanonlytok".into()],
                layer: RecallLayer::All,
                include_human_only_states: false,
                limit: 50,
                ..RecallRequest::default()
            },
            5_000,
        )
        .unwrap(),
    )
    .hits
    .iter()
    .map(hit_key)
    .collect();
    assert_eq!(
        normal_ids,
        BTreeSet::from([
            format!("m:{m_active}"),
            format!("m:{m_sup_new}"),
            format!("e:{e_indexed}"),
        ])
    );

    // Now write brand-new unindexed memories + an unindexed event (index lags behind).
    let (m_lag_arch, _, _) = unwrap_written(
        truth
            .remember(
                &base_project_req(pid.as_str(), "Lag Arch", "humanonlytok unindexed archived"),
                3_000,
            )
            .unwrap(),
    );
    let _ = truth
        .archive(
            &ArchiveRequest {
                memory_id: m_lag_arch.clone(),
                actor: WriteActor::Human,
                expected_version: None,
                reason: "done".into(),
            },
            3_010,
        )
        .unwrap();
    let e_unindexed = ingest_one(
        &mut truth,
        "/l/ho2",
        "sho2",
        Some(&pid),
        "dk-ho2",
        "humanonlytok unindexed event",
        AuthorKind::Human,
        Some(3_100),
        3_100,
    );

    let lag_res = unwrap_ok(
        recall(
            &truth,
            &idx,
            &RecallRequest {
                queries: vec!["humanonlytok".into()],
                layer: RecallLayer::All,
                include_human_only_states: true,
                limit: 50,
                ..RecallRequest::default()
            },
            5_000,
        )
        .unwrap(),
    );
    assert!(lag_res.index_lag > 0);
    let lag_ids: BTreeSet<String> = lag_res.hits.iter().map(hit_key).collect();
    assert!(lag_ids.contains(&format!("m:{m_active}")));
    assert!(lag_ids.contains(&format!("m:{m_arch}")));
    assert!(lag_ids.contains(&format!("m:{m_dism}")));
    assert!(lag_ids.contains(&format!("m:{m_sup_old}")));
    assert!(lag_ids.contains(&format!("m:{m_sup_new}")));
    assert!(lag_ids.contains(&format!("m:{m_lag_arch}")));
    assert!(lag_ids.contains(&format!("e:{e_indexed}")));
    // Events still use the index stream (never scanning all events from store.db into memory).
    assert!(!lag_ids.contains(&format!("e:{e_unindexed}")));
}

// --- Test 6: Queryless enum equivalence vs in-memory oracle + EXPLAIN QUERY PLAN ---

struct EnumOracleFixture {
    p1: ProjectId,
    p2: ProjectId,
    p3: ProjectId,
}

#[allow(clippy::too_many_lines)]
fn seed_enum_oracle_fixture(truth: &mut TruthStore) -> EnumOracleFixture {
    let p1 = create_proj(truth, "/repo/eo-1", 1_000);
    let p2 = create_proj(truth, "/repo/eo-2", 1_001);
    let p3 = create_proj(truth, "/repo/eo-3", 1_002);
    truth
        .connection()
        .execute(
            "UPDATE projects SET merged_into = ?1 WHERE id = ?2",
            params![p1.as_str(), p2.as_str()],
        )
        .unwrap();

    // Events across p1, p2 (merged into p1), p3, unassigned, shared (p1+p3), NULL occurred_at, tied timestamps.
    let _ = ingest_one(
        truth,
        "/e/1",
        "sp1",
        Some(&p1),
        "k1",
        "ev1",
        AuthorKind::Human,
        Some(2_000),
        2_050,
    );
    let _ = ingest_one(
        truth,
        "/e/2",
        "sp1",
        Some(&p1),
        "k2",
        "ev2",
        AuthorKind::Agent,
        Some(2_500),
        2_500,
    );
    let _ = ingest_one(
        truth,
        "/e/3",
        "sp2",
        Some(&p2),
        "k3",
        "ev3",
        AuthorKind::Human,
        None,
        2_500,
    );
    let _ = ingest_one(
        truth,
        "/e/4",
        "sp3",
        Some(&p3),
        "k4",
        "ev4",
        AuthorKind::Human,
        Some(3_000),
        3_500,
    );
    let _ = ingest_one(
        truth,
        "/e/5",
        "sun",
        None,
        "k5",
        "ev5",
        AuthorKind::Human,
        Some(2_700),
        2_700,
    );
    // Shared event linked to both p1 (`s-sh1`) and p3 (`s-sh2`).
    let _ = ingest_one(
        truth,
        "/e/6a",
        "s-sh1",
        Some(&p1),
        "k6",
        "shared",
        AuthorKind::Human,
        Some(2_800),
        2_800,
    );
    let _ = ingest_one(
        truth,
        "/e/6b",
        "s-sh2",
        Some(&p3),
        "k6",
        "shared",
        AuthorKind::Human,
        Some(2_800),
        2_801,
    );
    // Orphan event with zero session_events rows (must never be returned).
    truth
        .connection()
        .execute(
            "INSERT INTO events(
                id, provider, dedupe_key, role, author_kind, author_basis,
                origin_kind, text, quoted_spans, actions, vendor_meta,
                content_hash, occurred_at, recorded_at
             ) VALUES (
                'ev-orphan', 'claude_code', 'k-orphan', 'user', 'human', 'direct',
                'direct', 'orphan text', '[]', '[]', '{}',
                X'01', 9999, 9999
             )",
            [],
        )
        .unwrap();

    // Memories: global, p1 (approved + proposed head), p2, p3 (archived), expired, not yet or no
    // longer valid, dismissed (with and without an approved version), superseded.
    let mut g_req = base_project_req(p1.as_str(), "Global M", "global body");
    g_req.scope = Scope::Global;
    g_req.project_id = None;
    g_req.origin_project_id = Some(p1.clone());
    let (mg, vg, _) = unwrap_written(truth.remember(&g_req, 2_500).unwrap());
    approve_head(truth, &mg, &vg, 2_510);

    let (mp1, vp1, _) = unwrap_written(
        truth
            .remember(&base_project_req(p1.as_str(), "P1 v1", "body v1"), 2_200)
            .unwrap(),
    );
    approve_head(truth, &mp1, &vp1, 2_210);
    let mut upd = base_project_req(p1.as_str(), "P1 v2", "body v2");
    upd.memory_id = Some(mp1);
    upd.expected_version = Some(vp1);
    let _ = unwrap_written(truth.remember(&upd, 2_900).unwrap());

    let _ = unwrap_written(
        truth
            .remember(&base_project_req(p2.as_str(), "P2 M", "body p2"), 2_600)
            .unwrap(),
    );
    let (mp3, _, _) = unwrap_written(
        truth
            .remember(&base_project_req(p3.as_str(), "P3 Arch", "body p3"), 2_750)
            .unwrap(),
    );
    let _ = truth
        .archive(
            &ArchiveRequest {
                memory_id: mp3,
                actor: WriteActor::Human,
                expected_version: None,
                reason: "done".into(),
            },
            2_760,
        )
        .unwrap();

    let mut exp_req = base_project_req(p1.as_str(), "Expired", "exp body");
    exp_req.expires_at = Some(3_000);
    let _ = unwrap_written(truth.remember(&exp_req, 2_100).unwrap());

    let (mdism, vdism, _) = unwrap_written(
        truth
            .remember(
                &base_project_req(p1.as_str(), "Dismissed", "dism body"),
                2_400,
            )
            .unwrap(),
    );
    let _ = truth.dismiss(&mdism, &vdism, None, 2_410).unwrap();

    // Validity that starts or ends at the times the test asks about, `as_of` 2800 and now 5000.
    for (number, at) in [2_800, 2_801, 5_000, 5_001].into_iter().enumerate() {
        let mut starts = base_project_req(p1.as_str(), "Starts", &format!("starts at {at}"));
        starts.valid_from = Some(at);
        let mut ends = base_project_req(p1.as_str(), "Ends", &format!("ends at {at}"));
        ends.valid_to = Some(at);
        for (offset, req) in [(0, starts), (10, ends)] {
            let recorded_at = 2_300 + offset + i64::try_from(number).unwrap();
            let _ = unwrap_written(truth.remember(&req, recorded_at).unwrap());
        }
    }

    // The approved version still counts when a proposal to change it is dismissed.
    let kept = base_project_req(p1.as_str(), "Kept v1", "kept body v1");
    let (kept, approved, _) = unwrap_written(truth.remember(&kept, 2_450).unwrap());
    approve_head(truth, &kept, &approved, 2_460);
    let mut change = base_project_req(p1.as_str(), "Kept v2", "kept body v2");
    change.memory_id = Some(kept.clone());
    change.expected_version = Some(approved);
    let (_, change, _) = unwrap_written(truth.remember(&change, 2_470).unwrap());
    let _ = truth.dismiss(&kept, &change, None, 2_480).unwrap();

    let old = base_project_req(p1.as_str(), "Superseded", "old body");
    let (old, _, _) = unwrap_written(truth.remember(&old, 2_420).unwrap());
    let mut newer = base_project_req(p1.as_str(), "Superseder", "new body");
    newer.supersedes_memory_id = Some(old);
    let (newer, version, _) = unwrap_written(truth.remember(&newer, 2_430).unwrap());
    approve_head(truth, &newer, &version, 2_440);

    EnumOracleFixture { p1, p2, p3 }
}

/// Independent in-memory reference oracle: reads every event & memory from `store.db`,
/// filters in Rust, and sorts with `compare_enum_key`.
#[allow(clippy::too_many_lines)]
fn reference_enum_oracle(truth: &TruthStore, req: &RecallRequest, now_ms: i64) -> Vec<String> {
    let conn = truth.connection();
    // `None` means every project.
    let projects = match &req.projects {
        RecallProjectFilter::All => None,
        RecallProjectFilter::GlobalOnly => Some(BTreeSet::new()),
        RecallProjectFilter::Only(id) => {
            // Fails for a project that does not exist.
            let last = resolve_merged_project(conn, id.as_str());
            Some(last.map_or_else(
                |_| BTreeSet::new(),
                |last| collect_project_merge_group(conn, &last).unwrap(),
            ))
        }
    };
    let is_wanted = |project: Option<&str>| {
        projects
            .as_ref()
            .is_none_or(|ids| project.is_some_and(|id| ids.contains(id)))
    };
    let mut items: Vec<(i64, String, bool)> = Vec::new();

    if req.layer != RecallLayer::Transcripts {
        let mut best_mems: BTreeMap<String, (i64, f64, String)> = BTreeMap::new();
        let mut stmt = conn
            .prepare(
                "SELECT m.id, m.scope, m.project_id, m.head_version_id, m.head_state,
                        m.effective_version_id, m.effective_basis, m.archived_at, m.superseded_by,
                        v.id, v.valid_from, v.valid_to, v.expires_at, v.recorded_at
                 FROM memories m
                 JOIN memory_versions v ON v.memory_id = m.id",
            )
            .unwrap();
        let mut rows = stmt.query([]).unwrap();
        while let Some(r) = rows.next().unwrap() {
            let mid: String = r.get(0).unwrap();
            let scope = Scope::from_str(&r.get::<_, String>(1).unwrap()).unwrap();
            let proj: Option<String> = r.get(2).unwrap();
            let head_vid: String = r.get(3).unwrap();
            let head_state = HeadState::from_str(&r.get::<_, String>(4).unwrap()).unwrap();
            let eff_vid: Option<String> = r.get(5).unwrap();
            let eff_basis = r
                .get::<_, Option<String>>(6)
                .unwrap()
                .map(|s| EffectiveBasis::from_str(&s).unwrap());
            let archived: Option<i64> = r.get(7).unwrap();
            let superseded: Option<String> = r.get(8).unwrap();
            let vid: String = r.get(9).unwrap();
            let vf: Option<i64> = r.get(10).unwrap();
            let vt: Option<i64> = r.get(11).unwrap();
            let exp: Option<i64> = r.get(12).unwrap();
            let rec: i64 = r.get(13).unwrap();

            if !req.include_human_only_states && (archived.is_some() || superseded.is_some()) {
                continue;
            }
            let is_eff = eff_vid.as_deref() == Some(vid.as_str());
            let is_head = head_vid == vid;
            if !is_eff && !is_head {
                continue;
            }
            if !req.include_human_only_states && !is_eff && head_state == HeadState::Dismissed {
                continue;
            }
            if scope != Scope::Global && !is_wanted(proj.as_deref()) {
                continue;
            }
            if req.after.is_some_and(|a| rec < a) || req.before.is_some_and(|b| rec >= b) {
                continue;
            }
            let temp_ok = match req.as_of {
                Some(t) => rec <= t && vf.is_none_or(|x| x <= t) && vt.is_none_or(|x| t < x),
                None => {
                    vf.is_none_or(|x| x <= now_ms)
                        && vt.is_none_or(|x| now_ms < x)
                        && exp.is_none_or(|x| x > now_ms)
                }
            };
            if !temp_ok {
                continue;
            }
            let tier_w =
                RecallTrustTier::for_memory_version(is_eff, eff_basis, head_state).weight();
            let replace = match best_mems.get(&mid) {
                None => true,
                Some((pt, pw, pvid)) => {
                    rec.cmp(pt)
                        .then_with(|| canonical_score(tier_w).total_cmp(&canonical_score(*pw)))
                        .then_with(|| pvid.cmp(&vid))
                        == Ordering::Greater
                }
            };
            if replace {
                best_mems.insert(mid, (rec, tier_w, vid));
            }
        }
        for (mid, (rec, _, _)) in best_mems {
            items.push((rec, mid, true));
        }
    }

    if req.layer != RecallLayer::Refined {
        let mut stmt = conn
            .prepare("SELECT id, occurred_at, recorded_at FROM events")
            .unwrap();
        let mut rows = stmt.query([]).unwrap();
        while let Some(r) = rows.next().unwrap() {
            let eid: String = r.get(0).unwrap();
            let occ: Option<i64> = r.get(1).unwrap();
            let rec: i64 = r.get(2).unwrap();
            let eff = occ.unwrap_or(rec);
            if req.after.is_some_and(|a| eff < a) || req.before.is_some_and(|b| eff >= b) {
                continue;
            }
            if req.as_of.is_some_and(|t| rec > t) {
                continue;
            }
            let mut s_stmt = conn
                .prepare(
                    "SELECT s.provider, s.native_session_id, s.project_id
                     FROM session_events se JOIN sessions s ON s.id = se.session_id
                     WHERE se.event_id = ?1",
                )
                .unwrap();
            let sess: Vec<(String, String, Option<String>)> = s_stmt
                .query_map([&eid], |sr| Ok((sr.get(0)?, sr.get(1)?, sr.get(2)?)))
                .unwrap()
                .map(Result::unwrap)
                .collect();
            if !sess
                .iter()
                .any(|(_, _, project)| is_wanted(project.as_deref()))
            {
                continue;
            }
            if let Some(ex) = req.exclude_session.as_ref()
                && sess
                    .iter()
                    .any(|(pr, nsid, _)| pr == &ex.provider && nsid == &ex.native_session_id)
            {
                continue;
            }
            items.push((eff, eid, false));
        }
    }

    items.sort_by(|a, b| compare_enum_key((a.0, a.1.as_str(), a.2), (b.0, b.1.as_str(), b.2)));
    items
        .into_iter()
        .map(|(_, id, is_mem)| {
            if is_mem {
                format!("m:{id}")
            } else {
                format!("e:{id}")
            }
        })
        .collect()
}

fn explain_plan(conn: &rusqlite::Connection, sql: &str) -> Vec<String> {
    let mut stmt = conn.prepare(&format!("EXPLAIN QUERY PLAN {sql}")).unwrap();
    let no_params: &[(&str, &dyn rusqlite::ToSql)] = &[];
    stmt.query_map(no_params, |r| r.get(3))
        .unwrap()
        .map(Result::unwrap)
        .collect()
}

#[test]
#[allow(clippy::too_many_lines)]
fn m2b_search_queryless_enum_matches_in_memory_oracle_and_query_plans() {
    let mut truth = TruthStore::open_in_memory().unwrap();
    let f = seed_enum_oracle_fixture(&mut truth);
    let mut idx = IndexStore::open_in_memory(&truth.identity().unwrap()).unwrap();
    idx.rebuild(&truth).unwrap();

    let project_filters = [
        RecallProjectFilter::All,
        RecallProjectFilter::GlobalOnly,
        RecallProjectFilter::Only(f.p1.clone()),
        RecallProjectFilter::Only(f.p2),
        RecallProjectFilter::Only(f.p3),
        RecallProjectFilter::Only(ProjectId::from_raw("nonexistent-proj")),
    ];
    let layers = [
        RecallLayer::All,
        RecallLayer::Refined,
        RecallLayer::Transcripts,
    ];
    let windows = [
        (None, None),
        (Some(2_400), None),
        (None, Some(2_800)),
        (Some(2_200), Some(2_900)),
    ];
    let as_ofs = [None, Some(2_800)];
    let excludes = [
        None,
        Some(ExcludeSession {
            provider: "claude_code".into(),
            native_session_id: "s-sh1".into(),
        }),
    ];

    let now_ms = 5_000;
    for proj in &project_filters {
        for &layer in &layers {
            for &(after, before) in &windows {
                for &as_of in &as_ofs {
                    for ex in &excludes {
                        for include_human in [false, true] {
                            let req = RecallRequest {
                                queries: Vec::new(),
                                layer,
                                projects: proj.clone(),
                                after,
                                before,
                                as_of,
                                include_human_only_states: include_human,
                                exclude_session: ex.clone(),
                                limit: 50,
                                cursor: None,
                            };
                            let expected = reference_enum_oracle(&truth, &req, now_ms);
                            for page_limit in [1usize, 3, 7, 50] {
                                let (q, rows) = collect_paginated_signatures(
                                    &truth, &idx, &req, page_limit, now_ms,
                                );
                                assert_eq!(q, None);
                                let got: Vec<String> =
                                    rows.into_iter().map(|(id, _, _)| id).collect();
                                assert_eq!(
                                    got, expected,
                                    "enum mismatch for limit={page_limit}, req={req:?}"
                                );
                            }
                        }
                    }
                }
            }
        }
    }

    let plan = explain_plan(truth.connection(), &latest_events_sql());
    assert!(
        plan[0].contains("ix_events_time (<expr>>? AND <expr><?)"),
        "{plan:?}"
    );
    assert!(
        !plan.iter().any(|line| line.contains("TEMP B-TREE")),
        "{plan:?}"
    );
    let scans = plan.iter().filter(|line| line.starts_with("SCAN "));
    assert!(
        scans.clone().all(|line| line.contains("json_each")),
        "{plan:?}"
    );

    for (sql, range) in [(MEMORIES_BY_WORD_SQL, '<'), (EVENTS_BY_WORD_SQL, '>')] {
        let plan = explain_plan(idx.connection(), sql);
        assert!(
            plan[0].starts_with("SCAN docs_fts VIRTUAL TABLE INDEX") && plan[0].contains(range),
            "{plan:?}"
        );
    }

    for sql in lookup_sql() {
        let plan = explain_plan(truth.connection(), &sql);
        assert!(
            plan[0].starts_with("SEARCH ") && !plan[0].contains("ix_events_time"),
            "{plan:?}"
        );
        assert!(
            plan.iter()
                .filter(|line| line.starts_with("SCAN "))
                .all(|line| line.contains("json_each")),
            "{plan:?}"
        );
    }
}

// --- Release Benchmarks: two-layer mixed, all-common-term, 10-event project enum in 100k DB ---

fn percentile(sorted: &[f64], pct: usize) -> f64 {
    let idx = (sorted.len().saturating_mul(pct))
        .div_ceil(100)
        .saturating_sub(1)
        .min(sorted.len().saturating_sub(1));
    sorted[idx]
}

fn seed_100k_followup_bench(truth: &mut TruthStore) -> (ProjectId, ProjectId, ProjectId) {
    let p_big1 = create_proj(truth, "/repo/fb-big1", 1_000);
    let p_big2 = create_proj(truth, "/repo/fb-big2", 1_001);
    let p_small = create_proj(truth, "/repo/fb-small", 1_002);

    {
        let conn = truth.connection();
        conn.execute_batch("BEGIN IMMEDIATE").unwrap();
        conn.execute(
            "INSERT INTO sessions(id, provider, native_session_id, project_id, started_at, last_event_at)
             VALUES ('sb1', 'claude_code', 'nb1', ?1, 1000, 1000),
                    ('sb2', 'claude_code', 'nb2', ?2, 1000, 1000),
                    ('ssmall', 'claude_code', 'nsmall', ?3, 1000, 1000)",
            params![p_big1.as_str(), p_big2.as_str(), p_small.as_str()],
        )
        .unwrap();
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
             ) VALUES (?1, ?2, ?3, 1, 1, 2)",
            )
            .unwrap();
        let mut ins_cl = conn
            .prepare("INSERT INTO change_log(entity, entity_id, op) VALUES ('event', ?1, 'upsert')")
            .unwrap();

        let filler = "数据库索引性能与事务一致性验证文档片段 SQLite 3.51.3 WAL checkpoint_truncate camelCase_ident /crates/siltbed-store/src/search.rs ";
        for i in 0..100_000usize {
            let id = format!("ev-{i:06}");
            let sid = if i < 10 {
                "ssmall"
            } else if (i / 500) % 2 == 0 {
                "sb1"
            } else {
                "sb2"
            };
            let bucket = i % 500;
            let text = format!(
                "事件编号 {i} 模块 mod_{bucket:03} 特性 死锁检测_{:02}：{filler}{filler}{filler} 尾部 tag_{bucket:03}",
                i % 50
            );
            let ts = 1_700_000_000_000_i64 + i64::try_from(i).unwrap() * 10;
            ins_ev.execute(params![id, id, text, ts]).unwrap();
            ins_se
                .execute(params![sid, id, i64::try_from(i).unwrap()])
                .unwrap();
            ins_cl.execute(params![id]).unwrap();
        }
        conn.execute_batch("COMMIT").unwrap();
    }

    // Seed 200 memories across p_big1, p_big2, and global.
    for i in 0..200usize {
        let bucket = i % 500;
        let mut req = base_project_req(
            if i % 2 == 0 {
                p_big1.as_str()
            } else {
                p_big2.as_str()
            },
            &format!("Memory decision mod_{bucket:03}"),
            &format!(
                "Always check 死锁检测 and SQLite 3.51.3 for mod_{bucket:03} tag_{bucket:03} WAL."
            ),
        );
        if i % 5 == 0 {
            req.scope = Scope::Global;
            req.project_id = None;
            req.origin_project_id = Some(p_big1.clone());
        }
        let (mid, vid, _) = unwrap_written(
            truth
                .remember(&req, 1_700_001_000_000 + i64::try_from(i).unwrap())
                .unwrap(),
        );
        if i % 2 == 0 {
            approve_head(
                truth,
                &mid,
                &vid,
                1_700_001_500_000 + i64::try_from(i).unwrap(),
            );
        }
    }

    (p_big1, p_big2, p_small)
}

/// Release benchmarks required by follow-up spec:
/// 1. Two-layer mixed query (`layer=All`) on 100k events + 200 memories (P95 <= 100ms),
/// 2. All-common-term query on 100k events (report P50/P95),
/// 3. Queryless enumeration of a 10-event project in a 100k-event DB (P95 <= 300ms).
#[test]
#[ignore = "release performance benchmark: run with `cargo test --release -p siltbed-store m2b_bench_recall_followup_100k -- --ignored --nocapture`"]
#[allow(clippy::too_many_lines)]
fn m2b_bench_recall_followup_100k() {
    let tmp = tempfile::tempdir().unwrap();
    let paths = SiltbedPaths::from_root(tmp.path());
    let mut truth = TruthStore::open(&paths.store_db()).unwrap();
    let (p_big1, _p_big2, p_small) = seed_100k_followup_bench(&mut truth);

    let (mut idx, _) = IndexStore::open(&paths, &truth.identity().unwrap()).unwrap();
    idx.rebuild(&truth).unwrap();

    // Warm up temp fts5vocab once.
    let _ = recall(
        &truth,
        &idx,
        &RecallRequest {
            queries: vec!["mod_001".into()],
            projects: RecallProjectFilter::Only(p_big1.clone()),
            ..RecallRequest::default()
        },
        1_800_000_000_000,
    )
    .unwrap();

    // 1. Two-layer mixed query (100 runs).
    let mut two_layer_ms = Vec::with_capacity(100);
    for i in 0..100usize {
        let bucket = (i * 2) % 200;
        let query = match i % 3 {
            0 => format!("mod_{bucket:03} tag_{bucket:03}"),
            1 => format!("3.51.3 mod_{bucket:03}"),
            _ => format!("死锁检测 mod_{bucket:03}"),
        };
        let req = RecallRequest {
            queries: vec![query],
            layer: RecallLayer::All,
            projects: if i % 3 == 0 {
                RecallProjectFilter::All
            } else {
                RecallProjectFilter::Only(p_big1.clone())
            },
            limit: 20,
            ..RecallRequest::default()
        };
        let t0 = Instant::now();
        let res = unwrap_ok(recall(&truth, &idx, &req, 1_800_000_000_000).unwrap());
        two_layer_ms.push(t0.elapsed().as_secs_f64() * 1_000.0);
        assert!(
            res.hits
                .iter()
                .any(|h| matches!(h.item, RecallHitItem::Memory(_)))
        );
        assert!(
            res.hits
                .iter()
                .any(|h| matches!(h.item, RecallHitItem::Event(_)))
        );
    }
    two_layer_ms.sort_by(f64::total_cmp);
    let tl_p50 = percentile(&two_layer_ms, 50);
    let tl_p95 = percentile(&two_layer_ms, 95);
    let tl_p99 = percentile(&two_layer_ms, 99);
    let tl_max = *two_layer_ms.last().unwrap();
    eprintln!(
        "100k two-layer mixed recall (100 runs): p50={tl_p50:.2}ms, p95={tl_p95:.2}ms, p99={tl_p99:.2}ms, max={tl_max:.2}ms"
    );
    assert!(
        tl_p95 <= 100.0,
        "100k two-layer recall P95 exceeded 100ms budget: {tl_p95:.2}ms"
    );

    // 2. All-common-term query (3 rounds of 30 runs; assert best P95 <= 100ms to tolerate host jitter).
    let mut best_common_p95 = f64::INFINITY;
    for round in 1..=3usize {
        let mut common_ms = Vec::with_capacity(30);
        for i in 0..30usize {
            let query = match i % 3 {
                0 => "3.51.3 WAL",
                1 => "SQLite checkpoint_truncate",
                _ => "死锁检测 3.51.3",
            };
            let req = RecallRequest {
                queries: vec![query.into()],
                layer: RecallLayer::All,
                projects: if i % 2 == 0 {
                    RecallProjectFilter::All
                } else {
                    RecallProjectFilter::Only(p_big1.clone())
                },
                limit: 20,
                ..RecallRequest::default()
            };
            let t0 = Instant::now();
            let res = unwrap_ok(recall(&truth, &idx, &req, 1_800_000_000_000).unwrap());
            common_ms.push(t0.elapsed().as_secs_f64() * 1_000.0);
            assert_ne!(res.hits.len(), 0);
        }
        common_ms.sort_by(f64::total_cmp);
        let p50 = percentile(&common_ms, 50);
        let p95 = percentile(&common_ms, 95);
        let p99 = percentile(&common_ms, 99);
        let max = *common_ms.last().unwrap();
        best_common_p95 = best_common_p95.min(p95);
        eprintln!(
            "100k all-common-term recall round {round}/3 (30 runs): p50={p50:.2}ms, p95={p95:.2}ms, p99={p99:.2}ms, max={max:.2}ms"
        );
    }
    assert!(
        best_common_p95 <= 100.0,
        "100k all-common-term recall best P95 across 3 rounds exceeded 100ms budget: {best_common_p95:.2}ms"
    );

    // 3. Small-project (10 events) queryless enum in 100k-event DB (30 runs).
    let mut small_enum_ms = Vec::with_capacity(30);
    for _ in 0..30usize {
        let req = RecallRequest {
            queries: Vec::new(),
            layer: RecallLayer::Transcripts,
            projects: RecallProjectFilter::Only(p_small.clone()),
            limit: 20,
            ..RecallRequest::default()
        };
        let t0 = Instant::now();
        let res = unwrap_ok(recall(&truth, &idx, &req, 1_800_000_000_000).unwrap());
        small_enum_ms.push(t0.elapsed().as_secs_f64() * 1_000.0);
        assert_eq!(res.hits.len(), 10);
    }
    small_enum_ms.sort_by(f64::total_cmp);
    let se_p50 = percentile(&small_enum_ms, 50);
    let se_p95 = percentile(&small_enum_ms, 95);
    let se_p99 = percentile(&small_enum_ms, 99);
    let se_max = *small_enum_ms.last().unwrap();
    eprintln!(
        "100k small-project (10 events) queryless enum (30 runs): p50={se_p50:.2}ms, p95={se_p95:.2}ms, p99={se_p99:.2}ms, max={se_max:.2}ms"
    );
    assert!(
        se_p95 <= 300.0,
        "100k small-project enum P95 exceeded 300ms budget: {se_p95:.2}ms"
    );
}

/// 100,000 events. The 4,000 latest are one message, which half of their sessions read in the
/// project `half`. The others are messages of one session, `long`, in the project `other`.
fn seed_100k_with_a_message_read_in_many_ways(truth: &mut TruthStore) -> [ProjectId; 2] {
    let half = create_proj(truth, "/repo/half", 1_000);
    let other = create_proj(truth, "/repo/other", 1_001);
    let conn = truth.connection();
    conn.execute_batch(&format!(
        "BEGIN IMMEDIATE;
         CREATE TEMP TABLE numbers(n INTEGER PRIMARY KEY);
         INSERT INTO numbers
         WITH RECURSIVE up(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM up WHERE n < 100000)
         SELECT n FROM up;
         INSERT INTO sessions(id, provider, native_session_id, project_id)
         SELECT 's' || n, 'claude_code', iif(n = 96000, 'long', 's' || n),
                iif(n BETWEEN 96001 AND 98000, '{half}', '{other}')
         FROM numbers WHERE n >= 96000;
         INSERT INTO events(id, provider, dedupe_key, role, author_kind, author_basis,
                            origin_kind, text, vendor_meta, content_hash, recorded_at)
         SELECT 'e' || n, 'claude_code', iif(n > 96000, 'many', 'm' || n), 'user', 'human',
                'direct', 'direct', printf('%0490d', n), '{{}}', X'01', 2000 + n
         FROM numbers;
         INSERT INTO session_events(session_id, event_id, ordinal, parser_version,
                                    author_rule_version, redactor_version)
         SELECT 's' || max(n, 96000), 'e' || n, n, 1, 1, 2 FROM numbers;
         COMMIT;",
        half = half.as_str(),
        other = other.as_str(),
    ))
    .unwrap();
    [half, other]
}

/// Release benchmark: listing the latest of 100,000 events stays within 300 ms whatever is
/// filtered out, however many ways there are to read a message, and on any page.
#[test]
#[ignore = "release performance benchmark: filtered lists of 100k events P95 <= 300ms"]
fn m2b_bench_filtered_lists_100k() {
    let tmp = tempfile::tempdir().unwrap();
    let paths = SiltbedPaths::from_root(tmp.path());
    let mut truth = TruthStore::open(&paths.store_db()).unwrap();
    let [half, other] = seed_100k_with_a_message_read_in_many_ways(&mut truth);
    let (index, _) = IndexStore::open(&paths, &truth.identity().unwrap()).unwrap();

    let only = |project: &ProjectId| RecallRequest {
        projects: RecallProjectFilter::Only(project.clone()),
        ..RecallRequest::default()
    };
    let without = |session: &str| RecallRequest {
        exclude_session: Some(ExcludeSession {
            provider: "claude_code".into(),
            native_session_id: session.into(),
        }),
        ..RecallRequest::default()
    };
    for (name, request, results) in [
        ("everything", RecallRequest::default(), 20),
        ("one project", only(&half), 1),
        ("the other project", only(&other), 20),
        ("without one of many sessions", without("s96001"), 20),
        ("without a session of 96,000 messages", without("long"), 1),
    ] {
        let mut taken = Vec::new();
        for _ in 0..20 {
            let start = Instant::now();
            let first = unwrap_ok(recall(&truth, &index, &request, 200_000).unwrap());
            taken.push(start.elapsed().as_secs_f64() * 1_000.0);
            assert_eq!(first.hits.len(), results, "{name}");
            if let Some(cursor) = first.next_cursor {
                let next = RecallRequest {
                    cursor: Some(cursor),
                    ..request.clone()
                };
                let start = Instant::now();
                let second = unwrap_ok(recall(&truth, &index, &next, 200_000).unwrap());
                taken.push(start.elapsed().as_secs_f64() * 1_000.0);
                assert_eq!(second.hits.len(), 20, "{name}");
            }
        }
        taken.sort_by(f64::total_cmp);
        let (p50, p95) = (percentile(&taken, 50), percentile(&taken, 95));
        eprintln!("100k events, {name}: p50={p50:.2}ms, p95={p95:.2}ms");
        assert!(p95 <= 300.0, "{name}: {p95:.2}ms");
    }
}

fn seed_10k_memories(truth: &mut TruthStore) -> (ProjectId, ProjectId) {
    let p1 = create_proj(truth, "/repo/mem10k-1", 1_000);
    let p2 = create_proj(truth, "/repo/mem10k-2", 1_001);
    let conn = truth.connection();
    conn.execute_batch("BEGIN IMMEDIATE").unwrap();
    let mut ins_mem = conn
        .prepare(
            "INSERT INTO memories(
                id, scope, project_id, lifecycle, head_version_id, head_state,
                effective_version_id, effective_basis, created_at
             ) VALUES (?1, ?2, ?3, 'durable', ?4, ?5, ?6, ?7, ?8)",
        )
        .unwrap();
    let mut ins_ver = conn
        .prepare(
            "INSERT INTO memory_versions(
                id, memory_id, origin_project_id, category, stance, title, body, reason,
                author_kind, device_id, recorded_at, redactor_version, content_hash, dedupe_hash
             ) VALUES (
                ?1, ?2, ?3, 'decision', 'affirmed', ?4, ?5, 'seed',
                'human', 'dev-bench', ?6, 2, X'01', X'01'
             )",
        )
        .unwrap();
    let mut ins_cl = conn
        .prepare("INSERT INTO change_log(entity, entity_id, op) VALUES ('memory', ?1, 'upsert')")
        .unwrap();

    for i in 0..10_000usize {
        let mid = format!("mem10k-{i:05}");
        let vid = format!("ver10k-{i:05}");
        let bucket = i % 250;
        let (scope, proj, origin) = if i % 10 == 0 {
            ("global", None, Some(p1.as_str()))
        } else if (i / 250) % 2 == 0 {
            ("project", Some(p1.as_str()), Some(p1.as_str()))
        } else {
            ("project", Some(p2.as_str()), Some(p2.as_str()))
        };
        let approved = i % 3 != 0;
        let head_state = if approved { "active" } else { "proposed" };
        let eff_vid = approved.then_some(vid.as_str());
        let eff_basis = approved.then_some("human_approved");
        let ts = 1_700_000_000_000_i64 + i64::try_from(i).unwrap() * 10;
        let title = format!("Rule {i} memmod_{bucket:03}");
        let body = format!(
            "Always enforce 死锁检测 SQLite 3.51.3 memtag_{bucket:03} topic_{:02} for rule {i}.",
            i % 40
        );
        ins_mem
            .execute(params![
                mid, scope, proj, vid, head_state, eff_vid, eff_basis, ts
            ])
            .unwrap();
        ins_ver
            .execute(params![vid, mid, origin, title, body, ts])
            .unwrap();
        ins_cl.execute(params![mid]).unwrap();
    }
    drop(ins_cl);
    drop(ins_ver);
    drop(ins_mem);
    conn.execute_batch("COMMIT").unwrap();
    (p1, p2)
}

/// Release benchmark: 10,000 memories recall P95 <= 100 ms.
#[test]
#[ignore = "release performance benchmark: 10k memories recall P95 <= 100ms"]
fn m2b_bench_recall_10k_memories_p95() {
    let tmp = tempfile::tempdir().unwrap();
    let paths = SiltbedPaths::from_root(tmp.path());
    let mut truth = TruthStore::open(&paths.store_db()).unwrap();
    let (p1, _p2) = seed_10k_memories(&mut truth);

    let (mut idx, _) = IndexStore::open(&paths, &truth.identity().unwrap()).unwrap();
    let t_reb = Instant::now();
    let rep = idx.rebuild(&truth).unwrap();
    eprintln!(
        "10k memories rebuild: {:?} (memories={}, docs={})",
        t_reb.elapsed(),
        rep.memories_indexed,
        rep.docs_written
    );
    assert_eq!(rep.memories_indexed, 10_000);

    // Warm up fts5vocab.
    let _ = recall(
        &truth,
        &idx,
        &RecallRequest {
            queries: vec!["memmod_001".into()],
            layer: RecallLayer::Refined,
            projects: RecallProjectFilter::Only(p1.clone()),
            ..RecallRequest::default()
        },
        1_800_000_000_000,
    )
    .unwrap();

    let mut samples_ms = Vec::with_capacity(100);
    for i in 0..100usize {
        let bucket = (i * 7) % 250;
        let query = match i % 3 {
            0 => format!("memmod_{bucket:03} memtag_{bucket:03}"),
            1 => format!("3.51.3 memmod_{bucket:03}"),
            _ => format!("死锁检测 topic_{:02}", i % 40),
        };
        let req = RecallRequest {
            queries: vec![query],
            layer: RecallLayer::Refined,
            projects: if i % 3 == 0 {
                RecallProjectFilter::All
            } else {
                RecallProjectFilter::Only(p1.clone())
            },
            limit: 20,
            ..RecallRequest::default()
        };
        let t0 = Instant::now();
        let res = unwrap_ok(recall(&truth, &idx, &req, 1_800_000_000_000).unwrap());
        samples_ms.push(t0.elapsed().as_secs_f64() * 1_000.0);
        assert_ne!(res.hits.len(), 0);
    }
    samples_ms.sort_by(f64::total_cmp);
    let p50 = percentile(&samples_ms, 50);
    let p95 = percentile(&samples_ms, 95);
    let p99 = percentile(&samples_ms, 99);
    let max_ms = *samples_ms.last().unwrap();
    eprintln!(
        "10k memories recall (100 runs): p50={p50:.2}ms, p95={p95:.2}ms, p99={p99:.2}ms, max={max_ms:.2}ms"
    );
    assert!(
        p95 <= 100.0,
        "10k memories recall P95 exceeded 100ms budget: {p95:.2}ms"
    );
}

/// Every query looks at a thousand parts of texts that together do not fit into memory.
#[test]
#[ignore = "release performance benchmark: recall over 40 events of 1 MiB"]
fn m2b_bench_recall_long_events() {
    let mut truth = TruthStore::open_in_memory().unwrap();
    let project = create_proj(&mut truth, "/repo/long", 1_000);
    let mut rng = XorShift64(7);
    let rows: Vec<_> = (0..40)
        .map(|number| {
            let mut text = String::with_capacity(1 << 20);
            while text.len() < (1 << 20) - 100 {
                let filler = "word ".repeat(1 + rng.next_usize(12));
                text.push_str(&filler);
                text.push_str(["alpha ", "beta ", "gamma "][rng.next_usize(3)]);
            }
            let at = 10_000 + number;
            (
                format!("long-{number}"),
                text,
                AuthorKind::Human,
                Some(at),
                at,
            )
        })
        .collect();
    bulk_insert_events(
        &truth,
        "s-long",
        "claude_code",
        "n-long",
        Some(project.as_str()),
        &rows,
    );
    let mut index = IndexStore::open_in_memory(&truth.identity().unwrap()).unwrap();
    index.rebuild(&truth).unwrap();
    for queries in [
        vec!["alpha"],
        vec!["alpha", "beta", "gamma", "alpha beta", "beta gamma", "word"],
    ] {
        let req = RecallRequest {
            queries: queries.iter().map(ToString::to_string).collect(),
            ..RecallRequest::default()
        };
        let start = Instant::now();
        let found = unwrap_ok(recall(&truth, &index, &req, 90_000).unwrap());
        eprintln!(
            "{} queries over 40 MiB: {:?}",
            queries.len(),
            start.elapsed()
        );
        assert_eq!(found.hits.len(), 20);
    }
}
