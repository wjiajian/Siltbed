//! Store-layer acceptance tests for Project Page queries (`TruthStore::query_page_snapshot`, §9):
//! - Uses `ix_memories_boot` with zero full-table scans (`EXPLAIN QUERY PLAN`).
//! - Excludes proposed, dismissed, archived, superseded, expired, not-yet-valid, past `valid_to`,
//!   proposed handoff, and other-project memories (each verified against a positive control).
//! - Live L1 re-verification for `human_verbatim`: appears when matched, disappears immediately
//!   when L1 evidence no longer verifies.
//! - Hard-deleted (`purge_planned`) memory disappears immediately.
//! - Pending review count reflects scoped pending memories accurately.

use rusqlite::params;
use siltbed_core::ids::{EventId, ProjectId};
use siltbed_core::model::{AuthorKind, Category, EffectiveBasis, Lifecycle, Scope};
use siltbed_core::page::{PageTarget, render_page_agent, render_page_human};
use siltbed_core::trust::WriteActor;

use super::{approve_head, base_project_req, insert_event, insert_project, unwrap_written};
use crate::queries::PAGE_SCOPE_SQL;
use crate::types::{ApplyEvidenceVerificationRequest, EvidenceMatchInput, SupersedeDecision};
use crate::{
    ArchiveOutcome, ArchiveRequest, DismissOutcome, PurgeOutcome, PurgePlanOutcome, PurgeTarget,
    TruthStore,
};

#[test]
fn page_scope_query_uses_ix_memories_boot_without_full_table_scan() {
    let store = TruthStore::open_in_memory().unwrap();
    insert_project(&store, "p1");

    let plan_sql = format!("EXPLAIN QUERY PLAN {PAGE_SCOPE_SQL}");
    let mut stmt = store.connection().prepare(&plan_sql).unwrap();
    let lines: Vec<String> = stmt
        .query_map(params!["project", "p1", 5_000_i64], |r| {
            r.get::<_, String>(3)
        })
        .unwrap()
        .map(Result::unwrap)
        .collect();

    assert!(!lines.is_empty(), "empty EXPLAIN QUERY PLAN");
    assert!(
        lines.iter().any(|l| l.contains("ix_memories_boot")),
        "expected PAGE_SCOPE_SQL to use ix_memories_boot, got: {lines:?}"
    );
    for line in &lines {
        let bare_scan = line.starts_with("SCAN ")
            && !line.contains("USING INDEX")
            && !line.contains("USING COVERING INDEX");
        assert!(
            !bare_scan,
            "unexpected full-table scan in PAGE_SCOPE_SQL: {lines:?}"
        );
    }
}

#[test]
#[allow(clippy::too_many_lines)]
fn page_snapshot_excludes_ineligible_other_project_and_purged_memories_with_positive_controls() {
    let mut store = TruthStore::open_in_memory().unwrap();
    insert_project(&store, "p1");
    insert_project(&store, "p2");

    let now = 50_000_i64;

    // 1. Positive control: active approved project + global + approved handoff DO appear.
    let mut active_p1 = base_project_req("p1", "ACTIVE_P1_DECISION", "Use SQLite WAL mode.");
    active_p1.category = Category::Decision;
    active_p1.topic_key = Some("db/wal".into());
    let (m_active, v_active, _) = unwrap_written(store.remember(&active_p1, 10_000).unwrap());
    approve_head(&mut store, &m_active, &v_active, 10_100);

    let mut active_global = base_project_req("p1", "ACTIVE_GLOBAL_PREF", "Prefer concise answers.");
    active_global.scope = Scope::Global;
    active_global.project_id = None;
    active_global.origin_project_id = Some(ProjectId::from_raw("p1"));
    active_global.category = Category::Preference;
    let (m_global, v_global, _) = unwrap_written(store.remember(&active_global, 10_200).unwrap());
    approve_head(&mut store, &m_global, &v_global, 10_300);

    let mut approved_handoff =
        base_project_req("p1", "APPROVED_HANDOFF_TITLE", "Approved handoff body.");
    approved_handoff.lifecycle = Lifecycle::Handoff;
    approved_handoff.expires_at = Some(now + 100_000);
    let (m_app_ho, v_app_ho, _) =
        unwrap_written(store.remember(&approved_handoff, 10_400).unwrap());
    approve_head(&mut store, &m_app_ho, &v_app_ho, 10_500);

    // 2. Other project's active memory (prove it appears for p2, NOT for p1).
    let other_p2 = base_project_req("p2", "OTHER_PROJECT_SECRET", "Belongs strictly to p2.");
    let (m_p2, v_p2, _) = unwrap_written(store.remember(&other_p2, 10_600).unwrap());
    approve_head(&mut store, &m_p2, &v_p2, 10_700);

    let snap_p2 = store
        .query_page_snapshot(Some(&ProjectId::from_raw("p2")), now, true)
        .unwrap();
    assert!(
        snap_p2
            .entries
            .iter()
            .any(|e| e.title == "OTHER_PROJECT_SECRET"),
        "positive control: p2 memory must appear on p2 page"
    );

    // 3. Proposed durable + proposed handoff (not approved -> excluded, counted as pending!).
    let prop_dur = base_project_req("p1", "EXCLUDED_PROPOSED_DURABLE", "Still pending.");
    let _ = unwrap_written(store.remember(&prop_dur, 11_000).unwrap());

    let mut prop_ho = base_project_req("p1", "EXCLUDED_PROPOSED_HANDOFF", "Unapproved handoff.");
    prop_ho.lifecycle = Lifecycle::Handoff;
    prop_ho.expires_at = Some(now + 100_000);
    let _ = unwrap_written(store.remember(&prop_ho, 11_100).unwrap());

    // Also create a pending memory in p2 to confirm p1's scoped pending count excludes p2.
    let prop_p2 = base_project_req("p2", "P2_PENDING_ONLY", "Pending in p2.");
    let _ = unwrap_written(store.remember(&prop_p2, 11_150).unwrap());

    // 4. Dismissed memory (excluded).
    let dis_req = base_project_req("p1", "EXCLUDED_DISMISSED", "Dismissed content.");
    let (m_dis, v_dis, _) = unwrap_written(store.remember(&dis_req, 11_200).unwrap());
    assert!(matches!(
        store.dismiss(&m_dis, &v_dis, Some("no"), 11_250).unwrap(),
        DismissOutcome::Dismissed { .. }
    ));

    // 5. Archived memory (positive control BEFORE archive, then excluded AFTER archive).
    let arch_req = base_project_req("p1", "EXCLUDED_ARCHIVED", "Will be archived.");
    let (m_arch, v_arch, _) = unwrap_written(store.remember(&arch_req, 11_300).unwrap());
    approve_head(&mut store, &m_arch, &v_arch, 11_350);
    let snap_before_arch = store
        .query_page_snapshot(Some(&ProjectId::from_raw("p1")), now, false)
        .unwrap();
    assert!(
        snap_before_arch
            .entries
            .iter()
            .any(|e| e.title == "EXCLUDED_ARCHIVED")
    );
    assert!(matches!(
        store
            .archive(
                &ArchiveRequest {
                    memory_id: m_arch,
                    actor: WriteActor::Human,
                    expected_version: Some(v_arch),
                    reason: "done".into(),
                },
                11_400
            )
            .unwrap(),
        ArchiveOutcome::Archived { .. }
    ));

    // 6. Superseded memory (positive control BEFORE supersede, then excluded AFTER supersede).
    let old_req = base_project_req("p1", "EXCLUDED_SUPERSEDED", "Old approach.");
    let (m_old, v_old, _) = unwrap_written(store.remember(&old_req, 11_500).unwrap());
    approve_head(&mut store, &m_old, &v_old, 11_550);
    let snap_before_sup = store
        .query_page_snapshot(Some(&ProjectId::from_raw("p1")), now, false)
        .unwrap();
    assert!(
        snap_before_sup
            .entries
            .iter()
            .any(|e| e.title == "EXCLUDED_SUPERSEDED")
    );

    let mut new_req = base_project_req("p1", "NEW_SUPERSEDING_RULE", "New approach.");
    new_req.supersedes_memory_id = Some(m_old);
    let (m_new, v_new, _) = unwrap_written(store.remember(&new_req, 11_600).unwrap());
    let detail = store
        .open_memory(&m_new, Some(&v_new), true, 11_650)
        .unwrap()
        .unwrap();
    let _ = store
        .approve(
            &m_new,
            &v_new,
            &detail.version.content_hash,
            Some(&SupersedeDecision::Apply {
                expected_target_effective_version: Some(v_old),
            }),
            Some("replace"),
            11_700,
        )
        .unwrap();

    // 7. Expired memory (`expires_at <= now`), future memory (`valid_from > now`), past `valid_to`.
    let mut exp_req = base_project_req("p1", "EXCLUDED_EXPIRED", "Expired.");
    exp_req.expires_at = Some(now);
    let (m_exp, v_exp, _) = unwrap_written(store.remember(&exp_req, 12_000).unwrap());
    approve_head(&mut store, &m_exp, &v_exp, 12_050);

    let mut fut_req = base_project_req("p1", "EXCLUDED_FUTURE", "Not yet valid.");
    fut_req.valid_from = Some(now + 100);
    let (m_fut, v_fut, _) = unwrap_written(store.remember(&fut_req, 12_100).unwrap());
    approve_head(&mut store, &m_fut, &v_fut, 12_150);

    let mut past_req = base_project_req("p1", "EXCLUDED_PAST_VALID_TO", "No longer valid.");
    past_req.valid_to = Some(now);
    let (m_past, v_past, _) = unwrap_written(store.remember(&past_req, 12_200).unwrap());
    approve_head(&mut store, &m_past, &v_past, 12_250);

    // Positive control for time window: at t = now - 1, expired & past_valid_to ARE active;
    // at t = now + 100, future IS active!
    let snap_earlier = store
        .query_page_snapshot(Some(&ProjectId::from_raw("p1")), now - 1, false)
        .unwrap();
    assert!(
        snap_earlier
            .entries
            .iter()
            .any(|e| e.title == "EXCLUDED_EXPIRED")
    );
    assert!(
        snap_earlier
            .entries
            .iter()
            .any(|e| e.title == "EXCLUDED_PAST_VALID_TO")
    );
    let snap_later = store
        .query_page_snapshot(Some(&ProjectId::from_raw("p1")), now + 100, false)
        .unwrap();
    assert!(
        snap_later
            .entries
            .iter()
            .any(|e| e.title == "EXCLUDED_FUTURE")
    );

    // Verify p1 snapshot at `now`.
    let snap = store
        .query_page_snapshot(Some(&ProjectId::from_raw("p1")), now, true)
        .unwrap();
    let titles: Vec<&str> = snap.entries.iter().map(|e| e.title.as_str()).collect();
    assert!(titles.contains(&"ACTIVE_P1_DECISION"));
    assert!(titles.contains(&"ACTIVE_GLOBAL_PREF"));
    assert!(titles.contains(&"APPROVED_HANDOFF_TITLE"));
    assert!(titles.contains(&"NEW_SUPERSEDING_RULE"));
    assert_eq!(titles.len(), 4, "unexpected entries: {titles:?}");
    assert!(!titles.contains(&"OTHER_PROJECT_SECRET"));
    assert!(!titles.contains(&"EXCLUDED_PROPOSED_DURABLE"));
    assert!(!titles.contains(&"EXCLUDED_PROPOSED_HANDOFF"));
    assert!(!titles.contains(&"EXCLUDED_DISMISSED"));
    assert!(!titles.contains(&"EXCLUDED_ARCHIVED"));
    assert!(!titles.contains(&"EXCLUDED_SUPERSEDED"));
    assert!(!titles.contains(&"EXCLUDED_EXPIRED"));
    assert!(!titles.contains(&"EXCLUDED_FUTURE"));
    assert!(!titles.contains(&"EXCLUDED_PAST_VALID_TO"));
    // Scoped pending reviews for p1 + global = 2 (prop_dur + prop_ho; excludes prop_p2!).
    assert_eq!(snap.pending_reviews, 2);

    // 8. Hard delete (`purge_planned`) removes memory immediately.
    let target = PurgeTarget::Memory(m_active);
    let plan = match store.plan_purge(&target).unwrap() {
        PurgePlanOutcome::Planned(p) => p,
        PurgePlanOutcome::NotFound => panic!("expected planned purge, got NotFound"),
    };
    assert!(matches!(
        store
            .purge_planned(&target, &plan.plan_token, now + 10)
            .unwrap(),
        PurgeOutcome::Purged(_)
    ));
    let snap_after_purge = store
        .query_page_snapshot(Some(&ProjectId::from_raw("p1")), now + 10, true)
        .unwrap();
    assert!(
        !snap_after_purge
            .entries
            .iter()
            .any(|e| e.title == "ACTIVE_P1_DECISION"),
        "hard-deleted memory must disappear immediately"
    );
    assert_eq!(snap_after_purge.entries.len(), 3);
}

#[test]
fn page_snapshot_live_reverification_of_human_verbatim_drops_mismatched_entries() {
    let mut store = TruthStore::open_in_memory().unwrap();
    insert_project(&store, "p1");

    let quote = "Always run fmt, clippy, and workspace tests before merging.";
    insert_event(&store, "ev-v1", "dk-v1", AuthorKind::Human, quote, &[]);
    let mut req = base_project_req("p1", "VERBATIM_TITLE_DO_NOT_LEAK", quote);
    req.quote = Some(quote.into());
    let (mid, vid, _) = unwrap_written(store.remember(&req, 10_000).unwrap());
    let _ = store
        .apply_evidence_verification(
            &ApplyEvidenceVerificationRequest {
                version_id: vid.clone(),
                ord: 0,
                outcome: EvidenceMatchInput::Matched {
                    event_id: EventId::from_raw("ev-v1"),
                },
            },
            10_100,
        )
        .unwrap();

    // Positive control: live evidence matches -> appears in snapshot, human sees title/body,
    // agent sees ONLY verified quote (never title).
    let snap_ok = store
        .query_page_snapshot(Some(&ProjectId::from_raw("p1")), 12_000, false)
        .unwrap();
    assert_eq!(snap_ok.entries.len(), 1);
    assert_eq!(
        snap_ok.entries[0].effective_basis,
        Some(EffectiveBasis::HumanVerbatim)
    );
    let target = PageTarget::Project {
        project_id: "p1".into(),
        project_name: snap_ok.project_name.clone().unwrap(),
    };
    let human = render_page_human(&snap_ok.entries, &target, 0, 12_000);
    assert!(human.text.contains("VERBATIM_TITLE_DO_NOT_LEAK"));
    assert!(human.text.contains("原话生效"));

    let agent = render_page_agent(&snap_ok.entries, &target, 4_000, 12_000);
    assert!(agent.text.contains(quote));
    assert!(!agent.text.contains("VERBATIM_TITLE_DO_NOT_LEAK"));

    // Tamper with stored evidence_stamp so live re-verification fails -> entry disappears completely!
    store
        .connection()
        .execute(
            "UPDATE memory_evidence SET evidence_stamp = zeroblob(32) WHERE version_id = ?1",
            params![vid.as_str()],
        )
        .unwrap();
    let snap_tampered = store
        .query_page_snapshot(Some(&ProjectId::from_raw("p1")), 12_000, false)
        .unwrap();
    assert!(
        snap_tampered.entries.is_empty(),
        "mismatched human_verbatim must be omitted completely: {:?}",
        snap_tampered.entries
    );
    let agent_tampered = render_page_agent(&snap_tampered.entries, &target, 4_000, 12_000);
    assert!(!agent_tampered.text.contains(mid.as_str()));
    assert!(!agent_tampered.text.contains(quote));
}
