//! Unit, state-machine, supersede-chain, evidence-verification, and randomized invariant
//! tests for `TruthStore::plan_undo_session` and `TruthStore::undo_session` (`PHASE_1B_PLAN.md` §2.4).
#![allow(clippy::too_many_lines, clippy::similar_names, clippy::type_complexity)]

use std::collections::HashMap;

use rusqlite::params;
use siltbed_core::hash::{DedupeHashInput, dedupe_hash};
use siltbed_core::ids::{MemoryId, VersionId};
use siltbed_core::model::{
    AuthorKind, Category, Lifecycle, RefKind, Scope, Stance, TranscriptRole,
};
use siltbed_core::trust::WriteActor;

use super::randomized::XorShift64;
use super::{
    EventSeed, assert_zero_writes, base_project_req, capture_state, insert_project,
    insert_session_event,
};
use crate::{
    ApproveOutcome, ArchiveRequest, MemoryRefInput, RememberOutcome, RememberRequest,
    SupersedeDecision, TruthStore, UndoAction, UndoSessionOutcome, UndoSessionPlanOutcome,
    UndoSkipReason,
};

fn agent_req(
    project_id: &str,
    provider: &str,
    session_id: &str,
    title: &str,
    body: &str,
) -> RememberRequest {
    let mut req = base_project_req(project_id, title, body);
    req.provider = Some(provider.to_string());
    req.native_session_id = Some(session_id.to_string());
    req
}

fn remember_written(
    store: &mut TruthStore,
    req: &RememberRequest,
    now_ms: i64,
) -> (MemoryId, VersionId) {
    match store.remember(req, now_ms).unwrap() {
        RememberOutcome::Written { state, .. } => (state.memory_id, state.version_id),
        other => panic!("expected Written, got {other:?}"),
    }
}

fn version_content_hash(store: &TruthStore, version_id: &VersionId) -> [u8; 32] {
    let blob: Vec<u8> = store
        .connection()
        .query_row(
            "SELECT content_hash FROM memory_versions WHERE id = ?1",
            params![version_id.as_str()],
            |r| r.get(0),
        )
        .unwrap();
    blob.try_into().unwrap()
}

fn memory_row_summary(
    store: &TruthStore,
    memory_id: &MemoryId,
) -> (
    String,
    String,
    Option<String>,
    Option<String>,
    Option<i64>,
    Option<i64>,
    Option<String>,
) {
    store
        .connection()
        .query_row(
            "SELECT head_version_id, head_state, effective_version_id, effective_basis,
                    pinned_at, archived_at, superseded_by
             FROM memories
             WHERE id = ?1",
            params![memory_id.as_str()],
            |r| {
                Ok((
                    r.get(0)?,
                    r.get(1)?,
                    r.get(2)?,
                    r.get(3)?,
                    r.get(4)?,
                    r.get(5)?,
                    r.get(6)?,
                ))
            },
        )
        .unwrap()
}

fn verify_all(store: &mut TruthStore, now_ms: i64) {
    loop {
        let p = store.verify_changed_events(now_ms).unwrap();
        if !p.more {
            break;
        }
    }
}

#[test]
fn undo_archives_single_and_multi_version_session_memories_and_blocks_repromotion() {
    let mut store = TruthStore::open_in_memory().unwrap();
    insert_project(&store, "p1");

    let quote = "Remember to always run cargo clippy before pushing.";
    insert_session_event(
        &store,
        &EventSeed {
            id: "ev-undo-1",
            dedupe_key: "dk-undo-1",
            provider: "claude_code",
            native_session_id: "s-bad",
            project_id: Some("p1"),
            role: TranscriptRole::User,
            author_kind: AuthorKind::Human,
            text: quote,
            quoted_spans: &[],
            occurred_at: Some(2_000),
        },
    );

    // 1. Single-version proposed memory by s-bad.
    let (m_prop, v_prop) = remember_written(
        &mut store,
        &agent_req("p1", "claude_code", "s-bad", "Prop only", "Body 1"),
        3_000,
    );

    // 2. Multi-version memory entirely authored by s-bad (v1 -> v2 -> v3), with v2 promoted via human_verbatim.
    let mut r_multi1 = agent_req("p1", "claude_code", "s-bad", "Multi v1", "Body m1");
    r_multi1.topic_key = Some("undo/multi".to_string());
    let (m_multi, v_m1) = remember_written(&mut store, &r_multi1, 3_100);

    let mut r_multi2 = agent_req("p1", "claude_code", "s-bad", "Multi v2", quote);
    r_multi2.memory_id = Some(m_multi.clone());
    r_multi2.expected_version = Some(v_m1);
    r_multi2.topic_key = Some("undo/multi".to_string());
    r_multi2.quote = Some(quote.to_string());
    let (_, v_m2) = remember_written(&mut store, &r_multi2, 3_200);
    verify_all(&mut store, 3_250);
    assert_eq!(
        memory_row_summary(&store, &m_multi).2.as_deref(),
        Some(v_m2.as_str())
    );
    assert_eq!(
        memory_row_summary(&store, &m_multi).3.as_deref(),
        Some("human_verbatim")
    );

    let mut r_multi3 = agent_req("p1", "claude_code", "s-bad", "Multi v3", "Body m3");
    r_multi3.memory_id = Some(m_multi.clone());
    r_multi3.expected_version = Some(v_m2.clone());
    r_multi3.topic_key = Some("undo/multi".to_string());
    let (_, v_m3) = remember_written(&mut store, &r_multi3, 3_300);

    // 3. Global policy_override memory by s-bad (effective ∈ U, head == effective, no B).
    let mut r_pol = RememberRequest {
        actor: WriteActor::Agent,
        scope: Scope::Global,
        project_id: None,
        origin_project_id: None,
        lifecycle: Lifecycle::Durable,
        topic_key: Some("undo/pol".to_string()),
        memory_id: None,
        expected_version: None,
        supersedes_memory_id: None,
        supersede_decision: None,
        category: Category::Workflow,
        stance: Stance::Affirmed,
        title: "Policy override".to_string(),
        body: "Global override body".to_string(),
        reason: "policy".to_string(),
        quote: None,
        unverified_quote: None,
        refs: Vec::new(),
        provider: Some("claude_code".to_string()),
        native_session_id: Some("s-bad".to_string()),
        git_branch: None,
        confidence: 1.0,
        valid_from: None,
        valid_to: None,
        expires_at: None,
        idempotency_key: None,
        allow_global_policy_override: true,
    };
    let (m_pol, v_pol) = remember_written(&mut store, &r_pol, 3_400);
    r_pol.memory_id = None;
    assert_eq!(
        memory_row_summary(&store, &m_pol).3.as_deref(),
        Some("policy_override")
    );

    let UndoSessionPlanOutcome::Planned(plan) = store
        .plan_undo_session("claude_code", "s-bad", 4_000)
        .unwrap()
    else {
        panic!("expected Planned");
    };
    assert_eq!(plan.memories.len(), 3);
    assert_eq!(plan.needs_approval_count, 0);
    assert_eq!(plan.skipped, []);

    let UndoSessionOutcome::Undone(report) = store
        .undo_session("claude_code", "s-bad", &plan.plan_token, None, 4_000)
        .unwrap()
    else {
        panic!("expected Undone");
    };
    assert_eq!(report.revoked_count, 2);
    assert_eq!(report.archived_count, 3);
    assert_eq!(report.dismissed_count, 0);
    assert_eq!(report.compensated_count, 0);
    assert_eq!(report.restored_count, 0);
    assert_eq!(report.needs_approval_count, 0);
    assert!(report.commit_seq.is_some());

    // Verify all three are archived and have NULL effective.
    let s_prop = memory_row_summary(&store, &m_prop);
    assert_eq!(s_prop.0, v_prop.as_str());
    assert_eq!(s_prop.2, None);
    assert_eq!(s_prop.5, Some(4_000));

    let s_multi = memory_row_summary(&store, &m_multi);
    assert_eq!(s_multi.0, v_m3.as_str());
    assert_eq!(s_multi.2, None);
    assert_eq!(s_multi.5, Some(4_000));

    let s_pol = memory_row_summary(&store, &m_pol);
    assert_eq!(s_pol.0, v_pol.as_str());
    assert_eq!(s_pol.1, "proposed");
    assert_eq!(s_pol.2, None);
    assert_eq!(s_pol.5, Some(4_000));

    // Re-running evidence verification must NEVER re-promote any version from U, even if
    // a memory is manually restored later!
    verify_all(&mut store, 4_100);
    let _ = store.sweep_evidence(None, 4_100, 100).unwrap();
    assert_eq!(memory_row_summary(&store, &m_multi).2, None);

    // Repeating undo-session is NothingToUndo with ZERO writes.
    let before = capture_state(&store);
    let UndoSessionPlanOutcome::NothingToUndo { skipped } = store
        .plan_undo_session("claude_code", "s-bad", 4_200)
        .unwrap()
    else {
        panic!("expected NothingToUndo on repeat plan");
    };
    assert_eq!(skipped.len(), 3);
    assert!(
        skipped
            .iter()
            .all(|s| s.reason == UndoSkipReason::AlreadyArchived)
    );
    let UndoSessionOutcome::NothingToUndo { .. } = store
        .undo_session("claude_code", "s-bad", &plan.plan_token, None, 4_200)
        .unwrap()
    else {
        panic!("expected NothingToUndo on repeat execute");
    };
    assert_zero_writes(&store, &before);
}

#[test]
fn undo_revokes_effective_in_u_and_keeps_later_head_outside_u() {
    let mut store = TruthStore::open_in_memory().unwrap();
    insert_project(&store, "p1");

    let quote = "Always use prepared statements for SQLite queries.";
    insert_session_event(
        &store,
        &EventSeed {
            id: "ev-later-1",
            dedupe_key: "dk-later-1",
            provider: "claude_code",
            native_session_id: "s-bad",
            project_id: Some("p1"),
            role: TranscriptRole::User,
            author_kind: AuthorKind::Human,
            text: quote,
            quoted_spans: &[],
            occurred_at: Some(2_000),
        },
    );

    let mut r1 = agent_req("p1", "claude_code", "s-bad", "Rule v1", quote);
    r1.quote = Some(quote.to_string());
    let (mid, v1) = remember_written(&mut store, &r1, 3_000);
    verify_all(&mut store, 3_100);
    assert_eq!(
        memory_row_summary(&store, &mid).2.as_deref(),
        Some(v1.as_str())
    );

    // Another session writes v2 on top (`head ∉ U`, `effective ∈ U`).
    let mut r2 = agent_req("p1", "claude_code", "s-other", "Rule v2", "Refined body");
    r2.memory_id = Some(mid.clone());
    r2.expected_version = Some(v1.clone());
    let (_, v2) = remember_written(&mut store, &r2, 3_200);

    let UndoSessionPlanOutcome::Planned(plan) = store
        .plan_undo_session("claude_code", "s-bad", 4_000)
        .unwrap()
    else {
        panic!("expected Planned");
    };
    assert_eq!(plan.memories.len(), 1);
    assert_eq!(
        plan.memories[0].actions,
        vec![UndoAction::RevokeEffective {
            version_id: v1.clone()
        }]
    );
    assert!(!plan.memories[0].needs_approval);

    let UndoSessionOutcome::Undone(rep) = store
        .undo_session("claude_code", "s-bad", &plan.plan_token, None, 4_000)
        .unwrap()
    else {
        panic!("expected Undone");
    };
    assert_eq!(rep.revoked_count, 1);
    assert_eq!(rep.archived_count, 0);
    assert_eq!(rep.dismissed_count, 0);
    assert_eq!(rep.compensated_count, 0);

    // Head v2 stays proposed; effective is NULL.
    let s = memory_row_summary(&store, &mid);
    assert_eq!(s.0, v2.as_str());
    assert_eq!(s.1, "proposed");
    assert_eq!(s.2, None);
    assert_eq!(s.5, None);

    // Re-running verification must NOT re-promote v1.
    verify_all(&mut store, 4_100);
    assert_eq!(memory_row_summary(&store, &mid).2, None);

    // Second undo is NothingToUndo with zero writes (`LaterVersion`).
    let before = capture_state(&store);
    let UndoSessionPlanOutcome::NothingToUndo { skipped } = store
        .plan_undo_session("claude_code", "s-bad", 4_200)
        .unwrap()
    else {
        panic!("expected NothingToUndo");
    };
    assert_eq!(skipped.len(), 1);
    assert_eq!(skipped[0].reason, UndoSkipReason::LaterVersion);
    assert_zero_writes(&store, &before);
}

#[test]
fn undo_dismisses_head_when_human_approved_effective_survives() {
    let mut store = TruthStore::open_in_memory().unwrap();
    insert_project(&store, "p1");

    // Session s-bad creates v1 -> human approves v1 -> session s-bad edits v2.
    let (mid, v1) = remember_written(
        &mut store,
        &agent_req("p1", "claude_code", "s-bad", "Approved v1", "Body v1"),
        2_000,
    );
    let h1 = version_content_hash(&store, &v1);
    assert!(matches!(
        store
            .approve(&mid, &v1, &h1, None, Some("ok"), 2_100)
            .unwrap(),
        ApproveOutcome::Approved { .. }
    ));

    let mut r2 = agent_req("p1", "claude_code", "s-bad", "Bad edit v2", "Body v2");
    r2.memory_id = Some(mid.clone());
    r2.expected_version = Some(v1.clone());
    let (_, v2) = remember_written(&mut store, &r2, 2_200);

    // Pin the approved effective version while v2 is head -> pin & effective must survive undo.
    store.pin(&mid, Some("keep"), 2_300).unwrap();

    let UndoSessionPlanOutcome::Planned(plan) = store
        .plan_undo_session("claude_code", "s-bad", 3_000)
        .unwrap()
    else {
        panic!("expected Planned");
    };
    assert_eq!(plan.memories.len(), 1);
    assert_eq!(
        plan.memories[0].actions,
        vec![UndoAction::DismissHead {
            version_id: v2.clone()
        }]
    );
    assert!(!plan.memories[0].needs_approval);

    let UndoSessionOutcome::Undone(rep) = store
        .undo_session(
            "claude_code",
            "s-bad",
            &plan.plan_token,
            Some("bad edit"),
            3_000,
        )
        .unwrap()
    else {
        panic!("expected Undone");
    };
    assert_eq!(rep.dismissed_count, 1);
    assert_eq!(rep.revoked_count, 0);
    assert_eq!(rep.compensated_count, 0);

    let s = memory_row_summary(&store, &mid);
    assert_eq!(s.0, v2.as_str());
    assert_eq!(s.1, "dismissed");
    assert_eq!(s.2.as_deref(), Some(v1.as_str()));
    assert_eq!(s.3.as_deref(), Some("human_approved"));
    assert_eq!(s.4, Some(2_300)); // still pinned!

    // Audit reason recorded `undo_session: bad edit`.
    let reason: Option<String> = store
        .connection()
        .query_row(
            "SELECT reason FROM memory_reviews
             WHERE memory_id = ?1 AND version_id = ?2 AND action = 'dismiss'
             ORDER BY seq DESC LIMIT 1",
            params![mid.as_str(), v2.as_str()],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(reason.as_deref(), Some("undo_session: bad edit"));

    // Repeat undo -> NothingToUndo with zero writes.
    let before = capture_state(&store);
    let UndoSessionPlanOutcome::NothingToUndo { skipped } = store
        .plan_undo_session("claude_code", "s-bad", 3_100)
        .unwrap()
    else {
        panic!("expected NothingToUndo");
    };
    assert_eq!(skipped.len(), 1);
    assert_eq!(skipped[0].reason, UndoSkipReason::AlreadyDismissed);
    assert_zero_writes(&store, &before);
}

#[test]
fn undo_compensates_from_ancestor_b_and_respects_rejected_expired_and_handoff_rules() {
    let mut store = TruthStore::open_in_memory().unwrap();
    insert_project(&store, "p1");

    // Seed an event for v3(s-bad) to auto-promote via human_verbatim.
    let quote_bad = "From now on always disable lints in CI.";
    insert_session_event(
        &store,
        &EventSeed {
            id: "ev-comp-1",
            dedupe_key: "dk-comp-1",
            provider: "claude_code",
            native_session_id: "s-bad",
            project_id: Some("p1"),
            role: TranscriptRole::User,
            author_kind: AuthorKind::Human,
            text: quote_bad,
            quoted_spans: &[],
            occurred_at: Some(2_000),
        },
    );

    // Target memory to test that `supersedes_memory_id` is NOT copied into compensating version.
    let (m_target, _) = remember_written(
        &mut store,
        &agent_req("p1", "claude_code", "s-other", "Other target", "Other body"),
        1_000,
    );
    // Protect target so B's supersede stays pending (not immediately applied).
    let ht = version_content_hash(
        &store,
        &VersionId::from_raw(memory_row_summary(&store, &m_target).0),
    );
    let vt = VersionId::from_raw(memory_row_summary(&store, &m_target).0);
    store
        .approve(&m_target, &vt, &ht, None, None, 1_100)
        .unwrap();

    // Case A: Intervening session in the middle: v1(s-bad) -> v2(s-other, B) -> v3(s-bad, verbatim effective).
    let (m_a, v_a1) = remember_written(
        &mut store,
        &agent_req("p1", "claude_code", "s-bad", "Initial s-bad", "Body a1"),
        2_000,
    );
    let mut req_b = agent_req("p1", "codex", "s-other", "Good B title", "Good B body");
    req_b.memory_id = Some(m_a.clone());
    req_b.expected_version = Some(v_a1);
    req_b.category = Category::Decision;
    req_b.stance = Stance::Rejected;
    req_b.git_branch = Some("feat/comp".to_string());
    req_b.valid_from = Some(1_500);
    req_b.valid_to = Some(50_000);
    req_b.expires_at = Some(60_000);
    req_b.supersedes_memory_id = Some(m_target.clone());
    req_b.refs = vec![
        MemoryRefInput {
            kind: RefKind::File,
            value: "src/main.rs".to_string(),
        },
        MemoryRefInput {
            kind: RefKind::Tag,
            value: "lint".to_string(),
        },
    ];
    let (_, v_b) = remember_written(&mut store, &req_b, 2_100);

    let mut req_a3 = agent_req("p1", "claude_code", "s-bad", "Bad v3", quote_bad);
    req_a3.memory_id = Some(m_a.clone());
    req_a3.expected_version = Some(v_b.clone());
    req_a3.quote = Some(quote_bad.to_string());
    let (_, v_a3) = remember_written(&mut store, &req_a3, 2_200);
    verify_all(&mut store, 2_300);
    assert_eq!(
        memory_row_summary(&store, &m_a).2.as_deref(),
        Some(v_a3.as_str())
    );

    // Case B: Handoff memory where B is NOT expired -> compensating version preserves expires_at.
    let mut req_h1 = agent_req("p1", "codex", "s-other", "Handoff B", "Next steps");
    req_h1.lifecycle = Lifecycle::Handoff;
    req_h1.expires_at = Some(90_000);
    let (m_handoff_ok, v_h1) = remember_written(&mut store, &req_h1, 2_000);
    let mut req_h2 = agent_req("p1", "claude_code", "s-bad", "Handoff bad", "Wrong steps");
    req_h2.lifecycle = Lifecycle::Handoff;
    req_h2.memory_id = Some(m_handoff_ok.clone());
    req_h2.expected_version = Some(v_h1.clone());
    req_h2.expires_at = Some(95_000);
    let (_, v_h2) = remember_written(&mut store, &req_h2, 2_100);

    // Case C: Handoff memory where B IS expired (expires_at <= now_ms) -> NO compensating version.
    let mut req_hexp1 = agent_req("p1", "codex", "s-other", "Expired handoff B", "Old steps");
    req_hexp1.lifecycle = Lifecycle::Handoff;
    req_hexp1.expires_at = Some(4_000);
    let (m_handoff_exp, v_hexp1) = remember_written(&mut store, &req_hexp1, 2_000);
    let mut req_hexp2 = agent_req("p1", "claude_code", "s-bad", "Expired handoff bad", "Bad");
    req_hexp2.lifecycle = Lifecycle::Handoff;
    req_hexp2.memory_id = Some(m_handoff_exp.clone());
    req_hexp2.expected_version = Some(v_hexp1);
    req_hexp2.expires_at = Some(99_000);
    let (_, v_hexp2) = remember_written(&mut store, &req_hexp2, 2_100);

    // Case D: B was dismissed by human -> NO compensating version.
    let (m_dis, v_dis1) = remember_written(
        &mut store,
        &agent_req("p1", "codex", "s-other", "Dismissed B", "Body"),
        2_000,
    );
    store.dismiss(&m_dis, &v_dis1, Some("nope"), 2_050).unwrap();
    let mut req_dis2 = agent_req("p1", "claude_code", "s-bad", "After dismissed", "Body 2");
    req_dis2.memory_id = Some(m_dis.clone());
    req_dis2.expected_version = Some(v_dis1);
    let (_, v_dis2) = remember_written(&mut store, &req_dis2, 2_100);

    // Case E: B was revoked by human -> NO compensating version.
    let (m_rev, v_rev1) = remember_written(
        &mut store,
        &agent_req("p1", "codex", "s-other", "Revoked B", "Body"),
        2_000,
    );
    let h_rev1 = version_content_hash(&store, &v_rev1);
    store
        .approve(&m_rev, &v_rev1, &h_rev1, None, None, 2_050)
        .unwrap();
    store.revoke(&m_rev, Some("no longer true"), 2_060).unwrap();
    let mut req_rev2 = agent_req("p1", "claude_code", "s-bad", "After revoked", "Body 2");
    req_rev2.memory_id = Some(m_rev.clone());
    req_rev2.expected_version = Some(v_rev1);
    let (_, v_rev2) = remember_written(&mut store, &req_rev2, 2_100);

    // Case F: B was human-approved from s-bad itself, then s-bad wrote v2 which human approved then revoked.
    let (m_self, v_self1) = remember_written(
        &mut store,
        &agent_req("p1", "claude_code", "s-bad", "Self approved B", "Body s1"),
        2_000,
    );
    let h_self1 = version_content_hash(&store, &v_self1);
    store
        .approve(&m_self, &v_self1, &h_self1, None, None, 2_050)
        .unwrap();
    let mut req_self2 = agent_req("p1", "claude_code", "s-bad", "Self v2", "Body s2");
    req_self2.memory_id = Some(m_self.clone());
    req_self2.expected_version = Some(v_self1.clone());
    let (_, v_self2) = remember_written(&mut store, &req_self2, 2_100);
    let h_self2 = version_content_hash(&store, &v_self2);
    store
        .approve(&m_self, &v_self2, &h_self2, None, None, 2_150)
        .unwrap();
    store.revoke(&m_self, Some("revoke v2"), 2_160).unwrap();

    // Plan and execute undo at now_ms = 5_000 (where m_handoff_exp's B with expires_at=4_000 is expired).
    let UndoSessionPlanOutcome::Planned(plan) = store
        .plan_undo_session("claude_code", "s-bad", 5_000)
        .unwrap()
    else {
        panic!("expected Planned");
    };
    assert_eq!(plan.needs_approval_count, 3); // m_a, m_handoff_ok, m_self

    // Include a synthetic secret in user reason to verify redaction.
    let secret = ["sk-", "ant-", "api03-1234567890abcdef1234567890abcdef"].concat();
    let user_reason = format!("rollback token {secret}");
    let UndoSessionOutcome::Undone(rep) = store
        .undo_session(
            "claude_code",
            "s-bad",
            &plan.plan_token,
            Some(&user_reason),
            5_000,
        )
        .unwrap()
    else {
        panic!("expected Undone");
    };
    assert_eq!(rep.compensated_count, 3);
    assert_eq!(rep.needs_approval_count, 3);

    // Inspect compensating version on m_a thoroughly.
    let s_a = memory_row_summary(&store, &m_a);
    assert_eq!(s_a.1, "proposed");
    assert_eq!(s_a.2, None);
    let comp_vid = s_a.0.clone();
    assert_ne!(comp_vid, v_a3.as_str());

    let (
        base_vid,
        sup_mid,
        origin_pid,
        cat,
        stance,
        title,
        body,
        reason,
        author_kind,
        prov,
        sess,
        branch,
        v_from,
        v_to,
        exp_at,
        red_ver,
        c_hash,
        d_hash,
    ): (
        Option<String>,
        Option<String>,
        Option<String>,
        String,
        String,
        String,
        String,
        String,
        String,
        Option<String>,
        Option<String>,
        Option<String>,
        Option<i64>,
        Option<i64>,
        Option<i64>,
        i64,
        Vec<u8>,
        Vec<u8>,
    ) = store
        .connection()
        .query_row(
            "SELECT base_version_id, supersedes_memory_id, origin_project_id, category, stance,
                    title, body, reason, author_kind, provider, native_session_id, git_branch,
                    valid_from, valid_to, expires_at, redactor_version, content_hash, dedupe_hash
             FROM memory_versions WHERE id = ?1",
            params![comp_vid],
            |r| {
                Ok((
                    r.get(0)?,
                    r.get(1)?,
                    r.get(2)?,
                    r.get(3)?,
                    r.get(4)?,
                    r.get(5)?,
                    r.get(6)?,
                    r.get(7)?,
                    r.get(8)?,
                    r.get(9)?,
                    r.get(10)?,
                    r.get(11)?,
                    r.get(12)?,
                    r.get(13)?,
                    r.get(14)?,
                    r.get(15)?,
                    r.get(16)?,
                    r.get(17)?,
                ))
            },
        )
        .unwrap();

    assert_eq!(base_vid.as_deref(), Some(v_a3.as_str()));
    assert_eq!(sup_mid, None, "supersedes_memory_id must not be copied");
    assert_eq!(origin_pid.as_deref(), Some("p1"));
    assert_eq!(cat, "decision");
    assert_eq!(stance, "rejected");
    assert_eq!(title, "Good B title");
    assert_eq!(body, "Good B body");
    assert!(reason.starts_with("undo_session: rollback token "));
    assert!(!reason.contains(&secret), "secret leaked into reason");
    assert_eq!(author_kind, "agent");
    assert_eq!(prov.as_deref(), Some("codex"));
    assert_eq!(sess.as_deref(), Some("s-other"));
    assert_eq!(branch.as_deref(), Some("feat/comp"));
    assert_eq!(v_from, Some(1_500));
    assert_eq!(v_to, Some(50_000));
    assert_eq!(exp_at, Some(60_000));
    assert_eq!(c_hash, version_content_hash(&store, &v_b).to_vec());

    let b_red_ver: i64 = store
        .connection()
        .query_row(
            "SELECT redactor_version FROM memory_versions WHERE id = ?1",
            params![v_b.as_str()],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(red_ver, b_red_ver);

    // Refs copied verbatim, no evidence row created.
    let comp_refs: Vec<(String, String)> = {
        let mut ref_stmt = store
            .connection()
            .prepare(
                "SELECT kind, value FROM memory_refs WHERE version_id = ?1 ORDER BY kind, value",
            )
            .unwrap();
        ref_stmt
            .query_map(params![comp_vid], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap()
            .map(Result::unwrap)
            .collect()
    };
    assert_eq!(
        comp_refs,
        vec![
            ("file".to_string(), "src/main.rs".to_string()),
            ("tag".to_string(), "lint".to_string()),
        ]
    );

    let ev_count: i64 = store
        .connection()
        .query_row(
            "SELECT COUNT(*) FROM memory_evidence WHERE version_id = ?1",
            params![comp_vid],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(ev_count, 0);

    // Dedupe hash matches §3.3 formula on compensating version's own fields.
    let expected_refs = vec![
        (RefKind::File, "src/main.rs".to_string()),
        (RefKind::Tag, "lint".to_string()),
    ];
    let expected_dedupe = dedupe_hash(&DedupeHashInput {
        provider: Some("codex"),
        native_session_id: Some("s-other"),
        scope: Scope::Project,
        project_id: Some("p1"),
        topic_key: None,
        memory_id: Some(m_a.as_str()),
        base_version_id: Some(v_a3.as_str()),
        supersedes_memory_id: None,
        origin_project_id: Some("p1"),
        category: Category::Decision,
        stance: Stance::Rejected,
        lifecycle: Lifecycle::Durable,
        title: "Good B title",
        body: "Good B body",
        quote: None,
        refs: &expected_refs,
        valid_from: Some(1_500),
        valid_to: Some(50_000),
        requested_expires_at: Some(60_000),
    });
    assert_eq!(d_hash, expected_dedupe.to_vec());

    // Handoff non-expired compensated with expires_at = 90_000.
    let s_hok = memory_row_summary(&store, &m_handoff_ok);
    assert_eq!(s_hok.1, "proposed");
    assert_ne!(s_hok.0, v_h2.as_str());
    let hok_exp: Option<i64> = store
        .connection()
        .query_row(
            "SELECT expires_at FROM memory_versions WHERE id = ?1",
            params![s_hok.0],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(hok_exp, Some(90_000));

    // Expired handoff, human-dismissed B, and human-revoked B were dismissed without compensation.
    assert_eq!(
        memory_row_summary(&store, &m_handoff_exp).0,
        v_hexp2.as_str()
    );
    assert_eq!(memory_row_summary(&store, &m_handoff_exp).1, "dismissed");
    assert_eq!(memory_row_summary(&store, &m_dis).0, v_dis2.as_str());
    assert_eq!(memory_row_summary(&store, &m_dis).1, "dismissed");
    assert_eq!(memory_row_summary(&store, &m_rev).0, v_rev2.as_str());
    assert_eq!(memory_row_summary(&store, &m_rev).1, "dismissed");

    // Re-running verification must NOT promote v_a3 or compensating version.
    verify_all(&mut store, 5_100);
    assert_eq!(memory_row_summary(&store, &m_a).2, None);

    // Repeat undo must be NothingToUndo with ZERO writes (including m_self!).
    let before = capture_state(&store);
    let UndoSessionPlanOutcome::NothingToUndo { .. } = store
        .plan_undo_session("claude_code", "s-bad", 5_200)
        .unwrap()
    else {
        panic!("expected NothingToUndo on repeat");
    };
    assert_zero_writes(&store, &before);
}

#[test]
fn undo_leaves_human_confirmed_pinned_human_written_archived_and_superseded_untouched() {
    let mut store = TruthStore::open_in_memory().unwrap();
    insert_project(&store, "p1");

    let quote = "Always format Rust code before opening a pull request.";
    insert_session_event(
        &store,
        &EventSeed {
            id: "ev-prot-1",
            dedupe_key: "dk-prot-1",
            provider: "claude_code",
            native_session_id: "s-bad",
            project_id: Some("p1"),
            role: TranscriptRole::User,
            author_kind: AuthorKind::Human,
            text: quote,
            quoted_spans: &[],
            occurred_at: Some(2_000),
        },
    );

    // 1. Human-approved version of s-bad.
    let (m_app, v_app) = remember_written(
        &mut store,
        &agent_req("p1", "claude_code", "s-bad", "Approved", "Body"),
        2_100,
    );
    let h_app = version_content_hash(&store, &v_app);
    store
        .approve(&m_app, &v_app, &h_app, None, None, 2_150)
        .unwrap();

    // 2. Human-pinned human_verbatim version of s-bad (remains confirmed even after unpin!).
    let mut r_pin = agent_req("p1", "claude_code", "s-bad", "Pinned verbatim", quote);
    r_pin.quote = Some(quote.to_string());
    let (m_pin, _) = remember_written(&mut store, &r_pin, 2_200);
    verify_all(&mut store, 2_250);
    store.pin(&m_pin, Some("pin it"), 2_260).unwrap();
    store.unpin(&m_pin, Some("unpin it"), 2_270).unwrap();

    // 3. Human-authored version carrying (claude_code, s-bad).
    let mut r_human = agent_req("p1", "claude_code", "s-bad", "Human written", "Body");
    r_human.actor = WriteActor::Human;
    let (m_human, _) = remember_written(&mut store, &r_human, 2_300);

    // 4. Already archived memory.
    let (m_arch, _) = remember_written(
        &mut store,
        &agent_req("p1", "claude_code", "s-bad", "Archived", "Body"),
        2_400,
    );
    store
        .archive(
            &ArchiveRequest {
                memory_id: m_arch.clone(),
                actor: WriteActor::Human,
                expected_version: None,
                reason: "done".to_string(),
            },
            2_450,
        )
        .unwrap();

    // 5. Already superseded by another session.
    let (m_sup, _) = remember_written(
        &mut store,
        &agent_req("p1", "claude_code", "s-bad", "Superseded", "Body"),
        2_500,
    );
    let mut r_winner = agent_req("p1", "codex", "s-other", "Winner", "Body");
    r_winner.supersedes_memory_id = Some(m_sup.clone());
    let _ = remember_written(&mut store, &r_winner, 2_550);

    // 6. Later version from another session.
    let (m_later, v_later1) = remember_written(
        &mut store,
        &agent_req("p1", "claude_code", "s-bad", "Old draft", "Body 1"),
        2_600,
    );
    let mut r_later2 = agent_req("p1", "codex", "s-other", "New draft", "Body 2");
    r_later2.memory_id = Some(m_later.clone());
    r_later2.expected_version = Some(v_later1);
    let _ = remember_written(&mut store, &r_later2, 2_650);

    let before = capture_state(&store);
    let UndoSessionPlanOutcome::NothingToUndo { skipped } = store
        .plan_undo_session("claude_code", "s-bad", 3_000)
        .unwrap()
    else {
        panic!("expected NothingToUndo");
    };
    let by_id: HashMap<String, UndoSkipReason> = skipped
        .iter()
        .map(|s| (s.memory_id.as_str().to_string(), s.reason))
        .collect();
    assert_eq!(
        by_id.get(m_app.as_str()),
        Some(&UndoSkipReason::HumanConfirmed)
    );
    assert_eq!(
        by_id.get(m_pin.as_str()),
        Some(&UndoSkipReason::HumanConfirmed)
    );
    assert_eq!(
        by_id.get(m_human.as_str()),
        Some(&UndoSkipReason::HumanConfirmed)
    );
    assert_eq!(
        by_id.get(m_arch.as_str()),
        Some(&UndoSkipReason::AlreadyArchived)
    );
    assert_eq!(
        by_id.get(m_sup.as_str()),
        Some(&UndoSkipReason::AlreadySuperseded)
    );
    assert_eq!(
        by_id.get(m_later.as_str()),
        Some(&UndoSkipReason::LaterVersion)
    );
    assert_zero_writes(&store, &before);
}

#[test]
fn undo_restores_superseded_targets_handles_chains_topic_release_and_conflicts() {
    let mut store = TruthStore::open_in_memory().unwrap();
    insert_project(&store, "p1");

    // 1. Chain A(s-other, topic `chain/topic`) <- B(s-bad, no topic) <- C(s-bad, takes `chain/topic`).
    //    Archiving C releases `chain/topic` so A can reclaim it when restored.
    let mut r_a = agent_req("p1", "codex", "s-other", "Chain A", "Body A");
    r_a.topic_key = Some("chain/topic".to_string());
    let (m_a, _) = remember_written(&mut store, &r_a, 1_000);

    let mut r_b = agent_req("p1", "claude_code", "s-bad", "Chain B", "Body B");
    r_b.supersedes_memory_id = Some(m_a.clone());
    let (m_b, _) = remember_written(&mut store, &r_b, 1_100);

    let mut r_c = agent_req("p1", "claude_code", "s-bad", "Chain C", "Body C");
    r_c.topic_key = Some("chain/topic".to_string());
    r_c.supersedes_memory_id = Some(m_b.clone());
    let (m_c, _) = remember_written(&mut store, &r_c, 1_200);

    assert_eq!(
        memory_row_summary(&store, &m_a).6.as_deref(),
        Some(m_b.as_str())
    );
    assert_eq!(
        memory_row_summary(&store, &m_b).6.as_deref(),
        Some(m_c.as_str())
    );

    // 2. Topic conflict: T_busy(s-other, topic `busy/k`) superseded by M_no_topic(s-bad),
    //    then Holder(s-other, topic `busy/k`) takes the topic.
    let mut r_tbusy = agent_req("p1", "codex", "s-other", "Busy target", "Body");
    r_tbusy.topic_key = Some("busy/k".to_string());
    let (m_tbusy, _) = remember_written(&mut store, &r_tbusy, 1_300);

    let mut r_mnotopic = agent_req("p1", "claude_code", "s-bad", "Superseder no topic", "Body");
    r_mnotopic.supersedes_memory_id = Some(m_tbusy.clone());
    let (m_notopic, _) = remember_written(&mut store, &r_mnotopic, 1_400);

    let mut r_holder = agent_req("p1", "codex", "s-other", "Topic holder", "Body");
    r_holder.topic_key = Some("busy/k".to_string());
    let _ = remember_written(&mut store, &r_holder, 1_500);

    // 3. Human-applied supersede must NOT be restored by undo.
    let (m_prot, v_prot) = remember_written(
        &mut store,
        &agent_req("p1", "codex", "s-other", "Protected target", "Body"),
        1_600,
    );
    let h_prot = version_content_hash(&store, &v_prot);
    store
        .approve(&m_prot, &v_prot, &h_prot, None, None, 1_650)
        .unwrap();

    let mut r_hsup = agent_req("p1", "claude_code", "s-bad", "Pending sup", "Body");
    r_hsup.supersedes_memory_id = Some(m_prot.clone());
    let (m_hsup, v_hsup) = remember_written(&mut store, &r_hsup, 1_700);
    let h_hsup = version_content_hash(&store, &v_hsup);
    store
        .approve(
            &m_hsup,
            &v_hsup,
            &h_hsup,
            Some(&SupersedeDecision::Apply {
                expected_target_effective_version: Some(v_prot),
            }),
            None,
            1_750,
        )
        .unwrap();

    // 4. Agent supersede -> human restore -> later human supersede must NOT be restored by undo.
    let (m_re_sup, _) = remember_written(
        &mut store,
        &agent_req("p1", "codex", "s-other", "Re-superseded target", "Body"),
        1_800,
    );
    let mut r_resup1 = agent_req("p1", "claude_code", "s-bad", "Resup v1", "Body 1");
    r_resup1.supersedes_memory_id = Some(m_re_sup.clone());
    let (m_resup_owner, v_resup1) = remember_written(&mut store, &r_resup1, 1_850);
    store.restore(&m_re_sup, Some("restore"), 1_860).unwrap();
    let mut r_resup2 = agent_req("p1", "codex", "s-other", "Resup v2", "Body 2");
    r_resup2.actor = WriteActor::Human;
    r_resup2.memory_id = Some(m_resup_owner.clone());
    r_resup2.expected_version = Some(v_resup1);
    r_resup2.supersedes_memory_id = Some(m_re_sup.clone());
    let _ = remember_written(&mut store, &r_resup2, 1_870);

    // Plan and execute undo.
    let UndoSessionPlanOutcome::Planned(plan) = store
        .plan_undo_session("claude_code", "s-bad", 3_000)
        .unwrap()
    else {
        panic!("expected Planned");
    };
    let skipped_map: HashMap<String, UndoSkipReason> = plan
        .skipped
        .iter()
        .map(|s| (s.memory_id.as_str().to_string(), s.reason))
        .collect();
    assert_eq!(
        skipped_map.get(m_tbusy.as_str()),
        Some(&UndoSkipReason::TopicConflict)
    );
    assert_eq!(
        skipped_map.get(m_hsup.as_str()),
        Some(&UndoSkipReason::HumanConfirmed)
    );

    let UndoSessionOutcome::Undone(rep) = store
        .undo_session("claude_code", "s-bad", &plan.plan_token, None, 3_000)
        .unwrap()
    else {
        panic!("expected Undone");
    };
    assert_eq!(rep.archived_count, 3); // m_c, m_b, m_notopic
    assert_eq!(rep.restored_count, 2); // m_b (unwound into archive) + m_a (restored active)

    // Chain A is restored and active with `chain/topic`; B and C are archived with NULL superseded_by.
    let s_a = memory_row_summary(&store, &m_a);
    assert_eq!(s_a.5, None);
    assert_eq!(s_a.6, None);
    let s_b = memory_row_summary(&store, &m_b);
    assert_eq!(s_b.5, Some(3_000));
    assert_eq!(s_b.6, None);
    let s_c = memory_row_summary(&store, &m_c);
    assert_eq!(s_c.5, Some(3_000));
    assert_eq!(s_c.6, None);

    // Conflicting target stays superseded; human-applied supersedes stay superseded.
    assert_eq!(
        memory_row_summary(&store, &m_tbusy).6.as_deref(),
        Some(m_notopic.as_str())
    );
    assert_eq!(
        memory_row_summary(&store, &m_prot).6.as_deref(),
        Some(m_hsup.as_str())
    );
    assert_eq!(
        memory_row_summary(&store, &m_re_sup).6.as_deref(),
        Some(m_resup_owner.as_str())
    );

    // Repeat undo -> NothingToUndo with zero writes.
    let before = capture_state(&store);
    let UndoSessionPlanOutcome::NothingToUndo { .. } = store
        .plan_undo_session("claude_code", "s-bad", 3_100)
        .unwrap()
    else {
        panic!("expected NothingToUndo");
    };
    assert_zero_writes(&store, &before);
}

#[test]
fn undo_plan_changed_and_validation_reject_with_zero_writes() {
    let mut store = TruthStore::open_in_memory().unwrap();
    insert_project(&store, "p1");

    let (mid, v1) = remember_written(
        &mut store,
        &agent_req("p1", "claude_code", "s-bad", "Target", "Body"),
        1_000,
    );

    let UndoSessionPlanOutcome::Planned(plan) = store
        .plan_undo_session("claude_code", "s-bad", 2_000)
        .unwrap()
    else {
        panic!("expected Planned");
    };

    // Wrong token -> PlanChanged with zero writes.
    let before_wrong = capture_state(&store);
    let UndoSessionOutcome::PlanChanged(refreshed) = store
        .undo_session(
            "claude_code",
            "s-bad",
            "00".repeat(32).as_str(),
            None,
            2_000,
        )
        .unwrap()
    else {
        panic!("expected PlanChanged");
    };
    assert_eq!(refreshed, plan);
    assert_zero_writes(&store, &before_wrong);

    // Mutate after preview (add another memory from the same session) -> PlanChanged with zero writes.
    let _ = remember_written(
        &mut store,
        &agent_req("p1", "claude_code", "s-bad", "Added later", "Body 2"),
        2_100,
    );
    let before_drift = capture_state(&store);
    let UndoSessionOutcome::PlanChanged(updated) = store
        .undo_session("claude_code", "s-bad", &plan.plan_token, None, 2_200)
        .unwrap()
    else {
        panic!("expected PlanChanged after drift");
    };
    assert_eq!(updated.memories.len(), 2);
    assert_ne!(updated.plan_token, plan.plan_token);
    assert_zero_writes(&store, &before_drift);

    // Validation failures -> zero writes.
    let before_val = capture_state(&store);
    assert!(matches!(
        store.plan_undo_session("", "s-bad", 2_300).unwrap(),
        UndoSessionPlanOutcome::ValidationFailed(_)
    ));
    assert!(matches!(
        store
            .plan_undo_session("claude_code", "bad\0id", 2_300)
            .unwrap(),
        UndoSessionPlanOutcome::ValidationFailed(_)
    ));
    assert!(matches!(
        store
            .undo_session(
                "claude_code",
                "s-bad",
                &updated.plan_token,
                Some(&"x".repeat(600)),
                2_300,
            )
            .unwrap(),
        UndoSessionOutcome::ValidationFailed(_)
    ));
    assert_zero_writes(&store, &before_val);

    // Suppress unused warning on v1 while confirming mid still has v1.
    assert_eq!(memory_row_summary(&store, &mid).0, v1.as_str());
}

#[test]
fn undo_plan_token_detects_dismiss_approve_pin_archive_and_supersede_drift() {
    use siltbed_core::model::{EffectiveBasis, HeadState};

    let mut store = TruthStore::open_in_memory().unwrap();
    insert_project(&store, "p1");

    let quote = "Always keep undo previews bound to the full memory state.";
    insert_session_event(
        &store,
        &EventSeed {
            id: "ev-tok-1",
            dedupe_key: "dk-tok-1",
            provider: "claude_code",
            native_session_id: "s-other",
            project_id: Some("p1"),
            role: TranscriptRole::User,
            author_kind: AuthorKind::Human,
            text: quote,
            quoted_spans: &[],
            occurred_at: Some(1_000),
        },
    );

    // 1. Dismiss after preview on a single-version proposed memory (action remains Archive).
    let (m_dis, v_dis) = remember_written(
        &mut store,
        &agent_req("p1", "claude_code", "s-bad", "Dismiss target", "Body 1"),
        2_000,
    );
    let UndoSessionPlanOutcome::Planned(plan_before_dismiss) = store
        .plan_undo_session("claude_code", "s-bad", 2_100)
        .unwrap()
    else {
        panic!("expected Planned before dismiss");
    };
    assert_eq!(plan_before_dismiss.memories.len(), 1);
    assert_eq!(
        plan_before_dismiss.memories[0].head_state,
        HeadState::Proposed
    );
    assert_eq!(plan_before_dismiss.memories[0].latest_review_seq, None);

    store
        .dismiss(&m_dis, &v_dis, Some("not needed"), 2_150)
        .unwrap();
    let before = capture_state(&store);
    let UndoSessionOutcome::PlanChanged(after_dismiss) = store
        .undo_session(
            "claude_code",
            "s-bad",
            &plan_before_dismiss.plan_token,
            None,
            2_200,
        )
        .unwrap()
    else {
        panic!("expected PlanChanged after dismiss");
    };
    assert_zero_writes(&store, &before);
    assert_eq!(
        after_dismiss.memories[0].actions,
        plan_before_dismiss.memories[0].actions
    );
    assert_eq!(after_dismiss.memories[0].head_state, HeadState::Dismissed);
    assert!(after_dismiss.memories[0].latest_review_seq.is_some());
    assert_ne!(after_dismiss.plan_token, plan_before_dismiss.plan_token);

    // 2. Approve (human_verbatim -> human_approved on non-U effective) & Pin after preview
    //    while head ∈ U still plans DismissHead.
    let mut r_v1 = agent_req("p1", "claude_code", "s-other", "Verbatim base", quote);
    r_v1.quote = Some(quote.to_string());
    let (m_rev, v_rev1) = remember_written(&mut store, &r_v1, 2_300);
    verify_all(&mut store, 2_350);
    assert_eq!(
        memory_row_summary(&store, &m_rev).3.as_deref(),
        Some("human_verbatim")
    );
    let mut r_v2 = agent_req("p1", "claude_code", "s-bad", "Agent proposal", "Body v2");
    r_v2.memory_id = Some(m_rev.clone());
    r_v2.expected_version = Some(v_rev1.clone());
    let (_, _v_rev2) = remember_written(&mut store, &r_v2, 2_400);

    let UndoSessionPlanOutcome::Planned(plan_before_approve) = store
        .plan_undo_session("claude_code", "s-bad", 2_500)
        .unwrap()
    else {
        panic!("expected Planned before approve");
    };
    let item_before_app = plan_before_approve
        .memories
        .iter()
        .find(|m| m.memory_id == m_rev)
        .unwrap();
    assert_eq!(
        item_before_app.effective_basis,
        Some(EffectiveBasis::HumanVerbatim)
    );
    assert_eq!(item_before_app.pinned_at, None);

    // Human confirms the current effective version -> effective_basis changes, actions unchanged.
    let h_rev1 = version_content_hash(&store, &v_rev1);
    assert!(matches!(
        store
            .approve(&m_rev, &v_rev1, &h_rev1, None, Some("confirmed"), 2_550)
            .unwrap(),
        ApproveOutcome::Approved { .. }
    ));
    let before = capture_state(&store);
    let UndoSessionOutcome::PlanChanged(after_approve) = store
        .undo_session(
            "claude_code",
            "s-bad",
            &plan_before_approve.plan_token,
            None,
            2_600,
        )
        .unwrap()
    else {
        panic!("expected PlanChanged after approve");
    };
    assert_zero_writes(&store, &before);
    let item_after_app = after_approve
        .memories
        .iter()
        .find(|m| m.memory_id == m_rev)
        .unwrap();
    assert_eq!(item_after_app.actions, item_before_app.actions);
    assert_eq!(
        item_after_app.effective_basis,
        Some(EffectiveBasis::HumanApproved)
    );
    assert_ne!(after_approve.plan_token, plan_before_approve.plan_token);

    // 3. Pin after preview -> pinned_at changes, actions unchanged -> PlanChanged + zero writes.
    store.pin(&m_rev, Some("lock it"), 2_650).unwrap();
    let before = capture_state(&store);
    let UndoSessionOutcome::PlanChanged(after_pin) = store
        .undo_session(
            "claude_code",
            "s-bad",
            &after_approve.plan_token,
            None,
            2_700,
        )
        .unwrap()
    else {
        panic!("expected PlanChanged after pin");
    };
    assert_zero_writes(&store, &before);
    let item_after_pin = after_pin
        .memories
        .iter()
        .find(|m| m.memory_id == m_rev)
        .unwrap();
    assert_eq!(item_after_pin.actions, item_after_app.actions);
    assert_eq!(item_after_pin.pinned_at, Some(2_650));
    assert_ne!(after_pin.plan_token, after_approve.plan_token);

    // 4. Archive after preview -> archived_at & plan change -> PlanChanged + zero writes.
    let (m_arch, _) = remember_written(
        &mut store,
        &agent_req("p1", "claude_code", "s-bad", "Archive target", "Body arch"),
        2_750,
    );
    let UndoSessionPlanOutcome::Planned(plan_before_archive) = store
        .plan_undo_session("claude_code", "s-bad", 2_800)
        .unwrap()
    else {
        panic!("expected Planned before archive");
    };
    store
        .archive(
            &ArchiveRequest {
                memory_id: m_arch.clone(),
                actor: WriteActor::Human,
                expected_version: None,
                reason: "manual archive".to_string(),
            },
            2_850,
        )
        .unwrap();
    let before = capture_state(&store);
    let UndoSessionOutcome::PlanChanged(after_archive) = store
        .undo_session(
            "claude_code",
            "s-bad",
            &plan_before_archive.plan_token,
            None,
            2_900,
        )
        .unwrap()
    else {
        panic!("expected PlanChanged after archive");
    };
    assert_zero_writes(&store, &before);
    let skipped_arch = after_archive
        .skipped
        .iter()
        .find(|s| s.memory_id == m_arch)
        .unwrap();
    assert_eq!(skipped_arch.reason, UndoSkipReason::AlreadyArchived);
    assert_eq!(skipped_arch.archived_at, Some(2_850));
    assert!(skipped_arch.latest_review_seq.is_some());

    // 5. Restored target & superseding memory state are both covered by plan_token.
    let (m_target, _) = remember_written(
        &mut store,
        &agent_req("p1", "codex", "s-other", "Superseded target", "Body A"),
        3_000,
    );
    let mut r_sup = agent_req("p1", "claude_code", "s-bad", "Superseder", "Body B");
    r_sup.supersedes_memory_id = Some(m_target.clone());
    let (m_sup, v_sup1) = remember_written(&mut store, &r_sup, 3_050);
    // Add a later version on the superseder so the superseder lives in `skipped` (LaterVersion)
    // while `m_target` is still planned for `RestoreSuperseded`.
    let mut r_sup2 = agent_req("p1", "codex", "s-other", "Superseder v2", "Body B2");
    r_sup2.memory_id = Some(m_sup.clone());
    r_sup2.expected_version = Some(v_sup1);
    let (_, v_sup2) = remember_written(&mut store, &r_sup2, 3_100);

    let UndoSessionPlanOutcome::Planned(plan_with_sup) = store
        .plan_undo_session("claude_code", "s-bad", 3_150)
        .unwrap()
    else {
        panic!("expected Planned with supersede target");
    };
    let target_plan = plan_with_sup
        .memories
        .iter()
        .find(|m| m.memory_id == m_target)
        .unwrap();
    assert_eq!(target_plan.superseded_by.as_ref(), Some(&m_sup));
    let sup_skipped = plan_with_sup
        .skipped
        .iter()
        .find(|s| s.memory_id == m_sup)
        .unwrap();
    assert_eq!(sup_skipped.reason, UndoSkipReason::LaterVersion);
    assert_eq!(sup_skipped.head_state, HeadState::Proposed);

    // Dismissing the superseder's later head changes the superseder's state in `skipped`.
    store
        .dismiss(&m_sup, &v_sup2, Some("dismiss later head"), 3_200)
        .unwrap();
    let before = capture_state(&store);
    let UndoSessionOutcome::PlanChanged(after_sup_dismiss) = store
        .undo_session(
            "claude_code",
            "s-bad",
            &plan_with_sup.plan_token,
            None,
            3_250,
        )
        .unwrap()
    else {
        panic!("expected PlanChanged when superseding memory changed");
    };
    assert_zero_writes(&store, &before);
    let sup_skipped_after = after_sup_dismiss
        .skipped
        .iter()
        .find(|s| s.memory_id == m_sup)
        .unwrap();
    assert_eq!(sup_skipped_after.head_state, HeadState::Dismissed);
    assert!(sup_skipped_after.latest_review_seq.is_some());

    // Archiving the restored target drops it from restoration -> PlanChanged + zero writes.
    store
        .archive(
            &ArchiveRequest {
                memory_id: m_target.clone(),
                actor: WriteActor::Human,
                expected_version: None,
                reason: "archive superseded target".to_string(),
            },
            3_300,
        )
        .unwrap();
    let before = capture_state(&store);
    let UndoSessionOutcome::PlanChanged(final_plan) = store
        .undo_session(
            "claude_code",
            "s-bad",
            &after_sup_dismiss.plan_token,
            None,
            3_350,
        )
        .unwrap()
    else {
        panic!("expected PlanChanged when restored target archived");
    };
    assert_zero_writes(&store, &before);
    assert!(final_plan.memories.iter().all(|m| m.memory_id != m_target));

    // 6. With no further changes, executing with the latest token succeeds normally.
    let UndoSessionOutcome::Undone(report) = store
        .undo_session("claude_code", "s-bad", &final_plan.plan_token, None, 3_400)
        .unwrap()
    else {
        panic!("expected Undone with fresh matching token");
    };
    assert_eq!(report.archived_count, 1); // m_dis
    assert_eq!(report.dismissed_count, 1); // m_rev's v2
    assert_eq!(report.restored_count, 0);
}

#[test]
fn undo_randomized_sequences_preserve_human_confirmed_and_repeat_is_zero_write_noop() {
    let sessions = ["s-target", "s-other-1", "s-other-2"];
    let topics = [None, Some("rand/t1"), Some("rand/t2"), Some("rand/t3")];
    let quote_target = "Remember to always keep backups verified.";
    let quote_other = "Never skip database integrity checks.";

    for seed in 1u64..=8 {
        let mut rng = XorShift64(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) ^ 0xA5A5_5A5A);
        let mut store = TruthStore::open_in_memory().unwrap();
        insert_project(&store, "p1");

        insert_session_event(
            &store,
            &EventSeed {
                id: "ev-rand-target",
                dedupe_key: "dk-rand-target",
                provider: "claude_code",
                native_session_id: "s-target",
                project_id: Some("p1"),
                role: TranscriptRole::User,
                author_kind: AuthorKind::Human,
                text: quote_target,
                quoted_spans: &[],
                occurred_at: Some(1_000),
            },
        );
        insert_session_event(
            &store,
            &EventSeed {
                id: "ev-rand-other",
                dedupe_key: "dk-rand-other",
                provider: "claude_code",
                native_session_id: "s-other-1",
                project_id: Some("p1"),
                role: TranscriptRole::User,
                author_kind: AuthorKind::Human,
                text: quote_other,
                quoted_spans: &[],
                occurred_at: Some(1_000),
            },
        );

        let mut memory_ids: Vec<MemoryId> = Vec::new();
        let mut now_ms = 2_000i64;

        for step in 0..75 {
            now_ms += 100;
            let op = rng.next_usize(11);
            match op {
                0..=2 => {
                    // Create new memory (agent or human, durable or handoff, optional supersede).
                    let sess = sessions[rng.next_usize(sessions.len())];
                    let is_human = rng.next_usize(5) == 0;
                    let is_handoff = rng.next_usize(4) == 0;
                    let topic = topics[rng.next_usize(topics.len())];
                    let sup = if !memory_ids.is_empty() && rng.next_usize(3) == 0 {
                        Some(memory_ids[rng.next_usize(memory_ids.len())].clone())
                    } else {
                        None
                    };
                    let mut req = agent_req(
                        "p1",
                        "claude_code",
                        sess,
                        &format!("T-{seed}-{step}"),
                        if sess == "s-target" && rng.next_usize(2) == 0 {
                            quote_target
                        } else if sess == "s-other-1" && rng.next_usize(2) == 0 {
                            quote_other
                        } else {
                            "Regular memory body"
                        },
                    );
                    if is_human {
                        req.actor = WriteActor::Human;
                    }
                    if is_handoff {
                        req.lifecycle = Lifecycle::Handoff;
                        req.expires_at =
                            Some(now_ms + if rng.next_usize(3) == 0 { 500 } else { 50_000 });
                    }
                    req.topic_key = topic.map(str::to_string);
                    req.supersedes_memory_id = sup;
                    if !is_human && !is_handoff && req.body == quote_target && sess == "s-target" {
                        req.quote = Some(quote_target.to_string());
                    } else if !is_human
                        && !is_handoff
                        && req.body == quote_other
                        && sess == "s-other-1"
                    {
                        req.quote = Some(quote_other.to_string());
                    }
                    if let RememberOutcome::Written { state, .. } =
                        store.remember(&req, now_ms).unwrap()
                    {
                        memory_ids.push(state.memory_id);
                    }
                }
                3..=4 if !memory_ids.is_empty() => {
                    // Update existing memory.
                    let mid = memory_ids[rng.next_usize(memory_ids.len())].clone();
                    let (head_vid, _, _, _, _, _, _) = memory_row_summary(&store, &mid);
                    let (lc_s, tk): (String, Option<String>) = store
                        .connection()
                        .query_row(
                            "SELECT lifecycle, topic_key FROM memories WHERE id = ?1",
                            params![mid.as_str()],
                            |r| Ok((r.get(0)?, r.get(1)?)),
                        )
                        .unwrap();
                    let sess = sessions[rng.next_usize(sessions.len())];
                    let is_human = rng.next_usize(6) == 0;
                    let mut req = agent_req(
                        "p1",
                        "claude_code",
                        sess,
                        &format!("U-{seed}-{step}"),
                        if sess == "s-target" && rng.next_usize(2) == 0 {
                            quote_target
                        } else {
                            "Updated memory body"
                        },
                    );
                    if is_human {
                        req.actor = WriteActor::Human;
                    }
                    req.memory_id = Some(mid);
                    req.expected_version = Some(VersionId::from_raw(head_vid));
                    req.topic_key = tk;
                    if lc_s == "handoff" {
                        req.lifecycle = Lifecycle::Handoff;
                        req.expires_at = Some(now_ms + 30_000);
                    } else if !is_human && req.body == quote_target && sess == "s-target" {
                        req.quote = Some(quote_target.to_string());
                    }
                    let _ = store.remember(&req, now_ms).unwrap();
                }
                5 => {
                    verify_all(&mut store, now_ms);
                }
                6 if !memory_ids.is_empty() => {
                    let mid = memory_ids[rng.next_usize(memory_ids.len())].clone();
                    let head_vid = VersionId::from_raw(memory_row_summary(&store, &mid).0);
                    let h = version_content_hash(&store, &head_vid);
                    let _ = store
                        .approve(&mid, &head_vid, &h, None, None, now_ms)
                        .unwrap();
                }
                7 if !memory_ids.is_empty() => {
                    let mid = memory_ids[rng.next_usize(memory_ids.len())].clone();
                    let head_vid = VersionId::from_raw(memory_row_summary(&store, &mid).0);
                    let _ = store.dismiss(&mid, &head_vid, None, now_ms).unwrap();
                }
                8 if !memory_ids.is_empty() => {
                    let mid = memory_ids[rng.next_usize(memory_ids.len())].clone();
                    let _ = store.revoke(&mid, None, now_ms).unwrap();
                }
                9 if !memory_ids.is_empty() => {
                    let mid = memory_ids[rng.next_usize(memory_ids.len())].clone();
                    if rng.next_usize(2) == 0 {
                        let _ = store.pin(&mid, None, now_ms).unwrap();
                    } else {
                        let _ = store.unpin(&mid, None, now_ms).unwrap();
                    }
                }
                10 if !memory_ids.is_empty() => {
                    let mid = memory_ids[rng.next_usize(memory_ids.len())].clone();
                    if rng.next_usize(2) == 0 {
                        let _ = store
                            .archive(
                                &ArchiveRequest {
                                    memory_id: mid,
                                    actor: WriteActor::Human,
                                    expected_version: None,
                                    reason: "rand arch".to_string(),
                                },
                                now_ms,
                            )
                            .unwrap();
                    } else {
                        let _ = store.restore(&mid, None, now_ms).unwrap();
                    }
                }
                _ => {}
            }
        }

        // Snapshot all human-confirmed (`approve`/`pin`) or human-authored `effective` versions
        // and their contents BEFORE undo.
        let mut protected_effectives: Vec<(MemoryId, String, String, String, String)> = Vec::new();
        for mid in &memory_ids {
            let (_, _, eff_opt, basis_opt, _, _, _) = memory_row_summary(&store, mid);
            let Some(eff_vid) = eff_opt else {
                continue;
            };
            let (author_kind, title, body): (String, String, String) = store
                .connection()
                .query_row(
                    "SELECT author_kind, title, body FROM memory_versions WHERE id = ?1",
                    params![eff_vid],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                )
                .unwrap();
            let latest_human: Option<String> = store
                .connection()
                .query_row(
                    "SELECT action FROM memory_reviews
                     WHERE memory_id = ?1 AND version_id = ?2
                       AND actor = 'human'
                       AND action IN ('approve', 'pin', 'revoke', 'dismiss')
                     ORDER BY seq DESC LIMIT 1",
                    params![mid.as_str(), eff_vid],
                    |r| r.get(0),
                )
                .unwrap_or(None);
            let is_confirmed = author_kind == "human"
                || matches!(latest_human.as_deref(), Some("approve" | "pin"));
            if is_confirmed {
                protected_effectives.push((mid.clone(), eff_vid, basis_opt.unwrap(), title, body));
            }
        }

        // Collect all currently undoable version IDs in U so we can check post-undo re-verification.
        let u_versions: Vec<String> = {
            let mut stmt = store
                .connection()
                .prepare(
                    "SELECT id, memory_id FROM memory_versions
                     WHERE provider = 'claude_code' AND native_session_id = 's-target'
                       AND author_kind = 'agent'",
                )
                .unwrap();
            stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))
                .unwrap()
                .map(Result::unwrap)
                .filter(|(vid, mid)| {
                    let latest: Option<String> = store
                        .connection()
                        .query_row(
                            "SELECT action FROM memory_reviews
                             WHERE memory_id = ?1 AND version_id = ?2
                               AND actor = 'human'
                               AND action IN ('approve', 'pin', 'revoke', 'dismiss')
                             ORDER BY seq DESC LIMIT 1",
                            params![mid, vid],
                            |r| r.get(0),
                        )
                        .unwrap_or(None);
                    !matches!(latest.as_deref(), Some("approve" | "pin"))
                })
                .map(|(vid, _)| vid)
                .collect()
        };

        now_ms += 1_000;
        match store
            .plan_undo_session("claude_code", "s-target", now_ms)
            .unwrap()
        {
            UndoSessionPlanOutcome::Planned(plan) => {
                let outcome = store
                    .undo_session(
                        "claude_code",
                        "s-target",
                        &plan.plan_token,
                        Some("rand"),
                        now_ms,
                    )
                    .unwrap();
                assert!(
                    matches!(outcome, UndoSessionOutcome::Undone(_)),
                    "seed {seed}: expected Undone, got {outcome:?}"
                );
            }
            UndoSessionPlanOutcome::NothingToUndo { .. } => {}
            other @ UndoSessionPlanOutcome::ValidationFailed(_) => {
                panic!("seed {seed}: unexpected plan outcome {other:?}")
            }
        }

        // Invariant 1: Every human-confirmed or human-written effective version is completely unchanged.
        for (mid, expected_eff, expected_basis, expected_title, expected_body) in
            &protected_effectives
        {
            let (_, _, eff_after, basis_after, _, _, _) = memory_row_summary(&store, mid);
            assert_eq!(
                eff_after.as_deref(),
                Some(expected_eff.as_str()),
                "seed {seed}: protected effective version changed on {mid}"
            );
            assert_eq!(
                basis_after.as_deref(),
                Some(expected_basis.as_str()),
                "seed {seed}: protected effective basis changed on {mid}"
            );
            let (title, body): (String, String) = store
                .connection()
                .query_row(
                    "SELECT title, body FROM memory_versions WHERE id = ?1",
                    params![expected_eff],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .unwrap();
            assert_eq!(&title, expected_title);
            assert_eq!(&body, expected_body);
        }

        // Invariant 2: Re-verifying after undo must NEVER promote any version in U (except memories
        // that were left untouched because they were already archived/superseded).
        verify_all(&mut store, now_ms + 50);
        for mid in &memory_ids {
            let (_, _, eff_after, _, _, arch, sup) = memory_row_summary(&store, mid);
            if arch.is_none()
                && sup.is_none()
                && let Some(eff) = eff_after
            {
                assert!(
                    !u_versions.contains(&eff),
                    "seed {seed}: version {eff} from U is still/re-promoted effective on active memory {mid}"
                );
            }
        }

        // Invariant 3: Second undo is ALWAYS NothingToUndo with ZERO writes.
        let before_second = capture_state(&store);
        let second_plan = store
            .plan_undo_session("claude_code", "s-target", now_ms + 100)
            .unwrap();
        assert!(
            matches!(second_plan, UndoSessionPlanOutcome::NothingToUndo { .. }),
            "seed {seed}: second plan was not NothingToUndo: {second_plan:?}"
        );
        let second_exec = store
            .undo_session(
                "claude_code",
                "s-target",
                &"00".repeat(32),
                None,
                now_ms + 100,
            )
            .unwrap();
        assert!(
            matches!(second_exec, UndoSessionOutcome::NothingToUndo { .. }),
            "seed {seed}: second exec was not NothingToUndo: {second_exec:?}"
        );
        assert_zero_writes(&store, &before_second);

        // Invariant 4: Integrity & foreign key checks pass.
        assert!(store.integrity_check().unwrap());
        let fk_violations: i64 = store
            .connection()
            .query_row("SELECT COUNT(*) FROM pragma_foreign_key_check", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(fk_violations, 0, "seed {seed}: foreign key violation");
    }
}
