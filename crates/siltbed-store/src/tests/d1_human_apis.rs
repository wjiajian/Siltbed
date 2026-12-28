//! Store-level acceptance tests for Phase 3 D1 (§11.1, §11.4):
//! - `list_memories`: 5-state classification (including effective+proposed, effective+dismissed,
//!   archived+superseded precedence), project filtering, limit clamping, `active_now` parity with
//!   `page`, `approved_at`, excerpt / `body_chars`, keyset pagination without gaps/dupes, mid-page
//!   mutation, >1 MiB page splitting, >1 MiB single item, immediate disappearance after `purge`.
//! - `memory_history`: `not_found`, no session, un-ingested session, purged session, events without
//!   `occurred_at` or after `recorded_at`, version ordering & 50 cap, action ordering by `seq` &
//!   100 cap, `propose_archive` actor without guessed provider.
//! - `edit_memory`: new `human_approved` version + old version kept, zero-write rejections for every
//!   §11.1 case (pinned, archived, superseded, version conflict, purged, validation, duplicate),
//!   all 3 supersede choices (+ target changed / conflict), copied refs & validity window, secret
//!   redaction parity with `remember`.
//! - `list_pending_reviews`: `head_provider` and `head_native_session_id` populated accurately.

#![allow(clippy::too_many_lines)]

use std::collections::BTreeSet;

use rusqlite::params;
use siltbed_core::api::human::{
    HumanEditRequest, HumanMemoriesRequest, MemoryHistoryOutcome, MemoryListState,
    MemoryProjectFilter, MemoryReviewAction, MemoryReviewActor,
};
use siltbed_core::api::limits::{
    MAX_MEMORY_EXCERPT_CHARS, MAX_MEMORY_HISTORY_ACTIONS, MAX_MEMORY_HISTORY_VERSIONS,
    MEMORIES_PAGE_BYTES,
};
use siltbed_core::ids::{MemoryId, ProjectId, ReviewId, VersionId};
use siltbed_core::model::{
    AuthorKind, Category, DomainError, EffectiveBasis, HeadState, Lifecycle, MAX_BODY_BYTES,
    MAX_REASON_CHARS, MAX_TITLE_CHARS, RefKind, Scope, Stance, TranscriptRole,
};
use siltbed_core::page::{PageTarget, render_page_human};
use siltbed_core::trust::WriteActor;

use super::{
    EventSeed, approve_head, assert_zero_writes, base_project_req, capture_state, insert_project,
    insert_session_event, unwrap_written, version_content_hash,
};
use crate::{
    ArchiveOutcome, ArchiveRequest, DismissOutcome, ExpectedMemoryState, ExpectedSupersedeTarget,
    MemoryRefInput, PendingReviewFilter, PinOutcome, PurgeOutcome, PurgePlanOutcome, PurgeTarget,
    RememberOutcome, RememberRequest, RevokeOutcome, StoreError, SupersedeDecision, TruthStore,
    ValidationFailure,
};

type ValidationCheck = fn(&ValidationFailure) -> bool;

#[test]
fn memories_five_states_precedence_filters_fields_and_page_active_parity() {
    let mut store = TruthStore::open_in_memory().unwrap();
    insert_project(&store, "p1");
    insert_project(&store, "p2");

    // 1. Pure effective (project p1, pinned, human_approved at t=1100, body > 200 chars).
    let long_body = "中".repeat(250);
    let mut req_eff = base_project_req("p1", "Effective P1", &long_body);
    req_eff.topic_key = Some("topic/eff".into());
    req_eff.valid_from = Some(500);
    req_eff.valid_to = Some(5_000);
    req_eff.expires_at = Some(4_000);
    let (m_eff, v_eff, _) = unwrap_written(store.remember(&req_eff, 1_000).unwrap());
    approve_head(&mut store, &m_eff, &v_eff, 1_100);
    assert!(matches!(
        store.pin(&m_eff, None, 1_150).unwrap(),
        PinOutcome::Pinned { .. }
    ));

    // 2. Effective + pending update (project p1): appears in BOTH `effective` (v1) and `proposed` (v2).
    let (m_both, v_both_1, _) = unwrap_written(
        store
            .remember(&base_project_req("p1", "Both V1", "Body v1"), 2_000)
            .unwrap(),
    );
    approve_head(&mut store, &m_both, &v_both_1, 2_100);
    let mut upd_both = base_project_req("p1", "Both V2 pending", "Body v2");
    upd_both.memory_id = Some(m_both.clone());
    upd_both.expected_version = Some(v_both_1.clone());
    let (_, v_both_2, _) = unwrap_written(store.remember(&upd_both, 2_200).unwrap());

    // 3. Effective + dismissed update (project p1): appears ONLY in `effective` (v1, has_pending_update=false),
    //    NOT in `dismissed`, NOT in `proposed`!
    let (m_eff_dis, v_ed_1, _) = unwrap_written(
        store
            .remember(&base_project_req("p1", "EffDis V1", "Old effective"), 3_000)
            .unwrap(),
    );
    approve_head(&mut store, &m_eff_dis, &v_ed_1, 3_100);
    let mut upd_ed = base_project_req("p1", "EffDis V2 dismissed", "Rejected update");
    upd_ed.memory_id = Some(m_eff_dis.clone());
    upd_ed.expected_version = Some(v_ed_1.clone());
    let (_, v_ed_2, _) = unwrap_written(store.remember(&upd_ed, 3_200).unwrap());
    assert!(matches!(
        store.dismiss(&m_eff_dis, &v_ed_2, None, 3_300).unwrap(),
        DismissOutcome::Dismissed { .. }
    ));

    // 4. Pure proposed (global, no effective version).
    let mut req_prop = base_project_req("p1", "Global Proposed", "Pending global");
    req_prop.scope = Scope::Global;
    req_prop.project_id = None;
    let (m_prop, v_prop, _) = unwrap_written(store.remember(&req_prop, 4_000).unwrap());

    // 5. Pure dismissed (project p2, no effective version).
    let (m_dis, v_dis, _) = unwrap_written(
        store
            .remember(&base_project_req("p2", "Pure Dismissed", "No"), 5_000)
            .unwrap(),
    );
    assert!(matches!(
        store.dismiss(&m_dis, &v_dis, None, 5_100).unwrap(),
        DismissOutcome::Dismissed { .. }
    ));

    // 6. Superseded (not archived, has effective version -> lists effective version; also one without effective -> lists head).
    let (m_sup_eff, v_sup_eff, _) = unwrap_written(
        store
            .remember(&base_project_req("p1", "Superseded Eff", "Old rule"), 6_000)
            .unwrap(),
    );
    approve_head(&mut store, &m_sup_eff, &v_sup_eff, 6_050);
    let mut req_winner = base_project_req("p1", "Winner", "New rule");
    req_winner.actor = WriteActor::Human;
    req_winner.supersedes_memory_id = Some(m_sup_eff.clone());
    req_winner.supersede_decision = Some(SupersedeDecision::Apply {
        expected_target_effective_version: Some(v_sup_eff.clone()),
    });
    let (m_winner, _, _) = unwrap_written(store.remember(&req_winner, 6_100).unwrap());

    // Superseded WITHOUT effective version (agent supersede on unprotected target).
    let (m_sup_head, v_sup_head, _) = unwrap_written(
        store
            .remember(&base_project_req("p1", "Superseded Head", "Draft"), 6_200)
            .unwrap(),
    );
    let mut req_sup2 = base_project_req("p1", "Superseder 2", "Replaces draft");
    req_sup2.supersedes_memory_id = Some(m_sup_head.clone());
    let (m_sup2, _, _) = unwrap_written(store.remember(&req_sup2, 6_300).unwrap());

    // 7. Archived AND superseded (precedence: archived wins over superseded!).
    let (m_arch_sup, v_arch_sup, _) = unwrap_written(
        store
            .remember(&base_project_req("p1", "Arch+Sup", "Both flags"), 7_000)
            .unwrap(),
    );
    approve_head(&mut store, &m_arch_sup, &v_arch_sup, 7_050);
    let mut req_sup3 = base_project_req("p1", "Superseder 3", "Replaces arch+sup");
    req_sup3.actor = WriteActor::Human;
    req_sup3.supersedes_memory_id = Some(m_arch_sup.clone());
    req_sup3.supersede_decision = Some(SupersedeDecision::Apply {
        expected_target_effective_version: Some(v_arch_sup.clone()),
    });
    let (m_sup3, _, _) = unwrap_written(store.remember(&req_sup3, 7_100).unwrap());
    assert!(matches!(
        store
            .archive(
                &ArchiveRequest {
                    memory_id: m_arch_sup.clone(),
                    actor: WriteActor::Human,
                    expected_version: None,
                    reason: "archive superseded".into(),
                },
                7_200,
            )
            .unwrap(),
        ArchiveOutcome::Archived { .. }
    ));

    // 8. Archived without effective version (lists head version).
    let (m_arch_head, v_arch_head, _) = unwrap_written(
        store
            .remember(
                &base_project_req("p2", "Archived Draft", "Draft body"),
                8_000,
            )
            .unwrap(),
    );
    assert!(matches!(
        store
            .archive(
                &ArchiveRequest {
                    memory_id: m_arch_head.clone(),
                    actor: WriteActor::Human,
                    expected_version: None,
                    reason: "drop draft".into(),
                },
                8_100,
            )
            .unwrap(),
        ArchiveOutcome::Archived { .. }
    ));

    // Verify all 5 state buckets at now_ms = 2_000 (m_eff is active_now=true).
    let eff = store
        .list_memories(
            &HumanMemoriesRequest {
                state: MemoryListState::Effective,
                project: MemoryProjectFilter::All,
                limit: None,
                cursor: None,
            },
            2_000,
        )
        .unwrap();
    let eff_ids: BTreeSet<String> = eff
        .items
        .iter()
        .map(|i| i.memory_id.as_str().to_string())
        .collect();
    assert_eq!(eff.total, 5);
    assert_eq!(
        eff_ids,
        BTreeSet::from([
            m_eff.as_str().to_string(),
            m_both.as_str().to_string(),
            m_eff_dis.as_str().to_string(),
            m_winner.as_str().to_string(),
            m_sup3.as_str().to_string(),
        ])
    );

    // Check detailed fields on `m_eff`, `m_both`, and `m_eff_dis`.
    let item_eff = eff.items.iter().find(|i| i.memory_id == m_eff).unwrap();
    assert_eq!(item_eff.version_id, v_eff);
    assert_eq!(item_eff.body_chars, 250);
    assert_eq!(
        item_eff.body_excerpt.chars().count(),
        MAX_MEMORY_EXCERPT_CHARS
    );
    assert!(item_eff.pinned);
    assert!(!item_eff.has_pending_update);
    assert!(item_eff.active_now);
    assert_eq!(item_eff.approved_at, Some(1_100));
    assert_eq!(item_eff.provider.as_deref(), Some("claude_code"));

    let item_both_eff = eff.items.iter().find(|i| i.memory_id == m_both).unwrap();
    assert_eq!(item_both_eff.version_id, v_both_1);
    assert!(item_both_eff.has_pending_update);
    assert_eq!(item_both_eff.approved_at, Some(2_100));

    let item_ed = eff.items.iter().find(|i| i.memory_id == m_eff_dis).unwrap();
    assert_eq!(item_ed.version_id, v_ed_1);
    assert!(!item_ed.has_pending_update);
    assert_eq!(item_ed.head_state, HeadState::Dismissed);

    // Verify `active_now` matches `page` when `now_ms = 4_000` (m_eff expires at 4_000 -> inactive!).
    let eff_expired = store
        .list_memories(
            &HumanMemoriesRequest {
                state: MemoryListState::Effective,
                project: MemoryProjectFilter::Id(ProjectId::from_raw("p1")),
                limit: None,
                cursor: None,
            },
            4_000,
        )
        .unwrap();
    let item_eff_exp = eff_expired
        .items
        .iter()
        .find(|i| i.memory_id == m_eff)
        .unwrap();
    assert!(!item_eff_exp.active_now);
    let page_snap = store
        .query_page_snapshot(Some(&ProjectId::from_raw("p1")), 4_000, false)
        .unwrap();
    let rendered = render_page_human(
        &page_snap.entries,
        &PageTarget::Project {
            project_id: "p1".into(),
            project_name: "proj-p1".into(),
        },
        0,
        4_000,
    );
    assert!(!rendered.text.contains(m_eff.as_str()));

    // `proposed`: m_both (v2), m_prop, m_sup2.
    let prop = store
        .list_memories(
            &HumanMemoriesRequest {
                state: MemoryListState::Proposed,
                project: MemoryProjectFilter::All,
                limit: None,
                cursor: None,
            },
            2_000,
        )
        .unwrap();
    assert_eq!(prop.total, 3);
    let prop_both = prop.items.iter().find(|i| i.memory_id == m_both).unwrap();
    assert_eq!(prop_both.version_id, v_both_2);
    assert!(prop_both.has_pending_update);
    assert_eq!(prop_both.approved_at, None);
    assert!(
        prop.items
            .iter()
            .any(|i| i.memory_id == m_prop && i.version_id == v_prop)
    );
    assert!(prop.items.iter().any(|i| i.memory_id == m_sup2));

    // `dismissed`: ONLY m_dis (NOT m_eff_dis!).
    let dis = store
        .list_memories(
            &HumanMemoriesRequest {
                state: MemoryListState::Dismissed,
                project: MemoryProjectFilter::All,
                limit: None,
                cursor: None,
            },
            2_000,
        )
        .unwrap();
    assert_eq!(dis.total, 1);
    assert_eq!(dis.items[0].memory_id, m_dis);
    assert_eq!(dis.items[0].version_id, v_dis);

    // `superseded`: m_sup_eff (v_sup_eff) and m_sup_head (v_sup_head); NOT m_arch_sup!
    let sup = store
        .list_memories(
            &HumanMemoriesRequest {
                state: MemoryListState::Superseded,
                project: MemoryProjectFilter::All,
                limit: None,
                cursor: None,
            },
            2_000,
        )
        .unwrap();
    assert_eq!(sup.total, 2);
    assert!(
        sup.items
            .iter()
            .any(|i| i.memory_id == m_sup_eff && i.version_id == v_sup_eff && !i.active_now)
    );
    assert!(
        sup.items
            .iter()
            .any(|i| i.memory_id == m_sup_head && i.version_id == v_sup_head && !i.active_now)
    );
    assert!(!sup.items.iter().any(|i| i.memory_id == m_arch_sup));

    // `archived`: m_arch_sup (effective v_arch_sup) and m_arch_head (head v_arch_head).
    let arch = store
        .list_memories(
            &HumanMemoriesRequest {
                state: MemoryListState::Archived,
                project: MemoryProjectFilter::All,
                limit: None,
                cursor: None,
            },
            2_000,
        )
        .unwrap();
    assert_eq!(arch.total, 2);
    assert!(
        arch.items
            .iter()
            .any(|i| i.memory_id == m_arch_sup && i.version_id == v_arch_sup)
    );
    assert!(
        arch.items
            .iter()
            .any(|i| i.memory_id == m_arch_head && i.version_id == v_arch_head)
    );

    // Project filters: Global and non-existent project (empty page, no error).
    let global_only = store
        .list_memories(
            &HumanMemoriesRequest {
                state: MemoryListState::Proposed,
                project: MemoryProjectFilter::Global,
                limit: Some(0), // clamped to 1
                cursor: None,
            },
            2_000,
        )
        .unwrap();
    assert_eq!(global_only.total, 1);
    assert_eq!(global_only.items.len(), 1);
    assert_eq!(global_only.items[0].memory_id, m_prop);

    let missing_proj = store
        .list_memories(
            &HumanMemoriesRequest {
                state: MemoryListState::Effective,
                project: MemoryProjectFilter::Id(ProjectId::from_raw("no-such-project")),
                limit: Some(9_999), // clamped to 500
                cursor: None,
            },
            2_000,
        )
        .unwrap();
    assert_eq!(missing_proj.total, 0);
    assert_eq!(missing_proj.items.len(), 0);
    assert_eq!(missing_proj.next_cursor, None);
}

#[test]
fn memories_pagination_mid_page_mutation_1mib_split_oversized_single_and_purge() {
    let mut store = TruthStore::open_in_memory().unwrap();
    insert_project(&store, "p1");

    // Seed 7 proposed memories including ties on `recorded_at`.
    let mut seeded = Vec::new();
    for (idx, ts) in [1_000, 2_000, 2_000, 2_000, 3_000, 4_000, 5_000]
        .into_iter()
        .enumerate()
    {
        let (mid, vid, _) = unwrap_written(
            store
                .remember(
                    &base_project_req("p1", &format!("Item {idx}"), &format!("Body {idx}")),
                    ts,
                )
                .unwrap(),
        );
        seeded.push((mid, vid));
    }

    // Full pagination walk (limit=2): no duplicates, no drops, exact DESC recorded_at / ASC id order.
    let mut collected = Vec::new();
    let mut cursor = None;
    loop {
        let page = store
            .list_memories(
                &HumanMemoriesRequest {
                    state: MemoryListState::Proposed,
                    project: MemoryProjectFilter::All,
                    limit: Some(2),
                    cursor,
                },
                10_000,
            )
            .unwrap();
        assert_eq!(page.total, 7);
        collected.extend(page.items);
        cursor = page.next_cursor;
        if cursor.is_none() {
            break;
        }
    }
    assert_eq!(collected.len(), 7);
    let unique: BTreeSet<&str> = collected.iter().map(|i| i.memory_id.as_str()).collect();
    assert_eq!(unique.len(), 7);
    for pair in collected.windows(2) {
        assert!(
            (std::cmp::Reverse(pair[0].recorded_at), &pair[0].memory_id)
                < (std::cmp::Reverse(pair[1].recorded_at), &pair[1].memory_id)
        );
    }

    // Mid-page mutation: take page 1 (2 items), approve item 1 (so it leaves `proposed`),
    // then fetch page 2 using page 1's cursor -> must return remaining 5 items with no gap or dup.
    let page1 = store
        .list_memories(
            &HumanMemoriesRequest {
                state: MemoryListState::Proposed,
                project: MemoryProjectFilter::All,
                limit: Some(2),
                cursor: None,
            },
            10_000,
        )
        .unwrap();
    let handled_memory_id = page1.items[1].memory_id.clone();
    let handled_version_id = page1.items[1].version_id.clone();
    approve_head(&mut store, &handled_memory_id, &handled_version_id, 10_100);

    let mut rest = Vec::new();
    let mut c2 = page1.next_cursor;
    while let Some(cur) = c2 {
        let p = store
            .list_memories(
                &HumanMemoriesRequest {
                    state: MemoryListState::Proposed,
                    project: MemoryProjectFilter::All,
                    limit: Some(2),
                    cursor: Some(cur),
                },
                10_200,
            )
            .unwrap();
        rest.extend(p.items);
        c2 = p.next_cursor;
    }
    assert_eq!(rest.len(), 5);
    assert_eq!(
        rest.iter().map(|i| &i.memory_id).collect::<Vec<_>>(),
        collected[2..]
            .iter()
            .map(|i| &i.memory_id)
            .collect::<Vec<_>>()
    );

    // Hard delete (`purge`) one proposed item -> immediately absent from `list_memories`.
    let purge_target = PurgeTarget::Memory(collected[3].memory_id.clone());
    assert!(matches!(
        store.plan_purge(&purge_target).unwrap(),
        PurgePlanOutcome::Planned(_)
    ));
    assert!(matches!(
        store.purge(&purge_target, 10_300).unwrap(),
        PurgeOutcome::Purged(_)
    ));
    let after_purge = store
        .list_memories(
            &HumanMemoriesRequest {
                state: MemoryListState::Proposed,
                project: MemoryProjectFilter::All,
                limit: Some(100),
                cursor: None,
            },
            10_400,
        )
        .unwrap();
    assert!(
        !after_purge
            .items
            .iter()
            .any(|i| i.memory_id == collected[3].memory_id)
    );

    // Real 1 MiB page split AND real > 1 MiB single item using real `MEMORIES_PAGE_BYTES`.
    let mut big_store = TruthStore::open_in_memory().unwrap();
    insert_project(&big_store, "pb");
    // Insert 480 items (< MAX_MEMORIES_LIMIT=500) with 196-char 4-byte emoji titles (~784 B)
    // and 200-char control-escaped bodies (~1200 B in JSON) -> ~2.5 KiB JSON per item (~1.2 MiB
    // total), so the 1 MiB page byte cap (not the 500-item limit) forces a multi-page split!
    let emoji_title = "🚀".repeat(196);
    let escaped_body = "\x01".repeat(200);
    for i in 0..480 {
        let req = base_project_req(
            "pb",
            &format!("{emoji_title}{i:04}"),
            &format!("{escaped_body}{i}"),
        );
        let _ = unwrap_written(big_store.remember(&req, 50_000 + i64::from(i)).unwrap());
    }
    // Check that 480 items split across multiple pages with EVERY multi-item page <= 1 MiB!
    let mut big_seen = BTreeSet::new();
    let mut big_pages = 0usize;
    let mut big_cursor = None;
    loop {
        let p = big_store
            .list_memories(
                &HumanMemoriesRequest {
                    state: MemoryListState::Proposed,
                    project: MemoryProjectFilter::Id(ProjectId::from_raw("pb")),
                    limit: Some(500),
                    cursor: big_cursor,
                },
                100_000,
            )
            .unwrap();
        big_pages += 1;
        let json_len = serde_json::to_vec(&p).unwrap().len();
        assert!(
            json_len <= MEMORIES_PAGE_BYTES,
            "multi-item page {big_pages} exceeded 1 MiB: {json_len} > {MEMORIES_PAGE_BYTES}"
        );
        for item in p.items {
            assert!(big_seen.insert(item.memory_id.as_str().to_string()));
        }
        big_cursor = p.next_cursor;
        if big_cursor.is_none() {
            break;
        }
    }
    assert_eq!(big_seen.len(), 480);
    assert!(
        big_pages >= 2,
        "expected 480 large items to split into >= 2 pages"
    );

    // Single item exceeding 1 MiB (synthetic oversized title directly in SQLite):
    // must still return 1 item and advance cursor to subsequent item!
    let huge_title = "A".repeat(MEMORIES_PAGE_BYTES + 4_096);
    big_store.connection().execute_batch("BEGIN;").unwrap();
    big_store
        .connection()
        .execute(
            "INSERT INTO memories(id, scope, project_id, lifecycle, head_version_id, head_state, created_at)
             VALUES ('m-huge', 'project', 'pb', 'durable', 'v-huge', 'proposed', 999999)",
            [],
        )
        .unwrap();
    big_store
        .connection()
        .execute(
            "INSERT INTO memory_versions(id, memory_id, category, stance, title, body, reason, author_kind, device_id, recorded_at, redactor_version, content_hash, dedupe_hash)
             VALUES ('v-huge', 'm-huge', 'fact', 'affirmed', ?1, 'b', 'r', 'agent', 'd1', 999999, 2, X'0102030405060708090a0b0c0d0e0f101112131415161718191a1b1c1d1e1f20', X'0102030405060708090a0b0c0d0e0f101112131415161718191a1b1c1d1e1f20')",
            params![huge_title],
        )
        .unwrap();
    big_store.connection().execute_batch("COMMIT;").unwrap();

    let huge_page = big_store
        .list_memories(
            &HumanMemoriesRequest {
                state: MemoryListState::Proposed,
                project: MemoryProjectFilter::Id(ProjectId::from_raw("pb")),
                limit: Some(50),
                cursor: None,
            },
            1_000_000,
        )
        .unwrap();
    assert_eq!(huge_page.items.len(), 1);
    assert_eq!(huge_page.items[0].memory_id.as_str(), "m-huge");
    assert!(serde_json::to_vec(&huge_page).unwrap().len() > MEMORIES_PAGE_BYTES);
    assert!(huge_page.next_cursor.is_some());
    let next_after_huge = big_store
        .list_memories(
            &HumanMemoriesRequest {
                state: MemoryListState::Proposed,
                project: MemoryProjectFilter::Id(ProjectId::from_raw("pb")),
                limit: Some(5),
                cursor: huge_page.next_cursor,
            },
            1_000_000,
        )
        .unwrap();
    assert_eq!(next_after_huge.items.len(), 5);
    assert!(
        next_after_huge
            .items
            .iter()
            .all(|i| i.memory_id.as_str() != "m-huge")
    );
}

#[test]
fn memory_history_anchor_edge_cases_and_caps_and_ordering() {
    let mut store = TruthStore::open_in_memory().unwrap();
    insert_project(&store, "p1");

    // 1. NotFound.
    assert_eq!(
        store
            .memory_history(&MemoryId::from_raw("missing"))
            .unwrap(),
        MemoryHistoryOutcome::NotFound
    );

    // 2. Version without session metadata -> session_id=None, anchor=None.
    let mut req_no_sess = base_project_req("p1", "No session", "Body");
    req_no_sess.provider = None;
    req_no_sess.native_session_id = None;
    let (m_no_sess, _, _) = unwrap_written(store.remember(&req_no_sess, 1_000).unwrap());
    let MemoryHistoryOutcome::Found(h_no_sess) = store.memory_history(&m_no_sess).unwrap() else {
        panic!("expected found");
    };
    assert_eq!(h_no_sess.versions.len(), 1);
    assert_eq!(h_no_sess.versions[0].session_id, None);
    assert_eq!(h_no_sess.anchor, None);

    // 3. Session not ingested yet -> session_id=None, anchor=None.
    let mut req_un_ingested = base_project_req("p1", "Uningested", "Body");
    req_un_ingested.provider = Some("codex".into());
    req_un_ingested.native_session_id = Some("not-ingested".into());
    let (m_un, _, _) = unwrap_written(store.remember(&req_un_ingested, 2_000).unwrap());
    let MemoryHistoryOutcome::Found(h_un) = store.memory_history(&m_un).unwrap() else {
        panic!("expected found");
    };
    assert_eq!(h_un.versions[0].provider.as_deref(), Some("codex"));
    assert_eq!(h_un.versions[0].session_id, None);
    assert_eq!(h_un.anchor, None);

    // 4. Session exists with events:
    //    - ev0 (ordinal 0, occurred_at=1_000)
    //    - ev1 (ordinal 1, occurred_at=2_000) <- latest with occurred_at <= 2_500!
    //    - ev2 (ordinal 2, occurred_at=None)  <- MUST be skipped!
    //    - ev3 (ordinal 3, occurred_at=3_000) <- after recorded_at (2_500), MUST be skipped!
    for (id, dk, ts) in [
        ("ev-0", "dk-0", Some(1_000)),
        ("ev-1", "dk-1", Some(2_000)),
        ("ev-2", "dk-2", None),
        ("ev-3", "dk-3", Some(3_000)),
    ] {
        insert_session_event(
            &store,
            &EventSeed {
                id,
                dedupe_key: dk,
                provider: "claude_code",
                native_session_id: "sess-anchor",
                project_id: Some("p1"),
                role: TranscriptRole::User,
                author_kind: AuthorKind::Human,
                text: "hello message",
                quoted_spans: &[],
                occurred_at: ts,
            },
        );
    }
    let mut req_anchor = base_project_req("p1", "With anchor", "Body");
    req_anchor.native_session_id = Some("sess-anchor".into());
    let (m_anchor, _, _) = unwrap_written(store.remember(&req_anchor, 2_500).unwrap());
    let MemoryHistoryOutcome::Found(h_anchor) = store.memory_history(&m_anchor).unwrap() else {
        panic!("expected found");
    };
    let anchor = h_anchor.anchor.expect("expected anchor ev-1");
    assert_eq!(anchor.event_id.as_str(), "ev-1");
    assert_eq!(anchor.session_id.as_str(), "sess-claude_code-sess-anchor");
    assert_eq!(
        h_anchor.versions[0]
            .session_id
            .as_ref()
            .map(siltbed_core::ids::SessionId::as_str),
        Some("sess-claude_code-sess-anchor")
    );

    // 5. Hard-delete the session -> `session_id` and `anchor` become `None`!
    //    First approve `m_anchor` so purge retains the human-confirmed memory while deleting session.
    let head_vid = h_anchor.head_version_id.clone();
    approve_head(&mut store, &m_anchor, &head_vid, 2_600);
    let sess_target = PurgeTarget::Session(anchor.session_id.clone());
    assert!(matches!(
        store.plan_purge(&sess_target).unwrap(),
        PurgePlanOutcome::Planned(_)
    ));
    assert!(matches!(
        store.purge(&sess_target, 2_700).unwrap(),
        PurgeOutcome::Purged(_)
    ));
    let MemoryHistoryOutcome::Found(h_after_purge) = store.memory_history(&m_anchor).unwrap()
    else {
        panic!("expected memory still present");
    };
    assert_eq!(h_after_purge.versions[0].session_id, None);
    assert_eq!(h_after_purge.anchor, None);

    // 6. Ordering and caps: 55 versions (cap 50) and 105 actions (cap 100), with clock rollback on actions!
    let (m_cap, mut prev_v, _) = unwrap_written(
        store
            .remember(&base_project_req("p1", "Cap v0", "Body 0"), 10_000)
            .unwrap(),
    );
    approve_head(&mut store, &m_cap, &prev_v, 10_001);
    for i in 1..55 {
        let mut req = base_project_req("p1", &format!("Cap v{i}"), &format!("Body {i}"));
        req.memory_id = Some(m_cap.clone());
        req.expected_version = Some(prev_v.clone());
        let (_, new_v, _) =
            unwrap_written(store.remember(&req, 10_000 + i64::from(i) * 10).unwrap());
        approve_head(&mut store, &m_cap, &new_v, 10_000 + i64::from(i) * 10 + 1);
        prev_v = new_v;
    }
    // Add 60 more review actions (pin/unpin pairs, deliberately with decreasing timestamps to verify `seq DESC` ordering).
    for i in 0..30 {
        let ts = 5_000 - i64::from(i) * 2;
        assert!(matches!(
            store.pin(&m_cap, Some(&format!("pin-{i}")), ts).unwrap(),
            PinOutcome::Pinned { .. }
        ));
        assert!(matches!(
            store
                .unpin(&m_cap, Some(&format!("unpin-{i}")), ts - 1)
                .unwrap(),
            crate::UnpinOutcome::Unpinned { .. }
        ));
    }
    // Also record one `propose_archive` from agent as the very latest action.
    assert!(matches!(
        store
            .archive(
                &ArchiveRequest {
                    memory_id: m_cap.clone(),
                    actor: WriteActor::Agent,
                    expected_version: Some(prev_v.clone()),
                    reason: "agent thinks obsolete".into(),
                },
                4_000,
            )
            .unwrap(),
        ArchiveOutcome::ProposedArchive { .. }
    ));

    let MemoryHistoryOutcome::Found(h_cap) = store.memory_history(&m_cap).unwrap() else {
        panic!("expected found");
    };
    assert_eq!(h_cap.versions_total, 55);
    assert_eq!(h_cap.versions.len(), MAX_MEMORY_HISTORY_VERSIONS);
    assert_eq!(h_cap.versions[0].version_id, prev_v);
    for pair in h_cap.versions.windows(2) {
        assert!(pair[0].recorded_at >= pair[1].recorded_at);
    }

    assert_eq!(h_cap.actions_total, 55 + 60 + 1);
    assert_eq!(h_cap.actions.len(), MAX_MEMORY_HISTORY_ACTIONS);
    assert_eq!(h_cap.actions[0].action, MemoryReviewAction::ProposeArchive);
    assert_eq!(h_cap.actions[0].actor, MemoryReviewActor::Agent);
    assert_eq!(h_cap.actions[1].action, MemoryReviewAction::Unpin);
    assert_eq!(h_cap.actions[2].action, MemoryReviewAction::Pin);
}

#[test]
fn edit_memory_happy_path_rejections_supersede_choices_refs_validity_and_secrets() {
    let mut store = TruthStore::open_in_memory().unwrap();
    insert_project(&store, "p1");

    // 1. Create a memory with refs, validity window, and expires_at, then edit it.
    let mut base_req = base_project_req("p1", "Original Title", "Original body");
    base_req.topic_key = Some("edit/test".into());
    base_req.refs = vec![
        MemoryRefInput {
            kind: RefKind::File,
            value: "src/lib.rs".into(),
        },
        MemoryRefInput {
            kind: RefKind::Tag,
            value: "policy".into(),
        },
    ];
    base_req.valid_from = Some(100);
    base_req.valid_to = Some(9_000);
    base_req.expires_at = Some(8_000);
    let (mid, v1, _) = unwrap_written(store.remember(&base_req, 1_000).unwrap());

    // Review item must carry head_provider and head_native_session_id.
    let reviews = store
        .list_pending_reviews(&PendingReviewFilter::default())
        .unwrap();
    let rev = reviews.iter().find(|r| r.memory_id == mid).unwrap();
    assert_eq!(rev.head_provider.as_deref(), Some("claude_code"));
    assert_eq!(rev.head_native_session_id.as_deref(), Some("sess-1"));

    // Edit v1 -> creates v2, becomes effective with human_approved, preserves refs/validity/scope/topic,
    // omits provider/session/quote, keeps v1 intact.
    let edit_outcome = store
        .edit_memory(
            &HumanEditRequest {
                memory_id: mid.clone(),
                expected_version: v1.clone(),
                category: Category::Workflow,
                stance: Stance::Rejected,
                title: "Edited Title".into(),
                body: "Edited Body".into(),
                reason: "Refined wording".into(),
                supersede_decision: None,
                expected_state: None,
            },
            2_000,
        )
        .unwrap();
    let (_, v2, _) = unwrap_written(edit_outcome);
    assert_ne!(v1, v2);

    let detail = store
        .open_memory(&mid, Some(&v2), true, 2_500)
        .unwrap()
        .unwrap();
    assert_eq!(detail.effective_version_id, Some(v2.clone()));
    assert_eq!(detail.effective_basis, Some(EffectiveBasis::HumanApproved));
    assert_eq!(detail.head_state, HeadState::Active);
    assert_eq!(detail.topic_key.as_deref(), Some("edit/test"));
    assert_eq!(detail.version.meta.category, Category::Workflow);
    assert_eq!(detail.version.meta.stance, Stance::Rejected);
    assert_eq!(detail.version.meta.valid_from, Some(100));
    assert_eq!(detail.version.meta.valid_to, Some(9_000));
    assert_eq!(detail.version.meta.expires_at, Some(8_000));
    assert_eq!(
        detail
            .version
            .refs
            .iter()
            .map(|r| (r.kind, r.value.as_str()))
            .collect::<Vec<_>>(),
        vec![(RefKind::File, "src/lib.rs"), (RefKind::Tag, "policy")]
    );
    // Old version v1 is still preserved.
    let old_detail = store
        .open_memory(&mid, Some(&v1), true, 2_500)
        .unwrap()
        .unwrap();
    assert_eq!(old_detail.version.title, "Original Title");
    // New version has no provider / native_session_id / evidence.
    assert_eq!(detail.version.evidence.len(), 0);
    let MemoryHistoryOutcome::Found(hist) = store.memory_history(&mid).unwrap() else {
        panic!("expected history");
    };
    assert_eq!(hist.versions[0].version_id, v2);
    assert_eq!(hist.versions[0].author_kind, AuthorKind::Human);
    assert_eq!(hist.versions[0].provider, None);
    assert_eq!(hist.versions[0].native_session_id, None);

    // 2. Duplicate outcome when re-submitting identical edit against v1 -> Duplicate, ZERO writes!
    let before = capture_state(&store);
    let dup = store
        .edit_memory(
            &HumanEditRequest {
                memory_id: mid.clone(),
                expected_version: v1.clone(),
                category: Category::Workflow,
                stance: Stance::Rejected,
                title: "Edited Title".into(),
                body: "Edited Body".into(),
                reason: "Different reason".into(),
                supersede_decision: None,
                expected_state: None,
            },
            2_100,
        )
        .unwrap();
    assert!(matches!(dup, RememberOutcome::Duplicate(ref s) if s.version_id == v2));
    assert_zero_writes(&store, &before);

    // 3. VersionConflict (stale v1 with different content, AND nonexistent version) -> ZERO writes!
    let before = capture_state(&store);
    assert_eq!(
        store
            .edit_memory(
                &HumanEditRequest {
                    memory_id: mid.clone(),
                    expected_version: v1.clone(),
                    category: Category::Workflow,
                    stance: Stance::Affirmed,
                    title: "Other".into(),
                    body: "Other".into(),
                    reason: "r".into(),
                    supersede_decision: None,
                    expected_state: None,
                },
                2_200,
            )
            .unwrap(),
        RememberOutcome::VersionConflict {
            memory_id: mid.clone(),
            head_version_id: v2.clone(),
        }
    );
    assert_zero_writes(&store, &before);

    let before = capture_state(&store);
    assert_eq!(
        store
            .edit_memory(
                &HumanEditRequest {
                    memory_id: mid.clone(),
                    expected_version: VersionId::from_raw("v-does-not-exist"),
                    category: Category::Workflow,
                    stance: Stance::Affirmed,
                    title: "Other".into(),
                    body: "Other".into(),
                    reason: "r".into(),
                    supersede_decision: None,
                    expected_state: None,
                },
                2_200,
            )
            .unwrap(),
        RememberOutcome::VersionConflict {
            memory_id: mid.clone(),
            head_version_id: v2.clone(),
        }
    );
    assert_zero_writes(&store, &before);

    // 4. NotFound -> ZERO writes!
    let before = capture_state(&store);
    assert_eq!(
        store
            .edit_memory(
                &HumanEditRequest {
                    memory_id: MemoryId::from_raw("m-missing"),
                    expected_version: VersionId::from_raw("v-1"),
                    category: Category::Fact,
                    stance: Stance::Affirmed,
                    title: "T".into(),
                    body: "B".into(),
                    reason: "R".into(),
                    supersede_decision: None,
                    expected_state: None,
                },
                2_200,
            )
            .unwrap(),
        RememberOutcome::NotFound
    );
    assert_zero_writes(&store, &before);

    // 5. Validation failures (empty title, too long title/body/reason) -> ZERO writes!
    let invalid_cases: [(&str, String, String, ValidationCheck); 4] = [
        ("", "b".into(), "r".into(), |f| {
            matches!(f, ValidationFailure::Domain(DomainError::EmptyTitle))
        }),
        (
            &"t".repeat(MAX_TITLE_CHARS + 1),
            "b".into(),
            "r".into(),
            |f| {
                matches!(
                    f,
                    ValidationFailure::Domain(DomainError::TitleTooLong { .. })
                )
            },
        ),
        ("t", "b".repeat(MAX_BODY_BYTES + 1), "r".into(), |f| {
            matches!(
                f,
                ValidationFailure::Domain(DomainError::BodyTooLong { .. })
            )
        }),
        ("t", "b".into(), "r".repeat(MAX_REASON_CHARS + 1), |f| {
            matches!(
                f,
                ValidationFailure::Domain(DomainError::ReasonTooLong { .. })
            )
        }),
    ];
    for (title, body, reason, check) in invalid_cases {
        let before = capture_state(&store);
        let res = store
            .edit_memory(
                &HumanEditRequest {
                    memory_id: mid.clone(),
                    expected_version: v2.clone(),
                    category: Category::Fact,
                    stance: Stance::Affirmed,
                    title: title.into(),
                    body,
                    reason,
                    supersede_decision: None,
                    expected_state: None,
                },
                2_300,
            )
            .unwrap();
        match res {
            RememberOutcome::ValidationFailed(ref f) if check(f) => {}
            other => panic!("unexpected validation outcome: {other:?}"),
        }
        assert_zero_writes(&store, &before);
    }

    // 6. RejectedPinned -> ZERO writes!
    assert!(matches!(
        store.pin(&mid, None, 2_400).unwrap(),
        PinOutcome::Pinned { .. }
    ));
    let before = capture_state(&store);
    assert_eq!(
        store
            .edit_memory(
                &HumanEditRequest {
                    memory_id: mid.clone(),
                    expected_version: v2.clone(),
                    category: Category::Fact,
                    stance: Stance::Affirmed,
                    title: "Cannot edit pinned".into(),
                    body: "Body".into(),
                    reason: "r".into(),
                    supersede_decision: None,
                    expected_state: None,
                },
                2_500,
            )
            .unwrap(),
        RememberOutcome::RejectedPinned
    );
    assert_zero_writes(&store, &before);
    assert!(matches!(
        store.unpin(&mid, None, 2_550).unwrap(),
        crate::UnpinOutcome::Unpinned { .. }
    ));

    // 7. Secret redaction parity with `remember` (split synthetic Slack-like token).
    let synthetic_secret = [
        "xoxb-",
        "123456789012-",
        "987654321098-",
        "AbCdEfGhIjKlMnOpQrStUvWx",
    ]
    .concat();
    let edit_secret = store
        .edit_memory(
            &HumanEditRequest {
                memory_id: mid.clone(),
                expected_version: v2.clone(),
                category: Category::Fact,
                stance: Stance::Affirmed,
                title: format!("Token {synthetic_secret}"),
                body: format!("Use token {synthetic_secret} here"),
                reason: format!("Seen {synthetic_secret}"),
                supersede_decision: None,
                expected_state: None,
            },
            2_600,
        )
        .unwrap();
    let (_, v3, _) = unwrap_written(edit_secret);
    let redacted_detail = store
        .open_memory(&mid, Some(&v3), true, 2_700)
        .unwrap()
        .unwrap();
    assert!(!redacted_detail.version.title.contains(&synthetic_secret));
    assert!(!redacted_detail.version.body.contains(&synthetic_secret));
    assert!(!redacted_detail.version.reason.contains(&synthetic_secret));
    assert!(redacted_detail.version.body.contains("[REDACTED:"));

    // 8. RejectedArchived -> ZERO writes!
    assert!(matches!(
        store
            .archive(
                &ArchiveRequest {
                    memory_id: mid.clone(),
                    actor: WriteActor::Human,
                    expected_version: None,
                    reason: "done".into(),
                },
                2_800,
            )
            .unwrap(),
        ArchiveOutcome::Archived { .. }
    ));
    let before = capture_state(&store);
    assert_eq!(
        store
            .edit_memory(
                &HumanEditRequest {
                    memory_id: mid.clone(),
                    expected_version: v3.clone(),
                    category: Category::Fact,
                    stance: Stance::Affirmed,
                    title: "Cannot edit archived".into(),
                    body: "Body".into(),
                    reason: "r".into(),
                    supersede_decision: None,
                    expected_state: None,
                },
                2_900,
            )
            .unwrap(),
        RememberOutcome::RejectedArchived
    );
    assert_zero_writes(&store, &before);

    // 9. RejectedPurged after hard delete -> ZERO writes!
    assert!(matches!(
        store.plan_purge(&PurgeTarget::Memory(mid.clone())).unwrap(),
        PurgePlanOutcome::Planned(_)
    ));
    assert!(matches!(
        store
            .purge(&PurgeTarget::Memory(mid.clone()), 3_000)
            .unwrap(),
        PurgeOutcome::Purged(_)
    ));
    let before = capture_state(&store);
    assert_eq!(
        store
            .edit_memory(
                &HumanEditRequest {
                    memory_id: mid.clone(),
                    expected_version: v3,
                    category: Category::Fact,
                    stance: Stance::Affirmed,
                    title: "Cannot edit purged".into(),
                    body: "Body".into(),
                    reason: "r".into(),
                    supersede_decision: None,
                    expected_state: None,
                },
                3_100,
            )
            .unwrap(),
        RememberOutcome::RejectedPurged
    );
    assert_zero_writes(&store, &before);

    // 10. Pending supersede: all 3 choices (None -> ConfirmationRequired, Decline, Apply) +
    //     SupersedeTargetChanged + RejectedSuperseded.
    let (target_id, target_v1, _) = unwrap_written(
        store
            .remember(&base_project_req("p1", "Target Old", "Old policy"), 4_000)
            .unwrap(),
    );
    approve_head(&mut store, &target_id, &target_v1, 4_050);

    // Proposal A targeting `target_id` -> test None, TargetChanged, and Decline.
    let mut prop_a = base_project_req("p1", "Prop A", "Replaces target");
    prop_a.supersedes_memory_id = Some(target_id.clone());
    let (ma, va1, _) = unwrap_written(store.remember(&prop_a, 4_100).unwrap());

    // Choice 1: supersede_decision = None -> SupersedeConfirmationRequired, ZERO writes!
    let before = capture_state(&store);
    assert!(matches!(
        store
            .edit_memory(
                &HumanEditRequest {
                    memory_id: ma.clone(),
                    expected_version: va1.clone(),
                    category: Category::Decision,
                    stance: Stance::Affirmed,
                    title: "Prop A edited".into(),
                    body: "Edited".into(),
                    reason: "r".into(),
                    supersede_decision: None,
                    expected_state: None,
                },
                4_200,
            )
            .unwrap(),
        RememberOutcome::SupersedeConfirmationRequired(ref snap) if snap.memory_id == target_id
    ));
    assert_zero_writes(&store, &before);

    // Wrong target effective version -> SupersedeTargetChanged, ZERO writes!
    let before = capture_state(&store);
    assert!(matches!(
        store
            .edit_memory(
                &HumanEditRequest {
                    memory_id: ma.clone(),
                    expected_version: va1.clone(),
                    category: Category::Decision,
                    stance: Stance::Affirmed,
                    title: "Prop A edited".into(),
                    body: "Edited".into(),
                    reason: "r".into(),
                    supersede_decision: Some(SupersedeDecision::Apply {
                        expected_target_effective_version: Some(VersionId::from_raw("stale-v")),
                    }),
                    expected_state: None,
                },
                4_250,
            )
            .unwrap(),
        RememberOutcome::SupersedeTargetChanged(ref snap) if snap.memory_id == target_id
    ));
    assert_zero_writes(&store, &before);

    // Choice 2: Decline -> Written (supersede_applied = false), target remains active!
    let decline_res = store
        .edit_memory(
            &HumanEditRequest {
                memory_id: ma.clone(),
                expected_version: va1,
                category: Category::Decision,
                stance: Stance::Affirmed,
                title: "Prop A declined".into(),
                body: "Keep target too".into(),
                reason: "keep both".into(),
                supersede_decision: Some(SupersedeDecision::Decline),
                expected_state: None,
            },
            4_300,
        )
        .unwrap();
    assert!(matches!(
        decline_res,
        RememberOutcome::Written {
            supersede_applied: false,
            ..
        }
    ));
    let target_after_decline = store
        .open_memory(&target_id, None, true, 4_350)
        .unwrap()
        .unwrap();
    assert_eq!(target_after_decline.superseded_by, None);

    // Choice 3: Apply -> Written (supersede_applied = true), target becomes superseded!
    let mut prop_b = base_project_req("p1", "Prop B", "Actually replace target");
    prop_b.supersedes_memory_id = Some(target_id.clone());
    let (mb, vb1, _) = unwrap_written(store.remember(&prop_b, 4_400).unwrap());

    let apply_res = store
        .edit_memory(
            &HumanEditRequest {
                memory_id: mb.clone(),
                expected_version: vb1,
                category: Category::Decision,
                stance: Stance::Affirmed,
                title: "Prop B applied".into(),
                body: "Replacement text".into(),
                reason: "replace old".into(),
                supersede_decision: Some(SupersedeDecision::Apply {
                    expected_target_effective_version: Some(target_v1.clone()),
                }),
                expected_state: None,
            },
            4_500,
        )
        .unwrap();
    assert!(matches!(
        apply_res,
        RememberOutcome::Written {
            supersede_applied: true,
            ..
        }
    ));
    let target_after_apply = store
        .open_memory(&target_id, None, true, 4_550)
        .unwrap()
        .unwrap();
    assert_eq!(target_after_apply.superseded_by, Some(mb));

    // RejectedSuperseded on `target_id` -> ZERO writes!
    let before = capture_state(&store);
    assert_eq!(
        store
            .edit_memory(
                &HumanEditRequest {
                    memory_id: target_id.clone(),
                    expected_version: target_v1,
                    category: Category::Decision,
                    stance: Stance::Affirmed,
                    title: "Cannot edit superseded".into(),
                    body: "Body".into(),
                    reason: "r".into(),
                    supersede_decision: None,
                    expected_state: None,
                },
                4_600,
            )
            .unwrap(),
        RememberOutcome::RejectedSuperseded
    );
    assert_zero_writes(&store, &before);

    // Confirm content_hash helper was valid (keep import used).
    let _ = version_content_hash(&store, &target_after_apply.head_version_id);

    // Also test global memory edit preserves `origin_project_id`!
    let global_req = RememberRequest {
        actor: WriteActor::Agent,
        scope: Scope::Global,
        project_id: None,
        origin_project_id: Some(ProjectId::from_raw("p1")),
        lifecycle: Lifecycle::Durable,
        topic_key: None,
        memory_id: None,
        expected_version: None,
        supersedes_memory_id: None,
        supersede_decision: None,
        category: Category::Preference,
        stance: Stance::Affirmed,
        title: "Global pref".into(),
        body: "Prefer concise replies".into(),
        reason: "user preference".into(),
        quote: None,
        unverified_quote: None,
        refs: Vec::new(),
        provider: Some("codex".into()),
        native_session_id: Some("sess-g".into()),
        git_branch: None,
        confidence: 1.0,
        valid_from: None,
        valid_to: None,
        expires_at: None,
        idempotency_key: None,
        allow_global_policy_override: false,
    };
    let (mg, vg1, _) = unwrap_written(store.remember(&global_req, 5_000).unwrap());
    let (_, vg2, _) = unwrap_written(
        store
            .edit_memory(
                &HumanEditRequest {
                    memory_id: mg,
                    expected_version: vg1,
                    category: Category::Preference,
                    stance: Stance::Affirmed,
                    title: "Global pref refined".into(),
                    body: "Prefer clear concise replies".into(),
                    reason: "refined".into(),
                    supersede_decision: None,
                    expected_state: None,
                },
                5_100,
            )
            .unwrap(),
    );
    let orig: Option<String> = store
        .connection()
        .query_row(
            "SELECT origin_project_id FROM memory_versions WHERE id = ?1",
            [vg2.as_str()],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(orig.as_deref(), Some("p1"));
}

#[test]
fn edit_memory_requires_supersede_decision_even_after_target_loses_protection() {
    let mut store = TruthStore::open_in_memory().unwrap();
    insert_project(&store, "p1");

    // 1. Create target T and approve it so T is protected; create agent proposal P superseding T.
    let (target_id, target_v1, _) = unwrap_written(
        store
            .remember(&base_project_req("p1", "Target T", "Target body"), 1_000)
            .unwrap(),
    );
    approve_head(&mut store, &target_id, &target_v1, 1_100);

    let mut prop = base_project_req("p1", "Proposal P", "Replaces T");
    prop.supersedes_memory_id = Some(target_id.clone());
    let (prop_id, prop_v1, _) = unwrap_written(store.remember(&prop, 1_200).unwrap());

    // 2. Revoke T so T is NO LONGER protected (effective_version_id = None, pinned_at = None).
    assert!(matches!(
        store.revoke(&target_id, None, 1_300).unwrap(),
        RevokeOutcome::Revoked { .. }
    ));

    // 3. `edit_memory` on P without `supersede_decision` must STILL return
    //    `SupersedeConfirmationRequired` with zero writes because P carried an undecided supersede
    //    declaration (proving `require_supersede_decision` independently of `target_protected`).
    let before = capture_state(&store);
    let outcome = store
        .edit_memory(
            &HumanEditRequest {
                memory_id: prop_id.clone(),
                expected_version: prop_v1.clone(),
                category: Category::Decision,
                stance: Stance::Affirmed,
                title: "Proposal P edited".into(),
                body: "Edited body".into(),
                reason: "editing pending supersede".into(),
                supersede_decision: None,
                expected_state: None,
            },
            1_400,
        )
        .unwrap();
    assert!(
        matches!(
            outcome,
            RememberOutcome::SupersedeConfirmationRequired(ref snap)
                if snap.memory_id == target_id && snap.effective_version_id.is_none()
        ),
        "expected SupersedeConfirmationRequired for unprotected target, got {outcome:?}"
    );
    assert_zero_writes(&store, &before);

    // 4. Supplying an explicit decision (`Apply { expected_target_effective_version: None }`)
    //    succeeds and applies the supersede.
    let applied = store
        .edit_memory(
            &HumanEditRequest {
                memory_id: prop_id.clone(),
                expected_version: prop_v1,
                category: Category::Decision,
                stance: Stance::Affirmed,
                title: "Proposal P edited".into(),
                body: "Edited body".into(),
                reason: "explicitly apply supersede".into(),
                supersede_decision: Some(SupersedeDecision::Apply {
                    expected_target_effective_version: None,
                }),
                expected_state: None,
            },
            1_500,
        )
        .unwrap();
    assert!(matches!(
        applied,
        RememberOutcome::Written {
            supersede_applied: true,
            ..
        }
    ));
    let target_after = store
        .open_memory(&target_id, None, true, 1_600)
        .unwrap()
        .unwrap();
    assert_eq!(target_after.superseded_by, Some(prop_id));
}

#[test]
fn edit_memory_behind_dismissed_head_uses_effective_version_metadata() {
    let mut store = TruthStore::open_in_memory().unwrap();
    insert_project(&store, "p1");
    let edit = |mid: &MemoryId, version: &VersionId, body: &str| HumanEditRequest {
        memory_id: mid.clone(),
        expected_version: version.clone(),
        category: Category::Decision,
        stance: Stance::Affirmed,
        title: "Rule".into(),
        body: body.into(),
        reason: String::new(),
        supersede_decision: None,
        expected_state: None,
    };

    let mut base = base_project_req("p1", "Rule", "Original body");
    base.expires_at = Some(80_000);
    let (mid, v1, _) = unwrap_written(store.remember(&base, 1_000).unwrap());
    let (_, effective, _) = unwrap_written(
        store
            .edit_memory(&edit(&mid, &v1, "Approved body"), 2_000)
            .unwrap(),
    );

    let mut update = base_project_req("p1", "Rule", "Proposed body");
    update.memory_id = Some(mid.clone());
    update.expected_version = Some(effective.clone());
    update.expires_at = Some(5_000);
    let (_, proposed, _) = unwrap_written(store.remember(&update, 3_000).unwrap());

    // An undecided update must be looked at first.
    assert!(matches!(
        store.edit_memory(&edit(&mid, &effective, "Mine"), 3_500).unwrap(),
        RememberOutcome::VersionConflict { ref head_version_id, .. } if *head_version_id == proposed
    ));

    store.dismiss(&mid, &proposed, None, 4_000).unwrap();

    // Any version other than the head or the effective one still conflicts.
    assert!(matches!(
        store.edit_memory(&edit(&mid, &v1, "Mine"), 4_500).unwrap(),
        RememberOutcome::VersionConflict { .. }
    ));

    let (_, mine, _) = unwrap_written(
        store
            .edit_memory(&edit(&mid, &effective, "Mine"), 5_500)
            .unwrap(),
    );
    let detail = store.open_memory(&mid, None, true, 6_000).unwrap().unwrap();
    assert_eq!(detail.effective_version_id, Some(mine.clone()));
    assert_eq!(detail.head_version_id, mine);
    assert_eq!(detail.version.body, "Mine");
    // The dismissed update's expiry (5_000) must not leak in.
    assert_eq!(detail.version.meta.expires_at, Some(80_000));
}

fn capture_expected_memory_state(store: &TruthStore, memory_id: &MemoryId) -> ExpectedMemoryState {
    let detail = store
        .open_memory(memory_id, None, true, 9_999_999)
        .unwrap()
        .expect("memory must exist");
    let MemoryHistoryOutcome::Found(hist) = store.memory_history(memory_id).unwrap() else {
        panic!("expected history for {memory_id}");
    };
    ExpectedMemoryState {
        head_version_id: detail.head_version_id,
        head_state: detail.head_state,
        effective_version_id: detail.effective_version_id,
        archive_proposal_review_id: hist.pending_archive_proposal.map(|p| p.review_id),
        pinned: detail.pinned_at.is_some(),
        archived: detail.archived_at.is_some(),
        superseded_by: detail.superseded_by,
        supersede_target: hist.pending_supersede.map(|t| ExpectedSupersedeTarget {
            memory_id: t.memory_id,
            head_version_id: t.head_version_id,
            effective_version_id: t.effective_version_id,
        }),
    }
}

/// Blocking #5 (`review-store.patch`): dismissed update's supersede declaration is discarded and
/// must NOT block editing the effective version behind it.
#[test]
fn review_probe_dismissed_target() {
    let mut store = TruthStore::open_in_memory().unwrap();
    insert_project(&store, "p1");
    let (tid, tv, _) = unwrap_written(
        store
            .remember(&base_project_req("p1", "T", "Target"), 1_000)
            .unwrap(),
    );
    approve_head(&mut store, &tid, &tv, 1_100);
    let (mid, v1, _) = unwrap_written(
        store
            .remember(&base_project_req("p1", "A", "Base"), 1_200)
            .unwrap(),
    );
    approve_head(&mut store, &mid, &v1, 1_300);
    let mut upd = base_project_req("p1", "A", "Discard this update");
    upd.supersedes_memory_id = Some(tid);
    upd.memory_id = Some(mid.clone());
    upd.expected_version = Some(v1.clone());
    let (_, v2, _) = unwrap_written(store.remember(&upd, 1_400).unwrap());
    assert!(matches!(
        store.dismiss(&mid, &v2, None, 1_500).unwrap(),
        DismissOutcome::Dismissed { .. }
    ));

    let expected = capture_expected_memory_state(&store, &mid);
    assert_eq!(expected.supersede_target, None);

    let req = HumanEditRequest {
        memory_id: mid,
        expected_version: v1,
        category: Category::Decision,
        stance: Stance::Affirmed,
        title: "A".into(),
        body: "Mine".into(),
        reason: String::new(),
        supersede_decision: None,
        expected_state: Some(expected),
    };
    let result = store.edit_memory(&req, 1_600).unwrap();
    assert!(
        matches!(result, RememberOutcome::Written { .. }),
        "editing effective after dismissal must succeed without supersede prompt: {result:?}"
    );
}

/// Blocking #2 (`review-store.patch`, adapted per §11.4): approving a version dismissed elsewhere
/// is rejected with `StoreError::MemoryChanged` and zero writes when `expected_state` is supplied,
/// while CLI callers omitting `expected_state` preserve their existing explicit approve semantics.
#[test]
fn review_probe_other_dismissed() {
    let mut store = TruthStore::open_in_memory().unwrap();
    insert_project(&store, "p1");
    let (mid, v1, _) = unwrap_written(
        store
            .remember(&base_project_req("p1", "A", "Base"), 1_200)
            .unwrap(),
    );
    let expected_proposed = capture_expected_memory_state(&store, &mid);
    assert_eq!(expected_proposed.head_state, HeadState::Proposed);

    assert!(matches!(
        store.dismiss(&mid, &v1, None, 1_500).unwrap(),
        DismissOutcome::Dismissed { .. }
    ));
    let hash = version_content_hash(&store, &v1);

    // With `expected_state` expecting Proposed -> MemoryChanged and ZERO writes.
    let before = capture_state(&store);
    let err = store
        .approve_with_expected_state(
            &mid,
            &v1,
            &hash,
            None,
            None,
            Some(&expected_proposed),
            1_600,
        )
        .unwrap_err();
    assert!(matches!(err, StoreError::MemoryChanged));
    assert_zero_writes(&store, &before);

    // Without `expected_state` (CLI explicit approve) -> existing behavior preserved.
    let cli_res = store.approve(&mid, &v1, &hash, None, None, 1_700).unwrap();
    assert!(matches!(cli_res, crate::ApproveOutcome::Approved { .. }));
}

/// Blocking #1 (`review-store.patch`, adapted per §11.4): rebasing `expected_version` onto v2
/// (targeting Y) while `expected_state` still reflects unseen target X (or an outdated target head
/// version when effective is None) returns `StoreError::MemoryChanged` with zero writes; Y is never
/// superseded.
#[test]
fn review_probe_supersede_rebase() {
    let mut store = TruthStore::open_in_memory().unwrap();
    insert_project(&store, "p1");
    let (x, xv, _) = unwrap_written(
        store
            .remember(&base_project_req("p1", "X", "target X"), 1_000)
            .unwrap(),
    );
    approve_head(&mut store, &x, &xv, 1_100);
    let (y, yv, _) = unwrap_written(
        store
            .remember(&base_project_req("p1", "Y", "target Y"), 1_200)
            .unwrap(),
    );
    approve_head(&mut store, &y, &yv, 1_300);

    let mut prop = base_project_req("p1", "A", "Original proposal");
    prop.supersedes_memory_id = Some(x.clone());
    let (a, av, _) = unwrap_written(store.remember(&prop, 1_400).unwrap());
    store.revoke(&x, None, 1_500).unwrap();
    let seen_a_state = capture_expected_memory_state(&store, &a);
    assert_eq!(
        seen_a_state.supersede_target,
        Some(ExpectedSupersedeTarget {
            memory_id: x.clone(),
            head_version_id: xv.clone(),
            effective_version_id: None,
        })
    );

    let mut next = base_project_req("p1", "A", "Next proposal");
    next.memory_id = Some(a.clone());
    next.expected_version = Some(av.clone());
    next.supersedes_memory_id = Some(y.clone());
    let (_, bv, _) = unwrap_written(store.remember(&next, 1_600).unwrap());
    store.revoke(&y, None, 1_700).unwrap();

    // Attempt 1: original expected_version + original expected_state -> MemoryChanged, zero writes.
    let before = capture_state(&store);
    let mut req = HumanEditRequest {
        memory_id: a.clone(),
        expected_version: av,
        category: Category::Decision,
        stance: Stance::Affirmed,
        title: "A".into(),
        body: "Mine".into(),
        reason: String::new(),
        supersede_decision: Some(SupersedeDecision::Apply {
            expected_target_effective_version: None,
        }),
        expected_state: Some(seen_a_state.clone()),
    };
    assert!(matches!(
        store.edit_memory(&req, 1_800),
        Err(StoreError::MemoryChanged)
    ));
    assert_zero_writes(&store, &before);

    // Attempt 2: even if caller naively updates `expected_version` AND `head_version_id` to `bv`
    // while keeping the old `supersede_target` (X), the transaction still rejects with zero writes.
    let before = capture_state(&store);
    req.expected_version = bv.clone();
    let mut partial_state = seen_a_state;
    partial_state.head_version_id = bv.clone();
    req.expected_state = Some(partial_state);
    assert!(matches!(
        store.edit_memory(&req, 1_900),
        Err(StoreError::MemoryChanged)
    ));
    assert_zero_writes(&store, &before);
    let actual_y = store
        .open_memory(&y, None, true, 2_000)
        .unwrap()
        .unwrap()
        .superseded_by;
    assert_eq!(actual_y, None, "unseen target Y must NOT be superseded");

    // Attempt 3: even when target stays Y and Y's effective_version_id stays None, if Y's
    // head_version_id changes (yv -> yv2), stale expected_state still rejects with zero writes.
    let seen_a_with_y = capture_expected_memory_state(&store, &a);
    let mut y_upd = base_project_req("p1", "Y", "target Y revised");
    y_upd.memory_id = Some(y.clone());
    y_upd.expected_version = Some(yv);
    let (_, _yv2, _) = unwrap_written(store.remember(&y_upd, 2_050).unwrap());

    let before = capture_state(&store);
    req.expected_state = Some(seen_a_with_y);
    assert!(matches!(
        store.edit_memory(&req, 2_100),
        Err(StoreError::MemoryChanged)
    ));
    assert_zero_writes(&store, &before);
    assert_eq!(
        store
            .open_memory(&y, None, true, 2_150)
            .unwrap()
            .unwrap()
            .superseded_by,
        None
    );
}

/// §11.4 table test: every field (and supersede target subfield) of `ExpectedMemoryState` ×
/// every single-memory mutation (`approve`, `edit`, `dismiss`, `revoke`, `archive`, `restore`,
/// `pin`, `unpin`, `dismiss_archive`) rejects with `StoreError::MemoryChanged` and ZERO writes.
#[test]
fn expected_state_every_field_times_every_mutation_rejects_with_zero_writes() {
    let mut store = TruthStore::open_in_memory().unwrap();
    insert_project(&store, "p1");

    // Seed target T (effective) and memory M with:
    // - effective v1
    // - proposed head v2 declaring supersede on T
    // - open archive proposal R1
    // - pinned = false, archived = false, superseded_by = None
    let (tid, tv1, _) = unwrap_written(
        store
            .remember(&base_project_req("p1", "Target", "Target body"), 1_000)
            .unwrap(),
    );
    approve_head(&mut store, &tid, &tv1, 1_100);

    let (mid, v1, _) = unwrap_written(
        store
            .remember(&base_project_req("p1", "Main", "V1 body"), 1_200)
            .unwrap(),
    );
    approve_head(&mut store, &mid, &v1, 1_300);

    let mut upd = base_project_req("p1", "Main", "V2 body");
    upd.memory_id = Some(mid.clone());
    upd.expected_version = Some(v1.clone());
    upd.supersedes_memory_id = Some(tid.clone());
    let (_, v2, _) = unwrap_written(store.remember(&upd, 1_400).unwrap());

    assert!(matches!(
        store
            .archive(
                &ArchiveRequest {
                    memory_id: mid.clone(),
                    actor: WriteActor::Agent,
                    expected_version: Some(v2.clone()),
                    reason: "agent proposes archive".into(),
                },
                1_500,
            )
            .unwrap(),
        ArchiveOutcome::ProposedArchive { .. }
    ));

    let actual = capture_expected_memory_state(&store, &mid);
    assert_eq!(actual.head_version_id, v2);
    assert_eq!(actual.head_state, HeadState::Proposed);
    assert_eq!(actual.effective_version_id, Some(v1));
    assert!(actual.archive_proposal_review_id.is_some());
    assert!(!actual.pinned);
    assert!(!actual.archived);
    assert_eq!(actual.superseded_by, None);
    assert_eq!(
        actual.supersede_target,
        Some(ExpectedSupersedeTarget {
            memory_id: tid,
            head_version_id: tv1.clone(),
            effective_version_id: Some(tv1),
        })
    );

    let v2_hash = version_content_hash(&store, &v2);

    // Build all 11 single-field mutations of `actual`.
    let mut cases: Vec<(&'static str, ExpectedMemoryState)> = Vec::new();
    {
        let mut s = actual.clone();
        s.head_version_id = VersionId::from_raw("v-other");
        cases.push(("head_version_id", s));
    }
    {
        let mut s = actual.clone();
        s.head_state = HeadState::Dismissed;
        cases.push(("head_state", s));
    }
    {
        let mut s = actual.clone();
        s.effective_version_id = None;
        cases.push(("effective_version_id", s));
    }
    {
        let mut s = actual.clone();
        s.archive_proposal_review_id = Some(ReviewId::from_raw("rev-other"));
        cases.push(("archive_proposal_review_id_replaced", s));
    }
    {
        let mut s = actual.clone();
        s.archive_proposal_review_id = None;
        cases.push(("archive_proposal_review_id_none", s));
    }
    {
        let mut s = actual.clone();
        s.pinned = true;
        cases.push(("pinned", s));
    }
    {
        let mut s = actual.clone();
        s.archived = true;
        cases.push(("archived", s));
    }
    {
        let mut s = actual.clone();
        s.superseded_by = Some(MemoryId::from_raw("m-other"));
        cases.push(("superseded_by", s));
    }
    {
        let mut s = actual.clone();
        s.supersede_target = None;
        cases.push(("supersede_target_none", s));
    }
    {
        let mut s = actual.clone();
        s.supersede_target.as_mut().unwrap().memory_id = MemoryId::from_raw("m-other-target");
        cases.push(("supersede_target.memory_id", s));
    }
    {
        let mut s = actual.clone();
        s.supersede_target.as_mut().unwrap().head_version_id = VersionId::from_raw("v-other-head");
        cases.push(("supersede_target.head_version_id", s));
    }
    {
        let mut s = actual.clone();
        s.supersede_target.as_mut().unwrap().effective_version_id = None;
        cases.push(("supersede_target.effective_version_id", s));
    }

    let run_all_nine_expect_changed = |store: &mut TruthStore,
                                       target_mid: &MemoryId,
                                       wrong: &ExpectedMemoryState,
                                       label: &str| {
        let before = capture_state(store);

        let r = store.approve_with_expected_state(
            target_mid,
            &v2,
            &v2_hash,
            Some(&SupersedeDecision::Decline),
            None,
            Some(wrong),
            2_000,
        );
        assert!(
            matches!(r, Err(StoreError::MemoryChanged)),
            "approve must reject mismatch `{label}`, got {r:?}"
        );
        assert_zero_writes(store, &before);

        let r = store.edit_memory(
            &HumanEditRequest {
                memory_id: target_mid.clone(),
                expected_version: v2.clone(),
                category: Category::Decision,
                stance: Stance::Affirmed,
                title: "Main edited".into(),
                body: "Edited body".into(),
                reason: "edit".into(),
                supersede_decision: Some(SupersedeDecision::Decline),
                expected_state: Some(wrong.clone()),
            },
            2_001,
        );
        assert!(
            matches!(r, Err(StoreError::MemoryChanged)),
            "edit must reject mismatch `{label}`, got {r:?}"
        );
        assert_zero_writes(store, &before);

        let r = store.dismiss_with_expected_state(target_mid, &v2, None, Some(wrong), 2_002);
        assert!(
            matches!(r, Err(StoreError::MemoryChanged)),
            "dismiss must reject mismatch `{label}`, got {r:?}"
        );
        assert_zero_writes(store, &before);

        let r = store.revoke_with_expected_state(target_mid, None, Some(wrong), 2_003);
        assert!(
            matches!(r, Err(StoreError::MemoryChanged)),
            "revoke must reject mismatch `{label}`, got {r:?}"
        );
        assert_zero_writes(store, &before);

        let r = store.archive_with_expected_state(
            &ArchiveRequest {
                memory_id: target_mid.clone(),
                actor: WriteActor::Human,
                expected_version: Some(v2.clone()),
                reason: "archive".into(),
            },
            Some(wrong),
            2_004,
        );
        assert!(
            matches!(r, Err(StoreError::MemoryChanged)),
            "archive must reject mismatch `{label}`, got {r:?}"
        );
        assert_zero_writes(store, &before);

        let r = store.restore_with_expected_state(target_mid, None, Some(wrong), 2_005);
        assert!(
            matches!(r, Err(StoreError::MemoryChanged)),
            "restore must reject mismatch `{label}`, got {r:?}"
        );
        assert_zero_writes(store, &before);

        let r = store.pin_with_expected_state(target_mid, None, Some(wrong), 2_006);
        assert!(
            matches!(r, Err(StoreError::MemoryChanged)),
            "pin must reject mismatch `{label}`, got {r:?}"
        );
        assert_zero_writes(store, &before);

        let r = store.unpin_with_expected_state(target_mid, None, Some(wrong), 2_007);
        assert!(
            matches!(r, Err(StoreError::MemoryChanged)),
            "unpin must reject mismatch `{label}`, got {r:?}"
        );
        assert_zero_writes(store, &before);

        let r = store.dismiss_archive_with_expected_state(target_mid, None, Some(wrong), 2_008);
        assert!(
            matches!(r, Err(StoreError::MemoryChanged)),
            "dismiss_archive must reject mismatch `{label}`, got {r:?}"
        );
        assert_zero_writes(store, &before);
    };

    for (label, wrong) in &cases {
        run_all_nine_expect_changed(&mut store, &mid, wrong, label);
    }

    // Missing / purged memory with expected_state also rejects with MemoryChanged & zero writes.
    let missing = MemoryId::from_raw("m-vanished");
    run_all_nine_expect_changed(&mut store, &missing, &actual, "memory_missing");
}

/// Blocking #10: `memory_history_for_version` returns the session anchor belonging to the requested
/// version, not a dismissed head from another session.
#[test]
fn memory_history_for_version_returns_anchor_of_requested_version() {
    let mut store = TruthStore::open_in_memory().unwrap();
    insert_project(&store, "p1");

    insert_session_event(
        &store,
        &EventSeed {
            id: "ev-s1",
            dedupe_key: "dk-s1",
            provider: "claude_code",
            native_session_id: "ns-1",
            project_id: Some("p1"),
            role: TranscriptRole::User,
            author_kind: AuthorKind::Human,
            text: "Message from session 1",
            quoted_spans: &[],
            occurred_at: Some(1_000),
        },
    );
    insert_session_event(
        &store,
        &EventSeed {
            id: "ev-s2",
            dedupe_key: "dk-s2",
            provider: "codex",
            native_session_id: "ns-2",
            project_id: Some("p1"),
            role: TranscriptRole::User,
            author_kind: AuthorKind::Human,
            text: "Message from session 2",
            quoted_spans: &[],
            occurred_at: Some(2_000),
        },
    );

    let mut req1 = base_project_req("p1", "Rule", "V1 body");
    req1.provider = Some("claude_code".into());
    req1.native_session_id = Some("ns-1".into());
    let (mid, v1, _) = unwrap_written(store.remember(&req1, 1_100).unwrap());
    approve_head(&mut store, &mid, &v1, 1_200);

    let mut req2 = base_project_req("p1", "Rule", "V2 body");
    req2.memory_id = Some(mid.clone());
    req2.expected_version = Some(v1.clone());
    req2.provider = Some("codex".into());
    req2.native_session_id = Some("ns-2".into());
    let (_, v2, _) = unwrap_written(store.remember(&req2, 2_100).unwrap());
    store.dismiss(&mid, &v2, None, 2_200).unwrap();

    // Requesting anchor for effective v1 returns session 1 / ev-s1 (NOT session 2!).
    let MemoryHistoryOutcome::Found(hist_v1) =
        store.memory_history_for_version(&mid, Some(&v1)).unwrap()
    else {
        panic!("expected history for v1");
    };
    assert_eq!(hist_v1.anchor_version_id, Some(v1));
    assert_eq!(
        hist_v1.anchor.as_ref().map(|a| a.event_id.as_str()),
        Some("ev-s1")
    );

    // Requesting anchor for head v2 returns session 2 / ev-s2.
    let MemoryHistoryOutcome::Found(hist_v2) =
        store.memory_history_for_version(&mid, Some(&v2)).unwrap()
    else {
        panic!("expected history for v2");
    };
    assert_eq!(hist_v2.anchor_version_id, Some(v2.clone()));
    assert_eq!(
        hist_v2.anchor.as_ref().map(|a| a.event_id.as_str()),
        Some("ev-s2")
    );
    assert_ne!(
        hist_v1.anchor.as_ref().map(|a| &a.session_id),
        hist_v2.anchor.as_ref().map(|a| &a.session_id)
    );

    // Default `memory_history` (None) still anchors head v2.
    let MemoryHistoryOutcome::Found(hist_default) = store.memory_history(&mid).unwrap() else {
        panic!("expected default history");
    };
    assert_eq!(hist_default.anchor_version_id, Some(v2));
    assert_eq!(
        hist_default.anchor.as_ref().map(|a| a.event_id.as_str()),
        Some("ev-s2")
    );
}
