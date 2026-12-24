//! Comprehensive §3.9 & §4 M2a automatic evidence verification tests:
//! Version / Events / Sweep scopes, late logs turning `unmatched` into `matched` & promoted,
//! 24-hour boundary, session classification retry, ambiguous non-retry vs bound-event change,
//! archived/dismissed filtering, paging, and repeat no-op zero writes.

use siltbed_core::ids::{EventId, MemoryId, ProjectId, VersionId};
use siltbed_core::model::{AuthorKind, EffectiveBasis, HeadState, Lifecycle};
use siltbed_core::trust::WriteActor;

use super::m2a_boundaries::{PHRASE, batch, drain_verify, ingest, scalar, store_with_projects};
use super::m2a_claims::{as_harness, remember_quote, reread};
use super::m2a_ingest::{full_snapshot, make_cursor, make_event, make_session, unwrap_resolved};
use super::{approve_head, base_project_req, dump_rows, total_changes, unwrap_written};
use crate::{
    ArchiveRequest, BootstrapQuery, IngestBatch, IngestOutcome, ProjectIdentity, PurgeOutcome,
    PurgeTarget, TruthStore,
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
    super::event_id(store, spec.dk)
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
        .verify_written_version(&v1, 10_100)
        .unwrap()
        .expect("no unverified events yet");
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
    // While `eid1` is unverified, `verify_written_version` defers with zero writes.
    let before_mid = (full_snapshot(&store), total_changes(&store));
    assert_eq!(store.verify_written_version(&v1, 10_150).unwrap(), None);
    assert_eq!((full_snapshot(&store), total_changes(&store)), before_mid);

    let rep_ok = drain_verify(&mut store, 10_200);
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
        .verify_written_version(&v1, 10_300)
        .unwrap()
        .expect("round is caught up");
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
    let _ = drain_verify(&mut store, 9_600);

    // 1. Summary != quote -> MatchedNotPromoted.
    let mut req_mnp = base_project_req(pid.as_str(), "Not verbatim", "Always skip tests");
    req_mnp.quote = Some(q_ok.into());
    let (m_mnp, v_mnp, _) = unwrap_written(store.remember(&req_mnp, 10_500).unwrap());
    assert_eq!(
        store
            .verify_written_version(&v_mnp, 10_600)
            .unwrap()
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
    let _ = drain_verify(&mut store, 9_800);
    let mut req_amb = base_project_req(pid.as_str(), "Ambiguous", q_dup);
    req_amb.quote = Some(q_dup.into());
    let (_, v_amb, _) = unwrap_written(store.remember(&req_amb, 10_700).unwrap());
    assert_eq!(
        store
            .verify_written_version(&v_amb, 10_800)
            .unwrap()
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
            .verify_written_version(&v_app, 11_000)
            .unwrap()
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
            .verify_written_version(&v_ho, 11_200)
            .unwrap()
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
        .sweep_evidence(None, 10_000 + HOUR_24_MS - 1, 10)
        .unwrap()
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
        .sweep_evidence(None, 10_000 + HOUR_24_MS, 1)
        .unwrap()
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
        .sweep_evidence(None, 10_500 + HOUR_24_MS, 10)
        .unwrap()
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
    let rep_late = drain_verify(&mut store, 10_000 + 2 * HOUR_24_MS);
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
    let before_cls = drain_verify(&mut store, 10_100);
    assert_eq!((before_cls.pending, before_cls.promoted), (1, 0));

    // Register cwd alias -> backfills session (logs event/upsert) -> verify_changed_events promotes!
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
    let promote_rep = drain_verify(&mut store, 10_300);
    assert_eq!(promote_rep.promoted, 1);

    // Update bound event keeping sentence intact -> refreshed without revocation.
    let _eid = ingest_one(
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
    let refresh_rep = drain_verify(&mut store, 10_400);
    assert_eq!((refresh_rep.refreshed, refresh_rep.revoked), (1, 0));

    // Update bound event removing sentence -> stale & revoked!
    let _eid = ingest_one(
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
    let revoke_rep = drain_verify(&mut store, 10_500);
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

    let _eid = ingest_one(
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
    assert_eq!(drain_verify(&mut store, 10_200).processed, 0);
    assert_eq!(evidence_state(&store, &vid).0, "pending");

    let q2 = "记住，以后统一使用中文写提交说明。";
    ingest_one(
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
    let _ = drain_verify(&mut store, 10_250);
    let mut req2 = base_project_req(pid.as_str(), "Bound then archived", q2);
    req2.quote = Some(q2.into());
    let (mid2, vid2, _) = unwrap_written(store.remember(&req2, 10_300).unwrap());
    assert_eq!(
        store
            .verify_written_version(&vid2, 10_350)
            .unwrap()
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
    let recheck = drain_verify(&mut store, 10_600);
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
    let _ = eid;
    assert_eq!(drain_verify(&mut store, 10_100).promoted, 1);
    assert_eq!(evidence_state(&store, &vid).0, "matched");

    // Ambiguous evidence does NOT auto-retry via Sweep, Version, or Events.
    let q_amb = "Never deploy Friday evening without approval.";
    let _e_amb1 = ingest_one(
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
    let _ = drain_verify(&mut store, 9_800);
    let mut req_amb = base_project_req(pid.as_str(), "Amb", q_amb);
    req_amb.native_session_id = Some("any-session-id".into());
    req_amb.quote = Some(q_amb.into());
    let (_, vid_amb, _) = unwrap_written(store.remember(&req_amb, 10_200).unwrap());
    assert_eq!(
        store
            .verify_written_version(&vid_amb, 10_250)
            .unwrap()
            .unwrap()
            .ambiguous,
        1
    );
    // Advance verified_seq past the memory/upsert so subsequent no-op checks touch nothing.
    let _ = drain_verify(&mut store, 10_260);

    let before_amb = (full_snapshot(&store), total_changes(&store));
    assert_eq!(
        store
            .sweep_evidence(None, 10_200 + HOUR_24_MS, 10)
            .unwrap()
            .unwrap()
            .processed,
        0
    );
    assert_eq!(
        store
            .verify_written_version(&vid_amb, 10_300)
            .unwrap()
            .unwrap()
            .unchanged,
        1
    );
    assert_eq!(drain_verify(&mut store, 10_350).processed, 0);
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
fn m2a_verify_ambiguous_never_retries_even_when_bound_event_changes() {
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

    ingest_ar(&mut store, "dk-ar1", q, 9_500, 1);
    let _ = drain_verify(&mut store, 9_550);
    let mut req = base_project_req(pid.as_str(), "SQLite ver", q);
    req.quote = Some(q.into());
    let (mid, vid, _) = unwrap_written(store.remember(&req, 10_000).unwrap());
    assert_eq!(
        store
            .verify_written_version(&vid, 10_050)
            .unwrap()
            .unwrap()
            .promoted,
        1
    );

    // Add two more events with same quote and mutate e1 so `matched` binding breaks -> `ambiguous`
    // (retaining event_id = e1) and atomically revokes `human_verbatim`.
    let _e2 = ingest_ar(&mut store, "dk-ar2", q, 9_600, 1);
    let _ = ingest_ar(&mut store, "dk-ar3", q, 9_700, 1);
    let e1 = ingest_ar(&mut store, "dk-ar1", "Different content 1", 9_500, 2);

    let r_amb = drain_verify(&mut store, 10_100);
    assert_eq!((r_amb.ambiguous, r_amb.revoked), (1, 1));
    assert_eq!(
        evidence_state(&store, &vid),
        ("ambiguous".into(), Some(e1.as_str().into()))
    );

    // Even when candidates drop to 1 (e3 no longer matches) AND the previously bound event e1
    // updates again, `ambiguous` does NOT auto-retry (§3.9).
    let _ = ingest_ar(&mut store, "dk-ar3", "No longer matching", 9_700, 2);
    let e1_updated = ingest_ar(&mut store, "dk-ar1", "Still different content 1", 9_500, 3);
    let r_stay = drain_verify(&mut store, 10_200);
    assert_eq!((r_stay.promoted, r_stay.processed), (0, 0));
    assert_eq!(
        evidence_state(&store, &vid),
        ("ambiguous".into(), Some(e1_updated.as_str().into()))
    );
    assert_eq!(memory_effective(&store, &mid).0, None);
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
    let sweep_pages = |store: &mut TruthStore, limit: usize| {
        let mut seen = Vec::new();
        let mut after = None;
        loop {
            let rep = store
                .sweep_evidence(after.as_ref(), 20_000, limit)
                .unwrap()
                .expect("no unverified events");
            seen.push(rep.processed);
            assert!(seen.len() <= 10, "paging does not end: {seen:?}");
            let Some(next) = rep.next else { return seen };
            assert!(after.is_none_or(|after| next > after));
            after = Some(next);
        }
    };
    // All rows stay `pending` within 24 hours, whatever the page size.
    assert_eq!(sweep_pages(&mut store, 2), [2, 2, 1]);
    assert_eq!(sweep_pages(&mut store, 5), [5]);
    assert_eq!(sweep_pages(&mut store, 0), [1; 5]);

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
    let rep = drain_verify(&mut store, 20_000);
    assert_eq!(rep.matched_not_promoted, 5);
    let matched: i64 = store
        .connection()
        .query_row(
            "SELECT count(*) FROM memory_evidence WHERE source_state = 'matched'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(matched, 5);
    // Remaining 5 rows stay `pending`; sweep pages through them cleanly.
    assert_eq!(sweep_pages(&mut store, 2), [2, 2, 1]);
}

#[test]
fn m2a_verify_mid_round_remember_deferred_prevents_early_promotion() {
    let mut store = store_with_projects(&["p1"]);
    let part = batch("/a", "s1", "p1", &[("k", PHRASE)]);
    let end = reread(&part, as_harness);
    ingest(&mut store, &part, 1_900);

    // Mid-round write: `verify_written_version` must defer with zero writes, and bootstrap
    // must NOT render the memory.
    let v = remember_quote(&mut store, "p1", Some("s1"));
    let before = (full_snapshot(&store), total_changes(&store));
    assert_eq!(store.verify_written_version(&v, 2_000).unwrap(), None);
    assert_eq!((full_snapshot(&store), total_changes(&store)), before);
    let query = BootstrapQuery {
        project_id: Some(ProjectId::from_raw("p1")),
    };
    assert_eq!(
        store
            .query_bootstrap_candidates(&query, 2_050)
            .unwrap()
            .len(),
        0
    );

    // Second batch denies authorship; end-of-round verification leaves it `pending` with no binding.
    ingest(&mut store, &end, 2_100);
    let report = drain_verify(&mut store, 2_200);
    assert_eq!((report.promoted, report.revoked, report.pending), (0, 0, 1));
    assert_eq!(evidence_state(&store, &v), ("pending".into(), None));
    assert_eq!(
        store
            .query_bootstrap_candidates(&query, 2_250)
            .unwrap()
            .len(),
        0
    );
}

#[test]
fn m2a_verify_four_write_timings_and_purge_scope_are_identical() {
    // Covers both reviewer repro 2 cases (`short=true`: short quote "ok" + independent body;
    // `short=false`: k & k2 both match, then k becomes harness) across all four write timings:
    // 0 = before collection, 1 = after batch 1, 2 = after batch 2 before verify, 3 = after verify.
    for short in [true, false] {
        let mut results = Vec::new();
        for timing in 0..4usize {
            let mut store = store_with_projects(&["p1"]);
            let quote = if short { "ok" } else { PHRASE };
            let body = if short {
                "Publish annual report on Friday"
            } else {
                PHRASE
            };
            let mut request = base_project_req("p1", "Policy", body);
            request.native_session_id = Some("s1".into());
            request.quote = Some(quote.into());

            let mut part = batch("/a", "s1", "p1", &[("k", quote)]);
            let end = reread(&part, as_harness);
            if !short {
                part.events
                    .push(batch("/a", "s1", "p1", &[("k2", quote)]).events.remove(0));
            }

            let write_and_try = |store: &mut TruthStore, expected_deferred: bool| {
                let (_, v, _) = unwrap_written(store.remember(&request, 2_000).unwrap());
                let before = (full_snapshot(store), total_changes(store));
                let res = store.verify_written_version(&v, 2_001).unwrap();
                if expected_deferred {
                    assert_eq!(res, None, "short={short} timing={timing}");
                    assert_eq!(
                        (full_snapshot(store), total_changes(store)),
                        before,
                        "deferred verify_written_version must perform zero writes"
                    );
                } else {
                    assert!(res.is_some(), "short={short} timing={timing}");
                }
                v
            };

            let v = if timing == 0 {
                let v = write_and_try(&mut store, false);
                ingest(&mut store, &part, 1_900);
                ingest(&mut store, &end, 2_100);
                drain_verify(&mut store, 2_200);
                v
            } else if timing == 1 {
                ingest(&mut store, &part, 1_900);
                let v = write_and_try(&mut store, true);
                ingest(&mut store, &end, 2_100);
                drain_verify(&mut store, 2_200);
                v
            } else if timing == 2 {
                ingest(&mut store, &part, 1_900);
                ingest(&mut store, &end, 2_100);
                let v = write_and_try(&mut store, true);
                drain_verify(&mut store, 2_200);
                v
            } else {
                ingest(&mut store, &part, 1_900);
                ingest(&mut store, &end, 2_100);
                drain_verify(&mut store, 2_200);
                write_and_try(&mut store, false)
            };

            let ev_state = evidence_state(&store, &v);
            let query = BootstrapQuery {
                project_id: Some(ProjectId::from_raw("p1")),
            };
            let rendered = store
                .query_bootstrap_candidates(&query, 2_250)
                .unwrap()
                .len();
            let target = PurgeTarget::Event(super::event_id(&store, "k"));
            let preview = store.plan_purge(&target).unwrap();
            let PurgeOutcome::Purged(purged) = store.purge(&target, 2_300).unwrap() else {
                panic!("expected purge");
            };

            if short {
                assert_eq!(ev_state, ("pending".into(), None), "timing={timing}");
                assert_eq!(purged.memories_deleted, 0, "timing={timing}");
            } else {
                assert_eq!(ev_state.0, "matched", "timing={timing}");
                assert_eq!(rendered, 1, "timing={timing}");
                assert_eq!(purged.memories_deleted, 0, "timing={timing}");
            }
            results.push((
                ev_state,
                rendered,
                purged.memories_deleted,
                format!("{preview:?}").contains("EvidenceBoundElsewhere"),
            ));
        }
        for timing in 1..4 {
            assert_eq!(
                results[timing], results[0],
                "short={short}: timing {timing} diverged from timing 0"
            );
        }
    }
}

#[test]
fn m2a_verify_mid_round_sweep_zero_writes_and_non_sweep_never_marks_unmatched() {
    let mut store = store_with_projects(&["p1"]);
    let mut req = base_project_req("p1", "Aged", "Always keep aged pending until sweep.");
    req.native_session_id = Some("s1".into());
    req.quote = Some("Always keep aged pending until sweep.".into());
    let (_, vid, _) = unwrap_written(store.remember(&req, 10_000).unwrap());

    // After 24h, `verify_written_version` and `verify_changed_events` must NOT mark `unmatched`.
    let after_24h = 10_000 + HOUR_24_MS + 1_000;
    let before = (full_snapshot(&store), total_changes(&store));
    let w = store
        .verify_written_version(&vid, after_24h)
        .unwrap()
        .unwrap();
    assert_eq!((w.pending, w.unmatched), (1, 0));
    assert_eq!((full_snapshot(&store), total_changes(&store)), before);

    let c = drain_verify(&mut store, after_24h);
    assert_eq!((c.pending, c.unmatched), (1, 0));
    assert_eq!(evidence_state(&store, &vid).0, "pending");

    // Ingest an unrelated event so there is an unverified `event/upsert`: BOTH `sweep_evidence`
    // and `verify_written_version` must return `None` with zero writes!
    ingest(
        &mut store,
        &batch("/u", "s-other", "p1", &[("k-u", "Unrelated text.")]),
        after_24h,
    );
    let before_mid = (full_snapshot(&store), total_changes(&store));
    assert_eq!(store.sweep_evidence(None, after_24h, 10).unwrap(), None);
    assert_eq!(store.verify_written_version(&vid, after_24h).unwrap(), None);
    assert_eq!((full_snapshot(&store), total_changes(&store)), before_mid);
    assert_eq!(evidence_state(&store, &vid).0, "pending");

    // Once the round finishes, `verify_changed_events` STILL keeps it `pending`; ONLY `sweep_evidence`
    // transitions it to `unmatched`.
    let _ = drain_verify(&mut store, after_24h);
    assert_eq!(evidence_state(&store, &vid).0, "pending");
    let sw = store.sweep_evidence(None, after_24h, 10).unwrap().unwrap();
    assert_eq!(sw.unmatched, 1);
    assert_eq!(evidence_state(&store, &vid).0, "unmatched");
}

#[test]
#[allow(clippy::too_many_lines)]
fn m2a_verify_reopen_after_every_page_matches_uninterrupted_and_skips_deleted() {
    let dir = tempfile::tempdir().unwrap();
    let seed_path = dir.path().join("seed.db");
    let phrase = "Always survive crashes between verification pages.";
    {
        let mut seed = TruthStore::open(&seed_path).unwrap();
        super::insert_project(&seed, "p1");
        // 220 distinct events (> 200 segment limit) + 135 memories matching event 0 (> 100 page limit).
        for batch_idx in 0..2 {
            let mut events = Vec::new();
            for j in 0..110 {
                let idx = batch_idx * 110 + j;
                let text = if idx == 0 {
                    phrase.to_string()
                } else {
                    format!("Background line {idx}.")
                };
                events.push((format!("k-{idx}"), text));
            }
            let pairs: Vec<(&str, &str)> = events
                .iter()
                .map(|(k, t)| (k.as_str(), t.as_str()))
                .collect();
            let mut b = batch(&format!("/log-{batch_idx}"), "s1", "p1", &pairs);
            for (ord, ev) in b.events.iter_mut().enumerate() {
                ev.ordinal = i64::try_from(batch_idx * 110 + ord).unwrap();
            }
            ingest(&mut seed, &b, 1_900);
        }
        for i in 0..135 {
            let mut req = base_project_req("p1", &format!("Rule {i}"), phrase);
            req.native_session_id = Some("s1".into());
            req.quote = Some(phrase.into());
            unwrap_written(seed.remember(&req, 2_000 + i).unwrap());
        }
        seed.checkpoint_wal_truncate().unwrap();
    }

    let clean_path = dir.path().join("clean.db");
    std::fs::copy(&seed_path, &clean_path).unwrap();

    // Uninterrupted drain across multiple pages (135 tasks > 100) and segments (220 events > 200).
    let mut clean = TruthStore::open(&clean_path).unwrap();
    let mut clean_pages = 0usize;
    loop {
        clean_pages += 1;
        let prog = clean.verify_changed_events(2_500).unwrap();
        if !prog.more {
            break;
        }
    }
    assert!(clean_pages >= 3, "expected multiple pages/segments");

    let mem_sql =
        "SELECT id, head_state, effective_version_id, effective_basis FROM memories ORDER BY id";
    let ev_sql = "SELECT version_id, ord, event_id, source_state, hex(evidence_stamp), span_start, span_end FROM memory_evidence ORDER BY version_id, ord";
    let clean_mems = dump_rows(clean.connection(), mem_sql);
    let clean_evs = dump_rows(clean.connection(), ev_sql);
    let clean_vseq = scalar(
        &clean,
        "SELECT CAST(value AS TEXT) FROM meta WHERE key = 'verified_seq'",
    );

    // Crash/reopen injection after EVERY page index `1..=clean_pages`:
    // - After page 1 (100 of 135 tasks), `verified_seq` must NOT yet have advanced, so reopening
    //   restarts the segment cleanly (re-checking the first 100 as no-ops) and finishes all 135.
    // - Every crash point must converge to the exact same state as uninterrupted execution.
    for crash_after_page in 1..=clean_pages {
        let crash_path = dir.path().join(format!("crash-{crash_after_page}.db"));
        std::fs::copy(&seed_path, &crash_path).unwrap();
        {
            let mut before_crash = TruthStore::open(&crash_path).unwrap();
            for page_idx in 1..=crash_after_page {
                let prog = before_crash.verify_changed_events(2_500).unwrap();
                if page_idx == 1 {
                    assert!(prog.more);
                    assert_eq!(prog.report.processed, 100);
                    // `verified_seq` must not advance before the 135-task segment finishes.
                    assert_eq!(
                        scalar(
                            &before_crash,
                            "SELECT COALESCE(MAX(CAST(value AS TEXT)), '') FROM meta WHERE key = 'verified_seq'"
                        ),
                        ""
                    );
                }
            }
        }
        let mut reopened = TruthStore::open(&crash_path).unwrap();
        let _ = drain_verify(&mut reopened, 2_500);
        assert_eq!(
            dump_rows(reopened.connection(), mem_sql),
            clean_mems,
            "crash_after_page={crash_after_page}"
        );
        assert_eq!(
            dump_rows(reopened.connection(), ev_sql),
            clean_evs,
            "crash_after_page={crash_after_page}"
        );
        assert_eq!(
            scalar(
                &reopened,
                "SELECT CAST(value AS TEXT) FROM meta WHERE key = 'verified_seq'"
            ),
            clean_vseq,
            "crash_after_page={crash_after_page}"
        );
    }

    // Multi-segment drop & reopen after EVERY call (when each segment fits in one page):
    // 250 distinct events across 2 segments (200 + 50), dropping the connection after every call.
    let seg_path = dir.path().join("segments.db");
    {
        let mut s = TruthStore::open(&seg_path).unwrap();
        super::insert_project(&s, "p1");
        for batch_idx in 0..2 {
            let events: Vec<(String, String)> = (0..125)
                .map(|j| {
                    let idx = batch_idx * 125 + j;
                    (
                        format!("sk-{idx}"),
                        if idx == 240 {
                            phrase.to_string()
                        } else {
                            format!("Seg line {idx}.")
                        },
                    )
                })
                .collect();
            let pairs: Vec<(&str, &str)> = events
                .iter()
                .map(|(k, t)| (k.as_str(), t.as_str()))
                .collect();
            let mut b = batch(&format!("/seg-{batch_idx}"), "s1", "p1", &pairs);
            for (ord, ev) in b.events.iter_mut().enumerate() {
                ev.ordinal = i64::try_from(batch_idx * 125 + ord).unwrap();
            }
            ingest(&mut s, &b, 1_900);
        }
        let mut req = base_project_req("p1", "Late seg rule", phrase);
        req.native_session_id = Some("s1".into());
        req.quote = Some(phrase.into());
        unwrap_written(s.remember(&req, 2_000).unwrap());
    }
    let mut seg_calls = 0usize;
    loop {
        seg_calls += 1;
        assert!(seg_calls <= 10, "multi-segment reopen did not converge");
        let mut reopened = TruthStore::open(&seg_path).unwrap();
        let prog = reopened.verify_changed_events(2_500).unwrap();
        let more = prog.more;
        drop(reopened);
        if !more {
            break;
        }
    }
    assert!(seg_calls >= 2);
    let seg_done = TruthStore::open(&seg_path).unwrap();
    assert_eq!(
        scalar(
            &seg_done,
            "SELECT effective_basis FROM memories WHERE effective_basis = 'human_verbatim'"
        ),
        "human_verbatim"
    );

    // Also verify deleting a queued memory between pages skips cleanly without error.
    let del_path = dir.path().join("del.db");
    std::fs::copy(&seed_path, &del_path).unwrap();
    let mut del_store = TruthStore::open(&del_path).unwrap();
    let first_page = del_store.verify_changed_events(2_500).unwrap();
    assert!(first_page.more);
    assert_eq!(first_page.report.processed, 100);
    // Delete a memory that has not been processed yet (still `pending`).
    let pending_mid: String = del_store
        .connection()
        .query_row(
            "SELECT mv.memory_id
             FROM memory_evidence e
             JOIN memory_versions mv ON mv.id = e.version_id
             WHERE e.source_state = 'pending'
             LIMIT 1",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert!(matches!(
        del_store
            .purge(&PurgeTarget::Memory(MemoryId::from_raw(pending_mid)), 2_501)
            .unwrap(),
        PurgeOutcome::Purged(_)
    ));
    let _ = drain_verify(&mut del_store, 2_502);
    let remaining_pending: i64 = del_store
        .connection()
        .query_row(
            "SELECT count(*) FROM memory_evidence WHERE source_state = 'pending'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(remaining_pending, 0);
}

#[test]
fn m2a_verify_restore_rechecks_malformed_verified_seq_heals_and_idle_is_zero_writes() {
    let mut store = store_with_projects(&["p1"]);
    let q = "Always reverify restored memories cleanly.";
    let mut req = base_project_req("p1", "Restored rule", q);
    req.native_session_id = Some("s1".into());
    req.quote = Some(q.into());
    let (mid, vid, _) = unwrap_written(store.remember(&req, 2_000).unwrap());
    archive_human(&mut store, mid.clone(), 2_010);

    // Event arrives while archived -> skipped during verify_changed_events.
    ingest(&mut store, &batch("/a", "s1", "p1", &[("k", q)]), 1_900);
    assert_eq!(drain_verify(&mut store, 2_100).promoted, 0);
    assert_eq!(evidence_state(&store, &vid).0, "pending");

    // Restoring writes `memory/upsert`; `verify_changed_events` re-verifies and promotes it.
    store.restore(&mid, None, 2_200).unwrap();
    let rep = drain_verify(&mut store, 2_210);
    assert_eq!(rep.promoted, 1);
    assert_eq!(evidence_state(&store, &vid).0, "matched");
    assert_eq!(
        memory_effective(&store, &mid).1.as_deref(),
        Some("human_verbatim")
    );

    // No new change_log rows -> zero writes!
    let before_idle = (full_snapshot(&store), total_changes(&store));
    let idle = store.verify_changed_events(2_220).unwrap();
    assert!(!idle.more);
    assert_eq!(idle.report.processed, 0);
    assert_eq!((full_snapshot(&store), total_changes(&store)), before_idle);

    // Full re-verify over all events and memories is also strictly zero writes.
    let before_all = total_changes(&store);
    let _ = store.verify_all_events_and_memories(2_225).unwrap();
    assert_eq!(total_changes(&store), before_all);

    // Malformed `meta.verified_seq` values (text, negative, ahead of max seq) are treated as 0,
    // never fail or stall, perform no memory changes, and heal `meta.verified_seq`.
    let max_seq: i64 = store
        .connection()
        .query_row("SELECT COALESCE(MAX(seq), 0) FROM change_log", [], |r| {
            r.get(0)
        })
        .unwrap();
    for bad_sql in [
        "INSERT OR REPLACE INTO meta(key, value) VALUES ('verified_seq', 'not_an_int')",
        "INSERT OR REPLACE INTO meta(key, value) VALUES ('verified_seq', -42)",
        "INSERT OR REPLACE INTO meta(key, value) VALUES ('verified_seq', 999999999)",
    ] {
        store.connection().execute(bad_sql, []).unwrap();
        let rep = drain_verify(&mut store, 2_230);
        assert_eq!(
            (rep.promoted, rep.revoked, rep.refreshed, rep.stale),
            (0, 0, 0, 0),
            "{bad_sql}"
        );
        let healed: i64 = store
            .connection()
            .query_row(
                "SELECT value FROM meta WHERE key = 'verified_seq'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(healed, max_seq, "{bad_sql}");
    }
}
