//! Complete 3-tier × all-states matrix tests for [`PresenceGate`] and prompt sanitization (§11.4).

use std::sync::Arc;

use crate::error::AppErrorKind;
use crate::gate::{
    ActionTier, PRESENCE_WINDOW_MS, PresenceCheck, PresenceFuture, PresenceGate, PresenceOutcome,
    PromptAction, PromptSpec,
};
use crate::sanitize::{MAX_PROMPT_TITLE_CHARS, sanitize_for_display, sanitize_prompt_title};
use crate::tests::{BlockingPresence, MockClock, QueuedBlockingPresence, ScriptedPresence};

#[tokio::test]
async fn gate_full_matrix_all_three_tiers_expiry_rollback_cancel_unavailable() {
    let clock = Arc::new(MockClock::new(1_000_000));
    let presence = Arc::new(ScriptedPresence::sequence([
        PresenceOutcome::Cancelled,   // 1: Unverified Mutate -> Cancelled
        PresenceOutcome::Unavailable, // 2: Unverified Mutate -> Unavailable
        PresenceOutcome::Cancelled,   // 3: Unverified Critical -> Cancelled
        PresenceOutcome::Unavailable, // 4: Unverified Critical -> Unavailable
        PresenceOutcome::Verified,    // 5: Unverified Mutate -> Verified at t = 1_000_000
        PresenceOutcome::Cancelled,   // 6: Verified Critical -> Cancelled (window preserved)
        PresenceOutcome::Unavailable, // 7: Verified Critical -> Unavailable (window preserved)
        PresenceOutcome::Verified,    // 8: Verified Critical -> Verified (window preserved)
        PresenceOutcome::Verified, // 9: Exact-expiry Critical -> Verified (window stays unverified)
        PresenceOutcome::Verified, // 10: Exact-expiry Mutate -> Verified
        PresenceOutcome::Verified, // 11: Rollback Critical -> Verified (window stays unverified)
        PresenceOutcome::Verified, // 12: Rollback Mutate -> Verified
        PresenceOutcome::Verified, // 13: Post-manual-end Critical -> Verified (window stays unverified)
    ]));
    let gate = PresenceGate::new(presence.clone(), clock.clone());

    assert!(!gate.is_verified());
    assert_eq!(gate.status().remaining_ms, 0);

    // 1. Tighten tier: ALWAYS succeeds with zero presence checks (unverified, verified, expired, rolled back).
    assert_eq!(PromptAction::Approve.tier(), ActionTier::Mutate);
    assert_eq!(
        PromptAction::CriticalHardDelete.tier(),
        ActionTier::Critical
    );
    let _t = gate.authorize_tighten();
    // A critical action can never enter through the Mutate path (or the reverse), in any profile.
    for spec in [
        PromptSpec::action_only(PromptAction::CriticalHardDelete),
        PromptSpec::action_only(PromptAction::CriticalRelaxAccess),
    ] {
        assert_eq!(
            gate.authorize_mutate(spec.clone()).await.unwrap_err().kind,
            AppErrorKind::InvalidRequest
        );
        assert_eq!(
            gate.authorize_mutate_batch(spec, 1).await.unwrap_err().kind,
            AppErrorKind::InvalidRequest
        );
    }
    assert_eq!(
        gate.authorize_critical(PromptSpec::single(PromptAction::Approve, None))
            .await
            .unwrap_err()
            .kind,
        AppErrorKind::InvalidRequest
    );
    assert_eq!(presence.call_count(), 0);
    assert!(!gate.is_verified());

    // 2. Unverified Mutate & Critical: Cancelled -> PresenceCancelled; Unavailable -> PresenceUnavailable.
    let err = gate
        .authorize_mutate(PromptSpec::single(PromptAction::Approve, None))
        .await
        .unwrap_err();
    assert_eq!(err.kind, AppErrorKind::PresenceCancelled);
    assert!(!gate.is_verified());

    let err = gate
        .authorize_mutate(PromptSpec::single(PromptAction::Approve, None))
        .await
        .unwrap_err();
    assert_eq!(err.kind, AppErrorKind::PresenceUnavailable);
    assert!(!gate.is_verified());

    let err = gate
        .authorize_critical(PromptSpec::action_only(PromptAction::CriticalHardDelete))
        .await
        .unwrap_err();
    assert_eq!(err.kind, AppErrorKind::PresenceCancelled);
    assert!(!gate.is_verified());

    let err = gate
        .authorize_critical(PromptSpec::action_only(PromptAction::CriticalHardDelete))
        .await
        .unwrap_err();
    assert_eq!(err.kind, AppErrorKind::PresenceUnavailable);
    assert!(!gate.is_verified());
    assert_eq!(presence.call_count(), 4);

    // 3. Unverified Mutate: Verified -> window starts at t = 1_000_000.
    let _p1 = gate
        .authorize_mutate(PromptSpec::single(PromptAction::Approve, None))
        .await
        .unwrap();
    assert_eq!(presence.call_count(), 5);
    assert!(gate.is_verified());
    assert_eq!(
        gate.status().expires_at,
        Some(1_000_000 + PRESENCE_WINDOW_MS)
    );

    // 4. Verified Mutate at elapsed = 299_999 ms (1 ms before expiry): allowed WITHOUT prompting,
    //    and extends window to 1_299_999 + 300_000!
    clock.set(1_000_000 + PRESENCE_WINDOW_MS - 1);
    let _p2 = gate
        .authorize_mutate(PromptSpec::single(PromptAction::Pin, None))
        .await
        .unwrap();
    assert_eq!(presence.call_count(), 5);
    let expected_exp = 1_000_000 + PRESENCE_WINDOW_MS - 1 + PRESENCE_WINDOW_MS;
    assert_eq!(gate.status().expires_at, Some(expected_exp));

    // 5. Critical tier while ALREADY verified: ALWAYS prompts freshly (Cancelled, Unavailable, Verified),
    //    and NEVER extends or clears the existing 5-minute window!
    clock.advance(10_000);
    let err = gate
        .authorize_critical(PromptSpec::action_only(PromptAction::CriticalHardDelete))
        .await
        .unwrap_err();
    assert_eq!(err.kind, AppErrorKind::PresenceCancelled);
    assert_eq!(presence.call_count(), 6);
    assert_eq!(gate.status().expires_at, Some(expected_exp));

    let err = gate
        .authorize_critical(PromptSpec::action_only(PromptAction::CriticalRelaxAccess))
        .await
        .unwrap_err();
    assert_eq!(err.kind, AppErrorKind::PresenceUnavailable);
    assert_eq!(presence.call_count(), 7);
    assert_eq!(gate.status().expires_at, Some(expected_exp));

    let _cp = gate
        .authorize_critical(PromptSpec::action_only(
            PromptAction::CriticalDisableRequireTerminal,
        ))
        .await
        .unwrap();
    assert_eq!(presence.call_count(), 8);
    assert_eq!(gate.status().expires_at, Some(expected_exp));

    // Tighten while verified also works without touching window or prompting.
    let _t2 = gate.authorize_tighten();
    assert_eq!(presence.call_count(), 8);
    assert_eq!(gate.status().expires_at, Some(expected_exp));

    // 6. Exact 5-minute expiry (`elapsed == PRESENCE_WINDOW_MS`):
    //    - Tighten succeeds with 0 prompts
    //    - Critical prompts freshly and leaves Mutate window unverified
    //    - Mutate must re-verify
    clock.set(expected_exp);
    assert!(!gate.is_verified());
    let _t_exp = gate.authorize_tighten();
    assert_eq!(presence.call_count(), 8);
    let _cp_exp = gate
        .authorize_critical(PromptSpec::action_only(PromptAction::CriticalHardDelete))
        .await
        .unwrap();
    assert_eq!(presence.call_count(), 9);
    assert!(!gate.is_verified());
    let _p3 = gate
        .authorize_mutate(PromptSpec::single(PromptAction::Dismiss, None))
        .await
        .unwrap();
    assert_eq!(presence.call_count(), 10);
    assert!(gate.is_verified());

    // 7. Wall-clock rollback (`now < last_activity_ms`): immediately invalidated, even if clock
    //    later jumps back forward! Tighten succeeds with 0 prompts; Critical prompts without
    //    re-activating Mutate window; Mutate must re-verify.
    let verified_at = expected_exp;
    clock.set(verified_at - 1);
    assert!(!gate.is_verified());
    let _t_rb = gate.authorize_tighten();
    assert_eq!(presence.call_count(), 10);
    clock.set(verified_at + 10);
    assert!(
        !gate.is_verified(),
        "cleared state must not resurrect after clock jump"
    );
    let _cp_rb = gate
        .authorize_critical(PromptSpec::action_only(PromptAction::CriticalRelaxAccess))
        .await
        .unwrap();
    assert_eq!(presence.call_count(), 11);
    assert!(!gate.is_verified());
    let _p4 = gate
        .authorize_mutate(PromptSpec::single(PromptAction::Archive, None))
        .await
        .unwrap();
    assert_eq!(presence.call_count(), 12);

    // 8. Manual end_verification clears verified state immediately; Tighten still needs 0 prompts;
    //    Critical while unverified succeeds on fresh prompt WITHOUT marking the Mutate window verified!
    gate.end_verification();
    assert!(!gate.is_verified());
    let _t_end = gate.authorize_tighten();
    assert_eq!(presence.call_count(), 12);
    let _cp2 = gate
        .authorize_critical(PromptSpec::action_only(PromptAction::CriticalSaveSecret))
        .await
        .unwrap();
    assert_eq!(presence.call_count(), 13);
    assert!(
        !gate.is_verified(),
        "Critical verification must NOT activate the 5-minute Mutate window"
    );
}

#[tokio::test]
async fn gate_timer_starts_at_completion_moment_not_start_moment() {
    struct AdvancingPresence {
        clock: Arc<MockClock>,
        advance_ms: i64,
    }
    impl PresenceCheck for AdvancingPresence {
        fn verify<'a>(&'a self, _prompt: &'a str) -> PresenceFuture<'a> {
            let clock = Arc::clone(&self.clock);
            let advance = self.advance_ms;
            Box::pin(async move {
                clock.advance(advance);
                PresenceOutcome::Verified
            })
        }
    }

    let clock = Arc::new(MockClock::new(10_000));
    let gate = PresenceGate::new(
        Arc::new(AdvancingPresence {
            clock: clock.clone(),
            advance_ms: 45_000,
        }),
        clock.clone(),
    );

    let _permit = gate
        .authorize_mutate(PromptSpec::single(PromptAction::Approve, None))
        .await
        .unwrap();
    // Verification completed at t = 55_000, so expiry must be 55_000 + 300_000 = 355_000!
    assert_eq!(gate.status().expires_at, Some(55_000 + PRESENCE_WINDOW_MS));
}

#[tokio::test]
async fn gate_coalesces_concurrent_mutate_prompts_and_cancels_waiters_on_failure_or_manual_end() {
    // 1. Concurrent success: 3 callers -> 1 prompt -> all 3 succeed!
    let clock = Arc::new(MockClock::new(50_000));
    let (presence, release) = BlockingPresence::new();
    let gate = Arc::new(PresenceGate::new(presence.clone(), clock.clone()));

    let g1 = gate.clone();
    let g2 = gate.clone();
    let g3 = gate.clone();
    let t1 = tokio::spawn(async move {
        g1.authorize_mutate(PromptSpec::single(PromptAction::Approve, None))
            .await
    });
    presence.wait_entered().await;
    let t2 = tokio::spawn(async move {
        g2.authorize_mutate(PromptSpec::single(PromptAction::Pin, None))
            .await
    });
    let t3 = tokio::spawn(async move {
        g3.authorize_mutate(PromptSpec::single(PromptAction::Archive, None))
            .await
    });
    tokio::task::yield_now().await;
    // Tighten succeeds synchronously even while Mutate is blocked in flight!
    let _tighten_concurrent = gate.authorize_tighten();
    assert_eq!(
        presence.call_count(),
        1,
        "concurrent callers must share one prompt"
    );

    release.send(PresenceOutcome::Verified).unwrap();
    assert!(t1.await.unwrap().is_ok());
    assert!(t2.await.unwrap().is_ok());
    assert!(t3.await.unwrap().is_ok());
    assert_eq!(presence.call_count(), 1);
    assert!(gate.is_verified());

    // 2. Concurrent failures (Cancelled and Unavailable): leader fails -> all waiters fail
    //    immediately with NO second prompt!
    for (outcome, expected_kind) in [
        (PresenceOutcome::Cancelled, AppErrorKind::PresenceCancelled),
        (
            PresenceOutcome::Unavailable,
            AppErrorKind::PresenceUnavailable,
        ),
    ] {
        let (presence2, release2) = BlockingPresence::new();
        let gate2 = Arc::new(PresenceGate::new(presence2.clone(), clock.clone()));
        let g1 = gate2.clone();
        let g2 = gate2.clone();
        let f1 = tokio::spawn(async move {
            g1.authorize_mutate(PromptSpec::single(PromptAction::Approve, None))
                .await
        });
        presence2.wait_entered().await;
        let f2 = tokio::spawn(async move {
            g2.authorize_mutate(PromptSpec::single(PromptAction::Dismiss, None))
                .await
        });
        tokio::task::yield_now().await;

        release2.send(outcome).unwrap();
        assert_eq!(f1.await.unwrap().unwrap_err().kind, expected_kind);
        assert_eq!(f2.await.unwrap().unwrap_err().kind, expected_kind);
        assert_eq!(presence2.call_count(), 1);
        assert!(!gate2.is_verified());
    }

    // 3. Manual `end_verification()` while Mutate check is in flight -> both leader & waiter fail
    //    as cancelled and gate stays unverified even if platform returns Verified afterwards!
    let (presence3, release3) = BlockingPresence::new();
    let gate3 = Arc::new(PresenceGate::new(presence3.clone(), clock.clone()));
    let g1 = gate3.clone();
    let g2 = gate3.clone();
    let m1 = tokio::spawn(async move {
        g1.authorize_mutate(PromptSpec::single(PromptAction::Approve, None))
            .await
    });
    presence3.wait_entered().await;
    let m2 = tokio::spawn(async move {
        g2.authorize_mutate(PromptSpec::single(PromptAction::Approve, None))
            .await
    });
    tokio::task::yield_now().await;

    gate3.end_verification();
    let _ = release3.send(PresenceOutcome::Verified);
    assert_eq!(
        m1.await.unwrap().unwrap_err().kind,
        AppErrorKind::PresenceCancelled
    );
    assert_eq!(
        m2.await.unwrap().unwrap_err().kind,
        AppErrorKind::PresenceCancelled
    );
    assert!(!gate3.is_verified());

    // 4. Manual `end_verification()` while Critical check is in flight -> fails as cancelled!
    let (presence4, release4) = BlockingPresence::new();
    let gate4 = Arc::new(PresenceGate::new(presence4.clone(), clock));
    let gc = gate4.clone();
    let c1 = tokio::spawn(async move {
        gc.authorize_critical(PromptSpec::action_only(PromptAction::CriticalHardDelete))
            .await
    });
    presence4.wait_entered().await;
    gate4.end_verification();
    let _ = release4.send(PresenceOutcome::Verified);
    assert_eq!(
        c1.await.unwrap().unwrap_err().kind,
        AppErrorKind::PresenceCancelled
    );
}

#[test]
fn prompt_and_display_sanitization_strip_invisible_and_control_chars_with_exact_flags() {
    // Newlines (\n, \r\n) and tabs (\t) do NOT trigger `hidden_chars`.
    let normal = sanitize_for_display("Line 1\nLine 2\r\nCol1\tCol2");
    assert!(!normal.hidden_chars);
    assert_eq!(normal.text, "Line 1\nLine 2 \nCol1 Col2");

    // Invisible format chars (ZWSP, RLO bidi override, BOM) DO trigger `hidden_chars`.
    let invis = sanitize_for_display("safe\u{200B}text\u{202E}rtl\u{FEFF}!");
    assert!(invis.hidden_chars);
    assert_eq!(invis.text, "safetextrtl!");

    // Other control chars (ESC, BEL) DO trigger `hidden_chars`.
    let ctrl = sanitize_for_display("hello\x1b[31mred\x07");
    assert!(ctrl.hidden_chars);
    assert_eq!(ctrl.text, "hello [31mred ");

    // Prompt title sanitization: strips invisible chars, folds newlines, caps at 40 chars!
    let raw_title = format!("Line1\nLine2\u{200B}\u{202E} {}", "长标题测试".repeat(20));
    let safe = sanitize_prompt_title(&raw_title);
    assert!(!safe.contains('\n'));
    assert!(!safe.contains('\u{200B}'));
    assert!(!safe.contains('\u{202E}'));
    assert!(safe.chars().count() <= MAX_PROMPT_TITLE_CHARS);
    assert!(safe.ends_with('…'));

    let rendered = PromptSpec::single(PromptAction::Approve, Some(raw_title)).render();
    // macOS prefixes the reason with "Siltbed正在尝试", so it must start with the action itself.
    assert!(rendered.starts_with("批准 1 条记忆"));
    assert!(!rendered.contains('\n'));
    assert!(!rendered.contains('\u{200B}'));
}

#[tokio::test]
async fn concurrent_critical_operations_each_verify_independently() {
    let clock = Arc::new(MockClock::new(100_000));
    let (presence, mut releases) = QueuedBlockingPresence::new(2);
    let gate = Arc::new(PresenceGate::new(presence.clone(), clock));

    let g1 = gate.clone();
    let g2 = gate.clone();
    let c1 = tokio::spawn(async move {
        g1.authorize_critical(PromptSpec::action_only(PromptAction::CriticalHardDelete))
            .await
    });
    let c2 = tokio::spawn(async move {
        g2.authorize_critical(PromptSpec::action_only(PromptAction::CriticalRelaxAccess))
            .await
    });

    // Both critical operations must invoke the verifier independently (never coalesced).
    presence.wait_calls(2).await;
    assert_eq!(presence.call_count(), 2);

    let r2 = releases.pop().unwrap();
    let r1 = releases.pop().unwrap();
    r1.send(PresenceOutcome::Verified).unwrap();
    r2.send(PresenceOutcome::Cancelled).unwrap();

    let mut outcomes = [c1.await.unwrap().is_ok(), c2.await.unwrap().is_ok()];
    outcomes.sort_unstable();
    assert_eq!(outcomes, [false, true]);
    assert_eq!(presence.call_count(), 2);
    assert!(!gate.is_verified());
}

#[tokio::test]
async fn aborted_mutate_leader_cancels_waiters_and_allows_subsequent_verification() {
    let clock = Arc::new(MockClock::new(200_000));
    let (presence, mut releases) = QueuedBlockingPresence::new(2);
    let gate = Arc::new(PresenceGate::new(presence.clone(), clock));

    let g1 = gate.clone();
    let g2 = gate.clone();
    let leader = tokio::spawn(async move {
        g1.authorize_mutate(PromptSpec::single(PromptAction::Approve, None))
            .await
    });
    presence.wait_calls(1).await;

    let waiter = tokio::spawn(async move {
        g2.authorize_mutate(PromptSpec::single(PromptAction::Pin, None))
            .await
    });
    // Wait until waiter has cloned the in-flight watch receiver (`InFlightCheck` + leader + waiter).
    while gate.in_flight_receiver_count() < 3 {
        tokio::task::yield_now().await;
    }

    // Abort the leader mid-flight: its drop guard clears `in_flight` and wakes waiter as cancelled.
    leader.abort();
    assert!(leader.await.unwrap_err().is_cancelled());
    assert_eq!(
        waiter.await.unwrap().unwrap_err().kind,
        AppErrorKind::PresenceCancelled
    );
    assert!(!gate.is_verified());
    assert_eq!(presence.call_count(), 1);

    // Subsequent mutate verification must start a fresh prompt and succeed.
    let second_release = releases.pop().unwrap();
    let _abandoned_first_release = releases.pop().unwrap();
    let g3 = gate.clone();
    let next = tokio::spawn(async move {
        g3.authorize_mutate(PromptSpec::single(PromptAction::Archive, None))
            .await
    });
    presence.wait_calls(2).await;
    second_release.send(PresenceOutcome::Verified).unwrap();
    assert!(next.await.unwrap().is_ok());
    assert!(gate.is_verified());
    assert_eq!(presence.call_count(), 2);
}

#[tokio::test]
async fn critical_operation_is_unaffected_by_concurrent_mutate_verification() {
    let clock = Arc::new(MockClock::new(300_000));
    let (presence, mut releases) = QueuedBlockingPresence::new(2);
    let gate = Arc::new(PresenceGate::new(presence.clone(), clock));

    // Start a Mutate prompt and leave it pending.
    let gm = gate.clone();
    let mutate_task = tokio::spawn(async move {
        gm.authorize_mutate(PromptSpec::single(PromptAction::Approve, None))
            .await
    });
    presence.wait_calls(1).await;

    // Launch a Critical prompt concurrently: must verify independently (call #2).
    let gc = gate.clone();
    let critical_task = tokio::spawn(async move {
        gc.authorize_critical(PromptSpec::action_only(PromptAction::CriticalHardDelete))
            .await
    });
    presence.wait_calls(2).await;
    assert_eq!(presence.call_count(), 2);

    // Failing the concurrent Mutate verification must NOT cancel or affect Critical!
    let critical_release = releases.pop().unwrap();
    let mutate_release = releases.pop().unwrap();
    mutate_release.send(PresenceOutcome::Cancelled).unwrap();
    assert_eq!(
        mutate_task.await.unwrap().unwrap_err().kind,
        AppErrorKind::PresenceCancelled
    );
    assert!(!gate.is_verified());

    // Critical still completes cleanly when its own prompt succeeds, without opening the window.
    critical_release.send(PresenceOutcome::Verified).unwrap();
    assert!(critical_task.await.unwrap().is_ok());
    assert!(!gate.is_verified());
}
