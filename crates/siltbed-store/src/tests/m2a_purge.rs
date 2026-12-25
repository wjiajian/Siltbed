//! Comprehensive §3.10 & §4 M2a truth-store hard-deletion tests:
//! all four target kinds, plan == execute, `NotFound` zero writes, tombstones blocking
//! event/session/fork/memory resurrection (both Agent & Human `RejectedPurged`),
//! superseded-target archiving (`superseder_purged`), quote copy clearing vs bound-elsewhere
//! preservation, issue scrubbing, project shell scrubbing,
//! and zero-byte residue scanning across `store.db` + `-wal` + `-shm`.

use std::collections::HashMap;

use serde_json::json;
use siltbed_core::ids::{EventId, MemoryId, ProjectId, SessionId};
use siltbed_core::ingest::{IngestIssue, SourceCursor, ToolAction, derive_session_id};
use siltbed_core::model::{RefKind, Scope};
use siltbed_core::trust::WriteActor;

use super::m2a_boundaries::{drain_verify, verified};
use super::m2a_ingest::{
    full_snapshot, make_cursor, make_event, make_session, scan_dir_for_needle, unwrap_resolved,
};
use super::{approve_head, base_project_req, insert_project, total_changes, unwrap_written};
use crate::{
    IngestBatch, IngestOutcome, MemoryRefInput, ProjectIdentity, PurgeOutcome, PurgePlanOutcome,
    PurgeTarget, RememberOutcome, RetainedMemoryReason, SUPERSEDER_PURGED_REASON,
    SupersedeDecision, TruthStore,
};

fn create_proj(store: &mut TruthStore, name: Option<&str>, cwd: &str, now_ms: i64) -> ProjectId {
    unwrap_resolved(
        store
            .ensure_project(
                &ProjectIdentity {
                    name: name.map(ToString::to_string),
                    cwd: Some(cwd.into()),
                    ..ProjectIdentity::default()
                },
                now_ms,
            )
            .unwrap(),
    )
    .project_id
}

#[test]
fn m2a_purge_not_found_is_zero_writes_for_all_four_targets() {
    let mut store = TruthStore::open_in_memory().unwrap();
    let before = (full_snapshot(&store), total_changes(&store));

    for target in [
        PurgeTarget::Memory(MemoryId::from_raw("missing-m")),
        PurgeTarget::Event(EventId::from_raw("missing-e")),
        PurgeTarget::Session(SessionId::from_raw("missing-s")),
        PurgeTarget::Project(ProjectId::from_raw("missing-p")),
    ] {
        assert_eq!(
            store.plan_purge(&target).unwrap(),
            PurgePlanOutcome::NotFound
        );
        assert_eq!(store.purge(&target, 1_000).unwrap(), PurgeOutcome::NotFound);
    }
    assert_eq!((full_snapshot(&store), total_changes(&store)), before);
}

#[test]
fn m2a_purge_memory_blocks_agent_and_human_remember_and_archives_superseded_targets() {
    let mut store = TruthStore::open_in_memory().unwrap();
    let pid = create_proj(&mut store, None, "/repo/pm", 1_000);

    let mut r1 = base_project_req(pid.as_str(), "Old DB rule", "Use legacy mode");
    r1.topic_key = Some("db/mode".into());
    let (m1, v1, _) = unwrap_written(store.remember(&r1, 2_000).unwrap());
    approve_head(&mut store, &m1, &v1, 2_100);

    let mut r2 = base_project_req(pid.as_str(), "New DB rule", "Always use WAL mode");
    r2.topic_key = Some("db/mode-v2".into());
    r2.supersedes_memory_id = Some(m1.clone());
    r2.idempotency_key = Some("idem-m2".into());
    let (m2, v2, _) = unwrap_written(store.remember(&r2, 2_200).unwrap());
    let v2_hash: [u8; 32] = store
        .connection()
        .query_row(
            "SELECT content_hash FROM memory_versions WHERE id = ?1",
            [v2.as_str()],
            |r| r.get::<_, Vec<u8>>(0),
        )
        .unwrap()
        .try_into()
        .unwrap();
    let _ = store
        .approve(
            &m2,
            &v2,
            &v2_hash,
            Some(&SupersedeDecision::Apply {
                expected_target_effective_version: Some(v1),
            }),
            Some("switch"),
            2_300,
        )
        .unwrap();

    let mut r2b = base_project_req(pid.as_str(), "New DB rule v2", "Always use WAL + FULL");
    r2b.topic_key = Some("db/mode-v2".into());
    r2b.memory_id = Some(m2.clone());
    r2b.expected_version = Some(v2);
    let _ = unwrap_written(store.remember(&r2b, 2_400).unwrap());

    let before_plan = (full_snapshot(&store), total_changes(&store));
    let PurgePlanOutcome::Planned(plan) =
        store.plan_purge(&PurgeTarget::Memory(m2.clone())).unwrap()
    else {
        panic!("expected plan");
    };
    assert_eq!((full_snapshot(&store), total_changes(&store)), before_plan);
    assert_eq!(plan.memories_to_delete, 1);
    assert_eq!(plan.superseded_to_archive, vec![m1.clone()]);

    let PurgeOutcome::Purged(report) = store.purge(&PurgeTarget::Memory(m2), 3_000).unwrap() else {
        panic!("expected purged");
    };
    assert_eq!(report.memories_deleted, plan.memories_to_delete);
    assert_eq!(report.superseded_archived, plan.superseded_to_archive);
    assert!(report.tombstones_written >= 3);
    assert!(report.commit_seq.is_some());

    let (m1_arch, m1_sup): (Option<i64>, Option<String>) = store
        .connection()
        .query_row(
            "SELECT archived_at, superseded_by FROM memories WHERE id = ?1",
            [m1.as_str()],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!((m1_arch, m1_sup), (Some(3_000), None));
    let (rev_action, rev_actor, rev_reason): (String, String, Option<String>) = store
        .connection()
        .query_row(
            "SELECT action, actor, reason FROM memory_reviews WHERE memory_id = ?1 ORDER BY seq DESC LIMIT 1",
            [m1.as_str()],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .unwrap();
    assert_eq!(
        (
            rev_action.as_str(),
            rev_actor.as_str(),
            rev_reason.as_deref()
        ),
        ("archive", "daemon", Some(SUPERSEDER_PURGED_REASON))
    );

    let before_reject = (full_snapshot(&store), total_changes(&store));
    assert_eq!(
        store.remember(&r2, 4_000).unwrap(),
        RememberOutcome::RejectedPurged
    );
    let mut r2_human = r2;
    r2_human.actor = WriteActor::Human;
    assert_eq!(
        store.remember(&r2_human, 4_100).unwrap(),
        RememberOutcome::RejectedPurged
    );
    assert_eq!(
        store.remember(&r2b, 4_200).unwrap(),
        RememberOutcome::RejectedPurged
    );
    assert_eq!(
        (full_snapshot(&store), total_changes(&store)),
        before_reject
    );
}

struct ForkFixture {
    b1: IngestBatch,
    b2: IngestBatch,
    m_verb: MemoryId,
    m_app: MemoryId,
    v_app: siltbed_core::ids::VersionId,
    m_pend: MemoryId,
    m_elsewhere: MemoryId,
    v_elsewhere: siltbed_core::ids::VersionId,
    q_shared: &'static str,
}

fn seed_fork_batches(
    store: &mut TruthStore,
    pid: &ProjectId,
    q_del: &str,
    q_shared: &str,
) -> (IngestBatch, IngestBatch) {
    let mut s_parent = make_session("s-parent");
    s_parent.project_id = Some(pid.clone());
    let mut ev1 = make_event("claude_code", "s-parent", "dk-ev1", 0, q_del);
    ev1.occurred_at = Some(9_500);
    let mut ev_shared = make_event("claude_code", "s-parent", "dk-shared", 1, q_shared);
    ev_shared.occurred_at = Some(9_600);
    let b1 = IngestBatch {
        provider: "claude_code".into(),
        locator: "/logs/s-parent.jsonl".into(),
        expected_cursor: None,
        next_cursor: SourceCursor {
            byte_offset: 50,
            item: 0,
        },
        fingerprint: None,
        parser_version: 1,
        author_rule_version: 1,
        file: None,
        reread: false,
        sessions: vec![s_parent],
        events: vec![ev1, ev_shared],
        issues: vec![IngestIssue {
            native_session_id: "s-parent".into(),
            position: "line:5".into(),
            reason: "warn".into(),
            line_type: None,
            shape: None,
            byte_len: 10,
        }],
    };
    assert!(matches!(
        store.ingest_batch(&b1, 9_700).unwrap(),
        IngestOutcome::Applied(_)
    ));

    let mut s_child = make_session("s-child");
    s_child.project_id = Some(pid.clone());
    s_child.parent_native_session_id = Some("s-parent".into());
    let mut ev_fork_link = make_event("claude_code", "s-child", "dk-shared", 0, q_shared);
    ev_fork_link.occurred_at = Some(9_600);
    let mut s_other = make_session("s-other");
    s_other.project_id = Some(pid.clone());
    let mut ev_other = make_event("claude_code", "s-other", "dk-other", 0, q_shared);
    ev_other.occurred_at = Some(9_650);
    let b2 = IngestBatch {
        provider: "claude_code".into(),
        locator: "/logs/s-fork.jsonl".into(),
        expected_cursor: None,
        next_cursor: SourceCursor {
            byte_offset: 80,
            item: 0,
        },
        fingerprint: None,
        parser_version: 1,
        author_rule_version: 1,
        file: None,
        reread: false,
        sessions: vec![s_child],
        events: vec![ev_fork_link],
        issues: Vec::new(),
    };
    let other = IngestBatch {
        locator: "/logs/s-other.jsonl".into(),
        sessions: vec![s_other],
        events: vec![ev_other],
        ..b2.clone()
    };
    for batch in [&b2, &other] {
        assert!(matches!(
            store.ingest_batch(batch, 9_800).unwrap(),
            IngestOutcome::Applied(_)
        ));
    }
    (b1, b2)
}

fn setup_session_fork_purge_fixture(store: &mut TruthStore) -> ForkFixture {
    let pid = create_proj(store, None, "/repo/pe", 1_000);
    let q_del = "记住，以后禁止在测试里使用固定端口。";
    let q_shared = "Always run cargo fmt before opening a pull request.";
    let (b1, b2) = seed_fork_batches(store, &pid, q_del, q_shared);

    let mut req_a = base_project_req(pid.as_str(), "Verb A", q_del);
    req_a.native_session_id = Some("s-parent".into());
    req_a.quote = Some(q_del.into());
    let (m_verb, v_verb, _) = unwrap_written(store.remember(&req_a, 10_000).unwrap());
    assert_eq!(verified(store, &v_verb, 10_050).promoted, 1);

    let mut req_b = base_project_req(pid.as_str(), "App B", "Summary B without verbatim text");
    req_b.native_session_id = Some("s-parent".into());
    req_b.quote = Some(q_del.into());
    let (m_app, v_app, _) = unwrap_written(store.remember(&req_b, 10_100).unwrap());
    approve_head(store, &m_app, &v_app, 10_150);
    assert_eq!(verified(store, &v_app, 10_160).matched_not_promoted, 1);

    let mut req_c = base_project_req(pid.as_str(), "Pending C", "Summary C");
    req_c.native_session_id = Some("nonexistent-sess".into());
    req_c.quote = Some(q_del.into());
    let (m_pend, _, _) = unwrap_written(store.remember(&req_c, 10_200).unwrap());

    let mut req_d = base_project_req(pid.as_str(), "Other D", q_shared);
    req_d.native_session_id = Some("s-other".into());
    req_d.quote = Some(q_shared.into());
    let (m_elsewhere, v_elsewhere, _) = unwrap_written(store.remember(&req_d, 10_300).unwrap());
    assert_eq!(verified(store, &v_elsewhere, 10_350).promoted, 1);

    ForkFixture {
        b1,
        b2,
        m_verb,
        m_app,
        v_app,
        m_pend,
        m_elsewhere,
        v_elsewhere,
        q_shared,
    }
}

fn assert_fork_rescan_blocked(store: &mut TruthStore, fx: ForkFixture) {
    let cur1_val: serde_json::Value = serde_json::from_str(
        &store
            .connection()
            .query_row(
                "SELECT cursor FROM sources WHERE locator = '/logs/s-parent.jsonl'",
                [],
                |r| r.get::<_, String>(0),
            )
            .unwrap(),
    )
    .unwrap();
    assert_eq!(cur1_val["byte_offset"], 50);

    let b_rescan_parent = IngestBatch {
        expected_cursor: Some(serde_json::from_value(cur1_val).unwrap()),
        next_cursor: make_cursor(100),
        ..fx.b1
    };
    assert!(matches!(
        store.ingest_batch(&b_rescan_parent, 12_000).unwrap(),
        IngestOutcome::Applied(r)
            if r.skipped_tombstoned_sessions == 1
                && r.skipped_tombstoned_events == 2
                && r.skipped_tombstoned_issues == 1
                && r.events_inserted == 0
    ));

    let cur2: SourceCursor = serde_json::from_str(
        &store
            .connection()
            .query_row(
                "SELECT cursor FROM sources WHERE locator = '/logs/s-fork.jsonl'",
                [],
                |r| r.get::<_, String>(0),
            )
            .unwrap(),
    )
    .unwrap();
    let b_rescan_fork = IngestBatch {
        expected_cursor: Some(cur2),
        next_cursor: make_cursor(120),
        sessions: vec![make_session("s-child")],
        events: vec![make_event(
            "claude_code",
            "s-child",
            "dk-shared",
            0,
            fx.q_shared,
        )],
        issues: Vec::new(),
        ..fx.b2
    };
    assert!(matches!(
        store.ingest_batch(&b_rescan_fork, 12_100).unwrap(),
        IngestOutcome::Applied(r) if r.skipped_tombstoned_events == 1 && r.events_inserted == 0
    ));
}

fn assert_fork_evidence_states(store: &TruthStore, fx: &ForkFixture, s_child_id: &SessionId) {
    for mid in [&fx.m_verb, &fx.m_pend] {
        let exists: i64 = store
            .connection()
            .query_row(
                "SELECT count(*) FROM memories WHERE id = ?1",
                [mid.as_str()],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(exists, 0);
    }

    let (st, q): (String, Option<String>) = store
        .connection()
        .query_row(
            "SELECT source_state, quote FROM memory_evidence WHERE version_id = ?1 AND ord = 0",
            [fx.v_app.as_str()],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!((st.as_str(), q), ("purged", None));
    let (else_st, else_eid): (String, Option<String>) = store
        .connection()
        .query_row(
            "SELECT source_state, event_id FROM memory_evidence WHERE version_id = ?1 AND ord = 0",
            [fx.v_elsewhere.as_str()],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!(
        (else_st.as_str(), else_eid.as_deref()),
        ("matched", Some(super::event_id(store, "dk-other").as_str()))
    );

    let child_parent: Option<String> = store
        .connection()
        .query_row(
            "SELECT parent_session_id FROM sessions WHERE id = ?1",
            [s_child_id.as_str()],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(child_parent, None);
}

#[test]
fn m2a_purge_event_session_fork_quote_copies_and_bound_elsewhere_preservation() {
    let mut store = TruthStore::open_in_memory().unwrap();
    let fx = setup_session_fork_purge_fixture(&mut store);
    let s_parent_id = derive_session_id("claude_code", "s-parent");
    let s_child_id = derive_session_id("claude_code", "s-child");

    let PurgePlanOutcome::Planned(plan) = store
        .plan_purge(&PurgeTarget::Session(s_parent_id.clone()))
        .unwrap()
    else {
        panic!("expected plan");
    };
    assert_eq!(
        (
            plan.sessions_to_delete,
            plan.events_to_delete,
            plan.memories_to_delete
        ),
        (1, 2, 2)
    );

    let PurgeOutcome::Purged(rep) = store
        .purge(&PurgeTarget::Session(s_parent_id), 11_000)
        .unwrap()
    else {
        panic!("expected purged");
    };
    assert_eq!(
        (
            rep.sessions_deleted,
            rep.events_deleted,
            rep.memories_deleted,
            rep.issues_deleted
        ),
        (
            plan.sessions_to_delete,
            plan.events_to_delete,
            plan.memories_to_delete,
            1
        )
    );
    assert_eq!(rep.deleted_memories, plan.deleted_memories);
    assert_eq!(rep.retained_memories, plan.retained_memories);

    let find_reason = |mid: &MemoryId| {
        rep.retained_memories
            .iter()
            .find(|n| &n.memory_id == mid)
            .map(|n| n.reason)
    };
    assert_eq!(
        find_reason(&fx.m_app),
        Some(RetainedMemoryReason::HumanConfirmedCopy)
    );
    assert_eq!(find_reason(&fx.m_pend), None);
    assert_eq!(
        find_reason(&fx.m_elsewhere),
        Some(RetainedMemoryReason::EvidenceBoundElsewhere)
    );

    assert_fork_evidence_states(&store, &fx, &s_child_id);
    assert_fork_rescan_blocked(&mut store, fx);
}

fn seed_merged_project_fixture(store: &mut TruthStore) -> (ProjectId, ProjectId, MemoryId) {
    let p_canon = unwrap_resolved(
        store
            .ensure_project(
                &ProjectIdentity {
                    name: Some("CanonSecretProj".into()),
                    git_remote: Some("https://github.com/acme/canon".into()),
                    cwd: Some("/work/canon".into()),
                    ..ProjectIdentity::default()
                },
                1_000,
            )
            .unwrap(),
    )
    .project_id;
    let p_old = create_proj(store, Some("OldMergedProj"), "/work/old-merged", 1_100);
    store
        .connection()
        .execute(
            "UPDATE projects SET merged_into = ?1 WHERE id = ?2",
            [p_canon.as_str(), p_old.as_str()],
        )
        .unwrap();

    let mut sess = make_session("s-p");
    sess.project_id = Some(p_canon.clone());
    let b = IngestBatch {
        provider: "claude_code".into(),
        locator: "/logs/proj.jsonl".into(),
        expected_cursor: None,
        next_cursor: make_cursor(10),
        fingerprint: None,
        parser_version: 1,
        author_rule_version: 1,
        file: None,
        reread: false,
        sessions: vec![sess],
        events: vec![make_event(
            "claude_code",
            "s-p",
            "dk-p1",
            0,
            "project event",
        )],
        issues: Vec::new(),
    };
    assert!(matches!(
        store.ingest_batch(&b, 1_500).unwrap(),
        IngestOutcome::Applied(_)
    ));

    let (m_p1, _, _) = unwrap_written(
        store
            .remember(&base_project_req(p_canon.as_str(), "P1", "Body P1"), 2_000)
            .unwrap(),
    );
    let mut r_p2 = base_project_req(p_canon.as_str(), "P2", "Body P2");
    r_p2.supersedes_memory_id = Some(m_p1);
    let _ = unwrap_written(store.remember(&r_p2, 2_100).unwrap());

    let mut r_global = base_project_req(p_old.as_str(), "Global G", "Global body");
    r_global.scope = Scope::Global;
    r_global.project_id = None;
    r_global.origin_project_id = Some(p_old.clone());
    let (m_global, _, _) = unwrap_written(store.remember(&r_global, 2_200).unwrap());
    (p_canon, p_old, m_global)
}

#[test]
fn m2a_purge_project_follows_merge_group_scrubs_shells_and_lists_global_memories() {
    let mut store = TruthStore::open_in_memory().unwrap();
    let (p_canon, p_old, m_global) = seed_merged_project_fixture(&mut store);

    let PurgePlanOutcome::Planned(plan) = store
        .plan_purge(&PurgeTarget::Project(p_old.clone()))
        .unwrap()
    else {
        panic!("expected plan");
    };
    assert_eq!(
        (
            plan.projects_to_scrub,
            plan.sessions_to_delete,
            plan.events_to_delete,
            plan.memories_to_delete
        ),
        (2, 1, 1, 2)
    );
    assert_eq!(plan.superseded_to_archive, Vec::new());
    assert_eq!(plan.retained_memories.len(), 1);
    assert_eq!(plan.retained_memories[0].memory_id, m_global);
    assert_eq!(
        plan.retained_memories[0].reason,
        RetainedMemoryReason::GlobalOriginProjectPurged
    );

    let PurgeOutcome::Purged(rep) = store
        .purge(&PurgeTarget::Project(p_old.clone()), 3_000)
        .unwrap()
    else {
        panic!("expected purged");
    };
    assert_eq!(
        (
            rep.projects_scrubbed,
            rep.memories_deleted,
            rep.sessions_deleted,
            rep.events_deleted
        ),
        (2, 2, 1, 1)
    );
    assert_eq!(rep.retained_memories, plan.retained_memories);

    for pid in [&p_canon, &p_old] {
        let (name, no_egress, allow_sync): (String, i64, i64) = store
            .connection()
            .query_row(
                "SELECT name, no_egress, allow_l1_sync FROM projects WHERE id = ?1",
                [pid.as_str()],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .unwrap();
        assert_eq!((name.as_str(), no_egress, allow_sync), ("", 1, 0));
    }
    let alias_count: i64 = store
        .connection()
        .query_row("SELECT count(*) FROM project_aliases", [], |r| r.get(0))
        .unwrap();
    assert_eq!(alias_count, 0);
    assert_eq!(store.is_memory_no_egress(&m_global).unwrap(), Some(true));
}

fn seed_byte_residue_fixture(
    store: &mut TruthStore,
) -> (ProjectId, IngestBatch, [&'static str; 9]) {
    let s_proj_name = "PURGE_SENTINEL_PROJNAME_901";
    let s_proj_alias = "PURGE_SENTINEL_ALIASPATH_902";
    let s_sess_title = "PURGE_SENTINEL_SESSTITLE_903";
    let s_event_text = "Always enforce PURGE_SENTINEL_EVENTTEXT_904 in builds.";
    let s_action_tgt = "PURGE_SENTINEL_ACTIONTGT_905";
    let s_vendor_val = "PURGE_SENTINEL_VENDORMETA_906";
    let s_issue_pos = "PURGE_SENTINEL_ISSUEPOS_907";
    let s_mem_body = "PURGE_SENTINEL_MEMBODY_908";
    let s_unapp_global = "PURGE_SENTINEL_UNAPPGLOBAL_909";

    let pid = create_proj(
        store,
        Some(s_proj_name),
        &format!("/work/{s_proj_alias}"),
        1_000,
    );
    let mut sess = make_session("s-byte");
    sess.project_id = Some(pid.clone());
    sess.title = Some(s_sess_title.into());
    sess.vendor_meta = Some(json!({"summary": s_vendor_val}));
    let mut ev = make_event("claude_code", "s-byte", "dk-byte", 0, s_event_text);
    ev.occurred_at = Some(9_500);
    ev.vendor_meta = json!({"note": s_vendor_val});
    ev.actions = vec![ToolAction {
        kind: "file".into(),
        tool: "edit".into(),
        target: s_action_tgt.into(),
        ok: Some(true),
    }];
    let batch = IngestBatch {
        provider: "claude_code".into(),
        locator: "/logs/bytescan.jsonl".into(),
        expected_cursor: None,
        next_cursor: SourceCursor {
            byte_offset: 123,
            item: 0,
        },
        fingerprint: None,
        parser_version: 1,
        author_rule_version: 1,
        file: None,
        reread: false,
        sessions: vec![sess],
        events: vec![ev],
        issues: vec![IngestIssue {
            native_session_id: "s-byte".into(),
            position: s_issue_pos.into(),
            reason: "bad".into(),
            line_type: Some("tool_use".into()),
            shape: Some("{k:str}".into()),
            byte_len: 30,
        }],
    };
    assert!(matches!(
        store.ingest_batch(&batch, 9_600).unwrap(),
        IngestOutcome::Applied(_)
    ));

    seed_byte_residue_memories(store, &pid, s_event_text, s_mem_body, s_unapp_global);

    (
        pid,
        batch,
        [
            s_proj_name,
            s_proj_alias,
            s_sess_title,
            "PURGE_SENTINEL_EVENTTEXT_904",
            s_action_tgt,
            s_vendor_val,
            s_issue_pos,
            s_mem_body,
            s_unapp_global,
        ],
    )
}

fn seed_byte_residue_memories(
    store: &mut TruthStore,
    pid: &ProjectId,
    s_event_text: &str,
    s_mem_body: &str,
    s_unapp_global: &str,
) {
    let mut req_v = base_project_req(pid.as_str(), "Verb", s_event_text);
    req_v.native_session_id = Some("s-byte".into());
    req_v.quote = Some(s_event_text.into());
    let (_, v_v, _) = unwrap_written(store.remember(&req_v, 10_000).unwrap());
    assert_eq!(verified(store, &v_v, 10_050).promoted, 1);

    let mut unapproved_global = base_project_req(
        pid.as_str(),
        "Unapproved Global",
        &format!("{s_unapp_global} {s_event_text}"),
    );
    unapproved_global.scope = Scope::Global;
    unapproved_global.project_id = None;
    unapproved_global.origin_project_id = Some(pid.clone());
    unapproved_global.native_session_id = Some("s-byte".into());
    unwrap_written(store.remember(&unapproved_global, 10_080).unwrap());

    let mut approved_global = base_project_req(pid.as_str(), "Retained Global", "Safe summary");
    approved_global.scope = Scope::Global;
    approved_global.project_id = None;
    approved_global.origin_project_id = Some(pid.clone());
    approved_global.quote = Some(s_event_text.into());
    let (mg, vg, _) = unwrap_written(store.remember(&approved_global, 10_100).unwrap());
    approve_head(store, &mg, &vg, 10_150);
    unwrap_written(
        store
            .remember(
                &base_project_req(pid.as_str(), "Proj Mem", s_mem_body),
                10_200,
            )
            .unwrap(),
    );
}

#[test]
fn m2a_purge_leaves_zero_byte_residue_across_store_db_and_wal_for_all_copy_locations() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("store.db");
    let mut store = TruthStore::open(&db_path).unwrap();
    let (pid, orig_batch, all_sentinels) = seed_byte_residue_fixture(&mut store);

    for sentinel in all_sentinels {
        assert!(
            !scan_dir_for_needle(dir.path(), sentinel.as_bytes()).is_empty(),
            "precondition: {sentinel} should be on disk before purge"
        );
    }

    assert!(matches!(
        store.purge(&PurgeTarget::Project(pid), 11_000).unwrap(),
        PurgeOutcome::Purged(_)
    ));

    // Must be zero-residue WHILE `store` is still open (proves WAL TRUNCATE ran, not just drop-on-close).
    for sentinel in all_sentinels {
        assert_eq!(
            scan_dir_for_needle(dir.path(), sentinel.as_bytes()),
            Vec::<String>::new(),
            "byte residue leaked while store still open (store.db / WAL) for {sentinel}"
        );
    }

    // Rescan original batch from BOTH old source and new source -> zero sentinels may revive!
    let mut rescan_old = orig_batch.clone();
    rescan_old.expected_cursor = Some(orig_batch.next_cursor.clone());
    rescan_old.next_cursor = SourceCursor {
        byte_offset: 200,
        item: 2,
    };
    assert!(matches!(
        store.ingest_batch(&rescan_old, 11_100).unwrap(),
        IngestOutcome::Applied(r) if r.events_inserted == 0 && r.issues_recorded == 0
    ));
    let mut rescan_new = orig_batch;
    rescan_new.locator = "/logs/bytescan-rotated.jsonl".into();
    rescan_new.expected_cursor = None;
    assert!(matches!(
        store.ingest_batch(&rescan_new, 11_200).unwrap(),
        IngestOutcome::Applied(r) if r.events_inserted == 0 && r.issues_recorded == 0
    ));
    store.checkpoint_wal_truncate().unwrap();

    for sentinel in all_sentinels {
        assert_eq!(
            scan_dir_for_needle(dir.path(), sentinel.as_bytes()),
            Vec::<String>::new(),
            "byte residue leaked after post-purge rescan for {sentinel}"
        );
    }

    drop(store);

    for sentinel in all_sentinels {
        assert_eq!(
            scan_dir_for_needle(dir.path(), sentinel.as_bytes()),
            Vec::<String>::new(),
            "byte residue leaked after store close for {sentinel}"
        );
    }
}

#[test]
fn m2a_purge_single_event_purges_stale_bound_evidence_and_blocks_rescan() {
    let mut store = TruthStore::open_in_memory().unwrap();
    let pid = create_proj(&mut store, None, "/repo/stale-ev", 1_000);
    let q = "Always run integration tests before release.";

    let mut sess = make_session("s-stale");
    sess.project_id = Some(pid.clone());
    let mut ev = make_event("claude_code", "s-stale", "dk-stale", 0, q);
    ev.occurred_at = Some(9_500);
    let b1 = IngestBatch {
        provider: "claude_code".into(),
        locator: "/logs/stale.jsonl".into(),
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
        store.ingest_batch(&b1, 9_600).unwrap(),
        IngestOutcome::Applied(_)
    ));

    // Approved memory bound to dk-stale, then event mutates -> evidence turns `stale` while keeping `event_id`.
    let mut req = base_project_req(pid.as_str(), "Release rule", "Approved summary");
    req.native_session_id = Some("s-stale".into());
    req.quote = Some(q.into());
    let (mid, vid, _) = unwrap_written(store.remember(&req, 10_000).unwrap());
    approve_head(&mut store, &mid, &vid, 10_050);
    assert_eq!(verified(&mut store, &vid, 10_060).matched_not_promoted, 1);

    let mut ev_mut = make_event(
        "claude_code",
        "s-stale",
        "dk-stale",
        0,
        "Mutated text without quote",
    );
    ev_mut.parser_version = 2;
    ev_mut.occurred_at = Some(9_500);
    let b2 = IngestBatch {
        expected_cursor: Some(make_cursor(10)),
        next_cursor: make_cursor(20),
        parser_version: 2,
        events: vec![ev_mut],
        ..b1.clone()
    };
    assert!(matches!(
        store.ingest_batch(&b2, 10_100).unwrap(),
        IngestOutcome::Applied(_)
    ));
    let eid = super::event_id(&store, "dk-stale");
    assert_eq!(drain_verify(&mut store, 10_150).stale, 1);

    // Now purge the event itself -> even though evidence is `stale` and quote no longer in event text,
    // clue 1 (`event_id` preserved on `stale`) purges it and clears `quote`!
    let PurgePlanOutcome::Planned(plan) =
        store.plan_purge(&PurgeTarget::Event(eid.clone())).unwrap()
    else {
        panic!("expected plan");
    };
    assert_eq!((plan.events_to_delete, plan.memories_to_delete), (1, 0));
    assert_eq!(plan.retained_memories.len(), 1);
    assert_eq!(
        plan.retained_memories[0].reason,
        RetainedMemoryReason::HumanConfirmedCopy
    );

    let PurgeOutcome::Purged(rep) = store.purge(&PurgeTarget::Event(eid), 10_200).unwrap() else {
        panic!("expected purged");
    };
    assert_eq!(rep.events_deleted, 1);
    assert_eq!(rep.evidence_rows_purged, 1);
    let (st, q_after, eid_after): (String, Option<String>, Option<String>) = store
        .connection()
        .query_row(
            "SELECT source_state, quote, event_id FROM memory_evidence WHERE version_id = ?1 AND ord = 0",
            [vid.as_str()],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .unwrap();
    assert_eq!((st.as_str(), q_after, eid_after), ("purged", None, None));

    // Rescanning dk-stale is blocked by event tombstone.
    let b3 = IngestBatch {
        expected_cursor: Some(make_cursor(20)),
        next_cursor: make_cursor(30),
        ..b1
    };
    assert!(matches!(
        store.ingest_batch(&b3, 10_300).unwrap(),
        IngestOutcome::Applied(r) if r.skipped_tombstoned_events == 1 && r.events_inserted == 0
    ));
}

fn copies_batch(locator: &str, nsid: &str, tag: &str, with_event: bool) -> IngestBatch {
    let issue = |sid: &str, position: &str| IngestIssue {
        native_session_id: sid.into(),
        position: format!("{tag}_{position}"),
        reason: "warn".into(),
        line_type: Some("tool".into()),
        shape: Some("{k:str}".into()),
        byte_len: 1,
    };
    let text = format!("Text of {nsid}.");
    IngestBatch {
        provider: "claude_code".into(),
        locator: locator.into(),
        expected_cursor: None,
        next_cursor: SourceCursor {
            byte_offset: 10,
            item: 0,
        },
        fingerprint: None,
        parser_version: 1,
        author_rule_version: 1,
        file: None,
        reread: false,
        sessions: vec![make_session(nsid)],
        events: with_event
            .then(|| make_event("claude_code", nsid, &format!("dk-{nsid}"), 0, &text))
            .into_iter()
            .collect(),
        issues: vec![issue(nsid, "named"), issue("no such/id", "unnamed")],
    }
}

fn issue_positions_left(store: &TruthStore) -> Vec<String> {
    let mut stmt = store
        .connection()
        .prepare("SELECT position FROM ingest_issues ORDER BY position")
        .unwrap();
    stmt.query_map([], |r| r.get::<_, String>(0))
        .unwrap()
        .map(Result::unwrap)
        .collect()
}

/// Deleting a session deletes its `ingest_issues` across ALL sources of that provider
/// (even older sources no longer linked by `session_events` or sessions with zero events),
/// while keeping issues of other sessions intact (§3.10).
#[test]
fn m2a_purge_session_deletes_issues_across_all_sources_and_keeps_other_sessions() {
    let mut store = TruthStore::open_in_memory().unwrap();
    for (locator, tag) in [("/logs/a.jsonl", "OLD"), ("/logs/a.jsonl.zst", "NEW")] {
        let mut batch = copies_batch(locator, "s-gone", tag, true);
        if tag == "NEW" {
            batch.issues.push(IngestIssue {
                native_session_id: "s-other".into(),
                position: "OTHER_other".into(),
                ..batch.issues[0].clone()
            });
        }
        store.ingest_batch(&batch, 1_000).unwrap();
    }
    let kept = copies_batch("/logs/b.jsonl", "s-kept", "KEPT", true);
    store.ingest_batch(&kept, 1_000).unwrap();
    let other = IngestBatch {
        provider: "codex".into(),
        events: Vec::new(),
        ..copies_batch("/logs/c.jsonl", "s-codex", "CODEX", false)
    };
    store.ingest_batch(&other, 1_000).unwrap();

    let target = PurgeTarget::Session(derive_session_id("claude_code", "s-gone"));
    assert!(matches!(
        store.purge(&target, 2_000).unwrap(),
        PurgeOutcome::Purged(r) if r.issues_deleted == 2 && r.wal_truncated
    ));
    let left = issue_positions_left(&store);
    assert!(!left.iter().any(|p| p == "OLD_named" || p == "NEW_named"));
    for keep in ["OTHER_other", "KEPT_named", "CODEX_named", "invalid"] {
        assert!(left.iter().any(|p| p == keep), "{keep} missing in {left:?}");
    }

    // Empty session with no events still deletes its own issues cleanly.
    let mut store2 = TruthStore::open_in_memory().unwrap();
    let batch = copies_batch("/logs/empty.jsonl", "s-empty", "EMPTY", false);
    store2.ingest_batch(&batch, 1_000).unwrap();
    let target2 = PurgeTarget::Session(derive_session_id("claude_code", "s-empty"));
    assert!(matches!(
        store2.purge(&target2, 2_000).unwrap(),
        PurgeOutcome::Purged(r) if r.issues_deleted == 1
    ));
    assert_eq!(issue_positions_left(&store2), vec!["invalid"]);
}

/// A reader holding an old snapshot keeps the WAL alive; the purge must say so.
#[test]
fn m2a_purge_reports_when_the_wal_could_not_be_truncated() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("store.db");
    let mut store = TruthStore::open(&path).unwrap();
    store
        .connection()
        .pragma_update(None, "busy_timeout", 50)
        .unwrap();
    for (nsid, reading, expected) in [("s-1", true, false), ("s-2", false, true)] {
        let batch = copies_batch(&format!("/logs/{nsid}.jsonl"), nsid, "WAL", true);
        store.ingest_batch(&batch, 1_000).unwrap();
        let reader = TruthStore::open_read_only(&path).unwrap();
        if reading {
            reader
                .connection()
                .execute_batch("BEGIN; SELECT count(*) FROM events;")
                .unwrap();
        }
        let target = PurgeTarget::Session(derive_session_id("claude_code", nsid));
        assert!(matches!(
            store.purge(&target, 2_000).unwrap(),
            PurgeOutcome::Purged(r) if r.wal_truncated == expected && r.events_deleted == 1
        ));
    }
}

/// Every memory the fixture writes for one `deleted event text` case, by title.
fn memories_deleted_with(event_text: &str, memories: &[(&str, &str, Option<&str>)]) -> Vec<String> {
    let mut store = TruthStore::open_in_memory().unwrap();
    insert_project(&store, "p1");
    let mut batch = IngestBatch {
        provider: "claude_code".into(),
        locator: "/logs/words.jsonl".into(),
        expected_cursor: None,
        next_cursor: make_cursor(1),
        fingerprint: None,
        parser_version: 1,
        author_rule_version: 1,
        file: None,
        reread: false,
        sessions: vec![make_session("words")],
        events: vec![make_event("claude_code", "words", "dk", 0, event_text)],
        issues: Vec::new(),
    };
    batch.sessions[0].project_id = Some(ProjectId::from_raw("p1"));
    let IngestOutcome::Applied(_) = store.ingest_batch(&batch, 1_000).unwrap() else {
        panic!("expected applied batch");
    };
    let mut titles = HashMap::new();
    for (i, (title, body, file_ref)) in memories.iter().enumerate() {
        let mut req = base_project_req("p1", title, body);
        req.native_session_id = Some("another-session".into());
        req.refs = file_ref
            .iter()
            .map(|value| MemoryRefInput {
                kind: RefKind::File,
                value: (*value).to_string(),
            })
            .collect();
        let now_ms = 2_000 + i64::try_from(i).unwrap();
        let (id, _, _) = unwrap_written(store.remember(&req, now_ms).unwrap());
        titles.insert(id, (*title).to_string());
    }
    let PurgePlanOutcome::Planned(plan) = store
        .plan_purge(&PurgeTarget::Event(super::event_id(&store, "dk")))
        .unwrap()
    else {
        panic!("expected plan");
    };
    let mut deleted: Vec<String> = plan
        .deleted_memories
        .iter()
        .map(|notice| titles.remove(&notice.memory_id).unwrap())
        .collect();
    deleted.sort();
    deleted
}

#[test]
fn m2a_purge_common_words_and_mentioned_names_do_not_take_unrelated_memories() {
    // A one-word event is contained in half of all notes: only an identical text is a copy.
    assert_eq!(
        memories_deleted_with(
            "Continue.",
            &[
                ("inside", "Always continue after a failed lint step", None),
                ("same", "continue", None),
            ],
        ),
        Vec::<String>::new(),
        "matching is case-sensitive"
    );
    assert_eq!(
        memories_deleted_with(
            "continue.",
            &[
                ("inside", "Always continue after a failed lint step", None),
                ("same", "continue", None),
            ],
        ),
        ["same"]
    );

    // An event that mentions a file or a one-word title does not make the memory a copy of it.
    let event = "please look at the database layer in crates/store/src/lib.rs before lunch";
    assert_eq!(
        memories_deleted_with(
            event,
            &[
                ("database", "Unrelated note", None),
                ("by path", "Another note", Some("crates/store/src/lib.rs")),
                ("whole ref", "Third note", Some(event)),
                ("phrase", "look at the database layer", None),
                ("longer", &format!("They said: {event}, twice"), None),
            ],
        ),
        ["longer", "phrase", "whole ref"]
    );

    // Eight CJK characters already form a phrase.
    assert_eq!(
        memories_deleted_with(
            "以后提交之前必须先跑全部测试",
            &[
                ("seven", "提交之前必须先", None),
                ("eight", "提交之前必须先跑", None),
            ],
        ),
        ["eight"]
    );
}

#[test]
#[allow(clippy::too_many_lines)]
fn m2a_purge_plan_populates_bounded_sanitized_previews_without_changing_plan_token() {
    use siltbed_core::api::purge::{
        MAX_PURGE_PREVIEW_EXCERPT_CHARS, MAX_PURGE_PREVIEW_ITEMS, PurgePlan, PurgePlanRows,
        compute_purge_plan_token,
    };
    use siltbed_core::model::{Category, Lifecycle, Stance};

    use crate::{EnsureProjectOutcome, RememberRequest, SessionInput};

    let mut store = TruthStore::open_in_memory().unwrap();
    let EnsureProjectOutcome::Resolved(proj) = store
        .ensure_project(
            &ProjectIdentity {
                name: Some("alpha-preview-proj".to_string()),
                cwd: Some("/work/alpha-preview".to_string()),
                ..ProjectIdentity::default()
            },
            1_000,
        )
        .unwrap()
    else {
        panic!("expected project");
    };

    // Seed 25 sessions (each with 1 event whose text > 80 chars and has control/invisible chars)
    // and 25 project memories, so every category exceeds the 20-item preview cap.
    let long_tail = "x".repeat(120);
    for i in 0..25usize {
        let sid = format!("sess-prev-{i:02}");
        let ts = 1_700_000_000_000 + i64::try_from(i).unwrap() * 1_000;
        let mut ev = make_event(
            "claude_code",
            &sid,
            &format!("dk-prev-{i:02}"),
            0,
            &format!("Opening\x1b[31m\u{200B} line #{i:02}\n{long_tail}"),
        );
        ev.occurred_at = Some(ts);
        ev.native_event_id = Some(format!("nev-prev-{i:02}"));
        let batch = IngestBatch {
            provider: "claude_code".to_string(),
            locator: format!("/synthetic/prev-{i:02}.jsonl"),
            expected_cursor: None,
            next_cursor: SourceCursor {
                byte_offset: 64,
                item: 0,
            },
            fingerprint: None,
            parser_version: 1,
            author_rule_version: 1,
            file: None,
            reread: false,
            sessions: vec![SessionInput {
                native_session_id: sid,
                parent_native_session_id: None,
                parent_from_t3: false,
                project_id: Some(proj.project_id.clone()),
                title: (i % 2 == 0).then(|| format!("Title #{i:02} {long_tail}")),
                cwd: Some("/work/alpha-preview".to_string()),
                vendor_meta: None,
                started_at: Some(1_700_000_000_000 + i64::try_from(i).unwrap() * 1_000),
                last_event_at: Some(1_700_000_000_500 + i64::try_from(i).unwrap() * 1_000),
            }],
            events: vec![ev],
            issues: Vec::new(),
        };
        assert!(matches!(
            store.ingest_batch(&batch, 2_000).unwrap(),
            IngestOutcome::Applied(_)
        ));

        let mut req = RememberRequest {
            actor: WriteActor::Agent,
            scope: Scope::Project,
            project_id: Some(proj.project_id.clone()),
            origin_project_id: Some(proj.project_id.clone()),
            lifecycle: Lifecycle::Durable,
            topic_key: Some(format!("prev/mem-{i:02}")),
            memory_id: None,
            expected_version: None,
            supersedes_memory_id: None,
            supersede_decision: None,
            category: Category::Fact,
            stance: Stance::Affirmed,
            title: format!("Preview Memory Title #{i:02}"),
            body: format!("Distinct memory body {i:02}"),
            reason: "preview test".to_string(),
            quote: None,
            unverified_quote: None,
            refs: Vec::new(),
            provider: Some("claude_code".to_string()),
            native_session_id: None,
            git_branch: None,
            confidence: 1.0,
            valid_from: None,
            valid_to: None,
            expires_at: None,
            idempotency_key: None,
            allow_global_policy_override: false,
        };
        req.idempotency_key = None;
        assert!(matches!(
            store
                .remember(&req, 3_000 + i64::try_from(i).unwrap())
                .unwrap(),
            RememberOutcome::Written { .. }
        ));
    }

    let target = PurgeTarget::Project(proj.project_id.clone());
    let PurgePlanOutcome::Planned(plan) = store.plan_purge(&target).unwrap() else {
        panic!("expected Planned");
    };

    assert_eq!(plan.projects_to_scrub, 1);
    assert_eq!(plan.sessions_to_delete, 25);
    assert_eq!(plan.events_to_delete, 25);
    assert_eq!(plan.memories_to_delete, 25);

    assert_eq!(plan.preview.projects.len(), 1);
    assert_eq!(plan.preview.projects[0].project_id, proj.project_id);
    assert_eq!(plan.preview.projects[0].name, "alpha-preview-proj");

    assert_eq!(plan.preview.sessions.len(), MAX_PURGE_PREVIEW_ITEMS);
    for sess in &plan.preview.sessions {
        assert_eq!(sess.provider, "claude_code");
        assert!(sess.time_ms.is_some());
        assert_ne!(sess.excerpt, "");
        assert!(sess.excerpt.chars().count() <= MAX_PURGE_PREVIEW_EXCERPT_CHARS);
        assert!(!sess.excerpt.contains('\x1b'));
        assert!(!sess.excerpt.contains('\u{200B}'));
        assert!(!sess.excerpt.contains('\n'));
    }

    assert_eq!(plan.preview.events.len(), MAX_PURGE_PREVIEW_ITEMS);
    for ev in &plan.preview.events {
        assert_eq!(ev.provider, "claude_code");
        assert!(ev.native_session_id.is_some());
        assert!(ev.time_ms >= 1_700_000_000_000);
        assert!(ev.excerpt.starts_with("Opening"));
        assert!(ev.excerpt.chars().count() <= MAX_PURGE_PREVIEW_EXCERPT_CHARS);
        assert!(!ev.excerpt.contains('\x1b'));
        assert!(!ev.excerpt.contains('\u{200B}'));
        assert!(!ev.excerpt.contains('\n'));
    }

    assert_eq!(plan.preview.deleted_memories.len(), MAX_PURGE_PREVIEW_ITEMS);
    for mem in &plan.preview.deleted_memories {
        assert!(mem.title.starts_with("Preview Memory Title #"));
    }

    // `plan_token` must not depend on the preview fields.
    let stripped = PurgePlan {
        preview: Box::default(),
        ..plan.clone()
    };
    assert_eq!(
        compute_purge_plan_token(&target, &plan, &PurgePlanRows::default()),
        compute_purge_plan_token(&target, &stripped, &PurgePlanRows::default())
    );

    // Wire payload stays well below 8 MiB.
    let json = serde_json::to_vec(&plan).unwrap();
    assert!(json.len() < 8 * 1024 * 1024, "json len={}", json.len());
}
