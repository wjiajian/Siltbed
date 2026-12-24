//! Round-4 store regression tests (M1-60 through M1-66) and dedicated D1 mutation-killing
//! tests covering all 5 surviving mutations from `m1-review-4.md` §4.1.

use rusqlite::params;
use siltbed_core::bootstrap::render_bootstrap;
use siltbed_core::ids::{EventId, ProjectId, VersionId};
use siltbed_core::model::{AuthorKind, EffectiveBasis, HeadState, SourceState};
use siltbed_core::trust::WriteActor;

use super::{
    approve_head, assert_zero_writes, base_project_req, capture_state, insert_event,
    insert_project, insert_project_with_egress, sha256_bytes, unwrap_written, version_content_hash,
};
use crate::types::{
    ApplyEvidenceVerificationRequest, EvidenceMatchInput, RecheckEvidenceOutcome,
    VerifyEvidenceOutcome,
};
use crate::{
    ApproveOutcome, BootstrapQuery, PendingReviewFilter, PinOutcome, RememberOutcome,
    RestoreOutcome, SupersedeDecision, TruthStore, ValidationFailure,
};

const VERBATIM_Q: &str = "Always run all workspace tests before pushing.";

fn setup_r4_store() -> TruthStore {
    let store = TruthStore::open_in_memory().unwrap();
    insert_project(&store, "p1");
    insert_project_with_egress(&store, "p2", true);
    insert_event(&store, "ev-e1", "dk-e1", AuthorKind::Human, VERBATIM_Q, &[]);
    insert_event(&store, "ev-e2", "dk-e2", AuthorKind::Human, VERBATIM_Q, &[]);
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

#[test]
fn m1_60_late_recheck_and_non_match_never_revoke_rebound_pinned_verbatim() {
    let mut store = setup_r4_store();
    let mut req = base_project_req("p1", "Rule", VERBATIM_Q);
    req.quote = Some(VERBATIM_Q.into());
    let (mid, vid, _) = unwrap_written(store.remember(&req, 1_000).unwrap());

    // 1. Promote via E1, then E1 drifts, then rebind to valid E2, then human pins v1.
    assert!(matches!(
        verify_match(&mut store, &vid, "ev-e1", 1_050),
        VerifyEvidenceOutcome::Promoted { .. }
    ));
    store
        .connection()
        .execute(
            "UPDATE events SET author_kind = 'agent' WHERE id = 'ev-e1'",
            [],
        )
        .unwrap();
    assert!(matches!(
        verify_match(&mut store, &vid, "ev-e2", 1_100),
        VerifyEvidenceOutcome::RefreshedValid { .. }
    ));
    assert!(matches!(
        store
            .pin(&mid, Some("lock rebound verbatim"), 1_150)
            .unwrap(),
        PinOutcome::Pinned { .. }
    ));

    // 2. Late `recheck_evidence`, late `Ambiguous`, and late `Unmatched` are ALL zero-write no-ops!
    let before_late = capture_state(&store);
    assert_eq!(
        store.recheck_evidence(&vid, 0, 1_200).unwrap(),
        RecheckEvidenceOutcome::StillValid {
            memory_id: mid.clone(),
            version_id: vid.clone(),
        }
    );
    for non_match in [EvidenceMatchInput::Ambiguous, EvidenceMatchInput::Unmatched] {
        assert_eq!(
            store
                .apply_evidence_verification(
                    &ApplyEvidenceVerificationRequest {
                        version_id: vid.clone(),
                        ord: 0,
                        outcome: non_match,
                    },
                    1_210,
                )
                .unwrap(),
            VerifyEvidenceOutcome::AlreadyMatchedValid {
                memory_id: mid.clone(),
                version_id: vid.clone(),
            }
        );
    }
    assert_zero_writes(&store, &before_late);
    assert!(render_p1(&store, 1_250).contains(VERBATIM_Q));

    // 3. Harmless edit on E2 (appending unrelated sentence; quote still valid):
    //    even passing a missing candidate or Unmatched refreshes E2 in place and keeps pin + effective!
    let updated_text = format!("{VERBATIM_Q} Extra context.");
    let updated_hash = sha256_bytes(&updated_text);
    store
        .connection()
        .execute(
            "UPDATE events SET text = ?1, content_hash = ?2 WHERE id = 'ev-e2'",
            params![updated_text, updated_hash.as_slice()],
        )
        .unwrap();
    assert!(matches!(
        verify_match(&mut store, &vid, "ev-does-not-exist", 1_300),
        VerifyEvidenceOutcome::RefreshedValid { .. }
    ));
    let (eff, pin): (Option<String>, Option<i64>) = store
        .connection()
        .query_row(
            "SELECT effective_version_id, pinned_at FROM memories WHERE id = ?1",
            [mid.as_str()],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!(eff.as_deref(), Some(vid.as_str()));
    assert!(pin.is_some());
    assert!(render_p1(&store, 1_350).contains(VERBATIM_Q));
}

#[test]
fn m1_62_human_direct_write_requires_explicit_supersede_decision_for_protected_targets() {
    let mut store = setup_r4_store();
    let (ma, va, _) = unwrap_written(
        store
            .remember(&base_project_req("p1", "Target A", "Body A"), 1_000)
            .unwrap(),
    );
    approve_head(&mut store, &ma, &va, 1_100);
    assert!(matches!(
        store.pin(&ma, Some("pin A"), 1_150).unwrap(),
        PinOutcome::Pinned { .. }
    ));

    // 1. Human write without `supersede_decision` -> SupersedeConfirmationRequired + zero writes.
    let mut req_b = base_project_req("p1", "Human B", "Body B");
    req_b.actor = WriteActor::Human;
    req_b.supersedes_memory_id = Some(ma.clone());

    let before_missing = capture_state(&store);
    match store.remember(&req_b, 1_200).unwrap() {
        RememberOutcome::SupersedeConfirmationRequired(snap) => {
            assert_eq!(snap.memory_id, ma);
            assert_eq!(snap.effective_version_id, Some(va.clone()));
            assert!(snap.is_pinned);
            assert_eq!(snap.superseded_by, None);
        }
        other => panic!("expected SupersedeConfirmationRequired, got {other:?}"),
    }
    assert_zero_writes(&store, &before_missing);

    // 2. Human write with wrong expected target effective version -> SupersedeTargetChanged + zero writes.
    req_b.supersede_decision = Some(SupersedeDecision::Apply {
        expected_target_effective_version: Some(VersionId::from_raw("stale-ver")),
    });
    let before_changed = capture_state(&store);
    match store.remember(&req_b, 1_250).unwrap() {
        RememberOutcome::SupersedeTargetChanged(snap) => {
            assert_eq!(snap.effective_version_id, Some(va.clone()));
        }
        other => panic!("expected SupersedeTargetChanged, got {other:?}"),
    }
    assert_zero_writes(&store, &before_changed);

    // 3. Human write with Decline -> written without superseding A, zero pending reviews.
    let mut req_decline = req_b.clone();
    req_decline.title = "Human Decline B".into();
    req_decline.supersede_decision = Some(SupersedeDecision::Decline);
    match store.remember(&req_decline, 1_300).unwrap() {
        RememberOutcome::Written {
            state,
            supersede_applied,
            ..
        } => {
            assert!(state.is_effective);
            assert!(!supersede_applied);
        }
        other => panic!("expected Written with decline, got {other:?}"),
    }
    assert_eq!(
        store
            .list_pending_reviews(&PendingReviewFilter::default())
            .unwrap()
            .len(),
        0
    );

    // 4. Human write with matching Apply -> supersedes A immediately!
    req_b.supersede_decision = Some(SupersedeDecision::Apply {
        expected_target_effective_version: Some(va.clone()),
    });
    let (mb, _, _) = match store.remember(&req_b, 1_350).unwrap() {
        RememberOutcome::Written {
            state,
            supersede_applied,
            ..
        } => {
            assert!(state.is_effective);
            assert!(supersede_applied);
            (state.memory_id, state.version_id, state.head_state)
        }
        other => panic!("expected Written with supersede_applied=true, got {other:?}"),
    };

    // 5. Another Human write targeting already-superseded A with Apply -> SupersedeConflict(snap) + zero writes.
    let mut req_c = base_project_req("p1", "Human C", "Body C");
    req_c.actor = WriteActor::Human;
    req_c.supersedes_memory_id = Some(ma.clone());
    req_c.supersede_decision = Some(SupersedeDecision::Apply {
        expected_target_effective_version: Some(va),
    });
    let before_conflict = capture_state(&store);
    match store.remember(&req_c, 1_400).unwrap() {
        RememberOutcome::SupersedeConflict(snap) => {
            assert_eq!(snap.memory_id, ma);
            assert_eq!(snap.superseded_by, Some(mb));
        }
        other => panic!("expected SupersedeConflict(snap), got {other:?}"),
    }
    assert_zero_writes(&store, &before_conflict);
}

#[test]
fn m1_63_pending_review_and_supersede_conflict_expose_superseded_by_snapshot() {
    let mut store = setup_r4_store();
    let (ma, va, _) = unwrap_written(
        store
            .remember(&base_project_req("p1", "A", "Body A"), 1_000)
            .unwrap(),
    );
    approve_head(&mut store, &ma, &va, 1_050);

    let mut req_b = base_project_req("p1", "B", "Body B");
    req_b.supersedes_memory_id = Some(ma.clone());
    let (mb, vb, _) = unwrap_written(store.remember(&req_b, 1_100).unwrap());

    let mut req_c = base_project_req("p1", "C", "Body C");
    req_c.supersedes_memory_id = Some(ma.clone());
    let (mc, vc, _) = unwrap_written(store.remember(&req_c, 1_150).unwrap());

    // Before C supersedes A: B's pending_supersede shows superseded_by == None.
    let review_before = store
        .list_pending_reviews(&PendingReviewFilter::default())
        .unwrap();
    let b_before = review_before.iter().find(|r| r.memory_id == mb).unwrap();
    assert_eq!(
        b_before.pending_supersede.as_ref().unwrap().superseded_by,
        None
    );

    // Approve C applying supersede on A.
    let c_hash = version_content_hash(&store, &vc);
    let apply_dec = SupersedeDecision::Apply {
        expected_target_effective_version: Some(va),
    };
    assert!(matches!(
        store
            .approve(&mc, &vc, &c_hash, Some(&apply_dec), None, 1_200)
            .unwrap(),
        ApproveOutcome::Approved {
            superseded_memory_id: Some(_),
            ..
        }
    ));

    // After C supersedes A: B's pending_supersede AND ApproveOutcome::SupersedeConflict both show C!
    let review_after = store
        .list_pending_reviews(&PendingReviewFilter::default())
        .unwrap();
    let b_after = review_after.iter().find(|r| r.memory_id == mb).unwrap();
    let snap_in_review = b_after.pending_supersede.as_ref().unwrap();
    assert_eq!(snap_in_review.memory_id, ma);
    assert_eq!(snap_in_review.superseded_by, Some(mc.clone()));

    let b_hash = version_content_hash(&store, &vb);
    let before = capture_state(&store);
    match store
        .approve(&mb, &vb, &b_hash, Some(&apply_dec), None, 1_250)
        .unwrap()
    {
        ApproveOutcome::SupersedeConflict(snap) => {
            assert_eq!(snap, *snap_in_review);
            assert_eq!(snap.superseded_by, Some(mc));
        }
        other => panic!("expected SupersedeConflict(snap), got {other:?}"),
    }
    assert_zero_writes(&store, &before);
}

#[test]
fn m1_64_recheck_on_never_matched_pending_evidence_is_noop_and_keeps_review_quiet() {
    let mut store = setup_r4_store();
    let mut req = base_project_req("p1", "Pending Quote", VERBATIM_Q);
    req.quote = Some(VERBATIM_Q.into());
    let (mid, vid, _) = unwrap_written(store.remember(&req, 1_000).unwrap());
    approve_head(&mut store, &mid, &vid, 1_100);
    assert_eq!(
        store
            .list_pending_reviews(&PendingReviewFilter::default())
            .unwrap()
            .len(),
        0
    );

    // Rechecking never-bound `pending` evidence must be a zero-write no-op!
    let before = capture_state(&store);
    assert_eq!(
        store.recheck_evidence(&vid, 0, 1_200).unwrap(),
        RecheckEvidenceOutcome::NoChange {
            memory_id: mid.clone(),
            version_id: vid.clone(),
            source_state: SourceState::Pending,
        }
    );
    assert_zero_writes(&store, &before);

    // Subsequent Unmatched transition marks reviewed immediately (no pending review prompt!).
    assert!(matches!(
        store
            .apply_evidence_verification(
                &ApplyEvidenceVerificationRequest {
                    version_id: vid,
                    ord: 0,
                    outcome: EvidenceMatchInput::Unmatched,
                },
                1_300,
            )
            .unwrap(),
        VerifyEvidenceOutcome::RecordedNonMatch {
            source_state: SourceState::Unmatched,
            ..
        }
    ));
    assert_eq!(
        store
            .list_pending_reviews(&PendingReviewFilter::default())
            .unwrap()
            .len(),
        0
    );
}

#[test]
fn m1_66_extreme_min_timestamp_does_not_prune_fresh_idempotency_key() {
    let mut store = setup_r4_store();

    let mut req1 = base_project_req("p1", "T1", "Body 1");
    req1.idempotency_key = Some("min-ts-key".into());
    unwrap_written(store.remember(&req1, i64::MIN).unwrap());

    // Unrelated write at i64::MIN + 1 must NOT prune the fresh key from i64::MIN!
    unwrap_written(
        store
            .remember(&base_project_req("p1", "Other", "Other body"), i64::MIN + 1)
            .unwrap(),
    );

    // Reusing the same idempotency key at i64::MIN + 2 with different body -> IdempotencyMismatch!
    let mut req2 = base_project_req("p1", "T1", "Different body");
    req2.idempotency_key = Some("min-ts-key".into());
    let before = capture_state(&store);
    assert_eq!(
        store.remember(&req2, i64::MIN + 2).unwrap(),
        RememberOutcome::IdempotencyMismatch
    );
    assert_zero_writes(&store, &before);
}

// ============================================================================
// D1 store mutation-killing tests (all 5 surviving mutations in m1-review-4.md §4.1)
// ============================================================================

#[test]
fn d1_store_1_and_2_apply_and_decline_supersede_are_version_scoped() {
    let mut store = setup_r4_store();
    let (ma, va, _) = unwrap_written(
        store
            .remember(&base_project_req("p1", "A", "Body A"), 1_000)
            .unwrap(),
    );
    approve_head(&mut store, &ma, &va, 1_050);

    // Mutation #1 killer: v1 applies supersede on A -> A is restored -> v2 of B ALSO declares
    // supersede on A -> v2 MUST require confirmation (cannot reuse v1's `apply_supersede`)!
    let mut req_b1 = base_project_req("p1", "B1", "Body B1");
    req_b1.supersedes_memory_id = Some(ma.clone());
    let (mb, vb1, _) = unwrap_written(store.remember(&req_b1, 1_100).unwrap());
    let b1_hash = version_content_hash(&store, &vb1);
    assert!(matches!(
        store
            .approve(
                &mb,
                &vb1,
                &b1_hash,
                Some(&SupersedeDecision::Apply {
                    expected_target_effective_version: Some(va.clone()),
                }),
                None,
                1_150,
            )
            .unwrap(),
        ApproveOutcome::Approved {
            superseded_memory_id: Some(_),
            ..
        }
    ));
    assert!(matches!(
        store.restore(&ma, Some("restore A"), 1_200).unwrap(),
        RestoreOutcome::Restored { .. }
    ));

    let mut req_b2 = base_project_req("p1", "B2", "Body B2");
    req_b2.memory_id = Some(mb.clone());
    req_b2.expected_version = Some(vb1);
    req_b2.supersedes_memory_id = Some(ma.clone());
    let (_, vb2, _) = unwrap_written(store.remember(&req_b2, 1_250).unwrap());
    let b2_hash = version_content_hash(&store, &vb2);
    let before_b2 = capture_state(&store);
    assert!(matches!(
        store.approve(&mb, &vb2, &b2_hash, None, None, 1_300).unwrap(),
        ApproveOutcome::SupersedeConfirmationRequired(snap) if snap.memory_id == ma
    ));
    assert_zero_writes(&store, &before_b2);

    // Mutation #2 killer: v2 declines supersede on A -> v3 of B ALSO declares supersede on A ->
    // v3 MUST require confirmation (cannot reuse v2's `decline_supersede`)!
    assert!(matches!(
        store
            .approve(
                &mb,
                &vb2,
                &b2_hash,
                Some(&SupersedeDecision::Decline),
                None,
                1_350,
            )
            .unwrap(),
        ApproveOutcome::Approved {
            superseded_memory_id: None,
            supersede_declined: true,
            ..
        }
    ));

    let mut req_b3 = base_project_req("p1", "B3", "Body B3");
    req_b3.memory_id = Some(mb.clone());
    req_b3.expected_version = Some(vb2);
    req_b3.supersedes_memory_id = Some(ma.clone());
    let (_, vb3, _) = unwrap_written(store.remember(&req_b3, 1_400).unwrap());
    let b3_hash = version_content_hash(&store, &vb3);
    let before_b3 = capture_state(&store);
    assert!(matches!(
        store.approve(&mb, &vb3, &b3_hash, None, None, 1_450).unwrap(),
        ApproveOutcome::SupersedeConfirmationRequired(snap) if snap.memory_id == ma
    ));
    assert_zero_writes(&store, &before_b3);
}

#[test]
fn d1_store_3_and_4_rematch_clears_stale_reviewed_at_and_updates_event_id() {
    let mut store = setup_r4_store();
    let mut req = base_project_req("p1", "Approved Quote", VERBATIM_Q);
    req.quote = Some(VERBATIM_Q.into());
    let (mid, vid, _) = unwrap_written(store.remember(&req, 1_000).unwrap());

    // Bind to E1 -> approve -> break E1 -> recheck -> human re-approves (sets stale_reviewed_at).
    assert!(matches!(
        verify_match(&mut store, &vid, "ev-e1", 1_050),
        VerifyEvidenceOutcome::Promoted { .. }
    ));
    approve_head(&mut store, &mid, &vid, 1_100);
    store
        .connection()
        .execute(
            "UPDATE events SET author_kind = 'agent' WHERE id = 'ev-e1'",
            [],
        )
        .unwrap();
    assert!(matches!(
        store.recheck_evidence(&vid, 0, 1_150).unwrap(),
        RecheckEvidenceOutcome::MarkedStaleNeedsReview { .. }
    ));
    approve_head(&mut store, &mid, &vid, 1_200);

    // Re-match onto E2: MUST clear `stale_reviewed_at` (Mutation #3) AND update `event_id` to E2 (Mutation #4)!
    assert!(matches!(
        verify_match(&mut store, &vid, "ev-e2", 1_250),
        VerifyEvidenceOutcome::MatchedNotProposedHead { .. }
    ));
    let (bound_eid, reviewed_at): (Option<String>, Option<i64>) = store
        .connection()
        .query_row(
            "SELECT event_id, stale_reviewed_at FROM memory_evidence WHERE version_id = ?1 AND ord = 0",
            [vid.as_str()],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!(bound_eid.as_deref(), Some("ev-e2"));
    assert_eq!(reviewed_at, None);

    // Deleting old E1 MUST NOT purge the row now bound to E2!
    store
        .connection()
        .execute("DELETE FROM events WHERE id = 'ev-e1'", [])
        .unwrap();
    assert_eq!(
        store.recheck_evidence(&vid, 0, 1_300).unwrap(),
        RecheckEvidenceOutcome::StillValid {
            memory_id: mid.clone(),
            version_id: vid.clone(),
        }
    );

    // Mutating E2 + recheck marks stale AND MUST prompt fresh review (proves stale_reviewed_at was cleared)!
    store
        .connection()
        .execute(
            "UPDATE events SET author_kind = 'agent' WHERE id = 'ev-e2'",
            [],
        )
        .unwrap();
    assert!(matches!(
        store.recheck_evidence(&vid, 0, 1_350).unwrap(),
        RecheckEvidenceOutcome::MarkedStaleNeedsReview { .. }
    ));
    let pending = store
        .list_pending_reviews(&PendingReviewFilter::default())
        .unwrap();
    assert!(
        pending
            .iter()
            .any(|i| i.memory_id == mid && i.effective_evidence_stale)
    );

    // Deleting E2 transitions the row to terminal `purged` (proves `event_id` pointed at E2).
    store
        .connection()
        .execute("DELETE FROM events WHERE id = 'ev-e2'", [])
        .unwrap();
    assert_eq!(
        store.recheck_evidence(&vid, 0, 1_400).unwrap(),
        RecheckEvidenceOutcome::EvidencePurged
    );
}

#[test]
fn d1_store_5_remember_rejects_already_superseded_target_without_overwriting() {
    let mut store = setup_r4_store();

    // Unprotected A immediately superseded by B.
    let (ma, _, _) = unwrap_written(
        store
            .remember(&base_project_req("p1", "A", "Body A"), 1_000)
            .unwrap(),
    );
    let mut req_b = base_project_req("p1", "B", "Body B");
    req_b.supersedes_memory_id = Some(ma.clone());
    let (mb, _, _) = match store.remember(&req_b, 1_100).unwrap() {
        RememberOutcome::Written {
            state,
            supersede_applied: true,
            ..
        } => (state.memory_id, state.version_id, state.head_state),
        other => panic!("expected immediate supersede by B, got {other:?}"),
    };

    // Agent C attempting to supersede already-superseded A MUST fail with zero writes!
    let mut req_c = base_project_req("p1", "C", "Body C");
    req_c.supersedes_memory_id = Some(ma.clone());
    let before = capture_state(&store);
    assert_eq!(
        store.remember(&req_c, 1_200).unwrap(),
        RememberOutcome::ValidationFailed(ValidationFailure::SupersedeTargetAlreadySuperseded)
    );
    assert_zero_writes(&store, &before);

    // Confirm A is still superseded by B (not overwritten).
    let sup_by: Option<String> = store
        .connection()
        .query_row(
            "SELECT superseded_by FROM memories WHERE id = ?1",
            [ma.as_str()],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(sup_by.as_deref(), Some(mb.as_str()));
    let _ = (EffectiveBasis::HumanApproved, HeadState::Proposed);
}
