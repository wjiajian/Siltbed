//! Round-3 store regression tests (M1-39 through M1-53), batch dismiss on archived/superseded
//! heads, and dedicated Part C1 mutation-killing tests covering all 12 applicable §4.1 mutations.

use std::sync::{Arc, Barrier};
use std::thread;

use rusqlite::params;
use siltbed_core::bootstrap::render_bootstrap;
use siltbed_core::ids::{EventId, MemoryId, ProjectId};
use siltbed_core::model::{AuthorKind, EffectiveBasis, HeadState, SourceState, TranscriptRole};
use siltbed_core::trust::WriteActor;
use tempfile::tempdir;

use super::{
    EventSeed, approve_head, assert_zero_writes, base_project_req, capture_state, insert_event,
    insert_project, insert_project_with_egress, insert_session_event, sha256_bytes, unwrap_written,
    version_content_hash,
};
use crate::types::{
    ApplyEvidenceVerificationRequest, EvidenceMatchInput, RecheckEvidenceOutcome,
    SourceMismatchReason, VerifyEvidenceOutcome,
};
use crate::{
    ApproveOutcome, ArchiveOutcome, ArchiveRequest, BatchDismissOutcome, BootstrapQuery,
    DismissArchiveOutcome, DismissOutcome, PendingReviewFilter, PinOutcome, RememberOutcome,
    RememberVersionState, RestoreOutcome, RevokeOutcome, STORE_SCHEMA_VERSION, StoreError,
    SupersedeDecision, TruthStore, UnpinOutcome,
};

const VERBATIM_Q: &str = "Always run all workspace tests before pushing.";

fn setup_r3_store() -> TruthStore {
    let store = TruthStore::open_in_memory().unwrap();
    insert_project(&store, "p1");
    insert_project_with_egress(&store, "p2", true);
    insert_event(&store, "ev-r3", "dk-r3", AuthorKind::Human, VERBATIM_Q, &[]);
    store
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
    render_bootstrap(&cands, 4_000, now_ms)
}

#[test]
fn m1_39_pinned_blocks_human_approve_other_version_and_human_update_zero_writes() {
    let mut store = setup_r3_store();
    let (mid, v1, _) = unwrap_written(
        store
            .remember(&base_project_req("p1", "V1", "Body 1"), 1_000)
            .unwrap(),
    );
    approve_head(&mut store, &mid, &v1, 1_100);

    // Agent proposes v2 BEFORE human pins v1.
    let mut upd2 = base_project_req("p1", "V2", "Body 2");
    upd2.memory_id = Some(mid.clone());
    upd2.expected_version = Some(v1.clone());
    let (_, v2, _) = unwrap_written(store.remember(&upd2, 1_200).unwrap());
    assert!(matches!(
        store.pin(&mid, Some("lock v1"), 1_300).unwrap(),
        PinOutcome::Pinned { .. }
    ));

    // Path 1: Human approving non-effective v2 while pinned -> RejectedPinned (zero writes).
    let v2_digest = version_content_hash(&store, &v2);
    let before = capture_state(&store);
    assert_eq!(
        store
            .approve(&mid, &v2, &v2_digest, None, Some("switch"), 1_400)
            .unwrap(),
        ApproveOutcome::RejectedPinned
    );
    assert_zero_writes(&store, &before);

    // Path 2: Human direct update while pinned -> RejectedPinned (zero writes).
    let mut hum_upd = base_project_req("p1", "Human V3", "Body 3");
    hum_upd.actor = WriteActor::Human;
    hum_upd.memory_id = Some(mid.clone());
    hum_upd.expected_version = Some(v2.clone());
    assert_eq!(
        store.remember(&hum_upd, 1_500).unwrap(),
        RememberOutcome::RejectedPinned
    );
    assert_zero_writes(&store, &before);

    // Path 3: Re-approving the currently effective pinned v1 itself IS allowed.
    let v1_digest = version_content_hash(&store, &v1);
    assert!(matches!(
        store
            .approve(&mid, &v1, &v1_digest, None, Some("re-confirm v1"), 1_550)
            .unwrap(),
        ApproveOutcome::Approved { .. }
    ));

    // Path 4: After explicit unpin, both human approve(v2) and human update succeed.
    assert!(matches!(
        store.unpin(&mid, Some("unlock"), 1_600).unwrap(),
        UnpinOutcome::Unpinned { .. }
    ));
    assert!(matches!(
        store
            .approve(&mid, &v2, &v2_digest, None, Some("now ok"), 1_700)
            .unwrap(),
        ApproveOutcome::Approved { .. }
    ));
    hum_upd.expected_version = Some(v2);
    unwrap_written(store.remember(&hum_upd, 1_800).unwrap());
    assert!(render_p1(&store, 2_000).contains("Human V3"));
}

fn verify_match_outcome(
    store: &mut TruthStore,
    version_id: &siltbed_core::ids::VersionId,
    event_id: &str,
    now_ms: i64,
) -> VerifyEvidenceOutcome {
    store
        .apply_evidence_verification(
            &ApplyEvidenceVerificationRequest {
                version_id: version_id.clone(),
                ord: 0,
                outcome: EvidenceMatchInput::Matched {
                    event_id: EventId::from_raw(event_id),
                },
            },
            now_ms,
        )
        .unwrap()
}

fn verify_non_match_outcome(
    store: &mut TruthStore,
    version_id: &siltbed_core::ids::VersionId,
    outcome: EvidenceMatchInput,
    now_ms: i64,
) -> VerifyEvidenceOutcome {
    store
        .apply_evidence_verification(
            &ApplyEvidenceVerificationRequest {
                version_id: version_id.clone(),
                ord: 0,
                outcome,
            },
            now_ms,
        )
        .unwrap()
}

#[test]
fn m1_40_apply_supersede_is_permanent_across_restore_on_reverify() {
    let mut store = setup_r3_store();

    let (ma, _, _) = unwrap_written(
        store
            .remember(&base_project_req("p1", "Unapproved A", "Body A"), 1_000)
            .unwrap(),
    );
    let mut req_b = base_project_req("p1", "B Verbatim", VERBATIM_Q);
    req_b.quote = Some(VERBATIM_Q.into());
    req_b.supersedes_memory_id = Some(ma.clone());
    let (mb, vb) = match store.remember(&req_b, 1_100).unwrap() {
        RememberOutcome::Written {
            state,
            supersede_applied,
            ..
        } => {
            assert!(supersede_applied);
            (state.memory_id, state.version_id)
        }
        other => panic!("unexpected: {other:?}"),
    };
    assert!(matches!(
        verify_match_outcome(&mut store, &vb, "ev-r3", 1_200),
        VerifyEvidenceOutcome::Promoted { .. }
    ));
    assert!(matches!(
        store.pin(&mb, Some("lock B"), 1_250).unwrap(),
        PinOutcome::Pinned { .. }
    ));
    assert!(matches!(
        store.restore(&ma, Some("bring back A"), 1_300).unwrap(),
        RestoreOutcome::Restored { .. }
    ));

    // Append unrelated sentence to B's event and update content_hash.
    let updated_text = format!("{VERBATIM_Q} Extra harmless context.");
    store
        .connection()
        .execute(
            "UPDATE events SET text = ?1, content_hash = ?2 WHERE id = 'ev-r3'",
            params![updated_text, sha256_bytes(&updated_text)],
        )
        .unwrap();

    // Re-verifying B MUST stay RefreshedValid and pinned (never revoked for PendingSupersede!).
    assert!(matches!(
        verify_match_outcome(&mut store, &vb, "ev-r3", 1_400),
        VerifyEvidenceOutcome::RefreshedValid { .. }
    ));
    let (eff_b, pin_b): (Option<String>, Option<i64>) = store
        .connection()
        .query_row(
            "SELECT effective_version_id, pinned_at FROM memories WHERE id = ?1",
            [mb.as_str()],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert!(eff_b.is_some());
    assert!(pin_b.is_some());
}

#[test]
fn m1_47_apply_supersede_is_permanent_across_restore_on_review_and_approve() {
    let mut store = setup_r3_store();

    let (mc, vc, _) = unwrap_written(
        store
            .remember(&base_project_req("p1", "Approved C", "Body C"), 2_000)
            .unwrap(),
    );
    approve_head(&mut store, &mc, &vc, 2_100);

    let mut req_d = base_project_req("p1", "D Supersedes C", VERBATIM_Q);
    req_d.quote = Some(VERBATIM_Q.into());
    req_d.supersedes_memory_id = Some(mc.clone());
    let (md, vd, _) = unwrap_written(store.remember(&req_d, 2_200).unwrap());
    assert!(matches!(
        verify_match_outcome(&mut store, &vd, "ev-r3", 2_250),
        VerifyEvidenceOutcome::MatchedNotPromoted { .. }
    ));
    let vd_digest = version_content_hash(&store, &vd);
    assert!(matches!(
        store
            .approve(
                &md,
                &vd,
                &vd_digest,
                Some(&SupersedeDecision::Apply {
                    expected_target_effective_version: Some(vc),
                }),
                None,
                2_300,
            )
            .unwrap(),
        ApproveOutcome::Approved {
            superseded_memory_id: Some(_),
            ..
        }
    ));
    assert!(matches!(
        store.restore(&mc, Some("bring back C"), 2_400).unwrap(),
        RestoreOutcome::Restored { .. }
    ));
    store
        .connection()
        .execute(
            "UPDATE events SET author_kind = 'agent' WHERE id = 'ev-r3'",
            [],
        )
        .unwrap();
    assert!(matches!(
        store.recheck_evidence(&vd, 0, 2_500).unwrap(),
        RecheckEvidenceOutcome::MarkedStaleNeedsReview { .. }
    ));

    let reviews = store
        .list_pending_reviews(&PendingReviewFilter::default())
        .unwrap();
    let item_d = reviews.iter().find(|r| r.memory_id == md).unwrap();
    assert_eq!(item_d.pending_supersede, None);
    let eff_d = item_d.effective_detail.as_ref().unwrap();
    assert!(matches!(
        store
            .approve(
                &md,
                &eff_d.version_id,
                &eff_d.content_hash,
                None,
                None,
                2_600
            )
            .unwrap(),
        ApproveOutcome::Approved {
            superseded_memory_id: None,
            supersede_declined: false,
            ..
        }
    ));
}

fn propose_supersede_update(
    store: &mut TruthStore,
    memory_id: &MemoryId,
    expected_version: &siltbed_core::ids::VersionId,
    target_id: &MemoryId,
    label: &str,
    now_ms: i64,
) -> siltbed_core::ids::VersionId {
    let mut req = base_project_req("p1", label, label);
    req.memory_id = Some(memory_id.clone());
    req.expected_version = Some(expected_version.clone());
    req.supersedes_memory_id = Some(target_id.clone());
    unwrap_written(store.remember(&req, now_ms).unwrap()).1
}

fn approve_apply_supersede(
    store: &mut TruthStore,
    memory_id: &MemoryId,
    version_id: &siltbed_core::ids::VersionId,
    target_eff: &siltbed_core::ids::VersionId,
    now_ms: i64,
) -> ApproveOutcome {
    let hash = version_content_hash(store, version_id);
    store
        .approve(
            memory_id,
            version_id,
            &hash,
            Some(&SupersedeDecision::Apply {
                expected_target_effective_version: Some(target_eff.clone()),
            }),
            None,
            now_ms,
        )
        .unwrap()
}

#[test]
fn m1_41_three_node_restore_pending_supersedes_never_form_applied_cycle() {
    let mut store = setup_r3_store();
    let (ma, va, _) = unwrap_written(
        store
            .remember(&base_project_req("p1", "A", "Body A"), 1_000)
            .unwrap(),
    );
    let (mb, vb, _) = unwrap_written(
        store
            .remember(&base_project_req("p1", "B", "Body B"), 1_010)
            .unwrap(),
    );
    let (mc, vc, _) = unwrap_written(
        store
            .remember(&base_project_req("p1", "C", "Body C"), 1_020)
            .unwrap(),
    );
    approve_head(&mut store, &ma, &va, 1_100);
    approve_head(&mut store, &mb, &vb, 1_110);
    approve_head(&mut store, &mc, &vc, 1_120);

    // Exact M1-41 setup: A->B, archive A, B->C, C->A, restore A.
    let va2 = propose_supersede_update(&mut store, &ma, &va, &mb, "A2", 1_200);
    assert!(matches!(
        store
            .archive(
                &ArchiveRequest {
                    memory_id: ma.clone(),
                    actor: WriteActor::Human,
                    expected_version: None,
                    reason: "pause A".into(),
                },
                1_250,
            )
            .unwrap(),
        ArchiveOutcome::Archived { .. }
    ));
    let vb2 = propose_supersede_update(&mut store, &mb, &vb, &mc, "B2", 1_300);
    let vc2 = propose_supersede_update(&mut store, &mc, &vc, &ma, "C2", 1_350);
    assert!(matches!(
        store.restore(&ma, Some("back"), 1_400).unwrap(),
        RestoreOutcome::Restored { .. }
    ));

    // Apply A->B (`B.superseded_by = A`).
    assert!(matches!(
        approve_apply_supersede(&mut store, &ma, &va2, &vb, 1_500),
        ApproveOutcome::Approved {
            superseded_memory_id: Some(_),
            ..
        }
    ));

    // Approving B->C is rejected because B is now superseded (zero writes).
    let before_b = capture_state(&store);
    assert_eq!(
        approve_apply_supersede(&mut store, &mb, &vb2, &vc, 1_550),
        ApproveOutcome::RejectedSuperseded
    );
    assert_zero_writes(&store, &before_b);

    // Apply C->A (with observed effective va2): creates acyclic chain B -> A -> C!
    assert!(matches!(
        approve_apply_supersede(&mut store, &mc, &vc2, &va2, 1_600),
        ApproveOutcome::Approved {
            superseded_memory_id: Some(_),
            ..
        }
    ));

    let sup_of = |id: &MemoryId| -> Option<String> {
        store
            .connection()
            .query_row(
                "SELECT superseded_by FROM memories WHERE id = ?1",
                [id.as_str()],
                |r| r.get(0),
            )
            .unwrap()
    };
    assert_eq!(sup_of(&mb).as_deref(), Some(ma.as_str()));
    assert_eq!(sup_of(&ma).as_deref(), Some(mc.as_str()));
    assert_eq!(sup_of(&mc), None);
}

#[test]
fn m1_42_stale_reviewed_marker_preserved_across_mismatch_states_until_rematch() {
    let mut store = setup_r3_store();
    let mut req = base_project_req("p1", "Rule", VERBATIM_Q);
    req.quote = Some(VERBATIM_Q.into());
    let (mid, vid, _) = unwrap_written(store.remember(&req, 1_000).unwrap());

    assert!(matches!(
        verify_match_outcome(&mut store, &vid, "ev-r3", 1_100),
        VerifyEvidenceOutcome::Promoted { .. }
    ));
    approve_head(&mut store, &mid, &vid, 1_200);

    // First event drift + recheck -> stale -> human reviews -> queue empty.
    store
        .connection()
        .execute(
            "UPDATE events SET author_kind = 'agent' WHERE id = 'ev-r3'",
            [],
        )
        .unwrap();
    assert!(matches!(
        store.recheck_evidence(&vid, 0, 1_300).unwrap(),
        RecheckEvidenceOutcome::MarkedStaleNeedsReview { .. }
    ));
    approve_head(&mut store, &mid, &vid, 1_400);
    assert_eq!(
        store
            .list_pending_reviews(&PendingReviewFilter::default())
            .unwrap()
            .len(),
        0
    );

    // Transitions stale -> unmatched -> ambiguous + recheck MUST preserve review marker!
    assert!(matches!(
        verify_non_match_outcome(&mut store, &vid, EvidenceMatchInput::Unmatched, 1_500),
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

    assert!(matches!(
        verify_non_match_outcome(&mut store, &vid, EvidenceMatchInput::Ambiguous, 1_600),
        VerifyEvidenceOutcome::RecordedNonMatch {
            source_state: SourceState::Ambiguous,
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

    assert_eq!(
        store.recheck_evidence(&vid, 0, 1_700).unwrap(),
        RecheckEvidenceOutcome::NoChange {
            memory_id: mid.clone(),
            version_id: vid.clone(),
            source_state: SourceState::Ambiguous,
        }
    );
    assert_eq!(
        store
            .list_pending_reviews(&PendingReviewFilter::default())
            .unwrap()
            .len(),
        0
    );

    // Restore valid event -> re-matching clears old review marker; a NEW drift + recheck starts fresh review!
    store
        .connection()
        .execute(
            "UPDATE events SET author_kind = 'human' WHERE id = 'ev-r3'",
            [],
        )
        .unwrap();
    assert!(matches!(
        verify_match_outcome(&mut store, &vid, "ev-r3", 1_800),
        VerifyEvidenceOutcome::MatchedNotProposedHead { .. }
    ));
    store
        .connection()
        .execute(
            "UPDATE events SET author_kind = 'agent' WHERE id = 'ev-r3'",
            [],
        )
        .unwrap();
    assert!(matches!(
        store.recheck_evidence(&vid, 0, 1_900).unwrap(),
        RecheckEvidenceOutcome::MarkedStaleNeedsReview { .. }
    ));
    assert_eq!(
        store
            .list_pending_reviews(&PendingReviewFilter::default())
            .unwrap()
            .len(),
        1
    );
}

#[test]
fn m1_43_pending_review_exposes_effective_detail_for_public_api_only_review() {
    let mut store = setup_r3_store();
    let mut req = base_project_req("p1", "Effective V1 Title", VERBATIM_Q);
    req.quote = Some(VERBATIM_Q.into());
    let (mid, v1, _) = unwrap_written(store.remember(&req, 1_000).unwrap());
    assert!(matches!(
        store
            .apply_evidence_verification(
                &ApplyEvidenceVerificationRequest {
                    version_id: v1.clone(),
                    ord: 0,
                    outcome: EvidenceMatchInput::Matched {
                        event_id: EventId::from_raw("ev-r3"),
                    },
                },
                1_050,
            )
            .unwrap(),
        VerifyEvidenceOutcome::Promoted { .. }
    ));
    approve_head(&mut store, &mid, &v1, 1_100);

    let mut upd = base_project_req("p1", "Dismissed V2 Title", "V2 body");
    upd.memory_id = Some(mid.clone());
    upd.expected_version = Some(v1.clone());
    let (_, v2, _) = unwrap_written(store.remember(&upd, 1_200).unwrap());
    assert!(matches!(
        store.dismiss(&mid, &v2, Some("reject v2"), 1_250).unwrap(),
        DismissOutcome::Dismissed { .. }
    ));
    store
        .connection()
        .execute(
            "UPDATE events SET author_kind = 'agent' WHERE id = 'ev-r3'",
            [],
        )
        .unwrap();
    assert!(matches!(
        store.recheck_evidence(&v1, 0, 1_300).unwrap(),
        RecheckEvidenceOutcome::MarkedStaleNeedsReview { .. }
    ));

    let pending = store
        .list_pending_reviews(&PendingReviewFilter::default())
        .unwrap();
    assert_eq!(pending.len(), 1);
    let item = &pending[0];
    assert_eq!(item.head_version_id, v2);
    assert_eq!(item.head_title, "Dismissed V2 Title");
    assert!(item.effective_evidence_stale);

    let eff = item
        .effective_detail
        .as_ref()
        .expect("effective_detail must be populated");
    assert_eq!(eff.version_id, v1);
    assert_eq!(eff.title, "Effective V1 Title");
    assert_eq!(eff.body, VERBATIM_Q);
    assert_ne!(eff.content_hash, item.head_content_hash);
    assert_eq!(eff.evidence.len(), 1);
    assert_eq!(eff.evidence[0].source_state, SourceState::Stale);

    // Complete review using ONLY fields returned by `list_pending_reviews`!
    assert!(matches!(
        store
            .approve(
                &item.memory_id,
                &eff.version_id,
                &eff.content_hash,
                None,
                Some("reviewed via public API"),
                1_400,
            )
            .unwrap(),
        ApproveOutcome::Approved { .. }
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
fn m1_44_open_archive_proposal_blocks_agent_archive_even_after_revoke() {
    let mut store = setup_r3_store();

    // Path 1: daemon revoke after open archive proposal on human_verbatim.
    let mut req1 = base_project_req("p1", "Verb", VERBATIM_Q);
    req1.quote = Some(VERBATIM_Q.into());
    let (m1, v1, _) = unwrap_written(store.remember(&req1, 1_000).unwrap());
    assert!(matches!(
        store
            .apply_evidence_verification(
                &ApplyEvidenceVerificationRequest {
                    version_id: v1.clone(),
                    ord: 0,
                    outcome: EvidenceMatchInput::Matched {
                        event_id: EventId::from_raw("ev-r3"),
                    },
                },
                1_050,
            )
            .unwrap(),
        VerifyEvidenceOutcome::Promoted { .. }
    ));

    let arch1 = ArchiveRequest {
        memory_id: m1.clone(),
        actor: WriteActor::Agent,
        expected_version: Some(v1.clone()),
        reason: "obsolete".into(),
    };
    assert!(matches!(
        store.archive(&arch1, 1_100).unwrap(),
        ArchiveOutcome::ProposedArchive { .. }
    ));
    store
        .connection()
        .execute(
            "UPDATE events SET author_kind = 'agent' WHERE id = 'ev-r3'",
            [],
        )
        .unwrap();
    assert!(matches!(
        store.recheck_evidence(&v1, 0, 1_150).unwrap(),
        RecheckEvidenceOutcome::RevokedVerbatim { .. }
    ));

    let before1 = capture_state(&store);
    assert_eq!(
        store.archive(&arch1, 1_200).unwrap(),
        ArchiveOutcome::AlreadyProposed
    );
    assert_zero_writes(&store, &before1);

    // Path 2: human revoke after open archive proposal on human_approved.
    let (m2, v2, _) = unwrap_written(
        store
            .remember(&base_project_req("p1", "App", "Body"), 2_000)
            .unwrap(),
    );
    approve_head(&mut store, &m2, &v2, 2_050);
    let arch2 = ArchiveRequest {
        memory_id: m2.clone(),
        actor: WriteActor::Agent,
        expected_version: Some(v2),
        reason: "stale".into(),
    };
    assert!(matches!(
        store.archive(&arch2, 2_100).unwrap(),
        ArchiveOutcome::ProposedArchive { .. }
    ));
    assert!(matches!(
        store.revoke(&m2, Some("retract"), 2_150).unwrap(),
        RevokeOutcome::Revoked { .. }
    ));

    let before2 = capture_state(&store);
    assert_eq!(
        store.archive(&arch2, 2_200).unwrap(),
        ArchiveOutcome::AlreadyProposed
    );
    assert_zero_writes(&store, &before2);

    // Human archive still succeeds and closes the proposal.
    assert!(matches!(
        store
            .archive(
                &ArchiveRequest {
                    memory_id: m2,
                    actor: WriteActor::Human,
                    expected_version: None,
                    reason: "confirm".into(),
                },
                2_300,
            )
            .unwrap(),
        ArchiveOutcome::Archived { .. }
    ));
}

#[test]
fn m1_45_drifted_prior_binding_on_human_approved_marks_stale_and_prompts_review() {
    let mut store = setup_r3_store();
    let mut req = base_project_req("p1", "Approved Quote", VERBATIM_Q);
    req.quote = Some(VERBATIM_Q.into());
    let (mid, vid, _) = unwrap_written(store.remember(&req, 1_000).unwrap());

    assert!(matches!(
        store
            .apply_evidence_verification(
                &ApplyEvidenceVerificationRequest {
                    version_id: vid.clone(),
                    ord: 0,
                    outcome: EvidenceMatchInput::Matched {
                        event_id: EventId::from_raw("ev-r3"),
                    },
                },
                1_050,
            )
            .unwrap(),
        VerifyEvidenceOutcome::Promoted { .. }
    ));
    approve_head(&mut store, &mid, &vid, 1_100);

    // Reassign session from p1 -> p2 so the previously matched binding drifts!
    store
        .connection()
        .execute("UPDATE sessions SET project_id = 'p2'", [])
        .unwrap();

    match store
        .apply_evidence_verification(
            &ApplyEvidenceVerificationRequest {
                version_id: vid.clone(),
                ord: 0,
                outcome: EvidenceMatchInput::Matched {
                    event_id: EventId::from_raw("ev-r3"),
                },
            },
            1_200,
        )
        .unwrap()
    {
        VerifyEvidenceOutcome::MarkedStaleNeedsReview { reason, .. } => {
            assert_eq!(reason, SourceMismatchReason::ProjectMismatch);
        }
        other => panic!("expected MarkedStaleNeedsReview, got {other:?}"),
    }

    // Human-approved memory stays effective, evidence is `stale` with `event_id` preserved,
    // and review queue prompts human review!
    let (state, eid): (String, Option<String>) = store
        .connection()
        .query_row(
            "SELECT source_state, event_id FROM memory_evidence WHERE version_id = ?1 AND ord = 0",
            [vid.as_str()],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!(state, "stale");
    assert_eq!(eid.as_deref(), Some("ev-r3"));
    assert!(render_p1(&store, 1_300).contains("Approved Quote"));

    let pending = store
        .list_pending_reviews(&PendingReviewFilter::default())
        .unwrap();
    assert!(
        pending
            .iter()
            .any(|i| i.memory_id == mid && i.effective_evidence_stale)
    );

    // Contrast: never-matched (`pending`) evidence with invalid candidate still writes zero rows.
    let mut req_pend = base_project_req("p1", "Pending", VERBATIM_Q);
    req_pend.quote = Some(VERBATIM_Q.into());
    let (_, vp, _) = unwrap_written(store.remember(&req_pend, 1_400).unwrap());
    let before_pend = capture_state(&store);
    assert_eq!(
        store
            .apply_evidence_verification(
                &ApplyEvidenceVerificationRequest {
                    version_id: vp,
                    ord: 0,
                    outcome: EvidenceMatchInput::Matched {
                        event_id: EventId::from_raw("ev-r3"),
                    },
                },
                1_450,
            )
            .unwrap(),
        VerifyEvidenceOutcome::SourceMismatch(SourceMismatchReason::ProjectMismatch)
    );
    assert_zero_writes(&store, &before_pend);
}

#[test]
fn m1_46_daemon_revoke_with_dismissed_head_moves_head_back_human_revoke_does_not() {
    let mut store = setup_r3_store();

    // Path 1: daemon revoke of pinned verbatim v1 when head=v2/dismissed moves head back to v1/proposed!
    let mut req1 = base_project_req("p1", "V1", VERBATIM_Q);
    req1.quote = Some(VERBATIM_Q.into());
    let (m1, v1, _) = unwrap_written(store.remember(&req1, 1_000).unwrap());
    assert!(matches!(
        verify_match_outcome(&mut store, &v1, "ev-r3", 1_050),
        VerifyEvidenceOutcome::Promoted { .. }
    ));

    let mut upd2 = base_project_req("p1", "V2", "Other");
    upd2.memory_id = Some(m1.clone());
    upd2.expected_version = Some(v1.clone());
    let (_, v2, _) = unwrap_written(store.remember(&upd2, 1_100).unwrap());
    assert!(matches!(
        store.dismiss(&m1, &v2, Some("reject v2"), 1_150).unwrap(),
        DismissOutcome::Dismissed { .. }
    ));
    assert!(matches!(
        store.pin(&m1, Some("lock v1"), 1_200).unwrap(),
        PinOutcome::Pinned { .. }
    ));

    store
        .connection()
        .execute(
            "UPDATE events SET author_kind = 'agent' WHERE id = 'ev-r3'",
            [],
        )
        .unwrap();
    assert!(matches!(
        store.recheck_evidence(&v1, 0, 1_300).unwrap(),
        RecheckEvidenceOutcome::RevokedVerbatim { .. }
    ));

    let (hv, hs, eff, pin): (String, String, Option<String>, Option<i64>) = store
        .connection()
        .query_row(
            "SELECT head_version_id, head_state, effective_version_id, pinned_at
             FROM memories WHERE id = ?1",
            [m1.as_str()],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )
        .unwrap();
    assert_eq!(hv, v1.as_str());
    assert_eq!(hs, "proposed");
    assert_eq!(eff, None);
    assert_eq!(pin, None);

    // Dismissed v2's audit row remains intact, and v1 is back in the review queue!
    let v2_dismissed: i64 = store
        .connection()
        .query_row(
            "SELECT count(*) FROM memory_reviews
             WHERE memory_id = ?1 AND version_id = ?2 AND action = 'dismiss'",
            params![m1.as_str(), v2.as_str()],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(v2_dismissed, 1);

    let reviews = store
        .list_pending_reviews(&PendingReviewFilter::default())
        .unwrap();
    assert!(
        reviews
            .iter()
            .any(|i| i.memory_id == m1 && i.head_version_id == v1 && i.needs_approval)
    );

    // Path 2: Human revoke on effective v3 with head=v4/dismissed leaves head=v4/dismissed!
    let (m2, v3, _) = unwrap_written(
        store
            .remember(&base_project_req("p1", "V3", "Body 3"), 2_000)
            .unwrap(),
    );
    approve_head(&mut store, &m2, &v3, 2_050);
    let mut upd4 = base_project_req("p1", "V4", "Body 4");
    upd4.memory_id = Some(m2.clone());
    upd4.expected_version = Some(v3);
    let (_, v4, _) = unwrap_written(store.remember(&upd4, 2_100).unwrap());
    assert!(matches!(
        store.dismiss(&m2, &v4, None, 2_150).unwrap(),
        DismissOutcome::Dismissed { .. }
    ));
    assert!(matches!(
        store.revoke(&m2, Some("manual revoke"), 2_200).unwrap(),
        RevokeOutcome::Revoked {
            new_head_state: HeadState::Dismissed,
            ..
        }
    ));
    let (hv2, hs2): (String, String) = store
        .connection()
        .query_row(
            "SELECT head_version_id, head_state FROM memories WHERE id = ?1",
            [m2.as_str()],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!(hv2, v4.as_str());
    assert_eq!(hs2, "dismissed");
}

#[test]
fn m1_48_mismatch_preserves_event_id_until_event_deletion_triggers_purge() {
    let mut store = setup_r3_store();
    let mut req = base_project_req("p1", "Rule", VERBATIM_Q);
    req.quote = Some(VERBATIM_Q.into());
    let (_, vid, _) = unwrap_written(store.remember(&req, 1_000).unwrap());

    assert!(matches!(
        store
            .apply_evidence_verification(
                &ApplyEvidenceVerificationRequest {
                    version_id: vid.clone(),
                    ord: 0,
                    outcome: EvidenceMatchInput::Matched {
                        event_id: EventId::from_raw("ev-r3"),
                    },
                },
                1_100,
            )
            .unwrap(),
        VerifyEvidenceOutcome::Promoted { .. }
    ));

    // Mutate ev-r3 so the binding genuinely drifts, then turn Unmatched ->
    // revokes verbatim, AND MUST preserve `event_id = 'ev-r3'`!
    store
        .connection()
        .execute(
            "UPDATE events SET author_kind = 'agent' WHERE id = 'ev-r3'",
            [],
        )
        .unwrap();
    assert!(matches!(
        store
            .apply_evidence_verification(
                &ApplyEvidenceVerificationRequest {
                    version_id: vid.clone(),
                    ord: 0,
                    outcome: EvidenceMatchInput::Unmatched,
                },
                1_200,
            )
            .unwrap(),
        VerifyEvidenceOutcome::RevokedNonMatch { .. }
    ));
    let (st_before, eid_before): (String, Option<String>) = store
        .connection()
        .query_row(
            "SELECT source_state, event_id FROM memory_evidence WHERE version_id = ?1 AND ord = 0",
            [vid.as_str()],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!(st_before, "unmatched");
    assert_eq!(eid_before.as_deref(), Some("ev-r3"));

    // Deleting event E now triggers `events_purge_evidence` and wipes all evidence fields!
    store
        .connection()
        .execute("DELETE FROM events WHERE id = 'ev-r3'", [])
        .unwrap();
    let (st_after, eid_after, quote_after): (String, Option<String>, Option<String>) = store
        .connection()
        .query_row(
            "SELECT source_state, event_id, quote FROM memory_evidence WHERE version_id = ?1 AND ord = 0",
            [vid.as_str()],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .unwrap();
    assert_eq!(st_after, "purged");
    assert_eq!(eid_after, None);
    assert_eq!(quote_after, None);
}

#[test]
fn m1_49_written_duplicate_and_idempotent_replay_share_version_state() {
    let mut store = setup_r3_store();
    let (mid, v1, _) = unwrap_written(
        store
            .remember(&base_project_req("p1", "V1", "Body 1"), 1_000)
            .unwrap(),
    );
    approve_head(&mut store, &mid, &v1, 1_100);

    let mut upd2 = base_project_req("p1", "V2", "Body 2");
    upd2.memory_id = Some(mid.clone());
    upd2.expected_version = Some(v1.clone());
    upd2.idempotency_key = Some("k-v2".into());

    let written_state = match store.remember(&upd2, 1_200).unwrap() {
        RememberOutcome::Written { state, .. } => state,
        other => panic!("expected Written, got {other:?}"),
    };
    assert_eq!(written_state.memory_id, mid);
    assert!(written_state.is_head);
    assert_eq!(written_state.head_state, HeadState::Proposed);
    assert!(!written_state.is_effective);
    assert_eq!(written_state.effective_version_id, Some(v1));
    assert_eq!(
        written_state.effective_basis,
        Some(EffectiveBasis::HumanApproved)
    );

    assert_eq!(
        store.remember(&upd2, 1_250).unwrap(),
        RememberOutcome::IdempotentReplay(written_state.clone())
    );
    let mut dup2 = upd2;
    dup2.idempotency_key = None;
    assert_eq!(
        store.remember(&dup2, 1_260).unwrap(),
        RememberOutcome::Duplicate(written_state)
    );
}

#[test]
fn m1_50_clock_rollback_cannot_reopen_dismissed_archive_proposal() {
    let mut store = setup_r3_store();
    let (mid, vid, _) = unwrap_written(
        store
            .remember(&base_project_req("p1", "Rule", "Body"), 1_000)
            .unwrap(),
    );
    approve_head(&mut store, &mid, &vid, 1_100);

    let arch_req = ArchiveRequest {
        memory_id: mid.clone(),
        actor: WriteActor::Agent,
        expected_version: Some(vid),
        reason: "obsolete".into(),
    };
    assert!(matches!(
        store.archive(&arch_req, 2_100).unwrap(),
        ArchiveOutcome::ProposedArchive { .. }
    ));

    // Clock rolls backwards when human dismisses the archive proposal!
    assert!(matches!(
        store.dismiss_archive(&mid, Some("keep"), 2_000).unwrap(),
        DismissArchiveOutcome::Dismissed { .. }
    ));

    // Proposal MUST be closed despite earlier timestamp (ordered by autoincrement `seq`).
    assert_eq!(
        store
            .list_pending_reviews(&PendingReviewFilter::default())
            .unwrap()
            .len(),
        0
    );
    // A new archive proposal at an even earlier timestamp succeeds (not AlreadyProposed).
    assert!(matches!(
        store.archive(&arch_req, 1_900).unwrap(),
        ArchiveOutcome::ProposedArchive { .. }
    ));
}

#[test]
fn m1_51_concurrent_first_open_and_immediate_write_transactions_succeed() {
    let dir = tempdir().unwrap();
    let db_path = dir.path().join("concurrent.db");
    let barrier = Arc::new(Barrier::new(4));

    let mut handles = Vec::new();
    for _ in 0..4 {
        let p = db_path.clone();
        let b = Arc::clone(&barrier);
        handles.push(thread::spawn(move || {
            b.wait();
            let store = TruthStore::open(&p).expect("concurrent first open must not race on DDL");
            (
                store.schema_version().unwrap(),
                store.store_id().unwrap(),
                store.integrity_check().unwrap(),
            )
        }));
    }

    let results: Vec<(u32, String, bool)> = handles
        .into_iter()
        .map(|h| h.join().expect("thread panicked"))
        .collect();
    let first_id = &results[0].1;
    for (ver, sid, ok) in &results {
        assert_eq!(*ver, STORE_SCHEMA_VERSION);
        assert_eq!(sid, first_id);
        assert!(*ok);
    }

    // Two connections writing concurrently via IMMEDIATE transactions serialize cleanly.
    let mut s1 = TruthStore::open(&db_path).unwrap();
    insert_project(&s1, "p1");
    let mut s2 = TruthStore::open(&db_path).unwrap();
    let b2 = Arc::new(Barrier::new(2));
    let b2_c = Arc::clone(&b2);
    let t = thread::spawn(move || {
        b2_c.wait();
        for i in 0..10 {
            let req = base_project_req("p1", &format!("T2-{i}"), &format!("Body 2-{i}"));
            unwrap_written(s2.remember(&req, 2_000 + i).unwrap());
        }
    });
    b2.wait();
    for i in 0..10 {
        let req = base_project_req("p1", &format!("T1-{i}"), &format!("Body 1-{i}"));
        unwrap_written(s1.remember(&req, 1_000 + i).unwrap());
    }
    t.join().unwrap();
    let count: i64 = s1
        .connection()
        .query_row("SELECT count(*) FROM memories", [], |r| r.get(0))
        .unwrap();
    assert_eq!(count, 20);
}

#[test]
fn m1_52_schema_constraints_handoff_reverse_order_denial_array_and_purged_nulls() {
    let store = setup_r3_store();
    let conn = store.connection();

    // 1. Reverse order inside deferred FK tx: version(expires_at=NULL) first, then handoff memory.
    let rev_handoff = conn.execute_batch(
        "BEGIN;
         INSERT INTO memory_versions(id, memory_id, category, stance, title, body, reason, author_kind, device_id, expires_at, recorded_at, redactor_version, content_hash, dedupe_hash)
         VALUES ('vh1', 'mh1', 'fact', 'affirmed', 'T', 'B', 'r', 'agent', 'd1', NULL, 1000, 4, X'01', X'01');
         INSERT INTO memories(id, scope, project_id, lifecycle, head_version_id, head_state, created_at)
         VALUES ('mh1', 'project', 'p1', 'handoff', 'vh1', 'proposed', 1000);
         COMMIT;",
    );
    assert!(rev_handoff.is_err());
    let _ = conn.execute_batch("ROLLBACK;");

    // Seed a valid memory + version for evidence CHECK tests.
    conn.execute_batch(
        "BEGIN;
         INSERT INTO memories(id, scope, project_id, lifecycle, head_version_id, head_state, created_at)
         VALUES ('m_chk', 'project', 'p1', 'durable', 'v_chk', 'proposed', 1000);
         INSERT INTO memory_versions(id, memory_id, category, stance, title, body, reason, author_kind, device_id, recorded_at, redactor_version, content_hash, dedupe_hash)
         VALUES ('v_chk', 'm_chk', 'fact', 'affirmed', 'T', 'B', 'r', 'agent', 'd1', 1000, 4, X'02', X'02');
         COMMIT;",
    )
    .unwrap();

    // 2. Non-array JSON in `denial_reasons` must fail CHECK.
    for bad_json in ["{}", "123", "\"str\"", "true"] {
        assert!(
            conn.execute(
                "INSERT INTO memory_evidence(version_id, ord, source_state, denial_reasons)
                 VALUES ('v_chk', 0, 'unmatched', ?1)",
                [bad_json],
            )
            .is_err(),
            "expected CHECK failure for denial_reasons={bad_json}"
        );
    }

    // 3. `purged` row retaining event_id, denial_reasons, gate_version, or stale_reviewed_at fails CHECK.
    assert!(
        conn.execute(
            "INSERT INTO memory_evidence(version_id, ord, source_state, event_id)
             VALUES ('v_chk', 1, 'purged', 'ev-r3')",
            [],
        )
        .is_err()
    );
    assert!(
        conn.execute(
            "INSERT INTO memory_evidence(version_id, ord, source_state, denial_reasons)
             VALUES ('v_chk', 2, 'purged', '[]')",
            [],
        )
        .is_err()
    );
    assert!(
        conn.execute(
            "INSERT INTO memory_evidence(version_id, ord, source_state, gate_version)
             VALUES ('v_chk', 3, 'purged', 2)",
            [],
        )
        .is_err()
    );
    assert!(
        conn.execute(
            "INSERT INTO memory_evidence(version_id, ord, source_state, stale_reviewed_at)
             VALUES ('v_chk', 4, 'purged', 1000)",
            [],
        )
        .is_err()
    );
}

#[test]
fn m1_53_read_only_connection_enforces_pragmas_and_rejects_future_schema_version() {
    let dir = tempdir().unwrap();
    let db_path = dir.path().join("ro.db");

    let rw = TruthStore::open(&db_path).unwrap();
    let ro = TruthStore::open_read_only(&db_path).unwrap();
    let fk: i64 = ro
        .connection()
        .pragma_query_value(None, "foreign_keys", |r| r.get(0))
        .unwrap();
    let sd: i64 = ro
        .connection()
        .pragma_query_value(None, "secure_delete", |r| r.get(0))
        .unwrap();
    let bt: i64 = ro
        .connection()
        .pragma_query_value(None, "busy_timeout", |r| r.get(0))
        .unwrap();
    assert_eq!(fk, 1);
    assert_eq!(sd, 1);
    assert_eq!(bt, 5000);
    drop(ro);

    // Bump schema version above STORE_SCHEMA_VERSION -> open_read_only MUST reject it!
    rw.connection()
        .pragma_update(None, "user_version", 999u32)
        .unwrap();
    drop(rw);

    match TruthStore::open_read_only(&db_path) {
        Err(StoreError::UnsupportedSchemaVersion { found: 999 }) => {}
        Err(other) => panic!("expected UnsupportedSchemaVersion(999), got {other:?}"),
        Ok(_) => panic!("expected UnsupportedSchemaVersion(999), got Ok"),
    }
}

#[test]
fn m1_r3_dismiss_by_session_includes_archived_and_superseded_proposed_heads() {
    let mut store = setup_r3_store();

    let mut r_arch = base_project_req("p1", "Archived prop", "B1");
    r_arch.native_session_id = Some("sess-bad".into());
    let (m_arch, _, _) = unwrap_written(store.remember(&r_arch, 1_000).unwrap());
    assert!(matches!(
        store
            .archive(
                &ArchiveRequest {
                    memory_id: m_arch.clone(),
                    actor: WriteActor::Human,
                    expected_version: None,
                    reason: "arch".into(),
                },
                1_100,
            )
            .unwrap(),
        ArchiveOutcome::Archived { .. }
    ));

    let mut r_sup = base_project_req("p1", "Superseded prop", "B2");
    r_sup.native_session_id = Some("sess-bad".into());
    let (m_sup, _, _) = unwrap_written(store.remember(&r_sup, 1_200).unwrap());
    let mut r_rep = base_project_req("p1", "Replacer", "B3");
    r_rep.native_session_id = Some("sess-good".into());
    r_rep.supersedes_memory_id = Some(m_sup.clone());
    unwrap_written(store.remember(&r_rep, 1_300).unwrap());

    match store
        .dismiss_by_session("claude_code", "sess-bad", Some("bad sess"), 1_400)
        .unwrap()
    {
        BatchDismissOutcome::Completed {
            dismissed_count,
            memory_ids,
            ..
        } => {
            assert_eq!(dismissed_count, 2);
            assert!(memory_ids.contains(&m_arch));
            assert!(memory_ids.contains(&m_sup));
        }
        other @ BatchDismissOutcome::ValidationFailed(_) => panic!("unexpected: {other:?}"),
    }

    // Restoring both must NOT resurrect them as pending proposals!
    assert!(matches!(
        store.restore(&m_arch, None, 1_500).unwrap(),
        RestoreOutcome::Restored { .. }
    ));
    assert!(matches!(
        store.restore(&m_sup, None, 1_550).unwrap(),
        RestoreOutcome::Restored { .. }
    ));
    let pending = store
        .list_pending_reviews(&PendingReviewFilter::default())
        .unwrap();
    assert!(!pending.iter().any(|i| i.memory_id == m_arch));
    assert!(!pending.iter().any(|i| i.memory_id == m_sup));
}

// --- Part C1 Dedicated Mutation-Killing Regression Tests ---

#[test]
fn m1_c1_bootstrap_reads_effective_title_and_body_never_proposed_head() {
    let mut store = setup_r3_store();
    let (mid, v1, _) = unwrap_written(
        store
            .remember(
                &base_project_req("p1", "APPROVED_V1_TITLE", "APPROVED_V1_BODY"),
                1_000,
            )
            .unwrap(),
    );
    approve_head(&mut store, &mid, &v1, 1_100);

    let mut upd2 = base_project_req("p1", "UNAPPROVED_V2_TITLE", "UNAPPROVED_V2_BODY");
    upd2.memory_id = Some(mid.clone());
    upd2.expected_version = Some(v1);
    unwrap_written(store.remember(&upd2, 1_200).unwrap());

    let cands = store
        .query_bootstrap_candidates(
            &BootstrapQuery {
                project_id: Some(ProjectId::from_raw("p1")),
            },
            1_300,
        )
        .unwrap();
    assert_eq!(cands.len(), 1);
    assert_eq!(cands[0].id, mid.as_str());
    assert_eq!(cands[0].title, "APPROVED_V1_TITLE");
    assert_eq!(cands[0].body, "APPROVED_V1_BODY");

    let rendered = render_bootstrap(&cands, 4_000, 1_300);
    assert!(rendered.contains("APPROVED_V1_TITLE"));
    assert!(rendered.contains("APPROVED_V1_BODY"));
    assert!(!rendered.contains("UNAPPROVED_V2_TITLE"));
    assert!(!rendered.contains("UNAPPROVED_V2_BODY"));
}

#[test]
fn m1_c1_bootstrap_valid_from_and_valid_to_exact_half_open_boundaries() {
    let mut store = setup_r3_store();
    let mut req = base_project_req("p1", "Windowed", "Valid in [5000, 10000)");
    req.valid_from = Some(5_000);
    req.valid_to = Some(10_000);
    let (mid, vid, _) = unwrap_written(store.remember(&req, 1_000).unwrap());
    approve_head(&mut store, &mid, &vid, 1_100);

    let query = BootstrapQuery {
        project_id: Some(ProjectId::from_raw("p1")),
    };
    assert_eq!(
        store
            .query_bootstrap_candidates(&query, 4_999)
            .unwrap()
            .len(),
        0
    );
    assert_eq!(
        store
            .query_bootstrap_candidates(&query, 5_000)
            .unwrap()
            .len(),
        1
    );
    assert_eq!(
        store
            .query_bootstrap_candidates(&query, 9_999)
            .unwrap()
            .len(),
        1
    );
    assert_eq!(
        store
            .query_bootstrap_candidates(&query, 10_000)
            .unwrap()
            .len(),
        0
    );
}

#[test]
fn m1_c1_bootstrap_verbatim_render_checks_provider_and_unknown_session_project() {
    // Subcase A: render-time provider consistency check.
    let mut store_a = setup_r3_store();
    let mut req_a = base_project_req("p1", "Prov", VERBATIM_Q);
    req_a.quote = Some(VERBATIM_Q.into());
    let (_, vid_a, _) = unwrap_written(store_a.remember(&req_a, 1_000).unwrap());
    assert!(matches!(
        store_a
            .apply_evidence_verification(
                &ApplyEvidenceVerificationRequest {
                    version_id: vid_a,
                    ord: 0,
                    outcome: EvidenceMatchInput::Matched {
                        event_id: EventId::from_raw("ev-r3"),
                    },
                },
                1_050,
            )
            .unwrap(),
        VerifyEvidenceOutcome::Promoted { .. }
    ));
    assert!(render_p1(&store_a, 1_100).contains(VERBATIM_Q));

    // Mutate ONLY `events.provider` (leaving `sessions.provider = 'claude_code'`, stamp, text,
    // author, window, and project intact) so ONLY the `ev.provider != ver_provider` check catches it!
    store_a
        .connection()
        .execute(
            "UPDATE events SET provider = 'codex' WHERE id = 'ev-r3'",
            [],
        )
        .unwrap();
    assert_eq!(render_p1(&store_a, 1_200), "");

    // Subcase B: unknown-session (native_session_id = None) project check at render time.
    let mut store_b = TruthStore::open_in_memory().unwrap();
    insert_project(&store_b, "p1");
    insert_project(&store_b, "p2");
    insert_session_event(
        &store_b,
        &EventSeed {
            id: "ev-ns",
            dedupe_key: "dk-ns",
            provider: "claude_code",
            native_session_id: "sess-ns",
            project_id: Some("p1"),
            role: TranscriptRole::User,
            author_kind: AuthorKind::Human,
            text: VERBATIM_Q,
            quoted_spans: &[],
            occurred_at: Some(1_000),
        },
    );
    let mut req_b = base_project_req("p1", "NoSess", VERBATIM_Q);
    req_b.native_session_id = None;
    req_b.quote = Some(VERBATIM_Q.into());
    let (_, vid_b, _) = unwrap_written(store_b.remember(&req_b, 1_000).unwrap());
    assert!(matches!(
        store_b
            .apply_evidence_verification(
                &ApplyEvidenceVerificationRequest {
                    version_id: vid_b,
                    ord: 0,
                    outcome: EvidenceMatchInput::Matched {
                        event_id: EventId::from_raw("ev-ns"),
                    },
                },
                1_050,
            )
            .unwrap(),
        VerifyEvidenceOutcome::Promoted { .. }
    ));
    assert!(render_p1(&store_b, 1_100).contains(VERBATIM_Q));

    // Reassign the unknown-session event's session from p1 -> p2: render MUST exclude it!
    store_b
        .connection()
        .execute("UPDATE sessions SET project_id = 'p2'", [])
        .unwrap();
    assert_eq!(render_p1(&store_b, 1_200), "");
}

#[test]
fn m1_c1_idempotent_replay_and_cross_memory_dedupe_report_is_head_false_when_superseded_by_v2() {
    let mut store = setup_r3_store();
    let mut create_v1 = base_project_req("p1", "V1", "Unique body for v1");
    create_v1.idempotency_key = Some("idem-create-v1".into());
    let (mid, v1, _) = unwrap_written(store.remember(&create_v1, 1_000).unwrap());
    approve_head(&mut store, &mid, &v1, 1_100);

    // Propose v2 so head=v2/proposed while effective=v1/human_approved.
    let mut upd2 = base_project_req("p1", "V2", "Body v2");
    upd2.memory_id = Some(mid.clone());
    upd2.expected_version = Some(v1.clone());
    unwrap_written(store.remember(&upd2, 1_200).unwrap());

    let expected = RememberVersionState {
        memory_id: mid,
        version_id: v1.clone(),
        is_head: false,
        head_state: HeadState::Proposed,
        is_effective: true,
        effective_version_id: Some(v1),
        effective_basis: Some(EffectiveBasis::HumanApproved),
    };

    // 1. Replay original create request via idempotency key -> is_head MUST be false!
    assert_eq!(
        store.remember(&create_v1, 1_250).unwrap(),
        RememberOutcome::IdempotentReplay(expected.clone())
    );

    // 2. Replay original create request WITHOUT idempotency key -> hits `find_any_active_dedupe`,
    //    where is_head MUST also be false!
    let mut no_key_v1 = create_v1;
    no_key_v1.idempotency_key = None;
    assert_eq!(
        store.remember(&no_key_v1, 1_260).unwrap(),
        RememberOutcome::Duplicate(expected)
    );
}

#[test]
fn m1_c1_apply_supersede_records_target_change_log_for_immediate_and_approve() {
    let mut store = setup_r3_store();

    // Immediate supersede: target A must get a change_log row.
    let (ma, _, seq_a) = unwrap_written(
        store
            .remember(&base_project_req("p1", "A", "Body A"), 1_000)
            .unwrap(),
    );
    let mut req_b = base_project_req("p1", "B", "Body B");
    req_b.supersedes_memory_id = Some(ma.clone());
    unwrap_written(store.remember(&req_b, 1_100).unwrap());
    let a_ups_after: i64 = store
        .connection()
        .query_row(
            "SELECT count(*) FROM change_log
             WHERE entity = 'memory' AND entity_id = ?1 AND op = 'upsert' AND seq > ?2",
            params![ma.as_str(), seq_a],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(a_ups_after, 1);

    // Approve-time supersede: target C must get a change_log row when D is approved with Apply.
    let (mc, vc, _) = unwrap_written(
        store
            .remember(&base_project_req("p1", "C", "Body C"), 2_000)
            .unwrap(),
    );
    approve_head(&mut store, &mc, &vc, 2_100);

    let mut req_d = base_project_req("p1", "D", "Body D");
    req_d.supersedes_memory_id = Some(mc.clone());
    let (md, vd, seq_d_create) = unwrap_written(store.remember(&req_d, 2_200).unwrap());

    let vd_digest = version_content_hash(&store, &vd);
    assert!(matches!(
        store
            .approve(
                &md,
                &vd,
                &vd_digest,
                Some(&SupersedeDecision::Apply {
                    expected_target_effective_version: Some(vc),
                }),
                None,
                2_300,
            )
            .unwrap(),
        ApproveOutcome::Approved {
            superseded_memory_id: Some(_),
            ..
        }
    ));

    let c_ups_after: i64 = store
        .connection()
        .query_row(
            "SELECT count(*) FROM change_log
             WHERE entity = 'memory' AND entity_id = ?1 AND op = 'upsert' AND seq > ?2",
            params![mc.as_str(), seq_d_create],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(c_ups_after, 1);
}

#[test]
fn m1_c1_human_approved_with_pending_evidence_turning_unmatched_stays_quiet() {
    let mut store = setup_r3_store();
    let mut req = base_project_req("p1", "Approved Pending", VERBATIM_Q);
    req.quote = Some(VERBATIM_Q.into());
    let (mid, vid, _) = unwrap_written(store.remember(&req, 1_000).unwrap());

    // Approve while evidence is still `pending` (never matched!).
    approve_head(&mut store, &mid, &vid, 1_100);

    // Later daemon marks evidence `unmatched`: MUST NOT trigger a review prompt!
    assert!(matches!(
        store
            .apply_evidence_verification(
                &ApplyEvidenceVerificationRequest {
                    version_id: vid,
                    ord: 0,
                    outcome: EvidenceMatchInput::Unmatched,
                },
                1_200,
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
fn m1_c1_review_actor_check_constraints_enforced_by_sqlite() {
    let mut store = setup_r3_store();
    let (mid, vid, _) = unwrap_written(
        store
            .remember(&base_project_req("p1", "Check", "Body"), 1_000)
            .unwrap(),
    );
    let digest = version_content_hash(&store, &vid);
    let conn = store.connection();

    for (rid, action, bad_actor) in [
        ("r-bad-1", "auto_verify", "human"),
        ("r-bad-2", "auto_verify", "agent"),
        ("r-bad-3", "revoke", "agent"),
        ("r-bad-4", "apply_supersede", "daemon"),
        ("r-bad-5", "decline_supersede", "agent"),
    ] {
        assert!(
            conn.execute(
                "INSERT INTO memory_reviews(id, memory_id, version_id, action, actor, content_hash, recorded_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, 1500)",
                params![rid, mid.as_str(), vid.as_str(), action, bad_actor, digest.as_slice()],
            )
            .is_err(),
            "expected CHECK failure for action={action}, actor={bad_actor}"
        );
    }
}
