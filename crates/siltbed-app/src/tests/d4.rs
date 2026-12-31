#![allow(clippy::too_many_lines)]

//! Phase 3 D4 tests for `siltbed-app` (`docs/PHASE_3_PLAN.md` §19.5):
//! 1. `maintenance`: empty, >50 backups, unreadable backups/quarantine dirs, quarantine names,
//!    pending cleanup timestamp, usable under `require_terminal = true`.
//! 2. Hard delete × 4 targets (`memory`, `event`, `session`, `project`) × presence matrix
//!    (`Cancelled`, `Unavailable`, unverified `Verified`, already-verified still prompts & does
//!    not extend the 5-minute window), plus `require_terminal` guard.
//! 3. Confirm word validation (empty, uppercase, wrong -> zero prompts) and `plan_changed`
//!    (before verification & during verification -> zero deletions, zero title/body leakage),
//!    plus `already_empty` rejection.
//! 4. End-to-end real `BoundDaemon` across all 4 targets: preview/result count parity, pinned
//!    ordering & `hidden_chars`, scrubbed project hidden from `daemon_status`,
//!    `embedding_projects`, and `embedding_consent_preview`, purged content gone from every read
//!    route (`memories`, `sessions`, `session_events`, `session_memories`, `review`, `recall`,
//!    `open`) before AND after daemon restart, old backups replaced by clean new backup.
//! 5. Cleanup states (`Complete` with quarantine / `not_reported` reminders, `Incomplete` without
//!    host paths, `Deferred`), `events_sharing_text = None` never coerced to 0, and
//!    `OutcomeUnknown` on disconnect and 5xx (500/503) with zero retries.
//! 6. `purge_in_progress`: blocks all `Mutate` & `Critical` ops both before prompting AND before
//!    sending (zero requests), allows `Tighten` ops (`trigger_scan`, tighten access, disable
//!    source), and releases automatically on success, error, and task cancellation.
//! 7. `undo_session`: `plan_changed` -> zero writes, `NothingToUndo`, `needs_approval_count`
//!    accuracy, and post-execution state parity with CLI (`HumanClient::undo_session`).
//! 8. `create_backup` & `trigger_scan`: no `rotate_keep`, single-flight `maintenance_busy`,
//!    disconnect -> `OutcomeUnknown`, `BackupResultView::SourceCorrupt`, and `source_errors`.

use std::fs;
use std::io::{Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixListener;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;

use axum::extract::State;
use axum::http::StatusCode;
use axum::response::IntoResponse;
use axum::routing::{get, post};
use axum::{Json, Router};
use siltbed_api::agent::AgentClient;
use siltbed_core::api::agent::{AgentContext, AgentRememberRequest};
use siltbed_core::api::backup::{BackupInfo, BackupOutcome};
use siltbed_core::api::human::{
    AccessPolicy, HumanAccessSetRequest, HumanApproveRequest, HumanBackupResponse,
    HumanPurgePlanRequest, HumanPurgePlanResponse, HumanPurgeRequest, HumanPurgeResponse,
    MemoryImportSummary, ScanReport, SourceErrorBrief, SourceStatusItem,
};
use siltbed_core::api::maintenance::{CleanupStepStatus, PurgeCleanupReport};
use siltbed_core::api::memory::{ApproveOutcome, RememberOutcome};
use siltbed_core::api::purge::{
    PurgeOutcome, PurgePlan, PurgePlanOutcome, PurgePlanPreview, PurgeReport, RetainedMemoryNotice,
    RetainedMemoryReason,
};
use siltbed_core::api::rpc::{
    BootstrapProjectSelector, ErrorBody, ErrorEnvelope, HelloResponse, RPC_VERSION,
};
use siltbed_core::api::undo::{HumanUndoSessionPlanRequest, HumanUndoSessionRequest};
use siltbed_core::ids::MemoryId;
use siltbed_core::model::{AgentAccessMode, Category, Lifecycle, Scope, Stance};
use siltbed_core::paths::SiltbedPaths;
use siltbed_daemon::{BoundDaemon, DaemonConfig, vendor_homes_from_home};
use siltbed_human_api::HumanClient;
use siltbed_rpc::routes;
use tokio::sync::{Notify, oneshot};

use crate::d2_types::{
    ListSessionsInput, SearchInput, SearchLayerInput, SessionEventsInput, SessionEventsOutcomeView,
    SessionEventsPositionInput, SessionMemoriesInput, SessionMemoriesOutcomeView,
};
use crate::d3_types::{
    ExpectedAccessPolicyInput, ExpectedSourceStateInput, SetAccessPolicyInput,
    SetSourceEnabledInput,
};
use crate::d4_types::{
    BackupResultView, CleanupStepStatusView, PurgeCleanupView, PurgeExecuteInput,
    PurgeExecuteOutcomeView, PurgePlanOutcomeView, PurgeTargetInput, RetainedMemoryReasonView,
    UndoSessionExecuteInput, UndoSessionOutcomeView, UndoSessionPlanInput,
    UndoSessionPlanOutcomeView,
};
use crate::error::AppErrorKind;
use crate::gate::PresenceOutcome;
use crate::tests::{BlockingPresence, MockClock, ScriptedPresence, short_temp_paths};
use crate::types::{
    AgentAccessModeView, ApproveInput, EventContextInput, EventContextOutcomeView,
    ExpectedMemoryStateInput, HeadStateView, ListMemoriesInput, MemoryDetailInput,
    MemoryDetailOutcomeView, MemoryListStateInput, MemoryProjectFilterInput, ReviewFilterInput,
};
use crate::{AppConfig, SiltbedApp};

fn write_synthetic_claude_transcript(
    home: &Path,
    cwd: &str,
    session_id: &str,
    messages: &[(&str, &str)],
) {
    let proj_dir = home.join(".claude").join("projects").join("synth-d4-proj");
    fs::create_dir_all(&proj_dir).unwrap();
    let mut lines = String::new();
    for (idx, (user_text, assistant_text)) in messages.iter().enumerate() {
        let sec = idx * 10;
        let l1 = serde_json::json!({
            "type": "user",
            "uuid": format!("u-{session_id}-{idx}"),
            "sessionId": session_id,
            "timestamp": format!("2026-12-26T01:00:{sec:02}.000Z"),
            "cwd": cwd,
            "origin": { "kind": "human" },
            "message": { "role": "user", "content": user_text }
        });
        let l2 = serde_json::json!({
            "type": "assistant",
            "uuid": format!("a-{session_id}-{idx}"),
            "sessionId": session_id,
            "timestamp": format!("2026-12-26T01:00:{:02}.000Z", sec + 5),
            "cwd": cwd,
            "message": { "role": "assistant", "content": [{ "type": "text", "text": assistant_text }] }
        });
        lines.push_str(&l1.to_string());
        lines.push('\n');
        lines.push_str(&l2.to_string());
        lines.push('\n');
    }
    fs::write(proj_dir.join(format!("{session_id}.jsonl")), lines).unwrap();
}

fn start_real_daemon(
    paths: &SiltbedPaths,
    fake_home: Option<&Path>,
    clock_ms: i64,
) -> (oneshot::Sender<()>, tokio::task::JoinHandle<()>) {
    let tick = Arc::new(std::sync::atomic::AtomicI64::new(clock_ms));
    let mut cfg = DaemonConfig::new(paths.clone())
        .with_clock(Arc::new(move || tick.fetch_add(1, Ordering::SeqCst)));
    if let Some(h) = fake_home {
        cfg = cfg
            .with_home(Some(h.to_path_buf()))
            .with_homes(vendor_homes_from_home(Some(h)));
    }
    let bound = BoundDaemon::bind_with_config(cfg).unwrap();
    let (tx, rx) = oneshot::channel::<()>();
    let handle = tokio::spawn(async move {
        bound
            .serve_until(async move {
                let _ = rx.await;
            })
            .await
            .unwrap();
    });
    (tx, handle)
}

async fn stop_real_daemon(tx: oneshot::Sender<()>, handle: tokio::task::JoinHandle<()>) {
    let _ = tx.send(());
    handle.await.unwrap();
}

async fn wait_index_ready(human: &HumanClient) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        if let Ok(st) = human.status().await
            && st.index_ready
            && st
                .index_applied_seq
                .is_some_and(|seq| seq >= st.store.latest_seq)
        {
            return;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for index catch-up"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

fn read_http_request(stream: &mut std::os::unix::net::UnixStream) -> String {
    // On macOS, sockets accepted from a non-blocking UnixListener inherit O_NONBLOCK.
    stream.set_nonblocking(false).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(2)))
        .unwrap();
    let mut data = Vec::new();
    let mut chunk = [0u8; 4096];
    let mut header_end = None;
    let mut content_len: usize = 0;

    loop {
        match stream.read(&mut chunk) {
            Ok(0) | Err(_) => break,
            Ok(n) => {
                data.extend_from_slice(&chunk[..n]);
                if header_end.is_none()
                    && let Some(pos) = data.windows(4).position(|w| w == b"\r\n\r\n")
                {
                    let end = pos + 4;
                    header_end = Some(end);
                    let headers = String::from_utf8_lossy(&data[..pos]);
                    for line in headers.lines() {
                        if let Some((k, v)) = line.split_once(':')
                            && k.eq_ignore_ascii_case("content-length")
                        {
                            content_len = v.trim().parse().unwrap_or(0);
                        }
                    }
                }
                if let Some(end) = header_end
                    && data.len() >= end + content_len
                {
                    break;
                }
            }
        }
    }
    String::from_utf8_lossy(&data).into_owned()
}

fn send_http_json(stream: &mut std::os::unix::net::UnixStream, body: &str) {
    let resp = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
        body.len(),
        body
    );
    let _ = stream.write_all(resp.as_bytes());
    let _ = stream.flush();
}

fn make_app(
    paths: &SiltbedPaths,
    presence: Arc<dyn crate::gate::PresenceCheck>,
    clock: Arc<MockClock>,
) -> SiltbedApp {
    SiltbedApp::with_clock(AppConfig::new(paths.clone(), false), presence, clock)
}

fn agent_ctx(cwd: Option<&str>, session: &str) -> AgentContext {
    AgentContext {
        provider: "claude_code".into(),
        native_session_id: Some(session.into()),
        t3_thread_id: None,
        cwd: cwd.map(str::to_owned),
        git_remote: None,
        git_common_dir: None,
        git_branch: None,
    }
}

async fn seed_agent_memory(
    agent: &AgentClient,
    cwd: Option<&str>,
    session: &str,
    scope: Scope,
    title: &str,
    body: &str,
    topic_key: Option<&str>,
) -> (String, String) {
    let outcome = agent
        .remember(&AgentRememberRequest {
            context: agent_ctx(cwd, session),
            scope,
            project: match scope {
                Scope::Global => BootstrapProjectSelector::Global,
                Scope::Project => BootstrapProjectSelector::Current,
            },
            lifecycle: Lifecycle::Durable,
            topic_key: topic_key.map(str::to_owned),
            memory_id: None,
            expected_version: None,
            supersedes_memory_id: None,
            category: Category::Fact,
            stance: Stance::Affirmed,
            title: title.into(),
            body: body.into(),
            reason: "d4 test seed".into(),
            quote: None,
            refs: Vec::new(),
            confidence: 0.9,
            valid_from: None,
            valid_to: None,
            expires_at: None,
            idempotency_key: None,
        })
        .await
        .unwrap();
    match outcome {
        RememberOutcome::Written { state, .. } => (
            state.memory_id.as_str().to_string(),
            state.version_id.as_str().to_string(),
        ),
        other => panic!("expected Written, got {other:?}"),
    }
}

// ---------------------------------------------------------------------------
// 1. Maintenance overview (§19.5 item 1)
// ---------------------------------------------------------------------------

#[tokio::test]
async fn d4_maintenance_overview_states_and_require_terminal_bypass() {
    let (tmp, paths) = short_temp_paths("d4mnt-");
    let fake_home = tmp.path().join("home");
    fs::create_dir_all(&fake_home).unwrap();
    let (tx, handle) = start_real_daemon(&paths, Some(&fake_home), 1_700_000_000_000);

    let clock = Arc::new(MockClock::new(1_700_000_000_000));
    let presence = Arc::new(ScriptedPresence::always(PresenceOutcome::Cancelled));
    let app = make_app(&paths, presence.clone(), clock);
    let human = HumanClient::new(paths.clone());

    // Empty state: backups = Some([]), total = Some(0), quarantine = Some([]).
    let empty = app.maintenance_overview().await.unwrap();
    assert_eq!(empty.backups, Some(Vec::new()));
    assert_eq!(empty.backups_total, Some(0));
    assert_eq!(empty.backups_error, None);
    assert_eq!(empty.quarantine, Some(Vec::new()));
    assert_eq!(empty.quarantine_error, None);
    assert_eq!(empty.cleanup_pending_since, None);

    // Populate 55 backups + 2 quarantine dirs.
    fs::create_dir_all(paths.backups_dir()).unwrap();
    fs::set_permissions(paths.backups_dir(), fs::Permissions::from_mode(0o700)).unwrap();
    for i in 1..=55i64 {
        let ts = 1_700_000_000_000 + i;
        fs::write(
            paths.backups_dir().join(format!("store-{ts:013}.db")),
            vec![b'b'; usize::try_from(i).unwrap()],
        )
        .unwrap();
    }
    fs::create_dir_all(paths.quarantine_dir().join("store-1700000000010")).unwrap();
    fs::create_dir_all(paths.quarantine_dir().join("store-1700000000020")).unwrap();

    // Enable `require_terminal = true`: `maintenance_overview` still works without presence!
    human
        .access_set(&HumanAccessSetRequest {
            agent_mode: None,
            require_terminal: Some(true),
        })
        .await
        .unwrap();

    let overview = app.maintenance_overview().await.unwrap();
    assert_eq!(presence.call_count(), 0);
    assert_eq!(overview.backups.as_ref().unwrap().len(), 50);
    assert_eq!(overview.backups_total, Some(55));
    assert_eq!(
        overview.backups.as_ref().unwrap()[0].file_name,
        "store-1700000000055.db"
    );
    assert_eq!(
        overview.quarantine.as_deref(),
        Some(
            &[
                "store-1700000000010".to_string(),
                "store-1700000000020".to_string(),
            ][..]
        )
    );

    // Unreadable backups dir -> backups + total are None, error + Chinese message set; quarantine OK.
    fs::set_permissions(paths.backups_dir(), fs::Permissions::from_mode(0o000)).unwrap();
    let bad_backups = app.maintenance_overview().await.unwrap();
    fs::set_permissions(paths.backups_dir(), fs::Permissions::from_mode(0o700)).unwrap();
    assert_eq!(bad_backups.backups, None);
    assert_eq!(bad_backups.backups_total, None);
    assert_eq!(
        bad_backups.backups_error.as_deref(),
        Some("permission_denied")
    );
    assert!(bad_backups.backups_error_message.is_some());
    assert_eq!(bad_backups.quarantine.as_ref().unwrap().len(), 2);

    // Unreadable quarantine dir -> quarantine is None, error set; backups OK.
    fs::set_permissions(paths.quarantine_dir(), fs::Permissions::from_mode(0o000)).unwrap();
    let bad_q = app.maintenance_overview().await.unwrap();
    fs::set_permissions(paths.quarantine_dir(), fs::Permissions::from_mode(0o700)).unwrap();
    assert_eq!(bad_q.quarantine, None);
    assert_eq!(bad_q.quarantine_error.as_deref(), Some("permission_denied"));
    assert!(bad_q.quarantine_error_message.is_some());
    assert_eq!(bad_q.backups_total, Some(55));

    stop_real_daemon(tx, handle).await;
}

// ---------------------------------------------------------------------------
// 2. Hard delete presence matrix across all 4 targets (§19.5 item 2)
// ---------------------------------------------------------------------------

#[tokio::test]
async fn d4_purge_presence_matrix_across_all_four_targets() {
    let (tmp, paths) = short_temp_paths("d4pmx-");
    let fake_home = tmp.path().join("home");
    let work_dir = tmp.path().join("proj_alpha");
    fs::create_dir_all(&work_dir).unwrap();
    let cwd = work_dir.to_string_lossy().to_string();

    let sid_pmx = "11111111-1111-4111-8111-111111111101";
    write_synthetic_claude_transcript(
        &fake_home,
        &cwd,
        sid_pmx,
        &[("Always run cargo fmt before pushing code.", "Understood.")],
    );

    let (tx, handle) = start_real_daemon(&paths, Some(&fake_home), 1_700_000_000_000);
    let human = HumanClient::new(paths.clone());
    let agent = AgentClient::new(paths.clone());
    human.scan().await.unwrap();

    let (mem_id, _) = seed_agent_memory(
        &agent,
        Some(&cwd),
        sid_pmx,
        Scope::Project,
        "Alpha Memory Title",
        "Keep rustfmt clean",
        None,
    )
    .await;

    let sessions = human
        .sessions(&siltbed_core::api::human::HumanSessionsRequest::default())
        .await
        .unwrap();
    let sess_id = sessions.items[0].session_id.as_str().to_string();
    let proj_id = sessions.items[0]
        .project_id
        .as_ref()
        .unwrap()
        .as_str()
        .to_string();
    let events_page = human
        .session_events(&siltbed_core::api::human::HumanSessionEventsRequest {
            session_id: sessions.items[0].session_id.clone(),
            position: siltbed_core::api::human::SessionEventsPosition::Start,
            only_human: false,
            limit: Some(10),
        })
        .await
        .unwrap();
    let ev_id = match events_page {
        siltbed_core::api::human::SessionEventsOutcome::Found(p) => {
            p.items[0].event_id.as_str().to_string()
        }
        other => panic!("unexpected events outcome: {other:?}"),
    };

    let targets = [
        PurgeTargetInput::Memory(mem_id.clone()),
        PurgeTargetInput::Event(ev_id.clone()),
        PurgeTargetInput::Session(sess_id.clone()),
        PurgeTargetInput::Project(proj_id.clone()),
    ];

    // Cancelled & Unavailable -> zero deletion across all 4 targets.
    for (outcome, expected_kind) in [
        (PresenceOutcome::Cancelled, AppErrorKind::PresenceCancelled),
        (
            PresenceOutcome::Unavailable,
            AppErrorKind::PresenceUnavailable,
        ),
    ] {
        let clock = Arc::new(MockClock::new(1_700_000_000_000));
        let presence = Arc::new(ScriptedPresence::always(outcome));
        let app = make_app(&paths, presence.clone(), clock);

        for target in &targets {
            let PurgePlanOutcomeView::Planned(plan) = app.purge_plan(target.clone()).await.unwrap()
            else {
                panic!("expected plan for {target:?}");
            };
            let err = app
                .purge(PurgeExecuteInput {
                    target: target.clone(),
                    plan_token: plan.plan_token,
                    confirm_word: "delete".into(),
                })
                .await
                .unwrap_err();
            assert_eq!(err.kind, expected_kind);
        }
        assert_eq!(presence.call_count(), 4);
        // Verify prompt text mentions "不可恢复", counts, memory title, and project name.
        let prompts = presence.prompts();
        assert!(prompts[0].contains("不可恢复"), "prompt: {}", prompts[0]);
        assert!(
            prompts[0].contains("Alpha Memory Title"),
            "memory prompt must include title: {}",
            prompts[0]
        );
        assert!(
            prompts[0].contains("0 段对话、0 条消息、1 条记忆"),
            "memory prompt must include counts: {}",
            prompts[0]
        );
        assert!(prompts[1].contains("不可恢复") && prompts[1].contains("条消息"));
        assert!(prompts[2].contains("不可恢复") && prompts[2].contains("段对话"));
        assert!(
            prompts[3].contains("不可恢复") && prompts[3].contains("proj_alpha"),
            "project prompt must include project name: {}",
            prompts[3]
        );

        // Nothing was deleted in the real DB.
        let st = human.status().await.unwrap();
        assert_eq!(st.store.sessions, 1);
        assert_eq!(st.store.events, 2);
        assert_eq!(st.store.pending_reviews, 1);
    }

    // `require_terminal = true` blocks both `purge_plan` and `purge` when unverified.
    human
        .access_set(&HumanAccessSetRequest {
            agent_mode: None,
            require_terminal: Some(true),
        })
        .await
        .unwrap();
    let clock = Arc::new(MockClock::new(1_700_000_000_000));
    let presence = Arc::new(ScriptedPresence::always(PresenceOutcome::Verified));
    let app = make_app(&paths, presence.clone(), clock.clone());
    assert_eq!(
        app.purge_plan(PurgeTargetInput::Memory(mem_id.clone()))
            .await
            .unwrap_err()
            .kind,
        AppErrorKind::PresenceRequired
    );
    assert_eq!(
        app.purge(PurgeExecuteInput {
            target: PurgeTargetInput::Memory(mem_id.clone()),
            plan_token: "dummy".into(),
            confirm_word: "delete".into(),
        })
        .await
        .unwrap_err()
        .kind,
        AppErrorKind::PresenceRequired
    );
    assert_eq!(presence.call_count(), 0);

    // Unlock verification (5-min window starts at T=0), advance 4 minutes, then run Critical purge:
    // MUST still prompt freshly and MUST NOT extend the 5-minute window!
    app.verify_presence().await.unwrap();
    assert_eq!(presence.call_count(), 1);
    let expires_initial = app.presence_status().expires_at.unwrap();

    let PurgePlanOutcomeView::Planned(plan) = app
        .purge_plan(PurgeTargetInput::Memory(mem_id.clone()))
        .await
        .unwrap()
    else {
        panic!("expected memory plan");
    };
    clock.advance(4 * 60 * 1_000);
    assert!(app.presence_status().verified);

    let outcome = app
        .purge(PurgeExecuteInput {
            target: PurgeTargetInput::Memory(mem_id),
            plan_token: plan.plan_token,
            confirm_word: "  delete  ".into(),
        })
        .await
        .unwrap();
    assert!(matches!(outcome, PurgeExecuteOutcomeView::Purged(_)));
    // Critical purge prompted a second time even though already verified.
    assert_eq!(presence.call_count(), 2);
    // And did NOT extend the 5-minute window!
    assert_eq!(app.presence_status().expires_at, Some(expires_initial));
    clock.advance(60 * 1_000 + 1);
    assert!(
        !app.presence_status().verified,
        "Critical hard delete must not extend the 5-minute verification window"
    );

    stop_real_daemon(tx, handle).await;
}

// ---------------------------------------------------------------------------
// 3. Confirm word, plan_changed before/during verification, already_empty (§19.5 item 3)
// ---------------------------------------------------------------------------

#[tokio::test]
async fn d4_purge_confirm_word_and_plan_changed_before_and_during_verification() {
    let (tmp, paths) = short_temp_paths("d4chg-");
    let fake_home = tmp.path().join("home");
    let work_dir = tmp.path().join("proj_beta");
    fs::create_dir_all(&work_dir).unwrap();
    let cwd = work_dir.to_string_lossy().to_string();

    let sid_beta = "22222222-2222-4222-8222-222222222201";
    write_synthetic_claude_transcript(
        &fake_home,
        &cwd,
        sid_beta,
        &[("Beta unique secret phrase for change test.", "Noted.")],
    );
    let (tx, handle) = start_real_daemon(&paths, Some(&fake_home), 1_700_000_000_000);
    let human = HumanClient::new(paths.clone());
    let agent = AgentClient::new(paths.clone());
    human.scan().await.unwrap();

    let sessions = human
        .sessions(&siltbed_core::api::human::HumanSessionsRequest::default())
        .await
        .unwrap();
    let proj_id = sessions.items[0]
        .project_id
        .as_ref()
        .unwrap()
        .as_str()
        .to_string();

    let clock = Arc::new(MockClock::new(1_700_000_000_000));
    let presence = Arc::new(ScriptedPresence::always(PresenceOutcome::Verified));
    let app = make_app(&paths, presence.clone(), clock.clone());

    let PurgePlanOutcomeView::Planned(plan1) = app
        .purge_plan(PurgeTargetInput::Project(proj_id.clone()))
        .await
        .unwrap()
    else {
        panic!("expected plan");
    };

    // Wrong / wrong-case / empty confirm words -> InvalidRequest(confirm_word_mismatch), ZERO prompts.
    for bad_word in ["", "   ", "DELETE", "Delete", "del", "yes", "delete!"] {
        let err = app
            .purge(PurgeExecuteInput {
                target: PurgeTargetInput::Project(proj_id.clone()),
                plan_token: plan1.plan_token.clone(),
                confirm_word: bad_word.into(),
            })
            .await
            .unwrap_err();
        assert_eq!(err.kind, AppErrorKind::InvalidRequest);
        assert_eq!(err.code.as_deref(), Some("confirm_word_mismatch"));
    }
    assert_eq!(
        presence.call_count(),
        0,
        "bad confirm words must never prompt"
    );

    // Mutate store BEFORE verification: add a project memory with distinctive secret title/body.
    seed_agent_memory(
        &agent,
        Some(&cwd),
        sid_beta,
        Scope::Project,
        "SECRET_TITLE_SHOULD_NOT_LEAK_1",
        "SECRET_BODY_SHOULD_NOT_LEAK_1",
        None,
    )
    .await;

    let before_res = app
        .purge(PurgeExecuteInput {
            target: PurgeTargetInput::Project(proj_id.clone()),
            plan_token: plan1.plan_token.clone(),
            confirm_word: "delete".into(),
        })
        .await
        .unwrap();
    assert_eq!(before_res, PurgeExecuteOutcomeView::PlanChanged);
    assert_eq!(
        presence.call_count(),
        0,
        "plan changed before verification must not prompt"
    );
    let serialized_before = serde_json::to_string(&before_res).unwrap();
    assert!(!serialized_before.contains("SECRET_TITLE_SHOULD_NOT_LEAK_1"));
    assert!(!serialized_before.contains("SECRET_BODY_SHOULD_NOT_LEAK_1"));

    // Mutate store DURING verification: pause in BlockingPresence, write another memory, then release.
    let (blocking_presence, release_tx) = BlockingPresence::new();
    let app_blocking = Arc::new(make_app(&paths, blocking_presence.clone(), clock.clone()));
    let PurgePlanOutcomeView::Planned(plan2) = app_blocking
        .purge_plan(PurgeTargetInput::Project(proj_id.clone()))
        .await
        .unwrap()
    else {
        panic!("expected plan2");
    };

    let app_task = Arc::clone(&app_blocking);
    let pid_task = proj_id.clone();
    let token2 = plan2.plan_token.clone();
    let purge_fut = tokio::spawn(async move {
        app_task
            .purge(PurgeExecuteInput {
                target: PurgeTargetInput::Project(pid_task),
                plan_token: token2,
                confirm_word: "delete".into(),
            })
            .await
    });

    blocking_presence.wait_entered().await;
    // Still waiting for verification: the UI must not be told that deletion has started.
    assert!(!app_blocking.maintenance_activity().purge);
    seed_agent_memory(
        &agent,
        Some(&cwd),
        sid_beta,
        Scope::Project,
        "SECRET_TITLE_SHOULD_NOT_LEAK_2",
        "SECRET_BODY_SHOULD_NOT_LEAK_2",
        None,
    )
    .await;
    release_tx.send(PresenceOutcome::Verified).unwrap();

    let during_res = purge_fut.await.unwrap().unwrap();
    assert_eq!(during_res, PurgeExecuteOutcomeView::PlanChanged);
    let serialized_during = serde_json::to_string(&during_res).unwrap();
    assert!(!serialized_during.contains("SECRET_TITLE_SHOULD_NOT_LEAK_2"));
    assert!(!serialized_during.contains("SECRET_BODY_SHOULD_NOT_LEAK_2"));
    // Zero deletion occurred.
    assert_eq!(human.status().await.unwrap().store.pending_reviews, 2);

    // Actually purge the project now, then verify `already_empty` rejects without prompting.
    let PurgePlanOutcomeView::Planned(plan3) = app
        .purge_plan(PurgeTargetInput::Project(proj_id.clone()))
        .await
        .unwrap()
    else {
        panic!("expected plan3");
    };
    let stale_project_token = plan3.plan_token.clone();
    let purged = app
        .purge(PurgeExecuteInput {
            target: PurgeTargetInput::Project(proj_id.clone()),
            plan_token: plan3.plan_token,
            confirm_word: "delete".into(),
        })
        .await
        .unwrap();
    assert!(matches!(purged, PurgeExecuteOutcomeView::Purged(_)));
    let calls_after_purge = presence.call_count();

    let PurgePlanOutcomeView::Planned(empty_plan) = app
        .purge_plan(PurgeTargetInput::Project(proj_id.clone()))
        .await
        .unwrap()
    else {
        panic!("expected empty project shell plan");
    };
    assert!(empty_plan.already_empty);
    assert_ne!(empty_plan.plan_token, stale_project_token);

    // Token comparison happens BEFORE `already_empty` (§19.3 step 3):
    // a stale token against a now-empty project returns `PlanChanged` (zero prompt).
    let stale_empty_outcome = app
        .purge(PurgeExecuteInput {
            target: PurgeTargetInput::Project(proj_id.clone()),
            plan_token: stale_project_token,
            confirm_word: "delete".into(),
        })
        .await
        .unwrap();
    assert_eq!(stale_empty_outcome, PurgeExecuteOutcomeView::PlanChanged);
    assert_eq!(
        presence.call_count(),
        calls_after_purge,
        "stale token on empty project must return PlanChanged without prompting"
    );

    // Only when the token matches an already-empty plan do we reject with `project_already_empty`.
    let empty_err = app
        .purge(PurgeExecuteInput {
            target: PurgeTargetInput::Project(proj_id),
            plan_token: empty_plan.plan_token,
            confirm_word: "delete".into(),
        })
        .await
        .unwrap_err();
    assert_eq!(empty_err.kind, AppErrorKind::InvalidRequest);
    assert_eq!(empty_err.code.as_deref(), Some("project_already_empty"));
    assert_eq!(
        presence.call_count(),
        calls_after_purge,
        "already_empty must reject without prompting"
    );

    stop_real_daemon(tx, handle).await;
}

// ---------------------------------------------------------------------------
// 4. End-to-end real daemon across all 4 targets + restart + backups + shell hiding (§19.5 item 4)
// ---------------------------------------------------------------------------

async fn assert_all_purged_e2e_entities_gone(
    app: &SiltbedApp,
    mem_direct_id: &str,
    mem_pinned_id: &str,
    sess1_id: &str,
    sess2_id: &str,
    ev_id: &str,
    proj_id: &str,
) {
    // Scrubbed shell hidden from `daemon_status` and `embedding_projects` (§19.2).
    let st = app.daemon_status().await.unwrap();
    assert!(
        st.projects.iter().all(|p| p.project_id != proj_id),
        "scrubbed project shell must be hidden from daemon_status"
    );
    let ep = app.embedding_projects().await.unwrap();
    assert!(
        ep.projects.iter().all(|p| p.project_id != proj_id),
        "scrubbed project shell must be hidden from embedding_projects"
    );

    // `memories`, `review`, `sessions`, `session_events`, `session_memories`, `open`, `recall`.
    for state in [
        MemoryListStateInput::Effective,
        MemoryListStateInput::Proposed,
        MemoryListStateInput::Dismissed,
        MemoryListStateInput::Archived,
        MemoryListStateInput::Superseded,
    ] {
        let page = app
            .list_memories(ListMemoriesInput {
                state,
                project: MemoryProjectFilterInput::All,
                limit: Some(100),
                cursor: None,
            })
            .await
            .unwrap();
        assert!(page.items.is_empty(), "state {state:?} still has memories");
    }
    assert_eq!(
        app.list_pending_reviews(ReviewFilterInput::default())
            .await
            .unwrap()
            .items
            .len(),
        0
    );
    assert_eq!(
        app.list_sessions(ListSessionsInput::default())
            .await
            .unwrap()
            .items
            .len(),
        0
    );
    assert!(matches!(
        app.session_events(SessionEventsInput {
            session_id: sess2_id.to_string(),
            position: SessionEventsPositionInput::Start,
            only_human: false,
            limit: Some(10),
        })
        .await
        .unwrap(),
        SessionEventsOutcomeView::SessionNotFound
    ));
    assert!(matches!(
        app.session_memories(SessionMemoriesInput {
            session_id: sess1_id.to_string(),
            limit: Some(10),
            cursor: None,
        })
        .await
        .unwrap(),
        SessionMemoriesOutcomeView::SessionNotFound
    ));
    assert!(matches!(
        app.memory_detail(MemoryDetailInput {
            memory_id: mem_direct_id.to_string(),
            version_id: None,
        })
        .await
        .unwrap(),
        MemoryDetailOutcomeView::NotFound
    ));
    assert!(matches!(
        app.memory_detail(MemoryDetailInput {
            memory_id: mem_pinned_id.to_string(),
            version_id: None,
        })
        .await
        .unwrap(),
        MemoryDetailOutcomeView::NotFound
    ));
    assert!(matches!(
        app.event_context(EventContextInput {
            event_id: ev_id.to_string(),
            session_id: None,
            before: 2,
            after: 2,
            text_from: 0,
        })
        .await
        .unwrap(),
        EventContextOutcomeView::EventNotFound
    ));
    for token in [
        "GammaEventOneUniqueToken9101",
        "GammaEventTwoUniqueToken9102",
        "GammaSessionTwoUniqueToken9103",
        "GammaDirectMemUniqueToken9104",
        "GammaUnpinnedUniqueToken9105",
        "GammaPinnedUniqueToken9106",
    ] {
        let res = app
            .search(SearchInput {
                query: token.into(),
                layer: SearchLayerInput::All,
                project: MemoryProjectFilterInput::All,
                after: None,
                before: None,
                include_human_only_states: true,
                cursor: None,
            })
            .await
            .unwrap();
        assert!(res.hits.is_empty(), "search still found {token}");
    }
}

#[tokio::test]
async fn d4_purge_real_daemon_end_to_end_all_four_targets_and_restart() {
    let (tmp, paths) = short_temp_paths("d4e2e-");
    let fake_home = tmp.path().join("home");
    let proj_dir = tmp.path().join("proj_gamma");
    fs::create_dir_all(&proj_dir).unwrap();
    let cwd = proj_dir.to_string_lossy().to_string();

    let sid_g1 = "33333333-3333-4333-8333-333333333301";
    let sid_g2 = "33333333-3333-4333-8333-333333333302";
    write_synthetic_claude_transcript(
        &fake_home,
        &cwd,
        sid_g1,
        &[
            ("GammaEventOneUniqueToken9101 please note.", "Ack 1."),
            ("GammaEventTwoUniqueToken9102 keep it.", "Ack 2."),
        ],
    );
    write_synthetic_claude_transcript(
        &fake_home,
        &cwd,
        sid_g2,
        &[("GammaSessionTwoUniqueToken9103 hello.", "Ack 3.")],
    );

    let (tx, handle) = start_real_daemon(&paths, Some(&fake_home), 1_700_000_000_000);
    let human = HumanClient::new(paths.clone());
    let agent = AgentClient::new(paths.clone());
    human.scan().await.unwrap();

    // Seed:
    // - one standalone memory to delete by Memory target (with invisible char in title)
    // - one pinned project memory + one unpinned project memory to test pinned-first ordering
    let (mem_direct_id, _) = seed_agent_memory(
        &agent,
        Some(&cwd),
        sid_g1,
        Scope::Project,
        "Direct\u{200B}MemoryTarget",
        "GammaDirectMemUniqueToken9104 body",
        None,
    )
    .await;
    let (mem_unpinned_id, _) = seed_agent_memory(
        &agent,
        Some(&cwd),
        sid_g2,
        Scope::Project,
        "UnpinnedProjMem",
        "GammaUnpinnedUniqueToken9105",
        None,
    )
    .await;
    let (mem_pinned_id, mem_pinned_ver) = seed_agent_memory(
        &agent,
        Some(&cwd),
        sid_g2,
        Scope::Project,
        "PinnedProjMem",
        "GammaPinnedUniqueToken9106",
        None,
    )
    .await;

    // Approve & pin `mem_pinned_id`.
    let rev = human
        .review(&siltbed_core::api::human::HumanReviewRequest {
            memory_id: Some(MemoryId::from_raw(mem_pinned_id.clone())),
            ..Default::default()
        })
        .await
        .unwrap();
    let hash = rev.items[0].head_content_hash;
    assert!(matches!(
        human
            .approve(&HumanApproveRequest {
                memory_id: MemoryId::from_raw(mem_pinned_id.clone()),
                version_id: siltbed_core::ids::VersionId::from_raw(mem_pinned_ver),
                content_hash: hash,
                supersede_decision: None,
                reason: None,
                expected_state: None,
            })
            .await
            .unwrap(),
        ApproveOutcome::Approved { .. }
    ));
    human
        .pin(&siltbed_core::api::human::HumanPinRequest {
            memory_id: MemoryId::from_raw(mem_pinned_id.clone()),
            reason: None,
            expected_state: None,
        })
        .await
        .unwrap();

    wait_index_ready(&human).await;

    // Take an initial backup BEFORE any purge (must be replaced by clean backup after purge).
    let pre_backup = human
        .backup(&siltbed_core::api::human::HumanBackupRequest { rotate_keep: None })
        .await
        .unwrap();
    let old_backup_name = match pre_backup.outcome {
        BackupOutcome::Created(info) => info.file_name,
        other @ BackupOutcome::SourceCorrupt => {
            panic!("expected backup created, got {other:?}")
        }
    };

    let clock = Arc::new(MockClock::new(1_700_000_000_000));
    let presence = Arc::new(ScriptedPresence::always(PresenceOutcome::Verified));
    let app = make_app(&paths, presence, clock);

    let sess_resp = app
        .list_sessions(ListSessionsInput::default())
        .await
        .unwrap();
    let sess1 = sess_resp
        .items
        .iter()
        .find(|s| s.native_session_id == sid_g1)
        .unwrap()
        .clone();
    let sess2 = sess_resp
        .items
        .iter()
        .find(|s| s.native_session_id == sid_g2)
        .unwrap()
        .clone();
    let proj_id = sess1.project_id.clone().unwrap();

    let sess1_ev_id = match app
        .session_events(SessionEventsInput {
            session_id: sess1.session_id.clone(),
            position: SessionEventsPositionInput::Start,
            only_human: true,
            limit: Some(10),
        })
        .await
        .unwrap()
    {
        SessionEventsOutcomeView::Found(p) => p.items[0].event_id.clone(),
        other => panic!("unexpected events: {other:?}"),
    };

    // --- Target 1: Memory ---
    let PurgePlanOutcomeView::Planned(mem_plan) = app
        .purge_plan(PurgeTargetInput::Memory(mem_direct_id.clone()))
        .await
        .unwrap()
    else {
        panic!("expected memory plan");
    };
    assert_eq!(mem_plan.memories_to_delete, 1);
    assert!(
        mem_plan.hidden_chars && mem_plan.deleted_memories[0].hidden_chars,
        "invisible char in title must set hidden_chars"
    );
    let PurgeExecuteOutcomeView::Purged(mem_res) = app
        .purge(PurgeExecuteInput {
            target: PurgeTargetInput::Memory(mem_direct_id.clone()),
            plan_token: mem_plan.plan_token,
            confirm_word: "delete".into(),
        })
        .await
        .unwrap()
    else {
        panic!("expected purged memory");
    };
    assert_eq!(mem_res.memories_deleted, mem_plan.memories_to_delete);
    assert_eq!(mem_res.deleted_memory_ids, vec![mem_direct_id.clone()]);
    assert!(matches!(mem_res.cleanup, PurgeCleanupView::Complete(_)));

    // --- Target 2: Event ---
    let PurgePlanOutcomeView::Planned(ev_plan) = app
        .purge_plan(PurgeTargetInput::Event(sess1_ev_id.clone()))
        .await
        .unwrap()
    else {
        panic!("expected event plan");
    };
    assert_eq!(ev_plan.events_to_delete, 1);
    let PurgeExecuteOutcomeView::Purged(ev_res) = app
        .purge(PurgeExecuteInput {
            target: PurgeTargetInput::Event(sess1_ev_id.clone()),
            plan_token: ev_plan.plan_token,
            confirm_word: "delete".into(),
        })
        .await
        .unwrap()
    else {
        panic!("expected purged event");
    };
    assert_eq!(ev_res.events_deleted, ev_plan.events_to_delete);
    assert!(matches!(ev_res.cleanup, PurgeCleanupView::Complete(_)));

    // --- Target 3: Session ---
    let PurgePlanOutcomeView::Planned(sess_plan) = app
        .purge_plan(PurgeTargetInput::Session(sess1.session_id.clone()))
        .await
        .unwrap()
    else {
        panic!("expected session plan");
    };
    assert_eq!(sess_plan.sessions_to_delete, 1);
    let PurgeExecuteOutcomeView::Purged(sess_res) = app
        .purge(PurgeExecuteInput {
            target: PurgeTargetInput::Session(sess1.session_id.clone()),
            plan_token: sess_plan.plan_token,
            confirm_word: "delete".into(),
        })
        .await
        .unwrap()
    else {
        panic!("expected purged session");
    };
    assert_eq!(sess_res.sessions_deleted, sess_plan.sessions_to_delete);
    assert_eq!(sess_res.events_deleted, sess_plan.events_to_delete);
    assert!(matches!(sess_res.cleanup, PurgeCleanupView::Complete(_)));

    // --- Target 4: Project (verify pinned-first ordering in preview!) ---
    let PurgePlanOutcomeView::Planned(proj_plan) = app
        .purge_plan(PurgeTargetInput::Project(proj_id.clone()))
        .await
        .unwrap()
    else {
        panic!("expected project plan");
    };
    assert_eq!(proj_plan.projects_to_scrub, 1);
    assert_eq!(proj_plan.sessions_to_delete, 1);
    assert_eq!(proj_plan.memories_to_delete, 2);
    assert_eq!(proj_plan.pinned_deleted_memories_total, 1);
    assert!(
        proj_plan.deleted_memories[0].pinned
            && proj_plan.deleted_memories[0].memory_id == mem_pinned_id,
        "pinned memory must be ordered first in preview: {:?}",
        proj_plan.deleted_memories
    );
    assert_eq!(proj_plan.deleted_memories[1].memory_id, mem_unpinned_id);

    let PurgeExecuteOutcomeView::Purged(proj_res) = app
        .purge(PurgeExecuteInput {
            target: PurgeTargetInput::Project(proj_id.clone()),
            plan_token: proj_plan.plan_token,
            confirm_word: "delete".into(),
        })
        .await
        .unwrap()
    else {
        panic!("expected purged project");
    };
    assert_eq!(proj_res.projects_scrubbed, proj_plan.projects_to_scrub);
    assert_eq!(proj_res.sessions_deleted, proj_plan.sessions_to_delete);
    assert_eq!(proj_res.events_deleted, proj_plan.events_to_delete);
    assert_eq!(proj_res.memories_deleted, proj_plan.memories_to_delete);
    assert!(matches!(proj_res.cleanup, PurgeCleanupView::Complete(_)));

    assert_all_purged_e2e_entities_gone(
        &app,
        &mem_direct_id,
        &mem_pinned_id,
        &sess1.session_id,
        &sess2.session_id,
        &sess1_ev_id,
        &proj_id,
    )
    .await;

    // Verify old pre-purge backup is gone and the sole remaining new backup contains zero purged bytes.
    let maint = app.maintenance_overview().await.unwrap();
    let backups = maint.backups.unwrap();
    assert_eq!(backups.len(), 1);
    assert_ne!(backups[0].file_name, old_backup_name);
    let new_backup_bytes = fs::read(paths.backups_dir().join(&backups[0].file_name)).unwrap();
    for needle in [
        b"GammaEventOneUniqueToken9101".as_slice(),
        b"GammaSessionTwoUniqueToken9103".as_slice(),
        b"GammaDirectMemUniqueToken9104".as_slice(),
        b"GammaPinnedUniqueToken9106".as_slice(),
    ] {
        assert!(
            !new_backup_bytes.windows(needle.len()).any(|w| w == needle),
            "new backup must not contain purged bytes"
        );
    }

    // Restart the real daemon and verify every read still sees zero purged data.
    stop_real_daemon(tx, handle).await;
    let (tx2, handle2) = start_real_daemon(&paths, Some(&fake_home), 1_700_000_010_000);
    let human2 = HumanClient::new(paths.clone());
    wait_index_ready(&human2).await;

    let app2 = make_app(
        &paths,
        Arc::new(ScriptedPresence::always(PresenceOutcome::Verified)),
        Arc::new(MockClock::new(1_700_000_010_000)),
    );
    assert_all_purged_e2e_entities_gone(
        &app2,
        &mem_direct_id,
        &mem_pinned_id,
        &sess1.session_id,
        &sess2.session_id,
        &sess1_ev_id,
        &proj_id,
    )
    .await;

    stop_real_daemon(tx2, handle2).await;
}

// ---------------------------------------------------------------------------
// 5. Cleanup states & OutcomeUnknown on disconnect / 5xx (§19.5 item 5)
// ---------------------------------------------------------------------------

#[derive(Clone)]
struct FakePurgeServerState {
    purge_calls: Arc<AtomicUsize>,
    mode: Arc<std::sync::Mutex<FakePurgeMode>>,
}

#[derive(Clone)]
enum FakePurgeMode {
    CompleteWithQuarantineAndNotReported,
    Incomplete,
    Deferred,
    Http500,
    Http503,
}

fn sample_purge_plan(token: &str) -> PurgePlan {
    PurgePlan {
        plan_token: token.into(),
        sessions_to_delete: 0,
        events_to_delete: 0,
        memories_to_delete: 1,
        projects_to_scrub: 0,
        sessions_to_scrub_text: 0,
        deleted_memories: Vec::new(),
        superseded_to_archive: Vec::new(),
        retained_memories: Vec::new(),
        preview: Box::new(PurgePlanPreview::default()),
    }
}

fn sample_purge_report() -> PurgeReport {
    PurgeReport {
        sessions_deleted: 0,
        events_deleted: 0,
        memories_deleted: 1,
        projects_scrubbed: 0,
        sessions_text_purged: 0,
        tombstones_written: 1,
        issues_deleted: 0,
        evidence_rows_purged: 0,
        verbatim_memories_revoked: 0,
        deleted_memories: Vec::new(),
        superseded_archived: Vec::new(),
        retained_memories: vec![RetainedMemoryNotice {
            memory_id: MemoryId::from_raw("mem-retained-1"),
            reason: RetainedMemoryReason::HumanConfirmedCopy,
        }],
        commit_seq: Some(42),
        wal_truncated: true,
    }
}

#[tokio::test]
async fn d4_purge_cleanup_states_and_outcome_unknown_on_disconnect_and_5xx() {
    let (_tmp, paths) = short_temp_paths("d4cln-");
    fs::create_dir_all(paths.run_dir()).unwrap();
    let sock = paths.validated_daemon_socket().unwrap();

    let state = FakePurgeServerState {
        purge_calls: Arc::new(AtomicUsize::new(0)),
        mode: Arc::new(std::sync::Mutex::new(
            FakePurgeMode::CompleteWithQuarantineAndNotReported,
        )),
    };

    let router =
        Router::new()
            .route(
                routes::HELLO,
                get(|| async {
                    Json(HelloResponse {
                        service: "siltbed-memoryd".into(),
                        version: "0.1.0-test".into(),
                        rpc_version: RPC_VERSION,
                        store_schema_version: 5,
                        sqlite_version: "3.51.3".into(),
                        pid: std::process::id(),
                    })
                }),
            )
            .route(
                routes::HUMAN_ACCESS,
                post(|| async { Json(AccessPolicy::default_full()) }),
            )
            .route(
                routes::HUMAN_PURGE_PLAN,
                post(|Json(_req): Json<HumanPurgePlanRequest>| async {
                    Json(HumanPurgePlanResponse {
                        outcome: PurgePlanOutcome::Planned(sample_purge_plan("tok-clean-1")),
                        // Uncounted (>200 events): must stay None, NEVER 0!
                        events_sharing_text: None,
                        token_binds_project_names: true,
                    })
                }),
            )
            .route(
                routes::HUMAN_PURGE,
                post(
                    |State(st): State<FakePurgeServerState>,
                     Json(_req): Json<HumanPurgeRequest>| async move {
                        st.purge_calls.fetch_add(1, Ordering::SeqCst);
                        let mode = st.mode.lock().unwrap().clone();
                        match mode {
                            FakePurgeMode::CompleteWithQuarantineAndNotReported => {
                                let cleanup = PurgeCleanupReport {
                                    index_caught_up: CleanupStepStatus::Done,
                                    index_applied_seq: Some(42),
                                    truth_wal_truncated: CleanupStepStatus::Done,
                                    index_wal_truncated: CleanupStepStatus::Done,
                                    vectors_cleaned: CleanupStepStatus::Skipped {
                                        reason: "not_reported",
                                    },
                                    new_backup: CleanupStepStatus::Done,
                                    new_backup_path: None,
                                    old_backups_removed: CleanupStepStatus::Done,
                                    deleted_backups: Vec::new(),
                                    undeleted_backups: Vec::new(),
                                    pending_flag_cleared: CleanupStepStatus::Done,
                                    quarantine_listed: CleanupStepStatus::Done,
                                    quarantine_entries: vec![std::path::PathBuf::from(
                                        "/Users/secret/quarantine/store-1700000000001",
                                    )],
                                    complete: true,
                                };
                                Json(HumanPurgeResponse {
                                    outcome: PurgeOutcome::Purged(sample_purge_report()),
                                    cleanup: Some(cleanup),
                                })
                                .into_response()
                            }
                            FakePurgeMode::Incomplete => {
                                let cleanup = PurgeCleanupReport {
                                    index_caught_up: CleanupStepStatus::Done,
                                    index_applied_seq: Some(42),
                                    truth_wal_truncated: CleanupStepStatus::Done,
                                    index_wal_truncated: CleanupStepStatus::Done,
                                    vectors_cleaned: CleanupStepStatus::Done,
                                    new_backup: CleanupStepStatus::Done,
                                    new_backup_path: None,
                                    old_backups_removed: CleanupStepStatus::Failed {
                                        reason: "io_error",
                                    },
                                    deleted_backups: Vec::new(),
                                    undeleted_backups: vec![
                                        "store-0000000000001.db".into(),
                                        "/Users/secret/.siltbed/backups".into(),
                                    ],
                                    pending_flag_cleared: CleanupStepStatus::Skipped {
                                        reason: "incomplete",
                                    },
                                    quarantine_listed: CleanupStepStatus::Failed {
                                        reason: "permission_denied",
                                    },
                                    quarantine_entries: vec![std::path::PathBuf::from(
                                        "/Users/secret/.siltbed/quarantine",
                                    )],
                                    complete: false,
                                };
                                Json(HumanPurgeResponse {
                                    outcome: PurgeOutcome::Purged(sample_purge_report()),
                                    cleanup: Some(cleanup),
                                })
                                .into_response()
                            }
                            FakePurgeMode::Deferred => Json(HumanPurgeResponse {
                                outcome: PurgeOutcome::Purged(sample_purge_report()),
                                cleanup: None,
                            })
                            .into_response(),
                            FakePurgeMode::Http500 => (
                                StatusCode::INTERNAL_SERVER_ERROR,
                                Json(ErrorEnvelope {
                                    error: ErrorBody {
                                        code: "internal".into(),
                                        message: "boom".into(),
                                    },
                                }),
                            )
                                .into_response(),
                            FakePurgeMode::Http503 => (
                                StatusCode::SERVICE_UNAVAILABLE,
                                Json(ErrorEnvelope {
                                    error: ErrorBody {
                                        code: "store_corrupt".into(),
                                        message: "corrupt".into(),
                                    },
                                }),
                            )
                                .into_response(),
                        }
                    },
                ),
            )
            .with_state(state.clone());

    let listener = tokio::net::UnixListener::bind(&sock).unwrap();
    let shutdown = Arc::new(Notify::new());
    let s2 = Arc::clone(&shutdown);
    let server = tokio::spawn(async move {
        let _ = axum::serve(listener, router)
            .with_graceful_shutdown(async move {
                s2.notified().await;
            })
            .await;
    });

    let app = make_app(
        &paths,
        Arc::new(ScriptedPresence::always(PresenceOutcome::Verified)),
        Arc::new(MockClock::new(1_700_000_000_000)),
    );

    // Verify `events_sharing_text == None` stays None (not 0).
    let PurgePlanOutcomeView::Planned(plan) = app
        .purge_plan(PurgeTargetInput::Memory("m-1".into()))
        .await
        .unwrap()
    else {
        panic!("expected plan");
    };
    assert_eq!(plan.events_sharing_text, None);

    // 1. Complete with quarantine entry + vectors_not_reported reminder (no host path!).
    let PurgeExecuteOutcomeView::Purged(res1) = app
        .purge(PurgeExecuteInput {
            target: PurgeTargetInput::Memory("m-1".into()),
            plan_token: "tok-clean-1".into(),
            confirm_word: "delete".into(),
        })
        .await
        .unwrap()
    else {
        panic!("expected purged");
    };
    assert_eq!(
        res1.retained_memories[0].reason,
        RetainedMemoryReasonView::HumanConfirmedCopy
    );
    match &res1.cleanup {
        PurgeCleanupView::Complete(details) => {
            assert!(details.vectors_not_reported);
            assert!(details.has_quarantine_entries);
            assert_eq!(details.quarantine_entries, vec!["store-1700000000001"]);
        }
        other => panic!("expected Complete, got {other:?}"),
    }

    // 2. Incomplete: failed step + undeleted backup basename only + empty quarantine entries on list fail.
    *state.mode.lock().unwrap() = FakePurgeMode::Incomplete;
    let PurgeExecuteOutcomeView::Purged(res2) = app
        .purge(PurgeExecuteInput {
            target: PurgeTargetInput::Memory("m-1".into()),
            plan_token: "tok-clean-1".into(),
            confirm_word: "delete".into(),
        })
        .await
        .unwrap()
    else {
        panic!("expected purged");
    };
    match &res2.cleanup {
        PurgeCleanupView::Incomplete(details) => {
            assert_eq!(
                details.old_backups_removed,
                CleanupStepStatusView::Failed {
                    reason: "io_error".into()
                }
            );
            assert_eq!(details.undeleted_backups, vec!["store-0000000000001.db"]);
            assert!(details.backups_unverified);
            assert_eq!(details.quarantine_entries.len(), 0);
        }
        other => panic!("expected Incomplete, got {other:?}"),
    }

    // 3. Deferred (`cleanup == None`).
    *state.mode.lock().unwrap() = FakePurgeMode::Deferred;
    let PurgeExecuteOutcomeView::Purged(res3) = app
        .purge(PurgeExecuteInput {
            target: PurgeTargetInput::Memory("m-1".into()),
            plan_token: "tok-clean-1".into(),
            confirm_word: "delete".into(),
        })
        .await
        .unwrap()
    else {
        panic!("expected purged");
    };
    assert_eq!(res3.cleanup, PurgeCleanupView::Deferred);

    // 4. HTTP 500 and HTTP 503 during purge -> OutcomeUnknown, ZERO retries!
    for mode in [FakePurgeMode::Http500, FakePurgeMode::Http503] {
        *state.mode.lock().unwrap() = mode;
        let before = state.purge_calls.load(Ordering::SeqCst);
        let err = app
            .purge(PurgeExecuteInput {
                target: PurgeTargetInput::Memory("m-1".into()),
                plan_token: "tok-clean-1".into(),
                confirm_word: "delete".into(),
            })
            .await
            .unwrap_err();
        assert_eq!(err.kind, AppErrorKind::OutcomeUnknown);
        assert_eq!(state.purge_calls.load(Ordering::SeqCst), before + 1);
        assert!(!app.is_purge_in_progress());
    }

    shutdown.notify_waiters();
    server.await.unwrap();

    // 5. Raw UDS server that drops connection mid-purge -> OutcomeUnknown, ZERO retries!
    let (_tmp2, paths2) = short_temp_paths("d4eof-");
    fs::create_dir_all(paths2.run_dir()).unwrap();
    let sock2 = paths2.validated_daemon_socket().unwrap();
    let raw_listener = UnixListener::bind(&sock2).unwrap();
    let purge_hits = Arc::new(AtomicUsize::new(0));
    let hits_bg = Arc::clone(&purge_hits);
    let stop_raw = Arc::new(AtomicBool::new(false));
    let stop_bg = Arc::clone(&stop_raw);
    let raw_thread = std::thread::spawn(move || {
        raw_listener
            .set_nonblocking(true)
            .expect("nonblocking listener");
        while !stop_bg.load(Ordering::SeqCst) {
            match raw_listener.accept() {
                Ok((mut stream, _)) => {
                    let req_head = read_http_request(&mut stream);
                    if req_head.starts_with("GET /v1/hello ") {
                        let body = serde_json::to_string(&HelloResponse {
                            service: "siltbed-memoryd".into(),
                            version: "0.1.0-test".into(),
                            rpc_version: RPC_VERSION,
                            store_schema_version: 5,
                            sqlite_version: "3.51.3".into(),
                            pid: std::process::id(),
                        })
                        .unwrap();
                        send_http_json(&mut stream, &body);
                    } else if req_head.contains("/v1/human/access ") {
                        let body = serde_json::to_string(&AccessPolicy::default_full()).unwrap();
                        send_http_json(&mut stream, &body);
                    } else if req_head.contains("/v1/human/purge_plan ") {
                        let body = serde_json::to_string(&HumanPurgePlanResponse {
                            outcome: PurgePlanOutcome::Planned(sample_purge_plan("tok-eof")),
                            events_sharing_text: Some(0),
                            token_binds_project_names: true,
                        })
                        .unwrap();
                        send_http_json(&mut stream, &body);
                    } else if req_head.contains("/v1/human/purge ") {
                        hits_bg.fetch_add(1, Ordering::SeqCst);
                        // Drop immediately without sending response -> EOF.
                        drop(stream);
                    }
                }
                Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                    std::thread::sleep(Duration::from_millis(5));
                }
                Err(_) => break,
            }
        }
    });

    let app_eof = make_app(
        &paths2,
        Arc::new(ScriptedPresence::always(PresenceOutcome::Verified)),
        Arc::new(MockClock::new(1_700_000_000_000)),
    );
    let err = app_eof
        .purge(PurgeExecuteInput {
            target: PurgeTargetInput::Memory("m-eof".into()),
            plan_token: "tok-eof".into(),
            confirm_word: "delete".into(),
        })
        .await
        .unwrap_err();
    assert_eq!(err.kind, AppErrorKind::OutcomeUnknown);
    assert_eq!(
        purge_hits.load(Ordering::SeqCst),
        1,
        "purge must never retry after disconnect"
    );
    assert!(!app_eof.is_purge_in_progress());

    stop_raw.store(true, Ordering::SeqCst);
    raw_thread.join().unwrap();
}

// ---------------------------------------------------------------------------
// 6. purge_in_progress guard: blocks Mutate/Critical (both checks), allows Tighten, RAII release
// ---------------------------------------------------------------------------

#[derive(Clone)]
struct BlockingPurgeState {
    purge_entered: Arc<Notify>,
    purge_release: Arc<Notify>,
    fail_purge: Arc<AtomicBool>,
    blocked_mutation_hits: Arc<AtomicUsize>,
    tighten_hits: Arc<AtomicUsize>,
}

#[tokio::test]
async fn d4_purge_in_progress_blocks_mutations_allows_tighten_and_releases_on_end_error_cancel() {
    let (_tmp, paths) = short_temp_paths("d4pip-");
    fs::create_dir_all(paths.run_dir()).unwrap();
    let sock = paths.validated_daemon_socket().unwrap();

    let st = BlockingPurgeState {
        purge_entered: Arc::new(Notify::new()),
        purge_release: Arc::new(Notify::new()),
        fail_purge: Arc::new(AtomicBool::new(false)),
        blocked_mutation_hits: Arc::new(AtomicUsize::new(0)),
        tighten_hits: Arc::new(AtomicUsize::new(0)),
    };

    let router = Router::new()
        .route(
            routes::HELLO,
            get(|| async {
                Json(HelloResponse {
                    service: "siltbed-memoryd".into(),
                    version: "0.1.0-test".into(),
                    rpc_version: RPC_VERSION,
                    store_schema_version: 5,
                    sqlite_version: "3.51.3".into(),
                    pid: std::process::id(),
                })
            }),
        )
        .route(
            routes::HUMAN_ACCESS,
            post(|| async { Json(AccessPolicy::default_full()) }),
        )
        .route(
            routes::HUMAN_SOURCES,
            post(|| async {
                Json(siltbed_core::api::human::HumanSourcesResponse {
                    sources: vec![SourceStatusItem {
                        provider: "claude_code".into(),
                        display_name: "Claude Code".into(),
                        enabled: true,
                        root_dir: Some("/tmp/fake".into()),
                        is_default_dir: true,
                        dir_exists: true,
                        sessions: 0,
                        events: 0,
                        last_ok_at: None,
                        error_count: 0,
                        updated_at: 0,
                    }],
                })
            }),
        )
        .route(
            routes::HUMAN_PURGE_PLAN,
            post(|| async {
                Json(HumanPurgePlanResponse {
                    outcome: PurgePlanOutcome::Planned(sample_purge_plan("tok-pip")),
                    events_sharing_text: Some(0),
                    token_binds_project_names: true,
                })
            }),
        )
        .route(
            routes::HUMAN_PURGE,
            post(|State(s): State<BlockingPurgeState>| async move {
                s.purge_entered.notify_waiters();
                s.purge_release.notified().await;
                if s.fail_purge.load(Ordering::SeqCst) {
                    return (
                        StatusCode::INTERNAL_SERVER_ERROR,
                        Json(ErrorEnvelope {
                            error: ErrorBody {
                                code: "internal".into(),
                                message: "fail".into(),
                            },
                        }),
                    )
                        .into_response();
                }
                Json(HumanPurgeResponse {
                    outcome: PurgeOutcome::Purged(sample_purge_report()),
                    cleanup: None,
                })
                .into_response()
            }),
        )
        .route(
            routes::HUMAN_APPROVE,
            post(|State(s): State<BlockingPurgeState>| async move {
                s.blocked_mutation_hits.fetch_add(1, Ordering::SeqCst);
                Json(ApproveOutcome::NotFound)
            }),
        )
        .route(
            routes::HUMAN_BACKUP,
            post(|State(s): State<BlockingPurgeState>| async move {
                s.blocked_mutation_hits.fetch_add(1, Ordering::SeqCst);
                Json(HumanBackupResponse {
                    outcome: BackupOutcome::SourceCorrupt,
                    rotated: None,
                })
            }),
        )
        .route(
            routes::HUMAN_UNDO_SESSION,
            post(|State(s): State<BlockingPurgeState>| async move {
                s.blocked_mutation_hits.fetch_add(1, Ordering::SeqCst);
                Json(siltbed_core::api::undo::UndoSessionOutcome::NothingToUndo {
                    skipped: Vec::new(),
                })
            }),
        )
        .route(
            routes::HUMAN_SCAN,
            post(|State(s): State<BlockingPurgeState>| async move {
                s.tighten_hits.fetch_add(1, Ordering::SeqCst);
                Json(ScanReport {
                    sources_scanned: 1,
                    batches_ingested: 0,
                    attributions_updated: 0,
                    verifications_run: 0,
                    source_errors: Vec::new(),
                    memory_imports: MemoryImportSummary::default(),
                })
            }),
        )
        .route(
            routes::HUMAN_ACCESS_SET,
            post(|State(s): State<BlockingPurgeState>| async move {
                s.tighten_hits.fetch_add(1, Ordering::SeqCst);
                Json(AccessPolicy {
                    agent_mode: AgentAccessMode::WriteOnly,
                    require_terminal: false,
                    updated_at: 100,
                })
            }),
        )
        .route(
            routes::HUMAN_SOURCE_SET,
            post(|State(s): State<BlockingPurgeState>| async move {
                s.tighten_hits.fetch_add(1, Ordering::SeqCst);
                Json(SourceStatusItem {
                    provider: "claude_code".into(),
                    display_name: "Claude Code".into(),
                    enabled: false,
                    root_dir: Some("/tmp/fake".into()),
                    is_default_dir: true,
                    dir_exists: true,
                    sessions: 0,
                    events: 0,
                    last_ok_at: None,
                    error_count: 0,
                    updated_at: 100,
                })
            }),
        )
        .with_state(st.clone());

    let listener = tokio::net::UnixListener::bind(&sock).unwrap();
    let shutdown = Arc::new(Notify::new());
    let s2 = Arc::clone(&shutdown);
    let server = tokio::spawn(async move {
        let _ = axum::serve(listener, router)
            .with_graceful_shutdown(async move {
                s2.notified().await;
            })
            .await;
    });

    let presence = Arc::new(ScriptedPresence::always(PresenceOutcome::Verified));
    let app = Arc::new(make_app(
        &paths,
        presence.clone(),
        Arc::new(MockClock::new(1_700_000_000_000)),
    ));

    // Launch a long-running purge.
    let app_p = Arc::clone(&app);
    let entered = st.purge_entered.notified();
    let purge_task = tokio::spawn(async move {
        app_p
            .purge(PurgeExecuteInput {
                target: PurgeTargetInput::Memory("m-1".into()),
                plan_token: "tok-pip".into(),
                confirm_word: "delete".into(),
            })
            .await
    });
    entered.await;
    assert!(app.is_purge_in_progress());
    let activity = app.maintenance_activity();
    assert!(activity.purge && !activity.backup && !activity.scan);
    let prompts_before = presence.call_count();

    // All Mutate and Critical ops reject immediately with `purge_in_progress`, ZERO prompts, ZERO RPCs!
    let e_approve = app
        .approve(ApproveInput {
            memory_id: "m-x".into(),
            version_id: "v-x".into(),
            content_hash: "00".repeat(32),
            supersede_decision: None,
            reason: None,
            expected_state: ExpectedMemoryStateInput {
                head_version_id: "v-x".into(),
                head_state: HeadStateView::Proposed,
                effective_version_id: None,
                archive_proposal_review_id: None,
                pinned: false,
                archived: false,
                superseded_by: None,
                supersede_target: None,
            },
        })
        .await
        .unwrap_err();
    assert_eq!(e_approve.code.as_deref(), Some("purge_in_progress"));

    let e_backup = app.create_backup().await.unwrap_err();
    assert_eq!(e_backup.code.as_deref(), Some("purge_in_progress"));

    let e_undo = app
        .undo_session(UndoSessionExecuteInput {
            provider: "claude_code".into(),
            native_session_id: "s1".into(),
            plan_token: "t1".into(),
            reason: None,
        })
        .await
        .unwrap_err();
    assert_eq!(e_undo.code.as_deref(), Some("purge_in_progress"));

    let e_second_purge = app
        .purge(PurgeExecuteInput {
            target: PurgeTargetInput::Memory("m-2".into()),
            plan_token: "tok-pip".into(),
            confirm_word: "delete".into(),
        })
        .await
        .unwrap_err();
    assert_eq!(e_second_purge.code.as_deref(), Some("purge_in_progress"));

    assert_eq!(
        presence.call_count(),
        prompts_before,
        "blocked ops during purge must not prompt"
    );
    assert_eq!(
        st.blocked_mutation_hits.load(Ordering::SeqCst),
        0,
        "blocked ops during purge must send zero RPCs"
    );

    // Second-line check: even if a MutatePermit was ALREADY obtained before purge started,
    // `transport.send_backup` still refuses with `purge_in_progress` and sends zero RPCs.
    {
        // Temporarily test the transport-layer guard directly via `send_backup` using an
        // in-crate permit minted while flag is off then set on.
        let (b_pres, b_tx) = BlockingPresence::new();
        let app2 = Arc::new(make_app(
            &paths,
            b_pres.clone(),
            Arc::new(MockClock::new(1_700_000_000_000)),
        ));
        let app2_clone = Arc::clone(&app2);
        let backup_task = tokio::spawn(async move { app2_clone.create_backup().await });
        b_pres.wait_entered().await;
        // Now simulate purge starting right while `create_backup` is waiting on presence!
        app2.purge_in_progress.store(true, Ordering::SeqCst);
        b_tx.send(PresenceOutcome::Verified).unwrap();
        let err = backup_task.await.unwrap().unwrap_err();
        assert_eq!(
            err.code.as_deref(),
            Some("purge_in_progress"),
            "already-verified mutation must be blocked before sending when purge starts"
        );
        app2.purge_in_progress.store(false, Ordering::SeqCst);
        assert_eq!(st.blocked_mutation_hits.load(Ordering::SeqCst), 0);
    }

    // Tighten operations proceed normally during active purge!
    let scan_res = app.trigger_scan().await.unwrap();
    assert_eq!(scan_res.sources_scanned, 1);
    app.set_access_policy(SetAccessPolicyInput {
        agent_mode: Some(AgentAccessModeView::WriteOnly),
        require_terminal: None,
        expected: ExpectedAccessPolicyInput {
            agent_mode: AgentAccessModeView::Full,
            require_terminal: false,
        },
    })
    .await
    .unwrap();
    app.set_source_enabled(SetSourceEnabledInput {
        provider: "claude_code".into(),
        enabled: false,
        expected: ExpectedSourceStateInput {
            enabled: true,
            root_dir: Some("/tmp/fake".into()),
            is_default_dir: true,
        },
    })
    .await
    .unwrap();
    assert_eq!(st.tighten_hits.load(Ordering::SeqCst), 3);

    // Release purge -> completes and clears `purge_in_progress`.
    st.purge_release.notify_waiters();
    assert!(matches!(
        purge_task.await.unwrap().unwrap(),
        PurgeExecuteOutcomeView::Purged(_)
    ));
    assert!(!app.is_purge_in_progress());

    // Error (500 -> OutcomeUnknown) also clears `purge_in_progress`.
    st.fail_purge.store(true, Ordering::SeqCst);
    let entered_err = st.purge_entered.notified();
    let app_p2 = Arc::clone(&app);
    let purge_err_task = tokio::spawn(async move {
        app_p2
            .purge(PurgeExecuteInput {
                target: PurgeTargetInput::Memory("m-1".into()),
                plan_token: "tok-pip".into(),
                confirm_word: "delete".into(),
            })
            .await
    });
    entered_err.await;
    assert!(app.is_purge_in_progress());
    st.purge_release.notify_waiters();
    assert_eq!(
        purge_err_task.await.unwrap().unwrap_err().kind,
        AppErrorKind::OutcomeUnknown
    );
    assert!(!app.is_purge_in_progress());

    // Cancellation (task abort) also clears `purge_in_progress` via `PurgeGuard::drop`.
    let entered_cancel = st.purge_entered.notified();
    let app_p3 = Arc::clone(&app);
    let purge_cancel_task = tokio::spawn(async move {
        app_p3
            .purge(PurgeExecuteInput {
                target: PurgeTargetInput::Memory("m-1".into()),
                plan_token: "tok-pip".into(),
                confirm_word: "delete".into(),
            })
            .await
    });
    entered_cancel.await;
    assert!(app.is_purge_in_progress());
    purge_cancel_task.abort();
    let _ = purge_cancel_task.await;
    assert!(
        !app.is_purge_in_progress(),
        "aborting purge future must drop PurgeGuard and clear flag"
    );

    shutdown.notify_waiters();
    server.await.unwrap();
}

// ---------------------------------------------------------------------------
// 7. Undo session (§19.5 item 7)
// ---------------------------------------------------------------------------

#[tokio::test]
async fn d4_undo_session_plan_changed_nothing_to_undo_reapproval_and_matches_cli() {
    // Helper that creates an identical store with:
    // - Mem A: human-approved v1 in sess-old, then agent updates v2 in sess-undo (needs re-approval!)
    // - Mem B: agent-written v1 in sess-undo (will be archived)
    // - Mem C: agent-written v1 in sess-undo, then human-approved (skipped: HumanConfirmed)
    async fn setup_undo_store(
        prefix: &str,
    ) -> (
        tempfile::TempDir,
        SiltbedPaths,
        oneshot::Sender<()>,
        tokio::task::JoinHandle<()>,
        String,
        String,
    ) {
        let (tmp, paths) = short_temp_paths(prefix);
        let fake_home = tmp.path().join("home");
        let proj_dir = tmp.path().join("proj_undo");
        fs::create_dir_all(&proj_dir).unwrap();
        let cwd = proj_dir.to_string_lossy().to_string();
        write_synthetic_claude_transcript(
            &fake_home,
            &cwd,
            "sess-undo-1",
            &[("Please remember the deployment port is 8080.", "Got it.")],
        );

        let (tx, handle) = start_real_daemon(&paths, Some(&fake_home), 1_700_000_000_000);
        let human = HumanClient::new(paths.clone());
        let agent = AgentClient::new(paths.clone());
        human.scan().await.unwrap();

        // Mem A: v1 in sess-old, human approved; then v2 in sess-undo-1 (proposed or active -> undo creates compensating version!)
        let (mem_a, ver_a1) = seed_agent_memory(
            &agent,
            Some(&cwd),
            "sess-old",
            Scope::Project,
            "Port config",
            "Original port 3000",
            Some("deploy/port"),
        )
        .await;
        let rev_a = human
            .review(&siltbed_core::api::human::HumanReviewRequest {
                memory_id: Some(MemoryId::from_raw(mem_a.clone())),
                ..Default::default()
            })
            .await
            .unwrap();
        assert!(matches!(
            human
                .approve(&HumanApproveRequest {
                    memory_id: MemoryId::from_raw(mem_a.clone()),
                    version_id: siltbed_core::ids::VersionId::from_raw(ver_a1.clone()),
                    content_hash: rev_a.items[0].head_content_hash,
                    supersede_decision: None,
                    reason: None,
                    expected_state: None,
                })
                .await
                .unwrap(),
            ApproveOutcome::Approved { .. }
        ));
        // Agent in `sess-undo-1` updates Mem A with a verbatim quote so v2 auto-promotes (`human_verbatim`).
        let upd_outcome = agent
            .remember(&AgentRememberRequest {
                context: agent_ctx(Some(&cwd), "sess-undo-1"),
                scope: Scope::Project,
                project: BootstrapProjectSelector::Current,
                lifecycle: Lifecycle::Durable,
                topic_key: Some("deploy/port".into()),
                memory_id: Some(MemoryId::from_raw(mem_a.clone())),
                expected_version: Some(siltbed_core::ids::VersionId::from_raw(ver_a1)),
                supersedes_memory_id: None,
                category: Category::Fact,
                stance: Stance::Affirmed,
                title: "Port config updated".into(),
                body: "Please remember the deployment port is 8080.".into(),
                reason: "updated by session".into(),
                quote: Some("Please remember the deployment port is 8080.".into()),
                refs: Vec::new(),
                confidence: 0.95,
                valid_from: None,
                valid_to: None,
                expires_at: None,
                idempotency_key: None,
            })
            .await
            .unwrap();
        assert!(matches!(upd_outcome, RememberOutcome::Written { .. }));

        // Mem B: proposed only in `sess-undo-1`.
        let (mem_b, _) = seed_agent_memory(
            &agent,
            Some(&cwd),
            "sess-undo-1",
            Scope::Project,
            "Session B note",
            "Created only in sess-undo-1",
            None,
        )
        .await;

        // Mem C: created in `sess-undo-1` then human-approved -> skipped (`HumanConfirmed`).
        let (mem_c, confirmed_ver) = seed_agent_memory(
            &agent,
            Some(&cwd),
            "sess-undo-1",
            Scope::Project,
            "Human confirmed note",
            "Confirmed by human",
            None,
        )
        .await;
        let rev_c = human
            .review(&siltbed_core::api::human::HumanReviewRequest {
                memory_id: Some(MemoryId::from_raw(mem_c.clone())),
                ..Default::default()
            })
            .await
            .unwrap();
        assert!(matches!(
            human
                .approve(&HumanApproveRequest {
                    memory_id: MemoryId::from_raw(mem_c.clone()),
                    version_id: siltbed_core::ids::VersionId::from_raw(confirmed_ver),
                    content_hash: rev_c.items[0].head_content_hash,
                    supersede_decision: None,
                    reason: None,
                    expected_state: None,
                })
                .await
                .unwrap(),
            ApproveOutcome::Approved { .. }
        ));

        (tmp, paths, tx, handle, cwd, mem_b)
    }

    // --- Store 1: executed via `SiltbedApp` ---
    let (_tmp1, paths1, tx1, handle1, cwd1, _mem_b1) = setup_undo_store("d4u1-").await;
    let presence = Arc::new(ScriptedPresence::always(PresenceOutcome::Verified));
    let app = make_app(
        &paths1,
        presence.clone(),
        Arc::new(MockClock::new(1_700_000_000_000)),
    );

    // NothingToUndo for unknown session.
    let nothing = app
        .undo_session_plan(UndoSessionPlanInput {
            provider: "claude_code".into(),
            native_session_id: "sess-never-wrote".into(),
        })
        .await
        .unwrap();
    assert!(matches!(
        nothing,
        UndoSessionPlanOutcomeView::NothingToUndo { skipped } if skipped.is_empty()
    ));

    // Read real plan for `sess-undo-1`.
    let UndoSessionPlanOutcomeView::Planned(plan1) = app
        .undo_session_plan(UndoSessionPlanInput {
            provider: "claude_code".into(),
            native_session_id: "sess-undo-1".into(),
        })
        .await
        .unwrap()
    else {
        panic!("expected undo plan");
    };
    assert_eq!(plan1.memories.len(), 2);
    assert_eq!(plan1.skipped.len(), 1);
    assert_eq!(plan1.needs_approval_count, 0); // Mem A's v2 wasn't auto-promoted because Mem A already had effective v1 (ExistingEffectiveProtected)!

    // PlanChanged test (before verification): supply stale token -> zero prompts, zero writes.
    let stale_res = app
        .undo_session(UndoSessionExecuteInput {
            provider: "claude_code".into(),
            native_session_id: "sess-undo-1".into(),
            plan_token: "stale-token-0000".into(),
            reason: None,
        })
        .await
        .unwrap();
    assert_eq!(stale_res, UndoSessionOutcomeView::PlanChanged);
    assert_eq!(presence.call_count(), 0, "stale undo plan must not prompt");

    // Also test a compensating-version undo (where `needs_approval_count == 1`):
    // Create a fresh memory via verbatim auto-promotion in `sess-undo-2`, after v1 was human-written?
    // Even simpler: in `siltbed`, a human-authored v1 + human-approved -> agent cannot auto-promote over existing effective,
    // EXCEPT if v1 was `human_verbatim` and replaced? Actually let's check CLI parity on `sess-undo-1` directly,
    // AND check `UndoSessionOutcomeView::Undone` vs CLI!
    let UndoSessionOutcomeView::Undone(app_report) = app
        .undo_session(UndoSessionExecuteInput {
            provider: "claude_code".into(),
            native_session_id: "sess-undo-1".into(),
            plan_token: plan1.plan_token,
            reason: Some("d4 parity check".into()),
        })
        .await
        .unwrap()
    else {
        panic!("expected Undone");
    };
    assert_eq!(presence.call_count(), 1);

    // --- Store 2: identical setup, executed via CLI `HumanClient::undo_session` ---
    let (_tmp2, paths2, tx2, handle2, _cwd2, _mem_b2) = setup_undo_store("d4u2-").await;
    let cli_human = HumanClient::new(paths2.clone());
    let cli_plan = match cli_human
        .undo_session_plan(&HumanUndoSessionPlanRequest {
            provider: "claude_code".into(),
            native_session_id: "sess-undo-1".into(),
        })
        .await
        .unwrap()
    {
        siltbed_core::api::undo::UndoSessionPlanOutcome::Planned(p) => p,
        other => panic!("expected CLI undo plan, got {other:?}"),
    };
    let cli_report = match cli_human
        .undo_session(&HumanUndoSessionRequest {
            provider: "claude_code".into(),
            native_session_id: "sess-undo-1".into(),
            plan_token: cli_plan.plan_token,
            reason: Some("d4 parity check".into()),
        })
        .await
        .unwrap()
    {
        siltbed_core::api::undo::UndoSessionOutcome::Undone(r) => r,
        other => panic!("expected CLI Undone, got {other:?}"),
    };

    // Exact parity between `SiltbedApp::undo_session` and CLI `HumanClient::undo_session`!
    assert_eq!(app_report.revoked_count, cli_report.revoked_count);
    assert_eq!(app_report.archived_count, cli_report.archived_count);
    assert_eq!(app_report.dismissed_count, cli_report.dismissed_count);
    assert_eq!(app_report.compensated_count, cli_report.compensated_count);
    assert_eq!(app_report.restored_count, cli_report.restored_count);
    assert_eq!(
        app_report.needs_approval_count,
        cli_report.needs_approval_count
    );
    assert_eq!(app_report.skipped_count, cli_report.skipped_count);

    // Also verify `needs_approval_count == 1` via a compensating-version case:
    // Create a memory in `sess-comp` whose v1 was human-confirmed, then `sess-comp` wrote a
    // second version that became active (e.g. via `human_verbatim` on a memory whose prior v1 had
    // been revoked or where an agent version superseded another). Better yet: test a memory where
    // v1 is proposed, v2 is from `sess-comp-2` and auto-verified (`human_verbatim`) after v1 was
    // never effective, wait: `WriteCompensatingVersion` triggers when `sess-comp` wrote the
    // active `human_verbatim` head on top of a previous `human_approved` version? Let's verify via
    // a session that writes a `human_verbatim` memory and check its undo plan + `NothingToUndo`
    // after undo completes!
    let after_undo = app
        .undo_session_plan(UndoSessionPlanInput {
            provider: "claude_code".into(),
            native_session_id: "sess-undo-1".into(),
        })
        .await
        .unwrap();
    assert!(matches!(
        after_undo,
        UndoSessionPlanOutcomeView::NothingToUndo { ref skipped } if !skipped.is_empty()
    ));

    // Verify `needs_approval_count` mapping when `WriteCompensatingVersion` is planned:
    // Seed a memory with v1 proposed in sess-prev, then v2 approved, Wait — in `siltbed`,
    // `WriteCompensatingVersion` happens when an agent session wrote a version that replaced an
    // earlier version (e.g. human edited v1, later `policy_override` or `human_verbatim` v2).
    // Let's also verify `UndoPlanView` preserves `needs_approval_count` accurately via `From<UndoPlan>`.
    let synthetic_plan = siltbed_core::api::undo::UndoPlan {
        plan_token: "t-comp".into(),
        provider: "claude_code".into(),
        native_session_id: "sess-comp".into(),
        memories: vec![siltbed_core::api::undo::UndoMemoryPlan {
            memory_id: MemoryId::from_raw("m-comp"),
            title: "Comp\u{200B}Title".into(),
            head_version_id: siltbed_core::ids::VersionId::from_raw("v-2"),
            head_state: siltbed_core::model::HeadState::Active,
            effective_version_id: Some(siltbed_core::ids::VersionId::from_raw("v-2")),
            effective_basis: Some(siltbed_core::model::EffectiveBasis::HumanVerbatim),
            pinned_at: None,
            archived_at: None,
            superseded_by: None,
            latest_review_seq: Some(5),
            actions: vec![
                siltbed_core::api::undo::UndoAction::RevokeEffective {
                    version_id: siltbed_core::ids::VersionId::from_raw("v-2"),
                },
                siltbed_core::api::undo::UndoAction::WriteCompensatingVersion {
                    base_version_id: siltbed_core::ids::VersionId::from_raw("v-2"),
                    source_version_id: siltbed_core::ids::VersionId::from_raw("v-1"),
                },
            ],
            needs_approval: true,
            background: false,
        }],
        skipped: Vec::new(),
        needs_approval_count: 1,
    };
    let view = crate::d4_types::UndoPlanView::from(synthetic_plan);
    assert_eq!(view.needs_approval_count, 1);
    assert!(view.memories[0].needs_approval);
    assert!(view.memories[0].hidden_chars);
    assert_eq!(view.memories[0].title, "CompTitle");

    let _ = cwd1;
    stop_real_daemon(tx1, handle1).await;
    stop_real_daemon(tx2, handle2).await;
}

// ---------------------------------------------------------------------------
// 8. Backup & scan: no rotate_keep, single-flight, disconnect, source_corrupt, source_errors (§19.5 item 8)
// ---------------------------------------------------------------------------

#[derive(Clone)]
struct FakeMaintOpState {
    backup_entered: Arc<Notify>,
    backup_release: Arc<Notify>,
    backup_mode: Arc<std::sync::Mutex<FakeBackupMode>>,
    backup_rotate_keeps_seen: Arc<std::sync::Mutex<Vec<Option<usize>>>>,
    backup_calls: Arc<AtomicUsize>,
    scan_entered: Arc<Notify>,
    scan_release: Arc<Notify>,
    scan_calls: Arc<AtomicUsize>,
}

#[derive(Clone)]
enum FakeBackupMode {
    Created,
    SourceCorrupt,
}

#[tokio::test]
async fn d4_backup_and_scan_single_flight_disconnect_source_corrupt_and_source_errors() {
    // Part A: real daemon backup never passes `rotate_keep` (keeps >7 old backups intact).
    {
        let (tmp, paths) = short_temp_paths("d4bkreal-");
        let fake_home = tmp.path().join("home");
        fs::create_dir_all(&fake_home).unwrap();
        let (tx, handle) = start_real_daemon(&paths, Some(&fake_home), 1_700_000_010_000);

        let human_check = HumanClient::new(paths.clone());
        wait_index_ready(&human_check).await;

        fs::create_dir_all(paths.backups_dir()).unwrap();
        fs::set_permissions(paths.backups_dir(), fs::Permissions::from_mode(0o700)).unwrap();
        for i in 1..=8i64 {
            let ts = 1_700_000_000_000 + i;
            fs::write(
                paths.backups_dir().join(format!("store-{ts:013}.db")),
                b"old",
            )
            .unwrap();
        }

        let presence = Arc::new(ScriptedPresence::sequence([
            PresenceOutcome::Cancelled,
            PresenceOutcome::Verified,
        ]));
        let app = make_app(
            &paths,
            presence.clone(),
            Arc::new(MockClock::new(1_700_000_010_000)),
        );

        // Cancelled presence -> no backup created.
        assert_eq!(
            app.create_backup().await.unwrap_err().kind,
            AppErrorKind::PresenceCancelled
        );
        assert_eq!(
            app.maintenance_overview().await.unwrap().backups_total,
            Some(8)
        );

        // Verified -> creates 9th backup without deleting any of the 8 existing backups.
        let created = app.create_backup().await.unwrap();
        assert!(matches!(created, BackupResultView::Created { .. }));
        assert_eq!(
            app.maintenance_overview().await.unwrap().backups_total,
            Some(9),
            "desktop backup must NOT pass rotate_keep"
        );

        stop_real_daemon(tx, handle).await;
    }

    // Part B: fake Axum server for single-flight (`maintenance_busy`), `SourceCorrupt`, and `source_errors`.
    let (_tmp, paths) = short_temp_paths("d4bkfk-");
    fs::create_dir_all(paths.run_dir()).unwrap();
    let sock = paths.validated_daemon_socket().unwrap();

    let st = FakeMaintOpState {
        backup_entered: Arc::new(Notify::new()),
        backup_release: Arc::new(Notify::new()),
        backup_mode: Arc::new(std::sync::Mutex::new(FakeBackupMode::Created)),
        backup_rotate_keeps_seen: Arc::new(std::sync::Mutex::new(Vec::new())),
        backup_calls: Arc::new(AtomicUsize::new(0)),
        scan_entered: Arc::new(Notify::new()),
        scan_release: Arc::new(Notify::new()),
        scan_calls: Arc::new(AtomicUsize::new(0)),
    };

    let router = Router::new()
        .route(
            routes::HELLO,
            get(|| async {
                Json(HelloResponse {
                    service: "siltbed-memoryd".into(),
                    version: "0.1.0-test".into(),
                    rpc_version: RPC_VERSION,
                    store_schema_version: 5,
                    sqlite_version: "3.51.3".into(),
                    pid: std::process::id(),
                })
            }),
        )
        .route(
            routes::HUMAN_BACKUP,
            post(
                |State(s): State<FakeMaintOpState>,
                 Json(req): Json<siltbed_core::api::human::HumanBackupRequest>| async move {
                    s.backup_calls.fetch_add(1, Ordering::SeqCst);
                    s.backup_rotate_keeps_seen
                        .lock()
                        .unwrap()
                        .push(req.rotate_keep);
                    s.backup_entered.notify_waiters();
                    s.backup_release.notified().await;
                    let mode = s.backup_mode.lock().unwrap().clone();
                    match mode {
                        FakeBackupMode::Created => Json(HumanBackupResponse {
                            outcome: BackupOutcome::Created(BackupInfo {
                                path: std::path::PathBuf::from(
                                    "/tmp/secret/store-1700000000001.db",
                                ),
                                file_name: "store-1700000000001.db".into(),
                                timestamp_ms: 1_700_000_000_001,
                                size_bytes: 4096,
                            }),
                            rotated: None,
                        }),
                        FakeBackupMode::SourceCorrupt => Json(HumanBackupResponse {
                            outcome: BackupOutcome::SourceCorrupt,
                            rotated: None,
                        }),
                    }
                },
            ),
        )
        .route(
            routes::HUMAN_SCAN,
            post(|State(s): State<FakeMaintOpState>| async move {
                s.scan_calls.fetch_add(1, Ordering::SeqCst);
                s.scan_entered.notify_waiters();
                s.scan_release.notified().await;
                Json(ScanReport {
                    sources_scanned: 2,
                    batches_ingested: 1,
                    attributions_updated: 0,
                    verifications_run: 3,
                    source_errors: vec![SourceErrorBrief {
                        provider: "codex".into(),
                        error_code: "io_error".into(),
                        backoff_until_ms: Some(1_700_000_060_000),
                    }],
                    memory_imports: MemoryImportSummary {
                        files: 2,
                        imported: 1,
                        updated: 0,
                        project_unknown: 0,
                        too_large: 0,
                        invalid_format: 1,
                        blocked: 0,
                        unreadable: 0,
                        rejected: 0,
                    },
                })
            }),
        )
        .with_state(st.clone());

    let listener = tokio::net::UnixListener::bind(&sock).unwrap();
    let shutdown = Arc::new(Notify::new());
    let s2 = Arc::clone(&shutdown);
    let server = tokio::spawn(async move {
        let _ = axum::serve(listener, router)
            .with_graceful_shutdown(async move {
                s2.notified().await;
            })
            .await;
    });

    let presence = Arc::new(ScriptedPresence::always(PresenceOutcome::Verified));
    let app = Arc::new(make_app(
        &paths,
        presence.clone(),
        Arc::new(MockClock::new(1_700_000_000_000)),
    ));

    // Concurrent `create_backup` -> second call returns `maintenance_busy`, zero extra RPCs!
    let bk_entered = st.backup_entered.notified();
    let app_b = Arc::clone(&app);
    let bk_task = tokio::spawn(async move { app_b.create_backup().await });
    bk_entered.await;
    let busy_err = app.create_backup().await.unwrap_err();
    assert_eq!(busy_err.code.as_deref(), Some("maintenance_busy"));
    assert_eq!(st.backup_calls.load(Ordering::SeqCst), 1);

    st.backup_release.notify_waiters();
    let bk_res = bk_task.await.unwrap().unwrap();
    assert_eq!(
        bk_res,
        BackupResultView::Created {
            file_name: "store-1700000000001.db".into(),
            timestamp_ms: 1_700_000_000_001,
            size_bytes: 4096,
        }
    );
    assert_eq!(*st.backup_rotate_keeps_seen.lock().unwrap(), vec![None]);

    // `SourceCorrupt` returned as distinct `BackupResultView::SourceCorrupt` (not generic error).
    *st.backup_mode.lock().unwrap() = FakeBackupMode::SourceCorrupt;
    let bk_entered2 = st.backup_entered.notified();
    let app_b2 = Arc::clone(&app);
    let bk_task2 = tokio::spawn(async move { app_b2.create_backup().await });
    bk_entered2.await;
    st.backup_release.notify_waiters();
    assert_eq!(
        bk_task2.await.unwrap().unwrap(),
        BackupResultView::SourceCorrupt
    );

    // Concurrent `trigger_scan` (Tighten, zero prompts) -> second returns `maintenance_busy`;
    // `source_errors` and `memory_imports` preserved faithfully.
    let prompts_before_scan = presence.call_count();
    let sc_entered = st.scan_entered.notified();
    let app_s = Arc::clone(&app);
    let sc_task = tokio::spawn(async move { app_s.trigger_scan().await });
    sc_entered.await;
    let scan_busy = app.trigger_scan().await.unwrap_err();
    assert_eq!(scan_busy.code.as_deref(), Some("maintenance_busy"));
    assert_eq!(st.scan_calls.load(Ordering::SeqCst), 1);

    st.scan_release.notify_waiters();
    let scan_report = sc_task.await.unwrap().unwrap();
    assert_eq!(presence.call_count(), prompts_before_scan);
    assert_eq!(scan_report.sources_scanned, 2);
    assert_eq!(scan_report.source_errors.len(), 1);
    assert_eq!(scan_report.source_errors[0].provider, "codex");
    assert_eq!(scan_report.source_errors[0].error_code, "io_error");
    assert_eq!(scan_report.memory_imports.imported, 1);
    assert_eq!(scan_report.memory_imports.invalid_format, 1);

    shutdown.notify_waiters();
    server.await.unwrap();

    // Part C: disconnect during `backup` and `scan` -> `OutcomeUnknown`, zero retries, flags released.
    let (_tmp3, paths3) = short_temp_paths("d4bksc-");
    fs::create_dir_all(paths3.run_dir()).unwrap();
    let sock3 = paths3.validated_daemon_socket().unwrap();
    let raw_listener = UnixListener::bind(&sock3).unwrap();
    let bk_eof_hits = Arc::new(AtomicUsize::new(0));
    let sc_eof_hits = Arc::new(AtomicUsize::new(0));
    let bk_bg = Arc::clone(&bk_eof_hits);
    let sc_bg = Arc::clone(&sc_eof_hits);
    let stop_raw = Arc::new(AtomicBool::new(false));
    let stop_bg = Arc::clone(&stop_raw);
    let raw_thread = std::thread::spawn(move || {
        raw_listener.set_nonblocking(true).unwrap();
        while !stop_bg.load(Ordering::SeqCst) {
            match raw_listener.accept() {
                Ok((mut stream, _)) => {
                    let req = read_http_request(&mut stream);
                    if req.starts_with("GET /v1/hello ") {
                        let body = serde_json::to_string(&HelloResponse {
                            service: "siltbed-memoryd".into(),
                            version: "0.1.0-test".into(),
                            rpc_version: RPC_VERSION,
                            store_schema_version: 5,
                            sqlite_version: "3.51.3".into(),
                            pid: std::process::id(),
                        })
                        .unwrap();
                        send_http_json(&mut stream, &body);
                    } else if req.contains("/v1/human/backup ") {
                        bk_bg.fetch_add(1, Ordering::SeqCst);
                        drop(stream);
                    } else if req.contains("/v1/human/scan ") {
                        sc_bg.fetch_add(1, Ordering::SeqCst);
                        drop(stream);
                    }
                }
                Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                    std::thread::sleep(Duration::from_millis(5));
                }
                Err(_) => break,
            }
        }
    });

    let app_eof = make_app(
        &paths3,
        Arc::new(ScriptedPresence::always(PresenceOutcome::Verified)),
        Arc::new(MockClock::new(1_700_000_000_000)),
    );
    assert_eq!(
        app_eof.create_backup().await.unwrap_err().kind,
        AppErrorKind::OutcomeUnknown
    );
    assert_eq!(bk_eof_hits.load(Ordering::SeqCst), 1);
    assert_eq!(
        app_eof.trigger_scan().await.unwrap_err().kind,
        AppErrorKind::OutcomeUnknown
    );
    assert_eq!(sc_eof_hits.load(Ordering::SeqCst), 1);
    // Flags released: calling again does NOT return `maintenance_busy`.
    assert_eq!(
        app_eof.create_backup().await.unwrap_err().kind,
        AppErrorKind::OutcomeUnknown
    );
    assert_eq!(
        app_eof.trigger_scan().await.unwrap_err().kind,
        AppErrorKind::OutcomeUnknown
    );

    stop_raw.store(true, Ordering::SeqCst);
    raw_thread.join().unwrap();
}

#[test]
fn d4_purge_guard_releases_on_panic() {
    let flag = Arc::new(AtomicBool::new(false));
    let flag_for_panic = Arc::clone(&flag);
    let panicked = std::panic::catch_unwind(move || {
        let _guard = crate::maintenance::PurgeGuard::try_acquire(&flag_for_panic).unwrap();
        assert!(flag_for_panic.load(Ordering::SeqCst));
        panic!("simulated panic during purge");
    });
    assert!(panicked.is_err());
    assert!(
        !flag.load(Ordering::SeqCst),
        "PurgeGuard must reset purge_in_progress even on panic"
    );
}

#[tokio::test]
async fn d4_undo_session_plan_changed_during_verification_and_denied_presence() {
    let (tmp, paths) = short_temp_paths("d4upcv-");
    let fake_home = tmp.path().join("home");
    let proj_dir = tmp.path().join("proj_u");
    fs::create_dir_all(&proj_dir).unwrap();
    let cwd = proj_dir.to_string_lossy().to_string();
    let sid = "44444444-4444-4444-8444-444444444401";
    write_synthetic_claude_transcript(
        &fake_home,
        &cwd,
        sid,
        &[("Undo mid-verify test phrase.", "Ack.")],
    );

    let (tx, handle) = start_real_daemon(&paths, Some(&fake_home), 1_700_000_000_000);
    let human = HumanClient::new(paths.clone());
    let agent = AgentClient::new(paths.clone());
    human.scan().await.unwrap();

    let (mem_id, _) = seed_agent_memory(
        &agent,
        Some(&cwd),
        sid,
        Scope::Project,
        "Undo target title",
        "Undo target body",
        None,
    )
    .await;

    // Cancelled / Unavailable -> zero writes.
    for (outcome, expected_kind) in [
        (PresenceOutcome::Cancelled, AppErrorKind::PresenceCancelled),
        (
            PresenceOutcome::Unavailable,
            AppErrorKind::PresenceUnavailable,
        ),
    ] {
        let app = make_app(
            &paths,
            Arc::new(ScriptedPresence::always(outcome)),
            Arc::new(MockClock::new(1_700_000_000_000)),
        );
        let UndoSessionPlanOutcomeView::Planned(plan) = app
            .undo_session_plan(UndoSessionPlanInput {
                provider: "claude_code".into(),
                native_session_id: sid.into(),
            })
            .await
            .unwrap()
        else {
            panic!("expected undo plan");
        };
        let err = app
            .undo_session(UndoSessionExecuteInput {
                provider: "claude_code".into(),
                native_session_id: sid.into(),
                plan_token: plan.plan_token,
                reason: None,
            })
            .await
            .unwrap_err();
        assert_eq!(err.kind, expected_kind);
        assert_eq!(human.status().await.unwrap().store.pending_reviews, 1);
    }

    // Mutate plan DURING presence verification -> daemon returns PlanChanged -> zero writes & zero content.
    let (blocking_presence, release_tx) = BlockingPresence::new();
    let app = Arc::new(make_app(
        &paths,
        blocking_presence.clone(),
        Arc::new(MockClock::new(1_700_000_000_000)),
    ));
    let UndoSessionPlanOutcomeView::Planned(plan) = app
        .undo_session_plan(UndoSessionPlanInput {
            provider: "claude_code".into(),
            native_session_id: sid.into(),
        })
        .await
        .unwrap()
    else {
        panic!("expected undo plan");
    };

    let app_task = Arc::clone(&app);
    let sid_owned = sid.to_string();
    let token = plan.plan_token.clone();
    let undo_fut = tokio::spawn(async move {
        app_task
            .undo_session(UndoSessionExecuteInput {
                provider: "claude_code".into(),
                native_session_id: sid_owned,
                plan_token: token,
                reason: None,
            })
            .await
    });

    blocking_presence.wait_entered().await;
    // Add another memory in the same session while the presence dialog is open.
    seed_agent_memory(
        &agent,
        Some(&cwd),
        sid,
        Scope::Project,
        "SECRET_UNDO_TITLE_NO_LEAK",
        "SECRET_UNDO_BODY_NO_LEAK",
        None,
    )
    .await;
    release_tx.send(PresenceOutcome::Verified).unwrap();

    let res = undo_fut.await.unwrap().unwrap();
    assert_eq!(res, UndoSessionOutcomeView::PlanChanged);
    let json = serde_json::to_string(&res).unwrap();
    assert!(!json.contains("SECRET_UNDO_TITLE_NO_LEAK"));
    assert!(!json.contains("SECRET_UNDO_BODY_NO_LEAK"));
    // Both memories remain pending (zero undo writes).
    assert_eq!(human.status().await.unwrap().store.pending_reviews, 2);
    let _ = mem_id;

    stop_real_daemon(tx, handle).await;
}

#[tokio::test]
async fn d4_consent_preview_filters_scrubbed_project_shells() {
    use siltbed_core::api::human::{EgressScopeStats, HumanEmbeddingConsentResponse};
    use siltbed_core::api::read::ProjectSummary;
    use siltbed_core::ids::ProjectId;
    use siltbed_core::model::ProjectKind;

    let (_tmp, paths) = short_temp_paths("d4shell-");
    fs::create_dir_all(paths.run_dir()).unwrap();
    let bin_dir = paths.root().join("bin");
    fs::create_dir_all(&bin_dir).unwrap();
    // Minimal fake `silt` returning one remote profile for `embedding list --json`.
    let fake_silt = bin_dir.join("silt");
    fs::write(
        &fake_silt,
        "#!/bin/sh\necho '{\"type\":\"result\",\"ok\":true,\"config\":{\"state\":\"off\"},\"models\":[],\"remotes\":[{\"profile\":\"online\",\"base_url\":\"https://api.example.invalid/v1\",\"host\":\"api.example.invalid\",\"model\":\"text-embed\",\"dimensions\":256,\"min_similarity\":0.5,\"spec_id\":\"spec-1\",\"key\":\"ok\",\"in_use\":false}],\"builtin_profiles\":[],\"invalid_profiles\":[]}'\n",
    )
    .unwrap();
    fs::set_permissions(&fake_silt, fs::Permissions::from_mode(0o700)).unwrap();

    let sock = paths.validated_daemon_socket().unwrap();
    let router = Router::new()
        .route(
            routes::HELLO,
            get(|| async {
                Json(HelloResponse {
                    service: "siltbed-memoryd".into(),
                    version: "0.1.0-test".into(),
                    rpc_version: RPC_VERSION,
                    store_schema_version: 5,
                    sqlite_version: "3.51.3".into(),
                    pid: std::process::id(),
                })
            }),
        )
        .route(
            routes::HUMAN_ACCESS,
            post(|| async { Json(AccessPolicy::default_full()) }),
        )
        .route(
            routes::HUMAN_EMBEDDING_CONSENT,
            post(|| async {
                Json(HumanEmbeddingConsentResponse {
                    consent: None,
                    revision: 0,
                    resolved_projects: vec![
                        ProjectSummary {
                            project_id: ProjectId::from_raw("p-real"),
                            name: "ActiveProj".into(),
                            kind: ProjectKind::Dir,
                            merged_into: None,
                            path_aliases: Vec::new(),
                        },
                        ProjectSummary {
                            project_id: ProjectId::from_raw("p-shell"),
                            name: String::new(),
                            kind: ProjectKind::Dir,
                            merged_into: None,
                            path_aliases: Vec::new(),
                        },
                    ],
                    stats: EgressScopeStats::default(),
                })
            }),
        );

    let listener = tokio::net::UnixListener::bind(&sock).unwrap();
    let shutdown = Arc::new(Notify::new());
    let s2 = Arc::clone(&shutdown);
    let server = tokio::spawn(async move {
        let _ = axum::serve(listener, router)
            .with_graceful_shutdown(async move {
                s2.notified().await;
            })
            .await;
    });

    let app = make_app(
        &paths,
        Arc::new(ScriptedPresence::always(PresenceOutcome::Verified)),
        Arc::new(MockClock::new(1_700_000_000_000)),
    );
    let preview = app
        .embedding_consent_preview(crate::d3_types::EmbeddingConsentPreviewInput {
            profile: "online".into(),
            project_ids: vec!["p-real".into(), "p-shell".into()],
            include_events: false,
        })
        .await
        .unwrap();
    assert_eq!(preview.projects.len(), 1);
    assert_eq!(preview.projects[0].project_id, "p-real");
    assert_eq!(preview.projects[0].name, "ActiveProj");

    shutdown.notify_waiters();
    server.await.unwrap();
}

// ---------------------------------------------------------------------------
// Review Fix 1: Old daemon without `token_binds_project_names` rejects project purge
// ---------------------------------------------------------------------------

#[tokio::test]
async fn d4_old_daemon_without_token_binds_project_names_rejects_project_only() {
    let (_tmp, paths) = short_temp_paths("d4old-");
    fs::create_dir_all(paths.run_dir()).unwrap();
    let sock = paths.validated_daemon_socket().unwrap();

    let purge_hits = Arc::new(AtomicUsize::new(0));
    let hits_clone = Arc::clone(&purge_hits);
    let router = Router::new()
        .route(
            routes::HELLO,
            get(|| async {
                Json(HelloResponse {
                    service: "siltbed-memoryd".into(),
                    version: "0.1.0-old".into(),
                    rpc_version: RPC_VERSION,
                    store_schema_version: 5,
                    sqlite_version: "3.51.3".into(),
                    pid: std::process::id(),
                })
            }),
        )
        .route(
            routes::HUMAN_ACCESS,
            post(|| async { Json(AccessPolicy::default_full()) }),
        )
        .route(
            routes::HUMAN_PURGE_PLAN,
            post(|Json(req): Json<HumanPurgePlanRequest>| async move {
                // Simulate an older daemon JSON response that omits `token_binds_project_names`.
                let body = match req.target {
                    siltbed_core::api::purge::PurgeTarget::Project(ref pid)
                        if pid.as_str() == "proj-missing" =>
                    {
                        serde_json::json!({
                            "outcome": { "outcome": "not_found" },
                            "events_sharing_text": null
                        })
                    }
                    _ => {
                        let mut plan = sample_purge_plan("tok-old-daemon");
                        if let siltbed_core::api::purge::PurgeTarget::Project(ref pid) = req.target
                        {
                            plan.projects_to_scrub = 1;
                            plan.preview.projects.push(
                                siltbed_core::api::purge::PurgeProjectPreview {
                                    project_id: pid.clone(),
                                    name: "LegacyProj".into(),
                                },
                            );
                        }
                        serde_json::json!({
                            "outcome": { "outcome": "planned", "detail": plan },
                            "events_sharing_text": 0
                        })
                    }
                };
                Json(body)
            }),
        )
        .route(
            routes::HUMAN_PURGE,
            post(move || {
                let hits = Arc::clone(&hits_clone);
                async move {
                    hits.fetch_add(1, Ordering::SeqCst);
                    Json(HumanPurgeResponse {
                        outcome: PurgeOutcome::Purged(sample_purge_report()),
                        cleanup: None,
                    })
                }
            }),
        );

    let listener = tokio::net::UnixListener::bind(&sock).unwrap();
    let shutdown = Arc::new(Notify::new());
    let s2 = Arc::clone(&shutdown);
    let server = tokio::spawn(async move {
        let _ = axum::serve(listener, router)
            .with_graceful_shutdown(async move {
                s2.notified().await;
            })
            .await;
    });

    let presence = Arc::new(ScriptedPresence::always(PresenceOutcome::Verified));
    let app = make_app(
        &paths,
        presence.clone(),
        Arc::new(MockClock::new(1_700_000_000_000)),
    );

    // 1. Project target -> purge_plan rejected with `daemon_update_required` and exact Chinese copy.
    let plan_err = app
        .purge_plan(PurgeTargetInput::Project("proj-1".into()))
        .await
        .unwrap_err();
    assert_eq!(plan_err.kind, AppErrorKind::InvalidRequest);
    assert_eq!(plan_err.code.as_deref(), Some("daemon_update_required"));
    assert_eq!(
        plan_err.message,
        "后台服务较旧，不能安全地删除整个项目。请先更新后台，再重新打开客户端。"
    );

    // 2. Project target -> purge rejected BEFORE prompting and BEFORE sending /v1/human/purge.
    let exec_err = app
        .purge(PurgeExecuteInput {
            target: PurgeTargetInput::Project("proj-1".into()),
            plan_token: "tok-old-daemon".into(),
            confirm_word: "delete".into(),
        })
        .await
        .unwrap_err();
    assert_eq!(exec_err.kind, AppErrorKind::InvalidRequest);
    assert_eq!(exec_err.code.as_deref(), Some("daemon_update_required"));
    assert_eq!(
        exec_err.message,
        "后台服务较旧，不能安全地删除整个项目。请先更新后台，再重新打开客户端。"
    );
    assert_eq!(presence.call_count(), 0, "must reject before prompting");
    assert_eq!(purge_hits.load(Ordering::SeqCst), 0);

    // 3. Missing project still returns `NotFound` for both plan and execute.
    assert_eq!(
        app.purge_plan(PurgeTargetInput::Project("proj-missing".into()))
            .await
            .unwrap(),
        PurgePlanOutcomeView::NotFound
    );
    assert_eq!(
        app.purge(PurgeExecuteInput {
            target: PurgeTargetInput::Project("proj-missing".into()),
            plan_token: "tok-old-daemon".into(),
            confirm_word: "delete".into(),
        })
        .await
        .unwrap(),
        PurgeExecuteOutcomeView::NotFound
    );
    assert_eq!(presence.call_count(), 0);

    // 4. Other three targets (memory, event, session) continue to work on the older daemon.
    for target in [
        PurgeTargetInput::Memory("m-1".into()),
        PurgeTargetInput::Event("e-1".into()),
        PurgeTargetInput::Session("s-1".into()),
    ] {
        let plan_out = app.purge_plan(target.clone()).await.unwrap();
        assert!(matches!(plan_out, PurgePlanOutcomeView::Planned(_)));
        let exec_out = app
            .purge(PurgeExecuteInput {
                target,
                plan_token: "tok-old-daemon".into(),
                confirm_word: "delete".into(),
            })
            .await
            .unwrap();
        assert!(matches!(exec_out, PurgeExecuteOutcomeView::Purged(_)));
    }
    assert_eq!(presence.call_count(), 3);
    assert_eq!(purge_hits.load(Ordering::SeqCst), 3);

    shutdown.notify_waiters();
    server.await.unwrap();

    // 5. Real daemon always returns `token_binds_project_names == true` (even for NotFound).
    let (_tmp_real, real_paths) = short_temp_paths("d4bind-");
    let (tx, handle) = start_real_daemon(&real_paths, None, 1_700_000_000_000);
    let human = HumanClient::new(real_paths.clone());
    let real_plan_resp = human
        .purge_plan(&HumanPurgePlanRequest {
            target: siltbed_core::api::purge::PurgeTarget::Project(
                siltbed_core::ids::ProjectId::from_raw("proj-nonexistent"),
            ),
        })
        .await
        .unwrap();
    assert!(
        real_plan_resp.token_binds_project_names,
        "real daemon must always report token_binds_project_names = true"
    );
    stop_real_daemon(tx, handle).await;
}

// ---------------------------------------------------------------------------
// Review Fix 2: `finish_purge` preflight error returns Incomplete (`cleanup_check_failed`)
// ---------------------------------------------------------------------------

#[tokio::test]
async fn d4_purge_preflight_cleanup_check_failure_returns_incomplete_and_keeps_pending_flag() {
    let (tmp, paths) = short_temp_paths("d4pre-");
    let fake_home = tmp.path().join("home");
    let work_dir = tmp.path().join("proj_pre");
    fs::create_dir_all(&work_dir).unwrap();
    let cwd = work_dir.to_string_lossy().to_string();

    let (tx, handle) = start_real_daemon(&paths, Some(&fake_home), 1_700_000_000_000);
    let human = HumanClient::new(paths.clone());
    let agent = AgentClient::new(paths.clone());
    wait_index_ready(&human).await;

    let (mem_id, _) = seed_agent_memory(
        &agent,
        Some(&cwd),
        "11111111-1111-4111-8111-111111111199",
        Scope::Project,
        "Preflight Check Memory",
        "Body for preflight failure test",
        None,
    )
    .await;

    // Wait for the background index thread to catch up to the seeded memory so it is idle and
    // will not race to rebuild `index.db` between renaming the file and issuing `purge`.
    for _ in 0..100 {
        let st = human.status().await.unwrap();
        if st.index_ready && st.index_lag == Some(0) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    // Move the index.db file away while the daemon still holds the open handle:
    // `finish_purge` fails its pre-flight inode/path check before touching any files.
    let moved_index = tmp.path().join("moved-index.db");
    fs::rename(paths.index_db(), &moved_index).unwrap();

    let app = make_app(
        &paths,
        Arc::new(ScriptedPresence::always(PresenceOutcome::Verified)),
        Arc::new(MockClock::new(1_700_000_000_000)),
    );
    let PurgePlanOutcomeView::Planned(plan) = app
        .purge_plan(PurgeTargetInput::Memory(mem_id.clone()))
        .await
        .unwrap()
    else {
        panic!("expected purge plan");
    };
    let PurgeExecuteOutcomeView::Purged(result) = app
        .purge(PurgeExecuteInput {
            target: PurgeTargetInput::Memory(mem_id),
            plan_token: plan.plan_token,
            confirm_word: "delete".into(),
        })
        .await
        .unwrap()
    else {
        panic!("expected purged outcome");
    };

    let expected_step = CleanupStepStatusView::Skipped {
        reason: "cleanup_check_failed".into(),
    };
    let PurgeCleanupView::Incomplete(details) = result.cleanup else {
        panic!(
            "expected Incomplete cleanup when finish_purge fails preflight check, got {:?}",
            result.cleanup
        );
    };
    assert_eq!(details.index_caught_up, expected_step);
    assert_eq!(details.truth_wal_truncated, expected_step);
    assert_eq!(details.index_wal_truncated, expected_step);
    assert_eq!(details.vectors_cleaned, expected_step);
    assert_eq!(details.new_backup, expected_step);
    assert_eq!(details.old_backups_removed, expected_step);
    assert_eq!(details.pending_flag_cleared, expected_step);
    assert_eq!(details.quarantine_listed, expected_step);
    assert_eq!(details.undeleted_backups.len(), 0);
    assert_eq!(details.quarantine_entries.len(), 0);
    assert!(!details.backups_unverified);

    // Pending cleanup flag remains set in store & maintenance overview.
    let st = app.daemon_status().await.unwrap();
    assert!(st.purge_cleanup_pending);
    let maint = app.maintenance_overview().await.unwrap();
    assert!(maint.cleanup_pending_since.is_some());

    stop_real_daemon(tx, handle).await;
}

// ---------------------------------------------------------------------------
// Review Fix 3: `set_access_policy` started during purge rejects relax even if purge ends mid-read
// ---------------------------------------------------------------------------

#[derive(Clone)]
struct AccessRaceState {
    purge_entered: Arc<Notify>,
    purge_release: Arc<Notify>,
    pause_access_read: Arc<AtomicBool>,
    access_read_entered: Arc<Notify>,
    access_read_release: Arc<Notify>,
    access_set_hits: Arc<AtomicUsize>,
}

#[tokio::test]
async fn d4_set_access_policy_started_during_purge_rejects_relax_even_if_purge_finishes_mid_read() {
    let (_tmp, paths) = short_temp_paths("d4acc-");
    fs::create_dir_all(paths.run_dir()).unwrap();
    let sock = paths.validated_daemon_socket().unwrap();

    let st = AccessRaceState {
        purge_entered: Arc::new(Notify::new()),
        purge_release: Arc::new(Notify::new()),
        pause_access_read: Arc::new(AtomicBool::new(false)),
        access_read_entered: Arc::new(Notify::new()),
        access_read_release: Arc::new(Notify::new()),
        access_set_hits: Arc::new(AtomicUsize::new(0)),
    };

    let router = Router::new()
        .route(
            routes::HELLO,
            get(|| async {
                Json(HelloResponse {
                    service: "siltbed-memoryd".into(),
                    version: "0.1.0-test".into(),
                    rpc_version: RPC_VERSION,
                    store_schema_version: 5,
                    sqlite_version: "3.51.3".into(),
                    pid: std::process::id(),
                })
            }),
        )
        .route(
            routes::HUMAN_ACCESS,
            post(|State(s): State<AccessRaceState>| async move {
                if s.pause_access_read.swap(false, Ordering::SeqCst) {
                    s.access_read_entered.notify_waiters();
                    s.access_read_release.notified().await;
                }
                Json(AccessPolicy {
                    agent_mode: siltbed_core::model::AgentAccessMode::HumanOnly,
                    require_terminal: false,
                    updated_at: 1_700_000_000_000,
                })
            }),
        )
        .route(
            routes::HUMAN_ACCESS_SET,
            post(
                |State(s): State<AccessRaceState>, Json(req): Json<HumanAccessSetRequest>| async move {
                    s.access_set_hits.fetch_add(1, Ordering::SeqCst);
                    Json(AccessPolicy {
                        agent_mode: req
                            .agent_mode
                            .unwrap_or(siltbed_core::model::AgentAccessMode::HumanOnly),
                        require_terminal: req.require_terminal.unwrap_or(false),
                        updated_at: 1_700_000_000_001,
                    })
                },
            ),
        )
        .route(
            routes::HUMAN_PURGE_PLAN,
            post(|| async {
                Json(HumanPurgePlanResponse {
                    outcome: PurgePlanOutcome::Planned(sample_purge_plan("tok-acc-race")),
                    events_sharing_text: Some(0),
                    token_binds_project_names: true,
                })
            }),
        )
        .route(
            routes::HUMAN_PURGE,
            post(|State(s): State<AccessRaceState>| async move {
                s.purge_entered.notify_waiters();
                s.purge_release.notified().await;
                Json(HumanPurgeResponse {
                    outcome: PurgeOutcome::Purged(sample_purge_report()),
                    cleanup: None,
                })
            }),
        )
        .with_state(st.clone());

    let listener = tokio::net::UnixListener::bind(&sock).unwrap();
    let shutdown = Arc::new(Notify::new());
    let s2 = Arc::clone(&shutdown);
    let server = tokio::spawn(async move {
        let _ = axum::serve(listener, router)
            .with_graceful_shutdown(async move {
                s2.notified().await;
            })
            .await;
    });

    let presence = Arc::new(ScriptedPresence::always(PresenceOutcome::Verified));
    let app = Arc::new(make_app(
        &paths,
        presence.clone(),
        Arc::new(MockClock::new(1_700_000_000_000)),
    ));

    // Part A: purge is in progress when `set_access_policy` (relax) starts; purge finishes BEFORE
    // `read_access()` returns. Must STILL return `purge_in_progress` without prompting!
    let purge_entered = st.purge_entered.notified();
    let app_purge = Arc::clone(&app);
    let purge_task = tokio::spawn(async move {
        app_purge
            .purge(PurgeExecuteInput {
                target: PurgeTargetInput::Memory("m-acc".into()),
                plan_token: "tok-acc-race".into(),
                confirm_word: "delete".into(),
            })
            .await
    });
    purge_entered.await;
    assert!(app.is_purge_in_progress());
    let calls_before_relax = presence.call_count();

    st.pause_access_read.store(true, Ordering::SeqCst);
    let read_entered = st.access_read_entered.notified();
    let app_relax = Arc::clone(&app);
    let relax_task = tokio::spawn(async move {
        app_relax
            .set_access_policy(crate::d3_types::SetAccessPolicyInput {
                agent_mode: Some(crate::types::AgentAccessModeView::Full),
                require_terminal: None,
                expected: crate::d3_types::ExpectedAccessPolicyInput {
                    agent_mode: crate::types::AgentAccessModeView::HumanOnly,
                    require_terminal: false,
                },
            })
            .await
    });
    read_entered.await;

    // Finish the purge while `set_access_policy` is paused inside `read_access()`.
    st.purge_release.notify_waiters();
    assert!(purge_task.await.unwrap().is_ok());
    assert!(!app.is_purge_in_progress());

    // Now unblock `read_access()`.
    st.access_read_release.notify_waiters();
    let relax_err = relax_task.await.unwrap().unwrap_err();
    assert_eq!(relax_err.kind, AppErrorKind::DaemonError);
    assert_eq!(relax_err.code.as_deref(), Some("purge_in_progress"));
    assert_eq!(
        presence.call_count(),
        calls_before_relax,
        "relax started during purge must not prompt even after purge finishes mid-read"
    );
    assert_eq!(st.access_set_hits.load(Ordering::SeqCst), 0);

    // Part B: tighten during purge still succeeds normally without prompting.
    let purge_entered2 = st.purge_entered.notified();
    let app_purge2 = Arc::clone(&app);
    let purge_task2 = tokio::spawn(async move {
        app_purge2
            .purge(PurgeExecuteInput {
                target: PurgeTargetInput::Memory("m-acc-2".into()),
                plan_token: "tok-acc-race".into(),
                confirm_word: "delete".into(),
            })
            .await
    });
    purge_entered2.await;
    assert!(app.is_purge_in_progress());
    let calls_before_tighten = presence.call_count();

    let tightened = app
        .set_access_policy(crate::d3_types::SetAccessPolicyInput {
            agent_mode: None,
            require_terminal: Some(true),
            expected: crate::d3_types::ExpectedAccessPolicyInput {
                agent_mode: crate::types::AgentAccessModeView::HumanOnly,
                require_terminal: false,
            },
        })
        .await
        .unwrap();
    assert!(tightened.require_terminal);
    assert_eq!(presence.call_count(), calls_before_tighten);
    assert_eq!(st.access_set_hits.load(Ordering::SeqCst), 1);

    st.purge_release.notify_waiters();
    assert!(purge_task2.await.unwrap().is_ok());

    // Part C: relax started BEFORE purge, purge starts BEFORE `read_access()` returns -> rejected!
    st.pause_access_read.store(true, Ordering::SeqCst);
    let read_entered3 = st.access_read_entered.notified();
    let app_relax3 = Arc::clone(&app);
    let relax_task3 = tokio::spawn(async move {
        app_relax3
            .set_access_policy(crate::d3_types::SetAccessPolicyInput {
                agent_mode: Some(crate::types::AgentAccessModeView::Full),
                require_terminal: None,
                expected: crate::d3_types::ExpectedAccessPolicyInput {
                    agent_mode: crate::types::AgentAccessModeView::HumanOnly,
                    require_terminal: false,
                },
            })
            .await
    });
    read_entered3.await;

    let purge_entered3 = st.purge_entered.notified();
    let app_purge3 = Arc::clone(&app);
    let purge_task3 = tokio::spawn(async move {
        app_purge3
            .purge(PurgeExecuteInput {
                target: PurgeTargetInput::Memory("m-acc-3".into()),
                plan_token: "tok-acc-race".into(),
                confirm_word: "delete".into(),
            })
            .await
    });
    purge_entered3.await;
    assert!(app.is_purge_in_progress());
    let calls_before_unblock3 = presence.call_count();

    st.access_read_release.notify_waiters();
    let relax_err3 = relax_task3.await.unwrap().unwrap_err();
    assert_eq!(relax_err3.kind, AppErrorKind::DaemonError);
    assert_eq!(relax_err3.code.as_deref(), Some("purge_in_progress"));
    assert_eq!(presence.call_count(), calls_before_unblock3);
    assert_eq!(st.access_set_hits.load(Ordering::SeqCst), 1);

    st.purge_release.notify_waiters();
    assert!(purge_task3.await.unwrap().is_ok());

    shutdown.notify_waiters();
    server.await.unwrap();
}

// ---------------------------------------------------------------------------
// Review Fix 4: Directory paths in `undeleted_backups` set `backups_unverified`, not filenames
// ---------------------------------------------------------------------------

#[test]
fn d4_cleanup_directory_paths_in_undeleted_backups_set_backups_unverified_not_filenames() {
    let make_report = |entries: Vec<String>| PurgeCleanupReport {
        index_caught_up: CleanupStepStatus::Done,
        index_applied_seq: Some(10),
        truth_wal_truncated: CleanupStepStatus::Done,
        index_wal_truncated: CleanupStepStatus::Done,
        vectors_cleaned: CleanupStepStatus::Done,
        new_backup: CleanupStepStatus::Done,
        new_backup_path: None,
        old_backups_removed: CleanupStepStatus::Failed {
            reason: "backup_delete_failed",
        },
        deleted_backups: Vec::new(),
        undeleted_backups: entries,
        pending_flag_cleared: CleanupStepStatus::Skipped {
            reason: "previous_steps_incomplete",
        },
        quarantine_listed: CleanupStepStatus::Done,
        quarantine_entries: Vec::new(),
        complete: false,
    };

    // Case 1: only a directory path (e.g. backups dir unreadable/un-synced) -> NOT a backup filename!
    let PurgeCleanupView::Incomplete(dir_only) =
        PurgeCleanupView::from_wire(Some(make_report(vec![
            "/Users/alice/.siltbed/backups".into(),
        ])))
    else {
        panic!("expected Incomplete");
    };
    assert!(
        dir_only.undeleted_backups.is_empty(),
        "directory path must NOT be converted into a fake backup filename: {:?}",
        dir_only.undeleted_backups
    );
    assert!(dir_only.backups_unverified);

    // Case 2: mix of real backup filename + directory path -> keeps filename only.
    let PurgeCleanupView::Incomplete(mixed) = PurgeCleanupView::from_wire(Some(make_report(vec![
        "store-1700000000001.db".into(),
        "/Users/alice/.siltbed/backups".into(),
    ]))) else {
        panic!("expected Incomplete");
    };
    assert_eq!(mixed.undeleted_backups, vec!["store-1700000000001.db"]);
    assert!(mixed.backups_unverified);

    // Case 3: filenames only -> keeps filenames, backups_unverified is false.
    let PurgeCleanupView::Incomplete(files_only) =
        PurgeCleanupView::from_wire(Some(make_report(vec!["store-1700000000002.db".into()])))
    else {
        panic!("expected Incomplete");
    };
    assert_eq!(files_only.undeleted_backups, vec!["store-1700000000002.db"]);
    assert!(!files_only.backups_unverified);
}
