//! Named regression tests for independent review items M2A-01 through M2A-14,
//! plus the ignored `--release` large-project purge performance benchmark (10k events / 1k memories).

use rusqlite::params;
use serde_json::json;
use siltbed_core::ids::{EventId, MemoryId, ProjectId};
use siltbed_core::ingest::{
    IngestIssue, MAX_ALIAS_PATH_BYTES, SourceCursor, derive_event_id, derive_session_id,
    iter_path_ancestor_prefixes, normalize_alias_path,
};
use siltbed_core::model::{Lifecycle, RefKind, Scope};
use siltbed_core::redact::REDACTOR_VERSION;
use siltbed_core::trust::WriteActor;

use super::m2a_ingest::{
    full_snapshot, make_cursor, make_event, make_session, scan_dir_for_needle, unwrap_resolved,
};
use super::{approve_head, base_project_req, insert_project, total_changes, unwrap_written};
use crate::{
    ArchiveRequest, DeletedMemoryReason, EnsureProjectOutcome, IngestBatch, IngestOutcome,
    InvalidBatchReason, MemoryRefInput, ProjectIdentity, PurgeOutcome, PurgePlanOutcome,
    PurgeTarget, RetainedMemoryReason, TruthStore, VerifyScope,
};

const SENTINEL_QU: &str = "Always use the unique sentinel orange blossom.";

fn unwrap_applied(outcome: IngestOutcome) -> crate::IngestReport {
    match outcome {
        IngestOutcome::Applied(r) => r,
        other => panic!("expected Applied, got {other:?}"),
    }
}

fn one_event_batch(locator: &str, nsid: &str, dk: &str, text: &str) -> IngestBatch {
    let mut ev = make_event("claude_code", nsid, dk, 0, text);
    ev.occurred_at = Some(1_800);
    IngestBatch {
        provider: "claude_code".into(),
        locator: locator.into(),
        expected_cursor: None,
        next_cursor: make_cursor(10),
        fingerprint: None,
        parser_version: 1,
        sessions: vec![make_session(nsid)],
        events: vec![ev],
        issues: Vec::new(),
    }
}

#[test]
fn m2a_01_content_conflict_never_creates_or_updates_link_or_enables_cross_project_promotion() {
    let mut store = TruthStore::open_in_memory().unwrap();
    insert_project(&store, "p1");
    insert_project(&store, "p2");

    let mut b1 = one_event_batch("/logs/a.jsonl", "sess-1", "shared-dk", SENTINEL_QU);
    b1.sessions[0].project_id = Some(ProjectId::from_raw("p1"));
    let r1 = unwrap_applied(store.ingest_batch(&b1, 1_800).unwrap());
    assert_eq!((r1.events_inserted, r1.links_upserted), (1, 1));

    // Project B writes same (provider, dedupe_key, versions) with DIFFERENT content -> conflict, NO link!
    let mut b2 = one_event_batch("/logs/b.jsonl", "sess-2", "shared-dk", "Totally different.");
    b2.sessions[0].project_id = Some(ProjectId::from_raw("p2"));
    let r2 = unwrap_applied(store.ingest_batch(&b2, 1_900).unwrap());
    assert_eq!(r2.issues_recorded, 1);
    assert_eq!(r2.links_upserted, 0);
    assert_eq!(r2.events_updated, 0);

    // P2 cannot promote using P1's event.
    let mut req = base_project_req("p2", "Policy", SENTINEL_QU);
    req.native_session_id = Some("sess-2".into());
    req.quote = Some(SENTINEL_QU.into());
    let (_, vid, _) = unwrap_written(store.remember(&req, 2_000).unwrap());
    let ver = store
        .verify_evidence(&VerifyScope::Version(vid), None, 2_100, 10)
        .unwrap();
    assert_eq!((ver.promoted, ver.pending), (0, 1));

    // Purging sess-2 in P2 MUST NOT delete P1's event!
    let PurgeOutcome::Purged(pr) = store
        .purge(
            &PurgeTarget::Session(derive_session_id("claude_code", "sess-2")),
            2_200,
        )
        .unwrap()
    else {
        panic!("expected Purged");
    };
    assert_eq!(pr.events_deleted, 0);
    let p1_ev_exists: i64 = store
        .connection()
        .query_row(
            "SELECT count(*) FROM events WHERE dedupe_key = 'shared-dk'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(p1_ev_exists, 1);
}

fn seed_m2a_02_world(store: &mut TruthStore) -> (EventId, Vec<MemoryId>) {
    insert_project(store, "p1");
    insert_project(store, "p2");

    let mut b = one_event_batch("/logs/m2a02.jsonl", "sess-1", "dk-02", SENTINEL_QU);
    b.sessions[0].project_id = Some(ProjectId::from_raw("p1"));
    b.sessions[0].title = Some(SENTINEL_QU.into());
    b.sessions[0].vendor_meta = Some(json!({"summary": SENTINEL_QU}));
    unwrap_applied(store.ingest_batch(&b, 1_800).unwrap());
    let eid = derive_event_id("claude_code", "dk-02");

    // 1. Unconfirmed proposed memory (body copy) -> deleted.
    let mut r_prop = base_project_req("p1", "Proposed", SENTINEL_QU);
    r_prop.native_session_id = Some("sess-1".into());
    let (m_prop, _, _) = unwrap_written(store.remember(&r_prop, 2_000).unwrap());

    // 2. Unconfirmed memory with copy ONLY in refs + agent archive reason -> deleted.
    let mut r_ref = base_project_req("p1", "RefCopy", "Clean body");
    r_ref.native_session_id = Some("sess-1".into());
    r_ref.refs = vec![MemoryRefInput {
        kind: RefKind::Command,
        value: SENTINEL_QU.into(),
    }];
    let (m_ref, v_ref, _) = unwrap_written(store.remember(&r_ref, 2_010).unwrap());
    let _ = store
        .archive(
            &ArchiveRequest {
                memory_id: m_ref.clone(),
                actor: WriteActor::Agent,
                expected_version: Some(v_ref),
                reason: SENTINEL_QU.into(),
            },
            2_015,
        )
        .unwrap();

    // 3. Unconfirmed pinned human_verbatim memory -> deleted & flagged `pinned=true` in preview!
    let mut r_pin = base_project_req("p1", "PinVerb", SENTINEL_QU);
    r_pin.native_session_id = Some("sess-1".into());
    r_pin.quote = Some(SENTINEL_QU.into());
    let (m_pin, v_pin, _) = unwrap_written(store.remember(&r_pin, 2_020).unwrap());
    assert_eq!(
        store
            .verify_evidence(&VerifyScope::Version(v_pin), None, 2_025, 10)
            .unwrap()
            .promoted,
        1
    );
    store.pin(&m_pin, None, 2_030).unwrap();

    // 4. Human-approved memory with quote + refs + pin reason -> retained as HumanConfirmedCopy!
    let mut r_app = base_project_req("p1", "App", "Independent summary");
    r_app.native_session_id = Some("sess-1".into());
    r_app.quote = Some(SENTINEL_QU.into());
    r_app.refs = vec![MemoryRefInput {
        kind: RefKind::Command,
        value: SENTINEL_QU.into(),
    }];
    let (m_app, v_app, _) = unwrap_written(store.remember(&r_app, 2_040).unwrap());
    approve_head(store, &m_app, &v_app, 2_045);
    store.pin(&m_app, Some(SENTINEL_QU), 2_050).unwrap();

    // 5. Hybrid: v1 human-approved, then v2 agent auto-promoted human_verbatim & pinned ->
    //    human-confirmed so retained, evidence purged, active human_verbatim revoked & unpinned!
    let mut r_hyb = base_project_req("p1", "Hybrid", "Approved base");
    r_hyb.native_session_id = Some("sess-1".into());
    let (m_hyb, v_hyb1, _) = unwrap_written(store.remember(&r_hyb, 2_060).unwrap());
    approve_head(store, &m_hyb, &v_hyb1, 2_065);
    store.revoke(&m_hyb, Some("re-propose"), 2_070).unwrap();
    let mut r_hyb2 = base_project_req("p1", "Hybrid", SENTINEL_QU);
    r_hyb2.memory_id = Some(m_hyb.clone());
    r_hyb2.expected_version = Some(v_hyb1);
    r_hyb2.native_session_id = Some("sess-1".into());
    r_hyb2.quote = Some(SENTINEL_QU.into());
    let (_, v_hyb2, _) = unwrap_written(store.remember(&r_hyb2, 2_075).unwrap());
    assert_eq!(
        store
            .verify_evidence(&VerifyScope::Version(v_hyb2), None, 2_080, 10)
            .unwrap()
            .promoted,
        1
    );
    store.pin(&m_hyb, None, 2_085).unwrap();

    // 6. Unrelated project P2 memory with short word `"the"` -> untouched!
    let mut r_p2 = base_project_req("p2", "Other", "Unrelated project note");
    r_p2.provider = Some("other".into());
    r_p2.native_session_id = Some("elsewhere".into());
    r_p2.quote = Some("the".into());
    let (m_p2, _, _) = unwrap_written(store.remember(&r_p2, 2_090).unwrap());

    (eid, vec![m_prop, m_ref, m_pin, m_app, m_hyb, m_p2])
}

#[test]
fn m2a_02_event_purge_clears_session_title_meta_unconfirmed_copies_and_retains_confirmed() {
    let dir = tempfile::tempdir().unwrap();
    let mut store = TruthStore::open(&dir.path().join("store.db")).unwrap();
    let (eid, mems) = seed_m2a_02_world(&mut store);
    let [m_prop, m_ref, m_pin, m_app, m_hyb, m_p2] = mems.as_slice() else {
        panic!("expected 6 memories");
    };

    let PurgePlanOutcome::Planned(plan) =
        store.plan_purge(&PurgeTarget::Event(eid.clone())).unwrap()
    else {
        panic!("expected plan");
    };
    assert_eq!(plan.memories_to_delete, 3);
    assert_eq!(plan.sessions_to_scrub_text, 1);
    assert!(
        plan.deleted_memories
            .iter()
            .any(|n| &n.memory_id == m_pin && n.pinned)
    );
    assert!(plan.deleted_memories.iter().any(|n| &n.memory_id == m_prop));
    assert!(plan.deleted_memories.iter().any(|n| &n.memory_id == m_ref));
    assert!(
        plan.retained_memories
            .iter()
            .any(|n| &n.memory_id == m_app && n.reason == RetainedMemoryReason::HumanConfirmedCopy)
    );
    assert!(
        plan.retained_memories
            .iter()
            .any(|n| &n.memory_id == m_hyb && n.reason == RetainedMemoryReason::HumanConfirmedCopy)
    );
    assert!(!plan.retained_memories.iter().any(|n| &n.memory_id == m_p2));

    let PurgeOutcome::Purged(rep) = store.purge(&PurgeTarget::Event(eid), 3_000).unwrap() else {
        panic!("expected purged");
    };
    assert!(rep.wal_truncated);
    assert_eq!(rep.memories_deleted, 3);
    assert_eq!(rep.sessions_text_purged, 1);
    assert_eq!(rep.verbatim_memories_revoked, 1);
    assert_eq!(rep.deleted_memories, plan.deleted_memories);
    assert_eq!(rep.retained_memories, plan.retained_memories);

    // Session title & vendor_meta cleared and `text_purged_at` recorded.
    let (title, vmeta, purged_at): (Option<String>, String, Option<i64>) = store
        .connection()
        .query_row(
            "SELECT title, vendor_meta, text_purged_at FROM sessions WHERE native_session_id = 'sess-1'",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .unwrap();
    assert_eq!(
        (title, vmeta.as_str(), purged_at),
        (None, "{}", Some(3_000))
    );

    // Hybrid human-confirmed memory lost its verbatim evidence -> revoked & unpinned.
    let (hyb_eff, hyb_pin): (Option<String>, Option<i64>) = store
        .connection()
        .query_row(
            "SELECT effective_version_id, pinned_at FROM memories WHERE id = ?1",
            params![m_hyb.as_str()],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!((hyb_eff, hyb_pin), (None, None));

    // P2 unrelated memory's `"the"` quote was NOT touched.
    let p2_state: String = store
        .connection()
        .query_row(
            "SELECT e.source_state FROM memory_evidence e
             JOIN memory_versions mv ON mv.id = e.version_id
             WHERE mv.memory_id = ?1",
            params![m_p2.as_str()],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(p2_state, "pending");

    // Once the human also purges the two explicitly retained confirmed copies, ZERO bytes remain on disk/WAL!
    store
        .purge(&PurgeTarget::Memory(m_app.clone()), 3_100)
        .unwrap();
    store
        .purge(&PurgeTarget::Memory(m_hyb.clone()), 3_200)
        .unwrap();
    assert_eq!(
        scan_dir_for_needle(dir.path(), SENTINEL_QU.as_bytes()),
        Vec::<String>::new()
    );
}

#[test]
fn m2a_03_event_tombstone_blocks_title_meta_rescan_and_issue_revival() {
    let dir = tempfile::tempdir().unwrap();
    let mut store = TruthStore::open(&dir.path().join("store.db")).unwrap();
    insert_project(&store, "p1");

    let mut b1 = one_event_batch("/logs/old.jsonl", "sess-1", "dk-03", SENTINEL_QU);
    b1.sessions[0].project_id = Some(ProjectId::from_raw("p1"));
    b1.sessions[0].title = Some(SENTINEL_QU.into());
    b1.sessions[0].vendor_meta = Some(json!({"summary": SENTINEL_QU}));
    unwrap_applied(store.ingest_batch(&b1, 1_800).unwrap());

    let eid = derive_event_id("claude_code", "dk-03");
    assert!(matches!(
        store.purge(&PurgeTarget::Event(eid), 2_000).unwrap(),
        PurgeOutcome::Purged(r) if r.wal_truncated && r.sessions_text_purged == 1
    ));
    assert_eq!(
        scan_dir_for_needle(dir.path(), SENTINEL_QU.as_bytes()),
        Vec::<String>::new()
    );

    // Rescan from a brand-new source with title, vendor_meta, and free-text issue shape -> blocked!
    let mut rescan_new = b1.clone();
    rescan_new.locator = "/logs/new.jsonl".into();
    rescan_new.expected_cursor = None;
    rescan_new.issues.push(IngestIssue {
        native_session_id: "sess-1".into(),
        position: SENTINEL_QU.into(), // contains spaces -> falls back to "invalid"
        reason: "warn".into(),
        line_type: Some(SENTINEL_QU.into()), // contains spaces -> stored NULL
        shape: Some(SENTINEL_QU.into()),     // contains spaces -> stored NULL
        byte_len: 10,
    });
    let r_new = unwrap_applied(store.ingest_batch(&rescan_new, 2_100).unwrap());
    assert_eq!(
        (r_new.skipped_tombstoned_events, r_new.events_inserted),
        (1, 0)
    );

    // Replaying exact rescan batch from same source does ZERO writes!
    let mut replay_same = rescan_new.clone();
    replay_same.expected_cursor = Some(r_new.cursor);
    let before = (full_snapshot(&store), total_changes(&store));
    let _ = unwrap_applied(store.ingest_batch(&replay_same, 2_200).unwrap());
    assert_eq!((full_snapshot(&store), total_changes(&store)), before);

    // Brand-new forked session arriving with the tombstoned event ALSO gets title/meta cleared
    // immediately and `text_purged_at` stamped (never transiently written to disk, §3.8 / M2A-03).
    let mut b_fork_tomb = one_event_batch(
        "/logs/fork-new.jsonl",
        "sess-fork-new",
        "dk-03",
        SENTINEL_QU,
    );
    b_fork_tomb.sessions[0].title = Some(SENTINEL_QU.into());
    b_fork_tomb.sessions[0].vendor_meta = Some(json!({"summary": SENTINEL_QU}));
    let r_ft = unwrap_applied(store.ingest_batch(&b_fork_tomb, 2_250).unwrap());
    assert_eq!(r_ft.skipped_tombstoned_events, 1);
    let (ft_title, ft_meta, ft_purged): (Option<String>, String, Option<i64>) = store
        .connection()
        .query_row(
            "SELECT title, vendor_meta, text_purged_at FROM sessions WHERE native_session_id = 'sess-fork-new'",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .unwrap();
    assert_eq!(
        (ft_title, ft_meta.as_str(), ft_purged),
        (None, "{}", Some(2_250))
    );

    // WAL checkpoint + live byte scan: ZERO bytes of SENTINEL_QU anywhere in store.db or WAL!
    store.checkpoint_wal_truncate().unwrap();
    assert_eq!(
        scan_dir_for_needle(dir.path(), SENTINEL_QU.as_bytes()),
        Vec::<String>::new()
    );
}

#[test]
fn m2a_04_project_purge_with_reused_topic_key_after_supersede_succeeds_and_matches_plan() {
    let mut store = TruthStore::open_in_memory().unwrap();
    insert_project(&store, "p1");

    let mut req_a = base_project_req("p1", "First", "Original body");
    req_a.topic_key = Some("topic".into());
    let (mid_a, _, _) = unwrap_written(store.remember(&req_a, 100).unwrap());

    let mut req_b = base_project_req("p1", "Second", "Replacement body");
    req_b.supersedes_memory_id = Some(mid_a);
    let _ = unwrap_written(store.remember(&req_b, 101).unwrap());

    // Reuse freed `topic_key = "topic"` in Memory C.
    req_a.body = "Brand new body".into();
    let _ = unwrap_written(store.remember(&req_a, 102).unwrap());

    let target = PurgeTarget::Project(ProjectId::from_raw("p1"));
    let PurgePlanOutcome::Planned(plan) = store.plan_purge(&target).unwrap() else {
        panic!("expected plan");
    };
    assert_eq!(plan.memories_to_delete, 3);
    assert!(
        plan.deleted_memories
            .iter()
            .all(|n| n.reason == DeletedMemoryReason::ProjectScope)
    );

    let PurgeOutcome::Purged(rep) = store.purge(&target, 103).unwrap() else {
        panic!("expected Purged without UNIQUE uq_memories_topic error");
    };
    assert_eq!(rep.memories_deleted, 3);
    assert_eq!(rep.deleted_memories, plan.deleted_memories);
}

#[test]
fn m2a_05_purge_verifies_elsewhere_binding_live_not_stale_db_state() {
    let mut store = TruthStore::open_in_memory().unwrap();
    insert_project(&store, "p1");

    let mut b1 = one_event_batch("/logs/el.jsonl", "sess-1", "ev-a", SENTINEL_QU);
    b1.sessions[0].project_id = Some(ProjectId::from_raw("p1"));
    let r1 = unwrap_applied(store.ingest_batch(&b1, 1_800).unwrap());

    // Two memories bound to ev-a: one unconfirmed, one human-approved.
    let mut r_unconf = base_project_req("p1", "Unconf", "Some other summary");
    r_unconf.native_session_id = Some("sess-1".into());
    r_unconf.quote = Some(SENTINEL_QU.into());
    let (m_unconf, v_unconf, _) = unwrap_written(store.remember(&r_unconf, 2_000).unwrap());

    let mut r_conf = base_project_req("p1", "Conf", "Approved summary");
    r_conf.native_session_id = Some("sess-1".into());
    r_conf.quote = Some(SENTINEL_QU.into());
    let (m_conf, v_conf, _) = unwrap_written(store.remember(&r_conf, 2_010).unwrap());
    approve_head(&mut store, &m_conf, &v_conf, 2_015);

    assert_eq!(
        store
            .verify_evidence(&VerifyScope::Version(v_unconf), None, 2_100, 10)
            .unwrap()
            .matched_not_promoted,
        1
    );
    assert_eq!(
        store
            .verify_evidence(&VerifyScope::Version(v_conf.clone()), None, 2_100, 10)
            .unwrap()
            .matched_not_promoted,
        1
    );

    // Mutate ev-a so it no longer contains SENTINEL_QU, and ingest ev-b containing SENTINEL_QU.
    // Deliberately do NOT run verify_evidence yet so DB still says `source_state = 'matched'` on ev-a!
    let mut ev_a_gone = b1.events[0].clone();
    ev_a_gone.text = "gone".into();
    ev_a_gone.parser_version = 2;
    let mut ev_b = make_event("claude_code", "sess-1", "ev-b", 1, SENTINEL_QU);
    ev_b.occurred_at = Some(1_850);
    let b2 = IngestBatch {
        expected_cursor: Some(r1.cursor),
        next_cursor: make_cursor(20),
        parser_version: 2,
        events: vec![ev_a_gone, ev_b],
        ..b1
    };
    unwrap_applied(store.ingest_batch(&b2, 2_200).unwrap());

    // Purge ev-b: live binding check on ev-a MUST discover ev-a is invalidated!
    let ev_b_id = derive_event_id("claude_code", "ev-b");
    let PurgeOutcome::Purged(rep) = store.purge(&PurgeTarget::Event(ev_b_id), 2_300).unwrap()
    else {
        panic!("expected purged");
    };
    assert!(
        !rep.retained_memories
            .iter()
            .any(|n| n.reason == RetainedMemoryReason::EvidenceBoundElsewhere),
        "stale ev-a binding must NOT be treated as EvidenceBoundElsewhere: {rep:?}"
    );
    assert!(rep.deleted_memories.iter().any(|n| n.memory_id == m_unconf));
    assert!(
        rep.retained_memories
            .iter()
            .any(|n| n.memory_id == m_conf && n.reason == RetainedMemoryReason::HumanConfirmedCopy)
    );
    let (st, q): (String, Option<String>) = store
        .connection()
        .query_row(
            "SELECT source_state, quote FROM memory_evidence WHERE version_id = ?1 AND ord = 0",
            params![v_conf.as_str()],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!((st.as_str(), q), ("purged", None));
}

#[test]
fn m2a_06_source_fields_and_vendor_meta_reject_or_scrub_all_credentials() {
    let dir = tempfile::tempdir().unwrap();
    let mut store = TruthStore::open(&dir.path().join("store.db")).unwrap();
    let ghp = "ghp_AbCdEfGhIjKlMnOpQrStUvWxYz0123456789";
    let pw = "LargeTestPassword1234";

    // Invalid fingerprint (token or non-hex) -> InvalidFingerprint, zero writes.
    let before = (full_snapshot(&store), total_changes(&store));
    let mut bad_fp = one_event_batch("/logs/s.jsonl", "s1", "dk-fp", "clean");
    bad_fp.fingerprint = Some(ghp.into());
    assert_eq!(
        store.ingest_batch(&bad_fp, 100).unwrap(),
        IngestOutcome::InvalidBatch(InvalidBatchReason::InvalidFingerprint)
    );
    assert_eq!((full_snapshot(&store), total_changes(&store)), before);

    // Locator with token gets hashed to `sha256:...`; vendor_meta strips KV passwords & nested/invalid keys.
    let raw_locator = format!("/work/{ghp}/session.jsonl");
    let mut batch = one_event_batch(&raw_locator, "s1", "dk-ok", &format!("password={pw}"));
    batch.fingerprint = Some("0123456789abcdef0123456789abcdef".into());
    let mixed_meta = json!({
        "password": pw,
        "nested": {"inner": "dropped"},
        "bad key": "dropped",
        "too_long": "x".repeat(201),
        "model.name": "claude_4"
    });
    batch.sessions[0].vendor_meta = Some(mixed_meta.clone());
    batch.events[0].vendor_meta = mixed_meta;
    let r1 = unwrap_applied(store.ingest_batch(&batch, 120).unwrap());
    assert_eq!(r1.events_inserted, 1);

    let stored_loc: String = store
        .connection()
        .query_row(
            "SELECT locator FROM sources WHERE id = ?1",
            [r1.source_id],
            |r| r.get(0),
        )
        .unwrap();
    assert!(stored_loc.starts_with("sha256:") && stored_loc.len() == 7 + 64);

    // Second batch using the SAME raw sensitive locator resolves the same hashed source cleanly.
    let mut b2 = one_event_batch(&raw_locator, "s1", "dk-ok-2", "clean follow-up");
    b2.sessions[0].vendor_meta = None;
    b2.expected_cursor = Some(r1.cursor);
    b2.next_cursor = make_cursor(20);
    let r2 = unwrap_applied(store.ingest_batch(&b2, 130).unwrap());
    assert_eq!(r2.source_id, r1.source_id);

    let (ev_meta, sess_meta): (String, String) = store
        .connection()
        .query_row(
            "SELECT e.vendor_meta, s.vendor_meta FROM events e, sessions s WHERE e.dedupe_key = 'dk-ok'",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!(ev_meta, r#"{"model.name":"claude_4"}"#);
    assert_eq!(sess_meta, r#"{"model.name":"claude_4"}"#);

    // Invalid author_basis (uppercase/space) -> isolated as invalid_identity.
    let mut b_bad_basis = one_event_batch("/logs/basis.jsonl", "s1", "dk-basis", "hi");
    b_bad_basis.events[0].author_basis = "Invalid Basis!".into();
    let r_bb = unwrap_applied(store.ingest_batch(&b_bad_basis, 140).unwrap());
    assert_eq!((r_bb.events_inserted, r_bb.skipped_invalid_events), (0, 1));

    store.checkpoint_wal_truncate().unwrap();
    for secret in [ghp, pw] {
        assert_eq!(
            scan_dir_for_needle(dir.path(), secret.as_bytes()),
            Vec::<String>::new(),
            "secret {secret} leaked on disk/WAL"
        );
    }
}

#[test]
fn m2a_07_alias_normalization_checks_raw_and_normalized_paths_and_strict_git_remotes() {
    let dir = tempfile::tempdir().unwrap();
    let mut store = TruthStore::open(&dir.path().join("store.db")).unwrap();

    // Raw path matches URL credential rule before `//` collapsing -> rejected!
    let raw_url_path = "/tmp/https://alice:RawSecret1234@localhost/test";
    assert_eq!(
        store
            .ensure_project(
                &ProjectIdentity {
                    cwd: Some(raw_url_path.into()),
                    ..ProjectIdentity::default()
                },
                10,
            )
            .unwrap(),
        EnsureProjectOutcome::InvalidIdentity
    );
    assert_eq!(store.resolve_project_by_path(raw_url_path).unwrap(), None);

    // Ambiguous unescaped `/` in remote password & token in host -> rejected! Host names are
    // lowercased before storing, so the raw spelling has to be checked too.
    let aws = ["AKIA", "IOSFODNN7EXAMPLE"].concat();
    for bad_remote in [
        "https://user:1234/PassWORD567@host/repo.git",
        "https://ghp_AbCdEfGhIjKlMnOpQrStUvWxYz0123456789/repo.git",
        &format!("https://{aws}/repo.git"),
        &format!("file://{aws}/repo.git"),
        &format!("file://alice@{aws}/repo.git"),
        "https://[:::]/repo.git",
    ] {
        assert_eq!(
            store
                .ensure_project(
                    &ProjectIdentity {
                        git_remote: Some(bad_remote.into()),
                        ..ProjectIdentity::default()
                    },
                    20,
                )
                .unwrap(),
            EnsureProjectOutcome::InvalidIdentity
        );
    }

    // `file://alice@localhost/Repo.git` strips `alice@` cleanly!
    let rep = unwrap_resolved(
        store
            .ensure_project(
                &ProjectIdentity {
                    git_remote: Some("file://alice@localhost/Repo.git".into()),
                    ..ProjectIdentity::default()
                },
                30,
            )
            .unwrap(),
    );
    assert_eq!(
        rep.added_aliases,
        vec![(
            siltbed_core::ingest::ProjectAliasKind::GitRemote,
            "file:///Repo".to_string()
        )]
    );

    store.checkpoint_wal_truncate().unwrap();
    for leak in [
        "RawSecret1234",
        "PassWORD567",
        "ghp_AbCdEfGhIjKlMnOpQrStUvWxYz0123456789",
        "alice",
        &aws.to_ascii_lowercase(),
    ] {
        assert_eq!(
            scan_dir_for_needle(dir.path(), leak.as_bytes()),
            Vec::<String>::new(),
            "unexpected leak of {leak}"
        );
    }
}

#[test]
fn m2a_09_exact_replay_with_duplicate_links_and_invalid_session_ids_does_zero_writes() {
    let mut store = TruthStore::open_in_memory().unwrap();

    // Case 1: Same (session, event) declared twice in one batch with ordinal 0 then 1.
    let mut b1 = one_event_batch("/logs/dup.jsonl", "sess-1", "dk-dup", "hello");
    let mut e2 = b1.events[0].clone();
    e2.ordinal = 1;
    b1.events.push(e2);
    let r1 = unwrap_applied(store.ingest_batch(&b1, 1_000).unwrap());
    assert_eq!(r1.links_upserted, 1);

    b1.expected_cursor = Some(r1.cursor);
    let before1 = (full_snapshot(&store), total_changes(&store));
    let r1_rep = unwrap_applied(store.ingest_batch(&b1, 1_100).unwrap());
    assert_eq!((r1_rep.links_upserted, r1_rep.commit_seq), (0, None));
    assert_eq!((full_snapshot(&store), total_changes(&store)), before1);

    // Case 2: Invalid session ID event -> issue position is `"event:?#0"` independent of cursor.
    let mut b2 = one_event_batch("/logs/inv.jsonl", "invalid id", "dk-inv", "hello");
    let r2 = unwrap_applied(store.ingest_batch(&b2, 1_200).unwrap());
    assert_eq!(r2.issues_recorded, 1);

    b2.expected_cursor = Some(r2.cursor);
    let before2 = (full_snapshot(&store), total_changes(&store));
    let r2_rep = unwrap_applied(store.ingest_batch(&b2, 1_300).unwrap());
    assert_eq!(r2_rep.issues_recorded, 0);
    assert_eq!((full_snapshot(&store), total_changes(&store)), before2);
    let positions: Vec<String> = store
        .connection()
        .prepare("SELECT position FROM ingest_issues ORDER BY position")
        .unwrap()
        .query_map([], |r| r.get(0))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    assert_eq!(positions, vec!["event:?#0"]);
}

#[test]
fn m2a_10_relative_git_common_dir_resolves_against_cwd_and_relative_paths_without_base_ignored() {
    let mut store = TruthStore::open_in_memory().unwrap();

    let pa = unwrap_resolved(
        store
            .ensure_project(
                &ProjectIdentity {
                    git_common_dir: Some(".git".into()),
                    cwd: Some("/a".into()),
                    ..ProjectIdentity::default()
                },
                200,
            )
            .unwrap(),
    );
    let pb = unwrap_resolved(
        store
            .ensure_project(
                &ProjectIdentity {
                    git_common_dir: Some(".git".into()),
                    cwd: Some("/b".into()),
                    ..ProjectIdentity::default()
                },
                210,
            )
            .unwrap(),
    );
    assert!(pa.created && pb.created);
    assert_ne!(pa.project_id, pb.project_id);
    assert!(pa.added_aliases.iter().any(|(k, v)| *k
        == siltbed_core::ingest::ProjectAliasKind::GitCommonDir
        && v == "/a/.git"));
    assert!(pb.added_aliases.iter().any(|(k, v)| *k
        == siltbed_core::ingest::ProjectAliasKind::GitCommonDir
        && v == "/b/.git"));

    // Relative paths without absolute base are ignored -> InvalidIdentity.
    for bad in [
        ProjectIdentity {
            git_common_dir: Some(".git".into()),
            ..ProjectIdentity::default()
        },
        ProjectIdentity {
            cwd: Some("relative/dir".into()),
            t3_workspace: Some("relative/ws".into()),
            ..ProjectIdentity::default()
        },
    ] {
        assert_eq!(
            store.ensure_project(&bad, 220).unwrap(),
            EnsureProjectOutcome::InvalidIdentity
        );
    }
}

#[test]
fn m2a_11_borrowed_prefix_iteration_is_linear_and_rejects_overlong_paths() {
    // Borrowed prefixes point directly inside the input buffer (zero intermediate String allocation).
    let deep_ok = "/x".repeat(2000);
    assert_eq!(deep_ok.len(), 4000);
    let base_ptr = deep_ok.as_ptr() as usize;
    let end_ptr = base_ptr + deep_ok.len();
    let mut count = 0usize;
    for prefix in iter_path_ancestor_prefixes(&deep_ok) {
        let p = prefix.as_ptr() as usize;
        assert!(p >= base_ptr && p + prefix.len() <= end_ptr);
        count += 1;
    }
    assert_eq!(count, 2001);

    // Paths exceeding 4096 bytes are rejected everywhere.
    assert_eq!(MAX_ALIAS_PATH_BYTES, 4096);
    let too_long = "/x".repeat(2049);
    assert_eq!(too_long.len(), 4098);
    assert_eq!(normalize_alias_path(&too_long), None);
    assert!(iter_path_ancestor_prefixes(&too_long).next().is_none());

    let mut store = TruthStore::open_in_memory().unwrap();
    let p_root = unwrap_resolved(
        store
            .ensure_project(
                &ProjectIdentity {
                    cwd: Some("/x/x".into()),
                    ..ProjectIdentity::default()
                },
                100,
            )
            .unwrap(),
    )
    .project_id;
    assert_eq!(
        store.resolve_project_by_path(&deep_ok).unwrap(),
        Some(p_root)
    );
    assert_eq!(store.resolve_project_by_path(&too_long).unwrap(), None);
    assert_eq!(
        store
            .ensure_project(
                &ProjectIdentity {
                    cwd: Some(too_long),
                    ..ProjectIdentity::default()
                },
                110,
            )
            .unwrap(),
        EnsureProjectOutcome::InvalidIdentity
    );
}

#[test]
fn m2a_12_long_acyclic_session_parent_chain_preserved_while_real_cycles_ignored() {
    let mut store = TruthStore::open_in_memory().unwrap();
    let mut batch = one_event_batch("/logs/chain.jsonl", "s0", "dk-0", "root");
    batch.sessions = (0..=66)
        .map(|i| {
            let mut s = make_session(&format!("s{i}"));
            if i > 0 {
                s.parent_native_session_id = Some(format!("s{}", i - 1));
            }
            s
        })
        .collect();
    let r1 = unwrap_applied(store.ingest_batch(&batch, 10).unwrap());

    let roots: Vec<String> = store
        .connection()
        .prepare(
            "SELECT native_session_id FROM sessions WHERE parent_session_id IS NULL ORDER BY native_session_id",
        )
        .unwrap()
        .query_map([], |r| r.get(0))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    assert_eq!(roots, vec!["s0"]);

    // Closing the 67-node loop (s0 -> s66) MUST be detected as a real cycle and ignored!
    let mut s0_loop = make_session("s0");
    s0_loop.parent_native_session_id = Some("s66".into());
    let b_cycle = IngestBatch {
        expected_cursor: Some(r1.cursor),
        next_cursor: make_cursor(20),
        sessions: vec![s0_loop],
        events: Vec::new(),
        ..batch
    };
    unwrap_applied(store.ingest_batch(&b_cycle, 20).unwrap());
    let roots_after: Vec<String> = store
        .connection()
        .prepare(
            "SELECT native_session_id FROM sessions WHERE parent_session_id IS NULL ORDER BY native_session_id",
        )
        .unwrap()
        .query_map([], |r| r.get(0))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    assert_eq!(roots_after, vec!["s0"]);
}

#[test]
fn m2a_13_sweep_extreme_timestamp_overflow_does_not_prematurely_expire() {
    let mut store = TruthStore::open_in_memory().unwrap();
    insert_project(&store, "p1");
    let mut req = base_project_req("p1", "Policy", SENTINEL_QU);
    req.quote = Some(SENTINEL_QU.into());
    let (_, vid, _) = unwrap_written(store.remember(&req, i64::MAX - 1).unwrap());

    let rep = store
        .verify_evidence(&VerifyScope::Sweep, None, i64::MAX, 10)
        .unwrap();
    assert_eq!((rep.pending, rep.unmatched), (1, 0));
    let state: String = store
        .connection()
        .query_row(
            "SELECT source_state FROM memory_evidence WHERE version_id = ?1 AND ord = 0",
            params![vid.as_str()],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(state, "pending");
}

fn ingest_ver_event(
    store: &mut TruthStore,
    cursor_in: Option<SourceCursor>,
    offset: u64,
    dk: &str,
    text: &str,
    pv: i64,
    arv: i64,
) -> (SourceCursor, crate::IngestReport) {
    let mut ev = make_event("claude_code", "s-ver", dk, 0, text);
    ev.parser_version = pv;
    ev.author_rule_version = arv;
    let b = IngestBatch {
        provider: "claude_code".into(),
        locator: "/logs/ver3d.jsonl".into(),
        expected_cursor: cursor_in,
        next_cursor: make_cursor(offset),
        fingerprint: None,
        parser_version: pv,
        sessions: vec![make_session("s-ver")],
        events: vec![ev],
        issues: Vec::new(),
    };
    let rep = unwrap_applied(
        store
            .ingest_batch(&b, 1_000 + i64::try_from(offset).unwrap())
            .unwrap(),
    );
    let next = rep.cursor.clone();
    (next, rep)
}

#[test]
fn m2a_14_version_three_dimensions_up_down_and_mixed() {
    let mut store = TruthStore::open_in_memory().unwrap();
    let cur_rv = i64::from(REDACTOR_VERSION);
    let (mut cur, r0) = ingest_ver_event(&mut store, None, 1, "dk-3d", "v0", 5, 5);
    assert_eq!(r0.events_inserted, 1);

    // 1. parser_version UP only -> updates; DOWN only -> keeps.
    let (c, r) = ingest_ver_event(&mut store, Some(cur), 2, "dk-3d", "pv-up", 6, 5);
    cur = c;
    assert_eq!(r.events_updated, 1);
    let (c, r) = ingest_ver_event(&mut store, Some(cur), 3, "dk-3d", "pv-down", 5, 5);
    cur = c;
    assert_eq!(r.events_updated, 0);

    // 2. author_rule_version UP only -> updates; DOWN only -> keeps.
    let (c, r) = ingest_ver_event(&mut store, Some(cur), 4, "dk-3d", "arv-up", 6, 6);
    cur = c;
    assert_eq!(r.events_updated, 1);
    let (c, r) = ingest_ver_event(&mut store, Some(cur), 5, "dk-3d", "arv-down", 6, 5);
    cur = c;
    assert_eq!(r.events_updated, 0);

    // 3. Mixed: parser_version UP + author_rule_version DOWN -> keeps!
    let (c, r) = ingest_ver_event(&mut store, Some(cur), 6, "dk-3d", "pv-up-arv-down", 7, 5);
    cur = c;
    assert_eq!(r.events_updated, 0);

    // 4. redactor_version UP only (stored rv = cur_rv - 1) -> updates!
    store
        .connection()
        .execute(
            "UPDATE events SET redactor_version = ?1 WHERE dedupe_key = 'dk-3d'",
            [cur_rv - 1],
        )
        .unwrap();
    let (c, r) = ingest_ver_event(&mut store, Some(cur), 7, "dk-3d", "rv-up", 6, 6);
    cur = c;
    assert_eq!(r.events_updated, 1);

    // 5. redactor_version DOWN only (stored rv = cur_rv + 1) -> keeps!
    store
        .connection()
        .execute(
            "UPDATE events SET redactor_version = ?1 WHERE dedupe_key = 'dk-3d'",
            [cur_rv + 1],
        )
        .unwrap();
    let (c, r) = ingest_ver_event(&mut store, Some(cur), 8, "dk-3d", "rv-down", 6, 6);
    cur = c;
    assert_eq!(r.events_updated, 0);

    // 6. Mixed: parser_version UP + author_rule_version UP, but redactor_version DOWN -> keeps!
    let (_, r) = ingest_ver_event(&mut store, Some(cur), 9, "dk-3d", "mixed-rv-down", 9, 9);
    assert_eq!(r.events_updated, 0);

    let stored_text: String = store
        .connection()
        .query_row(
            "SELECT text FROM events WHERE dedupe_key = 'dk-3d'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(stored_text, "rv-up");
}

#[test]
fn m2a_14_sweep_covers_promoted_matched_not_promoted_ambiguous_pending_and_unmatched() {
    let mut store = TruthStore::open_in_memory().unwrap();
    insert_project(&store, "p1");

    let q_promo = "Always run clippy before pushing commits.";
    let q_handoff = "Always keep handoff branches tidy.";
    let q_amb = "Always document breaking API changes.";
    let q_miss = "Always verify backup restoration monthly.";

    let mut s = make_session("s-sw");
    s.project_id = Some(ProjectId::from_raw("p1"));
    let mk_ev = |dk: &str, ord: i64, text: &str| {
        let mut ev = make_event("claude_code", "s-sw", dk, ord, text);
        ev.occurred_at = Some(9_500);
        ev
    };
    let b = IngestBatch {
        provider: "claude_code".into(),
        locator: "/logs/sw.jsonl".into(),
        expected_cursor: None,
        next_cursor: make_cursor(10),
        fingerprint: None,
        parser_version: 1,
        sessions: vec![s],
        events: vec![
            mk_ev("dk-p", 0, q_promo),
            mk_ev("dk-h", 1, q_handoff),
            mk_ev("dk-a1", 2, q_amb),
            mk_ev("dk-a2", 3, q_amb),
        ],
        issues: Vec::new(),
    };
    unwrap_applied(store.ingest_batch(&b, 9_600).unwrap());

    // 1. Promotable durable memory -> Sweep promotes!
    let mut r1 = base_project_req("p1", "Promo", q_promo);
    r1.native_session_id = Some("s-sw".into());
    r1.quote = Some(q_promo.into());
    unwrap_written(store.remember(&r1, 10_000).unwrap());

    // 2. Handoff memory -> Sweep matches but does NOT promote (`matched_not_promoted`)!
    let mut r2 = base_project_req("p1", "Handoff", q_handoff);
    r2.lifecycle = Lifecycle::Handoff;
    r2.native_session_id = Some("s-sw".into());
    r2.quote = Some(q_handoff.into());
    unwrap_written(store.remember(&r2, 10_010).unwrap());

    // 3. Ambiguous quote (2 events) -> Sweep marks `ambiguous`!
    let mut r3 = base_project_req("p1", "Amb", q_amb);
    r3.native_session_id = Some("s-sw".into());
    r3.quote = Some(q_amb.into());
    unwrap_written(store.remember(&r3, 10_020).unwrap());

    // 4. Unmatched quote (0 events, < 24h) -> Sweep keeps `pending`; then >= 24h -> `unmatched`!
    let mut r4 = base_project_req("p1", "Miss", q_miss);
    r4.native_session_id = Some("s-sw".into());
    r4.quote = Some(q_miss.into());
    unwrap_written(store.remember(&r4, 10_030).unwrap());

    let sw1 = store
        .verify_evidence(&VerifyScope::Sweep, None, 10_500, 100)
        .unwrap();
    assert_eq!(
        (
            sw1.processed,
            sw1.promoted,
            sw1.matched_not_promoted,
            sw1.ambiguous,
            sw1.pending,
            sw1.unmatched
        ),
        (4, 1, 1, 1, 1, 0)
    );

    let sw2 = store
        .verify_evidence(&VerifyScope::Sweep, None, 10_030 + 86_400_000, 100)
        .unwrap();
    assert_eq!((sw2.processed, sw2.unmatched), (1, 1));
}

#[test]
fn m2a_14_version_scope_covers_unmatched_revoked_and_stale_outcomes() {
    let mut store = TruthStore::open_in_memory().unwrap();
    insert_project(&store, "p1");

    let q_verb = "Always verify WAL truncation in tests.";
    let q_app = "Always use strict allowlists on metadata.";
    let q_exp = "Never present in logs so expires after 24h.";

    let mut s = make_session("s-vscope");
    s.project_id = Some(ProjectId::from_raw("p1"));
    let mk_ev = |dk: &str, ord: i64, text: &str, pv: i64| {
        let mut ev = make_event("claude_code", "s-vscope", dk, ord, text);
        ev.occurred_at = Some(9_500);
        ev.parser_version = pv;
        ev
    };
    let b1 = IngestBatch {
        provider: "claude_code".into(),
        locator: "/logs/vscope.jsonl".into(),
        expected_cursor: None,
        next_cursor: make_cursor(10),
        fingerprint: None,
        parser_version: 1,
        sessions: vec![s.clone()],
        events: vec![mk_ev("dk-v", 0, q_verb, 1), mk_ev("dk-a", 1, q_app, 1)],
        issues: Vec::new(),
    };
    let cur1 = unwrap_applied(store.ingest_batch(&b1, 9_600).unwrap()).cursor;

    // 1. Verbatim promoted -> event mutates -> Version scope revokes!
    let mut r_v = base_project_req("p1", "Verb", q_verb);
    r_v.native_session_id = Some("s-vscope".into());
    r_v.quote = Some(q_verb.into());
    let (_, v_verb, _) = unwrap_written(store.remember(&r_v, 10_000).unwrap());
    assert_eq!(
        store
            .verify_evidence(&VerifyScope::Version(v_verb.clone()), None, 10_050, 10)
            .unwrap()
            .promoted,
        1
    );

    // 2. Approved matched -> event mutates -> Version scope marks stale!
    let mut r_a = base_project_req("p1", "App", "Approved summary");
    r_a.native_session_id = Some("s-vscope".into());
    r_a.quote = Some(q_app.into());
    let (m_a, v_app, _) = unwrap_written(store.remember(&r_a, 10_010).unwrap());
    approve_head(&mut store, &m_a, &v_app, 10_020);
    assert_eq!(
        store
            .verify_evidence(&VerifyScope::Version(v_app.clone()), None, 10_050, 10)
            .unwrap()
            .matched_not_promoted,
        1
    );

    // 3. Pending quote after 24h -> Version scope marks unmatched!
    let mut r_e = base_project_req("p1", "Exp", q_exp);
    r_e.native_session_id = Some("s-vscope".into());
    r_e.quote = Some(q_exp.into());
    let (_, v_exp, _) = unwrap_written(store.remember(&r_e, 10_030).unwrap());

    // Mutate both bound events under parser_version = 2.
    let b2 = IngestBatch {
        expected_cursor: Some(cur1),
        next_cursor: make_cursor(20),
        parser_version: 2,
        sessions: vec![s],
        events: vec![
            mk_ev("dk-v", 0, "Replaced text 1", 2),
            mk_ev("dk-a", 1, "Replaced text 2", 2),
        ],
        ..b1
    };
    unwrap_applied(store.ingest_batch(&b2, 10_100).unwrap());

    let rv = store
        .verify_evidence(&VerifyScope::Version(v_verb.clone()), None, 10_200, 10)
        .unwrap();
    assert_eq!((rv.processed, rv.revoked), (1, 1));
    let verb_state: String = store
        .connection()
        .query_row(
            "SELECT source_state FROM memory_evidence WHERE version_id = ?1 AND ord = 0",
            params![v_verb.as_str()],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(verb_state, "stale");

    let ra = store
        .verify_evidence(&VerifyScope::Version(v_app), None, 10_200, 10)
        .unwrap();
    assert_eq!(ra.stale, 1);

    let re = store
        .verify_evidence(&VerifyScope::Version(v_exp), None, 10_030 + 86_400_000, 10)
        .unwrap();
    assert_eq!(re.unmatched, 1);
}

#[test]
fn m2a_14_events_scope_covers_all_reachable_outcomes() {
    let mut store = TruthStore::open_in_memory().unwrap();
    insert_project(&store, "p1");

    let q_p = "Always keep event scope promotion exact.";
    let q_h = "Always keep handoff evidence bound.";
    let q_miss = "Missing quote stays pending on unrelated event.";

    let mut s = make_session("s-evscope");
    s.project_id = Some(ProjectId::from_raw("p1"));
    let mk_ev = |dk: &str, ord: i64, text: &str| {
        let mut ev = make_event("claude_code", "s-evscope", dk, ord, text);
        ev.occurred_at = Some(9_500);
        ev
    };

    // Remember 3 pending memories BEFORE events arrive.
    let mut r_p = base_project_req("p1", "Promo", q_p);
    r_p.native_session_id = Some("s-evscope".into());
    r_p.quote = Some(q_p.into());
    unwrap_written(store.remember(&r_p, 10_000).unwrap());

    let mut r_h = base_project_req("p1", "Handoff", q_h);
    r_h.lifecycle = Lifecycle::Handoff;
    r_h.native_session_id = Some("s-evscope".into());
    r_h.quote = Some(q_h.into());
    unwrap_written(store.remember(&r_h, 10_010).unwrap());

    let mut r_m = base_project_req("p1", "Miss", q_miss);
    r_m.native_session_id = Some("s-evscope".into());
    r_m.quote = Some(q_miss.into());
    unwrap_written(store.remember(&r_m, 10_020).unwrap());

    let b = IngestBatch {
        provider: "claude_code".into(),
        locator: "/logs/evscope.jsonl".into(),
        expected_cursor: None,
        next_cursor: make_cursor(10),
        fingerprint: None,
        parser_version: 1,
        sessions: vec![s],
        events: vec![mk_ev("dk-ep", 0, q_p), mk_ev("dk-eh", 1, q_h)],
        issues: Vec::new(),
    };
    let rep = unwrap_applied(store.ingest_batch(&b, 10_050).unwrap());
    let e_p = derive_event_id("claude_code", "dk-ep");
    let e_h = derive_event_id("claude_code", "dk-eh");
    assert_eq!(rep.affected_event_ids.len(), 2);

    // Paged Events scope (`limit = 2`) returns `next = Some(...)`, then second page completes.
    let p1 = store
        .verify_evidence(
            &VerifyScope::Events(vec![e_p.clone(), e_h]),
            None,
            10_100,
            2,
        )
        .unwrap();
    assert_eq!(p1.processed, 2);
    assert!(p1.next.is_some());

    let p2 = store
        .verify_evidence(
            &VerifyScope::Events(vec![e_p.clone(), derive_event_id("claude_code", "dk-eh")]),
            p1.next.as_ref(),
            10_100,
            10,
        )
        .unwrap();
    assert!(p2.next.is_none());
    assert_eq!(
        (
            p1.promoted + p2.promoted,
            p1.matched_not_promoted + p2.matched_not_promoted,
            p1.pending + p2.pending
        ),
        (1, 1, 1)
    );

    // Re-running Events([e_p]) on unchanged bound event reports `still_valid = 1`, and >= 24h expires `r_m`!
    let p3 = store
        .verify_evidence(
            &VerifyScope::Events(vec![e_p]),
            None,
            10_020 + 86_400_000,
            10,
        )
        .unwrap();
    assert_eq!((p3.still_valid, p3.unmatched), (1, 1));
}

fn seed_10k_events_1k_memories_project(store: &mut TruthStore) -> ProjectId {
    let pid = unwrap_resolved(
        store
            .ensure_project(
                &ProjectIdentity {
                    name: Some("LargePurgeBench".into()),
                    cwd: Some("/workspace/large-purge".into()),
                    ..ProjectIdentity::default()
                },
                1_000,
            )
            .unwrap(),
    )
    .project_id;

    let mut cursor: Option<SourceCursor> = None;
    for s_idx in 0..50usize {
        let nsid = format!("bench-sess-{s_idx:03}");
        let mut sess = make_session(&nsid);
        sess.project_id = Some(pid.clone());
        let events = (0..200usize)
            .map(|e_idx| {
                let global_i = s_idx * 200 + e_idx;
                let mut ev = make_event(
                    "claude_code",
                    &nsid,
                    &format!("bench-dk-{global_i:05}"),
                    i64::try_from(e_idx).unwrap(),
                    &format!(
                        "Always keep benchmark event {global_i:05} deterministic and fast for purge testing with realistic payload padding."
                    ),
                );
                ev.occurred_at = Some(10_000 + i64::try_from(global_i).unwrap());
                ev
            })
            .collect();
        let next_cur = make_cursor(u64::try_from((s_idx + 1) * 200).unwrap());
        let batch = IngestBatch {
            provider: "claude_code".into(),
            locator: "/logs/large-purge.jsonl".into(),
            expected_cursor: cursor,
            next_cursor: next_cur,
            fingerprint: Some("0123456789abcdef0123456789abcdef".into()),
            parser_version: 1,
            sessions: vec![sess],
            events,
            issues: Vec::new(),
        };
        let rep = unwrap_applied(
            store
                .ingest_batch(&batch, 20_000 + i64::try_from(s_idx).unwrap())
                .unwrap(),
        );
        cursor = Some(rep.cursor);
    }

    for m_idx in 0..1_000usize {
        let is_global = m_idx >= 800;
        let body = if m_idx % 20 == 0 {
            format!(
                "Always keep benchmark event {:05} deterministic and fast for purge testing with realistic payload padding.",
                m_idx * 5
            )
        } else {
            format!("Independent summary memory #{m_idx:04} for large project purge benchmark.")
        };
        let mut req = base_project_req(pid.as_str(), &format!("BenchMem {m_idx}"), &body);
        req.native_session_id = Some(format!("bench-sess-{:03}", m_idx % 50));
        if is_global {
            req.scope = Scope::Global;
            req.project_id = None;
            req.origin_project_id = Some(pid.clone());
        }
        let (mid, vid, _) = unwrap_written(
            store
                .remember(&req, 50_000 + i64::try_from(m_idx).unwrap())
                .unwrap(),
        );
        if is_global && m_idx % 40 == 0 {
            approve_head(store, &mid, &vid, 60_000 + i64::try_from(m_idx).unwrap());
        }
    }
    pid
}

#[test]
#[ignore = "manual release benchmark"]
fn m2a_purge_perf_10k_events_1k_memories_under_2s() {
    use std::time::Instant;

    let dir = tempfile::tempdir().unwrap();
    let mut store = TruthStore::open(&dir.path().join("store.db")).unwrap();
    let pid = seed_10k_events_1k_memories_project(&mut store);

    let target = PurgeTarget::Project(pid);
    let t_plan = Instant::now();
    let PurgePlanOutcome::Planned(plan) = store.plan_purge(&target).unwrap() else {
        panic!("expected plan");
    };
    let plan_ms = t_plan.elapsed().as_secs_f64() * 1000.0;

    let t_purge = Instant::now();
    let PurgeOutcome::Purged(rep) = store.purge(&target, 100_000).unwrap() else {
        panic!("expected purged");
    };
    let purge_ms = t_purge.elapsed().as_secs_f64() * 1000.0;

    eprintln!(
        "[purge-perf] 10k events + 1k memories (800 project + 200 global): plan={plan_ms:.2} ms | purge={purge_ms:.2} ms | events_deleted={} memories_deleted={} retained={} wal_truncated={}",
        rep.events_deleted,
        rep.memories_deleted,
        rep.retained_memories.len(),
        rep.wal_truncated
    );
    assert_eq!(plan.events_to_delete, 10_000);
    assert_eq!(rep.events_deleted, 10_000);
    assert_eq!(rep.memories_deleted, plan.memories_to_delete);
    assert!(rep.wal_truncated);
    assert!(
        purge_ms < 2_000.0,
        "10k-event / 1k-memory project purge took {purge_ms:.2} ms (target < 2000 ms)"
    );
}
