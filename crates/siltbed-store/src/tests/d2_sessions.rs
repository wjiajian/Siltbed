//! Store-level acceptance, `EXPLAIN QUERY PLAN`, and performance tests for Phase 3 D2 (§13.5):
//! - `list_sessions`: full pagination (equal timestamps, NULL timestamps), mid-pagination
//!   insert/delete/update, parent/child hierarchy (purged parent, cross-project/time/provider
//!   parent, 3-level nesting, `child_count` == `children_of`), `session_ids` batch lookup,
//!   title fallback (`native` / `first_human` / `none`), `> 1 MiB` page splitting.
//! - `pending_count` parity with `session_memories` + the exact 甲/乙/丙 three-session lifecycle.
//! - `session_events`: start->end, end->start, around->both-sides stitching, duplicate ordinals,
//!   `only_human` (including `around` non-human), 110k-char full read with `open`, `> 1 MiB`
//!   trim directions (`start`/`after`/`end`/`before`/`around`).
//! - `session_memories`: all evidence states (`matched` in/out of session, `stale`, `ambiguous`,
//!   `unmatched`, `pending`, `purged`, none) with exact `in_session`, `ordinal`, and `placement`.
//! - `EXPLAIN QUERY PLAN`: zero full-table scan of `events` across every D2 SQL query.
//! - Release-mode benchmark (`#[ignore]`): 2,000 sessions, 50,000 events, 500 memories, each
//!   operation `< 100 ms`.

#![allow(clippy::too_many_lines)]

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::time::Instant;

use rusqlite::params;
use siltbed_core::api::human::{
    HumanSessionEventsRequest, HumanSessionMemoriesRequest, HumanSessionsRequest,
    MemoryProjectFilter, SessionEventCursor, SessionEventsOutcome, SessionEventsPosition,
    SessionListItem, SessionMemoriesOutcome, SessionParentFilter, SessionTitleSource,
};
use siltbed_core::api::limits::{
    MAX_OPEN_EVENT_CHARS, MAX_SESSION_EVENT_CHARS, MAX_SESSION_TITLE_FALLBACK_CHARS,
    SESSION_EVENTS_PAGE_BYTES,
};
use siltbed_core::api::read::{OpenEventsOutcome, OpenEventsRequest};
use siltbed_core::ids::{EventId, ProjectId, SessionId};
use siltbed_core::model::{AuthorKind, HeadState, SourceState, TranscriptRole};
use siltbed_core::trust::WriteActor;

use super::{approve_head, base_project_req, insert_project, sha256_bytes, unwrap_written};
use crate::sessions::{
    SESSION_BELONGING_VERSIONS_EVIDENCE_SQL, SESSION_BELONGING_VERSIONS_SUBMITTED_SQL,
    SESSION_BY_ID_SQL, SESSION_DIRECT_CHILD_COUNT_SQL, SESSION_EVENT_COUNTS_SQL,
    SESSION_EVENT_ORDINAL_SQL, SESSION_EVENT_SINGLE_SQL, SESSION_EVENTS_AFTER_ALL_SQL,
    SESSION_EVENTS_AFTER_HUMAN_SQL, SESSION_EVENTS_BEFORE_ALL_SQL, SESSION_EVENTS_BEFORE_HUMAN_SQL,
    SESSION_EVENTS_END_ALL_SQL, SESSION_EVENTS_END_HUMAN_SQL, SESSION_EVENTS_EXISTS_AFTER_ALL_SQL,
    SESSION_EVENTS_EXISTS_AFTER_HUMAN_SQL, SESSION_EVENTS_EXISTS_BEFORE_ALL_SQL,
    SESSION_EVENTS_EXISTS_BEFORE_HUMAN_SQL, SESSION_EVENTS_START_ALL_SQL,
    SESSION_EVENTS_START_HUMAN_SQL, SESSION_FIRST_HUMAN_TEXT_SQL, SESSION_MEMORY_HEADER_SQL,
    SESSION_MEMORY_PLACEMENT_SQL, SESSION_MEMORY_ROW_SQL, SESSIONS_BY_PROJECT_SQL,
    SESSIONS_GLOBAL_SQL, VERSION_BODY_SQL,
};
use crate::types::{ApplyEvidenceVerificationRequest, EvidenceMatchInput};
use crate::{
    ArchiveOutcome, ArchiveRequest, DismissOutcome, PendingReviewFilter, PurgeOutcome,
    PurgePlanOutcome, PurgeTarget, TruthStore,
};

#[allow(clippy::too_many_arguments)]
fn seed_session(
    store: &TruthStore,
    id: &str,
    provider: &str,
    native_id: &str,
    project_id: Option<&str>,
    parent_session_id: Option<&str>,
    title: Option<&str>,
    started_at: Option<i64>,
    last_event_at: Option<i64>,
) {
    store
        .connection()
        .execute(
            "INSERT INTO sessions(
                id, provider, native_session_id, project_id, parent_session_id,
                title, started_at, last_event_at
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            params![
                id,
                provider,
                native_id,
                project_id,
                parent_session_id,
                title,
                started_at,
                last_event_at,
            ],
        )
        .unwrap();
}

#[allow(clippy::too_many_arguments)]
fn seed_event_in_session(
    store: &TruthStore,
    session_id: &str,
    event_id: &str,
    provider: &str,
    ordinal: i64,
    role: TranscriptRole,
    author_kind: AuthorKind,
    text: &str,
    occurred_at: Option<i64>,
    inherited: bool,
) {
    let conn = store.connection();
    let hash = sha256_bytes(text);
    conn.execute(
        "INSERT OR IGNORE INTO events(
            id, provider, dedupe_key, role, author_kind, author_basis,
            origin_kind, text, quoted_spans, vendor_meta,
            content_hash, occurred_at, recorded_at
         ) VALUES (
            ?1, ?2, ?3, ?4, ?5, 'direct',
            'direct', ?6, '[]', '{}',
            ?7, ?8, 1000
         )",
        params![
            event_id,
            provider,
            format!("dk-{event_id}"),
            role.as_str(),
            author_kind.as_str(),
            text,
            hash,
            occurred_at,
        ],
    )
    .unwrap();

    conn.execute(
        "INSERT INTO session_events(
            session_id, event_id, ordinal, inherited,
            parser_version, author_rule_version, redactor_version
         ) VALUES (?1, ?2, ?3, ?4, 1, 1, 2)",
        params![session_id, event_id, ordinal, i64::from(inherited)],
    )
    .unwrap();
}

fn page_all_sessions(
    store: &TruthStore,
    base: &HumanSessionsRequest,
    limit: usize,
) -> Vec<SessionListItem> {
    let mut out = Vec::new();
    let mut cursor = None;
    let mut expected_total = None;
    let mut pages = 0usize;
    loop {
        pages += 1;
        assert!(pages < 200, "infinite pagination loop detected");
        let resp = store
            .list_sessions(&HumanSessionsRequest {
                limit: Some(limit),
                cursor: cursor.clone(),
                ..base.clone()
            })
            .unwrap();
        if let Some(t) = expected_total {
            assert_eq!(resp.total, t, "total must stay stable across pages");
        } else {
            expected_total = Some(resp.total);
        }
        out.extend(resp.items);
        if resp.next_cursor.is_none() {
            break;
        }
        cursor = resp.next_cursor;
    }
    assert_eq!(out.len(), expected_total.unwrap_or(0));
    out
}

#[test]
fn d2_sessions_pagination_no_dupes_no_gaps_same_time_and_null_time() {
    let store = TruthStore::open_in_memory().unwrap();
    insert_project(&store, "p1");
    insert_project(&store, "p2");

    // Mix of distinct timestamps, identical timestamps, started_at-only, and NULL/NULL (= 0).
    seed_session(
        &store,
        "s-a",
        "claude_code",
        "nat-a",
        Some("p1"),
        None,
        Some("Native Title A"),
        Some(1_000),
        Some(5_000),
    );
    seed_session(
        &store,
        "s-b",
        "codex",
        "nat-b",
        Some("p1"),
        None,
        None,
        Some(1_000),
        Some(5_000),
    );
    seed_session(
        &store,
        "s-c",
        "antigravity",
        "nat-c",
        Some("p1"),
        None,
        Some("   "),
        Some(3_000),
        None,
    );
    seed_session(
        &store,
        "s-d",
        "claude_code",
        "nat-d",
        None,
        None,
        None,
        None,
        None,
    );
    seed_session(
        &store, "s-e", "codex", "nat-e", None, None, None, None, None,
    );
    seed_session(
        &store,
        "s-f",
        "claude_code",
        "nat-f",
        Some("p2"),
        None,
        Some("Other Project"),
        Some(2_000),
        Some(4_000),
    );

    // Mark s-f as text_purged.
    store
        .connection()
        .execute(
            "UPDATE sessions SET text_purged_at = 9_999 WHERE id = 's-f'",
            [],
        )
        .unwrap();

    // Events for s-b: first message is agent, second is harness, third is blank human, fourth is multi-line >80-char human.
    seed_event_in_session(
        &store,
        "s-b",
        "ev-b1",
        "codex",
        0,
        TranscriptRole::Assistant,
        AuthorKind::Agent,
        "Assistant greeting",
        Some(1_100),
        false,
    );
    seed_event_in_session(
        &store,
        "s-b",
        "ev-b2",
        "codex",
        1,
        TranscriptRole::User,
        AuthorKind::Harness,
        "Harness injected prompt",
        Some(1_200),
        false,
    );
    seed_event_in_session(
        &store,
        "s-b",
        "ev-b3",
        "codex",
        2,
        TranscriptRole::User,
        AuthorKind::Human,
        "   \n\t  ",
        Some(1_300),
        false,
    );
    let long_human = format!("  hello\n\nworld\t  {}  ", "字".repeat(100));
    seed_event_in_session(
        &store,
        "s-b",
        "ev-b4",
        "codex",
        3,
        TranscriptRole::User,
        AuthorKind::Human,
        &long_human,
        Some(1_400),
        false,
    );

    // Page all 6 sessions with limit=2: order must be
    // (5000, s-a), (5000, s-b), (4000, s-f), (3000, s-c), (0, s-d), (0, s-e).
    let all = page_all_sessions(&store, &HumanSessionsRequest::default(), 2);
    let ids: Vec<&str> = all.iter().map(|s| s.session_id.as_str()).collect();
    assert_eq!(ids, vec!["s-a", "s-b", "s-f", "s-c", "s-d", "s-e"]);

    // Verify title fallback & event/human counts & text_purged.
    let s_a = all.iter().find(|s| s.session_id.as_str() == "s-a").unwrap();
    assert_eq!(s_a.title.as_deref(), Some("Native Title A"));
    assert_eq!(s_a.title_source, SessionTitleSource::Native);
    assert!(!s_a.text_purged);

    let s_b = all.iter().find(|s| s.session_id.as_str() == "s-b").unwrap();
    assert_eq!(s_b.title_source, SessionTitleSource::FirstHuman);
    let title_b = s_b.title.as_deref().unwrap();
    assert!(title_b.starts_with("hello world "));
    assert_eq!(title_b.chars().count(), MAX_SESSION_TITLE_FALLBACK_CHARS);
    assert!(!title_b.contains('\n'));
    assert!(!title_b.contains("  "));
    assert_eq!(s_b.event_count, 4);
    // Only role=user AND author_kind=human count (ev-b3 + ev-b4; NOT ev-b2 harness!).
    assert_eq!(s_b.human_count, 2);

    let s_c = all.iter().find(|s| s.session_id.as_str() == "s-c").unwrap();
    assert_eq!(s_c.title, None);
    assert_eq!(s_c.title_source, SessionTitleSource::None);

    let s_f = all.iter().find(|s| s.session_id.as_str() == "s-f").unwrap();
    assert!(s_f.text_purged);

    // Filter by Global (project_id IS NULL).
    let globals = page_all_sessions(
        &store,
        &HumanSessionsRequest {
            project: Some(MemoryProjectFilter::Global),
            ..HumanSessionsRequest::default()
        },
        1,
    );
    assert_eq!(
        globals
            .iter()
            .map(|s| s.session_id.as_str())
            .collect::<Vec<_>>(),
        vec!["s-d", "s-e"]
    );

    // Filter by project p1 + provider codex.
    let p1_codex = page_all_sessions(
        &store,
        &HumanSessionsRequest {
            project: Some(MemoryProjectFilter::Id(ProjectId::from_raw("p1"))),
            provider: Some("codex".into()),
            ..HumanSessionsRequest::default()
        },
        10,
    );
    assert_eq!(p1_codex.len(), 1);
    assert_eq!(p1_codex[0].session_id.as_str(), "s-b");

    // Nonexistent project returns empty page without error.
    let missing_proj = store
        .list_sessions(&HumanSessionsRequest {
            project: Some(MemoryProjectFilter::Id(ProjectId::from_raw("nope"))),
            ..HumanSessionsRequest::default()
        })
        .unwrap();
    assert_eq!(missing_proj.total, 0);
    assert_eq!(missing_proj.items.len(), 0);

    // Half-open time filter `[3000, 5000)` includes s-f (4000) and s-c (3000), excludes 5000 and 0.
    let timed = page_all_sessions(
        &store,
        &HumanSessionsRequest {
            after: Some(3_000),
            before: Some(5_000),
            ..HumanSessionsRequest::default()
        },
        10,
    );
    assert_eq!(
        timed
            .iter()
            .map(|s| s.session_id.as_str())
            .collect::<Vec<_>>(),
        vec!["s-f", "s-c"]
    );

    // `session_ids` lookup preserves requested order, ignores missing IDs, deduplicates.
    let by_ids = store
        .list_sessions(&HumanSessionsRequest {
            session_ids: Some(vec![
                SessionId::from_raw("s-e"),
                SessionId::from_raw("missing"),
                SessionId::from_raw("s-a"),
                SessionId::from_raw("s-e"),
                SessionId::from_raw("s-b"),
            ]),
            ..HumanSessionsRequest::default()
        })
        .unwrap();
    assert_eq!(by_ids.total, 3);
    assert_eq!(by_ids.next_cursor, None);
    assert_eq!(
        by_ids
            .items
            .iter()
            .map(|s| s.session_id.as_str())
            .collect::<Vec<_>>(),
        vec!["s-e", "s-a", "s-b"]
    );

    // Soft page byte cap splits pages while always returning at least 1 item.
    let mut byte_paged = Vec::new();
    let mut cur = None;
    let mut splits = 0usize;
    loop {
        let page = store
            .list_sessions_with_page_bytes(
                &HumanSessionsRequest {
                    limit: Some(100),
                    cursor: cur,
                    ..HumanSessionsRequest::default()
                },
                500, // Tighter than 2 items so each page must split and still return >=1 item!
            )
            .unwrap();
        assert!((1..=2).contains(&page.items.len()));
        splits += 1;
        byte_paged.extend(page.items.into_iter().map(|s| s.session_id));
        cur = page.next_cursor;
        if cur.is_none() {
            break;
        }
    }
    assert!(splits >= 3);
    assert_eq!(byte_paged.len(), 6);
}

#[test]
fn d2_sessions_mid_pagination_insert_delete_and_update() {
    let store = TruthStore::open_in_memory().unwrap();
    for i in 1..=8 {
        seed_session(
            &store,
            &format!("s-{i:02}"),
            "claude_code",
            &format!("nat-{i:02}"),
            None,
            None,
            Some(&format!("Session {i}")),
            Some(i * 1_000),
            Some(i * 1_000),
        );
    }

    // Page 1 (limit=3): s-08 (8000), s-07 (7000), s-06 (6000).
    let p1 = store
        .list_sessions(&HumanSessionsRequest {
            limit: Some(3),
            ..HumanSessionsRequest::default()
        })
        .unwrap();
    let p1_ids: Vec<&str> = p1.items.iter().map(|s| s.session_id.as_str()).collect();
    assert_eq!(p1_ids, vec!["s-08", "s-07", "s-06"]);
    let cursor = p1.next_cursor.clone().unwrap();

    // Mid-pagination mutations:
    // 1. Insert a brand-new session at top (t=9000) and an older session after cursor (t=4500).
    seed_session(
        &store,
        "s-new-top",
        "claude_code",
        "nat-new-top",
        None,
        None,
        Some("New Top"),
        Some(9_000),
        Some(9_000),
    );
    seed_session(
        &store,
        "s-new-mid",
        "claude_code",
        "nat-new-mid",
        None,
        None,
        Some("New Mid"),
        Some(4_500),
        Some(4_500),
    );
    // 2. Delete the cursor session itself (s-06) AND an already-seen session (s-08).
    store
        .connection()
        .execute("DELETE FROM sessions WHERE id IN ('s-06', 's-08')", [])
        .unwrap();
    // 3. Update an older session (s-02) to receive a new message so it jumps to the top (t=9500).
    store
        .connection()
        .execute(
            "UPDATE sessions SET last_event_at = 9500 WHERE id = 's-02'",
            [],
        )
        .unwrap();

    // Finish paging using page 1's cursor.
    let mut rest_ids = Vec::new();
    let mut cur = Some(cursor);
    while let Some(c) = cur {
        let page = store
            .list_sessions(&HumanSessionsRequest {
                limit: Some(2),
                cursor: Some(c),
                ..HumanSessionsRequest::default()
            })
            .unwrap();
        rest_ids.extend(
            page.items
                .into_iter()
                .map(|s| s.session_id.as_str().to_string()),
        );
        cur = page.next_cursor;
    }

    // Must not duplicate anything from page 1, must not skip any surviving untouched session
    // after cursor (s-05, s-04, s-03, s-01), and picks up s-new-mid cleanly.
    assert_eq!(rest_ids, vec!["s-05", "s-new-mid", "s-04", "s-03", "s-01"]);
    let mut all_seen: BTreeSet<String> = p1_ids.into_iter().map(str::to_string).collect();
    for id in &rest_ids {
        assert!(all_seen.insert(id.clone()), "duplicate session {id}");
    }
}

#[test]
fn d2_sessions_hierarchy_orphans_cross_filter_three_levels_and_child_count() {
    let mut store = TruthStore::open_in_memory().unwrap();
    insert_project(&store, "p1");
    insert_project(&store, "p2");

    // 1. 3-level tree all in p1, time inside [2000, 9000): root -> mid -> leaf.
    seed_session(
        &store,
        "t1-root",
        "claude_code",
        "n-t1-r",
        Some("p1"),
        None,
        Some("R1"),
        Some(5_000),
        Some(5_000),
    );
    seed_session(
        &store,
        "t1-mid",
        "claude_code",
        "n-t1-m",
        Some("p1"),
        Some("t1-root"),
        Some("M1"),
        Some(5_100),
        Some(5_100),
    );
    seed_session(
        &store,
        "t1-leaf",
        "claude_code",
        "n-t1-l",
        Some("p1"),
        Some("t1-mid"),
        Some("L1"),
        Some(5_200),
        Some(5_200),
    );

    // 2. 3-level tree with middle in p2: x-root(p1) -> x-mid(p2) -> x-leaf(p1).
    seed_session(
        &store,
        "x-root",
        "claude_code",
        "n-x-r",
        Some("p1"),
        None,
        Some("XR"),
        Some(6_000),
        Some(6_000),
    );
    seed_session(
        &store,
        "x-mid",
        "claude_code",
        "n-x-m",
        Some("p2"),
        Some("x-root"),
        Some("XM"),
        Some(6_100),
        Some(6_100),
    );
    seed_session(
        &store,
        "x-leaf",
        "claude_code",
        "n-x-l",
        Some("p1"),
        Some("x-mid"),
        Some("XL"),
        Some(6_200),
        Some(6_200),
    );

    // 3. Parent outside time window [2000, 9000) -> child inside window.
    seed_session(
        &store,
        "old-parent",
        "claude_code",
        "n-old-p",
        Some("p1"),
        None,
        Some("OldP"),
        Some(500),
        Some(500),
    );
    seed_session(
        &store,
        "in-child",
        "claude_code",
        "n-in-c",
        Some("p1"),
        Some("old-parent"),
        Some("InC"),
        Some(4_000),
        Some(4_000),
    );

    // 4. Parent is claude_code -> child is codex.
    seed_session(
        &store,
        "prov-parent",
        "claude_code",
        "n-pr-p",
        Some("p1"),
        None,
        Some("PrP"),
        Some(7_000),
        Some(7_000),
    );
    seed_session(
        &store,
        "prov-child",
        "codex",
        "n-pr-c",
        Some("p1"),
        Some("prov-parent"),
        Some("PrC"),
        Some(7_100),
        Some(7_100),
    );

    // 5. Parent that will be hard-deleted (`purge`), leaving orphan child.
    seed_session(
        &store,
        "del-parent",
        "claude_code",
        "n-del-p",
        Some("p1"),
        None,
        Some("DelP"),
        Some(8_000),
        Some(8_000),
    );
    seed_session(
        &store,
        "orphan-child",
        "claude_code",
        "n-del-c",
        Some("p1"),
        Some("del-parent"),
        Some("Orph"),
        Some(8_100),
        Some(8_100),
    );

    // Hard-delete `del-parent` via real `plan_purge` + `purge_planned`.
    let target = PurgeTarget::Session(SessionId::from_raw("del-parent"));
    let PurgePlanOutcome::Planned(plan) = store.plan_purge(&target).unwrap() else {
        panic!("expected purge plan");
    };
    let PurgeOutcome::Purged(_) = store
        .purge_planned(&target, &plan.plan_token, 10_000)
        .unwrap()
    else {
        panic!("expected purged");
    };

    // Helper: recursively traverse TopLevel -> ChildrenOf under `filter`, asserting every session
    // appears at most once and `child_count == children_of.total` everywhere.
    let traverse_and_verify = |filter: HumanSessionsRequest| -> BTreeMap<String, usize> {
        let mut visits: BTreeMap<String, usize> = BTreeMap::new();
        let top = page_all_sessions(
            &store,
            &HumanSessionsRequest {
                parent: Some(SessionParentFilter::TopLevel),
                ..filter.clone()
            },
            2,
        );
        let mut stack: Vec<SessionListItem> = top;
        while let Some(node) = stack.pop() {
            *visits
                .entry(node.session_id.as_str().to_string())
                .or_insert(0) += 1;
            let children = page_all_sessions(
                &store,
                &HumanSessionsRequest {
                    parent: Some(SessionParentFilter::ChildrenOf {
                        session_id: node.session_id.clone(),
                    }),
                    ..filter.clone()
                },
                2,
            );
            assert_eq!(
                node.child_count,
                children.len(),
                "child_count mismatch for {}",
                node.session_id.as_str()
            );
            stack.extend(children);
        }
        visits
    };

    // Case A: All sessions (11 surviving sessions; del-parent gone, orphan-child is top-level).
    let all_visits = traverse_and_verify(HumanSessionsRequest::default());
    assert_eq!(all_visits.len(), 11);
    assert!(!all_visits.contains_key("del-parent"));
    assert!(all_visits.values().all(|&c| c == 1));
    let top_all = page_all_sessions(&store, &HumanSessionsRequest::default(), 50);
    let top_all_ids: BTreeSet<&str> = top_all.iter().map(|s| s.session_id.as_str()).collect();
    assert!(top_all_ids.contains("orphan-child"));
    assert!(top_all_ids.contains("t1-root"));
    assert!(!top_all_ids.contains("t1-mid"));
    assert!(!top_all_ids.contains("t1-leaf"));

    // Case B: Filter project = p1. `x-mid` is in p2, so `x-leaf` MUST become top-level and
    // `x-root.child_count` MUST be 0!
    let p1_filter = HumanSessionsRequest {
        project: Some(MemoryProjectFilter::Id(ProjectId::from_raw("p1"))),
        ..HumanSessionsRequest::default()
    };
    let p1_visits = traverse_and_verify(p1_filter.clone());
    assert_eq!(p1_visits.len(), 10); // all except x-mid
    assert!(!p1_visits.contains_key("x-mid"));
    assert!(p1_visits.values().all(|&c| c == 1));
    let p1_top = page_all_sessions(&store, &p1_filter, 50);
    let p1_x_root = p1_top
        .iter()
        .find(|s| s.session_id.as_str() == "x-root")
        .unwrap();
    assert_eq!(p1_x_root.child_count, 0);
    assert!(p1_top.iter().any(|s| s.session_id.as_str() == "x-leaf"));

    // Case C: Filter time `[2000, 9000)`. `old-parent` (500) excluded, so `in-child` MUST become top-level!
    let time_filter = HumanSessionsRequest {
        after: Some(2_000),
        before: Some(9_000),
        ..HumanSessionsRequest::default()
    };
    let time_visits = traverse_and_verify(time_filter.clone());
    assert_eq!(time_visits.len(), 10); // all except old-parent
    assert!(!time_visits.contains_key("old-parent"));
    assert!(time_visits.values().all(|&c| c == 1));
    let time_top = page_all_sessions(&store, &time_filter, 50);
    assert!(time_top.iter().any(|s| s.session_id.as_str() == "in-child"));

    // Case D: Filter provider = codex. `prov-parent` (claude_code) excluded, so `prov-child` is top-level!
    let codex_filter = HumanSessionsRequest {
        provider: Some("codex".into()),
        ..HumanSessionsRequest::default()
    };
    let codex_visits = traverse_and_verify(codex_filter.clone());
    assert_eq!(codex_visits.len(), 1);
    assert_eq!(codex_visits.get("prov-child"), Some(&1));
}

fn bind_cross_session_evidence_matched(
    store: &TruthStore,
    version_id: &str,
    event_id: &str,
    span_end: usize,
) {
    let stamp = vec![0x42u8; 32];
    store
        .connection()
        .execute(
            "UPDATE memory_evidence
             SET source_state = 'matched',
                 event_id = ?2,
                 evidence_stamp = ?3,
                 span_start = 0,
                 span_end = ?4
             WHERE version_id = ?1 AND ord = 0",
            params![
                version_id,
                event_id,
                stamp,
                i64::try_from(span_end).unwrap()
            ],
        )
        .unwrap();
}

#[test]
fn d2_session_pending_count_matches_session_memories_and_three_session_lifecycle() {
    let mut store = TruthStore::open_in_memory().unwrap();
    insert_project(&store, "p1");

    // Three sessions: 甲 (claude_code/s-jia), 乙 (claude_code/s-yi), 丙 (codex/s-bing).
    seed_session(
        &store,
        "sess-jia",
        "claude_code",
        "s-jia",
        Some("p1"),
        None,
        Some("甲"),
        Some(900),
        Some(1_000),
    );
    seed_session(
        &store,
        "sess-yi",
        "claude_code",
        "s-yi",
        Some("p1"),
        None,
        Some("乙"),
        Some(900),
        Some(1_000),
    );
    seed_session(
        &store,
        "sess-bing",
        "codex",
        "s-bing",
        Some("p1"),
        None,
        Some("丙"),
        Some(1_900),
        Some(2_000),
    );

    // Seed events in each session.
    seed_event_in_session(
        &store,
        "sess-jia",
        "ev-jia-1",
        "claude_code",
        0,
        TranscriptRole::User,
        AuthorKind::Human,
        "Jia earlier message",
        Some(950),
        false,
    );
    seed_event_in_session(
        &store,
        "sess-yi",
        "ev-yi-1",
        "claude_code",
        3,
        TranscriptRole::User,
        AuthorKind::Human,
        "Always keep builds deterministic.",
        Some(960),
        false,
    );
    seed_event_in_session(
        &store,
        "sess-bing",
        "ev-bing-1",
        "codex",
        1,
        TranscriptRole::User,
        AuthorKind::Human,
        "Update rule to include tests too.",
        Some(1_950),
        false,
    );

    // M1 (§13.5 exact 3-session scenario):
    // - v1 submitted by 甲, evidence matched in 乙, approved -> effective v1.
    // - v2 updated by 丙 -> proposed head v2!
    let mut req_m1_v1 = base_project_req("p1", "M1 v1", "Keep builds deterministic.");
    req_m1_v1.provider = Some("claude_code".into());
    req_m1_v1.native_session_id = Some("s-jia".into());
    req_m1_v1.quote = Some("Always keep builds deterministic.".into());
    let (m1, m1_v1, _) = unwrap_written(store.remember(&req_m1_v1, 1_000).unwrap());
    bind_cross_session_evidence_matched(&store, m1_v1.as_str(), "ev-yi-1", 33);
    approve_head(&mut store, &m1, &m1_v1, 1_100);

    let mut req_m1_v2 = base_project_req("p1", "M1 v2", "Keep builds and tests deterministic.");
    req_m1_v2.memory_id = Some(m1.clone());
    req_m1_v2.expected_version = Some(m1_v1.clone());
    req_m1_v2.provider = Some("codex".into());
    req_m1_v2.native_session_id = Some("s-bing".into());
    req_m1_v2.quote = Some("Unmatched quote in bing.".into());
    let (_, m1_v2, _) = unwrap_written(store.remember(&req_m1_v2, 2_000).unwrap());

    // M2: Archive proposal targeting v1 (submitted in 甲, matched in 乙) while 丙 proposes v2!
    // Pending in ALL THREE sessions (甲/乙 via archive proposal on v1, 丙 via proposed head v2).
    let mut req_m2_v1 = base_project_req("p1", "M2 v1", "Old cache strategy.");
    req_m2_v1.provider = Some("claude_code".into());
    req_m2_v1.native_session_id = Some("s-jia".into());
    req_m2_v1.quote = Some("Always keep builds deterministic.".into());
    let (m2, m2_v1, _) = unwrap_written(store.remember(&req_m2_v1, 1_010).unwrap());
    bind_cross_session_evidence_matched(&store, m2_v1.as_str(), "ev-yi-1", 33);
    approve_head(&mut store, &m2, &m2_v1, 1_110);
    assert!(matches!(
        store
            .archive(
                &ArchiveRequest {
                    memory_id: m2.clone(),
                    actor: WriteActor::Agent,
                    expected_version: Some(m2_v1.clone()),
                    reason: "obsolete".into(),
                },
                1_200,
            )
            .unwrap(),
        ArchiveOutcome::ProposedArchive { .. }
    ));
    let mut req_m2_v2 = base_project_req("p1", "M2 v2", "New cache strategy.");
    req_m2_v2.memory_id = Some(m2.clone());
    req_m2_v2.expected_version = Some(m2_v1.clone());
    req_m2_v2.provider = Some("codex".into());
    req_m2_v2.native_session_id = Some("s-bing".into());
    let (_, m2_v2, _) = unwrap_written(store.remember(&req_m2_v2, 2_010).unwrap());

    // M3: Effective v1 (human_approved, submitted in 甲) with STALE evidence, plus dismissed v2 in 丙.
    // Pending in 甲 (shown=v1, stale effective evidence), NOT pending in 丙 (shown=v2, dismissed).
    let mut req_m3_v1 = base_project_req("p1", "M3 v1", "Stale evidence memory.");
    req_m3_v1.provider = Some("claude_code".into());
    req_m3_v1.native_session_id = Some("s-jia".into());
    req_m3_v1.quote = Some("Always keep builds deterministic.".into());
    let (m3, m3_v1, _) = unwrap_written(store.remember(&req_m3_v1, 1_020).unwrap());
    approve_head(&mut store, &m3, &m3_v1, 1_120);
    store
        .connection()
        .execute(
            "UPDATE memory_evidence SET source_state = 'stale', stale_reviewed_at = NULL WHERE version_id = ?1",
            params![m3_v1.as_str()],
        )
        .unwrap();
    let mut req_m3_v2 = base_project_req("p1", "M3 v2", "Dismissed update.");
    req_m3_v2.memory_id = Some(m3.clone());
    req_m3_v2.expected_version = Some(m3_v1.clone());
    req_m3_v2.provider = Some("codex".into());
    req_m3_v2.native_session_id = Some("s-bing".into());
    let (_, m3_v2, _) = unwrap_written(store.remember(&req_m3_v2, 2_020).unwrap());
    assert!(matches!(
        store.dismiss(&m3, &m3_v2, None, 2_030).unwrap(),
        DismissOutcome::Dismissed { .. }
    ));

    // M4: 甲 submitted v1 (t=1030) and v2 (t=1040); later 丙 updated & approved v3 (effective & head).
    // In 甲, neither head nor effective belongs to 甲 -> shown_version MUST be latest belonging (v2)!
    let mut req_m4_v1 = base_project_req("p1", "M4 v1", "v1 body");
    req_m4_v1.provider = Some("claude_code".into());
    req_m4_v1.native_session_id = Some("s-jia".into());
    let (m4, m4_v1, _) = unwrap_written(store.remember(&req_m4_v1, 1_030).unwrap());
    approve_head(&mut store, &m4, &m4_v1, 1_035);
    let mut req_m4_v2 = base_project_req("p1", "M4 v2", "v2 body");
    req_m4_v2.memory_id = Some(m4.clone());
    req_m4_v2.expected_version = Some(m4_v1.clone());
    req_m4_v2.provider = Some("claude_code".into());
    req_m4_v2.native_session_id = Some("s-jia".into());
    let (_, m4_v2, _) = unwrap_written(store.remember(&req_m4_v2, 1_040).unwrap());
    approve_head(&mut store, &m4, &m4_v2, 1_045);
    let mut req_m4_v3 = base_project_req("p1", "M4 v3", "v3 body");
    req_m4_v3.memory_id = Some(m4.clone());
    req_m4_v3.expected_version = Some(m4_v2.clone());
    req_m4_v3.provider = Some("codex".into());
    req_m4_v3.native_session_id = Some("s-bing".into());
    let (_, m4_v3, _) = unwrap_written(store.remember(&req_m4_v3, 2_040).unwrap());
    approve_head(&mut store, &m4, &m4_v3, 2_050);

    // M5: Archived memory submitted by 甲 -> listed in session_memories & memory_count, pending=None.
    let mut req_m5 = base_project_req("p1", "M5 archived", "archived body");
    req_m5.provider = Some("claude_code".into());
    req_m5.native_session_id = Some("s-jia".into());
    let (m5, _, _) = unwrap_written(store.remember(&req_m5, 1_050).unwrap());
    assert!(matches!(
        store
            .archive(
                &ArchiveRequest {
                    memory_id: m5.clone(),
                    actor: WriteActor::Human,
                    expected_version: None,
                    reason: "done".into(),
                },
                1_060,
            )
            .unwrap(),
        ArchiveOutcome::Archived { .. }
    ));

    // M6: Proposed memory submitted by 甲, then HARD DELETED -> must disappear immediately!
    let mut req_m6 = base_project_req("p1", "M6 purged", "secret gone");
    req_m6.provider = Some("claude_code".into());
    req_m6.native_session_id = Some("s-jia".into());
    let (m6, _, _) = unwrap_written(store.remember(&req_m6, 1_070).unwrap());
    let purge_target = PurgeTarget::Memory(m6.clone());
    let PurgePlanOutcome::Planned(plan) = store.plan_purge(&purge_target).unwrap() else {
        panic!("expected purge plan");
    };
    assert!(matches!(
        store
            .purge_planned(&purge_target, &plan.plan_token, 3_000)
            .unwrap(),
        PurgeOutcome::Purged(_)
    ));

    // Reference pending review queue (field-for-field ground truth).
    let pending_queue: HashMap<String, _> = store
        .list_pending_reviews(&PendingReviewFilter::default())
        .unwrap()
        .into_iter()
        .map(|it| (it.memory_id.as_str().to_string(), it))
        .collect();

    // Inspect each of the 3 sessions explicitly for M1!
    let load_sm = |sid: &str| {
        let SessionMemoriesOutcome::Found(page) = store
            .session_memories(
                &HumanSessionMemoriesRequest {
                    session_id: SessionId::from_raw(sid),
                    limit: Some(100),
                    cursor: None,
                },
                3_000,
            )
            .unwrap()
        else {
            panic!("expected session_memories found for {sid}");
        };
        page
    };

    let sm_jia = load_sm("sess-jia");
    let sm_yi = load_sm("sess-yi");
    let sm_bing = load_sm("sess-bing");

    // Verify M6 disappeared immediately everywhere.
    for page in [&sm_jia, &sm_yi, &sm_bing] {
        assert!(!page.items.iter().any(|it| it.memory.memory_id == m6));
    }

    // --- M1 in 甲 ---
    let jia_m1 = sm_jia
        .items
        .iter()
        .find(|i| i.memory.memory_id == m1)
        .unwrap();
    assert_eq!(jia_m1.memory.version_id, m1_v1);
    assert_eq!(jia_m1.body, "Keep builds deterministic.");
    assert!(!jia_m1.is_head);
    assert!(jia_m1.is_effective);
    assert_eq!(jia_m1.head_state, HeadState::Proposed);
    assert!(jia_m1.memory.has_pending_update);
    assert!(jia_m1.submitted_here);
    assert_eq!(jia_m1.submitted_provider.as_deref(), Some("claude_code"));
    assert_eq!(jia_m1.submitted_native_session_id.as_deref(), Some("s-jia"));
    assert_eq!(jia_m1.effective_body, None);
    assert_eq!(jia_m1.evidence.len(), 1);
    assert!(!jia_m1.evidence[0].in_session);
    assert_eq!(jia_m1.evidence[0].ordinal, None);
    assert_eq!(
        jia_m1
            .placement
            .as_ref()
            .map(|p| (p.event_id.as_str(), p.ordinal)),
        Some(("ev-jia-1", 0))
    );
    assert_eq!(jia_m1.pending, None);

    // --- M1 in 乙 ---
    let yi_m1 = sm_yi
        .items
        .iter()
        .find(|i| i.memory.memory_id == m1)
        .unwrap();
    assert_eq!(yi_m1.memory.version_id, m1_v1);
    assert!(!yi_m1.is_head);
    assert!(yi_m1.is_effective);
    assert_eq!(yi_m1.head_state, HeadState::Proposed);
    assert!(!yi_m1.submitted_here);
    assert_eq!(yi_m1.submitted_provider.as_deref(), Some("claude_code"));
    assert_eq!(yi_m1.submitted_native_session_id.as_deref(), Some("s-jia"));
    assert_eq!(yi_m1.effective_body, None);
    assert_eq!(yi_m1.evidence.len(), 1);
    assert!(yi_m1.evidence[0].in_session);
    assert_eq!(yi_m1.evidence[0].ordinal, Some(3));
    assert_eq!(yi_m1.placement, None); // matched in this session -> no time placement!
    assert_eq!(yi_m1.pending, None);

    // --- M1 in 丙 ---
    let bing_m1 = sm_bing
        .items
        .iter()
        .find(|i| i.memory.memory_id == m1)
        .unwrap();
    assert_eq!(bing_m1.memory.version_id, m1_v2);
    assert_eq!(bing_m1.body, "Keep builds and tests deterministic.");
    assert!(bing_m1.is_head);
    assert!(!bing_m1.is_effective);
    assert_eq!(bing_m1.head_state, HeadState::Proposed);
    assert!(bing_m1.submitted_here);
    assert_eq!(bing_m1.submitted_provider.as_deref(), Some("codex"));
    assert_eq!(
        bing_m1.submitted_native_session_id.as_deref(),
        Some("s-bing")
    );
    let eff_body = bing_m1.effective_body.as_ref().unwrap();
    assert_eq!(eff_body.version_id, m1_v1);
    assert_eq!(eff_body.body, "Keep builds deterministic.");
    assert_eq!(
        bing_m1.pending.as_ref(),
        pending_queue.get(m1.as_str()),
        "session_memories pending item must equal pending review page item field-for-field"
    );

    // --- M2 (archive proposal on v1 + proposed v2) pending in ALL 3 sessions ---
    assert_eq!(
        sm_jia
            .items
            .iter()
            .find(|i| i.memory.memory_id == m2)
            .unwrap()
            .pending
            .as_ref(),
        pending_queue.get(m2.as_str())
    );
    assert_eq!(
        sm_yi
            .items
            .iter()
            .find(|i| i.memory.memory_id == m2)
            .unwrap()
            .pending
            .as_ref(),
        pending_queue.get(m2.as_str())
    );
    let bing_m2 = sm_bing
        .items
        .iter()
        .find(|i| i.memory.memory_id == m2)
        .unwrap();
    assert_eq!(bing_m2.memory.version_id, m2_v2);
    assert_eq!(bing_m2.pending.as_ref(), pending_queue.get(m2.as_str()));

    // --- M3 (stale effective v1 + dismissed v2) pending in 甲, NOT pending in 丙 ---
    assert!(
        sm_jia
            .items
            .iter()
            .find(|i| i.memory.memory_id == m3)
            .unwrap()
            .pending
            .is_some()
    );
    assert!(
        sm_bing
            .items
            .iter()
            .find(|i| i.memory.memory_id == m3)
            .unwrap()
            .pending
            .is_none()
    );

    // --- M4 (older v1+v2 in 甲, approved v3 in 丙) picks latest belonging v2 in 甲 ---
    let jia_m4 = sm_jia
        .items
        .iter()
        .find(|i| i.memory.memory_id == m4)
        .unwrap();
    assert_eq!(jia_m4.memory.version_id, m4_v2);
    assert!(!jia_m4.is_head);
    assert!(!jia_m4.is_effective);
    assert_eq!(jia_m4.effective_body, None);
    assert_eq!(jia_m4.pending, None);

    // --- M5 (archived) stays visible in 甲, pending=None ---
    let jia_m5 = sm_jia
        .items
        .iter()
        .find(|i| i.memory.memory_id == m5)
        .unwrap();
    assert!(jia_m5.memory.archived_at.is_some());
    assert_eq!(jia_m5.pending, None);

    // Verify chronological ordering (recorded_at ASC, memory_id ASC) and pagination.
    for w in sm_jia.items.windows(2) {
        assert!(
            (w[0].memory.recorded_at, w[0].memory.memory_id.as_str())
                < (w[1].memory.recorded_at, w[1].memory.memory_id.as_str())
        );
    }
    let mut paged_ids = Vec::new();
    let mut cur = None;
    loop {
        let SessionMemoriesOutcome::Found(p) = store
            .session_memories_with_page_bytes(
                &HumanSessionMemoriesRequest {
                    session_id: SessionId::from_raw("sess-jia"),
                    limit: Some(2),
                    cursor: cur,
                },
                3_000,
                1_500, // Force byte splitting too
            )
            .unwrap()
        else {
            panic!("expected found");
        };
        assert_eq!(p.total, sm_jia.total);
        assert_eq!(p.pending_total, sm_jia.pending_total);
        assert_ne!(p.items.len(), 0);
        paged_ids.extend(p.items.into_iter().map(|i| i.memory.memory_id));
        cur = p.next_cursor;
        if cur.is_none() {
            break;
        }
    }
    assert_eq!(
        paged_ids,
        sm_jia
            .items
            .iter()
            .map(|i| i.memory.memory_id.clone())
            .collect::<Vec<_>>()
    );

    // Core §13.5 invariant: for EVERY session, `sessions.pending_count` == `session_memories.pending_total`
    // == number of items in `session_memories` with `pending.is_some()`, AND `memory_count == total`!
    let listed = store
        .list_sessions(&HumanSessionsRequest::default())
        .unwrap();
    assert_eq!(listed.items.len(), 3);
    for s in &listed.items {
        let sm = load_sm(s.session_id.as_str());
        let pending_some_count = sm.items.iter().filter(|it| it.pending.is_some()).count();
        assert_eq!(
            s.memory_count,
            sm.total,
            "memory_count mismatch for {}",
            s.session_id.as_str()
        );
        assert_eq!(
            s.pending_count,
            sm.pending_total,
            "pending_count != pending_total for {}",
            s.session_id.as_str()
        );
        assert_eq!(
            s.pending_count,
            pending_some_count,
            "pending_count != count(pending.is_some()) for {}",
            s.session_id.as_str()
        );
        for it in &sm.items {
            if let Some(ref p) = it.pending {
                assert_eq!(Some(p), pending_queue.get(it.memory.memory_id.as_str()));
            }
        }
    }
    // Verify exact expected counts: 甲 has M2+M3 pending (2), 乙 has M2 pending (1), 丙 has M1+M2 pending (2).
    let by_sid: HashMap<&str, &SessionListItem> = listed
        .items
        .iter()
        .map(|s| (s.session_id.as_str(), s))
        .collect();
    assert_eq!(by_sid["sess-jia"].memory_count, 5);
    assert_eq!(by_sid["sess-jia"].pending_count, 2);
    assert_eq!(by_sid["sess-yi"].memory_count, 2);
    assert_eq!(by_sid["sess-yi"].pending_count, 1);
    assert_eq!(by_sid["sess-bing"].memory_count, 4);
    assert_eq!(by_sid["sess-bing"].pending_count, 2);

    // Unknown session returns SessionNotFound.
    assert_eq!(
        store
            .session_memories(
                &HumanSessionMemoriesRequest {
                    session_id: SessionId::from_raw("no-such-session"),
                    limit: None,
                    cursor: None,
                },
                3_000,
            )
            .unwrap(),
        SessionMemoriesOutcome::SessionNotFound
    );
}

#[test]
fn d2_session_events_traversal_duplicate_ordinals_only_human_110k_and_1mib() {
    let store = TruthStore::open_in_memory().unwrap();
    seed_session(
        &store,
        "sess-ev",
        "claude_code",
        "nat-ev",
        None,
        None,
        Some("Events"),
        Some(1_000),
        Some(20_000),
    );
    seed_session(
        &store,
        "sess-empty-human",
        "claude_code",
        "nat-eh",
        None,
        None,
        Some("NoHuman"),
        Some(1_000),
        Some(2_000),
    );
    seed_event_in_session(
        &store,
        "sess-empty-human",
        "ev-eh-1",
        "claude_code",
        0,
        TranscriptRole::Assistant,
        AuthorKind::Agent,
        "Only agent",
        Some(1_000),
        false,
    );

    // 110,000-char message (110k Unicode scalars: mix of ASCII & CJK).
    let huge_110k: String = (0..110_000_u32)
        .map(|i| {
            if i % 10 == 0 {
                '中'
            } else {
                char::from(b'a' + u8::try_from(i % 26).unwrap())
            }
        })
        .collect();
    assert_eq!(huge_110k.chars().count(), 110_000);

    // Build 15 events including 5 sharing `ordinal = 7`, mixed roles/authors, inherited flags, and 110k text.
    let specs: Vec<(&str, i64, TranscriptRole, AuthorKind, &str, bool)> = vec![
        (
            "e01",
            0,
            TranscriptRole::User,
            AuthorKind::Human,
            "Human 0",
            true,
        ),
        (
            "e02",
            1,
            TranscriptRole::Assistant,
            AuthorKind::Agent,
            "Agent 1",
            false,
        ),
        (
            "e03",
            2,
            TranscriptRole::User,
            AuthorKind::Harness,
            "Harness 2",
            false,
        ),
        (
            "e04",
            3,
            TranscriptRole::User,
            AuthorKind::Human,
            &huge_110k,
            false,
        ),
        (
            "e05",
            4,
            TranscriptRole::System,
            AuthorKind::Compaction,
            "Compaction 4",
            false,
        ),
        (
            "e06",
            5,
            TranscriptRole::User,
            AuthorKind::Human,
            "Human 5",
            false,
        ),
        (
            "e07a",
            7,
            TranscriptRole::User,
            AuthorKind::Human,
            "Dup ord 7a",
            false,
        ),
        (
            "e07b",
            7,
            TranscriptRole::Assistant,
            AuthorKind::Agent,
            "Dup ord 7b",
            false,
        ),
        (
            "e07c",
            7,
            TranscriptRole::User,
            AuthorKind::Human,
            "Dup ord 7c",
            true,
        ),
        (
            "e07d",
            7,
            TranscriptRole::Assistant,
            AuthorKind::Unknown,
            "Dup ord 7d",
            false,
        ),
        (
            "e07e",
            7,
            TranscriptRole::User,
            AuthorKind::Human,
            "Dup ord 7e",
            false,
        ),
        (
            "e08",
            8,
            TranscriptRole::Assistant,
            AuthorKind::Agent,
            "Agent 8",
            false,
        ),
        (
            "e09",
            9,
            TranscriptRole::User,
            AuthorKind::Human,
            "Human 9",
            false,
        ),
        (
            "e10",
            10,
            TranscriptRole::Assistant,
            AuthorKind::Agent,
            "Agent 10",
            false,
        ),
        (
            "e11",
            11,
            TranscriptRole::User,
            AuthorKind::Human,
            "Human 11",
            false,
        ),
    ];
    for (idx, (eid, ord, role, author, text, inherited)) in specs.iter().enumerate() {
        seed_event_in_session(
            &store,
            "sess-ev",
            eid,
            "claude_code",
            *ord,
            *role,
            *author,
            text,
            Some(1_000 + i64::try_from(idx).unwrap() * 100),
            *inherited,
        );
    }

    let expected_all: Vec<&str> = specs.iter().map(|s| s.0).collect();
    let expected_human: Vec<&str> = specs
        .iter()
        .filter(|s| s.2 == TranscriptRole::User && s.3 == AuthorKind::Human)
        .map(|s| s.0)
        .collect();
    assert_eq!(expected_human.len(), 8);

    // 1. Forward traversal Start -> After (limit = 3).
    let collect_forward = |only_human: bool, limit: usize| -> Vec<String> {
        let mut ids = Vec::new();
        let mut pos = SessionEventsPosition::Start;
        loop {
            let SessionEventsOutcome::Found(page) = store
                .session_events(&HumanSessionEventsRequest {
                    session_id: SessionId::from_raw("sess-ev"),
                    position: pos,
                    only_human,
                    limit: Some(limit),
                })
                .unwrap()
            else {
                panic!("expected found");
            };
            assert_eq!(page.total, 15);
            assert_eq!(page.human_total, 8);
            if ids.is_empty() {
                assert!(!page.has_before);
            } else {
                assert!(page.has_before);
            }
            let last = page.items.last().cloned();
            ids.extend(
                page.items
                    .into_iter()
                    .map(|it| it.event_id.as_str().to_string()),
            );
            if !page.has_after {
                break;
            }
            let last = last.unwrap();
            pos = SessionEventsPosition::After {
                cursor: SessionEventCursor {
                    ordinal: last.ordinal,
                    event_id: last.event_id,
                },
            };
        }
        ids
    };
    assert_eq!(collect_forward(false, 3), expected_all);
    assert_eq!(collect_forward(true, 3), expected_human);

    // 2. Backward traversal End -> Before (limit = 3).
    let collect_backward = |only_human: bool, limit: usize| -> Vec<String> {
        let mut chunks: Vec<Vec<String>> = Vec::new();
        let mut pos = SessionEventsPosition::End;
        loop {
            let SessionEventsOutcome::Found(page) = store
                .session_events(&HumanSessionEventsRequest {
                    session_id: SessionId::from_raw("sess-ev"),
                    position: pos,
                    only_human,
                    limit: Some(limit),
                })
                .unwrap()
            else {
                panic!("expected found");
            };
            if chunks.is_empty() {
                assert!(!page.has_after);
            } else {
                assert!(page.has_after);
            }
            let first = page.items.first().cloned();
            chunks.push(
                page.items
                    .into_iter()
                    .map(|it| it.event_id.as_str().to_string())
                    .collect(),
            );
            if !page.has_before {
                break;
            }
            let first = first.unwrap();
            pos = SessionEventsPosition::Before {
                cursor: SessionEventCursor {
                    ordinal: first.ordinal,
                    event_id: first.event_id,
                },
            };
        }
        chunks.reverse();
        chunks.into_iter().flatten().collect()
    };
    assert_eq!(collect_backward(false, 3), expected_all);
    assert_eq!(collect_backward(true, 3), expected_human);

    // 3. Middle-out stitching: Around(target) + Before to start + After to end == full list!
    let stitch_around =
        |anchor: &str, only_human: bool, limit: usize, target_must_be_in: bool| -> Vec<String> {
            let SessionEventsOutcome::Found(mid) = store
                .session_events(&HumanSessionEventsRequest {
                    session_id: SessionId::from_raw("sess-ev"),
                    position: SessionEventsPosition::Around {
                        event_id: EventId::from_raw(anchor),
                    },
                    only_human,
                    limit: Some(limit),
                })
                .unwrap()
            else {
                panic!("expected around found for {anchor}");
            };
            let mid_ids: Vec<String> = mid
                .items
                .iter()
                .map(|i| i.event_id.as_str().to_string())
                .collect();
            if target_must_be_in {
                assert!(
                    mid_ids.iter().any(|id| id == anchor),
                    "target {anchor} must be in Around"
                );
            } else {
                assert!(
                    !mid_ids.iter().any(|id| id == anchor),
                    "non-human target {anchor} must not appear in only_human"
                );
            }

            let mut left_chunks = Vec::new();
            let mut has_before = mid.has_before;
            let mut left_cursor = mid.items.first().map(|i| SessionEventCursor {
                ordinal: i.ordinal,
                event_id: i.event_id.clone(),
            });
            while has_before {
                let cur = left_cursor.take().unwrap();
                let SessionEventsOutcome::Found(p) = store
                    .session_events(&HumanSessionEventsRequest {
                        session_id: SessionId::from_raw("sess-ev"),
                        position: SessionEventsPosition::Before { cursor: cur },
                        only_human,
                        limit: Some(limit),
                    })
                    .unwrap()
                else {
                    panic!("expected before found");
                };
                assert!(p.has_after);
                has_before = p.has_before;
                left_cursor = p.items.first().map(|i| SessionEventCursor {
                    ordinal: i.ordinal,
                    event_id: i.event_id.clone(),
                });
                left_chunks.push(
                    p.items
                        .into_iter()
                        .map(|i| i.event_id.as_str().to_string())
                        .collect::<Vec<_>>(),
                );
            }
            left_chunks.reverse();

            let mut right_ids = Vec::new();
            let mut has_after = mid.has_after;
            let mut right_cursor = mid.items.last().map(|i| SessionEventCursor {
                ordinal: i.ordinal,
                event_id: i.event_id.clone(),
            });
            while has_after {
                let cur = right_cursor.take().unwrap();
                let SessionEventsOutcome::Found(p) = store
                    .session_events(&HumanSessionEventsRequest {
                        session_id: SessionId::from_raw("sess-ev"),
                        position: SessionEventsPosition::After { cursor: cur },
                        only_human,
                        limit: Some(limit),
                    })
                    .unwrap()
                else {
                    panic!("expected after found");
                };
                assert!(p.has_before);
                has_after = p.has_after;
                right_cursor = p.items.last().map(|i| SessionEventCursor {
                    ordinal: i.ordinal,
                    event_id: i.event_id.clone(),
                });
                right_ids.extend(p.items.into_iter().map(|i| i.event_id.as_str().to_string()));
            }

            let mut stitched: Vec<String> = left_chunks.into_iter().flatten().collect();
            stitched.extend(mid_ids);
            stitched.extend(right_ids);
            stitched
        };

    // Stitch around duplicate ordinal, first, last, and middle!
    assert_eq!(stitch_around("e07c", false, 5, true), expected_all);
    assert_eq!(stitch_around("e01", false, 4, true), expected_all);
    assert_eq!(stitch_around("e11", false, 4, true), expected_all);
    // `only_human` around human message AND around non-human message (`e07b` / `e05`)!
    assert_eq!(stitch_around("e07c", true, 3, true), expected_human);
    assert_eq!(stitch_around("e07b", true, 4, false), expected_human);
    assert_eq!(stitch_around("e05", true, 2, false), expected_human);

    // Verify `inherited` flag preserved and 110,000-char message sliced to 4,000 chars + read completely via `open_events`.
    let SessionEventsOutcome::Found(first_page) = store
        .session_events(&HumanSessionEventsRequest {
            session_id: SessionId::from_raw("sess-ev"),
            position: SessionEventsPosition::Start,
            only_human: false,
            limit: Some(15),
        })
        .unwrap()
    else {
        panic!("expected found");
    };
    assert!(first_page.items[0].inherited);
    assert!(!first_page.items[1].inherited);
    let huge_item = first_page
        .items
        .iter()
        .find(|i| i.event_id.as_str() == "e04")
        .unwrap();
    assert_eq!(huge_item.text_from, 0);
    assert_eq!(huge_item.total_chars, 110_000);
    assert_eq!(huge_item.text.chars().count(), MAX_SESSION_EVENT_CHARS);

    // Reconstruct the entire 110,000-char message using `open_events` chunks!
    let mut reconstructed = huge_item.text.clone();
    let mut next_from = huge_item.text.chars().count();
    while next_from < huge_item.total_chars {
        let OpenEventsOutcome::Found(win) = store
            .open_events(&OpenEventsRequest {
                event_id: EventId::from_raw("e04"),
                session_id: Some(SessionId::from_raw("sess-ev")),
                before: 0,
                after: 0,
                text_from: next_from,
            })
            .unwrap()
        else {
            panic!("expected open_events found");
        };
        assert_eq!(win.event.text_from, next_from);
        assert_eq!(win.event.total_chars, 110_000);
        let got = win.event.text.chars().count();
        assert!(got > 0 && got <= MAX_OPEN_EVENT_CHARS);
        reconstructed.push_str(&win.event.text);
        next_from += got;
    }
    assert_eq!(reconstructed, huge_110k);

    // 4. Error outcomes & zero-human session.
    assert_eq!(
        store
            .session_events(&HumanSessionEventsRequest {
                session_id: SessionId::from_raw("missing-sess"),
                position: SessionEventsPosition::Start,
                only_human: false,
                limit: None,
            })
            .unwrap(),
        SessionEventsOutcome::SessionNotFound
    );
    assert_eq!(
        store
            .session_events(&HumanSessionEventsRequest {
                session_id: SessionId::from_raw("sess-ev"),
                position: SessionEventsPosition::Around {
                    event_id: EventId::from_raw("ev-eh-1"),
                },
                only_human: true,
                limit: None,
            })
            .unwrap(),
        SessionEventsOutcome::EventNotInSession
    );
    let SessionEventsOutcome::Found(no_human_page) = store
        .session_events(&HumanSessionEventsRequest {
            session_id: SessionId::from_raw("sess-empty-human"),
            position: SessionEventsPosition::Around {
                event_id: EventId::from_raw("ev-eh-1"),
            },
            only_human: true,
            limit: Some(10),
        })
        .unwrap()
    else {
        panic!("expected found with 0 human items");
    };
    assert_eq!(no_human_page.items.len(), 0);
    assert_eq!(no_human_page.total, 1);
    assert_eq!(no_human_page.human_total, 0);
    assert!(!no_human_page.has_before);
    assert!(!no_human_page.has_after);

    // 5. Real > 1 MiB page test (100 messages × 4,000 3-byte CJK chars = ~1.2 MiB!)
    // AND exact trim directions for Start/End/Before/After/Around!
    seed_session(
        &store,
        "sess-big",
        "claude_code",
        "nat-big",
        None,
        None,
        Some("Big"),
        Some(1_000),
        Some(200_000),
    );
    let chunk_4k = "测".repeat(4_000); // 12,000 UTF-8 bytes each -> 100 items ~= 1.2 MiB > 1 MiB!
    for i in 0..100 {
        seed_event_in_session(
            &store,
            "sess-big",
            &format!("big-{i:03}"),
            "claude_code",
            i64::from(i),
            TranscriptRole::User,
            AuthorKind::Human,
            &chunk_4k,
            Some(1_000 + i64::from(i)),
            false,
        );
    }

    // Start: drops later items -> stays <= 1 MiB, starts at big-000, has_before=false, has_after=true.
    let start_big = store
        .session_events(&HumanSessionEventsRequest {
            session_id: SessionId::from_raw("sess-big"),
            position: SessionEventsPosition::Start,
            only_human: false,
            limit: Some(100),
        })
        .unwrap();
    let json_len = serde_json::to_vec(&start_big).unwrap().len();
    assert!(
        json_len <= SESSION_EVENTS_PAGE_BYTES,
        "start_big exceeded 1 MiB: {json_len}"
    );
    let SessionEventsOutcome::Found(sp) = start_big else {
        panic!()
    };
    assert!(sp.items.len() < 100 && sp.items.len() > 50);
    assert_eq!(sp.items[0].event_id.as_str(), "big-000");
    assert!(!sp.has_before);
    assert!(sp.has_after);

    // End: drops earlier items -> ends at big-099, has_before=true, has_after=false.
    let end_big = store
        .session_events(&HumanSessionEventsRequest {
            session_id: SessionId::from_raw("sess-big"),
            position: SessionEventsPosition::End,
            only_human: false,
            limit: Some(100),
        })
        .unwrap();
    assert!(serde_json::to_vec(&end_big).unwrap().len() <= SESSION_EVENTS_PAGE_BYTES);
    let SessionEventsOutcome::Found(ep) = end_big else {
        panic!()
    };
    assert!(ep.items.len() < 100);
    assert_eq!(ep.items.last().unwrap().event_id.as_str(), "big-099");
    assert!(ep.has_before);
    assert!(!ep.has_after);

    // Around(big-050): drops farthest from big-050 first, keeps big-050 centered, sets BOTH has_before & has_after!
    let around_big = store
        .session_events(&HumanSessionEventsRequest {
            session_id: SessionId::from_raw("sess-big"),
            position: SessionEventsPosition::Around {
                event_id: EventId::from_raw("big-050"),
            },
            only_human: false,
            limit: Some(100),
        })
        .unwrap();
    assert!(serde_json::to_vec(&around_big).unwrap().len() <= SESSION_EVENTS_PAGE_BYTES);
    let SessionEventsOutcome::Found(ap) = around_big else {
        panic!()
    };
    assert!(ap.items.len() < 100);
    assert!(ap.items.iter().any(|i| i.event_id.as_str() == "big-050"));
    assert!(ap.has_before);
    assert!(ap.has_after);
    let first_ord = ap.items.first().unwrap().ordinal;
    let last_ord = ap.items.last().unwrap().ordinal;
    assert!(
        (50 - first_ord).abs_diff(last_ord - 50) <= 1,
        "around trim must stay balanced around target"
    );

    // Tiny budget smaller than 1 item: Around MUST still return the single target itself!
    let SessionEventsOutcome::Found(single_around) = store
        .session_events_with_page_bytes(
            &HumanSessionEventsRequest {
                session_id: SessionId::from_raw("sess-big"),
                position: SessionEventsPosition::Around {
                    event_id: EventId::from_raw("big-050"),
                },
                only_human: false,
                limit: Some(10),
            },
            64,
        )
        .unwrap()
    else {
        panic!();
    };
    assert_eq!(single_around.items.len(), 1);
    assert_eq!(single_around.items[0].event_id.as_str(), "big-050");
    assert!(single_around.has_before);
    assert!(single_around.has_after);
}

#[test]
fn d2_session_memories_evidence_states_placement_and_in_session() {
    let mut store = TruthStore::open_in_memory().unwrap();
    insert_project(&store, "p1");

    seed_session(
        &store,
        "sess-main",
        "claude_code",
        "s-main",
        Some("p1"),
        None,
        Some("Main"),
        Some(1_000),
        Some(5_000),
    );
    seed_session(
        &store,
        "sess-other",
        "claude_code",
        "s-other",
        Some("p1"),
        None,
        Some("Other"),
        Some(1_000),
        Some(5_000),
    );
    seed_session(
        &store,
        "sess-no-ts",
        "claude_code",
        "s-no-ts",
        Some("p1"),
        None,
        Some("NoTs"),
        None,
        None,
    );

    seed_event_in_session(
        &store,
        "sess-main",
        "ev-m-0",
        "claude_code",
        0,
        TranscriptRole::User,
        AuthorKind::Human,
        "Match quote alpha.",
        Some(1_000),
        false,
    );
    seed_event_in_session(
        &store,
        "sess-main",
        "ev-m-1",
        "claude_code",
        1,
        TranscriptRole::User,
        AuthorKind::Human,
        "Stale quote beta.",
        Some(2_000),
        false,
    );
    seed_event_in_session(
        &store,
        "sess-main",
        "ev-m-2",
        "claude_code",
        2,
        TranscriptRole::User,
        AuthorKind::Human,
        "No timestamp msg.",
        None,
        false,
    );
    seed_event_in_session(
        &store,
        "sess-main",
        "ev-m-3",
        "claude_code",
        3,
        TranscriptRole::User,
        AuthorKind::Human,
        "Future msg.",
        Some(4_000),
        false,
    );
    seed_event_in_session(
        &store,
        "sess-other",
        "ev-o-0",
        "claude_code",
        0,
        TranscriptRole::User,
        AuthorKind::Human,
        "Other session quote.",
        Some(1_000),
        false,
    );
    seed_event_in_session(
        &store,
        "sess-no-ts",
        "ev-nt-0",
        "claude_code",
        0,
        TranscriptRole::User,
        AuthorKind::Human,
        "Untimestamped msg.",
        None,
        false,
    );

    let make_mem =
        |store: &mut TruthStore, title: &str, quote: Option<&str>, ts: i64, nat: &str| {
            let mut req = base_project_req("p1", title, &format!("Body for {title}"));
            req.provider = Some("claude_code".into());
            req.native_session_id = Some(nat.into());
            req.quote = quote.map(str::to_string);
            unwrap_written(store.remember(&req, ts).unwrap())
        };

    // 1. Matched IN session -> in_session=true, ordinal=Some(0), placement=None.
    let (m_matched_in, ver_matched_in, _) = make_mem(
        &mut store,
        "matched-in",
        Some("Match quote alpha."),
        2_500,
        "s-main",
    );
    let _ = store
        .apply_evidence_verification(
            &ApplyEvidenceVerificationRequest {
                version_id: ver_matched_in,
                ord: 0,
                outcome: EvidenceMatchInput::Matched {
                    event_id: EventId::from_raw("ev-m-0"),
                },
            },
            2_510,
        )
        .unwrap();

    // 2. Matched in OTHER session -> in_session=false, ordinal=None, placement=Some((ev-m-1, 1)).
    let (m_matched_out, ver_matched_out, _) = make_mem(
        &mut store,
        "matched-out",
        Some("Other session quote."),
        2_600,
        "s-main",
    );
    bind_cross_session_evidence_matched(&store, ver_matched_out.as_str(), "ev-o-0", 20);

    // 3. Stale with in-session event_id -> in_session=true, ordinal=Some(1), STILL gets time placement!
    let (m_stale, v_st, _) = make_mem(
        &mut store,
        "stale-in",
        Some("Stale quote beta."),
        2_700,
        "s-main",
    );
    let _ = store
        .apply_evidence_verification(
            &ApplyEvidenceVerificationRequest {
                version_id: v_st.clone(),
                ord: 0,
                outcome: EvidenceMatchInput::Matched {
                    event_id: EventId::from_raw("ev-m-1"),
                },
            },
            2_710,
        )
        .unwrap();
    store
        .connection()
        .execute(
            "UPDATE memory_evidence SET source_state = 'stale' WHERE version_id = ?1",
            params![v_st.as_str()],
        )
        .unwrap();

    // 4. Ambiguous -> event_id=None, in_session=false, ordinal=None, placement=Some((ev-m-1, 1)).
    let (m_ambig, v_am, _) = make_mem(
        &mut store,
        "ambiguous",
        Some("Ambiguous quote."),
        2_800,
        "s-main",
    );
    store
        .connection()
        .execute(
            "UPDATE memory_evidence SET source_state = 'ambiguous', event_id = NULL WHERE version_id = ?1",
            params![v_am.as_str()],
        )
        .unwrap();

    // 5. Unmatched -> event_id=None, in_session=false, ordinal=None, placement=Some((ev-m-1, 1)).
    let (m_unmatched, v_un, _) = make_mem(
        &mut store,
        "unmatched",
        Some("Never said."),
        2_900,
        "s-main",
    );
    store
        .connection()
        .execute(
            "UPDATE memory_evidence SET source_state = 'unmatched', event_id = NULL WHERE version_id = ?1",
            params![v_un.as_str()],
        )
        .unwrap();

    // 6. Pending (unverified) -> event_id=None, in_session=false, ordinal=None, placement=Some((ev-m-1, 1)).
    let (m_pending, _, _) = make_mem(
        &mut store,
        "pending-ev",
        Some("Waiting verification."),
        3_000,
        "s-main",
    );

    // 7. Purged -> event_id=None, quote=None, in_session=false, ordinal=None, placement=Some((ev-m-1, 1)).
    let (m_purged, v_pu, _) = make_mem(
        &mut store,
        "purged-ev",
        Some("Was purged."),
        3_100,
        "s-main",
    );
    store
        .connection()
        .execute(
            "UPDATE memory_evidence
             SET source_state = 'purged', event_id = NULL, quote = NULL,
                 evidence_stamp = NULL, span_start = NULL, span_end = NULL,
                 denial_reasons = NULL, gate_version = NULL, stale_reviewed_at = NULL
             WHERE version_id = ?1",
            params![v_pu.as_str()],
        )
        .unwrap();

    // 8. Submitted BEFORE any event occurred_at (t=500 < 1000) -> placement=None!
    let (m_early, _, _) = make_mem(&mut store, "before-first-ev", None, 500, "s-main");

    // 9. Session whose events all have occurred_at = NULL -> placement=None!
    let (m_no_ts, _, _) = make_mem(
        &mut store,
        "no-ts-session",
        Some("Some quote."),
        2_000,
        "s-no-ts",
    );

    let SessionMemoriesOutcome::Found(page) = store
        .session_memories(
            &HumanSessionMemoriesRequest {
                session_id: SessionId::from_raw("sess-main"),
                limit: Some(100),
                cursor: None,
            },
            5_000,
        )
        .unwrap()
    else {
        panic!("expected found");
    };
    let by_mid: HashMap<_, _> = page
        .items
        .iter()
        .map(|it| (it.memory.memory_id.clone(), it))
        .collect();

    // 1. matched in session
    let item_matched_in = by_mid[&m_matched_in];
    assert_eq!(
        item_matched_in.evidence[0].evidence.source_state,
        SourceState::Matched
    );
    assert!(item_matched_in.evidence[0].in_session);
    assert_eq!(item_matched_in.evidence[0].ordinal, Some(0));
    assert_eq!(item_matched_in.placement, None);

    // 2. matched in other session
    let item_matched_out = by_mid[&m_matched_out];
    assert_eq!(
        item_matched_out.evidence[0].evidence.source_state,
        SourceState::Matched
    );
    assert!(!item_matched_out.evidence[0].in_session);
    assert_eq!(item_matched_out.evidence[0].ordinal, None);
    assert_eq!(
        item_matched_out
            .placement
            .as_ref()
            .map(|p| (p.event_id.as_str(), p.ordinal)),
        Some(("ev-m-1", 1))
    );

    // 3. stale in session (NOT treated as matched -> still gets placement!)
    let it_st = by_mid[&m_stale];
    assert_eq!(it_st.evidence[0].evidence.source_state, SourceState::Stale);
    assert!(it_st.evidence[0].in_session);
    assert_eq!(it_st.evidence[0].ordinal, Some(1));
    assert_eq!(
        it_st
            .placement
            .as_ref()
            .map(|p| (p.event_id.as_str(), p.ordinal)),
        Some(("ev-m-1", 1))
    );

    // 4-7. ambiguous / unmatched / pending / purged: NEVER fabricate event attribution (`event_id=None`, `in_session=false`).
    for (mid, expected_state) in [
        (&m_ambig, SourceState::Ambiguous),
        (&m_unmatched, SourceState::Unmatched),
        (&m_pending, SourceState::Pending),
        (&m_purged, SourceState::Purged),
    ] {
        let it = by_mid[mid];
        assert_eq!(it.evidence.len(), 1);
        assert_eq!(it.evidence[0].evidence.source_state, expected_state);
        assert_eq!(it.evidence[0].evidence.event_id, None);
        assert!(!it.evidence[0].in_session);
        assert_eq!(it.evidence[0].ordinal, None);
        // Note: ev-m-2 has occurred_at=NULL and ev-m-3 has occurred_at=4000 > recorded_at, so ev-m-1 (2000) is chosen!
        assert_eq!(
            it.placement
                .as_ref()
                .map(|p| (p.event_id.as_str(), p.ordinal)),
            Some(("ev-m-1", 1))
        );
    }

    // 8. Early memory before any event -> placement=None.
    let it_early = by_mid[&m_early];
    assert_eq!(it_early.evidence.len(), 0);
    assert_eq!(it_early.placement, None);

    // 9. Untimestamped session -> placement=None.
    let SessionMemoriesOutcome::Found(nt_page) = store
        .session_memories(
            &HumanSessionMemoriesRequest {
                session_id: SessionId::from_raw("sess-no-ts"),
                limit: Some(10),
                cursor: None,
            },
            5_000,
        )
        .unwrap()
    else {
        panic!("expected found");
    };
    assert_eq!(nt_page.items.len(), 1);
    assert_eq!(nt_page.items[0].memory.memory_id, m_no_ts);
    assert_eq!(nt_page.items[0].placement, None);
}

#[test]
fn d2_explain_query_plan_never_scans_events_table() {
    let mut store = TruthStore::open_in_memory().unwrap();
    insert_project(&store, "p1");
    for s in 0..30 {
        let sid = format!("s-{s:02}");
        seed_session(
            &store,
            &sid,
            "claude_code",
            &format!("nat-{s:02}"),
            Some("p1"),
            None,
            Some("T"),
            Some(1_000 + s),
            Some(2_000 + s),
        );
        for e in 0..10 {
            seed_event_in_session(
                &store,
                &sid,
                &format!("ev-{s:02}-{e:02}"),
                "claude_code",
                e,
                TranscriptRole::User,
                AuthorKind::Human,
                "Some conversation message text.",
                Some(1_000 + s * 10 + e),
                false,
            );
        }
    }
    let (mid, vid, _) = unwrap_written(
        store
            .remember(&base_project_req("p1", "QP", "Body"), 3_000)
            .unwrap(),
    );
    let _ = store.apply_evidence_verification(
        &ApplyEvidenceVerificationRequest {
            version_id: vid.clone(),
            ord: 0,
            outcome: EvidenceMatchInput::Matched {
                event_id: EventId::from_raw("ev-00-00"),
            },
        },
        3_050,
    );
    let _ = mid;

    let txt = |s: &str| rusqlite::types::Value::Text(s.to_string());
    let num = |n: i64| rusqlite::types::Value::Integer(n);
    let queries: [(&str, &str, Vec<rusqlite::types::Value>); 26] = [
        ("SESSION_BY_ID_SQL", SESSION_BY_ID_SQL, vec![txt("s-00")]),
        (
            "SESSIONS_BY_PROJECT_SQL",
            SESSIONS_BY_PROJECT_SQL,
            vec![txt("p1")],
        ),
        ("SESSIONS_GLOBAL_SQL", SESSIONS_GLOBAL_SQL, vec![]),
        (
            "SESSION_DIRECT_CHILD_COUNT_SQL",
            SESSION_DIRECT_CHILD_COUNT_SQL,
            vec![txt("s-00")],
        ),
        (
            "SESSION_EVENT_COUNTS_SQL",
            SESSION_EVENT_COUNTS_SQL,
            vec![txt("s-00")],
        ),
        (
            "SESSION_FIRST_HUMAN_TEXT_SQL",
            SESSION_FIRST_HUMAN_TEXT_SQL,
            vec![txt("s-00")],
        ),
        (
            "SESSION_BELONGING_VERSIONS_SUBMITTED_SQL",
            SESSION_BELONGING_VERSIONS_SUBMITTED_SQL,
            vec![txt("claude_code"), txt("nat-00")],
        ),
        (
            "SESSION_BELONGING_VERSIONS_EVIDENCE_SQL",
            SESSION_BELONGING_VERSIONS_EVIDENCE_SQL,
            vec![txt("s-00")],
        ),
        (
            "SESSION_EVENT_SINGLE_SQL",
            SESSION_EVENT_SINGLE_SQL,
            vec![txt("s-00"), txt("ev-00-00")],
        ),
        (
            "SESSION_EVENTS_START_ALL_SQL",
            SESSION_EVENTS_START_ALL_SQL,
            vec![txt("s-00"), num(50)],
        ),
        (
            "SESSION_EVENTS_START_HUMAN_SQL",
            SESSION_EVENTS_START_HUMAN_SQL,
            vec![txt("s-00"), num(50)],
        ),
        (
            "SESSION_EVENTS_END_ALL_SQL",
            SESSION_EVENTS_END_ALL_SQL,
            vec![txt("s-00"), num(50)],
        ),
        (
            "SESSION_EVENTS_END_HUMAN_SQL",
            SESSION_EVENTS_END_HUMAN_SQL,
            vec![txt("s-00"), num(50)],
        ),
        (
            "SESSION_EVENTS_AFTER_ALL_SQL",
            SESSION_EVENTS_AFTER_ALL_SQL,
            vec![txt("s-00"), num(5), txt("ev-00-05"), num(50)],
        ),
        (
            "SESSION_EVENTS_AFTER_HUMAN_SQL",
            SESSION_EVENTS_AFTER_HUMAN_SQL,
            vec![txt("s-00"), num(5), txt("ev-00-05"), num(50)],
        ),
        (
            "SESSION_EVENTS_BEFORE_ALL_SQL",
            SESSION_EVENTS_BEFORE_ALL_SQL,
            vec![txt("s-00"), num(5), txt("ev-00-05"), num(50)],
        ),
        (
            "SESSION_EVENTS_BEFORE_HUMAN_SQL",
            SESSION_EVENTS_BEFORE_HUMAN_SQL,
            vec![txt("s-00"), num(5), txt("ev-00-05"), num(50)],
        ),
        (
            "SESSION_EVENTS_EXISTS_BEFORE_ALL_SQL",
            SESSION_EVENTS_EXISTS_BEFORE_ALL_SQL,
            vec![txt("s-00"), num(5), txt("ev-00-05")],
        ),
        (
            "SESSION_EVENTS_EXISTS_BEFORE_HUMAN_SQL",
            SESSION_EVENTS_EXISTS_BEFORE_HUMAN_SQL,
            vec![txt("s-00"), num(5), txt("ev-00-05")],
        ),
        (
            "SESSION_EVENTS_EXISTS_AFTER_ALL_SQL",
            SESSION_EVENTS_EXISTS_AFTER_ALL_SQL,
            vec![txt("s-00"), num(5), txt("ev-00-05")],
        ),
        (
            "SESSION_EVENTS_EXISTS_AFTER_HUMAN_SQL",
            SESSION_EVENTS_EXISTS_AFTER_HUMAN_SQL,
            vec![txt("s-00"), num(5), txt("ev-00-05")],
        ),
        (
            "SESSION_MEMORY_HEADER_SQL",
            SESSION_MEMORY_HEADER_SQL,
            vec![txt("m-1")],
        ),
        (
            "SESSION_MEMORY_ROW_SQL",
            SESSION_MEMORY_ROW_SQL,
            vec![txt("m-1"), txt("v-1")],
        ),
        (
            "SESSION_EVENT_ORDINAL_SQL",
            SESSION_EVENT_ORDINAL_SQL,
            vec![txt("s-00"), txt("ev-00-00")],
        ),
        (
            "SESSION_MEMORY_PLACEMENT_SQL",
            SESSION_MEMORY_PLACEMENT_SQL,
            vec![txt("s-00"), num(5_000)],
        ),
        (
            "VERSION_BODY_SQL",
            VERSION_BODY_SQL,
            vec![txt("m-1"), txt("v-1")],
        ),
    ];

    let check_plan = |name: &str, sql: &str, values: &[rusqlite::types::Value]| {
        let plan_sql = format!("EXPLAIN QUERY PLAN {sql}");
        let mut stmt = store.connection().prepare(&plan_sql).unwrap();
        let refs: Vec<&dyn rusqlite::ToSql> =
            values.iter().map(|v| v as &dyn rusqlite::ToSql).collect();
        let details: Vec<String> = stmt
            .query_map(refs.as_slice(), |r| r.get::<_, String>(3))
            .unwrap()
            .map(Result::unwrap)
            .collect();
        assert!(!details.is_empty(), "{name}: empty plan");
        for line in &details {
            let is_bare_scan = line.starts_with("SCAN ")
                && !line.contains("USING INDEX")
                && !line.contains("USING COVERING INDEX");
            assert!(
                !is_bare_scan,
                "{name}: unexpected full-table scan in EXPLAIN QUERY PLAN:\n  {details:?}"
            );
            assert!(
                !line.contains("SCAN events") && !line.contains("SCAN e "),
                "{name}: must never full-scan events table:\n  {details:?}"
            );
        }
    };

    for (name, sql, vals) in &queries {
        check_plan(name, sql, vals);
    }
}

/// Release-mode performance benchmark required by §13.5:
/// 2,000 sessions, 50,000 events, 500 memories; each of:
/// - `list_sessions` first page
/// - `session_events` page
/// - `session_memories` page
///
/// Must finish in `< 100 ms` in `--release`.
#[test]
#[ignore = "release-mode performance benchmark (§13.5); run with `cargo test --release -p siltbed-store d2_perf -- --ignored --nocapture`"]
fn d2_perf_2000_sessions_50k_events_500_memories_under_100ms() {
    let tmp = tempfile::Builder::new()
        .prefix("sbd2p")
        .tempdir_in("/tmp")
        .unwrap();
    let db_path = tmp.path().join("store.db");
    let mut store = TruthStore::open(&db_path).unwrap();

    // Seed 5 projects, 2,000 sessions (mix of titled/untitled & parent/child), 50,000 events, 500 memories.
    {
        let conn = store.connection();
        conn.execute_batch("BEGIN IMMEDIATE").unwrap();
        for p in 0..5 {
            conn.execute(
                "INSERT INTO projects(id, name, kind, no_egress, allow_l1_sync, created_at)
                 VALUES (?1, ?2, 'repo', 0, 0, 1000)",
                params![format!("proj-{p}"), format!("Project {p}")],
            )
            .unwrap();
        }

        let providers = ["claude_code", "codex", "antigravity"];
        let mut sess_stmt = conn
            .prepare(
                "INSERT INTO sessions(
                    id, provider, native_session_id, project_id, parent_session_id,
                    title, started_at, last_event_at
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            )
            .unwrap();
        let mut ev_stmt = conn
            .prepare(
                "INSERT INTO events(
                    id, provider, dedupe_key, role, author_kind, author_basis,
                    origin_kind, text, quoted_spans, vendor_meta,
                    content_hash, occurred_at, recorded_at
                 ) VALUES (
                    ?1, ?2, ?3, ?4, ?5, 'direct',
                    'direct', ?6, '[]', '{}',
                    ?7, ?8, ?9
                 )",
            )
            .unwrap();
        let mut se_stmt = conn
            .prepare(
                "INSERT INTO session_events(
                    session_id, event_id, ordinal, inherited,
                    parser_version, author_rule_version, redactor_version
                 ) VALUES (?1, ?2, ?3, 0, 1, 1, 2)",
            )
            .unwrap();

        let dummy_hash = vec![0xABu8; 32];
        let body_text = "This is a synthetic realistic conversation message body with technical context and code references for benchmark measurement. ".repeat(3);

        for s in 0..2_000usize {
            let sid = format!("sess-{s:04}");
            let provider_name = providers[s % 3];
            let nat = format!("nat-{s:04}");
            let project_name = format!("proj-{}", s % 5);
            let parent = if s > 0 && s % 20 == 0 {
                Some(format!("sess-{:04}", s - 1))
            } else {
                None
            };
            // Half untitled so `first_human` fallback is exercised realistically on page 1!
            let title = if s % 2 == 0 {
                Some(format!("Session Title {s}"))
            } else {
                None
            };
            let base_ts = 1_700_000_000_000_i64 + i64::try_from(s).unwrap() * 60_000;
            sess_stmt
                .execute(params![
                    sid,
                    provider_name,
                    nat,
                    project_name,
                    parent,
                    title,
                    base_ts,
                    base_ts + 24_000,
                ])
                .unwrap();

            for e in 0..25usize {
                let eid = format!("ev-{s:04}-{e:02}");
                let (role, author) = if e % 2 == 0 {
                    ("user", "human")
                } else {
                    ("assistant", "agent")
                };
                let e_i64 = i64::try_from(e).unwrap();
                let ts = base_ts + e_i64 * 1_000;
                ev_stmt
                    .execute(params![
                        eid,
                        provider_name,
                        format!("dk-{eid}"),
                        role,
                        author,
                        body_text,
                        dummy_hash,
                        ts,
                        ts,
                    ])
                    .unwrap();
                se_stmt.execute(params![sid, eid, e_i64]).unwrap();
            }
        }
        conn.execute_batch("COMMIT").unwrap();
    }

    // Seed 500 memories spread across the newest sessions (including 25 memories on sess-1999).
    let providers = ["claude_code", "codex", "antigravity"];
    for m in 0..500usize {
        let target_s = if m < 25 { 1_999 } else { 1_999 - (m % 200) };
        let provider_name = providers[target_s % 3];
        let project_name = format!("proj-{}", target_s % 5);
        let mut req = base_project_req(
            &project_name,
            &format!("Perf Memory {m}"),
            &format!("Detailed body for perf memory {m} with enough content to be realistic."),
        );
        req.provider = Some(provider_name.into());
        req.native_session_id = Some(format!("nat-{target_s:04}"));
        if m % 2 == 0 {
            req.quote = Some("synthetic realistic conversation message".into());
        }
        let ts = 1_700_000_000_000_i64
            + i64::try_from(target_s).unwrap() * 60_000
            + 15_000
            + i64::try_from(m).unwrap();
        let (mid, vid, _) = unwrap_written(store.remember(&req, ts).unwrap());
        if m % 3 == 0 {
            approve_head(&mut store, &mid, &vid, ts + 10);
        }
        if m % 4 == 0 {
            let _ = store.apply_evidence_verification(
                &ApplyEvidenceVerificationRequest {
                    version_id: vid,
                    ord: 0,
                    outcome: EvidenceMatchInput::Matched {
                        event_id: EventId::from_raw(format!("ev-{target_s:04}-02")),
                    },
                },
                ts + 20,
            );
        }
    }

    // Warm SQLite page cache once, then measure median of 5 runs and worst of 5 runs.
    let mut list_times = Vec::new();
    let mut events_times = Vec::new();
    let mut mems_times = Vec::new();

    for _ in 0..5 {
        let t0 = Instant::now();
        let listed = store
            .list_sessions(&HumanSessionsRequest::default())
            .unwrap();
        let dt_list = t0.elapsed();
        assert_eq!(listed.items.len(), 100);
        list_times.push(dt_list);

        let t1 = Instant::now();
        let evs = store
            .session_events(&HumanSessionEventsRequest {
                session_id: SessionId::from_raw("sess-1999"),
                position: SessionEventsPosition::Around {
                    event_id: EventId::from_raw("ev-1999-12"),
                },
                only_human: false,
                limit: Some(50),
            })
            .unwrap();
        let dt_evs = t1.elapsed();
        assert!(matches!(evs, SessionEventsOutcome::Found(p) if p.items.len() == 25));
        events_times.push(dt_evs);

        let t2 = Instant::now();
        let mems = store
            .session_memories(
                &HumanSessionMemoriesRequest {
                    session_id: SessionId::from_raw("sess-1999"),
                    limit: Some(100),
                    cursor: None,
                },
                1_800_000_000_000,
            )
            .unwrap();
        let dt_mems = t2.elapsed();
        assert!(matches!(mems, SessionMemoriesOutcome::Found(p) if p.total >= 25));
        mems_times.push(dt_mems);
    }

    let fmt_ms = |d: std::time::Duration| d.as_secs_f64() * 1000.0;
    list_times.sort();
    events_times.sort();
    mems_times.sort();

    println!(
        "D2 PERF (2000 sessions, 50000 events, 500 memories):\n  \
         list_sessions(page1, 100): median={:.2} ms, max={:.2} ms\n  \
         session_events(around, 50): median={:.2} ms, max={:.2} ms\n  \
         session_memories(page1, 100): median={:.2} ms, max={:.2} ms",
        fmt_ms(list_times[2]),
        fmt_ms(*list_times.last().unwrap()),
        fmt_ms(events_times[2]),
        fmt_ms(*events_times.last().unwrap()),
        fmt_ms(mems_times[2]),
        fmt_ms(*mems_times.last().unwrap()),
    );

    assert!(
        list_times[2].as_millis() < 100,
        "list_sessions median {:.2} ms exceeded 100 ms",
        fmt_ms(list_times[2])
    );
    assert!(
        events_times[2].as_millis() < 100,
        "session_events median {:.2} ms exceeded 100 ms",
        fmt_ms(events_times[2])
    );
    assert!(
        mems_times[2].as_millis() < 100,
        "session_memories median {:.2} ms exceeded 100 ms",
        fmt_ms(mems_times[2])
    );
}

#[allow(clippy::too_many_arguments)]
fn seed_event_with_spans(
    store: &TruthStore,
    session_id: &str,
    event_id: &str,
    provider: &str,
    ordinal: i64,
    role: TranscriptRole,
    author_kind: AuthorKind,
    text: &str,
    quoted_spans: &[siltbed_core::model::QuotedSpan],
    t3_quoted_spans: &[siltbed_core::model::QuotedSpan],
    occurred_at: Option<i64>,
) {
    let conn = store.connection();
    let hash = sha256_bytes(text);
    let q_json = serde_json::to_string(quoted_spans).unwrap();
    let t3_json = serde_json::to_string(t3_quoted_spans).unwrap();
    conn.execute(
        "INSERT OR IGNORE INTO events(
            id, provider, dedupe_key, role, author_kind, author_basis,
            origin_kind, text, quoted_spans, t3_quoted_spans, vendor_meta,
            content_hash, occurred_at, recorded_at
         ) VALUES (
            ?1, ?2, ?3, ?4, ?5, 'direct',
            'direct', ?6, ?7, ?8, '{}',
            ?9, ?10, 1000
         )",
        params![
            event_id,
            provider,
            format!("dk-{event_id}"),
            role.as_str(),
            author_kind.as_str(),
            text,
            q_json,
            t3_json,
            hash,
            occurred_at,
        ],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO session_events(
            session_id, event_id, ordinal, inherited,
            parser_version, author_rule_version, redactor_version
         ) VALUES (?1, ?2, ?3, 0, 1, 1, 2)",
        params![session_id, event_id, ordinal],
    )
    .unwrap();
}

#[test]
fn session_events_own_words_t3_6000_prefix_and_role_author_filter() {
    use siltbed_core::model::QuotedSpan;
    use siltbed_core::own_words::{AddedKind, OwnWords, OwnWordsPart};

    let store = TruthStore::open_in_memory().unwrap();
    seed_session(
        &store,
        "s-ow",
        "claude_code",
        "nat-ow",
        None,
        None,
        Some("own_words 测试"),
        Some(1_000),
        Some(9_000),
    );

    let t3_prefix = "T".repeat(6_000);
    let user_tail = "请把导出的报表固定为 UTF-8，不带 BOM。";
    let full_human = format!("{t3_prefix}\n{user_tail}");
    seed_event_with_spans(
        &store,
        "s-ow",
        "ev-human-6k",
        "claude_code",
        0,
        TranscriptRole::User,
        AuthorKind::Human,
        &full_human,
        &[],
        &[QuotedSpan::new(0, 6_000)],
        Some(1_000),
    );

    let agent_user_raw = "<t3_code_instructions>agent rules</t3_code_instructions>\n请执行集成测试";
    seed_event_with_spans(
        &store,
        "s-ow",
        "ev-agent-user",
        "claude_code",
        1,
        TranscriptRole::User,
        AuthorKind::Agent,
        agent_user_raw,
        &[],
        &[QuotedSpan::new(
            0,
            "<t3_code_instructions>agent rules</t3_code_instructions>"
                .chars()
                .count(),
        )],
        Some(2_000),
    );

    let unknown_user_raw = "<t3_code_instructions>fallback rules</t3_code_instructions>\n<user_request>\n未知作者的正文\n</user_request><runtime_info>x</runtime_info>";
    seed_event_with_spans(
        &store,
        "s-ow",
        "ev-unknown-user",
        "claude_code",
        2,
        TranscriptRole::User,
        AuthorKind::Unknown,
        unknown_user_raw,
        &[],
        &[],
        Some(3_000),
    );

    // Non-user / harness / compaction / assistant events MUST have own_words = None even with spans.
    let quoted_sample = "<pasted_content>x</pasted_content> body";
    let q_span = [QuotedSpan::new(
        0,
        "<pasted_content>x</pasted_content>".chars().count(),
    )];
    seed_event_with_spans(
        &store,
        "s-ow",
        "ev-assistant",
        "claude_code",
        3,
        TranscriptRole::Assistant,
        AuthorKind::Agent,
        quoted_sample,
        &q_span,
        &[],
        Some(4_000),
    );
    seed_event_with_spans(
        &store,
        "s-ow",
        "ev-harness",
        "claude_code",
        4,
        TranscriptRole::User,
        AuthorKind::Harness,
        quoted_sample,
        &q_span,
        &[],
        Some(5_000),
    );
    seed_event_with_spans(
        &store,
        "s-ow",
        "ev-compaction",
        "claude_code",
        5,
        TranscriptRole::User,
        AuthorKind::Compaction,
        quoted_sample,
        &q_span,
        &[],
        Some(6_000),
    );
    seed_event_with_spans(
        &store,
        "s-ow",
        "ev-system",
        "claude_code",
        6,
        TranscriptRole::System,
        AuthorKind::Human,
        quoted_sample,
        &q_span,
        &[],
        Some(7_000),
    );

    let SessionEventsOutcome::Found(page) = store
        .session_events(&HumanSessionEventsRequest {
            session_id: SessionId::from_raw("s-ow"),
            position: SessionEventsPosition::Start,
            only_human: false,
            limit: Some(50),
        })
        .unwrap()
    else {
        panic!("expected Found");
    };
    assert_eq!(page.items.len(), 7);

    // 1. Human with 6000-char T3 prefix: `text` stays first 4000 chars, `own_words` already has user_tail!
    let ev0 = &page.items[0];
    assert_eq!(ev0.text.chars().count(), MAX_SESSION_EVENT_CHARS);
    assert_eq!(ev0.text_from, 0);
    assert_eq!(ev0.total_chars, full_human.chars().count());
    assert_eq!(
        ev0.own_words,
        Some(OwnWords {
            parts: vec![
                OwnWordsPart::Added {
                    kind: AddedKind::T3,
                    chars: 6_000,
                },
                OwnWordsPart::Text {
                    text: user_tail.to_string(),
                    char_start: Some(6_001),
                    char_end: Some(6_001 + user_tail.chars().count()),
                },
            ],
            truncated: false,
        })
    );

    // 2. role=user, author=agent gets own_words.
    assert!(page.items[1].own_words.is_some());
    // 3. role=user, author=unknown gets fallback own_words while author_kind stays Unknown.
    assert_eq!(page.items[2].author_kind, AuthorKind::Unknown);
    let unk_ow = page.items[2]
        .own_words
        .as_ref()
        .expect("unknown fallback own_words");
    assert!(unk_ow.parts.iter().any(|p| matches!(
        p,
        OwnWordsPart::Text { text, char_start: Some(_), char_end: Some(_) } if text == "未知作者的正文"
    )));

    // 4..7. assistant, harness, compaction, system MUST stay None.
    for ev in &page.items[3..] {
        assert_eq!(
            ev.own_words,
            None,
            "event {} ({:?}/{:?}) must not compute own_words",
            ev.event_id.as_str(),
            ev.role,
            ev.author_kind
        );
    }

    // `open_events` EventText remains unchanged.
    let OpenEventsOutcome::Found(win) = store
        .open_events(&OpenEventsRequest {
            event_id: EventId::from_raw("ev-human-6k"),
            session_id: Some(SessionId::from_raw("s-ow")),
            before: 0,
            after: 0,
            text_from: 0,
        })
        .unwrap()
    else {
        panic!("expected open_events Found");
    };
    assert_eq!(win.event.total_chars, full_human.chars().count());
    assert_eq!(win.event.text, full_human);
}

#[test]
fn session_events_page_budget_counts_own_words() {
    use siltbed_core::model::QuotedSpan;

    let store = TruthStore::open_in_memory().unwrap();
    seed_session(
        &store,
        "s-ow-budget",
        "claude_code",
        "nat-ow-budget",
        None,
        None,
        Some("budget"),
        Some(1_000),
        Some(5_000),
    );

    let prefix = "A".repeat(4_500);
    let user_part = "中".repeat(3_000); // ~9 KB UTF-8 inside own_words
    let full = format!("{prefix}{user_part}");
    for i in 0..6i64 {
        seed_event_with_spans(
            &store,
            "s-ow-budget",
            &format!("ev-b-{i}"),
            "claude_code",
            i,
            TranscriptRole::User,
            AuthorKind::Human,
            &full,
            &[],
            &[QuotedSpan::new(0, 4_500)],
            Some(1_000 + i * 100),
        );
    }

    // Tight budget (~25 KiB) that fits ~1 event (text 4KB + own_words 9KB ≈ 13.5KB each),
    // verifying `own_words` serialized size is enforced by the page byte cap.
    let budget = 25_000usize;
    let out = store
        .session_events_with_page_bytes(
            &HumanSessionEventsRequest {
                session_id: SessionId::from_raw("s-ow-budget"),
                position: SessionEventsPosition::Start,
                only_human: false,
                limit: Some(50),
            },
            budget,
        )
        .unwrap();
    let encoded_len = serde_json::to_vec(&out).unwrap().len();
    assert!(
        encoded_len <= budget,
        "encoded response {encoded_len} exceeded budget {budget}"
    );
    let SessionEventsOutcome::Found(page) = out else {
        panic!("expected Found");
    };
    // Without `own_words`, 5 items (~4.2 KiB each) would fit in 25 KiB; with `own_words`
    // (~9 KiB UTF-8 each -> ~13.5 KiB total per item), only 1 item fits.
    assert_eq!(page.items.len(), 1);
    assert!(page.items[0].own_words.is_some());
    assert!(page.has_after);
}

#[test]
fn session_title_uses_own_words_skips_only_added_and_handles_commands_and_4000_plus() {
    use siltbed_core::model::QuotedSpan;

    let store = TruthStore::open_in_memory().unwrap();

    // 1. T3 6000-char prefix -> title comes from user's own words.
    seed_session(
        &store,
        "s-t1",
        "claude_code",
        "nt1",
        None,
        None,
        None,
        Some(100),
        Some(100),
    );
    let raw1 = format!("{}修复登录超时的问题", "X".repeat(6_000));
    seed_event_with_spans(
        &store,
        "s-t1",
        "ev-t1-0",
        "claude_code",
        0,
        TranscriptRole::User,
        AuthorKind::Human,
        &raw1,
        &[],
        &[QuotedSpan::new(0, 6_000)],
        Some(100),
    );

    // 2. First message only pasted, second message normal -> skips first, uses second!
    seed_session(
        &store,
        "s-t2",
        "claude_code",
        "nt2",
        None,
        None,
        None,
        Some(200),
        Some(200),
    );
    let pasted_only = "<pasted_content>第一条全是粘贴日志</pasted_content>";
    seed_event_with_spans(
        &store,
        "s-t2",
        "ev-t2-0",
        "claude_code",
        0,
        TranscriptRole::User,
        AuthorKind::Human,
        pasted_only,
        &[QuotedSpan::new(0, pasted_only.chars().count())],
        &[],
        Some(200),
    );
    seed_event_with_spans(
        &store,
        "s-t2",
        "ev-t2-1",
        "claude_code",
        1,
        TranscriptRole::User,
        AuthorKind::Human,
        "帮我分析上面的报错",
        &[],
        &[],
        Some(201),
    );

    // 3. ALL messages only pasted/tool -> falls back to first message's raw text.
    seed_session(
        &store,
        "s-t3",
        "claude_code",
        "nt3",
        None,
        None,
        None,
        Some(300),
        Some(300),
    );
    let only1 = "<pasted_content>第一条原始粘贴</pasted_content>";
    let only2 = "<system-reminder>第二条工具提示</system-reminder>";
    seed_event_with_spans(
        &store,
        "s-t3",
        "ev-t3-0",
        "claude_code",
        0,
        TranscriptRole::User,
        AuthorKind::Human,
        only1,
        &[QuotedSpan::new(0, only1.chars().count())],
        &[],
        Some(300),
    );
    seed_event_with_spans(
        &store,
        "s-t3",
        "ev-t3-1",
        "claude_code",
        1,
        TranscriptRole::User,
        AuthorKind::Human,
        only2,
        &[QuotedSpan::new(0, only2.chars().count())],
        &[],
        Some(301),
    );

    // 4. First message is a slash command -> uses command name + args (NOT skipped).
    seed_session(
        &store,
        "s-t4",
        "claude_code",
        "nt4",
        None,
        None,
        None,
        Some(400),
        Some(400),
    );
    let cmd = "<command-name>/review</command-name><command-args>pr 88</command-args>";
    seed_event_with_spans(
        &store,
        "s-t4",
        "ev-t4-0",
        "claude_code",
        0,
        TranscriptRole::User,
        AuthorKind::Human,
        cmd,
        &[QuotedSpan::new(0, cmd.chars().count())],
        &[],
        Some(400),
    );

    // 5. Title not affected by 4,000-char own_words truncation cap.
    seed_session(
        &store,
        "s-t5",
        "claude_code",
        "nt5",
        None,
        None,
        None,
        Some(500),
        Some(500),
    );
    let spaced = format!(
        "{}开头{}结尾",
        "Z".repeat(500),
        " ".repeat(MAX_SESSION_EVENT_CHARS + 20)
    );
    seed_event_with_spans(
        &store,
        "s-t5",
        "ev-t5-0",
        "claude_code",
        0,
        TranscriptRole::User,
        AuthorKind::Human,
        &spaced,
        &[],
        &[QuotedSpan::new(0, 500)],
        Some(500),
    );

    let res = store
        .list_sessions(&HumanSessionsRequest {
            session_ids: Some(vec![
                SessionId::from_raw("s-t1"),
                SessionId::from_raw("s-t2"),
                SessionId::from_raw("s-t3"),
                SessionId::from_raw("s-t4"),
                SessionId::from_raw("s-t5"),
            ]),
            ..Default::default()
        })
        .unwrap();
    assert_eq!(res.items.len(), 5);
    assert_eq!(res.items[0].title.as_deref(), Some("修复登录超时的问题"));
    assert_eq!(res.items[0].title_source, SessionTitleSource::FirstHuman);
    assert_eq!(res.items[1].title.as_deref(), Some("帮我分析上面的报错"));
    assert_eq!(res.items[1].title_source, SessionTitleSource::FirstHuman);
    assert_eq!(res.items[2].title.as_deref(), Some(only1));
    assert_eq!(res.items[2].title_source, SessionTitleSource::FirstHuman);
    assert_eq!(res.items[3].title.as_deref(), Some("/review pr 88"));
    assert_eq!(res.items[3].title_source, SessionTitleSource::FirstHuman);
    assert_eq!(res.items[4].title.as_deref(), Some("开头 结尾"));
    assert_eq!(res.items[4].title_source, SessionTitleSource::FirstHuman);
}

#[test]
fn session_event_item_deserializes_legacy_json_without_own_words() {
    let legacy = serde_json::json!({
        "event_id": "ev-legacy",
        "ordinal": 3,
        "role": "user",
        "author_kind": "human",
        "occurred_at": 1_700_000_000_000_i64,
        "text": "旧守护进程返回的消息",
        "text_from": 0,
        "total_chars": 10,
        "inherited": false
    });
    let parsed: siltbed_core::api::human::SessionEventItem =
        serde_json::from_value(legacy).expect("legacy JSON without own_words must deserialize");
    assert_eq!(parsed.own_words, None);
    assert_eq!(parsed.text, "旧守护进程返回的消息");
}
