//! Comprehensive §3.9 & §4 M2a automatic evidence verification tests:
//! Version / Events / Sweep scopes, late logs turning `unmatched` into `matched` & promoted,
//! 24-hour boundary, session classification retry, ambiguous non-retry vs bound-event change,
//! archived/dismissed filtering, paging, and repeat no-op zero writes.

use siltbed_core::ids::{EventId, MemoryId, ProjectId, VersionId};
use siltbed_core::ingest::derive_event_id;
use siltbed_core::model::{AuthorKind, EffectiveBasis, HeadState, Lifecycle};
use siltbed_core::trust::WriteActor;

use super::m2a_ingest::{full_snapshot, make_cursor, make_event, make_session, unwrap_resolved};
use super::{approve_head, base_project_req, total_changes, unwrap_written};
use crate::{
    ArchiveRequest, IngestBatch, IngestOutcome, ProjectIdentity, PurgeOutcome, PurgeTarget,
    TruthStore, VerifyScope,
};

const HOUR_24_MS: i64 = 24 * 60 * 60 * 1_000;

struct OneEventSpec<'a> {
    locator: &'a str,
    cursor_in: Option<u64>,
    cursor_out: u64,
    nsid: &'a str,
    project_id: Option<ProjectId>,
    cwd: Option<&'a str>,
    dk: &'a str,
    text: &'a str,
    occurred_at: i64,
    parser_version: i64,
}

fn ingest_one(store: &mut TruthStore, spec: &OneEventSpec<'_>) -> EventId {
    let mut sess = make_session(spec.nsid);
    sess.project_id = spec.project_id.clone();
    sess.cwd = spec.cwd.map(ToString::to_string);
    let mut ev = make_event("claude_code", spec.nsid, spec.dk, 0, spec.text);
    ev.occurred_at = Some(spec.occurred_at);
    ev.parser_version = spec.parser_version;

    let batch = IngestBatch {
        provider: "claude_code".into(),
        locator: spec.locator.into(),
        expected_cursor: spec.cursor_in.map(make_cursor),
        next_cursor: make_cursor(spec.cursor_out),
        fingerprint: None,
        parser_version: spec.parser_version,
        sessions: vec![sess],
        events: vec![ev],
        issues: Vec::new(),
    };
    assert!(matches!(
        store.ingest_batch(&batch, spec.occurred_at + 10).unwrap(),
        IngestOutcome::Applied(_)
    ));
    derive_event_id("claude_code", spec.dk)
}

fn create_dir_project(store: &mut TruthStore, cwd: &str) -> ProjectId {
    unwrap_resolved(
        store
            .ensure_project(
                &ProjectIdentity {
                    cwd: Some(cwd.into()),
                    ..ProjectIdentity::default()
                },
                1_000,
            )
            .unwrap(),
    )
    .project_id
}

fn evidence_state(store: &TruthStore, vid: &VersionId) -> (String, Option<String>) {
    store
        .connection()
        .query_row(
            "SELECT source_state, event_id FROM memory_evidence WHERE version_id = ?1 AND ord = 0",
            [vid.as_str()],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap()
}

fn memory_effective(
    store: &TruthStore,
    mid: &MemoryId,
) -> (Option<String>, Option<String>, String) {
    store
        .connection()
        .query_row(
            "SELECT effective_version_id, effective_basis, head_state FROM memories WHERE id = ?1",
            [mid.as_str()],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .unwrap()
}

#[test]
fn m2a_verify_version_scope_pending_promote_and_repeat_noop() {
    let mut store = TruthStore::open_in_memory().unwrap();
    let pid = create_dir_project(&mut store, "/repo/v1");

    let q1 = "Always run cargo clippy before commit.";
    let mut req1 = base_project_req(pid.as_str(), "Clippy", q1);
    req1.quote = Some(q1.into());
    let (m1, v1, _) = unwrap_written(store.remember(&req1, 10_000).unwrap());

    let before_pending = (full_snapshot(&store), total_changes(&store));
    let rep_p = store
        .verify_evidence(&VerifyScope::Version(v1.clone()), None, 10_100, 10)
        .unwrap();
    assert_eq!(
        (
            rep_p.processed,
            rep_p.pending,
            rep_p.promoted,
            rep_p.next.is_some()
        ),
        (1, 1, 0, false)
    );
    assert_eq!(
        (full_snapshot(&store), total_changes(&store)),
        before_pending
    );

    let eid1 = ingest_one(
        &mut store,
        &OneEventSpec {
            locator: "/logs/v1.jsonl",
            cursor_in: None,
            cursor_out: 1,
            nsid: "sess-1",
            project_id: Some(pid),
            cwd: None,
            dk: "dk-1",
            text: q1,
            occurred_at: 9_500,
            parser_version: 1,
        },
    );
    let rep_ok = store
        .verify_evidence(&VerifyScope::Version(v1.clone()), None, 10_200, 10)
        .unwrap();
    assert_eq!(rep_ok.promoted, 1);
    assert_eq!(
        evidence_state(&store, &v1),
        ("matched".into(), Some(eid1.as_str().into()))
    );
    assert_eq!(
        memory_effective(&store, &m1),
        (
            Some(v1.as_str().into()),
            Some(EffectiveBasis::HumanVerbatim.as_str().into()),
            HeadState::Active.as_str().into()
        )
    );

    let before_noop = (full_snapshot(&store), total_changes(&store));
    let rep_noop = store
        .verify_evidence(&VerifyScope::Version(v1), None, 10_300, 10)
        .unwrap();
    assert_eq!(rep_noop.still_valid, 1);
    assert_eq!((full_snapshot(&store), total_changes(&store)), before_noop);
}

#[test]
fn m2a_verify_version_scope_not_promoted_ambiguous_approved_and_handoff() {
    let mut store = TruthStore::open_in_memory().unwrap();
    let pid = create_dir_project(&mut store, "/repo/v2");

    let q_ok = "Always run cargo test before opening a PR.";
    let _ = ingest_one(
        &mut store,
        &OneEventSpec {
            locator: "/logs/v2.jsonl",
            cursor_in: None,
            cursor_out: 1,
            nsid: "sess-1",
            project_id: Some(pid.clone()),
            cwd: None,
            dk: "dk-ok",
            text: q_ok,
            occurred_at: 9_500,
            parser_version: 1,
        },
    );

    // 1. Summary != quote -> MatchedNotPromoted.
    let mut req_mnp = base_project_req(pid.as_str(), "Not verbatim", "Always skip tests");
    req_mnp.quote = Some(q_ok.into());
    let (m_mnp, v_mnp, _) = unwrap_written(store.remember(&req_mnp, 10_500).unwrap());
    assert_eq!(
        store
            .verify_evidence(&VerifyScope::Version(v_mnp.clone()), None, 10_600, 10)
            .unwrap()
            .matched_not_promoted,
        1
    );
    assert_eq!(evidence_state(&store, &v_mnp).0, "matched");
    assert_eq!(memory_effective(&store, &m_mnp).0, None);

    // 2. Two distinct candidate events -> ambiguous.
    let q_dup = "Never push broken migrations to main.";
    for (idx, dk) in [(1u64, "dk-3a"), (2u64, "dk-3b")] {
        let _ = ingest_one(
            &mut store,
            &OneEventSpec {
                locator: "/logs/v2.jsonl",
                cursor_in: Some(idx),
                cursor_out: idx + 1,
                nsid: "sess-1",
                project_id: Some(pid.clone()),
                cwd: None,
                dk,
                text: q_dup,
                occurred_at: 9_700 + i64::try_from(idx).unwrap() * 10,
                parser_version: 1,
            },
        );
    }
    let mut req_amb = base_project_req(pid.as_str(), "Ambiguous", q_dup);
    req_amb.quote = Some(q_dup.into());
    let (_, v_amb, _) = unwrap_written(store.remember(&req_amb, 10_700).unwrap());
    assert_eq!(
        store
            .verify_evidence(&VerifyScope::Version(v_amb.clone()), None, 10_800, 10)
            .unwrap()
            .ambiguous,
        1
    );
    assert_eq!(evidence_state(&store, &v_amb).0, "ambiguous");

    // 3. Human-approved version with pending evidence still verifies & matches.
    let mut req_app = base_project_req(pid.as_str(), "Approved first", q_ok);
    req_app.quote = Some(q_ok.into());
    let (m_app, v_app, _) = unwrap_written(store.remember(&req_app, 10_900).unwrap());
    approve_head(&mut store, &m_app, &v_app, 10_950);
    assert_eq!(
        store
            .verify_evidence(&VerifyScope::Version(v_app.clone()), None, 11_000, 10)
            .unwrap()
            .matched_not_promoted,
        1
    );
    assert_eq!(evidence_state(&store, &v_app).0, "matched");

    // 4. Handoff memory binds evidence without promoting.
    let mut req_ho = base_project_req(pid.as_str(), "Handoff", q_ok);
    req_ho.lifecycle = Lifecycle::Handoff;
    req_ho.quote = Some(q_ok.into());
    let (m_ho, v_ho, _) = unwrap_written(store.remember(&req_ho, 11_100).unwrap());
    assert_eq!(
        store
            .verify_evidence(&VerifyScope::Version(v_ho.clone()), None, 11_200, 10)
            .unwrap()
            .matched_not_promoted,
        1
    );
    assert_eq!(evidence_state(&store, &v_ho).0, "matched");
    assert_eq!(memory_effective(&store, &m_ho).0, None);
}

#[test]
fn m2a_verify_sweep_24h_boundary_late_log_recovery_and_paging() {
    let mut store = TruthStore::open_in_memory().unwrap();
    let pid = create_dir_project(&mut store, "/repo/late");

    let q1 = "记住，以后发版前必须跑完整集成测试。";
    let q2 = "Always verify database backups after purge.";
    let mut r1 = base_project_req(pid.as_str(), "Late 1", q1);
    r1.quote = Some(q1.into());
    let (m1, v1, _) = unwrap_written(store.remember(&r1, 10_000).unwrap());

    let mut r2 = base_project_req(pid.as_str(), "Late 2", q2);
    r2.quote = Some(q2.into());
    let (_, v2, _) = unwrap_written(store.remember(&r2, 10_500).unwrap());

    // 24h - 1 ms: stays pending with zero writes.
    let before_boundary = (full_snapshot(&store), total_changes(&store));
    let rep_just_before = store
        .verify_evidence(&VerifyScope::Sweep, None, 10_000 + HOUR_24_MS - 1, 10)
        .unwrap();
    assert_eq!(
        (
            rep_just_before.processed,
            rep_just_before.pending,
            rep_just_before.unmatched,
            rep_just_before.next.is_some()
        ),
        (2, 2, 0, false)
    );
    assert_eq!(
        (full_snapshot(&store), total_changes(&store)),
        before_boundary
    );

    let rep_page1 = store
        .verify_evidence(&VerifyScope::Sweep, None, 10_000 + HOUR_24_MS, 1)
        .unwrap();
    assert_eq!(
        (
            rep_page1.processed,
            rep_page1.unmatched,
            rep_page1.next.is_some()
        ),
        (1, 1, true)
    );
    assert_eq!(evidence_state(&store, &v1).0, "unmatched");
    assert_eq!(evidence_state(&store, &v2).0, "pending");

    let rep_page2 = store
        .verify_evidence(&VerifyScope::Sweep, None, 10_500 + HOUR_24_MS, 10)
        .unwrap();
    assert_eq!(
        (
            rep_page2.processed,
            rep_page2.unmatched,
            rep_page2.next.is_some()
        ),
        (1, 1, false)
    );
    assert_eq!(evidence_state(&store, &v2).0, "unmatched");

    // Late log arrives after 48h -> turns `unmatched` into `matched` & promotes!
    let late_eid = ingest_one(
        &mut store,
        &OneEventSpec {
            locator: "/logs/late.jsonl",
            cursor_in: None,
            cursor_out: 1,
            nsid: "sess-1",
            project_id: Some(pid),
            cwd: None,
            dk: "dk-late",
            text: q1,
            occurred_at: 9_000,
            parser_version: 1,
        },
    );
    let rep_late = store
        .verify_evidence(
            &VerifyScope::Events(vec![late_eid.clone()]),
            None,
            10_000 + 2 * HOUR_24_MS,
            10,
        )
        .unwrap();
    assert_eq!(rep_late.promoted, 1);
    assert_eq!(
        evidence_state(&store, &v1),
        ("matched".into(), Some(late_eid.as_str().into()))
    );
    assert_eq!(
        memory_effective(&store, &m1).1.as_deref(),
        Some("human_verbatim")
    );
}

#[test]
fn m2a_verify_unassigned_session_retries_after_backfill_and_bound_event_updates() {
    let mut store = TruthStore::open_in_memory().unwrap();
    let q = "Remember, always keep migrations deterministic.";
    let eid = ingest_one(
        &mut store,
        &OneEventSpec {
            locator: "/logs/unassigned.jsonl",
            cursor_in: None,
            cursor_out: 1,
            nsid: "sess-un",
            project_id: None,
            cwd: Some("/work/late-proj/sub"),
            dk: "dk-un",
            text: q,
            occurred_at: 9_500,
            parser_version: 1,
        },
    );

    let pid = unwrap_resolved(
        store
            .ensure_project(
                &ProjectIdentity {
                    git_remote: Some("https://github.com/acme/late-proj".into()),
                    ..ProjectIdentity::default()
                },
                1_000,
            )
            .unwrap(),
    )
    .project_id;

    let mut req = base_project_req(pid.as_str(), "Mig", q);
    req.native_session_id = Some("sess-un".into());
    req.quote = Some(q.into());
    let (mid, vid, _) = unwrap_written(store.remember(&req, 10_000).unwrap());

    // Session has project_id = NULL -> MUST stay pending (§3.9).
    let before_cls = store
        .verify_evidence(&VerifyScope::Version(vid.clone()), None, 10_100, 10)
        .unwrap();
    assert_eq!((before_cls.pending, before_cls.promoted), (1, 0));

    // Register cwd alias -> backfills session -> Events(backfilled) promotes!
    let bf = unwrap_resolved(
        store
            .ensure_project(
                &ProjectIdentity {
                    git_remote: Some("https://github.com/acme/late-proj".into()),
                    cwd: Some("/work/late-proj".into()),
                    ..ProjectIdentity::default()
                },
                10_200,
            )
            .unwrap(),
    );
    assert_eq!(bf.backfilled_sessions, 1);
    assert_eq!(bf.backfilled_event_ids, vec![eid.clone()]);
    let backfilled = VerifyScope::Events(bf.backfilled_event_ids);
    let promote_rep = store
        .verify_evidence(&backfilled, None, 10_300, 10)
        .unwrap();
    assert_eq!(promote_rep.promoted, 1);

    // Update bound event keeping sentence intact -> refreshed without revocation.
    let _ = ingest_one(
        &mut store,
        &OneEventSpec {
            locator: "/logs/unassigned.jsonl",
            cursor_in: Some(1),
            cursor_out: 2,
            nsid: "sess-un",
            project_id: None,
            cwd: None,
            dk: "dk-un",
            text: &format!("Note. {q}"),
            occurred_at: 9_500,
            parser_version: 2,
        },
    );
    let refresh_rep = store
        .verify_evidence(&VerifyScope::Events(vec![eid.clone()]), None, 10_400, 10)
        .unwrap();
    assert_eq!((refresh_rep.refreshed, refresh_rep.revoked), (1, 0));

    // Update bound event removing sentence -> stale & revoked!
    let _ = ingest_one(
        &mut store,
        &OneEventSpec {
            locator: "/logs/unassigned.jsonl",
            cursor_in: Some(2),
            cursor_out: 3,
            nsid: "sess-un",
            project_id: None,
            cwd: None,
            dk: "dk-un",
            text: "Completely unrelated message now.",
            occurred_at: 9_500,
            parser_version: 3,
        },
    );
    let revoke_rep = store
        .verify_evidence(&VerifyScope::Events(vec![eid]), None, 10_500, 10)
        .unwrap();
    assert_eq!((revoke_rep.stale, revoke_rep.revoked), (1, 1));
    assert_eq!(evidence_state(&store, &vid).0, "stale");
    assert_eq!(memory_effective(&store, &mid).0, None);
}

fn archive_human(store: &mut TruthStore, memory_id: MemoryId, now_ms: i64) {
    let _ = store
        .archive(
            &ArchiveRequest {
                memory_id,
                actor: WriteActor::Human,
                expected_version: None,
                reason: "archive".into(),
            },
            now_ms,
        )
        .unwrap();
}

#[test]
fn m2a_verify_archived_skips_search_but_rechecks_existing_bindings() {
    let mut store = TruthStore::open_in_memory().unwrap();
    let pid = create_dir_project(&mut store, "/repo/arch");

    let q_arch = "Always enforce clippy pedantic warnings.";
    let mut req = base_project_req(pid.as_str(), "Archived", q_arch);
    req.quote = Some(q_arch.into());
    let (mid, vid, _) = unwrap_written(store.remember(&req, 10_000).unwrap());
    archive_human(&mut store, mid, 10_100);

    let eid = ingest_one(
        &mut store,
        &OneEventSpec {
            locator: "/logs/arch.jsonl",
            cursor_in: None,
            cursor_out: 1,
            nsid: "sess-1",
            project_id: Some(pid.clone()),
            cwd: None,
            dk: "dk-arch",
            text: q_arch,
            occurred_at: 9_500,
            parser_version: 1,
        },
    );
    assert_eq!(
        store
            .verify_evidence(&VerifyScope::Events(vec![eid]), None, 10_200, 10)
            .unwrap()
            .processed,
        0
    );
    assert_eq!(evidence_state(&store, &vid).0, "pending");

    let q2 = "记住，以后统一使用中文写提交说明。";
    let eid2 = ingest_one(
        &mut store,
        &OneEventSpec {
            locator: "/logs/arch.jsonl",
            cursor_in: Some(1),
            cursor_out: 2,
            nsid: "sess-1",
            project_id: Some(pid.clone()),
            cwd: None,
            dk: "dk-arch2",
            text: q2,
            occurred_at: 9_500,
            parser_version: 1,
        },
    );
    let mut req2 = base_project_req(pid.as_str(), "Bound then archived", q2);
    req2.quote = Some(q2.into());
    let (mid2, vid2, _) = unwrap_written(store.remember(&req2, 10_300).unwrap());
    assert_eq!(
        store
            .verify_evidence(&VerifyScope::Version(vid2.clone()), None, 10_350, 10)
            .unwrap()
            .promoted,
        1
    );
    archive_human(&mut store, mid2, 10_400);

    let mut ev_broken = make_event("claude_code", "sess-1", "dk-arch2", 0, q2);
    ev_broken.author_kind = AuthorKind::Agent;
    ev_broken.author_basis = "role_assistant".into();
    ev_broken.parser_version = 2;
    ev_broken.occurred_at = Some(9_500);
    let b_break = IngestBatch {
        provider: "claude_code".into(),
        locator: "/logs/arch.jsonl".into(),
        expected_cursor: Some(make_cursor(2)),
        next_cursor: make_cursor(3),
        fingerprint: None,
        parser_version: 2,
        sessions: vec![make_session("sess-1")],
        events: vec![ev_broken],
        issues: Vec::new(),
    };
    assert!(matches!(
        store.ingest_batch(&b_break, 10_500).unwrap(),
        IngestOutcome::Applied(_)
    ));
    let recheck = store
        .verify_evidence(&VerifyScope::Events(vec![eid2]), None, 10_600, 10)
        .unwrap();
    assert_eq!((recheck.stale, recheck.revoked), (1, 1));
    assert_eq!(evidence_state(&store, &vid2).0, "stale");
}

#[test]
fn m2a_verify_unknown_session_matches_by_project_and_ambiguous_never_auto_retries() {
    let mut store = TruthStore::open_in_memory().unwrap();
    let pid = create_dir_project(&mut store, "/repo/nosess");

    let q = "Always format Rust code with cargo fmt.";
    let eid = ingest_one(
        &mut store,
        &OneEventSpec {
            locator: "/logs/ns.jsonl",
            cursor_in: None,
            cursor_out: 1,
            nsid: "any-session-id",
            project_id: Some(pid.clone()),
            cwd: None,
            dk: "dk-ns1",
            text: q,
            occurred_at: 9_500,
            parser_version: 1,
        },
    );

    let mut req = base_project_req(pid.as_str(), "Fmt", q);
    req.native_session_id = None;
    req.quote = Some(q.into());
    let (_, vid, _) = unwrap_written(store.remember(&req, 10_000).unwrap());
    assert_eq!(
        store
            .verify_evidence(&VerifyScope::Events(vec![eid]), None, 10_100, 10)
            .unwrap()
            .promoted,
        1
    );
    assert_eq!(evidence_state(&store, &vid).0, "matched");

    // Ambiguous evidence does NOT auto-retry via Sweep, Version, or unrelated Events.
    let q_amb = "Never deploy Friday evening without approval.";
    let e_amb1 = ingest_one(
        &mut store,
        &OneEventSpec {
            locator: "/logs/ns.jsonl",
            cursor_in: Some(1),
            cursor_out: 2,
            nsid: "any-session-id",
            project_id: Some(pid.clone()),
            cwd: None,
            dk: "dk-amb-1",
            text: q_amb,
            occurred_at: 9_600,
            parser_version: 1,
        },
    );
    let e_amb2 = ingest_one(
        &mut store,
        &OneEventSpec {
            locator: "/logs/ns.jsonl",
            cursor_in: Some(2),
            cursor_out: 3,
            nsid: "any-session-id",
            project_id: Some(pid.clone()),
            cwd: None,
            dk: "dk-amb-2",
            text: q_amb,
            occurred_at: 9_700,
            parser_version: 1,
        },
    );
    let mut req_amb = base_project_req(pid.as_str(), "Amb", q_amb);
    req_amb.native_session_id = Some("any-session-id".into());
    req_amb.quote = Some(q_amb.into());
    let (_, vid_amb, _) = unwrap_written(store.remember(&req_amb, 10_200).unwrap());
    assert_eq!(
        store
            .verify_evidence(&VerifyScope::Version(vid_amb.clone()), None, 10_250, 10)
            .unwrap()
            .ambiguous,
        1
    );

    let before_amb = (full_snapshot(&store), total_changes(&store));
    assert_eq!(
        store
            .verify_evidence(&VerifyScope::Sweep, None, 10_200 + HOUR_24_MS, 10)
            .unwrap()
            .processed,
        0
    );
    assert_eq!(
        store
            .verify_evidence(&VerifyScope::Version(vid_amb.clone()), None, 10_300, 10)
            .unwrap()
            .unchanged,
        1
    );
    assert_eq!(
        store
            .verify_evidence(&VerifyScope::Events(vec![e_amb1]), None, 10_350, 10)
            .unwrap()
            .processed,
        0
    );
    assert_eq!((full_snapshot(&store), total_changes(&store)), before_amb);

    // Under revised §3.10 (M2A-02), an unconfirmed ambiguous memory whose quote matches a purged
    // event and has no live-verified binding elsewhere is hard-deleted entirely.
    assert!(matches!(
        store.purge(&PurgeTarget::Event(e_amb2), 10_400).unwrap(),
        PurgeOutcome::Purged(r) if r.memories_deleted == 1
    ));
    assert_eq!(evidence_row_count(&store, &vid_amb), 0);
}

fn evidence_row_count(store: &TruthStore, vid: &VersionId) -> i64 {
    store
        .connection()
        .query_row(
            "SELECT count(*) FROM memory_evidence WHERE version_id = ?1",
            [vid.as_str()],
            |r| r.get(0),
        )
        .unwrap()
}

#[test]
fn m2a_verify_ambiguous_rechecks_when_bound_event_itself_changes() {
    let mut store = TruthStore::open_in_memory().unwrap();
    let pid = create_dir_project(&mut store, "/repo/amb-rebind");
    let q = "Always validate SQLite version on startup.";
    let mut next_cursor: Option<u64> = None;
    let mut ingest_ar =
        |store: &mut TruthStore, dk: &str, text: &str, occurred_at: i64, pv: i64| {
            let out = next_cursor.map_or(1, |c| c + 1);
            let eid = ingest_one(
                store,
                &OneEventSpec {
                    locator: "/logs/ar.jsonl",
                    cursor_in: next_cursor,
                    cursor_out: out,
                    nsid: "sess-1",
                    project_id: Some(pid.clone()),
                    cwd: None,
                    dk,
                    text,
                    occurred_at,
                    parser_version: pv,
                },
            );
            next_cursor = Some(out);
            eid
        };

    let e1 = ingest_ar(&mut store, "dk-ar1", q, 9_500, 1);
    let mut req = base_project_req(pid.as_str(), "SQLite ver", q);
    req.quote = Some(q.into());
    let (mid, vid, _) = unwrap_written(store.remember(&req, 10_000).unwrap());
    assert_eq!(
        store
            .verify_evidence(&VerifyScope::Version(vid.clone()), None, 10_050, 10)
            .unwrap()
            .promoted,
        1
    );

    // Add two more events with same quote and mutate e1 so e1 breaks -> ambiguous (retaining event_id=e1).
    let e2 = ingest_ar(&mut store, "dk-ar2", q, 9_600, 1);
    let _ = ingest_ar(&mut store, "dk-ar3", q, 9_700, 1);
    let _ = ingest_ar(&mut store, "dk-ar1", "Different content 1", 9_500, 2);

    let r_amb = store
        .verify_evidence(&VerifyScope::Events(vec![e1.clone()]), None, 10_100, 10)
        .unwrap();
    assert_eq!((r_amb.ambiguous, r_amb.revoked), (1, 1));
    assert_eq!(
        evidence_state(&store, &vid),
        ("ambiguous".into(), Some(e1.as_str().into()))
    );

    // Remove quote from e3 so only e2 matches, then update bound e1 -> Events([e1]) re-checks ambiguous & promotes via e2.
    let _ = ingest_ar(&mut store, "dk-ar3", "No longer matching", 9_700, 2);
    let _ = ingest_ar(&mut store, "dk-ar1", "Still different content 1", 9_500, 3);
    let r_rebound = store
        .verify_evidence(&VerifyScope::Events(vec![e1]), None, 10_200, 10)
        .unwrap();
    assert_eq!(r_rebound.promoted, 1);
    assert_eq!(
        evidence_state(&store, &vid),
        ("matched".into(), Some(e2.as_str().into()))
    );
    assert_eq!(
        memory_effective(&store, &mid).1.as_deref(),
        Some("human_verbatim")
    );
}

/// Rows usually stay in scope after a check, so paging must move past them instead of returning
/// the same page forever.
#[test]
fn m2a_verify_paging_visits_every_row_once_and_ends() {
    let mut store = TruthStore::open_in_memory().unwrap();
    let pid = unwrap_resolved(
        store
            .ensure_project(
                &ProjectIdentity {
                    cwd: Some("/repo/page".into()),
                    ..ProjectIdentity::default()
                },
                1_000,
            )
            .unwrap(),
    )
    .project_id;
    let quote = "Always run the paging checks before release.";
    let remember = |store: &mut TruthStore, n: i64, quote: &str| {
        let mut req = base_project_req(pid.as_str(), &format!("Rule {n}"), "Summary");
        req.native_session_id = Some("s-page".into());
        req.quote = Some(quote.into());
        unwrap_written(store.remember(&req, 10_000 + n).unwrap());
    };
    for n in 0..5 {
        remember(&mut store, n, "Never seen anywhere in the logs.");
    }
    let pages = |store: &mut TruthStore, scope: &VerifyScope, limit: usize| {
        let mut seen = Vec::new();
        let mut after = None;
        loop {
            let rep = store
                .verify_evidence(scope, after.as_ref(), 20_000, limit)
                .unwrap();
            seen.push(rep.processed);
            assert!(seen.len() <= 10, "paging does not end: {seen:?}");
            let Some(next) = rep.next else { return seen };
            assert!(after.is_none_or(|after| next > after));
            after = Some(next);
        }
    };
    // All rows stay `pending` within 24 hours, whatever the page size.
    assert_eq!(pages(&mut store, &VerifyScope::Sweep, 2), [2, 2, 1]);
    assert_eq!(pages(&mut store, &VerifyScope::Sweep, 5), [5]);
    assert_eq!(pages(&mut store, &VerifyScope::Sweep, 0), [1; 5]);

    for n in 5..10 {
        remember(&mut store, n, quote);
    }
    let mut sess = make_session("s-page");
    sess.project_id = Some(pid.clone());
    let mut ev = make_event("claude_code", "s-page", "dk-page", 0, quote);
    ev.occurred_at = Some(9_500);
    let batch = IngestBatch {
        provider: "claude_code".into(),
        locator: "/logs/page.jsonl".into(),
        expected_cursor: None,
        next_cursor: make_cursor(10),
        fingerprint: None,
        parser_version: 1,
        sessions: vec![sess],
        events: vec![ev],
        issues: Vec::new(),
    };
    assert!(matches!(
        store.ingest_batch(&batch, 15_000).unwrap(),
        IngestOutcome::Applied(_)
    ));
    let scope = VerifyScope::Events(vec![derive_event_id("claude_code", "dk-page")]);
    // The event is a candidate for all ten rows; five of them match and stay bound to it.
    assert_eq!(pages(&mut store, &scope, 3), [3, 3, 3, 1]);
    let matched: i64 = store
        .connection()
        .query_row(
            "SELECT count(*) FROM memory_evidence WHERE source_state = 'matched'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(matched, 5);
    assert_eq!(pages(&mut store, &scope, 3), [3, 3, 3, 1]);
}
