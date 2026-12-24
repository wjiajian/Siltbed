//! Round-2 store regression tests (M1-27 through M1-34) and Group-D mutation guards.

use rusqlite::params;
use siltbed_core::bootstrap::render_bootstrap;
use siltbed_core::ids::{EventId, MemoryId, ProjectId, VersionId};
use siltbed_core::model::{AuthorKind, EffectiveBasis, HeadState, Lifecycle, Scope, SourceState};
use siltbed_core::trust::WriteActor;

use super::{
    approve_head, assert_zero_writes, base_project_req, capture_state, insert_event,
    insert_project, insert_project_with_egress, sha256_bytes, unwrap_written, version_content_hash,
};
use crate::types::{
    ApplyEvidenceVerificationRequest, EvidenceMatchInput, RecheckEvidenceOutcome,
    SourceMismatchReason, VerifyEvidenceOutcome,
};
use crate::{
    ApproveOutcome, ArchiveOutcome, ArchiveRequest, BootstrapQuery, DismissArchiveOutcome,
    DismissOutcome, PendingReviewFilter, PinOutcome, RememberOutcome, RememberVersionState,
    RestoreOutcome, SupersedeDecision, TruthStore, ValidationFailure,
};

const VERBATIM_Q: &str = "Always run all tests.";

fn setup_r2_store() -> TruthStore {
    let store = TruthStore::open_in_memory().unwrap();
    insert_project(&store, "p1");
    insert_project_with_egress(&store, "p2", true);
    insert_event(&store, "ev-r2", "dk-r2", AuthorKind::Human, VERBATIM_Q, &[]);
    store
}

fn render_p1_bootstrap(store: &TruthStore, now_ms: i64) -> String {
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
fn m1_27_source_drift_after_promotion_revokes_and_hides_from_bootstrap() {
    let drifts = [
        (
            "occurred_at_out_of_window",
            "UPDATE events SET occurred_at = 99999999 WHERE id = 'ev-r2'",
            SourceMismatchReason::OutsideTimeWindow,
        ),
        (
            "session_reassigned_other_project",
            "UPDATE sessions SET project_id = 'p2'",
            SourceMismatchReason::ProjectMismatch,
        ),
        (
            "session_link_deleted",
            "DELETE FROM session_events",
            SourceMismatchReason::SessionMismatch,
        ),
        (
            "event_text_changed_without_hash_update",
            "UPDATE events SET text = 'Always skip tests!!!.' WHERE id = 'ev-r2'",
            SourceMismatchReason::QuoteNotFoundInEvent,
        ),
        (
            "author_downgraded_to_agent",
            "UPDATE events SET author_kind = 'agent' WHERE id = 'ev-r2'",
            SourceMismatchReason::NotHumanAuthor,
        ),
    ];

    for (label, sql, expected_reason) in drifts {
        let mut store = setup_r2_store();
        let mut req = base_project_req("p1", "Rule", VERBATIM_Q);
        req.quote = Some(VERBATIM_Q.into());
        let (mid, vid, _) = unwrap_written(store.remember(&req, 1_000).unwrap());

        assert!(matches!(
            store
                .apply_evidence_verification(
                    &ApplyEvidenceVerificationRequest {
                        version_id: vid.clone(),
                        ord: 0,
                        outcome: EvidenceMatchInput::Matched {
                            event_id: EventId::from_raw("ev-r2"),
                        },
                    },
                    1_100,
                )
                .unwrap(),
            VerifyEvidenceOutcome::Promoted { .. }
        ));
        assert!(matches!(
            store.pin(&mid, None, 1_200).unwrap(),
            PinOutcome::Pinned { .. }
        ));

        store.connection().execute(sql, []).unwrap();

        // Render-time check immediately excludes drifted verbatim BEFORE re-verification!
        assert_eq!(
            render_p1_bootstrap(&store, 2_000),
            "",
            "{label}: bootstrap must skip drifted verbatim before re-verify"
        );

        // Re-verification atomically revokes human_verbatim and clears pin!
        match store
            .apply_evidence_verification(
                &ApplyEvidenceVerificationRequest {
                    version_id: vid,
                    ord: 0,
                    outcome: EvidenceMatchInput::Matched {
                        event_id: EventId::from_raw("ev-r2"),
                    },
                },
                1_300,
            )
            .unwrap()
        {
            VerifyEvidenceOutcome::RevokedSourceMismatch { reason, .. } => {
                assert_eq!(reason, expected_reason, "{label}: mismatch reason");
            }
            other => panic!("{label}: expected RevokedSourceMismatch, got {other:?}"),
        }

        let (eff, pin, hs): (Option<String>, Option<i64>, String) = store
            .connection()
            .query_row(
                "SELECT effective_version_id, pinned_at, head_state FROM memories WHERE id = ?1",
                [mid.as_str()],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .unwrap();
        assert_eq!(eff, None, "{label}: effective must be revoked");
        assert_eq!(pin, None, "{label}: pin must be cleared on revoke");
        assert_eq!(
            hs, "proposed",
            "{label}: head_state must return to proposed"
        );
        assert_eq!(render_p1_bootstrap(&store, 2_000), "");
    }
}

fn remember_superseding(
    store: &mut TruthStore,
    title: &str,
    target: &MemoryId,
    now_ms: i64,
) -> (MemoryId, VersionId) {
    let mut req = base_project_req("p1", title, &format!("Body {title}"));
    req.supersedes_memory_id = Some(target.clone());
    let (m, v, _) = unwrap_written(store.remember(&req, now_ms).unwrap());
    (m, v)
}

#[test]
fn m1_28_m1_29_declined_third_party_and_deleted_supersede_lifecycle() {
    let mut store = setup_r2_store();
    let (ma, va, _) = unwrap_written(
        store
            .remember(&base_project_req("p1", "A", "Body A"), 1_000)
            .unwrap(),
    );
    approve_head(&mut store, &ma, &va, 1_100);

    // B supersedes A -> human declines supersede.
    let (mb, vb) = remember_superseding(&mut store, "B", &ma, 1_200);
    let digest_b = version_content_hash(&store, &vb);
    assert!(matches!(
        store
            .approve(
                &mb,
                &vb,
                &digest_b,
                Some(&SupersedeDecision::Decline),
                None,
                1_300
            )
            .unwrap(),
        ApproveOutcome::Approved {
            superseded_memory_id: None,
            supersede_declined: true,
            ..
        }
    ));

    // M1-29: Declined edge B->A is NOT active, so reverse supersede A->B must NOT hit SupersedeCycle!
    let mut rev_a = base_project_req("p1", "A v2", "Body A v2");
    rev_a.memory_id = Some(ma.clone());
    rev_a.expected_version = Some(va.clone());
    rev_a.supersedes_memory_id = Some(mb.clone());
    let (_, va2, _) = unwrap_written(store.remember(&rev_a, 1_400).unwrap());
    assert!(matches!(
        store.dismiss(&ma, &va2, None, 1_450).unwrap(),
        DismissOutcome::Dismissed { .. }
    ));

    // C and D both propose superseding A; C applies supersede on A.
    let (mc, vc) = remember_superseding(&mut store, "C", &ma, 1_500);
    let (md, vd) = remember_superseding(&mut store, "D", &ma, 1_550);

    let digest_c = version_content_hash(&store, &vc);
    let apply_a = SupersedeDecision::Apply {
        expected_target_effective_version: Some(va),
    };
    assert!(matches!(
        store
            .approve(&mc, &vc, &digest_c, Some(&apply_a), None, 1_600)
            .unwrap(),
        ApproveOutcome::Approved {
            superseded_memory_id: Some(_),
            ..
        }
    ));

    // M1-28: B already declined supersede -> re-approving B with `None` succeeds (no conflict!).
    assert!(matches!(
        store
            .approve(&mb, &vb, &digest_b, None, None, 1_650)
            .unwrap(),
        ApproveOutcome::Approved {
            superseded_memory_id: None,
            supersede_declined: false,
            ..
        }
    ));

    // M1-28 & M1-63: D targets A (now superseded by C): Apply -> Conflict(snap) (zero writes), Decline -> Approved!
    let digest_d = version_content_hash(&store, &vd);
    let before_conflict = capture_state(&store);
    let conflict = store
        .approve(&md, &vd, &digest_d, Some(&apply_a), None, 1_700)
        .unwrap();
    assert!(matches!(
        conflict,
        ApproveOutcome::SupersedeConflict(ref snap) if snap.memory_id == ma && snap.superseded_by == Some(mc.clone())
    ));
    assert_zero_writes(&store, &before_conflict);
    assert!(matches!(
        store
            .approve(
                &md,
                &vd,
                &digest_d,
                Some(&SupersedeDecision::Decline),
                None,
                1_750
            )
            .unwrap(),
        ApproveOutcome::Approved {
            superseded_memory_id: None,
            supersede_declined: true,
            ..
        }
    ));

    // Restoring A does not make already-active C reappear in pending reviews.
    assert!(matches!(
        store.restore(&ma, None, 1_800).unwrap(),
        RestoreOutcome::Restored { .. }
    ));
    let pending = store
        .list_pending_reviews(&PendingReviewFilter::default())
        .unwrap();
    assert!(!pending.iter().any(|item| item.memory_id == mc));
}

#[test]
fn m1_28_deleted_supersede_target_unblocks_approve_and_clears_pending_supersede() {
    let mut store = setup_r2_store();
    let (ma, va, _) = unwrap_written(
        store
            .remember(&base_project_req("p1", "Target A", "Body A"), 1_000)
            .unwrap(),
    );
    approve_head(&mut store, &ma, &va, 1_100);

    let mut req_b = base_project_req("p1", "Superseder B", VERBATIM_Q);
    req_b.quote = Some(VERBATIM_Q.into());
    req_b.supersedes_memory_id = Some(ma.clone());
    let (mb, vb, _) = unwrap_written(store.remember(&req_b, 1_200).unwrap());

    // Simulate M2 purge deleting target A.
    store
        .connection()
        .execute("DELETE FROM memories WHERE id = ?1", [ma.as_str()])
        .unwrap();

    let pending = store
        .list_pending_reviews(&PendingReviewFilter::default())
        .unwrap();
    let item_b = pending.iter().find(|i| i.memory_id == mb).unwrap();
    assert_eq!(item_b.pending_supersede, None);

    // Approving B without a SupersedeDecision succeeds cleanly (target gone = no supersede).
    let vb_digest = version_content_hash(&store, &vb);
    assert!(matches!(
        store
            .approve(&mb, &vb, &vb_digest, None, None, 1_300)
            .unwrap(),
        ApproveOutcome::Approved {
            superseded_memory_id: None,
            supersede_declined: false,
            ..
        }
    ));
}

#[test]
fn m1_30_duplicate_and_idempotent_replay_describe_returned_version() {
    let mut store = setup_r2_store();
    let (mid, v1, _) = unwrap_written(
        store
            .remember(&base_project_req("p1", "V1", "Body 1"), 1_000)
            .unwrap(),
    );
    approve_head(&mut store, &mid, &v1, 1_100);

    // Propose v2 while v1 remains effective.
    let mut upd2 = base_project_req("p1", "V2", "Body 2");
    upd2.memory_id = Some(mid.clone());
    upd2.expected_version = Some(v1.clone());
    upd2.idempotency_key = Some("idem-v2".into());
    let (_, v2, _) = unwrap_written(store.remember(&upd2, 1_200).unwrap());

    // Replay v2 via idempotency key: v2 IS head, NOT effective (even though memory has v1 effective!).
    let expected_v2_state = RememberVersionState {
        memory_id: mid.clone(),
        version_id: v2.clone(),
        is_head: true,
        head_state: HeadState::Proposed,
        is_effective: false,
        effective_version_id: Some(v1),
        effective_basis: Some(EffectiveBasis::HumanApproved),
    };
    let before = capture_state(&store);
    assert_eq!(
        store.remember(&upd2, 1_250).unwrap(),
        RememberOutcome::IdempotentReplay(expected_v2_state.clone())
    );

    // Replay v2 via dedupe (without key): same version-scoped flags!
    let mut dup2 = upd2.clone();
    dup2.idempotency_key = None;
    assert_eq!(
        store.remember(&dup2, 1_260).unwrap(),
        RememberOutcome::Duplicate(expected_v2_state)
    );
    assert_zero_writes(&store, &before);

    // Approve v2, then propose v3 -> replaying v2 via dedupe reports is_head=false, is_effective=true!
    approve_head(&mut store, &mid, &v2, 1_300);
    let mut upd3 = base_project_req("p1", "V3", "Body 3");
    upd3.memory_id = Some(mid.clone());
    upd3.expected_version = Some(v2.clone());
    unwrap_written(store.remember(&upd3, 1_400).unwrap());

    let before_eff_dup = capture_state(&store);
    assert_eq!(
        store.remember(&dup2, 1_450).unwrap(),
        RememberOutcome::Duplicate(RememberVersionState {
            memory_id: mid,
            version_id: v2.clone(),
            is_head: false,
            head_state: HeadState::Proposed,
            is_effective: true,
            effective_version_id: Some(v2),
            effective_basis: Some(EffectiveBasis::HumanApproved),
        })
    );
    assert_zero_writes(&store, &before_eff_dup);
}

#[test]
fn m1_31_repeated_invalidate_on_stale_is_zero_write_noop() {
    let mut store = setup_r2_store();
    let mut req = base_project_req("p1", "Rule", VERBATIM_Q);
    req.quote = Some(VERBATIM_Q.into());
    let (mid, vid, _) = unwrap_written(store.remember(&req, 1_000).unwrap());
    assert!(matches!(
        store
            .apply_evidence_verification(
                &ApplyEvidenceVerificationRequest {
                    version_id: vid.clone(),
                    ord: 0,
                    outcome: EvidenceMatchInput::Matched {
                        event_id: EventId::from_raw("ev-r2"),
                    },
                },
                1_100,
            )
            .unwrap(),
        VerifyEvidenceOutcome::Promoted { .. }
    ));
    approve_head(&mut store, &mid, &vid, 1_200);

    // First event drift + recheck marks stale -> human re-approves -> queue is empty.
    store
        .connection()
        .execute(
            "UPDATE events SET author_kind = 'agent' WHERE id = 'ev-r2'",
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

    // Second recheck on already-stale evidence is a zero-write no-op and never revives review!
    let before = capture_state(&store);
    assert_eq!(
        store.recheck_evidence(&vid, 0, 1_500).unwrap(),
        RecheckEvidenceOutcome::NoChange {
            memory_id: mid,
            version_id: vid,
            source_state: SourceState::Stale,
        }
    );
    assert_zero_writes(&store, &before);
    assert_eq!(
        store
            .list_pending_reviews(&PendingReviewFilter::default())
            .unwrap()
            .len(),
        0
    );
}

#[test]
fn m1_32_approve_non_head_effective_reviews_stale_without_touching_head() {
    let mut store = setup_r2_store();
    let mut req = base_project_req("p1", "V1 Rule", VERBATIM_Q);
    req.quote = Some(VERBATIM_Q.into());
    let (mid, v1, _) = unwrap_written(store.remember(&req, 1_000).unwrap());
    assert!(matches!(
        store
            .apply_evidence_verification(
                &ApplyEvidenceVerificationRequest {
                    version_id: v1.clone(),
                    ord: 0,
                    outcome: EvidenceMatchInput::Matched {
                        event_id: EventId::from_raw("ev-r2"),
                    },
                },
                1_050,
            )
            .unwrap(),
        VerifyEvidenceOutcome::Promoted { .. }
    ));
    approve_head(&mut store, &mid, &v1, 1_100);

    // Mutate event + recheck v1 (stale), then propose v2 and dismiss v2 so head=v2/dismissed, effective=v1.
    store
        .connection()
        .execute(
            "UPDATE events SET text = 'changed', content_hash = X'99' WHERE id = 'ev-r2'",
            [],
        )
        .unwrap();
    assert!(matches!(
        store.recheck_evidence(&v1, 0, 1_200).unwrap(),
        RecheckEvidenceOutcome::MarkedStaleNeedsReview { .. }
    ));
    let mut upd2 = base_project_req("p1", "V2 Dismissed", "Body v2");
    upd2.memory_id = Some(mid.clone());
    upd2.expected_version = Some(v1.clone());
    let (_, v2, _) = unwrap_written(store.remember(&upd2, 1_300).unwrap());
    assert!(matches!(
        store.dismiss(&mid, &v2, Some("nope"), 1_400).unwrap(),
        DismissOutcome::Dismissed { .. }
    ));

    let pending_before = store
        .list_pending_reviews(&PendingReviewFilter::default())
        .unwrap();
    assert_eq!(pending_before.len(), 1);
    assert!(pending_before[0].effective_evidence_stale);
    assert_eq!(pending_before[0].head_version_id, v2);

    // Wrong hash on non-head effective fails with zero writes.
    let before_bad = capture_state(&store);
    assert_eq!(
        store
            .approve(&mid, &v1, &[0xAB; 32], None, None, 1_450)
            .unwrap(),
        ApproveOutcome::ContentHashMismatch
    );
    assert_zero_writes(&store, &before_bad);

    // Approving non-head effective v1 using ONLY public PendingReviewItem.effective_detail
    // clears stale review while leaving head=v2/dismissed intact (M1-32, M1-43)!
    let eff_info = pending_before[0]
        .effective_detail
        .as_ref()
        .expect("effective_detail must be populated on pending review item");
    assert_eq!(eff_info.version_id, v1);
    assert_eq!(eff_info.title, "V1 Rule");
    assert_ne!(eff_info.content_hash, pending_before[0].head_content_hash);
    assert!(matches!(
        store
            .approve(
                &mid,
                &eff_info.version_id,
                &eff_info.content_hash,
                None,
                Some("reviewed v1"),
                1_500
            )
            .unwrap(),
        ApproveOutcome::Approved {
            superseded_memory_id: None,
            supersede_declined: false,
            ..
        }
    ));

    let (hv, hs, ev, eb): (String, String, Option<String>, Option<String>) = store
        .connection()
        .query_row(
            "SELECT head_version_id, head_state, effective_version_id, effective_basis
             FROM memories WHERE id = ?1",
            [mid.as_str()],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )
        .unwrap();
    assert_eq!(hv, v2.as_str());
    assert_eq!(hs, "dismissed");
    assert_eq!(ev.as_deref(), Some(v1.as_str()));
    assert_eq!(eb.as_deref(), Some("human_approved"));
    assert_eq!(
        store
            .list_pending_reviews(&PendingReviewFilter::default())
            .unwrap()
            .len(),
        0
    );
    assert!(render_p1_bootstrap(&store, 2_000).contains("V1 Rule"));
}

#[test]
fn m1_33_unassigned_session_and_global_origin_mismatch_rejected_zero_writes() {
    let mut store = setup_r2_store();

    // Global memory claims origin_project_id=p1, while session belongs to p2 -> ProjectMismatch!
    store
        .connection()
        .execute("UPDATE sessions SET project_id = 'p2'", [])
        .unwrap();
    let mut g_req = base_project_req("p1", "Global", VERBATIM_Q);
    g_req.scope = Scope::Global;
    g_req.project_id = None;
    g_req.origin_project_id = Some(ProjectId::from_raw("p1"));
    g_req.native_session_id = None;
    g_req.quote = Some(VERBATIM_Q.into());
    let (_, gv, _) = unwrap_written(store.remember(&g_req, 1_000).unwrap());

    let before_g = capture_state(&store);
    assert_eq!(
        store
            .apply_evidence_verification(
                &ApplyEvidenceVerificationRequest {
                    version_id: gv,
                    ord: 0,
                    outcome: EvidenceMatchInput::Matched {
                        event_id: EventId::from_raw("ev-r2"),
                    },
                },
                1_100,
            )
            .unwrap(),
        VerifyEvidenceOutcome::SourceMismatch(SourceMismatchReason::ProjectMismatch)
    );
    assert_zero_writes(&store, &before_g);

    // Project memory when session has project_id = NULL (unassigned) -> ProjectMismatch!
    store
        .connection()
        .execute("UPDATE sessions SET project_id = NULL", [])
        .unwrap();
    let mut p_req = base_project_req("p1", "Project unassigned", VERBATIM_Q);
    p_req.quote = Some(VERBATIM_Q.into());
    let (_, pv, _) = unwrap_written(store.remember(&p_req, 1_000).unwrap());

    let before_p = capture_state(&store);
    assert_eq!(
        store
            .apply_evidence_verification(
                &ApplyEvidenceVerificationRequest {
                    version_id: pv,
                    ord: 0,
                    outcome: EvidenceMatchInput::Matched {
                        event_id: EventId::from_raw("ev-r2"),
                    },
                },
                1_100,
            )
            .unwrap(),
        VerifyEvidenceOutcome::SourceMismatch(SourceMismatchReason::ProjectMismatch)
    );
    assert_zero_writes(&store, &before_p);

    // End-to-end store check for M1-38 leaks (fix_AKIA in git_branch + new body syntaxes).
    let sec = ["Zx9", "kQ2vLm8RtY4w"].concat();
    let aws = ["AKIA", "IOSFODNN7EXAMPLE"].concat();
    let goog = ["AIza", &"A".repeat(34), "-"].concat();
    let mut ho = base_project_req("p1", "Handoff", "body");
    ho.lifecycle = Lifecycle::Handoff;
    ho.git_branch = Some(format!("fix_{aws}"));
    ho.body = format!(
        "https://u:abc;{sec}@server/db\npassword={} {sec}\nAuthorization: Bearer {}{sec}\n{goog}\n{{\"密码\":\"{sec}\"}}\npassword=${{PWD:-{sec}}}",
        " ".repeat(20),
        " ".repeat(40),
    );
    let (_, ho_vid, _) = unwrap_written(store.remember(&ho, 1_200).unwrap());
    let (stored_body, stored_branch): (String, Option<String>) = store
        .connection()
        .query_row(
            "SELECT body, git_branch FROM memory_versions WHERE id = ?1",
            [ho_vid.as_str()],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!(stored_branch, None);
    assert!(!stored_body.contains(&sec));
    assert!(!stored_body.contains(&goog));
    assert!(!render_p1_bootstrap(&store, 1_500).contains(&aws));
}

#[test]
fn m1_34_duplicate_agent_archive_proposal_returns_already_proposed_zero_writes() {
    let mut store = setup_r2_store();
    let (mid, vid, _) = unwrap_written(
        store
            .remember(&base_project_req("p1", "Approved", "Body"), 1_000)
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
        store.archive(&arch_req, 1_200).unwrap(),
        ArchiveOutcome::ProposedArchive { .. }
    ));

    // Second proposal while first is still open returns AlreadyProposed with zero writes!
    let before = capture_state(&store);
    assert_eq!(
        store.archive(&arch_req, 1_300).unwrap(),
        ArchiveOutcome::AlreadyProposed
    );
    assert_zero_writes(&store, &before);

    // After human dismisses proposal, a fresh proposal is allowed again.
    assert!(matches!(
        store.dismiss_archive(&mid, Some("keep"), 1_400).unwrap(),
        DismissArchiveOutcome::Dismissed { .. }
    ));
    assert!(matches!(
        store.archive(&arch_req, 1_500).unwrap(),
        ArchiveOutcome::ProposedArchive { .. }
    ));
}

// --- Group D dedicated mutation-killing regression tests ---

#[test]
fn m1_d1_bootstrap_fingerprint_check_catches_content_hash_drift_alone() {
    let mut store = setup_r2_store();
    let mut req = base_project_req("p1", "Rule", VERBATIM_Q);
    req.quote = Some(VERBATIM_Q.into());
    let (_, vid, _) = unwrap_written(store.remember(&req, 1_000).unwrap());

    assert!(matches!(
        store
            .apply_evidence_verification(
                &ApplyEvidenceVerificationRequest {
                    version_id: vid,
                    ord: 0,
                    outcome: EvidenceMatchInput::Matched {
                        event_id: EventId::from_raw("ev-r2"),
                    },
                },
                1_100,
            )
            .unwrap(),
        VerifyEvidenceOutcome::Promoted { .. }
    ));
    assert!(render_p1_bootstrap(&store, 1_200).contains(VERBATIM_Q));

    // Mutate ONLY `events.content_hash` (keep text, author, role, quoted_spans, session, window valid!).
    store
        .connection()
        .execute(
            "UPDATE events SET content_hash = ?1 WHERE id = 'ev-r2'",
            params![sha256_bytes("different-canonical-hash")],
        )
        .unwrap();

    // Only the live `evidence_stamp` comparison in `load_reverified_verbatim_excerpt` catches this!
    assert_eq!(render_p1_bootstrap(&store, 1_300), "");
}

#[test]
fn m1_d2_reapprove_after_declined_supersede_does_not_reprompt_while_target_active() {
    let mut store = setup_r2_store();
    let (ma, va, _) = unwrap_written(
        store
            .remember(&base_project_req("p1", "A", "Body A"), 1_000)
            .unwrap(),
    );
    approve_head(&mut store, &ma, &va, 1_100);

    let mut req_b = base_project_req("p1", "B", "Body B");
    req_b.supersedes_memory_id = Some(ma);
    let (mb, vb, _) = unwrap_written(store.remember(&req_b, 1_200).unwrap());
    let vb_digest = version_content_hash(&store, &vb);

    assert!(matches!(
        store
            .approve(
                &mb,
                &vb,
                &vb_digest,
                Some(&SupersedeDecision::Decline),
                None,
                1_300
            )
            .unwrap(),
        ApproveOutcome::Approved {
            supersede_declined: true,
            ..
        }
    ));

    // Calling approve(B, None) again while target A is STILL active must succeed immediately!
    assert!(matches!(
        store
            .approve(&mb, &vb, &vb_digest, None, Some("re-confirm"), 1_400)
            .unwrap(),
        ApproveOutcome::Approved {
            superseded_memory_id: None,
            supersede_declined: false,
            ..
        }
    ));
}

#[test]
fn m1_d3_clearing_topic_key_to_none_on_update_is_rejected_with_zero_writes() {
    let mut store = setup_r2_store();
    let mut create = base_project_req("p1", "Titled", "Body 1");
    create.topic_key = Some("core/immutable".into());
    let (mid, v1, _) = unwrap_written(store.remember(&create, 1_000).unwrap());

    let before = capture_state(&store);
    let mut clear_topic = base_project_req("p1", "Titled v2", "Body 2");
    clear_topic.memory_id = Some(mid);
    clear_topic.expected_version = Some(v1);
    clear_topic.topic_key = None;
    assert_eq!(
        store.remember(&clear_topic, 1_100).unwrap(),
        RememberOutcome::ValidationFailed(ValidationFailure::ImmutableAttributeChanged)
    );
    assert_zero_writes(&store, &before);
}

#[test]
fn m1_d4_d5_approve_and_invalidate_evidence_not_found_write_zero_rows() {
    let mut store = setup_r2_store();
    let mut req = base_project_req("p1", "Existing", VERBATIM_Q);
    req.quote = Some(VERBATIM_Q.into());
    let (m1, v1, _) = unwrap_written(store.remember(&req, 1_000).unwrap());
    let (m2, v2, _) = unwrap_written(
        store
            .remember(&base_project_req("p1", "Other", "Other body"), 1_050)
            .unwrap(),
    );
    let v2_digest = version_content_hash(&store, &v2);
    let v1_digest = version_content_hash(&store, &v1);

    let before = capture_state(&store);

    // D4: approve NotFound (missing memory, missing version, version belonging to other memory).
    assert_eq!(
        store
            .approve(
                &MemoryId::from_raw("no-such-mem"),
                &v1,
                &v1_digest,
                None,
                None,
                1_100
            )
            .unwrap(),
        ApproveOutcome::NotFound
    );
    assert_eq!(
        store
            .approve(
                &m1,
                &VersionId::from_raw("no-such-ver"),
                &v1_digest,
                None,
                None,
                1_100
            )
            .unwrap(),
        ApproveOutcome::NotFound
    );
    assert_eq!(
        store
            .approve(&m1, &v2, &v2_digest, None, None, 1_100)
            .unwrap(),
        ApproveOutcome::NotFound
    );

    // D5: recheck_evidence NotFound (missing version, missing ord).
    assert_eq!(
        store
            .recheck_evidence(&VersionId::from_raw("no-such-ver"), 0, 1_100)
            .unwrap(),
        RecheckEvidenceOutcome::NotFound
    );
    assert_eq!(
        store.recheck_evidence(&v1, 99, 1_100).unwrap(),
        RecheckEvidenceOutcome::NotFound
    );
    let _ = m2;

    assert_zero_writes(&store, &before);
}
