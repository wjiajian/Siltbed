//! Round-6 store regression tests (M1-120 WAL deadline, M1-121 handoff evidence binding),
//! B1 mutation-killing tests (R1, R2, R4, R6 from `m1-review-5.md` §4), and B4 formal
//! 70-case (2 × 5 × 7) evidence binding state × input matrix (`m1-review-5.md` §2.1).

use std::time::{Duration, Instant};

use rusqlite::{Connection, params};
use siltbed_core::bootstrap::render_bootstrap;
use siltbed_core::ids::{EventId, MemoryId, ProjectId, VersionId};
use siltbed_core::model::{
    AuthorKind, EffectiveBasis, HeadState, Lifecycle, QuotedSpan, SourceState, TranscriptRole,
};
use siltbed_core::trust::WriteActor;

use super::{
    EventSeed, approve_head, assert_zero_writes, base_project_req, capture_state, insert_event,
    insert_project, insert_session_event, sha256_bytes, unwrap_written,
};
use crate::truth::{DEFAULT_BUSY_TIMEOUT_MS, ensure_wal_mode};
use crate::types::{
    ApplyEvidenceVerificationRequest, EvidenceMatchInput, RecheckEvidenceOutcome,
    SourceMismatchReason, VerifyEvidenceOutcome,
};
use crate::{
    BootstrapQuery, DismissOutcome, PendingReviewFilter, PinOutcome, RememberOutcome,
    SupersedeDecision, TruthStore,
};

const VERBATIM_Q: &str = "Always run all workspace tests before pushing.";

fn setup_r5_store() -> TruthStore {
    let store = TruthStore::open_in_memory().unwrap();
    insert_project(&store, "p1");
    insert_event(&store, "ev-e1", "dk-e1", AuthorKind::Human, VERBATIM_Q, &[]);
    insert_event(&store, "ev-e2", "dk-e2", AuthorKind::Human, VERBATIM_Q, &[]);
    insert_event(
        &store,
        "ev-agent",
        "dk-agent",
        AuthorKind::Agent,
        VERBATIM_Q,
        &[],
    );
    store
}

fn verify_match(
    store: &mut TruthStore,
    vid: &VersionId,
    event_id: &str,
    now_ms: i64,
) -> VerifyEvidenceOutcome {
    store
        .apply_evidence_verification(
            &ApplyEvidenceVerificationRequest {
                version_id: vid.clone(),
                ord: 0,
                outcome: EvidenceMatchInput::Matched {
                    event_id: EventId::from_raw(event_id),
                },
            },
            now_ms,
        )
        .unwrap()
}

fn render_p1(store: &TruthStore, now_ms: i64) -> String {
    let cands = store
        .query_bootstrap_candidates(
            &BootstrapQuery {
                project_id: Some(ProjectId::from_raw("p1")),
            },
            now_ms,
        )
        .unwrap();
    render_bootstrap(&cands, 2_000, now_ms)
}

fn evidence_state_and_event(store: &TruthStore, vid: &VersionId) -> (String, Option<String>) {
    store
        .connection()
        .query_row(
            "SELECT source_state, event_id FROM memory_evidence WHERE version_id = ?1 AND ord = 0",
            [vid.as_str()],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap()
}

// ============================================================================
// M1-120: WAL switch deadline <= 5s (including SQLite busy waits) + busy_timeout=5000
// ============================================================================

#[test]
fn m1_120_r5_wal_deadline_and_busy_timeout_restored() {
    // 1. Direct reproduction of `r5_wal_deadline` from m1-review-5.md:
    //    holding IMMEDIATE for 2s then switching to EXCLUSIVE must NOT push ensure_wal_mode
    //    past the 5s budget (previously 7.42s), AND must restore busy_timeout = 5000 on Err.
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("busy.db");

    let locker = Connection::open(&db_path).unwrap();
    locker
        .execute_batch("CREATE TABLE x(i); BEGIN IMMEDIATE; INSERT INTO x VALUES (1);")
        .unwrap();

    let waiter = Connection::open(&db_path).unwrap();
    waiter
        .pragma_update(None, "busy_timeout", DEFAULT_BUSY_TIMEOUT_MS)
        .unwrap();

    let handle = std::thread::spawn(move || {
        let t0 = Instant::now();
        let res = ensure_wal_mode(&waiter);
        let elapsed = t0.elapsed();
        assert!(
            res.is_err(),
            "expected busy error under EXCLUSIVE lock, got {res:?}"
        );
        assert!(
            elapsed <= Duration::from_millis(5_500),
            "ensure_wal_mode exceeded 5s budget: {elapsed:?}"
        );
        let restored_bt: i64 = waiter
            .pragma_query_value(None, "busy_timeout", |r| r.get(0))
            .unwrap();
        assert_eq!(restored_bt, DEFAULT_BUSY_TIMEOUT_MS);
    });

    std::thread::sleep(Duration::from_secs(2));
    locker.execute_batch("COMMIT; BEGIN EXCLUSIVE;").unwrap();
    handle.join().unwrap();
    locker.execute_batch("ROLLBACK;").unwrap();
    drop(locker);

    // 2. Public `TruthStore::open` on a fresh database succeeds with WAL + busy_timeout = 5000,
    //    and `open_read_only` likewise has busy_timeout = 5000.
    let ok_path = dir.path().join("store.db");
    let store = TruthStore::open(&ok_path).unwrap();
    let mode: String = store
        .connection()
        .pragma_query_value(None, "journal_mode", |r| r.get(0))
        .unwrap();
    let bt: i64 = store
        .connection()
        .pragma_query_value(None, "busy_timeout", |r| r.get(0))
        .unwrap();
    assert!(mode.eq_ignore_ascii_case("wal"));
    assert_eq!(bt, DEFAULT_BUSY_TIMEOUT_MS);

    let ro = TruthStore::open_read_only(&ok_path).unwrap();
    let ro_bt: i64 = ro
        .connection()
        .pragma_query_value(None, "busy_timeout", |r| r.get(0))
        .unwrap();
    assert_eq!(ro_bt, DEFAULT_BUSY_TIMEOUT_MS);
}

#[test]
fn m1_130_audit_late_switch_never_switches_wal_after_deadline() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("busy.db");
    let a = Connection::open(&path).unwrap();
    let b = Connection::open(&path).unwrap();
    b.pragma_update(None, "busy_timeout", DEFAULT_BUSY_TIMEOUT_MS)
        .unwrap();

    a.execute_batch("CREATE TABLE x(i); BEGIN EXCLUSIVE")
        .unwrap();

    let (tx, rx) = std::sync::mpsc::channel::<Instant>();
    let h = std::thread::spawn(move || {
        let t = rx.recv().unwrap();
        std::thread::sleep(Duration::from_millis(4_990));
        while t.elapsed() < Duration::from_micros(5_000_300) {}
        let released = t.elapsed();
        a.execute_batch("ROLLBACK").unwrap();
        released
    });

    let t = Instant::now();
    tx.send(t).unwrap();
    let res = ensure_wal_mode(&b);
    let _released = h.join().unwrap();

    let mode: String = b
        .pragma_query_value(None, "journal_mode", |r| r.get(0))
        .unwrap();
    let restored_bt: i64 = b
        .pragma_query_value(None, "busy_timeout", |r| r.get(0))
        .unwrap();
    assert!(res.is_err(), "expected deadline error, got {res:?}");
    assert!(
        !mode.eq_ignore_ascii_case("wal"),
        "WAL must NOT have been switched after deadline expired (mode={mode})"
    );
    assert_eq!(restored_bt, DEFAULT_BUSY_TIMEOUT_MS);
}

#[test]
fn r7_d_nonzero_offset_evidence_spans_and_refresh() {
    let mut store = TruthStore::open_in_memory().unwrap();
    insert_project(&store, "p1");

    let q1 = "记住，以后发布前必须运行全部测试。";
    let ev1_init = format!("前文说明。{q1}");
    let ev1_edit = format!("补充前文说明。{q1}附注。");
    insert_session_event(
        &store,
        &EventSeed {
            id: "ev-nz-1",
            dedupe_key: "ev-nz-1",
            provider: "claude_code",
            native_session_id: "sess-1",
            project_id: Some("p1"),
            role: TranscriptRole::User,
            author_kind: AuthorKind::Human,
            text: &ev1_init,
            quoted_spans: &[],
            occurred_at: Some(9_500),
        },
    );

    let mut req1 = base_project_req("p1", "NZ1", q1);
    req1.quote = Some(q1.into());
    let (_, vid1, _) = unwrap_written(store.remember(&req1, 10_000).unwrap());
    assert!(matches!(
        verify_match(&mut store, &vid1, "ev-nz-1", 10_010),
        VerifyEvidenceOutcome::Promoted { .. }
    ));
    let span1: (i64, i64) = store
        .connection()
        .query_row(
            "SELECT span_start, span_end FROM memory_evidence WHERE version_id = ?1 AND ord = 0",
            [vid1.as_str()],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!(span1, (5, 22));

    // Edit prefix from 5 chars to 7 chars -> recheck shifts stored span to (7, 24).
    store
        .connection()
        .execute(
            "UPDATE events SET text = ?1, content_hash = ?2 WHERE id = 'ev-nz-1'",
            params![ev1_edit, sha256_bytes(&ev1_edit)],
        )
        .unwrap();
    assert!(matches!(
        store.recheck_evidence(&vid1, 0, 10_020).unwrap(),
        RecheckEvidenceOutcome::RefreshedValid { .. }
    ));
    let span1_refreshed: (i64, i64) = store
        .connection()
        .query_row(
            "SELECT span_start, span_end FROM memory_evidence WHERE version_id = ?1 AND ord = 0",
            [vid1.as_str()],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!(span1_refreshed, (7, 24));

    // Repeated occurrence with 1st inside pasted span -> must store 2nd occurrence span (37, 70).
    let q2 = "Always verify migrations locally.";
    let ev2 = format!("背景。{q2} {q2}");
    insert_session_event(
        &store,
        &EventSeed {
            id: "ev-nz-2",
            dedupe_key: "ev-nz-2",
            provider: "claude_code",
            native_session_id: "sess-1",
            project_id: Some("p1"),
            role: TranscriptRole::User,
            author_kind: AuthorKind::Human,
            text: &ev2,
            quoted_spans: &[QuotedSpan::new(3, 36)],
            occurred_at: Some(9_500),
        },
    );
    let mut req2 = base_project_req("p1", "NZ2", q2);
    req2.quote = Some(q2.into());
    let (_, vid2, _) = unwrap_written(store.remember(&req2, 10_030).unwrap());
    assert!(matches!(
        verify_match(&mut store, &vid2, "ev-nz-2", 10_040),
        VerifyEvidenceOutcome::Promoted { .. }
    ));
    let span2: (i64, i64) = store
        .connection()
        .query_row(
            "SELECT span_start, span_end FROM memory_evidence WHERE version_id = ?1 AND ord = 0",
            [vid2.as_str()],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!(span2, (37, 70));
}

// ============================================================================
// M1-121: `handoff` evidence binds, refreshes, rebinds, and invalidates for
// both Agent and Human writes without ever promoting or leaking title/body.
// ============================================================================

fn assert_handoff_renders_metadata_only(
    store: &TruthStore,
    mid: &MemoryId,
    title: &str,
    body: &str,
    now_ms: i64,
) {
    let rendered = render_p1(store, now_ms);
    assert!(
        rendered.contains(mid.as_str()),
        "handoff metadata line missing id {}: {rendered}",
        mid.as_str()
    );
    assert!(
        !rendered.contains(title),
        "handoff leaked title {title:?} into bootstrap: {rendered}"
    );
    assert!(
        !rendered.contains(body),
        "handoff leaked body {body:?} into bootstrap: {rendered}"
    );
}

fn assert_handoff_effective(
    store: &TruthStore,
    mid: &MemoryId,
    vid: &VersionId,
    actor: WriteActor,
) {
    let (eff_vid, eff_basis): (Option<String>, Option<String>) = store
        .connection()
        .query_row(
            "SELECT effective_version_id, effective_basis FROM memories WHERE id = ?1",
            [mid.as_str()],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    match actor {
        WriteActor::Agent => {
            assert_eq!(eff_vid, None);
            assert_eq!(eff_basis, None);
        }
        WriteActor::Human => {
            assert_eq!(eff_vid.as_deref(), Some(vid.as_str()));
            assert_eq!(eff_basis.as_deref(), Some("human_approved"));
        }
    }
}

fn exercise_handoff_evidence_lifecycle(actor: WriteActor) {
    let mut store = setup_r5_store();
    let title = "SECRET_HANDOFF_TITLE_NEVER_INJECT";
    let body = VERBATIM_Q;

    let mut req = base_project_req("p1", title, body);
    req.actor = actor;
    req.lifecycle = Lifecycle::Handoff;
    req.quote = Some(VERBATIM_Q.into());
    req.git_branch = Some("feat/m1-121".into());
    let (mid, vid, _) = unwrap_written(store.remember(&req, 1_000).unwrap());
    assert_handoff_renders_metadata_only(&store, &mid, title, body, 1_020);

    // 1. First bind to E1 -> `matched` (never promoted to human_verbatim!).
    let bind_out = verify_match(&mut store, &vid, "ev-e1", 1_050);
    let expected_match_ok = match actor {
        WriteActor::Agent => matches!(bind_out, VerifyEvidenceOutcome::MatchedNotPromoted { .. }),
        WriteActor::Human => matches!(
            bind_out,
            VerifyEvidenceOutcome::MatchedNotProposedHead { .. }
        ),
    };
    assert!(expected_match_ok, "unexpected bind outcome: {bind_out:?}");
    assert_eq!(
        evidence_state_and_event(&store, &vid),
        ("matched".into(), Some("ev-e1".into()))
    );
    assert_handoff_effective(&store, &mid, &vid, actor);
    assert_handoff_renders_metadata_only(&store, &mid, title, body, 1_060);

    // 2. Harmless edit on E1 + recheck -> refreshes stamp & span in place.
    let edited = format!("{VERBATIM_Q} Extra handoff note.");
    store
        .connection()
        .execute(
            "UPDATE events SET text = ?1, content_hash = ?2 WHERE id = 'ev-e1'",
            params![edited, sha256_bytes(&edited)],
        )
        .unwrap();
    assert!(matches!(
        store.recheck_evidence(&vid, 0, 1_100).unwrap(),
        RecheckEvidenceOutcome::RefreshedValid { .. }
    ));
    assert_eq!(
        evidence_state_and_event(&store, &vid),
        ("matched".into(), Some("ev-e1".into()))
    );
    assert_handoff_renders_metadata_only(&store, &mid, title, body, 1_110);

    // 3. E1 drifts -> rebind to E2.
    store
        .connection()
        .execute(
            "UPDATE events SET author_kind = 'agent' WHERE id = 'ev-e1'",
            [],
        )
        .unwrap();
    let rebind_out = verify_match(&mut store, &vid, "ev-e2", 1_150);
    let expected_rebind_ok = match actor {
        WriteActor::Agent => matches!(rebind_out, VerifyEvidenceOutcome::MatchedNotPromoted { .. }),
        WriteActor::Human => matches!(
            rebind_out,
            VerifyEvidenceOutcome::MatchedNotProposedHead { .. }
        ),
    };
    assert!(
        expected_rebind_ok,
        "unexpected rebind outcome: {rebind_out:?}"
    );
    assert_eq!(
        evidence_state_and_event(&store, &vid),
        ("matched".into(), Some("ev-e2".into()))
    );
    assert_handoff_renders_metadata_only(&store, &mid, title, body, 1_160);

    // 4. E2 drifts -> recheck marks `stale` (Human enters stale review; Agent marks stale).
    store
        .connection()
        .execute(
            "UPDATE events SET author_kind = 'agent' WHERE id = 'ev-e2'",
            [],
        )
        .unwrap();
    let inv_out = store.recheck_evidence(&vid, 0, 1_200).unwrap();
    match actor {
        WriteActor::Agent => assert!(matches!(
            inv_out,
            RecheckEvidenceOutcome::MarkedStale { .. }
        )),
        WriteActor::Human => {
            assert!(matches!(
                inv_out,
                RecheckEvidenceOutcome::MarkedStaleNeedsReview { .. }
            ));
            let reviews = store
                .list_pending_reviews(&PendingReviewFilter::default())
                .unwrap();
            assert!(
                reviews
                    .iter()
                    .any(|r| r.memory_id == mid && r.effective_evidence_stale)
            );
        }
    }
    assert_eq!(
        evidence_state_and_event(&store, &vid),
        ("stale".into(), Some("ev-e2".into()))
    );
    assert_handoff_renders_metadata_only(&store, &mid, title, body, 1_210);
}

#[test]
fn m1_121_handoff_evidence_bind_refresh_rebind_invalidate_agent_and_human() {
    exercise_handoff_evidence_lifecycle(WriteActor::Agent);
    exercise_handoff_evidence_lifecycle(WriteActor::Human);
}

// ============================================================================
// B1: 4 mutation-killing tests covering R1, R2, R4, R6 from `m1-review-5.md` §4
// ============================================================================

#[test]
fn r5_b1_idempotency_hash_includes_supersede_expected_target_version() {
    let mut store = setup_r5_store();
    let (ma, va, _) = unwrap_written(
        store
            .remember(&base_project_req("p1", "Target A", "Body A"), 1_000)
            .unwrap(),
    );
    approve_head(&mut store, &ma, &va, 1_050);

    let mut req = base_project_req("p1", "Human B", "Body B");
    req.actor = WriteActor::Human;
    req.idempotency_key = Some("idem-sup-target-ver".into());
    req.supersedes_memory_id = Some(ma);
    req.supersede_decision = Some(SupersedeDecision::Apply {
        expected_target_effective_version: Some(va.clone()),
    });
    let (mb, vb, _) = unwrap_written(store.remember(&req, 1_100).unwrap());

    // Replaying with the EXACT same expected_target_effective_version -> IdempotentReplay.
    match store.remember(&req, 1_110).unwrap() {
        RememberOutcome::IdempotentReplay(state) => {
            assert_eq!(state.memory_id, mb);
            assert_eq!(state.version_id, vb);
        }
        other => panic!("expected IdempotentReplay, got {other:?}"),
    }

    // Changing ONLY `expected_target_effective_version` (to another version OR to None)
    // MUST return `IdempotencyMismatch` with zero writes!
    for alt_expected in [Some(VersionId::from_raw("different-target-ver")), None] {
        let mut req_diff = req.clone();
        req_diff.supersede_decision = Some(SupersedeDecision::Apply {
            expected_target_effective_version: alt_expected,
        });
        let before = capture_state(&store);
        assert_eq!(
            store.remember(&req_diff, 1_120).unwrap(),
            RememberOutcome::IdempotencyMismatch
        );
        assert_zero_writes(&store, &before);
    }
}

#[test]
fn r5_b1_human_direct_write_apply_none_rejected_when_target_has_effective() {
    let mut store = setup_r5_store();
    let (ma, va, _) = unwrap_written(
        store
            .remember(&base_project_req("p1", "Target A", "Body A"), 1_000)
            .unwrap(),
    );
    approve_head(&mut store, &ma, &va, 1_050);

    let mut req = base_project_req("p1", "Human B", "Body B");
    req.actor = WriteActor::Human;
    req.supersedes_memory_id = Some(ma.clone());
    req.supersede_decision = Some(SupersedeDecision::Apply {
        expected_target_effective_version: None,
    });

    let before = capture_state(&store);
    match store.remember(&req, 1_100).unwrap() {
        RememberOutcome::SupersedeTargetChanged(snap) => {
            assert_eq!(snap.memory_id, ma);
            assert_eq!(snap.effective_version_id, Some(va));
        }
        other => panic!("expected SupersedeTargetChanged for Apply(None), got {other:?}"),
    }
    assert_zero_writes(&store, &before);

    // Control: when target has NO effective version (`effective_version_id == None`),
    // `Apply(None)` succeeds immediately.
    let (mc, _, _) = unwrap_written(
        store
            .remember(&base_project_req("p1", "Target C", "Body C"), 1_150)
            .unwrap(),
    );
    let mut req_c = base_project_req("p1", "Human D", "Body D");
    req_c.actor = WriteActor::Human;
    req_c.supersedes_memory_id = Some(mc);
    req_c.supersede_decision = Some(SupersedeDecision::Apply {
        expected_target_effective_version: None,
    });
    assert!(matches!(
        store.remember(&req_c, 1_200).unwrap(),
        RememberOutcome::Written {
            supersede_applied: true,
            ..
        }
    ));
}

#[test]
fn r5_b1_recheck_refresh_never_promotes_dismissed_head() {
    let mut store = setup_r5_store();
    // Start with E1 marked pasted so v1 binds (`matched`) but stays `proposed`.
    let pasted = serde_json::to_string(&[QuotedSpan::new(0, VERBATIM_Q.chars().count())]).unwrap();
    store
        .connection()
        .execute(
            "UPDATE events SET quoted_spans = ?1 WHERE id = 'ev-e1'",
            params![pasted],
        )
        .unwrap();

    let mut req = base_project_req("p1", "Rule", VERBATIM_Q);
    req.quote = Some(VERBATIM_Q.into());
    let (mid, vid, _) = unwrap_written(store.remember(&req, 1_000).unwrap());
    assert!(matches!(
        verify_match(&mut store, &vid, "ev-e1", 1_050),
        VerifyEvidenceOutcome::MatchedNotPromoted { .. }
    ));

    // Human dismisses v1 (`head_state = dismissed`, `effective = None`).
    assert!(matches!(
        store
            .dismiss(&mid, &vid, Some("not wanted"), 1_100)
            .unwrap(),
        DismissOutcome::Dismissed { .. }
    ));

    // Re-parse clears `quoted_spans` so E1 now satisfies §3.1 (`StampChangedStillValid`).
    store
        .connection()
        .execute(
            "UPDATE events SET quoted_spans = '[]' WHERE id = 'ev-e1'",
            [],
        )
        .unwrap();

    // Recheck refreshes the evidence stamp/span, MUST NOT promote the dismissed head!
    assert!(matches!(
        store.recheck_evidence(&vid, 0, 1_150).unwrap(),
        RecheckEvidenceOutcome::RefreshedValid { .. }
    ));
    let (head_state, eff): (String, Option<String>) = store
        .connection()
        .query_row(
            "SELECT head_state, effective_version_id FROM memories WHERE id = ?1",
            [mid.as_str()],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!(head_state, "dismissed");
    assert_eq!(eff, None);
    assert!(!render_p1(&store, 1_200).contains(VERBATIM_Q));
}

#[test]
fn r5_b1_render_time_window_exact_inclusive_both_endpoints() {
    let mut store = TruthStore::open_in_memory().unwrap();
    insert_project(&store, "p1");

    // Independent literal bounds (§3.9: [recorded_at - 86_400_000, recorded_at + 120_000]).
    let recorded_at: i64 = 100_000_000;
    let lower = recorded_at - 86_400_000;
    let upper = recorded_at + 120_000;

    insert_session_event(
        &store,
        &EventSeed {
            id: "ev-win",
            dedupe_key: "dk-win",
            provider: "claude_code",
            native_session_id: "sess-1",
            project_id: Some("p1"),
            role: TranscriptRole::User,
            author_kind: AuthorKind::Human,
            text: VERBATIM_Q,
            quoted_spans: &[],
            occurred_at: Some(recorded_at),
        },
    );

    let mut req = base_project_req("p1", "Window Rule", VERBATIM_Q);
    req.quote = Some(VERBATIM_Q.into());
    let (_, vid, _) = unwrap_written(store.remember(&req, recorded_at).unwrap());
    assert!(matches!(
        verify_match(&mut store, &vid, "ev-win", recorded_at + 10),
        VerifyEvidenceOutcome::Promoted { .. }
    ));

    // Exact left endpoint (`lower`) inclusive -> renders; `lower - 1` -> skipped.
    store
        .connection()
        .execute(
            "UPDATE events SET occurred_at = ?1 WHERE id = 'ev-win'",
            params![lower],
        )
        .unwrap();
    assert!(
        render_p1(&store, recorded_at + 20).contains(VERBATIM_Q),
        "exact left boundary occurred_at == recorded_at - 24h must render"
    );

    store
        .connection()
        .execute(
            "UPDATE events SET occurred_at = ?1 WHERE id = 'ev-win'",
            params![lower - 1],
        )
        .unwrap();
    assert!(
        !render_p1(&store, recorded_at + 20).contains(VERBATIM_Q),
        "occurred_at == recorded_at - 24h - 1ms must be excluded"
    );

    // Exact right endpoint (`upper`) inclusive -> renders; `upper + 1` -> skipped.
    store
        .connection()
        .execute(
            "UPDATE events SET occurred_at = ?1 WHERE id = 'ev-win'",
            params![upper],
        )
        .unwrap();
    assert!(
        render_p1(&store, recorded_at + 20).contains(VERBATIM_Q),
        "exact right boundary occurred_at == recorded_at + 2min must render"
    );

    store
        .connection()
        .execute(
            "UPDATE events SET occurred_at = ?1 WHERE id = 'ev-win'",
            params![upper + 1],
        )
        .unwrap();
    assert!(
        !render_p1(&store, recorded_at + 20).contains(VERBATIM_Q),
        "occurred_at == recorded_at + 2min + 1ms must be excluded"
    );
}

// ============================================================================
// B4: Formal table-driven 70-case (2 × 5 × 7) binding-state × input matrix
// ============================================================================

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MatrixBasis {
    Verbatim,
    Approved,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MatrixState {
    NeverBound,
    StillValid,
    StampChangedStillValid,
    Invalidated,
    AlreadyInvalidated,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MatrixInput {
    Recheck,
    SameEvent,
    OtherValidEvent,
    InvalidSourceEvent,
    MissingEvent,
    Ambiguous,
    Unmatched,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ExpectedMatrixOutcome {
    RecheckStillValid,
    RecheckNoChange(SourceState),
    RecheckRefreshedValid,
    RecheckRevokedVerbatim,
    RecheckMarkedStaleNeedsReview,
    VerifyAlreadyMatchedValid,
    VerifyRefreshedValid,
    VerifyPromoted,
    VerifyMatchedNotProposedHead,
    VerifyEventNotFound,
    VerifySourceMismatch(SourceMismatchReason),
    VerifyRecordedNonMatch(SourceState),
    VerifyRevokedNonMatch(SourceState),
    VerifyRevokedSourceMismatch(SourceMismatchReason),
    VerifyMarkedStaleNeedsReview(SourceMismatchReason),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ReviewExpect {
    None,
    PendingApproval,
    StaleEvidence,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WriteExpect {
    ZeroWrites,
    Wrote,
}

#[derive(Debug, Clone, Copy)]
struct MatrixExpectation {
    outcome: ExpectedMatrixOutcome,
    effective_basis: Option<EffectiveBasis>,
    is_pinned: bool,
    event_id: Option<&'static str>,
    source_state: SourceState,
    review: ReviewExpect,
    renders_in_bootstrap: bool,
    writes: WriteExpect,
}

impl MatrixExpectation {
    const fn mk(
        outcome: ExpectedMatrixOutcome,
        effective_basis: Option<EffectiveBasis>,
        is_pinned: bool,
        event_id: Option<&'static str>,
        source_state: SourceState,
        review: ReviewExpect,
        writes: WriteExpect,
    ) -> Self {
        Self {
            outcome,
            effective_basis,
            is_pinned,
            event_id,
            source_state,
            review,
            renders_in_bootstrap: effective_basis.is_some(),
            writes,
        }
    }
}

const ALL_BASES: [MatrixBasis; 2] = [MatrixBasis::Verbatim, MatrixBasis::Approved];
const ALL_STATES: [MatrixState; 5] = [
    MatrixState::NeverBound,
    MatrixState::StillValid,
    MatrixState::StampChangedStillValid,
    MatrixState::Invalidated,
    MatrixState::AlreadyInvalidated,
];
const ALL_INPUTS: [MatrixInput; 7] = [
    MatrixInput::Recheck,
    MatrixInput::SameEvent,
    MatrixInput::OtherValidEvent,
    MatrixInput::InvalidSourceEvent,
    MatrixInput::MissingEvent,
    MatrixInput::Ambiguous,
    MatrixInput::Unmatched,
];

fn setup_matrix_fixture(
    basis: MatrixBasis,
    state: MatrixState,
) -> (TruthStore, MemoryId, VersionId) {
    let mut store = setup_r5_store();
    let title = match basis {
        MatrixBasis::Verbatim => "MATRIX_VERBATIM_TITLE_HIDDEN",
        MatrixBasis::Approved => "MATRIX_APPROVED_TITLE_VISIBLE",
    };
    let mut req = base_project_req("p1", title, VERBATIM_Q);
    req.quote = Some(VERBATIM_Q.into());
    let (mid, vid, _) = unwrap_written(store.remember(&req, 1_000).unwrap());

    match (basis, state) {
        (MatrixBasis::Verbatim, MatrixState::NeverBound) => {}
        (MatrixBasis::Approved, MatrixState::NeverBound) => {
            approve_head(&mut store, &mid, &vid, 1_050);
            assert!(matches!(
                store.pin(&mid, Some("pin"), 1_060).unwrap(),
                PinOutcome::Pinned { .. }
            ));
        }
        (basis, st) => {
            assert!(matches!(
                verify_match(&mut store, &vid, "ev-e1", 1_050),
                VerifyEvidenceOutcome::Promoted { .. }
            ));
            if basis == MatrixBasis::Approved {
                approve_head(&mut store, &mid, &vid, 1_060);
            }
            assert!(matches!(
                store.pin(&mid, Some("pin"), 1_070).unwrap(),
                PinOutcome::Pinned { .. }
            ));
            match st {
                MatrixState::StillValid => {}
                MatrixState::StampChangedStillValid => {
                    let edited = format!("{VERBATIM_Q} Extra context.");
                    store
                        .connection()
                        .execute(
                            "UPDATE events SET text = ?1, content_hash = ?2 WHERE id = 'ev-e1'",
                            params![edited, sha256_bytes(&edited)],
                        )
                        .unwrap();
                }
                MatrixState::Invalidated => {
                    store
                        .connection()
                        .execute(
                            "UPDATE events SET author_kind = 'agent' WHERE id = 'ev-e1'",
                            [],
                        )
                        .unwrap();
                }
                MatrixState::AlreadyInvalidated => {
                    store
                        .connection()
                        .execute(
                            "UPDATE events SET author_kind = 'agent' WHERE id = 'ev-e1'",
                            [],
                        )
                        .unwrap();
                    let _ = store.recheck_evidence(&vid, 0, 1_080).unwrap();
                    if basis == MatrixBasis::Approved {
                        approve_head(&mut store, &mid, &vid, 1_090);
                    }
                }
                MatrixState::NeverBound => unreachable!(),
            }
        }
    }

    (store, mid, vid)
}

const fn expected_verbatim_never_bound(input: MatrixInput) -> MatrixExpectation {
    use ExpectedMatrixOutcome as O;
    use MatrixInput as I;
    use ReviewExpect as R;
    use SourceMismatchReason as M;
    use SourceState as SS;
    use WriteExpect as W;

    let vb = Some(EffectiveBasis::HumanVerbatim);
    let (out, eff, eid, ss, rev, w) = match input {
        I::Recheck => (
            O::RecheckNoChange(SS::Pending),
            None,
            None,
            SS::Pending,
            R::PendingApproval,
            W::ZeroWrites,
        ),
        I::SameEvent => (
            O::VerifyPromoted,
            vb,
            Some("ev-e1"),
            SS::Matched,
            R::None,
            W::Wrote,
        ),
        I::OtherValidEvent => (
            O::VerifyPromoted,
            vb,
            Some("ev-e2"),
            SS::Matched,
            R::None,
            W::Wrote,
        ),
        I::InvalidSourceEvent => (
            O::VerifySourceMismatch(M::NotHumanAuthor),
            None,
            None,
            SS::Pending,
            R::PendingApproval,
            W::ZeroWrites,
        ),
        I::MissingEvent => (
            O::VerifyEventNotFound,
            None,
            None,
            SS::Pending,
            R::PendingApproval,
            W::ZeroWrites,
        ),
        I::Ambiguous => (
            O::VerifyRecordedNonMatch(SS::Ambiguous),
            None,
            None,
            SS::Ambiguous,
            R::PendingApproval,
            W::Wrote,
        ),
        I::Unmatched => (
            O::VerifyRecordedNonMatch(SS::Unmatched),
            None,
            None,
            SS::Unmatched,
            R::PendingApproval,
            W::Wrote,
        ),
    };
    MatrixExpectation::mk(out, eff, false, eid, ss, rev, w)
}

const fn expected_verbatim_invalid_or_stale(
    already_invalidated: bool,
    input: MatrixInput,
) -> MatrixExpectation {
    use ExpectedMatrixOutcome as O;
    use MatrixInput as I;
    use ReviewExpect as R;
    use SourceMismatchReason as M;
    use SourceState as SS;
    use WriteExpect as W;

    let vb = Some(EffectiveBasis::HumanVerbatim);
    if matches!(input, I::OtherValidEvent) {
        return if already_invalidated {
            MatrixExpectation::mk(
                O::VerifyPromoted,
                vb,
                false,
                Some("ev-e2"),
                SS::Matched,
                R::None,
                W::Wrote,
            )
        } else {
            MatrixExpectation::mk(
                O::VerifyRefreshedValid,
                vb,
                true,
                Some("ev-e2"),
                SS::Matched,
                R::None,
                W::Wrote,
            )
        };
    }
    let (out, ss, w) = if already_invalidated {
        match input {
            I::Recheck => (O::RecheckNoChange(SS::Stale), SS::Stale, W::ZeroWrites),
            I::SameEvent | I::InvalidSourceEvent => (
                O::VerifySourceMismatch(M::NotHumanAuthor),
                SS::Stale,
                W::ZeroWrites,
            ),
            I::MissingEvent => (O::VerifyEventNotFound, SS::Stale, W::ZeroWrites),
            I::Ambiguous => (
                O::VerifyRecordedNonMatch(SS::Ambiguous),
                SS::Ambiguous,
                W::Wrote,
            ),
            I::Unmatched => (
                O::VerifyRecordedNonMatch(SS::Unmatched),
                SS::Unmatched,
                W::Wrote,
            ),
            I::OtherValidEvent => unreachable!(),
        }
    } else {
        match input {
            I::Recheck => (O::RecheckRevokedVerbatim, SS::Stale, W::Wrote),
            I::SameEvent | I::InvalidSourceEvent => (
                O::VerifyRevokedSourceMismatch(M::NotHumanAuthor),
                SS::Stale,
                W::Wrote,
            ),
            I::MissingEvent => (
                O::VerifyRevokedSourceMismatch(M::QuoteNotFoundInEvent),
                SS::Stale,
                W::Wrote,
            ),
            I::Ambiguous => (
                O::VerifyRevokedNonMatch(SS::Ambiguous),
                SS::Ambiguous,
                W::Wrote,
            ),
            I::Unmatched => (
                O::VerifyRevokedNonMatch(SS::Unmatched),
                SS::Unmatched,
                W::Wrote,
            ),
            I::OtherValidEvent => unreachable!(),
        }
    };
    MatrixExpectation::mk(out, None, false, Some("ev-e1"), ss, R::PendingApproval, w)
}

const fn expected_verbatim_case(state: MatrixState, input: MatrixInput) -> MatrixExpectation {
    use ExpectedMatrixOutcome as O;
    use MatrixInput as I;
    use MatrixState as S;
    use ReviewExpect as R;
    use SourceState as SS;
    use WriteExpect as W;

    let vb = Some(EffectiveBasis::HumanVerbatim);
    match state {
        S::NeverBound => expected_verbatim_never_bound(input),
        S::StillValid => MatrixExpectation::mk(
            if matches!(input, I::Recheck) {
                O::RecheckStillValid
            } else {
                O::VerifyAlreadyMatchedValid
            },
            vb,
            true,
            Some("ev-e1"),
            SS::Matched,
            R::None,
            W::ZeroWrites,
        ),
        S::StampChangedStillValid => MatrixExpectation::mk(
            if matches!(input, I::Recheck) {
                O::RecheckRefreshedValid
            } else {
                O::VerifyRefreshedValid
            },
            vb,
            true,
            Some("ev-e1"),
            SS::Matched,
            R::None,
            W::Wrote,
        ),
        S::Invalidated => expected_verbatim_invalid_or_stale(false, input),
        S::AlreadyInvalidated => expected_verbatim_invalid_or_stale(true, input),
    }
}

const fn expected_approved_unbound_or_stale(
    already_invalidated: bool,
    input: MatrixInput,
) -> MatrixExpectation {
    use ExpectedMatrixOutcome as O;
    use MatrixInput as I;
    use ReviewExpect as R;
    use SourceMismatchReason as M;
    use SourceState as SS;
    use WriteExpect as W;

    let ap = Some(EffectiveBasis::HumanApproved);
    let base_ss = if already_invalidated {
        SS::Stale
    } else {
        SS::Pending
    };
    let base_eid = if already_invalidated {
        Some("ev-e1")
    } else {
        None
    };
    let (out, eid, ss, w) = match input {
        I::Recheck => (
            O::RecheckNoChange(base_ss),
            base_eid,
            base_ss,
            W::ZeroWrites,
        ),
        I::SameEvent if !already_invalidated => (
            O::VerifyMatchedNotProposedHead,
            Some("ev-e1"),
            SS::Matched,
            W::Wrote,
        ),
        I::SameEvent | I::InvalidSourceEvent => (
            O::VerifySourceMismatch(M::NotHumanAuthor),
            base_eid,
            base_ss,
            W::ZeroWrites,
        ),
        I::OtherValidEvent => (
            O::VerifyMatchedNotProposedHead,
            Some("ev-e2"),
            SS::Matched,
            W::Wrote,
        ),
        I::MissingEvent => (O::VerifyEventNotFound, base_eid, base_ss, W::ZeroWrites),
        I::Ambiguous => (
            O::VerifyRecordedNonMatch(SS::Ambiguous),
            base_eid,
            SS::Ambiguous,
            W::Wrote,
        ),
        I::Unmatched => (
            O::VerifyRecordedNonMatch(SS::Unmatched),
            base_eid,
            SS::Unmatched,
            W::Wrote,
        ),
    };
    MatrixExpectation::mk(out, ap, true, eid, ss, R::None, w)
}

const fn expected_approved_case(state: MatrixState, input: MatrixInput) -> MatrixExpectation {
    use ExpectedMatrixOutcome as O;
    use MatrixInput as I;
    use MatrixState as S;
    use ReviewExpect as R;
    use SourceMismatchReason as M;
    use SourceState as SS;
    use WriteExpect as W;

    let ap = Some(EffectiveBasis::HumanApproved);
    match state {
        S::NeverBound => expected_approved_unbound_or_stale(false, input),
        S::StillValid => MatrixExpectation::mk(
            if matches!(input, I::Recheck) {
                O::RecheckStillValid
            } else {
                O::VerifyAlreadyMatchedValid
            },
            ap,
            true,
            Some("ev-e1"),
            SS::Matched,
            R::None,
            W::ZeroWrites,
        ),
        S::StampChangedStillValid => MatrixExpectation::mk(
            if matches!(input, I::Recheck) {
                O::RecheckRefreshedValid
            } else {
                O::VerifyMatchedNotProposedHead
            },
            ap,
            true,
            Some("ev-e1"),
            SS::Matched,
            R::None,
            W::Wrote,
        ),
        S::Invalidated => {
            if matches!(input, I::OtherValidEvent) {
                return MatrixExpectation::mk(
                    O::VerifyMatchedNotProposedHead,
                    ap,
                    true,
                    Some("ev-e2"),
                    SS::Matched,
                    R::None,
                    W::Wrote,
                );
            }
            let (out, ss) = match input {
                I::Recheck => (O::RecheckMarkedStaleNeedsReview, SS::Stale),
                I::SameEvent | I::InvalidSourceEvent => (
                    O::VerifyMarkedStaleNeedsReview(M::NotHumanAuthor),
                    SS::Stale,
                ),
                I::MissingEvent => (
                    O::VerifyMarkedStaleNeedsReview(M::QuoteNotFoundInEvent),
                    SS::Stale,
                ),
                I::Ambiguous => (O::VerifyRecordedNonMatch(SS::Ambiguous), SS::Ambiguous),
                I::Unmatched => (O::VerifyRecordedNonMatch(SS::Unmatched), SS::Unmatched),
                I::OtherValidEvent => unreachable!(),
            };
            MatrixExpectation::mk(out, ap, true, Some("ev-e1"), ss, R::StaleEvidence, W::Wrote)
        }
        S::AlreadyInvalidated => expected_approved_unbound_or_stale(true, input),
    }
}

fn classify_recheck(out: &RecheckEvidenceOutcome) -> (ExpectedMatrixOutcome, Option<i64>) {
    match out {
        RecheckEvidenceOutcome::StillValid { .. } => {
            (ExpectedMatrixOutcome::RecheckStillValid, None)
        }
        RecheckEvidenceOutcome::NoChange { source_state, .. } => {
            (ExpectedMatrixOutcome::RecheckNoChange(*source_state), None)
        }
        RecheckEvidenceOutcome::RefreshedValid { commit_seq, .. } => (
            ExpectedMatrixOutcome::RecheckRefreshedValid,
            Some(*commit_seq),
        ),
        RecheckEvidenceOutcome::RevokedVerbatim { commit_seq, .. } => (
            ExpectedMatrixOutcome::RecheckRevokedVerbatim,
            Some(*commit_seq),
        ),
        RecheckEvidenceOutcome::MarkedStaleNeedsReview { commit_seq, .. } => (
            ExpectedMatrixOutcome::RecheckMarkedStaleNeedsReview,
            Some(*commit_seq),
        ),
        other => panic!("unexpected RecheckEvidenceOutcome in matrix: {other:?}"),
    }
}

fn classify_verify(out: &VerifyEvidenceOutcome) -> (ExpectedMatrixOutcome, Option<i64>) {
    match out {
        VerifyEvidenceOutcome::AlreadyMatchedValid { .. } => {
            (ExpectedMatrixOutcome::VerifyAlreadyMatchedValid, None)
        }
        VerifyEvidenceOutcome::RefreshedValid { commit_seq, .. } => (
            ExpectedMatrixOutcome::VerifyRefreshedValid,
            Some(*commit_seq),
        ),
        VerifyEvidenceOutcome::Promoted { commit_seq, .. } => {
            (ExpectedMatrixOutcome::VerifyPromoted, Some(*commit_seq))
        }
        VerifyEvidenceOutcome::MatchedNotProposedHead { commit_seq, .. } => (
            ExpectedMatrixOutcome::VerifyMatchedNotProposedHead,
            Some(*commit_seq),
        ),
        VerifyEvidenceOutcome::EventNotFound => (ExpectedMatrixOutcome::VerifyEventNotFound, None),
        VerifyEvidenceOutcome::SourceMismatch(r) => {
            (ExpectedMatrixOutcome::VerifySourceMismatch(*r), None)
        }
        VerifyEvidenceOutcome::RecordedNonMatch {
            source_state,
            commit_seq,
            ..
        } => (
            ExpectedMatrixOutcome::VerifyRecordedNonMatch(*source_state),
            Some(*commit_seq),
        ),
        VerifyEvidenceOutcome::RevokedNonMatch {
            source_state,
            commit_seq,
            ..
        } => (
            ExpectedMatrixOutcome::VerifyRevokedNonMatch(*source_state),
            Some(*commit_seq),
        ),
        VerifyEvidenceOutcome::RevokedSourceMismatch {
            reason, commit_seq, ..
        } => (
            ExpectedMatrixOutcome::VerifyRevokedSourceMismatch(*reason),
            Some(*commit_seq),
        ),
        VerifyEvidenceOutcome::MarkedStaleNeedsReview {
            reason, commit_seq, ..
        } => (
            ExpectedMatrixOutcome::VerifyMarkedStaleNeedsReview(*reason),
            Some(*commit_seq),
        ),
        other => panic!("unexpected VerifyEvidenceOutcome in matrix: {other:?}"),
    }
}

fn change_log_summary(store: &TruthStore) -> (i64, i64) {
    store
        .connection()
        .query_row(
            "SELECT COUNT(*), COALESCE(MAX(seq), 0) FROM change_log",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap()
}

fn assert_matrix_write_and_change_log(
    store: &TruthStore,
    mid: &MemoryId,
    before: &(super::DbSnapshot, i64),
    before_cl: (i64, i64),
    returned_commit_seq: Option<i64>,
    writes: WriteExpect,
    ctx: &str,
) {
    if writes == WriteExpect::ZeroWrites {
        assert_eq!(returned_commit_seq, None, "{ctx}: expected no commit_seq");
        assert_zero_writes(store, before);
        return;
    }
    assert!(
        super::total_changes(store) > before.1,
        "{ctx}: expected write"
    );
    let (after_cl_count, after_cl_max_seq) = change_log_summary(store);
    assert_eq!(
        after_cl_count,
        before_cl.0 + 1,
        "{ctx}: expected exactly one new change_log entry"
    );
    assert!(
        after_cl_max_seq > before_cl.1,
        "{ctx}: expected strictly increasing change_log seq"
    );
    assert_eq!(
        returned_commit_seq,
        Some(after_cl_max_seq),
        "{ctx}: returned commit_seq must match newly inserted change_log.seq"
    );
    let (entity, entity_id, op): (String, String, String) = store
        .connection()
        .query_row(
            "SELECT entity, entity_id, op FROM change_log WHERE seq = ?1",
            [after_cl_max_seq],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .unwrap();
    assert_eq!(
        (entity.as_str(), entity_id.as_str(), op.as_str()),
        ("memory", mid.as_str(), "upsert"),
        "{ctx}: unexpected change_log row payload"
    );
}

fn dispatch_matrix_input(
    store: &mut TruthStore,
    vid: &VersionId,
    input: MatrixInput,
) -> (ExpectedMatrixOutcome, Option<i64>) {
    match input {
        MatrixInput::Recheck => classify_recheck(&store.recheck_evidence(vid, 0, 1_200).unwrap()),
        MatrixInput::SameEvent => classify_verify(&verify_match(store, vid, "ev-e1", 1_200)),
        MatrixInput::OtherValidEvent => classify_verify(&verify_match(store, vid, "ev-e2", 1_200)),
        MatrixInput::InvalidSourceEvent => {
            classify_verify(&verify_match(store, vid, "ev-agent", 1_200))
        }
        MatrixInput::MissingEvent => {
            classify_verify(&verify_match(store, vid, "ev-missing", 1_200))
        }
        MatrixInput::Ambiguous | MatrixInput::Unmatched => {
            let outcome = if input == MatrixInput::Ambiguous {
                EvidenceMatchInput::Ambiguous
            } else {
                EvidenceMatchInput::Unmatched
            };
            classify_verify(
                &store
                    .apply_evidence_verification(
                        &ApplyEvidenceVerificationRequest {
                            version_id: vid.clone(),
                            ord: 0,
                            outcome,
                        },
                        1_200,
                    )
                    .unwrap(),
            )
        }
    }
}

fn run_single_matrix_case(
    basis: MatrixBasis,
    state: MatrixState,
    input: MatrixInput,
    exp: MatrixExpectation,
) {
    let (mut store, mid, vid) = setup_matrix_fixture(basis, state);
    let before = capture_state(&store);
    let before_cl = change_log_summary(&store);
    let ctx = format!("{basis:?} × {state:?} × {input:?}");

    let (actual_outcome, returned_commit_seq) = dispatch_matrix_input(&mut store, &vid, input);
    assert_eq!(actual_outcome, exp.outcome, "{ctx}: outcome mismatch");
    assert_matrix_write_and_change_log(
        &store,
        &mid,
        &before,
        before_cl,
        returned_commit_seq,
        exp.writes,
        &ctx,
    );

    let (eff_vid, eff_basis, pinned_at): (Option<String>, Option<String>, Option<i64>) = store
        .connection()
        .query_row(
            "SELECT effective_version_id, effective_basis, pinned_at FROM memories WHERE id = ?1",
            [mid.as_str()],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .unwrap();
    let expected_eff = exp.effective_basis.map(|_| vid.as_str().to_string());
    assert_eq!(eff_vid, expected_eff, "{ctx}: effective_version_id");
    assert_eq!(
        eff_basis.as_deref(),
        exp.effective_basis.map(EffectiveBasis::as_str),
        "{ctx}: effective_basis"
    );
    assert_eq!(pinned_at.is_some(), exp.is_pinned, "{ctx}: pinned_at");

    let (ev_state, ev_eid) = evidence_state_and_event(&store, &vid);
    assert_eq!(ev_state, exp.source_state.as_str(), "{ctx}: source_state");
    assert_eq!(ev_eid.as_deref(), exp.event_id, "{ctx}: event_id");

    let reviews = store
        .list_pending_reviews(&PendingReviewFilter::default())
        .unwrap();
    let rev_item = reviews.iter().find(|r| r.memory_id == mid);
    assert_eq!(
        rev_item.is_some(),
        exp.review != ReviewExpect::None,
        "{ctx}: in_pending_reviews"
    );
    assert_eq!(
        rev_item.is_some_and(|r| r.effective_evidence_stale),
        exp.review == ReviewExpect::StaleEvidence,
        "{ctx}: effective_evidence_stale"
    );

    let rendered = render_p1(&store, 1_250);
    assert_eq!(
        rendered.contains(VERBATIM_Q),
        exp.renders_in_bootstrap,
        "{ctx}: bootstrap render presence mismatch: {rendered:?}"
    );
    if exp.renders_in_bootstrap {
        match basis {
            MatrixBasis::Verbatim => assert!(!rendered.contains("MATRIX_VERBATIM_TITLE_HIDDEN")),
            MatrixBasis::Approved => assert!(rendered.contains("MATRIX_APPROVED_TITLE_VISIBLE")),
        }
    }
    let _ = HeadState::Active;
}

#[test]
fn r5_b4_evidence_binding_70_case_matrix() {
    let mut executed: usize = 0;
    for basis in ALL_BASES {
        for state in ALL_STATES {
            for input in ALL_INPUTS {
                let exp = match basis {
                    MatrixBasis::Verbatim => expected_verbatim_case(state, input),
                    MatrixBasis::Approved => expected_approved_case(state, input),
                };
                run_single_matrix_case(basis, state, input, exp);
                executed += 1;
            }
        }
    }
    assert_eq!(executed, 70);
}

#[test]
fn m1_172_busy_timeout_explicit_restore_and_drop_second_chance_preserves_wal_error() {
    use std::cell::RefCell;

    use crate::StoreError;
    use crate::truth::{DEFAULT_BUSY_TIMEOUT_MS, with_suspended_busy_timeout};

    // Helper running `with_suspended_busy_timeout` with injectable timeout setter outcomes
    // (avoids adding any new Cargo feature like `rusqlite/hooks` solely for tests).
    let run_case = |work_res: Result<(), StoreError>, restore_fail_count: usize| {
        let log = RefCell::new(Vec::<i64>::new());
        let current_timeout = RefCell::new(DEFAULT_BUSY_TIMEOUT_MS);
        let remaining_fails = RefCell::new(restore_fail_count);

        let res = with_suspended_busy_timeout(
            |ms| {
                log.borrow_mut().push(ms);
                if ms == DEFAULT_BUSY_TIMEOUT_MS {
                    let mut rf = remaining_fails.borrow_mut();
                    if *rf > 0 {
                        *rf -= 1;
                        return Err(StoreError::Sqlite(rusqlite::Error::SqliteFailure(
                            rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_AUTH),
                            Some("injected restore failure".into()),
                        )));
                    }
                }
                *current_timeout.borrow_mut() = ms;
                Ok(())
            },
            DEFAULT_BUSY_TIMEOUT_MS,
            || work_res,
        );
        (res, *current_timeout.borrow(), log.into_inner())
    };

    // 1. WAL fails + 1st restore fails -> Drop retries and restores 5000; returns WAL error!
    let (res1, bt1, log1) = run_case(
        Err(StoreError::WalModeFailed {
            actual: "delete".into(),
        }),
        1,
    );
    assert!(matches!(res1, Err(StoreError::WalModeFailed { .. })));
    assert_eq!(bt1, DEFAULT_BUSY_TIMEOUT_MS);
    assert_eq!(log1, vec![0, 5_000, 5_000]);

    // 2. WAL fails + BOTH restores fail -> attempted twice; still returns WAL error!
    let (res2, bt2, log2) = run_case(
        Err(StoreError::WalModeFailed {
            actual: "delete".into(),
        }),
        2,
    );
    assert!(matches!(res2, Err(StoreError::WalModeFailed { .. })));
    assert_eq!(bt2, 0);
    assert_eq!(log2, vec![0, 5_000, 5_000]);

    // 3. WAL fails + 1st restore succeeds -> restored once (Drop skips), returns WAL error.
    let (res3, bt3, log3) = run_case(
        Err(StoreError::WalModeFailed {
            actual: "delete".into(),
        }),
        0,
    );
    assert!(matches!(res3, Err(StoreError::WalModeFailed { .. })));
    assert_eq!(bt3, DEFAULT_BUSY_TIMEOUT_MS);
    assert_eq!(log3, vec![0, 5_000]);

    // 4. WAL succeeds + 1st restore fails -> Drop retries and restores 5000; returns restore error.
    let (res4, bt4, log4) = run_case(Ok(()), 1);
    assert!(matches!(res4, Err(StoreError::Sqlite(_))));
    assert_eq!(bt4, DEFAULT_BUSY_TIMEOUT_MS);
    assert_eq!(log4, vec![0, 5_000, 5_000]);

    // 5. WAL succeeds + 1st restore succeeds -> restored once, Ok(()).
    let (res5, bt5, log5) = run_case(Ok(()), 0);
    assert!(res5.is_ok());
    assert_eq!(bt5, DEFAULT_BUSY_TIMEOUT_MS);
    assert_eq!(log5, vec![0, 5_000]);
}
