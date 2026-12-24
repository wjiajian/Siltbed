//! Comprehensive §3.9 & §4 M2a automatic evidence verification tests:
//! Version / Events / Sweep scopes, late logs turning `unmatched` into `matched` & promoted,
//! 24-hour boundary, session classification retry, ambiguous non-retry vs bound-event change,
//! archived/dismissed filtering, paging, and repeat no-op zero writes.

use siltbed_core::ids::{EventId, MemoryId, ProjectId, VersionId};
use siltbed_core::model::{AuthorKind, EffectiveBasis, HeadState, Lifecycle};
use siltbed_core::trust::WriteActor;

use super::m2a_boundaries::{
    PHRASE, batch, drain_verify, finish_initial_round, ingest, scalar, store_with_projects,
};
use super::m2a_claims::{as_harness, remember_quote, reread, set_versions};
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
        author_rule_version: 1,
        file: None,
        reread: false,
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
    finish_initial_round(&mut store, 1_000);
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
    finish_initial_round(&mut store, 1_000);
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
        author_rule_version: 1,
        file: None,
        reread: false,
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
    finish_initial_round(&mut store, 1_000);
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
        author_rule_version: 1,
        file: None,
        reread: false,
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
                finish_initial_round(&mut store, 1_800);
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
    finish_initial_round(&mut store, 1_000);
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

    // Crash/reopen injection after EVERY call index `1..=clean_pages`:
    // - Enumeration pages and the first processing page (100 of 135 tasks) must NOT advance
    //   `verified_seq`, so reopening restarts cleanly and converges identically.
    for crash_after_page in 1..=clean_pages {
        let crash_path = dir.path().join(format!("crash-{crash_after_page}.db"));
        std::fs::copy(&seed_path, &crash_path).unwrap();
        {
            let mut before_crash = TruthStore::open(&crash_path).unwrap();
            let mut saw_first_process_page = false;
            for _ in 1..=crash_after_page {
                let prog = before_crash.verify_changed_events(2_500).unwrap();
                if prog.report.processed > 0 && !saw_first_process_page {
                    saw_first_process_page = true;
                    assert!(prog.more);
                    assert_eq!(prog.report.processed, 100);
                    // `verified_seq` must not advance before all 135 tasks finish.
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

    // Empty-task early progress persistence: 250 distinct events where the first 200 belong to
    // unrelated project `p2` (0 tasks) and event 240 in `p1` matches the memory. Page 1 finds 0
    // tasks and persists `verified_seq` early so reopening continues from event 200 (§3.9).
    let seg_path = dir.path().join("segments.db");
    {
        let mut s = TruthStore::open(&seg_path).unwrap();
        super::insert_project(&s, "p1");
        super::insert_project(&s, "p2");
        let bg_events: Vec<(String, String)> = (0..200)
            .map(|idx| (format!("bg-{idx}"), format!("Unrelated line {idx}.")))
            .collect();
        let bg_pairs: Vec<(&str, &str)> = bg_events
            .iter()
            .map(|(k, t)| (k.as_str(), t.as_str()))
            .collect();
        let mut bg = batch("/seg-bg", "s2", "p2", &bg_pairs);
        for (ord, ev) in bg.events.iter_mut().enumerate() {
            ev.ordinal = i64::try_from(ord).unwrap();
        }
        ingest(&mut s, &bg, 1_900);

        let fg_events: Vec<(String, String)> = (0..50)
            .map(|j| {
                (
                    format!("sk-{j}"),
                    if j == 40 {
                        phrase.to_string()
                    } else {
                        format!("Seg line {j}.")
                    },
                )
            })
            .collect();
        let fg_pairs: Vec<(&str, &str)> = fg_events
            .iter()
            .map(|(k, t)| (k.as_str(), t.as_str()))
            .collect();
        let mut fg = batch("/seg-fg", "s1", "p1", &fg_pairs);
        for (ord, ev) in fg.events.iter_mut().enumerate() {
            ev.ordinal = i64::try_from(ord).unwrap();
        }
        ingest(&mut s, &fg, 1_900);
        let mut req = base_project_req("p1", "Late seg rule", phrase);
        req.native_session_id = Some("s1".into());
        req.quote = Some(phrase.into());
        unwrap_written(s.remember(&req, 2_000).unwrap());
    }
    {
        let mut s = TruthStore::open(&seg_path).unwrap();
        let p1 = s.verify_changed_events(2_500).unwrap();
        assert!(p1.more);
        assert_eq!(p1.report.processed, 0);
        let early_seq: i64 = s
            .connection()
            .query_row(
                "SELECT value FROM meta WHERE key = 'verified_seq'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(
            early_seq, 200,
            "empty task list should persist progress at page 1"
        );
    }
    {
        let mut reopened = TruthStore::open(&seg_path).unwrap();
        let rep = drain_verify(&mut reopened, 2_500);
        assert_eq!(rep.promoted, 1);
    }
    let seg_done = TruthStore::open(&seg_path).unwrap();
    assert_eq!(
        scalar(
            &seg_done,
            "SELECT effective_basis FROM memories WHERE effective_basis = 'human_verbatim'"
        ),
        "human_verbatim"
    );

    // Also verify deleting a queued memory between processing pages skips cleanly without error.
    let del_path = dir.path().join("del.db");
    std::fs::copy(&seed_path, &del_path).unwrap();
    let mut del_store = TruthStore::open(&del_path).unwrap();
    let first_page = loop {
        let prog = del_store.verify_changed_events(2_500).unwrap();
        assert!(prog.more);
        if prog.report.processed > 0 {
            break prog;
        }
    };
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

#[test]
#[allow(clippy::too_many_lines)]
fn m2a_verify_corrupt_verified_seq_or_nonce_rechecks_and_revokes() {
    type CorruptFn = Box<dyn Fn(&mut TruthStore)>;

    let build_pending_revocation = || {
        let mut store = store_with_projects(&["p1"]);
        let src = batch("/s", "s1", "p1", &[("k", PHRASE)]);
        ingest(&mut store, &src, 1_850);
        let vid = remember_quote(&mut store, "p1", Some("s1"));
        assert_eq!(drain_verify(&mut store, 2_000).promoted, 1);
        let mid = MemoryId::from_raw(scalar(&store, "SELECT id FROM memories"));
        store.pin(&mid, None, 2_010).unwrap();
        let _ = drain_verify(&mut store, 2_020);

        // Rewrite `k` as harness without verifying yet.
        ingest(&mut store, &reread(&src, as_harness), 2_100);
        (store, mid, vid)
    };

    let (probe, _, _) = build_pending_revocation();
    let valid_seq: i64 = probe
        .connection()
        .query_row(
            "SELECT value FROM meta WHERE key = 'verified_seq'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    let all_seqs: Vec<i64> = probe
        .connection()
        .prepare("SELECT seq FROM change_log ORDER BY seq ASC")
        .unwrap()
        .query_map([], |r| r.get(0))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    let max_seq = *all_seqs.last().unwrap();
    assert!(max_seq > valid_seq);

    // 1. Corrupt `verified_seq` to EVERY other existing seq in `change_log`.
    for bad_seq in all_seqs.iter().copied().filter(|&s| s != valid_seq) {
        let (mut store, mid, vid) = build_pending_revocation();
        store
            .connection()
            .execute(
                "INSERT OR REPLACE INTO meta(key, value) VALUES ('verified_seq', ?1)",
                [bad_seq],
            )
            .unwrap();
        let rep = drain_verify(&mut store, 2_200);
        assert_eq!(rep.revoked, 1, "bad_seq={bad_seq} must still revoke");
        assert_eq!(evidence_state(&store, &vid).0, "stale", "bad_seq={bad_seq}");
        assert_eq!(
            memory_effective(&store, &mid),
            (None, None, "proposed".into()),
            "bad_seq={bad_seq}"
        );
        let pinned: Option<i64> = store
            .connection()
            .query_row(
                "SELECT pinned_at FROM memories WHERE id = ?1",
                [mid.as_str()],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(pinned, None, "bad_seq={bad_seq} must unpin on revocation");

        // Repeat verification with intact progress must perform strictly zero writes.
        let before = (full_snapshot(&store), total_changes(&store));
        let idle = store.verify_changed_events(2_210).unwrap();
        assert!(!idle.more);
        assert_eq!(idle.report.processed, 0);
        assert_eq!((full_snapshot(&store), total_changes(&store)), before);
    }

    // 2. Corrupt `verified_nonce` (flipped byte, missing, wrong length, text, integer) while
    // `verified_seq` sits at `max_seq` (skipping the revocation if nonce weren't checked).
    let nonce_corruptions: Vec<(&str, CorruptFn)> = vec![
        (
            "flipped_nonce_byte",
            Box::new(move |s| {
                let mut nonce: Vec<u8> = s
                    .connection()
                    .query_row(
                        "SELECT nonce FROM change_log WHERE seq = ?1",
                        [max_seq],
                        |r| r.get(0),
                    )
                    .unwrap();
                nonce[0] ^= 0xff;
                s.connection()
                    .execute(
                        "INSERT OR REPLACE INTO meta(key, value) VALUES ('verified_seq', ?1)",
                        [max_seq],
                    )
                    .unwrap();
                s.connection()
                    .execute(
                        "INSERT OR REPLACE INTO meta(key, value) VALUES ('verified_nonce', ?1)",
                        [nonce.as_slice()],
                    )
                    .unwrap();
            }),
        ),
        (
            "missing_nonce",
            Box::new(move |s| {
                s.connection()
                    .execute(
                        "INSERT OR REPLACE INTO meta(key, value) VALUES ('verified_seq', ?1)",
                        [max_seq],
                    )
                    .unwrap();
                s.connection()
                    .execute("DELETE FROM meta WHERE key = 'verified_nonce'", [])
                    .unwrap();
            }),
        ),
        (
            "short_nonce_blob",
            Box::new(move |s| {
                s.connection()
                    .execute(
                        "INSERT OR REPLACE INTO meta(key, value) VALUES ('verified_seq', ?1)",
                        [max_seq],
                    )
                    .unwrap();
                s.connection()
                    .execute(
                        "INSERT OR REPLACE INTO meta(key, value) VALUES ('verified_nonce', ?1)",
                        [&[1u8, 2, 3][..]],
                    )
                    .unwrap();
            }),
        ),
        (
            "text_nonce",
            Box::new(move |s| {
                s.connection()
                    .execute(
                        "INSERT OR REPLACE INTO meta(key, value) VALUES ('verified_seq', ?1)",
                        [max_seq],
                    )
                    .unwrap();
                s.connection()
                    .execute(
                        "INSERT OR REPLACE INTO meta(key, value) VALUES ('verified_nonce', '0123456789abcdef')",
                        [],
                    )
                    .unwrap();
            }),
        ),
        (
            "integer_nonce",
            Box::new(move |s| {
                s.connection()
                    .execute(
                        "INSERT OR REPLACE INTO meta(key, value) VALUES ('verified_seq', ?1)",
                        [max_seq],
                    )
                    .unwrap();
                s.connection()
                    .execute(
                        "INSERT OR REPLACE INTO meta(key, value) VALUES ('verified_nonce', 42)",
                        [],
                    )
                    .unwrap();
            }),
        ),
    ];

    for (label, corrupt) in nonce_corruptions {
        let (mut store, mid, vid) = build_pending_revocation();
        corrupt(&mut store);
        let rep = drain_verify(&mut store, 2_200);
        assert_eq!(rep.revoked, 1, "{label}: must revoke");
        assert_eq!(evidence_state(&store, &vid).0, "stale", "{label}");
        assert_eq!(
            memory_effective(&store, &mid),
            (None, None, "proposed".into()),
            "{label}"
        );
        let final_max: i64 = store
            .connection()
            .query_row("SELECT MAX(seq) FROM change_log", [], |r| r.get(0))
            .unwrap();
        let stored_seq: i64 = store
            .connection()
            .query_row(
                "SELECT value FROM meta WHERE key = 'verified_seq'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        let stored_nonce: Vec<u8> = store
            .connection()
            .query_row(
                "SELECT value FROM meta WHERE key = 'verified_nonce'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        let row_nonce: Vec<u8> = store
            .connection()
            .query_row(
                "SELECT nonce FROM change_log WHERE seq = ?1",
                [final_max],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(stored_seq, final_max, "{label}");
        assert_eq!(stored_nonce, row_nonce, "{label}");

        // Repeat verification with valid progress does zero writes.
        let before = (full_snapshot(&store), total_changes(&store));
        let idle = store.verify_changed_events(2_210).unwrap();
        assert!(!idle.more);
        assert_eq!(idle.report.processed, 0);
        assert_eq!((full_snapshot(&store), total_changes(&store)), before);
    }
}

#[test]
fn m2a_verify_backup_restore_reopen_completes_attribution_revocation_and_unpins() {
    use std::collections::HashSet;

    use siltbed_core::paths::SiltbedPaths;

    for damage in [false, true] {
        let tmp = tempfile::tempdir().unwrap();
        let paths = SiltbedPaths::from_root(tmp.path().join("sb"));
        let mut store = TruthStore::open_or_init(&paths).unwrap();
        super::insert_project(&store, "p1");

        let mut src = batch("/s", "s1", "p1", &[("k", PHRASE)]);
        src.events[0].author_basis = "t3_user_web".into();
        ingest(&mut store, &src, 1_850);
        let vid = remember_quote(&mut store, "p1", Some("s1"));
        assert_eq!(drain_verify(&mut store, 2_000).promoted, 1);

        let mid = MemoryId::from_raw(scalar(&store, "SELECT id FROM memories"));
        store.pin(&mid, None, 2_001).unwrap();
        let _ = drain_verify(&mut store, 2_002);

        // Attribution finalization revokes `k` to `t3_unmatched`.
        let attr = store
            .finish_attribution(
                "claude_code",
                "s1",
                &HashSet::new(),
                &[0x11u8; 32],
                None,
                2_100,
            )
            .unwrap();
        assert_eq!(attr.events_updated, 1);
        let boot_q = BootstrapQuery {
            project_id: Some(ProjectId::from_raw("p1")),
        };
        assert_eq!(
            store
                .query_bootstrap_candidates(&boot_q, 2_110)
                .unwrap()
                .len(),
            0
        );

        if damage {
            store
                .connection()
                .execute(
                    "UPDATE meta
                     SET value = (SELECT MAX(seq) FROM change_log WHERE entity = 'event' AND op = 'upsert')
                     WHERE key = 'verified_seq'",
                    [],
                )
                .unwrap();
        }

        let crate::BackupOutcome::Created(info) =
            crate::create_backup(&store, &paths, 1_700_000_001_000).unwrap()
        else {
            panic!("expected backup");
        };
        drop(store);

        crate::restore_backup(&paths, &info.path, 1_700_000_002_000).unwrap();
        let mut restored = TruthStore::open_or_init(&paths).unwrap();
        let rep = drain_verify(&mut restored, 2_200);
        assert_eq!(rep.revoked, 1, "damage={damage}");
        assert_eq!(
            evidence_state(&restored, &vid).0,
            "stale",
            "damage={damage}"
        );
        assert_eq!(
            memory_effective(&restored, &mid),
            (None, None, "proposed".into()),
            "damage={damage}"
        );
        let pinned: Option<i64> = restored
            .connection()
            .query_row(
                "SELECT pinned_at FROM memories WHERE id = ?1",
                [mid.as_str()],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(pinned, None, "damage={damage}");
        assert_eq!(
            restored
                .query_bootstrap_candidates(&boot_q, 2_210)
                .unwrap()
                .len(),
            0
        );

        // Reopen and verify again -> zero writes.
        drop(restored);
        let mut reopened = TruthStore::open_or_init(&paths).unwrap();
        let before = (full_snapshot(&reopened), total_changes(&reopened));
        let idle = reopened.verify_changed_events(2_220).unwrap();
        assert!(!idle.more);
        assert_eq!(idle.report.processed, 0);
        assert_eq!((full_snapshot(&reopened), total_changes(&reopened)), before);
    }
}

/// Normalize purge plan/execution outcomes by mapping memory IDs to logical indices so two
/// independently created stores can be compared identically across all four purge targets.
#[allow(clippy::too_many_lines)]
fn compare_store_outcomes_and_all_four_purges(
    label: &str,
    path_a: &std::path::Path,
    mid_a: &MemoryId,
    vid_a: &VersionId,
    path_b: &std::path::Path,
    mid_b: &MemoryId,
    vid_b: &VersionId,
) {
    let normalize = |text: String, mid: &MemoryId, vid: &VersionId| {
        text.replace(mid.as_str(), "<M>")
            .replace(vid.as_str(), "<V>")
    };

    let s_a = TruthStore::open(path_a).unwrap();
    let s_b = TruthStore::open(path_b).unwrap();

    // Compare evidence, effective status, and bootstrap rendering.
    let ev_a = normalize(
        dump_rows(
            s_a.connection(),
            "SELECT source_state, event_id, denial_reasons FROM memory_evidence ORDER BY ord",
        )
        .join("\n"),
        mid_a,
        vid_a,
    );
    let ev_b = normalize(
        dump_rows(
            s_b.connection(),
            "SELECT source_state, event_id, denial_reasons FROM memory_evidence ORDER BY ord",
        )
        .join("\n"),
        mid_b,
        vid_b,
    );
    assert_eq!(ev_a, ev_b, "{label}: memory_evidence diverged");

    let mem_a = normalize(
        dump_rows(
            s_a.connection(),
            "SELECT head_state, effective_basis, pinned_at FROM memories",
        )
        .join("\n"),
        mid_a,
        vid_a,
    );
    let mem_b = normalize(
        dump_rows(
            s_b.connection(),
            "SELECT head_state, effective_basis, pinned_at FROM memories",
        )
        .join("\n"),
        mid_b,
        vid_b,
    );
    assert_eq!(mem_a, mem_b, "{label}: memories diverged");

    let boot_q = BootstrapQuery {
        project_id: Some(ProjectId::from_raw("p1")),
    };
    assert_eq!(
        s_a.query_bootstrap_candidates(&boot_q, 2_500)
            .unwrap()
            .len(),
        s_b.query_bootstrap_candidates(&boot_q, 2_500)
            .unwrap()
            .len(),
        "{label}: bootstrap rendering diverged"
    );

    // Compare ALL FOUR purge targets (`Event`, `Session`, `Project`, `Memory`): both preview and
    // execution on fresh copies of the two databases.
    let event_k_a = super::event_id(&s_a, "k");
    let event_k_b = super::event_id(&s_b, "k");
    let session_s1 = siltbed_core::ingest::derive_session_id("claude_code", "s1");
    drop(s_a);
    drop(s_b);

    let targets = [
        (
            "event",
            PurgeTarget::Event(event_k_a),
            PurgeTarget::Event(event_k_b),
        ),
        (
            "session",
            PurgeTarget::Session(session_s1.clone()),
            PurgeTarget::Session(session_s1),
        ),
        (
            "project",
            PurgeTarget::Project(ProjectId::from_raw("p1")),
            PurgeTarget::Project(ProjectId::from_raw("p1")),
        ),
        (
            "memory",
            PurgeTarget::Memory(mid_a.clone()),
            PurgeTarget::Memory(mid_b.clone()),
        ),
    ];

    let tmp = tempfile::tempdir().unwrap();
    for (tname, target_a, target_b) in targets {
        let ca = tmp.path().join(format!("a-{tname}.db"));
        let cb = tmp.path().join(format!("b-{tname}.db"));
        std::fs::copy(path_a, &ca).unwrap();
        std::fs::copy(path_b, &cb).unwrap();
        let mut sa = TruthStore::open(&ca).unwrap();
        let mut sb = TruthStore::open(&cb).unwrap();

        let mut raw_plan_a = sa.plan_purge(&target_a).unwrap();
        let mut raw_plan_b = sb.plan_purge(&target_b).unwrap();
        if let crate::PurgePlanOutcome::Planned(ref mut p) = raw_plan_a {
            assert_eq!(p.plan_token.len(), 64);
            p.plan_token = "<TOKEN>".to_string();
        }
        if let crate::PurgePlanOutcome::Planned(ref mut p) = raw_plan_b {
            assert_eq!(p.plan_token.len(), 64);
            p.plan_token = "<TOKEN>".to_string();
        }
        let plan_a = normalize(format!("{raw_plan_a:?}"), mid_a, vid_a);
        let plan_b = normalize(format!("{raw_plan_b:?}"), mid_b, vid_b);
        assert_eq!(plan_a, plan_b, "{label} purge plan ({tname}) diverged");

        let exec_a = normalize(
            format!("{:?}", sa.purge(&target_a, 2_600).unwrap()),
            mid_a,
            vid_a,
        );
        let exec_b = normalize(
            format!("{:?}", sb.purge(&target_b, 2_600).unwrap()),
            mid_b,
            vid_b,
        );
        assert_eq!(exec_a, exec_b, "{label} purge exec ({tname}) diverged");
    }
}

#[test]
#[allow(clippy::too_many_lines)]
fn m2a_verify_round_start_always_defers_immediate_and_sweep_across_all_triggers() {
    use std::collections::HashSet;

    #[derive(Clone, Copy, Debug)]
    enum MidRoundTrigger {
        ReplayPrefix,
        EmptyBatch,
        FinishAttributionNoop,
        FinishAttributionChanged,
        FreshReopen,
        CursorConflict,
    }

    let triggers = [
        MidRoundTrigger::ReplayPrefix,
        MidRoundTrigger::EmptyBatch,
        MidRoundTrigger::FinishAttributionNoop,
        MidRoundTrigger::FinishAttributionChanged,
        MidRoundTrigger::FreshReopen,
        MidRoundTrigger::CursorConflict,
    ];

    for two in [false, true] {
        for trigger in triggers {
            let label = format!("two={two} trigger={trigger:?}");
            let tmp = tempfile::tempdir().unwrap();
            let split_path = tmp.path().join("split.db");
            let whole_path = tmp.path().join("whole.db");

            let setup_seed = |path: &std::path::Path| -> (TruthStore, IngestBatch) {
                let mut s = TruthStore::open(path).unwrap();
                super::insert_project(&s, "p1");
                let mut src = batch("/s", "s1", "p1", &[("k", PHRASE)]);
                if matches!(
                    trigger,
                    MidRoundTrigger::FinishAttributionNoop
                        | MidRoundTrigger::FinishAttributionChanged
                ) {
                    src.events[0].author_basis = "t3_user_web".into();
                }
                if two {
                    let mut k2 = batch("/s", "s1", "p1", &[("k2", PHRASE)]).events.remove(0);
                    k2.ordinal = 1;
                    src.events.push(k2);
                }
                ingest(&mut s, &src, 1_850);
                let _ = drain_verify(&mut s, 1_860);
                (s, src)
            };

            let (mut split, src) = setup_seed(&split_path);
            let (mut whole, _) = setup_seed(&whole_path);

            // Prepare the denial batch that turns `k` into harness (not human).
            let mut single_k = src.clone();
            single_k.events.truncate(1);
            let mut deny = reread(&single_k, as_harness);
            if matches!(
                trigger,
                MidRoundTrigger::FinishAttributionNoop | MidRoundTrigger::FinishAttributionChanged
            ) {
                deny.events[0].author_basis = "harness_wrapper".into();
            }

            // Trigger round start on `split` (producing zero or non-zero event changes).
            match trigger {
                MidRoundTrigger::ReplayPrefix => {
                    let mut replay = reread(&single_k, |_| {});
                    replay.next_cursor.byte_offset = 15;
                    let rep = ingest(&mut split, &replay, 1_900);
                    assert!(rep.affected_event_ids.is_empty(), "{label}");
                    deny.expected_cursor = Some(replay.next_cursor);
                }
                MidRoundTrigger::EmptyBatch => {
                    let mut empty = single_k.clone();
                    empty.expected_cursor = Some(src.next_cursor.clone());
                    empty.next_cursor.byte_offset = 15;
                    empty.events.clear();
                    let rep = ingest(&mut split, &empty, 1_900);
                    assert!(rep.affected_event_ids.is_empty(), "{label}");
                    deny.expected_cursor = Some(empty.next_cursor);
                }
                MidRoundTrigger::FinishAttributionNoop => {
                    let judged = HashSet::from(["k".to_string()]);
                    let rep = split
                        .finish_attribution(
                            "claude_code",
                            "s1",
                            &judged,
                            &[0x22u8; 32],
                            None,
                            1_900,
                        )
                        .unwrap();
                    assert_eq!(rep.events_updated, 0, "{label}");
                }
                MidRoundTrigger::FinishAttributionChanged => {
                    let rep = split
                        .finish_attribution(
                            "claude_code",
                            "s1",
                            &HashSet::new(),
                            &[0x22u8; 32],
                            None,
                            1_900,
                        )
                        .unwrap();
                    assert_eq!(rep.events_updated, 1, "{label}");
                }
                MidRoundTrigger::FreshReopen => {
                    drop(split);
                    split = TruthStore::open(&split_path).unwrap();
                }
                MidRoundTrigger::CursorConflict => {
                    let mut bad = deny.clone();
                    bad.expected_cursor = Some(make_cursor(999));
                    let out = split.ingest_batch(&bad, 1_900).unwrap();
                    assert!(
                        matches!(out, IngestOutcome::CursorConflict { .. }),
                        "{label}"
                    );
                }
            }

            // Write memory mid-round on `split`: BOTH `verify_written_version` and
            // `sweep_evidence` must return `None` with strictly zero writes!
            let mut req = base_project_req("p1", "Round deferral policy", PHRASE);
            req.native_session_id = Some("s1".into());
            req.quote = Some(PHRASE.into());
            let (mid_split, vid_split, _) = unwrap_written(split.remember(&req, 2_000).unwrap());

            let before = (full_snapshot(&split), total_changes(&split));
            assert_eq!(
                split.verify_written_version(&vid_split, 2_010).unwrap(),
                None,
                "{label}: verify_written_version must defer"
            );
            assert_eq!(
                split
                    .sweep_evidence(None, 2_000 + HOUR_24_MS + 100, 100)
                    .unwrap(),
                None,
                "{label}: sweep_evidence must defer"
            );
            assert_eq!(
                (full_snapshot(&split), total_changes(&split)),
                before,
                "{label}: deferred verification must perform zero writes"
            );

            // Finish the round on `split` and apply the equivalent complete round on `whole`
            // (where the memory is written AFTER the whole round, before end-of-round verify).
            if matches!(trigger, MidRoundTrigger::FinishAttributionChanged) {
                let rep = whole
                    .finish_attribution(
                        "claude_code",
                        "s1",
                        &HashSet::new(),
                        &[0x22u8; 32],
                        None,
                        1_900,
                    )
                    .unwrap();
                assert_eq!(rep.events_updated, 1, "{label}");
            } else {
                ingest(&mut split, &deny, 2_100);
                let mut whole_deny = deny.clone();
                whole_deny.expected_cursor = Some(src.next_cursor.clone());
                ingest(&mut whole, &whole_deny, 2_100);
            }
            let (mid_whole, vid_whole, _) = unwrap_written(whole.remember(&req, 2_000).unwrap());

            let _ = drain_verify(&mut split, 2_200);
            let _ = drain_verify(&mut whole, 2_200);
            split.checkpoint_wal_truncate().unwrap();
            whole.checkpoint_wal_truncate().unwrap();
            drop(split);
            drop(whole);

            compare_store_outcomes_and_all_four_purges(
                &label,
                &split_path,
                &mid_split,
                &vid_split,
                &whole_path,
                &mid_whole,
                &vid_whole,
            );
        }
    }
}

#[test]
#[allow(clippy::too_many_lines)]
fn m2a_verify_effective_version_processed_before_pending_head_across_segment_boundaries() {
    let new_words = "Always keep copies of the test plan in every report";
    for pinned in [true, false] {
        for filler_count in [0usize, 198, 199, 200] {
            for reversed in [false, true] {
                for split in [false, true] {
                    let label = format!(
                        "pinned={pinned} filler={filler_count} reversed={reversed} split={split}"
                    );
                    let mut store = store_with_projects(&["p1", "p2"]);
                    let src = batch("/s", "s1", "p1", &[("k", PHRASE)]);
                    ingest(&mut store, &src, 1_850);
                    let v1 = remember_quote(&mut store, "p1", Some("s1"));
                    assert_eq!(drain_verify(&mut store, 2_000).promoted, 1, "{label}");

                    let mid = MemoryId::from_raw(scalar(&store, "SELECT id FROM memories"));
                    let mut req2 = base_project_req("p1", "version2", new_words);
                    req2.native_session_id = Some("s1".into());
                    req2.memory_id = Some(mid.clone());
                    req2.expected_version = Some(v1.clone());
                    req2.quote = Some(new_words.into());
                    let (_, v2, _) = unwrap_written(store.remember(&req2, 2_010).unwrap());
                    assert_eq!(
                        store
                            .verify_written_version(&v2, 2_010)
                            .unwrap()
                            .unwrap()
                            .pending,
                        1,
                        "{label}"
                    );
                    if pinned {
                        store.pin(&mid, None, 2_020).unwrap();
                    }
                    let _ = drain_verify(&mut store, 2_021);

                    if filler_count > 0 {
                        let keys: Vec<String> =
                            (0..filler_count).map(|i| format!("bg-{i}")).collect();
                        let pairs: Vec<(&str, &str)> =
                            keys.iter().map(|k| (k.as_str(), "filler")).collect();
                        let mut bg = batch("/bg", "s2", "p2", &pairs);
                        for ev in &mut bg.events {
                            ev.occurred_at = None;
                        }
                        ingest(&mut store, &bg, 2_030);
                    }

                    let mut both = reread(&src, as_harness);
                    let mut new_ev = batch("/s", "s1", "p1", &[("k2", new_words)])
                        .events
                        .remove(0);
                    new_ev.ordinal = 1;
                    both.events.push(new_ev);
                    if reversed {
                        both.events.reverse();
                    }
                    if split {
                        let mut first = both.clone();
                        first.events.pop();
                        first.next_cursor.byte_offset = 15;
                        ingest(&mut store, &first, 2_040);
                        let mut second = both.clone();
                        second.events.remove(0);
                        second.expected_cursor = Some(first.next_cursor);
                        ingest(&mut store, &second, 2_041);
                    } else {
                        ingest(&mut store, &both, 2_041);
                    }

                    let _ = drain_verify(&mut store, 2_100);

                    assert_eq!(evidence_state(&store, &v1).0, "stale", "{label}");
                    assert_eq!(evidence_state(&store, &v2).0, "matched", "{label}");
                    assert_eq!(
                        memory_effective(&store, &mid),
                        (
                            Some(v2.as_str().into()),
                            Some("human_verbatim".into()),
                            "active".into()
                        ),
                        "{label}"
                    );
                    let pinned_after: Option<i64> = store
                        .connection()
                        .query_row(
                            "SELECT pinned_at FROM memories WHERE id = ?1",
                            [mid.as_str()],
                            |r| r.get(0),
                        )
                        .unwrap();
                    assert_eq!(pinned_after, None, "{label}");
                    let boot_q = BootstrapQuery {
                        project_id: Some(ProjectId::from_raw("p1")),
                    };
                    assert_eq!(
                        store
                            .query_bootstrap_candidates(&boot_q, 2_150)
                            .unwrap()
                            .len(),
                        1,
                        "{label}"
                    );

                    // Fixed-point check: re-verifying all events & memories is zero writes.
                    let before = total_changes(&store);
                    let _ = store.verify_all_events_and_memories(2_200).unwrap();
                    assert_eq!(total_changes(&store), before, "{label}");
                }
            }
        }
    }
}

#[test]
fn m2a_verify_still_valid_binding_never_reruns_gate_after_human_unpin() {
    let new_words = "Always keep copies of the test plan in every report";
    let mut store = store_with_projects(&["p1"]);
    let src1 = batch("/s1", "s1", "p1", &[("k1", PHRASE)]);
    ingest(&mut store, &src1, 1_850);
    let v1 = remember_quote(&mut store, "p1", Some("s1"));
    assert_eq!(drain_verify(&mut store, 1_900).promoted, 1);

    // Propose V2 before pinning V1, then pin V1.
    let mid = MemoryId::from_raw(scalar(&store, "SELECT id FROM memories"));
    let mut req2 = base_project_req("p1", "version2", new_words);
    req2.native_session_id = Some("s1".into());
    req2.memory_id = Some(mid.clone());
    req2.expected_version = Some(v1.clone());
    req2.quote = Some(new_words.into());
    let (_, v2, _) = unwrap_written(store.remember(&req2, 1_910).unwrap());
    store.pin(&mid, None, 1_915).unwrap();
    let _ = drain_verify(&mut store, 1_920);

    // `k2` arrives while pinned -> V2 matches `k2` and is denied promotion due to `memory_pinned`.
    let src2 = batch("/s2", "s1", "p1", &[("k2", new_words)]);
    ingest(&mut store, &src2, 1_930);
    let rep = drain_verify(&mut store, 1_940);
    assert_eq!(rep.matched_not_promoted, 1);
    assert_eq!(evidence_state(&store, &v2).0, "matched");

    // Human manually unpins the memory without approving V2.
    store.unpin(&mid, None, 1_950).unwrap();
    let _ = drain_verify(&mut store, 1_960);

    // An unrelated parser-upgrade vendor_meta update on `k2` creates a new event row with the same
    // reading stamp (still valid, repointed). Re-verifying must NOT re-run the promotion gate or
    // displace V1.
    let touched = reread(&src2, |b| {
        set_versions(b, 2, 1);
        b.events[0].vendor_meta = serde_json::json!({"note": "unchanged-stamp"});
    });
    ingest(&mut store, &touched, 1_970);
    let after = drain_verify(&mut store, 1_980);
    assert_eq!(after.promoted, 0);
    assert_eq!(after.still_valid, 1);
    assert_eq!(
        memory_effective(&store, &mid),
        (
            Some(v1.as_str().into()),
            Some("human_verbatim".into()),
            "proposed".into()
        )
    );
}

#[test]
#[allow(clippy::too_many_lines)]
fn m2a_verify_boundary_matrix_matches_single_page_uninterrupted_baseline() {
    use std::collections::HashSet;

    let new_words = "Always keep copies of the test plan in every report";
    let shared_words = "Always verify shared readings across pages cleanly.";
    let dir = tempfile::tempdir().unwrap();

    for event_count in [199usize, 200, 201, 399, 400, 401] {
        let seed_path = dir.path().join(format!("seed-{event_count}.db"));
        let (mid_old_new, mid_shared, v1_id, v2_id, v_shared_id) = {
            let mut s = TruthStore::open(&seed_path).unwrap();
            super::insert_project(&s, "p1");
            super::insert_project(&s, "p2");

            // Initial round: `k_old` (t3_user_web) proves V1; V2 waits for `k_new`;
            // `k_shared` has an initial reading in `sa` proving `m_shared` (unknown session).
            let mut init_old = batch("/old", "s1", "p1", &[("k_old", PHRASE)]);
            init_old.events[0].author_basis = "t3_user_web".into();
            ingest(&mut s, &init_old, 1_800);
            let init_shared = batch("/sh-a", "sa", "p1", &[("k_shared", shared_words)]);
            ingest(&mut s, &init_shared, 1_800);

            let v1 = remember_quote(&mut s, "p1", Some("s1"));
            let mut sh_req = base_project_req("p1", "Shared rule", shared_words);
            sh_req.native_session_id = None;
            sh_req.quote = Some(shared_words.into());
            let (m_sh, v_sh, _) = unwrap_written(s.remember(&sh_req, 1_850).unwrap());
            assert_eq!(drain_verify(&mut s, 1_860).promoted, 2);

            let m_on = MemoryId::from_raw(scalar(
                &s,
                &format!(
                    "SELECT memory_id FROM memory_versions WHERE id = '{}'",
                    v1.as_str()
                ),
            ));
            let mut req2 = base_project_req("p1", "V2 rule", new_words);
            req2.native_session_id = Some("s1".into());
            req2.memory_id = Some(m_on.clone());
            req2.expected_version = Some(v1.clone());
            req2.quote = Some(new_words.into());
            let (_, v2, _) = unwrap_written(s.remember(&req2, 1_870).unwrap());
            s.pin(&m_on, None, 1_875).unwrap();
            let _ = drain_verify(&mut s, 1_880);

            // Next round begins with an all-replay batch (zero event changes).
            let mut replay = reread(&init_shared, |_| {});
            replay.next_cursor.byte_offset = 15;
            assert_eq!(
                ingest(&mut s, &replay, 1_900).affected_event_ids,
                Vec::<EventId>::new()
            );
            assert_eq!(s.verify_written_version(&v2, 1_905).unwrap(), None);

            // Emit exactly `event_count` distinct event/upserts in this round:
            // - 1 from `finish_attribution` revoking `k_old` to `t3_unmatched`
            // - 2 additional readings of `k_shared` (in `sb` and `sc`, spread across pages)
            // - 1 new event `k_new` for V2 placed near the end
            // - `event_count - 4` filler events in `p2` split in batches <= 200
            let filler_total = event_count - 4;
            let first_fillers = filler_total / 2;
            let second_fillers = filler_total - first_fillers;

            let ingest_fillers = |store: &mut TruthStore, prefix: &str, count: usize| {
                let mut offset = 0usize;
                let mut chunk_idx = 0usize;
                while offset < count {
                    let take = (count - offset).min(150);
                    let keys: Vec<String> = (offset..offset + take)
                        .map(|i| format!("{prefix}-{i}"))
                        .collect();
                    let pairs: Vec<(&str, &str)> =
                        keys.iter().map(|k| (k.as_str(), "filler")).collect();
                    let mut b = batch(&format!("/bg-{prefix}-{chunk_idx}"), "s-bg", "p2", &pairs);
                    for (j, ev) in b.events.iter_mut().enumerate() {
                        ev.ordinal = i64::try_from(offset + j).unwrap();
                        ev.occurred_at = None;
                    }
                    ingest(store, &b, 1_910);
                    offset += take;
                    chunk_idx += 1;
                }
            };

            // Reading 2 of `k_shared` (near start, different vendor_meta).
            let mut sh_b = batch("/sh-b", "sb", "p1", &[("k_shared", shared_words)]);
            sh_b.events[0].vendor_meta = serde_json::json!({"page": "early"});
            ingest(&mut s, &sh_b, 1_908);

            ingest_fillers(&mut s, "f1", first_fillers);

            // Attribution finalization produces 1 event/upsert revoking `k_old`!
            let attr = s
                .finish_attribution(
                    "claude_code",
                    "s1",
                    &HashSet::new(),
                    &[0x33u8; 32],
                    None,
                    1_920,
                )
                .unwrap();
            assert_eq!(attr.events_updated, 1);

            ingest_fillers(&mut s, "f2", second_fillers);

            // Reading 3 of `k_shared` (near end, adds pasted span so stamp refreshes without revoking).
            let mut sh_c = batch("/sh-c", "sc", "p1", &[("k_shared", shared_words)]);
            sh_c.events[0].vendor_meta = serde_json::json!({"page": "late"});
            ingest(&mut s, &sh_c, 1_930);

            // `k_new` for V2 at the very end of the round.
            ingest(
                &mut s,
                &batch("/new", "s1", "p1", &[("k_new", new_words)]),
                1_940,
            );

            s.checkpoint_wal_truncate().unwrap();
            (m_on, m_sh, v1, v2, v_sh)
        };

        let snapshot_state = |store: &TruthStore| {
            let mems = dump_rows(
                store.connection(),
                "SELECT id, head_state, effective_version_id, effective_basis, pinned_at
                 FROM memories ORDER BY id",
            );
            let evs = dump_rows(
                store.connection(),
                "SELECT version_id, ord, event_id, source_state, hex(evidence_stamp), denial_reasons
                 FROM memory_evidence ORDER BY version_id, ord",
            );
            let boot = store
                .query_bootstrap_candidates(
                    &BootstrapQuery {
                        project_id: Some(ProjectId::from_raw("p1")),
                    },
                    2_500,
                )
                .unwrap()
                .len();
            let purge_k_old = format!(
                "{:?}",
                store
                    .plan_purge(&PurgeTarget::Event(super::event_id(store, "k_old")))
                    .unwrap()
            );
            let first_k_shared = EventId::from_raw(scalar(
                store,
                "SELECT id FROM events WHERE dedupe_key = 'k_shared' ORDER BY id LIMIT 1",
            ));
            let purge_k_shared = format!(
                "{:?}",
                store
                    .plan_purge(&PurgeTarget::Event(first_k_shared))
                    .unwrap()
            );
            let purge_s1 = format!(
                "{:?}",
                store
                    .plan_purge(&PurgeTarget::Session(
                        siltbed_core::ingest::derive_session_id("claude_code", "s1")
                    ))
                    .unwrap()
            );
            (mems, evs, boot, purge_k_old, purge_k_shared, purge_s1)
        };

        // Single-page uninterrupted baseline (`usize::MAX` page limits).
        let base_path = dir.path().join(format!("base-{event_count}.db"));
        std::fs::copy(&seed_path, &base_path).unwrap();
        let mut base = TruthStore::open(&base_path).unwrap();
        base.set_verify_page_sizes(usize::MAX, usize::MAX);
        let _ = drain_verify(&mut base, 2_100);
        let baseline_state = snapshot_state(&base);

        // Sanity-check baseline outcome: V1 revoked & unpinned, V2 promoted, shared still active!
        assert_eq!(evidence_state(&base, &v1_id).0, "stale");
        assert_eq!(evidence_state(&base, &v2_id).0, "matched");
        assert_eq!(evidence_state(&base, &v_shared_id).0, "matched");
        assert_eq!(
            memory_effective(&base, &mid_old_new),
            (
                Some(v2_id.as_str().into()),
                Some("human_verbatim".into()),
                "active".into()
            )
        );
        assert_eq!(
            memory_effective(&base, &mid_shared).1.as_deref(),
            Some("human_verbatim")
        );

        // Production-size uninterrupted run (200 / 100).
        let prod_path = dir.path().join(format!("prod-{event_count}.db"));
        std::fs::copy(&seed_path, &prod_path).unwrap();
        let mut prod = TruthStore::open(&prod_path).unwrap();
        let mut prod_calls = 0usize;
        loop {
            prod_calls += 1;
            let progress = prod.verify_changed_events(2_100).unwrap();
            if !progress.more {
                break;
            }
        }
        if event_count >= 201 {
            assert!(
                prod_calls >= 3,
                "event_count={event_count}: expected multi-page enum + process, got {prod_calls}"
            );
        }
        assert_eq!(
            snapshot_state(&prod),
            baseline_state,
            "event_count={event_count}: uninterrupted prod diverged from single-page baseline"
        );

        // Crash & reopen after EVERY call `1..=prod_calls` under real production page sizes!
        for crash_after in 1..=prod_calls {
            let crash_path = dir
                .path()
                .join(format!("crash-{event_count}-{crash_after}.db"));
            std::fs::copy(&seed_path, &crash_path).unwrap();
            {
                let mut before_crash = TruthStore::open(&crash_path).unwrap();
                for _ in 1..=crash_after {
                    let _ = before_crash.verify_changed_events(2_100).unwrap();
                }
            }
            let mut reopened = TruthStore::open(&crash_path).unwrap();
            let _ = drain_verify(&mut reopened, 2_100);
            assert_eq!(
                snapshot_state(&reopened),
                baseline_state,
                "event_count={event_count} crash_after={crash_after}: diverged from baseline"
            );
        }
    }
}

#[test]
fn m2a_verify_fixed_upper_bound_defers_mid_verify_writes_to_next_pass() {
    let q1 = "Always lock the upper bound at pass start.";
    let q2 = "Always defer mid-pass writes to the next pass.";

    let mut store = store_with_projects(&["p1", "p2"]);
    // Seed 210 events across p1 (event 0 matches M1) and p2 (209 fillers) -> 2 enum pages.
    ingest(&mut store, &batch("/e1", "s1", "p1", &[("k1", q1)]), 1_900);
    let mut filler_idx = 0usize;
    while filler_idx < 209 {
        let take = (209 - filler_idx).min(150);
        let keys: Vec<String> = (filler_idx..filler_idx + take)
            .map(|i| format!("fill-{i}"))
            .collect();
        let pairs: Vec<(&str, &str)> = keys.iter().map(|k| (k.as_str(), "filler")).collect();
        let mut b = batch(&format!("/bg-{filler_idx}"), "s-bg", "p2", &pairs);
        for (j, ev) in b.events.iter_mut().enumerate() {
            ev.ordinal = i64::try_from(filler_idx + j).unwrap();
            ev.occurred_at = None;
        }
        ingest(&mut store, &b, 1_900);
        filler_idx += take;
    }
    let mut r1 = base_project_req("p1", "Rule 1", q1);
    r1.native_session_id = Some("s1".into());
    r1.quote = Some(q1.into());
    let (_, v1, _) = unwrap_written(store.remember(&r1, 2_000).unwrap());

    let upper_seq: i64 = store
        .connection()
        .query_row("SELECT MAX(seq) FROM change_log", [], |r| r.get(0))
        .unwrap();

    // Call 1: enumerates page 1 (200 events) and fixes `upper_seq`.
    let p1 = store.verify_changed_events(2_100).unwrap();
    assert!(p1.more);
    assert_eq!(p1.report.processed, 0);

    // Mid-pass writes arrive AFTER `upper_seq`: `k2` and `M2`.
    ingest(&mut store, &batch("/e2", "s1", "p1", &[("k2", q2)]), 2_050);
    let mut r2 = base_project_req("p1", "Rule 2", q2);
    r2.native_session_id = Some("s1".into());
    r2.quote = Some(q2.into());
    let (_, v2, _) = unwrap_written(store.remember(&r2, 2_060).unwrap());
    let seq_with_late: i64 = store
        .connection()
        .query_row("SELECT MAX(seq) FROM change_log", [], |r| r.get(0))
        .unwrap();
    assert!(seq_with_late > upper_seq);

    // Call 2: finishes enumeration strictly at `upper_seq` (does NOT include `k2`/`M2`).
    let p2 = store.verify_changed_events(2_100).unwrap();
    assert!(p2.more);
    assert_eq!(p2.report.processed, 0);

    // Call 3: processes `M1`, advances `verified_seq` to `upper_seq`, and leaves `M2` for next pass!
    let p3 = store.verify_changed_events(2_100).unwrap();
    assert!(p3.more);
    assert_eq!(p3.report.promoted, 1);
    let stored_vseq: i64 = store
        .connection()
        .query_row(
            "SELECT value FROM meta WHERE key = 'verified_seq'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(
        stored_vseq, upper_seq,
        "pass 1 must advance verified_seq strictly to the fixed upper_seq"
    );
    assert_eq!(evidence_state(&store, &v1).0, "matched");
    assert_eq!(
        evidence_state(&store, &v2).0,
        "pending",
        "mid-pass write beyond upper_seq must wait for the next pass"
    );

    // Draining finishes pass 2, promoting `M2` and reaching `more == false`.
    let rest = drain_verify(&mut store, 2_100);
    assert_eq!(rest.promoted, 1);
    assert_eq!(evidence_state(&store, &v2).0, "matched");
}

/// Even when the pending head version has a lexicographically smaller `version_id` than the
/// currently effective pinned version (e.g. same-millisecond `UUIDv7` random bits or clock skew),
/// `verify_changed_events` must still process the effective version first so revocation unlocks
/// the memory before the pending head is evaluated (§3.9).
#[test]
#[allow(clippy::too_many_lines)]
fn m2a_verify_effective_version_runs_before_lexicographically_smaller_pending_head() {
    let new_words = "Always keep copies of the test plan in every report";
    let mut store = store_with_projects(&["p1"]);
    let src = batch("/s", "s1", "p1", &[("k", PHRASE)]);
    ingest(&mut store, &src, 1_850);
    let _ = drain_verify(&mut store, 1_860);

    let mid = "mem-order-test";
    let v_eff = VersionId::from_raw("ver-zzz-effective");
    let v_head = VersionId::from_raw("ver-aaa-pending");
    assert!(v_head.as_str() < v_eff.as_str());

    // Insert a memory whose `effective_version_id` (`ver-zzz-effective`) sorts AFTER its
    // `head_version_id` (`ver-aaa-pending`), representing clock skew / same-ms UUIDv7 ordering.
    let c_hash_eff = [0x11u8; 32];
    let c_hash_head = [0x22u8; 32];
    let d_hash_eff = [0x33u8; 32];
    let d_hash_head = [0x44u8; 32];
    {
        let conn = store.connection();
        conn.execute_batch("BEGIN IMMEDIATE").unwrap();
        conn.execute(
            "INSERT INTO memories(
                id, scope, project_id, lifecycle, topic_key,
                head_version_id, head_state, effective_version_id, effective_basis,
                superseded_by, pinned_at, archived_at, created_at
             ) VALUES (?1, 'project', 'p1', 'durable', NULL, ?2, 'proposed', NULL, NULL, NULL, NULL, NULL, 1900)",
            rusqlite::params![mid, v_eff.as_str()],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO memory_versions(
                id, memory_id, base_version_id, supersedes_memory_id, origin_project_id,
                category, stance, title, body, reason, author_kind, provider, native_session_id,
                git_branch, device_id, confidence, valid_from, valid_to, expires_at,
                recorded_at, redactor_version, content_hash, dedupe_hash
             ) VALUES (
                ?1, ?2, NULL, NULL, 'p1',
                'preference', 'affirmed', 'Eff title', ?3, 'reason', 'agent', 'claude_code', 's1',
                NULL, 'dev-1', 1.0, NULL, NULL, NULL,
                1900, 1, ?4, ?5
             )",
            rusqlite::params![
                v_eff.as_str(),
                mid,
                PHRASE,
                c_hash_eff.as_slice(),
                d_hash_eff.as_slice()
            ],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO memory_evidence(version_id, ord, quote, source_state)
             VALUES (?1, 0, ?2, 'pending')",
            rusqlite::params![v_eff.as_str(), PHRASE],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO change_log(entity, entity_id, op) VALUES ('memory', ?1, 'upsert')",
            rusqlite::params![mid],
        )
        .unwrap();
        conn.execute_batch("COMMIT").unwrap();
    }

    // Promote `ver-zzz-effective` to `human_verbatim` and pin it.
    assert_eq!(drain_verify(&mut store, 1_950).promoted, 1);
    store.pin(&MemoryId::from_raw(mid), None, 1_960).unwrap();

    // Attach `ver-aaa-pending` as the new `proposed` head (lexicographically smaller ID).
    {
        let conn = store.connection();
        conn.execute_batch("BEGIN IMMEDIATE").unwrap();
        conn.execute(
            "INSERT INTO memory_versions(
                id, memory_id, base_version_id, supersedes_memory_id, origin_project_id,
                category, stance, title, body, reason, author_kind, provider, native_session_id,
                git_branch, device_id, confidence, valid_from, valid_to, expires_at,
                recorded_at, redactor_version, content_hash, dedupe_hash
             ) VALUES (
                ?1, ?2, ?3, NULL, 'p1',
                'preference', 'affirmed', 'Head title', ?4, 'reason', 'agent', 'claude_code', 's1',
                NULL, 'dev-1', 1.0, NULL, NULL, NULL,
                1970, 1, ?5, ?6
             )",
            rusqlite::params![
                v_head.as_str(),
                mid,
                v_eff.as_str(),
                new_words,
                c_hash_head.as_slice(),
                d_hash_head.as_slice()
            ],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO memory_evidence(version_id, ord, quote, source_state)
             VALUES (?1, 0, ?2, 'pending')",
            rusqlite::params![v_head.as_str(), new_words],
        )
        .unwrap();
        conn.execute(
            "UPDATE memories SET head_version_id = ?1, head_state = 'proposed' WHERE id = ?2",
            rusqlite::params![v_head.as_str(), mid],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO change_log(entity, entity_id, op) VALUES ('memory', ?1, 'upsert')",
            rusqlite::params![mid],
        )
        .unwrap();
        conn.execute_batch("COMMIT").unwrap();
    }
    let _ = drain_verify(&mut store, 1_980);

    // In one round: `k` is downgraded to harness AND `k2` arrives for `ver-aaa-pending`.
    let mut both = reread(&src, as_harness);
    let mut k2 = batch("/s", "s1", "p1", &[("k2", new_words)])
        .events
        .remove(0);
    k2.ordinal = 1;
    both.events.push(k2);
    ingest(&mut store, &both, 2_000);

    let _ = drain_verify(&mut store, 2_050);

    // Effective version must have run first (revoking & unpinning) so `ver-aaa-pending` promoted!
    assert_eq!(evidence_state(&store, &v_eff).0, "stale");
    assert_eq!(evidence_state(&store, &v_head).0, "matched");
    assert_eq!(
        memory_effective(&store, &MemoryId::from_raw(mid)),
        (
            Some(v_head.as_str().into()),
            Some("human_verbatim".into()),
            "active".into()
        )
    );
}

#[test]
fn m2a_verify_memory_only_changes_enumerate_in_bounded_pages() {
    let mut store = store_with_projects(&["p1"]);
    for i in 0..250 {
        let req = base_project_req("p1", &format!("Mem {i}"), "Memory without quote.");
        unwrap_written(store.remember(&req, 2_000 + i).unwrap());
    }
    // 250 distinct `memory/upsert` rows with 0 events must paginate at the 200-memory page cap.
    let p1 = store.verify_changed_events(2_500).unwrap();
    assert!(p1.more);
    assert_eq!(p1.report.processed, 0);
    let p2 = store.verify_changed_events(2_500).unwrap();
    assert!(!p2.more);
    assert_eq!(p2.report.processed, 0);
}

#[test]
#[ignore = "manual release benchmark"]
fn m2a_verify_100k_events_no_evidence_perf() {
    use std::time::Instant;

    const TOTAL_EVENTS: usize = 100_000;
    const BATCH_SIZE: usize = 200;

    let dir = tempfile::tempdir().unwrap();
    let mut store = TruthStore::open(&dir.path().join("store.db")).unwrap();
    super::insert_project(&store, "p1");

    let batches = TOTAL_EVENTS / BATCH_SIZE;

    let t_ingest = Instant::now();
    let mut cursor = None;
    for b_idx in 0..batches {
        let mut sess = make_session("s-100k");
        sess.project_id = Some(ProjectId::from_raw("p1"));
        let events = (0..BATCH_SIZE)
            .map(|j| {
                let idx = b_idx * BATCH_SIZE + j;
                let mut ev = make_event(
                    "claude_code",
                    "s-100k",
                    &format!("dk-{idx}"),
                    i64::try_from(idx).unwrap(),
                    &format!("Ordinary conversation message number {idx}."),
                );
                ev.occurred_at = Some(10_000 + i64::try_from(idx).unwrap());
                ev
            })
            .collect();
        let next = make_cursor(u64::try_from((b_idx + 1) * BATCH_SIZE).unwrap());
        let batch = IngestBatch {
            provider: "claude_code".into(),
            locator: "/logs/100k.jsonl".into(),
            expected_cursor: cursor,
            next_cursor: next.clone(),
            fingerprint: None,
            parser_version: 1,
            author_rule_version: 1,
            file: None,
            reread: false,
            sessions: vec![sess],
            events,
            issues: Vec::new(),
        };
        assert!(matches!(
            store
                .ingest_batch(&batch, 20_000 + i64::try_from(b_idx).unwrap())
                .unwrap(),
            IngestOutcome::Applied(_)
        ));
        cursor = Some(next);
    }
    let ingest_ms = t_ingest.elapsed().as_secs_f64() * 1000.0;

    let t_verify = Instant::now();
    let mut calls = 0usize;
    let mut total_processed = 0usize;
    loop {
        calls += 1;
        let prog = store.verify_changed_events(200_000).unwrap();
        total_processed += prog.report.processed;
        if !prog.more {
            break;
        }
    }
    let verify_ms = t_verify.elapsed().as_secs_f64() * 1000.0;

    let max_seq: i64 = store
        .connection()
        .query_row("SELECT MAX(seq) FROM change_log", [], |r| r.get(0))
        .unwrap();
    let stored_seq: i64 = store
        .connection()
        .query_row(
            "SELECT value FROM meta WHERE key = 'verified_seq'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(calls, batches);
    assert_eq!(total_processed, 0);
    assert_eq!(stored_seq, max_seq);

    let before_idle = total_changes(&store);
    let idle = store.verify_changed_events(200_001).unwrap();
    assert!(!idle.more);
    assert_eq!(total_changes(&store), before_idle);

    eprintln!(
        "[verify-100k-no-evidence] events={TOTAL_EVENTS} ingest_ms={ingest_ms:.2} verify_calls={calls} verify_ms={verify_ms:.2}"
    );
}
