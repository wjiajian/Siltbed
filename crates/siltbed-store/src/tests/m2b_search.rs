//! Comprehensive §3.6 & §4 M2b retrieval (`recall`) and sharing preview (`count_events_sharing_text`) tests:
//! FTS5 syntax injection & validation, CJK uni/bi/mixed/identifiers/paths/versions,
//! project scope isolation (merge groups, unassigned, cross-project shared events, `exclude_session`),
//! `after`/`before`/`as_of`/`now_ms` & `include_human_only_states`,
//! trust-tier ranking, `head` + `effective` merging, `match_quality` three bands,
//! pagination without duplicates/omissions & cursor query-change rejection,
//! stale/ahead/deleted index safety & read-only connections, `count_events_sharing_text`,
//! and the `#[ignore]` 100k-event `recall` P95 <= 100ms release benchmark.

use std::collections::BTreeSet;
use std::time::Instant;

use rusqlite::{named_params, params};
use siltbed_core::ids::{EventId, MemoryId, ProjectId};
use siltbed_core::model::{AuthorKind, MatchQuality, QuotedSpan, Scope, TranscriptRole};
use siltbed_core::paths::SiltbedPaths;
use siltbed_core::quote::slice_by_char_span;
use siltbed_core::recall::MAX_SNIPPET_CHARS;
use siltbed_core::trust::WriteActor;

use super::m2a_ingest::{make_cursor, make_event, make_session, unwrap_resolved};
use super::{approve_head, base_project_req, unwrap_written};
use crate::search::{EVENTS_BY_WORD_SQL, MEMORIES_BY_WORD_SQL};
use crate::{
    ArchiveRequest, DismissOutcome, ExcludeSession, IndexStore, IngestBatch, IngestOutcome,
    ProjectIdentity, PurgeOutcome, PurgeTarget, RecallHit, RecallHitItem, RecallInvalidReason,
    RecallLayer, RecallOutcome, RecallProjectFilter, RecallRequest, RecallResult, RecallTrustTier,
    TruthStore, count_events_sharing_text, recall,
};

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

#[allow(clippy::too_many_arguments)]
fn ingest_one(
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

fn unwrap_recall_ok(outcome: RecallOutcome) -> RecallResult {
    match outcome {
        RecallOutcome::Ok(res) => res,
        RecallOutcome::InvalidRequest(reason) => {
            panic!("expected RecallOutcome::Ok, got InvalidRequest({reason:?})")
        }
    }
}

fn hit_id(hit: &RecallHit) -> String {
    match &hit.item {
        RecallHitItem::Memory(m) => format!("m:{}", m.memory_id),
        RecallHitItem::Event(e) => format!("e:{}", e.event_id),
    }
}

#[test]
fn m2b_search_fts_syntax_injection_and_request_validation() {
    let mut truth = TruthStore::open_in_memory().unwrap();
    let pid = create_proj(&mut truth, "/repo/inj", 1_000);
    let left = ingest_one(
        &mut truth,
        "/logs/inj1.jsonl",
        "s1",
        Some(&pid),
        "dk-1",
        "SQLite deadlock detection avoids corruption",
        AuthorKind::Human,
        Some(2_000),
        2_000,
    );
    let right = ingest_one(
        &mut truth,
        "/logs/inj2.jsonl",
        "s2",
        Some(&pid),
        "dk-2",
        "Unrelated topic about apples and oranges",
        AuthorKind::Human,
        Some(2_100),
        2_100,
    );

    let mut idx = IndexStore::open_in_memory(&truth.identity().unwrap()).unwrap();
    idx.catch_up(&truth).unwrap();

    // Validation bounds return InvalidRequest (not Err).
    let too_many = RecallRequest {
        queries: (0..9).map(|i| format!("q{i}")).collect(),
        ..RecallRequest::default()
    };
    assert_eq!(
        recall(&truth, &idx, &too_many, 5_000).unwrap(),
        RecallOutcome::InvalidRequest(RecallInvalidReason::TooManyQueries)
    );

    let too_long = RecallRequest {
        queries: vec!["a".repeat(513)],
        ..RecallRequest::default()
    };
    assert_eq!(
        recall(&truth, &idx, &too_long, 5_000).unwrap(),
        RecallOutcome::InvalidRequest(RecallInvalidReason::QueryTooLong)
    );

    for bad_limit in [0usize, 51usize] {
        let req = RecallRequest {
            limit: bad_limit,
            ..RecallRequest::default()
        };
        assert_eq!(
            recall(&truth, &idx, &req, 5_000).unwrap(),
            RecallOutcome::InvalidRequest(RecallInvalidReason::InvalidLimit)
        );
    }

    // FTS5 syntax injection inputs never error and never act as FTS operators.
    for adversarial in [
        r#""unterminated quote"#,
        "dead*",
        "NEAR/2(deadlock, apples)",
        "bi:deadlock",
        "uni:apples",
        "ident:deadlock OR apples",
        "NOT apples",
        "^SQLite (a OR b)",
        "deadlock\0injected",
        "*** ??? !!! () \"\"",
        "OR AND NOT",
    ] {
        let req = RecallRequest {
            queries: vec![adversarial.to_string()],
            ..RecallRequest::default()
        };
        let res = unwrap_recall_ok(recall(&truth, &idx, &req, 5_000).unwrap());
        // Injection must NOT match the unrelated "apples" event when searching "dead*" / "NOT apples".
        if adversarial == "dead*"
            || adversarial == "*** ??? !!! () \"\""
            || adversarial == "OR AND NOT"
        {
            assert_eq!(res.hits.len(), 0, "unexpected hit for {adversarial:?}");
            assert_eq!(res.match_quality, Some(MatchQuality::None));
        }
    }

    // A NUL byte separates two words. Each of them finds its own event.
    let nul_res = unwrap_recall_ok(
        recall(
            &truth,
            &idx,
            &RecallRequest {
                queries: vec!["deadlock\0apples".into()],
                ..RecallRequest::default()
            },
            5_000,
        )
        .unwrap(),
    );
    let found: BTreeSet<String> = nul_res.hits.iter().map(hit_id).collect();
    assert_eq!(
        found,
        BTreeSet::from([left, right].map(|id| format!("e:{id}")))
    );
}

#[test]
fn m2b_search_finds_text_that_looks_like_fts_syntax() {
    let mut truth = TruthStore::open_in_memory().unwrap();
    let pid = create_proj(&mut truth, "/repo/literal", 1_000);
    let mut idx = IndexStore::open_in_memory(&truth.identity().unwrap()).unwrap();
    // Such a query looks for its words like any other, so it finds the text it was copied from.
    for (at, literal) in [
        r#""unterminated quote"#,
        "dead*",
        "NEAR/2(deadlock, apples)",
        "bi:deadlock",
        "uni:apples",
        "ident:deadlock OR apples",
        "NOT apples",
        "^SQLite (a OR b)",
        "OR AND NOT",
    ]
    .into_iter()
    .enumerate()
    {
        let session = format!("literal-{at}");
        let copied_from = ingest_one(
            &mut truth,
            &format!("/logs/{session}.jsonl"),
            &session,
            Some(&pid),
            &session,
            literal,
            AuthorKind::Human,
            Some(3_000),
            3_000,
        );
        idx.catch_up(&truth).unwrap();
        let req = RecallRequest {
            queries: vec![literal.to_string()],
            ..RecallRequest::default()
        };
        let res = unwrap_recall_ok(recall(&truth, &idx, &req, 5_000).unwrap());
        let best = res.hits.first().unwrap();
        assert_eq!(hit_id(best), format!("e:{copied_from}"), "{literal:?}");
        assert!((best.coverage - 1.0).abs() < 1e-9, "{literal:?}");
        assert_eq!(res.match_quality, Some(MatchQuality::Strong));
    }
}

#[test]
fn m2b_search_cjk_uni_bi_mixed_identifiers_paths_versions_and_multi_query() {
    let mut truth = TruthStore::open_in_memory().unwrap();
    let pid = create_proj(&mut truth, "/repo/lex", 1_000);
    let e_cjk = ingest_one(
        &mut truth,
        "/logs/l1.jsonl",
        "s1",
        Some(&pid),
        "dk-cjk",
        "数据库死锁检测与锁粒度优化策略",
        AuthorKind::Human,
        Some(2_000),
        2_000,
    );
    let e_code = ingest_one(
        &mut truth,
        "/logs/l2.jsonl",
        "s2",
        Some(&pid),
        "dk-code",
        "Inspect camelCaseToken, snake_case_fn, kebab-case-flag, .env, __init__, and /src/main.rs in kit-3.51.3.zip (3.51.3版)",
        AuthorKind::Human,
        Some(2_100),
        2_100,
    );

    let mut idx = IndexStore::open_in_memory(&truth.identity().unwrap()).unwrap();
    idx.catch_up(&truth).unwrap();

    // Single CJK char (`uni`), multi-CJK (`bi`), mixed CJK + version, identifiers, paths, dotfile, dunder.
    for (q, expected_ev) in [
        ("锁", &e_cjk),
        ("死锁检测", &e_cjk),
        ("camelCaseToken", &e_code),
        ("camel", &e_code),
        ("snake_case_fn", &e_code),
        ("kebab-case-flag", &e_code),
        (".env", &e_code),
        ("__init__", &e_code),
        ("/src/main.rs", &e_code),
        ("3.51.3", &e_code),
        ("3.51.3版", &e_code),
    ] {
        let res = unwrap_recall_ok(
            recall(
                &truth,
                &idx,
                &RecallRequest {
                    queries: vec![q.into()],
                    ..RecallRequest::default()
                },
                5_000,
            )
            .unwrap(),
        );
        assert_eq!(res.match_quality, Some(MatchQuality::Strong), "query {q:?}");
        assert!(
            res.hits
                .iter()
                .any(|h| matches!(&h.item, RecallHitItem::Event(e) if e.event_id == *expected_ev)),
            "query {q:?} missed expected event"
        );
    }

    // Version number must NOT shatter into "51".
    let shard_res = unwrap_recall_ok(
        recall(
            &truth,
            &idx,
            &RecallRequest {
                queries: vec!["51".into()],
                ..RecallRequest::default()
            },
            5_000,
        )
        .unwrap(),
    );
    assert_eq!(shard_res.hits.len(), 0);
    assert_eq!(shard_res.match_quality, Some(MatchQuality::None));

    // Multi-query bilingual synonyms hit both Chinese and English documents with Strong coverage.
    let multi_res = unwrap_recall_ok(
        recall(
            &truth,
            &idx,
            &RecallRequest {
                queries: vec!["死锁检测".into(), "camelCaseToken".into()],
                ..RecallRequest::default()
            },
            5_000,
        )
        .unwrap(),
    );
    assert_eq!(multi_res.match_quality, Some(MatchQuality::Strong));
    assert_eq!(multi_res.hits.len(), 2);
}

struct ScopeFixture {
    p1: ProjectId,
    p2: ProjectId,
    p3: ProjectId,
    m_global: MemoryId,
    m_p1: MemoryId,
    m_p2: MemoryId,
    m_p3: MemoryId,
    e_p1: EventId,
    e_p2: EventId,
    e_p3: EventId,
    e_un: EventId,
    e_shared: EventId,
}

#[allow(clippy::too_many_lines)]
fn seed_project_scope_fixture(truth: &mut TruthStore) -> ScopeFixture {
    let p1 = create_proj(truth, "/repo/p1", 1_000);
    let p2 = create_proj(truth, "/repo/p2", 1_001);
    let p3 = create_proj(truth, "/repo/p3", 1_002);

    let mut g_req = base_project_req(p1.as_str(), "Global walrule", "Shared walrule policy");
    g_req.scope = Scope::Global;
    g_req.project_id = None;
    g_req.origin_project_id = Some(p1.clone());
    let (m_global, vg, _) = unwrap_written(truth.remember(&g_req, 2_000).unwrap());
    approve_head(truth, &m_global, &vg, 2_001);

    let (m_p1, _, _) = unwrap_written(
        truth
            .remember(
                &base_project_req(p1.as_str(), "P1 walrule", "walrule in p1"),
                2_010,
            )
            .unwrap(),
    );
    let (m_p2, _, _) = unwrap_written(
        truth
            .remember(
                &base_project_req(p2.as_str(), "P2 walrule", "walrule in p2"),
                2_020,
            )
            .unwrap(),
    );
    let (m_p3, _, _) = unwrap_written(
        truth
            .remember(
                &base_project_req(p3.as_str(), "P3 walrule", "walrule in p3"),
                2_030,
            )
            .unwrap(),
    );

    let e_p1 = ingest_one(
        truth,
        "/l/p1",
        "sp1",
        Some(&p1),
        "dk-p1",
        "walrule event p1",
        AuthorKind::Human,
        Some(2_100),
        2_100,
    );
    let e_p2 = ingest_one(
        truth,
        "/l/p2",
        "sp2",
        Some(&p2),
        "dk-p2",
        "walrule event p2",
        AuthorKind::Human,
        Some(2_110),
        2_110,
    );
    let e_p3 = ingest_one(
        truth,
        "/l/p3",
        "sp3",
        Some(&p3),
        "dk-p3",
        "walrule event p3",
        AuthorKind::Human,
        Some(2_120),
        2_120,
    );
    let e_un = ingest_one(
        truth,
        "/l/un",
        "sun",
        None,
        "dk-un",
        "walrule event unassigned",
        AuthorKind::Human,
        Some(2_130),
        2_130,
    );
    let e_shared = ingest_one(
        truth,
        "/l/sh1",
        "ssh1",
        Some(&p1),
        "dk-sh",
        "walrule shared cross project",
        AuthorKind::Human,
        Some(2_140),
        2_140,
    );
    let _ = ingest_one(
        truth,
        "/l/sh2",
        "ssh2",
        Some(&p3),
        "dk-sh",
        "walrule shared cross project",
        AuthorKind::Human,
        Some(2_140),
        2_141,
    );

    ScopeFixture {
        p1,
        p2,
        p3,
        m_global,
        m_p1,
        m_p2,
        m_p3,
        e_p1,
        e_p2,
        e_p3,
        e_un,
        e_shared,
    }
}

#[test]
#[allow(clippy::too_many_lines)]
fn m2b_search_project_scope_merge_groups_unassigned_cross_project_and_exclude_session() {
    let mut truth = TruthStore::open_in_memory().unwrap();
    let f = seed_project_scope_fixture(&mut truth);

    let mut idx = IndexStore::open_in_memory(&truth.identity().unwrap()).unwrap();
    idx.catch_up(&truth).unwrap();

    // Merge p2 into p1 AFTER indexing (coarse filter must expand merge group without missing).
    truth
        .connection()
        .execute(
            "UPDATE projects SET merged_into = ?1 WHERE id = ?2",
            params![f.p1.as_str(), f.p2.as_str()],
        )
        .unwrap();

    let run_proj = |filter: RecallProjectFilter, ex: Option<ExcludeSession>| -> BTreeSet<String> {
        let res = unwrap_recall_ok(
            recall(
                &truth,
                &idx,
                &RecallRequest {
                    queries: vec!["walrule".into()],
                    projects: filter,
                    exclude_session: ex,
                    limit: 50,
                    ..RecallRequest::default()
                },
                5_000,
            )
            .unwrap(),
        );
        res.hits.iter().map(hit_id).collect()
    };

    let m_global = f.m_global;
    let p1 = f.p1;
    let p2 = f.p2;
    let p3 = f.p3;
    let m_p1 = f.m_p1;
    let m_p2 = f.m_p2;
    let m_p3 = f.m_p3;
    let e_p1 = f.e_p1;
    let e_p2 = f.e_p2;
    let e_p3 = f.e_p3;
    let e_un = f.e_un;
    let e_shared = f.e_shared;

    // GlobalOnly: ONLY global memory, zero events (indexed search, queryless enum, human-only scan).
    assert_eq!(
        run_proj(RecallProjectFilter::GlobalOnly, None),
        BTreeSet::from([format!("m:{m_global}")])
    );
    for (queries, human_only) in [(vec![], false), (vec!["walrule".into()], true)] {
        let res = unwrap_recall_ok(
            recall(
                &truth,
                &idx,
                &RecallRequest {
                    queries,
                    projects: RecallProjectFilter::GlobalOnly,
                    include_human_only_states: human_only,
                    limit: 50,
                    ..RecallRequest::default()
                },
                5_000,
            )
            .unwrap(),
        );
        let ids: BTreeSet<String> = res.hits.iter().map(hit_id).collect();
        assert_eq!(ids, BTreeSet::from([format!("m:{m_global}")]));
    }

    // Only(p1) and Only(p2) return identical merged-group sets: global + p1 + p2 + shared(p1+p3).
    let expected_p1_group = BTreeSet::from([
        format!("m:{m_global}"),
        format!("m:{m_p1}"),
        format!("m:{m_p2}"),
        format!("e:{e_p1}"),
        format!("e:{e_p2}"),
        format!("e:{e_shared}"),
    ]);
    assert_eq!(
        run_proj(RecallProjectFilter::Only(p1.clone()), None),
        expected_p1_group
    );
    assert_eq!(
        run_proj(RecallProjectFilter::Only(p2), None),
        expected_p1_group
    );

    // Only(p3): global + p3 + shared(p1+p3), excluding p1/p2/unassigned.
    assert_eq!(
        run_proj(RecallProjectFilter::Only(p3), None),
        BTreeSet::from([
            format!("m:{m_global}"),
            format!("m:{m_p3}"),
            format!("e:{e_p3}"),
            format!("e:{e_shared}"),
        ])
    );

    // Unassigned appears ONLY in All.
    let all_ids = run_proj(RecallProjectFilter::All, None);
    assert!(all_ids.contains(&format!("e:{e_un}")));
    assert_eq!(all_ids.len(), 9);

    // exclude_session drops events linked to that session (including shared event) but keeps memories.
    let ex_ids = run_proj(
        RecallProjectFilter::Only(p1),
        Some(ExcludeSession {
            provider: "claude_code".into(),
            native_session_id: "ssh1".into(),
        }),
    );
    assert!(!ex_ids.contains(&format!("e:{e_shared}")));
    assert!(ex_ids.contains(&format!("e:{e_p1}")));
    assert!(ex_ids.contains(&format!("m:{m_p1}")));
}

fn seed_temporal_fixture(
    truth: &mut TruthStore,
    pid: &ProjectId,
) -> (EventId, EventId, MemoryId, MemoryId, MemoryId) {
    let e_in = ingest_one(
        truth,
        "/l/t1",
        "s1",
        Some(pid),
        "dk-in",
        "chronos marker",
        AuthorKind::Human,
        Some(2_000),
        2_500,
    );
    let e_out = ingest_one(
        truth,
        "/l/t2",
        "s2",
        Some(pid),
        "dk-out",
        "chronos marker",
        AuthorKind::Human,
        None,
        3_000,
    );

    let mut r_mem = base_project_req(pid.as_str(), "Chronos mem", "chronos validity test");
    r_mem.valid_from = Some(1_500);
    r_mem.valid_to = Some(4_000);
    r_mem.expires_at = Some(3_500);
    let (m_valid, mv1, _) = unwrap_written(truth.remember(&r_mem, 2_200).unwrap());
    approve_head(truth, &m_valid, &mv1, 2_210);

    let (m_arch, _, _) = unwrap_written(
        truth
            .remember(
                &base_project_req(pid.as_str(), "Arch chronos", "archived chronos body"),
                2_300,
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
            2_310,
        )
        .unwrap();

    let (m_dism, mdv, _) = unwrap_written(
        truth
            .remember(
                &base_project_req(pid.as_str(), "Dism chronos", "dismissed chronos body"),
                2_400,
            )
            .unwrap(),
    );
    assert!(matches!(
        truth.dismiss(&m_dism, &mdv, None, 2_410).unwrap(),
        DismissOutcome::Dismissed { .. }
    ));

    (e_in, e_out, m_valid, m_arch, m_dism)
}

#[test]
fn m2b_search_time_bounds_as_of_expiry_and_human_only_states() {
    let mut truth = TruthStore::open_in_memory().unwrap();
    let pid = create_proj(&mut truth, "/repo/time", 1_000);
    let (e_in, e_out, m_valid, m_arch, m_dism) = seed_temporal_fixture(&mut truth, &pid);

    let mut idx = IndexStore::open_in_memory(&truth.identity().unwrap()).unwrap();
    idx.catch_up(&truth).unwrap();

    let res_window = unwrap_recall_ok(
        recall(
            &truth,
            &idx,
            &RecallRequest {
                queries: vec!["chronos".into()],
                after: Some(2_000),
                before: Some(3_000),
                ..RecallRequest::default()
            },
            3_000,
        )
        .unwrap(),
    );
    let ids: BTreeSet<String> = res_window.hits.iter().map(hit_id).collect();
    assert_eq!(
        ids,
        BTreeSet::from([format!("e:{e_in}"), format!("m:{m_valid}")])
    );
    assert!(!ids.contains(&format!("e:{e_out}")));

    let res_exp = unwrap_recall_ok(
        recall(
            &truth,
            &idx,
            &RecallRequest {
                queries: vec!["chronos".into()],
                layer: RecallLayer::Refined,
                ..RecallRequest::default()
            },
            3_500,
        )
        .unwrap(),
    );
    assert_eq!(res_exp.hits.len(), 0);

    let res_as_of_ok = unwrap_recall_ok(
        recall(
            &truth,
            &idx,
            &RecallRequest {
                queries: vec!["chronos".into()],
                layer: RecallLayer::Refined,
                as_of: Some(3_600),
                ..RecallRequest::default()
            },
            9_000,
        )
        .unwrap(),
    );
    assert_eq!(res_as_of_ok.hits.len(), 1);

    for bad_as_of in [2_100_i64, 4_000_i64] {
        let r = unwrap_recall_ok(
            recall(
                &truth,
                &idx,
                &RecallRequest {
                    queries: vec!["chronos".into()],
                    layer: RecallLayer::Refined,
                    as_of: Some(bad_as_of),
                    ..RecallRequest::default()
                },
                9_000,
            )
            .unwrap(),
        );
        assert_eq!(r.hits.len(), 0, "expected empty for as_of={bad_as_of}");
    }

    let human_res = unwrap_recall_ok(
        recall(
            &truth,
            &idx,
            &RecallRequest {
                queries: vec!["chronos".into()],
                layer: RecallLayer::Refined,
                include_human_only_states: true,
                ..RecallRequest::default()
            },
            3_000,
        )
        .unwrap(),
    );
    let human_ids: BTreeSet<String> = human_res.hits.iter().map(hit_id).collect();
    assert!(human_ids.contains(&format!("m:{m_arch}")));
    assert!(human_ids.contains(&format!("m:{m_dism}")));
    assert!(human_ids.contains(&format!("m:{m_valid}")));
}

#[test]
fn m2b_search_trust_tier_ordering() {
    let mut truth = TruthStore::open_in_memory().unwrap();
    let pid = create_proj(&mut truth, "/repo/tier", 1_000);
    let sentence = "Remember always enforce quartzlock across builds.";
    let ev_text = format!("quartzlock\n\n{sentence}");

    let e_human = ingest_one(
        &mut truth,
        "/l/h",
        "sh",
        Some(&pid),
        "dk-h",
        &ev_text,
        AuthorKind::Human,
        Some(2_000),
        2_000,
    );
    let e_agent = ingest_one(
        &mut truth,
        "/l/a",
        "sa",
        Some(&pid),
        "dk-a",
        &ev_text,
        AuthorKind::Agent,
        Some(2_000),
        2_000,
    );

    let mut r_app = base_project_req(pid.as_str(), "quartzlock", sentence);
    r_app.native_session_id = Some("s-app".into());
    let (m_app, va, _) = unwrap_written(truth.remember(&r_app, 2_000).unwrap());
    approve_head(&mut truth, &m_app, &va, 2_001);

    let mut r_verb = base_project_req(pid.as_str(), "quartzlock", sentence);
    r_verb.native_session_id = Some("sh".into());
    r_verb.quote = Some(sentence.into());
    let (m_verb, _vv, _) = unwrap_written(truth.remember(&r_verb, 2_010).unwrap());
    assert_eq!(
        super::m2a_boundaries::drain_verify(&mut truth, 2_015).promoted,
        1
    );

    // Agent + allow_global_policy_override yields EffectiveBasis::PolicyOverride (0.85).
    let mut r_pol = base_project_req(pid.as_str(), "quartzlock", sentence);
    r_pol.scope = Scope::Global;
    r_pol.project_id = None;
    r_pol.origin_project_id = Some(pid.clone());
    r_pol.native_session_id = Some("s-pol".into());
    r_pol.allow_global_policy_override = true;
    r_pol.actor = WriteActor::Agent;
    let (m_pol, _, _) = unwrap_written(truth.remember(&r_pol, 2_020).unwrap());

    let mut r_prop = base_project_req(pid.as_str(), "quartzlock", sentence);
    r_prop.native_session_id = Some("s-prop".into());
    let (m_prop, _, _) = unwrap_written(truth.remember(&r_prop, 2_030).unwrap());

    let mut idx = IndexStore::open_in_memory(&truth.identity().unwrap()).unwrap();
    idx.catch_up(&truth).unwrap();

    let res = unwrap_recall_ok(
        recall(
            &truth,
            &idx,
            &RecallRequest {
                queries: vec!["quartzlock".into()],
                ..RecallRequest::default()
            },
            5_000,
        )
        .unwrap(),
    );
    let ordered: Vec<String> = res.hits.iter().map(hit_id).collect();
    assert_eq!(
        ordered,
        vec![
            format!("m:{m_app}"),
            format!("m:{m_verb}"),
            format!("m:{m_pol}"),
            format!("e:{e_human}"),
            format!("m:{m_prop}"),
            format!("e:{e_agent}"),
        ]
    );
    let tiers: Vec<RecallTrustTier> = res
        .hits
        .iter()
        .map(|h| match &h.item {
            RecallHitItem::Memory(m) => m.trust_tier,
            RecallHitItem::Event(e) => RecallTrustTier::for_event_author(e.author_kind),
        })
        .collect();
    assert_eq!(
        tiers,
        vec![
            RecallTrustTier::HumanApproved,
            RecallTrustTier::HumanVerbatim,
            RecallTrustTier::PolicyOverride,
            RecallTrustTier::HumanTranscript,
            RecallTrustTier::Proposed,
            RecallTrustTier::OtherTranscript,
        ]
    );
}

#[test]
#[allow(clippy::too_many_lines)]
fn b2_search_per_hit_coverage_threshold_pagination_and_all_below_none() {
    use siltbed_core::recall::MIN_HIT_COVERAGE;

    let mut truth = TruthStore::open_in_memory().unwrap();
    let pid = create_proj(&mut truth, "/repo/per-hit-threshold", 1_000);

    // Background docs keep IDF stable and non-degenerate.
    for i in 0..10 {
        ingest_one(
            &mut truth,
            &format!("/l/bg-{i}"),
            &format!("s-bg-{i}"),
            Some(&pid),
            &format!("dk-bg-{i}"),
            &format!("backgroundnoise filler{i}"),
            AuthorKind::Human,
            Some(1_500 + i),
            1_500 + i,
        );
    }

    // Document frequencies across the 15 docs are 3 ("zephyrok"), 2 ("cobaltok"), 2 ("amberok"),
    // and 3 ("quartok"), so coverages are 1.0 (`e_full`), 0.5 (`e_half`, `m_half`), and ~0.225
    // (`e_low_a`, `e_low_b`, both below `MIN_HIT_COVERAGE`).
    let e_full = ingest_one(
        &mut truth,
        "/l/full",
        "s-full",
        Some(&pid),
        "dk-full",
        "zephyrok cobaltok amberok quartok",
        AuthorKind::Human,
        Some(2_000),
        2_000,
    );
    let e_half = ingest_one(
        &mut truth,
        "/l/half",
        "s-half",
        Some(&pid),
        "dk-half",
        "zephyrok cobaltok",
        AuthorKind::Human,
        Some(2_100),
        2_100,
    );
    let mut mem_req = base_project_req(pid.as_str(), "amberok", "quartok");
    mem_req.native_session_id = Some("s-mem".into());
    let (m_half, vm, _) = unwrap_written(truth.remember(&mem_req, 2_200).unwrap());
    approve_head(&mut truth, &m_half, &vm, 2_201);

    let e_low_a = ingest_one(
        &mut truth,
        "/l/low-a",
        "s-low-a",
        Some(&pid),
        "dk-low-a",
        "zephyrok",
        AuthorKind::Human,
        Some(2_300),
        2_300,
    );
    let e_low_b = ingest_one(
        &mut truth,
        "/l/low-b",
        "s-low-b",
        Some(&pid),
        "dk-low-b",
        "quartok rescueonlyterm",
        AuthorKind::Human,
        Some(2_400),
        2_400,
    );

    let mut idx = IndexStore::open_in_memory(&truth.identity().unwrap()).unwrap();
    idx.catch_up(&truth).unwrap();

    let req = RecallRequest {
        queries: vec!["zephyrok cobaltok amberok quartok".into()],
        projects: RecallProjectFilter::Only(pid.clone()),
        limit: 20,
        ..RecallRequest::default()
    };
    let all_at_once = unwrap_recall_ok(recall(&truth, &idx, &req, 5_000).unwrap());
    assert_eq!(all_at_once.match_quality, Some(MatchQuality::Strong));
    assert!(all_at_once.next_cursor.is_none());

    let kept_ids: BTreeSet<String> = all_at_once.hits.iter().map(hit_id).collect();
    assert_eq!(
        kept_ids,
        BTreeSet::from([
            format!("e:{e_full}"),
            format!("e:{e_half}"),
            format!("m:{m_half}"),
        ])
    );
    assert!(!kept_ids.contains(&format!("e:{e_low_a}")));
    assert!(!kept_ids.contains(&format!("e:{e_low_b}")));
    assert!(
        all_at_once
            .hits
            .iter()
            .all(|h| h.coverage >= MIN_HIT_COVERAGE)
    );

    // Paginating with limit=1 must return the exact same ordered sequence of hits and scores.
    let mut paged = Vec::new();
    let mut cursor = None;
    loop {
        let page = unwrap_recall_ok(
            recall(
                &truth,
                &idx,
                &RecallRequest {
                    limit: 1,
                    cursor,
                    ..req.clone()
                },
                5_000,
            )
            .unwrap(),
        );
        assert_eq!(page.match_quality, Some(MatchQuality::Strong));
        paged.extend(page.hits);
        cursor = page.next_cursor;
        if cursor.is_none() {
            break;
        }
    }
    let sig = |hits: &[RecallHit]| -> Vec<(String, u64, u64)> {
        hits.iter()
            .map(|h| (hit_id(h), h.score.to_bits(), h.coverage.to_bits()))
            .collect()
    };
    assert_eq!(sig(&paged), sig(&all_at_once.hits));

    // A second query can rescue a hit whose coverage on the first query is below threshold.
    let multi = unwrap_recall_ok(
        recall(
            &truth,
            &idx,
            &RecallRequest {
                queries: vec![
                    "zephyrok cobaltok amberok quartok".into(),
                    "rescueonlyterm".into(),
                ],
                projects: RecallProjectFilter::Only(pid.clone()),
                ..RecallRequest::default()
            },
            5_000,
        )
        .unwrap(),
    );
    let multi_ids: BTreeSet<String> = multi.hits.iter().map(hit_id).collect();
    assert!(multi_ids.contains(&format!("e:{e_low_b}")));
    assert!(!multi_ids.contains(&format!("e:{e_low_a}")));

    // Nothing reaches `Weak` (0.3): empty even if some results pass the per-hit minimum. The best
    // coverage is ~0.13 for the first query and ~0.28 for the second.
    for query in [
        "zephyrok absentone absenttwo absentthree",
        "zephyrok backgroundnoise absentone",
    ] {
        let none = unwrap_recall_ok(
            recall(
                &truth,
                &idx,
                &RecallRequest {
                    queries: vec![query.into()],
                    projects: RecallProjectFilter::Only(pid.clone()),
                    ..RecallRequest::default()
                },
                5_000,
            )
            .unwrap(),
        );
        assert_eq!(none.match_quality, Some(MatchQuality::None));
        assert_eq!(none.hits, Vec::new());
        assert!(none.next_cursor.is_none());
    }
}

#[test]
fn b2_search_multi_query_uses_max_coverage_across_all_queries_when_capped() {
    let mut truth = TruthStore::open_in_memory().unwrap();
    let pid = create_proj(&mut truth, "/repo/multi-query-cap", 1_000);

    // 200 short events containing only `secondword` fill `FTS_MIN_RESULTS` for the second query
    // ahead of the much longer target event.
    let mut short_sess = make_session("s-short");
    short_sess.project_id = Some(pid.clone());
    let mut short_events = Vec::with_capacity(200);
    for i in 0..200_i64 {
        let mut ev = make_event(
            "claude_code",
            "s-short",
            &format!("dk-short-{i:03}"),
            i,
            "secondword",
        );
        ev.author_kind = AuthorKind::Human;
        ev.role = TranscriptRole::User;
        ev.occurred_at = Some(2_000 + i);
        short_events.push(ev);
    }
    assert!(matches!(
        truth
            .ingest_batch(
                &IngestBatch {
                    provider: "claude_code".into(),
                    locator: "/l/short-batch".into(),
                    expected_cursor: None,
                    next_cursor: make_cursor(10),
                    fingerprint: None,
                    parser_version: 1,
                    author_rule_version: 1,
                    file: None,
                    reread: false,
                    sessions: vec![short_sess],
                    events: short_events,
                    issues: Vec::new(),
                },
                2_500,
            )
            .unwrap(),
        IngestOutcome::Applied(_)
    ));

    // Long single-chunk event containing both `firstword` and `secondword`: enters candidates
    // only via the first query (coverage < 0.3), while its coverage on the second query is 1.0.
    let long_body = format!("firstword secondword {}", "longfillerword ".repeat(65));
    let e_target = ingest_one(
        &mut truth,
        "/l/target-long",
        "s-target",
        Some(&pid),
        "dk-target-long",
        &long_body,
        AuthorKind::Human,
        Some(1_900),
        2_600,
    );

    let mut idx = IndexStore::open_in_memory(&truth.identity().unwrap()).unwrap();
    idx.catch_up(&truth).unwrap();

    let req = RecallRequest {
        queries: vec![
            "firstword absentone absenttwo absentthree".into(),
            "secondword".into(),
        ],
        projects: RecallProjectFilter::Only(pid),
        limit: 50,
        ..RecallRequest::default()
    };

    let mut all_hits = Vec::new();
    let mut cursor = None;
    loop {
        let page = unwrap_recall_ok(
            recall(
                &truth,
                &idx,
                &RecallRequest {
                    cursor,
                    ..req.clone()
                },
                5_000,
            )
            .unwrap(),
        );
        all_hits.extend(page.hits);
        cursor = page.next_cursor;
        if cursor.is_none() {
            break;
        }
    }

    let target_key = format!("e:{e_target}");
    let target_hit = all_hits
        .iter()
        .find(|h| hit_id(h) == target_key)
        .expect("long target event must survive threshold via max coverage across all queries");
    assert!((target_hit.coverage - 1.0).abs() < 1e-12);
    // Score is still computed from the winning candidate query (the first query, coverage < 0.25).
    assert!(target_hit.score < 0.5);
}

#[test]
fn m2b_search_tie_breaker_orders_time_desc_then_id_asc() {
    let mut truth = TruthStore::open_in_memory().unwrap();
    let pid = create_proj(&mut truth, "/repo/tie", 1_000);
    let e_t1 = ingest_one(
        &mut truth,
        "/l/tb1",
        "stb1",
        Some(&pid),
        "dk-tb-b",
        "tiebreakunique",
        AuthorKind::Human,
        Some(4_000),
        4_000,
    );
    let e_t2 = ingest_one(
        &mut truth,
        "/l/tb2",
        "stb2",
        Some(&pid),
        "dk-tb-a",
        "tiebreakunique",
        AuthorKind::Human,
        Some(4_000),
        4_000,
    );
    let e_t3 = ingest_one(
        &mut truth,
        "/l/tb3",
        "stb3",
        Some(&pid),
        "dk-tb-c",
        "tiebreakunique",
        AuthorKind::Human,
        Some(4_500),
        4_500,
    );
    let mut idx = IndexStore::open_in_memory(&truth.identity().unwrap()).unwrap();
    idx.catch_up(&truth).unwrap();
    let tb_res = unwrap_recall_ok(
        recall(
            &truth,
            &idx,
            &RecallRequest {
                queries: vec!["tiebreakunique".into()],
                ..RecallRequest::default()
            },
            5_000,
        )
        .unwrap(),
    );
    let mut same_time = [e_t1, e_t2];
    same_time.sort();
    let tb_ids: Vec<String> = tb_res.hits.iter().map(hit_id).collect();
    assert_eq!(
        tb_ids,
        vec![
            format!("e:{e_t3}"),
            format!("e:{}", same_time[0]),
            format!("e:{}", same_time[1]),
        ]
    );
}

#[test]
fn m2b_search_head_and_effective_merge_picks_higher_scoring_version() {
    let mut truth = TruthStore::open_in_memory().unwrap();
    let pid = create_proj(&mut truth, "/repo/merge", 1_000);

    let (m_merge, vm1, _) = unwrap_written(
        truth
            .remember(
                &base_project_req(pid.as_str(), "mergetoken alpha", "mergetoken alpha details"),
                3_000,
            )
            .unwrap(),
    );
    approve_head(&mut truth, &m_merge, &vm1, 3_010);
    let mut upd = base_project_req(
        pid.as_str(),
        "mergetoken beta gamma delta",
        "mergetoken beta gamma delta details",
    );
    upd.memory_id = Some(m_merge.clone());
    upd.expected_version = Some(vm1.clone());
    let (_, vm2, _) = unwrap_written(truth.remember(&upd, 3_020).unwrap());

    let mut idx = IndexStore::open_in_memory(&truth.identity().unwrap()).unwrap();
    idx.catch_up(&truth).unwrap();

    // Querying "mergetoken": equal coverage -> effective (human_approved 1.0) beats proposed (0.7).
    let r1 = unwrap_recall_ok(
        recall(
            &truth,
            &idx,
            &RecallRequest {
                queries: vec!["mergetoken".into()],
                layer: RecallLayer::Refined,
                ..RecallRequest::default()
            },
            5_000,
        )
        .unwrap(),
    );
    assert_eq!(r1.hits.len(), 1);
    match &r1.hits[0].item {
        RecallHitItem::Memory(mh) => {
            assert_eq!(mh.memory_id, m_merge);
            assert_eq!(mh.version_id, vm1);
            assert_eq!(mh.trust_tier, RecallTrustTier::HumanApproved);
        }
        RecallHitItem::Event(_) => panic!("expected memory hit"),
    }

    // Querying "mergetoken beta gamma delta": head has full coverage -> proposed head wins!
    let r2 = unwrap_recall_ok(
        recall(
            &truth,
            &idx,
            &RecallRequest {
                queries: vec!["mergetoken beta gamma delta".into()],
                layer: RecallLayer::Refined,
                ..RecallRequest::default()
            },
            5_000,
        )
        .unwrap(),
    );
    assert_eq!(r2.hits.len(), 1);
    match &r2.hits[0].item {
        RecallHitItem::Memory(mh) => {
            assert_eq!(mh.memory_id, m_merge);
            assert_eq!(mh.version_id, vm2);
            assert_eq!(mh.trust_tier, RecallTrustTier::Proposed);
        }
        RecallHitItem::Event(_) => panic!("expected memory hit"),
    }
}

fn seed_match_quality_fixture(truth: &mut TruthStore, pid: &ProjectId) -> String {
    let long_prefix = "背景内容填充 ".repeat(80);
    let long_body = format!("{long_prefix}qalpha qbeta qgamma qdelta 结尾填充");
    let _ = ingest_one(
        truth,
        "/l/q1",
        "sq1",
        Some(pid),
        "dk-q1",
        &long_body,
        AuthorKind::Human,
        Some(2_000),
        2_000,
    );
    let _ = ingest_one(
        truth,
        "/l/q2",
        "sq2",
        Some(pid),
        "dk-q2",
        "qeps qzeta",
        AuthorKind::Human,
        Some(2_100),
        2_100,
    );
    let _ = ingest_one(
        truth,
        "/l/q3",
        "sq3",
        Some(pid),
        "dk-q3",
        "qeta qtheta",
        AuthorKind::Human,
        Some(2_200),
        2_200,
    );
    let _ = ingest_one(
        truth,
        "/l/q4",
        "sq4",
        Some(pid),
        "dk-q4",
        "qiota qkappa",
        AuthorKind::Human,
        Some(2_300),
        2_300,
    );
    long_body
}

#[test]
fn m2b_search_match_quality_three_bands_snippets_and_queryless_enum() {
    let mut truth = TruthStore::open_in_memory().unwrap();
    let pid = create_proj(&mut truth, "/repo/qual", 1_000);
    let long_body = seed_match_quality_fixture(&mut truth, &pid);

    let mut idx = IndexStore::open_in_memory(&truth.identity().unwrap()).unwrap();
    idx.catch_up(&truth).unwrap();

    // Strong (>= 0.6): 4/4 = 1.0
    let strong = unwrap_recall_ok(
        recall(
            &truth,
            &idx,
            &RecallRequest {
                queries: vec!["qalpha qbeta qgamma qdelta".into()],
                ..RecallRequest::default()
            },
            5_000,
        )
        .unwrap(),
    );
    assert_eq!(strong.match_quality, Some(MatchQuality::Strong));
    match &strong.hits[0].item {
        RecallHitItem::Event(ev) => {
            assert!(ev.snippet.text.chars().count() <= MAX_SNIPPET_CHARS);
            assert!(ev.snippet.text.contains("qalpha"));
            assert_eq!(
                slice_by_char_span(
                    &long_body,
                    QuotedSpan::new(ev.snippet.char_start, ev.snippet.char_end)
                ),
                Some(ev.snippet.text.as_str())
            );
        }
        RecallHitItem::Memory(_) => panic!("expected event hit"),
    }

    // Weak (0.3 <= cov < 0.6): qalpha + qbeta (in q1) + qeps + qeta (in q2/q3, all df=1) -> max cov = 2/4 = 0.50
    let weak = unwrap_recall_ok(
        recall(
            &truth,
            &idx,
            &RecallRequest {
                queries: vec!["qalpha qbeta qeps qeta".into()],
                ..RecallRequest::default()
            },
            5_000,
        )
        .unwrap(),
    );
    assert_eq!(weak.match_quality, Some(MatchQuality::Weak));
    assert_ne!(weak.hits.len(), 0);

    // None (< 0.3): qalpha (in q1) + qeps (in q2) + qeta (in q3) + qiota (in q4) -> max cov = 1/4 = 0.25 -> empty!
    let none = unwrap_recall_ok(
        recall(
            &truth,
            &idx,
            &RecallRequest {
                queries: vec!["qalpha qeps qeta qiota".into()],
                ..RecallRequest::default()
            },
            5_000,
        )
        .unwrap(),
    );
    assert_eq!(none.match_quality, Some(MatchQuality::None));
    assert_eq!(none.hits.len(), 0);
    assert_eq!(none.next_cursor, None);

    // Queryless enumeration: reverse chronological, match_quality is None.
    let enum_res =
        unwrap_recall_ok(recall(&truth, &idx, &RecallRequest::default(), 5_000).unwrap());
    assert_eq!(enum_res.match_quality, None);
    assert_eq!(enum_res.hits.len(), 4);
    let times: Vec<i64> = enum_res
        .hits
        .iter()
        .map(|h| match &h.item {
            RecallHitItem::Event(e) => e.occurred_at.unwrap(),
            RecallHitItem::Memory(m) => m.recorded_at,
        })
        .collect();
    assert_eq!(times, vec![2_300, 2_200, 2_100, 2_000]);
}

fn seed_pagination_fixture(truth: &mut TruthStore) -> ProjectId {
    let p_keep = create_proj(truth, "/repo/keep", 1_000);
    let p_drop = create_proj(truth, "/repo/drop", 1_001);

    let mut s_keep = make_session("s-keep");
    s_keep.project_id = Some(p_keep.clone());
    let evs: Vec<_> = (0..35usize)
        .map(|i| {
            let mut ev = make_event(
                "claude_code",
                "s-keep",
                &format!("dk-k-{i:03}"),
                i64::try_from(i).unwrap(),
                &format!("pagetoken kept event #{i}"),
            );
            ev.occurred_at = Some(10_000 + i64::try_from(i).unwrap());
            ev
        })
        .collect();
    assert!(matches!(
        truth
            .ingest_batch(
                &IngestBatch {
                    provider: "claude_code".into(),
                    locator: "/l/keep".into(),
                    expected_cursor: None,
                    next_cursor: make_cursor(10),
                    fingerprint: None,
                    parser_version: 1,
                    author_rule_version: 1,
                    file: None,
                    reread: false,
                    sessions: vec![s_keep],
                    events: evs,
                    issues: Vec::new(),
                },
                11_000,
            )
            .unwrap(),
        IngestOutcome::Applied(_)
    ));

    for chunk_idx in 0..2usize {
        let mut s_ex = make_session("s-excluded");
        s_ex.project_id = Some(p_keep.clone());
        let ex_evs: Vec<_> = (0..115usize)
            .map(|j| {
                let n = chunk_idx * 115 + j;
                let mut ev = make_event(
                    "claude_code",
                    "s-excluded",
                    &format!("dk-ex-{n:03}"),
                    i64::try_from(n).unwrap(),
                    "pagetoken pagetoken pagetoken excluded high bm25 event",
                );
                ev.occurred_at = Some(20_000 + i64::try_from(n).unwrap());
                ev
            })
            .collect();
        assert!(matches!(
            truth
                .ingest_batch(
                    &IngestBatch {
                        provider: "claude_code".into(),
                        locator: format!("/l/ex-{chunk_idx}"),
                        expected_cursor: None,
                        next_cursor: make_cursor(10),
                        fingerprint: None,
                        parser_version: 1,
                        author_rule_version: 1,
                        file: None,
                        reread: false,
                        sessions: vec![s_ex],
                        events: ex_evs,
                        issues: Vec::new(),
                    },
                    21_000 + i64::try_from(chunk_idx).unwrap(),
                )
                .unwrap(),
            IngestOutcome::Applied(_)
        ));
    }
    let _ = ingest_one(
        truth,
        "/l/dr",
        "s-dr",
        Some(&p_drop),
        "dk-dr",
        "pagetoken other proj",
        AuthorKind::Human,
        Some(30_000),
        30_000,
    );
    p_keep
}

fn collect_all_pages(
    truth: &TruthStore,
    idx: &IndexStore,
    base_req: &RecallRequest,
    page_limit: usize,
) -> (Vec<String>, Option<String>) {
    let mut paged_ids = Vec::new();
    let mut cur: Option<String> = None;
    let mut first_cursor: Option<String> = None;
    loop {
        let mut req = base_req.clone();
        req.limit = page_limit;
        req.cursor = cur;
        let page = unwrap_recall_ok(recall(truth, idx, &req, 50_000).unwrap());
        if first_cursor.is_none() {
            first_cursor.clone_from(&page.next_cursor);
        }
        paged_ids.extend(page.hits.iter().map(hit_id));
        match page.next_cursor {
            Some(next) => cur = Some(next),
            None => break,
        }
    }
    (paged_ids, first_cursor)
}

#[test]
fn m2b_search_pagination_refill_no_dups_and_cursor_rejection() {
    let mut truth = TruthStore::open_in_memory().unwrap();
    let p_keep = seed_pagination_fixture(&mut truth);
    let mut idx = IndexStore::open_in_memory(&truth.identity().unwrap()).unwrap();
    idx.catch_up(&truth).unwrap();

    let base_req = RecallRequest {
        queries: vec!["pagetoken".into()],
        projects: RecallProjectFilter::Only(p_keep.clone()),
        exclude_session: Some(ExcludeSession {
            provider: "claude_code".into(),
            native_session_id: "s-excluded".into(),
        }),
        limit: 50,
        ..RecallRequest::default()
    };
    let full = unwrap_recall_ok(recall(&truth, &idx, &base_req, 50_000).unwrap());
    assert_eq!(
        full.hits.len(),
        35,
        "refill past 200 must recover all 35 kept hits"
    );
    let full_ids: Vec<String> = full.hits.iter().map(hit_id).collect();

    let (paged_ids, first_cursor) = collect_all_pages(&truth, &idx, &base_req, 7);
    assert_eq!(paged_ids, full_ids);

    let saved_cursor = first_cursor.expect("expected next_cursor on first page");
    let mut changed_q = base_req.clone();
    changed_q.queries = vec!["pagetoken other".into()];
    changed_q.cursor = Some(saved_cursor.clone());
    assert_eq!(
        recall(&truth, &idx, &changed_q, 50_000).unwrap(),
        RecallOutcome::InvalidRequest(RecallInvalidReason::CursorQueryMismatch)
    );

    let mut changed_layer = base_req.clone();
    changed_layer.layer = RecallLayer::Refined;
    changed_layer.cursor = Some(saved_cursor.clone());
    assert_eq!(
        recall(&truth, &idx, &changed_layer, 50_000).unwrap(),
        RecallOutcome::InvalidRequest(RecallInvalidReason::CursorQueryMismatch)
    );

    let mut changed_time = base_req;
    changed_time.after = Some(1);
    changed_time.cursor = Some(saved_cursor);
    assert_eq!(
        recall(&truth, &idx, &changed_time, 50_000).unwrap(),
        RecallOutcome::InvalidRequest(RecallInvalidReason::CursorQueryMismatch)
    );

    let bad_cur = RecallRequest {
        queries: vec!["pagetoken".into()],
        cursor: Some("rc1.corrupted_payload".into()),
        ..RecallRequest::default()
    };
    assert_eq!(
        recall(&truth, &idx, &bad_cur, 50_000).unwrap(),
        RecallOutcome::InvalidRequest(RecallInvalidReason::InvalidCursor)
    );

    let enum_base = RecallRequest {
        projects: RecallProjectFilter::Only(p_keep),
        exclude_session: Some(ExcludeSession {
            provider: "claude_code".into(),
            native_session_id: "s-excluded".into(),
        }),
        limit: 50,
        ..RecallRequest::default()
    };
    let enum_full: Vec<String> =
        unwrap_recall_ok(recall(&truth, &idx, &enum_base, 50_000).unwrap())
            .hits
            .iter()
            .map(hit_id)
            .collect();
    let (enum_paged, _) = collect_all_pages(&truth, &idx, &enum_base, 8);
    assert_eq!(enum_paged, enum_full);
}

fn inject_phantom_ahead_rows(idx: &IndexStore, ahead_seq: i64) {
    idx.connection()
        .execute(
            "INSERT INTO docs (docid, entity, entity_id, version_id, chunk_no, char_start, char_end,
                               occurred_at)
             VALUES (999999, 'event', 'phantom-e', '', 0, 0, 20, 2500),
                    (-999999, 'memory', 'phantom-m', 'phantom-v', 0, 0, 20, 2500)",
            [],
        )
        .unwrap();
    for docid in [999_999_i64, -999_999_i64] {
        idx.connection()
            .execute(
                "INSERT INTO docs_fts (rowid, bi, uni, ident) VALUES (?1, '', '', 'phantom_ahead_token')",
                params![docid],
            )
            .unwrap();
    }
    idx.connection()
        .execute(
            "UPDATE index_meta SET value = ?1 WHERE key IN ('applied_seq', 'seen_seq')",
            params![ahead_seq],
        )
        .unwrap();

    // Only the truth store may turn them down, so the index has to offer them.
    for sql in [MEMORIES_BY_WORD_SQL, EVENTS_BY_WORD_SQL] {
        let mut offered = idx.connection().prepare(sql).unwrap();
        let everything = named_params! {
            ":expression": "phantom_ahead_token",
            ":projects": None::<String>,
            ":from": i64::MIN,
            ":to": i64::MAX,
            ":limit": 10,
        };
        assert!(offered.exists(everything).unwrap());
    }
}

fn mutate_truth_without_index_catchup(
    truth: &mut TruthStore,
    pid: &ProjectId,
    e_del: EventId,
    m_arch: MemoryId,
) {
    assert!(matches!(
        truth.purge(&PurgeTarget::Event(e_del), 3_000).unwrap(),
        PurgeOutcome::Purged(_)
    ));
    let _ = truth
        .archive(
            &ArchiveRequest {
                memory_id: m_arch,
                actor: WriteActor::Human,
                expected_version: None,
                reason: "arch".into(),
            },
            3_100,
        )
        .unwrap();
    let mut s2 = make_session("s2");
    s2.project_id = Some(pid.clone());
    let mut ev_upgraded = make_event(
        "claude_code",
        "s2",
        "dk-rew",
        0,
        "completely_new_replacement_text",
    );
    ev_upgraded.parser_version = 2;
    ev_upgraded.occurred_at = Some(2_100);
    assert!(matches!(
        truth
            .ingest_batch(
                &IngestBatch {
                    provider: "claude_code".into(),
                    locator: "/l/s2".into(),
                    expected_cursor: Some(make_cursor(10)),
                    next_cursor: make_cursor(20),
                    fingerprint: None,
                    parser_version: 2,
                    author_rule_version: 1,
                    file: None,
                    reread: false,
                    sessions: vec![s2],
                    events: vec![ev_upgraded],
                    issues: Vec::new(),
                },
                3_200,
            )
            .unwrap(),
        IngestOutcome::Applied(_)
    ));
}

fn assert_stale_and_rewritten_never_leak(
    truth: &TruthStore,
    idx: &IndexStore,
    e_rew: &EventId,
    e_rew_keeper: &EventId,
) {
    for stale_term in ["ghost_deleted_token", "ghost_archived_delta"] {
        let res = unwrap_recall_ok(
            recall(
                truth,
                idx,
                &RecallRequest {
                    queries: vec![stale_term.into()],
                    ..RecallRequest::default()
                },
                5_000,
            )
            .unwrap(),
        );
        assert!(res.index_lag > 0);
        assert_eq!(res.hits.len(), 0, "stale index leaked {stale_term}");
        assert_eq!(res.match_quality, Some(MatchQuality::None));
    }

    // Even when another live event yields match_quality == Strong, the rewritten event whose
    // live truth text no longer contains the term MUST NOT leak via stale BM25.
    let rew_res = unwrap_recall_ok(
        recall(
            truth,
            idx,
            &RecallRequest {
                queries: vec!["ghost_rewritten_alpha".into()],
                ..RecallRequest::default()
            },
            5_000,
        )
        .unwrap(),
    );
    assert_eq!(rew_res.match_quality, Some(MatchQuality::Strong));
    let rew_ids: Vec<String> = rew_res.hits.iter().map(hit_id).collect();
    assert_eq!(rew_ids, vec![format!("e:{e_rew_keeper}")]);
    assert!(!rew_ids.contains(&format!("e:{e_rew}")));
}

#[test]
fn m2b_search_stale_ahead_and_deleted_index_never_leaks_and_supports_read_only() {
    let tmp = tempfile::tempdir().unwrap();
    let paths = SiltbedPaths::from_root(tmp.path());
    let store_path = paths.store_db();

    let mut truth = TruthStore::open(&store_path).unwrap();
    let pid = create_proj(&mut truth, "/repo/safe", 1_000);

    let e_del = ingest_one(
        &mut truth,
        "/l/s1",
        "s1",
        Some(&pid),
        "dk-del",
        "ghost_deleted_token alpha",
        AuthorKind::Human,
        Some(2_000),
        2_000,
    );
    let e_rew = ingest_one(
        &mut truth,
        "/l/s2",
        "s2",
        Some(&pid),
        "dk-rew",
        "ghost_rewritten_alpha beta",
        AuthorKind::Human,
        Some(2_100),
        2_100,
    );
    let e_rew_keeper = ingest_one(
        &mut truth,
        "/l/s2k",
        "s2k",
        Some(&pid),
        "dk-rew-keep",
        "ghost_rewritten_alpha keeper copy",
        AuthorKind::Human,
        Some(2_150),
        2_150,
    );
    let (m_arch, _, _) = unwrap_written(
        truth
            .remember(
                &base_project_req(pid.as_str(), "Ghost Arch", "ghost_archived_delta"),
                2_200,
            )
            .unwrap(),
    );
    let _ = ingest_one(
        &mut truth,
        "/l/s3",
        "s3",
        Some(&pid),
        "dk-live",
        "live_surviving_omega gamma",
        AuthorKind::Human,
        Some(2_300),
        2_300,
    );

    let (mut idx, _) = IndexStore::open(&paths, &truth.identity().unwrap()).unwrap();
    idx.catch_up(&truth).unwrap();

    mutate_truth_without_index_catchup(&mut truth, &pid, e_del, m_arch);
    assert_stale_and_rewritten_never_leak(&truth, &idx, &e_rew, &e_rew_keeper);

    let ahead_seq = idx.applied_seq().unwrap() + 100;
    inject_phantom_ahead_rows(&idx, ahead_seq);
    let ahead_res = unwrap_recall_ok(
        recall(
            &truth,
            &idx,
            &RecallRequest {
                queries: vec!["phantom_ahead_token".into()],
                ..RecallRequest::default()
            },
            5_000,
        )
        .unwrap(),
    );
    assert!(ahead_res.index_lag < 0);
    assert_eq!(ahead_res.hits.len(), 0);

    idx.catch_up(&truth).unwrap();
    assert!(idx.checkpoint_truncate().unwrap());
    drop(idx);
    drop(truth);

    let ro_truth = TruthStore::open_read_only(&store_path).unwrap();
    let ro_idx = IndexStore::open_read_only(&paths, &ro_truth.identity().unwrap()).unwrap();
    let ro_res = unwrap_recall_ok(
        recall(
            &ro_truth,
            &ro_idx,
            &RecallRequest {
                queries: vec!["live_surviving_omega".into()],
                ..RecallRequest::default()
            },
            5_000,
        )
        .unwrap(),
    );
    assert_eq!(ro_res.index_lag, 0);
    assert_eq!(ro_res.match_quality, Some(MatchQuality::Strong));
    assert_eq!(ro_res.hits.len(), 1);
}

#[allow(clippy::too_many_lines)]
fn seed_sharing_fixture(
    truth: &mut TruthStore,
    pid: &ProjectId,
) -> (EventId, EventId, EventId, EventId) {
    let e_short = ingest_one(
        truth,
        "/l/sh0",
        "s0",
        Some(pid),
        "dk-short",
        "1234567",
        AuthorKind::Human,
        Some(2_000),
        2_000,
    );
    let _ = ingest_one(
        truth,
        "/l/sh0b",
        "s0b",
        Some(pid),
        "dk-short-b",
        "1234567",
        AuthorKind::Human,
        Some(2_001),
        2_001,
    );

    let e_word = ingest_one(
        truth,
        "/l/sh1",
        "s1",
        Some(pid),
        "dk-word",
        "continue",
        AuthorKind::Human,
        Some(2_010),
        2_010,
    );
    let _ = ingest_one(
        truth,
        "/l/sh1b",
        "s1b",
        Some(pid),
        "dk-word-exact",
        "\"continue!\"",
        AuthorKind::Human,
        Some(2_011),
        2_011,
    );
    let _ = ingest_one(
        truth,
        "/l/sh1c",
        "s1c",
        Some(pid),
        "dk-word-sub",
        "please continue working now",
        AuthorKind::Human,
        Some(2_012),
        2_012,
    );

    let e_zh = ingest_one(
        truth,
        "/l/sh2",
        "s2",
        Some(pid),
        "dk-zh",
        "八个中文字符恰好",
        AuthorKind::Human,
        Some(2_020),
        2_020,
    );
    let _ = ingest_one(
        truth,
        "/l/sh2b",
        "s2b",
        Some(pid),
        "dk-zh-wrap",
        "复述：八个中文字符恰好，记录一下。",
        AuthorKind::Agent,
        Some(2_021),
        2_021,
    );

    // Long multi-chunk event (> 2500 chars) with rare unique anchors at BOTH start (chunk 0)
    // and end (chunk 2) so any AND query spanning across chunks would miss containment.
    let long_deleted = format!(
        "head_anchor_aaa head_anchor_bbb head_anchor_ccc {} tail_anchor_xxx tail_anchor_yyy tail_anchor_zzz",
        "common_filler_word ".repeat(140)
    );
    let long_wrapper = format!("prefix wrapper {long_deleted} suffix wrapper");
    let e_long = ingest_one(
        truth,
        "/l/sh3",
        "s3",
        Some(pid),
        "dk-long",
        &long_deleted,
        AuthorKind::Human,
        Some(2_030),
        2_030,
    );
    let _ = ingest_one(
        truth,
        "/l/sh3b",
        "s3b",
        Some(pid),
        "dk-long-wrap",
        &long_wrapper,
        AuthorKind::Agent,
        Some(2_031),
        2_031,
    );

    (e_short, e_word, e_zh, e_long)
}

#[test]
fn m2b_search_count_events_sharing_text_boundaries() {
    let mut truth = TruthStore::open_in_memory().unwrap();
    let pid = create_proj(&mut truth, "/repo/share", 1_000);
    let (e_short, e_word, e_zh, e_long) = seed_sharing_fixture(&mut truth, &pid);

    assert_eq!(
        count_events_sharing_text(&truth, &PurgeTarget::Event(e_short)).unwrap(),
        Some(0)
    );
    assert_eq!(
        count_events_sharing_text(&truth, &PurgeTarget::Event(e_word)).unwrap(),
        Some(1) // exact normalized match only, not "please continue working now"
    );
    assert_eq!(
        count_events_sharing_text(&truth, &PurgeTarget::Event(e_zh)).unwrap(),
        Some(1)
    );
    assert_eq!(
        count_events_sharing_text(&truth, &PurgeTarget::Event(e_long)).unwrap(),
        Some(1) // contained in an event of several chunks
    );
    assert_eq!(
        count_events_sharing_text(&truth, &PurgeTarget::Memory(MemoryId::from_raw("m-none")))
            .unwrap(),
        Some(0)
    );

    // A session with 200 events is counted; one more, and it MUST return None (not Some(0)).
    let big_sid = siltbed_core::ingest::derive_session_id("claude_code", "s-big-201");
    let mut big_sess = make_session("s-big-201");
    big_sess.project_id = Some(pid);
    for (chunk, count, expected) in [(0usize, 100usize, Some(0)), (1, 100, Some(0)), (2, 1, None)] {
        let mut evs = Vec::with_capacity(count);
        for j in 0..count {
            let n = chunk * 100 + j;
            evs.push(make_event(
                "claude_code",
                "s-big-201",
                &format!("dk-big-{n:03}"),
                i64::try_from(n).unwrap(),
                &format!("big session event number {n} with enough length"),
            ));
        }
        assert!(matches!(
            truth
                .ingest_batch(
                    &IngestBatch {
                        provider: "claude_code".into(),
                        locator: format!("/l/big-{chunk}"),
                        expected_cursor: None,
                        next_cursor: make_cursor(10),
                        fingerprint: None,
                        parser_version: 1,
                        author_rule_version: 1,
                        file: None,
                        reread: false,
                        sessions: vec![big_sess.clone()],
                        events: evs,
                        issues: Vec::new(),
                    },
                    3_000 + i64::try_from(chunk).unwrap(),
                )
                .unwrap(),
            IngestOutcome::Applied(_)
        ));
        let session = PurgeTarget::Session(big_sid.clone());
        assert_eq!(
            count_events_sharing_text(&truth, &session).unwrap(),
            expected
        );
    }
}

fn seed_100k_recall_bench_events(truth: &TruthStore, p1: &ProjectId, p2: &ProjectId) {
    let conn = truth.connection();
    conn.execute_batch("BEGIN IMMEDIATE").unwrap();
    conn.execute(
        "INSERT INTO sessions(id, provider, native_session_id, project_id, started_at, last_event_at)
         VALUES ('sb1', 'claude_code', 'nb1', ?1, 1000, 1000),
                ('sb2', 'claude_code', 'nb2', ?2, 1000, 1000)",
        params![p1.as_str(), p2.as_str()],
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
        let sid = if (i / 500) % 2 == 0 { "sb1" } else { "sb2" };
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

/// Performance benchmark per §3.7:
/// 100k events (~500 chars each), single `recall` P95 <= 100ms (release).
#[test]
#[ignore = "release performance benchmark: run with `cargo test --release -p siltbed-store m2b_bench_recall -- --ignored --nocapture`"]
fn m2b_bench_recall_100k_p95() {
    let tmp = tempfile::tempdir().unwrap();
    let paths = SiltbedPaths::from_root(tmp.path());
    let mut truth = TruthStore::open(&paths.store_db()).unwrap();
    let p1 = create_proj(&mut truth, "/repo/bench-p1", 1_000);
    let p2 = create_proj(&mut truth, "/repo/bench-p2", 1_001);
    seed_100k_recall_bench_events(&truth, &p1, &p2);

    let (mut idx, _) = IndexStore::open(&paths, &truth.identity().unwrap()).unwrap();
    idx.rebuild(&truth).unwrap();

    // Warm up temp fts5vocab once, then measure 100 diverse recall calls.
    let warmup = RecallRequest {
        queries: vec!["mod_001".into()],
        projects: RecallProjectFilter::Only(p1.clone()),
        ..RecallRequest::default()
    };
    let _ = recall(&truth, &idx, &warmup, 1_800_000_000_000).unwrap();

    let mut samples_ms: Vec<f64> = Vec::with_capacity(100);
    for i in 0..100usize {
        let query = match i % 4 {
            0 => format!("mod_{:03} tag_{:03}", i * 3 % 500, i * 3 % 500),
            1 => format!("死锁检测 mod_{:03}", i * 5 % 500),
            2 => format!("3.51.3 mod_{:03}", i * 7 % 500),
            _ => format!(
                "/crates/siltbed-store/src/search.rs tag_{:03}",
                i * 11 % 500
            ),
        };
        let req = RecallRequest {
            queries: vec![query],
            projects: if i % 3 == 0 {
                RecallProjectFilter::All
            } else {
                RecallProjectFilter::Only(p1.clone())
            },
            limit: 20,
            ..RecallRequest::default()
        };
        let t0 = Instant::now();
        let res = unwrap_recall_ok(recall(&truth, &idx, &req, 1_800_000_000_000).unwrap());
        let elapsed_ms = t0.elapsed().as_secs_f64() * 1_000.0;
        assert_ne!(res.hits.len(), 0);
        samples_ms.push(elapsed_ms);
    }

    samples_ms.sort_by(f64::total_cmp);
    let p50 = samples_ms[50];
    let p95 = samples_ms[94];
    let p99 = samples_ms[98];
    let max_ms = samples_ms[99];
    eprintln!(
        "100k recall latency (100 runs): p50={p50:.2}ms, p95={p95:.2}ms, p99={p99:.2}ms, max={max_ms:.2}ms"
    );
    assert!(
        p95 <= 100.0,
        "100k recall P95 exceeded 100ms budget: {p95:.2}ms"
    );
}
